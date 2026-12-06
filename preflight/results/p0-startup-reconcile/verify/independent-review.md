# p0-startup-reconcile 独立 verify（lead/root 执行）

- 日期：2026-12-07
- 验证者：lead（root agent；不是实现代理）
- 输入：`openspec/changes/p0-startup-reconcile/{proposal,design,tasks}`、`engine/maintenance.rs`、生成证据
- 方法：独立运行测试/门禁，复核并行预扫语义与 50k 前后对比证据。

## 1. 汇总

| 维度 | 结果 |
|---|---|
| Completeness | **8/8 tasks**；`skip_specs: true`（无 spec delta），`openspec validate --strict` 通过 |
| Correctness | 并行/串行混合树测试通过；`cargo test --workspace --all-targets` 全绿（Windows：core 518、server 69、e2e 31/31、vault e2e 2/2） |
| Coherence | 设计 D1–D3 与实现一致：并行只做读+哈希，分类/恢复/证据/报告仍按原顺序串行；无对外契约变化 |
| Performance | 同一 50k 数据目录、交替运行、warm cache：**6,640 ms → 2,944 ms（-55.66%，2.26×）**，`checked=50556` 一致 |

**最终判定：PASS（0 CRITICAL；WARNING 如下，Ready for archive with noted limitations）**

## 2. 独立执行的门禁

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | ✅ exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ exit 0 |
| `cargo test -p grain-core --lib engine::maintenance` | ✅ 19/19（含新增 >256 文件并行路径混合树测试） |
| `cargo test --workspace --all-targets` | ✅ 全绿，e2e 31/31 |
| `openspec validate p0-startup-reconcile --strict` | ✅ valid |
| 50k 前后对比 | ✅ `preflight/results/p0-startup-reconcile/summary.json` |

## 3. WARNING

1. **冷缓存未重新做对照**：Windows 文件缓存无法在此环境脚本化清空；P0 的 293,012 ms 是冷启动/Defender 参考值，不是同条件基线，不能宣称冷启动同比例下降。
2. **仅 Windows 50k 实测**：Linux 未重新跑 50k reconcile 计时；代码路径平台无关，Linux 语义由全量测试覆盖。
3. **数据目录差异**：P0 历史 50,525 文件，本次 50,556（P0/P1 probe 写入累积）；前后对比使用同一 50,556 文件目录。
4. **并行预扫不是异步对账**：仍保持 ready→indexReady 的维护门语义，未改变 `/health`/`E_BUSY` 契约。
5. 线程数上限 8；本机 16 核测试 16 workers 仅从 2.87 s 降到 2.47 s，收益不足以抵消额外资源，最终保留 8。

## 4. 证据路径

- 对比汇总：`preflight/results/p0-startup-reconcile/summary.json`
- 优化后原始日志/JSON：`preflight/results/p0-startup-reconcile/windows-50k.json`、`raw/windows-50k-daemon.log`
- 基线原始日志/JSON：`preflight/results/p0-startup-reconcile/windows-50k-baseline.json`、`raw/windows-50k-baseline-daemon.log`
- 独立 verify 本文件：`preflight/results/p0-startup-reconcile/verify/independent-review.md`
