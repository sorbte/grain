#!/usr/bin/env python3
"""Validate `.github/workflows/ci.yml` locally (task 5.7).

Checks, without GitHub:
  1. the workflow file parses as YAML (PyYAML);
  2. the closeout CI jobs exist and are wired together
     (windows-native / linux-gnu / linux-musl / closeout-evidence);
  3. each job invokes the SAME entry scripts as the local matrix
     (`preflight/ci/run-local-matrix.ps1` / `.sh`), so job commands and local
     matrix commands cannot drift silently;
  4. the evidence validator is invoked by CI and by the local matrix evidence
     checks (`preflight/ci/check-closeout-evidence.py`);
  5. the matrix scripts themselves still contain the documented gate command
     strings (fmt/clippy/test/e2e/bench) that the CI jobs delegate to.

Requires PyYAML (available in this repo's WSL Ubuntu python3; on Windows install
it with `py -m pip install pyyaml` if needed).

Usage:
  python3 preflight/ci/validate-ci-workflow.py            # repo-relative defaults
  python3 preflight/ci/validate-ci-workflow.py --workflow .github/workflows/ci.yml
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

try:
    import yaml
except ImportError:  # pragma: no cover - environment hint
    sys.exit(
        "PyYAML is required to validate the workflow "
        "(python3 -m pip install pyyaml; WSL Ubuntu-22.04 already has it)"
    )

EXPECTED_JOBS = ["windows-native", "linux-gnu", "linux-musl", "closeout-evidence"]

# Gate command strings that must appear in the local matrix scripts; the CI
# jobs delegate to these scripts, so this is the "job commands == local matrix"
# consistency check.
PS1_GATES = [
    "cargo fmt --all --check",
    "cargo clippy --workspace --all-targets -- -D warnings",
    "cargo test --workspace --all-targets",
    "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture",
    "run-product-e2e.ps1",
    "--docs 2000",
]
SH_GATES = [
    'cargo fmt --all --check',
    'cargo clippy --workspace --all-targets -- -D warnings',
    'cargo test --workspace --all-targets',
    'cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture',
    '--target x86_64-unknown-linux-musl',
    '--docs 2000',
]


def steps_of(job: dict) -> list[dict]:
    return [step for step in (job.get("steps") or []) if isinstance(step, dict)]


def run_text(job: dict) -> str:
    chunks = []
    for step in steps_of(job):
        run = step.get("run")
        if isinstance(run, str):
            chunks.append(run)
    return "\n".join(chunks)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--workflow", default=".github/workflows/ci.yml", help="workflow path")
    parser.add_argument("--repo-root", default=".", help="repository root")
    args = parser.parse_args()

    repo = Path(args.repo_root).resolve()
    workflow_path = repo / args.workflow
    problems: list[str] = []
    checks: list[str] = []

    if not workflow_path.is_file():
        print(f"MISSING workflow: {workflow_path}")
        return 1
    text = workflow_path.read_text(encoding="utf-8")
    try:
        document = yaml.safe_load(text)
    except yaml.YAMLError as error:
        print(f"YAML PARSE FAIL: {workflow_path}: {error}")
        return 1
    if not isinstance(document, dict):
        print(f"YAML PARSE FAIL: top-level document is not a mapping: {workflow_path}")
        return 1
    checks.append(f"YAML parses: {workflow_path}")

    jobs = document.get("jobs") or {}
    if not isinstance(jobs, dict) or not jobs:
        problems.append("no jobs mapping found")
        jobs = {}
    for name in EXPECTED_JOBS:
        if name not in jobs:
            problems.append(f"missing job: {name}")
    checks.append(f"jobs: {', '.join(jobs)}")

    # `on:` is parsed as boolean True by YAML 1.1 parsers; accept either spelling.
    triggers = document.get("on", document.get(True))
    if not triggers:
        problems.append("workflow has no `on:` triggers")
    else:
        checks.append(f"triggers: {sorted(triggers) if isinstance(triggers, dict) else triggers}")

    windows_run = run_text(jobs.get("windows-native") or {})
    linux_run = run_text(jobs.get("linux-gnu") or {})
    musl_run = run_text(jobs.get("linux-musl") or {})
    evidence_run = run_text(jobs.get("closeout-evidence") or {})

    if "preflight/ci/run-local-matrix.ps1" not in windows_run:
        problems.append("windows-native does not run preflight/ci/run-local-matrix.ps1")
    else:
        checks.append("windows-native -> preflight/ci/run-local-matrix.ps1")
    if "preflight/ci/run-local-matrix.sh" not in linux_run:
        problems.append("linux-gnu does not run preflight/ci/run-local-matrix.sh")
    else:
        checks.append("linux-gnu -> preflight/ci/run-local-matrix.sh")
    if "--target x86_64-unknown-linux-musl" not in musl_run:
        problems.append("linux-musl does not build the x86_64-unknown-linux-musl target")
    else:
        checks.append("linux-musl -> x86_64-unknown-linux-musl build")
    if "check-closeout-evidence.py" not in windows_run or "check-closeout-evidence.py" not in linux_run:
        problems.append("platform jobs do not validate their evidence with check-closeout-evidence.py")
    if "windows-cross-session-probe.ps1" not in windows_run:
        problems.append("windows-native does not run preflight/platform/windows-cross-session-probe.ps1 (task 5.4 evidence)")
    else:
        checks.append("windows-native -> windows-cross-session-probe.ps1 (blocked evidence on CI)")
    if "native-linux-verify.sh" not in linux_run:
        problems.append("linux-gnu does not record native-Linux evidence with native-linux-verify.sh (task 5.3)")
    else:
        checks.append("linux-gnu -> native-linux-verify.sh --use-existing-matrix")
    if "check-closeout-evidence.py" not in evidence_run:
        problems.append("closeout-evidence does not validate evidence with check-closeout-evidence.py")
    if "check-closeout-evidence.py" in evidence_run:
        checks.append("closeout-evidence -> check-closeout-evidence.py")

    evidence_job = jobs.get("closeout-evidence") or {}
    needs = evidence_job.get("needs") or []
    if isinstance(needs, str):
        needs = [needs]
    missing_needs = [name for name in ("windows-native", "linux-gnu", "linux-musl") if name not in needs]
    if missing_needs:
        problems.append(f"closeout-evidence needs jobs missing: {missing_needs}")
    else:
        checks.append(f"closeout-evidence needs: {needs}")

    # Local matrix scripts must still contain the documented gate commands.
    ps1_path = repo / "preflight/ci/run-local-matrix.ps1"
    sh_path = repo / "preflight/ci/run-local-matrix.sh"
    for path, gates, label in [(ps1_path, PS1_GATES, "run-local-matrix.ps1"), (sh_path, SH_GATES, "run-local-matrix.sh")]:
        if not path.is_file():
            problems.append(f"missing local matrix script: {path}")
            continue
        body = path.read_text(encoding="utf-8")
        for gate in gates:
            if gate not in body:
                problems.append(f"{label} is missing gate command string: {gate!r}")
        checks.append(f"{label}: {len(gates)} gate command strings present")

    print(f"workflow: {workflow_path}")
    for line in checks:
        print(f"  ok: {line}")
    print("")
    if problems:
        print("CI WORKFLOW CHECK: FAIL")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    print("CI WORKFLOW CHECK: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
