# Grain 架构设计

| 项 | 值 |
|---|---|
| 文档版本 | 2.1（Rust 实现版 / 评审修订） |
| 状态 | 设计定稿（评审修订后，待实现） |
| 更新日期 | 2026-12-05 |
| 适用平台 | Windows 11 x64、Linux x64 |
| 实现语言 | **Rust stable**（实测 1.100.1）；单二进制分发 |
| 文档约定 | MUST / SHOULD / MAY 表示强制程度；【目标】= 验收预算（§9）；实测数据见附录 C |

> **位置与阅读**：本文是完整设计事实源；5–10 分钟概览见 [00-overview.md](00-overview.md)，文档索引见 [README.md](README.md)。文中 `§x.y` 编号保持原样，可按编号跳读；验证与报告在 `../preflight/` 与同目录其它报告。

---

## 0. 文档说明

- **读者**：实现者、评审者、后续维护者。
- **目标**：本文是 Grain 唯一的设计事实源。接口、数据格式、安全边界冲突时以本文为准；实现与本文冲突时先改本文再改代码。
- **术语**：见附录 B。文中"条目"指密码库条目；"对象"指内容寻址存储中的原始字节块；"代际"指检索索引的版本目录；"段（segment）"指 Tantivy 索引内的不可变分段。
- **范围**：从零设计的全新项目，不继承任何既有数据格式或命令行契约。
- **修订**：v2.1 的评审修正条目见附录 E；实测与外部 API 核对状态见附录 C。凡是标【目标】的数字都未直接实测，不得当作已验证事实引用。

---

## 1. 项目定位与范围

### 1.1 一句话定位

Grain 是**单用户、本地优先、面向 AI 的个人知识库**：**人只读，AI 通过 MCP 全权写入**笔记与密码条目。

### 1.2 产品形态

| 形态 | 说明 |
|---|---|
| `grain` 二进制 | 同时提供 CLI 子命令与常驻服务（`grain daemon start`），单文件分发 |
| 常驻服务 | 每个数据目录一个进程，唯一持有数据状态；只监听 `127.0.0.1` 与本机 IPC |
| MCP 接入 | **Streamable HTTP** 与 **stdio** 两种传输，工具集相同 |
| 数据 | `notes/*.md`（明文 Markdown）+ `secrets/*.md`（逐条密文）；检索索引可重建；审计、回收站、分享与备份数据不可重建 |

### 1.3 设计目标

1. **AI 写入闭环**：写、改、删、改名、检索、读取在单次请求内保持一致；失败不产生"半写"。
2. **数据可恢复**：Markdown 可被任何工具读取；索引可随时重建；删除与覆盖有回收站；密钥可离线备份。
3. **低资源占用**：常驻内存、检索延迟与索引体积有明确预算（§9），由 Rust + Tantivy 支撑。
4. **零运行时依赖**：Windows/Linux 各一个静态二进制；只有 git 同步需要系统 `git`（可选能力）。
5. **本机安全**：密钥不落日志/索引/备份；敏感文件权限最小化；明文读取可审计。
6. **契约可验证**：CLI/MCP/错误码/数据格式由代码常量单一生成，文档与实现有对照测试。
7. **内容面向 AI**：笔记由 AI 写入、由 AI 读取，检索优化目标是精确词/标识符/短语召回；不做拼写纠错、词干化、同义词或人类模糊输入容错。

### 1.4 非目标

| 不做 | 原因 |
|---|---|
| GUI / 桌面端 / 托盘 / 安装器 | 本阶段只做 CLI + 常驻服务 |
| macOS | 仅支持 Windows 11 x64 与 Linux x64 |
| 云服务、账号体系、多人协作 | 单用户本地优先 |
| 向量检索 / embedding / 本地 LLM | 检索用全文索引，不引入模型 |
| MCP SSE 长连接模式 | 只做 Streamable HTTP（JSON 响应）+ stdio |
| 移动端、浏览器扩展、插件系统 | 超出范围 |
| 自研 git 协议 | 同步直接调用系统 `git` |

### 1.5 平台与测试环境

- 产品平台：**Windows 11 x64、Linux x64**。
- 测试环境：Windows 本机 + **WSL2 Ubuntu 22.04**。
- WSL 限制：数据目录 MUST 位于 Linux 原生文件系统（ext4，如 `/root`、`/tmp`）。放在 `/mnt/*`（9p/drvfs）会导致文件监听、Unix socket、POSIX 权限全部失真，不作为有效测试。
- 工具链：Rust stable（实测 1.100.1）；Windows 目标 `x86_64-pc-windows-gnu`（MSVC 亦可）与 Linux `x86_64-unknown-linux-gnu`/`musl`。

### 1.6 V1 范围

**V1 包含**：CLI + daemon + MCP（Streamable HTTP + stdio）；笔记/检索/索引/监听/漂移；vault/审计；git 同步；备份导出/导入（**含 >2 GiB 分包**、**离线 `--curate/--resume`**）；分享出站/入站/暂存/审查/合并；中文检索（**CJK bigram**）；`doctor`/`drift`/`trash`/`disk`/`audit`/`skill`/`bench`。

**V1 不做**：

| 不做 | 说明 |
|---|---|
| GUI / 桌面端 / 托盘 / 安装器 / 自动更新 | 只做 CLI + 常驻服务；zip 分发 |
| macOS | 仅 Windows 11 x64 / Linux x64 |
| 云服务 / 账号 / 多人协作 | 单用户本地优先 |
| 向量检索 / embedding / 本地 LLM | 只用全文索引 |
| MCP SSE 长连接 | 只做 Streamable HTTP（JSON）+ stdio |
| MCP 2026-07-28 之前的协议 | 旧客户端报协议错误，不做 session 兼容 |
| 移动端 / 浏览器扩展 / 插件系统 | 超出范围 |
| 自研 git 协议 | 调系统 `git` |
| CLI 人工写笔记/密码 | 产品定位：人不直接新建/编辑笔记与密码条目；内容写入只经 MCP 工具，以及显式的恢复/导入/合并命令（`trash restore`/`drift restore`/`backup import`/`share merge`），不提供手写正文的 CLI 命令 |
| `vault list` 的 project/tags 过滤 | 字段在加密载荷内，索引不存 |
| 中文词表分词（jieba / lindera） | 实测纯 jieba 丢子串、混合方案 +33.5 MiB/索引 1.38×，V1 不引入；后续再评估（见附录 C） |
| 兜底侧车降本（仅 ASCII / 压缩） | **待评估，未纳入 V1**（见 §14 R11） |

**V1 做但默认关闭/有条件**：git 同步（`sync.backend=none`）、持久解锁会话（`vault.persistSession=false`）、对象 zstd（`storage.zstdObjects=false`）、子串兜底 `auto` 仅 ≤15000 篇（50k 用 `always`/600 ms）、严格版本号字面匹配需候选后过滤、无空格文字（泰/老挝/高棉）未单独优化。

---

## 2. 设计原则

| # | 原则 | 理由 |
|---|---|---|
| G1 | Markdown 是唯一事实源 | 任何工具可读、可迁移；索引与元数据均可重建 |
| G2 | 权威与缓存分离 | 检索索引损坏/丢失不影响"哪份字节是权威的" |
| G3 | 单写者 | 一个数据目录只有一个进程持有状态，避免索引与文件竞争 |
| G4 | 写入先落意图日志（intent） | 崩溃或索引失败后可前滚/回滚，不靠猜 |
| G5 | 索引失败不回滚已落盘的文件 | Markdown 已成功写入即算写入成功，索引可后补 |
| G6 | 监听不得把"未完成事务"当外部改动 | 否则合法写入会被反向还原（数据丢失） |
| G7 | 诚实检索 | 无结果必须显式说明"检索是否完整"；只有完整检索才返回"知识库没有"，索引不完整必须显式标记 |
| G8 | 密钥与明文不落地 | 不进日志、错误、索引、备份、git、分享包 |
| G9 | 密文 AAD 绑定相对路径 | 改路径必须解密后重加密，禁止搬迁密文 |
| G10 | 默认只加不覆盖 | 覆盖必须显式决策；破坏性操作必须二次确认 |
| G11 | 删除可恢复 | 删除/覆盖先进回收站，保留期与容量可配 |
| G12 | 恢复/回滚是单一受保护状态机 | 全程持写锁 + 维护门 + 暂停监听，失败也留在窗口内完成 |
| G13 | 健康检查只读，修复必须显式 | `doctor`/`status` 不修数据；修复只经明确命令 |
| G14 | 契约单一来源 | 命令树、工具表、错误码由代码常量生成，文档/帮助/CI 共用 |

---

## 3. 技术选型

### 3.1 选型表

| 领域 | 选型 | 版本/约束 | 说明 |
|---|---|---|---|
| 语言 | Rust | stable（实测 1.100.1） | 单二进制、无 GC、静态链接 |
| 全文索引 | `tantivy` | 0.27.x | Lucene 式段索引；默认 block-WAND top-k 剪枝；`whitespace` 分词 + positions |
| SQLite | `rusqlite`（`bundled`） | 最新 stable | 权威库/元数据/扫描侧车；bundled 编译 C SQLite，运行时无系统依赖 |
| 异步运行时 | `tokio` | 1.x | daemon、HTTP、IPC、文件监听；写操作由单 writer 任务串行 |
| HTTP | `axum` + `hyper` + `tower` | 0.8 / 1.x | 仅回环 HTTP；无 TLS 需求 |
| MCP | `rmcp` | 3.12.1（官方，Apache-2.0） | 提供 `transport-io`（stdio server）与 `transport-streamable-http-server`（含 session/stateless 配置） |
| CLI | `clap` | 4.x | 子命令树、帮助、`--json` |
| 加密 | `aes-gcm`、`argon2`、`hkdf`、`sha2`、`zeroize` | RustCrypto 最新 stable | AES-256-GCM、argon2id、HKDF-SHA256 |
| 系统钥匙串 | `keyring` | 4.1+（`v1` 默认 feature 自 4.1.0 起；4.0.x 无 feature） | Windows Credential Manager / Linux Secret Service；默认 `v1` feature 已含原生后端；如需显式指定，feature 名是 `windows-native-keyring-store` / `zbus-secret-service-keyring-store`（**不是** 3.x 的 `windows-native`/`sync-secret-service`）；WSL/headless Linux 通常没有 Secret Service default collection，只能降级进程内会话；仅作缓存 |
| 文件监听 | `notify` | 9.x | `RecursiveMode::Recursive` 处理子目录；忽略规则与 watch 数量上限自己控制 |
| zip | `zip` | 9.x | 确定性写出：条目顺序、固定时间戳、固定权限都要**显式设置**（`zip` 默认时间戳是当前时间）；读端支持 Zip64 |
| git | 系统 `git` 子进程 | 2.x | 不引入 libgit2；不修改用户全局配置 |
| Windows 平台 | `windows` crate | 最新 stable | ACL、`ReplaceFileW`、命名互斥、长路径 |
| 单实例 | `fs4`/`fslock` + Windows 独占文件锁 | — | Linux `flock`；Windows 用 `daemon.lock` 的独占文件锁（`CreateFileW` share mode 0 / `LockFileEx`）；命名 mutex 仅快速提示 |
| 文本归一化 | `unicode-normalization` | 0.1.x | NFKC |
| JSON | `serde` + `serde_json` | 1.x | 控制文件、RPC、MCP schema |
| 错误 | `thiserror` + 统一错误码映射 | — | 稳定 `E_*` 集合 |
| 日志 | `tracing` + `tracing-subscriber` | 0.1 / 0.3 | JSON/文本日志，统一脱敏 |
| 时间 | `time` | 0.3.x | UTC RFC3339；避免引入额外时区依赖 |

### 3.2 关键选型结论（原型验证）

> **口径警告（重要）**：除注明外，本节所有 Tantivy 数字都来自**原型 schema**（`content` 单 TEXT 字段 + `path`/`id` STORED；见附录 C），**不是** §5.6 的设计 schema（`title`/`keywords`/`body` 三个 positions 字段 + 8 个 STORED 字段 + 字段权重 + tags 过滤）。它们只用于引擎横向对比与可行性判断；设计 schema 的索引体积、建库耗时、查询延迟与命中数 MUST 在 P0 用 `grain bench` 复测（§9.1 校准政策）。同理，二进制体积、增量构建、crates 数来自原型报告文字，研究目录没有归档产物（附录 C 已标注证据等级）。

1. **Rust + Tantivy 检索性能**（50,143 篇 / 30,511,627 B 混合中英语料，limit=20，25 采样；**原型 schema**，见上方警告）：
   - 高频英文词 `throughput`（28,385 命中）p50 **0.024 ms**、p95 0.027；`transaction` 0.027/0.041；
   - CJK 精确短语 `缓存穿透` p50 **0.157 ms**、`链路追踪` 0.151；
   - 中英混合 `GORM连接池` 0.006 ms、标识符 `GetNamedSecurityInfo` 0.002 ms；
   - **6/6 查询命中数与 FTS5/Bleve 完全一致**（28,385 / 28,563 / 1,220 / 1,205 / 50 / 50）。
2. **索引与资源**（原型 schema）：Tantivy 索引 **10.93 MB（0.358× 语料）**、建库 **2.31 s**（其中预处理 1.51 s）；50k 索引稳态 RSS 4.66 MiB（查询后 6.50，建库峰值 38.3）；最小二进制 8.86 MB（strip 6.32），Windows GNU 18.05 MB（strip 11.48）且 `.exe` 跑通，Linux musl 8.64 MB（二进制为报告文字记录，无归档 size 日志）。
3. **为什么快**：Tantivy 0.27 的 Boolean `term-union`/`term-intersection` 在 sum 组合下使用 `block_wand`/`block_wand_intersection` 做 top-k 剪枝（`Other` 回退普通 scorer；普通单 term 不存在该路径；0.27 新增 conjunctive block-max pruning 与 single-scorer Block-Max WAND，源码 `boolean_weight.rs` 等）；没有 SQL JOIN/物化。注意 0.024 ms 是"剪枝后的 top-k"，不是全量扫描 28k；`Count` **仅在该段无删除时**读 `doc_freq`（O(1)），Grain 每次 update/delete 都产生 tombstone，常态是扫描匹配集（独立 5 万文档计数实验、非上述语料：0.0004→0.0424 ms），所以不能当扫描成本、也不能当免费。
4. **中文分词**：Tantivy **不自带**中文分词；核心只注册 `raw/default/en_stem/whitespace`，`default` 会把整个中文 run 当 1 个 token，`NgramTokenizer(2,2)` 会把英文/标点切碎。**V1 采用应用层 CJK bigram**（索引 10.93 MB、p50 0.005–0.155 ms、召回/精度 1.000、RSS 4.55 MiB）。
   - jieba 实测记录（**未纳入 V1**）：纯 jieba 索引 7.58 MB，但 `接池` 召回 0.000（780 篇全丢）；jieba 词 + bigram 混合索引 15.04 MB、p50 0.26–0.62 ms、召回 1.000、词典常驻 +33.5 MiB。评估结论：V1 **不引入**（成本明确为 +33.5 MiB/索引 1.38×；词级相关性收益未评测/未量化），后续再评估；详见附录 C。
5. **MCP**：`rmcp 3.12.1` 提供 stdio server 与 Streamable HTTP server；`StreamableHttpServerConfig` 支持 `legacy_session_mode`（**默认 true**，旧协议会建 session；Grain 必须显式设 false）、`json_response`（默认 false）、`max_request_body_bytes`、`allowed_hosts`、`stateless_protocol_metadata_required`；协议版本通过 `ServerHandler::supported_protocol_versions` 收窄；2026-07-28 起无 `initialize`/session，版本/能力在每请求 `_meta` 中声明（规范与 docs.rs 已核对，附录 C）。
6. **交叉编译**：`cargo build --target x86_64-pc-windows-gnu` 与 `x86_64-unknown-linux-musl` 均产出可运行二进制（报告文字记录，构建日志有残留、运行冒烟无归档）；需要对应链接器（mingw-w64 / musl-gcc）。生产仍建议 Windows/Linux 各自原生构建 + CI 冒烟。
7. **构建代价**：冷构建 113 s（最小程序）/209 s（全部 bench）、约 150–170 crates（原型记录 153；含可选 jieba 的 `Cargo.lock` 为 172 个 package）、增量 10–13 s（增量数字为报告文字，无归档日志）；这是相对 Go 的主要退步，计入 CI 预算。
8. **平台坑**（对策见 §14 与 §8）：Windows ACL/长路径/被打开句柄下的替换需要 `windows` crate 封装；Tantivy 无 positions 时 `PhraseQuery` 直接报错（schema 必须一次建对）；默认 `LogMergePolicy` 的 `min_num_segments=8`，分批 commit 的少量段不会自动合并，需要显式 `merge`。

### 3.3 为什么不选其他方案

| 方案 | 实测/事实 | 结论 |
|---|---|---|
| SQLite FTS5 | 同语料高频词 103 ms；其 6.6 ms 是"count 探针 + `ORDER BY rowid DESC`"（最新写入优先）路由，**不是内容 recency**（mtime recency 实测 74–80.5 ms，报告明确不可用），且该路由丢相关性；索引 66.6 MB（含 raw） | 作为历史基线，不采用 |
| Bleve（Go） | 同语料高频词 3.87 ms、CJK 2.47 ms；索引 50.6/85.5 MB；+19.9 MB 二进制、27 依赖 | 若坚持 Go 可选，但落后 Tantivy 15–161× |
| Tantivy 接入 Go（cgo/sidecar） | 性能最好，但破坏 `CGO_ENABLED=0`/单二进制/交叉编译 | 否决；改 Rust 后原生接入 |
| Lucene（JVM）/ Meilisearch / Typesense / Quickwit | 需 JVM 或独立服务/端口 | 不符合本地优先单二进制形态 |

---

## 4. 总体架构

### 4.1 进程模型

```
[AI 客户端 · HTTP]  ──POST /mcp（Bearer）───────────┐
[AI 客户端 · stdio] ──stdio──> [grain mcp stdio] ──┴──> [grain daemon（唯一写者）]
                                                         ├─ authority.db（权威，SQLite）
                                                         ├─ index/<gen>/（Tantivy + meta.db，缓存）
                                                         ├─ vault（DEK 仅内存）
                                                         ├─ audit / watch / sync / recovery
                                                         └─ 监听：IPC + 127.0.0.1:<port>
[grain CLI] ──本机 IPC（OS 身份）───────────────────────┘
```

- **CLI 不打开数据库**：只做参数解析与 IPC 调用。
- **stdio 代理不打开数据库**：用 `rmcp` client 连 daemon 的 `/mcp`，工具列表启动时镜像。
- **AI 客户端**通过 HTTP 或 stdio 使用同一套工具与同一份状态。
- 运行时：单进程 `tokio` 多线程；**写操作由单一 writer 任务串行**（`mpsc` 命令队列），长操作持写锁/维护门。
- **阻塞引擎边界**：Tantivy 的 add/commit/merge/reload、rusqlite、fsync、zip、git 都是阻塞调用，MUST 放进 `spawn_blocking` 或专用阻塞线程池，通过 `mpsc`/`oneshot` 回执给 async 调用方；不得直接在 tokio worker 上执行，否则 50k 重建会占满工作线程、HTTP/IPC 全部排队。

### 4.2 组件职责（workspace）

```
grain/
├── Cargo.toml                  # workspace
├── crates/
│   ├── grain/                  # 二进制：CLI + daemon + stdio 代理（clap 子命令）
│   ├── grain-core/             # 领域层
│   │   ├── config/             # 数据目录、settings、受限权限
│   │   ├── notes/              # frontmatter、slug、路径守卫、原子写
│   │   ├── authority/          # SQLite 权威库、对象存储、intent、回收站
│   │   ├── index/              # Tantivy schema/写入/代际重建/健康状态
│   │   ├── search/             # 查询构造、预处理、摘要、兜底
│   │   ├── watch/              # notify 递归监听、防抖、对账、漂移
│   │   ├── vault/              # 信封加密、wraps、会话、agent、条目
│   │   ├── audit/              # JSONL 审计、轮转、哈希链
│   │   ├── sync/               # git 子进程、调度、信任、状态
│   │   ├── backup/             # zip+manifest、merge/replace、journal
│   │   ├── share/              # 清单、密钥、校验、暂存、审查、合并
│   │   └── recovery/           # 唯一恢复状态机
│   ├── grain-server/           # HTTP、IPC、MCP（http/stdio）、鉴权、stdio 代理
│   ├── grain-cli/              # 命令树、输出、退出码、IPC 客户端
│   └── grain-bench/            # 内置基准（语料、指标、基线比较）
├── docs/  research/  testdata/
```

依赖方向：`grain → grain-cli/grain-server → grain-core`；`grain-core` 不反向依赖 server。平台相关代码集中在 `grain-core::platform`。

### 4.3 启动与退出顺序

**启动**：
1. 解析配置与数据目录（只读；文件缺失用默认值，不创建）。
2. 确保 `<data-dir>/.grain/` 存在：创建运行期目录（锁、日志、settings 等）并施加受限权限；**不创建** `notes/`/`secrets/` 用户骨架（§4.6）。
3. 取得单实例锁（失败 `E_LOCKED`）。
4. 打开 `authority.db`（不存在则初始化 schema v1）。
5. 建立单 writer 任务、写锁、维护门；监听尚未启动，维护门的"暂停监听"为 no-op。
6. 定位/打开索引代际（`index/current` 不存在或缺目标目录时标记"需构建"）；比较 `search.nfkc`/`search.asciiIdentifierSplit` 与索引 `builtWith`，不一致时置 `pending`、`suggestedAction=index_rebuild`。
7. 执行 `recovery.run`：意图前滚/回滚 → 同步窗口 → 备份现场 → 分享出站现场 → 合并现场报告 → 索引 pending/需构建的一次性修复（§6.13）。
8. 打开 vault 元数据与审计：审计随 `Engine` 初始化打开并完成启动修复（末行半行截断/补换行；结构化 `audit.repair` 事件在 daemon 日志 sink 安装后、发布 `ready` 前写入 `daemon.log`，仍保证在 `ready` 前；顺序变化无数据依赖，只让 fail-closed 更早生效）。审计打开/修复失败**不阻塞** `ready` 或 notes/search 读取，只使审计 fail-closed（§10.3）。vault **不做交互式解锁**；若钥匙串存在未过期缓存且 `vault-state.json.lockPending=false`，只在首次 secrets 访问时惰性恢复（§6.6）。
9. 绑定本机 IPC 与 HTTP 监听；原子写 `daemon.json`（含 `protocolVersion`）。
10. `/health` 的 `ready` 从此刻起为 true（监听已可用）。
11. 启动对账（recovery 之后的 notify 快扫/二轮对账与索引修复）必须在 `daemon.startTimeoutSeconds` 内完成：完成时 `indexReady=true`；若超时仍未完成，daemon MUST 转入 `degraded`、`ready=false`、`indexReady=false`，业务写返回 `E_BUSY`，读继续用已打开的旧代际，health/status/doctor 给出修复动作（`grain daemon restart` / `grain index rebuild`），不得长期以 ready 谎报成功。预算内完成则行为不变。
12. 启动 notify 监听与同步调度（`sync.backend=git` 时）。

**退出**（预算 5 s；超预算时记录 `shutdown.drain_timeout` 并强制退出，由下次启动的 `recovery.run` 收敛）：
1. 停止接受新请求（HTTP `/mcp` 返回 503 `E_BUSY`）。
2. 关闭 HTTP 与 IPC 监听（在途读请求失败；已入 writer 队列的写继续按序处理）。
3. 停止同步调度，等待在途 git 操作（有界，`sync.opTimeoutSeconds`）。
4. 暂停并停止文件监听；等待 writer 队列排空（有界 3 s）。
5. 关闭 vault（清零内存 DEK，不删除钥匙串条目）。
6. Tantivy writer 提交/关闭，关闭权威库。
7. 写 `daemon.json`（`pid:null`）、释放单实例锁。

### 4.4 单实例

- **权威互斥：OS 独占文件锁**。Windows 对 `.grain/daemon.lock` 以 `CreateFileW`（`dwShareMode=0`）或 `LockFileEx` 持独占锁；Linux 对同一文件 `flock(LOCK_EX|LOCK_NB)`。锁文件内容写 pid 与启动时间，进程结束/崩溃由 OS 自动释放（跨会话也有效）。
- `CreateMutexW` 命名互斥只作为**快速提示**（名字含数据目录路径哈希）：可见到同名 mutex 就直接给 `E_LOCKED` 提示，但**不以它作为权威判定**；win32 命名对象默认 per-session（RDP/服务会话下彼此不可见），且恶意进程可抢先创建。
- 失败返回 `E_LOCKED`，消息说明"该数据目录已有 Grain 在运行"并给出 `daemon status` 提示。
- 不通过监听端口占用表达单实例（端口可被无关进程占用，语义不同）。
- 威胁模型不承诺防御同用户恶意进程（§8.1）；独占文件锁解决的是并发启动/崩溃残留，不是恶意抢锁。

### 4.5 数据流

| 场景 | 路径 |
|---|---|
| AI 写入 | MCP 写工具 → IPC/HTTP → writer 任务 → intent → 文件 → authority → Tantivy/scan |
| AI 检索 | `kb_search` → Tantivy reader（mmap）→ 命中后从对象取摘要 |
| 外部改动 | notify → 防抖 → 先查 intent → 判定漂移 → 留证 → 用对象还原 |
| 同步 | 写入/合并 → 静默计时 → git commit；周期 fetch/pull/push |
| 分享 | 筛选 → 独立分享仓库 + 快照密钥 → 导出/推送；入站 → 暂存 → 审查 → 合并 |

### 4.6 首次运行与后台派生

| 场景 | 行为 |
|---|---|
| 数据目录不存在 | `daemon start`/`daemon ensure` 创建 `<data-dir>/.grain/`（锁、状态、token、日志），**不创建** `notes/`/`secrets/` 骨架 |
| 第一次写操作 | 惰性创建 `notes/`、`secrets/`、`.gitignore`；只读命令不创建用户骨架 |
| token 首次生成 | 第一次成功启动 daemon 时生成 32 B 随机数（64 个十六进制字符），原子写入 `.grain/token`，权限 `0600`/Windows ACL 仅当前用户，并复核 |
| 后台派生 | `daemon start` 以 Windows `DETACHED_PROCESS \| CREATE_NEW_PROCESS_GROUP` / Linux `setsid` 启动子进程；stdout/stderr 重定向到 `.grain/daemon.log`；父进程轮询 `/health` 直到 `ready`（预算 `daemon.startTimeoutSeconds`，默认 120 s；首次重建索引/恢复现场会耗时更久，见 §9.1） |
| 前台调试 | `daemon start --foreground` 不派生，日志写 stderr |
| 启动失败 | 输出可操作错误（端口占用/锁占用/权限/配置非法）并退出 3；`daemon logs` 可查看 |
| 环境变量 | `GRAIN_HOME` 指定数据目录；`--data-dir` 优先于环境变量 |

只读命令（不创建用户骨架）：`notes list/get/search`、`index status`、`doctor check`、`settings get`、`mcp info`、`vault status/list/get`、`sync status/doctor`、`share list/status`、`drift list/show`、`trash list`、`disk usage`、`audit tail/summary`、`skill`。这些命令仍可能启动 daemon，从而创建 `.grain/` 运行期目录（不属于用户骨架）。

---

## 5. 存储设计

### 5.1 数据目录

```
<data-dir>/
├── notes/<project>/<slug>.md            # 笔记（事实源，明文）
├── secrets/<slug>.md                    # 密码条目外壳 + 密文块
├── secrets/.vault/                      # vault 元数据与密钥包装
│   ├── meta.json
│   └── wraps/<wrapId>.json
├── .gitignore                           # 内容：.grain/
├── .gitattributes                       # 内容：* text eol=lf（sync init 创建/补齐）
└── .grain/                              # 元数据与派生数据（不进 git）
    ├── daemon.lock                      # 单实例锁
    ├── daemon.json                      # 运行状态记录
    ├── token                            # HTTP MCP 访问 token（受限权限）
    ├── daemon.log(.1..N)                # 运行日志（轮转）
    ├── settings.json                    # 本地设置
    ├── authority/
    │   ├── authority.db                 # 权威记录 + 意图 + 回收站（SQLite）
    │   └── objects/<xx>/<sha256>        # 内容寻址对象（可 zstd 压缩）
    ├── index/
    │   ├── current                      # 当前代际指针（纯文本）
    │   └── <gen>/                       # 一代索引
    │       ├── tantivy/                 # Tantivy 索引目录（段、meta.json）
    │       ├── meta.db                  # 扫描侧车 + 构建配置（SQLite）
    │       └── health.json              # 索引健康/构建信息
    ├── audit.jsonl(.1..N)               # 审计日志
    ├── drift/<ts>/                      # 漂移留证（保留期可配）
    ├── backup-restore/<restoreId>/      # 备份导入现场
    ├── backup-<ts>/                     # replace 前旧数据（永不自动删除）
    ├── sync-state.json                  # 同步运行期状态
    ├── vault-state.json                 # 密码库锁定意图/失败状态（见 §6.6）
    ├── known_hosts                      # SSH 主机信任（仅显式信任写入）
    └── shares/
        ├── outbound.json                # 出站分享登记（见 §5.13）
        ├── outbound/<snapshotId>/repo/  # 独立分享仓库
        ├── keys/<keyId>.key             # 快照密钥（32 字节）
        └── staging/<key>/<version>/     # 入站暂存快照（key 见 §6.10）
```

- 数据目录解析顺序：`--data-dir` > `GRAIN_HOME` > `%USERPROFILE%\Grain`（Linux `$HOME/Grain`）。
- `GRAIN_HOME` 必须是绝对路径；`--data-dir` 相对路径按当前工作目录解析。
- 首次**写**操作才创建用户骨架（`notes/`、`secrets/`、`.gitignore`）；只读命令不创建用户骨架。
- `.grain/` 不进 git；其中**不可重建**的有：`authority/`（权威记录+对象）、`audit.jsonl`、`drift/`、`backup-<ts>/`、`backup-restore/`、`shares/`、`vault-state.json`、`settings.json`（人工配置）；**运行期/可重置**的有：`daemon.lock`、`daemon.json`、`daemon.log`、`token`（重置后旧客户端需重读）、`sync-state.json`、`known_hosts`（重置后需重新 `sync trust-host`）；`index/` 是缓存，可由权威重建。
- 本机机密/关键数据：`token`、`authority/`、`shares/keys/`、`secrets/`、`secrets/.vault/`、agent 材料目录；权限受限且不得进入日志。

### 5.2 笔记格式

```markdown
---
title: GORM 连接池泄漏排查
project: grain
type: experience
tags: [gorm, postgres]
keywords: [connection pool leak, MaxOpenConns, 连接耗尽]
created: 2026-12-04
updated: 2026-12-04
---

正文 Markdown。
```

规则：
- 必填：`title`、`project`、`keywords`（至少 1 项）。
- 正文 ≤8 MiB（超过 `E_INVALID`）；`title` ≤200 字符；正文拒绝 `U+0000–U+0008`、`U+000B`、`U+000C`、`U+000E–U+001F`、`U+007F` 控制字符（允许 `\n`、`\t`、`\r`；`\r` 规范化为 `\n`），使 JSON 转义最坏约 2× 而不是 6×。
- `project` 白名单：字母、数字、`-`、`_`，允许 CJK；拒绝 `.`、`/`、`\`、`:` 与控制字符。写入前做 **NFKC + 小写**归一化（目录名、frontmatter、索引、过滤值保持同一结果），原始大小写不保留。
- `type` 与 `tags` 可选；`tags` 缺省为空数组；`tags` 写入前同样做 NFKC + 小写归一化（去重保序）。
- 日期：接受 `YYYY-M-D`、`YYYY/M/D`、ISO 8601；统一规范化为 `YYYY-MM-DD`（UTC 日期）。`created` 缺省取写入当日，之后不变；每次内容写入把 `updated` 更新为当日。
- 未知字段：读取忽略并保留；写回时保留未知键及其值/相对顺序（不保证原始文本格式，注释、缩进、锚点、引号风格会在规范化序列化时丢失）。
- 序列化：UTF-8 无 BOM、仅 LF、固定字段顺序 `title/project/type/tags/keywords/created/updated`，未知字段追加其后；`tags`/`keywords` 为 flow 数组；元素按 YAML flow 规则加引号（含 `,`、`[]{}`、`:`、`#`、引号、换行、首尾空格的元素一律双引号并转义）；frontmatter 与正文之间恰一个空行；正文在通过本节控制字符校验/`\r`→`\n` 规范化后原样保留。**所有写入路径**（MCP、CLI、`backup import`、`share merge`、`drift restore`、`sync pull` 收编）统一按本节校验与规范化，任何入口都不得绕过。
- 文件名：`title` 经 slug 化（去控制字符/路径分隔符/Windows 保留名，按 UTF-8 字符边界截断到 ≤120 字节，保留原大小写）。**路径冲突判定一律按 NFC + Unicode casefold 后比较**（等价于 Windows/macOS 的不敏感语义），确保 Windows/Linux 间 git 同步不会产生仅大小写不同的同名文件。**内容写入**（`kb_store`、`backup import --on-conflict keep-both`）在同一 project 内默认自动追加 `-2`…`-999`，耗尽返回 `E_CONFLICT`；**显式改名**（`kb_rename`）目标已存在直接返回 `E_CONFLICT`，不自动加后缀；`share merge` 的 `add` 冲突默认跳过，不自动加后缀（§6.12）。生成文件名的规则由单一函数实现，模式只差"冲突时是否加后缀"。
- 路径与 title 不强制恒等：`kb_update` 可只改 frontmatter `title` 而路径不变；`kb_rename` 同时改路径与 frontmatter（§6.1/§6.2）。
- 读取容错：容忍 BOM、CRLF、非法 UTF-8（替换字符并告警）；frontmatter 缺失/未闭合/YAML 语法错误时仍返回正文并附告警。
- 路径：MUST 位于 `notes/` 下；拒绝绝对路径、`..`、符号链接逃逸。

### 5.3 密码条目格式

条目文件 `secrets/<slug>.md` 是 Markdown 外壳 + 一个密文块：

````markdown
---
title: GitHub 生产账号
created: 2026-12-04
updated: 2026-12-04
---

```grain-secret
v: 1
vault: <vaultId>
nonce: <base64 12B>
data: <base64 密文>
tag: <base64 16B>
```
````

- **定位与唯一性**：条目以 `title` 唯一标识（同一数据目录内），文件名由 `title` 经与笔记相同的 slug 函数生成（含 NFC + casefold 冲突判定，§5.2）；`secret_set` 同名即整体替换。不同 title 生成相同 slug 时追加 `-2`…`-999` 后缀；同一 title 永远映射同一文件。
- **明文可见范围**：条目文件 frontmatter 的 `title`/`created`/`updated` 与文件路径为明文（列表无需解锁即可读），属于设计取舍：**不要用敏感词语作 title**；其余字段一律在加密载荷内。
- **列表**：`vault list` / `secret_list` 只返回 `{path, title, created, updated}`（来自明文 frontmatter），**无需解锁**；不提供 project/tags 过滤（这些信息在加密载荷内，索引不存）。
- **删除**：`secret_delete` 需可解密（人工会话或有效 agent 凭据），删除前把旧文件登记进回收站（§5.8）。
- 加密：AES-256-GCM；每次写入新 12 B 随机 nonce；tag 16 B 单独存放。
- AAD：`main:v1:<vaultId>:<相对数据目录路径>`（分享快照内为 `share:v1:<snapshotId>:<version>:<相对路径>`）。路径使用统一规范化函数（见 §8.6），AAD 只接受规范化后的值。
- 改名/移动 MUST 解密后以新 AAD 重加密，禁止复制密文。
- 明文载荷 v1：UTF-8 JSON `{"v":1,"fields":[{"key":"...","value":"..."}]}`；`fields` 有序、非空；`key` 匹配 `^[a-z][a-z0-9_-]{0,63}$` 且唯一；每字段 ≤8 KiB、整载荷 ≤16 KiB。
- 块 `v != 1` → `E_UNSUPPORTED`；GCM/AAD 校验失败 → `E_IO`（`context.reason: secret_integrity`）。
- 署名/来源：条目不写 provenance；合并来源记录在 `merge.journal`/`merged.json` 与审计中。

### 5.4 权威库 `authority.db`

```sql
CREATE TABLE files(
  path       TEXT PRIMARY KEY,   -- 相对数据目录，/ 分隔，位于 notes/ 或 secrets/
  domain     TEXT NOT NULL,      -- notes | secrets
  sha256     TEXT NOT NULL,      -- 内容寻址键
  size       INTEGER NOT NULL,
  written_by TEXT NOT NULL,      -- ai | import | merge | sync | accept-external | restore
  written_at TEXT NOT NULL       -- RFC3339 UTC
);
CREATE TABLE intents(
  id          TEXT PRIMARY KEY,
  kind        TEXT NOT NULL,     -- write | delete | rename | restore | accept-external
  source      TEXT NOT NULL,     -- object（对象存储）| external（磁盘外部字节）
  path        TEXT NOT NULL,
  target_path TEXT,              -- rename 目标
  new_sha256  TEXT,
  old_sha256  TEXT,
  written_by  TEXT NOT NULL,     -- 前滚时写入 files.written_by：ai | import | merge | accept-external | restore（sync 写入不创建 intent，见 §6.13.1）
  state       TEXT NOT NULL,     -- prepared | file_written | authority_committed | failed
  reason      TEXT,              -- 失败原因（稳定类别码，不含明文）
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);
CREATE TABLE trash(
  id         TEXT PRIMARY KEY,
  path       TEXT NOT NULL,
  domain     TEXT NOT NULL,
  sha256     TEXT NOT NULL,
  size       INTEGER NOT NULL,
  deleted_at TEXT NOT NULL,
  written_by TEXT,
  reason     TEXT                -- user_delete | overwrite | replace | cleanup | external_delete
);
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
```

- `meta` 保存 `schema_version=1`（`authority.db` 表结构版本）与 `format_version=1`（数据目录整体格式版本）；两者独立演进，前者管迁移，后者管数据布局。
- 连接配置：`journal_mode=WAL`、`synchronous=NORMAL`、`busy_timeout=5000`、`foreign_keys=ON`、`page_size=4096`；**单 writer 连接**（写事务）+ 只读连接池（默认 4 条，按需上限 8）；每代 `meta.db` 用独立连接池，不与 authority 混用。长任务（备份/合并/重建）使用独立连接并遵守写锁。
- SQLite 文件操作约束：**禁止在线复制/重命名** `authority.db` 或 `meta.db`；替换/重建流程固定为：**关闭全部连接 → 旧库 `wal_checkpoint(TRUNCATE)` → 删除/移走目标路径的旧 `-wal`/`-shm` → rename 新库 → 打开后校验行数**。若目标路径残留旧 `-wal`/`-shm`，旧 WAL 会把新库静默回滚成旧内容且 `integrity_check` 仍为 ok（SQLite spike 实测）。备份/升级/灾难重建必须停机冷拷贝，或按上述步骤操作；重建新库时先写临时文件 → `integrity_check` → close → rename。
- `files` 只包含**现存**条目；删除时行移入 `trash`，因此漂移判定只针对 `files` 中的路径。
- `files` 的收录范围**只有** `notes/**/*.md` 与 `secrets/*.md`（不含 `secrets/.vault/**`、根 `.gitignore`、非 `.md` 文件、临时文件）；扫描/重建/导入校验都按此范围。
- **事务边界**：每个权威步骤在自己的 SQLite 事务内原子提交——写入是 `files` upsert + `intents.state` 同事务；删除分两步（先登记 `trash`、后删 `files` 行），两者各自事务且顺序固定，对象在任一步都至少被 `files` 或 `trash` 引用；恢复扫描按 `(path,sha256)` 幂等判断，不依赖"多个表同事务"。
- `intents.written_by` 在创建 intent 时确定并随前滚写入 `files.written_by`；`trash` 登记、`files` 行删除与索引补写都由 intent 状态机收敛，任一步崩溃只会得到可重放的半状态。
- `intents.kind` 与 `source` 的固定组合：`write`/`delete`/`rename` 用 `object`；`restore` 用 `object`（回收站恢复）；`accept-external` 用 `external`（漂移留证恢复、`index rebuild --accept-external`、权威库灾难重建）。
- 写入点映射：`intents.written_by` 取值——`kb_store`/`kb_update`/`kb_delete`/`kb_rename` = `ai`；`share merge` = `merge`；`backup import` = `import`；`trash restore` = `restore`；`drift restore`/`index rebuild --accept-external` = `accept-external`；`sync` 收敛不建 intent（§6.13.1）。`trash.reason` 写入点——用户删除 = `user_delete`、覆盖/更新 = `overwrite`、replace 备份 = `replace`、维护淘汰 = `cleanup`、外部删除收编 = `external_delete`。
- `intents` 与 `trash` 的恢复规则见 §6.13；`failed` intent 在写 `intent.failed` 日志后清理，不在表中长期保留；`doctor` 从日志统计近期失败并报告。
- 单 writer 任务串行执行所有事务；读可并发（rusqlite 连接池或 WAL 下多连接只读）。
- 掉电语义：`synchronous=NORMAL` 保证进程崩溃一致，但主机掉电可能丢失最后若干已提交事务。权威数据仍可从 `notes/`+`secrets/` 文件重建（§10.3 灾难恢复流程），因此不提升到 FULL 以换取写入延迟；该取舍记录在 §14 R14。

### 5.5 内容对象存储

- 路径：`.grain/authority/objects/<sha256[0:2]>/<sha256>`。
- 内容：文件原始字节（笔记原文 / 密码条目原文）；`storage.zstdObjects=true` 时用 zstd 压缩（对象头 1 字节标识 `0x00` 原始 / `0x01` zstd），默认关闭。
- 写入：同目录临时文件 → 写 → fsync → rename → **fsync 父目录（Linux）**；已存在则跳过。Windows 无目录 fsync 保证，见 §5.11 的掉电窗口说明。
- 引用：被 `files`、`trash`、未完成 `intents`（`new_sha256`/`old_sha256`）**或导出/分享的临时快照清单**引用的对象保留；GC 只删除"无引用且创建时间（对象文件 mtime）超过 `storage.objectGcDays`（默认 7 天）"的对象；引用扫描不完整时 MUST 拒绝 GC，并写日志等待下次。
- **读取路径**：正文/条目字段的读取（`notes get`、`kb_get`、`secret_get`、`secret_resolve`、导入/分享校验）一律以权威对象为源：按 `files` 行取 `objects/<sha256>`，必要时 zstd 解压后**校验 sha256**；磁盘上的 `notes/`/`secrets/` 文件只用于漂移检测与还原，不作为读取源。对象缺失/哈希不符 → `E_IO`（`context.reason: object_integrity`）并降级，禁止回退返回可能已被外部改写的文件内容。
- 用途：漂移还原的权威字节、回收站恢复、索引重建、摘要计算。
- 摘要（snippet）从对象按需读取，不整篇常驻。

### 5.6 检索索引（Tantivy）

索引按**代际目录**存放：`index/<gen>/tantivy/`（Tantivy）、`index/<gen>/meta.db`（扫描侧车与构建配置）、`index/<gen>/health.json`；`index/current` 指向当前代际。重建只切换指针，不覆盖在用目录。

**Tantivy schema**（每个笔记一个 document）：

| 字段 | 类型/选项 | 用途 |
|---|---|---|
| `path` | STRING，STORED | 相对路径（唯一键；删除/更新按它 `delete_term`） |
| `project` | STRING，STORED | 归一化小写；精确过滤 + 展示 |
| `tags` | STRING，STORED（多值） | 归一化小写；任一命中过滤 + 展示 |
| `title_display` | STRING，STORED | **原始标题**（展示） |
| `keywords_display` | STRING，STORED | **原始关键词**（展示，`\n` 分隔） |
| `created` | STRING，STORED | frontmatter `created`（`YYYY-MM-DD`；列表展示/排序用，不参与检索） |
| `updated` | STRING，STORED | frontmatter `updated`（`YYYY-MM-DD`；列表展示/排序用，不参与检索） |
| `type` | STRING，STORED | 可选；原样（列表/详情展示用，不参与检索） |
| `title` | TEXT，WithFreqsAndPositions | 预处理后的标题 token（不 store） |
| `keywords` | TEXT，WithFreqsAndPositions | 预处理后的关键词 token（不 store） |
| `body` | TEXT，WithFreqsAndPositions | 预处理后的正文 token（不 store） |

- **分词**：应用层预处理（§5.6.1）后用 `whitespace` tokenizer；`WithFreqsAndPositions` 必须开启，否则 `PhraseQuery` 直接报错。
- **展示与索引分离**：Tantivy 的 stored 值就是写入的文本；若把预处理后的 token 写进 `title`/`keywords` 再 store，展示会变成小写/拆词后的内容。因此 `title`/`keywords` 只索引不 store，原文放 `title_display`/`keywords_display`；结果展示从 display 字段读。
- `tags`/`project` 归一化小写后存储/展示（如 `GORM` → `gorm`）；原始大小写不保留（写入时已归一化，§5.2）。
- **列表元数据**：`notes list`/`kb_list` 从索引的 STORED 字段取 `path/project/tags/created/updated/type` 与 `title_display`/`keywords_display`（返回时映射为 `title`/`keywords`），按 `path` 升序分页（实现可收集匹配集后排序，50k 级需在 P0 实测列表延迟）；索引不可用（缺失/损坏/重建中）时对该页回退读取权威对象 frontmatter，保证列表可用但较慢；`indexStale=true` 时列表必须显式标注可能不完整（§6.4）。
- **不存 body 副本**：`body` 只索引不 store；原文在对象存储。
- **扫描侧车 `notes_scan`**：`meta.db` 中 `notes_scan(path PRIMARY KEY, norm_text)`，严格用于子串兜底；归一化文本 = title、keywords、tags、body 各字段以 `\n` 分隔拼接（分隔符不折叠，避免跨字段假匹配）+ NFKC + 小写 + 折叠空白（不做 bigram/标识符拆分）。实测对象文件扫描在 2143 篇就要 195–201 ms/recall 0.85–0.94，侧车 SQLite `instr` 同规模 p50 7.4–8.0 ms/recall 1.000，因此兜底只查侧车。
- **`meta.db` 另存 `meta(key,value)`**：`format_version`、`builtWith:{nfkc,asciiIdentifierSplit}`、`doc_count`、`created_at`。
- **健康 `health.json`**：字段以 §5.13 为单一定义（含 `v`、`state`、`segments`、`docCount`、`builtWith` 等），此处不重复。
- **合并策略**：Tantivy 默认 `LogMergePolicy` 的 `min_num_segments=8`，分批 commit 产生的少量段不会自动合并；维护任务在 `segments > index.maxSegments`（默认 8）时显式 `writer.merge(&ids).wait()?`（`merge` 返回 `FutureResult`，**不要**在在线服务里调用 `wait_merging_threads()`——它消费 writer；只在重建收尾/退出时用）。原型 schema 实测 6→1 约 295 ms（段数越多，合并重写 posting 的代价越大；重建优先单次 commit 保持 1 段；设计 schema 需复测）。
- **地址空间**：Tantivy 用 `MmapDirectory`，索引页是 page cache；稳态 RSS 只计已触碰页，真实压力 ≈ 匿名内存 + 索引热页，上界为索引大小。

#### 5.6.1 文本归一化与分词（写入/查询共用）

| 步骤 | 规则 | 示例 |
|---|---|---|
| 1. 归一化 | Unicode **NFKC**（全角→半角、兼容字符→统一形态，`search.nfkc=true` 时）；折叠连续空白 | `ＡＢＣ１２３` → `ABC123` |
| 2. 分段 | 按文字类型切 run：**CJK**（Han/平假名/片假名）与**其余**（字母、数字、其他文字） | `GORM连接池v1.2` → `GORM` / `连接池` / `v1.2` |
| 3. CJK 段 | 连续 CJK 串切**重叠 bigram**；长度为 1 的 run 保留单字 token | `数据库连接` → `数据 据库 库连 连接` |
| 4. 其余段 | 按 Unicode 词边界切词并小写。**camelCase/PascalCase 保留原 token 并输出拆分部分**；含 `_ - . / :` 的标识符**只输出拆分部分** | `GetNamedSecurityInfo` → `getnamedsecurityinfo get named security info`；`kb_store` → `kb store`；`v1.2.3` → `v1 2 3` |
| 5. 丢弃 | 纯标点/符号/emoji 不建主路径 token；这类查询只能靠兜底字面扫描（`auto` 自动触发；`never` 或截断时不可用） | `C++` 的主路径 token 只有 `c` |
| 6. 拼接 | 全部 token 用单空格连接后写入 Tantivy 字段 | — |

- 英文不需要 bigram：空格/词边界天然存在，`whitespace` 词索引更小更准，大小写与前缀由查询侧处理；中文没有词边界才需要 bigram。
- 其他文字：有空格分隔的脚本按词处理；无空格脚本（泰/老挝/高棉等）不单独优化，按整段 token 处理，效果有限且如实标注。
- **Tantivy 不自带中文分词**：`default` 会把整个中文 run 当 1 个 token；`NgramTokenizer(2,2)` 会把英文/标点切碎。V1 采用本节的 CJK bigram；jieba 实测过（纯 jieba 丢子串、混合方案 +33.5 MiB/1.38×），**未纳入 V1**，记录见附录 C。
- **索引体积影响**：原型 schema（单 `content` 字段）实测索引 10.93 MB（0.358× 语料，含 positions）；本设计是 3 个 positions 字段 + 8 个 STORED 字段 + tags 多值，体积会更大，**P0 必须按设计 schema 复测**。扫描侧车约 +1.0× 语料；合计约 1.4× 语料是**推算上限**（meta ~0.1× 未实测）；§9.1 的 ≤2.0× 目标在复测前只是暂定。
- **短语语义**：Tantivy `PhraseQuery` 是 token 位置相邻，不是字面子串；标点/空白不产生 token，因此相邻关系可跨标点（`"v1 2 3"` 也会命中 `v1.2.3.4`）；反过来，CJK run 被标点切断（`缓存，穿透`）时短语会漏召回。严格字面匹配在候选集上做原文子串后过滤。
- **设置与索引绑定**：`search.nfkc`、`search.asciiIdentifierSplit` 影响索引内容。构建时写入 `builtWith`；`doctor` 对比当前设置与 `builtWith`，不一致时提示"分词设置已变更，需重建"，`state` 置 `pending`。修改后必须 `grain index rebuild` 索引与查询才一致；查询侧始终按当前设置构造表达式。
- `score`：Tantivy BM25 分数（越大越相关；结果按分数降序，`score` 原样返回）；子串兜底命中 `score=null`，排在主结果之后。
- 摘要定位使用同一归一化，在对象原文中定位第一个查询词，截取词前 32 字符 + 词后至多 168 字符（总长 ≤200 字符）；定位失败取正文前 200 字符；正文为空返回空串。
- 重建：见 §6.5。
- `health.json` 的 `state` 与 `/health.indexReady` 映射：`ok` → true，`pending`/`degraded`/`corrupt` → false。`pending`/`degraded` 时检索仍可用但结果必须带 `indexStale`；`corrupt` 时按 §6.4 返回 `E_IO`（不谎报结果）。
- 索引损坏/丢失不影响权威数据，重建即可。

### 5.7 审计日志

- 文件 `.grain/audit.jsonl`（轮转 `.1..N`）。
- 每行一个 JSON 对象：`{v:1,ts,channel,entry,op,result,prev_hash,hash}`。
  - `v`：只写 1；写入端拒绝其他版本（`E_UNSUPPORTED` 且不写行），读取端把 `v!=1` 的行按 damage 处理、不计数。
  - `ts`：RFC3339 UTC（毫秒）。
  - `channel`：`cli` | `mcp` | `mcp-agent-<label>` | `share`。
  - `entry`：条目或暂存内的相对路径（`notes/...`/`secrets/...`/`shares/...`；不含 title/字段/正文/明文）。
  - `op`：`read`（读取单项）| `resolve`（批量解析）| `merge_read`（合并时读取暂存 secrets）| `snapshot_read`（构建/比较快照时读取）。
  - `result`：`ok` | `denied` | `error`。
  - `prev_hash`：上一条的 `hash`；首条为 64 个 `0`；轮转后新文件首行承接上一文件最后一条的 `hash`。
  - `hash = sha256(prev_hash + "\n" + 紧凑 JSON(除 hash 外的字段，键按字母序))`。
- 明文可见范围：条目 frontmatter 的 `title`/`created`/`updated` 与文件路径为明文（列表无需解锁）；敏感标题不得用作 title。
- 写入时机：返回明文前 MUST 先成功追加（fail-closed）；追加失败 → `E_IO` 且不返回明文。成功后 = 完整行已写且文件已同步（Linux 新建/轮转后还要父目录 fsync；Windows 为 `FlushFileBuffers`，目录持久化只有 best effort，见 §5.11 掉电窗口）。
- 轮转：`audit.maxBytes` / `audit.keepFiles`；达到阈值时按**最旧先改**顺序执行（`.N-1 → .N`、…、`.1 → .2`，目标已存在时先清理更旧编号），最后 `current → .1`，再新建空文件；新文件首行 `prev_hash` 承接上一文件最后一条的 `hash`。rename 不得覆盖已有文件，Linux 写完目录 fsync；启动/读取时按编号顺序容忍编号空洞并校验链。若 `current` 缺失（轮转中途崩溃），下一次 append 创建新文件并承接最后一段的哈希，不丢已 fsync 的行。
- 启动修复（末行半行）：启动时若 current 以未闭合 JSON 结尾，截断到最后一个换行并 fsync（整文件无换行则截到 0），不吞完整行；完整 JSON 只缺换行时补换行保留（不算修复、不产生事件）；修复幂等。`audit.repair` 不写入 `audit.jsonl`（v1 行没有事件类型字段），而是写 `daemon.log` 结构化事件 `{"v":1,"ts":...,"event":"audit.repair","segment":"audit.jsonl","truncatedBytes":N,"reason":"partial_tail"}`；修复失败/无法安全截断（中间行损坏）时保持 fail-closed、不修改数据并提示人工归档。
- 只读查询：`grain audit tail [--limit <n>] [--json]` 返回最近 N 条（默认 100、上限 1000，按时间/链序升序）；`grain audit summary [--json]` 返回 `{total,byChannel,byOp,lastAt}`（空日志 `lastAt=null`；CLI 不暴露 `--since`，IPC 保留可选 `since?`，非法格式 `E_INVALID`）。两者不追加/轮转/修复数据、不创建用户骨架；扫描范围含损坏时返回 `E_IO`（不把损坏日志当完整结果），编号空洞不算损坏。
- 损坏与链校验：不可解析行、`v!=1`、`prev_hash`/行哈希不匹配由 `doctor`（普通检查报缓存 fail-closed 状态，`--deep` 全量校验报 `audit.corrupt_line`/`audit.chain_gap`/`audit.rotation_anomaly`，均不自动修复）报告；损坏段之后的行仍可读；不截断/删除已 fsync 行。编号空洞与正常轮转的 `chain_start_unverified` 只是信息、不产生 finding。损坏期间 append 返回 `E_IO`（明文读取 fail-closed）；恢复路径：fail-closed → 人工归档损坏段 → 重启后从存活尾部续链，链起始空洞只报告不阻断。
- 明确声明：审计不是防篡改日志，同用户进程可改写；哈希链只能发现截断/删除。JSON 契约不新增"篡改证明/完整性"字段。

### 5.8 回收站

- 删除/覆盖前把旧版本登记到 `trash` 表（保留对象），文件随后删除。
- 保留策略：`trash.keepDays`（默认 30 天；`0` = 不保留、立即清理）、`trash.maxBytes`（默认 1 GiB）；超限按 `deleted_at` 最旧优先淘汰，并写 `daemon.log` 事件 `trash.evict`（不含明文）。
- 命令：`grain trash list|restore|purge`；`purge` 可带 `--older-than <d>`。
- `restore`：目标路径已存在 → `E_CONFLICT`（不覆盖，需先删除或改名）；恢复走 intent(restore)，见 §6.2/§6.13。`drift`/`trash` 的 restore 都先校验对象 sha256 再写，写入采用原子替换。
- 回收站是本机保险，不替代备份；`.grain/` 不进入备份与 git。

### 5.9 漂移留证

- 外部改动被还原前，把外部版本按原相对路径复制到 `.grain/drift/<ts>/`；同一批事件共用一个 `<ts>` 目录；`<ts>` 为 UTC `YYYYMMDDTHHmmssZ`。
- 保留：`drift.keepDays`（默认 30 天）+ `drift.maxBytes`（默认 512 MiB）；超限按 `<ts>` 最旧优先淘汰。
- 维护任务（`watch` 的定时器 + 启动时 + 每个写命令入口 best-effort 触发）：每小时清理 `drift/`、`trash/` 与无引用对象；只做删除，不改权威/索引；扫描不完整时跳过并写日志。
- 命令：`grain drift list|show|restore|purge`。
- `restore` 状态机：校验留证文件存在且属于该 `<ts>` → intent(accept-external, source=external) → 把留证字节写到目标文件（临时文件 + fsync + 原子 rename；Windows 目标被打开时有界重试，仍失败则保留 intent 并返回 `E_IO`，由下次恢复收敛）→ authority 以 `written_by=accept-external` 更新 → 补索引；目标已存在 → `E_CONFLICT`（不覆盖，需先删除或改名）。
- 留证内容：notes 域为明文（与 `notes/` 同级敏感）；secrets 域为**密文字节**（只搬密文，不解密，与 `secrets/` 同级敏感）；drift 全部不进索引、不进 git、不进备份。

### 5.10 备份、分享与暂存目录

| 路径 | 内容 | 生命周期 |
|---|---|---|
| `backup-restore/<restoreId>/` | 导入现场：`journal.json` + `data/` + 可选 `curation-pending.json`/`curation.json` | 完成/回滚后清理 |
| `backup-<ts>/` | replace 前的旧 `notes/`、`secrets/`，含 `marker.json`（见 §5.13） | **永不自动删除**，人工确认后删除 |
| `shares/outbound.json` | 出站登记（见 §5.13） | 随快照增删 |
| `shares/outbound/<snapshotId>/repo/` | 独立分享 git 仓库 | 随快照删除 |
| `shares/keys/<keyId>.key` | 快照密钥 32 字节 | 引用集合为空时清理 |
| `shares/staging/<key>/<version>/` | 入站暂存快照同目录下还有 `staging.json`、审查产物、`curation.json`、`merge.journal`、`merged.json`、`.keep-staging` | 合并成功且未 `--keep-staging`、或 `clean` 后整体删除；`.keep-staging` 存在时保留现场 |

- **暂存目录与 `stagingId` 的映射**：分享快照 `<key>` = `snapshotId`（32 个十六进制字符），`<version>` = 快照版本；单文件快照 `<key>` = 内容 SHA-256（64 个十六进制字符），`<version>` = `1`。`stagingId = <key>@<version>`。
- 出站登记、导入现场、合并产物等控制文件的字段见 §5.13；它们都在暂存/恢复目录内，不进入清单、不索引、不进主仓库。
- 默认布局全部位于 `.grain/`，不进主仓库与备份；`share --out` 指向数据目录外时按绝对路径登记、不参与启动/登记扫描重建，分享仓库本身是独立 git 仓库，其 remote 与历史不受主仓库影响。
- **restore 现场命名冲突**：`restoreId` 由清单 `backupId`（32 个十六进制字符）派生；现场目录为 `backup-restore/<restoreId>/`。创建现场时若同名现场已存在且未完成（`journal.json` 相位不是 `completed`/`rolled-back`，或存在 `curation-pending.json`）→ `E_CONFLICT` 并指出现场，不得覆盖；已完成的同名现场不再参与，新现场名追加 `-2`、`-3`… 后缀（清单 `backupId` 不变，后缀只作用于目录名）。
- **restore 现场清理规则**：`completed`/`rolled-back` 后删除整个现场（`journal.json`、`data/`、可选 `curation.json`）；`staging`/`validated` 视为尚未写用户数据，启动恢复直接清理；`moving-aside`/`applying`/`rolling-back` 回滚完成后清理；`rebuilding-index` 前滚（重建索引）完成后清理；存在 `curation-pending.json` 的现场是合法待梳理现场，启动恢复与清理都跳过，`--resume` 成功或显式清理后才删除。清理失败保留现场并报告，不得只删一半；清理只作用于 `.grain/backup-restore/<restoreId>/`，不触碰 `notes/`、`secrets/`、权威库与索引。
- **replace 快照 `backup-<ts>` 命名**：`<ts>` 为 UTC 时间戳 `YYYYMMDD-HHMMSS`；同名目录已存在时追加 `-2`、`-3`… 后缀，**绝不覆盖**已存在的 `backup-<ts>/`。`backup-<ts>/` 中的旧数据**永不自动删除**（人工确认后删除）；replace 成功完成时写入 `marker.json`（见 §5.13），完成前崩溃留下的目录由 `journal.json` 的 `backupDir` 字段关联（见 §5.13）。

### 5.11 运行时状态文件

| 文件 | 内容 | 说明 |
|---|---|---|
| `daemon.json` | `{v,pid,port,host,version,protocolVersion,startedAt,ready,indexReady,state}` | 运行状态记录，不是配置来源；`state` ∈ `starting\|ready\|degraded\|stopping` |
| `token` | 32 字节随机数的 **64 个十六进制字符** | 首次成功启动生成，原子写、受限权限；轮换即失效（见 §8.4） |
| `settings.json` | 见 §5.13 / 附录 A | 唯一配置来源（端口在此） |
| `vault-state.json` | `{v,lockPending,updatedAt}` | `lockPending=true` 时禁止从钥匙串隐式恢复会话 |
| `sync-state.json` | `{v,backend,lastRun,lastCommit,lastPullAt,lastPushAt,updatedAt,syncWindow?}` | `syncWindow={startedAt,preHead,pathCount,paths}`：`paths` 仅 ≤100 条展示样本，`pathCount` 为完整受影响路径数；收敛集合在 pull 后与恢复时由 git 流式 diff `preHead..HEAD` 重算，**不依赖** persist 样本；不含远端 URL/路径哈希/明文 |
| `known_hosts` | SSH 主机密钥 | 仅 `sync trust-host --yes` 写入 |

原子写：同目录临时文件 + fsync + rename。**目录持久化**：Linux 上 rename 后 MUST `fsync` 父目录（`notes/`、`secrets/`、`objects/`、`.grain/` 控制文件、备份/分享输出目录）；若父目录 fsync 失败，操作 MUST 返回 `E_IO`，`context.reason=dir_fsync_failed`，不得报告成功；调用方按 §6.1 的写失败语义回滚/保留 intent，恢复状态机收敛。Windows 没有文档化的目录 fsync，只能尽力而为，必须明确掉电窗口：**进程崩溃一致，但主机掉电可能丢失最近 rename 的目录项**（用户已收到成功的写也可能丢，靠 §6.13 恢复与文件哈希判定）。Windows 用 `ReplaceFileW` 保留 ACL/属性并原子替换**已存在**文件（新文件用 `MoveFileExW`）；`ReplaceFileW` **不解决共享冲突**——目标被无 `FILE_SHARE_DELETE` 的句柄打开时仍 `ERROR_SHARING_VIOLATION`，因此读侧统一带 `FILE_SHARE_DELETE` 打开，写侧有界重试。`daemon.json` 缺失或损坏视为未运行；`token` 缺失时下次启动重新生成（旧客户端需重新读取）。日志轮转阈值与份数由 `daemon.logMaxBytes` / `daemon.logKeepFiles` 控制（见附录 A）。

### 5.12 版本与升级

| 格式 | 当前版本 | 兼容策略 |
|---|---|---|
| notes frontmatter | v1 | 新增字段保留（值/相对顺序；不保证注释/缩进/引号等原始文本格式）；改变语义时升主版本 |
| secret block | v1 | `v>1` → `E_UNSUPPORTED` |
| secret payload | v1 | `v>1` → `E_UNSUPPORTED` |
| vault meta / wrap / 机器级 agent 材料 | v1 / v1 / v1 | `v>1` → `E_UNSUPPORTED`；损坏 → `E_IO` |
| authority schema | 1 | 单事务迁移；失败整体回滚，原库可读 |
| Tantivy 索引格式 | 由 Tantivy 0.27 决定（`meta.json` 版本） | 不兼容时重建；索引是缓存 |
| index meta schema | 1 | 版本不符 → 重建 |
| audit 行 | v1（每行 `v` 字段） | 不兼容版本拒绝写入 |
| backup/share/staging/decisions/curation/review/journal/merged/keyFile/outbound/marker/manifest/backup.json/curation-pending | 各 v1 | 读取端忽略未知字段；`v>1` → `E_UNSUPPORTED` |
| settings / daemon / vault-state / sync-state | 各 v1 | 未知键保留；非法值 `E_INVALID` |
| `authority.json`（备份包内） | 1 | 含 `v`；`files` 记录不含对象字节 |
| IPC 协议 | 1 | 只增不改；能力清单由代码常量生成 |
| MCP | 只声明 2026-07-28（无 `initialize`/session，每请求协议元数据） | 多客户端无 session；旧协议不支持 |

- 代码遇到高于自身支持的格式版本 MUST 拒绝运行并给出升级提示，不得静默降级或覆盖。
- 升级路径：停止服务 → **冷拷贝**整个数据目录（至少 `notes/`、`secrets/`、`.grain/authority`、`settings.json`；禁止复制运行中的 SQLite，见 §5.4）→ 替换二进制 → 启动（按需迁移）。
- 发布采用语义化版本；数据格式版本与程序版本独立，格式变更必须提升对应 `v` 并保留旧版读取路径至少一个次版本。

### 5.13 控制文件格式

除 `index/current`（纯文本）、`.grain/token`（64 个十六进制字符）、`known_hosts`（OpenSSH known_hosts 格式）与 vault keyfile（48 字节二进制）外，所有控制文件均为 JSON（UTF-8 无 BOM、LF、固定字段顺序）；读取端忽略未知字段；带 `v` 的文件 `v>1` → `E_UNSUPPORTED`；缺失必填字段/类型错误 → `E_INVALID`（审计/暂存元数据损坏为 `E_IO`）。

**备份包**

| 文件 | v1 字段 |
|---|---|
| `manifest.json`（单包） | `{kind:"backup",v:1,backupId,createdAt,counts:{notes,secrets},files:[{path,sha256,bytes}]}`；`files` 按 `path` 码点升序，**只列内容文件**（`notes/**`、`secrets/**`，含 `secrets/.vault/**`），不含 `manifest.json` 与 `authority.json` 自身；导入端对内容文件集合做严格相等校验 |
| `backup.json`（分包目录） | `{kind:"backup",v:1,backupId,createdAt,counts:{notes,secrets,files},files:[{path,sha256,bytes}],parts:[{name,bytes,sha256}]}`；`parts` 按名称升序，每卷 sha256 为整卷字节哈希；`files` 为全集 |
| `authority.json` | `{v:1,records:[{path,domain,sha256,size,written_by,written_at}]}`；不含对象字节，导入时用文件重建；分包时只在第 1 卷 |

- **`packageSha256`（`--curate`/`--resume` 绑定）**：单包 = `manifest.json` 原始字节的 SHA-256；分包 = 对"`backup.json` 原始字节的 SHA-256（64 个十六进制字符的 ASCII 文本）"后串联各 `parts[]` 按 `name` 升序的 `name\0sha256\0bytes\n` ASCII 记录（`sha256` 为该卷 sha256，`bytes` 为十进制）再取 SHA-256。它同时绑定清单与卷集合；`manifestSha256` 只是 `manifest.json`/`backup.json` 字节哈希的展示副本，不单独作为绑定依据。

**分享包**

| 文件 | v1 字段 |
|---|---|
| `grain-share.json` | `{kind:"share",v:1,snapshotId,version,keyId,createdAt,exportedBy,counts:{notes,secrets},files:[{path,sha256,bytes}],message?}`；`snapshotId`/`keyId` 为 32 个十六进制字符；`message` 仅在 `share update --message` 时存在 |
| `keyFile` | `{v:1,keyId,snapshotId?,fingerprint,createdAt,key:<base64 32B>}`；`fingerprint` 为密钥的 SHA-256（64 hex） |

**暂存与审查**

| 文件 | v1 字段 |
|---|---|
| `staging.json` | `{v,kind:"share"\|"file",stagingId,snapshotId?,version,keyId?,source:{type:"git"\|"dir"\|"zip"\|"file",ref},pulledAt,status:"locked"\|"ready",counts:{notes,secrets},bytes,manifest:[{path,sha256,bytes}] \| null,files:[{path,sha256,bytes}],group?,embeddedKey?}`；`source.ref` 必须脱敏；`status` 是镜像，读取端以密钥文件派生为准；`curated`/`curationState` 是只读派生值，**不写入本文件** |
| `review.json` | `{v,stagingId,snapshotId?,version,keyId?,status,generatedAt,signals:{pathCollisions,exactDuplicates,suspectedDuplicates,topicOverlaps,sameProjectHints,details},secrets:{total,hasSecrets,payloadCompared,payloadCompareSkipped?,entries},artifacts:{reviewMarkdown,reviewJson,reviewPrompt,decisionsTemplate},summary:{notes,secrets}}`；`entries` 不含明文 |
| `decisions.json` | `{v,stagingId,version,items:[{sourcePath,decision:"add"\|"skip"\|"replace"\|"rename",newTitle?,project?,tags?,reason?}],secrets:[{title,decision:"add"\|"skip"\|"replace"}]}`；`rename` 必须给 `newTitle` |
| `curation.json`（share） | `{v,stagingId,version,sourceSetSha256,generatedAt,items:[{sourcePath,title,project,type?,tags?,keywords?,decision:"add"\|"skip"\|"replace"}],secrets:[{sourcePath,title,decision}]}`；`sourceSetSha256` = 文件集合按 path 升序拼接 `path\0sha256\0bytes` 的 SHA-256 |
| `curation.json`（backup） | 同上，以 `restoreId`/`packageSha256` 替代 `stagingId`/`version`；`packageSha256` 定义见上（单包 = `manifest.json` 字节 sha256；分包 = `backup.json` 字节 sha256 与按名称升序的 `parts[]` 记录串联后的 sha256）；备份 v1 只应用 `items`/`secrets` 的 `decision`（`add`/`skip`/`replace`），`title`/`project`/`type`/`tags`/`keywords` 元数据字段被接受但忽略；`generatedAt` 可选、不参与绑定；`items`/`secrets` 必须按 `sourcePath` 严格升序且不重复 |
| `curation-pending.json` | `{v,restoreId,packageSha256,manifestSha256?,sourceSetSha256,createdAt,fileCount,bytes}`；`packageSha256` 定义见上；`fileCount` = 内容文件数（含 `secrets/.vault/**`），`bytes` = 内容总字节；存在即"待梳理现场"，启动恢复保留，`--resume` 成功后清理 |

**合并**

| 文件 | v1 字段 |
|---|---|
| `merge.journal` | `{v,stagingId,snapshotId,version,keyId,startedAt,force,hasSecrets,decisionsSha256?,curationSha256?,items:[{sourcePath,targetPath,domain:"notes",action:"write"\|"overwrite"\|"rename",status:"planned"\|"written"\|"failed"}],secrets:[{sourcePath,targetPath,domain:"secrets",action:"write"\|"overwrite"\|"skip",status}]}` |
| `merged.json` | `{v,stagingId,snapshotId,version,keyId,completedAt,items:[{sourcePath,targetPath,action}],counts:{notes,secrets},force,hasSecrets,curated?}` |
| `.keep-staging` | `{v,stagingId,completedAt,reason:"keep-staging"}`；存在即保留现场（内容损坏按存在处理） |

**备份 replace 的 `journal.json`**：`{v,restoreId,mode:"replace",phase,counts,createdAt,updatedAt,backupDir?,sourceZip?,movedAside?,restored?}`，`phase` 取值与恢复动作：

| phase | 恢复动作 |
|---|---|
| `staging` / `validated` / `completed` / `rolled-back` | 清理残留，结束 |
| `moving-aside` / `applying` / `rolling-back` | 回滚（移回旧数据、删除新数据） |
| `rebuilding-index` | 前滚（重建索引后完成） |
| 未知/损坏 | 不改数据，保留现场并报错 |

- `backupDir` 是可选字段（读取端忽略未知字段）：进入 `moving-aside` **之前**写入本次 replace 使用的 `.grain/backup-<ts>/` 目录名并持久化，回滚按该名精确定位旧数据；写入 `backupDir` 之前崩溃时尚未搬移任何用户数据，按 `moving-aside` 回滚只需清理空现场。`movedAside`/`restored` 为可选进度数组（`notes`/`secrets`，按名称升序、不重复）：进入 `moving-aside` 前登记 `movedAside`、每完成一个目录的移回后登记 `restored`，使崩溃在 `moving-aside`/`rolling-back` 中途时可幂等收敛、不会把已移回的旧数据当新数据删除。
- `journal.json` 原子写（同目录临时文件 + fsync + rename；Linux 上 rename 后 fsync 父目录），每次相位推进后立即持久化；相位只在对应的文件系统步骤持久化之后推进，恢复不得把未完成导入报告为成功。`v>1` → `E_UNSUPPORTED`；未知相位或文件损坏 → 不改数据、保留现场并报告（§6.13 第 4 步）。

**合并笔记的 provenance**：合并/导入产生的新笔记在 frontmatter 追加未知字段 `provenance:{source,imported_at,original_path}`；字段顺序固定字段之后；已有 provenance 保留原值不覆盖（不追加链）。

**索引健康 `health.json`**：`{v:1,state:"ok"|"pending"|"degraded"|"corrupt",reason?,pending:[path],pendingCount,unindexed:[path],unindexedCount,drift:{count,lastAt},lastRebuild:{at,result,durationMs},builtWith:{nfkc:boolean,asciiIdentifierSplit:boolean},segments:integer,docCount:integer,updatedAt}`。`pending`/`unindexed` 数组各**最多保留 1000 条样本**（用于排障），总量以 `pendingCount`/`unindexedCount` 为准，避免 50k 级变更把 health.json 撑大。

**索引指针与构建信息**

| 文件 | 格式 |
|---|---|
| `index/current` | 纯文本：`<gen>\n`（12 位零填充十进制，如 `000123`） |
| `index/<gen>/meta.db` | SQLite：`notes_scan(path,norm_text)`、`meta(key,value)`（`format_version`/`builtWith`/`doc_count`/`created_at`） |
| `index/<gen>/health.json` | 字段见上 |

- 代际保留：当前 + 上一代；更旧的代际在无 reader 引用后删除（启动时也做一次清理）。

**设置文件 `settings.json`**

```json
{ "v": 1, "values": { "daemon.port": 47821, "trash.keepDays": 30 } }
```

- `values` 使用点号扁平键；文件只保存**显式设置过**的键，读取时与默认值合并。
- 未知键原样保留并写回；已知键非法值 → `E_INVALID` 并指出字段路径。
- 首次 `settings set` 创建文件（原子写）；读取不创建文件。
- 校验顺序：JSON 解析 → `v` 版本 → 逐键类型/范围 → 写回。

**vault 文件**

| 文件 | v1 字段 |
|---|---|
| `secrets/.vault/meta.json` | `{v:1,vaultId:<32 个十六进制字符>,createdAt:<RFC3339 毫秒>}`；存在即已创建 |
| `secrets/.vault/wraps/<wrapId>.json` | `{v:1,id:<16 hex>,type:"password"\|"recovery"\|"keyfile"\|"agent",kdf:{...},nonce:<b64 12B>,tag:<b64 16B>,data:<b64 密文>,createdAt}` |
| keyfile（用户导出的密钥文件） | **48 字节二进制**：`密钥 32 B ‖ salt 16 B`；`vault init --keyfile <path>` 在路径不存在时生成并写入（0600/受限 ACL），存在时读取；`unlock --keyfile <path>` 只读取 |

- `kdf` 变体：`{algo:"argon2id",m:65536,t:3,p:1,salt:<b64 16B>}` / `{algo:"raw"}`（恢复码、agent 授权码）/ `{algo:"hkdf-sha256",salt:<b64 16B>,info:"grain:v1:keyfile"}`。
- **KDF 参数上限校验**：读取端 MUST 在派生前校验 `m ≤ 1 GiB`、`t ≤ 64`、`p ≤ 64`、`m ≥ 8p`、salt 恰 16 B、输出 32 B；超限/类型错 → `E_INVALID`（文件损坏为 `E_IO`），不得开始 argon2 派生（防止被替换的恶意 wrap 触发内存/CPU DoS）。
- 同类型存在多份 wrap（改密中断残留）时逐个尝试，任一成功即得同一 DEK。
- 恢复码：32 B → 64 个十六进制字符，展示为 8 组连字符；输入忽略连字符/空白/大小写。
- agent 材料：`<机器级状态目录>/vault-agents/<dataDirKey>/<id>.json`，字段与 wrap 相同并含 `label` 与 `fingerprint`（`fingerprint = sha256(agent 授权码)`，64 hex，create 时计算写入，供 `agent list` 无需解锁展示）；`dataDirKey = sha256(数据目录真实路径)[:16]`。该目录**不在数据目录内**，不进 git/备份/分享/索引。
- 密码策略：≥12 个 Unicode 码点；命中内置常见弱口令表（不区分大小写）→ `E_INVALID`；估算熵 <60 bit 仅警告。
- AAD 路径规范化：统一 `/` 分隔、NFC、原大小写、去掉 `./`；拒绝 `.`/`..`/绝对路径/符号链接逃逸。

**出站登记 `shares/outbound.json`**

```json
{ "v": 1, "snapshots": [ {
  "snapshotId": "<32 个十六进制字符>", "dir": ".grain/shares/outbound/<id>/repo",
  "remote": "<脱敏 URL，可空>", "version": 1,
  "keyId": "<32 个十六进制字符>", "retiredKeyIds": ["<32 个十六进制字符>"],
  "selection": { "projects": ["..."], "tags": ["..."], "since": "...", "withSecrets": true },
  "createdAt": "...", "updatedAt": "...", "keyExportedAt": "...", "message": "..."
} ] }
```

- 登记是**部分可重建缓存**：默认布局（`.grain/shares/outbound/<id>/repo`）下事实源是各仓库内的 `grain-share.json`，启动或读取登记时扫描 `shares/outbound/*/repo` 对账并补回缺失条目；**`--out` 指向数据目录之外的仓库无法从数据目录扫描重建**，这类条目只能依赖 `outbound.json`，登记损坏时需人工重建（`share status` 会提示）。扫描不完整时**禁止密钥 GC**。
- `dir` 默认相对数据目录（`.grain/shares/outbound/<snapshotId>/repo`）；`--out` 外部目录存绝对路径。
- `keyExportedAt` 由 `share key export` 写入，`rotate-key` 清除。
- `retiredKeyIds` 只存在于登记里，**无法从仓库清单重建**：登记缺失/损坏时禁止密钥 GC（保守保留全部 key），`share status`/`doctor` 提示人工补登记；`delete` 与 `clean` 的 GC 都以此字段为引用来源之一（§6.9）。

**其他控制文件**

| 文件 | v1 字段 |
|---|---|
| `backup-<ts>/marker.json` | `{v:1,restoreId,completedAt,counts:{notes,secrets},sourceZip}` |
| `review.json` 的 `signals.details[]` | `{kind:"pathCollision"\|"exactDuplicate"\|"suspectedDuplicate"\|"topicOverlap"\|"sameProject",stagingPath,existingPath?,score?,reason}` |

**审查信号的算法与阈值**（阈值见附录 A）：

| 信号 | 定义 |
|---|---|
| 路径冲突 | 目标路径已存在于 `files` |
| 完全重复 | 暂存内容 sha256 与目标（或其它暂存项）相同 |
| 疑似重复 | 标题规范化（NFC、小写、去标点/emoji、合并空白）后相同，或 token Jaccard ≥ `review.titleSimilarity`；token = CJK bigram + ASCII 词 |
| 主题重叠 | `keywords ∪ tags` 规范化集合的 Jaccard ≥ `review.topicOverlap` |
| 同 project | 规范化 project 相同（仅提示，不计为冲突） |

**派生字段与枚举**：

| 字段 | 取值/类型 | 说明 |
|---|---|---|
| `curated` | boolean | 暂存目录内是否存在绑定有效的 `curation.json` |
| `curationState` | `absent\|ready\|invalid` | 无 curation / 绑定有效 / 解析或绑定失败；只读派生，不写回 `staging.json` |
| `skipped`（staging list） | integer | 枚举时损坏而跳过的暂存条目数 |
| `embeddedKey`（staging.json） | boolean | 拉取时包根含 `grain-share.key` 并已自动导入密钥 |
| `status`（review.json） | `locked\|ready` | 暂存快照的密钥状态 |
| `keyExported`（share list） | boolean | 等价于 `keyExportedAt != null` |
| `keyBackup`（share status） | `{exported:boolean,keyExportedAt?:string}` | 密钥是否已导出 |
| `secretsPayloadsCompared`（share status） | boolean | 是否已解锁并比较 secrets 载荷 |
| `references`（key show） | `{outbound:[snapshotId],staging:[stagingId]}` | 引用该密钥的出站快照与暂存快照 |
| `awaiting`（backup import） | `null\|"curation"` | 是否停在待梳理现场 |

---

## 6. 核心流程

### 6.1 写入（笔记）

笔记**内容**的唯一写入口是 MCP 写工具（`kb_store`/`kb_update`/`kb_delete`/`kb_rename`）。CLI 只提供显式的管理/恢复类写入（`vault`、`sync`、`backup import`、`share merge`、`trash restore`、`drift restore`、`settings set`），不提供手写正文的命令。

```
① 校验参数与路径（title/project/keywords、slug、containment）
② 生成新字节；计算 sha256；读旧权威记录（old_sha256）
③ intent(prepared) 持久化
④ 同目录临时文件 → fsync → rename（原子）→ intent=file_written
⑤ 写对象（校验哈希）→ authority 事务提交（files upsert + intent=authority_committed）
⑥ 索引更新：Tantivy writer 删除旧 doc（按 path term）+ 添加新 doc（`title`/`keywords`/`body` 预处理 token + `title_display`/`keywords_display` + path/project/tags）+ commit；meta.db upsert notes_scan
⑦ intent 清除；reader.reload；通知监听与同步
```

失败语义（对调用方：写要么生效、要么没生效）：

| 失败点 | 处理 | 返回 |
|---|---|---|
| ②之前 | 无副作用 | `E_INVALID` |
| ④失败 | 清理临时文件 → 写 `intent.failed` 日志 → 清除 intent | `E_IO` |
| ④成功、⑤失败 | intent 保持 `file_written`；进程内回滚文件（`old_sha256` 非空则按对象写回，为空则删除文件）→ 置 intent=failed → 写 `intent.failed` 日志 → 清除 → 返回 `E_IO`。若此时崩溃，恢复流程按 `file_written` 行前滚或回滚 | `E_IO`（崩溃后重试幂等） |
| ⑤成功、⑥失败 | intent 保持 `authority_committed`；文件与权威一致，索引 pending | **成功** + `indexStale=true` |
| ⑥成功 | 清除 intent | 成功 |

- 自写抑制由 intent 派生：监听发现事件时若 `path` **或** `target_path` 命中未完成 intent，跳过漂移判定。
- 所有写操作在单 writer 任务串行。
- Tantivy 提交策略：单次写请求内 `commit` 一次（read-your-writes：commit 后 `reader.reload()`）；批量导入/合并按 `index.commitDocs`（默认 1000）或 `index.commitIntervalMs`（默认 1000）分批提交，最后统一 commit。
- 写入结果只返回相对路径/动作等元数据，不回显正文。
- **三种写操作的路径语义**：

| 工具 | 影响路径 | 冲突处理 |
|---|---|---|
| `kb_store` | 新建 `notes/<project>/<slug>.md` | 同 project 内同名自动追加 `-2`…`-999`，耗尽 `E_CONFLICT` |
| `kb_update` | **不变**：只更新 frontmatter（含 `title` 字段）与正文，`updated` 置当日；文件名不跟随 `title` 改变 | 目标不存在 `E_NOT_FOUND`；返回原 path |
| `kb_rename` | 按新 `title`/`project` 生成新路径；**同时重写 frontmatter 的 `title`/`project`/`updated`**（因此产生新字节与新 sha256，写新对象）；目标目录不存在时创建 | 新目标已存在 `E_CONFLICT`（不自动加后缀）；源不存在 `E_NOT_FOUND` |

- `kb_update` 修改 `title` 只改 frontmatter；如果调用方希望文件名也随之变化，MUST 显式调用 `kb_rename`。`kb_rename` 只接受 `title?`/`project?`，不接受正文；它重写 frontmatter 并落新对象，语义上是"改路径 + 改标题/项目"，不是纯文件移动。
- 读取语义统一见 §5.5：读正文/字段一律从权威对象取；磁盘文件仅用于漂移检测与还原。

### 6.2 删除、改名与恢复

所有操作在单 writer 任务内执行，各自登记 intent；状态点与 §6.13 收敛表一一对应（写文件/改动后置 `file_written`，权威提交后置 `authority_committed`，索引完成后清除）。

- **删除**：intent(delete, source=object, prepared) → 读 `files` 行 → 单事务登记 `trash`（保留对象，按 `(path,sha256)` 幂等）→ 删除文件 → 置 `file_written` → 单事务删除 `files` 行并置 `authority_committed` → 删除索引（Tantivy `delete_term(path)` + commit；`notes_scan` 删行）→ 清除 intent。
- **改名**：intent(rename, source=object, prepared，含 `path`、`target_path`、`old_sha256` 与新字节 `new_sha256`) → 以新路径写文件（**重写 frontmatter，新字节/新对象**）→ 置 `file_written` → 单事务删旧 `files` 行/插新行（`written_by=ai`）并置 `authority_committed` → 索引删旧 doc + 插新 doc（Tantivy）→ **`notes_scan` 删旧 path 行 + UPSERT 新 path 行** → 删除旧文件 → 清除 intent。
  - 目标已存在 → `E_CONFLICT`；源不存在 → `E_NOT_FOUND`。改名不是纯文件移动：frontmatter 的 `title`/`project`/`updated` 与新路径、新对象一致（§6.1）。
- **覆盖**（`kb_update`/合并 replace）：写新版本前把旧版本登记 `trash`（reason=`overwrite`）。
- **回收站恢复**：intent(restore, source=object, prepared) → 校验对象 sha256 → 写回目标文件 → `file_written` → 插回 `files` 行（`written_by=restore`）→ `authority_committed` → 插入索引 doc + `notes_scan` 行 → 删除 `trash` 记录 → 清除 intent。
  - 目标路径已存在 → `E_CONFLICT`（不覆盖）。
- **漂移留证恢复**（`drift restore`）：intent(accept-external, source=external, prepared) → 把留证字节写到目标文件 → `file_written` → 按文件字节写对象并提交权威（`written_by=accept-external`）→ `authority_committed` → 补索引 → 清除 intent。恢复规则与 `index rebuild --accept-external` 相同。
- 删除只作用于目标普通 `.md` 文件，不递归、不清空目录。
- `failed` intent：写入路径与恢复流程在清理前都先写 `daemon.log` 事件 `intent.failed`（`kind`/`path`/`reason`，不含明文）；`doctor check` 从日志统计近期失败并报告，`intent.failed` 不阻塞后续写。

### 6.3 漂移检测与还原

监听事件与启动快扫统一按"path + 文件字节 sha256"判定。判定范围只限 `files` 表中的现存行；回收站记录与未登记路径不参与还原：

| 状态 | 判定 | 动作 |
|---|---|---|
| 有未完成 intent | 事务未完成 | 不还原；记录并交由恢复状态机 |
| 已登记，sha256 不同 | 外部修改 | 留证 → 校验对象 sha256 → 原子还原 → 记日志 |
| 已登记，文件缺失 | 外部删除/改名 | 校验对象 → 按原路径还原 |
| 未登记 | 外部新增 | 保持未索引，计入 `unindexed`，由 `doctor`/`kb_status` 报告 |
| 对象缺失或哈希不符 | 权威损坏 | 拒绝还原，标 corrupt，健康状态降级 |

- 防抖 800 ms（事件窗口 `watch.debounceMs`）；同一路径多事件合并。
- **递归监听**：Rust `notify` 9 的 `RecursiveMode::Recursive` 会遍历子目录并在新目录出现后补扫；应用层仍需过滤忽略规则并限制 watch 数：Linux 上限是 `fs.inotify.max_user_watches`（按 real user，不是 `RLIMIT_NOFILE`）与 `max_user_instances`（fd 数）；捕获 `notify::ErrorKind::MaxFilesWatch`/ENOSPC 后降级为定时快扫（PollWatcher，间隔 `watch.pollFallbackSeconds`，默认 30 s）或拒绝启动并给出调参提示，不得静默丢事件。启动/定期快扫对账兜底。
- 忽略：`.git/`、`.grain/`、`*.tmp`、`~$*`、`*.swp`、`.DS_Store`、非 `.md`、符号链接。
- secrets 同样检测与还原（只搬密文字节，不解密）。
- **原子还原**：临时文件 + fsync + rename；Windows 上目标被无 `FILE_SHARE_DELETE` 的句柄打开时 rename 会失败，按有界退避（默认 5 次，50–1000 ms）重试；仍失败则记录 `drift.restore_failed`、保留 intent `file_written` 并降级，由下次恢复收敛（§6.13）。
- 自写抑制窗口结束 MUST 复核一次字节哈希，避免外部改动被抑制吞掉。
- **同步窗口**：`sync pull` 前在 `sync-state.json` 写入 `syncWindow:{startedAt,preHead,pathCount,paths}`（`pathCount` 为完整受影响数，`paths` 仅 ≤100 条展示样本），窗口内暂停漂移判定；pull 成功后按实际工作区重算权威（`written_by=sync`）并清除窗口。若窗口期崩溃，恢复流程按 §6.13 处理，不得把刚拉取的内容当外部改动还原。

### 6.4 检索

**主路径**：Tantivy，查询与索引共用 §5.6.1 的归一化与分词。查询按空白切成若干 **segment**，每个 segment 内部再按文字类型组合，最后所有 segment 以 AND 连接。

| segment 形态 | 查询表达式 | 说明 |
|---|---|---|
| 纯 CJK（2 字，1 个 bigram） | 该 bigram 用 **`TermQuery`** | 单 term `PhraseQuery` 在 tantivy 0.27 会 `assert!(terms.len() > 1)` panic，禁止构造；2 字查询实测 0.019 ms |
| 纯 CJK（≥3 字，≥2 个 bigram） | 全部 bigram 组成 `PhraseQuery` | 短语 = 同字段 token 位置相邻；消除 bigram AND 的错序误命中（实测 4 字精度 0.973→1.000、6 字 0.571→1.000，召回 1.000）。**标点会切断 CJK run，短语会漏**（`缓存，穿透`） |
| 纯 CJK（1 字） | 主路径用该单字 term（仅命中"单字 run"），同时**强制**触发子串兜底 | 兜底覆盖所有出现位置（含较长 CJK 串内部）；**端到端召回未实测，P0 补验** |
| ASCII/其他单词 | `TermQuery` + 前缀查询 | 前缀覆盖部分复数/时态；小写、NFKC 已归一；单 term 前缀用显式前缀查询（`PhrasePrefixQuery` 单 term 在 0.27 源码可用但 rustdoc 未承诺，或自建 RangeQuery），并设 `set_max_expansions` |
| ASCII 标识符（camelCase/PascalCase） | 整体 term + 拆分 term 的 AND | 例：`GetNamedSecurityInfo` → `getnamedsecurityinfo` AND `get`/`named`/`security`/`info`；实测 7/7 标识符查询命中恰好 50 篇、precision/recall 1.000 |
| ASCII 标识符（含 `_ - . / :` 分隔符） | 拆分后的词组成 **`PhraseQuery`**（不是整体 term：索引里没有 `kb_store` 这个 token）；短语本身已保证各词存在且相邻，不再叠加 AND | `kb_store` → `"kb store"`；`HTTP/2` → `"http" "2"` 同字段相邻。短语只能落在有 positions 的 `title`/`keywords`/`body`；`tags` 是 STRING 无 positions，不能放 phrase |
| 同一 segment 内因标点拆出多个词（如 `v1.2.3`） | 这些词组成 `PhraseQuery`（**仅 ≥2 词；1 词用 `TermQuery`**） | 保序：只 AND 三个 token 时 precision 0.625（50 真值 + 30 decoy），短语为 1.000。**限制**：短语是 token 相邻，`v1.2.3.4`、`v1.2.3,2026-12-04` 也会命中；严格版本文本需候选后过滤 |
| 中英混合（如 `GORM连接池`） | 各 run 表达式 AND（CJK run 按上面的 1 token/≥2 token 规则） | 实测 `GORM连接池` 与 `连接池 GORM` 均命中恰好 50 篇 |
| 其他文字（空格分词脚本） | 同 ASCII 单词规则 | 不做词干化/同义词；无空格脚本（泰/老挝/高棉）未实测 |

- 字段权重：`title` 5 / `keywords` 4 / `body` 1（`tags` 只做过滤，不参与打分）。
- 结果展示：`title`/`keywords` 读 `title_display`/`keywords_display`（原文）；`title`/`keywords` 索引字段不 store，不能用于展示。
- 查询校验：`trim` 后非空、长度 ≤1024 字符；切分后 token 数 ≤ `search.maxQueryTerms`（默认 64；CJK 长查询的 bigram 数约为字数−1，64 个 term 约等于 65 字中文），超出 → `E_INVALID`；`limit` 默认 20、上限 100。
- **用户输入不得直接进入查询语法**：必须先 token 化，再构造 `TermQuery`/`PhraseQuery`/`PhrasePrefixQuery`；禁止 `QueryParser` 解析用户字符串（其自带语法与转义规则）。
- **短语构造最小词数**：任何 `PhraseQuery` 构造前必须检查 term 数 ≥2；=1 时降级为 `TermQuery`（2 字 CJK、分隔符拆分后只剩 1 词、`v1.2.3` 这类场景都适用），否则 tantivy 直接 panic。
- 过滤：`project` 精确 term；`tags` 任一命中（多个 `TermQuery` 的 `Should`）；**tags/project 在写入与查询前都做 NFKC + 小写**，保证 `GORM` 与 `gorm` 命中同一 tag。
- 排序：Tantivy BM25 分数降序；**同分次序由 `TopDocs`/collector 决定，不保证 `path` 序**。需要稳定顺序时用自定义 collector 或候选后排序。
- **子串兜底**：查 `notes_scan.norm_text`（不在对象文件上扫描）。
  - `auto`（默认）：仅当 `rowCount ≤ search.substringAutoMaxDocs`（默认 15000，外推值）**且**（命中数 < `limit × search.substringMinHitsRatio`，或查询含 emoji/无法 token 化的符号）时触发；预算 `search.substringBudgetMs`（默认 150 ms）。实测 2143 篇 p50 7.4–8.0 ms、10k 篇 85 ms，均 recall 1.000、不截断；**50k 篇全量扫描 462–482 ms，150 ms 下会在约 1/3 命中处截断**，因此 auto 默认不在 >15000 篇时触发。
  - `always`：忽略规模与阈值，使用 `search.substringAlwaysBudgetMs`（默认 600 ms）；50k 篇 462–482 ms 可完整扫描、recall 1.000。
  - `never`：关闭全部兜底（包括单字 CJK 的强制兜底）。此时单字 CJK 可能零命中，按 `E_NOT_FOUND`（`data.context.reason="fallback_skipped"`）返回，文案提示"兜底已关闭，可能漏检"，不得报"知识库没有"。
  - `_ - . / :` **均不单独触发**（均为分隔符，实测单独触发会让常见标识符/日期查询多付 4–5 ms）；只有 emoji 或无法 token 化的符号触发。兜底结果按 path 升序追加在主结果之后、按 path 去重、总数按 `limit` 截断，`score=null`；`substringScan` 标记 `"skipped"|"scanned"|"truncated"`。
- **未验证的设计推理**：单字 CJK 的强制兜底、emoji/无法 token 化符号触发兜底，spike 只验证了 MATCH 表达式形状，没有端到端召回实验；P0 必须补验并在 `grain bench` 中记录（附录 C 未验证清单）。
- **不做**拼写纠错、词干化、同义词扩展、模糊匹配：内容由 AI 写入与读取，优化目标是"精确词/标识符/短语召回"，不是人类输入容错。拼写不确定时由调用方自行多试几个词。
- 摘要与 `score` 定义见 §5.6。摘要从权威对象读取；单条对象缺失/损坏时该条 `snippet=""` 并写 `object_integrity` 日志、健康降级，不因单篇摘要失败让整次检索报错（除非全部命中都失败）。
- 结果：单条命中 `{path,title,project,tags,keywords,snippet,score}`；整体结果 `{hits,indexStale,substringScan,totalHits}`（`indexStale`/`substringScan`/`totalHits` 是顶层字段，不重复放进每条命中）。`totalHits` 只统计主路径（不含兜底追加条目），由 `Count` collector 得到：**无删除段时** TermQuery 走 `doc_freq`（O(1)）；一旦有 tombstone（每次 update/delete 都会 `delete_term`，直到 merge），退化为扫描匹配集；`TopDocs` 与 `Count` 是两次查询，宽泛词会付两遍。
- **列表**：`notes list`/`kb_list` 使用与检索一致的 `project` 精确过滤与 `tags` 任一命中过滤，按 `path` 升序分页（`limit` 默认 100、上限 1000；`offset` 默认 0）；数据源见 §5.6（索引 STORED 字段，索引不可用时按页回退权威对象）；索引非 `ok` 时结果带 `indexStale=true`。
- 未就绪：索引未初始化 → `E_BUSY`；版本过高 → `E_UNSUPPORTED`；损坏 → `E_IO`。
- **零命中的诚实语义**（G7）：`E_NOT_FOUND` 与退出码 1 保持不变，但文案与 `data.context.reason` 必须区分检索完整性：
  - `reason="no_results"`（`indexStale=false` 且主路径与兜底都完整执行）→ 固定文案"知识库没有"。
  - `reason="index_stale"`（索引 pending/degraded）→ "索引可能不完整，暂时无法确认知识库没有"。
  - `reason="fallback_skipped"`（`auto` 因规模/设置未执行兜底、或 `never` 关闭兜底，且查询含无法 token 化的字符/单字 CJK）→ "主索引无匹配；字面兜底未执行，可能漏检"。
  - `reason="fallback_truncated"`（兜底预算耗尽）→ "主索引无匹配；字面兜底被截断，可能漏检"。
  - 非 `no_results` 时 MUST NOT 输出"知识库没有"；`structuredContent.substringScan` 同步取 `skipped|scanned|truncated`。

### 6.5 索引重建

重建期间**禁止业务写**（维护门写阻断），**读继续使用当前代际**。

1. 取得写锁；进入维护门（阻写；等待已进入的在途写在检查点前完成）。
2. 漂移守卫：逐文件比对权威记录（分页/流式）。存在漂移/缺失/未登记且未指定 `--accept-external` → `E_CONFLICT`，`data.items=[{path,reason}]`（最多 20 条）与 `data.count`；`reason ∈ drifted|missing|unregistered|corrupt`。
3. `--accept-external` 前置阶段：对每个漂移/未登记路径逐条执行 `intent(accept-external, source=external)`：把当前权威对象（若存在）留证到 `drift/<ts>/` → 用磁盘字节计算 `new_sha256` → 写对象 → 提交权威（`written_by=accept-external`）→ 清除 intent。**缺失路径**单独处理：登记 `trash`（`reason=external_delete`，保留对象）→ 删除 `files` 行 → 索引删除对应 doc；不写回文件（外部删除同样可 `trash restore` 撤销）。任一步失败即中止重建，保留原权威。
4. 建新代际目录 `index/<newgen>/`：创建 Tantivy index（MmapDirectory）、`writer_with_num_threads(1, 200 MB)`（与原型实测一致；daemon 可选 1–2 线程）；从对象流式读取，按 `mtime` 升序逐篇预处理并 `add_document`（索引字段写 token，`title_display`/`keywords_display` 写原文）；`meta.db` 同批写 `notes_scan` 与 `meta`（`builtWith`、`doc_count`、`created_at`）。**原型 schema** 50k 实测建库 **2.31 s**、索引 **10.93 MB**（0.358× 语料）；设计 schema 以 P0 复测为准。
5. **单次 commit 只是不额外产生段；段数由 writer arena 的内存预算决定**（arena flush 即落段）。原型 schema 50k@200 MB 实测能装进 1 段；若超预算，arena 会自动 flush 出多段，收尾必须 `writer.merge(&ids).wait()?`（段数越多，合并重写 posting 的代价越大；不要照搬 6 段的 295 ms）。
6. 校验：`searcher.num_docs()` 等于权威现存行数；记录 `searcher.segment_readers()` 的段数到 `health.json`；`notes_scan` 行数一致；抽样查询（CJK 短语 + 英文）命中数与预期一致；`meta.db integrity_check`。
7. 写 `health.json`（`state=ok`、`segments`、`docCount`、`lastRebuild`）。Linux fsync 代际目录；Windows 没有文档化的目录 fsync API，用 `CreateFileW(FILE_FLAG_BACKUP_SEMANTICS)` + `FlushFileBuffers` 尽力而为（实测可能返回 `ERROR_ACCESS_DENIED` 或直接成功，且成功也不构成 durable 保证；失败只记录降级，不阻断）；原子写 `index/current` 指针。
8. 打开新代际 reader；旧代际在无引用后删除（保留上一代）。
9. 退维护门、释放写锁。

失败：删除新代际目录，保留原代际与权威；`health.json` 写 `degraded`（`reason=rebuild_failed`）；返回 `E_IO`。

> **灾难恢复用途**：若 `authority.db` 损坏/丢失而 `notes/`+`secrets/` 文件仍在，按 §10.3 将损坏的 `authority/` 改名保留后启动（得到空权威库），再执行 `grain index rebuild --accept-external`：扫描范围 = `files` 收录范围（`notes/**/*.md` + `secrets/*.md`；不含 `secrets/.vault/**` 与非 `.md`），所有磁盘条目都被视为"未登记"，按磁盘字节重建对象、权威与索引（`written_by=accept-external`；secrets 只搬密文、不解密）。回收站/审计/分享等历史无法由此恢复，属于已知代价。

### 6.6 密码库

- vault 的 wrap/meta 写操作（`init`/`passwd`/`agent create`/`agent revoke`）同样取写锁，保证备份导出在快照窗口读取 `.vault` 时不被并发修改（§10.4）。
- **初始化**：`grain vault init --password-stdin [--keyfile <path>]`
  1. 生成 32 B DEK、128 bit `vaultId`、32 B 恢复码。
  2. 生成 wraps：password（argon2id）、recovery（raw 32 B）、可选 keyfile（HKDF-SHA256；`--keyfile` 路径不存在时生成 48 B keyfile 并写入，存在时读取并加 wrap）；格式见 §5.13。
  3. 先写全部 wrap，最后原子写 `meta.json`（存在即已创建）；`meta.json` 已存在 → `E_CONFLICT`（不覆盖已有 vault）；`meta.json` 缺失时残留 wrap 视为未创建，下次 init 可覆盖。
  4. 成功不建立解锁会话；恢复码只在本次输出中显示一次；keyfile 文件写后复核权限；不提供 `--json`。
- **解锁**：`--password-stdin` / `--recovery-code-stdin` / `--keyfile <path>`；同一请求只接受一种凭据，按 wrap 类型逐个尝试，任一成功即得同一 DEK（GCM 校验失败计入失败次数）。
  - 会话 TTL 默认 600 s（`vault.sessionTtlSeconds`），从解锁时刻计时、访问不续期。
  - 全局单飞：同一时刻只允许一个 argon2 计算（解锁/初始化/改密共用队列）；argon2id m=64 MiB 会带来约 +65 MiB 的瞬时 RSS 尖峰，见 §9.2。
  - 尽力写系统钥匙串（缓存 `{v,vaultId,dek,unlockedAt,expiresAt}`；读取时 `vaultId` 不匹配则丢弃，避免 vault 替换后误用旧 DEK）：先做写-读-删探针（2–3 s 超时），不可用时只在进程内降级；**禁止回退到明文文件/keyctl**（解密材料落盘会破坏威胁模型），`vault status` 如实报告 keyring 状态。
  - `vault.persistSession=true` 时建立不过期会话；开启需显式设置，`vault status` 必须显示"不过期"。该能力依赖钥匙串：钥匙串不可用时只能是进程内会话，重启后失效（如实报告）。
  - 连续失败达到 `vault.unlockMaxAttempts` 后锁定 `vault.unlockLockSeconds`；失败计数与锁定状态仅保存在内存：重启后清零；离线爆破本就不受服务端限速保护（§8.1）。
- **锁定**：写 `vault-state.json` 的 `lockPending=true` → 清内存 DEK → 删除钥匙串条目 → 成功后 `lockPending=false`。删除失败时返回 `E_IO` 且**保持 lockPending=true**；此后任何命令都 MUST NOT 从钥匙串恢复会话，直到人工 `unlock` 或删除成功。启动时先读 `vault-state.json`，`lockPending=true` 则跳过钥匙串恢复。
- **改密**：需已解锁（DEK 在内存）；生成新 salt/KEK/新 password wrap，**先原子写新 wrap、成功后删除旧 password wrap**（同类型多份 wrap 逐个尝试，崩溃不会导致无法解锁）；条目字节不变，recovery/keyfile/agent wrap 不动；失败保留旧 wrap。
- **agent 凭据**：
  - `vault agent create --label <slug>` 需已解锁；生成 32 B 随机授权码并返回一次（64 个十六进制字符，8 组连字符展示，**只显示一次**）。
  - 材料写在数据目录之外的机器级目录；`label` 为 slug 且同一数据目录唯一。
  - 使用方式：HTTP `/mcp` 请求头 `X-Grain-Agent-Key`（值接受带/不带连字符的 64 个十六进制字符），**同时仍需 Bearer token**。服务端每次验证、允许后仅用于 secrets 类工具（`secret_list/get/set/delete/resolve`），不建立解锁会话。
  - 失败按 label 分桶限速（`vault.agentMaxFailures`/`vault.agentLockSeconds`）；凭据无效时 secrets 工具返回 `E_AUTH`，`kb_*` 工具不受影响。
  - 可即时吊销（`agent revoke`）；材料缺失/损坏按无效处理，不影响主 vault。
- **密码策略**：见 §5.13。
- **读取审计**：返回明文前写审计（fail-closed），通道 `cli`/`mcp`/`mcp-agent-<label>`/`share`。
- **笔记引用**：正文可用 `[[secret:<title>]]` / `[[secret:<title>#<field>]]`；只经 `secret_resolve` 批量解析（1–50 条、逐条审计、部分成功）；引用不阻断笔记操作，不建索引表。
- **读取面与通道**：`vault.list`（IPC，无需解锁）与 `vault.get/set/delete/resolve`（IPC，`channel="cli"|"mcp"`，默认 `cli`）是 secrets 的 CLI/stdio 读取写入面；HTTP MCP 的 `secret_*` 在 daemon 进程内直接调用同一实现，授权与通道见 §8.4（Bearer + agent key；通道 `mcp-agent-<label>`）。返回任何明文前必须成功写审计（fail-closed）。

### 6.7 同步（可选）

- 后端：`sync.backend=none`（默认）或 `git`；`none` 时不执行任何 git 子进程。
- 主仓库根 = 数据目录；只跟踪根 `.gitignore`、`.gitattributes`、`notes/`、`secrets/`（含 `.vault/`）；`.grain/` 永不进仓库。`sync init` 幂等创建/补齐根 `.gitattributes`（`* text eol=lf`），不覆盖用户已有其它行。
- 提交身份：每次 git 调用用环境变量注入固定身份（`GIT_AUTHOR_NAME/EMAIL`、`GIT_COMMITTER_NAME/EMAIL`，如 `Grain <grain@localhost>`），**不依赖也不写用户全局身份配置**；`git config`/`user.name` 缺失不会导致提交失败。
- 字节一致性：每次 git 调用显式 `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false -c core.quotepath=false`（Windows 另加 `-c core.longpaths=true`：Git for Windows 默认拒绝索引/检出超过 `MAX_PATH` 的受跟踪路径，长路径场景要求操作成功且不得传入 `\\?\` 前缀）；数据目录根放 `.gitattributes`（内容 `* text eol=lf`），保证 Windows checkout 不改 LF。注意 git 仍会读用户全局 config（credential helper、`insteadOf` 等），**影响字节/凭据的项必须显式覆盖**；不允许依赖全局 `core.autocrlf`。
- 本地提交：受跟踪范围写入后静默 `sync.quietSeconds`（默认 60）执行一次 commit（只 commit、不 push），消息固定 `sync: local changes`；空改动不提交。
- 启动：按 `sync.pullOnStart`（默认 true）异步 pull 一次，不阻塞就绪。
- 周期：`sync.auto=true` 时按 `sync.intervalMinutes`（默认 180）执行"收拢提交 → fetch → pull --rebase --autostash → push"。
- 冲突：`rebase --abort` 后返回 `E_CONFLICT` 交人处理；**永不** `push --force`、`reset --hard`、自动选边。
- SSH：非交互（`GIT_TERMINAL_PROMPT=0`、`GIT_ASKPASS=`、`GIT_PAGER=cat`、`GIT_EDITOR=true`、`GIT_MERGE_AUTOEDIT=no`），固定 `GIT_SSH_COMMAND`（`BatchMode=yes`、`StrictHostKeyChecking=yes`、`UserKnownHostsFile=<data-dir>/.grain/known_hosts`；Windows 下路径用 `/` 或加引号，避免 shell 吞反斜杠）；主机密钥只来自 `.grain/known_hosts`；`sync trust-host` 展示指纹后 `--yes` 写入。**`.grain/known_hosts` 同时供 sync 与 share 的 git 子进程使用**；分享仓库的 git 调用复用本节的身份注入、超时、杀进程树与输出上限策略。
- 子进程细节：stdin 置空（不继承终端）；stdout/stderr 各设 1 MiB 读取上限，超出截断并继续 drain；解析 stdout 前 MUST 检查截断标志（截断不得当作完整记录）；`sync status`/`sync doctor` 的 git 只读探测 MUST 设 `GIT_OPTIONAL_LOCKS=0`，避免与静默 commit 的 `git add` 抢 `index.lock`（写操作仍用正常加锁）；git 输出先脱敏再进日志；`%aI`/`%cI` 的时间必须按 RFC3339 解析后比较（git 2.34 输出 `+00:00`、2.55 输出 `Z`，禁止字符串比较）。
- 单操作上限 `sync.opTimeoutSeconds`（默认 300 s，1–3600）；超时终止整个进程树（Windows Job Object / Linux 进程组），不能只杀直接子进程（git 的 ssh/pager 孙进程会残留并拖住 `wait`）。
- **杀树竞态**：Windows 上 `CreateProcess` 与 `AssignProcessToJobObject` 之间 git 可能已 fork 孙进程；必须用 `CREATE_SUSPENDED` 创建 → assign 到 Job（`KILL_ON_JOB_CLOSE`）→ 恢复主线程，或超时后按 Job 归属 + 进程树枚举补杀；Linux 用 `setpgid` + `kill(-pgid, SIGKILL)`。P0 需用“assign 前已 fork 孙进程”的用例验证。
- **pull 的崩溃安全**：pull 前在 `sync-state.json` 写 `syncWindow:{startedAt,preHead,pathCount,paths}`（`pathCount` 为完整受影响数、`paths` 仅 ≤100 条展示样本）并持久化；窗口内暂停漂移判定。成功后按工作区字节重算权威（`written_by=sync`），并同步补 Tantivy doc 与 `notes_scan` 行（§6.13.1），再清除窗口。崩溃恢复见 §6.13；收敛集合始终用流式 diff 从 `preHead..HEAD` 重算，不依赖持久化样本（执行细节见下）。
- **执行细节（p2-sync-git 定稿，不改变上述语义）**：
  - **写锁与维护门**：`sync init/config/pull/push/trust-host` 与静默 commit 全部经 daemon 单 writer 的维护队列串行执行（与 `index rebuild`/`backup import` 同一通道）；`sync pull`/`sync push` 全程持写锁 + 维护门，窗口存在期间业务写返回 `E_BUSY`（与 §6.5/§10.4 同语义），读继续使用当前权威/旧索引代际。调度器与手动命令共用同一队列，因此单飞与“忙时跳过”由队列 + 调度器标志共同保证，不并发启动两个 git 子进程。
  - **`syncWindow` 的来源与刷新**：pull 前先原子写 `syncWindow{startedAt,preHead,pathCount:0,paths:[]}`（受影响集合尚不可知）；pull 成功后用**流式路径清单**从 `<preHead>..HEAD` 重算完整受影响集合（空仓库 `preHead=null` 时用 `ls-files -z`；禁用 rename 推断，改名按旧缺失/新存在各一次，§6.13.1），把 `pathCount`（完整数量）与 ≤100 条 `paths` 样本写回窗口，再按**完整集合**逐路径收敛，最后清窗口。启动恢复同样用流式 diff **重新计算**完整集合、逐路径收敛，绝不使用持久化样本做收敛输入。`preHead == HEAD` 时清窗口且不改任何行。`sync status` 展示 `pathCount` + 样本（§7.4）。流式超限 `paths_overflow`、重算/收敛/index 提交的**任何失败**都保留窗口并置 `stuck=true`（业务写 `E_BUSY`，doctor 报 `sync.window_stuck`）。`preHead` 在尚无提交的空仓库为 `null`，与“无 HEAD”比较视为相等。
  - **诊断输出 vs 机器可读输出（p2-sync-git 计划修正）**：git 子进程的 **诊断** stdout/stderr 仍各自限量 1 MiB、超限截断后继续 drain 丢弃，结果只用于错误分类/日志且**截断后不得当作完整记录解析**（日志前脱敏）。用于收敛的**路径清单**（`git status --porcelain -z`、`git diff --name-only -z`、`git ls-files -z`）改走独立的**流式通道**：stdout 逐块（8 KiB）读取、按 NUL 切分并增量累积路径，不进入 1 MiB 诊断缓冲、也不保留原始 stdout，因此 5 万级路径不受诊断上限影响；stderr 仍按 1 MiB 截断（仅诊断）。流式通道文档化上限：**≤200000 个路径、累计路径字节 ≤64 MiB、单路径 ≤4096 字节**（累计/单路径按路径本身字节计，`status` 的 `XY ` 前缀不计）；任一上限超出 → `E_IO`（`context.reason: paths_overflow`），**丢弃已收集的部分结果**，并在**写任何权威/索引变更之前**失败（pull 场景窗口保留并由 §6.13.1 恢复收敛给出可操作提示）；`sync doctor`/`sync status` 的可操作条件沿用 §10.3/§7.7。超时语义不变：`sync.opTimeoutSeconds` 到期杀整棵进程树（§6.7 上文）。
  - **`secrets/.vault/**` 变化**：pull 改变该目录下字节时，失效内存 vault 会话并只读重读 `secrets/.vault/meta.json`（不解锁、不阻塞 notes/index，§6.6）；元数据损坏按 §10.3 让 vault 操作报 `E_IO`，notes/index 继续可用。
  - **`sync-state.json` 损坏或高版本**：该文件属于 §5.1 的“运行期/可重置”状态；缺失按空状态处理，解析失败或 `v > 1` 记日志后按空状态继续，**不**阻塞启动也不得因此失败；所有写入走 §5.11 的原子写（同目录临时文件 + fsync + rename，Linux 写后 fsync `.grain/`）。
  - **失败与恢复**：pull 失败（冲突/超时/IO）先按 §6.7 冲突规则做安全中止（`rebase --abort`，绝不 `reset --hard`/`force`），再按 `preHead == HEAD` 判定清窗口；git 仓库不可用则保留窗口并置 `stuck`，写命令 `E_BUSY`、`sync doctor` 报 `sync.window_stuck`（§10.3）。窗口持久化必须在 git 子进程启动之前完成（§10.1 `sync pull` 中途行）。
  - **空仓库初始化**：`sync init` 在**尚无提交**的仓库上把未出生分支统一为 `main`（保证两台机器创建的仓库同名分支，否则 pull 找不到远端分支），并为 `.gitignore`/`.gitattributes` 创建一次初始提交（消息同静默提交 `sync: local changes`）。否则第二台机器 `sync init` 生成的同名未跟踪文件会让首次 `pull` 以 “untracked working tree files would be overwritten by merge” 中止。已有提交的仓库只补配置与远端，不改分支、不自动提交。

### 6.8 备份导出与导入

**导出** `grain backup export --out <zip|dir> [--part-max-bytes <n>] [--yes]`：
- 内容：`manifest.json`（单包）或 `backup.json`（分包目录）+ `notes/**` + `secrets/**`（含 `secrets/.vault/**`）+ `authority.json`（仅现存 `files` 记录，不含回收站与对象字节）。
- **不含** `.grain/` 其余内容（索引、审计、日志、设置、分享、同步状态）。
- 流式写 zip 并同时计算逐文件 sha256；写完 fsync + 原子 rename。**一致性与并发**：导出只需在写锁内生成 `files` 行快照与清单（毫秒级），随后释放写锁，按快照 sha256 流式读不可变对象；`secrets/.vault/**` 不在 `files` 表，须在同一快照窗口按磁盘字节读取并校验；导出期间被快照引用的对象与 `.vault` 文件不得被 GC/清理（临时引用登记或 GC 排除近期对象）；源数据在导出期间变化不影响本次快照。**确定性写出**：条目按 `path` 码点升序、mtime 显式固定为 `createdAt`、权限显式固定 `0644`（目录 `0755`）、不写平台相关 extra 字段；`zip` 的默认 mtime 是"当前时间"、默认权限不固定，必须显式设置。同一内容在 Windows/Linux 产出字节一致的包（便于分享校验与去重）。
- 读取端 MUST 支持 Zip64（第三方/历史包可能使用）；默认限额（单卷 ≤2 GiB、文件数 ≤20000）不依赖 Zip64；若 `backup.partMaxBytes` 配置到 >4 GiB−余量，写出端必须显式启用 Zip64（`large_file(true)`）。
- 导出不需要解锁 vault（只搬运密文）；输出文件权限受限；覆盖已存在文件必须 `--yes`。
- **未登记文件（`skipped`）**：`notes/**/*.md`、`secrets/*.md` 中**未登记**（不在 `files` 表）的漂移文件，以及内容域内为符号链接/逃逸项的条目，不进入包并计入返回的 `skipped` 计数，人类输出提示先 `index rebuild --accept-external` 收编；`secrets/.vault/**` 不在 `files` 表，其普通文件按本节内容条款**按磁盘字节入包**（只排除符号链接/逃逸项）。`manifest.files`/`backup.json.files` 与包内内容文件因此严格相等，`authority.json` 只含当前 `files` 记录。
- **目标存在语义**：单包目标文件或分包目标目录已存在时，**无 `--yes` MUST 返回 `E_CONFLICT`**（`data.context.reason: target_exists`），目标字节/内容不变且不残留临时文件；`--yes` 才允许覆盖/替换。
- **单包**：`--out` 以 `.zip` 结尾且总字节 ≤ `backup.partMaxBytes`（默认 2 GiB）→ 一个 zip，内含 `manifest.json`。
- **分包目录**：总字节超过阈值或 `--out` 是目录 → 写多卷目录：
  - `backup.json` v1（顶层清单：`backupId`、`createdAt`、`counts`、完整 `files[]`、`parts[{name,bytes,sha256}]`）；
  - 卷名固定为 `part-<四位零填充序号>.zip`（`part-0001.zip` 起，`parts[]` 按名称升序）；每卷 ≤ `backup.partMaxBytes`，卷内只放内容文件与 `authority.json`（仅第 1 卷），不放清单；
  - 分包前先按计划计算总字节，超限且 `--out` 是文件 → `E_INVALID`（`context.reason: size_limit`，提示改用目录），**零写入**；
  - 目标目录已存在时：无 `--yes` → `E_CONFLICT`（`target_exists`，不修改目录）；`--yes` 先读旧 `backup.json`，导出成功后**只删除旧 `parts[]` 中列出且新清单不再引用的 `part-*.zip`**，不删除目录内其它文件（命名/清理规则不作用于非 `part-NNNN.zip` 形态的文件）。**失败的 `--yes` 重导不得破坏已有可用包**：旧 `backup.json` 只能在新清单成功发布后被替换/删除；新清单尚未发布前失败，必须保留旧清单与旧卷，使上一份备份仍可按旧清单读取（新写出的临时卷清理即可）。
- **限额**：单文件 ≤64 MiB、单卷 ≤`backup.partMaxBytes`（默认 2 GiB）、总字节 ≤`backup.maxBytes`（默认 128 GiB）、文件数 ≤20000、卷数 ≤`backup.maxParts`（默认 64）、manifest/backup.json ≤8 MiB（`authority.json` 防御性同限 8 MiB）；超限 → `E_INVALID`（`context.reason: size_limit`）。

**导入** `grain backup import (--from <zip|dir> | --resume <restoreId>) [--mode merge|replace] [--on-conflict ours|theirs|keep-both] [--curate] [--offline] [--yes]`（默认经 `backup.import` IPC 在 daemon writer 维护队列上执行；`--resume` 时现场已含包、`--from` 可省略；`--offline` 在 CLI 进程内以独占数据目录锁执行）：
- 单包：读 `manifest.json`；分包目录：读 `backup.json`，先按 `parts[]` 校验每卷 sha256/字节，再把各卷解到 `.grain/backup-restore/<restoreId>/data/`，最后用顶层 `files[]` 做逐文件校验（路径白名单、集合严格相等、各卷文件不重叠、sha256/bytes、zip-slip/符号链接、限额）。
- 失败零改动；`restoreId` 由 `backup.json.backupId` 或单包 `manifest.json.backupId` 派生。
- `--mode merge`（默认）：同路径同内容跳过；不同且未给 `--on-conflict` → `E_CONFLICT` 零写入；`ours`/`theirs`/`keep-both` 显式处理。
  - **冲突预检**（只读，第一次写之前完成）：对整个包的 `files[]` 逐项与目标比对，分类 `same`（跳过多）/`new`（新增）/`diff`（同路径不同内容）/`case-collision`（NFC+casefold 后与目标已有路径相同但精确路径不同）；目标存在性以 `files` 表为准，未登记但磁盘存在的文件同样算占用（不得静默覆盖外部字节）。任一 `diff`/`case-collision` 且未给 `--on-conflict` → `E_CONFLICT`，`data.items` 列出**全部**冲突路径、`data.count` 为总数，零写入。
  - `ours` 保留目标并跳过（计入 `skipped`）；`theirs` 覆盖（旧版本先登记 trash `reason=overwrite`；`case-collision` 时写入目标现有路径以保持只有一个文件）；`keep-both` 仅适用于 notes，在同一 project 内用 §5.2 的 slug 冲突函数生成 `-2…-999` 新路径，新笔记 `provenance.original_path` 记包内原路径，后缀耗尽 → `E_CONFLICT`（`keep_both_exhausted`）零写入。secrets 的密文 AAD 绑定精确路径（§5.3），merge 不解密，因此 `keep-both` 对 secrets 冲突保留目标并计入 `skipped`，`theirs` 对 secrets 的 `case-collision` 返回 `E_CONFLICT`。
  - 包内 `secrets/*.md` 外壳的 `vault` 字段必须与导入后生效的密码库一致（包内 vault 被采纳/保留时取包内 `vaultId`，否则取目标现有 `vaultId`）；不一致或没有任何可用密码库 → `E_INVALID`（`vault_mismatch`，指出条目）零写入。
  - 导入写入按 §6.1 的 intent → 文件 → 对象 → 权威顺序，`written_by=import`；索引逐文件增量更新、批量 commit 并同步 `notes_scan`（§6.1 ⑥）。首次写之前调用 `Engine::ensure_write_space()`（§10.2）。
- `--mode replace`：必须 `--yes`；旧 `notes/`、`secrets/` 移入 `.grain/backup-<ts>/`（`backupDir`/`movedAside`/`restored` 进度按先进 `journal.json`，见 §5.13）；新数据写入；权威从落位文件重建（清空 `files` 行后按 `notes/**` + `secrets/*.md` 逐文件写对象与行，`written_by=import`，**保留** `trash`/`intents`/审计）；索引全量重建（新代际，旧代际保留到无 reader）；失败在同一恢复状态机内回滚（删除新数据、移回旧目录、按恢复后的文件重建权威与索引、清理本次新增且无引用的对象）；旧目录永不自动删除。
- **vault 建立规则**：目标目录没有 vault → 采用包内 `secrets/.vault/**`（校验 meta/wraps 后启用，失效会话）；已有同 `vaultId` → 保留目标 vault，跳过包内 vault 文件；不同 `vaultId` → merge 返回 `E_CONFLICT`，replace 允许整体采用包内 vault（需 `--yes`）。
- `authority.json` 与文件逐项校验：哈希不符 → `E_INVALID`；导入后按文件重建对象与权威记录（`written_by=import`）。
- 索引：`--mode merge` 逐文件增量索引（Tantivy doc 删旧/插新 + `notes_scan` 删旧/插新 + 批量 commit，同 §6.1 ⑥）；`--mode replace` 全量重建（§6.5）。
- 包内文件若会被解析为笔记（`notes/**` 或 curation 指定），须按 §5.2 校验正文（>8 MiB 或含被禁止控制字符 → `E_INVALID`，与 §8.6 一致）；不作为笔记处理的文件（如 file 快照原件）不受 8 MiB 限制，仅受包限额约束。
- 写入阶段：`--mode replace` 全程进入维护门；`--mode merge` 逐文件 intent 写入、同样持写锁与维护门（不阻塞读，检索用旧/当前代际），`notes.*`、`index.*`、`doctor.check`、`share.create/update/review/merge` 与 MCP `kb_*` 返回 `E_BUSY`；按路径读取（`notes.get`/`kb_get`）在 replace 搬移窗口返回 `E_BUSY`；`backup.*` 不受影响。**watcher/对账必须退出整个导入窗口**：`import_active`（IPC 入队前至响应后）与 `replace_move_window`（replace 搬移窗口）置位期间，`reconcile_paths`/`startup_reconcile`/watcher 全量扫描一律跳过，绝不把导入的目录搬移/逐文件写入判为外部漂移并 `drift.restore` 旧对象覆盖新树（导入自身按包与 journal 重建权威与索引）。新导入在维护门已被其他长任务（重建/同步窗口/启动对账）占用时立即 `E_BUSY`、不排队。`syncWindow` 卡住（`window_stuck`）时 merge/replace/resume 均 `E_BUSY` 零改动。大批量 merge 的写阻断时长与包规模成正比，导入前应由 `--mode replace`（离线）或分批包控制时长。
- `--curate` 两阶段：首次只建待梳理现场并返回 `restoreId` 与 `curationPath`（`curationPath` 是期望写入的 `<site>/curation.json` 路径，phase 1 不生成该文件）；phase 1 除包校验外也执行 merge 只读预检里不依赖写锁的包 vault 采纳规则校验（例如目标 vaultId 不同 → `E_CONFLICT`），避免生成一个永远无法应用的现场。AI/用户写 `curation.json` 后 `--resume <restoreId>` 校验绑定再写入。`curation-pending.json` 记录 `packageSha256`（定义见 §5.13：单包 = `manifest.json` 字节 sha256；分包 = `backup.json` 字节 sha256 与按名称升序的 `parts[]` 记录串联后的 sha256）与 `sourceSetSha256`；`curation.json` 的 `restoreId`/`packageSha256`/`sourceSetSha256` 必须与之相等。`--resume` 会按现场的 `fileCount`/`bytes`/`sourceSetSha256` 复验现场内容，不符 → `E_IO`（`site_invalid`）零写入并保留现场。`items`/`secrets` 未列出的文件默认 `add`（只加不覆盖：目标路径已存在无论内容相同与否都跳过并计入 `skipped`，**永不 `E_CONFLICT`**），显式 `skip` 才不导入，显式 `replace` 覆盖并把旧版本登记 trash（`reason=overwrite`；内容相同则不写、计入 `skipped`；secrets 的 `case-collision` 与 merge `theirs` 同规则拒绝）。`--resume` 找不到现场 → `E_NOT_FOUND`（`site_missing`）；curation 缺失/格式错/路径不属于包 → `E_INVALID`（`curation_invalid`）；`v>1` → `E_UNSUPPORTED`（`curation_version`）；绑定不符 → `E_CONFLICT`（`curation_binding`）；均零写入并保留现场。`--curate` 与 `--resume` 互斥、`--curate` 只使用 merge 语义（与 `--mode replace` 同用 → `E_INVALID`），`--resume` 忽略 `from`/`onConflict`。两阶段之间**不持锁**：daemon 可以启动，pending 现场保留；`--resume` 按当时目标状态执行 merge/冲突规则（不做阶段 1 快照一致性承诺）。
- **`--offline`**：不依赖 daemon，以独占方式打开数据目录（临时单写者），用于权威库损坏、daemon 无法启动时的恢复；支持 `--mode merge|replace`、索引重建、**以及 `--curate`/`--resume`**（curation 是文件协议，不依赖 MCP；AI 直接写返回的 `curationPath`）。离线导入期间 daemon 必须已停止；成功后释放锁，daemon 下次启动正常。锁在成功或失败后都释放（进程退出/崩溃由 OS 释放），后续 daemon 启动不得要求人工清理。**打开数据目录时先收敛崩溃的 restore 现场（verify W-1）**：与启动恢复第 4 步完全同一实现（`recovery::backup`，幂等），在导入前把 `moving-aside`/`applying`/`rolling-back` 现场回滚、`rebuilding-index` 前滚、`staging`/`validated`/完成现场清理；`curation-pending.json` 现场保留。若存在无法收敛的现场（journal 损坏/未知相位/回滚失败）→ `E_IO`（`restore_site`）保留现场并提示先 `grain daemon start` 让启动恢复收敛，**不得在未收敛现场上报告导入成功**（否则下次 daemon 启动会按 journal 静默回滚本次导入）；收敛成功后才继续导入。
- **覆盖与回收站**：merge 的 `--on-conflict theirs` 与 `--curate` 的 `replace` 覆盖已有内容时，旧版本先登记 trash（`reason=overwrite`，与 `kb_update` 一致），保证导入后可撤销；secrets 覆盖同样以旧密文字节入 trash。`ours` 保留目标不改；`keep-both` 写新路径、不覆盖。
- **`--curate` 的 `add` 语义**：`add` 只加不覆盖。目标路径已存在（无论内容是否相同）即跳过：内容相同视为无操作、内容不同也不报冲突，两者都计入结果 `skipped`；显式 `skip` 不导入；只有显式 `replace` 覆盖并进 trash。因此 `add` 永不产生 `E_CONFLICT`。
- **`E_LOCKED` 语义**：`--offline` 用与 daemon 相同的 `daemon.lock` 独占打开数据目录；锁被占用（daemon 正在运行，或另一个离线导入/离线进程持有）→ `E_LOCKED`（`data.context.pid` 尽量给出），零改动、不等待、不抢占、不自动杀进程。daemon 运行时收到 `offline:true` 的 `backup.import` IPC 请求 → `E_INVALID` 并提示改用 CLI 离线模式（`offline` 只存在于 CLI，不经 IPC）。
- **`--offline` 权威损坏隔离**：离线打开数据目录时若权威库（`.grain/authority/`）不可读/损坏，导入前把该目录整体改名为 `.grain/authority-corrupt-<ts>/`（`<ts>` 为 UTC 时间戳 `YYYYMMDDTHHMMSSZ`，与漂移留证同口径）保留证据，初始化空权威库后继续；该行为在导入结果中以 `recoveredAuthority:true` 报告，并写入日志与 `doctor`。只改名不删除，用户可人工回退；隔离失败 → `E_IO` 零改动。
- **包路径判定（两平台同一）**：包内路径一律 `/` 分隔、必须是 NFC 形式；`..`、绝对路径、盘符、反斜杠、控制字符、符号链接条目、以及 NFC+casefold 后重复的条目一律按路径非法拒绝，`E_INVALID`（`data.context.reason: path_escape`），不因平台不同而放行。

### 6.9 分享出站

- `share create [--projects] [--tags] [--since] [--with-secrets] [--out] [--remote]`：
  - 生成 `snapshotId`（32 个十六进制字符）与 32 B 快照密钥（`keyId`）；独立分享 git 仓库（默认 `.grain/shares/outbound/<snapshotId>/repo`，`--out` 可指向外部目录）。
  - 内容：`grain-share.json` v1 + 按 `--projects`/`--tags`/`--since` 筛选的 `notes/**`（明文）+ **仅当显式 `--with-secrets` 时**导出的 `secrets/**`（用**快照密钥**重加密，AAD `share:v1:<snapshotId>:<version>:<path>`）。默认不含 secrets，避免误把全部密码随笔记分享出去；选择记录写入登记的 `selection.withSecrets`。
  - **一致性与并发**：写锁只用于生成选择清单与 `grain-share.json` 快照（毫秒级），随后释放写锁，按快照 sha256 流式读不可变对象构建 repo；构建期间被快照引用的对象不得被 GC，主数据变化不影响本次快照。含 secrets 时要求主 vault 已解锁。
  - 不含 `.grain/`、**`secrets/.vault/**`（vault 元数据/密钥包装不随分享包出站，只有备份包包含）**、密钥材料、符号链接、临时文件；分享包内只有 `secrets/*.md` 条目本身。
  - 可选 push（普通 push，永不 force）。
- `update <snapshotId>`：全量重建为 `version+1`，`snapshotId`/`keyId` 不变，按登记筛选（含 `selection.withSecrets`）复现；内容不变也 +1；`--message`（单行 ≤200 字符）写入新清单的 `message` 字段。
- `list`/`status`：只读；`status` 输出与主数据区差异（notes 按 sha256；secrets 需解锁后按载荷比较，未解锁显式标注）。读取前先按 §5.13 的规则从实际仓库对账登记。
- `delete`：删本地仓库与登记；按"实际存在的分享仓库当前清单 ∪ 登记中的 `keyId`/`retiredKeyIds` ∪ 暂存引用"清理无引用密钥；扫描不完整时跳过清理并告警；`--remote` 只支持本地文件系统远端且需 `--yes`。
- `export`：生成一次性 zip/目录包（根含 `grain-share.json` 与同版本内容文件，格式与 `share pull` 的 zip 输入一致）；默认不含密钥；`--embed-key` 必须 `--yes` 并输出强警告。
- 密钥管理：`share key show/export`、`share rotate-key`（换 `keyId`、重加密当前版本、**version 不递增**、旧 `keyId` 记入 `retiredKeyIds` 保留、不撤回历史）；`share key import <stagingId> --file <keyFile>` 需校验 keyFile 结构、`keyId`/`snapshotId` 与暂存绑定一致；暂存含 secrets 时再解一条做 GCM 抽查，失败 `E_INVALID` 零写入。
- **构建与替换**：内容先在 `.grain/shares/outbound/<snapshotId>/.tmp-*` 构建；替换时把当前 repo 改名为 `.prev-*`，新 repo 落位后原子写登记，成功再删 `.prev-*`；失败/中断由启动恢复扫描（§6.13 第 5 步）按 `grain-share.json` 的 `version`/`keyId` 与登记判定保留或回滚。
- 快照密钥内部唯一事实源：`.grain/shares/keys/<keyId>.key`（32 字节，受限权限）；keyFile v1 只用于导出/导入边界。`rotate-key` 后旧密钥不得被 GC（`retiredKeyIds` 是引用来源之一），直到快照被删除。
- **锁定态**：`create`/`update` 若 `--with-secrets`（或登记已含 secrets），需要主 vault 已解锁（否则 `E_AUTH` 零写入）；不含 secrets 可在锁定态执行。`share status` 在未解锁时标注 `secretsPayloadsCompared=false`，不把不完整当完整。

### 6.10 分享入站暂存

- `share pull <source> [--kind auto|git|dir|zip]`：
  - 来源识别：远程 URL → git（浅克隆 `--depth 1 --no-recurse-submodules`）；zip 魔数 → zip；含根清单目录 → dir。
  - 把包当不可信输入：清单校验（版本/类型/排序/counts 交叉）、路径白名单与跨平台拒绝矩阵、条目集合严格相等、逐文件 sha256/bytes、限额；拒绝 zip-slip、符号链接、submodule、大小写/NFC 重复、未知条目。
  - 先写 `.tmp-*` 再整目录 rename 到 `staging/<key>/<version>/`；元数据 `staging.json` v1。
  - 状态由密钥文件派生：密钥存在且 32 B → `ready`，缺失 → `locked`。
- `import-file <file...>`：每个文件独立一个内容哈希快照（`stagingId=<sha256>@1`），原样保存到各自快照的 `files/<safe-name>`；`--group` 只写入 `staging.json.group` 作为展示分组，不改变快照粒度；单次调用返回 `[{stagingId,path,name,bytes}]`。限额与分享包一致（单文件 ≤64 MiB、单次总字节 ≤2 GiB、文件数 ≤20000，超限 `E_INVALID` 零写入）。`kind=file` 快照**只能读/清理，不能 `merge`**（`merge` 仅接受 `kind=share` 且带清单的快照）。
- `verify`/`staging list`/`staging inspect`：只读校验与展示；暂存状态**只从密钥文件派生**（`staging.json.status` 是持久化镜像，读取端不复用）。
- `clean <stagingId>`：删除暂存快照并按**四**来源引用集合清理无引用密钥（当前登记 ∪ 存在快照的历史清单 ∪ `retiredKeyIds` ∪ 其它暂存引用）；扫描不完整时拒绝 GC。
- 暂存区不索引、不进主仓库/备份、不被 MCP 检索；只经只读 `staging_list`/`staging_read` 暴露。`staging_read` 单次读 ≤4 MiB、单次响应 ≤8 MiB；超过 4 MiB 的文件用 `offset`/`length` 分页读完（每次 ≤4 MiB，直到 `totalBytes`），`truncated=true` 表示还有后续；分享快照若需完整内容也可走 `share merge`，评审产物不含超大文件全文。

### 6.11 审查

- `share review <stagingId>` 只读计算五类信号：路径冲突、完全重复、疑似重复、主题重叠、同 project 提示；算法、阈值与 `review.json` 的 `details` 结构见 §5.13。
- 在暂存目录内原子写 `review.md`、`review.json` v1、`review-prompt.md`、`decisions.json` 模板（已存在不覆盖）。
- secrets 只比较字段 key 为 `username`/`url` 的值（存在时）；未解锁时标注 `payloadCompareSkipped:"vault_locked"`；其余字段与明文不进入任何产物。
- 不取写锁、不改主数据/索引/暂存原文件；不调用 AI、不联网。

### 6.12 合并

- `share merge <stagingId> --decisions <file> | --curated | --force --yes`，可配 `--dry-run`、`--keep-staging`；`stagingId` 必须是 `kind=share`（file 快照只能读/清理）。
- 流程：计划（dry-run 结束）→ 写锁 → 维护门 → 暂停监听 → `merge.journal` v1 → 逐文件 intent + 原子写（notes 注入 provenance；secrets 用快照密钥解密后以主 DEK 新 nonce/主 AAD 重加密）→ authority 提交 → 增量索引（Tantivy 删除旧 doc + 添加新 doc；**`notes_scan` 删旧 path 行 + UPSERT 新行**；批量 commit）→ `merged.json` → 清理暂存与无引用密钥 → 恢复监听 → 退门 → 释放锁 → 通知同步。
- 默认只加不覆盖：目标存在且决策未显式 `replace`/`rename` → 跳过并计数；`replace` 才覆盖；`rename` 目标必须不存在。
- `--force --yes`：跳过审查/决策，一律只加不覆盖；缺服务端 `confirm:true` → `E_INVALID`。
- 失败：保留 journal/`merged.json`/暂存 + `.keep-staging` 保护标记；已写文件与权威一致，索引 pending 可补；同一决策重试续做（跳过已写项），决策摘要变化 → `E_CONFLICT`。
- **锁定态**：暂存或决策含 secrets 时要求主 vault 已解锁；未解锁 → `E_AUTH` 零写入（提示先 `vault unlock`）。只合并 notes 时不需要解锁。
- 清理只在索引补写完成后执行；`--keep-staging` 保留现场。
- 已合并（`merged.json` 存在）且现场被 `--keep-staging` 保留时，再次执行幂等返回"已合并"，写入 0；现场已清理则返回 `E_NOT_FOUND`。

### 6.13 恢复状态机

唯一入口 `recovery::run`。启动期在"监听尚未启动"时调用（维护门暂停为 no-op）；运行期在写锁 + 维护门 + 监听暂停下调用。顺序固定：

1. **整理索引代际**：若 `current` 缺失或指向的目录不可用，标记"索引需构建"。
2. **扫描 `intents`**（按 `created_at` 升序，逐条收敛，见下表）。
3. **同步窗口**：若 `sync-state.json` 存在未清除的 `syncWindow`，按 §6.7/§6.13.1 的规则用流式 diff 从 `preHead..HEAD` **重算完整收敛集合**（不依赖持久化样本）并逐路径收敛，失败置 `stuck` 保留窗口，成功后清除窗口。
4. **备份现场**：扫描 `backup-restore/*/journal.json` 与 `backup-restore/*/curation-pending.json`。按 §5.13 的相位表收敛：`staging`/`validated` 清理残留（尚未写用户数据），`moving-aside`/`applying`/`rolling-back` 回滚（移回旧 `notes/`/`secrets/`、删除新数据），`rebuilding-index` 前滚（第 7 步按恢复后的文件重建索引后标记 `completed` 并清理现场），`completed`/`rolled-back` 只清理残留；未知或损坏相位不改数据、保留现场并由 `doctor` 报告；存在 `curation-pending.json` 的现场视为合法待梳理现场、跳过清理。清理失败保留现场并报告，不把未完成导入当作成功。收敛必须幂等。回滚按 journal 的 `backupDir` 关联 `.grain/backup-<ts>/`：`moving-aside` 只把已搬走的目录移回（工作区中新数据尚未落位，不删除工作区目录）；`applying`/`rolling-back` 先删除半写入的新数据再移回旧目录；回滚完成后在**同一轮启动恢复内**按恢复后的文件重建权威与索引，保证权威不残留半写入内容（第 7 步的索引修复因此是幂等的）。`rebuilding-index` 前滚在第 7 步按恢复后的文件重建权威与索引，成功后写 `backup-<ts>/marker.json`、journal 置 `completed` 并清理现场；同一现场只完成一次。
5. **分享出站现场**：扫描 `shares/outbound/*/repo`、`.tmp-*`、`.prev-*`。判据：先比 `grain-share.json.version` 与登记 `version`；版本相同但 `rotate-key` 刚发生（版本不递增）时再比 `keyId`——manifest 的 `keyId` 等于登记 `keyId` 或属于 `retiredKeyIds` 即视为一致。一致 → 保留并删 `.prev-*`/`.tmp-*`；不一致 → 恢复 `.prev-*` 并删 `.tmp-*`，回滚后新 key 文件若无人引用由 GC 处理。登记缺失时按 §5.13 从仓库清单对账补登记。扫描不完整时不得删除任何目录，只报告。
6. **合并现场**：扫描 `shares/staging/*/*/merge.journal`，只报告（写 `health.json` 与日志），不自动前滚。
7. **补索引 pending / 构建索引**：按权威记录补写或新建代际（§6.5）。
8. **校验对象**：对 `files` 与 `trash` 引用的对象做抽查哈希；缺失/不符标 corrupt 并降级。
9. 全部完成或明确降级后才恢复监听、退门、释放锁。

**统一口径：补索引 = Tantivy doc（按 path 删旧/插新）+ `notes_scan` 行（按 path 删旧/插新）+ commit；三者缺一不可。**

**意图收敛规则（kind × state）**：每行都给出"判定依据 → 动作"，动作完成后才清除 intent。

| kind / source | state | 判定与动作 |
|---|---|---|
| write / object | prepared | 文件不存在或哈希 ≠ `new_sha256` → 无副作用，清除 intent；文件哈希匹配 → 写对象 + 提交权威（`written_by` 取 `intents.written_by`）+ 置 authority_committed → **同轮**补索引 → 清除 |
| write / object | file_written | 文件哈希匹配 `new_sha256` → 写对象 + 提交权威 + 补索引 + 清除；不匹配 → 用 `old_sha256` 对象回滚文件（为空则删除文件）→ 写 `intent.failed` 日志 → 清除 |
| write / object | authority_committed | 补索引，清除 intent |
| write / object | failed | 写 `intent.failed` 日志（含 reason）后清除；`doctor` 从日志统计报告 |
| delete / object | prepared | `files` 行仍在 → 按 `(path,sha256)` 幂等补记 `trash` 并完成删除（文件如仍在则删除，`files` 行删除，索引 doc 删除，置 authority_committed，补索引）；已删除且索引 doc 仍在 → 删 doc；完成后清除 |
| delete / object | file_written / authority_committed | 按"文件是否还在 / files 行是否还在 / 索引 doc 是否还在"逐项幂等补完（含 `notes_scan`），再清除 |
| rename / object | prepared | 新文件不存在 → 清除（旧文件仍受旧 `files` 行管理）；新文件哈希匹配 `new_sha256` → 删旧 files 行/插新行、删旧文件残留、补索引（Tantivy + `notes_scan`），清除；新文件存在但哈希不符 → 写 `intent.failed` 日志后清除（不推断外部内容） |
| rename / object | file_written | 同 prepared 的匹配分支；另删除旧文件残留 |
| rename / object | authority_committed | 补索引：按旧 `path` 删 Tantivy doc 与 `notes_scan` 行、按 `target_path` 插新 doc/新行并 commit（不假设已删）；如旧文件仍在则删除；清除 |
| restore / object | prepared | 目标文件不存在 → 从对象写回 → 置 `file_written` → 同轮补 authority/索引、删除 trash 记录 → 清除；已存在且哈希一致 → 补 authority/索引、删 trash → 清除；不一致 → 写 `intent.failed` 日志（冲突留报告）并清除，不改目标文件 |
| restore / object | file_written / authority_committed | 幂等补完 authority/索引、删除 trash 记录，清除 |
| accept-external / external | prepared | 目标文件不存在或哈希 ≠ `new_sha256` → 清除（外部字节已不在，不做推断）；匹配 → 写对象 + 提交权威（`written_by=accept-external`）→ authority_committed → 同轮补索引 → 清除 |
| accept-external / external | file_written / authority_committed | 幂等补完 authority/索引，清除 |
| 任意 kind | failed | 写 `intent.failed` 日志（含 `reason`）后清除；`doctor` 从日志统计报告 |

> 前滚到 `authority_committed` 的行 MUST 在**同一次处理内**继续补索引并清除 intent，不得留到下一轮启动；否则重启期间索引与 `notes_scan` 会长期不一致。补索引定义见本节统一口径。

#### 6.13.1 同步窗口崩溃收敛

- **逐路径收敛**（`syncWindow.paths` 同时包含删除/改名涉及的新旧路径）：
  - 路径存在：按工作区字节重算 → 更新权威（`written_by=sync`）→ Tantivy doc 删旧/插新 → `notes_scan` 删旧/插新。
  - 路径不存在：删除 `files` 行 → 删除 Tantivy doc → 删除 `notes_scan` 行。**不还原、不写 trash**（删除来自 pull，历史在 git；写 trash 会让 `trash restore` 与 git 状态打架）。
  - 改名：旧路径按"不存在"、新路径按"存在"各处理一次。
  - 最后统一 `commit` + `reader.reload`，清除窗口。
- `syncWindow.preHead` == 当前 `git rev-parse HEAD`：pull 未生效 → 清除窗口，不做任何还原。
- 否则：pull 已改变工作区/HEAD → 按上面的逐路径规则收敛，**不得**把窗口内文件当外部改动还原。
- git 仓库不可用（用户删除 `.git/`、git 不可执行）：窗口保留，`doctor` 报 `sync.window_stuck`，写命令在解冻前返回 `E_BUSY`。

**失败处理**：保留现场，`health.state=degraded`、`/health.state=degraded`，写工具返回 `E_BUSY`，不得报告成功；`doctor` 给出可操作修复建议。

### 6.14 stdio 代理

`grain mcp stdio [--data-dir]`：

1. 确保 daemon 运行（等待 `ready`，预算 `daemon.startTimeoutSeconds`）；读取 token（不经 argv）。
2. 用 `rmcp` client 连接 daemon `/mcp`（HTTP），分页循环取全工具列表并镜像同一 schema/注解。
3. 在 stdio 上用 `rmcp` `transport-io` 提供 MCP server；**stdio handler 同样实现 `ServerHandler::supported_protocol_versions` 只返回 `[V_2026_07_28]`**（默认会返回全部已知版本，旧客户端可经 stdio `initialize` 协商旧版本）；`tools/call` 原样转发并透传 `content`/`structuredContent`/`isError`。
4. stdio 帧格式为**一行一个 JSON-RPC 对象（NDJSON，无 Content-Length）**，写侧必须以 `\n` 结尾；读侧容忍无换行的完整 JSON；不得输出任何非协议内容。
5. stdin EOF → 关闭 daemon 会话并退出 0（Windows 无 SIGTERM，不能依赖信号优雅退出）。
6. stderr 输出诊断；**stdout 只允许协议帧**；任何库的日志都必须重定向到 stderr。
7. 限制：daemon 必须在线；工具列表是启动时快照，daemon 变更工具后需重启代理（stateless 协议无 server-initiated `list_changed`）。

---

## 7. 接口设计

### 7.1 CLI 命令树

全局：`--data-dir <path>`（可出现在任意层级）、`--help`（分层）、`--version`（仅顶层）。

| 分组 | 命令 | 主要选项 | 说明 |
|---|---|---|---|
| notes | `list` | `--project <p>` `--tags <t1,t2>` `--limit <n>` `--offset <n>` `--json` | tags 任一命中；按 path 升序分页（默认 100，上限 1000） |
| | `get <path>` | `--json` | 返回整篇 Markdown |
| | `search <query>` | `--project` `--tags` `--limit <n>` `--json` | tags 任一命中；无结果退 1 |
| index | `status` | `--json` | 行数/版本/pending/健康 |
| | `rebuild` | `--accept-external` | 流式重建，不阻塞读 |
| doctor | `check` | `--deep` `--perf` `--fix-acl` `--json` | 只报告；发现问题退 3 |
| settings | `get [key]` | `--json` | |
| | `set <key> <value>` | — | |
| daemon | `start [--foreground]` | `--foreground` | 后台启动并等待就绪；`--foreground` 前台运行（调试） |
| | `ensure` | — | 未运行则启动并等待就绪（`daemon.startTimeoutSeconds`） |
| | `status` | — | 未运行也退 0 |
| | `stop` | — | 优雅停止，幂等 |
| | `restart` | — | |
| | `logs` | `--follow` | 最近 200 行 + 轮转文件信息 |
| | `set-port <n>` | — | 未运行时改配置 |
| mcp | `info` | `--json` | `{url,tokenPath,pid,host,protocolVersion,tools}` |
| | `rotate-token` | — | 轮换后旧 token 立即失效 |
| | `stdio` | — | stdio 代理（给只支持 stdio 的客户端） |
| vault | `init` | `--password-stdin` `[--keyfile <path>]` | 恢复码只显示一次；keyfile 不存在则生成 |
| | `unlock` | `--password-stdin` / `--recovery-code-stdin` / `--keyfile <path>` | |
| | `lock` | — | 幂等；失败进入 lockPending |
| | `get <title>` | `--field <key>` `--json` | 明文只写 stdout、stderr 提示终端记录风险；读前写审计（通道 `cli`）；`--json` 形状 `{entry:{...}}` |
| | `list` | `--limit <n>` `--offset <n>` `--json` | 只返回 path/title/created/updated，无需解锁、不解密、不写审计；默认 limit 100、上限 1000 |
| | `passwd` | `--new-password-stdin` | 只重包装 |
| | `status` | `--json` | 无 vault 也退 0 |
| | `agent create` | `--label <slug>` | 需已解锁；授权码只显示一次 |
| | `agent list` | `--json` | 无需解锁 |
| | `agent revoke` | `--label <slug>` | 立即失效 |
| secret | `list` | `--limit <n>` `--offset <n>` `--json` | `secret_list` 的 CLI 形式（IPC `vault.list`）；只返回 path/title/created/updated，无需解锁；默认 limit 100、上限 1000 |
| | `get <title>` | `--field <key>` `--json` | 与 `vault get` 同源（IPC `vault.get`，`channel=cli`）；明文只写 stdout、stderr 提示终端记录风险；读前写审计 |
| | `set <title>` | `--fields-stdin` | 从 stdin 读 payload v1 JSON（有序 `fields`、至少 1 项、整载荷 ≤16 KiB）；字段值绝不进 argv（避免进程列表泄漏）；整体替换；需可解密 |
| | `delete <title>` | — | 删除条目并登记回收站（可恢复）；需可解密；不写读审计 |
| sync | `init` | `--remote <url>` | 幂等接管主仓库 |
| | `config` | `--backend` `--auto` `--interval` `--quiet` `--pull-on-start` `--op-timeout` | 任意子集 |
| | `pull` / `push` | — | 长任务 |
| | `status` | `--json` | 只读，不联网 |
| | `doctor` | `--json` | 只读诊断，发现问题退 3 |
| | `trust-host` | `--yes` `--force` | 展示指纹 |
| backup | `export` | `--out <zip\|dir>` `--part-max-bytes <n>` `--yes` | 长任务；总字节超阈值时输出分包目录 |
| | `import` | `--from <zip\|dir>` / `--resume <restoreId>` `--mode` `--on-conflict` `--curate` `--offline` `--yes` | 长任务；`--resume` 用现场，`--from` 可省；`--offline` 用于 daemon 不可用时的恢复（含 curate） |
| share | `create` | `--projects` `--tags` `--since` `--with-secrets` `--out` `--remote` | 默认不含 secrets |
| | `update <snapshotId>` | `--message` | 版本 +1 |
| | `list` / `status <snapshotId>` | `--json` | 只读 |
| | `delete <snapshotId>` | `--remote` `--yes` | |
| | `export <snapshotId>` | `--out` `--format` `--embed-key` `--yes` | |
| | `rotate-key <snapshotId>` | — | 长任务 |
| | `key show` | `<snapshotId>` 或 `--key-id` `--json` | 只读 |
| | `key export` | `<snapshotId>` 或 `--key-id` `--out` `--yes` | |
| | `key import <stagingId>` | `--file <keyFile>` | |
| | `pull <source>` | `--kind auto\|git\|dir\|zip` | 长任务 |
| | `import-file <file...>` | `--group <g>` | |
| | `verify <stagingId>` | `--json` | 只读 |
| | `clean <stagingId>` | — | |
| | `staging list` / `staging inspect <stagingId>` | `--json` | 只读 |
| | `review <stagingId>` | `--json` | 只读 |
| | `merge <stagingId>` | `--decisions` / `--curated` / `--force --yes` / `--dry-run` / `--keep-staging` | 长任务 |
| drift | `list` / `show <ts>` | `--limit <n>` `--offset <n>` `--json` | 只读；list 默认 limit 100、上限 1000 |
| | `restore <ts> <path>` | — | 把留证版本写回 |
| | `purge [--older-than <d>]` | — | 清理留证 |
| trash | `list` / `restore <id>` / `purge [--older-than <d>]` | `--limit <n>` `--offset <n>` `--json`（list） | 回收站；list 默认 limit 100、上限 1000 |
| disk | `usage` | `--json` | 各类数据占用与配额 |
| audit | `tail` | `--limit <n>` `--json` | 只读；最近 N 条按时间升序，默认 limit 100、上限 1000 |
| | `summary` | `--json` | 只读；`{total,byChannel,byOp,lastAt}`，空日志 `lastAt=null`；不暴露 `--since`；人类输出固定声明审计不是防篡改日志 |
| 顶层 | `skill` | — | 输出内置使用手册（与 MCP `kb_man` 同源） |
| 顶层 | `bench` | `--docs <n>` `--corpus <dir>` `--corpus-source-kind <s>` `--corpus-source-label <s>` `--corpus-license-note <s>` `--out <file>` `--baseline <file>` `--tolerance <x>` `--json` | 生成确定性语料（或只读非合成语料：operator 语料 / AI 收集的公开文章文档）并测量重建/查询/体积比；写文件并输出 JSON |

- `--json` 只注册在只读命令上（`bench --json` 例外：它只输出报告，不写用户数据）；写命令传入 `--json` 按未知选项退 2。`secret set`/`secret delete`/`vault set`/`vault delete` 是写命令，不注册 `--json`。
- `secret get` 与 `vault get` 是同一个读取面的两个命令名；`secret list` 与 `vault list` 是同一个列表面。明文只写 stdout；CLI 明文读取一律经 IPC `vault.get`/`vault.resolve`（daemon 在返回明文前完成审计 fail-closed），审计通道为 `cli`。
- `secret set` 的 stdin payload 与落盘载荷同格式（`{"v":1,"fields":[{"key":"...","value":"..."}]}`），CLI 先做结构/限额校验、daemon 再做权威校验；缺少 `--fields-stdin` 或 stdin 为空 → `E_INVALID` 退 2。
- `sync config` 的选项到附录 A 键的映射（任意子集、一次写入）：`--backend`→`sync.backend`、`--auto`→`sync.auto`、`--interval`→`sync.intervalMinutes`、`--quiet`→`sync.quietSeconds`、`--pull-on-start`→`sync.pullOnStart`、`--op-timeout`→`sync.opTimeoutSeconds`。非法值沿用附录 A 的范围返回 `E_INVALID` 并指出字段（退出 2），合法值即时生效（`--backend none` 立即停止调度且此后不 spawn git）。`sync init --remote <url>` 隐式持久化 `sync.backend=git` + remote；`sync trust-host` 从已配置 remote 解析 host（§7.1 无位置参数，§7.4 `sync.trust` 的参数保留 `host`）；CLI MUST 先取得并展示指纹，再加 `--yes` 调一次 `sync.trust{confirm:true}` 写入；未确认的 `sync.trust` 返回 `E_INVALID`（`reason=confirmation_required`），`--force` 只替换目标主机的条目、保留其它主机条目。
- 未注册命令退 2 并列出可用命令。
- `bench` 在临时目录生成语料、使用临时数据目录，不触碰用户数据；默认执行一次 2000 篇档位，`--docs` 可指定 10000/50000。
- `bench --corpus <dir>`（P0 收尾新增、当前 change 扩展的 CLI 契约）以**只读**方式使用**非合成语料**——operator 提供的语料，或 AI 收集的公开可访问文章/文档（公开语料 manifest 记录公开 URL/许可/抓取时间/sha256，内容不入库）——构建同一设计 schema 的测量；不复制语料、不提交仓库、不记录正文或绝对路径，报告记录语料来源类别/来源与许可说明/字节数/文档数。语料路径缺失/不可读/非目录在测量开始前返回 `E_INVALID`。非合成语料结果与合成语料结果分别记录，不得互相替代。
- provenance **只增字段**：`corpusSource.sourceKind`（`synthetic|public|operator`）、`corpusSource.sourceLabel`、`corpusSource.licenseNote`；既有 bench JSON 字段不变。CLI 用 `--corpus-source-kind`、`--corpus-source-label`、`--corpus-license-note` 设置；使用 `--corpus` 时 `sourceKind` 默认 `operator`，`public` 必须同时提供来源标签与许可说明（`--corpus-source-label` + `--corpus-license-note`，缺失退 2），报告回显 provenance。公开语料只记录聚合元数据（来源类别、来源/许可说明、文档数、字节数），不得描述为用户私有语料或代表所有用户；判定同样按 §9.1 的 expected/actual 门槛与 REP 口径，不因来源放宽。
- `grain bench` 的 `rssMb`/`cliHotP50Ms` 是 bench harness 进程内读数，**不是** daemon 稳态预算；真实 daemon 的 50k 稳态 RSS、CLI 热态、启动到 ready、commit p95 由独立 harness 在真实 daemon 进程上测量（§9.3），两者不得混用。

### 7.2 MCP 工具（16 个）

| # | 工具 | 注解 | 输入 | 输出/行为 |
|---|---|---|---|---|
| 1 | `kb_search` | readOnly | query/project/tags/limit | 命中列表 + 摘要；零命中按 §6.4 reason 分级返回文案（仅 `no_results` 输出"知识库没有"）；宽泛查询仍 BM25（Tantivy top-k） |
| 2 | `kb_get` | readOnly | path | 整篇 Markdown |
| 3 | `kb_list` | readOnly | project/tags/limit?/offset? | 笔记清单（含 keywords/created/updated）；按 path 升序分页 |
| 4 | `kb_store` | 写 | title/project/keywords 必填；type/tags/body/created 可选 | 相对路径 |
| 5 | `kb_update` | 写 | path + 至少一个字段（title/type/tags/keywords/body） | 相对路径；未知字段保留 |
| 6 | `kb_delete` | 写 | path | 删除并进回收站 |
| 7 | `kb_rename` | 写 | path + title?/project?（至少一个） | 新路径（同时重写 frontmatter） |
| 8 | `kb_man` | readOnly | — | 使用手册（与 `grain skill` 同源） |
| 9 | `kb_status` | readOnly | — | 索引健康与建议动作；字段与 `index.status` 完全一致（见 §7.7） |
| 10 | `secret_list` | readOnly | limit?/offset? | 标题 + 相对路径（无需解锁） |
| 11 | `secret_get` | 非只读（写审计） | title + 可选 field | 有序 fields（需可解密） |
| 12 | `secret_set` | 写 | title + fields（有序数组，至少一项） | 整体替换（需可解密） |
| 13 | `secret_delete` | 写 | title | 删除条目（需可解密；不写读取审计） |
| 14 | `secret_resolve` | 非只读（逐条写审计） | refs 1–50 个 `title` 或 `title#field` | `{resolved,unresolved}` 部分成功 |
| 15 | `staging_list` | readOnly | — | 分享暂存快照清单（待梳理现场不在此暴露，见 §7.2 说明） |
| 16 | `staging_read` | readOnly | id/path + offset?/length? | 暂存内单条内容；secrets 只返脱敏外壳；单次读 ≤4 MiB，大文件用 offset/length 分页 |

- 错误：HTTP 200 + `isError:true`，文本 `错误 [E_XXX]: <可操作中文>`；**零命中不是空成功**：`kb_search` 返回 `isError:true` + `E_NOT_FOUND`，`structuredContent` 含 `{hits:[],indexStale,substringScan:"skipped"|"scanned"|"truncated",totalHits:0}`。文案按 §6.4 的 reason 区分：只有 `reason="no_results"` 才输出"知识库没有"；`index_stale`/`fallback_skipped`/`fallback_truncated` 必须提示"检索可能不完整"，不得谎报为确定性结论。
- 分页：`kb_list`/`secret_list` 的 `limit` 默认 100、上限 1000，`offset` 默认 0；返回 `total` 与当前页，`kb_list` 另带 `indexStale`。分页越界返回空数组而非错误。
- `staging_list` 只列分享暂存快照；`backup import --curate` 的待梳理现场通过 CLI 返回值/`doctor` 发现，不进入 MCP 工具面（避免把恢复流程暴露给 AI 客户端）。
- 工具参数在访问数据前校验；不得出现堆栈、绝对路径、token、明文/密文密钥。
- `structuredContent` 形状（成功时）：

| 工具 | structuredContent |
|---|---|
| `kb_search` | `{hits:[{path,title,project,tags,keywords,snippet,score}], indexStale:boolean, substringScan:"skipped"\|"scanned"\|"truncated", totalHits:number}`；顶层字段不重复放进命中；`score` 可为 null |
| `kb_get` | `{path, title, project, type, tags, keywords, created, updated, body}` |
| `kb_store` / `kb_update` / `kb_rename` | `{path, action:"created"\|"updated"\|"renamed", indexStale?}` |
| `kb_delete` | `{path, action:"deleted", trashId}` |
| `kb_list` | `{notes:[{path,title,project,type,tags,keywords,created,updated}], total, limit, offset, indexStale}` |
| `kb_status` | `{initialized,schemaVersion,rowCount,secretCount,indexReady,state,pendingCount,unindexedCount,driftCount,trashCount,lastRebuildAt,lastRebuildResult,suggestedAction,segments}`；与 CLI `index status`、IPC `index.status` 完全相同；`suggestedAction ∈ none\|index_rebuild\|restore_drift\|accept_external\|doctor` |
| `secret_list` | `{entries:[{path,title,created,updated}], total, limit, offset}` |
| `secret_get` | `{entry:{path,title,created,updated,fields:[{key,value}]}}` |
| `secret_set` | `{path, action:"created"\|"replaced"}` |
| `secret_delete` | `{path, action:"deleted", trashId}` |
| `secret_resolve` | `{resolved:[{ref,title,field,fields}], unresolved:[{ref,reason}]}`；`reason ∈ not_found\|field_not_found\|secret_integrity\|vault_locked` |
| `staging_list` | `{staging:[{stagingId,kind,version,status,counts,fileCount,bytes,hasSecrets,curated,curationState}], skipped}`；`kind=file` 只读，不属于 `merge` 输入 |
| `staging_read` | `{id,path,kind:"note"\|"secret",content,masked?,offset,length,totalBytes,truncated}`；secret 只给脱敏外壳字段；单次 ≤4 MiB，`truncated=true` 表示后面还有内容 |

- `secret_get`/`secret_resolve`/`staging_*` 同时返回文本与 `structuredContent`；`kb_man` 只返回文本（无结构化内容）；其余工具的结构化字段以上表为准。
- **P1 暴露面与 P3 预留**：P1 实现实际暴露上表 1–14（8 个 `kb_*` + `kb_status` + 5 个 `secret_*`）；`staging_list`/`staging_read` 属 P3 分享暂存能力，在 P1 的 `tools/list` 中**不出现**（契约测试断言 `staging_*` 不在工具面）。
- **secret 工具授权（HTTP `/mcp`）**：`secret_*` 调用必须同时携带有效 `Bearer` token 与 `X-Grain-Agent-Key`（64 个十六进制字符，带/不带连字符均可）。daemon 在每次请求内联解析该头并用 vault 材料验证，**不建立、不缓存、不复用人工解锁会话**，因此 `agent revoke` 对下一请求立即生效。缺失/无效/已吊销/材料损坏 → 仅 `secret_*` 返回 `E_AUTH`（HTTP 200 + `isError:true`、零明文）；`kb_*` 完全不读该头，不受影响。失败按 label 分桶限速（`vault.agentMaxFailures` 默认 5 / `vault.agentLockSeconds` 默认 60），一个 label 锁定不影响其他 label 与 `kb_*`；未知指纹没有 label，直接廉价拒绝。审计通道为 `mcp-agent-<label>`，内容只有相对路径与 `op`，不含字段值。
- **secret 工具授权（stdio）**：`grain mcp stdio` 无请求头传输，`secret_*` 只接受人工解锁会话（经 IPC `vault.get`/`vault.set`/`vault.delete`/`vault.resolve`，`channel="mcp"`），审计通道记 `mcp`；锁定/无 vault → `E_AUTH`，**绝不在协议流上提示输入密码**；`kb_*` 不受 vault 状态影响。stdio 代理的 stdout 只能有协议帧，明文只出现在 `structuredContent`/文本结果中。
- **审计前置**：`secret_get`/`secret_resolve` 在返回任何明文前先成功追加审计行（fail-closed）；`secret_list` 不解锁、不写审计；`secret_set`/`secret_delete` 不写读取审计（delete 仅要求可解密）。

### 7.3 HTTP 端点

| 端点 | 用途 | 鉴权 | 说明 |
|---|---|---|---|
| `GET /health` | 健康检查 | 无 | `{version,protocolVersion,ready,indexReady,state,host}`；不返回路径/token/pid |
| `POST /mcp` | MCP Streamable HTTP | Bearer（+可选 `X-Grain-Agent-Key`） | `rmcp` Streamable HTTP；`legacy_session_mode=false`、`json_response=true`、`max_request_body_bytes`、loopback `allowed_hosts`；**只服务 2026-07-28 及以后（无 session）**，旧协议客户端会收到协议错误/升级提示，不做 session 兼容 |
| 其他 | — | — | 不暴露 |

- 仅绑定 `127.0.0.1`；端口默认 47821，占用即启动失败（给出可操作错误，不自动递增）。
- `rmcp` 需要启用 features：`server`、`macros`、`transport-io`、`transport-streamable-http-server`（后者已传递启用 `transport-streamable-http-server-session`）；`StreamableHttpServerConfig` 显式设置 `with_legacy_session_mode(false)`（**rmcp 默认是 true**，旧版本请求会建 session）、`with_json_response(true)`（若工具发出通知，rmcp 会回退 SSE；Grain 的 stateless 工具不得发通知）、`with_max_request_body_bytes`、`with_allowed_hosts`、`with_stateless_protocol_metadata_required(true)`。协议版本通过实现 `ServerHandler::supported_protocol_versions` 只返回 `[V_2026_07_28]`（默认返回全部已知版本；2026-07-28 起无 `initialize`、无 session，版本/能力在每请求 `_meta` 中声明）。
- 请求体上限 `mcp.bodyMaxBytes`（默认 20 MiB，范围 16–64 MiB），由 `StreamableHttpServerConfig::with_max_request_body_bytes` 流式限制，超限 413；正文在写入前已拒绝控制字符（§5.2/§8.6），因此 JSON 转义最坏约 2×（8 MiB 正文最坏 ≈16 MiB 转义串 + 字段/信封），20 MiB 留出余量。
- `/health` 的 `ready` = HTTP + 权威库 + vault 元数据可读；`indexReady` = 启动对账完成且 `health.state=ok`；`state` ∈ `starting|ready|degraded|stopping`。**vault 元数据缺失、锁定或损坏不阻止 `/health.ready`**（vault 操作与 `doctor` 报 `E_IO`/`E_AUTH`；见 §10.3）。启动对账超过 `daemon.startTimeoutSeconds` 未完成时，`state=degraded`、`ready=false`、`indexReady=false`，业务写 `E_BUSY`、读沿用旧代际，doctor/status 给出修复动作（§4.3 step 11）。
- 协议与传输：只声明 2026-07-28；旧客户端在 discover/首请求收到不支持错误并提示升级。HTTP 客户端 MUST 发送：`Accept: application/json, text/event-stream`、`Content-Type: application/json`；**每个 POST 必须带 `MCP-Protocol-Version` 头**；`tools/call` 还必须带 `Mcp-Method: tools/call` 与 `Mcp-Name: <工具名>`，缺失/不匹配按规范返回 400（HeaderMismatch）。stateless 下 GET/DELETE `/mcp` 返回 405（不要给 session manager 配 event store，否则 GET 会变成可用）；不发送 server-initiated 通知。日志记录每请求声明的协议版本。
- `allowed_hosts` 只允许 `127.0.0.1`/`localhost`（默认 loopback Host 校验，防 DNS rebinding）；不调用 `disable_allowed_hosts`。Origin 校验默认关闭（本机非浏览器客户端无 Origin）；将来支持浏览器时用 `allowed_origins` 白名单。

### 7.4 本机 IPC 协议

- 通道：Linux `AF_UNIX`（socket 文件 `0600`，服务端校验 `SO_PEERCRED` 同 uid）。**P0 Windows 契约**：Windows 上不使用 AF_UNIX，本机 IPC 固定为 `127.0.0.1` 回环 TCP + `.grain/token` Bearer（`ipc.mode=auto` 在 Windows 解析为 `http`；`ipc.mode=socket` 在 Windows 启动失败并给出可操作原因）；这是对 v2.1「优先 AF_UNIX」的收尾明确化，AF_UNIX on Windows 延后，残余风险记录在 `docs/dual-platform-report.md`（同用户本机进程可读 token，与 §8.1 威胁模型一致）。Linux 上 `ipc.mode=socket` 路径超长时启动失败并提示改用 `http`，`auto` 自动回退。
- 协议：JSON-RPC 2.0，UTF-8，一行一个 JSON 对象，行上限 **32 MiB**（正文已拒绝控制字符，JSON 转义最坏约 2×；32 MiB 足够容纳 8 MiB 正文 + 字段余量）；请求/响应/错误结构同 JSON-RPC 2.0。
- 方法签名（参数为对象；返回为 `result` 字段内容）：

| 方法 | 参数 | 返回 |
|---|---|---|
| `runtime.info` | — | `{version,protocolVersion}` |
| `daemon.stop` | — | `{ok:true}`（响应写出后优雅退出） |
| `mcp.info` | — | `{url,tokenPath,pid,host,protocolVersion,tools:[name]}` |
| `mcp.rotateToken` | — | `{ok:true,rotatedAt}`（原子写新 token，旧 token 立即失效） |
| `notes.list` | `{project?,tags?,limit?,offset?}` | `{notes:[{path,title,project,type,tags,keywords,created,updated}],total,limit,offset,indexStale}` |
| `notes.get` | `{path}` | `{path,title,project,type,tags,keywords,created,updated,body}` |
| `notes.search` | `{query,project?,tags?,limit?}` | `{hits:[...],indexStale,substringScan,totalHits}` |
| `index.status` | — | 与 §7.7 `index status` / `kb_status` 同一结构 |
| `index.rebuild` | `{acceptExternal?}` | `{rows,secrets,durationMs,accepted:[path]}` |
| `doctor.check` | `{deep?,perf?,fixAcl?}` | `{ok,issues:[{code,message,details?}],checkedAt,durationMs,summary,fixed?:[path]}` |
| `settings.get` | `{key?}` | `{values:{...}}` 或单值 |
| `settings.set` | `{key,value}` | `{ok:true,values:{...}}` |
| `vault.status` | — | `{vault:{exists,locked,vaultId,session}}`（与 CLI `vault status` 同形） |
| `vault.create` | `{password,keyfile?}` | `{vaultId,recoveryCode}` |
| `vault.unlock` | `{password?\|recoveryCode?\|keyfile?}` | `{vaultId,expiresAt,persistent}` |
| `vault.lock` | — | `{locked:true}` |
| `vault.list` | `{limit?,offset?}` | `{entries:[{path,title,created,updated}],total,limit,offset}` |
| `vault.get` | `{title,field?,channel?}` | `{entry:{path,title,created,updated,fields:[{key,value}]}}`；明文返回前写审计（channel 默认 `cli`） |
| `vault.set` | `{title,fields:[{key,value}]}` | `{path,action:"created"\|"replaced"}`；需可解密；不写读审计 |
| `vault.delete` | `{title}` | `{path,action:"deleted",trashId}`；需可解密；不写读审计 |
| `vault.resolve` | `{refs:[string],channel?}` | `{resolved:[{ref,title,field,fields}],unresolved:[{ref,reason}]}`；逐条审计后才返回明文 |
| `vault.passwd` | `{newPassword}` | `{ok:true}` |
| `vault.agent.create` | `{label}` | `{label,agentKey,fingerprint,createdAt}` |
| `vault.agent.list` | — | `{agents:[{label,fingerprint,createdAt}]}` |
| `vault.agent.revoke` | `{label}` | `{label,revoked:true}` |
| `sync.status` | — | `{backend,repo,settings,scheduler,pending,last,git}` |
| `sync.init` | `{remote}` | `{ok:true,backend:"git"}` |
| `sync.config` | 任意子集 | `{ok:true,settings}` |
| `sync.pull` / `sync.push` | — | `{ok:true,result}` |
| `sync.doctor` | — | `{ok,issues,checkedAt,durationMs,summary}` |
| `sync.trust` | `{host,force?,confirm?}` | `{host,fingerprint,written:boolean}` |
| `backup.export` | `{out,partMaxBytes?,confirm?}` | `{createdAt,counts,bytes,parts?,skipped}` |
| `backup.import` | `{from?,resume?,mode?,onConflict?,curate?,offline?,confirm?}` | `{restoreId,mode,counts,skipped?,curationPath?:string,awaiting,recoveredAuthority?}`；`resume` 时 `from` 可省；`awaiting` 为 `null` 或 `"curation"`；`--curate` 首次返回 `curationPath`；`offline` 仅 CLI |
| `share.*` | 见下方参数表 | 与 CLI 人类可读结果同源的结构化结果（关键字段见 §7.7） |
| `drift.list` | `{limit?,offset?}` | `{items:[{ts,count,bytes}],total,limit,offset}` |
| `drift.show` | `{ts}` | `{ts,items:[{path,bytes}]}` |
| `drift.restore` | `{ts,path}` | `{ok:true}` |
| `drift.purge` | `{olderThanDays?}` | `{removed}` |
| `trash.list` | `{limit?,offset?}` | `{items:[{id,path,domain,size,deletedAt,reason}],total,limit,offset}` |
| `trash.restore` | `{id}` | `{ok:true}` |
| `trash.purge` | `{olderThanDays?}` | `{removed}` |
| `disk.usage` | — | `{dataDir,notes,secrets,authority,objects,index,audit,drift,trash,shares,backup,freeBytes,quota}`（与 CLI `disk usage --json` 同一对象；`quota` 字段见 §7.7） |
| `audit.tail` | `{limit?}` | `{lines:[{ts,channel,entry,op,result}]}`（默认 100、上限 1000，时间升序；只读） |
| `audit.summary` | `{since?}` | `{total,byChannel,byOp,lastAt}`（空日志 `lastAt=null`；`since` 非法 `E_INVALID`；CLI 不暴露 `--since`；只读） |

- 未注册方法 → `E_UNSUPPORTED`。
- **`sync.*` 方法与字段级形状**（`p2-sync-git` 定稿；`§7.7` 顶层字段形态以本节为准，未知字段读取端忽略）：
  - `sync.status`（只读、不联网）返回：

    ```json
    {
      "backend": "none|git",
      "repo": {
        "configured": false,
        "remote": false,
        "branch": null,
        "head": null,
        "dirty": false,
        "pendingCommits": 0
      },
      "settings": {
        "auto": true,
        "intervalMinutes": 180,
        "quietSeconds": 60,
        "pullOnStart": true,
        "opTimeoutSeconds": 300
      },
      "scheduler": {
        "enabled": false,
        "running": false,
        "nextRunAt": null,
        "lastRunAt": null,
        "lastResult": null
      },
      "pending": {
        "stuck": false,
        "window": null
      },
      "last": null,
      "git": { "available": false, "version": null }
    }
    ```

    - `pending.window` 为 `null` 或 `{startedAt, preHead, pathCount, paths}`：`startedAt`/`preHead` 为 RFC3339/提交哈希（空仓库 `preHead:null`），`paths` 最多 100 条样本、总数见 `pathCount`。
    - `last` 为 `null` 或 `{at, op:"pull|push|commit|fetch", result:"ok|conflict|error|skipped", reason:null|string}`；`reason` 键始终存在（无 reason 时为 `null`）；`op="fetch"` 来自周期任务显式的 fetch 步骤（§6.7），不会作为 CLI 子命令暴露；`repo.branch`/`repo.head` 在未初始化/空仓库为 `null`。
    - 规则：`remote` 只给布尔，远端 URL（含 userinfo/凭据）**不输出**；`backend=none` 返回 `repo.configured=false` 且**不 spawn git**（`git.available=false`、`version=null`，不得为探测版本启动子进程）；`git.available=false` 时 `version=null`。
  - `sync.init{remote}` → `{ok:true,backend:"git"}`；`sync.config{任意子集}` → `{ok:true,settings}`（只回显 `sync.*` 有效值）；`sync.pull`/`sync.push` → `{ok:true,result}`（`result` 为本次操作的结构化摘要，含 `op/result/at` 与受影响计数）；`sync.doctor` → `{ok,issues,checkedAt,durationMs,summary}`（issue code 见 §7.7）；`sync.trust` → `{host,fingerprint,written}`（未确认时 `E_INVALID`，见 §7.4 参数 `{host,force?,confirm?}`）。
- 长任务（重建、备份、分享、合并）不设全局请求超时；客户端按需设置。
- **`backup.export`（`p2-backup-export` 登记）**：参数 `{out,partMaxBytes?,confirm?}`，返回 `{createdAt,counts,bytes,parts?,skipped}`（`counts` 含 `notes`/`secrets`/`files`；`parts` 仅在分包时存在，元素为 `{name,bytes,sha256}`；`bytes` 为包内内容文件字节合计）。`confirm` 对应 CLI `--yes`；目标已存在且未确认 → `E_CONFLICT`（`data.context.reason: target_exists`），不修改目标。`skipped` 为未登记/符号链接等被排除的磁盘条目数（不进入包）。方法集以 `protocol.rs::IPC_METHODS` 为单一来源（登记见任务 7.1）；未登记方法仍 `E_UNSUPPORTED`。
- **`backup.import`（`p2-backup-restore` 登记）**：参数 `{from?,resume?,mode?,onConflict?,curate?,offline?,confirm?}`，返回 `{restoreId,mode,counts,skipped?,curationPath?,awaiting,recoveredAuthority?}`。`from`（`<zip|dir>`）与 `resume` 至少给一个，`resume` 时 `from` 可省（现场已含包）；`mode` ∈ `merge`（默认）`|replace`，`replace` 必须 `confirm:true`（CLI `--yes`），否则 `E_INVALID` 零改动；`onConflict` ∈ `ours|theirs|keep-both`，只对 merge 有效；`curate:true` 只校验并建立待梳理现场，返回 `restoreId`/`curationPath` 且 `awaiting:"curation"`，不改用户数据、不持写锁（`curationPath` 是期望写入的 `<site>/curation.json`，phase 1 不生成该文件）；`resume` 校验绑定后应用 `curation.json` 并清理现场，返回 `awaiting:null`。非 curate 时 `awaiting:null`。`counts` 为包内内容计数 `{notes,secrets,files}`；`skipped` 为未写入而跳过的条目数（merge 同内容、`--curate` 的 `add` 目标已存在），无跳过时省略；`recoveredAuthority` 仅在 `--offline` 隔离了损坏权威库时出现且为 `true`。**`offline` 只存在于 CLI**：daemon 侧收到 `offline:true` → `E_INVALID`（`data.context.reason: offline_required`，提示在 daemon 停止后用 `grain backup import --offline`），离线路径在 CLI 进程内执行、不经 IPC。merge/replace/`resume` 在 daemon writer 的维护队列上执行（写锁 + 维护门全长持有；`--curate` phase 1 走阻塞池、不持写锁）；维护门已由其他长任务持有时新请求立即 `E_BUSY`、不排队，`index.rebuild`/`doctor.check` 在导入期间同样立即 `E_BUSY`（不出现“迟到的成功”）。方法集同样以 `protocol.rs::IPC_METHODS` 为单一来源。
- `ipc.mode` 控制本机通道：`auto`（默认）= Linux 用 AF_UNIX、Windows 用 `127.0.0.1` + Bearer；`socket` 在 Linux 强制 AF_UNIX（失败即启动失败）、在 Windows 不支持（启动失败并给出可操作原因）；`http` 强制回环 HTTP + Bearer。启动日志与 `daemon.json.ipcMode` 记录实际通道。
- `share.*` 参数：`share.create{selection:{projects?,tags?,since?,withSecrets?},out?,remote?}`、`share.update{snapshotId,message?}`、`share.list{}`、`share.status{snapshotId}`、`share.delete{snapshotId,remote?,confirm?}`、`share.export{snapshotId,out,format?:zip\|dir,embedKey?,confirm?}`、`share.rotate{snapshotId}`、`share.key.show{snapshotId?\|keyId?}`、`share.key.export{snapshotId?\|keyId?,out,confirm?}`、`share.key.import{stagingId,file}`、`share.pull{source,kind?}`、`share.importFile{files,group?}`、`share.verify{stagingId}`、`share.staging.list{}`、`share.staging.inspect{stagingId}`、`share.clean{stagingId}`、`share.review{stagingId}`、`share.merge{stagingId,mode:"decisions"\|"curated"\|"force",decisions?,force?,dryRun?,keepStaging?,confirm?}`。
- 列表方法（`notes.list`/`vault.list`/`drift.list`/`trash.list`）统一分页：`limit` 默认 100、上限 1000，`offset` 默认 0；越界返回空数组。`vault.list` 在无 vault 时返回空页（`entries:[]`、`total:0`，退出 0），结果按 `path` 升序；条目元数据从权威对象外壳读取（§5.5：不回退磁盘 `secrets/*.md`），不创建 `secrets/` 骨架、不解锁、不取写锁、不写审计。`vault.get`/`vault.set`/`vault.delete`/`vault.resolve` 与 MCP `secret_*` 同源实现（返回明文前需审计 fail-closed）；`p1-vault-core` 只提供 `vault.status/list/create/unlock/lock/passwd` 与 `vault.agent.create/list/revoke` 的底层能力。
- `vault.get`/`vault.resolve` 接受可选 `channel: "cli"|"mcp"`（默认 `cli`）：CLI 不传；stdio 代理显式传 `mcp`，使其读取审计归属 `mcp`。daemon 只接受这两个值，其他值 `E_INVALID`。HTTP MCP 在 daemon 进程内直接调用同一实现，不经 IPC，通道由凭据决定为 `mcp-agent-<label>`。
- `vault.set`/`vault.delete` 是 secrets 写命令（`secret set/delete` 的 IPC 形式），走与笔记相同的单 writer、intent、authority、trash 路径，但不补索引；`vault.set` 覆盖时把旧版本登记 `trash(reason=overwrite)`，`vault.delete` 登记 `trash(reason=user_delete)`。
- `mcp.rotateToken` 由 daemon 生成新 token、原子写 `token` 文件、替换内存值；旧 token 立即 401。CLI 的 `mcp rotate-token` 只经此方法，不直接改文件。
- 控制类命令不全部经 IPC：`daemon status` 读 `daemon.json`+`/health`，`daemon logs` 读日志文件，`daemon set-port` 直接改 `settings.json`（未运行时），`daemon stop` 经 IPC；`bench` 在 CLI 进程内用临时目录运行，不连 daemon；`doctor check --fix-acl` 由 daemon 执行（需要其文件权限上下文）。
- `disk.usage` 无参数、只读；返回与 CLI `disk usage --json` **完全相同**的对象（既有字段名/类型/语义不变，只追加 `quota`，见 §7.7）；不新增 IPC 方法，不创建 `notes/`/`secrets/` 骨架，超限时仍正常返回（CLI 退出码 0）。

### 7.5 错误码

| 码 | 含义 | CLI 退出码 | 典型场景 |
|---|---|---|---|
| `E_INVALID` | 参数/路径/格式非法 | 2 | 未知选项、slug 非法、manifest 非法 |
| `E_NOT_FOUND` | 目标不存在 | 3（检索零命中为 1） | 笔记/条目/暂存快照不存在 |
| `E_CONFLICT` | 状态冲突 | 3 | 目标已存在、版本绑定不符、非快进 push |
| `E_AUTH` | 鉴权失败/未解锁 | 3 | token 错误、vault 未解锁、agent 凭据失效 |
| `E_BUSY` | 忙/维护中 | 3 | 写锁占用、恢复中、backup import 写入期、share merge、索引重建；backup export/share create 只短暂占用写锁 |
| `E_IO` | IO/完整性失败 | 3 | 磁盘错误、密文校验失败、审计不可写 |
| `E_UNSUPPORTED` | 版本/能力不支持 | 3 | 格式版本过高、未知方法 |
| `E_LOCKED` | 单实例锁被占用 | 3 | 已有 daemon 运行；`--offline` 导入时数据目录锁被 daemon/另一离线进程占用 |

- 错误结构：`{code, message, data?}`；`data.context` 只允许 `path|field|pid|reason`（**所有 `reason` 一律位于 `data.context.reason`**）；`data.items` 为可选明细数组，元素形如 `{path?,field?,reason,count?}`（用于重建冲突、批量导入失败等），`data.count` 为明细总数。
- 消息格式：`错误 [E_XXX]: <可操作中文消息>`，必要时附 `提示：<修正方式>`。
- 不回显 token、密钥、明文、完整 argv、堆栈。
- 检索零命中的 `E_NOT_FOUND` 额外带 `data.context.reason`：`no_results`（完整执行且确实没有）、`index_stale`（索引不完整）、`fallback_skipped`（兜底未执行）、`fallback_truncated`（兜底被截断）；文案规则见 §6.4，只有 `no_results` 才允许"知识库没有"。
- 同步（`sync.*`）**不新增错误码**，只用上表既有码：参数/未配置/未确认信任 `E_INVALID`（`data.context.reason` 取 `remote_missing|detached_head|no_commits|not_ssh_remote|host_key_changed|confirmation_required|sync_not_configured`）；rebase 冲突与非快进 push `E_CONFLICT`（`data.items` 给出冲突路径；`non_fast_forward`）；git 不存在、超时、IO 失败、诊断输出截断标志、路径清单超限、收敛失败、SSH 工具失败 `E_IO`（`data.context.reason` 取 `git_unavailable|timeout|git_failed|git_spawn|paths_overflow|sync_converge|sync_read|sync_state_encode|sync_result_decode|index|dir_fsync_failed|ssh_unavailable|ssh_keyscan_failed|ssh_fingerprint_failed|ssh_tool_io|ssh_tool_failed|known_hosts_read`；`paths_overflow` 即 §6.7 流式路径清单上限，丢弃部分结果、未应用收敛；`sync_converge` 表示窗口收敛失败并置 stuck）；窗口卡住/维护中/同步单飞忙时 `E_BUSY`（`window_stuck|maintenance|sync_busy`；`sync_busy` = 已有手动/调度同步操作在进行且单飞 gate 等待超时，区别于 `window_stuck` 的“窗口未收敛”）；未登记 IPC 方法 `E_UNSUPPORTED`。诊断 stdout/stderr 被截断本身是内部标志，**不再**作为 `context.reason`；旧的 output_truncated reason 已移除，不得再产生。`§7.6` 退出码不变。
- 备份导出（`backup.*`）**不新增错误码**，只用上表既有码：参数非法、限额或清单超限 `E_INVALID`（`data.context.reason: size_limit`；`backup.json` 写出阶段才发现超限时同样零残留）、目标已存在且未确认 `E_CONFLICT`（`target_exists`）、对象/`.vault` 字节缺失或哈希不符、磁盘满、目录 fsync 失败与其它 I/O 失败 `E_IO`（`object_integrity|vault_integrity|disk_full|dir_fsync_failed`，以及导出内部阶段 `backup_snapshot|backup_target|backup_plan|backup_write|backup_zip|part_overflow|cleanup_failed`）、维护门占用导致快照不可取 `E_BUSY`（`maintenance`）。`chmod`/`mkdir` 等平台级 reason 仅在对应系统调用失败时出现。`§7.6` 退出码不变。
- 备份导入（`backup.import`）**不新增错误码**，只用上表既有码：清单或 backup.json 缺失、字段缺失或类型错、kind/backupId/排序/counts 不符、解出内容与 files[] 集合不等、authority.json 结构与记录和 files[] 不一致 `E_INVALID`（`data.context.reason: manifest_invalid|package_integrity`）；路径白名单、`..`、绝对路径、盘符、反斜杠、控制字符、符号链接条目、非 NFC 或 NFC+casefold 重复 `E_INVALID`（`path_escape`）；清单 v>1 `E_UNSUPPORTED`（`manifest_version`）；分包卷缺失、整卷 bytes/sha256 不符、解出文件 sha256/bytes 不符 `E_IO`（`part_integrity`），包/zip 读取或解码失败 `E_IO`（`package_read`），解包写盘失败 `E_IO`（`package_extract`；磁盘满为 `disk_full`）；限额（单文件 64 MiB、总 backup.maxBytes、文件数 20000、卷数 backup.maxParts、清单与 authority.json 8 MiB）`E_INVALID`（`size_limit`）；`--offline` 锁被占用 `E_LOCKED`（带 pid）；daemon 侧收到 IPC 参数 offline=true 的 `backup.import` → `E_INVALID`（`offline_required`，提示改用 CLI 离线模式）；现场冲突、curation 绑定不符 `E_CONFLICT`；`--resume` 现场缺失 `E_NOT_FOUND`；维护门占用 `E_BUSY`；`--mode replace` 缺少 `--yes`（对应 IPC 的 confirm 参数）`E_INVALID`（`confirmation_required`）零改动。恢复现场读写/损坏 `E_IO`（`site_invalid`），journal 持久化失败 `E_IO`（`journal_write`），现场目录创建/清理/搬移、以及 replace 的落位/权威重建/索引重建/回滚失败 `E_IO`（`restore_site`）；restore 现场同名未完成 `E_CONFLICT`（`restore_site_conflict`）；`--resume` 现场缺失 `E_NOT_FOUND`（`site_missing`）；curation.json 缺失/结构非法/排序或路径不属于包 `E_INVALID`（`curation_invalid`），curation v>1 `E_UNSUPPORTED`（`curation_version`），curation 绑定不符 `E_CONFLICT`（`curation_binding`）；`--offline` 权威库损坏隔离失败或隔离后初始化失败 `E_IO`（`authority_quarantine`）零改动；包内 `secrets/*.md` 密文外壳结构非法 `E_INVALID`（`secret_shell_invalid`）；包内 `secrets/.vault/**` 结构非法 `E_INVALID`（`vault_invalid`）；merge 的包 vault 与目标 vaultId 不同 `E_CONFLICT`（`vault_conflict`）；merge 冲突（`merge_conflict`，`data.items` 列出全部冲突路径）、keep-both 后缀耗尽 `E_CONFLICT`（`keep_both_exhausted`）；包内笔记不符合 §5.2 文档规则 `E_INVALID`（`note_invalid`）；包内密码条目的 vault 字段与导入后生效的密码库不一致或没有可用密码库 `E_INVALID`（`vault_mismatch`，`data.items` 指出条目）。`§7.6` 退出码不变。

### 7.6 退出码

| 码 | 含义 |
|---|---|
| `0` | 成功（含空列表、未运行状态查询、幂等操作、`doctor` 无问题） |
| `1` | 仅 `notes search` 检索无结果 |
| `2` | 用法/参数/校验错误（`E_INVALID`） |
| `3` | 其他运行错误（`E_AUTH`/`E_BUSY`/`E_CONFLICT`/`E_IO`/`E_LOCKED`/`E_NOT_FOUND`/`E_UNSUPPORTED`，以及 `doctor`/`sync doctor`/`share verify` 发现问题） |

### 7.7 输出规范

- stdout 只放结果；日志/诊断/进度写 stderr。
- `--json` 成功时 stdout 恰好一个 JSON 对象；失败时 stdout 为空、错误写 stderr（`doctor`/`sync doctor`/`share verify` 的报告是例外：发现问题时仍输出报告并退 3）。
- 人类可读输出可调整；脚本契约以 JSON 形状、退出码、`E_NOT_FOUND` 的 `reason` 为准。固定文案"知识库没有"只用于 `reason="no_results"`；检索不完整时必须改用"可能不完整/可能漏检"类文案（§6.4）。
- 明文（`vault get`）只写 stdout，并提示终端记录风险。
- stdio 代理与任何 MCP server 的 stdout 只能有协议帧。

**`--json` 返回形状**（只列结构化契约；未列出的命令不提供 `--json`）：

| 命令 | JSON 形状 |
|---|---|
| `notes list` | `{notes:[{path,title,project,type,tags,keywords,created,updated}],total,limit,offset,indexStale}` |
| `notes get` | `{path,title,project,type,tags,keywords,created,updated,body}` |
| `notes search` | `{hits:[{path,title,project,tags,keywords,snippet,score}],indexStale,substringScan,totalHits}` |
| `index status` | `{initialized,schemaVersion,rowCount,secretCount,indexReady,state,pendingCount,unindexedCount,driftCount,trashCount,lastRebuildAt,lastRebuildResult,suggestedAction,segments}` |
| `doctor check` | `{ok,issues:[{code,message,details?}],checkedAt,durationMs,summary,fixed?:[path]}` |
| `settings get` | `{values:{<key>:<value>}}`（指定 key 时为该值） |
| `mcp info` | `{url,tokenPath,pid,host,protocolVersion,tools:[name]}` |
| `vault status` | `{vault:{exists,locked,vaultId,session}}`（`session` 为 null 或 `{expiresAt,persistent,keyring}`；`keyring` 为 null 或 `{state:"available"\|"unavailable"\|"unprobed",lastProbeAt?}`） |
| `vault list` | `{entries:[{path,title,created,updated}],total,limit,offset}` |
| `vault get` | `{entry:{path,title,created,updated,fields:[{key,value}]}}` |
| `vault agent list` | `{agents:[{label,fingerprint,createdAt}]}` |
| `sync status` | `{backend,repo,settings,scheduler,pending,last,git}`（字段级形状见 §7.4；`remote` 只给布尔、不输出 URL） |
| `sync doctor` | `{ok,issues,checkedAt,durationMs,summary}`（issue code 固定集合见下） |
| `share list` | `{snapshots:[{snapshotId,version,keyId,remote?,dir,updatedAt,keyExported}]}` |
| `share status` | `{snapshot:{...},diff:{added,modified,removed},secretsPayloadsCompared,keyBackup}` |
| `share key show` | `{key:{keyId,fingerprint,createdAt,snapshotId?,keyExportedAt?,exported,references:{outbound,staging}}}` |
| `share verify` | `{ok,issues:[{code,path,reason}],checked}` |
| `share staging list` | `{staging:[...],skipped}` |
| `share staging inspect` | `{staging:{...},files:[...],keyStatus,incompleteMerge?}` |
| `share review` | `{review:{...}}`（字段见 §5.13） |
| `drift list` | `{items:[{ts,count,bytes}],total,limit,offset}` |
| `drift show` | `{ts,items:[{path,bytes}]}` |
| `trash list` | `{items:[{id,path,domain,size,deletedAt,reason}],total,limit,offset}` |
| `disk usage` | `{dataDir,notes,secrets,authority,objects,index,audit,drift,trash,shares,backup,freeBytes,quota}`（`quota` 形状见下方；IPC `disk.usage` 为同一对象） |
| `audit tail` | `{lines:[{ts,channel,entry,op,result}]}`（时间升序；不返回 hash/prev_hash） |
| `audit summary` | `{total,byChannel,byOp,lastAt}`（空日志 `lastAt:null`） |
| `bench` | 见 §9.3 的基准 JSON schema v1 |

- **`disk usage` 的 `quota`（`p2-disk-quota` 定稿；只增不改）**：在既有 12 个字段之后追加同一对象，IPC `disk.usage` 与 CLI `disk usage --json` 同构：
  - `trash{usedBytes,maxBytes,keepDays,over}`、`drift{usedBytes,maxBytes,keepDays,over}`；`over = maxBytes > 0 && usedBytes > maxBytes`。
  - `storage{freeBytes,minFreeBytes,below,objectGcDays}`；`below = minFreeBytes > 0 && freeBytes < minFreeBytes`。
  - `backup{maxBytes,partMaxBytes,maxParts}`：只展示生效的备份限额，**不**参与超限判定（无 `over` 字段）。
  - 零值语义（附录 A）：`maxBytes=0` 表示不按容量淘汰（`over=false`），`minFreeBytes=0` 表示不检查（`below=false`）；限额取**有效设置**。
  - `quota.storage.freeBytes` 查询失败时沿用既有 `freeBytes=0` 口径（JSON 类型不变）且不判 `below`；人类输出对 0 值提示“无法查询剩余空间或磁盘已满”。
  - 命令只读（不创建 `notes/`/`secrets/` 骨架），超限仍退 0；人类输出展示限额并标出 `over limit`/`below limit` 与建议命令（`grain trash purge`/`grain drift purge`/释放磁盘空间）。`doctor` 的对应风险 finding（`trash_over_limit`/`drift_over_limit`/`free_space_low`）见 §10.2。
- `audit tail`/`audit summary` 是只读命令：JSON 形状固定为上表字段，不新增"篡改证明/完整性"字段（§5.7）；扫描范围含损坏 → `E_IO`（退出码 3），非法 `limit` → `E_INVALID`（退出码 2）；`audit summary` 人类输出固定声明「审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。」。
- **`sync doctor` 固定 issue code 集合**（`p2-sync-git` 定稿，只增不替换，不新增其他 code）：`sync.not_configured`（`sync.backend=none`，同步未启用）、`sync.remote_missing`（`backend=git` 但没有远端）、`sync.git_unavailable`（`backend=git` 但找不到 git 可执行文件）、`sync.window_stuck`（持久化 `syncWindow` 存在且未收敛：无论原因是仓库不可用/HEAD 不可读、`paths_overflow`、I/O 或完整性/索引提交失败，见 §6.13.1；业务写同时返回 `E_BUSY`）、`sync.known_hosts_missing`（SSH 远端但 `.grain/known_hosts` 缺失或为空）、`sync.eol_risk`（`.gitattributes` 缺失或缺少 `* text eol=lf` 且仓库已有提交）。发现任一 issue 退出 3，干净退出 0；报告只读，不联网、不改文件。`doctor check` 也复用同一组 code，但只在 `backend=git` 且发现真实缺陷（窗口卡住/git 不可用/远端缺失/known_hosts 缺失/eol_risk）时报告，不把 `backend=none` 当成问题（否则默认安装的 `doctor check` 会从健康变成退出 3）。
- **`doctor check` 的备份恢复 finding code 集合**（`p2-backup-restore` 定稿，只增不替换，不新增其他 code）：`backup.restore_incomplete`（`.grain/backup-restore/*/journal.json` 相位非终态（`staging`/`validated`/`moving-aside`/`applying`/`rebuilding-index`）、已完成/已回滚但现场未清理、或现场缺少 `journal.json`：重启 daemon 让启动恢复按相位收敛）、`backup.curation_pending`（存在 `curation-pending.json` 的合法待梳理现场：写入 `curation.json` 后 `grain backup import --resume <restoreId>`）、`backup.rollback_failed`（journal 卡在 `rolling-back`，或恢复已记录 backup.site_rollback_failed/backup.site_forward_failed/backup.site_unrecoverable/backup.site_cleanup_failed 降级原因：旧数据可能仍在 `.grain/backup-<ts>/`，按 `daemon.log` 的 `recovery.backup_site_*` 事件人工处理，不得手动删除旧数据）、`backup.restore_unrecognized`（journal 损坏/未知相位或 `.grain/backup-restore/` 不可扫描：不改数据、保留现场，人工检查）、`backup.authority_quarantined`（存在 `--offline` 隔离损坏权威库产生的 `.grain/authority-corrupt-<ts>/` 证据目录：永不自动删除，确认权威库已恢复后可人工删除）。发现任一 issue 退出 3；报告只读，`doctor --fix-acl` 不改变这些 finding。

---

## 8. 安全设计

### 8.1 威胁模型

| 威胁 | 防护 | 残余风险 |
|---|---|---|
| 仓库/备份/分享包泄漏 | 笔记明文可接受；secrets 静态恒密文；分享密钥独立且默认不随包分发 | 拿到备份者可见笔记明文 |
| 数据目录被拷走 | vault 需主密码/恢复码解锁；agent 材料在数据目录外 | 弱密码可被离线爆破 |
| 本机其他用户 | 受限文件权限（Linux 0700/0600；Windows ACL 仅当前用户） | 同用户进程可读内存与 token |
| 本机同用户恶意进程 | 不承诺防御；IPC 用 OS 身份降低共享 token 风险；审计可追溯 | token/钥匙串/内存可被读取 |
| agent 未授权读密码 | 需人工解锁或有效 agent 凭据；每次读取写审计（fail-closed）；凭据可吊销 | 解锁 TTL 内持 token 者可读 |
| 路径穿越 / zip-slip / 符号链接 | 白名单 + 真实路径 containment + 解包前校验 | — |
| SQL 注入 | rusqlite 参数绑定 | — |
| 主密码暴力破解 | argon2id + 密码强度检查 | 离线攻击无服务端限速 |
| 日志泄漏 | 统一脱敏 + 不记录请求体 | — |
| AI 误删除/误覆盖 | 回收站（默认 30 天/1 GiB）+ 删除走 intent；覆盖前登记旧版本 | 保留期/容量淘汰后不可恢复；写操作不写审计（只审计明文读取） |
| AI 客户端/模型不可信（持 agent key） | agent key 需人工显式创建、可即时吊销、按 label 限速、每次 secrets 读取写审计 | 持 agent key 的模型可读取全部 secrets，并可能在回复中外泄 |
| MCP token 被本机同用户进程读取 | token 文件受限权限、可轮换；威胁模型不承诺防御同用户恶意进程 | 同用户进程可读 token/keyring/内存 |
| 条目标题/路径明文 | 设计取舍：`secret_list` 无需解锁即可见 title，便于 AI 发现条目 | 标题可能泄露主题；不得用敏感词作 title（§5.3） |

### 8.2 密钥层级与加密

```
DEK = 32 B 随机
KEK = argon2id(主密码, salt) | raw(32 B 恢复码) | HKDF-SHA256(keyfile) | raw(32 B agent 授权码)
wrap = AES-256-GCM(KEK, 12 B nonce, DEK) + KDF 参数 + salt → secrets/.vault/wraps/<id>.json
条目 = AES-256-GCM(DEK, 12 B nonce, AAD=main:v1:<vaultId>:<path>) + tag
```

- argon2id：m=65536 KiB、t=3、p=1、salt 16 B、输出 32 B；参数写入 wrap，读取端按记录解析。
- recovery：32 B 随机码直接作 KEK；只在初始化时显示一次。
- keyfile：32 B 文件 + 16 B salt，HKDF info `grain:v1:keyfile`。
- agent：32 B 随机授权码作 KEK；材料在机器级目录（Windows `%LOCALAPPDATA%\Grain\vault-agents\<key>`，Linux `$XDG_STATE_HOME/grain/vault-agents/<key>`）。
- DEK 只以 `Zeroizing<[u8;32]>` 持有，退出/锁定时尽力清零；明确不抗内存取证。
- 系统钥匙串只缓存 DEK：泄漏等价于拿到 DEK，属于威胁模型已接受的残余风险（同用户进程本就可读内存）；WSL/headless 无 Secret Service 时降级为进程内会话（§6.6）。
- 分享合并：快照密钥解密 → 主 DEK 新 nonce/主 AAD 重加密；禁止跨 AAD 域复制密文。

### 8.3 文件权限

- Linux：敏感目录 `0700`、文件 `0600`，创建后 `stat` 复核，过宽 → `E_IO`。
- Windows：用 `windows` crate 的 `GetNamedSecurityInfoW`/`SetNamedSecurityInfoW` 设置 DACL：移除继承、只保留当前用户完全控制；允许系统/管理员只读类 ACE；无法确认 → `E_IO`；`doctor --fix-acl` 显式修复。
- 敏感路径：`.grain/token`、`.grain/daemon.lock`、`secrets/`、`secrets/.vault/`、`.grain/shares/keys/`、备份导出文件、agent 材料目录。
- 长路径：Windows 下统一 `\\?\` 前缀规范化（Rust `std::fs` 对部分路径不自动加）。注意 `\\?\` **不做路径归一化**：不能用正斜杠、不能用 `.`/`..`、不能与相对路径混用；因此应用层先转绝对路径、消解 `..`/`.`、把 `/` 转回 `\`，再加前缀。调用外部工具（如 git/ssh）的路径用正斜杠或引号，避免 shell/Windows 语义差异。

### 8.4 鉴权与会话

| 入口 | 凭据 | 说明 |
|---|---|---|
| 本机 IPC | OS 身份（Linux）/ Bearer token（Windows P0） | Linux `SO_PEERCRED`；Windows P0 为 loopback TCP + `.grain/token` Bearer（AF_UNIX 延后，见 §7.4） |
| HTTP `/mcp` | Bearer token（`/health` 除外） | token 32 B，常量时间比较；轮换即失效 |
| HTTP `/mcp` 的 `secret_*` | Bearer + `X-Grain-Agent-Key` 双凭据 | 64 个十六进制字符（带/不带连字符）；每次请求验证、不建会话、不可缓存；只影响 `secret_*`，`kb_*` 不读该头；按 label 失败限速 |
| secrets 读取（CLI） | 人工解锁会话 | 经 IPC `vault.get`/`vault.resolve`（`channel=cli`）；会话 TTL 默认 600 s |
| secrets 读取（stdio MCP） | 人工解锁会话 | 无请求头通道；经 IPC `vault.get`/`vault.resolve`（`channel=mcp`）；锁定 → `E_AUTH`，不在协议流上提示输入凭据 |
| agent 凭据 | `X-Grain-Agent-Key`（经工具层） | 每次验证、不建会话、按 label 限速；材料缺失/损坏按无效处理；`agent revoke` 下一请求生效 |

- 解锁全局单飞 + 失败退避；`lockPending` 状态防止锁失败后隐式恢复。
- 会话状态不落盘；钥匙串只缓存，重启后按需恢复未过期会话。
- `X-Grain-Agent-Key` 值接受带/不带连字符的 64 个十六进制字符；服务端每请求归一化后交给 vault 材料验证（不建会话、不缓存结果）。未知指纹（不匹配任何 label）直接拒绝、不做全局失败记录（避免 DoS 放大，残余风险见验收报告）；已知 label 的解密失败/材料损坏/已吊销走按 label 失败限速（`vault.agentMaxFailures`/`vault.agentLockSeconds`），一个 label 锁定不影响其他 label 与 `kb_*`。缺失/无效/吊销/材料损坏一律 `E_AUTH`，不透露该 key 是否存在。
- stdio 代理没有请求头通道：其 `secret_*` 只接受人工解锁会话（审计通道 `mcp`），锁定/无 vault 返回 `E_AUTH`，绝不在协议流上提示输入密码；`kb_*` 不受 vault 状态影响。
- MCP 协议层：`rmcp` Streamable HTTP 配置 `legacy_session_mode=false`（只服务 2026-07-28+，无 session id、无 `initialize`，每请求带协议元数据）；**stdio 代理的 handler 同样只声明 `[V_2026_07_28]`**；旧协议客户端不进入兼容路径，直接报协议版本错误并提示升级客户端。

### 8.5 审计

见 §5.7。要点：返回明文前写入、fail-closed、轮转、哈希链、只读命令可查、不是防篡改日志。

### 8.6 输入校验

- 笔记：`title` 非空 ≤200 字符且不含控制字符；**单篇正文 ≤8 MiB 且拒绝除 `\n`/`\t`/`\r` 外的控制字符**（`\r` 规范化为 `\n`，保证 JSON 转义最坏约 2×）；`project` 白名单；`tags`/`keywords` 数组元素非空、各 ≤32 项、每项 ≤200 字符；超出 `E_INVALID`。
- 检索：query ≤1024 字符；`limit` 1–100；`tags` 每元素非空。
- 路径：拒绝绝对路径、`..`、反斜杠、NUL、控制字符、空段、Windows 保留名/设备名、段尾点或空格、备用数据流（`:`）、目录、符号链接、`.grain/` 与 `secrets/.vault/` 逃逸。
- 统一路径规范化函数：`\`→`/`、NFC、原大小写、去掉 `./`；AAD、索引 path、authority path 全部使用规范化后的值；冲突判定另加 casefold（§5.2）。
- 分享包：清单 ≤4 MiB、单文件 ≤64 MiB、总字节 ≤2 GiB、文件数 ≤20000、单路径 ≤1024 字节；条目集合严格相等。
- 备份包：单文件 ≤64 MiB、单卷 ≤`backup.partMaxBytes`、文件数 ≤20000，总字节 ≤`backup.maxBytes`（默认 128 GiB，按 §6.8 分包）；未知条目拒绝。
- IPC/MCP：JSON 请求体 ≤32 MiB / `mcp.bodyMaxBytes`（默认 20 MiB，范围 16–64 MiB）；正文已拒绝控制字符，转义最坏约 2×；JSON 最大深度 64、单对象字段数 ≤256。
- 检索结果：`limit` 与候选上限见 §6.4；摘要 ≤200 字符。

### 8.7 日志与脱敏

- 日志只记录事件、计数、错误码、耗时；不记录 token、密钥、明文、请求体、Authorization、URL userinfo、笔记正文。
- 集中脱敏函数在写入前过滤；日志按大小轮转。
- MCP/CLI 错误消息同样走脱敏。

---

## 9. 性能与内存

### 9.1 预算表

口径：`grain daemon` 真实进程；稳态 RSS 为就绪并稳定 2 s 后采样；查询 p50/p95 为 20 条查询 × 5 次；CLI 为热态 20 次中位；重建为冷进程、独立临时数据目录、3 次中位。

| 指标 | 2000 篇 | 10000 篇 | 50000 篇 | 依据（实测） |
|---|---|---|---|---|
| daemon 稳态 RSS【目标】 | ≤40 MB | ≤55 MB | ≤80 MB | 原型 schema Tantivy 稳态 4.66 MiB + SQLite/tokio/rmcp 运行时；**常驻 writer 50 MB 是 arena 上限、不是稳态占用**（稳态在预算内）；当前是工程目标，P0 用真实 daemon（含 vault/HTTP）实测校准；不含 argon2 派生峰值（单次 +65 MiB） |
| 查询 p50【目标】 | ≤2 ms | ≤3 ms | ≤5 ms | 原型 schema 50k 实测 0.024–0.157 ms（高频/CJK）；设计 schema（多字段+权重）需复测 |
| 查询 p95【目标】 | ≤5 ms | ≤8 ms | ≤20 ms | 原型 schema 50k 实测 0.027–0.243 ms；设计 schema 需复测 |
| 索引重建【目标】 | ≤5 s | ≤12 s | ≤30 s | 原型 schema 50k 实测建库 2.31 s（其中预处理 1.51 s）+ 侧车/校验；侧车 +0.93 s 来自 SQLite 侧车实测、rusqlite 需复测；设计 schema 需复测 |
| CLI 热态中位【目标】 | ≤50 ms | ≤50 ms | ≤50 ms | Rust 单二进制 + 本机 IPC（工程目标，待实测） |
| 启动到 `/health.ready`【目标/expected threshold】 | ≤150 ms | ≤200 ms | ≤300 ms | 口径：daemon 进程内 `start`→`/health.ready`（不含启动对账，§9.3）；CLI 父进程观测时间仅辅助、不参与预算比较。**50k 期望门槛已在两个声明 REP 上达标**（冻结树二进制重测，2026-12-06，5 轮中位）：REP `win11-dev-01` **292.40 ms**（binary sha256 `993f30ff…`）、REP `wsl2-ubuntu2204-dev-01` **163.422 ms**（binary sha256 `c4f7cfe3…`），均 ≤300 ms；优化系列、原始离群样本与测量协议见 `startup/profile.md`、`preflight/results/p0-residual-hardening/rss/*-daemon*.json`。expected 仍为 expected，actual threshold 未改标（无需校准）；`p0-closeout` 的 Windows 1528.6 ms（CLI 外部口径，历史）与 Linux 522 ms 仅作跨 REP 信息性背景 |
| 合法 8 MiB 正文写入峰值 RSS【actual threshold（声明 REP）】 | expected ≤256 MB（设计目标，未达；保留） | 同 | 同 | **写路径峰值**（worst-token 正文）；写入成功后回落 settled ≤128 MB（expected；实测 41.16 / 20.64 MB ✅）。**actual threshold（2026-12-06 校准评审，绑定 REP）**：REP `wsl2-ubuntu2204-dev-01` / `win11-dev-01` 的 worst-token 峰值 **≤384 MB**（容差按 §9.1.1 的 REP 口径）。本轮 final 实测：Linux VmHWM **357.75 MB** / settled **41.16 MB**，Windows WorkingSet64 近似 **358.46 MB** / **20.64 MB**；pre-change（本次优化前）414.05 / 358.29 MB（更早 pre-optimization 430.78 / 375.30 MB）。优化链：整串 NFKC + 写路径拷贝削减（430.78→414.05）→ 流式 `preprocess_text`（414.05→357.75）→ 大正文后 `malloc_trim`（settled 325.82→41.16）。根因/曲线/同机 A/B 与评审见 §9.1.1 与 `preflight/results/p0-final-closure/`。**不并入** idle 稳态 RSS 预算，两者不得合并或互相替代；**8 MiB 大小/控制字符/错误码契约不变**；expected ≤256 仍作为设计目标，未静默删除。 |
| index/语料【目标】 | ≤2.0× | ≤2.0× | ≤2.0× | 原型 schema Tantivy 0.358× + scan 1.0× = 1.358×（**推算**）；设计 schema 的 8 个 STORED/display 字段保守估 +0.2–0.4×，故把目标定为可守的 2.0×；若超，优先优化 display 字段/notes_scan（R11）而不是静默放宽 |
| 二进制【目标】 | Linux ≤14 MB / Windows ≤36 MB | 同 | 同 | 实测 Tantivy 最小程序 Linux 8.86 MB、Windows 18.05 MB（报告文字，无归档）；加 rusqlite/rmcp/axum/RustCrypto/zip/keyring 后仍需复测。**`p0-residual-hardening` 顺带实测（冻结树 release）**：Windows **16.87 MiB**（≤36 MB ✅）；Linux gnu **17.75 MiB > 14 MB expected ❌**（musl 静态产物另计）。Linux 行属**期望门槛未达**、非本 change 三项 delta 要求，如实记录为信息性/未修复（`bench/section91-before-after.md` §5） |

**门槛口径（expected threshold / actual threshold / REP）**：上表数字默认是 **expected threshold（期望门槛）**——设计初期目标，不是对外承诺、也不是“已验证通过”；只有同时满足 §9.1.1 的四项证据条件才能改标为 **actual threshold（实际门槛）**。actual threshold 不是全局数字，而是绑定 **Reference Environment Profile（REP，参考环境档位）** 的五元组 `(指标, 平台/架构, REP, 测量协议, 值+容差)`；验收只在声明的参考 REP 上判定，跨 REP 的绝对数字仅作信息性报告。性能取舍优先级：正确性/数据安全 > 搜索 p50/p95 > 交互响应（CLI 热态、startup ready） > 稳态内存 > 合法大输入峰值内存 > 索引/存储体积 > 重建/后台吞吐；允许在门槛内显式做空间/时间交换，但任何优化不得把其它已达标指标推过门槛。评测方法、startup 内部口径与 A/B/历史基线复用规则见 §9.1.1 与 §9.3；**不得静默放宽门槛，未验证项不得归档为通过**。

> **证据等级**：表中 RSS、索引体积、重建耗时来自**原型 schema**（单 `content` 字段）或推算，不是 §5.6 设计 schema 的实测；`index/语料` 的 meta 部分是假定。P0 校准前，§9.1 是设计约束而不是已验证预算；不得把这里的数字当作设计 schema 已达成。**`p0-residual-hardening`（2026-12-06，冻结树二进制）已在两个声明 REP 上完成 50k 设计 schema 实测**：startup/RSS/CLI/查询 p50/p95/insert/index 比均达 expected threshold；8 MiB 写路径峰值已按 §9.1.1 校准为 actual threshold（384 MB peak，settled 达 expected）；二进制 Linux 期望未达（17.75 MiB >14 MB，信息性、未修复）。**`p0-final-closure`（2026-12-06）补齐 2k/10k/50k 最终树复测、严格冷重建观察与 daemon 内部 commit p95**；证据根 `preflight/results/p0-final-closure/`（汇总 `bench/summary.{json,md}` 与 `README.md`）。

> 2k/10k 两列除 `substringAutoMaxDocs`（10k 有实测）外均按 50k 实测外推，标为【目标】；P0 后按校准政策实测校正。`index/语料 ≤2.0×` 是**上限**：按原型 0.358× Tantivy + 1.0× 侧车 + 8 个 STORED/display 保守估 0.2–0.4×，合计约 1.6–1.8×；超过 2.0× 时先做设计优化（display/notes_scan），不得静默放宽。

> 启动 ready 预算（≤150/200/300 ms）不含 recovery 的索引重建/备份恢复现场；发生一次性恢复时按 `daemon.startTimeoutSeconds` 等待且 `ready` 前不对外服务（§4.3/§4.6）。CLI 列表命令受 `limit`（默认 100）分页保护，不属于"CLI 热态 ≤50 ms"的简单命令口径。

**预算校准政策**（避免反复改门槛）：
1. 上表是**设计约束**，不是对外承诺；每行已注明实测或"待实测"。
2. P0 完成后用 `grain bench` 在 Windows 与 WSL（ext4）各跑 3 次取中位，形成**基线**。
3. **锁定规则（设计目标先行）**：§9.1 是设计目标；P0 基线只用于**证明目标可达**，不得因为基线偏高就自动抬高门槛。若基线中位超过设计目标，必须先做设计优化（例如 display 字段不重复存、notes_scan 仅 ASCII/压缩、索引段策略）或由评审显式批准调整（记录原因/数据），且新目标不得超过原目标的 1.5×。只有**连续 3 次**运行超过已锁定预算才触发设计优化；不得为了"跑通"临时放宽。
4. 合成语料视为最坏情况（命中集大）；非合成语料（operator 或 AI 收集的公开语料）另按语料目录测一次并单独记录。
5. **兜底查询单独约束**：单次子串兜底预算（默认 150 ms）不计入主路径 p95 目标；命中不足触发兜底时，端到端耗时可能高于 p95，结果必须带 `substringScan` 标记（`scanned`/`truncated`）。兜底不得无限阻塞，预算耗尽即截断。

#### 9.1.1 门槛口径：expected threshold / actual threshold / REP

- **Expected threshold（期望门槛）**：设计初期未经实机验证的数字；§9.1 表中未标注实际门槛的数字默认属于此类。它是开发目标，不是对外承诺，也不是“已验证通过”。上文第 3 条“1.5× + 连续 3 次”锁定规则仍按 expected threshold 执行；其中“评审显式批准调整”只调整 expected threshold 数值（≤原目标 1.5×），**不等同于 actual threshold 认定**，actual threshold 必须走下方四项条件。
- **Actual threshold（实际门槛）**：期望门槛经完整证据评审后可改标的实际可达门槛。改标必须**同时**满足：
  1. 至少两种独立、合理的优化方案在同一测量口径下实测；
  2. 有 profile/根因证据说明剩余成本不可再降，或继续降低会越过其它更高优先级门槛；
  3. 用同机 A/B（或等价历史基线）证明没有其它指标回退；
  4. 在验收报告给出测量值、方案、回退项、影响与评审结论，并同步更新 §9.1。
  - 未达实际门槛不得归档为通过；不得静默修改门槛（包括“临时放宽”）；未验证项不得标为通过。
  - 环境/硬件变化后可重新评估 actual threshold，但重新评估同样需要上述证据与留痕，不得口头改标。
- **Reference Environment Profile（REP，参考环境档位）**：actual threshold 不是全局数字，而是五元组 `(指标, 平台/架构, REP, 测量协议, 值+容差)`。REP 至少记录：OS 版本/构建、电源模式、Defender/索引器状态、CPU 型号/核数、RAM、磁盘类型与文件系统（NTFS/ext4、是否 WSL2 vhdx）、WSL2/原生 Linux、runner/主机身份、并发条件。
  - 里程碑验收只在**声明的参考 REP** 上进行；所有结果必须写清 REP（报告与证据同时记录）。
  - 换机器时先归类：属于已有 REP → 沿用该 REP 的 actual threshold；不属于 → 先建新 REP 的 baseline，旧 actual threshold 不适用于它。
  - 跨 REP 的绝对数字只作信息性报告，不直接判 pass/fail；回归检测优先用同 REP 历史基线。
  - REP 变化（OS 大版本、参考硬件替换、WSL 升级、AV/电源策略变化）会使旧 actual threshold 失效，需重测并留痕。
- **性能优先级（取舍中心）**：正确性/数据安全 > 搜索 p50/p95 > 交互响应（CLI 热态、startup ready） > 稳态内存 > 合法大输入峰值内存 > 索引/存储体积 > 重建/后台吞吐。允许在门槛内显式做空间换时间/时间换空间；但任何优化不得把其它已达标指标推过门槛；优化导致其它门槛回退时必须回退该优化。
- **A/B 与历史基线复用**：有可比历史基线（同 commit、同平台/主机类别、测量协议、数据 schema）时优先复用历史基线，只补缺失/条件变化的指标；只有无历史、条件变化或怀疑回归时才做同机 A/B；A/B 只补需要项，结果登记进基线登记表（REP × 平台 × commit，含 host fingerprint、协议、指标值与原始样本来源，§9.3）。比较脚本只读原始证据，不得手改生成 JSON。
- **startup 预算口径**：预算按 daemon 进程内时间比较——从 daemon 初始化开始到 `/health.ready`（不含 startup reconciliation，`ready` 先于 indexReady）；CLI 父进程观测时间仅辅助记录，MUST NOT 与预算比较。Windows/Linux 使用同一采集方式：daemon 在 ready 时输出结构化 `startup.timing` INFO 日志事件（字段 `startupMs` + `phases[{name,ms}]`，单调累计毫秒，不含路径/token/正文），harness 从该事件取内部时间（§9.3）。**最终判定（冻结树二进制，2026-12-06，50k 合成语料，5 轮中位）**：REP `win11-dev-01` **292.40 ms**（binary sha256 `993f30ff…`）、REP `wsl2-ubuntu2204-dev-01` **163.422 ms**（binary sha256 `c4f7cfe3…`），均 ≤300 ms——**expected threshold 达标**；expected 仍保持 expected，**无需改标 actual threshold**（不启用 actual-threshold 评审）。原始样本保留离群轮（Windows 第 1 轮 1447.78 ms 为 drifted-dir/冷对账离群，Linux 第 2/3 轮 701.50/535.33 ms 为 WSL2 process-start jitter），取 5 轮中位；测量复用同一 prepared 数据目录（Windows rowCount 50420、Linux notes 50085，≤0.9% harness probe notes；非 `-Fresh`，协议说明见 §9.3）。`p0-closeout` 的 Windows 1528.6 ms（CLI 外部历史口径）与 Linux 522 ms 属跨 REP 数字，`bench/baseline-compare-*.txt` 全部归类为 `informational-cross-rep`（0 reusable-history、0 pass/fail），不参与判定。
- **合法 8 MiB 正文峰值 RSS**：该行是**写路径峰值**（含 worst-token 正文）预算，成功后还需记录回落（settled）值；它**不是** §9.1 的 daemon 稳态 RSS 预算，两者不得合并、不得互相替代或推导。expected：worst-token ≤256 MB、settled ≤128 MB。**2026-12-06 校准评审结论（p0-final-closure）**：按下文四项条件记录 **actual threshold = 384 MB peak（REP `wsl2-ubuntu2204-dev-01` / `win11-dev-01`，测量协议 VmHWM / WorkingSet64 近似）**，settled 仍按 expected ≤128 MB（实测 41.16 / 20.64 MB ✅）。证据链：① 三轮独立优化同协议实测——整串 NFKC + 写路径 body 拷贝削减（同机 A/B：430.78/375.30 → 414.05/358.29 MB）、流式 `preprocess_text`（414.05/358.29 → 357.75/325.82 MB）、大正文后 glibc `malloc_trim`（settled 325.82 → 41.16 MB）；② 根因/曲线：峰值随 token 密度线性增长而与正文字节数弱相关——同 REP 下 1/2/4/8 MiB multi 峰值 59.54/102.10/188.36/357.75 MB，8 MiB single 仅 134.19 MB，说明残余成本来自 token 数驱动的预处理/Tantivy postings，而不是 body 拷贝；继续压低需要改索引 schema/写入策略（超出 P0，列入后续评估）；③ 同机 A/B 无回退：最终树 2k/10k/50k bench 的 insert/p50/p95/index 比/段数与 pre-change 同 REP 对照仍在 §9.1 内，未把任何已达标指标推过门槛；④ 本段与 `docs/p0-acceptance-report.md` §5.3/§6 记录测量值、方案、残余风险与评审结论，§9.1 表同步。**expected ≤256 保留为设计目标，不删除、不静默放宽**；8 MiB 契约不变。证据根 `preflight/results/p0-final-closure/memory/`（`linux-body-memory-final2.json`、`windows-body-memory-final2.json`、`*-final.json`、`*-prechange` 对照）。

### 9.2 内存设计要点

1. Rust 无 GC；`tokio` 多线程运行时按 CPU 核数配置（默认工作线程 = min(4, 核数)）。
2. 不常驻分词词典（bigram 为纯函数）；不引入 jieba（避免 14 MB 级词典）。
3. Tantivy 用 `MmapDirectory`，索引页由内核 page cache 管理；进程匿名内存主要是 reader/writer 缓冲：**常驻增量 writer 预算 50 MB**，**重建 writer 200 MB（仅重建时占用）**。
4. 重建/导出/导出校验全流式：`io::copy` + `sha2`，不把全量行或整库读入内存。
5. HTTP/IPC 请求体流式解析并设上限；MCP 无 session（2026-07-28）。
6. 摘要只对返回的命中条数计算，按需读取对象。
7. 监听只保存待判定路径集合，防抖队列上限 `watch.maxPendingPaths`（默认 10000），超出时对受影响目录转范围对账。
8. 子串兜底的 `notes_scan` 常驻磁盘、不常驻堆；SQLite 页缓存有界（默认约 2 MiB/连接），扫描按行流式读取。
9. Tantivy 段合并是后台线程，合并期间内存/IO 上升；维护任务放在空闲窗口，记录 `segments` 指标。
10. argon2id 派生有约 +65 MiB 的瞬时 RSS 尖峰（m=64 MiB 的算法内存，无法避免）；**连续多轮峰值 137 MiB 是 Go 原型的报告数字（📄，无 results 归档）**，Rust 侧大块内存可能归还 OS，预期约 65 MiB，需在 daemon 内用 `PeakWorkingSet`/`/proc` 实测确认。解锁/初始化/改密全局单飞，同一时刻最多一次派生，并避免与 50k 重建/备份并发；`vault status` 不把峰值计入稳态预算，稳态采样在派生结束 2 s 后。
11. notify 事件队列有界（`watch.maxPendingPaths`）；watch 数量受系统 inotify 上限约束，超限时降级定时快扫（§6.3），不把事件堆在内存里。

### 9.3 测量方法

- 内置 `grain bench`：语料生成（确定性 seed）、索引重建、查询 p50/p95、体积测量；输出 JSON 并可写文件，可作为基线。
- `grain bench --corpus <dir>`：以只读方式使用**非合成语料**——operator 提供的语料，或 AI 收集的公开可访问文章/文档（公开语料 manifest 记录公开 URL/许可/抓取时间/sha256，内容不入库）；测量同一设计 schema 的建库/查询/体积。不复制/修改/提交语料，报告只记录语料来源类别（`sourceKind`）、来源/许可说明（`sourceLabel`/`licenseNote`）、文档数、字节数与测量条件，**不写正文/绝对路径**；缺失/不可读/非目录 → `E_INVALID`。公开语料只记录聚合元数据，不得描述为用户私有语料或代表所有用户；非合成语料结果与合成语料分别记录、不得互相替代，判定同样按 §9.1 的 expected/actual 门槛与 REP 口径。
- **provenance 只增字段**：`corpusSource` 内新增 `sourceKind`（`synthetic|public|operator`）、`sourceLabel`、`licenseNote`；既有 bench JSON 字段（含 `corpusSource` 已有字段）不变。CLI 设置：`--corpus-source-kind`、`--corpus-source-label`、`--corpus-license-note`；使用 `--corpus` 时 `sourceKind` 默认 `operator`，`public` 必须同时给出 `--corpus-source-label` 与 `--corpus-license-note`，报告回显 provenance。
- **真实 daemon 进程测量**（独立 harness，不由 bench 进程冒充）：50k 稳态 RSS、CLI 热态中位、启动到 `/health.ready`、索引 commit p95。报告 MUST 记录进程边界（daemon vs bench harness）、平台/核数/采样方法、3 次中位或全部原始样本；daemon RSS 对照 §9.1 目标，bench 的 `rssMb` 不参与该判定。
- **startup 内部测量**：daemon 在 ready 时输出结构化 `startup.timing` INFO 日志事件（字段 `startupMs` + `phases[{name,ms}]`，单调累计毫秒，不含路径/token/正文）；Windows/Linux harness 都解析 `.grain/daemon.log` 中**最后一条** `startup.timing` 事件取 daemon 内部 `start`→`/health.ready` 时间，3–5 次中位并保留原始样本；CLI 父进程观测时间另记、仅作辅助，MUST NOT 参与 §9.1 判定。固定条件：每轮重启 daemon、清空 `daemon.log`，Linux 每轮重启前 `sync` + 2 s 冷却以避开 ext4 journal 抖动（长会话 I/O 退化轮单独归档、不作为最终口径）；Windows 冷启动/Defender 扫描与 Linux 宿主 I/O、WSL2 process-start 离群轮保留在原始样本中、按 5 轮中位判定（`startup/profile.md`）。**协议说明（诚实记录）**：本轮 50k warm-start 系列复用同一 prepared 数据目录（Windows rowCount 50420、Linux notes 50085，含 ≤0.9% harness probe notes；未用 `-Fresh`，以避免额外约 10 min Windows / 30 min WSL2 准备时间）；中间/受污染轮次保留在 `rss/` 供审计但不进入自动 summary（`windows-daemon-opt-a.json`、`windows-daemon-opt-ab.json`、`windows-daemon-opt-abc-prefreeze.json`、`linux-daemon-opt-abc-prefreeze.json`、`linux-daemon-io-contaminated.json`、`linux-daemon-frozen-busy.json`）；冻结树二进制 sha256 为 Windows `993f30ff…`、Linux `c4f7cfe3…`。
- **最终树 bench（2k/10k/50k）**：`grain bench --docs 2000|10000|50000` 在最终 release 二进制上 Windows 与 WSL2/ext4 各跑 3 次，按档位取中位并保留原始样本；bench 进程边界与 daemon 稳态 RSS 严格分开。2k/10k/50k 三档都必须有证据，缺失档位标 `not measured`，不得外推为通过。证据 `preflight/results/p0-final-closure/bench/`。
- **严格冷重建观察（auxiliary，不等于 §9.1 索引重建预算）**：冷进程、独立临时数据目录、复制 prepared 50k 数据目录后删除 `.grain/index`，执行 `grain index rebuild --accept-external`。该命令会先启动 foreground daemon 并等待 startup reconciliation，因此端到端墙钟包含恢复扫描，**不能**与 §9.1 的 bench `insertMs`/设计 schema 建库预算直接比较；它是运维侧观测项，单独记录并写明进程边界。Linux/WSL2 ext4 观测 22.5 s；Windows 本轮 50k 在 300 s 内未完成（recovery 扫描 50k 文件），作为已知运维风险记录，不据此改 §9.1 bench 判定。证据 `preflight/results/p0-final-closure/rebuild/`。
- **daemon 内部 index commit p95**：daemon 在成功 `commit + reader.reload` 后输出结构化 INFO 事件 `index.commit.timing {"commitMs":<f64>,"docs":<int>}`（只含耗时与文档数，不含路径/正文/token）；harness 解析本轮 `.grain/daemon.log` 的事件计算 p50/p95/样本数，样本不足标 `insufficient samples`。**MCP/CLI 客户端往返时间只能作为 proxy，不得冒充内部 commit p95**。证据 `preflight/results/p0-final-closure/commit-p95/`。
- **REP 记录**：每份测量证据必须记录 §9.1.1 的 REP 字段（OS 版本/构建、电源模式、Defender/索引器状态、CPU 型号/核数、RAM、磁盘类型与文件系统、WSL2/原生 Linux、runner/主机身份、并发条件），以及平台、二进制 sha、数据目录类型（NTFS/ext4）；验收报告必须声明采用的 REP id；跨 REP 数字只作信息性展示，不作为 pass/fail 依据。本轮声明 REP：`win11-dev-01`、`wsl2-ubuntu2204-dev-01`（`preflight/results/p0-residual-hardening/rep/*-host-profile.json`）。
- **基线复用与 A/B**：基线按 REP × 平台 × commit 登记（host fingerprint、数据 schema、测量协议、指标值与原始样本来源）；有可比历史基线时只比历史并补缺失/条件变化项，只有无历史、条件变化或怀疑回归才同机 A/B；A/B 只补需要项，结果登记进基线登记表。比较/汇总脚本只读原始证据，不得手改生成 JSON。本轮对照结论：`p0-closeout` 历史与本次为**跨 REP**（REP id 不同），`bench/baseline-compare-{windows,linux}-daemon.txt` 全部为 `informational-cross-rep`（Windows 10/10、Linux 5 cross-rep + 2 needs-measurement，0 reusable-history、0 pass/fail）；本次 50k after 数字作为新基线，commit 后登记进 `preflight/bench-baselines.json`。汇总 `bench/summary.{json,md}` 已重生成：7/7 证据组 complete、122 个指标、每个数字带源路径；public 微语料指标标为信息性，memory 的 measurementStatus 与 budgetStatus 分离，verify 组 complete。
- **spec verify**：`preflight/results/p0-residual-hardening/verify/{local-daemon,note-store,search-index}.json`（iteration 3 最终，均 `PASS`、0 CRITICAL、0 warning；round-2 警告已全部关闭）；结论与 warning 摘要见验收报告 §7，不替代本轮测量证据。
- **8 MiB 正文内存测量**：idle 稳态 RSS、写路径峰值、写后 +1s/+5s 回落、重启后 RSS 分开采样、分开报告；写路径峰值对照 §9.1 的 large-body 峰值预算，**不得**并入或替代 daemon 稳态 RSS 预算。口径：Linux 读 `/proc/<pid>/status` 的 VmHWM/VmRSS；Windows 为 WorkingSet64/PeakWorkingSet64 **近似**（页面缓存/mmap 影响，Windows 与 Linux 数字非 1:1 可比；VmHWM/PeakWorkingSet 是进程生命周期最大值，写后采样可能漏掉响应前已释放的瞬时峰值）。
- 平台：Linux 读 `/proc/self/status`；Windows daemon/RSS 用 `WorkingSet64` 近似（当前 windows-sys feature 未暴露 `GetProcessMemoryInfo`），大正文测量另用 WorkingSet64 近似，均与 Linux VmRSS 非 1:1 可比。
- 基准 JSON schema v1：`{v:1,os,arch,rustVersion,tantivyVersion,docs,seed,corpusBytes,indexBytes,objectBytes,insertMs,queryP50Ms,queryP95Ms,cliHotP50Ms,rssMb,builtAt}`；字段只增不删。收尾新增只增字段：`corpusSource`（合成/真实语料标签、文档数、字节数，不含绝对路径；**嵌套只增字段** `sourceKind`/`sourceLabel`/`licenseNote`，既有字段保留）、`processBoundary`（`bench`/`daemon`）、`samples`/`medians`（原始样本与中位，按平台与测量轮）。
- `--baseline <file>`：读取同 schema 基线，逐指标比较；任一指标超过 `baseline × 1.20`（默认容差，可配 `--tolerance`）记为 `regression`；有 `regression` 时退出码 3，否则 0；结果 JSON 增加 `regression:{field,baseline,current,ratio}[]`。无基线时只输出本次报告。
- CI/本地均可复跑；报告写到用户指定路径（默认临时文件），不进入用户数据目录。

### 9.4 检索性能模型（为什么不需要额外优化）

> 本节数字同样来自**原型 schema**，用于解释机制与量级；设计 schema 的 P0 复测见 §9.1 校准政策。

- Tantivy 0.27 的 Boolean `term-union`/`term-intersection` 在 sum 组合下使用 `block_wand`/`block_wand_intersection`（`Other` 回退；普通单 term 不走该路径）；原型 schema 实测 28,385 命中的高频词 top-20 只要 0.024 ms。因此**不需要** FTS5 时代的"计数探针 + `ORDER BY rowid DESC` 路由"（报告里 6.6 ms 是 rowid 路由，不是内容 recency；mtime recency 实测 74–80.5 ms，不可用）。
- 查询成本主要由命中集大小、词表规模与段数决定：原型 schema 6 段时高频词 0.070 ms，合并到 1 段 0.023 ms；维护任务应保持段数在 `index.maxSegments` 以内（设计 schema 需复测）。
- `Count` collector：无删除段时 TermQuery 读 `doc_freq` 为 O(1)；有 tombstone 后退化为扫描匹配集（独立 5 万文档计数实验：0.0004 ms → 一条 delete 后 0.0424 ms）。Boolean/Phrase 的 `totalHits` 本来就要扫描（原型 schema CJK 短语约 0.149 ms），可接受。
- CJK 路径：bigram 短语 `PhraseQuery`，原型 schema 实测 p50 0.005–0.155 ms（A 纯 bigram）；远低于 5 ms 预算。
- 索引体积：原型 schema 10.93 MB（0.358× 语料）+ 扫描侧车约 1.0×；设计 schema 会更大，需 P0 复测；内存无词典常驻。
- 本语料词表小（16,348 term、头部 180 个高频词），绝对延迟偏乐观；真实 50k 笔记词表更大，实测需在 `grain bench` 中用真实语料复核，但同语料横向对比有效。
- 内存口径：Tantivy 索引页是 mmap page cache，稳态 RSS 不等于索引大小；上界为索引大小 + 匿名内存。

---

## 10. 可靠性

### 10.1 崩溃恢复矩阵

| 崩溃点 | 恢复动作 |
|---|---|
| 写完临时文件、未 rename | 清理 `*.tmp` |
| rename 后、authority 提交前 | intent `file_written`：校验文件哈希 → 匹配则前滚提交；不匹配则回滚 |
| authority 提交后、索引提交前 | intent `authority_committed`：补索引（Tantivy 重新 add/commit），清除 |
| Tantivy commit 后、intent 清理前 | 幂等清理；提交是原子的（`meta.json` 切换），旧 commit 仍可打开 |
| 删除/改名/恢复中途 | 按 §6.13 的 kind×state 表幂等补完 |
| 备份 replace 中途 | 按 `journal.json` 状态前滚/回滚 |
| 分享合并中途 | 按 `merge.journal` 报告，不自动前滚 |
| 分享出站构建中途 | 清理 `.tmp-*`；`.prev-*` 按登记版本恢复（§6.13 第 5 步） |
| `sync pull` 中途 | 按 `syncWindow.preHead` 判定：未生效则清窗口；已生效则按工作区重算权威，不还原 |
| 回收站恢复中途 | intent(restore) 幂等补完 |
| 漂移还原中途 | intent(accept-external, `file_written`) 幂等补完；目标被占用时有界重试（§6.3） |
| 审计轮转中途 | 最旧先改名、目标不覆盖；`current` 缺失时下一次 append 新建并承接最后一段哈希；编号空洞容忍，不丢已 fsync 行。实现口径：启动/下一次 append 按编号分类——单个空洞且 `.m+1..` 已移位 → 从断点续做（不重放已移位后缀）；多个空洞/来源与目标同时存在且不构成已移位后缀 → 无法安全分类时**保留全部文件**并报 `audit.rotation_anomaly`，本次及后续 append 暂时按软阈值写 current，运维归档后重启恢复常规轮转 |
| vault 初始化/改密中途 | `meta.json` 最后写（缺失视为未创建）；同类型多份 wrap 逐个尝试；新 password wrap 成功后才删旧 wrap |
| token/控制文件写中途 | 原子写：旧值或新值之一有效；残留 `*.tmp` 由启动清理；token 轮换后客户端 401 重读 |
| authority 掉电丢最后事务 | `synchronous=NORMAL` 可能丢最近提交；不静默修复，按 §10.3 从 `notes/`+`secrets/` 重建（`written_by=accept-external`） |
| 索引代际切换中途 | `current` 要么指旧代际要么指新代际；旧代际在无 reader 后清理；损坏则重建 |

### 10.2 磁盘满

- 所有写入前检查剩余空间（`storage.minFreeBytes`，默认 256 MiB）；低于阈值给可操作错误 `E_IO`（`context.reason: disk_full`）。
  - **检查范围（`p2-disk-quota` 定稿）**：内容写入口在**写锁内、落 intent 之前**检查——`kb_store`/`kb_update`/`kb_rename`/`secret set`（含覆盖）/`trash restore`/`drift restore`/`backup import` 的 merge/replace（实际接线在 `p2-backup-restore`）/`share merge`。不检查：删除（只删/登记 trash）、只读命令、审计追加（审计有独立的 fail-closed 路径）；`sync pull`/`index rebuild --accept-external` 等维护路径由各自流程的失败语义处理。
  - `storage.minFreeBytes=0` 跳过检查（零值语义见附录 A）；`available_space` 查询本身失败时**不**按“空间不足”判失败：记结构化日志事件 `disk_space.unknown`（`source=write|doctor`）后放行，由 OS `ENOSPC` 兜底，避免把“无法查询”变成“永久不可写”。
  - 不足 → 返回 `E_IO`（`context.reason: disk_full`），**零写入**：不创建文件/对象/authority 行/intent，不报告成功；检查在写锁内，并发写不能绕过。错误消息给动作（释放磁盘空间或调低 `storage.minFreeBytes`），不打印敏感信息。
- 备份导出/分包与 share export 前按预估总字节检查剩余空间（不满足 `E_IO disk_full`，零写入）；流式写途中不足时删除半成品并报错。
- 原子写失败不产生半写文件；索引失败不回滚已落盘文件。
- 磁盘满时审计不可写 → 审计追加返回 `E_IO`（`context.reason=disk_full`），明文读取 fail-closed（明确报错、不返回明文）。**本 change 只保证审计 fail-closed，不改变全局 `/health.state=degraded` 状态机**（审计故障由 `doctor` 报告；`§10.3` 与 health 的统一留给后续 change，不静默声称已满足 §10.2 的全局降级要求）。
- `grain disk usage` 展示各类占用、生效限额与超限项（`quota`，§7.7）；`doctor` 报告风险，稳定 finding code 为：
  - `trash_over_limit`（既有）：`trash.maxBytes>0` 且回收站字节数超限，details 含 `entries/bytes/maxBytes`；
  - `drift_over_limit`（`p2-disk-quota` 新增）：`drift.maxBytes>0` 且漂移留证字节数超限，details 含 `bytes/maxBytes/keepDays`，建议 `grain drift purge`；
  - `free_space_low`（`p2-disk-quota` 新增）：`minFreeBytes>0` 且剩余空间低于阈值，details 含 `freeBytes/minFreeBytes`，建议释放空间或调低阈值。
  - 发现任一项退出 3；报告只读，`doctor --fix-acl` 不改变这些 finding；限额为 0 时不报告（不做“查询失败”finding，查询失败只记 `disk_space.unknown` 日志）。
  - 测量口径：`quota.drift.usedBytes` 与既有顶层 `drift` 同源（`dir_size` 目录字节统计）；`doctor` 的 `drift_over_limit` 用留证扫描统计。正常一致；drift 根下非留证杂项目录/文件或扫描不完整时可能不同，属已知口径差异。
- 对象/回收站/漂移/审计都有保留策略（附录 A）：回收站与漂移按天数 + 容量淘汰，审计按大小轮转，对象按引用 GC；都不设"总量配额"，磁盘不足由写前预检拦截，不进入不可写死锁。

### 10.3 损坏与降级

| 损坏 | 行为 |
|---|---|
| Tantivy 索引损坏 | 检索 `E_IO` + `health.state=degraded`；`index rebuild` 从权威重建 |
| 权威库损坏 | daemon 启动失败并给出恢复指引；有备份则用 `backup import --offline` 恢复；无备份但 `notes/`/`secrets/` 完整时按下方"从文件重建"流程恢复（回收站/审计/分享历史不可恢复） |
| 对象缺失/哈希不符 | 拒绝还原；标记 corrupt；健康降级；`doctor` 报告；可用备份/回收站恢复 |
| vault 元数据损坏 | 不阻止 daemon `ready`；vault 操作/解锁与 `doctor` 报 `E_IO`；不得覆盖原文件；提示从 `secrets/.vault` 备份恢复 |
| 审计损坏 | 密码读取 fail-closed（append `E_IO`）；`audit tail`/`audit summary` 在扫描范围含损坏时返回 `E_IO`（不呈现部分完整结果）；`doctor`（普通检查报缓存 fail-closed 状态，`--deep` 报 `audit.corrupt_line`/`audit.chain_gap`/`audit.rotation_anomaly`）给人工归档指引；不自动截断/删除；损坏段之后的行仍可读；归档损坏段并重启后从存活尾部续链，链起始空洞只报告不阻断。审计损坏不改变全局 `ready`/`degraded`（见 §10.2 澄清） |
| 设置非法 | 启动失败并指出字段；不覆盖原文件 |
| `syncWindow` 卡住 | 写命令返回 `E_BUSY`；`doctor` 报 `sync.window_stuck`；人工修复后重启 |
| 备份 restore 现场未收敛 | 启动恢复按 `journal.json` 相位回滚/前滚；`--offline` 导入打开数据目录时先执行同一收敛，无法收敛 → `E_IO`（`restore_site`）保留现场并提示先 `grain daemon start`（不得在未收敛现场上报告导入成功，否则下次启动会静默回滚）；`doctor` 报 `backup.restore_incomplete`/`backup.rollback_failed`/`backup.restore_unrecognized`（退出 3），人工处理前不得删除 `.grain/backup-<ts>/`（旧数据永不自动删除） |
| `--offline` 隔离的损坏权威库 | 隔离目录 `.grain/authority-corrupt-<ts>/` 永不自动删除；`doctor` 报 `backup.authority_quarantined`；确认权威库已恢复后可人工删除 |

**从 `notes/`+`secrets/` 重建权威（无备份的灾难恢复）**：停 daemon → 把损坏的 `.grain/authority/` 整目录改名保留 → 启动（初始化空权威库）→ `grain index rebuild --accept-external`。扫描范围 = `files` 收录范围（`notes/**/*.md` + `secrets/*.md`，排除 `secrets/.vault/**` 与非 `.md`）；所有磁盘条目被视为"未登记"，按磁盘字节重建对象、权威与索引（`written_by=accept-external`，secrets 只搬密文不解密）。该流程不恢复回收站、审计链、漂移留证、分享登记等历史，属于已知代价；`doctor` 必须在报告中明示这一降级状态。

### 10.4 并发与锁

| 锁/门 | 范围 | 语义 |
|---|---|---|
| 单实例锁 | 进程级 | 每数据目录一个 daemon（`--offline` 导入临时充当单写者） |
| writer 任务 | 所有写操作 | `mpsc` 串行 |
| 写锁（write lock） | 同步/备份/分享/合并/重建/恢复/vault wrap+meta 写 | 非阻塞获取，占用即 `E_BUSY`；备份导出/分享构建只在快照窗口（毫秒级）短暂持有，merge/rebuild/restore/import 写入期会长时间持有；`vault init/passwd/agent create/revoke` 取写锁，保证导出读取 `.vault` 期间无并发修改 |
| 维护门（maintenance gate） | 导入/合并/重建的写入期 | 阻止业务写；读继续用当前索引代际 |
| 监听暂停 | 恢复/合并/导入/同步窗口 | 事件缓冲，窗口结束复核 |
| 读并发 | 检索/读取 | `IndexReader` 无锁；代际切换由指针与 reader 生命周期保证 |

---

## 11. 测试与验收

### 11.1 分层

| 层 | 内容 |
|---|---|
| 单元 | frontmatter 往返、slug/路径矩阵、bigram 分词、查询构造、摘要、加密/AAD/wrap、manifest 解析、zip 校验、intent 状态机、能力清单一致性（`cargo test`） |
| 集成 | 真实 daemon + 临时数据目录 + 真实 notify；CLI 经真实 IPC；MCP HTTP/stdio 各一套 `rmcp` client；真实 git bare 仓库 |
| 故障注入 | kill -9（各 intent 状态）、磁盘满、Tantivy 索引/权威库损坏、对象缺失、审计不可写、ACL 异常、Windows 打开句柄下替换失败 |
| 模糊测试 | frontmatter、share/curation/journal、zip 路径、IPC/MCP 参数（`cargo fuzz`） |
| 双平台 | Windows 11 x64 与 WSL Ubuntu 22.04（ext4），各跑 `cargo test` + e2e |
| 静态检查 | `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo deny check`（许可证/漏洞/重复依赖） |
| 性能 | `cargo bench`（criterion）/`grain bench` 基线对比，允许小幅回退 |
| 路径兼容 | NFC/大小写/Windows 保留名与段尾点空格/长路径/emoji 文件名的 slug、冲突判定与跨平台矩阵；Windows↔Linux git 同步往返 |
| 协议一致性 | MCP 2026-07-28 stateless（无 initialize/session、每请求 `MCP-Protocol-Version`/`_meta`、旧客户端拒绝、`Mcp-Method`/`Mcp-Name`）、stdio NDJSON 与 stdout 纪律、stdio handler 版本收窄 |
| 尺寸与转义 | 8 MiB 正文（无控制字符）经 HTTP 与 IPC 完整往返；控制字符被拒绝；请求体超限 413/`E_INVALID`；分页在 50k 命中下的行为 |
| 查询构造边界 | 1 个 bigram 的 2 字 CJK、分隔符拆分后只剩 1 词、单字 CJK 都不构造单 term `PhraseQuery`（tantivy 会 panic） |
| 字节一致性 | Windows↔Linux git 同步往返后文件 LF/字节不变（`core.autocrlf`/`.gitattributes` 生效） |
| 崩溃/掉电 | kill -9 各 intent 状态；**掉电**下目录项/authority/WAL 组合（Linux 父目录 fsync、Windows 窗口、stale `-wal` 恢复）；审计末行半行 |
| 极限尺寸 | 8 MiB 正文经 HTTP 与 IPC 完整写读（含 JSON 转义膨胀）；请求体超限 413/`E_INVALID`；分页在 50k 命中下的行为 |
| 包格式 | 备份/分享 zip 的 Zip64 读取、2 GiB 分包、跨平台确定性字节一致、zip-slip/符号链接/大小写重复矩阵 |
| 安全性 | AAD 换路径/换 vault 必须失败；wrap/keyfile 篡改；agent key 吊销与限速；审计 fail-closed；`doctor --fix-acl` |
| 平台故障 | Windows 打开句柄下替换重试、目录 fsync 降级、inotify watch 上限降级、keyring 不可用降级 |
| 长稳态 | 24 h soak：监听/同步/维护任务/内存与段数回归，无泄漏与告警风暴 |

> **24 h soak 的 P0 处置（2026-12-06）**：该项**未实跑 / not measured**，按 §13 不属于 P0 退出标准，显式延期到 **P4 收尾**；`p0-final-closure` 不宣称已测，报告与证据索引保留 `deferred to P4` 标记与复跑入口。

### 11.2 验收清单

1. 并发启动只产生一个 daemon（含 RDP/服务等跨会话、崩溃残留 socket/锁文件场景）。
2. 索引写入失败后，合法写入不被监听还原；`indexStale` 可观察。
3. 部分索引失败不导致检索谎报"知识库没有"（带 `indexStale`）。
4. 外部修改 → 留证 + 还原；对象损坏 → 拒绝还原并降级。
5. 删除 → `trash restore` 可恢复；保留期后清理。
6. 零命中且检索完整（`no_results`）→ `E_NOT_FOUND` + "知识库没有" + 退出码 1；索引不完整/兜底未执行/被截断时按 reason 提示"可能漏检"，不得输出"知识库没有"（验收 21）。
7. vault 全链路：初始化/解锁/读写/改密/恢复码/换机恢复。
8. 备份导出 → 新目录导入 → 内容与权威一致。
9. 分享 create → pull → review → merge 全链路；默认只加不覆盖。
10. MCP HTTP 与 stdio 两种客户端工具结果一致；旧客户端在两种传输都被拒绝；HTTP 缺失 `MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name` 被拒；stdio handler 同样只声明 2026-07-28。
11. Windows ACL/长路径/非 ASCII 路径可用；`doctor --fix-acl` 可修复。
12. 双平台 `cargo test` + `cargo clippy -- -D warnings` 通过；Tantivy 在无 positions 时必须显式报错而不是静默 0 命中。
13. 分段 commit 后 `segments > maxSegments` 时维护任务能合并，查询结果不变。
14. 2 字 CJK（`连接`/`缓存`）走单 bigram `TermQuery` 命中且**不触发 PhraseQuery panic**；`kb_store` / `HTTP/2` 这类含分隔符的标识符查询命中预期集合（`PhraseQuery(parts)`）。
15. 改名后中缀检索命中新路径，旧路径不再命中（`notes_scan` 已同步）。
16. 备份 >2 GiB 时输出分包目录，导入按 `backup.json` 校验每卷并完整恢复；缺卷/坏卷 `E_IO` 零改动（测试用 `--part-max-bytes` 小值模拟，不真造 2 GiB）。
17. `--offline --curate` 能生成待梳理现场，`--offline --resume` 能完成导入（无需 daemon/MCP）。
18. `notes list`/`kb_list` 按 path 升序分页（默认 100、上限 1000），`total/limit/offset` 正确；索引 pending 时带 `indexStale=true`，索引不可用时按页回退权威对象仍能列出。
19. `kb_rename` 后 frontmatter `title/project/updated`、路径、对象、Tantivy doc、`notes_scan` 行一致；旧路径不再命中、新路径可命中；旧文件不残留。
20. 大小写/NFC 冲突矩阵：`Foo`/`foo`、NFC/NFD、Windows 保留名、段尾点/空格在 Windows 与 Linux 产生同一冲突判定，不出现跨平台同名异构文件。
21. 零命中诚实性：`no_results` 输出"知识库没有"；`index_stale`/`fallback_skipped`/`fallback_truncated` 必须提示检索不完整，不得输出"知识库没有"。
22. 审计轮转中途 kill -9 / 末行半行：重启后按编号顺序可读、链校验只报空洞（编号空洞/正常轮转的 chain-start 未验证不算损坏）、不丢已 fsync 行；末行半行被截断并只在 `daemon.log` 记录一条结构化 `audit.repair` 事件（`segment`/`truncatedBytes`/`reason=partial_tail`；完整 JSON 缺换行补换行保留、不算修复；不安全修复不修改数据且不产生成功事件）；密码读取在审计不可写（磁盘满/目录 fsync 失败/损坏）时 fail-closed（`E_IO`、无明文）；审计故障不改变全局 `ready`。
23. `share rotate-key` 后：当前版本可用新 key 解、旧版本仍可用 `retiredKeyIds` 中的旧 key 解；`clean`/`delete` 的 GC 不误删仍有历史引用的密钥；rotate 中断后按 keyId 恢复。
24. 8 MiB 合法正文（无控制字符）经 MCP HTTP 与 CLI IPC 完整写入/读回；含被禁止控制字符的正文被 `E_INVALID` 拒绝。
25. 权威库灾难恢复：保留 `notes/`+`secrets/`、移走 `authority/` 后启动，`index rebuild --accept-external` 重建权威与索引；**`secret_get` 可读**（secrets/*.md 已登记为对象），报告明确回收站/审计/分享历史不可恢复。
26. daemon 在首次启动/恢复重建场景（含 50k 索引丢失）按 `daemon.startTimeoutSeconds`（默认 120 s）等待就绪，超时给出可操作错误而不是误报"启动失败"。
27. P0 用 §5.6 的设计 schema 复测索引体积/建库/查询/命中数并校准 §9.1；原型 schema 的数字不得作为验收依据，同时记录 STORED 字段与多字段权重带来的差异（附录 C）。

---

## 12. 构建与发布

- 单一二进制 `grain`：CLI + daemon + stdio 代理（`grain daemon start` / `grain mcp stdio`）。
- 工具链：Rust stable（实测 1.100.1）；仓库根放 `rust-toolchain.toml` 固定版本；`cargo build --release --locked`。
- 目标：
  - Linux：`x86_64-unknown-linux-gnu`（默认）或 `x86_64-unknown-linux-musl`（静态，实测 8.64 MB）；
  - Windows：`x86_64-pc-windows-gnu`（实测 18.05 MB，strip 11.48 MB）或 MSVC；
  - 交叉编译需要 `rustup target add` + 对应链接器（mingw-w64 / musl-gcc）；生产仍建议各平台原生构建 + CI 冒烟（本次已交叉编出 `.exe` 并在 Windows 运行）。
- 发布构建开启 `lto = "thin"`、`codegen-units = 1`、`strip = "symbols"`；`panic` 保持默认 `unwind`（daemon 的恢复逻辑依赖 Drop/RAII 清理；`abort` 只用于 CLI 专用构建，需单独评估）。
- 版本注入：`build.rs` 读取 `GRAIN_VERSION` 或 `git describe`，写入 `version` 常量；`grain --version` 与 `/health.version` 同源。
- 发布物：`grain-<os>-<arch>.zip`（二进制 + 使用手册）。
- 无安装器、无自动更新；升级 = 替换二进制 + `grain daemon restart`。
- 版本不匹配：CLI 通过 `runtime.info`/`mcp.info` 读取 `protocolVersion`，不一致 → `E_UNSUPPORTED` 并提示重启。
- 构建耗时：冷构建 113 s（最小程序）/209 s（全部 bench）；增量 10–13 s（报告文字，无归档）；约 150–170 crates（原型记录 153，含可选 jieba 的 lock 172）。CI 需要缓存 `target/` 与 `~/.cargo`。

---

## 13. 里程碑

| 期 | 范围 | 退出标准 |
|---|---|---|
| **P0 本体** | platform/config/notes/authority（intent+trash）/index（Tantivy+meta）/search/watch/recovery/daemon（IPC+HTTP）/MCP（rmcp）/stdio 代理/CLI/doctor/drift/disk/回收站基础/`bench`（设计 schema 基准） | 双平台闭环：写入→检索→漂移还原；索引失败不误还原；达到 §9.1 设计目标；验收 1–6、10–15、18–21、24、26、27 |
| **P1 安全** | vault/audit/密文块/agent 凭据/`secret_*`/解锁限速/`kb_status` | 换机解锁、审计 fail-closed、双平台；验收 7、22 |
| **P2 数据保命** | sync/backup（含 curate/分包）/`backup import --offline`/`disk usage` 配额报告 | 双机同步、备份恢复、灾难重建；验收 8、16、17、25 |
| **P3 流通** | share 出站/入站/密钥/审查/合并（含 curated） | 全链路；验收 9、23 |
| **P4 收尾** | 性能调优、发布、文档、bench 基线锁定 | 验收全过；预算锁定 |

> P0 需额外验证：`rmcp` stdio/Streamable HTTP 的 e2e、Windows ACL/长路径/单实例、Tantivy 增量更新与 commit 延迟。

---

## 14. 风险与未决问题

| # | 风险 | 影响 | 对策 |
|---|---|---|---|
| R1 | 子串兜底在 50k 会截断（462–482 ms 全量） | 中缀查询不完整 | `auto` 默认只在 ≤15000 篇触发；50k 显式 `always`（600 ms）；结果带 `substringScan` |
| R2 | ASCII 前缀扩大召回；版本短语跨标点 | 少量误命中 | 候选上限 + BM25；严格版本文本按需后处理 |
| R3 | Tantivy 未开 positions 时短语查询报错（0.27 在 `weight()` 返回 `SchemaError`；建库不失败） | 查询失败/功能缺失 | schema 固定 `WithFreqsAndPositions`；重建前校验，查询层显式报错而不是静默 0 命中 |
| R4 | Tantivy 默认 merge 策略不合并少量段 | 查询变慢（0.070 vs 0.023 ms） | 维护任务按 `index.maxSegments` 显式 merge |
| R5 | Tantivy commit 延迟/read-your-writes 未实测（50k 小索引 commit 可能数 ms–数十 ms） | 写入延迟 | 单请求 commit + `reader.reload()`；P0 测 commit p95，必要时批处理 |
| R6 | Windows ACL/长路径/`ReplaceFileW` 封装 | 平台功能与安全 | `windows` crate + 双平台故障注入；`doctor --fix-acl` |
| R7 | `rmcp` 只支持 2026-07-28+（无 `initialize`/session，每请求协议元数据）；旧客户端需升级 | 客户端兼容 | 显式 `ServerHandler::supported_protocol_versions=[V_2026_07_28]`；旧客户端收到协议错误；P0 e2e 覆盖新旧客户端 |
| R8 | Rust 构建时长与依赖数（约 150–170 crates） | CI/迭代速度 | 缓存 `target/`；CI 分片；仅 release LTO |
| R9 | Tantivy 索引格式升级 | 升级需重建 | 索引是缓存，版本不符直接重建 |
| R10 | 真实语料词表远大于合成语料 | 延迟高于实测 | `grain bench` 用真实语料校准；预算按 §9.1 政策 |
| R11 | 兜底侧车使索引体积 +1× 语料 | 磁盘占用 | 可接受；后续可评估仅 ASCII 侧车/压缩 |
| R12 | 中文仍靠应用层 bigram，词级切分未采用 | 长词排序/精度潜力未用 | 已实测 jieba 会丢子串（`接池` 召回 0）、混合方案 +33.5 MiB/1.38×，V1 不引入；后续再评估（附录 C） |
| R13 | rusqlite bundled 需要 C 编译器 | 构建环境 | CI 预装 gcc/mingw；产物静态 |
| R14 | authority 用 `synchronous=NORMAL`，主机掉电可能丢最后事务 | 已提交写回退、索引/权威短暂不一致 | 不做静默修复；按 §10.3 从 `notes/`+`secrets/` 重建（接受回收站/审计历史丢失），并记录该降级 |
| R15 | Windows 大小写不敏感 + NFC/NFD 差异 | 跨平台 git 同步出现同名异构文件 | slug 冲突统一按 NFC+casefold 判定；导入/合并拒绝大小写/NFC 重复；验收 20 |
| R16 | AI 误删/覆盖且写操作无审计 | 误操作难追溯 | 回收站 + intent 日志；写审计列为后续增强（当前只审计明文读取） |
| R17 | Linux inotify watch 上限或事件丢失 | 漂移检测漏事件 | 捕获 `MaxFilesWatch`/ENOSPC 后降级 PollWatcher/定时快扫，并定期对账；不静默丢事件 |
| R18 | 列表元数据依赖索引 | 索引不可用时列表慢/不完整 | 索引不可用时按页回退权威对象；`indexStale=true` 显式标注；50k 分页前列取需 P0 实测 |
| R19 | keyring 在 WSL/headless Linux 通常不可用 | 重启后需重新解锁 | 探针 + 降级进程内会话；`vault status` 如实报告；不落明文密钥 |
| R20 | 8 MiB 正文的 JSON 转义膨胀 | 请求体/行上限不足会静默拒绝最大正文 | 正文拒绝控制字符使最坏约 2×；MCP 默认 20 MiB、IPC 行上限 32 MiB，并加 8 MiB 往返验收（验收 24） |
| R21 | 掉电时目录项/authority 最后事务可能丢 | 已返回成功的写可能丢（尤其 Windows 无目录 fsync） | Linux rename 后 fsync 父目录；Windows 明确掉电窗口；按 §6.13/§10.3 从文件重建，写入成功语义在线程崩溃下保证、掉电下不承诺 |
| R22 | 替换 SQLite 库时残留旧 `-wal`/`-shm` | 静默回滚成旧内容且 `integrity_check` 仍 ok | §5.4 固定替换流程（checkpoint→删旧 WAL/SHM→rename→校验行数）；P0 加“残留 WAL + rename”用例 |
| R23 | git 全局 `core.autocrlf`/EOL 配置破坏 LF 契约 | Windows 同步后字节不一致、漂移循环 | 每次调用 `-c core.autocrlf=false -c core.eol=lf -c core.safecrlf=false` + 根 `.gitattributes`；验收 20/新字节一致性用例 |
| R24 | 查询构造漏检单 term `PhraseQuery` | tantivy `assert!(terms.len()>1)` panic，服务崩溃 | 统一查询构造器强制“PhraseQuery 前 term 数 ≥2，=1 降 TermQuery”；验收 14 覆盖 2 字 CJK/单词拆分 |

**未决问题**：外部依赖版本与主要 API 已核对（2026-12-05，附录 C），无外部事实阻塞项。剩余待定（均为 P0 实测项，不改变设计方向）：Tantivy 增量 commit 延迟与并发（R5）、`rmcp` stdio/Streamable HTTP 端到端会话（含旧客户端拒绝、强制请求头、stateless 元数据）、Windows ACL/长路径/打开句柄替换/跨会话锁封装、daemon 内 argon2 峰值 RSS、git 进程树超时与身份注入、zip 确定性与 Zip64 读取、5 万篇列表分页性能、**设计 schema 性能/体积复测（验收 27）**。

---

## 附录 A：设置项

| 键 | 类型/范围 | 默认 | 说明 |
|---|---|---|---|
| `sync.backend` | `none\|git` | `none` | 同步后端 |
| `sync.auto` | bool | `true` | 周期同步开关 |
| `sync.intervalMinutes` | 1–10080 | `180` | 周期分钟 |
| `sync.quietSeconds` | 1–3600 | `60` | 写后静默提交 |
| `sync.pullOnStart` | bool | `true` | 启动拉取 |
| `sync.opTimeoutSeconds` | 1–3600 | `300` | 单个 git 操作超时（杀进程树） |
| `daemon.port` | 1–65535 | `47821` | HTTP 端口 |
| `daemon.startTimeoutSeconds` | 1–600 | `120` | `daemon start/ensure` 与 stdio 代理等待 `ready` 的上限（恢复/首次重建会耗时更久；正常启动仍应远低于此） |
| `daemon.logMaxBytes` | 64 KiB–1 GiB | `10 MiB` | 日志轮转阈值 |
| `daemon.logKeepFiles` | 1–20 | `5` | 日志保留份数 |
| `mcp.bodyMaxBytes` | 16 MiB–64 MiB | `20 MiB` | MCP 请求体上限（容纳 8 MiB 正文最坏 2× 转义 + 字段/信封余量） |
| `ipc.mode` | `auto\|socket\|http` | `auto` | 本机 IPC 通道选择 |
| `audit.maxBytes` | 1 MiB–1 GiB | `16 MiB` | 审计轮转阈值 |
| `audit.keepFiles` | 1–20 | `5` | 审计保留份数 |
| `trash.keepDays` | 0–3650 | `30` | 回收站保留天数（0=不保留） |
| `trash.maxBytes` | 0–100 GiB | `1 GiB` | 回收站容量上限 |
| `drift.keepDays` | 0–3650 | `30` | 漂移留证保留天数 |
| `drift.maxBytes` | 0–100 GiB | `512 MiB` | 漂移留证容量上限 |
| `storage.minFreeBytes` | 0–1 TiB | `256 MiB` | 写入前最小剩余空间 |
| `storage.objectGcDays` | 0–3650 | `7` | 无引用对象保留宽限期 |
| `storage.zstdObjects` | bool | `false` | 对象是否 zstd 压缩 |
| `backup.partMaxBytes` | 1 MiB–64 GiB | `2 GiB` | 单包/单卷上限；超过则分包目录 |
| `backup.maxBytes` | 1 MiB–1 TiB | `128 GiB` | 一次备份总字节上限 |
| `backup.maxParts` | 1–1024 | `64` | 分包卷数上限 |
| `watch.debounceMs` | 50–10000 | `800` | 监听防抖窗口 |
| `watch.maxPendingPaths` | 100–100000 | `10000` | 防抖队列上限，超出转范围对账 |
| `watch.pollFallbackSeconds` | 5–3600 | `30` | inotify watch 超限/事件丢失时的定时快扫间隔（§6.3） |
| `index.commitDocs` | 1–100000 | `1000` | 批量写入每多少篇 commit |
| `index.commitIntervalMs` | 10–60000 | `1000` | 批量写入最长多久 commit |
| `index.maxSegments` | 1–64 | `8` | 超过则维护任务合并段 |
| `search.substringFallback` | `auto\|always\|never` | `auto` | 子串兜底：`auto` 仅在 `≤ autoMaxDocs` 且命中不足/含 emoji 时触发（`_ - . / :` 不触发）；`always` 忽略规模；`never` 关闭全部兜底（含单字 CJK） |
| `search.substringBudgetMs` | 10–2000 | `150` | `auto` 模式单次兜底预算（2k p50 7.7 ms、10k 85 ms）；50k 需改用 `always`（600 ms）才完整 |
| `search.substringAlwaysBudgetMs` | 10–5000 | `600` | `always` 模式预算（50k 实测全量 462–482 ms） |
| `search.substringAutoMaxDocs` | 0–1000000 | `15000` | `auto` 启用的最大文档数（10k 85 ms 外推，15k≈127 ms 仍在 150 ms 内）；超过时 auto 不触发（0=永不自动触发） |
| `search.substringMinHitsRatio` | 0–1 | `0.5` | `auto` 的命中数阈值：低于 `limit×ratio` 才兜底（另见 emoji/符号触发条件） |
| `search.nfkc` | bool | `true` | 检索文本 NFKC 归一化（全角/兼容字符折叠）；**改后需 `index rebuild`** |
| `search.asciiIdentifierSplit` | bool | `true` | ASCII 标识符拆分（camelCase / snake_case 等）；**改后需 `index rebuild`** |
| `search.maxQueryTerms` | 1–256 | `64` | 单次查询最大 token 数（CJK bigram 数≈字数−1，64 约等于 65 字中文） |
| `review.titleSimilarity` | 0–1 | `0.85` | 标题 token Jaccard 阈值 |
| `review.topicOverlap` | 0–1 | `0.5` | 主题 Jaccard 阈值 |
| `vault.sessionTtlSeconds` | 60–86400 | `600` | 解锁会话 TTL |
| `vault.persistSession` | bool | `false` | 持久解锁会话 |
| `vault.unlockMaxAttempts` | 1–20 | `5` | 连续失败上限 |
| `vault.unlockLockSeconds` | 1–3600 | `60` | 失败退避秒数 |
| `vault.agentMaxFailures` | 1–100 | `5` | agent 凭据失败上限（按 label） |
| `vault.agentLockSeconds` | 1–3600 | `60` | agent 失败退避秒数 |

- 未知键保留不报错并原样写回；已知键非法值 → `E_INVALID` 并指出字段路径。
- 零值语义：`storage.minFreeBytes=0` 不检查剩余空间；`storage.objectGcDays=0` 无宽限期（无引用即可 GC）；`trash.maxBytes=0` / `drift.maxBytes=0` 只按 `keepDays` 淘汰、不按容量淘汰；`trash.keepDays=0` 表示删除即清理（不保留）。
- `settings.json` 是唯一配置来源；`daemon.json` 只是状态记录。

## 附录 B：术语

| 术语 | 含义 |
|---|---|
| daemon | 常驻服务进程，唯一持有数据状态 |
| 权威（authority） | `authority.db` + 对象存储，记录"哪份字节是权威的" |
| 对象（object） | 内容寻址的原始字节块，按 sha256 存放 |
| 意图（intent） | 一次写操作的事务记录，用于崩溃恢复 |
| 代际（generation） | 检索索引的一个版本目录，用 `current` 指针切换 |
| 段（segment） | Tantivy 索引内不可变的分段；查询需合并多段结果 |
| block-WAND | Tantivy/Lucene 的 top-k 剪枝：用 impact 上界跳过不可能进入前 k 的文档 |
| 漂移（drift） | 已登记文件被外部修改/删除/改名 |
| 留证 | 漂移还原前把外部版本保存到 `drift/<ts>/` 的行为/结果 |
| 回收站（trash） | 删除/覆盖前的旧版本保留区 |
| 暂存区（staging） | 入站分享快照的隔离区，不索引、不检索 |
| 快照密钥 | 分享快照独立的 32 B 密钥，与主 DEK 无关 |
| 维护门（maintenance gate） | 导入/合并/重建写入期阻止业务写的开关 |
| 写锁（write lock） | 串行化长写操作的进程内互斥 |
| 子串兜底 | 主检索命中不足或查询含符号时在 `notes_scan` 上做有界字面量子串扫描 |
| 归一化 | 写入/查询共用的文本预处理流水线（NFKC、CJK bigram、ASCII 标识符拆分，见 §5.6.1） |
| 条目 | 密码库中的一条记录（`secrets/<slug>.md`） |
| 包条目（package entry） | 备份/分享包内的文件项（`files[]` / zip 条目），不是密码库条目 |
| 查询片段（query segment） | §6.4 中按空白切分出的查询单元，不是 Tantivy 段（§5.6 的 segment） |
| CLI 热态 | 进程启动后的一次完整命令调用耗时 |

## 附录 C：技术验证记录

**证据等级**：✅ 有归档产物可复核（`results/*.json`、`Cargo.lock`、日志）；📄 只有研究报告文字（归档产物已删/缺失）；🧮 从实测推算/外推；❌ 未验证。外部依赖版本/API 另于 2026-12-05 用 crates.io / docs.rs / 官方规范核对（下表"外部核对"行）。

环境：Windows 11 x64、WSL2 Ubuntu 22.04；Rust 1.100.1（releases.rs 证实为当前 stable；原型环境的 rustc 版本无归档采集产物）；Tantivy 0.27.0（`Cargo.lock` ✅）；rmcp 3.12.1（`Cargo.lock` ✅）；SQLite 由 rusqlite 计划使用（Tantivy spike 未使用 SQLite）；keyring 4.2.0 / notify 9.0.0 / zip 9.9.0（crates.io 2026-12-05 核对版本存在，本项目未运行）。

> **2026-12-05 更新**：C-0（设计 schema P0 bench）、C-11（rmcp 端到端）、C-16⑤ 的缺口已由 P0 前置验证补测（设计 schema 50k 基准、rmcp HTTP+stdio 33/33），结果见 [preflight-report.md](preflight-report.md) 与 `../preflight/results/`；本表其余行仍为设计期状态。

| # | 验证项 | 结果 | 等级/备注 |
|---|---|---|---|
| C-0 | **原型 schema ↔ 设计 schema 差异** | 原型：`content`(单个 TEXT，positions) + `path`/`id` STORED；设计：`title`/`keywords`/`body` 三个 positions 字段 + `path/project/tags/title_display/keywords_display/created/updated/type` STORED + tags 多值 + 字段权重 | **关键**：§3.2/§9.1 的 Tantivy 体积/延迟/建库/命中数**不是设计 schema 的实测**；设计 schema 的 P0 bench 未做（❌，验收 27） |
| C-1 | Tantivy 查询（50k 同语料，原型 schema） | 高频 0.024/0.027 ms、CJK 短语 0.157/0.151、混合 0.006、标识符 0.002（p50）；p95 0.027/0.041/0.164/0.243/0.008/0.002；6/6 命中数与 FTS5、Bleve 一致 | ✅ results/*.json；仅代表原型 schema |
| C-2 | Tantivy 建库/体积（原型 schema） | 50,143 篇 2.31 s（预处理 1.51 s，占 65%）；索引 10.93 MB（0.358× 原始语料，1 段）；freqs-only 5.72 MB=0.217× 字段字节（26.38 MB）/0.188× 原始语料（**分母与 0.358× 不同，不可直接比较**） | ✅ results/*.json；freqs-only 口径已注明 |
| C-3 | Tantivy 内存（原型 schema） | 空索引 4.59 MiB；50k 稳态 4.66 MiB；查询后 6.50 MiB；建库峰值 38.3 MiB | ✅ results/*.json |
| C-4 | Tantivy 段/合并 | 6 段（每 10k commit）查询 0.070 ms；显式 merge 6→1 约 295 ms、索引 −5.1%、查询 0.023 ms；默认 merge 不触发（`min_num_segments=8`，删除比例阈值默认 1.0） | ✅ results/*.json + 源码核对 |
| C-5 | Tantivy 二进制/交叉编译 | Linux 8.86 MB（strip 6.32）；Windows GNU 18.05 MB（strip 11.48），`.exe` 在 Windows 跑通；musl 8.64 MB | 📄 仅报告文字，`target/` 已删；`.exe` 冒烟无日志归档 |
| C-6 | Tantivy 构建 | 冷构建 112.8 s（最小）/208.8 s（全部）；153 crates（4 直接）；增量 10–13 s | 冷构建部分构建日志，其余 📄；**增量 ❌ 无归档**；现存 `Cargo.lock` 172 个 package（含可选 jieba），crates 数按 150–170 记 |
| C-7 | 中文分词评估（未纳入 V1） | 纯 jieba：索引 7.58 MB，但 `接池` 召回 0.000（780 篇全丢）；jieba+bigram：15.04 MB、4–6 字 p50 0.26–0.62 ms（2 字 0.130、中缀 0.006）、召回 1.000、词典 +33.5 MiB；V1 采用纯 bigram：10.93 MB、0.157 ms、召回 1.000 | ✅ results/*.json；**词级相关性/NDCG 未评测、收益未量化**（❌），故措辞为"V1 不引入"而非"确定不值得" |
| C-8 | Tantivy Count | 5 万文档/1 段：无删除 0.0004 ms（`doc_freq`）→ 一条 `delete_term`+commit 后 0.0424 ms（扫描匹配集，116×）；Boolean/Phrase 恒扫描（CJK 短语约 0.146–0.149 ms） | 📄 `rust-api-check/REVIEW` 文字 + 可复跑 `count_fastpath`，无 results 归档；P0 可复跑后升级为 ✅ |
| C-9 | 对照 FTS5 | 高频 103.1 ms、CJK 13.4、混合 1.1、标识符 1.6；索引 66.6 MB（含 raw）；6.6 ms 为 "count 探针 + rowid DESC" 路由，非内容 recency | ✅ results/*.json；已修正文档口径 |
| C-10 | 对照 Bleve | 高频 3.87 ms、CJK 2.47、混合 0.15、标识符 0.06；索引 50.6/85.5 MB；+19.9 MB 二进制、27 个依赖 require 行 | ✅ results/*.json + go.mod |
| C-11 | rmcp | 3.12.1 官方；`transport-io` 与 `transport-streamable-http-server`（`legacy_session_mode`/`json_response`/`max_request_body_bytes`/`allowed_hosts`）编译通过；`supported_protocol_versions`/`stateless_protocol_metadata_required` 经官方 docs.rs 与 crate 源码核对存在 | 编译级 ✅（`rmcp-check`）；后两项**仓库内未编译验证**（❌）；**端到端 MCP 会话未做**（❌） |
| C-12 | MCP 2026-07-28 规范 | 该版本真实存在：移除协议级 session/`Mcp-Session-Id`、移除 `initialize`、改为每请求 `_meta` 携带版本/能力（SEP-2567/SEP-2575）；stateless Streamable HTTP 的 GET/DELETE 为 405 | ✅ 官方规范仓库核对（2026-12-05） |
| C-13 | Windows 平台事实 | AF_UNIX 可用且 socket 文件可设 ACL；`ReplaceFileW` 遇无 `FILE_SHARE_DELETE` 句柄返回 `ERROR_SHARING_VIOLATION`；`\\?\` 禁正斜杠/`.`/`..`；目录 fsync 无文档化保证（实测可能 `ERROR_ACCESS_DENIED` 或成功） | 📄 官方文档 + 本机一次性实验（未归档；`ERROR_SHARING_VIOLATION`/socket ACL/`GENERIC_WRITE` 目录 Flush 未见一手文档逐条列出，属于实验/推断）；P0 #3 归档复测后升级 |
| C-14 | keyring 可用性 | Windows 可用；WSL2/headless Linux 默认没有 Secret Service default collection，crate 返回错误而非自动降级 | ✅ 官方文档/issue + 本机实测；Grain 必须自行降级（§6.6） |
| C-15 | 外部版本核对（2026-12-05） | Rust stable 1.100.1；tantivy 0.27.0；rmcp 3.12.1；keyring 4.2.0；notify 9.0.0；zip 9.9.0；axum 0.8.9；rusqlite 0.43.0；其余版本线均存在 | ✅ crates.io / docs.rs / releases.rs |
| C-16 | **未验证清单（P0 必须补）** | ① 设计 schema 的体积/重建/查询/store 字段成本/跨字段短语与字段权重；② Tantivy 增量 commit 延迟、并发、崩溃；③ 真实 50k 词表性能；④ rusqlite 与 Tantivy 组合；⑤ rmcp stdio/HTTP e2e（含版本收窄、stdio handler、stateless 元数据、旧客户端拒绝、`MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name`）；⑥ Windows ACL/长路径/打开句柄替换/跨会话文件锁封装；⑦ Tantivy 索引格式升级；⑧ Rust daemon 内 argon2 峰值 RSS（Go 原型数据不可直接搬）；⑨ git 进程树（assign 前 fork 竞态）/输出上限/身份注入/autocrlf；⑩ zip 2 GiB 分包与 Zip64 读取；⑪ 单字 CJK/emoji 兜底端到端召回；⑫ warmers/首查（原型 9.54 ms）；⑬ Windows 上的性能；⑭ 中文分词人工相关性；⑮ AF_UNIX 长路径/残留 socket；⑯ 5 万篇列表分页性能；⑰ lindera 未实跑；⑱ 全驻留内存、SQLite 两阶段查询变体；⑲ 掉电下目录项持久性（Linux fsync 父目录）/Windows 掉电窗口；⑳ stale `-wal`/`-shm` + rename 静默回滚；㉑ 查询构造最小词数（2 字 CJK 走 TermQuery，PhraseQuery 不得单 term） | ❌ 均为已知未验证项；不得在 P0 验收前当作已达成 |
| C-17 | 查询构造边界（2 字 CJK） | tantivy 0.27 `PhraseQuery::new` 对 `terms.len() <= 1` 直接 `assert!` panic（源码核对）；2 字 CJK 只有 1 个 bigram，必须走 `TermQuery`；分隔符拆分后只剩 1 词同理 | ✅ 外部源码核对；§6.4/§5.6.1 已修正；验收 14 覆盖 |

## 附录 D：设计决策记录（ADR）

| # | 决策 | 理由 | 替代方案与代价 |
|---|---|---|---|
| ADR-1 | 权威与检索索引物理分离 | 索引可重建，权威不能丢；索引失败不得污染事实 | 把权威放索引：索引丢失即权威丢失（否决） |
| ADR-2 | 写入使用意图日志 | 崩溃/索引失败可前滚回滚，监听无法误判 | 只写 dirty 标记：失败窗口会被当外部改动（否决） |
| ADR-3 | 删除/覆盖进回收站 | AI 全权写入下，误删必须有撤销路径 | 只依赖 git/备份：默认都未开启（否决） |
| ADR-4 | 整体实现语言选 Rust + Tantivy | 同语料查询 0.024–0.157 ms、索引 0.358×、单二进制 8.86 MB；Rust 无 GC（**数字来自原型 schema，设计 schema 需复测**） | Go+Bleve：3.87 ms/21 MB/索引 1.66–2.8×，落后 15–161×；Go+FTS5：103 ms（否决） |
| ADR-5 | Tantivy 只做倒排/打分/positions，预处理在应用层 | Tantivy 不自带中文分词；default 整段中文 1 token；Ngram 切碎英文 | 直接用 default：中文召回崩；用 Ngram：英文崩（jieba 评估见附录 C） |
| ADR-6 | 检索用 CJK bigram + 短语查询 | 体积/速度/召回平衡；实测中文召回 1.000、4/6 字精度 1.000（原型 schema） | trigram：体积大；jieba：丢子串/词典内存（V1 否决，见附录 C） |
| ADR-7 | 子串兜底用索引内扫描侧车 `notes_scan` | 对象文件扫描 2143 篇 195–201 ms/recall 0.85–0.94；侧车 7.4–8.0 ms/1.000 | 对象扫描：不可用（否决）；常驻 trigram：体积大（否决） |
| ADR-8 | MCP 用官方 `rmcp`，2026-07-28 起 stateless | 官方 SDK 同时覆盖 stdio 与 Streamable HTTP；无 session 泄漏 | 自研 HTTP 层：工作量大；stateful 默认：session 管理复杂 |
| ADR-9 | stdio 用薄代理而非内嵌 core | 单写者；HTTP 与 stdio 共享同一状态 | 内嵌 core：双写者、锁冲突（否决） |
| ADR-10 | 本机 CLI 走 OS 身份 IPC | 避免共享 token 成为唯一本机凭据 | 仅 HTTP+token：Linux 上可更安全地做（回退保留） |
| ADR-11 | 单二进制包含 CLI/daemon/代理 | 版本一致、分发简单 | 多二进制：版本错配与分发成本（否决） |
| ADR-12 | 索引代际目录 + 指针切换 | 规避 Windows 目录替换与 reader 占用；旧代际可并读 | 原地替换：Windows 打开句柄失败（否决） |
| ADR-13 | SQLite 只存权威/元数据/扫描文本，不存正文副本 | 正文在对象存储；索引可重建 | 把正文放 SQLite：重复存储、体积大（否决） |
| ADR-14 | V1 不引入 jieba 词典（实测后决定） | 纯 jieba 丢子串（`接池` 0.000）；混合方案 +33.5 MiB、索引 1.38×；bigram 召回 1.000 | 引入 jieba：词级排序更好但成本高（后续再评估） |
| ADR-15 | 构建发布用各平台原生 CI + 交叉编译辅助 | Windows GNU/musl 交叉已验证，但生产需目标平台冒烟 | 只靠单机交叉：链接器/依赖 build script 风险（否决为唯一方式） |
| ADR-16 | 只服务 MCP 2026-07-28（stateless，无 `initialize`/session） | 单用户本机 daemon 无需 session；stateless 无会话泄漏与清理；rmcp 官方支持 | 同时兼容旧协议：需 `legacy_session_mode=true` + session 数/TTL/清理，复杂度高且无必要 |
| ADR-17 | 列表元数据放 Tantivy STORED（新增 `created`/`updated`/`type`）并分页 | 避免 50k 篇逐文件解析 frontmatter；列表与检索同源，索引 pending 可显式标注；索引不可用时按页回退对象 | 把全文/元数据放 SQLite：重复存储（ADR-13 否决）；逐文件扫描：50k 列表不可接受 |
| ADR-18 | 分享默认不含 secrets，仅 `--with-secrets` 时导出 | 避免误把全部密码随笔记分享；显式选择降低事故面 | 默认全量 secrets：一次失误即泄露全部凭据（否决） |
| ADR-19 | 权威库灾难重建复用 `index rebuild --accept-external`，不新增恢复命令 | 该命令已定义"把磁盘字节收编为权威"的语义；空权威库下等价于全量重建；减少命令面 | 新增 `authority rebuild`：多一条命令树与迁移路径，收益重复 |

## 附录 E：修订记录（v2.0 → v2.1，2026-12-05）

本次是不改变产品范围的设计评审修订，重点：可落地性、契约一致性与证据口径。主要变更：

**证据与口径**
- §3.2 增加"原型 schema ≠ 设计 schema"口径警告；§9.1 标明 RSS/体积/重建数字的证据等级与 P0 复测要求；附录 C 重写为分级证据表（✅ 有归档 / 📄 仅报告文字 / 🧮 推算 / ❌ 未验证），补全未验证清单，修正 freqs-only 分母、FTS5"recency 路由"误述、rmcp 未验证项、二进制/增量构建无归档等。
- 修正 Windows 目录 fsync 错误码、notify watch 上限归因（`max_user_watches`/`MaxFilesWatch`）、`block_wand` 措辞、Tantivy positions 报错时机（查询期而非建库期）、`PhrasePrefixQuery` 单 term 未文档化行为、keyring 4.1+ 与 WSL 不可用。
- 补 argon2 峰值 RSS（单次约 +65 MiB、连续约 137 MiB）与全局单飞；wrap KDF 参数上限校验；钥匙串缓存值含 `vaultId`。

**契约与一致性**
- 权威库：`intents.written_by` 列、`files` 收录范围（`notes/**/*.md` + `secrets/*.md`，排除 `.vault/` 与非 `.md`）、事务边界（权威变更与 intent 状态同事务）、trash 幂等、`external_delete` 原因、SQLite 禁止在线复制/重命名。
- 写入/读取：读取统一以权威对象为源；`kb_rename` 重写 frontmatter 并产生新对象（修正"对象复用同一 sha256"）；`kb_update` 更新 `updated`；删除/改名/恢复的 intent 状态点与幂等补完；failed intent 日志化。
- 列表：新增 Tantivy `created`/`updated`/`type` STORED 字段、`path` 升序分页（`limit`/`offset`/`total`/`indexStale`）、索引不可用时按页回退对象；`notes list --tags` 改为任一命中。
- 路径：slug 冲突统一按 NFC+casefold；`project`/`tags` 写入时 NFKC+小写；title 与路径不强制恒等；长路径 `\\?\` 语义。
- 搜索：零命中 reason 分级（`no_results`/`index_stale`/`fallback_skipped`/`fallback_truncated`）与诚实文案；`totalHits` 不含兜底；单字 CJK/emoji 兜底标注未实测。
- 请求尺寸：单篇 8 MiB ↔ MCP 20 MiB / IPC 32 MiB 的 JSON 转义余量。
- 分享：默认不含 secrets（`--with-secrets`）、`retiredKeyIds` 防 `rotate-key` 误 GC、key import 校验、file 快照不可 `merge`、出站现场恢复步骤、确定性 zip 与 Zip64 读取。
- 恢复：`recovery.run` 增加分享出站现场步骤；`--accept-external` 定义缺失路径处理与权威灾难重建路径（§10.3/ADR-19）。
- 运维：`daemon.startTimeoutSeconds`、`sync.opTimeoutSeconds`、`watch.pollFallbackSeconds`、`mcp.bodyMaxBytes` 默认调整；退出时 writer 排水；审计轮转顺序与崩溃容忍；git 固定身份/非交互/进程树/输出上限；AF_UNIX 残留 socket 与长路径限制。
- MCP/rmcp：明确 `ServerHandler::supported_protocol_versions`、`stateless_protocol_metadata_required`、`legacy_session_mode`/`json_response` 默认值、HTTP 头要求（`MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name`）、GET/DELETE 405、2026-07-28 无 `initialize`/session。
- 测试/里程碑：验收新增 18–27 并映射到 P0–P4（27 归 P0，bench 在 P0 范围）；风险新增 R14–R24；ADR 新增 16–19。

**二轮终审修正（2026-12-05，评审反馈后）**
- 检索：**2 字 CJK 只有 1 个 bigram，禁止构造单 term `PhraseQuery`（会 panic），改走 `TermQuery`**；分隔符拆分后只剩 1 词同理；验收 14 覆盖。
- 掉电与存储：补“Linux rename 后 fsync 父目录、Windows 掉电窗口”的统一原子写规则（§5.11/§10.1）；SQLite 替换固定为 checkpoint→删旧 `-wal`/`-shm`→rename→校验行数（§5.4）；灾难重建明确扫描范围含 `secrets/*.md`（§6.5/§10.3，验收 25）。
- 同步：git 显式 `core.autocrlf=false`/`core.eol=lf`/`safecrlf`/`quotepath` + 根 `.gitattributes`，并把“不读全局配置”修正为“不依赖全局身份配置”；补 Job Object 的 `CREATE_SUSPENDED` 杀树竞态（§6.7）。
- 预算：`index/语料` 目标从 1.5× 调整为 2.0×（8 个 STORED 字段下 1.5× 算不平），校准政策改为“设计目标先行、基线只能证明目标可达、不得自动抬高”（§9.1）。
- 尺寸：正文拒绝控制字符（JSON 转义最坏从 6× 降到约 2×），16/32 MiB 限额才成立（§5.2/§7.3/§8.6，验收 24）。
- 启动：`daemon.startTimeoutSeconds` 默认 30→120 s，覆盖 50k 重建/恢复（§4.6/附录 A，验收 26）。
- 分享/备份：导出与分享构建只短暂持写锁做快照，随后流式读不可变对象，不再长时间冻结业务写（§6.8/§6.9/§10.4）。
- 单实例：Windows 改用 `daemon.lock` 上的 OS 独占文件锁作为权威互斥，命名 mutex 仅快速提示（§4.4，验收 1 跨会话）。
- 审计：启动截断末行半行并记录 `audit.repair`（§5.7，验收 22）；MCP stdio handler 同样收窄协议版本（§6.14，验收 10）。
- 契约细节：`staging_read` 支持 offset/length 分页读取大文件（§6.10/§7.2）；`import-file` 快照粒度与 `--group` 语义（§6.10）；分享出站恢复用 version+keyId 判定（§6.13）；未知 frontmatter 字段“保留值/顺序但不保证原文格式”（§5.2/§5.12）；`block_wand` 表述改为 Boolean sum 组合下使用（§3.2/§9.4）。

**一致性终审修正（第三轮，2026-12-05）**
- 备份：导出快照同时覆盖 `secrets/.vault/**`（不在 `files` 表，同窗口按磁盘读并校验）；GC 引用集合加入导出/分享临时快照（§6.8/§5.5，P0-12）。
- 恢复：`rename/authority_committed` 不再假设旧 doc/`notes_scan` 已删，改为按旧 path 删、按 target 插（§6.13，P1-22）。
- vault：agent 材料增加 `fingerprint=sha256(授权码)`，`vault agent list` 无需解锁即可展示（§5.13，P1-23）。
- 暂存：生命周期与 `.keep-staging` 对齐（§5.10，P1-24）；`kb_search` 工具行同步 reason 分级（§7.2，P1-25）。
- 限额：`backup.partMaxBytes >4 GiB` 时必须显式 Zip64（§6.8，P1-26）；`mcp.bodyMaxBytes` 默认 20 MiB（范围 16–64 MiB），覆盖 8 MiB 正文最坏 2× 转义 + 信封（§7.3/§8.6，P1-27）。
- 细节：列表元数据字段名（`title_display`/`keywords_display` 映射）、`corrupt` 时检索 `E_IO`、摘要总长 ≤200、RSS 中 50 MB writer 为 arena 上限、`--out` 外部目录、MCP 恢复步骤编号第 5 步、CLI 列表默认分页、`backup.import` 返回 `curationPath`、验收 27 归 P0、未决问题补设计 schema 复测、风险 R14–R24、trash.reason/written_by 写入点、`clean` 四来源、单实例选型、`.gitattributes` 布局、stdio 版本收窄、术语“包条目/查询片段”。


**未改变**：产品定位、非目标、V1 范围、数据目录布局、核心状态机与安全边界。
