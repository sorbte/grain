# p2-backup-export 验证采集

本目录是 OpenSpec change `p2-backup-export` 的**可复跑证据采集入口**。两个脚本只调用仓库自己的代码（`cargo test` / `target/debug/grain`），把真实运行结果写入
[`../results/p2-backup-export/`](../results/p2-backup-export/README.md)，不写任何手填数字。

| 平台 | 脚本 | 默认证据输出 |
|---|---|---|
| Windows 11 x64 | `collect-evidence.ps1`（pwsh 7） | `../results/p2-backup-export/` |
| Linux x64（WSL2 Ubuntu 22.04，ext4） | `collect-evidence.sh`（bash） | 同上（在 Linux 工作副本里生成） |

两个脚本都只使用临时数据目录；Linux 数据目录/工作根必须在 ext4（`$HOME` 下），**不得**放 `/mnt/*`。所有文本输出会脱敏为
`<repo>`/`<path>`/`<home>`/`<grain-bin>`，仓库里不落本机绝对路径与用户名（`AGENTS.md` §3）。

## 采集范围

| 证据 | 关联任务 | 产出文件 |
|---|---|---|
| 单包导出 → **独立严格校验器**（清单排序/集合严格相等/逐文件 sha256+bytes/`authority.json` 只含当前 `files` 记录/无 `.grain` 其余内容/无对象字节） | 8.1 | `e2e/backup-export-<platform>.log`、`e2e-verify-<platform>.json` |
| 分包 e2e（小 `--part-max-bytes`）、`--yes` 覆盖与旧卷清理、`size_limit`/`disk_full` 零写入 | 8.2 | 同上、`e2e-single-split-<platform>.json` |
| 双平台门禁：`cargo fmt --all --check`、clippy、全部 test target | 8.3 | `gates/<platform>-fmt.log`、`gates/<platform>-clippy.log`、`gates/<platform>-tests.log`、`gates/<platform>-summary.txt` |
| 跨平台字节一致（固定语料 + 固定元数据的包 sha256） | 8.4 | `determinism/<platform>-sha256.txt`（原始 spike 输出）、`determinism/<platform>-spike.log` |
| 50 MiB 单对象导出内存上界（独立子进程峰值工作集；S2） | 证据 4.2 | `memory/large-object-<platform>.json` + `.log` |
| 50k 笔记整库导出观测（信息性；预期 `E_INVALID size_limit` 零写入） | 8.5 | `scale-50k-<platform>.json` |
| release 二进制体积（baseline=`git archive HEAD` vs 当前工作树，同 profile；S3） | 证据 1.3/2.3 | 由 `measure-release-size.ps1` 生成 `release-size-windows-x64.json` |

## 复跑

```powershell
# Windows（仓库根；会重跑门禁 + determinism + 50 MiB 内存 + e2e + 50k，约 20–30 分钟）
# 干净 clone 上目标二进制不存在时会先自动 `cargo build -p grain`（S6）
pwsh -File preflight/p2-backup-export/collect-evidence.ps1
# 只重跑某一类：
pwsh -File preflight/p2-backup-export/collect-evidence.ps1 -SkipGates -SkipScale
pwsh -File preflight/p2-backup-export/collect-evidence.ps1 -SkipE2e -SkipDeterminism -SkipScale
# 50k 观测复用已准备好的语料（避免在 Windows REP 上用 index rebuild 重新注册 5 万篇：
# 本机实测该路径受逐文件 OS 扫描支配，耗时数小时，且与导出路径无关）
pwsh -File preflight/p2-backup-export/collect-evidence.ps1 -SkipGates -SkipE2e -SkipDeterminism -SkipMemory `
    -ScaleDataDir .buildtmp/closeout-50k-windows
# release 体积证据（S3；baseline 在本机从 `git archive HEAD` 重新构建，约数分钟）
pwsh -File preflight/p2-backup-export/measure-release-size.ps1
```

```bash
# Linux/WSL（ext4 工作副本；不要在 /mnt/* 下构建或建数据目录）
cd ~/grain-p2-backup-export-<ts>
SKIP_GATES=0 SKIP_E2E=0 SKIP_DETERMINISM=0 SKIP_MEMORY=0 SKIP_SCALE=0 \
  bash preflight/p2-backup-export/collect-evidence.sh
# 50k 观测复用已准备的 5 万篇数据目录：
SCALE_DATA_DIR="$HOME/grain-data-50k" bash preflight/p2-backup-export/collect-evidence.sh
```

脚本失败即非零退出并把失败原因写进对应日志；**不要**为了凑结果手动改证据文件（`AGENTS.md` §2/§6）。
复跑时脚本会先重置 `gates/`、`determinism/`、`memory/`、`e2e/` 下的日志（两个脚本同口径），
`gates/<platform>-*.log` 与 `<platform>-summary.txt` 始终只描述最后一次运行。

## 环境说明（如实记录，不影响结论）

- **Windows clippy**：本 REP 的标准入口 `cargo clippy --all-targets -- -D warnings` 在开始 lint 前失败（原生依赖构建的
  `link.exe`/工具链问题，与 `p2-disk-quota` 记录同因）。脚本先如实记录该次失败，再用仓库文档化的等价方式
  `RUSTC_WORKSPACE_WRAPPER=<clippy-driver> RUSTFLAGS='-D warnings' cargo check --workspace --all-targets` 判定门禁；
  两次尝试都留在 `gates/windows-x64-clippy.log`。
- **`cargo test --all-targets`**：本环境并行跑测试有既有 hang，因此按仓库既有做法改为**逐 test target 串行**覆盖
  （`grain-core`/`grain-server`/`grain-cli` lib、`grain-cli` `cli_contract`、`grain` `vault_cli_e2e`/`e2e_acceptance`），
  该等价口径写在 `gates/<platform>-summary.txt` 头部。
- **测试临时目录**：Windows 脚本把 `TEMP`/`TMP` 指到私有工作根（测试子进程需要可写临时目录，且 Grain 要求数据目录
  私有 DACL）；Linux 脚本把 `TMPDIR` 指到 ext4 工作根。
- **50k 语料 provenance**：`scale-50k-<platform>.json` 的 `corpus.source`/`corpus.preparation` 明确记录语料是脚本
  生成的合成 Markdown，还是复用已准备的 P0 preflight 语料（复制后清除运行时残留）。两种口径都只用于**信息性**观测，
  不是 §9.1 预算，也不放宽 §6.8 的 20000 文件上限。
