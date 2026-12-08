#!/usr/bin/env bash
# Collects the p2-backup-restore (backup import/restore) acceptance evidence on
# Linux x64 (WSL Ubuntu 22.04, ext4 working copy; never build or place data
# directories under /mnt/*).
#
# Everything written by this script comes from a real run of the repository's
# own code (cargo tests / the built `grain` binary); nothing is hand-written.
#
# Evidence produced under the output directory:
#   - gates/<platform>-{fmt,clippy,tests}.log + gates/<platform>-summary.txt:
#     task 10.6 gates (per-target serial `cargo test --all-targets` equivalent);
#   - e2e/<case>-<platform>.log + e2e-acceptance-<platform>.json: acceptance
#     8/16/17/25, the E_BUSY surface and the kill -9 matrices;
#   - interop/<platform>-export.zip + <platform>-export.json (and
#     <platform>-import.json when the counterpart package is present);
#   - scale-50k-<platform>.json: informational 50k observation (task 10.7).
#
# All text is sanitized to <repo>/<path>/<home>/<grain-bin> (AGENTS.md §3).
# Data directories are throw-away ext4 trees under WORK_ROOT.
#
# Usage:
#   SKIP_GATES=0 SKIP_E2E=0 SKIP_INTEROP=0 SKIP_SCALE=0 \
#     bash preflight/p2-backup-restore/collect-evidence.sh
#   INTEROP_DIR=<repo>/preflight/results/p2-backup-restore/interop \
#     bash preflight/p2-backup-restore/collect-evidence.sh
set -uo pipefail

PLATFORM="linux-x64"
COUNTERPART="windows-x64"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$REPO_ROOT/preflight/results/p2-backup-restore}"
WORK_ROOT="${WORK_ROOT:-$(mktemp -d "${TMPDIR:-/tmp}/grain-p2-backup-restore-XXXXXX")}"
INTEROP_DIR="${INTEROP_DIR:-$OUT_DIR/interop}"
GRAIN_BIN="${GRAIN_BIN:-$REPO_ROOT/target/debug/grain}"
SKIP_GATES="${SKIP_GATES:-0}"
SKIP_E2E="${SKIP_E2E:-0}"
SKIP_INTEROP="${SKIP_INTEROP:-0}"
SKIP_SCALE="${SKIP_SCALE:-0}"

mkdir -p "$OUT_DIR"/{gates,e2e,interop} "$INTEROP_DIR" "$WORK_ROOT/tmp"
export TMPDIR="$WORK_ROOT/tmp"
export GRAIN_TEST_VAULT_KEYRING=memory
export GRAIN_TEST_VAULT_AGENT_DIR="$WORK_ROOT/vault-agents"
export GRAIN_TEST_VAULT_KDF=low
mkdir -p "$GRAIN_TEST_VAULT_AGENT_DIR"
# Linux requires data directories on ext4; refuse an obvious drvfs work root.
case "$WORK_ROOT" in
  /mnt/*) echo "ERROR: WORK_ROOT must be on ext4, not $WORK_ROOT" >&2; exit 2 ;;
esac

protect() {
  sed -e "s|$GRAIN_BIN|<grain-bin>|g" \
      -e "s|$REPO_ROOT|<repo>|g" \
      -e "s|$WORK_ROOT|<path>|g" \
      -e "s|$HOME|<home>|g" \
      -e "s|$TMPDIR|<path>|g"
}

write_text() { # relative text
  mkdir -p "$(dirname "$OUT_DIR/$1")"
  printf '%s\n' "$2" | protect > "$OUT_DIR/$1"
}

GATE_FILE="$WORK_ROOT/gate-rows.tsv"
: > "$GATE_FILE"
add_gate() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$GATE_FILE"; }

run_logged() { # log-relative then command...
  local log_rel="$1"; shift
  local started_ms elapsed exit_code
  started_ms=$(date +%s%3N)
  mkdir -p "$(dirname "$OUT_DIR/$log_rel")"
  {
    printf '\n# command: %s\n' "$*"
    printf '# cwd: %s\n' "$REPO_ROOT"
  } >> "$OUT_DIR/$log_rel"
  ( cd "$REPO_ROOT" && "$@" ) >> "$OUT_DIR/$log_rel" 2>&1
  exit_code=$?
  elapsed=$(($(date +%s%3N) - started_ms))
  printf '# exit: %s  elapsedMs: %s\n' "$exit_code" "$elapsed" >> "$OUT_DIR/$log_rel"
  protect < "$OUT_DIR/$log_rel" > "$OUT_DIR/$log_rel.tmp" && mv "$OUT_DIR/$log_rel.tmp" "$OUT_DIR/$log_rel"
  return $exit_code
}

test_counts() { # log file -> "passed=.. failed=.. ignored=.."
  local line
  line=$(grep -aE 'test result: (ok|FAILED)\.' "$1" | tail -1)
  if [ -n "$line" ]; then
    echo "$line" | sed -E 's/.*: (ok|FAILED)\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored.*/passed=\2 failed=\3 ignored=\4/'
  else
    echo "no test-result line"
  fi
}

sha256_file() { sha256sum "$1" | awk '{print $1}'; }

grain() { # data-dir then args; stdin is forwarded by the caller
  "$GRAIN_BIN" --data-dir "$1" "${@:2}"
}

# Retry only the documented startup/maintenance E_BUSY gate (bounded).
grain_retry() {
  local data="$1"; shift
  local deadline=$(( $(date +%s) + 120 )) out status
  while :; do
    out=$("$GRAIN_BIN" --data-dir "$data" "$@" 2>&1); status=$?
    if [ "$status" -eq 0 ] || ! printf '%s' "$out" | grep -q E_BUSY || [ "$(date +%s)" -ge "$deadline" ]; then
      printf '%s\n' "$out"; return $status
    fi
    sleep 0.2
  done
}

grain_retry_stdin() {
  local data="$1" text="$2"; shift 2
  local deadline=$(( $(date +%s) + 120 )) out status
  while :; do
    out=$(printf '%s' "$text" | "$GRAIN_BIN" --data-dir "$data" "$@" 2>&1); status=$?
    if [ "$status" -eq 0 ] || ! printf '%s' "$out" | grep -q E_BUSY || [ "$(date +%s)" -ge "$deadline" ]; then
      printf '%s\n' "$out"; return $status
    fi
    sleep 0.2
  done
}

# ---------------------------------------------------------------------------
# 0. Binary under test
# ---------------------------------------------------------------------------
if [ ! -x "$GRAIN_BIN" ]; then
  echo "grain binary missing; running cargo build -p grain ..."
  ( cd "$REPO_ROOT" && cargo build -p grain ) || { echo "build failed" >&2; exit 1; }
fi
# S-4 (verify): record binary provenance (sha at collection start + toolchain), so
# run JSON is reproducible even if the binary is rebuilt later with other flags.
export GRAIN_BIN_SHA_AT_START
GRAIN_BIN_SHA_AT_START="$(sha256_file "$GRAIN_BIN")"
export GRAIN_CARGO_VERSION GRAIN_RUSTC_VERSION
GRAIN_CARGO_VERSION="$(cargo --version 2>&1)"
GRAIN_RUSTC_VERSION="$(rustc --version 2>&1)"

# ---------------------------------------------------------------------------
# 1. Quality gates (task 10.6)
# ---------------------------------------------------------------------------
if [ "$SKIP_GATES" != "1" ]; then
  rm -f "$OUT_DIR/gates/$PLATFORM-fmt.log" "$OUT_DIR/gates/$PLATFORM-clippy.log" "$OUT_DIR/gates/$PLATFORM-tests.log"
  if run_logged "gates/$PLATFORM-fmt.log" cargo fmt --all --check; then fmt_status=pass; else fmt_status=fail; fi
  add_gate "cargo fmt --all --check" "$fmt_status" "0" ""
  if run_logged "gates/$PLATFORM-clippy.log" cargo clippy --all-targets -- -D warnings; then
    add_gate "cargo clippy --all-targets -- -D warnings" pass 0 "standard entry"
  else
    add_gate "cargo clippy --all-targets -- -D warnings" fail 1 "see clippy.log"
    echo "cargo clippy failed (see gates/$PLATFORM-clippy.log)" >&2
  fi
  if run_logged "gates/$PLATFORM-tests.log" cargo build -p grain; then build_status=pass; else build_status=fail; fi
  add_gate "cargo build -p grain (binary for process-level tests)" "$build_status" 0 ""
  failed_targets=""
  while IFS='|' read -r name args; do
    [ -z "$name" ] && continue
    # shellcheck disable=SC2086
    if run_logged "gates/$PLATFORM-tests.log" cargo test $args -- --test-threads=1; then
      add_gate "$name" pass 0 "$(test_counts "$OUT_DIR/gates/$PLATFORM-tests.log")"
    else
      add_gate "$name" fail 1 "see tests.log"
      failed_targets="$failed_targets $name"
    fi
  done <<'EOF'
grain-core lib| -p grain-core --lib
grain-server lib| -p grain-server --lib
grain-cli lib| -p grain-cli --lib
cli_contract| -p grain-cli --test cli_contract
vault_cli_e2e| -p grain --test vault_cli_e2e
e2e_acceptance| -p grain --test e2e_acceptance
EOF
  {
    echo "# p2-backup-restore gates ($PLATFORM)"
    echo "# 'cargo test --all-targets' was executed as the documented per-test-target serial sequence:"
    echo "#   grain-core lib / grain-server lib / grain-cli lib / cli_contract / vault_cli_e2e / e2e_acceptance"
    echo ""
    while IFS=$'\t' read -r name status exit_code detail; do
      printf '%s\t%s\texit=%s\t%s\n' "$name" "$status" "$exit_code" "$detail"
    done < "$GATE_FILE"
    if [ -n "$failed_targets" ]; then
      echo ""
      echo "FAILED:$failed_targets"
    fi
  } | protect > "$OUT_DIR/gates/$PLATFORM-summary.txt"
  if [ "$fmt_status" = fail ] || [ -n "$failed_targets" ]; then
    echo "test gates failed:$failed_targets" >&2
    exit 1
  fi
fi

# ---------------------------------------------------------------------------
# 2. Real-binary acceptance / E_BUSY / fault-injection e2e (tasks 9.2, 10.1–10.5)
# ---------------------------------------------------------------------------
# Interop daemons are stopped even on failure so no stray daemon keeps a port.
INTEROP_DAEMON_ROOT=""
trap 'if [ -n "$INTEROP_DAEMON_ROOT" ]; then "$GRAIN_BIN" --data-dir "$INTEROP_DAEMON_ROOT" daemon stop >/dev/null 2>&1 || true; fi' EXIT

# Give a scripted interop data directory a unique loopback port so a stray or
# concurrently running daemon cannot steal the default port.
set_interop_port() {
  mkdir -p "$1/.grain"
  local port=$(( 20000 + RANDOM % 20000 ))
  printf '{"v":1,"values":{"daemon.port":%d,"daemon.startTimeoutSeconds":120}}' "$port" > "$1/.grain/settings.json"
}

CASES_FILE="$WORK_ROOT/e2e-cases.tsv"
: > "$CASES_FILE"
ACCEPTANCE_FILE="$WORK_ROOT/acceptance.tsv"
: > "$ACCEPTANCE_FILE"
E2E_FAILED=0

run_e2e() { # acceptance-key name test-filter
  local key="$1" name="$2" filter="$3"
  local log_rel="e2e/$name-$PLATFORM.log"
  rm -f "$OUT_DIR/$log_rel"
  if run_logged "$log_rel" cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture "$filter"; then
    local status=pass
  else
    local status=fail
    E2E_FAILED=1
  fi
  local count=0
  local case_status=pass
  # `cargo test` prints the running test name before the captured stdout, so the
  # marker may be preceded by `test <name> ... ` on the same line.
  while IFS=$'\t' read -r marker case_name outcome ms detail; do
    [ "$marker" = "E2E_CASE" ] || continue
    printf '%s\t%s\t%s\t%s\t%s\n' "$case_name" "$outcome" "$ms" "$detail" "$name" >> "$CASES_FILE"
    count=$((count + 1))
    [ "$outcome" = "pass" ] || case_status=fail
  done < <(grep -a 'E2E_CASE' "$OUT_DIR/$log_rel" | sed -E 's/^.*E2E_CASE/E2E_CASE/')
  [ "$case_status" = pass ] || E2E_FAILED=1
  printf '%s\t%s\t%s\t%s\n' "$key" "$name" "$status/cases=$count" "$case_status" >> "$ACCEPTANCE_FILE"
}

if [ "$SKIP_E2E" != "1" ]; then
  run_e2e "8" "acceptance8-ipc-merge" "backup_import_acceptance8"
  run_e2e "16" "acceptance16-split-parts" "backup_import_acceptance16"
  run_e2e "25" "acceptance25-disaster-recovery" "backup_import_acceptance25"
  run_e2e "17" "acceptance17-offline-curate-resume" "backup_curate_two_phase"
  run_e2e "17" "acceptance17-curate-between-phases" "backup_curate_kill_9"
  run_e2e "e-busy" "busy-surface" "backup_import_busy_surface"
  run_e2e "fault-injection" "kill9-replace-phase-matrix" "backup_replace_kill_9_phase_matrix"
  run_e2e "fault-injection" "kill9-merge-mid-import" "backup_merge_kill_9"
  run_e2e "ipc-offline-lock" "ipc-vs-offline-lock" "backup_offline_requires_the_daemon_lock"
  # Verify round 1: C1 watcher-drift regressions (daemon path, large packages) and
  # the process-level CLI contract branches.
  run_e2e "c1-watcher-drift" "daemon-replace-600-no-drift" "backup_daemon_replace_600_notes"
  run_e2e "c1-watcher-drift" "daemon-merge-600-reads" "backup_daemon_merge_600_reads"
  run_e2e "c1-watcher-drift" "daemon-curate-resume-100" "backup_daemon_curate_resume_100"
  run_e2e "cli-errors" "cli-contract-branches" "backup_import_cli_contract_branches"
  # Verify round 2 W-1: offline import converges a crashed restore site first.
  run_e2e "offline-converge" "offline-converges-crashed-site" "backup_offline_converges_crashed_restore_site"
  # Verify round 3 W-2.1: recovery rollback restores the old vault in-process.
  run_e2e "vault-rollback-session" "vault-rollback-session" "backup_vault_rollback_restores_vault_session"
  python3 - "$CASES_FILE" "$ACCEPTANCE_FILE" "$OUT_DIR/e2e-acceptance-$PLATFORM.json" "$PLATFORM" <<'PY'
import json, sys, datetime
cases_file, acceptance_file, out, platform = sys.argv[1:5]
cases = []
with open(cases_file, encoding='utf-8') as fh:
    for line in fh:
        parts = line.rstrip('\n').split('\t')
        if len(parts) < 4:
            continue
        name, status, ms, detail = parts[0], parts[1], parts[2], parts[3]
        cases.append({"name": name, "status": status, "ms": int(ms) if ms.isdigit() else None, "detail": detail})
acc = {}
with open(acceptance_file, encoding='utf-8') as fh:
    for line in fh:
        parts = line.rstrip('\n').split('\t')
        if len(parts) < 4:
            continue
        key, name, status, case_status = parts
        entry = acc.setdefault(key, {"status": "pass", "cases": []})
        entry["cases"].append({"name": name, "status": case_status})
        if case_status != "pass":
            entry["status"] = "fail"
data = {
    "v": 1,
    "platform": platform,
    "generatedAt": datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
    "informational": False,
    "acceptance": acc,
    "cases": cases,
}
with open(out, 'w', encoding='utf-8') as fh:
    json.dump(data, fh, ensure_ascii=False, indent=2)
    fh.write('\n')
PY
  if [ "$E2E_FAILED" != "0" ]; then
    echo "one or more e2e cases failed (see $OUT_DIR/e2e)" >&2
    exit 1
  fi
fi

# ---------------------------------------------------------------------------
# 3. Cross-platform package interop (task 10.6)
# ---------------------------------------------------------------------------
INTEROP_STATUS="skipped"
if [ "$SKIP_INTEROP" != "1" ]; then
  PASSWORD='Correct-Horse-Battery-Staple-9!'
  SECRET_TITLE='Interop Secret'
  SECRET_VALUE='interop-s3cret-value-f8a1'
  NOTE_PATH='notes/grain/interop.md'
  EXPORT_ZIP="$INTEROP_DIR/$PLATFORM-export.zip"
  if [ -f "$EXPORT_ZIP" ]; then
    echo "reusing existing interop export: $EXPORT_ZIP"
  else
  EXPORT_ROOT="$WORK_ROOT/interop-export-$PLATFORM"
  mkdir -p "$EXPORT_ROOT/notes/grain"
  set_interop_port "$EXPORT_ROOT"
  INTEROP_DAEMON_ROOT="$EXPORT_ROOT"
  printf -- '---\ntitle: Interop Note\nproject: grain\nkeywords: [interop]\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n\ninterop body markerinteropx\n' > "$EXPORT_ROOT/$NOTE_PATH"
  "$GRAIN_BIN" --data-dir "$EXPORT_ROOT" daemon start >/dev/null 2>&1 || { echo "interop daemon start failed" >&2; exit 1; }
  grain_retry "$EXPORT_ROOT" index rebuild --accept-external >/dev/null 2>&1 || { echo "interop index rebuild failed" >&2; exit 1; }
  grain_retry_stdin "$EXPORT_ROOT" "$PASSWORD" vault init --password-stdin >/dev/null 2>&1 || { echo "interop vault init failed" >&2; exit 1; }
  grain_retry_stdin "$EXPORT_ROOT" "$PASSWORD" vault unlock --password-stdin >/dev/null 2>&1
  PAYLOAD=$(printf '{"v":1,"fields":[{"key":"username","value":"alice"},{"key":"password","value":"%s"}]}' "$SECRET_VALUE")
  grain_retry_stdin "$EXPORT_ROOT" "$PAYLOAD" secret set "$SECRET_TITLE" --fields-stdin >/dev/null 2>&1 || { echo "interop secret set failed" >&2; exit 1; }
  # Export into ext4 first: the shared INTEROP_DIR may be a drvfs mount, where
  # the exporter's directory fsync contract cannot be satisfied on Linux.
  EXPORT_ZIP_LOCAL="$WORK_ROOT/$PLATFORM-export.zip"
  rm -f "$EXPORT_ZIP_LOCAL" "$EXPORT_ZIP"
  grain_retry "$EXPORT_ROOT" backup export --out "$EXPORT_ZIP_LOCAL" >/dev/null 2>&1 || { echo "interop export failed" >&2; exit 1; }
  cp "$EXPORT_ZIP_LOCAL" "$EXPORT_ZIP"
  "$GRAIN_BIN" --data-dir "$EXPORT_ROOT" daemon stop >/dev/null 2>&1
  INTEROP_DAEMON_ROOT=""

  MANIFEST_JSON="$WORK_ROOT/interop-manifest.json"
  python3 - "$EXPORT_ZIP" "$MANIFEST_JSON" <<'PY'
import json, sys, zipfile
zip_path, out = sys.argv[1:3]
with zipfile.ZipFile(zip_path) as zf:
    with zf.open('manifest.json') as fh:
        manifest = json.load(fh)
with open(out, 'w', encoding='utf-8') as fh:
    json.dump(manifest, fh, ensure_ascii=False)
PY
  python3 - "$MANIFEST_JSON" "$OUT_DIR/interop/$PLATFORM-export.json" "$EXPORT_ZIP" "$PLATFORM" "$NOTE_PATH" "$SECRET_TITLE" <<'PY'
import json, sys, hashlib, datetime
manifest_path, out, zip_path, platform, note_path, secret_title = sys.argv[1:7]
with open(manifest_path, encoding='utf-8') as fh:
    manifest = json.load(fh)
with open(zip_path, 'rb') as fh:
    package_sha = hashlib.sha256(fh.read()).hexdigest()
files = [f for f in manifest['files'] if f['path'] == note_path or f['path'].startswith('secrets/')]
data = {
    "v": 1,
    "platform": platform,
    "generatedAt": datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
    "package": f"{platform}-export.zip",
    "packageSha256": package_sha,
    "manifest": {
        "backupId": manifest["backupId"],
        "createdAt": manifest["createdAt"],
        "counts": manifest["counts"],
        "files": files,
    },
    "notePath": note_path,
    "noteBodyMarker": "markerinteropx",
    "secretTitle": secret_title,
}
with open(out, 'w', encoding='utf-8') as fh:
    json.dump(data, fh, ensure_ascii=False, indent=2)
    fh.write('\n')
PY
  fi
  COUNTERPART_ZIP="$INTEROP_DIR/$COUNTERPART-export.zip"
  if [ -f "$COUNTERPART_ZIP" ]; then
    IMPORT_ROOT="$WORK_ROOT/interop-import-$PLATFORM"
    mkdir -p "$IMPORT_ROOT"
    set_interop_port "$IMPORT_ROOT"
    INTEROP_DAEMON_ROOT="$IMPORT_ROOT"
    LOCAL_COPY="$WORK_ROOT/$COUNTERPART-export.zip"
    cp "$COUNTERPART_ZIP" "$LOCAL_COPY"
    grain_retry "$IMPORT_ROOT" backup import --from "$LOCAL_COPY" >/dev/null 2>&1 || { echo "interop import failed" >&2; exit 1; }
    grain_retry "$IMPORT_ROOT" notes get "$NOTE_PATH" --json > "$WORK_ROOT/interop-note.json" 2>/dev/null || { echo "interop notes get failed" >&2; exit 1; }
    grain_retry_stdin "$IMPORT_ROOT" "$PASSWORD" vault unlock --password-stdin >/dev/null 2>&1 || { echo "interop unlock failed" >&2; exit 1; }
    grain_retry "$IMPORT_ROOT" secret get "$SECRET_TITLE" --json > "$WORK_ROOT/interop-secret.json" 2>/dev/null || { echo "interop secret get failed" >&2; exit 1; }
    "$GRAIN_BIN" --data-dir "$IMPORT_ROOT" daemon stop >/dev/null 2>&1
    INTEROP_DAEMON_ROOT=""
    python3 - "$WORK_ROOT/interop-note.json" "$WORK_ROOT/interop-secret.json" "$IMPORT_ROOT" "$LOCAL_COPY" "$OUT_DIR/interop/$PLATFORM-import.json" "$PLATFORM" "$COUNTERPART" <<'PY'
import json, sys, hashlib, datetime, glob, os
note_path, secret_path, import_root, local_copy, out, platform, counterpart = sys.argv[1:8]

def load_json_object(path):
    # `secret get --json` also prints the plaintext warning on stderr; the CLI
    # wrapper merges stderr into the captured output, so pick the JSON line.
    with open(path, encoding='utf-8') as fh:
        for line in reversed([line for line in fh if line.strip()]):
            if line.lstrip().startswith('{'):
                return json.loads(line)
    raise ValueError(f"no JSON object found in {path}")

note = load_json_object(note_path)
secret = load_json_object(secret_path)
body = note.get('body', '')
assert 'markerinteropx' in body, 'interop imported note body mismatch'
payload = secret['entry']['fields'][1]['value']
assert payload == 'interop-s3cret-value-f8a1', 'interop imported secret payload mismatch'
with open(local_copy, 'rb') as fh:
    counterpart_sha = hashlib.sha256(fh.read()).hexdigest()
imported_secrets = []
for path in sorted(glob.glob(os.path.join(import_root, 'secrets', '*.md'))):
    with open(path, 'rb') as fh:
        imported_secrets.append({"path": "secrets/" + os.path.basename(path), "sha256": hashlib.sha256(fh.read()).hexdigest()})
data = {
    "v": 1,
    "platform": platform,
    "generatedAt": datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
    "counterpart": f"{counterpart}-export.zip",
    "counterpartSha256": counterpart_sha,
    "result": "pass",
    "importedNoteBody": body,
    "secretVerified": True,
    "importedSecretFiles": imported_secrets,
}
with open(out, 'w', encoding='utf-8') as fh:
    json.dump(data, fh, ensure_ascii=False, indent=2)
    fh.write('\n')
PY
    INTEROP_STATUS="pass"
  else
    python3 - "$OUT_DIR/interop/$PLATFORM-import.json" "$PLATFORM" "$COUNTERPART" <<'PY'
import json, sys, datetime
out, platform, counterpart = sys.argv[1:4]
data = {
    "v": 1,
    "platform": platform,
    "generatedAt": datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
    "result": "pending-counterpart",
    "expected": f"{counterpart}-export.zip",
    "note": "run collect-evidence on the other platform with the shared INTEROP_DIR, then re-run this script to complete the interop import half",
}
with open(out, 'w', encoding='utf-8') as fh:
    json.dump(data, fh, ensure_ascii=False, indent=2)
    fh.write('\n')
PY
    INTEROP_STATUS="pending-counterpart"
  fi
fi

# ---------------------------------------------------------------------------
# 4. Informational 50k merge/replace observation (task 10.7)
# ---------------------------------------------------------------------------
SCALE_STATUS="skipped"
if [ "$SKIP_SCALE" != "1" ]; then
  SCALE_LOG="$OUT_DIR/scale-50k-$PLATFORM.log"
  rm -f "$SCALE_LOG"
  if run_logged "scale-50k-$PLATFORM.log" cargo test -p grain --test e2e_acceptance -- --ignored --nocapture scale_50k_restore_observation; then
    grep -a '^SCALE50K_RESTORE' "$SCALE_LOG" | tail -1 | sed 's/^SCALE50K_RESTORE //' | protect > "$OUT_DIR/scale-50k-$PLATFORM.json"
    SCALE_STATUS="recorded"
  else
    echo "50k observation failed (see $SCALE_LOG)" >&2
    exit 1
  fi
fi

# ---------------------------------------------------------------------------
# 5. Machine-readable run summary + console summary
# ---------------------------------------------------------------------------
python3 - "$OUT_DIR" "$PLATFORM" "$GRAIN_BIN" "$INTEROP_STATUS" "$SCALE_STATUS" "$GATE_FILE" <<'PY'
import json, sys, datetime, hashlib, os
out_dir, platform, grain_bin, interop, scale, gate_file = sys.argv[1:7]
run_path = f"{out_dir}/run-{platform}.json"
previous = {}
if os.path.exists(run_path):
    try:
        with open(run_path, encoding='utf-8') as fh:
            previous = json.load(fh)
    except (OSError, ValueError):
        previous = {}
gates = []
with open(gate_file, encoding='utf-8') as fh:
    for line in fh:
        parts = line.rstrip('\n').split('\t')
        if len(parts) < 4:
            continue
        gates.append({"name": parts[0], "status": parts[1], "exit": int(parts[2]), "detail": parts[3]})
# A later run that only redoes the interop half (SKIP_GATES=1) keeps the gate and
# scale rows of the run that produced them instead of dropping real evidence.
if not gates:
    gates = previous.get("gates", [])
if scale == "skipped" and previous.get("scale"):
    scale = previous["scale"]
# W-2.2 (verify): a skip-mode rerun (interop only) must not overwrite the full
# run's provenance: no build/tests happened, so keep the previous start hash and
# toolchain rows next to the current binary hash.
provenance = {field: previous[field] for field in (
    "grainBinSha256AtStart", "grainBuildCommand", "cargoVersion",
    "rustcVersion", "grainBinProjectPath",
) if previous.get(field)}
if not provenance:
    provenance = {
        "grainBinSha256AtStart": os.environ.get("GRAIN_BIN_SHA_AT_START", ""),
        "grainBuildCommand": "cargo build -p grain",
        "cargoVersion": os.environ.get("GRAIN_CARGO_VERSION", ""),
        "rustcVersion": os.environ.get("GRAIN_RUSTC_VERSION", ""),
        "grainBinProjectPath": "<repo>/target/debug/grain",
    }
with open(grain_bin, 'rb') as fh:
    bin_sha = hashlib.sha256(fh.read()).hexdigest()
data = {
    "v": 1,
    "change": "p2-backup-restore",
    "platform": platform,
    "generatedAt": datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
    "grainBinSha256": bin_sha,
    **provenance,
    "gates": gates,
    "interop": interop,
    "scale": scale,
}
with open(run_path, 'w', encoding='utf-8') as fh:
    json.dump(data, fh, ensure_ascii=False, indent=2)
    fh.write('\n')
PY

echo ""
echo "p2-backup-restore evidence ($PLATFORM) written to $OUT_DIR"
while IFS=$'\t' read -r name status exit_code detail; do
  printf '  %-50s %-5s %s\n' "$name" "$status" "$detail"
done < "$GATE_FILE"
echo "  interop: $INTEROP_STATUS; scale-50k: $SCALE_STATUS"
