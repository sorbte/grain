# Spec Delta

## ADDED Requirements

### Requirement: Watcher pauses drift classification during a sync window
While a persisted `syncWindow` exists in `sync-state.json`, the watcher MUST NOT classify events under the window's paths (or anywhere in `notes/`/`secrets/` while the window covers the whole work tree) as external drift, MUST NOT create drift evidence, and MUST NOT restore previous bytes. Events observed during the window SHALL be dropped or quarantined and, after the window is cleared, the watcher SHALL reconcile the affected paths against the authority so that a pulled, deleted or renamed file converges without a false drift record.

#### Scenario: Pull rewriting a note creates no drift evidence
- **WHEN** a pull rewrites `notes/grain/a.md` during a persisted window
- **THEN** no drift entry is written for that path, and after the window clears the authority/index match the pulled bytes

#### Scenario: Pull deleting a note creates no drift record
- **WHEN** a pull deletes `notes/grain/b.md` during a persisted window
- **THEN** no drift entry is written and the authority/Tantivy/`notes_scan` rows are removed by the sync-window convergence, not by a drift restore

#### Scenario: Watcher behaves normally after the window clears
- **WHEN** an external editor modifies a note after the sync window has been cleared
- **THEN** the change is detected as drift and the documented evidence/restore flow runs as before
