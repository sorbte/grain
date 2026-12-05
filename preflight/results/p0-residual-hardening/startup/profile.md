# Startup profile（任务 3.2）

本文件对 **50k prebuilt 数据目录** 的 warm-start 分段测量做归因，数据全部来自脚本生成的证据（本文件不手写/不发明数字）：

| 证据 | 内容 |
|---|---|
| `../rss/windows-daemon-baseline.json` | Windows baseline（未优化代码 + `startup.timing` 事件），5 轮 |
| `../rss/windows-daemon-opt-a.json` | 方案 A（ACL verify-instead-of-apply）后，5 轮 |
| `../rss/windows-daemon-opt-ab.json` | 方案 A+B（recovery 只读路径）后，5 轮 |
| `../rss/windows-daemon.json` | 最终 A+B+C（recovery 抽样只读 sampled rows），5 轮 |
| `../rss/linux-daemon-baseline.json` | WSL2/ext4 baseline，5 轮 |
| `../rss/linux-daemon.json` | WSL2/ext4 最终代码，5 轮（fresh WSL session，round 冷却 2 s + sync） |
| `../rss/linux-daemon-io-contaminated.json` | WSL 长会话 I/O 退化时的一次受污染重测（`lock` 400–650 ms 的 journal 等待），保留用于说明测量条件影响，**不作为最终口径** |
| `baseline.json` | 由 `preflight/p0-bench/extract-startup-baseline.py` 从上面两个 baseline JSON 生成 |

口径：daemon 进程内 `startup.timing` 事件（`Instant` 单调时钟，phase 为累计毫秒，本文件把相邻 phase 相减得到分段耗时）；**CLI 父进程时间仅辅助、不参与预算比较**；每平台 5 轮取中位；第一轮冷启动通常偏高（Windows AV 对新二进制的首次扫描、WSL 首次 exec），原始样本保留在 JSON 的 `samples` 里。

## Windows（REP `win11-dev-01`，NTFS/SSD，i7-11700，32 GB）

各 phase 的**中位耗时**（ms，5 轮；phase 边界见 `crates/grain-server/src/daemon.rs`）：

| phase | baseline | +A | +A+B | 最终 A+B+C | 主要归因 |
|---|---:|---:|---:|---:|---|
| resolve（data dir/ensure_runtime） | 1.0 | 1.1 | 0.9 | 1.0 | — |
| settings（Settings + Logger） | 5.0 | 5.7 | 5.2 | 5.5 | — |
| lock（单实例锁 + 私有权限） | 20.3 | 7.7 | 7.9 | 7.8 | **A：已私有路径只 verify，不再每次 spawn `icacls`** |
| token | 0.1 | 0.1 | 0.2 | 0.2 | — |
| engine（authority/index/writer） | 17.8 | 6.0 | 6.6 | 6.4 | 主要为宿主缓存升温（A 系列起稳定在 ~6 ms），非 ACL 直接收益 |
| recovery（intent 收敛 + index 修复 + 对象抽样 + health） | 328.2 | 330.0 | 237.1 | **223.4** | **B：index 修复只读 path 集合（不再加载 `norm_text` 与全部 `FileRecord`）；C：对象抽样只按 offset 读取被抽样的行** |
| listen（tokio runtime + HTTP/IPC bind） | 25.4 | 13.3 | 14.0 | 13.7 | 宿主缓存升温（Windows 为 TCP IPC 回退）；非代码优化目标 |
| daemon_json（state + `starting` 记录 + serve 任务） | 16.7 | 16.7 | 16.8 | 16.7 | 未优化（含一次 daemon.json 原子写/fsync） |
| ready（`ready` 记录 + 事件 + mark_ready） | 16.4 | 17.2 | 16.8 | 17.3 | 未优化（含第二次 daemon.json 写/fsync） |
| **内部 startup 中位** | **430.77** | **398.01** | **329.95** | **292.40**（冻结树复测） | 430.8 → 292.4（-32.1%） |

原始样本（最终、冻结树复测）：`1447.78 / 292.40 / 286.14 / 362.76 / 280.90` ms，中位 **292.40** ≤ 300 ms 期望门槛；第 1 轮为 drifted 数据目录 + 冷 reconcile 异常轮（该轮 external 1579 ms、write-ready 230 s），按 5 轮中位判定；同目录在干净条件下此前的 292.11 ms 中位与之一致。

## Linux / WSL2 ext4（REP `wsl2-ubuntu2204-dev-01`，ext4，4 vCPU，8 GB）

| phase | baseline | 最终 A+B+C | 主要归因 |
|---|---:|---:|---|
| resolve | 0.0 | 0.0 | — |
| settings | 0.1 | 0.1 | — |
| lock | 10.8 | 9.3 | Unix `chmod`（不受 A 影响） |
| token | 0.0 | 0.0 | — |
| engine | 2.0 | 2.0 | — |
| recovery | 185.6 | **71.0** | **B+C：同上（path-only 修复 + 抽样行读取）** |
| listen | 0.3 | 0.4 | Unix socket，成本近 0 |
| daemon_json | 25.7 | 15.9 | 写路径未改；ext4 journal 状态相关波动 |
| ready | 24.9 | 23.7 | 同上 |
| **内部 startup 中位** | **258.20** | **163.42**（冻结树复测） | -36.7% |

原始样本（最终、冻结树复测）：`163.42 / 701.50 / 535.33 / 123.41 / 126.47` ms，中位 **163.42** ≤ 300 ms；round 2/3 是 WSL2 进程启动/宿主 I/O 抖动（external 750/556 ms），中位判定；同二进制的干净会话先前序列中位 122.92 ms。

## 结论与瓶颈

1. **recovery 是 baseline 的主导成本**（Windows 76%、Linux 72%）：它重复读取 50k `FileRecord`、`notes_scan.norm_text`（50k 行约 30 MB）以及第二次全表 `files()` 抽样。方案 B/C 把该成本降到 Windows ~223 ms、Linux ~71 ms，且未改变任何写路径语义/错误码/恢复顺序。
2. **Windows 的 ACL 成本**（方案 A）：每次启动对已存在且已私有的 lock 文件重复 spawn `icacls`（~12–20 ms）；改为 verify-then-apply 后消除，同时保留 fail-closed（无法确认私有 → 仍走严格 apply）。
3. 剩余固定成本：`daemon_json` + `ready` ≈ 33 ms Windows（两次 daemon.json 原子写/fsync）、`settings` 5 ms、`listen` 14 ms、`lock` 8 ms、`engine` 6 ms。若将来仍需压缩，候选是“合并/减少 daemon.json 两次写与 fsync”和“惰性 writer/tantivy 初始化”；后者影响写路径，按 design D3 必须用 §9.1 全套指标 A/B 且不得让查询/重建/写延迟越门槛，本次**未实施**（期望门槛已达标，不需要 actual-threshold 校准）。
4. 运行顺序/宿主状态对 phase 有影响（Defender 缓存、WSL2 长会话 journal 退化）：受污染的 Linux 重测保留在 `linux-daemon-io-contaminated.json`；最终 Linux 证据在 fresh WSL session + 每轮 `sync`+2 s 冷却的固定条件下采集。
5. 本 profile 对 baseline evidence 的“before”口径是 `windows-daemon-baseline.json` / `linux-daemon-baseline.json`（同 REP、同协议）；宿主升温造成的 engine/listen 下降不全部归因于代码，已在表中注明。


## 冻结树复测（最终口径）与中间对照证据

为回应 verify W1（"决定性 startup 证据的二进制早于冻结树"），在**冻结树**（`cargo fmt` 后、最终 release 二进制）上重新采集了最终口径：

| 平台 | 最终二进制 sha256 | 5 轮内部中位 | 原始样本（ms） | 证据 |
|---|---|---:|---|---|
| win11-dev-01 | `993f30ff3760…` | **292.40** | 1447.78 / 292.40 / 286.14 / 362.76 / 280.90 | `../rss/windows-daemon.json` |
| wsl2-ubuntu2204-dev-01 | `c4f7cfe3…` | **163.42** | 163.42 / 701.50 / 535.33 / 123.41 / 126.47 | `../rss/linux-daemon.json` |

- 两平台中位均 ≤ 300 ms expected threshold；离群轮样本原样保留（Windows round 1 为 drifted 目录 + 冷 reconcile；Linux round 2/3 为 WSL2 进程启动抖动），按 5 轮中位判定。
- 最终测量复用同一 50k warm-start 数据目录（Windows rows=50420、Linux notes=50085，含历次测量轮写入的 probe 笔记，≤0.9%）；复跑命令与条件见证据 JSON `measurementMethod`/`limitations`，这是 warm-start 口径的固定条件。全新 `-Fresh` 重建会把 Windows 准备阶段拉长到 ~10 min、WSL2 到 ~30 min，故与 baseline 保持"同目录 warm-start"一致，未改判定口径。
- 中间/受污染运行保留在 `../rss/` 供审计，但**不是**最终口径，summary 也会显式排除它们：`windows-daemon-opt-a.json`、`windows-daemon-opt-ab.json`、`windows-daemon-opt-abc-prefreeze.json`、`linux-daemon-opt-abc-prefreeze.json`、`linux-daemon-io-contaminated.json`、`linux-daemon-frozen-busy.json`。

> 表中各 phase 的最终列以 ../rss/windows-daemon.json / ../rss/linux-daemon.json 的原始 internalPhases 为准（冻结树复测与表中数值相差在 ±0.5 ms 内；raw phase 数据可在 JSON ounds[].startup.internalPhases 复核）。
