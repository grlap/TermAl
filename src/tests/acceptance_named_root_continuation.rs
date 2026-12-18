//! Deterministic end-to-end and regression coverage for host-owned one-shot
//! continuation when acceptance evaluation needs a later turn (or closing
//! sighting settlement) in a newly named source root.
use super::*;
use std::sync::OnceLock;

const POLICY_WRITE_REFUSAL: &str = "fixture refused the closing policy write";

fn uuid_control_work_binding(seed: u128, revision: i64) -> EngramControlWorkBinding {
    let base: u128 = 0x01a0_b6c5_4b4f_7b41_9e32_1000_0000_0000;
    EngramControlWorkBinding {
        root_execution_id: Uuid::from_u128(base + seed * 16 + 1).to_string(),
        work_id: Uuid::from_u128(base + seed * 16 + 2).to_string(),
        run_id: Uuid::from_u128(base + seed * 16 + 3).to_string(),
        work_revision: revision,
        claim_id: Uuid::from_u128(base + seed * 16 + 4).to_string(),
        claim_fence: revision.saturating_mul(10),
    }
}

#[derive(Default)]
struct ContinuationPersistControl {
    fail_durability: AtomicBool,
    fail_write_ahead: AtomicBool,
    policy_write_refusal_gate: Mutex<Option<mpsc::Receiver<()>>>,
    write_failure: OnceLock<anyhow::Error>,
    hold_after_write_ahead: AtomicBool,
    write_ahead_persisted: AtomicBool,
    held_delta_tx: Mutex<Option<mpsc::Sender<()>>>,
}

impl ContinuationPersistControl {
    fn attach(state: &mut AppState, progress: mpsc::Sender<()>) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<PersistRequest>();
        state.persist_tx = tx;
        let control = Arc::new(Self::default());
        let worker_control = control.clone();
        let inner = state.inner.clone();
        let path = state.persistence_path.clone();
        let worker = std::thread::Builder::new()
            .name("termal-continuation-persist-test".to_owned())
            .spawn(move || {
                let mut cache = SqlitePersistConnectionCache::new();
                let mut fences = PersistFenceBatch::default();
                let mut watermark = 0;
                while let Ok(request) = rx.recv() {
                    let shutdown =
                        matches!(fences.accept(request), PersistWorkerWaitOutcome::Shutdown);
                    let (shutdown, _) = fences.drain_observed(&rx, shutdown);
                    if shutdown {
                        fences.fail(PersistFenceError::WorkerStopped);
                        break;
                    }
                    let fail_durability = worker_control.fail_durability.load(Ordering::SeqCst);
                    let fail_write_ahead = worker_control.fail_write_ahead.load(Ordering::SeqCst);
                    if fail_durability || fail_write_ahead {
                        // The writer reports that it could not confirm a
                        // queued prompt, or its hand-off record, saved;
                        // every other fence proceeds.
                        let (failed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut fences.pending)
                            .into_iter()
                            .partition(|fence| match fence.target {
                                PersistFenceTarget::QueuedPromptDurability { .. } => {
                                    fail_durability
                                }
                                PersistFenceTarget::PromptDeliveryWriteAhead { .. } => {
                                    fail_write_ahead
                                }
                                _ => false,
                            });
                        fences.pending = kept;
                        for fence in failed {
                            fence.finish(Err(PersistFenceError::Deadline));
                        }
                    }
                    if worker_control.hold_after_write_ahead.load(Ordering::SeqCst)
                        && worker_control.write_ahead_persisted.load(Ordering::SeqCst)
                    {
                        if let Some(tx) = worker_control.held_delta_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        continue;
                    }
                    fences.mark_in_tick();
                    let saw_write_ahead = fences.pending.iter().any(|fence| {
                        matches!(
                            fence.target,
                            PersistFenceTarget::PromptDeliveryWriteAhead { .. }
                        )
                    });
                    let delta = collect_persist_delta_from_shared_state(&inner, watermark);
                    let policy_refusal_gate = {
                        let mut gate = worker_control.policy_write_refusal_gate.lock().unwrap();
                        if gate.is_some()
                            && delta.changed_sessions.iter().any(|row| {
                                row.engram_unadmitted_closing_jobs
                                    .iter()
                                    .any(|job| job.policy.is_some())
                            })
                        {
                            gate.take()
                        } else {
                            None
                        }
                    };
                    let result = if let Some(gate) = policy_refusal_gate {
                        receive(&gate, "waiter ready for the policy write refusal");
                        crate::persist::persist_delta_with_fences_using(&delta, &mut fences, || {
                            Err(anyhow!(POLICY_WRITE_REFUSAL))
                        })
                    } else {
                        persist_delta_with_fences_timed(
                            &mut cache,
                            &path,
                            &delta,
                            &mut fences,
                            &mut PersistTickTimings::default(),
                        )
                    };
                    if let Err(error) = result {
                        fences.fail(PersistFenceError::WriteFailed(format!("{error:#}")));
                        worker_control
                            .write_failure
                            .set(error)
                            .expect("first write failure");
                        let _ = progress.send(());
                        break;
                    }
                    watermark = delta.watermark;
                    if saw_write_ahead {
                        worker_control
                            .write_ahead_persisted
                            .store(true, Ordering::SeqCst);
                    }
                }
            })
            .expect("continuation test persist worker should spawn");
        *state.persist_thread_handle.lock().unwrap() = Some(worker);
        control
    }

    fn arm_hold_after_write_ahead(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        *self.held_delta_tx.lock().unwrap() = Some(tx);
        self.write_ahead_persisted.store(false, Ordering::SeqCst);
        self.hold_after_write_ahead.store(true, Ordering::SeqCst);
        rx
    }
}

struct ContinuationFixture {
    turn: EOCheckedTurn,
    binding: EngramControlWorkBinding,
    work_ref: String,
    project_id: String,
    worker_progress: Mutex<mpsc::Receiver<()>>,
    durability_settled_rx: Mutex<Option<mpsc::Receiver<()>>>,
    persist_control: Arc<ContinuationPersistControl>,
}

impl Drop for ContinuationFixture {
    fn drop(&mut self) {
        self.persist_control
            .hold_after_write_ahead
            .store(false, Ordering::SeqCst);
        if std::thread::panicking() {
            let _ = self.turn.state.persist_tx.send(PersistRequest::Shutdown);
            if let Ok(mut guard) = self.turn.state.persist_thread_handle.lock()
                && let Some(handle) = guard.take()
            {
                let _ = handle.join();
            }
        } else {
            self.turn.state.shutdown_persist_blocking();
        }
    }
}

impl ContinuationFixture {
    fn new(label: &str) -> Self {
        let mut turn = EOCheckedTurn::idle(label, true);
        let (progress_tx, progress_rx) = mpsc::channel();
        let persist_control =
            ContinuationPersistControl::attach(&mut turn.state, progress_tx.clone());
        Self::with_turn(turn, persist_control, progress_tx, progress_rx)
    }

    fn with_turn(
        turn: EOCheckedTurn,
        persist_control: Arc<ContinuationPersistControl>,
        progress_tx: mpsc::Sender<()>,
        progress_rx: mpsc::Receiver<()>,
    ) -> Self {
        let binding = uuid_control_work_binding(1, 1);
        turn.record_mut(|record| {
            record.engram.work_binding = Some(binding.clone());
        });
        turn.transport
            .set_current_work_binding(Some(binding.clone()));
        turn.transport
            .enable_named_roots(&turn.session_id, &binding);
        let session_project_id = turn.record(|record| record.session.project_id.clone());
        let project_id = {
            let mut inner = turn.state.inner.lock().unwrap();
            let project = inner
                .projects
                .iter_mut()
                .find(|project| Some(project.id.as_str()) == session_project_id.as_deref())
                .expect("fixture project exists");
            let engram = project.engram.as_mut().expect("fixture engram settings");
            let project_id = engram
                .authority_store_key
                .as_ref()
                .expect("fixture authority store")
                .project_id
                .clone();
            let database = work_database_path(&turn.root, &project_id);
            fs::create_dir_all(database.parent().unwrap()).unwrap();
            fs::write(&database, "established fixture store").unwrap();
            engram.authority_store_key = Some(EngramAuthorityStoreKey {
                database_path: normalize_user_facing_path(&fs::canonicalize(&database).unwrap()),
                project_id: project_id.clone(),
            });
            project_id
        };
        // Both workers can wake an observation wait. The first write failure
        // remains available even when more observation phases are queued.
        *turn
            .state
            .runtime_observation_lifetime
            .install_hook
            .lock()
            .unwrap() = Some(Arc::new(move |_| {
            let _ = progress_tx.send(());
        }));
        let fixture = Self {
            turn,
            binding,
            work_ref: "w-cont-task".to_owned(),
            project_id,
            worker_progress: Mutex::new(progress_rx),
            durability_settled_rx: Mutex::new(None),
            persist_control,
        };
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim]);
        fixture.turn.acknowledge_unnamed_root();
        fixture
    }

    /// Switches the project's runtime observation, as its settings would.
    fn set_runtime_observation(&self, enabled: bool) {
        let mut inner = self.turn.state.inner.lock().unwrap();
        let index = inner
            .find_session_index(&self.turn.session_id)
            .expect("fixture session");
        let project_id = inner.sessions[index].session.project_id.clone();
        inner
            .projects
            .iter_mut()
            .find(|project| Some(&project.id) == project_id.as_ref())
            .and_then(|project| project.engram.as_mut())
            .expect("fixture engram settings")
            .execution_observability = enabled;
    }

    fn wait_for_queued_durability_settled(&self) {
        if let Some(rx) = self.durability_settled_rx.lock().unwrap().take() {
            phase_sync::receive(&rx, "queued continuation durability settlement");
        }
        self.turn.record(|record| {
            assert!(
                record
                    .queued_prompt_durability_holds
                    .values()
                    .all(|hold| hold.acknowledged),
                "queued continuation durability holds must be acknowledged after settlement"
            );
        });
    }

    fn set_held_claims(&self, items: Vec<EngramHeldClaim>) {
        self.turn
            .transport
            .replace_held_claims([Ok(EngramHeldClaims { items, omitted: 0 })]);
    }

    fn focused_claim(&self) -> EngramHeldClaim {
        EngramHeldClaim {
            work_id: self.binding.work_id.clone(),
            short_ref: self.work_ref.clone(),
            claim_id: self.binding.claim_id.clone(),
            claim_fence: self.binding.claim_fence,
            focused: true,
            control_binding: Some(self.binding.clone()),
        }
    }

    fn store_key(&self) -> EngramAuthorityStoreKey {
        let inner = self.turn.state.inner.lock().unwrap();
        engram_project_for_session_locked(&inner, &self.turn.session_id)
            .and_then(|project| project.engram.as_ref())
            .and_then(|settings| settings.authority_store_key.clone())
            .expect("fixture store key")
    }

    fn pending_observation_report(
        &self,
        turn_ref: &str,
        envelopes: Vec<Value>,
    ) -> EngramRuntimeObservationReport {
        let connection = {
            let inner = self.turn.state.inner.lock().unwrap();
            AppState::engram_source_root_target_locked(&inner, &self.turn.session_id)
                .expect("fixture target")
                .expect("fixture target present")
                .connection
        };
        EngramRuntimeObservationReport {
            host_turn_ref: turn_ref.to_owned(),
            adopted_at: stamp_now(),
            notice_message_id: format!("notice-{turn_ref}"),
            generation: 1,
            version: 1,
            observing_session: self.turn.session_id.clone(),
            connection,
            store: self.store_key(),
            call_timeout_ms: 5_000,
            attempts: 0,
            retry_at: stamp_now(),
            store_wait_notice_posted: false,
            envelopes: envelopes
                .into_iter()
                .map(|request| EngramRuntimeObservationEnvelope {
                    request,
                    delivery: EngramRuntimeObservationDelivery::Pending { last_error: None },
                })
                .collect(),
        }
    }

    fn add_clean_worktree(&self, name: &str) -> PathBuf {
        let dir = self.turn.root.join(".worktrees").join(name);
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        run_git_test_command(
            &self.turn.root,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                name,
                dir.to_str().unwrap(),
            ],
        );
        dir
    }

    /// Names the root. A naming given during a turn queues the host's
    /// continuation itself; its durability settlement is then the one
    /// `wait_for_queued_durability_settled` waits for.
    fn name_root(&self, work_id: &str, path: Option<&FsPath>) -> EngramSourceRootResponse {
        let (tx, rx) = mpsc::channel();
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "released" {
                    let _ = tx.send(());
                }
            }));
        });
        let result = self.turn.state.name_engram_source_root(
            &self.turn.session_id,
            EngramSourceRootRequest {
                work: work_id.to_owned(),
                path: path.map(|path| Some(path.to_string_lossy().into_owned())),
            },
        );
        let consumed =
            TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| slot.borrow_mut().take().is_none());
        if consumed {
            *self.durability_settled_rx.lock().unwrap() = Some(rx);
        }
        result.expect("source-root naming should succeed")
    }

    fn request_evaluation(
        &self,
        work_ref: &str,
        binding: &EngramControlWorkBinding,
        held_json: Value,
    ) -> Result<AcceptanceEvaluationRequestResponse, ApiError> {
        let work_ref_owned = work_ref.to_owned();
        let binding = binding.clone();
        self.turn.state.request_acceptance_evaluation_with_runner(
            &self.turn.session_id,
            RequestAcceptanceEvaluationRequest {
                reuse_delegation_id: None,
                work_ref: work_ref.to_owned(),
                agent: Some(Agent::Codex),
                model: None,
                criterion_evidence: Vec::new(),
                retired_check_dispositions: Vec::new(),
                rejected_check_disposition: None,
            },
            move |_connection, args, _timeout| {
                if args.iter().any(|arg| arg == "inspect") {
                    Ok(json!({
                        "status": {
                            "work": {
                                "short_ref": work_ref_owned,
                                "revision": binding.work_revision,
                                "work_id": binding.work_id,
                                "active_run_id": binding.run_id
                            }
                        },
                        "run": {
                            "work_id": binding.work_id,
                            "run_id": binding.run_id,
                            "root_execution_id": binding.root_execution_id,
                            "generation": 1
                        },
                        "control_binding": null
                    }))
                } else if args.first().map(String::as_str) == Some("control-policy") {
                    Ok(json!({
                        "policy": "p1",
                        "acceptance_evaluation": {
                            "allowed_modes": ["independent_session"]
                        }
                    }))
                } else if args.iter().any(|arg| arg == "held") {
                    Ok(held_json.clone())
                } else if args.iter().any(|arg| arg == "--full") {
                    Ok(json!({
                        "work": {
                            "short_ref": work_ref_owned,
                            "title": "Verify named-root continuation",
                            "outcome": "Acceptance runs on the observed root.",
                            "revision": binding.work_revision,
                            "acceptance": ["The route passes on the observed root"]
                        }
                    }))
                } else {
                    Ok(json!({
                        "acceptance_basis": binding.work_revision,
                        "evidence_basis": 42,
                        "status": {
                            "work": {
                                "short_ref": work_ref_owned,
                                "title": "Verify named-root continuation",
                                "outcome": "Acceptance runs on the observed root.",
                                "acceptance": ["The route passes on the observed root"],
                                "kind": "task",
                                "priority": 1,
                                "lifecycle": "open"
                            },
                            "availability": "held"
                        },
                        "notes": [
                            {
                                "locator": "aaaaaaaa1111",
                                "kind": "note",
                                "family": "notes",
                                "body_bytes": 12,
                                "by": "greg/codex",
                                "created_at": "2026-12-04T00:00:00Z",
                                "non_holder": false,
                                "summary": "Prepared clean worktree"
                            }
                        ],
                        "notes_omitted": 0
                    }))
                }
            },
        )
    }

    fn held_json_for(claims: &[EngramHeldClaim]) -> Value {
        json!({
            "items": claims.iter().map(|claim| json!({
                "work_id": claim.work_id,
                "short_ref": claim.short_ref,
                "claim_id": claim.claim_id,
                "claim_fence": claim.claim_fence,
                "focused": claim.focused,
                "control_binding": claim.control_binding,
            })).collect::<Vec<_>>(),
            "omitted": 0
        })
    }

    fn sighting_reply(
        &self,
        binding: &EngramControlWorkBinding,
        root: &str,
        generation: u64,
        sighting: Value,
    ) -> Value {
        json!({
            "schema_version": 1,
            "project_id": self.project_id,
            "work_id": binding.work_id,
            "run_id": binding.run_id,
            "read_cut": 42,
            "head_cut": 42,
            "current_binding": "fixture-named-event",
            "binding_changed": false,
            "root": {
                "state": "bound",
                "workspace_id": root,
                "generation": generation,
                "binding_event": "fixture-named-event",
                "binding_position": 1,
                "sighting": sighting,
            }
        })
    }

    fn present_sighting_from_observed(observed: &Value) -> Value {
        Self::present_sighting(&observed["occurrence"]["source_basis"]["source_id"])
    }

    fn present_sighting(source_id: &Value) -> Value {
        json!({
            "state": "present",
            "record": "fixture-observed-sighting",
            "position": 2,
            "source_id_summary": {
                "commit": source_id["commit"],
                "tree": source_id["tree"],
                "changes": 0,
                "submodules": 0
            }
        })
    }

    fn refuse_evaluation(
        &self,
        work_ref: &str,
        binding: &EngramControlWorkBinding,
        held_json: Value,
        case: &str,
    ) -> ApiError {
        let (tx, rx) = mpsc::channel();
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "released" {
                    let _ = tx.send(());
                }
            }));
        });
        let result = self.request_evaluation(work_ref, binding, held_json);
        let consumed =
            TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| slot.borrow_mut().take().is_none());
        if consumed {
            *self.durability_settled_rx.lock().unwrap() = Some(rx);
        }
        match result {
            Err(error) => error,
            Ok(_) => panic!("{case}: expected refusal, got Ok"),
        }
    }

    fn receive_next_prompt(&self, phase: &str) -> CodexPromptCommand {
        match receive(&self.turn._runtime_rx.lock().unwrap(), phase) {
            CodexRuntimeCommand::Prompt {
                session_id,
                command,
            } => {
                assert_eq!(session_id, self.turn.session_id);
                command
            }
            _ => panic!("{phase}: expected provider prompt"),
        }
    }

    fn assert_no_provider_prompt_dispatched(&self) {
        let rx = self.turn._runtime_rx.lock().unwrap();
        assert!(
            matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "no provider prompt should have been dispatched"
        );
    }

    fn wait_for_turn_report_settled(&self, turn_ref: &str) -> Vec<Value> {
        self.wait_for_worker("turn report settlement", || {
            self.turn.record(|record| {
                if engram_turn_observation_delivery_pending(record, turn_ref) {
                    return None;
                }
                Some(
                    record
                        .engram
                        .unadmitted_reports
                        .iter()
                        .find(|report| report.host_turn_ref == turn_ref)
                        .map(|report| {
                            report
                                .envelopes
                                .iter()
                                .map(|envelope| envelope.request.clone())
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                )
            })
        })
        .unwrap_or_else(|error| panic!("persisting turn report {turn_ref} failed: {error:#}"))
    }

    fn wait_for_idle_worker(&self) {
        self.wait_for_worker("observation worker becoming idle", || {
            self.turn.record(|record| {
                (!record.engram.unadmitted_worker_running
                    && record
                        .engram
                        .unadmitted_closing_jobs
                        .iter()
                        .all(|job| job.terminal_failure.is_some())
                    && record
                        .engram
                        .unadmitted_reports
                        .iter()
                        .all(EngramRuntimeObservationReport::is_settled))
                .then_some(())
            })
        })
        .unwrap_or_else(|error| panic!("persisting observation worker state failed: {error:#}"));
    }

    fn wait_for_worker<T>(
        &self,
        phase: &str,
        mut ready: impl FnMut() -> Option<T>,
    ) -> Result<T, &anyhow::Error> {
        let rx = self.worker_progress.lock().unwrap();
        loop {
            if let Some(error) = self.persist_control.write_failure.get() {
                return Err(error);
            }
            if let Some(value) = ready() {
                return self
                    .persist_control
                    .write_failure
                    .get()
                    .map_or(Ok(value), Err);
            }
            receive(&rx, phase);
        }
    }

    fn sighting_read_count(&self) -> usize {
        self.turn
            .transport
            .requests()
            .into_iter()
            .filter(|recorded| recorded.request["operation"] == "named_root_sighting_read")
            .count()
    }
}

#[test]
fn a_closing_policy_write_failure_reaches_observation_waiters_after_ack() {
    let fixture = ContinuationFixture::new("closing-policy-write-failure");
    let observer = &fixture.turn.state.runtime_observation_lifetime;
    let observer_progress = observer.install_hook.lock().unwrap().take().unwrap();
    fixture.turn.begin("Name a root before closing this turn.");
    let worktree = fixture.add_clean_worktree("wt-policy-write-failure");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    let prompt_id = fixture.turn.record(|record| {
        record
            .engram
            .named_root_continuations
            .iter()
            .find(|(_, continuation)| continuation.generation == named.generation)
            .map(|(id, _)| id.clone())
            .expect("naming queued a continuation for the new root")
    });
    fixture.wait_for_queued_durability_settled();
    fixture.turn.record(|record| {
        assert!(
            record
                .queued_prompt_durability_holds
                .get(&prompt_id)
                .is_some_and(|hold| hold.acknowledged),
            "the named continuation must still be queued with its ACK"
        );
    });
    // Discard any progress queued during construction. With the observer
    // disconnected, only the writer can wake the wait below.
    fixture
        .worker_progress
        .lock()
        .unwrap()
        .try_iter()
        .for_each(drop);
    let (release_policy_write, policy_gate) = mpsc::channel();
    *fixture
        .persist_control
        .policy_write_refusal_gate
        .lock()
        .unwrap() = Some(policy_gate);
    fixture.turn.end();

    let mut release_policy_write = Some(release_policy_write);
    let error = fixture
        .wait_for_worker("closing policy write refusal", || {
            // The waiter has already checked that no write error is set.
            if let Some(release) = release_policy_write.take() {
                release.send(()).expect("release the policy write gate");
            }
            None::<()>
        })
        .expect_err("the refused policy write must wake the waiter without another delta");
    assert_eq!(error.to_string(), POLICY_WRITE_REFUSAL);

    *observer.install_hook.lock().unwrap() = Some(observer_progress);
    observer.observe("retry_inspected");
    observer.observe("claimed");
    let repeated = fixture
        .wait_for_worker("later observation progress", || Some(()))
        .expect_err("observer phases cannot clear a failed persist tick");
    assert!(std::ptr::eq(error, repeated));
}

#[test]
fn real_naming_turn_pending_advances_through_host_continuation_and_admits_evaluation_after_sighting()
 {
    let fixture = ContinuationFixture::new("e2e-named-root-continuation");
    let claim = fixture.focused_claim();
    fixture.set_held_claims(vec![claim.clone()]);

    // Turn 1 opens in the session workdir before the named root exists.
    fixture.turn.begin("Initial turn before naming worktree.");
    let turn1_ref = observed_turn_ref(&fixture.turn);

    // Name a clean linked worktree mid-Turn 1 through the real naming path.
    let worktree = fixture.add_clean_worktree("wt-clean-e2e");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    let named_root = named.root.clone().expect("named root path");
    assert!(named.generation > 0);
    assert!(
        named.notice.contains("queued a one-shot host continuation"),
        "{}",
        named.notice
    );

    // Same-turn acceptance request hits 409 named_root_turn_pending, starts no
    // evaluator, makes zero sighting reads, and finds the ONE host continuation
    // the naming queued.
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    let first_error = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json.clone(),
        "same-turn evaluation must refuse with named_root_turn_pending",
    );
    assert_eq!(
        first_error.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending),
        "unexpected refusal: {}",
        first_error.message
    );
    assert_eq!(first_error.status, StatusCode::CONFLICT);
    assert!(
        first_error.message.contains("(named_root_turn_pending)")
            && first_error.message.contains("already queued"),
        "{}",
        first_error.message
    );
    assert_eq!(fixture.sighting_read_count(), 0);
    assert!(
        fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .delegations
            .is_empty()
    );
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(
            record.queued_prompts[0].source,
            QueuedPromptSource::Orchestrator
        );
        let cont = record
            .engram
            .named_root_continuations
            .get(&record.queued_prompts[0].pending_prompt.id)
            .expect("continuation metadata matches queued prompt");
        assert_eq!(cont.kind, EngramNamedRootContinuationKind::OpenNamedRoot);
        assert_eq!(cont.generation, named.generation);
        assert_eq!(cont.claim_id, fixture.binding.claim_id);
        assert_eq!(cont.wait_for_turn_ref.as_deref(), Some(turn1_ref.as_str()));
    });

    // Retrying in the same turn must not create a duplicate continuation.
    let retry_error = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json.clone(),
        "same-turn retry must still refuse before sighting",
    );
    assert_eq!(
        retry_error.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending)
    );
    assert!(
        retry_error.message.contains("already queued"),
        "{}",
        retry_error.message
    );
    fixture.turn.record(|record| {
        assert_eq!(
            record.queued_prompts.len(),
            1,
            "retries must not create duplicate continuations"
        );
        assert_eq!(record.engram.named_root_continuations.len(), 1);
    });

    // End Turn 1 with NO manual user prompt, NO mailbox relay, and NO sleep.
    // TermAl settles Turn 1's closing source_sighting for the named root and
    // automatically advances into Turn 2 with the host-owned continuation.
    fixture.turn.end();
    let turn1_requests = fixture.wait_for_turn_report_settled(&turn1_ref);
    let sighting_request = turn1_requests
        .iter()
        .find(|request| request["occurrence"]["kind"] == "source_sighting")
        .unwrap_or_else(|| {
            panic!(
                "Turn 1 close must emit a real measured source_sighting for the named root: {turn1_requests:#?}"
            )
        });
    assert_eq!(
        sighting_request["occurrence"]["source_basis"]["workspace_id"],
        named_root
    );
    assert_eq!(
        sighting_request["occurrence"]["source_basis"]["source_root_generation"],
        named.generation
    );
    assert_eq!(
        sighting_request["occurrence"]["source_basis"]["source_root_state"],
        "named"
    );

    let next_prompt = fixture.receive_next_prompt("host-owned named-root continuation");
    assert!(
        next_prompt.prompt.contains(&fixture.work_ref)
            && next_prompt.prompt.contains("termal_evaluate_acceptance"),
        "{}",
        next_prompt.prompt
    );
    fixture.turn.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Active);
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Turn 2 opened with an observed root");
        assert_eq!(opening.binding.claim_id, fixture.binding.claim_id);
        let source_root = opening.source_root.as_ref().expect("Turn 2 source root");
        assert_eq!(source_root.root, named_root);
        assert_eq!(source_root.generation, named.generation);
    });

    // Script Engram's sighting read from the real Turn 1 source_sighting and
    // request acceptance evaluation through the normal entry point in Turn 2.
    let reply = fixture.sighting_reply(
        &fixture.binding,
        &named_root,
        named.generation,
        ContinuationFixture::present_sighting_from_observed(sighting_request),
    );
    fixture.turn.transport.script_sighting_reads([Ok(reply)]);
    let admitted = fixture
        .request_evaluation(&fixture.work_ref, &fixture.binding, held_json)
        .expect("evaluation in Turn 2 should be admitted on the observed root");
    assert!(matches!(
        admitted,
        AcceptanceEvaluationRequestResponse::Spawned { .. }
    ));
    assert_eq!(fixture.sighting_read_count(), 1);
    let inner = fixture.turn.state.inner.lock().unwrap();
    assert_eq!(inner.delegations.len(), 1);
    let eval_target = inner.delegations[0]
        .acceptance_evaluation
        .as_ref()
        .expect("spawned acceptance evaluation target");
    assert_eq!(
        eval_target
            .source_root
            .as_ref()
            .map(|root| root.root.as_str()),
        Some(named_root.as_str())
    );
    assert_eq!(
        eval_target
            .source_root
            .as_ref()
            .map(|root| root.claim_id.as_str()),
        Some(fixture.binding.claim_id.as_str())
    );
}

// test_app_state seeds a SQLite file and its disconnected channel makes
// commits write synchronously. Start with only a channel, as in the private
// live-channel fixture in persist.rs. No SQLite seed, writer or final flush.
fn claim_switch_queue_state() -> (AppState, mpsc::Receiver<PersistRequest>) {
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let test_temp_root = Arc::new(TestTempRoot::create("termal-claim-queue"));
    let default_workdir = test_temp_root.path().to_string_lossy().into_owned();
    let persistence_path = test_temp_root.path().join("termal.sqlite");
    let mailbox_store = Arc::new(MailboxStore::disabled_for_tests());
    let coordination_board_store = Arc::new(CoordinationBoardStore::disabled_for_tests());
    let persist_observer = Arc::new(PersistObserver::default());
    let mut inner = StateInner::new();
    inner.engram_host_adapter = Arc::new(EngramHostAdapter::new(
        engram_host_workdir(&persistence_path).unwrap(),
    ));
    persist_observer.attach_state_inner(&mut inner);
    let delegation_inventory_ready = Arc::new(std::sync::atomic::AtomicBool::new(
        inner.delegation_inventory_complete(),
    ));
    let state = AppState {
        server_instance_id: Uuid::new_v4().to_string(),
        federation_peer_handles: FederationPeerHandles::default(),
        host_utilization: Arc::default(),
        federation_executor_wake_signal: Arc::default(),
        test_run_phase_traces: TestRunPhaseTraces::default(),
        default_workdir: default_workdir.clone(),
        local_http_base_url: Arc::default(),
        persistence_path: Arc::new(persistence_path),
        mailbox_store,
        coordination_board_store,
        orchestrator_templates_path: Arc::new(test_temp_root.path().join("orchestrators.json")),
        orchestrator_templates_lock: Arc::default(),
        engram_carried_poll_lock: Arc::default(),
        runtime_retry_slots: RuntimeRetrySlots::default(),
        state_broadcast_senders: StateBroadcastSenders {
            stream_events: broadcast::channel(16).0,
            native_stream_events: broadcast::channel(16).0,
            legacy_state_subscribers: Arc::default(),
            native_only_subscribers: Arc::default(),
            full_state_request_generation: Arc::default(),
            diff_counters: Arc::default(),
            state_events: broadcast::channel(16).0,
            delta_events: broadcast::channel(16).0,
            state_diff_events: broadcast::channel(16).0,
        },
        file_events: broadcast::channel(16).0,
        file_events_revision: Arc::new(AtomicU64::new(0)),
        persist_tx,
        persist_observer,
        persist_thread_handle: Arc::default(),
        persist_worker_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        shutdown_signal_tx: Arc::new(tokio::sync::watch::channel(false).0),
        runtime_observation_lifetime: Arc::default(),
        persist_settlement_lifetime: Arc::default(),
        capture_lifetime: Arc::new(CaptureLifetime::with_test_root(Some(
            test_temp_root.clone(),
        ))),
        state_broadcast_mailbox: None,
        state_broadcast_worker: None,
        telegram_relay_runtime: Arc::new(Mutex::new(TelegramRelayRuntime::default())),
        shared_codex_runtime: Arc::default(),
        shared_codex_read_only_runtime: Arc::default(),
        shared_codex_workspace_write_runtime: Arc::default(),
        owned_codex_servers: OwnedCodexServerRegistry::default(),
        codex_account: Arc::default(),
        codex_token_usage: Arc::default(),
        shared_codex_exit_claims: Arc::default(),
        agent_runtime_spawning_enabled: false,
        test_acp_runtime_overrides: Arc::default(),
        test_agent_setup_failures: Arc::default(),
        test_federation_durability_clock: EngramBudgetClock::Real,
        agent_readiness_cache: Arc::new(RwLock::new(fresh_agent_readiness_cache(&default_workdir))),
        agent_readiness_refresh_lock: Arc::default(),
        remote_registry: test_remote_registry(),
        remote_sse_fallback_resynced_revision: Arc::default(),
        remote_delta_replay_cache: Arc::new(Mutex::new(RemoteDeltaReplayCache::default())),
        remote_delta_hydrations_in_flight: Arc::default(),
        remote_lifecycle_actions_in_flight: Arc::default(),
        terminal_local_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
            TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT,
        )),
        terminal_remote_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
            TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT,
        )),
        acceptance_evaluation_submit_permits: Arc::new(tokio::sync::Semaphore::new(
            ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY,
        )),
        stopping_orchestrator_ids: Arc::default(),
        stopping_orchestrator_session_ids: Arc::default(),
        delegation_inventory_ready,
        inner: Arc::new(StateMutex::new(inner)),
        test_temp_root: Some(test_temp_root),
    };
    (state, persist_rx)
}

fn claim_switch_queue_fixture(state: AppState) -> ContinuationFixture {
    use super::super::turn_checks::owner_sources::EOOwnerSources;
    use crate::tests::engram_source_owner::{
        source_owner_fixture_binary, source_owner_output, source_owner_reply,
    };

    state.select_test_scripted_engram_budget_clock();
    let (runtime, rx, _process) = test_shared_codex_runtime("claim-queue");
    install_single_wire_codex_fixture(&state, Some(runtime));
    let temp = state.test_temp_root.as_ref().unwrap().path();
    let root = temp.join("project");
    fs::create_dir(&root).unwrap();
    init_git_document_test_repo(&root);
    run_git_test_command(
        &root,
        &["commit", "--quiet", "--allow-empty", "-m", "fixture"],
    );
    let project = {
        let mut inner = state.inner.lock().unwrap();
        inner
            .create_project(
                None,
                resolve_project_root_path(&root.to_string_lossy()).unwrap(),
                default_local_remote_id(),
            )
            .id
    };
    let session = create_test_project_session(&state, Agent::Codex, &project, &root);
    let project_id = "github.com/example/source-root";
    fs::write(root.join(".engram-project"), project_id).unwrap();
    let sources = EOOwnerSources::default();
    let binary = source_owner_fixture_binary(temp);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.engram_declared_project_ids.insert(project.clone());
        inner
            .engram_declaration_checked_project_ids
            .insert(project.clone());
        let project = inner.projects.iter_mut().find(|p| p.id == project).unwrap();
        project.engram = Some(EngramProjectSettings {
            acceptance_evaluation: None,
            enabled: true,
            execution_observability: true,
            binary_path: Some(binary.to_string_lossy().into_owned()),
            home: Some(root.to_string_lossy().into_owned()),
            authority_store_key: Some(EngramAuthorityStoreKey {
                database_path: root.join("engram.db"),
                project_id: project_id.to_owned(),
            }),
            deadline_ms: Some(250),
        });
        let replies = sources.clone();
        inner.test_observation_source_owner = Some(Arc::new(move |_, _, args, _, _| {
            if args[0] == "--version" {
                return Ok(source_owner_reply(args));
            }
            Ok(source_owner_output(
                0,
                serde_json::to_vec(&replies.envelope(FsPath::new(&args[2]))).unwrap(),
            ))
        }));
        inner
            .session_mut(&session)
            .unwrap()
            .engram
            .context_nudge_pending = false;
    }
    let transport = ScriptedEngramControlTransport::new([]);
    transport.enable_named_roots(&session, &uuid_control_work_binding(1, 1));
    transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .work_session_read_reply = Some(Ok(json!({
        "project_id":project_id, "session_id":session, "work_session":true, "capabilities":["host_work_v1"],
    })));
    state.install_control_test_transport(transport.clone());
    let turn = EOCheckedTurn::from_session(
        state,
        session,
        root,
        transport,
        Arc::new(Mutex::new(rx)),
        sources,
    );
    let (tx, rx) = mpsc::channel();
    ContinuationFixture::with_turn(turn, Arc::default(), tx, rx)
}

fn claim_b() -> (EngramControlWorkBinding, EngramHeldClaim) {
    let binding_b = uuid_control_work_binding(2, 1);
    let claim_b = EngramHeldClaim {
        work_id: binding_b.work_id.clone(),
        short_ref: "w-cont-b".to_owned(),
        claim_id: binding_b.claim_id.clone(),
        claim_fence: binding_b.claim_fence,
        focused: true,
        control_binding: Some(binding_b.clone()),
    };
    (binding_b, claim_b)
}

fn hold_b(fixture: &ContinuationFixture, claim_b: &EngramHeldClaim) -> Value {
    let mut claim_a = fixture.focused_claim();
    claim_a.focused = false;
    let claims = vec![claim_b.clone(), claim_a];
    fixture.set_held_claims(claims.clone());
    ContinuationFixture::held_json_for(&claims)
}

fn assert_open_b_queued(
    fixture: &ContinuationFixture,
    binding_b: &EngramControlWorkBinding,
    held_b_json: &Value,
    generation: u64,
) -> String {
    let err1 = fixture.refuse_evaluation(
        "w-cont-b",
        binding_b,
        held_b_json.clone(),
        "Turn 1 must refuse Claim B before a turn opens in root B",
    );
    assert_eq!(
        err1.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending),
        "unexpected refusal: {}",
        err1.message
    );
    fixture.wait_for_queued_durability_settled();
    fixture.turn.record(|record| {
        assert_eq!(record.engram.named_root_continuations.len(), 1);
        assert_eq!(record.queued_prompts.len(), 1);
        let cont = record
            .engram
            .named_root_continuations
            .get(&record.queued_prompts[0].pending_prompt.id)
            .unwrap();
        assert_eq!(cont.kind, EngramNamedRootContinuationKind::OpenNamedRoot);
        assert_eq!(cont.claim_id, binding_b.claim_id);
        assert_eq!(cont.generation, generation);
        assert_eq!(cont.wait_for_turn_ref, None);
        let id = &record.queued_prompts[0].pending_prompt.id;
        assert!(record.queued_prompt_durability_holds[id].acknowledged);
        id.clone()
    })
}

fn assert_opened_b(
    fixture: &ContinuationFixture,
    binding_b: &EngramControlWorkBinding,
    named_b: &EngramSourceRootResponse,
    id: &str,
) {
    let prompt = fixture.receive_next_prompt("B opens in its named worktree");
    assert_eq!(prompt.delivery_receipt.unwrap().prompt_id, id);
    fixture.turn.record(|record| {
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Turn 2 opened in Claim B");
        assert_eq!(&opening.binding, binding_b);
        let root = opening.source_root.as_ref().unwrap();
        assert_eq!(&root.root, named_b.root.as_ref().unwrap());
        assert_eq!(root.generation, named_b.generation);
    });
}

#[test]
fn claim_switch_naming_closes_a_then_reports_the_bound_source_for_b() {
    let fixture = ContinuationFixture::new("claim-switch-closing");
    let (binding_b, claim_b) = claim_b();
    fixture.turn.transport.register_named_root_run(&binding_b);
    fixture.turn.begin("Turn 1 under claim A.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let held = hold_b(&fixture, &claim_b);
    let worktree_b = fixture.add_clean_worktree("wt-claim-b");
    // The two clean worktrees otherwise have the same fixture identity.
    let mut source_b = fixture.turn.sources.get(&worktree_b);
    source_b.commit = "c".repeat(40);
    source_b.tree = "d".repeat(40);
    fixture.turn.set_source_id(&worktree_b, source_b.clone());
    let named_b = fixture.name_root(&binding_b.work_id, Some(&worktree_b));
    let id = assert_open_b_queued(&fixture, &binding_b, &held, named_b.generation);
    // Park the observation worker after A's report replaces its closing job
    // but before the worker can confirm that report by reading it from SQLite.
    // A buffered provider prompt would otherwise hide an early dispatch of B.
    let observer = &fixture.turn.state.runtime_observation_lifetime;
    let progress = observer.install_hook.lock().unwrap().take().unwrap();
    let release = phase_sync::ReleaseGateOnDrop::new();
    let gate = release.gate();
    let (arrived, waiting) = mpsc::channel();
    let inner = fixture.turn.state.inner.clone();
    let session = fixture.turn.session_id.clone();
    let closing_a = turn1_ref.clone();
    *observer.install_hook.lock().unwrap() = Some(Arc::new(move |phase| {
        if phase != "retry_claimed" {
            return;
        }
        let has_report = {
            let state = inner.lock().unwrap();
            let index = state.find_session_index(&session).unwrap();
            state.sessions[index]
                .engram
                .unadmitted_reports
                .iter()
                .any(|report| report.host_turn_ref == closing_a)
        };
        if has_report {
            arrived.send(()).unwrap();
            phase_sync::wait_for_gate(&gate, true);
        }
    }));
    fixture.turn.end();
    receive(&waiting, "A's closing report awaits durable readback");
    *observer.install_hook.lock().unwrap() = Some(progress);
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].pending_prompt.id, id);
        assert!(
            engram_named_predecessor_status(record, &turn1_ref)
                .unwrap()
                .pending
        );
    });
    fixture.assert_no_provider_prompt_dispatched();
    release.release();
    let turn1_requests = fixture.wait_for_turn_report_settled(&turn1_ref);
    let close_a = turn1_requests
        .iter()
        .find(|request| request["occurrence"]["kind"] == "unadmitted_turn")
        .expect("A's closing observation was retained");
    assert_eq!(close_a["occurrence"]["host_turn_ref"], turn1_ref);
    assert_eq!(close_a["binding"], json!(fixture.binding));
    assert_opened_b(&fixture, &binding_b, &named_b, &id);
    let turn2_ref = observed_turn_ref(&fixture.turn);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(binding_b.clone()));
    fixture
        .turn
        .transport
        .enable_named_roots(&fixture.turn.session_id, &binding_b);
    fixture.turn.end();
    let turn2_requests = fixture.wait_for_turn_report_settled(&turn2_ref);
    let sighting_b = turn2_requests
        .iter()
        .find(|request| request["occurrence"]["kind"] == "source_sighting")
        .unwrap_or_else(|| {
            panic!("Turn 2 close must emit a source_sighting for Claim B: {turn2_requests:#?}")
        });
    fixture.turn.record(|record| {
        let envelope = record
            .engram
            .unadmitted_reports
            .iter()
            .find(|report| report.host_turn_ref == turn2_ref)
            .unwrap()
            .envelopes
            .iter()
            .find(|item| &item.request == sighting_b)
            .unwrap();
        assert!(
            matches!(&envelope.delivery, EngramRuntimeObservationDelivery::Recorded { receipt }
            if receipt["accounting"]["kind"] == "sighting"),
            "{:?}",
            envelope.delivery
        );
    });
    assert_eq!(sighting_b["binding"], json!(binding_b));
    let basis = &sighting_b["occurrence"]["source_basis"];
    assert_eq!(basis["source_root_state"], "named");
    assert_eq!(
        basis["workspace_id"],
        named_b.root.as_ref().unwrap().as_str()
    );
    assert_eq!(basis["source_root_generation"], named_b.generation);
    assert_eq!(basis["source_id"], json!(source_b));
}

// The integration case owns the durable predecessor read. Supply its output
// here, leaving selection validation, opening and dispatch to the host.
fn stage_acknowledged_b(
    fixture: &ContinuationFixture,
    binding_b: &EngramControlWorkBinding,
    claim_b: &EngramHeldClaim,
) -> EngramSourceRootResponse {
    let turn = &fixture.turn;
    let tree = fixture.add_clean_worktree("wt-queue");
    let previous_root = turn.record_mut(|record| {
        record.engram.set_confirmed_work_binding(binding_b.clone());
        record.engram.named_root.take()
    });
    turn.transport
        .set_current_work_binding(Some(binding_b.clone()));
    turn.transport
        .enable_named_roots(&turn.session_id, binding_b);
    fixture.set_held_claims(vec![claim_b.clone()]);
    let named = fixture.name_root(&binding_b.work_id, Some(&tree));
    let root = turn.record_mut(|record| {
        record
            .engram
            .set_confirmed_work_binding(fixture.binding.clone());
        std::mem::replace(&mut record.engram.named_root, previous_root).expect("bound root B")
    });
    turn.transport
        .set_current_work_binding(Some(fixture.binding.clone()));
    turn.transport
        .enable_named_roots(&turn.session_id, &fixture.binding);
    fixture.set_held_claims(vec![fixture.focused_claim()]);
    turn.begin("Turn under claim A");
    let store = fixture.store_key();
    let mut inner = turn.state.inner.lock().unwrap();
    let connection = AppState::engram_source_root_target_locked(&inner, &turn.session_id)
        .unwrap()
        .unwrap()
        .connection;
    let entry = engram_work_source_root_for_claim(
        &inner.engram_work_source_roots,
        &store,
        &binding_b.work_id,
        &binding_b.claim_id,
    )
    .unwrap()
    .clone();
    let record = inner.session_mut(&turn.session_id).unwrap();
    let named_turn_ref = record.engram.observed_turn_ref().unwrap().to_owned();
    record_engram_root_named_in_turn(
        &mut record.engram,
        &entry,
        EngramNamedRootKind::Bound,
        Some(named_turn_ref.clone()),
    );
    record.engram.pending_naming_selection = Some(EngramPendingNamingSelection {
        store,
        connection,
        previous: record.engram.work_binding.clone(),
        previous_root: record.engram.named_root.clone(),
        binding: binding_b.clone(),
        root,
        named_in_generation: record.active_turn_generation,
        named_turn_ref: Some(named_turn_ref),
        predecessors: Vec::new(),
        applied_in_generation: None,
    });
    named
}

// Supply a settled observation boundary. Never clear a continuation's wait
// or select a queue head here. The normal terminal path drains the queue.
fn finish_queue_turn(turn: &EOCheckedTurn) {
    turn.record_mut(|record| {
        record
            .engram
            .unadmitted_active_turn
            .take()
            .expect("active turn");
        assert!(record.engram.unadmitted_closing_jobs.is_empty());
    });
    turn.end();
}

#[test]
fn claim_switch_naming_preserves_fifo_coalesces_retries_and_never_loops() {
    let (state, requests) = claim_switch_queue_state();
    let path = state.persistence_path.clone();
    let _keep_root_until_assertion = state.test_temp_root.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while let Ok(request) = requests.recv() {
                match request {
                    PersistRequest::Fence(fence) => fence.finish(Ok(())),
                    PersistRequest::Shutdown => break,
                    PersistRequest::Delta => {}
                }
            }
        });
        let fixture = claim_switch_queue_fixture(state);
        assert!(
            fixture
                .turn
                .state
                .persist_thread_handle
                .lock()
                .unwrap()
                .is_none()
        );
        check_claim_switch_queue(&fixture);
        fixture.turn.state.trigger_shutdown_signal();
        fixture.turn.state.shutdown_persist_blocking();
        fixture
            .turn
            .state
            .persist_tx
            .send(PersistRequest::Shutdown)
            .unwrap();
    });
    assert!(
        !path.try_exists().unwrap(),
        "logic must not create a SQLite store"
    );
}

fn check_claim_switch_queue(fixture: &ContinuationFixture) {
    let (binding_b, claim_b) = claim_b();
    let work_ref_b = claim_b.short_ref.clone();
    let named_b = stage_acknowledged_b(fixture, &binding_b, &claim_b);
    let root_b = named_b.root.clone().unwrap();
    let held_b_json = hold_b(fixture, &claim_b);
    let open_id = assert_open_b_queued(fixture, &binding_b, &held_b_json, named_b.generation);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(binding_b.clone()));
    fixture
        .turn
        .transport
        .enable_named_roots(&fixture.turn.session_id, &binding_b);
    finish_queue_turn(&fixture.turn);
    assert_opened_b(fixture, &binding_b, &named_b, &open_id);
    let turn2_ref = observed_turn_ref(&fixture.turn);
    // Queue an older FIFO prompt ahead of SettleSighting so we prove BOTH
    // same-turn deduplication AND cross-turn pending deduplication while an
    // intervening FIFO turn runs in the same named root.
    let queued_older = fixture
        .turn
        .state
        .dispatch_turn(
            &fixture.turn.session_id,
            SendMessageRequest {
                text: "Older FIFO prompt ahead of SettleSighting.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("older FIFO prompt queues behind active Turn 2");
    assert!(matches!(queued_older, DispatchTurnResult::Queued));
    let absent_reply = fixture.sighting_reply(
        &binding_b,
        &root_b,
        named_b.generation,
        json!({"state": "absent"}),
    );
    fixture.turn.transport.script_sighting_reads([
        Ok(absent_reply.clone()),
        Ok(absent_reply.clone()),
        Ok(absent_reply.clone()),
    ]);
    let err2 = fixture.refuse_evaluation(
        &work_ref_b,
        &binding_b,
        held_b_json.clone(),
        "Turn 2 must refuse while sighting is absent",
    );
    assert_eq!(
        err2.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable)
    );
    assert!(
        err2.message.contains("queued a one-shot host continuation"),
        "{}",
        err2.message
    );
    let err2_retry = fixture.refuse_evaluation(
        &work_ref_b,
        &binding_b,
        held_b_json.clone(),
        "Turn 2 retry must still refuse",
    );
    assert_eq!(
        err2_retry.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable)
    );
    assert!(
        err2_retry.message.contains("already queued"),
        "{}",
        err2_retry.message
    );
    fixture.wait_for_queued_durability_settled();
    let settle_id = fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 2);
        assert_eq!(record.engram.named_root_continuations.len(), 1);
        let cont = record
            .engram
            .named_root_continuations
            .get(&record.queued_prompts[1].pending_prompt.id)
            .unwrap();
        assert_eq!(cont.kind, EngramNamedRootContinuationKind::SettleSighting);
        assert_eq!(cont.wait_for_turn_ref.as_deref(), Some(turn2_ref.as_str()));
        record.queued_prompts[1].pending_prompt.id.clone()
    });

    finish_queue_turn(&fixture.turn);
    let intervening_prompt =
        fixture.receive_next_prompt("older FIFO prompt runs before pending SettleSighting");
    assert!(
        intervening_prompt
            .prompt
            .contains("Older FIFO prompt ahead of SettleSighting"),
        "{:?}",
        intervening_prompt.prompt
    );
    let intervening_turn_ref = observed_turn_ref(&fixture.turn);
    assert_ne!(intervening_turn_ref, turn2_ref);

    // Request evaluation again during the intervening FIFO turn (different
    // origin_turn_ref) while the original SettleSighting continuation is still
    // pending: cross-turn dedupe must reuse it instead of appending a second one.
    let err_intervening = fixture.refuse_evaluation(
        &work_ref_b,
        &binding_b,
        held_b_json.clone(),
        "intervening FIFO turn must still refuse while sighting script is absent",
    );
    assert_eq!(
        err_intervening.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable)
    );
    assert!(
        err_intervening.message.contains("already queued"),
        "{}",
        err_intervening.message
    );
    fixture.turn.record(|record| {
        assert_eq!(
            record.queued_prompts.len(),
            1,
            "cross-turn pending SettleSighting dedupe must not enqueue a second entry"
        );
        assert_eq!(record.engram.named_root_continuations.len(), 1);
        assert_eq!(record.queued_prompts[0].pending_prompt.id, settle_id);
        assert_eq!(
            record.engram.named_root_continuations[&settle_id].origin_turn_ref,
            turn2_ref
        );
    });

    finish_queue_turn(&fixture.turn);
    let prompt = fixture.receive_next_prompt("single settlement after older FIFO turn");
    assert_eq!(prompt.delivery_receipt.unwrap().prompt_id, settle_id);
    let key = EngramNamedRootSettledKey {
        store: fixture.store_key(),
        claim_id: binding_b.claim_id.clone(),
        generation: named_b.generation,
    };
    let persisted = fixture.turn.record(|record| {
        assert_eq!(
            record.engram.settled_named_root_continuations,
            std::slice::from_ref(&key)
        );
        PersistedSessionRecord::from_record(record)
    });
    let restored: PersistedSessionRecord =
        serde_json::from_value(serde_json::to_value(&persisted).unwrap()).unwrap();
    assert_eq!(
        restored
            .into_record()
            .unwrap()
            .engram
            .settled_named_root_continuations,
        [key]
    );

    // If Engram STILL returns absent in Turn 3, TermAl refuses cleanly and
    // queues ZERO additional continuations.
    fixture
        .turn
        .transport
        .script_sighting_reads([Ok(absent_reply)]);
    let err3 = fixture.refuse_evaluation(
        &work_ref_b,
        &binding_b,
        held_b_json.clone(),
        "Turn 3 with absent sighting must refuse without looping",
    );
    assert_eq!(
        err3.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable)
    );
    assert!(
        !err3.message.contains("queued a one-shot host continuation"),
        "{}",
        err3.message
    );
    fixture.turn.record(|record| {
        assert!(
            record.queued_prompts.is_empty(),
            "one-shot sighting fence must prevent continuation loops"
        );
    });

    fixture.assert_no_provider_prompt_dispatched();
    let source = owner_source_of(&fixture.turn, FsPath::new(&root_b));
    let present_b = fixture.sighting_reply(
        &binding_b,
        &root_b,
        named_b.generation,
        ContinuationFixture::present_sighting(&source),
    );
    fixture
        .turn
        .transport
        .script_sighting_reads([Ok(present_b)]);
    let admitted = fixture
        .request_evaluation(&work_ref_b, &binding_b, held_b_json)
        .expect("Turn 3 evaluation must succeed once Claim B sighting is present");
    assert!(matches!(
        admitted,
        AcceptanceEvaluationRequestResponse::Spawned { .. }
    ));
}

#[test]
fn changed_expired_or_unfocused_claim_does_not_authorize_or_dispatch_old_continuation() {
    // Subcase A: expired/released claim drops queued continuation before dispatch.
    {
        let fixture = ContinuationFixture::new("expired-claim-drop");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 before claim expires.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt = fixture.add_clean_worktree("wt-expired");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn request refuses",
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        fixture.set_held_claims(Vec::new());
        fixture.wait_for_queued_durability_settled();
        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        fixture.wait_for_idle_worker();
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn(&fixture.turn.session_id, false)
                .unwrap()
                .is_none()
        );
        fixture.assert_no_provider_prompt_dispatched();
        fixture.turn.record(|record| {
            assert!(record.queued_prompts.is_empty());
            assert!(record.engram.named_root_continuations.is_empty());
            assert_eq!(record.session.status, SessionStatus::Idle);
            // The naming's answer said a continuation was queued, so the
            // transcript says that the host retired it and starts no turn.
            assert!(
                record.session.messages.iter().any(|message| matches!(
                    message,
                    Message::Text {
                        author: Author::System,
                        text,
                        ..
                    } if text.contains("was dropped without running")
                        && text.contains("no longer holds for this session")
                        && text.contains("starts no turn")
                )),
                "a retired opening continuation leaves a transcript notice"
            );
        });
    }

    // Subcase B: raised claim_fence (changed/recovered claim) drops stale continuation.
    {
        let fixture = ContinuationFixture::new("changed-fence-drop");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 before claim fence changes.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt = fixture.add_clean_worktree("wt-fence");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn request refuses",
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        let mut recovered_claim = claim.clone();
        recovered_claim.claim_fence += 1;
        if let Some(binding) = recovered_claim.control_binding.as_mut() {
            binding.claim_fence += 1;
        }
        fixture.set_held_claims(vec![recovered_claim]);
        fixture.wait_for_queued_durability_settled();
        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        fixture.wait_for_idle_worker();
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn(&fixture.turn.session_id, false)
                .unwrap()
                .is_none()
        );
        fixture.assert_no_provider_prompt_dispatched();
        fixture.turn.record(|record| {
            assert!(record.queued_prompts.is_empty());
            assert!(record.engram.named_root_continuations.is_empty());
        });
    }

    // Subcase C: focus moved to an unclaimed item (all held claims unfocused)
    // neither enqueues a new continuation nor dispatches a previously queued one.
    {
        let fixture = ContinuationFixture::new("unfocused-no-sibling-drop");
        let mut claim = fixture.focused_claim();
        claim.focused = false;
        fixture.set_held_claims(vec![claim.clone()]);
        fixture
            .turn
            .begin("Turn 1 when Engram focus is on an unclaimed item.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt = fixture.add_clean_worktree("wt-unclaimed-focus");
        let named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        assert!(
            !named.notice.contains("host continuation"),
            "{}",
            named.notice
        );
        assert!(fixture.turn.record(|r| r.queued_prompts.is_empty()));
        let unfocused_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let err = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            unfocused_json,
            "unfocused claim must not enqueue a continuation",
        );
        assert_eq!(
            err.kind,
            Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending)
        );
        assert!(
            !err.message.contains("queued a one-shot host continuation"),
            "{}",
            err.message
        );
        assert!(fixture.turn.record(|r| r.queued_prompts.is_empty()));

        // Now focus the claim to enqueue, then move focus away to an unclaimed item.
        let focused = fixture.focused_claim();
        fixture.set_held_claims(vec![focused.clone()]);
        let focused_json = ContinuationFixture::held_json_for(std::slice::from_ref(&focused));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            focused_json,
            "focused claim queues continuation",
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        // Move focus to an unclaimed item (all held rows unfocused) before dispatch.
        fixture.set_held_claims(vec![claim]);
        fixture.wait_for_queued_durability_settled();
        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        fixture.wait_for_idle_worker();
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn(&fixture.turn.session_id, false)
                .unwrap()
                .is_none()
        );
        fixture.assert_no_provider_prompt_dispatched();
        fixture.turn.record(|record| {
            assert!(record.queued_prompts.is_empty());
            assert!(record.engram.named_root_continuations.is_empty());
        });
    }

    // Subcase D: multi-claim focus isolation — unfocused sibling cannot queue a
    // continuation, and moving focus to that sibling drops the old continuation.
    {
        let fixture = ContinuationFixture::new("multi-claim-focus-isolation");
        let claim_a = fixture.focused_claim();
        let binding_b = uuid_control_work_binding(3, 1);
        let work_ref_b = "w-sibling-b".to_owned();
        let claim_b_unfocused = EngramHeldClaim {
            work_id: binding_b.work_id.clone(),
            short_ref: work_ref_b.clone(),
            claim_id: binding_b.claim_id.clone(),
            claim_fence: binding_b.claim_fence,
            focused: false,
            control_binding: Some(binding_b.clone()),
        };
        fixture.turn.transport.register_named_root_run(&binding_b);
        fixture.set_held_claims(vec![claim_a.clone(), claim_b_unfocused.clone()]);
        fixture.turn.begin("Turn 1 with focused A and unfocused B.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt_a = fixture.add_clean_worktree("wt-focus-a");
        let wt_b = fixture.add_clean_worktree("wt-unfocus-b");
        let named_b = fixture.name_root(&binding_b.work_id, Some(&wt_b));
        assert!(
            !named_b.notice.contains("host continuation"),
            "{}",
            named_b.notice
        );
        let held_json =
            ContinuationFixture::held_json_for(&[claim_a.clone(), claim_b_unfocused.clone()]);

        let err_b = fixture.refuse_evaluation(
            &work_ref_b,
            &binding_b,
            held_json.clone(),
            "unfocused B refuses",
        );
        assert_eq!(
            err_b.kind,
            Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending)
        );
        assert!(
            !err_b
                .message
                .contains("queued a one-shot host continuation"),
            "{}",
            err_b.message
        );
        assert!(fixture.turn.record(|r| r.queued_prompts.is_empty()));

        // The focused claim's naming queues its continuation; its evaluation
        // request of the same turn adds no second one.
        let _named_a = fixture.name_root(&fixture.binding.work_id, Some(&wt_a));
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);
        let err_a = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "focused A refuses and finds its continuation queued",
        );
        assert_eq!(
            err_a.kind,
            Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending)
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        let mut claim_a_unfocused = claim_a;
        claim_a_unfocused.focused = false;
        let mut claim_b_focused = claim_b_unfocused;
        claim_b_focused.focused = true;
        fixture.set_held_claims(vec![claim_b_focused, claim_a_unfocused]);
        fixture.wait_for_queued_durability_settled();

        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        fixture.wait_for_idle_worker();
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn(&fixture.turn.session_id, false)
                .unwrap()
                .is_none()
        );
        fixture.assert_no_provider_prompt_dispatched();
        fixture.turn.record(|record| {
            assert!(record.queued_prompts.is_empty());
            assert!(record.engram.named_root_continuations.is_empty());
        });
    }
}

#[test]
fn superseded_or_cleared_named_root_invalidates_queued_continuation() {
    // Subcase A: naming a newer root supersedes and prunes the old
    // continuation; the one left is the newer name's own, and the next turn
    // opens in that root.
    {
        let fixture = ContinuationFixture::new("superseded-root-prunes");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 before root rename.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt1 = fixture.add_clean_worktree("wt-first");
        let wt2 = fixture.add_clean_worktree("wt-second");
        let named1 = fixture.name_root(&fixture.binding.work_id, Some(&wt1));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn request finds the gen 1 continuation",
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);
        fixture.wait_for_queued_durability_settled();

        let named2 = fixture.name_root(&fixture.binding.work_id, Some(&wt2));
        assert!(named2.generation > named1.generation);
        fixture.turn.record(|record| {
            assert_eq!(
                record.queued_prompts.len(),
                1,
                "superseded root must immediately prune old continuation"
            );
            let continuations: Vec<_> = record.engram.named_root_continuations.values().collect();
            assert_eq!(continuations.len(), 1);
            assert_eq!(continuations[0].generation, named2.generation);
        });
        fixture.wait_for_queued_durability_settled();
        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        let _ = fixture.receive_next_prompt("continuation of the newer name");
        fixture.turn.record(|record| {
            let source_root = record
                .engram
                .unadmitted_active_turn
                .as_ref()
                .and_then(|trace| trace.opening_root.as_ref())
                .and_then(|opening| opening.source_root.as_ref())
                .expect("the next turn opens in a named root");
            assert_eq!(Some(&source_root.root), named2.root.as_ref());
            assert_eq!(source_root.generation, named2.generation);
        });
    }

    // Subcase B: clearing the named root invalidates and prunes the continuation.
    {
        let fixture = ContinuationFixture::new("cleared-root-prunes");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 before root clear.");
        let wt1 = fixture.add_clean_worktree("wt-clearable");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt1));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn request queues continuation",
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        let _cleared = fixture.name_root(&fixture.binding.work_id, None);
        fixture.turn.record(|record| {
            assert!(
                record.queued_prompts.is_empty(),
                "clearing named root must prune queued continuation"
            );
            assert!(record.engram.named_root_continuations.is_empty());
        });
        fixture.turn.end();
        fixture.wait_for_idle_worker();
        fixture.assert_no_provider_prompt_dispatched();
    }
}

#[test]
fn stop_paused_queue_and_older_pending_work_are_respected() {
    // Subcase A: older pending work runs first in strict FIFO order.
    {
        let fixture = ContinuationFixture::new("fifo-older-work-first");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 with older queued work.");
        let older_text = "Older pending user prompt must run first.";
        let queued = fixture
            .turn
            .state
            .dispatch_turn(
                &fixture.turn.session_id,
                SendMessageRequest {
                    text: older_text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .unwrap();
        assert!(matches!(queued, DispatchTurnResult::Queued));

        let wt = fixture.add_clean_worktree("wt-fifo");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn evaluation queues continuation behind older work",
        );
        fixture.turn.record(|record| {
            assert_eq!(record.queued_prompts.len(), 2);
            assert_eq!(record.queued_prompts[0].pending_prompt.text, older_text);
            assert!(
                record
                    .engram
                    .named_root_continuations
                    .contains_key(&record.queued_prompts[1].pending_prompt.id)
            );
        });

        fixture.turn.end();
        let first_dispatched = fixture.receive_next_prompt("older pending prompt runs first");
        assert!(
            first_dispatched.prompt.contains(older_text),
            "older pending work must dispatch ahead of continuation: {}",
            first_dispatched.prompt
        );
        fixture.turn.record(|record| {
            assert_eq!(record.queued_prompts.len(), 1);
            assert!(
                record
                    .engram
                    .named_root_continuations
                    .contains_key(&record.queued_prompts[0].pending_prompt.id)
            );
        });
    }

    // Subcase B: paused queue holds continuation without auto-dispatching.
    {
        let fixture = ContinuationFixture::new("paused-queue-respected");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 on paused queue.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        fixture.turn.record_mut(|record| {
            record.set_auto_dispatch_blocked(true);
        });
        let wt = fixture.add_clean_worktree("wt-paused");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let err = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn evaluation refuses",
        );
        assert!(
            err.message.contains("paused queue"),
            "paused queue must be disclosed: {}",
            err.message
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        fixture.wait_for_idle_worker();
        fixture.assert_no_provider_prompt_dispatched();
        fixture.turn.record(|record| {
            assert_eq!(
                record.queued_prompts.len(),
                1,
                "paused queue must keep continuation parked"
            );
            assert_eq!(record.session.status, SessionStatus::Idle);
        });
    }

    // Subcase C: Stop clears queued continuation and pauses automatic dispatch.
    {
        let fixture = ContinuationFixture::new("stop-clears-continuation");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 interrupted by Stop.");
        let wt = fixture.add_clean_worktree("wt-stop");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn evaluation queues continuation",
        );
        assert_eq!(fixture.turn.record(|r| r.queued_prompts.len()), 1);

        let _ = fixture
            .turn
            .state
            .stop_session(&fixture.turn.session_id)
            .expect("Stop should succeed");
        fixture.turn.record(|record| {
            assert!(
                record.queued_prompts.is_empty(),
                "Stop must drop queued Orchestrator continuation"
            );
            assert!(record.engram.named_root_continuations.is_empty());
            assert!(record.orchestrator_auto_dispatch_blocked);
        });
        fixture.wait_for_idle_worker();
        fixture.assert_no_provider_prompt_dispatched();
    }
}

#[test]
fn direct_send_behind_parked_continuation_transient_read_and_reload_recovery_work_cleanly() {
    // Subcase A: Direct send to an idle session whose queue head is a parked
    // named-root continuation queues cleanly without an internal error and wakes
    // the off-lock continuation drain.
    {
        let fixture = ContinuationFixture::new("direct-send-behind-parked-continuation");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture
            .turn
            .begin("Turn 1 before idle parked continuation.");
        let wt = fixture.add_clean_worktree("wt-parked-head");
        let named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn evaluation queues continuation",
        );
        // Simulate an idle session with the continuation parked at the head
        // (e.g. restored at boot or between turns with no pending observation).
        fixture.turn.record_mut(|record| {
            record.session.status = SessionStatus::Idle;
            record.engram.unadmitted_active_turn = None;
            for cont in record.engram.named_root_continuations.values_mut() {
                cont.wait_for_turn_ref = None;
            }
        });
        let dispatched = fixture
            .turn
            .state
            .dispatch_turn(
                &fixture.turn.session_id,
                SendMessageRequest {
                    text: "Direct user follow-up behind parked continuation.".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("direct send behind parked continuation must not fail with internal error");
        assert!(matches!(dispatched, DispatchTurnResult::Queued));
        // The off-lock wake dispatches the validated continuation head first,
        // keeping the newer user prompt queued behind it in FIFO order.
        let first = fixture.receive_next_prompt("off-lock wake dispatches parked continuation");
        assert!(
            first.prompt.contains(&fixture.work_ref)
                && first.prompt.contains(&named.generation.to_string()),
            "{}",
            first.prompt
        );
        fixture.turn.record(|record| {
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(
                record.queued_prompts[0].pending_prompt.text,
                "Direct user follow-up behind parked continuation."
            );
        });
    }

    // Subcase B: Transient Engram held-claim read error drops the unverified
    // continuation with an explicit system notice and does not wedge the queue.
    {
        let fixture = ContinuationFixture::new("transient-held-read-notice");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 before transient Engram error.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt = fixture.add_clean_worktree("wt-transient");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn evaluation queues continuation",
        );

        fixture
            .turn
            .transport
            .replace_held_claims([Err(EngramTransportError::transport(
                "transient Engram timeout",
            ))]);
        fixture.wait_for_queued_durability_settled();
        fixture.turn.end();
        let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
        fixture.wait_for_idle_worker();
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn(&fixture.turn.session_id, false)
                .unwrap()
                .is_none()
        );
        fixture.assert_no_provider_prompt_dispatched();
        fixture.turn.record(|record| {
            assert!(record.queued_prompts.is_empty());
            assert!(record.engram.named_root_continuations.is_empty());
            assert!(
                record.session.messages.iter().any(|message| matches!(
                    message,
                    Message::Text {
                        author: Author::System,
                        text,
                        ..
                    } if text.contains("could not verify the live focused claim")
                        && text.contains("transient Engram timeout")
                )),
                "transient verification failure must surface a visible system notice"
            );
        });
    }

    // Subcase C: Reload drops runtime work_binding; dispatching a restored
    // continuation re-establishes work_binding/named_root so the turn opens
    // in the real named root, and rollback restores continuation metadata.
    {
        let fixture = ContinuationFixture::new("reload-restores-opening-binding");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture.turn.begin("Turn 1 before host reload.");
        let wt = fixture.add_clean_worktree("wt-reload");
        let named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let root = named.root.clone().expect("named root");
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json.clone(),
            "same-turn evaluation queues continuation",
        );

        // Simulate host reload via PersistedSessionRecord round-trip: runtime
        // work_binding and named_root default to None while the queued prompt
        // and its continuation metadata survive.
        let persisted = fixture.turn.record(PersistedSessionRecord::from_record);
        let decoded: PersistedSessionRecord =
            serde_json::from_value(serde_json::to_value(&persisted).unwrap()).unwrap();
        let mut restored = decoded.into_record().unwrap();
        assert!(restored.engram.work_binding.is_none());
        assert!(restored.engram.named_root.is_none());
        assert_eq!(restored.engram.named_root_continuations.len(), 1);
        restored.session.status = SessionStatus::Idle;
        restored.engram.unadmitted_active_turn = None;
        for cont in restored.engram.named_root_continuations.values_mut() {
            cont.wait_for_turn_ref = None;
        }

        // Verify QueuePromotionSnapshot rollback restores continuation metadata
        // and settled fence atomically.
        let snap = restored.capture_queue_promotion_snapshot();
        let popped = restored.queued_prompts.pop_front().unwrap();
        restored
            .engram
            .settled_named_root_continuations
            .push(EngramNamedRootSettledKey {
                store: restored
                    .engram
                    .named_root_continuations
                    .values()
                    .next()
                    .unwrap()
                    .store
                    .clone(),
                claim_id: fixture.binding.claim_id.clone(),
                generation: named.generation,
            });
        sync_pending_prompts(&mut restored);
        assert!(restored.engram.named_root_continuations.is_empty());
        restored.restore_queue_promotion(snap, popped, "uncommitted-msg-id");
        assert_eq!(restored.engram.named_root_continuations.len(), 1);
        assert!(restored.engram.settled_named_root_continuations.is_empty());

        // Install the reloaded record (keeping the live Codex runtime handle)
        // and drive normal off-lock dispatch: TermAl re-establishes work_binding
        // and opens the restored continuation turn in the exact named root.
        let live_runtime = fixture
            .turn
            .record_mut(|record| std::mem::replace(&mut record.runtime, SessionRuntime::None));
        restored.runtime = live_runtime;
        fixture.turn.record_mut(|record| *record = restored);
        // First dispatch begins write-ahead for the receipted continuation; the
        // live SQLite persistence worker acknowledges the hand-off record and
        // `dispatch_after_write_ahead` promotes and delivers it to the provider.
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn_with_prompt(&fixture.turn.session_id, false)
                .unwrap()
                .is_none(),
            "receipted continuation must wait for write-ahead acknowledgement before promotion"
        );
        let _prompt = fixture.receive_next_prompt("restored continuation dispatched");
        fixture.turn.record(|record| {
            let opening = record
                .engram
                .unadmitted_active_turn
                .as_ref()
                .and_then(|trace| trace.opening_root.as_ref())
                .expect("restored continuation turn must capture an opening_root");
            assert_eq!(opening.binding.claim_id, fixture.binding.claim_id);
            let source_root = opening
                .source_root
                .as_ref()
                .expect("restored turn must open in the named root");
            assert_eq!(source_root.root, root);
            assert_eq!(source_root.generation, named.generation);
        });

        // Verify mismatched sighting generation still blocks evaluation after Turn 2 opens.
        let mismatched = fixture.sighting_reply(
            &fixture.binding,
            &root,
            named.generation + 99,
            json!({
                "state": "present",
                "record": "wrong-generation",
                "position": 2,
                "source_id_summary": {
                    "commit": "a".repeat(40),
                    "tree": "b".repeat(40),
                    "changes": 0,
                    "submodules": 0
                }
            }),
        );
        fixture
            .turn
            .transport
            .script_sighting_reads([Ok(mismatched)]);
        let err = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "mismatched sighting generation must still refuse evaluation",
        );
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            fixture
                .turn
                .state
                .inner
                .lock()
                .unwrap()
                .delegations
                .is_empty(),
            "no evaluator may start before a matching sighting"
        );
    }

    // Subcase D: Rejected delivery of a named-root continuation never requeues
    // it as an unscoped Orchestrator prompt.
    {
        let fixture = ContinuationFixture::new("rejected-continuation-no-unscoped-requeue");
        let claim = fixture.focused_claim();
        fixture.set_held_claims(vec![claim.clone()]);
        fixture
            .turn
            .begin("Turn 1 before rejected continuation delivery.");
        let wt = fixture.add_clean_worktree("wt-rejected");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "same-turn evaluation queues continuation",
        );
        fixture.wait_for_queued_durability_settled();
        fixture.turn.record_mut(|record| {
            record.session.status = SessionStatus::Idle;
            record.engram.unadmitted_active_turn = None;
            for cont in record.engram.named_root_continuations.values_mut() {
                cont.wait_for_turn_ref = None;
            }
            for id in record.prompt_deliveries.keys().cloned().collect::<Vec<_>>() {
                let delivery = record.prompt_deliveries.get_mut(&id).unwrap();
                delivery.disposition = PromptDeliveryDisposition::HandingOff;
                delivery.write_ahead_acknowledged = true;
            }
        });
        let mut started = fixture
            .turn
            .state
            .dispatch_next_queued_turn_with_prompt(&fixture.turn.session_id, false)
            .unwrap()
            .expect("continuation promotes");
        assert!(started.is_named_root_continuation);
        // Mark the promoted prompt as a restart-recovery prompt and disconnect
        // its runtime sender so deliver_queued_turn_dispatch observes a
        // rejected handoff.
        fixture.turn.record_mut(|record| {
            record.restart_recovery = Some(SessionRestartRecovery {
                notice: "test restart recovery".to_owned(),
                restarted_at: stamp_now(),
                queued_prompt_count: 1,
                prompt_id: Some(started.queued.pending_prompt.id.clone()),
            });
        });
        match &mut started.dispatch {
            TurnDispatch::PersistentCodex { sender, .. } => {
                let (dead_tx, dead_rx) = mpsc::channel();
                drop(dead_rx);
                *sender = dead_tx;
            }
            _ => panic!("expected PersistentCodex turn dispatch"),
        }
        let outcome = fixture.turn.state.deliver_queued_turn_dispatch(started);
        assert!(matches!(outcome, TurnDispatchDeliveryOutcome::Rejected(_)));
        fixture.turn.record(|record| {
            assert!(
                record.queued_prompts.is_empty(),
                "rejected continuation must never be requeued as an unscoped Orchestrator prompt"
            );
            assert!(record.engram.named_root_continuations.is_empty());
        });
    }
}

#[test]
fn nonfinal_observation_persist_failure_rolls_back_waiting_continuation_state() {
    let mut fixture = ContinuationFixture::new("nonfinal-persist-rollback");
    let claim = fixture.focused_claim();
    fixture
        .turn
        .begin("Turn 1 before non-final envelope persistence failure.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let wt = fixture.add_clean_worktree("wt-nonfinal");
    let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    let _ = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json,
        "same-turn evaluation queues waiting continuation",
    );
    // The writer is stopped below: the continuation must be known saved
    // first, or its save check fails and the host retires it.
    fixture.wait_for_queued_durability_settled();

    // Seed a two-envelope pending observation report for Turn 1 and inject a
    // persistence failure on the FIRST (non-final) envelope so continuation_released
    // is false while a continuation is waiting on Turn 1.
    let report = fixture.pending_observation_report(
        &turn1_ref,
        vec![json!({"envelope": 0}), json!({"envelope": 1})],
    );
    fixture.turn.record_mut(|record| {
        record.session.status = SessionStatus::Idle;
        record.engram.unadmitted_active_turn = None;
        record.engram.unadmitted_reports.push(report.clone());
    });

    let mut nonfinal_next = report.clone();
    nonfinal_next.envelopes[0].delivery = EngramRuntimeObservationDelivery::Recorded {
        receipt: json!({"record_id": "rec-env-0"}),
    };
    assert!(
        !nonfinal_next.is_settled(),
        "envelope 1 is still pending, so continuation_released must be false"
    );

    let failing_path = fixture.turn.root.join("failing-persist-dir");
    fs::create_dir_all(&failing_path).expect("failing persistence dir");
    let original_path = fixture.turn.state.persistence_path.clone();
    fixture.turn.state.shutdown_persist_blocking();
    fixture.turn.state.persistence_path = Arc::new(failing_path);

    let err = fixture
        .turn
        .state
        .install_runtime_observation_result(
            &fixture.turn.session_id,
            &report,
            nonfinal_next.clone(),
            0,
        )
        .expect_err("non-final envelope persistence must fail against directory path");
    assert!(!err.to_string().is_empty());

    // In-memory state must have rolled back to the exact pre-failure report so
    // the worker can retry instead of stranding the waiting continuation.
    fixture.turn.record(|record| {
        let retained = record
            .engram
            .unadmitted_reports
            .iter()
            .find(|r| r.host_turn_ref == turn1_ref)
            .expect("waiting report must still be retained");
        assert_eq!(
            retained, &report,
            "failed non-final persist must restore the exact pre-failure report"
        );
    });

    fixture.turn.state.persistence_path = original_path;
}

#[test]
fn unsettled_naming_authority_blocks_continuation_at_before_naming_selection_and_reload() {
    let fixture = ContinuationFixture::new("authority-boundary");
    let claim = fixture.focused_claim();
    fixture
        .turn
        .begin("Turn 1 before naming authority boundary.");
    let wt1 = fixture.add_clean_worktree("wt-auth-1");
    let wt2 = fixture.add_clean_worktree("wt-auth-2");
    let named1 = fixture.name_root(&fixture.binding.work_id, Some(&wt1));
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    let _ = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json,
        "same-turn evaluation queues continuation for generation 1",
    );

    // Move session to Idle with the gen-1 continuation ready (wait cleared)
    // AND queue a follow-up prompt behind it so we verify BOTH that:
    // 1. at before_naming_selection the obsolete gen-1 continuation is NOT promoted, AND
    // 2. once the rename completes and prunes gen-1, the post-naming wake
    //    immediately drains the follow-up prompt behind it instead of stranding it.
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let follow_id = inner.next_message_id();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        let mut follow = record.queued_prompts[0].clone();
        follow.source = QueuedPromptSource::User;
        follow.pending_prompt.id = follow_id;
        follow.pending_prompt.text =
            "Follow-up prompt queued behind renamed continuation.".to_owned();
        follow.pending_prompt.expanded_text = None;
        follow.pending_prompt.source = None;
        record.queued_prompts.push_back(follow);
        record.session.status = SessionStatus::Idle;
        record.engram.unadmitted_active_turn = None;
        for cont in record.engram.named_root_continuations.values_mut() {
            cont.wait_for_turn_ref = None;
        }
        sync_pending_prompts(record);
    }

    let boundary_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state_for_hook = fixture.turn.state.clone();
    let session_for_hook = fixture.turn.session_id.clone();
    let hit_for_hook = boundary_hit.clone();
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
        if boundary != "before_naming_selection" {
            return;
        }
        hit_for_hook.store(true, std::sync::atomic::Ordering::SeqCst);
        // Engram has already acknowledged the rename to wt2, journal.pending is
        // staged, and the old local row (wt1) is still installed. Attempting to
        // drain the gen-1 continuation here MUST refuse to promote.
        let promoted = state_for_hook
            .dispatch_next_queued_turn_with_prompt(&session_for_hook, false)
            .expect("drain during unsettled naming authority must not error");
        assert!(
            promoted.is_none(),
            "continuation must never promote against an obsolete row at before_naming_selection"
        );
    }));

    let named2 = fixture.name_root(&fixture.binding.work_id, Some(&wt2));
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
    assert!(
        boundary_hit.load(std::sync::atomic::Ordering::SeqCst),
        "rename must have exercised before_naming_selection"
    );
    assert_ne!(named2.generation, named1.generation);
    let post_naming_prompt =
        fixture.receive_next_prompt("follow-up prompt drains automatically after rename pruning");
    assert!(
        post_naming_prompt
            .prompt
            .contains("Follow-up prompt queued behind renamed continuation."),
        "{:?}",
        post_naming_prompt.prompt
    );
    fixture.turn.record(|record| {
        assert!(
            record.queued_prompts.is_empty(),
            "completed rename must prune the obsolete gen-1 continuation and drain its successor"
        );
        assert!(record.engram.named_root_continuations.is_empty());
    });
    // Verify global mutation stamp allocator invariant after queued promotion.
    {
        let inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        assert!(
            inner.sessions[index].mutation_stamp <= inner.last_mutation_stamp,
            "promoted turn stamp must come from StateInner's global allocator"
        );
    }

    // Also verify that non-in-flight unresolved authority at an idle head drops
    // the continuation with an explicit System notice and immediately drains
    // prompts queued behind it (no silent FIFO stranding), AND that
    // ensure_named_root_continuation_opening_binding_locked fails closed.
    let cont = EngramNamedRootContinuation {
        store: fixture.store_key(),
        work_id: fixture.binding.work_id.clone(),
        work_ref: fixture.work_ref.clone(),
        claim_id: fixture.binding.claim_id.clone(),
        claim_fence: fixture.binding.claim_fence,
        generation: named2.generation,
        root: named2.root.clone().unwrap(),
        origin_turn_ref: "turn-reloaded".to_owned(),
        wait_for_turn_ref: None,
        kind: EngramNamedRootContinuationKind::OpenNamedRoot,
    };
    let successor_id = {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let cont_id = inner.next_message_id();
        let succ_id = inner.next_message_id();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        inner.sessions[index].session.status = SessionStatus::Idle;
        inner.sessions[index].engram.unadmitted_active_turn = None;
        inner.sessions[index].engram.work_binding = None;
        inner.sessions[index].engram.named_root = None;
        inner.sessions[index].engram.pending_naming_selection = None;
        inner.engram_work_naming_history.clear();
        let applied = ensure_named_root_continuation_opening_binding_locked(
            &mut inner,
            index,
            &cont,
            &fixture.binding,
        );
        assert!(
            !applied,
            "missing naming authority history must refuse post-reload binding"
        );
        assert!(inner.sessions[index].engram.work_binding.is_none());
        assert!(inner.sessions[index].engram.named_root.is_none());
        let record = inner.session_mut_by_index(index).unwrap();
        record.queued_prompts.push_back(QueuedPromptRecord {
            source: QueuedPromptSource::Orchestrator,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                id: cont_id.clone(),
                timestamp: stamp_now(),
                text: "Parked continuation with missing authority.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        });
        record.engram.named_root_continuations.insert(cont_id, cont);
        record.queued_prompts.push_back(QueuedPromptRecord {
            source: QueuedPromptSource::User,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                id: succ_id.clone(),
                timestamp: stamp_now(),
                text: "Queued work behind unverified authority continuation.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        });
        sync_pending_prompts(record);
        succ_id
    };
    let drained = fixture
        .turn
        .state
        .dispatch_next_queued_turn_with_prompt(&fixture.turn.session_id, false)
        .expect("drain on non-in-flight unresolved authority must succeed")
        .expect("successor prompt behind dropped unverified continuation must drain");
    assert_eq!(drained.queued.pending_prompt.id, successor_id);
    fixture.turn.record(|record| {
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(
            record.session.messages.iter().any(|message| {
                matches!(
                    message,
                    Message::Text { author: Author::System, text, .. }
                        if text.contains("named-root authority is unresolved")
                )
            }),
            "dropping an unverified-authority continuation must post an explicit System notice"
        );
    });
}

#[test]
fn boot_fifo_defers_continuation_until_predecessors_and_human_prompt_behind_dropped_continuation_drains()
 {
    // Subcase A: Before boot materializes unread predecessors, a ready
    // continuation is NOT prematurely dispatched; once boot inserts an older
    // prompt ahead of it and calls resume_ready_named_root_continuations_after_boot,
    // FIFO ordering preserves the older prompt at the head.
    {
        let fixture = ContinuationFixture::new("boot-fifo-defer");
        let claim = fixture.focused_claim();
        fixture
            .turn
            .begin("Turn 1 before simulated boot settlement.");
        let turn1_ref = observed_turn_ref(&fixture.turn);
        let wt = fixture.add_clean_worktree("wt-boot-fifo");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "queues continuation waiting on Turn 1",
        );

        let report =
            fixture.pending_observation_report(&turn1_ref, vec![json!({"envelope": "final"})]);
        {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram.unadmitted_active_turn = None;
            inner.sessions[index]
                .engram
                .unadmitted_reports
                .push(report.clone());
        }

        let mut settled = report.clone();
        settled.envelopes[0].delivery = EngramRuntimeObservationDelivery::Recorded {
            receipt: json!({"record_id": "rec-boot-final"}),
        };
        fixture
            .turn
            .state
            .install_runtime_observation_result(&fixture.turn.session_id, &report, settled, 0)
            .expect("settling report during boot succeeds");

        // While boot_queue_predecessors_ready is false, BOTH the observation
        // worker wake AND the shared drain boundary must hold the continuation
        // so direct enqueues cannot promote it ahead of unread boot predecessors.
        assert!(
            fixture
                .turn
                .state
                .dispatch_next_queued_turn_with_prompt(&fixture.turn.session_id, false)
                .expect("shared drain during pre-boot must not error")
                .is_none(),
            "shared drain must hold ready continuation while boot_queue_predecessors_ready is false"
        );
        fixture.turn.record(|record| {
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 1);
        });

        // Simulate boot materializing an older unread wakeup ahead of the
        // continuation, then completing boot predecessor readiness.
        {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            let older_id = inner.next_message_id();
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let mut older = record.queued_prompts[0].clone();
            older.source = QueuedPromptSource::Mailbox;
            older.pending_prompt.id = older_id;
            older.pending_prompt.text = "Older unread mailbox wake recovered at boot.".to_owned();
            older.pending_prompt.expanded_text = None;
            older.pending_prompt.source = None;
            record.queued_prompts.push_front(older);
            sync_pending_prompts(record);
        }
        fixture
            .turn
            .state
            .resume_ready_named_root_continuations_after_boot();
        fixture.turn.record(|record| {
            assert_eq!(
                record.queued_prompts.len(),
                2,
                "boot continuation wake must not skip ahead of the older boot mailbox wake"
            );
            assert!(
                record.queued_prompts[0]
                    .pending_prompt
                    .text
                    .contains("Older unread mailbox wake")
            );
        });
    }

    // Subcase B: Dropping a stale continuation ahead of a durable human prompt
    // on an idle session immediately re-enters the shared human-aware drain
    // instead of stranding the human prompt at the queue head.
    {
        let fixture = ContinuationFixture::new("human-behind-stale-continuation");
        let claim = fixture.focused_claim();
        fixture
            .turn
            .begin("Turn 1 before queueing stale continuation + human prompt.");
        let wt = fixture.add_clean_worktree("wt-human-after-drop");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "queues continuation ahead of human prompt",
        );
        fixture.wait_for_queued_durability_settled();

        let human_prompt_id = {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            let id = inner.next_message_id();
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let mut human = record.queued_prompts[0].clone();
            human.source = QueuedPromptSource::Human;
            human.pending_prompt.id = id.clone();
            human.pending_prompt.text = "Human follow-up behind stale continuation.".to_owned();
            human.pending_prompt.expanded_text = None;
            human.pending_prompt.source = None;
            record.queued_prompts.push_back(human);
            record.session.status = SessionStatus::Idle;
            record.engram.unadmitted_active_turn = None;
            for cont in record.engram.named_root_continuations.values_mut() {
                cont.wait_for_turn_ref = None;
            }
            sync_pending_prompts(record);
            id
        };
        // Make the claim unfocused in Engram so the continuation drops as stale
        // during the off-lock check, exposing the queued Human prompt at head.
        let mut unfocused = fixture.focused_claim();
        unfocused.focused = false;
        fixture.set_held_claims(vec![unfocused]);

        let started = fixture
            .turn
            .state
            .dispatch_next_queued_turn_with_prompt(&fixture.turn.session_id, false)
            .expect("drain after dropping stale continuation must succeed")
            .expect("human prompt behind dropped continuation must promote without stranding");
        assert_eq!(started.queued.source, QueuedPromptSource::Human);
        assert_eq!(started.queued.pending_prompt.id, human_prompt_id);
        assert!(!started.is_named_root_continuation);
        let outcome = fixture.turn.state.deliver_queued_turn_dispatch(started);
        assert!(matches!(outcome, TurnDispatchDeliveryOutcome::Delivered));
        let delivered = fixture.receive_next_prompt("human prompt delivered after drop");
        assert!(
            delivered
                .prompt
                .contains("Human follow-up behind stale continuation."),
            "{:?}",
            delivered.prompt
        );
        fixture.turn.record(|record| {
            assert!(record.engram.named_root_continuations.is_empty());
            assert!(
                record
                    .queued_prompts
                    .iter()
                    .all(|queued| queued.engram_ordinary_handoff),
                "durable human prompt remains only as its promoted handoff record"
            );
        });
    }

    // Subcase C: Advancing a queue owner with a required carrier across
    // a stale continuation drop preserves the exact activation fence: an intact
    // required prompt stays attached, while a cancelled/edited required prompt
    // invalidates the owner instead of promoting an unrelated successor.
    {
        let fixture = ContinuationFixture::new("stale-drop-required-prompt-fence");
        let claim = fixture.focused_claim();
        fixture
            .turn
            .begin("Turn 1 before required-prompt fence test.");
        let wt = fixture.add_clean_worktree("wt-req-fence");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "queues continuation ahead of unrelated + required prompts",
        );

        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let unrelated_id = inner.next_message_id();
        let required_id = inner.next_message_id();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        let cont_id = record.queued_prompts[0].pending_prompt.id.clone();
        let mut unrelated = record.queued_prompts[0].clone();
        unrelated.source = QueuedPromptSource::User;
        unrelated.pending_prompt.id = unrelated_id;
        unrelated.pending_prompt.text = "Unrelated queued prompt.".to_owned();
        unrelated.pending_prompt.expanded_text = None;
        unrelated.pending_prompt.source = None;
        let mut required = unrelated.clone();
        required.source = QueuedPromptSource::Human;
        required.pending_prompt.id = required_id.clone();
        required.pending_prompt.text = "Original human send.".to_owned();
        let original_required_intent = receipted_prompt_intent(&required);
        record.queued_prompts.push_back(unrelated);
        record.queued_prompts.push_back(required);
        record.session.status = SessionStatus::Idle;
        sync_pending_prompts(record);

        let mut intact_owner = QueuedTurnOwner::capture(record).expect("capture owner");
        intact_owner
            .required_carriers
            .insert(required_id.clone(), original_required_intent.clone());
        let mut edited_owner = intact_owner.clone();
        edited_owner
            .required_carriers
            .insert(required_id.clone(), "different-edited-intent".to_owned());

        let mut auto_owner = None;
        let mut bypass_intact = Some(intact_owner.clone());
        let mut activation_edited = Some(edited_owner);
        let outcome = fixture
            .turn
            .state
            .drop_stale_named_root_continuation_locked(
                &mut inner,
                index,
                &cont_id,
                &mut auto_owner,
                &mut bypass_intact,
                &mut activation_edited,
                true,
                NamedRootContinuationDropCause::Stale,
            );
        assert_eq!(
            outcome,
            NamedRootContinuationDropOutcome::Dropped {
                owner_invalidated: true
            },
            "invalidated activation owner must stop the drain instead of clearing the fence"
        );
        assert_eq!(
            bypass_intact.as_ref().map(|owner| &owner.required_carriers),
            Some(&std::collections::BTreeMap::from([(
                required_id,
                original_required_intent
            )])),
            "the exact required carrier must be preserved across stale continuation drop"
        );
        assert_eq!(
            activation_edited
                .as_ref()
                .map(|owner| owner.prompt_id.as_str()),
            Some(cont_id.as_str()),
            "invalidated owner remains pinned to the dropped prompt id rather than becoming None"
        );
    }

    // Subcase D: Drain-level verification that an Activation owner whose
    // required carrier is edited concurrently (or pause/stop changes)
    // drops the stale continuation and stops the drain WITHOUT promoting the
    // unrelated successor behind it. Also verify overlapping naming guards
    // retain pending post-pruning wakes until the last guard exits.
    {
        let fixture = ContinuationFixture::new("drain-invalidated-activation-and-overlap-wake");
        let claim = fixture.focused_claim();
        fixture
            .turn
            .begin("Turn 1 before drain-level activation fence test.");
        let wt = fixture.add_clean_worktree("wt-drain-act");
        let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
        let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
        let _ = fixture.refuse_evaluation(
            &fixture.work_ref,
            &fixture.binding,
            held_json,
            "queues continuation ahead of unrelated + required prompts",
        );
        fixture.wait_for_queued_durability_settled();

        let (owner, unrelated_id) = {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            let unrel_id = inner.next_message_id();
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let cont_id = record.queued_prompts[0].pending_prompt.id.clone();
            let cont_intent = receipted_prompt_intent(&record.queued_prompts[0]);
            let mut unrelated = record.queued_prompts[0].clone();
            unrelated.source = QueuedPromptSource::User;
            unrelated.pending_prompt.id = unrel_id.clone();
            unrelated.pending_prompt.text = "Unrelated prompt must NOT promote.".to_owned();
            unrelated.pending_prompt.expanded_text = None;
            unrelated.pending_prompt.source = None;
            record.queued_prompts.push_back(unrelated);
            record.session.status = SessionStatus::Idle;
            record.engram.unadmitted_active_turn = None;
            for cont in record.engram.named_root_continuations.values_mut() {
                cont.wait_for_turn_ref = None;
            }
            sync_pending_prompts(record);
            // Pin the required carrier to the continuation itself so
            // owner.matches passes at drain entry, the stale continuation drops
            // cleanly, and advancing the owner fails next.matches(next_record)
            // -> owner_invalidated: true must stop the drain without promoting
            // the unrelated successor behind it.
            let mut owner = QueuedTurnOwner::capture(record).expect("capture owner");
            owner.required_carriers.insert(cont_id, cont_intent);
            (owner, unrel_id)
        };
        let mut unfocused = fixture.focused_claim();
        unfocused.focused = false;
        fixture.set_held_claims(vec![unfocused]);

        let drained = fixture
            .turn
            .state
            .start_next_queued_turn_off_lock_for_owner(
                &fixture.turn.session_id,
                false,
                false,
                Some(QueuedDrainOwner::Activation(owner)),
            )
            .expect("invalidated activation drain must not error");
        assert!(
            drained.is_none(),
            "invalidated activation owner must NOT promote the unrelated successor"
        );
        fixture.turn.record(|record| {
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(
                record.queued_prompts[0].pending_prompt.id, unrelated_id,
                "unrelated prompt must remain unpromoted at head when owner is invalidated"
            );
            assert!(record.engram.named_root_continuations.is_empty());
        });

        // Overlapping naming guards for the same work while boot is still
        // materializing predecessors: the first guard marks wake_session and
        // drops while the second is active; the second drops while
        // boot_queue_predecessors_ready is false -> wake is deferred into
        // engram_post_naming_boot_wakes (nothing drains early); once
        // resume_ready_named_root_continuations_after_boot runs, the deferred
        // wake drains the ordinary queued successor cleanly.
        {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
        }
        let store = fixture.store_key();
        let guard1 = EngramNamingWorkInFlightGuard::enter(
            &fixture.turn.state,
            &store,
            &fixture.binding.work_id,
            &fixture.turn.session_id,
        );
        let guard2 = EngramNamingWorkInFlightGuard::enter(
            &fixture.turn.state,
            &store,
            &fixture.binding.work_id,
            &fixture.turn.session_id,
        );
        {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            guard1.mark_wake_session_locked(&mut inner);
        }
        drop(guard1);
        // First guard exited while second is still alive: nothing woke yet, and
        // pending wake_sessions must still retain the session id.
        {
            let inner = fixture.turn.state.inner.lock().unwrap();
            let entry = inner
                .engram_naming_in_flight
                .get(&(store.clone(), fixture.binding.work_id.clone()))
                .expect("second guard keeps work in flight");
            assert_eq!(entry.count, 1);
            assert!(entry.wake_sessions.contains(&fixture.turn.session_id));
        }
        drop(guard2);
        // Last guard exited before boot_queue_predecessors_ready: wake must be
        // carried into engram_post_naming_boot_wakes rather than discarded or
        // dispatched early.
        {
            let inner = fixture.turn.state.inner.lock().unwrap();
            assert!(inner.engram_naming_in_flight.is_empty());
            assert!(
                inner
                    .engram_post_naming_boot_wakes
                    .contains(&fixture.turn.session_id),
                "pre-boot post-pruning wake must be carried across the boot barrier"
            );
        }
        fixture.turn.record(|record| {
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 1);
        });
        fixture
            .turn
            .state
            .resume_ready_named_root_continuations_after_boot();
        let woken = fixture.receive_next_prompt("boot readiness drains deferred post-naming wake");
        assert!(
            woken.prompt.contains("Unrelated prompt must NOT promote."),
            "{:?}",
            woken.prompt
        );
    }
}

#[test]
fn settled_sighting_fences_retain_all_live_roots_past_32_and_retire_on_invalidation() {
    let store = EngramAuthorityStoreKey {
        database_path: PathBuf::from("test-db"),
        project_id: "test-project".to_owned(),
    };
    let session_id = "session-settled-fence";
    let mut active_roots = Vec::new();
    let mut settled = Vec::new();
    for generation in 1..=40u64 {
        let claim_id = format!("claim-{generation}");
        active_roots.push(EngramWorkSourceRoot {
            store: store.clone(),
            work_id: format!("work-{generation}"),
            short_ref: format!("item-{generation}"),
            claim_id: claim_id.clone(),
            claim_fence: 1,
            root: format!("C:\\repo\\wt-{generation}"),
            common_dir_key: "common".to_owned(),
            named_by_session: session_id.to_owned(),
            named_at: "2026-12-04T00:00:00Z".to_owned(),
            generation,
        });
        record_settled_named_root_continuation(
            &mut settled,
            &active_roots,
            EngramNamedRootSettledKey {
                store: store.clone(),
                claim_id,
                generation,
            },
        );
    }
    // Every live root (all 40, past the old 32-entry ring cap) must keep its
    // consumed one-shot fence.
    assert_eq!(settled.len(), 40);
    assert!(settled.contains(&EngramNamedRootSettledKey {
        store: store.clone(),
        claim_id: "claim-1".to_owned(),
        generation: 1,
    }));

    // Retiring claim-1 from active_roots must prune claim-1's fence on the next
    // record while keeping all remaining active roots intact.
    active_roots.retain(|entry| entry.claim_id != "claim-1");
    record_settled_named_root_continuation(
        &mut settled,
        &active_roots,
        EngramNamedRootSettledKey {
            store: store.clone(),
            claim_id: "claim-2".to_owned(),
            generation: 2,
        },
    );
    assert_eq!(settled.len(), 39);
    assert!(!settled.contains(&EngramNamedRootSettledKey {
        store,
        claim_id: "claim-1".to_owned(),
        generation: 1,
    }));
}

#[test]
fn live_persistence_crash_after_handoff_never_replays_settle_sighting_and_blocks_requeue() {
    let fixture = ContinuationFixture::new("crash-after-handoff-settle-sighting");
    let claim = fixture.focused_claim();
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    fixture.set_held_claims(vec![claim.clone()]);

    // Turn 1 names the worktree and opens Turn 2 inside it.
    fixture
        .turn
        .begin("Turn 1 names worktree before crash-replay test.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let wt = fixture.add_clean_worktree("wt-crash-replay");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
    let _ = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json.clone(),
        "Turn 1 queues OpenNamedRoot",
    );
    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    let _turn2_prompt = fixture.receive_next_prompt("Turn 2 opens in named root");
    let turn2_ref = observed_turn_ref(&fixture.turn);

    // Turn 2 is open in the named root with no sighting yet; requesting
    // evaluation queues the receipted one-shot SettleSighting continuation.
    let named_root = named.root.clone().expect("named root path");
    let absent_reply = fixture.sighting_reply(
        &fixture.binding,
        &named_root,
        named.generation,
        json!({"state": "absent"}),
    );
    fixture
        .turn
        .transport
        .script_sighting_reads([Ok(absent_reply)]);
    let err = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json.clone(),
        "Turn 2 queues SettleSighting",
    );
    assert_eq!(
        err.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable)
    );
    assert!(
        err.message
            .contains("queued a one-shot host continuation that will run after this turn closes"),
        "{}",
        err.message
    );
    fixture.wait_for_queued_durability_settled();
    let settle_prompt_id = fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        let id = record.queued_prompts[0].pending_prompt.id.clone();
        assert_eq!(
            record
                .prompt_deliveries
                .get(&id)
                .map(|delivery| delivery.disposition),
            Some(PromptDeliveryDisposition::Pending)
        );
        id
    });

    // Hold post-promotion PersistRequest::Delta writes after the write-ahead
    // HandingOff record hits SQLite, modeling a host crash right after provider
    // handoff and before the promotion delta reaches disk.
    let held_delta_rx = fixture.persist_control.arm_hold_after_write_ahead();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn2_ref);
    let _turn3_prompt =
        fixture.receive_next_prompt("SettleSighting hands off to provider after write-ahead");
    phase_sync::receive(
        &held_delta_rx,
        "post-promotion delta held back to simulate crash before promotion commit",
    );

    // Reload directly from SQLite as of the crash: the durable write-ahead
    // HandingOff row must settle Ambiguous, retire the queued prompt so boot
    // never replays it, and preserve the SettleSighting one-shot fence.
    let reloaded_inner = load_state(&fixture.turn.state.persistence_path)
        .expect("SQLite load after simulated crash should succeed")
        .expect("persisted state should exist");
    let reloaded_record = reloaded_inner
        .sessions
        .iter()
        .find(|record| record.session.id == fixture.turn.session_id)
        .expect("reloaded session should exist");
    assert!(
        reloaded_record.queued_prompts.is_empty(),
        "crash-reloaded HandingOff continuation must be retired and never replayed"
    );
    assert!(
        reloaded_record.engram.named_root_continuations.is_empty(),
        "retired continuation metadata must be cleared"
    );
    assert_eq!(
        reloaded_record
            .prompt_deliveries
            .get(&settle_prompt_id)
            .map(|delivery| delivery.disposition),
        Some(PromptDeliveryDisposition::Ambiguous),
        "durable HandingOff row must settle Ambiguous on restart"
    );
    assert!(
        reloaded_record
            .engram
            .settled_named_root_continuations
            .contains(&EngramNamedRootSettledKey {
                store: fixture.store_key(),
                claim_id: fixture.binding.claim_id.clone(),
                generation: named.generation,
            }),
        "Ambiguous crash settlement must preserve the one-shot SettleSighting fence"
    );

    // Also verify manual requeue_rejected_prompt refuses a rejected named-root
    // continuation so it can never re-enter as an unscoped Orchestrator prompt.
    fixture.turn.record_mut(|record| {
        if let Some(delivery) = record.prompt_deliveries.get_mut(&settle_prompt_id) {
            delivery.disposition = PromptDeliveryDisposition::Rejected;
        }
    });
    let requeue_err = fixture
        .turn
        .state
        .requeue_rejected_prompt_delivery(&fixture.turn.session_id, &settle_prompt_id)
        .expect_err(
            "requeue_rejected_prompt_delivery must refuse one-shot named-root continuations",
        );
    assert!(
        requeue_err.to_string().contains("one-shot"),
        "{requeue_err:#}"
    );
}

#[test]
fn rename_in_flight_holds_stale_continuation_until_selection_staged_and_rechecks_off_lock_drop() {
    let fixture = ContinuationFixture::new("rename-in-flight-holds-successor");
    let claim = fixture.focused_claim();
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    fixture.set_held_claims(vec![claim.clone()]);

    fixture
        .turn
        .begin("Turn 1 names wt1 and queues continuation.");
    let wt1 = fixture.add_clean_worktree("wt-rename-hold-1");
    let wt2 = fixture.add_clean_worktree("wt-rename-hold-2");
    let named1 = fixture.name_root(&fixture.binding.work_id, Some(&wt1));
    let _ = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json,
        "Turn 1 queues gen-1 continuation",
    );
    fixture.wait_for_queued_durability_settled();

    // Queue a Human successor behind the gen-1 continuation, make the session
    // idle with the continuation ready (no waiting turn), and pause rename at
    // `after_naming_publication` — AFTER `engram_work_source_roots` already
    // holds gen 2 (`wt2`) and StateInner is released, BEFORE
    // `stage_engram_named_root_selection` runs.
    let successor_id = fixture.turn.record_mut(|record| {
        record.session.status = SessionStatus::Idle;
        record.engram.unadmitted_active_turn = None;
        for cont in record.engram.named_root_continuations.values_mut() {
            cont.wait_for_turn_ref = None;
        }
        let succ_id = "human-behind-rename".to_owned();
        record.queued_prompts.push_back(QueuedPromptRecord {
            source: QueuedPromptSource::Human,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: succ_id.clone(),
                timestamp: stamp_now(),
                text: "Human successor must wait until wt2 selection is staged.".to_owned(),
                expanded_text: None,
                source: None,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        });
        sync_pending_prompts(record);
        succ_id
    });

    let boundary_hit = Arc::new(AtomicBool::new(false));
    let state_for_hook = fixture.turn.state.clone();
    let session_for_hook = fixture.turn.session_id.clone();
    let hit_for_hook = boundary_hit.clone();
    let succ_for_hook = successor_id.clone();
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
        if boundary != "after_naming_publication" {
            return;
        }
        hit_for_hook.store(true, Ordering::SeqCst);
        // The replacement row (wt2, gen 2) is already installed in
        // `engram_work_source_roots`, so local-root matching for gen 1 is
        // false, yet `stage_engram_named_root_selection` has not run. A drain
        // here MUST hold the head rather than dropping gen 1 and launching the
        // Human successor with an old/unconfirmed selection.
        let promoted = state_for_hook
            .dispatch_next_queued_turn_with_prompt(&session_for_hook, false)
            .expect("drain during after_naming_publication must not error");
        assert!(
            promoted.is_none(),
            "drain during in-flight rename must hold the head and not launch the successor"
        );
        let inner = state_for_hook.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_for_hook).unwrap();
        let rec = &inner.sessions[idx];
        assert_eq!(
            rec.queued_prompts.len(),
            2,
            "old continuation must remain parked at the head while naming is in flight"
        );
        assert_eq!(rec.queued_prompts[1].pending_prompt.id, succ_for_hook);
    }));

    let named2 = fixture.name_root(&fixture.binding.work_id, Some(&wt2));
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
    assert!(
        boundary_hit.load(Ordering::SeqCst),
        "rename must have exercised after_naming_publication"
    );
    assert_ne!(named2.generation, named1.generation);

    // Once naming finishes staging wt2 (gen 2) and releases the in-flight
    // guard, the post-naming wake prunes/drains the Human successor WITH wt2
    // as its confirmed opening root!
    let successor_prompt = fixture
        .receive_next_prompt("Human successor drains after rename finishes staging wt2 selection");
    assert!(
        successor_prompt
            .prompt
            .contains("Human successor must wait until wt2 selection is staged."),
        "{:?}",
        successor_prompt.prompt
    );
    fixture.turn.record(|record| {
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Human successor turn must open with staged opening_root");
        let source_root = opening
            .source_root
            .as_ref()
            .expect("Human successor must open in the renamed wt2 root");
        assert_eq!(source_root.generation, named2.generation);
        assert_eq!(source_root.root, named2.root.as_deref().unwrap());
    });
}

#[test]
fn boot_gives_continuation_single_startup_owner_so_human_successor_never_strands() {
    let fixture = ContinuationFixture::new("boot-single-startup-owner-human-successor");
    let claim = fixture.focused_claim();
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    fixture.set_held_claims(vec![claim]);

    fixture.turn.begin("Turn 1 before restart.");
    let wt = fixture.add_clean_worktree("wt-boot-single-owner");
    let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
    let _ = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json,
        "Turn 1 queues continuation",
    );
    fixture.wait_for_queued_durability_settled();

    // Simulate reload with a stale continuation ahead of a durable Human
    // prompt (e.g., claim expired/root table no longer matches gen 1) and
    // `boot_queue_predecessors_ready = false`.
    let human_id = {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        inner.boot_queue_predecessors_ready = false;
        inner.engram_work_source_roots.clear();
        let idx = inner.find_session_index(&fixture.turn.session_id).unwrap();
        let record = &mut inner.sessions[idx];
        record.session.status = SessionStatus::Idle;
        record.engram.unadmitted_active_turn = None;
        for cont in record.engram.named_root_continuations.values_mut() {
            cont.wait_for_turn_ref = None;
        }
        let human_id = "durable-human-after-stale-cont".to_owned();
        record.queued_prompts.push_back(QueuedPromptRecord {
            source: QueuedPromptSource::Human,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: human_id.clone(),
                timestamp: stamp_now(),
                text: "Durable human prompt must never strand behind stale continuation."
                    .to_owned(),
                expanded_text: None,
                source: None,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        });
        sync_pending_prompts(record);
        assert!(
            !queue_has_orphaned_workflow(record),
            "named-root continuation must not qualify for orphaned-workflow startup drain"
        );
        assert!(
            engram_has_ready_named_root_continuation_for_boot(record),
            "continuation must be owned exclusively by resume_ready_named_root_continuations_after_boot"
        );
        human_id
    };

    // Even if `dispatch_orphaned_workflow_prompts` runs before or concurrently
    // with `resume_ready_named_root_continuations_after_boot`, it must leave
    // the continuation alone so the boot continuation drain drops the stale
    // head and re-enters the human-aware drain cleanly.
    fixture.turn.state.dispatch_orphaned_workflow_prompts();
    fixture.turn.record(|record| {
        assert_eq!(
            record.queued_prompts.len(),
            2,
            "orphaned-workflow pass must not consume the stale continuation"
        );
        assert_eq!(record.queued_prompts[1].pending_prompt.id, human_id);
    });

    fixture
        .turn
        .state
        .resume_ready_named_root_continuations_after_boot();
    fixture.turn.state.dispatch_orphaned_workflow_prompts();

    let delivered =
        fixture.receive_next_prompt("durable human prompt delivered by single startup owner");
    assert!(
        delivered
            .prompt
            .contains("Durable human prompt must never strand behind stale continuation."),
        "{:?}",
        delivered.prompt
    );
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
    });
}

/// Promotes the continuation at the head of the queue and leaves it handing
/// off, before its prompt is sent to the runtime. Returns its prompt id and
/// the started turn.
fn promote_the_queued_continuation_unsent(
    fixture: &ContinuationFixture,
) -> (String, StartedQueuedTurn) {
    use crate::prompt_queue::PromptDeliveryResume;

    let (cont_prompt_id, paused) = fixture.turn.record_mut(|record| {
        let id = record.queued_prompts[0].pending_prompt.id.clone();
        record.session.status = SessionStatus::Idle;
        record.engram.unadmitted_active_turn = None;
        for cont in record.engram.named_root_continuations.values_mut() {
            cont.wait_for_turn_ref = None;
        }
        let delivery = record.prompt_deliveries.get_mut(&id).unwrap();
        delivery.disposition = PromptDeliveryDisposition::HandingOff;
        delivery.write_ahead_acknowledged = true;
        let paused = record.orchestrator_auto_dispatch_blocked;
        if paused {
            delivery.resume = Some(PromptDeliveryResume {
                capacity_nonce: None,
                active_turn_generation: record.active_turn_generation,
                promoted_message_index: record.queued_prompts[0].promoted_message_index,
                attempt: delivery.attempt,
                intent: receipted_prompt_intent(&record.queued_prompts[0]),
                write_ahead: delivery.write_ahead.clone(),
                stop_generation: record.runtime_stop_generation,
                pause_epoch: record.auto_dispatch_pause_epoch,
            });
        }
        (id, paused)
    });
    let started = fixture
        .turn
        .state
        .dispatch_next_queued_turn_with_prompt(&fixture.turn.session_id, paused)
        .unwrap()
        .expect("continuation promotes after acknowledged write-ahead");
    assert!(started.is_named_root_continuation);
    assert_eq!(started.queued.pending_prompt.id, cont_prompt_id);
    (cont_prompt_id, started)
}

#[test]
fn graceful_shutdown_retires_promoted_continuation_instead_of_restoring_unscoped_prompt() {
    let fixture = ContinuationFixture::new("graceful-shutdown-retires-continuation");
    let claim = fixture.focused_claim();
    let held_json = ContinuationFixture::held_json_for(std::slice::from_ref(&claim));
    fixture.set_held_claims(vec![claim]);

    fixture
        .turn
        .begin("Turn 1 queues continuation before graceful shutdown.");
    let wt = fixture.add_clean_worktree("wt-shutdown-retire");
    let _named = fixture.name_root(&fixture.binding.work_id, Some(&wt));
    let _ = fixture.refuse_evaluation(
        &fixture.work_ref,
        &fixture.binding,
        held_json,
        "Turn 1 queues continuation",
    );
    fixture.wait_for_queued_durability_settled();

    // Promote the receipted continuation (leaving it HandingOff before provider
    // send) and invoke graceful shutdown retention.
    let (cont_prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);

    fixture
        .turn
        .state
        .hold_unsent_dispatch_for_shutdown(&started.dispatch);

    fixture.turn.record(|record| {
        assert!(
            record.queued_prompts.is_empty(),
            "graceful shutdown must retire the one-shot continuation instead of restoring an unscoped Orchestrator row"
        );
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(!queue_has_orphaned_workflow(record));
        let delivery = record
            .prompt_deliveries
            .get(&cont_prompt_id)
            .expect("retired continuation keeps terminal receipt");
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::Rejected);
        assert!(delivery.entry.is_none());
    });
    let err = fixture
        .turn
        .state
        .requeue_rejected_prompt_delivery(&fixture.turn.session_id, &cont_prompt_id)
        .expect_err("retired shutdown continuation must not be manually re-queued");
    assert!(err.to_string().contains("one-shot"), "{err:#}");
}

#[test]
fn cross_claim_rename_keeps_stale_continuation_as_barrier_until_selection_staged() {
    let fixture = ContinuationFixture::new("cross-claim-rename-barrier");
    let claim_a = fixture.focused_claim();
    let binding_b = uuid_control_work_binding(4, 1);
    let work_ref_b = "w-cross-claim-b".to_owned();
    let claim_b = EngramHeldClaim {
        work_id: binding_b.work_id.clone(),
        short_ref: work_ref_b.clone(),
        claim_id: binding_b.claim_id.clone(),
        claim_fence: binding_b.claim_fence,
        focused: true,
        control_binding: Some(binding_b.clone()),
    };
    let mut claim_a_unfocused = claim_a.clone();
    claim_a_unfocused.focused = false;
    fixture.turn.transport.register_named_root_run(&binding_b);

    // Turn 1 opens bound to claim A, then focus moves to claim B, which names
    // wt_b1 (creating a cross-claim pending_naming_selection) and queues an
    // OpenNamedRoot continuation for claim B plus a queued follow-up prompt.
    fixture
        .turn
        .begin("Turn 1 bound to claim A while renaming claim B.");
    fixture.set_held_claims(vec![claim_a_unfocused.clone(), claim_b.clone()]);
    let wt_b1 = fixture.add_clean_worktree("wt-cross-b1");
    let wt_b2 = fixture.add_clean_worktree("wt-cross-b2");
    let named_b1 = fixture.name_root(&binding_b.work_id, Some(&wt_b1));
    let held_b_json =
        ContinuationFixture::held_json_for(&[claim_a_unfocused.clone(), claim_b.clone()]);
    let _ = fixture.refuse_evaluation(
        &work_ref_b,
        &binding_b,
        held_b_json,
        "Turn 1 queues cross-claim OpenNamedRoot continuation for B",
    );
    fixture.wait_for_queued_durability_settled();

    let successor_id = fixture.turn.record_mut(|record| {
        let succ_id = "cross-claim-successor".to_owned();
        record.queued_prompts.push_back(QueuedPromptRecord {
            source: QueuedPromptSource::User,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: succ_id.clone(),
                timestamp: stamp_now(),
                text: "Cross-claim successor waits until B wt_b2 selection is staged.".to_owned(),
                expanded_text: None,
                source: None,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        });
        sync_pending_prompts(record);
        succ_id
    });

    // While renaming B from wt_b1 -> wt_b2 (claim A still bound!), the stale
    // B continuation MUST stay at the queue head through after_naming_publication
    // and stage_engram_named_root_selection's predecessor readback; only after
    // selection staging finishes is the stale B continuation pruned.
    let boundary_hit = Arc::new(AtomicBool::new(false));
    let state_for_hook = fixture.turn.state.clone();
    let session_for_hook = fixture.turn.session_id.clone();
    let hit_for_hook = boundary_hit.clone();
    let succ_for_hook = successor_id.clone();
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
        if boundary != "after_naming_publication" {
            return;
        }
        hit_for_hook.store(true, Ordering::SeqCst);
        let inner = state_for_hook.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_for_hook).unwrap();
        let rec = &inner.sessions[idx];
        assert_eq!(
            rec.queued_prompts.len(),
            2,
            "stale cross-claim continuation must stay at head until selection staging completes"
        );
        assert_eq!(rec.engram.named_root_continuations.len(), 1);
        assert_eq!(rec.queued_prompts[1].pending_prompt.id, succ_for_hook);
    }));

    let named_b2 = fixture.name_root(&binding_b.work_id, Some(&wt_b2));
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
    assert!(boundary_hit.load(Ordering::SeqCst));
    assert_ne!(named_b2.generation, named_b1.generation);

    // The newer name's own continuation is queued behind the successor.
    fixture.turn.record(|record| {
        assert_eq!(
            record.queued_prompts.len(),
            2,
            "stale B continuation is pruned once wt_b2 selection staging succeeds"
        );
        assert_eq!(record.queued_prompts[0].pending_prompt.id, successor_id);
        let continuation = record
            .engram
            .named_root_continuations
            .get(&record.queued_prompts[1].pending_prompt.id)
            .expect("the newer name's continuation follows the successor");
        assert_eq!(continuation.generation, named_b2.generation);
        assert_eq!(record.engram.named_root_continuations.len(), 1);
        let pending = record
            .engram
            .pending_naming_selection
            .as_ref()
            .expect("cross-claim wt_b2 selection must be staged");
        assert_eq!(pending.binding.claim_id, binding_b.claim_id);
        assert!(matches!(
            &pending.root,
            EngramNamedRootState::Bound { generation, .. } if *generation == named_b2.generation as i64
        ));
    });
}

// A root named during a turn takes effect at the next one. The host starts
// that turn itself: no prompt of the user's, no mailbox wake, and the turn's
// own prompt says the root is in effect.
#[test]
fn a_root_named_during_a_turn_opens_the_next_turn_in_it_without_a_prompt_or_a_wake() {
    let fixture = ContinuationFixture::new("naming-opens-next-turn");
    fixture
        .turn
        .begin("Turn 1 claims the work and names its worktree.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let worktree = fixture.add_clean_worktree("wt-naming-opens");

    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    let named_root = named.root.clone().expect("named root path");
    assert!(
        named.notice.contains("queued a one-shot host continuation")
            && named.notice.contains("end this turn"),
        "{}",
        named.notice
    );
    // The naming asked for no evaluation and read no sighting.
    assert_eq!(fixture.sighting_read_count(), 0);
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(
            record.queued_prompts[0].source,
            QueuedPromptSource::Orchestrator
        );
        let continuation = record
            .engram
            .named_root_continuations
            .get(&record.queued_prompts[0].pending_prompt.id)
            .expect("the queued prompt is the naming's continuation");
        assert_eq!(
            continuation.kind,
            EngramNamedRootContinuationKind::OpenNamedRoot
        );
        assert_eq!(continuation.generation, named.generation);
        assert_eq!(continuation.claim_id, fixture.binding.claim_id);
        assert_eq!(
            continuation.wait_for_turn_ref.as_deref(),
            Some(turn1_ref.as_str())
        );
    });
    // The running turn keeps the root it began with.
    fixture.assert_no_provider_prompt_dispatched();

    // Naming the same root again in this turn adds no second continuation.
    let again = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert_eq!(again.generation, named.generation);
    assert!(again.notice.contains("already queued"), "{}", again.notice);
    assert_eq!(fixture.turn.record(|record| record.queued_prompts.len()), 1);

    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    let next_prompt = fixture.receive_next_prompt("the naming's own continuation");
    assert!(
        next_prompt.prompt.contains(&fixture.work_ref)
            && next_prompt.prompt.contains("is in effect"),
        "{}",
        next_prompt.prompt
    );
    fixture.turn.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Active);
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Turn 2 opened with an observed root");
        assert_eq!(opening.binding.claim_id, fixture.binding.claim_id);
        let source_root = opening.source_root.as_ref().expect("Turn 2 source root");
        assert_eq!(source_root.root, named_root);
        assert_eq!(source_root.generation, named.generation);
    });

    // Turn 2 opened in the root, so naming it again there queues nothing.
    let kept = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert_eq!(kept.generation, named.generation);
    assert!(
        !kept.notice.contains("host continuation"),
        "{}",
        kept.notice
    );
    assert!(
        fixture
            .turn
            .record(|record| record.queued_prompts.is_empty())
    );
}

fn handoff_adopter(
    label: &str,
) -> (
    ContinuationFixture,
    EOCheckedTurn,
    PathBuf,
    EngramSourceRootResponse,
) {
    let mut fixture = ContinuationFixture::new(label);
    let tree = fixture.add_clean_worktree("wt-handoff-adopter");
    let original = fixture.name_root(&fixture.binding.work_id, Some(&tree));
    let project = fixture
        .turn
        .record(|record| record.session.project_id.clone().unwrap());
    let successor = create_test_project_session(
        &fixture.turn.state,
        Agent::Codex,
        &project,
        &fixture.turn.root,
    );
    let mut recipient = EOCheckedTurn::from_session(
        fixture.turn.state.clone(),
        successor,
        fixture.turn.root.clone(),
        fixture.turn.transport.clone(),
        fixture.turn._runtime_rx.clone(),
        fixture.turn.sources.clone(),
    );
    recipient.host = fixture.turn.host.clone();
    let former = std::mem::replace(&mut fixture.turn, recipient);
    serve_handoff_work_session(&fixture, &fixture.turn.session_id);

    // This turn opened before the recipient acquired the claim.
    fixture.set_held_claims(Vec::new());
    fixture.turn.transport.set_current_work_binding(None);
    fixture
        .turn
        .begin("Accept the handoff and adopt the existing source root.");
    fixture.binding.claim_fence += 1;
    let binding = &fixture.binding;
    fixture
        .turn
        .transport
        .enable_named_roots(&fixture.turn.session_id, binding);
    fixture.set_held_claims(vec![fixture.focused_claim()]);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(binding.clone()));
    (fixture, former, tree, original)
}

fn serve_handoff_work_session(fixture: &ContinuationFixture, session_id: &str) {
    fixture
        .turn
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .work_session_read_reply = Some(Ok(json!({
        "project_id": fixture.project_id,
        "session_id": session_id,
        "work_session": true,
        "capabilities": ["host_work_v1"],
    })));
}

#[test]
fn handoff_adopter_opens_the_kept_root_once() {
    let (fixture, former, tree, original) = handoff_adopter("handoff-adopter-opens");
    let binding = &fixture.binding;
    let root = original.root.as_ref().unwrap();
    let project = fixture
        .turn
        .record(|record| record.session.project_id.clone().unwrap());
    let earlier_adopter = create_test_project_session(
        &fixture.turn.state,
        Agent::Codex,
        &project,
        &fixture.turn.root,
    );
    let settled = EngramNamedRootSettledKey {
        store: fixture.store_key(),
        claim_id: binding.claim_id.clone(),
        generation: original.generation,
    };
    let (historical_name, historical_journal) = {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        // A previous holder consumed its one-shot settlement. Engram may
        // still report absence, so the successor has to honor that receipt.
        inner
            .session_mut(&earlier_adopter)
            .unwrap()
            .engram
            .settled_named_root_continuations
            .push(settled.clone());
        let entry = inner.engram_work_source_roots[0].clone();
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &entry.store,
            &entry.claim_id,
        )
        .unwrap();
        (entry, journal.confirmed.clone())
    };

    let adopted = fixture.name_root(&binding.work_id, Some(&tree));
    assert_eq!(adopted.generation, original.generation);
    assert_eq!(adopted.root.as_ref(), Some(root));
    assert!(
        adopted
            .notice
            .contains("queued a one-shot host continuation"),
        "{}",
        adopted.notice
    );
    let repeated = fixture.name_root(&binding.work_id, Some(&tree));
    assert!(
        repeated.notice.contains("already queued"),
        "{}",
        repeated.notice
    );
    let held = ContinuationFixture::held_json_for(&[fixture.focused_claim()]);
    let refusal = fixture.refuse_evaluation(
        &fixture.work_ref,
        binding,
        held,
        "adopting turn must still await the named-root opening",
    );
    assert_eq!(
        refusal.kind,
        Some(ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending)
    );
    assert_eq!(fixture.sighting_read_count(), 0);
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        let cont = record
            .engram
            .named_root_continuations
            .values()
            .next()
            .unwrap();
        assert_eq!(cont.kind, EngramNamedRootContinuationKind::OpenNamedRoot);
        assert_eq!(cont.claim_fence, binding.claim_fence);
    });
    {
        let inner = fixture.turn.state.inner.lock().unwrap();
        let mut selection = inner.engram_work_source_roots[0].clone();
        assert_eq!(selection.claim_fence, binding.claim_fence);
        selection.claim_fence = historical_name.claim_fence;
        assert_eq!(selection, historical_name);
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &selection.store,
            &selection.claim_id,
        )
        .unwrap();
        assert_eq!(journal.confirmed, historical_journal);
    }
    fixture.assert_no_provider_prompt_dispatched();

    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let prompt = fixture.receive_next_prompt("the recipient's only named-root continuation");
    assert!(prompt.prompt.contains("is in effect"), "{}", prompt.prompt);
    fixture.turn.record(|record| {
        let opening = record.engram.observed_opening().expect("recipient opening");
        assert_eq!(&opening.binding, binding);
        let source_root = opening.source_root.as_ref().expect("named opening");
        assert_eq!(&source_root.root, root);
        assert_eq!(source_root.generation, original.generation);
        assert!(record.queued_prompts.is_empty());
    });
    former.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(record.queued_prompts.is_empty());
    });

    let require_no_settlement_wake = || {
        fixture
            .turn
            .transport
            .script_sighting_reads([Ok(fixture.sighting_reply(
                binding,
                root,
                original.generation,
                json!({"state": "absent"}),
            ))]);
        let err = fixture.refuse_evaluation(
            &fixture.work_ref,
            binding,
            ContinuationFixture::held_json_for(&[fixture.focused_claim()]),
            "a prior holder already consumed settlement for this generation",
        );
        assert_eq!(
            err.kind,
            Some(ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable)
        );
        fixture
            .turn
            .record(|record| assert!(record.queued_prompts.is_empty()));
    };
    require_no_settlement_wake();
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&earlier_adopter).unwrap();
        assert!(inner.remove_session_at(index).is_some());
    }
    former.record(|record| {
        assert!(
            record
                .engram
                .settled_named_root_continuations
                .contains(&settled)
        )
    });
    require_no_settlement_wake();

    let kept = fixture.name_root(&binding.work_id, Some(&tree));
    assert!(
        !kept.notice.contains("host continuation"),
        "{}",
        kept.notice
    );
    let opened = observed_turn_ref(&fixture.turn);
    fixture.turn.end();
    let observed = fixture.wait_for_turn_report_settled(&opened);
    assert!(observed.iter().any(|request| {
        let basis = &request["occurrence"]["source_basis"];
        basis["workspace_id"] == root.as_str()
            && basis["source_root_generation"] == original.generation
            && basis["source_root_state"] == "named"
    }));
    fixture.wait_for_idle_worker();
    fixture.assert_no_provider_prompt_dispatched();

    let mut inner = fixture.turn.state.inner.lock().unwrap();
    let index = inner.find_session_index(&former.session_id).unwrap();
    assert!(inner.remove_session_at(index).is_some());
    assert!(
        inner
            .engram_work_source_roots
            .iter()
            .all(|root| root.generation != original.generation),
        "deleting the original namer retires even an adopted root generation"
    );
}

#[test]
fn handoff_adopter_loses_the_queued_opening_after_handoff_while_paused() {
    let (fixture, former, tree, original) = handoff_adopter("handoff-adopter-transfers");
    fixture
        .turn
        .record_mut(|record| record.set_auto_dispatch_blocked(true));
    let adopted = fixture.name_root(&fixture.binding.work_id, Some(&tree));
    assert_eq!(adopted.generation, original.generation);
    assert!(
        adopted.notice.contains("behind your paused queue"),
        "{}",
        adopted.notice
    );
    fixture.wait_for_queued_durability_settled();
    let adopting_turn = observed_turn_ref(&fixture.turn);
    fixture.turn.end();
    fixture.wait_for_turn_report_settled(&adopting_turn);
    fixture.wait_for_idle_worker();
    fixture.assert_no_provider_prompt_dispatched();
    fixture
        .turn
        .record(|record| assert_eq!(record.queued_prompts.len(), 1));

    // Engram transfers the claim back to the former holder before Resume.
    // The root still carries the recipient's fence until the holder adopts it.
    fixture.set_held_claims(Vec::new());
    fixture.turn.transport.set_current_work_binding(None);
    fixture
        .turn
        .record_mut(|record| record.set_auto_dispatch_blocked(false));
    let resumed = fixture
        .turn
        .state
        .dispatch_next_queued_turn(&fixture.turn.session_id, false)
        .expect("stale continuation retirement");
    assert!(resumed.is_none());
    fixture.turn.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
    });
    let kept = adopt_root_after_handoff_back(&fixture, &former, &tree);
    assert_eq!(kept.generation, adopted.generation);
    former.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(record.queued_prompts.is_empty());
    });
    fixture.assert_no_provider_prompt_dispatched();
}

fn adopt_root_after_handoff_back(
    fixture: &ContinuationFixture,
    former: &EOCheckedTurn,
    tree: &FsPath,
) -> EngramSourceRootResponse {
    let mut returned = fixture.focused_claim();
    returned.claim_fence += 1;
    let returned_binding = returned.control_binding.as_mut().unwrap();
    returned_binding.claim_fence = returned.claim_fence;
    serve_handoff_work_session(fixture, &former.session_id);
    fixture
        .turn
        .transport
        .enable_named_roots(&former.session_id, returned_binding);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(returned_binding.clone()));
    fixture.set_held_claims(vec![returned]);
    former
        .state
        .name_engram_source_root(
            &former.session_id,
            EngramSourceRootRequest {
                work: fixture.binding.work_id.clone(),
                path: Some(Some(tree.to_string_lossy().into_owned())),
            },
        )
        .expect("the new holder can keep the same root")
}

#[test]
fn handoff_adopter_loses_a_promoted_opening_before_provider_delivery() {
    let (fixture, former, tree, original) = handoff_adopter("handoff-after-promotion");
    let adopted = fixture.name_root(&fixture.binding.work_id, Some(&tree));
    assert_eq!(adopted.generation, original.generation);
    fixture.wait_for_queued_durability_settled();
    let (prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);
    let kept = adopt_root_after_handoff_back(&fixture, &former, &tree);
    assert_eq!(kept.generation, adopted.generation);
    // Even if the provider preparation has the earlier held answer, the
    // final locked validation sees the already acknowledged newer fence.
    fixture.set_held_claims(vec![fixture.focused_claim()]);
    let outcome = fixture.turn.state.deliver_queued_turn_dispatch(started);
    assert!(
        matches!(outcome, TurnDispatchDeliveryOutcome::Rejected(error)
        if error.message.contains("named-root continuation expired before delivery"))
    );
    fixture.turn.record(|record| {
        let delivery = &record.prompt_deliveries[&prompt_id];
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::Rejected);
        assert!(delivery.entry.is_none());
        assert!(record.queued_prompts.is_empty());
    });
    fixture.assert_no_provider_prompt_dispatched();
}

#[test]
fn promoted_opening_uses_the_held_revision_when_it_freezes_the_observation() {
    let (fixture, _former, tree, original) = handoff_adopter("handoff-revision-before-promotion");
    let adopted = fixture.name_root(&fixture.binding.work_id, Some(&tree));
    assert_eq!(adopted.generation, original.generation);
    fixture.wait_for_queued_durability_settled();

    let mut claim = fixture.focused_claim();
    let mut newer = fixture.binding.clone();
    newer.work_revision += 1;
    claim.control_binding = Some(newer.clone());
    fixture.set_held_claims(vec![claim]);

    let (_, started) = promote_the_queued_continuation_unsent(&fixture);
    fixture.turn.record(|record| {
        let opening = record.engram.observed_opening().expect("named opening");
        assert_eq!(opening.binding, newer);
        assert_eq!(
            opening.source_root.as_ref().unwrap().generation,
            original.generation
        );
    });
    let outcome = fixture.turn.state.deliver_queued_turn_dispatch(started);
    assert!(matches!(outcome, TurnDispatchDeliveryOutcome::Delivered));
    let prompt = fixture.receive_next_prompt("the verified named-root opening");
    assert!(prompt.prompt.contains("is in effect"), "{}", prompt.prompt);
}

#[test]
fn promoted_opening_retires_if_the_final_held_binding_has_a_new_revision() {
    let (fixture, _former, tree, original) = handoff_adopter("handoff-revision-after-promotion");
    let adopted = fixture.name_root(&fixture.binding.work_id, Some(&tree));
    assert_eq!(adopted.generation, original.generation);
    fixture.wait_for_queued_durability_settled();
    let (prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);
    let turn_ref = observed_turn_ref(&fixture.turn);
    let runtime = started.dispatch.runtime_token().clone();

    let mut claim = fixture.focused_claim();
    claim.control_binding.as_mut().unwrap().work_revision += 1;
    fixture.set_held_claims(vec![claim]);

    let outcome = fixture.turn.state.deliver_queued_turn_dispatch(started);
    assert!(
        matches!(outcome, TurnDispatchDeliveryOutcome::Rejected(error)
        if error.message.contains("named-root continuation expired before delivery"))
    );
    fixture.assert_no_provider_prompt_dispatched();
    fixture.turn.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(record.runtime.matches_runtime_token(&runtime));
        assert_eq!(
            record.prompt_deliveries[&prompt_id].disposition,
            PromptDeliveryDisposition::Rejected
        );
        assert!(record.engram.unadmitted_active_turn.is_none());
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .all(|job| job.trace.host_turn_ref != turn_ref)
        );
    });
}

#[test]
fn unfocused_promoted_opening_retires_without_sighting_and_drains_the_queue() {
    assert_unfocused_promoted_opening_retires(false);
}

#[test]
fn unfocused_resumed_opening_keeps_the_pause_and_does_not_overlap_a_check() {
    assert_unfocused_promoted_opening_retires(true);
}

fn assert_unfocused_promoted_opening_retires(paused: bool) {
    let fixture = ContinuationFixture::new(if paused {
        "unsent-resumed-named-opening"
    } else {
        "unsent-named-opening"
    });
    fixture.turn.begin("Name the root before changing focus.");
    let tree = fixture.add_clean_worktree("wt-unsent-opening");
    if paused {
        fixture
            .turn
            .record_mut(|record| record.pause_queue_for_operator_stop());
    }
    let pause_reason = fixture
        .turn
        .record(|record| record.queue_pause_reason.clone());
    fixture.name_root(&fixture.binding.work_id, Some(&tree));
    fixture.wait_for_queued_durability_settled();
    let other = test_session_id(&fixture.turn.state, Agent::Codex);
    let pending = Arc::new(EngramBasisCapture::default());
    {
        let mut check = super::super::turn_checks::finished_check(0, pending.clone());
        check.target.root = engram_worktree_root_path(&tree);
        check.target.directory = check.target.root.clone();
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        inner
            .session_mut(&other)
            .unwrap()
            .engram
            .active_turn_checks
            .push(check);
    }
    let overlapped = || {
        let inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].engram.active_turn_checks[0].overlapped
    };
    let (prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);
    assert!(!overlapped());
    let refused_turn = observed_turn_ref(&fixture.turn);
    let runtime = started.dispatch.runtime_token().clone();
    let queued = fixture
        .turn
        .state
        .dispatch_turn(
            &fixture.turn.session_id,
            SendMessageRequest {
                text: "The next ordinary prompt after an unsent continuation.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("ordinary successor queues behind promotion");
    assert!(matches!(queued, DispatchTurnResult::Queued));

    let mut claim = fixture.focused_claim();
    claim.focused = false;
    fixture.set_held_claims(vec![claim]);
    let outcome = fixture.turn.state.deliver_queued_turn_dispatch(started);
    assert!(
        matches!(outcome, TurnDispatchDeliveryOutcome::Rejected(error)
        if error.message.contains("named-root continuation expired before delivery"))
    );
    if paused {
        fixture.assert_no_provider_prompt_dispatched();
        assert!(
            !overlapped(),
            "the unsent continuation never overlapped the other check"
        );
    } else {
        let next = fixture.receive_next_prompt("the ordinary successor drains");
        assert!(
            next.prompt
                .contains("The next ordinary prompt after an unsent continuation.")
        );
        assert!(!next.prompt.contains("Host-owned continuation"));
    }
    fixture.turn.record(|record| {
        assert!(record.runtime.matches_runtime_token(&runtime));
        assert_eq!(
            record.prompt_deliveries[&prompt_id].disposition,
            PromptDeliveryDisposition::Rejected
        );
        assert_eq!(record.queued_prompts.len(), usize::from(paused));
        assert_eq!(record.orchestrator_auto_dispatch_blocked, paused);
        assert_eq!(record.queue_pause_reason, pause_reason);
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .all(|job| job.trace.host_turn_ref != refused_turn)
        );
        assert!(
            record
                .engram
                .unadmitted_reports
                .iter()
                .all(|report| report.host_turn_ref != refused_turn)
        );
    });
    fixture.wait_for_idle_worker();
    assert!(fixture.turn.transport.requests().iter().all(|request| {
        request.request["occurrence"]["host_turn_ref"] != refused_turn.as_str()
    }));
    pending.finish(None);
}

#[path = "acceptance_named_root_continuation/delete.rs"]
mod delete;

#[test]
fn stop_of_an_unsent_named_root_opening_does_not_record_a_sighting() {
    let fixture = ContinuationFixture::new("stop-unsent-named-opening");
    fixture
        .turn
        .begin("Name the root before stopping its continuation.");
    let tree = fixture.add_clean_worktree("wt-stop-unsent-opening");
    fixture.name_root(&fixture.binding.work_id, Some(&tree));
    fixture.wait_for_queued_durability_settled();
    let (prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);
    let stopped_turn = observed_turn_ref(&fixture.turn);
    fixture
        .turn
        .state
        .stop_session(&fixture.turn.session_id)
        .expect("operator Stop");
    let _ = fixture.turn.state.deliver_queued_turn_dispatch(started);
    fixture.assert_no_provider_prompt_dispatched();
    fixture.wait_for_idle_worker();
    fixture.turn.record(|record| {
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert_eq!(
            record.prompt_deliveries[&prompt_id].disposition,
            PromptDeliveryDisposition::Rejected
        );
        assert!(record.engram.unadmitted_active_turn.is_none());
        assert!(
            record
                .engram
                .unadmitted_reports
                .iter()
                .all(|report| report.host_turn_ref != stopped_turn)
        );
    });
    assert!(fixture.turn.transport.requests().iter().all(|request| {
        request.request["occurrence"]["host_turn_ref"] != stopped_turn.as_str()
    }));
}

// Between turns there is no running turn to wait out: whatever starts the
// next turn opens it in the named root, and the host queues nothing.
#[test]
fn a_root_named_between_turns_queues_no_continuation() {
    let fixture = ContinuationFixture::new("naming-between-turns");
    let worktree = fixture.add_clean_worktree("wt-between-turns");

    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    let named_root = named.root.clone().expect("named root path");
    assert!(
        !named.notice.contains("host continuation"),
        "{}",
        named.notice
    );
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
    });
    fixture.assert_no_provider_prompt_dispatched();

    fixture
        .turn
        .begin("The next turn, started by its own prompt.");
    fixture.turn.record(|record| {
        let source_root = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .and_then(|opening| opening.source_root.as_ref())
            .expect("the next turn opens in the named root");
        assert_eq!(source_root.root, named_root);
        assert_eq!(source_root.generation, named.generation);
    });
}

// A paused queue stays paused: the continuation is queued behind it and the
// naming's answer says what releases it.
#[test]
fn a_root_named_under_a_paused_queue_says_the_continuation_waits_for_the_queue() {
    let fixture = ContinuationFixture::new("naming-paused-queue");
    fixture
        .turn
        .begin("Turn 1 names its worktree under a paused queue.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let worktree = fixture.add_clean_worktree("wt-paused-queue");
    fixture.turn.record_mut(|record| {
        record.orchestrator_auto_dispatch_blocked = true;
    });

    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(
        named.notice.contains("paused queue") && named.notice.contains("resume the queue"),
        "{}",
        named.notice
    );
    assert_eq!(fixture.turn.record(|record| record.queued_prompts.len()), 1);

    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();
    fixture.assert_no_provider_prompt_dispatched();
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.engram.named_root_continuations.len(), 1);
        assert!(record.orchestrator_auto_dispatch_blocked);
    });
}

// The ended turn belonged to an item the session no longer holds, and in it
// the session claimed another item and named its root. That turn is not
// captured, and its refusal must not ask for the root to be named again: the
// name is installed and the host's own continuation opens the next turn in it.
#[test]
fn a_focus_change_to_an_item_named_in_the_ended_turn_asks_for_no_second_naming() {
    let fixture = ContinuationFixture::new("staged-name-focus-notice");
    let claim_a = fixture.focused_claim();
    let binding_b = uuid_control_work_binding(5, 1);
    let work_ref_b = "w-staged-b".to_owned();
    let claim_b = EngramHeldClaim {
        work_id: binding_b.work_id.clone(),
        short_ref: work_ref_b.clone(),
        claim_id: binding_b.claim_id.clone(),
        claim_fence: binding_b.claim_fence,
        focused: true,
        control_binding: Some(binding_b.clone()),
    };
    fixture.turn.transport.register_named_root_run(&binding_b);
    fixture.set_held_claims(vec![claim_a]);
    fixture
        .turn
        .begin("Turn 1 finishes item A and takes item B.");
    let turn1_ref = observed_turn_ref(&fixture.turn);

    // Item A is completed and released; item B is claimed, focused and named.
    fixture.set_held_claims(vec![claim_b.clone()]);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(binding_b.clone()));
    let worktree_b = fixture.add_clean_worktree("wt-staged-b");
    let named_b = fixture.name_root(&binding_b.work_id, Some(&worktree_b));
    let root_b = named_b.root.clone().expect("named root B");
    assert!(
        named_b
            .notice
            .contains("queued a one-shot host continuation"),
        "{}",
        named_b.notice
    );
    fixture.wait_for_queued_durability_settled();

    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    let prompt = fixture.receive_next_prompt("Turn 2 opens in item B's named root");
    assert!(
        prompt
            .prompt
            .contains("not captured because focus moved to w-staged-b")
            && prompt.prompt.contains("needs no second naming")
            && prompt.prompt.contains("is in effect")
            && !prompt
                .prompt
                .contains("No future source root was installed")
            && !prompt.prompt.contains("Name that work's root"),
        "{}",
        prompt.prompt
    );
    fixture.turn.record(|record| {
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Turn 2 opened with an observed root");
        assert_eq!(opening.binding.claim_id, binding_b.claim_id);
        assert_eq!(opening.source_root.as_ref().unwrap().root, root_b);
    });
}

// The same change of focus to an item the session has not named: the host
// starts no turn of its own, and the refusal says that the next ordinary turn
// belongs to the newly focused item.
#[test]
fn a_focus_change_to_an_item_without_a_name_refreshes_the_next_opening_for_it() {
    let fixture = ContinuationFixture::new("unnamed-focus-notice");
    let claim_a = fixture.focused_claim();
    let binding_b = uuid_control_work_binding(6, 1);
    let claim_b = EngramHeldClaim {
        work_id: binding_b.work_id.clone(),
        short_ref: "w-unnamed-b".to_owned(),
        claim_id: binding_b.claim_id.clone(),
        claim_fence: binding_b.claim_fence,
        focused: true,
        control_binding: Some(binding_b.clone()),
    };
    fixture.turn.transport.register_named_root_run(&binding_b);
    fixture.set_held_claims(vec![claim_a]);
    fixture
        .turn
        .begin("Turn 1 finishes item A and takes item B.");
    let turn1_ref = observed_turn_ref(&fixture.turn);

    fixture.set_held_claims(vec![claim_b]);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(binding_b.clone()));
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();
    // Nothing was named, so the host starts no turn of its own.
    fixture.assert_no_provider_prompt_dispatched();
    assert!(
        fixture
            .turn
            .record(|record| record.queued_prompts.is_empty())
    );

    let prompt = fixture
        .turn
        .begin_prompt("The next prompt carries the ended turn's refusal.")
        .prompt;
    assert!(
        prompt.contains("not captured because focus moved")
            && prompt.contains("refreshed for a later opening")
            && prompt.contains("Start another ordinary turn")
            && !prompt.contains("No future source root was installed"),
        "{prompt}"
    );
    fixture.turn.record(|record| {
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Turn 2 opened with an observed root");
        assert_eq!(opening.binding.claim_id, binding_b.claim_id);
        assert!(opening.source_root.is_none());
    });
}

// The naming answers for the root generation it acknowledged. A name that
// replaced it since is another naming's to answer for, so the stale one
// queues nothing, while the acknowledged one finds its continuation queued.
#[test]
fn a_naming_queues_nothing_for_a_root_generation_it_did_not_acknowledge() {
    let fixture = ContinuationFixture::new("naming-generation-filter");
    fixture.turn.begin("Turn 1 names its worktree.");
    let worktree = fixture.add_clean_worktree("wt-generation-filter");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(
        named
            .notice
            .contains("after any prompts already queued for this session"),
        "{}",
        named.notice
    );
    let store = fixture.store_key();
    let claim = fixture.focused_claim();
    let state = &fixture.turn.state;
    assert_eq!(
        state.queue_named_root_opening_continuation(
            &fixture.turn.session_id,
            &store,
            &claim,
            false,
            named.generation + 1,
        ),
        EngramNamedRootContinuationQueueOutcome::NotEligible
    );
    assert_eq!(
        state.queue_named_root_opening_continuation(
            &fixture.turn.session_id,
            &store,
            &claim,
            false,
            named.generation,
        ),
        EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: false }
    );
    assert_eq!(fixture.turn.record(|record| record.queued_prompts.len()), 1);
    fixture.wait_for_queued_durability_settled();
}

// A session that holds nothing when its turn opens claims an item and names
// its worktree in that turn. Nothing of that turn precedes the name, and the
// host still opens the next turn in the named root by itself.
#[test]
fn a_session_that_claims_and_names_in_one_turn_opens_the_next_turn_in_the_named_root() {
    let fixture = ContinuationFixture::new("claim-and-name-one-turn");
    fixture.turn.record_mut(|record| {
        record.engram.work_binding = None;
    });
    fixture.turn.transport.set_current_work_binding(None);
    fixture.set_held_claims(Vec::new());
    fixture
        .turn
        .begin("Turn 1 claims the work and names its worktree.");
    let turn1_ref = observed_turn_ref(&fixture.turn);

    fixture.set_held_claims(vec![fixture.focused_claim()]);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(fixture.binding.clone()));
    let worktree = fixture.add_clean_worktree("wt-claim-and-name");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    let named_root = named.root.clone().expect("named root path");
    assert!(
        named.notice.contains("queued a one-shot host continuation"),
        "{}",
        named.notice
    );
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        let continuation = record
            .engram
            .named_root_continuations
            .get(&record.queued_prompts[0].pending_prompt.id)
            .expect("the queued prompt is the naming's continuation");
        assert_eq!(
            continuation.kind,
            EngramNamedRootContinuationKind::OpenNamedRoot
        );
        assert_eq!(continuation.claim_id, fixture.binding.claim_id);
        assert_eq!(continuation.generation, named.generation);
    });

    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    let prompt = fixture.receive_next_prompt("Turn 2 opens in the named root");
    assert!(prompt.prompt.contains("is in effect"), "{}", prompt.prompt);
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        let opening = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .expect("Turn 2 opened with an observed root");
        assert_eq!(opening.binding.claim_id, fixture.binding.claim_id);
        let source_root = opening.source_root.as_ref().expect("Turn 2 source root");
        assert_eq!(source_root.root, named_root);
        assert_eq!(source_root.generation, named.generation);
    });
}

/// Turn 1 of a session bound to item A, in which it focuses item B and names
/// B's worktree, so the name is staged for the session's next opening.
/// Returns Turn 1's ref and the naming's answer.
fn stage_a_name_for_another_item(
    fixture: &ContinuationFixture,
    paused: bool,
) -> (String, EngramSourceRootResponse) {
    let claim_a = fixture.focused_claim();
    let binding_b = uuid_control_work_binding(7, 1);
    let claim_b = EngramHeldClaim {
        work_id: binding_b.work_id.clone(),
        short_ref: "w-discarded-b".to_owned(),
        claim_id: binding_b.claim_id.clone(),
        claim_fence: binding_b.claim_fence,
        focused: true,
        control_binding: Some(binding_b.clone()),
    };
    fixture.turn.transport.register_named_root_run(&binding_b);
    fixture.set_held_claims(vec![claim_a.clone()]);
    fixture.turn.begin("Turn 1 under item A.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    if paused {
        fixture.turn.record_mut(|record| {
            record.orchestrator_auto_dispatch_blocked = true;
        });
    }

    let mut claim_a_unfocused = claim_a;
    claim_a_unfocused.focused = false;
    fixture.set_held_claims(vec![claim_b, claim_a_unfocused]);
    let worktree_b = fixture.add_clean_worktree("wt-discarded-b");
    let named_b = fixture.name_root(&binding_b.work_id, Some(&worktree_b));
    fixture.wait_for_queued_durability_settled();
    fixture.turn.record(|record| {
        assert!(record.engram.pending_naming_selection.is_some());
    });
    (turn1_ref, named_b)
}
// The session's binding moves on after it staged a name for another item, so
// the next opening would discard the staged name. The host must not start a
// turn whose prompt says the named root is in effect: the continuation
// leaves the queue with a notice and the queue is not left parked on it.
#[test]
fn a_staged_name_the_next_opening_would_discard_starts_no_turn_in_its_name() {
    let fixture = ContinuationFixture::new("staged-name-discarded");
    let (turn1_ref, named_b) = stage_a_name_for_another_item(&fixture, false);
    assert!(
        named_b
            .notice
            .contains("queued a one-shot host continuation"),
        "{}",
        named_b.notice
    );
    // Item A's work revision moves forward: the binding the naming replaced
    // is no longer the session's.
    fixture.turn.record_mut(|record| {
        let binding = record
            .engram
            .work_binding
            .as_mut()
            .expect("Turn 1 runs under item A");
        binding.work_revision += 1;
    });

    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();
    assert!(
        fixture
            .turn
            .state
            .dispatch_next_queued_turn(&fixture.turn.session_id, false)
            .unwrap()
            .is_none()
    );
    fixture.assert_no_provider_prompt_dispatched();
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(
            record.session.messages.iter().any(|message| matches!(
                message,
                Message::Text {
                    author: Author::System,
                    text,
                    ..
                } if text.contains("was dropped without running")
                    && text.contains("cannot install the named root")
                    && text.contains("Name the root again")
                    && !text.contains("termal_evaluate_acceptance")
            )),
            "the transcript says why the host started no turn"
        );
    });
}

// The writer cannot confirm the continuation saved. Nothing promotes a
// prompt that is not known saved and nobody sent this one, so it must not
// stay at the head of the queue: it leaves with a notice, and the session's
// next prompt opens the next turn in the named root.
#[test]
fn a_continuation_that_cannot_be_confirmed_saved_leaves_the_queue_with_a_notice() {
    let fixture = ContinuationFixture::new("naming-unsaved-continuation");
    fixture
        .turn
        .begin("Turn 1 names its worktree while saves cannot be confirmed.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let worktree = fixture.add_clean_worktree("wt-unsaved");
    fixture
        .persist_control
        .fail_durability
        .store(true, Ordering::SeqCst);
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    let named_root = named.root.clone().expect("named root path");
    assert!(
        named.notice.contains("queued a one-shot host continuation"),
        "{}",
        named.notice
    );
    fixture.wait_for_queued_durability_settled();
    fixture
        .persist_control
        .fail_durability
        .store(false, Ordering::SeqCst);
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(record.queued_prompt_durability_holds.is_empty());
        assert!(
            record.session.messages.iter().any(|message| matches!(
                message,
                Message::Text {
                    author: Author::System,
                    text,
                    ..
                } if text.contains("could not confirm it was saved")
                    && text.contains("Deadline")
                    && text.contains("starts no turn")
            )),
            "the transcript says why the host started no turn"
        );
    });

    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();
    assert!(
        fixture
            .turn
            .state
            .dispatch_next_queued_turn(&fixture.turn.session_id, false)
            .unwrap()
            .is_none()
    );
    fixture.assert_no_provider_prompt_dispatched();

    fixture
        .turn
        .begin("The next prompt opens the next turn itself.");
    fixture.turn.record(|record| {
        let source_root = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .and_then(|opening| opening.source_root.as_ref())
            .expect("the next turn opens in the named root");
        assert_eq!(source_root.root, named_root);
        assert_eq!(source_root.generation, named.generation);
    });
}

/// Turn 1 of a session that named its worktree, with the naming's
/// continuation saved and an ordinary prompt queued behind it. Returns
/// Turn 1's ref and the naming's answer.
fn named_turn_with_a_prompt_behind_the_continuation(
    fixture: &ContinuationFixture,
    worktree: &str,
) -> (String, EngramSourceRootResponse) {
    fixture.turn.begin("Turn 1 names its worktree.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let worktree = fixture.add_clean_worktree(worktree);
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(
        named.notice.contains("queued a one-shot host continuation"),
        "{}",
        named.notice
    );
    fixture.wait_for_queued_durability_settled();
    let queued = fixture
        .turn
        .state
        .dispatch_turn(
            &fixture.turn.session_id,
            SendMessageRequest {
                text: "An ordinary prompt queued behind the continuation.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("the prompt queues behind the continuation");
    assert!(matches!(queued, DispatchTurnResult::Queued));
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 2);
        assert!(
            record
                .engram
                .named_root_continuations
                .contains_key(&record.queued_prompts[0].pending_prompt.id),
            "the continuation is ahead of the ordinary prompt"
        );
    });
    (turn1_ref, named)
}

/// The continuation left the queue unrun, the transcript says why with
/// `reason`, and the prompt it held back opened the next turn, in the named
/// root.
fn assert_unsent_continuation_released_the_prompt_behind_it(
    fixture: &ContinuationFixture,
    named: &EngramSourceRootResponse,
    reason: &str,
) {
    let prompt = fixture.receive_next_prompt("the prompt behind the retired continuation");
    assert!(
        prompt
            .prompt
            .contains("An ordinary prompt queued behind the continuation."),
        "{}",
        prompt.prompt
    );
    assert!(!prompt.prompt.contains("is in effect"), "{}", prompt.prompt);
    let named_root = named.root.clone().expect("named root path");
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(
            record.session.messages.iter().any(|message| matches!(
                message,
                Message::Text {
                    author: Author::System,
                    text,
                    ..
                } if text.contains("could not confirm its hand-off record was saved")
                    && text.contains(reason)
                    && text.contains("starts no turn")
            )),
            "the transcript says why the host started no turn"
        );
        let source_root = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| trace.opening_root.as_ref())
            .and_then(|opening| opening.source_root.as_ref())
            .expect("the next turn opens in the named root");
        assert_eq!(source_root.root, named_root);
        assert_eq!(source_root.generation, named.generation);
    });
    fixture.assert_no_provider_prompt_dispatched();
}

// The continuation was saved and its turn came up, but the record of its
// hand-off could not be confirmed saved, so it was not sent. Left pending it
// would wait for a drain nobody was told to bring, with every later prompt
// behind it: it leaves the queue with a notice, and the prompt queued behind
// it opens the next turn.
#[test]
fn a_continuation_whose_hand_off_record_cannot_be_saved_leaves_the_queue_with_a_notice() {
    let fixture = ContinuationFixture::new("naming-unsaved-hand-off");
    let (turn1_ref, named) =
        named_turn_with_a_prompt_behind_the_continuation(&fixture, "wt-unsaved-hand-off");
    fixture
        .persist_control
        .fail_write_ahead
        .store(true, Ordering::SeqCst);

    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    assert_unsent_continuation_released_the_prompt_behind_it(&fixture, &named, "Deadline");
    fixture
        .persist_control
        .fail_write_ahead
        .store(false, Ordering::SeqCst);
}

// The writer is gone when the continuation's turn comes up, so the record
// of its hand-off cannot even be asked for. The outcome is the same: the
// continuation leaves the queue with a notice, and the prompt queued behind
// it opens the next turn.
#[test]
fn a_continuation_whose_hand_off_record_cannot_be_requested_leaves_the_queue_with_a_notice() {
    let fixture = ContinuationFixture::new("naming-unrequested-hand-off");
    let (turn1_ref, named) =
        named_turn_with_a_prompt_behind_the_continuation(&fixture, "wt-unrequested-hand-off");
    // The writer stops while the host keeps running, so saves are made in
    // place and a request to the writer is refused at once.
    fixture.turn.state.shutdown_persist_blocking();
    fixture.turn.state.persist_settlement_lifetime.reopen();

    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    assert_unsent_continuation_released_the_prompt_behind_it(&fixture, &named, "WorkerStopped");
}

// Neither the record of the continuation's hand-off nor its retirement can
// be saved. Put back, it would wait at the head of the queue for a drain
// nothing brings, so it stays retired for the running host, with its notice.
#[test]
fn an_unsent_continuation_stays_retired_when_its_retirement_cannot_be_saved() {
    let fixture = ContinuationFixture::new("naming-unsaved-retirement");
    fixture.turn.begin("Turn 1 names its worktree.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    fixture.turn.record_mut(|record| {
        record.orchestrator_auto_dispatch_blocked = true;
    });
    let worktree = fixture.add_clean_worktree("wt-unsaved-retirement");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(named.notice.contains("paused queue"), "{}", named.notice);
    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();

    // The writer stops, so saves are made in place, and the session's row
    // refuses every one of them.
    let state = &fixture.turn.state;
    state.shutdown_persist_blocking();
    state.persist_settlement_lifetime.reopen();
    let connection = rusqlite::Connection::open(state.persistence_path.as_path()).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_session_row BEFORE UPDATE ON sessions WHEN NEW.id='{}' BEGIN SELECT RAISE(ABORT,'session row fault'); END;",
            fixture.turn.session_id
        ))
        .unwrap();
    drop(connection);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&fixture.turn.session_id)
            .expect("fixture session");
        let prompt_id = inner.sessions[index].queued_prompts[0]
            .pending_prompt
            .id
            .clone();
        assert!(
            !state.begin_prompt_delivery_write_ahead_locked(
                &mut inner, index, &prompt_id, false, None
            ),
            "a hand-off whose record cannot be requested does not begin"
        );
    }

    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(
            record.session.messages.iter().any(|message| matches!(
                message,
                Message::Text {
                    author: Author::System,
                    text,
                    ..
                } if text.contains("could not confirm its hand-off record was saved")
                    && text.contains("WorkerStopped")
                    && text.contains("starts no turn")
            )),
            "the transcript says why the host started no turn"
        );
    });
    fixture.assert_no_provider_prompt_dispatched();
}

// Runtime observation is switched off while Turn 1 runs. A turn that opened
// observed keeps its trace, but the naming promises its continuation only
// under observation, so it queues nothing and promises nothing.
#[test]
fn a_naming_after_runtime_observation_was_switched_off_queues_nothing() {
    let fixture = ContinuationFixture::new("naming-observation-off-mid-turn");
    fixture.turn.begin("Turn 1 opens observed.");
    fixture.set_runtime_observation(false);
    let worktree = fixture.add_clean_worktree("wt-observation-off-mid-turn");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(
        !named.notice.contains("host continuation"),
        "{}",
        named.notice
    );
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.named_root_continuations.is_empty());
    });
    fixture.assert_no_provider_prompt_dispatched();
}

// Runtime observation is switched off after the naming queued its
// continuation. The continuation was promised, so it still opens the next
// turn, and its prompt promises no measurement.
#[test]
fn a_queued_continuation_still_runs_after_runtime_observation_is_switched_off() {
    let fixture = ContinuationFixture::new("naming-observation-off-after-queue");
    fixture.turn.begin("Turn 1 names its worktree.");
    let worktree = fixture.add_clean_worktree("wt-observation-off-after-queue");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(
        named.notice.contains("queued a one-shot host continuation"),
        "{}",
        named.notice
    );
    fixture.wait_for_queued_durability_settled();
    fixture.set_runtime_observation(false);

    fixture.turn.end();
    let prompt = fixture.receive_next_prompt("the continuation promised by the naming");
    assert!(prompt.prompt.contains("is in effect"), "{}", prompt.prompt);
    assert!(
        prompt.prompt.contains("source-basis line"),
        "{}",
        prompt.prompt
    );
    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
    });
}
/// A paused session that named its worktree in a turn and has an ordinary
/// prompt queued ahead of the naming's continuation, after that turn ended.
fn paused_queue_with_a_prompt_and_a_continuation(label: &str) -> (ContinuationFixture, String) {
    let fixture = ContinuationFixture::new(label);
    fixture.turn.begin("Turn 1 names its worktree.");
    let turn1_ref = observed_turn_ref(&fixture.turn);
    let queued = fixture
        .turn
        .state
        .dispatch_turn(
            &fixture.turn.session_id,
            SendMessageRequest {
                text: "An ordinary prompt queued during Turn 1.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("the prompt queues behind the running turn");
    assert!(matches!(queued, DispatchTurnResult::Queued));
    fixture.turn.record_mut(|record| {
        record.orchestrator_auto_dispatch_blocked = true;
    });
    let worktree = fixture.add_clean_worktree("wt-association-reset");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(named.notice.contains("paused queue"), "{}", named.notice);
    fixture.wait_for_queued_durability_settled();
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();
    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 2);
        assert_eq!(record.engram.named_root_continuations.len(), 1);
    });
    let project_id = fixture.turn.record(|record| {
        record
            .session
            .project_id
            .clone()
            .expect("the session has a project")
    });
    (fixture, project_id)
}

// The project's Engram association ends while the continuation is still
// queued. The continuation belongs to the ended association: left queued it
// would run as an ordinary prompt saying that a root of that association is
// in effect. It leaves the queue with the association; the ordinary prompt
// stays, and the session's next prompt carries the line that says so.
#[test]
fn an_association_reset_retires_the_queued_continuation_and_keeps_ordinary_prompts() {
    let (fixture, project_id) =
        paused_queue_with_a_prompt_and_a_continuation("naming-association-reset");
    fixture
        .turn
        .state
        .update_project_engram_settings(
            &project_id,
            EngramProjectSettings {
                enabled: false,
                ..EngramProjectSettings::default()
            },
        )
        .expect("disabling Engram should succeed");

    fixture.turn.record(|record| {
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(
            record.queued_prompts[0].pending_prompt.text,
            "An ordinary prompt queued during Turn 1."
        );
        assert!(record.engram.named_root_continuations.is_empty());
        assert!(
            record
                .queued_prompt_durability_holds
                .keys()
                .all(|prompt_id| *prompt_id == record.queued_prompts[0].pending_prompt.id),
            "no hold is left for the retired continuation"
        );
        let line = record
            .engram
            .pending_source_root_line
            .clone()
            .expect("the next prompt carries the reset's lines");
        assert!(
            line.contains("Named-root continuation for")
                && line.contains("Engram association ended")
                && line.contains("starts no turn"),
            "{line}"
        );
    });
    fixture.assert_no_provider_prompt_dispatched();
}

// The settings write fails, so the association did not end: the continuation
// is back in the queue behind the ordinary prompt, still a continuation.
#[test]
fn an_association_reset_that_fails_to_save_puts_the_queued_continuation_back() {
    let (fixture, project_id) =
        paused_queue_with_a_prompt_and_a_continuation("naming-association-reset-rollback");
    let before = fixture.turn.record(|record| {
        (
            serde_json::to_value(&record.queued_prompts).unwrap(),
            record.engram.named_root_continuations.clone(),
        )
    });
    // With the writer stopped the settings write is made in place, so its
    // failure comes back to the caller.
    fixture.turn.state.shutdown_persist_blocking();
    let connection =
        rusqlite::Connection::open(fixture.turn.state.persistence_path.as_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_association_reset BEFORE UPDATE ON state_metadata_units
        WHEN NEW.field_name='projects' BEGIN SELECT RAISE(ABORT,'association reset fault'); END;",
        )
        .unwrap();
    drop(connection);

    let error = match fixture.turn.state.update_project_engram_settings(
        &project_id,
        EngramProjectSettings {
            enabled: false,
            ..EngramProjectSettings::default()
        },
    ) {
        Err(error) => error,
        Ok(_) => panic!("the settings write must fail"),
    };
    assert!(
        error.message.contains("association reset fault"),
        "{}",
        error.message
    );
    fixture.turn.record(|record| {
        assert_eq!(
            serde_json::to_value(&record.queued_prompts).unwrap(),
            before.0
        );
        assert_eq!(record.engram.named_root_continuations, before.1);
        assert!(record.engram.work_binding.is_some());
    });
    fixture.assert_no_provider_prompt_dispatched();
}

// The reset has other lines for the next prompt, here four turns whose
// capture it cut short, and only a few lines are kept. The line that says
// the continuation was dropped is among them.
#[test]
fn an_association_reset_keeps_the_retirement_line_among_its_other_lines() {
    let fixture = ContinuationFixture::new("naming-association-reset-lines");
    let (turn1_ref, named_b) = stage_a_name_for_another_item(&fixture, true);
    assert!(
        named_b.notice.contains("paused queue"),
        "{}",
        named_b.notice
    );
    fixture.turn.end();
    let _ = fixture.wait_for_turn_report_settled(&turn1_ref);
    fixture.wait_for_idle_worker();
    let project_id = fixture.turn.record_mut(|record| {
        assert_eq!(record.engram.named_root_continuations.len(), 1);
        let selection = record
            .engram
            .pending_naming_selection
            .as_mut()
            .expect("the name is still staged");
        for turn in 0..4 {
            selection.predecessors.push(EngramNamingPredecessor {
                turn_ref: format!("uncaptured-turn-{turn}"),
                scope: None,
                adoptable: false,
                capture_durable: false,
                terminal_no_report: None,
            });
        }
        record
            .session
            .project_id
            .clone()
            .expect("the session has a project")
    });

    fixture
        .turn
        .state
        .update_project_engram_settings(
            &project_id,
            EngramProjectSettings {
                enabled: false,
                ..EngramProjectSettings::default()
            },
        )
        .expect("disabling Engram should succeed");

    fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        let line = record
            .engram
            .pending_source_root_line
            .clone()
            .expect("the next prompt carries the reset's lines");
        assert!(line.contains("uncaptured-turn-3"), "{line}");
        assert!(
            line.contains("Named-root continuation for")
                && line.contains("Engram association ended")
                && line.contains("starts no turn"),
            "{line}"
        );
    });
}

// The association ends after the continuation was promoted and before its
// prompt reached the runtime, and the host then shuts down. The unsent
// continuation stays one-shot: it is retired, as it is without the reset,
// not put back in the queue as an ordinary prompt saying that a root of the
// ended association is in effect.
#[test]
fn an_association_reset_keeps_a_promoted_continuation_one_shot_through_shutdown() {
    let fixture = ContinuationFixture::new("association-reset-promoted-continuation");
    fixture.turn.begin("Turn 1 names its worktree.");
    let worktree = fixture.add_clean_worktree("wt-reset-promoted");
    let named = fixture.name_root(&fixture.binding.work_id, Some(&worktree));
    assert!(
        named.notice.contains("queued a one-shot host continuation"),
        "{}",
        named.notice
    );
    fixture.wait_for_queued_durability_settled();
    let (cont_prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);
    let project_id = fixture.turn.record(|record| {
        record
            .session
            .project_id
            .clone()
            .expect("the session has a project")
    });

    fixture
        .turn
        .state
        .update_project_engram_settings(
            &project_id,
            EngramProjectSettings {
                enabled: false,
                ..EngramProjectSettings::default()
            },
        )
        .expect("disabling Engram should succeed");
    fixture
        .turn
        .state
        .hold_unsent_dispatch_for_shutdown(&started.dispatch);

    fixture.turn.record(|record| {
        assert!(
            record.queued_prompts.is_empty(),
            "the unsent continuation is not put back as an ordinary prompt"
        );
        let delivery = record
            .prompt_deliveries
            .get(&cont_prompt_id)
            .expect("the retired continuation keeps its terminal receipt");
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::Rejected);
        assert!(delivery.entry.is_none());
    });
}
