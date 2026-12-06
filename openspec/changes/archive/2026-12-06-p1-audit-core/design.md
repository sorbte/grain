# Design

## Context

事实源与约束：

- `docs/architecture.md` §5.7（审计行格式 v1、哈希链、轮转顺序、启动末行半行修复、只读命令、非防篡改）、§5.13（控制文件/行版本规则，audit 行 v1、不兼容版本拒绝写入）、§6.6（返回明文前写审计，fail-closed）、§8.5（审计摘要）、§10.1（轮转崩溃恢复行）、§10.3（审计损坏 → 密码读取 fail-closed、`audit tail` 报错、人工归档后继续）、§11.2 验收 22、§13 P1 安全退出标准。
- `docs/feasibility-report.md` P1-04（轮转改名顺序，归档/覆盖风险）、§6.10（同用户恶意进程可改写，审计非防篡改）、§7 #4（崩溃/掉电矩阵需 kill -9 注入审计轮转+末行半行）。
- 代码现状（只读调研）：`grain-core/src/layout.rs` 已有 `DataDir::audit_path()` 与毫秒 RFC3339 的 `now_rfc3339()`；`config.rs` 已注册 `audit.maxBytes`/`audit.keepFiles`（默认 16 MiB/5、范围 1 MiB–1 GiB/1–20）但**没有**访问器；`protocol.rs::IPC_METHODS` 已有未实现的 `audit.tail` 占位（dispatch 落到 `E_UNSUPPORTED`），没有 `audit.summary`；`engine/read.rs` 的 `disk_usage` 已把 `audit.jsonl*` 字节计入 `audit`；`platform` 已有 `fsync_dir`、`atomic_write`、`replace_with_retry`、`remove_file_retry` 与 Linux `fail_next_dir_fsync` 注入；`Engine::emit_log_line` + `watch::log_event` 提供 `daemon.log` 结构化事件通道；`grain-server/src/daemon.rs` 的启动路径是 `Engine::open_with_settings` → 安装 event sink → writer → `run_recovery` → 绑定监听 → `daemon.json` → `ready`。
- 约束与不变量：单 daemon/单 writer；审计只在 daemon 内追加，CLI 只读；审计不可重建、不进 git/备份/索引；不上报未验证；测试只用临时数据目录，Linux 数据目录必须 ext4、不得 `/mnt/*`；Windows 无文档化目录 fsync。
- 依赖：`p1-secrets-agent` 需要本 change 的 append/fail-closed API；`p1-vault-core` 可并行（vault 不调用审计）。

## Goals / Non-Goals

**Goals:**

- 用可复用的 core 模块交付审计 v1 格式、哈希链、fail-closed append API、轮转、启动修复、损坏报告与只读查询，满足验收 22 的可执行验证。
- 让 `p1-secrets-agent` 只依赖一个稳定的 append 契约（成功=已持久化，失败=`E_IO` 且调用方不得返回明文），不需要自己实现格式/轮转/修复。
- 轮转与崩溃恢复在 Windows/Linux 都有明确、可注入、可回归的失败语义；不把「进程崩溃一致」写成「掉电强一致」。
- 只新增最小对外契约：两个只读 CLI 命令、`audit.tail` 实现 + `audit.summary` IPC、`audit.repair` 结构化日志事件；不改 MCP 工具面与既有错误码。

**Non-Goals:**

- 不实现 vault、`secret_*` MCP/CLI、agent 凭据、`kb_status`（属于 `p1-vault-core`/`p1-secrets-agent` 或后续）。
- 不做写操作审计（§14 R16）、不做防篡改日志/HMAC/密钥链、不做审计加密、不做外部日志转发、不做天数保留（只有大小轮转）。
- 不做异步/批量审计（会破坏 fail-closed 的「返回明文前已持久化」语义）。
- 不新增 MCP 工具，不改 MCP 2026-07-28 stateless、不改既有错误码表与限额表。
- 不改变 daemon 全局 ready/degraded 状态机来处理审计不可写（见 Risks：§10.2 与现有状态机冲突，留待架构澄清）。

## Decisions

### D1. 模块归属与 API：core 内的 `AuditLog`，Engine 持有，p1-secrets-agent 通过 Engine 调用

新增 `grain-core/src/audit/`（`mod.rs` 主体；可按体量拆 `rotate.rs`/`read.rs`，测试放 `#[cfg(test)]` 或同 crate tests）。对外最小 API：

```rust
pub struct AuditLog { /* path, settings, RwLock<AuditInner> */ }

pub enum AuditChannel { Cli, Mcp, Agent(String), Share }
pub enum AuditOp { Read, Resolve, MergeRead, SnapshotRead }
pub enum AuditResult { Ok, Denied, Error }

impl AuditLog {
    /// 打开 + 扫描 + 修复尾行；返回修复报告与 fail-closed 原因（不返回明文）。
    pub fn open(data_dir: &DataDir, settings: &Settings) -> Result<AuditOpen>;
    /// 唯一的追加入口：完整行 + 文件 fsync 成功才返回 Ok；失败 E_IO。
    /// 调用方 MUST 在返回明文前调用，且失败时 MUST NOT 返回明文。
    pub fn append_read(&self, channel: AuditChannel, entry: &str,
                       op: AuditOp, result: AuditResult) -> Result<()>;
    pub fn tail(&self, limit: usize) -> Result<AuditTail>;
    pub fn summary(&self, since: Option<&str>) -> Result<AuditSummary>;
    /// doctor 用：全量扫描，返回空洞明细；不改写数据。
    pub fn verify(&self) -> Result<AuditChainReport>;
}
```

Engine 侧：`Engine::open_with_settings` 内调用 `AuditLog::open`，在 `EngineState` 记录：审计修复报告（供 daemon 在 ready 前发事件）、审计 fail-closed 原因（供 `append`/查询/doctor 快速失败）。Engine 暴露 `append_read_audit(...)`、`audit_tail(limit)`、`audit_summary(since)`、`audit_verify()`、`audit_status()` 与 `announce_audit_repair()`（由 daemon 安装 event sink 后、发布 ready 前调用；把 `audit.repair` 事件写进 `daemon.log`）。`p1-secrets-agent` 的调用点（其 change 实现）：`secret_get`（`cli`/`mcp`/`mcp-agent-<label>`）、`secret_resolve` 逐条、`vault get`（`cli`）、分享合并 `merge_read`/快照 `snapshot_read`（`share`）；本 change 只交付 API 与契约测试（测试调用方断言 append 失败 → 不返回明文），不接线真实 secret 读取。

替代方案：在 `grain-server` 里直接写文件（否决：绕过 core 单写者/格式单一来源，且 p1-secrets-agent 的读取路径在 core/daemon，拿不到 server 类型）；把审计放在 CLI（否决：无法在同一进程内保证「先审计后返回明文」）。

### D2. 行格式与哈希的规范化

- 行序列化：`serde_json::Map<String, Value>`（默认 BTreeMap 背衬）写入除 `hash` 外的字段并 `to_string()`，得到键按字母序的紧凑 JSON；`hash = hex(sha256(prev_hash_bytes + b"\n" + json_bytes))`，`prev_hash` 以 64 个小写十六进制字符写入哈希输入。复用工作区已有 `sha2 = "0.10"` 与 `hex`，不新增依赖。
- `ts = layout::now_rfc3339()`（已是毫秒、UTC、`Z` 结尾）；`entry` 只写规范化相对路径（`notes/...`/`secrets/...`/`shares/staging/...`），不写 title/字段/正文；`mcp-agent-<label>` 的 label 为 slug（本就不是敏感明文）。
- 只写 `v:1`；读取时 `v != 1` 的行按 damage 处理（不解析、不计数），未来版本需要显式升级而不是静默接受（对应 §5.13「不兼容版本拒绝写入」）。
- 存储属性：审计文件不加密、没有 AAD/密钥（只有完整性哈希，且已声明不防篡改）；没有历史数据迁移——本 change 首次引入该文件，缺失即视为空链；限额来自附录 A（`audit.maxBytes` 1 MiB–1 GiB 默认 16 MiB，`audit.keepFiles` 1–20 默认 5）；损坏处理见 D5/D6。

### D3. 追加路径：先持久化，再返回成功；失败即 fail-closed

`append_read` 在 `RwLock` 写锁内执行：

1. 若审计已处于 fail-closed 状态（启动修复失败/上次写失败未恢复），直接返回 `E_IO`，不尝试写。
2. 若 `current` 文件缺失（轮转中途崩溃/首次），按 D4 的新建规则创建并确定 `last_hash`（新文件首行 `prev_hash` 承接最后存活段最后一条 `hash`；全新目录为 64 个 `0`）。
3. 若 `current_len > 0 && current_len + line_len > audit.maxBytes`，先执行 D4 轮转（轮转成功后写入新 current）。
4. 以 append 打开 current，单次 `write_all(line + b"\n")`，然后 `File::sync_all()`（Windows `FlushFileBuffers` 语义）；若本次 append 新建了文件（首次 append 或轮转后），Linux 还要 `platform::fsync_dir(.grain/)` 并把失败折算为 `E_IO`/`dir_fsync_failed`；Windows 目录持久化 best-effort（`platform` 现有语义），文档保留掉电窗口。
5. 成功后更新内存 `last_hash`/`current_len` 并返回 `Ok(())`。

失败处理：记录写入前长度，写/同步失败时尝试 `set_len(prev_len)` + `sync_all` 回滚半行；回滚成功则保留健康状态并返回 `E_IO`；回滚失败或同步状态不确定则把审计置 fail-closed（后续 append 一律 `E_IO`，直到重启扫描修复/人工归档），返回 `E_IO`。ENOSPC 映射 `E_IO` + `context.reason=disk_full`（架构已定义）；Linux 目录 fsync 失败映射 `dir_fsync_failed`（架构已定义）；其余 `E_IO` 附可操作消息，不新造错误码。绝不在未持久化时返回 Ok，也绝不静默跳过事件。

### D4. 轮转：最旧先改、目标不覆盖、可恢复

参数：`audit.maxBytes`/`audit.keepFiles`（新增 `Settings::audit_max_bytes()`/`audit_keep_files()`，沿用 `daemon_log_*` 访问器风格）。语义：保留最多 `keepFiles` 个轮转段（`.1` 最新 … `.keepFiles` 最旧），current 不计入；触发条件是「写入该行会让 current 超过 `audit.maxBytes`」（`maxBytes` 是软阈值：无法安全轮转时允许 current 超出并在 doctor 报警，绝不以丢行为代价）。

轮转步骤（持有 append 写锁，单 writer 下无外部竞争）：

1. 关闭/暂存 current 句柄；删除 ordinal > `keepFiles` 的陈旧段（配置缩小/历史残留）。
2. 淘汰最旧段：删除 `.keepFiles`（若存在）。
3. 从 `i = keepFiles-1` 递减到 `1`：若 `.i` 存在，先断言目标 `.i+1` 不存在（不覆盖）；`rename(.i → .i+1)`。源不存在视为崩溃残留，跳过（保留编号空洞）。
4. `rename(current → .1)`（目标 `.1` 已在上一步被腾空）。
5. `create_new` 新建空 current（权限受限）。
6. Linux：`fsync_dir(.grain/)`；失败返回 `E_IO`/`dir_fsync_failed`（不返回明文，调用方可重试；重试前状态由下一步的恢复分类收敛）。Windows：best-effort，不报告为持久化。

不被覆盖的保证：单 writer + 目标存在性检查后 rename；Windows 的 `std::fs::rename` 会替换已存在目标，所以检查是必须的。同用户恶意进程可以抢跑，但威胁模型已声明不防御同用户恶意进程（§8.1），审计也不是防篡改日志。

崩溃恢复分类（启动扫描或下一次 append 时，按编号从大到小检查现有段）：

- current 缺失 → 步骤 3–4 已发生或全新目录：新建 current，`prev_hash` 取「最后存活段」最后一条 `hash`（current 不存在时按 `.1`、`.2`… 顺序找最新的非空段；都没有则 64 个 `0`）。不重放轮转，编号空洞按容忍处理。
- current 存在且不需要轮转 → 直接追加（最安全，优先不碰旧段）。
- current 存在且需要轮转，但编号出现「某个 `.m` 缺失而 `.m+1` 存在」→ 判定为上次轮转的中断点：`.m+1..` 已移位、`.1..m-1` 尚未移位；从 `i = m-1` 继续递减移位，再 `current → .1`、新建 current（与 D4 主流程共用函数）。
- 无法安全分类（多个空洞、来源/目标同时存在且不构成已移位后缀等）→ **不删除任何文件**：本次 append 允许写 current（临时超过 `maxBytes`），`doctor` 报 `audit.rotation_anomaly`；运维归档/人工处理后重启恢复常规轮转。

失败矩阵（与 §10.1 的「审计轮转中途」行一致）：

| 崩溃点 | 磁盘状态 | 恢复动作 | 用户可见 |
|---|---|---|---|
| 轮转前/第 2 步淘汰前 | 旧全套 + current | 下次 append 正常重试轮转 | 无 |
| 删除最旧段后、rename 之间 | 出现一个编号空洞 + current 完整 | 按中断点继续移位/追加；链校验报空洞（非损坏） | 无 corruption finding；`--deep` 明细可列空洞；数据不丢 |
| `current → .1` 后、新建 current 前 | current 缺失，`.1` 有完整数据 | 下次 append 新建 current 并承接 `.1` 末哈希 | 无 |
| 新建 current 后、写入前 | 空 current + `.1` | 正常追加，`prev_hash` 承接 `.1` 末哈希 | 无 |
| 目录 fsync 失败 | 轮转可能已生效 | 本次 append 返回 `E_IO`，下一次 append 按编号状态恢复 | 本次明文读取被拒绝（fail-closed） |

### D5. 启动修复：只截断尾行，完整行不丢，事件写 `daemon.log`

`AuditLog::open` 在 Engine 初始化时运行（早于 `recovery.run`；见「Architecture contract updates」#7 的顺序澄清），打开 `current` 并全量扫描（current ≤ `maxBytes`，默认 16 MiB；配置到 1 GiB 时按流式逐行扫描，不一次性读入）：

1. 按 `\n` 切行；完整行逐条解析、校验必填字段与 `v:1`、校验 `prev_hash` 链（含与上一段末哈希的衔接）。
2. 尾部无换行时：若尾片段能解析为完整 v1 记录且链衔接正确 → 补写 `\n` 并 `sync_all`（保留完整记录，不算修复）；否则视为半行 → 截断到最后一个 `\n`（整文件无换行则截到 0），`sync_all`，记录 `AuditRepairReport { truncated_bytes, segment, reason: PartialTail }`。
3. 任何完整行无法解析/链不匹配 → **不改动数据**：审计进入 fail-closed 状态，`AuditOpen.damage` 记录 `{segment,line,reason}`；`append_read` 返回 `E_IO`，`audit tail/summary` 返回 `E_IO`，`doctor` 给出「归档损坏段后 `grain daemon restart`」的可操作指引。这实现 §5.7「无法安全截断（中间行损坏）时保持 fail-closed 并提示人工归档」。
4. 修复幂等：修复后文件以换行结尾，第二次启动不产生新事件；`audit.repair` 每次启动最多一条。

`audit.repair` 事件不写入 `audit.jsonl`（v1 行格式只描述读取事件、无事件类型字段），而是写 `daemon.log` 结构化事件：`{"v":1,"ts":...,"event":"audit.repair","segment":"audit.jsonl","truncatedBytes":N,"reason":"partial_tail"}`，经 `Engine::emit_log_line` → daemon `Logger::event_line`（与 `watch::log_event` 同一通道，自动脱敏/轮转）。daemon 在安装 event sink 后、发布 ready 前调用 `engine.announce_audit_repair()`；`audit.repair` 事件丢失（daemon.log 轮转/写失败）不影响修复本身，验收测试在启动后立即读取。

### D6. 读取、校验与「只报空洞」

- 段顺序：现有 `audit.jsonl.N` 按 N 降序（最旧）→ `audit.jsonl.1` → current（最新）；编号空洞只影响顺序位置，不影响可读性。
- 逐行解析；hole 类型：`unparseable_line`、`prev_hash_mismatch`、`unknown_version`（均为 damage）；`missing_ordinal`/`chain_start_unverified`（最旧段首行 `prev_hash` 引用了已被淘汰的段，属正常轮转，仅信息）。
- `verify()`（doctor/测试用）：全量扫描全部段，返回 `AuditChainReport { records, holes, damage }`；遇到 damage 后**继续读后续行**（证明「损坏段之后的行仍可读」），不截断/不改写/不删除任何字节。
- `tail(limit)`：从最新段向前读，累计到 `limit` 条或段耗尽；只对**扫到的范围**做链校验：范围内有 damage → 返回 `E_IO`（避免把损坏日志当完整结果）；范围外的旧损坏不影响本次 tail（对应「归档损坏段后继续」与「损坏段之后仍可读」的语义边界）。`summary(since)`：聚合全部段的可解析记录（提供 `since` 时只统计 `ts >= since` 的记录，非法 RFC3339 → `E_INVALID`）；有 damage → `E_IO`；`lastAt` 取最后一条可解析记录的时间，空/全部不可读时为 null。查询在 `RwLock` 读锁内进行，不参与轮转/修复。
- 只读命令不得创建用户骨架（`notes/`/`secrets/`）；与 §4.6 一致，`audit tail/summary` 可以启动 daemon 从而创建 `.grain/` 运行期目录。

### D7. Doctor 集成

- 普通 `doctor check`：报告 `EngineState` 里缓存的审计状态（启动修复失败/写失败置 fail-closed 时给 finding；修复成功不算问题），finding 形如 `{code:"audit.damaged", message:"...", details:{segment,line,reason,repair:"归档 .grain/audit.jsonl* 中损坏段后重启 daemon"}}`；doctor 仍只读、退出码仍按「发现问题退 3」。
- `doctor check --deep`：调用 `engine.audit_verify()` 全量扫描，逐 hole 产生 `audit.corrupt_line`/`audit.chain_gap`/`audit.rotation_anomaly` finding（details 带段名/行号/原因），不自动修复、不删除数据。
- 编号空洞/正常轮转的 chain-start 未验证不产生 finding；只有「链不匹配/不可解析/无法分类的轮转状态」才报。这样验收 22 的「链校验只报空洞」不会把正常轮转当成损坏。

### D8. IPC 与 CLI

- `protocol.rs`：`IPC_METHODS` 增 `audit.summary`（`audit.tail` 已存在）；新增 `AuditTailParams { limit: Option<usize> }`、`AuditSummaryParams { since: Option<String> }` 与结果类型（`AuditTail { lines: Vec<AuditLine> }`，`AuditLine { ts, channel, entry, op, result }`，`AuditSummary { total, by_channel, by_op, last_at }`，serde `camelCase` 对齐 §7.7）。
- `grain-server/src/ipc.rs` dispatch：`audit.tail` → `engine.audit_tail(limit)`；`audit.summary` → `engine.audit_summary(since)`（`since` 非法 RFC3339 → `E_INVALID`）。仍走 `read()` + `spawn_blocking`，不阻塞 async 运行时。
- CLI（`grain-cli/src/lib.rs` clap）：`Command::Audit` + `AuditSub::{Tail{limit}, Summary}`，`--json` 按现有只读命令模式；`human::json_mode`/`is_search` 等判定扩展；`commands/mod.rs` 增加 `M_AUDIT_TAIL`/`M_AUDIT_SUMMARY` 常量并加入契约测试 `ALL_METHODS`（断言都注册在 `IPC_METHODS`）；`human.rs` 增加人类可读输出，`audit summary` 结尾固定输出「审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除」。
- 退出码：非法 limit 由 daemon/客户端校验 → `E_INVALID` exit 2；审计不可读/损坏 → `E_IO` exit 3；成败输出按 §7.7（`--json` 成功一个对象、失败 stdout 为空）。CLI `audit summary` 不暴露 `--since`（聚合全部保留段）；IPC 的 `since?` 保留并测试（未来 CLI 可加，不属本 change）。

### D9. 非防篡改声明

`grain audit summary` 人类输出、`grain audit --help`/`audit summary --help` 的 long help、`grain-core/src/manual.rs`（`skill`/`kb_man` 同源手册）与 `docs/architecture.md` §5.7 都写明「审计不是防篡改日志；同用户进程可改写；哈希链只能发现截断/删除」。JSON 契约不新增任何「完整性/防篡改」字段，避免把哈希链包装成安全证明。

### D10. 并发与生命周期

- `AuditLog` 内部 `parking_lot::RwLock<AuditInner>`：append 取写锁；tail/summary/verify 取读锁（并发查询不互斥；append 与查询互斥，避免读到半行）。修复只在 `open`（启动）做一次。
- 单 writer：daemon 的 Engine 唯一；CLI 通过 IPC；离线/bench 的 Engine 不写审计也不读 secret。`AuditLog` 不参与 intent/写锁/维护门（失败语义独立），不会让审计故障阻塞 notes 写入。
- 关闭：每次 append 已 fsync，无需 Drop flush；`daemon stop` 不写审计额外事件。

### D11. 性能口径

审计没有 §9.1 的预算条目。成本模型：每条追加 = 一次小 JSON 序列化（~数百字节）+ 一次 `write` + 一次文件 fsync；仅在用户触发的明文 secret 读取路径（低频），不做批量/异步。验收不做性能门槛，只做信息性测量：在验证报告中记录「单次 append p95（Windows/Linux）」与「默认配置下审计目录最大占用 ≈ 16 MiB × (keepFiles+1)」，标注为**信息性、未进入 §9.1**。测量方法：e2e harness 用同一临时目录多次 append 并计时（不含调用方解密），每平台 ≥30 样本取 p95，保留原始样本；基线来源为本 change 首次记录，不引用 P0 bench 数字。❌ 未验证（不得写成已通过/预算）：append p95、`audit.maxBytes=1 GiB` 时 tail/summary 全量扫描延迟、默认配置 96 MiB 占用（16 MiB × (5+1) 为算术推算，未实测）；实现后由 tasks 6.1/6.2 记录。

## Failure modes and recovery

- **事务模型**：审计 append 不是多语句事务，不需要 intent（§6.13 的 intent 只覆盖文件/权威/索引写入）；一次成功 append = 完整行已 fsync。崩溃最多留下未闭合尾行，由启动修复截断并记录 `audit.repair`（D5）。
- **崩溃点与恢复**：

| 崩溃点 | 磁盘状态 | 恢复动作 | 用户可见 |
|---|---|---|---|
| append 写了一半 | current 末尾半行 | 启动修复截断尾行，保留完整行并续链 | `audit.repair` 事件；无明文泄露 |
| append 已 fsync、返回前崩溃 | 多一条完整记录 | 不特殊处理（宁可多记不可漏记） | 调用方重试会再多一条记录（over-audit，允许） |
| 轮转任一步崩溃 | 见 D4 失败矩阵 | 按编号空洞/链衔接分类续做；无法分类时保留文件并 `doctor` 报警 | 重启后 `audit tail` 可读；空洞只报告不丢行 |
| 启动修复中崩溃 | 截断可能已生效/未生效 | 下次启动重新扫描，截断幂等 | 最多重复一次扫描，不重复 `audit.repair` 事件 |
| 修复后文件 fsync 失败 | 尾行可能未持久化 | 置 fail-closed，`doctor` 指引；下次启动重试修复 | 明文读取 `E_IO`（fail-closed） |
| 审计不可打开/权限错误 | 无变化 | Engine 仍启动，审计 fail-closed；notes/search 可用 | secrets 读取 `E_IO`；`doctor` 指引 |
| 磁盘满 | 无变化（写失败） | append `E_IO`/`disk_full` | 本次明文读取被拒绝 |
| 掉电（Linux） | 文件+目录 fsync 降低窗口，不消除 | 启动修复 + 恢复分类 | 不承诺零丢失，报告如实 |
| 掉电（Windows） | 无目录 fsync，窗口更大 | 启动修复 + 恢复分类 | 与 §5.11/R21 一致的残余风险 |

- **幂等重试**：审计 append 的重试会产生额外记录（over-audit，允许）；轮转恢复分类和启动修复都是幂等的；调用方 retry 不得跳过 append。
- **回滚/前滚**：append 失败尝试回滚半行，失败则 fail-closed；轮转不回滚（rename 原子 + 编号空洞），由恢复分类前滚/续做，不删除现有数据。
- **监听/同步窗口**：审计文件在 `.grain/` 下，不属于 sync 的 tracked 范围（§6.7/§6.8 只跟踪根 `.gitattributes`、`notes/`、`secrets/`），也不在 `notes/`/`secrets/` 的监听/漂移范围内；因此审计写入不触发 intent/drift/sync 窗口，sync pull 也不会改写审计。
- **单写者/写锁/维护门**：审计不获取全局写锁或维护门（避免审计故障阻塞 notes 写入），只用自己的进程内 `RwLock`；daemon 唯一实例保证无跨进程并发写。

## Platform matrix

| 关注点 | Linux（ext4，不得 `/mnt/*`） | Windows 11 x64 |
|---|---|---|
| 文件持久化 | `write` + `fsync`（`File::sync_all`） | `write` + `FlushFileBuffers`（`sync_all`） |
| 目录持久化 | 新建/轮转后 `fsync` `.grain/`；失败 `E_IO`/`dir_fsync_failed` | 无文档化 API，best-effort；文档保留掉电窗口（§5.11） |
| rename 不覆盖 | `rename(2)` 会替换 → rename 前断言目标不存在 | `std::fs::rename` 同样替换 → 断言目标不存在；单 writer 下无并发 |
| 权限 | `.grain/` 0700、文件 0600（`ensure_runtime`/平台封装，创建后复核） | DACL 仅当前用户（复用 `platform` 私有 ACL），失败 fail-closed |
| 长路径 | 固定短路径（`.grain/audit.jsonl.N`），无用户输入 | 同左；路径经 `DataDir`/平台封装 |
| 时钟 | `chrono::Utc` RFC3339 毫秒（`now_rfc3339`） | 同左 |
| 并发 | 单 writer + 进程内 `RwLock` | 同左 |
| 文件系统约束 | 必须 ext4（测试/生产），不得 `/mnt/*`（drvfs） | NTFS |

不涉及的平台项：审计不新增 IPC 传输（复用既有 AF_UNIX/loopback 与 token，不改 §7.4）、不监听文件（inotify/ReadDirectoryChanges 不参与，审计写入不产生 drift）、不读写 git 仓库（无 EOL/autocrlf 问题）、不接触钥匙串（无密钥材料），因此这些平台差异不适用于本 change；`platform` 的 ACL/长路径封装只复用于 `.grain/` 私有权限与固定路径。

## Architecture contract updates（实现前先改 `docs/architecture.md`）

| # | 位置 | 现状/冲突 | 本 change 采用的措辞与实现 |
|---|---|---|---|
| 1 | §5.7、§11.2 22 | 「写 `audit.repair` 事件」未定义落点；audit 行格式没有事件类型字段 | 明确 `audit.repair` 写 `daemon.log` 结构化事件（`v/ts/event/truncatedBytes/segment/reason`），不写 `audit.jsonl` |
| 2 | §7.1、§7.7 | `audit tail` 的 `--limit` 默认/上限、返回顺序未定义 | 默认 100、上限 1000，与列表命令一致；返回窗口按时间升序 |
| 3 | §7.1、§7.4、§7.7 | CLI summary 行只写 `--limit --json`，IPC `audit.summary` 有 `since?`，`lastAt` 空值类型未定义 | CLI summary 不暴露 `--since`（聚合全部保留段）；IPC 保留 `since?`，非法格式 `E_INVALID`；空日志 `lastAt=null` |
| 4 | §5.7、§10.3 | 「损坏段之后的行仍可读」与「audit tail 报错」的判定范围不明确 | 行级损坏由 `doctor`（含 `--deep`）报告；`audit tail/summary` 只在**扫描范围**含损坏时 `E_IO`；编号空洞不算损坏；查询不修改数据 |
| 5 | §5.7、§10.3 | 无法安全修复后的恢复路径未写 | 明确 fail-closed（append/查询 `E_IO`）→ 人工归档损坏段 → 重启后从存活尾部续链，链起始空洞只报告不阻断 |
| 6 | §10.2、§10.3 | 「磁盘满时审计不可写 → `/health.state=degraded`」与现有 `mark_degraded`（`ready=false`、业务写 `E_BUSY`）及磁盘满写 `E_IO/disk_full` 冲突 | 本 change 只实现审计 fail-closed（`E_IO`），不改变全局 health 状态机；在 §10.2 注明该澄清/待后续 change 统一，避免静默改变现有契约 |
| 7 | §4.3 步骤 8 | 步骤 8 才打开审计；实现随 Engine 初始化打开（早于 `recovery.run`） | 在 §4.3 注明「审计随 Engine 初始化打开并完成修复（仍保证在 ready 前）」；顺序变化无数据依赖，且让 fail-closed 更早生效 |
| 8 | §5.7 | `entry` 的可见范围 | 明确只写相对路径，不写 title/字段/正文；secret 路径本身已在 §5.7 明文可见范围内 |
| 9 | §5.12 | IPC 协议只增不改 | 新增 `audit.summary` 为纯新增方法（协议版本不变）；`audit.tail` 从占位变为实现不改变方法名/形状 |

## Risks / Trade-offs

- [每次 append 一次 fsync，secret 读取延迟增加] → 明文读取是低频用户动作、不在检索热路径；不做批量（会破坏 fail-closed）；记录信息性 p95，不设门槛。
- [轮转多步 rename 的崩溃窗口复杂] → D4 的分类/续做 + 每个 rename 边界的 kill -9 注入；无法分类时保留全部文件并 `doctor` 报警，不删除数据，`maxBytes` 暂时变为软阈值。
- [Windows 无目录 fsync，掉电可能丢最近轮转的目录项] → 文档如实保留掉电窗口（与 §5.11/R21 一致）；以 kill -9 证明进程崩溃一致，不宣称掉电强一致。
- [Windows rename 会替换已存在目标] → 先断言目标不存在再 rename（单 writer + 威胁模型不防同用户恶意进程）；测试覆盖目标已存在/崩溃残留场景，断言不覆盖保留段。
- [审计损坏时 secret 读取被 fail-closed DoS] → 这是安全取舍（不能无审计返回明文）；`doctor` 给可操作恢复路径，notes/search 不受影响。
- [§10.2 的 degraded 要求未实现] → 已列入 Architecture contract updates #6；实现阶段必须先澄清/记录，不得假称已满足 §10.2；如需整体 degraded，另开 change 并补 local-daemon delta。
- [`audit.repair` 事件可能被 daemon.log 轮转掉] → 验收测试启动后立即读取；`doctor` 状态不依赖该事件；事件丢失不影响修复正确性。
- [p1-secrets-agent 依赖漂移] → 本 change 冻结 append API 形态与语义（spec 的 fail-closed requirement），其 change 的测试必须证明 append 失败时明文不返回；两边并行时以本 change 的 design/API 为准。
- [默认 16 MiB × 6 份 ≈ 96 MiB 磁盘占用] → 可配置、`disk usage` 已统计；无总量配额（§10.2 的保留策略一致）。
- [读取大段（1 GiB 配置）时 tail/summary 延迟上升] → 只在用户显式查询/doctor 时全量扫描，默认配置下 ≤96 MiB；如需可后续加缓存/索引，不属本 change。

## Migration Plan

1. 先改 `docs/architecture.md`（上述 9 条）与 `docs/README.md` 索引；`openspec validate p1-audit-core --strict` 保持通过。
2. 实现 core：格式/链/追加/轮转/修复/查询 + 单元测试（临时目录；Linux 用 ext4，不在 `/mnt/*`）。
3. Engine 集成（打开/修复/状态/API）、daemon 在 ready 前发 `audit.repair`、IPC dispatch、CLI 命令与 human 输出、doctor findings。
4. 故障注入：写/fsync 失败、轮转每一步 kill -9、末行半行、current 缺失、编号空洞、Linux 目录 fsync 失败；补 `crates/grain/tests/e2e_acceptance.rs` 的验收 22 用例。
5. 双平台门禁（Windows 11 x64 + Linux x64/ext4）跑 `cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets` 与 e2e；记录证据路径。
6. 独立 verify + `openspec archive`；不改 `preflight/results/` 生成证据。

回滚：本 change 无数据迁移、无既有数据格式变更；revert 代码后 `.grain/audit.jsonl*` 只是未被读取的普通文件（可人工归档/删除）。`p1-secrets-agent` 必须在本 change API 稳定后再合并其读取路径。

## Open Questions

- `/health.state=degraded` 是否必须反映「审计不可写」（§10.2 与现有 ready/degraded 状态机的冲突）——不影响本 change 的 spec/任务；需要架构/产品决定，已记录为 residual（见 Risks）。
- CLI `audit summary` 未来是否暴露 `--since`（IPC 已支持）——纯增量，可留给后续 change，不改变当前契约。
- 是否需要 `doctor --fix-audit` 自动归档损坏段——架构未定义此类修复命令；本 change 只给人工归档指引，自动修复留给后续评估。

> 未验证项（不得写成已通过）：Windows 主机掉电的目录持久性、真实硬件掉电、非默认 `audit.maxBytes`（如 1 GiB）下的全量扫描性能、`p1-secrets-agent` 的真实 secret 读取 fail-closed e2e（在其 change 验证）。验证计划与命令见 `tasks.md`。
