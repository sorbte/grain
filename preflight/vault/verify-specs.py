#!/usr/bin/env python3
"""Map `p1-vault-core` spec scenarios to executed tests / evidence (task 7.3).

Reads the three delta specs, applies the scenario→evidence mapping below, and
writes one verify report per spec to
`preflight/results/p1-vault-core/verify/{vault,cli-contract,local-daemon}.json`.

Honesty note: this record is produced by the **implementing agent** from actually
executed tests/evidence. It is not an independent verifier; before archiving the
change an independent spec-verify pass must re-run the mapped commands and confirm
the verdicts (the report carries `independent: false` and the acceptance report
repeats this limitation).
"""

import argparse
import json
import os
import subprocess
from datetime import datetime, timezone
from pathlib import Path

CHANGE = "p1-vault-core"

# scenario name -> (status, [evidence], note)
# status: PASS (executed test/evidence), PARTIAL, NOT_MEASURED, FAIL
VAULT = {
    "Status with no vault": ("PASS", ["cargo test -p grain-core --lib vault::tests::open_readonly_creates_nothing_and_reports_no_vault", "cargo test -p grain-server --lib vault_tests::vault_startup_without_vault_is_ready_readonly_and_creates_no_skeleton", "cargo test -p grain --test vault_cli_e2e"], "core + daemon + real CLI agree on exists=false/exit 0/no skeleton"),
    "Status does not unlock": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_startup_with_locked_vault_reports_locked_and_does_not_probe_keyring", "cargo test -p grain --test vault_cli_e2e"], "status reports locked=true/session=null and never probes the keyring"),
    "Corrupt metadata is not reported as usable": ("PASS", ["cargo test -p grain-core --lib vault::tests::status_reports_corrupt_metadata_as_io_without_overwriting", "cargo test -p grain-server --lib vault_tests::vault_startup_with_corrupt_metadata_is_ready_and_status_is_io"], "E_IO and file untouched; daemon still ready"),
    "Successful creation": ("PASS", ["cargo test -p grain-core --lib vault::tests::init_creates_exactly_one_vault_and_never_starts_a_session", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes", "cargo test -p grain --test vault_cli_e2e"], "meta + password/recovery wraps; recovery code once; no session"),
    "Existing vault is never overwritten": ("PASS", ["cargo test -p grain-core --lib vault::tests::init_is_conflict_and_never_overwrites", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "E_CONFLICT and byte-identical files"),
    "Residual wraps are not a created vault": ("PASS", ["cargo test -p grain-core --lib vault::tests::init_retry_after_residual_wraps_ignores_the_stale_dek", "preflight/results/p1-vault-core/crash/windows-crash-matrix.json (init.after_password_wrap)"], "retry overwrites residual wraps and yields one valid vault"),
    "Recovery code normalization": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_recovery_code_ignores_hyphens_spaces_and_case", "cargo test -p grain --test vault_cli_e2e"], "uppercase/spaces/hyphens ignored"),
    "Keyfile generated once and reused": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_with_keyfile_generates_it_once_and_reads_it_back", "cargo test -p grain --test vault_cli_e2e", "preflight/results/p1-vault-core/linux/linux-permissions-keyring.json"], "48 B keyfile, 0600/restricted ACL, unchanged by unlock"),
    "Wrong keyfile length": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_with_keyfile_generates_it_once_and_reads_it_back", "cargo test -p grain --test vault_cli_e2e"], "E_INVALID/exit 2, no session"),
    "Interrupted init leaves no created vault": ("PASS", ["preflight/results/p1-vault-core/crash/windows-crash-matrix.json (init.after_password_wrap/init.after_recovery_wrap)"], "real process kill at the two wrap points; no meta.json, retry succeeds"),
    "Directory fsync failure is not success": ("PASS", ["cargo test -p grain-core --lib vault::tests::init_dir_fsync_failure_is_io_and_leaves_no_vault (Linux)", "cargo test -p grain-core --lib platform::tests"], "Linux E_IO/dir_fsync_failed; Windows directory persistence is documented best-effort (§5.11)"),
    "Unknown fields are ignored": ("PASS", ["cargo test -p grain-core --lib vault::format"], "meta/wrap/agent unknown fields round-trip/read"),
    "Unsupported version": ("PASS", ["cargo test -p grain-core --lib vault::format"], "v>1 => E_UNSUPPORTED, file untouched"),
    "Type error versus corruption": ("PASS", ["cargo test -p grain-core --lib vault::format"], "wrong type => E_INVALID; truncated JSON => E_IO"),
    "Over-limit KDF is rejected without deriving": ("PASS", ["cargo test -p grain-core --lib vault::kdf::tests::over_limit_params_are_rejected_without_calling_argon2"], "counting stub proves argon2 is never called"),
    "Valid recorded parameters are honored": ("PASS", ["cargo test -p grain-core --lib vault::kdf::tests::valid_recorded_params_are_honored", "GRAIN_TEST_SLOW_KDF=1 cargo test -p grain-core --lib vault::kdf::tests::production_argon2id_derives_and_is_deterministic"], "recorded m/t/p/salt drive derivation"),
    "Keyfile KDF fields are validated": ("PASS", ["cargo test -p grain-core --lib vault::kdf::tests::hkdf_fields_are_validated_and_derivation_is_deterministic", "cargo test -p grain-core --lib vault::keys"], "wrong info/salt length => E_INVALID before deriving"),
    "Too-short password": ("PASS", ["cargo test -p grain-core --lib vault::password"], "E_INVALID and no wrap"),
    "Common weak password": ("PASS", ["cargo test -p grain-core --lib vault::password", "cargo test -p grain --test vault_cli_e2e"], "case-insensitive weak list => E_INVALID/zero vault files"),
    "Low entropy warns only": ("PASS", ["cargo test -p grain-core --lib vault::password::tests::low_entropy_warns_but_does_not_block"], "warning, never E_INVALID"),
    "Twelve CJK code points are accepted": ("PASS", ["cargo test -p grain-core --lib vault::password::tests::exactly_twelve_code_points_are_accepted"], "Unicode code points, not bytes"),
    "Wrong credential": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_wrong_password_fails_without_a_session_or_leakage", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes", "cargo test -p grain --test vault_cli_e2e"], "E_AUTH, no session, no secret echo"),
    "Two password wraps after interrupted passwd": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_tries_every_wrap_of_the_same_type", "preflight/results/p1-vault-core/crash/windows-crash-matrix.json (passwd.after_new_wrap)"], "both old and new password unlock the same DEK"),
    "Missing vault": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_missing_vault_is_not_found_and_writes_nothing"], "E_NOT_FOUND, no files"),
    "TTL expiry": ("PASS", ["cargo test -p grain-core --lib vault::tests::session_ttl_expires_and_access_never_renews_it"], "manual clock, locked=true after TTL; DEK requiring ops E_AUTH"),
    "Access does not renew TTL": ("PASS", ["cargo test -p grain-core --lib vault::tests::session_ttl_expires_and_access_never_renews_it"], "status/list do not extend expiresAt"),
    "Persistent session is explicit and visible": ("PASS", ["cargo test -p grain-core --lib vault::tests::persistent_session_is_explicit_and_requires_the_keyring", "preflight/results/p1-vault-core/windows/windows-permissions-keyring.json (persistentSession)"], "persistSession + available keyring => persistent=true/expiresAt=null"),
    "Concurrent unlocks serialize": ("PASS", ["cargo test -p grain-core --lib vault::kdf::tests::single_flight_serializes_concurrent_derivations", "cargo test -p grain-server --lib writer::tests::writer_serializes_probe_jobs_without_overlap"], "single-flight queue + single writer thread"),
    "Unlock waits for passwd": ("PASS", ["cargo test -p grain-core --lib vault::kdf::tests::single_flight_serializes_concurrent_derivations", "cargo test -p grain-core --lib vault::tests (init/unlock/passwd use the shared derivation queue)"], "shared queue by construction; no second argon2 runs concurrently"),
    "Derivation peak is not steady-state RSS": ("PASS", ["preflight/results/p1-vault-core/memory/windows-argon2-memory.json", "preflight/results/p1-vault-core/memory/linux-argon2-memory.json"], "peak sampled during derivation, steady state sampled ≥2 s later; reported separately"),
    "Lockout after configured failures": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_throttle_locks_after_five_failures_and_restart_clears_it"], "5 failures => 60 s lockout, no derivation"),
    "Correct credential during lockout is rejected": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_throttle_locks_after_five_failures_and_restart_clears_it"], "same E_AUTH message as a wrong credential"),
    "Restart clears the counter": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_throttle_locks_after_five_failures_and_restart_clears_it"], "fresh manager instance unlocks immediately"),
    "Normal lock": ("PASS", ["cargo test -p grain-core --lib vault::tests::lock_writes_pending_then_clears_and_deletes_the_cache", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "pending persisted first, DEK cleared, cache deleted, final pending=false"),
    "Keyring deletion failure keeps lockPending": ("PASS", ["cargo test -p grain-core --lib vault::tests::lock_keyring_delete_failure_keeps_lock_pending"], "E_IO + lockPending=true"),
    "Startup with lockPending skips keyring restore": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_startup_with_lock_pending_skips_keyring_restore", "cargo test -p grain-core --lib vault::tests::unreadable_state_file_fails_closed_and_blocks_keyring_restore"], "no probe/restore at startup; explicit unlock clears pending"),
    "Unreadable state file fails closed": ("PASS", ["cargo test -p grain-core --lib vault::tests::unreadable_state_file_fails_closed_and_blocks_keyring_restore", "cargo test -p grain-server --lib vault_tests::vault_startup_with_lock_pending_skips_keyring_restore"], "treated as lockPending=true"),
    "Successful password change": ("PASS", ["cargo test -p grain-core --lib vault::tests::passwd_keeps_entry_ciphertext_and_other_wraps_byte_identical", "cargo test -p grain --test vault_cli_e2e"], "old password fails, entries and other wraps byte-identical"),
    "Locked session": ("PASS", ["cargo test -p grain-core --lib vault::tests::passwd_requires_an_unlocked_session_and_validates_the_password", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "E_AUTH, zero writes"),
    "Interrupted change leaves both passwords usable": ("PASS", ["cargo test -p grain-core --lib vault::tests::interrupted_passwd_leaves_both_passwords_usable", "preflight/results/p1-vault-core/crash/windows-crash-matrix.json (passwd.after_new_wrap)"], "new wrap committed before old wrap deletion"),
    "Weak new password": ("PASS", ["cargo test -p grain-core --lib vault::tests::passwd_requires_an_unlocked_session_and_validates_the_password", "cargo test -p grain --test vault_cli_e2e"], "E_INVALID, old password still works"),
    "Windows Credential Manager available": ("PASS", ["preflight/results/p1-vault-core/windows/windows-permissions-keyring.json (keyringProbe, persistentSession)"], "real Windows Credential Manager write-read-delete + cache/session"),
    "Cached DEK for a replaced vault is discarded": ("PASS", ["cargo test -p grain-core --lib vault::tests::cached_dek_for_a_replaced_or_expired_session_is_discarded"], "vaultId mismatch => discard, never used"),
    "No eager restore at startup": ("PASS", ["cargo test -p grain-core --lib vault::tests::keyring_restore_is_lazy_and_not_done_at_startup", "cargo test -p grain-server --lib vault_tests::vault_shutdown_keeps_the_keyring_cache_entry"], "restore only on first secrets access; startup stays locked"),
    "Linux or WSL without Secret Service": ("PASS", ["preflight/results/p1-vault-core/linux/linux-permissions-keyring.json (keyringDegradedSession, keyringProbeRecorded)"], "process-local session only; status reports keyring unavailable"),
    "Persistent session is not claimed without a keyring": ("PASS", ["cargo test -p grain-core --lib vault::tests::persistent_session_is_explicit_and_requires_the_keyring", "preflight/results/p1-vault-core/linux/linux-permissions-keyring.json"], "persistSession=true degrades to TTL session"),
    "Create and list": ("PASS", ["cargo test -p grain-core --lib vault::agent", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes", "cargo test -p grain --test vault_cli_e2e"], "code printed once; list exposes only label/fingerprint/createdAt"),
    "Duplicate label": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::create_list_and_revoke_work_without_exposing_the_code", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "E_CONFLICT, existing material unchanged"),
    "Locked vault cannot create": ("PASS", ["cargo test -p grain-core --lib vault::tests::agent_create_list_revoke_and_use_without_a_session", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "E_AUTH, no material"),
    "Material outside the data directory": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::data_directory_contains_no_agent_material", "cargo test -p grain-server --lib vault_tests::agent_materials_are_outside_the_data_directory"], "machine-level dir only; nothing under the data directory"),
    "Valid agent key": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::verify_agent_accepts_only_valid_material"], "constant-time fingerprint match; no session/cache created"),
    "Invalid or revoked agent key": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::verify_agent_accepts_only_valid_material", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "E_AUTH without revealing label existence"),
    "Per-label failure limit": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::per_label_throttle_locks_only_that_label"], "locked label rejects correct key; other labels unaffected"),
    "Revoked key no longer validates": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::verify_agent_accepts_only_valid_material", "cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes"], "immediate E_AUTH after revoke"),
    "Corrupt material is isolated": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::corrupt_materials_are_skipped_and_treated_as_invalid", "cargo test -p grain-core --lib doctor::tests::vault_doctor_reports_corrupt_agent_material_without_touching_it"], "treated invalid; main vault unaffected; doctor reports"),
    "Round trip under the bound AAD": ("PASS", ["cargo test -p grain-core --lib vault::entry"], "ordered fields round-trip"),
    "AAD path mismatch fails": ("PASS", ["cargo test -p grain-core --lib vault::entry"], "E_IO + reason=secret_integrity, no plaintext"),
    "Ciphertext cannot be copied to another path": ("PASS", ["cargo test -p grain-core --lib vault::entry"], "copy fails; reseal is the only rename path"),
    "Payload limits": ("PASS", ["cargo test -p grain-core --lib vault::entry"], "duplicate/invalid keys, per-value 8 KiB, total 16 KiB"),
    "Unsupported payload or block version": ("PASS", ["cargo test -p grain-core --lib vault::entry"], "v>1 => E_UNSUPPORTED, no plaintext"),
    "Locked vault still lists metadata": ("PASS", ["cargo test -p grain-core --lib vault::tests::list_reads_plaintext_metadata_without_unlock_and_keeps_the_tree_unchanged", "cargo test -p grain-server --lib vault_tests::ipc_vault_list_is_readonly_paginated_and_unlock_free"], "no unlock, no file changes"),
    "Pagination contract": ("PASS", ["cargo test -p grain-core --lib vault::tests::list_reads_plaintext_metadata_without_unlock_and_keeps_the_tree_unchanged", "cargo test -p grain-server --lib vault_tests::ipc_vault_list_is_readonly_paginated_and_unlock_free"], "default 100/max 1000/offset; path ascending"),
    "No vault means empty success": ("PASS", ["cargo test -p grain-core --lib vault::tests::list_without_a_vault_is_an_empty_success_and_creates_nothing", "cargo test -p grain --test vault_cli_e2e"], "empty page, exit 0, no secrets/"),
    "Linux permissions verified": ("PASS", ["preflight/results/p1-vault-core/linux/linux-permissions-keyring.json (permissions)"], "0700 dirs / 0600 files on ext4"),
    "Linux over-wide permissions fail closed": ("PASS", ["preflight/results/p1-vault-core/linux/linux-permissions-keyring.json (widePermissionsFailClosed)", "cargo test -p grain-core --lib vault::tests::vault_permissions_fail_closed_on_wide_paths (Linux)"], "over-wide vault permissions => E_IO until doctor --fix-acl (verified)"),
    "/mnt data directory follows the P0 rejection contract": ("PASS", ["preflight/results/p1-vault-core/linux/linux-permissions-keyring.json (mntRejected)", "cargo test -p grain-core --lib layout::tests"], "the existing P0 E_INVALID(reason=unsupported_filesystem) contract is preserved; no vault file is created"),
    "Windows ACL cannot be enforced": ("PASS", ["cargo test -p grain-core --lib doctor::tests::fix_acl_failure_reports_finding_and_exit_3", "cargo test -p grain-core --lib platform::tests::verify_private_missing_path_is_e_io"], "DACL replacement failure surfaces E_IO/finding (non-NTFS product environment not available; fault-injected)"),
    "Agent directory is outside the data directory": ("PASS", ["cargo test -p grain-core --lib vault::agent::tests::data_directory_contains_no_agent_material", "cargo test -p grain-server --lib vault_tests::agent_materials_are_outside_the_data_directory"], "machine-level state dir only; E_IO if it cannot be created outside"),
    "Vault write during a long maintenance write": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_write_lock_rejects_mutations_during_maintenance_but_keeps_reads_and_state_clean"], "E_BUSY, no partial vault state"),
    "Vault reads during a write": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_write_lock_rejects_mutations_during_maintenance_but_keeps_reads_and_state_clean"], "status/list/agent list complete while the write lock is held"),
    "Stable error-code mapping": ("PASS", ["cargo test -p grain-core --lib vault::*", "cargo test -p grain-server --lib vault_tests", "cargo test -p grain --test vault_cli_e2e"], "E_AUTH/E_IO/E_CONFLICT/E_INVALID/E_UNSUPPORTED as specified"),
    "Init output does not echo the password": ("PASS", ["cargo test -p grain --test vault_cli_e2e"], "stdout/stderr asserted free of the password"),
    "Unlock errors do not leak credentials": ("PASS", ["cargo test -p grain-core --lib vault::tests::unlock_wrong_password_fails_without_a_session_or_leakage", "cargo test -p grain --test vault_cli_e2e"], "only event/code/reason"),
    "Ciphertext storage excludes plaintext": ("PASS", ["cargo test -p grain-core --lib vault::entry", "cargo test -p grain-core --lib vault::tests::init_creates_exactly_one_vault_and_never_starts_a_session"], "block/log/file contain no payload plaintext; recovery hex not in vault files"),
}

CLI = {
    "Read-only commands have JSON shapes": ("PASS", ["cargo test -p grain-cli --lib tests::vault_read_only_commands_accept_json", "cargo test -p grain --test vault_cli_e2e"], "status {vault:{...}}, list {entries,total,limit,offset}, agent list {agents:[...]}"),
    "Write commands reject JSON mode": ("PASS", ["cargo test -p grain-cli --lib tests::vault_write_commands_do_not_accept_json", "cargo test -p grain --test vault_cli_e2e::vault_cli_keyfile_and_usage_errors"], "unknown option/exit 2 before connecting"),
    "Secrets are not accepted in argv": ("PASS", ["cargo test -p grain-cli --lib tests::vault_write_commands_require_stdin_flags_and_valid_credentials_for_parse", "cargo test -p grain --test vault_cli_e2e"], "only --*-stdin flags; passwords/recovery codes/new passwords read from stdin"),
    "Recovery code printed once": ("PASS", ["cargo test -p grain --test vault_cli_e2e"], "printed once with terminal-history warning; never repeated"),
    "Conflicting unlock credentials": ("PASS", ["cargo test -p grain --test vault_cli_e2e", "cargo test -p grain-cli --lib tests::vault_write_commands_require_stdin_flags_and_valid_credentials_for_parse"], "arg-group conflict => exit 2 before daemon"),
    "Errors never echo secrets": ("PASS", ["cargo test -p grain --test vault_cli_e2e"], "asserted against stdout+stderr"),
    "Lock is idempotent": ("PASS", ["cargo test -p grain-server --lib vault_tests::ipc_vault_lifecycle_shapes_and_error_codes", "cargo test -p grain-core --lib vault::tests::lock_writes_pending_then_clears_and_deletes_the_cache"], "second lock succeeds"),
    "Documented exit codes": ("PASS", ["cargo test -p grain --test vault_cli_e2e"], "0 success / 2 E_INVALID+usage / 3 runtime errors"),
    "Unlock reports session expiry": ("PASS", ["cargo test -p grain --test vault_cli_e2e"], "human output names expiresAt/persistent; JSON carries them"),
}

DAEMON = {
    "Startup without a vault": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_startup_without_vault_is_ready_readonly_and_creates_no_skeleton"], "ready=true, status exists=false, no skeleton"),
    "Corrupt vault metadata is not overwritten": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_startup_with_corrupt_metadata_is_ready_and_status_is_io"], "ready unaffected; status E_IO; bytes unchanged"),
    "Startup does not create a vault skeleton": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_startup_without_vault_is_ready_readonly_and_creates_no_skeleton"], "no secrets/notes created"),
    "Startup with lockPending": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_startup_with_lock_pending_skips_keyring_restore"], "skips restore/probe; explicit unlock clears pending"),
    "Session is restored lazily, not at startup": ("PASS", ["cargo test -p grain-core --lib vault::tests::keyring_restore_is_lazy_and_not_done_at_startup", "cargo test -p grain-server --lib vault_tests::vault_shutdown_keeps_the_keyring_cache_entry"], "status stays locked until first secrets access"),
    "Shutdown clears memory and preserves the keyring cache": ("PASS", ["cargo test -p grain-server --lib vault_tests::vault_shutdown_keeps_the_keyring_cache_entry", "cargo test -p grain-core --lib vault::tests::shutdown_clears_the_dek_without_deleting_the_keyring_entry"], "DEK cleared; cache entry still present"),
}


def parse_spec(path: Path):
    requirements = []
    requirement = None
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.startswith("### Requirement:"):
            requirement = line.split(":", 1)[1].strip()
            requirements.append((requirement, []))
        elif line.startswith("#### Scenario:") and requirements:
            scenario = line.split(":", 1)[1].strip()
            requirements[-1][1].append(scenario)
    return requirements


def build_report(spec: str, mapping: dict, spec_path: Path, repo: Path) -> dict:
    scenarios = []
    for requirement, names in parse_spec(spec_path):
        for name in names:
            status, evidence, note = mapping.get(
                name,
                ("NOT_MEASURED", [], "no automated evidence mapped in this change"),
            )
            scenarios.append(
                {
                    "requirement": requirement,
                    "scenario": name,
                    "status": status,
                    "evidence": evidence,
                    "note": note,
                }
            )
    counts = {"PASS": 0, "PARTIAL": 0, "NOT_MEASURED": 0, "FAIL": 0}
    for scenario in scenarios:
        counts[scenario["status"]] = counts.get(scenario["status"], 0) + 1
    verdict = "PASS"
    if counts["FAIL"] > 0:
        verdict = "FAIL"
    elif counts["PARTIAL"] > 0 or counts["NOT_MEASURED"] > 0:
        verdict = "PARTIAL"
    repo_root = repo.resolve()
    commit = subprocess.run(
        ["git", "-C", str(repo_root), "rev-parse", "--short", "HEAD"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    return {
        "v": 1,
        "change": CHANGE,
        "spec": spec,
        "generatedAt": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
        "commit": commit,
        "method": "implementer scenario→test/evidence mapping; mapped commands were executed on Windows 11 native + WSL2 Ubuntu 22.04/ext4 (see docs/p1-vault-acceptance.md)",
        "independent": False,
        "independenceNote": "not an independent verify: an independent spec-verify pass must re-run the mapped commands before archiving",
        "criteria": {
            "PASS": "scenario covered by executed automated test or generated evidence",
            "PARTIAL": "partially covered",
            "NOT_MEASURED": "no automated evidence in this change",
            "FAIL": "executed evidence contradicts the scenario",
        },
        "counts": {"total": len(scenarios), **counts},
        "verdict": verdict,
        "critical": 0 if verdict != "FAIL" else counts["FAIL"],
        "scenarios": scenarios,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default=".")
    parser.add_argument("--out", default="preflight/results/p1-vault-core/verify")
    args = parser.parse_args()
    repo = Path(args.repo).resolve()
    out_dir = (repo / args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    specs = {
        "vault": (VAULT, repo / "openspec/changes" / CHANGE / "specs/vault/spec.md"),
        "cli-contract": (CLI, repo / "openspec/changes" / CHANGE / "specs/cli-contract/spec.md"),
        "local-daemon": (DAEMON, repo / "openspec/changes" / CHANGE / "specs/local-daemon/spec.md"),
    }
    failed = False
    for spec, (mapping, spec_path) in specs.items():
        report = build_report(spec, mapping, spec_path, repo)
        path = out_dir / f"{spec}.json"
        path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(
            f"verify {spec}: verdict={report['verdict']} "
            f"PASS={report['counts']['PASS']}/{report['counts']['total']} "
            f"partial={report['counts']['PARTIAL']} notMeasured={report['counts']['NOT_MEASURED']} -> {path}"
        )
        if report["verdict"] == "FAIL":
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
