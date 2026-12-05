# Grain 双平台 CI 骨架与 closeout 门禁（P0）

当前仓库已有 Grain Rust workspace；本文件说明 CI 矩阵、本地复跑入口与证据位置。
`p0-closeout` 起，本地矩阵与远端流水线使用**同一组入口脚本**，证据写
`preflight/results/p0-closeout/ci/{windows,linux}.json`。

## 矩阵

| Job | Runner | Target | 说明 |
|---|---|---|---|
| `windows-native` | `windows-2025` | 宿主 Rust（本机 GNU，CI 默认 MSVC） | `preflight/ci/run-local-matrix.ps1`：smoke/fmt/clippy/test/e2e/bench/mcp-product，证据 `ci/windows.json` |
| `linux-gnu` | `ubuntu-22.04` | `x86_64-unknown-linux-gnu`（ext4） | `preflight/ci/run-local-matrix.sh`：同上 + musl build，证据 `ci/linux.json`；native Linux 记录 `ci/native-linux.json` |
| `linux-musl` | `ubuntu-22.04` | `x86_64-unknown-linux-musl` | `cargo build --release --locked --target x86_64-unknown-linux-musl` + 二进制 `--version`，证据 `ci/musl-version.txt` |
| `closeout-evidence` | `ubuntu-22.04` | — | 下载三个 job 的证据，用 `preflight/ci/check-closeout-evidence.py` 校验后合并上传 |
| `windows-cross-smoke` | 本地/无需 | — | 不设远端 job；跨会话单实例探针见 `preflight/platform/windows-cross-session-probe.ps1`（需第二交互会话，CI 无桌面会话，按 blocked 记录） |

历史 `preflight-matrix.md` 中“仓库还没有 Grain Rust 工程”的说明已过时；当前命令即下方门禁。

## 门禁（矩阵脚本内的 stage 名）

```bash
cargo fmt --all --check
cargo fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture   # 产品级 e2e
cargo build -p grain --release --locked
target/release/grain bench --docs 2000 --out preflight/results/p0-closeout/ci/bench-<platform>-2000.json --json
cargo build --release --locked --target x86_64-unknown-linux-musl          # Linux only
pwsh -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild                 # Windows：真实 daemon /mcp
```

## 本地复跑

- Windows（pwsh 7）：
  ```powershell
  pwsh -File preflight/ci/run-local-matrix.ps1                  # 全量，写 ci/windows.json
  pwsh -File preflight/ci/run-local-matrix.ps1 -Only fmt,clippy  # 快速子集，evidence=partial
  ```
- Linux（WSL2 ext4 或原生 Linux，仓库与数据目录不能在 `/mnt/*`）：
  ```bash
  bash preflight/ci/run-local-matrix.sh
  ONLY=fmt,clippy bash preflight/ci/run-local-matrix.sh
  ```
- 简单工具链冒烟（不写 JSON 证据）：
  - `pwsh -File preflight/ci/windows-smoke.ps1`（`-Full` 会再跑 fmt/clippy/test/release）
  - `bash preflight/ci/linux-smoke.sh`（`--full` 同上）
- 证据校验：`python preflight/ci/check-closeout-evidence.py`（Windows）/ `python3 ...`（Linux）；
  CI `closeout-evidence` job 用同一脚本。
- CI 工作流本地校验（需 PyYAML）：
  ```bash
  python3 preflight/ci/validate-ci-workflow.py   # 解析 YAML + job/门禁命令一致性
  python -c "import yaml; yaml.safe_load(open('.github/workflows/ci.yml'))"  # 等价的纯解析检查
  ```

## 环境入口（p0-closeout 5.3/5.4）

- 原生 Linux（非 WSL2）：`bash preflight/platform/native-linux-verify.sh`；无原生 Linux 时写
  `ci/native-linux.json` status=blocked（WSL2 不算 native），不伪造通过；CI `linux-gnu` 在
  ubuntu-22.04 上可加 `--use-existing-matrix` 记录 native 环境。
- Windows 跨会话/RDP 单实例：`pwsh -File preflight/platform/windows-cross-session-probe.ps1`；
  枚举 WTS session，有第二交互会话时用计划任务在第二 session 启动 `grain daemon start --foreground`
  验证 E_LOCKED + holder pid；只有单会话时写 `ci/windows-cross-session.json` status=blocked（环境阻塞、未验证）。

## 证据位置

| 文件 | 内容 |
|---|---|
| `preflight/results/p0-closeout/ci/windows.json` | Windows 本地矩阵（stage/exit/耗时/日志，git head+dirty） |
| `preflight/results/p0-closeout/ci/linux.json` | Linux ext4 本地矩阵（同上，含 isWsl2 标记与 musl） |
| `preflight/results/p0-closeout/ci/native-linux.json` | 原生 Linux 环境检测与矩阵引用（blocked/pass） |
| `preflight/results/p0-closeout/ci/windows-cross-session.json` | WTS 会话枚举与跨会话单实例探针（blocked/pass/failed） |
| `preflight/results/p0-closeout/ci/logs/` | 每个 stage 的完整输出 |
| `preflight/results/p0-closeout/e2e/mcp-product*.json` | 产品 daemon MCP e2e 证据（见 `preflight/mcp-e2e/README.md`） |

注意：矩阵 JSON 记录运行时的 `gitHead`/`gitDirtyFiles`；多代理并行编辑期间跑出的结果应重跑到
最终树，未验证/环境阻塞项保持未勾选并在验收报告如实记录。
