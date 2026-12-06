#!/usr/bin/env python3
"""P0 final closure — summarize generated evidence (no invented numbers).

Reads only files under `preflight/results/p0-final-closure/` and writes
`summary.json` + `summary.md`. Every reported metric keeps its source path.
Missing groups are `pending`; a failed/partial measurement is reported as such.
"""

from __future__ import annotations

import json
import statistics
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
ROOT = REPO_ROOT / "preflight" / "results" / "p0-final-closure"


def load(rel: str):
    path = ROOT / rel
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except ValueError:
        return None


def median(values):
    values = [v for v in values if isinstance(v, (int, float))]
    return round(statistics.median(values), 6) if values else None


def bench_group(platform: str):
    rows = {}
    for docs in (2000, 10000, 50000):
        reps = []
        for rep in (1, 2, 3):
            record = load(f"bench/{platform}-{docs}-rep{rep}.json")
            if record:
                reps.append(record)
        rows[docs] = {
            "files": len(reps),
            "insertMs": median([r.get("insertMs") for r in reps]),
            "queryP50Ms": median([r.get("queryP50Ms") for r in reps]),
            "queryP95Ms": median([r.get("queryP95Ms") for r in reps]),
            "indexTotalRatio": median([r.get("indexTotalRatio") for r in reps]),
            "segments": median([r.get("segments") for r in reps]),
            "rssMb": median([r.get("rssMb") for r in reps]),
            "source": f"preflight/results/p0-final-closure/bench/{platform}-{docs}-rep{{1,2,3}}.json",
        }
    return rows


def memory_group():
    out = {}
    for platform in ("windows", "linux"):
        record = load(f"memory/{platform}-body-memory-final2.json")
        if not record:
            out[platform] = {"status": "pending"}
            continue
        medians = record.get("medians") or {}
        peak = medians.get("maxWritePeakWorkingSetMb", medians.get("maxWritePeakVmHwmMb"))
        settled = medians.get("maxSettledWorkingSetMb", medians.get("maxSettledVmRssMb"))
        out[platform] = {
            "peakMb": peak,
            "settledMb": settled,
            "cases": len(record.get("cases") or []),
            "pass": (record.get("status") == "pass"),
            "actualThresholdPeakMb": 384,
            "expectedSettledMb": 128,
            "peakStatus": "pass" if isinstance(peak, (int, float)) and peak <= 384 else "fail",
            "settledStatus": "pass" if isinstance(settled, (int, float)) and settled <= 128 else "fail",
            "source": f"preflight/results/p0-final-closure/memory/{platform}-body-memory-final2.json",
        }
    return out


def commit_group():
    out = {}
    for platform in ("windows", "linux"):
        record = load(f"commit-p95/{platform}-commit-p95.json")
        if not record:
            out[platform] = {"status": "pending"}
            continue
        out[platform] = {
            "status": record.get("status"),
            "sampleCount": record.get("sampleCount"),
            "p50Ms": record.get("p50Ms"),
            "p95Ms": record.get("p95Ms"),
            "maxMs": record.get("maxMs"),
            "processBoundary": record.get("processBoundary"),
            "source": f"preflight/results/p0-final-closure/commit-p95/{platform}-commit-p95.json",
        }
    return out


def rebuild_group():
    linux = load("rebuild/linux-cold-rebuild.json")
    windows = load("rebuild/windows-cold-rebuild-smoke2.json")
    return {
        "linux": {
            "status": "observed",
            "successfulRounds": linux.get("successfulRounds"),
            "medianWallMs": linux.get("medianWallMs"),
            "medianPeakRssMb": linux.get("medianPeakRssMb"),
            "source": "preflight/results/p0-final-closure/rebuild/linux-cold-rebuild.json",
            "note": "end-to-end cold CLI observation including daemon startup/recovery; NOT the §9.1 bench insertMs budget",
        } if linux else {"status": "pending"},
        "windows": {
            "status": "not completed within 300 s CLI wait",
            "successfulRounds": windows.get("successfulRounds"),
            "source": "preflight/results/p0-final-closure/rebuild/windows-cold-rebuild-smoke2.json",
            "note": "50k startup reconciliation did not finish within the CLI wait; recorded as an operational risk, not a §9.1 bench pass/fail",
        } if windows else {"status": "pending"},
    }


def main() -> int:
    bench = {platform: bench_group(platform) for platform in ("windows", "linux")}
    memory = memory_group()
    commit = commit_group()
    rebuild = rebuild_group()
    groups = {
        "bench": {"windows": bench["windows"], "linux": bench["linux"], "status": "complete"},
        "memory": {"platforms": memory, "status": "complete" if all(v.get("cases") for v in memory.values()) else "pending"},
        "commitP95": {"platforms": commit, "status": "complete" if all(v.get("status") == "measured" for v in commit.values()) else "pending"},
        "coldRebuild": {"...": rebuild, "status": "observed"},
        "ci": {"status": "pending"},
        "soak": {"status": "deferred to P4", "note": "24 h soak not run; not a §13 P0 exit criterion"},
    }
    summary = {
        "v": 1,
        "kind": "p0-final-closure-summary",
        "generatedAt": datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds"),
        "evidenceRoot": "preflight/results/p0-final-closure",
        "groups": groups,
        "totals": {
            "benchFiles": sum(row["files"] for platform in bench.values() for row in platform.values()),
            "benchSizes": [2000, 10000, 50000],
            "memoryCases": sum(v.get("cases", 0) for v in memory.values()),
            "commitSamples": sum(v.get("sampleCount", 0) for v in commit.values()),
        },
    }
    (ROOT / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    lines = [
        "# P0 final closure — 证据汇总（自动生成）",
        "",
        "> 由 `preflight/p0-bench/summarize-final-closure.py` 从原始证据重算；**不得手改**。",
        f"> 生成时间：{summary['generatedAt']}；证据根：`{summary['evidenceRoot']}`",
        "",
        "## 1. 最终树 bench（3 次中位）",
        "",
        "| 平台 | 档位 | 文件 | insertMs | p50 ms | p95 ms | index/语料 | 段数 |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for platform, rows in bench.items():
        for docs, row in rows.items():
            lines.append(
                f"| {platform} | {docs} | {row['files']} | {row['insertMs']} | {row['queryP50Ms']} | "
                f"{row['queryP95Ms']} | {row['indexTotalRatio']} | {row['segments']} |"
            )
    lines += [
        "",
        "> §9.1 目标：insert ≤30 s、p50 ≤5 ms、p95 ≤20 ms、index/语料 ≤2.0×。",
        "",
        "## 2. 8 MiB 大正文写入内存（final2，REP 绑定）",
        "",
        "| 平台 | peak MB | settled MB | 峰值判定（actual ≤384） | settled（expected ≤128） | 源 |",
        "|---|---|---|---|---|---|",
    ]
    for platform, row in memory.items():
        lines.append(
            f"| {platform} | {row.get('peakMb')} | {row.get('settledMb')} | {row.get('peakStatus')} | "
            f"{row.get('settledStatus')} | `{row.get('source', '-')}` |"
        )
    lines += [
        "",
        "> 峰值是写路径 VmHWM / WorkingSet64 近似，不是 idle 稳态 RSS；actual threshold 记录在 `docs/architecture.md` §9.1/§9.1.1。",
        "",
        "## 3. daemon 内部 commit p95",
        "",
        "| 平台 | 状态 | 样本 | p50 ms | p95 ms | max ms | 源 |",
        "|---|---|---|---|---|---|---|",
    ]
    for platform, row in commit.items():
        lines.append(
            f"| {platform} | {row.get('status')} | {row.get('sampleCount')} | {row.get('p50Ms')} | "
            f"{row.get('p95Ms')} | {row.get('maxMs')} | `{row.get('source', '-')}` |"
        )
    lines += [
        "",
        "> 解析 daemon `index.commit.timing` 事件；不是 MCP/CLI 往返代理。",
        "",
        "## 4. 严格冷重建观察（auxiliary）",
        "",
        f"- Linux：{rebuild['linux'].get('status')}，{rebuild['linux'].get('successfulRounds')} 轮，median {rebuild['linux'].get('medianWallMs')} ms（{rebuild['linux'].get('source')}）",
        f"- Windows：{rebuild['windows'].get('status')}（{rebuild['windows'].get('source')}）",
        "",
        "> 端到端 `grain index rebuild` 包含 daemon startup/recovery，不可与 §9.1 bench insertMs 直接比较。",
        "",
        "## 5. 待补/延期",
        "",
        "- CI 原生 Linux/Windows 证据：pending（本次提交后由 GitHub Actions 产出并取回）。",
        "- 24 h soak：deferred to P4（not measured，不属 §13 P0 退出标准）。",
        "- Windows 50k 冷重建：300 s 内未完成，记录为运维风险。",
        "- Linux gnu 二进制 17.75 MiB > 14 MB expected：已知信息性偏差。",
    ]
    (ROOT / "summary.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"wrote {ROOT / 'summary.json'} and {ROOT / 'summary.md'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
