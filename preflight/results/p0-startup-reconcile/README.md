# `p0-startup-reconcile` 证据索引

本目录是 OpenSpec change `p0-startup-reconcile` 的验证证据根。生成文件不得手改；
更新请重跑 `preflight/p0-bench/` 下的脚本。

| 文件 | 内容 | 生成方式 |
|---|---|---|
| `windows-50k-baseline.json` + `raw/windows-50k-baseline-daemon.log` | 基线 `bd0e02c`（串行 startup reconcile），50,556 文件，warm cache | `analyze-startup-reconcile.py` 解析真实 daemon.log |
| `windows-50k.json` + `raw/windows-50k-daemon.log` | 优化后（并行预扫 8 workers），同一数据目录，50,556 文件，warm cache | 同上 |
| `summary.json` | 前后对比：基线 6,640 ms → 优化 2,944 ms（-55.66%，2.26×）；历史冷启动 293,012 ms 仅作参考 | `summarize-startup-reconcile.py` |
| `verify/independent-review.md`、`verify/independent.json` | lead 独立 verify（0 CRITICAL，5 WARNING） | lead |

## 结论

- 同一 50k 数据目录、交替运行、warm cache：`ready→reconcile` 从 **6,640 ms** 降到 **2,944 ms**，
  降幅 **55.66%**，约 **2.26×**；`checked=50556`、`restored=0`、`unregistered=0` 与基线一致。
- P0 收尾记录的 **293,012 ms** 是冷启动/Defender 参考值，不是同条件基线；本 change 没有声称
  冷缓存下也按同比例下降（Windows 文件缓存无法在此环境脚本化清空）。
- 50k 文件数从 50,525 变为 50,556，是 P0/P1 期间 probe 写入累积；两次对比使用同一数据目录。

## 复跑

```powershell
# 基线（bd0e02c）与优化后的 release 二进制各启动一次 daemon，等待 daemon.log 出现
# `启动对账完成` 后停止；把 daemon.log 解析为 JSON：
python preflight/p0-bench/analyze-startup-reconcile.py `
  --log preflight/results/p0-startup-reconcile/raw/windows-50k-daemon.log `
  --out preflight/results/p0-startup-reconcile/windows-50k.json `
  --binary target/release/grain.exe --notes-count 50556

python preflight/p0-bench/summarize-startup-reconcile.py `
  --baseline preflight/results/p0-startup-reconcile/windows-50k-baseline.json `
  --optimized preflight/results/p0-startup-reconcile/windows-50k.json `
  --out preflight/results/p0-startup-reconcile/summary.json
```
