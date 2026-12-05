#!/usr/bin/env bash
# Deterministic 50k-note synthetic corpus generator (Linux/WSL wrapper).
#
# The generator itself is preflight/p0-bench/gen-50k.py (single cross-platform
# source, Python 3 stdlib only; WSL Ubuntu-22.04 has python3). This wrapper exists
# because the P0 bench spec asks for gen-50k.sh on Linux/WSL.
#
# Writes notes/<project>/<year>/<month>/note-<index>.md, ~600 B each, on the local
# (ext4) filesystem: frontmatter (title/project/tags/created/updated/keywords)
# plus a CJK+ASCII body (same shape as `grain bench`'s deterministic corpus).
#
# Usage: bash gen-50k.sh <data-dir> [docs] [seed]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DATA_DIR="${1:?usage: gen-50k.sh <data-dir> [docs] [seed]}"
DOCS="${2:-50000}"
SEED="${3:-20261205}"

python3 "$SCRIPT_DIR/gen-50k.py" "$DATA_DIR" "$DOCS" "$SEED"
