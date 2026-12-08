# p2-backup-export 证据索引

本目录是 OpenSpec change `p2-backup-export`（P2 备份导出，阶段 B）的**已验证运行证据**。所有文件由
[`../../p2-backup-export/collect-evidence.{ps1,sh}`](../../p2-backup-export/README.md) 在真实运行后生成，
文本已脱敏（`<repo>`/`<path>`/`<home>`/`<grain-bin>`），**不得手改**。结论与数字解读见
[`docs/p2-backup-export-acceptance.md`](../../../docs/p2-backup-export-acceptance.md)。

## 文件

> 说明：采集脚本每次运行开始时重置 `gates/`、`determinism/`、`memory/`、`e2e/` 下的日志；这些日志与
> `<platform>-summary.txt` 都只描述**最后一次**运行（两个脚本同口径）。

| 文件 | 内容 | 任务 |
|---|---|---|
| `e2e/backup-export-windows-x64.log`、`e2e/backup-export-linux-x64.log` | 导出 e2e 原始 `cargo test ... --nocapture` 输出（含 `E2E_CASE` 证据行） | 8.1/8.2 |
| `e2e-verify-windows-x64.json`、`e2e-verify-linux-x64.json` | 单包导出 → 测试侧独立严格校验器的用例结果与内容数字 | 8.1 |
| `e2e-single-split-windows-x64.json`、`e2e-single-split-linux-x64.json` | 分包小阈值 / `--yes` 覆盖 / 旧卷清理 / 无关文件保留 / `size_limit` 与 `disk_full` 零写入的用例结果 | 8.2 |
| `gates/<platform>-fmt.log`、`gates/<platform>-clippy.log` | `cargo fmt --all --check` 与 clippy（Windows 记录标准入口失败 + 文档化等价入口）原始日志 | 8.3 |
| `gates/<platform>-tests.log` | 逐 test target 串行的全部测试输出（`cargo test --all-targets` 的等价口径，脚本在 summary 头部注明） | 8.3 |
| `gates/<platform>-summary.txt` | 门禁逐项结果、退出码与测试计数一览 | 8.3 |
| `determinism/<platform>-sha256.txt` | 固定语料 + 固定元数据的 deterministic spike 原始 `GRAIN_BACKUP_SPIKE` 行（跨平台 sha256 对比输入） | 8.4 |
| `determinism/<platform>-spike.log` | 该 spike 测试的完整输出 | 8.4 |
| `memory/large-object-<platform>.json`、`memory/large-object-<platform>.log` | 50 MiB 单对象导出的独立子进程峰值工作集（`peakBefore`/`peakAfter`/`delta`，S2）；JSON 由脚本从 `GRAIN_BACKUP_MEMORY` 行生成 | 证据 4.2 |
| `release-size-windows-x64.json` | release `grain` 二进制体积：baseline（`git archive HEAD` 同机同 profile 重建）vs 当前工作树，含 sha256/delta/口径（S3） | 证据 1.3/2.3 |
| `scale-50k-<platform>.json` | 5 万篇整库导出观测（信息性；语料 provenance、启动对账等待、导出耗时/错误码/零写入/RSS） | 8.5 |

## 关键结果（引用自上面文件）

- **跨平台字节一致（8.4）**：Windows 与 Linux 的 spike 包 sha256 都是
  `db242d8e03f69e496d7d401322e6b9a71f6b89a16c85ae79340ba8d7c0244de8`（7 条目，`System::Unix`、
  versionMadeBy=(2,0)、Deflate、mode=100644、mtime=2026-01-02 03:04:06）。
- **导出 e2e（8.1/8.2）**：Windows single 9,369 ms / split 23,464 ms；Linux single 2,264 ms / split 17,412 ms；
  两侧包内容数字一致（files=5、content 2,461 B；分包 2→1 卷、1,731,820→288,640 B）。
- **门禁（8.3）**：双平台 `fmt` 通过；Linux 标准 clippy 通过，Windows 标准入口失败（exit 101，已记录）后
  文档化等价入口 exit 0；测试计数 Windows `grain-core` 659/`grain-server` 74/`grain-cli` 62/`cli_contract` 17
  （4 ignored）/`vault_cli_e2e` 2/`e2e_acceptance` 34；Linux `grain-core` 657、`grain-server` 74，其余相同（`grain-core` 净差 2）。
- **50k 观测（8.5）**：Windows 50,000 文件/50,000 登记行、导出 368 ms；Linux 50,110/50,110、导出 494 ms；
  两侧都是 `E_INVALID`（`context.reason=size_limit`）、零写入、无临时文件（§6.8 文件数 ≤20000 的设计约束，
  限额未放宽；启动对账窗口的 `E_BUSY` 重试次数/等待时间记录在 JSON 中，不计入导出耗时）。
- **磁盘满（§10.2）**：`storage.minFreeBytes`=1 TiB 时导出退 3 + `E_IO disk_full`，目标未创建、无临时文件
  （见 8.2 用例日志与 JSON 的 `detail`）。
- **50 MiB 单对象内存上界（S2）**：Windows peakBefore=10,919,936 B → peakAfter=14,028,800 B（delta=3,108,864 B）；Linux 18,292,736 → 22,667,264（delta=4,374,528 B）；均 < 24 MiB 断言（`memory/large-object-<platform>.json`）。
- **release 体积（S3）**：baseline（`git archive HEAD` 同机同 profile 重建）=20,094,976 B → current=20,449,280 B，差值 +354,304 B（+1.76%）；见 `release-size-windows-x64.json`（sha256/命令/口径齐备）。
- **长导出不阻塞业务写（local-daemon spec）**：`grain-server` lib 用例
  `backup_export_streaming_does_not_block_business_writes` 用 debug-only `GRAIN_TEST_BACKUP_STREAM_HOLD` seam
  在流式写出第 1 个条目后暂停导出，期间真实 MCP `kb_store` 成功返回后才释放导出——列入门禁 `grain-server` 计数。
- **汇总正确性加固**：备份 reason 单一来源 + §7.5 对照（`backup_reason_set_matches_architecture`，双向相等）；
  8 MiB 清单超限的导出级零写入/分包 mid-write 清理；输出错误脱敏（sanitizer 单测 + `replace_failed` 真实注入 +
  `chmod` 临时输出权限真实注入 + Linux 目录 fsync 注入）；内容根符号链接不跟随（Linux）；IPC 方法全集与 §7.4 表格对照。
  均包含在门禁 `grain-core` 计数内。
- **`--yes` 重导失败不破坏旧包（W-1/post-verify）**：新卷全部流式成功后才把旧卷移开 `.prev-*`，新 `backup.json` 最后发布，
  失败时恢复旧卷；回归测试覆盖对象损坏 / 替换失败 / 发布中途失败，断言旧清单与旧卷逐字节不变、旧包可按旧清单重新校验、
  无 `.tmp-`/`.prev-` 残留。**回滚双故障**（发布失败 + 回滚替换也失败）保留 `.prev-*` 副本供人工恢复，不再删除唯一旧卷字节；
  单包 `--yes` 失败目标字节不变。见门禁 `grain-core` 计数。
- **`secrets/` 根符号链接不穿透（WARNING-2/post-verify）**：快照阶段整体跳过符号链接/非目录的 `secrets/` 根，
  不枚举链接目标的 `.vault`；Linux `cfg(unix)` 用例断言外部 `.vault` 字节不入包、`skipped` 计数正确。

## 复跑

见 [`../../p2-backup-export/README.md`](../../p2-backup-export/README.md) 与
[`docs/p2-backup-export-acceptance.md`](../../../docs/p2-backup-export-acceptance.md) §9。

> 注意：`scale-50k-<platform>.json` 的 `corpus.source` 记录了语料是脚本生成还是复用已准备的 P0 preflight
> 5 万篇数据目录；两种口径都只用于信息性观测，不构成 §9.1 预算，也不放宽 §6.8 的 20000 文件上限。
