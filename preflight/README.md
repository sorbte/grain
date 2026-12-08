# Grain preflight workspace

本目录是 P0 实现前/实现中的“平台与性能验证”区，不包含 Grain 产品代码。

| 目录 | 用途 | 入口 |
|---|---|---|
| `platform/` | Windows / WSL(Linux) 平台能力与原生 Linux/跨会话探针，输出 JSON 到 `results/` | `probe_windows.ps1`（pwsh 7）、`probe_linux.sh`（WSL）、`native-linux-verify.sh`、`windows-cross-session-probe.ps1` |
| `bench/` | 设计 schema 的 Tantivy 基准（Go/No-Go #1） | `cargo run --release -- --docs 2000` 等（见 `bench/README.md`） |
| `mcp-e2e/` | rmcp 3.12.1 HTTP+stdio 端到端（Go/No-Go #2） | `cargo run --release`（见 `mcp-e2e/README.md`） |
| `ci/` | 双平台 CI 骨架与本地门禁矩阵（Windows 原生 / Ubuntu gnu / musl） | `preflight-matrix.md`、`run-local-matrix.ps1`、`run-local-matrix.sh`、`windows-smoke.ps1`、`linux-smoke.sh` |
| `p0-bench/` | P0 测量 harness（真实 daemon / 大正文内存 / 基线登记 / REP / 汇总）与合成语料生成器；脚本清单见 `p0-bench/README.md` | `measure-daemon-windows.ps1`、`measure-daemon-linux.sh`、`measure-body-memory-*.{py,ps1}`、`compare-baseline.py`、`summarize-residual.py`、`collect-host-profile.{ps1,sh}` |
| `corpus/` | 公开（非合成）语料抓取与 provenance manifest（内容不入库，放 `.buildtmp/`） | `fetch-public-corpus.py`、`public-corpus-manifest.json`（见 `corpus/README.md`） |
| `vault/` | P1 密码库验证脚本：崩溃注入矩阵、Windows/Linux 权限与真实 keyring 探针、argon2 峰值/稳态内存、spec verify 映射 | `run-crash-matrix.ps1`、`run-windows-evidence.ps1`、`run-linux-evidence.py`、`measure-argon2-memory-{windows,linux}.*`、`verify-specs.py`（见 `vault/README.md`） |
| `audit/` | P1 审计核心验证脚本：Windows/Linux 证据采集（fmt/clippy/test 门禁、验收 22 的 kill -9/轮转崩溃/半行修复/缺 current/审计不可写 fail-closed e2e、append p95 信息性、Linux 目录 fsync 注入） | `run-windows-evidence.ps1`、`run-linux-evidence.py`（见 `audit/README.md`） |
| `p2-sync-git/` | P2 git 同步验收脚本：Windows e2e（双机往返、启动 pull 不阻塞 ready、周期任务与单飞、pull 中停止、真实 kill -9 崩溃矩阵、卡住窗口、LF 字节一致；可选 50k pull 观测与 50k 崩溃恢复）、批运行记录与汇总 JSON 生成器，以及容器化真实远端（HTTP + SSH）验收 | `acceptance.ps1`、`summarize-acceptance.ps1`（从 `acceptance.jsonl` + 批运行记录生成汇总，勿手改）、`docker/docker-acceptance.ps1`（见 `results/p2-sync-git/README.md`） |
| `p2-disk-quota/` | P2 磁盘配额验收脚本：真实 `grain` 二进制在临时数据目录采集 `disk usage` 健康/超限/低空间 JSON 与人类输出、`doctor` 的 `drift_over_limit`/`free_space_low` 与退出码、`storage.minFreeBytes` 写前拒绝（`E_IO disk_full`，含 `drift restore`）与零残留检查、空数据目录只读语义（含 `settings.json` 不变），并运行聚焦单测采集零残留与 settings 生效一致性证据 | `collect-evidence.ps1 -WorkRoot <writable-temp-root>`（输出到 `results/p2-disk-quota/`，见其 `README.md`） |
| `p2-backup-export/` | P2 备份导出验收脚本：真实 `grain` 二进制走完整 CLI→daemon 路径采集导出 e2e（测试侧独立严格校验器、单包/分包、`--yes` 覆盖与旧卷清理、`size_limit`/`disk_full` 零写入）、长导出不阻塞业务写的确定性 seam 测试、跨平台确定性 spike 的包 sha256、50 MiB 单对象内存上界、双平台门禁（`cargo fmt`/clippy/全部 test target）与 50k 笔记整库导出观测（信息性；预期 `E_INVALID size_limit` 零写入）；另有 release 体积基线/当前对比脚本 | `collect-evidence.ps1`（Windows）、`collect-evidence.sh`（WSL ext4）、`measure-release-size.ps1`（S3）；输出到 `results/p2-backup-export/`，见其 `README.md` |
| `p2-backup-restore/` | P2 备份导入与恢复验收脚本：真实 `grain` 二进制采集 `backup.import` IPC/CLI 的验收 8/16/17/25、`E_BUSY` 面（replace 搬移窗口内 settings/index/doctor/notes.get/MCP `kb_store` 全 `E_BUSY` 且无迟到成功）、replace 各相位/merge 中途/curate 两阶段之间的 kill -9 收敛矩阵、`doctor` 备份恢复 finding code、双平台门禁、跨平台包互导（Windows↔Linux 包与内容 sha256）与 50k 级 merge/replace 信息性观测 | `collect-evidence.ps1`（Windows）、`collect-evidence.sh`（WSL ext4）；输出到 `results/p2-backup-restore/`，见其 `README.md` |
| `results/` | 探针与基准的 JSON/Markdown 输出（**生成文件不得手改**） | 由各入口生成；`p0-closeout/` 为已归档历史证据，`p0-residual-hardening/` 为残余加固证据根，`p0-final-closure/` 为最终收口证据根，`p1-vault-core/` 为 P1 密码库证据根，`p1-audit-core/` 为 P1 审计核心与验收 22 证据根，`p0-startup-reconcile/` 为 Windows 50k 启动对账优化证据根；`p2-sync-git/` 为 P2 git 同步证据根（Windows e2e/门禁/50k、Linux 门禁与 `docker/` 真实远端验收；其中 Windows 门禁/`sync::`、Linux 门禁与 7.7 容器验收为最终代码重跑，见其 `README.md`）；`p2-disk-quota/` 为 P2 磁盘配额证据根（`disk usage`/`doctor`/写前拒绝、零残留、空目录只读语义与双平台门禁，见其 `README.md`）；`p2-backup-export/` 为 P2 备份导出证据根（导出 e2e/独立严格校验器、长导出不阻塞写、双平台门禁、跨平台包 sha256、50 MiB 内存上界、release 体积、50k 观测，见其 `README.md`）；`p2-backup-restore/` 为 P2 备份导入与恢复证据根（验收 8/16/17/25、`E_BUSY`、kill -9 矩阵、跨平台包互导 sha256、双平台门禁、50k 信息性观测，见其 `README.md`） |

注意：

- 数据目录探针只在系统临时目录（`$TEMP` / `/tmp` / 等价的 Linux ext4 临时目录）下创建临时文件，运行后清理。
- WSL 的 `/mnt/*` 是 drvfs（非 Linux 原生文件系统），只用于跨 OS 传递源码/结果；**不要把 Cargo target 或 Grain 数据目录放这里**，Linux 测量数据目录必须在 ext4（如 `$HOME` 下的目录）。
- 这些验证不是 Grain 端到端验收；P0 里的崩溃矩阵、ACL 全链路、备份/分享等仍需在实现后补测。
- 性能/内存证据必须记录进程边界（`grain bench` 进程 vs 真实 daemon 进程）、语料类别（synthetic/public/operator）与 REP id；跨 REP 数字只作信息性对照（见 `p0-bench/REP.md` 与 `results/p0-residual-hardening/README.md`）。
- `preflight/bench-baselines.json` 是 REP × 平台 × commit 的历史基线登记表（由 `p0-bench/compare-baseline.py --register` 生成/维护）；**不要手改测量值**，测量证据只能由脚本重新生成。
