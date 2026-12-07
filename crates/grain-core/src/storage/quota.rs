//! Disk-quota single source of truth (`docs/architecture.md` §7.7/§10.2).
//!
//! One [`QuotaReport`] serves three surfaces so the over-limit judgement can
//! never drift between them:
//! - `disk usage` embeds it as the additive `quota` object (§7.7),
//! - `doctor check` maps it to the stable findings `trash_over_limit` /
//!   `drift_over_limit` / `free_space_low` (§10.2),
//! - the write pre-check uses [`check_write_space`] (same `below` semantics).
//!
//! `backup` limits are display-only and never produce an over-limit flag.
//! Zero limits mean "not enforced by capacity" (appendix A): `maxBytes=0`
//! disables the byte-capacity limit and `minFreeBytes=0` disables the free
//! space pre-check.

use std::io;

use serde::{Deserialize, Serialize};

use crate::config::Settings;

/// Stable `quota` object keys (`docs/architecture.md` §7.7).
pub const QUOTA_FIELDS: [&str; 4] = ["trash", "drift", "storage", "backup"];
/// Stable `quota.trash` / `quota.drift` keys (`§7.7`).
pub const CATEGORY_QUOTA_FIELDS: [&str; 4] = ["usedBytes", "maxBytes", "keepDays", "over"];
/// Stable `quota.storage` keys (`§7.7`).
pub const STORAGE_QUOTA_FIELDS: [&str; 4] = ["freeBytes", "minFreeBytes", "below", "objectGcDays"];
/// Stable `quota.backup` keys (`§7.7`; display-only, no `over`).
pub const BACKUP_LIMIT_FIELDS: [&str; 3] = ["maxBytes", "partMaxBytes", "maxParts"];

/// Existing `doctor` trash finding (`§10.2`, unchanged code/details).
pub const DOCTOR_TRASH_OVER_LIMIT: &str = "trash_over_limit";
/// Drift evidence over `drift.maxBytes` (`§10.2`).
pub const DOCTOR_DRIFT_OVER_LIMIT: &str = "drift_over_limit";
/// Free space below `storage.minFreeBytes` (`§10.2`).
pub const DOCTOR_FREE_SPACE_LOW: &str = "free_space_low";

/// Structured log event when the free-space probe itself fails (`§10.2`).
/// The pre-check then lets the write proceed and relies on OS `ENOSPC`.
pub const DISK_SPACE_UNKNOWN_EVENT: &str = "disk_space.unknown";
/// `data.context.reason` for a write refused by the pre-check (`§10.2`).
pub const DISK_FULL_REASON: &str = "disk_full";

/// One capacity-limited category (trash or drift evidence).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryQuota {
    pub used_bytes: u64,
    pub max_bytes: u64,
    pub keep_days: u64,
    /// `maxBytes > 0 && usedBytes > maxBytes` (`§7.7`).
    pub over: bool,
}

impl CategoryQuota {
    /// Measure one category; zero `max_bytes` never reports over-limit.
    pub fn measure(used_bytes: u64, max_bytes: u64, keep_days: u64) -> Self {
        Self {
            used_bytes,
            max_bytes,
            keep_days,
            over: max_bytes > 0 && used_bytes > max_bytes,
        }
    }
}

/// Free-space side of the quota report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageQuota {
    /// `0` also means "probe failed"; [`Self::below`] is then `false`
    /// (existing JSON type/`freeBytes=0` fallback is not changed, §7.7).
    pub free_bytes: u64,
    pub min_free_bytes: u64,
    /// `minFreeBytes > 0 && freeBytes < minFreeBytes`.
    pub below: bool,
    pub object_gc_days: u64,
}

impl StorageQuota {
    /// `free_bytes = None` means the probe failed: report `0` but do not claim
    /// low free space (avoids turning "unknown" into a fake risk, §10.2).
    pub fn measure(free_bytes: Option<u64>, min_free_bytes: u64, object_gc_days: u64) -> Self {
        let below = match free_bytes {
            Some(free) => min_free_bytes > 0 && free < min_free_bytes,
            None => false,
        };
        Self {
            free_bytes: free_bytes.unwrap_or(0),
            min_free_bytes,
            below,
            object_gc_days,
        }
    }
}

/// Effective backup limits (display-only, `§7.7`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupLimits {
    pub max_bytes: u64,
    pub part_max_bytes: u64,
    pub max_parts: u64,
}

/// The additive `disk usage` quota object (`§7.7`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaReport {
    pub trash: CategoryQuota,
    pub drift: CategoryQuota,
    pub storage: StorageQuota,
    pub backup: BackupLimits,
}

impl QuotaReport {
    /// Build the report from already-measured byte counts plus the effective
    /// settings. Callers reuse their existing directory walk (`disk_usage` does
    /// not traverse the tree a second time for quota).
    pub fn collect(
        settings: &Settings,
        trash_bytes: u64,
        drift_bytes: u64,
        free_bytes: Option<u64>,
    ) -> Self {
        Self {
            trash: CategoryQuota::measure(
                trash_bytes,
                settings.trash_max_bytes(),
                settings.trash_keep_days(),
            ),
            drift: CategoryQuota::measure(
                drift_bytes,
                settings.drift_max_bytes(),
                settings.drift_keep_days(),
            ),
            storage: StorageQuota::measure(
                free_bytes,
                settings.storage_min_free_bytes(),
                settings.object_gc_days(),
            ),
            backup: BackupLimits {
                max_bytes: settings.backup_max_bytes(),
                part_max_bytes: settings.backup_part_max_bytes(),
                max_parts: settings.backup_max_parts(),
            },
        }
    }

    /// `trash.over || drift.over || storage.below`; `backup` never participates.
    pub fn is_over(&self) -> bool {
        self.trash.over || self.drift.over || self.storage.below
    }
}

/// Outcome of the `storage.minFreeBytes` write pre-check (`§10.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteSpace {
    /// Check disabled (`minFreeBytes=0`) or free space is at/above the threshold.
    Enough,
    /// Free space is below the threshold: the write must fail `E_IO disk_full`.
    Short { free: u64, min_free: u64 },
    /// The probe itself failed: log [`DISK_SPACE_UNKNOWN_EVENT`] and let the OS
    /// `ENOSPC` path decide (do not treat "unknown" as "low").
    Unknown,
}

/// Decide the write pre-check from a free-space probe result.
///
/// `min_free_bytes=0` skips the check entirely (the probe is not inspected).
pub(crate) fn check_write_space(probe: io::Result<u64>, min_free_bytes: u64) -> WriteSpace {
    if min_free_bytes == 0 {
        return WriteSpace::Enough;
    }
    match probe {
        Ok(free) if free < min_free_bytes => WriteSpace::Short {
            free,
            min_free: min_free_bytes,
        },
        Ok(_) => WriteSpace::Enough,
        Err(_) => WriteSpace::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings_with(pairs: &[(&str, serde_json::Value)]) -> Settings {
        let mut settings = Settings::new();
        for (key, value) in pairs {
            settings.set(key, value.clone()).expect("valid setting");
        }
        settings
    }

    #[test]
    fn zero_limits_are_never_over_or_below() {
        let settings = settings_with(&[
            ("trash.maxBytes", json!(0)),
            ("drift.maxBytes", json!(0)),
            ("storage.minFreeBytes", json!(0)),
        ]);
        let report = QuotaReport::collect(&settings, u64::MAX, u64::MAX, Some(0));
        assert!(!report.trash.over);
        assert!(!report.drift.over);
        assert!(!report.storage.below);
        assert!(!report.is_over());
    }

    #[test]
    fn equal_to_the_threshold_is_within_limit() {
        let settings = settings_with(&[
            ("trash.maxBytes", json!(100)),
            ("drift.maxBytes", json!(100)),
            ("storage.minFreeBytes", json!(100)),
        ]);
        let report = QuotaReport::collect(&settings, 100, 100, Some(100));
        assert!(!report.trash.over, "used == max must not be over");
        assert!(!report.drift.over);
        assert!(!report.storage.below, "free == min must not be below");
        assert!(!report.is_over());
    }

    #[test]
    fn exceeding_the_threshold_is_flagged() {
        let settings = settings_with(&[
            ("trash.maxBytes", json!(100)),
            ("drift.maxBytes", json!(100)),
            ("storage.minFreeBytes", json!(100)),
        ]);
        let report = QuotaReport::collect(&settings, 101, 101, Some(99));
        assert!(report.trash.over);
        assert!(report.drift.over);
        assert!(report.storage.below);
        assert!(report.is_over());
    }

    #[test]
    fn is_over_ignores_backup_limits() {
        let report = QuotaReport {
            backup: BackupLimits {
                max_bytes: 1,
                part_max_bytes: 1,
                max_parts: 1,
            },
            ..Default::default()
        };
        assert!(!report.is_over());
    }

    #[test]
    fn failed_free_space_probe_reports_zero_without_below() {
        let quota = StorageQuota::measure(None, 256 * 1024 * 1024, 7);
        assert_eq!(quota.free_bytes, 0);
        assert!(
            !quota.below,
            "unknown free space must not be reported as low"
        );
    }

    #[test]
    fn write_space_verdict_covers_zero_eq_over_and_unknown() {
        use std::io::ErrorKind;

        assert_eq!(
            check_write_space(Err(ErrorKind::NotFound.into()), 0),
            WriteSpace::Enough
        );
        assert_eq!(check_write_space(Ok(10), 0), WriteSpace::Enough);
        assert_eq!(
            check_write_space(Ok(99), 100),
            WriteSpace::Short {
                free: 99,
                min_free: 100
            }
        );
        assert_eq!(check_write_space(Ok(100), 100), WriteSpace::Enough);
        assert_eq!(check_write_space(Ok(101), 100), WriteSpace::Enough);
        assert_eq!(
            check_write_space(Err(ErrorKind::PermissionDenied.into()), 100),
            WriteSpace::Unknown
        );
    }

    #[test]
    fn quota_json_field_names_match_the_documented_constants() {
        let report = QuotaReport::collect(&Settings::new(), 1, 2, Some(3));
        let json = serde_json::to_value(&report).expect("serialize quota");
        let object = json.as_object().expect("quota object");
        assert_eq!(object.len(), QUOTA_FIELDS.len());
        for field in QUOTA_FIELDS {
            assert!(object.contains_key(field), "quota missing {field}");
        }
        for field in CATEGORY_QUOTA_FIELDS {
            assert!(
                json["trash"].get(field).is_some(),
                "quota.trash missing {field}"
            );
            assert!(
                json["drift"].get(field).is_some(),
                "quota.drift missing {field}"
            );
        }
        for field in STORAGE_QUOTA_FIELDS {
            assert!(
                json["storage"].get(field).is_some(),
                "quota.storage missing {field}"
            );
        }
        for field in BACKUP_LIMIT_FIELDS {
            assert!(
                json["backup"].get(field).is_some(),
                "quota.backup missing {field}"
            );
        }
        assert!(
            json["backup"].get("over").is_none(),
            "quota.backup must not carry an over flag"
        );
    }

    #[test]
    fn code_constants_match_docs_architecture() {
        const ARCHITECTURE: &str = include_str!("../../../../docs/architecture.md");
        let quota_section = section(ARCHITECTURE, "### 7.7 输出规范", "## 8. 安全设计");
        for field in QUOTA_FIELDS
            .iter()
            .chain(CATEGORY_QUOTA_FIELDS.iter())
            .chain(STORAGE_QUOTA_FIELDS.iter())
            .chain(BACKUP_LIMIT_FIELDS.iter())
        {
            assert!(
                quota_section.contains(field),
                "docs/architecture.md §7.7 未记录 quota 字段 {field}"
            );
        }
        let disk_full_section = section(ARCHITECTURE, "### 10.2 磁盘满", "### 10.3");
        for token in [
            DOCTOR_TRASH_OVER_LIMIT,
            DOCTOR_DRIFT_OVER_LIMIT,
            DOCTOR_FREE_SPACE_LOW,
            DISK_SPACE_UNKNOWN_EVENT,
            DISK_FULL_REASON,
            // The write pre-check scope/zero-value contract must stay documented.
            "写锁内",
            "minFreeBytes=0",
            "查询本身失败",
        ] {
            assert!(
                disk_full_section.contains(token),
                "docs/architecture.md §10.2 未记录 {token}"
            );
        }
    }

    fn section<'a>(document: &'a str, start: &str, end: &str) -> &'a str {
        let from = document
            .find(start)
            .unwrap_or_else(|| panic!("architecture.md missing section {start}"));
        let rest = &document[from..];
        match rest.find(end) {
            Some(to) => &rest[..to],
            None => rest,
        }
    }
}
