//! Collection runner: built-in adapters, full refresh and interval scheduler (M6).
//! Read enabled local sources only; scheduled tasks run application collection logic.
//! One refresh runs at a time; merge repeated triggers (V12/V23).

use crate::app_state::{summarize_reports, AppState, RefreshInstanceSummary};
use llm_usage_core::adapters::framework::{
    DiscoverContext, RecollectionProgress, RunConfig, ScanLimits, ScanStatus, SourceAdapter,
    SourceRunReport, DEFAULT_SOURCE_TIME_BUDGET,
};
use llm_usage_core::jobs::{RunStart, RunStatus, TriggerKind};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Built-in registry shares core implementations with probe tools.
pub fn built_in_adapters() -> Vec<Box<dyn SourceAdapter>> {
    llm_usage_core::adapters::built_in_adapters()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn schedule_outcome(report: &SourceRunReport) -> Option<bool> {
    if !matches!(report.start, Some(RunStart::Started(_))) {
        return None;
    }
    match report.finish {
        RunStatus::Succeeded => Some(true),
        RunStatus::Failed => Some(false),
        _ => None,
    }
}

fn controlled_post_operation<T>(
    storage: &llm_usage_core::storage::Storage,
    operation: impl FnOnce() -> Result<T, llm_usage_core::error::CoreError>,
) -> Result<T, llm_usage_core::error::CoreError> {
    use llm_usage_core::adapters::run_policy;
    run_policy::check()?;
    let _sql = run_policy::SqliteScope::new(storage.conn())?;
    let result = operation();
    run_policy::check()?;
    result
}

fn automatic_allowed(state: &AppState) -> bool {
    if state.automatic_pause_requests.load(Ordering::SeqCst) > 0 {
        return false;
    }
    let settings = state.settings.lock().unwrap();
    crate::power::automatic_allowed(
        settings.refresh_interval_secs,
        settings.pause_on_battery_saver,
        crate::power::battery_saver(),
    )
}

pub(crate) fn discover_context(manual_roots: Vec<String>, manual_only: bool) -> DiscoverContext {
    if manual_only {
        return DiscoverContext {
            home_dir: None,
            env: Default::default(),
            manual_roots: manual_roots
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect(),
        };
    }
    DiscoverContext {
        home_dir: std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .ok()
            .map(std::path::PathBuf::from),
        env: std::env::vars().collect(),
        manual_roots: manual_roots
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect(),
    }
}

/// Refresh enabled sources; return false when already running and retain a pending manual request for later.
pub fn run_refresh(state: &Arc<AppState>, trigger: TriggerKind) -> bool {
    run_refresh_filtered(state, trigger, None)
}

/// Full recollection after clearing includes custom-scheduled sources;
/// retain the clearing flag until recollection ends.
pub fn run_refresh_after_clear(state: &Arc<AppState>) -> Result<(), String> {
    run_refresh_in_context(state, TriggerKind::Manual, None, true, None)
        .unwrap_or_else(|| Err("Re-collection could not start".into()))
}

fn merge_recollection_summary(
    summaries: &mut Vec<RefreshInstanceSummary>,
    mut next: RefreshInstanceSummary,
) {
    if let Some(previous) = summaries
        .iter_mut()
        .find(|row| row.instance_id == next.instance_id)
    {
        next.added += previous.added;
        next.updated += previous.updated;
        next.events += previous.events;
        next.diagnostics += previous.diagnostics;
        *previous = next;
    } else {
        summaries.push(next);
    }
}

/// Filter source schedules:
/// - include selects due instances for FixedTime/Interval triggers;
/// - global automatic refresh with include=None excludes custom schedules not yet due,
///   then advances only schedules with actual completed run outcomes.
fn run_refresh_filtered(
    state: &Arc<AppState>,
    trigger: TriggerKind,
    include: Option<std::collections::BTreeSet<String>>,
) -> bool {
    run_refresh_in_context(state, trigger, include, false, None).is_some()
}

fn run_refresh_in_context(
    state: &Arc<AppState>,
    trigger: TriggerKind,
    include: Option<std::collections::BTreeSet<String>>,
    after_clear: bool,
    context: Option<DiscoverContext>,
) -> Option<Result<(), String>> {
    if trigger != TriggerKind::Manual && !automatic_allowed(state) {
        return None;
    }
    {
        let mut refresh = state.refresh.lock().unwrap();
        if refresh.running
            || (state
                .clear_job_running
                .load(std::sync::atomic::Ordering::SeqCst)
                && !after_clear)
        {
            if trigger == TriggerKind::Manual && !after_clear {
                refresh.pending_manual = true;
            }
            return None;
        }
        refresh.running = true;
        state.disabled_during_scan.lock().unwrap().clear();
        refresh.progress_percent = 0;
        refresh.eta_seconds = None;
        refresh.completed_adapters.clear();
    }
    let (host_id, manual_roots, manual_only, retention, timezone) = {
        let settings = state.settings.lock().unwrap();
        let host = state.host_id.lock().unwrap().clone();
        (
            host,
            settings.manual_roots.clone(),
            settings.manual_roots_only,
            settings.retention.clone(),
            settings.timezone.clone(),
        )
    };
    {
        let mut refresh = state.refresh.lock().unwrap();
        refresh.started_ms = now_ms();
        refresh.trigger = trigger.as_str().to_string();
        refresh.instances.clear();
    }
    let now = now_ms();
    // Use the user statistics timezone for daily partitions; historical UTC writes caused
    // empty local-time queries, fixed on 2026-09-26 and recorded in M6.
    let config = RunConfig {
        timezone: timezone.clone(),
        now_ms: now,
        limits: ScanLimits::default(),
        trigger,
        run_id_prefix: format!("scan-{now}"),
        origin_host_id: Some(host_id),
    };
    let ctx = context.unwrap_or_else(|| discover_context(manual_roots, manual_only));
    // Promote only verified Copilot/Qwen output roots produced by this application.
    // Other supplemental exports require separate validation.
    let copilot_roots = if manual_only {
        Vec::new()
    } else {
        state
            .db_path
            .parent()
            .map(crate::telemetry_setup::verified_usage_roots)
            .unwrap_or_default()
    };
    let mut summaries: Vec<RefreshInstanceSummary> = Vec::new();
    // F2 remember the pre-refresh revision; daily rows changed by collection have newer revisions.
    // Retention can advance it again, so do not filter using equality to the final revision.
    let revision_before: i64 = {
        let storage = state.storage.lock().unwrap();
        if let Err(e) =
            llm_usage_core::adapters::routing::retire_misrouted_sources(&storage, &copilot_roots)
        {
            eprintln!("source routing repair failed: {e}");
        }
        if let Err(e) =
            llm_usage_core::adapters::routing::retire_misrouted_qwen_sources(&storage, &ctx)
        {
            eprintln!("Qwen source routing repair failed: {e}");
        }
        if let Err(e) =
            llm_usage_core::adapters::routing::retire_misrouted_zed_sources(&storage, &ctx)
        {
            eprintln!("Zed source routing repair failed: {e}");
        }
        storage.data_revision().unwrap_or(0)
    };
    // Global intervals exclude custom schedules that are not due. If loading exclusions
    // fails, record the failure and skip this global run to preserve source scheduling,
    // instead of reading custom-scheduled sources at the global interval.
    let scheduled_due = if include.is_none() && trigger == TriggerKind::Interval {
        let storage = state.storage.lock().unwrap();
        state
            .source_intervals
            .lock()
            .unwrap()
            .due(&storage, now)
            .unwrap_or_default()
    } else {
        include.clone().unwrap_or_default()
    };
    let global_exclude = if include.is_none() && !after_clear && trigger == TriggerKind::Interval {
        let storage = state.storage.lock().unwrap();
        match llm_usage_core::schedules::custom_scheduled_instances(&storage) {
            Ok(set) => Some(Some(set.difference(&scheduled_due).cloned().collect())),
            Err(e) => {
                summaries.push(RefreshInstanceSummary {
                    instance_id: "scheduler".to_string(),
                    agent: "app".to_string(),
                    status: "failed".to_string(),
                    error: Some(format!(
                        "failed to load per-source schedules; global refresh skipped to respect per-source cadence: {e}"
                    )),
                    added: 0,
                    updated: 0,
                    files: 0,
                    events: 0,
                    diagnostics: 0,
                });
                None
            }
        }
    } else {
        Some(None)
    };
    // Map instances to actual outcomes before advancing their due schedules.
    let mut instance_outcomes: std::collections::BTreeMap<String, bool> =
        std::collections::BTreeMap::new();
    // Two parsing slots release the writer lock during file reads; metadata, archives and commits share one writer.
    let adapters = built_in_adapters();
    let total_adapters = adapters.len();
    let scan_start = now_ms();
    let scan_clock = std::time::Instant::now();
    let mut interrupted = false;
    let mut active_filter = include.clone();
    let mut pass_now = now;
    let mut resume = BTreeSet::new();
    let recollection = after_clear.then(RecollectionProgress::default);
    let mut pairs = adapters.chunks(2).enumerate();
    loop {
        let Some((pair_index, pair)) = pairs.next() else {
            if resume.is_empty() {
                break;
            }
            state.refresh.lock().unwrap().eta_seconds = None;
            active_filter = Some(std::mem::take(&mut resume));
            // Round IDs and file visit timestamps must advance even on the same clock tick.
            pass_now = now_ms().max(pass_now + 1);
            pairs = adapters.chunks(2).enumerate();
            continue;
        };
        let adapter_index = pair_index * 2;
        if trigger != TriggerKind::Manual
            && (!automatic_allowed(state)
                || scan_clock.elapsed() >= std::time::Duration::from_secs(300))
        {
            interrupted = true;
            summaries.push(RefreshInstanceSummary {
                instance_id: "scheduler".into(),
                agent: "app".into(),
                status: "interrupted".into(),
                error: Some(
                    "automatic_scan_paused_or_time_budget_exhausted; unvisited sources remain due"
                        .into(),
                ),
                added: 0,
                updated: 0,
                files: 0,
                events: 0,
                diagnostics: 0,
            });
            break;
        }
        let Some(exclude) = global_exclude.clone() else {
            break;
        };
        // Estimate progress by adapter order; completion reaches 100 percent, while per-file
        // progress stays inside adapters and this runner provides a coarse estimate and ETA.
        if pass_now == now {
            let mut refresh = state.refresh.lock().unwrap();
            refresh.progress_percent =
                ((adapter_index as f64 / total_adapters as f64) * 100.0) as u8;
            let elapsed = now_ms() - scan_start;
            if adapter_index > 0 {
                let per_adapter = elapsed as f64 / adapter_index as f64;
                let remaining =
                    ((total_adapters - adapter_index) as f64 * per_adapter / 1000.0) as u64;
                refresh.eta_seconds = Some(remaining);
            }
        }
        let requests: Vec<_> = pair
            .iter()
            .enumerate()
            .map(|(offset, adapter)| {
                let mut config = RunConfig {
                    now_ms: pass_now,
                    run_id_prefix: format!("scan-{pass_now}-a{}", adapter_index + offset),
                    ..config.clone()
                };
                if trigger != TriggerKind::Manual {
                    let remaining =
                        std::time::Duration::from_secs(300).saturating_sub(scan_clock.elapsed());
                    config.limits.jsonl.time_budget =
                        Some(DEFAULT_SOURCE_TIME_BUDGET.min(remaining));
                }
                llm_usage_core::adapters::framework::ParallelScanRequest {
                    adapter: adapter.as_ref(),
                    context: llm_usage_core::adapters::routing::context_for_adapter(
                        &ctx,
                        adapter.adapter_id(),
                        &copilot_roots,
                    ),
                    config,
                    filter: llm_usage_core::adapters::framework::InstanceFilter {
                        include: active_filter.clone(),
                        exclude: exclude.clone(),
                    },
                }
            })
            .collect();
        let allowed_state = Arc::clone(state);
        let source_state = Arc::clone(state);
        let results = llm_usage_core::adapters::framework::run_adapter_scans_parallel_with_progress(
            &state.storage,
            &requests,
            (trigger != TriggerKind::Manual)
                .then(|| scan_clock + std::time::Duration::from_secs(300)),
            Arc::new(move || trigger == TriggerKind::Manual || automatic_allowed(&allowed_state)),
            Some(Arc::new(move |instance| {
                !source_state
                    .disabled_during_scan
                    .lock()
                    .unwrap()
                    .contains(instance)
            })),
            recollection.as_ref(),
        );
        for (adapter, result) in pair.iter().zip(results) {
            let mut continuing = false;
            match result {
                Ok(reports) => {
                    // Record success only for RunStatus::Succeeded.
                    // Adapter-wide failure leaves instance outcomes absent, so their deadlines remain unchanged.
                    for (report, mut summary) in reports.iter().zip(summarize_reports(&reports)) {
                        if let Some(outcome) = schedule_outcome(report) {
                            instance_outcomes.insert(report.instance_id.clone(), outcome);
                        }
                        if after_clear {
                            if let Some(file) = report.files.iter().find(|file| {
                                file.status == "error"
                                    || file.status == ScanStatus::LineTooLong.as_str()
                            }) {
                                summary.status = RunStatus::Failed.as_str().into();
                                summary.error = if file.status == ScanStatus::LineTooLong.as_str() {
                                    Some("A log record exceeds the configured line limit".into())
                                } else {
                                    file.detail.clone()
                                };
                            } else if report.can_resume {
                                resume.insert(report.instance_id.clone());
                                continuing = true;
                            }
                            merge_recollection_summary(&mut summaries, summary);
                        } else {
                            summaries.push(summary);
                        }
                    }
                }
                Err(e) => {
                    let summary = RefreshInstanceSummary {
                        instance_id: format!("{}@*", adapter.adapter_id()),
                        agent: adapter.agent().to_string(),
                        status: "failed".to_string(),
                        error: Some(e.to_string()),
                        added: 0,
                        updated: 0,
                        files: 0,
                        events: 0,
                        diagnostics: 0,
                    };
                    if after_clear {
                        merge_recollection_summary(&mut summaries, summary);
                    } else {
                        summaries.push(summary);
                    }
                }
            }
            if !continuing {
                let mut refresh = state.refresh.lock().unwrap();
                if !after_clear
                    || !refresh
                        .completed_adapters
                        .iter()
                        .any(|agent| agent == adapter.agent())
                {
                    refresh.completed_adapters.push(adapter.agent().to_string());
                }
            }
        }
    }
    let source_result = match summaries
        .iter()
        .find(|row| row.status != RunStatus::Succeeded.as_str())
    {
        Some(row) if after_clear => {
            let detail = row.error.as_deref().unwrap_or(&row.status);
            Err(format!("{}: {detail}", row.agent))
        }
        _ => Ok(()),
    };
    interrupted |= summaries.iter().any(|summary| {
        summary.status == RunStatus::Interrupted.as_str()
            || after_clear && summary.status != RunStatus::Succeeded.as_str()
    });
    if trigger != TriggerKind::Manual
        && (!automatic_allowed(state)
            || scan_clock.elapsed() >= std::time::Duration::from_secs(300))
    {
        interrupted = true;
    }
    let allowed_state = Arc::clone(state);
    let _post_scope = llm_usage_core::adapters::run_policy::enter(
        (trigger != TriggerKind::Manual).then(|| scan_clock + std::time::Duration::from_secs(300)),
        Some(Arc::new(move || {
            trigger == TriggerKind::Manual || automatic_allowed(&allowed_state)
        })),
    );
    // Copilot premium quota comes from local copilot-user-cache.json as an account request allowance.
    // Display it separately from tokens; a quota read failure does not stop other sources.
    if !interrupted
        && (trigger == TriggerKind::Manual || automatic_allowed(state))
        && !manual_only
        && include.is_none()
        && global_exclude.is_some()
    {
        let storage = state.storage.lock().unwrap();
        match controlled_post_operation(&storage, || {
            llm_usage_core::copilot_quota::collect(
                &storage,
                &ctx.env,
                ctx.home_dir.as_deref(),
                &timezone,
                now_ms(),
            )
        }) {
            Ok(n) if n > 0 => summaries.push(RefreshInstanceSummary {
                instance_id: "copilot-quota".to_string(),
                agent: "copilot".to_string(),
                status: "succeeded".to_string(),
                error: None,
                added: n as i64,
                updated: 0,
                files: 1,
                events: n,
                diagnostics: 0,
            }),
            Ok(_) => {}
            Err(e) => summaries.push(RefreshInstanceSummary {
                instance_id: "copilot-quota".to_string(),
                agent: "copilot".to_string(),
                status: "failed".to_string(),
                error: Some(format!("copilot quota collection failed: {e}")),
                added: 0,
                updated: 0,
                files: 0,
                events: 0,
                diagnostics: 0,
            }),
        }
    }
    if !interrupted && llm_usage_core::adapters::run_policy::check().is_ok() {
        // Apply configured tiered retention after collection in one transaction.
        {
            let policy = llm_usage_core::retention_tiered::TieredRetentionPolicy {
                events_days: retention.events_days,
                hourly_days: retention.hourly_days,
                daily_days: retention.daily_days,
                weekly_days: retention.weekly_days,
                monthly_days: retention.monthly_days,
                yearly_days: retention.yearly_days,
            };
            let outcome = {
                let storage = state.storage.lock().unwrap();
                (|| {
                    llm_usage_core::adapters::run_policy::check()?;
                    let _sql =
                        llm_usage_core::adapters::run_policy::SqliteScope::new(storage.conn())?;
                    llm_usage_core::retention_tiered::enforce_tiered_retention(
                        &storage,
                        &timezone,
                        now_ms(),
                        &policy,
                    )
                })()
                .map_err(|error| {
                    llm_usage_core::adapters::run_policy::check()
                        .err()
                        .unwrap_or(error)
                })
            };
            if let Err(e) = outcome {
                let stopped = matches!(e, llm_usage_core::error::CoreError::Interrupted(_));
                interrupted |= stopped;
                summaries.push(RefreshInstanceSummary {
                    instance_id: "retention".to_string(),
                    agent: "app".to_string(),
                    status: if stopped { "interrupted" } else { "failed" }.into(),
                    error: Some(format!("retention enforcement failed: {e}")),
                    added: 0,
                    updated: 0,
                    files: 0,
                    events: 0,
                    diagnostics: 0,
                });
            }
        }
    }
    if !interrupted && llm_usage_core::adapters::run_policy::check().is_ok() {
        // F2 recompute changed, unsealed daily cost rows under current pricing preferences
        // when estimation is enabled; skip automatic backfill when disabled.
        let (pricing_enabled, tz, options) = {
            let settings = state.settings.lock().unwrap();
            (
                settings.pricing.enabled,
                settings.timezone.clone(),
                settings.pricing.estimate_options(),
            )
        };
        if pricing_enabled {
            let storage = state.storage.lock().unwrap();
            let result = controlled_post_operation(&storage, || {
                let now = now_ms();
                if let Err(e) = storage.ensure_cost_matching_policy(&tz, now, &options) {
                    llm_usage_core::adapters::run_policy::check()?;
                    let _ = storage.conn().execute("INSERT INTO diagnostics(code,message,created_ms) VALUES('cost_policy_repair_failed',?1,?2)",
                        rusqlite::params![e.to_string(),now]);
                }
                let days = storage.cost_backfill_days_since(&tz, revision_before)?;
                for day in days {
                    llm_usage_core::adapters::run_policy::check()?;
                    if let Err(e) = storage.recompute_cost_day(&tz, &day, now, &options) {
                        llm_usage_core::adapters::run_policy::check()?;
                        let _ = storage.conn().execute(
                            "INSERT INTO diagnostics (code, message, created_ms) VALUES ('cost_recompute_failed', ?1, ?2)",
                            rusqlite::params![format!("cost recompute failed for {day}: {e}"), now],
                        );
                    }
                }
                Ok(())
            });
            if let Err(error) = result {
                let stopped = matches!(error, llm_usage_core::error::CoreError::Interrupted(_));
                interrupted |= stopped;
                summaries.push(RefreshInstanceSummary {
                    instance_id: "cost".into(),
                    agent: "app".into(),
                    status: if stopped { "interrupted" } else { "failed" }.into(),
                    error: Some(error.to_string()),
                    added: 0,
                    updated: 0,
                    files: 0,
                    events: 0,
                    diagnostics: 0,
                });
            }
        }
    }
    if !interrupted && llm_usage_core::adapters::run_policy::check().is_ok() {
        // F2 models.dev refresh runs in the background only when enabled and stale.
        // Failures leave operation diagnostics without blocking collection or repricing existing estimates.
        crate::price_refresh::maybe_auto_refresh(state, false);
        crate::model_alias_refresh::maybe_auto_refresh(state, false);
    }
    {
        // Advance next_due only for due instances with actual completed outcomes.
        // Record running_error for a completed failure; keep unvisited/interrupted/merged deadlines unchanged.
        // Leave schedules not yet due alone; resume after missed times with one collection only.
        if !scheduled_due.is_empty() {
            let storage = state.storage.lock().unwrap();
            let tz = {
                let settings = state.settings.lock().unwrap();
                settings.timezone.clone()
            };
            for instance_id in &scheduled_due {
                let Some(success) = instance_outcomes.get(instance_id).copied() else {
                    continue;
                };
                if let Err(e) = llm_usage_core::schedules::mark_source_run(
                    &storage,
                    instance_id,
                    now_ms(),
                    success,
                    &tz,
                    None,
                ) {
                    let _ = storage.conn().execute(
                        "INSERT INTO diagnostics (code, message, created_ms) VALUES ('schedule_mark_failed', ?1, ?2)",
                        rusqlite::params![
                            format!("mark_source_run failed for {instance_id}: {e}"),
                            now_ms()
                        ],
                    );
                }
            }
        }
    }
    interrupted |= llm_usage_core::adapters::run_policy::check().is_err();
    let completed = now_ms();
    let full_run = !interrupted && include.is_none() && global_exclude.is_some();
    if full_run {
        let interval = state.settings.lock().unwrap().refresh_interval_secs;
        let storage = state.storage.lock().unwrap();
        if let Err(error) = crate::system_tasks::mark_global_run(&storage, completed, interval) {
            summaries.push(RefreshInstanceSummary {
                instance_id: "scheduler".into(),
                agent: "app".into(),
                status: "failed".into(),
                error: Some(format!("could not persist global scan deadline: {error}")),
                added: 0,
                updated: 0,
                files: 0,
                events: 0,
                diagnostics: 0,
            });
        }
    }
    {
        let mut refresh = state.refresh.lock().unwrap();
        refresh.running = false;
        refresh.last_finished_ms = completed;
        if full_run {
            refresh.last_global_finished_ms = completed;
        }
        refresh.instances = summaries;
        refresh.progress_percent = 100;
        refresh.eta_seconds = None;
    }
    // Record selected completion counts in the operation log.
    {
        let storage = state.storage.lock().unwrap();
        let total_events: u64 = refresh_summary_events(state);
        let _ = storage.conn().execute(
            "INSERT INTO diagnostics (code, message, created_ms) VALUES ('scan_completed', ?1, ?2)",
            rusqlite::params![
                format!(
                    "scan finished: {} instances, {} events collected ({})",
                    state.refresh.lock().unwrap().instances.len(),
                    total_events,
                    trigger.as_str()
                ),
                now_ms()
            ],
        );
    }
    Some(source_result)
}

fn refresh_summary_events(state: &Arc<AppState>) -> u64 {
    state
        .refresh
        .lock()
        .unwrap()
        .instances
        .iter()
        .map(|i| i.events)
        .sum()
}

/// System triggers honor saved user settings and the same source deadlines.
/// Disabled automatic collection remains disabled even if an owned OS task could not be deleted.
pub fn run_background_refresh(state: &Arc<AppState>) -> Result<bool, String> {
    run_background_refresh_in_context(state, None)
}

fn run_background_refresh_in_context(
    state: &Arc<AppState>,
    context: Option<DiscoverContext>,
) -> Result<bool, String> {
    let interval = state.settings.lock().unwrap().refresh_interval_secs;
    let now = now_ms();
    let (global_due, sources) = {
        let storage = state.storage.lock().unwrap();
        if !crate::system_tasks::desired(&storage)? || interval == 0 || !automatic_allowed(state) {
            return Ok(false);
        }
        (
            crate::system_tasks::global_due(&storage, now, interval)?,
            state
                .source_intervals
                .lock()
                .unwrap()
                .due(&storage, now)
                .map_err(|e| e.to_string())?,
        )
    };
    Ok(if global_due {
        run_refresh_in_context(state, TriggerKind::Interval, None, false, context).is_some()
    } else if !sources.is_empty() {
        run_refresh_in_context(state, TriggerKind::FixedTime, Some(sources), false, context)
            .is_some()
    } else {
        false
    })
}

/// Run collection on the configured global interval; zero pauses automatic collection.
/// After sleep/missed intervals, run one catch-up scan (V23).
pub fn spawn_scheduler(state: Arc<AppState>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut was_allowed = automatic_allowed(&state);
        // Start one Startup scan only when automatic collection is allowed.
        if was_allowed {
            run_refresh(&state, TriggerKind::Startup);
        }
        let mut schedule = IntervalSchedule::default();
        let mut file_watch = crate::file_watch::FileWatch::default();
        let clock = std::time::Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            state.scheduler_wakeups.fetch_add(1, Ordering::Relaxed);
            let interval = state.settings.lock().unwrap().refresh_interval_secs;
            let allowed = automatic_allowed(&state);
            let watch_settings = state.settings.lock().unwrap().clone();
            let watch_due = {
                let storage = state.storage.lock().unwrap();
                file_watch
                    .tick(
                        &storage,
                        allowed && watch_settings.file_watch_enabled,
                        watch_settings
                            .manual_roots_only
                            .then_some(watch_settings.manual_roots.as_slice()),
                        i64::try_from(clock.elapsed().as_millis()).unwrap_or(i64::MAX),
                    )
                    .unwrap_or_default()
            };
            let finished = state.refresh.lock().unwrap().last_global_finished_ms;
            let manual = {
                let mut refresh = state.refresh.lock().unwrap();
                if !refresh.running && !state.clear_job_running.load(Ordering::SeqCst) {
                    std::mem::take(&mut refresh.pending_manual)
                } else {
                    false
                }
            };
            let requested = {
                let storage = state.storage.lock().unwrap();
                crate::process_guard::take_refresh_request(&storage).unwrap_or(false)
            };
            let background_requested = {
                let storage = state.storage.lock().unwrap();
                crate::process_guard::take_background_refresh_request(&storage).unwrap_or(false)
            };
            if manual || requested {
                run_refresh(&state, TriggerKind::Manual);
            } else if allowed && !was_allowed {
                run_refresh(&state, TriggerKind::Startup);
            } else if allowed && !watch_due.is_empty() {
                run_refresh_filtered(&state, TriggerKind::FileWatch, Some(watch_due));
            } else if background_requested {
                let _ = run_background_refresh(&state);
            } else if allowed
                && schedule.tick(
                    i64::try_from(clock.elapsed().as_millis()).unwrap_or(i64::MAX),
                    interval,
                    finished,
                )
            {
                run_refresh(&state, TriggerKind::Interval);
            } else if allowed {
                // When no global refresh runs, collect due instances under FixedTime behavior;
                // merge manual/global triggers through the single active refresh to avoid concurrent source reads.
                // Due-source detection failures produce diagnostics and retry next run.
                let due = {
                    let storage = state.storage.lock().unwrap();
                    match state
                        .source_intervals
                        .lock()
                        .unwrap()
                        .due(&storage, now_ms())
                    {
                        Ok(due) => due,
                        Err(e) => {
                            let _ = storage.conn().execute(
                                "INSERT INTO diagnostics (code, message, created_ms) VALUES ('schedule_probe_failed', ?1, ?2)",
                                rusqlite::params![
                                    format!("due_instances probe failed: {e}"),
                                    now_ms()
                                ],
                            );
                            std::collections::BTreeSet::new()
                        }
                    }
                };
                if !due.is_empty() && !state.refresh.lock().unwrap().running {
                    run_refresh_filtered(&state, TriggerKind::FixedTime, Some(due));
                }
            }
            was_allowed = allowed;
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

/// Scheduling state: zero disables; settings changes reset the deadline;
/// multiple missed intervals after waking produce only one scan.
#[derive(Default)]
struct IntervalSchedule {
    interval_secs: u64,
    last_finished: i64,
    due: Option<i64>,
}

impl IntervalSchedule {
    fn tick(&mut self, now: i64, interval_secs: u64, last_finished: i64) -> bool {
        let delay = i64::try_from(interval_secs)
            .unwrap_or(i64::MAX)
            .saturating_mul(1000);
        if interval_secs != self.interval_secs || last_finished != self.last_finished {
            self.interval_secs = interval_secs;
            self.last_finished = last_finished;
            self.due = (interval_secs > 0).then(|| now.saturating_add(delay));
        }
        if self.due.is_some_and(|due| now >= due) {
            self.due = Some(now.saturating_add(delay));
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_recollection_finishes_all_windows_and_surfaces_a_held_record() {
        use std::io::Write;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/clear-recollection-tests")
            .join(format!("{}-{}", std::process::id(), now_ms()));
        let source = root.join("source/.codex");
        std::fs::create_dir_all(source.join("sessions")).unwrap();
        let path = source.join("sessions/rollout-multi-window.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        let at = jiff::Timestamp::now().to_string();
        let header = serde_json::json!({"timestamp": at, "type": "session_meta", "payload": {
            "id": "multi-window", "timestamp": at, "cli_version": "0.171.0-alpha.13.2"
        }});
        let padding = serde_json::json!({"timestamp": at, "type": "response_item",
            "payload": {"type": "function_call_output", "output": "p".repeat(6 * 1024 * 1024)}
        })
        .to_string();
        writeln!(file, "{header}").unwrap();
        for (index, padding_rows) in [6, 5, 0].into_iter().enumerate() {
            let record = serde_json::json!({"timestamp": at, "type": "token_usage_record", "payload": {
                "response_id": format!("request-{index}"), "thread_id": "multi-window",
                "usage": {"input_tokens": 8, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
                    "output_tokens": 2, "reasoning_output_tokens": 0, "total_tokens": 10}
            }});
            writeln!(file, "{record}").unwrap();
            for _ in 0..padding_rows {
                writeln!(file, "{padding}").unwrap();
            }
        }
        drop(file);

        let state = Arc::new(AppState::init(root.join("llm-usage.sqlite"), "test", false).unwrap());
        {
            let mut settings = state.settings.lock().unwrap();
            settings.manual_roots_only = true;
            settings.manual_roots = vec![source.to_string_lossy().into_owned()];
            settings.refresh_interval_secs = 0;
        }
        state.clear_job_running.store(true, Ordering::SeqCst);
        run_refresh_after_clear(&state).unwrap();
        {
            let refresh = state.refresh.lock().unwrap();
            assert!(!refresh.running);
            assert_eq!(refresh.instances.len(), 1);
            assert_eq!(refresh.instances[0].status, "succeeded");
            assert_eq!(refresh.instances[0].added, 3);
        }
        {
            let storage = state.storage.lock().unwrap();
            let conn = storage.conn();
            let calls: (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), SUM(total_tokens) FROM usage_events",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(calls, (3, 30));
            let runs: Vec<String> = conn
                .prepare("SELECT status FROM ingest_runs ORDER BY started_ms")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(runs, ["interrupted", "interrupted", "succeeded"]);
            let offset: i64 = conn
                .query_row(
                    "SELECT json_extract(cursor_value, '$.offset')
                FROM ingestion_checkpoints",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                offset,
                i64::try_from(std::fs::metadata(&path).unwrap().len()).unwrap()
            );
        }

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let blocked = serde_json::json!({"timestamp": at, "type": "event_msg",
            "payload": {"type": "synthetic", "text": "p".repeat(9 * 1024 * 1024)}
        });
        writeln!(file, "{blocked}").unwrap();
        drop(file);
        let error = run_refresh_after_clear(&state).unwrap_err();
        assert!(error.contains("line limit"), "{error}");
        let storage = state.storage.lock().unwrap();
        let calls: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM usage_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(calls, 3, "prior committed calls are retained");
    }

    #[test]
    fn clear_recollection_reads_past_two_opencode_pages() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/clear-recollection-tests")
            .join(format!("opencode-{}-{}", std::process::id(), now_ms()));
        let source = root.join("opencode");
        std::fs::create_dir_all(&source).unwrap();
        let db = rusqlite::Connection::open(source.join("opencode.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,version TEXT,fork_session_id TEXT,fork_boundary TEXT);
             CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);
             INSERT INTO session_v2(id,version) VALUES ('s','2.0.32');",
        ).unwrap();
        let at = now_ms();
        let user = serde_json::json!({"time":{"created":at}});
        let assistant = serde_json::json!({"time":{"created":at,"completed":at},
            "model":{"id":"model-a","providerID":"provider-a"},
            "tokens":{"input":8,"output":2,"reasoning":1,"cache":{"read":1,"write":1}}});
        db.execute(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<100001)
             INSERT INTO session_message
             SELECT printf('%06d',n),'s',CASE WHEN n%50000=1 THEN 'assistant' ELSE 'user' END,
                    n,?1,?1,CASE WHEN n%50000=1 THEN ?2 ELSE ?3 END FROM seq",
            rusqlite::params![at, assistant.to_string(), user.to_string()],
        )
        .unwrap();
        drop(db);
        let state = Arc::new(AppState::init(root.join("llm-usage.sqlite"), "test", false).unwrap());
        {
            let mut settings = state.settings.lock().unwrap();
            settings.manual_roots_only = true;
            settings.manual_roots = vec![source.to_string_lossy().into_owned()];
        }
        state.clear_job_running.store(true, Ordering::SeqCst);
        run_refresh_after_clear(&state).unwrap();
        let storage = state.storage.lock().unwrap();
        let count: (i64, i64) = storage
            .conn()
            .query_row(
                "SELECT COUNT(*),SUM(total_tokens) FROM usage_events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, (3, 39));
        let runs: Vec<String> = storage
            .conn()
            .prepare("SELECT status FROM ingest_runs ORDER BY started_ms")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(runs, ["interrupted", "interrupted", "succeeded"]);
    }

    #[test]
    fn clear_recollection_reports_source_success_with_a_quota_write_error() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/clear-recollection-tests")
            .join(format!("quota-{}-{}", std::process::id(), now_ms()));
        let source = root.join(".codex");
        let sessions = source.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let at = jiff::Timestamp::now().to_string();
        let header = serde_json::json!({"timestamp": at, "type": "session_meta", "payload": {
            "id": "quota-test", "timestamp": at, "cli_version": "0.171.0-alpha.13.2"
        }});
        let call = serde_json::json!({"timestamp": at, "type": "token_usage_record", "payload": {
            "thread_id": "quota-test", "response_id": "quota-test", "usage": {"input_tokens": 8, "cached_input_tokens": 0,
                "cache_write_input_tokens": 0, "output_tokens": 2, "reasoning_output_tokens": 0, "total_tokens": 10}
        }});
        std::fs::write(
            sessions.join("rollout-quota.jsonl"),
            format!("{header}\n{call}\n"),
        )
        .unwrap();
        let quota = serde_json::json!({"copilotUserCache": {"v1:test": {
            "retrievedAt": at, "response": {"quota_snapshots": {"premium_interactions": {
                "quota_id": "premium_interactions", "entitlement": 100, "quota_remaining": 50,
                "percent_remaining": 50, "unlimited": false, "timestamp_utc": at
            }}}
        }}});
        std::fs::write(root.join("copilot-user-cache.json"), quota.to_string()).unwrap();
        let state = Arc::new(AppState::init(root.join("llm-usage.sqlite"), "test", false).unwrap());
        state
            .storage
            .lock()
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_quota BEFORE INSERT ON quota_history
             BEGIN SELECT RAISE(ABORT, 'injected quota storage failure'); END;",
            )
            .unwrap();
        let context = DiscoverContext {
            home_dir: None,
            env: [
                ("CODEX_HOME".into(), source.to_string_lossy().into_owned()),
                (
                    "COPILOT_CACHE_HOME".into(),
                    root.to_string_lossy().into_owned(),
                ),
            ]
            .into(),
            manual_roots: Vec::new(),
        };
        state.clear_job_running.store(true, Ordering::SeqCst);
        run_refresh_in_context(&state, TriggerKind::Manual, None, true, Some(context))
            .unwrap()
            .unwrap();
        let refresh = state.refresh.lock().unwrap();
        assert!(refresh
            .instances
            .iter()
            .any(|row| row.agent == "codex" && row.status == "succeeded" && row.added == 1));
        let quota = refresh
            .instances
            .iter()
            .find(|row| row.instance_id == "copilot-quota")
            .unwrap();
        assert_eq!(quota.status, "failed");
        assert!(quota
            .error
            .as_deref()
            .unwrap()
            .contains("injected quota storage failure"));
    }

    #[test]
    fn pending_pause_stops_automatic_reads_while_settings_wait_for_the_writer() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/plan-execution/pause-intent")
            .join(format!("{}-{}", std::process::id(), now_ms()));
        let state = AppState::init(root.join("test.sqlite"), "test", false).unwrap();
        state.settings.lock().unwrap().refresh_interval_secs = 3600;
        state.settings.lock().unwrap().pause_on_battery_saver = false;
        let writer = state.storage.lock().unwrap();
        assert!(automatic_allowed(&state));
        let first = crate::power::PauseIntent::new(&state.automatic_pause_requests);
        let second = crate::power::PauseIntent::new(&state.automatic_pause_requests);
        assert!(!automatic_allowed(&state));
        drop(first);
        assert!(
            !automatic_allowed(&state),
            "another pending pause remains active"
        );
        drop(second);
        assert!(
            automatic_allowed(&state),
            "failed/cancelled save restores persisted settings"
        );
        drop(writer);
    }

    #[test]
    fn configured_roots_only_uses_real_registry_without_implicit_environment_sources() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/plan-finalization/manual-only")
            .join(format!("{}-{}", std::process::id(), now_ms()));
        let source = root.join("source/.codex");
        std::fs::create_dir_all(source.join("sessions")).unwrap();
        let at = jiff::Timestamp::now().to_string();
        let lines = format!(
            "{}\n{}\n",
            serde_json::json!({"timestamp":at,"type":"session_meta","payload":{"id":"isolated","session_id":"isolated","timestamp":at,"originator":"codex_vscode","cli_version":"0.999.0-synthetic","model_provider":"openai","source":"vscode"}}),
            serde_json::json!({"timestamp":at,"type":"token_usage_record","payload":{"thread_id":"isolated","turn_id":"turn","session_id":"isolated","response_id":"response","usage":{"input_tokens":10,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":5,"reasoning_output_tokens":0,"total_tokens":15}}})
        );
        std::fs::write(source.join("sessions/rollout-only.jsonl"), lines).unwrap();
        let state = Arc::new(AppState::init(root.join("llm-usage.sqlite"), "test", false).unwrap());
        {
            let mut settings = state.settings.lock().unwrap();
            settings.manual_roots_only = true;
            settings.manual_roots = vec![source.to_string_lossy().into_owned()];
            settings.refresh_interval_secs = 0;
        }
        let context = discover_context(vec![source.to_string_lossy().into_owned()], true);
        assert!(context.env.is_empty());
        assert!(context.home_dir.is_none());
        assert!(run_refresh(&state, TriggerKind::Manual));
        let storage = state.storage.lock().unwrap();
        let agents: Vec<String> = storage
            .conn()
            .prepare("SELECT DISTINCT agent FROM source_instances")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(agents, vec!["codex"]);
        assert_eq!(
            storage
                .conn()
                .query_row("SELECT SUM(total_tokens) FROM usage_events", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            15
        );
        assert_eq!(
            storage
                .conn()
                .query_row("SELECT COUNT(*) FROM quota_history", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn manual_custom_schedule_and_disabled_background_use_real_registry_and_storage() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/plan-completion/scanner")
            .join(format!("{}-{}", std::process::id(), now_ms()));
        let home = root.join("home");
        let sessions = home.join(".codex/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let state =
            Arc::new(AppState::init(root.join("llm-usage.sqlite"), "test-host", false).unwrap());
        let context = DiscoverContext {
            home_dir: None,
            env: std::collections::BTreeMap::from([(
                "CODEX_HOME".into(),
                home.join(".codex").display().to_string(),
            )]),
            manual_roots: Vec::new(),
        };
        let record = |id: &str| {
            let at = jiff::Timestamp::now().to_string();
            format!(
                "{}\n{}\n",
                serde_json::json!({"timestamp":at,"type":"session_meta","payload":{"id":id,"session_id":id,"timestamp":at,"originator":"codex_vscode","cli_version":"0.999.0-synthetic","model_provider":"openai","source":"vscode"}}),
                serde_json::json!({"timestamp":at,"type":"token_usage_record","payload":{"thread_id":id,"turn_id":id,"session_id":id,"response_id":id,"usage":{"input_tokens":10,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":5,"reasoning_output_tokens":0,"total_tokens":15}}})
            )
        };
        std::fs::write(sessions.join("rollout-first.jsonl"), record("first")).unwrap();
        assert!(run_refresh_in_context(
            &state,
            TriggerKind::Manual,
            None,
            false,
            Some(context.clone())
        )
        .is_some());
        let instance: String = {
            let storage = state.storage.lock().unwrap();
            assert_eq!(
                storage
                    .conn()
                    .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            storage
                .conn()
                .query_row(
                    "SELECT instance_id FROM source_instances WHERE agent='codex'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        {
            let storage = state.storage.lock().unwrap();
            llm_usage_core::schedules::upsert_source_schedule(
                &storage,
                &llm_usage_core::schedules::SourceScheduleRule {
                    instance_id: instance.clone(),
                    rule_kind: "interval".into(),
                    interval_seconds: Some(86400),
                    time_of_day: None,
                    weekday: None,
                    tz: "UTC".into(),
                    enabled: true,
                },
                now_ms(),
                "UTC",
            )
            .unwrap();
            storage.conn().execute("INSERT INTO settings(key,value,schema_version,updated_at_ms) VALUES ('background_task','{\"enabled\":true}',1,0)", []).unwrap();
        }
        std::fs::write(sessions.join("rollout-second.jsonl"), record("second")).unwrap();
        state.settings.lock().unwrap().refresh_interval_secs = 0;
        assert!(!run_background_refresh_in_context(&state, Some(context.clone())).unwrap());
        for trigger in [
            TriggerKind::Startup,
            TriggerKind::Interval,
            TriggerKind::FixedTime,
        ] {
            assert!(
                run_refresh_in_context(&state, trigger, None, false, Some(context.clone()))
                    .is_none(),
                "paused automatic entry points must not scan"
            );
        }
        state.settings.lock().unwrap().refresh_interval_secs = 60;
        assert!(run_refresh_in_context(
            &state,
            TriggerKind::Interval,
            None,
            false,
            Some(context.clone())
        )
        .is_some());
        assert_eq!(
            state
                .storage
                .lock()
                .unwrap()
                .conn()
                .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1,
            "automatic interval excludes the not-yet-due custom source"
        );
        state.settings.lock().unwrap().refresh_interval_secs = 0;
        assert!(run_refresh_in_context(
            &state,
            TriggerKind::Manual,
            None,
            false,
            Some(context.clone())
        )
        .is_some());
        assert_eq!(
            state
                .storage
                .lock()
                .unwrap()
                .conn()
                .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2,
            "manual collection includes custom schedules even when paused"
        );
        state.settings.lock().unwrap().refresh_interval_secs = 60;
        assert!(run_refresh_in_context(
            &state,
            TriggerKind::Manual,
            None,
            false,
            Some(context.clone())
        )
        .is_some());
        let global_finished = state.refresh.lock().unwrap().last_global_finished_ms;
        let deadline: String = {
            let storage = state.storage.lock().unwrap();
            assert!(!crate::system_tasks::global_due(&storage, now_ms(), 60).unwrap());
            storage
                .conn()
                .query_row(
                    "SELECT value FROM settings WHERE key='background_global_deadline'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(
            !run_background_refresh_in_context(&state, Some(context.clone())).unwrap(),
            "GUI full scans also postpone system global ticks"
        );
        std::fs::write(sessions.join("rollout-third.jsonl"), record("third")).unwrap();
        state
            .storage
            .lock()
            .unwrap()
            .conn()
            .execute("UPDATE extraction_schedules SET next_due_at_ms=0", [])
            .unwrap();
        assert!(run_refresh_in_context(
            &state,
            TriggerKind::FixedTime,
            Some(std::collections::BTreeSet::from([instance.clone()])),
            false,
            Some(context.clone())
        )
        .is_some());
        assert_eq!(
            state.refresh.lock().unwrap().last_global_finished_ms,
            global_finished,
            "frequent source-only completions must not reset the global timer"
        );
        let storage = state.storage.lock().unwrap();
        assert_eq!(
            storage
                .conn()
                .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            3
        );
        assert_eq!(
            storage
                .conn()
                .query_row(
                    "SELECT value FROM settings WHERE key='background_global_deadline'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            deadline
        );
        drop(storage);
        {
            // No discovered usage file means the source was unvisited, without a completed outcome.
            for name in [
                "rollout-first.jsonl",
                "rollout-second.jsonl",
                "rollout-third.jsonl",
            ] {
                std::fs::remove_file(sessions.join(name)).unwrap();
            }
            state
                .storage
                .lock()
                .unwrap()
                .conn()
                .execute("UPDATE extraction_schedules SET next_due_at_ms=0", [])
                .unwrap();
            assert!(run_refresh_in_context(
                &state,
                TriggerKind::FixedTime,
                Some(std::collections::BTreeSet::from([instance.clone()])),
                false,
                Some(context)
            )
            .is_some());
            assert_eq!(
                state
                    .storage
                    .lock()
                    .unwrap()
                    .conn()
                    .query_row(
                        "SELECT next_due_at_ms FROM extraction_schedules WHERE instance_id=?1",
                        [&instance],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                0
            );
        }
        {
            let mut refresh = state.refresh.lock().unwrap();
            refresh.running = true;
        }
        assert!(!run_refresh(&state, TriggerKind::Manual));
        assert!(state.refresh.lock().unwrap().pending_manual);
    }

    #[test]
    fn merged_run_does_not_complete_a_due_source_schedule() {
        let mut report = SourceRunReport {
            instance_id: "source".into(),
            run_id: Some("existing".into()),
            start: Some(RunStart::Merged("existing".into())),
            outcome: None,
            files: Vec::new(),
            reconciliations: Vec::new(),
            finish: RunStatus::Running,
            error: None,
            can_resume: false,
        };
        assert_eq!(schedule_outcome(&report), None);
        report.finish = RunStatus::Succeeded;
        assert_eq!(schedule_outcome(&report), None);
        report.start = Some(RunStart::Started("existing".into()));
        assert_eq!(schedule_outcome(&report), Some(true));
        report.finish = RunStatus::Interrupted;
        assert_eq!(schedule_outcome(&report), None);
        report.finish = RunStatus::Failed;
        assert_eq!(schedule_outcome(&report), Some(false));
    }

    #[test]
    fn disabled_interval_never_scans_and_changes_take_effect() {
        let mut timer = IntervalSchedule::default();
        for now in [0, 5000, 10000, 1000000] {
            assert!(!timer.tick(now, 0, 0));
        }
        assert!(!timer.tick(1000000, 60, 0));
        assert!(!timer.tick(1059999, 60, 0));
        assert!(timer.tick(1060000, 60, 0));
        assert!(!timer.tick(1060001, 0, 0));
        assert!(!timer.tick(i64::MAX, 0, 0));
    }

    #[test]
    fn sleep_missed_intervals_merge_and_manual_completion_resets_due() {
        let mut timer = IntervalSchedule::default();
        assert!(!timer.tick(0, 10, 0));
        assert!(timer.tick(100000, 10, 0));
        assert!(!timer.tick(100001, 10, 0));
        assert!(!timer.tick(105000, 10, 105000));
        assert!(!timer.tick(110000, 10, 105000));
        assert!(timer.tick(115000, 10, 105000));
    }
}
