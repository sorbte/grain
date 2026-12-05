# Reference Environment Profile（REP，参考环境档位）

> 本文件是 `p0-residual-hardening` change（design D2/D6）的 REP 定义事实源。
> 门槛不是全局数字：**actual threshold 绑定到 `(指标, 平台/架构, REP, 测量协议, 值+容差)` 五元组**，跨 REP 的绝对数字只作信息性对照，不直接判 pass/fail。

## 1. 已声明 REP 清单

| REP id | 环境档位 | 平台 | 用途 | 采集入口 |
|---|---|---|---|---|
| `win11-dev-01` | Windows 11 x64 开发主机（本机；非 VM） | `windows` | Windows 侧 §9.1 指标、daemon/bench 测量、门禁 | `preflight/p0-bench/collect-host-profile.ps1` |
| `wsl2-ubuntu2204-dev-01` | WSL2 Ubuntu 22.04 x64（ext4；非原生） | `linux`（`wsl2=true`） | Linux 开发侧测量（RSS/CLI/startup/大正文/公开语料） | `preflight/p0-bench/collect-host-profile.sh`（WSL2 内运行） |
| `linux-ci-ubuntu2204-01` | GitHub Actions `ubuntu-22.04` 原生 runner | `linux`（`wsl2=false`） | 原生 Linux 门禁、bench、RSS 复核（task 6.2） | `preflight/p0-bench/collect-host-profile.sh`（CI 内运行，`GITHUB_ACTIONS=true`） |
| `linux-native-ubuntu2204-dev-01`（可选） | 用户提供的原生 Linux x64 开发机（ext4） | `linux`（`wsl2=false`） | 无 CI runner 时的原生 Linux 证据（可选） | 同上（非 CI 环境） |

REP id 由采集脚本按环境自动派生；可用 `-Rep` / `--rep` 覆盖（覆盖时必须在证据 JSON 里写清原因）。

## 2. 必需字段（host fingerprint）

采集脚本必须输出以下字段（不可得时写 `unknown`/`null` + `*Source`/`*Note` 说明，**不得猜测**）：

| 字段 | 说明 |
|---|---|
| `repId` | 已声明 REP id（验收报告引用它） |
| `platform` | `windows` / `linux` |
| `osVersion`、`osBuild`、`osCaption` | OS 版本/构建号/名称（Windows build；Linux VERSION_ID + kernel） |
| `arch` | `x86_64`（当前仅支持 x64） |
| `vmOrPhysical` | `physical` / `vm` / `unknown`（含判定依据） |
| `wsl2`、`native` | 是否 WSL2、是否原生 Linux（WSL2 **不算**原生 Linux） |
| `cpuModel`、`physicalCores`、`logicalCores`、`cpuMaxClockMhz` | CPU 型号与核数 |
| `ramMb` | 物理内存 MB |
| `dataDirFs`、`dataDirFsSource` | 数据目录文件系统类型（Windows NTFS；Linux 必须 ext4，禁止 `/mnt/*`/overlayfs/tmpfs） |
| `diskType` | SSD/HDD/unknown（best effort） |
| `powerPlan`（Windows）/ CPU governor（Linux） | 电源/性能策略 |
| `defender`、`antivirus`、`indexer` | Windows：Defender/AV/Windows Search 状态（best effort）；Linux：明确 `not applicable`，不编造 |
| `runner`、`hostIdentity`、`concurrency` | runner/主机身份说明（只记 hostname，不记用户名/路径/token）与采集时并发情况 |
| `collectedAt` | 采集时间（ISO 8601，带时区） |

## 3. 规则

1. **actual threshold 绑定 REP**：`docs/architecture.md` §9.1 的门槛默认是 expected threshold；只有按 design D2 的四条证据条件评审后，才能在某 REP 上标注 actual threshold（值+容差+测量协议）。
2. **里程碑验收只在声明 REP 上做**，证据与报告必须写清 REP id；没有 REP 的快照数字不能作为门槛依据。
3. **跨 REP 只作信息性**：不同 REP 的绝对数字不直接比较、不判 pass/fail。回退检测优先使用**同 REP 历史基线**（见 `preflight/bench-baselines.json` 与 `compare-baseline.py`）。
4. **换机先归类**：属于已声明 REP → 复用该 REP 的 actual threshold 与历史基线；不属于 → 先建新 REP 的 baseline（`compare-baseline.py --register`），旧 REP 的 actual threshold 不适用于它。
5. **REP 变化即失效**：OS 大版本/build、参考硬件替换、WSL2/kernel 升级、电源计划、Defender/索引器状态变化，都会使旧 actual threshold 与历史基线失效 → 重新采集 REP、重测并留痕（在 `bench-baselines.json` 新登记，不覆盖旧条目）。
6. **测量协议固定**：同一 REP 内对比要求数据 schema、语料类别（synthetic/public/operator）、进程边界（bench vs daemon）、采样规则一致；条件变化时 `compare-baseline.py` 会判 `needs-measurement`，不得硬套历史值。
7. **安静主机**：测量前记录采集时并发情况（采集脚本的 `concurrency` 字段 + harness 自身的 `hostConcurrencyNote`）；host 上有其他构建/测试时结果按噪声处理，不静默当成达标/不达标。
8. **隐私**：REP 只记录环境事实，不记录用户名、用户目录、token、密钥或语料正文。

## 4. 采集命令

```powershell
# Windows（REP win11-dev-01）
pwsh -File preflight/p0-bench/collect-host-profile.ps1 -OutFile .buildtmp\host-profile-win.json
```

```bash
# Linux / WSL2（REP wsl2-ubuntu2204-dev-01 或 CI 内 linux-ci-ubuntu2204-01）
bash preflight/p0-bench/collect-host-profile.sh --json --out /tmp/host-profile-linux.json
# 明确数据目录探针（默认 $HOME，必须 ext4；不要用 /mnt/*）
bash preflight/p0-bench/collect-host-profile.sh --data-dir /root/grain-data --json
```

## 5. 与门槛/基线的关系

- `docs/architecture.md` §9.1：expected vs actual threshold、性能优先级、A/B 与历史基线复用规则（design D2）。
- `preflight/bench-baselines.json`：按 **REP × 平台 × commit** 登记历史基线（主机指纹/数据 schema/测量协议/指标值/原始样本路径/门槛分类），由 `preflight/p0-bench/compare-baseline.py --register` 生成。
- `preflight/results/p0-residual-hardening/README.md`：本次 change 的证据索引（报告引用 REP id 与证据路径）。
- 跨 REP 的 bench/daemon 数字只出现在信息性表格中，且必须标注 `informational-cross-rep`。
