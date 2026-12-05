# Tasks

> 本 change 仅覆盖 **P0**（`docs/architecture.md` §13 的 P0 本体）；P1 安全、P2 数据保命、P3 流通、P4 收尾不在本任务列表内。所有任务默认在 Windows 11 x64 与 Linux x64 上都要可验证；平台专属项会单独列出。

## 1. P0-A 工程骨架与共享契约

- [x] 1.1 创建 Cargo workspace（`crates/grain`、`grain-core`、`grain-server`、`grain-cli`、`grain-bench`）与 `rust-toolchain.toml`，验证 `cargo build --workspace` 在 Windows 和 Linux 均成功
- [x] 1.2 定义共享的协议版本、错误码/退出码/`--json` 输出常量，添加覆盖全部错误码映射的单元测试，验证 `cargo test -p grain-core error_codes` 通过
- [x] 1.3 建立 `grain-core::platform` 的 Windows/Linux 抽象（权限、锁、路径、文件替换、监听）及编译期双平台 CI，验证 `cargo check --workspace` 在两平台通过
- [ ] 1.4 建立 CI 矩阵（Windows 原生、Linux gnu/musl、fmt/clippy/test）并接入 `preflight/ci/` 现有脚本，验证一次 PR 流水线能跑通
- [x] 1.5 核对 P0 不需要变更 `docs/architecture.md` 契约；若实现中必须变更，先更新架构文档与对应 spec，再进入后续任务（验证：`git diff --name-only` 中契约变更先于代码）

## 2. P0-B 配置、数据目录与单实例

- [x] 2.1 实现数据目录解析（`--data-dir`、`GRAIN_HOME`、默认值、相对路径），验证临时目录与默认目录的单元测试通过
- [x] 2.2 实现 `.grain/` 首次创建与受限权限（Windows DACL、Linux 0700/0600），验证权限不足时返回 `E_IO` 且不创建 `notes/`/`secrets/`
- [x] 2.3 实现 settings 默认值/读取/校验及 `settings get/set` 的底层接口，验证未知键保留、已知键非法值返回 `E_INVALID`
- [x] 2.4 实现跨进程单实例锁（Windows share-mode lock、Linux flock），验证并发启动恰好一个成功、另一个 `E_LOCKED` 且能读到 pid
- [x] 2.5 实现 `daemon.json`（pid/host/port/protocolVersion/state）与陈旧锁/socket 残留清理，验证崩溃后下次启动可恢复且不误杀活实例
- [ ] 2.6 添加 Windows/Linux 双平台单实例测试（两进程并发、残留锁、RDP/跨会话场景按平台文档模拟），验证测试在 CI 两平台通过

## 3. P0-C 笔记、权威库、intent 与回收站

- [x] 3.1 实现 SQLite schema v1（files/intents/trash/meta；内容对象是文件系统内容寻址存储，不在库中建表）与迁移基线，验证临时数据目录初始化/重开/完整性测试通过
- [x] 3.2 实现 frontmatter 解析/生成、NFKC+casefold 路径/slug、Windows 保留名/ADS/尾点空格/遍历拒绝，验证路径矩阵单测通过
- [x] 3.3 实现内容对象存储（sha256 去重、读取、完整性校验）与临时文件原子写，验证损坏对象返回 `E_IO`/`object_integrity`
- [x] 3.4 实现 `kb_store`/`kb_get`/`kb_update` 的 note 层语义（含未知 frontmatter 保留、`updated` 规则），验证读回内容与搜索可见性测试通过
- [x] 3.5 实现 `kb_rename`（新对象、frontmatter 更新、旧文件删除、目标冲突 `E_CONFLICT`），验证旧路径不再解析、索引/scan 引用更新
- [x] 3.6 实现删除入回收站、`trash list/restore/purge` 的底层行为（目标占用返回 `E_CONFLICT`、保留期清理），验证恢复/清理测试通过
- [x] 3.7 实现正文 8 MiB、title 200、tags/keywords 上限、控制字符拒绝，验证越界输入返回 `E_INVALID` 且不产生副作用
- [x] 3.8 为 create/update/rename/delete 在每个 intent 状态注入崩溃，验证重启后唯一结果且无重复/半写；覆盖幂等重跑
- [x] 3.9 为 Windows 打开句柄/杀软占用场景添加 bounded retry 测试，验证失败返回可操作错误、不误报成功

## 4. P0-D 索引、检索与 bench

- [x] 4.1 实现设计 schema（§5.6）的 Tantivy schema 与启动断言（11 字段、positions、STORED 集合），验证 `cargo test -p grain-core index_schema` 通过
- [x] 4.2 实现 §5.6.1 预处理（NFKC、CJK 重叠 bigram、ASCII 小写、camelCase、分隔符），用 `连接`/`GORM连接池`/`HTTP/2` 等 golden 用例验证
- [x] 4.3 实现查询构造器（Term/Phrase、双字 CJK 单 term、字段权重 5/4/1、project 精确、tags any-match），验证禁止 QueryParser 且双字查询不 panic
- [x] 4.4 实现索引代际目录、原子 `current` 指针、流式重建与文档数校验，验证重建失败保留旧代际、`index status` 正确
- [x] 4.5 实现增量写入/改名/删除的单次 commit + reader reload，验证写后立即可搜、无重复文档、失败时 `indexStale`
- [x] 4.6 实现 `notes_scan` 侧车、子串兜底 auto/always/never、truncated/skipped、`totalHits`（仅主路径）与 `indexStale`，验证 reason/文案矩阵测试通过
- [x] 4.7 实现列表分页（path 升序、limit 100/1000、offset/total）与索引不可用时的权威对象分页回退，验证分页/回退测试通过
- [x] 4.8 实现 `grain bench` 与 CLI 包装（2k/10k/50k、临时目录、确定性语料），验证生成的 JSON 与 `preflight/bench` 同口径、不触碰用户数据
- [x] 4.9 用设计 schema 跑 50k bench 并对照 §9.1，记录体积/建库/查询/RSS/段数；未闭环项（侧车体积、Windows 同口径、真实语料）显式标 ⚠️，不得标通过

## 5. P0-E 监听、漂移与恢复

- [x] 5.1 实现 notify 递归监听、ignore 规则、防抖与事件合并，验证新建子目录/重命名/删除事件测试通过
- [x] 5.2 实现启动快扫、周期对账与 inotify watch 上限降级轮询，验证人为压低上限时不静默丢事件
- [x] 5.3 实现漂移分类（未变/外部修改/缺失/未登记/对象损坏）与 `.grain/drift/<ts>/` 留证，验证外部修改被留证后还原、未登记文件不被采纳
- [x] 5.4 实现漂移还原的临时文件+原子替换+bounded retry，验证 Windows 占用句柄失败保留 intent、不丢权威字节
- [x] 5.5 实现 `recovery.run` 固定顺序（索引代际→intents→扩展点→索引修复→对象抽样），验证 intent 在监听启动前收敛
- [x] 5.6 为每个 intent 类型/状态添加崩溃注入与幂等测试，验证重复恢复不重复应用、失败原因可被 doctor 读取
- [ ] 5.7 实现 recovery/索引失败时的 degraded/`E_BUSY` 状态与修复建议，验证健康状态不谎报 ready、写请求被拒
- [x] 5.8 实现 drift list/show/restore/purge 的底层行为与保留策略，验证列表分页、证据恢复冲突 `E_CONFLICT`、清理不误删

## 6. P0-F daemon、IPC、HTTP 与 MCP

- [x] 6.1 实现 writer 队列与单 writer 线程（SQLite/Tantivy 操作不占用 async worker），验证并发写测试无交错、读延迟可控
- [x] 6.2 实现维护门/写锁（重建、恢复、长任务期间写返回 `E_BUSY`、读可用），验证重建期间并发写测试
- [x] 6.3 实现启动/退出顺序（ready 与 indexReady 分离、drain、5 s 超时记录），验证启动超时与排队写停止测试
- [x] 6.4 实现本机 IPC（Linux AF_UNIX 对端身份、Windows AF_UNIX/回退）与 line-delimited JSON-RPC，验证本地 CLI 读写/管理调用、未知方法 `E_UNSUPPORTED`、畸形输入 `E_INVALID`
- [x] 6.5 实现 HTTP `/health` 与 `/mcp`（仅 127.0.0.1、Bearer、token 文件权限、`rotate-token`），验证未授权 401、token 轮换后旧 token 失效
- [ ] 6.6 接入 rmcp 3.12.1 stateless Streamable HTTP（JSON 响应、无 session/event store、仅声明 2026-07-28），验证 `preflight/mcp-e2e` 的 HTTP 用例在产品 daemon 上通过
- [x] 6.7 实现应用层版本门，拒绝“旧版本头 + 无 per-request `_meta`”的 legacy 路径（或明确记录不可行并更新架构/预检结论），验证旧客户端/旧头请求不再以 2026-07-28 成功
- [x] 6.8 实现 `grain mcp stdio` 代理（NDJSON、stdout 仅协议帧、EOF 退出 0），验证 `preflight/mcp-e2e` 的 stdio 用例通过且无子进程残留
- [x] 6.9 实现 P0 八个 `kb_*` 工具及输入校验/输出 `structuredContent`/错误映射，验证工具清单恰好 8 个且 secret/staging/status 不存在
- [x] 6.10 实现 MCP body 上限（20 MiB）、8 MiB 正文往返与控制字符拒绝，验证超限 413/错误、合法大正文完整读写
- [x] 6.11 添加 HTTP/stdio 产品级 e2e（真实 daemon、真实子进程、错误/零命中/鉴权），验证两传输结果一致且用例可复跑

## 7. P0-G CLI 契约

- [x] 7.1 实现 clap 命令树、全局 `--data-dir`/`--version`/分层 help、未知命令/选项退 2，验证 CLI 契约测试通过
- [x] 7.2 实现退出码/`E_*`/`--json` 输出层与人类可读输出分离（stdout/stderr），验证错误 JSON 不含密钥/正文
- [x] 7.3 实现 `notes list/get/search`（过滤、分页、零命中退 1、诚实 reason），验证与 MCP 同语义测试
- [x] 7.4 实现 `index status/rebuild --accept-external`（流式、不阻塞读、漂移未确认 `E_CONFLICT`），验证重建/冲突测试
- [x] 7.5 实现 `daemon start/ensure/status/stop/restart/logs/set-port`（status 未运行也退 0、start 等待就绪），验证双平台进程测试
- [x] 7.6 实现 `mcp info/rotate-token/stdio`（info 不含 token 值、rotate 立即失效、stdio 代理），验证 CLI 与 HTTP/stdio 集成测试
- [x] 7.7 实现 `doctor check --deep --perf --fix-acl`（默认只读、发现问题退 3、修复需显式 flag），验证健康/异常/ACL 修复测试
- [x] 7.8 实现 `drift list/show/restore/purge`、`trash list/restore/purge`、`disk usage`、`skill`、`bench`，验证分页/保留期/隔离目录测试
- [ ] 7.9 为 CLI 添加 Windows 非 ASCII/长路径和 Linux 权限错误测试，验证错误可操作且不 panic

## 8. P0-H 双平台验收、崩溃矩阵与交付证据

- [x] 8.1 Windows 原生：安装/使用 Rust 1.100.1，运行 `cargo test --workspace`、CLI/MCP/daemon 冒烟，验证 Windows CI 与 `preflight/ci/windows-smoke.ps1` 通过
- [x] 8.2 Linux 原生（ext4）：运行 `cargo test --workspace`、CLI/MCP/daemon 冒烟，验证 Linux CI 与 `preflight/ci/linux-smoke.sh` 通过
- [x] 8.3 交叉/发布构建：Windows GNU、Linux gnu/musl 产物可运行，验证三目标冒烟与 strip 后体积记录
- [x] 8.4 验收 1–6：单实例、索引失败不误还原、部分索引失败不谎报缺失、外部修改留证/还原、删除恢复、零命中诚实性；逐条记录证据
- [x] 8.5 验收 10–15：MCP 双传输/旧客户端/强制头、Windows ACL/长路径/非 ASCII/`doctor --fix-acl`、双平台 clippy/test、Tantivy positions 报错、段合并、双字 CJK/标识符命中
- [x] 8.6 验收 18–21：列表分页/回退、`kb_rename` 一致性、大小写/NFC 冲突矩阵、零命中原因分级；逐条记录证据
- [x] 8.7 验收 24、26、27：8 MiB 正文往返、崩溃/掉电启动超时 120 s 可操作、设计 schema 50k 复测校准 §9.1；原型数字不得作为验收依据
- [x] 8.8 P0 额外验证：rmcp stdio/HTTP 产品级 e2e、Windows ACL/长路径/单实例、Tantivy 增量 commit 延迟 p95；未闭环项标 ⚠️ 并保留在报告中
- [x] 8.9 崩溃/掉电矩阵：两平台 kill -9、SQLite 残留 WAL/SHM、drift/trash 中断、索引重建中断；验证恢复后无静默数据丢失且报告原因
- [ ] 8.10 未闭环测量：daemon 50k 稳态 RSS、`notes_scan` 侧车体积、Windows 同口径 bench、真实语料 p95；每项有命令/证据，未完成保持未勾选
- [x] 8.11 生成 P0 验收报告（验收编号→测试/命令/结果/证据路径）与 `kb_man`/README 更新，验证报告中的链接和命令可执行
- [x] 8.12 运行最终门禁：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`、双平台 e2e、bench；全部通过后才标记 P0 完成

## Workflow follow-up

- 由用户评审本 proposal/specs/design/tasks 后再进入 apply；apply 阶段不要扩大到 P1–P4。
- 实现完成并通过验收后，再按 OpenSpec 流程 archive；归档前确认 P0 未闭环项仍如实保留。
