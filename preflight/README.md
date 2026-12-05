# Grain preflight workspace

本目录是 P0 实现前的“平台/工具链/Go-No-Go”验证区，不包含 Grain 产品代码。

| 目录 | 用途 | 入口 |
|---|---|---|
| `platform/` | Windows / WSL(Linux) 平台能力探针，输出 JSON 到 `results/` | `probe_windows.ps1`（pwsh 7）、`probe_linux.sh`（WSL） |
| `bench/` | 设计 schema 的 Tantivy 基准（Go/No-Go #1） | `cargo run --release -- --docs 2000` 等（见 `bench/README.md`） |
| `mcp-e2e/` | rmcp 3.12.1 HTTP+stdio 端到端（Go/No-Go #2） | `cargo run --release`（见 `mcp-e2e/README.md`） |
| `ci/` | 双平台 CI 骨架与矩阵（Windows 原生 / Ubuntu gnu / musl） | `preflight-matrix.md`、`windows-smoke.ps1`、`linux-smoke.sh` |
| `results/` | 探针与基准的 JSON/Markdown 输出 | 由各入口生成 |

注意：

- 数据目录探针只在 `$TEMP` / `/tmp` / `/mnt/e/...probe` 下创建临时文件，运行后清理。
- WSL 的 `/mnt/e` 是 drvfs，只用于跨 OS 传递源码/结果；不要把 Cargo target 或 Grain 数据目录放这里。
- 这些验证不是 Grain 端到端验收；P0 里的崩溃矩阵、ACL 全链路、备份/分享等仍需在实现后补测。
