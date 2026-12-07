# `p2-sync-git` 证据索引

本目录保存 **P2 git 同步**（OpenSpec change `p2-sync-git`）的验收运行证据。
文件由实际运行生成或由脚本从运行产物机械整理（脱敏）；不得手工修改结论。证据等级与未验证项见
[`docs/p2-sync-acceptance.md`](../../../docs/p2-sync-acceptance.md)。

> 本轮 review/verify 修复后，Windows e2e **12/12**（含 7.6/7.9 两个 50k 信息性用例）、Windows 门禁、
> `sync::`、Linux 门禁、7.7 容器化真实远端均已在**最终代码**上重跑。Windows e2e 因 50k 耗时分为 3 批
> 运行（默认 10 例 + 50k pull + 50k 崩溃恢复续跑）。[windows-acceptance.json](windows-acceptance.json)
> 由 `preflight/p2-sync-git/summarize-acceptance.ps1` 从 [acceptance.jsonl](acceptance.jsonl) + 批运行记录
> [windows-acceptance.runs.jsonl](windows-acceptance.runs.jsonl) 生成（并以
> [windows-acceptance.log](windows-acceptance.log) 的 SUMMARY 交叉核对），**不得手改**；生成/复跑命令见
> “复跑命令”。构建缓存目录、toolchain 与本地路径属执行环境细节，按 AGENTS §3 不在证据中出现。

## 文件

| 文件 | 内容 | 来源 / 代码版本 |
|---|---|---|
| `acceptance.jsonl` | Windows e2e 验收逐用例一行 JSON（周期任务/单飞、pull 中停止、双机往返、启动 pull、3× 真实 kill 崩溃矩阵、卡住窗口、LF 字节一致；`-Include50k` 时含 7.6 50k pull 与 7.9 50k 崩溃恢复） | `preflight/p2-sync-git/acceptance.ps1`；**12 例均为本轮最终代码**，分 3 批运行（默认 10 例、50k pull、50k 崩溃恢复续跑；`-Resume` 只替换被重跑用例） |
| `windows-acceptance.runs.jsonl` | 批运行记录（每行一批：`batch`/`scope`/`cases`/`codeVersion`/起止时间/时间来源/`source`）；**运行元数据输入，不含用例结果**。由 `acceptance.ps1` 每次运行结束时自动追加；批 1/2 的记录在原始 `windows-acceptance.log` 被续跑覆盖后转录，时间口径逐条写在 `timestampsProvenance`（批 2 结束时间为推断值） | `acceptance.ps1`（自动追加）；批 1/2 记录的来源见各行的 `timestampsProvenance`/`source` |
| `windows-acceptance.json` | 上述 12 例的汇总 + 每用例 detail（含 sha256 / rowCount / 退出码；`grainBin` 为占位符）+ `runs`/`provenance`（3 批运行说明与派生核对字段 `caseMsTotal`/`spanMs`；若续跑重跑了更早批次的用例，旧批会带 `rerunCases` 且其 `caseMsTotal` 只累加仍归该批的用例） | 由 `preflight/p2-sync-git/summarize-acceptance.ps1` 从 `acceptance.jsonl` + `windows-acceptance.runs.jsonl` 生成并与 `windows-acceptance.log` 交叉核对（**勿手改**）；顶层 `startedAt/finishedAt` 只覆盖最后一批（50k 崩溃恢复） |
| `windows-acceptance.log` | 最近一批运行日志（50k 崩溃恢复续跑；`-Resume` 只记录被重跑的用例）；其余用例结果保留在 `acceptance.jsonl`；SUMMARY 的时间与逐用例结果由汇总脚本交叉核对 | 同上 |
| `gates-windows-fmt.log` | `cargo fmt --all --check`（exit 0） | 最终代码；输出经 `preflight/sanitize-output.ps1` 脱敏 |
| `gates-windows-clippy.log` | `cargo clippy --workspace --all-targets` deny warnings 的**等价执行**（`RUSTC_WORKSPACE_WRAPPER=<clippy-driver>` + `RUSTFLAGS=-D warnings` + `cargo check --workspace --all-targets`，见文件头）：标准 `cargo clippy` 入口在本次执行环境失败，实际报错为 workspace build script 按 MSVC 目标编译时找不到链接器（`error: linker link.exe not found`），lint 无法开始 | 最终代码；同上脱敏 |
| `gates-windows-test-all.log` | `cargo test --all-targets --no-fail-fast` 完整输出（exit 101：唯一失败为既有 P0 e2e 计时竞态） | 最终代码；同上脱敏 |
| `gates-windows-summary.txt` | 由 `gates-windows-*.log` 程序化抽取的退出码/逐 target test result/失败列表 | 最终代码；同上脱敏 |
| `core-sync-windows.log` | `cargo test -p grain-core --lib sync::`（56/56）完整输出 | 最终代码；同上脱敏 |
| `gates-linux.log` | **最终代码** Linux x64（WSL Ubuntu-22.04，ext4 数据目录）：fmt/clippy exit 0、`sync::` 53/53、`e2e_acceptance` 31/31 | 最终代码重跑；本机绝对路径已机械脱敏 |
| `openspec-validate.log` | `openspec validate p2-sync-git`（exit 0；WARNING 为任务 1.1 允许的既有“requirement 文本过长”） | 最终代码；CLI 输出经脱敏 |
| `p0-rebuild-race-clean-head.log` | 既有 P0 e2e `crash_recovery_index_rebuild_interrupted` 在 **clean HEAD（c02348c）构建的二进制**上同样失败（`left: Some(0) right: Some(3)`），证明该计时竞态非本 change 引入 | 独立 worktree 构建 + 单用例复跑，输出脱敏（本轮机械修正历史乱码为 UTF-8） |
| `docker/` | **7.7 容器化真实远端验收（最终代码重跑，4/4 pass）**：真实 Gitea HTTP/SSH 远端往返与 `trust-host`、Windows↔Linux LF/sha256、真实远端非快进冲突；含清理证明（`imagesAdded=0`、`volumesAdded=0`、`leftoverVolumes=0`、无容器/网络/临时目录残留）。`docker/legacy-early-code/` 保留早期代码版本旧产物（仅 provenance 参考） | `preflight/p2-sync-git/docker/docker-acceptance.ps1`；生成时脱敏 |

## 关键数字（来自上述文件）

- Windows e2e（本轮最终代码）：**12/12 pass**（默认 10 例 + `-Include50k` 的 7.6/7.9 两个 50k 信息性
  用例；分 3 批运行，见 `windows-acceptance.json.runs`）。
  - 双机往返（24.4 s）：A→B、B→A 检索均命中；3 次连续写入合并为 1 个 `sync: local changes` 提交；干净关闭无 `syncWindow`。
  - 启动 pull 不阻塞 ready（29.7 s）：**ready 2572 ms < pull 8000 ms**，last=pull/ok。
  - 1 分钟周期序列（79.6 s）：观测 `commit → fetch → pull → push` 四个完成标记，远端 3 commits。
  - 周期单飞（92.3 s）：手动 pull 进行中，周期 tick 记录 `skipped_busy`，`scheduler.lastResult=skipped`。
  - pull 中停止（29.6 s）：daemon 退出，重启后窗口清空、ready、写入静默提交成功。
  - 崩溃矩阵（真实外部 kill；无 debug `exit(86)` 注入）：三相位均恢复自洽——`pull.window_written`
    未生效相位清窗口 0 行（recovery 4607 ms）；`pull.after_pull` 全量收敛 2000 行（recovery
    30150 ms）；`pull.mid_converge` 全量收敛 300 行（recovery 8207 ms）；三者恢复日志均满足
    `recovery.intents_done` 早于 `recovery.sync_window_done`，二次重启行数不变（2000/300）。
  - 卡住窗口（29.4 s）：写 `E_BUSY`、`sync doctor` 退 3 且报 `sync.window_stuck`、读可用；修复后窗口清除。
  - LF/字节（18.6 s）：Windows 同平台 sha256 `EDDB5159…DC39` 一致、CR 字节 0、146 B。
  - 7.6 50k pull（最终代码，信息性，**非 §9.1 预算**，848592 ms）：生成 30.1 s、pull **645210 ms**、
    daemon RSS **104 MB**、rowCount **50000**、pull exit 0（该用例不读取 `output_truncated` 标志；
    “不再截断”由 50k 拉取成功（路径清单走流式通道）与单测 `streamed_path_lists_collect_fifty_thousand_changes`
    推导，不是该用例的记录字段）。
  - 7.9 50k 崩溃恢复（最终代码，信息性，**非 §9.1 预算**，698745 ms）：复用已 seeded 的 bare 仓库；
    窗口持久化后外部 kill（kill 时观测 `syncWindow.pathCount=0`，即元数据尚未刷新），重启按
    `preHead..HEAD` 重算全量——恢复 **625941 ms**、daemon RSS **112 MB**、rowCount **50000**、
    窗口清除且 `stuck=false`；**二次重启行数 50000 不变**（4.6 s），即恢复幂等。
- Windows 门禁（最终代码）：`cargo fmt --all --check` **exit 0**；`cargo clippy --workspace --all-targets`
  deny warnings 的等价执行 **exit 0**；`cargo test --all-targets --no-fail-fast` **exit 101**，唯一失败为
  既有 P0 计时竞态（clean-HEAD 复现见 `p0-rebuild-race-clean-head.log`）。逐 target：grain-core
  **577 passed / 1 ignored**（共 578）、grain-cli **58 passed**、`cli_contract` **16 passed / 4 ignored**
  （属 grain-cli target）、grain-server **71 passed / 2 ignored**（共 73）、e2e_acceptance **30/31**、
  vault_cli_e2e **2/2**。注意：all-targets 里的 `e2e_acceptance` 与 acceptance 脚本的 12 例不是同一组
  用例——前者中的既有 P0 计时竞态不影响 acceptance 脚本 12/12。
  门禁数字为 `gates-windows-test-all.log`（文件头 `generated` 时间）的快照；verify 第 3 轮另在
  `cargo test -p grain-server --lib` 全量并行负载下复现了既有 `daemon_lifecycle_health_ipc_and_clean_exit`
  flake（clean HEAD c02348c 同样复现、单用例复跑通过），属环境相关既有 flake，见
  `docs/p2-sync-acceptance.md` §5；本快照未触发它，两者不矛盾。
- Windows `sync::`（最终代码）：**56/56 pass**，含新增的只读探测 env、截断 stdout、状态回退日志、config
  回显、并发现测、主机密钥提示、spawn 失败置 stuck、fetch op、reason null、Windows 长路径真实 git 等用例。
- Linux x64（WSL Ubuntu-22.04，ext4，最终代码）：`cargo fmt --all --check` ✅、`cargo clippy
  --workspace --all-targets -- -D warnings` ✅、`cargo test -p grain-core --lib sync::` **53/53**
  （Linux cfg，无线程 Windows 专属长路径用例）、`cargo test -p grain --test e2e_acceptance --
  --test-threads=1` **31/31**。
- 7.7 容器化真实远端（最终代码）：**4/4 pass**；`two_machine` 级 HTTP/SSH 往返、真实主机密钥
  `trust-host`、Windows↔Linux sha256 `53FC31A9…3775D`/CR=0/119 B、真实远端非快进 `E_CONFLICT` 且远端不变；
  清理 `imagesAdded=0`、`volumesAdded=0`、`leftoverVolumes=0`。

## 复跑命令

```powershell
# 构建缓存目录与 toolchain 由执行环境决定（属本地配置，不入库）
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
# 若上面的标准入口在本次执行环境失败（已观察到：workspace build script 按 MSVC 目标编译时
# 找不到链接器，报 `error: linker link.exe not found`，lint 无法开始），用文档化等价执行方式：
#   $env:RUSTC_WORKSPACE_WRAPPER = '<clippy-driver>'; $env:RUSTFLAGS = '-D warnings'
#   cargo check --workspace --all-targets
cargo test --all-targets --no-fail-fast
cargo test -p grain-core --lib sync::
openspec validate p2-sync-git

# 汇总 JSON 由脚本生成（从 acceptance.jsonl + 批运行记录；不得手改）：
pwsh -File preflight/p2-sync-git/summarize-acceptance.ps1 -OutDir preflight/results/p2-sync-git

# Windows e2e 验收（默认 10 例；-Include50k 追加 2 个 50k 信息性用例）
# 可选 -CodeVersion <公开可核对的代码标识（如 commit 或 final-code）>：写入批运行记录，不写本地路径。
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git -Include50k
# 只重跑某个用例并保留其它通过结果（-Resume 只替换被重跑的用例）
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git `
  -Only two_machine_sync_roundtrip,periodic_sequence_commit_pull_push -Resume
# 50k 两例（信息性）：7.6 单跑；7.9 可用 -SeedRemote 复用已含 50k 种子的 bare 仓库
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git `
  -Include50k -Only pull_50k_files_informational -Resume
pwsh -File preflight/p2-sync-git/acceptance.ps1 -GrainBin <grain-bin> -OutDir preflight/results/p2-sync-git `
  -Include50k -Only pull_50k_crash_recovery -Resume -SeedRemote <seeded-bare-repo> [-RecoveryTimeoutSeconds <n>]
# 说明：每个验收进程结束时会把本批元数据追加到 <OutDir>/windows-acceptance.runs.jsonl 并调用汇总脚本。
# 若对一个没有批运行记录覆盖更早用例的旧 -OutDir 直接 -Resume，汇总脚本会因覆盖不完整而非零退出：
# 从空目录重跑，或先用批运行记录补齐该目录中既有用例的批次归属。

# Linux x64（ext4 数据目录；仓库与数据目录都不要放 /mnt/*）
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p grain-core --lib sync::
cargo test -p grain --test e2e_acceptance -- --test-threads=1

# 容器化真实远端（执行环境有容器运行时时；镜像用本地已有镜像，不拉新镜像）
pwsh -File preflight/p2-sync-git/docker/docker-acceptance.ps1 `
  -GrainBin <windows-grain-bin> -GrainLinuxBin <linux-grain-bin> `
  -OutDir preflight/results/p2-sync-git/docker -WorkRoot <data-drive-temp-root> `
  -GiteaImage <local-image> -ClientImage <local-image> [-ClientGlibcDir <glibc-loader-libs-dir>]
```

## 约束

- 所有用例只用临时数据目录；未读写用户 vault/`notes/`/`secrets/`。
- Linux 数据目录在 ext4，未使用 `/mnt/*`。
- 证据中本机绝对路径/主机名/用户名/本地镜像 tag/本地环境计数等已替换为占位符（生成时脱敏；历史产物机械脱敏）。
- 不包含原生 Linux（非 WSL2）、Windows 跨会话/RDP、24 h soak 的证据：这些是
  `docs/p2-sync-acceptance.md` 明示的未验证项。
