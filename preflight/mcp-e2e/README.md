# MCP e2e preflight (rmcp 3.12.1)

P0 Go/No-Go #2：用真实 HTTP + stdio 子进程验证 `rmcp = 3.12.1` 的 **MCP 2026-07-28 stateless** 契约。
`p0-closeout` task 4.7 起，同一 crate 还提供**产品 daemon 目标模式**：对真实 Grain daemon `/mcp` 跑同一组
HTTP 断言（不再只是探针服务）。

- 探针模式结果（历史）：**33/33 PASS，0 FAIL，0 SKIP**（`cargo run --release` exit 0）
- 探针模式证据：`../results/mcp-e2e.json`、`../results/MCP_SUMMARY.md`
- 产品 daemon 模式结果（closeout）：**18/18 PASS**，证据 `../results/p0-closeout/e2e/mcp-product.json`
  + `MCP_PRODUCT_SUMMARY.md` + harness 记录 `mcp-product-harness.json`
- 覆盖（产品模式）：`/health` 字段与不泄露 token/pid/path、`server/discover`、`tools/list`（恰好 14 个
  `kb_*`、无 session 头、ttlMs/cacheScope）、`tools/call` 真写入/读回（`kb_store`→`kb_get`→`kb_list`）、
  401（缺/错 Bearer + `WWW-Authenticate`）、缺 `MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name` 与
  `Mcp-Name` 不匹配 → 400 `-32020`、旧版本头 → 400 `-32022`、`initialize` 老生命周期被拒、GET/DELETE 405。
- 探针模式覆盖：`server/discover`、`tools/list`、`tools/call`（echo/add）、强制头/`_meta`、旧版本 -32022、缺头/缺 `Mcp-Method`/`Mcp-Name` 400、GET/DELETE 405、Host 403、stdio 帧/stdin EOF exit 0、rmcp client happy path、旧 `initialize` 客户端拒绝。
- 未覆盖：SSE/Last-Event-ID、legacy session/event store、Origin allowlist、20 MiB body 413、tools/list 分页、TLS/并发、notifications/cancellation/tasks；产品 stdio 代理由产品级 e2e（见下）覆盖。

## 产品 daemon 模式（p0-closeout 4.7）

```powershell
# 1) 构建两个 release 二进制（mcp-e2e 是独立 workspace，产物在 target/mcp-e2e）
cargo build -p grain --release --locked
$env:CARGO_TARGET_DIR = "$PWD\target\mcp-e2e"
cargo build --release --manifest-path preflight/mcp-e2e/Cargo.toml

# 2) 一条命令：起临时 daemon（临时数据目录 + 空闲端口）→ 跑产品断言 → 停 daemon → 写证据
pwsh -File preflight/mcp-e2e/run-product-e2e.ps1
# 已有二进制时可 -SkipBuild；保留临时数据目录可 -KeepDataDir
```

等价手工步骤（脚本内部执行的就是这些）：

```powershell
# <tmp> 下写 .grain/settings.json：{"v":1,"values":{"daemon.port":<空闲端口>,"daemon.startTimeoutSeconds":120}}
target\release\grain.exe --data-dir <tmp> daemon start
target\mcp-e2e\release\grain-mcp-e2e.exe `
  --target-url http://127.0.0.1:<port>/mcp `
  --token-file <tmp>\.grain\token `
  --out-dir preflight\results\p0-closeout\e2e
target\release\grain.exe --data-dir <tmp> daemon stop
```

产物：

| 文件 | 内容 |
|---|---|
| `preflight/results/p0-closeout/e2e/mcp-product.json` | 产品 daemon HTTP 断言逐项证据（schema `grain/preflight-mcp-product/1`；不记录 token 值） |
| `preflight/results/p0-closeout/e2e/MCP_PRODUCT_SUMMARY.md` | 人类可读汇总（Verdict / case matrix） |
| `preflight/results/p0-closeout/e2e/mcp-product-harness.json` | harness 环境：两个二进制的 sha256/mtime、daemon 启动/停止、端口、e2e exit、git head/dirty |
| `preflight/results/p0-closeout/e2e/mcp-product-harness.log` | harness 运行日志 |

产品 stdio 代理（`grain mcp stdio`）由产品级 e2e 覆盖，不在本模式的 HTTP 断言内；手工复跑：

```powershell
cargo test -p grain --test e2e_acceptance stdio_proxy_mirrors_http_and_exits_zero -- --test-threads=1 --nocapture
```

注意事项：

- 本 crate 是**独立 workspace**（`Cargo.toml` 里有空的 `[workspace]`）：从仓库根直接
  `cargo build --manifest-path preflight/mcp-e2e/Cargo.toml` 需要它，否则 cargo 报
  “current package believes it's in a workspace when it's not”。
- 本机 47821 被 `wslrelay.exe` 占用，所以产品模式脚本总是选空闲端口，不碰用户数据目录。
- token 只用于请求头；报告/harness 仅记录 token 文件路径、长度、是否 64-hex，不记录 token 值。

## 探针模式复跑（历史，WSL2 / Ubuntu）

```bash
cd /mnt/e/M/Rust/grain/preflight/mcp-e2e
export CARGO_TARGET_DIR=/tmp/grain-mcp-target
cargo run --release
```

单模式（调试）：

```bash
cargo run --release -- --serve-http default          # HTTP server, ephemeral port
cargo run --release -- --serve-http metadata-required
cargo run --release -- --stdio                        # stdio server
```

依赖说明：`rmcp` 必须同时启用 `client`（只开 `transport-child-process` 会编译失败 `E0432`）；探针模式结果路径默认写到 `/mnt/e/M/Rust/grain/preflight/results/`，可用 **`GRAIN_E2E_OUT`** 覆盖（见 `src/e2e.rs` 的 `output_dir()`）。
