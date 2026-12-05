#!/usr/bin/env bash
# Grain preflight: run Linux probes inside WSL2 Ubuntu-22.04.
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
python3 "$DIR/probe_linux.py"
