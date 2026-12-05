# Proposal

## Why

`p0-foundation` 已于 2026-12-05 归档：双平台功能闭环、产品级 e2e 与 7 个 capability 的 verify 均无 CRITICAL，但归档时按诚实口径保留了若干 P0 验收缺口（见 `docs/p0-acceptance-report.md` §5/§6、`preflight/results/p0/verify/*.json`）：

- **性能预算未闭环**：Linux daemon 50k 稳态 RSS 82.8–94.8 MB，超过 `docs/architecture.md` §9.1 的 ≤80 MB 目标（差 3.5%–18.5%）；真实用户语料 p95、24 h 长稳态、CLI 热态中位、启动到 `/health.ready` 未按 §9.1/§9.3 口径测量。
- **双平台证据缺口**：原生 Linux（ext4，非 WSL2）未跑全量门禁；Windows 跨会话/RDP 单实例未模拟；Linux 权限错误用例缺失；远端 PR 流水线未执行（任务 1.4/2.6/7.9/8.10 保持未勾选）。
- **实现与契约的残余偏差**：Windows IPC 实际只用 loopback+Bearer，与架构 §7.4/§8.4 的「优先 AF_UNIX」表述不一致但未文档化；Linux rename 后目录 fsync 失败被忽略（§5.11 要求可观测）；`doctor --fix-acl` 不能清除显式宽 ACE；MCP 零命中的 `substringScan`/`indexStale` 由 reason 推断而非真实扫描状态；启动对账卡住时 daemon 仍可长期处于 ready（watch-drift/本地 daemon 契约要求 degraded/not-ready 与写 `E_BUSY`）；`.gitignore` 只在缺失时创建，不补齐 `.grain/`。
- **验证基础设施缺口**：`preflight/mcp-e2e` 未改接产品 daemon（任务 6.6）；degraded daemon 级 e2e 缺失（任务 5.7）。

本 change 是 **P0 收尾**：把上述缺口收敛为可复跑的测量/验收证据与最小实现修复，或者在没有相应环境时明确记录为「环境阻塞/未验证」，让 P0 是否达到 §13 退出标准有据可查。

## What Changes

- **性能测量与校准（主目标）**
  - **已预验证（2026-12-05，见 `preflight/results/p0-closeout/prevalidation/rss-feasibility.json`）**：Linux daemon 50k 稳态 RSS 超标的主因是 glibc per-thread malloc arena，不是 Tantivy writer arena（50/24/16 MB 无差异）。同一份干净 50k 数据、同一二进制：默认 arena 84.3–86.0 MB；`MALLOC_ARENA_MAX=1/2` 或 main 早期 `mallopt(M_ARENA_MAX,2)` 后 59.4–61.5 MB（4/4 次 ≤80 MB），20 次 CLI 查询 wall 52–58 ms 无可见回退。实现采用该已验证方案（Linux gnu；musl/Windows no-op），保留 §9.2 的 50 MB writer 预算与现有设置契约。
  - `grain bench` 增加**只读的真实语料模式**：`--corpus <dir>` 直接以用户语料（不复制、不落仓库、不写日志正文）测量建库/查询/体积；输出记录语料来源、字节数、文档数与环境条件。CLI `bench` 选项属 §7.1 契约，先更新 `docs/architecture.md` §7.1/§9.3 再实现。
  - 新增**真实 daemon 进程**测量口径（不是 bench 进程）：50k 稳态 RSS、CLI 热态中位、启动到 `/health.ready`、索引 commit p95；Windows 与 Linux ext4 各记录 3 次中位与原始采样。
  - **新发现并纳入本 change 量化**：8 MiB 合法正文写入后 daemon RSS 显著放大（单 token 8 MiB → ~130 MB；多 token 1/2/4 MiB → ~185/325/546 MB，随 token 密度线性外推 8 MiB 约 1 GB），与 arena 上限/整串 NFKC 无关。本 change 先补 1/2/4/8 MiB 单/多 token 测量并定位；能安全局部修复则修，否则在验收报告记录残余风险与后续方案，**不**改 8 MiB 契约、不把该数字算作 idle 稳态达标。
  - 若测量仍超目标，按 §9.1 校准政策产出**评审材料**（原因、数据、可选优化），**不得**静默放宽目标或把 bench 进程 RSS 冒充 daemon 预算。
- **可靠性收尾（最小实现修复）**
  - 启动对账 watchdog：超过 `daemon.startTimeoutSeconds` 仍卡住时，daemon 进入 `degraded`、`ready=false`/`indexReady=false`，业务写返回 `E_BUSY`，`doctor` 给出修复命令；不得长期谎报 ready。
  - MCP 零命中 `structuredContent.substringScan`/`indexStale` 必须来自真实检索结果，而不是由 reason 反推。
  - `doctor --fix-acl` 采用**替换 DACL** 的方式清除显式宽 ACE（当前 `icacls /inheritance:r /grant:r` 清不掉显式 ACE），失败时如实 exit 3。
  - Linux：rename 后父目录 fsync 失败返回 `E_IO(reason: dir_fsync_failed)`（通过测试注入验证），不得静默返回成功；Windows 继续 best-effort 并在文档记录掉电窗口。
  - `.gitignore` 已存在但缺少 `.grain/` 时幂等补齐（保留用户原有行）。
- **双平台验证**
  - 原生 Linux x64（ext4，非 WSL2）跑 `cargo fmt/clippy/test`、产品级 e2e、bench/RSS；Windows 跑同一套门禁。
  - Windows 跨会话/RDP 单实例：用 WTS session 枚举 + 计划任务在第二会话启动第二实例来验证；若环境不存在第二交互会话，明确记录「环境阻塞、未验证」并给出可复跑脚本，**不得**标为已验证。
  - CI：把本地等价矩阵固化为 `preflight/ci/run-local-matrix.*`；远端 PR 流水线有 remote 时跑一次并归档证据，无 remote 时记录未验证（任务 1.4 不勾选）。
  - `preflight/mcp-e2e` 增加「目标产品 daemon」模式（`--target-url`/`--token-file`），把现有 HTTP 断言跑在产品 daemon 上；补 degraded daemon e2e（启动即 degraded、写 `E_BUSY`、读可用）。
- **契约与文档对齐**
  - **先改架构再改实现**：`docs/architecture.md` §7.1（bench `--corpus`）、§7.4/§8.4（Windows IPC 实际为 loopback+Bearer，AF_UNIX 仅 Linux；残余风险记录）、§5.11（Linux 目录 fsync 失败语义）、§9.3（真实语料与 daemon 进程测量口径）、附录 A（如新增设置键）；同步 `docs/dual-platform-report.md` 的 Windows IPC 表述。**不改**错误码、退出码、JSON 字段名或既有数据格式。
  - 更新 `docs/p0-acceptance-report.md`：关闭 1.4/2.6/5.7/6.6/7.9/8.10 中能关闭的项，其余标 ⚠️/环境阻塞并附命令与证据路径；所有数字区分已验证/推算/未验证。

## Capabilities

### New Capabilities

- 无。本 change 只收尾既有 P0 能力，不引入新 capability。

### Modified Capabilities

- `search-index`: 新增「Real-corpus and daemon-process benchmark measurements」——真实语料只读模式与真实 daemon 进程测量口径（50k RSS、CLI 热态、startup ready、commit p95），超目标按 §9.1 校准政策记录而不是静默通过。
- `local-daemon`: 新增「Startup reconciliation watchdog」（超时 → degraded/not ready/写 `E_BUSY`）与「Windows local IPC transport」（loopback+Bearer 为 P0 Windows 契约，AF_UNIX 仅 Linux），与架构 §4.3/§7.4/§8.4 对齐后实现/测试。
- `mcp-interface`: 新增「Zero-hit completeness fields reflect actual scan state」——零命中 `structuredContent.substringScan`/`indexStale` 必须反映真实扫描状态。
- `cli-contract`: 新增「ACL repair replaces explicit broad ACEs」（`--fix-acl` 清除显式宽 ACE、失败 exit 3）与「Linux permission errors are actionable」（不可写路径 `E_IO`、不 panic、不创建骨架）。
- `note-store`: 新增「Linux directory fsync failure is observable」——rename 后父目录 fsync 失败返回 `E_IO`/稳定 reason，不得静默成功；Windows 掉电窗口保持文档化。

## Impact

- **代码**：`crates/grain-core/src/{bench.rs,engine/read.rs,platform/mod.rs,layout.rs,doctor.rs,watch/mod.rs,recovery/mod.rs}`（watchdog/fsync/ACL/gitignore）；`crates/grain-server/src/{daemon.rs,mcp.rs,http.rs}`（ready/对账超时、零命中结构）；`crates/grain-cli/src/{lib.rs,commands/mod.rs}`（bench `--corpus`、doctor）；`crates/grain/tests/e2e_acceptance.rs`（degraded/权限/长路径用例）。
- **验证工程**：`preflight/mcp-e2e`（产品 daemon 目标模式）、`preflight/ci/`（本地矩阵）、`preflight/p0-bench/`（真实语料/daemon 进程 3 次中位）、`preflight/results/p0/` 新证据目录；不手改既有生成证据。
- **文档**：`docs/architecture.md`（§5.11/§7.1/§7.4/§8.4/§9.3；必要时附录 A）、`docs/dual-platform-report.md`、`docs/p0-acceptance-report.md`、`docs/README.md` 索引（如新增文档）。
- **双平台**：Windows 11 x64（NTFS、DACL、跨会话验证）与 Linux x64（ext4、目录 fsync、原生 CI）；两平台都必须给出各自证据。
- **架构不变量**：不触碰 Markdown 事实源（真实语料只读）、单写者/恢复 intent、索引可重建、MCP 2026-07-28 stateless 与错误码稳定契约；性能类改动不得以放宽 §9.1 目标收尾。

### 明确不做的（Non-Goals）

- P1–P4 功能：vault/密码/bakcup/sync/share/audit/GUI/云/向量检索/MCP SSE/TLS/Origin/多人协作。
- 不承诺掉电零丢失（§5.4/§10.1 的同步语义不变）；不改变已发布错误码/退出码/既有 JSON 字段语义。
- 不把真实用户语料、vault、secrets 提交进仓库或写入日志；真实语料测量需要 operator 提供路径，默认不跑。
- 不为了跑绿而放宽 §9.1 预算、跳过未验证项或把环境阻塞项标为已验证。
