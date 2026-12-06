#!/usr/bin/env bash
# Linux (WSL2/ext4) local gate evidence for `p1-secrets-agent`.
#
# IMPORTANT: this is WSL2, not native Linux (see docs/dual-platform-report.md);
# results are recorded as WSL2 evidence only. The checkout lives on /mnt/e
# (drvfs) in this environment, so build artifacts/temp data go to ext4
# (`CARGO_TARGET_DIR=/tmp/...`, TMPDIR=/tmp). One pre-existing grain-core layout
# test intentionally rejects a relative data dir under /mnt/* (drvfs); it is the
# documented ext4-only constraint, recorded honestly in the acceptance report.
#
# Usage: bash preflight/results/p1-secrets-agent/run-linux-gates.sh
set -u
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/grain-linux-target}"
export TMPDIR="${TMPDIR:-/tmp}"
export TEMP="$TMPDIR"
echo "=== uname / filesystem ==="
uname -a
df -T /tmp | tail -1
echo "=== rustc / cargo ==="
rustc --version
cargo --version
echo "=== cargo fmt --all --check ==="
cargo fmt --all --check
echo "FMT_EXIT=$?"
echo "=== cargo test -p grain-core --lib secrets ==="
cargo test -p grain-core --lib secrets 2>&1 | grep -E 'test result|error' | tail -3
echo "=== cargo test -p grain-cli ==="
cargo test -p grain-cli 2>&1 | grep -E 'test result|error' | tail -5
echo "=== cargo test -p grain-server --lib mcp::tests ==="
cargo test -p grain-server --lib mcp::tests 2>&1 | grep -E 'test result|error' | tail -3
echo "=== cargo test -p grain-core (full; environment note) ==="
cargo test -p grain-core 2>&1 | grep -E 'test result|FAILED|failures:' | tail -6
echo "DONE"
