# Proposal

## Why

`p0-residual-hardening` 归档后，里程碑 0（P0）仍不能宣布完成，证据与流程上还有五类缺口：

1. **§9.1 唯一未达标的硬指标**：合法 8 MiB worst-token 正文写路径峰值 Linux **414.05 MB** / settled **358.29 MB**（暂定 256/128），Windows 近似峰值 **406.32 MB**；`not passing pending calibration review`，actual threshold 未认定。
2. **原生 Linux 与 Windows 跨会话仍是 `blocked`**：本机只有 WSL2（`isNativeLinux=false`）和 1 个交互 WTS session；WSL2 不能替代原生 Linux 证据。
3. **远端 CI 从未真正跑通**：仓库刚接入 GitHub（`sorbte/grain`，默认分支 `main`），首次 push 的 4 个 job 全部在 `Set up job` 失败，原因是 `.github/workflows/ci.yml` 使用了不存在的 action 版本 `dtolnay/rust-toolchain@1.100.1`；任务 1.4（p0-foundation）因此保持未勾选。
4. **部分测量口径还没落到最终树**：§9.1 的严格冷重建（冷进程、独立临时目录、3 次中位）只有 `grain bench` 的 `insertMs` 代理；2k/10k 档没有在收尾后的冻结树重测；daemon 的 commit p95 只有 MCP 客户端往返代理，Linux 未测；24 h soak 未测。
5. **状态文档过时**：`README.md`、`docs/00-overview.md`、`openspec/config.yaml` 仍写“尚无产品代码 / 下一步进入 P0 实现”，与已提交的 P0 实现和三轮收尾证据矛盾。

本 change 用一个最终收口范围把这些缺口一次性处理掉：能实测的补实测，能通过远端 CI 闭环的闭环，不能在本机闭环的保留诚实 `blocked`，并更新设计/验收文档。不新增产品功能。

## What Changes

- **8 MiB 写路径内存（先优化，后校准）**
  - 先做一个**行为不变**的低风险优化：把 `preprocess_text` 从“先构造 `Vec<String>` 再 join”改为流式写入一个输出 `String`，去掉 `flatten_tokens` 对每个 token 的第二次克隆；补等价性测试（CJK bigram、标识符拆分、NFKC、空白折叠）。
  - 在同一 harness/REP 上重测 1/2/4/8 MiB × 单/多 token；若 worst-token 峰值 ≤256 MB 且 settled ≤128 MB，保持 expected 并记为通过。
  - 若仍超：按 `docs/architecture.md` §9.1.1 四项条件产出**显式 actual-threshold 校准评审**（两种独立优化、根因/曲线证据、同机 A/B 无其它指标回退、报告评审结论），把 actual threshold 绑定到声明 REP 并同步 §9.1 与验收报告；**不改 8 MiB 上限、控制字符规则、错误码或传输契约**。
- **最终树测量补齐**
  - 严格冷重建：冷进程、独立临时目录、`grain index rebuild --accept-external` 3 次中位，Windows 与 WSL2/ext4 各一组。
  - 2k/10k/50k 设计 schema bench 在最终 release 二进制上重测（每档 3 次），与 §9.1 对照。
  - daemon 内部 `index.commit` 结构化计时事件 + harness 解析，产出真实 commit p95（不再用 MCP 客户端往返代替）。
- **远端 CI 与原生 Linux**
  - 修正 workflow 的 Rust toolchain action（`dtolnay/rust-toolchain@master` + `toolchain: 1.100.1`），补 `workflow_dispatch` 与证据发布路径。
  - 推送后在 GitHub Actions `ubuntu-22.04` 上跑完整矩阵与 `native-linux-verify.sh --use-existing-matrix`，把 `native-linux.json` / `ci/linux.json` 证据取回并归档；远端 push 流水线由此闭环。
  - Windows 跨会话探针复跑；没有第二交互 session 时继续写 `blocked` 证据，不伪造 pass。
- **明确处置而非假装完成**
  - 24 h soak：按 §13 不属于 P0 退出标准，显式延期到 P4，并在报告/架构记录理由与复跑入口；本 change 不宣称 24 h 已测。
  - Linux gnu 二进制 17.75 MiB > 14 MB expected：记录为已知信息性偏差，不在本 change 做尺寸优化，也不静默改标。
  - operator 私有真实语料：继续以公开语料替代并保留“不代表用户私有语料”的措辞；不伪造私有语料。
- **文档同步**：更新 `README.md`、`docs/00-overview.md`、`openspec/config.yaml` 的当前状态；更新 `docs/architecture.md` §9.1/§9.3、`docs/p0-acceptance-report.md`、`preflight/results/` 新证据索引与 `docs/README.md`。

**不属于本 change / 不做**：P1–P4 功能、GUI/云/向量/多人、8 MiB 以外的新限额、MCP/CLI/IPC 错误码与数据格式变更、24 h soak 实跑、二进制尺寸专项优化。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `note-store`: 「Large-body write resource budget」要求补充 actual-threshold 校准的 REP 绑定与记录条件：当两种独立优化后仍超暂定预算时，必须走 §9.1.1 四项条件的显式校准评审，并在架构与验收报告同步；8 MiB 契约不变。
- `search-index`: 「Design-schema benchmark」与「Real-corpus and daemon-process benchmark measurements」要求补充最终树证据口径：严格冷重建 3 次中位、2k/10k/50k 三档、daemon 内部 commit p95（不得用客户端往返代理冒充）。

## Impact

- **契约/文档**：`docs/architecture.md` §9.1/§9.1.1/§9.3、`docs/p0-acceptance-report.md`、`docs/dual-platform-report.md`、`docs/README.md`、`README.md`、`docs/00-overview.md`、`openspec/config.yaml`。不改变 CLI/MCP/IPC 错误码、退出码、数据格式或安全边界。
- **代码**：`crates/grain-core/src/search/mod.rs`（流式 `preprocess_text`）、`crates/grain-core/src/index/mod.rs`（commit 计时事件）、必要的 harness/测试；不触碰写路径语义、单写者、intent、权威库或密钥。
- **测量/证据**：新增 `preflight/results/p0-final-closure/`（strict-rebuild、bench 2k/10k/50k、commit-p95、8 MiB memory、native-linux/ci）；脚本在 `preflight/p0-bench/`、`preflight/platform/`、`preflight/ci/`；不手改历史 `p0-residual-hardening` 证据。
- **CI**：`.github/workflows/ci.yml` 修复 toolchain action；GitHub Actions `ubuntu-22.04` 产原生 Linux 证据；Windows 跨会话探针保持 blocked 语义。
- **双平台**：Windows 11 x64 与 Linux x64（WSL2/ext4 本地 + GitHub 原生 Linux CI）；涉及内存的测量口径保持 Linux `VmHWM/VmRSS` 与 Windows `WorkingSet64` 分开、不 1:1 比较。
- **架构不变量**：Markdown 唯一事实源、单 daemon/单 writer、intent 恢复、索引/侧车可重建、密钥不落地、MCP 2026-07-28 stateless、错误码/限额稳定，均不变。本 change 只改测量、证据、CI 与文档，外加一个行为等价的预处理内存优化。
- **可验证方式**：映射 `docs/architecture.md` §11.2 验收 24（8 MiB 往返/内存口径）与 27（§9.1 设计 schema 复测），以及 §13 P0 退出标准；双平台门禁按 §11.1 执行。未验证/环境阻塞项在验收报告中保持 ❌/⚠️，不标通过。
