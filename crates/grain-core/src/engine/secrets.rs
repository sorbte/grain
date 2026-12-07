//! Secrets storage path: `secret_list/get/set/delete/resolve`
//! (`p1-secrets-agent` tasks 3.1–3.8, `docs/architecture.md` §5.3/§5.5/§5.7/
//! §6.1/§6.2/§6.6/§6.13/§7.2/§7.4, design D2–D11).
//!
//! Entries are ordinary authoritative files: `files(path, domain="secrets",
//! sha256, ...)` + the content-addressed object holding the `secrets/<slug>.md`
//! shell bytes. The write/overwrite/delete paths reuse the shared single-writer
//! intent/authority/trash machinery and deliberately **skip the index**
//! (`§5.6`: secrets never enter Tantivy or `notes_scan`; recovery's index repair
//! is a no-op for `secrets/` paths).
//!
//! Read ordering (§5.5/D3): authority row → object bytes → verify sha256 →
//! parse shell → decrypt with the landed vault facade → validate payload v1.
//! The working-tree `secrets/*.md` file is never a read source; an externally
//! modified file is ignored and a missing/mismatched object is
//! `E_IO`/`object_integrity` with no fallback.
//!
//! Every path that would return plaintext (`secret_get`, `secret_resolve`)
//! appends the fail-closed audit record *before* the response is built; an
//! append failure surfaces as `E_IO` and the plaintext is dropped. `secret_list`
//! unlocks nothing and audits nothing; `secret_set`/`secret_delete` do not write
//! read-audit rows.

use crate::audit::{AuditChannel, AuditOp, AuditResult};
use crate::authority::{
    intent_kind, intent_state, new_id, trash_reason, written_by, FileRecord, TrashRecord,
};
use crate::constants::{LIST_LIMIT_DEFAULT, LIST_LIMIT_MAX};
use crate::error::{ErrorContext, GrainError, Result};
use crate::layout::{now_rfc3339, today_utc};
use crate::objects::sha256_hex;
use crate::secrets::contracts::map_vault_error;
use crate::secrets::payload::{is_valid_field_key, validate_payload};
use crate::secrets::refs::parse_refs;
use crate::secrets::service::{
    SecretDeleteOutcome, SecretEntry, SecretGetResult, SecretResolveOutcome, SecretResolved,
    SecretSetOutcome, SecretUnresolved, RESOLVE_REASON_FIELD_NOT_FOUND, RESOLVE_REASON_NOT_FOUND,
    RESOLVE_REASON_SECRET_INTEGRITY, RESOLVE_REASON_VAULT_LOCKED, SECRET_ACTION_DELETED,
};
use crate::secrets::shell::SecretShell;
use crate::secrets::slug::{path_for_title, resolve_secret_path, title_key, ExistingSecret};
use crate::types::Domain;
use crate::vault::crypto::{SecretField, SecretPayload};
use crate::vault::{Credential, VaultEntryMeta, VaultList};

use super::Engine;

/// Authority/object prefix of secret entry files (`§5.4`).
const SECRETS_PREFIX: &str = "secrets/";
/// Path used only to resolve the human-session DEK during the credential
/// pre-check; it is never written. `seal_entry` validates the path and performs
/// one tiny AEAD seal whose output is dropped.
const CREDENTIAL_PROBE_PATH: &str = "secrets/probe.md";

/// One entry found by the authoritative title scan.
struct FoundSecret {
    record: FileRecord,
    shell: SecretShell,
}

/// Result of parsing one scanned entry shell.
enum ScannedShell {
    Healthy(SecretShell),
    Damaged,
}

impl Engine {
    // -----------------------------------------------------------------------
    // secret_list (task 3.2)
    // -----------------------------------------------------------------------

    /// `secret_list`: plaintext metadata only, no unlock, no decryption, no
    /// read audit (`§5.3`/§7.2).
    ///
    /// Metadata is read from the *authoritative object* of each page row (D4):
    /// a missing/mismatched object is `E_IO`/`object_integrity` and never
    /// silently skipped. `limit` defaults to 100 (max 1000); an offset past the
    /// end returns an empty page.
    pub fn secret_list(&self, limit: Option<usize>, offset: Option<usize>) -> Result<VaultList> {
        if let Some(limit) = limit {
            if limit == 0 || limit > LIST_LIMIT_MAX {
                return Err(GrainError::invalid_field(
                    "limit",
                    format!("secret list 的 limit 必须在 1..={LIST_LIMIT_MAX} 之间，实际 {limit}"),
                ));
            }
        }
        let limit = limit.unwrap_or(LIST_LIMIT_DEFAULT);
        let offset = offset.unwrap_or(0);
        let records = self.secret_records()?;
        let total = records.len();
        let mut entries: Vec<VaultEntryMeta> = Vec::new();
        for record in records.into_iter().skip(offset).take(limit) {
            let shell = self.read_secret_shell(&record)?;
            let (title, created, updated) = shell.metadata();
            entries.push(VaultEntryMeta {
                path: record.path.clone(),
                title: title.to_string(),
                created: created.to_string(),
                updated: updated.to_string(),
            });
        }
        Ok(VaultList {
            entries,
            total,
            limit,
            offset,
        })
    }

    // -----------------------------------------------------------------------
    // secret_get (task 3.3 + audit task 3.7)
    // -----------------------------------------------------------------------

    /// `secret_get`: authoritative read + decrypt + payload validation.
    ///
    /// Ordering per design D11: parameter/field validation → path/title
    /// normalization → credential → data access. The credential is checked
    /// before the title scan so a locked vault with an unknown title returns
    /// `E_AUTH` (it must not reveal whether the title exists).
    ///
    /// The audit append happens after decryption but before the result is
    /// built: a failed append returns `E_IO` and the plaintext is dropped.
    pub fn secret_get(
        &self,
        credential: &Credential,
        channel: AuditChannel,
        title: &str,
        field: Option<&str>,
    ) -> Result<SecretGetResult> {
        if let Some(field) = field {
            if !is_valid_field_key(field) {
                return Err(GrainError::invalid_field(
                    "field",
                    "field 必须匹配 ^[a-z][a-z0-9_-]{0,63}$",
                ));
            }
        }
        path_for_title(title)?;
        self.ensure_secret_credential(credential)?;
        let found = self.require_secret(title)?;
        let payload = self.open_secret_payload(credential, &found.record, &found.shell)?;
        // Field selection is plaintext shaping; a missing field returns
        // E_NOT_FOUND and no audit row (no plaintext is returned).
        let fields = match field {
            Some(field) => {
                let selected = payload
                    .fields
                    .iter()
                    .find(|candidate| candidate.key == field)
                    .cloned()
                    .ok_or_else(|| {
                        GrainError::not_found(format!("密码条目不存在该字段：{field}"))
                            .with_context(ErrorContext {
                                field: Some(field.to_string()),
                                ..Default::default()
                            })
                    })?;
                vec![selected]
            }
            None => payload.fields,
        };
        // Fail-closed audit BEFORE any plaintext leaves the engine (§5.7/D6).
        self.append_read_audit(channel, &found.record.path, AuditOp::Read, AuditResult::Ok)?;
        let (title, created, updated) = found.shell.metadata();
        Ok(SecretGetResult {
            entry: SecretEntry {
                path: found.record.path,
                title: title.to_string(),
                created: created.to_string(),
                updated: updated.to_string(),
                fields,
            },
        })
    }

    // -----------------------------------------------------------------------
    // secret_set (task 3.4)
    // -----------------------------------------------------------------------

    /// `secret_set`: validate → locate title → seal → shell bytes → intent →
    /// atomic file + object + authority commit → clear intent. No index step.
    ///
    /// An overwrite registers the previous authoritative version in the trash
    /// (`reason=overwrite`, §6.2) before the new bytes land; the `created` date
    /// of a replaced entry is preserved.
    pub fn secret_set(
        &self,
        credential: &Credential,
        title: &str,
        fields: Vec<SecretField>,
    ) -> Result<SecretSetOutcome> {
        // ① payload validation strictly before any side effect (§5.3/D11).
        let payload = SecretPayload::new(fields);
        validate_payload(&payload)?;
        // A malformed title is E_INVALID before the vault/title scan.
        let normalized_title = crate::notes::normalize_title(title)?;
        path_for_title(&normalized_title)?;
        // Credential before data access (D11): locked/missing vault is E_AUTH
        // even when the title would have existed.
        self.ensure_secret_credential(credential)?;

        // ② locate an existing entry with the same title / resolve a free path.
        // A damaged existing entry is an integrity failure: the scan cannot
        // prove the title is absent (design D4 honesty).
        let scanned = self.scan_secret_shells()?;
        let existing: Vec<ExistingSecret> = scanned
            .iter()
            .map(|found| ExistingSecret::new(found.shell.title.clone(), found.record.path.clone()))
            .collect();
        let resolved = resolve_secret_path(&normalized_title, &existing)?;
        let old = scanned
            .into_iter()
            .find(|found| found.record.path == resolved.path);
        if old.is_none() && self.disk_target_taken(&resolved.path) {
            return Err(GrainError::conflict(format!(
                "密码条目目标路径已被未登记的文件占用：{}；请先运行 grain doctor check 或 index rebuild",
                resolved.path
            )));
        }

        // ③ seal with a fresh nonce under the AAD of the resolved path.
        let (created, updated) = match &old {
            Some(found) => (found.shell.created.clone(), today_utc()),
            None => {
                let today = today_utc();
                (today.clone(), today)
            }
        };
        let block = self
            .vault
            .seal_entry(credential, &resolved.path, &payload)
            .map_err(map_vault_error)?;
        let shell = SecretShell::new(normalized_title, created, updated, block)?;
        let bytes = shell.render()?;
        let sha256 = sha256_hex(&bytes);

        // ④ §10.2 free-space pre-check (before intent/trash/file/authority).
        self.ensure_write_space()?;
        // ④ intent(prepared).
        let old_record = old.as_ref().map(|found| found.record.clone());
        let intent = self.insert_write_intent(
            intent_kind::WRITE,
            &resolved.path,
            None,
            Some(&sha256),
            old_record.as_ref().map(|record| record.sha256.as_str()),
        )?;
        // ⑤ an overwrite keeps the old version recoverable (§6.2).
        let (trash_id, trash_inserted) = match &old_record {
            Some(old_record) => match self.register_overwrite_trash(old_record) {
                Ok(result) => result,
                Err(error) => {
                    self.fail_intent(&intent.id, "trash_register");
                    return Err(error);
                }
            },
            None => (None, false),
        };

        // ⑥ atomic file write -> file_written.
        if let Err(error) = self.write_note_file(&resolved.path, &bytes) {
            let (error, cleanup_allowed) = self.abort_file_write(
                &intent.id,
                || match &old_record {
                    Some(old) => self.rollback_file(&resolved.path, Some(&old.sha256)),
                    None => self.remove_file(&resolved.path),
                },
                error,
            );
            if cleanup_allowed {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(error);
        }
        crate::vault::maybe_crash("secrets.set.after_file_write");
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = match &old_record {
                Some(old) => self.rollback_file(&resolved.path, Some(&old.sha256)),
                None => self.remove_file(&resolved.path),
            };
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }

        // ⑦ object + authority commit (secrets domain, written_by=ai).
        if let Err(error) = self.objects.put(&bytes) {
            let rollback = match &old_record {
                Some(old) => self.rollback_file(&resolved.path, Some(&old.sha256)),
                None => self.remove_file(&resolved.path),
            };
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "object_write", error));
        }
        let record = FileRecord {
            path: resolved.path.clone(),
            domain: Domain::Secrets,
            sha256: sha256.clone(),
            size: bytes.len() as u64,
            written_by: written_by::AI.to_string(),
            written_at: now_rfc3339(),
        };
        if let Err(error) = self.authority.commit_write(
            std::slice::from_ref(&record),
            &[],
            &intent.id,
            intent_state::AUTHORITY_COMMITTED,
        ) {
            let rollback = match &old_record {
                Some(old) => self.rollback_file(&resolved.path, Some(&old.sha256)),
                None => self.remove_file(&resolved.path),
            };
            if rollback.is_ok() {
                self.cleanup_trash(trash_inserted, trash_id.as_deref());
            }
            return Err(self.abort_after_file_change(
                &intent.id,
                rollback,
                "authority_commit",
                error,
            ));
        }
        crate::vault::maybe_crash("secrets.set.after_authority_commit");

        // ⑧ secrets never enter the index; nothing to sync (task 3.1/3.8).
        self.clear_intent(&intent.id);
        Ok(SecretSetOutcome {
            path: resolved.path,
            action: resolved.action.as_wire().to_string(),
        })
    }

    // -----------------------------------------------------------------------
    // secret_delete (task 3.5)
    // -----------------------------------------------------------------------

    /// `secret_delete`: require decryption capability, register the entry in
    /// the trash, then delete file + authority row; no index step and no read
    /// audit (`§5.3`/D5).
    pub fn secret_delete(
        &self,
        credential: &Credential,
        title: &str,
    ) -> Result<SecretDeleteOutcome> {
        path_for_title(title)?;
        self.ensure_secret_credential(credential)?;
        let found = self.require_secret(title)?;
        // Prove decryption capability (§5.3 "需可解密"); the plaintext is
        // immediately dropped and never audited or returned.
        let _decrypted = self.open_secret_payload(credential, &found.record, &found.shell)?;

        let record = found.record;
        let intent = self.insert_write_intent(
            intent_kind::DELETE,
            &record.path,
            None,
            None,
            Some(&record.sha256),
        )?;
        let trash_record = TrashRecord {
            id: new_id(),
            path: record.path.clone(),
            domain: Domain::Secrets,
            sha256: record.sha256.clone(),
            size: record.size,
            deleted_at: now_rfc3339(),
            written_by: Some(written_by::AI.to_string()),
            reason: Some(trash_reason::USER_DELETE.to_string()),
        };
        let inserted = match self.authority.register_trash(&trash_record) {
            Ok(inserted) => inserted,
            Err(error) => {
                self.fail_intent(&intent.id, "trash_register");
                return Err(error);
            }
        };
        let trash_id = if inserted {
            trash_record.id.clone()
        } else {
            self.authority
                .find_trash_by_path_sha(&record.path, &record.sha256)?
                .map(|entry| entry.id)
                .unwrap_or_else(|| trash_record.id.clone())
        };

        if let Err(error) = self.remove_file(&record.path) {
            if inserted {
                let _ = self.authority.delete_trash(&trash_id);
            }
            self.fail_intent(&intent.id, "file_remove");
            return Err(error);
        }
        crate::vault::maybe_crash("secrets.delete.after_file_remove");
        if let Err(error) =
            self.authority
                .update_intent_state(&intent.id, intent_state::FILE_WRITTEN, None)
        {
            let rollback = self
                .objects
                .get(&record.sha256)
                .and_then(|bytes| self.write_note_file(&record.path, &bytes));
            if rollback.is_ok() && inserted {
                let _ = self.authority.delete_trash(&trash_id);
            }
            return Err(self.abort_after_file_change(&intent.id, rollback, "intent_state", error));
        }
        // Single transaction: drop the files row + mark authority_committed.
        self.authority
            .trash_and_remove_file(&trash_record, &intent.id)?;
        crate::vault::maybe_crash("secrets.delete.after_authority_commit");
        // No index cleanup for secrets.
        self.clear_intent(&intent.id);
        Ok(SecretDeleteOutcome {
            path: record.path,
            action: SECRET_ACTION_DELETED.to_string(),
            trash_id,
        })
    }

    // -----------------------------------------------------------------------
    // secret_resolve (task 3.6 + audit task 3.7)
    // -----------------------------------------------------------------------

    /// `secret_resolve`: partial success over 1–50 refs with per-resolved-ref
    /// audit rows, all of which must be written before the response is built.
    pub fn secret_resolve(
        &self,
        credential: &Credential,
        channel: AuditChannel,
        refs: &[String],
    ) -> Result<SecretResolveOutcome> {
        // Count/syntax validation happens before the credential check and any
        // data access (D10/D11).
        let parsed = parse_refs(refs)?;
        self.ensure_secret_credential(credential)?;
        let scanned = self.scan_secret_shells_lenient()?;
        let mut healthy: Vec<FoundSecret> = Vec::new();
        let mut damaged_paths: Vec<String> = Vec::new();
        for (record, shell) in scanned {
            match shell {
                ScannedShell::Healthy(shell) => healthy.push(FoundSecret { record, shell }),
                ScannedShell::Damaged => damaged_paths.push(record.path),
            }
        }

        let mut outcome = SecretResolveOutcome::default();
        let mut audit_paths: Vec<String> = Vec::new();
        let mut any_resolved = false;
        for reference in &parsed {
            let Some(found) = self.match_secret(&healthy, &reference.title)? else {
                // A damaged entry whose deterministic path matches this title
                // could be the requested entry; never claim `not_found` then
                // (§5.5 honesty). An unrelated damaged entry does not hide an
                // independent missing title (partial success, §7.2).
                let reason = if self.damaged_path_shadows(&reference.title, &damaged_paths)? {
                    RESOLVE_REASON_SECRET_INTEGRITY
                } else {
                    RESOLVE_REASON_NOT_FOUND
                };
                outcome.unresolved.push(SecretUnresolved {
                    reference: reference.as_text(),
                    reason: reason.to_string(),
                });
                continue;
            };
            match self.open_secret_payload(credential, &found.record, &found.shell) {
                Ok(payload) => {
                    let fields = match &reference.field {
                        Some(field) => match payload
                            .fields
                            .iter()
                            .find(|candidate| candidate.key == *field)
                            .cloned()
                        {
                            Some(selected) => vec![selected],
                            None => {
                                outcome.unresolved.push(SecretUnresolved {
                                    reference: reference.as_text(),
                                    reason: RESOLVE_REASON_FIELD_NOT_FOUND.to_string(),
                                });
                                continue;
                            }
                        },
                        None => payload.fields,
                    };
                    audit_paths.push(found.record.path.clone());
                    any_resolved = true;
                    outcome.resolved.push(SecretResolved {
                        reference: reference.as_text(),
                        title: found.shell.title.clone(),
                        field: reference.field.clone(),
                        fields,
                    });
                }
                Err(error) => {
                    let classified =
                        crate::secrets::contracts::VaultAccessError::from_error(&error);
                    match classified {
                        crate::secrets::contracts::VaultAccessError::AuthDenied
                        | crate::secrets::contracts::VaultAccessError::Locked
                        | crate::secrets::contracts::VaultAccessError::MissingVault
                        | crate::secrets::contracts::VaultAccessError::RateLimited { .. } => {
                            if !any_resolved {
                                // Normal locked/invalid-credential state: the
                                // whole call is E_AUTH (tool-layer contract).
                                return Err(map_vault_error(error));
                            }
                            outcome.unresolved.push(SecretUnresolved {
                                reference: reference.as_text(),
                                reason: RESOLVE_REASON_VAULT_LOCKED.to_string(),
                            });
                        }
                        crate::secrets::contracts::VaultAccessError::Integrity => {
                            outcome.unresolved.push(SecretUnresolved {
                                reference: reference.as_text(),
                                reason: RESOLVE_REASON_SECRET_INTEGRITY.to_string(),
                            });
                        }
                        // Global IO/version failures are not a per-ref outcome.
                        tel => return Err(tel.to_error()),
                    }
                }
            }
        }
        // Fail-closed: every resolved ref gets its own audit row before the
        // caller may see any plaintext (D6). A failed append drops everything.
        for path in &audit_paths {
            self.append_read_audit(channel.clone(), path, AuditOp::Resolve, AuditResult::Ok)?;
        }
        Ok(outcome)
    }

    // -----------------------------------------------------------------------
    // Shared read helpers
    // -----------------------------------------------------------------------

    /// All existing `domain=secrets` authority rows in `path` order.
    fn secret_records(&self) -> Result<Vec<FileRecord>> {
        let mut records: Vec<FileRecord> = self
            .authority
            .files_under(SECRETS_PREFIX)?
            .into_iter()
            .filter(|record| record.domain == Domain::Secrets)
            .collect();
        records.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(records)
    }

    /// Read + strictly parse the authoritative shell of one entry.
    fn read_secret_shell(&self, record: &FileRecord) -> Result<SecretShell> {
        let bytes = self.read_object(&record.sha256)?;
        SecretShell::parse(&bytes)
    }

    /// Strict title scan used by `secret_set` (all entries must be readable).
    fn scan_secret_shells(&self) -> Result<Vec<FoundSecret>> {
        let mut found = Vec::new();
        for record in self.secret_records()? {
            let shell = self.read_secret_shell(&record)?;
            found.push(FoundSecret { record, shell });
        }
        Ok(found)
    }

    /// Lenient scan used by `secret_resolve`: healthy entries are decrypted,
    /// damaged entries only make an otherwise-missing title honest.
    fn scan_secret_shells_lenient(&self) -> Result<Vec<(FileRecord, ScannedShell)>> {
        let mut scanned = Vec::new();
        for record in self.secret_records()? {
            let shell = match self.read_secret_shell(&record) {
                Ok(shell) => ScannedShell::Healthy(shell),
                Err(_) => ScannedShell::Damaged,
            };
            scanned.push((record, shell));
        }
        Ok(scanned)
    }

    /// Case/NFC title identity match over already-scanned entries.
    fn match_secret<'a>(
        &self,
        entries: &'a [FoundSecret],
        title: &str,
    ) -> Result<Option<&'a FoundSecret>> {
        let key = title_key(title)?;
        for found in entries {
            if title_key(&found.shell.title)? == key {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Title → (authority row, shell); `E_NOT_FOUND` when absent.
    ///
    /// A damaged entry makes an absent title `E_IO` instead of `E_NOT_FOUND`
    /// (the scan cannot prove the title does not exist, design D4).
    fn require_secret(&self, title: &str) -> Result<FoundSecret> {
        let key = title_key(title)?;
        let mut damaged_paths: Vec<String> = Vec::new();
        let mut first_damage: Option<GrainError> = None;
        for record in self.secret_records()? {
            match self.read_secret_shell(&record) {
                Ok(shell) => {
                    if title_key(&shell.title)? == key {
                        return Ok(FoundSecret { record, shell });
                    }
                }
                Err(error) => {
                    damaged_paths.push(record.path);
                    if first_damage.is_none() {
                        first_damage = Some(error);
                    }
                }
            }
        }
        if self.damaged_path_shadows(title, &damaged_paths)? {
            if let Some(error) = first_damage {
                return Err(error);
            }
        }
        Err(GrainError::not_found(format!("密码条目不存在：{title}")))
    }

    /// True when a damaged entry's deterministic path collides with `title`'s
    /// path (NFC + casefold), i.e. the title cannot be proven absent.
    fn damaged_path_shadows(&self, title: &str, damaged_paths: &[String]) -> Result<bool> {
        let base = path_for_title(title)?;
        let key = crate::notes::collision_key(&base);
        Ok(damaged_paths
            .iter()
            .any(|path| crate::notes::collision_key(path) == key))
    }

    /// Decrypt an already-read authoritative block and validate payload v1
    /// (D3 steps 4–5). Never returns partial plaintext.
    fn open_secret_payload(
        &self,
        credential: &Credential,
        record: &FileRecord,
        shell: &SecretShell,
    ) -> Result<SecretPayload> {
        let payload = self
            .vault
            .open_entry_block(credential, &record.path, &shell.block)
            .map_err(map_vault_error)?;
        validate_payload(&payload)?;
        Ok(payload)
    }

    /// Resolve the credential without any data access (design D11).
    ///
    /// Agent keys are verified through the vault material + per-label throttle;
    /// a human session is resolved by performing one tiny seal whose output is
    /// discarded (this triggers the documented lazy keyring restore, so a
    /// cached persistent session is still accepted while a locked vault is not).
    fn ensure_secret_credential(&self, credential: &Credential) -> Result<()> {
        match credential {
            Credential::AgentKey(key) => self
                .vault
                .agent_verify(key)
                .map(|_identity| ())
                .map_err(map_vault_error),
            Credential::HumanSession => {
                let probe = SecretPayload::new(vec![SecretField::new("probe", "")]);
                self.vault
                    .seal_entry(credential, CREDENTIAL_PROBE_PATH, &probe)
                    .map(|_block| ())
                    .map_err(map_vault_error)
            }
        }
    }
}

// `SecretRef` is only used in the resolve signature docs above; keep the import
// meaningful for the public ref-parsing contract.

#[cfg(test)]
mod tests;
