#!/usr/bin/env bash
# §9.1 daemon 50k steady-state RSS evidence — Linux/WSL2 (ext4).
#
# Reproducible order (also recorded in the output JSON "steps"):
#   1. temp data dir on ext4 (/root/...), settings.json with an idle daemon.port
#      and daemon.startTimeoutSeconds=300;
#   2. deterministic 50k synthetic corpus (notes/**/note-NNNNN.md, ~600 B);
#   3. `grain daemon start` (background daemon, waits /health.ready);
#      recovery + startup reconcile scans the 50k unregistered files first;
#   4. `grain index rebuild --accept-external` adopts the files and builds the
#      design-schema generation (retried while the startup maintenance gate holds);
#   5. stable 2 s -> RSS samples; 20 `notes search` queries; stable 2 s -> RSS samples;
#   6. `grain daemon stop`.
#
# RSS: /proc/<pid>/status VmRSS / VmHWM / VmPeak (§9.3 platform method).
#
# IPC note: the CLI long call is expected to complete on its own now that the
# global 300 s read timeout was removed from crates/grain-core/src/ipc_client.rs
# (§7.4: long tasks have no global request timeout). The daemon side is still
# observed through `index status`, and the CLI's own exit code / wall time is
# recorded as-is so a regression to the timeout behaviour stays visible.
#
# Usage: bash run-rss-linux.sh [docs] [data-dir] [port]
set -euo pipefail

REPO="${GRAIN_BENCH_REPO:-/root/grain-bench}"
DOCS="${1:-50000}"
DATA_DIR="${2:-/root/grain-rss-50k}"
PORT="${3:-0}"
OUT_WIN="/mnt/e/M/Rust/grain/preflight/results/p0/bench"
OUT_LINUX="/root/grain-rss-results"
LOG_DIR="$OUT_WIN/logs"
EXE="$REPO/target/release/grain"
TMP_ROOT="/root/grain-bench-tmp"
SCRIPT_START_NS="$(date +%s%N)"

export PATH="/root/.cargo/bin:$PATH"
export TMPDIR="$TMP_ROOT"
mkdir -p "$OUT_WIN" "$OUT_LINUX" "$LOG_DIR" "$TMP_ROOT" "$DATA_DIR"
[ -x "$EXE" ] || { echo "release binary missing: $EXE" >&2; exit 1; }

RESULT_PATH="$OUT_LINUX/rss-50k-linux.json"
RUN_LOG="$LOG_DIR/rss-50k-linux.log"
: > "$RUN_LOG"
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$RUN_LOG"; }

# Free port (bind :0, print chosen port) — epoll/tcp only, no race concern for a temp run.
choose_port() {
  python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()
PY
}
if [ "$PORT" = "0" ]; then PORT="$(choose_port)"; fi

log "data dir: $DATA_DIR"
log "settings: $DATA_DIR/.grain/settings.json (daemon.port=$PORT, startTimeoutSeconds=300)"
mkdir -p "$DATA_DIR/.grain"
# §4.x: grain refuses a data-dir `.grain` that is group/world accessible; the
# benchmark script creates the dir before the daemon does, so enforce 0700 here
# (otherwise `daemon start` fails with E_IO permissions_not_private on 0755).
chmod 700 "$DATA_DIR/.grain"
cat > "$DATA_DIR/.grain/settings.json" <<JSON
{"v":1,"values":{"daemon.port":$PORT,"daemon.startTimeoutSeconds":300}}
JSON

# Stop any daemon already bound to this temp data dir (idempotent) for reproducibility.
"$EXE" --data-dir "$DATA_DIR" daemon stop >/dev/null 2>&1 || true
sleep 0.5

# --- deterministic corpus -----------------------------------------------------
if [ ! -d "$DATA_DIR/notes" ] || [ "$(find "$DATA_DIR/notes" -name 'note-*.md' | wc -l)" -ne "$DOCS" ]; then
  log "generating $DOCS notes..."
  bash "$(dirname "$0")/gen-50k.sh" "$DATA_DIR" "$DOCS" 20261205 > "$LOG_DIR/gen-50k-linux.log"
fi
NOTE_COUNT="$(find "$DATA_DIR/notes" -name '*.md' | wc -l)"
CORPUS_BYTES="$(find "$DATA_DIR/notes" -name '*.md' -printf '%s\n' | awk '{s+=$1} END {print s+0}')"
log "corpus: $NOTE_COUNT notes, $CORPUS_BYTES bytes"
[ "$NOTE_COUNT" -eq "$DOCS" ] || { echo "corpus has $NOTE_COUNT notes, expected $DOCS" >&2; exit 1; }

# --- start daemon -------------------------------------------------------------
log "starting daemon..."
START_MS="$(date +%s%N)"
set +e
START_OUT="$("$EXE" --data-dir "$DATA_DIR" daemon start 2>&1)"
START_CODE=$?
set -e
START_ELAPSED_MS=$(( ($(date +%s%N) - START_MS) / 1000000 ))
log "daemon start exit=$START_CODE elapsed=${START_ELAPSED_MS}ms: $(echo "$START_OUT" | tr '\n' ' ')"
[ "$START_CODE" -eq 0 ] || { echo "daemon start failed: $START_OUT" >&2; exit 1; }

DAEMON_JSON="$DATA_DIR/.grain/daemon.json"
PID="$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("pid"))' "$DAEMON_JSON")"
DPORT="$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("port"))' "$DAEMON_JSON")"
[ -n "$PID" ] && [ "$PID" != "None" ] || { echo "daemon pid missing after start" >&2; exit 1; }
log "daemon pid=$PID port=$DPORT"
HEALTH="$(python3 - "$DPORT" <<'PY'
import json, sys, urllib.request
print(json.dumps(json.load(urllib.request.urlopen(f"http://127.0.0.1:{sys.argv[1]}/health", timeout=10)), ensure_ascii=False))
PY
)"
log "health: $HEALTH"

# --- wait for startup reconcile (unindexedCount = docs) ----------------------
# `daemon start` returns when /health.ready flips, but startup reconciliation (the
# scan of the 50k unregistered files) runs right after. Wait for the full health
# snapshot (unindexedCount == DOCS) so the rebuild is not raced against the gate.
RECONCILE_MS="$(date +%s%N)"
STATUS_JSON=""
for _ in $(seq 1 360); do
  STATUS_JSON="$("$EXE" --data-dir "$DATA_DIR" index status --json 2>/dev/null || true)"
  if echo "$STATUS_JSON" | python3 -c 'import json,sys; r=json.load(sys.stdin); sys.exit(0 if r["unindexedCount"]=='"$DOCS"' else 1)' 2>/dev/null; then break; fi
  sleep 0.5
done
RECONCILE_ELAPSED_MS=$(( ($(date +%s%N) - RECONCILE_MS) / 1000000 ))
[ -n "$STATUS_JSON" ] || { echo "index status never became readable" >&2; exit 1; }
log "startup reconcile status: $(echo "$STATUS_JSON" | python3 -c 'import json,sys; r=json.load(sys.stdin); print("initialized=%s unindexed=%s indexReady=%s state=%s" % (r["initialized"], r["unindexedCount"], r["indexReady"], r["state"]))') elapsed=${RECONCILE_ELAPSED_MS}ms"

# --- rebuild --accept-external (background CLI + daemon completion poll) ------
# The IPC client no longer has a global read timeout (fixed 2026-12-05, §7.4), so
# the CLI call is expected to run to completion. Completion is still observed via
# `index status` so this evidence does not depend on the CLI's own reporting; the
# CLI exit code / wall time are recorded as-is.
REBUILD_LOG="$LOG_DIR/rebuild-accept-external-linux.log"
: > "$REBUILD_LOG"
REBUILD_CLI_EXIT=""
REBUILD_CLI_WALL_MS=""
REBUILD_COMPLETION_MS=""
REBUILD_ATTEMPTS=0
REBUILD_OK=0
REBUILD_PID=""
WAITING_FOR_DAEMON=0
REBUILD_PHASE_START_NS="$(date +%s%N)"
for _ in $(seq 1 1800); do
  STATUS_JSON="$("$EXE" --data-dir "$DATA_DIR" index status --json 2>/dev/null || true)"
  if echo "$STATUS_JSON" | python3 -c 'import json,sys; r=json.load(sys.stdin); sys.exit(0 if (r["indexReady"] and r["rowCount"]=='"$DOCS"' and r["unindexedCount"]==0) else 1)' 2>/dev/null; then
    REBUILD_OK=1
    REBUILD_COMPLETION_MS=$(( ($(date +%s%N) - REBUILD_PHASE_START_NS) / 1000000 ))
    break
  fi
  if [ -n "$REBUILD_PID" ] && ! kill -0 "$REBUILD_PID" 2>/dev/null; then
    set +e; wait "$REBUILD_PID"; REBUILD_CLI_EXIT=$?; set -e
    REBUILD_CLI_WALL_MS=$(( ($(date +%s%N) - REBUILD_PHASE_START_NS) / 1000000 ))
    REBUILD_PID=""
    if grep -q 'E_CONFLICT' "$REBUILD_LOG" 2>/dev/null; then log "rebuild reported E_CONFLICT; stopping"; break; fi
    if [ "$REBUILD_CLI_WALL_MS" -ge 290000 ]; then
      log "rebuild CLI still hit/exceeded ~300 s wall time; waiting for the daemon-side rebuild to complete"
      WAITING_FOR_DAEMON=1
    fi
  fi
  if [ -z "$REBUILD_PID" ] && [ "$WAITING_FOR_DAEMON" -eq 0 ] && [ "$REBUILD_OK" -eq 0 ] && [ "$REBUILD_ATTEMPTS" -lt 10 ]; then
    REBUILD_ATTEMPTS=$((REBUILD_ATTEMPTS + 1))
    "$EXE" --data-dir "$DATA_DIR" index rebuild --accept-external > "$REBUILD_LOG" 2>&1 &
    REBUILD_PID=$!
    log "rebuild attempt $REBUILD_ATTEMPTS started (pid $REBUILD_PID)"
  fi
  sleep 1
done
# Give a still-running CLI a moment to report its own outcome, then stop waiting.
if [ -n "$REBUILD_PID" ] && kill -0 "$REBUILD_PID" 2>/dev/null; then
  for _ in $(seq 1 30); do kill -0 "$REBUILD_PID" 2>/dev/null || break; sleep 1; done
fi
if [ -n "$REBUILD_PID" ] && kill -0 "$REBUILD_PID" 2>/dev/null; then
  REBUILD_CLI_WALL_MS=$(( ($(date +%s%N) - REBUILD_PHASE_START_NS) / 1000000 ))
  kill "$REBUILD_PID" 2>/dev/null || true
  wait "$REBUILD_PID" 2>/dev/null || true
  REBUILD_CLI_EXIT="killed_after_daemon_completion"
  log "rebuild CLI still running after daemon completion; terminated (recorded)"
elif [ -n "$REBUILD_PID" ]; then
  set +e; wait "$REBUILD_PID"; REBUILD_CLI_EXIT=$?; set -e
  REBUILD_CLI_WALL_MS=$(( ($(date +%s%N) - REBUILD_PHASE_START_NS) / 1000000 ))
  REBUILD_PID=""
fi
REBUILD_ELAPSED_MS=$(( ($(date +%s%N) - REBUILD_PHASE_START_NS) / 1000000 ))
REBUILD_OUT="$(cat "$REBUILD_LOG" 2>/dev/null || true)"
SERVER_DURATION_MS="$(echo "$REBUILD_OUT" | grep -o 'durationMs=[0-9]*' | head -1 | cut -d= -f2 || true)"
REBUILD_ROWS="$(echo "$REBUILD_OUT" | grep -o 'rows=[0-9]*' | head -1 | cut -d= -f2 || true)"
ACCEPTED_COUNT="$(echo "$REBUILD_OUT" | grep -o '已接受外部修改 [0-9]* 项' | grep -o '[0-9]*' | head -1 || true)"
ACCEPTED_COUNT="${ACCEPTED_COUNT:-0}"
if [ "$REBUILD_OK" -eq 1 ] && [ "${REBUILD_CLI_EXIT:-}" = "0" ] && [ "${REBUILD_CLI_WALL_MS:-0}" -lt 290000 ]; then
  IPC_LONG_CALL_NOTE="CLI completed the long adopt+rebuild call by itself in ${REBUILD_CLI_WALL_MS} ms with exit code 0 (no 300 s global read timeout in the fixed client)."
elif [ "$REBUILD_OK" -eq 1 ]; then
  IPC_LONG_CALL_NOTE="daemon-side rebuild converged; CLI outcome: exit=${REBUILD_CLI_EXIT:-unknown}/wall=${REBUILD_CLI_WALL_MS:-unknown} ms (recorded as-is; see limitations)."
else
  IPC_LONG_CALL_NOTE="rebuild did not converge within the script budget."
fi
log "rebuild ok=$REBUILD_OK attempts=$REBUILD_ATTEMPTS cliExit=${REBUILD_CLI_EXIT:-none} cliWall=${REBUILD_CLI_WALL_MS:-}ms daemonCompletion=${REBUILD_COMPLETION_MS:-}ms accepted=$ACCEPTED_COUNT rows=$REBUILD_ROWS serverDurationMs=$SERVER_DURATION_MS"
log "ipc long call: $IPC_LONG_CALL_NOTE"

READY_MS="$(date +%s%N)"
STATUS_JSON="$("$EXE" --data-dir "$DATA_DIR" index status --json 2>/dev/null || true)"
READY_ELAPSED_MS=$(( ($(date +%s%N) - READY_MS) / 1000000 ))
log "index after rebuild: $(echo "$STATUS_JSON" | python3 -c 'import json,sys; r=json.load(sys.stdin); print("rows=%s indexReady=%s unindexed=%s segments=%s state=%s" % (r["rowCount"], r["indexReady"], r["unindexedCount"], r["segments"], r["state"]))') waited=${READY_ELAPSED_MS}ms"
[ "$REBUILD_OK" -eq 1 ] || { echo "index rebuild did not converge to $DOCS docs" >&2; exit 1; }

# --- RSS sampling helpers -----------------------------------------------------
read_proc_kb() { # read_proc_kb <pid> <field> -> kB
  awk -v key="$2" '$1==key":" {print $2; exit}' "/proc/$1/status"
}
sample_rss() { # sample_rss <phase> -> json line
  local phase="$1"
  local vm_rss vm_hwm vm_peak rss_anon rss_file
  vm_rss="$(read_proc_kb "$PID" VmRSS)"; vm_hwm="$(read_proc_kb "$PID" VmHWM)"
  vm_peak="$(read_proc_kb "$PID" VmPeak)"; rss_anon="$(read_proc_kb "$PID" RssAnon)"
  rss_file="$(read_proc_kb "$PID" RssFile)"
  python3 - "$phase" "${vm_rss:-0}" "${vm_hwm:-0}" "${vm_peak:-0}" "${rss_anon:-0}" "${rss_file:-0}" <<'PY'
import json, sys, datetime
phase, vm_rss, vm_hwm, vm_peak, anon, f = sys.argv[1:7]
print(json.dumps({
    "phase": phase,
    "at": datetime.datetime.now().astimezone().isoformat(),
    "vmRssKb": int(vm_rss), "vmRssMb": round(int(vm_rss)/1024, 2),
    "vmHwmKb": int(vm_hwm), "vmHwmMb": round(int(vm_hwm)/1024, 2),
    "vmPeakKb": int(vm_peak), "vmPeakMb": round(int(vm_peak)/1024, 2),
    "rssAnonKb": int(anon), "rssFileKb": int(f),
}, ensure_ascii=False))
PY
}
measure_steady() { # measure_steady <phase-prefix> -> json object {phase,samples,steady*}
  local prefix="$1"
  sleep 2
  local samples=()
  for i in 1 2 3; do
    samples+=("$(sample_rss "$prefix/sample$i")")
    [ "$i" -lt 3 ] && sleep 1
  done
  python3 - "$prefix" "${samples[@]}" <<'PY'
import json, sys, statistics
phase, samples = sys.argv[1], [json.loads(s) for s in sys.argv[2:]]
rss = sorted(s["vmRssMb"] for s in samples)
anon = sorted(s["rssAnonKb"] for s in samples)
out = {
    "phase": phase,
    "samples": samples,
    "vmRssMedianMb": statistics.median(rss),
    "vmRssMaxMb": max(rss),
    "rssAnonMedianKb": statistics.median(anon),
}
print(json.dumps(out, ensure_ascii=False))
PY
}

PRE_QUERY_JSON="$(measure_steady "post-rebuild-steady")"
log "RSS post-rebuild steady: $(echo "$PRE_QUERY_JSON" | python3 -c 'import json,sys; r=json.load(sys.stdin); print("vmRssMedian=%sMB" % r["vmRssMedianMb"])')"

# --- 20 queries ---------------------------------------------------------------
QUERIES=("连接" "数据库连接" "缓存穿透" "链路追踪" "throughput" "GetNamedSecurityInfo" "kb_store" "v1.2.3" "GORM连接池" "HTTP/2")
QUERY_RESULTS="$OUT_LINUX/linux-query-results.jsonl"
: > "$QUERY_RESULTS"
QUERY_TOTAL_MS=0
log "running 20 notes search queries (2 x 10)..."
for round in 1 2; do
  for query in "${QUERIES[@]}"; do
    Q_START="$(date +%s%N)"
    set +e
    Q_OUT="$("$EXE" --data-dir "$DATA_DIR" notes search "$query" --limit 20 --json 2>/dev/null)"
    Q_CODE=$?
    set -e
    Q_MS=$(( ($(date +%s%N) - Q_START) / 1000000 ))
    QUERY_TOTAL_MS=$((QUERY_TOTAL_MS + Q_MS))
    Q_HITS="$(printf '%s' "$Q_OUT" | python3 -c 'import json,sys
try:
    v = json.load(sys.stdin).get("totalHits")
    print(v if v is not None else "")
except Exception:
    print("")' 2>/dev/null || true)"
    python3 - "$round" "$query" "$Q_CODE" "$Q_MS" "${Q_HITS:-}" <<'PY' >> "$QUERY_RESULTS"
import json, sys
round_, query, code, ms, hits = sys.argv[1:6]
print(json.dumps({
    "round": int(round_), "query": query, "exitCode": int(code), "wallMs": int(ms),
    "totalHits": int(hits) if hits not in ("", "None") else None,
}, ensure_ascii=False))
PY
  done
done
log "queries: ran $(wc -l < "$QUERY_RESULTS") (query wall total ${QUERY_TOTAL_MS}ms)"

POST_QUERY_JSON="$(measure_steady "post-query-steady")"
log "RSS post-query steady: $(echo "$POST_QUERY_JSON" | python3 -c 'import json,sys; r=json.load(sys.stdin); print("vmRssMedian=%sMB rssAnonMedianKb=%s" % (r["vmRssMedianMb"], r["rssAnonMedianKb"]))')"

# --- sizes / index metrics ----------------------------------------------------
INDEX_ROOT="$DATA_DIR/.grain/index"
AUTH_ROOT="$DATA_DIR/.grain/authority"
INDEX_ALL_BYTES="$(du -sb "$INDEX_ROOT" 2>/dev/null | cut -f1 || echo 0)"
AUTH_BYTES="$(du -sb "$AUTH_ROOT" 2>/dev/null | cut -f1 || echo 0)"
CURRENT_GEN="$(cat "$INDEX_ROOT/current" 2>/dev/null | tr -d '[:space:]' || true)"
TANTIVY_BYTES=0; SIDECAR_BYTES=0
if [ -n "$CURRENT_GEN" ] && [ -d "$INDEX_ROOT/$CURRENT_GEN/tantivy" ]; then
  TANTIVY_BYTES="$(du -sb "$INDEX_ROOT/$CURRENT_GEN/tantivy" | cut -f1)"
fi
[ -n "$CURRENT_GEN" ] && [ -f "$INDEX_ROOT/$CURRENT_GEN/meta.db" ] && SIDECAR_BYTES="$(stat -c %s "$INDEX_ROOT/$CURRENT_GEN/meta.db")"
OBJECTS_BYTES="$(du -sb "$AUTH_ROOT/objects" 2>/dev/null | cut -f1 || echo 0)"

# Effective log-rotation threshold (daemon is running here; CLI reads settings via IPC).
LOG_MAX_BYTES="$("$EXE" --data-dir "$DATA_DIR" settings get daemon.logMaxBytes 2>/dev/null | tr -dc '0-9' | head -c 16 || true)"
[ -n "$LOG_MAX_BYTES" ] || LOG_MAX_BYTES=unknown

# --- stop daemon --------------------------------------------------------------
STOP_MS="$(date +%s%N)"
set +e
STOP_OUT="$("$EXE" --data-dir "$DATA_DIR" daemon stop 2>&1 || true)"
STOP_CODE=$?
set -e
STOP_ELAPSED_MS=$(( ($(date +%s%N) - STOP_MS) / 1000000 ))
STOPPED=false
for _ in $(seq 1 50); do
  if [ ! -d "/proc/$PID" ]; then STOPPED=true; break; fi
  sleep 0.2
done
# Python-friendly boolean for the JSON builder heredoc (`true`/`false` are not
# Python literals; note the heredoc is unquoted so shell expands these).
STOPPED_PY=False
[ "$STOPPED" = "true" ] && STOPPED_PY=True
log "daemon stop exit=$STOP_CODE processExited=$STOPPED"

# --- daemon.log rotation / event-flood metrics (measured after the daemon exits) ---
sleep 0.5
LOG_STATS_FILE="$TMP_ROOT/rss-linux-log-stats.json"
python3 - "$DATA_DIR/.grain" "$LOG_STATS_FILE" <<'PY'
import json, os, re, sys, glob
grain_dir, out = sys.argv[1], sys.argv[2]
files = []
total = 0
largest = 0
counts = {}
for path in sorted(glob.glob(os.path.join(grain_dir, "daemon.log*"))):
    try:
        size = os.path.getsize(path)
        with open(path, "rb") as f:
            data = f.read()
    except OSError:
        size, data = 0, b""
    files.append({"name": os.path.basename(path), "bytes": size})
    total += size
    largest = max(largest, size)
    for m in re.finditer(rb'"event":"([a-z_.]+)"', data):
        key = m.group(1).decode()
        counts[key] = counts.get(key, 0) + 1
json.dump({
    "files": files,
    "totalBytes": total,
    "largestFileBytes": largest,
    "eventCounts": dict(sorted(counts.items())),
    "watchOverflowEvents": counts.get("watch.overflow", 0),
    "reconcileUnregisteredEvents": counts.get("reconcile.unregistered", 0),
    "note": "filesystem-measured .grain/daemon.log* after the round; rotation policy daemon.logMaxBytes (default 10 MiB) x daemon.logKeepFiles (default 5)",
}, open(out, "w", encoding="utf-8"), ensure_ascii=False, indent=2)
print("daemon.log stats:", out, "totalBytes=", total, "events=", json.dumps(counts, ensure_ascii=False))
PY

TOTAL_ELAPSED_MS=$(( ($(date +%s%N) - SCRIPT_START_NS) / 1000000 ))
PHASE_SUM_MS=$(( START_ELAPSED_MS + RECONCILE_ELAPSED_MS + REBUILD_ELAPSED_MS + READY_ELAPSED_MS + QUERY_TOTAL_MS + STOP_ELAPSED_MS ))

python3 - "$RESULT_PATH" <<PYEOF
import json, subprocess, sys, datetime

def sh(cmd):
    try:
        return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()
    except Exception as e:
        return f"unknown ({e})"

result_path = sys.argv[1]
pre = json.loads('''$PRE_QUERY_JSON''')
post = json.loads('''$POST_QUERY_JSON''')
status = json.loads('''$STATUS_JSON''')
queries = [json.loads(line) for line in open("$QUERY_RESULTS", encoding="utf-8") if line.strip()]
log_stats = json.load(open("$LOG_STATS_FILE", encoding="utf-8"))
log_max = int("$LOG_MAX_BYTES") if "$LOG_MAX_BYTES".isdigit() else None
log_stats["maxBytesSetting"] = log_max
log_stats["keepFilesSetting"] = 5
log_stats["largestFileWithinMaxSetting"] = (log_stats["largestFileBytes"] <= log_max) if log_max else None
log_stats["eventFloodDetected"] = log_stats["watchOverflowEvents"] > 0
log_stats["note"] = "daemon.log* measured after the daemon stopped; watchOverflowEvents>0 or log growth beyond daemon.logMaxBytes x keepFiles indicates a watcher/logging feedback loop"
steps = [
    {"name": "daemon start", "command": "grain --data-dir <tmp> daemon start", "elapsedMs": $START_ELAPSED_MS, "ok": $START_CODE==0, "output": """$START_OUT"""},
    {"name": "wait for index status (startup reconcile visible)", "command": "grain --data-dir <tmp> index status --json", "elapsedMs": $RECONCILE_ELAPSED_MS, "ok": True, "unindexedCount": $DOCS},
    {"name": "index rebuild --accept-external (background CLI + daemon-completion poll)", "command": "grain --data-dir <tmp> index rebuild --accept-external", "elapsedMs": $REBUILD_ELAPSED_MS, "ok": $REBUILD_OK==1, "attempts": $REBUILD_ATTEMPTS, "cliExitCode": "${REBUILD_CLI_EXIT}", "cliWallMs": "${REBUILD_CLI_WALL_MS}", "daemonCompletionMs": "${REBUILD_COMPLETION_MS}", "acceptedCount": $ACCEPTED_COUNT, "rows": int("$REBUILD_ROWS") if "${REBUILD_ROWS}" else None, "serverDurationMs": int("$SERVER_DURATION_MS") if "${SERVER_DURATION_MS}" else None, "log": "logs/rebuild-accept-external-linux.log", "note": "$IPC_LONG_CALL_NOTE"},
    {"name": "wait for index ready (rows=docs)", "command": "grain --data-dir <tmp> index status --json", "elapsedMs": $READY_ELAPSED_MS, "ok": bool(status["indexReady"] and status["rowCount"]==$DOCS)},
    {"name": "20 notes search queries", "command": "grain --data-dir <tmp> notes search <q> --limit 20 --json", "elapsedMs": $QUERY_TOTAL_MS, "ok": all(q["exitCode"]==0 for q in queries)},
    {"name": "daemon stop", "command": "grain --data-dir <tmp> daemon stop", "elapsedMs": $STOP_ELAPSED_MS, "ok": $STOPPED_PY, "exitCode": $STOP_CODE},
]
result = {
    "v": 1,
    "kind": "daemon-50k-rss",
    "platform": "linux-wsl2",
    "status": "ok" if ($REBUILD_OK==1 and status["indexReady"] and $STOPPED_PY) else "failed",
    "statusSemantics": "ok = full-flow run completed (adoption/rebuild converged, steady RSS sampled, 20 queries answered, daemon stopped).",
    "os": sh("uname -a"),
    "cpu": sh("grep -m1 'model name' /proc/cpuinfo | cut -d: -f2").strip(),
    "logicalCpus": int(sh("nproc") or 0),
    "rustc": sh("/root/.cargo/bin/rustc --version"),
    "kernel": sh("uname -r"),
    "filesystem": sh("df -T $DATA_DIR | tail -1"),
    "binary": "$EXE",
    "binaryBytes": int(sh("stat -c %s $EXE") or 0),
    "binaryTimestamp": sh("stat -c %y $EXE"),
    "dataDir": "$DATA_DIR",
    "generatedAt": datetime.datetime.now().astimezone().isoformat(),
    "totalWallMs": $TOTAL_ELAPSED_MS,
    "measuredPhasesSumMs": $PHASE_SUM_MS,
    "corpus": {
        "docs": $DOCS,
        "notesOnDisk": $NOTE_COUNT,
        "corpusBytes": $CORPUS_BYTES,
        "bytesPerNote": round($CORPUS_BYTES / $DOCS, 1),
        "synthetic": True,
        "generator": "preflight/p0-bench/gen-50k.sh",
        "shape": "notes/<project>/<year>/<month>/note-NNNNN.md, ~600 B, CJK+ASCII frontmatter+body (deterministic LCG)"
    },
    "settings": {"path": "$DATA_DIR/.grain/settings.json", "daemonPort": $PORT, "daemonStartTimeoutSeconds": 300},
    "daemon": {"pid": $PID, "record": json.load(open("$DAEMON_JSON")), "health": json.loads('''$HEALTH''')},
    "rssMeasurement": {
        "method": "Linux /proc/<pid>/status VmRSS/VmHWM/VmPeak (and RssAnon/RssFile), §9.3 platform method",
        "samplingCmd": "awk '\$1==\"VmRSS:\" {print \$2}' /proc/<pid>/status; same for VmHWM/VmPeak/RssAnon/RssFile",
        "steadyRule": "ready + 2 s settle, then 3 samples 1 s apart; median reported (§9.1 steady-state definition)",
        "postRebuild": pre,
        "postQuery": post,
        "steadyVmRssMb": post["vmRssMedianMb"],
        "steadyVmRssMaxMb": post["vmRssMaxMb"],
        "steadyRssAnonKb": post["rssAnonMedianKb"],
        "peakVmHwmMb": post["samples"][-1]["vmHwmMb"],
        "vmPeakMb": post["samples"][-1]["vmPeakMb"],
        "note": "VmHWM/VmPeak cover the whole process lifetime (including the in-process index rebuild) and are not the steady-state budget; steady samples are taken after rebuild + queries settled. VmRSS includes mmap'd Tantivy index pages (§9.4: RSS is not the index size)."
    },
    "index": {
        "rows": status["rowCount"],
        "segments": status["segments"],
        "indexReady": status["indexReady"],
        "state": status["state"],
        "generation": "$CURRENT_GEN",
        "tantivyBytes": int("$TANTIVY_BYTES" or 0),
        "sidecarBytes": int("$SIDECAR_BYTES" or 0),
        "indexTotalBytes": int("$TANTIVY_BYTES" or 0) + int("$SIDECAR_BYTES" or 0),
        "corpusBytes": $CORPUS_BYTES,
        "indexTotalRatio": round((int("$TANTIVY_BYTES" or 0) + int("$SIDECAR_BYTES" or 0)) / $CORPUS_BYTES, 4) if $CORPUS_BYTES else 0,
        "indexDirBytesAllGenerations": int("$INDEX_ALL_BYTES" or 0),
        "authorityDirBytes": int("$AUTH_BYTES" or 0),
        "objectsBytes": int("$OBJECTS_BYTES" or 0),
        "note": "indexTotalBytes = index/<current>/tantivy + index/<current>/meta.db (same split as grain bench sidecarBytes/indexTotalBytes, §9.1); filesystem-measured, no estimation"
    },
    "queries": {
        "stats": {
            "count": len(queries),
            "wallMinMs": min((q["wallMs"] for q in queries), default=0),
            "wallP50Ms": sorted(q["wallMs"] for q in queries)[len(queries)//2] if queries else 0,
            "wallMaxMs": max((q["wallMs"] for q in queries), default=0),
            "note": "CLI wall time per query (process spawn + IPC + search); §9.1 p95 is a daemon-internal measure, so these numbers are NOT comparable to it."
        },
        "results": queries
    },
    "daemonLog": log_stats,
    "ipc": {
        "longCallNote": "$IPC_LONG_CALL_NOTE",
        "cliExitCode": "${REBUILD_CLI_EXIT}",
        "cliWallMs": "${REBUILD_CLI_WALL_MS}",
        "daemonCompletionMs": "${REBUILD_COMPLETION_MS}",
        "clientFix": "crates/grain-core/src/ipc_client.rs global 300 s read timeout removed (2026-12-05); §7.4 long tasks have no global request timeout"
    },
    "steps": steps,
    "limitations": [
        "Synthetic 50k corpus (uniform ~600 B notes, small vocabulary, no deletes/updates/tombstones, no 8 MiB bodies): absolute latency is optimistic vs. real notes (§9.4 caveat R10).",
        "Single run per platform (not a 3-run median); RSS can vary with allocator state and page-cache warmth.",
        "VmRSS includes page-cache-backed mmap of the Tantivy index; it is not directly comparable to the index size.",
        "The binary is a release build built in this WSL2 copy of the repository; WSL2 vCPU count/resources differ from native Windows (4 vCPU here vs 16 on Windows).",
        "Query wall times include CLI process spawn and IPC and are not §9.1 daemon-internal p95.",
        "This run is a full-flow run (adoption + rebuild) rather than a pure steady-state restart: the daemon process lifetime includes the rebuild, so peak VmHWM/VmPeak is a rebuild-inclusive upper bound, not the steady-state budget."
    ]
}
with open(result_path, "w", encoding="utf-8") as f:
    json.dump(result, f, ensure_ascii=False, indent=2)
print("wrote", result_path)
print("RESULT linux: status=%s steadyVmRss=%sMB anon=%skB peakVmHwm=%sMB docs=%s indexTotalRatio=%s rows=%s cliExit=%s cliWall=%sms" % (
    result["status"], result["rssMeasurement"]["steadyVmRssMb"], result["rssMeasurement"]["steadyRssAnonKb"],
    result["rssMeasurement"]["peakVmHwmMb"], $DOCS, result["index"]["indexTotalRatio"], status["rowCount"],
    "${REBUILD_CLI_EXIT}", "${REBUILD_CLI_WALL_MS}"))
PYEOF

cp "$RESULT_PATH" "$OUT_WIN/rss-50k-linux.json"
cp "$RUN_LOG" "$LOG_DIR/rss-50k-linux.log" 2>/dev/null || true
if [ "$REBUILD_OK" -ne 1 ] || [ "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["status"])' "$RESULT_PATH")" != "ok" ]; then
  echo "run status is not ok; see $RESULT_PATH" >&2
  exit 1
fi
