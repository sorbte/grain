# Design

## Context

- 当前代码为 P0 收口状态：`crates/grain-server/src/mcp.rs` 只注册 8 个 `kb_*` 工具（`KB_TOOLS` 长度为 8，`FORBIDDEN_P0_TOOLS` 显式排除 `secret_list`/`secret_get`/`staging_list`/`kb_status`），`crates/grain-core` 有 authority/engine/notes/index/search/watch 等模块，但**没有** vault、secrets、audit 实现；`crates/grain-cli` 的 `Command` 树没有 vault/secret 组；`preflight/mcp-e2e` 与 `crates/grain/tests/e2e_acceptance.rs` 断言 tools/list 恰好 8 个 `kb_*`。
- 设计事实源 `docs/architecture.md` 已给出本变更加密与行为契约：§5.3（外壳/密文块/AAD/payload v1/title 明文范围）、§5.4（`files.domain=secrets`、intent/trash）、§5.5（权威对象读取 + sha256 校验）、§5.7（审计行、通道、fail-closed）、§5.8（回收站）、§5.11（原子替换/目录 fsync/Windows 窗口）、§6.6（vault/agent 凭据/限速/引用解析）、§6.13（intent 收敛）、§7.1（CLI 树）、§7.2（P1 16 工具中 secret_*/kb_status 的输入输出与 structuredContent）、§7.4（IPC 方法）、§7.5/§7.6（错误码/退出码）、§7.7（输出纪律）、§8.2/§8.3/§8.4/§8.6/§8.7（密钥层级、权限、鉴权、输入校验、脱敏）、§11.1/§11.2（安全层与验收 7/22）、§13（P1 退出标准）。
- 架构尚未写明、本 change 落地前必须补写的契约缺口（详见「与 docs 的对应与偏离」）：CLI 没有 `secret` 命令组与 `secret set` 的 stdin 形式；IPC 没有 `vault.set/delete/resolve`，也没有让 stdio 代理把读取审计记为 `mcp` 的通道元数据；MCP agent key 门禁与 stdio 授权只有一句概述，没有 spec 级行为。
- 同批 change：`p1-vault-core` 负责 vault 生命周期、DEK/wrap/argon2、恢复码/keyfile、人工会话与 agent 材料/验证/失败限速；`p1-audit-core` 负责审计 append、轮转、哈希链与 fail-closed 写入 API。两者均未归档，本 change 不假设其实现存在。

## Goals / Non-Goals

**Goals**

1. 为 P1 的 secrets 读取/写入/引用/审计面给出可测试的行为契约，并把它接进现有的单写者、intent、authority、trash、对象存储路径，而不是另建事实源。
2. 用一个显式接口契约把 `p1-vault-core` 与 `p1-audit-core` 的边界钉死：本 change 只依赖 entry encrypt/decrypt、凭据/会话、agent 验证与 audit append/fail-closed，不实现密码学与审计核心。
3. agent 门禁做到「每次请求验证、不建会话、按 label 限速、只影响 `secret_*`」，并让 HTTP/stdio/CLI 三个入口的凭据与审计通道有确定映射。
4. 所有新增外部契约（CLI 命令组、IPC 方法、stdio 授权、HTTP agent 双凭据）先写回 `docs/architecture.md` 再实现，且在本 change 内有对应校验任务。
5. 在没有 sibling 实现的阶段也能用 fake 契约验证格式/流程/错误映射；真实集成任务显式 gated、未闭环前保持未勾选。

**Non-Goals**

- vault 生命周期、argon2、wrap/keyring、恢复码、agent `create/list/revoke` 的真实实现（vault-core）。
- audit 轮转、哈希链、半行修复、损坏处理（audit-core）。
- 备份/分享路径中的 secrets 解密、重加密、快照密钥（P2/P3）、`staging_*`（P3）、GUI/云/多人/向量/SSE。
- 任何 §9.1 性能预算变更；secrets 不建索引、不参与检索，也不改变检索行为。
- 不新增错误码/退出码；不改变 P0 的请求体限额、笔记语义或 MCP stateless 规则。

## Decisions

### D1 依赖接口契约（本 change 定义调用方形状，sibling 提供实现）

`p1-vault-core` 必须提供（名字可变，语义不可变）：

```rust
// crates/grain-core/src/contracts.rs —— 消费端接口（真实实现由 p1-vault-core 提供；
// 本 change 只加测试 fake 与适配，不重复实现 vault 的密码学/限速）
pub enum Credential {
    HumanSession,                    // CLI / stdio 人工解锁会话
    AgentKey(AgentKey),              // HTTP 头解码后的 32 B；Debug 不打印、Drop 清零
}

pub enum VaultAccessError {
    MissingVault,                    // secrets/.vault/meta.json 不存在
    Locked,                          // 无会话 / 会话过期 / lockPending
    AuthDenied,                      // agent 凭据无效、已吊销或材料损坏
    RateLimited { retry_after_secs: u64 }, // 该 label 已被限速
    Integrity,                       // GCM/AAD 校验失败
    Unsupported,                     // 版本过高
    Io(String),                      // 材料/密钥存储 IO（不含明文）
}

pub struct SealedEntry { pub nonce: [u8; 12], pub ciphertext: Vec<u8>, pub tag: [u8; 16] }
pub struct OpenedEntry { pub plaintext: Zeroizing<Vec<u8>>, pub agent_label: Option<String> }

pub trait SecretsCrypto {
    /// 读 secrets/.vault/meta.json 的 vaultId；未创建 → MissingVault。
    fn vault_id(&self) -> Result<VaultId, VaultAccessError>;
    /// 用 Credential 解析 DEK 后 AES-256-GCM 加密；每次新随机 nonce。
    fn seal(&self, cred: &Credential, vault_id: &VaultId, aad_path: &str, plaintext: &[u8])
        -> Result<SealedEntry, VaultAccessError>;
    /// 用 Credential 解析 DEK 后解密并校验 AAD；语义同 §5.3。
    fn open(&self, cred: &Credential, vault_id: &VaultId, aad_path: &str, sealed: &SealedEntry)
        -> Result<OpenedEntry, VaultAccessError>;
}
```

- agent 凭据验证与**按 label 失败限速**必须由 vault-core 的 `seal/open` 内部完成（单一事实源），server 不维护第二份计数器；每次请求都走一次真实校验，不缓存结果（吊销即时生效）。
- `p1-audit-core` 必须提供：

```rust
pub enum AuditChannel<'a> { Cli, Mcp, Agent(&'a str) } // 落盘为 cli / mcp / mcp-agent-<label>
pub enum AuditOp { Read, Resolve }
pub enum AuditResult { Ok, Denied, Error }

pub trait AuditSink {
    /// 追加一行并完成 fsync/链计算；失败必须返回错误，调用方 fail-closed。
    fn append(&self, record: AuditRecord<'_>) -> Result<(), AuditWriteError>;
}
```

- 本 change 不把 fake 接入生产：测试替身只在 `#[cfg(test)]`/测试 harness 中构造，release 二进制没有「无加密/无审计」开关。
- gate：真实集成任务在 `p1-vault-core`、`p1-audit-core` 可编译依赖之前保持未勾选；若其实体 API 与上述形状不同，在 `grain-server`/`grain-core` 边界加适配层并把偏差写回本设计的「与 docs 的对应与偏离」，不改契约语义。

### D2 存储复用：secrets 就是 `domain=secrets` 的权威文件

- 条目文件 = `secrets/<slug>.md`，登记在 `files(path, domain="secrets", sha256, ...)`，对象字节就是完整外壳文件；不新增表、不新增内容对象布局。
- 写入复用 §6.1 的 ①–⑦ 流程：校验 → 生成字节 → intent(prepared) → 临时文件+fsync+rename → 对象 + authority 提交 → **跳过索引步骤**（secrets 不进 Tantivy/`notes_scan`）→ 清 intent。恢复状态机（§6.13）按 `files.domain` 分支：`secrets` 只收敛文件/对象/权威，绝不补索引 doc。
- 覆盖前把旧版本登记 `trash(reason=overwrite)`；删除登记 `trash(reason=user_delete)` 后删 `files` 行与文件；restore 用既有 `trash restore` 路径（同 path、同 AAD）。
- 不提供 secret 的 rename 操作；未来任何路径变化（P2/P3 导入/合并）必须按 §5.3 解密后用新 AAD 重加密，本 change 只保证底层函数支持，不暴露命令。

### D3 读取顺序与完整性

读取统一走 `title → files.path → objects/<sha256> → 校验 sha256 → 解析外壳 → open + payload 校验`：

1. 从 authority 取 `domain=secrets` 的现存行，先按 title 精确定位（title 来自对象外壳的明文 frontmatter；见 D4 的映射成本）。
2. 读对象并校验 sha256；缺失/不符 → `E_IO(context.reason=object_integrity)`，**禁止**回退磁盘 `secrets/*.md`。
3. 解析外壳与密文块；`v>1` → `E_UNSUPPORTED`；格式/Base64/nonce/tag 长度错 → `E_IO(secret_integrity)`。
4. `SecretsCrypto::open`；GCM/AAD 失败 → `E_IO(secret_integrity)`。
5. 校验 payload v1 后才构造响应；任何一步失败都不返回部分明文。

`secret_list` 只做 1–2 的元数据部分（从对象外壳读 `title/created/updated`），不调用 `open`、不写审计。

### D4 列表的分页与损坏策略

- authority 按 `path` 升序取页（`limit` 默认 100/上限 1000，`offset` 默认 0），`total` 取 `domain=secrets` 计数；对页内每个对象读外壳元数据。
- 页内任一对象缺失/哈希不符 → 整个调用 `E_IO(object_integrity)`，不静默跳过。理由：跳过会让 AI 客户端误以为条目不存在（与 §5.5「降级而非谎报」一致）；代价是单条损坏影响整页，`doctor` 会报告并要求修复。备选「跳过并计数」被否决：需要新契约字段且违背诚实性。
- title 定位在 P1 用「遍历 `domain=secrets` 现存行 + 读外壳 frontmatter」实现：条目数量级远小于笔记，且 title 只在明文外壳，无需解锁。备选「新增 title 索引表」被否决：引入可重建旁路事实源与失效问题，违反架构不变量。实现时对该扫描做单次批读与短路，并在 1000 条规模做一次延迟观测（不属于 §9.1 预算）。

### D5 写入/覆盖/删除时序与崩溃点

`secret_set`：① 校验 title/fields（限额见 `secrets` spec 的 payload 要求）→ ② 定位同 title 旧条目（得到 old_sha256/path；未命中则生成 slug 与冲突后缀）→ ③ 读 vaultId、构造 AAD、`seal` → ④ 组装外壳字节（新 nonce/tag）→ ⑤ 按 §6.1 的 intent 写入 → ⑥ 若覆盖，登记旧版本到 trash → ⑦ 返回 `{path, action}`。

`secret_delete`：① 校验凭据——对当前条目密文块执行一次 `open` 并把得到的明文立即 `Zeroizing` 丢弃，以证明可解密（§5.3「需可解密」；不产出、不记录明文）→ ② 登记 trash → ③ intent(delete) 删文件与 `files` 行（不补索引）→ ④ 返回 `{path, action, trashId}`；不写读取审计。

崩溃点处理沿用 §6.13 的 kind×state 表：`prepared`（文件未写）无副作用；`file_written`（文件新、权威旧）按 `new_sha256` 前滚或按 `old_sha256` 回滚；`authority_committed`（文件/权威新、intent 未清）只需清 intent；trash 登记与 files 删除的先后按 §5.4 固定顺序幂等收敛。secrets 分支在收敛时不写 Tantivy/`notes_scan`。

### D6 审计前置与 resolve 语义

- 明文返回前必须先 `AuditSink::append` 成功（§5.7 fail-closed）；追加失败 → `E_IO`、零明文。该规则对 `secret_get`、`secret_resolve`、`vault get` 一致。
- `secret_resolve` 逐条处理 1–50 个 ref：每个成功解出明文的 ref 先写一行 `op=resolve, entry=<path>`，全部所需审计行都成功后才构造并返回响应；任一行写失败 → 整个调用 `E_IO`、零明文（已写入的审计行保留，append-only 不回滚）。
- 未解析的 ref（not_found/field_not_found/secret_integrity）不产生明文，不要求审计行，但仍出现在 `unresolved`；`vault_locked` 只在调用中途凭据失效的竞态下出现，正常锁定在工具层直接 `E_AUTH`。
- `secret_list`/`secret_set`/`secret_delete` 不写读取审计；凭据拒绝（`E_AUTH`）不要求审计行（没有明文返回）。未来若要审计拒绝尝试，属于 audit-core 的能力扩展，不在本 change 发明。

### D7 agent 门禁位置、stdio 授权与限速归属

- **HTTP**：daemon 在 `/mcp` 的 tool dispatch 前解析 `X-Grain-Agent-Key`（允许 64 hex 带/不带连字符），把 `Credential::AgentKey` 传入 engine；`secret_*` 只接受 agent 凭据（Bearer 仍是传输层前置条件），human session 不作为 HTTP MCP 的 secrets 授权；`kb_*` 不读取该头，因此无效 key 不影响 `kb_*`。这样 HTTP 上 token 被本机同用户进程读取后仍不足以读 secrets，需要额外 agent key（§8.1 威胁模型 + §6.6 双凭据）。
- **stdio**：`grain mcp stdio` 无法携带请求头，`secret_*` 只接受人工解锁会话，审计通道记 `mcp`（通过 D8 的 IPC `channel` 元数据）；锁定/无 vault → `E_AUTH`，绝不在协议流上提示输入密码；`kb_*` 不受 vault 状态影响。
- **CLI**：`secret get/vault get/set/delete` 只接受人工解锁会话，审计通道 `cli`。
- **限速**：`vault.agentMaxFailures`/`vault.agentLockSeconds` 的失败桶由 vault-core 的 `open/seal` 在每次请求内执行；未知指纹（key 不匹配任何材料）没有 label，直接廉价拒绝 `E_AUTH`，不建立全局失败日志（避免 DoS 放大）；已知 label 的解密失败/材料损坏/吊销走按 label 限速。server 不缓存「已验证」结果，确保 `agent revoke` 下一请求即生效。此点作为架构 §6.6 的明确化写回 docs。
- 备选「把 agent 校验放在 MCP 工具层、用缓存」被否决：缓存会延迟吊销、且与 vault-core 的失败计数分裂。

### D8 IPC 扩展与审计通道归属

- 复用已列出的 `vault.list`/`vault.get`；新增 `vault.set {title, fields}`、`vault.delete {title}`、`vault.resolve {refs}`。
- `vault.get`/`vault.resolve` 增加可选 `channel: "cli"|"mcp"`（默认 `cli`）：CLI 不传；stdio 代理显式传 `mcp`，使审计通道正确归属；daemon 只接受这两个值，其他值 `E_INVALID`。HTTP MCP 在 daemon 进程内直接调用 engine，不经 IPC，通道由 `Credential` 决定（`mcp-agent-<label>`）。
- 方法返回与 MCP `structuredContent` 同源同形，CLI/MCP/IPC 共用序列化与错误映射常量；`vault.list` 即 `secret_list` 的 IPC 形式。
- 写作用域：`p1-vault-core` 拥有 `vault create/unlock/lock/passwd/status/agent *` 的 IPC 与 CLI；本 change 拥有 `vault.list/get/set/delete/resolve`。共享的 `ipc.rs`/`lib.rs` 在实现阶段串行合入，不同时改。

### D9 CLI 明文纪律与 stdin payload

- `secret list`：只输出元数据；支持 `--limit/--offset/--json`。
- `secret get`/`vault get`：`--field/--json`；明文只写 stdout；stderr 提示「明文会进入终端回滚记录」；`--json` 时输出 `{entry:{...}}`，不把明文写 stderr/日志。
- `secret set <title> --fields-stdin`：从 stdin 读 payload v1 JSON（与落盘载荷同格式，不再造第二种输入格式），CLI 先做结构校验，daemon 再做权威校验；字段值绝不进入 argv（避免进程列表泄漏）。缺少 `--fields-stdin` 或 stdin 为空 → `E_INVALID` 退 2。
- `secret delete <title>`：不需要 `--yes`（进回收站可恢复）；不打印明文。
- 错误/退出码：`E_INVALID` 退 2；`E_AUTH/E_NOT_FOUND/E_CONFLICT/E_IO/E_UNSUPPORTED/E_BUSY` 退 3；不新增退出码。

### D10 引用解析语法

- adapter 接受 `title` 或 `title#field`：按第一个 `#` 分割；title 必须非空、不含控制字符；field 必须匹配 payload key 正则；`title#`、`#field`、空 ref、超过 50 条 → `E_INVALID`，零数据访问。
- 重复 ref 不去重：按输入顺序逐个解析与逐条审计，响应顺序与输入一致；同一 title 的多个 ref 各自解析（实现可做单次解密缓存，但不得改变响应/审计的逐条语义）。
- 笔记内的 `[[secret:title#field]]` 只是文本约定，不由笔记写入路径解析或阻断；只有调用方显式调 `secret_resolve` 才会解密，且不建立索引表。

### D11 校验顺序与错误映射

所有入口顺序固定：**参数结构 → 限额/key 正则 → 路径/规范化 → 凭据 → 数据访问**。映射表：

| 条件 | 错误 | 退出码 |
|---|---|---|
| 未知命令/选项、payload 结构/限额/正则错、ref 语法/数量错、`channel` 非法 | `E_INVALID`（带 `context.field`） | 2 |
| title 不存在 | `E_NOT_FOUND` | 3 |
| 无 vault / 锁定 / 无凭据 / agent 无效或吊销 / 限速 / 会话过期 | `E_AUTH`（不加 `context.reason`，消息区分原因） | 3 |
| GCM/AAD 失败、外壳/密文块损坏 | `E_IO` + `context.reason=secret_integrity` | 3 |
| 对象缺失/哈希不符 | `E_IO` + `context.reason=object_integrity` | 3 |
| 审计追加失败 | `E_IO`（不加 reason） | 3 |
| 块/载荷 `v>1` | `E_UNSUPPORTED` | 3 |
| slug 后缀耗尽、trash restore 目标被占 | `E_CONFLICT` | 3 |
| 写锁被占/维护门 | `E_BUSY` | 3 |

不新增 `E_*` 码，不新增 `context.reason` 取值（`secret_integrity`/`object_integrity` 已在 §5.3/§5.5 定义；`vault_locked` 仅在 `secret_resolve.unresolved.reason` 使用，来自 §7.2）。

### D12 依赖与实现边界

- 本 change 不实现 AES-GCM/argon2/wrap；`SecretsCrypto` 的操作数与错误由 vault-core 提供，格式（nonce/tag 长度、base64 字段）由本 change 的 shell 序列化负责。
- 若需要 `base64`/`zeroize` 类型，优先复用 `p1-vault-core` 加入 `workspace.dependencies` 的版本；本 change 不引入新的密码学原语，也不新增重量级依赖。
- `Zeroizing` 只降低内存残留窗口，明确不抗内存取证（§8.1 残余风险）。

### D13 恢复、迁移与回滚

- 无数据迁移：P0 数据目录没有 secrets 条目；`secrets/.vault/**` 由 vault-core 的 `vault init` 创建。本 change 启动时若 `meta.json` 不存在，`secret_*` 返回 `E_AUTH`（文案提示 `grain vault init`），`secret_list` 返回空页，不创建 vault。
- 回滚 = 回退二进制：已写的 `secrets/*.md` 是普通权威文件，旧 P0 二进制不会暴露它们，也不会破坏它们；vault 文件保持加密态，仍可用 vault-core 解锁。
- 崩溃/掉电：写入语义沿用 §6.1/§6.13/§10.1 的 intent 与掉电窗口，不在 P1 承诺更强；监听自写抑制由未完成 intent 派生（§6.1），secret 写入同样适用。维护门/长任务窗口内 `secret_set`/`secret_delete` 按 §10.4 返回 `E_BUSY`（与 `notes.*` 一致），恢复状态机在写锁 + 维护门下收敛 secrets intent。

### D14 双平台差异与残余风险

- **Linux**：`secrets/`、`secrets/.vault/` 目录 `0700`、文件 `0600` 并在创建后 `stat` 复核，过宽 → `E_IO`；rename 后 `fsync` 父目录，失败 → `E_IO(dir_fsync_failed)`；验证数据目录必须在 ext4，不用 `/mnt/*` drvfs；不改 IPC 通道（本 change 不碰 AF_UNIX/inotify）。
- **Windows**：用现有平台模块设置 DACL（仅当前用户 + 允许的系统/管理员只读 ACE，无法确认 → `E_IO`）；长路径按 `\\?\` 规范化；已存在文件用 `ReplaceFileW`、目标被无 `FILE_SHARE_DELETE` 句柄打开时有界重试；**没有文档化目录 fsync**，成功不宣称掉电持久，掉电窗口按 §5.11/§10.1 记录，由恢复状态机收敛。
- **钥匙串/会话**：由 `p1-vault-core` 负责；WSL/headless 无 Secret Service 时降级为进程内会话是已接受的残余风险（§8.2/§14 R19），本 change 只要求审计通道与失败语义正确，不重复实现降级逻辑。
- 两平台使用同一格式/加密/错误契约；不把 WSL2 结果当原生 Linux 证据（§9.1.1 REP 口径）。

### D15 索引与明文隔离的负向保证

- secrets 不进 Tantivy、不进 `notes_scan`、不参与 `kb_search`；恢复/重建时 `domain=secrets` 分支不得补索引（这是 D2 的实现约束，也要有测试）。
- 负向测试：写入 sentinel 字段值后，扫描索引目录、`notes_scan`、日志、审计文件、`structuredContent` 列表/错误、`backup`/分享清单（P2/P3 由后续 change 覆盖，本 change 至少覆盖前四类）不得出现 sentinel；搜索 sentinel 必须零命中。

## 与 docs/architecture.md 的对应与偏离

| 主题 | 架构 § | 本设计 | 是否需要先改 docs |
|---|---|---|---|
| 条目格式/AAD/payload/错误 | §5.3/§5.5/§5.12 | 完全对齐；读取源=权威对象并校验 sha256 | 否（一致性核对） |
| CLI 命令组 | §7.1 | 新增 `secret list/get/set/delete`、`vault get` 选项、`secret set --fields-stdin` | **是**（§7.1 目前无这些行） |
| IPC 方法 | §7.4 | 新增 `vault.set/delete/resolve`；`vault.get/resolve` 增 `channel` | **是**（§7.4 表需补行与参数） |
| MCP 工具面 | §7.2 | 对齐 16 工具表中的 14 个 P1 工具；`secret_*` 结构化/分页/错误已列 | 否（但 spec 要把 P0 锁改为 P1 面） |
| HTTP 双凭据 | §6.6/§8.4 | HTTP `secret_*` 必须 agent key；agent key 不建会话、每次验证、按 label 限速归属 vault-core | **是**（§8.4 只写了 secrets 读取两种方式，需明确 HTTP MCP 的 agent 门禁） |
| stdio 授权 | §8.4 | stdio `secret_*` 只接受人工会话、审计通道 `mcp` | **是**（§8.4 需增 stdio 行） |
| 审计 | §5.7 | append 由 audit-core 提供，本 change 保证返回明文前成功；resolve 逐条审计 | 否（实现细节层） |
| 列表元数据来源 | §5.3/§5.5 | 从权威对象外壳读 title/created/updated（不解锁、不读磁盘文件） | 否（§5.5 已定义读取源） |
| 删除/回收站 | §5.3/§5.8/§6.13 | 复用 trash/intent；delete 不写读取审计 | 否 |
| 限额/错误码/退出码 | §7.5/§7.6/附录 A | 不新增；复用现有常量与 reason | 否 |
| 读取通道元数据 | §7.4 | `vault.get`/`vault.resolve` 增 `channel:"cli"\|"mcp"`（默认 cli）；`vault.set`/`vault.delete`/`vault.resolve` 新增；`vault.list` 复用 | **是**（已写回 §7.4） |
| agent 门禁/stdio | §7.2/§8.4 | 已按 D7 写回：HTTP 双凭据、stdio 人工会话与 `mcp` 通道 | **是**（已写回 §7.2/§8.4） |

### 与已归档 sibling 实现（`p1-vault-core` / `p1-audit-core`）的逐符号对表（task 1.3）

| 本设计/本 change 使用的符号 | sibling 实际符号（已归档代码） | 结论 |
|---|---|---|
| `SecretsCrypto::vault_id` | `VaultManager::status()?.vault_id` + `secrets::contracts::vault_id_of` | ✅ 适配器实现，缺失 vault 归一为 `E_AUTH` |
| `SecretsCrypto::seal(cred, path, payload)` | `VaultManager::seal_entry(cred, rel_path, &SecretPayload)` | ✅ 直接适配；fresh nonce/AAD 由 vault 负责 |
| `SecretsCrypto::open(cred, path, block)` | `VaultManager::open_entry_block(cred, rel_path, &SecretBlock)` | ✅ 适配器接收已读对象块，不读磁盘（§5.5） |
| `Credential::{HumanSession,AgentKey}` | `vault::Credential`（同一枚举，`AgentKey(String)`、Debug 脱敏） | ✅ 直接 re-export |
| `VaultAccessError` 分类 + `map_vault_error` | vault 抛 `GrainError`（`E_NOT_FOUND`/`vault_missing`、`E_AUTH`/`vault_locked`/`agent_credential`、`E_IO`/`secret_integrity`、`E_UNSUPPORTED`） | ✅ 消费端映射表按 `GrainError` 实现；**偏差**：vault-core 把按 label 限速折叠为 `E_AUTH/agent_credential`（与无效 key 不可区分），因此 `RateLimited` 只存在于消费端契约与 fake |
| `OpenedEntry { plaintext, agent_label }` | `open_entry_block` 只返回 `SecretPayload`（不含 label） | ⚠️ **偏差**：消费端不依赖 `OpenedEntry`；HTTP MCP 先用 `VaultManager::agent_verify(key)` 得到 `AgentIdentity.label`（含按 label 限速），再用 `Credential::AgentKey` 调 `open_entry_block`（内部再验证一次，不缓存）。审计通道由 server 用 label 构造 `mcp-agent-<label>` |
| `AuditChannel`（设计草图带生命周期） | `audit::AuditChannel`（自有 `Agent(String)`，`agent(label)->Result`，`to_wire()`） | ⚠️ 形状偏差、语义一致；本 change 直接使用 sibling 类型，不新增审计枚举 |
| `AuditOp::{Read,Resolve}` / `AuditResult` | `audit::AuditOp`（read/resolve/merge_read/snapshot_read）/ `AuditResult` | ✅ 直接用 |
| `AuditSink::append` | `audit::AuditSink::append_read(channel, entry, op, result)`；engine 暴露 `append_read_audit` | ✅ secrets 读取只用 `append_read`；既有 `append(AuditEvent)` 保留给 audit-core 内部 |
| `Engine::append_read_audit(...)` fail-closed | 已归档（`engine/audit.rs`，审计不可用/损坏返回 `E_IO`） | ✅ 直接调用 |
| `vault.list`（本 change 计划复用） | `VaultManager::list` 直接扫描磁盘 `secrets/*.md` 的明文 frontmatter | ⚠️ **偏差**：§5.5/设计 D4 要求列表元数据来自**权威对象**外壳。实现为 `Engine::secret_list`（authority `domain=secrets` 行 → 对象 → 校验 sha256 → 解析外壳），IPC `vault.list`、MCP `secret_list`、CLI `secret list` 统一走它；vault-core 的 `VaultManager::list` 保留给 vault-core 自己的测试/API，不在归档代码上改动。该偏差回写本表，`docs/architecture.md` §7.4 已按权威对象读取描述 |
| `vault.get/set/delete/resolve` | 不存在（vault-core 只到 status/list/create/unlock/lock/passwd/agent *） | ✅ 由本 change 实现（engine + IPC + CLI + MCP） |
| `vault.agent.create/list/revoke`、`vault.agentMaxFailures/agentLockSeconds` | `VaultManager::agent_create/agent_list/agent_revoke`、`VaultConfig::{agent_max_failures,agent_lock_seconds}`（默认 5/60） | ✅ 不重复实现，server 只消费 |

- 1.4 依赖门禁：`p1-vault-core` 与 `p1-audit-core` 均已归档且可编译依赖；`Engine` 已持有 `VaultManager` 与 `Option<AuditLog>`，`cargo check -p grain-core -p grain-server` 在真实模块接入后通过（见任务/证据）。因此 4.8/5.7/6.1/6.2 可按真实实现推进，不需要 fake 替代。

### 实现期补充（apply 阶段实际落地，供归档前核对）

| 主题 | 实现事实 | 与设计/任务的差异与处理 |
|---|---|---|
| `vault.list` 读取源 | 实现为 `Engine::secret_list`（authority `domain=secrets` 行 → 对象 → 校验 sha256 → 解析外壳），IPC `vault.list`/MCP `secret_list`/CLI `secret list` 统一走它；vault-core 的 `VaultManager::list`（磁盘扫描）保留为库 API/其自身测试对象，不再被 daemon 暴露 | 与任务 5.5「消费 p1-vault-core 的 `vault.list`」字面不同，但这是 §5.5 权威读取 + 本设计 D4 的硬要求（列表页对象损坏要 `E_IO`、不回退磁盘）。**修改了 p1-vault-core 的两处 daemon 集成测试**（`vault_tests.rs`：生命周期测试改用 `vault.set` 造条目；分页测试改用 engine `secret_set` 造条目），属必要的向后兼容小适配；未改 `crates/grain-core/src/vault/**` 归档实现 |
| 凭据前置检查 | `secret_get/delete/resolve` 在标题扫描前先解析凭据：agent key 走 `VaultManager::agent_verify`（含按 label 限速）；人工会话做一次极小 `seal_entry` 探测（触发文档化的钥匙串惰性恢复），锁定/无 vault 即 `E_AUTH` | 让 D11「凭据先于数据访问」与「锁定时不泄露 title 是否存在」同时成立；无新增 API、无密码学重复实现 |
| resolve 损坏条目的 `not_found` 判定 | 未命中的 ref 只有在「其确定性路径与某个损坏条目路径 NFC+casefold 相同」时才返回 `secret_integrity`，否则 `not_found` | 兼顾 §5.5 诚实性与 §7.2 部分成功语义（同一调用里既有 corrupt entry 又有真正缺失的 title） |
| HTTP MCP 审计 label | `GrainMcp::call_tool` 从 rmcp 注入的 `http::request::Parts` 读取 `X-Grain-Agent-Key`；先 `agent_verify` 取 label 构造 `mcp-agent-<label>` 审计通道，再由 engine 用 `Credential::AgentKey` 解密（engine 内再验证一次，不缓存） | 与 D1 `OpenedEntry.agent_label` 的偏差已记录；多一次验证换取「不缓存、吊销即时」 |
| stdio secret 工具 | `grain mcp stdio` 对 5 个 `secret_*` 工具不转发 HTTP，而是本地经 IPC `vault.list/get/set/delete/resolve` 执行，读取显式带 `channel:"mcp"`；其余工具照旧转发 HTTP | D7/D8 的落地方式；避免在协议流上伪造可绕过的 agent 头，也避免 stdio 客户端必须持有 agent key |
| 恢复状态机 | `recovery` 的 `repair_index_path/delete/rename` 对 `secrets/` 前缀直接 no-op；`restore_trash` 支持 `domain=secrets`（不补索引，路径按 secrets 规则规范化） | 实现 D2「secrets 不进索引」；`restore_trash` 是 P0 engine 代码的向后兼容扩展，未改归档 sibling 代码 |
| 崩溃注入 | secrets 写/删使用 debug-only `GRAIN_TEST_VAULT_CRASH` 钩子（`secrets.set.*`/`secrets.delete.*`）；单测用「直接构造 prepared/file_written/authority_committed intent → `recovery::run`」验证收敛与幂等，e2e 用真实进程 | 复用已有 fault-injection hook，未新增运行时开关 |
| CLI `vault get` | 注册为 `secret get` 的同源别名（同一 `commands::secret::get`） | 任务 5.1 未强制 CLI `vault set/delete/resolve`；本 change 只暴露 `vault get`（读取面），写/解析面经 IPC/MCP |

验收结论与证据：docs/p1-secrets-acceptance.md、preflight/results/p1-secrets-agent/（Windows 门禁/真实 daemon e2e 全绿，Linux 仅 WSL2 定向验证）。

## Risks / Trade-offs

| 风险 | 影响 | 缓解 |
|---|---|---|
| sibling change 未归档/API 不一致 | 真实集成 e2e 无法完成 | D1 的接口契约 + 边界适配层；gated 任务保持未勾选；偏差写回本设计 |
| 共享文件并发写（`ipc.rs`/`lib.rs`/`mcp.rs`） | 多代理冲突、覆盖 | 设计层划分写作用域；实现阶段按任务串行合入并在任务中标注 |
| title 定位 O(n) 扫描 secrets | 条目多时 `secret_set` 变慢 | 条目数量级远小于笔记；批量短读 + 短路；观测 1000 条延迟，必要时后续加派生映射（需要新契约，不在 P1 静默加） |
| 列表页内一条对象损坏导致整页 `E_IO` | 可用性下降 | 与 §5.5 诚实性一致；`doctor`/健康降级报告；不静默隐藏条目 |
| resolve 多 ref 时部分审计行已写但后一行失败 | 审计有「已写但未返回」的行 | append-only 语义；不返回任何明文；报告 `E_IO`；不引入跨行事务（audit-core 不支持，也不该由本 change 发明） |
| 未知 agent 指纹不做按 label 限速 | 理论上可高频尝试 | 256-bit key 不可枚举，拒绝路径廉价；已知 label 的失败仍按 label 限速；残余风险记录在验收报告 |
| HTTP 必须 agent key（human session 不直接放行） | 已解锁用户仍无法用无 agent 的 HTTP 客户端读 secrets | 有意收紧：HTTP 需显式创建 agent，CLI/stdio 走人工会话；文档需写清 |
| 明文进入终端/客户端上下文 | 终端回滚、AI 上下文外泄 | §8.1 已声明；stderr 提示；不写日志/索引/审计；只由读面返回 |
| Windows ACL/打开句柄替换失败 | secret 写入失败 | 复用既有平台模块与错误映射；`E_IO` 可操作错误；双平台故障注入 |
| 真实 argon2 峰值 RSS | 解锁/初始化的内存预算 | 由 vault-core 验收（§9.1 口径）；本 change 只消费结果，不重复测 |
| P2/P3 的备份/分享 secrets 重加密未实现 | 换机恢复只能用文件拷贝/CLI 手段验证 | 本 change 只验证 AAD 在搬迁/改密后的可解性；备份/分享留给 P2/P3，并在任务中明确未覆盖 |

## Migration Plan

1. **文档先行**：先更新 `docs/architecture.md` §7.1/§7.4/§7.2/§8.4 与 `docs/README.md` 索引（任务 1.1），再动代码；本 change 的 spec 与 docs 冲突时以 docs 更新后的文本为准并回写 spec。
2. **无数据迁移**：不触碰已有 `notes/`、`secrets/` 用户数据；测试一律用临时数据目录。vault 由 `p1-vault-core` 的 `vault init` 建立。
3. **灰度和回滚**：不提供运行时开关；回滚 = 回退二进制。已写条目对旧二进制不可见但不会损坏；如需撤销功能，`secret_delete` + `trash` 可清理，vault 文件保留。
4. **集成顺序**：contracts/fake（1.2）→ 格式与模型（2.x）→ engine 读写（3.x）→ MCP（4.x）→ CLI（5.x）→ 真实 sibling 集成与验收（4.8/6.x）。任何真实集成失败不标记为通过。

## Open Questions

- 人类可读错误/警告的具体中文文案（例如终端风险提示）不是稳定契约，可在实现时调整，不影响 spec/tasks。
- `vault list` CLI 是否也由本 change 注册为 `secret list` 的别名，留给实现阶段与 vault-core 的写作用域协调决定；无论哪种，IPC/引擎的 list 读取面由本 change 提供。
