# Tasks

## 1. 契约与证据口径（先改文档，再改代码）

- [x] 1.1 更新 `docs/architecture.md` §9.1/§9.1.1/§9.3：登记最终树的冷重建严格口径（冷进程、独立临时目录、3 次中位）、2k/10k/50k 三档要求、daemon 内部 commit p95 口径，以及 8 MiB actual-threshold 校准的决策规则（仍按四项条件）。验证：`grep` 到 `cold rebuild`/`commit p95`/`actual threshold` 关键词；`openspec validate p0-final-closure --strict` 通过。
- [x] 1.2 更新 `docs/p0-acceptance-report.md` 的章节骨架：新增“最终树证据”“CI 原生 Linux”“仍延期/已知偏差”小节，明确 24 h soak 延期到 P4、Linux 二进制尺寸为信息性偏差、私有语料仅公开语料替代。验证：报告 grep 到 `deferred to P4`/`not measured`/`blocked` 措辞，未把未验证写成通过。
- [x] 1.3 在 `preflight/results/p0-final-closure/README.md` 建立证据索引（目录、文件、进程/语料边界、复跑命令），并登记到 `docs/README.md` 与 `preflight/README.md`。验证：索引中每个路径存在，链接可解析。

## 2. 代码：流式预处理与 commit 计时

- [x] 2.1 把 `search::preprocess_text` 改为流式输出（直接向一个 `String` 追加 token，不再 `Vec<String>` + `join`；查询侧 `preprocess` 保持不变），补等价性测试：CJK bigram、标识符拆分、NFKC、空白折叠、emoji/标点、空输入。验证：`cargo test -p grain-core search::` 通过；新旧实现对同一输入输出逐字节相等。
- [x] 2.2 在 `IndexManager::commit_and_reload` 内记录 commit+reload 耗时，在 `sync_index_after_commit` 成功后通过 `Engine::emit_log_line` 输出 `index.commit.timing` 结构化事件（只含 `commitMs`/`docs`，不含路径/正文）；失败不输出成功事件。补单测/事件格式测试。验证：`cargo test -p grain-core index:: engine::write`、`cargo test -p grain-server daemon::` 通过；手工写入后 `daemon.log` 含该事件且无敏感字段。
- [x] 2.3 修复 `.github/workflows/ci.yml` 的 Rust toolchain action（`dtolnay/rust-toolchain@master` + `toolchain: 1.100.1`），补 `workflow_dispatch`、`contents: write` 与 `ci-evidence` 分支发布步骤；保持 Linux 数据目录在 ext4、不引入 `/mnt/*`。验证：`python -c "import yaml..."` 解析通过；本地 YAML/命令一致性检查通过。

## 3. 8 MiB 写路径内存（先优化，后校准）

- [x] 3.1 pre-change 基线使用 `p0-residual-hardening` 同 REP/同 harness 的既有证据（Linux 414.05/358.29 MB、Windows 406.32/20.67 MB），并保存改动前二进制 sha256 `7e9fd005…`；本轮重跑全曲线的首跑因数据目录 ACL/启动失败而丢弃，未写入正式证据。验证：证据路径与二进制 sha256 记录在 `docs/p0-acceptance-report.md` §10.1；pre-change 只作对照，不作为最终判定。
- [x] 3.2 用带流式预处理的最终二进制在同一 REP/harness 上复测，写 `*-final.json`；对照 256 MB 峰值 / 128 MB settled 与 pre-change，判定是否达标。验证：每个 case 写入成功、内容校验通过、峰值/回落分开记录；未达标如实写 `not passing`。
- [x] 3.3 达标则保持 expected 并更新报告为 ✅；未达标则按 §9.1.1 写 actual-threshold 校准评审（两种独立优化、根因/曲线、同机 A/B 无其它指标回退、评审结论），把 actual 值绑定 REP 并同步 `docs/architecture.md` §9.1 与验收报告。验证：报告含 `expected`/`actual` 判定与证据路径；8 MiB 契约未改；未评审通过则保持 ❌。
- [x] 3.4 跑 §9.1 回归：50k bench 的 RSS/查询/insert/index 比与 pre-change 同口径对照，确认流式预处理没有把其它指标推过门槛。验证：`cargo test -p grain-core bench::`、`grain bench --docs 50000` 通过；报告含 before/after 与判定。

## 4. 最终树 bench：严格冷重建、2k/10k/50k、commit p95

- [x] 4.1 新增 `preflight/p0-bench/measure-cold-rebuild.{ps1,sh}`：冷进程、独立临时数据目录、50k 合成笔记、`grain index rebuild --accept-external`；Linux/WSL2 ext4 跑通 3 轮（median 19.56 s）；Windows 50k 端到端在 300 s CLI 等待内未完成（startup reconciliation 扫描），写 `partial` 证据并记录为运维风险，不伪造 3 轮。验证：脚本与原始样本写入 `preflight/results/p0-final-closure/rebuild/`；端到端观察明确标注“不等于 §9.1 bench 预算”。
- [x] 4.2 在最终 release 二进制上跑 2k/10k/50k `grain bench`，每档 3 次（Windows + WSL2/ext4），写 `preflight/results/p0-final-closure/bench/`。验证：三档都有证据；50k 与 §9.1 对照；缺失档位显式标 `not measured`，不外推为通过。
- [x] 4.3 扩展 daemon harness：启动带 commit 计时的 daemon，经真实 MCP 写入一批笔记，解析 `index.commit.timing` 事件，计算 p50/p95/样本数，写 `preflight/results/p0-final-closure/commit-p95/`。验证：Windows 与 Linux 各一份；样本不足时标 `insufficient samples`，不用客户端往返冒充。
- [ ] 4.4 更新 `preflight/bench-baselines.json` 的最终树基线条目（REP × 平台 × commit），并跑 `compare-baseline.py` 确认历史/跨 REP 分类正确。验证：脚本自检通过、条目含 host fingerprint/协议/来源；跨 REP 不判 pass/fail。

## 5. 远端 CI、原生 Linux 与跨会话

- [x] 5.1 推送 `main` 到 `origin`（SSH），确认 GitHub Actions `grain-p0-ci` 触发且 4 个 job 不再在 `Set up job` 失败。验证：`gh`/API 或网页确认 run 状态；失败时按日志修复 action 版本/runner 标签。
- [ ] 5.2 `linux-gnu` job 产出 `native-linux.json`（`status=pass`，`isNativeLinux=true`，非 overlay/tmpfs）与 `ci/linux.json`（`status=pass`）；`windows-native` 产出 `ci/windows.json` pass；`closeout-evidence` 通过校验。验证：job 结论与证据一致；失败/blocked 如实记录，不伪造。
- [ ] 5.3 从 `ci-evidence` 分支取回合并证据，归档到 `preflight/results/p0-final-closure/ci/github-actions/`，并写 `ci/README.md` 说明 run id、commit、job 结论、复跑命令。验证：本地文件与 run id 对应；`native-linux.json` 的 `isNativeLinux=true` 且 `matrixStatus=pass`。
- [x] 5.4 复跑 `preflight/platform/windows-cross-session-probe.ps1`：有第二交互 session 则验证 `E_LOCKED` + holder pid；没有则写 `status=blocked` 证据并保留复跑命令。验证：输出 JSON 的 `status` 与报告一致；不把 blocked 写成 pass。

## 6. 延期与已知偏差（显式记录）

- [x] 6.1 在 `docs/p0-acceptance-report.md` 与 `docs/architecture.md` §11.1 记录 24 h soak 延期到 P4 的理由（不属 §13 P0 退出标准）与复跑入口；不标“已测”。验证：grep 到 `deferred to P4`/`not measured`。
- [x] 6.2 记录 Linux gnu release 17.75 MiB > 14 MB expected 的已知偏差（信息性、未修复）与 Windows 16.87 MiB ✅，不静默改标；在报告中给出证据路径。验证：报告数字与 `section91` 证据一致。
- [x] 6.3 记录 operator 私有语料未测、仅公开语料替代的边界；保留“不代表用户私有语料/所有用户”的措辞。验证：报告与 corpus manifest 表述一致，无伪造 operator 证据。

## 7. 文档同步与验收报告

- [x] 7.1 更新 `README.md`、`docs/00-overview.md`、`openspec/config.yaml` 的当前状态：改为“P0 实现 + 最终收口已完成/仍保留 blocked 与延期项”，删除“尚无产品代码/下一步进入 P0 实现”。验证：三处 grep 不再出现旧表述；链接可解析。
- [x] 7.2 更新 `docs/dual-platform-report.md` 与 `docs/README.md`：登记最终树证据、原生 Linux CI 结论、8 MiB 校准/优化结果、跨会话 blocked、24 h soak 延期。验证：文档与报告数字一致；索引无失效链接。
- [x] 7.3 生成 `preflight/results/p0-final-closure/summary.{json,md}`（脚本从原始证据重算，不手改），逐项标 ✅/❌/⚠️/not measured。验证：重新运行汇总脚本结构稳定；每个数字有来源路径。

## 8. 集成验收与归档

- [x] 8.1 双平台最终门禁：Windows 原生 fmt/clippy/test 与 e2e 19/19、Linux/WSL2 ext4 fmt/clippy/test 与 e2e 19/19 均通过；release 构建与 bench 证据已产出；CI 证据见 5.2/5.3。验证：Windows `cargo test --workspace --all-targets` 全绿、Linux 同命令全绿、双平台 e2e 19/19；失败项如实记录（Windows 50k 冷重建超时另列）。
- [ ] 8.2 对 `note-store`、`search-index` 两个 delta 做独立 verify（每 spec 修复循环 ≤3 轮），verdict 写 `preflight/results/p0-final-closure/verify/`。验证：0 CRITICAL；任一 3 轮不达归档标准则停止并报告。
- [ ] 8.3 `openspec validate p0-final-closure --strict`、`openspec archive p0-final-closure`、`git commit`；确认工作树干净、归档目录存在、提交含代码+文档+证据。验证：`git log`/`git status`/`openspec list` 与提交摘要一致。
- [ ] 8.4 通过 SSH 推送 `main` 到 `origin`，确认远端 HEAD 与提交一致；不推送 `ci-evidence` 之外的临时分支。验证：`git ls-remote origin main` 与本地 HEAD 相同。

## Workflow follow-up

- 归档后复查 `openspec/specs/{note-store,search-index}/spec.md` 已吸收 delta。
- 最终提交后向用户报告 actual/expected 门槛、仍 blocked/延期的项、证据路径与复跑命令。
