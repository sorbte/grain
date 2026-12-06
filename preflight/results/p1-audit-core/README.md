# `p1-audit-core` 证据索引

本目录是 OpenSpec change `p1-audit-core`（审计核心 + Engine/daemon/IPC/CLI/doctor 集成 + 验收 22）的验证证据根。
**生成文件不得手改**：更新请重跑 `preflight/audit/` 下的脚本。报告与结论见 `docs/p1-audit-acceptance.md`。

独立 verify 见 `verify/independent-review.md` / `verify/independent.json`（lead 重跑：audit 52/52、验收 22 e2e 7/7、workspace lib 全绿、strict validate 通过；0 CRITICAL，WARNING 如实保留）。

| 文件 | 任务 | 生成入口 | 本轮结论 |
|---|---|---|---|
| `windows/evidence.json` + `windows/raw/` | 6.1 Windows 11 x64：fmt/clippy/workspace lib/vault e2e/审计单测/验收 22 e2e/完整 e2e；append p95（信息性）；REP + binary sha + sourceFiles sha256 | `preflight/audit/run-windows-evidence.ps1` | 见下方「本轮结果」 |
| `linux/evidence.json` + `linux/raw/` | 6.2 Linux/WSL2 ext4：同一组门禁 + Linux 目录 fsync 失败注入（`audit::tests::linux_*` 2/2）；ext4 校验（拒绝 `/mnt/*`）；WSL2 标记 | `preflight/audit/run-linux-evidence.py`（WSL2/ext4 内运行） | 见下方「本轮结果」 |

## 本轮结果（由 evidence.json 汇总）

**总判定：`windows/evidence.json.allPassed = true` 且 `linux/evidence.json.allPassed = true`（两平台全部门禁与验收 22 e2e 通过）。**

| 项目 | Windows 11 x64（`win11-dev-01`） | Linux x64（`wsl2-ubuntu2204-dev-01`，ext4，`wsl2=true`） |
|---|---|---|
| `git.head` / `dirty` | `6e7a22a` / true（未提交工作区，provenance 另见 `sourceFiles` sha256） | 同左 |
| `cargo fmt --all --check` | ✅ exit 0 | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0 | ✅ exit 0 |
| `cargo test --workspace --lib`（汇总） | ✅ 615 passed / 0 failed | ✅ 611 passed / 0 failed |
| `cargo test -p grain-core --lib audit::` | ✅ 52 passed / 0 failed | ✅ 54 passed / 0 failed（含 2 个 Linux-only 目录 fsync 注入） |
| Linux 目录 fsync 失败注入（仅 Linux） | 不适用（Windows 无文档化目录 fsync） | ✅ 2/2 |
| `cargo test -p grain --test vault_cli_e2e` | ✅ 2/2 | ✅ 2/2 |
| 审计 e2e（验收 22，真实 daemon+IPC） | ✅ 10/10 case | ✅ 10/10 case |
| 完整 e2e（P0 19 + 审计 10） | ✅ 29/29 | ✅ 29/29 |
| append p95（信息性，40 样本，非 §9.1 预算） | 🧮 6.279 ms | 🧮 167.382 ms（WSL2 ext4 上更慢；仅信息性、不跨 REP 比较） |
| 轮转崩溃恢复覆盖步骤 | step 1–5 全部：acked=retained（856/856、856/856、1712/1712、1712/1712、1712/1712） | 同左 |

关键 e2e 明细（两平台一致通过）：`audit_startup_repair`（truncatedBytes=256、repairEvents=1、tail 只留完整行、重启幂等）、`audit_rotation_crash` step1–5、`audit_hard_kill`（acked=300/retained=300，`TerminateProcess`/`SIGKILL`）、`audit_missing_current`（records=4、tailLines=4）、`audit_fail_closed`（tail/summary/doctor 均 exit 3 且 codes=`audit.damaged`/`audit.corrupt_line`、notes exit 0）、`audit_append_p95`（probe=E_IO）。

验收 22 字段映射（见 `evidence.json.acceptance22`）：`half_line_repair_and_audit_repair`、`rotation_crash_keeps_fsynced_rows`、`real_hard_kill_recoverable`、`missing_current_carries_chain`、`audit_unwritable_fail_closed`、`linux_directory_fsync_injection`、`audit_append_p95_informational`，两平台均为 pass/measured（Windows 的 `linux_directory_fsync_injection` 为 `not_applicable_on_windows`，由 Linux 证据覆盖）。



### 供 `p1-secrets-agent` 对齐的公开 API（task 2.3）

```rust
// crate::grain_core::audit
pub enum AuditChannel { Cli, Mcp, Agent(String), Share }
pub enum AuditOp { Read, Resolve, MergeRead, SnapshotRead }
pub enum AuditResult { Ok, Denied, Error }

impl Engine {
    /// 成功 = 完整行已写 + 文件已 fsync（Linux 新建/轮转后父目录也 fsync）；
    /// 失败 = E_IO（disk_full / dir_fsync_failed / audit_damaged / audit_unavailable），
    /// 调用方 MUST NOT 返回明文。所有 channel 同一语义。
    pub fn append_read_audit(&self, channel: AuditChannel, entry: &str,
                             op: AuditOp, result: AuditResult) -> Result<()>;
    pub fn audit_status(&self) -> AuditStatus;
    pub fn audit_tail(&self, limit: Option<usize>) -> Result<AuditTail>;       // 默认 100、上限 1000
    pub fn audit_summary(&self, since: Option<&str>) -> Result<AuditSummary>;  // IPC since?；CLI 不暴露
    pub fn audit_verify(&self) -> Result<AuditChainReport>;
    pub fn announce_audit_repair(&self) -> bool;   // 仅 daemon：sink 安装后、ready 前调用一次
}
```

- `entry` 只接受数据目录内规范化相对路径（`notes/`/`secrets/`/`shares/` 前缀；无控制字符、无 `..`/绝对路径、≤1024 B）；不写 title/字段/正文/明文。
- 接线点（`p1-secrets-agent` 的 change 实现）：`secret_get`（`cli`/`mcp`/`mcp-agent-<label>`）、`secret_resolve` 逐条（`resolve`）、`vault get`（`cli`）、分享合并 `merge_read`/快照 `snapshot_read`（`share`）。每次返回明文前先 `append_read_audit`；`Err` 直接返回 `E_IO` 且不返回明文；真实 secret 读取 fail-closed e2e 在其 change 验证。
- 本 change 用测试探针/真实 daemon 证明 API 语义（`audit_append_p95` 的 `probe=E_IO`、`audit_fail_closed` 的 `notesExit=0`、单测注入写/同步/回滚/目录 fsync 失败）。

## 复跑命令

Windows（本 sandbox 下测试子进程不能写 `%TEMP%`，脚本自动把 `TEMP`/`TMP` 指到工作区；clippy 用已安装 GNU 工具链 + 隔离 target 规避 sandbox 的 MSVC/GNU 混用）：

```powershell
pwsh -NoProfile -File preflight/audit/run-windows-evidence.ps1
# 快速冒烟（跳过完整 e2e，证据不完整，不得用于收口）：
pwsh -NoProfile -File preflight/audit/run-windows-evidence.ps1 -SkipFullE2E
```

Linux / WSL2（源码、target 与临时数据目录都必须在 ext4，例如 `/root/grain`；**不得 `/mnt/*`**）：

```bash
python3 preflight/audit/run-linux-evidence.py --repo /root/grain \
  --out /mnt/e/M/Rust/grain/preflight/results/p1-audit-core/linux
```

## 证据分级与注意

- ✅ = 本轮实际运行并生成 JSON/日志；❌ = 未验证/失败；📄 = 报告文字；🧮 = 推算。`evidence.json.allPassed` 为总判定。
- 崩溃注入：轮转边界为子进程 debug-only abort（无 unwind/Drop/缓冲 flush，等价 kill -9 崩溃语义，确定性覆盖 5 个文件系统步骤）；另有父进程真实强杀（Windows `TerminateProcess` / Unix `SIGKILL`）用例覆盖非边界 kill。真实硬件掉电不自动化。
- Windows 无文档化目录 fsync：目录持久化 best effort（§5.11 掉电窗口），证据只证明进程崩溃一致，不宣称掉电强一致；目录 fsync 失败注入只在 Linux 证据中。
- Linux 证据来自 WSL2 Ubuntu 22.04（ext4，`wsl2=true`，不是原生 Linux；见 `preflight/p0-bench/REP.md`）；原生 Linux runner 需按同脚本复跑。
- `auditP95` 是信息性测量（方法/REP/binary sha 一并记录），不进入 §9.1 门槛、不跨 REP 比较。
- `evidence.json` 记录 `git.head/dirty`、`binary.sha256`、`sourceFiles`（19 个审计/集成文件 sha256）作为本轮源码 provenance；源码变更后需重跑刷新。
- 本目录 JSON 由 `preflight/audit/` 脚本生成；手工修改会被后续复跑覆盖，且违反证据规则。
