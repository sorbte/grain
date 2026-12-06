# P0 final closure — 证据汇总（自动生成）

> 由 `preflight/p0-bench/summarize-final-closure.py` 从原始证据重算；**不得手改**。
> 生成时间：2026-12-06T13:05:23+08:00；证据根：`preflight/results/p0-final-closure`

## 1. 最终树 bench（3 次中位）

| 平台 | 档位 | 文件 | insertMs | p50 ms | p95 ms | index/语料 | 段数 |
|---|---|---|---|---|---|---|---|
| windows | 2000 | 3 | 1312 | 0.1513 | 0.4279 | 1.5638 | 1 |
| windows | 10000 | 3 | 2077 | 0.3847 | 1.7559 | 1.4964 | 1 |
| windows | 50000 | 3 | 4432 | 1.6267 | 8.3783 | 1.4751 | 1 |
| linux | 2000 | 3 | 2219 | 0.1244 | 0.3889 | 1.5638 | 1 |
| linux | 10000 | 3 | 2179 | 0.3454 | 1.6425 | 1.4964 | 1 |
| linux | 50000 | 3 | 5533 | 1.6137 | 8.3802 | 1.4751 | 1 |

> §9.1 目标：insert ≤30 s、p50 ≤5 ms、p95 ≤20 ms、index/语料 ≤2.0×。

## 2. 8 MiB 大正文写入内存（final2，REP 绑定）

| 平台 | peak MB | settled MB | 峰值判定（actual ≤384） | settled（expected ≤128） | 源 |
|---|---|---|---|---|---|
| windows | 358.46 | 20.64 | pass | pass | `preflight/results/p0-final-closure/memory/windows-body-memory-final2.json` |
| linux | 357.75 | 41.16 | pass | pass | `preflight/results/p0-final-closure/memory/linux-body-memory-final2.json` |

> 峰值是写路径 VmHWM / WorkingSet64 近似，不是 idle 稳态 RSS；actual threshold 记录在 `docs/architecture.md` §9.1/§9.1.1。

## 3. daemon 内部 commit p95

| 平台 | 状态 | 样本 | p50 ms | p95 ms | max ms | 源 |
|---|---|---|---|---|---|---|
| windows | measured | 31 | 69.689 | 93.012 | 94.571 | `preflight/results/p0-final-closure/commit-p95/windows-commit-p95.json` |
| linux | measured | 30 | 127.321 | 192.119 | 354.583 | `preflight/results/p0-final-closure/commit-p95/linux-commit-p95.json` |

> 解析 daemon `index.commit.timing` 事件；不是 MCP/CLI 往返代理。

## 4. 严格冷重建观察（auxiliary）

- Linux：observed，3 轮，median 19563.552 ms（preflight/results/p0-final-closure/rebuild/linux-cold-rebuild.json）
- Windows：not completed within 300 s CLI wait（preflight/results/p0-final-closure/rebuild/windows-cold-rebuild-smoke2.json）

> 端到端 `grain index rebuild` 包含 daemon startup/recovery，不可与 §9.1 bench insertMs 直接比较。

## 5. 待补/延期

- CI 原生 Linux/Windows 证据：pending（本次提交后由 GitHub Actions 产出并取回）。
- 24 h soak：deferred to P4（not measured，不属 §13 P0 退出标准）。
- Windows 50k 冷重建：300 s 内未完成，记录为运维风险。
- Linux gnu 二进制 17.75 MiB > 14 MB expected：已知信息性偏差。
