# AGENTS.md

本文件是**所有 AI 代理在本仓库工作时的通用规则**。项目细节不写在这里；需要时按 §1 的阅读顺序进入 `docs/`（渐进式引入）。

## 1. 先读什么（按任务，不要一次全读）

| 你要做的事 | 最少先读 | 需要时再读 |
|---|---|---|
| 任何任务 | `README.md` → `docs/README.md` | — |
| 理解项目 / 定位 | `docs/00-overview.md` | `docs/architecture.md` §1–2 |
| 改设计 / 评审契约 | `docs/architecture.md` 对应章节 | `docs/feasibility-report.md` |
| 改代码 / 写实现 | `docs/architecture.md` 相关章节 + `AGENTS.md` §5 | `docs/dual-platform-report.md`、`preflight/` |
| 提变更 / 写规格 | 先加载 skill `/openspec-propose`；再读 `openspec/config.yaml`、`openspec list` | `docs/architecture.md` 对应 §、`docs/README.md` |
| 跑验证 / 解释证据 | `preflight/README.md` | `docs/preflight-report.md`、`preflight/results/` |
| 了解不能承诺什么 | `docs/feasibility-report.md` §6 | `docs/dual-platform-report.md` §6 |

规则：**先看索引和摘要，再按链接深入**；不要把整份架构文档一次性塞进上下文。文档之间用相对链接，新文档必须登记到 `docs/README.md`。

## 2. 事实源与优先级

1. `docs/architecture.md` 是**唯一设计事实源**（v2.1）。接口、数据格式、安全边界以它为准。
2. `docs/feasibility-report.md` / `docs/dual-platform-report.md` / `docs/preflight-report.md` 是**评估与证据记录**，不是新的设计事实源；它们与架构冲突时以架构为准，并应提 issue/修改架构。
3. `AGENTS.md` 规则优先于个人偏好；与用户明确指令冲突时，以用户指令为准并说明影响。
4. 历史 spike 证据在 `preflight/` 与外部 `E:\M\Rust\grain-research`；**不得手改 JSON/日志等生成证据**来让结论好看。

## 3. 工作方式

- 动手前先确认任务边界；不做未要求的重构、不扩大范围。
- 写文件遵循**小步、可复核**；一次任务只改与目标相关的文件。
- 修改设计契约前，**先改 `docs/architecture.md` 再改实现/测试**；修改后更新 `docs/README.md` 的索引与受影响报告中的引用。
- 功能/契约变更必须走 OpenSpec（见 §3.1 的强制流程）；`openspec/config.yaml` 的 context/rules/operations 是额外约束，不得绕过。
- 不确定就记录假设并提问；不要用猜测填补缺失证据。
- 多代理共享同一文件系统：写作用域要互斥；不要并发写同一文件；改完报告实际路径与 hash。

### 3.1 OpenSpec 执行流程（强制）

**新 change 必须调用 skill `/openspec-propose` 创建全部规划产物**；禁止凭记忆手写 `proposal.md` / `specs/**` / `design.md` / `tasks.md`。每个阶段开始前，必须用 `skill` 工具加载对应 skill，而不是按记忆拼命令：

| 阶段 | 必须加载的 skill |
|---|---|
| 新 change / 补规划 | `openspec-propose`（只做规划，不实现） |
| 实现 | `openspec-apply-change`（同一 change 可续跑） |
| 验证 | `openspec-verify-change`（每轮新开 subagent，不用 fork） |
| 计划修正 | `openspec-update-change`（仅主会话） |
| 归档 | `openspec-archive-change` |

固定流程：

```text
apply → verify →（不达标：回 apply / update-change / 修复）→ archive → git commit
```

1. **apply、verify 都交给 subagent**，subagent 开始前先加载对应 skill。apply 每个 change 允许续跑；verify 每轮新开（不用 fork），只读、只出报告，不改代码/不归档。
2. **verify 报告交回主会话**，由主会话判定和分流：
   - tasks 未完成 → apply subagent 续跑；
   - 计划文件（proposal/specs/design/tasks）有问题 → 主会话走 `openspec-update-change`；要补任务就补完再 apply；
   - 其余（代码、配置、文档、测试等）→ apply subagent 直接修复，不走 `openspec-update-change`。
3. **最多 3 轮**；每轮修完必须重跑 verify。达标 = **无 CRITICAL 且无 Not verified/跳过项**；WARNING、SUGGESTION 只记录，不阻塞。
4. 3 轮仍不达标，或需要用户确认：**停止**，列出问题和选项，不要继续修/归档。

边界：

- `verify` 是 OpenSpec 验证 skill/流程，不是 `openspec verify` CLI 命令；`openspec validate` 才是 CLI 的格式/规范校验。
- `tasks.md` 只写实现、测试、证据；**verify/archive/commit 是外部流程，不写进 tasks checkbox**，放在非勾选的 `Workflow follow-up` 说明里。
- `specs/**` 只写对外可观察的行为契约（行为、错误码、格式、限额、双平台差异）；内部算法/结构/线程模型/取舍写 `design.md`，具体步骤写 `tasks.md`，不要把所有东西都塞进 spec。
- 未 verify 通过不得 archive；archive 后再 commit；commit 前工作树必须干净且证据已入库。

## 4. 文档规则（渐进式）

- 根目录放 `AGENTS.md`、`README.md`、`openspec/`（变更管理）、`preflight/`（验证工程）与 `docs/`（文档）；其余文档一律放 `docs/` 下。
- 每层文档先给 3–10 行摘要，再链接到深层细节；长篇内容放独立文件而不是根目录。
- 新增/重命名文档必须同步 `docs/README.md`；跨文档引用用相对路径。
- 报告必须区分：**已验证（有运行证据）**、**报告文字**、**推算**、**未验证**；不得把未验证写成已验证。
- 用中文写文档，代码标识符/命令保持原文；`preflight/` 下与代码同目录的 README 及生成的英文摘要沿用原语言（历史证据保留）。

## 5. 编码与验证（代码落地后适用）

- 语言/工具链：Rust stable **1.100.1**（代码落地时在仓库根放 `rust-toolchain.toml` 固定；当前尚无该文件）；单二进制目标。
- 平台：Windows 11 x64 + Linux x64；任何平台相关代码必须有另一平台的替代路径/测试（参见 `docs/dual-platform-report.md`）。
- 提交前至少：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`；涉及检索/性能时跑 `preflight/bench` 同一口径。
- 错误码、CLI/MCP 契约必须来自代码常量单一来源，文档与实现有对照测试；不得静默变更已发布契约。
- 不引入 `unsafe`（除非有明确理由、注释与测试）；不新增重量级依赖而不评估二进制体积/许可证/跨平台。
- 性能/内存/索引体积的验收以 `docs/architecture.md` §9.1 与 P0 bench 基线为准；原型 schema 的数字不能当设计 schema 的实测。

## 6. 平台与数据安全

- 只支持 Windows 11 x64 / Linux x64；macOS/移动端/云服务不在范围内。
- 本机数据目录是用户真实数据：验证/测试一律用临时目录；**不得**读写用户 vault、`notes/`、`secrets/`。
- Linux 测试数据目录必须在 ext4；**不要**用 `/mnt/*`（drvfs）做数据目录（inotify/AF_UNIX/POSIX 权限不可靠）。
- 不把 token、密钥、明文、请求体写进日志/报告/提交；不提交真实数据。
- 破坏性命令（删除/移动/格式化/杀进程树）先确认目标路径；不要修改系统全局配置（PATH、git 全局 config、注册表）除非任务明确要求并获用户同意。
- 安装系统级软件/服务（rustup、SQLite、服务注册等）需先说明理由；用户级安装优先。

## 7. 交付

- 报告改动：改了哪些文件、为什么、如何验证、失败/未完成项。
- 提供可复跑命令；给出关键数字与证据路径。
- 不主动 push/发 PR，除非用户明确要求；需要时附 DSH badge（如适用）。
- 结束前自检：文档链接可解析、表格无错列、未改生成证据、未越过写作用域。

## 8. 明确禁止

- 伪造/推算替代实测，或把失败用例标成通过。
- 未经要求修改 `docs/architecture.md` 的契约、删除/改写历史证据。
- 把项目细节抄进根 `AGENTS.md`（应放 `docs/` 并链接）。
- 在验证/测试中使用真实用户数据或把数据目录放到 `/mnt/*`。
- 未经确认执行删除仓库外文件、修改系统配置、强制推送。
- 未加载 `/openspec-propose`（或对应阶段 skill）就凭记忆手写 change 产物、拼 OpenSpec 命令；新 change 不得跳过 propose 直接写 `proposal/specs/design/tasks`。
- 把 `verify` / `archive` / `commit` 写成 `tasks.md` 的 checkbox，或未 verify 通过就 archive；这三者是外部流程，不是 apply 任务。
- 把内部实现、算法、线程模型、测试命令、证据路径塞进 `specs/**`；spec 只写对外可观察的行为契约。
