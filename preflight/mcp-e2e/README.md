# MCP e2e preflight (rmcp 3.12.1)

P0 Go/No-Go #2：用真实 HTTP + stdio 子进程验证 `rmcp = 3.12.1` 的 **MCP 2026-07-28 stateless** 契约。

- 结果：**33/33 PASS，0 FAIL，0 SKIP**（`cargo run --release` exit 0）
- 证据：`../results/mcp-e2e.json`、`../results/MCP_SUMMARY.md`
- 覆盖：`server/discover`、`tools/list`、`tools/call`（echo/add）、强制头/`_meta`、旧版本 -32022、缺头/缺 `Mcp-Method`/`Mcp-Name` 400、GET/DELETE 405、Host 403、stdio 帧/stdin EOF exit 0、rmcp client happy path、旧 `initialize` 客户端拒绝。
- 未覆盖：SSE/Last-Event-ID、legacy session/event store、Origin allowlist、20 MiB body 413、tools/list 分页、TLS/并发、notifications/cancellation/tasks。见 [`../results/MCP_SUMMARY.md`](../results/MCP_SUMMARY.md)。
- 边界：本 crate 的 HTTP/stdio server 是 **探针服务**（serverInfo `grain-mcp-e2e`），不是 Grain daemon；产品级 MCP e2e 在 P0 补测。

## 复跑（WSL2 / Ubuntu）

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

依赖说明：`rmcp` 必须同时启用 `client`（只开 `transport-child-process` 会编译失败 `E0432`）；结果路径默认写到 `/mnt/e/M/Rust/grain/preflight/results/`，可用 **`GRAIN_E2E_OUT`** 覆盖（见 `src/e2e.rs` 的 `output_dir()`）。
