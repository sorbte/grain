# Grain 概览（5–10 分钟）

> 深层细节：完整设计见 [architecture.md](architecture.md)；文档索引见 [README.md](README.md)。

## 1. 是什么

Grain 是**单用户、本地优先、面向 AI 的个人知识库**：人只读，AI 通过 MCP 全权写入笔记与密码条目。

- 形态：单个 `grain` 二进制，同时提供 CLI 与常驻 daemon；MCP 支持 Streamable HTTP + stdio。
- 平台：Windows 11 x64、Linux x64；单二进制、无运行时依赖（git 同步可选依赖系统 git）。
- 数据：`notes/*.md` 明文 Markdown + `secrets/*.md` 逐条密文；索引可重建；回收站、审计、分享、备份不可重建。

## 2. 设计目标（摘要）

1. AI 写入闭环：写/改/删/改名/检索/读取在单次请求内一致，失败不产生半写。
2. 数据可恢复：Markdown 可被任意工具读取；索引可重建；删除/覆盖有回收站；密钥可离线备份。
3. 低资源：Rust + Tantivy，50k 篇有明确的内存/延迟/体积预算（architecture §9.1）。
4. 零运行时依赖：Windows/Linux 各一个静态二进制。
5. 本机安全：密钥不落日志/索引/备份；敏感文件权限最小化；明文读取可审计。
6. 契约可验证：CLI/MCP/错误码/数据格式单一来源，文档与实现有对照测试。
7. 面向 AI 的内容：检索优化精确词/标识符/短语召回，不做拼写纠错/同义词/模糊匹配。

**不做**：GUI/桌面端/macOS/云服务/多人协作/向量检索/本地 LLM/MCP SSE 长连接/自研 git 协议。

## 3. 架构轮廓

```
AI 客户端 ──HTTP(MCP)──┐
AI 客户端 ──stdio 代理 ─┴─> grain daemon（每数据目录唯一写者/单实例）
CLI ──────本机 IPC──────┘
                              ├─ authority.db + objects/（权威字节）
                              ├─ index/<gen>/（Tantivy 缓存，可重建）
                              ├─ vault（DEK 仅内存）+ audit + watch + sync + recovery
                              └─ 监听 127.0.0.1 + 本机 IPC
```

- Markdown 是唯一事实源；索引/元数据可重建（架构 G1/G2）。
- 所有写操作经单一 writer 任务串行；写入先落 intent，崩溃可前滚/回滚（G3/G4）。
- 监听只把“未完成事务”以外的事件当外部改动；外部改动先留证再还原（G6）。
- 检索：Tantivy + 应用层 CJK bigram；查询不用 QueryParser，手工构造 Term/Phrase 查询。
- 密码库：AES-256-GCM 信封加密（DEK/KEK/wrap），AAD 绑定相对路径；agent 凭据可单独授权 secrets 工具。
- 分享默认不含 secrets；快照密钥独立；备份/分享包是 zip/目录，确定性写出。

## 4. 当前状态（2026-12-05）

| 项 | 状态 |
|---|---|
| 设计 | **v2.1 定稿**（评审后修订，[architecture.md](architecture.md)） |
| 可行性 | 总体可落地；有明确“不能承诺”清单与 P0 验证计划（[feasibility-report.md](feasibility-report.md)） |
| 双平台 | Windows 11 + Linux x64（WSL2 为测试环境）；差异与对策见 [dual-platform-report.md](dual-platform-report.md) |
| P0 前置 Go/No-Go #1 | ✅ 有条件通过：50k **合成语料**的 Tantivy 索引 0.4234×、建库 3.575 s、最慢查询 p95 1.35 ms；含侧车 index/语料与 daemon RSS、Windows bench、真实语料待 P0 |
| P0 前置 Go/No-Go #2 | ✅ 通过：rmcp HTTP+stdio 33/33 用例；旧 `initialize` 客户端拒绝、GET/DELETE 405、强制头校验；旧版本头 + 无 `_meta` 的 rmcp legacy 兼容路径需应用层版本门，SSE/分页/20 MiB body 待 P0 |
| 产品代码 | 尚未开始；下一步进入 P0 实现 |

## 5. 关键限制（先知道）

- Windows 目录 fsync 无文档化保证；掉电下“已返回成功的写”仍可能丢；authority 用 WAL NORMAL，掉电可能丢最后事务（靠文件重建）。
- WSL/headless 无系统钥匙串：重启后需重新解锁，不承诺持久会话。
- Linux 数据目录必须 ext4；`/mnt/*`（drvfs）的 inotify/AF_UNIX/POSIX 权限不可靠。
- MCP 只服务 2026-07-28 stateless；旧 `initialize` 客户端不兼容；仅带旧版本头且无 per-request `_meta` 时 rmcp 会走 legacy 兼容路径（严格 2026-07-28-only 门面需应用层版本门；见 [preflight-report.md](preflight-report.md) §4）。
- 50k 默认 `auto` 时单字 CJK/emoji 不触发子串兜底（返回 `fallback_skipped`），检索不完整会显式标记。
- 设计 schema 的 daemon 稳态 RSS 与含 `notes_scan` 侧车的 index/语料尚未闭环；原型 schema 的 0.358× 不能直接当设计 schema 数字。

> 完整“不可达/不承诺”清单见 [feasibility-report.md](feasibility-report.md) §6；平台细节见 [dual-platform-report.md](dual-platform-report.md) §6。

## 6. 接下来读什么

- 完整设计：[architecture.md](architecture.md)（按 § 跳读；§1–2 定位，§5–6 存储/流程，§7 接口，§8 安全，§9 性能，§10 可靠性、§11 测试与验收、§12 构建发布、§13 里程碑、§14 风险与未决问题）
- 落地评估：[feasibility-report.md](feasibility-report.md)
- 双平台：[dual-platform-report.md](dual-platform-report.md)
- 已执行验证：[preflight-report.md](preflight-report.md) + `../preflight/results/`
- 代理规则：[../AGENTS.md](../AGENTS.md)
