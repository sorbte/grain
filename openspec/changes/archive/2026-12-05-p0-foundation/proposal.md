# Proposal

## Why

Grain 的设计（`docs/architecture.md` v2.1）与 P0 前置 Go/No-Go 已完成：设计 schema 的 50k 基准通过（Tantivy 索引 0.4234×、建库 3.575 s、最慢查询 p95 1.348 ms），rmcp HTTP+stdio e2e 33/33 通过（`docs/preflight-report.md`）。现在缺少的是 P0 本体：一个可在 Windows 11 x64 与 Linux x64 上跑通“写入 → 检索 → 漂移还原”的双平台闭环，并用真实验证结果校准 §9.1 的预算。

本 change 是 P0 里程碑的**一次性拆分与规划**，不包含实现；它把 P0 拆成可独立验收的能力域（notes/索引/监听/daemon/MCP/CLI/恢复），明确每项的契约、边界和验收映射，供用户评审后再进入 apply。

## What Changes

- 新建 Rust workspace 与单一 `grain` 二进制：`grain-core`、`grain-server`、`grain-cli`、`grain-bench`（按 `docs/architecture.md` §4.2 的依赖方向）。
- 实现 Markdown 笔记存储与权威层：frontmatter 契约、路径/slug、authority.db、内容对象、intent、回收站、原子写与读取语义。
- 实现 Tantivy 设计 schema 索引：代际目录、重建、增量补索引、查询/摘要/子串兜底、列表分页、`grain bench` 设计 schema 基线。
- 实现 daemon 运行时：配置/数据目录、单实例、启动/退出顺序、本机 IPC + HTTP `/health`/`/mcp`、token、维护门与写锁。
- 实现 notify 监听、漂移检测/留证/还原、索引 pending/unindexed 健康状态与对账。
- 实现唯一 `recovery.run` 状态机（P0 范围：intents、监听/漂移、索引修复；P2 的备份/分享现场只保留扩展点，不实现）。
- 实现 MCP 2026-07-28 stateless 的 HTTP 与 stdio：P0 只暴露 `kb_*` 工具（search/get/list/store/update/delete/rename/man），`secret_*`、`staging_*`、`kb_status` 留到 P1/P3。
- 实现 P0 CLI 子集：`notes`/`index`/`doctor`/`settings`/`daemon`/`mcp`/`drift`/`trash`/`disk`/`skill`/`bench`；统一 JSON/退出码/错误码契约。
- 双平台适配与验证：Windows ACL/长路径/独占锁/AF_UNIX 或回退、Linux ext4/IPC/inotify；为 P0 验收 1–6、10–15、18–21、24、26、27 建立测试与证据。
- 不在本次实现：vault/密码条目/audit（P1）、sync/backup（P2）、share（P3）、发布打包（P4）、GUI/macOS/云/向量检索/MCP SSE/旧协议兼容。

## Capabilities

### New Capabilities

- `note-store`: Markdown 笔记与权威层的行为契约——frontmatter/路径/slug、authority.db/对象/intent/trash、写入/读取/改名/删除/回收站的可观察语义。
- `search-index`: Tantivy 设计 schema 索引与检索契约——代际构建/重建/增量、CJK bigram 与标识符查询、摘要/兜底/零命中文案、列表分页、bench 基线。
- `watch-drift`: 文件监听与漂移契约——notify 递归/防抖、外部改动留证与还原、未登记/缺失/损坏、索引 pending/unindexed 与对账。
- `local-daemon`: 本地运行时契约——配置/数据目录、单实例、启动/退出、IPC/HTTP、health/token、维护门/写锁、watch/恢复调度。
- `crash-recovery`: 唯一恢复状态机契约——intent 前滚/回滚、回收站/漂移恢复、索引修复、失败降级与可操作错误；P0 范围之外的现场保留扩展点。
- `mcp-interface`: MCP 传输契约——2026-07-28 stateless 的 HTTP/stdio、强制头/版本门、P0 `kb_*` 工具集合与错误/structuredContent 语义。
- `cli-contract`: CLI/契约层——P0 命令树、`--json`/文本输出、退出码/错误码、daemon 管理、doctor/drift/trash/disk/bench/skill 的对外行为。

### Modified Capabilities

- 无（项目当前 `openspec/specs/` 为空，P0 全部是新增能力；P1/P2/P3 的扩展只列在 Impact/任务中）。

## Impact

- 代码：新建 `Cargo.toml` workspace 与 `crates/{grain,grain-core,grain-server,grain-cli,grain-bench}`；`grain-core::platform` 承载双平台代码。
- 依赖：tantivy 0.27.0、rmcp 3.12.1、axum 0.8、rusqlite（bundled）、tokio、clap、notify 9、serde、argon2/aes-gcm（P1 才使用，P0 不引入 vault 逻辑）、zip（P2 才使用）；版本与 preflight 锁定一致。
- 契约/文档：P0 不改变 `docs/architecture.md` v2.1 的既有契约；如实现中发现必须变更，先更新架构文档与对应 capability spec，再改代码。MCP 工具集在 P0 是 16 个中的 `kb_*` 子集，P1/P3 再扩展。
- 验收：P0 以 `docs/architecture.md` §11.2 的 1–6、10–15、18–21、24、26、27 为退出标准；额外验证 rmcp e2e、Windows ACL/长路径/单实例、Tantivy 增量 commit 延迟（§13 注）。
- 双平台：Windows 11 x64（NTFS、DACL、打开句柄重试）与 Linux x64（ext4、flock、AF_UNIX、inotify）；`/mnt/*` 不作为数据目录。P0 不承诺掉电零丢失（见 §14 R21/R22、`docs/feasibility-report.md` §6）。
- 验证工程：复用 `preflight/bench`、`preflight/mcp-e2e`、`preflight/platform` 作为 P0 基线与回归；不手改生成证据。
- 未验证项：P0 内补 daemon 50k 稳态 RSS、`notes_scan` 侧车体积、Windows 同口径 bench、真实语料、MCP SSE/分页/20 MiB body、旧版本头 legacy 版本门、ASCII 前缀、tags 过滤、Origin/TLS/并发；这些在对应 spec/tasks 中标记为待验证。
