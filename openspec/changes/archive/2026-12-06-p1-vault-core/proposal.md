# Proposal

## Why

P1 安全里程碑以密码库为主线（`docs/architecture.md` §13：P1 = vault/audit/密文块/agent 凭据/`secret_*`/解锁限速/`kb_status`，验收 7、22）。P0 已由 `p0-final-closure`（2026-12-06）收口笔记、检索、索引、daemon、MCP 与 CLI 基础，但密码库仍只有设计没有实现：

- 代码库没有 vault 模块（`crates/grain-core/src` 无 `vault/`）；`crates/grain-core/src/protocol.rs::IPC_METHODS` 只把 `vault.status/list/get/create/unlock/lock` 六个方法登记为“已登记但未实现”，`crates/grain-server/src/ipc.rs` 对它们统一回 `E_UNSUPPORTED`，`crates/grain-server/src/e2e_tests.rs` 也把该行为断言为 P0 预期。
- 架构 v2.1 已把 vault 的数据格式、生命周期与安全边界写死（§5.3 条目格式、§5.11 运行时状态、§5.13 控制文件、§6.6 密码库流程、§7.1/§7.4/§7.7 CLI/IPC/JSON 契约、§8.1–§8.4 威胁模型与密钥层级、§9.2 argon2 内存、§10.1 崩溃恢复、§10.4 写锁）；附录 A 的 `vault.*` 设置项在配置层已存在却无使用者。没有可执行规格与实现计划，P1 无法开工。
- 后续 change 有硬依赖：`p1-secrets-agent` 依赖本 change 交付的 vault API、AAD 绑定的条目加解密原语与 agent 验证原语；`p1-audit-core` 负责明文读取的 fail-closed 审计。vault 核心不先落地，secrets 工具就没有密钥层级、会话与加解密原语可用。
- 双平台风险集中在 vault：Windows Credential Manager 可用、WSL/headless Linux 无 Secret Service 必须降级（`docs/dual-platform-report.md` §2.1/§3.3）；Linux `0700/0600` 与 Windows ACL；keyfile 与 agent 材料在数据目录之外。必须先写成可验证契约再实现。

本 change 只做**密码库核心**：控制文件格式/版本、初始化/解锁/锁定/改密/恢复码/keyfile、会话 TTL 与单飞、失败限速、lockPending、keyring 探针与降级、agent 材料与 create/list/revoke、条目加解密原语、`vault status/list` 只读面，以及 daemon 启动只读打开元数据。审计日志、`secret_*` MCP/CLI 工具、`vault get` 明文读取、`kb_status`、P2/P3 一律不做。

## What Changes

- **新增 `vault` capability（grain-core + daemon + IPC + CLI）**
  - **控制文件与版本**：`secrets/.vault/meta.json`、`wraps/<wrapId>.json`、48 B keyfile、`.grain/vault-state.json`；v1 字段、未知字段忽略、`v>1 → E_UNSUPPORTED`、缺失/类型错 `E_INVALID`、损坏 `E_IO`（§5.11/§5.13）。
  - **生命周期**：`init`（全 wrap 先写、`meta.json` 最后写、已存在 `E_CONFLICT`、恢复码只显示一次、成功不建会话、可选 keyfile 不存在则生成）、`unlock`（password/recovery-code/keyfile 三选一；多 wrap 同类型逐个尝试；恢复码输入忽略连字符/空白/大小写）、`lock`（`lockPending` 先落盘再清 DEK/删钥匙串，失败保持 `lockPending=true`）、`passwd`（先写新 password wrap 再删旧 wrap，条目字节不变）、密码策略（≥12 码点、弱口令表 `E_INVALID`、<60 bit 仅警告）。
  - **会话/限速/单飞**：TTL `vault.sessionTtlSeconds`（默认 600 s，访问不续期）；`vault.persistSession=true` 需显式开启且依赖钥匙串；全局同一时刻只允许一个 argon2 派生（init/unlock/passwd 共用队列）；失败计数仅内存，达 `vault.unlockMaxAttempts` 后锁 `vault.unlockLockSeconds`。
  - **keyring**：写-读-删探针（2–3 s 超时）、缓存 `{v,vaultId,dek,unlockedAt,expiresAt}`、读取时 `vaultId` 不匹配即丢弃、不可用时只降级为进程内会话、禁止回退明文文件/keyctl、`vault status` 如实报告钥匙串状态。
  - **agent**：`create`（需已解锁，32 B 授权码只显示一次）、`list`（无需解锁，只给 label/fingerprint/createdAt）、`revoke`（即时失效）；材料在数据目录外的机器级目录，`label` 同数据目录唯一，`fingerprint=sha256(授权码)`；材料缺失/损坏按无效处理、不影响主 vault。**凭据验证与按 label 失败限速属于本 change（单一事实源，`Credential::AgentKey` + `vault.agentMaxFailures`/`vault.agentLockSeconds`）**；`p1-secrets-agent` 只消费验证结果，不维护第二份计数器。
  - **条目原语**：AES-256-GCM、每次写新 12 B nonce、16 B tag 单独存放、AAD `main:v1:<vaultId>:<规范化相对路径>`、payload v1 校验、改名必须解密后重加密；`vault list` 只读明文 frontmatter 元数据、无需解锁、不建骨架。
- **CLI**：新增 `grain vault` 命令组——只读 `status/list/agent list`（`--json`）与写 `init/unlock/lock/passwd/agent create/revoke`；密码/恢复码只经 stdin 选项、不落 argv，写命令不接受 `--json`，恢复码与 agent 授权码只显示一次，退出码沿用 §7.6。
- **IPC**：实现已登记 6 个方法中的 5 个（`vault.status/list/create/unlock/lock`；`vault.get` 因返回明文、依赖审计 fail-closed，留给 `p1-secrets-agent`），并按 §7.4 加法补齐 `vault.passwd`、`vault.agent.create/list/revoke`（IPC 协议 v1 只增不改；vault-core 合计 9 个方法）；返回形状与 §7.4/§7.7 一致，未知方法仍 `E_UNSUPPORTED`。
- **daemon 启动**：只读打开 vault 元数据，不做交互解锁、不创建 `secrets/` 骨架；`lockPending=true` 时跳过钥匙串恢复；钥匙串会话只在首次 secrets 访问时惰性恢复（本 change 无 secrets 访问面，行为用引擎级测试覆盖）；退出时清内存 DEK、不删除钥匙串条目。
- **双平台**：Windows Credential Manager 与 Linux Secret Service 探针/降级；Windows ACL 与 Linux `0700/0600`（数据目录必须在 ext4，不得 `/mnt/*`）；keyfile 与 agent 材料目录受限权限；错误码稳定使用 `E_AUTH/E_IO/E_CONFLICT/E_INVALID/E_UNSUPPORTED`。
- **契约同步（实施第一步，先文档后代码）**：architecture 中有三处“已定义但未精确到可实现”的点先写清楚再改代码——IPC vault 方法清单（§5.12/§7.4：§7.4 列 10 个方法，P0 注册表只有 6 个）、`vault status.session.keyring` 的字段形状（§7.7）、vault 元数据损坏与 `/health.ready` 的关系（§7.3 vs §10.3）；另明确 `vault list` 在无 vault 时的行为与排序。对外契约（CLI JSON、IPC 方法、错误码、数据格式）只在 architecture 更新并加代码常量对照测试后才实现。

**明确不做 / 不属于本 change**：

- 审计日志、哈希链、轮转与读取审计的 fail-closed 实现（`p1-audit-core`）；`secret_*` MCP 工具与 `vault get` 明文读取（`p1-secrets-agent`，依赖审计）——本 change 只交付条目加解密原语；`kb_status`。
- P2/P3 的 sync/backup/share 与 vault 的集成（本 change 只保证格式与 API 可供后续 change 使用，备份包已按 §6.8 含 `secrets/.vault/**`，不在本 change 实现）。
- 不实现 GUI/云/向量/多人等 V1 非目标（§1.4/§1.6）；不改 P0 已发布契约（notes/index/MCP 2026-07-28 stateless、错误码数值、已登记 IPC 方法语义），IPC 仅做加法。
- 不做 24 h soak、不调整 §9.1/§9.1.1 预算与门槛；argon2 峰值 RSS 只按 §9.2/§9.3 口径实测记录，不并入稳态 RSS 判定。

## Capabilities

### New Capabilities

- `vault`: 密码库核心的外部契约——控制文件格式与版本、KDF 参数上限、init/unlock/lock/passwd/recovery/keyfile、会话 TTL 与单飞、失败限速、lockPending、keyring 探针与降级、agent 材料生命周期、AAD 绑定的条目加解密原语、`vault status/list` 只读面、双平台权限与失败语义。

### Modified Capabilities

- `cli-contract`: 新增 `grain vault` 命令组的只读/写分类、stdin 凭据、一次性输出、`--json` 限制、退出码与 JSON 形状要求（以 ADDED requirement 增量，不重写无关 requirement）。
- `local-daemon`: 新增启动时只读打开 vault 元数据、不交互解锁、`lockPending` 跳过 keyring 恢复、会话惰性恢复与退出清 DEK 的要求（以 ADDED requirement 增量）。

## Impact

- **代码**：
  - `crates/grain-core/src/vault/`（新增：格式、KDF、密钥层级、会话、keyring、限速、agent、条目加解密）、`layout.rs`（vault 路径、`vault-state.json`、agent 机器级目录与 `dataDirKey`）、`protocol.rs`（IPC 方法常量加法与参数/返回类型）、`types.rs`、`config.rs`（`vault.*` 设置项已存在，仅补使用）、`engine/`（vault 服务与写操作接入 writer/写锁）。
  - `crates/grain-server/src/{ipc,daemon,doctor}.rs`、`crates/grain-cli/src/{lib,commands/*}`、`Cargo.toml`（新增 `argon2`/`aes-gcm`/`hkdf`/`zeroize`/`keyring` 依赖；需评估二进制体积、许可证与双平台可用性，AGENTS §5）。
- **契约/文档**：实施第一步先更新 `docs/architecture.md` §5.12/§7.4/§7.7（三处精确化）并按需更新 `docs/README.md` 索引；然后才改代码与测试。本规划未改 `docs/architecture.md`。
- **安全边界**：DEK/KEK/明文不落盘、不进日志/错误/索引/备份/git/分享（G8）；AAD 绑定 vaultId + 规范化相对路径（G9）；`lockPending` 与 keyring 失败 fail-closed；不改变威胁模型——同用户恶意进程、离线弱口令爆破、内存取证仍不承诺（`docs/feasibility-report.md` §6 #4/#7、`docs/architecture.md` §8.1）。
- **双平台**：Windows Credential Manager 与 Linux Secret Service（WSL/headless 不可用降级为进程内会话）；Windows ACL 与 Linux `0700/0600`；Linux 数据目录限 ext4、不得 `/mnt/*`；agent 材料目录 Windows `%LOCALAPPDATA%`、Linux XDG state；keyfile 48 B 权限。行为分别写入 `vault` spec 场景与 tasks 的 Windows/Linux 验证任务。
- **架构不变量**：Markdown 唯一事实源（G1）、单 daemon/单 writer 与写锁（G3/G12、§10.4）、intent 恢复（G4，本 change 不动笔记写路径）、索引可重建（G2）、密钥不落地（G8）、MCP 2026-07-28 stateless（§7.3）、错误码/限额稳定（G14）。新增 vault 控制文件属不可重建数据，必须随数据目录备份（§6.8 已包含）。
- **依赖关系**：本 change 是 `p1-secrets-agent` 的前置（后者依赖 vault API、AAD 原语、agent 验证原语）；`p1-audit-core` 可并行，审计落地后由 `p1-secrets-agent` 打开 `vault get`/`secret_*` 的明文读取路径。
- **可验证方式**：映射 `docs/architecture.md` §11.2 验收 7 的初始化/解锁/改密/恢复码/keyfile/换机恢复部分（读写条目全链路留给 `p1-secrets-agent`）；按 §11.1 的单元/集成/故障注入/双平台层验证；对应 `docs/feasibility-report.md` §7 #12（argon2 峰值 RSS）与 `docs/dual-platform-report.md` §2.1/§3.3（keyring 双平台）。未验证项必须标明：Windows Credential Manager 可用性为历史证据、本轮需重跑探针；Rust argon2 约 +65 MiB 峰值是 §9.2 推算、需实测确认；“换机恢复”用独立临时数据目录 + 无钥匙串环境模拟，不等同真实第二台机器（证据等级如实记录）。
