# Design

## Context

`startup_reconcile`（`crates/grain-core/src/engine/maintenance.rs`）在 daemon ready 之后、
释放维护门之前运行。当前实现遍历 authority 文件集合与工作树集合的并集，逐个：

1. `symlink_metadata` 跳过符号链接；
2. 跳过未完成 intent 路径；
3. 读取 authority 记录；
4. `fs::read` 全文件 + SHA-256；
5. 哈希相同 → unchanged；不同 → 证据 + 用对象字节恢复；
6. 缺失 → restore_missing；未登记 → unregistered。

50k Windows 实测 293 s，单文件约 5.8 ms；瓶颈是逐文件串行 `fs::read`（Defender 实时扫描）
与 SHA-256。Linux 同规模约 19.6 s 端到端，说明算法本身可接受，Windows I/O 是主因。

## Goals / Non-Goals

**Goals**

- 在**不改变任何对外语义**的前提下，把 50k Windows `ready→reconcile` 墙钟时间显著降低。
- 保持候选顺序、报告计数、drift 证据、恢复写入和 intent 行为与串行路径一致。
- 对小数据量/单核/线程创建失败提供回退，不增加不可控内存。

**Non-Goals**

- 不引入 mtime/size 快速跳过或 authority schema 迁移（会弱化漂移检测，另开 change）。
- 不把 reconcile 异步化、不改变 `/health.ready`/`indexReady`/`E_BUSY` 语义。
- 不优化 watcher 的小批量 `reconcile_paths`（每次只有少量路径，串行更简单）。
- 不改 CLI/MCP/IPC/错误码/数据格式。

## Decisions

### D1. 两阶段：并行预扫 + 串行分类

- **预扫**只做只读工作：`symlink_metadata`、intent 跳过、`fs::read`、SHA-256、与 authority
  期望哈希比较。注册文件才读取；未登记文件只探测存在性，不读内容。
- 预扫返回紧凑的 `PreScan`：
  - `Unchanged`（哈希已匹配，不保留 bytes）
  - `Changed(Vec<u8>)`（保留 bytes 供 evidence/restore；通常极少）
  - `Missing` / `ReadFailed(reason)` / `Symlink` / `ExistsUnregistered` / `SkippedIntent`
- 分类阶段仍在单线程按原顺序执行：unchanged 只计数并标记 healed；changed 走原
  `restore_external`；missing 走 `restore_missing`；unregistered 走原逻辑。
- 这样最昂贵的 I/O/hash 并行，写路径/health/报告顺序保持串行确定性。

### D2. 有界线程数与内存

- 工作线程 `min(available_parallelism, 8)`；候选少于 256 个或只有 1 个 worker 时直接走原串行路径。
- 每个 worker 一次只读一个文件；只保留哈希不匹配文件的 bytes。50k 正常数据下预扫内存
  近似 `workers × 单文件大小`，而不是 `50k × 文件大小`。
- 哈希比较使用 `sha256_hex`（现有实现）；不新增依赖。

### D3. 失败与回退

- 线程创建/作用域失败回退串行（不影响正确性）。
- 单文件 `read_failed` 与串行路径同样进入 `Failed(reason)`，不静默跳过。
- 预扫只是读；实际恢复写入仍由分类阶段调用现有 `platform::atomic_write`，因此写锁/维护门/
  intent 语义不变。
- 符号链接、intent 路径、未登记文件语义与串行路径逐条对齐。

## Risks / Trade-offs

- [并行读在慢盘/Defender 下收益有限] → 50k Windows 实测前后对比；若收益不足则保留串行回退，
  不宣称达标。
- [changed 文件 bytes 暂存内存] → 仅在哈希不匹配时保留，且 50k 正常树几乎为空；极端全量漂移
  时内存上限为 workers × 单文件大小（笔记 ≤8 MiB）。
- [报告顺序/计数变化] → 预扫按候选索引回填，分类顺序不变；补超过 256 文件的顺序/计数测试。
- [线程数与 CI 资源冲突] → 上限 8；单核/小数据回退。

## Verification

- `cargo test -p grain-core engine::maintenance`（含新增并行路径测试）。
- 50k Windows：同一数据目录、同一 binary 前后对比 `ready→reconcile`；证据 JSON 用现有
  `preflight/p0-bench/analyze-startup-reconcile.py` 解析 daemon.log。
- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace --all-targets`（Windows；Linux 如环境允许）。
