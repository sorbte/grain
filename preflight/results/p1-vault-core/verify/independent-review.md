# p1-vault-core 独立 spec verify（lead/root 执行）

- 日期：2026-12-06
- 验证者：lead（root agent；不是实现代理）
- 输入：`openspec/changes/p1-vault-core/{proposal,design,specs,tasks}`、实现代码、`preflight/results/p1-vault-core/` 生成证据
- 方法：独立重跑关键门禁/测试；逐项核对 3 个 delta 的 requirement/scenario 与实现/测试/证据；检查 design 决策与任务完成；不复用实现代理的 `verify/*.json` 结论作为证据（仅作为映射索引，全部重新确认）。

## 1. 汇总

| 维度 | 结果 |
|---|---|
| Completeness | **33/33 tasks**；vault 30 requirements / 88 scenarios；cli-contract 9 scenarios、local-daemon 6 scenarios 全部映射 |
| Correctness | vault **74/74** mapped scenarios PASS；cli-contract **9/9**；local-daemon **6/6**；无 CRITICAL / WARNING |
| Coherence | design D1–D15 与实现一致；D4 的“派生在写锁外”已按实现落地改为“writer 单飞内派生、短暂阻塞排队写”，并在 design/task 明文记录（不是静默偏离） |

**最终判定：PASS（无 CRITICAL，WARNING 已如实记录，Ready for archive with noted limitations）**

## 2. 独立执行的门禁/测试

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0（GNU toolchain；本机 `rust-toolchain.toml` 默认 msvc 的环境注意事项见验收报告） |
| `cargo test --workspace --all-targets` | ✅ 全绿：core 435、server 66+8 vault、CLI 45、e2e 19/19、vault CLI e2e 2/2 |
| `cargo test -p grain-core --lib vault::` | ✅ 90 passed / 0 failed / 1 ignored（真实 keyring 慢探针） |
| `cargo test -p grain-server --lib vault_tests` | ✅ 8/8（startup / IPC / write-lock / keyring cache） |
| `cargo test -p grain-cli --lib vault` | ✅ 7/7 |
| `cargo test -p grain --test vault_cli_e2e -- --test-threads=1` | ✅ 2/2（真实二进制 + 真实 daemon 全生命周期） |
| `cargo deny check` | ✅ advisories/bans/licenses/sources 全部 ok；chrono RUSTSEC-2026-0543 为已登记例外 |
| Release build + size | ✅ Windows release 17.90 MiB（P0 16.87 MiB，+1.03 MiB；≤36 MB expected）；证据 `deps/windows-dependencies.json` |
| 50k bench / daemon RSS 抽查 | ✅ 信息性：insert 7065 ms、p50/p95 7.43 ms；ready 12.1 s（50k warm-start，reconcile 仍在跑）、RSS@ready+2s 40.68 MB；证据 `regression/windows-spotcheck.json` |

Linux/WSL2 证据由实现代理生成并在 `linux/`、`memory/`、`keyring/`；本轮独立复核了 JSON 字段与 `pass` 值（WSL2 ext4、92/92 vault 套件、无 Secret Service 降级、`/mnt/*` E_INVALID reason）。

## 3. 覆盖核对

- `vault`：status/init/unlock/lock/passwd/agent/list/entry primitives/format/version/KDF/limits/keyring/ACL/audit 交接边界全部有实现与测试/证据。
- `cli-contract`：9 个 ADDED scenario 均映射到 `cargo test -p grain-cli vault*` 或真实 CLI e2e。
- `local-daemon`：启动只读打开、lockPending、损坏不阻断 ready、关闭清 DEK、启动预算不受影响，均有 server 测试。

## 4. WARNING（不阻塞归档，必须保留）

1. **WSL2 不是原生 Linux**：Linux 证据 REP 为 `wsl2-ubuntu2204-dev-01`；任务允许 Linux/WSL2，但原生 Linux x64 仍应由后续 GitHub Actions 覆盖。
2. **真实 Linux Secret Service 可用路径未测**：WSL2/headless 无 Secret Service，已验证降级；真实 Linux desktop 的可用路径未在本轮实测。
3. **Linux 崩溃矩阵未跑**：崩溃注入矩阵在 Windows 执行（钩子平台无关），Linux 未单独跑脚本。
4. **chrono advisory**：`RUSTSEC-2026-0543` 为既有 P0 依赖，`deny.toml` 已登记例外；迁移到 jiff/time 是后续依赖 change。
5. **agent 材料不绑定 vaultId**：数据目录被另一 vaultId 的 vault 整体替换后，旧 agent 仍能通过 verify 但其 DEK 解不开新条目；已在验收报告 §9 记为残余风险，建议由后续 change 明确清理策略。
6. **D4 实现口径**：argon2 在 writer 线程内执行，短暂阻塞排队写（无部分状态、读不受影响）；已更新 design/task 明文记录，不是静默偏离。

## 5. 证据路径

- 代码：`crates/grain-core/src/vault/`、`crates/grain-server/src/{ipc.rs,writer.rs,daemon.rs,vault_tests.rs}`、`crates/grain-cli/src/commands/vault.rs`
- 证据根：`preflight/results/p1-vault-core/`（`README.md` 为索引）
- 验收报告：`docs/p1-vault-acceptance.md`
- 依赖证据：`preflight/results/p1-vault-core/deps/windows-dependencies.json`
- 回归抽查：`preflight/results/p1-vault-core/regression/windows-spotcheck.json`
- 独立 verify 本文件：`preflight/results/p1-vault-core/verify/independent-review.md`
