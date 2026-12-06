#!/usr/bin/env python3
"""P0.1 diagnosis: measure `startup_reconcile` cost from a real daemon log.

The daemon emits one `startup.timing` event at `/health.ready` and one
`启动对账完成` line when startup reconciliation finishes. This parser derives the
ready→reconcile-complete duration and the checked/restored/unregistered counts.
It is diagnostic evidence: it does not change any §9.1 budget and does not claim
that reconciliation is part of the ready budget.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TS_RE = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)")
RECONCILE_RE = re.compile(
    r"启动对账完成 indexReady=(\w+) checked=(\d+) restored=(\d+) unregistered=(\d+)"
)


def parse_ts(line: str):
    match = TS_RE.match(line)
    if not match:
        return None
    value = match.group(1)
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--rep", default="win11-dev-01")
    parser.add_argument("--binary", default=str(REPO_ROOT / "target/release/grain.exe"))
    parser.add_argument("--notes-count", type=int, default=None)
    parser.add_argument("--source-run", default="measure-daemon-windows.ps1 (50k)")
    args = parser.parse_args()

    log_path = Path(args.log)
    if not log_path.is_file():
        raise SystemExit(f"daemon log missing: {log_path}")
    lines = log_path.read_text(encoding="utf-8", errors="replace").splitlines()

    startup_line = None
    startup = None
    reconcile_line = None
    reconcile = None
    for line in lines:
        if "startup.timing " in line:
            try:
                payload = line.split("startup.timing ", 1)[1]
                startup = json.loads(payload)
                startup_line = line
            except (ValueError, IndexError):
                pass
        match = RECONCILE_RE.search(line)
        if match:
            reconcile = {
                "indexReady": match.group(1) == "true",
                "checked": int(match.group(2)),
                "restored": int(match.group(3)),
                "unregistered": int(match.group(4)),
            }
            reconcile_line = line

    if startup is None or startup_line is None:
        raise SystemExit("startup.timing event not found")
    if reconcile is None or reconcile_line is None:
        raise SystemExit("startup reconcile completion line not found")

    ready_at = parse_ts(startup_line)
    reconcile_at = parse_ts(reconcile_line)
    reconcile_ms = None
    if ready_at and reconcile_at:
        reconcile_ms = round((reconcile_at - ready_at).total_seconds() * 1000.0, 3)

    binary = Path(args.binary)
    sha = None
    if binary.is_file():
        digest = hashlib.sha256()
        with binary.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
        sha = digest.hexdigest()
    git_head = "unknown"
    try:
        git_head = subprocess.run(
            ["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"],
            capture_output=True, text=True, timeout=15,
        ).stdout.strip() or "unknown"
    except OSError:
        pass

    record = {
        "v": 1,
        "kind": "startup-reconcile-diagnosis",
        "generatedAt": datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds"),
        "rep": args.rep,
        "platform": "windows",
        "sourceRun": args.source_run,
        "sourceLog": str(log_path),
        "sourceLogMtime": datetime.fromtimestamp(log_path.stat().st_mtime, timezone.utc)
        .astimezone()
        .isoformat(timespec="seconds"),
        "binary": str(binary),
        "binarySha256": sha,
        "gitHeadAtAnalysis": git_head,
        "notesCount": args.notes_count,
        "ready": {
            "internalStartupMs": startup.get("startupMs"),
            "phases": startup.get("phases") or [],
        },
        "reconcile": {
            "completed": True,
            **reconcile,
            "durationMsFromReady": reconcile_ms,
            "perFileMs": round(reconcile_ms / reconcile["checked"], 3)
            if reconcile_ms and reconcile["checked"]
            else None,
        },
        "conclusion": (
            "startup_reconcile reads and SHA-256 hashes every managed file; on this "
            "Windows REP 50k notes took hundreds of seconds. /health.ready (internal "
            "startup) is emitted before reconciliation, so the §9.1 startup budget is "
            "not violated; however write readiness is delayed until reconciliation "
            "completes. This is a P0.1 scalability/operability finding, not a P1 "
            "vault/audit regression: opening vault metadata is O(1) and does not add "
            "per-note work."
        ),
        "budgetNote": (
            "NOT a §9.1 startup-budget measurement. The ready budget excludes startup "
            "reconciliation; this evidence only records the ready→reconcile-complete gap."
        ),
    }
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(record, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(
        f"wrote {out_path}: ready={record['ready']['internalStartupMs']} ms "
        f"reconcile={reconcile_ms} ms checked={reconcile['checked']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
