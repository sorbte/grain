# P0 final closure 证据索引（p0-final-closure）

> 本目录是 `p0-final-closure` change 的证据根。生成文件不得手改；所有数字由 `preflight/p0-bench/`、`preflight/ci/` 的脚本产出并由 `summarize-final-closure.py` 汇总。报告引用时必须同时给出证据路径、进程边界（bench / daemon / cold CLI）与 REP id。

## 1. 目录

| 组 | 文件 | 内容 | 进程/语料边界 | 状态 |
|---|---|---|---|---|
| `memory/` | `windows-body-memory-final2.json`、`linux-body-memory-final2.json` | 1/2/4/8 MiB × 单/多 token 合法大正文写入的 idle/peak/settled 样本；final2 = 流式预处理 + 大正文后 `malloc_trim` | daemon / synthetic-large-body | complete（8/8 case pass；峰值进入 actual-threshold 校准，settled 达 expected） |
| `memory/` | `windows-body-memory-final.json`、`linux-body-memory-final.json` | 流式预处理、尚未加 `malloc_trim` 的中间轮（A/B：settled 对照） | daemon / synthetic-large-body | complete（中间对照保留，不作为最终口径） |
| `bench/` | `{windows,linux}-{2000,10000,50000}-rep{1,2,3}.json` + `logs/` | 最终 release 二进制上的 2k/10k/50k 设计 schema bench，每档 3 次 | bench / synthetic | complete（9×2 次；50k 与 §9.1 对照） |
| `commit-p95/` | `windows-commit-p95.json`、`linux-commit-p95.json` | daemon 内部 `index.commit.timing` 事件的 p50/p95/原始样本；不是 MCP 往返代理 | daemon / synthetic | complete（Windows 31 samples、Linux 30 samples） |
| `commit-p95/` | `windows-daemon.json`、`linux-daemon.json` | 产生 commit 事件的 daemon harness 原始输出（含 startup/RSS/CLI/MCP 辅助信息） | daemon / synthetic | complete |
| `rebuild/` | `linux-cold-rebuild.json` | 严格冷重建观察：冷进程、独立临时目录、复制 50k 后删除 index、`grain index rebuild --accept-external` 3 轮；含 wall/RSS | cold CLI+daemon / synthetic | 见文件（Linux 端到端观察；**不等于 §9.1 bench 重建预算**） |
| `rebuild/` | `windows-cold-rebuild-smoke2.json` | Windows 50k 端到端冷重建尝试：startup reconciliation 300 s 内未完成（partial，0/1 成功） | cold CLI+daemon / synthetic | auxiliary / not passing（记录为运维风险） |
| `startup-reconcile/` | `windows-50k.json` | P0.1 诊断：从真实 daemon 日志解析 ready（1721.78 ms）→ startup_reconcile 完成（293,012 ms，checked=50525）；证明 ready 预算不受影响但写就绪被全量读+SHA-256 延迟 | daemon / synthetic | diagnosis（不是 §9.1 budget；P1 不阻塞） |
| `preflight/results/p0-startup-reconcile/` | `summary.json` | P0.1 修复：并行预扫，warm cache 6,640→2,944 ms（-55.66%，2.26×）；冷缓存未重测 | daemon / synthetic | fixed / informational |
| `ci/` | `github-actions/{windows,linux-gnu,linux-musl}/`、`ci/README.md`、`windows-cross-session.json` | GitHub Actions 最终 run `47618658596`（commit `cc55a2a`）：Windows 10/10 pass、原生 Linux 11/11 pass + `native-linux.json` pass、musl 构建 pass；本机跨会话 blocked | CI / 本地 | complete（4 个 job 全 success；Windows 跨会话仍 blocked，不伪造） |
| `verify/` | `{note-store,search-index}.json` | 两个 delta spec 的独立 verify verdict（iteration 1，均 PASS、0 CRITICAL、0 warning） | 规格验证 | complete |

## 2. 复跑命令

```powershell
# 8 MiB 大正文（Windows；先建目录并修 ACL）
pwsh -NoProfile -File preflight/p0-bench/measure-body-memory-windows.ps1 `
  -Exe target\release\grain.exe -DataDir .buildtmp\p0-final-closure\body-memory-final2 `
  -OutFile preflight/results/p0-final-closure/memory/windows-body-memory-final2.json

# 2k/10k/50k bench（Windows，每档 3 次）
foreach ($n in 2000,10000,50000) { 1..3 | ForEach-Object {
  .\target\release\grain.exe bench --docs $n --json `
    --out preflight/results/p0-final-closure/bench/windows-$n-rep$_.json
} }

# commit p95（Windows，先跑 daemon harness 再解析 daemon.log）
pwsh -NoProfile -File preflight/p0-bench/measure-daemon-windows.ps1 `
  -Exe target\release\grain.exe -DataDir .buildtmp\rss-residual-windows -SkipPrepare `
  -Rounds 1 -CliQueries 2 -CommitWrites 30 `
  -OutFile preflight/results/p0-final-closure/commit-p95/windows-daemon.json
pwsh -NoProfile -File preflight/p0-bench/parse-commit-timing.ps1 `
  -Log .buildtmp\rss-residual-windows\.grain\daemon.log -Binary target\release\grain.exe `
  -OutFile preflight/results/p0-final-closure/commit-p95/windows-commit-p95.json
```

```bash
# Linux/WSL2（仓库与数据目录必须在 ext4；数据目录不得放 /mnt/*）
python3 preflight/p0-bench/measure-body-memory-linux.py \
  --exe /root/grain/target/release/grain \
  --data-dir /root/p0-final-closure/body-memory-final2 \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-final-closure/memory/linux-body-memory-final2.json

for n in 2000 10000 50000; do for r in 1 2 3; do
  /root/grain/target/release/grain bench --docs "$n" --json \
    --out "/mnt/e/M/Rust/grain/preflight/results/p0-final-closure/bench/linux-$n-rep$r.json"
done; done

rm -f /root/closeout-50k/.grain/daemon.json /root/closeout-50k/.grain/daemon.lock
bash preflight/p0-bench/measure-daemon-linux.sh --data-dir /root/closeout-50k \
  --exe /root/grain/target/release/grain --reps 1 --cli-runs 2 --mcp-samples 30 --skip-rebuild \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-final-closure/commit-p95/linux-daemon.json
python3 preflight/p0-bench/parse-commit-timing.py \
  --log /root/closeout-50k/.grain/daemon.log --binary /root/grain/target/release/grain \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-final-closure/commit-p95/linux-commit-p95.json \
  --rep wsl2-ubuntu2204-dev-01

bash preflight/p0-bench/measure-cold-rebuild.sh --exe /root/grain/target/release/grain \
  --source-data-dir /root/grain-data-50k \
  --work-dir /root/p0-final-closure/cold-rebuild-final \
  --out /mnt/e/M/Rust/grain/preflight/results/p0-final-closure/rebuild/linux-cold-rebuild.json \
  --rounds 3
```

## 3. 口径与诚实性

- **8 MiB**：峰值是写路径 VmHWM / WorkingSet64 近似，**不是** idle 稳态 RSS；最终按 `docs/architecture.md` §9.1.1 记录 actual threshold（384 MB peak，REP 绑定），settled 保持 expected ≤128 MB。8 MiB 大小/控制字符/错误码契约不变。
- **commit p95**：只解析 daemon 内部 `index.commit.timing` 事件；MCP/CLI 往返只能作 proxy，不得冒充。
- **冷重建**：`grain index rebuild` 会先启动 daemon 并等待 startup reconciliation，端到端墙钟包含恢复扫描，**不能**与 §9.1 的 bench `insertMs` 直接比较；它是运维观测项。Windows 50k 本轮 300 s 内未完成，作为已知风险记录，不据此改 §9.1 bench 判定。
- **bench**：2k/10k/50k 三档必须在最终二进制上有证据；缺失档位标 `not measured`，不得外推为通过。
- **24 h soak**：未实跑，按 §13 不属 P0 退出标准，延期到 P4；本目录不产生 24 h 证据。
- 历史证据（`preflight/results/p0-residual-hardening/`、`p0-closeout/`、`p0/`）保持未修改；本目录只新增最终收口证据。
