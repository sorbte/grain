# p2-backup-restore 验收报告

> **状态：已完成（46/46 任务实现，双平台门禁通过）。** 本文件对应 OpenSpec change `p2-backup-restore`
> 的任务 10.8，覆盖备份**导入与恢复**的验收：`docs/architecture.md` 验收 **8** 的导入半边、验收 **16**
> 的导入半边、验收 **17**（`--offline --curate/--resume`）、验收 **25**（权威库灾难恢复与 `secret_get`），
> 以及 IPC/CLI（任务 9.1/9.3）、`E_BUSY` 面（9.2）、`doctor`（9.4）、故障注入矩阵（10.5）、双平台门禁与
> 跨平台包互导（10.6）、50k 信息性观测（10.7）。导出（包产出面）与包格式的导出半边属
> `p2-backup-export`，不在本报告结论范围。
>
> 证据等级：✅ 已验证（有运行证据）｜📄 报告文字｜🧮 推算｜❌ 未验证。
> 所有数字来自 `preflight/results/p2-backup-restore/` 下的运行产物（`preflight/p2-backup-restore/`
> 脚本生成，非手填）；复跑入口见 §13。

## 1. 范围与结论

本 change 在阶段 A–E（包读取/严格校验、restore 现场与 journal、merge、replace/回滚、`--curate`/`--resume`、
`--offline`）之上补齐收尾层：`backup.import` IPC 登记与调度、导入期 `E_BUSY` 面、CLI 完整契约、`doctor`
备份恢复 finding，并产出验收 8/16/17/25、故障注入矩阵、双平台/跨平台与 50k 观测证据。

| 验收项 | 结论 | 关键证据 |
|---|---|---|
| 验收 8（导出 → 新目录 merge 导入 → `notes get`/`search`/`vault list`/解锁后 `secret_get` 与包一致） | ✅ | §6.1；`e2e/acceptance8-ipc-merge-<platform>.log` |
| 验收 16（小 `--part-max-bytes` 分包导入；缺卷/坏卷 `E_IO` 零改动） | ✅ | §6.2；`e2e/acceptance16-split-parts-<platform>.log` |
| 验收 17（`--offline --curate` 生成现场、写 curation、`--offline --resume` 完成；两阶段之间崩溃不丢现场） | ✅ | §6.3；`e2e/acceptance17-offline-curate-resume-<platform>.log`、`e2e/acceptance17-curate-between-phases-<platform>.log` |
| 验收 25（移走 `authority/` → `index rebuild --accept-external` → 解锁后 `secret_get` 可读；有备份 `--offline --replace` 恢复） | ✅ | §6.4；`e2e/acceptance25-disaster-recovery-<platform>.log` |
| 任务 9.1（`backup.import` IPC 登记/参数/返回/`offline` 拒绝/curate 不持写锁） | ✅ | §2；`gates/<platform>-tests.log` |
| 任务 9.2（导入期 `E_BUSY` 面、replace 搬移窗口路径读、无“迟到的成功”） | ✅ | §4；`e2e/busy-surface-<platform>.log` |
| 任务 9.3（CLI 全部选项/输出/退出码） | ✅ | §3；`cli_contract` gate + e2e 输出断言 |
| 任务 9.4（`doctor` pending curation/未完成 restore/回滚失败/权威隔离 code 与退出码） | ✅ | §5；doctor 单测 + `e2e/acceptance17-curate-between-phases-<platform>.log` |
| 任务 10.5（replace 各相位 kill -9、merge 中途 kill -9、curate 两阶段之间 crash） | ✅ | §7；`e2e/kill9-*.log` |
| 任务 10.6（双平台 fmt/clippy/test 门禁 + 跨平台包互导） | ✅ | §8；`gates/`、`interop/` |
| 任务 10.7（50k 级 merge/replace 时长与写阻断观测，信息性） | ✅ 信息性 | §9；`scale-50k-<platform>.json` |
| **verify 第 1 轮 C1**（daemon 路径大包 replace/merge/curate-resume 的 watcher 漂移还原） | ✅ 已修复并回归 | §6.5、§14；`e2e/daemon-replace-600-no-drift-<platform>.log` 等 |
| **verify 第 2 轮 W-1**（`--offline` 导入先收敛崩溃 restore 现场，不被下次 daemon 启动静默回滚） | ✅ 已修复并回归 | §15；`e2e/offline-converges-crashed-site-<platform>.log` |
| **post-verify W-2.1**（启动恢复回滚 `secrets/.vault/**` 后失效 daemon 内存 vault 状态） | ✅ 已修复并回归 | §16；`e2e/vault-rollback-session-<platform>.log` |

## 2. IPC `backup.import`（任务 9.1）

- `crates/grain-core/src/protocol.rs`：`IPC_METHODS` 由 43 项加法登记为 **44** 项（新增 `backup.import`，
  只增不改）；新增 `BackupImportParams { from?, resume?, mode?, onConflict?, curate?, offline?, confirm? }`
  （camelCase，缺省字段省略）；`backup.import` 不在 `IPC_EMPTY_PARAMS` 中。
- 返回形状：`ImportResult` 增加 serde 派生与 camelCase（`grain-core/src/backup/import/mod.rs`）：
  `{restoreId, mode, counts, skipped?, curationPath?, awaiting, recoveredAuthority?}`；`awaiting` 恒在
  （`null` 或 `"curation"`），`skipped`/`curationPath`/`recoveredAuthority` 缺省省略，`recoveredAuthority`
  仅在 `--offline` 隔离损坏权威库时为 `true`。
- `grain-server/src/ipc.rs`：`backup.import` dispatch
  - `offline:true` → `E_INVALID`（`data.context.reason: offline_required`，提示先停 daemon 再用
    `grain backup import --offline`），在任何包读取/写入之前；
  - `from` + `resume` 至少一个；daemon 侧要求 `from` 为绝对路径（CLI 已按操作者当前目录解析）；
  - `mode`/`onConflict` 由引擎同一 `ImportMode::parse`/`ConflictPolicy::parse` 解析；
  - **`curate:true` 不持写锁/维护门**：在 blocking pool 上跑 `Engine::import_backup`（只校验并建
    `.grain/backup-restore/<restoreId>/` 现场）；
  - merge/replace/`resume` 走 writer 维护队列（`WriteOp::BackupImport`，`holds_maintenance()` 为真）：
    写锁 + 维护门全长持有，读继续用当前代际。
- 参数映射到引擎请求的逻辑抽成纯函数 `backup_import_request`，单测覆盖：默认 merge、`resume` 单独使用、
  `offline:true` 拒绝、缺 `from`/`resume`、相对 `from` 拒绝、`mode`/`onConflict` 解析与非法值、返回 JSON 形状。
- 验证（均 ✅，见 `gates/<platform>-tests.log`）：
  - `cargo test -p grain-core --lib protocol::tests::backup_import_method_params_and_result_follow_the_contract`
  - `cargo test -p grain-server --lib ipc::tests::backup_import_ipc_method_params_and_result_shape_match_architecture`
  - `cargo test -p grain-core --lib protocol::tests::ipc_methods_match_architecture_table`（§7.4 表格与
    `IPC_METHODS` 双向一致；`DOCUMENTED_PENDING` 已清空）

## 3. CLI `grain backup import`（任务 9.3）

用法（§6.8/§7.1，clap 定义见 `crates/grain-cli/src/lib.rs`）：

```text
grain backup import (--from <zip|dir> | --resume <restoreId>)
    [--mode merge|replace] [--on-conflict ours|theirs|keep-both] [--curate] [--offline] [--yes]
```

- 默认路径：CLI 把 `--from` 解析为绝对路径后调用 `backup.import` IPC（daemon 持有写锁与维护门）；
  `--offline` 在 CLI 进程内经 `OfflineSession`（同一 `daemon.lock` 独占锁）执行，不经 IPC。
- 不注册 `--json`（写命令，传 `--json` 未知选项退 2）；长任务无全局请求超时。
- 人类输出（`commands/backup.rs`）：`restoreId`、`模式`、`包内容`（`notes=`/`secrets=`/`files`）、
  `跳过`、`curationPath`、`等待：curation`、`recoveredAuthority=true` 警告；**不打印正文/密码值**。
- 退出码：成功 0；`E_INVALID`（含 `--mode replace` 无 `--yes`、未知选项）2；`E_CONFLICT`/`E_IO`/
  `E_BUSY`/`E_LOCKED`/`E_NOT_FOUND`/`E_UNSUPPORTED` 3。
- 覆盖分支：`cli_contract` 的 `backup_import_options_and_help_follow_the_contract` 覆盖全部选项解析
  （`--from`/`--resume`/`--mode`/`--on-conflict`/`--curate`/`--offline`/`--yes`、缺省值、`--resume` 单独、
  未知选项退 2、帮助列出全部选项且无 `--json`）；`json_is_rejected_on_write_commands` 覆盖
  `backup import ... --json` 退 2。真实二进制 e2e 断言了成功输出（验收 8/16）、`E_LOCKED`(退 3)、
  `E_CONFLICT`(退 3)、`E_IO`(退 3) 与 `E_BUSY`(退 3) 的人类/退出码行为。`--mode replace` 无 `--yes` 的
  `E_INVALID`/`confirmation_required` 零改动由引擎单测
  `replace::tests::replace_without_confirmation_is_invalid_and_zero_change` 覆盖，`E_INVALID → 退出 2`；
  CLI 进程级 e2e 为 `backup_import_cli_contract_branches`（replace 无 `--yes` 退 2、未知 `--resume` 退 3、
  `--curate --mode replace` 退 2，均零改动，两平台 pass，证据 `e2e/cli-contract-branches-<platform>.log`）。

## 4. 写入协调与 `E_BUSY` 面（任务 9.2）

实现（§6.8「写入阶段」/local-daemon spec）：

- **写锁 + 维护门**：`WriteOp::BackupImport` 是维护队列的长任务（`holds_maintenance()` 为真），全程持有；
  merge 不阻塞读（读走 blocking pool，用当前索引代际），replace 搬移窗口内按路径读 `E_BUSY`。
- **维护队列写命令不排队**：引擎新增 `import_active` 状态，IPC 在提交导入任务**之前**置位（覆盖排队窗口）、
  在响应后清除；`index.rebuild` 与 `doctor.check` 若在导入期间到达 → 立即 `E_BUSY`（`reason: maintenance`），
  不会在导入结束后“迟到成功”。`notes.*`、MCP `kb_*` 等业务写由 writer 维护门按既有语义返回 `E_BUSY`。
  注意：只对 **backup import** 快速失败；启动对账/`index rebuild`/同步窗口等既有维护操作保持原语义
  （`doctor.check` 仍需能报告 degraded 启动）。
- **导入入口不排队（verify W4）**：维护门已被其他长任务（`index rebuild`/同步窗口/启动对账）或另一导入占用时，新的
  `backup.import` 立即返回 `E_BUSY`（`reason: maintenance`），不进入 writer 队列；daemon 级回归在
  `degraded_startup_reconcile_timeout_write_busy_read_old_and_restart` 中断言（启动对账持门期间导入退 3、
  耗时 < 20 s、零文件）。
- **replace 搬移窗口按路径读**：`Engine::replace_move_window_active()` 在 `moving-aside`/`applying`
  期间（直到权威行重建完成）为真，`Engine::get_note`（`notes.get`/MCP `kb_get` 同源）返回 `E_BUSY`
  （`reason: maintenance`），不会把“正在搬移”误报成 `E_NOT_FOUND`；回滚路径同样覆盖。
- e2e 证据（`e2e/busy-surface-<platform>.log`，真二进制 + 真 daemon）：
  - debug-only seam 让 replace 停在 `moving-aside`（`GRAIN_E2E_IMPORT_HOLD`，release 构建不包含）；
  - 暂停期间：`settings set` / `index rebuild` / `doctor check` / `notes get <被搬移路径>` 均退 3 且带
    `E_BUSY`，MCP `kb_store` 返回 `isError=true` + `E_BUSY`；
  - 释放后同一导入完成（退出 0，daemon pid 不变），被拒绝的写没有“迟到成功”：`kb_store` 的标题检索零命中
    （退 1），`settings set` 的值仍是原值；旧 `notes/`/`secrets/` 在 `.grain/backup-<ts>/` 保留。
- 说明：`share.*` 属 P3（本仓库尚未实现 IPC 方法），其写入期 `E_BUSY` 面在 P3 落地时按同一维护门保证；
  `backup.*`（export/import）自身不受导入阻塞语义影响（`backup.export` 仅在自己的快照无法取得时 `E_BUSY`）。

## 5. `doctor` 备份恢复 finding（任务 9.4）

`crates/grain-core/src/doctor.rs` 只读扫描 `.grain/backup-restore/*`、`engine.degraded_reasons()` 与
`.grain/authority-corrupt-*`，稳定 code 见 §7.7（保存于 `BACKUP_RESTORE_DOCTOR_CODES`，与文档由
`backup_restore_doctor_codes_match_architecture` 对照测试双向一致）：

| code | 触发条件 | 建议动作 |
|---|---|---|
| `backup.restore_incomplete` | journal 相位非终态（`staging`/`validated`/`moving-aside`/`applying`/`rebuilding-index`）；已完成/已回滚但现场未清理；现场缺 `journal.json` | 重启 daemon 让启动恢复按相位收敛；未确认前不要手工移动 `notes/`/`secrets/` |
| `backup.curation_pending` | 存在 `curation-pending.json` 的合法待梳理现场（details 含 `fileCount`/`bytes`） | 写 `curation.json` 后 `grain backup import --resume <restoreId>` |
| `backup.rollback_failed` | journal 卡在 `rolling-back`，或恢复记录了 `backup.site_rollback_failed`/`backup.site_forward_failed`/`backup.site_unrecoverable`/`backup.site_cleanup_failed` | 按 `daemon.log` 的 `recovery.backup_site_*` 处理；旧数据在 `.grain/backup-<ts>/`，不得手工删除 |
| `backup.restore_unrecognized` | journal 损坏/未知相位/未来版本，或 `.grain/backup-restore/` 不可扫描 | 不改数据、保留现场，人工检查 |
| `backup.authority_quarantined` | 存在 `--offline` 隔离损坏权威库产生的 `.grain/authority-corrupt-<ts>/`（details 含 count/sample） | 证据永不自动删除，确认权威库已恢复后可人工删除 |

发现任一 issue → `doctor check` 退出 3；报告只读，`--fix-acl` 不改变这些 finding（单测断言）。
验证：`doctor::tests::backup_restore_sites_and_quarantine_are_reported`、
`doctor::tests::backup_restore_doctor_codes_match_architecture`（`gates/<platform>-tests.log`）；
e2e 在 curate 现场保留后断言 `doctor check` 退 3 且 stdout 含 `backup.curation_pending`
（`e2e/acceptance17-curate-between-phases-<platform>.log`）。

## 6. 验收 8/16/17/25 的 e2e 映射（任务 10.1–10.4）

全部用例驱动真实 `grain` 二进制 + 真 daemon（临时数据目录）；默认导入路径走 `backup.import` IPC。

### 6.1 验收 8：导出 → 新目录 IPC merge 导入（10.1）

用例 `backup_import_acceptance8_export_then_ipc_merge_matches_package`
（`e2e/acceptance8-ipc-merge-<platform>.log`）：源数据目录 2 篇笔记 + vault + 1 条密码条目 → 真实
`grain backup export` → 全新数据目录启动 daemon → `grain backup import --from <pkg>`（daemon IPC）：
- 退出 0，stdout 含 `restoreId=`/`模式：merge`/`notes=2`/`secrets=…`；
- 逐篇 `notes get --json` 的 `title/project/body/created/updated` 与源一致；`notes search` 命中 2；
- `vault list --json` 与源条目一致（无需解锁）；锁定态 `secret get` 退 3 `E_AUTH`；解锁后
  `secret get` 读到包内 payload；restore 现场清理，`backup.import` 未重启 daemon。
- 证据行记录包 sha256（见 `e2e-acceptance-<platform>.json` 的 `detail`）。

### 6.2 验收 16：分包导入与缺卷/坏卷零改动（10.2）

用例 `backup_import_acceptance16_split_package_and_corrupt_part_zero_change`
（`e2e/acceptance16-split-parts-<platform>.log`）：
- 两篇 ~700 KiB 笔记 + `--part-max-bytes 1048576` 导出 → `backup.json` 的 `parts` 为 **2** 卷；
- 坏卷（翻转卷中间字节）→ `grain backup import` 退 3 且 stderr 含 `E_IO`；用
  `content_snapshot`（`notes/`+`secrets/` 逐文件 sha256、authority 行、对象名、restore 现场数）
  断言与导入前**完全相等**；
- 缺卷（移走 `part-0002.zip`）→ 同样退 3 `E_IO` 且零改动；
- 修复包后同一目标导入退 0：`notes list` 本地 1 + 包内 2 = 3，两篇包内笔记均可检索、正文匹配；
  成功导入后现场清理。
- 限额口径：单文件/单卷上限按 §6.8（单文件 64 MiB、单卷 `backup.partMaxBytes`）；本用例用最小
  `--part-max-bytes` 模拟分包，不造 2 GiB 真包（❌ 见 §12）。

### 6.3 验收 17：`--offline --curate` / `--offline --resume`（10.3）

两个用例（均真二进制、`--offline` 在 CLI 进程内以 `daemon.lock` 独占执行）：
- `backup_curate_two_phase_between_daemon_actions_and_resume`
  （`e2e/acceptance17-offline-curate-resume-<platform>.log`）：`--offline --curate` 生成待梳理现场并返回
  `restoreId`/`curationPath`/`等待：curation`，用户数据与 authority 行零改动；两阶段之间 daemon 可启动、
  可写新笔记；写 `curation.json`（含绑定 `restoreId`/`packageSha256`/`sourceSetSha256`）后
  `--offline --resume` 完成导入（`add` 只加不覆盖、显式 `skip` 不导入、`skipped=1`），现场清理；
  再次启动 daemon 不重复恢复。
- `backup_curate_kill_9_between_phases_preserves_pending`（10.5，同时覆盖验收 17 的崩溃面）：
  phase 1 写完 `curation-pending.json` 后 kill -9 → 启动恢复保留 pending 现场（用户数据零改动）、
  `doctor check` 退 3 报 `backup.curation_pending`；补写 curation 后 `--offline --resume` 完成，
  笔记可检索。

### 6.4 验收 25：权威库灾难恢复与 `secret_get`（10.4）

用例 `backup_import_acceptance25_authority_disaster_recovery`
（`e2e/acceptance25-disaster-recovery-<platform>.log`）覆盖两条路径：
- **无备份**：源数据目录（1 篇笔记 + vault + 1 条密码条目）冷拷贝 → 移走 `.grain/authority/`（保留在
  数据目录外作为证据）→ 启动 daemon（初始化空权威库）→ `grain index rebuild --accept-external`：
  `index status` 的 `rowCount=1`、`secretCount=1`，检索命中；解锁后 `secret get` 读到原 payload
  （`secrets/.vault` 未动，密文条目被收编为对象）。
- **有备份**：冷拷贝后写入损坏的 `authority.db` → `grain backup import --offline --mode replace --yes`：
  退出 0 且报告 `recoveredAuthority=true`，`.grain/authority-corrupt-<ts>/` 隔离证据保留；启动 daemon 后
  笔记/检索正确，解锁后 `secret get` 可读，旧数据在 `.grain/backup-<ts>/` 保留。
- **历史不可恢复（§10.3 声明的代价）**：上述从文件重建/从包恢复的路径**不恢复**回收站、审计链、
  漂移留证、分享登记等历史；`index rebuild --accept-external` 也不恢复 trash/audit。本报告与
  `docs/architecture.md` §10.3 一致，验收 25 的“报告明确历史不可恢复”由本节声明。

### 6.5 verify 第 1 轮 C1 回归：daemon 路径大包导入的 watcher 漂移（数据完整性）

**根因（verify 独立复现）**：daemon 路径 `backup import --mode replace` 搬移整个 `notes/`/`secrets/` 目录
时不产生 per-file intent；watcher 只检查 `Engine::maintenance_active()`，而 writer 的 `WriteOp::BackupImport`
只抬 server 侧维护门、IPC 设置的是 `import_active`，watcher 两个都不看 → watcher 把“磁盘已是包内容、
authority 仍是旧行”的窗口判成外部漂移，用 objects 旧字节 `drift.restore` 覆盖新树；命令仍 exit 0 并记
`import.replace_completed`（verify 复现参数：600 篇、13 s，结果 481/600 与 465/600 为包内容、119/135 篇
旧内容、244 次 `drift.restored`、2 个 drift 证据目录）。

**修复（组合拳）**：

1. watcher 在整个导入窗口退出复算：`Engine::reconcile_paths`、`Engine::startup_reconcile` 与
   `watch::run_full_scan` 的跳过条件扩为
   `maintenance_active() || import_active() || replace_move_window_active()`；`import_active` 由 IPC 在
   **入队前**置位、响应后清除（覆盖排队+执行），`replace_move_window` 覆盖 replace 搬移/落位窗口。
2. writer 的 `WriteOp::BackupImport` 执行窗口同时抬 `Engine::set_maintenance(true)`（防御性双保险）。
3. 新导入入口在维护门被其他长任务占用时立即 `E_BUSY`（W4），不排队成“迟到的成功”。

**回归 e2e（daemon 路径，debug hold seam `GRAIN_E2E_IMPORT_HOLD` 把窗口撑到 >2×`watch.debounceMs=50`）**：

| 用例 | 场景 | 断言 | 实测 |
|---|---|---|---|
| `backup_daemon_replace_600_notes_no_watcher_drift` | 600 篇同名不同内容 → daemon `--mode replace --yes`，hold 在 `applying`（包已落位、authority 仍旧） | 逐文件字节=包（600/600）、authority 行=包 sha、`notes get`/`search` 命中包内容、旧-only 文件消失、**无 `drift.restored`、无 drift 证据目录**、`import.replace_completed`=1、搬移窗口 `notes.get`=E_BUSY | Windows **45,606 ms** / Linux **40,174 ms**（两平台 600/600 文件+authority 与包一致，`drift.restored`=0、drift 证据目录=0） |
| `backup_daemon_merge_600_reads_and_no_watcher_drift` | 600 篇同名不同内容 → daemon merge `--on-conflict theirs`，hold 在首文件写入后 | 写入期 `notes list`/`notes search`/`notes get`（含 MCP `kb_search`）可用且无半写入；完成后 600 篇=包内容、未触及本地笔记不变、**无 drift 记录/证据** | Windows **67,814 ms** / Linux **75,638 ms**（写入期读可用、无半写入、`drift.restored`=0） |
| `backup_daemon_curate_resume_100_no_watcher_drift` | daemon `--curate` 现场 + `--resume` 100 篇，hold 在 resume 写阶段 | 写入期读可用、完成后 100 篇内容正确（`add` 注入 provenance）、现场清理、**无 drift 记录/证据** | Windows **27,579 ms** / Linux **17,505 ms**（`drift.restored`=0、现场清理） |
| 单测 `engine::maintenance::tests::reconcile_skips_the_whole_import_window` | `import_active`/`replace_move_window` 置位时手工外部改动 | `reconcile_paths`/`startup_reconcile` 返回 checked=0、工作区不被还原、无 drift 证据；清除后可正常漂移还原 | ✅ |
| 单测 `backup_daemon_*` 相关 writer/CLI | — | 见 `gates/<platform>-tests.log` | ✅ |
| verify 第 2 轮 W-1：`backup_offline_converges_crashed_restore_site_before_import` | applying 崩溃现场 → offline replace 先收敛 → daemon start 不回滚 | 新导入仍在、无 `recovery.backup_site_rolled_back`、doctor 无未收敛提示 | Windows **26,822 ms** / Linux **9,454 ms** |
| post-verify W-2.1：`backup_vault_rollback_restores_vault_session_in_running_daemon` | 旧 vault 目标 + 新 vault 包在 applying 崩溃 → daemon 启动恢复回滚 | 不重启即旧 vaultId、旧密码解锁/`secret_get`、新条目消失、`rolled_back` 恰好一次 | Windows **28,367 ms** / Linux **4,508 ms** |

另：Windows 大 merge 在 600 文件覆盖时暴露既有原子替换重试缺口（`ERROR_UNABLE_TO_REMOVE_REPLACED` 1175
未列入 transient 退避），已把 1175 纳入 `platform::is_transient` 的有界重试（单测
`unable_to_remove_replaced_is_transient`），避免一次性扫描句柄导致整个 merge 失败。

## 7. 故障注入矩阵（任务 10.5）

### 7.1 replace 各相位 kill -9

用例 `backup_replace_kill_9_phase_matrix_converges`（`e2e/kill9-replace-phase-matrix-<platform>.log`）：
子进程运行真实 replace writer，debug-only seam（`GRAIN_E2E_REPLACE_PAUSE`）在每个持久化相位停住后
`taskkill /F` / `kill -9`，再由真 daemon 启动恢复收敛：

| 崩溃相位 | 恢复方向 | 断言 |
|---|---|---|
| `staging` | 清理残留 | 旧数据字节不变、包内容未落位、无 marker、未索引 |
| `validated` | 清理残留 | 同上 |
| `moving-aside` | 回滚 | 旧数据移回且字节一致、新数据删除、无 marker、包内容未索引 |
| `applying` | 回滚 | 同上 |
| `rebuilding-index` | 前滚 | 包内容保留、`marker.json` 写入、检索命中、旧数据在 `backup-<ts>/` |
| `rolling-back`（`GRAIN_E2E_REPLACE_FAIL=after-landing` 注入后再 kill） | 回滚 | 旧数据移回、新数据删除、无 marker |
| `completed` | 清理残留 | 包内容与 marker 保留、旧数据保留、现场清理 |

每个相位还断言：恢复后 journal 收敛、现场清理、authority 行与最终工作树一致、第二次启动不重复收敛
（日志中 `recovery.backup_site_*` 计数不变）。

### 7.2 merge 中途 kill -9

用例 `backup_merge_kill_9_mid_import_converges_then_resumes`（`e2e/kill9-merge-mid-import-<platform>.log`）：
`grain backup import --offline` 在写第 1 个文件后 kill -9（`GRAIN_E2E_MERGE_PAUSE`）→ 启动 daemon 恢复：
- 现场清理、启动恢复无失败；authority 行与磁盘笔记**逐条一致**（含 sha256），无半写入笔记；
  崩溃时最多只写入第一项（1–2 篇）；
- 重试不带 `--on-conflict` → 退 3 `E_CONFLICT`（不静默覆盖已导入的 provenance 字节）；
- 带 `--on-conflict ours` 重试 → 退 0，总计 local+2 篇、无重复行、两篇包内笔记各命中一次。

### 7.3 curate 两阶段之间 crash

见 §6.3 的 `backup_curate_kill_9_between_phases_preserves_pending`（`e2e/acceptance17-curate-between-phases-<platform>.log`）。

## 8. 双平台门禁与跨平台包互导（任务 10.6）

### 8.1 质量门禁（两平台各一次）

口径（与 `p2-backup-export` 相同的等价口径，逐 target 串行，见 `gates/<platform>-summary.txt` 头部）：
`cargo fmt --all --check`、clippy（Windows 标准入口失败时用文档等价
`RUSTC_WORKSPACE_WRAPPER=<clippy-driver> RUSTFLAGS='-D warnings' cargo check --workspace --all-targets`）、
`cargo test --all-targets` 等价序列（grain-core/grain-server/grain-cli lib、`cli_contract`、`vault_cli_e2e`、
`e2e_acceptance`）。

| 门禁 | Windows 11 x64 | Linux x64（WSL Ubuntu 22.04, ext4） |
|---|---|---|
| `cargo fmt --all --check` | ✅ pass | ✅ pass |
| clippy `-D warnings` | ✅ pass（标准入口 `exit 101` 由既有 MSVC/link 环境限制，等价入口 `exit 0`；两次尝试都记录在 `gates/windows-x64-clippy.log`） | ✅ pass（标准入口） |
| `grain-core` lib | ✅ 813 passed / 1 ignored | ✅ 812 passed / 1 ignored（差异 1 = Windows-only 的 `unable_to_remove_replaced_is_transient`） |
| `grain-server` lib | ✅ 75 passed / 2 ignored | ✅ 75 passed / 2 ignored |
| `grain-cli` lib | ✅ 62 passed | ✅ 62 passed |
| `cli_contract` | ✅ 18 passed / 4 ignored | ✅ 18 passed / 4 ignored |
| `vault_cli_e2e` | ✅ 2 passed | ✅ 2 passed |
| `e2e_acceptance`（全量，串行） | ✅ 59 passed / 3 ignored | ✅ 59 passed / 3 ignored |
| 二进制 sha256（采集结束时实际被进程级测试使用的产物） | `f688c3e29b5dbb65c5555f40eb5d044152be9ac22afd460ad8ebe23b613e32eb` | `ec6b567f3ac51a65662e252c525017741201c8ac5634c7f21ae2924a6889d7ed` |
| 二进制 provenance（S-4/W-2.2） | `grainBinSha256AtStart=f2277467…`；`cargo 1.100.1`/`rustc 1.100.1`；构建命令 `cargo build -p grain`；仅互导重跑会保留完整 run 的 provenance | `grainBinSha256AtStart=ada4c119…`；同工具链 |

全量 `e2e_acceptance` 中新增/修改的 phase F 用例在两平台均通过（`e2e-acceptance-<platform>.json` 的
`acceptance` 映射：8/16/17/25、`e-busy`、`fault-injection`、`ipc-offline-lock` 全部 `pass`）。
`grain-cli lib` 的 62 与 `cli_contract` 的 18 passed 覆盖 `backup import` 解析分支与 `--json` 退 2；
`grain-server lib` 的 75 含新增 `backup_import_ipc_method_params_and_result_shape_match_architecture`。

### 8.2 跨平台包互导（Windows 导→Linux 入、Linux 导→Windows 入）

脚本在两个平台各构造同一逻辑内容的数据目录（1 篇固定字节笔记 + vault + 1 条密码条目），用真实
`grain backup export` 产出单包，交换后由对方平台用真实 `grain backup import`（daemon IPC 路径，见
`interop/<platform>-import.json`）导入并逐项验证：

| 方向 | 包 sha256 | 笔记内容 sha256（两包相同 ⇒ 内容确定性） | 导入侧验证 |
|---|---|---|---|
| Windows → Linux | `63fe530ce30de768338f6fe17d94debf53a053dad0969ea0c70544e57c1cb7ab` | `b317ffa90af4b36d497c4d45965ee006a246b0324aa5392988b7ce2fdd0f67a2`（两平台导出的 `notes/grain/interop.md` 哈希一致） | Linux `interop/linux-x64-import.json`：`result=pass`、`counterpartSha256` 与上表一致、正文 marker 一致、解锁后 `secret get` payload 一致；导入后 `secrets/Interop Secret.md` 密文 sha256=`86b1d740c52cd2d13f550a96003c632f943658706bd2e71ef39fc4d62226dda7` **等于** Windows 包内同一文件哈希（密文字节跨平台原样保留） |
| Linux → Windows | `b371be3fd2148ea743c55aa406d4c29c42b7dccad4a6eccd9fd5f45c7277efd6` | 同上 `b317ffa9…` | Windows `interop/windows-x64-import.json`：`result=pass`、`counterpartSha256` 与上表一致、正文 marker 一致、解锁后 `secret get` payload 一致；导入后密文 sha256=`3a011532ee97aa3bfa1c52a4cb6fbcd33849fd8ae1afa286cff3248be530102c` **等于** Linux 包内同一文件哈希 |

说明：两个方向各自使用本机新建的 vault，因此包内 `.vault` wrap 的随机字节不同、包 sha256 不同（预期）；
笔记内容按固定字节生成，故两个平台导出的笔记内容哈希相同（跨平台内容一致）。互导验收不比较“包字节相同”，
而是比较“导入后内容/密文字节与对方包一致”，与 §6.8 的确定性导出条款互补。


## 9. 50k 级 merge/replace 信息性观测（任务 10.7）

用例 `scale_50k_restore_observation`（`--ignored` 显式运行；`scale-50k-<platform>.json`）。**信息性，无预算**：

- 口径：引擎入口 `Engine::import_merge` / `Engine::import_replace`（与 `--offline` 同一代码路径，不含 IPC
  开销），`std::time::Instant` 包裹整个调用；临时数据目录；维护门在整个导入期间持有，因此 merge 时长即
  **写阻断窗口上界**（daemon 路径还要加 IPC/排队开销）；`protocol` 字段记录于 JSON。
- **50k 文件包不可表示**：`§6.8` 文件数上限 20000，因此观测分为“50k 笔记目标目录上的 merge（10 文件小包）”
  与“合法上限 20000 文件包的 replace（含全量索引重建）”；`fileLimit` 字段明确记录，不伪造 50k 文件包。
- 结果（两平台各一次，`observedAt` 见 JSON）：

| 指标 | Windows 11 x64 | Linux x64（WSL2, 4 vCPU） |
|---|---|---|
| merge：目标笔记数 / 目标字节 | 50000 / 6,477,780 | 50000 / 6,477,780 |
| merge：包文件数 / 字节 | 10 / 1,160 | 10 / 1,160 |
| merge：耗时（写阻断上界） | **2,540 ms** | **2,456 ms** |
| merge：写入计数 / indexStale | 10 / true（目标目录为纯 authority 种子、无既有索引代际，仅信息性） | 10 / true（同左） |
| replace：包文件数 / 字节 | 20000 / 6,068,912 | 20000 / 6,068,914 |
| replace：目标本地笔记数 | 100 | 100 |
| replace：耗时（含目录换位 + 权威重建 + 全量索引重建） | **266,761 ms**（≈266.8 s） | **366,284 ms**（≈366.3 s） |
| replace：`backup-<ts>/` 创建 | true | true |

结论（信息性）：50k 目标上的 merge（10 文件）为秒级；20000 文件 replace 的主成本是权威/索引全量重建，
Windows 约 4.4 min、WSL 4 vCPU 约 6.1 min。该数字只说明规模量级与“写阻断与包规模成正比”的既有设计口径，
不构成 §9.1 预算，也不支持与原型 schema 数字对比。


## 10. 数据安全语义

- **`backup-<ts>/` 永不自动删除**：replace 前的旧 `notes/`/`secrets/` 移入 `.grain/backup-<ts>/`（含
  `marker.json`），成功后仍保留，供人工回退；故障注入矩阵的每个相位都断言该目录数量符合预期且不被删除。
- **失败不破坏旧包/旧数据**：导入校验失败（清单/卷/解包/authority/现场）在第一次用户数据写之前失败，
  零改动且清理临时现场（任务 2.x 单测 + 验收 16 e2e）；replace 失败走 journal 回滚并保留现场与旧数据，
  回滚失败时 `health` 降级、`doctor` 报 `backup.rollback_failed`，绝不报告成功。
- **不泄露密钥/明文**：导入只搬运 `secrets/*.md` 密文与 vault 文件，不解密、不入日志；CLI/JSON 输出不含
  payload；`recoveredAuthority` 只报告隔离目录名（不含绝对路径）。
- **单写者**：daemon 路径全程写锁 + 维护门；`--offline` 用同一 `daemon.lock`，daemon 运行中返回 `E_LOCKED`
  且不改动（e2e `ipc-vs-offline-lock`）。
- **跨平台一致**：包内路径 `/`、NFC、拒绝 `..`/绝对路径/反斜杠/符号链接/大小写+NFC 重复的规则两平台相同
  （阶段 A 单测 + 跨平台互导 e2e）。

## 11. 契约同步

本 change 对 `docs/architecture.md` 的同步修改（先文档后代码）：

- §6.8：导入 CLI 用法补全选项；写入阶段明确 `backup.import` 全程维护门、`--curate` 不持写锁、维护队列写命令快速失败；
  并按 verify 第 1 轮补充：watcher/对账在整个导入窗口必须跳过（不得把目录搬移判为外部漂移并 `drift.restore` 覆盖新树）、
  新导入在维护门被其它长任务占用时立即 `E_BUSY`、`syncWindow` 卡住时 merge/replace/resume 均 `E_BUSY` 零改动。
- §7.4：`backup.import` 由“见任务 9.1”改为正式登记，补充 daemon 侧 `offline:true` → `E_INVALID`
  （`offline_required`）、curate/resume 调度与“快速失败不排队”语义；返回字段 `skipped?`/
  `curationPath?`/`recoveredAuthority?` 的省略规则。
- §7.5：备份导入段新增 `offline_required` reason（daemon 收到 `offline:true`）。
- §7.7：新增 `doctor check` 的备份恢复 finding code 固定集合（§5 的 5 个 code）。
- §10.3：新增“备份 restore 现场未收敛”与“`--offline` 隔离的损坏权威库”两行行为说明。
- 代码对照测试：`protocol::tests::ipc_methods_match_architecture_table`（§7.4 ↔ `IPC_METHODS`）、
  `backup::import::tests::import_reason_set_matches_architecture`（§7.5 ↔ `import::REASONS`）、
  `doctor::tests::backup_restore_doctor_codes_match_architecture`（§7.7 ↔ `BACKUP_RESTORE_DOCTOR_CODES`）。

## 12. 未验证项与残余风险

| 项 | 状态 | 说明 |
|---|---|---|
| 真实 >2 GiB 单卷 / >4 GiB Zip64 真包导入 | ❌ | 用最小 `--part-max-bytes` 模拟分包（验收 16）；读取端 Zip64 支持在阶段 A 单测覆盖，真实 4 GiB 真包未造 |
| 真实第二台机器 / 跨机器恢复 | ❌ | 用两个数据目录模拟（验收 8/25），未在第二台机器执行 |
| Windows 跨会话/RDP、真实主机掉电 | ❌ | P0 已知环境阻塞沿用（`docs/dual-platform-report.md`） |
| 24 h soak | ❌ 延期 P4 | 按 §13 不属本轮退出标准 |
| `share.*` 的导入期 `E_BUSY` 面 | ❌ | share 属 P3，本仓库尚未实现对应 IPC 方法 |
| 50k 包文件导入 | ❌ 契约不允许 | `§6.8` 文件数上限 20000；50k 观测口径见 §9，不伪造 50k 文件包 |
| 失败 `--yes` 重导不破坏旧包 | ✅（导出 change 证据） | `p2-backup-export` 已覆盖；本 change 不改变导出写路径 |
| Windows 启动对账/就绪窗口与业务写的既有竞态 | 📄 观察 | 门禁重跑中曾出现启动就绪窗口 `E_BUSY` 抖动（`grain-server` 的 export-hold 用例、Linux `vault_cli_e2e` 各一次；均为 `/health.ready` 先于启动对账完成发布的既有 P0 语义，重跑通过，与本 change 无关） |

## 13. 复跑与证据索引

```powershell
# Windows（仓库根；门禁 + 验收/故障 e2e + 跨平台导出 + 50k 观测）
pwsh -File preflight/p2-backup-restore/collect-evidence.ps1
```

```bash
# Linux/WSL（ext4 工作副本；不要在 /mnt/* 下构建或建数据目录）
SKIP_GATES=0 SKIP_E2E=0 SKIP_INTEROP=0 SKIP_SCALE=0 \
  bash preflight/p2-backup-restore/collect-evidence.sh
```

跨平台互导需两平台各跑一次并共用 `INTEROP_DIR`（见 `preflight/p2-backup-restore/README.md`）。
证据文件清单与逐文件说明见 [`../preflight/results/p2-backup-restore/README.md`](../preflight/results/p2-backup-restore/README.md)。
所有数字由脚本从真实运行日志/JSON 生成；**未跑项标 ❌**，不得手改证据（`AGENTS.md` §2/§6）。

## 14. verify 第 1 轮修复对照

| 编号 | 问题 | 处理 |
|---|---|---|
| **C1（CRITICAL）** | daemon 路径大包 replace/merge 与 watcher 漂移还原竞态，旧对象覆盖新树且命令仍成功 | ✅ 已修复并回归（§6.5）；watcher 全窗口跳过 + writer 抬 engine 维护标志 + 入口不排队；新增 4 个 daemon 级大包 e2e + 2 个单测；大 merge 的 Windows 1175 原子替换重试缺口一并修复 |
| W1 | `import_replace` 未在首写前检查卡住的 `syncWindow` | ✅ `import_replace` 在 `confirm` 后、`ensure_write_space` 前调用 `ensure_sync_window_writable()`（只在写入口，不在回滚/前滚路径）；单测 `replace_rejects_stuck_sync_window_with_zero_change`（merge 同入口一并断言 `window_stuck` 零改动） |
| W2 | `skipped` 在 0 时仍输出 `Some(0)`，与 §7.4 不一致 | ✅ merge 与 curate resume 均改为仅在 `>0` 时 `Some`；更新单测断言（`replace_tests`/`curate_tests`），CLI 人类输出在 0 跳过时不再打印“跳过：0” |
| W3 | `--resume` 的 `counts.secrets` 未计入 `secrets/.vault/**` | ✅ `package_counts` 改为与 manifest 同口径（`notes/**` 为 notes，其余内容条目为 secrets）；含 vault 的 resume 测试断言 `files=4, notes=1, secrets=3` |
| W4 | 维护门被其他长任务占用时新 import 会排队（迟到的成功） | ✅ IPC 新增 `import_entry_busy`（server gate / engine maintenance / import_active）→ 立即 `E_BUSY`；daemon 级回归：degraded 启动对账持门期间导入退 3、<20 s、零文件 |
| W5 | “Merge does not block reads” 缺少直接测试 | ✅ `backup_daemon_merge_600_reads_and_no_watcher_drift`：merge 写入期 `notes list/search/get` + MCP `kb_search` 成功、无半写入、无 drift 记录 |
| S3 | 回滚幂等/缺域目录时错误 `rolled-back` | ✅ 防护：`moving-aside` 回滚时若 journal 记录已搬移但 live 与 `backup-<ts>/` 都不存在 → `E_IO` 保留现场、不标 `rolled-back`；单测 `rollback_refuses_domain_missing_on_both_sides` |
| S4 | `doctor` 用 `starts_with("backup.")` 过滤可能把未知 reason 当失败 | ✅ 改为只匹配文档化的 4 个 `backup.site_*` 恢复原因（`BACKUP_MAINTENANCE_REASONS`）；单测断言未知 `backup.*` 不产生 finding |
| S5 | collector summary 中 clippy 两入口 exit code 自相矛盾 | ✅ 保留标准入口 exit 并在 summary/detail 中分开打印（本次重采 evidence 使用修复后的脚本） |
| S6 | sanitizer 未覆盖工具链/Program Files 路径 | ✅ ps1 sanitizer 增加 `.rustup`/`.cargo`/`C:\Program Files*`/`Common`/`Windows`，README 措辞同步 |
| S7 | 缺少 CLI 进程级错误分支 e2e | ✅ `backup_import_cli_contract_branches`：replace 无 `--yes` 退 2、未知 `--resume` 退 3 `E_NOT_FOUND`、`--curate --mode replace` 退 2，均零改动且不创建 `backup-<ts>` |
| S1 | design 模块布局与实现差异 | 计划层由主会话 `update-change` 处理（本报告不改 proposal/specs/design 计划文本） |
| S2 | 导入前未收敛 intent 的前置处理 | ✅ 代码已补：`import_backup` 在 merge/replace/resume 入口检查 `authority().intents()`，非空 → `E_BUSY`（`reason: maintenance`，提示重启 daemon 收敛）零改动；单测 `import_rejects_unconverged_intents_with_zero_change`（收敛后导入成功）。design 文本若需同步由主会话处理 |
## 15. verify 第 2 轮修复对照

| 编号 | 问题 | 处理 |
|---|---|---|
| **W-1（WARNING，数据安全）** | `--offline` 导入不收敛数据目录中未完成的 restore 现场：导入成功返回后，下次 `daemon start` 的启动恢复按旧 journal 把本次导入静默回滚（旧数据恢复、新内容删除），doctor 无提示 | ✅ `OfflineSession::open` 在持独占锁后、接受导入前执行与 daemon 启动恢复**完全同一实现**的现场收敛（`recovery::backup::converge_sites` + `complete_forward_sites`，幂等）：`moving-aside`/`applying`/`rolling-back` 回滚、`rebuilding-index` 前滚、`staging`/`validated`/完成现场清理、`curation-pending.json` 保留。存在无法收敛的现场（journal 损坏/未知相位/回滚失败）→ `E_IO`（`restore_site`）保留现场并提示先 `grain daemon start`，**不在未收敛现场上报告导入成功**；锁在拒绝时释放。语义已写入 `docs/architecture.md` §6.8/§10.3。回归：单测 `offline_session_converges_crashed_restore_site_before_import`、`offline_session_refuses_unconverged_restore_site_without_data_change`；真二进制 e2e `backup_offline_converges_crashed_restore_site_before_import`（构造 `applying` 崩溃现场 → offline replace → daemon start 断言新导入仍在、无 `recovery.backup_site_rolled_back`、doctor 无未收敛提示；Windows 26.8 s / Linux 9.5 s） |
| **S-1** | 导入已置位但 writer 尚未取出时，普通写可能被受理并在导入后执行（窄窗口） | ✅ IPC 在设置 `import_active` / 提交维护任务**之前**先抬 writer 维护门（响应后放下），普通写在整个排队+执行窗口立即 `E_BUSY`；维护任务保留已抬起的门（恢复前值）。回归：既有 `backup_import_busy_surface_and_no_late_success`（E_BUSY 且无迟到成功）+ 门禁重跑 |
| **S-2** | `recovery/backup.rs` 模块文档仍写“writers 未实现” | ✅ 更新为“writers 在 `backup::import`，本模块只做启动扫描并调用共享 rollback/forward 实现；同一收敛被 `--offline` 复用（W-1）” |
| **S-3** | 验收报告 §3 称 replace 无 `--yes` 未做 CLI 进程级 e2e | ✅ 改为引用 `backup_import_cli_contract_branches`（两平台 pass） |
| **S-4** | `run-<platform>.json` 的 `grainBinSha256` 与另次 `cargo build` 产物不一致，provenance 不可复现 | ✅ collector 新增 `grainBinSha256AtStart`、`grainBuildCommand`、`cargoVersion`、`rustcVersion`、`grainBinProjectPath`；README 说明哈希对应采集时的二进制、之后重新构建可能不同不改证据；本次重采的 run JSON 已含这些字段 |
| **S-5** | collector README 互导示例含本机绝对路径 | ✅ 改为 `<repo>/preflight/results/...` 占位，并说明 WSL 下以 `/mnt/<drive>/...` 可见、本机盘符/路径不入库 |
## 16. post-verify（归档前）修复对照

| 编号 | 问题 | 处理 |
|---|---|---|
| **W-2.1** | 启动恢复/进程内回滚恢复了旧 `secrets/.vault/**`，但没有失效 `Engine::open` 时缓存的 `VaultManager`（meta/vaultId/wraps）；同进程 `vault status`/`unlock`/`secret_get` 会停留在被放弃的新 vault，直到 daemon 重启（无数据丢失但密码库表面行为错误） | ✅ `rollback_replace_site_inner` 在恢复 `notes/`+`secrets/` 目录并 fsync 后调用 `engine.invalidate_vault_session()`（覆盖 moving-aside/applying/rolling-back 的回滚）。前滚路径不需要：`rebuilding-index` 阶段包树（含 vault）已落位、崩溃前后 `Engine::open` 缓存的就是新 vault，恢复不搬移 `secrets/`。单测 `rollback_restores_old_vault_and_invalidates_cached_session`：真实旧/新 vault 的 applying 崩溃现场 → 新 Engine 缓存新 vault → 共享回滚后断言 vaultId=旧、旧密码 unlock 成功、旧 `secret_get` 可读、新条目已消失。真二进制 e2e `backup_vault_rollback_restores_vault_session_in_running_daemon`：目标旧 vault+secret，包内新 vault+secret，replace 在 `applying` 被 kill → daemon 启动恢复回滚 → **不重启**即 `vault status` 报旧 vaultId、旧密码解锁并读到旧 secret、新条目 `E_NOT_FOUND`、`recovery.backup_site_rolled_back` 恰好一次 |
| **W-2.2** | `run-<platform>.json` 的 provenance 被 `-SkipGates` 互导重跑覆盖（`grainBinSha256AtStart` 与报告不一致） | ✅ collector 在 Skip 模式下像保留 gates/scale 一样保留上次完整 run 的 provenance（`grainBinSha256AtStart`/`grainBuildCommand`/`cargoVersion`/`rustcVersion`/`grainBinProjectPath`），结束哈希仍记录当前二进制；本次完整重采后报告 §8.1 与 JSON 一致：Windows 结束哈希 `f688c3e2…`/起始 `f2277467…`，Linux `ec6b567f…`/`ada4c119…`；互导重跑不再覆盖 provenance |
| **S-1** | `backup/import/seam.rs` 在 release 构建有 dead_code 警告（`HOLD_POLL`/`HOLD_MAX`/`crash_seam`） | ✅ 常量改为 `#[cfg(debug_assertions)]`，删除仅内部使用且 release 无调用的 `crash_seam` release 桩；`cargo check --release -p grain-core` 无 dead_code 警告 |
| **S-2** | collector 脚本/README 仍含本机绝对路径 | ✅ `collect-evidence.sh` 注释与结果 README 统一为 `<repo>` / `/mnt/<drive>` 占位 |
| **S-4** | 并发双导入入口 check 与置位非原子（TOCTOU） | ✅ `Engine::try_begin_import`（engine state 锁内 compare-and-set；维护门也拒绝）+ `end_import`，IPC 用它原子占用唯一导入槽；单测 `import_slot_is_claimed_atomically_once`（8 线程并发恰好 1 个成功、释放后可复用、维护门拒绝）；e2e busy 用例新增“导入进行中第二次 import 立即 `E_BUSY`” |