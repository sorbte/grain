# Tasks

> 本 change 属于 **P1 安全里程碑**（`docs/architecture.md` §13）。所有任务以「真实运行证据」为完成标准；依赖 `p1-vault-core`/`p1-audit-core` 的真实集成任务在对方可编译依赖出现前保持未勾选，不得以 fake 结果替代。

## 1. P1 契约与依赖接口（先行）

- [x] 1.1 文档先行：更新 `docs/architecture.md` 并同步 `docs/README.md` 索引——§7.1 新增 `secret list/get/set/delete` 与 `vault get` 选项（`--limit/--offset/--field/--json/--fields-stdin`）；§7.4 新增 `vault.set`/`vault.delete`/`vault.resolve`，给 `vault.get`/`vault.resolve` 增 `channel:"cli"|"mcp"`；§7.2 补 P1 工具面的 agent 门禁与结构化形状落地说明；§8.4 增 stdio secrets 授权行与 HTTP agent key 行；核对 §5.3/§5.5/§5.7/§6.6/§7.5/附录 A 无偏差。验证：`git diff --check`、人工核对表格/引用，`openspec validate p1-secrets-agent --strict` 通过，且实现开始前 docs 已包含上述行。
- [x] 1.2 在 `crates/grain-core/src/contracts.rs` 对齐/消费 `p1-vault-core` 的 `SecretsCrypto`（`vault_id`/`seal`/`open`、`Credential`、`VaultAccessError`）与 `p1-audit-core` 的 `AuditSink`/`AuditRecord` 接口，并在本 change 只提供测试 fake 与错误映射适配；若 sibling 尚未定义同名类型，先按 design 的形状定义消费端 trait 并在 1.3 对表，**不重复实现密码学/审计/agent 限速**。验证：`cargo check -p grain-core` 在接口就绪后通过；fake 驱动的 `cargo test -p grain-core contracts` 覆盖每个错误映射；`cargo clippy -p grain-core --all-targets -- -D warnings` 通过。
- [x] 1.3 与 sibling 契约对表：读取 `p1-vault-core`/`p1-audit-core` 的 change 产物与落地代码，逐项核对 1.2 用到的 API；若名称/类型不同，在 `grain-server`/`grain-core` 边界加适配层，并把偏差回写 `design.md`「与 docs 的对应与偏离」。验证：核对的每个符号在对方代码中存在（`grep`/`cargo doc` 或源码引用），或写明未归档阻塞；design.md 更新可见。
- [x] 1.4 依赖门禁：确认 `p1-vault-core` 与 `p1-audit-core` 至少一个可编译依赖（真实模块被 `use` 后 `cargo check` 通过）；否则任务 4.8/5.7(解锁部分)/6.1/6.2 保持未勾选并记录 blocked 原因。验证：`cargo check -p grain-core` 与 `cargo check -p grain-server` 在接入真实模块后通过，或任务中记录 blocked 证据。

## 2. P1 Secrets 格式与模型（单元）

- [x] 2.1 实现条目外壳解析/序列化：frontmatter（`title`/`created`/`updated`）+ 唯一 `grain-secret` 块（`v`/`vault`/`nonce`/`data`/`tag`）；块 `v>1` → `E_UNSUPPORTED`，缺行/非法 base64/nonce/tag 长度错 → `E_IO(secret_integrity)`。验证：`cargo test -p grain-core secrets::shell` 覆盖往返、版本、每种损坏形态；失败路径不返回部分明文。
- [x] 2.2 实现 payload v1 校验：UTF-8 JSON、有序非空 `fields`、key 正则 `^[a-z][a-z0-9_-]{0,63}$` 且唯一、每值 ≤8 KiB、整载荷 ≤16 KiB、`v>1` → `E_UNSUPPORTED`；违规 `E_INVALID` 带 `context.field` 且零写入。把 8 KiB/16 KiB/1–50 refs 等限额加进 `grain-core/src/constants.rs` 单一来源并加契约测试。验证：`cargo test -p grain-core secrets::payload` 覆盖边界值（8 KiB/16 KiB 的 ±1）、重复 key、空数组、非法 key；`cargo test -p grain-core constants` 断言常量值与架构一致。
- [x] 2.3 实现 AAD 构造与路径规范化（`main:v1:<vaultId>:<规范化相对路径>`，统一 `/`、NFC、原大小写、去 `./`），并用 fake `SecretsCrypto` 验证：每次 seal 新 nonce；换路径/换 vaultId 的 open → `E_IO(secret_integrity)`；密文跨 AAD 复制被拒。验证：`cargo test -p grain-core secrets::aad` 覆盖 AAD 字符串与失败用例。
- [x] 2.4 实现 title→path 映射与冲突：同 title 同路径；不同 title 同 slug 追加 `-2`…`-999`；耗尽 `E_CONFLICT`；NFC/casefold 判定两平台一致。验证：`cargo test -p grain-core secrets::slug` 覆盖 `Foo`/`foo`、NFC/NFD、保留名、段尾点/空格矩阵。
- [x] 2.5 实现引用解析器：`title` / `title#field`、1–50、按第一个 `#` 分割、非法 ref（空/`#field`/`title#`/控制字符/超 50）→ `E_INVALID`；顺序与重复语义按 design D10。验证：`cargo test -p grain-core secrets::refs` 覆盖边界与错误。

## 3. P1 Secrets 存储读写路径（engine/authority）

- [x] 3.1 扩展 engine 写入/删除/恢复路径支持 `domain=secrets`：authority `files` 行、对象写入、intent 收敛可用，但**不补 Tantivy doc、不写 `notes_scan`**。验证：`cargo test -p grain-core engine::secrets` 断言 authority 行存在、Tantivy `num_docs` 不变、`notes_scan` 无该路径；`cargo test -p grain-core authority` 无回归。
- [x] 3.2 `secret_list`：从 authority 现存 `domain=secrets` 行按 path 升序分页（默认 100/上限 1000），从权威对象外壳读 `title/created/updated`，不解锁不解密、不写审计；页内对象缺失/哈希不符 → `E_IO(object_integrity)` 不静默跳过。验证：`cargo test -p grain-core secrets::list` 覆盖加锁可列、分页/total/越界空页、损坏对象、无 project/tags 过滤。
- [x] 3.3 `secret_get`：title→files→对象→校验 sha256→解析→`open`→payload；覆盖 `E_NOT_FOUND`、`E_AUTH`（无 vault/锁定）、`E_IO(object_integrity)`、`E_IO(secret_integrity)`、`E_UNSUPPORTED`，并证明对象损坏时不回退磁盘文件字节。验证：`cargo test -p grain-core secrets::get` 全部错误码断言；外部改写 `secrets/*.md` 后读取仍返回权威对象内容。
- [x] 3.4 `secret_set`：校验→定位同 title 旧条目/生成 slug→seal→组装外壳→§6.1 intent 写入→覆盖时 trash 登记；返回 `{path,action:"created"|"replaced"}`。验证：`cargo test -p grain-core secrets::set` 覆盖新建/替换/同 slug 冲突/字段超限零写入；**崩溃注入**覆盖 `prepared`/`file_written`/`authority_committed` 三态（kill 模拟或故障注入）重启后收敛且幂等重试不产生双条目；覆盖后旧版本可 `trash restore`。
- [x] 3.5 `secret_delete`：要求可解密凭据→登记 trash→删文件与 `files` 行（不补索引、不写读取审计）；目标 path 被占的 restore 返回 `E_CONFLICT`。验证：`cargo test -p grain-core secrets::delete` 覆盖删除/恢复/冲突/锁定 `E_AUTH`；**崩溃注入**覆盖删除 intent 的 `prepared`/`file_written`/`authority_committed` 三态、重复删除幂等。
- [x] 3.6 `secret_resolve`：1–50 refs 部分成功，resolved 带有序 fields，unresolved 用 `not_found|field_not_found|secret_integrity|vault_locked`；逐条审计（fake）成功后才返回；限制/语法错 `E_INVALID` 零数据访问。验证：`cargo test -p grain-core secrets::resolve` 覆盖部分成功、每种 reason、数量边界、审计调用顺序与条数。
- [x] 3.7 审计 fail-closed：注入 `AuditSink` 失败（伪造 IO/满盘/损坏），`secret_get`/`secret_resolve`/`vault get` 返回 `E_IO` 且**零明文**；`secret_list` 不受影响；审计记录通道/操作/相对路径字段正确且不含字段值。验证：`cargo test -p grain-core secrets::audit` 用失败 fake 断言无明文路径；成功 fake 断言 `read`/`resolve` 行内容。
- [x] 3.8 明文隔离负向测试：写入含唯一 sentinel 的条目后，断言 sentinel 不出现在索引目录、`notes_scan`、`daemon.log`、`audit.jsonl`、list/错误响应中；`kb_search` 搜 sentinel 零命中且 reason 正确。验证：`cargo test -p grain-core secrets::isolation` 与 `cargo test -p grain --test e2e_acceptance <name>`。

## 4. P1 MCP 工具面

- [x] 4.1 注册 P1 14 工具：8 个 `kb_*` + `kb_status` + `secret_list/get/set/delete/resolve`；`tools/list` 顺序/数量/描述/注解（`secret_get`/`secret_resolve` 非只读且写审计、`secret_set`/`secret_delete` 写、`secret_list`/`kb_status` readOnly）与 `structuredContent` 形状按 §7.2；参数在访问数据前校验；同步更新 `grain-core/src/constants.rs` 的工具面常量与 `p0_tool_surface_is_exactly_eight` 契约测试（改成 P1 面，保留对 `staging_*` 不暴露的断言），不静默删除 P0 断言。验证：`cargo test -p grain-server mcp::tools` 断言 tools/list 恰好 14 且不含 `staging_*`；`cargo test -p grain-core constants` 通过；非法参数 `E_INVALID` 且零数据访问。
- [x] 4.2 HTTP agent 门禁：解析 `X-Grain-Agent-Key`（带/不带连字符的 64 hex），每请求调用 `SecretsCrypto::open/seal` 验证、不缓存、不建会话；`secret_*` 缺失/无效/吊销/材料损坏 → `E_AUTH`（HTTP 200 + `isError:true`）且零明文；`kb_*` 完全不读该头。验证：`cargo test -p grain-server mcp::agent_gate` 用 fake vault 覆盖 header 变体、吊销后下一请求生效、`kb_search` 不受影响。
- [x] 4.3 按 label 限速：用 fake vault 返回 `RateLimited`/`AuthDenied` 序列，断言 `vault.agentMaxFailures`/`vault.agentLockSeconds` 语义由 vault-core 契约执行、一个 label 锁定不影响其他 label 与 `kb_*`。验证：`cargo test -p grain-server mcp::agent_ratelimit` 覆盖锁定窗口、其他 label 放行、重启不持久化（fake 状态）。
- [x] 4.4 结构化输出/分页/错误映射：`secret_list` 的 `{entries,total,limit,offset}`、分页默认/上限/越界空数组；`secret_get` 的 `{entry:{...fields}}`；`secret_set/delete` 的 action/trashId；`secret_resolve` 的 resolved/unresolved；`kb_status` 与 `index.status` 同形。验证：`cargo test -p grain-server mcp::structured` 覆盖成功与 `E_*` 映射表每一行。
- [x] 4.5 HTTP e2e（fake vault/audit，test build）：真实 daemon + 临时数据目录 + MCP client；断言 14 工具、`secret_list` 无 agent 可列、`secret_get` 缺 agent key `E_AUTH`、有效 key 返回明文、`kb_*` 不受影响、日志无明文。验证：`cargo test -p grain --test e2e_acceptance mcp_http_secret_agent` 通过并保留输出证据。
- [x] 4.6 stdio e2e：stdin/stdout 帧纪律（stdout 只有 JSON-RPC），锁定态 `secret_*` → `E_AUTH`、`kb_search` 正常；解锁态（gated 于 vault-core）`secret_get` 成功且审计通道 `mcp`。验证：`cargo test -p grain --test e2e_acceptance stdio_secret_authorization -- --test-threads=1`；解锁部分在 sibling 可用前保持未勾选。
- [x] 4.7 更新 `preflight/mcp-e2e` 产品断言与 P0 断言：tools/list 从「恰好 8」改为 14；新增 agent key 头、`secret_*` 的 401/E_AUTH、无 `staging_*`、无 session/无明文泄漏断言。验证：`pwsh -File preflight/mcp-e2e/run-product-e2e.ps1`（Windows）与 Linux harness 复跑 exit 0，证据 JSON 无 FAIL。
- [x] 4.8 真实集成 e2e（gated）：接入真实 vault-core/audit-core 后，HTTP 用真实 agent 创建/吊销、真实 DEK 解密、真实 audit 行；断言吊销即时、真实按 label 限速（连续失败锁定、其他 label 与 `kb_*` 不受影响）、审计 fail-closed、`kb_*` 不回归。验证：`cargo test -p grain --test e2e_acceptance mcp_http_secret_real_integration`；sibling 未归档时保持未勾选并记录 blocked。

## 5. P1 CLI 命令与 IPC

- [x] 5.1 命令树：`secret list/get/set/delete` 与 `vault get`，选项 `--limit/--offset/--field/--json/--fields-stdin`；未知命令/选项退 2；`--json` 只注册在读取命令；`secret set` 缺 stdin payload → `E_INVALID` 退 2。验证：`cargo test -p grain-cli command_tree` 覆盖解析、help、退 2 矩阵。
- [x] 5.2 读取命令：`secret list` 经 IPC `vault.list` 输出元数据（锁定也可用）；`secret get`/`vault get` 经 IPC `vault.get` 输出明文到 stdout、stderr 提示终端风险、`--json` 形状为 `{entry:{...}}`；daemon 写审计在返回明文前。验证：`cargo test -p grain-cli secret_read` 用临时数据目录 + daemon 覆盖 stdout/stderr 分离、JSON 形状、锁定 `E_AUTH` 退 3。
- [x] 5.3 `secret set`：从 stdin 读 payload v1，校验后在 argv 中无字段值；替换后读回一致；非法 payload 退 2 零改动；锁定 `E_AUTH` 退 3。验证：`cargo test -p grain-cli secret_set` 检查进程参数不含明文（测试记录 argv）、stdin 缺失/超限、JSON 输出。
- [x] 5.4 `secret delete`：要求解锁凭据；删除后 list/get 不可见、返回 trashId；`trash restore` 可恢复；锁定退 3；不写读取审计。验证：`cargo test -p grain-cli secret_delete` 覆盖删除/恢复/冲突/审计文件无 read 行。
- [x] 5.5 IPC 扩展：消费 `p1-vault-core` 已提供的 `vault.list`；实现 `vault.get`/`vault.set`/`vault.delete`/`vault.resolve` dispatch 与 `channel` 元数据（默认 `cli`，仅接受 `cli|mcp`）；stdio 代理传 `mcp`，CLI 不传。验证：`cargo test -p grain-server ipc::vault` 覆盖方法、参数校验、非法 channel `E_INVALID`，以及审计通道 cli/mcp 的差异；不重复实现 `vault.list`。
- [x] 5.6 错误/退出码契约：CLI 错误输出走 stderr、`E_INVALID` 退 2、其余 `E_*` 退 3；错误文本不含明文/绝对路径；与 MCP structuredContent 同源常量。验证：`cargo test -p grain-cli exit_codes` 表驱动覆盖每个错误码；`cargo test -p grain-cli output_contract`。
- [x] 5.7 CLI e2e：临时数据目录 + 真实 daemon 跑 `secret list/get/set/delete` 与 `vault get` 全链路；解锁/锁定部分 gated 于 vault-core；断言明文只 stdout、退出码、审计通道 `cli`。验证：`cargo test -p grain --test e2e_acceptance cli_secret_flow -- --test-threads=1`；未解锁部分在 sibling 可用前未勾选。

## 6. P1 集成验收与双平台

- [x] 6.1 验收 7 读写/引用/审计链路（gated 于 vault-core/audit-core）：`vault init` → `unlock` → `secret_set` → `secret_get` → `secret_resolve`（部分成功）→ `passwd` 后重读 → 用恢复码重读 → 把数据目录冷拷贝到新临时目录（换机式迁移）后 `unlock` 再 `secret_get`；每步断言 AAD 可解、审计 fail-closed、明文只出现于读面。验证：`cargo test -p grain --test e2e_acceptance acceptance7_secrets_chain -- --test-threads=1`，证据写入 `preflight/results/p1-secrets-agent/`；sibling 未归档时保持未勾选。
- [x] 6.2 审计 fail-closed 与轮转交互（gated 于 audit-core）：audit 文件不可写/损坏/轮转中读取时 `secret_get` 返回 `E_IO` 零明文、`secret_list` 仍可用；通道 `cli`/`mcp`/`mcp-agent-<label>` 归属正确；不手改 `preflight/results` 历史证据。验证：现场注入 + `cargo test -p grain --test e2e_acceptance audit_fail_closed_secrets`；未归档时保持未勾选。
- [x] 6.3 Windows 验证：Windows 11 x64 上跑 `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --all-targets`；`pwsh -File preflight/ci/run-local-matrix.ps1`；临时数据目录验证 secrets 文件 DACL 仅当前用户、长路径/非 ASCII title、打开句柄下替换失败返回可操作 `E_IO`。证据：`preflight/results/p1-secrets-agent/ci/windows.json` 与 ACL 探针。
- [x] 6.4 Linux 验证：在 ext4（非 `/mnt/*`）上跑同一组 fmt/clippy/test + `bash preflight/ci/run-local-matrix.sh`；验证 `secrets/` 目录 `0700`、文件 `0600`、权限过宽 `E_IO`、目录 fsync 失败可观察。证据：`preflight/results/p1-secrets-agent/ci/linux.json` + 权限探针；WSL2 结果注明非原生 Linux。
- [x] 6.5 P0 回归门禁：P1 接入后 P0 既有 e2e 19/19 与 `kb_*` 契约不回归（tools/list 只按本 change 更新预期到 14），检索/笔记/备份无关路径不变。验证：`cargo test -p grain --test e2e_acceptance -- --test-threads=1` 与双平台矩阵通过；逐项对照 P0 证据组。
- [x] 6.6 证据与文档收尾：在 `preflight/results/p1-secrets-agent/` 写 JSON/Markdown 证据索引与残余风险（未知代理指纹不限速、stdin payload 终端风险、P2/P3 未覆盖的备份/分享重加密），更新 `docs/README.md` 索引（如新增文档）与验收报告章节；区分已验证/未验证，不勾选未闭环项。验证：证据文件可解析、`git diff --check`、`openspec validate p1-secrets-agent --strict` 通过。

## 未闭环项（显式保留，归档前不得声称通过）

- `p1-vault-core`/`p1-audit-core` 未归档时的真实集成任务（1.4 门禁后放开、4.8、5.7 解锁部分、6.1、6.2）一律保持未勾选并记录 blocked 证据。
- 环境阻塞项沿用 P0 结论（Windows 跨会话/RDP、Windows 50k 冷重建、24 h soak 延期 P4、Linux 二进制体积、operator 私有语料），本 change 不重测、不宣称已闭环。
- 备份/分享路径的 secrets 重加密（P2/P3）不在本 change 验证范围；换机恢复只验证文件级搬迁 + 重新解锁。

## Workflow follow-up

- 待 `p1-vault-core`/`p1-audit-core` 归档且 6.1/6.2 有真实证据后再评估本 change 归档；归档前确认 tasks 勾选与真实运行证据一致。
- 归档后同步 `openspec/specs/mcp-interface`、`openspec/specs/cli-contract` 与新 `openspec/specs/secrets`，并更新 `docs/README.md` 索引。
