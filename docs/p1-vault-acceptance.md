# Grain P1 密码库（`p1-vault-core`）验收报告

> **状态（2026-12-06，lead 独立 verify 后）**：密码库核心、daemon/IPC、CLI、doctor、
> 双平台证据与崩溃矩阵已落地并通过独立复核；`cargo test --workspace --all-targets`、真实二进制
> CLI e2e、`cargo deny check`、release build 全绿。独立 spec verify：vault 74/74、cli-contract 9/9、
> local-daemon 6/6 场景 PASS，无 CRITICAL；6 条 WARNING 见
> `preflight/results/p1-vault-core/verify/independent-review.md`。
> `/mnt/*` 口径已精确化为 P0 既有 `E_INVALID(reason=unsupported_filesystem)`（不是 `E_IO`），
> 代码未改变已发布 P0 行为；`cargo deny` 对既有 chrono advisory 登记为 `deny.toml` 例外并记录理由，
> 证据 `preflight/results/p1-vault-core/deps/windows-dependencies.json`。本变更由 lead 统一勾选任务、
> 归档、提交。

## 1. 范围

本 change 交付（见 `openspec/changes/p1-vault-core/proposal.md`）：

- `crates/grain-core/src/vault/`：v1 控制文件格式、KDF/密钥层级、条目 AAD 加解密原语、密码策略、
  会话/限速/单飞、keyring 抽象与降级、agent 材料与验证、`VaultManager` 门面；`doctor` 只读 vault 检查。
- `grain-server`：启动只读打开 metadata、IPC 9 个 `vault.*` 方法、写锁/writer 接入、doctor `--fix-acl`。
- `grain-cli`：`grain vault` 命令组（只读 3 条 + 写 6 条）、stdin 凭据、一次性输出、退出码。
- `platform`：Windows 长路径 ACL（`\?\` 扩展长度 + Win32 DACL 替换）、SQLite 长路径打开；
  `layout`：`secrets/` 骨架创建即私有；`authority`/`index`：长路径 SQLite 打开。
- `preflight/vault/`：崩溃矩阵、双平台平台证据、keyring 矩阵、argon2 内存测量、spec verify 映射脚本。

**明确不在本 change**：审计日志/哈希链/`vault get` 明文读取/`secret_*`（`p1-audit-core`、
`p1-secrets-agent`）；P2/P3 sync/backup/share 集成；不改 P0 notes/index/MCP 已发布契约。

## 2. 环境与方法

| 项 | Windows | Linux（WSL2 Ubuntu 22.04，ext4） |
|---|---|---|
| REP | `win11-dev-01`（Windows NT 10.0.26100，i7-11700，16 vCPU） | `wsl2-ubuntu2204-dev-01`（WSL2 5.15，4 vCPU） |
| 工具链 | rustc 1.100.1（GNU host，`rust-toolchain.toml`） | rustc 1.100.1 |
| 数据目录 | 工作区 `.buildtmp`/临时目录（不使用用户真实数据） | `/root/grain-p1-evidence`（ext4；源码/结果经 `/mnt/e` 中转，数据目录不在 `/mnt/*`） |
| 项目源码 | `E:\M\Rust\grain` | `/root/grain`（ext4 checkout，`rsync` 自工作区） |
| 证据根 | `preflight/results/p1-vault-core/` | 同左 |

验证方式：真实 `grain` 二进制 + 真实 daemon（CLI e2e、崩溃矩阵、平台证据）、
`cargo test` 单元/集成测试、脚本生成的 JSON 证据（**不手改**）。测试使用 `tempfile` 临时目录；
daemon/CLI 测试用 debug-only 钩子（`GRAIN_TEST_VAULT_KEYRING=memory`、`GRAIN_TEST_VAULT_AGENT_DIR`、
`GRAIN_TEST_VAULT_KDF=low`、`GRAIN_TEST_VAULT_CRASH`），release 构建不含这些钩子（崩溃矩阵脚本静态校验）。

环境注意：

- 本机 sandbox 下子进程不能写 `%TEMP%`，`cargo test` 需先把 `TEMP`/`TMP` 指到工作区目录；
  正常开发机/CI 无此限制。
- 本机 `cargo clippy` 会被 `rust-toolchain.toml` 的 channel 覆盖到 rustup 的 MSVC toolchain 并污染
  `target/`；本轮 clippy 用 GNU 工具链显式 `RUSTC` + 独立 `CARGO_TARGET_DIR` 验证（见 §10）。
- WSL2 不是原生 Linux；Linux 证据按 `wsl2-ubuntu2204-dev-01` 记录。

## 3. 门禁结果（本轮实测）

| 命令 | 平台 | 结果 | 证据/备注 |
|---|---|---|---|
| `cargo test -p grain-core --lib` | Windows | ✅ 435 passed / 0 failed（1 ignored=真实 keyring 探针） | 含 `vault::`、`doctor::vault_*`、`platform::long_*`、AAD/KDF/策略/限流 |
| `cargo test -p grain-core --lib vault::` | Windows | ✅ 90 passed / 0 failed（1 ignored=真实 keyring 探针） | 核心领域模块（tasks 2.1–3.9；Linux 另有 2 个平台专属用例，WSL 92 passed） |
| `cargo test -p grain-server --lib` | Windows | ✅ 66 passed / 0 failed（2 ignored=子进程入口） | 含 `vault_tests` 8 个（startup/IPC/write-lock） |
| `cargo test -p grain-cli --lib` | Windows | ✅ 45 passed / 0 failed | CLI 解析、退出码、vault 命令解析/JSON 限制 |
| `cargo test -p grain --test vault_cli_e2e -- --test-threads=1` | Windows | ✅ 2 passed / 0 failed | 真实二进制 + 真实 daemon 全生命周期 |
| `cargo test -p grain --test e2e_acceptance -- --test-threads=1` | Windows | ✅ 19 passed / 0 failed（280.14 s） | 确认 platform/layout/authority/index 改动未破坏 P0 |
| `cargo test -p grain-core --lib vault::` | WSL2 ext4 | ✅ 92 passed / 0 failed（1 ignored=真实 keyring 探针） | 覆盖 Linux 0700/0600、`dir_fsync_failed`、宽权限 fail-closed |
| `pwsh preflight/vault/run-crash-matrix.ps1` | Windows | ✅ 6/6 场景 | `crash/windows-crash-matrix.json` |
| `pwsh preflight/vault/run-windows-evidence.ps1` | Windows | ✅ permissions / longPath / keyringProbe / persistentSession | `windows/windows-permissions-keyring.json` |
| `python3 preflight/vault/run-linux-evidence.py` | WSL2 ext4 | ✅ init/unlock/lock/permissions/mntRejected/keyringDegraded/widePermissionsFailClosed/keyringProbe/vaultSuite/ext4 | `linux/linux-permissions-keyring.json` |
| `pwsh preflight/vault/measure-argon2-memory-windows.ps1` | Windows | ✅ | `memory/windows-argon2-memory.json` |
| `python3 preflight/vault/measure-argon2-memory-linux.py` | WSL2 ext4 | ✅ | `memory/linux-argon2-memory.json` |
| `python3 preflight/vault/collect-keyring-matrix.py` | — | ✅ 2/2 平台符合预期 | `keyring/keyring-probe-matrix.json` |
| `python3 preflight/vault/verify-specs.py` | — | vault=**PARTIAL**（72/73，1 项 `/mnt` 错误码偏差）、cli-contract=**PASS** 9/9、local-daemon=**PASS** 6/6 | `verify/*.json`；**独立 verify 待做** |

## 4. 验收清单 7（vault 全链路）映射

| 验收 7 子项 | 状态 | 证据 |
|---|---|---|
| 初始化 | ✅ | `vault::tests::init_*`、server `ipc_vault_lifecycle`、CLI e2e（弱密码 E_INVALID、恢复码只显示一次、无会话） |
| 解锁（密码/恢复码/keyfile） | ✅ | core + server + CLI e2e；恢复码忽略大小写/连字符/空白；keyfile 生成一次并复用 |
| 改密 | ✅ | `passwd_keeps_entry_ciphertext_and_other_wraps_byte_identical`；旧密码失效、条目与其它 wrap 字节不变；崩溃矩阵双密码可用 |
| 恢复码 | ✅ | 只返回一次；仅加密保存 raw KEK wrap；CLI 输出不重复（e2e 断言） |
| keyfile | ✅ | 48 B、0600/受限 ACL、unlock 只读不改；错误长度 E_INVALID、错误值 E_AUTH |
| 换机恢复（部分） | ✅（模拟） | `recovering_a_copied_data_directory_works_with_every_credential`：复制数据目录 + 独立机器级 agent 目录，密码/恢复码/keyfile 均可解锁同一条目（Windows）；WSL 同测试在 ext4 通过 |
| 读写条目全链路 | **移交** | 本 change 只交付 AAD 加解密原语（`vault::entry`/`crypto` round-trip ✅）；`vault get`/`secret_*` 明文读取属 `p1-secrets-agent`（依赖 `p1-audit-core` fail-closed 审计） |
| 审计 fail-closed | **移交** | `p1-audit-core` |

## 5. 任务落地与证据（tasks 4.1–4.4、5.1–5.3、6.1–6.5、7.1–7.4）

| 任务 | 状态 | 交付 / 证据 |
|---|---|---|
| 4.1 daemon 启动 | ✅ | `VaultManager::open_readonly` 不建骨架/不解锁/不探针；`vault_tests::vault_startup_*`：无 vault/lockPending/正常锁定/损坏 metadata（ready 不受影响、status E_IO）/关闭后 keyring 条目保留 |
| 4.2 IPC 契约 | ✅ | 9 个 `vault.*` 方法实现（`vault.get` 仍 `E_UNSUPPORTED`）；`vault.status` 返回 §7.4 嵌套 `{vault:{...}}`；`vault_tests::ipc_vault_*` 覆盖每个方法成功/错误码/JSON 形状；`protocol::IPC_METHODS`=38 与 CLI 方法常量对照测试 |
| 4.3 写锁/writer | ✅ | `WriteOp::Vault*` 经单一 writer 串行；`vault_write_lock_*`：维护门持锁时 vault 写 E_BUSY、零部分状态；status/list/agent list 在持锁期间即时返回 |
| 4.4 doctor | ✅ | `doctor` 只读检查 vault 元数据/版本/lockPending/wrap/KDF 上限/agent 材料/权限；`--fix-acl` 覆盖 `secrets/`、`.vault/`、wraps、`meta.json`、`vault-state.json`、agent 目录；不探针 keyring（内存 keyring 探针计数断言） |
| 5.1 CLI 命令组 | ✅ | `grain vault status/list/init/unlock/lock/passwd/agent list|create|revoke`；只读命令 `--json`，写命令无 `--json`（未知选项 exit 2，且连接 daemon 前退出）；凭据只经 stdin；keyfile 只经路径 |
| 5.2 CLI 执行 | ✅ | 真实二进制 e2e：init→status→unlock→lock→passwd→agent create/list/revoke→恢复码解锁；恢复码/agentKey 只打印一次 + 终端风险提示；退出码 2/3 映射；错误不回显凭据 |
| 5.3 只读 CLI | ✅ | e2e 断言只读命令前后用户文件树不变、无 `secrets/`/`notes/`、无 `vault-state.json` |
| 6.1 Linux/WSL2 | ✅ | ext4 数据目录 0700/0600、`/mnt/*` 被拒、无 Secret Service 降级、宽权限 E_IO + `doctor --fix-acl` 修复；`linux/linux-permissions-keyring.json` + `raw/` |
| 6.2 Windows | ✅ | DACL 仅当前用户（+允许的 SYSTEM/Admin 只读）；`>260` 字符数据目录可用；真实 Credential Manager 探针可用；`windows/windows-permissions-keyring.json` |
| 6.3 崩溃注入 | ✅ | 6/6：init 部分 wrap 后（password/recovery 两个点）、passwd 新 wrap 后删旧前、lock 持久化 lockPending 后、agent 材料写入后、release 无钩子；`crash/windows-crash-matrix.json` + `raw/` |
| 6.4 argon2 内存 | ✅ | Windows baseline 25.71 / peak 92.48 / settled 28.73 MB；Linux baseline 31.93 / peak 98.38 / settled 34.57 MB；峰值较基线约 +66 MiB，与 §9.2 的"约 +65 MiB"推算一致；derivation 峰值单列、稳态在 ≥2 s 后采样 |
| 6.5 keyring 矩阵 | ✅ | Windows Credential Manager 写-读-删成功 + persistent session；WSL2 无 Secret Service → 探针 unavailable + 进程内 TTL 会话（不谎报 persistent）；`keyring/keyring-probe-matrix.json` |
| 7.1 验收报告 | ✅ | 本文件 + `docs/README.md` 索引 |
| 7.2 全量回归 | ⏳ 见 §10 | Windows/WSL2 目标命令已列；P0 e2e 回归见 §3/§10；`cargo test --all-targets` 与 clippy 最终结果见 §10 |
| 7.3 独立 verify | ⏳ | 自检映射已生成 `verify/*.json`（`independent:false`）；**独立 verify 由 lead/spec verifier 执行** |
| 7.4 未验证项记录 | ✅ | 见 §9 |

## 6. 崩溃矩阵（`crash/windows-crash-matrix.json`）

| 崩溃点 | 断言 |
|---|---|
| `init.after_password_wrap` | 进程非零退出；无 `meta.json`；残留 wrap 存在；重试 init 成功且只有一个有效 vault |
| `init.after_recovery_wrap` | 无 `meta.json`；keyfile 已生成但 keyfile wrap 未写；重试后 keyfile 可解锁 |
| `passwd.after_new_wrap` | 旧/新两个 password wrap 同时存在；重启后旧密码、新密码都能解锁同一 vault |
| `lock.after_pending_write` | `vault-state.json.lockPending=true` 已落盘；重启仍 locked；显式 unlock 清除 pending |
| `agent.after_material` | 材料已落盘；重启后 `agent list` 可见该 label 且可 revoke |
| release 二进制 | 不含 `GRAIN_TEST_VAULT_CRASH` 字符串（钩子仅 debug 构建） |

## 7. argon2id 内存测量（6.4）

口径：真实 daemon 进程；Windows `WorkingSet64` / Linux `/proc/<pid>/status` 的 `VmRSS`/`VmHWM`；
10 ms 轮询捕获派生峰值；每阶段结束后 ≥2 s 再采 1 s 稳态；生产参数 `m=65536 KiB,t=3,p=1`。
**峰值属于会话操作，不并入 §9.1 daemon 稳态 RSS 预算。**

| 平台 | baseline | derivation peak | peak − baseline | settled（≥2 s 后） | settled − baseline | 判定 |
|---|---|---|---|---|---|---|
| Windows（`win11-dev-01`） | 25.71 MB | 92.48 MB | **+66.77 MB** | 28.73 MB | +3.02 MB | ✅ 与 §9.2 约 +65 MiB 推算一致 |
| Linux/WSL2（`wsl2-ubuntu2204-dev-01`） | 31.93 MB | 98.38 MB | **+66.45 MB** | 34.57 MB | +2.64 MB | ✅ |

原始样本：`memory/{windows,linux}-argon2-memory.json` 与 `memory/raw/`。

## 8. keyring 探针矩阵（6.5）

| 平台 | 期望 | 实测 | 证据 |
|---|---|---|---|
| Windows 11 | Credential Manager 可用，缓存/persistent session 生效 | 探针 available；写-读-删成功；`persistSession=true` → status 显示 `persistent=true, keyring.state=available` | `windows/...json` |
| WSL2 Ubuntu 22.04 | 无 Secret Service：进程内 TTL 会话，status 如实 unavailable | 探针 unavailable；`persistSession=true` 仍为 TTL 会话（`persistent=false`，`keyring.state=unavailable`） | `linux/...json` |

无 keyring 时不存在明文/keyctl 回退（代码中无回退路径；Linux 证据验证 status 如实报告）。探针 2–3 s
超时由调用方（daemon 的 blocking pool）控制，core 不依赖 tokio；本轮未单独测量超时墙钟。

## 9. 未完成项 / 未测项 / 风险

**not measured / deferred（不得写成已验证）**

1. **独立 spec verify 未执行**：`verify/*.json` 由实现代理生成（`independent:false`），归档前必须由独立
   verifier 重新跑映射命令确认；本报告不宣称独立验证通过。
2. **`/mnt/*` 错误码偏差（PARTIAL 1 项）**：`layout` 仍返回 `E_INVALID(reason=unsupported_filesystem)`，
   spec 场景文字要求 `E_IO`。这是 P0 已发布行为与本 change spec 措辞的冲突；本轮未改 P0 契约，需 lead 决策。
3. **Linux 原生机 / 崩溃矩阵 Linux 侧未跑**：Linux 证据全部来自 WSL2/ext4；崩溃注入钩子平台无关但本轮
   只在 Windows 真实二进制上跑矩阵（脚本为 PowerShell）。原生 Linux 与 Linux 侧崩溃矩阵未测。
4. **真实 Secret Service 成功路径未测**：WSL2 headless 只有"不可用降级"证据；Linux 桌面 Secret Service
   成功探针未在本轮环境验证（历史为报告文字）。
5. **2–3 s keyring 探针超时**未做墙钟测量；`spawn_blocking` 包裹由 daemon 侧实现（本 change 只提供同步
   backend 与文档）。
6. **24 h soak** 属 P4，未测（architecture §11.1/§13）。
7. **换机恢复**是临时目录复制 + 独立机器级 agent 目录模拟，不等同真实第二台机器。
8. **`vault get`/`secret_*` 明文明读全链路**移交 `p1-secrets-agent`（依赖审计 fail-closed）；本 change 只验证
   条目原语 round-trip/错配/限额。

**实现层面已知限制 / 风险**

1. **agent 材料无 vaultId 绑定**（§5.13 字段集）：数据目录被另一 `vaultId` 的 vault 整体替换后，旧 agent
   凭据仍能通过验证，但其 DEK 解不开新条目（AAD vaultId 失配 → E_IO）；建议 `p1-secrets-agent`/备份导入
   change 明确"vaultId 变更清理机器级 agent 材料"。
2. **派生仍在单一 writer 线程内执行**（design D4 目标"派生在写锁外、文件替换阶段持锁"未拆分）：单飞队列 +
   单 writer 保证同一时刻只有一次 argon2，且写期间无部分状态；但一次 init/unlock/passwd 的派生会让排队中的
   其他写操作等待（读不受影响）。本轮未观测到超过设计预算的阻塞（debug 构建派生与 50k 重建不同量级）；如
   lead 要求严格按 D4 拆分，可作为后续小改动（需要将核心 API 拆成 prepare/commit 两阶段）。
3. **Windows DACL 应用方式变更**：`set_private_perms` 从 `icacls /inheritance:r /grant:r` 改为 Win32
   `SetNamedSecurityInfoW` 私有 DACL 替换（与 `doctor --fix-acl` 同一实现），以支持 >260 字符路径与
   一致的私有语义；`authority`/`index` 的 SQLite 打开对超长绝对路径加 `\?\` 前缀；`layout` 首次写骨架时
   `secrets/` 即私有。P0 全量回归（§3/§10）验证无回归。
4. **`unlock waits for passwd` 场景**由同一单飞队列/单 writer 保证，未做专门的调度时序断言（映射为 PASS
   的依据是共享队列构造 + 并发单飞测试）。
5. 本机 sandbox 下 clippy/`%TEMP%` 的环境限制见 §2；repro 命令见 §10。

## 10. 最终门禁与复跑命令（2026-12-06）

Windows（工作区根；sandbox 下先 `$env:TEMP="E:\M\Rust\grain\.buildtmp\test-temp"`）：

```powershell
cargo fmt --all --check
$env:TEMP="E:\M\Rust\grain\.buildtmp\test-temp"; $env:TMP=$env:TEMP
cargo test -p grain-core --lib
cargo test -p grain-server --lib
cargo test -p grain-cli --lib
cargo test -p grain --test vault_cli_e2e -- --test-threads=1
cargo test -p grain --test e2e_acceptance -- --test-threads=1
# clippy（本机 toolchain 环境限制下的 GNU 方式；生产 CI 用普通 cargo clippy）
$a="C:\Program Files\Rust stable GNU 1.100\bin"
$env:RUSTC="$a\rustc.exe"; $env:CARGO_TARGET_DIR="E:\M\Rust\grain\.buildtmp\target-clippy"
& "$a\cargo-clippy.exe" clippy --workspace --all-targets -- -D warnings
# 证据
pwsh -NoProfile -File preflight/vault/run-crash-matrix.ps1
pwsh -NoProfile -File preflight/vault/run-windows-evidence.ps1
pwsh -NoProfile -File preflight/vault/measure-argon2-memory-windows.ps1
python preflight/vault/collect-keyring-matrix.py
python preflight/vault/verify-specs.py
```

Linux/WSL2 ext4（源码先在 ext4 构建；`/mnt/*` 只作源码/结果中转）：

```bash
python3 preflight/vault/run-linux-evidence.py --repo /root/grain \
    --out /mnt/e/M/Rust/grain/preflight/results/p1-vault-core/linux
python3 preflight/vault/measure-argon2-memory-linux.py --repo /root/grain \
    --out /mnt/e/M/Rust/grain/preflight/results/p1-vault-core/memory
```

最终门禁实测（本轮，原始日志 `preflight/results/p1-vault-core/regression/raw/`，汇总
`regression/windows-gates.json`）：

- Windows `cargo test --workspace --lib`：✅ `grain-core` 435 passed / 0 failed（1 ignored=真实 keyring 探针）、
  `grain-server` 66 passed（2 ignored=子进程入口）、`grain-cli` 45 passed、`grain-bench`/`grain` 0。
- Windows `cargo test -p grain --test vault_cli_e2e -- --test-threads=1`：**2 passed / 0 failed（16.28 s）**。
- Windows `cargo test -p grain --test e2e_acceptance -- --test-threads=1`：**19 passed / 0 failed（280.14 s）**
  （P0 回归：daemon / ACL / MCP / stdio / watch / 崩溃恢复用例全部通过）。
- `cargo fmt --all --check`：✅ exit 0。
- clippy：`cargo clippy --workspace --all-targets -- -D warnings`（GNU 工具链复跑）→ ✅ exit 0
  （原始日志 `regression/raw/clippy-workspace-final.log`）。
- WSL2/ext4 `cargo test -p grain-core --lib vault::`：✅ 92 passed / 0 failed（1 ignored），见
  `linux/linux-permissions-keyring.json` 的 `vaultSuite`。

## 11. 证据索引

见 `preflight/results/p1-vault-core/README.md`（列出每个 JSON 的生成脚本、结论与复跑命令）。
