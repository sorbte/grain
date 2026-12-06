# Design

## Context

见 `proposal.md` 的 Why。与实现直接相关的现状与约束（2026-12-06 规划时点，只读核对过代码）：

- **P0 代码现状**：`crates/grain-core/src` 无 `vault/`；`protocol.rs::IPC_METHODS` 已登记 `vault.status/list/get/create/unlock/lock` 六个方法，但 `crates/grain-server/src/ipc.rs` 的 dispatch 对它们走 `E_UNSUPPORTED` 兜底，`e2e_tests.rs` 把该行为断言为 P0 预期；CLI（`crates/grain-cli/src/lib.rs`）没有 `Vault` 子命令；daemon（`crates/grain-server/src/daemon.rs`）启动顺序目前没有 vault 步骤。
- **可复用设施**：`platform::atomic_write` 已实现同目录临时文件 + fsync + rename 与 Linux 父目录 fsync；`platform::set_private_perms`/`verify_private`/`reset_private_dacl` 已实现 Linux/Windows 受限权限；`layout::DataDir` 已有 `secrets_dir()`、Linux `/mnt/*` 拒绝、现成的 `now_rfc3339`；`notes::parse_note` 是容错读取器，可用于只读提取条目明文 frontmatter；`Engine` 已持有 `EventSink` 结构化日志、写锁在 `grain-server` writer 层（`WriteOp` + `submit`/`submit_maintenance`）。
- **架构事实源**：vault 的格式与流程见 `docs/architecture.md` §5.3/§5.11/§5.13/§6.6/§7.1/§7.4/§7.7/§8.1–§8.4/§9.2/§9.3/§10.1/§10.4/附录 A。本设计不偏离这些章节；需要精确化的三处列在 Open Questions，实施第一步先回写 architecture。
- **证据等级**：Windows Credential Manager 可用是历史证据/报告文字（`docs/dual-platform-report.md` §3.3 12–142 行）；WSL2 无 DBus/Secret Service 是现场探针结论；Rust 侧 argon2 峰值 RSS 是 §9.2 的**推算**（约 +65 MiB），需本 change 用 `preflight/results/p1-vault-core/` 实测确认。内存/文件系统/二进制大小的门槛继续按 §9.1 的 expected/actual 政策，不在本 change 改标。

## Goals / Non-Goals

**Goals:**

- 在 `grain-core` 落地可测试的 vault 核心：v1 控制文件、KDF/密钥层级、会话状态机、单飞与限速、keyring 抽象、agent 材料、AAD 条目加解密原语。
- 通过 daemon + IPC + CLI 暴露 `vault` 命令组；P0 已登记的六个 IPC 方法真正可用，并按 §7.4 加法补齐 `vault.passwd` 与 `vault.agent.*` 四个方法。
- 启动/关闭按 §4.3 step 8 接入：只读打开元数据、不交互解锁、`lockPending` 跳过钥匙串恢复；退出只清内存 DEK。
- 双平台行为有独立可验证路径：Windows Credential Manager / Linux Secret Service（WSL/headless 不可用降级）；Windows ACL / Linux `0700/0600`；数据目录 ext4 且不得 `/mnt/*`。
- 为 `p1-secrets-agent` 提供稳定 API：条目加解密原语、agent 验证原语、`vault list` 元数据；本 change 不打开明文读取工具面。

**Non-Goals:**

- 不实现审计日志/哈希链/轮转与 fail-closed 读取审计（`p1-audit-core`），因此不实现 `vault get` 明文读取和 `secret_*` MCP/CLI 工具（`p1-secrets-agent`）；本 change 只保证原语与格式契约就位。
- 不实现 P2/P3 的 sync/backup/share 集成；不实现 `kb_status`；不改 MCP 工具列表与 2026-07-28 stateless 行为。
- 不改已发布契约：notes/index 语义、错误码数值、CLI 现有命令、`IPC_METHODS` 已有方法语义；IPC 只做加法。
- 不做 GUI/云/向量/多人/移动端等 V1 非目标；不改 §9.1/§9.1.1 门槛，不做 24 h soak。
- 不承诺防御同用户恶意进程、离线弱口令爆破、内存取证（§8.1 残余风险）；不把 DEK 写入任何文件。

## Decisions

### D1. 模块边界与依赖

`crates/grain-core/src/vault/` 下沉为纯领域模块，按职责拆文件：`format`（meta/wrap/keyfile/`vault-state` 的 serde 结构与版本/字段校验）、`kdf`（argon2id/hkdf/raw 派生与参数上限、单飞队列）、`crypto`（DEK/KEK 包装、条目 AES-256-GCM + AAD）、`password`（强度策略与弱口令表）、`session`（锁定状态机、TTL、失败限速）、`keyring`（trait + 真实后端）、`agent`（材料/指纹/验证）、`mod`（`VaultManager` 门面，供 `Engine` 持有）。

新增依赖：`argon2`、`aes-gcm`、`hkdf`、`zeroize`、`keyring`、`base64`（条目块 base64；当前 workspace 没有 base64）。版本以 P0 附录 C 已核对的 `keyring 4.2.0` 为起点，其余取当前 stable 的 RustCrypto 系列；引入前按 AGENTS §5 评估许可证（MIT/Apache-2.0 兼容）、二进制体积、双平台可用性，并加 `cargo deny` 任务。**不引入 unsafe**；所有阻塞加密/IO 放 `spawn_blocking` 或 writer 线程（§4.1），不得占用 tokio worker。

**替代方案**：直接用 `age`/`rustls` 之类高层信封库——格式与 AAD/密钥层级由架构规定，高层库无法满足 §5.3/§8.2 的精确字段；否决。

### D2. 状态归属与 IPC 面（daemon 拥有唯一 vault 状态）

CLI 永不直接打开 vault 文件：所有 vault 操作经 IPC 到 daemon，由 daemon 内的 `VaultManager` 持有 DEK/会话/失败计数。理由：§4.1 “CLI 不打开数据库”、§10.4 写锁、§6.6 “wrap/meta 写操作取写锁”，以及 DEK 只应存在于单写者进程。

IPC 面：实现 P0 注册表已有的 `vault.status/list/create/unlock/lock`，并按 §7.4 增加 `vault.passwd`、`vault.agent.create/list/revoke`（加法，`IPC_METHODS` 常量同步扩充 + CLI 常量对照测试）。`vault.get` 保持 P0 的 `E_UNSUPPORTED` 行为，直到 `p1-secrets-agent` 在审计就绪后实现（见 Open Question 5）。**替代方案**：CLI 直接读写 `.vault`（否决：违反单写者/写锁，且 DEK 会进 CLI 进程）；只保留 6 个方法、passwd/agent 改走“离线模式”（否决：需要 CLI 独占数据目录并持有 DEK，破坏 §6.6 的写锁与审计边界）。

### D3. 控制文件格式与原子写

`meta.json`、wrap、agent 材料、`vault-state.json` 用 serde + 显式 `v` 字段，字段名按 §5.13/§5.11（camelCase）；读取忽略未知字段，`v>1 → E_UNSUPPORTED`，缺字段/类型错 `E_INVALID`，解析/截断损坏 `E_IO`。写入统一走 `platform::atomic_write`（已有 Linux 父目录 fsync 与 Windows `ReplaceFileW`/`MoveFileExW` 语义），并在写入后 `platform::verify_private` 复核权限。`meta.json` 只写一次、永不覆盖；wrap 是“先写新文件、再删旧文件”，不做就地改写；`vault-state.json` 允许重写并按 §5.12 保留未知键。**替代方案**：直接复用 settings 的原子写而不复核权限（否决：§5.13/§8.3 要求创建后 stat 复核，过宽必 `E_IO`）。

### D4. 密钥层级、KDF 参数与单飞

严格按 §8.2：`DEK` 32 B 随机；`KEK = argon2id(密码, salt) | raw(恢复码/agent 授权码) | HKDF-SHA256(keyfile)`；`wrap = AES-256-GCM(KEK, 12 B nonce, DEK) + KDF 参数`；条目 = `AES-256-GCM(DEK, nonce, AAD)`。argon2id 写死 `m=65536 KiB, t=3, p=1, salt 16 B, output 32 B`，但读取端必须按记录参数解析并先过 §5.13 上限校验（防止被替换 wrap 触发 DoS）；上限校验发生在任何 `argon2` 调用之前，用独立函数 + 单测覆盖。全局单飞：`VaultManager` 内一个单飞队列，init/unlock/passwd 共用；并发请求等待而不是并行派生。**实现落地（2026-12-06）**：派生在 daemon writer 线程内、单飞队列中执行；vault 写操作持 writer 锁期间派生，短暂阻塞排队写（单次 argon2 约 +65 MiB 峰值、数百 ms），但无部分状态、读命令不受影响；若后续要缩短排队阻塞，可再拆 prepare/commit 两阶段（不在本 change）。**替代方案**：信任 wrap 参数直接派生（否决：§5.13 明确要求前置校验）；用固定成本参数覆盖记录值（否决：未来参数升级需要 v1 读取路径）。

### D5. 会话状态机

`VaultManager` 内部状态：`NoVault | Locked { lock_pending: bool } | Unlocked(Session)`。`Session` 持有 `Zeroizing<[u8;32]>` DEK、`expires_at: Option<DateTime<Utc>>`（`None` = persistSession 的非过期会话）、`persistent: bool`、`keyring_state`。TTL 在 unlock 时计算，**读取不续期**；到期在每次访问时惰性判定并清 DEK。`vault.persistSession=true` 且 keyring 可用才允许 `expires_at=None`，否则降级为 TTL 会话并在 `vault status` 如实显示。状态不落盘（§8.4）；`vault-state.json` 只存 `lockPending`。**替代方案**：访问续期（否决：§6.6 明确不续期）；把会话写盘（否决：违背 §8.4 与威胁模型）。

### D6. 钥匙串抽象与探针

定义 `keyring::Backend` trait：`probe() -> ProbeResult`、`set(entry)`、`get(data_key) -> Option<CachedSession>`、`delete(data_key)`；真实实现用 `keyring` crate（Windows Credential Manager / Linux Secret Service），测试用 `FakeBackend` 注入。探针 = 写-读-删一个随机 nonce，2–3 s 超时（`spawn_blocking` + `tokio::time::timeout`），结果缓存到进程内；不在 daemon 启动时探针（避免超过 §9.1 的 300 ms 启动预算），在首次 unlock 或首次 keyring 使用时执行。缓存条目为 JSON `{v,vaultId,dek,unlockedAt,expiresAt}`，读取后必须校验 `vaultId` 与当前 `meta.json` 一致，不一致即丢弃（§6.6）。不可用时只降级进程内会话，**禁止**明文文件/keyctl 回退；`vault status` 报告 `available/unavailable/unprobed`。**替代方案**：文件缓存或 keyctl（否决：§6.6/feasibility §6 #7）；启动即探针（否决：启动预算与 WSL 无 DBus 时 2–3 s 超时）。

### D7. 失败限速（人类凭据与 agent 凭据）

`session::FailureThrottle` 内存计数：连续失败达 `vault.unlockMaxAttempts`（默认 5）后锁 `vault.unlockLockSeconds`（默认 60 s）；成功清零；不写盘、重启清零（§6.6/§8.4）。限速发生在派生之前，正确凭据在锁定期内也返回 `E_AUTH`，错误信息不区分“密码错”与“锁定”。

**agent 凭据验证与按 label 限速同样属于本 change（单一事实源）**：`vault::agent` 提供常量时间的 `verify_agent(key) -> AgentIdentity`（含 label/fingerprint），每次请求真实校验、不缓存、不建会话；失败按 label 分桶，达到 `vault.agentMaxFailures` 后锁 `vault.agentLockSeconds`。未知指纹（不匹配任何材料）直接廉价拒绝 `E_AUTH`，不建立全局失败桶（避免 DoS 放大）；已知 label 的解密失败/材料损坏/吊销走按 label 限速；一个 label 锁定不得影响其他 label 或 `kb_*`。该验证与限速通过条目加解密门面（`Credential::AgentKey` 交给 `open/seal`）暴露给 `p1-secrets-agent`，**server/MCP 层不维护第二份计数器**。**替代方案**：把 agent 限速放到 MCP 工具层（否决：与 vault 的失败状态分裂、吊销/限速语义会在两个模块漂移）。

### D8. Agent 材料目录与数据目录键

机器级状态目录：Windows `%LOCALAPPDATA%\Grain\vault-agents\<dataDirKey>\`，Linux `$XDG_STATE_HOME/grain/vault-agents/<dataDirKey>/`（未设置时 `~/.local/state/...`）。`dataDirKey = sha256(规范化真实数据目录路径)[:16]`（32 hex 前缀），`<id>.json` 的 `id` 为 16 hex 随机；材料字段 = wrap v1 字段 + `label` + `fingerprint = sha256(授权码)`（64 hex）。`create` 扫描目录判 label 唯一（写锁内），授权码只返回一次；`list` 无解锁、只读材料并跳过损坏项（发出结构化事件，不把整条命令失败）；`revoke` 按 label 定位并删除材料。材料目录 0700/受限 ACL，永不进数据目录/git/备份/分享/索引。**已知限制**：移动数据目录会改变 `dataDirKey`，旧 agent 材料留在旧 key 目录且新位置不可见——写入文档并由 `doctor` 提示重新创建（残余风险，不静默迁移）。**替代方案**：把 agent 材料放数据目录内（否决：§5.13/§8.1 明确数据目录可被整体拷走）；按数据目录路径明文命名（否决：路径泄漏到机器级目录且大小写/规范化差异导致不稳定）。

### D9. 条目加解密原语与 AAD 规范化

`crypto::encrypt_entry(dek, vault_id, rel_path, payload) -> SecretBlock` / `decrypt_entry(...)`：AES-256-GCM，每次写新 12 B 随机 nonce，tag 单独返回；AAD = `main:v1:<vaultId>:<normalized>`。路径规范化复用统一函数：`layout::normalize_relative`（`\`→`/`、去 `./`、拒绝 `..`/绝对/NUL）后追加 **NFC**，并要求位于 `secrets/` 下、`.md` 结尾；符号链接逃逸按 §8.6 的 containment 检查（`DataDir` 真实路径 + canonicalize 父目录）。payload v1 = `Vec<Field>`（有序数组）序列化 JSON，校验 keys/大小/非空；`v≠1 → E_UNSUPPORTED`，GCM/AAD 失败 → `E_IO` + `context.reason=secret_integrity`，不返回任何明文。改名/移动由调用方解密后按新 AAD 重加密（原语不提供“复制密文”路径）；`vault list` 用 `notes::parse_note` 的容错只读路径提取 `title/created/updated`，不调用任何写/规范化函数，因此不会为条目创建写骨架或改写文件。**替代方案**：把 AAD 拼接放进 CLI/MCP 层（否决：G14 单一来源，AAD 格式必须与 §5.3 同源）；用 `notes::collision_key`（casefold）当 AAD（否决：AAD 必须原大小写 + NFC，冲突判定另算）。

### D10. 错误映射、脱敏与退出码

vault 内部错误类型映射到稳定 `ErrorCode`：凭据/会话/限速 → `E_AUTH`；完整性/损坏/权限/fsync → `E_IO`；已存在/重复 label → `E_CONFLICT`；弱口令/参数上限/输入非法 → `E_INVALID`；`v>1`/未知格式 → `E_UNSUPPORTED`。原因只经 `data.context.reason`（`secret_integrity`、`dir_fsync_failed`、`path_traversal` 等已有 reason 词汇）；错误消息复用现有 CLI 的 `错误 [E_XXX]: ...` 格式，绝不拼接密码/恢复码/DEK/明文。CLI 退出码：`E_INVALID` → 2，其余 → 3（§7.5/§7.6）。**替代方案**：为 vault 发明新错误码（否决：§7.5 是稳定契约，本 change 不新增）。

### D11. 双平台权限与 ACL

Linux：目录 `0700`、文件 `0600`，创建后 `platform::verify_private` 复核，过宽 `E_IO`；数据目录已由 `layout` 拒绝 `/mnt/*`（复用现有检查，测试再覆盖一次 vault 路径）。Windows：复用 `platform::reset_private_dacl`/`verify_private`（当前 CLI `doctor --fix-acl` 已用同一套），vault 目录、`meta.json`、wraps、keyfile、agent 目录全部施加“当前用户完全控制 + SYSTEM/Administrators 只读”的 DACL；无法确认即 `E_IO`。keyfile 48 B 写后复核；agent 材料目录在数据目录外单独复核。**替代方案**：只依赖默认 umask/继承 ACL（否决：§8.3 要求显式复核与 fail-closed）。

### D12. daemon 启动/关闭、health 与 doctor 集成

`Engine::open_with_settings` 中新增 `VaultManager::open_readonly(data_dir, settings)`：只读取 `meta.json` 是否存在/版本、`vault-state.json` 的 `lockPending`，不交互解锁、不建 `secrets/` 骨架、不做 keyring 恢复；缺失是正常状态；损坏/`v>1` 记录为 `vault_issue`，由 vault 操作与 `doctor` 报告（不覆盖文件）。`lockPending` 缺失/不可读按 true 处理（fail-closed）。daemon 关闭顺序在关闭 vault 步骤调 `VaultManager::shutdown()`：清 DEK、**不删**钥匙串条目。`/health` 结构与 ready 语义不变（vault 缺失/锁定不阻塞 notes 服务）；vault 损坏与 `/health.ready` 的关系见 Open Question 3。`doctor check` 增加只读 vault 检查（元数据可解析/版本/权限/keyfile/材料目录存在性；不探针 keyring，避免改状态），`--fix-acl` 复用现有 DACL 修复并加入 vault 路径。**替代方案**：启动即解锁或启动即 keyring 恢复（否决：§4.3 step 8 惰性恢复）；vault 损坏时拒绝启动（否决：§10.3 只要求解锁失败，notes 不应被密码库拖垮）。

### D13. 测试策略与故障注入

- 单元：格式往返/版本/未知字段、KDF 上限（前置校验不调 argon2 用计数桩证明）、AAD 规范化与错配、payload 校验、密码策略、限速/会话 TTL、agent 指纹与材料容错、错误映射与脱敏。
- 集成：真实 daemon + 临时数据目录 + 真实 IPC；CLI e2e（init→status→unlock→lock→passwd→agent create/list/revoke）；写锁并发（init 与长维护写）。
- 故障注入：`#[cfg(debug_assertions)]` 的测试注入点（参考现有 `GRAIN_TEST_SLOW_STARTUP_RECONCILE_MS` 模式），在 init 的“部分 wrap 后”、passwd 的“新 wrap 后、删旧前”、lock 的“清 DEK 前”等位置触发进程退出；生产构建不生效。
- 钥匙串：`FakeBackend` 覆盖 available/unavailable/vaultId-mismatch/超时；Windows 真实探针作为可重复运行的证据项（历史证据为报告文字，本轮重跑并记录），WSL/headless 断言 unavailable 降级路径。
- 测试加速：argon2 的测试构造器允许降低参数（仅测试/`cfg(test)`，生产写死 §8.2 参数），另有一条慢测试覆盖真实参数与上限校验；不得为了测试改生产参数。
- 测量：argon2 峰值 RSS 与稳态 RSS 分开采样（§9.2/§9.3），脚本与原始证据放 `preflight/results/p1-vault-core/`，不在本 change 改 §9.1 门槛。
- 双平台：Windows 原生 + WSL2 Ubuntu 22.04（ext4，不用 `/mnt/*`）各跑 `cargo test` 与 e2e；证据区分平台与 REP。

### D14. 与既有实现的兼容与回滚

- P0 代码已把 `secrets/.vault/**` 排除在 watch/rebuild 的管理范围之外；本 change 不改这些排除规则，新增 vault 文件不会触发漂移或索引。
- 备份/分享尚未实现（P2/P3）；本 change 只保证 `.vault` 文件格式可供 §6.8 未来直接搬运。
- 回滚：vault 文件一旦创建，旧（P0）二进制不会触碰它们（`vault.*` 仍回 `E_UNSUPPORTED`，watch/rebuild 排除），因此可直接回退二进制；不提供降级写格式（v1 只读兼容由 `v>1` 拒绝策略承接）。
- 无数据迁移：首次发布即 v1；不迁移 P0 数据（P0 没有 vault）。

## Risks / Trade-offs

- [Windows Credential Manager 或 Linux Secret Service 行为与 `keyring` crate 版本不一致] → 真实探针测试 + `FakeBackend` 双路径；不可用时降级进程内并在 status 如实报告；证据分级记录。
- [既有 P0 Windows 50k `startup_reconcile` 约 293 s（ready 1.72 s，checked=50525）] → vault 只读打开 metadata 为 O(1)，审计只在读取明文时追加，不增加 per-note 扫描；本 change 不修这个既有扩展性风险，但不得把它误计为 vault 回归。50k 写就绪仍受影响，已在验收报告 §10.4/证据 `startup-reconcile/windows-50k.json` 记录，修复单开 `p0.1-startup-reconcile`。
- [argon2 +65 MiB 峰值可能超出 Rust 侧预期，或与 50k 维护操作并发抬高 RSS] → 单飞 + 不在维护任务并发时派生的策略；按 §9.2/§9.3 实测（Linux VmHWM、Windows PeakWorkingSet 近似），失败风险只记录不掩盖。
- [Windows ACL 在 FAT/网络盘/非 NTFS 上无法收紧] → `E_IO` + 可操作提示；不静默放宽（与 `doctor --fix-acl` 语义一致）。
- [移动数据目录后 agent 材料失效（dataDirKey 变化）] → 文档写明 + doctor 提示重新 `agent create`；不自动搬运材料（避免把密钥写到新位置而误以为有效）。
- [发现/丢失恢复码后无法解锁] → 恢复码只显示一次是 §6.6 的契约；文档与 `vault init` 输出明确“请立即保存”；不做找回/重显。
- [init/passwd 中途崩溃留下多个 wrap] → 同类型多份 wrap 逐个尝试；`meta.json` 最后写；测试注入覆盖两个崩溃点。
- [写锁持有期间派生阻塞写请求] → 派生在写锁外完成、只在文件替换阶段持锁，缩短阻塞窗口；IPC 长写仍返回 `E_BUSY` 的语义不变。
- [新增依赖推高 Linux 二进制（已 17.75 MiB > 14 MB expected）] → 本 change 只记录信息性偏差，不静默改标；P4 发布专项处理；依赖评估任务包含 `cargo deny` 与体积记录。
- [IPC 上传输密码（与架构 §7.4 一致）] → 依赖 OS 身份/受限 token 的本机通道与威胁模型（§8.1 同用户恶意进程不承诺）；不新增网络暴露，不落日志。
- [vault 元数据损坏时 daemon 继续 ready 可能被误读为全健康] → vault 操作与 `doctor` 显式报 `E_IO`/`E_UNSUPPORTED`；§7.3 措辞需精确化（Open Question 3）。
- [agent 材料损坏被静默忽略] → `agent list` 跳过损坏项并发结构化事件，`doctor` 报告；不把损坏材料当作有效凭据。

## Migration Plan

1. **契约先行**：更新 `docs/architecture.md` §5.12/§7.4/§7.7（Open Questions 1–4 的精确化）与 `docs/README.md` 索引；补文档与代码常量的对照测试入口。未完成前不改 vault 代码（AGENTS §3）。
2. **核心原语**：`grain-core/src/vault/` 格式/KDF/加解密/策略/会话/agent + 单元测试；依赖引入与许可证/体积评估。
3. **daemon/IPC**：`Engine` 接入 `VaultManager`、启动/关闭步骤、IPC 方法与错误映射、写锁集成；集成测试。
4. **CLI**：命令组、stdin 凭据、一次性输出、退出码；CLI e2e。
5. **双平台与故障注入**：Windows ACL/keyring 探针、Linux/WSL 权限与无 Secret Service、崩溃注入、argon2 峰值与稳态 RSS 证据。
6. **证据与验收**：`preflight/results/p1-vault-core/` 索引 + 验收 7 部分映射报告；`openspec validate --strict`、独立 verify；按项目流程 archive。
- **回滚**：删除/禁用 vault 命令不影响 notes/index；vault 文件保留且旧二进制不触碰；不需要数据迁移或降级写入。

## Open Questions

1. **IPC 方法清单（需在实施第一步确认并回写 architecture）**：§7.4 列 10 个 `vault.*` 方法，P0 `protocol.rs::IPC_METHODS` 只登记 6 个（`status/list/get/create/unlock/lock`），本 change 的范围说明给出的也是这 6 个。本设计按 architecture 实现 10 个（4 个加法登记）。若决定维持 6 个，则 `vault passwd`/`agent create/revoke` 没有合规写路径，必须移出本 change——需先确认，否则任务组 3/4 的范围会变。
2. **`vault status.session.keyring` 的形状（§7.7 只给字段名）**：本设计提议 `session.keyring = null | {state:"available"|"unavailable"|"unprobed", lastProbeAt?}`，并暴露在 `vault.status` 的 `vault` 对象内；需在 architecture §7.7 写清后实现（含 JSON 契约对照测试）。
3. **vault 元数据损坏的对外表示与 `/health.ready`**：§7.3 写 `ready` 含“vault 元数据可用”，§10.3 又只要求“解锁失败”。本设计按“损坏不阻断 daemon ready、notes/index 不受影响；`vault status`/`vault` 操作/doctor 报 `E_IO` 与恢复动作”处理，需在 §7.3/§7.7/§10.3 精确化后落代码。
4. **`vault list` 的无 vault 行为与排序**：architecture 未定义。本设计按“无 vault 返回空页并退 0（与 `vault status` 无 vault 退 0 一致）、条目按 path 升序”处理，需回写 §7.4/§7.7 或确认。
5. **`vault get`/`secret_*` 的本 change 边界**：本 change 的范围说明把 `vault get` 列为只读 CLI 契约，但明文读取要求 §6.6 的 fail-closed 读取审计（属 `p1-audit-core`），且“读写 secrets 全链路留给 `p1-secrets-agent`”。本规划把 `vault get` 与 `secret_*` 工具放在 `p1-secrets-agent`，本 change 只交付原语与 `vault list`。若要求本 change 含 `vault get`，需先定义最小审计 sink 接口（不实现审计日志），否则会违反 §8.5 fail-closed；需确认后再增任务。
