# P2 同步（`p2-sync-git`）验收报告

本报告记录 **P2 里程碑 git 同步**（OpenSpec change `p2-sync-git`）的实现范围、验收映射、
证据等级与未验证项。实现契约以 `docs/architecture.md`（§5.1/§5.11/§6.7/§6.13.1/§7.1/
§7.4/§7.5/§7.7/§10.1/§10.3/§13）与
`openspec/changes/p2-sync-git/{proposal,design,specs,tasks}.md` 为准。

> 证据等级：✅ 已验证（有本次运行证据）/ 📄 报告文字（依据代码或文档，未单独运行）/ 🧮 推算 / ❌ 未验证。
> 证据根目录：`preflight/results/p2-sync-git/`（文件清单见其 `README.md`）。证据只记录通用公开信息：
> 本机绝对路径、主机/用户名、本地镜像 tag、本地 toolchain 名等在执行时被脱敏为占位符。
>
> **本轮（review/verify 修复后）在最终代码上重跑了**：Windows fmt/clippy 等价方式/all-targets/`sync::`、
> Windows e2e **12/12**（默认 10 例 + 7.6/7.9 两个 50k 信息性用例；因 50k 耗时分为 3 批运行，见
> `windows-acceptance.json.runs`）、Linux x64（ext4）fmt/clippy/`sync::`/e2e、7.7 容器化真实远端
> （Gitea，4/4）。下文的 Windows e2e 与 50k 数字均来自本轮最终代码；仍不可验证的环境项在 §5 如实保留。
>
> Windows e2e 的汇总 `windows-acceptance.json` 由 `preflight/p2-sync-git/summarize-acceptance.ps1`
> 从 `acceptance.jsonl` + 批运行记录 `windows-acceptance.runs.jsonl` 生成（并与 `windows-acceptance.log`
> 的 SUMMARY 交叉核对），不得手改；批 1/2 的时间口径见 runs 各条的 `timestampsProvenance`（批 2 为推断）。

## 1. 交付内容（摘要）

| 层 | 内容 |
|---|---|
| `grain-core::sync` | `settings` 访问器、`sync-state.json` 原子读写、`GitRunner`（固定身份/EOL/非交互/超时杀树/1 MiB 输出上限/脱敏）、流式路径清单通道、`syncWindow` 持久化与逐路径收敛、`init/config/pull/push/status/doctor/trust-host/静默提交` |
| `grain-core` 集成 | `Engine` 持有 `SyncRuntime`；recovery 第 3 步改为真实窗口收敛（intents 先于窗口）；watcher 在窗口内丢弃漂移事件；`doctor check` 增加同步类发现（真实缺陷才报）；stuck 窗口冻结业务写（`E_BUSY`）；pull 改变 `secrets/.vault/**` 时失效 vault 会话并只读重读元数据 |
| `grain-server` | 7 个已登记 IPC 方法（`sync.status/init/config/pull/push/doctor/trust`，未登记方法仍 `E_UNSUPPORTED`）、`SyncScheduler`（启动 pull 异步、静默提交防抖、周期 `commit → fetch → pull --rebase --autostash → push`、单飞与忙时跳过、干净关闭）、单飞 gate、writer 通知 |
| `grain-cli` | `grain sync` 命令组（`init/config/pull/push/status/doctor/trust-host`）；`--json` 只在 `status`/`doctor`；退出码 0/2/3 |
| 文档 | `docs/architecture.md` §6.7 执行细节、§7.1 选项映射、§7.4 `sync status` 字段级形状、§7.5 `context.reason` 集合（无新错误码）、§7.7 `sync doctor` issue code 集合 |

契约不变量：`sync.backend=none` 不 spawn git；IPC 方法名不增不改；错误码沿用 `E_INVALID/
E_CONFLICT/E_IO/E_BUSY/E_UNSUPPORTED`；`.grain/` 永不进 git；pull 以工作区字节重算权威、
删除不还原不写 trash；`syncWindow` 是唯一“拉取未收敛”权威。

## 2. 验收映射

| 验收 | 场景 | 结果 | 证据 |
|---|---|---|---|
| §6.7 机器可读输出（计划修正 1.4） | 路径清单流式解析，不经过 1 MiB 诊断缓冲；诊断截断不得误解析 | ✅ | `docs/architecture.md` §6.7/§7.5；`cargo test -p grain-core --lib sync::` 中的 `sync::git` 用例 |
| §6.7 路径清单上限（2.6/4.8） | ≤200000 路径 / 累计 ≤64 MiB / 单路径 ≤4096 B；超限 `E_IO paths_overflow`、不部分收敛 | ✅ | `read_path_tokens` 单测（200k / 64 MiB / 4096 B 边界）；`streamed_path_list_overflow_is_e_io_paths_overflow`；`pull_paths_overflow_fails_before_convergence_and_keeps_window` |
| §6.7 50k 路径流式收集（4.8） | 50k 变更集合完整收集，不再返回 `output_truncated` | ✅ | `streamed_path_lists_collect_fifty_thousand_changes`（diff/ls-files/status 各 50k，>1 MiB） |
| P2 退出标准“双机同步” | 两个临时数据目录 A/B + 本地 bare 仓库，A 写→push→B pull→检索命中→B 写→push→A pull 命中 | ✅（本轮最终代码） | `acceptance.jsonl` 的 `two_machine_sync_roundtrip`（24.4 s） |
| `sync.pullOnStart` 异步 | 慢远端（假 git pull 睡 8 s）下 `daemon start` 仍先就绪，pull 结果随后出现在 `sync status.last` | ✅（本轮最终代码） | `startup_pull_does_not_block_ready`：ready **2572 ms** < pull 8000 ms，last=pull/ok（29.7 s） |
| `sync.intervalMinutes=1` 周期任务 | 真实 1 分钟间隔跑一次 `commit → fetch → pull → push`，远端出现本地提交，`sync status` 可观察 | ✅（本轮最终代码） | `periodic_sequence_commit_pull_push`：`commit/fetch/pull/push` 完成标记、远端 3 commits、last=push/ok（79.6 s） |
| 周期单飞（忙时跳过） | 手动 pull（慢假 git）进行中时周期 tick 记录 `skipped_busy`，不排队并发 | ✅（本轮最终代码） | `periodic_skips_when_operation_in_flight`：daemon.log 含 `sync.periodic 跳过（busy）`，`scheduler.lastResult=skipped`，手动 pull 最终 exit 0（92.3 s） |
| pull 进行中停止 | 慢假 git pull 进行中发停止信号：进程退出、状态可恢复、重启后收敛 | ✅（本轮最终代码） | `stop_during_pull_is_recoverable`：daemon 退出（stop=6139 ms）；重启后 window 清空、ready、写入静默提交成功（29.6 s） |
| 静默提交合并 / 干净关闭 | 3 次连续写入只产生 1 个 `sync: local changes` commit（init 提交之外）；停止 daemon 后 `sync-state.json` 无 `syncWindow` | ✅（本轮最终代码双机用例内断言） | `two_machine_sync_roundtrip` 内的提交计数与关闭后窗口断言 |
| 7.6 50k pull（信息性） | 50k 小笔记 + 本地 bare 仓库，pull 一次记录耗时/RSS/rowCount | ✅（本轮最终代码；信息性，非 §9.1 预算） | `pull_50k_files_informational`（848592 ms）：生成 30.1 s、pull **645210 ms**、daemon RSS **104 MB**、rowCount **50000**、pull exit 0；该用例**不读取** `output_truncated` 标志，「不再截断」由“50k 拉取成功（路径清单走流式通道）+ 单测 `streamed_path_lists_collect_fifty_thousand_changes` 断言 50k 变更完整收集（>1 MiB）”**推导**，不是该用例的直接记录字段；证据 `acceptance.jsonl` |
| 6.6 trust-host 语义 | `--yes` 先展示指纹再写入（未确认 IPC `E_INVALID`）；`--force` 只替换目标主机条目；SSH 主机密钥失败提示 `sync trust-host` | ✅ | 单测 `trust_host_requires_confirmation_and_writes_once`（含其它主机条目保留，并断言“先展示后写”：未确认返回 `E_INVALID` 且带指纹、不写 `known_hosts`）+ `pull_ssh_host_key_failure_points_at_trust_host`（主机密钥失败提示 `grain sync trust-host`）；7.7 最终代码重跑的真实 SSH 场景走真实 `trust-host --yes`（e2e 只断言“输出含指纹 + `known_hosts` 已写入 + 随后 push/pull 成功”，顺序语义由单测覆盖） |
| 6.7 诊断/状态一致性 | stdout 截断先检查；`sync-state.json` 回退记日志；`sync config` 回显含 backend；config 走维护队列；status/doctor 探测 `GIT_OPTIONAL_LOCKS=0` | ✅（本轮最终代码） | `read_only_git_probes_set_git_optional_locks`、`truncated_git_stdout_is_never_parsed_as_a_complete_record`、`corrupt_sync_state_fallback_is_logged_as_an_event`、`sync_config_writes_subset_and_rejects_out_of_range`、`read_only_probes_run_concurrently_with_quiet_commit` |
| 6.8 缺失场景测试 | pull rebase 冲突、远端不可达 status、doctor git_unavailable/known_hosts_missing、Windows 长路径真实经 git、status 样本/pathCount | ✅（本轮最终代码） | `pull_rebase_conflict_is_e_conflict_and_leaves_remote_unchanged`、`status_works_offline_with_unreachable_remote`、`doctor_reports_git_unavailable`、`doctor_reports_missing_known_hosts_for_ssh_remote`、`long_tracked_path_is_committed_by_real_git`、`window_persists_path_count_and_bounded_sample`；长路径 cwd 变体见 §5 |
| 6.9 周期 fetch | 周期序列为 `commit → fetch → pull → push`，e2e 断言 fetch 执行 | ✅（本轮最终代码重跑） | `periodic_sequence_commit_pull_push` 断言 `sync.periodic.fetch 完成` 标记 |
| 7.7 容器化真实远端验收 | 真实 git 服务（HTTP + 内置 SSH）上的两客户端往返、真实主机密钥 `trust-host`、Windows↔Linux LF/sha256、真实远端非快进冲突 | ✅ 4/4（**本轮最终代码重跑**；本地已有镜像、未拉新镜像；客户端镜像经挂载 glibc 运行时复用） | `preflight/results/p2-sync-git/docker/`（`summary.json`/`cleanup.json`/日志与 README；`legacy-early-code/` 保留早期快照） |
| 7.8 真实 kill -9 崩溃矩阵 | 外部终止 daemon 三相位 kill；恢复后自洽；`pending intents` 先于 `syncWindow` 收敛的顺序断言 | ✅（本轮最终代码） | `acceptance.jsonl` 的 `crash_matrix_window_written` / `crash_matrix_after_pull` / `crash_matrix_mid_converge`（recovery 4607/30150/8207 ms，行数 0/2000/300，二次重启幂等，intents<window）；注入方法见 §6.1 |
| 7.9 50k 崩溃恢复 | 50k pull 中途外部 kill → 重启按 `preHead..HEAD` 全量收敛（非样本），记录耗时/RSS | ✅（本轮最终代码；信息性，非 §9.1 预算） | `pull_50k_crash_recovery`（698745 ms，复用已 seeded bare 仓库）：窗口持久化后外部 kill 且窗口保留（kill 时观测 `syncWindow.pathCount=0`，即元数据尚未刷新，脚本记录该观测值而不硬断言 50000）；重启按 `preHead..HEAD` 重算全量并收敛出 **rowCount=50000**、窗口清除且 `stuck=false`；恢复 **625941 ms**、daemon RSS **112 MB**；**二次重启行数 50000 不变**（4.6 s），恢复幂等。证据 `acceptance.jsonl` |
| §11.1 集成（真实 git 远端） | 本地 bare 仓库与本 change 的双机/冲突/卡住场景 | ✅ | 上述 e2e + `cargo test -p grain-core --lib sync::`（push 非快进 → `E_CONFLICT` 且远端不变） |
| §11.1 字节一致性（同平台） | 主仓库提交 → 第二目录 pull 后 sha256 与源一致、无 CR | ✅（本轮最终代码） | `lf_byte_identity_same_platform`：sha256 `EDDB5159…DC39`、CR=0、146 B；`grain-core` 的 `pull_brings_files_and_recomputes_authority_from_workspace` 亦有 sha256/CR 断言 |
| §11.1 跨平台（Windows↔Linux） | Windows 主机作者笔记 push → Linux 容器 pull，sha256 一致 | ✅（本轮最终代码，7.7） | `docker/summary.json` 的 `windows_linux_lf_sha256_identity`：sha256 `53FC31A9…3775D`、bytes 119、CR=0 |
| §11.2 验收 20（回归） | 既有 notes/index/search/MCP 等行为不回归 | ✅（本轮最终代码） | Windows `cargo test --all-targets --no-fail-fast`（除 1 个既有 P0 计时竞态外全部通过，见 §5）：grain-core **577 passed / 1 ignored**、e2e_acceptance **30/31**（all-targets 的用例集，与 acceptance 脚本 12 例不同）、grain-server **71 passed / 2 ignored**、vault_cli_e2e **2/2** 等；Linux 最终代码 e2e **31/31** |
| §10.1 `sync pull` 中途 | 窗口写入后外部 kill（未生效/已生效/收敛中途），重启后自洽 | ✅（本轮最终代码） | crash matrix 三个 case；二次重启行数保持、无重复 |
| §10.3 `syncWindow` 卡住 | 删除 `.git/` → 写 `E_BUSY`、`sync doctor` 报 `sync.window_stuck`、读可用；修复后恢复 | ✅ | `stuck_window_blocks_writes` |
| §6.7 调用纪律 | 固定身份/EOL/非交互 env、1 MiB 上限、超时杀整棵树、脱敏；Windows 长路径用 `-c core.longpaths=true` | ✅（本轮最终代码） | `cargo test -p grain-core --lib sync::` 的 `git_discovery_and_command_discipline_match_architecture` / `oversized_git_output_is_capped_drained_and_flagged` / `timeout_kills_the_grandchild_process` / `git_output_is_redacted_before_logging` / `long_tracked_path_is_committed_by_real_git` |
| §6.13.1 窗口收敛 | `preHead==HEAD` 清窗口无动作、已生效逐路径收敛、改名/删除、git 不可用保留 + stuck、幂等 | ✅（单测与 crash matrix 均为本轮最终代码） | `window_convergence_handles_effective_and_ineffective_pulls`；`pull_git_spawn_failure_keeps_window_stuck_and_freezes_writes`；crash matrix |
| §7.4 IPC | 7 个 `sync.*` 方法集合与参数/结果形状 | ✅ | `cargo test -p grain-server` 的 IPC 契约测试；CLI 契约测试 |
| §7.7 CLI/输出 | `sync status/doctor` JSON 形状、`--json` 限制、退出码 0/2/3 | ✅ | `cargo test -p grain-cli` 的 sync 用例；e2e 中 `sync doctor` 退 3 |
| `sync doctor` issue code | 固定 6 个 code + 退出码 3/0 | ✅ | `cargo test -p grain-core --lib sync::`（doctor 用例）+ e2e stuck 用例断言 `sync.window_stuck` |
| `secret`/vault 协同 | pull 改变 `secrets/.vault/**` 时只读重读新 `vaultId`，notes 不受影响 | ✅ | `pull_changes_vault_metadata_without_blocking_notes` |

## 3. 平台证据

| 平台 | 内容 | 结果 |
|---|---|---|
| Windows 11 x64（本轮最终代码） | `cargo fmt --all --check` **exit 0**；`cargo clippy --workspace --all-targets`（deny warnings，标准 `cargo clippy` 入口在本次执行环境失败——workspace build script 按 MSVC 目标编译时 `link.exe` 未找到、lint 无法开始；采用文档化等价执行）**exit 0**；`cargo test --all-targets --no-fail-fast` **exit 101**：除 1 个**既有 P0 e2e 计时竞态**（见 §5）外全部通过——grain-core **577 passed / 1 ignored**（共 578）、grain-cli **58**、`cli_contract` **16 passed / 4 ignored**（属 grain-cli target）、grain-server **71 passed / 2 ignored**（共 73）、e2e_acceptance **30/31**（all-targets 用例集；与 acceptance 脚本的 12 例不同）、vault_cli_e2e **2/2**；`sync::` 过滤 **56/56**。另：**acceptance 脚本 12/12 全部通过（本轮最终代码）** | ✅ 见 §4 与 `gates-windows-*.log`、`gates-windows-summary.txt`、`core-sync-windows.log`、`acceptance.jsonl`。**门禁数字 provenance**：为 `gates-windows-test-all.log`（文件头 `generated` 时间）的单次快照；§5 记录的既有 `grain-server` e2e flake 在 verify 第 3 轮的独立并行运行中复现，但本快照未触发它，两者不矛盾 |
| Linux x64（ext4 数据目录，本轮最终代码） | `cargo fmt --all --check` ✅；`cargo clippy --workspace --all-targets -- -D warnings` ✅；`cargo test -p grain-core --lib sync::` **53/53**（Linux cfg，无 Windows 专属长路径用例）；`cargo test -p grain --test e2e_acceptance -- --test-threads=1` **31/31** | ✅ 本轮最终代码重跑，`gates-linux.log` |

同平台 LF 字节一致：本轮最终代码的 `lf_byte_identity_same_platform`（sha256 `EDDB5159…DC39`、CR=0、
146 B）与 `grain-core` 的 pull 用例（`pull_brings_files_and_recomputes_authority_from_workspace` 的
sha256/CR 断言）覆盖；跨平台由 7.7 最终代码的 Windows↔Linux 往返补充。

### 3.1 诊断输出 vs 机器可读输出（计划修正 1.4/2.6/4.8）

| 通道 | 用途 | 上限 / 行为 | 证据 |
|---|---|---|---|
| 诊断 stdout/stderr | 错误分类、日志、脱敏摘要 | 各 **1 MiB**，超限截断后继续 drain；**截断后不得当完整结果解析**（`GitOutput.stdout_truncated/stderr_truncated`） | `oversized_git_output_is_capped_drained_and_flagged` 等 sync 单测 |
| 机器可读路径清单（`status --porcelain -z` / `diff --name-only -z` / `ls-files -z`） | pull 前候选路径、pull 后受影响集合、窗口恢复收敛 | **流式** 8 KiB 逐块读取、按 NUL 切分，不进入 1 MiB 诊断缓冲；上限 **≤200000 路径、累计路径字节 ≤64 MiB、单路径 ≤4096 B**（`status` 的 3 字节 `XY ` 前缀不计入路径字节）；超限 → `E_IO`（`context.reason: paths_overflow`），丢弃部分结果、**不部分收敛**；stderr 仍按 1 MiB 截断 | `read_path_tokens` 单测（60k 路径、200k 边界、累计 64 MiB 边界、单路径 4096/4097 边界）；`streamed_path_lists_collect_fifty_thousand_changes`；`streamed_path_list_overflow_is_e_io_paths_overflow`；`pull_paths_overflow_fails_before_convergence_and_keeps_window`；50k e2e（见 §5） |

契约位置：`docs/architecture.md` §6.7 执行细节（“诊断输出 vs 机器可读输出”）+ §7.5
`data.context.reason` 列表；`openspec/changes/p2-sync-git/specs/sync/spec.md` 的 Git invocation
discipline 场景（50k 流式收集、上限先于收敛失败、诊断截断不误解析）。

### 3.2 容器化真实远端验收（7.7，本轮最终代码重跑）

在容器化真实 git 服务（Gitea，HTTP + 内置 SSH + 运行期生成的真实主机密钥）上，用两个 Linux 客户端
容器模拟两台机器，并以 Windows 主机做跨平台字节往返。**本轮在最终代码上重跑**：真实远端与客户端容器
均复用运行机上已有的本地镜像（**未从 registry 拉取、未新建镜像**）；Linux 客户端镜像为 musl 系，
脚本通过挂载 glibc 运行时（`-ClientGlibcDir`）直接执行 glibc 链接的 `grain` 二进制（不是用 loader
包一层，`daemon start` 子进程 re-exec 仍得到真实二进制路径）；MCP 写入钩子使用 bash+curl，不依赖 node。
测试数据放数据盘（非系统盘）的临时目录，结束后清理容器/网络/临时目录。结果 **4/4 pass**：

| case | 结果 |
|---|---|
| ① 真实 Gitea HTTP 远端、两个 Linux 客户端 A/B pull/push 往返 | ✅ |
| ② 真实 Gitea SSH 远端 + 真实主机密钥，`trust-host --yes` 后 push/pull | ✅ |
| ③ Windows 主机 ↔ Linux 容器 LF/sha256 字节一致（sha256 `53FC31A9…3775D`、CR=0、119 B） | ✅ |
| ④ 真实远端非快进 push → `E_CONFLICT` 且远端 `main` 不变 | ✅ |

清理证明（`docker/cleanup.json`，只覆盖本次最终代码重跑）：无本前缀容器残留、临时 network 删除、
临时目录删除、`imagesAdded=0`、`volumesAdded=0`、`leftoverVolumes=0`。证据：`docker/{summary.json,
cleanup.json,docker-acceptance.log,README.md}`；早期代码版本的旧产物保留在
`docker/legacy-early-code/`（仅 provenance 参考）。

> 说明：两轮产物均按仓库隐私规则脱敏（本机路径 → `<path>`、镜像 tag → `<remote-image>`/
> `<client-image>`、本地环境绝对计数 → `<local-env-count>`）；`docker-acceptance.ps1` 在生成时即
> 自动脱敏。早期产物中的 `images +26 / volumes +138` 属更早尝试的环境增量，与本轮最终代码重跑的
> `+0/+0` 结论不矛盾（旧产物 README 已写明该 provenance）。

## 4. 验证命令与门禁

```powershell
# 构建缓存目录、toolchain 由执行环境决定（本地细节，不入库）
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --all-targets --no-fail-fast
cargo test -p grain-core --lib sync::
openspec validate p2-sync-git

# 汇总 JSON 由脚本生成（从 acceptance.jsonl + 批运行记录；不得手改）：
pwsh -File preflight/p2-sync-git/summarize-acceptance.ps1 -OutDir preflight/results/p2-sync-git

# Windows e2e 验收（真实二进制 + 临时数据目录 + 本地 bare 仓库；10 例）
# 可选 -CodeVersion <公开可核对的代码标识（如 commit 或 final-code）>：写入批运行记录，不写本地路径。
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git
# 追加 50k 信息性用例（约 15–25 分钟，非 §9.1 预算）
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git -Include50k
# 续跑单个用例（保留既有通过结果，替换该用例；-SeedRemote 可复用已含 50k 种子的 bare 仓库）
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git `
  -Include50k -Only pull_50k_crash_recovery -Resume [-SeedRemote <bare-repo>] [-RecoveryTimeoutSeconds <n>]

# Linux x64（ext4 数据目录；仓库与数据目录都不要放 /mnt/*）
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p grain-core --lib sync::
cargo test -p grain --test e2e_acceptance -- --test-threads=1

# 容器化真实远端（执行环境有容器运行时时；镜像由执行者从本地已有镜像中选择，不拉新镜像）
pwsh -File preflight/p2-sync-git/docker/docker-acceptance.ps1 `
  -GrainBin <windows-grain-bin> -GrainLinuxBin <linux-grain-bin> `
  -OutDir preflight/results/p2-sync-git/docker -WorkRoot <data-drive-temp-root> `
  -GiteaImage <local-image> -ClientImage <local-image> `
  -ClientGlibcDir <glibc-loader-libs-dir>   # 仅当客户端镜像不带 glibc 运行时需要
```

结果见 `preflight/results/p2-sync-git/README.md`（文件清单与关键数字）。

### 4.1 `cargo clippy` 的等价执行方式

`cargo clippy --workspace --all-targets -- -D warnings` 是标准入口；若执行机的 clippy 入口不可用
（本 change 观察到的是：workspace build script 被按 MSVC 目标编译，链接器不存在，报
`error: linker link.exe not found`，lint 无法开始），可用 **等价执行方式**替代，并保留输出日志：

```powershell
# 通用等价方式：以 clippy-driver 作为 workspace wrapper，用 cargo check 执行全部 target
$env:RUSTC_WORKSPACE_WRAPPER = '<rust-bin>/clippy-driver[.exe]'
$env:RUSTFLAGS = '-D warnings'
cargo check --workspace --all-targets
```

两种方式都必须以 exit 0 结束才可宣称 clippy 通过；证据中需写明实际执行方式（标准入口或等价方式），
不得把未执行的入口写成通过。等价方式只替代“用什么驱动 lint”，不改变 `-D warnings` 的门槛语义。

## 5. 未验证项与残余风险（如实记录）

| 项 | 等级 | 说明 / 替代验证 |
|---|---|---|
| 真实 SSH 远端（`ssh://`、真实 sshd） | ✅（7.7 本轮最终代码重跑） | 容器内真实 Gitea SSH 服务 + 运行期生成的真实主机密钥；客户端 `sync trust-host --yes` 的输出含 SHA256 指纹、`.grain/known_hosts` 已写入，随后 push/pull 成功（e2e 的两条独立断言；“先展示后写”的顺序语义由单测 `trust_host_requires_confirmation_and_writes_once` 覆盖，不是 e2e 日志记录的时序）。`--force` 只替换目标主机条目由单测覆盖；主机密钥失败提示 `grain sync trust-host` 由 `pull_ssh_host_key_failure_points_at_trust_host` 覆盖。 |
| Windows ↔ Linux 跨平台字节往返 | ✅（7.7 本轮最终代码重跑） | Windows 主机作者笔记 push → Linux 容器 pull：sha256 一致、CR=0（见 §3.2 ③）。 |
| Windows e2e 12 例的代码版本 | ✅（本轮最终代码，分 3 批续跑） | 12 例均为本轮最终代码：默认 10 例一批、7.6 50k pull 一批、7.9 50k 崩溃恢复一批（`-Resume` 只替换被重跑用例）；`windows-acceptance.json` 的 `runs/provenance` 由 `summarize-acceptance.ps1` 从 `acceptance.jsonl` + 批运行记录 `windows-acceptance.runs.jsonl` 生成（并与 `windows-acceptance.log` 的 SUMMARY 交叉核对），顶层 `startedAt/finishedAt` 只覆盖最后一批；批 1/2 的时间口径见各 run 的 `timestampsProvenance`（批 2 为推断值）。 |
| 原生 Linux x64（非 WSL2） | ❌ | 沿用 P0 环境阻塞结论（`docs/dual-platform-report.md` §6）；本 change 的 Linux 证据来自 WSL2 Ubuntu-22.04 的 ext4 数据目录，未声称原生 Linux 独立验证。 |
| Windows 跨会话/RDP | ❌ | 沿用 P0 环境阻塞结论（`docs/dual-platform-report.md` §6），本 change 未新增证据。 |
| 24 h 周期同步 soak | ❌ | 计划延期 P4（proposal/design 已注明），不做。 |
| 7.7 产物脱敏与 provenance | 📄 | 本轮最终代码重跑由 `docker-acceptance.ps1` 在生成时自动脱敏（路径/镜像 tag/环境计数 → 占位符）；早期代码版本的旧产物保留在 `docker/legacy-early-code/`，仅作 provenance 参考，不代表当前结论。 |
| 50k 文件 pull 时长/RSS | ✅（本轮最终代码，信息性，非 §9.1 预算） | 流式路径清单通道下 50k pull 通过（case 848592 ms）：生成 30.1 s、pull **645210 ms**、daemon **RSS 104 MB**、rowCount **50000**、pull exit 0（该用例不读取 `output_truncated` 标志；“不再截断”由 50k 拉取成功（路径清单走流式通道）与单测 `streamed_path_lists_collect_fifty_thousand_changes` 推导）。pull 与恢复耗时主要在 50k 收敛（对象/权威/Tantivy），非 git 传输。 |
| 50k pull 崩溃恢复 | ✅（本轮最终代码，信息性，非 §9.1 预算） | 复用已 seeded 的 bare 仓库；窗口持久化后外部 kill（kill 时观测 `syncWindow.pathCount=0`，元数据尚未刷新；脚本记录该观测值，不断言 50000），重启按 `preHead..HEAD` **重算全量**并收敛出 rowCount 50000（不是持久化的 ≤100 条样本）；恢复 **625941 ms**、daemon RSS **112 MB**、窗口清除且 `stuck=false`；**二次重启行数 50000 不变**（4.6 s），恢复幂等。`daemon start` CLI 的 600 s 预算先到期后由 harness 轮询等到 ready；信息性口径，不据此设预算。 |
| 真实远端上的非快进 push / 冲突 | ✅（本地 bare 最终代码 + 7.7 最终代码真实远端） | 本地 `file://`（`push_rejects_non_fast_forward_without_rewriting_remote`）与 7.7 的真实 Gitea 远端均验证：push 被拒绝（`E_CONFLICT`），远端 `main` 未变。7.7 脚本断言的是“退出码非 0 + stderr 含 `E_CONFLICT` + 远端未变”，本轮日志记录的退出码为 **3**（记录值，非脚本硬断言；`E_CONFLICT`→exit 3 的契约由 `error_code_exit_codes_match_contract` 等退出码对照测试覆盖）。 |
| 既有 P0 e2e `crash_recovery_index_rebuild_interrupted` | 既有 flake（与本 change 无关） | 该用例在观察到重建新代际目录后 `taskkill` 守护进程；时间窗与重建完成时间竞争，clean HEAD 构建的二进制同样失败（证据 `p0-rebuild-race-clean-head.log`），证明不是本 change 引入；本轮最终代码 `cargo test --all-targets` 仍是唯一失败项（30/31），不修、不标通过。 |
| 既有 `grain-server` lib e2e `e2e_tests::daemon_lifecycle_health_ipc_and_clean_exit` | 既有 flake（与本 change 无关） | 在 `cargo test -p grain-server --lib` **全量并行**运行时偶发失败：`settings.set` 返回 `E_BUSY`（`context.reason=maintenance`，与 daemon 退出/维护门竞争），单用例复跑通过；verify 第 3 轮在 **clean HEAD（c02348c）** 独立 worktree 构建的二进制上同样复现，证明不是本 change 引入（该观察来自 verify 轮次运行，未落盘为仓库内证据，本轮未重跑）。门禁快照（`gates-windows-test-all.log`，文件头 `generated` 时间）中该 target 为 **71 passed / 2 ignored**、未触发；§3 的 71/2 是快照值，不保证每次并行运行都复现。不修、不标通过。 |
| Linux 门禁在最终代码上重跑 | ✅ 本轮完成 | WSL2 Ubuntu-22.04、ext4 数据目录：`cargo fmt --all --check` ✅、`cargo clippy --workspace --all-targets -- -D warnings` ✅、`sync::` **53/53**、`e2e_acceptance` **31/31**；`gates-linux.log` 已刷新为最终代码证据。 |
| Windows 真实 git 传输用例（MSYS） | ✅ 本轮完成 | `cargo test -p grain-core --lib sync::` 在最终代码上 **56/56 pass**（含 `file://` 远端 push/pull、超时杀树、长路径真实 git 等）；上一轮的 MSYS 命名对象限制未再出现（构建产物置于工作区之外执行）。 |
| Windows 长路径 cwd 子进程变体 | ❌ 环境限制 | >MAX_PATH 的**受跟踪文件路径**已由 `long_tracked_path_is_committed_by_real_git` 经真实 git 验证（并补 `-c core.longpaths=true`）；以 >MAX_PATH **数据目录作为子进程 cwd** 的变体在运行环境的长路径进程创建策略下不可构造（`long_data_dir_cwd_is_passed_without_verbatim_prefix` 记录跳过原因），未验证。 |
| 根 `README.md` 状态描述 | ❌ 不在本 change 范围 | 根 README 的里程碑状态未随本 change 更新；本 change 只维护 `docs/README.md` 索引与验收报告，根 README 待后续统一更新。 |

## 6. 已知实现取舍

- **`sync init` 在空仓库上创建一次初始提交**（消息同静默提交），并把未出生分支统一为 `main`：
  否则两台机器各自生成的 `.gitignore`/`.gitattributes` 会让首次 pull 以“untracked working tree
  files would be overwritten”中止；`docs/architecture.md` §6.7 执行细节已写明。已有提交的仓库不自动提交。
- **pull 失败（冲突/超时/IO）后做安全中止并按 `preHead`/工作区状态收敛窗口**：`preHead == HEAD`
  时只采纳窗口之后新出现的脏路径（避免把 pull 前的本地未提交改动误标为 `written_by=sync`），
  HEAD 变化时按 §6.13.1 全量收敛。这与 sync spec 场景 “no partial commit keeps the sync window
  open” 一致。
- **分支策略不在本 change 范围**（design Non-Goals）：已存在仓库保留原分支；远端分支名与本地
  不一致时需要人工 `git branch -m`。
- **路径清单走独立流式通道，诊断缓冲仍 1 MiB**（计划修正 1.4/2.6/4.8）：`git status/diff/ls-files`
  的路径输出按 NUL 流式解析，内存上界 = 64 MiB 累计路径 + 200k token 元数据（窗口 JSON 相应有界，
  50k 路径约 1.5 MB），不保留原始 stdout；诊断输出仍 1 MiB 截断且截断后不解析。超限 `paths_overflow`
  在收敛前失败（pull 保留窗口，恢复流程/`doctor` 暴露条件）。
- **`sync status` 永不因仓库不可读而失败**（§7.4 只读、不联网）：探测失败的字段退化为空值，
  `pending.window`/`last` 仍然可见。
- **Windows 调用的固定参数含 `-c core.longpaths=true`**（`docs/architecture.md` §6.7 已写明）：
  Git for Windows 默认 `core.longpaths=false`，否则 >MAX_PATH 的受跟踪路径无法索引/检出；长路径仍以
  规范化路径（不带 `\\?\` 前缀）交给 git。该参数只在 Windows 注入，Linux 固定参数不变。
- **7.7 的 glibc 挂载只属于验收 harness**：`-ClientGlibcDir` 让 musl 客户端镜像能运行 glibc 链接的
  测试二进制，不改变产品契约（产品二进制仍按平台正常构建；Linux 目标环境为 glibc）。

### 6.1 7.8 崩溃注入方法与顺序断言

- 注入方式：**外部终止 daemon 进程**，不使用 debug `exit(86)` 环境变量。Windows 用
  `Stop-Process -Force` + `taskkill /F`（等价 kill -9），Linux 用 `kill -9`；harness 在终止后确认
  进程消失，并断言 `sync-state.json` 仍保留 `syncWindow`。
- 三个相位（由 harness 观察点区分）：`pull.window_written`（窗口持久化后、pull 可能尚未生效）、
  `pull.after_pull`（HEAD 已变化、窗口仍打开）、`pull.mid_converge`（文件已出现、权威/索引收敛中途）。
- 恢复断言：窗口被清除且 `stuck=false`；按 `preHead..HEAD` 全量重算后行数正确（未生效相位允许
  0 行）；检索命中；二次重启行数不变（幂等）。
- 顺序断言：恢复启动的 daemon 日志中 `recovery.intents_done` 必须先于
  `recovery.sync_window_done`（pending intents 先于 `syncWindow` 收敛）。
- 注入方法为通用描述，不含本地路径/工具链。

### 6.2 verify WARNING/SUGGESTION 的处理

- **W15/W17/W16 已修复**：`GIT_OPTIONAL_LOCKS=0` 只读探测（6.7）、`sync.config` 走维护队列（W17）、
  崩溃矩阵真实 kill + intents 先于 window 顺序断言（W16，7.8）。
- **S1（窗口内事件缓冲/窗口结束复核）**：当前实现仍在窗口存在时丢弃 watcher 事件（design D3），
  窗口清除后不做额外全量对账；错误收敛风险由“收敛失败置 stuck + 下次启动重算 preHead..HEAD”兜底。
  记为已知限制（非本 change 阻塞项）。
- **S6（shutdown 响应 debounce）**：调度器停止时等待 in-flight 的预算沿用 `sync.opTimeoutSeconds`/
  writer 预算；未额外做响应去抖。记为已知限制。
- **S7（scheduler.running 语义）**：`sync status.scheduler.running` 由调度器在自动/启动 pull 时置位；
  手动 IPC `sync.pull/push` 不置位（窗口/`pending` 仍可见）。记为已知限制。
- **S8（双方都有本地 notes 的首次 init 冲突）**：保持 design Non-Goals 的范围外声明，不做自动合并/选边。
- **S1（第 2 轮 verify：`E_BUSY` 文案不区分 window_stuck）已修复**：窗口未收敛的 `E_BUSY`
  （`context.reason=window_stuck`）文案写明“窗口存在即权威可能落后于拉取的工区、重试不会恢复、请运行
  `grain sync doctor`”，与单飞 gate 的 `E_BUSY`（`context.reason=sync_busy`，已登记 reason）在 reason
  与文案上均可区分；测试断言见 `sync::tests` 的 window/spawn-failure 用例。

### 6.3 第 2 轮 verify 问题修复对照

| verify 问题 | 修复 | 证据 |
|---|---|---|
| W1 未登记 reason `sync_busy` | `context.reason=sync_busy` 登记进 `sync/reasons.rs` 常量表与 architecture §7.5（E_BUSY 集合）；server 单飞 gate 改用常量；grain-server/grain-cli 增加 sync 表面 reason 字面量对照测试 | `sync_surface_reasons_are_registered`（grain-server）、`sync_cli_reason_literals_are_registered`（grain-cli）、`reason_table_matches_architecture`（grain-core） |
| W2 `last.op` 可含 `fetch` 但文档未列 | §7.4 `last.op` 枚举补 `fetch`（周期任务显式步骤），`types.rs` 注释同步；测试断言文档枚举 + `op="fetch"` 可序列化 | `status_last_reason_is_null_and_op_enumeration_documents_fetch` |
| W3 `doctor check` 会报 `sync.eol_risk` 而 §7.7 未列 | §7.7 doctor check 复用集合补 `eol_risk`；测试断言 `doctor check` 报告 `sync.eol_risk` 且文档枚举含它 | `doctor_reports_remote_and_eol_findings_for_enabled_backend` |
| W4 `last.reason` None 时字段缺失 | 去掉 `skip_serializing_if`，`reason` 始终输出 `null\|string`；JSON 形状测试断言键存在且为 `null` | `status_last_reason_is_null_and_op_enumeration_documents_fetch` |
| W5 任务 6.7 测试缺失 | 补：只读探测 `GIT_OPTIONAL_LOCKS=0`（env 记录断言 + command_spec）、截断 stdout 不得当完整记录解析（rev-parse）、损坏 `sync-state.json` 记 `sync.state_fallback` 事件、`sync config` 回显含 `backend`、status/doctor 与静默提交并发探测 | `read_only_git_probes_set_git_optional_locks`、`truncated_git_stdout_is_never_parsed_as_a_complete_record`、`corrupt_sync_state_fallback_is_logged_as_an_event`、`sync_config_writes_subset_and_rejects_out_of_range`、`read_only_probes_run_concurrently_with_quiet_commit` |
| W6 主机密钥失败未提示 trust-host（测试缺失） | 假 git stderr 输出 `host key verification failed`：断言 `E_IO`/`git_failed` 且 message 含 `grain sync trust-host` | `pull_ssh_host_key_failure_points_at_trust_host` |
| W7 `git.pull` 的 `Err`（spawn/管道失败）未收敛窗口 | pull 调用 `Err` 走与失败 pull 相同的窗口收敛；不可收敛时保留窗口并置 `stuck=true`，`sync status.pending.stuck=true`、doctor 报 `sync.window_stuck`、业务写 `E_BUSY` | `pull_git_spawn_failure_keeps_window_stuck_and_freezes_writes` |
| W8 Windows 长路径需真正经 git | 新增真实 git 用例：>MAX_PATH 的受跟踪笔记由 `sync init`/静默提交真实加入仓库并提交；Windows 调用纪律补 `-c core.longpaths=true`（否则 Git for Windows 拒绝索引长路径）；长路径 cwd 子进程变体受环境长路径策略限制，如实记录（见 §5） | `long_tracked_path_is_committed_by_real_git`、`long_data_dir_cwd_is_passed_without_verbatim_prefix`、`git_discovery_and_command_discipline_match_architecture` |
| W9 7.9 证据声明超出脚本断言 | 50k 崩溃恢复脚本补断言（kill 时窗口存在/保留、恢复后清除且 `stuck=false`、`rowCount=50000`、二次重启行数不变；`pathCount` 只记录观测值不硬断言 50000）；**本轮已在最终代码重跑 50k**：恢复后 rowCount=50000、窗口清除、`stuck=false`、二次重启行数 50000 不变（4.6 s），kill 时观测 `pathCount=0`（元数据尚未刷新） | `preflight/p2-sync-git/acceptance.ps1`（`pull_50k_crash_recovery`）；`acceptance.jsonl`；README |
| W10 7.7 证据早于最终代码 + 镜像/卷计数矛盾 | 7.7 已在**本轮最终代码**上重跑（见 §3.2）；旧证据保留在 `docker/legacy-early-code/` 并写明 provenance；镜像/卷绝对计数按 AGENTS §3 以占位符/增量结论表示，日志首行 `+26/+138` 属更早尝试 | `preflight/results/p2-sync-git/docker/{summary.json,cleanup.json,docker-acceptance.log,README.md}` |
| W11 `windows-acceptance.json` 为多轮运行合并 | summary 增加 `provenance`、`runs` 说明（3 批：默认 10 例、50k pull、50k 崩溃恢复续跑，**12 例均为本轮最终代码**）；顶层 `startedAt/finishedAt` 只覆盖最后一批。第 3 轮收口后该 JSON 改由 `summarize-acceptance.ps1` 从 `acceptance.jsonl` + 批运行记录 `windows-acceptance.runs.jsonl` 生成（并与日志 SUMMARY 交叉核对），不得手改 | `windows-acceptance.json`、`preflight/results/p2-sync-git/README.md` |
| W12 证据日志乱码 | `openspec-validate.log`、`p0-rebuild-race-clean-head.log` 以 UTF-8 重新落盘（内容等价，机械修复） | 两个日志文件 |
| W13 clippy 可复跑入口 | 验收文档补通用“等价执行方式”说明（见 §4.1），不写本机路径/toolchain 具体值；标准入口的实际报错（workspace build script 按 MSVC 目标编译时 `link.exe` 未找到）写入证据日志头与 §3 | 本文档 §3/§4.1 |
| W14 根 `README.md` 状态过时 | 不在本 change 范围（只维护 `docs/README.md` 索引与验收报告）；已记录为后续统一更新项（见 §5） | — |
| S1（第 2 轮 verify，SUGGESTION；非 WARNING）`E_BUSY` 文案不可诊断 | 窗口未收敛与单飞忙的 reason/文案可区分（见 §6.2） | `window_stuck_error` 文案 + window 相关用例 |

## 7. 相关文档

- 契约：[architecture.md](architecture.md) §6.7/§6.13.1/§7.1/§7.4/§7.5/§7.7
- Change：`openspec/changes/p2-sync-git/`
- 证据索引：[../preflight/results/p2-sync-git/README.md](../preflight/results/p2-sync-git/README.md)
