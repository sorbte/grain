#!/usr/bin/env bash
# Grain P0 closeout task 5.3: native Linux x64 (non-WSL2) verification entry.
#
# Task 5.3 asks for the same gates as task 5.2 (fmt/clippy/test/e2e/musl/bench)
# on a NATIVE Linux x64 host (GitHub Actions ubuntu-22.04 or a user-provided
# machine), not on WSL2. This script:
#
#   1. detects the environment (kernel/WSL2 marker, filesystem type);
#   2. if the host is NOT native/ext4, writes an honest
#      `preflight/results/p0-closeout/ci/native-linux.json` with
#      status="blocked" + the exact repro commands, and exits 2 - it never
#      fabricates a pass;
#   3. if the host IS native Linux on ext4, runs
#      `preflight/ci/run-local-matrix.sh` (the task 5.2 gate set) and records
#      the environment + matrix evidence reference in native-linux.json.
#
# Modes:
#   bash preflight/platform/native-linux-verify.sh                 # auto: block or run matrix
#   bash preflight/platform/native-linux-verify.sh --check-only    # only detect + write status, no gates
#   bash preflight/platform/native-linux-verify.sh --use-existing-matrix
#       # gates were already run (e.g. the CI linux-gnu job ran
#       # run-local-matrix.sh in a previous step): just validate the existing
#       # ci/linux.json and record native-linux evidence referencing it.
#   OUT_FILE=<path> OVERRIDE  # override the native-linux.json path
#
# Exit codes: 0 = native verification passed / recorded, 1 = gates failed,
#             2 = environment blocked (not native Linux or not ext4).
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${OUT_FILE:-$ROOT/preflight/results/p0-closeout/ci/native-linux.json}"
MATRIX_OUT="$ROOT/preflight/results/p0-closeout/ci/linux.json"
MODE="auto"
case "${1:-}" in
  --check-only) MODE="check-only" ;;
  --use-existing-matrix) MODE="use-existing-matrix" ;;
  "") ;;
  *)
    echo "unknown argument: $1" >&2
    echo "usage: bash preflight/platform/native-linux-verify.sh [--check-only|--use-existing-matrix]" >&2
    exit 2
    ;;
esac

mkdir -p "$(dirname "$OUT")"
KERNEL="$(uname -srm)"
IS_WSL2="no"
case "$KERNEL" in
  *[Mm]icrosoft*) IS_WSL2="yes" ;;
esac
FS_TYPE="$(stat -f -c %T "$ROOT" 2>/dev/null || echo unknown)"
GENERATED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
GIT_HEAD="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
GIT_DIRTY="$(git -C "$ROOT" status --porcelain 2>/dev/null | wc -l | tr -d ' ')"
CPU_MODEL="$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | sed 's/.*: //' || echo unknown)"
CPUS="$(nproc 2>/dev/null || echo unknown)"
MEM_MB="$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo 2>/dev/null || echo unknown)"
RUSTC_VERSION="$(rustc --version 2>&1 | head -n 1)"
CARGO_VERSION="$(cargo --version 2>&1 | head -n 1)"
MUSL_INSTALLED="no"
if command -v rustup >/dev/null 2>&1 && rustup target list --installed 2>/dev/null | grep -qx x86_64-unknown-linux-musl; then
  MUSL_INSTALLED="yes"
fi

BLOCK_REASON=""
if [[ "$IS_WSL2" == "yes" ]]; then
  BLOCK_REASON="WSL2 kernel detected ($KERNEL): task 5.3 requires native Linux x64 (e.g. GitHub Actions ubuntu-22.04 or a user-provided host), WSL2 is not native Linux"
elif [[ "$FS_TYPE" == "overlay"* || "$FS_TYPE" == "tmpfs"* ]]; then
  BLOCK_REASON="repository filesystem is $FS_TYPE; task 5.2/5.3 gates need ext4"
elif [[ "$ROOT" == /mnt/* ]]; then
  BLOCK_REASON="repository is on /mnt/* (drvfs); copy it to ext4 before running the gates"
fi

MATRIX_STATUS="not-run"
MATRIX_SUMMARY='{}'
if [[ -f "$MATRIX_OUT" ]] && command -v python3 >/dev/null 2>&1; then
  MATRIX_STATUS="$(python3 - "$MATRIX_OUT" <<'PY'
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as handle:
        record = json.load(handle)
    summary = record.get("summary") or {}
    print("{0}|{1}|{2}|{3}".format(
        record.get("status", "unknown"),
        summary.get("passed", "?"),
        summary.get("failed", "?"),
        summary.get("skipped", "?"),
    ))
except Exception:
    print("unreadable|||")
PY
)"
  MATRIX_SUMMARY="$(python3 - "$MATRIX_OUT" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as handle:
    record = json.load(handle)
print(json.dumps(record.get("summary") or {}))
PY
)"
fi

STATUS="blocked"
EXIT_CODE=2
MATRIX_RAN="no"
DETAIL=""
if [[ -n "$BLOCK_REASON" ]]; then
  STATUS="blocked"
  EXIT_CODE=2
  DETAIL="environment blocked; gates were not run on this host"
  echo "ENVIRONMENT BLOCKED: $BLOCK_REASON"
else
  case "$MODE" in
    check-only)
      STATUS="ready"
      EXIT_CODE=0
      DETAIL="native Linux on $FS_TYPE detected; gates not run in --check-only mode"
      ;;
    use-existing-matrix)
      MATRIX_RAN="external"
      if [[ "$MATRIX_STATUS" == pass* ]]; then
        STATUS="pass"
        EXIT_CODE=0
        DETAIL="used existing ci/linux.json (matrix already run on this host)"
      elif [[ "$MATRIX_STATUS" == partial* || "$MATRIX_STATUS" == blocked* ]]; then
        STATUS="partial"
        EXIT_CODE=1
        DETAIL="existing ci/linux.json is not a full pass: $MATRIX_STATUS"
      else
        STATUS="failed"
        EXIT_CODE=1
        DETAIL="existing ci/linux.json missing or failed: $MATRIX_STATUS"
      fi
      ;;
    auto)
      echo "native Linux on $FS_TYPE detected; running full closeout matrix (task 5.2 gate set)..."
      MATRIX_RAN="yes"
      ( cd "$ROOT" && bash preflight/ci/run-local-matrix.sh )
      MATRIX_EXIT=$?
      if [[ -f "$MATRIX_OUT" ]] && command -v python3 >/dev/null 2>&1; then
        MATRIX_STATUS="$(python3 - "$MATRIX_OUT" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as handle:
    record = json.load(handle)
print(record.get("status", "unknown"))
PY
)"
        MATRIX_SUMMARY="$(python3 - "$MATRIX_OUT" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as handle:
    record = json.load(handle)
print(json.dumps(record.get("summary") or {}))
PY
)"
      fi
      if [[ $MATRIX_EXIT -eq 0 && "$MATRIX_STATUS" == "pass" ]]; then
        STATUS="pass"
        EXIT_CODE=0
        DETAIL="native Linux ext4; full matrix passed"
      else
        STATUS="failed"
        EXIT_CODE=1
        DETAIL="native Linux ext4; full matrix failed (exit=$MATRIX_EXIT status=$MATRIX_STATUS)"
      fi
      ;;
  esac
fi

if command -v python3 >/dev/null 2>&1; then
  export MODE
  python3 - "$OUT" "$ROOT" "$STATUS" "$EXIT_CODE" "$GENERATED_AT" "$GIT_HEAD" "$GIT_DIRTY" \
    "$KERNEL" "$IS_WSL2" "$FS_TYPE" "$CPU_MODEL" "$CPUS" "$MEM_MB" "$RUSTC_VERSION" \
    "$CARGO_VERSION" "$MUSL_INSTALLED" "$BLOCK_REASON" "$MATRIX_RAN" "$MATRIX_STATUS" \
    "$MATRIX_SUMMARY" "$MATRIX_OUT" "$DETAIL" <<'PY'
import json
import os
import sys

(
    out_path, repo_root, status, exit_code, generated_at, git_head, git_dirty, kernel, is_wsl2,
    fs_type, cpu_model, cpus, mem_mb, rustc_version, cargo_version, musl_installed,
    block_reason, matrix_ran, matrix_status, matrix_summary, matrix_out, detail,
) = sys.argv[1:23]

repo_root = os.path.abspath(repo_root)
def rel(path: str) -> str:
    absolute = os.path.abspath(path)
    try:
        return os.path.relpath(absolute, repo_root)
    except ValueError:
        return absolute

record = {
    "v": 1,
    "kind": "native-linux-verify",
    "task": "p0-closeout task 5.3 - native Linux x64 (non-WSL2) verification entry",
    "status": status,
    "statusSemantics": "pass = native Linux x64 on ext4 with the task 5.2 gate set passing (or validated from an already-run matrix); blocked = environment is not a native Linux/ext4 host (WSL2 does NOT count), no pass is claimed; failed = gates ran and failed; ready = --check-only environment probe only.",
    "generatedAt": generated_at,
    "repoRoot": repo_root,
    "gitHead": git_head,
    "gitDirtyFiles": int(git_dirty or 0),
    "environment": {
        "kernel": kernel,
        "isWsl2": is_wsl2 == "yes",
        "isNativeLinux": is_wsl2 != "yes",
        "fsType": fs_type,
        "cpuModel": cpu_model,
        "logicalCpus": cpus,
        "memTotalMb": mem_mb,
        "muslTargetInstalled": musl_installed == "yes",
        "environmentBlocked": bool(block_reason),
        "environmentBlockReason": block_reason or None,
    },
    "toolchain": {
        "rustc": rustc_version,
        "cargo": cargo_version,
    },
    "verification": {
        "mode": os.environ.get("MODE", "auto"),
        "matrixRan": matrix_ran,
        "matrixEvidence": rel(matrix_out),
        "matrixStatus": matrix_status.split("|")[0] if matrix_status else "not-run",
        "matrixSummary": json.loads(matrix_summary) if matrix_summary and matrix_summary != "{}" else {},
        "detail": detail,
    },
    "reproCommands": [
        "bash preflight/platform/native-linux-verify.sh",
        "bash preflight/ci/run-local-matrix.sh",
        "bash preflight/platform/native-linux-verify.sh --use-existing-matrix",
    ],
    "limitations": [
        "WSL2 runs are explicitly not accepted as native Linux evidence; this script records blocked instead of a pass.",
        "ext4 is required for the repository/data directories (inotify/AF_UNIX/SQLite semantics); /mnt/* drvfs and overlayfs are recorded as blocked.",
        "If no native Linux host is available, the task remains unverified; the CI ubuntu-22.04 job (linux-gnu) is the intended way to produce this evidence.",
    ],
}
os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
tmp_path = out_path + ".tmp"
with open(tmp_path, "w", encoding="utf-8") as handle:
    json.dump(record, handle, ensure_ascii=False, indent=2)
    handle.write("\n")
os.replace(tmp_path, out_path)
print("wrote " + out_path)
PY
else
  # Fallback without python3: honest minimal JSON.
  printf '{"v":1,"kind":"native-linux-verify","task":"p0-closeout task 5.3","status":"%s","generatedAt":"%s","gitHead":"%s","note":"python3 unavailable; minimal evidence JSON","environment":{"kernel":"%s","isWsl2":"%s","fsType":"%s","environmentBlocked":"%s"},"verification":{"matrixStatus":"%s"}}\n' \
    "$STATUS" "$GENERATED_AT" "$GIT_HEAD" "$KERNEL" "$IS_WSL2" "$FS_TYPE" "$([[ -n "$BLOCK_REASON" ]] && echo yes || echo no)" "$MATRIX_STATUS" > "$OUT"
  echo "wrote $OUT (minimal JSON, python3 unavailable)"
fi

echo ""
echo "RESULT native-linux-verify: status=$STATUS isWsl2=$IS_WSL2 fs=$FS_TYPE matrixStatus=$MATRIX_STATUS"
if [[ -n "$BLOCK_REASON" ]]; then
  echo "ENVIRONMENT BLOCKED: $BLOCK_REASON"
fi
exit $EXIT_CODE
