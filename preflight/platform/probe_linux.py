#!/usr/bin/env python3
"""Grain preflight: Linux capability probe (run inside WSL2 Ubuntu-22.04).

Writes JSON to preflight/results/platform-linux.json.
Read-only except temp directories under /tmp and /mnt/e (cleaned).
"""
import ctypes
import json
import os
import platform
import select
import shutil
import socket
import subprocess
import sys
import time

RESULT_DIR = "/mnt/e/M/Rust/grain/preflight/results"
OUT = os.path.join(RESULT_DIR, "platform-linux.json")


def run(cmd):
    try:
        return subprocess.check_output(cmd, shell=True, stderr=subprocess.STDOUT, text=True).strip()
    except Exception as e:  # noqa: BLE001
        return "ERR: %s" % e


def probe_dir(tag, d):
    out = {"tag": tag, "dir": d}
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d, exist_ok=True)

    # AF_UNIX
    sp = os.path.join(d, "probe.sock")
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.bind(sp)
        out["afUnixBind"] = "OK"
        s.close()
        os.unlink(sp)
    except Exception as e:  # noqa: BLE001
        out["afUnixBind"] = "FAIL: %s: %s" % (type(e).__name__, e)

    # flock
    import fcntl

    lp = os.path.join(d, "probe.lock")
    try:
        fd = os.open(lp, os.O_CREAT | os.O_RDWR, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        out["flock"] = "OK"
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)
        os.unlink(lp)
    except Exception as e:  # noqa: BLE001
        out["flock"] = "FAIL: %s: %s" % (type(e).__name__, e)

    # case sensitivity
    try:
        p = os.path.join(d, "CaseProbe.txt")
        with open(p, "w") as f:
            f.write("x")
        out["caseInsensitiveLowerVisible"] = os.path.exists(os.path.join(d, "caseprobe.txt"))
        os.unlink(p)
    except Exception as e:  # noqa: BLE001
        out["caseInsensitiveLowerVisible"] = "ERR: %s" % e

    # LF bytes
    try:
        p = os.path.join(d, "lf.txt")
        with open(p, "wb") as f:
            f.write(b"a\nb\n")
        with open(p, "rb") as f:
            out["lfBytesHex"] = f.read().hex()
        os.unlink(p)
    except Exception as e:  # noqa: BLE001
        out["lfBytesHex"] = "ERR: %s" % e

    # inotify
    try:
        libc = ctypes.CDLL("libc.so.6", use_errno=True)
        IN_CREATE, IN_CLOSE_WRITE = 0x100, 0x8
        fd = libc.inotify_init1(0)
        wd = libc.inotify_add_watch(fd, os.fsencode(d), IN_CREATE | IN_CLOSE_WRITE)
        if wd < 0:
            out["inotify"] = "add_watch FAIL errno=%d" % ctypes.get_errno()
        else:
            fn = os.path.join(d, "watch.txt")
            with open(fn, "w") as f:
                f.write("y")
            os.unlink(fn)
            time.sleep(0.3)
            ready, _, _ = select.select([fd], [], [], 0.5)
            out["inotify"] = "event=%s" % bool(ready)
            os.close(fd)
    except Exception as e:  # noqa: BLE001
        out["inotify"] = "FAIL: %s: %s" % (type(e).__name__, e)

    # directory fsync
    try:
        dfd = os.open(d, os.O_RDONLY)
        os.fsync(dfd)
        os.close(dfd)
        out["dirFsync"] = "OK"
    except Exception as e:  # noqa: BLE001
        out["dirFsync"] = "FAIL: %s: %s" % (type(e).__name__, e)

    # rename over open target
    try:
        src = os.path.join(d, "src.txt")
        dst = os.path.join(d, "dst.txt")
        with open(src, "w") as f:
            f.write("new")
        h = open(dst, "w")
        h.write("old")
        os.replace(src, dst)
        out["renameOverOpenTarget"] = "OK"
        h.close()
        os.unlink(dst)
    except Exception as e:  # noqa: BLE001
        out["renameOverOpenTarget"] = "FAIL: %s: %s" % (type(e).__name__, e)

    # chmod semantics
    try:
        p = os.path.join(d, "mode.txt")
        with open(p, "w") as f:
            f.write("x")
        os.chmod(p, 0o600)
        out["chmod600StatMode"] = oct(os.stat(p).st_mode & 0o777)
        os.unlink(p)
    except Exception as e:  # noqa: BLE001
        out["chmod600StatMode"] = "ERR: %s" % e

    shutil.rmtree(d, ignore_errors=True)
    return out


def main():
    os.makedirs(RESULT_DIR, exist_ok=True)
    out = {}
    out["generatedAt"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    out["host"] = {
        "uname": platform.uname()._asdict(),
        "distro": run('. /etc/os-release; echo "$PRETTY_NAME"'),
        "cpuLogical": os.cpu_count(),
        "memTotalKb": run("awk '/MemTotal/ {print $2}' /proc/meminfo"),
        "rustc": run("rustc --version 2>&1"),
        "cargo": run("cargo --version 2>&1"),
        "git": run("git --version 2>&1"),
        "python": sys.version.split()[0],
        "dbusSessionBus": os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""),
        "dbusSocketExists": os.path.exists("/run/user/0/bus"),
        "inotifyMaxUserWatches": run("cat /proc/sys/fs/inotify/max_user_watches"),
        "inotifyMaxUserInstances": run("cat /proc/sys/fs/inotify/max_user_instances"),
        "filesystems": run("df -T /root /tmp /mnt/e 2>&1"),
        "rustTargets": run("rustup target list --installed 2>&1"),
    }
    out["ext4"] = probe_dir("ext4", "/tmp/grain-platform-probe-ext4")
    drvfs = "/mnt/e/grain-platform-probe-drvfs"
    try:
        out["drvfs"] = probe_dir("drvfs", drvfs)
    except Exception as e:  # noqa: BLE001
        out["drvfs"] = {"tag": "drvfs", "dir": drvfs, "error": "%s: %s" % (type(e).__name__, e)}
    with open(OUT, "w", encoding="utf-8") as f:
        json.dump(out, f, ensure_ascii=False, indent=2)
    print("WROTE " + OUT)
    print(json.dumps(out, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
