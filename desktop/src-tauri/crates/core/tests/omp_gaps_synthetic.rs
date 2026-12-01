//! Synthetic oh-my-pi (omp) cases, marked in directory names and file headers, for
//! V17/V30 version policy. Cover cases without native samples: four auxiliary usage record types,
//! assistants without usage, inherited fork deduplication (the same known difference as pi), nested subagent ownership,
//! stopReason=error/aborted, cost mapping, first-line detection (title/session/Pending),
//! latest_fallback for unknown versions (V30 policy; omp has no known-incompatible-format
//! branch), rejection of unknown formats, and unknown entry diagnostics.
//! Expected values are calculated manually from test data; see each _expectations.md.

mod common;

use common::*;
use llm_usage_core::adapters::framework::{DetectOutcome, SourceAdapter};
use llm_usage_core::adapters::omp::OmpAdapter;
use llm_usage_core::domain::VersionBasis;
use rusqlite::OptionalExtension;
use serde_json::json;

fn synthetic_root(name: &str) -> std::path::PathBuf {
    omp_fixture(name)
}

fn diag_count(storage: &llm_usage_core::storage::Storage, code: &str) -> i64 {
    storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM diagnostics WHERE code = ?1",
            [code],
            |r| r.get(0),
        )
        .unwrap()
}

// Manual calculation (synthetic-auxiliary-carriers, 9 lines and 6 events):
// Primary: syn-a1 (100/50/10/5/165) + syn-a2 (no usage; all tokens unknown).
// Auxiliary: syn-u1 (0/0/0/1000/1000), syn-c1 (200/100/0/0/300),
// syn-b1 (300/150/0/0/450), and syn-t1 (10/5/0/0/15).
// Sum: call_count=6, input_total=1625 (derived), uncached=610, cache_read=10,
// cache_write=1005, output=305, total=1930; one usage_shape_deviation (syn-a2).
#[test]
fn auxiliary_carriers_classified_and_summed() {
    let (_db, storage) = temp_storage("omp-aux");
    let root = synthetic_root("synthetic-auxiliary-carriers");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    let report = &reports[0];
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].status, "complete");
    assert_eq!(report.files[0].lines_read, 9);
    assert_eq!(report.files[0].records_seen, 9);
    assert_eq!(report.files[0].events, 6);
    assert_eq!(report.files[0].diagnostics, 1);
    let outcome = report.outcome.as_ref().unwrap();
    assert_eq!((outcome.added, outcome.updated, outcome.errors), (6, 0, 0));

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 6);
    assert_eq!(summary.totals.input_total_known, Some(1_625));
    assert_eq!(summary.totals.uncached_known, Some(610));
    assert_eq!(summary.totals.cache_read_known, Some(10));
    assert_eq!(summary.totals.cache_write_known, Some(1_005));
    assert_eq!(summary.totals.output_total_known, Some(305));
    assert_eq!(summary.totals.total_tokens_known, Some(1_930));
    // syn-a2 has no usage (quality_bucket=unknown): count the call without counting unknown fields.
    assert_eq!(
        summary.totals.input_unknown_count, 0,
        "syn-a2 无 usage 不计未知字段"
    );

    let mut stmt = storage
        .conn()
        .prepare("SELECT call_category, COUNT(*) FROM usage_events GROUP BY call_category ORDER BY call_category")
        .unwrap();
    let categories: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        categories,
        vec![("auxiliary".to_string(), 4), ("primary".to_string(), 2)]
    );

    // Check ownership and category by record key.
    let row_for = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT call_category, model_raw, provider_id, model_attribution, input_total
                 FROM usage_events WHERE source_record_key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .unwrap()
    };
    let a1 = row_for("omp:message:syn-a1:syn-mc1:2026-01-05T10:00:05.000Z");
    assert_eq!(
        a1,
        (
            "primary".into(),
            Some("syn-model-a".into()),
            Some("syn-provider".into()),
            "request_field".into(),
            Some(115)
        )
    );
    // An assistant without usage counts as a call; all tokens remain unknown.
    let a2 = row_for("omp:message:syn-a2:syn-a1:2026-01-05T10:00:06.000Z");
    assert_eq!(a2.0, "primary");
    assert_eq!(a2.4, None, "no usage => tokens unknown");
    let u1 = row_for("omp:usage:syn-u1:syn-a2:2026-01-05T10:00:07.000Z");
    assert_eq!(
        u1,
        (
            "auxiliary".into(),
            Some("syn-model-a".into()),
            Some("syn-provider".into()),
            "request_field".into(),
            Some(1000)
        )
    );
    // compaction/branch_summary lack model fields; use omp's combined model_change structure.
    let c1 = row_for("omp:compaction:syn-c1:syn-u1:2026-01-05T10:00:08.000Z");
    assert_eq!(
        c1,
        (
            "auxiliary".into(),
            Some("syn-model-a".into()),
            Some("syn-provider".into()),
            "structured_change".into(),
            Some(200)
        )
    );
    let b1 = row_for("omp:branch_summary:syn-b1:syn-c1:2026-01-05T10:00:09.000Z");
    assert_eq!(
        b1,
        (
            "auxiliary".into(),
            Some("syn-model-a".into()),
            Some("syn-provider".into()),
            "structured_change".into(),
            Some(300)
        )
    );
    // toolResult usage describes the tool's own consumption: an auxiliary call with an unknown model.
    let t1 = row_for("omp:toolresult:syn-t1:syn-b1:2026-01-05T10:00:10.000Z");
    assert_eq!(
        t1,
        ("auxiliary".into(), None, None, "unknown".into(), Some(10))
    );

    // Round omp's fractional milliseconds: syn-a1 duration 200.4→200, ttft 60.6→61;
    // syn-a2 duration 150.5→151; missing ttft remains None.
    let latency = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT duration_ms, ttft_ms FROM usage_events WHERE source_record_key = ?1",
                [key],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(
        latency("omp:message:syn-a1:syn-mc1:2026-01-05T10:00:05.000Z"),
        (Some(200), Some(61))
    );
    assert_eq!(
        latency("omp:message:syn-a2:syn-a1:2026-01-05T10:00:06.000Z"),
        (Some(151), None)
    );
    assert_eq!(
        latency("omp:usage:syn-u1:syn-a2:2026-01-05T10:00:07.000Z"),
        (None, None),
        "辅助载体无延迟字段"
    );
    assert_eq!(diag_count(&storage, "usage_shape_deviation"), 1);
}

// Manual calculation (synthetic-fork-inherited): the source has 2 events (150+300); the fork copies
// source lines L3–L5 verbatim and adds assistant syn-fa-3 (15). There are 3 calls and input_total=350
// (derived input+cacheRead+cacheWrite: (100+0+0)+(200+40+0)+(10+0+0)),
// cache_read=40, output=115, total=465. See test _expectations.md for the known difference.
#[test]
fn fork_inherited_entries_dedup_across_files() {
    let dir = TempDir::new("omp-fork");
    let case = synthetic_root("synthetic-fork-inherited").join("sessions/--C--syn--");
    let source = std::fs::read(
        case.join("2026-01-05T10-00-00-060Z_00000000-0000-7000-8000-00000000d060.jsonl"),
    )
    .unwrap();
    let fork = std::fs::read(
        case.join("2026-01-05T11-00-00-061Z_00000000-0000-7000-8000-00000000d061.jsonl"),
    )
    .unwrap();
    // Scan the source alone first, then add the fork; each file is scanned once per round.
    let root = omp_root_with_file(
        &dir,
        "--C--syn--/2026-01-05T10-00-00-060Z_00000000-0000-7000-8000-00000000d060.jsonl",
        &source,
    );
    let (_db, storage) = temp_storage("omp-fork");
    let first = run_omp(&storage, &root, 1_800_000_000_000);
    assert_eq!(first[0].files.len(), 1);
    assert_eq!(first[0].outcome.as_ref().unwrap().added, 2);

    omp_root_with_file(
        &dir,
        "--C--syn--/2026-01-05T11-00-00-061Z_00000000-0000-7000-8000-00000000d061.jsonl",
        &fork,
    );
    let second = run_omp(&storage, &root, 1_800_000_000_000 + 1000);
    let report = &second[0];
    assert_eq!(report.files.len(), 2);
    assert_eq!(report.files[0].status, "unchanged", "源文件无变化短路");
    assert_eq!(report.files[1].status, "complete");
    assert_eq!(
        report.files[1].events, 3,
        "fork 文件产出 2 复制条目 + 1 新条目"
    );
    let outcome = report.outcome.as_ref().unwrap();
    // Known difference, as in pi: copied entries have the same four-part key, but session_id/
    // parent_session_id come from the fork header. Stored events with that key have different content: conflict
    // handling keeps the first scanned event, preventing double-counting and preserving source-session ownership.
    assert_eq!(outcome.added, 1, "仅 fork 自有新条目共入");
    assert_eq!(outcome.conflicts, 2, "复制条目与源会话已存事件冲突");
    assert_eq!(outcome.unchanged, 0);

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 3, "复制件不双计");
    assert_eq!(summary.totals.input_total_known, Some(350));
    assert_eq!(summary.totals.cache_read_known, Some(40));
    assert_eq!(summary.totals.output_total_known, Some(115));
    assert_eq!(summary.totals.total_tokens_known, Some(465));

    // A new fork entry retains the fork session identity and parentSession.
    let (session, parent): (String, String) = storage
        .conn()
        .query_row(
            "SELECT session_id, parent_session_id FROM usage_events
             WHERE source_record_key = 'omp:message:syn-fa-3:syn-fa-2:2026-01-05T11:00:01.000Z'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(session, "syn-omp-fork");
    assert_eq!(parent, "syn-omp-src");

    // Copied entries keep the first scanned source session's ownership and are marked as conflicts.
    let kept: (String, Option<String>, i64) = storage
        .conn()
        .query_row(
            "SELECT session_id, parent_session_id, conflict FROM usage_events
             WHERE source_record_key = 'omp:message:syn-fa-1:syn-fm-1:2026-01-05T10:00:02.000Z'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(kept.0, "syn-omp-src");
    assert_eq!(kept.1, None);
    assert_eq!(kept.2, 1);
    assert_eq!(diag_count(&storage, "update_conflict"), 2);
    let _ = dir;
}

// Manual calculation (synthetic-subagent-nested): main-session syn-ma-1 (10/5/0/0/15) is primary;
// two-level Research.jsonl syn-sa-1 (100/50/0/0/150) and three-level nested
// Research/Research.Compactor.jsonl syn-sa-2 (200/60/40/0/300) are sub_agent.
// Both parents are the nearest <ts>_<uuid> ancestor directory d070. Sum: call_count=3,
// input_total=350 (derived), cache_read=40, output=115, total=465, distinct sessions=3.
#[test]
fn nested_subagent_parent_from_directory_shape() {
    let (_db, storage) = temp_storage("omp-nested");
    let root = synthetic_root("synthetic-subagent-nested");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    let report = &reports[0];
    assert_eq!(report.files.len(), 3, "主会话 + 两层子 Agent + 三层嵌套");
    for file in &report.files {
        assert_eq!(file.status, "complete");
        assert_eq!(file.events, 1);
    }
    assert_eq!(report.outcome.as_ref().unwrap().added, 3);

    let row_for = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT call_category, session_id, parent_session_id FROM usage_events
                 WHERE source_record_key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap()
    };
    let main = row_for("omp:message:syn-ma-1:-:2026-01-05T10:00:05.000Z");
    assert_eq!(main.0, "primary");
    assert_eq!(main.1, "syn-omp-main");
    assert_eq!(main.2, None, "主会话无父");
    let parent_uuid = "00000000-0000-7000-8000-00000000d070";
    let sub1 = row_for("omp:message:syn-sa-1:-:2026-01-05T10:01:05.000Z");
    assert_eq!(sub1.0, "sub_agent");
    assert_eq!(sub1.1, "syn-omp-sub1", "子 Agent 自有会话头");
    assert_eq!(sub1.2.as_deref(), Some(parent_uuid));
    let sub2 = row_for("omp:message:syn-sa-2:-:2026-01-05T10:02:05.000Z");
    assert_eq!(sub2.0, "sub_agent");
    assert_eq!(sub2.1, "syn-omp-sub2");
    assert_eq!(
        sub2.2.as_deref(),
        Some(parent_uuid),
        "隔代不归名：归最近的 <ts>_<uuid> 祖先目录"
    );

    let distinct_sessions: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(DISTINCT session_id) FROM usage_events",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(distinct_sessions, 3);

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 3);
    assert_eq!(summary.totals.input_total_known, Some(350));
    assert_eq!(summary.totals.cache_read_known, Some(40));
    assert_eq!(summary.totals.output_total_known, Some(115));
    assert_eq!(summary.totals.total_tokens_known, Some(465));
}

// Manual calculation (synthetic-error-aborted): both events are primary; syn-e-1 error,
// syn-e-2 aborted (no duration/ttft). Sum: input_total=25, cache_read=5,
// cache_write=0, output=25, total=50.
#[test]
fn error_and_aborted_stop_reasons_map_to_error_status() {
    let (_db, storage) = temp_storage("omp-err");
    let root = synthetic_root("synthetic-error-aborted");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    assert_eq!(reports[0].files[0].status, "complete");
    assert_eq!(reports[0].files[0].events, 2);

    let row_for = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT error_status, duration_ms, ttft_ms FROM usage_events
                 WHERE source_record_key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .unwrap()
    };
    let e1 = row_for("omp:message:syn-e-1:-:2026-01-05T10:00:01.000Z");
    assert_eq!(e1.0, "error");
    assert_eq!(e1.1, Some(100), "duration 100.4→100");
    assert_eq!(e1.2, None, "ttft 缺字段保持 unknown");
    let e2 = row_for("omp:message:syn-e-2:syn-e-1:2026-01-05T10:00:02.000Z");
    assert_eq!(e2.0, "aborted");
    assert_eq!(e2.1, None, "aborted 条目无 duration（真实同形状）");
    assert_eq!(e2.2, None);

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 2);
    assert_eq!(summary.totals.input_total_known, Some(25));
    assert_eq!(summary.totals.cache_read_known, Some(5));
    assert_eq!(summary.totals.cache_write_known, Some(0));
    assert_eq!(summary.totals.output_total_known, Some(25));
    assert_eq!(summary.totals.total_tokens_known, Some(50));
}

// Manual calculation (synthetic-cost-estimated): syn-c1 cost.total=0.058278 maps to 58278 micro-USD,
// estimated; syn-c2 cost.total=0 is not mapped. Sum: input_total=105, output=55, total=160.
#[test]
fn cost_total_positive_maps_estimated_zero_stays_unknown() {
    let (_db, storage) = temp_storage("omp-cost");
    let root = synthetic_root("synthetic-cost-estimated");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    assert_eq!(reports[0].files[0].events, 2);

    let cost_for = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT cost_amount_minor, cost_currency, cost_kind FROM usage_events
                 WHERE source_record_key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(
        cost_for("omp:message:syn-c1:-:2026-01-05T10:00:01.000Z"),
        (Some(58278), Some("USD".into()), Some("estimated".into()))
    );
    assert_eq!(
        cost_for("omp:message:syn-c2:syn-c1:2026-01-05T10:00:02.000Z"),
        (None, None, None),
        "cost.total=0 与无价目不可区分，不映射"
    );

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 2);
    assert_eq!(summary.totals.input_total_known, Some(105));
    assert_eq!(summary.totals.total_tokens_known, Some(160));
}

// Manual calculation (synthetic-detect-supported): title (v=1) first, then session v3;
// 5 lines and 1 event (syn-a1: 100/10/0/0/110, duration 100.4→100, ttft 50.4→50).
#[test]
fn detect_supported_title_first_and_full_scan() {
    let adapter = OmpAdapter::new();
    let case = synthetic_root("synthetic-detect-supported");
    let path = case.join(
        "sessions/--C--syn--/2026-01-05T10-00-00-010Z_00000000-0000-7000-8000-00000000d010.jsonl",
    );
    assert_eq!(
        adapter.detect(&path).unwrap(),
        DetectOutcome::Supported {
            format: "omp-session-jsonl".to_string(),
            format_version: Some("3".to_string()),
            basis: VersionBasis::KnownVersion,
        }
    );

    let (_db, storage) = temp_storage("omp-detect");
    let reports = run_omp(&storage, &case, 1_800_000_000_000);
    let report = &reports[0];
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].status, "complete");
    assert_eq!(report.files[0].lines_read, 5);
    assert_eq!(report.files[0].records_seen, 5);
    assert_eq!(report.files[0].events, 1);
    assert_eq!(report.outcome.as_ref().unwrap().added, 1);

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 1);
    assert_eq!(
        summary.totals.input_total_known,
        Some(100),
        "派生口径 input+cacheRead+cacheWrite=100+0+0"
    );
    assert_eq!(summary.totals.cache_read_known, Some(0));
    assert_eq!(summary.totals.output_total_known, Some(10));
    assert_eq!(summary.totals.total_tokens_known, Some(110));

    let latency: (i64, i64) = storage
        .conn()
        .query_row(
            "SELECT duration_ms, ttft_ms FROM usage_events
             WHERE source_record_key = 'omp:message:syn-a1:syn-u1:2026-01-05T10:00:05.000Z'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(latency, (100, 50));
}

#[test]
fn detect_session_header_first_also_supported() {
    // omp detection also accepts a session header first, as pi does; retain that documented limit.
    let dir = TempDir::new("omp-detect-pi-shape");
    let path = dir.path().join("pi-shape.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"session\",\"version\":3,\"id\":\"syn-omp-sh\",\"timestamp\":\"2026-01-05T10:00:00.000Z\"}\n",
    )
    .unwrap();
    let adapter = OmpAdapter::new();
    assert_eq!(
        adapter.detect(&path).unwrap(),
        DetectOutcome::Supported {
            format: "omp-session-jsonl".to_string(),
            format_version: Some("3".to_string()),
            basis: VersionBasis::KnownVersion,
        }
    );
    let _ = dir;
}

#[test]
fn detect_pending_when_only_title_without_session() {
    // A title without a session header in the first 4 lines may be an incomplete write; retry detection next round.
    let dir = TempDir::new("omp-detect-title");
    let path = dir.path().join("title-only.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"title\",\"v\":1,\"title\":\"syn-only\",\"updatedAt\":\"2026-01-05T10:00:00.000Z\"}\n",
    )
    .unwrap();
    let adapter = OmpAdapter::new();
    assert_eq!(adapter.detect(&path).unwrap(), DetectOutcome::Pending);
    let _ = dir;
}

#[test]
fn detect_pending_on_empty_file() {
    let dir = TempDir::new("omp-empty");
    let path = dir.path().join("empty.jsonl");
    std::fs::write(&path, b"").unwrap();
    let adapter = OmpAdapter::new();
    assert_eq!(adapter.detect(&path).unwrap(), DetectOutcome::Pending);
    let _ = dir;
}

// Manual calculation (synthetic-unsupported-version retains its historical directory name; behavior changed in V30):
// both an unlisted numeric version (version=4) and a versionless legacy format use
// LatestFallback with session_v3. Older omp files have not been checked or identified as incompatible;
// do not reject them directly. pi has a separate known-incompatible branch. Each file has one event
// (100/10/0/0/110): call_count=2, input_total=200 (derived), output=20,
// total=220; events use parse_basis=latest_fallback; files are active_compat;
// detection records one latest_fallback diagnostic per file.
#[test]
fn v17_unknown_version_falls_back_with_compat_mark() {
    let adapter = OmpAdapter::new();
    let case = synthetic_root("synthetic-unsupported-version");
    let v4 = case.join(
        "sessions/--C--syn--/2026-01-05T10-00-00-020Z_00000000-0000-7000-8000-00000000d020.jsonl",
    );
    let legacy = case.join(
        "sessions/--C--syn--/2026-01-05T10-00-00-021Z_00000000-0000-7000-8000-00000000d021.jsonl",
    );
    // Both unlisted numeric versions and missing versions use the latest parser with compatibility markers.
    assert_eq!(
        adapter.detect(&v4).unwrap(),
        DetectOutcome::Supported {
            format: "omp-session-jsonl".to_string(),
            format_version: Some("4".to_string()),
            basis: VersionBasis::LatestFallback,
        }
    );
    assert_eq!(
        adapter.detect(&legacy).unwrap(),
        DetectOutcome::Supported {
            format: "omp-session-jsonl".to_string(),
            format_version: None,
            basis: VersionBasis::LatestFallback,
        }
    );

    let (_db, storage) = temp_storage("omp-uv");
    let reports = run_omp(&storage, &case, 1_800_000_000_000);
    let report = &reports[0];
    assert_eq!(report.files.len(), 2);
    for file in &report.files {
        assert_eq!(file.status, "complete");
        assert_eq!(file.events, 1, "兼容尝试成功，事件正常产出");
    }
    assert_eq!(
        report.files[0].detail.as_deref(),
        Some("latest_fallback: version compatibility unverified (found: 4)")
    );
    assert_eq!(
        report.files[1].detail.as_deref(),
        Some("latest_fallback: version compatibility unverified (found: missing)")
    );
    let outcome = report.outcome.as_ref().unwrap();
    assert_eq!(
        (outcome.added, outcome.conflicts, outcome.errors),
        (2, 0, 0)
    );

    // Successfully parsed compatible data contributes to statistics.
    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 2);
    assert_eq!(summary.totals.input_total_known, Some(200));
    assert_eq!(summary.totals.output_total_known, Some(20));
    assert_eq!(summary.totals.total_tokens_known, Some(220));

    // Persist compatibility markers in event parse_basis, file active_compat, and detection JSON.
    let row_for = |key: &str| {
        storage
            .conn()
            .query_row(
                "SELECT parse_basis, schema_version, session_id FROM usage_events
                 WHERE source_record_key = ?1",
                [key],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(
        row_for("omp:message:syn-m1:-:2026-01-05T10:00:05.000Z"),
        (
            Some("latest_fallback".into()),
            "4".into(),
            Some("syn-omp-v4".into())
        )
    );
    // A versionless legacy format has schema_version=unknown and retains the fallback parse basis.
    assert_eq!(
        row_for("omp:message:syn-l1:-:2026-01-05T10:00:05.000Z"),
        (
            Some("latest_fallback".into()),
            "unknown".into(),
            Some("syn-omp-legacy".into())
        )
    );
    assert_eq!(
        diag_count(&storage, "latest_fallback"),
        2,
        "兼容尝试逐文件可见，不是静默处理"
    );
    let statuses: Vec<(String, String)> = {
        let mut stmt = storage
            .conn()
            .prepare("SELECT status, format_status FROM source_files ORDER BY file_id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(statuses.len(), 2);
    for (status, format_status) in &statuses {
        assert_eq!(status, "active_compat");
        let fs: serde_json::Value = serde_json::from_str(format_status).unwrap();
        assert_eq!(fs["basis"], "latest_fallback");
        assert_eq!(fs["compat"], "unverified");
    }
    // file_id order: d020 (version=4), then d021 (missing version).
    let fs0: serde_json::Value = serde_json::from_str(&statuses[0].1).unwrap();
    let fs1: serde_json::Value = serde_json::from_str(&statuses[1].1).unwrap();
    assert_eq!(fs0["found_version"], "4");
    assert_eq!(fs1["found_version"], serde_json::Value::Null);

    // A repeated scan adds no events; compatibility markers preserve deduplication.
    let second = run_omp(&storage, &case, 1_800_000_000_000 + 1000);
    let added2: i64 = second
        .iter()
        .filter_map(|r| r.outcome.as_ref().map(|o| o.added))
        .sum();
    assert_eq!(added2, 0);
}

#[test]
fn v17_unknown_format_fails_closed_not_success_zero() {
    let adapter = OmpAdapter::new();
    let path = synthetic_root("synthetic-not-omp").join(
        "sessions/--C--syn--/2026-01-05T10-00-00-030Z_00000000-0000-7000-8000-00000000d030.jsonl",
    );
    let outcome = adapter.detect(&path).unwrap();
    assert!(
        matches!(outcome, DetectOutcome::UnknownFormat { .. }),
        "首行非 title/session ⇒ UnknownFormat（即使第 2 行是合法 session 头）"
    );

    let (_db, storage) = temp_storage("omp-nf");
    let root = synthetic_root("synthetic-not-omp");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    let report = &reports[0];
    assert_eq!(report.files[0].status, "unknown_format");
    assert_eq!(report.files[0].events, 0);
    assert_eq!(diag_count(&storage, "unknown_format"), 1);
}

// Manual calculation (synthetic-unknown-record-type): one event (syn-m1: 7/3/0/0/10).
// Unknown type brand_new_thing appears twice; diagnose each type once per file.
#[test]
fn unknown_record_type_ignored_with_single_diagnostic() {
    let (_db, storage) = temp_storage("omp-urt");
    let root = synthetic_root("synthetic-unknown-record-type");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    let report = &reports[0];
    assert_eq!(report.files[0].status, "complete");
    assert_eq!(report.files[0].records_seen, 5);
    assert_eq!(report.files[0].events, 1);
    assert_eq!(report.files[0].diagnostics, 1);
    assert_eq!(diag_count(&storage, "unknown_record_type"), 1);

    let summary = summary(&storage, "2026-01-05", "2026-01-05");
    assert_eq!(summary.totals.call_count, 1);
    assert_eq!(summary.totals.input_total_known, Some(7));
    assert_eq!(summary.totals.output_total_known, Some(3));
    assert_eq!(summary.totals.total_tokens_known, Some(10));
    // An unknown entry type does not reject the file; its state remains active.
    let status: Option<String> = storage
        .conn()
        .query_row("SELECT status FROM source_files", [], |r| r.get(0))
        .optional()
        .unwrap();
    assert_eq!(status.as_deref(), Some("active"));
}

#[test]
fn model_usage_entries_import_as_auxiliary_calls_and_change_logs_are_excluded() {
    let dir = TempDir::new("omp-model-usage");
    let root = dir.path().join(".omp/agent/sessions");
    let project = root.join("--C--syn--");
    std::fs::create_dir_all(&project).unwrap();
    let lines = [
        json!({"type":"session","version":3,"id":"syn-session","timestamp":"2026-11-17T00:00:00.000Z"}),
        json!({"type":"model_usage","id":"syn-mu-1","parentId":"syn-parent","timestamp":"2026-11-17T00:00:01.000Z",
            "purpose":"task-completion-probe","api":"openai-completions","provider":"zhipu-coding-plan","model":"glm-5.3-flash",
            "stopReason":"stop","usage":{"input":100,"output":20,"cacheRead":50,"cacheWrite":10,
                "reasoningTokens":5,"totalTokens":180,"cost":{"total":0.0015}}}),
        json!({"type":"model_usage","id":"syn-mu-2","parentId":"syn-mu-1","timestamp":"2026-11-17T00:00:02.000Z",
            "purpose":"job-widget","api":"openai-completions","provider":"zhipu-coding-plan","model":"glm-5.3-flash",
            "stopReason":"aborted","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"total":0}}}),
        json!({"type":"mode_change","id":"syn-mode","parentId":"syn-mu-2","timestamp":"2026-11-17T00:00:03.000Z","mode":"plan"}),
        json!({"type":"reset_boundary","id":"syn-reset","parentId":"syn-mode","timestamp":"2026-11-17T00:00:04.000Z"}),
    ];
    let body = lines
        .iter()
        .map(|line| line.to_string() + "\n")
        .collect::<String>();
    let session =
        project.join("2026-11-17T00-00-00-000Z_00000000-0000-7000-8000-000000000001.jsonl");
    std::fs::write(session, body).unwrap();
    std::fs::write(
        project.join("changes.jsonl"),
        concat!(
            "{\"type\":\"call\",\"agent\":\"editor\",\"tool\":\"write\",\"start\":1,\"end\":2,\"label\":\"write\"}\n",
            "{\"type\":\"change\",\"path\":\"src/lib.rs\",\"before\":{},\"after\":{},\"at\":3}\n"
        ),
    )
    .unwrap();

    let (_db, storage) = temp_storage("omp-model-usage");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    assert_eq!(reports[0].files.len(), 2);
    assert_eq!(reports[0].outcome.as_ref().unwrap().added, 2);
    assert_eq!(diag_count(&storage, "unknown_format"), 0);
    assert_eq!(diag_count(&storage, "unknown_record_type"), 0);
    let expected_summary = summary(&storage, "2026-11-17", "2026-11-17");
    assert_eq!(expected_summary.totals.call_count, 2);
    assert_eq!(expected_summary.totals.input_total_known, Some(160));
    assert_eq!(expected_summary.totals.uncached_known, Some(100));
    assert_eq!(expected_summary.totals.cache_read_known, Some(50));
    assert_eq!(expected_summary.totals.cache_write_known, Some(10));
    assert_eq!(expected_summary.totals.output_total_known, Some(20));
    assert_eq!(expected_summary.totals.total_tokens_known, Some(180));

    let row = storage
        .conn()
        .query_row(
            "SELECT call_category, provider_id, model_raw, output_reasoning,
                    cost_amount_minor, cost_currency, cost_kind, error_status
             FROM usage_events WHERE source_record_key LIKE 'omp:model_usage:syn-mu-1:%'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "auxiliary".into(),
            "zhipu-coding-plan".into(),
            "glm-5.3-flash".into(),
            5,
            1500,
            "USD".into(),
            "estimated".into(),
            None,
        )
    );
    let statuses: Vec<String> = storage
        .conn()
        .prepare("SELECT status FROM source_files ORDER BY status")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(statuses, ["active", "active"]);
    let health: String = storage
        .conn()
        .query_row("SELECT health FROM source_instances", [], |r| r.get(0))
        .unwrap();
    assert_eq!(health, "ok");

    let repeated = run_omp(&storage, &root, 1_800_000_000_001);
    assert!(repeated[0]
        .files
        .iter()
        .all(|file| file.status == "unchanged"));
    storage
        .conn()
        .execute_batch(
            "UPDATE source_instances SET parser_version='omp-session-1',health='degraded';
             UPDATE usage_events SET parser_version='omp-session-1';
             UPDATE source_files SET status='unsupported',format_status=NULL WHERE file_id LIKE '%changes.jsonl';
             DELETE FROM ingestion_checkpoints WHERE scope_key IN (SELECT file_identity FROM source_files WHERE status='unsupported');
             INSERT INTO diagnostics(instance_id,code,message,created_ms) SELECT instance_id,'unknown_format','old audit detection',1 FROM source_instances;",
        )
        .unwrap();
    use llm_usage_core::adapters::{built_in_adapters, framework::*};
    let discovery = DiscoverContext {
        home_dir: Some(dir.path().into()),
        ..Default::default()
    };
    for adapter in built_in_adapters() {
        let config = RunConfig {
            now_ms: 1_800_000_000_002,
            timezone: "UTC".into(),
            trigger: llm_usage_core::jobs::TriggerKind::Manual,
            origin_host_id: None,
            limits: ScanLimits::default(),
            run_id_prefix: format!("recovery-{}", adapter.adapter_id()),
        };
        let reports = run_adapter_scan(&storage, adapter.as_ref(), &discovery, &config).unwrap();
        if adapter.adapter_id() == "omp" {
            assert_eq!(reports[0].outcome.as_ref().unwrap().conflicts, 0);
        }
    }
    assert_eq!(diag_count(&storage, "unknown_format"), 1);
    assert_eq!(
        storage
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM source_files WHERE status='active'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        2
    );
    assert_eq!(
        storage
            .conn()
            .query_row(
                "SELECT health FROM source_instances WHERE agent='oh-my-pi'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "ok"
    );
    assert_eq!(
        summary(&storage, "2026-11-17", "2026-11-17").totals,
        expected_summary.totals
    );
}

#[test]
fn audit_shape_is_checked_on_every_line_and_on_old_consumed_files() {
    let dir = TempDir::new("omp-audit-shape");
    let file = dir.path().join("changes.jsonl");
    let valid = json!({"type":"call","agent":"editor","tool":"write","start":1,"end":2});
    let mut unexpected = valid.clone();
    unexpected["usage"] = json!({"output":10});
    std::fs::write(&file, format!("{unexpected}\n")).unwrap();
    assert!(matches!(
        OmpAdapter::new().detect(&file).unwrap(),
        DetectOutcome::UnknownFormat { .. }
    ));

    std::fs::write(&file, format!("{valid}\n{unexpected}\n{valid}\n")).unwrap();
    let (_db, storage) = temp_storage("omp-audit-shape");
    let now = 1_800_000_000_000;
    run_omp(&storage, dir.path(), now);
    assert_eq!(diag_count(&storage, "invalid_change_audit_record"), 1);
    storage.conn().execute_batch("UPDATE ingestion_checkpoints SET parse_context=json_remove(parse_context,'$.invalid_audit_record','$.change_audit'); UPDATE source_files SET status='active';").unwrap();
    let mut limits = llm_usage_core::adapters::framework::ScanLimits::default();
    limits.jsonl.max_lines = Some(1);
    for i in 1..=4 {
        run_omp_with_limits(&storage, dir.path(), now + i, limits.clone());
    }
    assert_eq!(diag_count(&storage, "invalid_change_audit_record"), 2);
    assert_eq!(
        storage
            .conn()
            .query_row("SELECT status FROM source_files", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "degraded"
    );
    assert_eq!(
        storage
            .conn()
            .query_row("SELECT COUNT(*) FROM usage_events", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn selective_commit_journal_recovers_unchanged_old_files_through_parallel_discovery() {
    use llm_usage_core::adapters::{built_in_adapters, framework::*};
    use llm_usage_core::{jobs::TriggerKind, storage::Storage};
    use std::sync::{Arc, Mutex};

    let dir = TempDir::new("omp-selective-journal");
    let project = dir.path().join(".omp/agent/sessions/synthetic");
    let child = project.join("2026-11-17T00-00-00-000Z_00000000-0000-7000-8000-000000000001");
    std::fs::create_dir_all(&child).unwrap();
    let journal = concat!(
        "{\"type\":\"change\",\"agent\":\"Main\",\"at\":1,\"tool\":\"edit\",\"path\":\"C:/src/test.rs\",\"base\":null,\"edit\":[[0,0,[\"synthetic\"]]],\"sum\":\"abc123\"}\n",
        "{\"type\":\"change\",\"agent\":\"child\",\"parent\":\"Main\",\"at\":2,\"tool\":\"edit\",\"path\":\"C:/src/test.rs\",\"gap\":[[0,1,[]]],\"edit\":\"37-abc123\",\"sum\":\"-\"}\n",
        "{\"type\":\"change\",\"agent\":\"Main\",\"at\":3,\"tool\":\"edit\",\"path\":\"C:/src/test.bin\"}\n",
        "{\"type\":\"commit\",\"agent\":\"Main\",\"at\":4,\"sha\":\"1234567890abcdef1234567890abcdef12345678\",\"paths\":[\"src/test.rs\"]}\n",
    );
    let old_call =
        "{\"type\":\"call\",\"agent\":\"Main\",\"tool\":\"edit\",\"start\":0,\"end\":1}\n";
    let audit_file = child.join("changes.jsonl");
    std::fs::write(&audit_file, journal).unwrap();
    std::fs::write(
        project.join("changes.jsonl"),
        format!("{old_call}{journal}"),
    )
    .unwrap();
    let session = project.join("session.jsonl");
    std::fs::write(&session, concat!(
        "{\"type\":\"session\",\"version\":3,\"id\":\"synthetic\",\"timestamp\":\"2026-11-17T00:00:00Z\"}\n",
        "{\"type\":\"model_usage\",\"id\":\"call\",\"timestamp\":\"2026-11-17T00:00:01Z\",\"provider\":\"test\",\"model\":\"test\",\"purpose\":\"job\",\"usage\":{\"input\":10,\"output\":2,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":12}}\n",
    )).unwrap();
    assert!(matches!(
        OmpAdapter::new().detect(&audit_file).unwrap(),
        DetectOutcome::Supported { format, .. }
            if format == llm_usage_core::adapters::omp::OMP_CHANGE_AUDIT_FORMAT
    ));

    let (_db, storage) = temp_storage("omp-selective-journal");
    let storage = Mutex::new(storage);
    let now = 1_800_000_000_000;
    let run = |offset: i64| {
        let adapters = built_in_adapters();
        let requests = adapters
            .iter()
            .map(|adapter| ParallelScanRequest {
                adapter: adapter.as_ref(),
                context: DiscoverContext {
                    home_dir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
                config: RunConfig {
                    now_ms: now + offset,
                    timezone: "UTC".into(),
                    trigger: TriggerKind::Manual,
                    origin_host_id: None,
                    limits: ScanLimits::default(),
                    run_id_prefix: format!("omp-audit-{offset}-{}", adapter.adapter_id()),
                },
                filter: InstanceFilter::default(),
            })
            .collect::<Vec<_>>();
        run_adapter_scans_parallel(&storage, &requests, None, Arc::new(|| true), None)
            .into_iter()
            .flat_map(|r| r.unwrap())
            .collect::<Vec<_>>()
    };
    let scalar = |s: &Storage, sql| -> i64 { s.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    let audit_id = normalize_path(&audit_file);
    let session_id = normalize_path(&session);
    let status = |s: &Storage, file: &str| -> String {
        s.conn()
            .query_row(
                "SELECT status FROM source_files WHERE file_id=?1",
                [file],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(run(0).len(), 1);
    let (revision, observed) = {
        let s = storage.lock().unwrap();
        assert_eq!(
            scalar(
                &s,
                "SELECT COUNT(*) FROM source_files WHERE status='active'"
            ),
            3
        );
        assert_eq!(scalar(&s, "SELECT COUNT(*) FROM usage_events"), 1);
        assert_eq!(scalar(&s, "SELECT total_tokens FROM usage_events"), 12);
        assert_eq!(scalar(&s, "SELECT COUNT(*) FROM diagnostics"), 0);
        s.conn().execute("DELETE FROM ingestion_checkpoints WHERE scope_key=(SELECT file_identity FROM source_files WHERE file_id=?1)", [&audit_id]).unwrap();
        s.conn()
            .execute(
                "UPDATE source_files SET status='unsupported',format_status=NULL WHERE file_id=?1",
                [&audit_id],
            )
            .unwrap();
        s.conn().execute_batch(
            "UPDATE ingestion_checkpoints SET parse_context=json_set(json_remove(parse_context,'$.change_audit'),'$.invalid_audit_record',json('true'))
             WHERE scope_key IN (SELECT file_identity FROM source_files WHERE file_id LIKE '%/changes.jsonl');
             UPDATE source_files SET status='degraded' WHERE file_id LIKE '%/changes.jsonl' AND status='active';
             UPDATE source_instances SET health='degraded';
             INSERT INTO diagnostics(instance_id,code,message,created_ms) SELECT instance_id,'unknown_format','old audit rejection',1 FROM source_instances;
             INSERT INTO diagnostics(instance_id,code,message,created_ms) SELECT instance_id,'invalid_change_audit_record','old consumed audit rejection',1 FROM source_instances;
             CREATE TRIGGER reject_audit_checkpoint BEFORE INSERT ON ingestion_checkpoints BEGIN SELECT RAISE(ABORT,'checkpoint failure'); END;",
        ).unwrap();
        (
            s.data_revision().unwrap(),
            scalar(&s, "SELECT observed_at_ms FROM usage_events"),
        )
    };
    run(1);
    {
        let s = storage.lock().unwrap();
        assert_eq!(status(&s, &audit_id), "unsupported");
        assert_eq!(
            scalar(
                &s,
                "SELECT COUNT(*) FROM source_files WHERE status='degraded'"
            ),
            1
        );
        assert_eq!(scalar(&s, "SELECT COUNT(*) FROM ingestion_checkpoints"), 2);
        s.conn()
            .execute_batch("DROP TRIGGER reject_audit_checkpoint")
            .unwrap();
    }
    let recovered = run(2);
    assert_eq!(
        recovered[0]
            .files
            .iter()
            .find(|f| f.file_id == session_id)
            .unwrap()
            .status,
        "unchanged"
    );
    assert_eq!(
        recovered[0].files.iter().map(|f| f.lines_read).sum::<u64>(),
        9
    );
    assert!(run(3)[0].files.iter().all(|f| f.status == "unchanged"));
    let s = storage.lock().unwrap();
    assert_eq!(status(&s, &audit_id), "active");
    assert_eq!(
        scalar(
            &s,
            "SELECT COUNT(*) FROM source_instances WHERE health='ok'"
        ),
        1
    );
    assert_eq!(
        scalar(
            &s,
            "SELECT COUNT(*) FROM source_files WHERE status='active'"
        ),
        3
    );
    assert_eq!(
        scalar(
            &s,
            "SELECT COUNT(*) FROM usage_events WHERE total_tokens=12 AND conflict=0"
        ),
        1
    );
    assert_eq!(
        scalar(&s, "SELECT observed_at_ms FROM usage_events"),
        observed
    );
    assert_eq!(s.data_revision().unwrap(), revision);
    assert_eq!(diag_count(&s, "unknown_format"), 1);
    assert_eq!(diag_count(&s, "invalid_change_audit_record"), 1);
}

#[test]
fn selective_journal_checks_filename_nested_delta_and_appended_records() {
    use std::io::Write;
    let dir = TempDir::new("omp-audit-mixed");
    let audit = dir.path().join("changes.jsonl");
    let other = dir.path().join("other.jsonl");
    let good = json!({"type":"change","agent":"Main","tool":"edit","at":1,"path":"C:/src/test.rs",
        "base":"37-abc123","edit":[[0,1,["synthetic"]]],"sum":"abc123"});
    let mut wrong_delta = good.clone();
    wrong_delta["edit"] = json!([[0,1,[{"usage":{"output":10}}]]]);
    let mut misplaced = good.clone();
    misplaced["path"] = json!("C:/src/other.rs");
    std::fs::write(&audit, format!("{wrong_delta}\n")).unwrap();
    std::fs::write(&other, format!("{misplaced}\n")).unwrap();
    let adapter = OmpAdapter::new();
    for file in [&audit, &other] {
        assert!(matches!(
            adapter.detect(file).unwrap(),
            DetectOutcome::UnknownFormat { .. }
        ));
    }
    std::fs::write(&audit, format!("{good}\n")).unwrap();
    let (_db, s) = temp_storage("omp-audit-mixed");
    let now = 1_800_000_000_000;
    run_omp(&s, dir.path(), now);
    let mixed_usage = json!({"type":"model_usage","id":"not-a-session","timestamp":"2026-11-17T00:00:01Z",
        "provider":"test","model":"test","usage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":3}});
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(&audit)
            .unwrap(),
        "{wrong_delta}\n{mixed_usage}"
    )
    .unwrap();
    run_omp(&s, dir.path(), now + 1);
    let scalar = |sql| s.conn().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(diag_count(&s, "invalid_change_audit_record"), 2);
    assert_eq!(
        scalar("SELECT COUNT(*) FROM source_files WHERE status='degraded'"),
        1
    );
    assert_eq!(
        scalar("SELECT COUNT(*) FROM source_files WHERE status='unsupported'"),
        1
    );
    assert_eq!(scalar("SELECT COUNT(*) FROM usage_events"), 0);
}

#[test]
fn invalid_model_usage_keeps_the_call_and_degraded_health() {
    let dir = TempDir::new("omp-invalid-model-usage");
    let root = dir.path().join("sessions/--C--syn--");
    std::fs::create_dir_all(&root).unwrap();
    let lines = [
        json!({"type":"session","version":3,"id":"syn-session","timestamp":"2026-11-17T00:00:00.000Z"}),
        json!({"type":"model_usage","id":"syn-mu-invalid","parentId":null,"timestamp":"2026-11-17T00:00:01.000Z",
            "purpose":"task-completion-probe","api":"openai-completions","provider":"zhipu-coding-plan","model":"glm-5.3-flash",
            "stopReason":"error","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":null,"cost":{"total":0}}}),
    ];
    let body = lines
        .iter()
        .map(|line| line.to_string() + "\n")
        .collect::<String>();
    std::fs::write(
        root.join("2026-11-17T00-00-00-000Z_00000000-0000-7000-8000-000000000001.jsonl"),
        body,
    )
    .unwrap();
    let (_db, storage) = temp_storage("omp-invalid-model-usage");
    let reports = run_omp(&storage, &root, 1_800_000_000_000);
    assert_eq!(reports[0].outcome.as_ref().unwrap().added, 1);
    assert_eq!(diag_count(&storage, "usage_shape_deviation"), 1);
    let summary = summary(&storage, "2026-11-17", "2026-11-17");
    assert_eq!(summary.totals.call_count, 1);
    assert_eq!(summary.totals.total_tokens_known, None);
    let row: (String, String) = storage
        .conn()
        .query_row(
            "SELECT quality_bucket, error_status FROM usage_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("unknown".into(), "error".into()));
    let status: String = storage
        .conn()
        .query_row("SELECT status FROM source_files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "degraded");
}
