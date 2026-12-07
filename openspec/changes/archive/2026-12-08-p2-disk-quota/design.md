# Design

## Context

事实源与约束：

- `docs/architecture.md` §7.7（`disk usage` 既有 12 个字段）、§7.4（IPC `disk.usage`）、§10.2（写前 `storage.minFreeBytes` 检查、`E_IO disk_full`、`disk usage` 展示超限项、`doctor` 报告风险）、附录 A（`trash.*`/`drift.*`/`storage.*`/`backup.*` 默认值与零值语义：`maxBytes=0` 只按天数淘汰、`minFreeBytes=0` 不检查）。
- 代码现状（只读调研）：`engine/read.rs::disk_usage` 已计算 notes/secrets/authority/objects/index/audit/drift/trash/shares/backup/freeBytes；`doctor.rs` 已有 `trash_over_limit`，没有 drift/free-space；`config.rs` 有 `storage_min_free_bytes/trash_*/drift_*` 访问器，但 `backup.*` 访问器缺失；**全仓库没有任何写路径调用 `storage_min_free_bytes()`**（§10.2 的写前检查未实现）；`fs2::available_space` 已被 `disk_usage` 使用。
- 不变量：只读命令不创建用户骨架；写走单写者与 intent；不改索引/权威/密钥；MCP 不变。

## Goals / Non-Goals

**Goals:**

- 用一个 `QuotaReport` 同时服务 `disk usage`、`doctor` 与写前检查，消除三处口径漂移。
- 契约只增不改：既有 `disk usage` 字段与退出码不变，`quota` 是新增对象。
- 写前检查在所有内容写入口生效，失败零写入、无 intent，且可用设置（1 TiB 阈值）稳定测试，不依赖真造满盘。

**Non-Goals:**

- 对象 GC、自动清理、全局总配额、磁盘趋势/告警；不改 trash/drift 淘汰算法；不改备份限额语义（`quota.backup` 只展示）。

## Decisions

### D1. 单一来源：`grain-core::storage::quota`

- 新增 `crates/grain-core/src/storage/quota.rs`（若已有 storage 模块则并入）：
  ```rust
  pub struct QuotaReport {
      pub trash: CategoryQuota,   // used_bytes, max_bytes, keep_days, over
      pub drift: CategoryQuota,
      pub storage: StorageQuota,   // free_bytes, min_free_bytes, below, object_gc_days
      pub backup: BackupLimits,       // max_bytes, part_max_bytes, max_parts
  }
  impl QuotaReport {
      // 复用调用方已测得的字节数（trash 行求和、drift 目录大小、free probe），
      // 不再重复遍历；free_bytes=None 表示探测失败（报告 0 但不判 below）。
      pub fn collect(settings: &Settings, trash_bytes: u64, drift_bytes: u64,
                     free_bytes: Option<u64>) -> Self;
      pub fn is_over(&self) -> bool; // trash.over || drift.over || storage.below
  }
  ```
- `DiskUsage` 增加 `quota: QuotaReport`；`disk_usage()` 复用已有字节数（trash 行求和、drift 目录大小、`available_space`），不再重复遍历。
- 访问器：补 `backup_max_bytes/part_max_bytes/max_parts`（config.rs 已有键）。
- 人类输出由 `QuotaReport` 生成，避免 CLI 自己再判一次。

### D2. 超限判定与零值

- `over = max_bytes > 0 && used_bytes > max_bytes`；`below = min_free_bytes > 0 && free_bytes < min_free_bytes`。
- `maxBytes=0` 表示“不按容量淘汰”，永远不 `over`；`minFreeBytes=0` 表示不检查（附录 A）。
- `backup` 只是展示（每次备份的上限，不是当前占用），不参与 `is_over`。

### D3. 写前检查：`Engine::ensure_write_space()`

- 私有/受控函数：`available_space(data_dir) < settings.storage_min_free_bytes()`（`0` 跳过）→ `GrainError::io_reason("disk_full", 可操作消息)`（`E_IO`，`context.reason=disk_full`）。
- 调用点（内容写入口，全部在写锁内）：
  - `Engine::store_note`、`update_note`、`rename_note`、`restore_trash`、`drift_restore`；
  - `engine/secrets.rs` 的 `set_secret`（含覆盖）；
  - `backup import` 的 merge/replace 写入阶段（在获取写锁后、第一次写之前；离线路径同函数）：**实际接线与验收在依赖 change `p2-backup-restore`**（其任务 9.5），本 change 只交付可复用入口；
  - `share merge`（P3 复用同一入口，本 change 只保证 API 可用）。
  - 不检查：`delete_note`（只删/登记 trash，不产生新内容）、只读命令、审计追加（审计有自己的 ENOSPC→`E_IO`/fail-closed 路径）。`sync pull`/`index rebuild --accept-external` 等维护路径不在本 change 的写前检查范围内，由各自流程的失败语义处理。
- 检查在“写锁已持有”之后执行（`store_note` 等由 writer 串行调用；import 在 maintenance 块内），因此并发写不能绕过。
- 若 `available_space` 本身返回错误（极少数 FS/权限），**不**把 0 当阈值判失败：记录 `disk_space.unknown` 日志并放行（OS `ENOSPC` 仍兜底），避免把“无法查询”变成“永久不可写”；`disk usage` 的 `freeBytes` 保持现有 `unwrap_or(0)` 口径并在 human 输出对 0 值加提示（不改 JSON 类型）。
- 错误消息给出动作：释放磁盘空间或调低 `storage.minFreeBytes`（`settings set`），不打印绝对路径以外的敏感信息。

### D4. doctor findings

- 复用 `QuotaReport`：
  - `trash_over_limit`（已有，保持 code 与 details）；
  - `drift_over_limit`：`{bytes,maxBytes,keepDays}` + 建议 `grain drift purge`；
  - `free_space_low`：`{freeBytes,minFreeBytes}` + 建议释放空间；
  - `free_space_unknown`（可选，仅当 `available_space` 查询失败）：提示无法判断剩余空间，退出码不变（不制造假风险？）——本设计选择**不新增**该 finding，避免把“查询失败”当故障；日志记录即可。
- 只读；`--fix-acl` 不动这些 finding。

### D5. IPC/CLI

- IPC `disk.usage` 返回同一 `DiskUsage`（含 `quota`）；CLI `disk usage --json` 序列化同一结构；人类输出：
  ```
  trash      12.3 MB / 1.0 GB (30 天)   over limit — 运行 grain trash purge
  drift      ...
  free       45.6 GB / 最低 256 MB
  ```
- 退出码保持 0（只读命令不因超限失败；需要失败语义的场景用 `doctor`）。
- 不注册新命令；不改 `--json` 规则。

### D6. 契约先行的具体改动

- `docs/architecture.md` §7.7：`disk usage` 形状追加 `quota`（字段、可空、`over`/`below` 定义），并声明“只增不改”。
- §10.2：明确写前检查的调用范围（内容写、不含删除/审计）、`E_IO disk_full`、`minFreeBytes=0` 跳过、查询失败放行+日志。
- §7.4：`disk.usage` 返回同一对象（无参数、无新方法）。
- 代码常量（字段名、finding code）与文档对照测试（`cli_contract`/`doctor` 测试断言）。

## Risks / Trade-offs

- [每次写都调用 `statvfs`/`GetDiskFreeSpaceExW` 的成本] → 单次微秒级、写路径本身有 fsync，可忽略；50k 批量导入在写锁内做一次检查即可（不逐文件）。
- [查询失败放行会削弱保护] → 仅极少数不可查询场景；OS `ENOSPC` 仍兜底；日志可见；不把“未知”误报为“低于阈值”。
- [既有测试数据目录剩余空间小于默认 256 MiB（CI 磁盘紧张）] → 测试默认目录通常在数 GB 空闲；若 CI 低于阈值，测试需显式 `storage.minFreeBytes=0`（任务中排查并记录），不通过调低默认值规避。
- [`quota` 字段改变 `DiskUsage` 反序列化兼容] → 只增字段；旧客户端忽略未知字段；`DiskUsage` 的 `Default` 与测试构造需补 `quota`。
- [trash 字节来自逐行求和，50k trash 行耗时] → 沿用现状（既有 `disk usage` 已如此）；如观测到慢，后续加法优化（本 change 不改算法）。

## Migration Plan

- 无迁移：`disk usage` 只增字段；写前检查默认阈值为 256 MiB，正常磁盘不触发。回滚 = 恢复旧二进制。
- 文档：先改 §7.7/§10.2 再实现；归档时新增 `docs/p2-disk-quota-acceptance.md` 并登记 `docs/README.md`。

## Open Questions

- 是否在 MCP `kb_status` 暴露配额（AI 可在写入前预判）？本 change 不做（不在 §7.2 契约内），如需要另开 change。
