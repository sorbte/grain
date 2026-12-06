#!/usr/bin/env python3
"""P0 final closure — strict cold rebuild harness (Linux/WSL2, ext4 only).

Protocol (§9.1 strict rebuild row): each round copies the prepared 50k data dir
to an independent temporary directory, removes the copied `.grain/index`
generation, then runs a cold `grain index rebuild --accept-external` process.
Wall time and the child process maximum RSS are recorded for >=3 rounds; the
median is reported with all raw samples.

Data safety: the source data directory is only read (copied); the harness never
reads user vault/notes/secrets. The work root must not be /mnt/* (drvfs/9p);
the script refuses non-ext4 work roots like the other P0 harnesses.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import resource
import shutil
import signal
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]


def stop_round_daemon(round_dir: Path) -> int:
    """Kill only daemons whose cmdline points at this round (never self/others)."""
    target = f"--data-dir {round_dir}"
    killed = 0
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == os.getpid():
            continue
        try:
            raw = (entry / "cmdline").read_bytes()
        except OSError:
            continue
        cmdline = raw.replace(b"\0", b" ").decode("utf-8", "replace")
        if target in cmdline and "daemon start" in cmdline:
            try:
                os.kill(pid, signal.SIGKILL)
                killed += 1
            except OSError:
                pass
    return killed


def now_iso() -> str:
    return datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fs_type(path: Path) -> str:
    probe = path
    while not probe.exists():
        probe = probe.parent
    try:
        out = subprocess.run(["df", "-T", str(probe)], capture_output=True, text=True, timeout=30)
        lines = (out.stdout or "").splitlines()
        if len(lines) >= 2:
            parts = lines[1].split()
            if len(parts) >= 2:
                return parts[1]
    except OSError:
        pass
    return "unknown"


def count_notes(root: Path) -> int:
    total = 0
    for _, _, files in os.walk(root):
        total += sum(1 for name in files if name.endswith(".md"))
    return total


def median(values: list[float]):
    if not values:
        return None
    values = sorted(values)
    mid = len(values) // 2
    if len(values) % 2:
        return round(values[mid], 3)
    return round((values[mid - 1] + values[mid]) / 2.0, 3)


def run_round(exe: Path, source: Path, round_dir: Path) -> dict:
    if round_dir.exists():
        shutil.rmtree(round_dir)
    round_dir.mkdir(parents=True)
    copy = subprocess.run(
        ["cp", "-a", str(source) + "/.", str(round_dir)],
        capture_output=True,
        text=True,
        timeout=1800,
    )
    if copy.returncode != 0:
        return {"round": None, "exitCode": copy.returncode, "wallMs": None,
                "peakRssMb": None, "stdoutTail": "", "stderrTail": copy.stderr[-2000:]}
    index_dir = round_dir / ".grain" / "index"
    if index_dir.exists():
        shutil.rmtree(index_dir)
    for name in ("daemon.json", "daemon.lock"):
        stale = round_dir / ".grain" / name
        try:
            stale.unlink()
        except FileNotFoundError:
            pass
    started = time.monotonic()
    proc = subprocess.run(
        [str(exe), "index", "rebuild", "--accept-external", "--data-dir", str(round_dir)],
        capture_output=True,
        text=True,
        timeout=1800,
    )
    wall_ms = round((time.monotonic() - started) * 1000.0, 3)
    # `index rebuild` spawns a foreground daemon; on some paths the CLI exits
    # without stopping it. Kill only daemons whose cmdline points at this round.
    stopped = stop_round_daemon(round_dir)
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    peak_mb = round(usage.ru_maxrss / 1024.0, 2)  # Linux ru_maxrss is KB
    return {
        "exitCode": proc.returncode,
        "wallMs": wall_ms,
        "peakRssMb": peak_mb,
        "stdoutTail": (proc.stdout or "").strip()[-2000:],
        "stderrTail": (proc.stderr or "").strip()[-2000:],
        "indexPath": str(index_dir),
        "stoppedDaemons": stopped,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", default=str(REPO_ROOT / "target/release/grain"))
    parser.add_argument("--source-data-dir", default="/root/grain-data-50k")
    parser.add_argument("--work-dir", default="/root/p0-final-closure/cold-rebuild")
    parser.add_argument("--out", default="preflight/results/p0-final-closure/rebuild/linux-cold-rebuild.json")
    parser.add_argument("--rep", default="wsl2-ubuntu2204-dev-01")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--keep-work-dirs", action="store_true")
    args = parser.parse_args()

    exe = Path(args.exe).resolve()
    source = Path(args.source_data_dir).resolve()
    work = Path(args.work_dir).resolve()
    out = Path(args.out)
    if not out.is_absolute():
        out = (REPO_ROOT / out).resolve()

    if args.rounds < 1:
        print("invalid --rounds (must be >= 1)", file=sys.stderr)
        return 2
    if not exe.is_file():
        print(f"release binary missing: {exe}", file=sys.stderr)
        return 2
    if not (source / "notes").is_dir():
        print(f"prepared 50k data dir missing notes/: {source}", file=sys.stderr)
        return 2
    work_fs = fs_type(work)
    source_fs = fs_type(source)
    if str(work).startswith("/mnt/") or work_fs.startswith(("overlay", "tmpfs")):
        print(f"unsafe work dir {work} (fs={work_fs}); use ext4 under /root", file=sys.stderr)
        return 2

    out.parent.mkdir(parents=True, exist_ok=True)
    (out.parent / "logs").mkdir(parents=True, exist_ok=True)
    run_log = out.parent / "logs" / f"linux-cold-rebuild-{datetime.now():%Y%m%d%H%M%S}.log"

    def log(message: str) -> None:
        line = f"[{datetime.now():%H:%M:%S}] {message}"
        print(line, flush=True)
        with run_log.open("a", encoding="utf-8") as handle:
            handle.write(line + "\n")

    git_head = "unknown"
    try:
        git_head = subprocess.run(
            ["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"],
            capture_output=True, text=True, timeout=15,
        ).stdout.strip() or "unknown"
    except OSError:
        pass

    log(f"provenance: rep={args.rep} exe={exe} sha256={sha256_file(exe)} source={source} "
        f"workFs={work_fs} sourceFs={source_fs} gitHead={git_head}")
    rounds = []
    for index in range(1, args.rounds + 1):
        round_dir = work / f"round{index}"
        log(f"round{index}: copying {source} -> {round_dir}")
        sample = run_round(exe, source, round_dir)
        sample["round"] = index
        rounds.append(sample)
        log(f"round{index}: exit={sample['exitCode']} wallMs={sample['wallMs']} peakRssMb={sample['peakRssMb']}")
        if sample["exitCode"] not in (0, None):
            log(f"round{index}: stderr={sample['stderrTail']}")
        if not args.keep_work_dirs:
            shutil.rmtree(round_dir, ignore_errors=True)

    walls = [r["wallMs"] for r in rounds if r["exitCode"] == 0 and r["wallMs"] is not None]
    peaks = [r["peakRssMb"] for r in rounds if r["exitCode"] == 0 and r["peakRssMb"] is not None]
    record = {
        "v": 1,
        "kind": "cold-rebuild",
        "marker": "strict §9.1 index-rebuild: cold process + independent temp data dir",
        "generatedAt": now_iso(),
        "rep": args.rep,
        "platform": "linux",
        "kernel": platform.release(),
        "isWsl2": "microsoft" in platform.release().lower(),
        "cpuModel": platform.processor() or "unknown",
        "binary": str(exe),
        "binarySha256": sha256_file(exe),
        "gitHead": git_head,
        "sourceDataDir": str(source),
        "workDataDir": str(work),
        "docs": count_notes(source / "notes"),
        "dataDirFs": source_fs,
        "workDirFs": work_fs,
        "rounds": rounds,
        "successfulRounds": len(walls),
        "medianWallMs": median(walls),
        "medianPeakRssMb": median(peaks),
        "budgetRow": "§9.1 索引重建 ≤30 s",
        "processBoundary": "cold grain CLI rebuild process (not daemon, not bench harness)",
        "limitations": [
            "Peak RSS is Linux resource.getrusage(RUSAGE_CHILDREN).ru_maxrss (KB) for the cold child process.",
            "Each round is a fresh `cp -a` copy with .grain/index removed; the source data dir is never modified.",
            "A failed round is kept in `rounds` with its exit code/stderr and excluded from the medians.",
            "The source corpus is a deterministic synthetic 50k corpus; no user data is used.",
        ],
    }
    out.write_text(json.dumps(record, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log(f"wrote {out}")
    print(f"RESULT cold-rebuild linux: rounds={len(walls)}/{args.rounds} "
          f"medianWallMs={record['medianWallMs']} medianPeakRssMb={record['medianPeakRssMb']}")
    return 0 if len(walls) == args.rounds else 1


if __name__ == "__main__":
    raise SystemExit(main())
