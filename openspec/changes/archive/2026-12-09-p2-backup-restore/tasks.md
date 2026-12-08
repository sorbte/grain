# Tasks

> 依赖 `p2-backup-export` 先落地（同一 `zip` 依赖与清单/`authority.json` 数据结构）；本 change 不重复引入。

## 1. 契约与文档（先文档后代码）

- [x] 1.1 在 `docs/architecture.md` §6.8 明确：merge 覆盖进 trash（`reason=overwrite`）、`--curate` 的 `add` 在目标已存在且内容不同时跳过并计数、`E_LOCKED` 语义、`--offline` 权威损坏隔离（`authority-corrupt-<ts>`）与 `recoveredAuthority` 报告项；验证：`openspec validate p2-backup-restore` 通过（允许既有“requirement 文本过长”WARNING；`--strict` 不作为本项目门槛，同 `p2-sync-git` 先例），实现常量/文案与文档一致
- [x] 1.2 在 `docs/architecture.md` §7.4 登记 `backup.import` 的参数/返回形状与 `offline` 仅 CLI 的限制；§7.5 复用既有错误码；验证：`rg "backup.import" docs/architecture.md`、`protocol.rs`、`ipc.rs` 三处对照测试（9.1）
- [x] 1.3 在 `docs/architecture.md` §5.10/§6.13 明确 restore 现场命名冲突与完成/回滚后的清理规则；验证：与 §5.13 journal 相位表一致，`openspec validate` 通过

## 2. 包读取与严格校验

- [x] 2.1 实现清单解析（单包 `manifest.json`/分包 `backup.json`）与 `kind/v/backupId/counts/files/parts` 校验；`v>1` → `E_UNSUPPORTED`；验证：单测覆盖每种非法清单
- [x] 2.2 实现分包逐卷校验（`bytes/sha256`、卷内文件不重叠、集合与 `files[]` 相等）；验证：单测覆盖缺卷、坏卷、重复、卷外条目 → `E_IO`/`E_INVALID` 且零用户改动
- [x] 2.3 实现隔离解包（路径白名单、`..`/绝对路径/反斜杠/符号链接/NFC+casefold 重复、单文件与总限额）；验证：单测覆盖每种拒绝场景，解包失败后临时目录被清理
- [x] 2.4 实现解出内容与 `files[]` 的严格相等 + 逐文件 sha256/bytes，以及 `authority.json` 的 v1 结构与 `path/domain/sha256/size` 一致性校验；验证：单测覆盖多一个/少一个/内容被替换/authority 记录不一致（均 `E_INVALID` 或 `E_IO` 且零改动）
- [x] 2.5 实现 `restoreId` 派生与现场命名（同名未完成 → `E_CONFLICT`；已完成再加后缀）；验证：单测覆盖三种命名场景
- [x] 2.6 复用 `secrets/shell.rs` 做密文外壳结构校验（不解析密钥、不解密）；验证：单测覆盖合法外壳、坏 base64、`v>1`、vault id 缺失

## 3. restore 现场、journal 与启动恢复

- [x] 3.1 实现 `journal.json` 原子写与相位推进（staging→validated→moving-aside→applying→rebuilding-index→completed / rolling-back→rolled-back），每次推进 fsync；验证：单测断言每步字节与相位
- [x] 3.2 实现 `recovery::run` 第 4 步：扫描 `backup-restore/*/journal.json` 与 `curation-pending.json`，按相位表清理/回滚/前滚，未知相位保留现场；验证：单测覆盖全部相位与损坏 journal，`recovery` 集成测试断言幂等
- [x] 3.3 实现 kill -9 故障注入（每个相位各一次）与恢复后状态自洽；验证：e2e 用例断言数据回到预期版本、无重复行、无半写入笔记
- [x] 3.4 实现 `marker.json` 与 `backup-<ts>` 命名/冲突后缀、永不自动删除；验证：单测 + 文件系统断言

## 4. merge

- [x] 4.1 实现全量冲突预检（same/new/diff/case-collision，读 authority 或磁盘哈希）与 `E_CONFLICT` 零写入；验证：集成测试断言冲突时无任何行/文件变化
- [x] 4.2 实现 `ours`/`theirs`/`keep-both` 三种策略与 `keep-both` 后缀上限；验证：单测 + 集成测试覆盖每种策略、`-999` 耗尽 → `E_CONFLICT`
- [x] 4.3 实现导入写入（intent/authority/对象/索引/`notes_scan`，`written_by=import`）、覆盖进 trash（`overwrite`）、provenance 注入；验证：集成测试断言旧版本可 `trash restore`、新内容可检索、frontmatter provenance 正确且未知字段保留
- [x] 4.4 实现 secrets 密文导入（不解锁、不解密、登记 authority、覆盖进 trash）；验证：集成测试在锁定态导入，`vault list` 可见、解锁后 `secret_get` 可读
- [x] 4.5 merge 预检阶段校验包内 secrets 的 `vault` 字段与目标/包 vault 一致；验证：单测覆盖不一致 → `E_INVALID` 零写入

## 5. replace

- [x] 5.1 实现 old `notes/`/`secrets/` → `backup-<ts>/` 的目录搬移（Windows 共享冲突有界重试）与 journal 记录；验证：单测 + 打开句柄场景（Windows）断言失败可回滚
- [x] 5.2 实现包内容落位与权威重建（清空 `files`、按新文件重建对象/行，`written_by=import`，保留 trash/intents/audit）；验证：集成测试断言 files 行数/对象/`notes get` 一致，trash 历史仍在
- [x] 5.3 实现全量索引重建（新代际、旧代际保留）与 `rebuilding-index` 前滚；验证：集成测试断言索引命中、`index status` 一致
- [x] 5.4 实现失败回滚（`rolling-back`）：删除新数据、移回旧数据、清理本次新增无引用对象；验证：注入各步失败断言回滚后与导入前一致（文件哈希/行数）
- [x] 5.5 实现 `--mode replace` 无 `--yes` → `E_INVALID` 且零改动；验证：CLI/IPC 测试

## 6. vault 采纳

- [x] 6.1 实现包内 `secrets/.vault/**` 校验（meta/wraps v1、KDF 上限、必填字段、wrap 类型）与采纳（无 vault / 同 vaultId / 不同 vaultId 三条路径）；验证：单测覆盖三条路径与非法 vault，采纳后 `vault status`/解锁行为正确
- [x] 6.2 采纳/替换后失效内存会话；验证：集成测试断言导入后旧会话不能读、显式解锁后可读

## 7. `--curate` / `--resume`

- [x] 7.1 实现阶段 1：校验包、建现场、写 `curation-pending.json`（含 `packageSha256`/`sourceSetSha256`/fileCount/bytes）、返回 `restoreId`+`curationPath`，不取写锁；验证：集成测试断言用户数据零变化、`doctor` 可见 pending
- [x] 7.2 实现 `curation.json` 解析与绑定校验（schema、排序、路径属于包、`restoreId`/`packageSha256`/`sourceSetSha256`）；验证：单测覆盖每种不匹配 → 对应错误码且保留现场
- [x] 7.3 实现 `--resume` 应用：`add`（已存在且不同 → 跳过计数）、`skip`、`replace`（覆盖进 trash），成功后清理现场与 pending；验证：集成测试覆盖三种决策与清理
- [x] 7.4 实现两阶段之间 daemon 可运行、数据可变，resume 按当时状态判定；验证：e2e 在 pending 后写入新笔记，resume 断言按当时状态处理且不丢新数据

## 8. `--offline`

- [x] 8.1 实现离线 Engine 打开 + `daemon.lock` 独占锁（锁被占 → `E_LOCKED` 带 pid）；验证：e2e 在 daemon 运行时断言 `E_LOCKED` 且 daemon 不受影响
- [x] 8.2 实现权威损坏隔离（改名为 `authority-corrupt-<ts>`、建空库、结果报告 `recoveredAuthority`）；验证：e2e 破坏 authority 后离线导入成功、隔离目录保留、报告字段正确
- [x] 8.3 支持 `--offline` 的 merge/replace/`--curate`/`--resume`/索引重建；验证：e2e 四种组合各一次
- [x] 8.4 成功后释放锁、下次 daemon 启动不重复恢复；验证：e2e 断言 daemon 启动成功且 journal 为 completed/rolled-back

## 9. 协调、IPC 与 CLI

- [x] 9.1 登记 `backup.import` 到 `IPC_METHODS` 并实现 dispatch（维护门 + 写锁；`offline:true` → `E_INVALID` 提示 CLI）；验证：IPC 契约测试断言方法集与 §7.4 一致
- [x] 9.2 实现导入期 `E_BUSY` 面（notes/index/doctor/share/kb_*），replace 搬移窗口按路径读 `E_BUSY`；验证：e2e 并发写断言 `E_BUSY` 且导入后不出现“迟到的成功”
- [x] 9.3 CLI `grain backup import` 全部选项与输出（restoreId/mode/counts/curationPath/awaiting）；验证：`cargo test -p grain-cli cli_contract` 覆盖每个分支与退出码
- [x] 9.4 `doctor` 报告 pending curation、未完成 restore、回滚失败；验证：单测 + e2e 断言 code 与退出码
- [x] 9.5 在 merge/replace（含 `--offline`）写入阶段持写锁后、首次写之前调用 `p2-disk-quota` 提供的 `Engine::ensure_write_space()`；验证：把 `storage.minFreeBytes` 设为 1 TiB（临时卷），断言导入零改动并返回 `E_IO`（`context.reason: disk_full`），无 intent/文件/authority 行残留

## 10. 集成证据与验收

- [x] 10.1 验收 8：导出 → 新目录 merge 导入 → `notes get`/`search`/`vault list`/`secret_get`（解锁后）与包一致；验证：e2e 通过，证据存 `preflight/results/p2-backup-restore/`
- [x] 10.2 验收 16：小 `--part-max-bytes` 分包导入；缺卷/坏卷 → `E_IO` 零改动；验证：e2e 证据入库
- [x] 10.3 验收 17：`--offline --curate` 生成现场、写 curation、`--offline --resume` 完成；验证：e2e 证据入库
- [x] 10.4 验收 25：移走 `authority/` → 启动 → `index rebuild --accept-external` → `secret_get` 可读；以及有备份时 `--offline` replace 恢复；验证：e2e 证据入库，报告写明历史不可恢复
- [x] 10.5 故障注入矩阵：replace 各相位 kill -9、merge 中途 kill -9、curate 两阶段之间 crash；验证：测试输出与 journal 状态入库
- [x] 10.6 双平台门禁：`cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets` 在 Windows 11 x64 与 Linux x64（ext4）各跑一次，并做一次跨平台包互导（Windows 导→Linux 入、反之）；验证：日志与 sha256 对比入库，未跑项标 ❌
- [x] 10.7 50k 级 merge/replace 时长与写阻断时长观测（信息性，不设预算）；验证：结果入库并标注口径
- [x] 10.8 新建 `docs/p2-backup-restore-acceptance.md`（验收 8/16/17/25、故障注入矩阵、未验证项）并更新 `docs/README.md`；验证：链接可解析、数字与证据一致

## Workflow follow-up

- 通过 `/openspec-verify-change` 验证后再归档；verify/archive/commit 不在本任务列表勾选。
- 归档后更新 `docs/README.md` 与证据索引；commit 前确认工作树干净。
