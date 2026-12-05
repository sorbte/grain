# P0 bench 汇总：Windows + WSL2 双平台（2k/10k/50k ×3）与 daemon 50k 稳态 RSS

- 对应：`docs/architecture.md` §9.1（预算目标）/ §9.3（测量方法）；P0 任务 4.8/4.9、验收 27
- 生成：2026-12-05T11:52:52.330199+08:00，由 `preflight/p0-bench/summarize-bench.py` 读取原始 JSON 自动生成，**勿手改**
- 数据目录：`bench/`（原始逐次 JSON 保留在同目录，本文件只做聚合）
- bench 口径：`grain bench --docs <2000|10000|50000> --out <file> --json`，release 独立进程 × 3，每指标取中位；语料为确定性合成语料（seed 7454127438696546305，约 613 B/篇）
- RSS 口径：**真实 `grain daemon` 进程**采样（Windows `Get-Process WorkingSet64`；Linux `/proc/<pid>/status VmRSS`），稳态度量 = ready + 2 s 后 3 次 1 s 间隔取中位；`grain bench` 的 `rssMb` 是进程内 harness 数，**不是** daemon 预算，单独记录、不参与 §9.1 RSS 判定
- 证据等级：本文件所有数字均来自真实运行并保留原始 JSON；未测/不可比项在 §5 显式列出

## 0. 结论摘要（50k 档，§9.1 判定）

| 指标（50k） | §9.1 目标 | Windows 中位 | Linux 中位 | 判定 |
|---|---|---|---|---|
| 查询 p50 | ≤5 ms | 1.4 ms | 1.26 ms | ✅ / ✅ |
| 查询 p95 | ≤20 ms | 7.38 ms | 6.48 ms | ✅ / ✅ |
| 索引重建（bench insertMs） | ≤30 s | 7,697 ms | 4,689 ms | ✅ / ✅ |
| index/语料（indexTotalRatio） | ≤2.0× | 1.48× | 1.48× | ✅ / ✅ |
| **daemon 稳态 RSS** | ≤80 MB | **40.73（重启 48.01） MB** | **126.73（重启 94.78） MB** | ✅ / ❌（另见 §3） |

> 说明：20 条 CLI 查询 wall 时间（Windows 实测中位约 22 ms，Linux 见 §3）包含进程启动 + IPC，只作为冒烟读操作证据，**不可**与 §9.1 daemon 内部 p95 对比；§9.1 的“CLI 热态中位 ≤50 ms”与“启动到 ready”本轮未单独测，列为未闭环（§5）。

## 1. Windows 原生 bench（16 vCPU / i7-11700，rustc 1.100.1）

- 环境：Microsoft Windows NT 10.0.26100.0；11th Gen Intel(R) Core(TM) i7-11700 @ 2.50GHz；logicalCpus=16；rustc `rustc 1.100.1 (20ddd0171 2026-11-25)`；binary 17,464,320 B (16.66 MB)（2026-12-05T10:13:42.4278128+08:00）
- 复跑：`E:\M\Rust\grain\target\release\grain.exe bench --docs <n> --out preflight/results/p0/bench/windows-<n>-rep<k>.json --json`（bench 二进制构建于 10:13，早于 IPC 超时修复；bench 路径不经长任务 IPC，不受影响，RSS 复测使用修复后二进制，见 §3）

| 指标 | 2,000 篇 | 10,000 篇 | 50,000 篇 |
|---|---|---|---|
| insertMs | 1,349 ms | 3,311 ms | 7,697 ms |
| queryP50Ms | 0.13 ms | 0.4 ms | 1.4 ms |
| queryP95Ms | 0.36 ms | 2.28 ms | 7.38 ms |
| indexBytes | 642,756 B (0.61 MB) | 2,872,236 B (2.74 MB) | 13,689,312 B (13.06 MB) |
| sidecarBytes | 1,273,856 B (1.21 MB) | 6,295,552 B (6.00 MB) | 31,485,952 B (30.03 MB) |
| indexTotalBytes | 1,916,612 B (1.83 MB) | 9,167,788 B (8.74 MB) | 45,175,264 B (43.08 MB) |
| indexTotalRatio | 1.56× | 1.50× | 1.48× |
| corpusBytes | 1,225,602 B (1.17 MB) | 6,126,621 B (5.84 MB) | 30,624,665 B (29.21 MB) |
| segments | 1 | 1 | 1 |
| rssMb | 16.22 | 18.99 | 20.59 |

> `rssMb` 为 `grain bench` 进程内 VmRSS/WorkingSet，仅存档，**未参与** §9.1 daemon RSS 判定。

§9.1 判定（2k / 10k / 50k）：

| 指标 | 2,000 篇 | 10,000 篇 | 50,000 篇 | §9.1 目标 |
|---|---|---|---|---|
| insertMs | ✅ | ✅ | ✅ | ≤5 s / ≤12 s / ≤30 s |
| queryP50Ms | ✅ | ✅ | ✅ | ≤2 / ≤3 / ≤5 ms |
| queryP95Ms | ✅ | ✅ | ✅ | ≤5 / ≤8 / ≤20 ms |
| indexTotalRatio | ⚠️ | ✅ | ✅ | ≤2.0× |

## 2. Linux / WSL2 ext4 bench（4 vCPU，rustc 1.100.1）

- 环境：5.15.167.4-microsoft-standard-WSL2；11th Gen Intel(R) Core(TM) i7-11700 @ 2.50GHz；logicalCpus=4；rustc `rustc 1.100.1 (20ddd0171 2026-11-25)`；binary 18,390,008 B (17.54 MB)；filesystem ext4 (TMPDIR=$TMPDIR, repo/data on /root)
- 复跑：`cargo build -p grain --release` 后 `grain bench --docs <n> --out preflight/results/p0/bench/linux-<n>-rep<k>.json --json`（仓库副本 /root/grain-bench；数据目录在 ext4，不用 /mnt）

| 指标 | 2,000 篇 | 10,000 篇 | 50,000 篇 |
|---|---|---|---|
| insertMs | 246 ms | 929 ms | 4,689 ms |
| queryP50Ms | 0.12 ms | 0.29 ms | 1.26 ms |
| queryP95Ms | 0.38 ms | 1.44 ms | 6.48 ms |
| indexBytes | 642,756 B (0.61 MB) | 2,872,236 B (2.74 MB) | 13,689,312 B (13.06 MB) |
| sidecarBytes | 1,273,856 B (1.21 MB) | 6,295,552 B (6.00 MB) | 31,485,952 B (30.03 MB) |
| indexTotalBytes | 1,916,612 B (1.83 MB) | 9,167,788 B (8.74 MB) | 45,175,264 B (43.08 MB) |
| indexTotalRatio | 1.56× | 1.50× | 1.48× |
| corpusBytes | 1,225,602 B (1.17 MB) | 6,126,621 B (5.84 MB) | 30,624,665 B (29.21 MB) |
| segments | 1 | 1 | 1 |
| rssMb | 19.8 | 32.45 | 90.64 |

> `rssMb` 为 bench 进程内 VmRSS（含 mmap 索引页），仅存档，**未参与** §9.1 daemon RSS 判定。

§9.1 判定（2k / 10k / 50k）：

| 指标 | 2,000 篇 | 10,000 篇 | 50,000 篇 | §9.1 目标 |
|---|---|---|---|---|
| insertMs | ✅ | ✅ | ✅ | ≤5 s / ≤12 s / ≤30 s |
| queryP50Ms | ✅ | ✅ | ✅ | ≤2 / ≤3 / ≤5 ms |
| queryP95Ms | ✅ | ✅ | ✅ | ≤5 / ≤8 / ≤20 ms |
| indexTotalRatio | ⚠️ | ✅ | ✅ | ≤2.0× |

## 3. daemon 50k 稳态 RSS（真实进程，§9.1 口径）

| 平台 / 测量轮 | 文件 / 状态 | rows | 稳态 RSS（§9.1 判定口径） | 次要内存指标 | 峰值 | index/语料 | 判定 |
|---|---|---|---|---|---|---|---|
| Windows（全流程） | `rss-50k-windows.json` / **ok**（pass） | 50,000 | **40.73 MB** | private 31.79 MB | 109.39 MB（peakWorkingSetMb，含重建） | 1.46× | ✅ |
| Windows（重启测量） | `rss-50k-windows-restart.json` / **pass** | 50,000 | **48.01 MB** | private 38.55 MB | 69.09 MB（peakWorkingSetMb，不含重建） | 1.46× | ✅ |
| Linux/WSL2（全流程） | `rss-50k-linux.json` / **ok**（pass） | 50,000 | **126.73 MB** | RssAnon 115,756 kB | 144.73 MB（peakVmHwmMb，含重建） | 1.46× | ❌ |
| Linux/WSL2（重启测量） | `rss-50k-linux-restart.json` / **pass** | 50,000 | **94.78 MB** | RssAnon 80,216 kB | 94.78 MB（peakVmHwmMb，不含重建） | 1.46× | ❌ |

> 状态说明：`run-rss-windows.ps1` 写入的 `ok` 与 `measure-rss-windows.ps1` / `run-rss-linux.sh` 的 `pass` 同义，均表示该轮运行通过。全流程轮的峰值包含进程内重建（§9.2 重建 writer），重启测量轮峰值不含重建；§9.1 判定只看稳态值。
> 取证注：`rss-50k-windows.json` 的 `steps[rebuild].note` 文本由修复前的脚本版本生成（仍提到 300 s 超时），但同一条步骤的真实字段为 `cliExitCode=0 / cliWallMs=392106 / daemonCompletionMs=392106`——即修复后的 CLI 长调用自行跑完；脚本说明已更新，后续复跑会写新文本。
> Linux 为 watcher/logging 修复后的复测（watch CORE mask、Engine event sink→Logger 轮转、IPC 无全局读超时）；修复前数据（713.14 / 147.46 MB、约 5.8 MB/s 空载增长、287 MB 的 daemon.log.1 与 99 次 watch.overflow）保留在 `rss-50k-linux-overflow-observation.json` 与 `logs/rss-50k-linux-prefix-*.json`。明细中的 daemon.log* 大小/事件计数用于确认不再有 overflow 洪泛、且受轮转策略约束。

### windows 明细

- 文件：`rss-50k-windows.json`；status=`ok`；生成时间 2026-12-05T11:06:18.8725531+08:00；语料 30,610,257 B
- 二进制：`E:\M\Rust\grain\target\release\grain.exe`，17,464,320 B (16.66 MB)，构建时间 2026-12-05T10:43:56.8572742+08:00
- 索引：rows=50,000，segments=1，tantivy=12,905,331 B (12.31 MB)，meta.db=31,784,960 B (30.31 MB)，indexTotalBytes=44,690,291 B (42.62 MB)，ratio=1.46×
- 方法：Windows Get-Process WorkingSet64 / PrivateMemorySize64 / PeakWorkingSet64；稳态规则 = ready + 2 s settle，3 次 1 s 间隔取中位
- 收编/重建步骤：`index rebuild --accept-external (background CLI + daemon-completion poll)`，elapsed=392,106 ms，ok=True，cliExit=0，cliWall=392106 ms，daemonCompletion=392106 ms
- 20 次 `notes search` CLI wall：min/p50/max = 18.03/21.39/27.22 ms（含进程启动 + IPC，不是 daemon 内部 p95）
- 判定：✅ — daemon steady 40.73 MB ≤ target (headroom 49.1%)
- 局限：单次全流程运行；合成语料；与 bench 的 `rssMb` 口径不同（见测量口径）
- 补充测量（重启，纯稳态；峰值不含重建）：`rss-50k-windows-restart.json`，status=`pass`，稳态 RSS 48.01 MB，次要 38.55 MB，峰值 69.09 MB，判定 ✅

### linux 明细

- 文件：`rss-50k-linux.json`；status=`ok`；生成时间 2026-12-05T11:48:23.967256+08:00；语料 30,610,257 B
- 二进制：`/root/grain-bench/target/release/grain`，18,415,992 B (17.56 MB)，构建时间 2026-12-05 11:45:03.417892171 +0800
- 索引：rows=50,000，segments=1，tantivy=12,909,427 B (12.31 MB)，meta.db=31,784,960 B (30.31 MB)，indexTotalBytes=44,694,387 B (42.62 MB)，ratio=1.46×
- 方法：Linux /proc/<pid>/status VmRSS / VmHWM (RssAnon as secondary)；稳态规则 = ready + 2 s settle，3 次 1 s 间隔取中位
- 收编/重建步骤：`index rebuild --accept-external (background CLI + daemon-completion poll)`，elapsed=175,506 ms，ok=True，cliExit=0，cliWall=175505 ms，daemonCompletion=170496 ms
- 20 次 `notes search` CLI wall：min/p50/max = 5/7/15 ms（含进程启动 + IPC，不是 daemon 内部 p95）
- 判定：❌ — daemon steady 126.73 MB > target 80 MB
- 局限：单次全流程运行；合成语料；与 bench 的 `rssMb` 口径不同（见测量口径）
- 补充测量（重启，纯稳态；峰值不含重建）：`rss-50k-linux-restart.json`，status=`pass`，稳态 RSS 94.78 MB，次要 80216 kB，峰值 94.78 MB，判定 ❌
- 全流程轮 daemon.log*：共 3,790 B (0.00 MB)，最大文件 3,790 B (0.00 MB)，阈值 10,485,760 B (10.00 MB) × keep 5；事件计数 {"reconcile.completed": 1, "reconcile.unregistered": 2, "recovery.completed": 1}；watch.overflow=0，reconcile.unregistered=2；轮转约束内=True
- 重启测量轮 daemon.log*：共 1,909 B (0.00 MB)，最大文件 1,909 B (0.00 MB)，阈值 10,485,760 B (10.00 MB) × keep 5；事件计数 {"recovery.completed": 1}；watch.overflow=0，reconcile.unregistered=0；轮转约束内=True
- **诊断（post-fix，diagnostic-watch-overflow-observation）**：t=5.0s VmRSS=82.77MB，log=1,270 B (0.00 MB)；t=20.1s VmRSS=82.79MB，log=1,270 B (0.00 MB)；t=35.0s VmRSS=82.79MB，log=1,270 B (0.00 MB)；窗口约 30.0 s，RSS 增长 0.5 kB/s（82.77 → 82.79 MB）。
- 诊断校验：rssNoGrowth=True；rssAtEndUnder80Mb=False；noWatchOverflow=True；daemonLogWithinRotationPolicy=True。
- 修复前对比（`rss-50k-linux-overflow-observation.json`）：RSS 增长 5,792.2 kB/s（110.66 → 223.79 MB）。

## 4. 环境

| 项 | Windows | Linux / WSL2 |
|---|---|---|
| OS | Microsoft Windows NT 10.0.26100.0 | 5.15.167.4-microsoft-standard-WSL2 |
| CPU / vCPU | 11th Gen Intel(R) Core(TM) i7-11700 @ 2.50GHz / 16 | 11th Gen Intel(R) Core(TM) i7-11700 @ 2.50GHz / 4 |
| Rust | rustc 1.100.1 (20ddd0171 2026-11-25) | rustc 1.100.1 (20ddd0171 2026-11-25) |
| 文件系统 | NTFS (E:) | ext4（数据与 target 均在 /root，不在 /mnt） |
| bench 二进制 | 17,464,320 B (16.66 MB) | 18,390,008 B (17.54 MB) |

- 源码指纹（crates/**/*.rs + Cargo.toml）：`3a29c19dd787f02a1ce7fc4ef212473d4fe96dfdd48831711e93f31e70c83dc7`（52 个文件）；Cargo.lock sha256 `d989a2d0baceb7941e945deb412af89a56391ddd92a2021dddf4e7c61a6922a1`
- 注意：本汇总生成时 `crates/**` 仍在被其他并行任务修改（最近 mtime 晚于 RSS 二进制的构建时间），因此上面的源码指纹对应“生成汇总时刻”的工作树，不代表 bench/RSS 二进制构建时的快照；二进制构建时间见 §3/§4。
- 注意：bench 原始 JSON 的构建时间早于本文件生成时间；Windows/Linux bench 二进制分别产生于 10:13 / 10:14（不含随后对 `ipc_client.rs` 的全局读超时修复，也不含 Linux watcher/logging 修复）。RSS 复测使用各自修复后重新构建的二进制：Windows `grain.exe` 2026-12-05T10:43:56.8572742+08:00（17,464,320 B (16.66 MB)），Linux `/root/grain-bench` 2026-12-05 11:45:03.417892171 +0800（18,415,992 B (17.56 MB)，watcher/logging 修复后复测）。bench 路径与长任务 IPC/watcher 无关，bench 数字不受这些修复影响；RSS 的 IPC 长调用与 watcher 修复证据见 §3。

- 环境备注：Windows bench runs were taken on the shared Windows 11 host while other repository validation (cargo builds/tests) ran concurrently; Linux bench runs are on WSL2 Ubuntu-22.04 (ext4) with 4 vCPU. rssMb in bench JSONs is the in-process harness number, not daemon steady state.

## 5. 已验证 / 未闭环

**已验证（有运行证据 + 原始 JSON）**

- 18 次 bench 真实运行（Windows/Linux × 2k/10k/50k × 3 rep），每指标取 3 次中位；原始 JSON 全部保留。
- 设计 schema 的查询 p50/p95 在双平台三档均显著低于 §9.1 目标（见 §1/§2）。
- 索引重建（bench insertMs）双平台三档均在 §9.1 目标内。
- indexTotalRatio（含 meta.db 侧车）双平台三档约 1.49–1.56×，低于 ≤2.0× 目标。
- daemon 50k 稳态 RSS 双平台都有真实进程采样证据（Windows Get-Process / Linux /proc，见 §3）；RSS 判定使用 daemon 数，不使用 bench 进程 rssMb。**判定结果：Windows ✅（40.73 / 重启 48.01 MB ≤80 MB）；Linux ❌（全流程 126.73 / 重启 94.78 MB；30 s 空载稳态 82.77–82.79 MB，增长 0.5 kB/s；watch.overflow=0；daemon.log* 最大 3,790 B (0.00 MB)）**。
- Windows 50k 数据目录在完整重建后可正常重启并复用（重启测量 `rss-50k-windows-restart.json` status=pass，稳态 RSS 约 48 MB）；此前一次重启失败经查是另一个进程在 10:38:59 中止式删除对象桶导致（对象目录被部分清空、notes 与 authority.db 完好），不是 grain recovery 缺陷，取证见 `logs/rss-50k-windows-degraded-datadir.json`。
- IPC 长任务修复已验证：`index rebuild --accept-external` 收编 50k 文件的 CLI 调用在修复后自行跑完——Windows 全流程轮 cliExit=0 / cliWall=392106 ms（直接超过旧 300 s 全局读超时仍成功），Linux 全流程轮 cliExit=0 / cliWall=175505 ms（见 §3 明细）。
- Windows 与 Linux 的 bench 数字口径一致（同一 bench 二进制源码、同一确定性语料、同一指标 schema）；RSS 口径按平台分别为 WorkingSet64 / VmRSS，已在 §3 标注。
- Linux watcher/logging 修复复测：30 s 空载 RSS 增长 0.5 kB/s（修复前约 5,792.2 kB/s）；watch.overflow 0 次（修复前单轮 99 次）；daemon.log* 共 3,790 B (0.00 MB)、最大文件 3,790 B (0.00 MB)，在 daemon.logMaxBytes×keep 轮转约束内（修复前一次全流程运行残留 287,425,021 B 的 daemon.log.1 与 2,445,325 条 reconcile.unregistered）。修复前证据保留为 `rss-50k-linux-overflow-observation.json` 与 `logs/rss-50k-linux-prefix-*.json`。

**未闭环 / 口径限制**

- 真实用户语料：bench/ RSS 均使用确定性合成语料（~613 B/篇、词表小、无删除/更新/tombstone、无 8 MiB 正文），绝对延迟偏乐观（§9.4 R10）；真实语料 p95 未测。
- RSS/长稳态：每个平台各两次运行（全流程 + 重启测量）+ Linux 一次 30 s 空载观察，未做 3 次中位、未做 24 h soak / 段合并 / watch 压力下的 RSS 漂移验证。
- **Linux 修复后 RSS 仍未完全进入 §9.1 ≤80 MB（❌ 轻微超标，剩余优化/评审项）**：30 s 空载稳态 82.77–82.79 MB（RssAnon≈74.6 MB + RssFile≈10.1 MB，增长 0.5 kB/s），重启测量 post-start 87.22 MB / 20 查询后 94.78 MB，全流程轮 126.73 MB（含进程内重建后的分配器保留）。距 ≤80 MB 目标差 3.5%–18.5%；watcher/logging 修复目标（不增长、无 overflow、日志受轮转约束）已达成，但 RSS 预算需继续优化或按 §9.1 校准政策评审（WSL2 4 vCPU，VmRSS 含 mmap 索引页）。
- §9.1「CLI 热态中位 ≤50 ms」：`cliHotP50Ms` 在本 bench harness 中未测（原始 JSON 记为 0.0），属于未验证；只有 RSS 证据里附带 20 次 CLI wall（含进程启动+IPC，约 21–29 ms，仅作冒烟参考）。
- §9.1「启动到 /health.ready ≤150/200/300 ms」：daemon start 实测含启动对账/恢复（Windows 约 2.5 s、Linux 约 0.1–0.3 s 重启），口径与目标不同，未按目标判定。
- bench 的 `rssMb` 是进程内 harness 数，Linux 约 90 MB 与 daemon 稳态不是同一口径（daemon 数见 §3）；不得把 bench rssMb 当 daemon 预算。
- Windows bench 与 Linux bench 的整进程 wallSec 差异很大（50k：Windows 约 176–184 s，Linux 约 6.6 s），主要来自 NTFS 上逐篇写 50k 对象文件的 I/O 成本，不是索引/查询差异；§9.1 的 insertMs 口径相同（见 §1/§2）。
- 两平台 CPU 配额不同（Windows 16 vCPU vs WSL2 4 vCPU），查询/重建中位不可直接横比到同一预算判定，只分别对照 §9.1；Linux 数字来自 WSL2，原生 Linux 未测。
- Linux release 二进制约 18.4 MB，未 strip；§9.1 目标 Linux ≤14 MB，需 strip 后复测（Windows 17.5 MB 在 ≤36 MB 内）。

## 6. 证据文件与复跑命令

原始证据（同目录，均为脚本真实产出，勿手改）：

- `windows-{2000,10000,50000}-rep{1,2,3}.json`、`linux-{2000,10000,50000}-rep{1,2,3}.json`：18 次 bench 原始报告（BenchReport v1）
- `windows-env.json` / `linux-env.json`：平台与二进制元数据
- `windows-runs.json` / `linux-runs.tsv`：逐次运行索引（含整进程 wallSec）
- `rss-50k-windows.json` / `rss-50k-linux.json`：daemon 50k 全流程轮稳态 RSS（真实进程采样，含进程内重建）
- `rss-50k-windows-restart.json` / `rss-50k-linux-restart.json`：在已建好的 50k 索引上重启 daemon 的稳态 RSS（峰值不含重建）
- `rss-50k-linux-overflow-observation.json` / `rss-50k-linux-overflow-observation-v2.json`：Linux 空载 30 s 诊断（修复前 / 修复后），含 RSS 增长、daemon.log* 大小与事件计数对比
- `logs/rss-50k-linux-prefix-full-flow.json` / `logs/rss-50k-linux-prefix-restart.json`：Linux watcher/logging 修复前的 RSS 证据备份（未修改，用于前后对比）
- `logs/`：脚本运行日志、rebuild 日志、RSS 采样明细、历史轮次备份与实际运行记录；`logs/rss-50k-windows-degraded-datadir.json` 记录一次数据目录被外部进程部分删除的取证
- `summary.json` / `summary.md`：本汇总（由 `preflight/p0-bench/summarize-bench.py` 生成）

复跑：

```powershell
cargo build -p grain --release
pwsh -File preflight/p0-bench/run-bench-windows.ps1        # Windows bench 3x3
pwsh -File preflight/p0-bench/run-rss-windows.ps1          # Windows daemon 50k 全流程 RSS
pwsh -File preflight/p0-bench/measure-rss-windows.ps1      # Windows 重启稳态 RSS（复用已建索引）
python preflight/p0-bench/summarize-bench.py
```

```bash
# WSL2 Ubuntu-22.04（ext4；仓库副本 /root/grain-bench，排除 target/.git/.buildtmp）
bash preflight/p0-bench/run-bench-linux.sh
bash preflight/p0-bench/run-rss-linux.sh                    # Linux daemon 50k 全流程 RSS
bash preflight/p0-bench/measure-rss-linux.sh                # Linux 重启稳态 RSS（复用已建索引）
bash preflight/p0-bench/observe-linux-overflow.sh           # Linux watch.overflow / RSS 增长诊断
```

---

生成器：`preflight/p0-bench/summarize-bench.py`；目标来源：`docs/architecture.md` §9.1（设计约束，不是已验证预算）。
