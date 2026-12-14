// Connected writer and canonical-history regressions for the per-work
// authority publication boundary. Reuses production naming fixtures.
use super::*;

#[path = "engram_named_root_reclamation.rs"]
mod reclamation;

#[path = "engram_named_root_naming_supersede.rs"]
mod naming_supersede;

#[path = "engram_named_root_naming_supersede_bounds.rs"]
mod naming_supersede_bounds;

#[path = "engram_named_root_restored_ordinal.rs"]
mod restored_ordinal;

fn assert_source_root_authority_read_separates_root_owner(mode: &'static str) {
    let label = format!("ordinary-owner-{mode}");
    let claimed = EOCheckedTurn::start(&label, true);
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let host = claimed.state.clone();
    let session = claimed.session_id.clone();
    let owner_store = store.clone();
    let owner_binding = binding.clone();
    TEST_ENGRAM_DURING_ROOT_LIFECYCLE_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if mode == "root-owner" {
                host.prepare_engram_authority(&owner_store, &owner_binding, DEADLOCK_GUARD)
                    .unwrap();
            } else if mode == "store" {
                change_engram_settings(&host, |settings| {
                    settings
                        .authority_store_key
                        .as_mut()
                        .unwrap()
                        .project_id
                        .push_str("-successor")
                });
            } else if mode == "connection" {
                change_engram_settings(&host, |settings| {
                    settings.binary_path = Some("successor-engram.exe".into())
                });
            }
            let mut inner = host.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            let record = &mut inner.sessions[index];
            record.engram.named_root = Some(EngramNamedRootState::Bound {
                workspace_id: "successor-source".into(),
                generation: 99,
                named_at: "2026-10-02T00:00:00Z".into(),
            });
            match mode {
                "historical-routing" => {
                    record
                        .engram
                        .historical_control
                        .insert("engramRoutingToken".into(), json!("successor-token"));
                }
                "historical-queue" => {
                    record
                        .engram
                        .historical_control
                        .insert("engramDispatchGeneration".into(), json!(99));
                }
                "claim" => record
                    .engram
                    .work_binding
                    .as_mut()
                    .unwrap()
                    .claim_id
                    .push_str("-successor"),
                "turn" => record.active_turn_generation += 1,
                "runtime" => record.runtime = SessionRuntime::None,
                _ => {}
            }
        }))
    });
    let (target, mut fence) = {
        let inner = claimed.state.inner.lock().unwrap();
        (
            AppState::engram_source_root_target_locked(&inner, &claimed.session_id)
                .unwrap()
                .unwrap(),
            EngramRootReadFence::capture(&inner),
        )
    };
    assert!(
        target.runtime_snapshot.is_some(),
        "the stale-runtime case needs a real runtime to replace"
    );
    fence.generation = u64::MAX;
    let result = claimed
        .state
        .reconcile_engram_named_root_route_classified_until(
            &claimed.session_id,
            Some(&binding),
            Some(EngramNamedRootState::None),
            &fence,
            Some(&target.connection),
            claimed.state.engram_budget_clock().now() + Duration::from_secs(2),
            None,
            Some(&target.runtime_snapshot),
        );
    let result_kind = match &result {
        Ok(EngramRootReconcileOutcome::Confirmed) => "confirmed",
        Ok(EngramRootReconcileOutcome::NoClaim) => "no claim",
        Ok(EngramRootReconcileOutcome::EvidenceWithheld { .. }) => "evidence withheld",
        Err(EngramRootReconcileFailure::AdmissionInvalid(_)) => "admission invalid",
        Err(EngramRootReconcileFailure::Infrastructure(_)) => "infrastructure failure",
        Err(EngramRootReconcileFailure::EvidenceWithheld(_)) => "evidence failure",
    };
    match mode {
        "root-owner" => assert!(
            matches!(&result,
            Ok(EngramRootReconcileOutcome::EvidenceWithheld {
                guard: Some(_), reason: EngramRootEvidenceUncertainty::CanonicalHistory(error),
            }) if error.message == "named-root response belongs to a superseded work owner"),
            "{mode}: the stale root owner must withhold canonical history: {result_kind}"
        ),
        "claim" | "runtime" => assert!(
            matches!(&result,
            Err(EngramRootReconcileFailure::AdmissionInvalid(error))
                if error.code.as_deref() == Some("control_binding_unavailable")
                    && error.message == "canonical source reply belongs to invalid admission authority"),
            "{mode}: stale runtime or claim must reject the reply: {result_kind}"
        ),
        "store" | "connection" => assert!(
            matches!(&result,
            Err(EngramRootReconcileFailure::AdmissionInvalid(error))
                if error.code.as_deref() == Some("control_binding_unavailable")
                    && error.message == "named-root canonical read belongs to an earlier authority connection"),
            "{mode}: stale service authority must reject the read: {result_kind}"
        ),
        "historical-routing" | "historical-queue" | "turn" => assert!(
            matches!(result, Ok(EngramRootReconcileOutcome::Confirmed)),
            "{mode}: current authority must still publish: {result_kind}"
        ),
        _ => unreachable!(),
    }
    if !matches!(mode, "historical-routing" | "historical-queue" | "turn") {
        assert!(
            matches!(claimed.record_mut(|record| record.engram.named_root.clone()),
            Some(EngramNamedRootState::Bound { workspace_id, .. }) if workspace_id == "successor-source"),
            "{mode}: stale reply cannot overwrite its successor"
        );
    }
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        engram_authority_work_unresolved(&restored, &store, &binding.work_id),
        !matches!(mode, "historical-routing" | "historical-queue" | "turn"),
        "{mode}"
    );
    assert_ordinary_turn_has_no_native_requests(&claimed);
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_root_owner() {
    assert_source_root_authority_read_separates_root_owner("root-owner");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_historical_routing()
 {
    assert_source_root_authority_read_separates_root_owner("historical-routing");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_claim() {
    assert_source_root_authority_read_separates_root_owner("claim");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_historical_queue()
{
    assert_source_root_authority_read_separates_root_owner("historical-queue");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_turn() {
    assert_source_root_authority_read_separates_root_owner("turn");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_runtime() {
    assert_source_root_authority_read_separates_root_owner("runtime");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_store() {
    assert_source_root_authority_read_separates_root_owner("store");
}

#[test]
fn source_root_authority_read_separates_root_owner_from_current_service_ownership_connection() {
    assert_source_root_authority_read_separates_root_owner("connection");
}

fn assert_source_root_authority_read_withholds(mode: &str) {
    let label = format!("ordinary-withheld-{mode}");
    let claimed = EOCheckedTurn::idle(&label, true);
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    if mode == "legacy" {
        engram_record_naming_history(
            &mut claimed.state.inner.lock().unwrap(),
            &store,
            &binding.work_id,
            8,
        );
    } else if matches!(mode, "credentials" | "unsupported" | "malformed") {
        *claimed.transport.named_roots.lock().unwrap() = None;
        let reply = match mode {
            "credentials" => Err(EngramTransportError::remote(EngramControlErrorBody {
                code: "control_session_token_mismatch".into(),
                message: "auxiliary source read unavailable".into(),
            })),
            "unsupported" => Err(EngramTransportError::remote(EngramControlErrorBody {
                code: "unknown_control_operation".into(),
                message: "source reader unsupported".into(),
            })),
            _ => Ok(json!({"result":{"unexpected":true}})),
        };
        claimed
            .transport
            .responses
            .lock()
            .unwrap()
            .push_back(ScriptedEngramControlResponse::Reply(reply));
    } else if mode == "recovered-read" {
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .root_read_failures
            .insert(binding.claim_id.clone());
        assert!(
            current_authority_read(
                &claimed.state,
                &claimed.session_id,
                Some(&binding),
                None,
                u64::MAX,
                claimed.state.engram_budget_clock().now() + Duration::from_secs(2)
            )
            .is_err()
        );
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .root_read_failures
            .remove(&binding.claim_id);
    }
    let result = current_authority_read(
        &claimed.state,
        &claimed.session_id,
        Some(&binding),
        (mode == "unknown").then_some(EngramNamedRootState::Unknown),
        u64::MAX,
        claimed.state.engram_budget_clock().now() + Duration::from_secs(2),
    );
    assert_eq!(
        result.is_ok(),
        matches!(mode, "unknown" | "recovered-read"),
        "{mode}: {result:?}"
    );
    let withheld = mode != "recovered-read";
    assert_eq!(
        claimed.state.engram_root_capture(&claimed.session_id) == EngramRootCapture::Unconfirmed,
        withheld
    );
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        engram_authority_work_unresolved(&restored, &store, &binding.work_id),
        withheld,
        "{mode}"
    );
    assert_ordinary_turn_has_no_native_requests(&claimed);
}

#[test]
fn source_root_authority_read_withholds_auxiliary_credentials_failure() {
    assert_source_root_authority_read_withholds("credentials");
}

#[test]
fn source_root_authority_read_withholds_auxiliary_unsupported_failure() {
    assert_source_root_authority_read_withholds("unsupported");
}

#[test]
fn source_root_authority_read_withholds_auxiliary_malformed_failure() {
    assert_source_root_authority_read_withholds("malformed");
}

#[test]
fn source_root_authority_read_withholds_legacy_history() {
    assert_source_root_authority_read_withholds("legacy");
}

#[test]
fn source_root_authority_read_withholds_unknown_state() {
    assert_source_root_authority_read_withholds("unknown");
}

#[test]
fn source_root_authority_read_recovers_after_failed_read() {
    assert_source_root_authority_read_withholds("recovered-read");
}

fn assert_source_root_authority_read_durability_failure(mode: EngramAuthorityPhase) {
    let claimed = EOCheckedTurn::idle("ordinary-authority-writer-failure", true);
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let mut state = claimed.state.clone();
    let (tx, rx) = mpsc::channel();
    state.persist_tx = tx;
    let worker = state.clone();
    let session = claimed.session_id.clone();
    let worker_binding = binding.clone();
    let task = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
        current_authority_read(
            &worker,
            &session,
            Some(&worker_binding),
            None,
            u64::MAX,
            worker.engram_budget_clock().now() + Duration::from_secs(2),
        )
    });
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    if mode == EngramAuthorityPhase::Candidate {
        let prepared = collect_persist_delta_from_shared_state(&state.inner, 0);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &prepared,
            &mut batch,
        )
        .unwrap();
        receive_naming_authority_fence(&rx, &mut batch, &task);
    }
    assert_eq!(
        state.inner.lock().unwrap().engram_work_naming_history[0]
            .transition
            .as_ref()
            .unwrap()
            .phase,
        mode
    );
    assert!(
        state.inner.inner.try_lock().is_ok(),
        "acknowledgement waits off StateInner"
    );
    batch.fail(PersistFenceError::WriteFailed(
        "controlled authority boundary failure".into(),
    ));
    assert!(task.join().unwrap().is_err());
    assert_eq!(
        claimed
            .transport
            .requests()
            .iter()
            .filter(|request| request.request["operation"] == "named_root_read")
            .count(),
        usize::from(mode == EngramAuthorityPhase::Candidate)
    );
    assert!(engram_authority_work_unresolved(
        &state.inner.lock().unwrap(),
        &store,
        &binding.work_id
    ));
    assert_eq!(
        claimed.state.engram_root_capture(&claimed.session_id),
        EngramRootCapture::Unconfirmed
    );
    assert_ordinary_turn_has_no_native_requests(&claimed);
}

#[test]
fn source_root_authority_read_distinguishes_prepared_durability_failure() {
    assert_source_root_authority_read_durability_failure(EngramAuthorityPhase::Prepared);
}

#[test]
fn source_root_authority_read_distinguishes_candidate_durability_failure() {
    assert_source_root_authority_read_durability_failure(EngramAuthorityPhase::Candidate);
}

#[test]
fn source_root_authority_unclaimed_ordinary_opening_needs_no_claimed_recovery_guard() {
    unclaimed_ordinary_opening_keeps_claimed_authority_absent(false);
}

#[test]
fn source_root_authority_unclaimed_unknown_history_needs_no_claimed_opening() {
    unclaimed_ordinary_opening_keeps_claimed_authority_absent(true);
}

fn unclaimed_ordinary_opening_keeps_claimed_authority_absent(unknown: bool) {
    let claimed = EOCheckedTurn::idle("ordinary-no-claim-authority", false);
    claimed.transport.set_current_work_binding(None);
    if unknown {
        claimed.record_mut(|record| {
            record.engram.historical_control.insert(
                "engramSessionStatus".into(),
                json!({"phase":"ready","named_root":{"state":"future_variant"}}),
            );
        });
    }
    let history = claimed.record_mut(|record| record.engram.historical_control.clone());
    for _ in 0..2 {
        let prompt = claimed
            .begin_prompt("An ordinary unclaimed turn requires no grant.")
            .prompt;
        assert!(!prompt.contains("unconfirmed"), "{prompt}");
        assert_eq!(
            claimed.state.engram_root_capture(&claimed.session_id),
            EngramRootCapture::Unnamed
        );
        claimed.record_mut(|record| {
            assert!(record.engram.work_binding.is_none());
            assert!(record.engram.observed_opening().is_none());
            assert!(record.engram.unadmitted_active_turn.is_some());
            assert_eq!(record.engram.historical_control, history);
        });
        let restored = load_state(claimed.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        assert!(restored.engram_work_naming_history.is_empty());
        assert!(restored.engram_named_root_journal.is_empty());
        claimed.end();
    }
    assert!(
        !claimed
            .transport
            .requests()
            .iter()
            .any(|request| request.request["operation"] == "named_root_read")
    );
    assert_ordinary_turn_has_no_native_requests(&claimed);
}

// Select current metadata and call the canonical owner directly. This helper
// creates no control session, grant, admission or acknowledgement.
fn current_authority_read(
    state: &AppState,
    session: &str,
    binding: Option<&EngramControlWorkBinding>,
    projection: Option<EngramNamedRootState>,
    generation: u64,
    deadline: std::time::Instant,
) -> Result<(), EngramTransportError> {
    let (target, mut fence) = {
        let inner = state.inner.lock().unwrap();
        (
            AppState::engram_source_root_target_locked(&inner, session)
                .map_err(EngramTransportError::local_state)?
                .ok_or_else(|| {
                    EngramTransportError::local_state("ordinary root reader unavailable")
                })?,
            EngramRootReadFence::capture(&inner),
        )
    };
    fence.generation = generation;
    state
        .reconcile_engram_named_root_with_route_classified_until(
            session,
            binding,
            projection,
            &fence,
            Some(&target.connection),
            deadline,
        )
        .map_err(EngramRootReconcileFailure::into_transport)
}
fn assert_invalid_held_association_cannot_poison_later_name(case: &str) {
    let label = format!("invalid-association-{case}");
    let claimed = EOCheckedTurn::idle(&label, true);
    let worktree = naming_worktree(&claimed.root);
    naming_store(&claimed);
    let before = claimed
        .state
        .inner
        .lock()
        .unwrap()
        .engram_source_root_generation;
    let mut invalid = naming_claim(&label);
    match case {
        "missing" => invalid.items[0].control_binding = None,
        "work" => invalid.items[0]
            .control_binding
            .as_mut()
            .unwrap()
            .work_id
            .push_str("-other"),
        "claim" => invalid.items[0]
            .control_binding
            .as_mut()
            .unwrap()
            .claim_id
            .push_str("-other"),
        "fence" => {
            invalid.items[0]
                .control_binding
                .as_mut()
                .unwrap()
                .claim_fence += 1
        }
        "run" => invalid.items[0]
            .control_binding
            .as_mut()
            .unwrap()
            .run_id
            .clear(),
        "execution" => invalid.items[0]
            .control_binding
            .as_mut()
            .unwrap()
            .root_execution_id
            .clear(),
        _ => unreachable!(),
    }
    let rejected = request_naming(&claimed, &label, Some(&worktree), vec![invalid]);
    let (generation, journals) = {
        let inner = claimed.state.inner.lock().unwrap();
        (
            inner.engram_source_root_generation,
            inner.engram_named_root_journal.clone(),
        )
    };
    assert!(
        rejected.is_err(),
        "{case}: invalid held association must refuse"
    );
    assert_eq!(
        generation, before,
        "{case}: refusal must not allocate a generation"
    );
    assert!(
        journals.is_empty(),
        "{case}: refusal must not retain an unsendable intent: {journals:?}"
    );
    let valid = request_naming(
        &claimed,
        &label,
        Some(&worktree),
        vec![naming_claim(&label)],
    )
    .expect("a rejected fresh request cannot poison a later valid name");
    assert_eq!(valid.generation, before + 1);
}

#[test]
fn source_root_authority_invalid_held_association_missing_cannot_poison_a_later_name() {
    assert_invalid_held_association_cannot_poison_later_name("missing");
}

#[test]
fn source_root_authority_invalid_held_association_work_cannot_poison_a_later_name() {
    assert_invalid_held_association_cannot_poison_later_name("work");
}

#[test]
fn source_root_authority_invalid_held_association_claim_cannot_poison_a_later_name() {
    assert_invalid_held_association_cannot_poison_later_name("claim");
}

#[test]
fn source_root_authority_invalid_held_association_fence_cannot_poison_a_later_name() {
    assert_invalid_held_association_cannot_poison_later_name("fence");
}

#[test]
fn source_root_authority_invalid_held_association_run_cannot_poison_a_later_name() {
    assert_invalid_held_association_cannot_poison_later_name("run");
}

#[test]
fn source_root_authority_invalid_held_association_execution_cannot_poison_a_later_name() {
    assert_invalid_held_association_cannot_poison_later_name("execution");
}

#[test]
fn source_root_authority_shared_staging_and_cleanup_require_retained_association() {
    let label = "shared-intent-association";
    let claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&worktree), vec![naming_claim(label)]).unwrap();
    let mut inner = claimed.state.inner.lock().unwrap();
    let original = inner.engram_named_root_journal[0].clone();
    let mut event = original.confirmed.as_ref().unwrap().0.clone();
    event.root.work_id.push_str("-fresh");
    event.root.claim_id.push_str("-fresh");
    let before = inner.engram_named_root_journal.clone();
    assert!(
        claimed
            .state
            .stage_engram_root_event_locked(&mut inner, &event, None)
            .is_err()
    );
    assert_eq!(
        inner.engram_named_root_journal, before,
        "shared staging refuses before any mutation"
    );
    let mut pending = original.confirmed.as_ref().unwrap().0.clone();
    pending.root.generation += 1;
    inner.engram_named_root_journal[0].pending = Some(pending.clone());
    inner.engram_named_root_journal[0].read_binding = None;
    assert!(
        claimed
            .state
            .stage_engram_root_event_locked(&mut inner, &pending, None)
            .is_err()
    );
    assert_eq!(
        inner.engram_named_root_journal[0].pending.as_ref(),
        Some(&pending),
        "uncertain legacy send bytes cannot be erased on association refusal"
    );
    inner.engram_named_root_journal[0] = original.clone();
    inner.engram_named_root_journal[0].read_binding = None;
    let root = original.confirmed.as_ref().unwrap().0.root.clone();
    engram_queue_root_cleanup(
        &mut inner.engram_named_root_journal,
        &root,
        EngramNamedRootEndReason::RootInvalid,
    );
    assert!(
        inner.engram_named_root_journal[0].pending.is_none(),
        "cleanup cannot invent an unsendable Ended intent"
    );
    assert!(inner.engram_named_root_journal[0].requires_reconciliation());
    assert_eq!(
        inner.engram_named_root_journal[0].confirmed,
        original.confirmed
    );
    assert_eq!(
        engram_root_capture_locked(&inner, &claimed.session_id),
        EngramRootCapture::Unconfirmed
    );
    drop(inner);
    let delta = collect_persist_delta_from_shared_state(&claimed.state.inner, 0);
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, claimed.state.persistence_path.as_path(), &delta).unwrap();
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(
        engram_authority_work_unresolved(&restored, &root.store, &root.work_id),
        "the association recovery guard must survive restoration"
    );
    assert_eq!(
        restored.engram_named_root_journal[0].confirmed,
        original.confirmed
    );
}

fn assert_fixture_setup_ack_deadline(mode: &'static str) {
    let label = format!("authority-{mode}");
    // The persist fence orders the waiter before logical expiry.
    let claimed = EOCheckedTurn::idle(&label, true);
    let clock = claimed.state.engram_budget_clock();
    let store = naming_store(&claimed);
    let recorder = Arc::new(AuthorityTimeoutRecorder {
        control: claimed.transport.clone(),
        calls: Mutex::new(Vec::new()),
    });
    claimed
        .state
        .install_test_engram_transport(recorder.clone());
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let rpc = target.settings.call_timeout();
    assert!(rpc >= ENGRAM_MIN_CALL_TIMEOUT);
    assert!(target.test_root_setup_deadline.is_none());
    let mut state = claimed.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    state.persist_tx = tx;
    let worker = state.clone();
    let success = mode == "setup-success";
    let task = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
        let mut target = target;
        if mode != "standalone-expiry" {
            target.test_root_setup_deadline =
                Some(worker.engram_budget_clock().now() + if success { rpc * 2 } else { rpc });
        }
        let deadline = target.root_operation_deadline(worker.engram_budget_clock().now());
        let binding = target.work_binding.as_ref().unwrap();
        let store = target.settings.authority_store_key.as_ref().unwrap();
        let owner = worker.prepare_engram_authority_until(store, binding, deadline)?;
        let proof = worker.read_engram_authority_fact_until(&target, binding, deadline)?;
        AppState::learn_engram_authority_locked(
            &mut worker.inner.lock().unwrap(),
            store,
            &owner,
            &proof,
        )?;
        worker.publish_engram_authority_until(store, &owner, deadline)
    });
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    let before = state.inner.lock().unwrap().engram_work_naming_history[0]
        .transition
        .clone()
        .unwrap();
    let mut expected_owner = before.clone();
    assert_eq!(before.phase, EngramAuthorityPhase::Prepared);
    assert!(
        state.inner.inner.try_lock().is_ok(),
        "ACK wait stays off StateInner"
    );
    if success {
        // The correct first ACK arrives after the unchanged RPC interval,
        // while the single explicit setup total is still funded.
        clock.wait_for_scripted_waiter();
        clock.advance(rpc + Duration::from_millis(25));
        let guard = collect_persist_delta_from_shared_state(&state.inner, 0);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &guard,
            &mut batch,
        )
        .unwrap();
        receive_naming_authority_fence(&rx, &mut batch, &task);
        expected_owner = state.inner.lock().unwrap().engram_work_naming_history[0]
            .transition
            .clone()
            .unwrap();
        assert_eq!(expected_owner.phase, EngramAuthorityPhase::Candidate);
        assert_eq!(
            expected_owner.id, before.id,
            "publication reuses the acknowledged pre-read owner"
        );
        assert_eq!(expected_owner.version, before.version);
        assert_eq!(expected_owner.binding, before.binding);
        let current = state.inner.lock().unwrap().engram_work_naming_history[0]
            .transition
            .clone()
            .unwrap();
        assert_eq!(current.id, expected_owner.id);
        assert_eq!(current.version, expected_owner.version);
        assert_eq!(current.phase, EngramAuthorityPhase::Candidate);
        let candidate = collect_persist_delta_from_shared_state(&state.inner, 0);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &candidate,
            &mut batch,
        )
        .unwrap();
        task.join().unwrap().unwrap();
    } else {
        // Withhold the exact Prepared ACK until the total expires. This
        // distinguishes deadline failure from supersession or wrong content.
        clock.wait_for_scripted_waiter();
        clock.advance(rpc + Duration::from_millis(25));
        let error = task
            .join()
            .unwrap()
            .expect_err("no ACK before this operation's deadline");
        assert!(error.message.contains("(Deadline)"), "{mode}: {error:?}");
        assert!(
            !recorder
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(op, _)| op == "named_root_read")
        );
        assert!(
            !rx.try_iter()
                .any(|request| matches!(request, PersistRequest::Fence(_)))
        );
        let late = collect_persist_delta_from_shared_state(&state.inner, 0);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &late,
            &mut batch,
        )
        .unwrap();
    }
    let inner = state.inner.lock().unwrap();
    let after = inner.engram_work_naming_history[0]
        .transition
        .as_ref()
        .unwrap();
    assert_eq!(
        after.id, expected_owner.id,
        "ACK belongs to the prepared owner"
    );
    assert_eq!(after.version, expected_owner.version);
    assert_eq!(after.binding, expected_owner.binding);
    assert_eq!(
        after.phase,
        if success {
            EngramAuthorityPhase::Published
        } else {
            EngramAuthorityPhase::Prepared
        }
    );
    assert_eq!(
        engram_authority_work_unresolved(&inner, &store, &before.binding.work_id),
        !success
    );
    let calls = recorder.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .filter(|(op, _)| mode != "standalone-expiry" || op != "work_binding_read")
            .all(|(_, timeout)| !timeout.is_zero() && *timeout <= rpc),
        "{mode}: {calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|(op, _)| op == "session_bind").count(),
        0
    );
    assert_eq!(
        calls
            .iter()
            .filter(|(op, _)| op == "named_root_read")
            .count(),
        usize::from(success)
    );
    assert!(
        !calls
            .iter()
            .any(|(op, _)| op == "named_root_bind" || op == "turn_begin")
    );
}

#[test]
fn source_root_authority_fixture_setup_ack_deadline_standalone_expiry() {
    assert_fixture_setup_ack_deadline("standalone-expiry");
}

#[test]
fn source_root_authority_fixture_setup_ack_deadline_setup_success() {
    assert_fixture_setup_ack_deadline("setup-success");
}

#[test]
fn source_root_authority_fixture_setup_ack_deadline_setup_expiry() {
    assert_fixture_setup_ack_deadline("setup-expiry");
}

#[test]
fn source_root_authority_review_delayed_manual_writer_expires_without_owner_supersession() {
    let label = "authority-ack-contention-diagnostic";
    // The actual held writer orders the cause; logical time expires its ACK.
    let claimed = EOCheckedTurn::idle(label, true);
    let clock = claimed.state.engram_budget_clock();
    let store = naming_store(&claimed);
    let (binding,) = claimed.record_mut(|record| (record.engram.work_binding.clone().unwrap(),));
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let rpc_budget = target.settings.call_timeout();
    assert!(
        target.test_root_setup_deadline.is_none(),
        "standalone authority reads use their explicit operation deadline"
    );
    let writer = sqlite_state_write_lock(claimed.state.persistence_path.as_path());
    let held = lock_sqlite_state_writer(&writer);
    let ticket = sqlite_state_writer_issued_tickets(&writer) + 1;
    let state = claimed.state.clone();
    let session = claimed.session_id.clone();
    let worker_binding = binding.clone();
    let task = std::thread::spawn(move || {
        let fence = EngramRootReadFence::capture(&state.inner.lock().unwrap());
        state
            .reconcile_engram_named_root_with_route_classified_until(
                &session,
                Some(&worker_binding),
                Some(EngramNamedRootState::None),
                &fence,
                None,
                state.engram_budget_clock().now() + rpc_budget,
            )
            .map_err(EngramRootReconcileFailure::into_transport)
    });
    wait_for_sqlite_state_writer_issued_tickets(&writer, ticket);
    let owner = claimed
        .state
        .inner
        .lock()
        .unwrap()
        .engram_work_naming_history[0]
        .transition
        .clone()
        .unwrap();
    // Deliberately exceed the configured RPC-sized authority interval while
    // the actual SQLite writer is blocked. This is an ordered cause witness,
    // not a wall-time performance threshold or a retry-until-pass assertion.
    clock.advance(rpc_budget + Duration::from_millis(25));
    drop(held);
    let error = task.join().unwrap().unwrap_err();
    assert!(
        error.message.contains("acknowledgement exceeded"),
        "{error:?}"
    );
    let inner = claimed.state.inner.lock().unwrap();
    assert_eq!(
        inner.engram_work_naming_history[0]
            .transition
            .as_ref()
            .unwrap(),
        &owner
    );
    assert!(engram_authority_work_unresolved(
        &inner,
        &store,
        &binding.work_id
    ));
    assert_eq!(
        engram_root_capture_locked(&inner, &claimed.session_id),
        EngramRootCapture::Unconfirmed
    );
    drop(inner);
    assert!(
        !claimed
            .transport
            .requests()
            .iter()
            .any(|request| request.request["operation"] == "named_root_read"
                || request.request["operation"] == "named_root_bind")
    );
}

#[test]
fn source_root_authority_review_restart_recovers_committed_candidate_without_binding_replay() {
    authority_review_restart_recovers(false);
}

#[test]
fn source_root_authority_review_restart_recovers_prepared_guard_without_binding_replay() {
    authority_review_restart_recovers(true);
}

fn authority_review_restart_recovers(prepared_only: bool) {
    let label = if prepared_only {
        "authority-restart-prepared"
    } else {
        "authority-restart-candidate"
    };
    // Recovery after the restore is measured on this scripted clock, so its
    // 2 s budget is logical; nothing below advances it.
    let claimed = EOCheckedTurn::idle(label, true);
    let clock = claimed.state.engram_budget_clock();
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let old_token = engram_work_naming_token(
        &claimed.state.inner.lock().unwrap(),
        &store,
        &binding.work_id,
    );
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let binds_before = claimed
        .transport
        .requests()
        .iter()
        .filter(|request| request.request["operation"] == "named_root_bind")
        .count();
    let mut state = claimed.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    state.persist_tx = tx;
    let worker = state.clone();
    let worker_store = store.clone();
    let worker_binding = binding.clone();
    let session = claimed.session_id.clone();
    let task = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
        // This fixture drives a committed crash image, not expiry. Its
        // existing phase guard funds one operation across all three phases,
        // on the state's own clock.
        let deadline = worker.engram_budget_clock().now() + TEST_PHASE_DEADLOCK_GUARD;
        let owner = worker
            .prepare_engram_authority_until(&worker_store, &worker_binding, deadline)
            .inspect_err(|error| eprintln!("restart preparation failed: {error:?}"))?;
        if prepared_only {
            return Ok::<_, ApiError>(());
        }
        let target =
            AppState::engram_source_root_target_locked(&worker.inner.lock().unwrap(), &session)
                .unwrap()
                .unwrap();
        let proof = worker
            .read_engram_authority_fact_until(&target, &worker_binding, deadline)
            .inspect_err(|error| eprintln!("restart read failed: {error:?}"))?;
        AppState::learn_engram_authority_locked(
            &mut worker.inner.lock().unwrap(),
            &worker_store,
            &owner,
            &proof,
        )
        .inspect_err(|error| eprintln!("restart learn failed: {error:?}"))?;
        let result = worker.publish_engram_authority_until(&worker_store, &owner, deadline);
        eprintln!("restart candidate worker result: {result:?}");
        result
    });
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    let guarded = collect_persist_delta_from_shared_state(&state.inner, 0);
    persist_delta_with_fences(
        &mut cache,
        state.persistence_path.as_path(),
        &guarded,
        &mut batch,
    )
    .unwrap();
    if prepared_only {
        task.join().unwrap().unwrap();
    } else {
        receive_naming_authority_fence(&rx, &mut batch, &task);
        let candidate = collect_persist_delta_from_shared_state(&state.inner, guarded.watermark);
        persist_delta_via_cache(&mut cache, state.persistence_path.as_path(), &candidate).unwrap();
        batch.fail(PersistFenceError::WriteFailed(
            "committed but acknowledgement lost".to_owned(),
        ));
        let error = task.join().unwrap().unwrap_err();
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error.message,
            "named-root authority persistence is unconfirmed (WriteFailed(\"committed but acknowledgement lost\")); recovery remains withheld",
            "the committed Candidate must fail through the injected lost acknowledgement"
        );
    }
    let restored = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(engram_authority_work_unresolved(
        &restored,
        &store,
        &binding.work_id
    ));
    assert_eq!(
        restored.engram_work_naming_history[0]
            .transition
            .as_ref()
            .unwrap()
            .phase,
        if prepared_only {
            EngramAuthorityPhase::Prepared
        } else {
            EngramAuthorityPhase::Candidate
        }
    );
    *claimed.state.inner.lock().unwrap() = restored;
    // A state loaded from disk starts unread and with no clock chosen; the
    // fixture's clock goes with the restored state, as its transport does,
    // chosen before anything snapshots the restored state's clock.
    claimed.state.select_test_engram_budget_clock(clock.clone());
    claimed
        .state
        .install_test_engram_transport(claimed.transport.clone());
    // The restored state must still run on the fixture's scripted clock.
    clock.advance(Duration::from_millis(1));
    assert_eq!(
        claimed.state.engram_budget_clock().now(),
        clock.now(),
        "the restored state must keep the fixture's scripted clock"
    );
    claimed
        .state
        .recover_engram_authority_runs(&claimed.session_id, Duration::from_secs(2));
    let inner = claimed.state.inner.lock().unwrap();
    assert!(!engram_authority_work_unresolved(
        &inner,
        &store,
        &binding.work_id
    ));
    assert_eq!(
        inner.engram_work_naming_history[0]
            .transition
            .as_ref()
            .unwrap()
            .phase,
        EngramAuthorityPhase::Published
    );
    assert!(!engram_work_naming_is_current(&inner, &store, &old_token));
    assert_eq!(
        inner.engram_named_root_journal[0]
            .confirmed
            .as_ref()
            .unwrap()
            .1
            .generation,
        1
    );
    drop(inner);
    assert_eq!(
        claimed
            .transport
            .requests()
            .iter()
            .filter(|request| request.request["operation"] == "named_root_bind")
            .count(),
        binds_before,
        "restart recovery reads and acknowledges its image without sending another bind or fabricating a receipt"
    );
}

#[test]
fn source_root_authority_review_first_contact_none_recovers_remote_ended_history() {
    for case in ["ended", "completed", "no-event"] {
        authority_review_first_contact(case);
    }
}

#[test]
fn source_root_canonical_live_run_states_establish_first_contact_absence() {
    // Engram's run lifecycle is distinct from the work item's open lifecycle.
    // A current claim is claimed before admission and active after begin.
    for case in ["claimed-no-event", "active-no-event"] {
        authority_review_first_contact(case);
    }
}

#[test]
fn source_root_canonical_run_state_and_history_contract() {
    let claimed = EOCheckedTurn::idle("canonical-state-contract", true);
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let base = json!({
        "project_id":store.project_id,"work_id":binding.work_id,
        "root_execution_id":binding.root_execution_id,"run_id":binding.run_id,
        "claim_id":binding.claim_id,"run":{"state":"claimed","generation":1},
        "named_root":{"state":"none"},"latest_event":null,
        "read_cut":{"feed":{"kind":"run_execution","id":binding.run_id},"position":4}
    });
    let valid = |value: Value| {
        serde_json::from_value::<EngramNamedRootReadResponse>(value)
            .unwrap()
            .validate_authority(&store, &binding)
            .is_ok()
    };
    let event = json!({"event":"canonical-bound-event",
        "position":{"feed":{"kind":"run_execution","id":binding.run_id},"position":2},
        "kind":"bound","generation":1,"workspace_id":"canonical-workspace",
        "named_at":"2026-10-01T00:00:00Z"});
    // Producer WorkRunState, not the work item's open lifecycle. A live run
    // may prove absence, but cannot hide a still-Bound event as terminal.
    for state in ["open", "claimed", "active", "completed", "cancelled"] {
        let mut proof = base.clone();
        proof["run"]["state"] = json!(state);
        assert!(valid(proof.clone()), "{state}: no-event absence");
        proof["latest_event"] = event.clone();
        assert_eq!(
            valid(proof.clone()),
            matches!(state, "completed" | "cancelled"),
            "{state}: absent projection with latest Bound"
        );
        proof["latest_event"]["kind"] = json!("ended");
        assert!(valid(proof.clone()), "{state}: explicit Ended absence");
        proof["latest_event"] = event.clone();
        proof["named_root"] = json!({"state":"bound","workspace_id":"canonical-workspace",
            "generation":1,"named_at":"2026-10-01T00:00:00Z"});
        assert!(valid(proof.clone()), "{state}: matching Bound");
        proof["named_root"] = json!({"state":"unbound_by_release",
            "last_generation":1,"released_at_position":3});
        assert!(valid(proof.clone()), "{state}: matching release");
        proof["named_root"]["last_generation"] = json!(2);
        assert!(!valid(proof), "{state}: contradictory release");
    }
    for state in ["", "ready", "future_run_state", "Claimed"] {
        let mut proof = base.clone();
        proof["run"]["state"] = json!(state);
        assert!(!valid(proof), "unknown run state {state:?}");
    }
    for (path, replacement) in [
        (vec!["project_id"], json!("other-project")),
        (vec!["work_id"], json!("other-work")),
        (vec!["run_id"], json!("other-run")),
        (vec!["claim_id"], json!("other-claim")),
        (vec!["root_execution_id"], json!("other-execution")),
        (vec!["run", "generation"], json!(0)),
        (vec!["read_cut", "feed", "id"], json!("other-run")),
        (vec!["read_cut", "feed", "kind"], json!("other-feed")),
        (vec!["read_cut", "position"], json!(-1)),
    ] {
        let mut proof = base.clone();
        let mut target = &mut proof;
        for field in &path {
            target = &mut target[*field];
        }
        *target = replacement;
        assert!(!valid(proof), "contradictory association {path:?}");
    }
    for (path, replacement) in [
        (vec!["position", "position"], json!(5)),
        (vec!["position", "feed", "id"], json!("other-run")),
        (vec!["generation"], json!(0)),
        (vec!["event"], json!("")),
        (vec!["workspace_id"], json!("")),
        (vec!["named_at"], json!("invalid")),
    ] {
        let mut proof = base.clone();
        proof["latest_event"] = event.clone();
        proof["latest_event"]["kind"] = json!("ended");
        let mut target = &mut proof["latest_event"];
        for field in &path {
            target = &mut target[*field];
        }
        *target = replacement;
        assert!(!valid(proof), "malformed event {path:?}");
    }
}

fn authority_review_first_contact(case: &str) {
    let label = "authority-first-contact";
    let claimed = EOCheckedTurn::idle(label, true);
    let store = naming_store(&claimed);
    let (binding,) = claimed.record_mut(|record| (record.engram.work_binding.clone().unwrap(),));
    let before = engram_work_naming_token(
        &claimed.state.inner.lock().unwrap(),
        &store,
        &binding.work_id,
    );
    let mut proof = json!({
        "project_id":store.project_id,"work_id":binding.work_id,
        "root_execution_id":binding.root_execution_id,"run_id":binding.run_id,
        "claim_id":binding.claim_id,"run":{"state":"open","generation":1},
        "named_root":{"state":"none"},
        "latest_event":{"event":"foreign-ended-event",
            "position":{"feed":{"kind":"run_execution","id":binding.run_id},"position":2},
            "kind":"ended","generation":1,
            "workspace_id":claimed.root.to_string_lossy(),
            "named_at":"2026-10-01T00:00:00Z"},
        "read_cut":{"feed":{"kind":"run_execution","id":binding.run_id},"position":2}
    });
    if case == "completed" {
        proof["run"]["state"] = json!("completed");
        proof["latest_event"]["kind"] = json!("bound");
    } else if case.ends_with("no-event") {
        proof["run"]["state"] = json!(match case {
            "claimed-no-event" => "claimed",
            "active-no-event" => "active",
            _ => "open",
        });
        proof["latest_event"] = Value::Null;
        proof["read_cut"]["position"] = json!(0);
    }
    let decoded: EngramNamedRootReadResponse = serde_json::from_value(proof.clone()).unwrap();
    decoded.validate_authority(&store, &binding).unwrap();
    claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_reads
        .insert(binding.claim_id.clone(), proof);
    current_authority_read(
        &claimed.state,
        &claimed.session_id,
        Some(&binding),
        Some(EngramNamedRootState::None),
        u64::MAX,
        claimed.state.engram_budget_clock().now() + Duration::from_secs(2),
    )
    .unwrap();
    let inner = claimed.state.inner.lock().unwrap();
    assert!(
        !engram_work_naming_is_current(&inner, &store, &before),
        "first-contact None must recover remote Ended history before admitting an old workdir token"
    );
    let initialized = engram_work_naming_token(&inner, &store, &binding.work_id);
    assert!(
        engram_work_naming_is_current(&inner, &store, &initialized),
        "{case}: acknowledged initialization is usable"
    );
    assert_eq!(inner.engram_work_naming_history[0].proofs[0].read, decoded);
    assert_eq!(
        inner.engram_work_naming_history[0].frontier.is_none(),
        case.ends_with("no-event")
    );
    drop(inner);
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(
        !engram_work_naming_is_current(&restored, &store, &before),
        "restoration cannot erase the recovered first-contact naming history"
    );
}

#[test]
fn source_root_authority_review_failed_prior_run_is_recoverable_after_claim_change() {
    let label = "authority-recovery-drain";
    let claimed = EOCheckedTurn::idle(label, true);
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let store = naming_store(&claimed);
    let first = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    claimed
        .state
        .guard_engram_root_read(&target, Some(&first), Duration::from_secs(2))
        .unwrap();
    claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_failures
        .insert(first.claim_id.clone());
    assert!(
        claimed
            .state
            .read_engram_authority_fact(&target, &first, Duration::from_secs(2))
            .is_err()
    );
    claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_failures
        .remove(&first.claim_id);
    let mut successor = first.clone();
    successor.claim_id = "recovery-successor-claim".to_owned();
    successor.run_id = "recovery-successor-run".to_owned();
    successor.root_execution_id = "recovery-successor-execution".to_owned();
    claimed.record_mut(|record| {
        record.engram.work_binding = Some(successor.clone());
        record.engram.named_root = Some(EngramNamedRootState::None);
    });
    claimed
        .transport
        .enable_named_roots(&claimed.session_id, &successor);
    current_authority_read(
        &claimed.state,
        &claimed.session_id,
        Some(&successor),
        Some(EngramNamedRootState::None),
        u64::MAX,
        claimed.state.engram_budget_clock().now() + Duration::from_secs(2),
    )
    .unwrap();
    let inner = claimed.state.inner.lock().unwrap();
    assert!(
        !engram_authority_work_unresolved(&inner, &store, &first.work_id),
        "a readable prior run must drain through recovery; fresh successor evaluation cannot remain permanently withheld"
    );
}

#[test]
fn source_root_authority_review_no_event_cannot_erase_unexplained_positive_legacy_history() {
    let label = "authority-legacy-origin";
    let claimed = EOCheckedTurn::idle(label, true);
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    engram_record_naming_history(
        &mut claimed.state.inner.lock().unwrap(),
        &store,
        &binding.work_id,
        7,
    );
    let old = engram_work_naming_token(
        &claimed.state.inner.lock().unwrap(),
        &store,
        &binding.work_id,
    );
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let no_event = claimed
        .state
        .read_engram_authority_fact(&target, &binding, Duration::from_secs(2))
        .unwrap();
    assert!(
        engram_learn_canonical_history(
            &mut claimed
                .state
                .inner
                .lock()
                .unwrap()
                .engram_work_naming_history[0],
            &no_event
        )
        .is_err()
    );
    let delta = collect_persist_delta_from_shared_state(&claimed.state.inner, 0);
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, claimed.state.persistence_path.as_path(), &delta).unwrap();
    claimed
        .state
        .recover_engram_authority_runs(&claimed.session_id, Duration::from_secs(2));
    let inner = claimed.state.inner.lock().unwrap();
    let history = &inner.engram_work_naming_history[0];
    assert_eq!(history.epoch, 0);
    assert_eq!(history.known_generation, 7);
    assert!(history.frontier.is_none());
    assert!(
        history
            .recovery_reason
            .as_deref()
            .unwrap()
            .contains("legacy naming origin")
    );
    assert!(!engram_work_naming_is_current(&inner, &store, &old));
    assert!(engram_authority_work_unresolved(
        &inner,
        &store,
        &binding.work_id
    ));
    let index = inner.find_session_index(&claimed.session_id).unwrap();
    assert!(
        inner.sessions[index]
            .engram
            .pending_source_root_line
            .as_deref()
            .unwrap()
            .contains("requires repair")
    );
    drop(inner);
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(restored.engram_work_naming_history[0].known_generation, 7);
    assert!(engram_authority_work_unresolved(
        &restored,
        &store,
        &binding.work_id
    ));
}

#[test]
fn source_root_authority_review_admitted_retirement_waits_for_connected_ack() {
    let label = "authority-admitted-retirement-ack";
    let claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&worktree), vec![naming_claim(label)]).unwrap();
    claimed.begin("Retirement must retain the original ordinary opening.");
    let journal = claimed
        .state
        .inner
        .lock()
        .unwrap()
        .engram_named_root_journal[0]
        .clone();
    let mut proof = covering_removed_root_read(&journal, false);
    proof["run"]["state"] = json!("open");
    proof["latest_event"]["kind"] = json!("ended");
    proof["latest_event"]["event"] = json!(sha256_hex(b"retirement-ended-event"));
    let next_position = claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .run_cuts[&journal.read_binding.as_ref().unwrap().run_id]
        + 1;
    proof["latest_event"]["position"]["position"] = json!(next_position);
    proof["read_cut"]["position"] = json!(next_position);
    claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_reads
        .insert(journal.claim_id.clone(), proof);
    let (binding,) = claimed.record_mut(|record| (record.engram.work_binding.clone().unwrap(),));
    let mut state = claimed.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    state.persist_tx = tx;
    let worker = state.clone();
    let session = claimed.session_id.clone();
    let task = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
        current_authority_read(
            &worker,
            &session,
            Some(&binding),
            Some(EngramNamedRootState::None),
            u64::MAX,
            worker.engram_budget_clock().now() + Duration::from_secs(2),
        )
    });
    let mut batch = PersistFenceBatch::default();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    let mut cache = SqlitePersistConnectionCache::new();
    let prepared = collect_persist_delta_from_shared_state(&state.inner, 0);
    persist_delta_with_fences(
        &mut cache,
        state.persistence_path.as_path(),
        &prepared,
        &mut batch,
    )
    .unwrap();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    let capture_before_ack = state.engram_turn_root_capture(&claimed.session_id);
    batch.fail(PersistFenceError::WriteFailed(
        "retirement commit failure".to_owned(),
    ));
    assert!(task.join().unwrap().is_err());
    let capture_after_failure = state.engram_turn_root_capture(&claimed.session_id);
    assert_eq!(
        capture_before_ack,
        EngramRootCapture::Unconfirmed,
        "the original ordinary opening cannot release source evidence before candidate acknowledgement"
    );
    assert_eq!(
        capture_after_failure,
        EngramRootCapture::Unconfirmed,
        "failed retirement settlement must retain evidence withholding"
    );
}

#[test]
fn source_root_authority_review_staging_keeps_sqlite_wait_off_state_lock() {
    authority_review_staging_writer_lock(false);
}

#[test]
fn source_root_authority_review_cleanup_assignment_keeps_sqlite_wait_off_state_lock() {
    authority_review_staging_writer_lock(true);
}

fn authority_review_staging_writer_lock(cleanup: bool) {
    let label = if cleanup {
        "authority-cleanup-stage-lock"
    } else {
        "authority-event-stage-lock"
    };
    let claimed = EOCheckedTurn::idle(label, true);
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let root = claimed.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
    let event = EngramNamedRootEvent {
        root: root.clone(),
        reporter: claimed.session_id.clone(),
        kind: EngramNamedRootKind::Ended,
        end_reason: Some(EngramNamedRootEndReason::RootInvalid),
    };
    if cleanup {
        let mut inner = claimed.state.inner.lock().unwrap();
        engram_queue_root_cleanup(
            &mut inner.engram_named_root_journal,
            &root,
            EngramNamedRootEndReason::RootInvalid,
        );
    }
    let writer = sqlite_state_write_lock(claimed.state.persistence_path.as_path());
    let held_writer = lock_sqlite_state_writer(&writer);
    let ticket = sqlite_state_writer_issued_tickets(&writer) + 1;
    let state = claimed.state.clone();
    let session = claimed.session_id.clone();
    let task = std::thread::spawn(move || {
        if cleanup {
            state.flush_engram_root_cleanup(&session, Duration::from_secs(2));
        } else {
            let mut inner = state.inner.lock().unwrap();
            state
                .stage_engram_root_event_locked(&mut inner, &event, Some(&binding))
                .unwrap();
            drop(inner);
            // Staging itself no longer writes. Drive its production owner
            // path to the same real SQLite admission witness off-lock.
            let target =
                AppState::engram_source_root_target_locked(&state.inner.lock().unwrap(), &session)
                    .unwrap()
                    .unwrap();
            state
                .send_engram_root_event(&target, &event, Duration::from_secs(2))
                .unwrap();
        }
    });
    wait_for_sqlite_state_writer_issued_tickets(&writer, ticket);
    let state_available = claimed.state.inner.inner.try_lock().is_ok();
    drop(held_writer);
    task.join().unwrap();
    assert!(
        state_available,
        "staging/cleanup waited on the real SQLite writer while holding StateInner"
    );
}

#[test]
fn source_root_authority_disconnected_preparation_does_not_hold_state_while_writing() {
    authority_disconnected_writer_lock_independence(false);
}

#[test]
fn source_root_authority_disconnected_candidate_does_not_hold_state_while_writing() {
    authority_disconnected_writer_lock_independence(true);
}

fn authority_disconnected_writer_lock_independence(candidate: bool) {
    let label = if candidate {
        "authority-candidate-lock"
    } else {
        "authority-prepared-lock"
    };
    let claimed = EOCheckedTurn::idle(label, true);
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let owner = candidate.then(|| {
        claimed
            .state
            .prepare_engram_authority(&store, &binding, Duration::from_secs(2))
            .unwrap()
    });
    let writer = sqlite_state_write_lock(claimed.state.persistence_path.as_path());
    let held_writer = lock_sqlite_state_writer(&writer);
    let ticket = sqlite_state_writer_issued_tickets(&writer) + 1;
    let state = claimed.state.clone();
    let task = std::thread::spawn(move || {
        if let Some(owner) = owner {
            state.publish_engram_authority(&store, &owner, Duration::from_secs(2))
        } else {
            state
                .prepare_engram_authority(&store, &binding, Duration::from_secs(2))
                .map(|_| ())
        }
    });
    // The real SQLite writer admission proves the write is waiting. No timing
    // guess or replacement persistence callback stands in for that path.
    wait_for_sqlite_state_writer_issued_tickets(&writer, ticket);
    let state_available = claimed.state.inner.inner.try_lock().is_ok();
    drop(held_writer);
    task.join().unwrap().unwrap();
    assert!(
        state_available,
        "authority persistence waited on SQLite while holding StateInner"
    );
}

#[test]
fn source_root_authority_renewed_claim_settles_the_same_canonical_run() {
    let label = "authority-renewed-claim";
    let claimed = EOCheckedTurn::idle(label, true);
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    claimed
        .state
        .prepare_engram_authority(&store, &binding, Duration::from_secs(2))
        .unwrap();
    let mut renewed = binding.clone();
    renewed.work_revision += 1;
    renewed.claim_fence += 1;
    let owner = claimed
        .state
        .prepare_engram_authority(&store, &renewed, Duration::from_secs(2))
        .unwrap();
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let proof = claimed
        .state
        .read_engram_authority_fact(&target, &renewed, Duration::from_secs(2))
        .unwrap();
    AppState::learn_engram_authority_locked(
        &mut claimed.state.inner.lock().unwrap(),
        &store,
        &owner,
        &proof,
    )
    .unwrap();
    claimed
        .state
        .publish_engram_authority(&store, &owner, Duration::from_secs(2))
        .unwrap();
    let inner = claimed.state.inner.lock().unwrap();
    let token = engram_work_naming_token(&inner, &store, &binding.work_id);
    assert!(
        engram_work_naming_is_current(&inner, &store, &token),
        "renewing a fence does not create another canonical run recovery obligation"
    );
}

#[test]
fn source_root_authority_late_ack_cannot_publish_a_successor_owner() {
    connected_authority_candidate_ack(true);
}

#[test]
fn source_root_authority_unrelated_work_does_not_starve_its_content_fence() {
    connected_authority_candidate_ack(false);
}

fn connected_authority_candidate_ack(supersede: bool) {
    let label = if supersede {
        "authority-late-ack"
    } else {
        "authority-unrelated-work"
    };
    let claimed = EOCheckedTurn::idle(label, true);
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let owner = claimed
        .state
        .prepare_engram_authority(&store, &binding, Duration::from_secs(2))
        .unwrap();
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let proof = claimed
        .state
        .read_engram_authority_fact(&target, &binding, Duration::from_secs(2))
        .unwrap();
    AppState::learn_engram_authority_locked(
        &mut claimed.state.inner.lock().unwrap(),
        &store,
        &owner,
        &proof,
    )
    .unwrap();
    let mut state = claimed.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    state.persist_tx = tx;
    let worker = state.clone();
    let worker_store = store.clone();
    let task = std::thread::spawn(move || {
        worker.publish_engram_authority(&worker_store, &owner, Duration::from_secs(2))
    });
    let mut batch = PersistFenceBatch::default();
    loop {
        let request = rx.recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD).unwrap();
        let fence = matches!(request, PersistRequest::Fence(_));
        batch.accept(request);
        if fence {
            break;
        }
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if !supersede {
            let mut other = inner.engram_work_naming_history[0].clone();
            other.work_id = "unrelated-work".to_owned();
            other.transition = None;
            other.unresolved_runs.clear();
            inner.engram_work_naming_history.push(other);
            inner.engram_source_root_generation += 1;
        }
    }
    let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, state.persistence_path.as_path(), &delta).unwrap();
    if supersede {
        // A real successor's version is independent of the prior SQLite
        // transaction. Its late acknowledgement must not publish that owner.
        let mut inner = state.inner.lock().unwrap();
        let history = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|history| history.work_id == binding.work_id)
            .unwrap();
        history.owner_version += 1;
        let successor = history.transition.as_mut().unwrap();
        successor.id = "successor-owner".to_owned();
        successor.version = history.owner_version;
        successor.phase = EngramAuthorityPhase::Prepared;
    }
    batch.finish_write(&delta, &Ok(Vec::new()), cache.connection.as_ref());
    let result = task.join().unwrap();
    let inner = state.inner.lock().unwrap();
    let token = engram_work_naming_token(&inner, &store, &binding.work_id);
    if supersede {
        assert!(result.is_err());
        assert!(!engram_work_naming_is_current(&inner, &store, &token));
        assert_eq!(
            inner.engram_work_naming_history[0]
                .transition
                .as_ref()
                .unwrap()
                .id,
            "successor-owner"
        );
    } else {
        result.unwrap();
        assert!(engram_work_naming_is_current(&inner, &store, &token));
    }
}

#[test]
fn source_root_authority_canonical_frontier_orders_runs_and_events() {
    let label = "authority-canonical-clock";
    let claimed = EOCheckedTurn::idle(label, true);
    let tree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
    let inner = claimed.state.inner.lock().unwrap();
    let mut history = inner.engram_work_naming_history[0].clone();
    let journal = inner.engram_named_root_journal[0].clone();
    drop(inner);
    let mut raw = covering_removed_root_read(&journal, true);
    raw["run"]["generation"] = json!(1);
    let proof: EngramNamedRootReadResponse = serde_json::from_value(raw.clone()).unwrap();
    let revision = history.revision;
    engram_learn_canonical_history(&mut history, &proof).unwrap();
    assert_eq!(
        history.revision, revision,
        "release/cut progression is not a distinct naming event"
    );
    let mut same_position = proof.clone();
    same_position.latest_event.as_mut().unwrap().event =
        "different-event-at-the-same-position".to_owned();
    assert!(engram_learn_canonical_history(&mut history, &same_position).is_err());
    let mut same_ordinal = proof.clone();
    same_ordinal.run_id = "different-run-at-the-same-ordinal".to_owned();
    assert!(engram_learn_canonical_history(&mut history, &same_ordinal).is_err());
    let mut ended = proof.clone();
    ended.latest_event.as_mut().unwrap().kind = EngramNamedRootKind::Ended;
    ended.latest_event.as_mut().unwrap().event = "later-known-ended-event".to_owned();
    ended.latest_event.as_mut().unwrap().position.position += 1;
    ended.named_root = EngramNamedRootState::None;
    ended.read_cut.position = ended.latest_event.as_ref().unwrap().position.position;
    ended
        .validate_authority(&journal.store, journal.read_binding.as_ref().unwrap())
        .unwrap();
    engram_learn_canonical_history(&mut history, &ended).unwrap();
    assert_eq!(
        history.revision, revision,
        "known binding cleanup only changes lifecycle proof"
    );
    let mut successor = proof.clone();
    successor.run.generation = 2;
    successor.run_id = "canonical-successor-run".to_owned();
    successor.claim_id = "canonical-successor-claim".to_owned();
    successor.root_execution_id = "canonical-successor-execution".to_owned();
    successor.read_cut.feed.id = successor.run_id.clone();
    successor.latest_event.as_mut().unwrap().position.feed.id = successor.run_id.clone();
    successor.latest_event.as_mut().unwrap().event = "successor-name".to_owned();
    successor.latest_event.as_mut().unwrap().generation = 1;
    engram_learn_canonical_history(&mut history, &successor).unwrap();
    assert_eq!(
        history.revision,
        revision + 1,
        "a later canonical run may restart its root numbering"
    );
    engram_learn_canonical_history(&mut history, &ended).unwrap();
    assert_eq!(
        history.revision,
        revision + 1,
        "late older-run cleanup cannot lower or revive history"
    );
    let mut unknown_end = successor.clone();
    unknown_end.latest_event.as_mut().unwrap().position.position += 1;
    unknown_end.latest_event.as_mut().unwrap().event = "unknown-later-ended-name".to_owned();
    unknown_end.latest_event.as_mut().unwrap().generation = 2;
    unknown_end.latest_event.as_mut().unwrap().kind = EngramNamedRootKind::Ended;
    unknown_end.named_root = EngramNamedRootState::None;
    unknown_end.read_cut.position = unknown_end.latest_event.as_ref().unwrap().position.position;
    engram_learn_canonical_history(&mut history, &unknown_end).unwrap();
    assert_eq!(
        history.revision,
        revision + 2,
        "an unknown Ended event teaches another naming"
    );
}

#[test]
fn source_root_authority_connected_reconciliation_keeps_failed_commit_unknown() {
    connected_authority_settlement_failure("reconcile");
}

#[test]
fn source_root_authority_connected_replay_keeps_failed_commit_unknown() {
    connected_authority_settlement_failure("replay");
}

#[test]
fn source_root_authority_connected_cleanup_keeps_failed_commit_unknown() {
    connected_authority_settlement_failure("cleanup");
}

fn connected_authority_settlement_failure(entry: &'static str) {
    let label = format!("authority-commit-{entry}");
    let claimed = EOCheckedTurn::idle(&label, true);
    let worktree = naming_worktree(&claimed.root);
    if entry == "replay" {
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .lose_next_reply = true;
        request_naming(
            &claimed,
            &label,
            Some(&worktree),
            vec![naming_claim(&label)],
        )
        .unwrap_err();
    } else {
        request_naming(
            &claimed,
            &label,
            Some(&worktree),
            vec![naming_claim(&label)],
        )
        .unwrap();
    }
    let store = naming_store(&claimed);
    let (binding,) = claimed.record_mut(|record| (record.engram.work_binding.clone().unwrap(),));
    let intent = {
        let mut inner = claimed.state.inner.lock().unwrap();
        if entry == "cleanup" {
            let root = inner.engram_work_source_roots[0].clone();
            engram_queue_root_cleanup(
                &mut inner.engram_named_root_journal,
                &root,
                EngramNamedRootEndReason::RootInvalid,
            );
        }
        claimed.state.persist_internal_locked(&inner).unwrap();
        inner.engram_named_root_journal[0].pending.clone()
    };
    let real_receipt: EngramNamedRootReceipt = serde_json::from_value(
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .seen
            .values()
            .next()
            .unwrap()
            .1
            .clone(),
    )
    .unwrap();
    if entry == "reconcile" {
        let journal = claimed
            .state
            .inner
            .lock()
            .unwrap()
            .engram_named_root_journal[0]
            .clone();
        let mut proof = covering_removed_root_read(&journal, true);
        proof["latest_event"]["event"] = json!("later-canonical-name");
        proof["latest_event"]["generation"] = json!(7);
        proof["latest_event"]["position"]["position"] = json!(10);
        proof["named_root"]["last_generation"] = json!(7);
        proof["named_root"]["released_at_position"] = json!(100);
        proof["read_cut"]["position"] = json!(100);
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .root_reads
            .insert(journal.claim_id.clone(), proof);
    }
    let mut state = claimed.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let wake_tx = tx.clone();
    state.persist_tx = tx;
    let worker_state = state.clone();
    let session = claimed.session_id.clone();
    let work = binding.work_id.clone();
    struct AuthorityWorkerWake(std::sync::mpsc::Sender<PersistRequest>);
    impl Drop for AuthorityWorkerWake {
        fn drop(&mut self) {
            let _ = self.0.send(PersistRequest::Shutdown);
        }
    }
    let task = std::thread::spawn(move || {
        let _wake = AuthorityWorkerWake(wake_tx);
        match entry {
            "reconcile" => current_authority_read(
                &worker_state,
                &session,
                Some(&binding),
                Some(EngramNamedRootState::UnboundByRelease {
                    last_generation: 7,
                    released_at_position: 100,
                }),
                u64::MAX,
                worker_state.engram_budget_clock().now() + Duration::from_secs(2),
            )
            .map_err(|error| error.to_string()),
            "replay" => worker_state
                .retire_engram_root_replay(&intent.unwrap(), &real_receipt, None)
                .map_err(|error| error.message),
            "cleanup" => {
                worker_state.flush_engram_root_cleanup(&session, Duration::from_secs(2));
                Ok(())
            }
            _ => unreachable!(),
        }
    });
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let mut watermark = 0;
    let mut failed_candidate = false;
    for _ in 0..6 {
        let mut has_fence = false;
        loop {
            match crate::tests::phase_sync::receive(&rx, "authority settlement persistence request")
            {
                PersistRequest::Shutdown => break,
                request => {
                    has_fence = matches!(request, PersistRequest::Fence(_));
                    batch.accept(request);
                    if has_fence {
                        break;
                    }
                }
            }
        }
        if !has_fence {
            break;
        }
        let inner = state.inner.lock().unwrap();
        let token = engram_work_naming_token(&inner, &store, &work);
        assert!(
            !engram_work_naming_is_current(&inner, &store, &token),
            "{entry}: every awaited authority image remains withheld"
        );
        drop(inner);
        let delta = collect_persist_delta_from_shared_state(&state.inner, watermark);
        // The actual SQLite transaction establishes a crash image BEFORE the
        // worker acknowledges it; a channel/fence alone cannot prove this.
        if cache.connection.is_none() {
            persist_delta_via_cache(&mut cache, state.persistence_path.as_path(), &delta).unwrap();
            let disk = load_state(state.persistence_path.as_path())
                .unwrap()
                .unwrap();
            let durable_token = engram_work_naming_token(&disk, &store, &work);
            assert!(
                !engram_work_naming_is_current(&disk, &store, &durable_token),
                "{entry}: commit-before-ack reconstruction cannot release the work guard"
            );
            batch.finish_write(&delta, &Ok(Vec::new()), cache.connection.as_ref());
            watermark = delta.watermark;
            continue;
        }
        assert!(
            claimed
                .transport
                .requests()
                .iter()
                .any(|request| request.request["operation"] == "named_root_read"),
            "{entry}: the failure must happen after a canonical response was learned"
        );
        // Commit the candidate without delivering its acknowledgement, then
        // fail a real subsequent writer transaction on the same connection.
        persist_delta_via_cache(&mut cache, state.persistence_path.as_path(), &delta).unwrap();
        let disk = load_state(state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        let durable_token = engram_work_naming_token(&disk, &store, &work);
        assert!(
            !engram_work_naming_is_current(&disk, &store, &durable_token),
            "{entry}: a candidate committed without acknowledgement still restores withheld"
        );
        cache.connection.as_ref().unwrap().execute_batch(
            "CREATE TEMP TRIGGER refuse_authority_metadata BEFORE INSERT ON state_metadata_units BEGIN SELECT RAISE(ABORT, 'authority commit failure'); END;").unwrap();
        {
            let mut inner = state.inner.lock().unwrap();
            // Change a real metadata unit after the committed candidate, so
            // the fresh capture reaches the SQL failure rather than a stale guard.
            let _ = inner.next_message_id();
        }
        let failure_delta = collect_persist_delta_from_shared_state(&state.inner, watermark);
        let failure = persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &failure_delta,
            &mut batch,
        )
        .expect_err("real connected writer must fail its metadata transaction");
        assert!(
            format!("{failure:#}").contains("authority commit failure"),
            "the injected SQL failure must refuse the connected writer: {failure:#}"
        );
        failed_candidate = true;
        break;
    }
    // Release any pending fence on fixture failure so no worker is orphaned.
    batch.fail(PersistFenceError::WorkerStopped);
    task.join().unwrap().ok();
    assert!(
        failed_candidate,
        "{entry}: settlement returned without waiting for a complete durable authority image"
    );
    let inner = state.inner.lock().unwrap();
    let token = engram_work_naming_token(&inner, &store, &work);
    assert!(
        !engram_work_naming_is_current(&inner, &store, &token),
        "{entry}: a failed or ambiguous writer never restores usable old authority"
    );
}

#[test]
fn source_root_authority_foreign_generation_cannot_hide_a_later_claim_name() {
    let label = "authority-cross-claim-history";
    let mut claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&worktree), vec![naming_claim(label)]).unwrap();
    replace_naming_session(&mut claimed, label);
    let store = naming_store(&claimed);
    let old = claimed
        .state
        .inner
        .lock()
        .unwrap()
        .engram_named_root_journal[0]
        .clone();
    let mut read = covering_removed_root_read(&old, true);
    read["run"]["generation"] = json!(1);
    read["latest_event"]["event"] = json!("foreign-naming-event");
    read["latest_event"]["generation"] = json!(100);
    read["latest_event"]["position"]["position"] = json!(10);
    read["named_root"]["last_generation"] = json!(100);
    read["named_root"]["released_at_position"] = json!(11);
    read["read_cut"]["position"] = json!(11);
    claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_reads
        .insert(old.claim_id.clone(), read);
    claimed
        .state
        .resolve_removed_engram_roots(&claimed.session_id, None, Duration::from_secs(2));

    let mut held = naming_claim(label);
    let binding = held.items[0].control_binding.as_mut().unwrap();
    binding.claim_id = "successor-claim".to_owned();
    binding.run_id = "successor-run".to_owned();
    binding.root_execution_id = "successor-execution".to_owned();
    let binding = binding.clone();
    held.items[0].claim_id = binding.claim_id.clone();
    claimed.record_mut(|record| {
        record.engram.work_binding = Some(binding.clone());
        record.engram.named_root = Some(EngramNamedRootState::None);
    });
    claimed
        .transport
        .enable_named_roots(&claimed.session_id, &binding);
    claimed
        .canonical_root_readback(
            &claimed.session_id,
            Some(&binding),
            Some(EngramNamedRootState::None),
            u64::MAX,
        )
        .unwrap();
    let prepared = engram_work_naming_token(
        &claimed.state.inner.lock().unwrap(),
        &store,
        &binding.work_id,
    );
    let seed = AcceptanceEvaluationTargetSeed {
        evidence_recovery: None,
        source_id: None,
        reuse_identity: None,
        selected_evidence: Vec::new(),
        work_ref: format!("w-{label}"),
        mode: AcceptanceEvaluationMode::IndependentSession,
        acceptance_basis: 1,
        evidence_basis: 1,
        criteria_count: 1,
        bindings: Vec::new(),
        supersedes: None,
        store: store.clone(),
        source_fingerprint: None,
        source_root: None,
        source_claim: Some(AcceptanceEvaluationSourceClaim {
            work_id: binding.work_id.clone(),
            claim_id: binding.claim_id.clone(),
            named_generation_at_request: None,
        }),
        work_id: Some(binding.work_id.clone()),
        naming_history: Some(prepared.clone()),
    };
    acceptance_evaluation_spawn_admission_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
        &seed,
    )
    .expect("fresh unbound successor initially admits a workdir evaluation");
    let request = |path: Option<&FsPath>| {
        claimed.transport.replace_held_claims([Ok(held.clone())]);
        claimed.state.name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: format!("w-{label}"),
                path: path.map(|path| Some(path.to_string_lossy().into_owned())),
            },
        )
    };
    let named = request(Some(&worktree)).unwrap();
    assert!(
        named.generation < 100,
        "claim-local protocol numbers need not exceed another claim's number"
    );
    request(None).unwrap();
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        engram_compact_root_journal(&mut inner);
        assert!(
            !engram_work_naming_is_current(&inner, &store, &prepared),
            "a distinct successor naming must invalidate the original workdir preparation after clear and compaction"
        );
        acceptance_evaluation_spawn_admission_locked(&inner, &claimed.session_id, &seed)
            .expect_err("the original seed cannot spawn after later naming");
        assert!(
            acceptance_evaluation_root_changed_locked(
                &inner,
                &seed
                    .clone()
                    .into_target("old-request".to_owned(), &claimed.session_id)
            ),
            "first submission keeps the original naming token"
        );
    }
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(
        !engram_work_naming_is_current(&restored, &store, &prepared),
        "restart cannot revive the old workdir token"
    );
}

#[test]
fn source_root_authority_removed_reader_requires_a_durable_pre_io_guard() {
    let label = "authority-connected-reader";
    let mut claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    request_naming(&claimed, label, Some(&worktree), vec![naming_claim(label)]).unwrap();
    replace_naming_session(&mut claimed, label);
    let journal = claimed
        .state
        .inner
        .lock()
        .unwrap()
        .engram_named_root_journal[0]
        .clone();
    claimed.record_mut(|record| {
        let binding = record.engram.work_binding.as_mut().unwrap();
        binding.claim_id = "reader-successor-claim".to_owned();
        binding.run_id = "reader-successor-run".to_owned();
        binding.root_execution_id = "reader-successor-execution".to_owned();
        record.engram.named_root = Some(EngramNamedRootState::None);
    });
    let mut read = covering_removed_root_read(&journal, true);
    read["run"]["generation"] = json!(1);
    claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_reads
        .insert(journal.claim_id.clone(), read);
    {
        let inner = claimed.state.inner.lock().unwrap();
        claimed.state.persist_internal_locked(&inner).unwrap();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let wake_tx = tx.clone();
    claimed.state.persist_tx = tx;
    let state = claimed.state.clone();
    let session = claimed.session_id.clone();
    let transport = claimed.transport.clone();
    let preceding_reads = transport
        .requests()
        .iter()
        .filter(|r| r.request["operation"] == "named_root_read")
        .count();
    struct RemovedReaderWake(std::sync::mpsc::Sender<PersistRequest>);
    impl Drop for RemovedReaderWake {
        fn drop(&mut self) {
            let _ = self.0.send(PersistRequest::Shutdown);
        }
    }
    let task = std::thread::spawn(move || {
        let _wake = RemovedReaderWake(wake_tx);
        state.resolve_removed_engram_roots(&session, None, Duration::from_secs(2))
    });
    let mut batch = PersistFenceBatch::default();
    let mut has_fence = false;
    loop {
        match crate::tests::phase_sync::receive(&rx, "removed-reader pre-I/O recovery guard fence")
        {
            PersistRequest::Shutdown => break,
            request => {
                has_fence = matches!(request, PersistRequest::Fence(_));
                batch.accept(request);
                if has_fence {
                    break;
                }
            }
        }
    }
    if !has_fence {
        task.join().unwrap();
        panic!(
            "authoritative lifecycle I/O ran without requesting an acknowledged durable recovery guard"
        );
    }
    assert_eq!(
        transport
            .requests()
            .iter()
            .filter(|r| r.request["operation"] == "named_root_read")
            .count(),
        preceding_reads,
        "the reader must not learn a new fact before its recovery obligation is committed"
    );
    let mut cache = SqlitePersistConnectionCache::new();
    let first = collect_persist_delta_from_shared_state(&claimed.state.inner, 0);
    persist_delta_with_fences(
        &mut cache,
        claimed.state.persistence_path.as_path(),
        &first,
        &mut batch,
    )
    .unwrap();
    let mut candidate_fence = false;
    loop {
        match crate::tests::phase_sync::receive(&rx, "removed-reader candidate durability fence") {
            PersistRequest::Shutdown => break,
            request => {
                candidate_fence = matches!(request, PersistRequest::Fence(_));
                batch.accept(request);
                if candidate_fence {
                    break;
                }
            }
        }
    }
    if !candidate_fence {
        task.join().unwrap();
        panic!("reader candidate had no content-specific durable acknowledgement");
    }
    assert_eq!(
        claimed.state.engram_root_capture(&claimed.session_id),
        EngramRootCapture::Unconfirmed,
        "a queued unbound candidate cannot release capture authority"
    );
    let durable_prepared = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let token = engram_work_naming_token(
        &durable_prepared,
        &journal.store,
        &journal.confirmed.as_ref().unwrap().0.root.work_id,
    );
    assert!(
        !engram_work_naming_is_current(&durable_prepared, &journal.store, &token),
        "reconstructing the actual pre-response durable image retains the work guard"
    );
    let candidate = collect_persist_delta_from_shared_state(&claimed.state.inner, first.watermark);
    persist_delta_with_fences(
        &mut cache,
        claimed.state.persistence_path.as_path(),
        &candidate,
        &mut batch,
    )
    .unwrap();
    task.join().unwrap();
    assert!(
        claimed
            .state
            .inner
            .lock()
            .unwrap()
            .engram_named_root_journal
            .iter()
            .all(|entry| entry.claim_id != journal.claim_id),
        "acknowledged unused retirement is compactable"
    );
}

struct AuthorityTimeoutRecorder {
    control: Arc<ScriptedEngramControlTransport>,
    calls: Mutex<Vec<(String, Duration)>>,
}

impl EngramControlTransport for AuthorityTimeoutRecorder {
    fn read_observation_policy(
        &self,
        connection: &EngramConnectionConfig,
        store: &EngramAuthorityStoreKey,
        timeout: Duration,
        host_workdir: &FsPath,
    ) -> Result<EngramObservationPolicyBasis, EngramTransportError> {
        self.control
            .read_observation_policy(connection, store, timeout, host_workdir)
    }
    fn read_work_binding(
        &self,
        connection: &EngramConnectionConfig,
        preference: EngramBindingPreference<'_>,
        timeout: Duration,
    ) -> std::result::Result<Option<EngramControlWorkBinding>, EngramTransportError> {
        self.calls
            .lock()
            .unwrap()
            .push(("work_binding_read".to_owned(), timeout));
        self.control
            .read_work_binding(connection, preference, timeout)
    }
    fn request(
        &self,
        connection: &EngramConnectionConfig,
        request: &EngramControlRequest,
        timeout: Duration,
    ) -> std::result::Result<Value, EngramTransportError> {
        self.calls.lock().unwrap().push((
            serde_json::to_value(request).unwrap()["operation"]
                .as_str()
                .unwrap()
                .to_owned(),
            timeout,
        ));
        self.control.request(connection, request, timeout)
    }
    fn shutdown_session(&self, session: &str) {
        self.control.shutdown_session(session);
    }
}

#[test]
fn source_root_authority_review_writer_wait_uses_total_headroom_and_preserves_rpc_cap() {
    let label = "authority-total-versus-rpc";
    let claimed = EOCheckedTurn::idle(label, true);
    let store = naming_store(&claimed);
    let recorder = Arc::new(AuthorityTimeoutRecorder {
        control: claimed.transport.clone(),
        calls: Mutex::new(Vec::new()),
    });
    claimed
        .state
        .install_test_engram_transport(recorder.clone());
    let (binding,) = claimed.record_mut(|record| (record.engram.work_binding.clone().unwrap(),));
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let rpc = target.settings.call_timeout();
    let writer = sqlite_state_write_lock(claimed.state.persistence_path.as_path());
    let held = lock_sqlite_state_writer(&writer);
    let ticket = sqlite_state_writer_issued_tickets(&writer) + 1;
    let worker = claimed.state.clone();
    let session = claimed.session_id.clone();
    let work = binding.work_id.clone();
    let task = std::thread::spawn(move || {
        let result = current_authority_read(
            &worker,
            &session,
            Some(&binding),
            Some(EngramNamedRootState::None),
            u64::MAX,
            worker.engram_budget_clock().now() + rpc * 3,
        );
        eprintln!("funded writer worker result: {result:?}");
        result
    });
    wait_for_sqlite_state_writer_issued_tickets(&writer, ticket);
    assert!(claimed.state.inner.inner.try_lock().is_ok());
    // Force the local SQL phase beyond the per-RPC interval. The existing
    // logical fixture total is separate from its real-time deadlock watchdog.
    // The worker measures its budget on the fixture's scripted clock, so the
    // interval passes on that clock while the writer is still held.
    claimed
        .state
        .engram_budget_clock()
        .advance(rpc + Duration::from_millis(25));
    drop(held);
    task.join().unwrap().unwrap();
    let calls = recorder.calls.lock().unwrap();
    assert!(calls.iter().any(|(op, _)| op == "named_root_read"));
    assert!(
        calls
            .iter()
            .all(|(_, timeout)| !timeout.is_zero() && *timeout <= rpc)
    );
    let inner = claimed.state.inner.lock().unwrap();
    assert!(!engram_authority_work_unresolved(&inner, &store, &work));
}

#[test]
fn source_root_authority_review_expired_setup_deadline_does_not_fall_back_to_standalone_budget() {
    let label = "authority-expired-admission";
    // Real time on purpose: the test builds its explicit setup deadline
    // from std::time::Instant::now(), and checks the target's expiry against
    // them, so the target must measure time on the same real clock.
    let claimed = EOCheckedTurn::idle_real(label, true);
    let mut target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let now = std::time::Instant::now();
    target.test_root_setup_deadline = Some(now - Duration::from_millis(1));
    let expired = target.root_operation_deadline(now);
    assert!(expired < now);
    assert!(target.rpc_timeout_until(expired).is_err());
    target.test_root_setup_deadline = None;
    assert_eq!(
        target.root_operation_deadline(now),
        now + target.settings.call_timeout()
    );
    assert!(
        target
            .rpc_timeout_until(target.root_operation_deadline(now))
            .is_ok()
    );
    assert!(claimed.transport.requests().is_empty());
}

#[test]
fn source_root_authority_review_no_event_keeps_potentially_executable_pending_write() {
    let label = "authority-no-event-pending-write";
    let claimed = EOCheckedTurn::idle(label, true);
    let store = naming_store(&claimed);
    let (binding,) = claimed.record_mut(|record| (record.engram.work_binding.clone().unwrap(),));
    current_authority_read(
        &claimed.state,
        &claimed.session_id,
        Some(&binding),
        Some(EngramNamedRootState::None),
        u64::MAX,
        claimed.state.engram_budget_clock().now() + Duration::from_secs(2),
    )
    .unwrap();
    let event = EngramNamedRootEvent {
        root: EngramWorkSourceRoot {
            store: store.clone(),
            work_id: binding.work_id.clone(),
            short_ref: label.to_owned(),
            claim_id: binding.claim_id.clone(),
            claim_fence: binding.claim_fence,
            root: claimed.root.to_string_lossy().into_owned(),
            common_dir_key: "fixture-common-dir".to_owned(),
            named_by_session: "unavailable-reporter".to_owned(),
            named_at: "2026-10-01T00:00:00Z".to_owned(),
            generation: 1,
        },
        reporter: "unavailable-reporter".to_owned(),
        kind: EngramNamedRootKind::Bound,
        end_reason: None,
    };
    claimed
        .state
        .stage_engram_root_event_locked(
            &mut claimed.state.inner.lock().unwrap(),
            &event,
            Some(&binding),
        )
        .unwrap();
    let original = serde_json::to_value(event.request().unwrap()).unwrap();
    current_authority_read(
        &claimed.state,
        &claimed.session_id,
        Some(&binding),
        Some(EngramNamedRootState::None),
        u64::MAX,
        claimed.state.engram_budget_clock().now() + Duration::from_secs(2),
    )
    .unwrap();
    let inner = claimed.state.inner.lock().unwrap();
    let journal =
        engram_root_journal(&inner.engram_named_root_journal, &store, &binding.claim_id).unwrap();
    assert_eq!(journal.pending.as_ref(), Some(&event));
    assert_eq!(
        serde_json::to_value(journal.pending.as_ref().unwrap().request().unwrap()).unwrap(),
        original
    );
    assert!(!journal.reconciliation.as_ref().unwrap().settled);
    assert!(engram_authority_work_unresolved(
        &inner,
        &store,
        &binding.work_id
    ));
    assert_eq!(
        engram_root_capture_locked(&inner, &claimed.session_id),
        EngramRootCapture::Unconfirmed
    );
    drop(inner);
    let restored = load_state(claimed.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(engram_authority_work_unresolved(
        &restored,
        &store,
        &binding.work_id
    ));
    assert_eq!(
        restored.engram_named_root_journal[0].pending.as_ref(),
        Some(&event)
    );
    assert!(
        !claimed
            .transport
            .requests()
            .iter()
            .any(|request| request.request["operation"] == "named_root_bind")
    );
}

#[test]
fn source_root_authority_review_stopped_production_writer_refuses_staging_and_cleanup_without_sqlite()
 {
    for cleanup in [false, true] {
        let label = if cleanup {
            "authority-stopped-cleanup"
        } else {
            "authority-stopped-stage"
        };
        let claimed = EOCheckedTurn::idle(label, true);
        let tree = naming_worktree(&claimed.root);
        request_naming(&claimed, label, Some(&tree), vec![naming_claim(label)]).unwrap();
        let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
        let root = claimed.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
        let event = EngramNamedRootEvent {
            root: root.clone(),
            reporter: claimed.session_id.clone(),
            kind: EngramNamedRootKind::Ended,
            end_reason: Some(EngramNamedRootEndReason::RootInvalid),
        };
        let before = claimed.transport.requests().len();
        if cleanup {
            engram_queue_root_cleanup(
                &mut claimed
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .engram_named_root_journal,
                &root,
                EngramNamedRootEndReason::RootInvalid,
            );
        }
        let writer = sqlite_state_write_lock(claimed.state.persistence_path.as_path());
        let held = lock_sqlite_state_writer(&writer);
        let tickets_before = sqlite_state_writer_issued_tickets(&writer);
        let state = claimed.state.clone();
        let session = claimed.session_id.clone();
        let retained = event.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            TEST_ENGRAM_AUTHORITY_MANUAL_WRITER.with(|allowed| allowed.set(false));
            if cleanup {
                state.flush_engram_root_cleanup(&session, Duration::from_secs(2));
            } else {
                state
                    .stage_engram_root_event_locked(
                        &mut state.inner.lock().unwrap(),
                        &event,
                        Some(&binding),
                    )
                    .unwrap();
                let target = AppState::engram_source_root_target_locked(
                    &state.inner.lock().unwrap(),
                    &session,
                )
                .unwrap()
                .unwrap();
                let error = state
                    .send_engram_root_event(&target, &event, Duration::from_secs(2))
                    .err()
                    .unwrap();
                assert!(error.message.contains("writer stopped"), "{error:?}");
            }
            done_tx.send(()).unwrap();
        });
        let completed_while_writer_locked = done_rx.recv_timeout(DEADLOCK_GUARD).is_ok();
        let state_available = claimed.state.inner.inner.try_lock().is_ok();
        let tickets_after = sqlite_state_writer_issued_tickets(&writer);
        drop(held);
        task.join().unwrap();
        assert!(completed_while_writer_locked && state_available);
        assert_eq!(
            tickets_before, tickets_after,
            "production refusal must not enter SQLite fallback"
        );
        assert_eq!(
            claimed.transport.requests().len(),
            before,
            "no authority-changing transport without Prepared ACK"
        );
        let inner = claimed.state.inner.lock().unwrap();
        assert_eq!(
            inner.engram_named_root_journal[0].pending.as_ref(),
            Some(&retained)
        );
        assert!(engram_authority_work_unresolved(
            &inner,
            &root.store,
            &root.work_id
        ));
        assert_eq!(
            engram_root_capture_locked(&inner, &claimed.session_id),
            EngramRootCapture::Unconfirmed
        );
    }
}

#[test]
fn source_root_authority_review_one_total_deadline_covers_prepare_read_and_publish() {
    for expired in [false, true] {
        // Leave room for Git object paths below the private fixture root on Windows.
        let label = if expired {
            "total-phases-expired"
        } else {
            "total-phases-unadvanced"
        };
        let claimed = EOCheckedTurn::idle(label, true);
        let clock = claimed.state.engram_budget_clock();
        let store = naming_store(&claimed);
        let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
        let target = AppState::engram_source_root_target_locked(
            &claimed.state.inner.lock().unwrap(),
            &claimed.session_id,
        )
        .unwrap()
        .unwrap();
        let total = target.settings.call_timeout();
        let deadline = clock.now() + total;
        let mut state = claimed.state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        state.persist_tx = tx;
        let worker = state.clone();
        let worker_store = store.clone();
        let worker_binding = binding.clone();
        let task = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
            let owner =
                worker.prepare_engram_authority_until(&worker_store, &worker_binding, deadline)?;
            let proof =
                worker.read_engram_authority_fact_until(&target, &worker_binding, deadline)?;
            AppState::learn_engram_authority_locked(
                &mut worker.inner.lock().unwrap(),
                &worker_store,
                &owner,
                &proof,
            )?;
            worker.publish_engram_authority_until(&worker_store, &owner, deadline)
        });
        let mut batch = PersistFenceBatch::default();
        let mut cache = SqlitePersistConnectionCache::new();
        receive_naming_authority_fence(&rx, &mut batch, &task);
        // Both controls spend part of the same budget before Prepared ACK.
        // A refreshed publication budget would therefore have a later deadline.
        clock.advance(total / 2);
        let prepared = collect_persist_delta_from_shared_state(&state.inner, 0);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &prepared,
            &mut batch,
        )
        .unwrap();
        receive_naming_authority_fence(&rx, &mut batch, &task);
        let original_candidate_deadline =
            batch.pending.len() == 1 && batch.pending[0].completion.deadline == deadline;
        if !original_candidate_deadline {
            // Settle the worker before reporting a deadline-regression failure.
            batch.fail(PersistFenceError::WriteFailed(
                "Candidate fence refreshed the total budget".to_owned(),
            ));
            task.join().unwrap().unwrap_err();
            panic!("Candidate fence must carry the original total deadline");
        }
        // Only the expired control crosses the original deadline, and only
        // after the actual Candidate fence is observed.
        if expired {
            clock.advance(
                deadline.saturating_duration_since(clock.now()) + Duration::from_millis(1),
            );
        }
        let candidate = collect_persist_delta_from_shared_state(&state.inner, prepared.watermark);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &candidate,
            &mut batch,
        )
        .unwrap();
        let result = task.join().unwrap();
        assert_eq!(result.is_err(), expired, "{label}: {result:?}");
        let inner = state.inner.lock().unwrap();
        assert_eq!(
            engram_authority_work_unresolved(&inner, &store, &binding.work_id),
            expired
        );
        assert_eq!(
            inner.engram_work_naming_history[0]
                .transition
                .as_ref()
                .unwrap()
                .phase,
            if expired {
                EngramAuthorityPhase::Candidate
            } else {
                EngramAuthorityPhase::Published
            }
        );
        if expired {
            assert_eq!(
                engram_root_capture_locked(&inner, &claimed.session_id),
                EngramRootCapture::Unconfirmed
            );
        }
        let reads = claimed
            .transport
            .requests()
            .iter()
            .filter(|request| request.request["operation"] == "named_root_read")
            .count();
        assert_eq!(reads, 1, "{label}: exactly one canonical authority read");
    }
}

#[test]
fn source_root_authority_review_prepared_ack_deadline_explains_no_candidate_fence() {
    let label = "authority-prepared-ack-expiry";
    // Hold the exact Prepared ACK while the shared scripted clock expires.
    let claimed = EOCheckedTurn::idle(label, true);
    let clock = claimed.state.engram_budget_clock();
    let store = naming_store(&claimed);
    let binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let target = AppState::engram_source_root_target_locked(
        &claimed.state.inner.lock().unwrap(),
        &claimed.session_id,
    )
    .unwrap()
    .unwrap();
    let total = target.settings.call_timeout();
    let mut state = claimed.state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    state.persist_tx = tx;
    let worker = state.clone();
    let worker_store = store.clone();
    let worker_binding = binding.clone();
    let task = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
        let deadline = worker.engram_budget_clock().now() + total;
        let owner = worker
            .prepare_engram_authority_until(&worker_store, &worker_binding, deadline)
            .map_err(|error| ("prepare", error))?;
        let proof = worker
            .read_engram_authority_fact_until(&target, &worker_binding, deadline)
            .map_err(|error| ("read", error))?;
        AppState::learn_engram_authority_locked(
            &mut worker.inner.lock().unwrap(),
            &worker_store,
            &owner,
            &proof,
        )
        .map_err(|error| ("learn", error))?;
        worker
            .publish_engram_authority_until(&worker_store, &owner, deadline)
            .map_err(|error| ("publish", error))
    });
    let mut batch = PersistFenceBatch::default();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    // Hold exactly the first acknowledgement until its existing total expires.
    // An absent second fence is then an identified Prepared deadline, not a
    // claim that the Candidate owner or canonical read was malformed.
    clock.wait_for_scripted_waiter();
    clock.advance(total + Duration::from_millis(1));
    let (phase, error) = task
        .join()
        .unwrap()
        .expect_err("no Prepared acknowledgement before the deadline");
    eprintln!("forced first acknowledgement outcome: phase={phase} error={error:?}");
    assert_eq!(phase, "prepare");
    assert!(error.message.contains("(Deadline)"), "{error:?}");
    assert!(
        !rx.try_iter()
            .any(|request| matches!(request, PersistRequest::Fence(_)))
    );
    assert!(
        !claimed
            .transport
            .requests()
            .iter()
            .any(|request| request.request["operation"] == "named_root_read")
    );
    assert!(
        state.inner.inner.try_lock().is_ok(),
        "waiting never held StateInner"
    );
    let prepared = collect_persist_delta_from_shared_state(&state.inner, 0);
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_with_fences(
        &mut cache,
        state.persistence_path.as_path(),
        &prepared,
        &mut batch,
    )
    .unwrap();
    let restored = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(engram_authority_work_unresolved(
        &restored,
        &store,
        &binding.work_id
    ));
    assert_eq!(
        restored.engram_work_naming_history[0]
            .transition
            .as_ref()
            .unwrap()
            .phase,
        EngramAuthorityPhase::Prepared
    );
}

#[test]
fn source_root_notice_recomposition_and_acknowledgement_keep_exact_ordinary_owners() {
    let claimed = EOCheckedTurn::idle("ordinary-notice-owner", true);
    let binding = claimed.record(|record| record.engram.work_binding.clone().unwrap());
    let notice = EngramSourceRootNotice {
        id: "first-notice".into(),
        kind: EngramSourceRootNoticeKind::AuthorityRecovery {
            store: naming_store(&claimed),
            work_id: binding.work_id,
            line: "[TermAl] current ordinary authority is unconfirmed".into(),
        },
    };
    claimed.record_mut(|record| {
        record
            .engram
            .set_pending_source_root_line("[TermAl] ordinary naming line".into())
    });
    let mut dispatch = match claimed
        .state
        .dispatch_turn(
            &claimed.session_id,
            SendMessageRequest {
                text: format!("User quotation: {}", notice.line()),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .unwrap()
    {
        DispatchTurnResult::Dispatched(dispatch)
        | DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        DispatchTurnResult::Queued => panic!("idle ordinary fixture"),
    };
    let base = match &dispatch {
        TurnDispatch::PersistentCodex { command, .. } => command.prompt.clone(),
        _ => panic!("Codex fixture"),
    };
    claimed.record_mut(|record| {
        record.engram.source_root_notices = vec![notice.clone()];
        refresh_engram_source_root_prompt_locked(record, &mut dispatch, &[notice.clone()], None);
        refresh_engram_source_root_prompt_locked(record, &mut dispatch, &[notice.clone()], None);
    });
    let TurnDispatch::PersistentCodex { command, .. } = &dispatch else {
        panic!("Codex fixture")
    };
    assert_eq!(command.prompt, format!("{}\n\n{base}", notice.line()));
    let successor = EngramSourceRootNotice {
        id: "replacement-notice".into(),
        ..notice.clone()
    };
    claimed.record_mut(|record| {
        record.engram.source_root_notices = vec![successor.clone()];
        acknowledge_engram_source_root_notices_locked(record, &[notice]);
        assert_eq!(
            record.engram.source_root_notices,
            vec![successor.clone()],
            "equal prose is not equal delivery identity"
        );
        acknowledge_engram_source_root_notices_locked(record, &[successor.clone()]);
        assert!(record.engram.source_root_notices.is_empty());
        refresh_engram_source_root_prompt_locked(record, &mut dispatch, &[], None);
    });
    let TurnDispatch::PersistentCodex { command, .. } = &dispatch else {
        panic!("Codex fixture")
    };
    assert_eq!(
        command.prompt, base,
        "recomposition preserves the user quotation and naming line"
    );
    claimed.record_mut(|record| {
        record.active_turn_generation += 1;
        let next = EngramSourceRootNotice {
            id: "next-opening".into(),
            ..successor.clone()
        };
        record.engram.source_root_notices = vec![next.clone()];
        acknowledge_engram_source_root_notices_locked(record, &[successor]);
        refresh_engram_source_root_prompt_locked(record, &mut dispatch, &[next.clone()], None);
        assert_eq!(record.engram.source_root_notices, vec![next]);
        assert!(
            record
                .engram
                .pending_source_root_line
                .as_deref()
                .unwrap()
                .contains("ordinary naming line")
        );
    });
    let TurnDispatch::PersistentCodex { command, .. } = &dispatch else {
        panic!("Codex fixture")
    };
    assert_eq!(
        command.prompt, base,
        "an old dispatch cannot compose a new ordinary generation"
    );
    assert_ordinary_turn_has_no_native_requests(&claimed);
}

#[test]
fn source_root_ordinary_notice_failed_provider_send_is_not_delivery() {
    let claimed = EOCheckedTurn::idle("ordinary-notice-send-failed", true);
    claimed.record_mut(|record| {
        record
            .engram
            .set_pending_source_root_line("[TermAl] ordinary naming line".into())
    });
    let dispatch = match claimed
        .state
        .dispatch_turn(
            &claimed.session_id,
            SendMessageRequest {
                text: "Delivery will fail.".into(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .unwrap()
    {
        DispatchTurnResult::Dispatched(dispatch)
        | DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        DispatchTurnResult::Queued => panic!("idle ordinary fixture"),
    };
    let generation = dispatch.active_turn_generation();
    let (_, disconnected) = mpsc::channel();
    drop(std::mem::replace(
        &mut *claimed._runtime_rx.lock().unwrap(),
        disconnected,
    ));
    assert!(deliver_turn_dispatch(&claimed.state, dispatch).is_err());
    claimed.record(|record| {
        assert!(
            record
                .engram
                .pending_source_root_line
                .as_deref()
                .unwrap()
                .contains("ordinary naming line")
        );
        assert_eq!(
            record.active_turn_generation, generation,
            "no notice-triggered replacement turn"
        );
    });
    assert_ordinary_turn_has_no_native_requests(&claimed);
}
