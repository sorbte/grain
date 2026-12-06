#!/usr/bin/env bash
# P0 final closure — strict cold rebuild harness (Linux/WSL2 wrapper).
#
# Thin wrapper around measure-cold-rebuild-linux.py so the Linux entry point
# matches the Windows `.ps1` name. See the Python script for the protocol:
# independent temp copy -> remove `.grain/index` -> cold `grain index rebuild
# --accept-external` -> wall + child max RSS -> median of >=3 rounds.
#
# Usage:
#   bash preflight/p0-bench/measure-cold-rebuild.sh \
#        --exe /root/grain/target/release/grain \
#        --source-data-dir /root/grain-data-50k \
#        --work-dir /root/p0-final-closure/cold-rebuild \
#        --out preflight/results/p0-final-closure/rebuild/linux-cold-rebuild.json
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "$SCRIPT_DIR/measure-cold-rebuild-linux.py" "$@"
