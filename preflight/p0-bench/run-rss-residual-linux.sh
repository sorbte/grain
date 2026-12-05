#!/usr/bin/env bash
# P0 residual hardening task 6.1 — one-command re-collection of Linux
# RSS/CLI-hot/startup evidence on the final binary, written to
# `preflight/results/p0-residual-hardening/rss/`.
#
# This is a thin wrapper around the committed harness
# `preflight/p0-bench/measure-daemon-linux.sh` (task 2.3): it pins the default
# REP paths / output path and forwards extra arguments. Run it inside WSL2 or a
# native Linux ext4 host (never with a `/mnt/*` data directory).
#
# Defaults:
#   data dir  /root/grain-residual-50k        (ext4, temp; generated/rebuilt on first run)
#   binary    /root/grain/target/release/grain
#   output    <repo>/preflight/results/p0-residual-hardening/rss/linux-daemon.json
#   reps      3     docs 50000     cli-runs 20     mcp-samples 5
#
# Environment overrides:
#   GRAIN_EXE, GRAIN_DATA_DIR, GRAIN_OUT, GRAIN_REPS, GRAIN_DOCS, GRAIN_SKIP_REBUILD=1
#
# Usage:
#   bash preflight/p0-bench/run-rss-residual-linux.sh
#   GRAIN_REPS=5 bash preflight/p0-bench/run-rss-residual-linux.sh --mcp-samples 0
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

EXE="${GRAIN_EXE:-/root/grain/target/release/grain}"
DATA_DIR="${GRAIN_DATA_DIR:-/root/grain-residual-50k}"
OUT="${GRAIN_OUT:-$REPO_ROOT/preflight/results/p0-residual-hardening/rss/linux-daemon.json}"
REPS="${GRAIN_REPS:-3}"
DOCS="${GRAIN_DOCS:-50000}"

EXTRA=()
if [ "${GRAIN_SKIP_REBUILD:-0}" = "1" ]; then
  EXTRA+=(--skip-rebuild)
fi

echo "recollect Linux RSS/CLI/startup evidence (task 6.1)"
echo "  harness: preflight/p0-bench/measure-daemon-linux.sh"
echo "  data dir: $DATA_DIR (must be ext4; /mnt/* is refused)"
echo "  binary:   $EXE"
echo "  output:   $OUT"
echo "  reps=$REPS docs=$DOCS"

mkdir -p "$(dirname "$OUT")" 2>/dev/null || true
exec bash "$SCRIPT_DIR/measure-daemon-linux.sh" \
  --data-dir "$DATA_DIR" \
  --exe "$EXE" \
  --out "$OUT" \
  --reps "$REPS" \
  --docs "$DOCS" \
  "${EXTRA[@]}" \
  "$@"
