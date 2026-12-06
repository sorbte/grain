# P1 密码库（`p1-vault-core`）验证脚本

本目录是 `p1-vault-core` 的可复跑验证脚本（产品代码在 `crates/`）。脚本只生成
`preflight/results/p1-vault-core/` 下的证据 JSON / 原始日志；**生成证据不得手改**，
需要更新时重跑脚本。

| 脚本 | 平台 | 覆盖任务 | 输出 |
|---|---|---|---|
| `run-crash-matrix.ps1` | Windows | 6.3 崩溃注入矩阵（init 部分 wrap 后 / passwd 新 wrap 后删旧前 / lock 持久化 lockPending 后 / agent 材料写入后；release 构建无钩子） | `results/p1-vault-core/crash/windows-crash-matrix.json` + `raw/` |
| `run-windows-evidence.ps1` | Windows | 6.2 Windows ACL / 长路径 / 真实 Credential Manager 探针；6.5 keyring 矩阵（`persistentSession` 产品级验证） | `results/p1-vault-core/windows/windows-permissions-keyring.json` + `raw/` |
| `measure-argon2-memory-windows.ps1` | Windows | 6.4 argon2id 峰值 / 稳态内存（daemon 进程 WorkingSet64，10 ms 采样，derivation 后 ≥2 s 采稳态） | `results/p1-vault-core/memory/windows-argon2-memory.json` + `raw/` |
| `run-linux-evidence.py` | Linux/WSL2 ext4 | 6.1 Linux 0700/0600、`/mnt/*` 拒绝、无 Secret Service 降级；6.5 真实 keyring 探针；Linux vault 套件 | `results/p1-vault-core/linux/linux-permissions-keyring.json` + `raw/` |
| `measure-argon2-memory-linux.py` | Linux/WSL2 ext4 | 6.4 argon2id 峰值（VmRSS 10 ms 采样 + VmHWM）/ 稳态（≥2 s 后） | `results/p1-vault-core/memory/linux-argon2-memory.json` + `raw/` |
| `collect-keyring-matrix.py` | 任意（读证据） | 6.5 汇总 Windows/Linux keyring 探针矩阵 | `results/p1-vault-core/keyring/keyring-probe-matrix.json` |
| `collect-regression.py` | 任意（读门禁日志） | 7.2 汇总最终回归门禁日志 | `results/p1-vault-core/regression/windows-gates.json` + `raw/` |
| `verify-specs.py` | 任意（读证据） | 7.3 将 spec 场景映射到测试/证据并生成 verify verdict | `results/p1-vault-core/verify/{vault,cli-contract,local-daemon}.json` |

## 运行

Windows（工作区根目录；本机 sandbox 下 `%TEMP%` 对子进程不可写，脚本默认把临时证据根放在
`.buildtmp/p1-vault-evidence`，可用 `GRAIN_EVIDENCE_ROOT` 覆盖）：

```powershell
pwsh -NoProfile -File preflight/vault/run-crash-matrix.ps1
pwsh -NoProfile -File preflight/vault/run-windows-evidence.ps1
pwsh -NoProfile -File preflight/vault/measure-argon2-memory-windows.ps1
```

Linux/WSL2（源码需在 ext4 上构建；`/mnt/*` 只作源码/结果中转，数据目录必须在 ext4）：

```bash
python3 preflight/vault/run-linux-evidence.py --repo /root/grain \
    --out /mnt/e/M/Rust/grain/preflight/results/p1-vault-core/linux
python3 preflight/vault/measure-argon2-memory-linux.py --repo /root/grain \
    --out /mnt/e/M/Rust/grain/preflight/results/p1-vault-core/memory
```

## 测试钩子（仅 debug 构建；release 不包含）

| 环境变量 | 作用 |
|---|---|
| `GRAIN_TEST_VAULT_KEYRING=memory` | 用进程内内存 keyring 替代系统钥匙串（daemon/CLI e2e 不碰真实凭据） |
| `GRAIN_TEST_VAULT_AGENT_DIR=<dir>` | 覆盖机器级 agent 材料目录（测试隔离） |
| `GRAIN_TEST_VAULT_KDF=low` | 新建 wrap 使用低成本 argon2 参数（仍走同一读取端上限校验；**不用于内存测量**） |
| `GRAIN_TEST_VAULT_CRASH=<point>[,<point>]` | 在指定崩溃点立即退出进程（`init.after_password_wrap`/`init.after_recovery_wrap`/`init.after_keyfile_wrap`/`passwd.after_new_wrap`/`lock.after_pending_write`/`agent.after_material`） |

## 注意

- 崩溃矩阵使用 **debug** 二进制（钩子只在 `#[cfg(debug_assertions)]` 编译）；release 缺钩子由脚本静态检查。
- 内存测量使用 **debug** 二进制与真实生产 KDF 参数；峰值是 daemon 进程的瞬时内存，**不并入** §9.1 稳态 RSS 预算。
- Windows WorkingSet64 与 Linux VmRSS/VmHWM 非 1:1 可比，仅作平台信息性对照。
- WSL2 不是原生 Linux；本轮 Linux 证据按 WSL2/ext4 记录。
