#!/usr/bin/env bash
# Reference Environment Profile (REP) host collector — Linux / WSL2.
#
# Emits one JSON host profile for a REP (design D2/D6 of the
# `p0-residual-hardening` change): OS version/build, kernel, architecture,
# VM/physical, WSL2/native marker, CPU model + physical/logical cores, RAM,
# data-directory filesystem, disk type, power/CPU governor, AV/indexer state
# (not applicable on Linux: reported, never invented), runner/host identity,
# concurrency note and collection timestamp.
#
# All values are measured on this host; unavailable values are reported as
# "unknown"/null with a source note. No user data, tokens or secrets are read.
#
# REP ids (see preflight/p0-bench/REP.md):
#   wsl2-ubuntu2204-dev-01      WSL2 Ubuntu 22.04 developer host (default here)
#   linux-ci-ubuntu2204-01      Linux CI native ubuntu-22.04 (CI env detected)
#   linux-native-ubuntu2204-dev-01  native (non-WSL2) Linux developer box
#
# Usage:
#   bash preflight/p0-bench/collect-host-profile.sh
#   bash preflight/p0-bench/collect-host-profile.sh --json --out /tmp/host-profile-linux.json
#   bash preflight/p0-bench/collect-host-profile.sh --data-dir /root/grain-data --rep wsl2-ubuntu2204-dev-01
#
# The JSON is always printed to stdout (the `--json` flag is accepted for the
# cross-platform acceptance command line); `--out` also writes it to a file.
set -uo pipefail

OUT=""
DATA_DIR=""
REP=""
JSON_FLAG=0

usage() {
  sed -n '2,30p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  echo ""
  echo "Options: --json  (print JSON to stdout; default), --out <path>, --data-dir <dir>, --rep <id>"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT="${2:-}"; shift 2 ;;
    --out=*) OUT="${1#*=}"; shift ;;
    --data-dir) DATA_DIR="${2:-}"; shift 2 ;;
    --data-dir=*) DATA_DIR="${1#*=}"; shift ;;
    --rep) REP="${2:-}"; shift 2 ;;
    --rep=*) REP="${1#*=}"; shift ;;
    --json) JSON_FLAG=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." 2>/dev/null && pwd || echo "")"
if [ -z "$DATA_DIR" ]; then
  # Default probe: $HOME (ext4 on a normal Linux/WSL2 install); never /mnt/*.
  DATA_DIR="$HOME"
fi
case "$DATA_DIR" in
  /mnt/*) DATA_PROBE_NOTE="/mnt/* (drvfs/9p) — NOT an acceptable Grain data directory; recorded as a warning, not hidden" ;;
  *) DATA_PROBE_NOTE="data-directory filesystem probe; the path itself is not recorded" ;;
esac

# --- basic OS / kernel / arch -------------------------------------------------
KERNEL="$(uname -r 2>/dev/null || echo unknown)"
ARCH_RAW="$(uname -m 2>/dev/null || echo unknown)"
case "$ARCH_RAW" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) ARCH="$ARCH_RAW" ;;
esac
OS_VERSION="unknown"; OS_CAPTION="unknown"; OS_BUILD="unknown"; OS_ID="linux"
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  OS_VERSION="${VERSION_ID:-unknown}"
  OS_BUILD="$OS_VERSION"
  OS_CAPTION="${PRETTY_NAME:-${NAME:-unknown}}"
  OS_ID="${ID:-linux}"
fi
IS_WSL2=0
if printf '%s' "$KERNEL" | grep -qi microsoft; then IS_WSL2=1; fi
if [ "$IS_WSL2" -eq 1 ]; then
  PLATFORM="linux"
  WSL2_OR_NATIVE_SOURCE="kernel release contains 'microsoft' -> WSL2 (not native Linux)"
else
  PLATFORM="linux"
  WSL2_OR_NATIVE_SOURCE="kernel release $(uname -r) has no Microsoft/WSL marker -> native Linux"
fi
NATIVE=$((1 - IS_WSL2))

# --- vm or physical -----------------------------------------------------------
VM_OR_PHYSICAL="unknown"; VM_BASIS="systemd-detect-virt unavailable"
if command -v systemd-detect-virt >/dev/null 2>&1; then
  VIRT="$(systemd-detect-virt 2>/dev/null || echo none)"
  VM_BASIS="systemd-detect-virt -> ${VIRT:-unknown}"
  if [ "$VIRT" = "none" ]; then VM_OR_PHYSICAL="physical"; else VM_OR_PHYSICAL="vm"; fi
elif [ "$IS_WSL2" -eq 1 ]; then
  VM_OR_PHYSICAL="vm"
  VM_BASIS="WSL2 kernel detected (systemd-detect-virt unavailable)"
fi

# --- CPU / RAM ----------------------------------------------------------------
CPU_MODEL="unknown"
if [ -r /proc/cpuinfo ]; then
  CPU_MODEL="$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | sed 's/.*: //' || true)"
  [ -n "$CPU_MODEL" ] || CPU_MODEL="unknown"
fi
LOGICAL_CORES="$(nproc 2>/dev/null || echo unknown)"
PHYSICAL_CORES="null"
if command -v lscpu >/dev/null 2>&1; then
  PHYSICAL_CORES="$(lscpu -p=CORE,SOCKET 2>/dev/null | grep -v '^#' | sort -u | wc -l | tr -d ' ')"
  [ "${PHYSICAL_CORES:-0}" -gt 0 ] 2>/dev/null || PHYSICAL_CORES="null"
fi
if [ "$PHYSICAL_CORES" = "null" ]; then
  PHYSICAL_CORES="null"
  PHYSICAL_CORES_NOTE="lscpu unavailable or does not expose CORE/SOCKET; physical cores unknown"
else
  PHYSICAL_CORES_NOTE="lscpu -p=CORE,SOCKET unique pairs"
fi
CPU_MAX_CLOCK="null"
if [ -r /sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq ]; then
  CPU_MAX_CLOCK="$(awk '{printf "%d", $1/1000}' /sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq 2>/dev/null || echo null)"
fi
RAM_MB="null"
if [ -r /proc/meminfo ]; then
  RAM_MB="$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo 2>/dev/null || echo null)"
fi

# --- data-directory filesystem / disk type ------------------------------------
# Probe the nearest existing ancestor; the collector never creates the target dir.
PROBE_DIR="$DATA_DIR"
while [ -n "$PROBE_DIR" ] && [ ! -d "$PROBE_DIR" ]; do
  parent="$(dirname "$PROBE_DIR")"
  [ "$parent" = "$PROBE_DIR" ] && break
  PROBE_DIR="$parent"
done
[ -n "$PROBE_DIR" ] || PROBE_DIR="/"
FS_TYPE="unknown"; FS_SOURCE="df -T unavailable"; FS_VOLUME="null"
if command -v df >/dev/null 2>&1; then
  FS_LINE="$(df -T "$PROBE_DIR" 2>/dev/null | tail -n +2 | head -1 || true)"
  if [ -n "$FS_LINE" ]; then
    FS_TYPE="$(printf '%s' "$FS_LINE" | awk '{print $2}')"
    FS_VOLUME="$(printf '%s' "$FS_LINE" | awk '{print $1}')"
    FS_SOURCE="df -T (nearest existing probe path; the path itself is not recorded)"
  fi
fi
DISK_TYPE="unknown"; DISK_SOURCE="lsblk unavailable"
if command -v lsblk >/dev/null 2>&1; then
  ROOT_SRC="$(df --output=source "$PROBE_DIR" 2>/dev/null | tail -n +2 | head -1 || true)"
  if [ -n "$ROOT_SRC" ]; then
    ROTA="$(lsblk -d -no ROTA "$ROOT_SRC" 2>/dev/null | head -1 || true)"
    if [ "$ROTA" = "0" ]; then DISK_TYPE="SSD"; DISK_SOURCE="lsblk ROTA=0"; \
    elif [ "$ROTA" = "1" ]; then DISK_TYPE="HDD"; DISK_SOURCE="lsblk ROTA=1"; fi
  fi
fi

# --- power / CPU governor -----------------------------------------------------
POWER_PLAN="unknown"; POWER_SOURCE="unavailable"; POWER_GUID="null"
if [ -r /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor ]; then
  POWER_PLAN="governor=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null)"
  POWER_SOURCE="/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
fi
if command -v powerprofilesctl >/dev/null 2>&1; then
  PROF="$(powerprofilesctl get 2>/dev/null || true)"
  if [ -n "$PROF" ]; then POWER_PLAN="$POWER_PLAN; power-profile=$PROF"; POWER_SOURCE="$POWER_SOURCE; powerprofilesctl"; fi
fi

# --- Defender / AV / indexer (Windows concept; honest not-applicable) --------
DEFENDER_AVAILABLE=false
DEFENDER_NOTE="not applicable on Linux (Microsoft Defender status is a Windows REP field)"
INDEXER_AVAILABLE=false
INDEXER_NOTE="not applicable on Linux (WSearch indexer is a Windows REP field)"
AV_NOTE="Linux AV/EDR not enumerated (best effort); no Defender/AV/indexer state is invented for Linux"

# --- runner / host identity / concurrency ------------------------------------
HOST_NAME="$(hostname 2>/dev/null || echo unknown)"
RUNNER_NAME_ENV="${RUNNER_NAME:-}"
IS_CI=0; CI_PROVIDER="null"; RUNNER_NAME="null"
if [ "${GITHUB_ACTIONS:-}" = "true" ]; then IS_CI=1; CI_PROVIDER='"github-actions"'; fi
if [ "${CI:-}" = "true" ] && [ "$IS_CI" -eq 0 ]; then IS_CI=1; CI_PROVIDER='"generic-ci"'; fi
if [ -n "$RUNNER_NAME_ENV" ]; then
  RUNNER_NAME="$(printf '%s' "$RUNNER_NAME_ENV" | sed 's/\\\\/\\\\\\\\/g; s/"/\\\\"/g; s/.*/"&"/')"
fi
PROCESS_COUNTS="{}"
grain_count="$(pgrep -c -x grain 2>/dev/null | head -1)"; grain_count="${grain_count:-0}"
cargo_count="$(pgrep -c -x cargo 2>/dev/null | head -1)"; cargo_count="${cargo_count:-0}"
rustc_count="$(pgrep -c -x rustc 2>/dev/null | head -1)"; rustc_count="${rustc_count:-0}"
CONCURRENCY_NOTE="Other builds/tests/daemons may run on this host while a measurement runs; the REP records the state at collection time (process counts below). Absolute CLI/startup latencies are noisier on a busy host."

# --- REP id -------------------------------------------------------------------
if [ -z "$REP" ]; then
  OS_SLUG="$(printf '%s' "$OS_ID" | tr -d '.-')$(printf '%s' "$OS_VERSION" | tr -d '.')"
  if [ "$IS_WSL2" -eq 1 ]; then
    REP="wsl2-${OS_SLUG}-dev-01"
  elif [ "$IS_CI" -eq 1 ]; then
    REP="linux-ci-${OS_SLUG}-01"
  else
    REP="linux-native-${OS_SLUG}-dev-01"
  fi
fi
COLLECTED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

export REP PLATFORM OS_VERSION OS_BUILD OS_CAPTION ARCH VM_OR_PHYSICAL VM_BASIS \
  IS_WSL2 NATIVE WSL2_OR_NATIVE_SOURCE CPU_MODEL LOGICAL_CORES PHYSICAL_CORES \
  PHYSICAL_CORES_NOTE CPU_MAX_CLOCK RAM_MB DATA_DIR FS_TYPE FS_SOURCE FS_VOLUME \
  DATA_PROBE_NOTE DISK_TYPE DISK_SOURCE POWER_PLAN POWER_GUID POWER_SOURCE \
  DEFENDER_AVAILABLE DEFENDER_NOTE INDEXER_AVAILABLE INDEXER_NOTE AV_NOTE \
  HOST_NAME IS_CI CI_PROVIDER RUNNER_NAME CONCURRENCY_NOTE COLLECTED_AT \
  PROCESS_COUNTS KERNEL OS_ID JSON_FLAG grain_count cargo_count rustc_count

if command -v python3 >/dev/null 2>&1; then
  python3 - "$OUT" <<'PY'
import json
import os
import sys

def env(name, default=None):
    value = os.environ.get(name)
    return default if value is None or value == "" else value

def int_or_none(value):
    try:
        return int(str(value))
    except (TypeError, ValueError):
        return None

def bool_env(name):
    return env(name, "0") == "1"

rep = env("REP")
profile = {
    "v": 1,
    "schema": "grain-rep-host-profile-v1",
    "kind": "reference-environment-profile",
    "repId": rep,
    "platform": env("PLATFORM", "linux"),
    "collectedAt": env("COLLECTED_AT"),
    "osVersion": env("OS_VERSION", "unknown"),
    "osBuild": env("OS_BUILD", "unknown"),
    "osCaption": env("OS_CAPTION", "unknown"),
    "kernel": env("KERNEL", "unknown"),
    "arch": env("ARCH", "unknown"),
    "vmOrPhysical": env("VM_OR_PHYSICAL", "unknown"),
    "vmOrPhysicalBasis": env("VM_BASIS", "unknown"),
    "wsl2": bool_env("IS_WSL2"),
    "native": bool_env("NATIVE"),
    "wsl2OrNativeSource": env("WSL2_OR_NATIVE_SOURCE", "unknown"),
    "cpuModel": env("CPU_MODEL", "unknown"),
    "physicalCores": int_or_none(env("PHYSICAL_CORES")),
    "physicalCoresNote": env("PHYSICAL_CORES_NOTE"),
    "logicalCores": int_or_none(env("LOGICAL_CORES")),
    "cpuMaxClockMhz": int_or_none(env("CPU_MAX_CLOCK")),
    "ramMb": int_or_none(env("RAM_MB")),
    "dataDirFs": env("FS_TYPE", "unknown"),
    "dataDirFsSource": env("FS_SOURCE", "unknown"),
    "dataDirVolume": env("FS_VOLUME"),
    "dataDirProbe": env("DATA_PROBE_NOTE", "data-directory filesystem probe"),
    "diskType": env("DISK_TYPE", "unknown"),
    "diskTypeSource": env("DISK_SOURCE", "unknown"),
    "powerPlan": env("POWER_PLAN", "unknown"),
    "powerPlanGuid": env("POWER_GUID"),
    "powerPlanSource": env("POWER_SOURCE", "unknown"),
    "defender": {
        "available": bool_env("DEFENDER_AVAILABLE"),
        "source": "not applicable on Linux",
        "note": env("DEFENDER_NOTE"),
    },
    "antivirus": {"note": env("AV_NOTE")},
    "indexer": {
        "available": bool_env("INDEXER_AVAILABLE"),
        "source": "not applicable on Linux",
        "note": env("INDEXER_NOTE"),
    },
    "runner": {
        "kind": "ci-runner" if bool_env("IS_CI") else "developer-host",
        "isCi": bool_env("IS_CI"),
        "ciProvider": json.loads(env("CI_PROVIDER", "null")),
        "runnerName": json.loads(env("RUNNER_NAME", "null")),
        "source": "environment variables (GITHUB_ACTIONS/CI/RUNNER_NAME)",
    },
    "hostIdentity": {
        "hostName": env("HOST_NAME", "unknown"),
        "hostIdentityNote": "Linux/WSL2 host identified by hostname only; no user name, user paths or tokens are collected.",
    },
    "concurrency": {
        "note": env("CONCURRENCY_NOTE"),
        "processCounts": {
            "grain": int_or_none(env("grain_count", "")),
            "cargo": int_or_none(env("cargo_count", "")),
            "rustc": int_or_none(env("rustc_count", "")),
        },
    },
    "concurrencyNote": env("CONCURRENCY_NOTE"),
    "notes": [
        "Unavailable fields are reported as unknown/null with a source note; they are never guessed.",
        "The REP binds actual thresholds (design D2); changing OS/kernel build, reference hardware, WSL2 version or power policy invalidates the old actual threshold and requires re-measurement (see preflight/p0-bench/REP.md).",
        "Linux data directories must be on ext4; /mnt/* (drvfs/9p) is recorded as a warning and is never used for measurements.",
        "No user data, tokens, secrets or user file paths are written by this collector.",
    ],
    "requiredFields": {
        "repId": True,
        "platform": True,
        "osVersion": True,
        "osBuild": True,
        "arch": True,
        "vmOrPhysical": True,
        "wsl2OrNative": True,
        "cpuModel": True,
        "physicalCores": int_or_none(env("PHYSICAL_CORES")) is not None,
        "logicalCores": int_or_none(env("LOGICAL_CORES")) is not None,
        "ramMb": int_or_none(env("RAM_MB")) is not None,
        "dataDirFs": True,
        "diskType": True,
        "powerPlan": True,
        "defender": "not applicable on Linux",
        "indexer": "not applicable on Linux",
        "runnerIdentity": True,
        "concurrency": True,
        "collectedAt": True,
    },
}

text = json.dumps(profile, ensure_ascii=False, indent=2) + "\n"
out = sys.argv[1] if len(sys.argv) > 1 else ""
if out:
    os.makedirs(os.path.dirname(os.path.abspath(out)) or ".", exist_ok=True)
    tmp = out + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(text)
    os.replace(tmp, out)
    print("wrote " + out, file=sys.stderr)
sys.stdout.write(text)
PY
else
  # Minimal honest JSON fallback when python3 is unavailable (no fabricated fields).
  printf '{"v":1,"schema":"grain-rep-host-profile-v1","kind":"reference-environment-profile","repId":"%s","platform":"%s","collectedAt":"%s","osVersion":"%s","osCaption":"%s","kernel":"%s","arch":"%s","vmOrPhysical":"%s","wsl2":%s,"native":%s,"cpuModel":"%s","logicalCores":"%s","dataDirFs":"%s","diskType":"%s","powerPlan":"%s","note":"python3 unavailable; minimal JSON fallback (no invented fields)"}\n' \
    "$REP" "$PLATFORM" "$COLLECTED_AT" "$OS_VERSION" "$OS_CAPTION" "$KERNEL" "$ARCH" \
    "$VM_OR_PHYSICAL" "$([ "$IS_WSL2" -eq 1 ] && echo true || echo false)" \
    "$([ "$NATIVE" -eq 1 ] && echo true || echo false)" \
    "$CPU_MODEL" "$LOGICAL_CORES" "$FS_TYPE" "$DISK_TYPE" "$POWER_PLAN"
  if [ -n "$OUT" ]; then
    printf '{"note":"minimal fallback was printed to stdout only (python3 unavailable)"}\n' >&2
  fi
fi
