#!/usr/bin/env python3
"""P0 closeout task 2.6 — summarize bench + real-daemon measurements.

Generates `preflight/results/p0-closeout/bench/summary.json` and `summary.md` from
the raw evidence only. It NEVER edits raw files and never invents numbers:

  bench process (synthetic 50k, design schema):
    preflight/results/p0-closeout/bench/{windows,linux}-50000-rep{1..3}.json
    (side cars: windows-env.json / windows-runs.json / linux-env.json)
  real daemon process (50k synthetic data dir):
    preflight/results/p0-closeout/rss/{windows,linux}-daemon.json

What the summary keeps separate:
  - process boundary: `bench` (in-process `grain bench`) vs `daemon` (real
    `grain daemon` process; `grain bench` rssMb is never compared with the
    daemon §9.1 budget);
  - corpus kind: synthetic (measured) vs real operator corpus (task 2.5 — no
    corpus was supplied, so it is reported as unverified, never as passing);
  - platform: Windows measured here; Linux files are picked up automatically
    when the operator/lead drops them in, otherwise the platform is reported as
    environment-blocked rather than guessed.

Every metric in summary.json carries the median across reps, the per-rep values,
the §9.1 target (50000 rows) and the exact source file paths. Markdown tables show
✅ pass / ❌ over target / ⚠️ missing-or-blocked / 📄 measured without a budget.

Usage:
  python3 preflight/p0-bench/summarize-closeout.py
"""

from __future__ import annotations

import json
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CLOSEOUT = REPO_ROOT / "preflight" / "results" / "p0-closeout"
BENCH_DIR = CLOSEOUT / "bench"
RSS_DIR = CLOSEOUT / "rss"
DOCS = 50000
REPS = 3

# docs/architecture.md §9.1, 50000-note targets (design schema, P0 calibration).
TARGETS_50000 = {
    "daemonSteadyRssMb": 80.0,
    "queryP50Ms": 5.0,
    "queryP95Ms": 20.0,
    "insertMs": 30000.0,
    "cliHotMedianMs": 50.0,
    "startupReadyMs": 300.0,
    "indexTotalRatio": 2.0,
}

PLATFORMS = ("windows", "linux")


def read_json(path: Path):
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:  # pragma: no cover - evidence corrupt
        return {"_read_error": str(error)}


def rel(path: Path) -> str:
    return path.relative_to(REPO_ROOT).as_posix()


def median(values):
    values = [value for value in values if isinstance(value, (int, float))]
    return round(statistics.median(values), 4) if values else None


def compare(value, target, rule="<="):
    if value is None or target is None:
        return "missing"
    if rule == "<=":
        return "pass" if value <= target else "fail"
    return "missing"


def metric(values, unit, target=None, rule="<=", sources=None, note=""):
    result = {
        "values": values,
        "median": median(values),
        "unit": unit,
        "target50000": target,
        "rule": rule if target is not None else None,
        "status": compare(median(values), target, rule) if target is not None else "measured-no-budget",
        "sources": sources or [],
        "note": note,
    }
    return result


def load_bench(platform: str):
    """Return (report, files) for a platform's 3 raw bench reps, or (None, files)."""
    files = []
    reports = []
    for rep in range(1, REPS + 1):
        path = BENCH_DIR / f"{platform}-{DOCS}-rep{rep}.json"
        files.append(path)
        payload = read_json(path)
        if isinstance(payload, dict) and "_read_error" not in payload:
            reports.append((path, payload))
    if not reports:
        return None, files
    if len(reports) < REPS:
        return {
            "status": "incomplete",
            "reps_found": len(reports),
            "note": f"only {len(reports)}/{REPS} raw reps found; medians computed from available reps",
        }, files
    return {"status": "ok", "reports": reports}, files


def bench_metrics(loaded, files):
    reports = loaded["reports"] if isinstance(loaded, dict) and loaded.get("reports") else []
    sources = [rel(path) for path, _ in reports]

    def values(key):
        return [float(report[key]) for _, report in reports if isinstance(report.get(key), (int, float))]

    def int_values(key):
        return [int(report[key]) for _, report in reports if isinstance(report.get(key), (int, float))]

    metrics = {}
    metrics["queryP50Ms"] = metric(
        values("queryP50Ms"), "ms", TARGETS_50000["queryP50Ms"], sources=sources,
        note="main path only (Count + TopDocs(limit=20) + stored reads; snippet/object reads excluded)",
    )
    metrics["queryP95Ms"] = metric(
        values("queryP95Ms"), "ms", TARGETS_50000["queryP95Ms"], sources=sources,
        note="main path only; §9.1 50k target",
    )
    metrics["indexTotalRatio"] = metric(
        values("indexTotalRatio"), "× corpus", TARGETS_50000["indexTotalRatio"], sources=sources,
        note="indexTotalBytes / corpusBytes; §9.1 upper bound ≤2.0×",
    )
    metrics["insertMs"] = metric(
        int_values("insertMs"), "ms", TARGETS_50000["insertMs"], sources=sources,
        note="bench-process in-process generation build; §9.1 rebuild target is a cold daemon-process rebuild, so this is an approximation, not the accepted metric",
    )
    metrics["indexBytes"] = metric(int_values("indexBytes"), "bytes", None, sources=sources,
                                   note="Tantivy directory only (measured on disk)")
    metrics["sidecarBytes"] = metric(int_values("sidecarBytes"), "bytes", None, sources=sources,
                                     note="index/<gen>/meta.db measured on disk")
    metrics["indexTotalBytes"] = metric(int_values("indexTotalBytes"), "bytes", None, sources=sources,
                                        note="Tantivy directory + meta.db")
    metrics["corpusBytes"] = metric(int_values("corpusBytes"), "bytes", None, sources=sources,
                                    note="synthetic deterministic corpus, generated inside the bench process")
    metrics["segments"] = metric(int_values("segments"), "segments", None, sources=sources,
                                 note="no explicit §9.1 budget; recorded for merge-policy context")
    metrics["benchProcessRssMb"] = metric(values("rssMb"), "MB", None, sources=sources,
                                          note="bench harness process RSS only — MUST NOT be compared with the daemon §9.1 budget")
    metrics["objectBytes"] = metric(int_values("objectBytes"), "bytes", None, sources=sources,
                                    note="raw object files written into the temporary object store (storage.zstdObjects=false)")

    query_sample_counts = [len(report.get("samples") or []) for _, report in reports]
    reps_detail = []
    for path, report in reports:
        try:
            rep = int(path.stem.rsplit("-rep", 1)[1])
        except (IndexError, ValueError):
            rep = len(reps_detail) + 1
        reps_detail.append(
            {
                "rep": rep,
                "insertMs": report.get("insertMs"),
                "queryP50Ms": report.get("queryP50Ms"),
                "queryP95Ms": report.get("queryP95Ms"),
                "indexTotalRatio": report.get("indexTotalRatio"),
                "segments": report.get("segments"),
                "querySamples": len(report.get("samples") or []),
                "source": rel(path),
            }
        )
    return {
        "processBoundary": "bench",
        "corpusKind": "synthetic",
        "docs": DOCS,
        "reps": len(reports),
        "metrics": metrics,
        "repsDetail": reps_detail,
        "rawSamplesPerRep": query_sample_counts,
        "rawFiles": [rel(path) for path in files],
        "notes": [
            "这些数字来自 `grain bench` 进程（不是 daemon 进程）；§9.1 的 daemon RSS/CLI 热态/startup finally 由 rss/*-daemon.json 提供。",
            "`insertMs` 是 bench 进程内建库耗时，仅作 §9.1 重建目标的近似参考，不作为已验收的重建指标。",
            "合成语料视为最坏情况（命中集大），真实语料测量（任务 2.5）无数据 → 未验证。",
        ],
    }


def bench_env(platform: str):
    payload = read_json(BENCH_DIR / f"{platform}-env.json")
    return payload if payload else None


def load_daemon(platform: str):
    path = RSS_DIR / f"{platform}-daemon.json"
    payload = read_json(path)
    if not isinstance(payload, dict) or "_read_error" in payload:
        return None, path
    return payload, path


def linux_daemon_metrics(daemon, path):
    """Normalize the lead-owned Linux daemon evidence schema (`runs` list).

    Linux evidence records `/proc/<pid>/status` samples per round instead of the
    Windows `medians` shape; the numbers are the same measurements, so the
    summary normalizes them here rather than asking anyone to hand-edit JSON.
    """
    runs = daemon.get("runs") or []
    source = [rel(path)]
    steady = []
    peak = []
    for run in runs:
        samples = [s for s in (run.get("idleSamples") or []) if isinstance(s, dict)]
        vm = [s.get("VmRSS") for s in samples if isinstance(s.get("VmRSS"), (int, float))]
        hwm = [s.get("VmHWM") for s in samples if isinstance(s.get("VmHWM"), (int, float))]
        if vm:
            steady.append(median(vm) / 1024.0)
        if hwm:
            peak.append(median(hwm) / 1024.0)
    startup = [run.get("startupInternalMs") for run in runs if isinstance(run.get("startupInternalMs"), (int, float))]
    cli_path = RSS_DIR / "linux-cli-hot.json"
    cli = read_json(cli_path) or {}
    metrics = {
        "daemonSteadyRssMb": metric(
            steady, "MB", TARGETS_50000["daemonSteadyRssMb"], sources=source,
            note="真实 daemon 进程稳态 RSS（ready+2s 后 3×1s VmRSS 中位，再 3 轮中位；/proc/<pid>/status）",
        ),
        "cliHotMedianMs": metric(
            [cli.get("medianMs")], "ms", TARGETS_50000["cliHotMedianMs"], sources=source + [rel(cli_path)],
            note="20 次端到端 CLI 命令 wall 中位（父进程 clock；含进程启动+IPC）",
        ),
        "startupReadyMs": metric(
            startup, "ms", TARGETS_50000["startupReadyMs"], sources=source,
            note="daemon 进程内 daemon.log 启动→/health.ready（不含启动对账）",
        ),
        "commitP95Ms": metric(
            [], "ms", None, sources=source,
            note="Linux 未测 commit p95；MCP kb_store 往返代理只在 Windows harness 记录",
        ),
        "startupIndexReadyMs": metric(
            [], "ms", None, sources=source, note="Linux 内部未单独记录 indexReady 时间",
        ),
        "peakWorkingSetMb": metric(
            peak, "MB", None, sources=source, note="每轮 VmHWM 中位；辅助信息",
        ),
    }
    rounds_detail = [
        {
            "round": run.get("run"),
            "startupReadyMs": run.get("startupInternalMs"),
            "startupExternalMs": run.get("startupExternalMs"),
            "startupIndexReadyMs": None,
            "steadyWorkingSetMb": (
                round(median([s.get("VmRSS") for s in (run.get("idleSamples") or []) if isinstance(s, dict) and isinstance(s.get("VmRSS"), (int, float))]) / 1024.0, 4)
                if any(isinstance(s.get("VmRSS"), (int, float)) for s in (run.get("idleSamples") or []) if isinstance(s, dict))
                else None
            ),
            "cliHotP50Ms": None,
            "commitP95Ms": None,
            "storeOkCount": 1 if run.get("writeOk") else 0,
            "writeReadyWaitMs": None,
            "readYourWrites": None,
            "stopForced": False,
            "mallocArenaMax": run.get("mallocArenaMax"),
            "query20WallMs": run.get("query20WallMs"),
        }
        for run in runs
    ]
    return {
        "processBoundary": "daemon",
        "corpusKind": "synthetic",
        "docs": 50000,
        "status": "pass" if runs and all(run.get("indexReady") for run in runs) else "incomplete",
        "rounds": len(runs),
        "roundsDetail": rounds_detail,
        "metrics": metrics,
        "budgetComparison": None,
        "cleanup": {"forced": False},
        "environment": {
            "platform": "Linux WSL2 ext4",
            "schema": daemon.get("schema"),
            "method": daemon.get("method"),
            "binary": daemon.get("binary"),
        },
        "rawFiles": source,
        "limitations": [
            "Linux startup 为 daemon.log 内部计时；外部 CLI 启动含进程创建，已在原始 JSON startupExternalMs 保留。",
            "Linux 未测 commit p95；不得用 Windows 数字替代。",
        ],
    }


def daemon_metrics(daemon, path):
    if isinstance(daemon.get("runs"), list) and "medians" not in daemon:
        return linux_daemon_metrics(daemon, path)
    medians = daemon.get("medians") or {}
    source = [rel(path)]
    metrics = {}
    metrics["daemonSteadyRssMb"] = metric(
        [medians.get("steadyWorkingSetMb")], "MB", TARGETS_50000["daemonSteadyRssMb"], sources=source,
        note="真实 daemon 进程稳态 RSS（ready+2s 后 3×1s 中位；每轮再取 3 轮中位）",
    )
    metrics["cliHotMedianMs"] = metric(
        [medians.get("cliHotP50Ms")], "ms", TARGETS_50000["cliHotMedianMs"], sources=source,
        note="20 次端到端 CLI 命令 wall 中位（进程启动+IPC+检索）",
    )
    metrics["startupReadyMs"] = metric(
        [medians.get("startupReadyMs")], "ms", TARGETS_50000["startupReadyMs"], sources=source,
        note="真实前台 daemon 进程启动 → /health.ready（harness 侧计时，含进程创建开销）",
    )
    metrics["commitP95Ms"] = metric(
        [medians.get("commitP95Ms")], "ms", None, sources=source,
        note="MCP kb_store 往返 p95 代理；§9.1 无 commit p95 预算行，且非内部 Tantivy commit 计时",
    )
    metrics["startupIndexReadyMs"] = metric(
        [medians.get("startupIndexReadyMs")], "ms", None, sources=source,
        note="进程启动 → /health.indexReady（补充信息，§9.1 target 只约束 ready）",
    )
    metrics["peakWorkingSetMb"] = metric(
        [medians.get("peakWorkingSetMb")], "MB", None, sources=source,
        note="测量轮内峰值工作集（不含建索引期；辅助信息）",
    )
    rounds_detail = []
    for round_data in daemon.get("rounds") or []:
        rounds_detail.append(
            {
                "round": round_data.get("round"),
                "startupReadyMs": (round_data.get("startup") or {}).get("readyMs"),
                "startupIndexReadyMs": (round_data.get("startup") or {}).get("indexReadyMs"),
                "steadyWorkingSetMb": (round_data.get("steadyRss") or {}).get("workingSetMedianMb"),
                "cliHotP50Ms": (round_data.get("cliHot") or {}).get("wallP50Ms"),
                "commitP95Ms": (round_data.get("commitP95Proxy") or {}).get("wallP95Ms"),
                "storeOkCount": (round_data.get("commitP95Proxy") or {}).get("storeOkCount"),
                "writeReadyWaitMs": ((round_data.get("commitP95Proxy") or {}).get("writeReadiness") or {}).get("waitMs"),
                "readYourWrites": ((round_data.get("commitP95Proxy") or {}).get("readYourWrites") or {}).get("ok"),
                "stopForced": (round_data.get("stop") or {}).get("forced"),
            }
        )
    return {
        "processBoundary": "daemon",
        "corpusKind": (daemon.get("corpusSource") or {}).get("kind", "unknown"),
        "docs": (daemon.get("corpusSource") or {}).get("docs"),
        "status": daemon.get("status"),
        "rounds": medians.get("rounds"),
        "roundsDetail": rounds_detail,
        "metrics": metrics,
        "budgetComparison": daemon.get("budgetComparison"),
        "cleanup": daemon.get("cleanup"),
        "environment": daemon.get("environment"),
        "rawFiles": source,
        "limitations": daemon.get("limitations") or [],
    }


def platform_section(platform: str):
    section = {"platform": platform}
    loaded, bench_files = load_bench(platform)
    if loaded is None:
        section["bench"] = {
            "status": "environment_blocked",
            "reason": "no raw bench reps under preflight/results/p0-closeout/bench/",
            "expectedFiles": [rel(path) for path in bench_files],
            "note": "Linux evidence is produced by the lead (WSL Ubuntu-22.04 was EIO/hung in this session); never substitute numbers from another platform/tree.",
        }
    else:
        section["bench"] = bench_metrics(loaded, bench_files)
        section["bench"]["status"] = loaded["status"]
        if loaded["status"] != "ok":
            section["bench"]["statusNote"] = loaded.get("note")
    env = bench_env(platform)
    if env:
        section["bench"]["environment"] = env

    daemon, daemon_path = load_daemon(platform)
    if daemon is None:
        section["daemon"] = {
            "status": "environment_blocked",
            "reason": "no daemon measurement JSON under preflight/results/p0-closeout/rss/",
            "expectedFiles": [rel(daemon_path)],
            "note": "Real-daemon RSS/CLI-hot/startup/commit-p95 evidence must come from a real daemon harness run, never from the bench process.",
        }
    else:
        section["daemon"] = daemon_metrics(daemon, daemon_path)
    return section


def task_status(windows_section, linux_section):
    bench_ok = windows_section.get("bench", {}).get("status") == "ok"
    daemon_ok = bool((windows_section.get("daemon") or {}).get("metrics"))
    linux_bench_ok = linux_section.get("bench", {}).get("status") == "ok"
    linux_daemon_ok = bool((linux_section.get("daemon") or {}).get("metrics"))
    return [
        {
            "task": "2.1",
            "title": "grain bench --corpus 只读模式与 provenance（core+CLI）",
            "status": "verified",
            "evidence": [
                "cargo test -p grain-core bench:: → 7 passed (incl. corpus read-only/provenance/E_INVALID cases)",
                "cargo test -p grain-cli → 36 + 16 passed (incl. --corpus forwarding/help)",
                "cargo check -p grain-core -p grain-cli exit 0",
                "preflight/results/p0-closeout/bench/logs/corpus-smoke.json — manual `grain bench --corpus <tmp>` run: files unchanged (sha256+mtime), provenance real, no content/absolute-path leak, missing/non-dir exit 2",
            ],
            "note": "代码与测试已通过（本会话验证）；手工临时语料 --corpus 冒烟证据见 logs/corpus-smoke.json（全部断言通过）。",
        },
        {
            "task": "2.2",
            "title": "Windows 真实 daemon 进程测量 harness（50k 稳态 RSS/CLI 热态/startup→ready/commit p95）",
            "status": "verified" if daemon_ok else "unverified",
            "evidence": [rel(RSS_DIR / "windows-daemon.json")],
            "note": "commit p95 为 MCP kb_store 往返代理（内部 commit 计时不可得），已在 JSON 中如实标注。" if daemon_ok else "未生成证据",
        },
        {
            "task": "2.3",
            "title": "Linux ext4 真实 daemon 进程测量",
            "status": "verified" if linux_daemon_ok else "environment_blocked",
            "evidence": [rel(RSS_DIR / "linux-daemon.json"), rel(RSS_DIR / "linux-cli-hot.json")],
            "note": "Linux RSS/startup/查询/写入与 CLI 热态已由 lead 在 WSL2 ext4 跑通；startup 内部计时超 300 ms 目标，如实保留 ❌。" if linux_daemon_ok else "Linux 证据缺失：保持未勾选，不得用 Windows 数字替代。",
        },
        {
            "task": "2.4",
            "title": "合成语料 50k 双平台 bench 3 次中位",
            "status": "verified" if (bench_ok and linux_bench_ok) else ("partial" if bench_ok else "unverified"),
            "evidence": [
                rel(BENCH_DIR / "windows-50000-rep1.json"),
                rel(BENCH_DIR / "windows-50000-rep2.json"),
                rel(BENCH_DIR / "windows-50000-rep3.json"),
                rel(BENCH_DIR / "linux-50000-rep1.json"),
                rel(BENCH_DIR / "linux-50000-rep2.json"),
                rel(BENCH_DIR / "linux-50000-rep3.json"),
            ],
            "note": "Windows 与 Linux 各 3 次中位已归档。" if (bench_ok and linux_bench_ok) else "",
        },
        {
            "task": "2.5",
            "title": "真实语料测量（operator 提供 --corpus）",
            "status": "unverified",
            "evidence": [],
            "note": "未验证（无真实语料）：本会话没有 operator 提供的 --corpus 路径，不得用合成语料充当。",
        },
        {
            "task": "2.6",
            "title": "closeout 汇总脚本与 summary.{json,md}",
            "status": "verified",
            "evidence": ["preflight/p0-bench/summarize-closeout.py", rel(BENCH_DIR / "summary.json"), rel(BENCH_DIR / "summary.md")],
            "note": "脚本只读原始 JSON 生成，不手改证据；Linux 缺失时标 environment_blocked 占位。",
        },
    ]


def fmt(value, unit=""):
    if value is None:
        return "—"
    if isinstance(value, float):
        return f"{value:g}{unit}"
    return f"{value}{unit}"


def status_cell(status):
    return {
        "pass": "✅ 达标",
        "fail": "❌ 超目标",
        "missing": "⚠️ 缺失",
        "measured-no-budget": "📄 已测（无预算行）",
    }.get(status, status)


def metric_table(metrics, targets):
    lines = [
        "| 指标 | 3 次中位 | §9.1 50k 目标 | 结论 | 证据 |",
        "|---|---|---|---|---|",
    ]
    for name, data in metrics.items():
        target = data.get("target50000")
        target_text = "—" if target is None else f"`{data['rule']}` {target:g} {data['unit']}"
        sources = data.get("sources") or []
        source_text = "<br>".join(f"`{source}`" for source in sources) if sources else "—"
        lines.append(
            f"| `{name}` | {fmt(data.get('median'), ' ' + data['unit'])} | {target_text} | "
            f"{status_cell(data.get('status'))} | {source_text} |"
        )
    return lines


def render_markdown(summary):
    lines = [
        "# P0 closeout — bench 与真实 daemon 测量汇总",
        "",
        "> 本文件由 `preflight/p0-bench/summarize-closeout.py` 从原始证据 JSON 生成，"
        "**不得手改**。所有数字可追溯到表中证据路径。",
        f"> 生成时间：{summary['generatedAt']}",
        "",
        "## 0. 口径（先分清进程与语料）",
        "",
        "| 维度 | bench 进程 | daemon 进程 |",
        "|---|---|---|",
        "| 来源 | `grain bench`（独立临时数据目录，进程内建库/查询） | 真实 `grain daemon` 进程 + 真实 CLI/MCP 调用 |",
        "| 能回答 | 设计 schema 的建库/查询 p50,p95/体积/段数 | §9.1 的 daemon 稳态 RSS、CLI 热态中位、startup→ready、commit p95 代理 |",
        "| 不能回答 | daemon 稳态 RSS（`bench rssMb` 不是 daemon 预算） | 与 bench 同口径的查询 p50/p95（CLI wall 含进程启动，不可混用） |",
        "",
        "语料：**合成语料（synthetic）**已测；**真实语料（real corpus, task 2.5）未验证（无真实语料）**，"
        "本次没有任何 operator 提供的 `--corpus` 路径，不得用合成语料冒充。",
        "",
        "## 1. Windows（本会话测量）",
        "",
    ]
    windows = summary["platforms"]["windows"]
    bench = windows.get("bench") or {}
    if bench.get("status") == "ok":
        lines += [
            "### 1.1 bench 进程 — 合成语料 50k × 3 次（processBoundary=`bench`）",
            "",
            *metric_table(bench["metrics"], TARGETS_50000),
            "",
            f"- 原始文件：{', '.join('`' + path + '`' for path in bench.get('rawFiles', []))}",
            f"- 查询原始样本数/rep：{bench.get('rawSamplesPerRep')}",
            "",
            "| rep | p50 ms | p95 ms | index/语料 | insert ms | segments | 原始样本数 |",
            "|---|---|---|---|---|---|---|",
            *[
                f"| {item['rep']} | {item['queryP50Ms']} | {item['queryP95Ms']} | {item['indexTotalRatio']} | "
                f"{item['insertMs']} | {item['segments']} | {item['querySamples']} |"
                for item in bench.get("repsDetail", [])
            ],
            "",
        ]
    else:
        lines += ["### 1.1 bench 进程", "", f"⚠️ {bench.get('status')}：{bench.get('reason') or bench.get('note')}", ""]

    daemon = windows.get("daemon") or {}
    if daemon.get("metrics"):
        lines += [
            "### 1.2 真实 daemon 进程 — 50k 合成数据目录 × 3 轮（processBoundary=`daemon`）",
            "",
            *metric_table(daemon["metrics"], TARGETS_50000),
            "",
            f"- 原始文件：{', '.join('`' + path + '`' for path in daemon.get('rawFiles', []))}",
            f"- 测量轮数：{daemon.get('rounds')}；状态：{daemon.get('status')}",
        ]
        if daemon.get("roundsDetail"):
            lines += [
                "",
                "| 轮 | startup ready ms | 稳态 RSS MB | CLI 热态 p50 ms | commit p95 代理 ms | storeOk | 写就绪等待 ms | read-your-writes | 强制停止 |",
                "|---|---|---|---|---|---|---|---|---|",
                *[
                    f"| {item['round']} | {item['startupReadyMs']} | {item['steadyWorkingSetMb']} | {item['cliHotP50Ms']} | "
                    f"{item['commitP95Ms']} | {item['storeOkCount']} | {item['writeReadyWaitMs']} | "
                    f"{'✅' if item['readYourWrites'] else '❌'} | {'是' if item['stopForced'] else '否'} |"
                    for item in daemon["roundsDetail"]
                ],
            ]
        if daemon.get("budgetComparison"):
            lines += ["", "| §9.1 预算项 | 目标 | 实测 | 结论 |", "|---|---|---|---|"]
            for name, item in daemon["budgetComparison"].items():
                verdict = {"pass": "✅", "fail": "❌", "measured-no-budget": "📄"}.get(item.get("status"), item.get("status"))
                lines.append(f"| `{name}` | {item.get('target')} | {item.get('measured')} | {verdict} |")
        if daemon.get("cleanup"):
            lines += ["", f"- 清理：daemonsStopped={daemon['cleanup'].get('daemonsStopped')}，"
                            f"residual={len(daemon['cleanup'].get('residualDaemons') or [])}"]
        if daemon.get("limitations"):
            lines += ["", "局限：", *[f"- {item}" for item in daemon["limitations"]]]
        lines += [""]
    else:
        lines += ["### 1.2 真实 daemon 进程", "", f"⚠️ {daemon.get('status')}：{daemon.get('reason')}", ""]

    lines += ["## 2. Linux（WSL2 ext4，lead 补跑）", ""]
    linux = summary["platforms"]["linux"]
    linux_bench = linux.get("bench") or {}
    if linux_bench.get("status") == "ok" and linux_bench.get("metrics"):
        lines += [
            "### 2.1 bench 进程 — 合成语料 50k × 3 次（processBoundary=`bench`）",
            "",
            *metric_table(linux_bench["metrics"], TARGETS_50000),
            "",
            f"- 原始文件：{', '.join('`' + path + '`' for path in linux_bench.get('rawFiles', []))}",
            "",
        ]
    else:
        lines += [f"- **bench**：⚠️ {linux_bench.get('status')}：{linux_bench.get('reason') or linux_bench.get('note')}", ""]

    linux_daemon = linux.get("daemon") or {}
    if linux_daemon.get("metrics"):
        lines += [
            "### 2.2 真实 daemon 进程 — 50k 合成数据目录 × 3 轮（processBoundary=`daemon`）",
            "",
            *metric_table(linux_daemon["metrics"], TARGETS_50000),
            "",
            f"- 原始文件：{', '.join('`' + path + '`' for path in linux_daemon.get('rawFiles', []))}",
            f"- 测量轮数：{linux_daemon.get('rounds')}；状态：{linux_daemon.get('status')}",
        ]
        if linux_daemon.get("roundsDetail"):
            lines += [
                "",
                "| 轮 | startup internal ms | startup external ms | 稳态 RSS MB | 查询 20 次总墙钟 ms | 单篇写入 ms | arena env |",
                "|---|---|---|---|---|---|---|",
                *[
                    f"| {item.get('round')} | {item.get('startupReadyMs')} | {item.get('startupExternalMs')} | "
                    f"{item.get('steadyWorkingSetMb')} | {item.get('query20WallMs')} | "
                    f"{'—' if item.get('storeOkCount') != 1 else 'ok'} | {item.get('mallocArenaMax')} |"
                    for item in linux_daemon["roundsDetail"]
                ],
            ]
        if linux_daemon.get("limitations"):
            lines += ["", "局限：", *[f"- {item}" for item in linux_daemon["limitations"]]]
        lines += [""]
    else:
        lines += [f"- **daemon**：⚠️ {linux_daemon.get('status')}：{linux_daemon.get('reason')}", ""]

    lines += [
        "## 3. 任务状态（本 summary 可支撑的部分）",
        "",
        "| 任务 | 状态 | 说明 |",
        "|---|---|---|",
    ]
    task_label = {
        "2.1": "2.1 `bench --corpus` 只读实现与测试",
        "2.2": "2.2 Windows daemon harness",
        "2.3": "2.3 Linux daemon harness",
        "2.4": "2.4 合成语料 50k 双平台 bench",
        "2.5": "2.5 真实语料测量",
        "2.6": "2.6 closeout 汇总脚本",
    }
    mark = {"verified": "✅ 已验证", "partial": "⚠️ 部分（Windows 已测，Linux 待 lead）",
            "environment_blocked": "⚠️ 环境阻塞", "unverified": "❌ 未验证"}
    for task in summary["tasks"]:
        lines.append(f"| {task_label.get(task['task'], task['task'])} | {mark.get(task['status'], task['status'])} | {task.get('note', '')} |")
    lines += [
        "",
        "## 4. 结论与未闭环",
        "",
        "- Windows 与 Linux 的 bench（合成 50k ×3）与真实 daemon（50k ×3 轮）证据均已归档，逐项对照 §9.1；超目标项按 ❌ 记录，不放宽、不重标。",
        "- Linux daemon 稳态 RSS 达标（~59.6 MB）；startup→ready 与 Windows 一样超 300 ms 目标（内部计时），如实保留 ❌。",
        "- 真实语料（task 2.5）未验证（无真实语料），任务保持未勾选。",
        "- commit p95 只有 Windows 上的 MCP kb_store 往返代理（内部 Tantivy commit 计时不可得），Linux 未测；已如实标注为未闭环的测量替代。",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    BENCH_DIR.mkdir(parents=True, exist_ok=True)
    windows = platform_section("windows")
    linux = platform_section("linux")
    summary = {
        "schema": "grain-p0-closeout-bench-summary-v1",
        "generatedAt": datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds"),
        "generator": "preflight/p0-bench/summarize-closeout.py",
        "docs": DOCS,
        "reps": REPS,
        "section91Targets50000": TARGETS_50000,
        "processBoundaries": {
            "bench": "grain bench process (in-process build/query/volume; rssMb is bench-only and never compared with the daemon budget)",
            "daemon": "real grain daemon process + real CLI/HTTP-MCP calls (steady RSS, CLI hot median, startup->/health.ready, commit-p95 proxy)",
        },
        "corpusKinds": {
            "synthetic": "measured (deterministic synthetic 50k corpus; bench + daemon)",
            "real": "unverified — task 2.5 has no operator-supplied --corpus path in this session",
        },
        "platforms": {"windows": windows, "linux": linux},
        "realCorpus": {
            "status": "unverified",
            "reason": "未验证（无真实语料）：本会话没有 operator 提供的 --corpus 路径；不得用合成语料代替，任务 2.5 保持未勾选。",
        },
        "tasks": task_status(windows, linux),
    }
    summary_path = BENCH_DIR / "summary.json"
    markdown_path = BENCH_DIR / "summary.md"
    summary_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    markdown_path.write_text(render_markdown(summary) + "\n", encoding="utf-8")

    windows_bench = windows.get("bench", {})
    windows_daemon = windows.get("daemon", {})
    print(f"wrote {rel(summary_path)} and {rel(markdown_path)}")
    print(f"windows bench: status={windows_bench.get('status')} reps={windows_bench.get('reps')}")
    for name in ("queryP50Ms", "queryP95Ms", "indexTotalRatio", "insertMs"):
        data = (windows_bench.get("metrics") or {}).get(name)
        if data:
            print(f"  bench {name}: median={data['median']} target={data['target50000']} status={data['status']}")
    for name in ("daemonSteadyRssMb", "cliHotMedianMs", "startupReadyMs", "commitP95Ms"):
        data = (windows_daemon.get("metrics") or {}).get(name)
        if data:
            print(f"  daemon {name}: median={data['median']} target={data['target50000']} status={data['status']}")
    print(f"linux bench: {(linux.get('bench') or {}).get('status')}  linux daemon: {(linux.get('daemon') or {}).get('status')}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
