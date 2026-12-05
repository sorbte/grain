# P0 Go/No-Go #1：设计 schema 全量基准（Tantivy 0.27 实测）

- 对应：`docs/feasibility-report.md` §7 #1（Go/No-Go #1）、验收 27；`docs/architecture.md` §5.6 / §5.6.1 / §6.4 / §9.1
- 日期：2026-12-05
- 环境：Windows 主机 + **WSL2 Ubuntu 22.04.5**，rustc 1.100.1，CPU i7-11700（WSL 分配 4 vCPU），Tantivy **0.27.0**
- 语料：确定性合成语料（固定种子 LCG，无外部文件），2,000 / 10,000 / 50,000 篇，**613.1–613.5 B/篇**
- 方法：每个档位跑 **3 个独立进程**，取 **buildMs 中位**那一轮为正式值（对应 §7 #1 "3 次取中位"）；JSON 里保留全部 3 轮（`reps`）
- 产物：`schema-bench-2k.json` / `schema-bench-10k.json` / `schema-bench-50k.json`（数字均来自真实运行）
- 代码：`preflight/bench/`（`Cargo.toml`、`src/main.rs`、`scripts/run.sh`、`scripts/merge_reps.py`）
- 索引目录：`/tmp/grain-bench-index-<docs>-rep<r>`（ext4，**不在 /mnt/e**）；`CARGO_TARGET_DIR=/tmp/grain-bench-target`

## 0. 结论摘要

| 预算项（§9.1，50k） | 目标 | 本次实测（设计 schema） | 判定 |
|---|---|---|---|
| Tantivy `index/语料` | ≤2.0×（含扫描侧车） | **0.4234×**（不含侧车） | ✅ 余量很大（侧车未在本基准内，见 §6） |
| 索引重建 | ≤30 s | **3.575 s**（含预处理 1.642 s + 合并 0.377 s） | ✅ 目标的 11.9% |
| 查询 p50 | ≤5 ms | 最慢查询 **1.282 ms**（其余 ≤0.190 ms） | ✅ |
| 查询 p95 | ≤20 ms | 最慢查询 **1.348 ms**（带 Count 2.577 ms） | ✅ |
| daemon 稳态 RSS | ≤80 MB | 本 harness 104.5 MB（**不是** daemon 稳态口径） | ⚠️ **未闭环**，见 §5 |

**建议：Go（有条件）。** 设计 schema 的体积 / 建库 / 查询三项硬指标全部通过且余量充足，2 字 CJK `TermQuery` 不 panic 已实测。
唯一不能由本基准判定的是 §9.1 的 50k RSS 预算（需要真实 daemon 稳态测量）；另有三项范围外缺口：扫描侧车体积、Windows 侧基准、真实语料复核。

## 1. 三档对照总表

| 指标 | 2,000 篇 | 10,000 篇 | 50,000 篇 |
|---|---|---|---|
| 语料 `corpusBytes` | 1,227,043 B | 6,132,214 B | 30,655,695 B |
| 每篇语料 | 613.52 B | 613.22 B | 613.11 B |
| **Tantivy `indexBytes`** | **603,091 B** | **2,716,760 B** | **12,978,975 B** |
| 每篇索引 | 301.5 B | 271.7 B | 259.6 B |
| **`indexBytesPerCorpusByte`** | **0.4915×** | **0.4430×** | **0.4234×** |
| **建库 `buildMs`** | **176.1 ms** | **692.4 ms** | **3,575.4 ms** |
| 每篇建库 | 0.0869 ms | 0.0691 ms | 0.0655 ms |
| 其中预处理 | 62.8 ms（36.1%） | 307.0 ms（44.4%） | 1,530.6 ms（46.7%） |
| 其中合并到 1 段 | 45.3 ms | 90.1 ms | 317.5 ms |
| commit 后段数 → 最终段数 | 2 → 1 | 3 → 1 | 8 → 1 |
| 查询 p50（最慢查询，主路径 TopDocs limit=20） | 0.053 ms（`GORM连接池`） | 0.265 ms | **1.282 ms** |
| 查询 p95（最慢查询） | 0.063 ms | 0.287 ms | **1.348 ms** |
| 查询 p50/p95（最慢查询，TopDocs+Count） | 0.118 / 0.139 ms | 0.529 / 0.569 ms | 2.498 / 2.577 ms |
| RSS 建库前 | 7.3 MB | 20.2 MB | 82.8 MB |
| RSS 建库后 | 25.7 MB | 49.0 MB | 113.3 MB |
| RSS 查询后 | 25.9 MB | 45.8 MB | 104.5 MB |
| RSS 峰值 HWM（建库后） | 26.8 MB | 50.7 MB | 129.4 MB |

说明：

- 索引体积随语料增长摊薄（0.4915× → 0.4234×），因为小语料时词表/段固定开销占比高；50k 的 0.4234× 才是与原型 0.358× 可比的口径。
- 建库每篇耗时也随规模下降（0.087 → 0.066 ms/篇），因为每 1000 篇 commit 的固定开销被摊薄。
- 50k 时 50 次 commit 产生的段被 Tantivy `LogMergePolicy` 自动并到 8 段，收尾显式 `merge` 8→1 用 **317 ms**；与 §5.6 记录的原型 6→1 约 295 ms 同量级，符合"段数越多合并越贵、重建优先单次 commit"的判断。
- RSS 的 `建库前/建库后` 含本 harness 在内存里生成的整份合成语料（≈corpusBytes + Vec/String 开销）：50k 时约 30 MB 文本 + 结构体开销，这**不是** daemon 的行为（真实重建从对象存储流式读并预处理）。`查询后` 已在 query 前 `drop(notes)`。

## 2. 逐查询结果（2k / 50k，主路径 p50/p95 与 TopDocs+Count）

字段权重 title=5 / keywords=4 / body=1，`tags` 只作过滤、不进打分；limit=20；`totalHits` 由 `Count` collector 得到；每查询 25 个自适应样本（每样本紧循环到 ≥10 ms，且至少 5 轮），p50/p95 取样本均值的 nearest-rank。

| 查询（预处理后形态） | 2k p50/p95 (ms) | 2k +Count p50/p95 | 2k hits | 50k p50/p95 (ms) | 50k +Count p50/p95 | 50k hits |
|---|---|---|---|---|---|---|
| `throughput`（ascii-term） | 0.0078 / 0.0082 | 0.0120 / 0.0123 | 1,150 | 0.0573 / 0.0650 | 0.1079 / 0.1139 | 28,750 |
| `缓存穿透`（cjk-phrase 缓存,存穿,穿透） | 0.0123 / 0.0137 | 0.0222 / 0.0238 | 80 | 0.1902 / 0.1978 | 0.3775 / 0.4036 | 2,000 |
| `链路追踪`（cjk-phrase 链路,路追,追踪） | 0.0078 / 0.0082 | 0.0137 / 0.0142 | 50 | 0.0711 / 0.0802 | 0.1348 / 0.1494 | 1,250 |
| **`连接`（2 字 CJK → cjk-term）** | 0.0101 / 0.0111 | 0.0143 / 0.0154 | 1,068 | 0.0570 / 0.0837 | 0.1007 / 0.1560 | 26,912 |
| `GetNamedSecurityInfo`（camel-and 整体+4 拆分 AND） | 0.0109 / 0.0117 | 0.0183 / 0.0201 | 4 | 0.0149 / 0.0209 | 0.0241 / 0.0295 | 100 |
| **`GORM连接池`（ascii-term AND cjk-phrase）** | 0.0553 / 0.0790 | 0.1228 / 0.1916 | 4 | **1.2595 / 1.2899** | **2.4658 / 2.5318** | 100 |
| `v1.2.3`（sep-phrase v1,2,3） | 0.0046 / 0.0058 | 0.0077 / 0.0088 | 4 | 0.0108 / 0.0110 | 0.0197 / 0.0203 | 100 |
| `kb_store`（sep-phrase kb,store） | 0.0039 / 0.0040 | 0.0064 / 0.0068 | 4 | 0.0082 / 0.0087 | 0.0147 / 0.0152 | 100 |

读法：

- 最慢的是 `GORM连接池`（50k 1.26 ms）：它与高频 bigram `连接`（26,912 篇命中）做交集/短语，成本由**命中密度**而不是文档数决定——与 §9.4 的性能模型一致；即使这样也只有 p95 预算的 6.4%。
- 4 字 CJK 短语 `缓存穿透`（2,000 命中）0.19 ms，2 字 CJK `连接` 0.057 ms；都远低于预算。
- **`连接` 走 `TermQuery` 且不 panic**：`checks.twoCharCjkQueryUsesTermQuery=true`，shape 为 `cjk-term(连接)`；单元测试 `two_char_cjk_query_is_term_not_phrase` 也覆盖了"1 个 bigram 不构造 PhraseQuery"的 P0-09 守卫。
- `Count` 让每次检索大致翻倍（设计 §6.4 本来就是 TopDocs + Count 两次查询），50k 最坏 2.58 ms，仍低于 p50 预算 5 ms。

## 3. 与 docs/architecture.md §9.1 目标、原型 schema 0.358× 的关系

| 对比 | 数值 |
|---|---|
| 原型 schema（单 `content` 字段）索引比 | 0.358× 语料（§5.6/§9.4） |
| **设计 schema（本基准，Tantivy only）** | **0.4234×** 语料 |
| 相对原型 | **+18.3%**（0.4234 / 0.358 = 1.183） |
| §9.1 目标（Tantivy + 扫描侧车 + meta） | ≤ 2.0× |
| 按 §5.6 侧车"约 +1.0× 语料"、meta 约 +0.1× 推算 | ≈ **1.42–1.52×**（**侧车未在本基准内实测**） |

结论：

- 8 个 STRING+STORED 字段（含多值 tags）+ 3 个 positions 字段，比原型单字段只贵 **18%**，比 §9.1 预估的"+0.2–0.4×"还低（设计 §9.1 推算 1.6–1.8× 是偏保守的）。
- **没有超过 2.0×**，因此**不需要**先做 display/notes_scan 优化；即便侧车按 +1.0×、meta 按 +0.1× 满额计入，合计约 1.42–1.52×，仍有 0.48–0.58× 余量。
- 建库 3.58 s 是 30 s 预算的 11%；查询最坏 p95 1.35 ms 是 20 ms 预算的 6.4%（带 Count 2.58 ms 为 12.7%）。设计 schema 的多字段 + 字段权重 + positions 没有把任何一项推到预算边缘。

## 4. schema 与预处理的设计符合性（实测证据）

`schema-bench-*.json` 的 `checks.schema` 与 `preprocessExamples` 逐项记录：

- 字段总数 **11**：`path/project/tags/title_display/keywords_display/created/updated/type` = STRING｜STORED（`tags` 写多值），`title/keywords/body` = TEXT + `WithFreqsAndPositions`（**不 store**，tokenizer=`whitespace`）。断言在 `validate_schema()` 中，失败即 panic，不会静默跑偏。
- §5.6.1 预处理样例（运行时自检 + 单元测试，4/4 通过）：

| 输入 | 输出 token | 查询形态 |
|---|---|---|
| `缓存穿透` | `缓存 存穿 穿透` | `cjk-phrase(缓存,存穿,穿透)` |
| `连接` | `连接`（1 个 bigram） | **`cjk-term(连接)`** |
| `GetNamedSecurityInfo` | `getnamedsecurityinfo get named security info` | `camel-and(整体+4 拆分)` |
| `kb_store` | `kb store` | `sep-phrase(kb,store)` |
| `v1.2.3` | `v1 2 3` | `sep-phrase(v1,2,3)` |
| `GORM连接池` | `gorm 连接 接池` | `ascii-term(gorm) & cjk-phrase(连接,接池)` |
| `C++` | `c` | `ascii-term(c)` |
| `ＡＢＣ１２３` | `abc123`（NFKC） | `ascii-term(abc123)` |

- 语料保证 8 条查询都有命中：`throughput` 命中 28,750/50,000（刻意贴近原型 28,385 的高频最坏情况）；`连接` 26,912；`缓存穿透` 2,000；`链路追踪` 1,250；4 个样本查询各 100。三档全部 `zeroHitQueries=[]`。
- 文档数、段数也都做了运行期断言：`docsIndexed == docs`，合并后 `segments == 1`，全部 3 轮均成立。

## 5. RSS：本基准能说明什么、不能说明什么（唯一未闭环项）

测量口径：Linux 读 `/proc/self/status` 的 `VmRSS` / `VmHWM`，在**建库前 / 建库后 / 查询后**各取一次（§9.3 平台口径）。

| 阶段 | 2k | 10k | 50k | §9.1 daemon 稳态目标 |
|---|---|---|---|---|
| 建库前 | 7.3 MB | 20.2 MB | 82.8 MB | — |
| 建库后 | 25.7 MB | 49.0 MB | 113.3 MB | — |
| 查询后 | 25.9 MB | 45.8 MB | 104.5 MB | ≤80 MB（50k） |
| 峰值 HWM | 26.8 MB | 50.7 MB | 129.4 MB | — |

**不能据此判定 §9.1 的 RSS 预算通过或不通过**，原因（JSON 里 `rssNote` 同步记录）：

1. 本 harness 在内存里持有整份合成语料（建库前/后两项因此含 ≈30 MB@50k），真实 daemon 重建是流式预处理，不持有全量语料。
2. 查询后 104.5 MB 里包含重建阶段 writer（200 MB 预算的 arena）与预处理临时分配留下的**allocator 保留内存**（HWM 129.4 MB > RSS 104.5 MB 即证据）；§9.1 的口径是 daemon `ready` 并稳定 2 s 后的稳态 RSS，含常驻 writer（50 MB 预算）+ SQLite sidecar 页缓存 + tokio/rmcp 运行时，不含重建临时占用。
3. Tantivy 索引页是 mmap page cache，被触碰后才计入 VmRSS，和"索引大小上界"不是线性关系。

→ 这一项必须由 **P0 #2（daemon e2e）+ #12（daemon RSS 采样）** 在真实 daemon 里实测；本基准只提供"重建+查询会让进程 RSS 抬到约 100 MB 量级、且 malloc 不立刻归还 OS"的警示信号。若 daemon 稳态确实超 80 MB，优先怀疑 allocator 保留而不是语料本身（可评估 `malloc_trim` / 换 mimalloc / 重建后释放 reader-writer 资源）。

## 6. 失败 / 未完成 / 范围外（诚实清单）

1. **RSS 预算未闭环**（见 §5）：50k 本 harness 104.5 MB > 80 MB 目标，但口径不是 daemon 稳态，不能当"超预算"结论，也不能当"通过"结论。
2. **扫描侧车 `notes_scan` 未建**：`index/语料 ≤2.0×` 只实测了 Tantivy 部分（0.4234×）。§5.6 引用的侧车"约 +1.0× 语料"是研究期实测值，未在本基准复测；meta.db 的 ~0.1× 同样是推算。因此 2.0× 的完整判定还需要一次"Tantivy + 侧车"合并基准。
3. **ASCII 前缀查询未纳入**：tantivy 0.27 无 `PrefixQuery`（设计允许用 `PhrasePrefixQuery` 单 term 或 `RangeQuery`），本基准只测 term/phrase 主路径。对 ASCII 单词查询，实测延迟是**偏乐观的下界**（前缀扩展会额外扫 term 字典）。
4. **`tags` 过滤路径未实测**：本基准只保证 `tags` 不进打分（符合 §6.4），但"任一 tag 命中过滤"的布尔查询成本没测。
5. **只测了 WSL2（ext4）**，§7 #1 要求 Windows+WSL 两侧各 3 次；Windows 侧（NTFS + Windows mmap/IO 行为）仍是缺口。
6. **语料是合成的**：词表小、文档长度均匀（≈613 B）、无删除/更新（无 tombstone）、无 8 MiB 大正文、无真实中文词分布。§9.4 已说明小词表会让绝对延迟偏乐观；真实 50k 笔记词表更大，**延迟需按真实语料再核**。同样，`Count` 在有 tombstone 后会退化（研究期 0.0004 → 0.0424 ms），本基准无删除，是最优路径。
7. 单字 CJK / emoji / 子串兜底、列表分页、CLI 热态、启动到 ready 等其余 §7 项不在 #1 范围。
8. 2k/10k 档在 commit 后只有 2/3 段，收尾显式合并到 1 段；因此 2k 的 `indexBytesBeforeMerge` 与最终值差异来自段开销，不是索引内容差异。

## 7. 复现

```bash
# 在 WSL2 Ubuntu-22.04（已装 rustc 1.100.1，cargo 用 rsproxy sparse 源）
bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh          # 2k + 10k + 50k，每档 3 个独立进程取中位
bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh test     # cargo test --release（4 个预处理/查询形态单测）

# 单档手动跑：
export CARGO_TARGET_DIR=/tmp/grain-bench-target
cd /mnt/e/M/Rust/grain/preflight/bench && cargo build --release
/tmp/grain-bench-target/release/grain-schema-bench \
  --docs 50000 --seed 20261205 --reps 1 --out /tmp/rep0.json
python3 scripts/merge_reps.py results.json /tmp/rep0.json /tmp/rep1.json /tmp/rep2.json
```

规模/耗时：三档共 9 个 benchmark 进程，50k 单进程约 7.5 s（建库 3.3 s + 8 查询 × 25 样本 × 2 次采样 ≈ 4 s）；全部 release 构建。

## 8. 产物

| 文件 | 内容 |
|---|---|
| `preflight/results/schema-bench-2k.json` | 2,000 篇，3 轮，正式值 = buildMs 中位轮 |
| `preflight/results/schema-bench-10k.json` | 10,000 篇，同上 |
| `preflight/results/schema-bench-50k.json` | 50,000 篇，同上（含 Go/No-Go 关键数字） |
| `preflight/results/BENCH_SUMMARY.md` | 本文件 |
| `preflight/bench/Cargo.toml` + `src/main.rs` | benchmark（设计 schema v1 + §5.6.1 预处理 + §6.4 查询构造 + RSS/JSON 输出 + 单测） |
| `preflight/bench/scripts/run.sh` | 一键构建 + 3 进程 × 3 档 |
| `preflight/bench/scripts/merge_reps.py` | 3 轮合并、按 buildMs 取中位、保留 `reps` 全量 |

JSON 关键字段（三份都有）：`docs / corpusBytes / indexBytes / indexBytesPerCorpusByte / buildMs / buildMsPerDoc / segments / queries[{name,shape,p50Ms,p95Ms,p50MsWithCount,p95MsWithCount,totalHits}] / rssKb{beforeBuild,afterBuild,afterQuery} / rssHwmKb / schemaFieldCount / builtWith / generatedSeed / env{rustc,cpu,os} / note / repsCount / medianRep / reps / checks`。

## 9. Go/No-Go 建议

**Go（有条件）**：

- 设计 schema 的 **索引体积（0.4234× vs 2.0×）、建库（3.58 s vs 30 s）、查询（最坏 p95 1.35 ms vs 20 ms；带 Count 2.58 ms）** 三项均通过，且余量都在 5–10 倍以上。设计 schema（多字段、positions、字段权重、8 个 STORED）相对原型只增加 18% 索引体积，**触发不了 §9.1 的"先做设计优化"条件**。
- 2 字 CJK 查询用 `TermQuery`、不构造 1-term `PhraseQuery`、不 panic，已在运行与单测双重覆盖（P0-09 / 验收 14 的主路径部分）。

放行时请把以下记为**待补**（不阻塞 P0 开工，但阻塞"§9.1 已达成"的对外表述）：

1. daemon 内实测 50k 稳态 RSS（本基准唯一红灯风险项，口径不同）。
2. 加测扫描侧车后的 `index/语料` 合计（当前 0.4234× 只是 Tantivy 部分）。
3. Windows 侧同口径基准（§7 #1 要求的另一半）。
4. 真实语料（非合成）复核查询 p95 与词表规模影响。
