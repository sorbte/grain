# Proposal: p2-sync-git

## Why

P2「数据保命」是 `docs/architecture.md` §13 的下一个里程碑（sync/backup 含 curate 与分包、`backup import --offline`、`disk usage` 配额报告；退出标准：双机同步、备份恢复、灾难重建；验收 8、16、17、25）。P0/P1 已交付笔记、检索、daemon、MCP、vault、audit 与 secrets，但**同步只有设计没有实现**：

- `crates/grain-core/src/config.rs` 已注册 `sync.*` 六个设置（`backend=none`、`auto=true`、`intervalMinutes=180`、`quietSeconds=60`、`pullOnStart=true`、`opTimeoutSeconds=300`）却没有任何使用方；`layout.rs` 已有 `sync-state.json`、`known_hosts` 路径；`protocol.rs::IPC_METHODS` 已登记 `sync.status/init/config/pull/push/doctor/trust` 七个方法；但 `crates/grain-server/src/ipc.rs` 对它们统一返回 `E_UNSUPPORTED`，CLI 没有 `sync` 命令组，仓库里没有任何 git 子进程封装。
- 没有窗口与监听协同，`sync pull` 改写的 `notes/` 会被漂移检测当成外部改动留证甚至还原，直接破坏“拉取即生效”的语义（§6.7/§6.13.1）；这是数据保命里程碑最危险的一处。
- 双平台风险集中在 git：Windows 需要 Job Object + `CREATE_SUSPENDED` 才能可靠杀掉 ssh/pager 孙进程，`\\?\` 路径不能进 git argv，CRLF/`core.autocrlf` 会破坏 LF 字节契约；Linux 需要 `setpgid` + `kill(-pgid)` 与 ext4 数据目录。必须先写成可执行契约再实现。

本 change 只做 **git 同步**。备份导出、备份导入/curate/offline、`disk usage` 配额报告分属同批 `p2-backup-export`、`p2-backup-restore`、`p2-disk-quota`。

## What Changes

- **新增 `sync` 能力（core + daemon + IPC + CLI）**
  - **后端与初始化**：`sync.backend=none`（默认，不启动任何 git 子进程）或 `git`；`sync init --remote <url>` 幂等接管数据目录为主仓库（根 `.gitignore` 只忽略 `.grain/`、`.gitattributes` 为 `* text eol=lf` 且不覆盖用户其它行），只跟踪 `.gitignore`/`.gitattributes`/`notes/`/`secrets/`（含 `.vault/`），`.grain/` 永不进仓库。
  - **git 调用纪律（§6.7）**：固定身份环境变量（`Grain <grain@localhost>`，不读写用户全局身份）；每次调用带 `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false -c core.quotepath=false`；非交互（`GIT_TERMINAL_PROMPT=0`、`GIT_ASKPASS=`、`GIT_PAGER=cat`、`GIT_EDITOR=true`、`GIT_MERGE_AUTOEDIT=no`）；固定 `GIT_SSH_COMMAND`（`BatchMode=yes`、`StrictHostKeyChecking=yes`、`UserKnownHostsFile=<data-dir>/.grain/known_hosts`）；stdin 置空；诊断 stdout/stderr 各 1 MiB 上限并继续 drain；**机器可读路径清单（status/diff/ls-files）走流式解析、不进 1 MiB 诊断缓冲**，并设文档化上限（≤200000 路径、累计 ≤64 MiB、单路径 ≤4096 B，超限 `E_IO paths_overflow`）；输出先脱敏再进日志；单操作超时 `sync.opTimeoutSeconds` 后杀整个进程树（Windows Job Object + `CREATE_SUSPENDED` 或 Job 归属补杀，Linux `setpgid` + `kill(-pgid, SIGKILL)`）。
  - **调度**：受跟踪写后静默 `sync.quietSeconds` 只 commit（消息固定 `sync: local changes`，空改动不提交）；`sync.pullOnStart` 启动异步 pull 一次、不阻塞 `ready`；`sync.auto=true` 时按 `sync.intervalMinutes` 执行“收拢提交 → fetch → pull --rebase --autostash → push”；冲突 `rebase --abort` 后返回 `E_CONFLICT`，**永不** `push --force`、`reset --hard` 或自动选边。
  - **pull 崩溃安全（§6.7/§6.13.1）**：pull 前把 `syncWindow{startedAt,preHead,pathCount,paths 样本}` 持久化进 `sync-state.json`（样本 ≤100 条，仅供状态展示；收敛集合在 pull 后与恢复时用流式路径清单从 `preHead..HEAD` 重算），窗口内暂停漂移判定；成功后按工作区字节重算权威（`written_by=sync`）并补 Tantivy doc 与 `notes_scan`，再清窗口；恢复按“路径存在→重算、不存在→删权威/doc/scan 且不还原不写 trash、改名按旧缺失/新存在各一次、`preHead==HEAD`→清窗口无动作”收敛；任何无法收敛（git 不可用、`paths_overflow`、I/O/完整性错误）→ 保留窗口并置 `stuck`、业务写 `E_BUSY`、`doctor` 报 `sync.window_stuck`。
  - **SSH 信任**：`sync trust-host --yes` 展示远端主机密钥指纹后写入 `.grain/known_hosts`；没有 `--yes` 只展示不改文件；`--force` 覆盖既有条目；主机密钥只来自该文件。
  - **只读面**：`sync status`（不联网）`{backend,repo,settings,scheduler,pending,last,git}` 与 `sync doctor`（发现问题退 3）；IPC 实现 §7.4 已登记的 7 个方法，未登记方法仍 `E_UNSUPPORTED`。
- **CLI**：新增 `grain sync` 命令组（`init/config/pull/push/status/doctor/trust-host`）；`--json` 只注册在 `status`/`doctor`（写命令传 `--json` 退 2）；退出码 0/2/3 沿用 §7.6。
- **daemon**：同步调度器归 daemon（单写者）；启动 pull 不阻塞 `ready`；同步窗口持久化与冻结期间写命令 `E_BUSY`；`doctor check` 增加同步类发现（未配置/后端 none/窗口卡住/git 不可用/known_hosts 缺失）。
- **契约同步（实施第一步，先文档后代码）**：§7.4/§7.7 只给了 `sync status` 的顶层字段名，`repo`/`pending`/`last`/`git` 的子字段与 `sync doctor` 的 issue code 尚未字段级定义；先补 `docs/architecture.md` §7.4/§7.7 再实现，并加代码常量对照测试。不新造错误码，沿用 `E_INVALID/E_CONFLICT/E_IO/E_BUSY/E_UNSUPPORTED`。

**明确不做 / 不属于本 change**

- 备份导出/导入/curate/offline（`p2-backup-export`/`p2-backup-restore`）、`disk usage` 配额报告（`p2-disk-quota`）、分享（P3）、发布打包（P4）。
- 不实现自研 git 协议、远端托管、HTTPS 凭据管理、冲突合并 UI、自动选边、`push --force`；不新增 MCP 工具；不把 git 引入 MCP 工具面。
- 不改既有 notes/index/daemon/MCP/vault/audit 契约；IPC 只把已登记方法实现，不新增方法名。
- 不做同一数据目录的多 daemon/并发同步（单 daemon 单写者已保证串行）。
- 不承诺 pull 期间掉电零丢失（§14 R21），只承诺进程崩溃后的窗口收敛。

## Capabilities

### New Capabilities

- `sync`: git 同步后端的对外契约——后端选择与初始化、git 调用纪律（身份/EOL/非交互/超时杀树/输出上限/脱敏）、静默提交与周期调度、启动 pull、冲突处理、SSH 主机信任、pull 窗口与崩溃收敛、`sync status/doctor` 字段与错误码。

### Modified Capabilities

- `cli-contract`: 新增 `grain sync` 命令组、`--json` 限制、`sync status`/`sync doctor` 的 JSON 形状与退出码。
- `local-daemon`: 同步调度与启动 pull 不阻塞 `ready`；同步窗口冻结期间的写入语义（`E_BUSY`）与 `daemon.json`/`doctor` 可观察性。
- `crash-recovery`: recovery 固定顺序第 3 步（同步窗口）从“跳过扩展点”改为按 `§6.13.1` 收敛，并区分未生效/已生效/仓库不可用。
- `watch-drift`: 已持久化同步窗口内的路径事件不得被判定为外部漂移；窗口清除后再按工作区状态对账。

## Impact

- **代码**：新增 `crates/grain-core/src/sync/`（git 子进程封装、settings 访问器、`sync-state.json` 原子读写、窗口、调度）；`engine`（pull 后按工作区重算权威、补索引/侧车）；`crates/grain-server/src/daemon.rs`（调度器生命周期）；`crates/grain-cli/src/{lib.rs,commands/sync.rs,human.rs,output.rs}`；`protocol.rs`（参数/结果类型）；`doctor.rs`；`watch/`（窗口判定）。
- **依赖**：不新增 Rust crate（git 为外部子进程）；不改变二进制包体量预算。
- **契约/文档**：实施第一步更新 `docs/architecture.md` §7.4/§7.7 的字段级定义与 §6.7 中未精确处；新增 `docs/p2-sync-acceptance.md` 验收报告与 `preflight/results/p2-sync-git/` 证据索引，并登记到 `docs/README.md`。
- **架构不变量**：Markdown 事实源（pull 后以工作区字节重算权威，不以权威反向覆盖 git）；单写者/写锁（调度器在 daemon 内、长任务串行）；intent 恢复（窗口收敛不改 intent 表语义）；索引可重建；密钥不落地（git 子进程不持久化凭据，`known_hosts` 不是密钥）；MCP 2026-07-28 stateless 不变。
- **双平台**：Windows（Job Object/`CREATE_SUSPENDED`、`\\?\` 不进 git argv、CRLF 由 `-c` + `.gitattributes` 固定、`UserKnownHostsFile` 用正斜杠）；Linux（ext4 数据目录、`setpgid` + `kill(-pgid)`、AF_UNIX IPC 不变）。两平台共同行为：退出码映射、超时、1 MiB 输出上限、冲突 `E_CONFLICT`、`known_hosts` 只由 `trust-host --yes` 写入。
- **可验证方式**：本地 bare 仓库双机 e2e + **容器化真实远端验收**（执行环境有容器运行时时，用容器运行真实 git 服务作为远端（HTTP + 内置 SSH），两个 Linux 客户端容器模拟两台机器；镜像、数据目录与端口由执行者本地选择，测试数据放临时目录、结束后清理容器/网络/目录）：Gitea 类真实远端做 pull/push 往返与真实主机密钥 trust-host，Windows 主机与 Linux 容器之间做 LF/sha256 字节一致往返，并在真实远端上验证非快进 push 冲突；窗口内 kill -9 后重启收敛；`preHead` 未生效/已生效两条；窗口卡住时写 `E_BUSY` + `doctor`；`sync status/doctor --json` 形状。映射：P2 退出标准“双机同步”、§11.1 集成（真实 git 远端）与字节一致性行、§11.2 验收 20 回归、§10.1 `sync pull` 中途行、§10.3 `syncWindow` 卡住行。
- **未验证项（必须在任务中保留标记）**：Windows 跨会话/RDP（P0 环境阻塞结论沿用）、24 h soak（延期 P4）、真实公网托管远端/多用户权限（容器化远端为本地真实远端，标“容器模拟”而非公网）。真实 SSH 与跨平台字节一致在容器化远端可用时升级为已验证，不可用则如实标 ❌。
