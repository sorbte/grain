# Proposal

## Why

P1 安全里程碑的退出标准是「审计 fail-closed、双平台」（`docs/architecture.md` §13），验收 22 要求审计轮转中途 kill -9 / 末行半行恢复、链校验只报空洞不丢已 fsync 行、审计不可写时密码读取 fail-closed。但仓库当前没有任何审计实现：`grain-core` 只有 `layout::audit_path()` 与 `protocol::IPC_METHODS` 中的 `audit.tail` 占位（IPC dispatch 对未实现方法统一返回 `E_UNSUPPORTED`），CLI 没有 `audit` 命令，`doctor` 不检查审计，`config.rs` 只有 `audit.maxBytes`/`audit.keepFiles` 两个设置键而没有使用方。

同时 `p1-secrets-agent` 的明文读取（`secret_get`/`secret_resolve`/`vault get`/分享合并 `merge_read`/快照 `snapshot_read`）必须「返回明文前先成功追加审计，追加失败 → `E_IO` 且不返回明文」（§5.7/§6.6/§8.5），它依赖本 change 提供 append + fail-closed API。审计不先落地，secrets 读取路径只能裸奔或各自实现一套不一致的审计。

本 change 只交付审计核心（格式/哈希链/轮转/崩溃修复/只读查询/append API 与 fail-closed 契约），不实现 vault 与 `secret_*`，使 P1 的安全读取路径有一个可依赖、可故障注入、双平台验证的底座。

## What Changes

- **新 capability `audit`（`crates/grain-core/src/audit/`，新模块）**
  - `.grain/audit.jsonl`（轮转 `.1..N`）行格式 v1：`{v:1,ts,channel,entry,op,result,prev_hash,hash}`；`ts` 为 RFC3339 UTC 毫秒；`channel` ∈ `cli|mcp|mcp-agent-<label>|share`；`entry` 为条目/暂存内相对路径（不含明文）；`op` ∈ `read|resolve|merge_read|snapshot_read`；`result` ∈ `ok|denied|error`；`hash = sha256(prev_hash + "\n" + 紧凑 JSON(除 hash 外字段，键按字母序))`；首条 `prev_hash` 为 64 个 `0`；轮转后新段首行承接上一段最后一条 `hash`。
  - **fail-closed append API**：`AuditLog::append_read(...)` / `Engine::append_read_audit(...)`，同步写完整行 + 文件 fsync（Linux 新建文件/轮转后追加目录 fsync）成功后才返回 `Ok`；任何失败返回 `E_IO`（磁盘满 `context.reason=disk_full`，Linux 目录 fsync 失败 `dir_fsync_failed`），不把半行/未持久化行报成成功，不静默丢事件。供 `p1-secrets-agent` 在返回明文前调用；本 change 用测试调用方证明「append 失败 → 明文不返回」，真实 secret 读取在其 change 落地。
  - **轮转**：`audit.maxBytes`（1 MiB–1 GiB，默认 16 MiB）/`audit.keepFiles`（1–20，默认 5）；最旧先改、目标不覆盖保留段、`current` 缺失时下一次 append 新建并承接最后一段哈希、编号空洞容忍、Linux 写完目录 fsync、Windows 明确掉电窗口。
  - **启动末行半行修复**：在发布 `ready` 前打开审计并截断未闭合尾行到最后一个换行 + fsync，记录结构化 `audit.repair` 事件（不吞完整行；完整 JSON 缺换行时补换行而非截断）；无法安全截断（中间行损坏）时保持 fail-closed 并提示人工归档。
  - **损坏与链空洞**：不可解析行/`prev_hash` 不匹配由 `doctor` 报告；读取与校验在损坏段之后继续、只报空洞、不截断已 fsync 行；损坏期间 append 返回 `E_IO`（明文读取 fail-closed），归档损坏段并重启后从存活尾部续链。
  - **只读查询**：`audit tail`（最近 N 条、时间升序、默认 100/上限 1000）与 `audit summary`（`{total,byChannel,byOp,lastAt}`，空日志 `lastAt=null`）；不改写、不轮转、不修复。
  - **非防篡改声明**：文档/CLI help/`audit summary` 人类输出明确「审计不是防篡改日志，同用户进程可改写；哈希链只能发现截断/删除」，JSON 契约不新增篡改证明字段。
- **CLI 契约（修改 `cli-contract`）**：新增只读命令 `grain audit tail [--limit <n>] [--json]`、`grain audit summary [--json]`；`--json` 形状按 §7.7；只读命令不创建用户骨架；退出码按 §7.6（成功 0、非法 limit `E_INVALID` 2、审计不可读/损坏 `E_IO` 3）。
- **IPC**：实现已有占位 `audit.tail`，新增 `audit.summary`（`{since?} → {total,byChannel,byOp,lastAt}`）；CLI 只经 IPC，`protocol::IPC_METHODS` 与契约测试同源更新。
- **local-daemon 契约（修改 `local-daemon`）**：启动在发布 `ready` 前打开并修复审计日志（半行截断 + `audit.repair`），不安全修复不得被静默接受。
- **文档（实现阶段，先改架构再改代码）**：`docs/architecture.md` §4.3（审计打开/修复时机）、§5.7（`audit.repair` 事件载体、tail limit/排序、空洞报告口径）、§7.1/§7.4/§7.7（`audit.summary` IPC 与 CLI 形状）、§10.1（审计轮转恢复行）、§10.3（审计损坏的失败语义）、§11.2 验收 22 验证口径；`docs/README.md` 与验收报告索引；不手改 `preflight/results/` 生成证据。
- **验证**：单测（格式/哈希/链/轮转/tail/summary/fail-closed）、故障注入（append 写/fsync 失败、轮转每一步 kill -9、末行半行、`current` 缺失、编号空洞、Linux 目录 fsync 失败注入）、双平台 e2e（Windows 11 x64 与 Linux x64/ext4；Linux 不得用 `/mnt/*`）、`cargo fmt/clippy/test`。

**不属于本 change / 不做**：vault 实现（`p1-vault-core` 可并行）、`secret_*` MCP/CLI、agent 凭据/解锁限速（`p1-secrets-agent`）、`kb_status`；审计「写操作审计」（§14 R16 仍为后续增强）；防篡改日志/HMAC/密钥链/外部日志转发；P2/P3 功能；不新增 MCP 工具、不改 MCP 2026-07-28 stateless 契约、不改现有错误码表。以上除 vault/secret_* 属于 P1 其他 change 外，其余是明确的 V1 非目标或后续里程碑能力。

**能力归属**：`audit` 是 **V1 范围**内、§13 **P1 安全**里程碑的能力（不是非目标、不是 P0–P4 之外的延期项）；其范围边界严格按 §5.7 与验收 22，不把 vault/`secret_*`/`kb_status` 混入。

## Capabilities

### New Capabilities

- `audit`: 本机明文读取审计：v1 JSONL 行格式、哈希链、fail-closed append API、轮转与崩溃恢复、启动末行半行修复、损坏/链空洞报告、只读查询（tail/summary）与非防篡改声明。

### Modified Capabilities

- `cli-contract`: 新增 `audit tail`/`audit summary` 只读命令的 CLI 契约（选项、JSON 形状、退出码、只读语义）。
- `local-daemon`: 新增「Audit repair before readiness」：发布 `ready` 前打开并修复审计日志（部分尾行截断 + `audit.repair`）；不安全修复保持 fail-closed 并由 `doctor` 报告。

## Impact

- **契约/文档**：`docs/architecture.md` §4.3/§5.7/§7.1/§7.4/§7.7/§10.1/§10.3/§11.2；`docs/README.md`/验收报告索引。对外可见的契约变化仅限：新增 `audit.tail`/`audit.summary` IPC 方法、新增两个 `grain audit` 只读 CLI 命令、`audit.repair` 结构化日志事件；不改变既有错误码、退出码、MCP 工具面或数据格式。**实现顺序**：先在 `docs/architecture.md` 补齐 design.md「Architecture contract updates」列出的措辞，再改代码与测试，不得只改代码。
- **代码**：`crates/grain-core/src/audit/`（新增：格式/链/轮转/恢复/查询）、`config.rs`（`audit_max_bytes()`/`audit_keep_files()` 访问器）、`engine/mod.rs`（持有 `AuditLog`、打开/修复、append API、查询入口）、`engine/read.rs`、`types.rs`（`AuditTail`/`AuditSummary`/`AuditRepairReport` 等）、`protocol.rs`（`audit.summary` 注册与参数）、`grain-server/src/ipc.rs`（dispatch）、`grain-server/src/daemon.rs`（ready 前发 `audit.repair`、失败处理）、`doctor.rs`（审计损坏/链空洞 finding）、`grain-cli/src/{lib.rs,commands/mod.rs,human.rs,output.rs}`、`crates/grain/tests/e2e_acceptance.rs`（验收 22）。
- **数据/存储**：新增 `.grain/audit.jsonl(.1..N)`；不进 git/备份/索引，不参与事实源；§5.1 已把 `audit.jsonl` 列为不可重建；`disk usage` 已有 audit 字节计数。
- **双平台**：Linux 文件 fsync + 目录 fsync（失败 `E_IO`/`dir_fsync_failed`）、数据目录必须 ext4 且不得 `/mnt/*`；Windows `FlushFileBuffers`（`sync_all`），无文档化目录 fsync，只能 best-effort 并在文档保留掉电窗口；文件/目录权限复用 `platform` 的私有权限与 ACL 检查。
- **架构不变量核对**（引用 `docs/architecture.md`）：Markdown 唯一事实源（§1/§5.1：审计不是事实源，`audit.jsonl` 不可重建，不读写 `notes/` 内容）；单 daemon/单 writer（§4.4/§10.4：append 只在 daemon Engine 内串行，CLI 只读经 IPC）；intent 恢复（§6.13/§10.1：审计修复幂等、不引入 intent 状态机，崩溃窗口由启动修复收敛）；索引/侧车可重建（§5.6/§5.10/§6.8：审计不进索引、不进备份/git）；密钥不落日志/索引/备份/git/分享（§8.2/§8.7：审计行只含 channel/相对路径/op/result，不含明文/token/密钥/标题）；MCP 2026-07-28 stateless（§6.14：不新增工具、不变协议）；错误码/限额稳定（§7.5/§7.6/附录 A：复用 `E_IO`/`E_INVALID`/`E_UNSUPPORTED` 与 `audit.maxBytes`/`audit.keepFiles`，不新造错误码）。
- **依赖/并行**：`p1-secrets-agent` 依赖本 change 的 append/fail-closed API（本 change 先交付 API 与契约测试）；`p1-vault-core` 可并行（vault 不调用审计，只有 secrets 读取路径调用）。
- **可验证方式**：验收 22 全量——轮转中途 kill -9、末行半行修复 + `audit.repair`、链校验只报空洞不丢已 fsync 行、审计不可写时 append fail-closed（真实「密码读取 fail-closed」e2e 由 `p1-secrets-agent` 的 `secret_get` 记录，本 change 用测试调用方与契约测试证明 API 语义）。另映射 §11.1「故障注入/双平台/安全性/崩溃掉电」与 `docs/feasibility-report.md` §7 #4（崩溃/掉电矩阵）。**未验证/残余**：Windows 主机掉电时目录项持久性无文档化 API，只能 kill -9 + 故障注入，报告保留掉电窗口（与 §5.11 一致）；真实硬件掉电不自动化。
- **需改架构契约的点（不直接改 docs，实现阶段按 tasks 1.x 先改）**：见 `design.md` →「Architecture contract updates」。要点：`audit.repair` 事件落点（定为 `daemon.log` 结构化事件，因审计行格式不含事件类型）；`audit tail` 的 limit 默认 100/上限 1000 与时间升序；CLI `audit summary` 不暴露 `--since`（IPC 保留可选 `since?`，空日志 `lastAt=null`）；链空洞报告载体（`doctor` findings/`--deep` 明细；`audit tail/summary` 只在扫描范围含损坏时返回 `E_IO`，JSON 形状不变）；`audit tail/summary` 在损坏时按 §10.3 返回 `E_IO` 的判定范围；§10.2「审计不可写 → `/health.state=degraded`」与现有 `mark_degraded`（ready=false、业务写 `E_BUSY`）及磁盘满写 `E_IO` 的语义冲突，本 change 只保证审计 fail-closed，不改变全局 health 状态机；审计打开时机（Engine 初始化时）相对 §4.3 步骤 8 的顺序。
