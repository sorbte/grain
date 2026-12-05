# Grain P0 验收报告

> 状态：**P0 功能与收尾完成；§9.1 仍有 2 类未达标/未验证项**：
> 1) **startup→`/health.ready` 超目标**（Windows 外部 663 ms / daemon 内部约 609 ms；Linux 内部约 1333 ms；目标 ≤300 ms）——如实保留 ❌；
> 2) **真实用户语料 p95 / 原生 Linux（非 WSL2）/ Windows 跨会话** 仍为未验证或环境阻塞——保持未勾选。
> 已闭环：Linux daemon 50k 稳态 RSS（84–86 MB → 58.2 MB，✅）；Windows IPC 契约（loopback+Bearer，AF_UNIX 延后）；MCP 零命中真实字段；startup watchdog；Windows ACL 替换修复；Linux dir fsync 失败可观察；daemon 进程级 bench/RSS 测量。
> 本报告逐条记录 **验收项 → 测试/命令 → 结果 → 证据路径**；所有数字来自真实运行，生成证据（`preflight/results/`）未手改。归档前 5 个受影响 capability 的独立 verify 结果见 §7。

## 1. 环境与方法

| 项 | Windows | Linux（WSL2 Ubuntu 22.04，ext4） |
|---|---|---|
| OS / CPU | Windows NT 10.0.26100，i7-11700，16 vCPU | 5.15.167.4-microsoft-standard-WSL2，4 vCPU |
| Rust | rustc 1.100.1（`rust-toolchain.toml` 固定） | rustc 1.100.1 |
| 平台目标 | `x86_64-pc-windows-gnu`（mingw-w64） | `x86_64-unknown-linux-gnu` + `x86_64-unknown-linux-musl` |
| 数据目录 | 全部临时目录（`.buildtmp`/TEST） | `/root` 下 ext4 临时数据目录；**未使用 `/mnt/*`（drvfs）** |
| 证据根 | `preflight/results/p0-closeout/`（索引见 `README.md`） | 同左 |

- 验证工程：产品测试 + `preflight/p0-bench/`、`preflight/ci/`、`preflight/mcp-e2e/`；历史 `preflight/results/p0/` 未手改。
- 环境限制：本机 47821 端口被 `wslrelay.exe` 占用（非产品缺陷）；daemon 测试统一临时 `settings.json` 空闲端口。
- WSL 磁盘曾因多次构建从 C: 迁移到 E:（`E:\M\Rust\wsl\Ubuntu-22.04`）；数据目录仍在 ext4。

## 2. 最终门禁（当前冻结代码快照）

### 2.1 Windows 原生（2026-12-05 17:56，最终树）

| 命令 | 结果 |
|---|---|
| `pwsh -File preflight/ci/run-local-matrix.ps1` | ✅ **10/10 stage pass**（smoke/fmt/fmt-mcp-e2e/clippy/clippy-mcp-e2e/test/e2e/build-release/bench/mcp-product-e2e） |
| `cargo test --workspace --all-targets`（矩阵内） | ✅ 全绿；core/server/cli/bench 单元与契约 |
| `cargo test -p grain --test e2e_acceptance -- --test-threads=1` | ✅ **18 passed / 0 failed**（源码共 19 个用例：Windows 专属 ACL bootstrap + Linux 专属权限用例各 1 个，按平台条件编译） |
| `cargo build --release --locked` | ✅ |
| mcp-product-e2e（真实 daemon `/mcp`） | ✅ **18/18 PASS** |

证据：`preflight/results/p0-closeout/ci/windows.json`、`ci/logs/`；mcp 证据 `e2e/mcp-product.json`。

### 2.2 Linux x64 / WSL2 ext4（2026-12-05 18:06，最终树）

| 命令 | 结果 |
|---|---|
| `bash preflight/ci/run-local-matrix.sh`（仓库/数据在 `/root` ext4） | ✅ **11/11 stage pass**（smoke/fmt/fmt-mcp-e2e/clippy/clippy-mcp-e2e/test/e2e/build-release/build-musl/musl-smoke/bench） |
| `cargo fmt --all --check` | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0 |
| `cargo test --workspace --all-targets` | ✅ core **273**、server **55**（2 ignored）、cli **36+16**、e2e 全部 0 failed |
| `cargo test -p grain --test e2e_acceptance -- --test-threads=1` | ✅ **18 passed / 0 failed**（含 Linux 权限 e2e） |
| `cargo build --release --locked` + `--target x86_64-unknown-linux-musl` | ✅ 两产物均可运行（musl `grain 0.1.0`） |

证据：`preflight/results/p0-closeout/ci/linux.json`（`status=pass`，11/11）、`ci/logs/*-linux.log`、`ci/linux.json` 内 `environment.isWsl2=true`（原生 Linux 仍见 §6）。

> CI 配置：`.github/workflows/ci.yml` 定义 Windows 原生 + Linux gnu/musl + closeout evidence 校验 job；本地 YAML/命令一致性校验通过。**远端 PR 流水线未执行**（仓库无 remote），保持 ⚠️。

## 3. 产品级 e2e（19 个用例函数；Windows 运行 18、Linux 运行 18）

证据：`preflight/results/p0-closeout/e2e/degraded.json`、`degraded-full-e2e.log`、`ci/logs/e2e-{windows,linux}.log`；源码 `crates/grain/tests/e2e_acceptance.rs`。

| # | 用例 | 结果/要点 |
|---|---|---|
| 1–15 | `p0-foundation` 既有 15 用例（生命周期/MCP/stdio/CLI/崩溃恢复/漂移/重建/非 ASCII/bench 容差） | ✅ Windows/Linux 均通过 |
| 16 | `degraded_startup_reconcile_timeout_write_busy_read_old_and_restart` | ✅ 对账超 `daemon.startTimeoutSeconds` → `/health` degraded/ready=false/indexReady=false、写 `E_BUSY`、读旧代际、doctor exit 3 含修复命令、重启恢复 |
| 17 | `non_ascii_data_dir_and_long_paths`（Windows 回归） | ✅ 非 ASCII+空格数据目录根、接近 200 字符长标题、CLI 往返 |
| 18 | `linux_permission_errors_are_actionable`（`cfg(unix)`） | ✅ 不可写/被占用路径 → `E_IO`、非 panic、不创建 notes/secrets 骨架、日志可诊断 |
| 19 | `doctor_fix_acl_bootstrap_replaces_explicit_everyone_ace_without_daemon`（`cfg(windows)`） | ✅ daemon 因显式 Everyone ACE 不可启动时，`doctor --fix-acl` 本地替换 DACL（exit 0/3、非 E_IO），PowerShell Get-Acl 复核 Everyone 已清除；回归测试 129.66s |

## 4. P0 验收清单（§11.2 的 1–6、10–15、18–21、24、26、27）

| # | 验收项 | 结果 | 证据 |
|---|---|---|---|
| 1 | 并发启动只有一个 daemon（残留锁/socket、跨进程） | ✅ | `grain-server e2e_tests::second_instance_is_locked_with_pid`；e2e #6 |
| 2 | 索引写失败不误还原；`indexStale` 可观察 | ✅ | `engine::write::index_failure_keeps_the_write_and_reports_stale` |
| 3 | 部分索引失败不谎报“知识库没有” | ✅ | 零命中 reason 矩阵单测 + e2e #5；MCP structuredContent 真实字段（本轮修复） |
| 4 | 外部修改→留证+还原；对象损坏→拒绝还原并降级 | ✅ | e2e #13；`maintenance::drift_*` |
| 5 | 删除→trash restore 可恢复；保留期清理 | ✅ | e2e #10 |
| 6 | 零命中完整性/诚实文案/退出码 1 | ✅ | e2e #5；`error::tests::search_reason_messages_are_honest` |
| 10 | MCP HTTP 与 stdio 一致；旧客户端/缺头拒绝；stdio 仅 2026-07-28 | ✅ | e2e #2/#4；产品 daemon mcp-e2e 18/18 |
| 11 | Windows ACL/长路径/非 ASCII；`doctor --fix-acl` 清显式宽 ACE | ✅（本轮修复） | `platform::reset_private_dacl` + doctor + Windows 单测（显式 Everyone/继承宽/NULL DACL/失败 exit3） |
| 12 | 双平台 fmt/clippy/test；Tantivy positions 报错 | ✅ | §2 双平台门禁 |
| 13 | 段数 > maxSegments 维护合并、查询结果不变 | ✅ | `index::maybe_merge_segments`；bench segments=1 |
| 14 | 2 字 CJK 单 bigram TermQuery 不 panic；含分隔符标识符命中 | ✅ | `search::cjk_phrase_semantics_and_two_char_term` |
| 15 | 改名后旧路径不命中、新路径命中 | ✅ | `engine::write::rename_*` |
| 18 | 列表 path 升序分页/回退；pending 时 indexStale | ✅ | `engine::read::list_*`、e2e #2 |
| 19 | `kb_rename` 一致性 | ✅ | `engine::write` rename 测试 |
| 20 | 大小写/NFC/保留名/尾点空格双平台同判定 | ✅ | `notes::*path_matrix*`；双平台测试 |
| 21 | 零命中 reason 分级 | ✅ | 同 #3/#6 |
| 24 | 8 MiB 经 MCP HTTP 与 IPC 完整往返；控制字符拒绝 | ✅（写入成功；内存放大风险见 §6） | e2e #3（最坏 2× 转义全 `\n` 往返） |
| 26 | 首次启动/长恢复按 120 s 等待并给可操作超时 | ✅（watchdog 覆盖超时降级） | e2e #16；`daemon.startTimeoutSeconds` 契约 |
| 27 | 设计 schema 50k 复测校准 §9.1 | ⚠️ 查询/重建/体积/RSS ✅；**startup ❌**；真实语料未测 | §5 |

## 5. 性能证据（§9.1 校准）

### 5.1 设计 schema bench（50k，3 次中位；`preflight/results/p0-closeout/bench/`）

| 指标 | §9.1 目标 | Windows（3 次中位） | Linux/WSL2 ext4（3 次中位） | 判定 |
|---|---|---|---|---|
| insertMs（重建） | ≤30 s | **7,187 ms**（6,909–9,099） | **6,313 ms**（5,628–6,344） | ✅ / ✅ |
| 查询 p50 | ≤5 ms | **1.2624 ms** | **1.2526 ms** | ✅ / ✅ |
| 查询 p95 | ≤20 ms | **6.4631 ms** | **6.7977 ms** | ✅ / ✅ |
| indexTotalRatio | ≤2.0× | **1.4751×** | **1.4751×** | ✅ / ✅ |
| 段数 | — | 1 | 1 | ✅ |
| bench 进程 RSS（仅参考） | 非 daemon 预算 | 21.07 MB | 94.28 MB（bench 进程含缓存，**不作 daemon 预算**） | — |

### 5.2 真实 daemon 进程（50k 合成数据目录，3 轮；`preflight/results/p0-closeout/rss/`）

| 指标 | §9.1 目标 | Windows | Linux/WSL2 ext4 | 判定 |
|---|---|---|---|---|
| 稳态 RSS | ≤80 MB | **39.31 MB** | **58.25 MB**（5 轮 59.5–59.7 MB） | ✅ / ✅ |
| CLI 热态中位（端到端命令） | ≤50 ms | **33.11 ms** | **4.79 ms** | ✅ / ✅ |
| startup→`/health.ready` | ≤300 ms | **1528.6 ms**（3 轮 605.6/1528.6/1591.7，外部 CLI 启动口径） | **522 ms**（5 轮 490/522/1404/538/501，daemon 内部日志口径） | ❌ / ❌（如实保留） |
| commit p95（代理） | §9.1 无此预算行 | 217.22 ms（MCP `kb_store` 往返，非内部 Tantivy commit） | 未测 | 📄 / ⚠️ |
| 峰值工作集 | 辅助 | 69.58 MB | 每轮 VmHWM 中位（见 JSON） | 已记录 |

- **Linux RSS 根因与修复（本轮闭环）**：不是 Tantivy writer arena（50/24/16 MB 实测无差异），而是 glibc per-thread malloc arena 保留（默认 84–86 MB）。Linux gnu 在 `main` 最早期 `mallopt(M_ARENA_MAX,1)`，并在 CLI/stdio spawn daemon 时带 `MALLOC_ARENA_MAX=1` 双保险；复测 58.2 MB（≤80 MB）。musl/Windows no-op，writer 预算保持 50 MB。
- **startup 超目标**：已尝试区分外部 CLI 启动与 daemon 内部日志计时，两者均 >300 ms；当前不静默放宽、不在归档中标记通过。后续优化方向：延后/惰性 writer 创建、减少 daemon.json 两次 fsync、索引/权威库打开路径分析（需单独 change）。
- 证据：`rss/windows-daemon.json`、`rss/linux-daemon.json`、`rss/linux-cli-hot.json`，汇总 `bench/summary.{json,md}`（由脚本生成）。

### 5.3 8 MiB 合法正文写入内存放大（Linux 实测，**风险记录**）

| 正文形态 | 写入后 VmRSS |
|---|---|
| 8 MiB 单 token（`a`×8MiB） | ≈142.5 MB |
| 1 MiB 多 token | ≈184.9 MB |
| 2 MiB 多 token | ≈320.6 MB |
| 4 MiB 多 token | ≈618.2 MB |
| 8 MiB 多 token | ≈1,044.5 MB |

- 写入均成功（`kb_store` ok）；该放大与 glibc arena 上限、整串 NFKC 修复无关，属预处理/索引文档与请求副本的多重复制叠加。
- **口径**：§9.1 的 daemon 稳态 RSS 是 idle（就绪+2s）测量；本项**不并入** idle 达标声明，不改 8 MiB 契约。作为残余风险记录，后续 change 优化（流式预处理/减少全量拷贝/大正文后 allocator trim）。
- 证据：`rss/body-memory-linux.json`；Windows 未做同等大正文测量。

## 6. 未闭环项与已知限制（必须保留）

| 项 | 状态 | 说明/证据 |
|---|---|---|
| startup→`/health.ready` ≤300 ms | ❌ 未达标 | Windows 中位 1528.6 ms、Linux 内部中位 522 ms；`rss/*-daemon.json`、`bench/summary.md` |
| 真实用户语料 p95 | ❌ 未验证 | 无 operator `--corpus`；合成语料偏乐观（§9.4 R10）；任务 2.5 未勾选 |
| 24 h soak / 段合并/监听压力下 RSS 漂移 | ❌ 未测 | 本轮仅 3 轮重启稳态；不在 change 范围 |
| 原生 Linux x64（非 WSL2） | ⚠️ 环境阻塞 | `ci/native-linux.json` 记录 `status=blocked`（WSL2 不算原生）；任务 5.3 未勾选 |
| Windows 跨会话/RDP 单实例 | ⚠️ 环境阻塞 | `ci/windows-cross-session.json`：本机仅 1 个交互 WTS session；第二会话路径未验证；任务 5.4 未勾选 |
| 8 MiB 合法正文写入后 RSS 放大 | ⚠️ 风险已测量、未修复 | §5.3；不改 8 MiB 契约、不并入 idle 达标 |
| commit p95（内部 Tantivy） | ⚠️ 测量替代 | Windows 只有 MCP `kb_store` 往返代理；Linux 未测 |
| 远端 PR 流水线 | ⚠️ 未执行 | 仓库无 remote；本地 CI 等价门禁已全绿；任务 1.4（p0-foundation）保持未勾选 |
| Windows AF_UNIX IPC | ✅ 已按契约闭环 | P0 明确 AF_UNIX 延后：Windows 固定 loopback TCP + `.grain/token` Bearer；文档/实现/测试一致，残余风险（同用户进程可读 token）已记录 |
| `preflight/mcp-e2e` 改接产品 daemon | ✅ 已闭环 | 18/18 PASS；证据 `e2e/mcp-product.json` |
| Windows 显式外来 ACE 清除 | ✅ 已闭环 | `reset_private_dacl` 替换 DACL + doctor 复核；Windows 单测通过 |
| Linux 目录 fsync 失败语义 | ✅ 已闭环 | `E_IO reason=dir_fsync_failed` + 写路径回滚/保留 intent；Linux 单测通过 |
| CLI `--fix-acl` 实际修复测试 | ✅ 已闭环 | Windows doctor 修复测试 + Linux 权限 e2e |

**任务勾选口径**：本 change 共 33 项；30 项有真实运行证据已勾选；保持未勾选的 3 项为 **2.5**（无真实语料）、**5.3**（无原生 Linux 环境）、**5.4**（无第二交互会话）。归档不会把这些项标为完成。

## 7. 独立 verify 结果（5 个受影响 capability，归档前）

| Spec | 最终 verdict | CRITICAL | WARNING | 报告 |
|---|---|---|---|---|
| search-index | PASS_WITH_WARNINGS | 0 | 10 | `preflight/results/p0-closeout/verify/search-index.json` |
| local-daemon | PASS_WITH_WARNINGS | 0 | 7 | `.../local-daemon.json` |
| mcp-interface | PASS_WITH_WARNINGS | 0 | 3 | `.../mcp-interface.json` |
| cli-contract | PASS_WITH_WARNINGS（iteration 2） | 0 | 11 | `.../cli-contract.json` |
| note-store | PASS_WITH_WARNINGS | 0 | 6 | `.../note-store.json` |

- `p0-foundation` 的 7 个 capability 已在上一轮归档前 verify（0 CRITICAL），见 `preflight/results/p0/verify/`。
- 本轮 verify 只针对 `p0-closeout` delta；修复循环按用户规则每 spec 最多 3 轮（实际：cli-contract 2 轮，第 1 轮 1 CRITICAL「daemon 不可启动时 CLI bootstrap 仍用 icacls」→ 第 2 轮 0 CRITICAL；其余 4 个 spec 1 轮 0 CRITICAL）。
- 残余 WARNING（非阻塞，已记录）：Linux daemon/CLI 证据生成脚本未入库或 provenance 不完整、`truncated` 真实检索覆盖、Windows 8MiB 内存未测、recovery 阶段无独立 deadline、启动失败等待 120s 等；不改变归档决定，但作为后续改进项保留。

## 8. 复跑命令

```powershell
# Windows 原生
pwsh -File preflight/ci/run-local-matrix.ps1
pwsh -File preflight/p0-bench/run-bench-closeout-windows.ps1 -Exe target\release\grain.exe
pwsh -File preflight/p0-bench/measure-daemon-windows.ps1 -Exe target\release\grain.exe
py preflight/p0-bench/summarize-closeout.py
```

```bash
# Linux/WSL2（仓库与数据目录必须在 ext4，不能用 /mnt/*）
cd /root/closeout-wsl2 && bash preflight/ci/run-local-matrix.sh
./target/release/grain bench --docs 50000 --json --out /mnt/e/M/Rust/grain/preflight/results/p0-closeout/bench/linux-50000-rep1.json
# 真实 daemon 50k：见 preflight/results/p0-closeout/rss/linux-daemon.json 的生成脚本/命令
```

## 9. 结论

- P0 功能闭环与收尾：Linux daemon 50k 稳态 RSS 已从 84–86 MB 降到 **58.2 MB（✅ ≤80 MB）**；Windows IPC、MCP 零命中、startup watchdog、ACL、Linux fsync、双平台 daemon/bench 证据均已闭环；双平台门禁与产品级 e2e 全绿。
- **仍未达 §9.1 的项**：startup→`/health.ready`（两平台均超 300 ms），保留 ❌；8 MiB 正文内存放大作为已测量风险保留；真实语料、原生 Linux、跨会话未验证。
- 归档决定：按 OpenSpec 流程归档本 change，保留上述 ❌/⚠️ 项与 3 个未勾选任务；归档不代表这些项已验证。
