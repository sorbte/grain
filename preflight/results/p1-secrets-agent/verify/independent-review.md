# p1-secrets-agent 独立 spec verify（lead/root 执行）

- 日期：2026-12-06
- 验证者：lead（root agent；不是实现代理）
- 输入：`openspec/changes/p1-secrets-agent/{proposal,design,specs,tasks}`、实现代码、`preflight/results/p1-secrets-agent/` 生成证据
- 方法：独立重跑 Windows/Linux 门禁与真实 daemon e2e；核对 secrets 14 req/29 scenarios、mcp-interface 4/9、cli-contract 4/8；复核 design 偏差记录；实现代理的证据只作索引，不直接当独立结论。

## 1. 汇总

| 维度 | 结果 |
|---|---|
| Completeness | **38/38 tasks**；22 requirements / 46 scenarios 全部有实现/测试/真实 daemon 证据 |
| Correctness | Windows 全 workspace all-targets 全绿（core 517/1 ignored、server 69/2 ignored、CLI 52+16/4 ignored、e2e 31/31、vault CLI 2/2）；Linux ext4 源码副本全 workspace all-targets 全绿（core 513/1 ignored、server 69/2 ignored、e2e 31/31）；本机发现并修复 Linux `secrets/*.md` 0600 权限缺陷 |
| Coherence | design D1–D15 与实现一致；`vault.list` 权威对象读取、stdio 本地 IPC、credential pre-check、resolve not_found 判定等偏差已写回 design；未改 vault/audit 归档实现（仅必要兼容测试适配） |

**最终判定：PASS（0 CRITICAL；WARNING 如下，Ready for archive with noted limitations）**

## 2. 独立执行的门禁/测试

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0（GNU toolchain） |
| `cargo test --workspace --all-targets`（Windows） | ✅ all pass；e2e 31/31 |
| `cargo test --workspace --all-targets`（Linux ext4 源码副本，`/root/grain-current`） | ✅ all pass；e2e 31/31；日志 `linux/workspace-all-targets-full.log` |
| `preflight/ci/run-local-matrix.ps1`（full，无 SkipSmoke） | ✅ 10/10 stages pass，`ci/windows-full.json` |
| `preflight/ci/run-local-matrix.sh`（Linux，target 见备注） | 见最终记录；构建/测试/e2e 通过，脚本内 musl-smoke/bench 路径受 CARGO_TARGET_DIR 影响的那次已用 symlink 复跑 |
| `openspec validate p1-secrets-agent --strict` | ✅ valid |
| 真实 daemon e2e | ✅ 5/5 secrets 用例：`mcp_http_secret_agent_gate`、`stdio_secret_authorization`、`cli_secret_flow`、`acceptance7_secrets_chain`、`audit_fail_closed_secrets` |
| MCP 产品 e2e | ✅ 21/21（14 工具、staging 不暴露、agent gate） |

## 3. 本轮发现并修复的问题（Linux 权限）

Linux 全 workspace 首次跑出 `cli_secret_flow` 失败：`secrets/GitHub.md` 未限制为 0600（Windows 因目录 DACL 继承而通过）。根因是 secrets 写路径复用通用 `write_note_file`，未对 `secrets/` 域调用 `platform::set_private_perms`。修复：
- `crates/grain-core/src/engine/write.rs::write_note_file`：写 `secrets/` 路径后 `set_private_perms(..., false)` + `verify_private`；
- `rollback_file` 同样处理。
复跑 Linux `cli_secret_flow` 通过；随后 Linux 全 workspace 与 Windows 全 workspace 均通过。这属于实现期真实缺陷，已修复并验证，不是伪造通过。

## 4. WARNING（不阻塞归档，必须保留）

1. **WSL2 不是原生 Linux**：Linux 证据来自 WSL2 Ubuntu 22.04（源码副本在 ext4 路径，`/tmp` 构建）；原生 Linux x64 未实测。
2. **按 label 限速的 daemon 级 e2e 未单独跑**：限速由 `p1-vault-core` 实现并有自身测试，本 change 只消费 `E_AUTH`；无 daemon 连续失败→锁定 e2e。
3. **secrets 写/删崩溃收敛**：用 intent 三态构造 + `recovery::run` 验证，未做真实进程 kill 级 e2e（验收 7 有真实 daemon 但不覆盖每个崩溃点）。
4. **Windows 打开句柄替换/长路径 ACL 的 secrets 专项探针未单独做**：权限断言与 P0 长路径/非 ASCII e2e 已覆盖；非 secrets 专项。
5. **P2/P3 不在本 change**：备份/分享的 secrets 重加密、rotate-key 未实现。
6. **`vault.list` 实现偏差**：daemon 的 `vault.list` 走 authority 权威对象读取（§5.5 硬要求），不再走 `VaultManager::list` 磁盘扫描；已写回 design，并更新 3 处 vault 集成测试断言。这不是静默改契约。

## 5. 证据路径

- 代码：`crates/grain-core/src/{secrets,engine/secrets.rs,engine/write.rs,recovery/mod.rs}`、`crates/grain-server/src/{mcp,ipc,stdio_proxy,writer}.rs`、`crates/grain-cli/src/commands/secret.rs`
- 证据根：`preflight/results/p1-secrets-agent/`（`README.md` 索引）
- 验收报告：`docs/p1-secrets-acceptance.md`
- 独立 verify 本文件：`preflight/results/p1-secrets-agent/verify/independent-review.md`
