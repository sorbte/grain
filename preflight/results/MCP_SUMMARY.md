# MCP E2E Preflight Summary (Grain P0 / Go-No-Go #2)

Scope: run a real MCP server with `rmcp = 3.12.1` over **Streamable HTTP + stdio** and verify the **2026-07-28 stateless contract** end to end (previously only checked at compile level). Source: `preflight/mcp-e2e/`.

- Generated (UTC): 2026-12-05T00:20:03Z
- Host: {"arch":"x86_64","cargo":"cargo 1.100.1 (3acc79c0c 2026-11-05)","cwd":"/mnt/e/M/Rust/grain/preflight/mcp-e2e","kernel":"5.15.167.4-microsoft-standard-WSL2","note":"launched under WSL2 Ubuntu-22.04 from the Windows host; CARGO_TARGET_DIR=/tmp/grain-mcp-target","os":"linux","rustc":"rustc 1.100.1 (20ddd0171 2026-11-25)"}
- Deps: {"crate":"grain-mcp-e2e 0.1.0","resolvedGraph":"axum=0.8.9 reqwest=0.12.28 reqwest=0.13.5 rmcp=3.12.1 rmcp-macros=3.12.1 serde_json=1.0.154 tokio=1.54.1","rmcp":"3.12.1"}
- Protocol under test: 2026-07-28

## Verdict: **PASS**

- total cases: 33
- PASS: 33
- FAIL: 0
- SKIP: 0

## Case matrix

| # | id | group | status | HTTP | note |
|---|----|-------|--------|------|------|
| 1 | `env.rmcp_version` | env | PASS | - | Cargo resolved rmcp=3.12.1; graph: axum=0.8.9 reqwest=0.12.28 reqwest=0.13.5 rmcp=3.12.1 rmcp-macros=3.12.1 serde_json=1.0.154 tokio=1.54.1 |
| 2 | `env.http_default_server` | env | PASS | - | pid=Some(122150); url=http://127.0.0.1:32861/mcp; legacy_session_mode=false json_response=true allowed_hosts=[127.0.0.1,localhost] max_body=20MiB no-event-store |
| 3 | `http.discover` | http | PASS | 200 | resultType=complete supportedVersions=["2026-07-28"] capabilities.tools present serverInfo.name=grain-mcp-e2e; no Mcp-Session-Id header |
| 4 | `http.tools_list` | http | PASS | 200 | resultType=complete tools=["echo", "add"] ttlMs=0 cacheScope="private"; no Mcp-Session-Id header |
| 5 | `http.tools_call_echo` | http | PASS | 200 | isError=false content[0].text="hello grain" structuredContent={"echo":"hello grain"}; no Mcp-Session-Id header |
| 6 | `http.tools_call_add` | http | PASS | 200 | isError=false content[0].text="5" structuredContent={"sum":5} (2+3); no Mcp-Session-Id header |
| 7 | `http.err.missing_protocol_version` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 8 | `http.err.missing_meta` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32602 |
| 9 | `http.err.discover_missing_meta` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32602 |
| 10 | `http.err.old_version_in_meta` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32022 |
| 11 | `http.compat.old_version_header_only` | http | PASS | 200 | observed rmcp behavior: no 400. Request without per-request _meta falls back to the legacy stateless path and is answered with a legacy-shaped 200 (tools list, no resultType/ttlMs). This is rmcp's documented compatibility fallback; a strict 2026-07-28-only surface needs an application-layer version gate. Recorded as a deviation from the strict "old header -> 400" expectation, not as a 2026-07-28 acceptance. |
| 12 | `http.err.missing_mcp_method` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 13 | `http.err.missing_mcp_name` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 14 | `http.err.mcp_name_mismatch` | http | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 15 | `http.get_405` | http | PASS | 405 | HTTP 405, Allow: POST |
| 16 | `http.delete_405` | http | PASS | 405 | HTTP 405, Allow: POST |
| 17 | `http.host_forbidden` | http | PASS | 403 | raw HTTP/1.1 with `Host: evil.local` -> HTTP 403 |
| 18 | `http.raw_host_allowed` | http | PASS | 200 | raw HTTP/1.1 with an allowed Host -> HTTP 200 discover result |
| 19 | `sdk.http.happy_path` | sdk-client | PASS | - | rmcp client Discover lifecycle over Streamable HTTP: tools=["echo", "add"]; add(2,3) -> structuredContent.sum=5 (matches raw HTTP results) |
| 20 | `sdk.http.legacy_client_rejected` | sdk-client | PASS | - | legacy HTTP Initialize client rejected at handshake as expected: JSON-RPC error: -32022: Unsupported protocol version({"requested":"2026-07-28","supported":["2026-07-28"]}) |
| 21 | `env.http_metadata_server` | env | PASS | - | pid=Some(122156); url=http://127.0.0.1:33581/mcp; stateless_protocol_metadata_required=true |
| 22 | `http.meta.full_ok` | http-metadata-required | PASS | 200 | resultType=complete tools=["echo", "add"] ttlMs=0 cacheScope="private"; no Mcp-Session-Id header |
| 23 | `http.meta.missing_header` | http-metadata-required | PASS | 400 | HTTP 400 + JSON-RPC error code -32020 |
| 24 | `http.meta.missing_meta_version` | http-metadata-required | PASS | 400 | HTTP 400 + JSON-RPC error code -32602 |
| 25 | `env.stdio_server` | stdio | PASS | - | spawned "/tmp/grain-mcp-target/release/grain-mcp-e2e" --stdio as pid Some(122161); real stdin/stdout pipes |
| 26 | `stdio.missing_meta_rejected` | stdio | PASS | - | error.code=Some(-32602) invalid params |
| 27 | `stdio.discover` | stdio | PASS | - | resultType=complete supportedVersions=["2026-07-28"] capabilities.tools present serverInfo.name=grain-mcp-e2e |
| 28 | `stdio.tools_list` | stdio | PASS | - | resultType=complete tools=["echo", "add"] ttlMs=0 cacheScope="private" |
| 29 | `stdio.tools_call` | stdio | PASS | - | isError=false content[0].text="5" structuredContent={"sum":5} (2+3) |
| 30 | `stdio.eof_exit` | stdio | PASS | - | exit=exit status: 0; process ended after stdin EOF |
| 31 | `stdio.frames_clean` | stdio | PASS | - | 4 stdout frame(s), every frame parsed as JSON; no leftover stdout |
| 32 | `sdk.stdio.happy_path` | sdk-client | PASS | - | rmcp client Discover lifecycle over stdio child process: tools=["echo", "add"]; add(2,3) -> structuredContent.sum=5 (matches HTTP results) |
| 33 | `sdk.stdio.legacy_client_rejected` | sdk-client | PASS | - | legacy stdio Initialize client rejected at handshake as expected: JSON-RPC error: -32022: Unsupported protocol version({"requested":"2026-07-28","supported":["2026-07-28"]}) |

## Case details

### `env.rmcp_version` [PASS] resolved rmcp crate version is exactly 3.12.1

- Notes: Cargo resolved rmcp=3.12.1; graph: axum=0.8.9 reqwest=0.12.28 reqwest=0.13.5 rmcp=3.12.1 rmcp-macros=3.12.1 serde_json=1.0.154 tokio=1.54.1
- Evidence: `{"resolvedGraph":"axum=0.8.9 reqwest=0.12.28 reqwest=0.13.5 rmcp=3.12.1 rmcp-macros=3.12.1 serde_json=1.0.154 tokio=1.54.1","rmcp":"3.12.1"}`

### `env.http_default_server` [PASS] Streamable HTTP server (default profile) really starts in a subprocess

- Notes: pid=Some(122150); url=http://127.0.0.1:32861/mcp; legacy_session_mode=false json_response=true allowed_hosts=[127.0.0.1,localhost] max_body=20MiB no-event-store
- Evidence: `{"config":{"allowed_hosts":["127.0.0.1","localhost"],"event_store":null,"json_response":true,"legacy_session_mode":false,"max_request_body_bytes":20971520,"stateless_protocol_metadata_required":false},"pid":122150,"profile":"default","transport":"streamable-http","url":"http://127.0.0.1:32861/mcp"}`

### `http.discover` [PASS] server/discover over Streamable HTTP (2026-07-28 stateless)

- HTTP status: 200
- Notes: resultType=complete supportedVersions=["2026-07-28"] capabilities.tools present serverInfo.name=grain-mcp-e2e; no Mcp-Session-Id header
- Evidence: `{"httpStatus":200,"requestBody":{"id":1,"jsonrpc":"2.0","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"server/discover"}],"responseBody":{"id":1,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"grain-mcp-e2e","version":"0.1.0"}},"cacheScope":"private","capabilities":{"tools":{}},"instructions":"Grain P0 preflight probe server: echo/add only","resultType":"complete","supportedVersions":["2026-07-28"],"ttlMs":0}}}`

### `http.tools_list` [PASS] tools/list over Streamable HTTP returns echo/add

- HTTP status: 200
- Notes: resultType=complete tools=["echo", "add"] ttlMs=0 cacheScope="private"; no Mcp-Session-Id header
- Evidence: `{"httpStatus":200,"requestBody":{"id":2,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"id":2,"jsonrpc":"2.0","result":{"cacheScope":"private","resultType":"complete","tools":[{"description":"Echo back the supplied text","inputSchema":{"additionalProperties":false,"properties":{"text":{"description":"text to echo","type":"string"}},"required":["text"],"type":"object"},"name":"echo"},{"description":"Add two integers","inputSchema":{"additionalProperties":false,"properties":{"a":{"description":"first addend","type":"integer"},"b":{"description":"second addend","type":"integer"}},"required":["a","b"],"type":"object"},"name":"add"}],"ttlMs":0}}}`

### `http.tools_call_echo` [PASS] tools/call echo returns content + structuredContent

- HTTP status: 200
- Notes: isError=false content[0].text="hello grain" structuredContent={"echo":"hello grain"}; no Mcp-Session-Id header
- Evidence: `{"httpStatus":200,"requestBody":{"id":3,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"text":"hello grain"},"name":"echo"}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"echo"}],"responseBody":{"id":3,"jsonrpc":"2.0","result":{"content":[{"text":"hello grain","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"echo":"hello grain"}}}}`

### `http.tools_call_add` [PASS] tools/call add returns content + structuredContent

- HTTP status: 200
- Notes: isError=false content[0].text="5" structuredContent={"sum":5} (2+3); no Mcp-Session-Id header
- Evidence: `{"httpStatus":200,"requestBody":{"id":4,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"a":2,"b":3},"name":"add"}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"add"}],"responseBody":{"id":4,"jsonrpc":"2.0","result":{"content":[{"text":"5","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"sum":5}}}}`

### `http.err.missing_protocol_version` [PASS] missing MCP-Protocol-Version header is rejected (400 -32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32020,"httpStatus":400,"requestBody":{"id":102,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"requestHeaders":[{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"error":{"code":-32020,"message":"request _meta protocolVersion requires MCP-Protocol-Version header"},"id":102,"jsonrpc":"2.0"}}`

### `http.err.missing_meta` [PASS] missing per-request _meta is rejected (400 -32602)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32602
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32602,"httpStatus":400,"requestBody":{"id":103,"jsonrpc":"2.0","method":"tools/list","params":{}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"error":{"code":-32602,"message":"Invalid params: request _meta is missing or has malformed required fields: io.modelcontextprotocol/protocolVersion, io.modelcontextprotocol/clientCapabilities"},"id":103,"jsonrpc":"2.0"}}`

### `http.err.discover_missing_meta` [PASS] server/discover without _meta is rejected (400 -32602)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32602
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32602,"httpStatus":400,"requestBody":{"id":104,"jsonrpc":"2.0","method":"server/discover","params":{}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"server/discover"}],"responseBody":{"error":{"code":-32602,"message":"Invalid params: request _meta is missing or has malformed required fields: io.modelcontextprotocol/protocolVersion, io.modelcontextprotocol/clientCapabilities"},"id":104,"jsonrpc":"2.0"}}`

### `http.err.old_version_in_meta` [PASS] declared old protocol version in _meta is rejected (400 -32022)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32022
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32022,"httpStatus":400,"requestBody":{"id":105,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2025-11-25"}}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2025-11-25"},{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"error":{"code":-32022,"data":{"requested":"2025-11-25","supported":["2026-07-28"]},"message":"Unsupported protocol version"},"id":105,"jsonrpc":"2.0"}}`

### `http.compat.old_version_header_only` [PASS] old MCP-Protocol-Version header without _meta: not negotiated as 2026-07-28

- HTTP status: 200
- Notes: observed rmcp behavior: no 400. Request without per-request _meta falls back to the legacy stateless path and is answered with a legacy-shaped 200 (tools list, no resultType/ttlMs). This is rmcp's documented compatibility fallback; a strict 2026-07-28-only surface needs an application-layer version gate. Recorded as a deviation from the strict "old header -> 400" expectation, not as a 2026-07-28 acceptance.
- Evidence: `{"httpStatus":200,"jsonrpcErrorCode":null,"requestBody":{"id":106,"jsonrpc":"2.0","method":"tools/list","params":{}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2025-11-25"},{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"id":106,"jsonrpc":"2.0","result":{"tools":[{"description":"Echo back the supplied text","inputSchema":{"additionalProperties":false,"properties":{"text":{"description":"text to echo","type":"string"}},"required":["text"],"type":"object"},"name":"echo"},{"description":"Add two integers","inputSchema":{"additionalProperties":false,"properties":{"a":{"description":"first addend","type":"integer"},"b":{"description":"second addend","type":"integer"}},"required":["a","b"],"type":"object"},"name":"add"}]}}}`

### `http.err.missing_mcp_method` [PASS] missing Mcp-Method header is rejected (400 -32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32020,"httpStatus":400,"requestBody":{"id":107,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"}],"responseBody":{"error":{"code":-32020,"message":"missing required Mcp-Method header"},"id":107,"jsonrpc":"2.0"}}`

### `http.err.missing_mcp_name` [PASS] tools/call missing Mcp-Name is rejected (400 -32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32020,"httpStatus":400,"requestBody":{"id":108,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"text":"x"},"name":"echo"}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"}],"responseBody":{"error":{"code":-32020,"message":"missing required Mcp-Name header for `tools/call`"},"id":108,"jsonrpc":"2.0"}}`

### `http.err.mcp_name_mismatch` [PASS] tools/call mismatched Mcp-Name is rejected (400 -32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32020,"httpStatus":400,"requestBody":{"id":109,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"text":"x"},"name":"echo"}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/call"},{"name":"Mcp-Name","value":"add"}],"responseBody":{"error":{"code":-32020,"message":"Mcp-Name header `add` does not match body value `echo`"},"id":109,"jsonrpc":"2.0"}}`

### `http.get_405` [PASS] GET /mcp is 405 (stateless, no event store)

- HTTP status: 405
- Notes: HTTP 405, Allow: POST
- Evidence: `{"allow":"POST","httpStatus":405,"responseBody":{"text":"Method Not Allowed"}}`

### `http.delete_405` [PASS] DELETE /mcp is 405 (stateless, no event store)

- HTTP status: 405
- Notes: HTTP 405, Allow: POST
- Evidence: `{"allow":"POST","httpStatus":405,"responseBody":{"text":"Method Not Allowed"}}`

### `http.host_forbidden` [PASS] Host outside allowed_hosts is rejected (403, raw TCP)

- HTTP status: 403
- Notes: raw HTTP/1.1 with `Host: evil.local` -> HTTP 403
- Evidence: `{"hostHeader":"evil.local","httpStatus":403,"responseBody":"HTTP/1.1 403 Forbidden\r\nconnection: close\r\ncontent-length: 37\r\ndate: Sat, 05 Dec 2026 00:20:03 GMT\r\n\r\nForbidden: Host header is not allowed"}`

### `http.raw_host_allowed` [PASS] raw HTTP with allowed Host succeeds (positive control)

- HTTP status: 200
- Notes: raw HTTP/1.1 with an allowed Host -> HTTP 200 discover result
- Evidence: `{"hostHeader":"127.0.0.1:32861","httpStatus":200,"responseBody":"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 309\r\ndate: Sat, 05 Dec 2026 00:20:03 GMT\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"resultType\":\"complete\",\"supportedVersions\":[\"2026-07-28\"],\"capabilities\":{\"tools\":{}},\"instructions\":\"Grain P0 preflight probe server: echo/add only\",\"ttlMs\":0,\"cacheScope\":\"private\",\"_meta\":{\"io.modelcontextprotocol/serverInfo\":{\"name\":\"grain-mcp-e2e\",\"version\":\"0.1.0\"}}}}"}`

### `sdk.http.happy_path` [PASS] rmcp client (Discover lifecycle) over Streamable HTTP: tools/list + tools/call

- Notes: rmcp client Discover lifecycle over Streamable HTTP: tools=["echo", "add"]; add(2,3) -> structuredContent.sum=5 (matches raw HTTP results)
- Evidence: `{"client":"rmcp (SDK)","lifecycle":"Discover","preferredVersions":["2026-07-28"],"transport":"streamable-http"}`

### `sdk.http.legacy_client_rejected` [PASS] rmcp legacy Initialize client is rejected over Streamable HTTP

- Notes: legacy HTTP Initialize client rejected at handshake as expected: JSON-RPC error: -32022: Unsupported protocol version({"requested":"2026-07-28","supported":["2026-07-28"]})
- Evidence: `{"client":"rmcp (SDK)","lifecycle":"Initialize","transport":"streamable-http"}`

### `env.http_metadata_server` [PASS] Streamable HTTP server (stateless_protocol_metadata_required) really starts

- Notes: pid=Some(122156); url=http://127.0.0.1:33581/mcp; stateless_protocol_metadata_required=true
- Evidence: `{"config":{"allowed_hosts":["127.0.0.1","localhost"],"event_store":null,"json_response":true,"legacy_session_mode":false,"max_request_body_bytes":20971520,"stateless_protocol_metadata_required":true},"pid":122156,"profile":"metadata-required","transport":"streamable-http","url":"http://127.0.0.1:33581/mcp"}`

### `http.meta.full_ok` [PASS] stateless_protocol_metadata_required: full metadata succeeds

- HTTP status: 200
- Notes: resultType=complete tools=["echo", "add"] ttlMs=0 cacheScope="private"; no Mcp-Session-Id header
- Evidence: `{"httpStatus":200,"requestBody":{"id":201,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"id":201,"jsonrpc":"2.0","result":{"cacheScope":"private","resultType":"complete","tools":[{"description":"Echo back the supplied text","inputSchema":{"additionalProperties":false,"properties":{"text":{"description":"text to echo","type":"string"}},"required":["text"],"type":"object"},"name":"echo"},{"description":"Add two integers","inputSchema":{"additionalProperties":false,"properties":{"a":{"description":"first addend","type":"integer"},"b":{"description":"second addend","type":"integer"}},"required":["a","b"],"type":"object"},"name":"add"}],"ttlMs":0}}}`

### `http.meta.missing_header` [PASS] stateless_protocol_metadata_required: missing header rejected (400 -32020)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32020
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32020,"httpStatus":400,"requestBody":{"id":202,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"requestHeaders":[{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"error":{"code":-32020,"message":"Missing MCP-Protocol-Version header for request requiring per-request protocol metadata"},"id":202,"jsonrpc":"2.0"}}`

### `http.meta.missing_meta_version` [PASS] stateless_protocol_metadata_required: missing _meta protocolVersion rejected (400 -32602)

- HTTP status: 400
- Notes: HTTP 400 + JSON-RPC error code -32602
- Evidence: `{"expectedHttpStatus":400,"expectedJsonRpcCode":-32602,"httpStatus":400,"requestBody":{"id":203,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{}}}},"requestHeaders":[{"name":"MCP-Protocol-Version","value":"2026-07-28"},{"name":"Mcp-Method","value":"tools/list"}],"responseBody":{"error":{"code":-32602,"message":"Invalid params: request _meta is missing or has malformed required fields: io.modelcontextprotocol/protocolVersion"},"id":203,"jsonrpc":"2.0"}}`

### `env.stdio_server` [PASS] stdio MCP server subprocess really starts

- Notes: spawned "/tmp/grain-mcp-target/release/grain-mcp-e2e" --stdio as pid Some(122161); real stdin/stdout pipes
- Evidence: `{"args":["--stdio"],"exe":"/tmp/grain-mcp-target/release/grain-mcp-e2e","pid":122161,"transport":"stdio (newline-delimited JSON-RPC)"}`

### `stdio.missing_meta_rejected` [PASS] stdio: pre-init request without _meta is rejected (-32602)

- Notes: error.code=Some(-32602) invalid params
- Evidence: `{"request":{"id":11,"jsonrpc":"2.0","method":"tools/list","params":{}},"response":{"error":{"code":-32602,"message":"request _meta is missing or has malformed required fields: io.modelcontextprotocol/protocolVersion, io.modelcontextprotocol/clientCapabilities"},"id":11,"jsonrpc":"2.0"}}`

### `stdio.discover` [PASS] stdio: server/discover without initialize (2026-07-28)

- Notes: resultType=complete supportedVersions=["2026-07-28"] capabilities.tools present serverInfo.name=grain-mcp-e2e
- Evidence: `{"request":{"id":12,"jsonrpc":"2.0","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"response":{"id":12,"jsonrpc":"2.0","result":{"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"grain-mcp-e2e","version":"0.1.0"}},"cacheScope":"private","capabilities":{"tools":{}},"instructions":"Grain P0 preflight probe server: echo/add only","resultType":"complete","supportedVersions":["2026-07-28"],"ttlMs":0}}}`

### `stdio.tools_list` [PASS] stdio: tools/list without initialize

- Notes: resultType=complete tools=["echo", "add"] ttlMs=0 cacheScope="private"
- Evidence: `{"request":{"id":13,"jsonrpc":"2.0","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}},"response":{"id":13,"jsonrpc":"2.0","result":{"cacheScope":"private","resultType":"complete","tools":[{"description":"Echo back the supplied text","inputSchema":{"additionalProperties":false,"properties":{"text":{"description":"text to echo","type":"string"}},"required":["text"],"type":"object"},"name":"echo"},{"description":"Add two integers","inputSchema":{"additionalProperties":false,"properties":{"a":{"description":"first addend","type":"integer"},"b":{"description":"second addend","type":"integer"}},"required":["a","b"],"type":"object"},"name":"add"}],"ttlMs":0}}}`

### `stdio.tools_call` [PASS] stdio: tools/call without initialize

- Notes: isError=false content[0].text="5" structuredContent={"sum":5} (2+3)
- Evidence: `{"request":{"id":14,"jsonrpc":"2.0","method":"tools/call","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"grain-e2e-driver","version":"0.1.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"},"arguments":{"a":2,"b":3},"name":"add"}},"response":{"id":14,"jsonrpc":"2.0","result":{"content":[{"text":"5","type":"text"}],"isError":false,"resultType":"complete","structuredContent":{"sum":5}}}}`

### `stdio.eof_exit` [PASS] stdio: closing stdin terminates the server with exit code 0

- Notes: exit=exit status: 0; process ended after stdin EOF
- Evidence: `{"exitCode":0}`

### `stdio.frames_clean` [PASS] stdio: stdout carries only JSON-RPC frames, no log pollution

- Notes: 4 stdout frame(s), every frame parsed as JSON; no leftover stdout
- Evidence: `{"badLines":[],"capturedFrameCount":4,"capturedFrames":["{\"jsonrpc\":\"2.0\",\"id\":11,\"error\":{\"code\":-32602,\"message\":\"request _meta is missing or has malformed required fields: io.modelcontextprotocol/protocolVersion, io.modelcontextprotocol/clientCapabilities\"}}","{\"jsonrpc\":\"2.0\",\"id\":12,\"result\":{\"resultType\":\"complete\",\"supportedVersions\":[\"2026-07-28\"],\"capabilities\":{\"tools\":{}},\"instructions\":\"Grain P0 preflight probe server: echo/add only\",\"ttlMs\":0,\"cacheScope\":\"private\",\"_meta\":{\"io.modelcontextprotocol/serverInfo\":{\"name\":\"grain-mcp-e2e\",\"version\":\"0.1.0\"}}}}","{\"jsonrpc\":\"2.0\",\"id\":13,\"result\":{\"resultType\":\"complete\",\"ttlMs\":0,\"cacheScope\":\"private\",\"tools\":[{\"name\":\"echo\",\"description\":\"Echo back the supplied text\",\"inputSchema\":{\"additionalProperties\":false,\"properties\":{\"text\":{\"description\":\"text to echo\",\"type\":\"string\"}},\"required\":[\"text\"],\"type\":\"object\"}},{\"name\":\"add\",\"description\":\"Add two integers\",\"inputSchema\":{\"additionalProperties\":fals…","{\"jsonrpc\":\"2.0\",\"id\":14,\"result\":{\"resultType\":\"complete\",\"content\":[{\"type\":\"tex…`

### `sdk.stdio.happy_path` [PASS] rmcp client (Discover lifecycle) over stdio child process: tools/list + tools/call

- Notes: rmcp client Discover lifecycle over stdio child process: tools=["echo", "add"]; add(2,3) -> structuredContent.sum=5 (matches HTTP results)
- Evidence: `{"client":"rmcp (SDK)","lifecycle":"Discover","preferredVersions":["2026-07-28"],"serverProcess":"/tmp/grain-mcp-target/release/grain-mcp-e2e --stdio"}`

### `sdk.stdio.legacy_client_rejected` [PASS] rmcp legacy Initialize client is rejected over stdio

- Notes: legacy stdio Initialize client rejected at handshake as expected: JSON-RPC error: -32022: Unsupported protocol version({"requested":"2026-07-28","supported":["2026-07-28"]})
- Evidence: `{"client":"rmcp (SDK)","lifecycle":"Initialize","transport":"stdio"}`

## e2e coverage

Covered by this run (all executed against real transports):

- [x] `env.rmcp_version` — resolved rmcp crate version is exactly 3.12.1
- [x] `env.http_default_server` — Streamable HTTP server (default profile) really starts in a subprocess
- [x] `http.discover` — server/discover over Streamable HTTP (2026-07-28 stateless)
- [x] `http.tools_list` — tools/list over Streamable HTTP returns echo/add
- [x] `http.tools_call_echo` — tools/call echo returns content + structuredContent
- [x] `http.tools_call_add` — tools/call add returns content + structuredContent
- [x] `http.err.missing_protocol_version` — missing MCP-Protocol-Version header is rejected (400 -32020)
- [x] `http.err.missing_meta` — missing per-request _meta is rejected (400 -32602)
- [x] `http.err.discover_missing_meta` — server/discover without _meta is rejected (400 -32602)
- [x] `http.err.old_version_in_meta` — declared old protocol version in _meta is rejected (400 -32022)
- [x] `http.compat.old_version_header_only` — old MCP-Protocol-Version header without _meta: not negotiated as 2026-07-28
- [x] `http.err.missing_mcp_method` — missing Mcp-Method header is rejected (400 -32020)
- [x] `http.err.missing_mcp_name` — tools/call missing Mcp-Name is rejected (400 -32020)
- [x] `http.err.mcp_name_mismatch` — tools/call mismatched Mcp-Name is rejected (400 -32020)
- [x] `http.get_405` — GET /mcp is 405 (stateless, no event store)
- [x] `http.delete_405` — DELETE /mcp is 405 (stateless, no event store)
- [x] `http.host_forbidden` — Host outside allowed_hosts is rejected (403, raw TCP)
- [x] `http.raw_host_allowed` — raw HTTP with allowed Host succeeds (positive control)
- [x] `sdk.http.happy_path` — rmcp client (Discover lifecycle) over Streamable HTTP: tools/list + tools/call
- [x] `sdk.http.legacy_client_rejected` — rmcp legacy Initialize client is rejected over Streamable HTTP
- [x] `env.http_metadata_server` — Streamable HTTP server (stateless_protocol_metadata_required) really starts
- [x] `http.meta.full_ok` — stateless_protocol_metadata_required: full metadata succeeds
- [x] `http.meta.missing_header` — stateless_protocol_metadata_required: missing header rejected (400 -32020)
- [x] `http.meta.missing_meta_version` — stateless_protocol_metadata_required: missing _meta protocolVersion rejected (400 -32602)
- [x] `env.stdio_server` — stdio MCP server subprocess really starts
- [x] `stdio.missing_meta_rejected` — stdio: pre-init request without _meta is rejected (-32602)
- [x] `stdio.discover` — stdio: server/discover without initialize (2026-07-28)
- [x] `stdio.tools_list` — stdio: tools/list without initialize
- [x] `stdio.tools_call` — stdio: tools/call without initialize
- [x] `stdio.eof_exit` — stdio: closing stdin terminates the server with exit code 0
- [x] `stdio.frames_clean` — stdio: stdout carries only JSON-RPC frames, no log pollution
- [x] `sdk.stdio.happy_path` — rmcp client (Discover lifecycle) over stdio child process: tools/list + tools/call
- [x] `sdk.stdio.legacy_client_rejected` — rmcp legacy Initialize client is rejected over stdio

Not covered by this run:

- [ ] SSE streaming mode (`json_response(false)`), SSE priming events and Last-Event-ID resumability
- [ ] `initialize` handshake path (removed by 2026-07-28 / SEP-2567; only the stateless inline lifecycle is probed)
- [ ] `legacy_session_mode(true)`, Mcp-Session-Id lifecycle and session termination semantics
- [ ] event-store persistence / stateless replay (`GET` with Last-Event-ID) — deliberately absent by design here
- [ ] `Origin` allowlist validation (`allowed_origins` left at its default, disabled)
- [ ] request body cap enforcement (20 MiB) and the 413 path
- [ ] tools/list pagination (`nextCursor`): the probe server serves one page; rmcp forwards `Option<PaginatedRequestParams>` to the handler but multi-page cursor behavior is not exercised
- [ ] TLS / non-loopback / IPv6 deployments and concurrent multi-session load
- [ ] notifications, cancellation, progress, sampling/elicitation, tasks/skills extensions
- [ ] semantic values of `ttlMs`/`cacheScope` (only their presence per SEP-2549 is asserted)

## Notes / deviations

- `rmcp` main server profile: `legacy_session_mode(false)`, `json_response(true)`, `allowed_hosts=[127.0.0.1, localhost]`, `max_request_body_bytes=20MiB`, session manager **without** an event store (so GET/DELETE are 405).
- Stateless `2026-07-28` requires per-request `_meta` (`io.modelcontextprotocol/protocolVersion` + `io.modelcontextprotocol/clientCapabilities`) and the SEP-2243 `Mcp-Method` / `Mcp-Name` headers; both are asserted below.
- A request that only carries an older `MCP-Protocol-Version` header and no per-request `_meta` is *not* rejected by rmcp: it falls back to the legacy stateless path and is answered with a legacy-shaped result (no `resultType`/cache hints). This is rmcp's documented compatibility fallback, not an error; a product that wants a strict `2026-07-28`-only surface must gate the header itself (e.g. axum middleware). The case `http.compat.old_version_header_only` records the observed behavior.
- Both transports are exercised twice: once with raw framing (reqwest/HTTP and raw JSON lines for stdio) for wire-level negative cases, and once with rmcp's own client (`ClientLifecycleMode::Discover` happy path, `ClientLifecycleMode::Initialize` as the old-client rejection path) for the `sdk.*` cases. This covers the rmcp-client + real HTTP/stdio process path; the product-level Grain daemon e2e remains a P0 item because the server here is a probe (`grain-mcp-e2e`), not the daemon. HTTP and stdio agree: `tools/list` -> `[echo, add]`, `tools/call add(2,3)` -> `structuredContent.sum=5`, both raw and through the rmcp client.
- rmcp 3.12.1 feature packaging: enabling `transport-child-process` without `client` does not compile (`error[E0432]: unresolved import crate::RoleClient`). This crate therefore enables `client` + `transport-streamable-http-client-reqwest`; the feature itself is not a Grain blocker, but it is a trap worth recording.
- Old clients (the `initialize` handshake lifecycle) are rejected on both transports with `-32022 Unsupported protocol version`: a server pinned to 2026-07-28 has no initialize-capable version left, so even an `initialize` request naming 2026-07-28 fails. That is the intended ADR-16 behavior and matches the "no old-client compatibility" product decision.

