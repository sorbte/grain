#!/usr/bin/env python3
"""Audit core (`p1-audit-core`) evidence collector for Linux x64 / WSL2.

Runs the documented gates plus the acceptance-22 audit e2e cases against the
real `grain` binary and writes `evidence.json` + raw logs under
`preflight/results/p1-audit-core/linux/`. Generated files must not be edited by
hand: rerun this script instead.

Requirements for valid evidence:
- the repository (build target) and the temporary data directories must be on
  **ext4**; `/mnt/*` (drvfs) is rejected;
- WSL2 results are labelled `wsl2=true` / not native Linux (see REP.md).

Usages:
  python3 preflight/audit/run-linux-evidence.py --repo /root/grain \
      --out /mnt/e/M/Rust/grain/preflight/results/p1-audit-core/linux
  python3 preflight/audit/run-linux-evidence.py --repo /root/grain --skip-full-e2e  # quick, incomplete evidence
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

E2E_RE = re.compile(r"E2E_CASE\t([^\t]+)\t(pass|fail)\t(\d+)\t(.*)$")
TEST_RE = re.compile(r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed")
P95_RE = re.compile(r"samples=(\d+) p95Ms=([0-9.]+)")

SOURCE_FILES = [
    "crates/grain-core/src/audit/mod.rs",
    "crates/grain-core/src/audit/format.rs",
    "crates/grain-core/src/audit/segments.rs",
    "crates/grain-core/src/audit/chain.rs",
    "crates/grain-core/src/audit/rotator.rs",
    "crates/grain-core/src/audit/log.rs",
    "crates/grain-core/src/audit/tests.rs",
    "crates/grain-core/src/engine/audit.rs",
    "crates/grain-core/src/engine/mod.rs",
    "crates/grain-core/src/protocol.rs",
    "crates/grain-core/src/doctor.rs",
    "crates/grain-core/src/manual.rs",
    "crates/grain-server/src/daemon.rs",
    "crates/grain-server/src/ipc.rs",
    "crates/grain-cli/src/lib.rs",
    "crates/grain-cli/src/human.rs",
    "crates/grain-cli/src/commands/mod.rs",
    "crates/grain-cli/src/commands/audit.rs",
    "crates/grain/tests/e2e_acceptance.rs",
]

REQUIRED_AUDIT_CASES = [
    "audit_startup_repair",
    "audit_rotation_crash",
    "audit_hard_kill",
    "audit_missing_current",
    "audit_fail_closed",
    "audit_append_p95",
]


def run_logged(repo: Path, name: str, log: Path, argv: list[str], env: dict) -> dict:
    started = time.monotonic()
    with log.open("wb") as handle:
        proc = subprocess.run(
            argv,
            cwd=str(repo),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=handle,
            stderr=subprocess.STDOUT,
            check=False,
        )
    duration = round((time.monotonic() - started) * 1000.0, 1)
    return {
        "name": name,
        "command": " ".join(argv),
        "exitCode": proc.returncode,
        "durationMs": duration,
        "log": str(log.relative_to(repo.parent)) if log.is_relative_to(repo.parent) else str(log),
    }


def test_totals(log: Path) -> dict:
    text = log.read_text(errors="replace") if log.exists() else ""
    suites = passed = failed = 0
    for match in TEST_RE.finditer(text):
        suites += 1
        passed += int(match.group(1))
        failed += int(match.group(2))
    return {"suites": suites, "passed": passed, "failed": failed}


def e2e_cases(log: Path) -> list[dict]:
    cases = []
    if not log.exists():
        return cases
    for line in log.read_text(errors="replace").splitlines():
        match = E2E_RE.search(line)
        if match:
            cases.append(
                {
                    "name": match.group(1),
                    "status": match.group(2),
                    "ms": int(match.group(3)),
                    "detail": match.group(4),
                }
            )
    return cases


def git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.stdout.strip()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=str(Path.cwd()), help="repository root on ext4")
    parser.add_argument(
        "--out",
        default="preflight/results/p1-audit-core/linux",
        help="evidence output directory",
    )
    parser.add_argument(
        "--skip-full-e2e",
        action="store_true",
        help="skip the full P0+audit e2e regression (incomplete evidence; never use for closure)",
    )
    parser.add_argument(
        "--allow-unsupported-fs",
        action="store_true",
        help="do not fail when the repo is not on ext4 (non-evidence debugging only)",
    )
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    if not (repo / "Cargo.toml").is_file():
        print(f"not a Grain repo: {repo}", file=sys.stderr)
        return 2
    out = Path(args.out)
    if not out.is_absolute():
        out = repo / out
    raw = out / "raw"
    raw.mkdir(parents=True, exist_ok=True)

    wsl = "WSL_DISTRO_NAME" in os.environ or "microsoft" in Path("/proc/version").read_text(errors="replace").lower()
    if str(repo).startswith("/mnt/"):
        print(f"REJECTED: repo is on /mnt/* (drvfs): {repo}; copy it to ext4 (e.g. /root/grain)", file=sys.stderr)
        return 2
    df_repo = subprocess.run(
        ["df", "-T", str(repo)], capture_output=True, text=True, check=False
    ).stdout.lower()
    fs_type = df_repo.splitlines()[-1].split()[1] if len(df_repo.splitlines()) > 1 else "unknown"
    if fs_type != "ext4" and not args.allow_unsupported_fs:
        print(f"REJECTED: repo filesystem is {fs_type!r}, Linux evidence requires ext4 ({df_repo})", file=sys.stderr)
        return 2

    workspace_tmp = repo / ".buildtmp" / "test-temp-linux"
    workspace_tmp.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ)
    env.update(
        {
            "TMPDIR": str(workspace_tmp),
            "TEMP": str(workspace_tmp),
            "TMP": str(workspace_tmp),
            "CARGO_TARGET_DIR": str(repo / "target"),
        }
    )

    print(f"[audit-evidence] repo={repo}")
    print(f"[audit-evidence] out={out}")
    print(f"[audit-evidence] fs={fs_type} wsl2={wsl}")

    # --- host profile (REP) -------------------------------------------------
    host_profile: dict = {}
    host_log = raw / "host-profile.log"
    collector = repo / "preflight" / "p0-bench" / "collect-host-profile.sh"
    if collector.is_file():
        host_json = raw / "host-profile.json"
        proc = subprocess.run(
            [
                "bash",
                str(collector),
                "--json",
                "--out",
                str(host_json),
                "--data-dir",
                str(workspace_tmp),
            ],
            cwd=str(repo),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=host_log.open("wb"),
            stderr=subprocess.STDOUT,
            check=False,
        )
        if host_json.is_file():
            try:
                host_profile = json.loads(host_json.read_text())
            except json.JSONDecodeError:
                host_profile = {"error": "host-profile.json is not valid JSON"}
        if proc.returncode != 0:
            host_profile.setdefault("error", f"collector exit {proc.returncode}")
    else:
        host_profile = {"error": f"missing {collector}"}

    # --- git + binary identity ---------------------------------------------
    git_head = git(repo, "rev-parse", "HEAD")
    git_status = git(repo, "status", "--porcelain").splitlines()
    (raw / "git-status.txt").write_text("\n".join(git_status) + ("\n" if git_status else ""))
    (raw / "df-T.txt").write_text(df_repo)

    # --- gates --------------------------------------------------------------
    gates: list[dict] = []

    def gate(name: str, argv: list[str], log_name: str) -> None:
        gates.append(run_logged(repo, name, raw / log_name, argv, env))

    gate("fmt", ["cargo", "fmt", "--all", "--check"], "cargo-fmt.log")
    gate("clippy", ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"], "clippy.log")
    gate("workspace_lib", ["cargo", "test", "--workspace", "--lib"], "workspace-lib.log")
    gate("vault_cli_e2e", ["cargo", "test", "-p", "grain", "--test", "vault_cli_e2e"], "vault-cli-e2e.log")
    gate("audit_unit", ["cargo", "test", "-p", "grain-core", "--lib", "audit::"], "audit-unit.log")
    gate(
        "linux_dir_fsync",
        ["cargo", "test", "-p", "grain-core", "--lib", "audit::tests::linux_"],
        "audit-linux-dir-fsync.log",
    )
    gate(
        "audit_e2e",
        [
            "cargo",
            "test",
            "-p",
            "grain",
            "--test",
            "e2e_acceptance",
            "audit_",
            "--",
            "--test-threads=1",
            "--nocapture",
        ],
        "audit-e2e.log",
    )
    if args.skip_full_e2e:
        gates.append(
            {
                "name": "full_e2e",
                "command": "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture",
                "exitCode": 0,
                "durationMs": 0,
                "log": "skipped (--skip-full-e2e; evidence incomplete)",
            }
        )
    else:
        gate(
            "full_e2e",
            [
                "cargo",
                "test",
                "-p",
                "grain",
                "--test",
                "e2e_acceptance",
                "--",
                "--test-threads=1",
                "--nocapture",
            ],
            "e2e-full.log",
        )

    # --- parse audit evidence ----------------------------------------------
    audit_unit = test_totals(raw / "audit-unit.log")
    linux_dir_fsync = test_totals(raw / "audit-linux-dir-fsync.log")
    workspace_lib = test_totals(raw / "workspace-lib.log")
    vault_cli = test_totals(raw / "vault-cli-e2e.log")
    audit_cases = e2e_cases(raw / "audit-e2e.log")
    full_cases = [] if args.skip_full_e2e else e2e_cases(raw / "e2e-full.log")

    p95_samples = p95_ms = None
    audit_text = (raw / "audit-e2e.log").read_text(errors="replace") if (raw / "audit-e2e.log").exists() else ""
    match = P95_RE.search(audit_text)
    if match:
        p95_samples = int(match.group(1))
        p95_ms = float(match.group(2))

    source_hashes = {}
    for relative in SOURCE_FILES:
        path = repo / relative
        source_hashes[relative] = (
            hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else "missing"
        )

    binary = repo / "target" / "debug" / "grain"
    binary_sha256 = hashlib.sha256(binary.read_bytes()).hexdigest() if binary.is_file() else "missing"

    case_names = [case["name"] for case in audit_cases]
    missing_cases = [name for name in REQUIRED_AUDIT_CASES if name not in case_names]
    failed_audit = [case for case in audit_cases if case["status"] != "pass"]
    failed_full = [case for case in full_cases if case["status"] != "pass"]
    failed_gates = [gate for gate in gates if gate["exitCode"] != 0]

    acceptance22 = {
        "half_line_repair_and_audit_repair": {
            "status": "pass" if _case_ok(audit_cases, "audit_startup_repair") else "fail",
            "evidence": "e2eCases[name=audit_startup_repair]",
        },
        "rotation_crash_keeps_fsynced_rows": {
            "status": "pass" if _case_ok(audit_cases, "audit_rotation_crash") else "fail",
            "stepsObserved": len([case for case in audit_cases if case["name"] == "audit_rotation_crash"]),
            "method": "debug-only rotation-boundary abort in a child process (no unwinding/Drop = kill -9 crash semantics)",
            "evidence": "e2eCases[name=audit_rotation_crash]",
        },
        "real_hard_kill_recoverable": {
            "status": "pass" if _case_ok(audit_cases, "audit_hard_kill") else "fail",
            "evidence": "e2eCases[name=audit_hard_kill]",
        },
        "missing_current_carries_chain": {
            "status": "pass" if _case_ok(audit_cases, "audit_missing_current") else "fail",
            "evidence": "e2eCases[name=audit_missing_current]",
        },
        "audit_unwritable_fail_closed": {
            "status": "pass" if _case_ok(audit_cases, "audit_fail_closed") else "fail",
            "evidence": "e2eCases[name=audit_fail_closed]",
        },
        "linux_directory_fsync_injection": {
            "status": "pass" if linux_dir_fsync["failed"] == 0 and linux_dir_fsync["passed"] >= 2 else "fail",
            "tests": linux_dir_fsync,
            "evidence": "gates[name=linux_dir_fsync]",
        },
        "audit_append_p95_informational": {
            "status": "measured" if p95_ms is not None else "missing",
            "samples": p95_samples,
            "p95Ms": p95_ms,
            "method": "Engine::append_read_audit in-process, 40 samples, p95; excludes caller decryption; informational only (not a §9.1 budget)",
            "evidence": "e2eCases[name=audit_append_p95]",
        },
    }

    all_passed = (
        not failed_gates
        and not failed_audit
        and not missing_cases
        and audit_unit["failed"] == 0
        and linux_dir_fsync["failed"] == 0
        and linux_dir_fsync["passed"] >= 2
        and p95_ms is not None
        and not args.skip_full_e2e
        and full_cases
        and not failed_full
    )

    evidence = {
        "schemaVersion": 1,
        "change": "p1-audit-core",
        "kind": "linux-evidence",
        "platform": "linux",
        "wsl2": wsl,
        "repId": host_profile.get("repId", "unknown"),
        "hostProfile": host_profile,
        "generatedAt": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "filesystem": {"dataDirFs": fs_type, "dfT": df_repo, "repo": str(repo)},
        "git": {"head": git_head, "dirty": bool(git_status), "statusEntries": len(git_status)},
        "binary": {"path": "target/debug/grain", "sha256": binary_sha256},
        "sourceFiles": source_hashes,
        "environmentNote": "TMPDIR mapped to .buildtmp/test-temp-linux (ext4); WSL2 is not native Linux (REP.md)",
        "gates": gates,
        "tests": {
            "workspaceLib": workspace_lib,
            "auditUnit": audit_unit,
            "vaultCliE2E": vault_cli,
            "linuxDirFsync": linux_dir_fsync,
        },
        "e2eCases": audit_cases,
        "fullE2ECases": full_cases,
        "auditP95": {
            "samples": p95_samples,
            "p95Ms": p95_ms,
            "method": "Engine::append_read_audit in-process (40 samples, p95); excludes caller decryption",
            "informational": True,
            "notA9_1Budget": True,
            "repId": host_profile.get("repId", "unknown"),
            "binarySha256": binary_sha256,
        },
        "acceptance22": acceptance22,
        "allPassed": bool(all_passed),
    }
    evidence_path = out / "evidence.json"
    evidence_path.write_text(json.dumps(evidence, indent=2, ensure_ascii=False) + "\n")

    print("[audit-evidence] gates:")
    for gate_result in gates:
        print(
            "  - {name:<16} exit={exitCode} {durationMs:>8}ms log={log}".format(
                **gate_result
            )
        )
    print(f"[audit-evidence] audit unit: passed={audit_unit['passed']} failed={audit_unit['failed']}")
    print(
        f"[audit-evidence] linux dir fsync injection: passed={linux_dir_fsync['passed']} failed={linux_dir_fsync['failed']}"
    )
    print(
        f"[audit-evidence] audit e2e cases={len(audit_cases)} failed={len(failed_audit)} missingRequired={missing_cases}"
    )
    if not args.skip_full_e2e:
        print(f"[audit-evidence] full e2e cases={len(full_cases)} failed={len(failed_full)}")
    print(f"[audit-evidence] append p95: samples={p95_samples} p95Ms={p95_ms}")
    print(f"[audit-evidence] allPassed={all_passed}")
    print(f"[audit-evidence] evidence={evidence_path}")
    return 0 if all_passed else 1


def _case_ok(cases: list[dict], name: str) -> bool:
    matched = [case for case in cases if case["name"] == name]
    return bool(matched) and all(case["status"] == "pass" for case in matched)


if __name__ == "__main__":
    sys.exit(main())
