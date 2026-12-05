#!/usr/bin/env bash
# §9.1 daemon 50k steady-state RSS — Linux/WSL2 (ext4), measurement-only rerun.
#
# Purpose: like preflight/p0-bench/measure-rss-windows.ps1 on Windows, this script
# measures steady-state RSS of a **restarted** daemon on an already-built 50k index:
# no adoption, no rebuild, so the process peak does not include the in-process
# rebuild. It exists because the full-flow run (run-rss-linux.sh) keeps the rebuild
# in the same process lifetime, which inflates VmHWM/VmPeak and (with glibc arena
# retention) can leave post-rebuild VmRSS much higher than a long-running daemon.
#
# It preserves the previous full-flow result under history.previousRun (the history
# file is read, never rewritten). All sampled numbers come from real command output.
#
# Usage: bash measure-rss-linux.sh [data-dir] [out-file] [history-file]
set -euo pipefail

REPO="${GRAIN_BENCH_REPO:-/root/grain-bench}"
DATA_DIR="${1:-/root/grain-rss-50k}"
OUT_FILE="${2:-/root/grain-rss-results/rss-50k-linux-restart.json}"
HISTORY_FILE="${3:-/root/grain-rss-results/rss-50k-linux.json}"
DOCS="${DOCS:-50000}"
OUT_WIN="/mnt/e/M/Rust/grain/preflight/results/p0/bench"
LOG_DIR="$OUT_WIN/logs"
TMP_ROOT="/root/grain-bench-tmp"
EXE="$REPO/target/release/grain"
SCRIPT_START_NS="$(date +%s%N)"

export PATH="/root/.cargo/bin:$PATH"
export TMPDIR="$TMP_ROOT"
mkdir -p "$(dirname "$OUT_FILE")" "$LOG_DIR" "$TMP_ROOT" "$DATA_DIR"
[ -x "$EXE" ] || { echo "release binary missing: $EXE" >&2; exit 1; }

RUN_LOG="$LOG_DIR/rss-50k-linux-restart.log"
: > "$RUN_LOG"
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$RUN_LOG"; }

choose_port() {
  python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()
PY
}
PORT="$(choose_port)"

# Preserve the previous full-flow result (read-only); never rewrite it.
PREV_FILE="$OUT_FILE.previous.json"
PREV_AVAILABLE=no
if [ -f "$HISTORY_FILE" ]; then
  cp "$HISTORY_FILE" "$PREV_FILE"
  PREV_AVAILABLE=yes
  log "previous full-flow result backed up: $HISTORY_FILE -> $PREV_FILE"
else
  log "history file not found: $HISTORY_FILE (history will be empty)"
fi

if [ "$(find "$DATA_DIR/notes" -name '*.md' | wc -l)" -ne "$DOCS" ]; then
  echo "corpus has $(find "$DATA_DIR/notes" -name '*.md' | wc -l) notes, expected $DOCS" >&2
  exit 1
fi
NOTE_COUNT="$(find "$DATA_DIR/notes" -name '*.md' | wc -l)"
CORPUS_BYTES="$(find "$DATA_DIR/notes" -name '*.md' -printf '%s\n' | awk '{s+=$1} END {print s+0}')"

# Settings: idle port; .grain must be 0700 or grain refuses to start (E_IO).
mkdir -p "$DATA_DIR/.grain"
chmod 700 "$DATA_DIR/.grain"
cat > "$DATA_DIR/.grain/settings.json" <<JSON
{"v":1,"values":{"daemon.port":$PORT,"daemon.startTimeoutSeconds":300}}
JSON
"$EXE" --data-dir "$DATA_DIR" daemon stop >/dev/null 2>&1 || true
sleep 0.5
# Clear daemon logs so this round's log/rotation metrics are isolated (the
# full-flow round already recorded its own daemonLog stats).
rm -f "$DATA_DIR/.grain"/daemon.log* 2>/dev/null || true

log "data dir: $DATA_DIR"
log "starting daemon on the existing indexed 50k corpus (no rebuild this round)..."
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

HEALTH_FILE="$TMP_ROOT/rss-restart-health.json"
python3 - "$DPORT" "$HEALTH_FILE" <<'PY'
import json, sys, urllib.request
data = json.load(urllib.request.urlopen(f"http://127.0.0.1:{sys.argv[1]}/health", timeout=10))
with open(sys.argv[2], "w", encoding="utf-8") as f:
    json.dump(data, f, ensure_ascii=False)
print(json.dumps(data, ensure_ascii=False))
PY

# Verify the pre-built index is active (no adoption/rebuild this round).
VERIFY_MS="$(date +%s%N)"
STATUS_FILE="$TMP_ROOT/rss-restart-status.json"
PREBUILT=0
for _ in $(seq 1 240); do
  "$EXE" --data-dir "$DATA_DIR" index status --json > "$STATUS_FILE" 2>/dev/null || true
  if python3 - "$STATUS_FILE" "$DOCS" <<'PY' 2>/dev/null
import json, sys
r = json.load(open(sys.argv[1], encoding="utf-8"))
sys.exit(0 if (r["indexReady"] and r["rowCount"] == int(sys.argv[2]) and r["unindexedCount"] == 0) else 1)
PY
  then PREBUILT=1; break; fi
  sleep 0.5
done
VERIFY_ELAPSED_MS=$(( ($(date +%s%N) - VERIFY_MS) / 1000000 ))
[ "$PREBUILT" -eq 1 ] || { echo "pre-built 50k index is not active; restart measurement aborted" >&2; exit 1; }
log "index active (no rebuild): $(python3 -c 'import json,sys; r=json.load(open(sys.argv[1])); print("rows=%s indexReady=%s unindexed=%s segments=%s state=%s" % (r["rowCount"], r["indexReady"], r["unindexedCount"], r["segments"], r["state"]))' "$STATUS_FILE")"
# Effective log-rotation threshold (daemon is running here).
LOG_MAX_BYTES="$("$EXE" --data-dir "$DATA_DIR" settings get daemon.logMaxBytes 2>/dev/null | tr -dc '0-9' | head -c 16 || true)"
[ -n "$LOG_MAX_BYTES" ] || LOG_MAX_BYTES=unknown

sample_steady() { # sample_steady <phase-prefix> <samples-file>
  local prefix="$1" file="$2"
  : > "$file"
  sleep 2
  local i at vm_rss vm_hwm vm_peak anon f
  for i in 1 2 3; do
    at="$(date --iso-8601=seconds)"
    vm_rss="$(awk '$1=="VmRSS:" {print $2; exit}' "/proc/$PID/status")"
    vm_hwm="$(awk '$1=="VmHWM:" {print $2; exit}' "/proc/$PID/status")"
    vm_peak="$(awk '$1=="VmPeak:" {print $2; exit}' "/proc/$PID/status")"
    anon="$(awk '$1=="RssAnon:" {print $2; exit}' "/proc/$PID/status")"
    f="$(awk '$1=="RssFile:" {print $2; exit}' "/proc/$PID/status")"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$prefix/sample$i" "$at" "${vm_rss:-0}" "${vm_hwm:-0}" "${vm_peak:-0}" "${anon:-0}" "${f:-0}" >> "$file"
    [ "$i" -lt 3 ] && sleep 1
  done
  return 0
}

PRE_SAMPLES="$TMP_ROOT/rss-restart-pre.tsv"
POST_SAMPLES="$TMP_ROOT/rss-restart-post.tsv"
sample_steady "post-start-steady" "$PRE_SAMPLES"
log "RSS post-start steady: $(awk -F'\t' '{s+=$3} END {printf "vmRssMedian≈%.2fMB (3 samples)\n", s/NR/1024}' "$PRE_SAMPLES")"

QUERIES=("连接" "数据库连接" "缓存穿透" "链路追踪" "throughput" "GetNamedSecurityInfo" "kb_store" "v1.2.3" "GORM连接池" "HTTP/2")
QUERY_FILE="$TMP_ROOT/rss-restart-queries.tsv"
: > "$QUERY_FILE"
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
    printf '%s\t%s\t%s\t%s\t%s\n' "$round" "$query" "$Q_CODE" "$Q_MS" "${Q_HITS:-}" >> "$QUERY_FILE"
  done
done
log "queries: $(wc -l < "$QUERY_FILE") runs, query wall total ${QUERY_TOTAL_MS}ms"

sample_steady "post-query-steady" "$POST_SAMPLES"
log "RSS post-query steady: $(awk -F'\t' '{s+=$3} END {printf "vmRssMedian≈%.2fMB\n", s/NR/1024}' "$POST_SAMPLES")"

# --- index size metrics (filesystem, current generation) ----------------------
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

# --- stop daemon --------------------------------------------------------------
STOP_MS="$(date +%s%N)"
set +e
STOP_OUT="$("$EXE" --data-dir "$DATA_DIR" daemon stop 2>&1 || true)"
STOP_CODE=$?
set -e
STOP_ELAPSED_MS=$(( ($(date +%s%N) - STOP_MS) / 1000000 ))
STOPPED=0
for _ in $(seq 1 50); do
  if [ ! -d "/proc/$PID" ]; then STOPPED=1; break; fi
  sleep 0.2
done
log "daemon stop exit=$STOP_CODE processExited=$STOPPED"

# --- daemon.log rotation / event-flood metrics (measured after the daemon exits) ---
sleep 0.5
LOG_STATS_FILE="$TMP_ROOT/rss-restart-log-stats.json"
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
    "logsClearedAtStart": True,
    "note": "logs were cleared at the start of this restart round; daemon.log* measured after the daemon stopped",
}, open(out, "w", encoding="utf-8"), ensure_ascii=False, indent=2)
print("daemon.log stats:", out, "totalBytes=", total, "events=", json.dumps(counts, ensure_ascii=False))
PY

TOTAL_ELAPSED_MS=$(( ($(date +%s%N) - SCRIPT_START_NS) / 1000000 ))

export EV_OUT_FILE="$OUT_FILE"
export EV_DATA_DIR="$DATA_DIR"
export EV_DOCS="$DOCS"
export EV_NOTE_COUNT="$NOTE_COUNT"
export EV_CORPUS_BYTES="$CORPUS_BYTES"
export EV_PORT="$PORT"
export EV_PID="$PID"
export EV_START_CODE="$START_CODE"
export EV_START_ELAPSED_MS="$START_ELAPSED_MS"
export EV_START_OUT="$START_OUT"
export EV_VERIFY_ELAPSED_MS="$VERIFY_ELAPSED_MS"
export EV_HEALTH_FILE="$HEALTH_FILE"
export EV_DAEMON_JSON="$DAEMON_JSON"
export EV_STATUS_FILE="$STATUS_FILE"
export EV_PRE_SAMPLES="$PRE_SAMPLES"
export EV_POST_SAMPLES="$POST_SAMPLES"
export EV_QUERY_FILE="$QUERY_FILE"
export EV_QUERY_TOTAL_MS="$QUERY_TOTAL_MS"
export EV_CURRENT_GEN="$CURRENT_GEN"
export EV_TANTIVY_BYTES="$TANTIVY_BYTES"
export EV_SIDECAR_BYTES="$SIDECAR_BYTES"
export EV_CORPUS_BYTES="$CORPUS_BYTES"
export EV_INDEX_ALL_BYTES="$INDEX_ALL_BYTES"
export EV_AUTH_BYTES="$AUTH_BYTES"
export EV_OBJECTS_BYTES="$OBJECTS_BYTES"
export EV_STOP_CODE="$STOP_CODE"
export EV_STOPPED="$STOPPED"
export EV_STOP_ELAPSED_MS="$STOP_ELAPSED_MS"
export EV_TOTAL_ELAPSED_MS="$TOTAL_ELAPSED_MS"
export EV_PREV_FILE="$PREV_FILE"
export EV_PREV_AVAILABLE="$PREV_AVAILABLE"
export EV_HISTORY_FILE="$HISTORY_FILE"
export EV_LOG_STATS_FILE="$LOG_STATS_FILE"
export EV_LOG_MAX_BYTES="$LOG_MAX_BYTES"

python3 <<'PY'
import json, os, statistics, subprocess

def env(k, default=""):
    return os.environ.get(k, default)

def sh(cmd):
    try:
        return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()
    except Exception as e:
        return f"unknown ({e})"

def read_samples(path):
    rows = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) != 7:
                continue
            phase, at, vm_rss, vm_hwm, vm_peak, anon, fpages = parts
            rows.append({
                "phase": phase,
                "at": at,
                "vmRssKb": int(vm_rss), "vmRssMb": round(int(vm_rss) / 1024, 2),
                "vmHwmKb": int(vm_hwm), "vmHwmMb": round(int(vm_hwm) / 1024, 2),
                "vmPeakKb": int(vm_peak), "vmPeakMb": round(int(vm_peak) / 1024, 2),
                "rssAnonKb": int(anon), "rssFileKb": int(fpages),
            })
    return rows

def steady(samples):
    rss = sorted(s["vmRssMb"] for s in samples)
    anon = sorted(s["rssAnonKb"] for s in samples)
    return {
        "phase": samples[0]["phase"].rsplit("/", 1)[0] if samples else "",
        "samples": samples,
        "vmRssMedianMb": statistics.median(rss) if rss else None,
        "vmRssMaxMb": max(rss) if rss else None,
        "rssAnonMedianKb": statistics.median(anon) if anon else None,
    }

def read_queries(path):
    out = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) != 5:
                continue
            round_, query, code, ms, hits = parts
            out.append({
                "round": int(round_), "query": query, "exitCode": int(code), "wallMs": int(ms),
                "totalHits": int(hits) if hits not in ("", "None") else None,
            })
    return out

pre = steady(read_samples(env("EV_PRE_SAMPLES")))
post = steady(read_samples(env("EV_POST_SAMPLES")))
queries = read_queries(env("EV_QUERY_FILE"))
status = json.load(open(env("EV_STATUS_FILE"), encoding="utf-8"))
health = json.load(open(env("EV_HEALTH_FILE"), encoding="utf-8"))
daemon_record = json.load(open(env("EV_DAEMON_JSON"), encoding="utf-8"))

docs = int(env("EV_DOCS"))
corpus_bytes = int(env("EV_CORPUS_BYTES"))
tantivy_bytes = int(env("EV_TANTIVY_BYTES") or 0)
sidecar_bytes = int(env("EV_SIDECAR_BYTES") or 0)
index_total = tantivy_bytes + sidecar_bytes
prebuilt = status["indexReady"] and status["rowCount"] == docs and status["unindexedCount"] == 0
stopped = env("EV_STOPPED") == "1"
passed = prebuilt and stopped and all(q["exitCode"] == 0 for q in queries) and len(queries) == 20 and bool(post["samples"])

log_stats = json.load(open(env("EV_LOG_STATS_FILE"), encoding="utf-8"))
log_max = int(env("EV_LOG_MAX_BYTES")) if (env("EV_LOG_MAX_BYTES") or "").isdigit() else None
log_stats["maxBytesSetting"] = log_max
log_stats["keepFilesSetting"] = 5
log_stats["largestFileWithinMaxSetting"] = (log_stats["largestFileBytes"] <= log_max) if log_max else None
log_stats["eventFloodDetected"] = log_stats["watchOverflowEvents"] > 0
log_stats["note"] = "logs were cleared at the start of this restart round; daemon.log* measured after the daemon stopped; watchOverflowEvents>0 or growth beyond daemon.logMaxBytes x keepFiles indicates a watcher/logging feedback loop"

queries_wall = sorted(q["wallMs"] for q in queries)
query_stats = {
    "count": len(queries),
    "wallMinMs": queries_wall[0] if queries_wall else 0,
    "wallP50Ms": queries_wall[len(queries_wall) // 2] if queries_wall else 0,
    "wallMaxMs": queries_wall[-1] if queries_wall else 0,
    "note": "CLI wall time per query (process spawn + IPC + search); §9.1 p95 is a daemon-internal measure, so these numbers are NOT comparable to it.",
}

history = {"note": "The previous full-flow result is preserved verbatim as " + env("EV_OUT_FILE") + ".previous.json; nothing in this measurement overrides it."}
if env("EV_PREV_AVAILABLE") == "yes":
    prev = json.load(open(env("EV_PREV_FILE"), encoding="utf-8"))
    steps = prev.get("steps") or []
    rebuild = next((s for s in steps if "rebuild" in (s.get("name") or "")), None)
    history["previousRun"] = {
        "status": prev.get("status"),
        "generatedAt": prev.get("generatedAt"),
        "binaryTimestamp": prev.get("binaryTimestamp"),
        "measurementKind": "full-flow (adoption + rebuild)",
        "rebuildStep": None if rebuild is None else {
            "name": rebuild.get("name"), "elapsedMs": rebuild.get("elapsedMs"), "ok": rebuild.get("ok"),
            "cliExitCode": rebuild.get("cliExitCode"), "cliWallMs": rebuild.get("cliWallMs"),
            "daemonCompletionMs": rebuild.get("daemonCompletionMs"),
            "rows": rebuild.get("rows"), "acceptedCount": rebuild.get("acceptedCount"),
        },
        "rssMeasurement": prev.get("rssMeasurement", {}),
        "historyFile": env("EV_HISTORY_FILE"),
    }
else:
    history["previousRun"] = None

result = {
    "v": 1,
    "kind": "daemon-50k-rss",
    "platform": "linux-wsl2",
    "status": "pass" if passed else "failed",
    "statusSemantics": "pass = steady-state RSS measurement round completed on the already-built 50k index (daemon start -> steady samples -> 20 queries -> steady samples -> stop). No adoption/rebuild is run in this round; the full-flow result is kept under history.previousRun.",
    "measurementRound": 2,
    "os": sh("uname -a"),
    "cpu": sh("grep -m1 'model name' /proc/cpuinfo | cut -d: -f2").strip(),
    "logicalCpus": int(sh("nproc") or 0),
    "rustc": sh("/root/.cargo/bin/rustc --version"),
    "kernel": sh("uname -r"),
    "filesystem": sh("df -T " + env("EV_DATA_DIR") + " | tail -1"),
    "binary": sh("command -v /root/grain-bench/target/release/grain"),
    "binaryBytes": int(sh("stat -c %s /root/grain-bench/target/release/grain") or 0),
    "binaryTimestamp": sh("stat -c %y /root/grain-bench/target/release/grain"),
    "dataDir": env("EV_DATA_DIR"),
    "generatedAt": __import__("datetime").datetime.now().astimezone().isoformat(),
    "totalWallMs": int(env("EV_TOTAL_ELAPSED_MS") or 0),
    "corpus": {
        "docs": docs,
        "notesOnDisk": int(env("EV_NOTE_COUNT") or 0),
        "corpusBytes": corpus_bytes,
        "bytesPerNote": round(corpus_bytes / docs, 1) if docs else None,
        "synthetic": True,
        "generator": "preflight/p0-bench/gen-50k.sh",
        "shape": "notes/<project>/<year>/<month>/note-NNNNN.md, ~600 B, CJK+ASCII frontmatter+body (deterministic LCG)",
    },
    "settings": {"path": env("EV_DATA_DIR") + "/.grain/settings.json", "daemonPort": int(env("EV_PORT") or 0), "daemonStartTimeoutSeconds": 300},
    "daemon": {"pid": int(env("EV_PID")), "record": daemon_record, "health": health},
    "rssMeasurement": {
        "method": "Linux /proc/<pid>/status VmRSS/VmHWM/VmPeak (and RssAnon/RssFile), §9.3 platform method",
        "samplingCmd": "awk '$1==\"VmRSS:\" {print $2}' /proc/<pid>/status; same for VmHWM/VmPeak/RssAnon/RssFile",
        "steadyRule": "ready + 2 s settle, then 3 samples 1 s apart; median reported (§9.1 steady-state definition)",
        "postStart": pre,
        "postQuery": post,
        "steadyVmRssMb": post["vmRssMedianMb"],
        "steadyVmRssMaxMb": post["vmRssMaxMb"],
        "steadyRssAnonKb": post["rssAnonMedianKb"],
        "peakVmHwmMb": post["samples"][-1]["vmHwmMb"] if post["samples"] else None,
        "vmPeakMb": post["samples"][-1]["vmPeakMb"] if post["samples"] else None,
        "note": "This round's VmHWM/VmPeak cover startup scan + 20 queries only (no in-process rebuild); the full-flow round's rebuild-inclusive peak is kept under history.previousRun. Steady samples are taken after 2 s settle. VmRSS includes mmap'd Tantivy index pages (§9.4).",
    },
    "index": {
        "rows": status["rowCount"], "segments": status["segments"], "indexReady": status["indexReady"],
        "state": status["state"], "generation": env("EV_CURRENT_GEN"),
        "tantivyBytes": tantivy_bytes, "sidecarBytes": sidecar_bytes, "indexTotalBytes": index_total,
        "corpusBytes": corpus_bytes,
        "indexTotalRatio": round(index_total / corpus_bytes, 4) if corpus_bytes else 0,
        "indexDirBytesAllGenerations": int(env("EV_INDEX_ALL_BYTES") or 0),
        "authorityDirBytes": int(env("EV_AUTH_BYTES") or 0),
        "objectsBytes": int(env("EV_OBJECTS_BYTES") or 0),
        "note": "indexTotalBytes = index/<current>/tantivy + index/<current>/meta.db (same split as grain bench sidecarBytes/indexTotalBytes, §9.1); filesystem-measured, no estimation",
    },
    "queries": {"stats": query_stats, "results": queries},
    "daemonLog": log_stats,
    "steps": [
        {"name": "daemon start (existing indexed data dir)", "command": "grain --data-dir <tmp> daemon start", "elapsedMs": int(env("EV_START_ELAPSED_MS") or 0), "ok": int(env("EV_START_CODE") or 0) == 0, "output": env("EV_START_OUT")},
        {"name": "verify pre-built 50k index active (no adoption/rebuild this round)", "command": "grain --data-dir <tmp> index status --json", "elapsedMs": int(env("EV_VERIFY_ELAPSED_MS") or 0), "ok": prebuilt, "rows": status["rowCount"], "unindexedCount": status["unindexedCount"], "segments": status["segments"], "indexReady": status["indexReady"], "note": "adoption/rebuild happened in the previous full-flow round; this round only measures steady state"},
        {"name": "20 notes search queries", "command": "grain --data-dir <tmp> notes search <q> --limit 20 --json", "elapsedMs": int(env("EV_QUERY_TOTAL_MS") or 0), "ok": all(q["exitCode"] == 0 for q in queries)},
        {"name": "daemon stop", "command": "grain --data-dir <tmp> daemon stop", "elapsedMs": int(env("EV_STOP_ELAPSED_MS") or 0), "ok": stopped, "exitCode": int(env("EV_STOP_CODE") or 0)},
    ],
    "history": history,
    "limitations": [
        "Synthetic 50k corpus (uniform ~600 B notes, small vocabulary, no deletes/updates/tombstones, no 8 MiB bodies): absolute latency is optimistic vs. real notes (§9.4 caveat R10).",
        "This is the restart measurement round: the data dir was adopted/rebuilt by the previous full-flow round; adoption is not re-exercised here, and the previous record is preserved under history.previousRun.",
        "Single measurement round (not a 3-run median); RSS can vary with allocator state and page-cache warmth.",
        "This round's peak excludes the in-process rebuild; the rebuild-inclusive peak is only in history.previousRun.",
        "Query wall times include CLI process spawn + IPC and are not §9.1 daemon-internal p95; WSL2 (4 vCPU) differs from native Windows (16 vCPU).",
    ],
}
with open(env("EV_OUT_FILE"), "w", encoding="utf-8") as f:
    json.dump(result, f, ensure_ascii=False, indent=2)
print("wrote", env("EV_OUT_FILE"))
print("RESULT linux(restart measurement): status=%s steadyVmRss=%sMB anon=%skB peakVmHwm=%sMB docs=%s indexTotalRatio=%s rows=%s" % (
    result["status"], result["rssMeasurement"]["steadyVmRssMb"], result["rssMeasurement"]["steadyRssAnonKb"],
    result["rssMeasurement"]["peakVmHwmMb"], docs, result["index"]["indexTotalRatio"], status["rowCount"]))
PY

cp "$OUT_FILE" "$OUT_WIN/rss-50k-linux-restart.json"
log "copied to $OUT_WIN/rss-50k-linux-restart.json"
STATUS="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["status"])' "$OUT_FILE")"
if [ "$STATUS" != "pass" ]; then
  echo "restart measurement status is not pass; see $OUT_FILE" >&2
  exit 1
fi
