# `p2-disk-quota` 证据索引

本目录保存 **P2 磁盘配额**（OpenSpec change `p2-disk-quota`）的验收运行证据。
文件由实际运行生成或由脚本从运行产物机械整理（脱敏）；不得手工修改结论。
证据等级、验收映射与未验证项见
[`docs/p2-disk-quota-acceptance.md`](../../../docs/p2-disk-quota-acceptance.md)。

> 证据只记录通用公开信息：本机绝对路径、用户名、本地 toolchain 安装路径等在执行时
> 被机械脱敏为 `<path>`/`<home>`/`<user>` 占位符（AGENTS §3）。测试与验收一律使用
> 临时数据目录，未读写真实用户 vault/notes/secrets。
>
> **provenance**：本目录的采集证据来自 **base commit `0ad072a` + 未提交工作树**；
> `summary.json` 记录 `sourceBaseCommit=0ad072a` 与 `worktreeDirty=true`。读者不应把
> `sourceBaseCommit` 误当作已提交的最终实现内容；归档/提交后如需对应版本证据应重跑采集脚本。

## 文件

| 文件 | 内容 | 来源 |
|---|---|---|
| `disk-usage-healthy.json` | 健康数据目录的 `disk usage --json`（既有 12 字段 + `quota`；`over=false`、`below=false`、默认限额 256 MiB/1 GiB/512 MiB/128 GiB） | `preflight/p2-disk-quota/collect-evidence.ps1`（真实 `grain` 二进制） |
| `disk-usage-healthy-human.txt` | 同一目录的人类输出（展示限额，无 `over limit`/`below limit` 标记） | 同上 |
| `doctor-healthy.json` | 健康目录 `doctor check --json`（退出 0） | 同上 |
| `disk-usage-over.json` | 注入一版漂移留证并把 `drift.maxBytes=1` 后的 `disk usage --json`（`quota.drift.over=true`） | 同上 |
| `disk-usage-over-human.txt` | 超限人类输出（`over limit — 运行 grain drift purge`） | 同上 |
| `doctor-drift-over.json` | `drift_over_limit` finding（details `bytes/maxBytes/keepDays`）与退出码 3 | 同上 |
| `doctor-drift-over-fix-acl.json` | `doctor check --fix-acl` 仍报同一 finding（只读语义） | 同上 |
| `disk-usage-below.json` | `storage.minFreeBytes=1 TiB` 后的 `disk usage --json`（`quota.storage.below=true`） | 同上 |
| `disk-usage-below-human.txt` | 低空间人类输出（`below limit` + 调低阈值建议） | 同上 |
| `doctor-free-space-low.json` | `free_space_low` finding（details `freeBytes/minFreeBytes`）与退出码 3 | 同上 |
| `drift-restore-refusal.json` | `drift restore` 在低空间阈值下被拒绝：退出 3、`E_IO`、可操作消息；stdout 为空 | 同上（真实 CLI 写前路径，W-2） |
| `write-precheck-refusal.json` | `secret set` 在低空间阈值下被拒绝：退出 3、`E_IO`、可操作消息；stdout 为空 | 同上（debug 构建的 vault 测试钩子：内存 keyring/临时 agent 目录/低 KDF；一次性恢复码不落证据） |
| `write-precheck-residue.txt` | 拒绝后残留检查：无 `secrets/*.md` 条目、无对象、`vault list` total 0 | 同上 |
| `write-precheck-core-tests.log` | 聚焦单测证据：`E_IO`/`context.reason=disk_full`、零残留；含 `store`（`files=0 intents=0 notesSkeleton=false objects=0`）、`secret`（`files=0 intents=0 secretFileExists=false objects=0`）、`drift_restore`（`noteFile=false`，`files/intents/objects` 与拒绝前一致）三条 `DISK_QUOTA_EVIDENCE` 行，以及 settings 生效一致性（`purge_uses_effective_settings_without_engine_restart`）单测 | `cargo test -p grain-core --lib engine::write::tests::write_precheck`、`secret_set_respects_the_write_space_precheck`、`drift_restore_respects_the_write_space_precheck`、`purge_uses_effective_settings_without_engine_restart`（`--nocapture`） |
| `empty-data-dir-readonly.json` | 空数据目录（无 `notes/`/`secrets/`）的 `disk usage --json`：退出 0、既有 12 字段 + `quota` | `preflight/p2-disk-quota/collect-evidence.ps1`；独立临时数据目录 |
| `empty-data-dir-readonly.txt` | 上述只读语义断言（`notes/`、`secrets/` 未被创建；`settings.json` 哈希前后一致） | 同上 |
| `summary.json` | 上述检查的机器生成汇总（逐项 pass/detail、`sourceBaseCommit`、`worktreeDirty`、`unverified` 列表）；**勿手改** | `collect-evidence.ps1` 由实际运行生成 |
| `e2e-flake-10x.txt` | 新增 e2e 用例 `disk_quota_report_doctor_and_write_precheck` 的重复自检：同一命令连续 **10/10** 通过，逐次 exit code 与耗时（W-1 启动对账窗口抖动修复证据） | 实际运行 `cargo test -p grain --test e2e_acceptance disk_quota_report_doctor_and_write_precheck -- --test-threads=1` ×10 |
| `gates-windows-fmt.log` | `cargo fmt --all --check`（Windows，exit 0） | 最终代码；`preflight/sanitize-output.ps1` 脱敏 |
| `gates-windows-clippy.log` | `cargo clippy --all-targets -- -D warnings` 的**等价执行**（`RUSTC_WORKSPACE_WRAPPER=<clippy-driver>` + `cargo check --workspace --all-targets`；标准 `cargo clippy` 入口在本执行环境因原生依赖 build script 找 MSVC `cl.exe` 失败而无法开始 lint，见文件头） | 最终代码；同上脱敏 |
| `gates-windows-test-all.log` | 逐 target 串行门禁输出（unit targets + `cli_contract` + `vault_cli_e2e` + `e2e_acceptance --test-threads=1`；文件头说明为何不重试默认并行全量命令——既有环境 hang；既有 P0 计时竞态如实记录，不修、不标通过） | 最终代码；同上脱敏 |
| `gates-windows-summary.txt` | 从 `gates-windows-*.log` 程序化抽取的退出码/逐 target test result/失败列表 | 最终代码 |
| `gates-linux.log` | Linux x64（WSL Ubuntu-22.04，ext4 数据目录）：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`grain-core/cli/server/bench --lib`、`grain-cli cli_contract`、`grain vault_cli_e2e`、`grain e2e_acceptance --test-threads=1` 的退出码与 test result | 最终代码；本机绝对路径已机械脱敏 |
| `openspec-validate.log` | `openspec validate p2-disk-quota`（exit 0；`--strict` 的既有 WARNING 见 acceptance 报告 §5 第 9 条） | CLI 输出经脱敏 |

## 关键数字

- 证据采集脚本：**50/50 检查通过，exit 0**（`summary.json`；`sourceBaseCommit`/`worktreeDirty`/`generatedAt` 见文件）。
  - `disk usage` 超限（`drift.over=true`）与低空间（`storage.below=true`）时退出码均为 **0**；
  - `doctor check` 两个 finding 均退出 **3**，`--fix-acl` 不改变 finding；漂移留证字节未变；
  - 写前拒绝（`drift restore` 与 `secret set`）：**exit 3 / `E_IO` / 可操作消息**；`drift restore`
    不产生 note 文件；`secretEntryFiles=0`、`objectFiles=0`、`vaultEntries=0`；
    核心单测证据行：`DISK_QUOTA_EVIDENCE store code=E_IO reason=disk_full files=0 intents=0 notesSkeleton=false objects=0`
    与 `DISK_QUOTA_EVIDENCE drift_restore code=E_IO reason=disk_full noteFile=false ...`；
  - `storage.minFreeBytes=0` 后同一写入成功（零值关闭检查）；
  - 空数据目录 `disk usage --json` 退出 0，未创建 `notes/`/`secrets/`，未创建/修改 `settings.json`
    （SHA-256 前后一致），既有 12 字段 + `quota`。
- 门禁数字见 `docs/p2-disk-quota-acceptance.md` §4 与对应日志（本目录不重复手写结论）。

## 复跑命令

```powershell
# 证据采集（真实二进制 + 临时数据目录；输出写入本目录；--WorkRoot 为可写临时根，
# 脚本会把它收紧为仅当前用户可访问，因为 Grain 拒收过宽 ACL）
cargo build -p grain
pwsh -File preflight/p2-disk-quota/collect-evidence.ps1 -WorkRoot <writable-temp-root>

# 聚焦单测（写前检查零残留、drift restore、并发拒绝、doctor findings、quota 判定、human 三态）
cargo test -p grain-core --lib storage::quota
cargo test -p grain-core --lib engine::write::tests::write_precheck
cargo test -p grain-core --lib concurrent_writes_are_all_rejected_without_residue
cargo test -p grain-core --lib drift_restore_respects_the_write_space_precheck
cargo test -p grain-core --lib doctor::tests::drift
cargo test -p grain-core --lib doctor::tests::free_space
cargo test -p grain-cli --lib human::tests::disk_usage
cargo test -p grain --test e2e_acceptance disk_quota_report_doctor_and_write_precheck

# 门禁（Windows）
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets --no-fail-fast

# 门禁（Linux x64 / WSL Ubuntu-22.04，ext4 数据目录；target 与数据目录不要放 /mnt/*）
wsl -d Ubuntu-22.04 -- bash -lc 'cd <ext4-source-copy> && source ~/.cargo/env && \
  export CARGO_TARGET_DIR=$HOME/grain-target && \
  cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && \
  cargo test -p grain-core --lib && cargo test -p grain --test e2e_acceptance -- --test-threads=1'
```

## 说明

- 真实磁盘写满（`ENOSPC`）**未**注入：写前拒绝用 `storage.minFreeBytes=1 TiB`（文档允许的最大值）
  在临时卷上稳定复现，不伪造为已验证；OS `ENOSPC` 仍由 §10.2 的兜底语义覆盖。
- Windows NTFS 磁盘配额/限额策略**不在支持范围**，不承诺。
- `backup import` 的实际接线属依赖 change `p2-backup-restore`（其任务 9.5）；本 change 只验收
  可复用的 `pub(crate) Engine::ensure_write_space()` 入口（tasks 5.2 已按计划修订为提供入口）。
- `doctor` 的 `WriteSpace::Unknown` 分支（探测失败仅记日志、不产生 finding）为 📄 代码评审，
  没有失败探测注入测试；写前路径的 Unknown 决策有单测（见 `write-precheck-core-tests.log`）。
