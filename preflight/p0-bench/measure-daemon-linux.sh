#!/usr/bin/env bash
# P0 residual hardening task 2.3 + 6.1 — real daemon measurement harness, Linux.
#
# Measures, on a REAL foreground `grain daemon` process / real CLI / real HTTP
# `/mcp` endpoint (never `grain bench`):
#   1. daemon-INTERNAL startup from the structured `startup.timing` event in
#      `.grain/daemon.log` (design D3: `startupMs` + cumulative `phases[]`,
#      daemon monotonic clock) — N reps, median;
#   2. CLI parent-observed start wall time around `grain daemon start`
#      (`externalStartupMs`) — AUXILIARY only, never compared with §9.1;
#   3. steady-state VmRSS after ready + 2 s settle (3 samples 1 s apart, median);
#   4. CLI hot median: 20 end-to-end `notes search` commands (10 fixed queries x 2);
#   5. MCP query/write latency samples over the stateless HTTP `/mcp` endpoint
#      (`kb_search` / `kb_store`, protocol 2026-07-28), bounded and optional;
#   6. daemon stop cleanliness (exit code, pid exit, no residual process).
#
# Provenance (design D2/D6 REP): platform/kernel/OS, arch, VM/WSL2 marker, CPU
# model + physical/logical cores, RAM, binary sha256, data-directory filesystem
# (MUST be ext4; `/mnt/*`, overlayfs, tmpfs are refused), disk type, CPU governor,
# REP id, concurrency note, sampling protocol, timestamp.
#
# Data-directory safety: the measurement data dir must be a real ext4 path
# (never `/mnt/*` drvfs/9p, never overlayfs/tmpfs) — same rule as AGENTS.md §6.
# The corpus is generated into that temp dir by gen-50k.sh (deterministic, no
# user data); `--skip-rebuild` reuses an already prepared data dir.
#
# Usage (in WSL2/Ubuntu, repo may live on /mnt/e but data dir must be ext4):
#   bash preflight/p0-bench/measure-daemon-linux.sh \
#        --data-dir /root/grain-residual-50k \
#        --exe /root/grain/target/release/grain \
#        --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/rss/linux-daemon.json
#
# Options:
#   --data-dir <dir>   REQUIRED; ext4 data dir (created/prepared if needed)
#   --exe <binary>     REQUIRED; release grain binary
#   --out <json>       REQUIRED; result JSON path (repo-relative or absolute)
#   --reps <n>         measurement reps (default 3)
#   --docs <n>         synthetic corpus notes (default 50000)
#   --skip-rebuild     reuse an already prepared/indexed data dir (no generate/adopt)
#   --cli-runs <n>     end-to-end CLI search commands per rep (default 20)
#   --mcp-samples <n>  kb_search/kb_store MCP round-trips per kind per rep (default 5, 0=off)
#   --rep <id>         override the derived REP id
#   --quiet            less per-sample logging
#   -h, --help         print usage and exit 0
#
# Exit codes: 0 = measurement completed (budget pass/fail is reported separately,
# like the Windows harness), 1 = measurement failed, 2 = invalid args/environment
# (e.g. data dir not ext4, /mnt/*, missing binary), 3 = startup.timing event
# missing (old binary — actionable error, partial JSON is still written),
# 4 = malformed startup.timing event.
set -uo pipefail

SCRIPT_PATH="${BASH_SOURCE[0]}"
SCRIPT_DIR="$(cd "$(dirname "$SCRIPT_PATH")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

DATA_DIR=""
EXE=""
OUT=""
REPS=3
DOCS=50000
SKIP_REBUILD=0
CLI_RUNS=20
MCP_SAMPLES=5
REP_OVERRIDE=""
QUIET=0

usage() {
  sed -n '2,40p' "$SCRIPT_PATH" | sed 's/^# \{0,1\}//'
  exit 0
}

while [ $# -gt 0 ]; do
  case "$1" in
    --data-dir) DATA_DIR="${2:-}"; shift 2 ;;
    --data-dir=*) DATA_DIR="${1#*=}"; shift ;;
    --exe) EXE="${2:-}"; shift 2 ;;
    --exe=*) EXE="${1#*=}"; shift ;;
    --out) OUT="${2:-}"; shift 2 ;;
    --out=*) OUT="${1#*=}"; shift ;;
    --reps) REPS="${2:-}"; shift 2 ;;
    --reps=*) REPS="${1#*=}"; shift ;;
    --docs) DOCS="${2:-}"; shift 2 ;;
    --docs=*) DOCS="${1#*=}"; shift ;;
    --skip-rebuild) SKIP_REBUILD=1; shift ;;
    --cli-runs) CLI_RUNS="${2:-}"; shift 2 ;;
    --cli-runs=*) CLI_RUNS="${1#*=}"; shift ;;
    --mcp-samples) MCP_SAMPLES="${2:-}"; shift 2 ;;
    --mcp-samples=*) MCP_SAMPLES="${1#*=}"; shift ;;
    --rep) REP_OVERRIDE="${2:-}"; shift 2 ;;
    --rep=*) REP_OVERRIDE="${1#*=}"; shift ;;
    --quiet) QUIET=1; shift ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; echo "run with --help for usage" >&2; exit 2 ;;
  esac
done

die2() { echo "ERROR: $*" >&2; exit 2; }
log() { echo "[$(date +%H:%M:%S)] $*"; }
vlog() { [ "$QUIET" -eq 1 ] || log "$*"; }

[ -n "$DATA_DIR" ] || die2 "--data-dir is required (ext4 path, e.g. /root/grain-residual-50k)"
[ -n "$EXE" ] || die2 "--exe is required (release grain binary)"
[ -n "$OUT" ] || die2 "--out is required (result JSON path)"
case "$REPS" in ''|*[!0-9]*) die2 "--reps must be a positive integer" ;; esac
case "$DOCS" in ''|*[!0-9]*) die2 "--docs must be a positive integer" ;; esac
case "$CLI_RUNS" in ''|*[!0-9]*) die2 "--cli-runs must be a non-negative integer" ;; esac
case "$MCP_SAMPLES" in ''|*[!0-9]*) die2 "--mcp-samples must be a non-negative integer" ;; esac
[ "$REPS" -ge 1 ] || die2 "--reps must be >= 1"
[ "$DOCS" -ge 1 ] || die2 "--docs must be >= 1"
[ -x "$EXE" ] || die2 "release binary missing or not executable: $EXE"
command -v python3 >/dev/null 2>&1 || die2 "python3 is required (data-dir/JSON/HTTP helpers)"
command -v sha256sum >/dev/null 2>&1 || die2 "sha256sum is required"

export PATH="$HOME/.cargo/bin:/usr/local/bin:$PATH"
EXE="$(realpath -m "$EXE" 2>/dev/null || printf '%s' "$EXE")"
OUT="$(realpath -m "$OUT" 2>/dev/null || printf '%s' "$OUT")"

# ---------------------------------------------------------------------------
# 0. environment / data-dir safety (AGENTS.md §6: ext4 only, never /mnt/*)
# ---------------------------------------------------------------------------
DATA_DIR_ABS="$(realpath -m "$DATA_DIR" 2>/dev/null || printf '%s' "$DATA_DIR")"
case "$DATA_DIR_ABS" in
  /mnt/*) die2 "refusing data dir on /mnt/* (drvfs/9p): $DATA_DIR_ABS — inotify/AF_UNIX/fsync semantics are unreliable there; use an ext4 path such as /root/grain-residual-50k" ;;
  /tmp/*) : ;; # tmpfs is rejected by the ext4 check below
  *) : ;;
esac
PROBE_DIR="$DATA_DIR_ABS"
while [ -n "$PROBE_DIR" ] && [ ! -d "$PROBE_DIR" ]; do
  parent="$(dirname "$PROBE_DIR")"
  [ "$parent" = "$PROBE_DIR" ] && break
  PROBE_DIR="$parent"
done
[ -n "$PROBE_DIR" ] || PROBE_DIR="/"
FS_LINE="$(df -T "$PROBE_DIR" 2>/dev/null | tail -n +2 | head -1)"
FS_TYPE="$(printf '%s' "$FS_LINE" | awk '{print $2}')"
FS_SOURCE="$(printf '%s' "$FS_LINE" | awk '{print $1}')"
wordfs_note() {
  case "$1" in
    overlay) printf 'overlayfs' ;;
    tmpfs) printf 'tmpfs' ;;
    9p|drvfs) printf 'drvfs/9p' ;;
    *) printf 'unsupported' ;;
  esac
}
if [ "$FS_TYPE" != "ext4" ]; then
  die2 "data dir filesystem is '$FS_TYPE' ($(wordfs_note "$FS_TYPE")), but this harness requires ext4: $DATA_DIR_ABS (nearest existing path $PROBE_DIR). Use an ext4 data dir (e.g. /root/grain-residual-50k) — /mnt/* drvfs, overlayfs and tmpfs are not acceptable."
fi

mkdir -p "$(dirname "$OUT")" 2>/dev/null || true
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/grain-residual-daemon.XXXXXX")" || die2 "cannot create work dir"
trap 'rm -rf "$WORK_DIR" 2>/dev/null || true' EXIT
RESULT_ERROR=""
RESULT_ERROR_CODE=0
ROUNDS_JSONL="$WORK_DIR/rounds.jsonl"
: > "$ROUNDS_JSONL"
PREPARE_JSON="$WORK_DIR/prepare.json"
printf '{"performed":false,"skipRebuild":false,"steps":[]}\n' > "$PREPARE_JSON"

ORIGINAL_ARGS="$*"
EXE_SHA256="$(sha256sum "$EXE" | awk '{print $1}')"
EXE_BYTES="$(stat -c %s "$EXE")"
EXE_MTIME="$(stat -c %y "$EXE")"

choose_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

write_settings() {
  mkdir -p "$DATA_DIR_ABS/.grain"
  chmod 700 "$DATA_DIR_ABS/.grain" 2>/dev/null || true
  cat > "$DATA_DIR_ABS/.grain/settings.json" <<JSON
{"v":1,"values":{"daemon.port":$1,"daemon.startTimeoutSeconds":600}}
JSON
}

daemon_pid() {
  [ -f "$DATA_DIR_ABS/.grain/daemon.json" ] || { echo ""; return 0; }
  python3 - "$DATA_DIR_ABS/.grain/daemon.json" <<'PY'
import json, sys
try:
    print(json.load(open(sys.argv[1], encoding="utf-8")).get("pid") or "")
except Exception:
    print("")
PY
}

wait_pid_gone() { # wait_pid_gone <pid> <timeout-sec>
  local pid="$1" limit="$2" i=0
  while [ "$i" -lt $((limit * 10)) ]; do
    [ -n "$pid" ] && [ -d "/proc/$pid" ] || return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

stop_daemon_idempotent() {
  local pid
  pid="$(daemon_pid)"
  "$EXE" --data-dir "$DATA_DIR_ABS" daemon stop >/dev/null 2>&1 || true
  if [ -n "$pid" ]; then
    if ! wait_pid_gone "$pid" 20; then
      kill -TERM "$pid" 2>/dev/null || true
      wait_pid_gone "$pid" 5 || kill -KILL "$pid" 2>/dev/null || true
    fi
  fi
  sleep 0.3
}

# read a /proc/<pid>/status field (kB)
proc_kb() { awk -v key="$1" '$1==key":" {print $2; exit}' "/proc/$2/status" 2>/dev/null || true; }

sample_rss() { # sample_rss <pid> <phase> -> appends TSV to stdout
  local pid="$1" phase="$2" at
  at="$(date --iso-8601=seconds)"
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$phase" "$at" \
    "$(proc_kb VmRSS "$pid")" "$(proc_kb VmHWM "$pid")" "$(proc_kb VmPeak "$pid")" \
    "$(proc_kb RssAnon "$pid")" "$(proc_kb RssFile "$pid")"
}

measure_steady() { # measure_steady <pid> <phase-prefix> <samples-file>
  local pid="$1" prefix="$2" file="$3" i
  : > "$file"
  sleep 2
  for i in 1 2 3; do
    sample_rss "$pid" "$prefix/sample$i" >> "$file"
    [ "$i" -lt 3 ] && sleep 1
  done
  return 0
}

# Poll /health until ready/indexReady; prints the health JSON or errors out.
wait_health() { # wait_health <port> <field> <timeout-sec>
  python3 - "$1" "$2" "$3" <<'PY'
import json, sys, time, urllib.request
port, field, timeout = sys.argv[1], sys.argv[2], float(sys.argv[3])
deadline = time.time() + timeout
last = None
while time.time() < deadline:
    try:
        data = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=2))
        last = data
        if data.get(field) is True:
            print(json.dumps(data, ensure_ascii=False))
            sys.exit(0)
    except Exception:
        pass
    time.sleep(0.05)
print(json.dumps({"error": f"/health.{field} not ready within {timeout}s", "last": last}, ensure_ascii=False))
sys.exit(1)
PY
}

# Parse the daemon-internal startup.timing event.
# exit 0 = printed {"event":..., "source":"daemon.log"}, 3 = missing, 4 = malformed.
parse_startup_event() { # parse_startup_event <grain-dir>
  python3 - "$1" <<'PY'
import glob, json, os, sys

grain_dir = sys.argv[1]
current = os.path.join(grain_dir, "daemon.log")
rotated = []
for path in glob.glob(os.path.join(grain_dir, "daemon.log.*")):
    suffix = path.rsplit(".", 1)[-1]
    if suffix.isdigit():
        rotated.append((int(suffix), path))
rotated.sort(key=lambda item: item[0], reverse=True)
files = [current] + [path for _, path in rotated]

def extract(line):
    idx = line.find("startup.timing")
    if idx < 0:
        return None
    payload = line[idx + len("startup.timing"):].strip()
    start = payload.find("{")
    end = payload.rfind("}")
    if start < 0 or end <= start:
        return None
    try:
        return json.loads(payload[start:end + 1])
    except ValueError:
        return None

for path in files:
    if not os.path.isfile(path):
        continue
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            lines = handle.readlines()
    except OSError:
        continue
    for line_no in range(len(lines) - 1, -1, -1):
        event = extract(lines[line_no])
        if event is None:
            continue
        problems = []
        if not isinstance(event, dict):
            problems.append("event is not a JSON object")
        else:
            startup_ms = event.get("startupMs")
            if not isinstance(startup_ms, (int, float)) or startup_ms < 0:
                problems.append(f"startupMs invalid: {startup_ms!r}")
            phases = event.get("phases")
            if not isinstance(phases, list) or not phases:
                problems.append("phases[] missing or empty")
            else:
                previous = 0.0
                for phase in phases:
                    if not isinstance(phase, dict):
                        problems.append("phase entry is not an object")
                        break
                    name = phase.get("name")
                    ms = phase.get("ms")
                    if not isinstance(name, str) or not name:
                        problems.append("phase name invalid")
                        break
                    if not isinstance(ms, (int, float)) or ms < 0:
                        problems.append(f"phase '{name}' ms invalid: {ms!r}")
                        break
                    if ms < previous:
                        problems.append(f"phases[] not cumulative/monotonic at '{name}' ({ms} < {previous})")
                        break
                    previous = float(ms)
        if problems:
            print(json.dumps({"problems": problems, "source": path, "line": line_no + 1}, ensure_ascii=False))
            sys.exit(4)
        print(json.dumps({"event": event, "source": path, "line": line_no + 1}, ensure_ascii=False))
        sys.exit(0)

print(json.dumps({"error": "startup.timing event not found", "lookedIn": [os.path.basename(p) for p in files]}, ensure_ascii=False))
sys.exit(3)
PY
}

# ---------------------------------------------------------------------------
# 1. prepare the data dir (generate corpus + adopt/rebuild), unless --skip-rebuild
# ---------------------------------------------------------------------------
PREPARE_STEPS_FILE="$WORK_DIR/prepare-steps.jsonl"
: > "$PREPARE_STEPS_FILE"
PREPARE_START_NS="$(date +%s%N)"

if [ "$SKIP_REBUILD" -eq 1 ]; then
  if [ ! -d "$DATA_DIR_ABS/notes" ]; then
    die2 "--skip-rebuild given but $DATA_DIR_ABS/notes does not exist (run once without --skip-rebuild)"
  fi
  COUNT="$(find "$DATA_DIR_ABS/notes" -name '*.md' 2>/dev/null | wc -l | tr -d ' ')"
  # Repeated series on the same prepared dir are allowed to carry the probe notes
  # written by earlier measurement rounds (1 warm-up + MCP writes per rep). They
  # are harness-generated synthetic notes, not user data; the actual count is
  # recorded so before/after comparisons can account for the ≤0.25% growth.
  if [ "$COUNT" -lt "$DOCS" ] || [ "$COUNT" -gt $((DOCS + 2000)) ]; then
    die2 "--skip-rebuild: corpus has $COUNT notes, expected $DOCS (+<=2000 probe notes from earlier measurement rounds on the same dir)"
  fi
  log "prepare: skipped (--skip-rebuild); corpus notes=$COUNT (base $DOCS + $((COUNT - DOCS)) probe notes from earlier rounds)"
else
  mkdir -p "$DATA_DIR_ABS"
  stop_daemon_idempotent
  if [ "$(find "$DATA_DIR_ABS/notes" -name '*.md' 2>/dev/null | wc -l | tr -d ' ')" -ne "$DOCS" ]; then
    log "prepare: generating $DOCS-note synthetic corpus via gen-50k.sh"
    GEN_START_NS="$(date +%s%N)"
    bash "$SCRIPT_DIR/gen-50k.sh" "$DATA_DIR_ABS" "$DOCS" 20261205 > "$WORK_DIR/gen-50k.log" 2>&1
    GEN_CODE=$?
    GEN_MS=$(( ($(date +%s%N) - GEN_START_NS) / 1000000 ))
    [ "$GEN_CODE" -eq 0 ] || { RESULT_ERROR="gen-50k.sh failed exit=$GEN_CODE (see log tail)"; RESULT_ERROR_CODE=1; }
    printf '{"name":"generate %s-note synthetic corpus","command":"bash preflight/p0-bench/gen-50k.sh <data-dir> %s 20261205","exitCode":%s,"ok":%s,"elapsedMs":%s}\n' \
      "$DOCS" "$DOCS" "$GEN_CODE" "$([ "$GEN_CODE" -eq 0 ] && echo true || echo false)" "$GEN_MS" >> "$PREPARE_STEPS_FILE"
  fi
  COUNT="$(find "$DATA_DIR_ABS/notes" -name '*.md' 2>/dev/null | wc -l | tr -d ' ')"
  if [ "$COUNT" -lt "$DOCS" ] || [ "$COUNT" -gt $((DOCS + 2000)) ]; then
    RESULT_ERROR="corpus has $COUNT notes, expected $DOCS (+<=2000 probe notes)"
    RESULT_ERROR_CODE=1
  fi
  if [ -z "$RESULT_ERROR" ]; then
    PORT="$(choose_port)"
    write_settings "$PORT"
    log "prepare: starting daemon on port $PORT for adoption/rebuild"
    PREP_START_NS="$(date +%s%N)"
    PREP_OUT="$(timeout 1800 "$EXE" --data-dir "$DATA_DIR_ABS" daemon start 2>&1)"
    PREP_CODE=$?
    PREP_START_MS=$(( ($(date +%s%N) - PREP_START_NS) / 1000000 ))
    log "prepare: daemon start exit=$PREP_CODE wall=${PREP_START_MS}ms"
    printf '{"name":"daemon start (prepare/adoption)","command":"grain --data-dir <tmp> daemon start","exitCode":%s,"ok":%s,"elapsedMs":%s}\n' \
      "$PREP_CODE" "$([ "$PREP_CODE" -eq 0 ] && echo true || echo false)" "$PREP_START_MS" >> "$PREPARE_STEPS_FILE"
    if [ "$PREP_CODE" -ne 0 ]; then
      RESULT_ERROR="prepare daemon start failed exit=$PREP_CODE: $(printf '%s' "$PREP_OUT" | tr '\n' ' ' | head -c 500)"
      RESULT_ERROR_CODE=1
    else
      # wait until index status is readable, then rebuild --accept-external if needed
      STATUS_OK=0
      for _ in $(seq 1 240); do
        STATUS_TC="$("$EXE" --data-dir "$DATA_DIR_ABS" index status --json 2>/dev/null)"
        if printf '%s' "$STATUS_TC" | python3 -c 'import json,sys
try:
    r=json.load(sys.stdin)
except Exception:
    sys.exit(1)
sys.exit(0 if r.get("indexReady") is True and r.get("rowCount")==int(sys.argv[1]) and r.get("unindexedCount")==0 else 1)' "$DOCS" 2>/dev/null; then
          STATUS_OK=1; break
        fi
        sleep 0.5
      done
      if [ "$STATUS_OK" -eq 0 ]; then
        log "prepare: index not ready yet; running index rebuild --accept-external (bounded)"
        RB_START_NS="$(date +%s%N)"
        RB_OUT="$(timeout 1800 "$EXE" --data-dir "$DATA_DIR_ABS" index rebuild --accept-external 2>&1)"
        RB_CODE=$?
        RB_MS=$(( ($(date +%s%N) - RB_START_NS) / 1000000 ))
        for _ in $(seq 1 600); do
          STATUS_TC="$("$EXE" --data-dir "$DATA_DIR_ABS" index status --json 2>/dev/null)"
          if printf '%s' "$STATUS_TC" | python3 -c 'import json,sys
try:
    r=json.load(sys.stdin)
except Exception:
    sys.exit(1)
sys.exit(0 if r.get("indexReady") is True and r.get("rowCount")==int(sys.argv[1]) and r.get("unindexedCount")==0 else 1)' "$DOCS" 2>/dev/null; then
            STATUS_OK=1; break
          fi
          sleep 1
        done
        printf '{"name":"index rebuild --accept-external (prepare)","command":"grain --data-dir <tmp> index rebuild --accept-external","exitCode":%s,"ok":%s,"elapsedMs":%s,"converged":%s}\n' \
          "$RB_CODE" "$([ "$STATUS_OK" -eq 1 ] && echo true || echo false)" "$RB_MS" "$([ "$STATUS_OK" -eq 1 ] && echo true || echo false)" >> "$PREPARE_STEPS_FILE"
        [ "$STATUS_OK" -eq 1 ] || { RESULT_ERROR="index rebuild did not converge to $DOCS docs"; RESULT_ERROR_CODE=1; }
        log "prepare: rebuild exit=$RB_CODE wall=${RB_MS}ms converged=$STATUS_OK"
      fi
      if [ -z "$RESULT_ERROR" ]; then
        log "prepare: index ready (rows=$DOCS)"
      fi
    fi
    stop_daemon_idempotent
    printf '{"name":"daemon stop after prepare","command":"grain --data-dir <tmp> daemon stop","ok":true}\n' >> "$PREPARE_STEPS_FILE"
  fi
fi

PREPARE_ELAPSED_MS=$(( ($(date +%s%N) - PREPARE_START_NS) / 1000000 ))
if [ -n "$RESULT_ERROR" ]; then
  log "prepare failed: $RESULT_ERROR"
fi

# ---------------------------------------------------------------------------
# 2. measurement rounds (fresh real foreground daemon per round)
# ---------------------------------------------------------------------------
MCP_HELPER="$WORK_DIR/mcp_probe.py"
cat > "$MCP_HELPER" <<'PY'
import json
import os
import sys
import time
import urllib.request

port = sys.argv[1]
token_path = sys.argv[2]
out_path = sys.argv[3]
count = int(sys.argv[4]) if len(sys.argv) > 4 else 5

record = {"tokenPresent": os.path.isfile(token_path), "samples": [], "errors": []}
token = ""
try:
    with open(token_path, encoding="utf-8") as handle:
        token = handle.read().strip()
except OSError as error:
    record["errors"].append(f"token unavailable: {error}")

PROTOCOL = "2026-07-28"


def meta():
    return {
        "io.modelcontextprotocol/protocolVersion": PROTOCOL,
        "io.modelcontextprotocol/clientInfo": {"name": "grain-residual-daemon-linux-harness", "version": "0.1.0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    }


def call(name, arguments, request_id):
    payload = {
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments, "_meta": meta()},
    }
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/mcp",
        data=body,
        method="POST",
        headers={
            "Authorization": f"Bearer {token}",
            "MCP-Protocol-Version": PROTOCOL,
            "Mcp-Method": "tools/call",
            "Mcp-Name": name,
            "Accept": "application/json, text/event-stream",
            "Content-Type": "application/json",
        },
    )
    started = time.perf_counter()
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            status = response.status
            text = response.read().decode("utf-8", "replace")
        wall_ms = round((time.perf_counter() - started) * 1000.0, 2)
    except Exception as error:  # noqa: BLE001 - recorded as evidence, not hidden
        return {"index": request_id, "ok": False, "wallMs": None, "httpStatus": None, "error": str(error)}
    try:
        parsed = json.loads(text)
    except ValueError:
        parsed = None
    result = (parsed or {}).get("result") or {}
    ok = status == 200 and parsed is not None and result.get("isError") is False
    return {
        "index": request_id,
        "ok": ok,
        "wallMs": wall_ms,
        "httpStatus": status,
        "structuredKeys": sorted((result.get("structuredContent") or {}).keys()) if ok else None,
        "error": None if ok else (str((parsed or {}).get("error") or text[:200])),
    }


if record["tokenPresent"] and token:
    queries = ["连接", "数据库连接", "缓存穿透", "链路追踪", "throughput"]
    for index in range(count):
        record["samples"].append({"kind": "query", "args": {"query": queries[index % len(queries)], "limit": 20},
                                  **call("kb_search", {"query": queries[index % len(queries)], "limit": 20}, 100 + index)})
    for index in range(count):
        marker = f"residual-mcp-{os.getpid()}-{index}"
        args = {
            "title": f"residual mcp latency {marker}",
            "project": "residual-probe",
            "keywords": ["residual", "latency"],
            "tags": ["residual"],
            "body": f"MCP write-latency probe {marker} 连接 缓存",
        }
        record["samples"].append({"kind": "write", **call("kb_store", args, 200 + index)})
else:
    record["errors"].append("MCP probes skipped: token missing/empty")

with open(out_path, "w", encoding="utf-8") as handle:
    json.dump(record, handle, ensure_ascii=False, indent=2)
print(json.dumps({"samples": len(record["samples"]), "errors": record["errors"]}, ensure_ascii=False))
PY

QUERIES=("连接" "数据库连接" "缓存穿透" "链路追踪" "throughput" "GetNamedSecurityInfo" "kb_store" "v1.2.3" "GORM连接池" "HTTP/2")

# Fixed condition before round 1: let any prepare-phase ext4 writeback settle so
# the first startup sample is not biased by a busy journal.
sync 2>/dev/null || true
sleep "${GRAIN_ROUND_COOLDOWN_S:-2}"

for ROUND in $(seq 1 "$REPS"); do
  ROUND_DIR="$WORK_DIR/round-$ROUND"
  mkdir -p "$ROUND_DIR"
  log "round $ROUND/$REPS: starting fresh foreground daemon"
  stop_daemon_idempotent
  rm -f "$DATA_DIR_ABS/.grain"/daemon.log* 2>/dev/null || true
  PORT="$(choose_port)"
  write_settings "$PORT"

  START_NS="$(date +%s%N)"
  START_OUT="$(timeout 600 "$EXE" --data-dir "$DATA_DIR_ABS" daemon start 2>&1)"
  START_CODE=$?
  EXTERNAL_START_MS=$(( ($(date +%s%N) - START_NS) / 1000000 ))
  ROUND_PID="$(daemon_pid)"
  echo "$START_OUT" > "$ROUND_DIR/daemon-start.out.log"
  if [ "$START_CODE" -ne 0 ] || [ -z "$ROUND_PID" ] || [ ! -d "/proc/$ROUND_PID" ]; then
    RESULT_ERROR="round $ROUND: daemon start failed exit=$START_CODE pid='$ROUND_PID': $(printf '%s' "$START_OUT" | tr '\n' ' ' | head -c 500)"
    RESULT_ERROR_CODE=1
    stop_daemon_idempotent
    break
  fi
  vlog "round $ROUND: daemon pid=$ROUND_PID port=$PORT externalStart=${EXTERNAL_START_MS}ms"

  # ---- daemon-internal startup (design D3): parse the structured event ----
  STARTUP_JSON="$(parse_startup_event "$DATA_DIR_ABS/.grain")"
  STARTUP_CODE=$?
  if [ "$STARTUP_CODE" -eq 3 ]; then
    cat >&2 <<'MSG'
ERROR: startup.timing event missing from .grain/daemon.log after a clean daemon start.

The binary under test does not emit the p0-residual-hardening task 2.1 structured
startup event (old build), or the event was rotated away. This harness refuses to
substitute the CLI parent clock for the daemon-internal startup time.

Actionable fix:
  1. rebuild the release binary from the current tree:
       cd /root/grain && cargo build -p grain --release
  2. re-run with --exe /root/grain/target/release/grain
  3. if the event is still absent, check .grain/daemon.log for the exact
     'startup.timing {"startupMs":...,"phases":[...]}' INFO line (task 2.1).
MSG
    RESULT_ERROR="round $ROUND: startup.timing event missing from daemon.log (old binary or rotated log); internal startup measurement impossible"
    RESULT_ERROR_CODE=3
    stop_daemon_idempotent
    break
  elif [ "$STARTUP_CODE" -ne 0 ]; then
    RESULT_ERROR="round $ROUND: malformed startup.timing event: $STARTUP_JSON"
    RESULT_ERROR_CODE=4
    stop_daemon_idempotent
    break
  fi
  printf '%s\n' "$STARTUP_JSON" > "$ROUND_DIR/startup.json"
  INTERNAL_START_MS="$(printf '%s' "$STARTUP_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin)["event"]["startupMs"])')"

  # ---- /health.ready + indexReady (external observation only) ----
  HEALTH_READY_MS=""
  HEALTH_JSON="$(wait_health "$PORT" ready 120)"
  HEALTH_CODE=$?
  if [ "$HEALTH_CODE" -ne 0 ]; then
    RESULT_ERROR="round $ROUND: /health.ready not reached: $HEALTH_JSON"
    RESULT_ERROR_CODE=1
    stop_daemon_idempotent
    break
  fi
  printf '%s\n' "$HEALTH_JSON" > "$ROUND_DIR/health-at-ready.json"
  INDEX_WAIT_START_NS="$(date +%s%N)"
  INDEX_HEALTH_JSON="$(wait_health "$PORT" indexReady 300)"
  INDEX_HEALTH_CODE=$?
  INDEX_WAIT_MS=$(( ($(date +%s%N) - INDEX_WAIT_START_NS) / 1000000 ))
  printf '%s\n' "$INDEX_HEALTH_JSON" > "$ROUND_DIR/health-index-ready.json"
  STATUS_JSON="$("$EXE" --data-dir "$DATA_DIR_ABS" index status --json 2>/dev/null)"
  STATUS_CODE=$?
  if [ "$STATUS_CODE" -eq 0 ] && [ -n "$STATUS_JSON" ]; then
    printf '%s\n' "$STATUS_JSON" > "$ROUND_DIR/index-status.json"
  fi
  vlog "round $ROUND: internalStartup=${INTERNAL_START_MS}ms external=${EXTERNAL_START_MS}ms indexReadyWait=${INDEX_WAIT_MS}ms"

  # ---- steady-state RSS (ready + 2 s settle, 3 samples 1 s apart) ----
  RSS_PRE="$ROUND_DIR/rss-pre.tsv"
  measure_steady "$ROUND_PID" "round$ROUND/steady" "$RSS_PRE"
  vlog "round $ROUND: steady RSS sampled ($(wc -l < "$RSS_PRE") samples)"

  # ---- CLI hot median: 20 end-to-end CLI search commands ----
  CLI_FILE="$ROUND_DIR/cli.tsv"
  : > "$CLI_FILE"
  CLI_TOTAL_MS=0
  CLI_FAILURES=0
  PASSES=$(( (CLI_RUNS + 9) / 10 ))
  for pass in $(seq 1 "$PASSES"); do
    for query in "${QUERIES[@]}"; do
      [ "$(wc -l < "$CLI_FILE")" -ge "$CLI_RUNS" ] && break 2
      Q_START_NS="$(date +%s%N)"
      Q_OUT="$("$EXE" --data-dir "$DATA_DIR_ABS" notes search "$query" --limit 20 --json 2>/dev/null)"
      Q_CODE=$?
      Q_MS=$(( ($(date +%s%N) - Q_START_NS) / 1000000 ))
      CLI_TOTAL_MS=$((CLI_TOTAL_MS + Q_MS))
      [ "$Q_CODE" -eq 0 ] || CLI_FAILURES=$((CLI_FAILURES + 1))
      Q_HITS="$(printf '%s' "$Q_OUT" | python3 -c 'import json,sys
try:
    print(json.load(sys.stdin).get("totalHits") or "")
except Exception:
    print("")' 2>/dev/null || true)"
      printf '%s\t%s\t%s\t%s\t%s\n' "$ROUND" "$query" "$Q_CODE" "$Q_MS" "$Q_HITS" >> "$CLI_FILE"
    done
  done
  vlog "round $ROUND: CLI hot $(wc -l < "$CLI_FILE") runs, total=${CLI_TOTAL_MS}ms, failures=$CLI_FAILURES"

  # ---- MCP query/write latency (bounded, auxiliary; does not gate the measurement) ----
  MCP_JSON="$ROUND_DIR/mcp.json"
  if [ "$MCP_SAMPLES" -gt 0 ]; then    python3 "$MCP_HELPER" "$PORT" "$DATA_DIR_ABS/.grain/token" "$MCP_JSON" "$MCP_SAMPLES" > /dev/null 2> "$ROUND_DIR/mcp-probe.stderr.log" || true
    vlog "round $ROUND: MCP probes recorded"
  else
    printf '{"tokenPresent":null,"samples":[],"errors":["disabled by --mcp-samples 0"]}\n' > "$MCP_JSON"
  fi

  # ---- auxiliary RSS after CLI/MCP traffic (not the §9.1 idle budget) ----
  RSS_POST="$ROUND_DIR/rss-post.tsv"
  measure_steady "$ROUND_PID" "round$ROUND/after-cli" "$RSS_POST"

  # ---- stop daemon + cleanliness check ----
  STOP_NS="$(date +%s%N)"
  STOP_OUT="$("$EXE" --data-dir "$DATA_DIR_ABS" daemon stop 2>&1)"
  STOP_CODE=$?
  STOP_MS=$(( ($(date +%s%N) - STOP_NS) / 1000000 ))
  STOPPED=false
  FORCED=false
  if wait_pid_gone "$ROUND_PID" 30; then
    STOPPED=true
  else
    FORCED=true
    kill -TERM "$ROUND_PID" 2>/dev/null || true
    if ! wait_pid_gone "$ROUND_PID" 5; then kill -KILL "$ROUND_PID" 2>/dev/null || true; fi
    wait_pid_gone "$ROUND_PID" 5 && STOPPED=true
  fi
  RESIDUAL=0
  # Only real daemon processes count as residual: the harness scripts themselves
  # also carry `--data-dir <dir>` in their command line, so match the daemon
  # invocation shape (`... --data-dir <dir> daemon start [--foreground]`).
  for rpid in $(pgrep -f -- "--data-dir $DATA_DIR_ABS daemon start" 2>/dev/null || true); do
    [ "$rpid" = "$$" ] && continue
    [ "$rpid" = "$PPID" ] && continue
    RESIDUAL=$((RESIDUAL + 1))
  done
  echo "$STOP_OUT" > "$ROUND_DIR/daemon-stop.out.log"

  python3 - "$ROUND_DIR/meta.json" <<PY
import json, sys
json.dump({
    "round": $ROUND,
    "port": $PORT,
    "daemonPid": $ROUND_PID,
    "externalStartupMs": $EXTERNAL_START_MS,
    "indexReadyWaitMs": $INDEX_WAIT_MS,
    "stop": {"exitCode": $STOP_CODE, "processExited": $([ "$STOPPED" = "true" ] && echo True || echo False), "forced": $([ "$FORCED" = "true" ] && echo True || echo False), "wallMs": $STOP_MS, "residualProcesses": $RESIDUAL},
    "cliFailures": $CLI_FAILURES,
    "corpusNotes": $(find "$DATA_DIR_ABS/notes" -name '*.md' 2>/dev/null | wc -l | tr -d ' '),
}, open(sys.argv[1], "w", encoding="utf-8"), ensure_ascii=False, indent=2)
print("round $ROUND metadata written")
PY
  vlog "round $ROUND: daemon stopped (exit=$STOP_CODE exited=$STOPPED forced=$FORCED residual=$RESIDUAL)"

  if [ "$STOPPED" != "true" ] || [ "$RESIDUAL" -ne 0 ]; then
    RESULT_ERROR="round $ROUND: daemon did not stop cleanly (exited=$STOPPED residual=$RESIDUAL)"
    RESULT_ERROR_CODE=1
    break
  fi

  if [ "$ROUND" -lt "$REPS" ]; then
    # WSL2/ext4 writeback must settle between rounds: starting the next daemon
    # immediately after the previous stop can block on the ext4 journal (seen as
    # 400-650 ms in the `lock` phase) and bias the startup measurement. This is
    # a fixed measurement condition, applied to every rep.
    sync 2>/dev/null || true
    sleep "${GRAIN_ROUND_COOLDOWN_S:-2}"
  fi
done

# ---------------------------------------------------------------------------
# 3. provenance + aggregate JSON (only script-generated numbers; no estimates)
# ---------------------------------------------------------------------------
KERNEL="$(uname -r 2>/dev/null || echo unknown)"
OS_VERSION="unknown"; OS_CAPTION="unknown"; OS_ID="linux"
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  OS_VERSION="${VERSION_ID:-unknown}"
  OS_CAPTION="${PRETTY_NAME:-${NAME:-unknown}}"
  OS_ID="${ID:-linux}"
fi
ARCH_RAW="$(uname -m 2>/dev/null || echo unknown)"
case "$ARCH_RAW" in x86_64|amd64) ARCH="x86_64" ;; aarch64|arm64) ARCH="aarch64" ;; *) ARCH="$ARCH_RAW" ;; esac
IS_WSL2=false
printf '%s' "$KERNEL" | grep -qi microsoft && IS_WSL2=true
VM_OR_PHYSICAL="unknown"; VM_BASIS="systemd-detect-virt unavailable"
if command -v systemd-detect-virt >/dev/null 2>&1; then
  VIRT="$(systemd-detect-virt 2>/dev/null || echo none)"
  VM_BASIS="systemd-detect-virt -> ${VIRT:-unknown}"
  if [ "$VIRT" = "none" ]; then VM_OR_PHYSICAL="physical"; else VM_OR_PHYSICAL="vm"; fi
elif [ "$IS_WSL2" = "true" ]; then
  VM_OR_PHYSICAL="vm"; VM_BASIS="WSL2 kernel detected (systemd-detect-virt unavailable)"
fi
CPU_MODEL="$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | sed 's/.*: //' || true)"
[ -n "$CPU_MODEL" ] || CPU_MODEL="unknown"
LOGICAL_CORES="$(nproc 2>/dev/null || echo unknown)"
PHYSICAL_CORES="null"
if command -v lscpu >/dev/null 2>&1; then
  PC="$(lscpu -p=CORE,SOCKET 2>/dev/null | grep -v '^#' | sort -u | wc -l | tr -d ' ')"
  [ "${PC:-0}" -gt 0 ] 2>/dev/null && PHYSICAL_CORES="$PC"
fi
CPU_MAX_CLOCK="null"
if [ -r /sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq ]; then
  CPU_MAX_CLOCK="$(awk '{printf "%d", $1/1000}' /sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq 2>/dev/null || echo null)"
fi
RAM_MB="null"
[ -r /proc/meminfo ] && RAM_MB="$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo 2>/dev/null || echo null)"
DISK_TYPE="unknown"; DISK_SOURCE="lsblk unavailable"
if command -v lsblk >/dev/null 2>&1; then
  ROTA="$(lsblk -d -no ROTA "$FS_SOURCE" 2>/dev/null | head -1 || true)"
  if [ "$ROTA" = "0" ]; then DISK_TYPE="SSD"; DISK_SOURCE="lsblk ROTA=0"; elif [ "$ROTA" = "1" ]; then DISK_TYPE="HDD"; DISK_SOURCE="lsblk ROTA=1"; fi
fi
POWER_PLAN="unknown"; POWER_SOURCE="unavailable"
if [ -r /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor ]; then
  POWER_PLAN="governor=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null)"; POWER_SOURCE="/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
fi
if command -v powerprofilesctl >/dev/null 2>&1; then
  PROF="$(powerprofilesctl get 2>/dev/null || true)"; [ -n "$PROF" ] && POWER_PLAN="$POWER_PLAN; power-profile=$PROF"
fi
RUSTC_VERSION="$(rustc --version 2>/dev/null || echo 'unknown (rustc not on PATH)')"
IS_CI=false; CI_PROVIDER="null"; RUNNER_NAME="null"
[ "${GITHUB_ACTIONS:-}" = "true" ] && { IS_CI=true; CI_PROVIDER='"github-actions"'; }
[ "$IS_CI" = "true" ] && RUNNER_NAME="\"${RUNNER_NAME:-unknown}\""
if [ -z "$REP_OVERRIDE" ]; then
  OS_SLUG="$(printf '%s' "$OS_ID" | tr -d '.-')$(printf '%s' "$OS_VERSION" | tr -d '.')"
  if [ "$IS_WSL2" = "true" ]; then REP="wsl2-${OS_SLUG}-dev-01"
  elif [ "$IS_CI" = "true" ]; then REP="linux-ci-${OS_SLUG}-01"
  else REP="linux-native-${OS_SLUG}-dev-01"; fi
else
  REP="$REP_OVERRIDE"
fi
HOST_NAME="$(hostname 2>/dev/null || echo unknown)"
GRAIN_PROCS="$(pgrep -c -x grain 2>/dev/null | head -1)"; GRAIN_PROCS="${GRAIN_PROCS:-0}"
CARGO_PROCS="$(pgrep -c -x cargo 2>/dev/null | head -1)"; CARGO_PROCS="${CARGO_PROCS:-0}"
RUSTC_PROCS="$(pgrep -c -x rustc 2>/dev/null | head -1)"; RUSTC_PROCS="${RUSTC_PROCS:-0}"
CONCURRENCY_NOTE="Other builds/tests/daemons may run on this host while the harness runs; process counts are captured at the end of the run. Absolute CLI/MCP latencies are noisier on a busy host; per-process RSS is unaffected."
CORPUS_NOTES="$(find "$DATA_DIR_ABS/notes" -name '*.md' 2>/dev/null | wc -l | tr -d ' ')"
CORPUS_BYTES="$(find "$DATA_DIR_ABS/notes" -name '*.md' -printf '%s\n' 2>/dev/null | awk '{s+=$1} END {print s+0}')"
GENERATED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
HARNESS_CMD="bash preflight/p0-bench/measure-daemon-linux.sh --data-dir $DATA_DIR_ABS --exe $EXE --out $OUT --reps $REPS --docs $DOCS$([ "$SKIP_REBUILD" -eq 1 ] && echo ' --skip-rebuild') --cli-runs $CLI_RUNS --mcp-samples $MCP_SAMPLES${REP_OVERRIDE:+ --rep $REP_OVERRIDE}"
PREPARE_PERFORMED=false
[ "$SKIP_REBUILD" -eq 0 ] && PREPARE_PERFORMED=true

export EV_OUT="$OUT" EV_WORK_DIR="$WORK_DIR" EV_ROUNDS_JSONL="$ROUNDS_JSONL" \
  EV_PREPARE_JSON="$PREPARE_JSON" EV_PREPARE_STEPS="$PREPARE_STEPS_FILE" EV_PREPARE_ELAPSED_MS="$PREPARE_ELAPSED_MS" \
  EV_REP="$REP" EV_KERNEL="$KERNEL" EV_OS_VERSION="$OS_VERSION" EV_OS_CAPTION="$OS_CAPTION" \
  EV_ARCH="$ARCH" EV_VM_OR_PHYSICAL="$VM_OR_PHYSICAL" EV_VM_BASIS="$VM_BASIS" EV_IS_WSL2="$IS_WSL2" \
  EV_CPU_MODEL="$CPU_MODEL" EV_PHYSICAL_CORES="$PHYSICAL_CORES" EV_LOGICAL_CORES="$LOGICAL_CORES" \
  EV_CPU_MAX_CLOCK="$CPU_MAX_CLOCK" EV_RAM_MB="$RAM_MB" EV_FS_TYPE="$FS_TYPE" EV_FS_SOURCE="$FS_SOURCE" \
  EV_DATA_DIR="$DATA_DIR_ABS" EV_DISK_TYPE="$DISK_TYPE" EV_DISK_SOURCE="$DISK_SOURCE" \
  EV_POWER_PLAN="$POWER_PLAN" EV_POWER_SOURCE="$POWER_SOURCE" EV_RUSTC="$RUSTC_VERSION" \
  EV_EXE="$EXE" EV_EXE_SHA256="$EXE_SHA256" EV_EXE_BYTES="$EXE_BYTES" EV_EXE_MTIME="$EXE_MTIME" \
  EV_IS_CI="$IS_CI" EV_CI_PROVIDER="$CI_PROVIDER" EV_RUNNER_NAME="$RUNNER_NAME" EV_HOST_NAME="$HOST_NAME" \
  EV_GRAIN_PROCS="$GRAIN_PROCS" EV_CARGO_PROCS="$CARGO_PROCS" EV_RUSTC_PROCS="$RUSTC_PROCS" \
  EV_CONCURRENCY_NOTE="$CONCURRENCY_NOTE" EV_DOCS="$DOCS" EV_CORPUS_NOTES="$CORPUS_NOTES" \
  EV_CORPUS_BYTES="$CORPUS_BYTES" EV_GENERATED_AT="$GENERATED_AT" EV_HARNESS_CMD="$HARNESS_CMD" \
  EV_REPS="$REPS" EV_CLI_RUNS="$CLI_RUNS" EV_MCP_SAMPLES="$MCP_SAMPLES" EV_SKIP_REBUILD="$SKIP_REBUILD" \
  EV_RESULT_ERROR="$RESULT_ERROR" EV_RESULT_ERROR_CODE="$RESULT_ERROR_CODE" EV_REPO_ROOT="$REPO_ROOT"

python3 - <<'PY'
import glob
import json
import os
import statistics

def env(name, default=""):
    value = os.environ.get(name)
    return default if value is None else value

def json_or_none(text):
    if text in ("", "null", None):
        return None
    try:
        return json.loads(text)
    except ValueError:
        return text

def as_int(value):
    try:
        return int(value)
    except (TypeError, ValueError):
        return None

def as_float(value):
    try:
        return float(value)
    except (TypeError, ValueError):
        return None

def read_tsv(path):
    rows = []
    try:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                parts = line.rstrip("\n").split("\t")
                rows.append(parts)
    except OSError:
        return rows
    return rows

def rss_summary(tsv_path, phase):
    rows = read_tsv(tsv_path)
    samples = []
    for parts in rows:
        if len(parts) != 7:
            continue
        phase_name, at, rss, hwm, peak, anon, file_pages = parts
        samples.append({
            "phase": phase_name, "at": at,
            "vmRssKb": as_int(rss), "vmRssMb": round((as_int(rss) or 0) / 1024.0, 2),
            "vmHwmKb": as_int(hwm), "vmHwmMb": round((as_int(hwm) or 0) / 1024.0, 2),
            "vmPeakKb": as_int(peak), "vmPeakMb": round((as_int(peak) or 0) / 1024.0, 2),
            "rssAnonKb": as_int(anon), "rssFileKb": as_int(file_pages),
        })
    rss_values = sorted(s["vmRssMb"] for s in samples if s["vmRssMb"] is not None)
    anon_values = sorted(s["rssAnonKb"] for s in samples if s["rssAnonKb"] is not None)
    return {
        "phase": phase,
        "samples": samples,
        "vmRssMedianMb": statistics.median(rss_values) if rss_values else None,
        "vmRssMaxMb": max(rss_values) if rss_values else None,
        "vmHwmMaxMb": max((s["vmHwmMb"] for s in samples), default=None),
        "vmPeakMaxMb": max((s["vmPeakMb"] for s in samples), default=None),
        "rssAnonMedianKb": statistics.median(anon_values) if anon_values else None,
    }

def cli_summary(tsv_path):
    rows = read_tsv(tsv_path)
    samples = []
    for parts in rows:
        if len(parts) != 5:
            continue
        round_no, query, code, ms, hits = parts
        samples.append({
            "round": as_int(round_no), "query": query, "exitCode": as_int(code),
            "wallMs": as_int(ms), "totalHits": as_int(hits) if hits not in ("", "None") else None,
        })
    walls = sorted(s["wallMs"] for s in samples if s["wallMs"] is not None)
    def pct(values, p):
        if not values:
            return None
        rank = int(-(-p * len(values) // 100)) - 1
        rank = max(0, min(rank, len(values) - 1))
        return values[rank]
    return {
        "method": "end-to-end CLI command wall time: process start -> exit (includes process spawn + IPC + search); §9.1 'CLI hot median' basis",
        "command": "grain --data-dir <tmp> notes search <q> --limit 20 --json",
        "count": len(samples),
        "allExitZero": all(s["exitCode"] == 0 for s in samples) if samples else False,
        "samples": samples,
        "wallMinMs": walls[0] if walls else None,
        "wallP50Ms": statistics.median(walls) if walls else None,
        "wallP95Ms": pct(walls, 0.95),
        "wallMaxMs": walls[-1] if walls else None,
    }

def mcp_summary(path):
    try:
        with open(path, encoding="utf-8") as handle:
            record = json.load(handle)
    except (OSError, ValueError) as error:
        return {"error": f"unreadable MCP probe output: {error}", "samples": []}
    samples = record.get("samples") or []
    by_kind = {}
    for sample in samples:
        by_kind.setdefault(sample.get("kind"), []).append(sample)
    summary = {"method": "stateless HTTP /mcp JSON-RPC tools/call round-trip wall (protocol 2026-07-28, Bearer token from .grain/token); auxiliary latency samples, not a §9.1 budget row",
               "tokenPresent": record.get("tokenPresent"), "errors": record.get("errors") or [], "kinds": {}}
    for kind, entries in by_kind.items():
        walls = sorted(entry["wallMs"] for entry in entries if isinstance(entry.get("wallMs"), (int, float)))
        summary["kinds"][kind] = {
            "count": len(entries),
            "okCount": sum(1 for entry in entries if entry.get("ok")),
            "wallP50Ms": statistics.median(walls) if walls else None,
            "wallMaxMs": max(walls) if walls else None,
            "samples": entries,
        }
    return summary

rounds = []
round_dirs = sorted(glob.glob(os.path.join(env("EV_WORK_DIR"), "round-*")),
                    key=lambda path: as_int(path.rsplit("-", 1)[-1]) or 0)
for path in round_dirs:
    number = as_int(path.rsplit("-", 1)[-1])
    if number is None:
        continue
    try:
        startup = json.load(open(os.path.join(path, "startup.json"), encoding="utf-8"))
    except (OSError, ValueError):
        startup = None
    try:
        meta = json.load(open(os.path.join(path, "meta.json"), encoding="utf-8"))
    except (OSError, ValueError):
        meta = {}
    try:
        health = json.load(open(os.path.join(path, "health-at-ready.json"), encoding="utf-8"))
    except (OSError, ValueError):
        health = None
    try:
        status = json.load(open(os.path.join(path, "index-status.json"), encoding="utf-8"))
    except (OSError, ValueError):
        status = None
    rss_pre = rss_summary(os.path.join(path, "rss-pre.tsv"), f"round{number}/steady")
    rss_post = rss_summary(os.path.join(path, "rss-post.tsv"), f"round{number}/after-cli")
    cli = cli_summary(os.path.join(path, "cli.tsv"))
    mcp = mcp_summary(os.path.join(path, "mcp.json"))
    event = (startup or {}).get("event") or {}
    phases = event.get("phases") or []
    phase_names = [phase.get("name") for phase in phases if isinstance(phase, dict)]
    last_phase = phases[-1].get("ms") if phases and isinstance(phases[-1], dict) else None
    rounds.append({
        "round": number,
        "port": meta.get("port"),
        "daemonPid": meta.get("daemonPid"),
        "startup": {
            "method": "internal = last structured startup.timing event in .grain/daemon.log (daemon monotonic clock, cumulative phases; §9.1 basis); external = CLI parent clock around `grain daemon start` (AUXILIARY only)",
            "eventPresent": startup is not None and startup.get("event") is not None,
            "internalStartupMs": event.get("startupMs"),
            "internalPhases": phases,
            "internalPhaseNames": phase_names,
            "internalLastPhaseMs": last_phase,
            "internalPhasesConsistent": (last_phase is not None and event.get("startupMs") is not None and last_phase <= event.get("startupMs") + 1.0),
            "internalSource": ".grain/daemon.log",
            "internalEventLine": (startup or {}).get("line"),
            "externalStartupMs": meta.get("externalStartupMs"),
            "indexReadyWaitMs": meta.get("indexReadyWaitMs"),
        },
        "healthAtReady": health,
        "indexStatus": status,
        "steadyRss": rss_pre,
        "cliHot": cli,
        "mcpLatency": mcp,
        "auxiliaryRssAfterCli": rss_post,
        "stop": meta.get("stop") or {},
    })

internal_values = [r["startup"]["internalStartupMs"] for r in rounds if isinstance(r["startup"].get("internalStartupMs"), (int, float))]
external_values = [r["startup"]["externalStartupMs"] for r in rounds if isinstance(r["startup"].get("externalStartupMs"), (int, float))]
rss_values = [r["steadyRss"]["vmRssMedianMb"] for r in rounds if isinstance(r["steadyRss"].get("vmRssMedianMb"), (int, float))]
cli_p50 = [r["cliHot"]["wallP50Ms"] for r in rounds if isinstance(r["cliHot"].get("wallP50Ms"), (int, float))]
cli_p95 = [r["cliHot"]["wallP95Ms"] for r in rounds if isinstance(r["cliHot"].get("wallP95Ms"), (int, float))]
mcp_query_p50 = []
mcp_write_p50 = []
for r in rounds:
    kinds = (r.get("mcpLatency") or {}).get("kinds") or {}
    if isinstance((kinds.get("query") or {}).get("wallP50Ms"), (int, float)): mcp_query_p50.append(kinds["query"]["wallP50Ms"])
    if isinstance((kinds.get("write") or {}).get("wallP50Ms"), (int, float)): mcp_write_p50.append(kinds["write"]["wallP50Ms"])

medians = {
    "internalStartupMs": statistics.median(internal_values) if internal_values else None,
    "externalStartupMs": statistics.median(external_values) if external_values else None,
    "steadyVmRssMb": statistics.median(rss_values) if rss_values else None,
    "cliHotP50Ms": statistics.median(cli_p50) if cli_p50 else None,
    "cliHotP95Ms": statistics.median(cli_p95) if cli_p95 else None,
    "mcpQueryP50Ms": statistics.median(mcp_query_p50) if mcp_query_p50 else None,
    "mcpWriteP50Ms": statistics.median(mcp_write_p50) if mcp_write_p50 else None,
    "internalStartupSamples": internal_values,
    "externalStartupSamples": external_values,
    "rounds": len(rounds),
}

TARGET_STARTUP = 300.0
TARGET_RSS = 80.0
TARGET_CLI = 50.0

def verdict(value, target):
    if value is None:
        return "missing"
    return "pass" if value <= target else "fail"

budget = {
    "startupInternalMs": {
        "target": f"<= {TARGET_STARTUP:g} ms",
        "thresholdKind": "expected",
        "thresholdSource": "docs/architecture.md §9.1 (expected threshold; actual requires design D2 review)",
        "measured": medians["internalStartupMs"],
        "status": verdict(medians["internalStartupMs"], TARGET_STARTUP),
        "note": "daemon-internal startup.timing event (design D3) — the only §9.1 startup basis; the CLI parent-clock observation is auxiliary.",
    },
    "daemonSteadyRssMb": {
        "target": f"<= {TARGET_RSS:g} MB",
        "thresholdKind": "expected",
        "thresholdSource": "docs/architecture.md §9.1",
        "measured": medians["steadyVmRssMb"],
        "status": verdict(medians["steadyVmRssMb"], TARGET_RSS),
        "note": "VmRSS from /proc/<pid>/status after ready+2s settle (3 samples 1s apart, median), then median across reps.",
    },
    "cliHotMedianMs": {
        "target": f"<= {TARGET_CLI:g} ms",
        "thresholdKind": "expected",
        "thresholdSource": "docs/architecture.md §9.1",
        "measured": medians["cliHotP50Ms"],
        "status": verdict(medians["cliHotP50Ms"], TARGET_CLI),
        "note": "20 end-to-end CLI search commands per rep (process spawn + IPC + search), median; not a daemon-internal query p50/p95.",
    },
    "externalStartupAuxiliaryMs": {
        "target": "none (auxiliary; §9.1 budget is the internal clock)",
        "thresholdKind": "none",
        "measured": medians["externalStartupMs"],
        "status": "auxiliary-not-compared",
        "note": "CLI parent-clock start wall (includes process creation); recorded separately and never compared with the §9.1 300 ms budget (design D3).",
    },
    "mcpQueryP50Ms": {
        "target": "none in §9.1 (supplementary MCP round-trip latency)",
        "thresholdKind": "none",
        "measured": medians["mcpQueryP50Ms"],
        "status": "measured-no-budget",
        "note": "HTTP /mcp kb_search round-trip on the real daemon; auxiliary.",
    },
    "mcpWriteP50Ms": {
        "target": "none in §9.1 (supplementary MCP round-trip latency)",
        "thresholdKind": "none",
        "measured": medians["mcpWriteP50Ms"],
        "status": "measured-no-budget",
        "note": "HTTP /mcp kb_store round-trip on the real daemon; auxiliary.",
    },
}

stop_records = [r.get("stop") or {} for r in rounds]
cleanup_ok = all(record.get("processExited") is True and not record.get("forced") and (record.get("residualProcesses") in (0, None)) for record in stop_records) if rounds else False
cli_ok = all(r["cliHot"]["count"] >= 1 and r["cliHot"]["allExitZero"] for r in rounds) if rounds else False
startup_ok = bool(rounds) and len(internal_values) == len(rounds)
measurement_ok = (not env("EV_RESULT_ERROR")) and len(rounds) == as_int(env("EV_REPS")) and cleanup_ok and cli_ok and startup_ok

def load_prepare_steps():
    steps = []
    try:
        with open(env("EV_PREPARE_STEPS"), encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                try:
                    steps.append(json.loads(line))
                except ValueError:
                    continue
    except OSError:
        pass
    return steps

def load_json_or_none(path):
    try:
        with open(path, encoding="utf-8") as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return None

result = {
    "v": 1,
    "schema": "grain-p0-residual-hardening-daemon-linux-v1",
    "schemaFamily": "grain-daemon-measurement",
    "kind": "daemon-50k",
    "platform": "linux",
    "status": "pass" if measurement_ok else "failed",
    "statusSemantics": "pass = all requested reps completed on a real daemon with a validated daemon-internal startup.timing event, steady RSS + CLI hot samples, and clean daemon stop (no forced kill / residual process). §9.1 budget pass/fail is reported separately in budgetComparison (a budget miss does not rewrite the raw measurement as passing).",
    "repId": env("EV_REP"),
    "processBoundary": {
        "kind": "daemon",
        "description": "Real `grain daemon start` process + real CLI client + real HTTP /mcp endpoint measured by this harness; `grain bench` is NOT used here.",
        "daemonPids": [r.get("daemonPid") for r in rounds],
    },
    "corpusSource": {
        "kind": "synthetic",
        "docs": as_int(env("EV_DOCS")),
        "notesOnDisk": as_int(env("EV_CORPUS_NOTES")),
        "bytes": as_int(env("EV_CORPUS_BYTES")),
        "generator": "preflight/p0-bench/gen-50k.sh -> preflight/p0-bench/gen-50k.py (deterministic, seed 20261205)",
        "shape": "notes/<project>/<year>/<month>/note-NNNNN.md, ~600 B, CJK+ASCII frontmatter+body",
        "note": "Synthetic, not a real user corpus. Public (non-synthetic) corpus evidence is produced separately by preflight/corpus/fetch-public-corpus.py and archived under preflight/results/p0-residual-hardening/corpus/ (task 5.3); synthetic and public numbers are reported separately.",
    },
    "measurementMethod": {
        "startupInternal": "last structured startup.timing event in .grain/daemon.log after a clean round launch (daemon monotonic clock; startupMs + cumulative phases[]); daemon.log* cleared before each rep; a missing event aborts with an actionable error (exit 3)",
        "startupExternal": "CLI parent clock: wall time of `grain daemon start` (includes process creation); AUXILIARY only, never compared with §9.1",
        "steadyRss": "Linux /proc/<pid>/status VmRSS/VmHWM/VmPeak/RssAnon/RssFile; ready + 2 s settle, 3 samples 1 s apart, median",
        "cliHotMedian": "20 x `grain notes search <q> --limit 20 --json` end-to-end wall (process start -> exit), 10 fixed queries x 2 passes; median",
        "mcpLatency": "bounded HTTP /mcp JSON-RPC `kb_search` / `kb_store` round-trips (protocol 2026-07-28, Bearer token from .grain/token); auxiliary, exact count in rounds[].mcpLatency",
        "rounds": f"{as_int(env('EV_REPS'))} fresh foreground daemon reps; each metric reported per rep and as a rep-median; raw samples kept in rounds[]",
        "samplingProtocol": "clear daemon.log* -> start foreground daemon -> parse internal startup event -> /health.ready -> wait /health.indexReady -> RSS samples (ready+2s, 3x1s) -> 20 CLI search commands -> MCP query/write samples -> RSS after traffic -> `grain daemon stop` and verify pid exit/no residual process",
        "harnessCommand": env("EV_HARNESS_CMD"),
        "note": "All numbers are measured by this harness on this host; nothing is copied from `grain bench` or estimated.",
    },
    "provenance": {
        "repId": env("EV_REP"),
        "platform": "linux",
        "osVersion": env("EV_OS_VERSION"),
        "osCaption": env("EV_OS_CAPTION"),
        "kernel": env("EV_KERNEL"),
        "arch": env("EV_ARCH"),
        "vmOrPhysical": env("EV_VM_OR_PHYSICAL"),
        "vmOrPhysicalBasis": env("EV_VM_BASIS"),
        "wsl2": env("EV_IS_WSL2") == "true",
        "native": env("EV_IS_WSL2") != "true",
        "cpuModel": env("EV_CPU_MODEL"),
        "physicalCores": as_int(env("EV_PHYSICAL_CORES")),
        "logicalCores": as_int(env("EV_LOGICAL_CORES")),
        "cpuMaxClockMhz": as_int(env("EV_CPU_MAX_CLOCK")),
        "ramMb": as_int(env("EV_RAM_MB")),
        "dataDirFs": env("EV_FS_TYPE"),
        "dataDirFsSource": env("EV_FS_SOURCE"),
        "diskType": env("EV_DISK_TYPE"),
        "diskTypeSource": env("EV_DISK_SOURCE"),
        "powerPlan": env("EV_POWER_PLAN"),
        "powerPlanSource": env("EV_POWER_SOURCE"),
        "rustc": env("EV_RUSTC"),
        "binary": env("EV_EXE"),
        "binaryBytes": as_int(env("EV_EXE_BYTES")),
        "binaryTimestamp": env("EV_EXE_MTIME"),
        "binarySha256": env("EV_EXE_SHA256"),
        "dataDir": env("EV_DATA_DIR"),
        "runner": {"kind": "ci-runner" if env("EV_IS_CI") == "true" else "developer-host",
                   "isCi": env("EV_IS_CI") == "true",
                   "ciProvider": json_or_none(env("EV_CI_PROVIDER")),
                   "runnerName": json_or_none(env("EV_RUNNER_NAME"))},
        "hostIdentity": {"hostName": env("EV_HOST_NAME"),
                          "hostIdentityNote": "Linux/WSL2 measurement host identified by hostname/REP only; no user name, user path or token is recorded."},
        "concurrency": {"processCounts": {"grain": as_int(env("EV_GRAIN_PROCS")), "cargo": as_int(env("EV_CARGO_PROCS")), "rustc": as_int(env("EV_RUSTC_PROCS"))},
                         "note": env("EV_CONCURRENCY_NOTE")},
        "concurrencyNote": env("EV_CONCURRENCY_NOTE"),
        "collectedAt": env("EV_GENERATED_AT"),
        "samplingProtocol": "same as measurementMethod.samplingProtocol",
        "notes": [
            "Unavailable best-effort fields are null/unknown, never guessed.",
            "The §9.1 startup budget uses the daemon-internal startup.timing event only; externalStartupMs is auxiliary.",
            "REP changes (kernel/OS build, hardware, WSL2 version, power policy) invalidate historical thresholds; see preflight/p0-bench/REP.md.",
        ],
    },
    "settings": {"path": ".grain/settings.json", "daemonPort": "one idle ephemeral port per rep", "daemonStartTimeoutSeconds": 600},
    "startupMeasurement": {
        "budgetBasis": "internal",
        "internalEvent": "startup.timing {startupMs, phases[]} in .grain/daemon.log (last occurrence; rotated daemon.log.N tolerated)",
        "internalSamples": internal_values,
        "internalMedianMs": medians["internalStartupMs"],
        "externalSamples": external_values,
        "externalMedianMs": medians["externalStartupMs"],
        "externalAuxiliary": True,
        "comparedWithBudget": "internalStartupMs only",
        "note": "The CLI parent-clock startup time is recorded separately and is never compared with the §9.1 300 ms budget (design D3).",
    },
    "preparation": {
        "performed": env("EV_SKIP_REBUILD") != "1",
        "skipRebuild": env("EV_SKIP_REBUILD") == "1",
        "elapsedMs": as_int(env("EV_PREPARE_ELAPSED_MS")),
        "steps": load_prepare_steps(),
    },
    "rounds": rounds,
    "medians": medians,
    "budgetComparison": budget,
    "cleanup": {
        "daemonsStopped": cleanup_ok,
        "forcedStops": sum(1 for record in stop_records if record.get("forced")),
        "residualProcesses": sum((record.get("residualProcesses") or 0) for record in stop_records),
        "note": "Each rep calls `grain daemon stop` and verifies the measured pid exits without a forced kill; pgrep checks for residual processes whose command line targets this data dir.",
    },
    "error": None if measurement_ok else (env("EV_RESULT_ERROR") or "measurement did not complete"),
    "errorCode": as_int(env("EV_RESULT_ERROR_CODE")) or (0 if measurement_ok else 1),
    "generatedAt": env("EV_GENERATED_AT"),
    "limitations": [
        "Synthetic 50k corpus (uniform ~600 B notes, small vocabulary, no deletes/updates/tombstones, no 8 MiB bodies): absolute latency is optimistic vs. real notes (§9.4 caveat R10).",
        "Public/real corpus evidence is produced separately (task 5.3); synthetic corpus numbers do not claim to represent user corpora.",
        "RSS includes mmap'd Tantivy index pages (§9.4); VmHWM/VmPeak cover the rep's process lifetime, the steady budget is the ready+2s VmRSS median.",
        "CLI hot median includes CLI process spawn + IPC + search; it is not a daemon-internal query p50/p95 and must not be compared with those.",
        "WSL2 is not native Linux: results carry repId wsl2-ubuntu2204-dev-01 and are informational for the native Linux REP (task 6.2).",
        "MCP latency samples are bounded auxiliary probes; a write probe mutates the temporary data dir only.",
        "Host concurrency is recorded in provenance; absolute latency may be noisier on a busy host.",
    ],
}

out = env("EV_OUT")
os.makedirs(os.path.dirname(os.path.abspath(out)) or ".", exist_ok=True)
tmp = out + ".tmp"
with open(tmp, "w", encoding="utf-8") as handle:
    json.dump(result, handle, ensure_ascii=False, indent=2)
    handle.write("\n")
os.replace(tmp, out)
print("wrote", out)
print("RESULT linux daemon: status=%s internalStartup=%sms externalStartupAux=%sms steadyRss=%sMB cliHotP50=%sms rounds=%s rep=%s error=%s" % (
    result["status"], medians["internalStartupMs"], medians["externalStartupMs"], medians["steadyVmRssMb"],
    medians["cliHotP50Ms"], len(rounds), env("EV_REP"), result["error"]))
PY

FINAL_STATUS="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1], encoding="utf-8")).get("status"))' "$OUT" 2>/dev/null || echo unknown)"
if [ -n "$RESULT_ERROR" ]; then
  echo "ERROR: $RESULT_ERROR" >&2
  exit "${RESULT_ERROR_CODE:-1}"
fi
if [ "$FINAL_STATUS" != "pass" ]; then
  echo "measurement status is not pass; see $OUT" >&2
  exit 1
fi
exit 0
