#!/usr/bin/env python3
"""Aggregate the per-REP daemon baseline JSONs into one startup baseline (task 3.1).

Inputs are the raw, script-generated daemon measurement JSONs produced by
`measure-daemon-windows.ps1` and `measure-daemon-linux.sh` (same protocol, same
50k synthetic corpus). This script only re-reads their `rounds[].startup`
sections and `medians`; it never invents or edits a measured number.

Output: `preflight/results/p0-residual-hardening/startup/baseline.json`
(plus a per-phase summary used by `startup/profile.md`).

Usage:
  python preflight/p0-bench/extract-startup-baseline.py \
      --windows preflight/results/p0-residual-hardening/rss/windows-daemon-baseline.json \
      --linux   preflight/results/p0-residual-hardening/rss/linux-daemon-baseline.json \
      --out     preflight/results/p0-residual-hardening/startup/baseline.json
"""

from __future__ import annotations

import argparse
import json
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
EVIDENCE_ROOT = REPO_ROOT / "preflight" / "results" / "p0-residual-hardening"
EXPECTED_STARTUP_MS = 300.0

PHASE_ORDER = [
    "resolve",
    "settings",
    "lock",
    "token",
    "engine",
    "recovery",
    "listen",
    "daemon_json",
    "ready",
]


def rel(path: Path) -> str:
    try:
        return path.resolve().relative_to(REPO_ROOT).as_posix()
    except ValueError:
        return str(path)


def load(path: Path) -> dict:
    with path.open("r", encoding="utf-8") as handle:
        return json.load(handle)


def summarize_startup(report: dict) -> dict:
    rounds = report.get("rounds") or []
    if not rounds:
        raise SystemExit(f"no rounds in {report.get('_path')}")

    internal_samples = []
    external_samples = []
    per_round = []
    phase_cumulative: dict[str, list[float]] = {name: [] for name in PHASE_ORDER}
    for entry in rounds:
        startup = entry.get("startup") or {}
        internal = startup.get("internalStartupMs")
        external = startup.get("externalStartupMs")
        if not isinstance(internal, (int, float)):
            raise SystemExit(f"round {entry.get('round')}: internalStartupMs missing")
        internal_samples.append(float(internal))
        if isinstance(external, (int, float)):
            external_samples.append(float(external))
        phases = startup.get("internalPhases") or []
        cumulative = {}
        previous = 0.0
        deltas = {}
        for phase in phases:
            name = phase.get("name")
            ms = float(phase.get("ms"))
            if name not in phase_cumulative:
                continue
            if ms < previous:
                raise SystemExit(
                    f"round {entry.get('round')}: phase {name} not cumulative ({ms} < {previous})"
                )
            deltas[name] = round(ms - previous, 3)
            phase_cumulative[name].append(ms)
            cumulative[name] = ms
            previous = ms
        per_round.append(
            {
                "round": entry.get("round"),
                "internalStartupMs": float(internal),
                "externalStartupMs": float(external) if isinstance(external, (int, float)) else None,
                "phaseDurationsMs": deltas,
                "phaseCumulativeMs": cumulative,
            }
        )

    def median(values):
        return round(statistics.median(values), 3) if values else None

    env = report.get("environment") or {}
    provenance = report.get("provenance") or {}
    binary_sha = env.get("binarySha256") or provenance.get("binarySha256")
    startup_measurement = report.get("startupMeasurement") or {}
    method = report.get("measurementMethod") or {}
    if startup_measurement:
        sampling_protocol = (
            f"budgetBasis={startup_measurement.get('budgetBasis')}; "
            f"internal event: {startup_measurement.get('internalEvent')}; "
            f"external auxiliary={startup_measurement.get('externalAuxiliary')}; "
            f"comparedWithBudget={startup_measurement.get('comparedWithBudget')}"
        )
    else:
        sampling_protocol = method.get("startupInternal") or method.get("samplingProtocol")
    median_ms = median(internal_samples)
    return {
        "rep": env.get("repId") or provenance.get("repId"),
        "platform": report.get("platform"),
        "os": env.get("os"),
        "osBuild": env.get("osBuild"),
        "arch": env.get("arch"),
        "cpu": env.get("cpu"),
        "logicalCpus": env.get("logicalCpus"),
        "ramMb": env.get("ramMb"),
        "dataDirFs": env.get("dataDirFs"),
        "binary": env.get("binary") or provenance.get("binary"),
        "binarySha256": binary_sha,
        "samplingProtocol": sampling_protocol,
        "internalStartupMs": {
            "samples": [round(value, 3) for value in internal_samples],
            "median": median_ms,
            "min": round(min(internal_samples), 3),
            "max": round(max(internal_samples), 3),
            "stdev": round(statistics.stdev(internal_samples), 3)
            if len(internal_samples) > 1
            else 0.0,
        },
        "externalStartupMs": {
            "samples": [round(value, 3) for value in external_samples],
            "median": median(external_samples),
            "note": "AUXILIARY only (CLI parent clock around `daemon start`); never compared with the startup budget",
        },
        "phaseCumulativeMedianMs": {
            name: median(values) for name, values in phase_cumulative.items() if values
        },
        "phaseDurationMedianMs": {
            name: median(
                [entry["phaseDurationsMs"][name] for entry in per_round if name in entry["phaseDurationsMs"]]
            )
            for name in PHASE_ORDER
            if any(name in entry["phaseDurationsMs"] for entry in per_round)
        },
        "budgetComparison": {
            "expectedThresholdMs": EXPECTED_STARTUP_MS,
            "measuredMedianInternalMs": median_ms,
            "status": "pass" if median_ms is not None and median_ms <= EXPECTED_STARTUP_MS else "fail",
            "note": "§9.1 50k warm-start budget is compared against the daemon-INTERNAL startup.timing median only",
        },
        "perRound": per_round,
        "sourceEvidence": rel(Path(report["_path"])),
        "statusOfRun": report.get("status"),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--windows",
        type=Path,
        default=EVIDENCE_ROOT / "rss" / "windows-daemon-baseline.json",
    )
    parser.add_argument(
        "--linux",
        type=Path,
        default=EVIDENCE_ROOT / "rss" / "linux-daemon-baseline.json",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=EVIDENCE_ROOT / "startup" / "baseline.json",
    )
    args = parser.parse_args()

    platforms = []
    for label, path in (("windows", args.windows), ("linux", args.linux)):
        if not path.is_file():
            raise SystemExit(f"missing {label} baseline evidence: {path}")
        report = load(path)
        report["_path"] = str(path)
        try:
            summary = summarize_startup(report)
        except SystemExit as error:
            raise SystemExit(f"{label}: {error}") from error
        summary["inputKind"] = label
        platforms.append(summary)

    payload = {
        "schema": "grain/residual-startup-baseline/1",
        "generatedAt": datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds"),
        "generator": "preflight/p0-bench/extract-startup-baseline.py",
        "change": "p0-residual-hardening",
        "task": "3.1",
        "corpus": {
            "kind": "synthetic",
            "docs": 50000,
            "generator": "preflight/p0-bench/gen-50k.ps1 + gen-50k.sh (deterministic, seed 20261205)",
        },
        "measurementProtocol": (
            "real foreground `grain daemon start --foreground` on a prebuilt 50k data dir; "
            "per round: clear daemon.log*, start the daemon, read the last structured "
            "`startup.timing` INFO event (daemon monotonic clock, cumulative phases[]), then "
            "record the CLI parent clock separately as auxiliary. 5 rounds per platform; median "
            "of the internal samples is compared with the §9.1 expected threshold (300 ms)."
        ),
        "expectedThresholdMs": EXPECTED_STARTUP_MS,
        "actualThreshold": None,
        "baselineKind": "pre-optimization",
        "note": (
            "Baseline BEFORE startup optimization (tasks 3.3/3.4). Cold first-round samples are "
            "kept in `internalStartupMs.samples` and can be outliers; the median is the §9.1 "
            "comparison basis. This file is generated from the raw daemon measurement JSONs; "
            "numbers are never hand-written."
        ),
        "platforms": platforms,
    }

    out: Path = args.out
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {rel(out)}")
    for platform in platforms:
        comparison = platform["budgetComparison"]
        print(
            "  {rep}: internal median={median} ms samples={samples} status={status}".format(
                rep=platform["rep"],
                median=comparison["measuredMedianInternalMs"],
                samples=platform["internalStartupMs"]["samples"],
                status=comparison["status"],
            )
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
