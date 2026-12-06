#!/usr/bin/env python3
"""P0 final closure — parse daemon-internal `index.commit.timing` events (Linux).

The daemon emits `index.commit.timing {"commitMs":<f64>,"docs":<int>}` after a
successful Tantivy commit + reader reload. This parser turns the raw daemon.log
into the commit-p95 evidence; it never invents a sample and reports
`insufficient samples` instead of a p95 when there are too few valid events.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import statistics
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
MARKER = "index.commit.timing "


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def percentile(values: list[float], p: float):
    if not values:
        return None
    ordered = sorted(values)
    rank = int((len(ordered) - 1) * p)
    return round(ordered[rank], 6)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", required=True)
    parser.add_argument("--binary", default=str(REPO_ROOT / "target/release/grain"))
    parser.add_argument("--out", required=True)
    parser.add_argument("--rep", default="wsl2-ubuntu2204-dev-01")
    parser.add_argument("--minimum-samples", type=int, default=20)
    args = parser.parse_args()

    log_path = Path(args.log).resolve()
    binary = Path(args.binary).resolve()
    out_path = Path(args.out)
    if not out_path.is_absolute():
        out_path = (REPO_ROOT / out_path).resolve()
    if not log_path.is_file():
        raise SystemExit(f"daemon log missing: {log_path}")
    if not binary.is_file():
        raise SystemExit(f"binary missing: {binary}")

    events: list[dict] = []
    bad_lines = 0
    for line in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        index = line.find(MARKER)
        if index < 0:
            continue
        payload = line[index + len(MARKER):].strip()
        try:
            value = json.loads(payload)
            commit_ms = float(value["commitMs"])
            docs = int(value["docs"])
            if commit_ms < 0:
                raise ValueError("negative commitMs")
            events.append({"commitMs": commit_ms, "docs": docs})
        except (ValueError, KeyError, TypeError, json.JSONDecodeError):
            bad_lines += 1
    samples = sorted(event["commitMs"] for event in events)
    status = "measured" if len(samples) >= args.minimum_samples and bad_lines == 0 else "insufficient samples"
    record = {
        "v": 1,
        "kind": "commit-p95",
        "generatedAt": datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds"),
        "rep": args.rep,
        "platform": "linux",
        "binary": str(binary),
        "binarySha256": sha256_file(binary),
        "sourceLog": str(log_path),
        "event": "index.commit.timing",
        "processBoundary": "daemon-internal Tantivy commit + reader reload (not an MCP/CLI client round-trip)",
        "status": status,
        "sampleCount": len(samples),
        "parseErrors": bad_lines,
        "minimumSamples": args.minimum_samples,
        "samplesMs": samples,
        "minMs": round(samples[0], 6) if samples else None,
        "p50Ms": percentile(samples, 0.50),
        "p95Ms": percentile(samples, 0.95),
        "maxMs": round(samples[-1], 6) if samples else None,
        "meanMs": round(statistics.fmean(samples), 6) if samples else None,
        "docsPerEvent": [event["docs"] for event in events],
        "budget": "none in §9.1; the search-index spec requires the internal measurement, not a client proxy",
        "limitations": [
            "Samples come from the daemon's structured log line; a malformed line is counted in parseErrors and makes status 'insufficient samples'.",
            "The measurement harness clears daemon.log before each round; only the current round's events are parsed.",
            "The event contains commitMs and docs only: no paths, body text or tokens are logged.",
        ],
    }
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(record, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"RESULT commit-p95 linux: status={status} samples={len(samples)} "
          f"p50={record['p50Ms']} ms p95={record['p95Ms']} ms")
    return 0 if status == "measured" else 1


if __name__ == "__main__":
    raise SystemExit(main())
