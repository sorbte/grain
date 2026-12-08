# p2-backup-export 验收报告

> **状态：已完成（30/30 任务实现，双平台门禁通过）。** 本文件对应 OpenSpec change `p2-backup-export`
> 的任务 8.6，覆盖导出（包产出面）的验收：`docs/architecture.md` 验收 **8** 的导出半边、验收 **16** 的导出半边、
> §11.1「包格式」行、§10.2 磁盘满，以及 IPC/CLI（任务 7.1–7.3）与双平台/跨平台证据。导入、`--curate`、`--offline`
> 与灾难恢复属 `p2-backup-restore`，不在本报告结论范围。
>
> 证据等级：✅ 已验证（有运行证据）｜📄 报告文字｜🧮 推算｜❌ 未验证。
> 所有数字来自 `preflight/results/p2-backup-export/` 下的运行产物（脚本生成，非手填）；复跑入口见 §9。

## 1. 范围与结论

交付 `grain-core::backup`（阶段 A）之上的 IPC/CLI 接线与验收证据（阶段 B）：

- **IPC `backup.export`**（§7.4 已定义形状的加法登记）：`protocol.rs::IPC_METHODS` 登记、参数/返回类型、
  `grain-server/src/ipc.rs` dispatch；**两阶段调度**——writer 线程只跑毫秒级快照
  （`Engine::backup_snapshot`），写锁释放后在 blocking pool 跑 `Engine::export_backup_from_snapshot`，业务读写
  不被整段导出冻结；维护门占用时快照快速失败 `E_BUSY`（不排队等重建完成）。
- **CLI `grain backup export --out <zip|dir> [--part-max-bytes <n>] [--yes]`**：写命令（不注册 `--json`，传了退 2）；
  相对 `--out` 在 CLI 侧按用户当前目录解析（daemon 的 cwd 与调用方无关）；退出码 0/2/3 按 §7.6；人类输出
  路径/计数/字节/卷数，`skipped>0` 提示先 `index rebuild --accept-external`，不打印正文/密钥。
- **验收证据**：导出 → 测试侧**独立严格校验器**；单包/分包（小 `--part-max-bytes` 强制分包）e2e；
  `--yes` 覆盖/旧卷清理/无关文件保留；`size_limit` 与 `disk_full` 零写入；双平台门禁；跨平台包 sha256 一致；
  50k 笔记整库导出观测。

| 验收项 | 结论 | 关键证据 |
|---|---|---|
| 验收 8 导出半边（导出→独立严格校验，集合/排序/逐文件 sha256+bytes/`authority.json` 只含当前记录） | ✅ | §3；`e2e-verify-{windows,linux}-x64.json` |
| 验收 16 导出半边（小阈值强制分包、卷数/逐卷大小/`authority.json` 只第 1 卷/清单最后写；缺卷可检出） | ✅ | §3；`e2e-single-split-{windows,linux}-x64.json`；缺卷/坏卷读取校验属导入侧（`p2-backup-restore`） |
| §11.1「包格式」（确定性字节、跨平台一致、限额） | ✅ 确定性/跨平台一致；规模上限按 20000 文件执行并通过 50k 拒绝观测 | §4、§7 |
| §10.2 磁盘满（导出前预检 `E_IO disk_full` 零写入；流式 ENOSPC 清理半成品） | ✅ 预检 + 注入 ENOSPC；❌ 真实物理写满未造 | §6 |
| 任务 7.1–7.3（IPC/CLI/人类输出） | ✅ | §2 |
| 任务 8.1–8.6（e2e/门禁/确定性/50k/本报告） | ✅ | §3–§8 |

## 2. IPC 与 CLI（任务 7.1–7.3）

### 2.1 实现与契约

- `crates/grain-core/src/protocol.rs`：`IPC_METHODS` 43 项（新增 `backup.export`，只增不改）；新增
  `BackupExportParams { out, partMaxBytes?, confirm? }`（camelCase）。返回 `BackupExportResult`
  `{createdAt,counts,bytes,parts?,skipped}`（`counts` 含 `notes`/`secrets`/`files`；单包不输出 `parts`）。
  未登记方法仍 `E_UNSUPPORTED`。
- `crates/grain-server/src/writer.rs`：新增 `WriteJob::BackupSnapshot`（typed reply）与
  `WriterClient::backup_snapshot()`；writer 线程在维护门/同步窗口/恢复持有时直接 `E_BUSY`（reason=`maintenance`），
  否则执行 `Engine::backup_snapshot()`（毫秒级）。长流式阶段**不**进入维护队列。
- `crates/grain-server/src/ipc.rs`：`backup.export` dispatch 先解析参数并做维护门快速失败，再取快照，
  再在 blocking pool 调用 `export_backup_from_snapshot`；错误保留稳定 `E_*` 与 `data.context.reason`
  （`target_exists`/`size_limit`/`disk_full`/`object_integrity`/`vault_integrity`/`dir_fsync_failed`/
  `backup_snapshot|backup_target|backup_plan|backup_write|backup_zip|part_overflow|cleanup_failed`/`maintenance`）。
  备份 reason 集合以 `backup::REASONS` 为单一来源（W4）：常量定义、内联字面量与 §7.5 备份段由
  `backup_reason_set_matches_architecture` 对照测试；输出边界错误（替换/删除/权限/目录 fsync）统一经
  `boundary_error` 改写为不含绝对主机路径的可操作消息，并保留原 `context.reason`（W5）。
- `crates/grain-cli`：新增 `backup` 命令组与 `commands/backup.rs`；`--json` 未注册（未知选项退 2）；
  人类输出见 §2.3。

### 2.2 合同/单测与 e2e 证据

| 验证 | 命令 | 结果 |
|---|---|---|
| IPC 方法面/参数/返回形状；`backup.import` 仍未登记；未知方法 `E_UNSUPPORTED` | `cargo test -p grain-server --lib backup_` | ✅ 3 passed（`backup_export_ipc_method_and_result_shape_match_architecture`、`backup_snapshot_is_busy_while_maintenance_gate_is_held`、`backup_export_streaming_does_not_block_business_writes`） |
| 参数/方法面（core 侧） | `cargo test -p grain-core --lib protocol::tests::backup_export` | ✅ 1 passed |
| CLI 解析、`--json` 退 2、`--out` 必填、帮助项 | `cargo test -p grain-cli --test cli_contract backup_export` + `json_is_rejected_on_write_commands` | ✅ 通过（`cli_contract` 全量 17 passed/4 ignored，见 §5） |
| CLI 命令名 ↔ IPC 方法登记一致 | `cargo test -p grain-cli --lib every_cli_ipc_method_is_registered_by_the_daemon` | ✅ 1 passed |
| 真实 CLI→daemon 全链路（成功/目标存在/限额/磁盘满/`skipped` 提示/人类输出不含正文） | `cargo test -p grain --test e2e_acceptance backup_export -- --test-threads=1 --nocapture` | ✅ 2 passed（Windows/Linux 各一次，见 §3） |
| **长导出不阻塞业务写**（local-daemon spec；W2）：deterministic seam 在流式写完第 1 个条目后暂停导出，期间真实 MCP `kb_store` 成功返回，再释放导出并成功完成 | `cargo test -p grain-server --lib backup_export_streaming_does_not_block_business_writes` | ✅ 1 passed（测期内写成功且导出未完成；`GRAIN_TEST_BACKUP_STREAM_HOLD` 仅 `debug_assertions` 下编译） |
| 备份 reason 单一来源 + 与 §7.5 备份段对照（W4） | `cargo test -p grain-core --lib backup::tests::backup_reason_set_matches_architecture` | ✅ 1 passed（常量/内联字面量 ⊆ `backup::REASONS` ⊆ §7.5 备份段） |
| 错误脱敏（W5/W-2）：sanitizer 单测 + `replace_failed` 真实注入 + 临时输出 `chmod` 真实注入 + Linux 目录 fsync 注入消息不含绝对路径 | `cargo test -p grain-core --lib backup::tests::boundary_errors backup::tests::replace_failure backup::tests::temporary_output_permission_failure ...`（含既有 `directory_fsync_failure_removes_the_new_product`） | ✅ 通过；注入后目标不创建、无临时文件、reason 保留 |
| 内容根自身符号链接不跟随并计入 `skipped`（S7） | `cargo test -p grain-core --lib backup::tests::symlinked_content_roots...`（Linux） | ✅ Linux 1 passed；Windows 用例受限于创建符号链接特权（❌，见 §8） |

退出码实测（e2e，真实二进制）：成功 0；`--json` 未知选项 2；目标已存在无 `--yes` → 3 + `E_CONFLICT`
（IPC reason `target_exists`，目标字节不变）；`size_limit` → 2（IPC reason `size_limit`，零写入）；
`disk_full` → 3（IPC reason `disk_full`，零写入）；维护门不可取快照 → `E_BUSY`（单测）。

### 2.3 人类输出（任务 7.3）

单包成功示例（e2e 断言路径/计数/字节/包类型且不含正文）：

```text
备份包已导出：<path>/single.zip
  内容文件：5（notes=2，secrets=3）
  内容字节：2.4 KiB（2461 字节）
  包类型：单包（1 个 zip）
createdAt: 2026-…Z
```

分包时输出 `分包卷数：N` 与逐卷 `part-0001.zip（…，sha256=…）`；`skipped>0` 追加
「有 N 个未登记/不可导出的磁盘条目未进入包；……请先运行 `grain index rebuild --accept-external` 收编」。
不打印笔记/密码正文或 `.vault` 内部路径（e2e 断言）。

> 说明（手工核查，非门禁）：相对 `--out` 由 CLI 解析为用户 cwd 下的绝对路径后才走 IPC；2026-12-08
> 在临时数据目录实测 `cd out && grain --data-dir <tmp> backup export --out relative-test.zip` 成功，
> 包生成于 `out/relative-test.zip`（375 B 空库单包）。

## 3. 导出 e2e 与独立严格校验器（任务 8.1/8.2）

### 3.1 校验器独立性与断言

`crates/grain/tests/e2e_acceptance.rs` 的校验器**不调用** `grain_core::backup` 的清单/zip 辅助：它用 `zip` crate
重新打开包、从数据目录重新读取每个源文件并重算 sha256/字节，独立断言：

- zip 条目按 `path` 码点严格升序、无显式目录条目、无 `.grain/` 其余内容/对象字节；
- 单包：`manifest.json` v1 `kind=backup`、`backupId` 32 hex、`createdAt` RFC3339、`counts` 与列出文件一致、
  `files[]` 排序且与包内内容**集合严格相等**、逐文件 sha256/bytes 正确、`files[]` 不含清单自身；
- `authority.json` v1 `records[]` **只含当前 `files` 记录**（含回收站中的已删除笔记不出现；`.vault` 文件不登记）、
  逐记录 sha256/size 与磁盘一致；
- 分包：`backup.json` 的 `parts[]` 四位零填充连续序号、逐卷字节/sha256/size 与实际文件一致且 ≤ `--part-max-bytes`，
  `authority.json` 只在第 1 卷，各卷内容并集与 `files[]` 严格相等、无重复，`backup.json` mtime 不早于所有卷；
- `secrets/.vault/**` 密文按字节入包（单包用例先 `vault init`，不要求解锁）；
- 覆盖语义：无 `--yes` 时目标字节不变且无临时文件；`--yes` 后旧多余 `part-NNNN.zip` 被删、无关文件保留。
- **8 MiB 清单上限的导出级用户可见行为（W3）**：
  - 单包：20,000 个长路径条目使 `manifest.json` >8 MiB → 导出在**第一次写之前**返回 `E_INVALID`/`size_limit`，
    目标文件与输出目录都不创建、无临时文件（`single_package_manifest_over_8mib_is_zero_write_size_limit`）；
  - 分包：`backup.json` 只有在卷写完之后才最终序列化，测试降低该文件的 cap 注入超限 → 已写卷、清单文件与
    本次创建的目录全部清理，无临时文件（`split_backup_json_over_limit_cleans_written_volumes`）。
- **输出错误脱敏（W5）**：`replace_failed`/`remove_failed`/`chmod`/`mkdir`/`permissions_not_private`/`dir_fsync_failed`
  在导出边界被改写为可操作消息（不含绝对主机路径/用户名），`data.context.reason` 保留；
  `replace_failed` 通过平台层测试注入走**真实调用路径**验证（目标不创建、无临时文件、reason 稳定），
  Linux 目录 fsync 注入用例同时断言消息不泄漏数据目录与输出路径（`boundary_errors_hide_absolute_host_paths_and_keep_reasons`、
  `replace_failure_is_sanitized_and_leaves_no_partial_output`、`directory_fsync_failure_removes_the_new_product`(linux)）。

### 3.2 双平台结果（真实 CLI + 真实 daemon）

| 平台 | 用例 | 结果 | 关键数字 |
|---|---|---|---|
| Windows 11 x64 | `backup_export_single_package_strict_verifier`（8.1） | ✅ pass | 包内文件 5（2 notes + 3 `.vault`），内容 2461 B；`skipped` 提示为真；未登记磁盘文件未入包 |
| Windows 11 x64 | `backup_export_split_overwrite_and_disk_full`（8.2） | ✅ pass | 1 MiB 卷上限 → 2 卷；删笔记后 `--yes` → 1 卷；内容 1,731,820 B → 288,640 B；`size_limit`/`disk_full` 零写入 |
| Linux x64（WSL2 Ubuntu 22.04 / ext4） | 同上两条 | ✅ pass | 完全相同的包内容数字（files=5 / 2461 B；2→1 卷；1,731,820→288,640 B） |

证据：`e2e/backup-export-<platform>.log`、`e2e-verify-<platform>.json`、`e2e-single-split-<platform>.json`。
原始 `E2E_CASE` 行（本轮最终代码）：Windows single 9,369 ms / split 23,464 ms；Linux single 2,264 ms / split 17,412 ms
（含 daemon 启动等用例开销，不是 §9.1 性能预算）。

## 4. 确定性、跨平台字节一致与 zip 依赖（任务 2.4/8.4）

固定语料 + 固定元数据（`backupId`、`createdAt=2026-01-02T03:04:06.000Z`、authority `written_at`）的 deterministic
spike，双平台各跑一次（`--nocapture`，原始行见 `determinism/<platform>-sha256.txt`）：

| 平台 | 包 sha256 | 条目 | 实测元数据 |
|---|---|---|---|
| Windows 11 x64 | `db242d8e03f69e496d7d401322e6b9a71f6b89a16c85ae79340ba8d7c0244de8` | 7 | systemByte=3（System::Unix）、versionMadeBy=(2,0)、extraDataLen=None、Deflated、mode=100644、mtime=2026-01-02 03:04:06 |
| Linux x64 | `db242d8e03f69e496d7d401322e6b9a71f6b89a16c85ae79340ba8d7c0244de8` | 7 | 同上 |

**结论：跨平台字节一致 ✅**（同内容 + 同元数据时 Windows/Linux 产出的包逐字节相同）。确定性前提与限制：
`createdAt`/`backupId` 正常导出取导出时刻，包不同属设计如此；跨平台一致只针对同一份元数据。

zip 依赖（阶段 A 已评估，未变化）：`zip = { version = "=9.9.0", default-features = false, features = ["deflate-flate2-zlib-rs"] }`
（根 workspace + `crates/grain-core`）；`cargo tree -p grain-core -i zip` 单一版本；新增传递依赖
`constant_time_eq`/`flate2`/`typed-path`/`zlib-rs`/`zip`；许可链 MIT / Apache-2.0 / Zlib / CC0-1.0 均在 `deny.toml`
允许列表（未改 `deny.toml`）；release `grain` 产物体积的最终实测（baseline 20,094,976 B → current 20,449,280 B，
+354,304 B / +1.76%）见 §4.2 与 `release-size-windows-x64.json`。zip 9.9.0 不再提供 `miniz_oxide` 默认后端
（`default` 会拉入 aes/bzip2/lzma/ppmd/xz/zstd），因此按 design D3 的意图取最小纯 Rust DEFLATE 后端；
该特性选择已在阶段 A 记录并沿用。

### 4.1 内存上界（任务 4.2，S2 实测入库）

50 MiB 单对象导出在**独立子进程**（`GRAIN_BACKUP_MEMORY_PROBE`）测峰值工作集，断言
`peakAfter − peakBefore < 24 MiB`（流式读取，不把整对象读入内存）。双平台实测值见
`memory/large-object-<platform>.json`（原始 `GRAIN_BACKUP_MEMORY` 行在 `.log`）：

| 平台 | peakBefore | peakAfter | delta | 断言 |
|---|---|---|---|---|
| Windows 11 x64 | 10,919,936 B | 14,028,800 B | +3,108,864 B（约 2.96 MiB） | ✅ < 24 MiB |
| Linux x64 | 18,292,736 B | 22,667,264 B | +4,374,528 B（约 4.17 MiB） | ✅ < 24 MiB |

### 4.2 release 体积（S3 实测入库）

`release-size-windows-x64.json`：同一台机器、同一 `[profile.release]`（thin LTO、codegen-units=1、strip=symbols）
下，**baseline = 提交 HEAD 树**（`git archive HEAD` 到隔离目录重新构建，即本 change 之前）与 **current = 当前工作树**
的 `grain` 单二进制体积对比：

| 构建 | 字节数 | 说明 |
|---|---|---|
| baseline（HEAD `4d84716` 树） | 20,094,976 B | 隔离目录 + 独立 `CARGO_TARGET_DIR` 重新构建 |
| current（本 change 工作树，最终代码） | 20,449,280 B | 仓库 `target/release/grain.exe` |
| 差值 | **+354,304 B（+1.76%）** | zip + 纯 Rust DEFLATE（zlib-rs）与导出/测试代码的链接体积 |

该测量为**依赖体积信息**（`AGENTS.md` §5），不是性能预算；JSON 中同时记录两侧 sha256 与构建命令
（sha256 会因嵌入的 build/version 元数据不同而不同，即使源码相同）。**与阶段 A 记录的“+1,536 B”不同**：本轮按
S3 要求用 `git archive HEAD` 在隔离目录重新构建 baseline 并从最终代码重建 current，得到 +354,304 B；阶段 A 的
旧数字属早期测量（未重跑 baseline 的对照），以本轮 JSON 证据为准。Linux release 体积未重复测量（📄）。



## 5. 双平台门禁（任务 8.3）

标准入口与环境等价口径（同 `p2-disk-quota`/阶段 A 的既有记录）：

- Windows 本 REP 的标准 `cargo clippy --all-targets -- -D warnings` 在开始 lint 前失败（`windows-sys`/链接工具链问题，
  exit 101）；脚本**先如实记录该失败**，再用仓库文档化等价方式
  `RUSTC_WORKSPACE_WRAPPER=<clippy-driver> RUSTFLAGS='-D warnings' cargo check --workspace --all-targets` 判定门禁
  （exit 0）。两次尝试都在 `gates/windows-x64-clippy.log`。
- `cargo test --all-targets` 在本环境并行跑有既有 hang，按仓库既有做法改为**逐 test target 串行**覆盖全部 test target；
  该等价口径写在 `gates/<platform>-summary.txt` 头部。

| 检查 | Windows 11 x64 | Linux x64（ext4） |
|---|---|---|
| `cargo fmt --all --check` | ✅ exit 0 | ✅ exit 0 |
| clippy `-D warnings` | ✅ 等价入口 exit 0（标准入口失败 exit 101，已记录） | ✅ 标准入口 exit 0 |
| `cargo build -p grain` | ✅ exit 0 | ✅ exit 0 |
| `grain-core` lib | ✅ 659 passed / 1 ignored（276.98 s） | ✅ 657 passed / 1 ignored（352.30 s） |
| `grain-server` lib | ✅ 74 passed / 2 ignored（57.57 s） | ✅ 74 passed / 2 ignored（29.36 s） |
| `grain-cli` lib | ✅ 62 passed（0.18 s） | ✅ 62 passed（0.22 s） |
| `cli_contract` | ✅ 17 passed / 4 ignored（1.91 s） | ✅ 17 passed / 4 ignored（0.04 s） |
| `vault_cli_e2e` | ✅ 2 passed（15.67 s） | ✅ 2 passed（7.00 s） |
| `e2e_acceptance`（串行） | ✅ 34 passed（552.95 s） | ✅ 34 passed（264.19 s） |

差值说明：**Windows `grain-core` 659 passed / 1 ignored，Linux 657 passed / 1 ignored，净差 2（Windows 多 2 条）。**
分解：备份用例 Windows 53 / Linux 57（Linux 多 4 条 unix/linux-only：内容根/嵌套符号链接 3 条 + Linux 目录 fsync 注入 1 条）；
由两侧计数差可推得非备份用例中 Windows 的 `cfg(windows)` 专属用例比 Linux 的 unix/linux 专属用例多 7 条
（53 − 57 + (Windows 专属 − Linux 专属) = 2 ⇒ Windows 专属 − Linux 专属 = 6；即 659 = 公共 + 53 + Windows 专属，657 = 公共 + 57 + Linux 专属，
属由门禁计数直接推得的算术差，非独立分类统计）。`grain-server` 两侧均 74（阶段 A 基线 +3：2 个 IPC 契约测试 +
1 个长导出不阻塞写的确定性 seam 测试）；`cli_contract` +1 为本 change 的 `backup export` 解析测试；
`e2e_acceptance` 由 32 → 34 为本 change 的两条导出 e2e（均包含在门禁序列中）。

运行说明：Linux 首轮门禁中 `vault_cli_e2e::vault_cli_keyfile_and_usage_errors` 命中既有 daemon 自动启动竞态（启动维护门未释放时 `vault init` 得到 `E_BUSY`，与本次备份导出改动无关）；按仓库既有口径重跑 Linux 门禁，2/2 通过，最终日志以重跑为准（该 flake 如实记录，不隐藏）。

## 6. 磁盘满与限额边界（§10.2、§6.8）

| 场景 | 结论 | 证据 |
|---|---|---|
| 导出前剩余空间预检不足 → `E_IO disk_full` 零写入 | ✅ | e2e 把 `storage.minFreeBytes` 设为 1 TiB（附录 A 上限）后导出：CLI 退 3、IPC reason=`disk_full`、目标未创建、无临时文件（8.2 用例） |
| 流式写中途 ENOSPC → 删除半成品、`E_IO disk_full` | ✅（注入） | `grain-core` 单测注入真实 ENOSPC 错误码（`output_write_disk_full_is_reported_and_cleaned_up`、`split_disk_full_leaves_no_half_package`）；❌ 未写满真实卷 |
| 单包目标超限（`--out` 是文件且计划 > `partMaxBytes`）→ `E_INVALID size_limit` 零写入 | ✅ | 8.2 用例：1.7 MiB 内容 + 1 MiB 卷上限 + `.zip` 路径 → CLI 退 2、IPC reason=`size_limit`、目标不存在 |
| 文件数 >20000 → `E_INVALID size_limit` 零写入 | ✅ | 50k 观测（§7）：50,000/50,110 个登记文件 → 退 2、reason=`size_limit`、零写入 |
| 分包逐卷 ≤ 上限、卷数/总字节/单文件/清单上限 | ✅ | 规划单测（阶段 A `planner_rejects_every_documented_limit_before_writing` 等）+ 8.2 逐卷断言 |
| 单包 `manifest.json` >8 MiB（W3） | ✅ | 20,000 个长路径条目 → `E_INVALID size_limit`，目标/输出目录都不创建、无临时文件 |
| 分包 `backup.json` 卷写完后才发现 >8 MiB（W3） | ✅（cap 注入） | 已写卷/清单/目录全部清理、无临时文件（`split_backup_json_over_limit_cleans_written_volumes`） |
| 导出边界错误不含绝对主机路径（W5） | ✅（注入 + sanitizer） | `replace_failed` 真实注入 + Linux 目录 fsync 注入 + remove/chmod/mkdir/permissions sanitizer 单测 |
| 失败的 `--yes` 重导不得破坏已有可用包（W-1/§6.8） | ✅（回归测试） | 旧 `backup.json` 只在新清单发布后替换；旧卷先移开、失败时恢复；对象损坏/替换失败/发布中途失败三种注入下旧清单与旧卷字节不变、旧包可按旧清单重新校验、无残留；单包 `--yes` 失败目标字节不变 |
| `--yes` 旧卷清理只删旧 `parts[]` 中不再引用的 `part-NNNN.zip`，不删无关文件 | ✅ | 8.2：`part-0002.zip` 被删、`keep.txt` 保留、`backup.json` 无 `--yes` 时字节不变 |

## 7. 50k 笔记导出观测（任务 8.5，信息性）

口径：**不是 §9.1 性能预算**。§6.8 规定备份包内容文件数 ≤20000，因此 5 万篇整库导出**预期**以
`E_INVALID`（`context.reason=size_limit`）快速失败且零写入；该拒绝本身是有价值的观测。语料为已准备好的
5 万篇数据目录（P0 preflight 语料，复制后清除运行时残留；`corpus.source` 字段记录 provenance）；因 Windows REP 上
用 `index rebuild` 重新注册 5 万篇受逐文件 OS 扫描支配（实测每小时级）且与导出路径无关，本观测未重跑 rebuild，
而用 `index status` 只读确认登记行数。daemon 启动对账期间快照会正确返回 `E_BUSY`，观测脚本对 `E_BUSY` 重试并
记录 `busyRetries`/`busyWaitMs`，不把启动窗口计入导出耗时。

| 平台 | 语料/登记 | 启动对账（gate 释放） | 导出 | 结果 | daemon RSS（导出前→后） |
|---|---|---|---|---|---|
| Windows 11 x64 | 50,000 文件 / 50,000 行 | daemon 启动 0.94 s；indexReady 轮询 441 ms 后仍在启动对账（复制后冷缓存逐文件哈希），导出前等待 33,250 ms（133 次 `E_BUSY` 重试） | 368 ms | 退 2，`E_INVALID`/`size_limit`，未创建输出，无临时文件 | 50.4 MB → 57.5 MB（WorkingSet64） |
| Linux x64（ext4） | 50,110 文件 / 50,110 行 | daemon 启动 0.42 s；indexReady 轮询 199 ms；导出前等待 1,250 ms（5 次 `E_BUSY` 重试） | 494 ms | 退 2，`E_INVALID`/`size_limit`，未创建输出，无临时文件 | 76.9 MB → 108.9 MB（VmRSS） |

结论：**5 万篇无法整库备份是设计如此（限额未放宽）**；拒绝在 1 秒内完成、零写入、不产生半成品。
≤20000 文件内的成功导出路径由 8.1/8.2 的 e2e 覆盖（不构造 20000 级真实成功包；50k 拒绝已覆盖限额边界）。

## 8. 未验证 / 残余风险（如实保留）

| 项 | 状态 | 说明 |
|---|---|---|
| 4 GiB 以上真实 Zip64 包 | ❌ 未验证 | 只验证 `large_file(true)` 触发条件与 Zip64 extra field 可被 zip crate 读取；不制造 4 GiB 文件，不验证第三方读端 |
| 64 TiB 上限边界 / 真实 2 GiB 分包 | ❌ 未验证 | 参数范围校验 + 小阈值（1 MiB）模拟分包（验收 16 允许的口径）；未造真实 2 GiB 内容 |
| 真实物理磁盘写满 | ❌ 未验证 | 用 1 TiB `storage.minFreeBytes` 预检与注入 ENOSPC 覆盖两条代码路径 |
| Windows 符号链接（内容域/`.vault`） | ❌ 未验证（仓库内用例） | 创建符号链接需特权：S7 的“内容根符号链接不跟随”用例只在 Linux 运行（`cfg(unix)`）；Windows 侧无仓库内用例 |
| 旧分包清理失败注入（`E_IO cleanup_failed`） | ⚠️ 无注入用例 | 错误消息已脱敏（不含绝对路径）；未构造真实删除失败注入 |
| `--out` TOCTOU | ⚠️ 单写者模型未防护 | 目标存在性在导出开始时检查；导出期间由其它进程创建同名目标未专门防护 |
| 分包 `backup.json` 8 MiB mid-write 清理分支 | ✅ 已覆盖（注入 cap） | 测试降低 `backup.json` 的清单 cap，使卷写完后才发现超限：已写卷/清单/目录全部清理、无临时文件；未构造真实 5 万文件级 8 MiB `backup.json`（受 20000 文件上限约束，量级上不可达） |
| `E_BUSY` 预检查竞态 | ⚠️ 窄窗口 | dispatch 先查维护门再入队；若维护任务恰在两步之间启动，快照会排在队列后并在门释放后成功（不会错误失败）；单测覆盖维护门持有期的 `E_BUSY` |
| 长导出不阻塞业务写（W2） | ✅ 确定性覆盖 | debug-only seam 在流式第 1 个条目后暂停导出，期间真实 MCP `kb_store` 成功；生产 release 构建不含该 seam。未做“真实大语料计时窗口”压测（不需要：确定性优于计时） |
| 失败的 `--yes` 重导破坏旧包（W-1，用户可见数据安全回归） | ✅ 已修复 + 回归测试 | 旧 `backup.json` 只在新清单成功发布后替换；旧卷在发布前先移开到 `.prev-*`、失败时恢复，成功发布后才删除旧卷；错误分支不再无条件删除 `backup.json`。测试覆盖：对象损坏、替换失败（发布前/发布中途失败）三种 `--yes` 重导失败 → 旧清单逐字节不变、旧卷逐字节不变、旧包可按旧清单重新校验（parts sha256/bytes + 每个内容条目哈希）、无 `.tmp-`/`.prev-` 残留；单包 `--yes` 失败 → 目标字节不变 |
| 分包 `--yes` 发布窗口内进程崩溃（kill -9/掉电） | ⚠️ 非原子（已记录，post-verify 明确） | “错误路径已回滚 ≠ 崩溃原子”：进程在旧卷已改名为 `.prev-*`、新 `backup.json` 尚未替换时被强杀，旧清单仍在但旧卷在 `.prev-*`，需人工把 `.prev-*` 改回原卷名；`.prev-*` 不匹配 `part-NNNN.zip`，不会被当作卷读取。本 change 未实现崩溃前滚/启动恢复（备份导出不在 §6.13 恢复状态机内），失败错误消息会提示保留的 `.prev-*` 副本 |
| 清单 8 MiB 上限用户可见行为（W3） | ✅ 覆盖 | 单包 20000 长路径条目 → `E_INVALID size_limit` 零写入；分包注入 cap → mid-write 清理；见 §3.1 |
| 输出错误绝对路径泄漏（W5/W-2） | ✅ 覆盖（注入 + sanitizer） | `replace_failed`、临时输出 `chmod` 均走平台层真实注入；目录 fsync 走既有 Linux 注入；remove/mkdir/permissions 类用 sanitizer 单测覆盖（📄 无各自真实注入） |
| 50k 语料为复用 P0 preflight 数据目录 | 📄 已记录 | 见 §7 口径与 `scale-50k-<platform>.json` 的 `corpus.source` |
| Windows 长路径/非 ASCII 输出路径的导出 | ⚠️ 未单独测 | 既有 e2e 覆盖非 ASCII/长路径数据目录与 CLI，但未对 `--out` 输出路径单独做矩阵 |

## 修复对照（第 2/3 轮 verify）

| 问题 | 状态 | 修改 | 测试 / 证据 |
|---|---|---|---|
| W-1 失败的 `--yes` 重导删除旧 `backup.json` | ✅ 本轮修复 | `write_split_package` 改为「新卷全部流式成功 → 旧卷移开 `.prev-*` → 发布新卷 → 新 `backup.json` 最后替换 → 删除旧卷暂存」；错误分支只回滚本次新卷并恢复旧卷，不再删除旧清单。单包 `--yes` 在替换后 fsync 失败时保留新（完整）产物而非删除（避免同时毁掉旧包） | `failed_yes_reexport_keeps_previous_split_package_on_{object_corruption,replace_failure}`、`mid_publish_failure_restores_previous_split_package`、`failed_yes_single_reexport_keeps_previous_target_bytes`；证据见门禁 `grain-core` 计数 |
| W-2 `create_private_temp` 权限错误未脱敏 | ✅ 本轮修复 | `platform::set_private_perms` 在创建临时输出时经 `boundary_error("设置临时输出权限", …)`；审计 `export.rs` 所有 surface 的 `platform::*` 调用（replace/remove/perms/verify/mkdir/fsync/sha256/旧卷清理）均经边界脱敏或显式只读忽略 | 平台 test-only `fail_next_private_perms()` 真实调用路径注入 → `temporary_output_permission_failure_is_sanitized`（reason=chmod 保留、消息含动作、无数据目录/绝对输出路径、无目标/残留） |
| W-3 `skipped` 条款 | 主会话修复 | architecture §6.8 已改述（`.vault` 普通文件按字节入包） | 本报告 §2.1/§8 已按新条款描述 |
| W-4 reason 单一来源 | ✅ 第 2 轮修复 | `backup::REASONS` + §7.5 对照测试 | `backup_reason_set_matches_architecture` |
| W-5 错误消息绝对路径 | ✅ 第 2 轮修复 | `boundary_error` 统一改写；真实注入覆盖 replace / Linux 目录 fsync；其余 sanitizer 单测 | `boundary_errors_hide_absolute_host_paths_and_keep_reasons`、`replace_failure_is_sanitized_and_leaves_no_partial_output`、`directory_fsync_failure_removes_the_new_product`(linux) |
| S-1 阶段 A 历史引用 | ✅ 第 2 轮 | 改指本报告 §4/§5/附录 | — |
| S-2 reason 反向相等 + 全 const 扫描 | ✅ 本轮修复 | 文档段解析为 reason 集合，与 `REASONS` 双向相等（文档多/实现少都失败）；`*_REASON` 扫描放宽到私有 const | `backup_reason_set_matches_architecture` |
| S-3 IPC 方法全集对照 | ✅ 本轮修复 | `protocol::tests::ipc_methods_match_architecture_table`：解析 §7.4 表格方法集，`IPC_METHODS` 与之相等（允许显式“后续 change”方法 `backup.import`） | 该测试 + `cli_contract`/e2e |
| S-5 §5 计数解释 | ✅ 已完成（本轮按最终计数更新为净差 2） | 改为代数分解：`53 − 57 + (Windows 专属 − Linux 专属) = 2 ⇒ … = 6`（备份用例 Linux 多 4、非备份 Windows 专属多 6） | 本节 §5 |
| S-6 脱敏过度替换 | ✅ 本轮修复 | 采集脚本删除裸用户名全局替换（仅替换 repo/work/home/grain-bin 路径），避免 `roots`→`<user>s` 类污染；Linux 门禁日志已重跑 | 重跑后的 `gates/linux-x64-tests.log` |
| S-7 修复对照表 | ✅ 本轮修复 | 本节 | — |
| S-8（主会话） | 主会话处理 | — | — |

## Post-verify 修复（第 4 轮，归档前最小修复）

3 轮 verify 额度已用完（第 3 轮结论：无 CRITICAL、无跳过项、Ready for archive），但 verify 仍发现 2 个涉及数据安全的
代码级 WARNING，故在归档前做最小修复，并由定向测试 + 门禁自检（不再开第 4 轮 verify）：

| 项 | 修复 | 测试/证据 |
|---|---|---|
| WARNING-1 回滚双故障删掉唯一旧卷副本 | `restore_previous` 仅在 `replace_with_retry(prev → final)` **成功**后才删除 `.prev-*`；失败则保留副本，最终错误消息追加“已保留 .prev-* 副本（旧卷字节未丢失），请手动改回原卷名”且不含绝对路径。平台注入扩展为 `fail_replace_on_calls(&[4,5])`（第 4、5 次 replace 失败）以构造“发布失败 + 回滚替换也失败”双故障 | `double_fault_rollback_keeps_previous_volume_copy_for_manual_recovery`：`.prev-*` 保留 1 个且字节/`parts[].sha256` 与旧清单一致、另一旧卷恢复、旧 `backup.json` 逐字节不变、无 `.tmp-`、错误消息含提示且无绝对路径 |
| WARNING-2 `secrets/` 根符号链接穿透 `.vault` | 快照阶段用 `root_dir_kind` 判定 `secrets/` 根：符号链接/非目录 → 整段跳过并计入 `skipped`，**不再调用** `collect_vault_files`（不会读取链接目标的 `.vault`）；`notes/` 根保持整体拒绝/计数 | Linux `cfg(unix)` 用例 `symlinked_secrets_root_does_not_leak_external_vault_bytes`：外部目录含 `.vault/meta.json`+密文，把数据目录 `secrets` 链到它 → 包内不含任何 `.vault`/外部字节、`skipped=1`、导出成功。Windows 无特权建链，如实标 ❌（§8） |
| SUG-1/2/3 文档修正 | `\n\n` 字面量改真实空行；`backup_` 过滤实际 3 passed；计数代数式按最终计数更新（见 §5：`53 − 57 + (Windows 专属 − Linux 专属) = 2 ⇒ … = 6`） | 本报告 §5 |
| SUG-4 | CLI `backup_out_path` reason 改为已登记的 `backup_target`；`writer_no_engine` 注明 test-only、不进生产契约 | `cargo check` + 门禁；该 reason 不属于 IPC 契约 |
| SUG-5 崩溃语义 | §8 新增“分包 `--yes` 发布窗口内进程崩溃”残余风险行：错误路径已回滚 ≠ 崩溃原子，`.prev-*` 需人工改名 | 本报告 §8 |
| SUG-6 日志描述 | 采集脚本每次运行重置 `gates/`、`determinism/`、`memory/`、`e2e/` 日志（两个脚本同口径），索引已按实际行为更新 | `preflight` 两份 README |

## 9. 复跑命令

```powershell
# Windows 11 x64（仓库根）。一键采集：门禁 + determinism + 50 MiB 内存 + e2e + 50k
# （干净 clone 上会先自动 `cargo build -p grain`；约 25–35 分钟）
pwsh -File preflight/p2-backup-export/collect-evidence.ps1
# 只跑导出 e2e / 确定性 spike / 内存证据
cargo test -p grain --test e2e_acceptance backup_export -- --test-threads=1 --nocapture
cargo test -p grain-core --lib backup::tests::deterministic_spike_same_bytes_and_metadata -- --nocapture
cargo test -p grain-core --lib backup::tests::large_object_export_keeps_memory_bounded -- --nocapture
# 50k 观测（复用已准备好的 5 万篇语料，避免 Windows 上重新注册的扫描开销）
pwsh -File preflight/p2-backup-export/collect-evidence.ps1 -SkipGates -SkipE2e -SkipDeterminism -SkipMemory `
    -ScaleDataDir .buildtmp/closeout-50k-windows
# release 体积（S3；baseline = git archive HEAD + 同 profile，约 5–10 分钟）
pwsh -File preflight/p2-backup-export/measure-release-size.ps1
```

```bash
# Linux x64（WSL2 Ubuntu 22.04；源码/数据目录必须在 ext4，如 $HOME，不得 /mnt/*）
cd ~/grain-p2-backup-export-<ts>
bash preflight/p2-backup-export/collect-evidence.sh
# 只跑 50k 观测（复用已准备的 5 万篇语料）
SCALE_DATA_DIR="$HOME/grain-data-50k" SKIP_GATES=1 SKIP_E2E=1 SKIP_DETERMINISM=1 SKIP_MEMORY=1 \
  bash preflight/p2-backup-export/collect-evidence.sh
```

单条门禁命令见 `gates/<platform>-summary.txt`（含逐 target 串行序列）。验证 OpenSpec：
`openspec validate p2-backup-export`（exit 0，允许既有 requirement 长度 WARNING）。

## 10. 关联文件与证据

- **实现**：`crates/grain-core/src/backup/`（snapshot/manifest/plan/zip_writer/export/limits/tests）、
  `crates/grain-core/src/protocol.rs`、`crates/grain-core/src/objects.rs`（`PinSet`/`PinGuard`）、
  `crates/grain-core/src/platform/mod.rs`（output-safety 错误 + test-only `replace_failed` 注入）、
  `crates/grain-server/src/{writer,ipc,e2e_tests}.rs`（W2 seam 测试）、`crates/grain-cli/src/{lib,human}.rs` 与
  `crates/grain-cli/src/commands/{mod,backup}.rs`、`crates/grain/tests/e2e_acceptance.rs`、
  `Cargo.toml`/`crates/grain-core/Cargo.toml`/`crates/grain/Cargo.toml`/`Cargo.lock`。
- **契约**：`docs/architecture.md` §6.8（导出/覆盖/`skipped`/限额）、§7.1（CLI 命令树含 `backup export`）、
  §7.4（`backup.export` 登记与返回形状）、§7.5（不新增错误码；备份 reason 集合）、§10.2（磁盘满）、
  §11.1/§11.2（验收 8/16）。
- **证据索引**：`preflight/results/p2-backup-export/README.md`（文件级索引与复跑）。
- **采集脚本**：`preflight/p2-backup-export/collect-evidence.{ps1,sh}`（可复跑、输出脱敏）、
  `preflight/p2-backup-export/measure-release-size.ps1`（S3 体积证据）。
- **阶段 A 历史**：zip 依赖评估与模块单测映射见本报告 §4、§5 与文末附录（任务 1.1–6.4 对照表）；
  最终数字以本报告与 `preflight/results/p2-backup-export/` 为准。

## 附录：阶段 A 实现与单测证据（任务 1.1–6.4）

阶段 A 交付 core 导出实现；下列测试仍随最终代码在 §5 的双平台门禁中运行（`backup::` 用例包含在
`grain-core --lib` 全量计数内；最终代码 Windows 53 条 / Linux 57 条 backup 用例，差异来自 `cfg(unix)` 符号链接
用例与 `cfg(target_os="linux")` 目录 fsync 注入用例；新增用例见 §2.2/§3.1/§8 与修复对照表）。

| 任务 | 实现要点 | 代表测试（`cargo test -p grain-core --lib backup::`） |
|---|---|---|
| 1.1/1.2 契约先行 | §6.8 `E_CONFLICT target_exists`/`skipped`/`part-*.zip` 清理语义、§7.4 `backup.export` 登记、§7.5 不新增错误码 | `backup_contract_matches_architecture`；`openspec validate` exit 0 |
| 2.1 `backup.*` 访问器 | `maxBytes`/`partMaxBytes`/`maxParts` 默认与范围（附录 A） | `config::tests::backup_accessors_*` |
| 2.2 PinSet/PinGuard | 进程内 pin/release/Drop、并发安全、GC 尊重 pin | `objects::tests::gc_respects_snapshot_pins_until_guard_drop` 等 |
| 2.3 zip 依赖 | `=9.9.0`、`default-features=false`、纯 Rust DEFLATE | `cargo tree -p grain-core -i zip`；§4 体积 |
| 2.4 确定性 spike | 同内容两次导出字节相等 + 元数据固定 | `deterministic_spike_same_bytes_and_metadata`、`zip_entries_have_fixed_deterministic_metadata` |
| 3.1 写锁内快照 | 读 `files` 行/`.vault` 枚举计数/pin | `snapshot_matches_authority_rows_and_registers_pins`、`snapshot_is_busy_while_maintenance_gate_is_held`、`writes_after_snapshot_do_not_change_the_package` |
| 3.2 未登记 `skipped` | 未登记磁盘文件不入包并计数；符号链接不跟随 | `unregistered_disk_files_are_skipped_and_not_exported`、`symbolic_links_are_never_followed`(unix) |
| 3.3 清单 | `manifest.json`/`backup.json`/`authority.json` 字段/排序/counts/8 MiB 上限 | `single_manifest_and_authority_file_follow_the_documented_shape`、`split_manifest_lists_parts_and_full_file_set`、`manifest_size_limit_is_enforced_before_writing` |
| 3.4 `.vault` 字节 | 密文按字节入包并逐文件校验 sha256；符号链接/逃逸拒绝 | `vault_bytes_are_included_and_verified`、`vault_file_change_during_export_fails_with_integrity_error`、`vault_symlinks_are_excluded_and_counted`(unix) |
| 4.1 zip 元数据 | path 升序、mtime=`createdAt`、0644、`System::Unix`、无注释/extra | `zip_entries_have_fixed_deterministic_metadata` |
| 4.2 流式 + 哈希 | 不整库入内存（50 MiB 对象独立子进程峰值有界）、对象损坏 `E_IO` | `large_object_export_keeps_memory_bounded`、`corrupt_object_fails_with_integrity_error_and_no_partial_output`、`zstd_objects_are_streamed_and_decoded` |
| 4.3 Zip64 | `large_file(true)` 触发与 Zip64 extra 可读 | `zip64_flag_is_fixed_by_the_planned_part_limit`、`zip64_large_file_flag_writes_the_zip64_extra_field` |
| 5.1/5.2 单包/分包与限额 | `.zip` 后缀/目录判定、逐卷上界、`authority.json` 只第 1 卷、限额零写入 | `planner_chooses_single_or_split_from_the_out_suffix`、`planner_rejects_every_documented_limit_before_writing`、`split_package_is_written_with_bounded_volumes` |
| 5.3 磁盘满 | 预检零写入 + 流式 ENOSPC 清理 | `disk_space_precheck_fails_before_writing`、`output_write_disk_full_is_reported_and_cleaned_up`、`split_disk_full_leaves_no_half_package` |
| 6.1 原子落盘 | 临时文件 + fsync + 原子替换；Linux 目录 fsync 注入失败删除新产物 | `existing_target_requires_confirmation_and_is_unchanged`、`directory_fsync_failure_removes_the_new_product`(linux) |
| 6.2 覆盖/旧卷清理 | 只删旧 `parts[]` 不再引用的 `part-NNNN.zip`，无关文件保留 | `yes_overwrite_cleans_only_stale_old_volumes` |
| 6.3 权限/脱敏 | Unix 0600/0700、Windows 私有 DACL、错误不含绝对主机路径 | `single_package_permissions_are_private`、`split_package_permissions_are_private`、`export_errors_do_not_leak_absolute_host_paths` |
| 6.4 pin 释放 | 成功/失败后 pin 集合为空、后续清理可执行 | `pins_are_released_on_success_and_failure_and_cleanup_still_works` |

