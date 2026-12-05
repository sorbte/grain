# §9.1 before/after —— 50k 合成语料（`p0-residual-hardening`, task 3.4）

> 本文件是**报告表格**（人工汇总，数字全部由脚本从原始证据 JSON 读出、未手改任何证据）。所有数值都能按「证据」列指到的生成 JSON 复核；JSON 由 `preflight/p0-bench/`、`preflight/corpus/` 下的脚本生成，生成文件本身不得手改。
>
> **判定口径**：before = `p0-closeout`（commit `475e3fa`）历史证据；after = 本次 `p0-residual-hardening` 最终代码在**本机 REP** 上的新证据。§9.1 门槛是 **expected threshold（期望门槛）**，未改标 actual threshold；✅/❌ 只表示 after 相对 §9.1 期望门槛，**不是**跨 REP 的 before/after 回归判定。跨 REP 数字按 design D2/D6 只作信息性对照（`preflight/p0-bench/compare-baseline.py` 把本次证据全部归类为 `informational-cross-rep`，0 个 pass/fail 结论）。
>
> REP：before 为 `win-dev-01`（Windows）/ `wsl2-dev-01`（WSL2）；after 为 `win11-dev-01` / `wsl2-ubuntu2204-dev-01`（定义见 `preflight/p0-bench/REP.md`）。同机 A/B 对照列为 pre-change 二进制（`target/release/grain-prechange.exe` / `/root/grain-prechange`）在同一 REP 的同口径实测，仅作优化前后对照，不替代 §9.1 判定。

## 1. Windows 50k（daemon + bench）

| 指标（50k 合成语料） | §9.1 50k 期望门槛 | before（p0-closeout @475e3fa） | 同机 A/B：pre-change 二进制 | after（本次 final） | after vs 门槛 | 证据（before → after） |
|---|---|---|---|---|---|---|
| 启动→`/health.ready`（**daemon 内部** `startup.timing`） | ≤300 ms | **not measured**（仅外部口径 `startupReadyMs`=1528.6 ms，按 design D3 不计入预算比较） | 430.77 ms | **292.40 ms** | ✅ | `preflight/results/p0-closeout/rss/windows-daemon.json` → `preflight/results/p0-residual-hardening/rss/windows-daemon.json`（`medians.internalStartupMs`；A/B：`rss/windows-daemon-baseline.json`） |
| daemon 稳态 RSS（WorkingSet64） | ≤80 MB | 39.31 MB | 42.59 MB | **42.04 MB** | ✅ | 同上（`medians.steadyWorkingSetMb`） |
| CLI 热态中位 | ≤50 ms | 33.11 ms | 33.96 ms | **33.56 ms** | ✅ | 同上（`medians.cliHotP50Ms`） |
| 查询 p50（bench 进程） | ≤5 ms | 1.2624 ms | n/a（A/B 未跑 bench） | **1.2499 ms** | ✅ | `p0-closeout/bench/windows-50000-rep{1,2,3}.json` → `p0-residual-hardening/bench/windows-50000-rep{1,2,3}.json`（3 次中位） |
| 查询 p95（bench 进程） | ≤20 ms | 6.4631 ms | n/a | **6.3828 ms** | ✅ | 同上 |
| 索引重建/插入（`insertMs`，bench 进程**代理**） | ≤30000 ms | 7187 ms | n/a | **4595 ms** | ✅（代理口径；§9.1「冷进程 3 次中位」的独立重建见 §5 not measured） | 同上 |
| index/语料 | ≤2.0× | 1.4751× | n/a | **1.4751×** | ✅ | 同上（`indexTotalRatio`） |
| 合法 8 MiB 正文写入**峰值**（写路径，暂定） | ≤256 MB（expected-provisional） | **not measured**（Windows 无 closeout 大正文证据） | n/a | **406.32 MB** | ❌ 超暂定预算 | `preflight/results/p0-residual-hardening/memory/windows-body-memory.json`（`budgetComparison.writePeakWorkingSetMb`） |
| 8 MiB 写入后 settled（+5 s） | ≤128 MB（expected-provisional） | not measured | n/a | **20.67 MB** | ✅ | 同上（`budgetComparison.writeSettledWorkingSetMb`） |

## 2. Linux/WSL2 50k（daemon + bench，ext4）

| 指标（50k 合成语料） | §9.1 50k 期望门槛 | before（p0-closeout @475e3fa） | 同机 A/B：pre-change 二进制 | after（本次 final） | after vs 门槛 | 证据（before → after） |
|---|---|---|---|---|---|---|
| 启动→`/health.ready`（**daemon 内部**） | ≤300 ms | 522 ms（5 轮内部中位；before 即 ❌） | 258.201 ms | **163.422 ms** | ✅ | `preflight/results/p0-closeout/rss/linux-daemon.json`（`runs[].startupInternalMs`）→ `preflight/results/p0-residual-hardening/rss/linux-daemon.json`（`medians.internalStartupMs`；A/B：`rss/linux-daemon-baseline.json`） |
| daemon 稳态 RSS（VmRSS） | ≤80 MB | 58.25 MB（5 轮 VmRSS 中位 59,648 kB） | 63.32 MB | **48.01 MB** | ✅ | 同上（before：`runs[].idleSamples[].VmRSS`；after：`medians.steadyVmRssMb`） |
| CLI 热态中位 | ≤50 ms | 4.79 ms | 7.0 ms | **5.5 ms** | ✅ | `preflight/results/p0-closeout/rss/linux-cli-hot.json`（`medianMs`）→ `p0-residual-hardening/rss/linux-daemon.json`（`medians.cliHotP50Ms`） |
| 查询 p50（bench 进程） | ≤5 ms | 1.2526 ms | n/a | **1.3521 ms** | ✅ | `p0-closeout/bench/linux-50000-rep{1,2,3}.json` → `p0-residual-hardening/bench/linux-50000-rep{1,2,3}.json`（3 次中位） |
| 查询 p95（bench 进程） | ≤20 ms | 6.7977 ms | n/a | **6.7434 ms** | ✅ | 同上（第 2 次偏高 12.4401 ms，取中位；见 §6 噪声说明） |
| 索引重建/插入（`insertMs`，bench 进程**代理**） | ≤30000 ms | 6313 ms | n/a | **5190 ms** | ✅（代理口径） | 同上 |
| index/语料 | ≤2.0× | 1.4751× | n/a | **1.4751×** | ✅ | 同上（`indexTotalRatio`） |
| 合法 8 MiB 正文写入**峰值**（写路径，暂定） | ≤256 MB（expected-provisional） | **1301.91 MB**（worst = multi-8 MiB，before 即 ❌） | 430.78 MB | **414.05 MB** | ❌ 超暂定预算 | `preflight/results/p0-closeout/rss/body-memory-linux.json`（`post1s.VmHWM` 1,333,156 kB）→ `preflight/results/p0-residual-hardening/memory/linux-body-memory.json`（`budgetComparison.writePeakVmHwmMb`） |
| 8 MiB 写入后 settled（+5 s） | ≤128 MB（expected-provisional） | **1020.02 MB**（multi-8 MiB `post5s.VmRSS` 1,044,496 kB） | 375.3 MB | **358.29 MB** | ❌ 超暂定预算 | 同上 |

> **写路径峰值 ≠ §9.1 idle 预算**：`memory/` 的 8 MiB 数字是**写路径峰值**（worst-token 正文），不是、也不能替换 §9.1 的 daemon 稳态 RSS 预算；两者不得合并或互相推导（design D4）。

## 3. 8 MiB 大正文写入内存（daemon 写路径；REP：wsl2-ubuntu2204-dev-01 / win11-dev-01）

单位为 MB。Linux = `/proc/<pid>/status` VmHWM/VmRSS；Windows = WorkingSet64 近似（best effort，与 Linux 非 1:1 可比）。before = `p0-closeout` Linux 5 个用例（Windows 未测）。

| 用例 | before 峰值 / settled | after Linux 峰值 / settled | after Windows 峰值 / settled | 暂定门槛（峰值 / settled） |
|---|---|---|---|---|
| 1 MiB single | not measured | 33.43 / 26.21 | 31.27 / 17.89 | 256 / 128 |
| 1 MiB multi | 213.25 / 180.56 | 67.07 / 60.34 | 65.96 / 18.59 | 256 / 128 |
| 2 MiB single | not measured | 49.08 / 39.99 | 45.61 / 19.26 | 256 / 128 |
| 2 MiB multi | 375.62 / 313.12 | 115.08 / 99.09 | 114.73 / 19.94 | 256 / 128 |
| 4 MiB single | not measured | 73.69 / 55.80 | 72.43 / 18.58 | 256 / 128 |
| 4 MiB multi | 693.71 / 603.69 | 215.06 / 187.91 | 211.56 / 19.77 | 256 / 128 |
| 8 MiB single | 201.47 / 139.20 | 132.10 / 31.67 | 129.41 / 18.81 | 256 / 128 |
| 8 MiB **multi（worst-token）** | 1301.91 / 1020.02 | **414.05 / 358.29** | **406.32 / 20.67** | 256 / 128 |
| 全部用例最大值 | 1301.91 / 1020.02 | **414.05 / 358.29（两项均 ❌）** | **406.32（❌） / 20.67（✅）** | — |

- 与同机 pre-change 二进制对照（8 用例最大）：Linux `430.78 / 375.30 → 414.05 / 358.29`；优化有效但**仍未达暂定预算**。Windows 无 pre-change 大正文证据（not measured）。
- 解释：worst-token（multi）用例是预算口径的目标情形；8 MiB single 行已低于 256/128。**结论如实记录为「未达暂定预算」**，不把失败写成通过，也不在此表放宽门槛（`budgetComparison.*.status` 即 `fail`）。

## 4. 公开语料 bench（task 5.3；public，**非** 50k 合成语料）

同一份 curated public corpus（`preflight/corpus/public-corpus-manifest.json`：14 docs / 477,875 B；`--verify` 14/14 OK，内容 sha256 前后一致；见 `corpus/assertions.json` 27/27 通过）。单位：ms / MB / ×。

| 平台 | docs | corpusBytes | insertMs | queryP50 | queryP95 | indexTotalBytes | index/语料 | bench rssMb | sourceKind | 证据 |
|---|---|---|---|---|---|---|---|---|---|---|
| Windows | 14 | 477,875 | 271 | 0.0108 | 0.0439 | 1,120,362 | 2.3445 | 13.37 | public | `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` |
| Linux/WSL2 | 14 | 477,875 | 791 | 0.0077 | 0.0334 | 1,120,362 | 2.3445 | 16.98 | public | `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` |

> 说明：这是 **14 篇公开语料**（public，非用户数据、非合成 50k 语料），**不得**与 §9.1 的 50k 合成语料门槛直接比较；小语料下固定 sidecar 开销使 index/语料 2.3445× 高于 §9.1 的 2.0× 目标——仅作信息性记录，不据此判 pass/fail，也不代表用户真实语料。两份报告的 `corpusSource.sourceKind="public"`、label/license note 非空、正文与绝对路径均未泄漏（`corpus/assertions.json`）。

## 5. 未测量 / 无法测量的行（不得当作通过）

- **§9.1 2k / 10k 列**：本次只测 50k，2k/10k 未测量。
- **§9.1「索引重建 ≤30 s」严格口径**：§9.1 定义是「冷进程、独立临时数据目录、3 次中位」；本次用 `grain bench --docs 50000` 的 `insertMs`（进程内建库+插入）作**代理**，独立冷重建未单独测量（not measured）。
- **Windows daemon 内部启动（before）**：`p0-closeout` 当时尚无 `startup.timing` 内部事件，只有外部父进程口径 1528.6 ms（design D3 明确不得与预算比较）→ before 记为 not measured。
- **Windows 大正文内存（before）**：`p0-closeout` 无 Windows 大正文证据 → not measured。
- **§9.1「二进制」行（额外实测）**：after 实测 Windows `target/release/grain.exe` = 16.87 MiB（≤36 MB ✅）、Linux `/root/grain/target/release/grain` = 17.75 MiB（**>14 MB ❌**，超出 expected threshold）；before 二进制尺寸未归档 → not measured。此行为顺带实测，不在 lead 指定的 50k 指标集内。
- **同步/异步 crates 级 micro-bench**：不在本表范围。

## 6. 注意事项（跨 REP / 运行顺序 / 噪声）

- **跨 REP**：before/after 的 REP id 不同（`win-dev-01` vs `win11-dev-01`；`wsl2-dev-01` vs `wsl2-ubuntu2204-dev-01`），`compare-baseline.py` 对所有指标判为 `informational-cross-rep`（Windows 10/10；Linux 5 条 cross-rep + 2 条 needs-measurement：`mcpQueryP50Ms`/`mcpWriteP50Ms` 无历史基线），**不产生 pass/fail**；before/after 的差值只作信息性观察。
- **运行顺序**：全部测量串行、机器保持安静；顺序为 Windows bench（3 次）→ Linux bench（3 次）→ 公开语料 → 大正文内存。WSL2 VM 在 Linux bench 前刚重启（冷缓存），Linux bench 第 2 次 p95=12.4401 ms、p50=2.1357 ms 为噪声离群（仍 <20/5 门槛），3 次全保留、取中位。startup 5 轮（冻结树最终口径）中 Windows 第 1 轮 1447.78 ms（drifted 目录冷 reconcile）、Linux 第 2/3 轮 701.50/535.33 ms（WSL2 启动抖动）为离群，取 5 轮中位（292.40 / 163.422 ms）。
- **口径**：daemon 启动预算只用 daemon 内部 `startup.timing`；`externalStartupMs`/`startupReadyMs`（冻结树最终口径 Windows 508.64、Linux 458）仅辅助记录，**不得**与 300 ms 比较。bench 进程 `rssMb`（Windows 21.55、Linux 90.46）不是 daemon §9.1 稳态 RSS，不参与预算判定。
- **body-memory**：Windows 为 WorkingSet64 近似（§9.3 caveat），Linux 为 VmHWM/VmRSS，两者非 1:1 可比；VmHWM/VmPeak 是进程生命周期最大值，写后采样可能漏掉瞬时峰值。数字是写路径峰值，不是 idle 稳态。

## 7. 复跑命令

```powershell
# Windows 50k bench ×3 / daemon / 大正文
pwsh -File preflight/p0-bench/run-bench-windows.ps1 -Docs 50000 -Reps 3
pwsh -File preflight/p0-bench/measure-daemon-windows.ps1 -Exe target\release\grain.exe `
  -OutFile preflight/results/p0-residual-hardening/rss/windows-daemon.json
pwsh -File preflight/p0-bench/measure-body-memory-windows.ps1 -Exe target\release\grain.exe `
  -DataDir .buildtmp\body-memory-windows `
  -OutFile preflight/results/p0-residual-hardening/memory/windows-body-memory.json
```

```bash
# Linux/WSL2（ext4；二进制 /root/grain/target/release/grain）
./target/release/grain bench --docs 50000 --out <evidence>/bench/linux-50000-rep1.json --json
python3 preflight/p0-bench/measure-body-memory-linux.py --exe ./target/release/grain \
  --data-dir /root/grain-body-memory-final \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/memory/linux-body-memory.json
```

复跑后 `python preflight/p0-bench/summarize-residual.py` 重新生成 `bench/summary.{json,md}`。
