# OpenSpec 执行流程（项目约束）

本文件展开 [AGENTS.md](../AGENTS.md) §3.1 的强制流程，说明 apply / verify / update-change / archive 各阶段的职责、主会话分流判定与常见误用。执行步骤以对应 skill 为准，本文件只写项目级规则与判定口径；与 `AGENTS.md` 冲突时以 `AGENTS.md` 为准。

固定顺序：`apply → verify →（不达标：回 apply / update-change / 修复）→ archive → git commit`，最多 3 轮。

## 1. 适用范围

功能/契约变更必须走本流程。新 change 的规划产物（`proposal.md` / `specs/**` / `design.md` / `tasks.md`）必须由 `openspec-propose` 生成，禁止凭记忆手写；`openspec/config.yaml` 的 context / rules / operations 是额外约束，不得绕过。

## 2. 阶段与 skill

| 阶段 | skill | 职责 | 不做 |
|---|---|---|---|
| 新 change / 补规划 | `openspec-propose` | 生成全部规划产物 | 不实现代码 |
| 实现 | `openspec-apply-change` | 按 `tasks.md` 实现、测试、留证据 | 不归档 |
| 验证 | `openspec-verify-change` | 只读检查、出报告 | 不改代码、不归档 |
| 计划修正 | `openspec-update-change` | 只由主会话修改规划产物 | 不实现代码 |
| 归档 | `openspec-archive-change` | 归档已通过验证的 change | 不替代 verify |

## 3. apply

- 开始前先加载 `openspec-apply-change`。
- 并行时写作用域必须互斥：同一文件同一时刻只能有一个写入者；冲突的任务串行。
- 多个执行者参与时，改动路径、hash 与验证结果由主会话汇总后再交 verify。
- 结果区分已验证/未验证；失败或未覆盖路径如实记录。

## 4. verify

- 每轮新开 subagent（不用 fork），只读；只出报告，不改代码/不归档。
- 报告交回主会话，至少列出：CRITICAL / WARNING / SUGGESTION 问题、Not verified/跳过项、tasks 完成情况。
- 达标 = 无 CRITICAL 且无 Not verified/跳过项；WARNING、SUGGESTION 只记录，不阻塞。

## 5. 主会话分流

| verify 报告结论 | 处理 |
|---|---|
| tasks 未完成 | apply 续跑 |
| 计划文件（proposal/specs/design/tasks）有问题 | 主会话走 `openspec-update-change`；补任务后再 apply |
| 其余（代码、配置、文档、测试等） | apply 直接修复，不走 `openspec-update-change` |
| 需要用户确认 / 3 轮仍不达标 | 停止，列出问题和选项，不继续修/归档 |

## 6. 轮次与停止条件

- 最多 3 轮；每轮修完必须重跑 verify。
- 3 轮仍不达标，或需要用户确认：停止，列出问题和选项，不要继续修/归档。

## 7. archive 与 commit

- verify 通过是 archive 的前置条件；未通过不得 archive。
- archive 后再 commit；commit 前工作树必须干净且证据已入库。
- `verify` / `archive` / `commit` 是外部流程，不写进 `tasks.md` 的 checkbox，放在非勾选的 `Workflow follow-up` 说明里。

## 8. 边界与常见误用

- `verify` 指 `openspec-verify-change` skill/流程，不是 `openspec verify` CLI 命令；CLI 的格式/规范校验是 `openspec validate`。
- 不凭记忆手写 change 产物或拼 OpenSpec 命令；每个阶段先加载对应 skill。
- `specs/**` 只写对外可观察的行为契约（行为、错误码、格式、限额、双平台差异）；内部算法/结构/线程模型/取舍写 `design.md`，具体步骤写 `tasks.md`。
- `tasks.md` 只写实现、测试、证据；不要把 verify/archive/commit 写成任务。
- 仓库产物不得包含本地专属信息（见 `AGENTS.md` §3）。
- 失败、跳过、未验证项如实保留，不勾选为完成。

## 9. 与其他约束的关系

- [AGENTS.md](../AGENTS.md)：强制规则与优先级，冲突时以它为准。
- [openspec/config.yaml](../openspec/config.yaml)：context / rules / operations 的额外约束。
- 各 `openspec-*` skill：具体执行步骤；本文件不重复其操作细节。
- 设计契约以 [architecture.md](architecture.md) 为准。

## 10. 维护

本文件是流程说明，不是设计事实源。修改流程时先改 `AGENTS.md` §3.1，再同步本文件，并确认 [docs/README.md](README.md) 的索引仍准确。
