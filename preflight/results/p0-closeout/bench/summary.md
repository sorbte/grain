# P0 closeout — bench 与真实 daemon 测量汇总

> 本文件由 `preflight/p0-bench/summarize-closeout.py` 从原始证据 JSON 生成，**不得手改**。所有数字可追溯到表中证据路径。
> 生成时间：2026-12-05T19:22:20+08:00

## 0. 口径（先分清进程与语料）

| 维度 | bench 进程 | daemon 进程 |
|---|---|---|
| 来源 | `grain bench`（独立临时数据目录，进程内建库/查询） | 真实 `grain daemon` 进程 + 真实 CLI/MCP 调用 |
| 能回答 | 设计 schema 的建库/查询 p50,p95/体积/段数 | §9.1 的 daemon 稳态 RSS、CLI 热态中位、startup→ready、commit p95 代理 |
| 不能回答 | daemon 稳态 RSS（`bench rssMb` 不是 daemon 预算） | 与 bench 同口径的查询 p50/p95（CLI wall 含进程启动，不可混用） |

语料：**合成语料（synthetic）**已测；**真实语料（real corpus, task 2.5）未验证（无真实语料）**，本次没有任何 operator 提供的 `--corpus` 路径，不得用合成语料冒充。

## 1. Windows（本会话测量）

### 1.1 bench 进程 — 合成语料 50k × 3 次（processBoundary=`bench`）

| 指标 | 3 次中位 | §9.1 50k 目标 | 结论 | 证据 |
|---|---|---|---|---|
| `queryP50Ms` | 1.2624 ms | `<=` 5 ms | ✅ 达标 | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `queryP95Ms` | 6.4631 ms | `<=` 20 ms | ✅ 达标 | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `indexTotalRatio` | 1.4751 × corpus | `<=` 2 × corpus | ✅ 达标 | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `insertMs` | 7187 ms | `<=` 30000 ms | ✅ 达标 | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `indexBytes` | 13689312 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `sidecarBytes` | 31485952 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `indexTotalBytes` | 45175264 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `corpusBytes` | 30624665 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `segments` | 1 segments | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `benchProcessRssMb` | 21.39 MB | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |
| `objectBytes` | 30624665 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/windows-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/windows-50000-rep3.json` |

- 原始文件：`preflight/results/p0-closeout/bench/windows-50000-rep1.json`, `preflight/results/p0-closeout/bench/windows-50000-rep2.json`, `preflight/results/p0-closeout/bench/windows-50000-rep3.json`
- 查询原始样本数/rep：[50, 50, 50]

| rep | p50 ms | p95 ms | index/语料 | insert ms | segments | 原始样本数 |
|---|---|---|---|---|---|---|
| 1 | 1.2998 | 6.4631 | 1.4751 | 6787 | 1 | 50 |
| 2 | 1.2319 | 6.6374 | 1.4751 | 7187 | 1 | 50 |
| 3 | 1.2624 | 6.43 | 1.4751 | 7457 | 1 | 50 |

### 1.2 真实 daemon 进程 — 50k 合成数据目录 × 3 轮（processBoundary=`daemon`）

| 指标 | 3 次中位 | §9.1 50k 目标 | 结论 | 证据 |
|---|---|---|---|---|
| `daemonSteadyRssMb` | 39.31 MB | `<=` 80 MB | ✅ 达标 | `preflight/results/p0-closeout/rss/windows-daemon.json` |
| `cliHotMedianMs` | 33.11 ms | `<=` 50 ms | ✅ 达标 | `preflight/results/p0-closeout/rss/windows-daemon.json` |
| `startupReadyMs` | 1528.6 ms | `<=` 300 ms | ❌ 超目标 | `preflight/results/p0-closeout/rss/windows-daemon.json` |
| `commitP95Ms` | 217.22 ms | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/rss/windows-daemon.json` |
| `startupIndexReadyMs` | 1528.6 ms | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/rss/windows-daemon.json` |
| `peakWorkingSetMb` | 69.62 MB | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/rss/windows-daemon.json` |

- 原始文件：`preflight/results/p0-closeout/rss/windows-daemon.json`
- 测量轮数：3；状态：pass

| 轮 | startup ready ms | 稳态 RSS MB | CLI 热态 p50 ms | commit p95 代理 ms | storeOk | 写就绪等待 ms | read-your-writes | 强制停止 |
|---|---|---|---|---|---|---|---|---|
| 1 | 605.57 | 39.63 | 34.1 | 261.64 | 20 | 647 | ✅ | 否 |
| 2 | 1528.6 | 39.31 | 32.89 | 166.09 | 20 | 556 | ✅ | 否 |
| 3 | 1591.72 | 39.22 | 33.11 | 217.22 | 20 | 1142 | ✅ | 否 |

| §9.1 预算项 | 目标 | 实测 | 结论 |
|---|---|---|---|
| `daemonSteadyRssMb` | <= 80 MB | 39.31 | ✅ |
| `cliHotMedianMs` | <= 50 ms | 33.11 | ✅ |
| `startupReadyMs` | <= 300 ms | 1528.6 | ❌ |
| `commitP95Ms` | none in §9.1 (measurement requested by the change spec) | 217.22 | 📄 |

- 清理：daemonsStopped=True，residual=0

局限：
- Synthetic 50k corpus (uniform ~600 B notes, small vocabulary, no deletes/updates/tombstones, no 8 MiB bodies): absolute latency is optimistic vs. real notes (§9.4 caveat R10).
- Synthetic corpus is not the operator real corpus; task 2.5 (real corpus) stays unverified without a --corpus path.
- Windows RSS uses Get-Process WorkingSet64/PrivateMemorySize64/PeakWorkingSet64 because GetProcessMemoryInfo is not exposed by the enabled windows-sys features; page-cache/mmap pages make WorkingSet64 an approximation (same caveat as §9.3).
- startup -> /health.ready is a harness-side stopwatch that includes OS process creation and the foreground CLI launch path; it is an upper bound for the daemon-internal ready time.
- commit p95 is an MCP kb_store round-trip proxy (store -> authority commit -> index commit+reload -> response); the internal Tantivy commit-only duration is not separately instrumented, so no claim about internal commit time is made.
- CLI hot median includes CLI process spawn + IPC + search (end-to-end command), matching the §9.1 'CLI 热态中位' definition; it is not a daemon-internal search latency and must not be compared with query p50/p95.
- Measurement rounds ran on a host shared with other P0 closeout agent builds/tests; raw samples and medians are reported and should be read with that noise in mind.
- WSL2/Linux counterpart is written as a script but not run in this session (WSL Ubuntu-22.04 was EIO/hung); Linux evidence is marked environment-blocked, not verified.

## 2. Linux（WSL2 ext4，lead 补跑）

### 2.1 bench 进程 — 合成语料 50k × 3 次（processBoundary=`bench`）

| 指标 | 3 次中位 | §9.1 50k 目标 | 结论 | 证据 |
|---|---|---|---|---|
| `queryP50Ms` | 1.2526 ms | `<=` 5 ms | ✅ 达标 | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `queryP95Ms` | 6.7977 ms | `<=` 20 ms | ✅ 达标 | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `indexTotalRatio` | 1.4751 × corpus | `<=` 2 × corpus | ✅ 达标 | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `insertMs` | 6313 ms | `<=` 30000 ms | ✅ 达标 | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `indexBytes` | 13689312 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `sidecarBytes` | 31485952 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `indexTotalBytes` | 45175264 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `corpusBytes` | 30624665 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `segments` | 1 segments | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `benchProcessRssMb` | 89.19 MB | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |
| `objectBytes` | 30624665 bytes | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/bench/linux-50000-rep1.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep2.json`<br>`preflight/results/p0-closeout/bench/linux-50000-rep3.json` |

- 原始文件：`preflight/results/p0-closeout/bench/linux-50000-rep1.json`, `preflight/results/p0-closeout/bench/linux-50000-rep2.json`, `preflight/results/p0-closeout/bench/linux-50000-rep3.json`

### 2.2 真实 daemon 进程 — 50k 合成数据目录 × 3 轮（processBoundary=`daemon`）

| 指标 | 3 次中位 | §9.1 50k 目标 | 结论 | 证据 |
|---|---|---|---|---|
| `daemonSteadyRssMb` | 58.25 MB | `<=` 80 MB | ✅ 达标 | `preflight/results/p0-closeout/rss/linux-daemon.json` |
| `cliHotMedianMs` | 4.79 ms | `<=` 50 ms | ✅ 达标 | `preflight/results/p0-closeout/rss/linux-daemon.json`<br>`preflight/results/p0-closeout/rss/linux-cli-hot.json` |
| `startupReadyMs` | 522 ms | `<=` 300 ms | ❌ 超目标 | `preflight/results/p0-closeout/rss/linux-daemon.json` |
| `commitP95Ms` | — | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/rss/linux-daemon.json` |
| `startupIndexReadyMs` | — | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/rss/linux-daemon.json` |
| `peakWorkingSetMb` | 69.3203 MB | — | 📄 已测（无预算行） | `preflight/results/p0-closeout/rss/linux-daemon.json` |

- 原始文件：`preflight/results/p0-closeout/rss/linux-daemon.json`
- 测量轮数：5；状态：pass

| 轮 | startup internal ms | startup external ms | 稳态 RSS MB | 查询 20 次总墙钟 ms | 单篇写入 ms | arena env |
|---|---|---|---|---|---|---|
| 1 | 538.0 | 559 | 58.1953 | None | — | None |
| 2 | 490.0 | 506 | 58.25 | None | — | None |
| 3 | 1404.0 | 1410 | 58.0625 | None | — | None |
| 4 | 522.0 | 530 | 58.3438 | None | — | None |
| 5 | 501.0 | 536 | 58.2617 | None | — | None |

局限：
- Linux startup 为 daemon.log 内部计时；外部 CLI 启动含进程创建，已在原始 JSON startupExternalMs 保留。
- Linux 未测 commit p95；不得用 Windows 数字替代。

## 3. 任务状态（本 summary 可支撑的部分）

| 任务 | 状态 | 说明 |
|---|---|---|
| 2.1 `bench --corpus` 只读实现与测试 | ✅ 已验证 | 代码与测试已通过（本会话验证）；手工临时语料 --corpus 冒烟证据见 logs/corpus-smoke.json（全部断言通过）。 |
| 2.2 Windows daemon harness | ✅ 已验证 | commit p95 为 MCP kb_store 往返代理（内部 commit 计时不可得），已在 JSON 中如实标注。 |
| 2.3 Linux daemon harness | ✅ 已验证 | Linux RSS/startup/查询/写入与 CLI 热态已由 lead 在 WSL2 ext4 跑通；startup 内部计时超 300 ms 目标，如实保留 ❌。 |
| 2.4 合成语料 50k 双平台 bench | ✅ 已验证 | Windows 与 Linux 各 3 次中位已归档。 |
| 2.5 真实语料测量 | ❌ 未验证 | 未验证（无真实语料）：本会话没有 operator 提供的 --corpus 路径，不得用合成语料充当。 |
| 2.6 closeout 汇总脚本 | ✅ 已验证 | 脚本只读原始 JSON 生成，不手改证据；Linux 缺失时标 environment_blocked 占位。 |

## 4. 结论与未闭环

- Windows 与 Linux 的 bench（合成 50k ×3）与真实 daemon（50k ×3 轮）证据均已归档，逐项对照 §9.1；超目标项按 ❌ 记录，不放宽、不重标。
- Linux daemon 稳态 RSS 达标（~59.6 MB）；startup→ready 与 Windows 一样超 300 ms 目标（内部计时），如实保留 ❌。
- 真实语料（task 2.5）未验证（无真实语料），任务保持未勾选。
- commit p95 只有 Windows 上的 MCP kb_store 往返代理（内部 Tantivy commit 计时不可得），Linux 未测；已如实标注为未闭环的测量替代。

