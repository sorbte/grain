# Tasks

## 1. 契约与文档（先文档后代码）

- [x] 1.1 在 `docs/architecture.md` §7.7/§7.4 补 `disk usage` 的 `quota` 对象（字段、`over`/`below` 定义、只增不改），§10.2 补写前检查范围与 `minFreeBytes=0`/查询失败语义；验证：`openspec validate p2-disk-quota` 通过（允许既有“requirement 文本过长”WARNING；`--strict` 不作为本项目门槛，同 `p2-sync-git` 先例），字段名与实现常量对照
- [x] 1.2 确认 `doctor` 的 `drift_over_limit`/`free_space_low` code 与既有 `trash_over_limit` 命名风格一致并写入架构（如 §10.2/§7.7 引用处）；验证：`rg "over_limit|free_space" docs/architecture.md` 与 `doctor.rs` 常量一致

## 2. 配额单一来源

- [x] 2.1 补 `backup.*` 设置访问器（maxBytes/partMaxBytes/maxParts）并断言默认值/范围；验证：`cargo test -p grain-core config::` 通过
- [x] 2.2 实现 `QuotaReport`（trash/drift/storage/backup + `over`/`below`/`is_over`）与零值判定；验证：单测覆盖 `maxBytes=0`、`minFreeBytes=0`、刚好等于阈值、超过阈值
- [x] 2.3 `DiskUsage` 增加 `quota` 字段并复用既有字节统计（不再重复遍历）；验证：单测断言 `disk_usage()` 的旧字段值不变、`quota` 与设置一致

## 3. `disk usage` 输出

- [x] 3.1 IPC `disk.usage` 与 CLI `disk usage --json` 返回同一含 `quota` 的对象；验证：IPC 契约测试与 CLI JSON 测试断言字段集合、类型、与设置一致
- [x] 3.2 人类可读输出增加限额与超限标记/建议命令，且与 JSON 不矛盾；验证：`human.rs` 单测覆盖健康/超限/storage.below三种
- [x] 3.3 只读语义与退出码：空数据目录不创建 `notes/`/`secrets/`，超限仍退 0；验证：e2e 断言退出码与目录不存在

## 4. `doctor` 风险报告

- [x] 4.1 新增 `drift_over_limit` finding（bytes/maxBytes/keepDays + 建议）；验证：注入 drift 目录大小超过阈值，断言 code/details/退出 3
- [x] 4.2 新增 `free_space_low` finding（freeBytes/minFreeBytes）；验证：把 `storage.minFreeBytes` 设为 1 TiB，断言 finding 与退出 3
- [x] 4.3 确认 `doctor` 只读（默认与 `--fix-acl` 均不改数据）与零值（限额 0 不报告）；验证：单测断言无文件变化、无 finding

## 5. 写前剩余空间检查

- [x] 5.1 实现 `Engine::ensure_write_space()`（`available_space` vs `minFreeBytes`，`0` 跳过，查询失败放行并记日志），在 `store_note`/`update_note`/`rename_note`/`restore_trash`/`drift_restore`/`set_secret` 写锁内调用；验证：单测断言低于阈值 → `E_IO disk_full`、无文件/对象/authority 行/intent，读仍可用
- [x] 5.2 提供可复用的写前检查入口 `Engine::ensure_write_space()`（写锁内、落 intent 之前调用；`backup import` 的 merge/replace（含 `--offline`）实际调用点属 `p2-backup-restore`，在那边接线与验收）；验证：入口单测断言低于阈值 → `E_IO disk_full` 且无文件/对象/authority 行/intent 残留
- [x] 5.3 并发/串行验证：两个写请求在阈值下均被拒，无残留 intent/临时文件；验证：writer 并发测试
- [x] 5.4 回归：默认阈值下既有 `cargo test --all-targets` 全绿（如 CI 磁盘接近阈值，测试显式设 `storage.minFreeBytes=0` 并记录），不通过调低默认值规避；验证：两平台门禁日志

## 6. 验收报告与证据

- [x] 6.1 新建 `docs/p2-disk-quota-acceptance.md`：P2 退出项“disk usage 配额报告”、§10.2 写前检查、零值语义、未验证项（真实 ENOSPC ❌、NTFS 配额不支持）；验证：链接可解析、数字与证据一致
- [x] 6.2 证据入库 `preflight/results/p2-disk-quota/`（JSON 输出、doctor 输出、写前拒绝日志与残留检查）；验证：文件齐全、路径登记到 `docs/README.md`
- [x] 6.3 双平台门禁：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets` 在 Windows 11 x64 与 Linux x64（ext4）各跑一次；验证：日志入库，失败项如实记录

## Workflow follow-up

- 通过 `/openspec-verify-change` 验证后再归档；verify/archive/commit 不在本任务列表勾选。
- 归档后更新 `docs/README.md` 与证据索引；commit 前确认工作树干净。
