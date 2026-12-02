//! Tauri IPC commands for queries, sources, collection, settings, and exports.
//! DTO rules in architecture.md transmit large token values as decimal strings
//! to avoid frontend float rounding; return structured code/message errors without internal cursors.

use crate::app_state::{load_settings, save_settings, AppSettings, AppState};
use crate::scanner::{now_ms, run_refresh};
use llm_usage_core::calendar::{parse_date, WeekStart};
use llm_usage_core::exchange::{
    build_aggregate_export, ExchangeKind, ExportRequest, EXCHANGE_FORMAT_VERSION,
};
use llm_usage_core::ingest::recollect::{
    read_zed_source, replace_zed_window, RecollectOutcome, RecollectRange, RecollectWindow,
};
use llm_usage_core::jobs::TriggerKind;
use llm_usage_core::query::{
    heatmap_cells, hourly_breakdown, query_summary, Filters, Granularity, SummaryRequest,
};
use serde::Deserialize;
use std::io::Write;
use std::sync::Arc;

/// Empty source ownership selects no rows rather than every user's records.
fn user_instances(
    storage: &llm_usage_core::storage::Storage,
    user_id: &str,
) -> Result<Vec<String>, String> {
    let instances: Vec<String> = storage
        .conn()
        .prepare("SELECT instance_id FROM source_instances WHERE user_id = ?1")
        .and_then(|mut stmt| {
            let rows = stmt.query_map([user_id], |r| r.get(0))?;
            rows.collect::<Result<Vec<String>, _>>()
        })
        .map_err(|e| err("db", e.to_string()))?;
    Ok(instances)
}

/// Write application operation diagnostics without importing conversation bodies.
pub(crate) fn log_operation(storage: &llm_usage_core::storage::Storage, code: &str, message: &str) {
    let _ = storage.conn().execute(
        "INSERT INTO diagnostics (code, message, created_ms) VALUES (?1, ?2, ?3)",
        rusqlite::params![code, message, crate::scanner::now_ms()],
    );
}

fn err(code: &str, message: impl Into<String>) -> String {
    serde_json::json!({ "code": code, "message": message.into() }).to_string()
}

fn week_start_of(n: u8) -> Result<WeekStart, String> {
    match n {
        0 => Ok(WeekStart::Monday),
        6 => Ok(WeekStart::Sunday),
        _ => Err(err(
            "invalid_week_start",
            format!("week_start {n} unsupported; core supports Monday(0)/Sunday(6)"),
        )),
    }
}

#[cfg(target_family = "windows")]
mod win_tasks {
    use super::err;
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::*;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn run_value() -> Result<String, String> {
        Ok(format!(
            "\"{}\"",
            std::env::current_exe()
                .map_err(|e| err("executable", e.to_string()))?
                .display()
        ))
    }

    fn read_value(subkey: &str) -> Result<Option<String>, String> {
        let subkey = HSTRING::from(subkey);
        let mut bytes = 0;
        unsafe {
            let result = RegGetValueW(
                HKEY_CURRENT_USER,
                &subkey,
                w!("LLMUsage"),
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut bytes),
            );
            if result == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            result.ok().map_err(|e| err("reg_query", e.to_string()))?;
            if bytes > 65536 {
                return Err(err("reg_query", "value too large"));
            }
            let mut data = vec![0u16; (bytes as usize).div_ceil(2).max(1)];
            RegGetValueW(
                HKEY_CURRENT_USER,
                &subkey,
                w!("LLMUsage"),
                RRF_RT_REG_SZ,
                None,
                Some(data.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
            .ok()
            .map_err(|e| err("reg_query", e.to_string()))?;
            let end = data.iter().position(|v| *v == 0).unwrap_or(data.len());
            String::from_utf16(&data[..end])
                .map(Some)
                .map_err(|e| err("reg_query", e.to_string()))
        }
    }

    fn write_value(subkey: &str, value: Option<&str>) -> Result<(), String> {
        let subkey = HSTRING::from(subkey);
        unsafe {
            if let Some(value) = value {
                let mut key = HKEY::default();
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    &subkey,
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut key,
                    None,
                )
                .ok()
                .map_err(|e| err("reg_write", e.to_string()))?;
                struct Key(HKEY);
                impl Drop for Key {
                    fn drop(&mut self) {
                        unsafe {
                            let _ = RegCloseKey(self.0);
                        }
                    }
                }
                let key = Key(key);
                let bytes: Vec<u8> = value
                    .encode_utf16()
                    .chain(Some(0))
                    .flat_map(u16::to_le_bytes)
                    .collect();
                RegSetValueExW(key.0, w!("LLMUsage"), None, REG_SZ, Some(&bytes))
                    .ok()
                    .map_err(|e| err("reg_write", e.to_string()))?;
            } else {
                let result = RegDeleteKeyValueW(HKEY_CURRENT_USER, &subkey, w!("LLMUsage"));
                if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
                    result.ok().map_err(|e| err("reg_write", e.to_string()))?;
                }
            }
        }
        Ok(())
    }

    pub fn auto_start_enabled() -> Result<bool, String> {
        let expected = run_value()?;
        Ok(read_value(RUN_KEY)?.is_some_and(|value| value.eq_ignore_ascii_case(&expected)))
    }

    pub fn set_auto_start(enabled: bool) -> Result<(), String> {
        let value = enabled.then(run_value).transpose()?;
        write_value(RUN_KEY, value.as_deref())
    }

    pub fn remove_owned_auto_start() -> Result<(), String> {
        let expected = run_value()?;
        if let Some(value) = read_value(RUN_KEY)? {
            if crate::installation::same_executable(&value, &expected) {
                write_value(RUN_KEY, None)?;
                if read_value(RUN_KEY)?
                    .is_some_and(|actual| crate::installation::same_executable(&actual, &expected))
                {
                    return Err(err("reg_write", "owned autostart removal not applied"));
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        #[ignore = "writes only an isolated current-user test registry key; run explicitly"]
        fn registry_roundtrip() {
            let subkey = format!(
                r"Software\LLMUsageAcceptance-{}-{}",
                std::process::id(),
                crate::scanner::now_ms()
            );
            struct Cleanup(String);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = write_value(&self.0, None);
                    unsafe {
                        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(&self.0));
                    }
                }
            }
            let _cleanup = Cleanup(subkey.clone());
            assert!(read_value(&subkey).unwrap().is_none());
            let value = r#""D:\含空格 path\LLMUsage.exe""#;
            write_value(&subkey, Some(value)).unwrap();
            assert_eq!(read_value(&subkey).unwrap().as_deref(), Some(value));
            write_value(&subkey, Some(value)).unwrap();
            write_value(&subkey, None).unwrap();
            assert!(read_value(&subkey).unwrap().is_none());
            write_value(&subkey, None).unwrap();
        }
    }
}

#[cfg(windows)]
pub(crate) fn remove_owned_auto_start() -> Result<(), String> {
    win_tasks::remove_owned_auto_start()
}

/// Native save dialog; None means the user canceled.
/// The backend writes the selected file path under the export interface rules.
#[tauri::command]
pub fn pick_save_path(default_name: String) -> Option<String> {
    rfd::FileDialog::new()
        .set_file_name(&default_name)
        .save_file()
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
pub fn system_task_status(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    #[cfg(target_family = "windows")]
    {
        let mut status = crate::system_tasks::status(&state)?;
        status["platform"] = "windows".into();
        status["auto_start"] = win_tasks::auto_start_enabled()?.into();
        Ok(status)
    }
    #[cfg(not(target_family = "windows"))]
    {
        let _ = state;
        Ok(serde_json::json!({
            "platform": std::env::consts::OS,
            "auto_start": false,
            "refresh_task": false,
            "unsupported": true,
        }))
    }
}

#[tauri::command]
pub fn set_auto_start(enabled: bool) -> Result<(), String> {
    #[cfg(target_family = "windows")]
    {
        win_tasks::set_auto_start(enabled)
    }
    #[cfg(not(target_family = "windows"))]
    {
        let _ = enabled;
        Err(err(
            "unsupported_platform",
            "auto start is Windows-only for now",
        ))
    }
}

#[tauri::command]
pub fn set_refresh_task(
    state: tauri::State<'_, Arc<AppState>>,
    install: bool,
) -> Result<(), String> {
    #[cfg(target_family = "windows")]
    {
        crate::system_tasks::set_enabled(&state, install).map_err(|e| err("system_task", e))
    }
    #[cfg(not(target_family = "windows"))]
    {
        let _ = (state, install);
        Err(err(
            "unsupported_platform",
            "background task is Windows-only for now",
        ))
    }
}

/// Usage query DTO.
#[derive(Debug, Clone, Deserialize)]
pub struct SummaryQuery {
    pub first_day: String,
    pub last_day: String,
    /// Requested grouping interval; parsed by the shared query builder.
    pub granularity: String,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub first_period: Option<String>,
    #[serde(default)]
    pub last_period: Option<String>,
}

fn build_request(
    settings: &AppSettings,
    q: &SummaryQuery,
    instances: Vec<String>,
) -> Result<SummaryRequest, String> {
    let granularity = match q.granularity.as_str() {
        "hour" => Granularity::Hour,
        "day" => Granularity::Day,
        "week" => Granularity::Week,
        "month" => Granularity::Month,
        other => {
            return Err(err(
                "invalid_granularity",
                format!("unknown granularity {other:?}"),
            ))
        }
    };
    Ok(SummaryRequest {
        timezone: settings.timezone.clone(),
        week_start: week_start_of(settings.effective_week_start())?,
        first_day: parse_date(&q.first_day)
            .map_err(|e| err("invalid_date", format!("first_day: {e}")))?,
        last_day: parse_date(&q.last_day)
            .map_err(|e| err("invalid_date", format!("last_day: {e}")))?,
        granularity,
        filters: Filters {
            agents: q.agents.clone(),
            providers: q.providers.clone(),
            models: q.models.clone(),
            quality_buckets: Vec::new(),
            instances: Some(instances),
        },
        today: {
            let cal = llm_usage_core::calendar::Calendar::new(&settings.timezone)
                .map_err(|e| err("invalid_timezone", e.to_string()))?;
            cal.today(now_ms())
                .map_err(|e| err("calendar", e.to_string()))?
        },
        retention_cutoff: None,
    })
}

/// Convert known tokens to decimal strings; preserve unknown as null.
fn opt_num(v: Option<i64>) -> Option<String> {
    v.map(|n| n.to_string())
}

fn metric_sums_dto(s: &llm_usage_core::query::MetricSums) -> serde_json::Value {
    serde_json::json!({
        "input_total_known": opt_num(s.input_total_known),
        "uncached_known": opt_num(s.uncached_known),
        "cache_read_known": opt_num(s.cache_read_known),
        "cache_write_known": opt_num(s.cache_write_known),
        "output_total_known": opt_num(s.output_total_known),
        "total_tokens_known": opt_num(s.total_tokens_known),
        "input_known_count": s.input_known_count,
        "input_unknown_count": s.input_unknown_count,
        "output_known_count": s.output_known_count,
        "output_unknown_count": s.output_unknown_count,
        "total_known_count": s.total_known_count,
        "total_unknown_count": s.total_unknown_count,
        "event_count": s.event_count,
        "call_count": s.call_count,
        "attempt_count": s.attempt_count,
        "conflict_count": s.conflict_count,
        "cache_input_ratio": s.cache_input_ratio().map(|r| r.as_f64()),
        "avg_duration_ms": opt_num(s.avg_duration_ms),
        "total_duration_ms": opt_num(s.total_duration_ms),
        "duration_sample_count": s.duration_sample_count,
    })
}

#[tauri::command]
pub async fn summary(
    state: tauri::State<'_, Arc<AppState>>,
    q: SummaryQuery,
) -> Result<serde_json::Value, String> {
    let state = Arc::clone(&state);
    let settings = state.settings.lock().unwrap().clone();
    let current_user = state.current_user.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || {
        summary_query(&state, &settings, &current_user, &q)
    })
    .await
    .map_err(|_| err("query", "query worker failed"))?
}

#[tauri::command]
pub async fn zed_thread_usage(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let state = Arc::clone(&state);
    let current_user = state.current_user.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || zed_thread_usage_query(&state, &current_user))
        .await
        .map_err(|_| err("query", "Zed thread usage query worker failed"))?
}

fn zed_thread_usage_query(
    state: &Arc<AppState>,
    current_user: &str,
) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(state);
    let rows = llm_usage_core::aggregates::recent_zed_thread_usage(&storage, current_user)
        .map_err(|e| err("db", e.to_string()))?;
    drop(storage);
    let rows: Vec<_> = rows
        .into_iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "start_ms": row.start_ms,
                "end_ms": row.end_ms,
                "input_total": opt_num(row.input_total),
                "input_uncached": opt_num(row.input_uncached),
                "input_cache_read": opt_num(row.input_cache_read),
                "input_cache_write": opt_num(row.input_cache_write),
                "output_total": opt_num(row.output_total),
                "total_tokens": opt_num(row.total_tokens),
                "observed_turns": opt_num(row.observed_turns),
            })
        })
        .collect();
    Ok(serde_json::json!({ "user_id": current_user, "rows": rows }))
}

fn summary_query(
    state: &Arc<AppState>,
    settings: &AppSettings,
    current_user: &str,
    q: &SummaryQuery,
) -> Result<serde_json::Value, String> {
    let request = build_request(settings, q, Vec::new())?;
    // Use the read-only connection pool with WAL; unavailable readers fall back to the writer.
    let storage = crate::app_state::read_conn(state);
    let instances = user_instances(&storage, current_user)?;
    let request = SummaryRequest {
        filters: Filters {
            instances: Some(instances),
            ..request.filters
        },
        ..request
    };
    let selection = match (q.first_period.as_deref(), q.last_period.as_deref()) {
        (None, None) => None,
        (Some(first), Some(last)) => Some((first, last)),
        _ => return Err(err("query", "both period bounds are required")),
    };
    let s = llm_usage_core::query::query_summary_selected(&storage, &request, selection)
        .map_err(|e| err("query", e.to_string()))?;
    let today_hourly = if request.first_day == request.today && request.last_day == request.today {
        hourly_breakdown(
            &storage,
            &settings.timezone,
            request.today,
            &request.filters,
        )
        .map_err(|e| err("query", e.to_string()))?
    } else {
        Vec::new()
    };
    drop(storage);
    Ok(serde_json::json!({
        "data_revision": s.data_revision,
        "model_alias_revision": s.model_alias_revision,
        "timezone": s.timezone,
        "periods": s.periods.iter().map(|p| serde_json::json!({
            "label": p.label,
            "start_day": p.start_day.to_string(),
            "end_day": p.end_day.to_string(),
            "in_progress": p.in_progress,
            "partial_history": p.partial_history,
            "sums": metric_sums_dto(&p.sums),
            "distinct_sessions": p.distinct_sessions,
            "active_days": p.active_days,
        })).collect::<Vec<_>>(),
        "totals": metric_sums_dto(&s.totals),
        "distinct_sessions": s.distinct_sessions,
        "active_days": s.active_days,
        "models": s.model_breakdown.iter().map(|m| serde_json::json!({
            "provider": m.provider_id,
            "model": m.model_raw,
            "display_model": m.display_model,
            "sums": metric_sums_dto(&m.sums),
        })).collect::<Vec<_>>(),
        "agents": s.agent_breakdown.iter().map(|a| serde_json::json!({
            "agent": a.agent,
            "sums": metric_sums_dto(&a.sums),
        })).collect::<Vec<_>>(),
        "today_hourly": today_hourly.iter().map(|h| serde_json::json!({
            "hour": h.hour,
            "calls": h.call_count,
            "sums": metric_sums_dto(&h.sums),
            "total_tokens": opt_num(h.total_tokens_known),
            "input_total": opt_num(h.input_total_known),
            "cache_read": opt_num(h.cache_read_known),
            "output_total": opt_num(h.output_total_known),
            "sessions": h.session_count,
            "avg_duration_ms": opt_num(h.avg_duration_ms),
        })).collect::<Vec<_>>(),
        "excluded_event_count": s.excluded_event_count,
    }))
}

#[tauri::command]
pub async fn heatmap(
    state: tauri::State<'_, Arc<AppState>>,
    q: SummaryQuery,
) -> Result<serde_json::Value, String> {
    let state = Arc::clone(&state);
    let settings = state.settings.lock().unwrap().clone();
    let current_user = state.current_user.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || {
        heatmap_query(&state, &settings, &current_user, &q)
    })
    .await
    .map_err(|_| err("query", "query worker failed"))?
}

fn heatmap_query(
    state: &Arc<AppState>,
    settings: &AppSettings,
    current_user: &str,
    q: &SummaryQuery,
) -> Result<serde_json::Value, String> {
    let mut request = build_request(settings, q, Vec::new())?;
    let storage = crate::app_state::read_conn(state);
    request.filters.instances = Some(user_instances(&storage, current_user)?);
    let cells = heatmap_cells(
        &storage,
        &settings.timezone,
        request.first_day,
        request.last_day,
        &request.filters,
    )
    .map_err(|e| err("query", e.to_string()))?;
    drop(storage);
    Ok(serde_json::json!({
        "cells": cells.iter().map(|c| serde_json::json!({
            "day": c.day,
            "weekday": c.weekday,
            "calls": c.call_count,
            "total_tokens": opt_num(c.total_tokens_known),
            "available": c.available,
            "partial": c.partial,
        })).collect::<Vec<_>>(),
    }))
}

/// Sources include registration, latest run, compatibility counts, and missing registered files.
/// Agent cleanup/compaction may remove source files while history remains in application storage.
#[tauri::command]
pub fn list_sources(state: tauri::State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(&state);
    let mut stmt = storage
        .conn()
        .prepare(
            "SELECT s.instance_id, s.agent, s.format, s.health, s.enabled, s.origin_host_id,
                    s.user_id,
                    (SELECT e.rule_kind FROM extraction_schedules e
                     WHERE e.schedule_id = 'source:' || s.instance_id AND e.enabled = 1) AS sched_kind,
                    (SELECT e.interval_seconds FROM extraction_schedules e
                     WHERE e.schedule_id = 'source:' || s.instance_id AND e.enabled = 1) AS sched_interval,
                    (SELECT e.time_of_day FROM extraction_schedules e
                     WHERE e.schedule_id = 'source:' || s.instance_id AND e.enabled = 1) AS sched_time,
                    (SELECT e.weekday FROM extraction_schedules e
                     WHERE e.schedule_id = 'source:' || s.instance_id AND e.enabled = 1) AS sched_weekday,
                    (SELECT e.next_due_at_ms FROM extraction_schedules e
                     WHERE e.schedule_id = 'source:' || s.instance_id AND e.enabled = 1) AS sched_next_due,
                    (SELECT MAX(finished_ms) FROM ingest_runs r
                     WHERE r.instance_id = s.instance_id AND r.status = 'succeeded') AS last_ok_ms,
                    (SELECT COUNT(*) FROM source_files f WHERE f.instance_id = s.instance_id
                     AND f.status = 'active_compat') AS compat_files,
                    (SELECT COUNT(*) FROM source_files f WHERE f.instance_id = s.instance_id
                     AND f.status = 'degraded') AS degraded_files,
                    (SELECT COUNT(*) FROM source_files f WHERE f.instance_id = s.instance_id
                     AND f.status = 'unsupported') AS unsupported_files,
                    (SELECT COUNT(*) FROM source_files f WHERE f.instance_id = s.instance_id
                     AND f.status = 'incompatible') AS incompatible_files,
                    s.location_hint,
                    (SELECT e.tz FROM extraction_schedules e
                     WHERE e.schedule_id = 'source:' || s.instance_id AND e.enabled = 1)
             FROM source_instances s WHERE s.health != 'not_applicable' ORDER BY s.agent, s.instance_id",
        )
        .map_err(|e| err("db", e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(serde_json::json!({
                "instance_id": r.get::<_, String>(0)?,
                "agent": r.get::<_, String>(1)?,
                "format": r.get::<_, Option<String>>(2)?,
                "health": r.get::<_, String>(3)?,
                "enabled": r.get::<_, i64>(4)? != 0,
                "origin_host_id": r.get::<_, String>(5)?,
                "user_id": r.get::<_, String>(6)?,
                "last_success_ms": r.get::<_, Option<i64>>(12)?,
                "compat_files": r.get::<_, i64>(13)?,
                "degraded_files": r.get::<_, i64>(14)?,
                "unsupported_files": r.get::<_, i64>(15)?,
                "incompatible_files": r.get::<_, i64>(16)?,
                "available": r.get::<_, Option<String>>(17)?.and_then(|path| std::path::Path::new(&path).try_exists().ok()),
                "schedule": match r.get::<_, Option<String>>(7)? {
                    Some(kind) => serde_json::json!({
                        "kind": kind,
                        "intervalSeconds": r.get::<_, Option<i64>>(8)?,
                        "timeOfDay": r.get::<_, Option<String>>(9)?,
                        "weekday": r.get::<_, Option<i64>>(10)?,
                        "nextDueMs": r.get::<_, Option<i64>>(11)?,
                        "timezone": r.get::<_, String>(18)?,
                    }),
                    None => serde_json::Value::Null,
                },
            }))
        })
        .map_err(|e| err("db", e.to_string()))?;
    let mut sources: Vec<serde_json::Value> = rows
        .collect::<Result<_, _>>()
        .map_err(|e| err("db", e.to_string()))?;
    drop(stmt);
    for source in &mut sources {
        if !source["schedule"].is_null() {
            let instance = source["instance_id"].as_str().unwrap_or_default();
            if let Some(rule) = llm_usage_core::schedules::source_schedule(&storage, instance)
                .map_err(|e| err("db", e.to_string()))?
            {
                source["schedule"]["previewMs"] = serde_json::json!(
                    llm_usage_core::schedules::preview_due_ms(&rule, now_ms(), &rule.tz)
                );
            }
        }
    }
    // Check disk files per instance and report missing counts without changing source state.
    for s in sources.iter_mut() {
        let instance = s["instance_id"].as_str().unwrap_or("").to_string();
        let mut stmt = storage
            .conn()
            .prepare("SELECT file_id FROM source_files WHERE instance_id = ?1")
            .map_err(|e| err("db", e.to_string()))?;
        let files = stmt
            .query_map(rusqlite::params![instance], |r| r.get::<_, String>(0))
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
            .map_err(|e| err("db", e.to_string()))?;
        let missing = files
            .iter()
            .filter(|f| matches!(std::path::Path::new(f.as_str()).try_exists(), Ok(false)))
            .count();
        s["missing_files"] = serde_json::json!(missing);
    }
    Ok(serde_json::json!({ "sources": sources }))
}

/// Enable/disable a source; automatic collection skips disabled instances.
#[tauri::command]
pub fn set_source_enabled(
    state: tauri::State<'_, Arc<AppState>>,
    instance_id: String,
    enabled: bool,
) -> Result<(), String> {
    let storage = state.storage.lock().unwrap();
    storage
        .conn()
        .execute(
            "UPDATE source_instances SET enabled = ?2, updated_at_ms = ?3 WHERE instance_id = ?1",
            rusqlite::params![instance_id, enabled as i64, now_ms()],
        )
        .map_err(|e| err("db", e.to_string()))?;
    let mut disabled = state.disabled_during_scan.lock().unwrap();
    if enabled {
        disabled.remove(&instance_id);
    } else {
        disabled.insert(instance_id);
    }
    Ok(())
}

/// Set a per-source schedule; None deletes the custom rule and restores global timing.
/// Intervals 15s-24h or daily/weekly local times keep a separately persisted timezone.
#[tauri::command]
pub fn set_source_schedule(
    state: tauri::State<'_, Arc<AppState>>,
    instance_id: String,
    rule: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let tz = state.settings.lock().unwrap().timezone.clone();
    let storage_lock = state.storage.lock().unwrap();
    let now = now_ms();
    match rule {
        None => {
            llm_usage_core::schedules::delete_source_schedule(&storage_lock, &instance_id)
                .map_err(|e| err("db", e.to_string()))?;
        }
        Some(value) => {
            let previous = llm_usage_core::schedules::source_schedule(&storage_lock, &instance_id)
                .map_err(|e| err("db", e.to_string()))?;
            let parsed = llm_usage_core::schedules::SourceScheduleRule {
                instance_id: instance_id.clone(),
                rule_kind: value
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                interval_seconds: value.get("intervalSeconds").and_then(|v| v.as_i64()),
                time_of_day: value
                    .get("timeOfDay")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                weekday: value.get("weekday").and_then(|v| v.as_i64()),
                tz: value
                    .get("timezone")
                    .and_then(|v| v.as_str())
                    .filter(|v| !v.trim().is_empty())
                    .map(str::to_string)
                    .or_else(|| previous.map(|r| r.tz))
                    .unwrap_or_else(|| tz.clone()),
                enabled: true,
            };
            llm_usage_core::schedules::upsert_source_schedule(&storage_lock, &parsed, now, &tz)
                .map_err(|e| err("db", e.to_string()))?;
        }
    }
    // Read back the saved schedule, including nextDue for the UI.
    let current = llm_usage_core::schedules::source_schedule(&storage_lock, &instance_id)
        .map_err(|e| err("db", e.to_string()))?;
    let next_due: Option<i64> = storage_lock
        .conn()
        .query_row(
            "SELECT next_due_at_ms FROM extraction_schedules WHERE schedule_id = ?1",
            [format!("source:{instance_id}")],
            |r| r.get(0),
        )
        .unwrap_or(None);
    Ok(serde_json::json!({
        "instanceId": instance_id,
        "schedule": current.as_ref().map(|r| serde_json::json!({
            "kind": r.rule_kind,
            "intervalSeconds": r.interval_seconds,
            "timeOfDay": r.time_of_day,
            "weekday": r.weekday,
            "enabled": r.enabled,
            "timezone": r.tz,
            "previewMs": llm_usage_core::schedules::preview_due_ms(r, now, &tz),
        })),
        "nextDueMs": next_due,
    }))
}

/// Request a manual refresh; merge it with an already running refresh.
/// Collect on a background thread so long scans do not block the GUI event loop.
/// The top bar polls state.refresh for progress.
#[tauri::command]
pub fn refresh_sources(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let already = {
        let mut refresh = state.refresh.lock().unwrap();
        if refresh.running {
            refresh.pending_manual = true;
        }
        refresh.running
    };
    if !already {
        let state = state.inner().clone();
        std::thread::spawn(move || {
            run_refresh(&state, TriggerKind::Manual);
        });
    }
    let refresh = state.refresh.lock().unwrap();
    Ok(serde_json::json!({
        // The initial started value is optimistic; run_refresh merges concurrent triggers.
        "started": !already,
        "running": refresh.running || !already,
        "last_finished_ms": refresh.last_finished_ms,
    }))
}

#[tauri::command]
pub fn refresh_status(state: tauri::State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(&*state.refresh.lock().unwrap())
        .map_err(|e| err("serialize", e.to_string()))?;
    let storage = crate::app_state::read_conn(&state);
    value["model_alias_revision"] = llm_usage_core::model_aliases::revision(&storage).into();
    value["data_revision"] = storage
        .data_revision()
        .map_err(|e| err("db", e.to_string()))?
        .into();
    Ok(value)
}

#[tauri::command]
pub fn get_settings(state: tauri::State<'_, Arc<AppState>>) -> Result<AppSettings, String> {
    Ok(state.settings.lock().unwrap().clone())
}

#[tauri::command]
pub async fn set_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    settings: AppSettings,
) -> Result<(), String> {
    let state = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        apply_settings(&app, &state, settings)?;
        crate::model_alias_refresh::maybe_auto_refresh(&state, false);
        Ok(())
    })
    .await
    .map_err(|_| err("settings_save_failed", "settings worker failed"))?
}

fn apply_settings(
    app: &tauri::AppHandle,
    state: &AppState,
    mut settings: AppSettings,
) -> Result<(), String> {
    settings
        .budget
        .validate()
        .map_err(|e| err("invalid_budget", e.to_string()))?;
    // Telemetry setup owns receiver lifecycle. Saving an older settings form
    // must not disable the receiver when changing unrelated preferences.
    if let Some(w) = settings.week_start {
        week_start_of(w)?;
    }
    // Validate retention tiers using the core rules.
    llm_usage_core::retention_tiered::TieredRetentionPolicy {
        events_days: settings.retention.events_days,
        hourly_days: settings.retention.hourly_days,
        daily_days: settings.retention.daily_days,
        weekly_days: settings.retention.weekly_days,
        monthly_days: settings.retention.monthly_days,
        yearly_days: settings.retention.yearly_days,
    }
    .validate()
    .map_err(|e| err("invalid_retention", e.to_string()))?;
    if settings.timezone != "UTC" {
        llm_usage_core::calendar::Calendar::new(&settings.timezone).map_err(|_| {
            err(
                "invalid_timezone",
                format!("unknown timezone {:?}", settings.timezone),
            )
        })?;
    }
    // Validate provider defaults after trimming and restrict cache TTL to 5/60 minutes.
    for d in &settings.pricing.provider_defaults {
        for (name, value) in [
            ("provider_id", &d.provider_id),
            ("region", &d.region),
            ("channel", &d.channel),
        ] {
            if value.trim().is_empty() {
                return Err(err(
                    "invalid_pricing",
                    format!("provider default {name} is empty"),
                ));
            }
        }
        if let Some(ttl) = d.cache_ttl_minutes {
            if ttl != llm_usage_core::pricing::CACHE_TTL_5M_MINUTES
                && ttl != llm_usage_core::pricing::CACHE_TTL_1H_MINUTES
            {
                return Err(err(
                    "invalid_pricing",
                    format!("cache TTL must be 5 or 60 minutes, got {ttl}"),
                ));
            }
        }
    }
    // Online price-cache TTL must be within 1-365 days.
    if !(1..=365).contains(&settings.model_aliases.cache_ttl_days) {
        return Err(err("invalid_model_aliases", "model_alias_ttl"));
    }
    if settings.pricing.online_cache_ttl_days < crate::price_refresh::MIN_TTL_DAYS
        || settings.pricing.online_cache_ttl_days > crate::price_refresh::MAX_TTL_DAYS
    {
        return Err(err(
            "invalid_pricing",
            format!(
                "online cache TTL must be {}–{} days, got {}",
                crate::price_refresh::MIN_TTL_DAYS,
                crate::price_refresh::MAX_TTL_DAYS,
                settings.pricing.online_cache_ttl_days
            ),
        ));
    }
    let _pause = (!crate::power::automatic_allowed(
        settings.refresh_interval_secs,
        settings.pause_on_battery_saver,
        crate::power::battery_saver(),
    ))
    .then(|| crate::power::PauseIntent::new(&state.automatic_pause_requests));
    {
        let storage = state.storage.lock().unwrap();
        let mut live = state.settings.lock().unwrap();
        settings.otel_receiver_enabled = live.otel_receiver_enabled;
        settings.otel_receiver_port = live.otel_receiver_port;
        // Rebuild retained event days for a changed statistics timezone, skipping sealed days.
        let old_tz = live.timezone.clone();
        if old_tz != settings.timezone {
            crate::app_state::repair_tz_partitions(&storage, &settings.timezone, true)?;
        }
        save_settings(&storage, &settings)?;
        *live = settings.clone();
        log_operation(&storage, "settings_changed", "user settings updated");
    }
    crate::tray::apply(app, &settings)
        .map_err(|error| err("tray_apply_failed", error.to_string()))?;
    Ok(())
}

#[tauri::command]
pub fn app_info(state: tauri::State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let storage = state.storage.lock().unwrap();
    let revision = storage
        .data_revision()
        .map_err(|e| err("db", e.to_string()))?;
    let schema = storage
        .schema_version()
        .map_err(|e| err("db", e.to_string()))?;
    drop(storage);
    Ok(serde_json::json!({
        "schema_version": schema,
        "data_revision": revision,
        "db_path": state.db_path.to_string_lossy(),
        "host_id": state.host_id.lock().unwrap().clone(),
        "exchange_format_version": EXCHANGE_FORMAT_VERSION,
        "scheduler_wakeups": state.scheduler_wakeups.load(std::sync::atomic::Ordering::Relaxed),
    }))
}

/// Latest generic quota_history snapshots; None selects all Agents.
/// Preserve native quota units separately from observed token usage.
#[tauri::command]
pub fn quota_summary(
    state: tauri::State<'_, Arc<AppState>>,
    agent: Option<String>,
) -> Result<serde_json::Value, String> {
    let storage = state.storage.lock().unwrap();
    let latest = llm_usage_core::quota_history::latest(&storage, agent.as_deref())
        .map_err(|e| err("db", e.to_string()))?;
    let quotas: Vec<serde_json::Value> = latest
        .iter()
        .map(|q| {
            serde_json::json!({
                "agent": q.agent,
                "quota_id": q.quota_id,
                "kind": q.kind,
                "unit": q.unit,
                "limit_value": q.limit_value,
                "used": q.used,
                "remaining": q.remaining,
                "percent_remaining": q.percent_remaining,
                "locality_verified": q.locality_verified,
                "observed_at_ms": q.observed_at_ms,
            })
        })
        .collect();
    Ok(serde_json::json!({ "quotas": quotas }))
}

/// Daily usage of one Agent/quota ID in its native request or quota unit.
#[tauri::command]
pub fn quota_series(
    state: tauri::State<'_, Arc<AppState>>,
    agent: String,
    quota_id: String,
) -> Result<serde_json::Value, String> {
    let timezone = state.settings.lock().unwrap().timezone.clone();
    let storage = state.storage.lock().unwrap();
    let series =
        llm_usage_core::quota_history::daily_series(&storage, &agent, &quota_id, &timezone)
            .map_err(|e| err("db", e.to_string()))?;
    let points: Vec<serde_json::Value> = series
        .iter()
        .map(|p| {
            serde_json::json!({
                "local_day": p.local_day,
                "used": p.used,
                "remaining": p.remaining,
                "limit_value": p.limit_value,
            })
        })
        .collect();
    Ok(serde_json::json!({ "agent": agent, "quota_id": quota_id, "points": points }))
}

/// Export presentation summary CSV or versioned record exchange JSON.
/// No target_dir uses application exports/; return the full written path.
/// Prefix CSV cells beginning =, +, -, or @ with an apostrophe to prevent formula execution.
#[tauri::command]
pub fn export_data(
    state: tauri::State<'_, Arc<AppState>>,
    kind: String,
    target_dir: Option<String>,
    q: SummaryQuery,
    user_filter: Option<String>,
    host_filter: Option<String>,
) -> Result<serde_json::Value, String> {
    let settings = state.settings.lock().unwrap().clone();
    let request = build_request(&settings, &q, Vec::new())?;
    let dir = match target_dir {
        Some(d) => std::path::PathBuf::from(d),
        None => state
            .db_path
            .parent()
            .ok_or_else(|| err("path", "missing application data directory"))?
            .join("exports"),
    };
    std::fs::create_dir_all(&dir).map_err(|e| err("io", e.to_string()))?;
    match kind.as_str() {
        "summary-csv" => {
            let storage = crate::app_state::read_conn(&state);
            let s = query_summary(&storage, &request).map_err(|e| err("query", e.to_string()))?;
            drop(storage);
            let path = dir.join(format!("usage-{}-{}.csv", q.first_day, q.last_day));
            let mut w = std::io::BufWriter::new(
                std::fs::File::create(&path).map_err(|e| err("io", e.to_string()))?,
            );
            let guard = |v: &str| -> String {
                if v.starts_with('=')
                    || v.starts_with('+')
                    || v.starts_with('-')
                    || v.starts_with('@')
                {
                    format!("'{v}")
                } else {
                    v.to_string()
                }
            };
            writeln!(
                w,
                "period,start_day,end_day,in_progress,partial_history,calls,input_total_known,cache_read_known,output_total_known,total_tokens_known,unknown_token_fields"
            )
            .map_err(|e| err("io", e.to_string()))?;
            for p in &s.periods {
                writeln!(
                    w,
                    "{},{},{},{},{},{},{},{},{},{},{}",
                    guard(&p.label),
                    p.start_day,
                    p.end_day,
                    p.in_progress,
                    p.partial_history,
                    p.sums.call_count,
                    p.sums
                        .input_total_known
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    p.sums
                        .cache_read_known
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    p.sums
                        .output_total_known
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    p.sums
                        .total_tokens_known
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    p.sums.input_unknown_count + p.sums.output_unknown_count,
                )
                .map_err(|e| err("io", e.to_string()))?;
            }
            w.flush().map_err(|e| err("io", e.to_string()))?;
            {
                let writer = state.storage.lock().unwrap();
                log_operation(
                    &writer,
                    "export_completed",
                    &format!("exported {kind} to {path:?}"),
                );
            }
            Ok(serde_json::json!({ "path": path.to_string_lossy(), "kind": kind }))
        }
        "exchange" | "details" => {
            let storage = crate::app_state::read_conn(&state);
            // Filter exports by user/host, defaulting to the current user and local host.
            let instances: Vec<String> = {
                let mut sql = String::from("SELECT instance_id FROM source_instances WHERE 1=1");
                let mut vals: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(user) = &user_filter {
                    vals.push(user.clone().into());
                    sql.push_str(&format!(" AND user_id = ?{}", vals.len()));
                }
                if let Some(host) = &host_filter {
                    vals.push(host.clone().into());
                    sql.push_str(&format!(" AND origin_host_id = ?{}", vals.len()));
                }
                storage
                    .conn()
                    .prepare(&sql)
                    .and_then(|mut stmt| {
                        let rows =
                            stmt.query_map(rusqlite::params_from_iter(vals), |r| r.get(0))?;
                        rows.collect::<Result<Vec<String>, _>>()
                    })
                    .map_err(|e| err("db", e.to_string()))?
            };
            let export_request = ExportRequest {
                timezone: settings.timezone.clone(),
                from_ms: 0,
                to_ms: now_ms() + 86_400_000,
                instances: Some(instances),
                redact_hostnames: true,
                kind: ExchangeKind::FullSnapshot,
                batch_id: format!("export-{}", now_ms()),
            };
            let bytes = if kind == "details" {
                let export = llm_usage_core::detail_exchange::build_details(
                    &storage,
                    &export_request,
                    now_ms(),
                )
                .map_err(|e| err("export", e.to_string()))?;
                serde_json::to_vec_pretty(&export).map_err(|e| err("serialize", e.to_string()))?
            } else {
                let export = build_aggregate_export(&storage, &export_request, now_ms())
                    .map_err(|e| err("export", e.to_string()))?;
                serde_json::to_vec_pretty(&export).map_err(|e| err("serialize", e.to_string()))?
            };
            drop(storage);
            if bytes.len() > 64 * 1024 * 1024 {
                return Err(err("export", "exchange file exceeds 64 MiB"));
            }
            let path = dir.join(format!("{kind}-{}.json", now_ms()));
            std::fs::write(&path, bytes).map_err(|e| err("io", e.to_string()))?;
            Ok(serde_json::json!({ "path": path.to_string_lossy(), "kind": kind }))
        }
        other => Err(err(
            "invalid_kind",
            format!("unknown export kind {other:?}"),
        )),
    }
}

/// Reload settings from application storage for import/backfill tooling and tests.
#[allow(dead_code)]
#[tauri::command]
pub fn reload_settings(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
    let storage = state.storage.lock().unwrap();
    let s = load_settings(&storage);
    drop(storage);
    *state.settings.lock().unwrap() = s;
    Ok(())
}

// Multiuser v6 and import/archive commands.

#[tauri::command]
pub fn list_users(state: tauri::State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(&state);
    let mut stmt = storage
        .conn()
        .prepare("SELECT user_id, name, created_at_ms FROM users ORDER BY user_id")
        .map_err(|e| err("db", e.to_string()))?;
    let users: Vec<serde_json::Value> = stmt
        .query_map([], |r| {
            Ok(serde_json::json!({
                "user_id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "created_at_ms": r.get::<_, i64>(2)?,
            }))
        })
        .map_err(|e| err("db", e.to_string()))?
        .collect::<Result<_, _>>()
        .map_err(|e| err("db", e.to_string()))?;
    let current = state.current_user.lock().unwrap().clone();
    Ok(serde_json::json!({ "users": users, "current": current }))
}

/// Create a statistics user and optionally switch to it.
#[tauri::command]
pub fn create_user(
    state: tauri::State<'_, Arc<AppState>>,
    name: String,
    switch: bool,
) -> Result<serde_json::Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(err("invalid_user", "name is empty"));
    }
    let user_id;
    {
        let storage = state.storage.lock().unwrap();
        user_id = insert_user(&storage, name, crate::scanner::now_ms())?;
        if switch {
            set_current_user_locked(&storage, &user_id)?;
        }
    }
    if switch {
        *state.current_user.lock().unwrap() = user_id.clone();
    }
    Ok(serde_json::json!({ "user_id": user_id }))
}

/// Persist the current statistics user in settings.current_user.
#[tauri::command]
pub fn set_current_user(
    state: tauri::State<'_, Arc<AppState>>,
    user_id: String,
) -> Result<(), String> {
    {
        let storage = state.storage.lock().unwrap();
        let exists: bool = storage
            .conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM users WHERE user_id = ?1)",
                [&user_id],
                |r| r.get(0),
            )
            .map_err(|e| err("db", e.to_string()))?;
        if !exists {
            return Err(err("unknown_user", format!("user {user_id:?} not found")));
        }
        set_current_user_locked(&storage, &user_id)?;
    }
    *state.current_user.lock().unwrap() = user_id;
    Ok(())
}

fn set_current_user_locked(
    storage: &llm_usage_core::storage::Storage,
    user_id: &str,
) -> Result<(), String> {
    storage
        .conn()
        .execute(
            "INSERT INTO settings (key, value, schema_version, updated_at_ms)
             VALUES ('current_user', ?1, 1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
            rusqlite::params![user_id, crate::scanner::now_ms()],
        )
        .map_err(|e| err("db", e.to_string()))?;
    Ok(())
}

/// Assign a source instance to the selected statistics user.
#[tauri::command]
pub fn assign_source_user(
    state: tauri::State<'_, Arc<AppState>>,
    instance_id: String,
    user_id: String,
) -> Result<(), String> {
    let storage = state.storage.lock().unwrap();
    storage
        .conn()
        .execute(
            "UPDATE source_instances SET user_id = ?2, updated_at_ms = ?3 WHERE instance_id = ?1",
            rusqlite::params![instance_id, user_id, crate::scanner::now_ms()],
        )
        .map_err(|e| err("db", e.to_string()))?;
    Ok(())
}

/// Import record/aggregate exchange data using the M1a merge rules.
#[tauri::command]
pub fn import_exchange(
    state: tauri::State<'_, Arc<AppState>>,
    path: String,
) -> Result<serde_json::Value, String> {
    let bytes = read_exchange(&path)?;
    let pricing = state.settings.lock().unwrap().pricing.clone();
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| err("parse", e.to_string()))?;
    let storage = state.storage.lock().unwrap();
    if value.get("format_version").and_then(|v| v.as_str())
        == Some(llm_usage_core::detail_exchange::FORMAT)
    {
        let package = serde_json::from_value(value).map_err(|e| err("parse", e.to_string()))?;
        let options = pricing.estimate_options();
        let outcome = llm_usage_core::detail_exchange::import_details_with_pricing(
            &storage,
            &package,
            now_ms(),
            pricing.enabled.then_some(&options),
        )
        .map_err(|e| err("import", e.to_string()))?;
        return serde_json::to_value(outcome).map_err(|e| err("serialize", e.to_string()));
    }
    let export = serde_json::from_value(value).map_err(|e| err("parse", e.to_string()))?;
    let outcome = llm_usage_core::exchange_import::import_aggregate(
        &storage,
        &export,
        crate::scanner::now_ms(),
    )
    .map_err(|e| err("import", e.to_string()))?;
    serde_json::to_value(&outcome).map_err(|e| err("serialize", e.to_string()))
}

fn read_exchange(path: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| err("io", e.to_string()))?;
    let mut bytes = Vec::new();
    file.take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| err("io", e.to_string()))?;
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(err("import", "exchange package exceeds 64 MiB"));
    }
    Ok(bytes)
}

#[tauri::command]
pub fn preview_exchange(path: String) -> Result<serde_json::Value, String> {
    let value: serde_json::Value =
        serde_json::from_slice(&read_exchange(&path)?).map_err(|e| err("parse", e.to_string()))?;
    let (archive, details, cumulative) = if value.get("format_version").and_then(|v| v.as_str())
        == Some(llm_usage_core::detail_exchange::FORMAT)
    {
        let package: llm_usage_core::detail_exchange::DetailExchange =
            serde_json::from_value(value).map_err(|e| err("parse", e.to_string()))?;
        (
            package.archive,
            package.details.len(),
            package.cumulative.len(),
        )
    } else {
        let package: llm_usage_core::exchange::ExchangeExport =
            serde_json::from_value(value).map_err(|e| err("parse", e.to_string()))?;
        (package, 0, 0)
    };
    if archive.format_version != EXCHANGE_FORMAT_VERSION {
        return Err(err("import", "unsupported exchange format"));
    }
    Ok(
        serde_json::json!({"sources":archive.sources.len(),"details":details,"cumulative":cumulative,"daily":archive.daily_partitions.len(),"timezone":archive.timezone}),
    )
}

#[tauri::command]
pub async fn budget_status(
    state: tauri::State<'_, Arc<AppState>>,
    claim: bool,
    expected_user: Option<String>,
) -> Result<serde_json::Value, String> {
    let state = Arc::clone(&state);
    let settings = state.settings.lock().unwrap().clone();
    let user = state.current_user.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let storage = state.storage.lock().unwrap();
        if expected_user
            .as_ref()
            .is_some_and(|expected| expected != &user)
            || *state.current_user.lock().unwrap() != user
        {
            return Err(err("budget", "current user changed; retry"));
        }
        let request = llm_usage_core::budgets::BudgetRequest {
            settings: &settings.budget,
            timezone: &settings.timezone,
            user_id: &user,
            instances: user_instances(&storage, &user)?,
            now_ms: now_ms(),
            pricing_enabled: settings.pricing.enabled,
            price_options: settings.pricing.estimate_options(),
        };
        let status = if claim {
            llm_usage_core::budgets::claim(&storage, &request)
        } else {
            llm_usage_core::budgets::evaluate(&storage, &request)
        }
        .map_err(|e| err("budget", e.to_string()))?;
        serde_json::to_value(status).map_err(|e| err("serialize", e.to_string()))
    })
    .await
    .map_err(|_| err("budget", "budget worker failed"))?
}

/// Counts per retention tier and database bytes, including WAL.
#[tauri::command]
pub fn storage_stats(state: tauri::State<'_, Arc<AppState>>) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(&state);
    let count = |table: &str| -> i64 {
        storage
            .conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or(0)
    };
    let db_bytes: i64 = storage
        .conn()
        .query_row(
            "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let wal = std::fs::metadata(format!("{}-wal", state.db_path.display()))
        .map(|m| m.len())
        .unwrap_or(0);
    Ok(serde_json::json!({
        "events": count("usage_events"),
        "hourly": count("hourly_usage"),
        "daily": count("daily_usage"),
        "period": count("period_usage"),
        "diagnostics": count("diagnostics"),
        "db_bytes": db_bytes,
        "wal_bytes": wal,
    }))
}

/// Run tiered retention once using the smaller of configured days and days_before.
#[tauri::command]
pub async fn manual_cleanup(
    state: tauri::State<'_, Arc<AppState>>,
    days_before: u32,
) -> Result<serde_json::Value, String> {
    if days_before < 1 {
        return Err(err("invalid_days", "days_before must be >= 1"));
    }
    if !state.cleanup_control.begin() {
        return Err(err(
            "cleanup_busy",
            "a cleanup operation is already running",
        ));
    }
    state
        .clear_job_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _run = CleanupRun(&state);
        let result = run_manual_cleanup(&state, days_before);
        if state.cleanup_control.is_cancelled() {
            Err(err("operation_cancelled", "cleanup cancelled"))
        } else {
            result
        }
    })
    .await
    .map_err(|e| err("cleanup", e.to_string()))?
}

/// Cancellation never waits for the database mutex held by cleanup.
#[tauri::command]
pub fn cancel_cleanup(state: tauri::State<'_, Arc<AppState>>) -> bool {
    state.cleanup_control.cancel()
}

#[derive(serde::Serialize)]
pub struct ZedRecollectSource {
    instance_id: String,
    location: String,
}

#[derive(serde::Serialize)]
pub struct ZedRecollectPreview {
    window: RecollectWindow,
    sources: Vec<ZedRecollectSource>,
}

fn zed_recollect_scope(
    state: &AppState,
    storage: &llm_usage_core::storage::Storage,
    settings: &AppSettings,
    now: i64,
    range: &RecollectRange,
) -> Result<ZedRecollectPreview, String> {
    let user = state.current_user.lock().unwrap().clone();
    let host = state.host_id.lock().unwrap().clone();
    let window = range
        .window(&settings.timezone, now, settings.retention.events_days)
        .map_err(|e| err("zed_recollect_invalid_range", e.to_string()))?;
    let sources = storage
        .conn()
        .prepare(
            "SELECT instance_id, COALESCE(location_hint, instance_id) FROM source_instances
         WHERE user_id=?1 AND origin_host_id=?2 AND agent='zed' AND enabled=1
           AND locality_basis='local_filesystem' AND attribution_status='verified'
         ORDER BY instance_id",
        )
        .and_then(|mut stmt| {
            stmt.query_map(rusqlite::params![user, host], |row| {
                Ok(ZedRecollectSource {
                    instance_id: row.get(0)?,
                    location: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| err("db", e.to_string()))?;
    Ok(ZedRecollectPreview { window, sources })
}

#[tauri::command]
pub fn zed_recollect_preview(
    state: tauri::State<'_, Arc<AppState>>,
    range: RecollectRange,
) -> Result<ZedRecollectPreview, String> {
    let settings = state.settings.lock().unwrap().clone();
    let storage = crate::app_state::read_conn(&state);
    zed_recollect_scope(&state, &storage, &settings, now_ms(), &range)
}

#[tauri::command]
pub async fn zed_recollect(
    state: tauri::State<'_, Arc<AppState>>,
    range: RecollectRange,
    instance_id: String,
    window: RecollectWindow,
) -> Result<RecollectOutcome, String> {
    use std::sync::atomic::Ordering;
    if !state.cleanup_control.begin() {
        return Err(err(
            "cleanup_busy",
            "a cleanup operation is already running",
        ));
    }
    state.clear_job_running.store(true, Ordering::SeqCst);
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _run = CleanupRun(&state);
        let result = run_zed_recollect(&state, &range, &instance_id, &window);
        if state.cleanup_control.is_cancelled() {
            Err(err("operation_cancelled", "recollection cancelled"))
        } else {
            result
        }
    })
    .await
    .map_err(|e| err("zed_recollect", e.to_string()))?
}

fn run_zed_recollect(
    state: &AppState,
    range: &RecollectRange,
    instance: &str,
    window: &RecollectWindow,
) -> Result<RecollectOutcome, String> {
    let control = &state.cleanup_control;
    while state.refresh.lock().unwrap().running {
        control
            .check()
            .map_err(|e| err("zed_recollect", e.to_string()))?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let check_scope = |storage: &llm_usage_core::storage::Storage, settings: &AppSettings, now| {
        let scope = zed_recollect_scope(state, storage, settings, now, range)?;
        if scope.window != *window || !scope.sources.iter().any(|s| s.instance_id == instance) {
            return Err(err(
                "zed_recollect_scope_changed",
                "recollection scope changed",
            ));
        }
        Ok(())
    };
    let settings = state.settings.lock().unwrap().clone();
    {
        let storage = crate::app_state::read_conn(state);
        check_scope(&storage, &settings, now_ms())?;
    }
    let scope_control = Arc::clone(control);
    let _scan_control = llm_usage_core::adapters::run_policy::enter(
        Some(std::time::Instant::now() + std::time::Duration::from_secs(120)),
        Some(Arc::new(move || !scope_control.is_cancelled())),
    );
    let context =
        crate::scanner::discover_context(settings.manual_roots.clone(), settings.manual_roots_only);
    let scan = read_zed_source(&context, instance, now_ms())
        .map_err(|e| err("zed_recollect_source", e.to_string()))?;
    let storage = state.storage.lock().unwrap();
    let current = state.settings.lock().unwrap().clone();
    let now = now_ms();
    check_scope(&storage, &current, now)?;
    if current.manual_roots != settings.manual_roots
        || current.manual_roots_only != settings.manual_roots_only
    {
        return Err(err(
            "zed_recollect_scope_changed",
            "source discovery settings changed",
        ));
    }
    let _sql = control
        .install(storage.conn())
        .map_err(|e| err("zed_recollect", e.to_string()))?;
    replace_zed_window(
        &storage,
        instance,
        window,
        current.retention.hourly_days,
        now,
        scan,
        control,
    )
    .map_err(|e| err("zed_recollect", e.to_string()))
}

struct CleanupRun<'a>(&'a AppState);
impl Drop for CleanupRun<'_> {
    fn drop(&mut self) {
        self.0
            .clear_job_running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.0.cleanup_control.finish();
    }
}

fn run_manual_cleanup(
    state: &Arc<AppState>,
    days_before: u32,
) -> Result<serde_json::Value, String> {
    let timezone = state.settings.lock().unwrap().timezone.clone();
    let storage = state.storage.lock().unwrap();
    let sql = state
        .cleanup_control
        .install(storage.conn())
        .map_err(|e| err("cleanup", e.to_string()))?;
    state
        .cleanup_control
        .check()
        .map_err(|e| err("operation_cancelled", e.to_string()))?;
    crate::db_backup::consistent_backup(
        storage.conn(),
        &state.db_path,
        "llm-usage-backup",
        now_ms(),
    )?;
    let outcome = llm_usage_core::retention_tiered::enforce_tiered_retention_controlled(
        &storage,
        &timezone,
        crate::scanner::now_ms(),
        &llm_usage_core::retention_tiered::TieredRetentionPolicy {
            events_days: days_before,
            hourly_days: days_before,
            daily_days: days_before,
            weekly_days: days_before,
            monthly_days: days_before,
            yearly_days: Some(days_before),
        },
        Some(&state.cleanup_control),
    )
    .map_err(|e| err("cleanup", e.to_string()))?;
    drop(sql);
    log_operation(
        &storage,
        "manual_cleanup",
        &format!(
            "cleaned data older than {days_before} days: {} events, {} daily rows pruned",
            outcome.deleted_events, outcome.deleted_daily_rows
        ),
    );
    Ok(serde_json::json!({
        "deleted_events": outcome.deleted_events,
        "deleted_hourly_rows": outcome.deleted_hourly_rows,
        "deleted_daily_rows": outcome.deleted_daily_rows,
        "deleted_period_rows": outcome.deleted_period_rows,
        "materialized_period_rows": outcome.materialized_period_rows,
    }))
}

/// Native import-file selection dialog.
#[tauri::command]
pub fn pick_open_path(extension: String) -> Option<String> {
    rfd::FileDialog::new()
        .add_filter("LLMUsage export", &[&extension])
        .pick_file()
        .map(|p| p.to_string_lossy().to_string())
}

/// Preview event count and registered source files no longer on disk before clearing.
/// Cleared history cannot be recollected from absent sources; see the 2026-09-27 ZCode analysis.
#[tauri::command]
pub fn clear_all_preview(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(&state);
    let event_count: i64 = storage
        .conn()
        .query_row("SELECT COUNT(*) FROM usage_events", [], |r| r.get(0))
        .unwrap_or(0);
    let mut missing = 0i64;
    let mut total = 0i64;
    let mut stmt = storage
        .conn()
        .prepare("SELECT file_id FROM source_files")
        .map_err(|e| err("db", e.to_string()))?;
    let files = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|e| err("db", e.to_string()))?;
    for f in files {
        total += 1;
        if !std::path::Path::new(&f).exists() {
            missing += 1;
        }
    }
    Ok(
        serde_json::json!({ "event_count": event_count, "missing_files": missing, "total_files": total }),
    )
}

/// Before clearing, create a space-checked VACUUM INTO backup and retain three copies.
/// Source cleanup/compaction can make recollection incomplete, as in the ZCode analysis;
/// the backup preserves recovery data. Skip backup only when no retained usage exists.
const CLEAR_ALL_TABLES: &[&str] = &[
    "usage_events",
    "hourly_usage",
    "daily_usage",
    "daily_cost_usage",
    "period_usage",
    "diagnostics",
    "ingestion_checkpoints",
    "event_aliases",
    "source_aggregates",
    "ingest_runs",
    "quota_snapshots",
    "quota_history",
    "query_rollup_day",
    "query_rollup_model",
    "query_rollup_agent",
    "query_session_days",
    "query_accel_days",
    "query_accel_timezones",
    "query_accel_meta",
    "query_rollup_provider_day",
    "query_rollup_provider_agent",
    "query_provider_session_days",
];

fn backup_before_clear(state: &Arc<AppState>) -> Result<Option<String>, String> {
    let storage = state.storage.lock().unwrap();
    let _sql = state
        .cleanup_control
        .install(storage.conn())
        .map_err(|e| err("backup", e.to_string()))?;
    state.cleanup_control.check().map_err(|e| e.to_string())?;
    let mut has_data = false;
    for table in CLEAR_ALL_TABLES {
        let present: bool = storage
            .conn()
            .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| {
                r.get(0)
            })
            .map_err(|e| err("db", format!("inspect {table} before backup: {e}")))?;
        if present {
            has_data = true;
            break;
        }
    }
    if !has_data {
        return Ok(None);
    }
    crate::db_backup::consistent_backup(
        storage.conn(),
        &state.db_path,
        "llm-usage-backup",
        crate::scanner::now_ms(),
    )
    .map(|p| p.map(|path| path.to_string_lossy().to_string()))
}

/// Clear usage/archive/diagnostic/cursor data and request a full collection.
/// Preserve hosts/users/settings and mark source_files new for fresh detection.
/// Create the automatic backup first; see backup_before_clear.
///
/// Run in the background without blocking the GUI event loop.
/// Send stage changes through clear-all-progress:
/// waiting for collection, backup, clearing, cleared with table counts,
/// rescan, then done. Any failure emits failed with the error and stops the job.
/// Repeated triggers return started=false while the singleton job runs.
#[tauri::command]
pub fn clear_all_data(
    state: tauri::State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    use std::sync::atomic::Ordering;
    if !state.cleanup_control.begin() {
        return Ok(serde_json::json!({ "started": false }));
    }
    state.clear_job_running.store(true, Ordering::SeqCst);
    let state = state.inner().clone();
    std::thread::spawn(move || {
        let _run = CleanupRun(&state);
        // Reset the running flag and report failure even after a panic so controls do not stay busy.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_clear_all_job(&state, &app)
        }))
        .unwrap_or_else(|_| Err("clear job panicked".to_string()));
        if let Err(e) = result {
            let phase = if state.cleanup_control.is_cancelled() {
                "cancelled"
            } else {
                "failed"
            };
            let _ = tauri_event(&app, serde_json::json!({ "phase": phase, "error": e }));
        }
    });
    Ok(serde_json::json!({ "started": true }))
}

fn tauri_event(app: &tauri::AppHandle, payload: serde_json::Value) -> Result<(), String> {
    use tauri::Emitter as _;
    app.emit("clear-all-progress", payload)
        .map_err(|e| err("emit", e.to_string()))
}

/// Background clear/recollect job; propagate errors so callers can emit failed.
fn run_clear_all_job(state: &Arc<AppState>, app: &tauri::AppHandle) -> Result<(), String> {
    // Wait for active collection before deleting data, preventing its writer
    // from repopulating tables during cleanup.
    if state.refresh.lock().unwrap().running {
        let _ = tauri_event(app, serde_json::json!({ "phase": "waiting" }));
        while state.refresh.lock().unwrap().running {
            state.cleanup_control.check().map_err(|e| e.to_string())?;
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    let _ = tauri_event(app, serde_json::json!({ "phase": "backup" }));
    let backup_path = backup_before_clear(state)?;
    state.cleanup_control.check().map_err(|e| e.to_string())?;
    let _ = tauri_event(app, serde_json::json!({ "phase": "clearing" }));
    let (cleared, revision) = clear_all_tables(state)?;
    let _ = tauri_event(
        app,
        serde_json::json!({
            "phase": "cleared",
            "cleared": cleared,
            "data_revision": revision,
            "backup": backup_path,
        }),
    );
    // Reset cursors request a full collection; the top bar polls refresh progress.
    let _ = tauri_event(app, serde_json::json!({ "phase": "rescan" }));
    let rescan_started = crate::scanner::run_refresh_after_clear(state);
    let _ = tauri_event(
        app,
        serde_json::json!({ "phase": "done", "rescan_started": rescan_started }),
    );
    Ok(())
}

/// In one transaction, clear tables/reset file state and retention markers, then advance revision.
fn clear_all_tables(
    state: &Arc<AppState>,
) -> Result<(serde_json::Map<String, serde_json::Value>, i64), String> {
    let storage = state.storage.lock().unwrap();
    let _sql = state
        .cleanup_control
        .install(storage.conn())
        .map_err(|e| err("cleanup", e.to_string()))?;
    state.cleanup_control.check().map_err(|e| e.to_string())?;
    let tx = storage
        .conn()
        .unchecked_transaction()
        .map_err(|e| err("db", e.to_string()))?;
    let mut cleared = serde_json::Map::new();
    for table in CLEAR_ALL_TABLES {
        state.cleanup_control.check().map_err(|e| e.to_string())?;
        let n = tx
            .execute(&format!("DELETE FROM {table}"), [])
            .map_err(|e| err("db", format!("{table}: {e}")))?;
        cleared.insert(table.to_string(), serde_json::json!(n));
    }
    // Retain file generation and identity after deleting cursors;
    // status=new still requires the next scan to perform detection again.
    tx.execute("UPDATE source_files SET status = 'new'", [])
        .map_err(|e| err("db", e.to_string()))?;
    tx.execute(
        "DELETE FROM settings WHERE key='detail_retention_floor_ms'
        OR key LIKE 'daily_retention_floor:%' OR key LIKE 'retention_applied:%'
        OR key LIKE 'retention_materialization:%'
        OR key LIKE 'zcode_archive_day:%' OR key LIKE 'zcode_archive_authority:%'
        OR key IN ('copilot_otel_scopes_v1','qwen_sdk_scopes_v1') OR key LIKE 'cost_matching_policy:%'",
        [],
    )
    .map_err(|e| err("db", e.to_string()))?;
    let revision =
        llm_usage_core::storage::Storage::bump_data_revision_tx(&tx, crate::scanner::now_ms())
            .map_err(|e| err("db", e.to_string()))?;
    state
        .cleanup_control
        .enter_commit()
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| err("db", e.to_string()))?;
    log_operation(
        &storage,
        "clear_all_data",
        "all statistics cleared; full rescan will trigger",
    );
    Ok((cleared, revision))
}

#[tauri::command]
pub fn event_details(
    state: tauri::State<'_, Arc<AppState>>,
    q: SummaryQuery,
    page: i64,
    page_size: i64,
) -> Result<serde_json::Value, String> {
    let settings = state.settings.lock().unwrap().clone();
    let current_user = state.current_user.lock().unwrap().clone();
    let storage = crate::app_state::read_conn(&state);
    let instances = user_instances(&storage, &current_user)?;
    let request = build_request(&settings, &q, instances)?;
    // Use the requested day to bound hourly aggregation.
    let calendar = llm_usage_core::calendar::Calendar::new(&settings.timezone)
        .map_err(|e| err("calendar", e.to_string()))?;
    let (from_ms, to_ms) = calendar
        .day_range_ms(request.last_day)
        .map_err(|e| err("calendar", e.to_string()))?;
    let from_ms = if request.first_day == request.last_day {
        from_ms
    } else {
        calendar
            .day_range_ms(request.first_day)
            .map_err(|e| err("calendar", e.to_string()))?
            .0
    };
    let detail = llm_usage_core::query::event_details(
        &storage,
        &llm_usage_core::query::EventDetailRequest {
            timezone: settings.timezone.clone(),
            from_ms,
            to_ms,
            offset: page.max(0) * page_size,
            limit: page_size.clamp(1, 500),
            filters: request.filters,
        },
    )
    .map_err(|e| err("query", e.to_string()))?;
    Ok(serde_json::json!({
        "rows": detail.rows.iter().map(|r| serde_json::json!({
            "event_id": r.event_id,
            "agent": r.agent,
            "model": r.model_raw,
            "display_model": r.display_model,
            "category": r.call_category,
            "occurred_at_ms": r.occurred_at_ms,
            "live_source_ms": r.live_source_ms,
            "interval_start_ms": r.interval_start_ms,
            "session": r.session_id,
            "input": opt_num(r.input_total),
            "cache_read": opt_num(r.cache_read),
            "output": opt_num(r.output_total),
            "total": opt_num(r.total_tokens),
            "duration_ms": opt_num(r.duration_ms),
            "lifecycle": r.lifecycle,
        })).collect::<Vec<_>>(),
        "total": detail.total_count,
        "page": page,
        "page_size": page_size,
    }))
}

/// Available export users/hosts, including current selections.
#[tauri::command]
pub fn export_filter_options(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(&state);
    let users: Vec<(String, String)> = storage
        .conn()
        .prepare("SELECT user_id, name FROM users ORDER BY user_id")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .and_then(|rows| rows.collect::<Result<_, _>>())
        })
        .map_err(|e| err("db", e.to_string()))?;
    let hosts: Vec<(String, Option<String>)> = storage
        .conn()
        .prepare(
            "SELECT DISTINCT s.origin_host_id,
                    (SELECT hostname FROM origin_host_names n WHERE n.host_id = s.origin_host_id
                     ORDER BY last_seen_ms DESC LIMIT 1)
             FROM source_instances s ORDER BY s.origin_host_id",
        )
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .and_then(|rows| rows.collect::<Result<_, _>>())
        })
        .map_err(|e| err("db", e.to_string()))?;
    let current_user = state.current_user.lock().unwrap().clone();
    let current_host = state.host_id.lock().unwrap().clone();
    Ok(serde_json::json!({
        "users": users.iter().map(|(id, name)| serde_json::json!({
            "user_id": id, "name": name,
            "is_current": id == &current_user,
        })).collect::<Vec<_>>(),
        "hosts": hosts.iter().map(|(id, name)| serde_json::json!({
            "host_id": id, "name": name,
            "is_current": id == &current_host,
        })).collect::<Vec<_>>(),
        "current_user": current_user,
        "current_host": current_host,
    }))
}

/// Grouped chart time series from the shared retained usage view.
#[tauri::command]
pub fn chart_series(
    state: tauri::State<'_, Arc<AppState>>,
    q: SummaryQuery,
    dimension: String,
) -> Result<serde_json::Value, String> {
    let settings = state.settings.lock().unwrap().clone();
    let current_user = state.current_user.lock().unwrap().clone();
    let storage = crate::app_state::read_conn(&state);
    let instances = user_instances(&storage, &current_user)?;
    let request = build_request(&settings, &q, instances)?;
    let dim = match dimension.as_str() {
        "total" => llm_usage_core::query::ChartDimension::Total,
        "model" => llm_usage_core::query::ChartDimension::ByModel,
        "agent" => llm_usage_core::query::ChartDimension::ByAgent,
        "agent_model" => llm_usage_core::query::ChartDimension::ByAgentModel,
        other => {
            return Err(err(
                "invalid_dimension",
                format!("unknown dimension {other:?}"),
            ))
        }
    };
    let rows = llm_usage_core::query::chart_series(&storage, &request, &dim)
        .map_err(|e| err("query", e.to_string()))?;
    Ok(serde_json::json!({
        "rows": rows.iter().map(|r| serde_json::json!({
            "label": r.label,
            "series": r.series_name,
            "display_series": r.display_series,
            "calls": r.call_count,
            "input": opt_num(r.input_total),
            "cache_read": opt_num(r.cache_read),
            "cache_write": opt_num(r.cache_write),
            "uncached": opt_num(r.uncached),
            "cache_ratio": r.cache_ratio,
            "output": opt_num(r.output_total),
            "total": opt_num(r.total_tokens),
            "sums": metric_sums_dto(&r.sums),
        })).collect::<Vec<_>>(),
    }))
}

/// Recent diagnostics for the settings log tab.
#[tauri::command]
pub fn diagnostic_logs(
    state: tauri::State<'_, Arc<AppState>>,
    limit: i64,
    code_filter: Option<String>,
) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(&state);
    let rows = llm_usage_core::query::diagnostic_logs(
        &storage,
        limit.clamp(1, 500),
        code_filter.as_deref(),
    )
    .map_err(|e| err("query", e.to_string()))?;
    Ok(serde_json::json!({
        "rows": rows.iter().map(|r| serde_json::json!({
            "time": r.created_ms,
            "code": r.code,
            "field": r.field,
            "instance": r.instance_id,
            "message": r.message,
        })).collect::<Vec<_>>(),
    }))
}

fn insert_user(
    storage: &llm_usage_core::storage::Storage,
    name: &str,
    now: i64,
) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(err("invalid_user", "name is empty"));
    }
    storage.conn().query_row(
        "INSERT INTO users(user_id,name,created_at_ms) VALUES ('u-' || lower(hex(randomblob(16))),?1,?2) RETURNING user_id",
        rusqlite::params![name,now], |r| r.get(0),
    ).map_err(|e| err("db", e.to_string()))
}

/// Current API reference with optional selected hours; preserve historical daily amounts.
#[tauri::command]
pub async fn cost_summary(
    state: tauri::State<'_, Arc<AppState>>,
    q: SummaryQuery,
) -> Result<serde_json::Value, String> {
    let state = Arc::clone(&state);
    let settings = state.settings.lock().unwrap().clone();
    let current_user = state.current_user.lock().unwrap().clone();
    tauri::async_runtime::spawn_blocking(move || {
        cost_summary_query(&state, &settings, &current_user, &q)
    })
    .await
    .map_err(|_| err("cost_summary", "query worker failed"))?
}

fn cost_summary_query(
    state: &Arc<AppState>,
    settings: &AppSettings,
    current_user: &str,
    q: &SummaryQuery,
) -> Result<serde_json::Value, String> {
    let storage = crate::app_state::read_conn(state);
    let instances = user_instances(&storage, current_user)?;
    let usage_request = build_request(settings, q, instances.clone())?;
    let request = llm_usage_core::storage::pricing::CostSummaryRequest {
        timezone: settings.timezone.clone(),
        first_day: parse_date(&q.first_day)
            .map_err(|e| err("invalid_date", format!("first_day: {e}")))?
            .to_string(),
        last_day: parse_date(&q.last_day)
            .map_err(|e| err("invalid_date", format!("last_day: {e}")))?
            .to_string(),
        filters: llm_usage_core::storage::pricing::CostFilters {
            agents: q.agents.clone(),
            providers: q.providers.clone(),
            models: q.models.clone(),
            instances: Some(instances),
        },
        now_ms: now_ms(),
        options: settings.pricing.estimate_options(),
    };
    let hours = match (
        q.first_period.as_deref(),
        q.last_period.as_deref(),
        q.granularity.as_str(),
    ) {
        (Some(first), Some(last), "hour") => Some((first, last)),
        (None, None, _) | (Some(_), Some(_), _) => None,
        _ => return Err(err("cost_summary", "incomplete period selection")),
    };
    let summary = storage
        .cost_summary_for_view(
            &request,
            hours,
            usage_request.granularity,
            usage_request.week_start,
        )
        .map_err(|e| err("cost_summary", e.to_string()))?;
    serde_json::to_value(&summary).map_err(|e| err("serialize", e.to_string()))
}

/// Recalculate eligible costs on a background thread and record the completed operation.
#[tauri::command]
pub fn recompute_costs(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let (timezone, options) = {
        let settings = state.settings.lock().unwrap();
        (
            settings.timezone.clone(),
            settings.pricing.estimate_options(),
        )
    };
    let state = state.inner().clone();
    std::thread::spawn(move || {
        let now = crate::scanner::now_ms();
        let result = {
            let storage = state.storage.lock().unwrap();
            storage
                .recompute_unsealed_cost_days(&timezone, now, &options)
                .map(|outcomes| {
                    outcomes
                        .iter()
                        .filter(|o| o.rebuilt)
                        .map(|o| o.day.clone())
                        .collect::<Vec<_>>()
                })
        };
        let message = match result {
            Ok(days) => format!("cost recompute finished: {} days rebuilt", days.len()),
            Err(e) => format!("cost recompute failed: {e}"),
        };
        let storage = state.storage.lock().unwrap();
        log_operation(&storage, "cost_recompute", &message);
    });
    Ok(serde_json::json!({ "started": true }))
}

/// Price snapshot source, age, and row count.
#[tauri::command]
pub fn list_price_snapshots(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<Vec<llm_usage_core::storage::pricing::PriceSnapshotInfo>, String> {
    let storage = crate::app_state::read_conn(&state);
    storage
        .list_price_snapshots()
        .map_err(|e| err("list_price_snapshots", e.to_string()))
}

/// Import local price JSON after schema/interval checks, skipping identical snapshots.
#[tauri::command]
pub fn import_price_snapshot(
    state: tauri::State<'_, Arc<AppState>>,
    path: String,
) -> Result<serde_json::Value, String> {
    let text = std::fs::read_to_string(&path).map_err(|e| err("read", e.to_string()))?;
    let snapshot = llm_usage_core::pricing::parse_snapshot_json(&text)
        .map_err(|e| err("invalid_snapshot", e.to_string()))?;
    let storage = state.storage.lock().unwrap();
    let outcome = storage
        .import_price_snapshot(&snapshot, now_ms())
        .map_err(|e| err("import", e.to_string()))?;
    log_operation(
        &storage,
        "price_snapshot_import",
        &format!(
            "snapshot {} imported: {} rows (already present: {})",
            outcome.snapshot_id, outcome.inserted_rows, outcome.already_present
        ),
    );
    Ok(serde_json::json!({
        "snapshot_id": outcome.snapshot_id,
        "inserted_rows": outcome.inserted_rows,
        "already_present": outcome.already_present,
    }))
}

/// Manually refresh models.dev prices; force bypasses TTL. Estimation and online
/// refresh must both be enabled; poll price_refresh_status for background results.
#[tauri::command]
pub fn refresh_prices_online(
    state: tauri::State<'_, Arc<AppState>>,
    force: Option<bool>,
) -> Result<serde_json::Value, String> {
    {
        let settings = state.settings.lock().unwrap();
        if !settings.pricing.enabled || !settings.pricing.online_refresh_enabled {
            return Err(err(
                "disabled",
                "online price refresh is disabled (settings → costs)",
            ));
        }
    }
    let started = crate::price_refresh::maybe_auto_refresh(&state, force.unwrap_or(true));
    Ok(serde_json::json!({ "started": started }))
}

/// Price refresh enablement, TTL, cache age, running state, and latest result.
#[tauri::command]
pub fn price_refresh_status(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let (enabled, ttl_days) = {
        let settings = state.settings.lock().unwrap();
        (
            settings.pricing.enabled && settings.pricing.online_refresh_enabled,
            settings.pricing.online_cache_ttl_days,
        )
    };
    let now = now_ms();
    let cache = crate::price_refresh::cache_info_for_status(&state.db_path, now);
    let refresh = state.price_refresh.lock().unwrap();
    Ok(serde_json::json!({
        "enabled": enabled,
        "ttl_days": ttl_days,
        "running": refresh.running,
        "cache": cache,
        "last_outcome": refresh.last_outcome,
    }))
}

#[cfg(test)]
mod user_tests {
    #[test]
    fn chinese_names_have_independent_ids_and_duplicate_names_are_rejected() {
        let storage = llm_usage_core::storage::Storage::open_in_memory().unwrap();
        let a = super::insert_user(&storage, "张三", 1).unwrap();
        let b = super::insert_user(&storage, "李四", 1).unwrap();
        assert_ne!(a, b);
        assert!(super::insert_user(&storage, "张三", 1).is_err());
        assert!(super::insert_user(&storage, "  ", 1).is_err());
    }
}

#[cfg(test)]
mod clear_all_tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    /// Clear-job transaction empties usage tables, marks source_files new,
    /// advances revision, and adds one operation diagnostic.
    #[test]
    fn clear_all_tables_clears_resets_status_and_bumps_revision() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/clear-all-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join(format!(
            "clear-{}-{}.sqlite",
            std::process::id(),
            crate::scanner::now_ms()
        ));
        let _ = std::fs::remove_file(&db);
        let state = Arc::new(
            crate::app_state::AppState::init(db.clone(), "test-host", false).expect("init state"),
        );
        assert!(!state.clear_job_running.load(Ordering::SeqCst));
        state.clear_job_running.store(true, Ordering::SeqCst);
        assert!(!run_refresh(&state, TriggerKind::Manual));
        state.clear_job_running.store(false, Ordering::SeqCst);
        {
            let storage = state.storage.lock().unwrap();
            storage.conn().execute_batch("INSERT INTO settings(key,value,schema_version,updated_at_ms) VALUES
                ('copilot_otel_scopes_v1','[]',1,0),('qwen_sdk_scopes_v1','[]',1,0),('cost_matching_policy:UTC','official-reference-2',1,0),
                ('retention_materialization:UTC','test-marker',1,0);").unwrap();
            storage
                .conn()
                .execute(
                    "INSERT INTO source_instances (instance_id, agent, locality_basis, attribution_status, enabled, format, parser_version, capabilities, health, origin_host_id, created_at_ms, updated_at_ms)
                     VALUES ('inst', 'test', 'local_filesystem', 'verified', 1, 'test', 'p', '{}', 'ok', 'legacy_unknown', 1, 1)",
                    [],
                )
                .unwrap();
            storage
                .conn()
                .execute(
                    "INSERT INTO source_files (file_id, instance_id, file_identity, generation, byte_size, mtime_ms, status, first_seen_ms, last_seen_ms)
                     VALUES ('f', 'inst', 'file-1', 3, 10, 1, 'active', 1, 1)",
                    [],
                )
                .unwrap();
            storage
                .conn()
                .execute(
                    "INSERT INTO diagnostics (code, message, created_ms) VALUES ('x', 'm', 1)",
                    [],
                )
                .unwrap();
            storage
                .conn()
                .execute(
                    "INSERT INTO daily_cost_usage (
                       tz_version, local_day, instance_id, agent, provider_id, model_raw,
                       currency, kind, priced_event_count, unpriced_event_count,
                       partial_event_count, ttl_defaulted_events, total_amount_minor,
                       priced_tokens, known_tokens, price_basis, data_revision
                     ) VALUES ('UTC', '2026-09-26', 'inst', 'test', 'p', 'm',
                       'USD', 'estimate_at_time', 1, 0, 0, 0, 123, 1, 1, '[]', 0)",
                    [],
                )
                .unwrap();
        }
        // Retained daily costs still require a consistent backup after detail events expire.
        let backup = backup_before_clear(&state)
            .unwrap()
            .expect("backup created");
        {
            let saved = rusqlite::Connection::open(&backup).unwrap();
            let rows: i64 = saved
                .query_row("SELECT COUNT(*) FROM daily_cost_usage", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 1);
        }
        assert!(state.cleanup_control.begin());
        let (cleared, revision) = clear_all_tables(&state).expect("clear tables");
        assert!(
            !state.cleanup_control.cancel(),
            "committed cleanup cannot be cancelled"
        );
        state.cleanup_control.finish();
        assert_eq!(cleared.get("diagnostics").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(
            cleared.get("daily_cost_usage").and_then(|v| v.as_i64()),
            Some(1)
        );
        assert!(revision >= 0);
        let storage = state.storage.lock().unwrap();
        let status: String = storage
            .conn()
            .query_row(
                "SELECT status FROM source_files WHERE file_id='f'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "new");
        // Add one operation log after old diagnostics were deleted.
        let n: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM diagnostics", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let cost_rows: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM daily_cost_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cost_rows, 0);
        let markers:i64=storage.conn().query_row("SELECT COUNT(*) FROM settings WHERE key IN ('copilot_otel_scopes_v1','qwen_sdk_scopes_v1') OR key LIKE 'cost_matching_policy:%' OR key LIKE 'retention_materialization:%'",[],|r|r.get(0)).unwrap();
        assert_eq!(
            markers, 0,
            "full data reset clears derived authority and matching markers"
        );
        drop(storage);
        drop(state);
        let _ = std::fs::remove_file(backup);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db.with_extension("sqlite-shm"));
    }
}

#[cfg(test)]
mod zed_thread_usage_tests {
    use super::*;
    use llm_usage_core::aggregates::{
        upsert_source_aggregate, AggregateScope, Coverage, SourceAggregateInput,
    };
    use llm_usage_core::domain::{
        FieldQuality, TimeBasis, TokenQuality, TokenUsage, MAX_TOKEN_VALUE,
    };

    #[test]
    fn zed_thread_usage_query_encodes_decimal_strings_isolates_users_and_skips_unverified() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/zed-command-tests")
            .join(format!(
                "{}-{}",
                std::process::id(),
                crate::scanner::now_ms()
            ));
        std::fs::create_dir_all(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let state = Arc::new(
            crate::app_state::AppState::init(dir.join("zed-ipc.sqlite"), "test-host", false)
                .expect("init state"),
        );
        let revision = {
            let storage = state.storage.lock().unwrap();
            storage
                .conn()
                .execute_batch(
                    "INSERT INTO users (user_id, name, created_at_ms) VALUES ('other-user', 'Other', 1);
                     INSERT INTO source_instances (instance_id, agent, locality_basis, attribution_status, enabled, format, parser_version, capabilities, health, origin_host_id, user_id, created_at_ms, updated_at_ms) VALUES
                     ('zed@default', 'zed', 'local_filesystem', 'verified', 1, 'zed_threads_db', 'zed-threads-db-2', '{}', 'ok', 'local', 'default', 1, 1),
                     ('zed@unverified', 'zed', 'local_filesystem', 'pending', 1, 'zed_threads_db', 'zed-threads-db-2', '{}', 'ok', 'local', 'default', 1, 1),
                     ('zed@other', 'zed', 'local_filesystem', 'verified', 1, 'zed_threads_db', 'zed-threads-db-2', '{}', 'ok', 'local', 'other-user', 1, 1);",
                )
                .unwrap();
            let now = 1_800_000_000_000;
            upsert_source_aggregate(
                &storage,
                &SourceAggregateInput {
                    instance_id: "zed@default".into(),
                    scope: AggregateScope::Session,
                    scope_key: "zed:thread:large".into(),
                    interval_start_ms: None,
                    interval_end_ms: 1_795_000_000_000,
                    interval_end_inclusive: false,
                    usage: TokenUsage {
                        input_total: Some(0),
                        input_uncached: None,
                        input_cache_read: Some(MAX_TOKEN_VALUE),
                        input_cache_write: None,
                        output_total: Some(9_007_199_254_740_993),
                        output_reasoning: None,
                        total_tokens: None,
                        source_total: None,
                    },
                    quality: TokenQuality {
                        input_total: FieldQuality::Reported,
                        input_cache_read: FieldQuality::Reported,
                        output_total: FieldQuality::Reported,
                        ..Default::default()
                    },
                    reported_call_count: Some(0),
                    coverage: Coverage::Exclusive,
                    duplicate_of: None,
                    time_basis: TimeBasis::Uncertain,
                    source_revision: Some(1_795_000_000_000),
                },
                now,
            )
            .unwrap();
            upsert_source_aggregate(
                &storage,
                &SourceAggregateInput {
                    instance_id: "zed@unverified".into(),
                    scope: AggregateScope::Session,
                    scope_key: "zed:thread:hidden".into(),
                    interval_start_ms: Some(1_795_000_000_000),
                    interval_end_ms: 1_796_000_000_000,
                    interval_end_inclusive: false,
                    usage: TokenUsage {
                        output_total: Some(50),
                        ..Default::default()
                    },
                    quality: TokenQuality {
                        output_total: FieldQuality::Reported,
                        ..Default::default()
                    },
                    reported_call_count: Some(1),
                    coverage: Coverage::Exclusive,
                    duplicate_of: None,
                    time_basis: TimeBasis::Uncertain,
                    source_revision: Some(1_796_000_000_000),
                },
                now,
            )
            .unwrap();
            upsert_source_aggregate(
                &storage,
                &SourceAggregateInput {
                    instance_id: "zed@other".into(),
                    scope: AggregateScope::Session,
                    scope_key: "zed:thread:other".into(),
                    interval_start_ms: Some(1_794_000_000_000),
                    interval_end_ms: 1_794_500_000_000,
                    interval_end_inclusive: false,
                    usage: TokenUsage {
                        output_total: Some(77),
                        ..Default::default()
                    },
                    quality: TokenQuality {
                        output_total: FieldQuality::Reported,
                        ..Default::default()
                    },
                    reported_call_count: None,
                    coverage: Coverage::Exclusive,
                    duplicate_of: None,
                    time_basis: TimeBasis::Uncertain,
                    source_revision: Some(1_794_500_000_000),
                },
                now,
            )
            .unwrap();
            storage.data_revision().unwrap()
        };

        let default_dto = zed_thread_usage_query(&state, "default").unwrap();
        assert_eq!(default_dto["user_id"], "default");
        let rows = default_dto["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["start_ms"], serde_json::Value::Null);
        assert_eq!(rows[0]["end_ms"], 1_795_000_000_000i64);
        assert_eq!(rows[0]["input_total"], "0");
        assert_eq!(rows[0]["input_uncached"], serde_json::Value::Null);
        assert_eq!(rows[0]["input_cache_read"], MAX_TOKEN_VALUE.to_string());
        assert_eq!(rows[0]["input_cache_write"], serde_json::Value::Null);
        assert_eq!(rows[0]["output_total"], "9007199254740993");
        assert_eq!(rows[0]["total_tokens"], serde_json::Value::Null);
        assert_eq!(rows[0]["observed_turns"], "0");

        let other_dto = zed_thread_usage_query(&state, "other-user").unwrap();
        assert_eq!(other_dto["user_id"], "other-user");
        let other_rows = other_dto["rows"].as_array().unwrap();
        assert_eq!(other_rows.len(), 1);
        assert_eq!(other_rows[0]["start_ms"], 1_794_000_000_000i64);
        assert_eq!(other_rows[0]["output_total"], "77");
        assert_eq!(other_rows[0]["observed_turns"], serde_json::Value::Null);

        let absent_dto = zed_thread_usage_query(&state, "absent").unwrap();
        assert_eq!(absent_dto["user_id"], "absent");
        assert_eq!(absent_dto["rows"].as_array().unwrap().len(), 0);

        assert_eq!(
            state.storage.lock().unwrap().data_revision().unwrap(),
            revision
        );
    }
}
