# Grain 双系统验证报告：Windows 11 x64 / Linux x64（WSL2）

| 项 | 值 |
|---|---|
| 报告日期 | 2026-12-05（Asia/Shanghai） |
| 对应设计 | `architecture.md` v2.1（2026-12-05 评审定稿；当前文件指纹以仓库为准） |
| 评估对象 | Windows 11 x64 原生 + Linux x64（按设计文档的测试环境，用 WSL2 Ubuntu 22.04/ext4 代表） |
| 报告性质 | 现场探针 + 既有 spike 证据对照 + 双平台验收/CI 矩阵；**不修改** architecture.md / feasibility-report.md |
| 证据等级 | ✅ 本次现场运行；📄 历史 spike 报告文字；🧪 历史 spike 有 results 归档；❌ 未验证/不承诺 |

---

## 0. 结论摘要

1. **双系统可落地，没有发现阻塞级平台差异。** Windows 与 Linux（WSL2/ext4）在文件、锁、IPC、监听、加密、zip、MCP 传输上的能力都成立；差异都有明确的架构对策。
2. **工具链**：本次探针时 Windows 侧无 `rustc`/`cargo`（只有 git 2.55）；WSL 侧有 Rust 1.100.1、已安装三个 target，且 mingw-w64 / musl-gcc 链接器齐全。**本次已现场交叉编译并运行三平台冒烟程序**（Linux ELF、musl 静态、Windows PE32+）。**后续 preflight 批次已补装 Windows 原生 Rust 1.100.1 并做原生冒烟，见 `docs/preflight-report.md` §1.1。**
3. **Windows 侧 7 个必须专门处理的点**：打开句柄下 rename/替换冲突；默认 ACL 很松；目录 fsync 无保证；AF_UNIX 崩溃残留 socket；无 SIGTERM；长路径对外部工具不友好；计时粒度 0.5–1.5 ms（性能测量需批量采样）。
4. **Linux/WSL 侧 4 个必须专门处理的点**：`/mnt/*`（drvfs）的 inotify/AF_UNIX/POSIX 权限全部不可靠；headless/WSL 无 Secret Service（钥匙串不可用）；inotify `max_user_watches` 上限；发行版 git 版本较老（2.34 vs Windows 2.55，时间格式不同）。
5. **需要 P0 补的双平台专项验证 12 项**（§5.3），其中 #1 Windows 原生 Rust 构建、#2 交叉构建冒烟已在 preflight 批次完成（见 `docs/preflight-report.md` §1），其余在 P0 内补：ACL/长路径/打开句柄原子写、AF_UNIX + 跨会话单实例、两个系统的 git 字节往返、MCP HTTP/stdio 两端、崩溃/掉电矩阵、设计 schema 性能基准。
6. **性能对比只作量级参考**：历史 spike 的 Windows 侧是 16 逻辑核，WSL 侧只有 4 vCPU；且 Windows 计时粒度差，不能把两列数字当同等条件的绝对性能。

---

## 1. 环境与工具链快照（本次实测）

| 项 | Windows 11 | Linux（WSL2） |
|---|---|---|
| OS | Windows 11 专业版 build 26100 x64 | Ubuntu 22.04，kernel 5.15.167.4-microsoft-standard-WSL2 x86_64 |
| CPU / 内存 | 16 逻辑核 / 31.9 GB | 4 vCPU / 7.9 GB（WSL 默认分配） |
| 文件系统 | NTFS（C/D/E） | `/`、`/tmp` = ext4；`/mnt/e` = 9p（v9fs，drvfs） |
| Rust | ❌ 本次探针时未安装（`cargo`/`rustc` 不在 PATH）；preflight 批次已补装 1.100.1，见 `docs/preflight-report.md` §1.1 | ✅ rustc/cargo 1.100.1；targets：windows-gnu、linux-gnu、linux-musl |
| 链接器 | —（未构建 Rust） | ✅ gcc/cc 11.4、x86_64-w64-mingw32-gcc、musl-gcc |
| Git | 2.55.0.windows.5 | 2.34.1 |
| Python | 未检查（不影响） | 3.10.12 |
| 长路径开关 | `LongPathsEnabled=0` | 不适用（无 260 限制） |
| 钥匙串 | Windows Credential Manager 可用（历史证据） | DBUS 环境变量指向 `/run/user/0/bus`，但 socket 不存在 → 不可用 |
| inotify 限制 | Windows 无 inotify 上限（每目录 watch 占句柄/内存） | `max_user_watches=1048576`、`max_user_instances=8192` |
| 其他 | PowerShell 7.7 | 无 `inotifywait`（本次用 Python ctypes 内核探针） |

> 注：按 `architecture.md` §1.5，WSL 仅作为 Linux 测试环境，数据目录 MUST 在 ext4（`/root`、`/tmp`），不能放 `/mnt/*`；本报告遵守该约定。

---

## 2. 本次现场探针结果

### 2.1 能力矩阵（现场运行）

| # | 探针 | Windows 11 | Linux ext4 | `/mnt/e`（drvfs） | 判读 |
|---|---|---|---|---|---|
| 1 | 文件名大小写 | 大小写不敏感（`CaseTest`/`casetest`/`CASETEST` 均可见） | 大小写敏感（小写不可见） | 大小写不敏感 | 跨平台同步必须 NFC+casefold 判重（架构已要求） |
| 2 | 原始 LF 写入/读回 | `61 0A 62 0A`（保持 LF） | `610a620a`（保持 LF） | `610a620a`（保持 LF） | 写字节不自动转换；EOL 风险只在 git checkout（见 2.3） |
| 3 | AF_UNIX bind | ✅ `.sock` 绑定成功；二次 bind 失败（地址占用）；正常 close 后 socket 文件消失 | ✅ 成功 | ❌ `EOPNOTSUPP(95)` | Windows IPC 可用；WSL 数据目录必须 ext4 |
| 4 | `flock` | 不适用（Windows 用 share-mode 锁） | ✅ 成功 | ✅ 成功（但 9p 上不可靠，不采用） | Linux 单实例用 flock；drvfs 不可信 |
| 5 | inotify/文件监听 | 历史证据：recursive 监听可用；延迟中位 0、最大 1745µs | ✅ 事件收到；延迟中位约 54µs（历史） | ❌ 5 秒 0 事件 | `/mnt/*` 禁止作为数据目录（架构已写） |
| 6 | 父目录 fsync | `File::open(dir).sync_all()` → `PermissionDenied(5)`（Rust 探针） | ✅ `os.fsync(dirfd)` 成功 | ✅ 系统调用成功（9p 语义不保证） | Linux 必须 fsync 父目录；Windows 只能记录降级窗口 |
| 7 | 目标被打开时 rename | Rust `fs::rename` 成功（Rust 读句柄 share DELETE）；`File.Replace` 仍报 sharing violation | ✅ 成功 | ✅ 成功 | Windows 的冲突取决于打开者的 share 模式；编辑器/杀软/Go 默认读者仍可能挡住，写侧必须有界重试 |
| 8 | Windows 独占锁 | 第二个独占句柄打开 `daemon.lock` → sharing violation；读取 pid 需 `FileShare.ReadWrite` | —（flock） | — | 单实例权威锁用 OS 独占文件锁（架构 §4.4） |
| 9 | 长路径 | `LongPathsEnabled=0`；Rust std 直接创建 310 字符路径成功；外部 `icacls` 普通长路径失败、要 `\\?\`（历史） | 282 字符路径成功 | 不适用 | Rust 进程内长路径可用；外部工具要加 `\\?\` 且先归一化 |
| 10 | 默认 ACL | `Get-Acl` 返回 11 个访问项（历史：10 个继承 ACE、owner=Administrators、Everyone 可读） | 0700/0600 + stat 复核；drvfs chmod 后 stat 仍显示 777（历史+本次） | 权限是假的 | Windows 必须原生收紧 DACL；Linux 用显式 mode+复核 |
| 11 | git 自动换行 | 无全局 `core.autocrlf`；`-c core.autocrlf=true` 检出变 CRLF；加 `.gitattributes` `* text eol=lf` 后仍 LF | 同样：`true`→CRLF、`.gitattributes`→LF | — | 架构要求的 `-c core.autocrlf=false` + `.gitattributes` 已在两平台现场验证有效 |
| 12 | 钥匙串/DBus | 历史：Credential Manager set/get/delete 0.5–4.7 ms 可用 | 当前 `DBUS_SESSION_BUS_ADDRESS` 指向不存在的 socket → 不可用 | — | Windows 缓存 DEK；WSL/headless 降级进程内会话 |
| 13 | `inotify` 上限 | 无对应上限 | `max_user_watches=1048576`、`max_user_instances=8192` | — | 大知识库仍需捕获 `MaxFilesWatch`/ENOSPC 并降级轮询 |
| 14 | 计时粒度 | 历史：0.5–1.5 ms（单次计时会把 <1 ms 查询记成 0） | 无此问题（历史） | — | 性能基准必须批量自适应采样，不能单次计时 |

### 2.2 Rust 交叉编译与双目标冒烟（本次现场）

在 WSL 中用 Rust 1.100.1 交叉编译同一份源码，并实际运行：

```
linux-gnu : ELF 64-bit PIE 4,492,344 B   -> 运行 OK
linux-musl: static-pie ELF 4,637,640 B    -> 运行 OK
windows-gnu: PE32+ executable 5,290,425 B -> 运行 OK（WSL interop 调 Windows 执行）
```

- 三个 target 与 mingw/musl 链接器均已在 WSL 安装；**本次探针时 Windows 侧未安装 Rust，preflight 批次已补装并做原生冒烟，见 `docs/preflight-report.md` §1.1。**
- windows-gnu 链接时出现 `warning: corrupt .drectve at end of def file`（mingw/rustc 已知无害警告，产物可运行）；CI 应把它标记为非阻断告警。
- 这证明“Linux 环境交叉产出 Windows 二进制”在这台机器上可用；生产仍建议 Windows/Linux 各自原生构建（`architecture.md` §12）。

### 2.3 git EOL 现场对照（验证架构的 `autocrlf`/`.gitattributes` 修复）

两平台同一流程：仓库中的 blob 是 LF，执行 `git -c core.autocrlf=true checkout`：

| 平台 | 无 `.gitattributes`，`core.autocrlf=true` | 有 `* text eol=lf`，`core.autocrlf=true` |
|---|---|---|
| Windows 11 | 工作区变 `61 0D 0A 62 0D 0A`（CRLF） | 保持 `61 0A 62 0A`（LF） |
| WSL | 工作区变 `610d0a620d0a`（CRLF） | 保持 `610a620a`（LF） |

结论：**仅靠“不读全局配置”不够，必须显式 `-c core.autocrlf=false -c core.eol=lf` 并在数据目录根放 `.gitattributes`**；架构 v2.1 已加入这两条。

### 2.4 关键判读

- **数据目录位置**：Windows 用本地 NTFS；Linux 用 ext4。`/mnt/*`（drvfs）的 inotify、AF_UNIX、POSIX 权限全部不可用/不可信，只允许作为跨 OS 传输的临时路径。
- **跨平台字节一致性**：文件写入本身不转换换行；风险来自 git checkout。固定 `core.*` + `.gitattributes` 后两平台均可保持 LF。
- **Rust 与 Go 的差异**：历史 spike 是 Go 证据；本次 Rust 探针显示 Rust std 的读句柄默认 share DELETE，因此“rename over open”在 Rust 读句柄下成功；但编辑器/杀软/其他进程仍可能不共享 DELETE，**不能因此取消 Windows 写侧重试**。
- **单实例锁读取细节**：Windows 持锁方以 `FileShare.Read` 打开时，读取 pid 的第二句柄必须以 `FileShare.ReadWrite` 打开；否则会被自身共享模式拒绝（现场验证）。这一实现细节需进 P0 代码评审。
- **计时**：Windows 计时粒度差，性能验收必须批量采样（历史 spike 已采用），不能以单次调用声称 p50/p95。

---

## 3. 既有实测证据对照（Windows vs WSL）

> 以下为 `E:\M\Rust\grain-research` 的历史 spike 归档（Go 实现/引擎验证），不是 Grain Rust 实现的结果；用于判断“平台差异是否存在”，不用于验收 Grain 自身性能。

### 3.1 检索语义与引擎

- **语义一致**：`search-semantics-spike` 的 76 项检查在 Windows 与 WSL **76/76 完全一致**（`parity-windows-vs-wsl.json`，`parity_all_checks_match=true`）。
- **Bleve TV（50k 语料）查询 p50/p95，Windows 16 核 vs WSL 4 核**：

| 查询 | Windows p50/p95 (ms) | WSL p50/p95 (ms) | 命中数 |
|---|---|---|---|
| en/throughput | 3.87 / 6.17 | 3.77 / 6.20 | 28,385 |
| en/transaction | 3.79 / 4.91 | 3.85 / 5.98 | 28,563 |
| cjk4/缓存穿透 | 2.47 / 2.69 | 2.69 / 2.95 | 1,220 |
| cjk4/链路追踪 | 2.37 / 2.52 | 2.48 / 3.48 | 1,205 |
| mixed/GORM连接池 | 0.15 / 0.18 | 0.17 / 0.20 | 50 |
| ident/GetNamedSecurityInfo | 0.06 / 0.07 | 0.06 / 0.06 | 50 |

- **建库/索引**：Windows 6,253 ms、WSL 6,661 ms（含读 JSONL；WSL 4 核）；索引大小 85,446,962 B vs 85,455,359 B（同版本同语料，毫厘差来自平台路径/编码元数据）。**建库差异主要来自 CPU 核数差异，不是平台正确性问题。**
- **打开耗时**：Windows 首次打开 14 ms、WSL 0–1 ms（文件缓存/OS 差异，不作结论）。
- 结论：**检索语义与筛选结果跨平台一致**；性能必须在同核数/同缓存条件下另行测（Grain 的 P0 bench 会做）。

### 3.2 平台基线（历史 spike，Go 程序）

| 指标 | Windows 11 | WSL2 Ubuntu 22.04 | 说明 |
|---|---|---|---|
| 空闲 HTTP server 常驻 | WorkingSet ≈8.9 MB，Private/Commit ≈44.4–44.8 MB | VmRSS ≈7.4 MB | Windows commit 远大于 RSS 是正常的；内存预算要按 OS 分别看 |
| 100 请求后 | WorkingSet ≈10.2 MB | VmRSS 不变 ≈7.4 MB | Go 堆；Rust 需另行实测 |
| 递归监听延迟 | 中位 0、最大 1745 µs（偶发调度） | 中位 54 µs、最大 85 µs | Windows 抖动更大 |
| 原子写失败（目标被打开） | 无并发 0/1000；Go 默认读者 592/1000；显式 share DELETE 244/1000；2 ms×100 重试后 0 | 0/1000，读者无撕裂（torn=0） | Windows 写侧必须重试；Linux 无需 |
| ACL 收紧耗时 | `icacls` 12.941 ms/次；原生 `SetNamedSecurityInfo` 0.051 ms/次（≈250×） | 0700/0600 + stat 复核，稳定 | Windows 不要 spawn icacls；用原生 API |
| 长路径 | `LongPathsEnabled=0`；Go 进程内全自动；`icacls` 普通长路径失败、`\\?\` 成功 | 无 260 限制 | Grain 是 Rust：本次 Rust std 310 字符成功；外部工具仍需 `\\?\` |
| 单实例 | share-mode 独占锁：崩溃自动释放；O_EXCL/命名管道有残锁/会话问题 | flock：崩溃自动释放 | 架构改为 OS 独占文件锁（v2.1） |
| 进程树 | `Kill` 只杀直接子进程；`taskkill /T` 或 Job Object 才能连根 | `kill(-pgid)` 才能连根 | git 超时必须杀树 |
| 信号 | 无 SIGTERM；`Process.Kill` | SIGTERM/SIGKILL/进程组；Go 需显式忽略 SIGPIPE（Rust std 默认忽略 SIGPIPE，需实测确认） | 关闭以 stdin EOF 为准（MCP） |

### 3.3 密码库 / 备份 / 同步

| 项 | Windows 11 | WSL2 | 结论 |
|---|---|---|---|
| argon2id（m=64 MiB,t=3,p=1） | Go ≈117 ms/次（Node 65 ms）；峰值 RSS +65.2 MiB；连续 3 次峰值 137 MiB | Go ≈145 ms/次；峰值 +64 MiB；连续 3 次 134 MiB | 单飞/串行（架构已写）；Rust 需实测峰值 |
| AES-256-GCM | 16 KiB seal 4.65 µs / open 5.62 µs | 4.44 / 6.16 µs | 非瓶颈 |
| 系统钥匙串 | Credential Manager 可用（0.5–4.7 ms） | 无 Secret Service/DBus → 不可用；降级进程内会话通过 | 架构已写探针+降级；WSL 不承诺持久会话 |
| zip 确定性 | 20000×10 KiB 包，Windows 与 WSL **同内容 sha256 完全相同**；流式 RSS 26–33 MB | 同左 | 架构的确定性写出/跨平台一致有证据 |
| git 版本/格式 | 2.55.0.windows.5；`%aI/%cI` 输出 `Z` | 2.34.1；输出 `+00:00` | 必须 RFC3339 解析后比较（架构已写） |
| git 超时杀树 | 只杀直接子进程时，孙进程存活、Wait 被拖到 16.1 s | 组杀后 1.5 s 返回、孙进程消失 | 进程树/Job Object 是必须的 |
| 文件权限 | Go `Chmod(0600)` 实际 0666；交给 ACL | 0700/0600 + stat 复核稳定 | Windows 用 DACL；Linux 用 mode |

### 3.4 MCP 传输

- 历史 Go SDK spike：**19 个 e2e 用例在 Windows 与 WSL 全部通过**（Windows 约 3.873 s、WSL 1.440 s，差异主要是进程/测试开销）。
- 跨平台差异：Windows 无 SIGTERM（SDK 直接 Kill）；stdio 关闭耗时 Windows 5.3 ms vs WSL 0.47 ms；强杀退出码 Windows=1、Linux=-1。**跨平台测试不要断言具体退出码或信号**；stdio 以 stdin EOF 为优雅关闭依据。
- HTTP 要求：`Accept: application/json, text/event-stream`、`Content-Type: application/json`、每请求 `MCP-Protocol-Version`、`Mcp-Method`/`Mcp-Name`；stateless 下 GET/DELETE 405。这些与 OS 无关，但两端都要测。
- 结论：MCP 双平台无架构性差异；Windows 侧只需处理“无 SIGTERM”的关闭语义。

---

## 4. 架构的双平台映射与差异清单

| # | 能力 | Windows 11 实现/现状 | Linux x64 实现/现状 | 架构处理 | 状态 |
|---|---|---|---|---|---|
| 1 | 数据目录 | 本地 NTFS；默认 ACL 很松 | ext4；`/mnt/*` 不可用 | 只允许本地盘；Linux 必须 ext4；Windows DACL 收紧 | ✅/📄 |
| 2 | 大小写/NFC | 不敏感；NFC/NFD 混用风险 | 敏感 | slug/路径冲突统一 NFC+casefold；同步拒绝大小写/NFC 重复 | ✅（本次验证） |
| 3 | 长路径 | `LongPathsEnabled=0`；Rust std 当前可用；外部工具需 `\\?\` | 无 260 限制 | 内部路径应用层归一化；外部工具加 `\\?\` 并注意不做 `.`/`..` | ✅（本次 Rust 探针） |
| 4 | 文件权限 | DACL：仅当前用户（可含 SYSTEM） | 0700/0600 + 复核 | 原生 API；`doctor --fix-acl`；drvfs 不采用 | ✅/📄 |
| 5 | 原子写 | temp+fsync+rename；目标被打开时可能失败（Rust 读句柄 share DELETE 可成功，但非全部进程） | 完全可行；rename 不被读句柄阻止 | 写侧有界重试 + 读侧 FILE_SHARE_DELETE；单写者 | ✅/📄 |
| 6 | 目录持久化 | 无文档化目录 fsync；`GENERIC_WRITE` 目录 Flush 可返回成功但无 durability 保证 | rename 后父目录 fsync | Linux MUST fsync 父目录；Windows 明确掉电窗口 | ✅（本次） |
| 7 | 单实例 | 独占文件锁（share mode 0）；读取 pid 需 `FileShare.ReadWrite` | flock | `daemon.lock` OS 独占锁为权威；命名 mutex 仅提示 | ✅（本次） |
| 8 | 本机 IPC | P0 契约：无 AF_UNIX，固定 loopback TCP + `.grain/token` Bearer；`ipc.mode=auto` → `http`，`socket` 启动失败可操作 | AF_UNIX 0600 + `SO_PEERCRED`；`socket` 模式路径超长失败可操作 | Linux 用 AF_UNIX；Windows P0 用 loopback+Bearer，AF_UNIX 延后（残余：同用户进程可读 token，见 §6.1） | ✅（实现/测试对齐） |
| 9 | 文件监听 | 递归监听可用；目录 rename 事件有新路径；无 inotify 上限 | notify 递归；inotify 上限；目录 rename 事件可能带旧路径 | notify 9 Recursive + 应用层过滤；`MaxFilesWatch`/ENOSPC 降级轮询；定期对账 | ✅/📄 |
| 10 | 守护进程 | DETACHED_PROCESS/CREATE_NEW_PROCESS_GROUP；无 SIGTERM | setsid；SIGTERM；进程组 | 退出以 stdin EOF/信号组合；子进程用 Job Object/进程组 | ✅/📄 |
| 11 | git 同步 | git 2.55；EOL 默认行为因安装而异 | git 2.34；日期格式不同 | `-c core.autocrlf=false -c core.eol=lf` + `.gitattributes`；RFC3339 解析；杀树 | ✅（本次 EOL 探针） |
| 12 | 系统钥匙串 | Credential Manager 可用 | WSL/headless 无 Secret Service | 探针 2–3 s + 降级进程内；只作缓存；如实报告 | ✅/📄 |
| 13 | 加密/zip | 格式一致；zip 确定性跨平台 sha256 相同 | 同左 | 确定性 zip 显式固定时间/权限/顺序；读端 Zip64 | ✅/📄 |
| 14 | 交叉构建/发布 | Windows 原生 Rust 当前未安装；可用 WSL 交叉产出 | Rust 1.100.1；三 target/链接器齐全；交叉冒烟通过 | CI：Windows 原生 + Linux 原生（musl/gnu）+ 交叉辅助；单二进制 | ✅（本次交叉冒烟） |
| 15 | 性能测量 | 计时粒度 0.5–1.5 ms；16 核 | WSL 4 核；计时正常 | bench 批量自适应采样；两平台同核数/同缓存条件；§9.1 预算按平台分别锁 | 📄/需 P0 |
| 16 | MCP | 无 SIGTERM；HTTP/stdio 可用 | SIGTERM；HTTP/stdio 可用 | stdin EOF 优雅关闭；HTTP 强制头/旧客户端拒绝两端都测 | ✅/📄 |

---

## 5. 双平台验收与 CI 矩阵

### 5.1 构建/发布矩阵

| 目标 | 构建环境 | 命令/产物 | 验收 |
|---|---|---|---|
| Windows x64（GNU） | Windows 11 / WSL 交叉 | `cargo build --release --target x86_64-pc-windows-gnu` → `grain.exe` | 启动/daemon/CLI/MCP e2e；本次交叉冒烟已通 |
| Windows x64（MSVC，可选） | Windows 11 + VS Build Tools | `--target x86_64-pc-windows-msvc` | 生产建议；CI 冒烟 |
| Linux x64（gnu） | Ubuntu 22.04/ext4 | `--target x86_64-unknown-linux-gnu` | 全量 e2e；系统 git |
| Linux x64（musl） | Ubuntu 22.04 | `--target x86_64-unknown-linux-musl` | 静态产物冒烟；本次冒烟已通 |
| 发布物 | CI | `grain-windows-x64.zip` / `grain-linux-x64[-musl].zip` | 版本/协议一致、无安装器 |

**CI 门禁**：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo deny check`、单元/集成、双平台 e2e、MCP 两端、崩溃注入、`grain bench` 基线对比（按 `architecture.md` §11）。

### 5.2 测试矩阵（按平台重点）

| 测试域 | Windows 11 原生（NTFS） | Linux x64（ext4） | 备注 |
|---|---|---|---|
| 单实例/启动/退出 | 跨会话同时启动、崩溃残锁、daemon ensure/stop | flock 并发、SIGTERM/进程组 | 验收 1/26 |
| 文件/路径 | 大小写不敏感、NFC/NFD、保留名、长路径、非 ASCII、ACL 收紧 | 大小写敏感、长路径、符号链接逃逸、0700/0600 | 验收 11/19/20 |
| 原子写/掉电 | 目标被编辑器打开时重试；目录 fsync 降级；掉电窗口 | 父目录 fsync；rename 覆盖打开文件 | 验收 1–5/22、R21 |
| 监听/漂移 | 递归监听、目录 rename、忽略规则、快扫对账 | inotify 上限触发降级、`/mnt` 拒绝、rename 旧路径映射 | R17 |
| 检索/索引 | 50k 建库/查询/段合并/Count | 同上（4 vCPU 需单独记录）；语义 76/76 已证明 | 验收 27、§9.1 |
| 密码库/钥匙串 | Credential Manager 可用/不可用降级、ACL | 无 Secret Service → 降级；进程内 TTL | 验收 7 |
| 备份/分享 | 2 GiB 卷、确定性 zip、Zip64 读、路径大小写/NFC 拒绝 | 同左；跨平台 sha256 一致 | 验收 16 |
| git 同步 | autocrlf/EOL、长路径、进程树、凭据 | git 2.34 日期解析、进程组、`/mnt` 拒绝 | 验收 8、R23 |
| MCP | HTTP/stdio、无 SIGTERM、旧客户端拒绝、强制头 | HTTP/stdio、SIGTERM、stdio EOF | 验收 10 |
| 性能/RSS | 16 核基准；批量采样；Windows commit 口径 | 4 核基准；VmRSS；同条件对照 | §9.1 |

### 5.3 P0 双平台专项验证（12 项；#1/#2 已在 preflight 完成）

1. Windows 原生 Rust 工具链安装 + Windows 目标原生构建（不能只靠 WSL 交叉）。
2. 交叉构建矩阵 `windows-gnu`/`linux-gnu`/`linux-musl` + 三产物冒烟（本次已完成最小冒烟，需换成 Grain）。
3. Windows ACL：默认 11 项收紧到 1 项、非 ASCII/长路径、`doctor --fix-acl`。
4. Windows 原子写：目标被 Rust/Go/编辑器/杀软句柄打开时的重试；目录 fsync 降级；掉电窗口记录。
5. Windows 本机 IPC：P0 契约固定 loopback TCP + `.grain/token` Bearer（无 AF_UNIX），`ipc.mode=auto`→`http`、`socket` 启动失败可操作；Linux AF_UNIX 0600 + same-uid；两端各自补 CLI/IPC 读写测试。跨会话单实例仍用 daemon.lock 验证。
6. Linux inotify 上限降级（人为压低 `max_user_watches`）与 `/mnt` 拒绝；目录 rename 映射。
7. Windows↔Linux git 往返：EOL 保持 LF、时间格式解析、进程树超时、失败可操作。
8. 钥匙串：Windows set/get/delete；WSL/headless 降级；`vault status` 如实报告；不落明文。
9. MCP HTTP/stdio 双端：强制头、旧客户端拒绝、Windows 无 SIGTERM、stdio EOF、GET/DELETE 405。
10. 崩溃/掉电矩阵：两平台各自 kill -9/掉电；审计轮转/末行半行；SQLite 残留 WAL；分享构建；备份 replace。
11. 8 MiB 正文 + 20 MiB MCP / 32 MiB IPC：两平台往返；控制字符拒绝。
12. 50k 设计 schema bench：两平台（同核数/同缓存条件下）体积/建库/查询/RSS；Windows 批量采样。

---

## 6. 风险与结论

### 6.1 Windows 侧风险（都有对策，需 P0 验证）

1. **打开句柄下 rename/替换冲突**：编辑器/杀软/Go 默认读者可能挡住；写侧必须有界重试 + 读侧 `FILE_SHARE_DELETE`；单写者降低概率。
2. **默认 ACL 很松**：11 个访问项、Everyone 可读；必须原生 DACL 收紧并复核；服务/SYSTEM 场景要单独加 ACE。
3. **目录 fsync 无保证**：`GENERIC_WRITE` 目录 Flush 可能“成功”但无 durability 语义；只能记录掉电窗口并靠恢复状态机。
4. **本机 IPC 差异**：Windows P0 无 AF_UNIX，使用 loopback TCP + `.grain/token` Bearer；同用户本机进程可读 token（与 §8.1 威胁模型一致），AF_UNIX 延后到后续版本；`ipc.mode=socket` 在 Windows 必须启动失败并给出可操作原因，不得静默回退。
5. **无 SIGTERM**：优雅关闭以 stdin EOF/HTTP 停止为准，不能依赖信号；MCP/代理/测试都要按此写。
6. **长路径外部工具**：Rust 进程内可用，但 `icacls`/cmd 等需要 `\\?\`；`\\?\` 不做归一化，调用前要应用层归一化。
7. **计时粒度 0.5–1.5 ms**：单次计时无意义；bench 必须批量采样并记录 OS/核数。

### 6.2 Linux/WSL 侧风险

1. **`/mnt/*` 不可用**：inotify 0 事件、AF_UNIX EOPNOTSUPP、权限假 777；数据目录必须 ext4（架构已写）。
2. **钥匙串不可用**：WSL/headless 无 Secret Service；只能进程内会话；重启需重新解锁（不承诺持久会话）。
3. **inotify 上限**：1,048,576 watches/8,192 instances；大库需捕获 `MaxFilesWatch`/ENOSPC 并降级轮询。
4. **WSL 资源默认较小（4 核/8 GB）且 git 较老（2.34）**：CI 性能/日期解析要按此覆盖；真实 Linux 生产环境另测。

### 6.3 结论

- **双系统可落地**：本次现场探针 + 历史 spike 证据未发现 Windows/Linux 之间的阻塞性差异；架构 v2.1 已把已知差异写进契约（数据目录、路径冲突、ACL、锁、IPC、监听、EOL、钥匙串、目录 fsync）。
- **不能承诺**：Windows 掉电下目录项/最后事务零丢失；WSL 无钥匙串仍能持久免解锁；`/mnt/*` 可用；无 SIGTERM 的优雅信号关闭；Windows 单次计时精度。以上均已在架构/可行性报告中列为残余风险。
- **放行建议**：§5.3 的 #1/#2 已在 preflight 批次完成，其余双平台专项验证在 P0 内补（见 `docs/preflight-report.md` §6.2）；性能数字以两平台同条件 bench 为准。

### 6.4 P0 closeout 复测结论（2026-12-05，`p0-closeout`）

> 注：以下为 `p0-closeout` 历史结论（REP `win-dev-01` / `wsl2-dev-01`）；`p0-residual-hardening` 的最终复测见 §6.5（startup 已达标、8 MiB 峰值仍未达暂定预算）。跨 REP 数字仅信息性，不得与 §6.5 混比。

- **daemon 50k 稳态 RSS**：Windows 真实进程 39.31 MB；Linux/WSL2 ext4 58.25 MB（`M_ARENA_MAX=1` + spawn env；默认 arena 下 84–86 MB）。两者均 ≤80 MB ✅。根因与修复见 `openspec/changes/p0-closeout/design.md` D2 与 `preflight/results/p0-closeout/prevalidation/rss-feasibility.json`。
- **startup→`/health.ready`**：Windows daemon 启动中位 1528.6 ms（3 轮 605.6/1528.6/1591.7）、Linux 内部启动中位 522 ms（5 轮 490–1404），均超 §9.1 300 ms 目标，保留 ❌；测量含 PowerShell/进程创建等外部因素时以原始 JSON 为准，未放宽目标。
- **CLI 热态**：Windows 33.11 ms、Linux 4.79 ms（20 次端到端命令中位），均 ≤50 ms ✅；该口径含 CLI 进程启动，不可与查询 p50/p95 混用。
- **真实 daemon MCP**：产品 daemon `/mcp` 18/18 断言通过（stateless、强制头、旧版本拒绝、无 session、401、tools list/call、GET/DELETE 405）；token 值未落证据。
- **8 MiB 合法正文内存放大**：Linux 实测写入后 VmRSS 单 token 8 MiB ≈142 MB；多 token 1/2/4/8 MiB ≈185/321/618/1044 MB（`preflight/results/p0-closeout/rss/body-memory-linux.json`）。8 MiB 契约未改，该现象**不并入** idle 稳态预算；作为残余风险记录，后续优化。
- **环境阻塞（未验证，不伪造）**：原生 Linux x64（非 WSL2）与 Windows 第二交互会话/RDP 单实例在本机不可得，分别见 `preflight/results/p0-closeout/ci/native-linux.json` 与 `ci/windows-cross-session.json`。
- **双平台门禁**：Windows 本地矩阵 10/10 pass；Linux/WSL2 ext4 在 `/root`（非 `/mnt`）复跑 fmt/clippy/test/e2e/gnu+musl build 全绿；证据 `preflight/results/p0-closeout/ci/`。

### 6.5 `p0-residual-hardening` 最终复测（2026-12-06，冻结树）

> 本节登记当前 change 的最终测量结果（REP、证据路径）；§6.4 的 `p0-closeout` 数字保留为**历史记录**（口径/REP 不同，跨 REP 仅信息性，不得混比）。证据根：`preflight/results/p0-residual-hardening/`（索引见其 `README.md`）。

- **startup 达标（daemon 内部口径，冻结树二进制）**：50k 合成语料、5 轮中位——REP `win11-dev-01` **292.40 ms**（binary sha256 `993f30ff…`；样本 1447.78/292.40/286.14/362.76/280.90，round-1 为 drifted-dir/冷对账离群）、REP `wsl2-ubuntu2204-dev-01` **163.422 ms**（binary sha256 `c4f7cfe3…`；样本 163.42/701.50/535.33/123.41/126.47，round 2/3 为 WSL2 process-start jitter），均 ≤300 ms；**expected threshold 达标、不改标 actual threshold**（无需校准）。优化 A+B+C（ACL verify、启动索引修复只读 path、recovery 抽样只读）系列 Windows 430.77→398.01→329.95 ms、Linux baseline 258.20 ms，最终取上述冻结树重测值。外部 CLI 时间（Windows 508.64 ms / Linux 458 ms）仅辅助、不与预算比较。测量复用同一 prepared 数据目录（Windows rowCount 50420、Linux notes 50085，≤0.9% harness probe notes；非 `-Fresh`）、中间/污染轮次保留在 `rss/` 但不进 summary。证据 `rss/windows-daemon{,-baseline,-opt-a,-opt-ab}.json`、`rss/linux-daemon{,-baseline}.json`、`startup/profile.md`。§6.4 的 Windows 1528.6 ms 为 CLI 外部历史数字，仅历史记录。
- **§9.1 其余 50k 指标复测均达 expected**：稳态 RSS **42.04 MB**（Windows，WorkingSet64）/ **48.01 MB**（WSL2，VmRSS）≤80；CLI 热态 **33.56 / 5.5 ms** ≤50；查询 p50 **1.2499 / 1.3521 ms** ≤5、p95 **6.3828 / 6.7434 ms** ≤20；insert/rebuild 代理 **4595 / 5190 ms** ≤30000；index/语料 **1.4751×** ≤2.0。证据 `rss/*-daemon.json`、`bench/{windows,linux}-50000-rep{1,2,3}.json`、`bench/section91-before-after.md`。历史 `p0-closeout` 数字为跨 REP，`bench/baseline-compare-*.txt` 判为 `informational-cross-rep`（0 reusable-history、0 pass/fail）；本次 after 数字作为新基线待 commit 后登记。**顺带实测的二进制期望门槛未达（未修复）**：Windows release **16.87 MiB**（≤36 MB ✅）、Linux gnu release **17.75 MiB > 14 MB expected ❌**（musl 静态产物另计）——信息性记录，非本 change 三项 delta 要求（`bench/section91-before-after.md` §5）。
- **合法 8 MiB 正文写入峰值内存（未达暂定预算）**：写路径峰值、**不并入** idle 稳态预算。REP `wsl2-ubuntu2204-dev-01` 8 MiB multi（worst-token）峰值 **414.05 MB** / settled **358.29 MB**（暂定 256/128；同机 pre-change 430.78/375.30；8 MiB single 132.10/31.67）；REP `win11-dev-01` Windows WorkingSet64 近似峰值 **406.32 MB** / settled 20.67 MB（best effort，与 Linux 非 1:1 可比）⇒ **not passing pending calibration review**，不是通过项、不放宽门槛。校准材料：两项优化作为**一组同协议 A/B 实测（pre-change→final）**（整串 NFKC、削减写路径 body 拷贝；不声称逐项曲线）；根因/残余候选见 design D4 与 `bench/section91-before-after.md` §3（`memory/*.json` 只含原始样本与预算比较）；actual threshold 未认定（须按 `architecture.md` §9.1.1 四项条件评审）；8 MiB 契约未改。
- **非合成（公开）语料已完成（仅公开语料）**：同一份 curated public manifest **14 docs / 477,875 B**（CJK+EN；Gutenberg 公版、Rust Book MIT OR Apache-2.0、NASA 美国政府作品；per-doc license 记录在 `preflight/corpus/public-corpus-manifest.json`）；`sourceKind=public`、`sourceLabel`/`licenseNote` 非空；只读、内容 sha256 前后一致、核验 14/14 OK、报告断言 27/27 通过、无正文/绝对路径泄漏。指标：Windows insert **271 ms**、p50 **0.0108 ms**、p95 **0.0439 ms**；Linux insert **791 ms**、p50 **0.0077 ms**、p95 **0.0334 ms**；index/语料 **2.3445×** 仅信息性（14 篇微语料，固定 sidecar 开销占比大，**不可**与 50k 合成语料 ≤2.0× 门槛比较/判 pass-fail），不宣称代表用户私有语料或所有用户。证据 `corpus/windows-public-corpus.json`、`corpus/linux-public-corpus.json`、`corpus/public-corpus-verify.json`、`corpus/content-sha256-{before,after}.json`、`corpus/assertions.json`。
- **环境阻塞（仍为 ⚠️，不伪造通过）**：原生 Linux x64（非 WSL2）`ci/native-linux.json` = `blocked`（WSL2 不算原生）；Windows 跨会话/RDP `ci/windows-cross-session.json` = `blocked`（本机仅 1 个交互 WTS session）。复跑命令见两个 JSON 的 `reproCommands`。
- **最终门禁与 verify（已完成）**：双平台最终门禁均 **pass**——Windows `ci/windows.json`：`status=pass`，10/10 stage（smoke/fmt/fmt-mcp-e2e/clippy/clippy-mcp-e2e/test/e2e/build-release/bench/mcp-product-e2e；e2e 19/19、mcp product e2e pass，`gitHead=475e3fa`）；Linux/WSL2 ext4 `ci/linux.json`：`status=pass`，12/12 stage（含 build-musl/musl-smoke；e2e 19/19；`isWsl2=true`/`isNativeLinux=false`——**WSL2 不是原生 Linux**，原生 Linux 仍 ⚠️ blocked）。3 个 spec verify（iteration 3 最终，`verify/{local-daemon,note-store,search-index}.json`）均 **PASS、0 CRITICAL、0 warning**（round-2 的 W1–W5/W2/W5 已逐项关闭；W1 frozen-binary 由本节冻结树 startup 重测关闭，W4 门禁文档已修正）。

### 6.6 `p0-final-closure` 最终收口（2026-12-06）

> 证据根：`preflight/results/p0-final-closure/`（索引见其 `README.md`、汇总 `summary.{json,md}`）；§6.5 的 `p0-residual-hardening` 数字保留为历史记录。

- **8 MiB 写路径内存（actual-threshold 校准）**：final worst-token peak Linux **357.75 MB** / settled **41.16 MB**、Windows WorkingSet64 近似 **358.46 / 20.64 MB**；按 `docs/architecture.md` §9.1.1 记录 **actual threshold = 384 MB peak（REP 绑定，`wsl2-ubuntu2204-dev-01` / `win11-dev-01`）**，settled 保持 expected ≤128 MB 并达标；优化链：整串 NFKC+拷贝削减 → 流式 `preprocess_text` → 大正文后 `malloc_trim`；8 MiB 契约未改。
- **最终树 bench（2k/10k/50k，3 次中位）**：Windows 50k insert **4432 ms**、p50 **1.6267 ms**、p95 **8.3783 ms**、index/语料 **1.4751×**、1 段；Linux/WSL2 50k insert **5533 ms**、p50 **1.6137 ms**、p95 **8.3802 ms**、index/语料 **1.4751×**、1 段；三档均达 §9.1。
- **daemon 内部 commit p95**：Windows **93.012 ms**（31 samples）、Linux/WSL2 **192.119 ms**（30 samples），由 `index.commit.timing` 事件计算（非 MCP/CLI 往返代理）。
- **严格冷重建观察（auxiliary）**：Linux/WSL2 ext4 3/3 中位 **19.56 s**（端到端含 daemon startup/recovery，不是 §9.1 bench insertMs 预算）；Windows 50k 在 300 s CLI 等待内未完成（startup reconciliation 扫描），记录为**运维风险**，不据此改 §9.1 bench 判定。
- **原生 Linux/远端 CI**：GitHub Actions 最终 run `47618658596`（commit `cc55a2a`）全部 job success；`linux-gnu`（ubuntu-22.04 原生，kernel `Linux 6.8.0-1073-azure x86_64`、fs `ext2/ext3`）11/11 stage pass，`native-linux.json status=pass`（`isWsl2=false`/`isNativeLinux=true`）；Windows `windows-native` 10/10 stage pass（runner 默认 MSVC toolchain；e2e 19/19）；musl 构建 pass。证据 `preflight/results/p0-final-closure/ci/github-actions/`。WSL2 仍不作为原生 Linux 证据。
- **Windows 跨会话/RDP**：本机仍只有 1 个交互 WTS session，复跑探针保持 `status=blocked`；不伪造 pass。
- **延期/已知偏差**：24 h soak `deferred to P4` / not measured；Linux gnu release 17.75 MiB > 14 MB expected（Windows 16.87 MiB ✅）为信息性偏差；operator 私有语料未测、仅公开语料替代。

---

## 附录 A：本次现场探针的复跑方式

- Windows（PowerShell 7）：`Get-CimInstance Win32_OperatingSystem`、`wsl -l -v`、注册表 `LongPathsEnabled`、`Get-Acl`、`FileStream` share-mode/`File.Replace` 探针、`git -c core.autocrlf=...` checkout 字节检查。
- WSL（Ubuntu 22.04）：`uname -a`、`df -T`、`rustc/cargo --version`、`rustup target list --installed`、Python `socket(AF_UNIX)`/`fcntl.flock`/inotify ctypes/`os.fsync(dir)` 探针、`chmod`/`stat`、`git -c core.autocrlf=...`。
- Rust 交叉探针：`rustc --target x86_64-pc-windows-gnu|...-linux-gnu|...-linux-musl`，在 WSL 运行 Linux/musl 产物，通过 interop 运行 `.exe`；本次全部通过（警告 `.drective` 非阻断）。
- 说明：本次没有 Grain 实现代码，也没有在 Windows 安装 Rust；上述探针用于验证平台与工具链，不代表 Grain 端到端已通过。

## 附录 B：证据索引

- 研究证据：`E:\M\Rust\grain-research\go-feasibility-spikes\platform\REPORT.md`（锁/ACL/监听/原子写/长路径/守护进程/RSS）、`crypto\REPORT.md`（argon2/AES/keyring/zip/git）、`mcp\REPORT.md`（stdio/HTTP/跨平台）、`engine-compare-spike\REPORT.md` 及 `results\*windows*`/`*wsl*`、`search-semantics-spike\results\parity-windows-vs-wsl.json`、`rust-api-check\REVIEW*.md`。
- 设计与评估：`architecture.md` v2.1、`feasibility-report.md`（含不可达项与 P0 验证计划）。
- 外部事实：crates.io/docs.rs/releases.rs/MCP 2026-07-28 官方规范/Microsoft Learn（详见 `docs/feasibility-report.md` §2）。
