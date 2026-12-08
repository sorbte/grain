# 文档索引（渐进式阅读）

本仓库的文档**不是平铺的**：从 5 分钟概览开始，按任务逐层深入；需要细节时再打开完整章节或证据。

## 阅读层级

| 层级 | 文档 | 时长 | 适合 |
|---|---|---|---|
| **L0** | [../README.md](../README.md) → 本页 | 2 分钟 | 所有人，先知道项目是什么、文档在哪 |
| **L1** | [00-overview.md](00-overview.md) | 5–10 分钟 | 了解定位、架构轮廓、当前状态与关键限制 |
| **L2** | [architecture.md](architecture.md) | 按需（§编号跳读） | 实现者、评审者、维护者；完整设计事实源 |
| **L3** | [feasibility-report.md](feasibility-report.md)、[dual-platform-report.md](dual-platform-report.md)、[preflight-report.md](preflight-report.md) | 按需 | 想知道“能不能落地 / 哪些做不到 / 已验什么” |
| **L4** | `../preflight/`（代码 + JSON/Markdown 证据） | 按需 | 复跑验证、查原始证据；不是产品代码 |

## 按任务选读

| 任务 | 先读 | 再读 |
|---|---|---|
| 了解项目价值/边界 | 本页 → `00-overview.md` | `architecture.md` §1–2 |
| 实现某个模块 | `architecture.md` 对应章节 + `../AGENTS.md` | 相关报告、`../preflight/` 对应验证 |
| 执行 change（apply/verify/archive） | `../AGENTS.md` §3.1 → `openspec-workflow.md` | 对应阶段的 skill、`../openspec/config.yaml` |
| 评审契约/安全 | `architecture.md` §5–8 | `feasibility-report.md` §4/§6 |
| 评估落地风险 | `feasibility-report.md` | `dual-platform-report.md`、`preflight-report.md` |
| 跑验证/复核数字 | `preflight-report.md` | `../preflight/results/`、`../preflight/bench/`、`../preflight/mcp-e2e/` |
| 了解“不能承诺什么” | `feasibility-report.md` §6 | `dual-platform-report.md` §6、`architecture.md` §14 |

## 文档清单

| 文件 | 内容 | 权威性 |
|---|---|---|
| `architecture.md` | Grain 完整架构设计 v2.1：范围、存储、流程、接口、安全、性能、可靠性、测试、风险、附录 A–E | **唯一设计事实源** |
| `openspec-workflow.md` | OpenSpec 执行流程的项目约束：阶段职责、apply/verify 分流、3 轮判定、archive/commit 前置与常见误用（展开 `../AGENTS.md` §3.1） | 流程规则（从属于 `../AGENTS.md`） |
| `feasibility-report.md` | 外部事实核查、研究证据复核、问题清单、不可达项、P0 验证计划 | 评估记录（非事实源） |
| `dual-platform-report.md` | Windows 11 / Linux x64 能力矩阵、现场探针、双平台验收/CI 矩阵 | 评估记录（非事实源） |
| `preflight-report.md` | P0 前置验证执行报告：Go/No-Go #1/#2、工具链、双平台探针、结论与下一步 | 验证记录（非事实源） |
| `p0-acceptance-report.md` | P0 本体验收报告：验收编号 → 测试/命令/结果/证据路径 | 验证记录（非事实源） |
| `p1-vault-acceptance.md` | P1 密码库（`p1-vault-core`）验收报告：验收 7 映射、daemon/IPC/CLI/doctor、双平台权限/keyring/崩溃/内存证据与未测项 | 验证记录（非事实源） |
| `p1-audit-acceptance.md` | P1 审计核心（`p1-audit-core`）验收报告：验收 22 映射、格式/链/轮转/修复/fail-closed、IPC/CLI/doctor 集成、双平台证据与未验证项 | 验证记录（非事实源） |
| `p1-secrets-acceptance.md` | P1 密码条目与 agent 门禁（`p1-secrets-agent`）验收报告：验收 7 全链路、审计 fail-closed、14 工具面/agent 双凭据/stdio 授权、CLI/IPC、隔离负向测试、双平台证据与残余风险 | 验证记录（非事实源） |
| `p2-sync-acceptance.md` | P2 git 同步（`p2-sync-git`）验收报告：验收映射（P2 双机同步、§11.1 集成/字节一致性、§11.2 验收 20、§10.1/§10.3 窗口行）、真实外部 kill 崩溃矩阵与顺序断言、卡住窗口、调用纪律、LF 字节、50k pull/崩溃恢复（信息性）、双平台门禁证据（本轮最终代码重跑）与未验证项、第 2 轮 verify 修复对照 | 验证记录（非事实源） |
| `p2-disk-quota-acceptance.md` | P2 磁盘配额（`p2-disk-quota`）验收报告：`disk usage` 的 `quota` 对象（只增不改）、over/below 零值语义、IPC/CLI 同构、人类输出三态、`doctor` 的 `drift_over_limit`/`free_space_low`（退出 3、只读）、`drift restore`/`trash restore`/`secret set` 的 `storage.minFreeBytes` 写前检查（`E_IO disk_full` 零残留、并发不可绕过、0 跳过、查询失败放行）、settings 生效一致性（purge 读有效设置）、双平台门禁与未验证项（真实 ENOSPC、NTFS 配额、backup import 调用点属 `p2-backup-restore`） | 验证记录（非事实源） |
| `p2-backup-export-acceptance.md` | P2 备份导出（`p2-backup-export`）验收报告：zip 9.9.0 依赖/许可/特性与体积评估、`backup.export` IPC（两阶段快照/流式调度、`E_BUSY` 语义）与 CLI（选项/退出码/人类输出/skipped 提示）、导出→测试侧独立严格校验器 e2e（单包/分包、`--yes` 覆盖与旧卷清理、`size_limit`/`disk_full` 零写入）、Windows↔Linux 包 sha256 一致、长导出不阻塞业务写的确定性 seam 证据、失败的 `--yes` 重导保护旧包（旧清单/旧卷不被破坏）回归与第 2/3 轮 verify 修复对照表、8 MiB 清单超限的导出级零写入/分包 mid-write 清理、备份 reason 单一来源与 §7.5 对照、输出错误脱敏（替换/fsync 注入）、内容根符号链接不跟随、双平台门禁（逐 target 串行等价口径与 Windows clippy 等价入口）、50k 观测（信息性，预期 `E_INVALID size_limit`）、50 MiB 内存上界与 release 体积（基线=`git archive HEAD`）、未验证项（4 GiB Zip64/真实 ENOSPC/真实 2 GiB 分包等） | 验证记录（非事实源） |
| `p2-backup-restore-acceptance.md` | P2 备份导入与恢复（`p2-backup-restore`）验收报告：`backup.import` IPC/CLI 契约、维护门/写锁与 `E_BUSY` 面（无迟到成功）、`doctor` 备份恢复 finding code、验收 8/16/17/25 的 e2e 映射与证据、replace/merge/curate 故障注入矩阵（kill -9 各相位）、双平台门禁、跨平台包互导 sha256、50k 级 merge/replace 信息性观测、数据安全语义（`backup-<ts>` 永不自动删除/失败不破坏旧包）与未验证项 | 验证记录（非事实源） |
| `../preflight/results/p0-closeout/README.md` | P0 收尾（p0-closeout）证据索引：bench/RSS/ci/e2e/verify 文件与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p0-residual-hardening/README.md` | P0 残余加固（p0-residual-hardening）证据索引：REP/startup/RSS/bench/大正文内存/公开语料/ci/verify 文件与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p0-final-closure/README.md` | P0 最终收口（p0-final-closure）证据索引：8 MiB 内存/2k-10k-50k bench/commit p95/冷重建观察/CI 证据与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p1-vault-core/README.md` | P1 密码库（p1-vault-core）证据索引：崩溃矩阵/双平台权限与 keyring/argon2 内存/verify 报告与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p1-audit-core/README.md` | P1 审计核心（p1-audit-core）证据索引：验收 22（轮转崩溃/末行半行+audit.repair/缺 current 承链/审计不可写 fail-closed）、双平台门禁、Linux 目录 fsync 注入、append p95（信息性）与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p1-secrets-agent/README.md` | P1 密码条目与 agent 门禁（p1-secrets-agent）证据索引：验收 7 全链路/审计 fail-closed/14 工具面/agent 双凭据/CLI/IPC/隔离负向测试/双平台门禁与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p2-sync-git/README.md` | P2 git 同步（p2-sync-git）证据索引：双机 e2e/崩溃矩阵/卡住窗口/LF 字节/双平台门禁日志（本轮最终代码重跑）、7.7 容器化真实远端（Gitea）与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p2-disk-quota/README.md` | P2 磁盘配额（p2-disk-quota）证据索引：`disk usage`/`doctor`/写前拒绝 json 与人类输出、零残留检查、空数据目录只读语义、双平台门禁日志与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p2-backup-export/README.md` | P2 备份导出（p2-backup-export）证据索引：导出 e2e（独立严格校验器/单包与分包/覆盖/磁盘满）双平台日志与 JSON、双平台门禁日志与 summary、跨平台 sha256（Windows↔Linux 一致）、50 MiB 内存上界、release 体积基线/当前、50k 观测 JSON 与复跑命令 | 验证证据索引（非事实源） |
| `../preflight/results/p2-backup-restore/README.md` | P2 备份导入与恢复（p2-backup-restore）证据索引：验收 8/16/17/25 的 e2e 日志与解析 JSON、`E_BUSY` 面、replace/merge/curate kill -9 矩阵、双平台门禁日志与 summary、跨平台包互导 sha256、50k 信息性观测与复跑命令 | 验证证据索引（非事实源） |
| `00-overview.md` | 5–10 分钟项目概览 | 导读（细节以 architecture 为准） |

## 约定

- **文档优先级**：用户指令 > `../AGENTS.md` > `architecture.md` > 其余报告；报告与架构冲突时以架构为准并修正。
- **证据等级**：报告必须区分 ✅ 已验证（有运行证据）/ 📄 报告文字 / 🧮 推算 / ❌ 未验证；原型 schema 的数字不能当设计 schema 的实测。
- **渐进式**：新增文档先登记到本页；根目录放 `AGENTS.md`、`README.md`、`docs/`（文档）、`openspec/`（变更管理）与 `preflight/`（验证工程）；文档在 `docs/` 下，可复跑代码与原始证据在 `preflight/`。
- **变更管理**：功能/契约变更走 OpenSpec（`openspec/config.yaml` 的 context/rules/operations 已按本目录约束配置）；提案/规格/设计/任务必须与 `architecture.md` 对齐；执行流程见 `openspec-workflow.md`。
- **路径迁移**：旧文件名 → 新位置：`ARCHITECTURE.md` → `docs/architecture.md`；`FEASIBILITY_REPORT.md` → `docs/feasibility-report.md`；`DUAL_PLATFORM_REPORT.md` → `docs/dual-platform-report.md`；`PREFLIGHT_REPORT.md` → `docs/preflight-report.md`；`preflight/` 仍在根目录（验证工程，不是文档）。
- 跨文档引用用相对路径；改文档契约后同步更新本索引与 `../AGENTS.md` 的入口。
