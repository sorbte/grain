#!/usr/bin/env python3
"""Validate the p0-closeout CI/e2e evidence JSON files (pure stdlib).

Used by:
- the GitHub Actions `closeout-evidence` job after downloading the artifacts
  uploaded by the `windows-native` / `linux-gnu` / `linux-musl` jobs;
- locally after running `preflight/ci/run-local-matrix.ps1` / `.sh` and
  `preflight/mcp-e2e/run-product-e2e.ps1`.

It never fabricates numbers: it only parses the evidence actually written by
the harnesses and fails loudly when a required file is missing, unparsable, or
records a failed/partial/blocked status (unless the corresponding --allow-*
flag is passed for a deliberate partial local run).

Typical usage:
  python preflight/ci/check-closeout-evidence.py \
      --root preflight/results/p0-closeout \
      --require windows,linux,mcp-product
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

WINDOWS_DEFAULT = "ci/windows.json"
LINUX_DEFAULT = "ci/linux.json"
MCP_PRODUCT_DEFAULT = "e2e/mcp-product.json"
PRODUCT_HARNESS_DEFAULT = "e2e/mcp-product-harness.json"

PASS_STATUSES = {"pass"}
PARTIAL_STATUSES = {"partial"}


def load_json(path: Path) -> dict:
    try:
        with path.open("r", encoding="utf-8") as handle:
            value = json.load(handle)
    except FileNotFoundError:
        raise SystemExit(f"MISSING evidence file: {path}")
    except json.JSONDecodeError as error:
        raise SystemExit(f"UNPARSABLE evidence JSON: {path}: {error}")
    if not isinstance(value, dict):
        raise SystemExit(f"evidence is not a JSON object: {path}")
    return value


def summary_line(label: str, record: dict) -> str:
    summary = record.get("summary") or {}
    return (
        f"{label}: status={record.get('status')} "
        f"pass={summary.get('pass')} total={summary.get('total')} "
        f"passed={summary.get('passed')} failed={summary.get('failed')} "
        f"skipped={summary.get('skipped')} exitCode={summary.get('exitCode')}"
    )


def check_matrix(
    record: dict,
    path: Path,
    label: str,
    problems: list[str],
    notes: list[str],
    allow_partial: bool,
    allow_blocked: bool,
) -> None:
    status = record.get("status")
    summary = record.get("summary") or {}
    if record.get("kind") != "local-ci-matrix":
        problems.append(f"{label}: kind is {record.get('kind')!r}, expected 'local-ci-matrix' ({path})")
    if status in PASS_STATUSES:
        pass
    elif status in PARTIAL_STATUSES and allow_partial:
        notes.append(f"{label}: status=partial (allowed by --allow-partial, not a full gate run) ({path})")
    elif status == "blocked" and allow_blocked:
        notes.append(f"{label}: status=blocked (allowed by --allow-blocked, environment limitation) ({path})")
    else:
        problems.append(f"{label}: status={status!r} is not a pass ({path})")
    if summary.get("pass") is not True and not (allow_partial or allow_blocked):
        problems.append(f"{label}: summary.pass is not true ({path})")
    if summary.get("exitCode") not in (0, None) and not (allow_partial or allow_blocked):
        problems.append(f"{label}: summary.exitCode={summary.get('exitCode')} ({path})")
    failed = summary.get("failed")
    if isinstance(failed, int) and failed > 0:
        problems.append(f"{label}: summary.failed={failed} ({path})")
    if not record.get("stages"):
        if allow_partial or allow_blocked:
            notes.append(f"{label}: no stages recorded (allowed for partial/blocked evidence) ({path})")
        else:
            problems.append(f"{label}: no stages recorded ({path})")
    if not record.get("gitHead"):
        problems.append(f"{label}: gitHead missing ({path})")
    if record.get("platform") not in ("windows", "linux"):
        problems.append(f"{label}: platform={record.get('platform')!r} ({path})")


def check_mcp_product(record: dict, path: Path, problems: list[str], allow_partial: bool) -> None:
    summary = record.get("summary") or {}
    if record.get("schema") != "grain/preflight-mcp-product/1":
        problems.append(f"mcp-product: unexpected schema {record.get('schema')!r} ({path})")
    if record.get("mode") != "product-daemon-http":
        problems.append(f"mcp-product: mode is {record.get('mode')!r} ({path})")
    if record.get("status") != "pass" and not allow_partial:
        problems.append(f"mcp-product: status={record.get('status')!r} ({path})")
    if summary.get("pass") is not True:
        problems.append(f"mcp-product: summary.pass is not true ({path})")
    if summary.get("failed"):
        problems.append(f"mcp-product: summary.failed={summary.get('failed')} ({path})")
    if summary.get("skipped") and not allow_partial:
        problems.append(f"mcp-product: summary.skipped={summary.get('skipped')} ({path})")
    cases = record.get("cases") or []
    if len(cases) < 18:
        problems.append(
            f"mcp-product: only {len(cases)} cases recorded; expected the 18 product assertions ({path})"
        )
    failed_cases = [case.get("id") for case in cases if case.get("status") == "FAIL"]
    if failed_cases:
        problems.append(f"mcp-product: FAIL cases {failed_cases} ({path})")
    required_ids = {
        "product.tools_list",
        "product.tools_call_kb_store",
        "product.tools_call_kb_get",
        "product.auth_401_missing_bearer",
        "product.header_missing_protocol_version",
        "product.header_missing_mcp_method",
        "product.old_version_rejected",
        "product.stateless_get_405",
        "product.stateless_delete_405",
    }
    seen = {case.get("id") for case in cases}
    missing = sorted(required_ids - seen)
    if missing:
        problems.append(f"mcp-product: required cases missing: {missing} ({path})")
    # The token value must never appear in evidence: only path/length/shape are allowed.
    token = record.get("tokenFile") or {}
    if "value" in token or "token" in token:
        problems.append(f"mcp-product: tokenFile contains the token value ({path})")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "--root",
        default="preflight/results/p0-closeout",
        help="evidence root directory (default: preflight/results/p0-closeout)",
    )
    parser.add_argument(
        "--require",
        default="windows,linux,mcp-product",
        help="comma-separated evidence documents that must exist (windows, linux, mcp-product, product-harness; use 'none' for no required file)",
    )
    parser.add_argument("--windows", default=WINDOWS_DEFAULT, help=f"Windows matrix JSON (default: {WINDOWS_DEFAULT})")
    parser.add_argument("--linux", default=LINUX_DEFAULT, help=f"Linux matrix JSON (default: {LINUX_DEFAULT})")
    parser.add_argument("--mcp-product", default=MCP_PRODUCT_DEFAULT, help=f"MCP product JSON (default: {MCP_PRODUCT_DEFAULT})")
    parser.add_argument(
        "--product-harness",
        default=PRODUCT_HARNESS_DEFAULT,
        help=f"product harness JSON (default: {PRODUCT_HARNESS_DEFAULT})",
    )
    parser.add_argument("--allow-partial", action="store_true", help="accept status=partial matrix evidence (local subset runs)")
    parser.add_argument("--allow-blocked", action="store_true", help="accept status=blocked matrix evidence (environment limitation)")
    args = parser.parse_args()

    root = Path(args.root)
    required = {item.strip() for item in args.require.split(",") if item.strip() and item.strip() != "none"}
    problems: list[str] = []
    notes: list[str] = []
    checked: list[str] = []

    if "windows" in required or (root / args.windows).is_file():
        try:
            record = load_json(root / args.windows)
            print(summary_line("windows.json", record))
            check_matrix(
                record,
                root / args.windows,
                "windows.json",
                problems,
                notes,
                args.allow_partial,
                args.allow_blocked,
            )
            checked.append("windows")
        except SystemExit as error:
            problems.append(str(error))

    if "linux" in required or (root / args.linux).is_file():
        try:
            record = load_json(root / args.linux)
            print(summary_line("linux.json", record))
            check_matrix(
                record,
                root / args.linux,
                "linux.json",
                problems,
                notes,
                args.allow_partial,
                args.allow_blocked,
            )
            checked.append("linux")
        except SystemExit as error:
            problems.append(str(error))

    if "mcp-product" in required or (root / args.mcp_product).is_file():
        try:
            record = load_json(root / args.mcp_product)
            print(summary_line("mcp-product.json", record))
            check_mcp_product(record, root / args.mcp_product, problems, args.allow_partial)
            checked.append("mcp-product")
        except SystemExit as error:
            problems.append(str(error))

    if "product-harness" in required or (root / args.product_harness).is_file():
        try:
            record = load_json(root / args.product_harness)
            print(
                "mcp-product-harness.json: status={0} e2eExit={1} grainSha256={2}".format(
                    record.get("status"),
                    (record.get("e2e") or {}).get("exitCode"),
                    (record.get("binaries") or {}).get("grain", {}).get("sha256"),
                )
            )
            if record.get("kind") != "mcp-product-e2e-harness":
                problems.append(f"mcp-product-harness: unexpected kind {record.get('kind')!r}")
            if record.get("status") != "pass":
                problems.append(f"mcp-product-harness: status={record.get('status')!r}, expected 'pass'")
            checked.append("product-harness")
        except SystemExit as error:
            problems.append(str(error))

    missing = sorted(required - set(checked))
    if missing:
        problems.append(f"required evidence not checked/available: {missing}")

    print("")
    if notes:
        for note in notes:
            print(f"note: {note}")
    if problems:
        print("EVIDENCE CHECK: FAIL")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    print(f"EVIDENCE CHECK: PASS ({', '.join(checked) or 'no documents'})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
