# `p1-audit-core` 验证脚本

本目录是 OpenSpec change `p1-audit-core`（审计核心 + 集成 + 验收 22）的证据采集入口。
产物写入 `preflight/results/p1-audit-core/{windows,linux}/`（生成文件，**不得手改**；复跑即覆盖）。

| 脚本 | 平台 | 产物 |
|---|---|---|
| `run-windows-evidence.ps1` | Windows 11 x64 | `results/p1-audit-core/windows/evidence.json` + `raw/` 原始日志 |
| `run-linux-evidence.py` | Linux x64 / WSL2 ext4（源码与数据目录都必须在 ext4，不得 `/mnt/*`） | `results/p1-audit-core/linux/evidence.json` + `raw/` 原始日志 |

## 证据覆盖（验收 22 / tasks 6.1–6.3）

| 场景 | 采集方式 | 证据字段 |
|---|---|---|
| 末行半行修复 + `audit.repair` | `crates/grain/tests/e2e_acceptance.rs::audit_startup_repair_and_read_queries`（真实 daemon：截断末行→启动→`daemon.log` 恰一条 `audit.repair`→`audit tail/summary` 只读→重启不重复修复） | `e2eCases[name=audit_startup_repair]` |
| 轮转各阶段崩溃恢复 | 同文件 `audit_rotation_crash_restart_keeps_fsynced_rows`（子进程用 debug-only 边界 abort 无 unwind 退出=kill -9 崩溃语义，覆盖轮转 5 个文件系统步骤；重启后每一行已 ACK 的 fsync 行仍在、链校验无损坏） | `e2eCases[name=audit_rotation_crash]`（每 step 一条） |
| 真实 kill/crash 中途（非轮转边界） | 同文件 `audit_hard_kill_during_append_is_recoverable`（父进程读取 300 条 ACK 后 `TerminateProcess`/`SIGKILL` 子进程） | `e2eCases[name=audit_hard_kill]` |
| `current` 缺失承接最后段哈希 | 同文件 `audit_missing_current_continues_from_last_segment`（真实 daemon 读取 + 核心 API 续链断言） | `e2eCases[name=audit_missing_current]` |
| 审计不可写/损坏 fail-closed | 同文件 `audit_fail_closed_ipc_doctor_and_notes_availability`（damage→daemon ready 仍 true、`audit tail/summary` 退 3 `E_IO`、`doctor` 报 `audit.damaged`/`audit.corrupt_line`、notes 读仍可用、无成功修复事件、审计文件不被改写） | `e2eCases[name=audit_fail_closed]` |
| Linux 目录 fsync 失败注入 | `cargo test -p grain-core --lib audit::tests::linux_`（`segments::fail_next_dir_fsync`，含首次 append 与轮转后目录 fsync 失败→`E_IO`/`dir_fsync_failed`） | `linuxDirFsyncInjection` |
| append p95（信息性，**不进入 §9.1**） | `audit_append_p95_and_fail_closed_probe`：`Engine::append_read_audit` 连续 40 次采样取 p95（不含调用方解密）；记录 REP + binary sha + 方法 | `auditP95` |
| 门禁回归 | `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --lib`、vault CLI e2e、完整 P0+audit e2e | `gates` |

## 复跑

Windows（本 sandbox 下测试子进程不能写 `%TEMP%`，脚本自动把 `TEMP`/`TMP` 指到工作区；正常开发机可去掉）：

```powershell
pwsh -NoProfile -File preflight/audit/run-windows-evidence.ps1
# 跳过完整 P0 e2e（仅审计相关快跑，证据不完整，不得作为收口证据）：
pwsh -NoProfile -File preflight/audit/run-windows-evidence.ps1 -SkipFullE2E
```

Linux / WSL2（源码在 ext4，例如 `/root/grain`；**不得**在 `/mnt/*` 上构建或放数据目录）：

```bash
python3 preflight/audit/run-linux-evidence.py --repo /root/grain \
  --out /mnt/e/M/Rust/grain/preflight/results/p1-audit-core/linux
```

## 注意

- 崩溃注入使用**子进程**：轮转边界注入是 `#[cfg(debug_assertions)]` 的 debug-only hook（`GRAIN_AUDIT_TEST_CRASH_ROTATION_STEP`），release 构建忽略；真实 kill 用例由父进程 `Child::kill()`（Windows `TerminateProcess`、Unix `SIGKILL`）。两者都没有 unwind/Drop/缓冲 flush，等价于验收 22 的 kill -9 崩溃语义；真实硬件掉电不自动化。
- e2e 只使用 `tempfile` 临时数据目录与空闲回环端口，不触碰用户数据。
- `auditP95` 是信息性测量（方法/REP/binary sha 一并记录），**不是** §9.1 预算或门槛；不得跨 REP 比较。
- Windows 无文档化目录 fsync：目录持久化只能 best effort（§5.11 掉电窗口），证据不宣称掉电强一致；Linux 目录 fsync 失败注入只在 Linux 证据中出现。
- 本目录脚本生成的 JSON 不得手工修改；失败/未验证项必须在证据索引 `preflight/results/p1-audit-core/README.md` 标 ❌。
