//! Kilo V12 incremental SQLite tests use schema fingerprints, stable message.id keys
//! and time_updated processing positions, compared with Codex/Pi JSONL tests:
//! - Repeated rows in the processed window with identical key/revision do not add usage.
//! - New messages contribute incrementally, without replaying the entire database.
//! - Increased time_updated and changed tokens replace values by source_revision without conflict.
//! - Completion replaces partial with final under the same key.
//! - Schema fingerprint changes reset processing positions and reread without duplication.
//! - Database recreation rescans without duplicate usage or loss of stored history.
//!
//! Data is synthetic using the real sample DDL, with manually calculated values.

mod common;

use common::*;

const NOW: i64 = 1_800_000_000_000;
/// Synthetic time base; each step adds 1_000_000 ms, beyond the 60-second overlap window.
const T0: i64 = 1_783_000_000_000;
const STEP: i64 = 1_000_000;

fn syn_session(version: &str, snapshot: [i64; 5]) -> serde_json::Value {
    serde_json::json!({
        "id": "syn-sess-1",
        "project_id": "syn-proj",
        "parent_id": null,
        "slug": "syn",
        "directory": "syn",
        "title": "syn",
        "version": version,
        "share_url": null,
        "summary_additions": 0,
        "summary_deletions": 0,
        "summary_files": 0,
        "summary_diffs": null,
        "revert": null,
        "permission": null,
        "time_created": T0,
        "time_updated": T0,
        "time_compacting": null,
        "time_archived": null,
        "workspace_id": null,
        "path": "syn",
        "agent": "",
        "model": "code",
        "cost": 0.0,
        "tokens_input": snapshot[0],
        "tokens_output": snapshot[1],
        "tokens_reasoning": snapshot[2],
        "tokens_cache_read": snapshot[3],
        "tokens_cache_write": snapshot[4],
        "metadata": null,
    })
}

/// Insert one assistant; Null tokens means no usage and finish is optional.
#[allow(clippy::too_many_arguments)]
fn insert_message(
    dir: &TempDir,
    id: &str,
    updated: i64,
    tokens: &serde_json::Value,
    finish: Option<&str>,
) {
    let conn = rusqlite::Connection::open(
        dir.path()
            .join(".local")
            .join("share")
            .join("kilo")
            .join("kilo.db"),
    )
    .unwrap();
    let mut data = serde_json::json!({
        "role": "assistant",
        "agent": "code",
        "mode": "code",
        "modelID": "glm-5.2",
        "providerID": "zhipuai-coding-plan",
        "time": {"created": updated, "completed": updated + 500},
        "tokens": tokens,
    });
    if let Some(finish) = finish {
        data["finish"] = serde_json::json!(finish);
    }
    conn.execute(
        "INSERT INTO message (id, session_id, time_created, time_updated, data) \
         VALUES (?1, 'syn-sess-1', ?2, ?2, ?3)",
        rusqlite::params![id, updated, serde_json::to_string(&data).unwrap()],
    )
    .unwrap();
}

fn update_message(
    dir: &TempDir,
    id: &str,
    updated: i64,
    tokens: &serde_json::Value,
    finish: Option<&str>,
) {
    let conn = rusqlite::Connection::open(
        dir.path()
            .join(".local")
            .join("share")
            .join("kilo")
            .join("kilo.db"),
    )
    .unwrap();
    let mut data = serde_json::json!({
        "role": "assistant",
        "agent": "code",
        "mode": "code",
        "modelID": "glm-5.2",
        "providerID": "zhipuai-coding-plan",
        "time": {"created": updated, "completed": updated + 500},
        "tokens": tokens,
    });
    if let Some(finish) = finish {
        data["finish"] = serde_json::json!(finish);
    }
    conn.execute(
        "UPDATE message SET time_updated = ?2, data = ?3 WHERE id = ?1",
        rusqlite::params![id, updated, serde_json::to_string(&data).unwrap()],
    )
    .unwrap();
}

fn base_tokens(input: i64, output: i64) -> serde_json::Value {
    serde_json::json!({
        "input": input, "output": output, "reasoning": 0,
        "cache": {"read": 0, "write": 0}, "total": input + output,
    })
}

#[test]
fn pending_message_tracks_its_own_update_time_and_settles_at_completion() {
    let dir = TempDir::new("kilo-live-observation");
    let created = ts("2026-12-01T23:55:00Z");
    let updated = ts("2026-12-02T00:04:00Z");
    let completed = ts("2026-12-02T00:10:00Z");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [5, 10, 0, 0, 0])]),
            serde_json::json!([{
                "id": "syn-live", "session_id":"syn-sess-1",
                "time_created":created, "time_updated":updated,
                "data":{"role":"assistant", "time":{"created":created}, "tokens":base_tokens(5, 10)}
            }, {
                "id": "syn-sealed", "session_id":"syn-sess-1",
                "time_created":created, "time_updated":created,
                "data":{"role":"assistant", "time":{"created":created}, "tokens":base_tokens(3, 4)}
            }]),
        ),
    );
    let (_, storage) = temp_storage("kilo-live-observation");
    run_kilo(&storage, &root, NOW);
    let details = || {
        storage
            .conn()
            .query_row(
                "SELECT lifecycle, time_basis, occurred_at_ms, total_tokens FROM usage_events
             WHERE source_record_key='kilo:msg:syn-live'",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(
        details(),
        ("partial".into(), "live_observation".into(), updated, 15)
    );
    assert_eq!(
        summary(&storage, "2026-12-02", "2026-12-02")
            .totals
            .total_tokens_known,
        Some(15)
    );

    let source = rusqlite::Connection::open(dir.path().join(".local/share/kilo/kilo.db")).unwrap();
    source.execute("UPDATE message SET time_updated=?1,data=json_set(data,'$.time.completed',?2,'$.finish','stop','$.tokens',json(?3)) WHERE id='syn-live'",
        rusqlite::params![completed+500, completed, base_tokens(5, 15).to_string()]).unwrap();
    let outcome = run_kilo(&storage, &root, NOW + 1000)
        .remove(0)
        .outcome
        .unwrap();
    assert_eq!(
        (outcome.added, outcome.updated, outcome.conflicts),
        (0, 1, 0)
    );
    assert_eq!(
        details(),
        ("final".into(), "source_completion".into(), completed, 20)
    );

    let policy = llm_usage_core::retention_tiered::TieredRetentionPolicy {
        events_days: 1,
        ..Default::default()
    };
    let now = ts("2026-12-02T01:01:00Z");
    llm_usage_core::retention_tiered::enforce_tiered_retention(&storage, "UTC", now, &policy)
        .unwrap();
    source.execute("UPDATE message SET time_updated=?1,data=json_set(data,'$.time.completed',?2,'$.finish','stop','$.tokens',json(?3)) WHERE id='syn-sealed'",
        rusqlite::params![completed+700, completed+600, base_tokens(3, 40).to_string()]).unwrap();
    let late = run_kilo(&storage, &root, NOW + 2000)
        .remove(0)
        .outcome
        .unwrap();
    assert_eq!(late.skipped, 1);
    assert_eq!(
        summary(&storage, "2026-12-01", "2026-12-02")
            .totals
            .total_tokens_known,
        Some(27)
    );
}

#[test]
fn repeat_scan_does_not_double_count() {
    let dir = TempDir::new("kilo-v12-repeat");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [200, 100, 0, 0, 0])]),
            serde_json::json!([
                {
                    "id": "syn-m1", "session_id": "syn-sess-1",
                    "time_created": T0, "time_updated": T0,
                    "data": {
                        "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                        "time": {"created": T0, "completed": T0 + 500},
                        "tokens": {"input": 200, "output": 80, "reasoning": 0,
                                   "cache": {"read": 0, "write": 0}, "total": 280},
                    },
                },
                {
                    "id": "syn-m2", "session_id": "syn-sess-1",
                    "time_created": T0 + 1_000, "time_updated": T0 + 1_000,
                    "data": {
                        "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                        "time": {"created": T0 + 1_000, "completed": T0 + 1_500},
                        "tokens": {"input": 20, "output": 0, "reasoning": 0,
                                   "cache": {"read": 0, "write": 0}, "total": 20},
                    },
                },
            ]),
        ),
    );
    let (_db, storage) = temp_storage("kilo-v12-repeat");

    let first = run_kilo(&storage, &root, NOW);
    assert_eq!(first[0].outcome.as_ref().unwrap().added, 2);
    let revision_after_first = storage.data_revision().unwrap();

    // Replay two unchanged rows in the 60-second overlap: same key/content/revision is unchanged,
    // without added usage. SQLite does not skip solely on byte length; see incremental rules.
    let second = run_kilo(&storage, &root, NOW + 1_000);
    let outcome = second[0].outcome.as_ref().unwrap();
    assert_eq!(
        (outcome.added, outcome.updated, outcome.conflicts),
        (0, 0, 0)
    );
    assert_eq!(outcome.unchanged, 2);

    let summary = summary(&storage, "2026-01-01", "2026-12-31");
    assert_eq!(summary.totals.call_count, 2);
    assert_eq!(summary.totals.total_tokens_known, Some(300));
    // Empty replay adds no usage; the data revision must not move backwards.
    assert!(storage.data_revision().unwrap() >= revision_after_first);
    let _ = dir;
}

#[test]
fn appended_message_is_ingested_incrementally() {
    let dir = TempDir::new("kilo-v12-append");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [200, 100, 0, 0, 0])]),
            serde_json::json!([{
                "id": "syn-m1", "session_id": "syn-sess-1",
                "time_created": T0, "time_updated": T0,
                "data": {
                    "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                    "time": {"created": T0, "completed": T0 + 500},
                    "tokens": {"input": 200, "output": 80, "reasoning": 0,
                               "cache": {"read": 0, "write": 0}, "total": 280},
                },
            }]),
        ),
    );
    let (_db, storage) = temp_storage("kilo-v12-append");
    let first = run_kilo(&storage, &root, NOW);
    assert_eq!(first[0].files[0].events, 1);

    // Append beyond the overlap window; the new row contributes once and old rereads remain unchanged.
    insert_message(
        &dir,
        "syn-m2",
        T0 + STEP,
        &base_tokens(50, 25),
        Some("stop"),
    );
    let second = run_kilo(&storage, &root, NOW + 1_000);
    let outcome = second[0].outcome.as_ref().unwrap();
    assert_eq!(outcome.added, 1, "只有新行入账");
    assert_eq!(outcome.unchanged, 1, "重叠窗内旧行幂等");
    // Unsynchronized source snapshots remain visible as mismatch; detail events determine totals.
    let summary = summary(&storage, "2026-01-01", "2026-12-31");
    assert_eq!(summary.totals.call_count, 2);
    assert_eq!(summary.totals.total_tokens_known, Some(280 + 75));
    let _ = dir;
}

#[test]
fn updated_message_replaces_values_by_revision() {
    let dir = TempDir::new("kilo-v12-update");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [200, 80, 0, 0, 0])]),
            serde_json::json!([{
                "id": "syn-m1", "session_id": "syn-sess-1",
                "time_created": T0, "time_updated": T0,
                "data": {
                    "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                    "time": {"created": T0, "completed": T0 + 500},
                    "tokens": {"input": 200, "output": 80, "reasoning": 0,
                               "cache": {"read": 0, "write": 0}, "total": 280},
                },
            }]),
        ),
    );
    let (_db, storage) = temp_storage("kilo-v12-update");
    run_kilo(&storage, &root, NOW);

    // Update an existing row with a higher time_updated revision and reduced token values.
    update_message(
        &dir,
        "syn-m1",
        T0 + STEP,
        &base_tokens(150, 60),
        Some("stop"),
    );
    let second = run_kilo(&storage, &root, NOW + 1_000);
    let outcome = second[0].outcome.as_ref().unwrap();
    assert_eq!(
        (outcome.added, outcome.updated, outcome.conflicts),
        (0, 1, 0)
    );

    let (input, revision): (Option<i64>, Option<i64>) = storage
        .conn()
        .query_row(
            "SELECT input_total, source_revision FROM usage_events \
             WHERE source_record_key = 'kilo:msg:syn-m1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(input, Some(150), "新值替换旧值");
    assert_eq!(revision, Some(T0 + STEP), "source_revision = time_updated");
    let summary = summary(&storage, "2026-01-01", "2026-12-31");
    assert_eq!(summary.totals.call_count, 1);
    assert_eq!(summary.totals.total_tokens_known, Some(210));
    let _ = dir;
}

#[test]
fn unfinished_message_completion_replaces_partial() {
    let dir = TempDir::new("kilo-v12-partial");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [0; 5])]),
            serde_json::json!([{
                "id": "syn-m1", "session_id": "syn-sess-1",
                "time_created": T0, "time_updated": T0,
                "data": {
                    "role": "assistant", "modelID": "glm-5.2",
                    "time": {"created": T0},
                    "tokens": {"input": 10, "output": 5, "reasoning": 0,
                               "cache": {"read": 0, "write": 0}},
                },
            }]),
        ),
    );
    let (_db, storage) = temp_storage("kilo-v12-partial");
    run_kilo(&storage, &root, NOW);

    let (lifecycle, total, time_basis): (String, Option<i64>, String) = storage
        .conn()
        .query_row(
            "SELECT lifecycle, total_tokens, time_basis FROM usage_events \
             WHERE source_record_key = 'kilo:msg:syn-m1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(lifecycle, "partial");
    assert_eq!(total, Some(15), "未完成消息的中间值照常入账");
    assert_eq!(time_basis, "live_observation");

    // finish=stop, completed total and increased time_updated replace the same key as final.
    update_message(
        &dir,
        "syn-m1",
        T0 + STEP,
        &serde_json::json!({
            "input": 10, "output": 5, "reasoning": 0,
            "cache": {"read": 0, "write": 0}, "total": 15,
        }),
        Some("stop"),
    );
    let second = run_kilo(&storage, &root, NOW + 1_000);
    let outcome = second[0].outcome.as_ref().unwrap();
    assert_eq!(
        (outcome.updated, outcome.conflicts),
        (1, 0),
        "final 替换 partial"
    );
    let (lifecycle, time_basis): (String, String) = storage
        .conn()
        .query_row(
            "SELECT lifecycle, time_basis FROM usage_events \
             WHERE source_record_key = 'kilo:msg:syn-m1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(lifecycle, "final");
    assert_eq!(time_basis, "source_completion");
    let summary = summary(&storage, "2026-01-01", "2026-12-31");
    assert_eq!(summary.totals.call_count, 1, "同键替换不双计");
    assert_eq!(summary.totals.total_tokens_known, Some(15));
    let _ = dir;
}

#[test]
fn schema_fingerprint_change_resets_watermark_idempotently() {
    let dir = TempDir::new("kilo-v12-schema");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [200, 80, 0, 0, 0])]),
            serde_json::json!([{
                "id": "syn-m1", "session_id": "syn-sess-1",
                "time_created": T0, "time_updated": T0,
                "data": {
                    "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                    "time": {"created": T0, "completed": T0 + 500},
                    "tokens": {"input": 200, "output": 80, "reasoning": 0,
                               "cache": {"read": 0, "write": 0}, "total": 280},
                },
            }]),
        ),
    );
    let (_db, storage) = temp_storage("kilo-v12-schema");
    run_kilo(&storage, &root, NOW);

    // Modify the persisted schema fingerprint to simulate evolution and trigger a complete reread.
    storage
        .conn()
        .execute(
            "UPDATE ingestion_checkpoints SET parse_context = ?1",
            rusqlite::params![serde_json::json!({
                "schema_fingerprint": "message(evolved)|session(evolved)",
                "version_basis": "known_version",
                "db_version": "7.4.9",
            })
            .to_string()],
        )
        .unwrap();
    let second = run_kilo(&storage, &root, NOW + 1_000);
    // Identical old key/revision/content is unchanged on full reread, without additions or conflict.
    let outcome = second[0].outcome.as_ref().unwrap();
    assert_eq!(
        (outcome.added, outcome.updated, outcome.unchanged),
        (0, 0, 1)
    );
    let summary = summary(&storage, "2026-01-01", "2026-12-31");
    assert_eq!(summary.totals.call_count, 1);
    assert_eq!(summary.totals.total_tokens_known, Some(280));
    let _ = dir;
}

#[test]
fn recreated_database_rescans_idempotently() {
    let dir = TempDir::new("kilo-v12-recreate");
    let db_path = dir
        .path()
        .join(".local")
        .join("share")
        .join("kilo")
        .join("kilo.db");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [200, 80, 0, 0, 0])]),
            serde_json::json!([{
                "id": "syn-m1", "session_id": "syn-sess-1",
                "time_created": T0, "time_updated": T0,
                "data": {
                    "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                    "time": {"created": T0, "completed": T0 + 500},
                    "tokens": {"input": 200, "output": 80, "reasoning": 0,
                               "cache": {"read": 0, "write": 0}, "total": 280},
                },
            }]),
        ),
    );
    let (_db, storage) = temp_storage("kilo-v12-recreate");
    run_kilo(&storage, &root, NOW);

    // Recreate at the same path; rereads preserve history and deduplicate the same instance/key.
    let projection = synthetic_kilo_projection(
        serde_json::json!([syn_session("7.4.9", [200, 80, 0, 0, 0])]),
        serde_json::json!([{
            "id": "syn-m1", "session_id": "syn-sess-1",
            "time_created": T0, "time_updated": T0,
            "data": {
                "role": "assistant", "finish": "stop", "modelID": "glm-5.2",
                "time": {"created": T0, "completed": T0 + 500},
                "tokens": {"input": 200, "output": 80, "reasoning": 0,
                           "cache": {"read": 0, "write": 0}, "total": 280},
            },
        }]),
    );
    std::fs::remove_file(&db_path).unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(projection["schema"]["message_ddl"].as_str().unwrap())
            .unwrap();
        conn.execute_batch(projection["schema"]["session_ddl"].as_str().unwrap())
            .unwrap();
        conn.execute(
            "INSERT INTO session (id, project_id, parent_id, slug, directory, title, version, \
             share_url, summary_additions, summary_deletions, summary_files, summary_diffs, \
             revert, permission, time_created, time_updated, time_compacting, time_archived, \
             workspace_id, path, agent, model, cost, tokens_input, tokens_output, \
             tokens_reasoning, tokens_cache_read, tokens_cache_write, metadata) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,\
             ?21,?22,?23,?24,?25,?26,?27,?28,?29)",
            rusqlite::params![
                "syn-sess-1",
                "syn-proj",
                None::<String>,
                "syn",
                "syn",
                "syn",
                "7.4.9",
                None::<String>,
                0,
                0,
                0,
                None::<String>,
                None::<String>,
                None::<String>,
                T0,
                T0,
                None::<i64>,
                None::<i64>,
                None::<String>,
                "syn",
                "",
                "code",
                0.0,
                200,
                80,
                0,
                0,
                0,
                None::<String>,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) \
             VALUES ('syn-m1', 'syn-sess-1', ?1, ?1, ?2)",
            rusqlite::params![
                T0,
                serde_json::to_string(&projection["messages"][0]["data"]).unwrap(),
            ],
        )
        .unwrap();
    }
    let second = run_kilo(&storage, &root, NOW + 1_000);
    let outcome = second[0].outcome.as_ref().unwrap();
    assert_eq!(
        (outcome.added, outcome.unchanged),
        (0, 1),
        "重扫同键幂等（新身份全量重读或同身份处理位置重读都收敛于此）"
    );
    // File identity includes creation time and first-sample fingerprint; when creation time is absent,
    // same-shape recreation matches the old stream identity without a new instance contribution.
    let identities: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(DISTINCT file_identity) FROM source_files",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(identities, 1, "同路径同内容重建收敛到同一内容流身份");
    let summary = summary(&storage, "2026-01-01", "2026-12-31");
    assert_eq!(summary.totals.call_count, 1, "历史不丢也不双计");
    assert_eq!(summary.totals.total_tokens_known, Some(280));
    let _ = dir;
}

#[test]
fn concurrent_pending_messages_reopen_unchanged_moves_and_error_settlement() {
    let dir = TempDir::new("kilo-live-concurrent");
    let created = ts("2026-12-01T23:55:00Z");
    let u1 = ts("2026-12-02T00:02:00Z");
    let u2 = ts("2026-12-02T00:03:00Z");
    let u1_hour1 = ts("2026-12-02T01:05:00Z");
    let settled_at = ts("2026-12-02T01:10:00Z");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [0; 5])]),
            serde_json::json!([
                {
                    "id": "syn-a", "session_id": "syn-sess-1",
                    "time_created": created, "time_updated": u1,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "time": {"created": created}, "tokens": base_tokens(10, 20)}
                },
                {
                    "id": "syn-b", "session_id": "syn-sess-1",
                    "time_created": created, "time_updated": u2,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "time": {"created": created}, "tokens": base_tokens(4, 6)}
                },
                {
                    "id": "syn-tokenless", "session_id": "syn-sess-1",
                    "time_created": created, "time_updated": u2,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "time": {"created": created}}
                }
            ]),
        ),
    );
    let (db, storage) = temp_storage("kilo-live-concurrent");
    run_kilo(&storage, &root, NOW);
    let rev1 = storage.data_revision().unwrap();

    // Tokenless unfinished message must stay SourceStart instead of fabricating LiveObservation.
    let (tb_tokenless, occ_tokenless): (String, i64) = storage
        .conn()
        .query_row(
            "SELECT time_basis, occurred_at_ms FROM usage_events WHERE source_record_key='kilo:msg:syn-tokenless'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (tb_tokenless.as_str(), occ_tokenless),
        ("source_start", created)
    );

    // Reopen from disk and scan unchanged: revision stays stable and rows are unchanged.
    drop(storage);
    let storage = llm_usage_core::storage::Storage::open(&db.db_path()).unwrap();
    let unchanged = run_kilo(&storage, &root, NOW + 1_000)
        .remove(0)
        .outcome
        .unwrap();
    assert_eq!(
        (unchanged.added, unchanged.updated, unchanged.unchanged),
        (0, 0, 3)
    );
    assert_eq!(storage.data_revision().unwrap(), rev1);

    // Move only syn-a across an hour boundary while leaving syn-b in hour 00.
    let source = rusqlite::Connection::open(dir.path().join(".local/share/kilo/kilo.db")).unwrap();
    source
        .execute(
            "UPDATE message SET time_updated=?1, data=json_set(data, '$.tokens', json(?2)) WHERE id='syn-a'",
            rusqlite::params![u1_hour1, base_tokens(10, 35).to_string()],
        )
        .unwrap();
    run_kilo(&storage, &root, NOW + 2_000);
    let hours = llm_usage_core::query::hourly_breakdown(
        &storage,
        "UTC",
        llm_usage_core::calendar::parse_date("2026-12-02").unwrap(),
        &llm_usage_core::query::Filters::default(),
    )
    .unwrap();
    assert_eq!(hours[0].total_tokens_known, Some(10));
    assert_eq!(hours[1].total_tokens_known, Some(45));

    // Settling syn-a via an error payload (without finish='stop') marks it final at completed/created time.
    source
        .execute(
            "UPDATE message SET time_updated=?1, data=json_set(data, '$.error', json('{\"name\":\"Aborted\"}'), '$.time.completed', ?2) WHERE id='syn-a'",
            rusqlite::params![settled_at, settled_at],
        )
        .unwrap();
    let settled = run_kilo(&storage, &root, NOW + 3_000)
        .remove(0)
        .outcome
        .unwrap();
    assert_eq!((settled.updated, settled.conflicts), (1, 0));
    let (lc, tb, occ, err): (String, String, i64, Option<String>) = storage
        .conn()
        .query_row(
            "SELECT lifecycle, time_basis, occurred_at_ms, error_status FROM usage_events WHERE source_record_key='kilo:msg:syn-a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (lc.as_str(), tb.as_str(), occ, err.as_deref()),
        ("final", "source_completion", settled_at, Some("error"))
    );
    assert_eq!(
        summary(&storage, "2026-12-02", "2026-12-02")
            .totals
            .total_tokens_known,
        Some(55)
    );
}

#[test]
fn legacy_partial_message_upgrades_to_live_placement_preserving_observation_and_conflicts() {
    use llm_usage_core::domain::*;
    use llm_usage_core::identity::{content_hash, event_content_hash};

    let dir = TempDir::new("kilo-live-legacy-upgrade");
    let created = ts("2026-12-01T23:55:00Z");
    let updated = ts("2026-12-02T00:05:00Z");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [0; 5])]),
            serde_json::json!([
                {
                    "id": "syn-v2hash", "session_id": "syn-sess-1",
                    "time_created": created, "time_updated": updated,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "providerID": "zhipuai-coding-plan", "time": {"created": created}, "tokens": base_tokens(10, 20)}
                },
                {
                    "id": "syn-v1hash", "session_id": "syn-sess-1",
                    "time_created": created, "time_updated": updated,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "providerID": "zhipuai-coding-plan", "time": {"created": created}, "tokens": base_tokens(7, 8)}
                },
                {
                    "id": "syn-real-conflict", "session_id": "syn-sess-1",
                    "time_created": created, "time_updated": updated,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "providerID": "zhipuai-coding-plan", "time": {"created": created}, "tokens": base_tokens(10, 20)}
                }
            ]),
        ),
    );
    let (_, storage) = temp_storage("kilo-live-legacy-upgrade");
    run_kilo(&storage, &root, NOW);

    let instance_id: String = storage
        .conn()
        .query_row(
            "SELECT source_instance_id FROM usage_events LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();

    let build_legacy_event = |id: &str, parser: &str, input: i64, output: i64, obs: i64| {
        let mut e = evt(&instance_id, &format!("kilo:msg:{id}"), created);
        e.schema_version = "7.4.9".into();
        e.parser_version = parser.into();
        e.parse_basis = Some(VersionBasis::KnownVersion);
        e.session_id = Some("syn-sess-1".into());
        e.agent = "kilo-code".into();
        e.observed_at_ms = Some(obs);
        e.source_time = Some(created.to_string());
        e.time_basis = TimeBasis::SourceStart;
        e.provider_id = Some("zhipuai-coding-plan".into());
        e.model_raw = Some("glm-5.2".into());
        e.lifecycle = Lifecycle::Partial;
        e.source_revision = Some(updated);
        e.usage = TokenUsage {
            input_uncached: Some(input),
            input_cache_read: Some(0),
            input_cache_write: Some(0),
            input_total: Some(input),
            output_total: Some(output),
            output_reasoning: Some(0),
            total_tokens: Some(input + output),
            source_total: Some(input + output),
        };
        e.quality = TokenQuality {
            input_uncached: FieldQuality::Reported,
            input_cache_read: FieldQuality::Reported,
            input_cache_write: FieldQuality::Reported,
            input_total: FieldQuality::Derived,
            output_total: FieldQuality::Derived,
            output_reasoning: FieldQuality::Reported,
            total_tokens: FieldQuality::Derived,
            source_total: FieldQuality::Reported,
        };
        e
    };

    let old_obs = NOW - 500_000;
    let legacy_v2 = build_legacy_event("syn-v2hash", "kilo-message-tokens-3", 10, 20, old_obs);
    let legacy_v1 = build_legacy_event("syn-v1hash", "kilo-message-tokens-2", 7, 8, old_obs);
    let legacy_diff = build_legacy_event(
        "syn-real-conflict",
        "kilo-message-tokens-3",
        10,
        99,
        old_obs,
    );

    // Rewrite stored rows to legacy SourceStart state before resetting checkpoints for replay.
    storage
        .conn()
        .execute(
            "UPDATE usage_events SET occurred_at_ms=?1, observed_at_ms=?2, time_basis='source_start',
             parser_version='kilo-message-tokens-3', content_hash=?3, conflict=1
             WHERE source_record_key='kilo:msg:syn-v2hash'",
            rusqlite::params![created, old_obs, event_content_hash(&legacy_v2)],
        )
        .unwrap();
    storage
        .conn()
        .execute(
            "UPDATE usage_events SET occurred_at_ms=?1, observed_at_ms=?2, time_basis='source_start',
             parser_version='kilo-message-tokens-2', content_hash=?3, conflict=0
             WHERE source_record_key='kilo:msg:syn-v1hash'",
            rusqlite::params![created, old_obs, content_hash(&legacy_v1)],
        )
        .unwrap();
    storage
        .conn()
        .execute(
            "UPDATE usage_events SET occurred_at_ms=?1, observed_at_ms=?2, time_basis='source_start',
             parser_version='kilo-message-tokens-3', content_hash=?3, output_total=99, total_tokens=109, conflict=0
             WHERE source_record_key='kilo:msg:syn-real-conflict'",
            rusqlite::params![created, old_obs, event_content_hash(&legacy_diff)],
        )
        .unwrap();
    storage
        .conn()
        .execute("DELETE FROM ingestion_checkpoints", [])
        .unwrap();

    let replay = run_kilo(&storage, &root, NOW + 5_000)
        .remove(0)
        .outcome
        .unwrap();
    assert_eq!((replay.updated, replay.conflicts), (2, 1));

    let row_state = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT time_basis, occurred_at_ms, observed_at_ms, conflict, output_total
                 FROM usage_events WHERE source_record_key=?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(
        row_state("kilo:msg:syn-v2hash"),
        (
            "live_observation".into(),
            updated,
            Some(old_obs),
            true,
            Some(20)
        )
    );
    assert_eq!(
        row_state("kilo:msg:syn-v1hash"),
        (
            "live_observation".into(),
            updated,
            Some(old_obs),
            false,
            Some(8)
        )
    );
    assert_eq!(
        row_state("kilo:msg:syn-real-conflict"),
        (
            "source_start".into(),
            created,
            Some(old_obs),
            true,
            Some(99)
        )
    );
}

#[test]
fn non_tiered_retention_and_legacy_partial_archive_guard_block_late_completion() {
    let dir = TempDir::new("kilo-live-non-tiered-retention");
    let day1 = ts("2026-12-01T23:50:00Z");
    let day9_done = ts("2026-12-09T00:20:00Z");
    let root = build_kilo_db(
        &dir,
        &synthetic_kilo_projection(
            serde_json::json!([syn_session("7.4.9", [0; 5])]),
            serde_json::json!([
                {
                    "id": "syn-live-d1", "session_id": "syn-sess-1",
                    "time_created": day1, "time_updated": day1,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "time": {"created": day1}, "tokens": base_tokens(5, 10)}
                },
                {
                    "id": "syn-legacy-partial", "session_id": "syn-sess-1",
                    "time_created": day1, "time_updated": day1,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "time": {"created": day1}, "tokens": base_tokens(3, 7)}
                },
                {
                    "id": "syn-unknown-partial", "session_id": "syn-sess-1",
                    "time_created": day1, "time_updated": day1,
                    "data": {"role": "assistant", "modelID": "glm-5.2", "time": {"created": day1}}
                }
            ]),
        ),
    );
    let (_, storage) = temp_storage("kilo-live-non-tiered-retention");
    run_kilo(&storage, &root, NOW);

    // Simulate a legacy pre-upgrade partial row whose time_basis is still source_start.
    storage
        .conn()
        .execute(
            "UPDATE usage_events SET time_basis='source_start' WHERE source_record_key='kilo:msg:syn-legacy-partial'",
            [],
        )
        .unwrap();

    // Non-tiered enforce_retention seals Day 1 and must guard both known-token partials,
    // while leaving the tokenless unknown-quality partial unguarded.
    let policy = llm_usage_core::retention::RetentionPolicy {
        detail_days: 7,
        diagnostics_days: 30,
        hard_max_days: Some(365),
    };
    let outcome = llm_usage_core::retention::enforce_retention(
        &storage,
        "UTC",
        ts("2026-12-09T00:10:00Z"),
        &policy,
    )
    .unwrap();
    assert_eq!(outcome.deleted_events, 3);

    let guards: Vec<String> = {
        let mut stmt = storage
            .conn()
            .prepare("SELECT scope_key FROM ingestion_checkpoints WHERE scope_key LIKE 'archived-live:%' ORDER BY scope_key")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        guards,
        vec![
            "archived-live:kilo:msg:syn-legacy-partial".to_string(),
            "archived-live:kilo:msg:syn-live-d1".to_string(),
        ]
    );

    // Completing all three after sealing blocks both overlapping known partials while admitting the previously tokenless call.
    let source = rusqlite::Connection::open(dir.path().join(".local/share/kilo/kilo.db")).unwrap();
    for (id, inp, out) in [
        ("syn-live-d1", 5, 40),
        ("syn-legacy-partial", 3, 30),
        ("syn-unknown-partial", 8, 12),
    ] {
        source
            .execute(
                "UPDATE message SET time_updated=?1, data=json_set(data, '$.time.completed', ?1, '$.finish', 'stop', '$.tokens', json(?2)) WHERE id=?3",
                rusqlite::params![day9_done, base_tokens(inp, out).to_string(), id],
            )
            .unwrap();
    }
    let late = run_kilo(&storage, &root, NOW + 5_000)
        .remove(0)
        .outcome
        .unwrap();
    assert_eq!((late.added, late.skipped), (1, 2));
    assert_eq!(
        summary(&storage, "2026-12-01", "2026-12-09")
            .totals
            .total_tokens_known,
        Some(15 + 10 + 20)
    );
}
