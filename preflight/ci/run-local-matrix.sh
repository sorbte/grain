#!/usr/bin/env bash
# Grain P0 closeout tasks 5.2/5.5: local CI matrix — Linux x64 (native ext4).
#
# Runs the closeout gates in one reproducible pass and writes machine-readable
# evidence to `preflight/results/p0-closeout/ci/linux.json` (per-stage logs under
# `.../ci/logs/`). The stage commands are what the GitHub Actions `linux-gnu` /
# `linux-musl` jobs in `.github/workflows/ci.yml` invoke.
#
# Stages (in order):
#   smoke            preflight/ci/linux-smoke.sh (toolchain smoke)
#   fmt              cargo fmt --all --check
#   fmt-mcp-e2e      cargo fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check
#   clippy           cargo clippy --workspace --all-targets -- -D warnings
#   clippy-mcp-e2e   cargo clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings
#   test             cargo test --workspace --all-targets
#   e2e              cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture
#   build-release    cargo build -p grain --release --locked
#   build-musl       cargo build --release --locked --target x86_64-unknown-linux-musl
#   musl-smoke       target/x86_64-unknown-linux-musl/release/grain --version
#   bench            target/release/grain bench --docs 2000 --out ... --json
#
# Environment rules (same as preflight/ci/linux-smoke.sh):
# - The repository and the data directories must live on ext4 (not /mnt/* drvfs,
#   not overlayfs); otherwise the script records an "environment-blocked"
#   evidence JSON and exits 2 instead of pretending to pass.
# - WSL2 detection (`uname -r` contains "microsoft") is recorded in the evidence:
#   a WSL2/ext4 run is valid gate evidence but is NOT "native Linux (non-WSL2)"
#   (task 5.3); the native-Linux entry is preflight/platform/native-linux-verify.sh.
#
# Optional environment variables (for quick iteration):
#   ONLY=fmt,clippy      run only the named stages (evidence status becomes "partial")
#   SKIP_BENCH=1         skip the bench stage
#   SKIP_E2E=1           skip the product e2e stage
#   SKIP_SMOKE=1         skip the toolchain smoke stage
#   OUT_FILE=<path>      override the evidence JSON path
#
# Usage:
#   bash preflight/ci/run-local-matrix.sh
#   ONLY=fmt,clippy bash preflight/ci/run-local-matrix.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${OUT_FILE:-$ROOT/preflight/results/p0-closeout/ci/linux.json}"
CI_DIR="$(dirname "$OUT")"
# Bench evidence stays next to the matrix JSON: the default resolves to the
# historical p0-closeout path, while a change-specific OUT_FILE resolves under
# that change's directory (no stale cross-change evidence is overwritten).
BENCH_OUT="$(dirname "$CI_DIR")/ci/bench-linux-2000.json"
LOG_DIR="$CI_DIR/logs"
BUILD_TMP="$ROOT/.buildtmp"
STARTED_ALL="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
STARTED_EPOCH="$(date +%s)"
ONLY="${ONLY:-}"
SKIP_BENCH="${SKIP_BENCH:-0}"
SKIP_E2E="${SKIP_E2E:-0}"
SKIP_SMOKE="${SKIP_SMOKE:-0}"
mkdir -p "$CI_DIR" "$LOG_DIR" "$BUILD_TMP"
RUN_LOG="$LOG_DIR/matrix-linux-run.log"
: > "$RUN_LOG"
STAGES_FILE="$BUILD_TMP/.ci-stages-linux.tsv"
META_FILE="$BUILD_TMP/.ci-meta-linux.env"
: > "$STAGES_FILE"
: > "$META_FILE"

log() {
  local line
  line="[$(date +%H:%M:%S)] $*"
  echo "$line"
  echo "$line" >> "$RUN_LOG"
}

only_selected() {
  local name="$1"
  [[ -z "$ONLY" ]] && return 0
  case ",$ONLY," in
    *",$name,"*) return 0 ;;
  esac
  return 1
}

rel_path() {
  local path="$1"
  [[ -z "$path" ]] && return 0
  echo "${path#"$ROOT"/}"
}

# Invoke one stage. Args: name command required(0/1) skip_reason body...
# The body runs with `set +e`; its last command's exit status is recorded.
invoke_stage() {
  local name="$1" command="$2" required="$3" skip_reason="$4"
  shift 4
  if [[ -n "$skip_reason" ]]; then
    log "SKIP $name ($skip_reason)"
    printf '%s\t%s\t0\t1\t\t\t%s\t%s\n' "$name" "$command" "" "$skip_reason" >> "$STAGES_FILE"
    return 0
  fi
  if ! only_selected "$name"; then
    printf '%s\t%s\t0\t1\t\t\t%s\t%s\n' "$name" "$command" "" "not selected by ONLY" >> "$STAGES_FILE"
    return 0
  fi
  log "=== $name ==="
  log "command: $command"
  local stage_log="$LOG_DIR/${name}-linux.log"
  local started elapsed exit_code
  started=$(date +%s%3N 2>/dev/null || echo 0)
  ( set +e; cd "$ROOT" && "$@" ) > "$stage_log" 2>&1
  exit_code=$?
  local ended
  ended=$(date +%s%3N 2>/dev/null || echo 0)
  if [[ "$started" != "0" && "$ended" != "0" ]]; then elapsed=$((ended - started)); else elapsed=0; fi
  if [[ $exit_code -eq 0 ]]; then
    log "$name: exit=0 ok elapsed=${elapsed}ms log=$(rel_path "$stage_log")"
    tail -n 3 "$stage_log" | sed 's/^/    /'
  else
    log "$name: FAILED exit=$exit_code elapsed=${elapsed}ms log=$(rel_path "$stage_log")"
  fi
  printf '%s\t%s\t%s\t0\t%s\t%s\t%s\t\n' \
    "$name" "$command" "$([[ $exit_code -eq 0 ]] && echo 1 || echo 0)" "$exit_code" "$elapsed" "$(rel_path "$stage_log")" >> "$STAGES_FILE"
  if [[ $exit_code -ne 0 && "$required" == "1" ]]; then
    log "required stage failed: $name (exit $exit_code)"
  fi
  return $exit_code
}

# The stage body receives the command as "$@" after `cd $ROOT`; run it through
# bash -c so shell operators/quotes in commands behave identically to CI.
run_cmd() {
  bash -c "$1"
}

# --- environment checks ------------------------------------------------------
KERNEL="$(uname -srm)"
IS_WSL2="no"
case "$KERNEL" in
  *[Mm]icrosoft*) IS_WSL2="yes" ;;
esac
FS_TYPE="$(stat -f -c %T "$ROOT" 2>/dev/null || echo unknown)"
TMP_FS_TYPE="$(stat -f -c %T "$BUILD_TMP" 2>/dev/null || echo unknown)"
ENV_BLOCKED=""
ENV_BLOCK_REASON=""
case "$ROOT" in
  /mnt/*) ENV_BLOCKED="yes"; ENV_BLOCK_REASON="repository is on /mnt/* (drvfs); copy it to ext4 before running the full matrix" ;;
esac
case "$FS_TYPE" in
  overlay*) ENV_BLOCKED="yes"; ENV_BLOCK_REASON="repository filesystem is overlayfs ($FS_TYPE); use an ext4 workspace for the full matrix" ;;
  tmpfs*) ENV_BLOCKED="yes"; ENV_BLOCK_REASON="repository filesystem is tmpfs; use ext4 for the data-directory tests" ;;
esac
log "repo: $ROOT"
log "evidence: $OUT"
log "kernel: $KERNEL (wsl2=$IS_WSL2) fs=$FS_TYPE tmpfs=$TMP_FS_TYPE"
if [[ -n "$ENV_BLOCKED" ]]; then
  log "ENVIRONMENT BLOCKED: $ENV_BLOCK_REASON"
fi

MUSL_INSTALLED="no"
if command -v rustup >/dev/null 2>&1 && rustup target list --installed 2>/dev/null | grep -qx x86_64-unknown-linux-musl; then
  MUSL_INSTALLED="yes"
fi
log "musl target installed: $MUSL_INSTALLED"

STATUS="pass"
FAILED_STAGES=""
PASSED_STAGES=0
EXECUTED_STAGES=0
SKIPPED_STAGES=0

if [[ -n "$ENV_BLOCKED" ]]; then
  STATUS="blocked"
  EXIT_CODE=2
else
  # --- 1. toolchain smoke ----------------------------------------------------
  if [[ "$SKIP_SMOKE" == "1" ]]; then
    invoke_stage "smoke" "bash preflight/ci/linux-smoke.sh" 0 "SKIP_SMOKE=1" run_cmd "bash preflight/ci/linux-smoke.sh"
  else
    invoke_stage "smoke" "bash preflight/ci/linux-smoke.sh" 0 "" run_cmd "bash preflight/ci/linux-smoke.sh"
  fi

  # --- 2. formatting ---------------------------------------------------------
  invoke_stage "fmt" "cargo fmt --all --check" 0 "" run_cmd "cargo fmt --all --check"
  invoke_stage "fmt-mcp-e2e" "cargo fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check" 0 "" \
    run_cmd "cargo fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check"

  # --- 3. clippy -------------------------------------------------------------
  invoke_stage "clippy" "cargo clippy --workspace --all-targets -- -D warnings" 0 "" \
    run_cmd "cargo clippy --workspace --all-targets -- -D warnings"
  invoke_stage "clippy-mcp-e2e" "cargo clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings" 0 "" \
    run_cmd "CARGO_TARGET_DIR=\"$ROOT/target/mcp-e2e\" cargo clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings"

  # --- 4. workspace tests ----------------------------------------------------
  invoke_stage "test" "cargo test --workspace --all-targets" 0 "" run_cmd "cargo test --workspace --all-targets"

  # --- 5. product e2e --------------------------------------------------------
  if [[ "$SKIP_E2E" == "1" ]]; then
    invoke_stage "e2e" "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture" 0 "SKIP_E2E=1" run_cmd "true"
  else
    invoke_stage "e2e" "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture" 0 "" \
      run_cmd "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture"
  fi

  # --- 6. release builds -----------------------------------------------------
  invoke_stage "build-release" "cargo build -p grain --release --locked" 0 "" \
    run_cmd "cargo build -p grain --release --locked"

  if [[ "$MUSL_INSTALLED" == "yes" ]]; then
    invoke_stage "build-musl" "cargo build --release --locked --target x86_64-unknown-linux-musl" 0 "" \
      run_cmd "cargo build --release --locked --target x86_64-unknown-linux-musl"
    invoke_stage "musl-smoke" "target/x86_64-unknown-linux-musl/release/grain --version" 0 "" \
      run_cmd "./target/x86_64-unknown-linux-musl/release/grain --version"
  else
    invoke_stage "build-musl" "cargo build --release --locked --target x86_64-unknown-linux-musl" 0 "x86_64-unknown-linux-musl target not installed (rustup target add x86_64-unknown-linux-musl)" run_cmd "true"
    invoke_stage "musl-smoke" "target/x86_64-unknown-linux-musl/release/grain --version" 0 "musl build skipped" run_cmd "true"
  fi

  # --- 7. bench --------------------------------------------------------------
  if [[ "$SKIP_BENCH" == "1" ]]; then
    invoke_stage "bench" "./target/release/grain bench --docs 2000 --out $BENCH_OUT --json" 0 "SKIP_BENCH=1" run_cmd "true"
  else
    invoke_stage "bench" "./target/release/grain bench --docs 2000 --out $BENCH_OUT --json" 0 "" \
      run_cmd "./target/release/grain bench --docs 2000 --out $BENCH_OUT --json"
  fi
fi

# --- summary -----------------------------------------------------------------
while IFS=$'\t' read -r name command ok skipped exitcode elapsed stage_log reason; do
  [[ -z "$name" ]] && continue
  if [[ "$skipped" == "1" ]]; then
    SKIPPED_STAGES=$((SKIPPED_STAGES + 1))
  else
    EXECUTED_STAGES=$((EXECUTED_STAGES + 1))
    if [[ "$ok" == "1" ]]; then
      PASSED_STAGES=$((PASSED_STAGES + 1))
    else
      FAILED_STAGES="$FAILED_STAGES $name"
    fi
  fi
done < "$STAGES_FILE"

if [[ -n "$ENV_BLOCKED" ]]; then
  STATUS="blocked"
elif [[ -n "${FAILED_STAGES// /}" ]]; then
  STATUS="failed"
elif [[ "$SKIPPED_STAGES" -gt 0 ]]; then
  STATUS="partial"
else
  STATUS="pass"
fi
EXIT_CODE=0
[[ "$STATUS" == "failed" ]] && EXIT_CODE=1
[[ "$STATUS" == "blocked" ]] && EXIT_CODE=2

ENDED_EPOCH="$(date +%s)"
TOTAL_MS=$(( (ENDED_EPOCH - STARTED_EPOCH) * 1000 ))
GIT_HEAD="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
GIT_DIRTY="$(git -C "$ROOT" status --porcelain 2>/dev/null | wc -l | tr -d ' ')"
RUSTC_VERSION="$(rustc --version 2>&1 | head -n 1)"
CARGO_VERSION="$(cargo --version 2>&1 | head -n 1)"
HOST_LINE="$(rustc -vV 2>&1 | grep '^host:' | head -n 1)"
GENERATED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

{
  echo "platform=linux"
  echo "status=$STATUS"
  echo "exitCode=$EXIT_CODE"
  echo "generatedAt=$GENERATED_AT"
  echo "totalWallMs=$TOTAL_MS"
  echo "repoRoot=$ROOT"
  echo "gitHead=$GIT_HEAD"
  echo "gitDirtyFiles=$GIT_DIRTY"
  echo "kernel=$KERNEL"
  echo "isWsl2=$IS_WSL2"
  echo "fsType=$FS_TYPE"
  echo "tmpFsType=$TMP_FS_TYPE"
  echo "rustc=$RUSTC_VERSION"
  echo "cargo=$CARGO_VERSION"
  echo "hostLine=$HOST_LINE"
  echo "muslTargetInstalled=$MUSL_INSTALLED"
  echo "only=$ONLY"
  echo "skipBench=$SKIP_BENCH"
  echo "skipE2E=$SKIP_E2E"
  echo "skipSmoke=$SKIP_SMOKE"
  echo "envBlocked=$ENV_BLOCKED"
  echo "envBlockReason=$ENV_BLOCK_REASON"
  echo "outFile=$OUT"
  echo "runLog=$(rel_path "$RUN_LOG")"
  echo "logDir=$(rel_path "$LOG_DIR")"
  echo "benchJson=$(rel_path "$CI_DIR/bench-linux-2000.json")"
  echo "executed=$EXECUTED_STAGES"
  echo "passed=$PASSED_STAGES"
  echo "skipped=$SKIPPED_STAGES"
  echo "failed=$(echo "$FAILED_STAGES" | wc -w | tr -d ' ')"
  echo "failedStages=$FAILED_STAGES"
} > "$META_FILE"

python3 - "$OUT" "$META_FILE" "$STAGES_FILE" <<'PY'
import json
import os
import sys

out_path, meta_path, stages_path = sys.argv[1], sys.argv[2], sys.argv[3]
meta = {}
with open(meta_path, "r", encoding="utf-8", errors="replace") as handle:
    for line in handle:
        line = line.rstrip("\n")
        if not line or "=" not in line:
            continue
        key, _, value = line.partition("=")
        meta[key] = value

stages = []
with open(stages_path, "r", encoding="utf-8", errors="replace") as handle:
    for line in handle:
        line = line.rstrip("\n")
        if not line:
            continue
        parts = line.split("\t")
        while len(parts) < 8:
            parts.append("")
        name, command, ok, skipped, exitcode, elapsed, stage_log, reason = parts[:8]
        stage = {
            "name": name,
            "command": command,
            "ok": ok == "1",
            "skipped": skipped == "1",
            "exitCode": int(exitcode) if exitcode not in ("", None) else None,
            "elapsedMs": int(elapsed) if elapsed not in ("", None) else 0,
            "log": stage_log if stage_log else None,
        }
        if skipped == "1":
            stage["reason"] = reason
        stages.append(stage)

failed = [stage["name"] for stage in stages if not stage["skipped"] and not stage["ok"]]
executed = [stage for stage in stages if not stage["skipped"]]
passed = [stage for stage in executed if stage["ok"]]
skipped_stages = [stage for stage in stages if stage["skipped"]]

record = {
    "v": 1,
    "kind": "local-ci-matrix",
    "platform": "linux",
    "task": "p0-closeout tasks 5.2/5.3/5.5 - local CI matrix (Linux x64, ext4) with machine-readable evidence",
    "status": meta.get("status", "failed"),
    "statusSemantics": "pass = every stage executed and passed; partial = some stages were skipped via ONLY/SKIP_* (honest partial evidence); failed = at least one executed stage failed; blocked = environment is not a valid ext4/native-Linux environment for the full matrix. No failed stage is reported as pass.",
    "generatedAt": meta.get("generatedAt"),
    "totalWallMs": int(meta.get("totalWallMs", "0") or 0),
    "repoRoot": meta.get("repoRoot"),
    "gitHead": meta.get("gitHead"),
    "gitDirtyFiles": int(meta.get("gitDirtyFiles", "0") or 0),
    "environment": {
        "kernel": meta.get("kernel"),
        "isWsl2": meta.get("isWsl2") == "yes",
        "isNativeLinux": meta.get("isWsl2") == "no",
        "fsType": meta.get("fsType"),
        "tmpFsType": meta.get("tmpFsType"),
        "muslTargetInstalled": meta.get("muslTargetInstalled") == "yes",
        "environmentBlocked": meta.get("envBlocked") == "yes",
        "environmentBlockReason": meta.get("envBlockReason") or None,
    },
    "toolchain": {
        "rustc": meta.get("rustc"),
        "cargo": meta.get("cargo"),
        "host": meta.get("hostLine"),
    },
    "settings": {
        "only": [item for item in (meta.get("only") or "").split(",") if item],
        "skipBench": meta.get("skipBench") == "1",
        "skipE2E": meta.get("skipE2E") == "1",
        "skipSmoke": meta.get("skipSmoke") == "1",
        "benchDocs": 2000,
        "runsAllStages": (not (meta.get("only") or "")) and meta.get("skipBench") != "1" and meta.get("skipE2E") != "1" and meta.get("skipSmoke") != "1",
    },
    "stages": stages,
    "summary": {
        "pass": meta.get("status") == "pass",
        "total": len(stages),
        "executed": len(executed),
        "passed": len(passed),
        "failed": len(failed),
        "skipped": len(skipped_stages),
        "exitCode": int(meta.get("exitCode", "1") or 1),
    },
    "evidence": {
        "runLog": meta.get("runLog"),
        "logDir": meta.get("logDir"),
        "benchJson": meta.get("benchJson"),
    },
    "ciCommands": {
        "note": "The stage `command` fields above are the closeout gate commands; `.github/workflows/ci.yml` runs the same scripts (preflight/ci/run-local-matrix.ps1 on windows-2025, preflight/ci/run-local-matrix.sh on ubuntu-22.04) so local and CI evidence have the same stage names.",
        "localEntry": "bash preflight/ci/run-local-matrix.sh",
        "linuxSmoke": "bash preflight/ci/linux-smoke.sh",
        "nativeLinuxEntry": "bash preflight/platform/native-linux-verify.sh",
    },
    "limitations": [
        "This file is the Linux/ext4 gate evidence. A WSL2/ext4 run is valid gate evidence but is NOT the 'native Linux (non-WSL2)' verification of task 5.3; that distinction is recorded in environment.isWsl2/isNativeLinux and in preflight/platform/native-linux-verify.sh output.",
        "musl target may be absent locally: the skipped stage is recorded honestly instead of being reported as pass.",
        "bench is run at docs=2000 (local matrix scale); the 50k closeout bench/RSS numbers are recorded separately by preflight/p0-bench.",
        "Repository may be dirty while other closeout agents are editing: gitHead/gitDirtyFiles record the exact tree state of this run. Re-run when the tree is final for the acceptance gate.",
        "Tests use temporary data directories (ext4) and idle ports only; no user vault/notes data is touched.",
    ],
}

os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
tmp_path = out_path + ".tmp"
with open(tmp_path, "w", encoding="utf-8") as handle:
    json.dump(record, handle, ensure_ascii=False, indent=2)
    handle.write("\n")
os.replace(tmp_path, out_path)
PY
PY_EXIT=$?
if [[ $PY_EXIT -ne 0 ]]; then
  # Fallback: no python3 (or it failed). Keep an honest minimal JSON so the
  # evidence path still exists; the per-stage logs carry the details.
  {
    printf '{\n'
    printf '  "v": 1,\n  "kind": "local-ci-matrix",\n  "platform": "linux",\n'
    printf '  "status": "%s",\n' "$STATUS"
    printf '  "generatedAt": "%s",\n' "$GENERATED_AT"
    printf '  "gitHead": "%s",\n  "gitDirtyFiles": %s,\n' "$GIT_HEAD" "$GIT_DIRTY"
    printf '  "note": "python3 unavailable or failed; minimal evidence JSON",\n'
    printf '  "runLog": "%s",\n  "logDir": "%s",\n' "$(rel_path "$RUN_LOG")" "$(rel_path "$LOG_DIR")"
    printf '  "summary": {"pass": %s, "executed": %s, "passed": %s, "skipped": %s, "failed": %s, "exitCode": %s}\n' \
      "$([[ "$STATUS" == "pass" ]] && echo true || echo false)" "$EXECUTED_STAGES" "$PASSED_STAGES" "$SKIPPED_STAGES" "$(echo "$FAILED_STAGES" | wc -w | tr -d ' ')" "$EXIT_CODE"
    printf '}\n'
  } > "$OUT"
fi
log "wrote $OUT"

echo ""
echo "RESULT local-matrix linux: status=$STATUS executed=$EXECUTED_STAGES passed=$PASSED_STAGES failed=$(echo "$FAILED_STAGES" | wc -w | tr -d ' ') skipped=$SKIPPED_STAGES wsl2=$IS_WSL2 fs=$FS_TYPE"
if [[ -n "${FAILED_STAGES// /}" ]]; then
  echo "FAILED STAGES:$FAILED_STAGES"
fi
if [[ "$STATUS" == "blocked" ]]; then
  echo "ENVIRONMENT BLOCKED: $ENV_BLOCK_REASON"
fi
exit $EXIT_CODE
