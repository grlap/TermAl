use super::{unknown_fields::NamingServer, *};
use crate::test_run::{TestRunCommandObservation, TestRunEvidenceAssociation};

struct Fixture {
    turn: EOCheckedTurn,
    path: PathBuf,
    original: EngramNamedRootEvent,
    receipt_id: String,
    watermark: u64,
}

impl Fixture {
    fn new(label: &str, pending: bool) -> Self {
        let turn = EOCheckedTurn::idle(label, true);
        let path = naming_worktree(&turn.root);
        if pending {
            turn.transport
                .named_roots
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .lose_next_reply = true;
        }
        let result = request_naming(&turn, label, Some(&path), vec![naming_claim(label)]);
        if pending {
            assert!(
                result
                    .unwrap_err()
                    .message
                    .contains("exact intent is retained")
            );
        } else {
            result.unwrap();
        }
        let (original, watermark) = {
            let mut inner = turn.state.inner.lock().unwrap();
            let journal = &inner.engram_named_root_journal[0];
            let event = if pending {
                journal.pending.as_ref().unwrap()
            } else {
                &journal.confirmed.as_ref().unwrap().0
            }
            .clone();
            inner
                .engram_work_source_roots
                .retain(|root| root != &event.root);
            turn.state.commit_engram_root_locked(&mut inner).unwrap();
            (event, inner.engram_source_root_generation)
        };
        turn.record_mut(|record| {
            record.engram.work_binding = None;
            record.engram.named_root = None;
        });
        let proof = active_proof(&turn, &original);
        let receipt_id = proof["latest_event"]["event"].as_str().unwrap().to_owned();
        turn.transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .root_reads
            .insert(original.root.claim_id.clone(), proof);
        Self {
            turn,
            path,
            original,
            receipt_id,
            watermark,
        }
    }

    fn arguments(&self) -> Value {
        json!({
            "work": self.original.root.short_ref,
            "path": self.path,
            "recoverGeneration": self.original.root.generation,
        })
    }

    fn recover(&self) -> Result<EngramSourceRootResponse, ApiError> {
        self.recover_from(&self.path)
    }

    fn recover_from(&self, path: &FsPath) -> Result<EngramSourceRootResponse, ApiError> {
        let root = &self.original.root;
        self.turn.state.name_or_recover_engram_source_root(
            &self.turn.session_id,
            EngramSourceRootRequest {
                work: root.short_ref.clone(),
                path: Some(Some(path.to_string_lossy().into_owned())),
            },
            Some(root.generation),
        )
    }

    fn assert_restored(&self) {
        let inner = self.turn.state.inner.lock().unwrap();
        let root = &self.original.root;
        assert_eq!(inner.engram_work_source_roots.as_slice(), [root.clone()]);
        assert_eq!(inner.engram_source_root_generation, self.watermark);
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &root.store,
            &root.claim_id,
        )
        .unwrap();
        assert!(journal.pending.is_none());
        let (event, receipt) = journal.confirmed.as_ref().unwrap();
        assert_eq!(event, &self.original);
        assert_eq!(receipt.event, self.receipt_id);
        let history = inner
            .engram_work_naming_history
            .iter()
            .find(|history| history.store == root.store && history.work_id == root.work_id)
            .unwrap();
        assert_eq!(
            history
                .acknowledged_root_binding
                .as_ref()
                .unwrap()
                .selection,
            *root
        );
        assert!(!engram_authority_work_unresolved(
            &inner,
            &root.store,
            &root.work_id
        ));
        assert!(matches!(
            engram_root_capture_locked(&inner, &self.turn.session_id),
            EngramRootCapture::Recorded { generation, workspace_id, .. }
                if generation == root.generation as i64 && workspace_id == root.root
        ));
    }

    fn named_root_bind_requests(&self) -> Vec<Value> {
        self.turn
            .transport
            .requests()
            .into_iter()
            .filter(|request| request.request["operation"] == "named_root_bind")
            .map(|request| request.request)
            .collect()
    }
}

fn active_proof(turn: &EOCheckedTurn, original: &EngramNamedRootEvent) -> Value {
    let guard = turn.transport.named_roots.lock().unwrap();
    let roots = guard.as_ref().unwrap();
    let claim = &original.root.claim_id;
    let binding = &roots.read_bindings[claim];
    let mut latest = roots.latest[claim].clone();
    latest.as_object_mut().unwrap().retain(|name, _| {
        matches!(
            name.as_str(),
            "event" | "position" | "generation" | "kind" | "workspace_id" | "named_at"
        )
    });
    let cut = latest["position"].clone();
    json!({
        "project_id": original.root.store.project_id,
        "work_id": original.root.work_id,
        "run_id": binding.run_id,
        "root_execution_id": binding.root_execution_id,
        "claim_id": claim,
        "run": {"state":"active","generation":roots.run_generations[&binding.run_id]},
        "claim": {"state":"active","holder":turn.session_id,"fence":original.root.claim_fence,
                  "expires_at":"2099-01-01T00:00:00Z"},
        "named_root": {"state":"bound","generation":original.root.generation,
                       "workspace_id":original.root.root,"named_at":original.root.named_at},
        "latest_event": latest,
        "read_cut": cut,
    })
}

#[test]
fn exact_recovery_replays_only_the_durable_original_intent() {
    let fixture = Fixture::new("exact-recover-pending", true);
    let root = fixture.recover().unwrap();
    assert_eq!(root.generation, fixture.original.root.generation);
    fixture.assert_restored();
    let requests = fixture.named_root_bind_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(
        fixture
            .turn
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .seen
            .len(),
        1
    );
}

#[test]
fn exact_recovery_republishes_a_confirmed_selection_without_a_bind() {
    let fixture = Fixture::new("exact-recover-confirmed", false);
    let server = NamingServer::start(fixture.turn.state.clone());
    let bridge = server.bridge(&fixture.turn.session_id);
    let result = bridge.tool_name_source_root(fixture.arguments()).unwrap();
    assert_eq!(result["generation"], fixture.original.root.generation);
    fixture.assert_restored();
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
    let previous_observation = retain_test_observation(&fixture);
    let state = &fixture.turn.state;
    let history = state
        .inner
        .lock()
        .unwrap()
        .engram_work_naming_history
        .clone();
    let repeated = bridge.tool_name_source_root(fixture.arguments()).unwrap();
    assert_eq!(repeated["generation"], fixture.original.root.generation);
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
    assert_eq!(
        state.inner.lock().unwrap().engram_work_naming_history,
        history,
        "a repeated recovery must not prepare or publish a new owner"
    );
    assert_test_observation_unchanged(state, &previous_observation);
}

fn retain_test_observation(fixture: &Fixture) -> TestRunCommandObservation {
    let root = &fixture.original.root;
    let state = &fixture.turn.state;
    state.note_engram_command_started(
        &fixture.turn.session_id,
        &EngramObservationProvenance::Ambient,
        "repeat-recovery-observation",
        Some("node scripts/test-launcher.mjs full"),
        fixture.path.to_str(),
    );
    {
        let mut inner = state.inner.lock().unwrap();
        let binding = engram_root_journal(
            &inner.engram_named_root_journal,
            &root.store,
            &root.claim_id,
        )
        .unwrap()
        .read_binding
        .clone()
        .unwrap();
        let execution = inner
            .test_run_observations
            .values()
            .next()
            .unwrap()
            .execution_id
            .clone();
        inner
            .test_run_observations
            .update(&execution, |row| {
                row.evidence.push(TestRunEvidenceAssociation {
                    store: root.store.clone(),
                    binding,
                    source_basis: EngramExecutionSourceBasis {
                        workspace_id: root.root.clone(),
                        source_revision: String::new(),
                        source_id: None,
                        source_root_generation: Some(root.generation as i64),
                        source_root_state: Some(EngramSourceRootState::Named),
                    },
                    producer_observation_id: "fixture-observation".to_owned(),
                    action_fingerprint: "fixture-action".to_owned(),
                    reported_outcome: EngramExecutionOutcome::Succeeded,
                    verification_record_id: None,
                    checkpoint_id: None,
                    confirmed_cursor: None,
                    lifecycle_read: None,
                });
            })
            .unwrap();
        inner.test_run_observations.get(&execution).unwrap().clone()
    }
}

fn assert_test_observation_unchanged(state: &AppState, previous: &TestRunCommandObservation) {
    let inner = state.inner.lock().unwrap();
    assert_eq!(
        inner.test_run_observations.get(&previous.execution_id),
        Some(previous),
        "exact recovery must preserve the retained test observation"
    );
    assert!(!inner.test_runs.lifecycle_revalidated.contains(&(
        previous.execution_id.clone(),
        previous.evidence[0].producer_observation_id.clone(),
    )));
}

#[test]
fn exact_recovery_refuses_a_superseded_proof_without_revising_test_evidence() {
    for pending in [false, true] {
        let fixture = Fixture::new(&format!("exact-recovery-superseded-{pending}"), pending);
        let previous = retain_test_observation(&fixture);
        let state = fixture.turn.state.clone();
        let transport = fixture.turn.transport.clone();
        let root = fixture.original.root.clone();
        let binding = previous.evidence[0].binding.clone();
        fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
            if boundary == "before_naming_learning_lock" {
                {
                    let mut inner = state.inner.lock().unwrap();
                    inner.test_engram_authority_ack_boundary = None;
                    state
                        .prepare_engram_authority_image_locked(&mut inner, &root.store, &binding)
                        .unwrap();
                }
                let mut model = transport.named_roots.lock().unwrap();
                let proof = model
                    .as_mut()
                    .unwrap()
                    .root_reads
                    .get_mut(&root.claim_id)
                    .unwrap();
                proof["claim"]["fence"] = json!(root.claim_fence + 1);
            }
        }));
        let result = fixture.recover();
        let state = &fixture.turn.state;
        state
            .inner
            .lock()
            .unwrap()
            .test_engram_authority_ack_boundary = None;
        let error = result.unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error
                .message
                .contains("canonical proof changed during owner recovery"),
            "{error:?}"
        );
        assert_test_observation_unchanged(state, &previous);
        let inner = state.inner.lock().unwrap();
        assert!(inner.engram_work_source_roots.is_empty());
        assert_eq!(inner.engram_source_root_generation, fixture.watermark);
    }
}

#[test]
fn exact_recovery_refuses_a_remote_only_bound() {
    let fixture = Fixture::new("exact-recover-remote-only", false);
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        inner.engram_named_root_journal.clear();
        inner.engram_work_naming_history.clear();
        fixture
            .turn
            .state
            .commit_engram_root_locked(&mut inner)
            .unwrap();
    }
    let error = fixture.recover().unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("original local naming intent"));
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
    let inner = fixture.turn.state.inner.lock().unwrap();
    assert_eq!(inner.engram_source_root_generation, fixture.watermark);
    assert!(inner.engram_work_source_roots.is_empty());
    assert!(inner.engram_named_root_journal.is_empty());
}

#[test]
fn exact_recovery_refuses_ended_and_mismatched_authority() {
    for ended in [false, true] {
        let label = format!("exact-recover-refusal-{ended}");
        let fixture = Fixture::new(&label, true);
        let root = &fixture.original.root;
        {
            let mut model = fixture.turn.transport.named_roots.lock().unwrap();
            let proof = model
                .as_mut()
                .unwrap()
                .root_reads
                .get_mut(&root.claim_id)
                .unwrap();
            if ended {
                proof["named_root"] = json!({"state":"none"});
                proof["latest_event"]["kind"] = json!("ended");
            } else {
                proof["claim"]["fence"] = json!(root.claim_fence + 1);
            }
        }
        let error = fixture.recover().unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error
                .message
                .contains("original bound root and its live claim authority")
        );
        assert_eq!(fixture.named_root_bind_requests().len(), 1);
        let inner = fixture.turn.state.inner.lock().unwrap();
        assert_eq!(inner.engram_source_root_generation, fixture.watermark);
        assert!(inner.engram_work_source_roots.is_empty());
        assert_eq!(
            engram_root_journal(
                &inner.engram_named_root_journal,
                &root.store,
                &root.claim_id
            )
            .unwrap()
            .pending
            .as_ref(),
            Some(&fixture.original)
        );
    }
}

#[test]
fn exact_recovery_wrong_worktree_leaves_the_published_root_usable() {
    let fixture = Fixture::new("exact-recover-wrong-worktree", false);
    fixture.recover().unwrap();
    let other = fixture.path.with_file_name("other");
    run_git_test_command(
        &fixture.turn.root,
        &["worktree", "add", "--detach", other.to_str().unwrap()],
    );
    let error = fixture.recover_from(&other).unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error
            .message
            .contains("do not match the original named root")
    );
    fixture.assert_restored();
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
}

#[test]
fn exact_recovery_refuses_after_a_newer_named_generation() {
    let fixture = Fixture::new("exact-recover-newer-generation", false);
    let root = &fixture.original.root;
    let newer = fixture.watermark + 1;
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        inner.engram_source_root_generation = newer;
        let history = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|history| history.store == root.store && history.work_id == root.work_id)
            .unwrap();
        history.known_generation = newer;
        fixture
            .turn
            .state
            .commit_engram_root_locked(&mut inner)
            .unwrap();
    }
    let error = fixture.recover().unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("a newer naming"));
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
    let inner = fixture.turn.state.inner.lock().unwrap();
    assert_eq!(inner.engram_source_root_generation, newer);
    assert!(inner.engram_work_source_roots.is_empty());
}

#[test]
fn exact_recovery_rechecks_the_claim_after_the_selection_write() {
    let fixture = Fixture::new("exact-recover-post-write-fence", false);
    let root = fixture.original.root.clone();
    let transport = fixture.turn.transport.clone();
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
        if boundary == "before_publication" {
            let mut model = transport.named_roots.lock().unwrap();
            let proof = model
                .as_mut()
                .unwrap()
                .root_reads
                .get_mut(&root.claim_id)
                .unwrap();
            proof["claim"]["fence"] = json!(root.claim_fence + 1);
        }
    }));
    let error = fixture.recover().unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error
            .message
            .contains("original bound root and its live claim authority")
    );
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
    assert_eq!(
        fixture
            .turn
            .state
            .engram_root_capture(&fixture.turn.session_id),
        EngramRootCapture::Unconfirmed
    );
}

#[test]
fn exact_recovery_preserves_a_newer_local_observation_that_the_claim_is_unheld() {
    let fixture = Fixture::new("exact-recover-local-unheld", false);
    let state = fixture.turn.state.clone();
    let session = fixture.turn.session_id.clone();
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
        if boundary == "after_exact_recovery_readback" {
            let mut inner = state.inner.lock().unwrap();
            let record = inner.session_mut(&session).unwrap();
            let binding = record.engram.work_binding.clone().unwrap();
            record.engram.mark_work_binding_unheld(&binding);
        }
    }));
    let result = fixture.recover();
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
    let error = result.unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error
            .message
            .contains("authority changed before publication")
    );
    let inner = fixture.turn.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.turn.session_id).unwrap()];
    assert!(record.engram.work_binding.is_some());
    assert!(record.engram.active_cached_work_binding().is_none());
    assert_eq!(
        engram_root_capture_locked(&inner, &fixture.turn.session_id),
        EngramRootCapture::Unconfirmed
    );
}

fn interrupt_exact_recovery(mut fixture: Fixture) -> Fixture {
    let (send, receive) = mpsc::channel();
    let original_writer = std::mem::replace(&mut fixture.turn.state.persist_tx, send);
    let state = fixture.turn.state.clone();
    let session = fixture.turn.session_id.clone();
    let root = fixture.original.root.clone();
    let worker = NamingAuthorityWorker::spawn(&state.persist_tx, move || {
        let result = fixture.recover();
        (fixture, result)
    });
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    loop {
        receive_naming_authority_fence(&receive, &mut batch, &worker);
        let candidate = matches!(
            &batch.pending[0].target,
            PersistFenceTarget::EngramWorkAuthority(image)
                if image.selection.as_ref() == Some(&root) && image.history.transition.as_ref()
                    .is_some_and(|owner| owner.phase != EngramAuthorityPhase::Prepared)
        );
        if candidate {
            assert_eq!(
                state.engram_root_capture(&session),
                EngramRootCapture::Unconfirmed
            );
            assert!(matches!(
                batch.pending[0]
                    .completion
                    .poll_at(batch.pending[0].completion.deadline),
                Some(Err(PersistFenceError::Deadline))
            ));
            state.engram_budget_clock().notify();
            break;
        }
        let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
        persist_delta_with_fences(
            &mut cache,
            state.persistence_path.as_path(),
            &delta,
            &mut batch,
        )
        .unwrap();
    }
    let (mut fixture, result) = worker.join().unwrap();
    assert!(result.unwrap_err().is_enqueued_durability_deadline());
    assert_eq!(
        state.engram_root_capture(&session),
        EngramRootCapture::Unconfirmed
    );
    {
        let inner = state.inner.lock().unwrap();
        assert_eq!(inner.engram_source_root_generation, fixture.watermark);
        assert!(engram_authority_work_unresolved(
            &inner,
            &root.store,
            &root.work_id
        ));
    }
    fixture.turn.state.persist_tx = original_writer;
    fixture
}

#[test]
fn exact_recovery_withholds_credit_until_an_authorized_retry() {
    let fixture = interrupt_exact_recovery(Fixture::new("exact-recover-retry-live", false));
    let recovered = fixture.recover().unwrap();
    assert_eq!(recovered.generation, fixture.original.root.generation);
    fixture.assert_restored();
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
}

#[test]
fn maintenance_readback_does_not_restore_the_missing_local_selection_or_its_credit() {
    let fixture = Fixture::new("exact-recover-maintenance-still-live", true);
    fixture
        .turn
        .record_mut(|record| record.engram.named_root = Some(EngramNamedRootState::None));
    let fixture = interrupt_exact_recovery(fixture);
    let state = &fixture.turn.state;
    let root = &fixture.original.root;
    let attempted = state.recover_engram_authority_work_batch(
        &fixture.turn.session_id,
        Some(&root.work_id),
        ENGRAM_MIN_CALL_TIMEOUT * 3,
        None,
    );
    assert!(attempted.contains(&root.work_id));
    {
        let inner = state.inner.lock().unwrap();
        assert!(inner.engram_work_source_roots.is_empty());
        assert!(!engram_authority_work_unresolved(
            &inner,
            &root.store,
            &root.work_id
        ));
        let record = &inner.sessions[inner.find_session_index(&fixture.turn.session_id).unwrap()];
        assert_eq!(record.engram.named_root, Some(EngramNamedRootState::None));
        assert_eq!(
            engram_root_capture_locked(&inner, &fixture.turn.session_id),
            EngramRootCapture::Unconfirmed,
        );
    }
    assert_eq!(fixture.recover().unwrap().generation, root.generation);
    fixture.assert_restored();
    let requests = fixture.named_root_bind_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
}

#[test]
fn maintenance_cannot_publish_an_interrupted_exact_recovery_after_handoff() {
    let fixture = interrupt_exact_recovery(Fixture::new("exact-recover-retry-lost-fence", false));
    let state = &fixture.turn.state;
    let root = &fixture.original.root;
    {
        let mut model = fixture.turn.transport.named_roots.lock().unwrap();
        let proof = model
            .as_mut()
            .unwrap()
            .root_reads
            .get_mut(&root.claim_id)
            .unwrap();
        proof["claim"]["fence"] = json!(root.claim_fence + 1);
    }
    assert!(
        !state
            .recover_engram_authority_candidate_until(
                &root.store,
                &root.work_id,
                state.engram_budget_clock().now() + ENGRAM_MIN_CALL_TIMEOUT,
            )
            .unwrap()
    );
    assert_eq!(
        state.engram_root_capture(&fixture.turn.session_id),
        EngramRootCapture::Unconfirmed
    );
    let error = fixture.recover().unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert_eq!(fixture.named_root_bind_requests().len(), 1);
    let inner = state.inner.lock().unwrap();
    assert_eq!(inner.engram_source_root_generation, fixture.watermark);
    assert!(inner.engram_work_source_roots.is_empty());
    assert_eq!(
        engram_root_journal(
            &inner.engram_named_root_journal,
            &root.store,
            &root.claim_id
        )
        .unwrap()
        .confirmed
        .as_ref()
        .map(|(event, _)| event),
        Some(&fixture.original)
    );
}
