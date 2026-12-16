// Deterministic retention, single-copy error serialization, reload, and bounded
// durability readback tests for EngramRuntimeClosingJob on disposable SQLite
// fixtures. No live database access and no wall-clock timing assertions.
use super::*;

fn sample_closing_scope() -> EngramRuntimeClosingScope {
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

fn make_closing_job(
    turn_ref: &str,
    last_error: Option<&str>,
    terminal_failure: Option<&str>,
) -> EngramRuntimeClosingJob {
    let mut trace = EngramRuntimeObservedTurn::adopted(format!("notice-{turn_ref}"), 1);
    trace.host_turn_ref = turn_ref.to_owned();
    let mut job = EngramRuntimeClosingJob::new(trace, None, sample_closing_scope());
    job.attempts = if terminal_failure.is_some() { 1 } else { 0 };
    job.last_error = last_error.map(str::to_owned);
    job.terminal_failure = terminal_failure.map(str::to_owned);
    job
}

fn read_raw_session_row(path: &std::path::Path, session_id: &str) -> String {
    let db = open_sqlite_state_read_connection(path).expect("open disposable sqlite fixture");
    db.query_row(
        "SELECT value_json FROM sessions WHERE id = ?1",
        rusqlite::params![session_id],
        |row| row.get::<_, String>(0),
    )
    .expect("session row exists in disposable fixture")
}

#[test]
fn closing_job_wire_deduplicates_equal_errors_preserves_distinct_and_reads_legacy_rows() {
    let message = "not reported: scope changed; pinned [store] -> current [other]; ".repeat(12);

    // 1. Equal last_error and terminal_failure persist once without "last_error".
    let equal = make_closing_job("turn-equal", Some(&message), Some(&message));
    let equal_json = serde_json::to_string(&equal).unwrap();
    let equal_val: Value = serde_json::from_str(&equal_json).unwrap();
    assert!(
        equal_val.get("last_error").is_none(),
        "identical last_error must be omitted from wire JSON"
    );
    assert_eq!(equal_val["terminal_failure"], message);
    let roundtrip_equal: EngramRuntimeClosingJob = serde_json::from_str(&equal_json).unwrap();
    assert_eq!(roundtrip_equal, equal);
    assert_eq!(
        roundtrip_equal.last_error.as_deref(),
        Some(message.as_str())
    );
    assert_eq!(
        roundtrip_equal.terminal_failure.as_deref(),
        Some(message.as_str())
    );

    // 2. Legacy stored row with both equal fields deserializes identically and
    // shrinks when re-serialized.
    let mut legacy_val = equal_val.clone();
    legacy_val["last_error"] = Value::String(message.clone());
    let legacy_json = serde_json::to_string(&legacy_val).unwrap();
    assert!(
        equal_json.len() + message.len() < legacy_json.len(),
        "compact wire form must save at least one full copy of the error string"
    );
    let from_legacy: EngramRuntimeClosingJob = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(from_legacy, equal);
    assert_eq!(serde_json::to_string(&from_legacy).unwrap(), equal_json);

    // 3. Distinct last_error and terminal_failure persist both values intact.
    let distinct = make_closing_job(
        "turn-distinct",
        Some(
            "Runtime-started turn turn-distinct: no predecessor report: closing capture ended without a report.",
        ),
        Some("not reported: scope changed; pinned [a] -> current [b]"),
    );
    let distinct_json = serde_json::to_string(&distinct).unwrap();
    let distinct_val: Value = serde_json::from_str(&distinct_json).unwrap();
    assert_eq!(
        distinct_val["last_error"],
        distinct.last_error.as_deref().unwrap()
    );
    assert_eq!(
        distinct_val["terminal_failure"],
        distinct.terminal_failure.as_deref().unwrap()
    );
    let roundtrip_distinct: EngramRuntimeClosingJob = serde_json::from_str(&distinct_json).unwrap();
    assert_eq!(roundtrip_distinct, distinct);

    // 4. Explicit None last_error with Some terminal_failure stays None across round-trip.
    let explicit_null = make_closing_job("turn-null-last", None, Some("terminal-only"));
    let null_json = serde_json::to_string(&explicit_null).unwrap();
    let null_val: Value = serde_json::from_str(&null_json).unwrap();
    assert_eq!(null_val.get("last_error"), Some(&Value::Null));
    assert_eq!(null_val["terminal_failure"], "terminal-only");
    let roundtrip_null: EngramRuntimeClosingJob = serde_json::from_str(&null_json).unwrap();
    assert_eq!(roundtrip_null, explicit_null);

    // 5. Non-terminal jobs serialize identically to the existing contract.
    let retrying = make_closing_job("turn-retry", Some("transient error"), None);
    let retry_val = serde_json::to_value(&retrying).unwrap();
    assert_eq!(retry_val["last_error"], "transient error");
    assert!(retry_val.get("terminal_failure").is_none());
    let roundtrip_retry: EngramRuntimeClosingJob = serde_json::from_value(retry_val).unwrap();
    assert_eq!(roundtrip_retry, retrying);
}

#[test]
fn ordinary_same_session_write_compacts_oversized_terminal_history_and_bounds_row_bytes() {
    let state = crate::tests::test_app_state();
    let big_error =
        "not reported: scope changed; pinned [claim-old] -> current [claim-new]; ".repeat(16);
    let (target_id, untouched_id) = {
        let mut inner = state.inner.lock().unwrap();
        let target = inner.create_session(
            Agent::Codex,
            Some("Oversized Target".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        let untouched = inner.create_session(
            Agent::Codex,
            Some("Untouched Sibling".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        (target.session.id, untouched.session.id)
    };

    // Write initial state so both sessions exist in SQLite, then inject a legacy
    // oversized row directly into the disposable fixture's SQLite sessions table.
    {
        let inner = state.inner.lock().unwrap();
        state.persist_internal_locked(&inner).unwrap();
    }
    let legacy_jobs: Vec<Value> = (0..24)
        .map(|i| {
            let err = format!("{big_error} #{i}");
            let mut val = serde_json::to_value(make_closing_job(
                &format!("legacy-turn-{i:02}"),
                Some(&err),
                Some(&err),
            ))
            .unwrap();
            // Simulate pre-fix legacy duplicate error field on disk.
            val["last_error"] = Value::String(err);
            val
        })
        .collect();
    let legacy_row_bytes = {
        let mut row_val: Value =
            serde_json::from_str(&read_raw_session_row(&state.persistence_path, &target_id))
                .unwrap();
        row_val
            .as_object_mut()
            .unwrap()
            .remove("engramObservationStorageVersion");
        row_val["engramUnadmittedClosingJobs"] = Value::Array(legacy_jobs);
        let raw = serde_json::to_string(&row_val).unwrap();
        let db = rusqlite::Connection::open(&*state.persistence_path).unwrap();
        db.execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![&raw, &target_id],
        )
        .unwrap();
        raw.len()
    };

    // Reload from the disposable SQLite fixture (no whole-store compaction pass on load).
    let loaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("persisted state exists");
    let target_index = loaded.find_session_index(&target_id).unwrap();
    assert_eq!(
        loaded.sessions[target_index]
            .engram
            .unadmitted_closing_jobs
            .len(),
        24,
        "load preserves existing stored rows without a full-store rewrite pass"
    );

    // Put loaded state into our AppState and also seed 12 terminal jobs on the
    // untouched sibling in memory (without stamping it) to prove only the
    // mutated session is compacted on its ordinary write.
    let watermark = {
        let mut inner = state.inner.lock().unwrap();
        *inner = loaded;
        let sibling_index = inner.find_session_index(&untouched_id).unwrap();
        inner.sessions[sibling_index].engram.unadmitted_closing_jobs = (0..12)
            .map(|i| {
                let err = format!("sibling-err-{i}");
                make_closing_job(&format!("sibling-turn-{i:02}"), Some(&err), Some(&err))
            })
            .collect();
        let watermark = inner.last_mutation_stamp;
        // Perform an ordinary mutation on the target session (no new closing job settled).
        let target_record = inner.session_mut(&target_id).unwrap();
        target_record.session.name = "Oversized Target Mutated".into();
        watermark
    };

    let delta = collect_persist_delta_pass_from_shared_state(
        &state.inner,
        watermark,
        &BTreeSet::new(),
        || {},
    );
    assert_eq!(delta.changed_sessions.len(), 1);
    assert_eq!(delta.changed_sessions[0].session.id, target_id);
    assert_eq!(
        delta.changed_sessions[0]
            .observation_delta
            .as_ref()
            .expect("legacy session write migrates compacted history")
            .captured_closing_jobs()
            .len(),
        ENGRAM_TERMINAL_CLOSING_JOB_RETENTION
    );

    // Persist delta to the disposable SQLite database.
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, &state.persistence_path, &delta).unwrap();

    // Target session shrunk both in memory and on disk; sibling untouched.
    {
        let inner = state.inner.lock().unwrap();
        let target_jobs = &inner.sessions[inner.find_session_index(&target_id).unwrap()]
            .engram
            .unadmitted_closing_jobs;
        let kept_refs: Vec<&str> = target_jobs
            .iter()
            .map(|job| job.trace.host_turn_ref.as_str())
            .collect();
        assert_eq!(
            kept_refs,
            vec![
                "legacy-turn-16",
                "legacy-turn-17",
                "legacy-turn-18",
                "legacy-turn-19",
                "legacy-turn-20",
                "legacy-turn-21",
                "legacy-turn-22",
                "legacy-turn-23",
            ]
        );
        let sibling_jobs = &inner.sessions[inner.find_session_index(&untouched_id).unwrap()]
            .engram
            .unadmitted_closing_jobs;
        assert_eq!(
            sibling_jobs.len(),
            12,
            "unrelated untouched session must not be scanned or rewritten"
        );
    }

    let compacted_raw = read_raw_session_row(&state.persistence_path, &target_id);
    assert!(
        compacted_raw.len() * 3 < legacy_row_bytes,
        "compacted row ({} B) must drop well below legacy oversized row ({} B)",
        compacted_raw.len(),
        legacy_row_bytes
    );

    // Reload from SQLite: 8 newest terminal jobs survive with full equal error text
    // reconstructed, and no terminal job is scheduled for retry/resend on startup.
    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let reloaded_target = &reloaded.sessions[reloaded.find_session_index(&target_id).unwrap()];
    assert_eq!(
        reloaded_target.engram.unadmitted_closing_jobs.len(),
        ENGRAM_TERMINAL_CLOSING_JOB_RETENTION
    );
    for (offset, job) in reloaded_target
        .engram
        .unadmitted_closing_jobs
        .iter()
        .enumerate()
    {
        let index = 16 + offset;
        let expected_err = format!("{big_error} #{index}");
        assert_eq!(job.trace.host_turn_ref, format!("legacy-turn-{index:02}"));
        assert_eq!(job.terminal_failure.as_deref(), Some(expected_err.as_str()));
        assert_eq!(job.last_error.as_deref(), Some(expected_err.as_str()));
    }
    assert!(
        reloaded_target
            .engram
            .unadmitted_closing_jobs
            .iter()
            .all(|job| job.terminal_failure.is_some()),
        "terminal jobs are never re-queued for retry or resend after reload"
    );
    // Installing reloaded state and running startup resume starts no worker for
    // settled terminal closing jobs.
    {
        let mut inner = state.inner.lock().unwrap();
        *inner = reloaded;
    }
    state.resume_runtime_observation_reports();
    {
        let inner = state.inner.lock().unwrap();
        let reloaded_target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
        assert!(
            !reloaded_target.engram.unadmitted_worker_running,
            "startup resume must not launch a worker when only terminal closing jobs remain"
        );
    }
}

#[test]
fn retention_protects_pending_retrying_uncertain_and_all_referenced_closing_jobs() {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Protected Refs".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    let refused_job = make_closing_job("ref-focus-refused", Some("err"), Some("err"));
    let mut uncertain_job = make_closing_job("pending-uncertain", Some("transient"), None);
    uncertain_job.trace.source_attribution_uncertain = true;
    let retrying_job = make_closing_job("pending-retry", Some("temporary"), None);
    let active_ref_job = make_closing_job("ref-active-turn", Some("err"), Some("err"));
    let closed_ref_job = make_closing_job("ref-closed-turn", Some("err"), Some("err"));
    let focus_turn_job = make_closing_job("ref-focus-turn", Some("err"), Some("err"));
    let mut naming_pred_job = make_closing_job("ref-naming-pred", Some("err"), Some("err"));
    naming_pred_job.scope_mismatch = Some(RuntimeScopeMismatch::Claim);
    let naming_named_job = make_closing_job("ref-naming-named", Some("err"), Some("err"));
    let cont_wait_job = make_closing_job("ref-cont-wait", Some("err"), Some("err"));
    let report_ref_job = make_closing_job("ref-report-turn", Some("err"), Some("err"));

    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();

        // Older eligible jobs before protected jobs, plus newer eligible jobs after them.
        for i in 0..5 {
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("eligible-old-{i}"),
                Some("old"),
                Some("old"),
            ));
        }
        record.engram.unadmitted_closing_jobs.extend([
            retrying_job.clone(),
            uncertain_job.clone(),
            active_ref_job.clone(),
            closed_ref_job.clone(),
            focus_turn_job.clone(),
            refused_job.clone(),
            naming_pred_job.clone(),
            naming_named_job.clone(),
            cont_wait_job.clone(),
            report_ref_job.clone(),
        ]);
        for i in 0..9 {
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("eligible-new-{i}"),
                Some("new"),
                Some("new"),
            ));
        }

        // Wire every live reference onto EngramSessionState.
        let mut active_trace = EngramRuntimeObservedTurn::adopted("notice-active".into(), 2);
        active_trace.host_turn_ref = "ref-active-turn".into();
        record.engram.unadmitted_active_turn = Some(active_trace);
        record.engram.runtime_closed_turn_ref = Some("ref-closed-turn".into());
        record.engram.closing_focus_hold = Some(EngramClosingFocusHold {
            turn_ref: "ref-focus-turn".into(),
            publishing: false,
            focus_moved: false,
            refused_job: Some(refused_job.clone()),
        });
        record.engram.pending_naming_selection = Some(EngramPendingNamingSelection {
            store: sample_closing_scope().store,
            connection: sample_closing_scope().connection,
            previous: None,
            previous_root: None,
            binding: EngramControlWorkBinding {
                root_execution_id: "exec-1".into(),
                work_id: "w-1".into(),
                run_id: "r-1".into(),
                claim_id: "c-1".into(),
                claim_fence: 1,
                work_revision: 1,
            },
            root: EngramNamedRootState::None,
            named_in_generation: 1,
            named_turn_ref: Some("ref-naming-named".into()),
            predecessors: vec![EngramNamingPredecessor {
                turn_ref: "ref-naming-pred".into(),
                scope: None,
                adoptable: false,
                capture_durable: false,
                terminal_no_report: None,
            }],
            applied_in_generation: None,
        });
        record.engram.named_root_continuations.insert(
            "prompt-cont".into(),
            EngramNamedRootContinuation {
                store: sample_closing_scope().store,
                work_id: "w-1".into(),
                work_ref: "w-1".into(),
                claim_id: "c-1".into(),
                claim_fence: 1,
                generation: 1,
                root: "fixture-root".into(),
                origin_turn_ref: "ref-cont-wait".into(),
                wait_for_turn_ref: Some("ref-cont-wait".into()),
                kind: EngramNamedRootContinuationKind::OpenNamedRoot,
            },
        );
        record
            .engram
            .unadmitted_reports
            .push(EngramRuntimeObservationReport {
                host_turn_ref: "ref-report-turn".into(),
                adopted_at: unadmitted_observation_timestamp(),
                notice_message_id: "msg-ref".into(),
                generation: 1,
                version: 1,
                observing_session: session_id.clone(),
                connection: sample_closing_scope().connection,
                store: sample_closing_scope().store,
                call_timeout_ms: 5_000,
                attempts: 0,
                retry_at: unadmitted_observation_timestamp(),
                store_wait_notice_posted: false,
                envelopes: vec![EngramRuntimeObservationEnvelope {
                    request: json!({"idempotency_key": "termal-unadmitted:ref-report-turn"}),
                    delivery: EngramRuntimeObservationDelivery::Pending { last_error: None },
                }],
            });

        let evicted = engram_evict_terminal_closing_jobs(&mut record.engram);
        assert_eq!(evicted, 6, "5 old + 1 oldest new eligible jobs evicted");

        let refs: Vec<&str> = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .map(|job| job.trace.host_turn_ref.as_str())
            .collect();
        // Every protected job survives.
        for protected in [
            "pending-retry",
            "pending-uncertain",
            "ref-active-turn",
            "ref-closed-turn",
            "ref-focus-turn",
            "ref-focus-refused",
            "ref-naming-pred",
            "ref-naming-named",
            "ref-cont-wait",
            "ref-report-turn",
        ] {
            assert!(
                refs.contains(&protected),
                "protected job {protected} must never be evicted"
            );
        }
        // Only the 8 newest eligible terminal jobs survive (eligible-new-1..8).
        assert!(!refs.contains(&"eligible-old-0"));
        assert!(!refs.contains(&"eligible-new-0"));
        for i in 1..9 {
            let name = format!("eligible-new-{i}");
            assert!(refs.contains(&name.as_str()));
        }
        assert_eq!(refs.len(), 10 + ENGRAM_TERMINAL_CLOSING_JOB_RETENTION);

        // Duplicate-turn suppression still sees the active-turn terminal job.
        let index = inner.find_session_index(&session_id).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(|job| job.trace.host_turn_ref == "ref-active-turn")
        );
    }

    // Named-root selection predecessor status and diagnostic reason remain intact.
    let diag = runtime_predecessor_diagnostic(&state, &session_id, "ref-naming-pred", || Ok(None))
        .expect("predecessor diagnostic succeeds");
    let diag_json = serde_json::to_value(diag).unwrap();
    assert_eq!(diag_json["observation"], "terminal_no_report");
    assert_eq!(diag_json["scopeMismatch"]["category"], "claim");
}

#[test]
fn durability_readback_projects_observation_fields_without_reading_unrelated_markers_and_preserves_exact_row_before_send()
 {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Readback Bounded".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    let pending_job = make_closing_job("pending-durable-job", Some("retry later"), None);
    let pending_report = EngramRuntimeObservationReport {
        host_turn_ref: "pending-report-turn".into(),
        adopted_at: unadmitted_observation_timestamp(),
        notice_message_id: "msg-1".into(),
        generation: 1,
        version: 1,
        observing_session: session_id.clone(),
        connection: sample_closing_scope().connection,
        store: sample_closing_scope().store,
        call_timeout_ms: 5_000,
        attempts: 0,
        retry_at: unadmitted_observation_timestamp(),
        store_wait_notice_posted: false,
        envelopes: vec![EngramRuntimeObservationEnvelope {
            request: json!({"idempotency_key": "termal-unadmitted:pending-report-turn"}),
            delivery: EngramRuntimeObservationDelivery::Pending { last_error: None },
        }],
    };

    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        for i in 0..20 {
            let err = format!("settled-terminal-error-{i}");
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("terminal-{i:02}"),
                Some(&err),
                Some(&err),
            ));
        }
        record
            .engram
            .unadmitted_closing_jobs
            .push(pending_job.clone());
        record
            .engram
            .unadmitted_reports
            .push(pending_report.clone());
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }

    let raw_row_small = read_raw_session_row(&state.persistence_path, &session_id).len();

    // Verify SQLite uses the primary-key index for durability projection queries.
    {
        let db = open_sqlite_state_read_connection(&state.persistence_path).unwrap();
        let plan: String = db
            .query_row(
                "EXPLAIN QUERY PLAN \
                 SELECT value_json -> '$.engramUnadmittedReports' FROM sessions WHERE id = ?1",
                rusqlite::params![&session_id],
                |row| row.get::<_, String>(3),
            )
            .unwrap();
        assert!(
            plan.contains("SEARCH sessions USING INDEX"),
            "durability readback must use the keyed sessions primary index, got plan: {plan}"
        );
    }

    // 1. Baseline readback byte counts before unrelated session.markers grow.
    let _ = take_runtime_observation_readback_bytes();
    let row = runtime_observation_session_row(&state.persistence_path, &session_id)
        .unwrap()
        .expect("session row exists");
    let row_bytes_small = take_runtime_observation_readback_bytes();
    assert!(row_bytes_small > 0);
    assert!(
        raw_row_small < row_bytes_small,
        "sessions.value_json ({raw_row_small} B) must not embed normalized observation history ({row_bytes_small} B)"
    );
    assert_eq!(
        row["engramUnadmittedClosingJobs"].as_array().unwrap().len(),
        ENGRAM_TERMINAL_CLOSING_JOB_RETENTION + 1
    );
    assert!(
        row.get("session").is_none() && row.get("promptDeliveries").is_none(),
        "unrelated session fields must not be materialized into the readback Value"
    );

    let exact_job = serde_json::to_value(&pending_job).unwrap();
    let _ = take_runtime_observation_readback_bytes();
    assert!(
        runtime_observation_session_entry_is_durable(
            &state.persistence_path,
            &session_id,
            "engramUnadmittedClosingJobs",
            &exact_job,
        )
        .unwrap()
    );
    let job_bytes_small = take_runtime_observation_readback_bytes();
    assert!(job_bytes_small > 0 && job_bytes_small < row_bytes_small);

    let _ = take_runtime_observation_readback_bytes();
    assert!(
        runtime_observation_report_is_durable(
            &state.persistence_path,
            &session_id,
            &pending_report,
        )
        .unwrap()
    );
    let report_bytes_small = take_runtime_observation_readback_bytes();
    assert!(report_bytes_small > 0 && report_bytes_small < row_bytes_small);
    assert!(
        job_bytes_small + report_bytes_small < row_bytes_small,
        "composite-PK point lookups ({} + {} B) must read only their target records, not all rows ({} B)",
        job_bytes_small,
        report_bytes_small,
        row_bytes_small
    );

    // 2. Append conversation markers (which remain inside sessions.value_json)
    // and prove readback bytes transferred/parsed into Rust stay constant.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let marker_body = "unrelated-conversation-marker-history-body-".repeat(12);
        for i in 0..8 {
            record.session.markers.push(ConversationMarker {
                id: format!("marker-{i:02}"),
                session_id: session_id.clone(),
                kind: ConversationMarkerKind::Checkpoint,
                name: format!("Checkpoint {i}"),
                body: Some(format!("{marker_body}-{i}")),
                color: "#3b82f6".into(),
                message_id: format!("msg-{i}"),
                message_index_hint: i,
                end_message_id: None,
                end_message_index_hint: None,
                created_at: "2026-12-14T12:00:00Z".into(),
                updated_at: "2026-12-14T12:00:00Z".into(),
                created_by: ConversationMarkerAuthor::Agent,
            });
        }
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }

    let raw_row_with_markers = read_raw_session_row(&state.persistence_path, &session_id).len();
    assert!(
        raw_row_with_markers > raw_row_small + 4_000,
        "session.markers must actually grow sessions.value_json on disk ({} -> {} B)",
        raw_row_small,
        raw_row_with_markers
    );

    let _ = take_runtime_observation_readback_bytes();
    let row_after = runtime_observation_session_row(&state.persistence_path, &session_id)
        .unwrap()
        .expect("session row exists");
    let row_bytes_large = take_runtime_observation_readback_bytes();
    assert_eq!(row_after, row);
    assert_eq!(
        row_bytes_large, row_bytes_small,
        "runtime_observation_session_row readback bytes must stay constant as session.markers grows"
    );

    let _ = take_runtime_observation_readback_bytes();
    assert!(
        runtime_observation_session_entry_is_durable(
            &state.persistence_path,
            &session_id,
            "engramUnadmittedClosingJobs",
            &exact_job,
        )
        .unwrap()
    );
    let job_bytes_large = take_runtime_observation_readback_bytes();
    assert_eq!(
        job_bytes_large, job_bytes_small,
        "closing-job durability readback bytes must stay constant as session.markers grows"
    );

    let _ = take_runtime_observation_readback_bytes();
    assert!(
        runtime_observation_report_is_durable(
            &state.persistence_path,
            &session_id,
            &pending_report,
        )
        .unwrap()
    );
    let report_bytes_large = take_runtime_observation_readback_bytes();
    assert_eq!(
        report_bytes_large, report_bytes_small,
        "report durability readback bytes must stay constant as session.markers grows"
    );
    assert!(
        report_bytes_large * 10 < raw_row_with_markers,
        "report readback ({} B) must remain a small fraction of full row ({} B)",
        report_bytes_large,
        raw_row_with_markers
    );

    // 3. Exact-row-before-send checks reject any unpersisted mutation.
    let mut unpersisted_job = pending_job.clone();
    unpersisted_job.attempts += 1;
    assert!(
        !runtime_observation_session_entry_is_durable(
            &state.persistence_path,
            &session_id,
            "engramUnadmittedClosingJobs",
            &serde_json::to_value(&unpersisted_job).unwrap(),
        )
        .unwrap(),
        "exact-row-before-send fence must reject an unpersisted closing job mutation"
    );
    assert!(
        !runtime_observation_report_is_durable(
            &state.persistence_path,
            &session_id,
            &pending_report.next_version(),
        )
        .unwrap(),
        "exact-row-before-send fence must reject an unpersisted report version"
    );

    // Pending job and pending immutable report (including idempotency_key)
    // survive compaction and reload intact.
    let reloaded = load_state(&state.persistence_path)
        .unwrap()
        .expect("reloaded state");
    let reloaded_record = &reloaded.sessions[reloaded.find_session_index(&session_id).unwrap()];
    assert!(
        reloaded_record
            .engram
            .unadmitted_closing_jobs
            .contains(&pending_job),
        "pending closing job must remain replayable across compaction and reload"
    );
    assert_eq!(
        reloaded_record.engram.unadmitted_reports,
        vec![pending_report.clone()],
        "pending immutable report and idempotency_key must remain intact across compaction and reload"
    );

    // 4. Malformed JSON in `session_engram_observations.value_json` is reported as an error.
    let db = rusqlite::Connection::open(&*state.persistence_path).unwrap();
    db.execute(
        "UPDATE session_engram_observations SET value_json = '{bad json' WHERE session_id = ?1 AND kind = 'closing_job' AND turn_ref = ?2",
        rusqlite::params![&session_id, &pending_job.trace.host_turn_ref],
    )
    .unwrap();
    let invalid = runtime_observation_session_entry_is_durable(
        &state.persistence_path,
        &session_id,
        "engramUnadmittedClosingJobs",
        &exact_job,
    );
    assert!(invalid.is_err());
}

#[test]
fn install_runtime_closing_result_compacts_excess_terminal_jobs_and_keeps_pending_siblings() {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Install Compaction".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    let pending_sibling = make_closing_job("pending-sibling", None, None);
    let settling_job = make_closing_job("settling-9th", None, None);

    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        for i in 0..ENGRAM_TERMINAL_CLOSING_JOB_RETENTION {
            let err = format!("prior-terminal-{i}");
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("prior-terminal-{i:02}"),
                Some(&err),
                Some(&err),
            ));
        }
        record
            .engram
            .unadmitted_closing_jobs
            .push(pending_sibling.clone());
        record
            .engram
            .unadmitted_closing_jobs
            .push(settling_job.clone());
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }

    let mut err = EngramTransportError::protocol("scope changed during closing");
    err.code = Some("runtime_observation_scope_changed".into());
    let installed = state
        .install_runtime_closing_result(&session_id, &settling_job, Err(err))
        .expect("install terminal closing result");
    assert!(installed);

    let inner = state.inner.lock().unwrap();
    let jobs = &inner.sessions[inner.find_session_index(&session_id).unwrap()]
        .engram
        .unadmitted_closing_jobs;
    let refs: Vec<&str> = jobs
        .iter()
        .map(|job| job.trace.host_turn_ref.as_str())
        .collect();
    assert!(
        !refs.contains(&"prior-terminal-00"),
        "oldest eligible terminal job evicted"
    );
    assert!(refs.contains(&"prior-terminal-01"));
    assert!(
        refs.contains(&"pending-sibling"),
        "pending sibling preserved"
    );
    assert!(
        refs.contains(&"settling-9th"),
        "newly settled terminal job retained"
    );
    assert_eq!(refs.len(), ENGRAM_TERMINAL_CLOSING_JOB_RETENTION + 1);

    // Persisted JSON in `session_engram_observations` omits duplicate last_error on the newly settled terminal job.
    let db = open_sqlite_state_read_connection(&state.persistence_path).unwrap();
    let saved_jobs: Vec<Value> = {
        let mut stmt = db
            .prepare(
                "SELECT value_json FROM session_engram_observations
                 WHERE session_id = ?1 AND kind = 'closing_job' ORDER BY seq ASC",
            )
            .unwrap();
        stmt.query_map(rusqlite::params![&session_id], |row| {
            let encoded: String = row.get(0)?;
            Ok(serde_json::from_str::<Value>(&encoded).unwrap())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    assert_eq!(saved_jobs.len(), ENGRAM_TERMINAL_CLOSING_JOB_RETENTION + 1);
    let saved_settled = saved_jobs
        .iter()
        .find(|entry| entry["trace"]["host_turn_ref"] == "settling-9th")
        .expect("settled job saved");
    assert!(saved_settled.get("last_error").is_none());
    assert_eq!(
        saved_settled["terminal_failure"],
        "scope changed during closing"
    );
}

#[test]
fn older_inserted_job_settling_terminally_after_younger_siblings_is_retained_at_tail() {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Settlement Order Retention".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    // Place an older retrying job at index 0 ahead of 8 younger already-terminal jobs.
    let mut older_retrying = make_closing_job("older-exhausting-job", Some("transient"), None);
    older_retrying.attempts = ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS - 1;

    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(older_retrying.clone());
        for i in 0..ENGRAM_TERMINAL_CLOSING_JOB_RETENTION {
            let err = format!("younger-terminal-{i}");
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("younger-terminal-{i:02}"),
                Some(&err),
                Some(&err),
            ));
        }
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }

    // Retry exhaustion settles the older job terminally and emits its local-retention notice.
    let err = EngramTransportError::local_state("retry budget exhausted on final attempt");
    let installed = state
        .install_runtime_closing_result(&session_id, &older_retrying, Err(err))
        .expect("install terminal exhaustion");
    assert!(installed);

    let inner = state.inner.lock().unwrap();
    let jobs = &inner.sessions[inner.find_session_index(&session_id).unwrap()]
        .engram
        .unadmitted_closing_jobs;
    let refs: Vec<&str> = jobs
        .iter()
        .map(|job| job.trace.host_turn_ref.as_str())
        .collect();
    assert_eq!(refs.len(), ENGRAM_TERMINAL_CLOSING_JOB_RETENTION);
    assert!(
        !refs.contains(&"younger-terminal-00"),
        "oldest-settled prior terminal job must be evicted first"
    );
    assert_eq!(
        refs.last().copied(),
        Some("older-exhausting-job"),
        "newly settled terminal job must move to tail and stay retained"
    );
}

#[test]
fn older_inserted_job_settling_via_focus_changed_after_younger_siblings_is_retained_at_tail() {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("FocusChanged Settlement Order".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    let older_focus_job = make_closing_job("older-focus-changed-job", Some("transient"), None);
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record
            .engram
            .unadmitted_closing_jobs
            .push(older_focus_job.clone());
        for i in 0..ENGRAM_TERMINAL_CLOSING_JOB_RETENTION {
            let err = format!("younger-focus-terminal-{i}");
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("younger-focus-terminal-{i:02}"),
                Some(&err),
                Some(&err),
            ));
        }
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }

    let outcome = EngramRuntimeClosingOutcome::FocusChanged {
        binding: EngramControlWorkBinding {
            root_execution_id: "exec-new".into(),
            work_id: "w-new".into(),
            run_id: "r-new".into(),
            work_revision: 2,
            claim_id: "c-new".into(),
            claim_fence: 2,
        },
        mismatch: RuntimeScopeMismatch::Work,
        refreshed: false,
        left_held: false,
    };
    let installed = state
        .install_runtime_closing_result(&session_id, &older_focus_job, Ok(outcome))
        .expect("install FocusChanged terminal settlement");
    assert!(installed);

    let inner = state.inner.lock().unwrap();
    let jobs = &inner.sessions[inner.find_session_index(&session_id).unwrap()]
        .engram
        .unadmitted_closing_jobs;
    let refs: Vec<&str> = jobs
        .iter()
        .map(|job| job.trace.host_turn_ref.as_str())
        .collect();
    assert_eq!(refs.len(), ENGRAM_TERMINAL_CLOSING_JOB_RETENTION);
    assert!(
        !refs.contains(&"younger-focus-terminal-00"),
        "oldest-settled prior terminal job must be evicted first"
    );
    assert_eq!(
        refs.last().copied(),
        Some("older-focus-changed-job"),
        "newly settled FocusChanged job must relocate to tail and stay retained"
    );
}

#[test]
fn retention_skips_report_scans_when_bounded_and_scans_reports_once_when_compacting() {
    let mut state = EngramSessionState::default();
    for i in 0..ENGRAM_TERMINAL_CLOSING_JOB_RETENTION {
        let err = format!("bounded-terminal-{i}");
        state.unadmitted_closing_jobs.push(make_closing_job(
            &format!("bounded-terminal-{i:02}"),
            Some(&err),
            Some(&err),
        ));
    }
    for i in 0..25 {
        state
            .unadmitted_reports
            .push(EngramRuntimeObservationReport {
                host_turn_ref: format!("retained-report-{i:02}"),
                adopted_at: unadmitted_observation_timestamp(),
                notice_message_id: format!("msg-{i}"),
                generation: 1,
                version: 1,
                observing_session: "session-scan-check".into(),
                connection: sample_closing_scope().connection,
                store: sample_closing_scope().store,
                call_timeout_ms: 5_000,
                attempts: 0,
                retry_at: unadmitted_observation_timestamp(),
                store_wait_notice_posted: false,
                envelopes: vec![EngramRuntimeObservationEnvelope {
                    request: json!({"idempotency_key": format!("k-{i}")}),
                    delivery: EngramRuntimeObservationDelivery::LocalFailure {
                        code: "runtime_observation_retry_exhausted".into(),
                        message: "retained".into(),
                    },
                }],
            });
    }

    // Within retention limit (<= 8 terminal jobs): zero scans of retained reports.
    let _ = take_retention_report_scan_count();
    assert!(!engram_plan_terminal_closing_job_eviction(&state).has_evictions());
    assert_eq!(engram_evict_terminal_closing_jobs(&mut state), 0);
    let _ = engram_retained_closing_jobs(&state);
    assert_eq!(
        take_retention_report_scan_count(),
        0,
        "ordinary writes within retention bound must never scan retained reports"
    );

    // Above retention limit (12 terminal jobs, 25 retained reports): builds
    // protected-reference set once (25 report scans, not 12 * 25 = 300).
    for i in 0..4 {
        let err = format!("excess-terminal-{i}");
        state.unadmitted_closing_jobs.push(make_closing_job(
            &format!("excess-terminal-{i:02}"),
            Some(&err),
            Some(&err),
        ));
    }
    let _ = take_retention_report_scan_count();
    let evicted = engram_evict_terminal_closing_jobs(&mut state);
    assert_eq!(evicted, 4);
    assert_eq!(
        take_retention_report_scan_count(),
        25,
        "compaction must scan retained reports once regardless of terminal job count"
    );
}

#[test]
fn ordinary_persist_delta_snapshot_scans_retained_reports_at_most_once_at_nine_job_boundary() {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Nine Job Boundary".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    let make_reports = || {
        (0..25)
            .map(|i| EngramRuntimeObservationReport {
                host_turn_ref: format!("retained-boundary-report-{i:02}"),
                adopted_at: unadmitted_observation_timestamp(),
                notice_message_id: format!("msg-{i}"),
                generation: 1,
                version: 1,
                observing_session: session_id.clone(),
                connection: sample_closing_scope().connection,
                store: sample_closing_scope().store,
                call_timeout_ms: 5_000,
                attempts: 0,
                retry_at: unadmitted_observation_timestamp(),
                store_wait_notice_posted: false,
                envelopes: vec![EngramRuntimeObservationEnvelope {
                    request: json!({"idempotency_key": format!("boundary-k-{i}")}),
                    delivery: EngramRuntimeObservationDelivery::LocalFailure {
                        code: "runtime_observation_retry_exhausted".into(),
                        message: "retained".into(),
                    },
                }],
            })
            .collect::<Vec<_>>()
    };

    // Case 1: 9 terminal jobs with 1 protected by runtime_closed_turn_ref (0 evictions) ->
    // exactly 1 scan of retained reports (25 visits), NOT repeated in from_record.
    let watermark1 = {
        let mut inner = state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        let record = inner.session_mut(&session_id).unwrap();
        record.engram.unadmitted_reports = make_reports().into();
        record.engram.runtime_closed_turn_ref = Some("protected-closed-turn".into());
        record.engram.unadmitted_closing_jobs.push(make_closing_job(
            "protected-closed-turn",
            Some("err"),
            Some("err"),
        ));
        for i in 0..ENGRAM_TERMINAL_CLOSING_JOB_RETENTION {
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("eligible-case1-{i:02}"),
                Some("err"),
                Some("err"),
            ));
        }
        watermark
    };
    let _ = take_retention_report_scan_count();
    let delta1 = collect_persist_delta_pass_from_shared_state(
        &state.inner,
        watermark1,
        &BTreeSet::new(),
        || {},
    );
    assert_eq!(delta1.changed_sessions.len(), 1);
    assert_eq!(
        delta1.changed_sessions[0]
            .observation_delta
            .as_ref()
            .unwrap()
            .captured_closing_jobs()
            .len(),
        ENGRAM_TERMINAL_CLOSING_JOB_RETENTION + 1
    );
    assert_eq!(
        take_retention_report_scan_count(),
        25,
        "9 terminal jobs (1 protected) must scan retained reports exactly once per snapshot"
    );

    // Case 2: 10 terminal jobs with 1 protected (9 eligible -> evicts 1, leaves 9 total) ->
    // still exactly 1 scan of retained reports (25 visits), NOT probe + evict + from_record.
    let watermark2 = {
        let mut inner = state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        let record = inner.session_mut(&session_id).unwrap();
        record.engram.unadmitted_closing_jobs.push(make_closing_job(
            "eligible-case2-extra",
            Some("err"),
            Some("err"),
        ));
        watermark
    };
    let _ = take_retention_report_scan_count();
    let delta2 = collect_persist_delta_pass_from_shared_state(
        &state.inner,
        watermark2,
        &BTreeSet::new(),
        || {},
    );
    assert_eq!(delta2.changed_sessions.len(), 1);
    assert_eq!(
        delta2.changed_sessions[0]
            .observation_delta
            .as_ref()
            .unwrap()
            .captured_closing_jobs()
            .len(),
        ENGRAM_TERMINAL_CLOSING_JOB_RETENTION + 1
    );
    assert_eq!(
        take_retention_report_scan_count(),
        25,
        "evicting snapshot with protected job must scan retained reports exactly once"
    );

    // Case 3: 9 unreferenced eligible terminal jobs (evicts 1 -> leaves 8 total) ->
    // exactly 1 scan (25 visits), and the next ordinary write scans 0 reports.
    let watermark3 = {
        let mut inner = state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        let record = inner.session_mut(&session_id).unwrap();
        record.engram.runtime_closed_turn_ref = None;
        watermark
    };
    let _ = take_retention_report_scan_count();
    let delta3 = collect_persist_delta_pass_from_shared_state(
        &state.inner,
        watermark3,
        &BTreeSet::new(),
        || {},
    );
    assert_eq!(
        delta3.changed_sessions[0]
            .observation_delta
            .as_ref()
            .unwrap()
            .captured_closing_jobs()
            .len(),
        ENGRAM_TERMINAL_CLOSING_JOB_RETENTION
    );
    assert_eq!(
        take_retention_report_scan_count(),
        25,
        "9 eligible terminal jobs must scan retained reports once during eviction snapshot"
    );

    let watermark4 = {
        let mut inner = state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        let record = inner.session_mut(&session_id).unwrap();
        record.session.name = "Bounded Follow-up".into();
        watermark
    };
    let _ = take_retention_report_scan_count();
    let _delta4 = collect_persist_delta_pass_from_shared_state(
        &state.inner,
        watermark4,
        &BTreeSet::new(),
        || {},
    );
    assert_eq!(
        take_retention_report_scan_count(),
        0,
        "follow-up snapshot once <= 8 terminal jobs remain must scan 0 reports"
    );
}

#[tokio::test]
async fn predecessor_report_diagnostic_endpoint_transfers_only_reports_when_closing_jobs_grow() {
    let state = crate::tests::test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Predecessor Report Projection".into()),
            state.default_workdir.clone(),
            None,
            None,
        );
        created.session.id
    };

    let turn_ref = format!("runtime-turn-{}", uuid::Uuid::new_v4());
    let pending_report = EngramRuntimeObservationReport {
        host_turn_ref: turn_ref.clone(),
        adopted_at: unadmitted_observation_timestamp(),
        notice_message_id: "msg-diag".into(),
        generation: 1,
        version: 1,
        observing_session: session_id.clone(),
        connection: sample_closing_scope().connection,
        store: sample_closing_scope().store,
        call_timeout_ms: 5_000,
        attempts: 0,
        retry_at: unadmitted_observation_timestamp(),
        store_wait_notice_posted: false,
        envelopes: vec![EngramRuntimeObservationEnvelope {
            request: json!({"idempotency_key": format!("termal-unadmitted:{turn_ref}")}),
            delivery: EngramRuntimeObservationDelivery::Pending { last_error: None },
        }],
    };

    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.engram.unadmitted_reports.push(pending_report);
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }

    let _ = take_runtime_observation_readback_bytes();
    let diag_before = runtime_predecessor_diagnostic_from_store(&state, &session_id, &turn_ref)
        .expect("predecessor diagnostic succeeds");
    let bytes_before = take_runtime_observation_readback_bytes();
    let diag_before_json = serde_json::to_value(diag_before).unwrap();
    assert_eq!(diag_before_json["observation"], "report");
    assert_eq!(diag_before_json["reportReadback"], "confirmed");
    assert!(bytes_before > 0);

    // Add 6 large terminal closing jobs to the sibling closing-jobs array and persist.
    let raw_before = read_raw_session_row(&state.persistence_path, &session_id).len();
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        let big_err = "sibling-closing-job-diagnostic-payload-".repeat(16);
        for i in 0..6 {
            let err = format!("{big_err}-{i}");
            record.engram.unadmitted_closing_jobs.push(make_closing_job(
                &format!("sibling-closing-{i}"),
                Some(&err),
                Some(&err),
            ));
        }
        state
            .persist_session_internal_locked(&inner, &session_id)
            .unwrap();
    }
    let raw_after = read_raw_session_row(&state.persistence_path, &session_id).len();
    assert_eq!(
        raw_after, raw_before,
        "sibling closing jobs live in `session_engram_observations`, keeping sessions.value_json constant ({raw_before} -> {raw_after} B)"
    );
    let sibling_obs_bytes: i64 = {
        let db = open_sqlite_state_read_connection(&state.persistence_path).unwrap();
        db.query_row(
            "SELECT COALESCE(SUM(length(value_json)), 0) FROM session_engram_observations
             WHERE session_id = ?1 AND kind = 'closing_job'",
            rusqlite::params![&session_id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert!(
        sibling_obs_bytes > 6_000,
        "sibling closing jobs must be persisted in `session_engram_observations` ({sibling_obs_bytes} B)"
    );

    let _ = take_runtime_observation_readback_bytes();
    let diag_after = runtime_predecessor_diagnostic_from_store(&state, &session_id, &turn_ref)
        .expect("predecessor diagnostic succeeds after sibling growth");
    let bytes_after = take_runtime_observation_readback_bytes();
    assert_eq!(serde_json::to_value(diag_after).unwrap(), diag_before_json);
    assert_eq!(
        bytes_after, bytes_before,
        "report-only predecessor diagnostic readback bytes must stay constant when sibling closing jobs grow"
    );

    // Also exercise the async Axum handler directly against the same persisted row.
    let Json(endpoint_diag) = get_runtime_observation_predecessor(
        axum::extract::State(state.clone()),
        axum::extract::Path((session_id, turn_ref)),
    )
    .await
    .expect("endpoint succeeds");
    assert_eq!(
        serde_json::to_value(endpoint_diag).unwrap(),
        diag_before_json
    );
}
