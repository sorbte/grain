# Design

## Context

事实源与约束：

- `docs/architecture.md` §6.8（导入两阶段、merge/replace、vault 规则、索引、维护门、`--curate`、`--offline`）、§5.10（`backup-restore/<restoreId>/`、`backup-<ts>/`）、§5.13（`journal.json` 相位与恢复动作、`marker.json`、`curation.json`/`curation-pending.json`、`authority.json`）、§5.2（frontmatter 校验/规范化/provenance）、§6.13（恢复第 4 步）、§10.3（权威损坏与从文件重建）、§11.2 验收 8/16/17/25、§14 R21/R22。
- 代码现状（只读调研）：`layout.backup_dir()` = `.grain/backup-restore`；`recovery::run` 第 4 步是扩展点；`engine::write` 的 intent/authority/trash 路径与 `rebuild_index(accept_external)` 已可复用；`secrets/shell.rs` 有密文外壳解析/序列化；vault 有 `meta.json`/wrap 读取与 KDF 上限校验；`daemon.lock` 的单实例锁可被离线进程复用；`protocol.rs` 没有 `backup.import`。
- 不变量：Markdown 事实源；单写者（导入持锁/门，离线独占锁）；intent 恢复；索引可重建；密钥不落地；MCP stateless。
- 依赖：`p2-backup-export`（包格式、zip 依赖、`backup.export`）先落地；本 change 的包读取器与其清单类型共享同一组数据结构。

## Goals / Non-Goals

**Goals:**

- 让“有备份”与“没备份但文件完好”两条灾难恢复路径都能在一台机器上可复现、可验证（验收 8/16/17/25）。
- 任何会移动/覆盖用户数据的步骤都可回滚或明确保留现场；崩溃后恢复方向由 journal 相位唯一决定。
- merge 默认绝不覆盖，冲突在第一次写之前被完整暴露；curate 的绑定校验防止“改了包却没改绑定”。
- 离线路径不依赖 daemon，且与 daemon 共用同一把锁，避免双写者。

**Non-Goals:**

- 备份导出、同步、分享、`disk usage` 配额（其他 change）。
- 不做增量恢复、远端下载、包加密、自动冲突合并、GUI。
- 不恢复回收站/审计/分享历史（§10.3 已声明的代价）；不改变 notes frontmatter 契约。
- 不实现对象 GC；replace 后旧对象保留（磁盘增长），由 P4 GC 处理。

## Decisions

### D1. 模块划分

- 新增 `crates/grain-core/src/backup/import/`（实现位置；与 `backup/` 导出核心共享 `backup/manifest.rs` 的清单类型）：
  - `mod.rs`（入口/模式分派/契约常量/`REASONS` 单一来源）、`manifest.rs`（读清单、校验）、`package.rs`（单包/分包读取与逐卷校验、`packageSha256`）。
  - `paths.rs`（跨平台路径矩阵）、`extract.rs`（隔离解包、集合严格相等、authority 校验）。
  - `site.rs`（restoreId/现场命名状态机/marker）、`journal.rs`（相位、原子写、合法转移）、`secrets.rs`（密文外壳校验）、`vault.rs`（vault 校验与采纳）。
  - `merge.rs`、`replace.rs`、`curate.rs`、`offline.rs`；`seam.rs`（debug-only 故障注入，release 不编译）。
  - `recovery/backup.rs`（`recovery::run` 第 4 步收敛器，复用 replace 的共享回滚/前滚实现）。
- `Engine` 增加：`import_backup(&ImportRequest)`（模式分派：merge/replace/curate/resume）、`import_merge`、`import_replace`、`import_curate`、`resume_curation`；`reconcile_restored_data`/`rebuild_authority_from_files`/`invalidate_vault_session` 等内部入口。daemon 的 IPC 走 writer 维护队列（`WriteOp::BackupImport`；`--curate` 不持写锁），CLI 离线路径直接构造 `Engine` + `daemon.lock` 独占锁；`doctor` 通过扫描现场报告，不另设 `import_status()`。
- 替代方案：把恢复逻辑放 `grain-server`（否决：离线模式没有 server；且无法脱离 daemon 单测）；复用 `index rebuild --accept-external` 做 replace（否决：replace 需要保留旧目录与 journal 语义，`accept-external` 只处理漂移，不是同一事务）。

### D2. 读取与校验顺序（失败零改动）

1. 解析清单（单包 `manifest.json` / 分包 `backup.json`）→ `kind/v/backupId/counts/files/parts` 校验，`v>1` → `E_UNSUPPORTED`。
2. 分包：按 `parts[]` 校验每卷 `bytes/sha256`（流式），记录卷→条目映射，拒绝重叠/缺失/多余。
3. 派生 `restoreId` 并检查现场冲突（同名未完成 → `E_CONFLICT`）；创建 `.grain/backup-restore/<restoreId>/` 并写 `journal.json`（`phase=staging`）。
4. 解包到现场 `data/`：逐条目校验路径白名单、`..`/绝对路径/反斜杠/符号链接/大小写+NFC 重复、单文件限额、总限额；解出后再对 `files[]` 做严格集合相等 + 逐文件 sha256/bytes，并校验 `authority.json` 的 `path/domain/sha256/size` 与 `files[]` 一致。
5. 全部通过后 journal 推进到 `validated`，此时才进入会改用户数据的模式；任一步失败：删除现场（`.grain/backup-restore/<restoreId>/` 不是用户数据），返回 `E_INVALID`/`E_IO`/`E_UNSUPPORTED`。
6. `authority.json` 只用于校验，不作为重建依据；replace 之后权威一律按磁盘文件重建（§6.8）。

- `restoreId` = `backupId`（32 hex）；若同名现场已存在且未完成 → `E_CONFLICT` 并指出现场（除非 `--resume`/显式清理）。已完成的同名现场 → 追加短后缀（`<backupId>-2`）避免覆盖现场，但清单 `backupId` 仍是原值。
- 为什么先解包再判集合：分包顺序与 zip 条目顺序不保证与 `files[]` 一致；先解包到隔离目录可在零改动前提下完成全部校验。

### D3. merge：先全量预检，再逐文件 intent

- 预检（只读）：对 `files[]` 每项读取目标（authority 或磁盘）的当前 sha256；分类 `same`（跳过）/`new`（新增）/`diff`（冲突）/`case-collision`。`diff` 且无 `--on-conflict` → `E_CONFLICT` 列出全部路径，零写入。
- 写入：`--on-conflict ours` 跳过 `diff`；`theirs` 覆盖；`keep-both` 用 §5.2 的 slug 冲突函数生成 `-2…-999` 新路径（耗尽 `E_CONFLICT`）。
- 每文件走 Engine 既有写路径（intent → 文件 → authority → 对象 → 索引/`notes_scan`），`written_by=import`；覆盖时把旧版本登记 trash（`reason=overwrite`），与 `kb_update` 一致，保证可撤销。
- 新笔记写 `provenance:{source:"backup",imported_at,original_path}`（放在固定字段之后；已有 provenance 不覆盖）。
- secrets：不要求解锁，**不解密**；只做外壳结构校验（frontmatter、`grain-secret` 块 `v=1`、base64 长度、vault id 存在），然后以密文对象写入并登记 authority（`domain=secrets`）；覆盖时旧字节进 trash。结构非法 → `E_INVALID` 并整体零写入（预检阶段校验）。
- 为什么 merge 不做“整库 swap”：merge 的语义是合并，不能破坏目标已有数据；冲突预检保证不出现“写了一半才发现冲突”。

### D4. replace：目录级搬移 + journal 相位

- 前置：`--yes`；维护门 + 写锁；暂停 watcher；确保没有未收敛 intent（有则先恢复或 `E_BUSY`）。
- 相位：
  1. `validated`：现场已校验；计算 `backup-<ts>` 名称（`YYYYMMDD-HHMMSS`，冲突追加 `-2`）。
  2. `moving-aside`：把现有 `notes/`、`secrets/` 用 `rename` 移到 `.grain/backup-<ts>/`（同卷 rename；Windows 遇共享冲突有界重试，失败 → 回滚并 `E_IO`）。逐步记录已移动的目录到 journal（或按“目录存在性”判定），保证回滚可重入。
  3. `applying`：把现场 `data/notes/`、`data/secrets/` `rename` 到数据目录；若目标不存在（空数据目录）直接创建。
  4. 权威重建：清空 `files` 表，扫描新 `notes/**` 与 `secrets/*.md`（不含 `.vault/`），逐文件写对象 + `files` 行（`written_by=import`）；保留 `trash`/`intents`/审计等其它表。
  5. `rebuilding-index`：全量重建索引（新代际），旧代际保留到无 reader。
  6. `completed`：写 `backup-<ts>/marker.json`，清理现场（保留 curation 产物若有）。
- 回滚（`rolling-back`）：删除新数据 → 把 `backup-<ts>/` 内的旧目录移回 → 清理新 objects（只删本次新写入且无引用的对象；无引用判定以 `files`/`trash` 为准）→ `rolled-back`。回滚失败 → 保留现场、`E_IO`、`health.degraded`，doctor 给出人工步骤。
- `backup-<ts>` 永不自动删除；不覆盖已存在的备份目录。
- 为什么保留旧 objects：回滚与 trash 可能引用它们；GC 属于 P4。

### D5. journal 与恢复

- `journal.json` 原子写：临时文件 + fsync + rename（Windows `ReplaceFileW`/`MoveFileExW`），每次相位变更后 fsync 文件与目录（Linux）。
- 恢复动作表与 §5.13 一致（见 spec）；`rebuilding-index` 前滚时从磁盘文件重建索引，不再重复搬移。
- 幂等：每个动作先判定“是否已完成”（目录是否存在、`files` 行是否已重建、索引是否已有该代际），重复执行不产生重复数据或删除用户数据。
- `curation-pending.json` 不被恢复清理；`completed` 现场在清理失败时也只会重新清理，不会反向覆盖。

### D6. vault 采纳

- 目标无 `secrets/.vault/meta.json`：校验包内 `meta.json`/wraps（v1、KDF 上限、必填字段、wrap 类型集合），通过后把 `data/secrets/.vault` 移到 `secrets/.vault`，失效内存会话（`Engine` 的 vault 会话清空），不自动解锁。
- 同 `vaultId`：跳过包内 vault 文件；目标 vault 字节不变。
- 不同 `vaultId`：merge → `E_CONFLICT` 零写入；replace → 旧 vault 随旧 `secrets/` 一起进 `backup-<ts>/`，包内 vault 采纳（`--yes` 已覆盖风险）。
- 包内 vault 与 `secrets/*.md` 的 `vault` 字段不一致：merge 预检阶段拒绝（`E_INVALID`，指出条目），避免导入“换上别人的 vault 也解不开”的条目。

### D7. `--curate` / `--resume`

- 阶段 1：校验包 → 建现场（解包）→ 计算并写 `curation-pending.json`（`restoreId/packageSha256/manifestSha256/sourceSetSha256/createdAt/fileCount/bytes`）→ 返回 `restoreId` + `curationPath`；**不取写锁**（只写 `.grain/backup-restore/`）。
- `sourceSetSha256` = 内容文件按 path 升序拼接 `path\0sha256\0bytes` 的 SHA-256；`packageSha256` 由清单/卷计算，二者用于绑定。
- 阶段 2：读现场 → 校验 `curation.json` v1、`restoreId`/`packageSha256`/`sourceSetSha256` 绑定、`items`/`secrets` 的路径属于包内集合、决策合法 → 按 D3 的预检/写入规则执行（`add` 目标已存在且内容不同 → 跳过并在结果 `skipped` 计数；`replace` 覆盖进 trash；`skip` 不导入）→ 成功后清理现场与 pending。
- 两阶段之间 daemon 可运行、数据可变；`--resume` 以**当时**目标状态做冲突判定（与 §6.8 一致），不承诺与阶段 1 快照一致。
- 绑定不符 → `E_CONFLICT` 且保留现场；现场缺失 → `E_NOT_FOUND`；curation 非法 → `E_INVALID`；均零写入。

### D8. `--offline`

- CLI 进程内构造 `DataDir` + `Engine`（与 `daemon --foreground` 类似但不绑监听、不写 `daemon.json` 的 ready），用与 daemon 相同的 `daemon.lock` 独占锁；锁被占 → `E_LOCKED` 带 pid。
- **打开数据目录时先收敛崩溃的 restore 现场**（与 daemon 启动恢复 §6.13 第 4 步**同一实现**，幂等）：非终态 `moving-aside`/`applying`/`rolling-back` 回滚、`rebuilding-index` 前滚、`staging`/`validated`/完成现场清理、`curation-pending` 保留；无法收敛（journal 损坏/未知相位/回滚失败）→ `E_IO`（`context.reason: restore_site`）保留现场并提示先 `grain daemon start`，**不在未收敛现场上报告导入成功**（verify W-1 回归语义）。
- 权威库不可读/损坏时：把 `.grain/authority/` 改名为 `.grain/authority-corrupt-<ts>/`（保留证据），初始化空权威库，再执行导入；这一步在结果中明确报告（`recoveredAuthority=true`），并在 `doctor`/日志留痕。这是 §10.3“有备份则 `backup import --offline`”的必需前提。
- 离线支持 merge/replace/`--curate`/`--resume`/索引重建；结束后释放锁；下次 daemon 启动看到已完成状态，不再重复恢复（journal 已 completed/rolled-back）。
- 限制：离线模式不做同步/分享；不隐式修改 `settings.json`。

### D9. 灾难恢复（验收 25）流程

- 无备份：停 daemon → 把 `.grain/authority/` 改名保留 → `daemon start`（初始化空权威）→ `grain index rebuild --accept-external`（扫描 `notes/**` + `secrets/*.md`，重建对象/权威/索引，`written_by=accept-external`）→ `vault unlock` 后 `secret_get` 可读；报告声明 trash/audit/share 历史不可恢复。
- 有备份：`grain backup import --offline --mode replace --yes`（权威损坏时按 D8 隔离）→ 校验 `notes`/`secrets`/authority/index 一致 → `secret_get` 可读（需知道包内 vault 的密码）。
- 本 change 的责任：验证该流程端到端并记录；若发现 P0/P1 遗留缺陷（如 secrets 未登记对象），在本 change 内修复最小必要部分并写进报告，不扩大为重构。

### D10. IPC 与 CLI

- `IPC_METHODS` 加法登记 `backup.import`；参数按 §7.4 `{from?,resume?,mode?,onConflict?,curate?,offline?,confirm?}`，返回 `{restoreId,mode,counts,curationPath?,awaiting}`；`--offline` 不经 IPC（CLI 直接进程内执行），daemon 侧收到 `offline:true` 时返回 `E_INVALID` 并提示用 CLI 离线模式。
- CLI：`grain backup import ...`；`--resume` 时 `--from` 可省；`--mode replace` 无 `--yes` 退 2；`--json` 不注册。
- 错误码：`E_INVALID`（清单/curation/参数/限额）、`E_UNSUPPORTED`（v>1）、`E_IO`（校验/卷/fsync/回滚失败）、`E_CONFLICT`（merge 冲突/binding/vaultId/现场占用）、`E_NOT_FOUND`（resume 现场）、`E_LOCKED`（离线锁被占）、`E_BUSY`（维护中）。

## Risks / Trade-offs

- [replace 回滚失败造成数据不可用] → 回滚按目录级 rename 设计为可重入；失败保留现场 + 明确人工步骤；kill -9 注入覆盖每个相位（§11.1 故障注入）。
- [导入期间长时间 `E_BUSY`] → 与 §6.8 一致（写阻断与包规模成正比），文档提示大批量用 replace 或分批；测试记录 50k 时长。
- [merge 覆盖进 trash 占用容量] → 与 `kb_update` 一致；`trash.maxBytes` 保留策略兜底；报告记录。
- [Windows 目录 rename 共享冲突] → 有界重试 + 失败回滚；watcher 暂停、索引 reader 已释放；测试用打开句柄模拟。
- [不同 vaultId 的包在 replace 下采纳] → `--yes` 显式确认；旧 vault 在 `backup-<ts>/` 可找回；报告提示密码可能是包来源机的密码。
- [权威损坏时离线隔离] → 只改名不删除；结果/日志/doctor 明确 `recoveredAuthority`；用户可回退。
- [zip 条目大小写/NFC 冲突] → 校验阶段拒绝（Windows/Linux 同一判定），不进入写入。
- [包内 secrets 与 vault 不匹配] → 预检拒绝；不导入无法解密的条目。

## Migration Plan

- 无数据迁移：新命令与新 IPC 方法；未调用时行为不变。首次导入会创建 `.grain/backup-restore/` 与 `.grain/backup-<ts>/`。
- 回滚：功能可用前不改变既有命令；已完成的 replace 可按 `backup-<ts>/marker.json` 人工回退（文档给出步骤）。
- 文档：先补 §6.8/§7.4/§7.5 的未明确点（覆盖进 trash、curate `add` 已存在跳过、`E_LOCKED`、`recoveredAuthority`），再实现；归档时新增 `docs/p2-backup-restore-acceptance.md` 并登记 `docs/README.md`。

## Open Questions

- `--offline` 导入完成后是否自动启动 daemon？本设计不自动启动（保持 CLI 语义），由用户显式 `daemon start`；如评审要求可加 `--start-daemon`（加法）。
