# p1-audit-core 独立 spec verify（lead/root 执行）

- 日期：2026-12-06
- 验证者：lead（root agent；不是实现代理）
- 输入：`openspec/changes/p1-audit-core/{proposal,design,specs,tasks}`、实现代码、`preflight/results/p1-audit-core/` 生成证据
- 方法：独立重跑关键门禁/e2e；核对审计/CLI/daemon 三个 delta 的 requirement/scenario；检查 design 与任务完成；实现代理的 `verify` 映射不当作独立证据。

## 1. 汇总

| 维度 | 结果 |
|---|---|
| Completeness | **20/20 tasks**；audit 16 requirements / 43 scenarios；cli-contract、local-daemon delta 全部映射 |
| Correctness | 审计 `audit::` 52/52 单测、验收 22 e2e 7/7（含轮转崩溃 5 步/强杀/末行修复/缺 current/审计不可写）、workspace lib 全绿；无 CRITICAL |
| Coherence | design D1–D15 与实现一致；`audit.repair` 在 daemon ready 前写入、fail-closed 只影响审计读取、不改全局 health（按 design/architecture 澄清） |

**最终判定：PASS（0 CRITICAL；WARNING 如下，Ready for archive with noted limitations）**

## 2. 独立执行的门禁/测试

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0（GNU toolchain；环境注意同 vault） |
| `cargo test --workspace --lib` | ✅ core 500、server 66、CLI 49，0 failed |
| `cargo test -p grain-core --lib audit::` | ✅ 52/52 |
| `cargo test -p grain --test e2e_acceptance audit_ -- --test-threads=1` | ✅ 7/7（149.6 s） |
| `openspec validate p1-audit-core --strict` | ✅ valid |
| 双平台证据 JSON | ✅ `windows/evidence.json`、`linux/evidence.json` `allPassed=true`；REP win11-dev-01 / wsl2-ubuntu2204-dev-01；19 个 sourceFiles sha256 对齐当前树 |

## 3. WARNING（不阻塞归档，必须保留）

1. **WSL2 不是原生 Linux**：Linux 证据来自 WSL2 Ubuntu 22.04（ext4，`wsl2=true`）；脚本已就绪，closure 前建议原生 ext4 runner 复跑。
2. **真实掉电未测**：Windows 无文档化目录 fsync；只证明进程崩溃/强杀一致，不宣称掉电强一致。
3. **轮转崩溃 e2e 是确定性边界 abort + 真实强杀**，不是随机时序 kill -9；已覆盖 5 个轮转边界。
4. **`p1-secrets-agent` 真实明文读取 fail-closed e2e 不在本 change**：本 change 用 Engine 探针与 e2e 证明 API 语义；真实 `secret_get`/`vault get` 路径在 secrets change 验证。
5. **debug-only 崩溃注入 hook**（`GRAIN_AUDIT_TEST_CRASH_ROTATION_STEP`，release 忽略）为验收 22 e2e 保留；如评审不接受，可改 e2e 侧构造中间态。
6. **§10.2 全局 health 状态**：本 change 只做审计 fail-closed，明确不把审计不可写映射为全局 `degraded`；该语义留给后续 change/架构澄清，已记录。

## 4. 证据路径

- 代码：`crates/grain-core/src/audit/`、`crates/grain-core/src/engine/audit.rs`、`crates/grain-server/src/{ipc.rs,daemon.rs}`、`crates/grain-cli/src/commands/audit.rs`
- 证据根：`preflight/results/p1-audit-core/`（`README.md` 索引）
- 验收报告：`docs/p1-audit-acceptance.md`
- 独立 verify 本文件：`preflight/results/p1-audit-core/verify/independent-review.md`
