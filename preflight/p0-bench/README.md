# preflight/p0-bench — P0 测量 harness 索引

本目录放 P0 性能/内存/启动测量脚本与基线工具。所有证据 JSON 由脚本生成，**不得手改**；结果目录约定见 `preflight/results/p0-residual-hardening/README.md`（本轮）与 `preflight/results/p0-closeout/README.md`（历史）。

## 1. 真实 daemon 测量

| 脚本 | 平台 | 说明 | 默认输出 |
|---|---|---|---|
| `measure-daemon-windows.ps1` | Windows | 50k 真实 daemon：**内部 `startup.timing`**（§9.1 budget 口径，task 2.1/2.2）+ 外部 CLI 启动（辅助，不参与预算）+ 稳态 RSS + CLI 热态 + commit-p95 代理 + provenance；`-Help`/`-ParseDaemonLog` 诊断；旧二进制缺事件时**明确报错退出 3** | `preflight/results/p0-closeout/rss/windows-daemon.json`（兼容默认）；本轮用 `-OutFile preflight/results/p0-residual-hardening/rss/windows-daemon.json` |
| `measure-daemon-linux.sh` | Linux/WSL2 | 参数 `--data-dir/--exe/--out` + `--reps/--docs/--skip-rebuild/--cli-runs/--mcp-samples`；内部 startup（N 次中位）、外部 CLI（辅助）、VmRSS 稳态、20 次 CLI 热态、MCP 查询/写入延迟、停止清洁性；数据目录**必须 ext4**，拒绝 `/mnt/*`、overlayfs、tmpfs | `--out` 指定，建议 `.../p0-residual-hardening/rss/linux-daemon.json` |
| `run-rss-residual-linux.sh` | Linux/WSL2 | 任务 6.1 一条命令重采：封装 `measure-daemon-linux.sh`，默认 `/root/grain/target/release/grain`、`/root/grain-residual-50k`、输出 `.../p0-residual-hardening/rss/linux-daemon.json` | 同上 |
| `measure-rss-linux.sh` / `run-rss-linux.sh` | Linux/WSL2 | p0-closeout 时期的分段/全流程 RSS 脚本（历史证据口径，保留） | `preflight/results/p0/bench/` |
| `measure-rss-windows.ps1` / `run-rss-windows.ps1` | Windows | p0-closeout 时期的 RSS 测量脚本（历史口径，保留） | `preflight/results/p0/bench/` |
| `observe-linux-overflow.sh` | Linux | watcher/log 反馈环观察（历史） | `preflight/results/p0/bench/` |

### startup.timing 事件契约（task 2.1，code 侧实现）

成功启动时 `daemon.log` 恰好一条 INFO 行包含标记与紧随的 JSON：

```
startup.timing {"startupMs":<f64 ms>,"phases":[{"name":"<stage>","ms":<cumulative f64>},...]}
```

harness 从 `.grain/daemon.log` 取**最后一次**出现（容忍轮转 `daemon.log.N`，N 越大越旧），校验 `startupMs`/`phases` 单调非降；取不到就报可操作的错误（退出 3），**绝不**把 CLI 父进程 clock 当内部 startup。

## 2. 大正文写入内存（design D4，task 4.3）

| 脚本 | 平台 | 说明 |
|---|---|---|
| `measure-body-memory-linux.py` | Linux/WSL2 | 1/2/4/8 MiB × 单/多 token，经真实 HTTP `/mcp` `kb_store` 写入；`/proc/<pid>/status` 采样 idle / write-after / +1s / +5s / restart-after；断言写入成功与内容长度；provenance 含 schema/repId/kernel/cpu/ram/binary sha256/dataDirFs；**写明“写入路径峰值，不是 §9.1 idle 稳态预算，8 MiB 契约未变”** |
| `measure-body-memory-windows.ps1` | Windows | 同上 best-effort；WorkingSet64/PeakWorkingSet64 近似并标注方法；失败如实记录、不伪造数字 |

输出建议：`preflight/results/p0-residual-hardening/memory/{linux,windows}-body-memory.json`。

## 3. 基线登记 / REP / 汇总

| 脚本 | 说明 |
|---|---|
| `compare-baseline.py` | 基线登记表工具（设计 D6）：`--register <evidence.json> --rep --platform --commit` 登记 REP × 平台 × commit 条目；`--compare <evidence.json> --rep` 输出 `reusable-history` / `needs-measurement` / `informational-cross-rep`（跨 REP 不判 pass/fail）；`--self-test`（23 项）；`--list` |
| `preflight/bench-baselines.json` | 由该脚本生成的登记表（已用 `p0-closeout` 证据 seed：`win-dev-01`/`wsl2-dev-01` × commit `475e3fa`，daemon/bench/cli-hot 共 9 条） |
| `collect-host-profile.ps1` / `.sh` | REP host fingerprint 采集（OS/构建/arch/VM/WSL2/CPU 核数/RAM/数据目录 fs/磁盘/电源/Defender·索引器/runner/并发/时间）；输出 JSON 含 `repId` |
| `REP.md` | REP 清单（`win11-dev-01`、`wsl2-ubuntu2204-dev-01`、`linux-ci-ubuntu2204-01`、可选原生 Linux 开发机）、必需字段、actual threshold 绑定/换机/重测规则 |
| `summarize-residual.py` | 只读 `preflight/results/p0-residual-hardening/{startup,memory,corpus,rss,bench,ci,verify}/` 原始 JSON + `bench-baselines.json`，生成 `bench/summary.{json,md}`：区分 bench/daemon、synthetic/public、expected/actual/provisional 门槛与 REP；每个数字带来源路径；缺失组列 `pending`；`--self-test`（23 项）、`--out-dir` |
| `summarize-closeout.py` / `summarize-bench.py` | p0-closeout / p0 历史的汇总脚本（保留） |

## 4. 合成语料与 bench

| 脚本 | 说明 |
|---|---|
| `gen-50k.py` / `gen-50k.ps1` / `gen-50k.sh` | 确定性 50k synthetic corpus（seed 20261205）生成器（Python 单一实现，两平台 wrapper） |
| `run-bench-linux.sh` / `run-bench-windows.ps1` | 合成语料 2000/10000/50000 × 3 次 `grain bench`（历史路径 `preflight/results/p0/bench/`） |
| `run-bench-closeout-windows.ps1` | p0-closeout 时期 Windows bench（3 次 50000 + env/provenance） |

## 5. 约定与安全

- REP/证据必须写清平台、进程边界、语料类别、门槛类别；跨 REP 数字仅信息性（`REP.md`）。
- Linux 数据目录必须在 ext4；脚本主动拒绝 `/mnt/*`、overlayfs、tmpfs。
- 不读写用户 vault/真实数据；默认数据目录都在仓库 `.buildtmp/` 或 `/root/` 临时目录。
- 生成证据不手改；需要新数字就重跑脚本，需要新基线就 `--register` 登记。
