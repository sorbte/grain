# Proposal

## Why

P0 已收口，但 P1「安全」里程碑中的密码条目与 agent 凭据部分还没有任何 OpenSpec capability：`docs/architecture.md` §5.3 已定义 `secrets/<slug>.md` 外壳 + 密文块、AAD 与 payload v1，§6.6 已定义 agent 凭据、按 label 限速与 `[[secret:title#field]]` 引用解析，§7.2 已列出 `secret_*`/`kb_status` 工具面，但 `openspec/specs/mcp-interface` 仍把工具面锁死在 P0 并要求 `secret_*`/`kb_status` 不得暴露，`openspec/specs/cli-contract` 没有任何 vault/secret 命令。结果是验收 7（vault 全链路）中的读写/引用/审计部分和验收 22（审计 fail-closed）没有可执行的行为契约，也无法与同批 `p1-vault-core`、`p1-audit-core` 划清依赖边界。本 change 只规划 P1 的「密码条目读取面 + agent 凭据门禁 + CLI 命令」，不实现加密与审计核心。

## What Changes

- **新 capability `secrets`（P1 范围）**：`secrets/<slug>.md` 外壳 + 单个 `grain-secret` 密文块；AES-256-GCM + 12 B 随机 nonce + 16 B tag，AAD `main:v1:<vaultId>:<规范化相对路径>`；明文载荷 v1（字段 key 正则、每字段 ≤8 KiB、整载荷 ≤16 KiB、有序非空唯一）；`secret_list/get/set/delete/resolve` 的读取源、分页、错误码、回收站与审计 fail-closed；`[[secret:title#field]]` 引用解析 1–50 条且部分成功；title/path 明文可见范围与「字段只在密文内」边界。
- **MCP 工具面 P0 → P1**：工具面从 P0 的 8 个 `kb_*` 扩展为 8 + `kb_status` + `secret_list/get/set/delete/resolve`（共 14 个，不暴露 `staging_*`）；HTTP `/mcp` 的 `secret_*` 调用要求 `Bearer` + `X-Grain-Agent-Key` 双凭据、每次请求验证、不建立解锁会话；agent 凭据无效/吊销/材料损坏 → 仅 `secret_*` 返回 `E_AUTH`，`kb_*` 不受影响；失败按 label 分桶限速（`vault.agentMaxFailures`/`vault.agentLockSeconds`）；`structuredContent` 形状、分页与错误契约按 §7.2 落地；stdio 无请求头，`secret_*` 只接受人工解锁会话并记 `mcp` 审计通道（这是对 §8.4 的明确化，需先写回架构）。
- **CLI（P1 范围）**：新增 `secret list/get/set/delete` 与 `vault get`；`secret set` 的明文 payload 只从 stdin（`--fields-stdin`）读取、绝不走 argv；明文只写 stdout 并在 stderr 提示终端记录风险；错误码/退出码沿用 §7.5/§7.6（`E_INVALID` 退 2，其余运行错误退 3），不新增错误码或退出码。
- **依赖边界（本 change 不重复实现核心）**：显式依赖 `p1-vault-core` 提供的 vault entry encrypt/decrypt、session 状态、agent 材料验证与按 label 失败限速 API；显式依赖 `p1-audit-core` 提供的 audit append/fail-closed API。本 change 只定义调用方需要的接口契约（trait/错误映射）与测试替身；真实实现接入是后续任务，**不假设未归档的实现存在**。
- **架构契约先行（apply 第一步，本规划不改 docs）**：实现前先更新 `docs/architecture.md` 并同步 `docs/README.md` 索引：
  - §7.1 命令树新增 `secret` 组（`list/get/set/delete`，含 `--limit/--offset/--field/--json/--fields-stdin`），并说明 `vault get` 的选项在 P1 落地（该命令已在架构 CLI 表中）；
  - §7.4 IPC 新增 `vault.set`/`vault.delete`/`vault.resolve`（`vault.list`/`vault.get` 已列出），并给 `vault.get`/`vault.resolve` 增加 `channel: "cli"|"mcp"` 元数据，使 stdio 代理的读取审计归属 `mcp`；
  - §7.2 补 P1 工具面的 agent key 门禁、stdio 授权与 `structuredContent` 落地说明；§8.4 增 stdio secrets 授权行；
  - §5.3/§5.5/§5.7/§6.6/§7.5/附录 A 做一致性核对，发现偏差先改架构再实现。

**不属于本 change / 不做**：

- **非目标（V1 不做）**：GUI、云服务、macOS/移动端、多人协作、向量检索、MCP SSE 长连接、自研 git 协议。
- **P2/P3/P4 能力**：`backup`/`share`/`staging_*`/`sync`；备份与分享的 secrets 解密/重加密/密钥轮换（§6.8/§6.9，属于 P2/P3）；`staging_*` 工具面（P3）；性能调优与 bench 锁定（P4）。
- **P0 核心**：vault 生命周期（`init/unlock/lock/passwd/agent create/list/revoke`、argon2/wrap/恢复码/keyring）、审计轮转/哈希链、authority/intent/trash 状态机、对象存储与索引重建——分别属于 `p1-vault-core`、`p1-audit-core` 与已归档的 P0 实现，本 change 不重写。
- **契约不变**：不新增错误码/退出码，不改变 P0 错误结构、MCP 2026-07-28 stateless 规则、请求体/正文限额、笔记与检索行为；不触碰 P0 未闭环项（Windows 跨会话/RDP、50k 冷重建、24 h soak、Linux 二进制体积、operator 私有语料）。

## Capabilities

### New Capabilities

- `secrets`: 密码条目文件外壳与密文块格式、AES-256-GCM/AAD、明文载荷 v1 与限额、权威对象读取与完整性、无需解锁的列表、写入/覆盖/删除与回收站、`secret_resolve` 引用解析、明文返回前的审计 fail-closed、明文可见范围，以及 Windows/Linux 的权限与数据目录行为。

### Modified Capabilities

- `mcp-interface`: 「P0 tool surface」完整改写为 P1 14 工具面（8 个 `kb_*` + `kb_status` + 5 个 `secret_*`，不暴露 `staging_*`）；另新增 agent key 双凭据门禁、按 label 失败限速、stdio secrets 授权三条 requirement。
- `cli-contract`: 新增 `secret` 读取（list/get 与 `vault get`）、`secret set/delete` 变更、以及错误/输出纪律共四组 requirement（明文只 stdout、stdin payload、审计前置、错误码/退出码稳定）。

`note-store` 不新增 delta：secrets 的写入/读取复用 note-store 已定义的原子写、intent、权威对象读取语义，P0 笔记行为不变；secrets 特有的读取源、AAD 与明文边界由新 `secrets` capability 规定。

## Impact

### 契约/文档

- `docs/architecture.md`：§7.1（新增 `secret` 命令组与 `vault get` 选项）、§7.4（新增 `vault.set/vault.delete/vault.resolve` 与读取 `channel` 元数据）、§7.2 与 §8.4（P1 工具面/agent 门禁/stdio 授权明确化）、§5.3/§5.5/§5.7/§6.6/§7.5/附录 A 一致性核对；`docs/README.md` 索引同步。实现前先改文档，不允许只改代码。
- `openspec/specs/mcp-interface`、`openspec/specs/cli-contract` 由本 change 归档后更新；`openspec/specs/note-store` 不变。

### 代码

- `crates/grain-core`：新增 `secrets` 模块（外壳/密文块序列化、payload 校验、AAD/路径规范化、title→path 映射、列表/读取/写入/删除/解析服务）与依赖接口契约（trait + fake）；扩展 engine 的写入/删除/恢复路径支持 `domain=secrets`（不补 Tantivy/`notes_scan`）。
- `crates/grain-server`：`mcp.rs` 工具注册与 dispatch（14 工具、`structuredContent`、参数校验）、HTTP 层 `X-Grain-Agent-Key` 提取与按请求凭据上下文、`ipc.rs` 的 `vault.*` 读写方法与 `channel` 元数据、审计通道选择。
- `crates/grain-cli`：`Command` 树新增 `secret` 组与 `vault get`，stdin payload、stdout/stderr 纪律、错误/退出码映射。
- `preflight/mcp-e2e` 与 `crates/grain/tests/e2e_acceptance.rs`：P1 工具面、agent gating、stdio 授权的新断言。
- 不新增密码学实现；如需要 `base64`/`zeroize` 等类型，优先复用 `p1-vault-core` 在 workspace 中统一的版本，不引入新的加密原语依赖。

### 依赖与并行开发

- 依赖 `p1-vault-core`：entry encrypt/decrypt（DEK、nonce/tag、AAD）、vault 存在性/锁定状态、人工会话、agent 材料验证与失败限速。
- 依赖 `p1-audit-core`：audit append/fail-closed、通道/操作枚举、轮转与哈希链。
- 两个 change 未归档前：本 change 只能完成契约、格式、fake 驱动的单测/集成测试与 MCP/CLI 面；真实集成 e2e 保持未勾选并记录 blocked 原因，不假设未合并的 API。并行写作用域：`p1-vault-core` 拥有 vault 生命周期与 `vault init/unlock/lock/passwd/agent *`；本 change 拥有 secrets 模块与 `vault.list/get/set/delete/resolve` 读取/写入面；共享文件（`ipc.rs`、`lib.rs`）由实现阶段串行协调。

### 双平台

- **共同行为**：同一加密/格式/错误契约；Windows DACL 仅当前用户、Linux `0700/0600`；原子替换与目录 fsync 沿用 §5.11（Linux rename 后 fsync 父目录，Windows 无文档化目录 fsync，掉电窗口不承诺）；agent 材料在两平台都位于数据目录之外（Windows `%LOCALAPPDATA%\Grain\vault-agents\<key>`，Linux `$XDG_STATE_HOME/grain/vault-agents/<key>`）。
- **Linux**：测试/验证数据目录必须在 ext4，**不得**用 `/mnt/*`（drvfs）；权限过宽 → `E_IO`。
- **Windows**：长路径 `\\?\` 规范化和 ACL 复核沿用 §8.3；打开句柄下的替换失败返回可操作 `E_IO` 而不是 panic。
- 双平台各自跑 `cargo test` + MCP HTTP/stdio e2e + CLI 契约测试；不把 WSL2 结果当原生 Linux 证据。

### 架构不变量

- **Markdown/条目文件是事实源，权威库与对象不可重建而索引可重建**（§5.3/§5.4/§5.5）：secrets 条目密文块文件与笔记同属权威范围；本 change 不新增可重建的旁路事实源，不把明文写入磁盘。
- **单 daemon、单 writer 串行；写入先落 intent**（§5.4/§6.13）：secret_set/delete 复用同一 intent/authority/trash 路径，崩溃按状态机收敛。
- **密钥不落日志/索引/备份/git/分享**（§8.2/§8.7）：明文只经文档化读面返回，审计 fail-closed；secrets 不进索引。
- **MCP 仅 2026-07-28 stateless**（§7.2/§8.4）：agent key 不建立 session、每次验证、可即时吊销。
- **错误码/退出码/限额/数据格式是稳定契约**（§7.5/§7.6/附录 A）：本 change 不新增错误码/退出码；CLI/IPC/MCP 同源常量。
- **双平台硬约束**（§1.5/§8.3/§11.1）：上述平台差异全部纳入验收任务。

### 可验证方式

- 映射 `docs/architecture.md` §11.2：**验收 7 的读写/引用/审计部分**（初始化/解锁由 `p1-vault-core` 覆盖；改密/恢复码后继续可读、换机式迁移后 AAD 仍可解）、**验收 22 的审计 fail-closed 部分**（轮转/末行半行由 `p1-audit-core` 覆盖）；§11.1 的「安全性」层（AAD 换路径/换 vault 失败、agent 吊销与限速、审计 fail-closed）与「协议一致性」层（14 工具、stdio）。
- 映射 `docs/feasibility-report.md` §7：**#2 MCP e2e（HTTP+stdio）**、**#6 权威库灾难重建后 `secret_get` 可读**（作为集成依赖，不替代 P2 验收 25）、**#12 argon2 峰值 RSS**（由 vault-core 覆盖，本 change 只消费结果）。
- 属于**未验证/待集成**：真实 vault/audit 实现接入前，agent 限速、真实加解密、审计轮转与 fail-closed 只在 fake 契约层验证，任务中显式保留，不标为通过。
- 证据根计划：`preflight/results/p1-secrets-agent/`（不手改历史 `preflight/results/p0-*`）。
