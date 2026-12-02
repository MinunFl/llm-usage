mod common;

use common::*;
use llm_usage_core::adapters::framework::ScanLimits;
use serde_json::{json, Value};
use std::io::Write;

const VERSION: &str = "0.171.0-alpha.13.2";
const START: &str = "2026-11-30T01:00:00Z";
const LATER: &str = "2026-12-02T01:00:00Z";
const END: &str = "2026-12-02T01:00:01Z";

fn header(prefix: bool) -> Value {
    let mut value = json!({"type":"session_meta","payload":{"id":"local","cli_version":VERSION,
        "history_mode":"paginated","timestamp":START}});
    if prefix {
        value["payload"]["history_base"] =
            json!({"thread_id":"base","end_ordinal_exclusive":11,"end_byte_offset":1024});
    }
    value
}

fn usage(n: i64) -> Value {
    json!({"input_tokens":n,"cached_input_tokens":0,"cache_write_input_tokens":0,
        "output_tokens":0,"reasoning_output_tokens":0,"total_tokens":n})
}

fn snapshot(t: &str, n: i64) -> Value {
    json!({"timestamp":t,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":usage(n)}}})
}

fn call(t: &str, id: &str, n: i64) -> Value {
    json!({"timestamp":t,"type":"token_usage_record","payload":{"thread_id":"local","response_id":id,"usage":usage(n)}})
}

fn lines(items: &[Value]) -> String {
    items.iter().map(|v| format!("{v}\n")).collect()
}

#[test]
fn old_rollout_counts_usage_by_timestamp_after_a_settings_only_append() {
    const NOVEMBER: &str = "2026-11-02T07:19:38Z";
    let dir = TempDir::new("codex-settings-tail");
    let mut meta = header(false);
    meta["payload"]["cli_version"] = json!("0.166.0-alpha.5.1");
    meta["payload"]["timestamp"] = json!(NOVEMBER);
    let folder = dir.path().join("sessions/2026/11/02");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("rollout-old.jsonl");
    std::fs::write(
        &path,
        lines(&[
            meta,
            call(NOVEMBER, "november", 33),
            snapshot(NOVEMBER, 33),
            json!({"type":"event_msg","timestamp":NOVEMBER,"payload":{"type":"task_complete"}}),
        ]),
    )
    .unwrap();
    let (_db, storage) = temp_storage("codex-settings-tail");
    let now = ts(END);
    run_codex(&storage, dir.path(), now);
    storage
        .conn()
        .execute_batch(
            "UPDATE source_instances SET capabilities = json_remove(capabilities, '$.supported_versions[1]');
             UPDATE source_files SET status = 'active_compat';",
        )
        .unwrap();
    let upgraded = run_codex(&storage, dir.path(), now + 1);
    assert_eq!(upgraded[0].files[0].lines_read, 4);
    let status: String = storage
        .conn()
        .query_row("SELECT status FROM source_files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "active");
    let append = |records: &[Value]| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(lines(records).as_bytes())
            .unwrap();
    };
    append(&[json!({"type":"event_msg","timestamp":LATER,
        "payload":{"type":"thread_settings_applied","thread_id":"local","thread_settings":{}}})]);
    let metadata = run_codex(&storage, dir.path(), now + 2);
    assert_eq!(metadata[0].files[0].lines_read, 1);
    assert_eq!(metadata[0].files[0].events, 0);
    assert_eq!(metadata[0].files[0].diagnostics, 0);
    assert_eq!(
        summary(&storage, "2026-12-02", "2026-12-02")
            .totals
            .call_count,
        0
    );

    append(&[
        json!({"type":"event_msg","timestamp":END,"payload":{"type":"task_started"}}),
        call(END, "december", 19),
    ]);
    let ongoing = run_codex(&storage, dir.path(), now + 3);
    assert_eq!(ongoing[0].files[0].events, 1);
    assert_eq!(ongoing[0].files[0].diagnostics, 0);
    let november = summary(&storage, "2026-11-02", "2026-11-02").totals;
    let december = summary(&storage, "2026-12-02", "2026-12-02").totals;
    assert_eq!(
        (november.call_count, november.total_tokens_known),
        (1, Some(33))
    );
    assert_eq!(
        (december.call_count, december.total_tokens_known),
        (1, Some(19))
    );
    assert_eq!(
        run_codex(&storage, dir.path(), now + 4)[0].files[0].status,
        "unchanged"
    );
}

#[test]
fn snapshot_only_known_version_recovers_old_fallback_and_imports_appends() {
    let dir = TempDir::new("codex-long");
    let original = lines(&[header(false), snapshot(LATER, 176_797_733)]);
    let root = codex_root_with_file(&dir, "rollout-long.jsonl", original.as_bytes());
    let (_db, storage) = temp_storage("codex-long");
    let now = ts(END);
    let first = run_codex(&storage, &root, now);
    assert_eq!(first[0].reconciliations[0].verdict, "snapshot_only");
    assert_eq!(first[0].reconciliations[0].difference, None);
    assert_eq!(first[0].files[0].events, 0);
    storage.conn().execute_batch("UPDATE source_instances SET parser_version='codex-rollout-8';
        UPDATE source_files SET status='incompatible';
        INSERT INTO diagnostics(code,message,created_ms) VALUES('reconcile_mismatch','old comparison',0);").unwrap();
    let replay = run_codex(&storage, &root, now + 1);
    assert_eq!(replay[0].files[0].lines_read, 2);
    assert_eq!(
        storage
            .conn()
            .query_row("SELECT status FROM source_files", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "active"
    );
    let path = root.join("sessions/2026/09/24/rollout-long.jsonl");
    let append = |text: String| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap()
    };
    append(lines(&[call(END, "new", 9)]));
    let open = run_codex(&storage, &root, now + 2);
    assert_eq!(open[0].files[0].events, 1);
    assert_eq!(open[0].files[0].diagnostics, 0);
    append(lines(&[snapshot(END, 176_797_742)]));
    let close = run_codex(&storage, &root, now + 3);
    assert_eq!(close[0].reconciliations[0].detail_sum, 9);
    assert_eq!(close[0].reconciliations[0].snapshot_final, Some(9));
    assert_eq!(close[0].reconciliations[0].difference, Some(0));
    assert_eq!(
        run_codex(&storage, &root, now + 4)[0].files[0].status,
        "unchanged"
    );
    assert_eq!(
        storage
            .conn()
            .query_row(
                "SELECT count(*) FROM diagnostics WHERE message='old comparison'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    let total = summary(&storage, "2026-11-30", "2026-12-02").totals;
    assert_eq!((total.call_count, total.total_tokens_known), (1, Some(9)));
}

#[test]
fn rejected_snapshots_preserve_the_reset_and_compare_only_through_the_accepted_line() {
    let dir = TempDir::new("codex-stale");
    let detail = call(START, "first", 120);
    let carry = json!({"type":"compacted","timestamp":LATER,"payload":{"latest_token_usage_record":detail["payload"]}});
    let text = lines(&[
        header(false),
        detail,
        snapshot(LATER, 120),
        carry,
        snapshot(START, 350),
        snapshot(LATER, 210),
        call(END, "after", 20),
        snapshot(END, 20),
        snapshot(START, 999),
        call(END, "still-growing", 11),
    ]);
    let root = codex_root_with_file(&dir, "rollout-reset.jsonl", text.as_bytes());
    let (_db, storage) = temp_storage("codex-stale");
    let mut limits = ScanLimits::default();
    limits.jsonl.max_lines = Some(3);
    run_codex_with_limits(&storage, &root, ts(END), limits);
    let result = run_codex(&storage, &root, ts(END) + 1);
    let rec = &result[0].reconciliations[0];
    assert_eq!(
        (
            rec.detail_sum,
            rec.snapshot_final,
            rec.carried_sum,
            rec.difference
        ),
        (140, Some(20), 120, Some(0))
    );
    assert_eq!(result[0].files[0].events, 2);
    let message: String = storage
        .conn()
        .query_row(
            "SELECT message FROM diagnostics WHERE code='snapshot_out_of_order'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(message.contains("3 out-of-order"), "{message}");
    assert_eq!(
        summary(&storage, "2026-11-30", "2026-12-02")
            .totals
            .total_tokens_known,
        Some(151)
    );
}

#[test]
fn inherited_prefix_compares_subsequent_changes_and_keeps_real_gaps() {
    for (end, difference) in [(1_125, 0), (1_128, -3)] {
        let dir = TempDir::new("codex-base");
        let text = lines(&[
            header(true),
            call(START, "old", 100),
            snapshot(START, 1_100),
            call(LATER, "new", 25),
            snapshot(LATER, end),
        ]);
        let root = codex_root_with_file(&dir, "rollout-base.jsonl", text.as_bytes());
        let (_db, storage) = temp_storage("codex-base");
        let result = run_codex(&storage, &root, ts(END));
        let rec = &result[0].reconciliations[0];
        assert_eq!(rec.series, "session_cumulative_since_first_snapshot");
        assert_eq!((rec.detail_sum, rec.difference), (25, Some(difference)));
        assert_eq!(
            summary(&storage, "2026-11-30", "2026-12-02")
                .totals
                .total_tokens_known,
            Some(125)
        );
    }
}

#[test]
fn communication_metadata_requires_exact_boolean_shape_and_unknown_types_are_identifiable() {
    let dir = TempDir::new("codex-communication");
    let meta = |payload| json!({"type":"inter_agent_communication_metadata","payload":payload});
    let text = lines(&[
        header(false),
        meta(json!({"trigger_turn":false})),
        meta(json!({"trigger_turn":true})),
        meta(json!({"trigger_turn":true,"usage":usage(3)})),
        json!({"type":"future_usage"}),
        json!({"type":"untrusted\ntext"}),
    ]);
    let root = codex_root_with_file(&dir, "rollout-meta.jsonl", text.as_bytes());
    let (_db, storage) = temp_storage("codex-communication");
    let result = run_codex(&storage, &root, ts(END));
    assert_eq!(result[0].files[0].events, 0);
    let mut query=storage.conn().prepare("SELECT position,message FROM diagnostics WHERE code='unknown_record_type' ORDER BY position").unwrap();
    let rows: Vec<(String, String)> = query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 3);
    for ((pos, msg), (line, name)) in rows.iter().zip([
        ("line 4", "inter_agent_communication_metadata"),
        ("line 5", "future_usage"),
        ("line 6", "<invalid-type>"),
    ]) {
        assert_eq!(pos, line);
        assert!(msg.contains(name));
    }
}
