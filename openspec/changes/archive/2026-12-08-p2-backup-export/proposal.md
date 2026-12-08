# Proposal: p2-backup-export

## Why

P2「数据保命」要求“备份恢复、灾难重建”（`docs/architecture.md` §13；验收 8、16、25）。P0/P1 已有 notes/authority/objects/vault，但**没有任何备份实现**：

- `crates/grain-core/src/config.rs` 已注册 `backup.maxBytes`/`partMaxBytes`/`maxParts` 三个设置却无使用方；`layout.rs::backup_dir()` 只指向导入现场 `.grain/backup-restore/`；`protocol.rs::IPC_METHODS` 里**没有** `backup.*`；CLI 没有 `backup` 命令组；仓库没有 zip 依赖（`Cargo.toml` 无 `zip`）。
- 备份包格式是外部契约（§5.13：`manifest.json`/`backup.json`/`authority.json` 字段、排序、严格集合相等；§6.8：单包/分包阈值、确定性写出、Zip64、限额、一致性快照）。没有可执行规格，后续导入/灾难恢复无法开工。
- 双平台风险集中在 zip 字节确定性（mtime/权限/extra 字段、Windows 长路径、`\` 与 `/`）与分包阈值：同一内容必须在 Windows/Linux 产出字节一致的包（便于校验与去重），必须先写清楚再实现。

本 change 只做 **备份导出（包的产出面）**。备份导入、`--curate`/`--offline`、`backup-<ts>` 与灾难恢复属 `p2-backup-restore`；同步属 `p2-sync-git`。

## What Changes

- **新增 `backup-package` 能力（core + daemon + IPC + CLI）**
  - **内容与排除**：`notes/**` + `secrets/**`（含 `secrets/.vault/**`）+ `authority.json`（仅现存 `files` 记录，不含回收站与对象字节）+ 清单（`manifest.json` 或 `backup.json`）。**不含** `.grain/` 其余内容（索引、审计、日志、设置、分享、同步状态）；导出不需要解锁 vault（只搬密文）。
  - **单包/分包**：`--out` 以 `.zip` 结尾且总字节 ≤ `backup.partMaxBytes`（默认 2 GiB）→ 单包 + `manifest.json`；`--out` 是目录或总字节超阈值 → 分包目录：`backup.json` v1 + `part-0001.zip`…（每卷 ≤ `partMaxBytes`，卷内不放清单，`authority.json` 只在第 1 卷）；分包前先按快照算总字节，超限且 `--out` 是文件 → `E_INVALID`（`context.reason: size_limit`）**零写入**；卷数 ≤ `backup.maxParts`。
  - **确定性写出**：条目按 `path` 码点升序、mtime 固定为 `createdAt`、权限固定 `0644`（目录 `0755`）、不写平台相关 extra 字段、固定压缩级别；同一内容在同平台重复导出字节一致，并以此为跨平台一致的前提。
  - **一致性快照**：写锁内只生成 `files` 行快照与清单（毫秒级），随后释放写锁，按快照 sha256 流式读不可变对象；`secrets/.vault/**` 在同一窗口按磁盘字节读取并校验 sha256；导出期间被快照引用的对象与 `.vault` 文件不得被清理（登记快照 pin；当前无对象 GC，pin 作为后续 GC 的契约钩子）；源数据在导出期间变化不影响本次快照。
  - **输出安全**：临时文件 + fsync + 原子 rename；输出文件权限受限；目标已存在必须 `--yes`，否则 `E_CONFLICT` 且不改目标；`--yes` 先读旧 `backup.json`，成功后只删除旧 `parts[]` 中不再被新清单引用的 `part-*.zip`，不删除目录内其它文件；磁盘满 → 删除半成品、`E_IO`（`context.reason: disk_full`）。
  - **限额与 Zip64**：单文件 ≤64 MiB、单卷 ≤`partMaxBytes`、总字节 ≤`backup.maxBytes`（默认 128 GiB）、文件数 ≤20000、卷数 ≤`maxParts`、清单 ≤8 MiB；超限 `E_INVALID`（`size_limit`）；`partMaxBytes` 配置到 >4 GiB−余量时写出端显式启用 Zip64（`large_file(true)`）。
  - **IPC/CLI**：新增 `backup.export`（§7.4 已定义参数/返回，但方法未登记，本 change 加法登记），返回 `{createdAt,counts,bytes,parts?,skipped}`；CLI `grain backup export --out <zip|dir> [--part-max-bytes <n>] [--yes]`，长任务不设全局超时，不注册 `--json`（写命令）。
- **契约同步（实施第一步，先文档后代码）**：§6.8 未明确“目标已存在且无 `--yes`”的错误码与 `backup.export` 的 `skipped` 语义；先补 `docs/architecture.md` §6.8/§7.4/§7.5（`E_CONFLICT`），再实现并用代码常量对照测试。

**明确不做 / 不属于本 change**

- 备份导入/`--resume`/`--curate`/`--offline`、`backup-<ts>`、replace 回滚（`p2-backup-restore`）；分享包（P3）；同步（`p2-sync-git`）。
- 不对备份包加密、不压缩笔记明文（明文笔记是设计取舍；secrets 已是密文），不引入对象字节进包（`authority.json` 只记录清单）。
- 不做增量/差异备份、不做远端上传、不做定时备份调度（后续里程碑）。
- 不实现对象 GC；只登记快照 pin 作为 GC 契约钩子（当前代码没有对象回收，本 change 不扩大为 GC 实现）。
- 不新增 MCP 工具；不改既有错误码表与数据格式版本。

## Capabilities

### New Capabilities

- `backup-package`: 备份包的产出面契约——内容与排除、`manifest.json`/`backup.json`/`authority.json` 字段与排序、单包/分包判定、确定性字节、限额与 Zip64、一致性快照与 pin、覆盖/权限/磁盘满语义、`backup.export` 返回形状。

### Modified Capabilities

- `cli-contract`: 新增 `grain backup export` 命令、选项、覆盖确认、退出码与人类输出；写命令不注册 `--json`。
- `local-daemon`: `backup.export` 只短暂占用写锁（毫秒级快照）后释放、长任务不阻塞读；导出期间快照引用对象/`.vault` 文件不得被清理；磁盘满与 `E_IO` 失败不得留下半成品。

## Impact

- **代码**：新增 `crates/grain-core/src/backup/`（快照、清单、zip 写出、分包、确定性元数据）；`objects.rs`（快照 pin 注册表）；`engine/read.rs` 或新 `engine/backup.rs`（导出入口）；`protocol.rs`（`backup.export` 登记与参数/结果类型）；`grain-server/src/ipc.rs`（dispatch）；`grain-cli`（`backup` 命令组、human）；`layout.rs`（输出目录辅助/临时文件名）。
- **依赖**：新增 `zip = "=9.9.0"`（preflight 已核对版本存在；MIT 许可、纯 Rust 生态；`default-features=false` + 纯 Rust 的 `deflate-flate2-zlib-rs` 后端，不引入其它压缩后端；需评估二进制体积并记录）。
- **契约/文档**：先更新 `docs/architecture.md` §6.8/§7.4/§7.5；新增 `docs/p2-backup-export-acceptance.md` 与 `preflight/results/p2-backup-export/` 证据索引，登记 `docs/README.md`。
- **架构不变量**：Markdown 事实源（按权威记录导出对象字节，不回读可能被外部改动的文件）；单写者（快照在写锁内、流式读不可变对象）；索引可重建（不进包）；密钥不落地（只搬 `.vault` 密文与 wrap，不解锁、不导明文）；MCP stateless 不变。
- **双平台**：Windows（长路径、输出 ACL、`ReplaceFileW`/`MoveFileExW` 原子替换、NTFS 上 zip 元数据显式设置）；Linux（ext4、`0600/0700`、`rename` 后 fsync 父目录；目录 fsync 失败 `E_IO`/`dir_fsync_failed`）。两平台共同行为：包内路径一律 `/` 分隔、无符号链接、无平台 extra 字段。
- **可验证方式**：验收 8 的导出半边（导出→导入由 `p2-backup-restore` 完成；本 change 先断言包可被严格校验器接受：集合相等、排序、sha256）、验收 16 的导出半边（用 `--part-max-bytes` 小值强制分包，断言卷数/逐卷 sha256/`authority.json` 只在第 1 卷/缺卷可检出）、§11.1 包格式行（确定性字节、zip-slip 拒绝在导入侧）、§10.2 磁盘满（预估不足 `E_IO disk_full` 零写入）。跨平台字节一致需 Windows+Linux 各跑一次，未跑标 ❌。
- **未验证项（任务中保留标记）**：Windows↔Linux 字节一致（需两平台证据）、4 GiB 以上 Zip64 真包（用 `large_file` 单测/小阈值模拟，不真造 4 GiB）、64 TiB 上限边界（只做参数校验）、真实 50k 笔记导出耗时/RSS（信息性观测，不设预算）。
- **已知约束（需评审确认）**：§6.8 规定备份包文件数 ≤20000；P0/bench 支持 50k 笔记，因此 **50k 语料无法整库备份**。本 change 按架构限额实现并在超限时 `E_INVALID size_limit`，不擅自放宽；若需要 50k 级备份，应先改 `docs/architecture.md` 的限额（并评估与 `backup.maxBytes`/分包卷数的关系），作为独立决策。
