# p2-backup-restore 证据索引

本目录是 OpenSpec change `p2-backup-restore`（备份导入与恢复，阶段 F 收尾）的**运行证据**，全部由
[`../../p2-backup-restore/`](../../p2-backup-restore/README.md) 的采集脚本从真实 `cargo test` / `grain` 二进制运行生成，
**不得手改**（`AGENTS.md` §2/§6）。叙述与结论见 [`../../../docs/p2-backup-restore-acceptance.md`](../../../docs/p2-backup-restore-acceptance.md)。

## 文件清单

| 文件 | 内容 |
|---|---|
| `run-windows-x64.json` / `run-linux-x64.json` | 汇总：门禁表（含逐 target passed/failed/ignored）、interop 状态、50k 观测状态、被测二进制 sha256 |
| `gates/<platform>-fmt.log` | `cargo fmt --all --check` 原始输出 |
| `gates/<platform>-clippy.log` | clippy 门禁；Windows 含标准入口失败 + 文档等价入口两次尝试 |
| `gates/<platform>-tests.log` | 逐 test target 串行 `cargo test` 日志（`cargo test --all-targets` 的等价口径，见 summary 头） |
| `gates/<platform>-summary.txt` | 门禁汇总（命令/exit/耗时/测试计数） |
| `e2e-acceptance-<platform>.json` | 由真实 `E2E_CASE` 行解析的验收映射：`8`/`16`/`17`/`25`、`e-busy`、`fault-injection`、`ipc-offline-lock` |
| `e2e/acceptance8-ipc-merge-<platform>.log` | 验收 8：导出 → 新目录 IPC merge → `notes get`/`search`/`vault list`/解锁后 `secret_get` |
| `e2e/acceptance16-split-parts-<platform>.log` | 验收 16：小 `--part-max-bytes` 分包导入；坏卷/缺卷 `E_IO` 零改动 |
| `e2e/acceptance17-offline-curate-resume-<platform>.log` | 验收 17：`--offline --curate` → 写 curation → `--offline --resume` |
| `e2e/acceptance17-curate-between-phases-<platform>.log` | curate 两阶段之间 kill -9：pending 保留 + `doctor` code + resume |
| `e2e/acceptance25-disaster-recovery-<platform>.log` | 验收 25：移走 authority → rebuild → `secret_get` 可读；有备份 offline replace |
| `e2e/busy-surface-<platform>.log` | 9.2：replace 搬移窗口内 `settings/index/doctor/notes.get/kb_store` → `E_BUSY` 且无迟到成功 |
| `e2e/kill9-replace-phase-matrix-<platform>.log` | 10.5：replace 7 个相位 kill -9（staging/validated/moving-aside/applying/rebuilding-index/rolling-back/completed） |
| `e2e/kill9-merge-mid-import-<platform>.log` | 10.5：merge 中途 kill -9 → 恢复收敛（行=文件、无半写入）→ 重试语义 |
| `e2e/ipc-vs-offline-lock-<platform>.log` | daemon 运行中 `--offline` → `E_LOCKED`；daemon 路径 IPC merge 成功 |
| `e2e/daemon-replace-600-no-drift-<platform>.log` | verify C1 回归：daemon 路径 600 篇 `--mode replace`，hold 在 `applying`（包已落位、authority 仍旧），断言文件/权威=包、`notes get` 搬移窗口 `E_BUSY`、**无 `drift.restored`/drift 证据** |
| `e2e/daemon-merge-600-reads-<platform>.log` | verify C1+W5：daemon 路径 600 篇 merge，写入期 `notes list/search/get`+MCP `kb_search` 可用、无半写入、**无 drift 记录/证据** |
| `e2e/daemon-curate-resume-100-<platform>.log` | verify C1：daemon `--curate`+`--resume` 100 篇，写入期读可用、无 drift 记录/证据 |
| `e2e/cli-contract-branches-<platform>.log` | S7：replace 无 `--yes` 退 2、未知 `--resume` 退 3 `E_NOT_FOUND`、`--curate --mode replace` 退 2，均零改动 |
| `e2e/offline-converges-crashed-site-<platform>.log` | verify 第 2 轮 W-1：构造 `applying` 崩溃现场 → `--offline` replace（打开时先收敛现场）→ 下次 `daemon start` 断言新导入不被回滚、无 `recovery.backup_site_rolled_back`、doctor 无未收敛提示 |
| `e2e/vault-rollback-session-<platform>.log` | post-verify W-2.1：目标旧 vault + 包内新 vault，replace 在 `applying` 被 kill → daemon 启动恢复回滚 → **不重启**即 `vault status` 报旧 vaultId、旧密码解锁读到旧 secret、新条目消失（`recovery.backup_site_rolled_back` 恰好一次） |
| `interop/<platform>-export.zip` | 跨平台互导的导出包（同一逻辑内容，两平台各一份） |
| `interop/<platform>-export.json` | 导出包 sha256、manifest `backupId`/`counts`/`files` 哈希、note marker、secret title |
| `interop/<platform>-import.json` | 对方平台包的导入验证：`result=pass`、`counterpartSha256`、正文 marker、解锁后 secret payload、导入后密文 sha256 |
| `scale-50k-<platform>.json` + `.log` | 50k 级 merge/replace **信息性**观测（协议/口径 + 实测耗时 + `fileLimit` 说明） |

## 关键数字（摘自上述运行产物）

- 门禁（两平台均 pass；verify 第 2 轮修复后重采）：`grain-core 813/1`（Windows；Linux 812/1，差异 1 = Windows-only
  的 `unable_to_remove_replaced_is_transient`）、`grain-server 75/2`、`grain-cli 62`、`cli_contract 18/4`、
  `vault_cli_e2e 2`、`e2e_acceptance 59/3`；Windows clippy 走文档等价入口（标准入口受本机 MSVC/link 环境限制失败，
  两次尝试都在 `gates/windows-x64-clippy.log`，summary 已分别打印两个入口的 exit code）。
- 验收 e2e（两平台）：验收 8/16/17/25、`E_BUSY` 面、replace 7 相位矩阵、merge 中途 kill -9、`E_LOCKED` 全部 `pass`。
- **verify 第 1 轮 C1 回归（两平台均 pass）**：daemon 路径 replace 600 篇（Windows 45,606 ms / Linux 40,174 ms）、
  merge 600 篇（67,814 / 75,638 ms，写入期 `notes list/search/get`+MCP `kb_search` 可用）、curate+resume 100 篇
  （27,579 / 17,505 ms）；三者在导入窗口内/后均 `drift.restored=0`、drift 证据目录=0，文件与 authority 与包一致。
  CLI 进程级错误分支（`cli-contract-branches`）两平台 pass。
- **verify 第 2 轮 W-1 回归（两平台均 pass）**：`offline-converges-crashed-site`（Windows 26,822 ms / Linux 9,454 ms）——
  applying 崩溃现场 → offline replace 打开时先收敛 → 下次 daemon start 不回滚新导入、无 `recovery.backup_site_rolled_back`、
  doctor 无未收敛提示。
- **post-verify W-2.1 回归（两平台均 pass）**：`vault-rollback-session`（Windows 28,367 ms / Linux 4,508 ms）——
  applying 崩溃含包内新 vault → daemon 启动恢复回滚 → 不重启即旧 vaultId、旧密码解锁读到旧 secret、新条目消失。
- 跨平台互导（两方向均 `result=pass`）：
  - Windows → Linux：包 sha256 `63fe530ce30de768338f6fe17d94debf53a053dad0969ea0c70544e57c1cb7ab`；导入后密文
    `secrets/Interop Secret.md` sha256=`86b1d740c52cd2d13f550a96003c632f943658706bd2e71ef39fc4d62226dda7`（= Windows 包内哈希）。
  - Linux → Windows：包 sha256 `b371be3fd2148ea743c55aa406d4c29c42b7dccad4a6eccd9fd5f45c7277efd6`；导入后密文 sha256=
    `3a011532ee97aa3bfa1c52a4cb6fbcd33849fd8ae1afa286cff3248be530102c`（= Linux 包内哈希）。
  - 两平台包内 `notes/grain/interop.md` 的内容哈希均为 `b317ffa90af4b36d497c4d45965ee006a246b0324aa5392988b7ce2fdd0f67a2`。
- 50k 信息性观测（post-verify 修复后重采）：merge（50k 目标 + 10 文件包）Windows 2,540 ms / Linux 2,456 ms；
  replace（20000 文件合法上限包）Windows 266,761 ms / Linux 366,284 ms。**非预算**，口径见
  `scale-50k-<platform>.json` 的 `protocol`/`fileLimit`。

## 复跑

```powershell
# Windows（仓库根）
pwsh -File preflight/p2-backup-restore/collect-evidence.ps1
# 只补跨平台互导的另一半（会复用已记录的导出包，保留门禁/50k 行）
pwsh -File preflight/p2-backup-restore/collect-evidence.ps1 -SkipGates -SkipE2e -SkipScale
```

```bash
# Linux/WSL（ext4 工作副本；不要在 /mnt/* 下构建或建数据目录）
bash preflight/p2-backup-restore/collect-evidence.sh
# 跨平台互导：两平台共用 INTEROP_DIR，先 Windows 导出、再 Linux 导入并导出、再 Windows 导入
INTEROP_DIR=<repo>/preflight/results/p2-backup-restore/interop \
  SKIP_GATES=1 SKIP_E2E=1 SKIP_SCALE=1 bash preflight/p2-backup-restore/collect-evidence.sh
```

## 口径与环境说明（如实记录）

- Windows 标准 clippy 入口因本机工具链（MSVC link）在 lint 前失败（`exit 101`）；等价入口
  `RUSTC_WORKSPACE_WRAPPER=clippy-driver RUSTFLAGS='-D warnings' cargo check --workspace --all-targets` 通过，
  脚本把两次尝试都留在日志里。
- `cargo test --all-targets` 按仓库既有做法逐 test target 串行执行（并行有既有 hang），summary 头部写明等价口径。
- Linux 数据目录/临时目录都在 ext4（`$HOME` 下）；`INTEROP_DIR` 可指向 `/mnt/e` 仅用于**交换包文件**，
  导出/导入的数据目录仍在 ext4（脚本先把包复制到 ext4 再导入；导出先写 ext4 再复制，避免 drvfs 上目录 fsync 契约不满足）。
- kill -9 矩阵使用 debug-only seam（`GRAIN_E2E_REPLACE_PAUSE`/`GRAIN_E2E_REPLACE_FAIL`/`GRAIN_E2E_MERGE_PAUSE`/
  `GRAIN_E2E_CURATE_PAUSE`/`GRAIN_E2E_IMPORT_HOLD`，源码 `crates/grain-core/src/backup/import/seam.rs`），release 构建不包含。
- `run-<platform>.json` 的 `grainBinSha256` 是被测 debug 二进制在采集结束时的哈希；S-4 provenance 另记录 `grainBinSha256AtStart`（采集开始）、
  `grainBuildCommand`、`cargoVersion`、`rustcVersion` 与仓库相对路径；仅互导重跑会像保留 gates 一样保留完整 run 的 provenance
  （W-2.2）。本次完整重采：Windows 结束哈希 `f688c3e2…`/起始 `f2277467…`，Linux 结束哈希 `ec6b567f…`/起始 `ada4c119…`；
  之后用不同 env/flags 重建二进制哈希可能不同，属可解释差异（不手改证据，重跑即可）。门禁/互导/50k 均使用同一份二进制。
