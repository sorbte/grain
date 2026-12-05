# Design

## Context

见 `proposal.md` 的 Why。当前基线（`475e3fa`，里程碑 0 收尾后）：
- startup→`/health.ready`：Windows 中位 1528.6ms（3 轮 605.6/1528.6/1591.7，CLI 外部口径）、Linux 内部中位 522ms（5 轮 490–1404）；§9.1 期望门槛 300ms。
- 合法 8 MiB 正文：Linux 多 token 1/2/4/8 MiB 写入后 VmRSS ≈185/321/618/1044MB；单 token 8 MiB ≈142MB；写入成功。已定位两个明显放大源：`nfkc_collapse_ws` 对每个字符做 `ch.to_string().nfkc()`（每字符一个小 `String`/`Vec<char>`），以及写入链上 body 被多次全量复制（normalize→render→object→index 回读 parse→preprocess→scan 文本）。
- startup 已有分阶段日志（锁/token/authority/engine/recovery/listen/daemon.json/ready），但没有统一的结构化计时；Windows harness 用父进程 clock，Linux 用日志差，口径不一致。
- `grain bench --corpus` 已支持只读语料与 provenance；Linux 真实 daemon 测量脚本尚未入库。
- 相关事实源：`docs/architecture.md` §4.3/§5.11/§7.1/§9.1/§9.3；规格 `openspec/specs/{local-daemon,note-store,search-index}/spec.md`。

## Goals / Non-Goals

**Goals:**
- 用一次 change 完成四件事：① startup 预算收尾（统一口径→profile→优化/校准）；② 8 MiB 正文内存加固；③ 非合成（公开）语料 + Linux 证据可复跑；④ 原生 Linux/跨会话阻塞项的正式化。
- 把门槛政策固化为可执行规则：expected vs actual threshold、优先级、A/B 与历史基线复用、禁止优化导致其它门槛回退。
- 最终一次双平台门禁、一次测量汇总、一次 verify、一次 archive/commit。

**Non-Goals:**
- 不新增功能（里程碑 1 功能不进入本 change）；不改 8 MiB 上限/MCP 协议/CLI 退出码/IPC 方法/错误码/数据格式。
- 不做 GUI/云/向量/多人；不改 daemon 单写者、intent、索引可重建等不变量。
- 不追求所有性能指标极致；只到“平衡点 + 门槛政策”。
- 不把 Windows AF_UNIX、24h soak 等已记录后续项拉回来。

## Decisions

### D1. 单 change、四工作流、一次验收

内部按 startup / body-memory / corpus+evidence / env-blocked 四组任务推进；每组有自己的 checkpoint 和证据，但只有一次最终门禁与 verify。理由：共享测量/CI/证据基础设施，拆开会产生重复门禁与 verify；风险用 Non-Goals、组内 checkpoint 和“任一 spec 3 轮不达归档标准则整个 change 停止”控制。

替代方案（否决）：拆多个 change（重复测量/验收慢，已被用户明确否决）；只做 startup 不做内存（8 MiB 放大是合法输入风险）。

### D2. 门槛政策：期望门槛 vs 实际门槛

写入 `docs/architecture.md` §9.1：
- **Expected threshold（期望门槛）**：设计初期未经实机验证的数字（当前 §9.1 全部数字默认属于此类，除非已实测标注）。
- **Actual threshold（实际门槛）**：只有在以下条件全部满足后，才能把某项期望门槛改标：
  1. 至少两种独立、合理的优化方案在同一测量口径下实测；
  2. 有 profile/根因证据说明剩余成本不可再降（或降低会越过其它更高优先级门槛）；
  3. 用同机 A/B（或等价历史基线）证明没有其它指标回退；
  4. 在验收报告给出测量值、方案、回退项、影响与评审结论，并更新 architecture §9.1。
- 未达实际门槛不得归档为通过；不得静默修改门槛；环境/硬件变化后可重新评估 actual threshold。
- **Reference Environment Profile（REP，参考环境档位）**：actual threshold 不是全局数字，而是一个五元组 `(指标, 平台/架构, REP, 测量协议, 值+容差)`。REP 至少记录 OS 版本/构建、电源模式、Defender/索引状态、CPU 型号/核数、RAM、磁盘类型与文件系统（NTFS/ext4、是否 WSL2 vhdx）、WSL2/原生 Linux、runner/主机身份、并发条件。
  - 里程碑验收只在**声明的参考 REP**上做；结果必须写清 REP。
  - 换机器时先归类：属于已有 REP → 用该 REP 的 actual threshold；不属于 → 先建新 REP 的 baseline，旧 actual threshold 不适用于它。
  - 跨 REP 的绝对数字只作信息性报告，不直接判 pass/fail；回归检测优先用同 REP 历史基线。
  - REP 变化（OS 大版本、参考硬件替换、WSL 升级、AV/电源策略变化）会使旧 actual threshold 失效，需重测并留痕。
- 性能优先级（取舍中心）：**正确性/数据安全 > 搜索 p50/p95 > 交互响应（CLI 热态、startup ready） > 稳态内存 > 合法大输入峰值内存 > 索引/存储体积 > 重建/后台吞吐**。允许在门槛内显式空间/时间交换；不允许优化把其它已达标指标推过门槛。
- A/B 与基线：有可比历史基线（同 commit/平台/主机类别/测量口径/数据 schema）时只比历史；只有缺失指标、条件变化或怀疑回归才同机 A/B；A/B 只补需要项，结果进基线登记表。

替代方案（否决）：把 §9.1 数字当绝对目标（用户已指出是期望门槛）；按单项极致优化（会造成东墙西墙）。

### D3. Startup 测量口径与优化

- **统一口径**：daemon 进程内从初始化开始到 `/health.ready`（不含 startup reconciliation，ready 先于 indexReady）。实现方式：在 daemon 启动路径用 `Instant` 记录阶段（resolve/settings/lock/token/authority+engine/recovery/listen/daemon.json/ready），在 ready 时输出一条结构化 INFO 日志（JSON 字段：`startupMs`、`phases[]`，毫秒，单调时钟），Windows/Linux 共用；CLI 父进程时间仅辅助记录，不参与预算比较。
- **Harness**：Windows/Linux 的 daemon harness 都从该结构化日志取内部时间，3 次/5 次中位；证据记录平台、核数、二进制 sha、数据目录类型（NTFS/ext4）、主机并发状况。
- **优化顺序**：先 profile 再改；候选（按风险从低到高）：合并/减少 `daemon.json` 的两次 fsync 写、避免重复打开/初始化权威库与索引、延后非必需启动工作、减少启动日志/锁竞争；**惰性 writer 创建等影响写路径的改法必须先用同一套 §9.1 指标 A/B，且不得使查询/重建/写延迟越门槛**。
- **校准门**：若两种优化后仍 >300ms，按 D2 产出 actual threshold 评审材料（含 Windows AV/冷启动差异证据、Linux/WSL2 主机开销），不静默放宽。

### D4. 8 MiB 正文内存加固

- 先做**归因测量**（保留现有 harness 思路）：1/2/4/8 MiB × 单 token/多 token/短行；采样 VmRSS/VmHWM/RssAnon，区分 idle、write peak、+1s/+5s、重启后。
- 已有代码事实支持低风险修复：
  1. `nfkc_collapse_ws` 改为**整串 NFKC 一次**（`input.nfkc()` 迭代），不再每字符 `to_string()/Vec<char>`；
  2. 写入链减少 body 全量拷贝：尽量借用/移动 body，`normalize_scan_text`/`render_note`/对象写入不重复 clone；MCP 入参到写路径避免不必要的 `Value`/String 复制；
  3. 索引回读 `parse_note` 与 preprocess/scan 的必然副本按需保留；如仍需大块临时内存，优先在写入完成后显式归还（`malloc_trim` 仅作为最后手段，需 A/B 证明不伤写延迟）。
- **预算**：§9.1 新增“合法 8 MiB 正文写入峰值 RSS”行；初值按预验证结果定（暂定目标 ≤256MB worst-token、settled ≤128MB，预验证后可调整），192/256/384 等候选值以测量为准。若在两种修复后仍无法达到，按 D2 记录 actual threshold；**8 MiB 契约与错误码不变**。
- 验收：大正文写入成功 + 峰值/回落证据 + 幂等/内容一致性测试；不并入 idle RSS 预算。

### D5. 非合成（公开）语料

- 用 AI 收集的公开文章/文档（公开可访问、许可允许本地使用，记录 URL/许可/抓取时间/sha256）构建测试语料；脚本 `preflight/corpus/fetch-public-corpus.py` 生成 manifest，语料内容不入库（放 `.buildtmp` 或 operator 路径）。
- 选取覆盖：CJK/英文、技术文档/博客/新闻、长短文混合；报告文档数/字节数/分布；不宣称代表所有用户。
- `grain bench --corpus` 复用现有只读路径；`CorpusSource` 只增字段：`sourceKind`（`synthetic`/`public`/`operator`）、`sourceLabel`、`licenseNote`；不记录正文/绝对路径。真实基准报告给 Windows/Linux 各一次（语料同 manifest）。
- 该来源替代原“必须 operator 提供”的表述，用于关闭真实语料未验证项。

### D6. 证据可复跑与基线复用

- 入库 Linux daemon harness（`preflight/p0-bench/measure-daemon-linux.sh` 及必要的 helper），带平台/kernel/rustc/binary sha/corpus provenance；Windows harness 同步补内部 startup 与 provenance。
- 新增基线登记表（`preflight/bench-baselines.json` 或等价 JSON），按 **REP × 平台 × commit** 记录主机指纹、数据 schema、测量协议、指标值与原始样本来源；比较脚本优先复用同 REP 可比历史；只有缺失/条件变化才触发同机 A/B。
- 汇总脚本只读原始证据生成 summary；不手改生成 JSON。验收报告必须声明采用的 REP；跨 REP 数字只作信息性展示。

### D7. 原生 Linux 与跨会话

- 原生 Linux：CI workflow 的 `ubuntu-22.04` job 跑同口径门禁与 bench（有 remote/runner 时）；本机无原生 Linux 时，`native-linux-verify.sh` 继续产 `blocked` 证据并在报告写明，不伪造。
- Windows 跨会话：沿用 `windows-cross-session-probe.ps1`，有第二交互 session 则产 pass/blocked 证据；否则 blocked。
- 这两项不再以“口头未验证”存在：要么有真实证据，要么有明确 blocked 证据与复跑命令。

### D8. 低风险小修

- `daemon start/ensure` 发现子进程已退出时立即返回可操作错误，不再等满 `startTimeoutSeconds`。
- `dir_fsync_failed` 回滚失败分支加故障注入测试（保留 intent + degraded）。
- MCP `truncated` 真实检索覆盖（构造预算耗尽的真实查询/测试入口）。
- `prevalidation` 历史文件只加 README/报告说明（不手改生成证据）。

### D9. 验证与归档

- 最终一次双平台门禁（fmt/clippy/test/e2e/musl build）；一次测量汇总；3 个受影响 spec 各做独立 verify（每 spec ≤3 轮修复）；全部 0 CRITICAL 后一次性 archive + commit。
- 若某 spec 3 轮仍不达归档标准，整个 change 停止并向用户报告，不 partial archive。

## Risks / Trade-offs

- **startup 优化影响查询/写/重建** → D2 优先级 + 所有 §9.1 指标同口径对比；任一已达标指标越门槛即回退该优化。
- **8 MiB 修复增加 CPU/写延迟** → 以写延迟与转换正确性回归测试约束；允许在预算内用 CPU 换内存（优先级：交互响应 > 内存，但大正文是资源风险，需有界）。
- **公开语料不具代表性** → 记录分布与来源，不声称代表所有用户；与合成语料分开报告。
- **测量噪声/后台任务**（本轮已出现 Windows 605–1592ms、Linux 490–1404ms 波动） → 固定主机并发条件、3–5 次中位、保留原始样本、记录 host fingerprint；优先 daemon 内部时钟。
- **actual threshold 被滥用** → D2 的四条证据门槛 + 报告公开，不允许“一次没达标就改数字”。
- **单 change 范围膨胀** → Non-Goals + 任务组 checkpoint；超出范围的发现只记录，不顺手扩大实现。

## Migration Plan

- 无数据格式/设置迁移；先更新 `docs/architecture.md` 与 delta specs，再改代码/测试（契约先行）。
- 回退：代码改动可按 change 整体 revert；测量/证据按新 commit 重新生成；README/报告同步回退。

## Open Questions

- 合法 8 MiB 正文的“实际预算数值”在预验证（1/2/4/8 MiB、单/多 token、Windows/Linux）后定；若预验证显示 256MB 不可达，按 D2 记录 actual threshold（不影响 specs/任务拆分）。
- startup 的 actual threshold 是否需要在 Windows 与 Linux 分别记录（两平台主机/AV 差异大）；先统一口径测，再决定是否分平台 actual threshold。
