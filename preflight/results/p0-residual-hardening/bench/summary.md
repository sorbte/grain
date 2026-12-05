# P0 residual hardening — 证据汇总（自动生成）

> 本文件由 `preflight/p0-bench/summarize-residual.py` 从原始证据 JSON 生成，**不得手改**。
> 生成时间：2026-12-06T00:57:32+08:00；证据根：`preflight/results/p0-residual-hardening`。
> 每个数字都带来源证据路径；缺失证据组列在“待补证据（pending）”中，**不编造、不推算**。

## 0. 口径（先分清）

| 维度 | 说明 |
|---|---|
| 进程边界 | bench 进程数字（`grain bench`，进程内建库/查询）与 daemon 进程数字（真实 daemon + CLI/MCP）分列；bench `rssMb` **不得**与 daemon §9.1 预算比较 |
| 语料 | synthetic（确定性合成语料）/ public（`preflight/corpus/` 公开语料）/ operator（仅显式提供）分列；公开语料不宣称代表用户真实语料 |
| 门槛 | expected（§9.1 期望门槛）/ actual（需 design D2 四条证据评审，按 REP 登记）/ expected-provisional（design D4 大正文暂定预算）/ none（无预算行） |
| REP | 每个证据条目记录 `repId/platform`（design D2/D6）；跨 REP 数字仅信息性，不判 pass/fail |

## 1. 证据组状态

| 组 | 用途 | 状态 | 文件数 | 可解析 | 备注 |
|---|---|---|---|---|---|
| `startup/` | 启动内部计时基线/分段 (tasks 3.1-3.2) | complete | 1 | 1 |  |
| `memory/` | 8 MiB 大正文写入内存 (tasks 4.3) | complete | 3 | 3 |  |
| `corpus/` | 公开语料 bench (task 5.3) | complete | 5 | 2 | 3 个辅助文件（断言/哈希快照，不计入指标） |
| `rss/` | 真实 daemon RSS/CLI/startup (tasks 2.2/2.3/6.1) | complete | 4 | 4 |  |
| `bench/` | 合成语料 bench（双平台，§9.1 bench 指标） | complete | 6 | 6 |  |
| `ci/` | 双平台门禁与原生 Linux/跨会话环境证据 (tasks 6.2/8.1) | complete | 6 | 6 |  |
| `verify/` | spec verify 结论 (task 8.3) | complete | 3 | 3 |  |

## 2. REP（参考环境档位）

| REP | 平台 | 涉及组 | 证据数 |
|---|---|---|---|
| `unknown` | linux, unknown, windows | bench, ci, corpus, startup, verify | 18 |
| `win11-dev-01` | windows | memory, rss | 3 |
| `wsl2-ubuntu2204-dev-01` | linux | memory, rss | 4 |

## 3. startup（daemon 内部启动；design D3）

| 指标 | 值 | 门槛（kind） | 结论 | 进程边界 / 语料 | REP / 平台 | 证据 |
|---|---|---|---|---|---|---|
| `internalStartupMs` | 378.731 ms | — | 📄 已测（无预算行） | daemon / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/startup/baseline.json` |
| `externalStartupAuxMs` | 509.145 ms | — | 📄 已测（无预算行） | daemon / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/startup/baseline.json` |

## 4. memory（8 MiB 大正文写入峰值；design D4）

| 指标 | 值 | 门槛（kind） | 结论 | 进程边界 / 语料 | REP / 平台 | 证据 |
|---|---|---|---|---|---|---|
| `largeBodyMaxPeakVmHwmMb` | 430.78 MB | `<=` 256 MB（expected-provisional） | ❌ 超门槛 | daemon / synthetic-large-body | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/memory/linux-body-memory-baseline.json` |
| `largeBodyMaxSettledVmRssMb` | 375.3 MB | `<=` 128 MB（expected-provisional） | ❌ 超门槛 | daemon / synthetic-large-body | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/memory/linux-body-memory-baseline.json` |
| `largeBodyMaxPeakVmHwmMb` | 414.05 MB | `<=` 256 MB（expected-provisional） | ❌ 超门槛 | daemon / synthetic-large-body | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/memory/linux-body-memory.json` |
| `largeBodyMaxSettledVmRssMb` | 358.29 MB | `<=` 128 MB（expected-provisional） | ❌ 超门槛 | daemon / synthetic-large-body | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/memory/linux-body-memory.json` |
| `largeBodyMaxPeakWorkingSetMb` | 406.32 MB | `<=` 256 MB（expected-provisional） | ❌ 超门槛 | daemon / synthetic-large-body | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/memory/windows-body-memory.json` |
| `largeBodyMaxSettledWorkingSetMb` | 20.67 MB | `<=` 128 MB（expected-provisional） | ✅ 达标 | daemon / synthetic-large-body | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/memory/windows-body-memory.json` |
> `preflight/results/p0-residual-hardening/memory/linux-body-memory-baseline.json`：measurementStatus=pass，budgetStatus=fail（writePeakVmHwmMb=fail，writeSettledVmRssMb=fail；测量执行成功 ≠ 预算达标；超预算如实记为 not passing）
> `preflight/results/p0-residual-hardening/memory/linux-body-memory.json`：measurementStatus=pass，budgetStatus=fail（writePeakVmHwmMb=fail，writeSettledVmRssMb=fail；测量执行成功 ≠ 预算达标；超预算如实记为 not passing）
> `preflight/results/p0-residual-hardening/memory/windows-body-memory.json`：measurementStatus=pass，budgetStatus=fail（writePeakWorkingSetMb=fail，writeSettledWorkingSetMb=pass；测量执行成功 ≠ 预算达标；超预算如实记为 not passing）

> 大正文数字是**写入路径峰值**，不是 §9.1 idle 稳态预算；8 MiB 契约未改；Windows 为 WorkingSet64 近似（非 1:1 对比 Linux VmRSS）。

## 5. corpus（公开语料 bench；task 5.3）

| 指标 | 值 | 门槛（kind） | 结论 | 进程边界 / 语料 | REP / 平台 | 证据 |
|---|---|---|---|---|---|---|
| `queryP50Ms` | 0.0077 ms | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` |
| `queryP95Ms` | 0.0334 ms | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` |
| `indexTotalRatio` | 2.3445 x corpus | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` |
| `insertMs` | 791 ms | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` |
| `benchProcessRssMb` | 16.98 MB | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` |
| `queryP50Ms` | 0.0108 ms | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` |
| `queryP95Ms` | 0.0439 ms | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` |
| `indexTotalRatio` | 2.3445 x corpus | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` |
| `insertMs` | 271 ms | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` |
| `benchProcessRssMb` | 13.37 MB | — | 📄 已测（无预算行） | bench / public | unknown / unknown | `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` |

> 非合成语料（public/operator）的绝对数字只作**信息性**记录：§9.1 门槛按语料规模（2k/10k/50k 篇）定义，公开微语料（如 14 篇）的 index/语料比例**不可**与 50k 的 ≤2.0× 直接比较，也不代表用户真实语料。

| 证据 | 语料 kind | sourceKind | sourceLabel | 许可说明 |
|---|---|---|---|---|
| `preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json` | public | public | public mixed CJK/EN articles (technical/literature/news) | per-document licenses in preflight/corpus/public-corpus-manifest.json |
| `preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json` | public | public | public mixed CJK/EN articles (technical/literature/news) | per-document licenses in preflight/corpus/public-corpus-manifest.json |

## 6. rss（真实 daemon 50k：RSS / CLI 热态 / startup / MCP；tasks 2.2/2.3/6.1）

| 指标 | 值 | 门槛（kind） | 结论 | 进程边界 / 语料 | REP / 平台 | 证据 |
|---|---|---|---|---|---|---|
| `daemonSteadyRssMb` | 63.32 MB | `<=` 80 MB（expected） | ✅ 达标 | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json` |
| `cliHotMedianMs` | 7 ms | `<=` 50 ms（expected） | ✅ 达标 | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json` |
| `internalStartupMs` | 258.201 ms | `<=` 300 ms（expected） | ✅ 达标 | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json` |
| `externalStartupAuxMs` | 306 ms | — | 📄 已测（无预算行） | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json` |
| `mcpQueryP50Ms` | 5.26 ms | — | 📄 已测（无预算行） | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json` |
| `mcpWriteP50Ms` | 254 ms | — | 📄 已测（无预算行） | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json` |
| `daemonSteadyRssMb` | 48.01 MB | `<=` 80 MB（expected） | ✅ 达标 | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon.json` |
| `cliHotMedianMs` | 5.5 ms | `<=` 50 ms（expected） | ✅ 达标 | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon.json` |
| `internalStartupMs` | 163.422 ms | `<=` 300 ms（expected） | ✅ 达标 | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon.json` |
| `externalStartupAuxMs` | 458 ms | — | 📄 已测（无预算行） | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon.json` |
| `mcpQueryP50Ms` | 4.96 ms | — | 📄 已测（无预算行） | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon.json` |
| `mcpWriteP50Ms` | 374.85 ms | — | 📄 已测（无预算行） | daemon / synthetic | wsl2-ubuntu2204-dev-01 / linux | `preflight/results/p0-residual-hardening/rss/linux-daemon.json` |
| `daemonSteadyRssMb` | 42.59 MB | `<=` 80 MB（expected） | ✅ 达标 | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon-baseline.json` |
| `cliHotMedianMs` | 33.96 ms | `<=` 50 ms（expected） | ✅ 达标 | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon-baseline.json` |
| `internalStartupMs` | 430.77 ms | `<=` 300 ms（expected） | ❌ 超门槛 | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon-baseline.json` |
| `externalStartupAuxMs` | 511.84 ms | — | 📄 已测（无预算行） | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon-baseline.json` |
| `commitP95ProxyMs` | 172.04 ms | — | 📄 已测（无预算行） | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon-baseline.json` |
| `daemonSteadyRssMb` | 42.04 MB | `<=` 80 MB（expected） | ✅ 达标 | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon.json` |
| `cliHotMedianMs` | 33.56 ms | `<=` 50 ms（expected） | ✅ 达标 | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon.json` |
| `internalStartupMs` | 292.4 ms | `<=` 300 ms（expected） | ✅ 达标 | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon.json` |
| `externalStartupAuxMs` | 508.64 ms | — | 📄 已测（无预算行） | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon.json` |
| `commitP95ProxyMs` | 175.67 ms | — | 📄 已测（无预算行） | daemon / synthetic | win11-dev-01 / windows | `preflight/results/p0-residual-hardening/rss/windows-daemon.json` |

## 7. bench（合成语料，双平台；§9.1 bench 指标）

| 指标 | 值 | 门槛（kind） | 结论 | 进程边界 / 语料 | REP / 平台 | 证据 |
|---|---|---|---|---|---|---|
| `queryP50Ms` | 1.2908 ms | `<=` 5 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep1.json` |
| `queryP95Ms` | 6.5166 ms | `<=` 20 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep1.json` |
| `indexTotalRatio` | 1.4751 x corpus | `<=` 2 x corpus（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep1.json` |
| `insertMs` | 5111 ms | `<=` 30000 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep1.json` |
| `benchProcessRssMb` | 89.07 MB | — | 📄 已测（无预算行） | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep1.json` |
| `queryP50Ms` | 2.1357 ms | `<=` 5 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep2.json` |
| `queryP95Ms` | 12.4401 ms | `<=` 20 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep2.json` |
| `indexTotalRatio` | 1.4751 x corpus | `<=` 2 x corpus（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep2.json` |
| `insertMs` | 5641 ms | `<=` 30000 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep2.json` |
| `benchProcessRssMb` | 90.46 MB | — | 📄 已测（无预算行） | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep2.json` |
| `queryP50Ms` | 1.3521 ms | `<=` 5 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep3.json` |
| `queryP95Ms` | 6.7434 ms | `<=` 20 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep3.json` |
| `indexTotalRatio` | 1.4751 x corpus | `<=` 2 x corpus（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep3.json` |
| `insertMs` | 5190 ms | `<=` 30000 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep3.json` |
| `benchProcessRssMb` | 92.51 MB | — | 📄 已测（无预算行） | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/linux-50000-rep3.json` |
| `queryP50Ms` | 1.2414 ms | `<=` 5 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep1.json` |
| `queryP95Ms` | 6.4115 ms | `<=` 20 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep1.json` |
| `indexTotalRatio` | 1.4751 x corpus | `<=` 2 x corpus（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep1.json` |
| `insertMs` | 5128 ms | `<=` 30000 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep1.json` |
| `benchProcessRssMb` | 22.28 MB | — | 📄 已测（无预算行） | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep1.json` |
| `queryP50Ms` | 1.2785 ms | `<=` 5 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep2.json` |
| `queryP95Ms` | 6.3784 ms | `<=` 20 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep2.json` |
| `indexTotalRatio` | 1.4751 x corpus | `<=` 2 x corpus（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep2.json` |
| `insertMs` | 4595 ms | `<=` 30000 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep2.json` |
| `benchProcessRssMb` | 21.51 MB | — | 📄 已测（无预算行） | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep2.json` |
| `queryP50Ms` | 1.2499 ms | `<=` 5 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep3.json` |
| `queryP95Ms` | 6.3828 ms | `<=` 20 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep3.json` |
| `indexTotalRatio` | 1.4751 x corpus | `<=` 2 x corpus（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep3.json` |
| `insertMs` | 4177 ms | `<=` 30000 ms（expected） | ✅ 达标 | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep3.json` |
| `benchProcessRssMb` | 21.55 MB | — | 📄 已测（无预算行） | bench / synthetic | unknown / unknown | `preflight/results/p0-residual-hardening/bench/windows-50000-rep3.json` |

## 8. ci / verify（门禁、原生 Linux/跨会话、spec verify）

| 组 | 证据 | status | critical | 备注 |
|---|---|---|---|---|
| `ci/` | `preflight/results/p0-residual-hardening/ci/bench-linux-2000.json` | None | — |  |
| `ci/` | `preflight/results/p0-residual-hardening/ci/bench-windows-2000.json` | None | — |  |
| `ci/` | `preflight/results/p0-residual-hardening/ci/linux.json` | pass | — |  |
| `ci/` | `preflight/results/p0-residual-hardening/ci/native-linux.json` | blocked | — |  |
| `ci/` | `preflight/results/p0-residual-hardening/ci/windows-cross-session.json` | blocked | — | environment blocked: only one interactive/connected WTS session (current id 2); a second interactive session (e.g. RDP logon) is required. No pass is claimed - cross-session single-instance remains UNVERIFIED on this host. |
| `ci/` | `preflight/results/p0-residual-hardening/ci/windows.json` | pass | — |  |
| `verify/` | `preflight/results/p0-residual-hardening/verify/local-daemon.json` | PASS | — |  |
| `verify/` | `preflight/results/p0-residual-hardening/verify/note-store.json` | PASS | — |  |
| `verify/` | `preflight/results/p0-residual-hardening/verify/search-index.json` | PASS | — |  |

## 9. 基线登记表（历史复用）

- 登记表：`preflight/bench-baselines.json`（17 条 REP × 平台 × commit 条目）
- 比较脚本：`preflight/p0-bench/compare-baseline.py`（reusable-history / needs-measurement / informational-cross-rep，跨 REP 不判 pass/fail）

## 10. 待补证据（pending — 不得当作通过）

所有声明的证据组均已解析（仍需人工核对测量条件与 REP）。

## 11. 诚实性说明

- Every number in this summary carries a source evidence path; missing evidence groups are listed under `pending` and are never filled with estimates.
- bench process numbers are NOT daemon §9.1 budget numbers (`rssMb` is bench-only).
- synthetic and public corpus numbers are reported separately; public corpus evidence is not claimed to represent user data.
- startup budget uses the daemon-internal startup.timing clock only; external CLI parent-clock startup is auxiliary (design D3).
- Windows and Linux numbers come from different memory/measurement methods and are not 1:1 comparable.

## 12. 统计

- 证据文件：28（可解析 25，指标条目 122）
- 证据组：完成 7 / 部分 0 / pending 0

