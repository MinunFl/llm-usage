//! omp detection reads at most four lines to identify a first-line title/session record
//! and locate a session header within that window, then selects the implementation through
//! the super::versions registry.
//!
//! Rules: architecture.md#unknown-version; preserve the four first-line detection outcomes.
//! - Non-JSON/first type other than title/session: reject as unknown format.
//! - Title without a session header in four lines: Pending, possibly an incomplete initial write.
//! - Registered header version: KnownVersion; unregistered/missing: LatestFallback,
//!   trying the latest built-in parser with compatibility metadata.
//! - `changes.jsonl` is a non-usage file-edit audit log only when its filename and
//!   legacy audit or selective-commit journal record shape match.

use crate::domain::VersionBasis;
use crate::error::CoreError;
use serde_json::Value;
use std::path::Path;

use crate::adapters::framework::DetectOutcome;
use crate::adapters::jsonl::{read_jsonl, JsonlLimits, DEFAULT_MAX_LINE_BYTES};

use super::versions;

pub const OMP_FORMAT: &str = "omp-session-jsonl";
pub const OMP_CHANGE_AUDIT_FORMAT: &str = "omp-change-audit-jsonl";

pub(super) fn change_audit_path(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "changes.jsonl")
}

fn nonempty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.is_empty())
}

fn base36(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

fn blob_key(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|key| key.split_once('-'))
        .is_some_and(|(len, hash)| base36(len) && base36(hash))
}

fn stored_delta(value: &Value) -> bool {
    blob_key(value)
        || value.as_array().is_some_and(|delta| {
            delta.iter().all(|region| {
                region
                    .as_array()
                    .is_some_and(|parts| match parts.as_slice() {
                        [start, removed, inserted] => {
                            start.is_u64()
                                && removed.is_u64()
                                && inserted
                                    .as_array()
                                    .is_some_and(|lines| lines.iter().all(Value::is_string))
                        }
                        _ => false,
                    })
            })
        })
}

// v19.4.0 commit/selective/journal.ts writes file deltas and commit metadata, not usage.
fn selective_commit_record(fields: &serde_json::Map<String, Value>, row: &Value) -> bool {
    if !nonempty_string(&row["agent"]) || !row["at"].is_u64() {
        return false;
    }
    let valid_fields = |record_field: fn(&str, &Value) -> bool| {
        fields.iter().all(|(k, v)| match k.as_str() {
            "type" | "agent" | "at" => true,
            "parent" => nonempty_string(v),
            k => record_field(k, v),
        })
    };
    match row["type"].as_str() {
        Some("change") => {
            let has_edit = fields.contains_key("edit");
            let has_base = fields.contains_key("base");
            let has_gap = fields.contains_key("gap");
            nonempty_string(&row["path"])
                && nonempty_string(&row["tool"])
                && has_edit == fields.contains_key("sum")
                && (has_edit || !(has_base || has_gap))
                && !(has_base && has_gap)
                && valid_fields(|field, value| match field {
                    "path" | "tool" => true,
                    "base" => value.is_null() || blob_key(value),
                    "edit" | "gap" => stored_delta(value),
                    "sum" => value.as_str().is_some_and(|s| s == "-" || base36(s)),
                    _ => false,
                })
        }
        Some("commit") => {
            row["sha"].as_str().is_some_and(|s| {
                matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
            }) && row["paths"]
                .as_array()
                .is_some_and(|paths| !paths.is_empty() && paths.iter().all(nonempty_string))
                && valid_fields(|field, _| matches!(field, "sha" | "paths"))
        }
        _ => false,
    }
}

pub(super) fn change_audit_record(path: &Path, row: &Value) -> bool {
    if !change_audit_path(path) {
        return false;
    }
    let Some(fields) = row.as_object() else {
        return false;
    };
    match row["type"].as_str() {
        Some("call") => {
            ["agent", "tool", "start", "end"]
                .iter()
                .all(|k| fields.contains_key(*k))
                && fields.iter().all(|(k, v)| match k.as_str() {
                    "type" | "agent" | "tool" | "label" | "parent" | "script" => v.is_string(),
                    "start" | "end" => v.is_number(),
                    _ => false,
                })
        }
        Some("change") => {
            (["path", "at", "before", "after"]
                .iter()
                .all(|k| fields.contains_key(*k))
                && fields.iter().all(|(k, v)| match k.as_str() {
                    "type" | "path" | "agent" | "tool" => v.is_string(),
                    "at" | "beforeMtimeMs" => v.is_number(),
                    "before" | "after" => {
                        v.is_null() || v.is_string() || v.as_object().is_some_and(|o| o.is_empty())
                    }
                    _ => false,
                }))
                || selective_commit_record(fields, row)
        }
        Some("commit") => selective_commit_record(fields, row),
        _ => false,
    }
}

/// Detect an omp session file and select through its version registry.
pub fn detect(path: &Path) -> Result<DetectOutcome, CoreError> {
    // Native omp files begin with title v=1 before session; locate the header within four lines.
    let limits = JsonlLimits {
        chunk_bytes: 64 * 1024,
        max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        max_lines: Some(4),
        time_budget: Some(std::time::Duration::from_secs(5)),
    };
    let outcome = read_jsonl(path, 0, 1, &limits)?;
    let Some(first) = outcome.lines.first() else {
        return Ok(DetectOutcome::Pending);
    };
    let Ok(first_line) =
        crate::adapters::run_policy::json_from_str::<serde_json::Value>(&first.text)
    else {
        return Ok(DetectOutcome::UnknownFormat {
            reason: "first line is not JSON".to_string(),
        });
    };
    let first_type = first_line
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("");
    // Exclude file-change audit logs only when their filename and record shape both match.
    if change_audit_record(path, &first_line) {
        return Ok(DetectOutcome::Supported {
            format: OMP_CHANGE_AUDIT_FORMAT.to_string(),
            format_version: None,
            basis: VersionBasis::KnownVersion,
        });
    }
    if first_type != "session" && first_type != "title" {
        return Ok(DetectOutcome::UnknownFormat {
            reason: format!("first record type {first_type:?} is neither title nor session"),
        });
    }
    for raw in &outcome.lines {
        let Ok(line) = crate::adapters::run_policy::json_from_str::<serde_json::Value>(&raw.text)
        else {
            continue;
        };
        if line.get("type").and_then(|t| t.as_str()) != Some("session") {
            continue;
        }
        // With known product identity/input format, select through the registry; missing/unregistered
        // versions try the latest parser with compatibility metadata. Older omp formats remain unverified (V30).
        let found = line.get("version").and_then(|v| v.as_i64());
        let selection = versions::select(found);
        return Ok(DetectOutcome::Supported {
            format: OMP_FORMAT.to_string(),
            format_version: found.map(|v| v.to_string()),
            basis: selection.basis,
        });
    }
    // Title without a session header in four lines may still be writing; retry next scan.
    Ok(DetectOutcome::Pending)
}
