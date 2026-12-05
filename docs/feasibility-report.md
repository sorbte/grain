# Grain 架构设计：落地可行性评估与评审报告

| 项 | 值 |
|---|---|
| 评估对象 | `architecture.md` v2.1（Rust 实现版 / 评审修订，2026-12-05） |
| 评估日期 | 2026-12-05 |
| 评估范围 | 文档内容审核、外部依赖与平台事实核查、研究实测证据复核、契约一致性审计、整体落地可行性判定 |
| 评估方式 | 静态审计 + 外部事实核查（crates.io / docs.rs / 官方规范 / Microsoft Learn）+ 研究目录证据比对（`E:\M\Rust\grain-research`）+ 文档交叉引用自动检查；**未做端到端实现验证**（本机当时无 Rust 工具链，仓库仅有文档；后续 P0 前置验证见 `docs/preflight-report.md`） |
| 结论 | **总体可落地**：未发现外部依赖/API/平台能力层面的阻塞项；可行性终审的 B1/H1–H8 与一致性终审新增的 P0-12/P1-22~28 都已修入 v2.1。剩余不可验证项集中在"设计 schema 性能/体积"与"rmcp/平台端到端"；P0 前置 Go/No-Go 结果见 `docs/preflight-report.md`，见 §6/§7/§8。 |

---

## 0. 结论摘要

### 0.1 一句话结论

Grain 的架构方向（Rust + Tantivy + SQLite 权威库 + 单写者 daemon + MCP stateless）在选型、平台能力与依赖版本上**站得住**；文档的问题主要集中在"把原型 schema 的实测当成设计 schema 的实测""部分契约互相矛盾"和"边界尺寸自相矛盾"，这些已在 v2.1 修掉。独立终审又发现并修掉了 1 个会让实现 panic 的阻塞（2 字 CJK 构造单 term `PhraseQuery`）与 8 个高风险设计缺口（父目录 fsync、stale WAL、autocrlf、1.5× 预算、6× JSON 转义、启动超时、secrets 灾备、长写锁）。**当前唯一不能按原文档宣称的是"设计 schema 的性能/体积预算已经实测达成"**——它必须按 §7 的 P0 计划复测；在此之前 §9.1 只能算设计约束。

### 0.2 原文档中"不可达到 / 不能承诺"的项（逐条）

| # | 项 | 性质 | v2.1 处理 |
|---|---|---|---|
| 1 | 用**原型 schema**（单 `content` 字段）的 10.93 MB/2.31 s/0.024–0.157 ms 宣称**设计 schema**（3 个 positions 字段 + 8 个 STORED + 字段权重）已实测达标 | **证据口径错误（关键）** | §3.2 加口径警告、§9.1 标证据等级、附录 C 分级、验收 27 要求 P0 复测；预算降级为"设计约束" |
| 2 | Windows 上"目录 fsync"的 durability；Linux 父目录 fsync 原设计缺失 | **平台不可达**：Windows 无文档化 API；`FlushFileBuffers` 对目录可能返回 `ERROR_ACCESS_DENIED` 或成功但无 durability 语义；Linux rename 不 fsync 父目录同样有掉电窗口 | Linux rename 后 fsync 父目录；Windows 明确掉电窗口；atomic rename + best-effort + 启动恢复（§5.11/R21） |
| 3 | 掉电时 authority 最近事务不丢 | **不可达**：`synchronous=NORMAL` 有窗口 | 明确 R14；按 §10.3 从文件重建，接受回收站/审计历史丢失 |
| 4 | inotify watch 上限下事件零丢失 | **不可达**：系统上限与事件合并不可避免 | 捕获 `MaxFilesWatch`/ENOSPC 降级定时快扫 + 对账，明确窗口（§6.3/§9.2） |
| 5 | 单次 8 MiB 正文经原 MCP（8 MiB 上限）与 IPC（16 MiB 行上限）完整传输 | **原设计不可达**：JSON 转义最坏不是 2× 而是 **6×**（U+0000–U+001F 输出 `\u00XX`）；合法 8 MiB 正文可膨胀到约 48 MiB | 正文允许 `\n`/`\t`/`\r`（`\r` 规范化为 `\n`）、拒绝其余控制字符，最坏回到约 2×；MCP 默认 20 MiB / IPC 32 MiB；验收 24 含控制字符拒绝 + 最坏转义实测 |
| 6 | daemon 5 s（后改 30 s）内 ready 覆盖"恢复/索引重建"场景 | **不可达**：50k 重建目标本身就是 ≤30 s，与 30 s 等待相等 | `daemon.startTimeoutSeconds` 默认 **120 s**；验收 26 用 50k 索引丢失场景 |
| 7 | git 单操作固定 60 s 覆盖大仓库 push/pull | **不可达风险**：首次同步/大历史会超时 | `sync.opTimeoutSeconds` 默认 300 s 可配 + 杀进程树（§6.7） |
| 8 | "人只读，写只经 MCP"作为绝对表述 | **表述不可达**：恢复/导入/合并/设置必然写 | 改为"内容写入只经 MCP；管理/恢复类写入走显式命令"（§1.6/§6.1） |
| 9 | 权威库损坏且无备份时"完整恢复" | **不可达**：回收站/审计/分享历史无副本 | 明确降级重建流程与损失范围（§6.5/§10.3，ADR-19）；重建扫描范围含 `secrets/*.md` |
| 10 | 完全防御同用户恶意进程、离线弱口令爆破、内存取证 | **非目标**（威胁模型已声明） | 保持残余风险说明（§8.1/§8.2） |
| 11 | WSL/headless 下"重启免解锁"（钥匙串持久会话） | **平台不可达**（无 Secret Service default collection） | 探针 + 进程内降级 + `vault status` 如实报告（§6.6，附录 C-14） |
| 12 | MCP 旧协议客户端兼容；stdio 面版本与 HTTP 一致 | **不承诺**：只声明 2026-07-28（无 `initialize`/session）；stdio handler 也必须收窄 | 显式收窄两个 handler 的 `supported_protocol_versions`，旧客户端报错（§6.14/§7.3/ADR-16） |
| 13 | 中文词级排序/相关性提升 | **未采用**（jieba 会丢子串；词级相关性/NDCG 未评测，收益未量化） | 保持 bigram；文档措辞改为"V1 不引入"而非"确定不值得"（附录 C-7） |
| 14 | 2 字 CJK 查询按"全部 bigram 组成 PhraseQuery"实现 | **原设计不可达**：2 字只有 1 个 bigram，tantivy `PhraseQuery::new` 直接 `assert!(terms.len()>1)` panic | 改为 1 个 bigram 用 `TermQuery`；统一构造器强制"PhraseQuery 前 term 数 ≥2"；验收 14 |
| 15 | 主机掉电时"已成功返回的笔记/对象写"不丢 | **平台不可达**（Windows 无文档化目录 fsync；Linux 父目录 fsync 原设计缺；authority WAL NORMAL 有窗口） | Linux rename 后 fsync 父目录；Windows 明确掉电窗口；authority 按文件重建（§5.11/§10.1/R21） |
| 16 | 权威灾难重建"所有磁盘笔记"自动包含密码条目 | **原描述歧义**：§5.5 规定读取只走 authority 对象，若只收编笔记则 `secret_get` 全断 | `index rebuild --accept-external` 扫描范围显式 = `notes/**/*.md` + `secrets/*.md`（排除 `.vault`/非 md），密文写对象不解密；验收 25 加 `secret_get` |
| 17 | 50k 部署默认 `auto` 时单字 CJK/emoji 检索完整 | **不承诺**：`substringAutoMaxDocs=15000`，超过时 `auto` 不触发兜底（返回 `fallback_skipped`） | 写入本报告 §6 第 12 条；P0 用 15k 档实测并按 p95 校准 `substringAutoMaxDocs`（可能降到 10k） |

### 0.3 放行条件

进入 P0 实现前必须完成 §7 的 **#1/#2（Go/No-Go）**；其余 14 项与 P0 并行、在 P1 前完成（其中 #8/#11/#14 为风险/专项验证，无验收编号）。B1（2 字 CJK panic）、H1（父目录 fsync）、H2（stale WAL）、H3（autocrlf）、H5（控制字符）属于"先修再进 P0"的设计级缺口（已在 v2.1 修订）。

---

## 1. 评估方法与证据等级

1. **外部事实核查**：对文档中所有具体版本、API、平台能力断言，逐条用一手来源核对：crates.io API、docs.rs（rmcp/tantivy/zip/keyring/notify）、官方 MCP 规范仓库、Microsoft Learn、rust-lang 源码/releases.rs、man7.org；对 Windows 平台另做本机只读实验（`FlushFileBuffers` 目录句柄、`ReplaceFileW` 共享冲突、AF_UNIX bind+ACL）。结论分 ✅ 证实 / ❌ 证伪 / ⚠️ 部分或未证实。
2. **研究证据复核**：把 architecture.md 中所有"实测/验证"数字与 `E:\M\Rust\grain-research` 下的 `REPORT.md`、`results/*.json`、`*.log`、`Cargo.lock`、`REVIEW*.md` 逐项比对，区分"有归档产物 / 仅报告文字 / 推算 / 未验证"。
3. **契约一致性审计**：跨章节检查接口、数据格式、状态机、限额与术语；用脚本抽取所有 `§x.y` 引用并核对标题是否存在（结果：所有 `§x.y` 可解析，`6.13.1` 为 `####` 小节）；脚本只能证明引用存在，契约自洽由两轮 subagent 终审覆盖。
4. **可行性判定**：按"选型可行 / 平台可行 / 契约自洽 / 证据充分 / 预算可达"五个维度给出结论；不可达项区分"设计缺陷（可改）"与"物理/平台约束（只能接受）"。
5. **限制**：评估时本机没有 Rust 工具链，研究目录中的 `target/` 已清理，本报告**不包含**任何重新构建/运行验证；所有"可实现"结论都是依赖/API/语义层面的，不等于端到端已通过。后续 P0 前置验证已补 Rust 工具链与基准/MCP e2e，见 `docs/preflight-report.md`。
6. **终审**：修订后的文档由独立 subagent 做契约一致性与可行性终审。可行性终审的 B1/H1–H8 与 M 类问题已在 v2.1 处理；一致性终审又发现 P0-12/P1-22~28（备份 `.vault`/GC、rename 恢复、agent fingerprint、keep-staging、kb_search 文案、Zip64 范围、MCP 20 MiB、报告口径），也已修入，详见 §4/§8。crate 源码只读解包在 `E:\M\Rust\grain-review-tmp\`，未修改被审文件。

---

## 2. 外部依赖与平台事实核查结论

### 2.1 版本线（✅ 全部存在；2026-12-05 核对）

| 断言 | 结论 | 依据 |
|---|---|---|
| Rust stable 1.100.1 | ✅ 当前 stable 正是 1.100.1 | releases.rs |
| tantivy 0.27.x | ✅ 最新 0.27.0（2026-10-17） | crates.io / docs.rs |
| rmcp 3.12.1 | ✅ 最新 3.12.1（2026-12-02），stdio + Streamable HTTP 均有 | crates.io / docs.rs |
| keyring 4.x | ✅ 最新 4.2.0；**`v1` 默认 feature 自 4.1.0 起**（4.0.x 无 feature）→ 依赖应写 `4.1`/`4.2` | crates.io |
| notify 9 / zip 9 / axum 0.8 / rusqlite bundled / tokio 1 / clap 4 / time 0.3 / RustCrypto / windows 0.101 | ✅ 均存在；MSRV 最高 1.89 ≤ 1.100.1 | crates.io / docs.rs |
| MCP 2026-07-28 规范 | ✅ 真实存在：移除协议级 session/`Mcp-Session-Id`、移除 `initialize`、每请求 `_meta` 携带版本/能力（SEP-2567/SEP-2575）；stateless Streamable HTTP 的 GET/DELETE 为 405 | modelcontextprotocol 官方仓库 |

### 2.2 API 与运行时行为（✅ 关键项成立；若干边界需注意）

- ⚠️ **`PhraseQuery::new` 对 `terms.len() <= 1` 直接 `assert!` panic**（0.27 源码），2 字 CJK 只有 1 个 bigram；v2.1 已改为 2 字用 `TermQuery`，并规定统一构造器在 PhraseQuery 前检查 term 数 ≥2（B1）。
- ✅ `Index::writer_with_num_threads(n, bytes)` 签名与预算语义；`MmapDirectory`；`WithFreqsAndPositions`；`merge()` 返回 `FutureResult`、`wait_merging_threads()` 消费 writer；`LogMergePolicy` 默认 `min_num_segments=8`（删除比例阈值默认 1.0，故少量段不会自动合并）；`Count` 在无删除段时读 `doc_freq`；`block_wand`/`block_wand_intersection` 在 Boolean term-union/intersection 且 sum 组合下使用（`Other` 回退，普通单 term 不走该路径）。
- ⚠️ `PhraseQuery` 在无 positions 字段**查询时**报 `SchemaError`（不是建库失败）——v2.1 已修正 R3 与验收表述。
- ⚠️ `PhrasePrefixQuery` 单 term 属"源码可用、rustdoc 未承诺"（0.27 源码 `assert!(!terms.is_empty())`；单 term 走 range weight，不查 positions）——v2.1 改为"显式前缀查询/自建 RangeQuery + 回归测试"。
- ✅ rmcp：`StreamableHttpServerConfig` 的 `legacy_session_mode`/`json_response`/`max_request_body_bytes`/`allowed_hosts`/`stateless_protocol_metadata_required` 均存在；`ServerHandler::supported_protocol_versions` 是 provided method（默认返回全部已知版本）；**rmcp 默认 `legacy_session_mode=true`、`json_response=false`**，Grain 必须显式关闭/开启——v2.1 已写清。
- ⚠️ `supported_protocol_versions` 与 `stateless_protocol_metadata_required` 只在源码/docs.rs 层核对，`rmcp-check` 仓库内并未编译这两项，也无 e2e 会话；P0 必须补（§7 #2）。
- ⚠️ MCP 2026-07-28 规范强制：每个 POST 带 `MCP-Protocol-Version`，`tools/call` 带 `Mcp-Method`/`Mcp-Name`；v2.1 已补入 §7.3/P0 #2。
- ⚠️ rmcp stateless 下 GET 是否 405 取决于 session manager 有无 event store：`LocalSessionManager::default()`（无 event store）才是 405；实现时不要给它配 event store（否则 GET 变 200）。

### 2.3 平台能力（结论与 v2.1 修正）

| 断言 | 结论 | v2.1 处理 |
|---|---|---|
| Windows 11 AF_UNIX | 📄 支持 SOCK_STREAM（官方文档 + 本机一次性实验，未归档）；socket 文件 ACL 见下一行 | §7.4 补 `sun_path` 长度、残留 socket 探测/清理、auto 回退；P0 #3 归档 |
| AF_UNIX socket 文件 ACL | 📄 可设（官方文档 + 本机一次性实验，未归档） | 保留；P0 #3 补归档 |
| `ReplaceFileW` + 无 `FILE_SHARE_DELETE` 句柄 | 📄 `ERROR_SHARING_VIOLATION` 为本机实验观察（一手文档只列 1175/1176/1177）；方向成立 | 保留，读侧 `FILE_SHARE_DELETE` + 写侧重试；P0 #3 归档 |
| 目录 fsync | ⚠️ 无文档化 API；实测 `GENERIC_READ` 句柄返回 `ERROR_ACCESS_DENIED`、`GENERIC_WRITE` 可能成功但无 durability 保证 | §5.11/§6.5 改为"Linux fsync 父目录；Windows 明确掉电窗口" |
| `\\?\` 长路径 | ✅ 禁正斜杠、禁 `.`/`..`、不能与相对路径混用 | §8.3 写清归一化顺序与外部工具差异 |
| 单实例 | ✅ OS 独占文件锁可行；命名 mutex 默认 per-session，不能作权威互斥 | §4.4 改为 Windows `daemon.lock` 独占锁 + mutex 仅快速提示 |
| keyring / WSL | ⚠️ WSL2/headless 默认无 Secret Service default collection，crate 返回错误不自动降级 | §6.6 探针 2–3 s + 进程内降级 + 禁止明文回退 |
| notify watch 上限 | ⚠️ 上限是 `fs.inotify.max_user_watches`（非 `RLIMIT_NOFILE`）；notify 报 `ErrorKind::MaxFilesWatch`/ENOSPC | §6.3 修正归因 + PollWatcher 降级（`watch.pollFallbackSeconds`） |
| zip 确定性 / Zip64 | ✅ 能力存在，但**默认时间戳是当前时间**，确定性需显式设置；读端应支持 Zip64 | §6.8 明确显式固定时间/权限/顺序，读端支持 Zip64 |
| Windows GNU / musl 静态产物 | ✅ 默认无需 MinGW DLL；musl 默认静态 | 保留 |

**外部事实结论：没有"版本不存在/API 不存在/平台能力根本不成立"的阻塞项。** 需要修正的是文档表述与防护，不是选型。

---

## 3. 研究实测证据复核

### 3.1 关键硬伤：原型 schema ≠ 设计 schema（已修）

研究中的 Tantivy spike 使用 **`content` 单 TEXT 字段 + `path`/`id` STORED** 的 schema，而设计文档 §5.6 使用 **`title`/`keywords`/`body` 三个 positions 字段 + 8 个 STORED 字段 + tags 多值 + 字段权重**。因此：

- 10.93 MB（0.358×）、2.31 s 建库、0.024–0.157 ms 查询、6/6 命中数与 FTS5/Bleve 一致等，**只证明引擎可行与量级，不是本设计的实测**；
- `bleve-deep-spike`/`tantivy-spike` 均把"store 字段/返回正文成本"列为未执行；多字段 OR/AND、短语跨字段、boost 实现也未测；
- 影响：§9.1 的 RSS/体积/重建预算是**设计约束**而非已验证预算；`index/语料` 目标已按 8 个 STORED 字段的算术调到 2.0×，但 P0 仍需用设计 schema 复测；若超 2.0×，先做设计优化（display/notes_scan）而不是放宽门槛。

v2.1 已在 §3.2、§5.6、§9.1、§9.4、附录 C、ADR-4/6 标注该口径，并新增验收 27（P0 用设计 schema 复测）。

### 3.2 能对上的实测（可信）

| 断言 | 证据 | 结论 |
|---|---|---|
| 查询 p50/p95（原型 schema） | `tantivy-spike/results/query-50k-positions.json` | ✅ 逐项一致 |
| 6/6 命中数与 FTS5/Bleve 一致 | `engine-compare-spike/results/query-50k-*.json`、`tuning-50k.json` | ✅ |
| 建库 2.31 s（预处理 1.51 s）、索引 10.93 MB、RSS 4.66/6.50/38.3 MiB | `build-50k-positions.json`、`mem-50k.json` | ✅（原型 schema） |
| Count 0.0004→0.0424 ms（无删除 → 有 tombstone） | `rust-api-check` `count_fastpath` + REVIEW | 📄（可复跑程序 + REVIEW 文字，无 results 归档；P0 复跑后升级） |
| CJK 短语精度/召回、标识符 7/7、版本号保序、中英混合 | `search-semantics-spike/REPORT.md`、`retest-final-rule.json` | ✅ |
| 侧车 vs 对象扫描（2143 篇 7.4–8.0 ms vs 195–201 ms；50k 全量 462–482 ms） | `sidecar-scan.json`、`retest-final-rule.json` | ✅ |
| jieba A/B/C 体积与召回 | `abc-build-*.json`、`abc-query-*.json`、`abc-mem-*.json` | ✅ 数值；**词级相关性/NDCG 未评测** |
| FTS5/Bleve 对照数据 | `tuning-50k.json`、`query-50k-tv.json`、`build-50k-*.json` | ✅ |
| rmcp 3.12.1 编译级 API | `rmcp-check`、`Cargo.lock` | ✅（编译级，无 e2e） |

### 3.3 已修正的证据/口径问题

| # | 原表述 | 问题 | v2.1 修正 |
|---|---|---|---|
| 1 | FTS5"宽泛查询需 recency 路由才 6.6 ms" | 6.1–6.6 ms 是"count 探针 + `ORDER BY rowid DESC`"，mtime recency 实测 74–80.5 ms，报告明确不可用 | §3.3 改为 rowid 路由，§9.4 同步 |
| 2 | freqs-only 5.72 MB（0.217×）与 10.93 MB（0.358×）并列 | 两者分母不同（字段字节 26.38 MB vs 原始语料 30.51 MB） | 附录 C-2 注明"0.217× 字段字节 / 0.188× 原始语料" |
| 3 | 二进制 8.86/18.05/8.64 MB、增量 10–13 s、153 crates | 只有 REPORT 文字，`target/` 已删，无归档 | 附录 C 标 📄/❌；§3.2/§12 改为"报告文字，约 150–170 crates（lock 172）" |
| 4 | Rust 1.100.1 环境 | 无 rustc 版本采集产物 | 附录 C 注明外部 releases.rs 证实 + 原型无归档 |
| 5 | rmcp 验证状态 | `supported_protocol_versions`/`stateless_protocol_metadata_required` 不在 `rmcp-check` 覆盖内 | 附录 C-11 标"编译级 ✅、两项未编译验证 ❌、e2e ❌" |
| 6 | 单字 CJK 强制兜底、emoji 触发 | spike 只验证表达式形状，未做召回实验 | §6.4 标"未实测，P0 补验"；附录 C-16 |
| 7 | "未验证"清单不全 | 缺 store 成本、warmers/首查、Windows 性能、分词人工评估等 | 附录 C-16 扩为 21 项 |
| 8 | 附录 C Count CJK 短语 0.149 ms | 归档值 0.146 ms（取整差） | 改为约 0.146–0.149 ms |
| 9 | 附录 C-16 未验证清单 | 原写"补为 18 项"，实际 ARCH 已是 21 项 | 同步为 21 项 |

---

## 4. 契约一致性审计：发现与修复

按严重度列出本次发现的问题（均已修入 v2.1；编号供 review 追踪）。

### P0（会导致实现错误或数据错误）

| # | 位置 | 问题 | 修复 |
|---|---|---|---|
| P0-01 | §3.2/§9.1/附录 C | 原型 schema 数字被当作设计 schema 实测（本文档最严重问题） | 口径警告、证据分级、P0 复测（验收 27） |
| P0-02 | §6.2 | `kb_rename` 写"对象复用，同一 sha256"，但 rename 要改 `title`/`project` frontmatter，字节必变 | 改为"重写 frontmatter + 新对象 + 新 sha256"；intent 表相应说明 |
| P0-03 | §5.4/§6.13 | `intents` 表没有 `written_by` 列，但恢复规则要求"取 intent 创建时记录的值" | 增加 `written_by` 列并贯穿 |
| P0-04 | §5.6/§7.x | `notes list` 需要 `created/updated` 等元数据，但原索引 schema 没有这些字段，也没有列表数据源 | 新增 `created/updated/type` STORED 字段；定义列表分页/回退/`indexStale`（ADR-17） |
| P0-05 | §6.4/§7.2/§7.5 | 零命中固定输出"知识库没有"，但索引 stale/兜底 skipped/truncated 时这是谎报 | reason 分级 + 诚实文案 + 验收 21 |
| P0-06 | §5.6/§5.4 | 扫描侧车 `norm_text` 无字段分隔符，跨字段可能假匹配 | 定义 `\n` 分隔拼接 |
| P0-07 | §6.13 | 恢复步骤缺"分享出站构建现场"，与 §10.1/§6.9 的恢复承诺矛盾 | 新增 recovery 第 5 步 |
| P0-08 | §6.5 | `--accept-external` 对"缺失路径"无定义，按字面会卡住重建 | 定义登记 trash(`external_delete`) + 删行；补权威库灾难重建流程 |
| P0-09 | §5.6.1/§6.4 | 2 字 CJK 只有 1 个 bigram，按"全部 bigram 组成 PhraseQuery"会命中 tantivy `assert!(terms.len()>1)` **panic**（不是查询失败） | 1 个 bigram 用 `TermQuery`；统一构造器强制 PhraseQuery 前 term 数 ≥2；验收 14 |
| P0-10 | §5.5/§5.11/§10.1 | 统一原子写只对 index/audit 做了目录 fsync；Linux 上 rename 不 fsync 父目录，掉电可能丢已返回成功的写 | Linux rename 后 fsync 父目录；Windows 明确掉电窗口；R21 + 掉电用例 |
| P0-11 | §5.4/§10.3 | SQLite 替换流程缺"删旧 `-wal`/`-shm`"，stale WAL 会把新库静默回滚且 integrity_check 仍 ok | 固定 checkpoint→删旧 WAL/SHM→rename→校验行数；R22 + P0 用例 |
| P0-12 | §6.8/§5.5 | 备份导出按 `files` 快照读对象，但包要含 `secrets/.vault/**`（不在 `files`）；GC 引用集合也没有"导出/分享临时快照" | 导出在同一快照窗口按磁盘读 `.vault` 并校验；GC 引用加入导出/分享临时快照；否则换机后 vault 不可解锁 |

### P1（明显错误/矛盾/未验证写成已验证）

| # | 位置 | 问题 | 修复 |
|---|---|---|---|
| P1-01 | §1.6/§6.1 | "写只经 MCP"与恢复/导入/合并命令矛盾 | 改为"内容写入只经 MCP；管理/恢复写入走显式命令" |
| P1-02 | §5.2 | slug 保留大小写但冲突判定未定义，Windows/Linux 同步会撞名 | 统一 NFC + casefold 冲突判定；project/tags 写入归一化；验收 20 |
| P1-03 | §5.2 | "合并自动加后缀"与 §6.12"默认跳过"矛盾 | 明确 kb_store/keep-both 加后缀，merge 按决策 |
| P1-04 | §5.7 | 审计轮转改名顺序未定义，崩溃可能覆盖/丢行 | 最旧先改名、目标不覆盖、current 缺失时承接哈希；验收 22 |
| P1-05 | §7.3/§8.6 | MCP/IPC 请求上限与 8 MiB 正文冲突（JSON 转义最坏 6×） | MCP 默认 20 MiB（范围 16–64 MiB）/ IPC 32 MiB；验收 24 |
| P1-06 | §4.6/§6.14 | daemon 5 s ready 预算在恢复/重建场景不可达 | `daemon.startTimeoutSeconds`（默认 **120 s**）；验收 26 |
| P1-07 | §6.7 | git 60 s 固定超时 + 无身份注入/无输出上限 | `sync.opTimeoutSeconds` 300 s；注入固定身份 env；stdin 置空/输出 1 MiB/脱敏/时间解析 |
| P1-08 | §6.9 | 分享内容无条件含 secrets，与"选中内容含 secrets"的锁定语义矛盾 | 默认不含，`--with-secrets` 显式开启（ADR-18） |
| P1-09 | §6.9/§6.10 | `rotate-key` 说旧密钥保留，但 GC 只按当前清单会删掉旧 key，历史版本不可解 | `retiredKeyIds` 纳入引用集合；验收 23 |
| P1-10 | §5.13/§6.8 | 备份 manifest 的 `files` 声称"与 zip 条目一一对应"，但 zip 还有 manifest/authority | 改为只列内容文件 |
| P1-11 | §10.3 | 权威库损坏且无备份时无恢复路径（Markdown 事实源失效） | 文档化从文件重建流程（空库 + `index rebuild --accept-external`）；ADR-19 |
| P1-12 | §5.4 | SQLite WAL 掉电窗口未声明 | R14 + §10.1/§10.3；禁止在线复制 SQLite |
| P1-13 | §6.6 | 钥匙串缓存未绑定 vaultId；KDF 参数无上限校验；改密顺序未定义 | 缓存含 vaultId；KDF 上限；先写新 wrap 再删旧 |
| P1-14 | §6.7/§5.6/§6.12 | sync 补索引未含 `notes_scan`（历史 review 遗留项） | §6.7/§6.13.1 明确 Tantivy + `notes_scan` |
| P1-15 | §6.7 | git 未固定 `core.autocrlf`/EOL，Windows 默认配置会破坏"仅 LF"契约；"不读全局配置"不成立 | 每次 `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false` + 根 `.gitattributes`；验收 20 |
| P1-16 | §5.2/§7.3/§8.6 | JSON 转义最坏是 6× 不是 2×（控制字符 `\u00XX`），原 16/32 MiB 对合法 8 MiB 正文不够 | 正文允许 `\n`/`\t`/`\r`（`\r` 规范化为 `\n`）、拒绝其余控制字符；MCP 默认 20 MiB、IPC 32 MiB；验收 24 |
| P1-17 | §6.5/§10.3 | 灾难重建只写"所有磁盘笔记"，未明确 `secrets/*.md` 也收编；否则 `secret_get` 全断 | 扫描范围 = `files` 收录范围（含 `secrets/*.md`，不解密）；验收 25 |
| P1-18 | §6.8/§6.9 | backup export/share create 长时间持写锁，可冻结业务写数分钟 | 写锁只做快照（毫秒级），随后流式读不可变对象；§10.4/§7.5 同步 |
| P1-19 | §4.6 | `startTimeout=30 s` 与 50k 重建目标 ≤30 s 相等，首次恢复必误报 | 默认 120 s；验收 26 用 50k 索引丢失场景 |
| P1-20 | §6.14 | 只写了 HTTP handler 收窄协议版本，stdio handler 默认会协商旧版本 | 两个 handler 都 override `[V_2026_07_28]`；验收 10 |
| P1-21 | §7.3 | 漏 MCP 2026-07-28 强制头 `MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name` | 补头契约与 400 HeaderMismatch；P0 #2 |
| P1-22 | §6.13 | `rename/authority_committed` 恢复假设旧 doc/`notes_scan` 已删，崩溃窗口会漏删旧索引 | 改为按旧 path 删、按 target 插（不假设已删）；验收 15/19 |
| P1-23 | §5.13/§7.x | `vault agent list` 返回 `fingerprint`，但 agent 材料未定义该字段且授权码不可重算 | agent 材料增加 `fingerprint=sha256(授权码)`（create 时写入） |
| P1-24 | §5.10/§6.12 | 暂存"合并成功即删除"与 `--keep-staging`/`.keep-staging` 互斥 | 生命周期改为"合并成功且未 keep-staging、或 clean 后删除" |
| P1-25 | §7.2 | `kb_search` 工具行仍写"零命中返回知识库没有"，未同步 reason 分级 | 改为按 §6.4 reason 分级，仅 no_results 用固定文案 |
| P1-26 | §6.8/附录 A | `backup.partMaxBytes` 允许 >4 GiB，与"写出端不依赖 Zip64"冲突 | 超 4 GiB 必须 `large_file(true)`；默认 2 GiB 不依赖；读端始终支持 |
| P1-27 | §7.3/§8.6 | `mcp.bodyMaxBytes=16 MiB` 对"8 MiB 最坏 2× 转义 + 信封"不够 | 默认 20 MiB（范围 16–64 MiB），验收 24 用最坏转义实测 |
| P1-28 | FEAS §0.3/§8 | 报告自身"16 项全部对应验收/可放行"与 §7 实际（#8/#11/#14 无验收编号）矛盾 | 改为 #1/#2 Go/No-Go、其余 P1 前完成；删除"全部对应验收"；放行前需小范围复核 |

### P2（细节/口径/遗漏，已修）

- 附录 C freqs-only 分母、FTS5 recency 口径、`block_wand` 措辞、Tantivy positions 报错时机、`PhrasePrefixQuery` 单 term 风险、keyring 4.1+ 与 WSL、Windows 目录 fsync 错误码、notify watch 上限归因、zip 确定性默认值、AF_UNIX 残留 socket/`sun_path` 长度、`\\?\` 归一化顺序、`settings` 零值语义、`health.json` 未索引数组上限、`intents.failed` 日志化、`staging_list` 不含待梳理现场、`file` 快照不可 merge、`import-file` 限额、`share key import` 校验、`share export` 包格式、`notes list --tags` 任一命中、列表分页与 `total/limit/offset`、请求尺寸、MCP HTTP 头/GET/DELETE 405、2026-07-28 无 initialize/session、`stateless` 无通知、启动/退出排水、`doctor` 修复后的字段、ADR 新增 16–19、风险 R14–R24、验收 18–27。

---

## 5. 逐能力可行性矩阵

| 能力域 | 判定 | 依据 | 残余风险 / P0 动作 |
|---|---|---|---|
| 单二进制 / CLI / daemon / IPC | ✅ 可实现 | Rust/tokio/axum/rusqlite 版本与平台能力已核实；AF_UNIX + ACL + 回退方案成立；Windows 单实例改用独占文件锁 | Windows AF_UNIX 残留 socket/长路径；P0 实测 |
| 权威库 + 对象存储 + intent/trash | ✅ 可实现 | SQLite WAL + 状态机设计自洽（事务边界/公开规则已补） | 掉电最后事务（R14/R21/R22）；P0 故障注入 |
| Tantivy 全文检索（中英/标识符/短语） | ✅ 可实现 | 原型 schema 实测语义与性能；API 已验证；2 字 CJK 改 TermQuery 后无 panic 路径 | **设计 schema 性能/体积未实测**（验收 27）；P0 覆盖 2 字/单词拆分 |
| 50k 规模重建/查询预算 | ⚠️ 待验证 | 原型 schema 有量级数据；设计 schema 更大；`index/语料` 目标已调为 2.0× | 预算可能仍超；按校准政策**先优化再调整**，P0 bench |
| 漂移检测/还原 + notify | ✅ 可实现 | notify 9 递归 + 平台语义已核对 | inotify 上限/事件丢失窗口（R17） |
| 密码库（AES-GCM/argon2/HKDF/keyring） | ✅ 可实现 | 算法/格式/参数上限已补；WSL 降级方案成立 | argon2 峰值 RSS（Go 数据不能直接搬）；keyring 无持久会话；P0 内存实测 |
| 审计（fail-closed/轮转/哈希链） | ✅ 可实现 | 方案自洽；轮转顺序/末行半行恢复已定义 | 同用户可改写（已声明非防篡改）；轮转崩溃注入 |
| 同步（git 子进程） | ✅ 可实现 | git 调用、进程树、身份/非交互、超时、autocrlf 覆盖、Job Object 竞态已补 | 大仓库时长；网络/凭据助手环境差异；P0 双机测试 |
| 备份（zip/分包/curate/offline） | ✅ 可实现 | zip/zip64/确定性/流式 RSS 已核实；导出改为快照后释放写锁 | 128 GiB 总量/2 GiB 卷需实测；P0 小值模拟 |
| 分享出站/入站/审查/合并 | ✅ 可实现 | 格式/状态/密钥引用/恢复现场已补全；默认不含 secrets | 包限额/密钥 GC/大文件分页读需测试 |
| MCP（stateless 2026-07-28） | ✅ 可实现（客户端兼容有风险） | 规范真实、rmcp API 存在、字段/默认值已核对 | **e2e/版本收窄/强制头未验证**；旧客户端不兼容（ADR-16） |
| 列表/分页/搜索诚实性 | ✅ 可实现 | 契约已补全；50k 默认 auto 下的单字 CJK/emoji 明确标注不承诺 | 50k 列表性能未实测（R18）；auto 阈值待校准（§7 #10） |
| Windows/Linux 双平台 | ✅ 可实现 | 平台事实已核实并修正文档 | ACL/长路径/打开句柄/跨会话锁封装需 P0 验证 |
| 发布/静态链接 | ✅ 可实现 | windows-gnu/musl 行为已核实 | 二进制体积/构建时长无归档，P0 复测 |

---

## 6. 不能承诺/不可达的边界（最终版）

1. **Windows 目录 fsync durability**：没有文档化 API；只能 atomic rename + 验证 + 启动恢复。掉电时最后文件/索引操作可能丢失，靠恢复状态机收敛。
2. **authority 掉电零丢失**：WAL `synchronous=NORMAL` 有窗口；选择性能换掉电强一致，代价是可能需要从文件重建并损失回收站/审计/分享历史。
3. **事件监听零丢失**：系统 inotify/FSEvents 上限、合并、溢出都存在；用轮询 + 对账兜底，不承诺实时无漏。
4. **同用户恶意进程防御、离线弱口令爆破、内存取证**：威胁模型明确不承诺。
5. **MCP 旧协议客户端兼容**：产品决策只服务 2026-07-28 stateless；旧客户端需升级。
6. **中文词级相关性/排序提升**：V1 用 bigram；jieba 词级排序相关性/NDCG 未评测，收益未量化，不承诺。
7. **WSL/headless 重启免解锁**：无 Secret Service 时不承诺；降级为进程内会话。
8. **超保留期/容量淘汰后的回收站/漂移恢复**：不承诺。
9. **无备份且权威库损坏时恢复全部历史**：只能恢复 Markdown/密文当前状态，回收站/审计/分享历史不可恢复（已文档化）。
10. **设计 schema 的性能/体积预算"已验证"**：在 P0 复测前不成立；且 `index/语料 ≤1.5×` 在 8 个 STORED 字段下算术上算不平，v2.1 已把目标改为 2.0× 并禁止校准政策自动抬高门槛，但仍须 P0 用设计 schema 证明。
11. **掉电时"已成功返回"的写不丢**：Linux 已要求 rename 后 fsync 父目录，但 fsync 只降低窗口不消除（硬件缓存/写回策略）；Windows 无文档化目录 fsync，窗口更大。进程崩溃一致可承诺，掉电强一致不承诺。
12. **50k 部署默认 `auto` 下单字 CJK/emoji 检索完整**：`substringAutoMaxDocs=15000`；超过时 `auto` 不触发兜底（返回 `fallback_skipped`），功能不完整；P0 需按 15k 档实测校准阈值。

---

## 7. P0 实施前验证计划（Go/No-Go）

| # | 验证项 | 方法 | 通过标准 | 对应 |
|---|---|---|---|---|
| 1 | **设计 schema 全量基准** | `grain bench` 用 §5.6 schema 生成 2k/10k/50k 语料，测索引体积/建库/查询/STORED/字段权重；Windows+WSL 各 3 次取中位 | 按 §9.1 校准政策锁定预算；`index/语料` 超 2.0× 先做设计优化，不得自动放宽 | 验收 27 |
| 2 | **rmcp 端到端（HTTP+stdio）** | 真实 daemon + rmcp client：stdio/HTTP、`Accept`/`Content-Type`/`MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name`、stateless 元数据、两 handler 版本收窄、旧客户端拒绝、GET/DELETE 405、tools/list 分页 | 两种传输结果一致；旧客户端被拒；无 session 泄漏；强制头缺失按 400 拒绝 | R7、验收 10 |
| 3 | Windows 平台封装 | ACL（原生 API）、长路径、打开句柄下替换重试、AF_UNIX 残留/长路径、`daemon.lock` 跨会话独占锁；把 ReplaceFileW/AF_UNIX ACL/目录 Flush 探针归档 | 双平台 e2e 通过；跨会话只产生一个 daemon；失败有可操作错误 | 验收 1、11、20 |
| 4 | 崩溃/掉电矩阵 | kill -9 注入：各 intent 状态、audit 轮转+末行半行、share 出站构建（rotate 中断）、backup replace、sync 窗口；Linux 掉电/父目录 fsync、SQLite 残留 `-wal`+rename | 重启后自动收敛，无数据丢失/无假成功；残留 WAL 不静默回滚 | 验收 1–5、22 |
| 5 | 8 MiB 正文往返 | MCP HTTP + IPC 各写读 8 MiB（换行/引号/中文）；**另测最坏 2× 转义（全引号/换行）**；测含被禁止控制字符正文被拒 | 完整往返（20 MiB 默认够用）；控制字符 `E_INVALID`；超限错误稳定 | 验收 24 |
| 6 | 权威库灾难重建 | 移走 authority → 启动 → `index rebuild --accept-external` | 笔记与 `secrets/*.md` 都登记；`secret_get` 可读；索引一致、报告降级 | 验收 25 |
| 7 | 查询构造边界 | 2 字 CJK（`连接`/`缓存`）、分隔符拆分只剩 1 词、单字 CJK | 不构造单 term PhraseQuery（无 panic）；2 字用 TermQuery 命中 | 验收 14 |
| 8 | git 字节一致性/进程树 | Windows↔Linux 往返同步；模拟 ssh 孙进程在 Job assign 前 fork | 文件保持 LF/字节一致；超时杀整树、无残留、输出有界 | R23、§6.7 |
| 9 | 分享密钥 GC/rotate 崩溃 | `rotate-key` → 中断 → 恢复 → `clean`/`delete` → 校验历史版本可解 | 恢复判据用 version+keyId；旧 key 未被误删 | 验收 23 |
| 10 | 单字 CJK/emoji 兜底与 auto 阈值 | 端到端召回 + `substringScan`；10k/15k 档实测 p95 | 完整时 no_results/不完整时正确 reason；按 p95 校准 `substringAutoMaxDocs` | 验收 21 |
| 11 | notify 上限降级 | 人为压低 `max_user_watches`，观察 `MaxFilesWatch` 与 PollWatcher | 不丢事件（窗口内轮询兜底）、无崩溃 | R17 |
| 12 | argon2 峰值 RSS（Rust daemon） | 解锁/初始化/改密期间采样 `PeakWorkingSet`/`/proc`，连续 3 次 | 单飞生效；记录峰值；稳态预算不受影响 | §9.2、验收 7 |
| 13 | 启动超时/恢复 | 50k 索引丢失 + 恢复现场，测 `daemon start` 到 ready | 在 `startTimeoutSeconds`（默认 120 s）内就绪，不误报失败 | 验收 26 |
| 14 | 暂存大文件分页读 | `staging_read` offset/length 读取 4–64 MiB `kind=file` 快照 | 分页可拼回完整内容；`truncated`/`totalBytes` 正确 | §6.10/§7.2 |
| 15 | 列表 50k 性能 | 50k 笔记 `notes list`/`kb_list` 分页、过滤、索引 pending/不可用回退 | 单页延迟可接受；`total/indexStale` 正确 | 验收 18 |
| 16 | zip 确定性/Zip64/分包 | 跨平台同内容字节一致；2 GiB 卷用小值模拟；读取第三方 Zip64；**模拟 `partMaxBytes >4 GiB` 必须启用 `large_file(true)`** | 字节一致；读 Zip64；超 4 GiB 写出正确 Zip64；坏卷零改动 | 验收 16、P1-26 |

---

## 8. 结论与放行条件

1. **选型与平台层面：可行。** 外部依赖版本、关键 API、Windows/Linux 平台能力均经一手来源核对；没有发现阻塞级外部事实。
2. **文档层面：已从"设计想法"提升到"可实现契约"。** v2.1 修掉了 **12 个 P0、28 个 P1**、一批 P2 问题，新增验收 18–27、风险 R14–R24、ADR 16–19；`§x.y` 引用脚本检查通过（只证明引用存在，不证明契约自洽）。
3. **证据层面：仍有 1 个关键硬伤与若干未验证项。** 原型 schema 的实测不能替代设计 schema；P0 必须补基准与 e2e。在补齐前，§9.1 不得对外宣称"已达成"；`index/语料` 目标已由 1.5× 调整为 2.0×。
4. **终审结论：** 可行性终审的 B1/H1–H8 与一致性终审的 P0-12/P1-22~28 均已修入 v2.1；一致性终审最终轮已可放行（最后一处 P2 在文档重组前处理）。**放行建议**：Go/No-Go #1/#2 已由 `docs/preflight-report.md` 执行（#1 有条件、#2 通过）；以 v2.1 作为 P0 实现唯一设计依据，P0 完成后再用 `grain bench` 锁定 §9.1 预算并更新附录 C。

---

## 附录 A：v2.1 修订对照（与 architecture.md 一致）

详细条目见 architecture.md 附录 E（含可行性终审修正与一致性终审补充修正）；本报告 §4 为问题清单视角的映射。

## 附录 B：证据索引

- 研究证据：`E:\M\Rust\grain-research\tantivy-spike\REPORT.md`、`search-semantics-spike\REPORT.md`、`engine-compare-spike\REPORT.md`、`bleve-deep-spike\REPORT.md`、`go-feasibility-spikes\{platform,crypto,mcp,sqlite}\REPORT.md`、`rust-api-check\REVIEW.md`/`REVIEW-round2.md`、各 `results/*.json`、`Cargo.lock`。
- 外部事实：crates.io（tantivy 0.27.0、rmcp 3.12.1、keyring 4.2.0、notify 9.0.0、zip 9.9.0 等）、docs.rs（`Index::writer_with_num_threads`、`IndexWriter::merge`、`StreamableHttpServerConfig`、`ServerHandler::supported_protocol_versions`）、MCP 官方规范仓库（`schema/2026-07-28`、Streamable HTTP 文档）、Microsoft Learn（`ReplaceFileW`、`FlushFileBuffers`、maximum-file-path-limitation、AF_UNIX 博客）、releases.rs、man7.org（inotify）。
- 本地状态：本次评估时没有 Rust 工具链，未重新编译/运行研究目录中的原型；文档修改后用脚本做了章节引用完整性检查（所有 `§x.y` 可解析）。后续 P0 前置验证已安装 Rust 并运行 bench/MCP e2e，见 `docs/preflight-report.md`。
