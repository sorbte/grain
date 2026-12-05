# Proposal

## Why

`p0-closeout` 已归档并提交（`475e3fa`），但里程碑 0 仍带着三类残留退出：① §9.1 唯一未达标的 **startup→`/health.ready`**（Windows 1528.6ms、Linux 522ms，目标 300ms，且两平台测量口径不一致）；② 合法 **8 MiB 正文写入内存放大**（多 token 实测峰值 RSS ≈1.04 GB），属可用性/资源风险；③ 真实语料、原生 Linux、Windows 跨会话仍为未验证/环境阻塞，且 Linux daemon 证据 harness 未入库。把这些拆成多个 change 会重复跑门禁/测量/verify，拖慢进度；本 change 用一个“收尾加固”范围一次处理，只在内部按工作流分组。

同时落实已确认的规则：初始 §9.1 数字是**期望门槛**，只有多轮证据证明无法再优化时才可标为**实际门槛**；优化不得让其它已达标指标越过门槛；有历史可比数据时复用历史基线，只有缺失/条件变化/怀疑回归才做同时 A/B；AI 收集的公开文章/文档可作为真实语料，不再依赖 operator 提供私有语料。

## What Changes

- **门槛与测量政策（先改 `docs/architecture.md` §9.1，再改代码）**
  - 区分 **expected threshold（期望门槛）** 与 **actual threshold（实际门槛）**；后者必须附多轮优化证据、A/B 数据与“不可再优化”说明，禁止静默放宽。
  - 统一 startup 口径：以 daemon 进程内 `start → /health.ready` 为预算口径，CLI 外部启动时间仅作辅助记录；Windows 与 Linux 使用同一采集方式。
  - 明确性能优先级：正确性/数据安全 > 搜索延迟（p50/p95） > 交互响应（CLI 热态、startup ready） > 稳态内存 > 合法大输入峰值内存 > 索引/存储体积 > 重建/后台吞吐；允许在门槛内显式做空间换时间/时间换空间，但不允许优化把其它已达标指标推过门槛。
  - 建立基线复用规则：有可比历史基线时只补缺失/条件变化的指标；同时跑 A/B 仅用于无历史、条件变化或怀疑回归。
- **startup 预算收尾**：增加双平台 daemon 内部启动分段测量（打开/恢复/listen/ready），profile 后优化；若多轮证据证明到极限，按政策产出实际门槛评审材料，不静默放宽。
- **8 MiB 正文内存加固**：先做分配归因（预处理 token 向量、NFKC/扫描文本拷贝、MCP/JSON 副本、Tantivy positions 等），再实现低风险修复；为合法 8 MiB 正文定义并验证“写入峰值内存预算 + 成功后回落”，不改变 8 MiB 上限与传输契约。
- **语料与证据**
  - 用 AI 收集的公开文章/文档（记录来源/许可，不入库大文件）作为非合成语料，跑 `grain bench --corpus` 只读测量；报告 provenance 增加公开语料来源类别（只增字段）。
  - 将 Linux 真实 daemon 测量脚本入库（`preflight/p0-bench/measure-daemon-linux.sh` 等），补齐 platform/kernel/二进制 sha/provenance，使证据可一条命令复跑。
  - 原生 Linux（非 WSL2）与 Windows 跨会话：能跑则归档证据，不能跑则用 CI/脚本固化并明确 `blocked`，不再以口头“未验证”遗留。
- **低风险小修**（不扩大功能范围）：startup 失败不在 `startTimeoutSeconds` 上无谓等待（子进程已退出即返回）、`dir_fsync_failed` 回滚失败分支测试、MCP `truncated` 真实检索覆盖、`prevalidation` 历史 cap=2 说明澄清。
- 所有工作在一次 change 内完成：一次双平台门禁、一次测量汇总、一次 verify（每个受影响 spec ≤3 轮）、一次 archive + commit。

**不属于本 change**：任何新功能、里程碑 1 功能、GUI/云/向量/多人、8 MiB 以外的新限额、MCP 协议/CLI 退出码/IPC 方法变更。无 **BREAKING** 变更；`grain bench` JSON 只增字段，既有字段与语义不变。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `local-daemon`: “Startup and shutdown readiness” requirement 明确 startup 预算的测量口径（daemon 内部时间）、50k 期望 ≤300ms 直到按政策校准为实际门槛，并保持双平台行为一致。
- `note-store`: “Input limits and normalization” requirement 增加合法 8 MiB 正文写入的峰值内存预算与测量/报告要求；不改变 8 MiB 大小、控制字符或错误码契约。
- `search-index`: “Real-corpus and daemon-process benchmark measurements” requirement 将非合成语料来源扩展为“公开语料（AI 收集，记录 provenance/许可）或 operator 语料”，并保持只读、不记录正文/绝对路径；JSON provenance 字段只增。

## Impact

- 文档/契约：`docs/architecture.md` §9.1（门槛政策/测量口径/优先级/A-B 规则）、§9.3（测量方法/字段）、相关 §5.11/§7.1 引用；`docs/p0-acceptance-report.md`、`docs/dual-platform-report.md` 收尾更新。
- 代码：`crates/grain-core/src/search/mod.rs`（预处理/NFKC/拷贝路径）、`crates/grain-core/src/engine/write.rs`（大正文写路径）、`crates/grain-server/src/{daemon.rs,mcp.rs}`（启动分段/请求副本）、必要的 CLI 小修；不新增设置键，错误码/格式不变。
- 测量/门禁：`preflight/p0-bench/`（Linux daemon harness、语料 fetch/provenance、A/B 基线复用）、`preflight/ci/`、`.github/workflows/ci.yml`；证据写 `preflight/results/p0-residual-hardening/`。
- 双平台：startup 在 Windows/Linux 分别采 daemon 内部时间；8 MiB 内存在 Linux 实测、Windows 补测（能测则测）；文件/权限/IPC/fsync 语义不变。
- 架构不变量检查：Markdown 仍唯一事实源；单 daemon/单 writer；intent 恢复不变；索引/侧车可重建；密钥不落地；MCP 2026-07-28 stateless 不变；8 MiB 大小与错误码是稳定契约，本 change 只加资源预算与测量，不改契约。
