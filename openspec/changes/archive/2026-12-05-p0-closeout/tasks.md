# Tasks

> 本 change 是 **P0 收尾**：只关闭/收敛 `p0-foundation` 归档时保留的 P0 验收缺口，不实现 P1–P4 功能。
> 所有数字必须来自真实运行；未完成/未验证项保持未勾选并写入 `docs/p0-acceptance-report.md`。
> 契约类改动按顺序先改 `docs/architecture.md`，再改代码与测试。

## 1. 契约与文档先行

- [x] 1.1 更新 `docs/architecture.md` §7.1/§9.3：登记 `grain bench --corpus <dir>` 只读真实语料模式、真实 daemon 进程测量口径（50k 稳态 RSS/CLI 热态/startup ready/commit p95）、报告 provenance 字段；同步 bench 输出 schema“只增字段”。验证：`openspec validate p0-closeout` 通过，且 git diff 中架构文档改动先于代码（记录 `git diff --name-only` 顺序）；文档中“原型数字不得作设计 schema 验收”表述保留。
- [x] 1.2 更新 `docs/architecture.md` §4.3/§7.3：定义 startup 对账 watchdog（超 `daemon.startTimeoutSeconds` → `degraded`/`ready=false`/`indexReady=false`、写 `E_BUSY`、读用旧代际、doctor 修复动作），并说明与 §4.3 既有启动顺序的衔接。验证：文档 grep 到 watchdog 语义，且与本 change `specs/local-daemon/spec.md` 一致；`openspec validate p0-closeout` 通过。
- [x] 1.3 更新 `docs/architecture.md` §5.11：登记 Linux 目录 fsync 失败稳定 reason `dir_fsync_failed` 及写路径失败语义；明确 Windows 目录 fsync best-effort 与掉电窗口。验证：文档 grep 到 reason 与失败语义，且与本 change `specs/note-store/spec.md` 一致。
- [x] 1.4 更新 `docs/architecture.md` §7.4/§8.4 与 `docs/dual-platform-report.md`：Windows P0 本机 IPC 契约明确为 loopback TCP + `.grain/token` Bearer，AF_UNIX 延后并记录残余风险（同用户本机进程可读 token）；Linux 保持 `0600` AF_UNIX + same-uid。验证：两份文档 grep 一致，`daemon.json.ipcMode` 语义有说明。
- [x] 1.5 核对本 change 是否需要新增/修改附录 A 设置键（如内存优化确需 setting）；若需要先更新附录 A 与 `config.rs` 键表并跑 `cargo test -p grain-core config::`；若不需要在任务中记录“无需新增设置键”。验证：`cargo test -p grain-core config::setting_keys` 通过（或文档记录 N/A）。

## 2. Bench 与真实语料测量

- [x] 2.1 实现 `grain bench --corpus <dir>` 只读模式与 provenance（core+CLI）：读取用户语料构建设计 schema 测量，不复制/不修改语料、不记录正文/绝对路径；缺失/不可读/非目录在测量前返回 `E_INVALID`。验证：`cargo test -p grain-core bench::` 与 `cargo test -p grain-cli` 新用例通过；手工对临时语料目录跑 `grain bench --corpus <tmp> --json`，断言语料文件 mtime/哈希不变且报告含 corpus 文档数/字节数。
- [x] 2.2 Windows：实现/扩展 `preflight/p0-bench` 真实 daemon 进程测量 harness（50k 稳态 RSS、CLI 热态中位、startup→ready、index commit p95），结果写 `preflight/results/p0-closeout/rss/windows-*.json`（含进程边界、采样方法、3 次中位或原始样本）。验证：`pwsh -File preflight/p0-bench/measure-daemon-windows.ps1` 复跑成功，JSON 字段完整，daemon 停止后无残留进程。
- [x] 2.3 Linux ext4：同一 harness bash 版本，数据目录/仓库在 ext4（非 `/mnt/*`），结果写 `preflight/results/p0-closeout/rss/linux-*.json`。验证：`bash preflight/p0-bench/measure-daemon-linux.sh` 复跑成功且 JSON 字段完整。
- [x] 2.4 合成语料 50k 双平台 bench 3 次中位（设计 schema）：Windows 与 Linux 各 `grain bench --docs 50000` 3 次，保存原始 JSON 与中位汇总；对照 §9.1 insert/p50/p95/indexTotalRatio/segments。验证：汇总表由脚本生成，数值带证据文件路径；超目标项标 ❌ 而非通过。
- [ ] 2.5 真实语料测量：由 operator 提供 `--corpus` 路径（不提交、不复制），Windows 与 Linux 各跑至少 1 次真实语料，记录语料规模/条件/指标，并与合成语料对比解释差异。验证：报告含 corpus provenance 与 p50/p95；若当前没有真实语料，任务保持未勾选，并在验收报告写“未验证（无真实语料）”。
- [x] 2.6 更新 `preflight/p0-bench/summarize-bench.py`（或新增 closeout 汇总脚本）生成 `preflight/results/p0-closeout/bench/summary.{json,md}`：区分 bench 进程与 daemon 进程、合成/真实语料、单次/3 次中位，逐项给 ✅/⚠️/❌；不得手改原始 JSON。验证：脚本重跑生成相同结构；summary 中的每个数字都能追溯到原始文件。

## 3. Linux RSS 收尾（预验证已完成，按已验证方案实现）

> 预验证证据：`preflight/results/p0-closeout/prevalidation/rss-feasibility.json`。
> 已实测：默认 glibc arena idle 84.3–86.0 MB；`MALLOC_ARENA_MAX=1/2` 或 main 早期 `mallopt(M_ARENA_MAX,1)` 后 59.4–61.5 MB（4/4 次 ≤80 MB），20 次 CLI 查询 wall 52–58 ms 无可见回退；writer arena 50/24/16 MB 无差异，保留 50 MB。

- [x] 3.1 实现 Linux glibc arena 上限（按 design D2）：`platform::tune_process_allocator()`（`target_os=linux,target_env=gnu` → `mallopt(M_ARENA_MAX,1)`，musl/Windows no-op）；在 `grain` 进程 main 最早期调用；CLI/stdio 的 daemon spawn 路径附带 `MALLOC_ARENA_MAX=1` 作为双保险；`daemon start --foreground` 由 main 覆盖。验证：`cargo test -p grain-core platform::`、`cargo check --workspace`；Linux 上启动 daemon 后 `/proc/<pid>/status` 稳态 RSS 预期 ~60 MB（非 84 MB）；`cargo test --workspace --all-targets` 通过。
- [x] 3.2 Linux ext4 干净 50k 数据复测 daemon 稳态 RSS 与性能回归：用 `preflight/p0-bench/gen-50k.py` 生成、`index rebuild --accept-external` 收编后，重启 daemon 3 次取中位（期望 ≤80 MB，~60 MB）；同时记录 20 次查询 wall、单篇写入延迟，并与预验证/默认 arena 对比；证据写 `preflight/results/p0-closeout/rss/linux-50k-*.json`。验证：3 次均 ≤80 MB；查询/写入无可见回退；Windows 同代码 bench 2k/50k 与 daemon RSS 回归通过（Windows 无 glibc，预期不变）。
- [x] 3.3 量化并处理 8 MiB 合法正文写入内存放大（design D2b）：在 Linux 干净数据上测 1/2/4/8 MiB × 单 token（如 `a` 重复）与多 token（短行/短词）写入后的 VmRSS/VmHWM/RssAnon，定位主要分配来源（预处理 token 向量、Tantivy 文档/positions、MCP/JSON 副本、scan 侧车等）。若为局部低风险缺陷则修复并补回归；否则在验收报告记录实测曲线、复现命令、残余风险与后续建议。验证：测量 JSON + 报告段落；不改 8 MiB 契约、不把该数字计入 idle 稳态达标；修复时 `cargo test -p grain-core` 与 e2e 8 MiB 往返通过。

## 4. 可靠性修复

- [x] 4.1 实现 startup 对账 watchdog（core/daemon，按 1.2 契约）：超过 `daemon.startTimeoutSeconds` 未完成→`degraded`/`ready=false`/`indexReady=false`、业务写 `E_BUSY`、读旧代际、doctor 修复动作；预算内完成行为不变。验证：单测（注入慢/卡住的 reconcile）+ 产品级 e2e（超时→health/E_BUSY，恢复后重启正常）；`cargo test -p grain-server daemon::` 与 `cargo test -p grain --test e2e_acceptance -- --test-threads=1` 相关用例通过。
- [x] 4.2 MCP 零命中 `structuredContent.substringScan`/`indexStale` 来自真实检索结果（core 增加结构化零命中结果，server 直接映射；CLI/IPC 外部 `E_NOT_FOUND`+reason 不变）。验证：测试覆盖 pending/degraded + fallback scanned、skipped、truncated 三种情况；`cargo test -p grain-core search:: engine::read` 与 `cargo test -p grain-server mcp::` 通过；真实 daemon MCP 探针断言字段。
- [x] 4.3 Windows `doctor --fix-acl` 采用替换 DACL 清除显式宽 ACE（platform `reset_private_dacl` + doctor 接入，失败回退 `icacls /reset` 后重设，仍失败 exit 3）。验证：Windows 单测构造显式 Everyone allow ACE / 继承宽 ACL / NULL DACL 后 `--fix-acl` 修复并 `verify_private` 通过；失败路径 exit 3；默认 `doctor check` 只读不变。命令：`cargo test -p grain-core platform:: doctor::`。
- [x] 4.4 Linux rename 后目录 fsync 失败可观察：新增 `dir_fsync_failed` reason 并让 `atomic_write` 返回 `E_IO`；写路径按既有失败语义回滚/保留 intent/degraded，不谎报成功；测试故障注入（仅 test hook）。验证：注入 fsync 失败的单测断言 `E_IO`/reason/无成功报告/恢复收敛；正常路径不回归；`cargo test -p grain-core platform:: engine::write` 通过。
- [x] 4.5 `.gitignore` 幂等补齐：已存在但缺 `.grain/` 时追加，保留用户内容与顺序，不重复；验证单测覆盖缺失/已含/缺项/多行/用户自定义内容保留，`cargo test -p grain-core layout::` 通过。
- [x] 4.6 degraded daemon 产品级 e2e：启动时人为制造索引/对象损坏或注入对账超时，断言 `/health` degraded、`ready=false`、写 `E_BUSY`、读旧状态可用、doctor 给修复命令；恢复后正常。验证：`cargo test -p grain --test e2e_acceptance degraded -- --test-threads=1` 通过并保存证据到 `preflight/results/p0-closeout/e2e/`。
- [x] 4.7 `preflight/mcp-e2e` 增加产品 daemon 目标模式（`--target-url <url> --token-file <path>`），把现有 HTTP 断言跑在产品 daemon `/mcp` 上（stateless/强制头/旧版本拒绝/无 session/401/tools list+call）；stdio 仍测产品代理子进程。验证：`cargo run --release --manifest-path preflight/mcp-e2e/Cargo.toml -- --target-url ...` 输出 PASS 并用 `preflight/results/p0-closeout/e2e/mcp-product.json` 归档。

## 5. 双平台与 CI 验证

- [x] 5.1 Windows 全量门禁（最终树）：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --all-targets`、产品级 e2e；记录命令与结果到 `preflight/results/p0-closeout/ci/windows.json`。验证：全部 exit 0，失败项如实记录。
- [x] 5.2 Linux ext4 全量门禁（最终树）：同 5.1 + `cargo build --release --locked --target x86_64-unknown-linux-musl`；记录到 `preflight/results/p0-closeout/ci/linux.json`。验证：全部 exit 0；musl 二进制 `--version` 可运行。
- [ ] 5.3 原生 Linux x64（非 WSL2）验证：通过 GitHub Actions `ubuntu-22.04`（或用户提供的原生 Linux 主机）跑 5.2 同口径门禁与 bench/RSS，证据归档；若当前无 remote/机器，任务保持未勾选，记录“环境阻塞（无原生 Linux/remote）”与复跑命令。
- [ ] 5.4 Windows 跨会话/RDP 单实例：新增探针（WTS 枚举 session + 计划任务在第二会话启动 `grain daemon start --foreground`），验证第二会话实例被 `E_LOCKED` 拒绝且 stderr 含持有者 pid；若无第二交互 session，记录环境阻塞并保留脚本。验证：有环境时探针输出 PASS 证据；无环境时报告写明未验证。
- [x] 5.5 本地 CI 矩阵整合：新增 `preflight/ci/run-local-matrix.ps1` 与 `.sh`（fmt/clippy/test/e2e/bench 证据），接入 `preflight/ci/*-smoke` 或独立入口；远端 PR 流水线在有 remote 时跑一次并归档证据，无 remote 时记录未验证（`tasks.md` 的 1.4 不勾选）。验证：本地矩阵脚本可复跑并产出 JSON；远端若有则贴 CI 运行结果路径。
- [x] 5.6 Linux 权限错误与 Windows 路径回归：新增 Linux 不可写数据目录/敏感路径的 CLI e2e（`E_IO`、非 panic、不创建用户骨架）与 Windows 非 ASCII/长路径回归用例。验证：`cargo test -p grain --test e2e_acceptance`（含新用例，串行）通过；Linux 用例在 WSL/ext4 运行。
- [x] 5.7 更新 `.github/workflows/ci.yml`（新的门禁/bench 证据 job），并本地校验 YAML 可解析、job 命令与 5.5 一致。验证：`python -c "import yaml..."` 解析通过（或等价），job 命令与本地矩阵一致。

## 6. 证据汇总与验收报告

- [x] 6.1 更新 `docs/p0-acceptance-report.md`：逐项处理 `p0-foundation` 保留的 1.4/2.6/5.7/6.6/7.9/8.10，能关闭的给命令/结果/证据路径，不能关闭的标 ⚠️ 环境阻塞/未验证；新增真实语料、daemon 进程 RSS、startup-ready/CLI 热态、原生 Linux、跨会话结论；所有数字标注证据等级。验证：报告内命令可执行、链接可解析；不把未验证写成已验证。
- [x] 6.2 更新 `docs/dual-platform-report.md`：Windows IPC=loopback+Bearer（AF_UNIX 延后）、原生 Linux/WSL2 差异、跨会话结论与残余风险；与 `docs/architecture.md` 一致。验证：两文档 grep/表述一致，`docs/README.md` 索引无失效链接。
- [x] 6.3 生成 `preflight/results/p0-closeout/README.md` 证据索引（bench/rss/ci/e2e 文件与复跑命令），并在 `docs/README.md` 或 `preflight/README.md` 登记（如新增目录）。验证：索引中每个路径存在，复跑命令可执行。
- [x] 6.4 最终门禁：双平台 `cargo fmt/clippy/test`、产品级 e2e、bench/RSS 复跑全部通过；对仍超 §9.1 的项保留 ❌/⚠️ 与校准评审材料。验证：把最终结果写入 6.1 报告；只有全部通过且未闭环项已如实记录，才可标记本 change 的 P0 收尾完成。
- [x] 6.5 检查并更新本 change 的 `tasks.md` 勾选状态：仅对真实运行证据的条目打勾，未验证/环境阻塞项保持未勾选并注明原因。验证：`openspec status --change p0-closeout` 与报告一致；无“代码已改=完成”的勾选。

## Workflow follow-up

- 本 proposal/specs/design/tasks 经用户评审后再进入 apply；apply 阶段不扩大到 P1–P4。
- 归档前复核 `docs/p0-acceptance-report.md` 的未闭环项仍如实保留；归档后更新 `docs/README.md` 索引（如新增文档）并确认生成证据路径/数字仍可追溯。
- 若 §9.1 校准评审结论需要调整目标，单独记录评审决定，不在本 change 静默修改预算。
