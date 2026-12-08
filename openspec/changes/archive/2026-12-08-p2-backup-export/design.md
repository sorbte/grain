# Design

## Context

事实源与约束：

- `docs/architecture.md` §6.8（导出内容、流式写 zip、确定性、单包/分包、限额）、§5.13（`manifest.json`/`backup.json`/`authority.json` v1 字段与排序）、§5.4/§5.5（`files` 行与内容寻址对象）、§5.1（`.grain/` 不进包）、§5.11（原子写/目录 fsync/Windows `ReplaceFileW`）、§10.2（备份导出前的剩余空间预检与半成品清理）、§11.1（包格式、极限尺寸）、附录 A（`backup.*`）、§9.2（全流式，不把整库读入内存）。
- 代码现状（只读调研）：`authority` 有 `files` 表（path/domain/sha256/size/written_by/written_at）与 `objects`（sha256 寻址、可 zstd）；`engine/read.rs::disk_usage` 已把 `.grain/backup-restore` 计入 `backup`；`config.rs` 注册了 `backup.maxBytes/partMaxBytes/maxParts` 但无访问器；`layout.backup_dir()` 名为 backup 实为 import 现场；`protocol.rs::IPC_METHODS` 没有 `backup.*`；`Cargo.toml` 无 zip 依赖；`platform` 已有原子写、`replace_with_retry`、`fsync_dir`（Linux 失败注入可复用）。
- 不变量：内容字节以权威对象为准（不回读可能被外部改动的文件）；单写者；导出不解锁 vault；MCP/错误码既有契约不变。

## Goals / Non-Goals

**Goals:**

- 用可测试的 core 模块交付“包产出面”：快照→清单→确定性 zip→单包/分包→原子落盘→pin 释放，满足验收 8/16 的导出半边。
- 让 `p2-backup-restore` 只依赖一套稳定的包格式与严格校验器，不需要重复实现写出规则。
- 双平台可预期：包内路径与元数据与宿主无关，输出权限受限，失败不留半成品。

**Non-Goals:**

- 导入/恢复/curate/offline/`backup-<ts>`（`p2-backup-restore`）；分享包（P3）。
- 备份加密、增量/差异备份、远端上传、定时备份调度；对象 GC（只提供 pin 钩子）。
- 不把 `authority.json` 扩展为“回收站/审计/分享历史”的恢复格式（§5.13 明确只含当前 `files`）。

## Decisions

### D1. 模块与流程：`grain-core::backup::export`

- `backup/export.rs`：`Engine::export_backup(request) -> ExportResult`，同步阻塞、由 writer/blocking pool 调用。
- 流程：① 写锁内 `snapshot()`（读 `files` 行、枚举 `secrets/.vault/**`、计算 counts/bytes、登记 pin）→ ② 释放写锁 → ③ 规划单包/分包 → ④ 流式写临时文件/临时目录（逐文件读对象、校验 sha256、写 zip）→ ⑤ fsync + 原子替换 → ⑥ 释放 pin。
- 替代方案：把整个导出放在写锁内（否决：大导出会冻结全部写；§6.8 明确只快照毫秒级）；先复制对象到临时目录再打包（否决：双倍磁盘与 IO）。

### D2. 快照内容：以权威 `files` 行为准，磁盘未登记文件排除

- 内容文件 = `files` 表中的 `notes/**`、`secrets/**` 行；bytes 从对象存储按 sha256 读取，流式写入并同时校验哈希。
- `secrets/.vault/**` 不在 `files` 表，按磁盘字节枚举并校验（meta/wraps；含未知文件也按字节带上，导入端负责校验；`.vault` 下不允许符号链接）。
- 磁盘上存在但未登记的 `notes/**.md`/`secrets/*.md`（未收敛的漂移/外部新增）**不进入包**，计入 `skipped` 并在人类输出提示“先 `index rebuild --accept-external` 收编”；这样 `manifest.files` 与包内容严格一致、`authority.json` 可重建，不会导出“权威不认识”的字节。
- `.gitignore`/`.gitattributes`/`settings.json`/`audit`/`index`/`trash`/`shares` 一律不进包。

### D3. zip 写出：固定库版本与显式元数据

- 新增依赖 `zip = "=9.9.0"`（preflight 已核对；MIT；`default-features=false`，只启用纯 Rust 的 `deflate-flate2-zlib-rs` 压缩后端，避免 zip 默认 feature 拉入 aes/bzip2/lzma/zstd 等非必需后端），固定后端与压缩级别，保证同版本跨平台行为可预期。
- 每个条目：`FileOptions::default().compression_method(Deflated).compression_level(Some(6)).unix_permissions(0o644).last_modified_time(fixed_time)`；目录条目不写（zip 不需要显式目录项），条目名统一 `/`；最后不写 zip 注释。
- `fixed_time` 取 `createdAt`（RFC3339 解析后按 UTC 转 DOS 时间，2 秒精度；早于 1980 时钳到 1980-01-01）。
- 条目顺序 = `path` 码点升序；`large_file(true)` 只在单文件/单卷可能超过 4 GiB−余量时启用。
- 确定性验证：同内容两次导出字节相等作为强制测试；**跨平台字节一致**在实现时先做 1 个 spike（Windows 与 Linux 各导出一次比对），若 `zip` crate 把宿主标识写进 central directory 导致差异，优先在写出参数层修正；无法修正时如实记录限制并把跨平台一致标 ❌，不得假装通过。

### D4. 单包/分包规划

- 快照阶段已知道每个对象的 `bytes`（`files.size`）与 `.vault` 文件大小；再加保守的 zip 开销（每条目 30 B local header + 46 B central header + 2×name_len + 64 B 余量；目录尾 1 KiB）。按“当前卷字节 + 条目上界 ≤ partMaxBytes”切卷；单文件上界超过 `partMaxBytes` → `E_INVALID size_limit`（提示增大卷上限）。
- 实际写每个卷时统计真实字节，关闭后断言 ≤ `partMaxBytes`；若超出（估算错误）→ 删除已写临时卷并 `E_IO`（不给用户一个超限包）。
- 卷数 ≤ `backup.maxParts`；总字节 ≤ `backup.maxBytes`；文件数 ≤ 20000；单文件 ≤64 MiB。所有限额在写出前从快照计算，超限零写入。
- `authority.json` 只写第 1 卷；`backup.json` 在目录根、最后写（先写所有卷，再写清单，确保清单出现即可用）。

### D5. 覆盖与原子落盘

- 单包：临时文件 `.<name>.tmp-<pid>-<rand>` 在输出目录；写完 `sync_all`；已存在时用 `platform::replace_with_retry`（Windows `ReplaceFileW`）或先 `rename`（Unix）原子替换；替换后 Linux `fsync_dir(输出目录)`。替换成功后目录 fsync 失败时**保留完整新产物**并返回 `E_IO dir_fsync_failed`（不得删除，否则旧包已被替换、会同时丢掉新旧两份）。
- 分包目录（失败不得破坏上一份包）：先写 `part-*.zip.tmp-*`，全部成功后把旧同名卷 rename 为 `.prev-*`（不删、不覆盖）→ 发布新卷 → 旧 `backup.json` **最后**替换（`--yes` 时才允许覆盖）→ 成功后删除 `.prev-*` 与旧 `parts[]` 中不再引用的 `part-*.zip`（只匹配 `part-\d{4}.zip`，不碰其它文件）；任何发布期失败只回滚本次新卷并**恢复 `.prev-*` 旧卷**，旧清单/旧卷保持可用；回滚恢复失败时保留 `.prev-*` 副本供人工恢复，不得删除唯一幸存副本。
- 分包 `backup.json` 发布后目录 fsync 失败：保留新包并报 `E_IO dir_fsync_failed`（不删除 `.prev-*` 之外的任何用户可见产物；清理策略与上一条一致）。
- 输出权限：Unix `0600`，Windows 复用 `platform` 的私有 DACL；导出目录 `0700`。

### D6. 快照 pin 与 GC 钩子

- `objects.rs` 增加进程内 `PinSet`：`pin(tokens) -> PinGuard`（Drop 释放）；`Engine` 持有；导出登记快照中所有对象 sha256 与 `.vault` 绝对路径。
- 当前代码没有对象 GC/删除（已核对：`trash purge` 只删 authority 行，不删对象），因此现在没有真实竞争；pin 是给 P4 GC 与未来清理实现的契约钩子，并在 `doctor`/测试中断言“有 pin 时清理跳过”。
- 失败/取消/panic 路径都通过 `Drop` 释放 pin；测试覆盖。

### D7. 磁盘满与剩余空间预检

- 写前按规划总字节 + 余量对比 `fs2::available_space(输出目录)` 与 `settings.storage_min_free_bytes()`：不足 → `E_IO context.reason=disk_full`，零写入。
- 流式写途中 `ENOSPC` → 删除临时产物、返回 `E_IO disk_full`；不重试、不降级。
- 注意：写前 `storage.minFreeBytes` 的全局限流由 `p2-disk-quota` 负责，本 change 只对“本次导出所需字节 + 余量”做预检。

### D8. IPC 与 CLI

- `protocol.rs::IPC_METHODS` 加法登记 `backup.export`（§7.4 已定义参数 `{out,partMaxBytes?,confirm?}` 与返回 `{createdAt,counts,bytes,parts?,skipped}`，本 change 只实现导出；`backup.import` 由 `p2-backup-restore` 登记）。
- dispatch 两阶段（`p2-backup-export` 定稿）：维护门/同步窗口/恢复已占用时快速 `E_BUSY`；否则 writer 线程只执行短任务 `WriteJob::BackupSnapshot`（毫秒级快照 + pin、释放写锁），随后 blocking pool 执行流式导出，**不把整段导出放进维护门**（否则业务写会被全程冻结，违反 local-daemon spec）；`confirm` 对应 `--yes`。
- CLI：`grain backup export --out ... [--part-max-bytes] [--yes]`；人类输出摘要 + `skipped` 提示；不注册 `--json`。
- 错误映射：`E_INVALID`（参数/限额/`size_limit`）、`E_CONFLICT`（目标存在无 `--yes`）、`E_IO`（完整性/磁盘满/fsync）、`E_BUSY`（快照被维护门挡住）。

## Risks / Trade-offs

- [zip 库跨平台字节差异] → 先做 spike（D3），固定版本/压缩级别/元数据；若库写入宿主标识，评估参数修正或记录 ❌；不以“同平台一致”冒充跨平台一致。
- [分包估算与实际字节不符] → 保守上界 + 写完断言；超限时删除临时卷报错，不产出超限包。
- [导出大目录时长时间读对象] → 流式、单线程顺序读；写锁只覆盖快照；测试记录 50k 级耗时/RSS（信息性）。
- [导出期间源数据变化] → 快照 sha256 固定；对象不可变；`.vault` 文件在同一窗口读取并校验，变化即失败而不是混入新旧字节。
- [磁盘满/目录 fsync 失败留下半成品] → 预检 + 临时文件 + 失败清理 + 不报告成功；Linux 目录 fsync 失败注入测试复用 `platform` 钩子。
- [未登记文件被静默排除] → `skipped` 计数 + 人类提示；验收报告记录该语义，导入侧严格集合相等不会因此误判。

## Migration Plan

- 无数据迁移：新命令/新 IPC 方法；未调用时行为不变。
- 回滚：删除注册的 `backup.export` 与 CLI 命令即可；已导出的包是普通文件，不影响数据目录。
- 文档：先更新 §6.8/§7.4/§7.5（`E_CONFLICT` 与 `skipped`），再实现；归档时新增 `docs/p2-backup-export-acceptance.md` 并登记 `docs/README.md`。

## Open Questions

- `backup.json` 的 `parts[].name` 是否固定四位零填充（`part-0001.zip`）？本设计按四位；若评审要求支持超过 9999 卷（`maxParts` 上限 1024，当前不会）再放宽。
