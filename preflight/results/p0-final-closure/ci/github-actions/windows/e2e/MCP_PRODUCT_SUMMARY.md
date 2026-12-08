# MCP Product-daemon E2E Summary (Grain P0 closeout task 4.7)

Scope: run the 2026-07-28 stateless HTTP assertions from `preflight/mcp-e2e` against a **real Grain daemon** `/mcp` (Bearer token read from the daemon's `.grain/token`), not the in-crate probe server. Source: `preflight/mcp-e2e/src/product.rs`.

- Generated (UTC): 2026-12-08T21:56:22Z
- Host: {"arch":"x86_64","cargo":"cargo 1.100.1 (3acc79c0c 2026-11-05)","cwd":"D:\\a\\grain\\grain","kernel":"Microsoft Windows [Version 10.0.26100.33828]","os":"windows","rustc":"rustc 1.100.1 (20ddd0171 2026-11-25)"}
- Target: http://127.0.0.1:53087/mcp
- Token file: D:\a\grain\grain\.buildtmp\mcp-product-e2e-9434e74e\.grain\token
- Protocol under test: 2026-07-28

## Verdict: **PASS**

- total cases: 21
- PASS: 21
- FAIL: 0
- SKIP: 0

## Case matrix

| # | id | status | HTTP | note |
|---|----|--------|------|------|
| 1 | `env.token_file` | PASS | - | read D:\a\grain\grain\.buildtmp\mcp-product-e2e-9434e74e\.grain\token (length 64, lowercase/uppercase hex); value not recorded |
| 2 | `env.health_reachable` | PASS | 200 | GET http://127.0.0.1:53087/health -> HTTP 200 |
| 3 | `product.health` | PASS | 200 | protocolVersion=2026-07-28; ready=true indexReady=true state=ready |
| 4 | `product.discover` | PASS | 200 | supportedVersions=[String("2026-07-28")] serverInfo.name=grain |
| 5 | `product.tools_list` | PASS | 200 | tools=["kb_delete", "kb_get", "kb_list", "kb_man", "kb_rename", "kb_search", "kb_status", "kb_store", "kb_update", "secret_delete", "secret_get", "secret_list", "secret_resolve", "secret_set"]; no Mcp-Session-Id; ttlMs/cacheScope present |
| 6 | `product.secret_agent_gate.list` | PASS | 200 | structuredContent={"entries":[],"limit":100,"offset":0,"total":0} |
| 7 | `product.secret_agent_gate.missing_key` | PASS | 200 | text=错误 [E_AUTH]: HTTP MCP 的 secret_* 工具需要 X-Grain-Agent-Key 头（64 个十六进制字符，可带连字符）；kb_* 工具不需要 |
| 8 | `product.secret_agent_gate.invalid_key` | PASS | 200 | text=错误 [E_AUTH]: X-Grain-Agent-Key 格式非法：需要 64 个十六进制字符（可带连字符） |
| 9 | `product.tools_call_kb_store` | PASS | 200 | created notes/mcp-e2e/mcp-e2e 产品探针 766982.md |
| 10 | `product.tools_call_kb_get` | PASS | 200 | body matches (65 chars); path=notes/mcp-e2e/mcp-e2e 产品探针 766982.md |
| 11 | `product.tools_call_kb_list` | PASS | 200 | project=mcp-e2e paths=["notes/mcp-e2e/mcp-e2e 产品探针 766982.md"] |
| 12 | `product.auth_401_missing_bearer` | PASS | 401 | HTTP 401; WWW-Authenticate: Bearer |
| 13 | `product.auth_401_wrong_bearer` | PASS | 401 | HTTP 401 |
| 14 | `product.header_missing_protocol_version` | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 15 | `product.header_missing_mcp_method` | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 16 | `product.header_missing_mcp_name` | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 17 | `product.header_mismatched_mcp_name` | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 18 | `product.old_version_rejected` | PASS | 400 | HTTP 400 + JSON-RPC error code -32022 |
| 19 | `product.old_client_initialize_rejected` | PASS | 200 | JSON-RPC error code -32022; no Mcp-Session-Id |
| 20 | `product.stateless_get_405` | PASS | 405 | HTTP 405; Allow: POST |
| 21 | `product.stateless_delete_405` | PASS | 405 | HTTP 405; Allow: POST |

## Case details

### `env.token_file` [PASS] daemon token file is readable and has the documented 64-hex shape

- Notes: read D:\a\grain\grain\.buildtmp\mcp-product-e2e-9434e74e\.grain\token (length 64, lowercase/uppercase hex); value not recorded
- Evidence: `{"tokenFile":{"is64hex":true,"length":64,"path":"D:\\a\\grain\\grain\\.buildtmp\\mcp-product-e2e-9434e74e\\.grain\\token"}}`

### `env.health_reachable` [PASS] product daemon /health answers (unauthenticated)

- HTTP status: 200
- Notes: GET http://127.0.0.1:53087/health -> HTTP 200
- Evidence: `{"body":{"host":"runnervmadfh8","indexReady":true,"protocolVersion":"2026-07-28","ready":true,"state":"ready","version":"0.1.0"},"httpStatus":200,"url":"http://127.0.0.1:53087/health"}`

### `product.health` [PASS] /health has the documented fields and no secrets

- HTTP status: 200
- Notes: protocolVersion=2026-07-28; ready=true indexReady=true state=ready
- Evidence: `{"request":{"method":"GET","url":"http://127.0.0.1:53087/health"},"response":{"body":{"host":"runnervmadfh8","indexReady":true,"protocolVersion":"2026-07-28","ready":true,"state":"ready","version":"0.1.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"120"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":200}}`

### `product.discover` [PASS] server/discover advertises only 2026-07-28, tools capability and serverInfo=grain

- HTTP status: 200
- Notes: supportedVersions=[String("2026-07-28")] serverInfo.name=grain
- Evidence: `{"request":{"body":{"id":1,"jsonrpc":"2.0","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"server/discover"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":1,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"grain","version":"0.1.0"}},"cacheScope":"private","capabilities":{"tools":{}},"instructions":"Grain 本地优先知识库。P1 提供 14 个工具：8 个 kb_* + kb_status + 5 个 secret_*（secret_* 需要 Bearer 与 X-Grain-Agent-Key 双凭据）；调用 kb_man 获取完整使用手册。","resultType":"complete","supportedVersions":["2026-07-28"],"ttlMs":0}},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"453"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":200}}`

### `product.tools_list` [PASS] tools/list returns exactly the fourteen P1 tools (8 kb_* + kb_status + 5 secret_*) with 2026-07-28 shape

- HTTP status: 200
- Notes: tools=["kb_delete", "kb_get", "kb_list", "kb_man", "kb_rename", "kb_search", "kb_status", "kb_store", "kb_update", "secret_delete", "secret_get", "secret_list", "secret_resolve", "secret_set"]; no Mcp-Session-Id; ttlMs/cacheScope present
- Evidence: `{"request":{"body":{"id":2,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"truncated":"{\"id\":2,\"jsonrpc\":\"2.0\",\"result\":{\"cacheScope\":\"private\",\"resultType\":\"complete\",\"tools\":[{\"annotations\":{\"destructiveHint\":false,\"idempotentHint\":false,\"readOnlyHint\":true},\"description\":\"检索本地知识库；零命中按 reason 契约返回错误而不是空成功\",\"inputSchema\":{\"additionalProperties\":false,\"properties\":{\"limit\":{\"maximum\":100,\"minimum\":1,\"type\":\"integer\"},\"project\":{\"type\":\"string\"},\"query\":{\"type\":\"string\"},\"tags\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"}},\"required\":[\"query\"],\"type\":\"object\"},\"name\"…`

### `product.secret_agent_gate.list` [PASS] secret_list is metadata-only: no unlock/agent key required, {entries,total,limit,offset} shape

- HTTP status: 200
- Notes: structuredContent={"entries":[],"limit":100,"offset":0,"total":0}
- Evidence: `{"request":{"body":{"id":4100,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{},"name":"secret_list"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"secret_list"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":4100,"jsonrpc":"2.0","result":{"content":[{"text":"共 0 个密码条目（本页 0 个，仅明文元数据，无需解锁）：\n","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"entries":[],"limit":100,"offset":0,"total":0}}},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"264"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":200}}`

### `product.secret_agent_gate.missing_key` [PASS] HTTP secret_* requires X-Grain-Agent-Key: missing/invalid key is E_AUTH (200 + isError), no plaintext

- HTTP status: 200
- Notes: text=错误 [E_AUTH]: HTTP MCP 的 secret_* 工具需要 X-Grain-Agent-Key 头（64 个十六进制字符，可带连字符）；kb_* 工具不需要
- Evidence: `{"request":{"body":{"id":4101,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"title":"GitHub"},"name":"secret_get"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"secret_get"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":4101,"jsonrpc":"2.0","result":{"content":[{"text":"错误 [E_AUTH]: HTTP MCP 的 secret_* 工具需要 X-Grain-Agent-Key 头（64 个十六进制字符，可带连字符）；kb_* 工具不需要","type":"text"}],"isError":true,"resultType":"complete"}},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"259"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":200}}`

### `product.secret_agent_gate.invalid_key` [PASS] HTTP secret_* requires X-Grain-Agent-Key: missing/invalid key is E_AUTH (200 + isError), no plaintext

- HTTP status: 200
- Notes: text=错误 [E_AUTH]: X-Grain-Agent-Key 格式非法：需要 64 个十六进制字符（可带连字符）
- Evidence: `{"request":{"body":{"id":4101,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"title":"GitHub"},"name":"secret_get"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"secret_get"},{"name":"X-Grain-Agent-Key","value":"not-a-valid-agent-key"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":4101,"jsonrpc":"2.0","result":{"content":[{"text":"错误 [E_AUTH]: X-Grain-Agent-Key 格式非法：需要 64 个十六进制字符（可带连字符）","type":"text"}],"isError":true,"resultType":"complete"}},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"217"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":200}}`

### `product.tools_call_kb_store` [PASS] tools/call kb_store really creates a note through the product daemon

- HTTP status: 200
- Notes: created notes/mcp-e2e/mcp-e2e 产品探针 766982.md
- Evidence: `{"request":{"body":{"id":3,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"body":"product-mode kb_store -> kb_get round trip marker mcp-e2e-product","keywords":["mcp","product"],"project":"mcp-e2e","title":"mcp-e2e 产品探针 766982"},"name":"kb_store"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"kb_store"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":3,"jsonrpc":"2.0","result":{"content":[{"text":"created: notes/mcp-e2e/mcp-e2e 产品探针 766982.md","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"action":"created","path":"notes/mcp-e2e/mcp-e2e 产品探针 766982.md"}}},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"261"},{"na…`

### `product.tools_call_kb_get` [PASS] tools/call kb_get reads back the stored note unchanged

- HTTP status: 200
- Notes: body matches (65 chars); path=notes/mcp-e2e/mcp-e2e 产品探针 766982.md
- Evidence: `{"request":{"body":{"id":4,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"path":"notes/mcp-e2e/mcp-e2e 产品探针 766982.md"},"name":"kb_get"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"kb_get"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":4,"jsonrpc":"2.0","result":{"content":[{"text":"product-mode kb_store -> kb_get round trip marker mcp-e2e-product","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"body":"product-mode kb_store -> kb_get round trip marker mcp-e2e-product","created":"2026-12-08","keywords":["mcp","product"],"path":"notes/mcp-e2e/mcp-e2e 产品探针 766982.md","project":"mcp-e2e","tags":[],"title":"mcp-e2e 产品探针 766982","updated":"2026-12-08"}}},"header…`

### `product.tools_call_kb_list` [PASS] tools/call kb_list includes the newly stored note

- HTTP status: 200
- Notes: project=mcp-e2e paths=["notes/mcp-e2e/mcp-e2e 产品探针 766982.md"]
- Evidence: `{"request":{"body":{"id":5,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"project":"mcp-e2e"},"name":"kb_list"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"kb_list"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"id":5,"jsonrpc":"2.0","result":{"content":[{"text":"共 1 篇笔记（本页 1 篇）：\nnotes/mcp-e2e/mcp-e2e 产品探针 766982.md  mcp-e2e 产品探针 766982\n","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"indexStale":false,"limit":100,"notes":[{"created":"2026-12-08","keywords":["mcp","product"],"path":"notes/mcp-e2e/mcp-e2e 产品探针 766982.md","project":"mcp-e2e","tags":[],"title":"mcp-e2e 产品探针 766982","updated":"2026-12-08"}],"offset":0,"total":1}}},"headers":[{"name":"content-ty…`

### `product.auth_401_missing_bearer` [PASS] missing Bearer token is rejected with 401 and WWW-Authenticate

- HTTP status: 401
- Notes: HTTP 401; WWW-Authenticate: Bearer
- Evidence: `{"expectedHttpStatus":401,"request":{"body":{"id":6,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"code":"E_AUTH","message":"缺少或错误的 Bearer token；请重新读取 .grain/token 或运行 grain mcp rotate-token"},"headers":[{"name":"content-type","value":"application/json"},{"name":"www-authenticate","value":"Bearer"},{"name":"content-length","value":"125"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":401}}`

### `product.auth_401_wrong_bearer` [PASS] wrong Bearer token is rejected with 401

- HTTP status: 401
- Notes: HTTP 401
- Evidence: `{"expectedHttpStatus":401,"request":{"body":{"id":6,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"},{"name":"Authorization","value":"<redacted>"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"code":"E_AUTH","message":"缺少或错误的 Bearer token；请重新读取 .grain/token 或运行 grain mcp rotate-token"},"headers":[{"name":"content-type","value":"application/json"},{"name":"www-authenticate","value":"Bearer"},{"name":"content-length","value":"125"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":401}}`

### `product.header_missing_protocol_version` [PASS] missing MCP-Protocol-Version is rejected with 400 (-32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"request":{"body":{"id":7,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"Mcp-Method","value":"tools/list"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"error":{"code":-32020,"message":"Missing MCP-Protocol-Version header for request requiring per-request protocol metadata"},"id":7,"jsonrpc":"2.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"148"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":400}}`

### `product.header_missing_mcp_method` [PASS] missing Mcp-Method is rejected with 400 (-32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"request":{"body":{"id":7,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"error":{"code":-32020,"message":"missing required Mcp-Method header"},"id":7,"jsonrpc":"2.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"95"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":400}}`

### `product.header_missing_mcp_name` [PASS] missing Mcp-Name on tools/call is rejected with 400 (-32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"request":{"body":{"id":8,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{},"name":"kb_man"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"error":{"code":-32020,"message":"missing required Mcp-Name header for `tools/call`"},"id":8,"jsonrpc":"2.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"110"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":400}}`

### `product.header_mismatched_mcp_name` [PASS] Mcp-Name that does not match the tools/call body is rejected with 400 (-32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"request":{"body":{"id":8,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{},"name":"kb_man"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"kb_list"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"error":{"code":-32020,"message":"Mcp-Name header `kb_list` does not match body value `kb_man`"},"id":8,"jsonrpc":"2.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"121"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":400}}`

### `product.old_version_rejected` [PASS] pre-2026-07-28 MCP-Protocol-Version is rejected with 400 (-32022), never a legacy session

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32022
- Evidence: `{"expectedHttpStatus":400,"request":{"body":{"id":9,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-mcp-e2e/product-mode","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"Mcp-Method","value":"tools/list"},{"name":"MCP-Protocol-Version","value":"2025-03-26"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"error":{"code":-32022,"data":{"code":"E_UNSUPPORTED","message":"不支持的 MCP 协议版本：2025-03-26；本服务仅支持 2026-07-28，请升级客户端"},"message":"错误 [E_UNSUPPORTED]: 不支持的 MCP 协议版本：2025-03-26；本服务仅支持 2026-07-28，请升级客户端"},"id":null,"jsonrpc":"2.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"323"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":400}}`

### `product.old_client_initialize_rejected` [PASS] old-client `initialize` lifecycle is rejected (no session is created)

- HTTP status: 200
- Notes: JSON-RPC error code -32022; no Mcp-Session-Id
- Evidence: `{"request":{"body":{"id":10,"jsonrpc":"2.0","method":"initialize","params":{"capabilities":{},"clientInfo":{"name":"grain-mcp-e2e-old-client","version":"0.1.0"},"protocolVersion":"2026-07-28"}},"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Content-Type","value":"application/json"},{"name":"Accept","value":"application/json, text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"initialize"}],"method":"POST","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"error":{"code":-32022,"data":{"requested":"2026-07-28","supported":["2026-07-28"]},"message":"Unsupported protocol version"},"id":10,"jsonrpc":"2.0"},"headers":[{"name":"content-type","value":"application/json"},{"name":"content-length","value":"151"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":200}}`

### `product.stateless_get_405` [PASS] stateless GET /mcp is rejected with 405 (not served)

- HTTP status: 405
- Notes: HTTP 405; Allow: POST
- Evidence: `{"request":{"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Accept","value":"text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"}],"method":"GET","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"text":"Method Not Allowed"},"headers":[{"name":"allow","value":"POST"},{"name":"content-length","value":"18"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":405}}`

### `product.stateless_delete_405` [PASS] stateless DELETE /mcp is rejected with 405 (no session to terminate)

- HTTP status: 405
- Notes: HTTP 405; Allow: POST
- Evidence: `{"request":{"headers":[{"name":"Authorization","value":"<redacted>"},{"name":"Accept","value":"text/event-stream"},{"name":"MCP-Protocol-Version","value":"2026-07-28"}],"method":"DELETE","url":"http://127.0.0.1:53087/mcp"},"response":{"body":{"text":"Method Not Allowed"},"headers":[{"name":"allow","value":"POST"},{"name":"content-length","value":"18"},{"name":"date","value":"Tue, 08 Dec 2026 21:56:22 GMT"}],"httpStatus":405}}`

## Not covered by this product-daemon HTTP run

- [ ] server-side concurrency/load behavior
- [ ] SSE mode, event replay and `Mcp-Session-Id` lifecycle (stateless by contract; only the absence of sessions is asserted)
- [ ] TLS / non-loopback deployment
- [ ] the product stdio proxy transport (`grain mcp stdio`); covered by the product e2e test `stdio_proxy_mirrors_http_and_exits_zero`
- [ ] request body cap / 413 path (covered by unit/e2e tests in crates/grain-server)
- [ ] the daemon's `503 E_BUSY` shutdown gate (requires stopping the daemon mid-request)

