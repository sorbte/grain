# Tasks

## 1. 契约与政策（先改文档，再改代码）

- [x] 1.1 更新 `docs/architecture.md` §9.1/§9.3：登记 expected vs actual threshold 定义与改标条件、Reference Environment Profile（REP：actual threshold 绑定参考环境档位、跨 profile 仅信息性、换机先归类/重建 baseline）、性能优先级（正确性 > 查询 > 交互 > 稳态内存 > 大输入峰值 > 存储 > 后台吞吐）、startup 预算统一为 daemon 内部时间、A/B 与历史基线复用规则、合法 8 MiB 正文峰值内存预算行。验证：文档 grep 到 expected/actual/threshold、internal startup、large-body 关键词；`openspec validate p0-residual-hardening --strict` 通过。
- [x] 1.2 更新 `docs/architecture.md` §7.1/§9.3 与 `docs/dual-platform-report.md`：`grain bench --corpus` 的 provenance 增加 public/operator 来源类别与 license/source 说明（只增字段），明确 AI 收集公开文本可作为非合成语料、不宣称代表所有用户。验证：两份文档 grep 一致，bench JSON 字段说明不删除既有字段。
- [x] 1.3 更新 `docs/p0-acceptance-report.md` 的残留口径：startup 超预算、8 MiB 内存风险、真实语料/原生 Linux/跨会话改为本 change 的待验收项（尚未完成前保持 ❌/⚠️）。验证：报告与 `docs/architecture.md` §9.1 引用一致，不把未验证写成通过。

## 2. 测量基础设施（startup 内部计时 / harness / 基线）

- [x] 2.1 在 daemon 启动路径增加结构化 `startup.timing` INFO 事件（单调时钟；字段 `startupMs`、`phases[{name,ms}]`，不含路径/token/正文），Windows/Linux 共用；补单测（事件字段、ready 前输出、阶段单调）。验证：`cargo test -p grain-server daemon::` 通过；手工启动 daemon 后日志含该事件且无敏感字段。
- [x] 2.2 更新 `preflight/p0-bench/measure-daemon-windows.ps1`：startup 从 daemon 内部事件取，CLI 外部时间另记；证据记录平台/核数/binary sha/数据目录类型/并发状况。验证：在 50k 数据上复跑，JSON 含 internal/external startup 与 provenance，daemon 停止无残留。
- [x] 2.3 新增并入库 `preflight/p0-bench/measure-daemon-linux.sh`（真实 daemon 50k：内部 startup、稳态 RSS、CLI 热态、查询/写入、provenance），复用 2.1 事件。验证：`bash preflight/p0-bench/measure-daemon-linux.sh --data-dir <tmp> --exe <bin> --out <json>` 在 WSL2/ext4 复跑成功，JSON 字段完整、无 `/mnt/*` 数据目录。
- [x] 2.4 新增基线登记/比较脚本（`preflight/p0-bench/compare-baseline.py` + `preflight/bench-baselines.json` 或等价）：按 REP × 平台 × commit 记录主机指纹/协议/样本来源；有同 REP 可比历史只比历史，缺失/条件变化才要求 A/B；跨 REP 只输出信息性差异。验证：脚本自检通过；对当前 50k 证据跑一次，输出“可复用/需补测/跨 REP 信息性”分类。
- [x] 2.5 定义参考环境 profile（REP）清单与 host fingerprint 采集：Windows 开发参考、Linux CI 参考（ubuntu-22.04 固定 runner 或自托管）、WSL2 仅开发参考；脚本采集 OS/CPU/内存/磁盘/文件系统/电源/AV/runner 条件。验证：`preflight/p0-bench/collect-host-profile.ps1` 与 `.sh` 可运行并输出 JSON；验收报告能引用 REP id。

## 3. Startup 预算收尾

- [x] 3.1 采集 50k warm-start 内部基线（Windows 与 Linux/WSL2 ext4 各 3–5 次，记录原始样本与 host fingerprint），写 `preflight/results/p0-residual-hardening/startup/baseline.json`。验证：JSON 含 internal/external、平台、二进制 sha、样本；中位与原始值可复核。
- [x] 3.2 Profile 启动分段（lock/token/authority+engine/recovery/listen/daemon.json/ready），定位主要耗时与 Windows AV/冷启动差异；写 `startup/profile.md`。验证：每阶段有 ms 数据与测量条件，结论能映射到候选优化。
- [x] 3.3 实施低风险启动优化（按 profile；候选：减少 daemon.json 重复 fsync/写、避免重复打开/初始化、延后非必需工作；不改写路径语义），补必要测试。验证：`cargo test --workspace --all-targets` 通过；行为/e2e 不回归。
- [x] 3.4 用同一口径复测全部 §9.1 指标（RSS/查询/重建/CLI/startup/index 比）：有历史基线则比较历史，只有缺失/条件变化项才同机 A/B；任一项越过门槛/明显回归则回退对应优化并记录。验证：证据 JSON/表格含 before/after 来源与判定；无静默回退。
- [x] 3.5 门槛决策：若 startup 达 ≤300ms 则更新报告为 ✅；若未达且 3.3/3.4 已证明接近极限，按 design D2 产出 actual-threshold 评审材料（期望值、实测、尝试、A/B、影响）并更新 `docs/architecture.md` §9.1 与验收报告，保持 ❌ 直到评审完成。验证：报告/架构正式记录 expected 或 actual 门槛，未静默放宽。

## 4. 8 MiB 正文内存加固

- [x] 4.1 预验证归因：在临时分支/scratch 上分别验证“整串 NFKC”与“减少 body 全量拷贝”的收益（1/2/4/8 MiB × 单/多 token），据此定基线、选定 provisional 峰值预算（如 ≤256MB）。验证：预验证 JSON/曲线可复核；若候选无收益，记录并改选方案。
- [x] 4.2 实施 `nfkc_collapse_ws` 整串 NFKC（消除逐字符 `String`/`Vec<char>`），并减少写入链不必要 body clone/复制（normalize/render/object/index/scan；MCP 入参到写路径）。补测试：NFKC/大小写/空白折叠语义与旧实现等价（含组合字符）、8 MiB 往返/内容不变。验证：`cargo test -p grain-core search:: engine::write`、`cargo test -p grain --test e2e_acceptance -- --test-threads=1` 相关用例通过。
- [x] 4.3 测量并归档：1/2/4/8 MiB × 单/多 token 大正文写入（Windows 尽力补测、Linux 必测）的 idle/peak/+1s/+5s/重启后 VmRSS/VmHWM，写 `preflight/results/p0-residual-hardening/memory/`；对照 §9.1 large-body 预算，未达则记录 actual-threshold 或后续方案。验证：JSON 由脚本生成、含 provenance；报告明确不并入 idle 稳态预算、8 MiB 契约未改。

## 5. 非合成（公开）语料

- [x] 5.1 新增 `preflight/corpus/fetch-public-corpus.py` 与 manifest（公开 URL/许可/抓取时间/sha256；内容不入库，放临时目录）：收集中英技术文档/博客/新闻混合语料（覆盖长短文），记录文档数/字节/分布。验证：复跑脚本可重建 manifest；`grain bench --corpus <dir>` 可读取且文件 mtime/哈希不变。
- [x] 5.2 `grain bench` corpus provenance 只增字段（`sourceKind: synthetic|public|operator`、`sourceLabel`、`licenseNote`），不记录正文/绝对路径；补测试（synthetic/public/operator、缺字段兼容）。验证：`cargo test -p grain-core bench::`、`cargo test -p grain-cli` 通过。
- [x] 5.3 Windows 与 Linux 各跑一次公开语料 `grain bench --corpus`（同 manifest），归档 `preflight/results/p0-residual-hardening/corpus/`，报告语料分布、p50/p95/重建/体积与和合成语料的差异解释。验证：JSON 含 provenance/license 与指标；未把公开语料冒充用户私有语料。

## 6. 证据可复跑与环境阻塞项

- [x] 6.1 用 2.3 harness 在最终代码上重采 Linux RSS/CLI/startup（安静主机、3–5 次），补齐 platform/kernel/rustc/binary sha/corpus provenance，写 `preflight/results/p0-residual-hardening/rss/`。验证：一条命令可复跑；证据与 Windows harness 口径一致。
- [x] 6.2 处理原生 Linux 与 Windows 跨会话：CI `ubuntu-22.04` job 跑同口径门禁+bench（有 runner 时）；本机无原生 Linux/第二交互 session 时运行 `preflight/platform/native-linux-verify.sh` 与 `windows-cross-session-probe.ps1` 产 `blocked` 证据并写报告与复跑命令。验证：两者均有 pass 或明确 blocked 证据，不再口头未验证。
- [x] 6.3 生成 `preflight/results/p0-residual-hardening/bench/summary.{json,md}`（只读原始证据脚本生成）；区分 bench/daemon、合成/公开语料、expected/actual 门槛；更新 `preflight/results/p0-residual-hardening/README.md` 证据索引。验证：summary 可复跑、每个数字有来源；README 路径可解析。

## 7. 低风险小修

- [x] 7.1 `daemon start/ensure` 在子进程已退出时立即返回可操作错误，不再等满 `startTimeoutSeconds`；补单测/e2e（模拟启动即失败）。验证：失败场景耗时显著下降且错误码/文案不回归。
- [x] 7.2 为 `dir_fsync_failed` 回滚失败分支加故障注入测试（保留 intent + degraded，不谎报成功）。验证：`cargo test -p grain-core engine::write` 通过，Linux 专测可见。
- [x] 7.3 MCP `truncated` 真实检索覆盖：构造能触发 fallback 预算耗尽的查询/测试入口，断言 `structuredContent.substringScan=truncated`。验证：`cargo test -p grain-core search:: engine::read`、`cargo test -p grain-server mcp::` 通过。
- [x] 7.4 在 `preflight/results/p0-closeout/README.md` 增加说明：`prevalidation/rss-feasibility.json` 的 cap=2 为历史中间值，已被 design D2/后续 A/B 的 cap=1 取代（只改说明，不手改生成 JSON）。验证：README 说明与实际实现一致，旧证据文件保持未修改。

## 8. 集成验收与归档（仅跨组检查）

- [x] 8.1 双平台最终门禁：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --all-targets`、e2e（串行）、release/musl build；证据写 `preflight/results/p0-residual-hardening/ci/`。验证：双平台全绿，命令/日志归档。
- [x] 8.2 更新 `docs/p0-acceptance-report.md`、`docs/dual-platform-report.md`：反映 startup expected/actual、8 MiB 峰值预算、公开语料、原生 Linux/跨会话 blocked 或 pass；任务勾选只对真实证据项。验证：报告数字均有证据路径；未验证项保持 ❌/⚠️。
- [x] 8.3 对 `local-daemon`、`note-store`、`search-index` 三个 delta 做独立 verify（每 spec 修复循环 ≤3 轮），verdict 写 `preflight/results/p0-residual-hardening/verify/`。验证：全部 0 CRITICAL；任一 spec 3 轮不达归档标准则停止整个 change 并报告。
- [x] 8.4 `openspec validate p0-residual-hardening --strict`、`openspec archive p0-residual-hardening`、`git commit`；确认工作树干净、归档目录存在、提交含代码+文档+证据。验证：`git log`/`git status`/`openspec list` 与提交摘要一致。

## Workflow follow-up

- 归档后复查 `openspec/specs/{local-daemon,note-store,search-index}/spec.md` 已吸收 delta。
- 最终提交后向用户报告实际门槛/未闭环项/证据路径与复跑命令。
