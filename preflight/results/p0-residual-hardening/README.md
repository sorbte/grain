# P0 residual hardening 证据索引（p0-residual-hardening）

> 本目录是 `p0-residual-hardening` change 的验收证据根。**生成文件不得手改**：所有数字由脚本从原始证据重算/生成，报告引用时必须同时给出证据路径、进程边界（bench vs daemon）、语料类别（synthetic/public/operator）与 REP id。
>
> 当前状态（2026-12-06 最终轮）：**7/7 证据组 complete**（`bench/summary.{json,md}`：28 个证据文件、25 个解析 + 3 个辅助断言/哈希文件、122 指标全部带来源路径）；**双平台最终门禁通过**（`ci/windows.json` 10/10，`ci/linux.json` 12/12，后者为 WSL2/ext4，原生 Linux 仍 blocked）；**3 个 spec verify 全部 PASS、0 CRITICAL、0 warning**（iteration 3 最终）；最终 startup 证据已在**冻结树二进制**上重采（Windows 内部中位 292.40 ms、Linux 163.422 ms，均 ≤300 ms expected；见 `startup/profile.md` 冻结树复测一节）。汇总由 `summarize-residual.py` 生成；§9.1 before/after 见 `bench/section91-before-after.md`。

## 1. 目录与文件

| 组 | 文件 | 内容 | 进程/语料边界 | 生成脚本 | 状态 |
|---|---|---|---|---|---|
| `rep/` | `windows-host-profile.json`、`wsl2-host-profile.json` | REP 主机档位：OS/构建、CPU/核数、RAM、文件系统/盘、电源、Defender/索引器，WSL2/native 标记（全部实测或标 unknown/source，不猜） | 环境 | `preflight/p0-bench/collect-host-profile.{ps1,sh}` | complete |
| `startup/` | `baseline.json`、`profile.md` | 50k warm-start 内部启动基线 + 分段 profile + 冻结树最终复测口径（daemon 内部 `startup.timing`；外部 CLI 仅辅助） | daemon / synthetic | `measure-daemon-{windows.ps1,linux.sh}` + `extract-startup-baseline.py` + 任务 3.2 profile | complete |
| `memory/` | `linux-body-memory.json`、`linux-body-memory-baseline.json`、`windows-body-memory.json`、`logs/` | 1/2/4/8 MiB × 单/多 token 合法大正文写入内存（idle、write peak、+1s、+5s、restart-after）；Linux VmRSS/VmHWM，Windows WorkingSet64 近似；对照 design D4 暂定预算 | daemon / synthetic-large-body | `measure-body-memory-linux.py`、`measure-body-memory-windows.ps1` | complete（8/8 用例 pass；summary 现解析 Windows WorkingSet64 schema，`measurementStatus` 与 `budgetStatus` 分开；**预算结论 = ❌ not passing pending calibration review**） |
| `corpus/` | `linux-public-corpus.json`、`windows-public-corpus.json`、`public-corpus-verify.json`、`content-sha256-before.json`、`content-sha256-after.json`、`assertions.json`、`logs/`、`verify-run.log` | 同一份公开语料 manifest（14 docs / 477,875 B）下的 `grain bench --corpus` 双平台测量 + provenance/license 断言、内容 sha256 前后快照 | bench / public | `preflight/corpus/fetch-public-corpus.py`（`--verify`）+ `grain bench --corpus <dir>`；hash/断言由已入库脚本 `preflight/corpus/{hash-corpus.py,validate-corpus.py}` 生成 | complete（两份报告解析；4 个辅助 JSON 归为 auxiliary；公开微语料指标在 summary 中为 informational） |
| `rss/` | **最终口径**：`windows-daemon.json`、`linux-daemon.json`（冻结树二进制）；**基线/A-B 对照**：`*-baseline.json`、`*-opt-*`、`*-prefreeze.json`；**受污染轮**：`linux-daemon-io-contaminated.json`、`linux-daemon-frozen-busy.json`；`logs/` | 真实 daemon 50k：内部/外部 startup、稳态 RSS、CLI 热态、MCP 查询/写入延迟、commit-p95 代理、停止清洁性、provenance；中间/受污染跑数保留审计但 summary 显式排除（文件名模式见 `summarize-residual.py` 的 `NON_FINAL_EVIDENCE_PATTERNS`） | daemon / synthetic | `measure-daemon-windows.ps1`、`run-rss-residual-linux.sh` | complete（最终 + 中间对照均已归档） |
| `bench/` | `windows-50000-rep{1..3}.json`、`linux-50000-rep{1..3}.json`、`logs/*.log`、`baseline-compare-*.{txt,json}`（`.txt` 在 `bench/`、`.json` 在 `bench/logs/` 以免干扰 summary 的 bench 组解析）、`section91-before-after.md`、`summary.{json,md}` | 合成语料 50k `grain bench` 双平台各 3 次（§9.1 bench 指标）、3 次中位、§9.1 before/after 表、基线比较分类、自动汇总 | bench / synthetic | `grain bench --docs 50000`（逐次命令见第 2 节）+ `compare-baseline.py` + `summarize-residual.py` | complete |
| `ci/` | `windows.json`、`linux.json`、`windows-cross-session.json`、`native-linux.json`（+`windows.json` 对侧 `../e2e/` 产品 e2e）、`logs/` | 双平台最终门禁：Windows 10/10 pass、WSL2/ext4 12/12 pass（含 fmt/clippy/test/e2e/build-release/musl/bench/mcp-product-e2e）；原生 Linux（非 WSL2）与 Windows 跨会话探针 blocked（如实记录，不伪造通过） | 构建/测试门禁 / 环境 | `preflight/ci/run-local-matrix.{ps1,sh}`、`preflight/platform/*` | complete（门禁 pass；原生 Linux/跨会话 blocked 保留 ⚠️） |
| `verify/` | `local-daemon.json`、`note-store.json`、`search-index.json` | 每个受影响 spec 的独立 verify verdict（iteration 3 最终，均 PASS、0 CRITICAL、0 warning；round-2 警告已关闭） | 规格验证 | 任务 8.3 verify 流程（openspec-verify-change） | complete（iteration 3 最终：全部 PASS、0 CRITICAL、0 warning） |

> 允许的辅助文件：各 `logs/`、`corpus/` 的 hash 快照与断言 JSON；**evidence JSON 必须由脚本生成**。历史基线（`p0-closeout`，commit `475e3fa`）不复制进本目录，而是登记在 `preflight/bench-baselines.json`。

## 2. 复跑命令（本轮实际使用）

> Windows 前置：本机 `%TEMP%` 被 ACL 拒绝，必须先设 `$env:TEMP=(Resolve-Path .buildtmp\tmp).Path; $env:TMP=$env:TEMP`；daemon/内存 harness 的数据目录若报「路径权限过宽」，先跑 `.\target\release\grain.exe doctor check --fix-acl --data-dir <dataDir> --json`（只修该临时目录 ACL，不动仓库/系统配置）。

```powershell
# REP
pwsh -NoProfile -File preflight/p0-bench/collect-host-profile.ps1 -OutFile preflight/results/p0-residual-hardening/rep/windows-host-profile.json

# §9.1 合成语料 50k bench ×3（stdout 归档到 bench/logs/）
$env:TEMP=(Resolve-Path .buildtmp\tmp).Path; $env:TMP=$env:TEMP
.\target\release\grain.exe bench --docs 50000 --out preflight/results/p0-residual-hardening/bench/windows-50000-rep1.json --json `
  > preflight/results/p0-residual-hardening/bench/logs/windows-50000-rep1.log 2> ...\windows-50000-rep1.err.log
# rep2/rep3 同上（--out 对应文件名）

# 公开语料 bench（public；--corpus 只读，provenance 三参数由 CLI 记录）
.\target\release\grain.exe bench --corpus .buildtmp\public-corpus --corpus-source-kind public `
  --corpus-source-label "public mixed CJK/EN articles (technical/literature/news)" `
  --corpus-license-note "per-document licenses in preflight/corpus/public-corpus-manifest.json" `
  --out preflight/results/p0-residual-hardening/corpus/windows-public-corpus.json --json

# 8 MiB 大正文写入内存（best effort，WorkingSet64 近似；先建目录并修 ACL）
pwsh -NoProfile -File preflight/p0-bench/measure-body-memory-windows.ps1 -Exe target\release\grain.exe `
  -DataDir .buildtmp\body-memory-windows `
  -OutFile preflight/results/p0-residual-hardening/memory/windows-body-memory.json

# 基线比较 / 汇总（比较输出放 bench/logs/ 以免影响 bench 组解析）
python preflight/p0-bench/compare-baseline.py --compare preflight/results/p0-residual-hardening/rss/windows-daemon.json `
  --rep win11-dev-01 --platform windows --out preflight/results/p0-residual-hardening/bench/logs/baseline-compare-windows-daemon.json
python preflight/p0-bench/compare-baseline.py --compare preflight/results/p0-residual-hardening/rss/linux-daemon.json `
  --rep wsl2-ubuntu2204-dev-01 --platform linux --out preflight/results/p0-residual-hardening/bench/logs/baseline-compare-linux-daemon.json
python preflight/p0-bench/compare-baseline.py --self-test
python preflight/p0-bench/summarize-residual.py     # 生成本目录 bench/summary.{json,md}

# 环境探针（blocked 也如实写盘）
$env:TEMP=(Resolve-Path .buildtmp\tmp).Path; $env:TMP=$env:TEMP
pwsh -NoProfile -File preflight/platform/windows-cross-session-probe.ps1 `
  -OutFile preflight/results/p0-residual-hardening/ci/windows-cross-session.json
```

```bash
# 以下在 WSL2 Ubuntu-22.04（仓库 /root/grain 为 ext4；数据目录必须在 ext4，不能用 /mnt/*）
# REP
bash preflight/p0-bench/collect-host-profile.sh --json \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/rep/wsl2-host-profile.json

# §9.1 合成语料 50k bench ×3
cd /root/grain
./target/release/grain bench --docs 50000 \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/bench/linux-50000-rep1.json --json \
  > /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/bench/logs/linux-50000-rep1.log 2> ...\linux-50000-rep1.err.log

# 公开语料：内容先复制到 ext4（只读 corpus；不把数据目录放 /mnt）
cp -a /mnt/e/M/Rust/grain/.buildtmp/public-corpus /root/public-corpus
./target/release/grain bench --corpus /root/public-corpus --corpus-source-kind public \
  --corpus-source-label "public mixed CJK/EN articles (technical/literature/news)" \
  --corpus-license-note "per-document licenses in preflight/corpus/public-corpus-manifest.json" \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/corpus/linux-public-corpus.json --json

# 公开语料核验 + 内容 sha256 前后快照（python hashlib；before 在双平台 bench 前、after 在其后）
python preflight/corpus/fetch-public-corpus.py --verify --out preflight/results/p0-residual-hardening/corpus
python <hash-helper> preflight/results/p0-residual-hardening/corpus/content-sha256-before.json

# 8 MiB 大正文写入内存（final 二进制；baseline 用 /root/grain-prechange 同命令）
python3 /root/grain/preflight/p0-bench/measure-body-memory-linux.py \
  --exe /root/grain/target/release/grain --data-dir /root/grain-body-memory-final \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/memory/linux-body-memory.json
python3 /root/grain/preflight/p0-bench/measure-body-memory-linux.py \
  --exe /root/grain-prechange --data-dir /root/grain-body-memory-baseline \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/memory/linux-body-memory-baseline.json

# 原生 Linux 探针（WSL2 不等同原生 Linux → expected blocked，exit 2）
cd /root/grain && OUT_FILE=/mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/ci/native-linux.json \
  bash preflight/platform/native-linux-verify.sh --check-only
```

> 最终门禁（已跑）：`preflight/ci/run-local-matrix.ps1 -OutFile preflight/results/p0-residual-hardening/ci/windows.json`（10/10 pass）；WSL2/ext4 下 `OUT_FILE=.../ci/linux.json bash preflight/ci/run-local-matrix.sh`（12/12 pass；原生 Linux 仍 blocked）；`verify/` 由任务 8.3 流程产出（3 份 PASS_WITH_WARNINGS、0 CRITICAL）。`bench/summary.{json,md}` 由 `summarize-residual.py` 自动生成，勿手改。

## 3. 语料与基线

- 公开语料（任务 5.1，已核验）：`preflight/corpus/public-corpus-manifest.json`（14 docs / 477,875 bytes / en 9 zh 5；来源 Gutenberg 公版、Rust Book MIT OR Apache-2.0、NASA 美国政府作品）。内容在 `.buildtmp/public-corpus/`（gitignored，不入库）。本轮 `--verify` 结果 **14/14 OK、0 failures、0 absolutePathViolations**（`corpus/public-corpus-verify.json`）；双平台 bench 前后内容 sha256 快照一致（`corpus/content-sha256-{before,after}.json`，14 files / 477,875 B）；报告断言 27/27 通过（`corpus/assertions.json`：sourceKind=public、label/license 非空、docs=14、corpusBytes=477875、无正文/绝对路径泄漏）。
- 历史基线（任务 2.4）：`preflight/bench-baselines.json` 按 REP × 平台 × commit 登记 `p0-closeout`（commit `475e3fa`）的 win-dev-01 / wsl2-dev-01 证据（9 条）。本轮 `compare-baseline.py --compare` 结果（`bench/logs/baseline-compare-*.json`）：Windows `10/10 informational-cross-rep`；Linux `5 cross-rep + 2 needs-measurement（mcpQueryP50Ms / mcpWriteP50Ms 无历史基线）`；**reusable-history=0，pass/fail verdicts=0**（跨 REP 不判 pass/fail）。
- REP 定义与档位：`preflight/p0-bench/REP.md`；本轮实测档位见 `rep/`：`win11-dev-01`（Windows 11 物理机，i7-11700 8C/16T，32,637 MB，NTFS/SSD，Defender 实时开启，平衡电源）与 `wsl2-ubuntu2204-dev-01`（WSL2 VM，Ubuntu 22.04.5，4 vCPU / 7,946 MB，ext4，盘型 unknown）。actual threshold 只能绑定到 REP，且需 design D2 的四条证据条件。

## 4. 门槛政策（expected vs actual）

- 期望门槛（expected）：`docs/architecture.md` §9.1 的初始数字；startup 预算**只用 daemon 内部 `startup.timing` 时钟**（design D3），CLI 外部启动时间仅辅助记录、**不得**与预算比较。
- 实际门槛（actual）：只有经过 design D2 的四条证据条件（≥2 种优化实测、根因 profile、同机 A/B 无回退、验收报告评审并更新 §9.1）才能按 REP 改标；不得静默放宽。
- 暂定门槛（expected-provisional）：design D4 的大正文写入峰值预算（≤256 MB 峰值 / ≤128 MB settled），测量后按 actual-threshold 评审调整；大正文数字**不是** §9.1 idle 稳态预算，两者不得合并。
- 汇总脚本 `summarize-residual.py` 对每个指标输出 `threshold.kind`（expected/actual/expected-provisional/none）与来源；缺失证据组列为 `pending`。

## 5. 诚实性说明（当前未闭环）

- 最终轮（2026-12-06）已产出 `rep/`、`startup/`、`memory/`、`corpus/`、`rss/`、`bench/`、`ci/`（含双平台最终门禁 pass）与 `verify/`（3 份 0 CRITICAL）；**唯一保留的 ⚠️/❌ 是真实未闭环项**：原生 Linux（非 WSL2）/Windows 跨会话 blocked、8 MiB 大正文峰值超暂定预算（not passing pending calibration review）、Linux 二进制 17.75 MiB > 14 MB expected。
- `bench/summary.md` 组状态（最终）：**7/7 complete**。早期 partial 的两个原因已修复（留档）：① `summarize-residual.py` 已解析 Windows body-memory schema（`writePeakWorkingSetMb`/`settledWorkingSetMb`，并与 Linux VmHWM 分开、不混算）；② 辅助核验 JSON（hash 快照/断言）现归类为 `auxiliary`，不再算 unparsed。
- 大正文（worst-token = 8 MiB multi）**未达**暂定预算，如实记录为 ❌、不写成通过、不放宽门槛：Linux 峰值 414.05 MB / settled 358.29 MB（门槛 256/128；同机 pre-change 对照 430.78/375.30）；Windows 峰值 406.32 MB / settled 20.67 MB（Windows 为 WorkingSet64 近似，不与 Linux 1:1 比较）。8 MiB single 用例已低于 256/128（Linux 132.10/31.67）。write-path peak ≠ §9.1 idle 预算。
- bench 进程数字与 daemon 进程数字分开报告；`grain bench` 的 `rssMb` **不是** daemon §9.1 预算（Windows 21.55 MB / Linux 90.46 MB 仅为 bench 进程值，不参与 §9.1 稳态 RSS 判定）。
- 公开语料（public）与合成语料（synthetic）分开报告；公开语料不宣称代表用户真实语料。public 报告 `indexTotalRatio`=2.3445× 高于 §9.1 的 2.0×，但语料只有 14 篇、固定 sidecar 开销占比大，与 50k 合成语料门槛**不可直接比较**；summary 已把这些指标标为 `informational`、不判 pass/fail（不代表 50k 行不达标）。
- Windows 与 Linux 内存/启动测量方法不同（WorkingSet64 近似 vs /proc VmRSS），跨平台数字只作信息性对照。冻结树 startup 5 轮存在离群（Windows round 1 = 1447.78 ms 冷 reconcile；Linux round 2/3 = 701.50/535.33 ms WSL2 启动抖动；Linux bench rep2 p95=12.4401 ms），均取中位并保留全部原始样本，不用中位掩盖原始数据。
- 跨 REP 数字只作信息性展示；回归判定优先用同 REP 历史基线（`bench-baselines.json`）。
- `p0-closeout` 的 `prevalidation/rss-feasibility.json` 中 `cap=2` 是历史中间值，已被 design D2/后续 A/B 的 `cap=1`（已实现）取代——只在本目录/closeout README 说明，旧生成证据保持未修改。
- 本轮测量期间机器保持安静（串行执行，无并发重负载）；Windows `%TEMP%` ACL 限制与 `.buildtmp` 数据目录 ACL 问题通过显式 `TEMP` 与 `grain doctor check --fix-acl` 解决，未修改仓库或系统级配置。

## 6. 本轮（2026-12-05）测量脚本修正记录（lead 需复核/提交）

本轮测量发现并修复了**本轮新增、尚未提交**的两个 harness 脚本缺陷（均在 `preflight/p0-bench/`，未改 `crates/**` / `docs/**`；修复后证据由修复版脚本重新生成，失败首跑未作为证据保留）：

1. `preflight/p0-bench/measure-body-memory-linux.py`（untracked）：`sample_proc()` 产出的样本字段是 `vmrssKb`/`vmrssMb`（大写 K/M），而全部读取方使用 `sample["vmrssmb"]` 等全小写键 → 每个用例都 `KeyError: 'vmrssmb'`、8/8 failed。修复：产出键后缀统一为小写 `kb`/`mb`。修复后 final 与 baseline 两轮均 8/8 pass。
2. `preflight/p0-bench/measure-body-memory-windows.ps1`（untracked）：
   a. 参数 `[string]$Rep` 与循环变量 `$rep` 在 PowerShell 中大小写不敏感、是同一变量，`$rep++` 报 "运算符仅适用于数字" → 首个用例后脚本崩溃。修复：循环变量改名 `$repIndex`（`$Rep` 参数/JSON provenance 不变）。
   b. `Get-RssSample()` 单位换算错误：`workingSetKb = WorkingSet64`（字节标成 KB）、`workingSetMb = WorkingSet64 / 1KB`（KB 标成 MB），全部数值放大 1024×（曾输出 idle=16,148 MB 这类不可能值）。修复：`/1KB` → KB、`/1MB` → MB（private / peakWorkingSet / peakPaged 同样修正）。修复后 8/8 pass、idle≈15.8–16.8 MB。
   c. 运行环境：数据目录继承 `.buildtmp` 中未映射 SID 的写 ACE 会被 daemon 以「路径权限过宽」拒绝（首跑 case 1 因此 180 s 超时失败）；先 `grain doctor check --fix-acl --data-dir .buildtmp\body-memory-windows` 再跑即可（不改仓库/系统 ACL 配置）。

## 7. 冻结树复测与中间证据排除（verify W1/W5 回应）

- **最终口径**（`rss/windows-daemon.json`、`rss/linux-daemon.json`）是在**冻结树**（`cargo fmt` 后、00:03 最终 release 二进制）上重采的：Windows sha256 `993f30ff…`、5 轮内部中位 **292.40 ms**；Linux sha256 `c4f7cfe3…`、5 轮内部中位 **163.422 ms**。原始离群轮次保留（Windows round 1 为 drifted 目录冷 reconcile 1447.78 ms；Linux round 2/3 为 WSL2 启动抖动 701.50/535.33 ms）。`
- **中间/受污染证据保留审计但不计入最终汇总**：`windows-daemon-opt-a.json`、`windows-daemon-opt-ab.json`、`windows-daemon-opt-abc-prefreeze.json`、`linux-daemon-opt-abc-prefreeze.json`、`linux-daemon-io-contaminated.json`、`linux-daemon-frozen-busy.json`。`summarize-residual.py` 通过文件名模式（`NON_FINAL_EVIDENCE_PATTERNS`）排除它们，避免把历史优化轮/受污染轮当作当前 pass/fail。
- **warm-start 数据目录说明**：最终测量复用同一 50k warm-start 目录（Windows rowCount 50420、Linux notes 50085，≤0.9% 为历次测量轮写入的 probe 笔记）。没有用 `-Fresh` 重准备（Windows ~10 min、WSL2 ~30 min 的 adopt/rebuild 会显著拉长且引入不同条件）；判定口径（prebuilt 50k warm start）与 baseline 一致，drift 已在证据 JSON 的 `limitations`/`measurementMethod` 中记录。
- **门禁边界**：`ci/linux.json` 是 **WSL2 + ext4** 本地矩阵（12/12 pass），不是原生 Linux CI；原生 Linux x64（非 WSL2）与 Windows 跨会话/RDP 仍是 blocked（`ci/native-linux.json`、`ci/windows-cross-session.json`），不得写成通过。
