//! Shared `DelegationSummaryCache` and `state_diff_delegations` invariants
//! (V1-V5 and D4): operation-count proofs without timing assertions.

use super::*;

struct DelegationProjectObserver;

impl DelegationProjectObserver {
    fn install(count: Arc<AtomicUsize>) -> Self {
        TEST_BEFORE_DELEGATION_STATE_SUMMARY_PROJECT.with(|hook| {
            assert!(hook.borrow().is_none());
            *hook.borrow_mut() = Some(Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }));
        });
        Self
    }
}

impl Drop for DelegationProjectObserver {
    fn drop(&mut self) {
        TEST_BEFORE_DELEGATION_STATE_SUMMARY_PROJECT.with(|hook| {
            hook.borrow_mut().take();
        });
    }
}

struct DelegationCompareObserver;

impl DelegationCompareObserver {
    fn install(count: Arc<AtomicUsize>) -> Self {
        TEST_BEFORE_DELEGATION_STATE_SUMMARY_COMPARE.with(|hook| {
            assert!(hook.borrow().is_none());
            *hook.borrow_mut() = Some(Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }));
        });
        Self
    }
}

impl Drop for DelegationCompareObserver {
    fn drop(&mut self) {
        TEST_BEFORE_DELEGATION_STATE_SUMMARY_COMPARE.with(|hook| {
            hook.borrow_mut().take();
        });
    }
}

fn sample_acceptance_evaluation(label: &str) -> Box<DelegationAcceptanceEvaluation> {
    serde_json::from_value(json!({
        "workRef": format!("item-{label}"),
        "mode": "independent_session",
        "acceptanceBasis": 1,
        "evidenceBasis": 1,
        "criteriaCount": 1,
        "attemptKey": format!("attempt-{label}"),
    }))
    .expect("sample acceptance evaluation should deserialize")
}

fn sample_delegation_record(
    id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    mode: DelegationMode,
    with_acceptance_target: bool,
) -> DelegationRecord {
    let acceptance_evaluation = with_acceptance_target.then(|| sample_acceptance_evaluation(id));
    DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        child_session_id: child_session_id.to_owned(),
        mode,
        status: DelegationStatus::Running,
        title: format!("Delegation {id}"),
        prompt: "Inspect changes".to_owned(),
        cwd: "C:/worktree".to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: "2026-12-15T00:00:00Z".to_owned(),
        started_at: Some("2026-12-15T00:00:01Z".to_owned()),
        completed_at: None,
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: usize::from(mode == DelegationMode::Reviewer) as u32,
        acceptance_evaluation,
        attempt: DelegationAttemptState::default(),
    }
}

#[test]
fn delegation_record_inline_size_stays_below_one_kib() {
    // Previously 3,168 bytes per resident slot on 64-bit hosts, even without payloads.
    let bytes = std::mem::size_of::<DelegationRecord>();
    eprintln!("DelegationRecord inline bytes: {bytes}");
    assert!(
        bytes < 1024,
        "delegation record occupies {bytes} inline bytes"
    );
}

#[test]
fn delegation_payloads_round_trip_through_sqlite_and_status_json() {
    let root = TestTempRoot::create("delegation-payloads");
    let path = root.path().join("termal.sqlite");
    let mut inner = StateInner::new();
    let mut expected = Vec::new();
    for (id, mode, payloads) in [
        ("empty", DelegationMode::Explorer, json!({})),
        (
            "review",
            DelegationMode::Reviewer,
            json!({
                "submittedReviewResult": {
                    "delegationId": "review", "childSessionId": "child-review",
                    "status": "completed", "summary": "Reviewed", "filesInspected": ["lib.rs"]
                }
            }),
        ),
        (
            "judge",
            DelegationMode::Evaluator,
            json!({
                "status": "completed",
                "result": {
                    "delegationId": "judge", "childSessionId": "child-judge",
                    "status": "completed", "summary": "Evaluated", "notes": ["Recorded"]
                },
                "acceptanceEvaluation": {
                    "workRef": "item", "mode": "independent_session", "acceptanceBasis": 1,
                    "evidenceBasis": 2, "criteriaCount": 1, "attemptKey": "judge"
                }
            }),
        ),
    ] {
        let record = sample_delegation_record(id, "parent", &format!("child-{id}"), mode, false);
        let mut value = serde_json::to_value(record).unwrap();
        for field in ["result", "submittedReviewResult", "acceptanceEvaluation"] {
            assert!(value.get(field).is_none());
        }
        value
            .as_object_mut()
            .unwrap()
            .extend(payloads.as_object().unwrap().clone());
        inner
            .delegations
            .push(serde_json::from_value(value.clone()).unwrap());
        expected.push(value);
    }
    persist_state(&path, &inner).unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    // Read the inventory before boot recovery settles running children.
    let (loaded, quarantined, _) =
        crate::persist::load_delegation_records_with_fingerprint(&connection, &path, || false)
            .unwrap();
    assert!(quarantined.is_empty());
    assert_eq!(loaded.as_slice(), inner.delegations.as_slice());
    for (record, mut value) in loaded.into_iter().zip(expected) {
        let stored: String = connection
            .query_row(
                "SELECT value_json FROM delegations WHERE id = ?1",
                [&record.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), value);
        value["reviewResultRequired"] = json!(record.mode == DelegationMode::Reviewer);
        let wire = serde_json::to_value(DelegationStatusResponse {
            revision: 1,
            delegation: record.clone(),
            turn: None,
            server_instance_id: "server".to_owned(),
        })
        .unwrap();
        assert_eq!(wire["delegation"], value);
        let decoded: DelegationStatusResponse = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.delegation, record);
    }
}

fn seed_delegations(state: &AppState, parent_session_id: &str, count: usize) {
    let mut inner = state.inner.lock().unwrap();
    for index in 0..count {
        let id = format!("del-{index:04}");
        let child = format!("child-{index:04}");
        let mode = if index % 2 == 0 {
            DelegationMode::Reviewer
        } else {
            DelegationMode::Evaluator
        };
        inner.delegations.push(sample_delegation_record(
            &id,
            parent_session_id,
            &child,
            mode,
            false,
        ));
        let slot = inner.delegations.len() - 1;
        inner.mark_delegation_mutated(slot);
    }
}

fn receive_single_event(
    receiver: &mut broadcast::Receiver<SseStreamEvent>,
) -> (&'static str, Value) {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(match event {
            SseStreamEvent::State(payload) => ("state", serde_json::from_str(&payload).unwrap()),
            SseStreamEvent::LegacyState(payload) => {
                ("legacyState", serde_json::from_str(&payload).unwrap())
            }
            SseStreamEvent::StateDiff(payload) => {
                ("stateDiff", serde_json::from_str(&payload).unwrap())
            }
            SseStreamEvent::Delta(payload) => ("delta", serde_json::from_str(&payload).unwrap()),
            SseStreamEvent::Lagged => ("lagged", Value::Null),
        });
    }
    assert_eq!(events.len(), 1, "expected one event, got {events:?}");
    events.into_iter().next().unwrap()
}

fn from_scratch_delegation_summaries(state: &AppState) -> Vec<DelegationStateSummary> {
    let inner = state.inner.lock().unwrap();
    inner
        .delegations
        .iter()
        .map(delegation_state_summary_from_record)
        .collect()
}

#[test]
fn v1_unchanged_delegations_do_zero_projections_and_zero_comparisons() {
    let population = 2usize;
    let (state, session_id, mailbox) = cached_state();
    seed_delegations(&state, &session_id, population);
    let mut receiver = state.subscribe_stream_events();
    let mut producer = StateDiffProducer::default();
    mailbox.take_pending_for_test();

    // Warm base cut.
    metadata_commit(&state);
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, _) = receive_single_event(&mut receiver);
    assert_eq!(kind, "state");
    let base_rows = Arc::clone(&producer.base.as_ref().unwrap().delegations);

    let projections = Arc::new(AtomicUsize::new(0));
    let comparisons = Arc::new(AtomicUsize::new(0));
    let _project_guard = DelegationProjectObserver::install(Arc::clone(&projections));
    let _compare_guard = DelegationCompareObserver::install(Arc::clone(&comparisons));

    // Unrelated session mutation triggers a broadcast cut and HTTP snapshot reads.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.session_mut(&session_id).unwrap().session.preview = "unrelated update".to_owned();
        let from_inner = state.snapshot_from_inner(&inner);
        assert_eq!(from_inner.delegations.len(), population);
        state.commit_locked(&mut inner).unwrap();
    }
    let summary = state.summary_snapshot();
    assert_eq!(summary.delegations.len(), population);

    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert_eq!(
        diff["delegations"],
        json!({ "changed": [], "removed": [] }),
        "unchanged delegations must emit an empty diff"
    );
    assert!(
        Arc::ptr_eq(&base_rows, &producer.base.as_ref().unwrap().delegations),
        "unchanged container must reuse the exact outer Arc slice"
    );
    assert_eq!(
        projections.load(Ordering::SeqCst),
        0,
        "unchanged container must perform zero delegation projections"
    );
    assert_eq!(
        comparisons.load(Ordering::SeqCst),
        0,
        "unchanged container must perform zero delegation value comparisons"
    );

    // Distinct outer Arc slices carrying the same element Arcs in the same
    // positions must also skip value comparisons and produce an empty diff.
    let cut_same_ptrs = {
        let mut cut = current_cut(&state);
        let cloned_vec: Vec<Arc<DelegationStateSummary>> =
            cut.delegations.iter().cloned().collect();
        cut.delegations = Arc::from(cloned_vec);
        cut.header.revision += 1;
        cut
    };
    assert!(!Arc::ptr_eq(
        &producer.base.as_ref().unwrap().delegations,
        &cut_same_ptrs.delegations
    ));
    let empty_touched = StateDiffTouchedKeys::default();
    let payload = state_diff_payload(
        producer.base.as_ref().unwrap(),
        &cut_same_ptrs,
        &empty_touched,
    );
    assert!(payload.delegations.changed.is_empty());
    assert!(payload.delegations.removed.is_empty());
    assert_eq!(
        comparisons.load(Ordering::SeqCst),
        0,
        "positional Arc::ptr_eq fast path must do zero value comparisons"
    );
}

#[test]
fn v2_single_delegation_mutation_projects_and_compares_only_mutated_row() {
    let population = 3usize;
    let (state, session_id, mailbox) = cached_state();
    seed_delegations(&state, &session_id, population);
    let mut receiver = state.subscribe_stream_events();
    let mut producer = StateDiffProducer::default();
    mailbox.take_pending_for_test();

    metadata_commit(&state);
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, _) = receive_single_event(&mut receiver);
    assert_eq!(kind, "state");
    let base_rows = Arc::clone(&producer.base.as_ref().unwrap().delegations);

    // Index 1 is an Evaluator; attaching acceptance_evaluation flips
    // `acceptance_evaluation_allowed` from false to true.
    let target_index = 1usize;
    let target_id = format!("del-{target_index:04}");

    let projections = Arc::new(AtomicUsize::new(0));
    let comparisons = Arc::new(AtomicUsize::new(0));
    let _project_guard = DelegationProjectObserver::install(Arc::clone(&projections));
    let _compare_guard = DelegationCompareObserver::install(Arc::clone(&comparisons));

    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations[target_index].acceptance_evaluation =
            Some(sample_acceptance_evaluation("target"));
        inner.mark_delegation_mutated(target_index);
        state.commit_locked(&mut inner).unwrap();
    }
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert_eq!(
        diff["delegations"]["changed"].as_array().unwrap().len(),
        1,
        "only the changed delegation should be emitted"
    );
    assert_eq!(diff["delegations"]["changed"][0]["id"], target_id);
    assert_eq!(
        diff["delegations"]["changed"][0]["acceptanceEvaluationAllowed"],
        true
    );
    assert!(
        diff["delegations"]["removed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        projections.load(Ordering::SeqCst),
        1,
        "exactly one delegation should be re-projected"
    );
    assert!(
        comparisons.load(Ordering::SeqCst) <= 1,
        "at most one value comparison should run"
    );
    let next_rows = Arc::clone(&producer.base.as_ref().unwrap().delegations);
    for index in 0..population {
        if index == target_index {
            assert!(!Arc::ptr_eq(&base_rows[index], &next_rows[index]));
        } else {
            assert!(
                Arc::ptr_eq(&base_rows[index], &next_rows[index]),
                "unchanged row {index} must keep its exact Arc"
            );
        }
    }

    // Non-summary mutation (status/completed_at only): re-projects only
    // that 1 row, runs 1 value comparison, and emits an empty diff.
    projections.store(0, Ordering::SeqCst);
    comparisons.store(0, Ordering::SeqCst);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations[target_index].status = DelegationStatus::Completed;
        inner.delegations[target_index].completed_at = Some("2026-12-15T00:05:00Z".to_owned());
        inner.mark_delegation_mutated(target_index);
        state.commit_locked(&mut inner).unwrap();
    }
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert_eq!(diff["delegations"], json!({ "changed": [], "removed": [] }));
    assert_eq!(projections.load(Ordering::SeqCst), 1);
    assert!(comparisons.load(Ordering::SeqCst) <= 1);
}

#[test]
fn v3_add_remove_reorder_and_replace_match_from_scratch_snapshots_and_diffs() {
    let (state, session_id, mailbox) = cached_state();
    seed_delegations(&state, &session_id, 4);
    let mut receiver = state.subscribe_stream_events();
    let mut producer = StateDiffProducer::default();
    mailbox.take_pending_for_test();

    metadata_commit(&state);
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    assert_eq!(receive_single_event(&mut receiver).0, "state");

    let projections = Arc::new(AtomicUsize::new(0));
    let comparisons = Arc::new(AtomicUsize::new(0));
    let _project_guard = DelegationProjectObserver::install(Arc::clone(&projections));
    let _compare_guard = DelegationCompareObserver::install(Arc::clone(&comparisons));

    // Add one delegation.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations.push(sample_delegation_record(
            "del-0004",
            &session_id,
            "child-0004",
            DelegationMode::Explorer,
            false,
        ));
        let slot = inner.delegations.len() - 1;
        inner.mark_delegation_mutated(slot);
        state.commit_locked(&mut inner).unwrap();
    }
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert_eq!(diff["delegations"]["changed"].as_array().unwrap().len(), 1);
    assert_eq!(diff["delegations"]["changed"][0]["id"], "del-0004");
    assert!(
        diff["delegations"]["removed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(projections.swap(0, Ordering::SeqCst), 1);
    assert_eq!(comparisons.swap(0, Ordering::SeqCst), 0);
    assert_eq!(
        state.summary_snapshot().delegations,
        from_scratch_delegation_summaries(&state)
    );
    projections.store(0, Ordering::SeqCst);

    // Remove del-0001.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.remove_delegation_at(1);
        state.commit_locked(&mut inner).unwrap();
    }
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert!(
        diff["delegations"]["changed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(diff["delegations"]["removed"], json!(["del-0001"]));
    assert_eq!(projections.swap(0, Ordering::SeqCst), 0);
    assert_eq!(comparisons.swap(0, Ordering::SeqCst), 0);
    assert_eq!(
        state.summary_snapshot().delegations,
        from_scratch_delegation_summaries(&state)
    );
    projections.store(0, Ordering::SeqCst);

    // Reorder remaining delegations [del-0000, del-0002, del-0003, del-0004] -> swap(0, 2).
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations.swap(0, 2);
        state.commit_locked(&mut inner).unwrap();
    }
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert_eq!(diff["delegations"], json!({ "changed": [], "removed": [] }));
    assert_eq!(projections.swap(0, Ordering::SeqCst), 0);
    assert_eq!(comparisons.swap(0, Ordering::SeqCst), 0);
    assert_eq!(
        state.summary_snapshot().delegations,
        from_scratch_delegation_summaries(&state)
    );
    projections.store(0, Ordering::SeqCst);

    // Whole-container replacement with a reused ID carrying different metadata.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations = vec![sample_delegation_record(
            "del-0000",
            &session_id,
            "child-replaced",
            DelegationMode::Evaluator,
            true,
        )]
        .into();
        state.commit_locked(&mut inner).unwrap();
    }
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, diff) = receive_single_event(&mut receiver);
    assert_eq!(kind, "stateDiff");
    assert_eq!(diff["delegations"]["changed"].as_array().unwrap().len(), 1);
    assert_eq!(diff["delegations"]["changed"][0]["id"], "del-0000");
    assert_eq!(
        diff["delegations"]["changed"][0]["childSessionId"],
        "child-replaced"
    );
    assert_eq!(
        diff["delegations"]["changed"][0]["acceptanceEvaluationAllowed"],
        true
    );
    let mut removed: Vec<String> = diff["delegations"]["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    removed.sort();
    assert_eq!(removed, vec!["del-0002", "del-0003", "del-0004"]);
    assert_eq!(
        state.summary_snapshot().delegations,
        from_scratch_delegation_summaries(&state)
    );
}

#[test]
fn v4_public_delegation_mutators_update_cached_projection() {
    let (state, parent_session_id, _mailbox) = cached_state();
    let child_session_id = test_session_id(&state, Agent::Codex);
    assert!(state.summary_snapshot().delegations.is_empty());

    // Push + mark_delegation_mutated (same path as delegation creation).
    {
        let mut inner = state.inner.lock().unwrap();
        let record = sample_delegation_record(
            "del-public",
            &parent_session_id,
            &child_session_id,
            DelegationMode::Evaluator,
            false,
        );
        inner.delegations.push(record);
        let index = inner.delegations.len() - 1;
        inner.mark_delegation_mutated(index);
    }
    let snap = state.summary_snapshot();
    assert_eq!(snap.delegations.len(), 1);
    assert!(!snap.delegations[0].acceptance_evaluation_allowed);

    // Attach acceptance_evaluation + mark_delegation_mutated (same path as
    // evaluation reuse / target binding).
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_delegation_index("del-public").unwrap();
        inner.delegations[index].acceptance_evaluation =
            Some(sample_acceptance_evaluation("public"));
        inner.mark_delegation_mutated(index);
    }
    let snap = state.summary_snapshot();
    assert!(snap.delegations[0].acceptance_evaluation_allowed);

    // Terminal cancellation + rearm mutators keep the cached projection synced.
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_delegation_index("del-public").unwrap();
        let _ = mark_delegation_canceled_locked(&mut inner, index, Some("stop".to_owned()));
        let _ = rearm_terminal_delegation_for_followup_locked(&mut inner, index);
    }
    assert_eq!(
        state.summary_snapshot().delegations,
        from_scratch_delegation_summaries(&state)
    );

    // Removal via remove_delegation_at clears the cached projection.
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_delegation_index("del-public").unwrap();
        inner.remove_delegation_at(index);
    }
    assert!(state.summary_snapshot().delegations.is_empty());
}

#[test]
fn v5_serialized_snapshot_and_state_diff_bytes_match_from_scratch_build() {
    let (state, session_id, mailbox) = cached_state();
    // Verify empty-delegation snapshot matches from-scratch byte-for-byte.
    let cached_empty_json = serde_json::to_string(&state.summary_snapshot()).unwrap();
    let scratch_empty_json = {
        let inner = state.inner.lock().unwrap();
        let mut scratch = state.snapshot_from_inner(&inner);
        scratch.delegations = inner
            .delegations
            .iter()
            .map(delegation_state_summary_from_record)
            .collect();
        serde_json::to_string(&scratch).unwrap()
    };
    assert_eq!(cached_empty_json, scratch_empty_json);
    assert!(!cached_empty_json.contains("\"delegations\""));

    seed_delegations(&state, &session_id, 4);
    let mut receiver = state.subscribe_stream_events();
    let mut producer = StateDiffProducer::default();
    mailbox.take_pending_for_test();

    // Base cut.
    metadata_commit(&state);
    let mut pending = mailbox.take_pending_for_test();
    producer.forward(pending.pop().unwrap(), &state.state_broadcast_senders);
    let (kind, _) = receive_single_event(&mut receiver);
    assert_eq!(kind, "state");
    let base_cut = producer.base.as_ref().unwrap();
    let scratch_base = EmittedStateCut {
        revision: base_cut.revision,
        server_instance_id: base_cut.server_instance_id.clone(),
        sessions: base_cut.sessions.clone(),
        delegations: Arc::from(
            from_scratch_delegation_summaries(&state)
                .into_iter()
                .map(Arc::new)
                .collect::<Vec<_>>(),
        ),
    };

    // Mutate one, add one, remove one, plus record a touched key and a ghost touched key.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations[1].acceptance_evaluation = Some(sample_acceptance_evaluation("v5"));
        inner.mark_delegation_mutated(1);
        inner.remove_delegation_at(2);
        inner.delegations.push(sample_delegation_record(
            "del-0004",
            &session_id,
            "child-0004",
            DelegationMode::Reviewer,
            false,
        ));
        let slot = inner.delegations.len() - 1;
        inner.mark_delegation_mutated(slot);
        state.commit_locked(&mut inner).unwrap();
    }

    let cached_cut = current_cut(&state);
    let scratch_cut = ImmutableStateSnapshot {
        header: cached_cut.header.clone(),
        sessions: cached_cut.sessions.clone(),
        delegations: Arc::from(
            from_scratch_delegation_summaries(&state)
                .into_iter()
                .map(Arc::new)
                .collect::<Vec<_>>(),
        ),
        pending_sessions: None,
        request_generation: cached_cut.request_generation,
        before_materialize: None,
    };

    let mut touched = StateDiffTouchedKeys::default();
    touched.delegations.insert("del-0000".to_owned());
    touched.delegations.insert("ghost-del".to_owned());

    let cached_diff_bytes =
        serde_json::to_string(&state_diff_payload(base_cut, &cached_cut, &touched)).unwrap();
    let scratch_diff_bytes =
        serde_json::to_string(&state_diff_payload(&scratch_base, &scratch_cut, &touched)).unwrap();
    assert_eq!(cached_diff_bytes, scratch_diff_bytes);

    let cached_state_bytes = serde_json::to_string(&cached_cut.materialize()).unwrap();
    let scratch_state_bytes = serde_json::to_string(&scratch_cut.materialize()).unwrap();
    assert_eq!(cached_state_bytes, scratch_state_bytes);
}

#[test]
fn d4_delegation_projection_cache_never_drains_persistence_stamps_or_tombstones() {
    let (state, session_id, _mailbox) = cached_state();
    seed_delegations(&state, &session_id, 3);
    let _ = state.summary_snapshot();

    let (stamps_before, removed_before) = {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations[0].status = DelegationStatus::Completed;
        inner.mark_delegation_mutated(0);
        inner.remove_delegation_at(2);
        (
            inner.delegation_mutation_stamps.clone(),
            inner.removed_delegation_ids.clone(),
        )
    };
    assert!(!stamps_before.is_empty());
    assert!(removed_before.contains_key("del-0002"));

    // Exercise every snapshot builder through the shared cache.
    let _ = state.summary_snapshot();
    let _ = state.full_snapshot();
    {
        let inner = state.inner.lock().unwrap();
        let _ = state.immutable_state_snapshot_locked(&inner);
        let _ = state.snapshot_from_inner(&inner);
        assert_eq!(
            inner.delegation_mutation_stamps, stamps_before,
            "cache reads must never mutate or drain delegation_mutation_stamps"
        );
        assert_eq!(
            inner.removed_delegation_ids, removed_before,
            "cache reads must never mutate or drain removed_delegation_ids"
        );
    }
}
