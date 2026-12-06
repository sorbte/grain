# Proposal: p0-startup-reconcile

## Why

P0 收尾诊断发现：Windows 11 + Defender 的 50k 数据目录上，daemon 的 `/health.ready`
只有 1.72 s，但 `startup_reconcile` 对 50,525 个已登记文件逐个 `fs::read` + SHA-256，
耗时 **293,012 ms（约 4 分 53 秒）**；在这期间业务写返回 `E_BUSY`，`grain index rebuild`
等要等 `indexReady` 的命令会超过 300 s 的 CLI 等待。Linux 同规模数据约 19.6 s 端到端
（含启动对账），说明这是 Windows 文件 I/O/Defender 下单线程逐文件扫描的扩展性问题，
不是数据损坏，也不是 P1 vault/audit 的 per-note 成本。

本 change 只做**启动对账的性能优化**，不改变对账语义、数据格式、错误码、CLI/MCP/IPC
契约或写者模型。

## What Changes

- 在 `startup_reconcile` 中增加**并行预扫**：用有界工作线程（默认
  `available_parallelism()`，上限 8）并行完成「读文件 + SHA-256 + 与 authority 哈希比对」；
  仅对哈希不匹配的少数文件保留 bytes 供后续证据/恢复，未变化文件不保留大 buffer。
- 预扫结果按原始候选顺序回填，后续分类（restore/evidence/unregistered/health）仍在单线程
  顺序执行，因此报告顺序、drift 证据、恢复写入和 intent 语义不变。
- 小数据量/单核/预扫失败时回退到原串行路径；`reconcile_paths`（watcher 小批量）保持不变。
- 增加 50k Windows 前后对比证据，更新 P0 验收报告中的已知风险描述。
- 不做：不引入 mtime 快速跳过（会弱化“同大小内容被改”的检测）、不改变 authority schema、
  不改变 `/health.ready`/`indexReady` 语义、不把 reconcile 异步化、不改写者/维护门。

## Impact

- 受影响代码：`crates/grain-core/src/engine/maintenance.rs`（仅 `startup_reconcile` 内部）。
- 受影响契约：**无**。`startup.timing` 阶段、`/health`、`reconcile` 报告、错误码均保持；
  只是墙钟时间下降。无需 spec delta（`skip_specs: true`）。
- 双平台：Windows 是主要收益平台；Linux 同样走并行预扫，语义不变。数据目录仍要求 ext4、
  不得 `/mnt/*`；不触碰 ACL/目录 fsync 路径。
- 架构不变量：Markdown 事实源、单写者 daemon、intent 恢复、索引可重建、密钥不落地、
  MCP stateless 均不受影响。
- 验证：`crates/grain-core` 全量单测 + 新增并行路径单测；50k Windows 真实 daemon
  `ready→reconcile` 前后对比；Linux 50k 回归（可选）；`cargo fmt/clippy/test`。
