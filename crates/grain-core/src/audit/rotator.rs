//! Rotation and rotation crash recovery (`docs/architecture.md` §5.7/§10.1).
//!
//! Rotation runs before an append that would exceed `audit.maxBytes`: evict the
//! oldest retained segment, shift `.N-1 → .N` … `.1 → .2`, rename the current
//! file to `.1`, create a new empty current file and (Linux) fsync the
//! directory. Destinations are never overwritten; a target that unexpectedly
//! exists aborts with `E_IO` instead of losing retained records.
//!
//! After a crash the surviving ordinal set is classified:
//! - contiguous prefix/full set → normal rotation;
//! - exactly one hole with a contiguous shifted suffix → resume the interrupted
//!   rotation from the break point without touching the already shifted suffix;
//! - anything else → preserve every file (no deletion) and report
//!   [`AuditRotationAnomaly`]; the caller keeps appending to the current segment
//!   (the size threshold becomes soft, `§5.7`/§10.1).

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{GrainError, Result};
use crate::platform;

use super::segments;

/// Plan for an interrupted/regular rotation, derived from the surviving
/// ordinals only (no file is touched while classifying).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RotationPlan {
    /// Contiguous prefix/full set (including "no rotated segment yet").
    Normal,
    /// Exactly one hole at `m` with a contiguous shifted suffix `.m+1..`:
    /// the interrupted rotation stopped before shifting lower ordinals.
    ResumeFrom(u64),
    /// Cannot be classified safely; the message is operator-readable.
    Anomaly(String),
}

/// Classify the surviving rotated ordinals (`§5.7` rotation recovery).
///
/// Classification is performed on the whole surviving set: a state with more
/// than one numbering hole is ambiguous and MUST NOT be "repaired" by deleting
/// files (`docs/architecture.md` §10.1: numbering holes are tolerated, data is
/// preserved).
pub(crate) fn classify(present: &BTreeSet<u64>, keep_files: usize) -> RotationPlan {
    let keep = keep_files.max(1) as u64;
    let max_ordinal = present
        .iter()
        .rev()
        .copied()
        .find(|ordinal| *ordinal <= keep);
    let Some(max_ordinal) = max_ordinal else {
        // Only out-of-retention stale segments (cleaned as part of rotation) or
        // no rotated segment at all.
        return RotationPlan::Normal;
    };
    let missing: Vec<u64> = (1..=max_ordinal)
        .filter(|ordinal| !present.contains(ordinal))
        .collect();
    match missing.as_slice() {
        [] => RotationPlan::Normal,
        [hole] => RotationPlan::ResumeFrom(*hole),
        holes => RotationPlan::Anomaly(format!(
            "审计段编号存在多个空洞（{}），无法安全分类轮转中断点；已保留全部文件，请人工归档后重启",
            holes
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",")
        )),
    }
}

/// Surviving segment set that cannot be classified for rotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRotationAnomaly {
    /// Rotation ordinals present on disk.
    pub present_ordinals: Vec<u64>,
    /// Stable machine reason: `unclassifiable_rotation_state`.
    pub reason: String,
    /// Actionable Chinese message for `doctor`.
    pub message: String,
}

impl AuditRotationAnomaly {
    fn new(present: &BTreeSet<u64>, message: String) -> Self {
        Self {
            present_ordinals: present.iter().copied().collect(),
            reason: "unclassifiable_rotation_state".to_string(),
            message,
        }
    }
}

/// Result of one rotation attempt.
pub(crate) enum RotationOutcome {
    /// Segments were shifted and a new empty current file exists. A directory
    /// fsync failure (Linux) is reported to the caller as a failed append
    /// (`E_IO`/`dir_fsync_failed`) although the rotation itself happened.
    Rotated { dir_sync_error: Option<GrainError> },
    /// Ambiguous state: no file was deleted/renamed; append to the current
    /// segment anyway and report the anomaly (`§5.7`).
    Anomaly(AuditRotationAnomaly),
    /// A rename/create failed; files are left for the next attempt to classify.
    Failed(GrainError),
}

/// Rotate the current segment, resuming an interrupted rotation when possible.
pub(crate) fn rotate(grain_dir: &Path, current: &Path, keep_files: usize) -> RotationOutcome {
    match rotate_inner(grain_dir, current, keep_files) {
        Ok(outcome) => outcome,
        Err(error) => RotationOutcome::Failed(error),
    }
}

fn rotate_inner(grain_dir: &Path, current: &Path, keep_files: usize) -> Result<RotationOutcome> {
    let keep = keep_files.max(1);
    let keep_u64 = keep as u64;
    let listing = segments::list(grain_dir)?;
    let present: BTreeSet<u64> = listing.rotated.keys().copied().collect();
    let plan = classify(&present, keep);
    let plan = match plan {
        RotationPlan::Anomaly(message) => {
            return Ok(RotationOutcome::Anomaly(AuditRotationAnomaly::new(
                &present, message,
            )))
        }
        // An interrupted rotation whose break point is beyond retention collapses
        // to a normal rotation after the out-of-retention segments are evicted.
        RotationPlan::ResumeFrom(hole) if hole > keep_u64 => RotationPlan::Normal,
        other => other,
    };

    // §5.7 step 1: remove stale segments beyond the configured retention. This
    // is only reached once the surviving set was classified as safe to rotate.
    for ordinal in present
        .iter()
        .copied()
        .filter(|ordinal| *ordinal > keep_u64)
    {
        if let Some(path) = listing.rotated.get(&ordinal) {
            platform::remove_file_retry(path)?;
            debug_rotation_step();
        }
    }

    match plan {
        RotationPlan::Normal => {
            // §5.7 step 2: evict the oldest retained segment (`.keepFiles`).
            if let Some(path) = listing.rotated.get(&keep_u64) {
                platform::remove_file_retry(path)?;
                debug_rotation_step();
            }
            // §5.7 step 3: oldest first `.N-1 → .N` … `.1 → .2`.
            for ordinal in (1..keep_u64).rev() {
                let Some(source) = listing.rotated.get(&ordinal) else {
                    continue;
                };
                let target = segments::rotated_path(grain_dir, ordinal + 1);
                rename_no_overwrite(source, &target)?;
                debug_rotation_step();
            }
            rotate_current(grain_dir, current)
        }
        RotationPlan::ResumeFrom(hole) => {
            // `.hole+1..` was already shifted by the interrupted rotation; continue
            // the descending shift for the ordinals below the break point, then
            // finish with `current → .1` and a fresh current file.
            for ordinal in (1..hole).rev() {
                let Some(source) = listing.rotated.get(&ordinal) else {
                    return Err(GrainError::io_reason(
                        "audit_rotation_state",
                        format!(
                            "审计轮转中断点分类不一致：缺少段 {}，拒绝继续（不删除任何数据）",
                            segments::segment_name(Some(ordinal))
                        ),
                    ));
                };
                let target = segments::rotated_path(grain_dir, ordinal + 1);
                rename_no_overwrite(source, &target)?;
                debug_rotation_step();
            }
            rotate_current(grain_dir, current)
        }
        RotationPlan::Anomaly(_) => unreachable!("anomaly is returned before touching files"),
    }
}

/// `current → .1`, create a new empty current file and fsync the directory.
fn rotate_current(grain_dir: &Path, current: &Path) -> Result<RotationOutcome> {
    let target = segments::rotated_path(grain_dir, 1);
    if target.exists() {
        return Err(GrainError::io_reason(
            "audit_rotation_conflict",
            format!(
                "轮转目标段已存在，拒绝覆盖保留段：{}（已保留全部审计数据）",
                target.display()
            ),
        ));
    }
    if !current.is_file() {
        return Err(GrainError::io_reason(
            "audit_rotation_state",
            format!(
                "current 审计段缺失，轮转中止（已保留全部审计数据）：{}",
                current.display()
            ),
        ));
    }
    platform::replace_with_retry(current, &target)?;
    debug_rotation_step();
    create_current_file(&segments::current_path(grain_dir))?;
    debug_rotation_step();
    let dir_sync_error = segments::sync_dir(grain_dir).err();
    Ok(RotationOutcome::Rotated { dir_sync_error })
}

/// Test-only fault injection for the acceptance-22 rotation-crash e2e (`§11.2`).
///
/// Debug builds abort at the n-th rotation filesystem step when
/// `GRAIN_AUDIT_TEST_CRASH_ROTATION_STEP=<n>` is set: the abort does not unwind
/// or run `Drop`, so the surviving files are exactly the documented post-crash
/// state. Release builds are a no-op (the env var is ignored).
fn debug_rotation_step() {
    #[cfg(debug_assertions)]
    {
        use std::sync::atomic::{AtomicU32, Ordering};
        static STEP: AtomicU32 = AtomicU32::new(0);
        let Some(target) = std::env::var("GRAIN_AUDIT_TEST_CRASH_ROTATION_STEP")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
        else {
            return;
        };
        let step = STEP.fetch_add(1, Ordering::SeqCst) + 1;
        if step == target {
            std::process::abort();
        }
    }
}

/// Rename without ever overwriting an existing destination (`§5.7`).
pub(crate) fn rename_no_overwrite(source: &Path, target: &Path) -> Result<()> {
    if target.exists() {
        return Err(GrainError::io_reason(
            "audit_rotation_conflict",
            format!(
                "轮转目标已存在，拒绝覆盖保留段：{}（已保留全部审计数据）",
                target.display()
            ),
        ));
    }
    platform::replace_with_retry(source, target)
}

/// Create the empty current segment with private permissions.
///
/// Linux: `0600`; Windows: the file inherits the private `.grain/` DACL and is
/// re-verified through the platform layer (`§5.7` platform matrix).
pub(crate) fn create_current_file(path: &Path) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            GrainError::io_reason(
                "audit_create",
                format!("创建审计文件失败 {}：{error}", path.display()),
            )
        })?;
    file.sync_all().map_err(|error| {
        GrainError::io_reason(
            "audit_create",
            format!("同步新审计文件失败 {}：{error}", path.display()),
        )
    })?;
    drop(file);
    platform::set_private_perms(path, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ordinals: &[u64]) -> BTreeSet<u64> {
        ordinals.iter().copied().collect()
    }

    #[test]
    fn contiguous_sets_are_normal() {
        assert_eq!(classify(&set(&[]), 5), RotationPlan::Normal);
        assert_eq!(classify(&set(&[1]), 5), RotationPlan::Normal);
        assert_eq!(classify(&set(&[1, 2, 3, 4, 5]), 5), RotationPlan::Normal);
        // Retention not filled yet.
        assert_eq!(classify(&set(&[1, 2]), 5), RotationPlan::Normal);
    }

    #[test]
    fn single_hole_with_suffix_resumes() {
        assert_eq!(classify(&set(&[2]), 5), RotationPlan::ResumeFrom(1));
        assert_eq!(classify(&set(&[1, 3]), 5), RotationPlan::ResumeFrom(2));
        assert_eq!(
            classify(&set(&[1, 2, 4, 5]), 5),
            RotationPlan::ResumeFrom(3)
        );
        assert_eq!(
            classify(&set(&[1, 2, 3, 5]), 5),
            RotationPlan::ResumeFrom(4)
        );
    }

    #[test]
    fn multiple_holes_are_anomalies() {
        for ordinals in [vec![3], vec![2, 4], vec![2, 3, 5], vec![1, 3, 5]] {
            assert!(
                matches!(classify(&set(&ordinals), 5), RotationPlan::Anomaly(_)),
                "{ordinals:?} must be unclassifiable"
            );
        }
    }

    #[test]
    fn stale_ordinals_beyond_retention_do_not_hide_normal_rotation() {
        // Retention shrank: out-of-retention ordinals are evicted, the remaining
        // set is a normal contiguous prefix.
        assert_eq!(classify(&set(&[1, 2, 4, 5]), 3), RotationPlan::Normal);
        assert_eq!(classify(&set(&[1, 2, 3]), 3), RotationPlan::Normal);
    }
}
