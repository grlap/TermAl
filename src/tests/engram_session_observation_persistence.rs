// Deterministic operation- and byte-count tests for normalized
// `session_engram_observations` persistence, zero-copy clean session writes,
// single-record delta updates, single-snapshot readbacks, rollback/race
// durability, whole-record restore convergence, rejection custody, legacy
// migration (non-empty and empty), boot query bounds, and reader-floor upgrades.
// All fixtures are disposable in-memory or repository-local SQLite files; zero
// live database access and zero elapsed-time assertions.

use super::*;
use crate::engram::import::EngramImportReconciliationJournal;
use crate::engram::unadmitted::{
    TEST_OBSERVATION_READBACK_AFTER_TABLE_MISS, reset_test_observation_persist_stats,
    test_observation_persist_stats,
};
use crate::persist::{
    METADATA_COMMIT_INTEGRITY_FAULT, SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION,
    SQLITE_SESSION_OBSERVATIONS_IMPORT_PREDECESSOR, SQLITE_SESSION_OBSERVATIONS_PREDECESSOR,
    TEST_SESSION_OBSERVATIONS_FLOOR_FAULT, engram_import_reconciliation_units,
    prepare_existing_sqlite_state_reader_floor, read_metadata_units_unchecked,
    validate_sqlite_state_schema_for_version,
};
use crate::state::{acknowledge_persisted_observations, mark_persisted_observations_uncertain};
use crate::wire::Message;

fn fixture_closing_scope() -> EngramRuntimeClosingScope {
    EngramRuntimeClosingScope {
        binding: None,
        store: EngramAuthorityStoreKey {
            database_path: "fixture-engram.db".into(),
            project_id: "github.com/example/fixture".into(),
        },
        connection: EngramConnectionConfig {
            binary_path: "fixture-engram".into(),
            project_file: "fixture/.engram-project".into(),
            home: "fixture-home".into(),
            project_root: "fixture-root".into(),
            actor_id: "fixture/agent".into(),
            actor_context: Some("agent=test".into()),
            session_id: "session-fixture".into(),
        },
        historical_fields: BTreeMap::new(),
        root: EngramNamedRootState::None,
        workdir: "fixture-workdir".into(),
    }
}

fn fixture_closing_job(
    turn_ref: &str,
    last_error: Option<&str>,
    terminal_failure: Option<&str>,
) -> EngramRuntimeClosingJob {
    let mut trace = EngramRuntimeObservedTurn::adopted(format!("notice-{turn_ref}"), 1);
    trace.host_turn_ref = turn_ref.to_owned();
    let mut job = EngramRuntimeClosingJob::new(trace, None, fixture_closing_scope());
    job.attempts = if terminal_failure.is_some() { 1 } else { 0 };
    job.last_error = last_error.map(str::to_owned);
    job.terminal_failure = terminal_failure.map(str::to_owned);
    job
}

fn fixture_report(
    turn_ref: &str,
    session_id: &str,
    delivery: EngramRuntimeObservationDelivery,
) -> EngramRuntimeObservationReport {
    EngramRuntimeObservationReport {
        host_turn_ref: turn_ref.to_owned(),
        adopted_at: unadmitted_observation_timestamp(),
        notice_message_id: format!("notice-{turn_ref}"),
        generation: 1,
        version: 1,
        observing_session: session_id.to_owned(),
        connection: fixture_closing_scope().connection,
        store: fixture_closing_scope().store,
        call_timeout_ms: 5_000,
        attempts: 0,
        retry_at: unadmitted_observation_timestamp(),
        store_wait_notice_posted: false,
        envelopes: vec![EngramRuntimeObservationEnvelope {
            request: json!({
                "idempotency_key": format!("termal-unadmitted:{turn_ref}"),
                "occurrence": {
                    "kind": "unadmitted_turn",
                    "host_turn_ref": turn_ref,
                    "payload": "fixture-observation-body-".repeat(12),
                }
            }),
            delivery,
        }],
    }
}

fn read_session_value_json(path: &std::path::Path, session_id: &str) -> String {
    let db = open_sqlite_state_read_connection(path).expect("open disposable sqlite fixture");
    db.query_row(
        "SELECT value_json FROM sessions WHERE id = ?1",
        rusqlite::params![session_id],
        |row| row.get::<_, String>(0),
    )
    .expect("session row exists")
}

fn count_observation_rows(path: &std::path::Path, session_id: &str) -> usize {
    let db = open_sqlite_state_read_connection(path).expect("open disposable sqlite fixture");
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM session_engram_observations WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| row.get(0),
        )
        .expect("count observation rows");
    usize::try_from(count).unwrap()
}

fn run_delta_tick(
    state: &AppState,
    cache: &mut SqlitePersistConnectionCache,
    watermark: u64,
) -> anyhow::Result<(PersistDelta, Vec<String>)> {
    let delta = collect_persist_delta_from_shared_state(&state.inner, watermark);
    let persisted_ids = persist_delta_via_cache(cache, &state.persistence_path, &delta)?;
    acknowledge_persisted_observations(&state.inner, &delta, &persisted_ids);
    retain_unpersisted_session_changes(&state.inner, &delta, &persisted_ids);
    Ok((delta, persisted_ids))
}

fn create_warm_migrated_session(
    state: &AppState,
    cache: &mut SqlitePersistConnectionCache,
    retrying_job_count: usize,
    report_count: usize,
) -> (String, u64, usize) {
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Warm Session".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        let id = created.session.id;
        let record = inner.session_mut(&id).unwrap();
        let err_body = "retryable-closing-job-payload-".repeat(8);
        for i in 0..retrying_job_count {
            record
                .engram
                .unadmitted_closing_jobs
                .push(fixture_closing_job(
                    &format!("warm-job-{i:04}"),
                    Some(&format!("{err_body}-{i}")),
                    None,
                ));
        }
        for i in 0..report_count {
            record.engram.unadmitted_reports.push(fixture_report(
                &format!("warm-report-{i:04}"),
                &id,
                EngramRuntimeObservationDelivery::Recorded {
                    receipt: json!({"decision": "recorded", "observation": format!("obs-{i:04}")}),
                },
            ));
        }
        id
    };

    // Measure pre-migration embedded overhead on the exact warm session image.
    let legacy_embedded_bytes = {
        let inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        let mut legacy = PersistedSessionRecord::from_record(&inner.sessions[index]);
        legacy.engram_observation_storage_version = None;
        serde_json::to_string(&legacy).unwrap().len()
    };

    let (delta, persisted_ids) = run_delta_tick(state, cache, 0).unwrap();
    assert_eq!(persisted_ids, vec![session_id.clone()]);
    (session_id, delta.watermark, legacy_embedded_bytes)
}

#[test]
fn warm_history_message_and_preview_updates_cost_zero_observation_work_at_two_sizes() {
    let mut legacy_overhead_by_size = Vec::new();
    let mut migrated_row_bytes_by_size = Vec::new();
    for (label, job_count, report_count) in [("small", 2usize, 1usize), ("larger", 6usize, 3usize)]
    {
        let state = crate::tests::test_app_state();
        let mut cache = SqlitePersistConnectionCache::new();
        let (session_id, mut watermark, legacy_embedded_bytes) =
            create_warm_migrated_session(&state, &mut cache, job_count, report_count);

        let migrated_row_json = read_session_value_json(&state.persistence_path, &session_id);
        let migrated_row_val: Value = serde_json::from_str(&migrated_row_json).unwrap();
        assert_eq!(
            migrated_row_val["engramObservationStorageVersion"],
            json!(ENGRAM_OBSERVATION_STORAGE_VERSION)
        );
        assert!(
            migrated_row_val
                .get("engramUnadmittedClosingJobs")
                .is_none()
        );
        assert!(migrated_row_val.get("engramUnadmittedReports").is_none());
        assert_eq!(
            count_observation_rows(&state.persistence_path, &session_id),
            job_count + report_count
        );
        // Baseline comparison: legacy embedded sessions.value_json grows with
        // observation history; migrated sessions.value_json sheds that overhead.
        assert!(
            migrated_row_json.len() < legacy_embedded_bytes,
            "{label}: migrated sessions.value_json ({} B) must shed legacy embedded overhead ({} B)",
            migrated_row_json.len(),
            legacy_embedded_bytes
        );
        legacy_overhead_by_size.push(legacy_embedded_bytes - migrated_row_json.len());
        migrated_row_bytes_by_size.push(migrated_row_json.len());

        let expected_jobs;
        let expected_reports;
        {
            let inner = state.inner.lock().unwrap();
            let idx = inner.find_session_index(&session_id).unwrap();
            expected_jobs = inner.sessions[idx]
                .engram
                .unadmitted_closing_jobs
                .clone_values();
            expected_reports = inner.sessions[idx].engram.unadmitted_reports.clone_values();
        }

        // 1. Message-only update (no observation/retention change).
        reset_test_observation_persist_stats();
        {
            let mut inner = state.inner.lock().unwrap();
            let message_id = inner.next_message_id();
            let record = inner.session_mut(&session_id).unwrap();
            record.session.messages.push(Message::Text {
                id: message_id,
                timestamp: "12:00:00".into(),
                author: Author::Assistant,
                text: format!("ordinary streaming message for {label}"),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            });
            record.session.message_count = record.session.messages.len() as u32;
        }
        let (delta_msg, ids_msg) = run_delta_tick(&state, &mut cache, watermark).unwrap();
        assert_eq!(ids_msg, vec![session_id.clone()]);
        watermark = delta_msg.watermark;
        let msg_stats = test_observation_persist_stats();
        assert_eq!(
            msg_stats.history_body_clones, 0,
            "{label} message-only clones"
        );
        assert_eq!(msg_stats.history_encodes, 0, "{label} message-only encodes");
        assert_eq!(
            msg_stats.history_encoded_bytes, 0,
            "{label} message-only encoded bytes"
        );
        assert_eq!(
            msg_stats.history_sql_reads, 0,
            "{label} message-only SQL reads"
        );
        assert_eq!(
            msg_stats.history_sql_read_bytes, 0,
            "{label} message-only SQL read bytes"
        );
        assert_eq!(
            msg_stats.history_sql_upserts, 0,
            "{label} message-only SQL upserts"
        );
        assert_eq!(
            msg_stats.history_sql_deletes, 0,
            "{label} message-only SQL deletes"
        );
        assert_eq!(
            msg_stats.history_sql_written_bytes, 0,
            "{label} message-only SQL written bytes"
        );
        assert_eq!(
            msg_stats.history_full_snapshot_writes, 0,
            "{label} ordinary activity must never fall back to full-snapshot history writes"
        );

        // 2. Preview-only update (no observation/retention change).
        reset_test_observation_persist_stats();
        {
            let mut inner = state.inner.lock().unwrap();
            let record = inner.session_mut(&session_id).unwrap();
            record.session.preview = format!("updated preview for {label}");
        }
        let (delta_prev, ids_prev) = run_delta_tick(&state, &mut cache, watermark).unwrap();
        assert_eq!(ids_prev, vec![session_id.clone()]);
        let _ = delta_prev.watermark;
        let prev_stats = test_observation_persist_stats();
        assert_eq!(
            prev_stats.history_body_clones, 0,
            "{label} preview-only clones"
        );
        assert_eq!(
            prev_stats.history_encodes, 0,
            "{label} preview-only encodes"
        );
        assert_eq!(
            prev_stats.history_encoded_bytes, 0,
            "{label} preview-only encoded bytes"
        );
        assert_eq!(
            prev_stats.history_sql_reads, 0,
            "{label} preview-only SQL reads"
        );
        assert_eq!(
            prev_stats.history_sql_upserts, 0,
            "{label} preview-only SQL upserts"
        );
        assert_eq!(
            prev_stats.history_sql_deletes, 0,
            "{label} preview-only SQL deletes"
        );
        assert_eq!(
            prev_stats.history_sql_written_bytes, 0,
            "{label} preview-only SQL written bytes"
        );
        assert_eq!(prev_stats.history_full_snapshot_writes, 0);

        // 3. Reload preserves exact observation history, message, and preview.
        let reloaded = load_state(&state.persistence_path)
            .unwrap()
            .expect("reloaded state");
        let idx = reloaded.find_session_index(&session_id).unwrap();
        assert_eq!(
            reloaded.sessions[idx]
                .engram
                .unadmitted_closing_jobs
                .as_slice(),
            expected_jobs.as_slice(),
            "{label}: reloaded closing jobs match"
        );
        assert_eq!(
            reloaded.sessions[idx].engram.unadmitted_reports.as_slice(),
            expected_reports.as_slice(),
            "{label}: reloaded reports match"
        );
        assert_eq!(
            reloaded.sessions[idx].session.preview,
            format!("updated preview for {label}")
        );
        assert_eq!(reloaded.sessions[idx].session.messages.len(), 1);
    }
    assert!(
        legacy_overhead_by_size[1] > legacy_overhead_by_size[0] * 2,
        "legacy inline observation overhead must scale with history size ({legacy_overhead_by_size:?})"
    );
    assert!(
        migrated_row_bytes_by_size[1].abs_diff(migrated_row_bytes_by_size[0]) <= 32,
        "migrated sessions.value_json size must stay bounded independent of observation history size ({migrated_row_bytes_by_size:?})"
    );
}

#[test]
fn single_observation_update_writes_only_that_record_and_point_readback_proves_exact_record() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (session_id, mut watermark, _) = create_warm_migrated_session(&state, &mut cache, 4, 3);

    // 1. Update ONE closing job out of 4 + 3 records.
    reset_test_observation_persist_stats();
    let updated_job = {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let mut snapshot = None;
        let found =
            record
                .engram
                .unadmitted_closing_jobs
                .update_by_turn_ref("warm-job-0001", |job| {
                    job.attempts = 3;
                    job.last_error = Some("single-delta-retry-reason".into());
                    snapshot = Some(job.clone());
                    true
                });
        assert!(found);
        snapshot.unwrap()
    };
    let expected_job_bytes = serde_json::to_string(&updated_job).unwrap().len();
    let (delta1, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta1.watermark;
    let stats1 = test_observation_persist_stats();
    assert_eq!(stats1.history_body_clones, 1);
    assert_eq!(stats1.history_encodes, 1);
    assert_eq!(stats1.history_encoded_bytes, expected_job_bytes);
    assert_eq!(stats1.history_sql_upserts, 1);
    assert_eq!(stats1.history_sql_deletes, 0);
    assert_eq!(stats1.history_sql_written_bytes, expected_job_bytes);

    // 2. Update ONE report out of 4 + 3 records.
    reset_test_observation_persist_stats();
    let updated_report = {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let mut snapshot = None;
        let found =
            record
                .engram
                .unadmitted_reports
                .update_by_turn_ref("warm-report-0001", |report| {
                    report.version += 1;
                    report.attempts += 1;
                    snapshot = Some(report.clone());
                    true
                });
        assert!(found);
        snapshot.unwrap()
    };
    let expected_report_bytes = serde_json::to_string(&updated_report).unwrap().len();
    let (delta2, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta2.watermark;
    let stats2 = test_observation_persist_stats();
    assert_eq!(stats2.history_body_clones, 1);
    assert_eq!(stats2.history_encodes, 1);
    assert_eq!(stats2.history_encoded_bytes, expected_report_bytes);
    assert_eq!(stats2.history_sql_upserts, 1);
    assert_eq!(stats2.history_sql_deletes, 0);
    assert_eq!(stats2.history_sql_written_bytes, expected_report_bytes);

    // 3. Exact-record composite-PK point readback proves committed record before dispatch
    //    without reading unrelated history rows or `sessions.value_json`.
    reset_test_observation_persist_stats();
    let _ = take_runtime_observation_readback_bytes();
    assert!(
        runtime_observation_report_is_durable(
            &state.persistence_path,
            &session_id,
            &updated_report,
        )
        .unwrap()
    );
    let read_stats = test_observation_persist_stats();
    assert_eq!(read_stats.history_sql_reads, 1);
    assert_eq!(read_stats.history_sql_read_bytes, expected_report_bytes);
    assert_eq!(
        take_runtime_observation_readback_bytes(),
        expected_report_bytes
    );

    // Mutated uncommitted version is rejected by exact-record readback.
    assert!(
        !runtime_observation_report_is_durable(
            &state.persistence_path,
            &session_id,
            &updated_report.next_version(),
        )
        .unwrap()
    );

    reset_test_observation_persist_stats();
    assert!(
        runtime_observation_session_entry_is_durable(
            &state.persistence_path,
            &session_id,
            "engramUnadmittedClosingJobs",
            &serde_json::to_value(&updated_job).unwrap(),
        )
        .unwrap()
    );
    let job_read_stats = test_observation_persist_stats();
    assert_eq!(job_read_stats.history_sql_reads, 1);
    assert_eq!(job_read_stats.history_sql_read_bytes, expected_job_bytes);

    // 4. Remove one closing job and one report: surviving rows are NOT renumbered/rewritten,
    //    and removed records stay removed after restart.
    reset_test_observation_persist_stats();
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let removed_jobs = record
            .engram
            .unadmitted_closing_jobs
            .retain_tracked(|job| job.trace.host_turn_ref != "warm-job-0002");
        let removed_reports = record
            .engram
            .unadmitted_reports
            .retain_tracked(|report| report.host_turn_ref != "warm-report-0002");
        assert_eq!((removed_jobs, removed_reports), (1, 1));
    }
    let (delta3, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta3.watermark;
    let del_stats = test_observation_persist_stats();
    assert_eq!(del_stats.history_body_clones, 0);
    assert_eq!(del_stats.history_encodes, 0);
    assert_eq!(del_stats.history_sql_upserts, 0);
    assert_eq!(del_stats.history_sql_deletes, 2);
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        5
    );

    // 5. Settlement-order move (`move_to_tail`) touches only the moved entry and survives reload.
    reset_test_observation_persist_stats();
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let mut settled = record.engram.unadmitted_closing_jobs[0].clone();
        settled.terminal_failure = Some("settled-late".into());
        settled.last_error = Some("settled-late".into());
        record
            .engram
            .unadmitted_closing_jobs
            .move_to_tail(0, settled);
    }
    let (delta4, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    let _ = delta4.watermark;
    let move_stats = test_observation_persist_stats();
    assert_eq!(move_stats.history_body_clones, 1);
    assert_eq!(move_stats.history_encodes, 1);
    assert_eq!(move_stats.history_sql_upserts, 1);
    assert_eq!(move_stats.history_sql_deletes, 0);

    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let idx = reloaded.find_session_index(&session_id).unwrap();
    let reloaded_jobs = &reloaded.sessions[idx].engram.unadmitted_closing_jobs;
    let reloaded_reports = &reloaded.sessions[idx].engram.unadmitted_reports;
    assert_eq!(reloaded_jobs.len(), 3);
    assert_eq!(reloaded_reports.len(), 2);
    assert!(
        !reloaded_jobs
            .iter()
            .any(|job| job.trace.host_turn_ref == "warm-job-0002"),
        "removed closing job must stay removed after reload"
    );
    assert!(
        !reloaded_reports
            .iter()
            .any(|report| report.host_turn_ref == "warm-report-0002"),
        "removed report must stay removed after reload"
    );
    assert_eq!(
        reloaded_jobs.last().unwrap().trace.host_turn_ref,
        "warm-job-0000",
        "settlement-order move must survive reload at exact tail position"
    );
}

#[test]
fn single_snapshot_readback_survives_concurrent_legacy_to_migrated_commit() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Concurrent Migration Readback".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };
    let report = fixture_report(
        "legacy-interleave-turn",
        &session_id,
        EngramRuntimeObservationDelivery::Pending { last_error: None },
    );
    // Write a legacy row (no `engramObservationStorageVersion`, embedded report, 0 table rows).
    let (delta0, _) = run_delta_tick(&state, &mut cache, 0).unwrap();
    let _ = delta0;
    {
        let mut row_val: Value = serde_json::from_str(&read_session_value_json(
            &state.persistence_path,
            &session_id,
        ))
        .unwrap();
        row_val
            .as_object_mut()
            .unwrap()
            .remove("engramObservationStorageVersion");
        row_val["engramUnadmittedReports"] =
            Value::Array(vec![serde_json::to_value(&report).unwrap()]);
        let db = rusqlite::Connection::open(&*state.persistence_path).unwrap();
        db.execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&row_val).unwrap(), &session_id],
        )
        .unwrap();
    }
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        0
    );

    // Interleave a second connection committing the legacy -> migrated transition
    // RIGHT AFTER the readback's table PK miss and BEFORE its fallback read of `sessions`.
    let db_path = state.persistence_path.clone();
    let sid_for_hook = session_id.clone();
    let report_for_hook = report.clone();
    let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_ran_clone = Arc::clone(&hook_ran);
    TEST_OBSERVATION_READBACK_AFTER_TABLE_MISS.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut writer = rusqlite::Connection::open(db_path.as_path()).unwrap();
            let tx = writer.transaction().unwrap();
            let mut row_val: Value = serde_json::from_str(
                &tx.query_row(
                    "SELECT value_json FROM sessions WHERE id = ?1",
                    rusqlite::params![&sid_for_hook],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            )
            .unwrap();
            row_val["engramObservationStorageVersion"] = json!(ENGRAM_OBSERVATION_STORAGE_VERSION);
            row_val
                .as_object_mut()
                .unwrap()
                .remove("engramUnadmittedReports");
            tx.execute(
                "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
                rusqlite::params![serde_json::to_string(&row_val).unwrap(), &sid_for_hook],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO session_engram_observations(session_id, kind, turn_ref, seq, value_json)
                 VALUES(?1, 'report', ?2, 0, ?3)",
                rusqlite::params![
                    &sid_for_hook,
                    &report_for_hook.host_turn_ref,
                    serde_json::to_string(&report_for_hook).unwrap(),
                ],
            )
            .unwrap();
            tx.commit().unwrap();
            hook_ran_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
    });

    // Because both reads run inside ONE BEGIN DEFERRED transaction, the fallback
    // still sees the pre-migration legacy row and returns Ok(true), never a false miss.
    let durable =
        runtime_observation_report_is_durable(&state.persistence_path, &session_id, &report)
            .unwrap();
    assert!(hook_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        durable,
        "single-snapshot readback must never return false during a concurrent legacy->migrated commit"
    );
    // Subsequent readback now hits the migrated table row directly.
    assert!(
        runtime_observation_report_is_durable(&state.persistence_path, &session_id, &report,)
            .unwrap()
    );
}

#[test]
fn rollback_keeps_pending_delta_and_racing_mutation_stays_dirty() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (session_id, mut watermark, _) = create_warm_migrated_session(&state, &mut cache, 8, 4);

    // 1. SQLite rollback keeps the pending delta unacknowledged for retry.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(fixture_closing_job(
                "rollback-retry-job",
                Some("transient"),
                None,
            ));
    }
    {
        // Abort writes to `session_engram_observations` to force transaction rollback.
        let conn = cache.connection_for(&state.persistence_path).unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_obs_insert BEFORE INSERT ON session_engram_observations
             BEGIN SELECT RAISE(ABORT, 'injected observation write rollback'); END;",
        )
        .unwrap();
    }
    let failed = run_delta_tick(&state, &mut cache, watermark);
    assert!(failed.is_err(), "injected rollback must fail the tick");
    // Drop the failing trigger and retry from the unchanged watermark.
    {
        let conn = cache.connection_for(&state.persistence_path).unwrap();
        conn.execute_batch("DROP TRIGGER IF EXISTS fail_obs_insert;")
            .unwrap();
    }
    reset_test_observation_persist_stats();
    let (delta_retry, ids_retry) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    assert_eq!(ids_retry, vec![session_id.clone()]);
    watermark = delta_retry.watermark;
    let retry_stats = test_observation_persist_stats();
    assert_eq!(retry_stats.history_sql_upserts, 1);

    // 2. A newer mutation racing an in-flight commit stays dirty after the earlier ACK.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .update_by_turn_ref("rollback-retry-job", |job| {
                job.attempts = 2;
                true
            });
    }
    // Capture v1 delta.
    let delta_v1 = collect_persist_delta_from_shared_state(&state.inner, watermark);
    // Before v1 commits/ACKs, apply racing v2 mutation to another job and the same job.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .update_by_turn_ref("rollback-retry-job", |job| {
                job.attempts = 3;
                job.last_error = Some("racing-v2-error".into());
                true
            });
    }
    // Commit & ACK v1.
    let ids_v1 = persist_delta_via_cache(&mut cache, &state.persistence_path, &delta_v1).unwrap();
    acknowledge_persisted_observations(&state.inner, &delta_v1, &ids_v1);
    watermark = delta_v1.watermark;

    // v2 must STILL be dirty and write ONLY the 1 raced job on the next tick.
    reset_test_observation_persist_stats();
    let (delta_v2, ids_v2) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    assert_eq!(ids_v2, vec![session_id.clone()]);
    let _ = delta_v2.watermark;
    let v2_stats = test_observation_persist_stats();
    assert_eq!(v2_stats.history_body_clones, 1);
    assert_eq!(v2_stats.history_sql_upserts, 1);

    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let idx = reloaded.find_session_index(&session_id).unwrap();
    let saved = reloaded.sessions[idx]
        .engram
        .unadmitted_closing_jobs
        .iter()
        .find(|job| job.trace.host_turn_ref == "rollback-retry-job")
        .expect("raced job persisted");
    assert_eq!(saved.attempts, 3);
    assert_eq!(saved.last_error.as_deref(), Some("racing-v2-error"));
}

#[test]
fn whole_record_clone_and_restore_converges_after_commit_and_racing_commit() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (session_id, mut watermark, _) = create_warm_migrated_session(&state, &mut cache, 6, 2);

    // Snapshot a full SessionRecord clone at S1 (simulating whole-record restore sites).
    let restored_s1 = {
        let inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        inner.sessions[idx].clone()
    };

    // Case A: mutate to S2, commit + ACK, then restore S1 back into StateInner.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(fixture_closing_job("s2-only-job", Some("s2"), None));
    }
    let (delta_s2, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta_s2.watermark;
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        9
    );

    // Restore S1 clone and stamp.
    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        inner.sessions[idx] = restored_s1.clone();
        inner.stamp_session_at_index(idx);
    }
    let (delta_restore_a, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta_restore_a.watermark;
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        8
    );

    // Case B: capture S3, restore S1 BEFORE S3 commits/ACKs, then run next tick -> converges to S1.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(fixture_closing_job("s3-raced-job", Some("s3"), None));
    }
    let delta_s3 = collect_persist_delta_from_shared_state(&state.inner, watermark);
    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        inner.sessions[idx] = restored_s1;
        inner.stamp_session_at_index(idx);
    }
    let ids_s3 = persist_delta_via_cache(&mut cache, &state.persistence_path, &delta_s3).unwrap();
    acknowledge_persisted_observations(&state.inner, &delta_s3, &ids_s3);
    watermark = delta_s3.watermark;

    let (delta_restore_b, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    let _ = delta_restore_b.watermark;
    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let idx = reloaded.find_session_index(&session_id).unwrap();
    assert_eq!(
        reloaded.sessions[idx].engram.unadmitted_closing_jobs.len(),
        6
    );
    assert!(
        !reloaded.sessions[idx]
            .engram
            .unadmitted_closing_jobs
            .iter()
            .any(|job| job.trace.host_turn_ref == "s3-raced-job")
    );
}

#[test]
fn rejected_session_row_propagates_captured_closing_job_without_cloning_clean_history() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (session_id, mut watermark, _) = create_warm_migrated_session(&state, &mut cache, 8, 2);

    // 1. Dirty closing job + duplicate transcript identity triggers session rejection:
    //    `retain_unpersisted_session_changes` must record the captured closing job on
    //    `closing_focus_hold.refused_job` while `session_engram_observations` stays unchanged.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let new_job = fixture_closing_job("refused-closing-turn", Some("pending"), None);
        record.engram.unadmitted_closing_jobs.push(new_job);
        record.engram.closing_focus_hold = Some(EngramClosingFocusHold::of("refused-closing-turn"));
        // Duplicate transcript message id forces serialization rejection for this row.
        for _ in 0..2 {
            record.session.messages.push(Message::Text {
                id: "dup-msg-id".into(),
                timestamp: "12:00:00".into(),
                author: Author::Assistant,
                text: "duplicate".into(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            });
        }
        record.session.message_count = record.session.messages.len() as u32;
    }
    reset_test_observation_persist_stats();
    let (delta_rej, persisted_ids) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    assert!(
        !persisted_ids.contains(&session_id),
        "duplicate transcript id must reject the session row"
    );
    watermark = delta_rej.watermark;
    // Only the 1 dirty closing job was cloned (not the 8 clean jobs + 2 clean reports).
    assert_eq!(test_observation_persist_stats().history_body_clones, 1);
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        10
    );
    {
        let inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let refused = inner.sessions[idx]
            .engram
            .closing_focus_hold
            .as_ref()
            .and_then(|hold| hold.refused_job.as_ref())
            .expect("rejected row must propagate captured closing job to closing_focus_hold");
        assert_eq!(refused.trace.host_turn_ref, "refused-closing-turn");
    }

    // 2. Clean-history session rejected for a message collision clones ZERO observation bodies.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.session.messages.clear();
        record.session.message_count = 0;
        record.engram.closing_focus_hold = None;
    }
    let (delta_fix, ids_fix) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    assert_eq!(ids_fix, vec![session_id.clone()]);
    watermark = delta_fix.watermark;

    reset_test_observation_persist_stats();
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        for _ in 0..2 {
            record.session.messages.push(Message::Text {
                id: "dup-clean-history".into(),
                timestamp: "12:00:01".into(),
                author: Author::Assistant,
                text: "dup".into(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            });
        }
        record.session.message_count = record.session.messages.len() as u32;
    }
    let (_delta_clean_rej, ids_clean_rej) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    assert!(!ids_clean_rej.contains(&session_id));
    assert_eq!(
        test_observation_persist_stats().history_body_clones,
        0,
        "clean-history rejection must clone 0 observation bodies"
    );
}

enum HideOutcome {
    Committed,
    Unverified,
    RolledBack,
}

fn check_hidden_session_reappearance(outcome: HideOutcome) {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (id, mut watermark, _) = create_warm_migrated_session(&state, &mut cache, 0, 1);
    let mut expected = {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&id).unwrap();
        record.hidden = true;
        record.engram.unadmitted_reports.clone_values()
    };
    let hide = collect_persist_delta_from_shared_state(&state.inner, watermark);
    match outcome {
        HideOutcome::Committed => {
            let ids = persist_delta_via_cache(&mut cache, &state.persistence_path, &hide).unwrap();
            acknowledge_persisted_observations(&state.inner, &hide, &ids);
            watermark = hide.watermark;
        }
        HideOutcome::Unverified | HideOutcome::RolledBack => {
            if matches!(outcome, HideOutcome::RolledBack) {
                cache
                    .connection_for(&state.persistence_path)
                    .unwrap()
                    .execute_batch(
                        "CREATE TEMP TRIGGER fail_hide BEFORE DELETE ON sessions
                         BEGIN SELECT RAISE(ABORT, 'injected hide rollback'); END;",
                    )
                    .unwrap();
            } else {
                METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(true));
            }
            let result = persist_delta_via_cache(&mut cache, &state.persistence_path, &hide);
            METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(false));
            let error = result.unwrap_err();
            let fault = if matches!(outcome, HideOutcome::RolledBack) {
                "injected hide rollback"
            } else {
                "injected metadata post-commit integrity failure"
            };
            assert!(format!("{error:#}").contains(fault), "{error:#}");
            mark_persisted_observations_uncertain(&state.inner, &hide);
        }
    }
    let rolled_back = matches!(outcome, HideOutcome::RolledBack);
    assert_eq!(
        count_observation_rows(&state.persistence_path, &id),
        usize::from(rolled_back)
    );
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&id).unwrap();
        if rolled_back {
            // A failed hide may have left the old row on disk. Even an empty
            // history must supersede it when this same session reappears.
            record.engram.unadmitted_reports.clear();
            expected.clear();
        }
        record.hidden = false;
    }
    run_delta_tick(&state, &mut cache, watermark).unwrap();
    let reloaded = load_state(&state.persistence_path).unwrap().unwrap();
    let record = &reloaded.sessions[reloaded.find_session_index(&id).unwrap()];
    assert_eq!(
        record.engram.unadmitted_reports.as_slice(),
        expected.as_slice()
    );
}

#[test]
fn hidden_session_reappearance_restores_unchanged_report() {
    check_hidden_session_reappearance(HideOutcome::Committed);
}

#[test]
fn hidden_session_reappearance_after_unverified_commit_restores_unchanged_report() {
    check_hidden_session_reappearance(HideOutcome::Unverified);
}

#[test]
fn hidden_session_reappearance_after_rollback_does_not_revive_cleared_report() {
    check_hidden_session_reappearance(HideOutcome::RolledBack);
}

#[test]
fn recreated_session_incarnation_never_inherits_prior_ack_and_on_conflict_preserves_child_rows() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (session_id, mut watermark, _) = create_warm_migrated_session(&state, &mut cache, 4, 2);

    // 1. Pin that `INSERT INTO sessions ... ON CONFLICT(id) DO UPDATE` preserves child rows.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.session.name = "Updated Via On Conflict Do Update".into();
    }
    let (delta_upd, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta_upd.watermark;
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        6,
        "ON CONFLICT(id) DO UPDATE on sessions must never cascade-delete child observation rows"
    );

    // 2. Capture a delta for incarnation 1, remove & recreate the session with the SAME id
    //    (incarnation 2) carrying new history, then ACK incarnation 1's delta.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(fixture_closing_job("incarnation-1-job", Some("inc1"), None));
    }
    let stale_delta = collect_persist_delta_from_shared_state(&state.inner, watermark);
    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let mut replacement = inner.sessions[idx].clone();
        // Simulate a newly created session incarnation with the same id and different history.
        replacement.persist_incarnation = Arc::new(());
        replacement.engram.unadmitted_closing_jobs =
            vec![fixture_closing_job("incarnation-2-job", Some("inc2"), None)].into();
        replacement.engram.unadmitted_reports.clear();
        inner.sessions[idx] = replacement;
        inner.stamp_session_at_index(idx);
    }
    let stale_ids =
        persist_delta_via_cache(&mut cache, &state.persistence_path, &stale_delta).unwrap();
    acknowledge_persisted_observations(&state.inner, &stale_delta, &stale_ids);
    watermark = stale_delta.watermark;

    // Next tick must write incarnation 2's full state (not treat it as clean from inc 1's ACK).
    let (delta_inc2, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    let _ = delta_inc2.watermark;
    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let idx = reloaded.find_session_index(&session_id).unwrap();
    assert_eq!(
        reloaded.sessions[idx].engram.unadmitted_closing_jobs.len(),
        1
    );
    assert_eq!(
        reloaded.sessions[idx].engram.unadmitted_closing_jobs[0]
            .trace
            .host_turn_ref,
        "incarnation-2-job"
    );
    assert!(reloaded.sessions[idx].engram.unadmitted_reports.is_empty());
}

#[test]
fn legacy_migration_nonempty_and_empty_distinguish_state_and_preserve_invariants_across_reload() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let (legacy_nonempty_id, legacy_empty_id) = {
        let mut inner = state.inner.lock().unwrap();
        let a = inner
            .create_session(
                Agent::Codex,
                Some("Legacy Nonempty".into()),
                state.default_workdir.clone(),
                None,
                None,
            )
            .session
            .id;
        let b = inner
            .create_session(
                Agent::Claude,
                Some("Legacy Empty".into()),
                state.default_workdir.clone(),
                None,
                None,
            )
            .session
            .id;
        (a, b)
    };
    let (delta0, _) = run_delta_tick(&state, &mut cache, 0).unwrap();
    let _ = delta0;

    // Prepare legacy non-empty history covering retries, protected refs, distinct errors,
    // equal errors, and recorded (already-delivered) + pending reports.
    let retrying_job = fixture_closing_job("legacy-retry", Some("retry-net-error"), None);
    let distinct_err_job = fixture_closing_job(
        "legacy-distinct-err",
        Some("last-transient-error"),
        Some("distinct-terminal-error"),
    );
    let equal_err_job = fixture_closing_job(
        "legacy-equal-err",
        Some("identical-terminal-error"),
        Some("identical-terminal-error"),
    );
    let protected_job = fixture_closing_job(
        "legacy-protected-ref",
        Some("protected-err"),
        Some("protected-err"),
    );
    let recorded_report = fixture_report(
        "legacy-recorded-turn",
        &legacy_nonempty_id,
        EngramRuntimeObservationDelivery::Recorded {
            receipt: json!({"decision": "recorded", "observation": "obs-already-delivered"}),
        },
    );
    let pending_report = fixture_report(
        "legacy-pending-turn",
        &legacy_nonempty_id,
        EngramRuntimeObservationDelivery::Pending {
            last_error: Some("waiting-for-retry".into()),
        },
    );

    // Rewrite both sessions on disk as authentic legacy rows (no `engramObservationStorageVersion`).
    {
        let db = rusqlite::Connection::open(&*state.persistence_path).unwrap();
        let mut row_a: Value = serde_json::from_str(&read_session_value_json(
            &state.persistence_path,
            &legacy_nonempty_id,
        ))
        .unwrap();
        row_a
            .as_object_mut()
            .unwrap()
            .remove("engramObservationStorageVersion");
        row_a["engramUnadmittedClosingJobs"] = json!([
            &retrying_job,
            &distinct_err_job,
            &equal_err_job,
            &protected_job
        ]);
        row_a["engramUnadmittedReports"] = json!([&recorded_report, &pending_report]);
        db.execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&row_a).unwrap(), &legacy_nonempty_id],
        )
        .unwrap();

        let mut row_b: Value = serde_json::from_str(&read_session_value_json(
            &state.persistence_path,
            &legacy_empty_id,
        ))
        .unwrap();
        row_b
            .as_object_mut()
            .unwrap()
            .remove("engramObservationStorageVersion");
        db.execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&row_b).unwrap(), &legacy_empty_id],
        )
        .unwrap();
    }

    // Boot from the legacy rows: BOTH are distinguished as unmigrated (`migrated_to_table == false`).
    let loaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("loaded legacy state");
    assert!(
        !loaded.engram_observation_persist[&legacy_nonempty_id].migrated_to_table,
        "legacy non-empty row must be distinguished from migrated state"
    );
    assert!(
        !loaded.engram_observation_persist[&legacy_empty_id].migrated_to_table,
        "legacy empty row must be distinguished from migrated empty state"
    );

    // Install loaded state and trigger ONE normal write (preview edit) on each session.
    let watermark = {
        let mut inner = state.inner.lock().unwrap();
        *inner = loaded;
        let wm = inner.last_mutation_stamp;
        let idx_a = inner.find_session_index(&legacy_nonempty_id).unwrap();
        inner.sessions[idx_a].engram.runtime_closed_turn_ref = Some("legacy-protected-ref".into());
        inner
            .session_mut(&legacy_nonempty_id)
            .unwrap()
            .session
            .preview = "migrated A".into();
        inner.session_mut(&legacy_empty_id).unwrap().session.preview = "migrated B".into();
        wm
    };
    let mut cache2 = SqlitePersistConnectionCache::new();
    let (delta_mig, ids_mig) = run_delta_tick(&state, &mut cache2, watermark).unwrap();
    assert_eq!(ids_mig.len(), 2);

    // Both rows now carry `engramObservationStorageVersion: 1` and zero embedded arrays.
    for sid in [&legacy_nonempty_id, &legacy_empty_id] {
        let val: Value =
            serde_json::from_str(&read_session_value_json(&state.persistence_path, sid)).unwrap();
        assert_eq!(
            val["engramObservationStorageVersion"],
            json!(ENGRAM_OBSERVATION_STORAGE_VERSION)
        );
        assert!(val.get("engramUnadmittedClosingJobs").is_none());
        assert!(val.get("engramUnadmittedReports").is_none());
    }
    assert_eq!(
        count_observation_rows(&state.persistence_path, &legacy_nonempty_id),
        6
    );
    assert_eq!(
        count_observation_rows(&state.persistence_path, &legacy_empty_id),
        0
    );

    // Subsequent ordinary write on migrated empty session costs 0 observation writes.
    reset_test_observation_persist_stats();
    {
        let mut inner = state.inner.lock().unwrap();
        inner.session_mut(&legacy_empty_id).unwrap().session.preview = "still empty".into();
    }
    let _ = run_delta_tick(&state, &mut cache2, delta_mig.watermark).unwrap();
    let empty_stats = test_observation_persist_stats();
    assert_eq!(empty_stats.history_sql_upserts, 0);
    assert_eq!(empty_stats.history_sql_deletes, 0);

    // Reload and verify every invariant survived: retries, protected ref, distinct error text,
    // equal error restore, recorded (non-redelivered) status, and migrated_to_table == true.
    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded migrated state");
    assert!(reloaded.engram_observation_persist[&legacy_nonempty_id].migrated_to_table);
    assert!(reloaded.engram_observation_persist[&legacy_empty_id].migrated_to_table);
    let idx_a = reloaded.find_session_index(&legacy_nonempty_id).unwrap();
    let jobs_a = &reloaded.sessions[idx_a].engram.unadmitted_closing_jobs;
    let reports_a = &reloaded.sessions[idx_a].engram.unadmitted_reports;
    assert_eq!(
        jobs_a.as_slice(),
        &[
            retrying_job,
            distinct_err_job.clone(),
            equal_err_job.clone(),
            protected_job
        ]
    );
    assert_eq!(
        jobs_a[1].last_error.as_deref(),
        Some("last-transient-error")
    );
    assert_eq!(
        jobs_a[1].terminal_failure.as_deref(),
        Some("distinct-terminal-error")
    );
    assert_eq!(
        jobs_a[2].last_error.as_deref(),
        Some("identical-terminal-error")
    );
    assert_eq!(
        reports_a.as_slice(),
        &[recorded_report.clone(), pending_report]
    );
    assert!(
        reports_a[0].is_settled() && reports_a[0].is_discharged(),
        "already-delivered report must remain settled/discharged across migration & reload"
    );
    assert!(
        !reports_a[1].is_settled(),
        "pending report must remain retryable across migration & reload"
    );
    // Duplicate-turn suppression sees the migrated closing job / report by host_turn_ref.
    assert!(
        reports_a
            .iter()
            .any(|report| report.host_turn_ref == "legacy-recorded-turn")
    );

    // Split-brain quarantine check: a legacy row with rows in `session_engram_observations`
    // is quarantined cleanly at boot rather than crashing or silently merging.
    {
        let db = rusqlite::Connection::open(&*state.persistence_path).unwrap();
        let mut row_b: Value = serde_json::from_str(&read_session_value_json(
            &state.persistence_path,
            &legacy_empty_id,
        ))
        .unwrap();
        row_b
            .as_object_mut()
            .unwrap()
            .remove("engramObservationStorageVersion");
        db.execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&row_b).unwrap(), &legacy_empty_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_engram_observations(session_id, kind, turn_ref, seq, value_json)
             VALUES(?1, 'report', 'split-brain', 0, ?2)",
            rusqlite::params![
                &legacy_empty_id,
                serde_json::to_string(&recorded_report).unwrap()
            ],
        )
        .unwrap();
    }
    let after_split = load_state(&state.persistence_path)
        .unwrap()
        .expect("boot survives single quarantined row");
    assert!(
        after_split
            .find_session_index(&legacy_nonempty_id)
            .is_some()
    );
    assert!(after_split.find_session_index(&legacy_empty_id).is_none());
    assert!(
        after_split
            .quarantined_persisted_session_ids
            .contains(&legacy_empty_id)
    );
}

#[test]
fn boot_loads_all_session_observations_in_single_query_and_schema_upgrades_preserve_data() {
    // Part A: 4 empty migrated sessions + 2 warm migrated sessions boot in ONE observation query.
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let mut warm_ids = Vec::new();
    {
        let mut inner = state.inner.lock().unwrap();
        for i in 0..4 {
            inner.create_session(
                Agent::Codex,
                Some(format!("Empty {i}")),
                state.default_workdir.clone(),
                None,
                None,
            );
        }
        for w in 0..2 {
            let sid = inner
                .create_session(
                    Agent::Claude,
                    Some(format!("Warm {w}")),
                    state.default_workdir.clone(),
                    None,
                    None,
                )
                .session
                .id;
            let record = inner.session_mut(&sid).unwrap();
            for j in 0..3 {
                record
                    .engram
                    .unadmitted_closing_jobs
                    .push(fixture_closing_job(
                        &format!("boot-w{w}-job-{j:02}"),
                        Some("err"),
                        None,
                    ));
            }
            for j in 0..2 {
                record.engram.unadmitted_reports.push(fixture_report(
                    &format!("boot-w{w}-rep-{j:02}"),
                    &sid,
                    EngramRuntimeObservationDelivery::Pending { last_error: None },
                ));
            }
            warm_ids.push(sid);
        }
    }
    let _ = run_delta_tick(&state, &mut cache, 0).unwrap();

    reset_test_observation_persist_stats();
    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let boot_stats = test_observation_persist_stats();
    assert_eq!(
        boot_stats.history_boot_queries, 1,
        "boot must load session_engram_observations in a single streaming query (no per-session N+1)"
    );
    assert_eq!(reloaded.sessions.len(), 6);
    for (w, sid) in warm_ids.iter().enumerate() {
        let idx = reloaded.find_session_index(sid).unwrap();
        assert_eq!(
            reloaded.sessions[idx].engram.unadmitted_closing_jobs.len(),
            3
        );
        assert_eq!(reloaded.sessions[idx].engram.unadmitted_reports.len(), 2);
        assert_eq!(
            reloaded.sessions[idx].engram.unadmitted_closing_jobs[0]
                .trace
                .host_turn_ref,
            format!("boot-w{w}-job-00")
        );
    }

    // Part B: Immediate predecessor upgrades (ordinary and import-reconciliation) create the
    // table atomically, roll back cleanly on every fault cut, and reject unversioned presence.
    let make_predecessor = |activated: bool| -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_sqlite_state_schema(&conn).unwrap();
        conn.execute_batch("DROP TABLE session_engram_observations;")
            .unwrap();
        if activated {
            let journal = EngramImportReconciliationJournal::activated_empty();
            for ((field, key), (kind, encoded)) in
                engram_import_reconciliation_units(&journal).unwrap()
            {
                conn.execute(
                    "INSERT INTO state_metadata_units VALUES(?1,?2,?3,?4)",
                    rusqlite::params![field, key, kind, encoded],
                )
                .unwrap();
            }
        }
        let version = if activated {
            SQLITE_SESSION_OBSERVATIONS_IMPORT_PREDECESSOR
        } else {
            SQLITE_SESSION_OBSERVATIONS_PREDECESSOR
        };
        conn.execute(
            "UPDATE meta SET value=?1 WHERE key='schema_version'",
            [version],
        )
        .unwrap();
        conn
    };

    for activated in [false, true] {
        // 1. Clean upgrade preserves raw metadata & advances floor + generation.
        let conn = make_predecessor(activated);
        let before_units = read_metadata_units_unchecked(&conn).unwrap();
        let before_gen = metadata_unit_generation(&conn).unwrap();
        let old_floor = required_state_meta_value(&conn, "schema_version").unwrap();
        prepare_existing_sqlite_state_reader_floor(&conn, true).unwrap();
        assert_eq!(
            required_state_meta_value(&conn, "schema_version").unwrap(),
            if activated {
                SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
            } else {
                SQLITE_SCHEMA_VERSION
            }
        );
        assert_eq!(metadata_unit_generation(&conn).unwrap(), before_gen + 1);
        assert_eq!(read_metadata_units_unchecked(&conn).unwrap(), before_units);
        assert!(
            sqlite_state_user_table_names(&conn)
                .unwrap()
                .contains("session_engram_observations")
        );
        assert!(validate_sqlite_state_schema_for_version(&conn, &old_floor).is_err());
        // Idempotent reopen.
        prepare_existing_sqlite_state_reader_floor(&conn, true).unwrap();

        // 2. Every fault phase rolls back table, generation, and header atomically.
        for phase in ["validated", "table", "header", "readback"] {
            let conn = make_predecessor(activated);
            let before_gen = metadata_unit_generation(&conn).unwrap();
            TEST_SESSION_OBSERVATIONS_FLOOR_FAULT.with(|slot| slot.set(Some(phase)));
            let res = prepare_existing_sqlite_state_reader_floor(&conn, true);
            TEST_SESSION_OBSERVATIONS_FLOOR_FAULT.with(|slot| slot.set(None));
            assert!(res.is_err(), "fault phase {phase} must fail");
            assert_eq!(
                required_state_meta_value(&conn, "schema_version").unwrap(),
                old_floor
            );
            assert_eq!(metadata_unit_generation(&conn).unwrap(), before_gen);
            assert!(
                !sqlite_state_user_table_names(&conn)
                    .unwrap()
                    .contains("session_engram_observations"),
                "table creation must roll back at phase {phase}"
            );
            // Subsequent open without fault succeeds cleanly.
            prepare_existing_sqlite_state_reader_floor(&conn, true).unwrap();
        }

        // 3. Unversioned `session_engram_observations` table under predecessor floor is rejected.
        let conn_table = make_predecessor(activated);
        conn_table
            .execute_batch(crate::persist::SQLITE_SESSION_OBSERVATIONS_SCHEMA_SQL)
            .unwrap();
        assert!(prepare_existing_sqlite_state_reader_floor(&conn_table, true).is_err());

        // 4. Unversioned `engramObservationStorageVersion` marker in sessions row is rejected.
        let conn_marker = make_predecessor(activated);
        conn_marker
            .execute(
                "INSERT INTO sessions(id, value_json) VALUES('s-unversioned', ?1)",
                [r#"{"engramObservationStorageVersion":1,"session":{}}"#],
            )
            .unwrap();
        assert!(prepare_existing_sqlite_state_reader_floor(&conn_marker, true).is_err());
    }
}

#[test]
fn settling_older_retry_ahead_of_pending_suffix_writes_only_settled_job_and_preserves_order() {
    let mut state = crate::tests::test_app_state();
    let (persist_tx, persist_rx) = mpsc::channel();
    state.persist_tx = persist_tx;
    let mut cache = SqlitePersistConnectionCache::new();
    let mut job_a = fixture_closing_job("settle-a", Some("transient-a"), None);
    job_a.attempts = ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS - 1;
    let job_b = fixture_closing_job("settle-b", Some("terminal-b"), Some("terminal-b"));
    let mut job_c = fixture_closing_job("settle-c", Some("transient-c"), None);
    job_c.attempts = ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS - 1;

    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let sid = inner
            .create_session(
                Agent::Codex,
                Some("Settle Order Suffix".into()),
                state.default_workdir.clone(),
                None,
                None,
            )
            .session
            .id;
        let record = inner.session_mut(&sid).unwrap();
        record.engram.unadmitted_closing_jobs.push(job_a.clone());
        record.engram.unadmitted_closing_jobs.push(job_b.clone());
        record.engram.unadmitted_closing_jobs.push(job_c.clone());
        sid
    };
    let (delta0, _) = run_delta_tick(&state, &mut cache, 0).unwrap();
    let mut watermark = delta0.watermark;

    // Exercise the real production terminal-install path on retrying A with
    // [retrying A, terminal B, retrying C]. Only A may be cloned, encoded, and upserted.
    reset_test_observation_persist_stats();
    let err_a = EngramTransportError::local_state("retry budget exhausted for A");
    assert!(
        state
            .install_runtime_closing_result(&session_id, &job_a, Err(err_a))
            .expect("install terminal exhaustion for A")
    );
    assert!(
        persist_rx.try_recv().is_ok(),
        "production terminal install queues a background delta tick"
    );
    let expected_a_bytes = {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        let settled_a = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .find(|job| job.trace.host_turn_ref == "settle-a")
            .unwrap();
        serde_json::to_string(settled_a).unwrap().len()
    };

    let (delta1, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    watermark = delta1.watermark;
    let stats_a = test_observation_persist_stats();
    assert_eq!(stats_a.history_body_clones, 1, "only settled A is cloned");
    assert_eq!(stats_a.history_encodes, 1, "only settled A is encoded");
    assert_eq!(stats_a.history_encoded_bytes, expected_a_bytes);
    assert_eq!(stats_a.history_sql_upserts, 1, "only settled A is upserted");
    assert_eq!(stats_a.history_sql_deletes, 0);
    assert_eq!(stats_a.history_sql_written_bytes, expected_a_bytes);

    let reloaded1 = load_state(&state.persistence_path).unwrap().unwrap();
    let jobs1: Vec<&str> = reloaded1.sessions[reloaded1.find_session_index(&session_id).unwrap()]
        .engram
        .unadmitted_closing_jobs
        .iter()
        .map(|job| job.trace.host_turn_ref.as_str())
        .collect();
    assert_eq!(
        jobs1,
        vec!["settle-b", "settle-c", "settle-a"],
        "A moves to tail without rewriting C; terminal order is [B, A] and retrying order keeps C"
    );

    // When C later settles terminally, only C is written and final settlement order is [B, A, C].
    reset_test_observation_persist_stats();
    let err_c = EngramTransportError::local_state("retry budget exhausted for C");
    assert!(
        state
            .install_runtime_closing_result(&session_id, &job_c, Err(err_c))
            .expect("install terminal exhaustion for C")
    );
    assert!(persist_rx.try_recv().is_ok());
    let (delta2, _) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    let _ = delta2.watermark;
    let stats_c = test_observation_persist_stats();
    assert_eq!(stats_c.history_body_clones, 1);
    assert_eq!(stats_c.history_encodes, 1);
    assert_eq!(stats_c.history_sql_upserts, 1);
    assert_eq!(stats_c.history_sql_deletes, 0);

    let reloaded2 = load_state(&state.persistence_path).unwrap().unwrap();
    let jobs2: Vec<&str> = reloaded2.sessions[reloaded2.find_session_index(&session_id).unwrap()]
        .engram
        .unadmitted_closing_jobs
        .iter()
        .map(|job| job.trace.host_turn_ref.as_str())
        .collect();
    assert_eq!(
        jobs2,
        vec!["settle-b", "settle-a", "settle-c"],
        "terminal settlement order [B, A, C] survives reload with one upsert per settlement"
    );
}

#[test]
fn post_commit_integrity_failure_then_memory_removal_deletes_committed_row_on_next_tick() {
    let state = crate::tests::test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let sid = inner
            .create_session(
                Agent::Codex,
                Some("Post-Commit Integrity Failure".into()),
                state.default_workdir.clone(),
                None,
                None,
            )
            .session
            .id;
        let record = inner.session_mut(&sid).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(fixture_closing_job("keep-job", Some("keep"), None));
        sid
    };
    let (delta0, _) = run_delta_tick(&state, &mut cache, 0).unwrap();
    let watermark = delta0.watermark;
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        1
    );

    // Push K ("orphan-candidate"), then fail post-commit integrity verification
    // AFTER SQLite COMMIT has already persisted K on disk.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(fixture_closing_job(
                "orphan-candidate",
                Some("transient"),
                None,
            ));
    }
    let delta_err = collect_persist_delta_pass_from_shared_state(
        &state.inner,
        watermark,
        &BTreeSet::new(),
        || {},
    );
    METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(true));
    let failed = persist_delta_via_cache(&mut cache, &state.persistence_path, &delta_err);
    METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(false));
    assert!(
        failed.is_err(),
        "post-commit integrity verification fault must return Err"
    );
    // The row DID commit to SQLite before the post-commit check failed.
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        2
    );
    // Mirror the background persist worker's error path (no ACK; mark uncertain).
    mark_persisted_observations_uncertain(&state.inner, &delta_err);

    // Remove K in memory before the next tick (e.g. closing job completed).
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let removed = record
            .engram
            .unadmitted_closing_jobs
            .retain_tracked(|job| job.trace.host_turn_ref != "orphan-candidate");
        assert_eq!(removed, 1);
    }

    // Next successful tick must emit a keyed DELETE for K while leaving keep-job untouched.
    reset_test_observation_persist_stats();
    let (_delta_ok, persisted_ids) = run_delta_tick(&state, &mut cache, watermark).unwrap();
    assert_eq!(persisted_ids, vec![session_id.clone()]);
    let heal_stats = test_observation_persist_stats();
    assert_eq!(
        heal_stats.history_body_clones, 0,
        "keep-job is not recloned"
    );
    assert_eq!(heal_stats.history_encodes, 0, "keep-job is not re-encoded");
    assert_eq!(heal_stats.history_sql_upserts, 0);
    assert_eq!(
        heal_stats.history_sql_deletes, 1,
        "uncertain committed row must be deleted"
    );
    assert_eq!(
        count_observation_rows(&state.persistence_path, &session_id),
        1,
        "orphan row must be gone from SQLite"
    );

    let reloaded = load_state(&state.persistence_path).unwrap().unwrap();
    let reloaded_jobs = &reloaded.sessions[reloaded.find_session_index(&session_id).unwrap()]
        .engram
        .unadmitted_closing_jobs;
    let refs: Vec<&str> = reloaded_jobs
        .iter()
        .map(|job| job.trace.host_turn_ref.as_str())
        .collect();
    assert_eq!(
        refs,
        vec!["keep-job"],
        "crash/restart reload must not resurrect the removed row"
    );
}
