# Grain

**单用户、本地优先、面向 AI 的个人知识库：人只读，AI 通过 MCP 全权写入笔记与密码条目。**

> 当前状态：**设计定稿（v2.1）+ 里程碑 0/1/2 实现与收口已完成**（P0 基础、P1 密码库/审计/密码条目与 agent 门禁、P2 数据保命：git 同步、磁盘配额、备份导出、备份导入与灾难恢复）。里程碑 0 仍有环境阻塞/延期项（Windows 跨会话、24 h soak 延期 P4 等），见 [`docs/p0-acceptance-report.md`](docs/p0-acceptance-report.md) §10；P2 各 change 的验收报告与证据见下表。文档在 [`docs/`](docs/README.md)，可复跑验证工程与原始证据在 [`preflight/`](preflight/README.md)。

## 快速开始（按角色）

| 你是谁 | 先看 | 再深入 |
|---|---|---|
| 第一次了解项目 | [docs/00-overview.md](docs/00-overview.md)（5 分钟） | [docs/architecture.md](docs/architecture.md) |
| 实现者 | [docs/README.md](docs/README.md) → [AGENTS.md](AGENTS.md) | [docs/architecture.md](docs/architecture.md) 对应章节 |
| 评审/评估 | [docs/feasibility-report.md](docs/feasibility-report.md) | [docs/dual-platform-report.md](docs/dual-platform-report.md) |
| 验证/复跑 | [preflight/README.md](preflight/README.md) | [docs/preflight-report.md](docs/preflight-report.md) |
| AI 代理 | [AGENTS.md](AGENTS.md) | 按 §1 的阅读顺序 |

## 项目定位（一段话）

Grain 是单用户、本地优先的个人知识库：Markdown 是唯一事实源，常驻 daemon 是唯一写者；人只读，AI 通过 MCP（Streamable HTTP + stdio）读写。检索用 Tantivy + CJK bigram，密码条目用 AES-256-GCM 信封加密，删除/覆盖有回收站，索引可重建。仅支持 Windows 11 x64 与 Linux x64。

## 关键状态

| 项 | 状态 |
|---|---|
| 架构设计 | **v2.1**（`docs/architecture.md`，评审后定稿） |
| 可行性评估 | **总体可落地**；有明确“不能承诺”清单与 P0 验证计划（`docs/feasibility-report.md`） |
| 双平台 | Windows 11 + Linux x64（WSL2 为测试环境）；平台差异与对策见 `docs/dual-platform-report.md` |
| Go/No-Go #1 设计 schema 基准 | ✅ 有条件通过：50k **合成语料**、Tantivy 索引 **0.4234×**、建库 **3.575 s**、最慢查询 p95 **1.35 ms**；含侧车体积与 daemon RSS 待补（`preflight/results/BENCH_SUMMARY.md`） |
| Go/No-Go #2 rmcp 端到端 | ✅ 通过：HTTP+stdio **33/33** 用例 PASS；仅旧版本头 + 无 `_meta` 的 rmcp legacy 兼容路径需应用层版本门，SSE/分页/20 MiB 待补（`preflight/results/MCP_SUMMARY.md`） |
| 产品代码 | **P0 已实现并通过最终树双平台门禁**：单二进制 `grain`（CLI + daemon + stdio 代理）、e2e 19/19、最终树 2k/10k/50k bench 达标；8 MiB 写路径峰值按 actual threshold（384 MB，REP 绑定）校准、settled 达标；剩余 blocked/延期项见 `docs/p0-acceptance-report.md` §10 |
| P1 安全形态 | ✅ 已实现并验收：加密 vault（AES-256-GCM/keyring）、审计核心（fail-closed/链/轮转/修复）、密码条目与 agent 门禁（14 工具面/双凭据/stdio 授权）：`docs/p1-vault-acceptance.md`、`docs/p1-audit-acceptance.md`、`docs/p1-secrets-acceptance.md` |
| P2 数据保命 | ✅ 已实现并验收：git 同步（`docs/p2-sync-acceptance.md`）、磁盘配额与写前剩余空间保护（`docs/p2-disk-quota-acceptance.md`）、备份导出（`docs/p2-backup-export-acceptance.md`，跨平台包字节一致）、备份导入/灾难恢复/curate/offline（`docs/p2-backup-restore-acceptance.md`）；各 change 的 `openspec` 归档与证据见 `openspec/changes/archive/`、`preflight/results/` |

## 仓库结构

```
.
├── AGENTS.md                 # AI 代理通用规则
├── README.md                 # 本文件
├── docs/                     # 文档（渐进式阅读）
│   ├── README.md             # 文档索引（先看这里）
│   ├── 00-overview.md        # 5–10 分钟概览
│   ├── architecture.md       # 完整架构设计（唯一设计事实源）
│   ├── feasibility-report.md # 可行性评估与“不可达/不承诺”清单
│   ├── dual-platform-report.md # Windows/Linux 双系统验证
│   └── preflight-report.md   # P0 前置验证执行报告
├── openspec/                 # OpenSpec 变更管理（config.yaml 已按 docs 约束配置）
└── preflight/                # 验证工程（不是产品代码）
    ├── README.md
    ├── bench/ mcp-e2e/ platform/ ci/
    └── results/              # JSON/Markdown 原始证据
```

## 验证快照（2026-12-06，`p0-final-closure`）

- P0 最终树（Windows 11 原生 + Linux/WSL2 ext4）：e2e **19/19**、最终树 2k/10k/50k bench 三档达标（50k：insert **4.432/5.533 s**、p50 **1.63/1.61 ms**、p95 **8.38/8.38 ms**、index/语料 **1.4751×**、1 段）。
- 8 MiB 写路径：final Linux **357.75 MB** peak / **41.16 MB** settled；Windows **358.46 MB** / **20.64 MB**；峰值按 actual threshold **384 MB**（REP 绑定）校准，settled 按 expected ≤128 MB 达标。
- daemon 内部 commit p95：Windows **93.012 ms**（31 samples）、Linux **192.119 ms**（30 samples），由 `index.commit.timing` 事件计算，不是客户端往返代理。
- 严格冷重建观察：Linux 3/3 中位 **19.56 s**（端到端，非 §9.1 bench 预算）；Windows 50k 300 s 内未完成（运维风险）。
- 历史 preflight 快照（2026-12-05）见 `docs/preflight-report.md`；本机与远端 CI 证据在 `preflight/results/p0-final-closure/`。

## 验证快照（2026-12-09，里程碑 2 收口）

- 三个 P2 change 均走 `apply → verify（独立只读 subagent，最多 3 轮）→ archive → commit`，归档在 `openspec/changes/archive/2026-12-0*-p2-*`。
- `p2-disk-quota`：`disk usage` 配额对象/IPC-CLI 同构/doctor 三 finding/写前 `E_IO disk_full` 零残留；证据 `preflight/results/p2-disk-quota/`（50/50），Windows core 601、Linux 594，e2e 32/32。
- `p2-backup-export`：单包/分包确定性写出；Windows 与 Linux 同内容包 sha256 一致（`db242d8e…`）；验收 8/16 导出半边、`--yes` 失败保留旧包回归；证据 `preflight/results/p2-backup-export/`，Windows/Linux 门禁 658/655 + e2e 34/34。
- `p2-backup-restore`：验收 8/16/17/25、7 相位 kill -9 矩阵、daemon 大包 replace watcher 竞态回归（600/600 字节=包、0 drift）、离线先收敛崩溃现场、回滚后 vault 会话失效、跨平台包互导；证据 `preflight/results/p2-backup-restore/`（53 文件），Windows core 813 / Linux 812、e2e 59/59。
- 各 change 的 `docs/p2-*-acceptance.md` 含验收映射、复跑命令与 ❌ 未验证项（真实 4 GiB+ Zip64/2 GiB 真包、真实掉电与跨会话、24 h soak 延期 P4 等）。

## 明确不做 / 不能承诺

- 不做 GUI/桌面端/macOS/云服务/多人协作/向量检索/本地 LLM/MCP SSE 长连接/移动端/浏览器扩展/插件系统/自研 git 协议；完整清单见 `docs/architecture.md` §1.4。
- Windows 目录 fsync durability、掉电零丢失、同用户恶意进程防御、WSL 重启免解锁等不承诺；详见 `docs/feasibility-report.md` §6。
- 设计 schema 的 Tantivy 索引与查询已实测通过；含 `notes_scan` 侧车的 index/语料、daemon 稳态 RSS、Windows 同口径与公开语料均已在 P0 最终树复测（见 `preflight/results/p0-final-closure/`）；原型 schema 数字不能替代。8 MiB 峰值按 actual threshold 校准，Windows 50k 冷重建超时与 24 h soak 延期等仍保留在验收报告 §10。

## 许可

仓库当前未声明许可证；在正式发布前请以项目所有者决定为准。
