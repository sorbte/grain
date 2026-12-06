# P1 审计核心（`p1-audit-core`）验收报告

> 变更：`openspec/changes/p1-audit-core`（审计行格式 v1/哈希链/轮转/崩溃修复/只读查询与 fail-closed API）。
> 本报告是验证记录，不是设计事实源；契约以 `docs/architecture.md` §5.7/§7.4/§7.7/§10.1–§10.3/§11.2 为准。
> 原始证据索引：`../preflight/results/p1-audit-core/README.md`。
>
> **独立 verify（2026-12-06，lead）**：`cargo test -p grain-core --lib audit::` 52/52、验收 22 e2e 7/7、workspace lib 全绿、`openspec validate --strict` 通过；双平台 evidence `allPassed=true`。0 CRITICAL，WARNING（WSL2 非原生 Linux、真实掉电未测、debug crash hook、secrets fail-closed e2e 留给下一 change）见 `preflight/results/p1-audit-core/verify/independent-review.md`。

## 1. 交付范围

- 审计核心模块：`crates/grain-core/src/audit/`（v1 行格式与哈希链、fail-closed 追加、轮转与崩溃恢复、启动末行修复、损坏/空洞校验、`tail`/`summary`/`verify`）。
- Engine 集成：`Engine::open_with_settings` 打开审计并完成启动修复；`append_read_audit`（fail-closed 明文读取前审计）、`audit_status/audit_tail/audit_summary/audit_verify/announce_audit_repair`。
- daemon：event sink 安装后、发布 `ready` 前写结构化 `audit.repair` 事件（`daemon.log`）；审计 fail-closed 只记 WARN，不改变全局 `ready`/`degraded`。
- IPC：`audit.tail` 实现（原占位）+ 新增 `audit.summary`（`IPC_METHODS` 39）；参数/结果 camelCase 且不返回 hash/prev_hash。
- CLI：`grain audit tail [--limit] [--json]`、`grain audit summary [--json]`（只读；退出码 2/3；summary 人类输出固定非防篡改声明）；`skill`/`kb_man` 手册同步。
- doctor：普通检查报缓存 fail-closed 状态（`audit.damaged`）；`--deep` 用全量校验报 `audit.corrupt_line`/`audit.chain_gap`/`audit.rotation_anomaly`；不自动修复；编号空洞/正常轮转 chain-start 未验证不报。
- 验证：单元/集成/真实 daemon e2e、双平台证据（Windows 11 x64；Linux x64/WSL2 ext4）。

## 2. 验收 22 映射

| 验收 22 要求 | 实现/验证 | 证据 |
|---|---|---|
| 轮转中途 kill -9 后重启可读 | 真实子进程在轮转 5 个文件系统步骤边界以无 unwind 方式退出（等价 kill -9），重启后每一行已 ACK 的 fsync 行仍在、按编号可读 | `results/p1-audit-core/{windows,linux}/evidence.json` → `e2eCases[name=audit_rotation_crash]` |
| 链校验只报空洞、不丢已 fsync 行 | 轮转崩溃/编号空洞/正常轮转 chain-start 未验证不算损坏；`doctor --deep` 不产生 `audit.corrupt_line`/`audit.chain_gap`；单元测试覆盖损坏后继续读、holes 报告 | e2e `audit_rotation_crash` + `grain-core` 单测 `audit::verify_*` |
| 末行半行被截断并记录 `audit.repair` | 真实 daemon：截断末行→启动→`daemon.log` 恰一条 `audit.repair{segment,truncatedBytes,reason=partial_tail}`；`audit tail` 只保留完整行；重启不重复修复；完整 JSON 缺换行补换行不算修复 | e2e `audit_startup_repair`；单测 `audit::repair_*` |
| 审计不可写时密码读取 fail-closed | append 失败（磁盘满 `disk_full`/目录 fsync `dir_fsync_failed`/损坏/回滚失败）→ `E_IO`、无明文；测试调用方探针证明失败不返回明文；daemon 仍 ready、notes 读取不受影响；`audit tail/summary` 损坏时 `E_IO` | e2e `audit_fail_closed` + `audit_append_p95`（probe=E_IO）；单测注入写/文件同步/回滚/目录 fsync 失败 |

补充证据：`current` 缺失承接最后段哈希（`audit_missing_current`）；真实强杀（父进程 `TerminateProcess`/`SIGKILL`）恢复（`audit_hard_kill`）；Linux 目录 fsync 失败注入 2/2（`audit::tests::linux_*`）。

## 3. 公开 API（供 `p1-secrets-agent` 对齐）

```rust
// grain_core::audit 公开类型
pub enum AuditChannel { Cli, Mcp, Agent(String), Share }        // cli | mcp | mcp-agent-<label> | share
pub enum AuditOp { Read, Resolve, MergeRead, SnapshotRead }     // read | resolve | merge_read | snapshot_read
pub enum AuditResult { Ok, Denied, Error }                      // ok | denied | error

impl Engine {
    /// 成功 = 完整行已写入 + 文件已 fsync（Linux 新建/轮转后父目录也 fsync）；
    /// 失败 = E_IO，调用方 MUST NOT 返回明文。所有 channel 同一语义。
    pub fn append_read_audit(&self, channel: AuditChannel, entry: &str,
                             op: AuditOp, result: AuditResult) -> Result<()>;
    pub fn audit_status(&self) -> AuditStatus;
    pub fn audit_tail(&self, limit: Option<usize>) -> Result<AuditTail>;
    pub fn audit_summary(&self, since: Option<&str>) -> Result<AuditSummary>;
    pub fn audit_verify(&self) -> Result<AuditChainReport>;
    pub fn announce_audit_repair(&self) -> bool;   // daemon only, once before ready
}
```

- `entry` 只允许数据目录内规范化相对路径（`notes/`/`secrets/`/`shares/` 前缀；无控制字符、无 `..`/绝对路径、≤1024 B），不写 title/字段/正文/明文。
- 失败 `context.reason`：`disk_full`（磁盘满）、`dir_fsync_failed`（Linux 目录同步失败）、`audit_damaged`（当前段损坏/不可安全修复）、`audit_unavailable`（回滚失败/审计未打开）；均为 `E_IO`。
- `p1-secrets-agent` 的 `secret_get`/`secret_resolve`/`vault get`/`merge_read`/`snapshot_read` 必须在返回明文前调用 `append_read_audit`，失败即 `E_IO` 且不返回明文；真实 secret 读取 fail-closed e2e 在其 change 验证（本 change 用测试探针证明 API 语义）。

## 4. 验证命令与结果

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ Windows 与 Linux 均 0 warning（Windows 侧用 GNU 工具链+隔离 target 规避 sandbox 的 MSVC/GNU 混用） |
| `cargo test --workspace --lib` | ✅ Windows 615 passed / 0 failed；Linux 611 passed / 0 failed（汇总；含本 change 新增审计单测 52/54） |
| `cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture` | ✅ 29/29（P0 19 + 审计 10，含轮转 5 步）；Windows 与 WSL2/ext4 均通过 |
| `cargo test -p grain --test vault_cli_e2e` | ✅ 2/2（vault 回归） |
| `cargo test -p grain-core --lib audit::` | ✅ Windows 52 passed / 0 failed；Linux 54 passed / 0 failed（含 2 个 Linux-only 目录 fsync 注入） |
| `cargo test -p grain-core --lib audit::tests::linux_`（Linux） | ✅ 2/2 目录 fsync 注入 |
| append p95（信息性，非 §9.1 预算） | Windows `6.279 ms`、Linux/WSL2 `167.382 ms`（各 40 样本；记录 REP/binary sha/方法，不跨 REP 比较） |

证据 JSON：`windows/evidence.json` / `linux/evidence.json`（两平台 `allPassed=true`；`git.head=6e7a22a`，`dirty=true`，`sourceFiles` 记录 19 个审计/集成文件 sha256；REP 分别为 `win11-dev-01` 与 `wsl2-ubuntu2204-dev-01`，Linux `wsl2=true`/ext4）。精确数字、原始日志与逐项状态见 `../preflight/results/p1-audit-core/README.md`；生成文件不得手改。

## 5. 未验证 / 残余风险（如实标注）

- ❌ 真实硬件掉电/断电不自动化：Windows 无文档化目录 fsync（§5.11 掉电窗口，进程崩溃一致性有证据，掉电目录项持久性不承诺）；Linux 目录 fsync 降低窗口但不消除。
- ❌ `p1-secrets-agent` 的真实 `secret_get`/`vault get` 明文读取 fail-closed e2e 不在本 change（其读取路径尚未实现）；本 change 以测试调用方/探针证明 append 语义，并在其 change 验证真实路径。
- ⚠️ Linux 证据来自 WSL2 Ubuntu 22.04（ext4，`wsl2=true`，不是原生 Linux；见 `preflight/p0-bench/REP.md`）；原生 Linux CI runner 需按同脚本复跑。
- ⚠️ §10.2「审计不可写 → `/health.state=degraded`」在本 change 只做审计 fail-closed，**不改变全局 health 状态机**（架构已澄清并记录，统一留待后续 change）。
- ⚠️ 轮转崩溃 e2e 使用 debug-only 边界 abort（无 unwind/Drop/缓冲 flush，等价 kill -9 崩溃语义）+ 真实强杀用例覆盖非边界 kill；不是随机时序 kill -9 注入。
- ⚠️ append p95 为信息性测量（方法/REP/binary sha 已记录），不进入 §9.1 门槛、不跨 REP 比较。
- ⚠️ 证据 JSON 记录生成时工作区 `sourceFiles` sha256 与 git head/dirty；若之后源码变更，需按脚本复跑刷新证据。
