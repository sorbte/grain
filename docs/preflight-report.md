# Grain P0 前置验证执行报告（Pre-P0 Preflight）

| 项 | 值 |
|---|---|
| 执行日期 | 2026-12-05（Asia/Shanghai） |
| 执行范围 | `docs/feasibility-report.md` §7 的 **Go/No-Go #1（设计 schema 基准）**、**#2（rmcp 端到端）**，以及“现在做”批次的平台/工具链脚手架 |
| 结论 | **Go/No-Go #1 有条件通过、#2 通过**；Windows 原生 Rust + 三目标交叉构建 + 双平台探针完成；可以开始 P0 功能实现 |
| 未在本批完成 | daemon 50k 稳态 RSS、扫描侧车体积、Windows 侧同口径 bench、真实语料复核、MCP 的 SSE/分页/20 MiB body、旧版本头 legacy 兼容路径版本门等 P0 内补测 |
| 产物位置 | 代码与结果全部在 `../preflight/`（见 §7）；本批未修改当时的 `ARCHITECTURE.md` / `FEASIBILITY_REPORT.md` / `DUAL_PLATFORM_REPORT.md`（后按文档重组迁为 `docs/*.md`，见 `docs/README.md`） |

---

## 0. 执行摘要

| 工作项 | 结果 | 关键证据 |
|---|---|---|
| Windows 原生 Rust 工具链 | ✅ 已安装 rustup 1.100.1（`x86_64-pc-windows-gnu`，用户级；mingw 链接器用 `E:\msys64\ucrt64\bin`） | 原生 `rustc` 编译运行 `hello.exe` 5.1 MB；`cargo` 工程 0.4 s 构建 |
| 三目标交叉构建 | ✅ windows-gnu / linux-gnu / linux-musl 均已冒烟运行 | WSL 交叉：4.49/4.64/5.29 MB 可执行文件（未 strip）；Windows `.exe` 在 Windows 上运行 OK |
| 双平台能力探针 | ✅ 脚本化完成，JSON 归档 | Windows 11 build 26100 / WSL Ubuntu 22.04.5；ext4 与 drvfs 对照；见 §2 |
| **Go/No-Go #1：设计 schema 基准** | ✅ **PASS（有条件）** | 50k 合成语料：Tantivy 索引 **0.4234×**、建库 **3.575 s**、最慢查询 p50/p95 **1.282/1.348 ms**（带 Count 2.577 ms）；Tantivy 索引分量、建库、查询均优于 §9.1 目标，含侧车体积与 daemon RSS 未闭环 |
| **Go/No-Go #2：rmcp 端到端** | ✅ **PASS** | HTTP+stdio 真实子进程，**33/33 PASS**；旧客户端 `initialize` 被 -32022 拒绝；无 session；GET/DELETE 405 |
| CI 骨架 | ✅ 已建 | Windows / Linux gnu / musl 矩阵 + 冒烟脚本；见 `../preflight/ci/` |

**放行判断**：可以开始 P0；但“§9.1 预算已达成”仍不能对外宣称，需在 P0 内补齐 §3 与 `../preflight/results/BENCH_SUMMARY.md` 的未闭环项（daemon RSS、侧车、Windows bench、真实语料）。

---

## 1. Windows 原生工具链与交叉构建（本批完成）

### 1.1 Windows 原生 Rust

- 通过官方 `rustup-init.exe` 用户级安装，未修改系统级 PATH；`rustc/cargo 1.100.1` 默认 toolchain 为 `1.100.1-x86_64-pc-windows-gnu`。
- 链接器使用本机已有 MSYS2：`E:\msys64\ucrt64\bin\x86_64-w64-mingw32-gcc.exe`；构建时显式加 PATH。
- 验证：
  - `rustc -O hello.rs` → `hello.exe` 运行输出 `grain windows smoke ok`，体积 5,098,368 B（未 strip）。
  - `cargo build --release` 最小工程 0.40 s，产物可运行。
- 运行方式（在仓库根执行）：`pwsh -File preflight/ci/windows-smoke.ps1`（脚本会找 `%USERPROFILE%\.cargo\bin` 与 MSYS2 路径）。

> 注意：`rustup-init` 用 `--no-modify-path` 安装，当前 shell 不自动有 `cargo`；CI 要显式设置 PATH。首次 winget 安装 MSI 因 UAC 阻塞，已改用用户级 rustup（无需管理员）。

### 1.2 三目标交叉构建冒烟（WSL Rust 1.100.1）

| target | 产物 | 大小 | 运行 |
|---|---|---|---|
| x86_64-unknown-linux-gnu | ELF 64-bit PIE | 4,492,344 B | ✅ |
| x86_64-unknown-linux-musl | static-pie ELF | 4,637,640 B | ✅ |
| x86_64-pc-windows-gnu | PE32+ | 5,290,425 B | ✅ 在 Windows 上运行（WSL interop） |

- 三 target 与 mingw-w64/musl-gcc 链接器在 WSL 已安装；Windows 原生也已有 GNU 工具链。
- windows-gnu 链接时出现 `warning: corrupt .drectve at end of def file`（mingw/rustc 已知无害；产物可运行），CI 应作为非阻断告警记录。

---

## 2. 双平台能力探针（本批完成）

完整数据：`../preflight/results/platform-windows.json`、`../preflight/results/platform-linux.json`、`../preflight/results/PLATFORM_SUMMARY.md`。

| 能力 | Windows 11（NTFS） | WSL/Linux（ext4） | `/mnt/e`（drvfs） |
|---|---|---|---|
| 文件名大小写 | 不敏感 | 敏感 | 不敏感 |
| 原始 LF 写入 | 保持 `61 0A 62 0A` | 保持 `610a620a` | 保持 `610a620a` |
| AF_UNIX bind | ✅；二次 bind 失败；正常 close 删除 socket | ✅ | ❌ EOPNOTSUPP(95) |
| 文件独占锁 | ✅ 第二独占 open 失败；pid 读取需 `FileShare.ReadWrite` | ✅ flock | ✅（9p 不可靠） |
| 目标被打开时替换 | ⚠️ `File.Replace` 报 sharing violation；Rust 读句柄下 `fs::rename` 成功（共享 DELETE） | ✅ rename 成功 | ✅ |
| 目录 fsync | ⚠️ `File::open(dir).sync_all()` → code 5；`GENERIC_WRITE` 目录 Flush 返回 True 但无 durability 保证 | ✅ | ✅（9p 不保证） |
| 长路径 | `LongPathsEnabled=0`；Rust std 310 字符成功；.NET 340 字符成功 | ✅ 282 字符 | — |
| 默认 ACL | 新目录 `Get-Acl` 11 项（历史：10 继承 ACE、Everyone 可读） | 0700/0600 复核 | ❌ chmod 后仍 777 |
| 文件监听 | 历史：可用；中位延迟 0、最大 1745 µs | ✅ inotify 事件；历史中位 54 µs | ❌ 无事件 |
| git EOL | `autocrlf=true`→CRLF；加 `.gitattributes`→LF | 同左 | — |
| 钥匙串 | Credential Manager 可用（历史） | ❌ DBus socket 不存在 | — |
| Rust | ✅ 1.100.1 原生 | ✅ 1.100.1 + 三 target | — |

**本批新增的 Rust 原生探针**（`../preflight/results/rust-native-windows.json`）：
- 长路径 310 字符：`create/write=true`（`LongPathsEnabled=0`）。
- 打开目标后 rename：**成功**（Rust 读句柄 share DELETE）；`content_after_rename="new"`。
- 目录 fsync：`PermissionDenied(5)`（Windows 无目录 fsync，与架构 §5.11 一致）。

---

## 3. Go/No-Go #1：设计 schema 基准（Tantivy 0.27，WSL 4 vCPU）

- 源码：`../preflight/bench/`；结果：`../preflight/results/schema-bench-{2k,10k,50k}.json`；分析：`../preflight/results/BENCH_SUMMARY.md`。
- schema：§5.6 的 **11 字段**（8 个 STRING+STORED，含多值 tags；`title/keywords/body` 为 TEXT+WithFreqsAndPositions 不 store）；预处理按 §5.6.1（NFKC、CJK bigram、camelCase、`_ - . / :`、单字 run）；字段权重 5/4/1。
- 语料：确定性合成语料，固定种子，~613 B/篇；每档 3 个独立进程取 buildMs 中位。
- **关键结果（50,000 篇）**：

| 指标 | 实测 | §9.1 目标 | 判定 |
|---|---|---|---|
| 语料 | 30,655,695 B（613.1 B/篇） | — | — |
| **Tantivy 索引** | **12,978,975 B = 0.4234× 语料** | ≤2.0×（含侧车） | ✅ Tantivy 分量通过；⚠️ `notes_scan` 侧车未在本基准 |
| **建库** | **3,277 ms**（预处理 1,531 + 合并 317） | ≤30 s | ✅ 11.9% |
| 段数 | 8 → 1（显式 merge） | — | ✅ |
| **查询 p50/p95（最慢，主路径）** | **1.282 / 1.348 ms**（`GORM连接池`） | ≤5 / ≤20 ms | ✅ 6.4% |
| 同上带 `Count` | 2.498 / 2.577 ms | — | ✅ |
| 其他查询 p50 | `throughput` 0.057、`缓存穿透` 0.190、`链路追踪` 0.071、`连接` 0.057、`v1.2.3` 0.011 ms | ≤5 ms | ✅ |
| 2 字 CJK | `连接` 走 `cjk-term`，**不 panic**；单测通过 | P0-09 守卫 | ✅ |

- 与原型 schema（0.358×）相比：设计 schema **+18.3% 体积**；按侧车 +1.0×、meta +0.1× 推算合计 ≈1.42–1.52×（侧车/meta 均未实测），**未超 2.0×**，不需要先做 display/notes_scan 优化。
- **仍未闭环**（不阻塞 P0，但阻塞“§9.1 已达成”表述）：
  1. 本基准 RSS 50k 查询后 104.5 MB，含重建 writer 与预处理临时分配的 allocator 保留（HWM 129.4 MB；建库前/后还含内存合成语料），**不是 daemon 稳态**（§9.1 目标 ≤80 MB）；需 P0 真实 daemon 实测。
  2. `notes_scan` 侧车未建（体积只测了 Tantivy 分量）。
  3. Windows 侧同口径 bench 未做。
  4. 合成语料无删除/tombstone、词表偏小；真实语料 p95 需复核。
  5. ASCII 前缀扩张未测（tantivy 0.27 无 PrefixQuery；设计允许 PhrasePrefixQuery/RangeQuery，当前是下限）。

---

## 4. Go/No-Go #2：rmcp 3.12.1 HTTP + stdio 端到端

- 源码：`../preflight/mcp-e2e/`；结果：`../preflight/results/mcp-e2e.json`；分析：`../preflight/results/MCP_SUMMARY.md`。
- 环境：WSL Ubuntu 22.04，rmcp 解析版本 **3.12.1**，真实 HTTP server（ephemeral port）+ 真实 stdio 子进程；`cargo run --release` exit 0。
- **结果：33/33 PASS，0 FAIL，0 SKIP**：
  - `server/discover`、`tools/list`、`tools/call`（echo/add）HTTP 200；返回 `structuredContent`、`isError=false`、无 `Mcp-Session-Id`。
  - 强制头：缺 `MCP-Protocol-Version` → 400（-32020）；缺 `_meta` → 400（-32602）；旧版本写在 `_meta` → 400（-32022）；缺/错 `Mcp-Method`/`Mcp-Name` → 400。
  - `GET`/`DELETE /mcp` → **405 + Allow: POST**；Host 不在 allowed_hosts → **403**（raw TCP 验证，避免客户端改 Host）。
  - `stateless_protocol_metadata_required(true)` 严格配置：完整元数据 200；缺 header/缺 `_meta.protocolVersion` 分别 400。
  - stdio：4 帧 stdout 全是 JSON（无日志污染）；discover/list/call 正确；关 stdin → **exit 0**；缺 `_meta` 被 -32602 拒且服务不死。
  - rmcp 自带 client：HTTP/stdio happy path 结果一致（tools=[echo,add]、add(2,3)=5）；旧 `initialize` 客户端在两种传输均被 -32022 拒绝。
- **偏差/待办（非阻塞）**：
  1. 仅带旧版本头、且不带 per-request `_meta` 时，rmcp 走 legacy stateless 兼容路径返回 **200 legacy 形状**；若要严格 2026-07-28-only 门面，需在 axum 层加版本门（服务端 handler 无法关掉该兼容路径）。
  2. rmcp 3.12.1 只开 `transport-child-process` 不开 `client` 会编译失败（E0432），本 crate 已加 `client` + `transport-streamable-http-client-reqwest`。
  3. 本 crate 的 HTTP/stdio server 是 `../preflight/mcp-e2e` 探针服务（serverInfo `grain-mcp-e2e`），**不是 Grain daemon**；`docs/feasibility-report.md` §7 #2 的“真实 daemon”部分需在 P0 用产品 daemon 补测。
  3. 未覆盖：SSE 流式/Last-Event-ID、legacy session/event store、Origin allowlist、20 MiB body 413、tools/list 分页（nextCursor）、TLS/非 loopback/并发、notifications/cancellation/tasks、ttlMs 语义。建议 P0 内补 tools/list 分页与 20 MiB/413。

---

## 5. CI 骨架（本批完成）

`../preflight/ci/`：
- `preflight-matrix.md`：Windows 原生 / Ubuntu gnu / Ubuntu musl / Windows 交叉冒烟 四个 job 的矩阵与门禁。
- `windows-smoke.ps1`：Windows 原生 `rustc` + mingw 链接器 + hello 冒烟。
- `linux-smoke.sh`：Linux gnu/musl 冒烟。
- 后续 Grain workspace 落地后，把 `working-directory` 指向根目录并补 `cargo fmt/clippy/test/e2e/bench`。

---

## 6. 决策与下一步

### 6.1 Go/No-Go 决定

| 项 | 决定 | 条件 |
|---|---|---|
| #1 设计 schema 基准 | **Go（有条件）** | 体积/建库/查询均通过；P0 内补 daemon RSS、侧车、Windows bench、真实语料 |
| #2 rmcp 端到端 | **Go** | HTTP+stdio 契约通过；P0 内补 SSE/分页/20 MiB body，若要严格版本门加 axum 中间件 |

**可以开始 P0 功能实现。**

### 6.2 P0 内需继续做的验证

1. 真实 daemon（含 vault/HTTP/watch）的 50k 稳态 RSS/Commit（Windows + Linux，按 §9.3 口径）。
2. 设计 schema + `notes_scan` 侧车合计 `index/语料` 复测；Windows 同口径 bench。
3. MCP tools/list 分页、20 MiB body 413、SSE/Last-Event-ID、Origin allowlist。
4. 双平台崩溃/掉电矩阵（intent、audit 轮转/末行、SQLite stale WAL、分享构建、备份 replace、sync 窗口）。
5. Windows ACL/长路径/打开句柄原子写全链路；AF_UNIX 残留 socket/跨会话单实例；Linux inotify 上限降级。
6. Windows↔Linux git 字节往返（autocrlf/.gitattributes）；8 MiB 正文经 MCP 20 MiB/IPC 32 MiB 往返。

### 6.3 本批没有做/没有改的

- 未实现 Grain 产品代码；`../preflight/` 只是验证工程。
- 未修改当时的 `ARCHITECTURE.md` / `FEASIBILITY_REPORT.md` / `DUAL_PLATFORM_REPORT.md`（后按文档重组迁为 `docs/*.md`，见 `docs/README.md`）。
- 未做真实语料 benchmark；所有 bench 数字来自合成语料。

---

## 7. 产物索引

| 路径 | 内容 |
|---|---|
| `../preflight/bench/` | 设计 schema 基准源码（Tantivy 0.27；含预处理、schema 断言、4 个单测） |
| `../preflight/results/schema-bench-{2k,10k,50k}.json` | 基准原始 JSON（含 reps/查询/RSS/环境） |
| `../preflight/results/BENCH_SUMMARY.md` | 基准分析（数字、与 §9.1 对照、未闭环项） |
| `../preflight/mcp-e2e/` | rmcp 3.12.1 HTTP+stdio e2e 源码（33 用例，含负例与真实子进程） |
| `../preflight/results/mcp-e2e.json`、`../preflight/results/MCP_SUMMARY.md` | MCP 结果与逐项证据 |
| `../preflight/platform/`、`../preflight/results/platform-*.json`、`PLATFORM_SUMMARY.md` | 双平台探针脚本与汇总 |
| `../preflight/results/rust-native-windows.json` | Windows 原生 Rust 行为探针 |
| `../preflight/ci/` | CI 矩阵与冒烟脚本 |
| `../preflight/results/rustup-install-windows.log`、`rust-install-windows.log` | Windows Rust 安装记录 |

## 附录：复跑命令

> 以下命令在**仓库根目录**执行（不是 `docs/`）；WSL 路径按本机 `/mnt/e/M/Rust/grain` 替换。

```powershell
# Windows 原生工具链
pwsh -File preflight/ci/windows-smoke.ps1
pwsh -File preflight/platform/probe_windows.ps1
```

```bash
# WSL / Linux
bash /mnt/e/M/Rust/grain/preflight/ci/linux-smoke.sh
bash /mnt/e/M/Rust/grain/preflight/platform/probe_linux.sh
bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh        # 2k+10k+50k, 3 reps each
cd /mnt/e/M/Rust/grain/preflight/mcp-e2e && CARGO_TARGET_DIR=/tmp/grain-mcp-target cargo run --release
```
