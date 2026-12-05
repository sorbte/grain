#!/usr/bin/env python3
"""P0 residual hardening task 4.3 — large-body write memory harness, Linux.

Measures the REAL daemon write path for legal 8 MiB bodies through the real
stateless HTTP `/mcp` endpoint (`tools/call kb_store`, protocol 2026-07-28,
Bearer token from `.grain/token`):

  cases: body sizes 1/2/4/8 MiB x {single-token, multi-token} (up to 8 cases)
  per case: start a fresh `grain daemon`, warm up writes, sample the daemon's
  `/proc/<pid>/status` at:
      idle           (ready + 2 s settle, 3 samples 1 s apart)
      write-after    (immediately after the kb_store response)
      +1s, +5s       (RSS settling after the write)
      restart-after  (stop -> fresh daemon -> ready + 2 s, 3 samples 1 s apart)
  and verify the write succeeded and the stored note body has the requested
  byte length.

What this evidence is (and is not):
  - it is the daemon PROCESS WRITE-PATH PEAK memory (VmRSS/VmHWM/VmPeak/RssAnon)
    for legal 8 MiB bodies — design D4 budget evidence;
  - it is NOT the §9.1 idle steady-state RSS budget; the two must not be merged;
  - the 8 MiB body limit, error codes and storage format are unchanged.

Provenance: schema id, generatedAt, platform/kernel/OS, CPU model + cores, RAM,
binary sha256, data-directory fs (MUST be ext4; `/mnt/*`, overlayfs, tmpfs are
refused), disk type, REP id, concurrency note, harness command line and the
explicit "write-path peak, NOT the §9.1 idle steady-state budget" note.

Data-directory safety (AGENTS.md §6): the data dir must be a real ext4 path on
this host (never `/mnt/*`). The harness only writes synthetic notes into the
provided temp data directory; it never reads user data.

Usage:
  python3 preflight/p0-bench/measure-body-memory-linux.py \
      --exe /root/grain/target/release/grain \
      --data-dir /root/grain-body-memory \
      --out /mnt/e/M/Rust/grain/preflight/results/p0-residual-hardening/memory/linux-body-memory.json

Options:
  --exe <path>        REQUIRED release grain binary
  --data-dir <dir>    REQUIRED ext4 data dir (created if missing)
  --out <json>        REQUIRED result JSON path
  --reps <n>          repetitions per case (default 1; each rep restarts the daemon)
  --sizes <csv>       body sizes in bytes (default 1048576,2097152,4194304,8388608)
  --cases <csv>       single,multi (default both)
  --keep              keep the harness work dir (raw MCP outputs) and record it
  --skip-restart      skip the restart-after sample (not recommended for 4.3)
  -h, --help          print this help and exit 0

Exit codes: 0 = all cases measured + verified (budget misses are reported, not
faked), 1 = a case failed / measurement incomplete, 2 = invalid args or unsafe
environment (data dir not ext4, /mnt/*, missing binary).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from datetime import datetime, timezone

PROTOCOL_VERSION = "2026-07-28"
MIB = 1024 * 1024
DEFAULT_SIZES = [1 * MIB, 2 * MIB, 4 * MIB, 8 * MIB]
MULTI_TOKEN_CHUNK = "缓存 cache index 链路追踪 throughput "
SINGLE_TOKEN_CHAR = "x"
# design D4 provisional expected budget: worst-token peak <= 256 MB,
# settled <= 128 MB; the value is adjusted after the pre-validation/measurement
# and then recorded as expected vs actual per docs/architecture.md §9.1.
PROVISIONAL_PEAK_MB = 256.0
PROVISIONAL_SETTLED_MB = 128.0


def now_iso() -> str:
    return datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds")


def run(cmd, timeout=120, **kwargs):
    """Run a command, returning CompletedProcess (never raises on non-zero)."""
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, **kwargs)
    except (OSError, subprocess.TimeoutExpired) as error:
        return subprocess.CompletedProcess(cmd, 1, "", str(error))


def shell_first_line(cmd, timeout=30) -> str:
    result = run(cmd, timeout=timeout)
    for line in (result.stdout or "").splitlines():
        line = line.strip()
        if line:
            return line
    return ""


def sha256_file(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def read_json(path: str):
    try:
        with open(path, encoding="utf-8") as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return None


def nearest_existing(path: str) -> str:
    probe = os.path.abspath(path)
    while probe and not os.path.isdir(probe):
        parent = os.path.dirname(probe)
        if parent == probe:
            return "/"
        probe = parent
    return probe


def detect_filesystem(path: str) -> dict:
    """Return {'fsType','source','volume'} measured by df -T."""
    info = {"fsType": "unknown", "source": "df -T unavailable", "volume": None}
    probe = nearest_existing(path)
    result = run(["df", "-T", probe])
    lines = (result.stdout or "").splitlines()
    if result.returncode == 0 and len(lines) >= 2:
        parts = lines[1].split()
        if len(parts) >= 2:
            info["volume"] = parts[0]
            info["fsType"] = parts[1]
            info["source"] = "df -T (nearest existing probe path)"
    return info


def detect_rep_id(is_wsl2: bool, is_ci: bool, os_id: str, version_id: str) -> str:
    slug = re.sub(r"[^a-z0-9]", "", (os_id or "linux").lower()) + re.sub(r"[^0-9]", "", version_id or "")
    if is_wsl2:
        return f"wsl2-{slug}-dev-01"
    if is_ci:
        return f"linux-ci-{slug}-0" + "1"
    return f"linux-native-{slug}-dev-01"


def collect_provenance(exe: str, data_dir: str, sizes: list[int], reps: int, cases: list[str]) -> dict:
    kernel = platform.release()
    is_wsl2 = "microsoft" in kernel.lower() or "microsoft" in platform.version().lower()
    is_ci = os.environ.get("GITHUB_ACTIONS") == "true" or os.environ.get("CI") == "true"
    os_id = "linux"
    version_id = "unknown"
    os_caption = "unknown"
    try:
        with open("/etc/os-release", encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if line.startswith("ID="):
                    os_id = line.split("=", 1)[1].strip().strip('"')
                elif line.startswith("VERSION_ID="):
                    version_id = line.split("=", 1)[1].strip().strip('"')
                elif line.startswith("PRETTY_NAME="):
                    os_caption = line.split("=", 1)[1].strip().strip('"')
    except OSError:
        pass
    arch = platform.machine()
    if arch in ("x86_64", "amd64"):
        arch = "x86_64"
    elif arch in ("aarch64", "arm64"):
        arch = "aarch64"
    vm_or_physical = "unknown"
    vm_basis = "systemd-detect-virt unavailable"
    if shutil.which("systemd-detect-virt"):
        virt = shell_first_line(["systemd-detect-virt"]) or "none"
        vm_basis = f"systemd-detect-virt -> {virt}"
        vm_or_physical = "physical" if virt == "none" else "vm"
    elif is_wsl2:
        vm_or_physical = "vm"
        vm_basis = "WSL2 kernel detected (systemd-detect-virt unavailable)"
    cpu_model = ""
    try:
        with open("/proc/cpuinfo", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("model name"):
                    cpu_model = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    physical_cores = None
    lscpu = run(["lscpu", "-p=CORE,SOCKET"])
    if lscpu.returncode == 0:
        pairs = {line for line in (lscpu.stdout or "").splitlines() if line and not line.startswith("#")}
        if pairs:
            physical_cores = len(pairs)
    ram_mb = None
    try:
        with open("/proc/meminfo", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("MemTotal:"):
                    ram_mb = int(int(line.split()[1]) / 1024)
                    break
    except OSError:
        pass
    fs = detect_filesystem(data_dir)
    disk_type = "unknown"
    disk_source = "lsblk unavailable"
    if shutil.which("lsblk") and fs.get("volume"):
        rota = shell_first_line(["lsblk", "-d", "-no", "ROTA", fs["volume"]])
        if rota == "0":
            disk_type, disk_source = "SSD", "lsblk ROTA=0"
        elif rota == "1":
            disk_type, disk_source = "HDD", "lsblk ROTA=1"
    power = "unknown"
    power_source = "unavailable"
    governor_path = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
    if os.path.isfile(governor_path):
        try:
            with open(governor_path, encoding="utf-8") as handle:
                power = f"governor={handle.read().strip()}"
            power_source = governor_path
        except OSError:
            pass
    process_counts = {}
    for name in ("grain", "cargo", "rustc"):
        result = run(["pgrep", "-c", "-x", name])
        output = (result.stdout or "").strip().splitlines()
        process_counts[name] = int(output[0]) if output and output[0].isdigit() else 0
    concurrency_note = (
        "Other builds/tests/daemons may run on this host while the harness runs; "
        "process counts are captured at collection time. Per-process RSS is unaffected, "
        "write latency can be noisier on a busy host."
    )
    argv_repro = (
        "python3 preflight/p0-bench/measure-body-memory-linux.py "
        f"--exe {exe} --data-dir <ext4-temp-data-dir> --out <json> "
        f"--reps {reps} --sizes {','.join(str(size) for size in sizes)} --cases {','.join(cases)}"
    )
    return {
        "schema": "grain/residual-body-memory-linux/1",
        "repId": detect_rep_id(is_wsl2, is_ci, os_id, version_id),
        "platform": "linux",
        "osVersion": version_id,
        "osCaption": os_caption,
        "kernel": kernel,
        "arch": arch,
        "vmOrPhysical": vm_or_physical,
        "vmOrPhysicalBasis": vm_basis,
        "wsl2": is_wsl2,
        "native": not is_wsl2,
        "cpuModel": cpu_model or "unknown",
        "physicalCores": physical_cores,
        "logicalCores": os.cpu_count(),
        "ramMb": ram_mb,
        "dataDirFs": fs["fsType"],
        "dataDirFsSource": fs["source"],
        "diskType": disk_type,
        "diskTypeSource": disk_source,
        "powerPlan": power,
        "powerPlanSource": power_source,
        "binary": os.path.abspath(exe),
        "binaryBytes": os.path.getsize(exe),
        "binarySha256": sha256_file(exe),
        "rustc": shell_first_line(["rustc", "--version"]) or "unknown (rustc not on PATH)",
        "runner": {
            "kind": "ci-runner" if is_ci else "developer-host",
            "isCi": is_ci,
            "ciProvider": "github-actions" if os.environ.get("GITHUB_ACTIONS") == "true" else None,
            "runnerName": os.environ.get("RUNNER_NAME") or None,
        },
        "hostIdentity": {
            "hostName": platform.node() or "unknown",
            "hostIdentityNote": "Linux measurement host identified by hostname/REP only; no user name, user path or token is recorded.",
        },
        "concurrency": {"note": concurrency_note, "processCounts": process_counts},
        "concurrencyNote": concurrency_note,
        "collectedAt": now_iso(),
        "harnessCommandLine": " ".join([sys.executable, *sys.argv]),
        "reproCommand": argv_repro,
        "notes": [
            "Unavailable best-effort fields are null/unknown, never guessed.",
            "Data directory must be ext4 on this host; /mnt/* (drvfs/9p), overlayfs and tmpfs are refused.",
            "The 8 MiB body contract and error codes are unchanged; this harness measures resource usage only.",
        ],
    }


# ---------------------------------------------------------------------------
# daemon lifecycle (given exe + data dir)
# ---------------------------------------------------------------------------
class Daemon:
    def __init__(self, exe: str, data_dir: str, log=None):
        self.exe = exe
        self.data_dir = data_dir
        self.grain_dir = os.path.join(data_dir, ".grain")
        self.daemon_json = os.path.join(self.grain_dir, "daemon.json")
        self.process = None
        self.log = log or (lambda *args, **kwargs: None)

    def daemon_record(self) -> dict:
        return read_json(self.daemon_json) or {}

    def pid(self):
        try:
            return int(self.daemon_record().get("pid"))
        except (TypeError, ValueError):
            return None

    def port(self):
        try:
            return int(self.daemon_record().get("port"))
        except (TypeError, ValueError):
            return None

    def stop(self) -> dict:
        """Stop any daemon for this data dir; return cleanliness record."""
        pid = self.pid()
        started = time.perf_counter()
        result = run([self.exe, "--data-dir", self.data_dir, "daemon", "stop"], timeout=120)
        forced = False
        exited = True
        if pid:
            exited = self._wait_pid_gone(pid, 20.0)
            if not exited:
                forced = True
                for signal in ("TERM", "KILL"):
                    try:
                        os.kill(pid, getattr(__import__("signal"), signal))
                    except OSError:
                        pass
                    if self._wait_pid_gone(pid, 5.0):
                        exited = True
                        break
        time.sleep(0.3)
        return {
            "daemonPid": pid,
            "exitCode": result.returncode,
            "processExited": exited,
            "forced": forced,
            "wallMs": round((time.perf_counter() - started) * 1000.0, 2),
        }

    @staticmethod
    def _pid_alive(pid: int) -> bool:
        return os.path.isdir(f"/proc/{pid}")

    def _wait_pid_gone(self, pid: int, timeout: float) -> bool:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if not self._pid_alive(pid):
                return True
            time.sleep(0.1)
        return not self._pid_alive(pid)

    def start(self, start_timeout: float = 180.0) -> dict:
        """Start a fresh daemon and wait for /health.ready; returns start info."""
        self.stop()
        for name in os.listdir(self.grain_dir) if os.path.isdir(self.grain_dir) else []:
            if re.match(r"^daemon\.log(\.\d+)?$", name):
                try:
                    os.remove(os.path.join(self.grain_dir, name))
                except OSError:
                    pass
        started = time.perf_counter()
        result = run([self.exe, "--data-dir", self.data_dir, "daemon", "start"], timeout=start_timeout)
        external_ms = round((time.perf_counter() - started) * 1000.0, 2)
        pid = self.pid()
        port = self.port()
        health = self.wait_health(port, start_timeout) if port else None
        return {
            "exitCode": result.returncode,
            "externalStartupMs": external_ms,
            "stdout": (result.stdout or "")[-2000:],
            "stderr": (result.stderr or "")[-2000:],
            "daemonPid": pid,
            "port": port,
            "healthy": bool(health and health.get("ready") is True),
            "health": health,
        }

    def wait_health(self, port, timeout: float):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=2) as response:
                    last = json.loads(response.read().decode("utf-8"))
                if last.get("ready") is True:
                    return last
            except Exception:  # noqa: BLE001 - transient during startup
                pass
            time.sleep(0.05)
        return last

    def write_settings(self, port: int) -> None:
        os.makedirs(self.grain_dir, exist_ok=True)
        try:
            os.chmod(self.grain_dir, 0o700)
        except OSError:
            pass
        settings = {"v": 1, "values": {"daemon.port": port, "daemon.startTimeoutSeconds": 600}}
        with open(os.path.join(self.grain_dir, "settings.json"), "w", encoding="utf-8") as handle:
            json.dump(settings, handle)


PROC_FIELDS = ("VmRSS", "VmHWM", "VmPeak", "RssAnon", "RssFile")


def sample_proc(pid: int, phase: str) -> dict:
    sample = {"phase": phase, "at": now_iso()}
    values = {field: None for field in PROC_FIELDS}
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
            for line in handle:
                key = line.split(":", 1)[0]
                if key in values:
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        values[key] = int(parts[1])
    except OSError:
        pass
    for field, value in values.items():
        sample[f"{field.lower()}kb"] = value
        sample[f"{field.lower()}mb"] = round(value / 1024.0, 2) if value is not None else None
    return sample


def median(values):
    values = sorted(value for value in values if isinstance(value, (int, float)))
    if not values:
        return None
    return round(values[len(values) // 2] if len(values) % 2 else (values[len(values) // 2 - 1] + values[len(values) // 2]) / 2.0, 4)


def sample_steady(pid: int, prefix: str, settle: float = 2.0, count: int = 3) -> dict:
    time.sleep(settle)
    samples = []
    for index in range(count):
        samples.append(sample_proc(pid, f"{prefix}/sample{index + 1}"))
        if index + 1 < count:
            time.sleep(1.0)
    return {
        "phase": prefix,
        "samples": samples,
        "vmRssMedianMb": median([sample["vmrssmb"] for sample in samples]),
        "vmHwmMaxMb": max((sample["vmhwmmb"] for sample in samples if sample["vmhwmmb"] is not None), default=None),
        "vmPeakMaxMb": max((sample["vmpeakmb"] for sample in samples if sample["vmpeakmb"] is not None), default=None),
        "rssAnonMedianKb": median([sample["rssanonkb"] for sample in samples]),
    }


# ---------------------------------------------------------------------------
# MCP client (stateless HTTP JSON-RPC, protocol 2026-07-28)
# ---------------------------------------------------------------------------
class McpClient:
    def __init__(self, port: int, token: str):
        self.port = port
        self.token = token

    @staticmethod
    def _meta() -> dict:
        return {
            "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientInfo": {"name": "grain-residual-body-memory-linux", "version": "0.1.0"},
            "io.modelcontextprotocol/clientCapabilities": {},
        }

    def call(self, name: str, arguments: dict, request_id: int) -> dict:
        payload = {
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments, "_meta": self._meta()},
        }
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}/mcp",
            data=body,
            method="POST",
            headers={
                "Authorization": f"Bearer {self.token}",
                "MCP-Protocol-Version": PROTOCOL_VERSION,
                "Mcp-Method": "tools/call",
                "Mcp-Name": name,
                "Accept": "application/json, text/event-stream",
                "Content-Type": "application/json",
            },
        )
        started = time.perf_counter()
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                status = response.status
                text = response.read().decode("utf-8", "replace")
            wall_ms = round((time.perf_counter() - started) * 1000.0, 2)
        except Exception as error:  # noqa: BLE001 - recorded as evidence
            return {"ok": False, "wallMs": None, "httpStatus": None, "error": str(error)}
        parsed = None
        try:
            parsed = json.loads(text)
        except ValueError:
            pass
        result = (parsed or {}).get("result") or {}
        ok = status == 200 and parsed is not None and result.get("isError") is False
        structured = result.get("structuredContent") or {}
        return {
            "ok": ok,
            "wallMs": wall_ms,
            "httpStatus": status,
            "path": structured.get("path"),
            "action": structured.get("action"),
            "error": None if ok else (str((parsed or {}).get("error") or text[:500])),
        }


def read_token(grain_dir: str) -> str:
    try:
        with open(os.path.join(grain_dir, "token"), encoding="utf-8") as handle:
            return handle.read().strip()
    except OSError:
        return ""


def find_stored_file(data_dir: str, relative_path: str) -> str | None:
    if not relative_path:
        return None
    candidates = [os.path.join(data_dir, relative_path), os.path.join(data_dir, "notes", relative_path)]
    for candidate in candidates:
        if os.path.isfile(candidate):
            return candidate
    return None


def make_body(size_bytes: int, mode: str) -> str:
    """Return a body whose UTF-8 encoding is exactly size_bytes when possible."""
    if mode == "single":
        return SINGLE_TOKEN_CHAR * size_bytes
    chunk = MULTI_TOKEN_CHUNK
    chunk_bytes = len(chunk.encode("utf-8"))
    parts = []
    total = 0
    while total + chunk_bytes <= size_bytes:
        parts.append(chunk)
        total += chunk_bytes
    remaining = size_bytes - total
    if remaining > 0:
        # Fill the remainder with ASCII (exact byte count, no split code points).
        parts.append("y" * remaining)
        total += remaining
    body = "".join(parts)
    assert len(body.encode("utf-8")) == size_bytes, (len(body.encode("utf-8")), size_bytes)
    return body


def measure_case(exe: str, data_dir: str, size_bytes: int, mode: str, rep: int, *, skip_restart: bool, log) -> dict:
    daemon = Daemon(exe, data_dir, log=log)
    case = {
        "bodyBytes": size_bytes,
        "tokenMode": "single-token" if mode == "single" else "multi-token",
        "rep": rep,
        "status": "failed",
        "error": None,
        "write": None,
        "bodyBytesUtf8": None,
        "storedFileBytes": None,
        "bodyVerified": False,
        "idle": None,
        "writeAfter": None,
        "plus1s": None,
        "plus5s": None,
        "writePeakVmHwmMb": None,
        "settledVmRssMb": None,
        "restartAfter": None,
    }
    try:
        port_probe = None
        import socket

        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port_probe = sock.getsockname()[1]
        daemon.write_settings(port_probe)
        start_info = daemon.start()
        case["daemonStart"] = start_info
        if not start_info.get("healthy"):
            case["error"] = "daemon did not become healthy: " + json.dumps(start_info, ensure_ascii=False)[:800]
            return case
        pid = start_info["daemonPid"]
        port = start_info["port"]
        token = read_token(daemon.grain_dir)
        if not token:
            case["error"] = "token file missing after daemon start"
            return case
        client = McpClient(port, token)

        # Bounded warm-up: writes are rejected with E_BUSY while startup
        # reconciliation holds the maintenance gate; wait for the first accepted
        # write (excluded from the measured write).
        warmup_started = time.perf_counter()
        warmup_ok = False
        warmup_attempts = 0
        warmup_last_error = None
        while time.perf_counter() - warmup_started < 120:
            warmup_attempts += 1
            response = client.call("kb_store", {
                "title": f"body-memory warmup {os.getpid()}-{rep}-{warmup_attempts}",
                "project": "body-memory-probe",
                "keywords": ["warmup"],
                "tags": ["body-memory"],
                "body": "warmup 连接 缓存",
            }, 900)
            if response.get("ok"):
                warmup_ok = True
                break
            warmup_last_error = response.get("error")
            time.sleep(0.2)
        case["writeReadiness"] = {
            "ok": warmup_ok,
            "attempts": warmup_attempts,
            "waitMs": round((time.perf_counter() - warmup_started) * 1000.0, 2),
            "lastError": warmup_last_error,
        }
        if not warmup_ok:
            case["error"] = f"daemon writes stayed unavailable: {warmup_last_error}"
            return case

        case["idle"] = sample_steady(pid, f"case-{size_bytes}-{mode}-rep{rep}/idle")

        body = make_body(size_bytes, mode)
        body_utf8 = body.encode("utf-8")
        case["bodyBytesUtf8"] = len(body_utf8)
        marker = f"body-memory-{size_bytes}-{mode}-{rep}-{os.getpid()}"
        write_args = {
            "title": f"body memory {marker}",
            "project": "body-memory-probe",
            "keywords": ["body-memory", f"{size_bytes}"],
            "tags": ["body-memory"],
            "body": body,
        }
        write_response = client.call("kb_store", write_args, 1000 + rep)
        case["write"] = write_response
        if not write_response.get("ok"):
            case["error"] = f"kb_store failed: {write_response.get('error')}"
            return case
        case["writeAfter"] = sample_proc(pid, f"case-{size_bytes}-{mode}-rep{rep}/write-after")
        time.sleep(1.0)
        case["plus1s"] = sample_proc(pid, f"case-{size_bytes}-{mode}-rep{rep}/plus1s")
        time.sleep(4.0)
        case["plus5s"] = sample_proc(pid, f"case-{size_bytes}-{mode}-rep{rep}/plus5s")

        # Content-length assertion: the stored note body must contain the exact
        # requested bytes (frontmatter is prepended by the store path).
        stored = find_stored_file(data_dir, write_response.get("path") or "")
        if stored:
            with open(stored, "rb") as handle:
                file_bytes = handle.read()
            case["storedFileBytes"] = len(file_bytes)
            case["storedFile"] = os.path.relpath(stored, data_dir)
            case["bodyVerified"] = len(body_utf8) in (len(file_bytes),) or body_utf8 in file_bytes
            if not case["bodyVerified"]:
                case["bodyVerifyDetail"] = "stored file does not contain the exact requested body bytes"
        else:
            case["bodyVerifyDetail"] = "stored file not found from kb_store structuredContent.path"

        post_samples = [case["writeAfter"], case["plus1s"], case["plus5s"]]
        case["writePeakVmHwmMb"] = max(
            (sample["vmhwmmb"] for sample in post_samples if sample and sample.get("vmhwmmb") is not None),
            default=None,
        )
        case["writePeakVmPeakMb"] = max(
            (sample["vmpeakmb"] for sample in post_samples if sample and sample.get("vmpeakmb") is not None),
            default=None,
        )
        case["writeAfterVmRssMb"] = case["writeAfter"].get("vmrssmb") if case["writeAfter"] else None
        case["settledVmRssMb"] = case["plus5s"].get("vmrssmb") if case["plus5s"] else None
        case["writeWallMs"] = write_response.get("wallMs")

        if not skip_restart:
            stop = daemon.stop()
            case["stopBeforeRestart"] = stop
            restart_start = daemon.start()
            case["restartStart"] = restart_start
            if restart_start.get("healthy"):
                case["restartAfter"] = sample_steady(restart_start["daemonPid"], f"case-{size_bytes}-{mode}-rep{rep}/restart-after")
            else:
                case["error"] = "restart daemon did not become healthy"
                return case
        case["status"] = "pass" if case["bodyVerified"] and case["write"].get("ok") else "failed"
        if case["status"] != "pass" and not case["error"]:
            case["error"] = "write succeeded but content-length verification failed"
        return case
    finally:
        stop = daemon.stop()
        case["finalStop"] = stop
        if not case.get("error") and (not stop.get("processExited") or stop.get("forced")):
            case["status"] = "failed"
            case["error"] = f"daemon did not stop cleanly: {stop}"


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        prog="measure-body-memory-linux.py",
        description="Large-body (1/2/4/8 MiB) write memory harness on a real Grain daemon (task 4.3).",
    )
    parser.add_argument("--exe", required=True, help="release grain binary")
    parser.add_argument("--data-dir", required=True, help="ext4 temp data dir (created if missing)")
    parser.add_argument("--out", required=True, help="result JSON path")
    parser.add_argument("--reps", type=int, default=1, help="reps per case, each restarts the daemon (default 1)")
    parser.add_argument("--sizes", default=",".join(str(size) for size in DEFAULT_SIZES),
                        help="comma-separated body sizes in bytes (default 1,2,4,8 MiB)")
    parser.add_argument("--cases", default="single,multi", help="token modes: single,multi (default both)")
    parser.add_argument("--keep", action="store_true", help="keep the harness work dir and record it")
    parser.add_argument("--skip-restart", action="store_true", help="skip the restart-after sample")
    args = parser.parse_args(argv)

    if args.reps < 1:
        print("ERROR: --reps must be >= 1", file=sys.stderr)
        return 2
    if not os.path.isfile(args.exe) or not os.access(args.exe, os.X_OK):
        print(f"ERROR: release binary missing or not executable: {args.exe}", file=sys.stderr)
        return 2
    data_dir = os.path.abspath(args.data_dir)
    case_modes = [mode.strip().lower() for mode in args.cases.split(",") if mode.strip()]
    if any(mode not in ("single", "multi") for mode in case_modes) or not case_modes:
        print("ERROR: --cases must be a comma list of 'single' and/or 'multi'", file=sys.stderr)
        return 2
    try:
        sizes = [int(value) for value in args.sizes.split(",") if value.strip()]
    except ValueError:
        print("ERROR: --sizes must be comma-separated integers (bytes)", file=sys.stderr)
        return 2
    if not sizes or any(size < 1 or size > 8 * MIB for size in sizes):
        print("ERROR: body sizes must be within 1..8 MiB bytes", file=sys.stderr)
        return 2

    # Data-dir safety (AGENTS.md §6).
    if data_dir.startswith("/mnt/"):
        print(f"ERROR: refusing data dir on /mnt/* (drvfs/9p): {data_dir}", file=sys.stderr)
        return 2
    fs = detect_filesystem(data_dir)
    if fs["fsType"] != "ext4":
        print(f"ERROR: data dir filesystem is '{fs['fsType']}' but this harness requires ext4: {data_dir}", file=sys.stderr)
        return 2
    if not os.access(data_dir, os.W_OK) and os.path.isdir(data_dir):
        print(f"ERROR: data dir is not writable: {data_dir}", file=sys.stderr)
        return 2

    existing = read_json(args.out) or {}
    started_at = now_iso()
    work_dir = tempfile.mkdtemp(prefix="grain-body-memory-")
    log_lines = []

    def log(message):
        line = f"[{datetime.now().strftime('%H:%M:%S')}] {message}"
        print(line)
        log_lines.append(line)

    os.makedirs(data_dir, exist_ok=True)
    grain_dir = os.path.join(data_dir, ".grain")
    os.makedirs(grain_dir, exist_ok=True)
    try:
        os.chmod(grain_dir, 0o700)
    except OSError:
        pass

    provenance = collect_provenance(args.exe, data_dir, sizes, args.reps, case_modes)
    provenance["harnessCommandLine"] = " ".join([sys.executable, *sys.argv])
    log(f"binary: {args.exe} sha256={provenance['binarySha256'][:16]}... fs={provenance['dataDirFs']} rep={provenance['repId']}")

    cases = []
    failures = []
    for size in sizes:
        for mode in case_modes:
            for rep in range(1, args.reps + 1):
                label = f"{size // MIB if size % MIB == 0 else size}B-{'single' if mode == 'single' else 'multi'}-rep{rep}"
                log(f"case {label}: starting")
                try:
                    result = measure_case(args.exe, data_dir, size, mode, rep,
                                          skip_restart=args.skip_restart, log=log)
                except Exception as error:  # noqa: BLE001 - evidence-of-failure, not a crash
                    result = {"bodyBytes": size, "tokenMode": mode, "rep": rep,
                              "status": "failed", "error": f"harness exception: {error}"}
                result["caseId"] = label
                cases.append(result)
                if result.get("status") != "pass":
                    failures.append(label)
                log(f"case {label}: status={result.get('status')} idleRss={((result.get('idle') or {}).get('vmRssMedianMb'))}MB "
                    f"peakVmHwm={result.get('writePeakVmHwmMb')}MB settledRss={result.get('settledVmRssMb')}MB")

    pass_cases = [case for case in cases if case.get("status") == "pass"]
    peak_values = [case["writePeakVmHwmMb"] for case in cases if isinstance(case.get("writePeakVmHwmMb"), (int, float))]
    settled_values = [case["settledVmRssMb"] for case in cases if isinstance(case.get("settledVmRssMb"), (int, float))]
    max_peak = max(peak_values) if peak_values else None
    max_settled = max(settled_values) if settled_values else None
    all_verified = bool(cases) and all(case.get("bodyVerified") for case in cases)
    clean_stops = [case for case in cases if (case.get("finalStop") or {}).get("processExited") and not (case.get("finalStop") or {}).get("forced")]
    status = "pass" if (cases and len(pass_cases) == len(cases) and all_verified and len(clean_stops) == len(cases)) else "failed"

    def provisional(value, target, label):
        if value is None:
            return {"target": f"<= {target:g} MB", "thresholdKind": "expected-provisional",
                    "measured": None, "status": "missing", "note": label}
        return {"target": f"<= {target:g} MB", "thresholdKind": "expected-provisional",
                "measured": value, "status": "pass" if value <= target else "fail", "note": label}

    result = {
        "v": 1,
        "schema": "grain/residual-body-memory-linux/1",
        "kind": "daemon-body-memory",
        "platform": "linux",
        "status": status,
        "statusSemantics": (
            "pass = every case completed on a real daemon through the real HTTP /mcp kb_store path, each write succeeded, "
            "the stored note body matched the requested UTF-8 byte length, and every daemon stopped cleanly (no forced kill). "
            "The provisional design-D4 memory budget is reported separately in budgetComparison; a budget miss does not turn the raw measurement into a pass."
        ),
        "processBoundary": {
            "kind": "daemon",
            "description": "Real `grain daemon` process + real stateless HTTP /mcp JSON-RPC write path; `grain bench` is NOT used.",
        },
        "contractNote": (
            "Write-path peak memory for legal bodies up to 8 MiB. This is NOT the §9.1 idle steady-state RSS budget and must not be merged with it; "
            "the 8 MiB body limit, error codes and storage format are unchanged."
        ),
        "measurementMethod": {
            "writePath": "stateless HTTP /mcp JSON-RPC tools/call kb_store (protocol 2026-07-28, Bearer token from .grain/token); the daemon process is started/stopped by this harness",
            "sampling": "Linux /proc/<daemon_pid>/status VmRSS/VmHWM/VmPeak/RssAnon/RssFile at idle (ready+2s, 3x1s), write-after, +1s, +5s and restart-after (stop -> fresh daemon -> ready+2s, 3x1s)",
            "contentLengthAssertion": "after each write the stored note file is read and checked to contain the exact requested body bytes; storedFileBytes is recorded",
            "bodyGeneration": "single-token = one long ASCII token; multi-token = repeated mixed CJK+ASCII chunks padded to the exact UTF-8 byte size",
            "reps": args.reps,
            "note": "All numbers come from this harness run; unavailable samples are null, never estimated.",
        },
        "provenance": provenance,
        "harnessWorkDir": work_dir if args.keep else None,
        "settings": {"path": ".grain/settings.json", "daemonStartTimeoutSeconds": 600, "daemonPort": "ephemeral port per daemon start"},
        "cases": cases,
        "medians": {
            "maxWritePeakVmHwmMb": max_peak,
            "maxSettledVmRssMb": max_settled,
            "caseCount": len(cases),
            "passCount": len(pass_cases),
            "bodySizesBytes": sorted({case.get("bodyBytes") for case in cases if case.get("bodyBytes")}),
        },
        "budgetComparison": {
            "writePeakVmHwmMb": provisional(
                max_peak, PROVISIONAL_PEAK_MB,
                "provisional design-D4 worst-token peak budget (initial 256 MB, adjustable after pre-validation/measurement via the actual-threshold review); write-path peak only, NOT the §9.1 idle steady-state budget",
            ),
            "writeSettledVmRssMb": provisional(
                max_settled, PROVISIONAL_SETTLED_MB,
                "provisional design-D4 settled budget (initial 128 MB, adjustable per the actual-threshold review); measured +5 s after the write",
            ),
        },
        "errors": [
            {"caseId": case.get("caseId"), "error": case.get("error")} for case in cases if case.get("status") != "pass"
        ],
        "previousEvidence": existing if existing else None,
        "generatedAt": now_iso(),
        "startedAt": started_at,
        "limitations": [
            "Synthetic temp data dir; the large bodies are generated by this harness, so content is synthetic (the point is resource usage, not search quality).",
            "VmHWM/VmPeak are process-lifetime maxima; the write-after sample captures the peak observed after the kb_store response, so a transient peak released before the response can be invisible. The steady-state RSS budget must not be read from these numbers.",
            "Windows counterpart (measure-body-memory-windows.ps1) uses WorkingSet64/PeakWorkingSet64 approximations and is best-effort; not comparable 1:1 with Linux VmRSS.",
            "The provisional expected budgets are design-D4 initial values; only the actual-threshold review can change them (docs/architecture.md §9.1).",
            "RSS includes mmap'd index pages (§9.4); body-memory numbers are write-path resource evidence, not index-size evidence.",
        ],
    }
    os.makedirs(os.path.dirname(os.path.abspath(args.out)) or ".", exist_ok=True)
    tmp = args.out + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump(result, handle, ensure_ascii=False, indent=2)
        handle.write("\n")
    os.replace(tmp, args.out)
    log(f"wrote {args.out}")
    print("RESULT body-memory linux: status=%s cases=%s pass=%s maxWritePeakVmHwm=%sMB maxSettledVmRss=%sMB rep=%s" % (
        status, len(cases), len(pass_cases), max_peak, max_settled, provenance["repId"]))
    if not args.keep:
        shutil.rmtree(work_dir, ignore_errors=True)
    return 0 if status == "pass" else 1


if __name__ == "__main__":
    sys.exit(main())
