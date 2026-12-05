# P0 closeout 证据索引

> 本目录是 `p0-closeout` change 的验收证据根（生成文件，**不得手改**）。所有数字均可由对应脚本从原始 JSON/日志重算；报告引用时应同时给出路径与平台/进程边界。

## 目录与文件

| 路径 | 内容 | 进程/语料边界 |
|---|---|---|
| `prevalidation/rss-feasibility.json` | 实现前可行性验证：glibc arena 根因（默认 84–86MB → `M_ARENA_MAX=1` 59–61MB；writer arena 非主因）、8MiB 正文放大初测。**注：该文件冻结于实现前，文中 cap=2 的中间尝试已被 design D2 的最终 cap=1 取代** | daemon / 合成 50k |
| `ab/ab-idle.json`、`ab/ab-addendum.json` | 回答“优化不能挖东墙补西墙”：同树/同数据同机 A/B（默认 arena / 1 / 2 / 2+trim）的 RSS、startup、bench 对照；结论 arena=1 为 Pareto 改进 | daemon+bench / 合成 50k |
| `bench/summary.{json,md}` | 由 `preflight/p0-bench/summarize-closeout.py` 从原始 JSON 生成的双平台 bench+daemon 汇总（本文件可重跑生成） | bench 与 daemon 分列 |
| `bench/windows-50000-rep{1..3}.json`、`bench/linux-50000-rep{1..3}.json` | 合成语料 50k `grain bench --docs 50000` 3 次原始报告 | bench 进程 / 合成语料 |
| `bench/windows-env.json`、`bench/windows-runs.json`、`bench/logs/` | Windows bench 环境/运行脚本输出/命令日志 | bench 进程 |
| `rss/windows-daemon.json` | Windows 真实 daemon 50k 3 轮：稳态 RSS、CLI 热态、startup→ready、commit-p95 代理、原始样本与清理 | daemon / 合成 50k |
| `rss/linux-daemon.json` | Linux/WSL2 ext4 真实 daemon 50k 3 轮：`/proc/<pid>/status` 采样、内部/外部 startup、20 次查询、单篇写入、arena env | daemon / 合成 50k |
| `rss/linux-cli-hot.json` | Linux 20 次端到端 CLI 命令逐条 wall 与中位 | CLI+daemon / 合成 50k |
| `rss/body-memory-linux.json` | 8MiB 合法正文写入内存放大：1/2/4/8MiB 多 token 与 8MiB 单 token，写入前后 VmRSS/VmHWM/RssAnon | daemon / 合成 50k + 大正文 |
| `ci/windows.json`、`ci/linux.json` | 本地矩阵 `preflight/ci/run-local-matrix.{ps1,sh}` 的 stage 结果（Windows 10/10 pass；Linux 由 lead 在 WSL2 ext4 复跑） | 构建/测试门禁 |
| `ci/logs/` 与 `ci/*.log` | fmt/clippy/test/e2e/build/musl/bench 各 stage 原始日志 | 构建/测试门禁 |
| `e2e/degraded.json` + `degraded-full-e2e.log` + `daemon-unit.log` | startup 对账 watchdog 超时→degraded 的产品级 e2e 与单测 | 产品 daemon |
| `e2e/mcp-product.json` + `MCP_PRODUCT_SUMMARY.md` + `mcp-product-harness.json` | 产品 daemon `/mcp` 的 18 项 HTTP 断言（stateless/强制头/旧版本/401/tools list+call/GET+DELETE 405） | 产品 daemon |
| `ci/native-linux.json`、`ci/windows-cross-session.json` | 原生 Linux（非 WSL2）与 Windows 第二交互会话探针：当前环境 blocked（不伪造通过） | 环境 |

## 复跑命令

```powershell
# Windows
pwsh -File preflight/ci/run-local-matrix.ps1
pwsh -File preflight/p0-bench/run-bench-closeout-windows.ps1 -Exe target\release\grain.exe
pwsh -File preflight/p0-bench/measure-daemon-windows.ps1 -Exe target\release\grain.exe
py preflight/p0-bench/summarize-closeout.py
```

```bash
# Linux（仓库与数据目录必须在 ext4，不能用 /mnt/*；本机用 /root/closeout-wsl2）
cd /root/closeout-wsl2 && bash preflight/ci/run-local-matrix.sh
./target/release/grain bench --docs 50000 --json --out /mnt/e/M/Rust/grain/preflight/results/p0-closeout/bench/linux-50000-rep1.json
# 真实 daemon：见本会话 lead 脚本（50k 数据目录 + /proc 采样）；证据已在 rss/linux-daemon.json
```

## 历史口径说明（p0-residual-hardening 任务 7.4）

- `prevalidation/rss-feasibility.json` 中 `cap=2`（`M_ARENA_MAX=2`）是**历史中间值**：它只是预验证阶段的一个中间尝试，已被 `p0-residual-hardening` design D2 的最终 `M_ARENA_MAX=1`（cap=1，已实现）与后续 A/B 证据（`ab/ab-idle.json`、`ab/ab-addendum.json` 中 arena=1 为 Pareto 改进）取代。
- 该文件是**生成证据，保持原样、不得手改**；本节只是口径澄清，不构成新证据，也不改变历史记录的结论。
- 引用该文件时，应同时引用 design D2/后续 A/B 证据，不要把 cap=2 当作当前实现值。

## 已知未闭环（不得当作通过）

- 真实用户语料 `--corpus`（任务 2.5）：未提供语料，**未验证**。
- 原生 Linux x64（非 WSL2）与 Windows 跨会话/RDP 第二实例：当前环境 **blocked/未验证**（见 `ci/native-linux.json`、`ci/windows-cross-session.json`）。
- startup→`/health.ready`：Windows 中位 1528.6ms（3 轮 605.6/1528.6/1591.7；外部 CLI 启动口径）、Linux 内部中位 522ms（5 轮 490–1404ms），**均超 §9.1 300ms 目标**，保留 ❌。
- 8MiB 合法正文写入后 daemon RSS 放大（Linux 实测：单 token 8MiB ≈130–142MB；多 token 1/2/4/8MiB ≈185/321/618/1044MB）；已测量并记录为风险，**不并入 idle 稳态预算**，未修改 8MiB 契约。
