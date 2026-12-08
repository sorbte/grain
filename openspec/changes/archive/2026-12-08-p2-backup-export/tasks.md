# Tasks

## 1. 契约与文档（先文档后代码）

- [x] 1.1 在 `docs/architecture.md` §6.8 明确：目标已存在且无 `--yes` → `E_CONFLICT`、未登记磁盘文件计入 `skipped` 且不导出、`part-*.zip` 命名与清理只作用于旧 `parts[]`；验证：`openspec validate p2-backup-export` 通过（允许既有“requirement 文本过长”WARNING；`--strict` 不作为本项目门槛，同 `p2-sync-git` 先例），后续实现的常量/文案与文档一致
- [x] 1.2 在 `docs/architecture.md` §7.4 把 `backup.export` 从“已定义形状”落实为已登记方法，并补 `skipped` 语义；§7.5 无需新错误码；验证：`rg "backup.export" docs/architecture.md` 与 `protocol.rs` 常量对照测试（7.1）一致
- [x] 1.3 记录 `zip = "=9.9.0"` 的许可证/体积评估（AGENTS §5）到 `docs/p2-backup-export-acceptance.md` 草稿；验证：`cargo tree -p grain-core -i zip` 显示单一版本且 `cargo license`（或人工核对）为 MIT

## 2. 基础设施

- [x] 2.1 增加 `backup.*` 设置访问器（maxBytes/partMaxBytes/maxParts）并断言默认值与范围（访问器与测试已由依赖 change `p2-disk-quota` 落地，本项复核并复用）；验证：`cargo test -p grain-core config::` 通过
- [x] 2.2 在 `objects.rs` 增加进程内 `PinSet`/`PinGuard`（pin/release/Drop、并发安全）与“清理必须尊重 pin”的接口约定；验证：单测覆盖 pin 后清理跳过、guard drop 后可清理
- [x] 2.3 新增 `zip` 依赖（锁定 `=9.9.0`；`default-features=false`，只启用纯 Rust `deflate-flate2-zlib-rs` 压缩后端）并确认构建/体积变化；验证：`cargo build -p grain-core` 通过，release 产物体积变化记录到验收报告
- [x] 2.4 实现 zip 确定性 spike：同一内容导出两次字节相等，并记录 `version made by`/extra field 的实测；验证：测试断言两个包 sha256 相等，跨平台差异结论写入验收草稿（❌ 未跑即标未验证）

## 3. 快照与清单

- [x] 3.1 实现写锁内快照：读 `files` 行（path/domain/sha256/size/written_by/written_at）、枚举 `secrets/.vault/**`、计算 counts/bytes、登记 pin；验证：单测断言快照与 `files` 行一致、pin 生效、写锁只覆盖快照阶段
- [x] 3.2 实现未登记文件检测与 `skipped` 计数；验证：在 `notes/` 放一个未登记文件，导出后包内不含它且 `skipped` 增加
- [x] 3.3 生成 `manifest.json`/`backup.json`/`authority.json`（字段、排序、counts、8 MiB 上限）；验证：单测断言字段/排序/计数，超 8 MiB 返回 `E_INVALID size_limit`
- [x] 3.4 实现 `.vault` 文件按字节纳入并逐文件校验 sha256（符号链接/逃逸拒绝）；验证：单测覆盖正常、损坏哈希、符号链接三种情况

## 4. zip 写出与确定性

- [x] 4.1 实现流式写条目：按 path 码点升序、固定 mtime/permissions/压缩级别、`/` 分隔、无注释/无 extra；验证：单测读取 zip 元数据断言逐项一致
- [x] 4.2 流式读对象并同时校验 sha256，不把整库读入内存；验证：单测用 50 MiB 级对象断言内存峰值有界（记录值），哈希不符返回 `E_IO`
- [x] 4.3 实现 Zip64 触发条件（`large_file(true)`）与读取端兼容说明；验证：单测用小阈值/模拟大文件断言标志位正确，不在测试里造 4 GiB 文件

## 5. 单包/分包与限额

- [x] 5.1 实现单包/分包判定与规划（`--out` 后缀、目录、`partMaxBytes`、总字节/文件数/卷数/单文件限额）；验证：单测覆盖每种边界，超限零写入且 `E_INVALID size_limit`
- [x] 5.2 实现分包写出（`part-0001.zip`…、`authority.json` 只在第 1 卷、`backup.json` 最后写、逐卷断言 ≤ 上限）；验证：集成测试用 1 MiB 级内容 + 小 `--part-max-bytes` 断言卷数/大小/清单引用
- [x] 5.3 实现总字节/剩余空间预检与流式 `ENOSPC` 处理；验证：单测用不可写/满目录模拟（或注入）断言 `E_IO disk_full`、无半成品

## 6. 落盘、覆盖与 pin 释放

- [x] 6.1 实现临时文件 + fsync + 原子替换（Windows `replace_with_retry`、Unix rename + 目录 fsync），失败删除产物；验证：单测覆盖正常、目标已存在、目录 fsync 注入失败（Linux）三种
- [x] 6.2 实现 `--yes` 覆盖与旧分包清理（只删旧 `parts[]` 中不再引用的 `part-*.zip`）；验证：集成测试断言旧多余卷被删、无关文件保留、无 `--yes` 时目标字节不变
- [x] 6.3 输出权限（Unix 0600/0700；Windows 私有 DACL）与错误脱敏；验证：权限测试与错误字符串断言
- [x] 6.4 所有成功/失败/取消路径释放 pin；验证：测试在失败后断言 pin 集合为空、下一次清理可执行

## 7. IPC 与 CLI

- [x] 7.1 登记 `backup.export` 到 `IPC_METHODS` 并实现 dispatch（writer maintenance + 参数/返回类型）；验证：IPC 契约测试断言方法集与 §7.4 一致、未知方法仍 `E_UNSUPPORTED`
- [x] 7.2 CLI `grain backup export` 命令、选项与退出码；验证：`cargo test -p grain-cli cli_contract` 覆盖成功、`--json` 退 2、目标存在退 3、size limit 退 2
- [x] 7.3 人类输出摘要与 `skipped` 提示；验证：`--out` 成功后 stdout 有路径/计数/字节，不含正文

## 8. 集成证据与验收报告

- [x] 8.1 导出→严格校验器 e2e：导出后用独立校验函数断言清单排序、集合相等、逐文件 sha256/bytes、`authority.json` 只含当前记录；验证：集成测试通过并输出 JSON 证据到 `preflight/results/p2-backup-export/`
- [x] 8.2 单包与分包两条 e2e（小阈值模拟验收 16）、覆盖/`--yes`/旧卷清理、磁盘满注入；验证：证据日志入库
- [x] 8.3 双平台门禁：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets` 在 Windows 11 x64 与 Linux x64（ext4）各跑一次；验证：日志入库，失败项如实记录
- [x] 8.4 跨平台字节一致 spike：Windows 与 Linux 各导出同一内容并比较 sha256；验证：结论写入报告（一致 ✅ / 不一致 ❌ + 原因），不得只跑一边
- [x] 8.5 50k 笔记导出耗时/RSS 观测（信息性，不设预算，不与 §9.1 混用）；验证：结果入库并标注口径
- [x] 8.6 新建 `docs/p2-backup-export-acceptance.md`（验收 8/16 导出半边、§11.1 包格式、§10.2 磁盘满、未验证项）并更新 `docs/README.md`；验证：链接可解析、数字与证据文件一致

## Workflow follow-up

- 通过 `/openspec-verify-change` 验证后再归档；verify/archive/commit 不在本任务列表勾选。
- 归档后更新 `docs/README.md` 与证据索引；commit 前确认工作树干净。
