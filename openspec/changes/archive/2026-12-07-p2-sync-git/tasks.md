# Tasks

## 1. 契约与文档（先文档后代码）

- [x] 1.1 在 `docs/architecture.md` §7.4/§7.7 写清 `sync status` 的字段级形状（`repo`/`settings`/`scheduler`/`pending`/`last`/`git`、可空性、`paths` 采样上限 `pathCount`）与 `sync doctor` 的固定 issue code 集合；验证：`openspec validate p2-sync-git` 通过（允许既有“requirement 文本过长”WARNING；`--strict` 不作为本项目门槛），且字段名/取值与后续任务实现的常量一一对应（对照测试在 6.1 落地）
- [x] 1.2 在 `docs/architecture.md` §6.7 补执行细节：pull 期间写锁/维护门语义、`paths` 由 git 差异重算、`secrets/.vault/**` 变化时失效会话、`sync-state.json` 损坏按运行期状态重置；验证：与 §5.11/§6.13.1/§10.3 不矛盾，`docs/README.md` 链接可解析
- [x] 1.3 在 `docs/architecture.md` §7.1 补 `sync config` 选项到附录 A 键的映射，并确认 §7.5/§7.6 无需新错误码；验证：`rg "E_"` 新增错误码为 0，`cargo test -p grain-cli cli_contract` 既有断言仍通过
- [x] 1.4 在 `docs/architecture.md` §6.7 补“诊断输出 vs 机器可读输出”的区分：诊断 stdout/stderr 1 MiB 截断；路径清单流式解析并设文档化上限（≤200000 路径、累计 ≤64 MiB、单路径 ≤4096 B，超限 `E_IO paths_overflow`、不部分收敛）；验证：与 `sync` spec 的 Git invocation discipline 一致，`openspec validate p2-sync-git` 通过
- [x] 1.5 在 `docs/architecture.md` §6.7/§5.11 写清 `syncWindow` 新语义（`startedAt/preHead/pathCount/≤100 条 paths 样本`；收敛集合在 pull 后与恢复时用流式 diff 从 `preHead..HEAD` 重算；任何收敛失败置 stuck），并在 §7.5 把 sync/ssh 实际使用的稳定 `context.reason` 写入文档化集合（移除不再产生的 `output_truncated`）；验证：与 sync/local-daemon spec 一致，`openspec validate p2-sync-git` 通过，文档 reason 与代码常量（2.8）对照测试通过

## 2. core：状态、设置访问器与 GitRunner

- [x] 2.1 增加 `sync.*` 设置访问器（backend/auto/interval/quiet/pullOnStart/opTimeout）并在 `Settings` 单测中断言默认值与范围校验；验证：`cargo test -p grain-core config::` 通过
- [x] 2.2 实现 `sync-state.json` 的原子读写（`v=1`、未知字段忽略、`v>1`/损坏按空状态继续并记日志、Linux 写后 fsync `.grain/`）；验证：单测覆盖缺失/合法/损坏/高版本，且 `sync state` 往返字节稳定
- [x] 2.3 实现 `GitRunner`：发现 git（`git --version`）、构造固定 env/`-c` 参数、stdin 置空、stdout/stderr 各 1 MiB 上限并 drain、超时轮询与退出码映射；验证：单测用可注入的假 git 脚本断言参数顺序、env 值、1 MiB 截断标志与错误映射（不用真实网络）
- [x] 2.4 实现 Windows 杀树（`CREATE_SUSPENDED` + Job Object + `ResumeThread`，失败降级 assign + `TerminateJobObject` + ToolHelp 补杀）与 Linux 杀树（`pre_exec` `setpgid` + `kill(-pgid)`）；给 `windows-sys` 增加 JobObjects/ToolHelp/ProcessStatus feature；验证：单测用“先 fork 长睡孙进程”的假 git 断言超时后孙进程也被杀（Windows 与 Linux 各跑一次）
- [x] 2.5 输出脱敏：URL userinfo/凭据形态不进日志；验证：单测断言 `https://user:pass@host/repo` 与 `ssh://token@host` 记录后不含 `pass`/`token`
- [x] 2.6 实现流式路径清单通道：`git status/diff/ls-files -z` 的 stdout 逐块解析（不进入 1 MiB 诊断缓冲），按文档上限（≤200000 路径、累计 ≤64 MiB、单路径 ≤4096 B）收集，超限返回 `E_IO` `paths_overflow` 且不部分收敛；验证：单测用假 git 输出 60k 路径断言完整收集、超限用例断言错误码与无部分结果，1 MiB 诊断截断行为不变
- [x] 2.7 实现 `syncWindow` 新语义：持久化只存 `pathCount` + ≤100 条样本；pull 后与启动恢复时用流式 diff 从 `preHead..HEAD` 重算完整收敛集合（移除 10k 静默截断）；重算或收敛失败置 stuck；验证：单测覆盖 50k 路径恢复全量收敛（非样本）、样本/`pathCount` 分离、失败置 stuck
- [x] 2.8 `context.reason` 单一来源：新增 reason 常量表并与 `docs/architecture.md` §7.5 文档化集合对照测试；移除未登记 reason 与不再产生的 `output_truncated`；验证：`cargo test -p grain-core` 对照测试通过，`rg` 代码中的 reason 全部在文档集合内

## 3. core：init / config / trust-host

- [x] 3.1 实现 `sync init --remote`：git init（幂等）、remote 设置、`.gitattributes` 补 `* text eol=lf`（保留用户其它行）、`backend=git` 持久化；验证：集成测试对临时目录跑两次，断言文件内容与 `git remote -v` 结果稳定
- [x] 3.2 实现 `sync config` 任意子集写入并即时生效；非法值 `E_INVALID` 指出字段；验证：CLI/IPC 测试覆盖每个选项与越界值
- [x] 3.3 实现 `sync trust-host`（指纹展示、`--yes` 写入、`--force` 覆盖、无确认退 2 `E_INVALID` 且不改文件）；验证：集成测试用生成的主机公钥断言 `known_hosts` 内容与退出码
- [x] 3.4 实现 `none` 后端下所有 sync 路径不 spawn git；验证：用 PATH 中放一个“被调用即失败”的假 git 断言 none 后端下commands 仍成功

## 4. core：pull / push / 窗口收敛 / 监听协同

- [x] 4.1 实现 `sync pull`：写锁 + 维护门 + 暂停 watcher、计算 `preHead` 与差异 `paths`、持久化窗口、执行 `pull --rebase --autostash`、成功清窗口；验证：本地 bare 仓库集成测试断言窗口生命周期与 `git reflog`/HEAD 结果
- [x] 4.2 实现 pull 后权威重算：逐路径对象写入（存在即复用）、`files` UPSERT（`written_by=sync`）、缺失行删除、Tantivy doc 与 `notes_scan` 删旧/插新、单次 commit + reload；验证：集成测试断言 50 篇中改写/删除/新增后 `notes.get`/`search` 命中与行数一致，且 trash 计数不变
- [x] 4.3 实现 `syncWindow` 恢复收敛（§6.13.1 逐路径、`preHead==HEAD` 清窗口、git 不可用保留并 `stuck`、改名按旧缺失/新存在）；验证：单测覆盖四个分支，集成测试 kill -9 后重启断言幂等（连续跑两次结果相同、无重复行）
- [x] 4.4 watcher 在窗口存在时丢弃/隔离事件、窗口清除后对账；验证：集成测试在窗口内篡改文件断言无 drift 记录，窗口清除后外部改动仍正常留证
- [x] 4.5 `secrets/.vault/**` 变化时失效会话并只读重开元数据；验证：集成测试在未解锁状态 pull 新 vault 文件，断言 `vault status` 读到新 `vaultId` 且 notes 操作不受影响
- [x] 4.6 实现 `sync push`（非快进 → `E_CONFLICT`，绝不 force）；验证：两个克隆推送冲突断言返回码与远端未被改写
- [x] 4.7 实现 `sync pull` 超时/被中断时安全中止：进程树被杀、错误映射 `E_IO`（`timeout`）、按 `preHead`/工作区状态收敛窗口（不留下无法恢复的半窗口）；验证：假 git 挂起测试断言超时后没有残留子进程且 `sync-state.json` 可被恢复流程收敛
- [x] 4.8 把 `status_paths`/`revision_diff`/`tracked_files` 切到 2.6 的流式通道（移除 `parse_checked` 的 1 MiB 截断依赖），并覆盖 50k 变更集合与 `paths_overflow` 分支；验证：`cargo test -p grain-core sync::` 通过，50k 路径用例不再返回 `output_truncated`
- [x] 4.9 修复 verify C1：pull 成功后 affected/converge 失败（含 `paths_overflow`、I/O/完整性）与恢复收敛失败都必须置 `stuck=true`；`sync doctor` 在“窗口存在且未收敛”时（任何原因）报 `sync.window_stuck`；业务写被冻结返回 `E_BUSY`；验证：活体回归测试（假 git 200001 路径 pull 失败 → status.stuck=true、doctor 退 3、`kb_store` 返回 `E_BUSY`），并补恢复路径同类用例

## 5. daemon：调度器

- [x] 5.1 启动 pull：`pullOnStart` 异步执行且不阻塞 `ready`；验证：集成测试用慢远端（假 git sleep）断言 `/health.ready` 先返回、pull 结果最终出现在 `sync status`
- [x] 5.2 quiet commit：写入后按 `sync.quietSeconds` 合并、空改动不提交、不 push；验证：集成测试断言一个窗口只产生一个 `sync: local changes` commit
- [x] 5.3 周期任务：`commit → fetch → pull --rebase --autostash → push`，单飞与忙时跳过；验证：集成测试把 interval 设为最小可测值，断言不并发、跳过被记录
- [x] 5.4 关闭：停止调度、等待 in-flight、干净退出不留窗口；验证：测试在 pull 进行中发停止信号，断言进程退出且 `sync-state.json` 可恢复

## 6. 表面：IPC / CLI / status / doctor

- [x] 6.1 实现 7 个 IPC 方法（`sync.status/init/config/pull/push/doctor/trust`）与参数/结果类型，未登记方法仍 `E_UNSUPPORTED`；验证：`cargo test -p grain-server` 的 IPC 契约测试断言方法集合、形状常量与 §7.4 一致
- [x] 6.2 CLI 新增 `sync` 命令组与 `--json` 注册规则；验证：`cargo test -p grain-cli cli_contract` 覆盖未知选项退 2、`--json` 只在 `status/doctor`、错误退出码
- [x] 6.3 `sync status` 只读不联网、脱敏、`paths` 采样；验证：测试在远端不可达时仍返回形态合法的 JSON 且无凭据
- [x] 6.4 `sync doctor` 固定 issue code 与退出码 3/0；验证：逐个注入 not_configured/remote_missing/git_unavailable/window_stuck/known_hosts_missing/eol_risk 断言 code 与退出码
- [x] 6.5 `doctor check` 增加同步类发现（只读）；验证：`cargo test -p grain-core doctor::` 覆盖新 finding，且默认 `doctor check` 不改任何文件
- [x] 6.6 修复 trust-host 语义：`--yes` 时**先展示指纹再写入**（IPC `sync.trust` 未确认按 §7.4 返回 `E_INVALID`，CLI 先取指纹展示再确认写入）；`--force` 只替换目标主机条目、保留其它 `known_hosts` 条目；未知/变更主机密钥的 pull 失败信息必须提示 `grain sync trust-host`；验证：单测覆盖条目保留、先展示后写、错误文案与 IPC 确认语义
- [x] 6.7 修复诊断/状态一致性：解析 stdout 前检查 `stdout_truncated`（截断不得当完整记录）；`sync-state.json` 损坏/高版本回退时记日志；`sync config` 回显含 `backend` 且 CLI 不再显示 `backend=-`；`sync status`/`sync doctor` 的 git 探测纳入单飞 gate 或 `GIT_OPTIONAL_LOCKS=0`，避免与 `git add` 抢 `index.lock`；`sync.config` 走维护队列；验证：单测 + 并发探测用例
- [x] 6.8 补齐 spec 场景测试：pull rebase 冲突（真实 git 本地冲突）、远端不可达时 `sync status`、`sync doctor` 的 `git_unavailable`/`known_hosts_missing` 注入、Windows 长路径不带 `\\?\`、`sync status.pending.window` 样本/`pathCount` 语义；验证：`cargo test` 对应用例通过
- [x] 6.9 周期任务补显式 `fetch` 步骤（`commit → fetch → pull --rebase --autostash → push`），与 spec/design/architecture 一致；验证：e2e 断言 fetch 阶段执行（可用假 git 记录 argv）

## 7. 集成验收与平台证据

- [x] 7.1 双机同步 e2e：两个临时数据目录 A/B + 本地 bare 仓库，A 写→commit→push，B pull 后检索命中，B 写→push，A pull 后命中；验证：脚本化测试通过并把日志/JSON 存入 `preflight/results/p2-sync-git/`
- [x] 7.2 崩溃矩阵：窗口写入后 kill -9（pull 未生效/已生效/收敛中途）各一次，重启后状态自洽；验证：测试输出与窗口状态 JSON 入库
- [x] 7.3 卡住窗口：删除 `.git/` 模拟仓库不可用，断言写 `E_BUSY`、`doctor` 报 `sync.window_stuck`、读仍可用；验证：e2e 用例通过并入库
- [x] 7.4 同平台 LF/字节一致：主仓库提交→第二目录 pull 后文件字节与源一致；Windows 与 Linux 各跑一次，跨平台往返单独打标；验证：sha256 对比结果入库
- [x] 7.5 `cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`；验证：两平台（Windows 11 x64 与 Linux x64/ext4）各一次，日志入库
- [x] 7.6 50k 文件 pull 时长与内存观测（信息性，不设预算）：临时 50k 仓库 + 流式路径清单，pull 一次并记录耗时/daemon RSS/rowCount；验证：50k e2e 通过（不再出现 `output_truncated`），结果与复跑命令入库并标注“非 §9.1 预算”；若超出 200000 路径上限，以 200k 边界用例覆盖 `paths_overflow`
- [x] 7.7 容器化真实远端验收（执行环境有容器运行时时）：用容器运行真实 git 服务（HTTP + 内置 SSH）作为远端；两个 Linux 客户端容器模拟两台机器 pull/push 往返；用 `sync trust-host` 信任真实主机密钥后走 SSH push/pull；Windows 主机与 Linux 容器之间做 LF/sha256 字节一致往返；真实远端非快进 push 冲突 → `E_CONFLICT` 且远端不变。镜像、测试数据目录与端口由执行者本地选择（测试数据放临时目录，结束后清理容器/网络/目录，不拉新镜像、不产生多余 volume）；验证：脚本 + 脱敏后的日志/JSON 存入 `preflight/results/p2-sync-git/docker/`，清理证明（容器/镜像/临时目录状态）入库；执行环境不可用时如实标 ❌
- [x] 7.8 崩溃矩阵改为真实 kill -9（外部终止 daemon 进程，复用现有 e2e 杀进程方式；不用 debug `exit(86)` 环境变量），并补“pending intents 先于 syncWindow 收敛”的顺序断言；验证：kill -9 三相位用例通过、顺序用例通过、验收文档写明注入方法
- [x] 7.9 窗口语义变更后的 50k 回归：50k pull 崩溃后恢复按 `preHead..HEAD` 重算全量并收敛（非样本），记录耗时/RSS；验证：50k 恢复 e2e 通过，证据入库并标注信息性口径

## 8. 验收报告

- [x] 8.1 新建 `docs/p2-sync-acceptance.md`：验收映射（P2 双机同步、§11.1 集成/字节一致性、§11.2 验收 20 回归、§10.1/§10.3 窗口行）、证据路径、已验证/未验证分级；验证：文档链接可解析、数字与 `preflight/results/p2-sync-git/` 一致
- [x] 8.2 更新 `docs/README.md` 索引并检查 `architecture.md` §13 无需改动（P2 范围未变）；验证：`docs/README.md` 与根 `README.md` 的状态描述一致
- [x] 8.3 修复验收文档/证据一致性：`docs/p2-sync-acceptance.md` 与 `preflight/results/p2-sync-git/README.md` 的 ready 数字（2577 vs 2581）、grain-core 计数（550 vs 558）、`cli_contract`/server 归属、`fetch` 序列表述；登记 `preflight/README.md` 的 `p2-sync-git/` 与 `results/p2-sync-git/`；删除/合并重复的 `gate-summary.txt`/`linux-gates-summary.txt`；修正验收文档重复的 clippy 命令与 `sync/tests.rs` 注释中的不存在文件；验证：文档数字与证据逐项一致，`rg` 无过期路径

## Workflow follow-up

- 通过 `/openspec-verify-change` 验证后再归档；verify/archive/commit 不在本任务列表勾选。
- 归档后更新 `docs/README.md` 与验收报告中的证据路径；commit 前确认工作树干净。
