# P0 前置平台探针汇总（Windows 11 / WSL2 Ubuntu 22.04）

生成日期：2026-12-05。原始数据：
- `platform-windows.json`（Windows 11，pwsh 7.7）
- `platform-linux.json`（WSL2 Ubuntu 22.04.5，ext4 + `/mnt/e` drvfs）

## 环境与工具链

| 项 | Windows 11 | WSL2 Ubuntu 22.04 |
|---|---|---|
| OS | Windows 11 专业版 build 26100，x64 | Ubuntu 22.04.5 LTS，kernel 5.15.167.4-microsoft-standard-WSL2 |
| CPU / 内存 | 16 逻辑核 / 31.9 GB | 4 vCPU / 7.9 GB |
| 文件系统 | NTFS（C/D/E） | ext4（`/`、`/tmp`）；`/mnt/e` = 9p drvfs |
| Rust | ✅ 1.100.1（x86_64-pc-windows-gnu，rustup 用户安装；`%USERPROFILE%\.cargo\bin`，未改 PATH） | ✅ 1.100.1；targets：windows-gnu、linux-gnu、linux-musl；linkers：gcc、mingw-w64、musl-gcc |
| Git | 2.55.0.windows.5 | 2.34.1 |
| 长路径 | `LongPathsEnabled=0` | 无 260 限制 |
| 钥匙串 | Credential Manager 可用（历史证据） | 无：`DBUS_SESSION_BUS_ADDRESS` 指向不存在的 `/run/user/0/bus` |
| inotify | 不适用 | `max_user_watches=1048576`、`max_user_instances=8192` |

## 探针结果

| # | 项目 | Windows 11 | Linux ext4 | `/mnt/e` drvfs |
|---|---|---|---|---|
| 1 | 大小写敏感 | ❌ 不敏感（`caseprobe` 可见） | ✅ 敏感 | ❌ 不敏感 |
| 2 | 原始 LF 保留 | ✅ `61 0A 62 0A` | ✅ `610a620a` | ✅ `610a620a` |
| 3 | AF_UNIX bind | ✅ 成功；二次 bind 失败；close 后 socket 文件删除 | ✅ 成功 | ❌ `EOPNOTSUPP(95)` |
| 4 | 文件锁 | ✅ 独占 share-mode 锁（第二独占 open 失败）；pid 读取需 `FileShare.ReadWrite` | ✅ flock | ✅ flock（9p 语义不可靠） |
| 5 | 目标打开时替换 | ⚠️ `File.Replace` 失败（sharing violation）；Rust `fs::rename` 对 Rust 读句柄成功（share DELETE） | ✅ rename 成功 | ✅ rename 成功 |
| 6 | 目录 fsync | ⚠️ `File::open(dir).sync_all()` → `PermissionDenied(5)`；`GENERIC_WRITE` 目录 Flush 返回 True 但无 durability 保证 | ✅ `fsync(dirfd)` OK | ✅ 系统调用 OK（9p 不保证） |
| 7 | 长路径（Rust std / .NET） | ✅ Rust 310 字符成功；.NET（pwsh 7）340 字符成功；`LongPathsEnabled=0` | ✅ 282 字符成功 | — |
| 8 | 默认 ACL | 新目录 `Get-Acl` 11 个访问项（历史：10 个继承 ACE、Everyone 可读） | 0700/0600 + stat 复核 | ❌ `chmod 600` 后 stat 仍 777 |
| 9 | 文件监听 | 历史：recursive 监听可用；延迟中位 0、最大 1745µs | ✅ inotify 收到事件（历史延迟中位 54µs） | ❌ 无事件 |
| 10 | git EOL | `autocrlf=true` → CRLF；`.gitattributes * text eol=lf` → LF | 同左 | — |

## 本次额外工具链冒烟

- WSL 交叉编译（Rust 1.100.1）：
  - Linux gnu：动态 ELF，运行 OK；
  - Linux musl：static-pie，运行 OK；
  - Windows gnu：PE32+，在 Windows 上运行 OK（WSL interop）。
  - 体积：4.49 MB / 4.64 MB / 5.29 MB（最小 hello，debug_info 未 strip）。
- Windows 原生 Rust 冒烟：`rustc 1.100.1 (x86_64-pc-windows-gnu)` + mingw-w64（`E:\msys64\ucrt64\bin`）编译并运行 `hello.exe` 成功（5.1 MB，未 strip）。
- 交叉编译 windows-gnu 时出现 `corrupt .drectve at end of def file` 警告；产物可运行，属非阻断告警。

## 判读（进入 P0 前）

1. **数据目录**：Windows 本地 NTFS；Linux 必须 ext4；`/mnt/*` 禁用于数据目录（AF_UNIX/inotify/权限全部不可靠）。
2. **Windows 写路径**：保留 temp+fsync+rename + 有界重试；读侧 `FILE_SHARE_DELETE`；不要因为 Rust 读句柄可以成功就取消重试（编辑器/杀软/其他进程可能不共享 DELETE）。
3. **目录 fsync**：Linux 必须做父目录 fsync；Windows 只能降级并明确掉电窗口（已写入架构 R21）。
4. **单实例**：Windows 用 `daemon.lock` 独占文件锁；读取 pid 的第二句柄必须用 `FileShare.ReadWrite`。
5. **git**：两平台都必须显式 `core.autocrlf=false`/`eol=lf` + 根 `.gitattributes`；Windows git 2.55 与 WSL git 2.34 的时间格式不同，必须 RFC3339 解析。
6. **钥匙串**：Windows 可用；WSL/headless 不可用，只能进程内会话。
7. **性能测量**：Windows 计时粒度 0.5–1.5 ms（历史），bench 必须批量自适应采样；WSL 4 vCPU 与 Windows 16 核不能直接横向比较。

## 复跑

```powershell
# Windows（pwsh 7）
pwsh -NoProfile -File preflight\platform\probe_windows.ps1
# WSL/Linux
wsl -d Ubuntu-22.04 -- bash /mnt/e/M/Rust/grain/preflight/platform/probe_linux.sh
```
