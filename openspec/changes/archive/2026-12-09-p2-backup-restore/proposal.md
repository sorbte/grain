# Proposal: p2-backup-restore

## Why

P2「数据保命」的退出标准是“备份恢复、灾难重建”（`docs/architecture.md` §13；验收 8、16、17、25）。`p2-backup-export` 只负责产出可校验的包；**真正决定数据能否救回来的是导入侧**：两阶段恢复、merge/replace 冲突、崩溃现场、vault 采纳、权威/索引重建、`--curate` 与 `--offline`。当前仓库完全没有这些：

- 没有导入实现：`layout.backup_dir()` 只指向 `.grain/backup-restore/`；`protocol.rs::IPC_METHODS` 没有 `backup.import`；CLI 没有 `backup` 命令组；`engine` 没有包读取、校验、journal 或 replace 流程。
- `recovery::run` 第 4 步（备份现场）目前是跳过扩展点（`crates/grain-core/src/recovery/mod.rs`）；§6.13 要求的 `journal.json` 相位前滚/回滚与 `curation-pending` 识别尚无实现，崩溃后无法判断恢复方向。
- 灾难恢复路径（§10.3）已有 `index rebuild --accept-external`，但验收 25 要求“保留 `notes/`+`secrets/`、移走 `authority/` 后重建，且 `secret_get` 可读、报告明确历史不可恢复”——从未端到端验证过 secrets 在重建后仍可读。
- 这是唯一会**移动/替换整个 `notes/` 与 `secrets/`** 的路径；replace 中途崩溃、vaultId 冲突、Windows 打开句柄、离线单写者都是数据丢失级风险，必须先写成可执行契约再实现。

本 change 只做 **备份导入与恢复**（含 `--curate`/`--resume`、`--offline`、replace 现场、灾难重建验收）。导出属 `p2-backup-export`；同步属 `p2-sync-git`；`disk usage` 配额报告属 `p2-disk-quota`。

## What Changes

- **新增 `backup-restore` 能力（core + daemon + IPC + CLI）**
  - **读取与校验**：单包读 `manifest.json`，分包读 `backup.json`（先按 `parts[]` 校验每卷 sha256/bytes，再解到 `.grain/backup-restore/<restoreId>/data/`，最后用顶层 `files[]` 做逐文件校验）。严格校验：版本/类型/排序/counts、路径白名单、集合严格相等、各卷不重叠、sha256/bytes、zip-slip/符号链接、NFC+casefold 重复、限额（单文件 ≤64 MiB、单卷 ≤`partMaxBytes`、总 ≤`backup.maxBytes`、文件数 ≤20000、卷数 ≤`maxParts`）。`restoreId` 由清单 `backupId` 派生；校验失败**零改动**（用户数据不动，临时现场清理）。
  - **merge（默认）**：同路径同内容跳过；不同且未给 `--on-conflict` → `E_CONFLICT` **零写入**（先完成全包冲突预检）；`ours` 保留本地、`theirs` 覆盖（旧版本登记 trash `overwrite`）、`keep-both` 按 §5.2 规则自动加 `-2…-999` 后缀；新笔记写 `provenance:{source:"backup",imported_at,original_path}`；secrets 只搬密文，不要求解锁。
  - **replace**：必须 `--yes`；旧 `notes/`、`secrets/` 整目录移入 `.grain/backup-<ts>/`（含 `marker.json`），新数据落位，权威从文件重建，索引全量重建；旧目录**永不自动删除**；任一步失败按 `journal.json` 相位回滚（移回旧数据、删除新数据）。
  - **恢复现场状态机**：`.grain/backup-restore/<restoreId>/journal.json` `{v,restoreId,mode,phase,counts,createdAt,updatedAt}`；`staging|validated|completed|rolled-back` → 清理残留；`moving-aside|applying|rolling-back` → 回滚；`rebuilding-index` → 前滚（重建索引后完成）；未知/损坏 → 不改数据、保留现场并报错。`curation-pending.json` 是合法待梳理现场，恢复跳过清理。
  - **vault 建立规则（§6.8）**：目标没有 vault → 校验包内 `secrets/.vault/**`（meta/wraps 版本、KDF 上限）后采纳并失效会话；已有同 `vaultId` → 保留目标 vault、跳过包内 vault 文件；不同 `vaultId` → merge `E_CONFLICT`，replace 在 `--yes` 下整体采纳包内 vault。
  - **`--curate`/`--resume` 两阶段**：首次只建待梳理现场，返回 `restoreId` 与 `curationPath`，**两阶段之间不持锁**；AI/用户写 `curation.json` 后 `--resume <restoreId>` 校验绑定（`restoreId`/`packageSha256`/`sourceSetSha256`）再写入；未列出的文件默认 `add`（只加不覆盖，目标已存在则跳过并计数），显式 `skip` 不导入，显式 `replace` 才覆盖；绑定不符 `E_CONFLICT`、现场缺失 `E_NOT_FOUND`、curation 非法 `E_INVALID`，均零写入。
  - **`--offline`**：不依赖 daemon，以独占方式打开数据目录（临时单写者，复用 `daemon.lock`），daemon 未停止则 `E_LOCKED`；支持 `--mode merge|replace`、索引重建、`--curate`/`--resume`；成功后释放锁，daemon 下次启动正常。
  - **写入协调**：replace 全程维护门 + 写锁；merge 逐文件 intent、同样持写锁与维护门（不阻塞读，检索用旧/当前代际）；`notes.*`/`index.*`/`doctor.check`/`share.*`/`kb_*` 在写入期返回 `E_BUSY`，按路径读在 replace 搬移窗口 `E_BUSY`；`backup.*` 不受影响。
  - **灾难恢复（验收 25）**：按 §10.3 的“从文件重建”流程端到端验证：移走 `authority/` → 启动 → `index rebuild --accept-external` 重建权威与索引 → 解锁后 `secret_get` 可读；报告明确回收站/审计/分享历史不可恢复。有备份时验证 `backup import --offline` 的恢复路径。
  - **IPC/CLI**：新增 `backup.import`（§7.4 已定义参数/返回 `{restoreId,mode,counts,curationPath?,awaiting}`，方法未登记，本 change 加法登记）；CLI `grain backup import --from <zip|dir>` / `--resume <restoreId>`、`--mode`、`--on-conflict`、`--curate`、`--offline`、`--yes`。
- **契约同步（实施第一步，先文档后代码）**：§6.8 未明确“merge 覆盖是否入回收站”、`--curate` 的 `add` 在目标已存在时的计数语义、`backup import` 目标已存在/`E_LOCKED` 的错误码；先补 `docs/architecture.md` §6.8/§7.4/§7.5 并加代码常量对照测试。

**明确不做 / 不属于本 change**

- 备份导出（`p2-backup-export`，本 change 依赖其包格式）；同步（`p2-sync-git`）；分享导入/合并（P3）；`disk usage` 配额（`p2-disk-quota`）。
- 不加密备份包、不做增量恢复、不做远端下载、不做 GUI/自动修复；不恢复回收站/审计/分享历史作为灾难恢复的一部分（§10.3 已声明代价）。
- 不改变 `notes/` 写入契约与 frontmatter 格式（导入复用 §5.2 的统一校验/规范化与对象写入）；不新增 MCP 工具。
- 不实现离线模式下的同步/分享/bench。

## Capabilities

### New Capabilities

- `backup-restore`: 备份导入与恢复的对外契约——包读取与严格校验、`restoreId`/现场布局、merge/replace 与冲突策略、journal 相位与崩溃方向、vault 采纳规则、`--curate`/`--resume` 绑定、`--offline` 独占单写者、维护门/`E_BUSY`、错误码与可观察结果。

### Modified Capabilities

- `cli-contract`: 新增 `grain backup import` 命令、选项组合（`--from`/`--resume`/`--mode`/`--on-conflict`/`--curate`/`--offline`/`--yes`）、输出字段与退出码。
- `local-daemon`: 导入期间维护门/写锁与 `E_BUSY` 面；`--offline` 以独占锁临时接管数据目录（daemon 必须已停止，否则 `E_LOCKED`）。
- `crash-recovery`: 新增备份恢复现场的启动收敛（journal 相位前滚/回滚、`curation-pending` 合法现场跳过、未知/损坏保留现场）。

## Impact

- **代码**：新增 `crates/grain-core/src/backup/import/`（读取、校验、journal、merge、replace、curate、offline）；`recovery/`（第 4 步）；`engine`（导入写路径复用 intent/authority/index，replace 的权威重建与索引全量重建）；`protocol.rs`（`backup.import` 登记与类型）；`grain-server/src/ipc.rs`；`grain-cli`（`backup import` 命令与 human）；`layout.rs`（`backup-restore/<restoreId>/`、`backup-<ts>/`、临时目录）；`doctor`（待梳理现场/未完成 replace 报告）。
- **依赖**：复用 `p2-backup-export` 引入的 `zip = "=9.9.0"`（读侧需支持 Zip64）；不新增其它依赖。
- **契约/文档**：先更新 `docs/architecture.md` §6.8/§7.4/§7.5；新增 `docs/p2-backup-restore-acceptance.md`（验收 8/16/17/25）与 `preflight/results/p2-backup-restore/` 证据索引，登记 `docs/README.md`。
- **架构不变量**：Markdown 事实源（replace 后权威从文件重建，不反向覆盖）；单写者（导入持写锁/维护门，离线独占锁）；intent 恢复（merge 逐文件 intent，崩溃后恢复收敛）；索引可重建（replace 全量重建）；密钥不落地（包内 vault 只搬密文，不解明文、不写日志）；MCP stateless 不变。
- **双平台**：Windows（目录搬移遇打开句柄需有界重试/失败回滚、`ReplaceFileW`、ACL/长路径、`backup-<ts>` 命名冲突）；Linux（ext4、目录 fsync、rename 原子性；`/mnt/*` 不支持）。两平台共同行为：包内路径 `/`、zip-slip/符号链接拒绝、NFC+casefold 重复拒绝、错误码与 journal 相位。
- **可验证方式**：验收 8（导出→新目录导入→内容与权威一致）、验收 16（小阈值分包导入、缺卷/坏卷 `E_IO` 零改动）、验收 17（`--offline --curate` 生成现场、`--offline --resume` 完成）、验收 25（移走 authority 后重建 + `secret_get` 可读）、§11.1 故障注入（kill -9 各 journal 相位）、§10.1 备份 replace 中途行、§10.3 权威损坏降级。未验证项：真实 128 GiB 包、50k 级 replace 的 Windows 重启耗时（信息性观测）、真实第二台机器（用两个数据目录模拟，标“模拟”）。
- **未验证项（任务中保留标记）**：4 GiB 以上 Zip64 真包导入（用 `large_file` 单测/小阈值模拟）、跨平台包互导（需 Windows 与 Linux 各跑一次，未跑标 ❌）、Windows 跨会话（P0 环境阻塞沿用）。
- **依赖关系**：必须先落地 `p2-backup-export`（共享 `zip` 依赖与清单/`authority.json` 类型）；`storage.minFreeBytes` 写前检查由 `p2-disk-quota` 提供（本 change 在导入首次写之前复用同一入口，验收前该 change 必须落地）；`p2-sync-git` 与之独立，但两者改动的恢复流程互不覆盖。
