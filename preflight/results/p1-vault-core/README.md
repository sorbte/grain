# `p1-vault-core` 证据索引

本目录是 OpenSpec change `p1-vault-core` 的验证证据根（生成文件，**不得手改**；更新请重跑
`preflight/vault/` 下的脚本）。报告与结论见 `docs/p1-vault-acceptance.md`。

| 文件 | 任务 | 生成脚本 | 本轮结论 |
|---|---|---|---|
| `crash/windows-crash-matrix.json` + `crash/raw/` | 6.3 崩溃注入矩阵 | `preflight/vault/run-crash-matrix.ps1` | ✅ 6/6 场景通过（init password/recovery wrap 后、passwd 新 wrap 后、lock 持久化 pending 后、agent 材料写入后、release 无钩子） |
| `windows/windows-permissions-keyring.json` + `windows/raw/` | 6.2 Windows ACL / 长路径 / 真实 Credential Manager；6.5 keyring | `preflight/vault/run-windows-evidence.ps1` | ✅ permissions / longPath(291 字符) / keyringProbe / persistentSession 全部通过 |
| `linux/linux-permissions-keyring.json` + `linux/raw/` | 6.1 Linux/WSL2 ext4 权限、`/mnt/*` 拒绝、无 Secret Service 降级、宽权限 fail-closed；6.5 keyring | `preflight/vault/run-linux-evidence.py`（WSL2 内运行，ext4 数据目录） | ✅ 全部检查通过；ext4；vault 套件 92 passed；keyring 探针 unavailable（符合 headless 预期） |
| `keyring/keyring-probe-matrix.json` | 6.5 keyring 探针矩阵 | `preflight/vault/collect-keyring-matrix.py` | ✅ Windows 可用 + WSL2 不可用降级 2/2 符合预期 |
| `memory/windows-argon2-memory.json` + `memory/raw/` | 6.4 argon2 峰值/稳态（Windows） | `preflight/vault/measure-argon2-memory-windows.ps1` | ✅ baseline 25.71 / peak 92.48（+66.77）/ settled 28.73 MB |
| `memory/linux-argon2-memory.json` + `memory/raw/` | 6.4 argon2 峰值/稳态（Linux/WSL2） | `preflight/vault/measure-argon2-memory-linux.py` | ✅ baseline 31.93 / peak 98.38（+66.45）/ settled 34.57 MB |
| `verify/vault.json` | 7.3 spec 场景映射（vault） | `preflight/vault/verify-specs.py` | ✅ PASS 74/74（独立 verify 复核见 `verify/independent-review.md`/`independent.json`） |
| `verify/cli-contract.json` | 7.3 spec 场景映射（cli-contract） | 同上 | ✅ PASS 9/9（独立复核） |
| `verify/local-daemon.json` | 7.3 spec 场景映射（local-daemon） | 同上 | ✅ PASS 6/6（独立复核） |
| `verify/independent-review.md`、`verify/independent.json` | 7.3 独立 verify（lead/root 执行） | lead | ✅ PASS，0 CRITICAL，6 WARNING 已记录 |
| `deps/windows-dependencies.json`、`deps/cargo-deny.log`、`deps/release-build.log` | 1.3 依赖/许可证/二进制体积 | `preflight/vault/collect-dependencies.ps1` | ✅ cargo deny 0；Windows release 17.90 MiB（+1.03 MiB vs P0，≤36 MB） |
| `regression/windows-spotcheck.json` | 7.2 50k bench / daemon RSS 信息性抽查 | `preflight/vault/regression-spotcheck.ps1` | ✅ 信息性：insert 7065 ms / p95 7.43 / RSS@ready+2s 40.68 MB（不改 §9.1 判定） |
| `regression/windows-gates.json` + `regression/raw/` | 7.2 回归门禁（Windows 全量 + WSL2 vault 套件） | 由本轮门禁命令 + `preflight/vault/collect-regression.py` 生成 | ✅ Windows：workspace lib（core 435 / server 66 / cli 45）、CLI vault e2e 2/2、P0 e2e 19/19、clippy exit0、fmt exit0；WSL2/ext4 vault 套件 92/92 |

## 复跑命令

Windows（工作区根；本 sandbox 下需把 `TEMP`/`TMP` 指到工作区，正常开发机不需要）：

```powershell
$env:TEMP="E:\M\Rust\grain\.buildtmp\test-temp"; $env:TMP=$env:TEMP
pwsh -NoProfile -File preflight/vault/run-crash-matrix.ps1
pwsh -NoProfile -File preflight/vault/run-windows-evidence.ps1
pwsh -NoProfile -File preflight/vault/measure-argon2-memory-windows.ps1
python preflight/vault/collect-keyring-matrix.py
python preflight/vault/verify-specs.py
```

Linux/WSL2（源码需在 ext4 上构建；数据目录不得在 `/mnt/*`）：

```bash
python3 preflight/vault/run-linux-evidence.py --repo /root/grain \
    --out /mnt/e/M/Rust/grain/preflight/results/p1-vault-core/linux
python3 preflight/vault/measure-argon2-memory-linux.py --repo /root/grain \
    --out /mnt/e/M/Rust/grain/preflight/results/p1-vault-core/memory
```

## 证据分级与注意

- ✅ 已验证 = 本轮实际运行并生成 JSON/日志；📄 报告文字 / 🧮 推算在报告中单独标注（见 `docs/p1-vault-acceptance.md` §9）。
- 内存数字：Windows `WorkingSet64` 与 Linux `VmRSS/VmHWM` **非 1:1 可比**；argon2 峰值是会话操作的瞬时值，
  **不并入** §9.1 daemon 稳态 RSS 预算（稳态在派生结束 ≥2 s 后采样）。
- WSL2 不是原生 Linux；Linux 证据按 `wsl2-ubuntu2204-dev-01` 记录。
- 本目录 JSON 由 `preflight/vault/` 脚本生成；手工修改会被后续复跑覆盖，且违反证据规则。
