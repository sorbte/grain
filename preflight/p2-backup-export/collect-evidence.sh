#!/usr/bin/env bash
# Collects the p2-backup-export acceptance evidence on Linux x64 (ext4).
#
# Every number written by this script comes from a real run of the repository's
# own code (cargo tests / the built `grain` binary); nothing is hand-written.
#
# Evidence under "$OUT_DIR":
#   e2e/backup-export-linux.log, e2e-verify-linux.json,
#   e2e-single-split-linux.json      8.1 / 8.2 export e2e (real CLI + independent
#                                    strict verifier run as `cargo test`)
#   determinism/linux-sha256.txt     8.4 determinism spike (fixed corpus/metadata)
#   gates/linux-fmt.log, gates/linux-clippy.log, gates/linux-tests.log,
#   gates/linux-summary.txt          8.3 gates. `cargo test --all-targets` is run
#                                    as the documented per-test-target serial
#                                    sequence (parallel runs hit a pre-existing
#                                    hang), covering every test target.
#   scale-50k-linux.json             8.5 informational 50k-note observation.
#
# Sanitization: the repo/work/home paths are replaced with
# <repo>/<path>/<home>; no machine-specific path is stored in the repo
# (AGENTS.md §3). Data directories are throw-away trees on ext4 (never /mnt/*);
# the real user vault/notes/secrets are never touched.
set -uo pipefail

PLATFORM="linux-x64"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
GRAIN_BIN="${GRAIN_BIN:-$REPO_ROOT/target/debug/grain}"
OUT_DIR="${OUT_DIR:-$REPO_ROOT/preflight/results/p2-backup-export}"
WORK_ROOT="${WORK_ROOT:-$HOME/grain-p2-backup-export-$(date +%s)-$$}"
SKIP_GATES="${SKIP_GATES:-0}"
SKIP_E2E="${SKIP_E2E:-0}"
SKIP_DETERMINISM="${SKIP_DETERMINISM:-0}"
SKIP_MEMORY="${SKIP_MEMORY:-0}"
SKIP_SCALE="${SKIP_SCALE:-0}"
SCALE_DATA_DIR="${SCALE_DATA_DIR:-}"
KEEP_WORK_ROOT="${KEEP_WORK_ROOT:-0}"

export PATH="$HOME/.cargo/bin:$PATH"
if [[ ! -x "$GRAIN_BIN" ]]; then
    echo "grain binary not found: $GRAIN_BIN; building with 'cargo build -p grain' ..." >&2
    cargo build -p grain >&2 || { echo "cargo build -p grain failed" >&2; exit 1; }
fi
if [[ ! -x "$GRAIN_BIN" ]]; then
    echo "grain binary still missing after cargo build: $GRAIN_BIN" >&2
    exit 1
fi
GRAIN_BIN="$(cd "$(dirname "$GRAIN_BIN")" && pwd)/$(basename "$GRAIN_BIN")"
mkdir -p "$OUT_DIR"/{e2e,determinism,gates,memory}
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
mkdir -p "$WORK_ROOT/tmp"
export TMPDIR="$WORK_ROOT/tmp"
export TEMP="$WORK_ROOT/tmp"

# ---------------------------------------------------------------------------
# Sanitization + logging helpers
# ---------------------------------------------------------------------------
sanitize() {
    local text
    text="$(cat)"
    text="${text//$GRAIN_BIN/<grain-bin>}"
    text="${text//$REPO_ROOT/<repo>}"
    text="${text//$WORK_ROOT/<path>}"
    text="${text//$HOME/<home>}"
    printf '%s' "$text"
}

write_evidence() {
    local rel="$1"
    local text="$2"
    mkdir -p "$(dirname "$OUT_DIR/$rel")"
    printf '%s' "$text" | sanitize > "$OUT_DIR/$rel"
}

append_evidence() {
    local rel="$1"
    local text="$2"
    mkdir -p "$(dirname "$OUT_DIR/$rel")"
    printf '%s' "$text" | sanitize >> "$OUT_DIR/$rel"
}

now_ms() { date +%s%3N; }

# run_logged <log-relative> <command...>: runs the command, appends the sanitized
# command/exit/elapsed header + full output to the log, and stores the raw output
# in RUN_OUTPUT (return value is the command's exit code).
RUN_OUTPUT=""
RUN_ELAPSED_MS=0
run_logged() {
    local log_rel="$1"
    shift
    local display="$*"
    local started; started="$(now_ms)"
    RUN_OUTPUT="$("$@" 2>&1)"
    local code=$?
    RUN_ELAPSED_MS=$(( $(now_ms) - started ))
    append_evidence "$log_rel" $'\n# command: '"$display"$'\n# exit: '"$code"' elapsedMs: '"$RUN_ELAPSED_MS"$'\n'"$RUN_OUTPUT"$'\n'
    return $code
}

gate_rows=()
add_gate_row() { gate_rows+=("$1|$2|$3|$4"); }

test_counts() {
    local out="$1"
    if [[ "$out" =~ test\ result:\ (ok|FAILED)\.\ ([0-9]+)\ passed\;\ ([0-9]+)\ failed\;\ ([0-9]+)\ ignored ]]; then
        echo "passed=${BASH_REMATCH[2]} failed=${BASH_REMATCH[3]} ignored=${BASH_REMATCH[4]}"
    else
        echo "no test-result line"
    fi
}

# Structured error projection from the documented loopback-TCP IPC fallback.
# Only used by the 8.5 observation: CLI human output does not print
# `data.context.reason`, while the observation must record the stable reason.
ipc_error_projection() {
    python3 - "$1" "$2" <<'PY'
import json, os, socket, sys
data_dir, out = sys.argv[1], sys.argv[2]
record_path = f"{data_dir}/.grain/ipc.json"
if os.path.exists(record_path):
    # Loopback-TCP fallback (ipc.mode=http): first line must authenticate.
    record = json.load(open(record_path, encoding="utf-8"))
    sock = socket.create_connection((record.get("host", "127.0.0.1"), record["port"]), timeout=60)
    need_auth = True
else:
    # Default Linux AF_UNIX socket: same-uid peer credential already authorizes.
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(60)
    sock.connect(f"{data_dir}/.grain/ipc.sock")
    need_auth = False
try:
    stream = sock.makefile("rw", encoding="utf-8", newline="\n")
    if need_auth:
        token = open(f"{data_dir}/.grain/token", encoding="utf-8").read().strip()
        stream.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "ipc.authenticate",
                                 "params": {"token": token}}) + "\n")
        stream.flush()
        stream.readline()
    stream.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "backup.export",
                             "params": {"out": out}}) + "\n")
    stream.flush()
    response = json.loads(stream.readline())
finally:
    sock.close()
error = response.get("error") or {}
data = error.get("data") or {}
context = (data.get("data") or {}).get("context") or {}
print(json.dumps({"code": data.get("code"), "reason": context.get("reason")}))
PY
}

FAILED=0

# ---------------------------------------------------------------------------
# 8.3 gates
# ---------------------------------------------------------------------------
if [[ "$SKIP_GATES" != "1" ]]; then
    # Each run owns its gate logs: start from a clean slate so summary and raw
    # logs always describe the same run (same policy as the PowerShell script).
    rm -f "$OUT_DIR/gates/$PLATFORM"-*.log
    run_logged gates/$PLATFORM-fmt.log cargo fmt --all --check
    fmt_code=$?
    add_gate_row "cargo fmt --all --check" "$([ $fmt_code -eq 0 ] && echo pass || echo fail)" "$fmt_code" ""
    [[ $fmt_code -ne 0 ]] && FAILED=1

    run_logged gates/$PLATFORM-clippy.log cargo clippy --all-targets -- -D warnings
    clippy_code=$?
    add_gate_row "cargo clippy --all-targets -- -D warnings" "$([ $clippy_code -eq 0 ] && echo pass || echo fail)" "$clippy_code" "standard entry (Linux)"
    [[ $clippy_code -ne 0 ]] && FAILED=1

    run_logged gates/$PLATFORM-tests.log cargo build -p grain
    build_code=$?
    add_gate_row "cargo build -p grain" "$([ $build_code -eq 0 ] && echo pass || echo fail)" "$build_code" ""
    [[ $build_code -ne 0 ]] && FAILED=1

    run_gate_test() {
        local name="$1"
        shift
        run_logged gates/$PLATFORM-tests.log cargo "$@"
        local code=$?
        add_gate_row "$name" "$([ $code -eq 0 ] && echo pass || echo fail)" "$code" "$(test_counts "$RUN_OUTPUT")"
        [[ $code -ne 0 ]] && FAILED=1
        return 0
    }
    run_gate_test "grain-core lib" test -p grain-core --lib -- --test-threads=1
    run_gate_test "grain-server lib" test -p grain-server --lib -- --test-threads=1
    run_gate_test "grain-cli lib" test -p grain-cli --lib -- --test-threads=1
    run_gate_test "cli_contract" test -p grain-cli --test cli_contract -- --test-threads=1
    run_gate_test "vault_cli_e2e" test -p grain --test vault_cli_e2e -- --test-threads=1
    run_gate_test "e2e_acceptance" test -p grain --test e2e_acceptance -- --test-threads=1

    summary="# p2-backup-export 8.3 gates ($PLATFORM)
# 'cargo test --all-targets' was executed as the documented per-test-target serial
# sequence: the parallel runner hits a pre-existing hang in this environment. The
# sequence covers all workspace test targets (grain-core, grain-server, grain-cli
# lib + cli_contract, grain vault_cli_e2e + e2e_acceptance).

"
    for row in "${gate_rows[@]}"; do
        IFS='|' read -r name status code detail <<< "$row"
        summary+="$(printf '%-56s %-4s exit=%-3s %s' "$name" "$status" "$code" "$detail")"$'\n'
    done
    write_evidence "gates/$PLATFORM-summary.txt" "$summary"
    if [[ $FAILED -ne 0 ]]; then
        echo "gate failure: see gates/$PLATFORM-*.log" >&2
        exit 1
    fi
    echo "gates: all passed (${#gate_rows[@]} rows)"
fi

# ---------------------------------------------------------------------------
# 8.4 determinism spike
# ---------------------------------------------------------------------------
if [[ "$SKIP_DETERMINISM" != "1" ]]; then
    rm -f "$OUT_DIR/determinism/$PLATFORM"-spike.log
    run_logged determinism/$PLATFORM-spike.log \
        cargo test -p grain-core --lib backup::tests::deterministic_spike_same_bytes_and_metadata -- --nocapture
    if [[ $? -ne 0 ]]; then
        echo "determinism spike failed" >&2
        exit 1
    fi
    spike_lines="$(printf '%s\n' "$RUN_OUTPUT" | grep -oP 'GRAIN_BACKUP_SPIKE.*' || true)"
    if [[ -z "$spike_lines" ]]; then
        echo "determinism spike printed no GRAIN_BACKUP_SPIKE line" >&2
        exit 1
    fi
    text="# p2-backup-export 8.4 cross-platform determinism spike ($PLATFORM)
# command: cargo test -p grain-core --lib backup::tests::deterministic_spike_same_bytes_and_metadata -- --nocapture
# exit: 0
# fixed corpus: 2 notes + 1 secret + secrets/.vault/meta.json + wraps/wrap1.json;
# fixed backupId/createdAt (2026-01-02T03:04:06.000Z) and authority written_at.
# conclusion: the package sha256 below must equal the other platform line for byte equality.

$spike_lines
"
    write_evidence "determinism/$PLATFORM-sha256.txt" "$text"
    echo "determinism: $spike_lines"
fi

# ---------------------------------------------------------------------------
# 4.2 streaming-memory evidence (S2): the 50 MiB-object export runs in a fresh
# child process (peak working set not polluted by other tests); record verbatim.
# ---------------------------------------------------------------------------
if [[ "$SKIP_MEMORY" != "1" ]]; then
    rm -f "$OUT_DIR/memory/large-object-$PLATFORM".log
    run_logged "memory/large-object-$PLATFORM.log" \
        cargo test -p grain-core --lib backup::tests::large_object_export_keeps_memory_bounded -- --nocapture
    if [[ $? -ne 0 ]]; then
        echo "50 MiB object memory-bounded test failed" >&2
        exit 1
    fi
    memory_line="$(printf '%s\n' "$RUN_OUTPUT" | grep -oP 'GRAIN_BACKUP_MEMORY.*' | head -n 1 || true)"
    if [[ -z "$memory_line" ]]; then
        echo "memory test printed no GRAIN_BACKUP_MEMORY line" >&2
        exit 1
    fi
    memory_line="$memory_line" PLATFORM="$PLATFORM" \
        python3 - "$OUT_DIR/memory/large-object-$PLATFORM.json" <<'PY'
import json, os, re, sys
line = os.environ["memory_line"]
values = {key: int(number) for key, number in re.findall(r"(peakBefore|peakAfter|objectBytes|delta)=(\d+)", line)}
for key in ("peakBefore", "peakAfter", "objectBytes", "delta"):
    if key not in values:
        raise SystemExit(f"GRAIN_BACKUP_MEMORY line lacks {key}: {line}")
doc = {
    "task": "evidence-4.2",
    "platform": os.environ["PLATFORM"],
    "description": "50 MiB single-object export streaming memory bound (child-process peak working set)",
    "command": "cargo test -p grain-core --lib backup::tests::large_object_export_keeps_memory_bounded -- --nocapture",
    "peakBeforeB": values["peakBefore"],
    "peakAfterB": values["peakAfter"],
    "objectBytes": values["objectBytes"],
    "deltaB": values["delta"],
    "assertion": "after - before < 24 MiB (streaming, whole object never buffered)",
    "rawLog": f"memory/large-object-{os.environ['PLATFORM']}.log",
}
with open(sys.argv[1], "w", encoding="utf-8") as handle:
    handle.write(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
print(f"memory: peakBefore={values['peakBefore']} peakAfter={values['peakAfter']} delta={values['delta']}")
PY
    if [[ $? -ne 0 ]]; then
        echo "memory evidence JSON generation failed" >&2
        exit 1
    fi
fi

# ---------------------------------------------------------------------------
# 8.1 / 8.2 export e2e
# ---------------------------------------------------------------------------
if [[ "$SKIP_E2E" != "1" ]]; then
    rm -f "$OUT_DIR/e2e/backup-export-$PLATFORM".log
    run_logged e2e/backup-export-$PLATFORM.log \
        cargo test -p grain --test e2e_acceptance backup_export -- --test-threads=1 --nocapture
    if [[ $? -ne 0 ]]; then
        echo "backup export e2e failed" >&2
        exit 1
    fi
    cases="$(printf '%s\n' "$RUN_OUTPUT" | grep -oP 'E2E_CASE\t.*' || true)"
    single="$(printf '%s\n' "$cases" | grep 'backup_export_single_package_strict_verifier' || true)"
    split="$(printf '%s\n' "$cases" | grep 'backup_export_split_overwrite_and_disk_full' || true)"
    if [[ -z "$single" || -z "$split" ]]; then
        echo "backup export e2e case lines missing" >&2
        exit 1
    fi
    single_status="$(printf '%s' "$single" | cut -f3)"
    split_status="$(printf '%s' "$split" | cut -f3)"
    if [[ "$single_status" != "pass" || "$split_status" != "pass" ]]; then
        echo "backup export e2e case failed" >&2
        exit 1
    fi
    E2E_COMMAND="cargo test -p grain --test e2e_acceptance backup_export -- --test-threads=1 --nocapture" \
    SINGLE_LINE="$single" SPLIT_LINE="$split" PLATFORM="$PLATFORM" \
        python3 - "$OUT_DIR/e2e-verify-$PLATFORM.json" "$OUT_DIR/e2e-single-split-$PLATFORM.json" <<'PY'
import json, os, sys

def parse(line):
    parts = line.split("\t")
    return {"case": parts[1], "status": parts[2], "durationMs": int(parts[3]), "detail": parts[4]}

single = parse(os.environ["SINGLE_LINE"])
split = parse(os.environ["SPLIT_LINE"])
platform = os.environ["PLATFORM"]
command = os.environ["E2E_COMMAND"]
raw_log = f"e2e/backup-export-{platform}.log"
common = {"platform": platform, "command": command, "rawLog": raw_log}

verify_doc = {"task": "8.1", **single,
              "verifier": "independent: zip crate + sha256/bytes recomputed from the data directory; "
                          "no grain_core::backup export helpers are used", **common}
split_doc = {"task": "8.2", **split,
             "coverage": "split volumes (small --part-max-bytes) / authority only in part 1 / manifest last / "
                         "--yes overwrite + stale volume cleanup / unrelated file retained / no --yes E_CONFLICT unchanged / "
                         "size_limit zero writes / disk_full zero writes", **common}
for path, doc in ((sys.argv[1], verify_doc), (sys.argv[2], split_doc)):
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
PY
    echo "e2e: single pass, split pass"
fi

# ---------------------------------------------------------------------------
# 8.5 informational 50k-note observation
#
# §6.8 caps content files at 20000, so a 50k-note whole-vault export is expected
# to fail fast with E_INVALID/size_limit and zero writes. That rejection itself is
# the valuable observation; it is NOT a §9.1 performance budget.
# ---------------------------------------------------------------------------
if [[ "$SKIP_SCALE" != "1" ]]; then
    scale_dir="$WORK_ROOT/scale-50k"
    corpus_source='script-generated synthetic markdown'
    corpus_preparation='generated by this script (50k tiny notes + index rebuild --accept-external)'
    create_ms=-1
    if [[ -n "$SCALE_DATA_DIR" ]]; then
        # Reuse a prepared 50k data directory (e.g. the P0 preflight corpus).
        # The evidence JSON records the provenance; the export path under test is
        # identical either way.
        echo "scale-50k: copying the prepared 50k data directory ..."
        if [[ ! -d "$SCALE_DATA_DIR" ]]; then
            echo "SCALE_DATA_DIR not found: $SCALE_DATA_DIR" >&2
            exit 1
        fi
        rm -rf "$scale_dir"
        cp -a "$SCALE_DATA_DIR" "$scale_dir"
        rm -f "$scale_dir"/.grain/{daemon.json,daemon.lock,token,ipc.json,daemon.log,daemon.log.1,daemon.stdio.log}
        chmod 700 "$scale_dir" "$scale_dir/.grain" 2>/dev/null || true
        corpus_source='reused prepared 50k data directory (preflight P0 corpus; copied, runtime residue removed)'
        corpus_preparation='copied prepared corpus (no rebuild run; see corpus.source)'
        notes_count="$(find "$scale_dir/notes" -type f -name '*.md' | wc -l)"
        if [[ "$notes_count" -eq 0 ]]; then
            echo "prepared corpus has no notes: $SCALE_DATA_DIR" >&2
            exit 1
        fi
    else
        mkdir -p "$scale_dir/notes/scale50k"
        notes_count=50000
        create_start="$(now_ms)"
        python3 - "$scale_dir/notes/scale50k" <<'PY'
import os, sys
target = sys.argv[1]
for i in range(50000):
    with open(os.path.join(target, f"note-{i:05d}.md"), "w", encoding="utf-8") as handle:
        handle.write(f"# note {i}\n\nscale corpus body {i}\n")
PY
        create_ms=$(( $(now_ms) - create_start ))
    fi

    # Fresh settings: free port + a long start timeout (50k startup reconcile).
    mkdir -p "$scale_dir/.grain"
    scale_port="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"
    printf '{"v":1,"values":{"daemon.port":%s,"daemon.startTimeoutSeconds":600}}' "$scale_port" > "$scale_dir/.grain/settings.json"
    chmod 700 "$scale_dir" "$scale_dir/.grain"

    start_timer="$(now_ms)"
    start_output="$("$GRAIN_BIN" --data-dir "$scale_dir" daemon start 2>&1)"
    start_code=$?
    start_ms=$(( $(now_ms) - start_timer ))
    if [[ $start_code -ne 0 ]]; then
        echo "50k daemon start failed: $start_output" >&2
        exit 1
    fi
    daemon_pid="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "$scale_dir/.grain/daemon.json")"

    # `/health.ready` is true before startup reconciliation finishes; writes
    # (including the export snapshot) are `E_BUSY` until `indexReady=true`. Wait
    # for the reconciliation to finish before measuring the export.
    ready_start="$(now_ms)"
    ready_deadline=$(( $(now_ms) + 900000 ))
    registered_rows=0
    status_output=''
    while true; do
        status_output="$("$GRAIN_BIN" --data-dir "$scale_dir" index status --json 2>&1)"
        if [[ $? -eq 0 ]] && printf '%s' "$status_output" | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin).get("indexReady") else 1)' 2>/dev/null; then
            registered_rows="$(printf '%s' "$status_output" | python3 -c 'import json,sys; print(json.load(sys.stdin)["rowCount"])')"
            break
        fi
        if [[ $(now_ms) -ge $ready_deadline ]]; then
            echo "50k daemon did not finish startup reconciliation (indexReady) within 900s: $status_output" >&2
            exit 1
        fi
        sleep 0.25
    done
    ready_ms=$(( $(now_ms) - ready_start ))
    if [[ "$registered_rows" -le 20000 ]]; then
        echo "50k observation needs >20000 registered content files, got $registered_rows; supply a registered prepared corpus" >&2
        exit 1
    fi
    rss_before="$(awk '/VmRSS/{print $2*1024}' "/proc/$daemon_pid/status")"
    rebuild_code=0
    rebuild_ms=-1
    rebuild_output=''
    rebuild_json='{"skipped": true, "reason": "prepared corpus already registered; rebuild not run (see corpus.source)"}'
    if [[ -z "$SCALE_DATA_DIR" ]]; then
        rebuild_timer="$(now_ms)"
        rebuild_output="$("$GRAIN_BIN" --data-dir "$scale_dir" index rebuild --accept-external 2>&1)"
        rebuild_code=$?
        rebuild_ms=$(( $(now_ms) - rebuild_timer ))
        if [[ $rebuild_code -ne 0 ]]; then
            echo "50k index rebuild failed: $rebuild_output" >&2
            exit 1
        fi
        rebuild_json="$(RUN_OUTPUT="$rebuild_output" REBUILD_MS="$rebuild_ms" python3 -c 'import json,os; print(json.dumps({"exitCode": 0, "durationMs": int(os.environ["REBUILD_MS"]), "stdout": os.environ["RUN_OUTPUT"].strip()}))' 2>/dev/null || true)"
        if [[ -z "$rebuild_json" ]]; then
            rebuild_json="{\"exitCode\": 0, \"durationMs\": $rebuild_ms}"
        fi
    fi
    rss_after_rebuild="$(awk '/VmRSS/{print $2*1024}' "/proc/$daemon_pid/status")"

    export_out="$WORK_ROOT/scale-50k-export.zip"
    # A tiny window remains after `indexReady=true` while the daemon still holds
    # the writer maintenance gate; snapshot requests then correctly return
    # E_BUSY. Retry those (counting them) so the observation measures the export
    # path, not the startup gate release race.
    busy_retries=0
    busy_wait_ms=0
    while true; do
        export_timer="$(now_ms)"
        export_output="$("$GRAIN_BIN" --data-dir "$scale_dir" backup export --out "$export_out" 2>&1)"
        export_code=$?
        export_ms=$(( $(now_ms) - export_timer ))
        error_code=""
        if [[ "$export_output" =~ \[(E_[A-Z_]+)\] ]]; then error_code="${BASH_REMATCH[1]}"; fi
        if [[ $export_code -eq 3 && "$error_code" == "E_BUSY" && $busy_retries -lt 240 ]]; then
            busy_retries=$(( busy_retries + 1 ))
            busy_wait_ms=$(( busy_wait_ms + 250 ))
            sleep 0.25
            continue
        fi
        break
    done
    rss_after_export="$(awk '/VmRSS/{print $2*1024}' "/proc/$daemon_pid/status" 2>/dev/null || echo 0)"
    output_created=false
    [[ -e "$export_out" ]] && output_created=true
    temp_residue="$(find "$WORK_ROOT" -maxdepth 1 -name '*.tmp-*' | wc -l)"
    ipc_projection="$(ipc_error_projection "$scale_dir" "$export_out" || echo '{}')"
    ipc_error_code="$(printf '%s' "$ipc_projection" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("code") or "")' 2>/dev/null || true)"
    ipc_reason="$(printf '%s' "$ipc_projection" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("reason") or "")' 2>/dev/null || true)"
    "$GRAIN_BIN" --data-dir "$scale_dir" daemon stop >/dev/null 2>&1 || true

    mkdir -p "$(dirname "$OUT_DIR")"
    SCALE_CREATE_MS="$create_ms" SCALE_START_MS="$start_ms" SCALE_READY_MS="$ready_ms" SCALE_REBUILD_JSON="$rebuild_json" \
    SCALE_EXPORT_MS="$export_ms" SCALE_EXPORT_CODE="$export_code" SCALE_EXPORT_OUTPUT="$export_output" \
    SCALE_ERROR_CODE="$error_code" SCALE_IPC_ERROR_CODE="$ipc_error_code" SCALE_IPC_REASON="$ipc_reason" SCALE_OUTPUT_CREATED="$output_created" \
    SCALE_TEMP_RESIDUE="$temp_residue" SCALE_BUSY_RETRIES="$busy_retries" SCALE_BUSY_WAIT_MS="$busy_wait_ms" SCALE_RSS_BEFORE="$rss_before" SCALE_RSS_AFTER_REBUILD="$rss_after_rebuild" \
    SCALE_RSS_AFTER_EXPORT="$rss_after_export" SCALE_PLATFORM="$PLATFORM" SCALE_NOTES="$notes_count" \
    SCALE_REGISTERED="$registered_rows" SCALE_CORPUS_SOURCE="$corpus_source" \
    SCALE_CORPUS_PREPARATION="$corpus_preparation" \
        python3 - "$OUT_DIR/scale-50k-$PLATFORM.json" <<'PY'
import json, os, sys
env = os.environ
expected = (env["SCALE_EXPORT_CODE"] == "2" and env["SCALE_ERROR_CODE"] == "E_INVALID"
            and env["SCALE_IPC_ERROR_CODE"] == "E_INVALID"
            and env["SCALE_IPC_REASON"] == "size_limit" and env["SCALE_OUTPUT_CREATED"] == "false")
doc = {
    "task": "8.5",
    "platform": env["SCALE_PLATFORM"],
    "informational": True,
    "budget": "none (§9.1 budgets are NOT applied; rejection at the §6.8 file-count limit is the expected result)",
    "corpus": {
        "notes": int(env["SCALE_NOTES"]),
        "registeredRows": int(env["SCALE_REGISTERED"]),
        "source": env["SCALE_CORPUS_SOURCE"],
        "preparation": env["SCALE_CORPUS_PREPARATION"],
        "fileCreationMs": int(env["SCALE_CREATE_MS"]),
    },
    "daemonStartMs": int(env["SCALE_START_MS"]),
    "indexReadyPollMs": int(env["SCALE_READY_MS"]),
    "rebuild": json.loads(env["SCALE_REBUILD_JSON"]),
    "export": {
        "command": "grain --data-dir <path> backup export --out <path>",
        "exitCode": int(env["SCALE_EXPORT_CODE"]),
        "durationMs": int(env["SCALE_EXPORT_MS"]),
        "errorCode": env["SCALE_ERROR_CODE"] or None,
        "ipcErrorCode": env["SCALE_IPC_ERROR_CODE"] or None,
        "contextReason": env["SCALE_IPC_REASON"] or None,
        "errorReasonSource": "IPC backup.export structured error (CLI human output does not print data.context.reason)",
        "outputCreated": env["SCALE_OUTPUT_CREATED"] == "true",
        "tempFileResidue": int(env["SCALE_TEMP_RESIDUE"]),
        "expected": "E_INVALID with context.reason=size_limit and zero writes (§6.8 file count ≤20000)",
        "matchedExpectation": expected,
        "busyRetries": int(env["SCALE_BUSY_RETRIES"]),
        "busyWaitMs": int(env["SCALE_BUSY_WAIT_MS"]),
        "stderr": env["SCALE_EXPORT_OUTPUT"].strip(),
    },
    "daemonRssBytes": {
        "beforeExport": int(env["SCALE_RSS_BEFORE"]),
        "afterRebuild": int(env["SCALE_RSS_AFTER_REBUILD"]),
        "afterExport": int(env["SCALE_RSS_AFTER_EXPORT"]),
        "note": "VmRSS of the isolated daemon process (temp data dir on ext4); the CLI process only sends the "
                "IPC request, so the CLI RSS is not the export working set",
    },
    "scopeNote": "whole-vault export of 50k notes cannot succeed by design; no limit was relaxed. "
                 "A ≤20000-file successful export is covered by the e2e suite.",
}
with open(sys.argv[1], "w", encoding="utf-8") as handle:
    handle.write(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
print(f"scale-50k: notes={env['SCALE_NOTES']} registered={env['SCALE_REGISTERED']} "
      f"export exit={env['SCALE_EXPORT_CODE']} duration={env['SCALE_EXPORT_MS']}ms size_limit zero-write = {expected}")
if not expected:
    sys.exit(1)
PY
    scale_status=$?
    if [[ $scale_status -ne 0 ]]; then
        echo "50k observation did not match the expected E_INVALID/size_limit zero-write result" >&2
        exit 1
    fi
fi

if [[ "$KEEP_WORK_ROOT" != "1" ]]; then
    rm -rf "$WORK_ROOT"
fi
echo "p2-backup-export evidence written to $OUT_DIR"
