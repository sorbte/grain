# p1-secrets-agent 证据索引

本目录是 OpenSpec change `p1-secrets-agent`（P1 密码条目读取面 + agent 门禁 + CLI/IPC）
的验证证据根。所有证据由**真实运行**产生：真实 `grain` 二进制/daemon、临时数据目录、
debug-only 测试钩子（内存钥匙串/临时 agent 目录/低成本 KDF）；不读写用户数据，不手改生成证据。

## 文件

| 文件 | 内容 | 生成方式 |
|---|---|---|
| `run-windows-gates.ps1` | Windows 本地门禁脚本：fmt/clippy/单测/真实 daemon e2e/openspec 校验 | 手工运行（本目录） |
| `windows/gates.json` | Windows 门禁汇总（每条命令、退出码、耗时、日志路径；5 个 e2e case 状态/耗时/详情） | `run-windows-gates.ps1` 自动生成 |
| `windows/{fmt,clippy,test-core-cli,test-server,openspec-validate}.log` | 各门禁原始输出 | 脚本捕获 |
| `windows/e2e-<case>.log` | 5 个真实 daemon e2e case 的原始输出（含 `E2E_CASE` 行） | 脚本捕获 |
| `windows/test-workspace-all-targets.log` | `cargo test --workspace --all-targets` 原始输出（若本次会话完成） | 脚本/命令捕获 |
| `windows/preflight-mcp-e2e/` | `preflight/mcp-e2e` 产品模式对真实 release daemon 的 21 项断言（含 14 工具面、`X-Grain-Agent-Key` 门禁）与 harness 记录 | `pwsh -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild` |
| `ci/windows.json` | Windows 本地 CI 矩阵（P0 closeout 门禁复用）：fmt / fmt-mcp-e2e / clippy / clippy-mcp-e2e / `cargo test --workspace --all-targets` / e2e_acceptance / release build / bench 2000 / mcp-product-e2e；逐阶段退出码与日志 | `pwsh -File preflight/ci/run-local-matrix.ps1 -SkipSmoke -OutFile .../ci/windows.json` |
| `ci/logs/`、`ci/bench-windows-2000.json` | 矩阵逐阶段原始日志与 bench 报告 | 同上 |
| `e2e/mcp-product*.{json,md,log}` | 矩阵内 mcp-product-e2e 的产品模式证据（21/21） | 同上 |
| `run-linux-gates.sh` | WSL2/ext4 本地门禁脚本（fmt/核心 secrets 测试/CLI/server mcp 测试/full core 参考） | 手工运行 |
| `linux/linux-gates.log` | WSL2 原始输出 | 脚本 `tee` |
| `linux/gates.json` | WSL2 门禁汇总（真实退出码/测试结果；明确标注“非原生 Linux”） | 由日志解析生成 |
| `linux/workspace-all-targets-full.log` | WSL2/ext4 源码副本全量 `cargo test --workspace --all-targets` | lead 独立复跑 |
| `ci/windows-full.json` | Windows 完整本地 CI 矩阵（无 `-SkipSmoke`）10/10 pass | `preflight/ci/run-local-matrix.ps1` |
| `ci/linux-full/linux.json`、`ci/linux-full/logs/` | Linux（WSL2/ext4 源码副本）本地 CI 矩阵 11/11 pass | `preflight/ci/run-local-matrix.sh` |
| `verify/independent-review.md`、`verify/independent.json` | lead 独立 verify（0 CRITICAL；6 WARNING） | lead |

## 复跑

```powershell
# Windows（repo 根目录）
pwsh -File preflight/results/p1-secrets-agent/run-windows-gates.ps1

# 产品模式 MCP e2e（需先构建 release grain + mcp-e2e，见 preflight/mcp-e2e/README.md）
pwsh -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild `
  -OutDir "E:\M\Rust\grain\preflight\results\p1-secrets-agent\windows\preflight-mcp-e2e"

# Linux（WSL2；仓库在 /mnt/e 时构建/临时目录必须在 ext4）
wsl -e bash -lc "cd /mnt/e/M/Rust/grain && bash preflight/results/p1-secrets-agent/run-linux-gates.sh 2>&1 | tee preflight/results/p1-secrets-agent/linux/linux-gates.log"
```

## 结论口径

- **已验证（有运行证据）**：Windows 全量 `cargo test --workspace --all-targets` exit 0（core 517 / server 69 / CLI 52+16 / e2e 31/31 / vault e2e 2/2）；Windows 完整本地 CI 矩阵 **10/10**（`ci/windows-full.json`）；Linux ext4 源码副本全量 workspace all-targets 全绿（`linux/workspace-all-targets-full.log`）与本地 CI 矩阵 **11/11**（`ci/linux-full/linux.json`）；5 个 secrets 真实 daemon e2e 全 pass；`preflight/mcp-e2e` 产品模式 21/21。
- **修复记录**：Linux 首轮 `cli_secret_flow` 失败于 `secrets/GitHub.md` 非 0600；修复 `engine/write.rs` 的 secrets 私有权限后复跑通过。Windows 因目录 DACL 继承未暴露该缺陷。
- **部分验证**：Linux 为 WSL2/ext4 源码副本，非原生 Linux；限速 daemon 级 e2e 未单独跑；secrets 写/删崩溃注入为 intent 三态 + recovery（非真实 kill）。
- **未验证**：原生 Linux x64；P2/P3 secrets 备份/分享重加密、rotate-key；Windows 跨会话/RDP、50k 冷重建、24h soak 沿用 P0 结论。

详见 `docs/p1-secrets-acceptance.md` 与 `verify/independent-review.md`。
