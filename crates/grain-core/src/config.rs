//! `settings.json`: the only configuration source (`docs/architecture.md` §5.13,
//! appendix A). The file stores only explicitly set keys; effective values merge
//! with the documented defaults. Unknown keys are preserved and written back;
//! known keys with illegal values return `E_INVALID` naming the field path.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::error::{ErrorCode, GrainError, Result};
use crate::platform;
use crate::types::SettingsDocument;

/// One known setting: validation kind and default value.
pub struct SettingDef {
    pub kind: SettingKind,
    pub default: Value,
}

#[derive(Debug, Clone, Copy)]
pub enum SettingKind {
    Bool,
    Int(i64, i64),
    /// Floating point in the inclusive `[min, max]` range.
    Float(f64, f64),
    /// One of a fixed set of string values.
    Enum(&'static [&'static str]),
}

pub const SYNC_BACKENDS: &[&str] = &["none", "git"];
pub const IPC_MODES: &[&str] = &["auto", "socket", "http"];
pub const SUBSTRING_FALLBACK_MODES: &[&str] = &["auto", "always", "never"];

/// All known setting keys, sorted for deterministic output.
pub const SETTING_KEYS: [&str; 46] = [
    "audit.keepFiles",
    "audit.maxBytes",
    "backup.maxBytes",
    "backup.maxParts",
    "backup.partMaxBytes",
    "daemon.logKeepFiles",
    "daemon.logMaxBytes",
    "daemon.port",
    "daemon.startTimeoutSeconds",
    "drift.keepDays",
    "drift.maxBytes",
    "index.commitDocs",
    "index.commitIntervalMs",
    "index.maxSegments",
    "ipc.mode",
    "mcp.bodyMaxBytes",
    "review.titleSimilarity",
    "review.topicOverlap",
    "search.asciiIdentifierSplit",
    "search.maxQueryTerms",
    "search.nfkc",
    "search.substringAlwaysBudgetMs",
    "search.substringAutoMaxDocs",
    "search.substringBudgetMs",
    "search.substringFallback",
    "search.substringMinHitsRatio",
    "storage.minFreeBytes",
    "storage.objectGcDays",
    "storage.zstdObjects",
    "sync.auto",
    "sync.backend",
    "sync.intervalMinutes",
    "sync.opTimeoutSeconds",
    "sync.pullOnStart",
    "sync.quietSeconds",
    "trash.keepDays",
    "trash.maxBytes",
    "vault.agentLockSeconds",
    "vault.agentMaxFailures",
    "vault.persistSession",
    "vault.sessionTtlSeconds",
    "vault.unlockLockSeconds",
    "vault.unlockMaxAttempts",
    "watch.debounceMs",
    "watch.maxPendingPaths",
    "watch.pollFallbackSeconds",
];

const MIB: i64 = 1024 * 1024;
const GIB: i64 = 1024 * 1024 * 1024;
const TIB: i64 = 1024 * 1024 * 1024 * 1024;

/// Definition of a known key, or `None` for an unknown (preserved) key.
pub fn setting_def(key: &str) -> Option<SettingDef> {
    let (kind, default) = match key {
        "sync.backend" => (SettingKind::Enum(SYNC_BACKENDS), json!("none")),
        "sync.auto" => (SettingKind::Bool, json!(true)),
        "sync.intervalMinutes" => (SettingKind::Int(1, 10080), json!(180)),
        "sync.quietSeconds" => (SettingKind::Int(1, 3600), json!(60)),
        "sync.pullOnStart" => (SettingKind::Bool, json!(true)),
        "sync.opTimeoutSeconds" => (SettingKind::Int(1, 3600), json!(300)),
        "daemon.port" => (
            SettingKind::Int(1, 65535),
            json!(crate::constants::DEFAULT_PORT),
        ),
        "daemon.startTimeoutSeconds" => (
            SettingKind::Int(1, 600),
            json!(crate::constants::DAEMON_START_TIMEOUT_SECONDS),
        ),
        "daemon.logMaxBytes" => (SettingKind::Int(64 * 1024, GIB), json!(10 * MIB)),
        "daemon.logKeepFiles" => (SettingKind::Int(1, 20), json!(5)),
        "mcp.bodyMaxBytes" => (
            SettingKind::Int(
                crate::constants::MCP_BODY_MIN_BYTES as i64,
                crate::constants::MCP_BODY_MAX_BYTES_ALLOWED as i64,
            ),
            json!(crate::constants::MCP_BODY_MAX_BYTES as i64),
        ),
        "ipc.mode" => (SettingKind::Enum(IPC_MODES), json!("auto")),
        "audit.maxBytes" => (SettingKind::Int(MIB, GIB), json!(16 * MIB)),
        "audit.keepFiles" => (SettingKind::Int(1, 20), json!(5)),
        "trash.keepDays" => (SettingKind::Int(0, 3650), json!(30)),
        "trash.maxBytes" => (SettingKind::Int(0, 100 * GIB), json!(GIB)),
        "drift.keepDays" => (SettingKind::Int(0, 3650), json!(30)),
        "drift.maxBytes" => (SettingKind::Int(0, 100 * GIB), json!(512 * MIB)),
        "storage.minFreeBytes" => (SettingKind::Int(0, TIB), json!(256 * MIB)),
        "storage.objectGcDays" => (SettingKind::Int(0, 3650), json!(7)),
        "storage.zstdObjects" => (SettingKind::Bool, json!(false)),
        "backup.partMaxBytes" => (SettingKind::Int(MIB, 64 * GIB), json!(2 * GIB)),
        "backup.maxBytes" => (SettingKind::Int(MIB, TIB), json!(128 * GIB)),
        "backup.maxParts" => (SettingKind::Int(1, 1024), json!(64)),
        "watch.debounceMs" => (SettingKind::Int(50, 10000), json!(800)),
        "watch.maxPendingPaths" => (SettingKind::Int(100, 100_000), json!(10_000)),
        "watch.pollFallbackSeconds" => (SettingKind::Int(5, 3600), json!(30)),
        "index.commitDocs" => (SettingKind::Int(1, 100_000), json!(1000)),
        "index.commitIntervalMs" => (SettingKind::Int(10, 60_000), json!(1000)),
        "index.maxSegments" => (
            SettingKind::Int(1, 64),
            json!(crate::constants::INDEX_MAX_SEGMENTS_DEFAULT),
        ),
        "search.substringFallback" => (SettingKind::Enum(SUBSTRING_FALLBACK_MODES), json!("auto")),
        "search.substringBudgetMs" => (SettingKind::Int(10, 2000), json!(150)),
        "search.substringAlwaysBudgetMs" => (SettingKind::Int(10, 5000), json!(600)),
        "search.substringAutoMaxDocs" => (SettingKind::Int(0, 1_000_000), json!(15_000)),
        "search.substringMinHitsRatio" => (SettingKind::Float(0.0, 1.0), json!(0.5)),
        "search.nfkc" => (SettingKind::Bool, json!(true)),
        "search.asciiIdentifierSplit" => (SettingKind::Bool, json!(true)),
        "search.maxQueryTerms" => (SettingKind::Int(1, 256), json!(64)),
        "review.titleSimilarity" => (SettingKind::Float(0.0, 1.0), json!(0.85)),
        "review.topicOverlap" => (SettingKind::Float(0.0, 1.0), json!(0.5)),
        "vault.sessionTtlSeconds" => (SettingKind::Int(60, 86_400), json!(600)),
        "vault.persistSession" => (SettingKind::Bool, json!(false)),
        "vault.unlockMaxAttempts" => (SettingKind::Int(1, 20), json!(5)),
        "vault.unlockLockSeconds" => (SettingKind::Int(1, 3600), json!(60)),
        "vault.agentMaxFailures" => (SettingKind::Int(1, 100), json!(5)),
        "vault.agentLockSeconds" => (SettingKind::Int(1, 3600), json!(60)),
        _ => return None,
    };
    Some(SettingDef { kind, default })
}

/// Validate a known key's JSON value. Unknown keys are accepted as-is.
pub fn validate_value(key: &str, value: &Value) -> Result<()> {
    let Some(def) = setting_def(key) else {
        return Ok(());
    };
    match def.kind {
        SettingKind::Bool => {
            if !value.is_boolean() {
                return Err(invalid(key, "必须是布尔值"));
            }
        }
        SettingKind::Int(min, max) => {
            let Some(number) = value.as_i64() else {
                return Err(invalid(key, "必须是整数"));
            };
            if number < min || number > max {
                return Err(invalid(key, &format!("必须在 {min}..={max} 之间")));
            }
        }
        SettingKind::Float(min, max) => {
            let Some(number) = value.as_f64() else {
                return Err(invalid(key, "必须是浮点数"));
            };
            if !number.is_finite() || number < min || number > max {
                return Err(invalid(key, &format!("必须在 {min}..={max} 之间")));
            }
        }
        SettingKind::Enum(allowed) => {
            let Some(text) = value.as_str() else {
                return Err(invalid(key, "必须是字符串"));
            };
            if !allowed.contains(&text) {
                return Err(invalid(key, &format!("必须是 {} 之一", allowed.join("|"))));
            }
        }
    }
    Ok(())
}

fn invalid(field: &str, detail: &str) -> GrainError {
    GrainError::new(ErrorCode::Invalid, format!("设置项 {field} 非法：{detail}")).with_context(
        crate::error::ErrorContext {
            field: Some(field.to_string()),
            ..Default::default()
        },
    )
}

/// Parsed `settings.json` (explicit values only).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settings {
    values: BTreeMap<String, Value>,
}

impl Settings {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load from a path. Missing file means "all defaults" and is not an error;
    /// readonly commands must be able to run before the first `settings set`.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => {
                return Err(GrainError::io_reason(
                    "settings_read",
                    format!("读取设置失败: {error}"),
                ))
            }
        };
        Self::from_json(&bytes)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let document: SettingsDocument = serde_json::from_slice(bytes)
            .map_err(|error| GrainError::invalid(format!("设置文件格式非法: {error}")))?;
        if document.v != 1 {
            return Err(GrainError::unsupported(format!(
                "设置文件版本 {} 不受支持",
                document.v
            )));
        }
        for (key, value) in &document.values {
            validate_value(key, value)?;
        }
        Ok(Self {
            values: document.values,
        })
    }

    /// Atomic write; also enforces private file permissions.
    pub fn save(&self, path: &Path) -> Result<()> {
        let document = SettingsDocument {
            v: 1,
            values: self.values.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&document)
            .map_err(|error| GrainError::io_reason("settings_write", error.to_string()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        platform::atomic_write(path, &bytes)?;
        #[cfg(unix)]
        platform::set_private_perms(path, false)?;
        Ok(())
    }

    pub fn values(&self) -> &BTreeMap<String, Value> {
        &self.values
    }

    /// Effective value for `key` (explicit override or documented default).
    pub fn effective(&self, key: &str) -> Value {
        if let Some(value) = self.values.get(key) {
            return value.clone();
        }
        setting_def(key)
            .map(|def| def.default)
            .unwrap_or(Value::Null)
    }

    /// Effective value for `key`; unknown keys without explicit values are null.
    pub fn get_json(&self, key: &str) -> Value {
        self.effective(key)
    }

    pub fn get_u64(&self, key: &str) -> u64 {
        self.effective(key).as_u64().unwrap_or_default()
    }

    pub fn get_i64(&self, key: &str) -> i64 {
        self.effective(key).as_i64().unwrap_or_default()
    }

    pub fn get_usize(&self, key: &str) -> usize {
        self.get_u64(key) as usize
    }

    pub fn get_bool(&self, key: &str) -> bool {
        self.effective(key).as_bool().unwrap_or(false)
    }

    pub fn get_string(&self, key: &str) -> String {
        self.effective(key).as_str().unwrap_or_default().to_string()
    }

    pub fn get_f64(&self, key: &str) -> f64 {
        self.effective(key).as_f64().unwrap_or_default()
    }

    /// Set one key after validation. Unknown keys are preserved and accepted
    /// (the contract only rejects illegal values for known keys).
    pub fn set(&mut self, key: &str, value: Value) -> Result<()> {
        validate_value(key, &value)?;
        self.values.insert(key.to_string(), value);
        Ok(())
    }

    /// Remove an explicit override; the documented default applies again.
    pub fn unset(&mut self, key: &str) -> bool {
        self.values.remove(key).is_some()
    }

    /// Effective values of every known key, merged with explicit overrides.
    pub fn effective_values(&self) -> BTreeMap<String, Value> {
        let mut merged: BTreeMap<String, Value> = SETTING_KEYS
            .iter()
            .filter_map(|key| setting_def(key).map(|def| ((*key).to_string(), def.default)))
            .collect();
        for (key, value) in &self.values {
            merged.insert(key.clone(), value.clone());
        }
        merged
    }

    /// Raw explicit values only, for `settings get`/`set` display.
    pub fn explicit_values(&self) -> BTreeMap<String, Value> {
        self.values.clone()
    }

    // Convenience accessors for the hot settings used by the daemon/index/watch.

    pub fn daemon_port(&self) -> u16 {
        self.get_u64("daemon.port").clamp(1, 65535) as u16
    }

    pub fn daemon_start_timeout_secs(&self) -> u64 {
        self.get_u64("daemon.startTimeoutSeconds")
    }

    pub fn mcp_body_max_bytes(&self) -> usize {
        self.get_usize("mcp.bodyMaxBytes")
    }

    pub fn ipc_mode(&self) -> String {
        self.get_string("ipc.mode")
    }

    pub fn watch_debounce_ms(&self) -> u64 {
        self.get_u64("watch.debounceMs")
    }

    pub fn watch_poll_fallback_secs(&self) -> u64 {
        self.get_u64("watch.pollFallbackSeconds")
    }

    pub fn index_max_segments(&self) -> usize {
        self.get_usize("index.maxSegments")
    }

    pub fn index_commit_docs(&self) -> usize {
        self.get_usize("index.commitDocs")
    }

    pub fn index_commit_interval_ms(&self) -> u64 {
        self.get_u64("index.commitIntervalMs")
    }

    pub fn substring_fallback(&self) -> String {
        self.get_string("search.substringFallback")
    }

    pub fn substring_budget_ms(&self) -> u64 {
        self.get_u64("search.substringBudgetMs")
    }

    pub fn substring_always_budget_ms(&self) -> u64 {
        self.get_u64("search.substringAlwaysBudgetMs")
    }

    pub fn substring_auto_max_docs(&self) -> usize {
        self.get_usize("search.substringAutoMaxDocs")
    }

    pub fn substring_min_hits_ratio(&self) -> f64 {
        self.get_f64("search.substringMinHitsRatio")
    }

    pub fn search_nfkc(&self) -> bool {
        self.get_bool("search.nfkc")
    }

    pub fn search_ascii_identifier_split(&self) -> bool {
        self.get_bool("search.asciiIdentifierSplit")
    }

    pub fn max_query_terms(&self) -> usize {
        self.get_usize("search.maxQueryTerms")
    }

    pub fn storage_min_free_bytes(&self) -> u64 {
        self.get_u64("storage.minFreeBytes")
    }

    pub fn trash_keep_days(&self) -> u64 {
        self.get_u64("trash.keepDays")
    }

    pub fn trash_max_bytes(&self) -> u64 {
        self.get_u64("trash.maxBytes")
    }

    pub fn drift_keep_days(&self) -> u64 {
        self.get_u64("drift.keepDays")
    }

    pub fn drift_max_bytes(&self) -> u64 {
        self.get_u64("drift.maxBytes")
    }

    pub fn object_gc_days(&self) -> u64 {
        self.get_u64("storage.objectGcDays")
    }

    /// `backup.maxBytes` (1 MiB–1 TiB): one backup's total byte limit.
    pub fn backup_max_bytes(&self) -> u64 {
        self.get_u64("backup.maxBytes")
    }

    /// `backup.partMaxBytes` (1 MiB–64 GiB): single part/volume limit.
    pub fn backup_part_max_bytes(&self) -> u64 {
        self.get_u64("backup.partMaxBytes")
    }

    /// `backup.maxParts` (1–1024): part-count limit.
    pub fn backup_max_parts(&self) -> u64 {
        self.get_u64("backup.maxParts")
    }

    pub fn zstd_objects(&self) -> bool {
        self.get_bool("storage.zstdObjects")
    }

    pub fn daemon_log_max_bytes(&self) -> u64 {
        self.get_u64("daemon.logMaxBytes")
    }

    pub fn daemon_log_keep_files(&self) -> usize {
        self.get_usize("daemon.logKeepFiles")
    }

    // -----------------------------------------------------------------------
    // `sync.*` accessors (`docs/architecture.md` §6.7, appendix A). The settings
    // were registered with the P0 config skeleton; these are the documented
    // typed accessors the sync backend and its contract tests use.
    // -----------------------------------------------------------------------

    /// `sync.backend` (`none|git`).
    pub fn sync_backend(&self) -> String {
        self.get_string("sync.backend")
    }

    /// `sync.auto`: periodic sync enabled.
    pub fn sync_auto(&self) -> bool {
        self.get_bool("sync.auto")
    }

    /// `sync.intervalMinutes` (1–10080).
    pub fn sync_interval_minutes(&self) -> u64 {
        self.get_u64("sync.intervalMinutes")
    }

    /// `sync.quietSeconds` (1–3600): debounce before the quiet local commit.
    pub fn sync_quiet_seconds(&self) -> u64 {
        self.get_u64("sync.quietSeconds")
    }

    /// `sync.pullOnStart`: one asynchronous pull at daemon startup.
    pub fn sync_pull_on_start(&self) -> bool {
        self.get_bool("sync.pullOnStart")
    }

    /// `sync.opTimeoutSeconds` (1–3600): per-git-operation deadline (kills the
    /// whole process tree).
    pub fn sync_op_timeout_seconds(&self) -> u64 {
        self.get_u64("sync.opTimeoutSeconds")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_file_means_defaults() {
        let dir = tempdir().unwrap();
        let settings = Settings::load(&dir.path().join("settings.json")).unwrap();
        assert_eq!(settings.daemon_port(), 47821);
        assert_eq!(settings.mcp_body_max_bytes(), 20 * 1024 * 1024);
        assert_eq!(settings.index_max_segments(), 8);
        assert!(!settings.zstd_objects());
    }

    /// `backup.*` typed accessors (`docs/architecture.md` appendix A): the
    /// `quota.backup` object must display exactly these effective values.
    #[test]
    fn backup_accessors_expose_documented_defaults() {
        let settings = Settings::new();
        assert_eq!(settings.backup_max_bytes(), 128 * GIB as u64);
        assert_eq!(settings.backup_part_max_bytes(), 2 * GIB as u64);
        assert_eq!(settings.backup_max_parts(), 64);
    }

    #[test]
    fn backup_accessors_validate_ranges_inclusively() {
        let mut settings = Settings::new();
        for (key, value) in [
            ("backup.maxBytes", json!(MIB)),
            ("backup.maxBytes", json!(TIB)),
            ("backup.partMaxBytes", json!(MIB)),
            ("backup.partMaxBytes", json!(64 * GIB)),
            ("backup.maxParts", json!(1)),
            ("backup.maxParts", json!(1024)),
        ] {
            settings
                .set(key, value)
                .unwrap_or_else(|error| panic!("{key} 应接受边界值：{error}"));
        }
        assert_eq!(settings.backup_max_bytes(), TIB as u64);
        assert_eq!(settings.backup_part_max_bytes(), (64 * GIB) as u64);
        assert_eq!(settings.backup_max_parts(), 1024);

        for (key, value) in [
            ("backup.maxBytes", json!(MIB - 1)),
            ("backup.maxBytes", json!(TIB + 1)),
            ("backup.partMaxBytes", json!(MIB - 1)),
            ("backup.partMaxBytes", json!(64 * GIB + 1)),
            ("backup.maxParts", json!(0)),
            ("backup.maxParts", json!(1025)),
        ] {
            let error = settings.set(key, value).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{key}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some(key),
                "{key} 的 E_INVALID 必须指出字段"
            );
        }
    }

    #[test]
    fn unknown_keys_are_preserved_and_known_keys_validated() {
        let mut settings = Settings::new();
        settings
            .set("custom.unknown", json!({"a": 1}))
            .expect("unknown keys are preserved");
        settings.set("daemon.port", json!(47900)).unwrap();
        assert_eq!(settings.daemon_port(), 47900);

        let bad_port = settings.set("daemon.port", json!(0)).unwrap_err();
        assert_eq!(bad_port.code, ErrorCode::Invalid);
        assert_eq!(
            bad_port
                .context()
                .and_then(|context| context.field.as_deref()),
            Some("daemon.port")
        );

        let bad_bool = settings.set("search.nfkc", json!("yes")).unwrap_err();
        assert_eq!(bad_bool.code, ErrorCode::Invalid);

        let bad_enum = settings.set("ipc.mode", json!("tcp")).unwrap_err();
        assert_eq!(bad_enum.code, ErrorCode::Invalid);
    }

    #[test]
    fn save_and_reload_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".grain/settings.json");
        let mut settings = Settings::new();
        settings.set("daemon.port", json!(48000)).unwrap();
        settings.set("custom.flag", json!(true)).unwrap();
        settings.save(&path).unwrap();

        let reloaded = Settings::load(&path).unwrap();
        assert_eq!(reloaded.daemon_port(), 48000);
        assert_eq!(
            reloaded.explicit_values().get("custom.flag"),
            Some(&json!(true))
        );
        assert_eq!(reloaded.get_string("sync.backend"), "none");
    }

    #[test]
    fn invalid_document_version_is_unsupported() {
        let error = Settings::from_json(br#"{"v":2,"values":{}}"#).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
    }

    #[test]
    fn every_known_key_has_a_valid_default() {
        for key in SETTING_KEYS {
            let def = setting_def(key).unwrap_or_else(|| panic!("missing def for {key}"));
            validate_value(key, &def.default).unwrap_or_else(|error| panic!("{key}: {error}"));
        }
    }

    #[test]
    fn setting_keys_match_setting_defs_and_appendix_a() {
        // Regression: `watch.pollFallbackSeconds` had a `setting_def` but was
        // missing from `SETTING_KEYS`, so `settings get` silently dropped it.
        // `SETTING_KEYS` drives `effective_values()`, so the two key sets and the
        // appendix-A contract must contain exactly the same keys.
        const APPENDIX_A_KEYS: [&str; 46] = [
            "audit.keepFiles",
            "audit.maxBytes",
            "backup.maxBytes",
            "backup.maxParts",
            "backup.partMaxBytes",
            "daemon.logKeepFiles",
            "daemon.logMaxBytes",
            "daemon.port",
            "daemon.startTimeoutSeconds",
            "drift.keepDays",
            "drift.maxBytes",
            "index.commitDocs",
            "index.commitIntervalMs",
            "index.maxSegments",
            "ipc.mode",
            "mcp.bodyMaxBytes",
            "review.titleSimilarity",
            "review.topicOverlap",
            "search.asciiIdentifierSplit",
            "search.maxQueryTerms",
            "search.nfkc",
            "search.substringAlwaysBudgetMs",
            "search.substringAutoMaxDocs",
            "search.substringBudgetMs",
            "search.substringFallback",
            "search.substringMinHitsRatio",
            "storage.minFreeBytes",
            "storage.objectGcDays",
            "storage.zstdObjects",
            "sync.auto",
            "sync.backend",
            "sync.intervalMinutes",
            "sync.opTimeoutSeconds",
            "sync.pullOnStart",
            "sync.quietSeconds",
            "trash.keepDays",
            "trash.maxBytes",
            "vault.agentLockSeconds",
            "vault.agentMaxFailures",
            "vault.persistSession",
            "vault.sessionTtlSeconds",
            "vault.unlockLockSeconds",
            "vault.unlockMaxAttempts",
            "watch.debounceMs",
            "watch.maxPendingPaths",
            "watch.pollFallbackSeconds",
        ];
        assert_eq!(SETTING_KEYS.len(), APPENDIX_A_KEYS.len());
        for key in APPENDIX_A_KEYS {
            assert!(SETTING_KEYS.contains(&key), "SETTING_KEYS 缺少 {key}");
            assert!(setting_def(key).is_some(), "setting_def 缺少 {key}");
            assert!(
                Settings::new().effective_values().contains_key(key),
                "effective_values 缺少 {key}"
            );
        }
        for key in SETTING_KEYS {
            assert!(APPENDIX_A_KEYS.contains(&key), "SETTING_KEYS 多出 {key}");
        }
        // Sorted for deterministic `settings get` output.
        assert!(SETTING_KEYS.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn all_defaults_are_effective() {
        let settings = Settings::new();
        let effective = settings.effective_values();
        for key in SETTING_KEYS {
            assert!(
                effective.contains_key(key),
                "missing effective value for {key}"
            );
        }
    }

    /// `sync.*` typed accessors (`docs/architecture.md` §6.7, appendix A):
    /// defaults and range validation are part of the sync contract.
    #[test]
    fn sync_accessors_expose_documented_defaults() {
        let settings = Settings::new();
        assert_eq!(settings.sync_backend(), "none");
        assert!(settings.sync_auto());
        assert_eq!(settings.sync_interval_minutes(), 180);
        assert_eq!(settings.sync_quiet_seconds(), 60);
        assert!(settings.sync_pull_on_start());
        assert_eq!(settings.sync_op_timeout_seconds(), 300);
    }

    #[test]
    fn sync_accessors_validate_ranges_and_enum() {
        let mut settings = Settings::new();
        settings.set("sync.backend", json!("git")).unwrap();
        assert_eq!(settings.sync_backend(), "git");

        for (key, value) in [
            ("sync.intervalMinutes", json!(0)),
            ("sync.intervalMinutes", json!(10081)),
            ("sync.quietSeconds", json!(0)),
            ("sync.quietSeconds", json!(3601)),
            ("sync.opTimeoutSeconds", json!(0)),
            ("sync.opTimeoutSeconds", json!(3601)),
            ("sync.auto", json!("yes")),
            ("sync.pullOnStart", json!(1)),
            ("sync.backend", json!("svn")),
        ] {
            let error = settings.set(key, value).unwrap_err();
            assert_eq!(error.code, ErrorCode::Invalid, "{key}");
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some(key),
                "{key} 的 E_INVALID 必须指出字段"
            );
        }

        // Bounds are inclusive.
        settings.set("sync.intervalMinutes", json!(1)).unwrap();
        settings.set("sync.intervalMinutes", json!(10080)).unwrap();
        settings.set("sync.quietSeconds", json!(3600)).unwrap();
        settings.set("sync.opTimeoutSeconds", json!(1)).unwrap();
        assert_eq!(settings.sync_interval_minutes(), 10080);
        assert_eq!(settings.sync_quiet_seconds(), 3600);
        assert_eq!(settings.sync_op_timeout_seconds(), 1);
    }
}
