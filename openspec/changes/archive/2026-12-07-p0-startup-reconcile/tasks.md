# Tasks

## 1. 实现并行预扫

- [x] 1.1 在 `crates/grain-core/src/engine/maintenance.rs` 增加 `PreScan` 与有界并行预扫：
  注册文件读+哈希+与 authority 期望哈希比较，未登记文件只探测存在性；intent 路径/符号链接
  按原语义跳过；候选 <256 或 worker=1 回退串行。
- [x] 1.2 重构 `startup_reconcile` 为「并行预扫 → 按原顺序串行分类」：unchanged 只计数/healed；
  changed 走原 `restore_external`；missing/read_failed/unregistered 走原逻辑；报告计数/顺序、
  drift 证据、恢复写入、intent 行为不变。
- [x] 1.3 增加测试：>256 文件走并行路径且计数/顺序正确；含 changed/missing/unregistered/
  symlink/intent 的混合树结果与串行路径一致；单 worker 回退路径。

## 2. 验证与证据

- [x] 2.1 运行 `cargo test -p grain-core engine::maintenance`、`cargo clippy -p grain-core
  --all-targets -- -D warnings`、`cargo fmt --all --check`。
- [x] 2.2 Windows 50k 真实 daemon 前后对比：同一 `.buildtmp/rss-residual-windows` 数据目录，
  记录 `ready→reconcile` 与 `checked/restored/unregistered`；证据写入
  `preflight/results/p0-startup-reconcile/windows-50k.json`（用 `preflight/p0-bench/analyze-startup-reconcile.py`）。
- [x] 2.3 更新 `docs/p0-acceptance-report.md` §10.4/§10.6 与 `preflight/results/p0-final-closure/README.md`：
  把 293 s 风险更新为优化后实测值（或如实记录收益不足）；不篡改历史 P0 JSON。
- [x] 2.4 全量回归：`cargo test --workspace --all-targets`（Windows；Linux 如可跑），确认
  P0/P1 既有 e2e 不回归；`openspec validate p0-startup-reconcile --strict` 通过。

## 3. 收尾

- [x] 3.1 独立 verify（实现/任务/证据对照），0 CRITICAL；归档并 commit。
