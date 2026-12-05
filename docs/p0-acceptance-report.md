# Grain P0 验收报告

> 状态：**P0 功能闭环已完成；1 项 §9.1 预算未达标（Linux daemon 50k 稳态 RSS，已如实保留为 ⚠️/❌）**。
> 本报告逐条记录 **验收项 → 测试/命令 → 结果 → 证据路径**；所有数字来自真实运行，生成证据（`preflight/results/`）未手改。
> 归档前 7 个 capability 的独立 verify 报告均为 **0 CRITICAL**（列表见 §7）。

## 1. 环境与方法

| 项 | Windows | Linux（WSL2 Ubuntu 22.04，ext4） |
|---|---|---|
| OS / CPU | Windows NT 10.0.26100，i7-11700，16 vCPU | 5.15.167.4-microsoft-standard-WSL2，4 vCPU |
| Rust | rustc 1.100.1（`rust-toolchain.toml` 固定） | rustc 1.100.1 |
| 平台目标 | `x86_64-pc-windows-gnu`（mingw-w64） | `x86_64-unknown-linux-gnu` + `x86_64-unknown-linux-musl` |
| 发布二进制 | release `grain.exe` 约 17.5 MB | release gnu 18.6 MB / musl 18,600,512 B（strip 前） |
| 数据目录 | 全部临时目录（`.buildtmp`/TEST） | `/tmp`、`/root` 下 ext4 临时目录；**未使用 `/mnt/*`（drvfs）** |

- 验证工程：产品测试 + `preflight/p0-bench/`、`preflight/results/p0/{bench,e2e,verify}/` 新增证据；`preflight/results/` 历史文件未手改。
- 工具链组件：GNU 1.100.1 已安装 rustfmt/clippy；Windows 与 WSL 均执行 `cargo fmt --all --check` 与 `cargo clippy --workspace --all-targets -- -D warnings`。
- 环境限制：本机 47821 端口被 `wslrelay.exe` 占用（非产品缺陷）；daemon 相关测试统一使用临时 `settings.json` 空闲端口。

## 2. 最终门禁（当前冻结代码快照）

### 2.1 Windows 原生（2026-12-05 13:2x，最终树）

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0 |
| `cargo test -p grain-core` | ✅ 259 passed / 0 failed |
| `cargo test -p grain-server` | ✅ 50 passed / 0 failed / 2 ignored（父测试 re-exec 的子进程 helper） |
| `cargo test -p grain-cli`（lib+契约） | ✅ 34 + 16 passed / 0 failed（4 ignored 为真实 daemon e2e，已单独运行通过） |
| `cargo test -p grain --test e2e_acceptance -- --test-threads=1` | ✅ **15 passed / 0 failed**（产品级 e2e，见 §3） |
| `cargo test -p grain-cli --test cli_contract -- --ignored --test-threads=1` | ✅ 4 passed（真实 daemon CLI e2e） |

### 2.2 Linux x64 / WSL2 ext4（最终树）

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ |
| `cargo test --workspace --all-targets` | ✅ core 253、server 50、cli 34+16、e2e 15，全部 0 failed |
| `cargo test -p grain --test e2e_acceptance -- --test-threads=1` | ✅ 15/15，连续多轮通过（修复测试自身 stop/kill 竞态后稳定） |
| `cargo build --release --locked` | ✅ |
| `cargo build --release --locked --target x86_64-unknown-linux-musl` | ✅ 静态 musl 二进制可运行（`grain --version` → `grain 0.1.0`） |

> CI 矩阵脚本：`preflight/ci/windows-smoke.ps1 -Full` / `preflight/ci/linux-smoke.sh --full` 已接入产品门禁；`.github/workflows/ci.yml` 定义 Windows 原生 + Linux gnu/musl 矩阵。**远端 PR 流水线未在本机执行**（仓库无 remote），任务 1.4 保持未勾选并在此记录 ⚠️。

## 3. 产品级 e2e（15 用例，真实二进制 + 真实 daemon/子进程）

证据：`preflight/results/p0/e2e/product-e2e.json`、`summary.md`、`cargo-test.log`；用例源码 `crates/grain/tests/e2e_acceptance.rs`。

| # | 用例 | 结果/要点 |
|---|---|---|
| 1 | daemon_lifecycle_start_health_record_stop | ✅ 启动→/health 字段→daemon.json/token→优雅 stop→pid 清理→可重启 |
| 2 | mcp_http_tools_auth_version_and_crud | ✅ 恰好 8 个 `kb_*`；CJK 路径；401/400 门禁；CRUD/list/search 一致 |
| 3 | mcp_http_8mib_round_trip_and_limits | ✅ 8 MiB 经 MCP kb_get + IPC notes.get 字节一致；8MiB+1/U+0007 E_INVALID；**全 `\n` 最坏转义**（请求 16,777,601 B、响应 33,554,777 B）完整往返 |
| 4 | stdio_proxy_mirrors_http_and_exits_zero | ✅ tools/list 与 HTTP 一致；EOF exit 0；stdout 仅协议帧 |
| 5 | cli_contract_exit_codes_and_json_stdout | ✅ 0/1/2/3 退出码；零命中 reason 诚实文案 |
| 6 | crash_recovery_restart_and_second_instance_lock | ✅ kill -9/taskkill 后重启数据一致；残留锁不阻止；第二实例 E_LOCKED 含 pid |
| 7 | crash_recovery_mid_write_kill_has_unique_result | ✅ 写中途硬杀：唯一结果、无半写、recovery 收敛 |
| 8 | crash_recovery_sqlite_wal_and_shm_residue | ✅ 硬杀残留 WAL/SHM 后重启一致 |
| 9 | crash_recovery_drift_restore_interrupted | ✅ 留证后中断→重启还原权威字节、外部字节保留在留证 |
| 10 | crash_recovery_trash_restore_after_kill | ✅ 删除后中断→trash 可列/可恢复 |
| 11 | crash_recovery_index_rebuild_interrupted | ✅ 重建中途 kill→旧代际可用且不谎报、再次 rebuild 修复 |
| 12 | index_rebuild_conflict_and_accept_external | ✅ 未确认漂移 E_CONFLICT 退 3 含路径；`--accept-external` 采用外部字节 |
| 13 | watch_drift_restore_and_evidence | ✅ 外部修改留证 + 原子还原 + kb_get 返回权威内容 |
| 14 | windows_non_ascii_notes_and_doctor | ✅ 非 ASCII/长标题；doctor 健康 0 / 发现 3 / `--fix-acl` 0 |
| 15 | bench_tolerance_multiplier_contract | ✅ 默认 1.20；非法倍率 E_INVALID exit 2 |

## 4. P0 验收清单（§11.2 的 1–6、10–15、18–21、24、26、27）

| # | 验收项 | 结果 | 证据 |
|---|---|---|---|
| 1 | 并发启动只有一个 daemon（残留锁/socket、跨进程） | ✅ | `grain-server e2e_tests::second_instance_is_locked_with_pid`、`crashed_daemon_lock_is_released_for_next_start`；e2e #6 |
| 2 | 索引写失败不误还原；`indexStale` 可观察 | ✅ | `engine::write::index_failure_keeps_the_write_and_reports_stale`；worker 写路径保持 intent+indexStale |
| 3 | 部分索引失败不谎报“知识库没有” | ✅ | 零命中 reason 矩阵（`no_results`/`index_stale`/`fallback_skipped`/`fallback_truncated`）单测 + e2e #5 |
| 4 | 外部修改→留证+还原；对象损坏→拒绝还原并降级 | ✅ | e2e #13；`maintenance::drift_*`、`maintenance::windows_held_handle_restore_*`；doctor 报 degraded |
| 5 | 删除→trash restore 可恢复；保留期清理 | ✅ | e2e #10；`engine::write::*trash*`、`trash_max_bytes_zero_disables_capacity_eviction` |
| 6 | 零命中完整性/诚实文案/退出码 1 | ✅ | e2e #5；`error::tests::search_reason_messages_are_honest` |
| 10 | MCP HTTP 与 stdio 一致；旧客户端/缺头拒绝；stdio 仅声明 2026-07-28 | ✅ | e2e #2/#4；`http::version_gate_returns_400_...`、`stdio_proxy::proxy_advertises_only_the_stateless_revision` |
| 11 | Windows ACL/长路径/非 ASCII；`doctor --fix-acl` | ✅（显式外来 ACE 的 `--fix-acl` 残余见 §6） | `platform::windows_verify_private_*`、`windows_held_handle_*`；e2e #14；verifier local-daemon 探针 |
| 12 | 双平台 fmt/clippy/test；Tantivy positions 报错 | ✅ | §2 双平台门禁；`index::tests::design_schema_*`（11 字段/positions/STORED 断言） |
| 13 | 段数 > maxSegments 维护合并、查询结果不变 | ✅ | `index::maybe_merge_segments`；bench segments=1；增量写测试 |
| 14 | 2 字 CJK 单 bigram TermQuery 不 panic；含分隔符标识符命中 | ✅ | `search::cjk_phrase_semantics_and_two_char_term`、`separator_identifier_and_camel_queries_match`；bench 查询 |
| 15 | 改名后旧路径不命中、新路径命中（notes_scan 同步） | ✅ | `engine::write::rename_*` + 索引/scan 更新测试 |
| 18 | 列表 path 升序分页/回退；索引 pending 时 indexStale | ✅ | `engine::read::list_*`、`search::list_from_index_*`、e2e #2 |
| 19 | `kb_rename` 一致性（frontmatter/路径/对象/索引/scan/旧文件） | ✅ | `engine::write` rename 测试（iter-1 verifier 实机复核） |
| 20 | 大小写/NFC/保留名/尾点空格双平台同判定 | ✅（Linux 通过 WSL 全量测试） | `notes::*path_matrix*`、`collision_key_*`、`store_auto_suffixes_case_and_nfc_collisions`；WSL 测试运行 |
| 21 | 零命中 reason 分级 | ✅ | 同 #3/#6 |
| 24 | 8 MiB 经 MCP HTTP 与 IPC 完整往返；控制字符拒绝 | ✅ | e2e #3（含最坏 2× 转义全 `\n` 往返） |
| 26 | 首次启动/长恢复按 120 s 等待并给可操作超时 | ✅（启动超时路径有测试；50k 索引丢失场景未单独注入） | `ipc_client::wait_until_ready_reports_actionable_timeout`；daemon 启动 e2e |
| 27 | 设计 schema 50k 复测校准 §9.1（原型数字不作数） | ⚠️ 查询/重建/体积 ✅；daemon RSS Linux ❌ | §5 bench/RSS 证据 |

## 5. 性能证据（§9.1 校准）

证据：`preflight/results/p0/bench/summary.{md,json}`（2k/10k/50k × 3 reps + RSS）；最终树复核：`final-windows-{2000,10000,50000}-rep{1..3}.json`、`final-linux-{2000,50000}.json`。

### 5.1 设计 schema bench（50k，3 次中位；Windows 最终树复核中位）

| 指标 | §9.1 目标 | Windows（最终树 3 次） | Linux/WSL2 ext4（3 次） | 判定 |
|---|---|---|---|---|
| insertMs（重建） | ≤30 s | **7,824 ms** | 4,689 ms | ✅ / ✅ |
| 查询 p50 | ≤5 ms | **1.37 ms** | 1.26 ms | ✅ / ✅ |
| 查询 p95 | ≤20 ms | **6.89 ms** | 6.48 ms | ✅ / ✅ |
| indexTotalRatio（Tantivy+meta.db/语料） | ≤2.0× | **1.475×** | 1.475× | ✅ / ✅ |
| 侧车 notes_scan | 记录 | 31,485,952 B（约 1.03× 语料） | 同 | 已记录 |
| 段数 | — | 1 | 1 | ✅ |

2k 档 indexTotalRatio 1.5638×（⚠️ 在 ≤2.0× 内但余量 21.8%）；10k 1.4964×；50k 1.4751×。

### 5.2 daemon 50k 稳态 RSS（真实进程采样，§9.1 口径）

| 平台 | 稳态 RSS（重启测量） | 峰值 | 判定 |
|---|---|---|---|
| Windows 11 原生 | **48.01 MB**（全流程轮 40.73 MB） | 69.09 / 109.39 MB（含重建） | ✅ ≤80 MB |
| Linux/WSL2 ext4 | **94.78 MB**（30 s 空载观察 82.77–82.79 MB；全流程轮 126.73 MB 含重建） | 94.78 MB | ❌ **未达标**（超 3.5%–18.5%） |

- **Linux watcher 反馈环缺陷已修复并复测**：修复前空载 RSS 以 ~5.79 MB/s 增长、单轮 99 次 `watch.overflow`、2,445,325 条 `reconcile.unregistered`、287 MB `daemon.log.1`；修复后（notify CORE event mask、unregistered 聚合、core→Logger sink 轮转）增长 0.5 kB/s、0 次 overflow、daemon.log 受 10 MiB 轮转约束。
- 未闭环：Linux daemon RSS 仍超 §9.1 ≤80 MB（按 §9.1 校准政策需继续优化或评审；不得静默放宽，也**不得**把 bench 进程 RSS 当 daemon 预算）。真实语料 p95、24 h soak、3 次 RSS 中位、原生 Linux（非 WSL2）未测。

## 6. 未闭环项与已知限制（必须保留）

| 项 | 状态 | 说明/证据 |
|---|---|---|
| Linux daemon 50k 稳态 RSS ≤80 MB | ❌ 未达标 | 见 §5.2；修复后仍 82.8/94.8 MB |
| 真实用户语料 p95 | ❌ 未测 | 合成语料偏乐观（§9.4 R10） |
| 24 h soak / 段合并/监听压力下 RSS 漂移 | ❌ 未测 | 仅 30 s 空载 + 重启测量 |
| Linux 原生（非 WSL2）、Windows 跨会话/RDP 单实例 | ⚠️ 未验证 | 任务 2.6 保持未勾选；WSL2 非原生 Linux |
| Windows AF_UNIX IPC | ⚠️ 未实现（按 §7.4 文档回退 loopback+token） | 实现与文档一致；AF_UNIX 分支为 Linux-only |
| `preflight/mcp-e2e` 原始套件改接产品 daemon | ⚠️ 未做 | 已用产品级 HTTP/stdio e2e 等价覆盖（任务 6.6 未勾选） |
| Windows 显式外来 ACE 的 `doctor --fix-acl` 清除 | ⚠️ 残余 | `icacls /inheritance:r /grant:r` 不清显式外来 ACE；报告 exit 3 |
| Linux 目录 fsync 失败语义 | ⚠️ 与文档措辞待对齐 | 架构已声明 Linux 侧 MUST；失败路径仍 best-effort（未静默标成功） |
| CLI `--fix-acl` 实际修复测试 | ⚠️ 无自动化 | 已实现本地 bootstrap 修复（daemon 不可启动时），verifier 记为 warning |
| 远端 PR 流水线 | ⚠️ 未执行 | 本地 CI 等价门禁已全绿；任务 1.4 未勾选 |
| 任务 8.10 未闭环测量 | ⚠️ 保留未勾选 | daemon RSS（Linux ⚠️）、侧车体积（已记录）、Windows 同口径 bench（已记录）、真实语料 p95（未测） |

**任务勾选口径**：`tasks.md` 共 69 项，63 项有真实运行证据已勾选；保持未勾选的 6 项为 1.4（远端 PR 未执行）、2.6（RDP/跨会话未模拟）、5.7（degraded daemon 级 e2e 部分）、6.6（preflight 套件未改接产品 daemon）、7.9（Linux 权限错误测试部分）、8.10（真实语料等未闭环，按任务要求保持未勾选）。归档不会把这些项标为完成。

## 7. 独立 verify 结果（7 个 capability，归档前）

| Spec | 最终 verdict | CRITICAL | WARNING | 报告 |
|---|---|---|---|---|
| note-store | READY_WITH_WARNINGS | 0 | 4 | `preflight/results/p0/verify/note-store.json` |
| search-index | PASS_WITH_WARNINGS | 0 | 6 | `.../search-index.json` |
| watch-drift | READY_WITH_WARNINGS | 0 | 2 | `.../watch-drift.json` |
| crash-recovery | PASS_WITH_WARNINGS | 0 | 4 | `.../crash-recovery.json` |
| local-daemon | PASS_WITH_WARNINGS | 0 | 7 | `.../local-daemon.json` |
| mcp-interface | PASS_WITH_WARNINGS | 0 | 4 | `.../mcp-interface.json` |
| cli-contract | PASS_WITH_WARNINGS | 0 | 5 | `.../cli-contract.json` |

- 修复循环：note-store 1 轮（0 CRITICAL）；search-index 2 轮（1 CRITICAL→0）；watch-drift 3 轮（3 CRITICAL→0，第 2 轮引入的 1 个新 CRITICAL 在第 3 轮解除）；crash-recovery 2 轮（3→0）；local-daemon 2 轮（1→0）；mcp/cli 1 轮（0 CRITICAL）。
- 契约修订（均为与 `docs/architecture.md` 对齐，不改架构契约）：`specs/crash-recovery/spec.md` 的 Unrecoverable hash mismatch 场景改为 §6.13 回滚语义；`tasks.md` 2.3/3.1 措辞按架构修正（未知 settings 键保留；schema 无 objects 表）。
- 剩余 WARNING 为已记录改进项（不影响归档决定）：启动对账 watchdog、`.gitignore` 加固、MCP 零命中 substringScan 推断、Windows AF_UNIX、部分 daemon 级 e2e 等。

## 8. 复跑命令

```powershell
# Windows 原生
pwsh -File preflight/ci/windows-smoke.ps1 -Full
cargo test --workspace --all-targets
cargo test -p grain --test e2e_acceptance -- --test-threads=1
target\release\grain.exe bench --docs 50000 --json --out preflight/results/p0/bench/final-windows-50000.json
```

```bash
# WSL2 / Linux（仓库与数据目录必须在 ext4，不能用 /mnt/*）
cd /root/grain && cargo test --workspace --all-targets
cargo test -p grain --test e2e_acceptance -- --test-threads=1
cargo build --release --locked --target x86_64-unknown-linux-musl
./target/release/grain bench --docs 50000 --json
bash preflight/p0-bench/run-rss-linux.sh
```

## 9. 结论

- P0 功能闭环（写入→检索→漂移还原→崩溃恢复、MCP 双传输、CLI 契约、双平台构建/测试）已完成，双平台门禁与产品级 e2e 全绿，7 个 capability 的 verify 均为 0 CRITICAL。
- **未完全达到 §9.1 的 1 项设计目标**：Linux daemon 50k 稳态 RSS（82.8–94.8 MB vs ≤80 MB，差 3.5%–18.5%），且真实语料 p95、24 h soak、原生 Linux 未验证。按 §9.1 校准政策这需要后续优化或评审批准，**不**在归档中标记为通过。
- 归档决定：按 OpenSpec 流程归档本 change，保留上述 ⚠️/❌ 项与 6 个未勾选任务；归档不代表这些项已验证。
