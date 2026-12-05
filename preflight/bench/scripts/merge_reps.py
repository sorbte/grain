#!/usr/bin/env python3
"""Merge 3 single-rep benchmark JSONs into one official result file.

Each rep is produced by a **separate process** (`grain-schema-bench --reps 1`), so RSS samples
are not inflated by allocator retention from earlier reps. The official file keeps the median
rep (by buildMs, per docs/feasibility-report.md §7 #1 "3 次取中位") at the top level and archives all
three reps under "reps".

usage: merge_reps.py <out.json> <rep0.json> <rep1.json> <rep2.json> ...
"""
import json
import sys


def main() -> int:
    out_path = sys.argv[1]
    rep_paths = sys.argv[2:]
    if len(rep_paths) < 1:
        print("need at least one rep json", file=sys.stderr)
        return 1

    runs = []
    for idx, path in enumerate(rep_paths):
        with open(path, encoding="utf-8") as f:
            doc = json.load(f)
        runs.append((idx, doc))

    order = sorted(runs, key=lambda item: item[1]["buildMs"])
    median_idx, base = order[len(order) // 2]

    reps = []
    for idx, doc in runs:
        rep = dict(doc["reps"][0])
        rep["run"] = idx
        rep["sourceFile"] = rep_paths[idx]
        reps.append(rep)

    merged = dict(base)
    merged["repsCount"] = len(runs)
    merged["reps"] = reps
    merged["medianRep"] = {
        "run": median_idx,
        "index": len(order) // 2,
        "selectedBy": "median buildMs across reps; each rep ran in its own process "
        "(docs/feasibility-report.md §7 #1: 3 runs, median)",
    }
    merged["processIsolation"] = (
        "each rep ran in a separate process (fresh address space); RSS samples are therefore "
        "not inflated by allocator retention from earlier reps"
    )
    merged["wallMsTotal"] = round(sum(doc.get("wallMs", 0.0) for _, doc in runs), 2)

    with open(out_path, "w", encoding="utf-8") as f:
        json.dump(merged, f, ensure_ascii=False, indent=2)
        f.write("\n")

    print(
        "merged {} reps -> {} | median run={} buildMs={:.1f} indexBytesPerCorpusByte={:.4f} "
        "segments={} docs={}".format(
            len(runs),
            out_path,
            median_idx,
            base["buildMs"],
            base["indexBytesPerCorpusByte"],
            base["segments"],
            base["docs"],
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
