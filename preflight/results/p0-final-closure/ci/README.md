# GitHub Actions CI 证据（`p0-final-closure`）

> 由 `.github/workflows/ci.yml` 在 GitHub Actions 上生成并取回；生成文件不得手改。取回方式：CI 的 `closeout-evidence` job 把各 job artifact 推到 `ci-evidence` 分支的 `preflight/results/p0-final-closure/ci/github-actions/{windows,linux-gnu,linux-musl}/`，本地 `git fetch origin ci-evidence` 后归档到本目录。

## 1. 最终运行

| 项 | 值 |
|---|---|
| Workflow run id | **47618658596** |
| Commit | `cc55a2a81422339a4a3df90669d8a2e4d57d5b24` |
| 分支 | `main`（`sorbte/grain`） |
| 触发 | `push`（SSH 推送） |
| 结论 | **success**：`windows-native`、`linux-gnu`、`linux-musl`、`closeout-evidence` 全部 success |
| 页面 | `https://github.com/sorbte/grain/actions/runs/47618658596` |

## 2. 各 job 证据

| Job | 本目录文件 | 结果 |
|---|---|---|
| `windows-native` | `windows/ci/windows.json`（10/10 stage pass；含 smoke/fmt/fmt-mcp-e2e/clippy/clippy-mcp-e2e/test/e2e/build-release/bench/mcp-product-e2e；e2e 19/19） | ✅ |
| `linux-gnu`（native ubuntu-22.04） | `linux-gnu/ci/linux.json`（11/11 stage pass；含 build-musl/musl-smoke/bench；e2e 19/19）；`linux-gnu/ci/native-linux.json`（`status=pass`、`isNativeLinux=true`、`fsType=ext2/ext3`、kernel `Linux 6.8.0-1073-azure x86_64`） | ✅ |
| `linux-musl` | `linux-musl/musl-version.txt`（静态 musl 产物 smoke） | ✅ |
| `closeout-evidence` | 各 job artifact 校验通过；本目录为合并归档 | ✅ |

## 3. 口径

- **原生 Linux**：`native-linux.json` 的 `isWsl2=false`/`isNativeLinux=true`，是 GitHub 托管 ubuntu-22.04 原生内核与 ext4 类文件系统；WSL2 不能替代。
- **Windows 跨会话**：`windows/ci/windows-cross-session.json` 仍为 `blocked`（CI runner 无第二交互 session），不作为 pass；本机复跑证据在 `../windows-cross-session.json`。
- **Windows matrix**：远端正使用 runner 默认 MSVC toolchain（本地开发机为 GNU/mingw）；stage 命令相同，`windows.json` 的 provenance 会记录实际 toolchain host。
- **不手改**：`*.json`/`*.log` 均由 CI 脚本生成；失败/blocked 如实保留。

## 4. 复跑命令

```bash
# 本地/远端入口（与 CI 相同）
pwsh -File preflight/ci/run-local-matrix.ps1         # Windows
bash   preflight/ci/run-local-matrix.sh              # Linux/WSL2/原生 Linux
bash   preflight/platform/native-linux-verify.sh --use-existing-matrix
```

CI：推送 `main`（或对 `main` 开 PR）触发 `grain-p0-ci`；`workflow_dispatch` 也可手动触发。
