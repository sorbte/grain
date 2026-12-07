# Proposal: p2-disk-quota

## Why

P2「数据保命」的退出标准包含 `disk usage` 配额报告（`docs/architecture.md` §13），§10.2 要求“`grain disk usage` 展示各类占用与超限项；`doctor` 报告风险”，并在所有写入前检查 `storage.minFreeBytes`。当前实现与这些条款有差距：

- `disk usage` 只返回各类字节数（`crates/grain-core/src/engine/read.rs::disk_usage`，12 个字段），不返回任何限额，也不标记超限项；`format_disk_usage` 只打印数字。
- `doctor` 只报告回收站超限（`trash_over_limit`），漂移留证超限与剩余空间低于阈值都没有报告。
- **`storage.minFreeBytes` 的写前检查根本没有实现**：全仓库只有 `Settings::storage_min_free_bytes()` 访问器，没有任何写入路径调用它。这是 §10.2 已定义、P0 未落地的可靠性缺口；在“数据保命”里程碑里必须补上，否则磁盘满只能靠 `ENOSPC` 撞墙，可能在写入中途留下失败现场。
- 这些数值分散在附录 A 与 `doctor`，没有一个单一来源同时服务 `disk usage`、`doctor` 与写前检查，容易出现三处口径不一致。

本 change 只做**配额可见性与写前剩余空间保护**；对象 GC（`storage.objectGcDays`）仍不是本里程碑范围（另列 P4 候选），本 change 不声称满足 §10.2 的对象回收部分。

## What Changes

- **新增 `disk-quota` 能力（core + IPC/CLI 的同一对象）**
  - `disk usage` 在保留既有 12 个字段的前提下**只增**一个 `quota` 对象：
    - `trash{usedBytes,maxBytes,keepDays,over}`、`drift{usedBytes,maxBytes,keepDays,over}`、`storage{freeBytes,minFreeBytes,below,objectGcDays}`、`backup{maxBytes,partMaxBytes,maxParts}`；
    - `over`/`below` 由同一套判定函数计算（`maxBytes=0` 表示不按容量淘汰 → 永远 `over=false`；`minFreeBytes=0` → `below=false`）。
  - 人类可读输出增加限额与超限标记（超限行明确 `over limit` 与建议命令 `grain trash purge`/`grain drift purge`），退出码仍为 0（只读命令不因超限失败）。
  - `doctor check` 增加 `drift_over_limit` 与 `free_space_low` 两个稳定 finding（`trash_over_limit` 保留），只读，发现问题退 3；`doctor --fix-acl` 不改变这些 finding 的只读语义。
  - **写前剩余空间检查**：所有内容写入（`kb_store`/`kb_update`/`kb_rename`/`secret set`/`backup import` 的 merge/replace/`trash restore` 等走写者队列的内容写）在落 intent 之前检查 `available_space(data_dir) ≥ storage.minFreeBytes`（`0` 不检查）；不足 → `E_IO`（`context.reason: disk_full`），零写入、无 intent、不产生半成品；读与只读命令不受影响。检查在写锁内执行，避免并发写绕过。`backup import` 的实际调用点在 `p2-backup-restore` 的写入路径接线并验收（本 change 提供可复用入口与单测，验收报告标注该调用点由依赖 change 覆盖）。
- **契约同步（实施第一步，先文档后代码）**：§7.4/§7.7 的 `disk usage` 形状当前没有 `quota`，§10.2 的写前检查也没有错误码细节；先补 `docs/architecture.md` §7.4/§7.7/§10.2（`quota` 字段、`over`/`below` 判定、`E_IO disk_full` 的写前语义）再实现，并加代码常量对照测试。

**明确不做 / 不属于本 change**

- 不实现对象 GC（`storage.objectGcDays`）、不做全局总配额、不自动清理超限数据、不改 trash/drift 的保留策略与淘汰算法。
- 不改 `backup.maxBytes`/`partMaxBytes`/`maxParts` 的语义（备份导出自己的预检在 `p2-backup-export`）；`quota.backup` 只做只读展示。
- 不新增 MCP 工具、不改错误码表（复用 `E_IO`/`disk_full`）、不改 `disk usage` 既有字段。
- 不做磁盘空间趋势/历史、不做告警推送。

## Capabilities

### New Capabilities

- `disk-quota`: 配额可见性与写前保护契约——`disk usage` 的 `quota` 对象与超限判定、`doctor` 的稳定 finding 与退出码、`storage.minFreeBytes` 写前检查的零写入语义与 `E_IO disk_full`。

### Modified Capabilities

- `cli-contract`: `grain disk usage` 的 JSON/人类输出新增 `quota` 与超限标记（既有字段不变）；`doctor check` 新增 `drift_over_limit`/`free_space_low` 两个 finding 的退出码行为。

## Impact

- **代码**：`crates/grain-core/src/engine/read.rs`（`disk_usage` 增加 `quota`）、新增共享判定函数（`storage/quota.rs` 或 `engine/quota.rs`）、`types.rs`（`DiskUsage`/`Quota`）、`doctor.rs`（drift/free-space finding）、`engine/write.rs`/`engine/secrets.rs`（写前预检统一入口）、`grain-cli/src/human.rs`（输出）。
- **依赖**：无新增；复用 `fs2::available_space`（`read.rs` 已在用）与既有 settings 访问器。
- **契约/文档**：先更新 `docs/architecture.md` §7.4/§7.7/§10.2；新增 `docs/p2-disk-quota-acceptance.md` 与 `preflight/results/p2-disk-quota/` 证据索引，登记 `docs/README.md`。
- **架构不变量**：只读命令不创建用户骨架；写入仍走单写者/intent；不改变索引/权威/密钥；MCP 不变。
- **双平台**：Windows（`GetDiskFreeSpaceExW` 语义、`quota` 只读展示、`E_IO disk_full` 与 ACL 无关）；Linux（ext4、`statvfs` 语义；`/mnt/*` 不作为数据目录）。两平台共同行为：`over`/`below` 判定、错误码、退出码、只读语义。
- **可验证方式**：`disk usage --json` 增加字段的契约测试；`quota` 判定单测（含 `maxBytes=0`/`minFreeBytes=0` 零值语义）；`doctor` 两个 finding 的注入测试与退出码；写前检查用“把 `storage.minFreeBytes` 设为 1 TiB”在临时目录强制失败，断言 `E_IO disk_full`、零写入、无 intent、读仍可用；`trash.keepDays=0` 与 `maxBytes=0` 的零值回归。映射：P2 退出标准“`disk usage` 配额报告”、§10.2、§11.1 故障注入（磁盘满的写前分支）。
- **未验证项（任务中保留标记）**：真实磁盘写满（用阈值注入替代，标 ❌ 真实 ENOSPC 未跑）；Windows 配额/磁盘限额策略（NTFS quota）不在支持范围，标明确不承诺。
