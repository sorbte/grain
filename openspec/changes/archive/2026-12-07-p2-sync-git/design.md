# Design

## Context

事实源与约束：

- `docs/architecture.md` §6.7（同步后端、git 调用纪律、提交/周期/pull-on-start、冲突、SSH、子进程细节、`syncWindow` 与崩溃恢复）、§6.13.1（逐路径收敛）、§5.11（`sync-state.json` 形状、原子写、目录 fsync）、§5.1/§5.4（主仓库根 = 数据目录、跟踪范围、`.grain/` 不进 git）、§7.1/§7.4/§7.7（`sync` 命令组、7 个 IPC 方法、`sync status`/`sync doctor` 形状）、§8.4（本机 IPC 鉴权）、§9.1（长任务不在预算表，但不得拖垮交互）、§10.1（`sync pull` 中途行）、§10.3（`syncWindow` 卡住 → 写 `E_BUSY`、doctor `sync.window_stuck`）、§13（P2 退出标准“双机同步”）、§14 R23（git EOL/autocrlf）。
- 代码现状（只读调研）：`config.rs` 已注册 `sync.*` 六个键（无访问器）；`layout.rs` 已有 `sync_state_path()`、`known_hosts_path()`、`ensure_gitignore()`（`.grain/` 忽略）；`protocol.rs::IPC_METHODS` 已登记 7 个 `sync.*`，`grain-server/src/ipc.rs` 对已登记未实现方法统一 `E_UNSUPPORTED`；`watch` 已忽略 `.git/`/`.grain/`；authority 已有 `written_by` 常量 `sync`；`engine` 有 `sync_index_after_commit`、`recovery::run` 第 3 步扩展点与写锁/维护门基础设施；CLI 命令树用 clap derive，`--json` 只注册在只读命令上。
- 不变量：单 daemon/单 writer；intent 语义不被本 change 改写；Markdown 是事实源，pull 以工作区字节为准；索引与 `notes_scan` 可重建；密钥不落地（git 凭据不持久化）；MCP stateless 不变。
- 依赖：本 change 不依赖 `p2-backup-*`；备份/分享的 git 子进程策略在 P3 复用本 change 的 runner（本 change 不实现）。

## Goals / Non-Goals

**Goals:**

- 交付一个可测试的 git 同步后端：初始化、配置、静默提交、周期拉推、状态/诊断、SSH 信任、pull 窗口与崩溃收敛，全部映射到可执行验收场景。
- 把“pull 改文件”与漂移/恢复/索引三套状态机正确定序：窗口是唯一权威的“拉取进行中/未收敛”证据，任何路径收敛都幂等。
- 子进程行为在两个平台可预测：身份、EOL、非交互、超时杀树、输出上限与脱敏；失败可诊断且不破坏数据。
- 只做加法：IPC 不新增方法名、CLI 新命令组、`sync.*` 设置沿用附录 A、错误码沿用既有表。

**Non-Goals:**

- 备份导出/导入/curate/offline、`disk usage` 配额报告（同批其他 change）、分享（P3）、发布（P4）。
- 不实现 git 数据模型（分支策略、LFS、submodule、子仓库）、不管理远端、不保存 HTTPS 凭据、不做冲突自动合并。
- 不做多进程/多 daemon 同步；不把同步暴露为 MCP 工具；不改 `/mcp` 协议。
- 不承诺掉电强一致（§14 R21），只承诺进程崩溃后可收敛。

## Decisions

### D1. 模块归属：`grain-core::sync` 持有状态与算法，daemon 只做调度

- 新增 `crates/grain-core/src/sync/`：
  - `settings.rs`（或 `config.rs` 访问器）：`sync_backend/auto/interval/quiet/pull_on_start/op_timeout`。
  - `state.rs`：`SyncState`（`v,backend,lastRun,lastCommit,lastPullAt,lastPushAt,updatedAt,syncWindow?`）原子读写；未知字段忽略；`v>1` 视为运行期状态损坏 → 记录日志并按空状态继续（`sync-state.json` 属 §5.1 的“运行期/可重置”，不得因它阻塞启动）。
  - `git.rs`：`GitRunner`（发现 git、构造 argv/env、输出上限与 drain、超时与杀树、退出码映射、脱敏）。
  - `window.rs`：窗口的持久化/读取/逐路径收敛（调用 Engine 的权威与索引原语）。
  - `ops.rs`：`init/config/pull/push/status/doctor/trust_host` 的同步实现（同步、阻塞，交 daemon 的 blocking pool 执行）。
- `grain-server` 新增 `sync_scheduler.rs`：tokio 任务（启动 pull、quiet commit 防抖、周期任务、单飞与关闭）。
- 替代方案：把同步放在 CLI（否决：CLI 是短进程，quiet commit/周期任务无法持续；且多进程会破坏单写者）；放在 `grain-server` 而不在 core（否决：无法脱离 daemon 做单元/集成测试，且 `grain backup --offline` 之后的同步复用会重复实现）。

### D2. Git 子进程：无 shell、固定 env、超时杀整棵树

- 统一用 `std::process::Command`，绝不经过 shell；工作目录 = 数据目录。
- env：固定 `GIT_AUTHOR_*`/`GIT_COMMITTER_*`、`GIT_TERMINAL_PROMPT=0`、`GIT_ASKPASS=""`、`GIT_PAGER=cat`、`GIT_EDITOR=true`、`GIT_MERGE_AUTOEDIT=no`、`GIT_SSH_COMMAND`（`ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=...`，路径转正斜杠/引号）；stdin 置空。
- 参数：每个仓库操作前加 `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false -c core.quotepath=false`。
- 输出：诊断用的 stdout/stderr 各由独立线程读，最多保留 1 MiB，其余继续 drain 丢弃；结果记录 `truncated` 标志；日志前脱敏（URL userinfo、token 形态）。**机器可读输出单独走流式通道**：`git status -z`、`git diff --name-only -z`、`git ls-files -z` 的 stdout 交给逐块解析器（8 KiB 缓冲、按 NUL 切分）直接累积路径集合，不进入 1 MiB 诊断缓冲，也不存在“截断后解析”的风险；stderr 仍按 1 MiB 截断。流式通道设文档化上限：≤200000 路径、累计路径字节 ≤64 MiB、单路径 ≤4096 B；超限返回 `E_IO` `context.reason=paths_overflow`，且在写任何权威/索引变更之前失败（窗口保留并给出可操作提示）。50k 路径约 1.5–3 MB，内存有界；窗口 JSON 相应 ≤~3 MB，可接受。
- 超时：轮询 `try_wait`（100 ms）到 `sync.opTimeoutSeconds`；超时后杀整棵树：
  - Windows：spawn 先用 `creation_flags(CREATE_SUSPENDED)`，随即 `CreateJobObjectW` + `SetInformationJobObject(KILL_ON_JOB_CLOSE)` + `AssignProcessToJobObject`，再枚举该 pid 的主线程 `ResumeThread`；若任务分配失败，退化为“立即 assign + 超时 `TerminateJobObject` + ToolHelp 进程树补杀”，并在日志记录降级。需要给 `windows-sys` 加 `Win32_System_JobObjects`、`Win32_System_Diagnostics_ToolHelp`、`Win32_System_ProcessStatus` feature。
  - Linux：`CommandExt::pre_exec` 里 `setpgid(0,0)`；超时 `kill(-pid, SIGKILL)` 后 wait。
  - 两者都要 `wait` 回收，避免僵尸/句柄泄漏。
- 退出码映射：0 = 成功；非 0 由操作层分类（冲突类 stderr 含 `CONFLICT`/`rejected` → `E_CONFLICT`；其余 → `E_IO` 带 `context.reason=git_failed`；超时 → `E_IO` `timeout`；git 不存在 → `E_UNSUPPORTED` `git_unavailable` 还是 `E_IO`？采用 `E_IO` + `context.reason=git_unavailable`，因为这是环境问题而非能力不支持）。不新增错误码。
- 为什么不用 `git2`/libgit2：与 §6.7 的“调用 git 子进程 + 杀进程树 + 身份注入”契约不一致，且 libgit2 增加体积与 TLS/SSH 依赖；Rust 侧也没有官方 git 实现。

### D3. 窗口状态机与监听/写者协同

- `Engine` 持有 `Arc<SyncWindowState>`：`{window: Option<Window>, stuck: bool}`；`Window{started_at, pre_head, path_count, paths_sample}`，其中 `paths_sample` 只用于 `sync status` 展示（≤100 条），**收敛集合不依赖持久化样本**。
- 流程（pull）：
  1. 取得写锁 + 维护门（长任务通道 `writer.submit_maintenance`），暂停 watcher 的漂移判定（watcher 每轮检查窗口）。
  2. 计算 `preHead = rev-parse HEAD`；先以原子写持久化 `syncWindow{startedAt,preHead,pathCount:0,paths:[]}` 并 fsync 文件（Linux 再 fsync `.grain/`）——此时尚未 pull，受影响集合未知。
  3. 执行 `pull --rebase --autostash`（带 §6.7 env/args）。
  4. pull 成功后用**流式路径清单**计算完整受影响集合 `affected = diff(preHead..HEAD)`，把 `pathCount` 与 ≤100 条样本写回窗口，再按完整集合逐路径重算权威（对象一旦存在即复用）、写 `files(written_by=sync)`、删除缺失行、Tantivy doc 与 `notes_scan` 删旧/插新，单次 `commit + reader.reload`；若 `secrets/.vault/**` 字节变化，失效内存 vault 会话并只读重开元数据（损坏则按 §10.3 报 `E_IO`，不阻塞 notes/index）。
  5. 清除窗口并持久化；退出门/锁；通知调度器。
- 崩溃恢复（recovery 第 3 步）：窗口存在 → `rev-parse HEAD`；不可用 → 保留窗口并置 `stuck=true`；`preHead == HEAD` → 清窗口；否则用流式通道**重新计算**完整 `preHead..HEAD` 受影响集合（不依赖持久化样本），逐路径收敛后清窗口。重算或收敛的**任何**失败（git 不可用、`paths_overflow`、I/O/完整性错误）都必须置 `stuck=true` 并保留窗口。所有步骤幂等，重复 kill 不产生重复行或 trash。
- 写入冻结：`stuck=true` 时业务写 `E_BUSY`；正常 pull 期间写者被写锁挡住（与 rebuild/import 同一语义），不额外引入“窗口内写”分支。`sync doctor` 只要发现“窗口存在且未收敛”就报 `sync.window_stuck`，不限于 git 不可用。
- 为什么窗口 `paths` 用 git 差异而不是监听事件：监听在维护门/窗口内不可靠、`.git` 被忽略、且崩溃后事件已丢失；git 差异可在任意时刻重新计算。为什么持久化只存样本：50k 路径的 JSON 写入/fsync 成本与状态文件体积不划算，且恢复时 git 一定可读（否则直接 stuck），重算比持久化更可靠。

### D4. pull 后权威重算：以工作区字节为准，不写 trash、不写 intent

- 路径存在：读文件字节（≤8 MiB 校验走 §5.2 统一入口）→ 写对象（sha256 寻址，存在即复用）→ `files` 行 UPSERT（`written_by=sync`，`written_at` 取发现时间）→ 索引/侧车 UPSERT。
- 路径缺失：删 `files` 行、Tantivy doc、`notes_scan` 行；**不**写 `trash`、不还原（历史在 git）。
- 改名：旧路径按缺失、新路径按存在各一次（等价于删除+新增），不推断 rename。
- 不做逐文件 intent：窗口本身就是崩溃日志；收敛是“按当前 HEAD/工作区重算”的幂等操作。这与 §6.1 的写路径不同，需在 §6.8/§6.13.1 文档里写明（本 change 只补 §6.7/§6.13.1 的执行细节，不改语义）。
- `.vault/**` 不在 `files` 表：pull 后只重读元数据、失效会话；不把 vault 文件登记为对象（否则会进入 index/分享语义）。

### D5. 调度：daemon 内单飞任务，不阻塞 ready

- `SyncScheduler` 由 daemon 启动：
  - 启动：若 `backend=git && pullOnStart`，spawn 一次异步 pull（`tokio::task::spawn_blocking` 调 core），不 await。
  - quiet commit：writer 每次成功提交后发 `SyncEvent::WriteCommitted` 到一个 `tokio::sync::mpsc`；调度器用 `tokio::time::sleep(quietSeconds)` 合并事件，触发一次 commit（不 push）。
  - 周期：`tokio::time::interval(intervalMinutes)`，触发“commit→fetch→pull→push”。
  - 单飞：`AtomicBool` + `tokio::sync::Mutex`；忙则跳过本次周期（记录 `skipped_busy`），不排队。
  - 关闭：`watch` 通道通知，等待 in-flight 完成（≤ `opTimeout`），不再启动新任务。
- 为什么不在 CLI：CLI 无法在 quietSeconds 后仍存活；把调度放 CLI 会产生多写者与窗口竞争。
- 与写锁的关系：所有 sync git 操作走 `writer.submit_maintenance`（长任务通道），因此与索引重建/导入互斥；quiet commit 是短操作，同样串行。

### D6. 状态/诊断字段先写进架构再实现

`docs/architecture.md` §7.4/§7.7 目前只有 `sync status` 顶层字段名。本 change 第一步先补精确形状（字段级、可空、上限），再实现并用代码常量对照测试。拟定义：

```json
{
  "backend": "none|git",
  "repo": {"configured": true, "remote": true, "branch": "main", "head": "…", "dirty": false, "pendingCommits": 0},
  "settings": {"auto": true, "intervalMinutes": 180, "quietSeconds": 60, "pullOnStart": true, "opTimeoutSeconds": 300},
  "scheduler": {"enabled": true, "running": false, "nextRunAt": "…", "lastRunAt": "…", "lastResult": "ok|conflict|error|skipped"},
  "pending": {"stuck": false, "window": {"startedAt": "…", "preHead": "…", "pathCount": 12, "paths": ["notes/…"]}} ,
  "last": {"at": "…", "op": "pull|push|commit", "result": "ok|conflict|error", "reason": null},
  "git": {"available": true, "version": "2.43.0"}
}
```

- 规则：`pending.window.paths` 最多 100 条样本、总数用 `pathCount`（收敛集合在内存/恢复时重算，不依赖该样本）；`remote` 只给布尔（URL 不输出或只输出脱敏 host）；未知字段忽略；只读不联网。
- `sync doctor` issue code 固定集合（本 change 写入架构）：`sync.not_configured`、`sync.remote_missing`、`sync.git_unavailable`、`sync.window_stuck`、`sync.known_hosts_missing`、`sync.eol_risk`；`sync.eol_risk` 只在 `.gitattributes` 缺失/缺行且已有 commit 时报告；`sync.window_stuck` 在“窗口存在且未收敛”时报告（任何失败原因）。
- `data.context.reason` 以 `docs/architecture.md` §7.5 的文档化集合为单一来源：本 change 把 sync/ssh 实际使用的稳定 reason（`git_spawn`、`sync_read`、`sync_state_encode`、`sync_result_decode`、`ssh_unavailable`、`ssh_keyscan_failed`、`ssh_fingerprint_failed`、`ssh_tool_io`、`ssh_tool_failed` 等）写入 §7.5，移除不再产生的 `output_truncated`（诊断截断改为内部标志/日志），并加代码常量对照测试；禁止再出现未登记 reason。
- 不加 `--since` 类参数；不加 JSON 中嵌套的敏感字段。

### D7. CLI 与输出

- `grain sync` 子命令；`status/doctor` 注册 `--json`，其它子命令不注册（clap 自然退 2）。
- `sync config` 的每个选项映射到附录 A 的范围校验（复用 `Settings::set`），非法值退 2 并指出字段。
- `sync trust-host` 从已配置的 remote 解析 host（§7.1 没有位置参数），再经 IPC `sync.trust{host,force?,confirm?}` 执行（§7.4 保留 `host` 参数）；指纹展示 → `--yes` 写入；`--force` 覆盖；输出不带主机私钥材料。
- 人类输出只放摘要；诊断/进度写 stderr（§7.7）。

### D8. 与备份/分享的边界

- 本 change 只让主仓库同步；`backup export` 的输出目录通常不在数据目录内，不会被 git 跟踪（设计上也不在跟踪范围）。
- 分享仓库的 git 调用（P3）复用 `GitRunner` 的身份/超时/输出/杀树策略，但 `share.*` 不在本 change 实现；设计把 runner 做成可复用 API（`GitRunner::new(data_dir, settings).run(opts)`），不预先绑定 sync 语义。

## Risks / Trade-offs

- [Windows 杀树竞态：spawn 与 assign 之间 git 已 fork 孙进程] → `CREATE_SUSPENDED` + Job + `ResumeThread`；失败时降级为 assign + `TerminateJobObject` + ToolHelp 补杀，并在日志/验收中记录该降级路径；测试用“git 包装脚本先 spawn 长睡孙进程”用例覆盖。
- [超时窗口内写锁被长 pull 占用，交互写 `E_BUSY`] → 与重建/导入同语义，文档说明；pull 默认只在启动/周期/手动触发，用户可 `sync config --interval` 调整；任务里测 50k 文件 pull 的时长并记录。
- [跨平台 zip/字节一致性不适用本 change，但 LF 行尾是本 change 的字节契约] → 同平台 LF 往返测试 + `.gitattributes`/`-c` 断言；跨平台往返标记 ❌ 需两平台证据。
- [git 版本差异（`%aI` 格式、`--porcelain` 字段）] → 只解析 RFC3339/固定列，不比较字符串；以最小 git 版本做冒烟（仓库 CI 已有 Windows/Linux 环境）。
- [监听在窗口内仍可能收到事件] → 窗口存在时 watcher 直接丢弃/隔离，窗口清除后按权威状态对账；测试覆盖“窗口内改文件不产生 drift”。
- [pull 后 vault 元数据变化导致会话失效] → 失效并只读重开；损坏按 §10.3 报 `E_IO`，不阻塞 notes；验收 7 回归（vault 仍可解锁）。
- [50k 变更路径清单超过 1 MiB 诊断上限] → 路径清单走独立流式通道并设文档化上限（200000 路径 / 64 MiB / 单路径 4096 B）；50k 实测约 1.5–3 MB，内存与窗口 JSON 有界；超限 `E_IO paths_overflow` 且不部分收敛，doctor/status 给出可操作提示；诊断输出仍按 1 MiB 截断。
- [真实 SSH 远端不可用] → 执行环境没有可用容器/远端时，用本地 bare 仓库 + `GIT_SSH_COMMAND` 组装断言覆盖调用纪律；真实 SSH 打标签 ❌ 未验证，不伪造。

## Migration Plan

- 无数据迁移：`sync.backend` 默认 `none`，未启用时行为与 P1 完全一致；`sync-state.json` 首次写入才创建。
- 回滚：把 `sync.backend` 设回 `none` 并停止调度即可；已产生的 git 仓库/提交保留，不自动删除；窗口若残留，恢复流程仍会收敛（不依赖调度器）。
- 文档：先更新 §7.4/§7.7 与 §6.7 的字段/issue code，再实现；归档时新增 `docs/p2-sync-acceptance.md` 并登记 `docs/README.md`。

## Open Questions

- 是否需要在 `sync status` 暴露远端 URL 的 host/协议（脱敏后）以辅助排障？本设计先只给 `remote:true/false`，如评审要求可加法扩展（不改变现有字段）。
- 周期同步与 24 h soak 的交互（监听/同步/维护任务内存与段数回归）延期 P4，本 change 不做 soak。
