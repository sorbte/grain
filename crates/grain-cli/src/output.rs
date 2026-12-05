//! Output contract helpers (`docs/architecture.md` §7.7).
//!
//! - stdout only carries results; diagnostics/progress go to stderr
//! - `--json` success: stdout is exactly one JSON object
//! - `--json` failure: stdout stays empty; the stable error object goes to
//!   stderr (scripts still receive the documented `{code,message,data?}` shape)
//! - exit codes: 0 success, 1 only `notes search` zero-hit, 2 usage/invalid,
//!   3 other runtime errors and doctor findings

use std::io::Write;

use grain_core::error::{GrainError, Result};
use serde::Serialize;

/// Print one JSON value to stdout followed by a newline.
pub fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let text = serde_json::to_string(value)
        .map_err(|error| GrainError::io_reason("json_encode", error.to_string()))?;
    println!("{text}");
    Ok(())
}

/// Print a human-readable line to stdout.
pub fn print_line(text: &str) {
    println!("{text}");
}

/// Write raw text (Markdown / usage manual / log lines) to stdout without
/// adding a trailing newline. A closed stdout pipe is ignored so that
/// `grain ... | head` does not panic.
pub fn print_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(text.as_bytes()).is_ok() {
        let _ = stdout.flush();
    }
}

/// Print an error following the contract and return its CLI exit code.
///
/// `json_mode` selects the machine-readable stderr form; `search_zero_hit`
/// enables the `notes search` exit-code 1 special case. In human mode the
/// optional `data.items` details (e.g. rebuild conflicts) are printed as
/// actionable lines so `index rebuild` shows the affected paths (§7.1/§7.4).
pub fn fail(error: &GrainError, json_mode: bool, search_zero_hit: bool) -> i32 {
    if json_mode {
        let payload = error.to_json();
        eprintln!(
            "{}",
            serde_json::to_string(&payload).unwrap_or_else(|_| format!("{error}"))
        );
    } else {
        eprintln!("{error}");
        if let Some(items) = error.data.as_ref().and_then(|data| data.items.as_ref()) {
            for item in items {
                match (&item.path, &item.field) {
                    (Some(path), _) => eprintln!("  - {path}: {}", item.reason),
                    (None, Some(field)) => eprintln!("  - {field}: {}", item.reason),
                    (None, None) => eprintln!("  - {}", item.reason),
                }
            }
            if let Some(count) = error.data.as_ref().and_then(|data| data.count) {
                if count as usize > items.len() {
                    eprintln!("  … 共 {count} 项（仅显示前 {} 项）", items.len());
                }
            }
        }
    }
    error.exit_code_for(search_zero_hit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grain_core::error::{search_zero_hit, ErrorCode, ErrorItem, SearchReason};

    #[test]
    fn exit_codes_follow_the_contract() {
        let invalid = GrainError::invalid("参数非法");
        assert_eq!(fail(&invalid, true, false), 2);

        let io = GrainError::io("磁盘错误");
        assert_eq!(fail(&io, false, false), 3);

        let not_found = GrainError::not_found("笔记不存在");
        assert_eq!(fail(&not_found, false, false), 3);
        // Only the `notes search` zero-hit path maps E_NOT_FOUND to exit 1.
        assert_eq!(fail(&not_found, false, true), 1);

        let zero_hit = search_zero_hit(SearchReason::NoResults);
        assert_eq!(fail(&zero_hit, false, true), 1);
        assert_eq!(fail(&zero_hit, true, true), 1);
    }

    #[test]
    fn conflict_items_do_not_change_the_exit_code() {
        let conflict = GrainError::conflict("索引漂移未确认").with_items(vec![
            ErrorItem::new("external_modified").with_path("notes/grain/a.md"),
            ErrorItem::new("missing").with_path("notes/grain/b.md"),
        ]);
        assert_eq!(conflict.code, ErrorCode::Conflict);
        assert_eq!(fail(&conflict, false, false), 3);
    }

    #[test]
    fn error_json_shape_is_serialized_for_stderr() {
        let error = GrainError::invalid_field("limit", "limit 必须在 1..=1000");
        let json = serde_json::to_value(error.to_json()).unwrap();
        assert_eq!(json["code"], "E_INVALID");
        assert_eq!(json["data"]["context"]["field"], "limit");
    }
}
