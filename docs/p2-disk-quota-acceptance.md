# P2 磁盘配额（`p2-disk-quota`）验收报告

本报告记录 **P2 里程碑磁盘配额与写前剩余空间保护**（OpenSpec change `p2-disk-quota`）的实现范围、
验收映射、证据等级与未验证项。实现契约以 `docs/architecture.md`（§7.4/§7.7/§10.2/§13/附录 A）与
`openspec/changes/p2-disk-quota/{proposal,design,specs,tasks}.md` 为准。

> 证据等级：✅ 已验证（有本次运行证据）/ 📄 报告文字（依据代码或文档，未单独运行）/ 🧮 推算 / ❌ 未验证。
> 证据根目录：[`preflight/results/p2-disk-quota/`](../preflight/results/p2-disk-quota/README.md)
> （文件清单与复跑命令见其 `README.md`）。证据只记录通用公开信息：本机绝对路径、用户名、
> 本地 toolchain 安装路径等在执行时被脱敏为 `<path>`/`<home>`/`<user>` 占位符（AGENTS §3）。
> 所有验证使用临时数据目录，未读写真实用户 vault/notes/secrets。
>
> **provenance**：本轮证据来自 **base commit `0ad072a` + 未提交工作树**（`summary.json` 记录
> `sourceBaseCommit=0ad072a`、`worktreeDirty=true`）；`sourceBaseCommit` 不是最终实现内容的提交标识，
> 归档/提交后如需对应版本证据应重跑采集脚本。

## 1. 交付内容（摘要）

| 层 | 内容 |
|---|---|
| `grain-core::storage::quota`（新增） | 单一来源 `QuotaReport{trash,drift,storage,backup}` + `CategoryQuota`/`StorageQuota`/`BackupLimits` + `is_over()`；`over = maxBytes>0 && usedBytes>maxBytes`、`below = minFreeBytes>0 && freeBytes<minFreeBytes`；`backup` 只展示不参与超限；稳定常量（quota 字段名、doctor finding code、`disk_full`、`disk_space.unknown`）与「文档—代码」对照测试 |
| `disk usage`（`DiskUsage`/`engine/read.rs`） | 既有 12 字段不变，只增 `quota`；复用已算出的 trash/drift/free 字节数（不重复遍历）；限额取**有效设置**（`settings set` 立即生效）；free 探测失败沿用既有 `freeBytes=0` 且不判 `below` |
| `grain-cli::human` | `disk usage` 人类输出展示生效限额；超限行标 `over limit` + `grain trash purge`/`grain drift purge`；低空间标 `below limit` + 释放空间/调低阈值；健康输出无标记；与 JSON 同源 |
| `doctor check` | 新增稳定 finding `drift_over_limit`（`bytes/maxBytes/keepDays` + 建议）与 `free_space_low`（`freeBytes/minFreeBytes`）；保留 `trash_over_limit`；只读、`--fix-acl` 不改变；发现任一项退出 3；限额 0 不报告；查询失败只记 `disk_space.unknown` 日志、不制造 finding |
| 写前检查（`engine/write.rs`/`engine/maintenance.rs`） | `Engine::ensure_write_space()`：`available_space(data_dir) < storage.minFreeBytes` → `E_IO`（`context.reason=disk_full`），在写锁内、落 intent 前调用；`0` 跳过；查询失败记 `disk_space.unknown` 后放行（OS `ENOSPC` 兜底）；调用点 `store_note`/`update_note`/`rename_note`/`restore_trash`/`drift_restore`/`secret_set`；删除/只读/审计不检查。`backup import` 的实际接线属依赖 change `p2-backup-restore`（其任务 9.5），本 change 验收可复用入口（tasks 5.2 已按计划修订） |
| `grain-core::config` | `backup.maxBytes`/`backup.partMaxBytes`/`backup.maxParts` 访问器（默认值 128 GiB/2 GiB/64，范围断言）供 `quota.backup` 展示 |
| 测试 | quota 判定/零值/阈值单测；`disk_usage` 旧字段与复用断言；config 访问器；写前拒绝零残留（store/update/rename/restore/drift restore/secret）；并发两写均拒；查询失败放行；doctor 两 finding/只读/零值；human 三态；IPC 契约；进程级 e2e（只读/超限退 0/`E_IO`/doctor 退 3/零值恢复） |
| 文档与证据 | `docs/architecture.md` §7.4/§7.7/§10.2 契约；本报告；`preflight/p2-disk-quota/` 采集脚本与 `preflight/results/p2-disk-quota/` 证据；`docs/README.md`/`preflight/README.md` 登记 |

不变量：既有字段/错误码/退出码语义不变（复用 `E_IO`，不新增错误码、不新增 IPC 方法/MCP 工具）；
只读命令不创建 `notes/`/`secrets/`；写入仍走单写者与 intent；索引/权威/密钥格式不变；不做对象 GC/自动清理。

## 2. 验收映射

| 验收 | 场景 | 结果 | 证据 |
|---|---|---|---|
| P2 退出标准「`disk usage` 配额报告」（§13） | 既有 12 字段 + `quota{trash,drift,storage,backup}`；限额取默认/有效设置；`over`/`below` 判定；超限仍退 0 | ✅ | `disk-usage-healthy.json`/`disk-usage-over.json`/`disk-usage-below.json`（`preflight/results/p2-disk-quota/`）；e2e `disk_quota_report_doctor_and_write_precheck`；单测 `engine::read::tests::disk_usage_quota_reuses_counts_and_keeps_old_fields` |
| §7.7 输出规范（只增不改） | IPC `disk.usage` 与 CLI `disk usage --json` 同构；字段名与文档常量对照 | ✅ | `storage::quota::tests::quota_json_field_names_match_the_documented_constants`/`code_constants_match_docs_architecture`；`grain-server` e2e IPC 断言；e2e 中 IPC 与 CLI 对象对比（实时 `freeBytes` 归一化） |
| §7.4 IPC 协议 | `disk.usage` 无参数、只读、返回同一对象；不新增方法 | ✅ | `grain-server::e2e_tests::daemon_lifecycle_health_ipc_and_clean_exit` 的 quota 字段/默认值/`below` 推导断言 |
| §10.2 写前检查范围与失败语义 | 写锁内、落 intent 前检查；`E_IO`+`context.reason=disk_full`；零写入（无文件/对象/authority 行/intent）；读仍可用；并发不可绕过；`0` 跳过 | ✅ | `cargo test -p grain-core --lib engine::write::tests::write_precheck`、`concurrent_writes_are_all_rejected_without_residue`、`engine::maintenance::tests::drift_restore_respects_the_write_space_precheck`；`secret_set_respects_the_write_space_precheck`；`write-precheck-refusal.json`/`drift-restore-refusal.json`/`write-precheck-residue.txt`/`write-precheck-core-tests.log`（`DISK_QUOTA_EVIDENCE store/secret/drift_restore ... reason=disk_full ...`） |
| §10.2 查询失败放行 | 探测失败不判“空间不足”，记 `disk_space.unknown` 后放行 | ✅（写前路径决策注入） | `storage::quota::tests::write_space_verdict_covers_zero_eq_over_and_unknown` + `engine::write::tests::write_precheck_probe_failure_is_logged_and_allowed`（注入失败探测，断言 `event=disk_space.unknown`、返回 Ok）。`doctor` 的 `WriteSpace::Unknown` 分支（仅日志、无 finding）为 📄 代码评审（无注入测试，见 §5 第 4 条） |
| §10.2 doctor 风险报告 | `drift_over_limit`/`free_space_low` 稳定 code + details + 建议；退出 3；只读；`--fix-acl` 不改；限额 0 不报 | ✅ | `doctor::tests::drift_over_limit_is_reported_and_read_only`/`drift_limit_zero_or_within_limit_reports_nothing`/`free_space_low_is_reported_and_read_only`/`free_space_check_disabled_by_zero_reports_nothing`；`doctor-drift-over*.json`/`doctor-free-space-low.json`；e2e 断言退出 3 |
| §7.7 人类输出 | 限额/`over limit`/`below limit`/建议命令；健康简洁；与 JSON 不矛盾 | ✅ | `human::tests::disk_usage_human_*`（健康/超限/低空间/0 值未知）；`disk-usage-*-human.txt` |
| 只读命令语义 | 空数据目录不创建 `notes/`/`secrets/`、不创建/修改 `settings.json`，超限退 0 | ✅ | e2e 断言（含 `settings.json` 字节不变）；`empty-data-dir-readonly.*`（含 settings 哈希前后一致） |
| 零值语义（附录 A） | `maxBytes=0` 永不 over；`minFreeBytes=0` 不检查/不报告；`0` 后同一写入成功 | ✅ | `storage::quota` 单测；`doctor` 零值单测；`zero.write_succeeds`/`zero.*` checks |
| settings 生效一致性（W-2） | `settings set` 只落盘不刷新内存 → `disk usage`/`doctor`/写前检查/`trash purge`/`drift purge` 均读 `effective_settings()`，不重启 daemon 即按新限额工作；显式 `--older-than` 优先 | ✅ | `purge_uses_effective_settings_without_engine_restart`（小 `trash.maxBytes`/`drift.maxBytes` 后 purge 按新限额淘汰、`Some(0)` 全清）；e2e 中 `settings set` 后 `disk usage`/`doctor` 立即体现（漂移超限/低空间） |
| 计划外错误/回归 | 默认阈值下既有行为不回归 | ✅ | 双平台门禁（§4）；`cargo test -p grain-core --lib` 全量 |
| 删除/只读命令/审计追加不检查 | 按 design D3 只对内容写入口检查 | 📄 代码评审（未单独做“这些路径不检查”的负向断言；见 §5） | `engine/write.rs`/`engine/maintenance.rs` 调用点；`delete_note` 无调用 |
| `drift restore` 写前检查（W-2） | 同 `trash restore`：intent 前检查，阈值下 `E_IO disk_full`、零残留、读可用、`0` 关闭 | ✅ | `drift_restore_respects_the_write_space_precheck`（重开 settings、断言 files/intents/objects 不变、`noteFile=false`、读仍可用、0 后成功）；`drift-restore-refusal.json`（CLI exit 3 + `E_IO`、无 note 文件） |
| `backup import` merge/replace 调用点 | 写锁后、首次写前调用同一检查 | ✅（计划修订：本 change 范围=可复用入口） | `Engine::ensure_write_space()` 为 `pub(crate)` 入口；实际接线由依赖 change `p2-backup-restore`（其任务 9.5）覆盖；tasks 5.2 已按 plan 修订完成（18/18），本 change 不伪造 import 调用 |
| 真实磁盘写满（ENOSPC） | 真实写满盘时的写前分支 | ❌ 未验证 | 用 `storage.minFreeBytes=1 TiB`（文档允许最大值）在临时卷稳定复现拒绝路径，**不**声称已注入真实 ENOSPC（§5） |
| Windows NTFS 配额/磁盘限额 | NTFS quota 语义 | ❌ 不在支持范围 | 不承诺；见 §5 |
| §11.2 验收 20（回归） | 既有 notes/index/search/MCP/sync 等行为不回归 | ✅ | 双平台门禁（§4）：Windows `grain-core` 601 / `grain-cli` 62 / `grain-server` 71 / e2e 32、Linux `grain-core` 594 / `grain-cli` 62 / `grain-server` 71 / e2e 32；无失败 |
| §11.1 故障注入（磁盘满的写前分支） | 低于阈值时写前拒绝、零残留；真实 ENOSPC ❌（§5） | ✅（阈值注入） | 写前拒绝证据与核心单测；`write-precheck-*` |
| 双平台探测语义（§5.1/§10.2） | Windows `GetDiskFreeSpaceExW` 与 Linux `statvfs` 语义下的 `available_space` 使用同一判定；不依赖 `/mnt/*` | 📄 报告文字 | `engine/write.rs`/`engine/read.rs`/`doctor.rs` 统一调用 `fs2::available_space`；WSL 门禁数据目录在 ext4 |

## 3. 关键数字（来自证据文件）

- 证据采集脚本（真实 `grain` 二进制 + 临时数据目录，Windows）：
  **50/50 检查通过，exit 0**（`summary.json`；`sourceBaseCommit=0ad072a`、`worktreeDirty=true`、`generatedAt` 见文件）。
  - `disk usage` 健康/超限（`drift.over=true`）/低空间（`storage.below=true`）均**退出 0**；
  - `doctor check`：健康退 0；`drift_over_limit` 退 3（细节 `bytes=25,maxBytes=1,keepDays=30`）；
    `free_space_low` 退 3（`freeBytes<1 TiB,minFreeBytes=1 TiB`）；`--fix-acl` 后 finding 仍在、漂移留证字节未变；
  - 写前拒绝：`drift restore` **exit 3 / `E_IO`**、可操作消息、无 note 文件；
    `secret set` **exit 3 / `E_IO`**、可操作消息；`secretEntryFiles=0`、`objectFiles=0`、`vaultEntries=0`；
    核心单测证据行 `DISK_QUOTA_EVIDENCE store ... reason=disk_full ...`、`... secret ...`、
    `... drift_restore ... noteFile=false ...`（`write-precheck-core-tests.log`）；
  - `storage.minFreeBytes=0` 后同一写入成功（零值关闭）；
  - 空数据目录 `disk usage --json` 退出 0，未创建 `notes/`/`secrets/`、`settings.json` 哈希前后一致，
    既有 12 字段 + `quota`。
- 单测（Windows 本轮最终代码）：`grain-core --lib` **601 passed / 1 ignored**；`grain-cli --lib` **62 passed**；
  `grain-server --lib` **71 passed / 2 ignored**；`grain-cli cli_contract` **16 passed / 4 ignored**；
  `grain vault_cli_e2e`（串行）**2/2**；`grain-bench --lib` 无测试。其中本 change 新增/扩展的聚焦用例全部通过（见 §2）。
- 进程级 e2e：`cargo test -p grain --test e2e_acceptance -- --test-threads=1` **32/32 passed**
  （Windows 515.06 s；同一二进制中的 `disk_quota_report_doctor_and_write_precheck` 通过，其重复自检见 §5 第 12 条）。
- 双平台门禁：见 §4（Windows 逐 target 全绿 + Linux 结果见日志）。

## 4. 双平台门禁

| 平台 | 结果 | 日志 |
|---|---|---|
| Windows 11 x64（本轮最终代码） | `cargo fmt --all --check` **exit 0**；`cargo clippy --all-targets -- -D warnings` **等价执行 exit 0**（标准 `cargo clippy` 入口在本执行环境因原生依赖 build script 找 MSVC `cl.exe` 失败、lint 无法开始；采用仓库既有等价方式 `RUSTC_WORKSPACE_WRAPPER=<clippy-driver>` + `cargo check --workspace --all-targets`，并断言输出 0 warning/0 error）；逐 target 重跑：`grain-core --lib` **601 passed / 1 ignored**、`grain-cli --lib` **62 passed**、`grain-server --lib` **71 passed / 2 ignored**、`grain-cli cli_contract` **16 passed / 4 ignored**、`grain vault_cli_e2e`（串行）**2/2**、`grain e2e_acceptance`（串行 `--test-threads=1`）**32/32**（515.06 s）；无失败用例 | [`gates-windows-fmt.log`](../preflight/results/p2-disk-quota/gates-windows-fmt.log)、[`gates-windows-clippy.log`](../preflight/results/p2-disk-quota/gates-windows-clippy.log)、[`gates-windows-test-all.log`](../preflight/results/p2-disk-quota/gates-windows-test-all.log)、[`gates-windows-summary.txt`](../preflight/results/p2-disk-quota/gates-windows-summary.txt) |
| Linux x64（WSL Ubuntu-22.04 / ext4 数据目录，本轮最终代码） | `cargo fmt --all --check` **exit 0**；`cargo clippy --all-targets -- -D warnings` **exit 0**；`grain-core --lib` **594 passed / 1 ignored**；`grain-cli --lib` **62 passed**；`grain-server --lib` **71 passed / 2 ignored**；`grain-bench --lib` **0 tests**；`grain-cli cli_contract` **16 passed / 4 ignored**；`grain vault_cli_e2e --test-threads=1` **2/2**；`cargo test -p grain --test e2e_acceptance -- --test-threads=1` **32/32 passed**（219.75 s）；无失败用例。源码用仓库副本放到 ext4 后运行；target 与测试数据目录都在 ext4，`/mnt` 只用于传递日志；`layout::tests::*relative*` 用例依赖 cwd 不在 `/mnt/*`，在源码副本上运行是仓库自身 `reject_unsupported_filesystem` 约束下的正确口径 | [`gates-linux.log`](../preflight/results/p2-disk-quota/gates-linux.log) |

**Windows `cargo test --all-targets --no-fail-fast` 说明（如实记录，不标全部通过）**：
本执行环境对测试的默认系统临时目录有写限制，因此门禁运行时把 `TEMP`/`TMP` 指向工作区内一个
仅当前用户可访问的临时目录；这是执行环境设置，不是仓库内容。**历史快照（第 2 轮 apply 修复前）**：
全量运行先完成了 `grain-core --lib`（598 passed / 1 ignored）、`grain-cli --lib`（62 passed）、
`grain-server --lib`（71 passed / 2 ignored）等 target；随后 `e2e_acceptance` 与 `vault_cli_e2e` 的
**并行**组合在本环境出现既有 hang（`vault_cli_e2e` 的 `daemon stop` 子进程等待，非本 change 代码路径），
进程被人工终止。因此 e2e 的通过结论来自**串行**复跑（`--test-threads=1`，仓库既有 Linux 门禁同口径），
见 §3/§4 与 `gates-windows-summary.txt` 的逐 target 结果；该 hang 不列为“通过”，作为既有环境 flake 记录在 §5。
第 2 轮（历史）与第 3 轮（最终，见 §4 表格 `601`/`594`）apply 修复后的门禁均按 target 串行重跑
（同一环境 hang 已在前一轮记录，未再原样重试全量并行命令）。
`crash_recovery_index_rebuild_interrupted` 是已知 P0 计时竞态（clean HEAD 也偶发），本轮未修复、未标通过。

## 5. 未验证 / 残余风险

1. **真实 ENOSPC ❌**：未写满真实磁盘；写前拒绝用 `storage.minFreeBytes=1 TiB`（附录 A 允许的最大值）
   在临时卷复现。阈值注入覆盖“低于阈值”分支；OS `ENOSPC` 兜底与流式写中途不足路径未在本 change 注入。
2. **Windows NTFS 磁盘配额/限额策略 ❌ 不在范围**：不支持 NTFS quota 语义，不承诺。
3. **`backup import` 实际接线由依赖 change 覆盖**：该功能属 `p2-backup-restore`（其任务 9.5）；
   本 change 只提供并验收 `pub(crate) Engine::ensure_write_space()` 可复用入口，import 的
   merge/replace 接线不在本 change 实测（📄 依赖 change 覆盖）。
4. **free 探测失败的真实 OS 路径**：`fs2::available_space` 在 Windows 对存在的卷几乎总能返回，测试用
   注入 seam 覆盖“查询失败→放行+日志”的决策；真实权限/文件系统失败场景未单独构造。`doctor` 的
   `WriteSpace::Unknown` 分支（失败探测仅记日志、不产生 finding）为 📄 代码评审，无注入测试。
5. **删除/只读/审计不检查的负向断言**：按 design D3 只对内容写入口（含 `drift restore`）加检查；未为“其他路径没有检查”
   单独写负向测试（代码评审可确认），如实标 📄。
6. **阈值 1 TiB 测试前提**：`free_space_low`/写前拒绝用例假设临时卷可用空间 < 1 TiB（Windows 与 WSL
   ext4 本轮均满足）；若未来在 >1 TiB 空闲卷上跑，需改用更大的注入方式（文档已说明该假设）。
7. **`disk usage` 与 `doctor` 的漂移字节测量口径**：`quota.drift.usedBytes` 复用既有目录字节统计
   （`dir_size`），`drift_over_limit` 用漂移留证扫描（排除 symlink/杂项条目，扫描不完整时另有
   `drift_scan_incomplete` finding）。两者都是现有测量口径，不改变契约；极端目录异常时数字可能不同。
8. **Windows 并行全量门禁的既有 hang**：`vault_cli_e2e` 在并行组合下 `daemon stop` 等待不返回（本 change
   未触碰 daemon stop path）；串行复跑通过。属于环境/既有测试组合问题，记录而不修。
9. **`openspec validate --strict`**：exit 1 仅因既有 spec artifact 的 WARNING（requirement 文本 >500 字符，
   与 `p2-sync-git` 同类）；`openspec validate p2-disk-quota` exit 0。计划文件已由 lead 经
   `openspec-update-change` 同步（proposal/specs/design/tasks），apply 阶段未再修改计划文本。
10. **`backup` 限额只展示**：`quota.backup` 不参与超限判定；备份导出自己的预检属于 `p2-backup-export`。
11. **测试机空闲空间前提**：默认 `storage.minFreeBytes=256 MiB` 要求测试卷可用空间 >256 MiB（Windows/WSL
   本轮均满足）；若 CI 磁盘接近阈值，按 design 在测试中显式设 `storage.minFreeBytes=0` 并在报告中记录，
   不通过调低默认值规避。
12. **新增 e2e 曾抖动（已修复，verify 第 3 轮 W-1）**：独立重复运行时
   `disk_quota_report_doctor_and_write_precheck` 约 45% 失败，差异固定为 `index` 字节
   （daemon `ready` 后 `startup_reconcile` 仍在改变 `index` 目录字节；旧断言只归一化了
   `freeBytes`）。修复：取 IPC/CLI 快照前等待 `index`/`audit`/`authority`/`freeBytes`/
   `quota.storage.freeBytes` 连续两次探测一致（最多 30 次 × 200 ms），随后仍做**全对象**相等断言
   （不归一化）。自检 **10/10 通过**（单次约 9.3–9.5 s；证据
   [`e2e-flake-10x.txt`](../preflight/results/p2-disk-quota/e2e-flake-10x.txt)；修复后 32 例 e2e 串行重跑通过，见 §4）。
13. **`effective_settings()` 与 `sync::current_settings()` 重复（S-5，本轮不修）**：两者行为等价
   （优先持久化文件、缺失/损坏时回退内存快照），本 change 的 `Engine::effective_settings()` 未与
   `sync` 的私有实现合并；残余风险=未来调整回退策略需同步两处，后续可做去重清理。

## 6. 与规格/设计的一致性

- design D1 已同步为实现签名
  `QuotaReport::collect(settings, trash_bytes, drift_bytes, free_bytes: Option<u64>)`（lead 经
  `openspec-update-change` 更新）：单一来源的“判定”仍集中在该模块，`disk_usage` 复用已算字节数、
  不重复遍历；free 失败用 `Option` 表达“未知”，避免把未知误报为 `below`（与 §10.2 一致）。无遗留偏差。
- `openspec validate p2-disk-quota --strict` 因既有 WARNING 退 1（`p2-sync-git` 同类），非本 change 引入；
  计划文件已由 lead 走 `openspec-update-change` 同步（architecture §10.2 检查范围含 `drift restore`、
  design D3/tasks 5.1 更新、import 场景移入 `p2-backup-restore` spec），apply 阶段未再修改计划文本。
- tasks 5.2 已按计划修订为“提供可复用入口”；`backup import` 实际接线由 `p2-backup-restore`（任务 9.5）
  覆盖。本 change 的 tasks 为 **18/18**（apply 阶段复核 `all_done`）。

## 7. 复跑命令

见 [`preflight/results/p2-disk-quota/README.md`](../preflight/results/p2-disk-quota/README.md) 的
「复跑命令」一节（证据采集脚本、聚焦单测、双平台门禁）。
