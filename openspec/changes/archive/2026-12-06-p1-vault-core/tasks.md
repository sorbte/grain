# Tasks

> 本 change 的全部任务属于 `docs/architecture.md` §13 的 **P1 安全** 里程碑。审计日志（`p1-audit-core`）、`vault get`/`secret_*` 工具与 `kb_status` 不属于本 change，不出现在任务中（边界见 proposal 与 design Open Questions）。

## 1. P1 契约与文档同步（先文档、后代码）

- [x] 1.1 更新 `docs/architecture.md` 的 vault 精确契约：§5.12 版本表与 §7.4 确认 vault-core 的 9 个 `vault.*` IPC 方法（已登记 6 个中除 `vault.get` 外的 5 个 + `vault.passwd`/`vault.agent.create`/`vault.agent.list`/`vault.agent.revoke` 四个加法登记；`vault.get` 由 `p1-secrets-agent` 实现）、§7.7 `vault status` 的 `session.keyring` 形状、§7.3/§10.3 的「vault 元数据损坏与 `/health.ready`」关系、§7.4/§7.7 的 `vault list` 无 vault 行为与排序；同步 `docs/README.md` 索引。验证：`git diff -- docs/architecture.md` 只包含上述 §；`grep` 到新增字段/方法；`openspec validate p1-vault-core --strict` 通过。
- [x] 1.2 建立 vault 契约单一来源并加对照测试：`IPC_METHODS` 的 vault 方法常量、`E_AUTH/E_IO/E_CONFLICT/E_INVALID/E_UNSUPPORTED` 映射、附录 A 的 `vault.*` 限额引用集中到一处，测试断言文档/常量/CLI 三方一致。验证：`cargo test -p grain-core -p grain-cli` 中的 vault 契约对照测试通过。
- [x] 1.3 评估并引入依赖 `argon2`、`aes-gcm`、`hkdf`、`zeroize`、`keyring`、`base64`：许可证（`cargo deny check`）、双平台可用性、release 二进制体积增量记录到证据目录；不引入 unsafe。验证：`cargo deny check` 通过（豁免需记录理由）；`cargo build --release` 成功并被记录体积。

## 2. Vault 格式与密钥层级（核心原语）

- [x] 2.1 实现 `vault::format`：`meta.json`/wrap/`vault-state.json` 的 v1 serde 结构、未知字段忽略、`v>1 → E_UNSUPPORTED`、缺字段/类型错 `E_INVALID`、截断损坏 `E_IO`、`id`/`vaultId` 长度校验。验证：`cargo test -p grain-core vault::format` 覆盖往返、版本、类型/损坏分类、未知字段保留场景。
- [x] 2.2 实现 `vault::kdf`：读取端先校验 `m≤1 GiB/t≤64/p≤64/m≥8p/salt 16 B/output 32 B` 再派生；argon2id/hkdf-sha256/raw 三变体；init/unlock/passwd 共用一个单飞队列。验证：`cargo test -p grain-core vault::kdf` 用计数桩证明超限参数不调用 argon2、合法参数生效、hkdf 字段校验、并发排他。
- [x] 2.3 实现密钥层级：`wrap = AES-256-GCM(KEK, 12 B nonce, DEK)`、KEK 三种来源、同类型多 wrap 逐个尝试、错误 KEK/篡改 wrap 的错误分类。验证：`cargo test -p grain-core vault::keys` 覆盖各凭据得到同一 DEK、篡改/错误 KEK、双 wrap 场景。
- [x] 2.4 实现条目原语 `vault::entry`：AES-256-GCM（12 B 随机 nonce、16 B tag 分离）、AAD `main:v1:<vaultId>:<规范化路径>`（`/`、NFC、原大小写、去 `./`、拒绝 `..`/绝对/符号链接逃逸、限定 `secrets/*.md`）、payload v1 校验（有序非空 fields、key 正则/唯一、单值 ≤8 KiB、整包 ≤16 KiB）、改名解密后重加密。验证：`cargo test -p grain-core vault::entry` 覆盖 AAD 路径/vault 错配（`E_IO` + `reason=secret_integrity`）、payload 限额、`v>1`、nonce 唯一。
- [x] 2.5 实现密码策略：≥12 Unicode 码点、不截断、内置弱口令表（不区分大小写）`E_INVALID`、<60 bit 仅警告。验证：`cargo test -p grain-core vault::password` 覆盖短/弱/12 码点 CJK/低熵警告。

## 3. Vault 生命周期、会话、keyring 与 agent（领域服务）

- [x] 3.1 实现 `vault init`：生成 DEK/`vaultId`/恢复码；先写 password/recovery/可选 keyfile wrap，最后原子写 `meta.json`；已存在 `E_CONFLICT` 零覆盖；残留 wrap 视为未创建可重试；恢复码只返回一次、不建会话；`--keyfile` 不存在则生成 48 B 并复核权限。验证：`cargo test -p grain-core vault::tests::init` + 临时目录集成测试；含一次「部分 wrap 后重启再 init」的幂等/崩溃用例。
- [x] 3.2 实现 `vault unlock`：password/recovery-code/keyfile 三选一、恢复码规范化、同类型多 wrap 逐个尝试、无 vault `E_NOT_FOUND`、错误凭据 `E_AUTH`、不泄漏凭据。验证：`cargo test -p grain-core vault::tests::unlock` 覆盖各路径与错误码。
- [x] 3.3 实现会话状态机与限速：TTL 不续期、`vault.persistSession` 显式开启、全局 argon2 单飞、连续失败达到 `unlockMaxAttempts` 后锁 `unlockLockSeconds`、重启清零；时钟可注入（测试构造器）。验证：`cargo test -p grain-core vault::session` 覆盖 TTL 到期、读取不续期、5 次失败锁定、正确凭据在锁定期被拒、新实例计数清零。
- [x] 3.4 实现 `vault lock` 与 `lockPending`：先原子写 `{v:1,lockPending:true,updatedAt}` → 清内存 DEK → 删钥匙串条目 → 写 `lockPending=false`；删除失败 `E_IO` 且保持 true；不可读状态按 true（fail-closed）；幂等。验证：`cargo test -p grain-core vault::tests::lock` + 两次 lock 幂等用例 + keyring 删除失败桩。
- [x] 3.5 实现 `vault passwd`：必须已解锁（否则 `E_AUTH` 零写入）、新 salt/KEK/新 password wrap 先原子写、成功后删旧 wrap、条目与其它 wrap 不变、失败保留旧 wrap。验证：`cargo test -p grain-core vault::tests::passwd` 覆盖成功（旧密码失效、条目字节不变）、锁定、弱密码零写入、以及「新 wrap 后、删旧前崩溃」双密码可用用例。
- [x] 3.6 实现 `vault agent create/list/revoke`：机器级目录（Windows `%LOCALAPPDATA%`、Linux XDG state，按 `dataDirKey` 分目录）内的 v1 材料 + `label` + `fingerprint=sha256(授权码)`；label 唯一 `E_CONFLICT`、授权码只返回一次、list 无需解锁且只读 `label/fingerprint/createdAt`、revoke 即时删材料、材料缺失/损坏按无效处理；测试用环境变量覆盖机器级目录。验证：`cargo test -p grain-core vault::agent` 覆盖创建/列表/吊销/重复 label/损坏材料，且断言数据目录内没有材料副本。
- [x] 3.7 实现 keyring 抽象：`Backend` trait + 真实后端（Windows Credential Manager / Linux Secret Service）+ `FakeBackend`；写-读-删探针 2–3 s 超时，成功才缓存 `{v,vaultId,dek,unlockedAt,expiresAt}`；读取校验 `vaultId`、不匹配丢弃；不可用降级进程内会话、禁止明文文件/keyctl 回退。验证：`cargo test -p grain-core vault::keyring` 用 Fake 覆盖 available/unavailable/timeout/vaultId 错配/无持久会话，且 `vault status` 的 keyring 报告与后端状态一致。
- [x] 3.8 实现 `vault list` 只读元数据：扫描 `secrets/*.md` 的明文 frontmatter（复用容错读取路径，不调用写/规范化函数），只输出 `path/title/created/updated`，分页默认 100/上限 1000、空结果成功，不创建 `secrets/`、不解锁、不取写锁。验证：`cargo test -p grain-core vault::list` 覆盖锁定态可列、分页字段、无 vault 空页退 0、命令前后数据目录无新增文件。

- [x] 3.9 实现 agent 凭据验证与按 label 限速：`verify_agent(key) -> AgentIdentity` 常量时间校验、每次请求不缓存、不建会话；按 label 分桶执行 `vault.agentMaxFailures`/`vault.agentLockSeconds`，未知指纹廉价 `E_AUTH` 且不建全局桶，一个 label 锁定不影响其他 label/`kb_*`；把 `Credential::AgentKey` 的验证/限速接入条目加解密门面供 `p1-secrets-agent` 消费。验证：`cargo test -p grain-core vault::agent` 覆盖有效/未知/吊销/损坏、第 N 次失败锁定、锁定期正确凭据也拒绝、其他 label 正常、未知指纹不建桶；`cargo test -p grain-server` 证明 server 层没有第二份计数器。

## 4. Daemon 启动、关闭与 IPC 接入

- [x] 4.1 在 `Engine` 接入 `VaultManager::open_readonly`：只读打开元数据（存在性/版本/`lockPending`），不交互解锁、不建 `secrets/` 骨架、不启动 keyring 恢复；`lockPending=true`（或状态缺失/不可读）跳过恢复；关闭时清内存 DEK、不删钥匙串条目。验证：`cargo test -p grain-server vault_startup` 覆盖无 vault/lockPending/正常锁定/关闭后 FakeBackend 条目仍在；启动耗时预算不受影响。
- [x] 4.2 在 `grain-server` IPC dispatch 实现 `vault.status/list/create/unlock/lock`，并按 §7.4 加法实现 `vault.passwd`/`vault.agent.create/list/revoke`（vault-core 共 9 个；`vault.get` 留给 `p1-secrets-agent`）；参数/返回形状与 §7.4/§7.7 一致，未知方法仍 `E_UNSUPPORTED`；`IPC_METHODS` 扩充且 CLI 常量对照测试通过。验证：`cargo test -p grain-server ipc::vault` 覆盖每个方法的成功/错误码与 JSON 形状。
- [x] 4.3 把 vault 写操作接入 daemon 写锁与 writer：`init/passwd/agent create/agent revoke` 走串行写路径，长维护写持锁时返回 `E_BUSY`，读命令不取写锁且可在写锁期间完成；派生在 writer 单飞队列内执行（短暂阻塞排队写、无部分状态；design D4 实现落地）。验证：`cargo test -p grain-server vault_write_lock` 用受控长写注入并发场景，断言 `E_BUSY` 与无部分 vault 状态。
- [x] 4.4 接入 `doctor check`（只读）与 `--fix-acl`：报告 vault 元数据可解析/版本/`lockPending`/权限/keyfile/agent 材料问题；`--fix-acl` 复用现有 DACL 修复并覆盖 vault 路径；默认 `doctor` 不修改 vault、不探针 keyring。验证：`cargo test -p grain-core doctor::vault` 与 `cargo test -p grain-server doctor` 覆盖健康/损坏/不可修复三种路径。

## 5. CLI 命令组与输出

- [x] 5.1 在 `grain-cli` 增加 `vault` 命令组与参数：只读 `status/list/agent list`（`--json`），写 `init/unlock/lock/passwd/agent create/revoke`（不接受 `--json`），密码/恢复码/新密码只经 stdin 选项，keyfile 只经路径；冲突凭据在连接 daemon 前退 2。验证：`cargo test -p grain-cli vault_parse` 覆盖每条命令、写命令带 `--json` 退 2、冲突凭据退 2。
- [x] 5.2 实现 CLI 执行与输出：调用 IPC、只读命令 JSON 形状、恢复码/agent 授权码只打印一次并提示终端风险、unlock 报告会话过期或持久会话、退出码 2/3 映射、错误脱敏。验证：`cargo test -p grain-cli vault_exec` + 临时数据目录 e2e：`vault init → status → unlock → lock → passwd → agent create → agent list → agent revoke` 全部按契约退出码通过。
- [x] 5.3 验证只读 vault 命令不产生用户骨架、不改 `vault-state.json`、不取写锁，且 `vault status` 在无 vault 时退 0。验证：CLI e2e 前后对临时数据目录做文件树/哈希快照对比，断言只读命令零新增/零修改。

## 6. 双平台、故障注入与测量证据

- [x] 6.1 Linux/WSL2（ext4，数据目录不得 `/mnt/*`）验证：`secrets/.vault/` 与 keyfile `0700/0600` 复核、过宽权限 `E_IO`、`/mnt/*` 数据目录被拒、无 Secret Service 时降级进程内且 `vault status` 如实报告；记录原始证据到 `preflight/results/p1-vault-core/linux/`。验证：脚本输出 JSON + `cargo test` 在 WSL2 ext4 通过。
- [x] 6.2 Windows 原生验证：vault 路径 DACL 仅当前用户 + SYSTEM/Administrators 只读（失败 `E_IO`）、长路径（>260 字符）vault 路径可用、Credential Manager 探针可用性重跑（历史证据为报告文字，本轮必须重跑并分级记录）、CLI e2e 通过；记录原始证据到 `preflight/results/p1-vault-core/windows/`。验证：Windows 门禁脚本输出 JSON + `cargo test` 通过。
- [x] 6.3 故障注入矩阵：在 init「部分 wrap 后」、passwd「新 wrap 后、删旧前」、lock「清 DEK 前」、agent create「材料写入后」注入进程退出（`#[cfg(debug_assertions)]` 测试钩子，参考现有 `GRAIN_TEST_*` 模式），重启后断言：未创建/双 wrap/`lockPending` 保持/材料与 label 一致；生产构建不含钩子。验证：脚本运行每个崩溃点并把原始日志与断言结果写入 `preflight/results/p1-vault-core/crash/`。
- [x] 6.4 测量 argon2 峰值与稳态内存（`docs/feasibility-report.md` §7 #12、`docs/architecture.md` §9.2/§9.3）：Linux `VmHWM`/`VmRSS`、Windows `PeakWorkingSet64`/`WorkingSet64` 近似，各 3 次，写操作后至少 2 s 再采稳态；记录单飞生效与并发场景；数字只记录、不改 §9.1 门槛，并区分已验证/报告文字。验证：`preflight/results/p1-vault-core/memory/` 含原始样本与汇总；报告不把 Derivation 峰值并入稳态预算。
- [x] 6.5 keyring 探针矩阵证据：Windows Credential Manager 成功（写-读-删）、WSL/headless 无 Secret Service 失败降级、2–3 s 超时、`vaultId` 不匹配丢弃；写 `preflight/results/p1-vault-core/keyring/`，结论如实分级（历史证据不得当本轮实测）。验证：证据 JSON 逐项有平台/探针参数/结果，报告与证据一致。

## 7. 验收映射、回归与证据索引

- [x] 7.1 产出验收 7 的部分映射报告：初始化 / 解锁 / 改密 / 恢复码 / keyfile / 换机恢复（把临时数据目录复制到第二个临时目录并用独立机器级状态目录模拟换机，验证密码、恢复码、keyfile 均可解锁且条目原语可读）；明确「读写 secrets 全链路」留给 `p1-secrets-agent`、审计留给 `p1-audit-core`；写 `docs/p1-vault-acceptance.md` 并登记 `docs/README.md`。验证：报告含每条验收项 ✅/❌/not measured、证据路径与 REP；链接可解析。
- [x] 7.2 全量回归：Windows 与 WSL2/ext4 各跑 `cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`、既有 P0 e2e；抽查 50k `grain bench` 与 daemon 稳态 RSS 未被 vault 打开/会话改变（信息性，不改 §9.1 判定）。验证：双平台命令全绿、e2e 数与 P0 基线一致、失败项如实记录。
- [x] 7.3 独立 spec verify 与归档前检查：对 `vault`、`cli-contract`、`local-daemon` 三个 delta 做独立 verify（每 spec 修复循环 ≤3 轮），verdict 写入 `preflight/results/p1-vault-core/verify/`；跑 `openspec validate p1-vault-core --strict`；建 `preflight/results/p1-vault-core/README.md` 证据索引并登记 `docs/README.md` / `preflight/README.md`。验证：0 CRITICAL、strict validate 通过、索引中每个路径存在。
- [x] 7.4 记录移交与未验证项：agent 凭据验证与按 label 失败限速**属于本 change**（`p1-secrets-agent` 只消费 `Credential::AgentKey` 的验证结果，不维护第二份计数器）；`vault get`/`secret_*` 明文读取属于 `p1-secrets-agent`（依赖 `p1-audit-core` 的 fail-closed 审计）；Windows keyring 与 argon2 峰值证据按「已验证/报告文字」分级；不把未验证项勾成完成。验证：报告与证据索引中这些项标 `not measured`/`deferred` 并写清原因。

## Workflow follow-up

- 归档前确认 7.3 的 strict validate、独立 verify 与证据索引均通过；任务 checkbox 与真实证据一致，未闭环项保持未勾选并在报告中保留。
- 归档后确认 `openspec/specs/{vault,cli-contract,local-daemon}/spec.md` 已吸收 delta（`vault` 为新 capability），并检查 `docs/README.md` 索引与 `p1-secrets-agent` 的依赖说明。
- 向用户报告：已验证/未验证项、双平台差异、`vault get`/agent 限速的移交边界、证据路径与复跑命令。
