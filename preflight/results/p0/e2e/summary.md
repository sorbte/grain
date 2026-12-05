# P0 产品级验收 e2e 结果（Windows 11 本机）

- 结论：**9/9 用例通过，0 失败**（真实 `grain` 二进制 + 真实 daemon 子进程，单次串行完整运行）；**连续两次完整串行运行均 9/9**（234.05s / 152.14s，第二次为下面 JSON 对应的最终证据）
- 套件：`crates/grain/tests/e2e_acceptance.rs`（新增，仅测试代码；`crates/grain/Cargo.toml` 只加 `[dev-dependencies] tempfile`、`serde_json`）；`cargo clippy -p grain --test e2e_acceptance -- -D warnings` 通过
- 证据：`preflight/results/p0/e2e/product-e2e.json`（逐用例 name/status/ms/command/detail）、`preflight/results/p0/e2e/cargo-test.log`（原始运行日志）
- 本报告所有“通过”均来自下面的复跑命令实际输出，不是推算；没有修改 `crates/grain-core`、`grain-server`、`grain-cli` 产品源码。

## 运行环境

| 项 | 值 |
|---|---|
| 操作系统 | Microsoft Windows 11 专业版 10.0.26100（build 26100，64 位；cmd 显示为“专业版”） |
| 工具链 | `rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo 1.100.1`（固定 `1.100.1-x86_64-pc-windows-gnu`） |
| 被测程序 | `target/debug/grain.exe`（`grain 0.1.0`，debug profile，`env!("CARGO_BIN_EXE_grain")`） |
| 临时目录 | `E:\M\Rust\grain\.buildtmp`（系统 TEMP 对 gcc 不可写；每个用例另用 `tempfile::TempDir` 数据目录） |
| 端口 | 每个用例用 `TcpListener(127.0.0.1:0)` 取空闲端口写入临时 `.grain/settings.json` 的 `daemon.port`（本机 47821 被 `wslrelay.exe` 占用，未使用默认端口） |

## 复跑命令

```powershell
$env:PATH = "C:\Users\xian\.cargo\bin;E:\msys64\ucrt64\bin;$env:PATH"
$env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu"; $env:RUSTUP_AUTO_INSTALL = "0"
$env:TEMP = "E:\M\Rust\grain\.buildtmp"; $env:TMP = $env:TEMP
cd E:\M\Rust\grain
cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture
```

- **必须 `--test-threads=1`**：用例各自启停真实 daemon 进程，串行运行避免端口/锁/进程调度相互干扰。
- debug profile 是默认口径：套件依赖 `CARGO_BIN_EXE_grain`，`cargo test -p grain --test e2e_acceptance` 会自动先构建 debug `grain.exe`。要测 release 二进制需 `cargo test -p grain --release --test e2e_acceptance -- --test-threads=1 --nocapture`（本轮未跑 release，证据为 debug）。
- 单个用例过滤复跑：`cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture <case_name>`（见下表/JSON 的 `command`）。
- 每个用例结束会打印 `E2E_CASE\t<name>\t<pass|fail>\t<ms>\t<detail>`；`product-e2e.json` 由该真实输出解析生成。

## 用例结果（最终证据运行，总耗时 152.14s；两次运行均 9/9）

| # | 用例 | 结果 | ms | 覆盖的验收点 |
|---|---|---|---|---|
| 1 | `daemon_lifecycle_start_health_record_stop` | pass | 24842 | 验收 1/26 基础：临时 settings+空闲端口 `daemon start` → `/health` 字段（version/protocolVersion/ready/indexReady/state/host，不含 token）→ `daemon.json` pid/port/protocolVersion/state → clean stop（CLI 报“已停止”、`/health` 失联、进程退出、daemon.json pid 为 null/缺省、可再次启动） |
| 2 | `mcp_http_tools_auth_version_and_crud` | pass | 10710 | 验收 23/24 相关：tools/list 恰好 8 个 `kb_*`（无 `secret_*`/`staging_*`/`kb_status`）；CJK title/project/keywords/body 的 kb_store→kb_get/kb_list/kb_search 一致；非法参数 E_INVALID；无/错 Bearer 401 且无副作用；缺 `MCP-Protocol-Version` 400；旧版本头 `2025-03-26` 400（-32022） |
| 3 | `mcp_http_8mib_round_trip_and_limits` | pass | 36413 | 验收 24：8 MiB（`MAX_BODY_BYTES`，`\n` 分隔合法字符）经 MCP HTTP kb_store→kb_get 完整往返（长度/逐字节/哈希一致），再用 `IpcClient notes.get` 校验同一正文；8 MiB+1 与含 U+0007 正文被 E_INVALID 拒绝且 `kb_list` 无新增、磁盘权威文件不变 |
| 4 | `stdio_proxy_mirrors_http_and_exits_zero` | pass | 10837 | 验收 10（stdio 半）：真实 `grain --data-dir <tmp> mcp stdio` 子进程，NDJSON server/discover→tools/list→tools/call kb_list；与 HTTP 的 tools/list、kb_list 结果一致；stdout 只有协议帧（无日志污染）；关 stdin 后 exit 0 |
| 5 | `cli_contract_exit_codes_and_json_stdout` | pass | 11437 | 验收 21 + CLI 契约：未运行 `daemon status` 退 0；未知命令退 2（stderr 有可用命令）；`notes get` 不存在退 3 + stderr `E_NOT_FOUND`；`notes search` 零命中退 1 + `data.context.reason`，且仅 `no_results` 才输出“知识库没有”（本轮 reason=no_results）；`--json` 成功 stdout 恰好一个 JSON 对象 |
| 6 | `crash_recovery_restart_and_second_instance_lock` | pass | 15705 | 验收 1/8.9：写 2 篇笔记→`taskkill /F` 硬杀 daemon→重启（残留 `daemon.lock`/陈旧 daemon.json 不阻止启动，pid 被新 pid 覆盖）→两篇内容一致；运行中第二实例 `daemon start --foreground` 退 3 且 stderr 含 `E_LOCKED` 与持有者 pid；原 daemon 仍健康；clean stop 后 pid=null |
| 7 | `index_rebuild_conflict_and_accept_external` | pass | 13249 | 验收 6/8.5：外部改写已登记笔记→`grain index rebuild` 退 3、stderr 含 `E_CONFLICT` 与路径、未采用外部字节；`--accept-external` 成功（`rows=`）后 `kb_get` 返回外部字节、磁盘保留外部字节 |
| 8 | `watch_drift_restore_and_evidence` | pass | 15661 | 验收 4/8.6：外部改写已登记笔记→watch 留证到 `.grain/drift/<ts>/notes/...`（证据含外部字节）→磁盘原子还原为权威字节→`kb_get` 仍返回权威内容；`drift list --json` 能列出批次 |
| 9 | `windows_non_ascii_notes_and_doctor` | pass | 13281 | 验收 11（Windows）：非 ASCII title/project 笔记写入/读取/搜索/CLI `--json` 读取；“知识库”项目、CJK 标题 + 192 字符长标题；`doctor check` 健康退 0，存在未登记文件时退 3（ok=false 且列出 issues）；`doctor check --fix-acl` 退 0/3 不 panic |

失败用例也会打印 `E2E_CASE ... fail` 并让 `cargo test` 失败；本文件与 JSON 中没有任何“失败改通过”的记录。

## 未覆盖项 / 局限（如实记录）

1. **Linux ext4 双平台**：本机为 Windows 11，未在 Linux/WSL ext4 上复跑；需在 ext4 数据目录上用同一命令复跑（不要在 `/mnt/*`）。
2. **release 二进制**：本轮证据是 debug profile；release 复跑命令见上，但未执行。
3. **50k 索引重建 / 稳态 RSS / bench 数字**（验收 27、任务 4.8/4.9）：由 bench 任务单独取证，不在本套件。
4. **8 MiB 正文经 stdio 传输**：未测；stdio 用例只验证 tools/list 与 kb_list 与 HTTP 一致，8 MiB 往返已在 HTTP + IPC 两条路径验证。
5. **HTTP 请求体超限 413、token 轮换后旧 token 立即 401、旧 `initialize` 客户端被拒**：由 `grain-server` 的 e2e/单元测试覆盖（`crates/grain-server/src/e2e_tests.rs`），本套件不重复。
6. **断电级 fsync 持久性**、真实语料 p95、审计/备份/分享等 P1 能力：不属于 P0 验收范围。
7. `daemon.json` 正常退出时 pid 字段由 serde `skip_serializing_if` **省略**（语义等价于 null/None），测试按“null 或缺省”接受；如需严格输出 `"pid": null` 属于契约措辞差异，不是本次 e2e 的失败项。

## 观察与发现

- **未发现产品 bug**：完整串行运行 9/9 通过，未出现 panic、残留 daemon 进程或数据目录污染（用例通过 `tempfile::TempDir` + `Drop` 收尾，daemon 均已 stop/kill 并 wait）。
- 耗时受机器负载影响（本机同时有其他 cargo/bench 进程时，单用例 10–55s）；套件内没有超过 2–3 分钟的用例，50k 级场景按要求不放入本套件。
- 测试通过 `<data>/.grain/token` 读取 Bearer token、用裸 `TcpStream` 发 HTTP/1.1（含 `Accept`/`Content-Type`/`Authorization`/`MCP-Protocol-Version`，`tools/call` 另带 `Mcp-Method`/`Mcp-Name`），`tools/list` 也带 `Mcp-Method: tools/list`（按 `grain-server` e2e 的实际头组合；缺省会被 400 拒绝）。

## 证据文件

| 文件 | 说明 |
|---|---|
| `preflight/results/p0/e2e/product-e2e.json` | 逐用例 `{name,status,ms,command,detail}` + 环境/汇总/未覆盖项（由真实运行日志解析） |
| `preflight/results/p0/e2e/cargo-test.log` | 完整串行运行的原始 cargo test 输出（含 9 条 `E2E_CASE` 行与 `test result: ok`） |
| `crates/grain/tests/e2e_acceptance.rs` | 验收套件源码（唯一新增测试文件） |
