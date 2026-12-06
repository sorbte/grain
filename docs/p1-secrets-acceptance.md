# P1 密码条目与 agent 门禁（`p1-secrets-agent`）验收报告

- OpenSpec change：`openspec/changes/p1-secrets-agent/`
- 设计事实源：`docs/architecture.md`（§5.3/§5.5/§5.7/§6.6/§7.1/§7.2/§7.4/§8.4/§11.2/§13）
- 证据根：`preflight/results/p1-secrets-agent/`（索引见其 `README.md`）
- 生成时间：2026-12-06（Windows 11 x64 + WSL2 Ubuntu 22.04）
- 结论：Windows 本机门禁、Linux ext4 源码副本全量 workspace/e2e、双平台本地 CI 矩阵均通过；
  **原生 Linux x64（非 WSL2）仍未实测**（见 §8）。Linux 首轮暴露并修复了 `secrets/*.md`
  未强制 0600 的真实缺陷；独立 verify 见 `preflight/results/p1-secrets-agent/verify/independent-review.md`。

## 1. 实现范围

| 任务 | 落地 | 主要文件 |
|---|---|---|
| 1.1 文档先行 | `docs/architecture.md` §7.1/§7.4/§7.2/§8.4/§6.6 更新 + `docs/README.md` 索引；`openspec validate --strict` 通过 | `docs/architecture.md`、`docs/README.md` |
| 1.3/1.4 sibling 对表 | 与已归档 `p1-vault-core`/`p1-audit-core` 的逐符号对表写入设计文档；真实模块接入后 `cargo check` 通过 | `openspec/.../design.md` |
| 2.x 格式/模型 | （前置已完成）`secrets::{shell,payload,aad,slug,refs}` + `contracts` | `crates/grain-core/src/secrets/**` |
| 3.1–3.8 Engine 存储 | `domain=secrets` 权威写入/覆盖/删除/恢复；authority→object→sha256→shell→decrypt→payload；`secret_list/get/set/delete/resolve`；审计 fail-closed；崩溃三态收敛；索引隔离 | `crates/grain-core/src/engine/secrets.rs`（+tests）、`engine/write.rs`、`recovery/mod.rs`、`secrets/service.rs` |
| 4.1–4.7 MCP | 14 工具面；`X-Grain-Agent-Key` 每请求验证；stdio 人工会话 + `channel=mcp`；structuredContent；preflight 断言 | `crates/grain-server/src/{mcp,stdio_proxy,writer,ipc}.rs`、`crates/grain-core/src/constants.rs`、`preflight/mcp-e2e/src/product.rs` |
| 5.1–5.7 CLI/IPC | `secret list/get/set/delete`、`vault get`；stdin payload；stdout/stderr 纪律；`vault.get/set/delete/resolve` IPC + `channel` | `crates/grain-cli/src/{lib,human,commands/*}.rs`、`crates/grain-core/src/protocol.rs`、`crates/grain-server/src/ipc.rs` |
| 6.x 验收 | 验收 7 全链路、审计 fail-closed、隔离负向、双平台证据与本文 | `crates/grain/tests/e2e_acceptance.rs`、`preflight/results/p1-secrets-agent/**` |

设计/实现偏差（`vault.list` 改为权威对象读取、`credential pre-check`、stdio 本地 IPC、
resolve 的 `not_found` 判定、恢复状态机 no-op 等）已按任务要求写回
`openspec/changes/p1-secrets-agent/design.md`「与 docs 的对应与偏离」及「实现期补充」。

## 2. 验收 7（vault 全链路）— 已验证 ✅

真实 daemon + 真实 vault（低成本 KDF/内存钥匙串测试钩子）+ 临时数据目录，case
`acceptance7_secrets_chain`（23.6 s，pass）：

1. `vault init` → 恢复码只显示一次；
2. `vault unlock`（主密码）；
3. `secret set <title> --fields-stdin`（payload v1 JSON 只从 stdin）；
4. `secret get --json`（权威对象读取；AAD 可解；明文只在 stdout）；
5. `vault.resolve` 部分成功：2 条 resolved（`title#field` + `title`）+ 1 条 `not_found`，
   审计逐条写入 `op=resolve`；
6. `vault passwd` → 锁定 → 新密码重读成功；
7. 锁定 → 恢复码解锁 → 重读成功；
8. 停止 daemon 后**冷拷贝整个数据目录**到新临时目录 → 新 daemon → 新密码解锁 → 重读成功，
   审计记录随冷拷贝保留且无明文。

每一步都断言 AAD 可解、明文只出现在读面；审计通道 `cli` 的 `read`/`resolve` 行数被核对
（read=2、resolve=2），`daemon.log` 与 `audit.jsonl` 均无 sentinel 明文。

## 3. 验收 22（审计 fail-closed）— 已验证 ✅

case `audit_fail_closed_secrets`（20.5 s，pass）：健康时读取成功并写审计 → 停 daemon →
向 `.grain/audit.jsonl` 追加损坏行 → 重启（审计 fail-closed 不阻塞 ready）→ 解锁 →
`secret get` 退出码 3 / `E_IO` / stdout 为空 / 零明文；IPC `vault.resolve` 整体失败；
`secret list`（无明文返回）仍可用。错误文本中无字段值。

## 4. MCP / agent 门禁 / stdio / CLI — 已验证 ✅

| 验收点 | 证据 | 结果 |
|---|---|---|
| 14 工具面（8 kb_* + kb_status + 5 secret_*；无 staging_*） | `e2e-mcp_http_secret_agent_gate.log`、`preflight-mcp-e2e/mcp-product.json` `product.tools_list` | pass |
| HTTP `secret_*` 双凭据：无 key / 无效 key / 吊销后 → `E_AUTH`（200 + isError、零明文）；有效 key 返回明文并写 `mcp-agent-<label>` 审计；`kb_*` 不受影响 | 同上；`e2e-mcp_http_secret_agent_gate.log` | pass |
| 吊销即时生效（无会话/无缓存） | 同上（revoke 后下一请求 `E_AUTH`） | pass |
| `secret_list` 无需解锁/agent key、只返回元数据 | 同上 | pass |
| stdio：锁定态 `secret_get` → `E_AUTH`，`kb_*` 正常；解锁后读取成功且审计通道 `mcp`；stdout 只有协议帧 | `e2e-stdio_secret_authorization.log` | pass |
| CLI：`secret set`（stdin）/`list`/`get`/`delete`/`vault get`；`--json` 只读；退出码 2/3；stdout/stderr 分离；审计通道 `cli`；trash 恢复；锁定 `E_AUTH`；CRUD 后文件权限仅当前用户 | `e2e-cli_secret_flow.log` | pass |
| preflight 产品模式（release daemon，21 项断言） | `windows/preflight-mcp-e2e/` | 21/21 pass |

## 5. 单元/门禁结果 — 已验证 ✅（Windows + Linux ext4）

Windows（`windows/gates.json`，脚本 `run-windows-gates.ps1`，Rust 1.100.1 GNU host）：

| 门禁 | 命令 | 结果 |
|---|---|---|
| 格式 | `cargo fmt --all --check` | exit 0 |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` | exit 0 |
| 单测 | `cargo test -p grain-core -p grain-cli` | grain-core 517 passed / 1 ignored（518 个，含本 change 76 个 secrets 相关测试）；grain-cli 52 + 16 passed / 4 ignored |
| 单测 | `cargo test -p grain-server --lib -- --test-threads=1` | 69 passed / 2 ignored |
| OpenSpec | `openspec validate p1-secrets-agent --strict` | valid |
| 真实 daemon e2e | 5 个 secrets case（见上） | 5/5 pass |
| 本地 CI 矩阵（完整） | `pwsh -File preflight/ci/run-local-matrix.ps1` | **10/10 stages pass**（含 smoke、fmt、clippy、test、e2e 31/31、build-release、bench 2000、mcp-product-e2e 21/21；`ci/windows-full.json`） |
| 全 target 测试 | `cargo test --workspace --all-targets` | **exit 0**：`e2e_acceptance` 31/31 passed（含本 change 5 个 secrets case 与 P0 回归 26 个）、`vault_cli_e2e` 2/2、grain-core 517、grain-server 69、grain-cli 52+16 |

新增 secrets 相关单测（`cargo test -p grain-core --lib secrets` = 76 passed）覆盖：
权威写入/对象/索引隔离（3.1）、列表分页与损坏对象（3.2）、读取错误矩阵/外部改写/版本
（3.3）、覆盖保留 created + trash、slug 冲突、非法载荷零副作用、崩溃三态收敛（3.4）、
删除/恢复/冲突/锁定（3.5）、resolve 部分成功与逐条审计（3.6）、审计 fail-closed（3.7）、
明文隔离 sentinel（3.8）。

Linux ext4（WSL2 Ubuntu 22.04，源码副本 `/root/grain-current` 在 ext4，`df -T`=ext4；**非原生 Linux**）：
- `cargo test --workspace --all-targets` → **全绿**（core 513、server 69、CLI 52+16、`e2e_acceptance` 31/31、vault e2e 2/2；log `linux/workspace-all-targets-full.log`）。
- `preflight/ci/run-local-matrix.sh` → **11/11 stages pass**（`ci/linux-full/linux.json`；`fs` 字段显示 ext2/ext3 是脚本对 ext4 family 的检测口径，`df -T` 确认为 ext4）。
- 首轮发现并修复：`secrets/GitHub.md` 未强制 0600（Windows 因目录 DACL 继承通过）；修复 `engine/write.rs::write_note_file` 对 `secrets/` 路径 `set_private_perms`+`verify_private`，复跑 `cli_secret_flow` 与全 workspace 均通过。

Windows 本地 CI 矩阵（完整、无 `-SkipSmoke`）：`preflight/ci/run-local-matrix.ps1` → **10/10 stages pass**（`ci/windows-full.json`）。

## 6. 明文隔离负向测试 — 已验证 ✅

`engine::secrets::tests::plaintext_isolation_across_disk_logs_audit_index_and_responses`：

- 写入含唯一 sentinel 的密码条目后，扫描**数据目录全部可读文件**（条目外壳为密文、
  审计只有相对路径、索引/侧车无 secrets）均无 sentinel；
- `kb_search` 搜 sentinel 零命中；
- `secret_list` 与错误响应不含字段值/绝对路径。

## 7. 崩溃/恢复 — 已验证 ✅（单元级状态注入）

`set_crash_states_converge_idempotently_without_index_writes` 与 `delete_crash_states_converge`
直接构造 `prepared` / `file_written` / `authority_committed` 三态 intent，运行
`recovery::run` 后断言：收敛、幂等、无重复条目、Tantivy `num_docs` 与 `notes_scan` 均无
secrets 路径。真实进程 kill 级 e2e 未覆盖 secrets 写路径（复用 §6.13 状态机，风险低；
列为未闭环建议）。

## 8. 未闭环 / 未验证（如实记录 ❌）

| 项 | 状态 | 说明 |
|---|---|---|
| 原生 Linux x64（非 WSL2）实测 | ❌ 未验证 | 本会话只有 WSL2（ext4 源码副本），按 AGENTS.md 不冒充原生 Linux |
| Linux 真实 daemon e2e / workspace all-targets | ✅ 已验证（WSL2/ext4） | 全量 `cargo test --workspace --all-targets` 与 31/31 e2e 通过；见 `linux/workspace-all-targets-full.log` |
| Linux 本地 CI 矩阵 | ✅ 已验证（WSL2/ext4） | `preflight/ci/run-local-matrix.sh` 11/11 stages pass；`ci/linux-full/linux.json` |
| Windows 完整 `cargo test --workspace --all-targets` | ✅ 已验证 | exit 0，`e2e_acceptance` 31/31、全部 workspace 测试通过（`ci/windows.json`/`ci/windows-full.json`） |
| Windows 完整本地 CI 矩阵 | ✅ 已验证 | 无 `-SkipSmoke`，10/10 stages pass（`ci/windows-full.json`） |
| 真实进程 kill 的 secrets 写/删崩溃注入 | ⚠️ 单元级替代 | 三态收敛用状态注入验证；未做真实 kill 子进程 e2e |
| 按 label 限速的端到端（真实 daemon 连续失败 → 锁定） | ⚠️ 契约/单测级 | 限速在 `p1-vault-core` 实现并有自身测试；本 change 只消费 `E_AUTH`。**未闭环项** |
| P2/P3：备份/分享中的 secrets 重加密、`rotate-key` | 不在本 change | 换机迁移只验证文件级冷拷贝 + 重新解锁 |
| Windows 跨会话/RDP、50k 冷重建、24h soak、Linux 二进制体积 | 沿用 P0 结论 | 本 change 不重测、不宣称闭环 |

## 9. 残余风险

- 未知 agent 指纹（不匹配任何 label）直接拒绝、不做按 label 限速（避免全局 DoS 放大）；
  256-bit key 不可枚举，残余风险记录于设计 D7。
- `title`/路径/created/updated 为明文（列表无需解锁），不得用敏感词作 title（§5.3）。
- 明文会进入终端回滚记录与 AI 客户端上下文；CLI 已在 stderr 提示，但无法阻止复制/截图。
- 审计不是防篡改日志（同用户进程可改写）；哈希链只能发现截断/删除（§5.7）。
- stdio 的 `secret_*` 走本进程 IPC 人工会话（审计 `mcp`），不携带 agent key；这是 §8.4
  的明确化，不是双凭据降级。

## 10. 复跑命令

```powershell
# 全部 Windows 门禁（fmt/clippy/单测/5 个真实 daemon e2e/openspec）
pwsh -File preflight/results/p1-secrets-agent/run-windows-gates.ps1

# 单独跑某个 e2e
$env:TEMP="E:\M\Rust\grain\.buildtmp\test-temp"; $env:TMP=$env:TEMP
cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture acceptance7_secrets_chain

# 产品模式 MCP e2e
pwsh -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild `
  -OutDir "E:\M\Rust\grain\preflight\results\p1-secrets-agent\windows\preflight-mcp-e2e"

# WSL2/ext4
wsl -e bash -lc "cd /mnt/e/M/Rust/grain && bash preflight/results/p1-secrets-agent/run-linux-gates.sh 2>&1 | tee preflight/results/p1-secrets-agent/linux/linux-gates.log"
```
