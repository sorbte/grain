# Design

## Context

见 `proposal.md` 的 Why。当前事实源与约束：

- `docs/architecture.md` §9.1/§9.1.1 已定义 expected/actual threshold、REP 绑定与四项改标条件；§9.3 定义 startup 内部计时、daemon 与 bench 进程边界、8 MiB 内存的 VmHWM/VmRSS 与 WorkingSet64 分离口径。
- 8 MiB 内存的最近一次测量（`p0-residual-hardening`）只做了两项优化（整串 NFKC、写路径 body 借/移），尚未做流式 token 输出；`preprocess_text` 仍走 `Vec<String>` + `join`，`flatten_tokens` 对每个 token 再克隆一次。
- `grain bench` 已支持 2k/10k/50k 与 `--corpus`；但收尾后只重测了 50k，严格冷重建只用进程内 `insertMs` 代理。
- `.github/workflows/ci.yml` 的 `dtolnay/rust-toolchain@1.100.1` 无法解析，远端 job 在 Set up job 阶段全部失败；仓库 `sorbte/grain` 为公开仓库、默认分支 `main`、当前无远端提交。
- `native-linux-verify.sh` 已实现 `blocked`/`pass` 语义；`windows-cross-session-probe.ps1` 需要第二交互会话。
- 24 h soak 不在 §13 的 P0 退出标准内；`p0-residual-hardening` 的 design 已明确“不把 24h soak 拉回来”。

## Goals / Non-Goals

**Goals:**

- 用一次可复核的最终测量回答 8 MiB 写路径内存：先做行为等价的流式预处理优化，再按 §9.1.1 决定 expected 还是 actual threshold。
- 补齐最终树的严格冷重建、2k/10k/50k 三档与 daemon 内部 commit p95 证据。
- 修复远端 CI 并在 GitHub 原生 Linux runner 上产出 `native-linux.json`/`ci/linux.json` pass 证据；保留 Windows 跨会话的诚实 blocked。
- 把 24 h soak、Linux 二进制尺寸、私有语料等不能在本轮闭环的项显式记录/延期，而不是静默标完成。
- 同步过时的状态文档，使 README/概览/config 与 P0 实际状态一致。

**Non-Goals:**

- 不改变 8 MiB 大小、控制字符、错误码、MCP/IPC/CLI 契约。
- 不实现 P1–P4 功能，不做 GUI/云/向量/多人。
- 不做 24 h soak 实跑，不做 Linux 二进制尺寸专项优化（只记录已知偏差）。
- 不重写历史 `p0-residual-hardening` 证据；新证据放独立目录。

## Decisions

### D1. 8 MiB 内存：流式 token 输出 + 校准门

`preprocess_text` 改为直接向输出 `String` 追加 token（token 之间一个空格），不再构造 `Vec<String>` 后再 `join`。查询侧仍需 `Vec<String>`/`Run` 结构，保持不变；只优化索引写入路径使用的 `preprocess_text`。实现上复用一个小的输出累加器，逐 segment/run 发射 token，避免 `flatten_tokens` 的第二次克隆。语义必须与现有 `preprocess(...).join(" ")` 完全一致（CJK bigram、标识符拆分、NFKC、空白折叠、大小写）。

测量顺序：

1. 先跑一次 pre-change 基线（现有 release 二进制或改动前构建），记录 1/2/4/8 MiB × 单/多 token；
2. 改后同 harness/REP 复测；
3. 若 worst-token 峰值 ≤256 MB 且 settled ≤128 MB：expected 达标，不校准；
4. 若仍超：按 §9.1.1 四项条件写 actual-threshold 校准评审；actual 值取同 REP 多次测量的上界（建议峰值按 64 MB 粒度向上取整，settled 按 64 MB 粒度向上取整），并同步 §9.1、验收报告与 note-store delta 的校准记录。绝不改 8 MiB 契约。

替代方案：直接改 Tantivy schema/索引策略来降低 postings 内存——超出本 change，且会动索引格式/重建兼容，否决。

### D2. 最终树 bench：严格冷重建 + 2k/10k/50k

新增 `preflight/p0-bench/measure-cold-rebuild.{ps1,sh}`（或等价脚本）：准备独立临时数据目录与 50k 合成笔记，停 daemon，删除/移走索引代际，冷进程执行 `grain index rebuild --accept-external`，记录 wall time、进程 RSS、REP、binary sha、数据目录文件系统；每平台 3 次，取中位并保留原始样本。

2k/10k/50k 使用现有 `grain bench --docs <n>`，在最终 release 二进制上每档 3 次；证据写 `preflight/results/p0-final-closure/bench/`。50k 同时作为回归对照，确认 §9.1 的 RSS/查询/insert/index 比没有回退。

冷重建与 `grain bench insertMs` 明确分开报告：前者是 §9.1「索引重建」的严格口径，后者只是进程内代理。

### D3. Daemon 内部 commit p95

在 `IndexManager::commit_and_reload` 内用单调时钟测量 `writer.commit()` + `reader.reload()` 的耗时，写入一个进程内 AtomicU64（毫秒，f64 可用 u64 微秒/纳秒）；`sync_index_after_commit` 成功后通过 `Engine::emit_log_line` 输出一行结构化事件，例如：

```
index.commit.timing {"commitMs":1.234,"docs":1}
```

事件只含耗时与文档数，不含路径/正文/token；由 `daemon.log` 的现有轮转/脱敏承接。harness 在批量写入后解析最后 N 条事件，计算 p50/p95 与样本数，写 `commit-p95-*.json`。若 `commit_and_reload` 失败，不输出成功事件。

替代方案：用 MCP `kb_store` 往返时间作 commit p95——现有做法，包含 HTTP/JSON/writer 排队，已证明会高估且不是内部指标，否决。

### D4. CI：修 action + 证据回传分支

- 将 `dtolnay/rust-toolchain@1.100.1` 改为 `dtolnay/rust-toolchain@master` + `with: toolchain: 1.100.1`（两处：build 与 musl job），保留 `components: rustfmt, clippy`。
- `linux-gnu` job 继续先跑 `run-local-matrix.sh` 再跑 `native-linux-verify.sh --use-existing-matrix`；`native-linux.json` 的 `status=pass` 只有在 runner 是非 WSL2 且文件系统通过检查时才会产生（脚本现有语义，不改）。
- 证据回传：`closeout-evidence` job 下载 artifacts 后，把合并后的证据复制到 `preflight/results/p0-final-closure/ci/github-actions/`，用 `GITHUB_TOKEN` 提交并推送到 `ci-evidence` 分支（`permissions: contents: write`）。该分支不在 `on.push.branches` 列表内，不会触发递归 CI。本地通过 SSH fetch 该分支后取回证据。
- `windows-2025` 若 runner 不可用，回退 `windows-latest`；以实际 job 日志为准，不伪造。

### D5. 不能闭环项的处置

- Windows 跨会话：本机只有 1 个交互 session，保持 `blocked` 证据；脚本和复跑命令保留，等有 RDP/第二会话时补 pass。
- 24 h soak：按 §13 不属于 P0 退出标准，延期至 P4；在验收报告和 §11.1 的备注中写明，不标“已测”。
- Linux gnu 二进制 17.75 MiB > 14 MB：记录为已知信息性偏差，本 change 不做尺寸优化，也不改 expected 数字；后续 P4/发布专项处理。
- operator 私有语料：继续用公开语料替代，保留“不代表用户私有语料”措辞；不伪造 operator 证据。

### D6. 文档同步

更新 `README.md` 的“当前状态”、`docs/00-overview.md` §4、`openspec/config.yaml` 的当前状态段（去掉“尚无产品代码”），并把本 change 的证据目录登记到 `docs/README.md` 与 `preflight/results/p0-final-closure/README.md`。`docs/architecture.md` 的 §9.1/§9.3 只在本轮测量完成后按实际结果更新，不提前写“预计”。

## Risks / Trade-offs

- [流式预处理可能收益不足，仍超 256 MB] → 保留 pre-change 原始样本与同机 A/B；按 D1 校准门走 actual-threshold 评审，不静默改标。
- [校准评审可能不被接受] → 报告中保持 `not passing`，不把里程碑 0 说成完全通过；用户可要求继续优化而不是改标。
- [优化改变 token 顺序/边界] → 增加与旧 `preprocess(...).join(" ")` 的差分测试（CJK、标识符、NFKC、空白、emoji/控制字符输入），并跑检索 e2e 回归。
- [commit 计时事件被日志轮转截断] → harness 每批写入后立即读取；样本数不足时报告 `insufficient samples`，不推算 p95。
- [GitHub Actions 网络/runner 不可用] → 重试；仍失败则保留 blocked/失败证据，native Linux 不标通过。
- [CI 推送 `ci-evidence` 分支失败] → 不阻塞主门禁；本地保留复跑命令，报告中说明证据未取回。
- [CI 的 `ci-evidence` 分支含 runner 主机信息] → 只包含已有证据 JSON/日志，无 token/正文；公开仓库可接受。
- [公开仓库首次 push 暴露历史证据] → 已验证 528 个 tracked 文件无密钥模式、无 `.grain/token`、无 `.env`/私钥；推送前再跑一次扫描。
- [24 h soak 延期被误读为已完成] → 在所有状态表显式写 `deferred to P4` 或 `not measured`，不使用“通过”。

## Migration Plan

1. 先改 `docs/architecture.md` §9.1/§9.3 的阈值/测量口径（若校准）与 `docs/p0-acceptance-report.md` 的章节结构；
2. 再改代码（流式预处理、commit 计时）与测试；
3. 跑本地 Windows/WSL2 门禁与最终树测量；
4. 推送到 GitHub，修复并重跑 CI，取回原生 Linux 证据；
5. 更新报告/索引/README/config；
6. `openspec validate --strict` → 独立 verify → archive → commit → push。
   回滚：代码改动均可独立 revert；新增证据目录不覆盖历史证据；actual-threshold 若未获评审通过则保持原 expected 与 `not passing`。

## Open Questions

- 无阻塞性未知；actual threshold 的最终数值由 D1 的测量结果决定，不在设计阶段预设。
