#!/usr/bin/env bash
# Build + run the design-schema (docs/architecture.md §5.6) Tantivy benchmark inside WSL2.
#
#   bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh          # 2k + 10k + 50k
#   bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh test     # cargo test only
#
# Sources live on /mnt/e (Windows workspace); cargo target and the Tantivy index live on
# the WSL ext4 filesystem (/tmp) so measurements are not distorted by the 9p mount.
#
# Each doc count is measured with 3 independent processes (fresh address space, so RSS is not
# polluted by a previous rep's retained memory); merge_reps.py keeps the median rep by buildMs
# (docs/feasibility-report.md §7 #1: "3 次取中位").
set -euo pipefail

# `bash script.sh` is not a login shell: load the rustup env explicitly.
if [ -f "$HOME/.cargo/env" ]; then
  . "$HOME/.cargo/env"
fi

BENCH_DIR=/mnt/e/M/Rust/grain/preflight/bench
RESULTS_DIR=/mnt/e/M/Rust/grain/preflight/results
export CARGO_TARGET_DIR=/tmp/grain-bench-target
BIN="$CARGO_TARGET_DIR/release/grain-schema-bench"
REPS="${REPS:-3}"

cd "$BENCH_DIR"
mkdir -p "$RESULTS_DIR"

echo "== cargo build --release =="
cargo build --release

if [ "${1:-}" = "test" ]; then
  echo "== cargo test --release =="
  cargo test --release
  exit 0
fi

run_one() {
  local docs="$1" out="$2"
  echo
  echo "== docs=$docs -> $out (reps=$REPS, separate processes) =="
  local rep_files=()
  for r in $(seq 0 $((REPS - 1))); do
    local tmp="/tmp/grain-bench-rep-${docs}-${r}.json"
    echo "-- process rep $((r + 1))/$REPS --"
    "$BIN" --docs "$docs" --out "$tmp" --seed 20261205 --reps 1
    rep_files+=("$tmp")
  done
  python3 scripts/merge_reps.py "$RESULTS_DIR/$out" "${rep_files[@]}"
}

run_one 2000  schema-bench-2k.json
run_one 10000 schema-bench-10k.json
run_one 50000 schema-bench-50k.json

echo
echo "== results =="
ls -l "$RESULTS_DIR"/schema-bench-*.json
