mod common;
use common::*;
use llm_usage_core::adapters::copilot_chat::CopilotChatAdapter;
use llm_usage_core::adapters::{built_in_adapters, framework::*};
use llm_usage_core::calendar::WeekStart;
use llm_usage_core::detail_exchange::{build_details, import_details};
use llm_usage_core::domain::*;
use llm_usage_core::exchange::{ExchangeKind, ExportRequest};
use llm_usage_core::ingest::commit_batch;
use llm_usage_core::jobs::{RunStatus, TriggerKind};
use llm_usage_core::model_aliases;
use llm_usage_core::pricing::{parse_snapshot_json, EstimateOptions};
use llm_usage_core::query::*;
use llm_usage_core::retention_tiered::{enforce_tiered_retention, TieredRetentionPolicy};
use llm_usage_core::storage::pricing::{CostFilters, CostSummaryRequest};
use llm_usage_core::storage::Storage;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn rollout(root: &Path, thread: &str, first: Value) -> PathBuf {
    let sessions = root.join(".codex/sessions/2026/12/01");
    std::fs::create_dir_all(&sessions).unwrap();
    let path = sessions.join(format!("rollout-{thread}.jsonl"));
    std::fs::File::create(&path).unwrap();
    append(
        &path,
        [
            json!({"type":"session_meta","payload":{
                "id":thread,"cli_version":"0.171.0-alpha.13.2","model_provider":"openai"}}),
            boundary("task_started", thread),
            json!({"type":"turn_context","payload":{"model":"synthetic-model"}}),
            first,
        ],
    );
    path
}

fn append(path: &Path, rows: impl IntoIterator<Item = Value>) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
}

fn boundary(kind: &str, turn: &str) -> Value {
    json!({"type":"event_msg","payload":{"type":kind,"turn_id":turn}})
}

fn call(thread: &str, response: &str, at: &str, output: i64) -> Value {
    json!({"type":"token_usage_record","timestamp":at,"payload":{
        "thread_id":thread,"turn_id":thread,"response_id":response,
        "usage":{"input_tokens":100,"cached_input_tokens":50,"cache_write_input_tokens":0,
            "output_tokens":output,"reasoning_output_tokens":0,"total_tokens":100+output}
    }})
}

fn scan(storage: &Mutex<Storage>, home: &Path, at: &str) {
    let adapters = built_in_adapters();
    let adapter = adapters.iter().find(|a| a.adapter_id() == "codex").unwrap();
    let reports = run_adapter_scans_parallel(
        storage,
        &[ParallelScanRequest {
            adapter: adapter.as_ref(),
            context: DiscoverContext {
                home_dir: Some(home.into()),
                ..Default::default()
            },
            config: RunConfig {
                timezone: "Asia/Shanghai".into(),
                now_ms: ts(at),
                run_id_prefix: format!("live-{}", ts(at)),
                limits: ScanLimits::default(),
                trigger: TriggerKind::Manual,
                origin_host_id: None,
            },
            filter: InstanceFilter::default(),
        }],
        None,
        Arc::new(|| true),
        None,
    );
    let reports = reports.into_iter().next().unwrap().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].finish, RunStatus::Succeeded, "{reports:?}");
}

fn request(first_day: &str, last_day: &str, granularity: Granularity) -> SummaryRequest {
    SummaryRequest {
        timezone: "Asia/Shanghai".into(),
        first_day: first_day.parse().unwrap(),
        last_day: last_day.parse().unwrap(),
        today: "2026-12-02".parse().unwrap(),
        granularity,
        week_start: WeekStart::Monday,
        retention_cutoff: None,
        filters: Filters::default(),
    }
}

#[test]
fn confirmed_response_times_are_stable_in_concurrent_open_turns() {
    let dir = TempDir::new("active-turns");
    let a = rollout(dir.path(), "a", call("a", "a1", "2026-12-01T15:55:00Z", 10));
    let b = rollout(dir.path(), "b", call("b", "b1", "2026-12-01T16:05:00Z", 20));
    let (db, storage) = temp_storage("active-turns");
    let storage = Mutex::new(storage);
    let today = request("2026-12-02", "2026-12-02", Granularity::Day);
    let trend = request("2026-12-01", "2026-12-02", Granularity::Hour);

    scan(&storage, dir.path(), "2026-12-01T16:10:00Z");
    assert_eq!(
        query_summary(&storage.lock().unwrap(), &today)
            .unwrap()
            .totals
            .total_tokens_known,
        Some(120)
    );
    // Resume with persisted file checkpoints and the original response times.
    drop(storage);
    let storage = Mutex::new(Storage::open(&db.db_path()).unwrap());
    append(
        &a,
        [
            boundary("task_complete", "someone-else"),
            call("a", "a2", "2026-12-01T17:02:00Z", 30),
        ],
    );
    scan(&storage, dir.path(), "2026-12-01T17:04:00Z");
    let revision = {
        let db = storage.lock().unwrap();
        let sums = query_summary(&db, &today).unwrap();
        assert_eq!(
            (
                sums.totals.call_count,
                sums.distinct_sessions,
                sums.totals.total_tokens_known
            ),
            (2, Some(2), Some(250))
        );
        let rows = chart_series(&db, &trend, &ChartDimension::ByAgentModel).unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.label.as_str(), r.total_tokens))
                .collect::<Vec<_>>(),
            [
                ("2026-12-01 23:00", Some(110)),
                ("2026-12-02 00:00", Some(120)),
                ("2026-12-02 01:00", Some(130))
            ]
        );
        let selection =
            query_summary_selected(&db, &trend, Some(("2026-12-02 01:00", "2026-12-02 01:00")))
                .unwrap();
        assert_eq!(
            (
                selection.distinct_sessions,
                selection.totals.total_tokens_known
            ),
            (Some(1), Some(130))
        );
        let hours = hourly_breakdown(&db, &today.timezone, today.today, &today.filters).unwrap();
        assert_eq!(hours[1].total_tokens_known, Some(130));
        sums.data_revision
    };
    scan(&storage, dir.path(), "2026-12-01T18:00:00Z");
    assert_eq!(storage.lock().unwrap().data_revision().unwrap(), revision);

    append(&a, [boundary("task_complete", "a")]);
    append(&b, [boundary("turn_aborted", "b")]);
    scan(&storage, dir.path(), "2026-12-01T18:01:00Z");
    let db = storage.lock().unwrap();
    assert_eq!(
        query_summary(&db, &today)
            .unwrap()
            .totals
            .total_tokens_known,
        Some(250)
    );
    let s = query_summary(&db, &trend).unwrap();
    assert_eq!(s.totals.total_tokens_known, Some(360));
    assert_eq!(s.periods[0].label, "2026-12-01 23:00");
    let active: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM usage_events WHERE lifecycle='partial'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active, 0);
}

#[test]
fn retention_uses_original_dates_when_a_turn_stays_open() {
    let dir = TempDir::new("active-retained");
    let a = rollout(dir.path(), "a", call("a", "a1", "2026-12-01T15:55:00Z", 10));
    append(&a, [call("a", "a2", "2026-12-01T16:02:00Z", 30)]);
    let (_, storage) = temp_storage("active-retained");
    let storage = Mutex::new(storage);
    scan(&storage, dir.path(), "2026-12-01T16:04:00Z");
    let policy = TieredRetentionPolicy {
        events_days: 1,
        ..Default::default()
    };
    let query = request("2026-12-01", "2026-12-02", Granularity::Day);
    {
        let db = storage.lock().unwrap();
        let outcome =
            enforce_tiered_retention(&db, &query.timezone, ts("2026-12-01T16:05:00Z"), &policy)
                .unwrap();
        assert_eq!(outcome.deleted_events, 1);
        let s = query_summary(&db, &query).unwrap();
        assert_eq!(s.periods[0].sums.total_tokens_known, Some(110));
        assert_eq!(s.periods[1].sums.total_tokens_known, Some(130));
    }
    append(&a, [boundary("task_complete", "a")]);
    scan(&storage, dir.path(), "2026-12-01T16:10:00Z");
    let db = storage.lock().unwrap();
    let s = query_summary(&db, &query).unwrap();
    assert_eq!(s.totals.total_tokens_known, Some(240));
    assert_eq!(s.totals.call_count, 2);
}

#[test]
fn conflicting_response_does_not_overwrite_a_confirmed_call() {
    let dir = TempDir::new("active-conflict");
    let path = rollout(dir.path(), "a", call("a", "a1", "2026-12-01T16:03:00Z", 10));
    let (_, storage) = temp_storage("active-conflict");
    let storage = Mutex::new(storage);
    scan(&storage, dir.path(), "2026-12-01T16:04:00Z");
    append(
        &path,
        [
            call("a", "a1", "2026-12-01T16:06:00Z", 500),
            boundary("task_complete", "a"),
        ],
    );
    scan(&storage, dir.path(), "2026-12-01T16:10:00Z");
    let db = storage.lock().unwrap();
    let (tokens, conflict, lifecycle): (i64, bool, String) = db
        .conn()
        .query_row(
            "SELECT total_tokens, conflict, lifecycle FROM usage_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((tokens, conflict, lifecycle.as_str()), (110, true, "final"));
}

fn write_copilot_log(path: &Path, session_id: &str, requests: Vec<Value>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            "{}\n",
            json!({"kind":0,"v":{"version":3,"sessionId":session_id,"requests":requests}})
        ),
    )
    .unwrap();
}

fn scan_copilot(
    storage: &Storage,
    root: &Path,
    tz: &str,
    now_ms: i64,
    host: Option<&str>,
) -> Vec<SourceRunReport> {
    let reports = run_adapter_scan(
        storage,
        &CopilotChatAdapter::new(),
        &DiscoverContext {
            home_dir: None,
            env: Default::default(),
            manual_roots: vec![root.to_path_buf()],
        },
        &RunConfig {
            timezone: tz.into(),
            now_ms,
            limits: ScanLimits::default(),
            trigger: TriggerKind::Manual,
            run_id_prefix: format!("copilot-live-{now_ms}"),
            origin_host_id: host.map(str::to_string),
        },
    )
    .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].finish, RunStatus::Succeeded, "{reports:?}");
    reports
}

fn utc_request(first_day: &str, last_day: &str, granularity: Granularity) -> SummaryRequest {
    SummaryRequest {
        timezone: "UTC".into(),
        first_day: first_day.parse().unwrap(),
        last_day: last_day.parse().unwrap(),
        today: last_day.parse().unwrap(),
        granularity,
        week_start: WeekStart::Monday,
        retention_cutoff: None,
        filters: Filters::default(),
    }
}

#[test]
fn copilot_chat_pending_turns_lifecycle_reopen_unchanged_and_settlement() {
    let dir = TempDir::new("copilot-live-lifecycle");
    let file = dir.path().join("chatSessions/s-live.jsonl");
    let t_day1 = ts("2026-12-01T23:50:00Z");
    let t_round1 = ts("2026-12-02T00:05:00Z");
    let t_scan1 = ts("2026-12-02T00:06:00Z");
    let t_scan2 = ts("2026-12-02T00:08:00Z");
    let t_scan3 = ts("2026-12-02T00:12:00Z");
    let t_scan4 = ts("2026-12-02T00:16:00Z");
    let t_done = ts("2026-12-02T00:20:00Z");

    let mut req_a = json!({
        "requestId": "req-a",
        "agent": {"id": "github.copilot.editsAgent"},
        "timestamp": t_day1,
        "promptTokens": 100,
        "completionTokens": 25,
        "modelState": {"value": 0},
        "result": {"metadata": {"resolvedModel": "gpt-5.5", "toolCallRounds": [
            {"id": "ra1", "modelId": "gpt-5.5", "timestamp": t_round1}
        ]}}
    });
    let mut req_b = json!({
        "requestId": "req-b",
        "agent": {"id": "github.copilot.editsAgent"},
        "timestamp": t_day1 + 1_000,
        "promptTokens": 60,
        "completionTokens": 10,
        "modelState": {"value": 4},
        "result": {"metadata": {"resolvedModel": "gpt-5.5"}}
    });
    write_copilot_log(&file, "sess-live", vec![req_a.clone(), req_b.clone()]);

    let (db, storage) = temp_storage("copilot-live-lifecycle");
    scan_copilot(&storage, &file, "UTC", t_scan1, None);
    let rev1 = storage.data_revision().unwrap();

    // Turn A is placed at its Day 2 round timestamp; Turn B stays at its Day 1 initial timestamp.
    let day1 = query_summary(
        &storage,
        &utc_request("2026-12-01", "2026-12-01", Granularity::Day),
    )
    .unwrap();
    let day2 = query_summary(
        &storage,
        &utc_request("2026-12-02", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(
        (day1.totals.call_count, day1.totals.output_total_known),
        (0, Some(10))
    );
    assert_eq!(
        (day2.totals.call_count, day2.totals.output_total_known),
        (1, Some(25))
    );

    let detail_day2 = event_details(
        &storage,
        &EventDetailRequest {
            timezone: "UTC".into(),
            from_ms: ts("2026-12-02T00:00:00Z"),
            to_ms: ts("2026-12-03T00:00:00Z"),
            offset: 0,
            limit: 10,
            filters: Filters::default(),
        },
    )
    .unwrap();
    assert_eq!(detail_day2.total_count, 2);
    let obs_row = detail_day2
        .rows
        .iter()
        .find(|r| r.output_total == Some(25))
        .unwrap();
    assert_eq!(obs_row.occurred_at_ms, t_round1);
    assert_eq!(obs_row.live_source_ms, Some(t_day1));
    assert_eq!(obs_row.lifecycle, "partial");

    // Reopen from disk and rescan unchanged: revision and timestamps stay stable.
    drop(storage);
    let storage = Storage::open(&db.db_path()).unwrap();
    scan_copilot(&storage, &file, "UTC", t_scan2, None);
    assert_eq!(storage.data_revision().unwrap(), rev1);

    // Updating only Turn B's counters without a round moves Turn B to now_ms while leaving Turn A untouched.
    req_b["completionTokens"] = json!(18);
    append(
        &file,
        [json!({"kind":1,"k":["requests",1,"completionTokens"],"v":18})],
    );
    scan_copilot(&storage, &file, "UTC", t_scan3, None);
    let day1 = query_summary(
        &storage,
        &utc_request("2026-12-01", "2026-12-01", Granularity::Day),
    )
    .unwrap();
    let day2 = query_summary(
        &storage,
        &utc_request("2026-12-02", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(day1.totals.output_total_known, None);
    assert_eq!(
        (day2.totals.call_count, day2.totals.output_total_known),
        (1, Some(43))
    );

    // Switching Turn A to modelTotals while pending replaces its default observation via tombstone.
    req_a["modelTotals"] = json!([
        {"model": "gpt-5.5", "inputTokens": 400, "cachedTokens": 100, "outputTokens": 50}
    ]);
    append(
        &file,
        [json!({"kind":1,"k":["requests",0,"modelTotals"],"v":req_a["modelTotals"]})],
    );
    scan_copilot(&storage, &file, "UTC", t_scan4, None);
    let day2 = query_summary(
        &storage,
        &utc_request("2026-12-02", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(day2.totals.output_total_known, Some(68));
    assert_eq!(day2.totals.input_total_known, Some(460));

    // Settle Turn A (completed on Day 2) and cancel Turn B (no completedAt -> settles back to Day 1).
    append(
        &file,
        [
            json!({"kind":1,"k":["requests",0,"modelState"],"v":{"value":1,"completedAt":t_done}}),
            json!({"kind":1,"k":["requests",1,"modelState"],"v":{"value":2}}),
        ],
    );
    scan_copilot(&storage, &file, "UTC", t_done + 1_000, None);
    let day1 = query_summary(
        &storage,
        &utc_request("2026-12-01", "2026-12-01", Granularity::Day),
    )
    .unwrap();
    let day2 = query_summary(
        &storage,
        &utc_request("2026-12-02", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(day1.totals.output_total_known, Some(18));
    assert_eq!(
        (
            day2.totals.call_count,
            day2.totals.output_total_known,
            day2.totals.input_total_known
        ),
        (1, Some(50), Some(400))
    );
    let settled_details = event_details(
        &storage,
        &EventDetailRequest {
            timezone: "UTC".into(),
            from_ms: ts("2026-12-01T00:00:00Z"),
            to_ms: ts("2026-12-03T00:00:00Z"),
            offset: 0,
            limit: 10,
            filters: Filters::default(),
        },
    )
    .unwrap();
    assert!(settled_details
        .rows
        .iter()
        .all(|r| r.live_source_ms.is_none()));
    assert!(settled_details.rows.iter().all(|r| r.lifecycle == "final"));

    // Legacy SCAN_POLICY_VERSION = 1 triggers one idempotent replay on an unchanged file.
    storage
        .conn()
        .execute(
            "UPDATE ingestion_checkpoints
             SET parse_context = json_set(parse_context, '$.scan_policy_version', 1)
             WHERE parse_context IS NOT NULL",
            [],
        )
        .unwrap();
    scan_copilot(&storage, &file, "UTC", t_done + 2_000, None);
    let total_both = query_summary(
        &storage,
        &utc_request("2026-12-01", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(
        (
            total_both.totals.call_count,
            total_both.totals.output_total_known
        ),
        (1, Some(68))
    );
    let rev_after_policy = storage.data_revision().unwrap();
    scan_copilot(&storage, &file, "UTC", t_done + 3_000, None);
    assert_eq!(storage.data_revision().unwrap(), rev_after_policy);
}

#[test]
fn copilot_chat_archived_live_guard_blocks_overlap_and_survives_parser_upgrade() {
    let dir = TempDir::new("copilot-archived-live");
    let file = dir.path().join("chatSessions/s-arch.jsonl");
    let t_day1 = ts("2026-12-01T23:50:00Z");
    let t_day2 = ts("2026-12-02T00:20:00Z");
    write_copilot_log(
        &file,
        "sess-arch",
        vec![json!({
            "requestId": "req-arch",
            "agent": {"id": "github.copilot.editsAgent"},
            "timestamp": t_day1,
            "promptTokens": 100,
            "completionTokens": 25,
            "modelState": {"value": 0},
            "result": {"metadata": {"resolvedModel": "gpt-5.5"}}
        })],
    );
    let (_, storage) = temp_storage("copilot-archived-live");
    let reports = scan_copilot(&storage, &file, "UTC", ts("2026-12-01T23:55:00Z"), None);
    let instance_id = reports[0].instance_id.clone();

    let policy = TieredRetentionPolicy {
        events_days: 1,
        ..Default::default()
    };
    let ret =
        enforce_tiered_retention(&storage, "UTC", ts("2026-12-02T00:05:00Z"), &policy).unwrap();
    assert_eq!(ret.deleted_events, 1);

    // Upgrading parser_version/supported_versions resets scan checkpoints but must keep archived-live guards.
    upsert_source_instance(
        &storage,
        &SourceInstanceInput {
            instance_id: instance_id.clone(),
            agent: "vscode-copilot-chat".into(),
            host_application: Some("VS Code".into()),
            locality_basis: LocalityBasis::LocalFilesystem,
            attribution_status: AttributionStatus::Verified,
            exclusion_reason: None,
            format: "copilot-chat-session-jsonl".into(),
            location_hint: Some(file.to_string_lossy().into_owned()),
            parser_version: "vscode-copilot-chat-session-log-99".into(),
            capabilities: json!({"supported_versions": ["v3", "v4"]}),
            health: "active".into(),
            origin_host_id: None,
        },
        ts("2026-12-02T00:10:00Z"),
    )
    .unwrap();
    let guard_count: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM ingestion_checkpoints WHERE instance_id=?1 AND scope_key LIKE 'archived-live:%'",
            [&instance_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(guard_count, 1);

    // Late completion with modelTotals on Day 2 overlaps the sealed Day 1 observation and is blocked,
    // while an independent new toolCallRound on Day 2 is still counted as a call.
    append(
        &file,
        [
            json!({"kind":1,"k":["requests",0,"modelTotals"],"v":[{"model":"gpt-5.5","inputTokens":500,"outputTokens":90}]}),
            json!({"kind":1,"k":["requests",0,"modelState"],"v":{"value":1,"completedAt":t_day2}}),
            json!({"kind":1,"k":["requests",0,"result"],"v":{"metadata":{"resolvedModel":"gpt-5.5","toolCallRounds":[{"id":"r-day2","modelId":"gpt-5.5","timestamp":t_day2}]}}}),
        ],
    );
    let late = scan_copilot(&storage, &file, "UTC", t_day2 + 1_000, None);
    assert_eq!(late[0].outcome.as_ref().unwrap().skipped, 1);
    assert_eq!(late[0].outcome.as_ref().unwrap().added, 1);
    let has_diag: bool = storage
        .conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM diagnostics WHERE code='live_snapshot_already_archived')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(has_diag);
    let both = query_summary(
        &storage,
        &utc_request("2026-12-01", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(both.totals.output_total_known, Some(25));
    assert_eq!(both.totals.call_count, 1);
}

#[test]
fn copilot_chat_expired_replacement_preserves_retained_live_observation() {
    let dir = TempDir::new("copilot-expired-tombstone");
    let file = dir.path().join("chatSessions/s-exp.jsonl");
    let t_day1 = ts("2026-12-01T23:50:00Z");
    let t_day2_round = ts("2026-12-02T00:05:00Z");
    write_copilot_log(
        &file,
        "sess-exp",
        vec![json!({
            "requestId": "req-exp",
            "agent": {"id": "github.copilot.editsAgent"},
            "timestamp": t_day1,
            "promptTokens": 120,
            "completionTokens": 45,
            "modelState": {"value": 0},
            "result": {"metadata": {"resolvedModel": "gpt-5.5", "toolCallRounds": [
                {"id": "r1", "modelId": "gpt-5.5", "timestamp": t_day2_round}
            ]}}
        })],
    );
    let (_, storage) = temp_storage("copilot-expired-tombstone");
    scan_copilot(&storage, &file, "UTC", ts("2026-12-02T00:06:00Z"), None);

    // Seal Day 1 while retaining Day 2's live observation.
    let policy = TieredRetentionPolicy {
        events_days: 1,
        ..Default::default()
    };
    enforce_tiered_retention(&storage, "UTC", ts("2026-12-02T00:10:00Z"), &policy).unwrap();

    // Cancelling without completedAt and switching to modelTotals produces an expired Day 1
    // replacement plus a tombstone for Day 2's default key; both must be skipped so Day 2 survives.
    append(
        &file,
        [
            json!({"kind":1,"k":["requests",0,"modelTotals"],"v":[{"model":"gpt-5.5","inputTokens":300,"outputTokens":70}]}),
            json!({"kind":1,"k":["requests",0,"modelState"],"v":{"value":2}}),
        ],
    );
    let res = scan_copilot(&storage, &file, "UTC", ts("2026-12-02T00:15:00Z"), None);
    assert!(res[0].outcome.as_ref().unwrap().skipped >= 2);
    let day2 = query_summary(
        &storage,
        &utc_request("2026-12-02", "2026-12-02", Granularity::Day),
    )
    .unwrap();
    assert_eq!(
        (day2.totals.call_count, day2.totals.output_total_known),
        (1, Some(45))
    );
}

#[test]
fn copilot_otel_authority_excludes_cross_day_live_observation_and_invalidates_period() {
    let dir = TempDir::new("copilot-otel-live-authority");
    let file = dir.path().join("chatSessions/s-otel.jsonl");
    // Sunday 2026-11-29 (2026-W48) -> Monday 2026-11-30 (2026-W49).
    let t_sun = ts("2026-11-29T23:50:00Z");
    let t_mon = ts("2026-11-30T00:05:00Z");
    write_copilot_log(
        &file,
        "sess-otel",
        vec![json!({
            "requestId": "req-otel",
            "agent": {"id": "github.copilot.editsAgent"},
            "timestamp": t_sun,
            "promptTokens": 100,
            "completionTokens": 40,
            "modelState": {"value": 0},
            "result": {"metadata": {"resolvedModel": "gpt-5.5", "toolCallRounds": [
                {"id": "r-sun", "modelId": "gpt-5.5", "timestamp": t_sun + 5_000},
                {"id": "r-mon", "modelId": "gpt-5.5", "timestamp": t_mon}
            ]}}
        })],
    );
    let (_, storage) = temp_storage("copilot-otel-live-authority");
    scan_copilot(
        &storage,
        &file,
        "UTC",
        ts("2026-11-30T00:06:00Z"),
        Some("host-1"),
    );

    // Materialize completed weeks 2026-W48 and 2026-W49 while keeping details unsealed.
    let policy = TieredRetentionPolicy {
        events_days: 14,
        ..Default::default()
    };
    enforce_tiered_retention(&storage, "UTC", ts("2026-12-07T00:05:00Z"), &policy).unwrap();
    let w49_rows: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM period_usage WHERE granularity='week' AND period_key='2026-W49'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        w49_rows > 0,
        "expected materialized 2026-W49 period row before OTel arrival"
    );

    let otel_instance = "otel-file@test";
    upsert_source_instance(
        &storage,
        &SourceInstanceInput {
            instance_id: otel_instance.into(),
            agent: "vscode-copilot-chat".into(),
            host_application: Some("VS Code".into()),
            locality_basis: LocalityBasis::LocalFilesystem,
            attribution_status: AttributionStatus::Verified,
            exclusion_reason: None,
            format: "otel-spans-file".into(),
            location_hint: None,
            parser_version: "otel-spans-file-2".into(),
            capabilities: json!({}),
            health: "active".into(),
            origin_host_id: Some("host-1".into()),
        },
        ts("2026-12-07T00:10:00Z"),
    )
    .unwrap();
    let mut span = with_tokens(
        evt(otel_instance, "otel:trace-1:span-1", t_sun + 1_000),
        150,
        50,
    );
    span.agent = "vscode-copilot-chat".into();
    span.parser_version = "otel-spans-file-2".into();
    span.session_id = Some("sess-otel".into());
    span.origin_call_id = Some("otel-span:[\"trace-1\",\"span-1\"]".into());
    span.provider_id = Some("github-copilot".into());
    span.model_raw = Some("gpt-5.5".into());
    commit_batch(
        &storage,
        &batch(otel_instance, "UTC", ts("2026-12-07T00:10:00Z"), vec![span]),
        None,
    )
    .unwrap();

    // Native cross-day live_observation on Monday and Sunday's native round are excluded under Sunday OTel authority,
    // while Monday's native round (on a day without OTel spans) remains verified.
    let status_of = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT attribution_status, exclusion_reason FROM usage_events WHERE source_record_key=?1",
                [key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(
        status_of("vscode-chat:sess-otel:req-otel"),
        (
            "excluded".into(),
            Some("copilot_otel_session_authority".into())
        )
    );
    assert_eq!(
        status_of("vscode-chat:sess-otel:req-otel#round:r-sun"),
        (
            "excluded".into(),
            Some("copilot_otel_session_authority".into())
        )
    );
    assert_eq!(
        status_of("vscode-chat:sess-otel:req-otel#round:r-mon"),
        ("verified".into(), None)
    );

    // Weekly summary must not retain stale native tokens from materialized 2026-W49 period_usage.
    let week = query_summary(
        &storage,
        &utc_request("2026-11-23", "2026-12-06", Granularity::Week),
    )
    .unwrap();
    assert_eq!(
        (
            week.totals.call_count,
            week.totals.input_total_known,
            week.totals.output_total_known
        ),
        (2, Some(150), Some(50))
    );
}

#[test]
fn cross_week_and_cross_month_live_move_invalidates_materialized_period_usage() {
    let (_, storage) = temp_storage("live-period-invalidation");
    storage
        .ensure_seed_price_snapshot(ts("2026-12-01T00:00:00Z"))
        .unwrap();
    let instance = "kilo@period-test";
    upsert_source_instance(
        &storage,
        &SourceInstanceInput {
            instance_id: instance.into(),
            agent: "kilo-code".into(),
            host_application: None,
            locality_basis: LocalityBasis::LocalFilesystem,
            attribution_status: AttributionStatus::Verified,
            exclusion_reason: None,
            format: "kilo-sqlite".into(),
            location_hint: None,
            parser_version: "kilo-message-tokens-4".into(),
            capabilities: json!({}),
            health: "active".into(),
            origin_host_id: Some("host-1".into()),
        },
        ts("2026-11-29T23:55:00Z"),
    )
    .unwrap();

    // Start on Sunday 2026-11-29 (2026-W48, 2026-11) as a partial live observation.
    let t_sun = ts("2026-11-29T23:50:00Z");
    let t_mon = ts("2026-11-30T00:10:00Z");
    let t_dec = ts("2026-12-01T00:10:00Z");
    let mut live = with_tokens(
        evt(instance, "kilo:msg:cross-period", t_sun),
        100_000,
        20_000,
    );
    live.usage.input_uncached = Some(100_000);
    live.quality.input_uncached = FieldQuality::Reported;
    live.agent = "kilo-code".into();
    live.provider_id = Some("openai".into());
    live.model_raw = Some("gpt-5.5".into());
    live.lifecycle = Lifecycle::Partial;
    live.time_basis = TimeBasis::LiveObservation;
    live.source_time = Some(t_sun.to_string());
    live.source_revision = Some(t_sun);
    commit_batch(
        &storage,
        &batch(instance, "UTC", t_sun + 1_000, vec![live.clone()]),
        None,
    )
    .unwrap();

    // Materialize 2026-W48 and 2026-11 in period_usage while keeping 2026-11-29 unsealed.
    let policy = TieredRetentionPolicy {
        events_days: 7,
        ..Default::default()
    };
    enforce_tiered_retention(&storage, "UTC", ts("2026-12-01T00:05:00Z"), &policy).unwrap();
    let materialized: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM period_usage WHERE instance_id=?1",
            [instance],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        materialized >= 2,
        "expected week and month period_usage rows"
    );

    // Move live observation into Monday 2026-11-30 (2026-W49), then settle on Tuesday 2026-12-01 (2026-12).
    live.occurred_at_ms = t_mon;
    live.source_revision = Some(t_mon);
    live.usage.output_total = Some(30_000);
    live.usage.total_tokens = Some(130_000);
    commit_batch(
        &storage,
        &batch(instance, "UTC", t_mon + 1_000, vec![live.clone()]),
        None,
    )
    .unwrap();

    let mut settled = live;
    settled.occurred_at_ms = t_dec;
    settled.time_basis = TimeBasis::SourceCompletion;
    settled.lifecycle = Lifecycle::Final;
    settled.source_time = Some(t_dec.to_string());
    settled.source_revision = Some(t_dec);
    settled.usage.output_total = Some(40_000);
    settled.usage.total_tokens = Some(140_000);
    commit_batch(
        &storage,
        &batch(instance, "UTC", t_dec + 1_000, vec![settled]),
        None,
    )
    .unwrap();

    for granularity in [Granularity::Day, Granularity::Week, Granularity::Month] {
        let s = query_summary(
            &storage,
            &utc_request("2026-11-01", "2026-12-31", granularity),
        )
        .unwrap();
        assert_eq!(
            (s.totals.call_count, s.totals.total_tokens_known),
            (1, Some(140_000)),
            "granularity={granularity:?}"
        );
    }

    // Current-reference weekly/monthly cost views must also reflect only the single settled event.
    let cost_req = CostSummaryRequest {
        timezone: "UTC".into(),
        first_day: "2026-11-01".into(),
        last_day: "2026-12-31".into(),
        filters: CostFilters::default(),
        now_ms: t_dec + 5_000,
        options: EstimateOptions::default(),
    };
    for granularity in [Granularity::Week, Granularity::Month] {
        let c = storage
            .cost_summary_for_view(&cost_req, None, granularity, WeekStart::Monday)
            .unwrap();
        let priced: i64 = c.current_sim.rows.iter().map(|r| r.priced_tokens).sum();
        assert_eq!(priced, 140_000, "cost granularity={granularity:?}");
    }
}

#[test]
fn live_observation_pricing_and_event_details_use_source_time_and_settle_cleanly() {
    let (_, storage) = temp_storage("live-pricing-details");
    storage
        .ensure_seed_price_snapshot(ts("2026-12-01T00:00:00Z"))
        .unwrap();
    let custom_snapshot = parse_snapshot_json(
        &json!({
            "format": "llm-usage-price-snapshot/1",
            "snapshot": {
                "id": "manual-live-test",
                "source_type": "manual",
                "fetched_at": "2026-12-01"
            },
            "rows": [{
                "price_id": "p-live-model",
                "provider_id": "prov-live",
                "model": "live-alias-model",
                "region": "global",
                "channel": "direct",
                "effective_from": "2026-01-01",
                "currency": "USD",
                "input": 10000,
                "output": 20000,
                "official_vendor": true
            }]
        })
        .to_string(),
    )
    .unwrap();
    storage
        .import_price_snapshot(&custom_snapshot, ts("2026-12-01T00:00:00Z"))
        .unwrap();

    // Import time-scoped display alias rules that change at the Day 1 -> Day 2 boundary.
    let alias_catalog = json!({
        "schema_version": 1,
        "rule_version": "live-test-v1",
        "published_at": "2026-12-01T00:00:00Z",
        "aliases": [
            {
                "agent": "kilo-code",
                "key": "live-alias-model",
                "provider_id": "prov-live",
                "display_name": "Alias Day 1",
                "effective_from": "2026-12-01T00:00:00Z",
                "effective_until": "2026-12-02T00:00:00Z",
                "basis": "user_override"
            },
            {
                "agent": "kilo-code",
                "key": "live-alias-model",
                "provider_id": "prov-live",
                "display_name": "Alias Day 2",
                "effective_from": "2026-12-02T00:00:00Z",
                "basis": "user_override"
            }
        ]
    })
    .to_string();
    model_aliases::import_catalog(
        &storage,
        &alias_catalog,
        ts("2026-12-02T00:00:00Z"),
        "manual",
        None,
        false,
    )
    .unwrap();

    let instance = "kilo@pricing-test";
    let t_day1 = ts("2026-12-01T23:50:00Z");
    let t_day2 = ts("2026-12-02T01:05:00Z");
    let mut live = with_tokens(evt(instance, "kilo:msg:live-cost", t_day2), 100_000, 50_000);
    live.usage.input_uncached = Some(100_000);
    live.quality.input_uncached = FieldQuality::Reported;
    live.agent = "kilo-code".into();
    live.provider_id = Some("prov-live".into());
    live.model_raw = Some("live-alias-model".into());
    live.lifecycle = Lifecycle::Partial;
    live.time_basis = TimeBasis::LiveObservation;
    live.source_time = Some(t_day1.to_string());
    live.source_revision = Some(t_day2);

    // Also include a dynamic-alias event (kimi-for-coding) whose source_time predates 2026-09-11
    // while placement is on 2026-09-11; dynamic alias resolution must use source_time.
    let t_pre_alias = ts("2026-09-10T23:55:00Z");
    let t_post_alias = ts("2026-09-11T00:05:00Z");
    let mut dyn_live = with_tokens(
        evt(instance, "kilo:msg:kimi-dyn", t_post_alias),
        10_000,
        5_000,
    );
    dyn_live.agent = "kilo-code".into();
    dyn_live.provider_id = Some("moonshot".into());
    dyn_live.model_raw = Some("kimi-for-coding".into());
    dyn_live.lifecycle = Lifecycle::Partial;
    dyn_live.time_basis = TimeBasis::LiveObservation;
    dyn_live.source_time = Some(t_pre_alias.to_string());
    dyn_live.source_revision = Some(t_post_alias);

    commit_batch(
        &storage,
        &batch(
            instance,
            "UTC",
            t_day2 + 1_000,
            vec![live.clone(), dyn_live],
        ),
        None,
    )
    .unwrap();

    // Dynamic alias evaluated at source_time (2026-09-10) stays unresolved instead of matching kimi-k2.8-preview.
    let dyn_cost = storage
        .cost_summary(&CostSummaryRequest {
            timezone: "UTC".into(),
            first_day: "2026-09-11".into(),
            last_day: "2026-09-11".into(),
            filters: CostFilters::default(),
            now_ms: ts("2026-12-02T02:00:00Z"),
            options: EstimateOptions::default(),
        })
        .unwrap();
    assert!(dyn_cost
        .current_sim
        .rows
        .iter()
        .all(|r| r.currency.is_empty()));

    // recompute_cost_day must skip live_observation rows until they settle.
    let day_out = storage
        .recompute_cost_day(
            "UTC",
            "2026-12-02",
            t_day2 + 2_000,
            &EstimateOptions::default(),
        )
        .unwrap();
    assert_eq!(day_out.estimated_rows, 0);

    // current_sim includes the live observation at its Day 2 placement (both daily and hourly).
    let cost_req = CostSummaryRequest {
        timezone: "UTC".into(),
        first_day: "2026-12-02".into(),
        last_day: "2026-12-02".into(),
        filters: CostFilters::default(),
        now_ms: t_day2 + 2_000,
        options: EstimateOptions::default(),
    };
    let live_cost = storage
        .cost_summary_selected(&cost_req, Some(("2026-12-02 01:00", "2026-12-02 01:00")))
        .unwrap();
    assert!(live_cost.at_time.rows.is_empty());
    let usd = live_cost
        .current_sim
        .rows
        .iter()
        .find(|r| r.currency == "USD")
        .unwrap();
    assert_eq!(usd.priced_tokens, 150_000);
    assert_eq!(usd.total_amount_minor, 20);

    // event_details returns live_source_ms and resolves display_model at source_time (Day 1).
    let details = event_details(
        &storage,
        &EventDetailRequest {
            timezone: "UTC".into(),
            from_ms: ts("2026-12-02T00:00:00Z"),
            to_ms: ts("2026-12-03T00:00:00Z"),
            offset: 0,
            limit: 10,
            filters: Filters::default(),
        },
    )
    .unwrap();
    assert_eq!(details.rows.len(), 1);
    assert_eq!(details.rows[0].live_source_ms, Some(t_day1));
    assert_eq!(
        details.rows[0].display_model.as_deref(),
        Some("Alias Day 1")
    );

    // Once settled on Day 2, recompute_cost_day stores at_time and event_details uses Day 2.
    let mut settled = live;
    settled.lifecycle = Lifecycle::Final;
    settled.time_basis = TimeBasis::SourceCompletion;
    settled.source_time = Some((t_day2 + 60_000).to_string());
    settled.occurred_at_ms = t_day2 + 60_000;
    settled.source_revision = Some(t_day2 + 60_000);
    commit_batch(
        &storage,
        &batch(instance, "UTC", t_day2 + 70_000, vec![settled]),
        None,
    )
    .unwrap();
    let day_out = storage
        .recompute_cost_day(
            "UTC",
            "2026-12-02",
            t_day2 + 71_000,
            &EstimateOptions::default(),
        )
        .unwrap();
    assert_eq!(day_out.estimated_rows, 1);
    let settled_cost = storage.cost_summary(&cost_req).unwrap();
    let at_time_usd = settled_cost
        .at_time
        .rows
        .iter()
        .find(|r| r.currency == "USD")
        .unwrap();
    assert_eq!(at_time_usd.total_amount_minor, 20);

    let details_after = event_details(
        &storage,
        &EventDetailRequest {
            timezone: "UTC".into(),
            from_ms: ts("2026-12-02T00:00:00Z"),
            to_ms: ts("2026-12-03T00:00:00Z"),
            offset: 0,
            limit: 10,
            filters: Filters::default(),
        },
    )
    .unwrap();
    assert_eq!(details_after.rows[0].live_source_ms, None);
    assert_eq!(
        details_after.rows[0].display_model.as_deref(),
        Some("Alias Day 2")
    );
}

#[test]
fn live_observation_round_trips_through_detail_exchange() {
    let (_, src) = temp_storage("live-exchange-src");
    let (_, dst) = temp_storage("live-exchange-dst");
    let instance = "kilo@exchange-live";
    let t_day1 = ts("2026-12-01T23:55:00Z");
    let t_day2 = ts("2026-12-02T00:08:00Z");
    let host_id = src.ensure_local_host("host-src", t_day2).unwrap();
    dst.ensure_local_host("host-dst", t_day2).unwrap();
    upsert_source_instance(
        &src,
        &SourceInstanceInput {
            instance_id: instance.into(),
            agent: "kilo-code".into(),
            host_application: None,
            locality_basis: LocalityBasis::LocalFilesystem,
            attribution_status: AttributionStatus::Verified,
            exclusion_reason: None,
            format: "kilo-sqlite".into(),
            location_hint: None,
            parser_version: "kilo-message-tokens-4".into(),
            capabilities: json!({}),
            health: "active".into(),
            origin_host_id: Some(host_id),
        },
        t_day2,
    )
    .unwrap();
    let mut live = with_tokens(evt(instance, "kilo:msg:export-live", t_day2), 500, 120);
    live.agent = "kilo-code".into();
    live.lifecycle = Lifecycle::Partial;
    live.time_basis = TimeBasis::LiveObservation;
    live.source_time = Some(t_day1.to_string());
    live.source_revision = Some(t_day2);
    commit_batch(
        &src,
        &batch(instance, "UTC", t_day2 + 1_000, vec![live]),
        None,
    )
    .unwrap();

    let pkg = build_details(
        &src,
        &ExportRequest {
            timezone: "UTC".into(),
            from_ms: ts("2026-12-01T00:00:00Z"),
            to_ms: ts("2026-12-03T00:00:00Z"),
            instances: None,
            redact_hostnames: false,
            kind: ExchangeKind::FullSnapshot,
            batch_id: "batch-live-export".into(),
        },
        t_day2 + 2_000,
    )
    .unwrap();
    let encoded = serde_json::to_string(&pkg).unwrap();
    let decoded = serde_json::from_str(&encoded).unwrap();
    let imported = import_details(&dst, &decoded, t_day2 + 3_000).unwrap();
    assert_eq!(imported.details_added, 1);

    let details = event_details(
        &dst,
        &EventDetailRequest {
            timezone: "UTC".into(),
            from_ms: ts("2026-12-02T00:00:00Z"),
            to_ms: ts("2026-12-03T00:00:00Z"),
            offset: 0,
            limit: 10,
            filters: Filters::default(),
        },
    )
    .unwrap();
    assert_eq!(details.rows.len(), 1);
    assert_eq!(details.rows[0].occurred_at_ms, t_day2);
    assert_eq!(details.rows[0].live_source_ms, Some(t_day1));
    assert_eq!(details.rows[0].lifecycle, "partial");
    assert_eq!(details.rows[0].total_tokens, Some(620));
}
