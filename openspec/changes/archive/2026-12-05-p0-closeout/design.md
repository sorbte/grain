# Design

## Context

`p0-foundation` 已归档（见 `openspec/changes/archive/2026-12-05-p0-foundation/` 与 `docs/p0-acceptance-report.md`），当前仓库有可运行的 P0 实现：Rust workspace（`grain-core/server/cli/bench` + 单二进制）、产品级 e2e、Windows/WSL2 全量测试绿、7 个 capability 的 verify 0 CRITICAL。归档时按诚实口径保留了 §9.1 Linux daemon RSS 超标、真实语料/24h soak/CLI 热态/startup-ready 未测、原生 Linux 与 Windows 跨会话未验证、`preflight/mcp-e2e` 未改接产品 daemon、若干实现/契约残余偏差等。

本设计只覆盖这些缺口的最小实现与测量方案，动机与范围见 `proposal.md`；行为契约见本 change 的 `specs/`。

关键既有约束：

- 事实源与证据规则：`docs/architecture.md` v2.1 是唯一设计事实源；性能数字必须按 §9.1/§9.3 口径并区分已验证/推算/未验证；不得手改 `preflight/results/` 既有生成证据。
- 架构不变量：Markdown 唯一事实源；单 daemon/单 writer/intent 恢复；索引可重建；MCP 2026-07-28 stateless；错误码/JSON 字段稳定；双平台（Windows 11 x64 / Linux x64 ext4，禁用 `/mnt/*`）。
- 当前证据：Windows daemon 50k 稳态 RSS 40.73/48.01 MB ✅；Linux/WSL2 修复 watcher 反馈环后仍 82.77–94.78 MB ❌（目标 ≤80 MB）；bench 50k Windows/Linux 的查询 p95 与 indexTotalRatio 均达标。
- 环境：本机有 Windows 11 + WSL2（4 vCPU，ext4），无原生 Linux 主机；Windows 当前可能只有单交互 session；仓库无 git remote 时无法执行远端 PR 流水线。

## Goals / Non-Goals

**Goals:**

- 用真实 daemon 进程与（可选的）真实语料补齐 §9.1/§9.3 的测量证据，让 P0 是否达到预算有可复跑结论；Linux daemon 50k 稳态 RSS 目标为 ≤80 MB。
- 以最小实现修复可观察的契约偏差：startup 对账 watchdog、MCP 零命中真实 completeness 字段、`doctor --fix-acl` 清显式 ACE、Linux 目录 fsync 失败可观察、`.gitignore` 补齐。
- 把双平台验证缺口变成可复跑脚本 + 证据或明确的环境阻塞记录；`preflight/mcp-e2e` 可指向产品 daemon。
- 契约变化先改 `docs/architecture.md`，再改代码/测试；归档证据不掩盖未闭环项。

**Non-Goals:**

- P1–P4 功能（vault/audit/backup/sync/share/GUI/云/向量/SSE/TLS/Origin/多人）不实现。
- 不改变错误码、退出码、既有 JSON 字段语义或数据格式；不承诺掉电零丢失。
- 不把真实用户语料、vault、secrets 提交/复制进仓库或写入日志；真实语料测量由 operator 指定只读路径。
- 不为了达标而放宽 §9.1 门槛、减少测量轮次或把环境阻塞项标为已验证；内存优化只在有测量依据时做。

## Decisions

### D1. 测量拆成“索引 bench”和“真实 daemon 进程”两条独立链路

`grain bench` 继续负责确定性的索引/查询/体积/段数测量（合成语料、临时目录）；新增 `--corpus <dir>` 只读模式测量 operator 提供的真实语料。daemon 的 50k 稳态 RSS、CLI 热态、启动到 ready、索引 commit p95 由独立 harness（`preflight/p0-bench/`，Windows PowerShell + WSL bash）在**真实 daemon 进程**上采样，报告记录进程边界、平台、采样方法与 3 次中位/原始样本。

- 备选：把 daemon RSS 塞进 `grain bench`——否决，bench 是独立进程，RSS 与 daemon 不可比（P0 已因此误导风险）。
- `--corpus` 只读并记录 provenance；不复制语料、不输出正文、不在报告中写绝对路径（只写 corpus 名称/字节数/文档数）。缺失/不可读路径在测量开始前返回 `E_INVALID`。
- 新增 CLI 选项属 §7.1 契约：先在 `docs/architecture.md` §7.1/§9.3 登记，再实现；输出 schema v1 只增字段（`corpusSource`、`processBoundary`、`samples`/`medians` 等）。

### D2. Linux RSS：预验证定位为 glibc arena，按已验证方案实现（writer arena 不变）

**预验证结论**（2026-12-05，干净 50k 数据、同一 release 二进制、每变体独立数据副本；证据 `preflight/results/p0-closeout/prevalidation/rss-feasibility.json`）：

- 默认 glibc arena（WSL2 4 vCPU，默认上限约 32）：idle 稳态 **84.3–86.0 MB**（RssAnon 74–78 MB）。
- `MALLOC_ARENA_MAX=1`：**59.6–61.5 MB**；`MALLOC_ARENA_MAX=2`：**59.9–61.4 MB**（均为 2/2 次）。
- 实测是否取 1 的决定性证据（实现 watchdog 后复测）：启动对账在独立线程执行，`M_ARENA_MAX=2` 时该线程退出后 glibc 仍保留其 ~25 MB arena，idle 回到 **84 MB**；`M_ARENA_MAX=1` 让工作线程共享主 arena，idle 回到 **~60 MB**（3 次：59.6–61.5 MB；20 次 CLI 查询 wall 与默认同量级）。因此 cap 值取 **1**，不是 2。
- Tantivy writer arena 不是主因：同一流程下 50/24/16 MB 的稳态 RSS 无差异（辅助观察），因此**保留 §9.2 的 50 MB writer 预算**，不改设置/契约。

**采用方案**：Linux gnu 目标在进程 `main` 最早期调用 `grain_core::platform::tune_process_allocator()` = `libc::mallopt(M_ARENA_MAX, 1)`（musl 无 glibc arena、Windows 无该问题 → no-op）；同时在 CLI/stdio 的 daemon spawn 路径带 `MALLOC_ARENA_MAX=1` 作为双保险（glibc 在进程启动时读取 env，避免 mallopt 调用时机差异），`daemon start --foreground` 由 main 的 mallopt 覆盖。不新增依赖、不改 §9.2 writer 预算、不新增设置键。

- 备选（否决）：把 writer arena 50→24/16 MB —— 实测无 RSS 收益；`malloc_trim` —— 非必要；jemalloc/mimalloc —— 新依赖 + 双平台构建复杂度，收益未证明；降低索引页缓存 —— 会影响查询，未采用。
- 验证：干净 50k 数据重跑 3 次中位（期望 ~60 MB）、20 次查询 p95 不回退、Windows bench/RSS 回归；Linux 原生/CI 复跑。若真机或 musl 行为不同，记录并以实测为准。

### D2b. 8 MiB 合法正文写入的内存放大（新发现，独立处理）

预验证中发现：合法 8 MiB 正文写入后 daemon RSS 不回落，且随 token 密度放大（单 token 8 MiB → ~130 MB；多 token 1/2/4 MiB → ~185/325/546 MB，按线性外推 8 MiB 多 token 约 1 GB）；与 arena 上限、整串 NFKC 补丁均无关。§9.1 的 idle 稳态口径不覆盖该状态，但不能因此隐藏。

决定：本 change 增加任务测量 1/2/4/8 MiB × 单/多 token 写入后的 RSS/峰值，定位分配来源（预处理 token 向量、Tantivy 文档/positions、MCP/JSON 副本、scan 侧车等）；若能用局部、低风险实现修复（例如避免多次全量拷贝/流式预处理/大正文后 allocator trim），则修并补回归；否则在验收报告记录残余风险、复现命令与后续优化建议，不修改 8 MiB 契约、不把该数字并入 idle 稳态达标声明。

### D3. startup watchdog：监听可先就绪，但对账超预算必须退出 ready

现状：daemon 在绑定 HTTP/IPC 后 `mark_ready()`，然后同步执行 `run_recovery/startup_reconcile`；对账卡住时 ready 长期为 true，违反 watch-drift/local-daemon 契约。设计：

- 保持 §4.3 的顺序（监听→daemon.json→ready→watch→indexReady），但在启动对账阶段加**截止时间** = `daemon.startTimeoutSeconds`（沿用既有设置，不新增键）。
- 对账在工作线程执行；主循环/健康面在截止时仍未完成则：`lifecycle=Degraded`、`ready=false`、`indexReady=false`、写入 `E_BUSY`（维护门保持），读继续用已打开代际；写 `daemon.log` 一次 `startup.reconcile_timeout`（不含正文）；doctor/status 给出 `grain daemon restart` / `grain index rebuild` 修复动作。
- 若对账在预算内完成，行为不变（ready→indexReady）。
- 备选：在 ready 前同步完成对账——否决，会改变 §4.3 已声明的启动时序与 CLI `daemon start` 的 ready 语义，且大索引恢复会拉长 ready；watchdog 方案兼容既有契约并满足“不得谎报 ready”。
- 该行为改变 `docs/architecture.md` §4.3/§7.3 的 ready 状态说明，先改架构再实现。

### D4. 零命中 completeness 字段来自真实检索结果

现状：`Engine::search_notes` 零命中返回 `Err(GrainError)`，MCP 只拿到 reason，`substringScan`/`indexStale` 由 reason 反推。设计：在 core 增加内部的 `search_notes_detailed`（或让 `search::search` 返回 `SearchOutcome`：`Hits(SearchResult)` / `ZeroHit{reason, index_stale, substring_scan, total_hits}`），MCP 用结构化的零命中结果直接映射 `structuredContent`；CLI/IPC 仍映射为现有 `E_NOT_FOUND`+reason（外部契约不变）。补 pending+scanned / skipped / truncated 的测试。

- 备选：扩展 `GrainError.data` 携带额外字段——否决，`data.context` 只允许 path/field/pid/reason，会污染稳定错误契约。

### D5. Windows P0 IPC 契约改为 loopback+Bearer；AF_UNIX 明确延后

现状：Rust std 在 Windows 无 AF_UNIX，实现为 loopback TCP+token，但架构 §7.4/§8.4 写“优先 AF_UNIX”。设计：把 Windows P0 契约明确为 loopback TCP + `.grain/token` Bearer（`daemon.json.ipcMode=http`），`ipc.mode=socket` 在 Windows 启动失败并给出可操作原因；Linux 保持 `0600` AF_UNIX + same-uid peer identity。先更新 `docs/architecture.md` §7.4/§8.4 与 `docs/dual-platform-report.md`（记录残余风险：同用户本机进程可读 token），再补 Windows/Linux 各自测试。**不**在本次尝试 Winsock AF_UNIX 实现。

### D6. ACL 修复使用“替换 DACL”而不是追加 ACE

现状 `doctor --fix-acl` 走 `icacls /inheritance:r /grant:r`，清不掉显式 Everyone/Users ACE。设计：Windows 平台提供 `reset_private_dacl(path, is_dir)`：构造只含 {当前用户完全控制, SYSTEM/Builtin Administrators 允许读的 ACE} 的新 DACL，`SetNamedSecurityInfoW(..., DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, ..., new_dacl)`；失败时回退 `icacls /reset` 后重设，仍失败则如实报 finding/exit 3。修复后重新用现有 `verify_private` 校验；目录递归修复只作用于敏感路径树（`.grain/` 与列出的敏感文件），不碰用户笔记。测试：显式 Everyone ACE、继承宽 ACL、NULL DACL、修复失败路径。

### D7. Linux 目录 fsync 失败必须可观察；Windows 保持文档化的 best-effort

`platform::atomic_write` 在 Linux rename 成功后 `fsync_dir(parent)`；失败当前被 `let _ =` 吞掉。设计：新增稳定 reason `dir_fsync_failed`（先写入 `docs/architecture.md` §5.11 的错误/失败语义），`atomic_write` 在 Linux 返回 `E_IO`；写路径复用既有“第④步失败”语义：删除新文件/按 old object 回滚，若回滚也失败则保留 intent 并 `mark_degraded`，不谎报成功；通过 `#[cfg(test)]` 故障注入钩子测试（生产不启用）。Windows 无文档化目录 fsync，保留 best-effort 并在 §5.11 明确掉电窗口；索引代际切换前的目录 fsync 按 §6.5 尽力而为。

### D8. `.gitignore` 幂等补齐

`DataDir::ensure_user_skeleton` 目前只在 `.gitignore` 不存在时创建。改为 `ensure_gitignore`：存在则读取，逐行检查是否已有 `.grain/`（等价 `.grain` / `/.grain/`），缺失时在末尾追加一行并原子写；保留用户其余内容与顺序，不重复添加。测试覆盖：不存在/已含/缺项/用户自定义内容保留/多行幂等。

### D9. 双平台证据与 CI

- 本地固定矩阵：`preflight/ci/run-local-matrix.ps1`（Windows：fmt/clippy/test/e2e/bench）与 `preflight/ci/run-local-matrix.sh`（Linux ext4：同上 + musl build）；证据写 `preflight/results/p0-closeout/ci/`。
- 原生 Linux：优先用 GitHub Actions `ubuntu-22.04` job（`.github/workflows/ci.yml` 已存在）在真实 ext4 跑；若当前仓库无 remote，记录“环境阻塞（无 remote）+ 本地 WSL2/脚本证据”，不标已验证。
- Windows 跨会话：`preflight/p0-bench`/`platform` 增加 WTS session 枚举（`WTSEnumerateSessionsW`）与计划任务启动第二会话实例的探针；若只有单会话，记录 ⚠️ 环境阻塞并保留可复跑脚本。
- `preflight/mcp-e2e`：增加 `--target-url <url> --token-file <path>` 模式，把现有 HTTP 断言（stateless、强制头、旧版本拒绝、无 session、401、tools/list/call）跑在产品 daemon 上；stdio 仍用产品代理子进程。补 degraded daemon e2e（人为破坏索引/对象或注入 startup 超时→health degraded、写 E_BUSY、读可用）。

### D10. 证据组织与不手改原则

新证据统一写 `preflight/results/p0-closeout/{bench,ci,e2e,rss}/` 与 `docs/p0-acceptance-report.md` 的更新，不覆盖 `preflight/results/p0/*` 历史证据；bench/RSS 报告由脚本生成，报告只引用/汇总。所有数字标注 ✅ 已验证 / 📄 报告文字 / ❌ 未验证，并在 §9.1 对照表中明确“Windows/Linux、合成/真实语料、3 次中位/单次”。

## Risks / Trade-offs

- [Linux RSS 优化后仍 >80 MB] → 不静默放宽：保留测量与尝试记录，形成校准评审材料；P0 预算项在验收报告保持 ❌/⚠️，由用户评审决定是否调整 §9.1 或继续优化。
- [降低 writer arena/页缓存影响写入或查询延迟] → 每项优化前后跑同一口径 bench（2k/10k/50k，3 次中位），p95 回退 >10% 即回退；涉及设置项先改架构。
- [watchdog 误杀正常的长恢复] → 预算沿用 `daemon.startTimeoutSeconds`（默认 120 s）且只在“超时仍在执行”时转 degraded；完成后不回溯失败；有超时测试与 e2e。
- [Windows DACL FFI 在不同 ACL 形态/文件系统下失败] → 回退 `icacls /reset` + 重设；仍失败报 exit 3 并给手动修复命令；只修敏感路径。
- [Linux fsync 失败注入改变生产路径] → 故障注入只在 `#[cfg(test)]`/测试环境启用；生产错误路径保持现有 intent/恢复语义。
- [真实语料不可得或含敏感内容] → 真实语料测量为 operator 显式 `--corpus`，只读、不提交、不记录路径/正文；P0 验收报告如实写“未验证（无真实语料）”或提供后结论。
- [原生 Linux/第二 Windows session 不存在] → 记录环境阻塞与复跑脚本，不冒充已验证；CI 有 remote 后补跑并归档。
- [契约改动（Windows IPC、ready 语义、fsync reason）与既有实现/文档冲突] → 先改 `docs/architecture.md` 与 `docs/dual-platform-report.md`，再改代码/测试；本 change 的 spec delta 与架构同步。

## Migration Plan

Greenfield 数据目录，无数据迁移。实施顺序：架构文档 → 测量 harness/bench `--corpus` → 可靠性实现（watchdog/零命中/DACL/fsync/gitignore）→ 双平台证据 → 验收报告更新。任何改动均可按 change 分支回退；不改变数据格式/错误码。若校准评审最终需要调整 §9.1 目标，单独记录评审结论，不在本 change 静默修改。

## Open Questions

- Linux RSS 能否在不降低写入/查询预算的前提下压到 ≤80 MB：由测量分解与小步实验回答；不改变 spec/任务分解。
- 当前环境是否存在原生 Linux/第二 Windows session：执行探针后回答，不影响代码任务。
