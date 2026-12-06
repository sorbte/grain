# Tasks

> 本 change 全部任务属于 `docs/architecture.md` §13 的 **P1 安全**里程碑，验收 22 是本 change 的退出条件；不混入 P0/P2–P4 或非目标功能。任务按依赖排序：先契约/文档，再 core、轮转、启动、查询/CLI/doctor，最后双平台验收与收尾。

## 1. 契约与文档（先改架构，再改代码）

- [ ] 1.1 按 `design.md` 的「Architecture contract updates」更新 `docs/architecture.md`：§4.3（审计随 Engine 初始化打开并修复，仍保证 ready 前）、§5.7（`audit.repair` 写 `daemon.log` 的字段、`audit tail` limit 默认 100/上限 1000 与时间升序、`entry` 只写相对路径、损坏/空洞与人工归档恢复口径）、§7.1/§7.4/§7.7（`audit.summary` IPC 与 CLI 形状、CLI 不暴露 `--since`、`audit.tail` 参数）、§10.1（轮转恢复行的实现口径）、§10.2/§10.3（磁盘满/审计不可写只做审计 fail-closed、不改变全局 health 的澄清）、§11.2 验收 22（`audit.repair` 落点与链空洞口径）；不改任何既有错误码/限额/MCP 契约。验证：`grep` 到 `audit.repair`/`audit.summary`/`dir_fsync_failed`/验收 22 关键措辞；`openspec validate p1-audit-core --strict` 通过；`git diff docs/architecture.md` 只含本节列出的语义澄清。
- [ ] 1.2 更新 `docs/README.md` 与 `preflight/README.md` 的索引：登记将新增的 `preflight/results/p1-audit-core/` 证据目录（先建目录与 README 索引骨架，运行后填充），说明不改历史预检证据。验证：索引中每个相对链接可解析（`Test-Path`/`test -e`）；`git status` 不含 `preflight/results/p0-*` 下的改动。

## 2. 审计核心：格式、哈希链、fail-closed 追加

- [ ] 2.1 新增 `crates/grain-core/src/audit/` 模块与 `config.rs` 的 `Settings::audit_max_bytes()`/`audit_keep_files()` 访问器；实现 v1 记录结构、`now_rfc3339()` 时间戳、规范 JSON（键按字母序/紧凑）与 `hash = sha256(prev_hash + "\n" + json)`，未知 `v` 按 damage 处理。验证：`cargo test -p grain-core audit::` 通过；单测覆盖：字段/枚举齐全、首行 64 个 `0`、两行链校验、改一字节/换 `prev_hash` 后校验失败、`v:2` 行不计数；用 `grep`/`cargo test` 证明模块只使用已有 `sha2`/`hex` 依赖。
- [ ] 2.2 实现 `AuditLog::append_read` 的持久化与 fail-closed：单次写完整行 + `sync_all`；新建文件/轮转后 Linux `fsync_dir`；写/同步失败返回 `E_IO`（ENOSPC → `context.reason=disk_full`；Linux 目录同步失败 → `dir_fsync_failed`），尝试回滚半行，回滚/同步不确定性置 fail-closed；绝不返回半行成功。验证：`cargo test -p grain-core audit::append` 通过；单测注入写失败、文件同步失败、Linux `platform::fail_next_dir_fsync` 三种场景均为 `E_IO` 且无成功记录；断言半行不会出现在下一次读取中。
- [ ] 2.3 提供并冻结供 `p1-secrets-agent` 调用的 API：`Engine::append_read_audit(channel, entry, op, result)` + `AuditChannel/AuditOp/AuditResult` 公开类型；写一个测试专用「返回明文」探针，证明 `append` 失败时探针返回 `E_IO` 且不产出明文（成功路径才返回）；在 `docs/architecture.md` §5.7 已写的 API 语义与 Rust doc comment 中注明「成功=已 fsync；调用方 MUST 先 append 再返回明文」。验证：`cargo test -p grain-core audit::api` 通过；`cargo doc`/`cargo check` 无 warning；把 API 签名与语义记录到 `preflight/results/p1-audit-core/README.md`，供 `p1-secrets-agent` 对齐。
- [ ] 2.4 在 `Engine::open_with_settings` 内接入 `AuditLog::open`（启动扫描/修复入口），在 `EngineState` 保存修复报告与 fail-closed 原因，暴露 `audit_status()/audit_tail()/audit_summary()/audit_verify()` 与 `announce_audit_repair()`；保证 Engine 单测/bench 仍可打开、审计失败不阻塞 notes 读取但 append 失败。验证：`cargo test -p grain-core engine::` 通过；单测证明审计打开失败时 Engine 仍能列出 notes、`append_read_audit` 返回 `E_IO`。

## 3. 轮转与轮转崩溃恢复

- [ ] 3.1 实现轮转（`audit.maxBytes`/`audit.keepFiles`，默认 16 MiB/5）：写入会超阈值时最旧先改（淘汰 `.keepFiles`，`i` 从 `keepFiles-1` 递减 `.i→.i+1`，`current→.1`，新建空 current），目标不存在才 rename、不覆盖保留段；Linux 轮转后 `fsync_dir`，Windows best-effort；新段首行承接上一段末哈希。验证：`cargo test -p grain-core audit::rotate` 通过；单测断言顺序、保留份数、跨段链衔接、目标已存在时不覆盖、`audit.maxBytes` 边界（刚好阈值/超过一行）、Linux 目录 fsync 注入失败为 `E_IO`/`dir_fsync_failed`。
- [ ] 3.2 实现轮转崩溃恢复：current 缺失时新建并承接最后存活段哈希；编号空洞容忍；识别「已移位后缀」从断点续做；无法分类时保留全部文件、允许 current 临时超阈值并由 `doctor` 报 `audit.rotation_anomaly`；读取/校验只报空洞不丢行。验证：`cargo test -p grain-core audit::recover` 通过；单测构造「删除最旧后/两次 rename 之间/current→.1 后/新建 current 前」等中间态，断言恢复后可继续 append、链校验只报空洞、所有保留行逐字节仍在；单测覆盖「来源与目标同时存在」的歧义态不删除任何文件。
- [ ] 3.3 崩溃注入：新增/扩展故障注入入口，在轮转每个 rename 边界前使进程崩溃（测试用重建中间态或子进程 kill -9），重启后断言 `audit tail` 可读、链校验 hole 集合符合预期、已 fsync 行不丢。验证：`cargo test -p grain-core audit::crash_rotation` 通过；每个边界一个用例（编号空洞、缺 current、catch-all 歧义）；测试目录用 `tempfile`，不触碰用户数据。

## 4. 启动修复、`audit.repair` 与 daemon ready

- [ ] 4.1 实现 `AuditLog::open` 的启动修复：完整行逐条校验；无换行的完整 JSON 补换行保留（不截断）；未闭合尾行截断到最后一个 `\n`（无换行截到 0）并 `sync_all`；中间行不可解析/链不匹配时不改数据、置 fail-closed 并记录 `{segment,line,reason}`；修复幂等。验证：`cargo test -p grain-core audit::repair` 通过；单测覆盖半行截断、完整 JSON 缺换行保留、中间行损坏不截断、重复启动不重复修复、截断后 `prev_hash` 续链。
- [ ] 4.2 daemon 在安装 event sink 后、发布 `ready` 前调用 `announce_audit_repair()`，把 `{"v":1,"ts":...,"event":"audit.repair","segment":"audit.jsonl","truncatedBytes":N,"reason":"partial_tail"}` 写入 `daemon.log`；不安全修复失败时不发成功事件、记录 WARN/ERROR 并靠 `doctor` 暴露，明文读取仍以 fail-closed 方式返回 `E_IO`。验证：`cargo test -p grain-server daemon::audit` 与 `cargo test -p grain-core audit::` 通过；集成测试构造半行后启动 daemon，断言 `daemon.log` 恰有一条 `audit.repair`、`/health.ready` 为 true、首条新记录 `prev_hash` 承接修复前末哈希；不安全修复用例断言无 `audit.repair` 且 secret 读取路径探针返回 `E_IO`。

## 5. 只读查询、IPC、CLI 与 doctor

- [ ] 5.1 实现 core 只读查询：`tail(limit)` 最近 N 条按时间升序（默认 100/上限 1000，越界 `E_INVALID`），`summary(since?)` 返回 `{total,byChannel,byOp,lastAt}`（空日志 `lastAt=null`），`verify()` 全量扫描返回 holes/damage 且不修改文件；扫描范围含 damage 时查询返回 `E_IO`，编号空洞不算损坏。验证：`cargo test -p grain-core audit::read` 通过；单测覆盖顺序/limit、空日志、since 过滤、损坏→`E_IO`、查询前后文件字节与 mtime 不变。
- [ ] 5.2 注册 IPC：`protocol::IPC_METHODS` 增 `audit.summary`（`audit.tail` 去掉未实现占位），新增参数/结果类型并对齐 §7.7 camelCase；`grain-server/src/ipc.rs` dispatch 两个方法（`since` 非法 → `E_INVALID`）。验证：`cargo test -p grain-core protocol` 与 `cargo test -p grain-server ipc` 通过；契约测试断言 CLI 使用的两个方法名都在 `IPC_METHODS` 中；手工 `grain daemon start` 后 `audit.tail`/`audit.summary` 返回值形状符合 §7.4/§7.7。
- [ ] 5.3 CLI：新增 `grain audit tail [--limit <n>] [--json]`、`grain audit summary [--json]`（clap + dispatch + `human.rs` 输出 + `json_mode`），`audit summary` 人类输出固定声明「审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除」；退出码：成功 0、非法 limit 2、审计不可读/损坏 3；只读命令不创建 `notes/`/`secrets/` 骨架、不修改审计文件。验证：`cargo test -p grain-cli` 与 `cargo test -p grain` 通过；单测/集成断言 JSON 形状、`--limit 0`/超上限退 2、损坏审计退 3、运行前后 `audit.jsonl*` 字节不变、无用户骨架；`grain audit summary` 人类输出 grep 到限制声明。
- [ ] 5.4 doctor：普通检查报告缓存的审计 fail-closed/损坏状态（`audit.damaged`，含人工归档修复指引，发现问题仍退 3）；`--deep` 调 `audit_verify()` 报 `audit.corrupt_line`/`audit.chain_gap`/`audit.rotation_anomaly`（details 含段/行/原因），不自动修复或删除；正常轮转的编号空洞/chain-start 未验证不报。验证：`cargo test -p grain-core doctor` 通过；单测构造坏行/缺段/歧义轮转态，断言 finding code、details 与退出码；断言 doctor 前后审计文件不变。

## 6. 双平台与验收 22（故障注入 e2e）

- [ ] 6.1 Windows 11 x64 验证：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`；跑验收 22 e2e（轮转中途 kill -9、末行半行 + `audit.repair`、链校验只报空洞、审计不可写时测试调用方 fail-closed）；记录 REP 与 binary sha 下的审计单次 append p95（信息性）。验证：命令全绿；证据写 `preflight/results/p1-audit-core/windows/`（含命令、binary sha、结果 JSON）；失败/未验证项如实标 ❌，不得写通过。
- [ ] 6.2 Linux x64/ext4 验证：数据目录必须在 ext4（不得 `/mnt/*`），跑同 6.1 的全部门禁与验收 22 e2e；额外注入 Linux 目录 fsync 失败（`platform::fail_next_dir_fsync`）并验证 append `E_IO`/`dir_fsync_failed`；kill -9 轮转恢复。验证：命令全绿；证据写 `preflight/results/p1-audit-core/linux/`；确认 `df -T`/挂载信息证明 ext4；失败项如实记录。
- [ ] 6.3 在 `crates/grain/tests/e2e_acceptance.rs` 增加验收 22 用例（真实 daemon + 临时数据目录 + 真实 IPC）：轮转各阶段 kill -9 后重启可读且无已 fsync 行丢失、末行半行截断并记录 `audit.repair`、缺 current 承接哈希、审计不可写时明文读取探针 fail-closed。验证：`cargo test -p grain --test e2e_acceptance audit_rotation_crash`（示意名）通过；测试只使用临时目录；用例名/断言与 §11.2 22 对应并写入证据 README。

## 7. 集成验收与文档收尾

- [ ] 7.1 全量集成：双平台 `cargo fmt/clippy/test` + 现有 e2e 全绿；确认未改 MCP 工具面/错误码表，`git diff` 只含本 change 允许的契约增量；跑 `openspec validate p1-audit-core --strict`。验证：命令退出 0 且输出 PASS；`git diff --name-only` 复核；`openspec validate` 无 warning/error。
- [ ] 7.2 补齐 `preflight/results/p1-audit-core/README.md` 证据索引（命令、原始 JSON/日志路径、复跑方式、✅/❌/❌未验证标注），更新 `docs/README.md`/`preflight/README.md` 链接；如新增 P1 验收报告骨架则登记（不伪造结果）。验证：所有链接可解析；README 中每个数字都有对应证据路径；未验证项标 ❌。

## Workflow follow-up

- 实现完成并双平台验证后，通知 `p1-secrets-agent` 的负责人按本 change 的 `append_read_audit` 契约接线 `secret_get`/`secret_resolve`/`vault get`/`merge_read`/`snapshot_read`，并在其 change 里补真实 fail-closed e2e。
- 独立 verify（spec 与实现对照、验收 22 证据复核）通过后再 `openspec archive p1-audit-core`；归档后确认 `openspec/specs/audit/spec.md` 已生成、`cli-contract`/`local-daemon` delta 已合入。
- 本 change 不实现 vault / `secret_*` / `kb_status` / P2–P3；审计全局 health 状态（§10.2）的澄清留给架构/后续 change，不得在归档前静默标记已满足。
