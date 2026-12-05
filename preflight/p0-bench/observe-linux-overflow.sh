#!/usr/bin/env bash
# Diagnostic (v2, post-fix): 30 s quiescent observation of the Linux/WSL2 daemon on
# an already-built 50k index. Measures VmRSS/VmHWM/VmPeak + RssAnon/RssFile and the
# daemon.log* size / event-type counts at t=5 s, t=20 s, t=35 s (a 30 s window), then
# stops the daemon. Compares with the pre-fix observation JSON passed as the third
# argument (default: rss-50k-linux-overflow-observation.json in the bench dir).
#
# Expected post-fix behaviour: RSS flat (no ~5.8 MB/s growth), no watch.overflow flood,
# daemon.log* bounded by daemon.logMaxBytes (10 MiB) x daemon.logKeepFiles (5).
#
# Usage: bash observe-linux-overflow.sh [data-dir] [out-file] [prefix-observation-file]
set -euo pipefail

REPO="${GRAIN_BENCH_REPO:-/root/grain-bench}"
DATA_DIR="${1:-/root/grain-rss-50k}"
OUT="${2:-/root/grain-rss-results/rss-50k-linux-overflow-observation-v2.json}"
OUT_WIN="/mnt/e/M/Rust/grain/preflight/results/p0/bench"
PREFIX_OBS="${3:-$OUT_WIN/rss-50k-linux-overflow-observation.json}"
LOG_DIR="$OUT_WIN/logs"
TMP_ROOT="/root/grain-bench-tmp"
EXE="$REPO/target/release/grain"
RUN_LOG="$LOG_DIR/rss-50k-linux-overflow-observation-v2.log"

export PATH="/root/.cargo/bin:$PATH"
export TMPDIR="$TMP_ROOT"
mkdir -p "$(dirname "$OUT")" "$LOG_DIR" "$TMP_ROOT" "$DATA_DIR"
[ -x "$EXE" ] || { echo "release binary missing: $EXE" >&2; exit 1; }
: > "$RUN_LOG"
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$RUN_LOG"; }

choose_port() {
  python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()
PY
}
PORT="$(choose_port)"

"$EXE" --data-dir "$DATA_DIR" daemon stop >/dev/null 2>&1 || true
sleep 0.5
mkdir -p "$DATA_DIR/.grain"
chmod 700 "$DATA_DIR/.grain"
printf '{"v":1,"values":{"daemon.port":%s,"daemon.startTimeoutSeconds":300}}\n' "$PORT" > "$DATA_DIR/.grain/settings.json"
# Clean log window: remove daemon.log* so sizes/event counts below belong only to
# this observation round (recorded in the JSON as logsClearedAtStart=true).
rm -f "$DATA_DIR/.grain"/daemon.log* 2>/dev/null || true

collect_log_json() {
  python3 - "$DATA_DIR/.grain" <<'PY'
import glob, json, os, re, sys
grain_dir = sys.argv[1]
files, total, counts = [], 0, {}
for path in sorted(glob.glob(os.path.join(grain_dir, "daemon.log*"))):
    try:
        size = os.path.getsize(path)
        data = open(path, "rb").read()
    except OSError:
        size, data = 0, b""
    files.append({"name": os.path.basename(path), "bytes": size})
    total += size
    for m in re.finditer(rb'"event":"([a-z_.]+)"', data):
        key = m.group(1).decode()
        counts[key] = counts.get(key, 0) + 1
print(json.dumps({
    "files": files,
    "totalBytes": total,
    "eventCounts": dict(sorted(counts.items())),
    "watchOverflowEvents": counts.get("watch.overflow", 0),
    "reconcileUnregisteredEvents": counts.get("reconcile.unregistered", 0),
}, ensure_ascii=False))
PY
}

log "data dir: $DATA_DIR (daemon.log* cleared for a clean observation window)"
log "starting daemon on the existing indexed 50k corpus..."
START_MS="$(date +%s%N)"
set +e
START_OUT="$("$EXE" --data-dir "$DATA_DIR" daemon start 2>&1)"
START_CODE=$?
set -e
START_ELAPSED_MS=$(( ($(date +%s%N) - START_MS) / 1000000 ))
[ "$START_CODE" -eq 0 ] || { echo "daemon start failed: $START_OUT" >&2; exit 1; }
PID="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "$DATA_DIR/.grain/daemon.json")"
LOG_MAX_BYTES="$("$EXE" --data-dir "$DATA_DIR" settings get daemon.logMaxBytes 2>/dev/null | tr -dc '0-9' | head -c 16 || true)"
[ -n "$LOG_MAX_BYTES" ] || LOG_MAX_BYTES=unknown
log "daemon pid=$PID start=${START_ELAPSED_MS}ms daemon.logMaxBytes=$LOG_MAX_BYTES"

SAMPLES_JSONL="$TMP_ROOT/rss-overflow-v2-samples.jsonl"
: > "$SAMPLES_JSONL"
OBS_START_NS="$(date +%s%N)"
for target_s in 5 20 35; do
  while :; do
    elapsed_ms=$(( ($(date +%s%N) - OBS_START_NS) / 1000000 ))
    [ "$elapsed_ms" -ge $((target_s * 1000)) ] && break
    sleep 0.2
  done
  at="$(date --iso-8601=seconds)"
  vm_rss="$(awk '$1=="VmRSS:" {print $2; exit}' "/proc/$PID/status")"
  vm_hwm="$(awk '$1=="VmHWM:" {print $2; exit}' "/proc/$PID/status")"
  vm_peak="$(awk '$1=="VmPeak:" {print $2; exit}' "/proc/$PID/status")"
  anon="$(awk '$1=="RssAnon:" {print $2; exit}' "/proc/$PID/status")"
  fpages="$(awk '$1=="RssFile:" {print $2; exit}' "/proc/$PID/status")"
  log_json="$(collect_log_json)"
  python3 - "$at" "$elapsed_ms" "$vm_rss" "$vm_hwm" "$vm_peak" "$anon" "$fpages" "$log_json" >> "$SAMPLES_JSONL" <<'PY'
import json, sys
at, elapsed_ms, vm_rss, vm_hwm, vm_peak, anon, fpages, log_json = sys.argv[1:9]
sample = {
    "tSeconds": round(int(elapsed_ms) / 1000, 1),
    "at": at,
    "vmRssKb": int(vm_rss), "vmRssMb": round(int(vm_rss) / 1024, 2),
    "vmHwmKb": int(vm_hwm), "vmHwmMb": round(int(vm_hwm) / 1024, 2),
    "vmPeakKb": int(vm_peak), "vmPeakMb": round(int(vm_peak) / 1024, 2),
    "rssAnonKb": int(anon), "rssFileKb": int(fpages),
    "daemonLog": json.loads(log_json),
}
print(json.dumps(sample, ensure_ascii=False))
PY
  log "t=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["tSeconds"])' "$(tail -1 "$SAMPLES_JSONL")")s vmRss=$(awk '$1=="VmRSS:" {print $2; exit}' "/proc/$PID/status")kB logBytes=$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["daemonLog"]["totalBytes"])' "$log_json")"
done

LOG_FINAL_FILE="$TMP_ROOT/rss-overflow-v2-log-final.json"
collect_log_json > "$LOG_FINAL_FILE"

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

export EV_OUT="$OUT"
export EV_DATA_DIR="$DATA_DIR"
export EV_PID="$PID"
export EV_START_ELAPSED_MS="$START_ELAPSED_MS"
export EV_LOG_MAX_BYTES="$LOG_MAX_BYTES"
export EV_SAMPLES_JSONL="$SAMPLES_JSONL"
export EV_LOG_FINAL_FILE="$LOG_FINAL_FILE"
export EV_PREFIX_OBS="$PREFIX_OBS"
export EV_STOPPED="$STOPPED"

python3 <<'PY'
import json, os, datetime

e = os.environ
def env(k, d=""):
    return os.environ.get(k, d)

samples = [json.loads(line) for line in open(env("EV_SAMPLES_JSONL"), encoding="utf-8") if line.strip()]
log_final = json.load(open(env("EV_LOG_FINAL_FILE"), encoding="utf-8"))
log_max = int(env("EV_LOG_MAX_BYTES")) if (env("EV_LOG_MAX_BYTES") or "").isdigit() else None
log_final["maxBytesSetting"] = log_max
log_final["keepFilesSetting"] = 5
log_final["largestFileWithinMaxSetting"] = (max((f["bytes"] for f in log_final["files"]), default=0) <= log_max) if log_max else None
log_final["eventFloodDetected"] = log_final["watchOverflowEvents"] > 0
log_final["note"] = "daemon.log* cleared at observation start; measured after the daemon stopped"

prefix = None
try:
    prefix = json.load(open(env("EV_PREFIX_OBS"), encoding="utf-8"))
except Exception:
    prefix = None

def growth_kb_per_s(rows):
    if len(rows) < 2:
        return None
    first, last = rows[0], rows[-1]
    dt = last["tSeconds"] - first["tSeconds"]
    if dt <= 0:
        return None
    return round((last["vmRssKb"] - first["vmRssKb"]) / dt, 1)

rss_values = [s["vmRssMb"] for s in samples]
derived = {
    "windowSeconds": (samples[-1]["tSeconds"] - samples[0]["tSeconds"]) if len(samples) > 1 else 0,
    "vmRssAtStartMb": samples[0]["vmRssMb"] if samples else None,
    "vmRssAtEndMb": samples[-1]["vmRssMb"] if samples else None,
    "vmRssMinMb": min(rss_values) if rss_values else None,
    "vmRssMaxMb": max(rss_values) if rss_values else None,
    "vmRssGrowthKbPerSecond": growth_kb_per_s(samples),
    "logTotalBytesAtStart": samples[0]["daemonLog"]["totalBytes"] if samples else None,
    "logTotalBytesAtEnd": samples[-1]["daemonLog"]["totalBytes"] if samples else None,
    "watchOverflowEventsTotal": log_final.get("watchOverflowEvents", 0),
    "reconcileUnregisteredEventsTotal": log_final.get("reconcileUnregisteredEvents", 0),
}

before_after = {
    "note": "pre-fix observation is the previous run's rss-50k-linux-overflow-observation.json; post-fix observation is this file",
    "prefixObservation": None,
}
if isinstance(prefix, dict):
    pd = prefix.get("derived") or {}
    p_obs = prefix.get("observations") or []
    before_after["prefixObservation"] = {
        "file": os.path.basename(env("EV_PREFIX_OBS")),
        "vmRssGrowthKbPerSecond": pd.get("vmRssGrowthKbPerSecond_t5_t25", pd.get("vmRssGrowthKbPerSecond")),
        "vmRssAtStartMb": pd.get("vmRssAt5sMb"),
        "vmRssAtEndMb": pd.get("vmRssAt25sMb"),
        "samples": [{"tSeconds": o.get("tSeconds"), "vmRssKb": o.get("vmRssKb"), "logBytes": o.get("logBytes"), "events": o.get("events")} for o in p_obs],
    }

result = {
    "v": 2,
    "kind": "diagnostic-watch-overflow-observation",
    "label": "post-fix",
    "platform": "linux-wsl2",
    "status": "pass" if (len(samples) == 3 and env("EV_STOPPED") == "1") else "failed",
    "purpose": "30 s quiescent observation after the Linux watcher/logging fix (watch CORE mask + Engine event sink -> rotating Logger): check that daemon RSS is flat, daemon.log* stays inside the rotation policy, and watch.overflow/reconcile.unregistered no longer flood.",
    "dataDir": env("EV_DATA_DIR"),
    "generatedAt": datetime.datetime.now().astimezone().isoformat(),
    "daemonPid": int(env("EV_PID") or 0),
    "daemonStartElapsedMs": int(env("EV_START_ELAPSED_MS") or 0),
    "binary": {
        "path": "/root/grain-bench/target/release/grain",
        "bytes": int(((__import__("subprocess").run(["stat", "-c", "%s", "/root/grain-bench/target/release/grain"], capture_output=True, text=True).stdout or "0").strip() or "0")),
        "timestamp": __import__("subprocess").run(["stat", "-c", "%y", "/root/grain-bench/target/release/grain"], capture_output=True, text=True).stdout.strip(),
    },
    "observations": samples,
    "derived": derived,
    "daemonLog": log_final,
    "beforeAfter": before_after,
    "checks": {
        "rssNoGrowth": (derived["vmRssGrowthKbPerSecond"] is not None and abs(derived["vmRssGrowthKbPerSecond"]) <= 1024),
        "rssAtEndUnder80Mb": (derived["vmRssAtEndMb"] is not None and derived["vmRssAtEndMb"] <= 80.0),
        "noWatchOverflow": (derived["watchOverflowEventsTotal"] == 0),
        "daemonLogWithinRotationPolicy": bool(log_max) and (log_final.get("largestFileBytes", 0) <= log_max) and (log_final["totalBytes"] <= log_max * 5 + log_max),
    },
    "limitations": [
        "30 s observation on a synthetic 50k corpus; not a 24 h soak.",
        "WSL2 (4 vCPU), not native Linux; VmRSS includes mmap'd Tantivy index pages (§9.4).",
        "daemon.log* was cleared at the start to isolate this observation window; the full-flow/restart rounds recorded their own daemonLog metrics before this script ran.",
    ],
}
with open(env("EV_OUT"), "w", encoding="utf-8") as f:
    json.dump(result, f, ensure_ascii=False, indent=2)
print("wrote", env("EV_OUT"))
print(json.dumps({"status": result["status"], "derived": derived, "checks": result["checks"]}, ensure_ascii=False, indent=2))
PY

cp "$OUT" "$OUT_WIN/$(basename "$OUT")"
log "copied to $OUT_WIN/$(basename "$OUT")"
