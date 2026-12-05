#!/usr/bin/env bash
# Run `grain bench` on Linux/WSL (ext4): docs = 2000/10000/50000 x 3 reps, release binary.
#
# Each rep is a separate process. TMPDIR is forced onto ext4 (/root/...) so the
# benchmark's temporary data directory is never on /mnt/* (drvfs).
# Raw per-rep JSON is copied back to /mnt/e/M/Rust/grain/preflight/results/p0/bench/
# as linux-<docs>-rep<k>.json plus a console log under logs/.
#
# Usage: bash preflight/p0-bench/run-bench-linux.sh [/root/grain-bench]
set -euo pipefail

REPO_LINUX="${1:-/root/grain-bench}"
REPO_WIN="/mnt/e/M/Rust/grain"
OUT_WIN="$REPO_WIN/preflight/results/p0/bench"
OUT_LINUX="/root/grain-bench-results"
TMP_ROOT="/root/grain-bench-tmp"
export PATH="/root/.cargo/bin:$PATH"

mkdir -p "$OUT_LINUX" "$OUT_WIN" "$OUT_WIN/logs" "$TMP_ROOT"
export TMPDIR="$TMP_ROOT"

EXE="$REPO_LINUX/target/release/grain"
if [ ! -x "$EXE" ]; then
  echo "release binary missing: $EXE (run cargo build -p grain --release in $REPO_LINUX)" >&2
  exit 1
fi

python3 - "$EXE" "$REPO_LINUX" <<'PY' | tee "$OUT_LINUX/linux-env.json"
import json, os, subprocess, sys, platform
exe, repo = sys.argv[1], sys.argv[2]
st = os.stat(exe)
def run(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, text=True).stdout.strip().splitlines()[0]
    except Exception as e:
        return f"unknown ({e})"
cpu = "unknown"
try:
    for line in open("/proc/cpuinfo"):
        if line.startswith("model name"):
            cpu = line.split(":", 1)[1].strip(); break
except OSError:
    pass
print(json.dumps({
    "platform": "linux-wsl2",
    "binary": exe,
    "binaryBytes": st.st_size,
    "binaryMtime": st.st_mtime_ns,
    "rustc": run(["rustc", "--version"]),
    "cargo": run(["cargo", "--version"]),
    "cpu": cpu,
    "logicalCpus": os.cpu_count(),
    "kernel": platform.release(),
    "filesystem": "ext4 (TMPDIR=$TMPDIR, repo/data on /root)",
    "startedAt": __import__("datetime").datetime.now().astimezone().isoformat(),
    "notes": "release profile; separate process per rep; synthetic deterministic corpus; TMPDIR forced to ext4 (never /mnt/*)"
}, ensure_ascii=False, indent=2))
PY

rows_file="$OUT_LINUX/linux-runs.tsv"
: > "$rows_file"
for n in 2000 10000 50000; do
  for rep in 1 2 3; do
    json="$OUT_LINUX/linux-${n}-rep${rep}.json"
    log="$OUT_WIN/logs/linux-${n}-rep${rep}.log"
    start=$(date +%s%N)
    "$EXE" bench --docs "$n" --out "$json" --json > "$log" 2>&1
    end=$(date +%s%N)
    wall=$(python3 -c "print(round(($end-$start)/1e9,2))")
    python3 - "$json" "$n" "$rep" "$wall" "$rows_file" <<'PY'
import json, sys
path, docs, rep, wall, rows_file = sys.argv[1:6]
r = json.load(open(path))
row = "\t".join(str(x) for x in [
    docs, rep, wall, r["insertMs"], r["queryP50Ms"], r["queryP95Ms"],
    r["corpusBytes"], r["indexBytes"], r["sidecarBytes"], r["indexTotalBytes"],
    r["indexTotalRatio"], r["segments"], r["rssMb"], r["objectBytes"],
])
with open(rows_file, "a") as f:
    f.write(row + "\n")
print(f"linux docs={docs} rep={rep}: insert={r['insertMs']}ms p50={r['queryP50Ms']}ms "
      f"p95={r['queryP95Ms']}ms ratio={r['indexTotalRatio']} rss={r['rssMb']}MB wall={wall}s")
PY
    cp "$json" "$OUT_WIN/linux-${n}-rep${rep}.json"
  done
done

cp "$rows_file" "$OUT_WIN/linux-runs.tsv"
echo "done: 9 runs"
