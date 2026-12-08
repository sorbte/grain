# p2-backup-restore 验证采集

本目录是 OpenSpec change `p2-backup-restore` 的**可复跑证据采集入口**。两个脚本只调用仓库自己的代码（`cargo test` / `target/debug/grain`），把真实运行结果写入
[`../results/p2-backup-restore/`](../results/p2-backup-restore/README.md)，不写任何手填数字。

| 平台 | 脚本 | 默认证据输出 |
|---|---|---|
| Windows 11 x64 | `collect-evidence.ps1`（pwsh 7） | `../results/p2-backup-restore/` |
| Linux x64（WSL2 Ubuntu 22.04，ext4） | `collect-evidence.sh`（bash） | 同上（在 Linux 工作副本里生成） |

两个脚本都只使用临时数据目录；Linux 数据目录/工作根必须在 ext4（`$HOME` 下），**不得**放 `/mnt/*`（只用于跨平台交换包文件的 `INTEROP_DIR` 可以指向 `/mnt/<drive>/...`）。所有文本输出会脱敏为
`<repo>`/`<path>`/`<home>`/`<grain-bin>`（Windows 另有 `<program-files>`/`<program-data>`/`<windows>`），仓库里不落本机绝对路径与用户名（`AGENTS.md` §3）。

## 采集范围

| 证据 | 关联任务 | 产出文件 |
|---|---|---|
| 双平台门禁：`cargo fmt --all --check`、clippy、全部 test target（逐 target 串行等价口径） | 10.6 | `gates/<platform>-fmt.log`、`gates/<platform>-clippy.log`、`gates/<platform>-tests.log`、`gates/<platform>-summary.txt` |
| 验收 8：导出 → 全新数据目录经 `backup.import` IPC merge 导入 → `notes get`/`search`/`vault list`/解锁后 `secret_get` 与包一致 | 9.1/10.1 | `e2e/acceptance8-ipc-merge-<platform>.log` |
| 验收 16：小 `--part-max-bytes` 分包导入；坏卷/缺卷 `E_IO` 零改动 | 10.2 | `e2e/acceptance16-split-parts-<platform>.log` |
| 验收 17：`--offline --curate` 生成现场 + 写 curation + `--offline --resume` 完成；两阶段之间 kill -9 后 pending 保留 | 10.3/10.5 | `e2e/acceptance17-offline-curate-resume-<platform>.log`、`e2e/acceptance17-curate-between-phases-<platform>.log` |
| 验收 25：移走 `authority/` → `index rebuild --accept-external` → 解锁后 `secret_get` 可读；有备份时 `--offline --replace` 恢复 | 10.4 | `e2e/acceptance25-disaster-recovery-<platform>.log` |
| `E_BUSY` 面：replace 搬移窗口内 `settings.set`/`index.rebuild`/`doctor.check`/`notes.get`/MCP `kb_store` → `E_BUSY` 且无“迟到的成功” | 9.2 | `e2e/busy-surface-<platform>.log` |
| **verify 第 1 轮 C1 回归**：daemon 路径 600 篇 replace、600 篇 merge（写入期 `notes list/search/get`+MCP `kb_search` 可用且无半写入）、100 篇 curate+resume；断言文件/权威与包一致、**无 `drift.restored`、无 drift 证据目录** | 9.2/10.5 | `e2e/daemon-replace-600-no-drift-<platform>.log`、`e2e/daemon-merge-600-reads-<platform>.log`、`e2e/daemon-curate-resume-100-<platform>.log` |
| CLI 进程级错误分支：replace 无 `--yes` 退 2、未知 `--resume` 退 3、`--curate --mode replace` 退 2，均零改动 | 9.3/S7 | `e2e/cli-contract-branches-<platform>.log` |
| **verify 第 2 轮 W-1 回归**：构造 `applying` 相位崩溃现场 → `--offline` replace 导入（先收敛现场）→ 下次 `daemon start` 断言新导入不被回滚、无 `recovery.backup_site_rolled_back`、doctor 无未收敛提示 | 8.x/10.5 | `e2e/offline-converges-crashed-site-<platform>.log` |
| **post-verify W-2.1 回归**：目标旧 vault + 包内新 vault → replace 在 `applying` 被 kill → daemon 启动恢复回滚 → 不重启即旧 vaultId/旧密码 `secret_get` 可读、新条目消失 | 6.x/8.x | `e2e/vault-rollback-session-<platform>.log` |
| 故障注入矩阵：replace 各相位 kill -9（staging/validated/moving-aside/applying/rebuilding-index/rolling-back/completed）、merge 中途 kill -9、curate 两阶段之间 crash | 10.5 | `e2e/kill9-replace-phase-matrix-<platform>.log`、`e2e/kill9-merge-mid-import-<platform>.log` |
| `E_LOCKED`（daemon 运行中 `--offline`）与 daemon 路径 IPC 导入并存 | 8.1/9.1 | `e2e/ipc-vs-offline-lock-<platform>.log` |
| 机器解析后的验收映射（由上面的真实 `E2E_CASE` 行生成） | 10.1–10.5 | `e2e-acceptance-<platform>.json` |
| 跨平台包互导（Windows 导→Linux 入、Linux 导→Windows 入）与包/内容 sha256 | 10.6 | `interop/<platform>-export.zip`、`interop/<platform>-export.json`、`interop/<platform>-import.json` |
| 50k 级 merge/replace 时长与写阻断观测（信息性，不设预算） | 10.7 | `scale-50k-<platform>.json` + `.log` |
| 汇总（门禁表 + interop/scale 状态 + 二进制 sha256） | 10.6/10.8 | `run-<platform>.json` |

## 复跑

```powershell
# Windows（仓库根；约 20–30 分钟；clean clone 会先 `cargo build -p grain`）
pwsh -File preflight/p2-backup-restore/collect-evidence.ps1
# 只重跑某一类：
pwsh -File preflight/p2-backup-restore/collect-evidence.ps1 -SkipGates -SkipScale
pwsh -File preflight/p2-backup-restore/collect-evidence.ps1 -SkipGates -SkipE2e -SkipScale
```

```bash
# Linux/WSL（ext4 工作副本；不要在 /mnt/* 下构建或建数据目录）
SKIP_GATES=0 SKIP_E2E=0 SKIP_INTEROP=0 SKIP_SCALE=0 \
  bash preflight/p2-backup-restore/collect-evidence.sh
```

### 跨平台互导（两个平台各跑一次）

两个平台的脚本共用同一个 `INTEROP_DIR`：

1. Windows：`pwsh -File preflight/p2-backup-restore/collect-evidence.ps1 -SkipGates -SkipE2e -SkipScale`（写出 `interop/windows-x64-export.zip`；此时 Linux 包不存在，`windows-x64-import.json` 记录 `pending-counterpart`）。
2. Linux（交换目录指向 Windows 仓库的 interop 目录；WSL 下该目录以 `/mnt/<drive>/...` 形式可见，`<repo>` 为仓库在运行平台的路径，本机具体盘符/路径不入库）：`INTEROP_DIR=<repo>/preflight/results/p2-backup-restore/interop SKIP_GATES=1 SKIP_E2E=1 SKIP_SCALE=1 bash preflight/p2-backup-restore/collect-evidence.sh`（导入 Windows 包、写出 Linux export）。
3. Windows 再跑一次 import 半边（或完整脚本）：导入 Linux 包并写出 `windows-x64-import.json`（`result: pass`）。

脚本失败即非零退出并把失败原因写进对应日志；**不要**为了凑结果手动改证据文件（`AGENTS.md` §2/§6）。复跑时脚本会先重置对应类别的日志，`gates/<platform>-*.log` 与 `<platform>-summary.txt` 始终只描述最后一次运行。

## 环境说明（如实记录，不影响结论）

- **Windows clippy**：本 REP 的标准入口 `cargo clippy --all-targets -- -D warnings` 在开始 lint 前失败（原生依赖构建的
  `link.exe`/工具链问题，与 `p2-backup-export`/`p2-disk-quota` 记录同因）。脚本先如实记录该次失败，再用仓库文档化的等价方式
  `RUSTC_WORKSPACE_WRAPPER=<clippy-driver> RUSTFLAGS='-D warnings' cargo check --workspace --all-targets` 判定门禁；
  两次尝试都留在 `gates/windows-x64-clippy.log`。
- **`cargo test --all-targets`**：本环境并行跑测试有既有 hang，因此按仓库既有做法改为**逐 test target 串行**覆盖
  （`grain-core`/`grain-server`/`grain-cli` lib、`grain-cli` `cli_contract`、`grain` `vault_cli_e2e`/`e2e_acceptance`），
  该等价口径写在 `gates/<platform>-summary.txt` 头部。
- **测试临时目录**：Windows 脚本把 `TEMP`/`TMP` 指到私有工作根；Linux 脚本把 `TMPDIR` 指到 ext4 工作根。
- **调试构建的 vault 测试钩子**：脚本设置 `GRAIN_TEST_VAULT_KEYRING=memory` / `GRAIN_TEST_VAULT_AGENT_DIR` /
  `GRAIN_TEST_VAULT_KDF=low`（debug-only），不触碰 OS keyring 与用户机器级 agent 目录。
- **二进制 provenance（S-4）**：`run-<platform>.json` 记录 `grainBinSha256`（采集结束）、`grainBinSha256AtStart`（采集开始）、
  `grainBuildCommand`/`cargoVersion`/`rustcVersion` 与仓库相对路径；之后若用不同 env/flags 重建二进制，哈希可能不同，
  属可解释差异（不手改证据，重跑即可）。
- **50k 观测**：包内文件数上限是 `§6.8` 的 20000，因此不存在合法的 50k 文件包；观测口径是“50k 笔记目标目录上的 merge”与
  “合法上限 20000 文件包的 replace”（含全量索引重建），JSON 的 `protocol`/`fileLimit` 字段记录了这一点；全部为**信息性**，不是预算。
- **kill -9 崩溃矩阵**使用 debug-only seam（`GRAIN_E2E_REPLACE_PAUSE`/`GRAIN_E2E_REPLACE_FAIL`/`GRAIN_E2E_MERGE_PAUSE`/
  `GRAIN_E2E_CURATE_PAUSE`/`GRAIN_E2E_IMPORT_HOLD`，见 `crates/grain-core/src/backup/import/seam.rs`），release 构建不包含。
