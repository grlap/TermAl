// Owns the tests of when a receipted prompt promoted on a Codex session
// counts as written to Codex: only the turn/start request carries the prompt,
// so a turn that fails before that write (a failed thread registration or
// runtime-config save) leaves the receipt rejected with its retry entry,
// never ambiguous, and a receipt settled before the write keeps the writer
// from writing it; a failed turn/start write stays ambiguous. Does not own
// the receipt's other paths (src/tests/prompt_delivery.rs) or the Codex
// protocol itself (src/tests/shared_codex*.rs). New module beside
// src/tests/prompt_delivery.rs, whose delivery writer it uses.
use super::prompt_delivery::{DeliveryWriter, HeldFence};
use super::*;

/// A receipted prompt promoted through the real queue on an idle Codex
/// session whose shared runtime is a test channel: the promotion's prompt
/// command, as the runtime's writer thread receives it.
struct PromotedCodexReceipt {
    state: AppState,
    session: String,
    runtime: SharedCodexRuntime,
    id: String,
    command: CodexPromptCommand,
    writer: Option<DeliveryWriter>,
    _write_ahead: Box<PersistFence>,
    _process: Arc<SharedChild>,
}

impl PromotedCodexReceipt {
    fn new(label: &str) -> Self {
        Self::prepare(label, false, false).0
    }

    fn prepare(
        label: &str,
        restored_resume: bool,
        native_wait: bool,
    ) -> (
        Self,
        Option<QueuedTurnOwner>,
        mpsc::Receiver<CodexRuntimeCommand>,
    ) {
        let mut state = test_app_state();
        let writer = DeliveryWriter::attach(&mut state);
        let session = test_session_id(&state, Agent::Codex);
        let (runtime, input_rx, process) =
            test_shared_codex_runtime(&format!("receipted-codex-{label}"));
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
                runtime_id: runtime.runtime_id.clone(),
                input_tx: runtime.input_tx.clone(),
                process: process.clone(),
                shared_session: Some(SharedCodexSessionHandle {
                    runtime: runtime.clone(),
                    session_id: session.clone(),
                }),
            });
            record.session.status = SessionStatus::Idle;
        }
        let id = if native_wait {
            let mut inner = state.inner.lock().unwrap();
            inner
                .delegation_waits
                .push(super::session_stop_idle_wait::seeded_delegation_wait(
                    "exit-before-write",
                    &session,
                ));
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            state.commit_locked(&mut inner).unwrap();
            refresh.dispatch_parents[0].1.clone()
        } else {
            let mut inner = state.inner.lock().unwrap();
            let prompt = PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                text: format!("a receipted Codex prompt ({label})"),
                expanded_text: None,
                source: None,
            };
            let id = prompt.id.clone();
            let index = inner.find_session_index(&session).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_receipted_orchestrator_prompt_on_record(record, prompt, Vec::new());
            if restored_resume {
                // The real shutdown/reload witness lives in round_five. Here
                // retain its promoted, Pending, exact-content-held shape so
                // the same Resume can reach the actual Codex write boundary.
                record.set_auto_dispatch_blocked(true);
                let queued = record.queued_prompts[0].clone();
                let position = push_message_on_record(
                    record,
                    Message::Text {
                        id: id.clone(),
                        timestamp: queued.pending_prompt.timestamp.clone(),
                        author: Author::You,
                        text: queued.pending_prompt.text.clone(),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
                record.queued_prompts[0].promoted_message_index =
                    Some(global_message_index(record, position));
                let content = queued_prompt_durability_content(&record.queued_prompts[0]);
                record
                    .queued_prompt_durability_holds
                    .get_mut(&id)
                    .unwrap()
                    .content = content;
            }
            state.commit_locked(&mut inner).unwrap();
            id
        };
        assert!(state.request_queued_prompt_durability(&session, &id));
        writer.take(HeldFence::Durability).finish(Ok(()));
        if restored_resume {
            let wait = phase_sync::PollGuard::new();
            loop {
                let acknowledged = {
                    let inner = state.inner.lock().unwrap();
                    inner.sessions[inner.find_session_index(&session).unwrap()]
                        .queued_prompt_durability_holds[&id]
                        .acknowledged
                };
                if acknowledged {
                    break;
                }
                wait.wait("the restored prompt's exact content hold is acknowledged");
            }
            assert!(matches!(
                state.resume_local_session_queue(&session, None).unwrap(),
                Some(TurnDispatchDeliveryOutcome::Scheduled)
            ));
        }
        let write_ahead = writer.take(HeldFence::WriteAhead);
        let nonce = Self::receipt_of(&state, &session, &id).write_ahead;
        let resume_owner = restored_resume.then(|| {
            let inner = state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
            assert!(record.queued_prompts[0].promoted_message_index.is_some());
            assert_eq!(
                record.prompt_deliveries[&id].runtime_write,
                PromptRuntimeWrite::Untracked
            );
            assert!(prompt_delivery_resume_holds(record, &id));
            assert_eq!(ordinary_queue_position(record), Some(0));
            record.prompt_deliveries[&id]
                .resume
                .as_ref()
                .unwrap()
                .owner(&id)
        });
        // The acknowledgement promotes the head and hands its command to the
        // Codex runtime's writer thread.
        state.settle_prompt_delivery_write_ahead(&session, &id, &nonce, Ok(()));
        let command = match recv_within_guard(&input_rx, "the promoted prompt command") {
            Ok(CodexRuntimeCommand::Prompt { command, .. }) => command,
            Ok(_) => panic!("the runtime received another command first"),
            Err(error) => panic!("the promoted prompt command did not arrive: {error:?}"),
        };
        let delivery = Self::receipt_of(&state, &session, &id);
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::HandingOff);
        assert_eq!(
            delivery.turn_generation,
            Some(command.active_turn_generation),
            "promoted"
        );
        let fixture = Self {
            state,
            session,
            runtime,
            id,
            command,
            writer: Some(writer),
            _write_ahead: write_ahead,
            _process: process,
        };
        (fixture, resume_owner, input_rx)
    }

    fn receipt_of(state: &AppState, session: &str, id: &str) -> PromptDelivery {
        let inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(session).unwrap();
        inner.sessions[index].prompt_deliveries[id].clone()
    }

    fn receipt(&self) -> PromptDelivery {
        Self::receipt_of(&self.state, &self.session, &self.id)
    }

    /// From here every save fails: the writer is gone, so commits fall back
    /// to a synchronous save into a directory. Returns that directory and the
    /// path to restore.
    fn fail_saves(&mut self, label: &str) -> (PathBuf, Arc<PathBuf>) {
        drop(self.writer.take());
        let failing =
            test_temp_dir().join(format!("termal-receipted-codex-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&failing).expect("the failing persistence directory exists");
        let original =
            std::mem::replace(&mut self.state.persistence_path, Arc::new(failing.clone()));
        (failing, original)
    }

    /// Saves work again, under a fresh writer: the rejected prompt re-queues
    /// under a new id with a fresh durability prerequisite.
    fn assert_requeues(mut self, failing: PathBuf, original: Arc<PathBuf>) {
        self.state.persistence_path = original;
        let writer = DeliveryWriter::attach(&mut self.state);
        let new_id = self
            .state
            .requeue_rejected_prompt_delivery(&self.session, &self.id)
            .expect("the rejected prompt re-queues");
        assert_ne!(new_id, self.id);
        drop(writer.take(HeldFence::Durability));
        drop(writer);
        self.finish();
        // State clones taken while saves failed hold this path: it goes
        // only after all of them.
        remove_test_directory(failing);
    }

    /// Ends the test only after every thread it started (a reply waiter, a
    /// fence's settlement thread) has released the state.
    fn finish(self) {
        let Self {
            state,
            writer,
            _write_ahead,
            runtime,
            _process,
            ..
        } = self;
        drop(writer);
        drop(_write_ahead);
        drop(runtime);
        drop(_process);
        release_state(state);
    }
}

#[test]
fn a_restored_promoted_resume_delivers_once_and_cannot_replay_after_its_provider_write() {
    let (promoted, owner, input) =
        PromotedCodexReceipt::prepare("restored-resume-write", true, false);
    let owner = owner.expect("the restored head was owned by its explicit Resume");
    let nonce = promoted.receipt().write_ahead;
    assert!(
        matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "the Untracked continuation promoted exactly one command"
    );
    let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let mut wire = Vec::new();
    handle_shared_codex_start_turn(
        &mut wire,
        &pending,
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    )
    .expect("the first prompt-carrying write completes");
    let writes = String::from_utf8(wire.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|message| message["method"] == "turn/start")
        .count();
    assert_eq!(writes, 1);
    assert_eq!(promoted.receipt().runtime_write, PromptRuntimeWrite::Begun);
    let written_bytes = wire.len();

    // A late copy of the same write-ahead callback, another Resume and the
    // already queued provider command all retain the original attempt.
    // None may turn a completed provider write into another delivery.
    promoted
        .state
        .dispatch_after_write_ahead(&promoted.session, &promoted.id, &nonce, Some(owner));
    promoted.state.return_unpromoted_write_ahead_to_pending(
        &promoted.session,
        &promoted.id,
        &nonce,
    );
    promoted
        .state
        .resume_local_session_queue(&promoted.session, None)
        .unwrap();
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let _ = handle_shared_codex_start_turn(
        &mut wire,
        &pending,
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    );
    assert_eq!(
        wire.len(),
        written_bytes,
        "the completed attempt is never written twice"
    );
    assert_eq!(promoted.receipt().runtime_write, PromptRuntimeWrite::Begun);
    promoted
        .state
        .fail_turn_if_runtime_matches(
            &promoted.session,
            &RuntimeToken::Codex(promoted.runtime.runtime_id.clone()),
            "the provider write completed without an acceptance reply",
        )
        .unwrap();
    assert_eq!(
        promoted.receipt().disposition,
        PromptDeliveryDisposition::Ambiguous
    );
    promoted
        .state
        .resume_local_session_queue(&promoted.session, None)
        .unwrap();
    assert!(
        !input
            .try_iter()
            .any(|command| matches!(command, CodexRuntimeCommand::Prompt { .. })),
        "an idle Resume cannot replay the completed, unacknowledged write"
    );
    assert!(
        promoted
            .state
            .inner
            .lock()
            .unwrap()
            .sessions
            .iter()
            .find(|record| record.session.id == promoted.session)
            .unwrap()
            .queued_prompts
            .is_empty()
    );
    refuse_turn_start(&pending);
    drop(input);
    promoted.finish();
}

/// Drops `state` and waits for its temp root's removal receipt, which comes
/// only once the last clone of the state is gone.
fn release_state(state: AppState) {
    let cleaned = state
        .test_temp_root
        .as_ref()
        .expect("the test state owns its temp root")
        .observe_cleanup();
    drop(state);
    phase_sync::receive(&cleaned, "every clone of the test state is released")
        .expect("the test state's temp root is removed");
}

/// Answers a written turn/start with a refusal, so its reply waiter ends now.
fn refuse_turn_start(pending_requests: &CodexPendingRequestMap) {
    let (_request_id, reply) = take_pending_codex_request(pending_requests);
    reply
        .send(Err(CodexResponseError::JsonRpc(
            "refused at the end of the test".to_owned(),
        )))
        .unwrap();
}

fn assert_rejected_with_retry_entry(delivery: &PromptDelivery, what: &str) {
    assert_eq!(
        delivery.disposition,
        PromptDeliveryDisposition::Rejected,
        "{what}: the prompt was not written to Codex: {:?}",
        delivery.reason
    );
    assert!(delivery.entry.is_some(), "{what}: the retry entry stays");
}

/// A runtime-config save that fails before turn/start fails the turn without
/// writing the prompt: the receipt is rejected, not ambiguous, and re-queues.
#[test]
fn a_codex_runtime_config_save_failure_before_turn_start_rejects_the_receipted_prompt() {
    let mut promoted = PromotedCodexReceipt::new("config-save");
    let (failing, original) = promoted.fail_saves("config-save");
    let mut wire = Vec::new();
    handle_shared_codex_start_turn(
        &mut wire,
        &Arc::new(Mutex::new(HashMap::new())),
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    )
    .expect("a failed save fails the turn, not the runtime");
    assert!(
        !String::from_utf8_lossy(&wire).contains("turn/start"),
        "turn/start was never written"
    );
    assert_rejected_with_retry_entry(&promoted.receipt(), "runtime-config save");
    promoted.assert_requeues(failing, original);
}

/// A thread registration save that fails after thread/start drops the
/// prompt parked on the setup before any turn/start: the receipt is
/// rejected, not ambiguous, and re-queues.
#[test]
fn a_codex_thread_registration_save_failure_rejects_the_receipted_prompt() {
    let mut promoted = PromotedCodexReceipt::new("registration-save");
    // Saves fail from before the prompt command, as in
    // shared_codex_thread_setup_persist_failure_does_not_tear_down_runtime.
    let (failing, original) = promoted.fail_saves("registration-save");
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let (input_tx, input_rx) = mpsc::channel::<CodexRuntimeCommand>();
    let mut wire = Vec::new();
    handle_shared_codex_prompt_command(
        &mut wire,
        &pending_requests,
        &promoted.state,
        &promoted.runtime.runtime_id,
        &test_missing_shared_codex_home(),
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        &input_tx,
        None,
        &promoted.session,
        promoted.command.clone(),
    )
    .expect("thread/start is written");
    assert!(
        String::from_utf8_lossy(&wire).contains("thread/start"),
        "the setup request is written"
    );
    assert_eq!(
        pending_requests.lock().unwrap().len(),
        1,
        "only the setup request is pending"
    );
    let (_request_id, reply) = take_pending_codex_request(&pending_requests);
    reply
        .send(Ok(
            json!({ "thread": { "id": "conversation-registration-save" } }),
        ))
        .unwrap();
    // The setup's waiter takes the reply and ends the setup, whichever way.
    let setup_ended = phase_sync::PollGuard::new();
    while promoted
        .runtime
        .sessions
        .lock()
        .unwrap()
        .get(&promoted.session)
        .is_some_and(|session| session.pending_thread_setup.is_some())
    {
        setup_ended.wait("the setup's waiter ends the setup");
    }
    let settled = phase_sync::PollGuard::new();
    while promoted.receipt().disposition == PromptDeliveryDisposition::HandingOff {
        settled.wait("the failed registration settles the receipt");
    }
    assert!(
        !matches!(
            input_rx.try_recv(),
            Ok(CodexRuntimeCommand::StartTurnAfterSetup { .. })
        ),
        "a failed registration starts no turn"
    );
    assert!(
        !String::from_utf8_lossy(&wire).contains("turn/start"),
        "turn/start was never written"
    );
    assert_rejected_with_retry_entry(&promoted.receipt(), "thread registration save");
    promoted.assert_requeues(failing, original);
}

/// A receipt already settled before the writer reaches turn/start (here
/// rejected) is never written afterwards: rejected means not sent, so a
/// producer that re-queues it cannot send it twice.
#[test]
fn a_receipt_settled_before_the_write_keeps_codex_from_writing_turn_start() {
    let promoted = PromotedCodexReceipt::new("settled-before-write");
    promoted.state.note_prompt_delivery_outcome(
        &promoted.session,
        Some(promoted.command.active_turn_generation),
        PromptDeliveryOutcome::Rejected("settled before the write".to_owned()),
    );
    let mut wire = Vec::new();
    let _ = handle_shared_codex_start_turn(
        &mut wire,
        &Arc::new(Mutex::new(HashMap::new())),
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    );
    assert!(
        !String::from_utf8_lossy(&wire).contains("turn/start"),
        "a rejected attempt is never written"
    );
    assert_eq!(
        promoted.receipt().disposition,
        PromptDeliveryDisposition::Rejected
    );
    promoted.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composer_send_inside_codex_refusal_claim_needs_the_row_proof_and_cleanup() {
    use super::prompt_delivery::native_waits::composer_send;
    use crate::persist::PersistFenceError;
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Order {
        AckFirst,
        CleanupFirst,
        FailedBeforeSend,
        FailedAfterSend,
        Paused,
    }
    for order in [
        Order::AckFirst,
        Order::CleanupFirst,
        Order::FailedBeforeSend,
        Order::FailedAfterSend,
        Order::Paused,
    ] {
        let (promoted, _, input) = PromotedCodexReceipt::prepare("claimed-refusal", false, true);
        let state = &promoted.state;
        let session = &promoted.session;
        let writer = promoted.writer.as_ref().unwrap();
        let turn = promoted.command.active_turn_generation;
        let token = RuntimeToken::Codex(promoted.runtime.runtime_id.clone());
        state.note_prompt_delivery_outcome(
            session,
            Some(turn),
            PromptDeliveryOutcome::Rejected("refused before write".into()),
        );
        let row = writer.take(HeldFence::Durability);
        let id = state.snapshot().session_waits[session][0]
            .resume
            .as_ref()
            .unwrap()
            .prompt_id
            .clone();
        assert_ne!(id, promoted.id);
        let nonce = || {
            let inner = state.inner.lock().unwrap();
            inner.sessions[inner.find_session_index(session).unwrap()]
                .queued_prompt_durability_holds[&id]
                .nonce
                .clone()
        };
        let first = nonce();
        let claim = state
            .claim_turn_terminalization_if_runtime_matches(session, &token, turn)
            .unwrap()
            .unwrap();
        if order == Order::FailedBeforeSend {
            state.settle_queued_prompt_durability(
                session,
                &id,
                &first,
                Err(PersistFenceError::Deadline),
            );
        }
        composer_send(state, session, "human during claim").await;
        let current = nonce();
        let row = if order == Order::FailedBeforeSend {
            assert_ne!(current, first);
            row.finish(Ok(()));
            writer.take(HeldFence::Durability)
        } else {
            assert_eq!(current, first);
            row
        };
        let receipt = || PromotedCodexReceipt::receipt_of(state, session, &id);
        if order != Order::CleanupFirst {
            let result = if order == Order::FailedAfterSend {
                Err(PersistFenceError::Deadline)
            } else {
                Ok(())
            };
            state.settle_queued_prompt_durability(session, &id, &current, result);
        }
        assert_eq!(receipt().attempt, 0, "{order:?}");
        if order == Order::Paused {
            let mut inner = state.inner.lock().unwrap();
            let record = inner.session_mut(session).unwrap();
            record.set_auto_dispatch_blocked(true);
            record.set_auto_dispatch_blocked(false);
            state.commit_locked(&mut inner).unwrap();
        }
        assert!(
            state
                .fail_turn_and_retain_runtime_if_owned(session, &token, turn, claim, "refused")
                .unwrap()
        );
        if order == Order::CleanupFirst {
            assert_eq!(receipt().attempt, 0);
            state.settle_queued_prompt_durability(session, &id, &current, Ok(()));
        }
        row.finish(Ok(()));
        if matches!(order, Order::FailedAfterSend | Order::Paused) {
            state.persist_settlement_lifetime.stop_and_join();
            assert_eq!(receipt().attempt, 0);
            if order == Order::FailedAfterSend {
                let inner = state.inner.lock().unwrap();
                let record = &inner.sessions[inner.find_session_index(session).unwrap()];
                assert!(
                    record.queued_prompt_durability_holds[&id]
                        .failure
                        .as_ref()
                        .unwrap()
                        .contains("Deadline")
                );
            }
        } else {
            assert_eq!(receipt().attempt, 1, "{order:?}");
            writer.take(HeldFence::WriteAhead).finish(Ok(()));
            let next = || match recv_within_guard(&input, "Codex FIFO command") {
                Ok(CodexRuntimeCommand::Prompt { command, .. }) => command,
                _ => panic!("missing Codex prompt for {order:?}"),
            };
            let report = next();
            assert!(report.prompt.contains("exit-before-write"));
            assert!(input.try_recv().is_err());
            state.note_prompt_delivery_outcome(
                session,
                Some(report.active_turn_generation),
                PromptDeliveryOutcome::Accepted,
            );
            state
                .finish_turn_ok_if_runtime_matches(session, &token)
                .unwrap();
            assert!(next().prompt.contains("human during claim"));
        }
        assert!(input.try_recv().is_err());
        drop(input);
        promoted.finish();
    }
}

#[test]
fn recovered_wait_keeps_its_boot_activation_across_codex_login_and_row_proof() {
    use crate::persist::PersistedState;
    use crate::prompt_queue::{TEST_QUEUED_PROMPT_FENCE_CLOCK, TEST_QUEUED_PROMPT_SETTLEMENT};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Order {
        LoginFirst,
        RowFirst,
        PauseBeforeLogin,
        StopBeforeLogin,
        CancelBeforeLogin,
    }
    for (order, during_attempt) in [
        (Order::LoginFirst, false),
        (Order::RowFirst, false),
        (Order::PauseBeforeLogin, false),
        (Order::StopBeforeLogin, false),
        (Order::CancelBeforeLogin, false),
        (Order::RowFirst, true),
        (Order::PauseBeforeLogin, true),
        (Order::StopBeforeLogin, true),
        (Order::CancelBeforeLogin, true),
    ] {
        let mut state = test_app_state();
        state.select_test_scripted_engram_budget_clock();
        let session = test_session_id(&state, Agent::Codex);
        let writer = DeliveryWriter::attach(&mut state);
        let id = {
            let mut inner = state.inner.lock().unwrap();
            // Only the producer marker landed before the crash.
            let before = PersistedState::from_inner(&inner);
            inner
                .delegation_waits
                .push(super::session_stop_idle_wait::seeded_delegation_wait(
                    "waiting-for-login",
                    &session,
                ));
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            let mut saved = PersistedState::from_inner(&inner);
            saved.sessions = before.sessions;
            *inner = saved.into_inner().unwrap();
            refresh.dispatch_parents[0].1.clone()
        };
        let boot_login = (!during_attempt).then(|| state.hold_codex_login_for_test(false));
        let (runtime, input, _process) = test_shared_codex_runtime("boot-login");
        install_single_wire_codex_fixture(&state, Some(runtime));
        state.resume_ready_named_root_continuations_after_boot();
        TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
            *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
        });
        let (tx, released) = mpsc::channel();
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "released" {
                    tx.send(()).unwrap();
                }
            }));
        });
        state.request_recovered_wait_rows();
        let row = writer.take(HeldFence::Durability);
        state.dispatch_orphaned_workflow_prompts();
        let receipt = || PromotedCodexReceipt::receipt_of(&state, &session, &id);
        assert_eq!(receipt().attempt, 0);
        let acknowledge = || {
            row.finish(Ok(()));
            phase_sync::receive(&released, "recovered row release");
        };
        if order == Order::LoginFirst {
            boot_login.unwrap()();
            assert_eq!(receipt().attempt, 0);
            acknowledge();
        } else {
            acknowledge();
            assert_eq!(receipt().attempt, u32::from(during_attempt), "{order:?}");
            let login = boot_login.unwrap_or_else(|| {
                // Admission closes after the row ACK. Let the entire attempt
                // callback (including cleanup) finish before reopening it.
                let proof = writer.take(HeldFence::WriteAhead);
                let first = receipt();
                assert_eq!(first.attempt, 1);
                let login = state.hold_codex_login_for_test(true);
                proof.finish(Ok(()));
                state.persist_settlement_lifetime.stop_and_join();
                state.persist_settlement_lifetime.reopen();
                let pending = receipt();
                assert_eq!(pending.disposition, PromptDeliveryDisposition::Pending);
                assert_ne!(pending.write_ahead, first.write_ahead);
                assert_eq!(pending.attempt, 1);
                assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
                login
            });
            if order == Order::PauseBeforeLogin {
                let mut inner = state.inner.lock().unwrap();
                let record = inner.session_mut(&session).unwrap();
                record.set_auto_dispatch_blocked(true);
                record.set_auto_dispatch_blocked(false);
                state.commit_locked(&mut inner).unwrap();
            } else if order == Order::StopBeforeLogin {
                state.stop_idle_waiting_session(&session).unwrap().unwrap();
            } else if order == Order::CancelBeforeLogin {
                let mut inner = state.inner.lock().unwrap();
                let successor = PendingPrompt {
                    id: inner.next_message_id(),
                    timestamp: stamp_now(),
                    text: "keep queued after login".into(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                };
                queue_prompt_on_record(inner.session_mut(&session).unwrap(), successor, Vec::new());
                drop(inner);
                state.cancel_queued_prompt(&session, &id).unwrap();
            }
            login();
        }
        assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
        if matches!(order, Order::LoginFirst | Order::RowFirst) {
            assert_eq!(
                receipt().attempt,
                1 + u32::from(during_attempt),
                "{order:?}"
            );
            writer.take(HeldFence::WriteAhead).finish(Ok(()));
            match phase_sync::receive(&input, "recovered Codex report") {
                CodexRuntimeCommand::Prompt { command, .. } => {
                    assert!(command.prompt.contains("waiting-for-login"));
                }
                _ => panic!("expected the recovered report"),
            }
        } else {
            assert_eq!(receipt().attempt, u32::from(during_attempt), "{order:?}");
            if order == Order::CancelBeforeLogin {
                let inner = state.inner.lock().unwrap();
                let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
                assert_eq!(record.queued_prompts.len(), 1);
                assert_eq!(
                    record.queued_prompts[0].pending_prompt.text,
                    "keep queued after login"
                );
            }
        }
        state.persist_settlement_lifetime.stop_and_join();
        assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(input);
        drop(writer);
        release_state(state);
    }
}

#[test]
fn exit_before_codex_writes_a_native_wait_restores_it_ahead_of_the_successor() {
    let baseline = measure_unsent_exit(&[]);
    let with_unknown = measure_unsent_exit(&["older-a", "older-b"]);
    assert_eq!(baseline, with_unknown, "only the published wait list grows");
}

fn measure_unsent_exit(unknown: &[&str]) -> usize {
    use crate::prompt_queue::{TEST_RECEIPT_WORK, TEST_WAIT_OUTPUT, wait_delivery};
    use crate::session_waits::SessionWaitDeliveryState as Stage;
    let (promoted, _, input) = PromotedCodexReceipt::prepare("exit-before-wait", false, true);
    let state = &promoted.state;
    let session = &promoted.session;
    let token = RuntimeToken::Codex(promoted.runtime.runtime_id.clone());
    assert_eq!(
        promoted.receipt().runtime_write,
        PromptRuntimeWrite::Pending
    );
    assert!(matches!(
        state
            .dispatch_turn(
                session,
                SendMessageRequest {
                    text: "successor".into(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                }
            )
            .unwrap(),
        DispatchTurnResult::Queued
    ));

    // A crash with only the handoff on disk cannot prove non-delivery.
    let boot = crate::persist::PersistedState::from_inner(&state.inner.lock().unwrap())
        .into_inner()
        .unwrap();
    let owner = &boot.sessions[boot.find_session_index(session).unwrap()];
    assert_eq!(owner.queued_prompts.len(), 1);
    assert_eq!(owner.queued_prompts[0].pending_prompt.text, "successor");
    assert_eq!(
        boot.published_session_waits.lock().unwrap().by_session[session][0].delivery,
        Stage::Unknown
    );

    // Model older unresolved attempts alongside a full bounded history.
    // The new rejection must evict one settled receipt, never an Unknown.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let copies = Arc::new(AtomicUsize::new(0));
    let limit = crate::prompt_queue::PROMPT_DELIVERY_SETTLED_LIMIT;
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(session).unwrap();
        super::prompt_delivery::native_waits::seed_unknowns(
            &mut inner, index, session, unknown, &copies,
        );
        let record = &mut inner.sessions[index];
        let mut settled = record.prompt_deliveries[&promoted.id].clone();
        settled.wait_resume = None;
        settled.entry = None;
        settled.disposition = PromptDeliveryDisposition::Accepted;
        for n in 0..limit {
            settled.sequence = n as u64 + 1;
            record
                .prompt_deliveries
                .insert_mut(format!("settled-{n}"), settled.clone());
        }
        record
            .prompt_deliveries
            .get_mut(&promoted.id)
            .unwrap()
            .sequence = (limit + 1) as u64;
        sync_pending_prompts(record);
        state.commit_locked(&mut inner).unwrap();
    }
    let before = state.snapshot().session_waits[session]
        .iter()
        .filter(|view| view.wait_id != "exit-before-write")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(before.len(), unknown.len());
    assert!(before.iter().all(|view| view.delivery == Stage::Unknown));
    let mut deltas = state.subscribe_delta_events();
    // Keep the production SSE capture alive through the first mutable
    // access. Check both other consumers of this exact pre-exit revision.
    copies.store(0, Ordering::Relaxed);
    let (cut, saved, rollback) = {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(session).unwrap()];
        (
            state.immutable_state_snapshot_locked(&inner),
            crate::persist::PersistedSessionRecord::from_record(record),
            record.capture_queue_promotion_snapshot(),
        )
    };
    let captured_copies = copies.swap(0, Ordering::Relaxed);
    // Live retirement knows the writer never started. No refusal callback.
    TEST_RECEIPT_WORK.with(|n| n.set(0));
    TEST_WAIT_OUTPUT.with(|n| n.set(0));
    state
        .handle_runtime_exit_if_matches(session, &token, Some("exit before turn/start"))
        .unwrap();
    let exit_copies = copies.swap(0, Ordering::Relaxed);
    let work = TEST_RECEIPT_WORK.with(|n| n.get());
    assert!(work > 0);
    assert_eq!(TEST_WAIT_OUTPUT.with(|n| n.get()), 1 + unknown.len());
    let old = cut.materialize();
    let snapshot = state.snapshot();
    assert!(old.revision < snapshot.revision);
    let previous = old.session_waits[session]
        .iter()
        .find(|view| view.wait_id == "exit-before-write")
        .unwrap();
    assert_eq!(previous.delivery, Stage::Unknown);
    assert_eq!(previous.resume.as_ref().unwrap().prompt_id, promoted.id);
    for receipts in [&saved.prompt_deliveries, &rollback.prompt_deliveries] {
        assert_eq!(
            receipts[&promoted.id].disposition,
            PromptDeliveryDisposition::HandingOff
        );
        assert_eq!(
            receipts[&promoted.id].runtime_write,
            PromptRuntimeWrite::Pending
        );
        assert!(receipts.contains_key("settled-0"));
    }
    assert!(saved.prompt_deliveries.ptr_eq(&rollback.prompt_deliveries));
    let views = &snapshot.session_waits[session];
    assert_eq!(&views[1..], before.as_slice());
    let mut updates = Vec::new();
    while let Ok(payload) = deltas.try_recv() {
        if let DeltaEvent::SessionWaitsUpdated {
            revision,
            session_id,
            waits,
            ..
        } = serde_json::from_str(&payload).unwrap()
            && &session_id == session
        {
            updates.push((revision, waits));
        }
    }
    assert_eq!(updates, vec![(snapshot.revision, views.clone())]);
    assert_eq!(views[0].wait_id, "exit-before-write");
    assert_eq!(views[0].delivery, Stage::Queued);
    let replacement = &views[0].resume.as_ref().unwrap().prompt_id;
    assert_ne!(replacement, &promoted.id);
    let mut restored = {
        let inner = state.inner.lock().unwrap();
        let owner = &inner.sessions[inner.find_session_index(session).unwrap()];
        assert_eq!(owner.queued_prompts.len(), 2);
        assert_eq!(&owner.queued_prompts[0].pending_prompt.id, replacement);
        assert_eq!(owner.queued_prompts[1].pending_prompt.text, "successor");
        assert_eq!(owner.prompt_deliveries[replacement].attempt, 0);
        assert!(!owner.prompt_deliveries.contains_key("settled-0"));
        assert_eq!(owner.prompt_deliveries.size(), limit + unknown.len() + 1);
        let wire = serde_json::to_value(&owner.session.prompt_deliveries).unwrap();
        let decoded: crate::prompt_queue::PromptDeliveryViews =
            serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        let rows = wire.as_array().unwrap();
        assert_eq!(rows.len(), owner.prompt_deliveries.size());
        assert_eq!(rows[rows.len() - 2]["promptId"], promoted.id);
        assert_eq!(rows[rows.len() - 2]["disposition"], "rejected");
        assert_eq!(rows.last().unwrap()["promptId"], *replacement);
        assert_eq!(rows.last().unwrap()["disposition"], "pending");
        assert_eq!(owner.session.pending_prompts[0].id, *replacement);
        assert_eq!(owner.session.pending_prompts[1].text, "successor");
        assert!(
            owner
                .queued_prompt_durability_holds
                .contains_key(replacement)
        );
        owner.clone()
    };
    // Model a later failed promotion on an isolated copy. The saved and
    // rollback roots must keep their own queue and exact pre-mutation facts.
    let persisted = crate::persist::PersistedSessionRecord::from_record(&restored);
    let undo = restored.capture_queue_promotion_snapshot();
    let head = restored.queued_prompts.pop_front().unwrap();
    restored.prompt_deliveries.remove_mut(replacement);
    restored.wait_prompt_ids = Default::default();
    restored.session.prompt_deliveries = Default::default();
    restored.restore_queue_promotion(undo, head, "no-committed-message");
    assert!(
        restored
            .prompt_deliveries
            .ptr_eq(&persisted.prompt_deliveries)
    );
    assert_eq!(&restored.queued_prompts[0].pending_prompt.id, replacement);
    assert_eq!(
        restored.prompt_deliveries[replacement].disposition,
        PromptDeliveryDisposition::Pending
    );
    assert!(!restored.prompt_deliveries.contains_key("settled-0"));
    let mut restored_views = Vec::new();
    wait_delivery::append_views(&restored, &mut restored_views);
    assert_eq!(&restored_views, views);
    assert_eq!(
        serde_json::to_value(&restored.session.prompt_deliveries).unwrap(),
        serde_json::to_value(&persisted.session.prompt_deliveries).unwrap()
    );
    let rollback_copies = copies.swap(0, Ordering::Relaxed);

    // Check both directions against the previous on-disk map, outside the lock.
    let bytes = serde_json::to_vec(&persisted.prompt_deliveries).unwrap();
    let legacy: std::collections::BTreeMap<String, PromptDelivery> =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(legacy.len(), limit + unknown.len() + 1);
    let old_bytes = serde_json::to_vec(&legacy).unwrap();
    let decoded: crate::prompt_queue::DeliveryReceipts =
        serde_json::from_slice(&old_bytes).unwrap();
    assert_eq!(serde_json::to_vec(&decoded).unwrap(), bytes);
    let serialization_copies = copies.swap(0, Ordering::Relaxed);
    promoted
        .writer
        .as_ref()
        .unwrap()
        .take(HeldFence::Durability)
        .finish(Ok(()));
    state.persist_settlement_lifetime.stop_and_join();
    assert_eq!(
        PromotedCodexReceipt::receipt_of(state, session, replacement).disposition,
        PromptDeliveryDisposition::Pending
    );
    assert!(input.try_recv().is_err());
    promoted.finish();
    assert_eq!(
        (captured_copies, exit_copies),
        (0, 0),
        "copies of unrelated private wait receipts during (capture, exit with held SSE cut)"
    );
    assert_eq!((rollback_copies, serialization_copies), (0, 0));
    work
}

/// The two orders of a failure racing the writer. Failure first: the turn
/// fails while the prompt is still unwritten, so the receipt is rejected and
/// the writer, arriving later, writes nothing. Writer first: once turn/start
/// is written, a later failure leaves the receipt ambiguous.
#[test]
fn a_failure_before_the_write_rejects_and_denies_the_writer_and_one_after_it_is_ambiguous() {
    // Failure wins.
    let promoted = PromotedCodexReceipt::new("failure-wins");
    let token = RuntimeToken::Codex(promoted.runtime.runtime_id.clone());
    promoted
        .state
        .fail_turn_if_runtime_matches(
            &promoted.session,
            &token,
            "the turn failed before the write",
        )
        .expect("the failure settles");
    assert_rejected_with_retry_entry(&promoted.receipt(), "failure before the write");
    let mut wire = Vec::new();
    let _ = handle_shared_codex_start_turn(
        &mut wire,
        &Arc::new(Mutex::new(HashMap::new())),
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    );
    assert!(
        !String::from_utf8_lossy(&wire).contains("turn/start"),
        "the writer is denied"
    );
    assert_eq!(
        promoted.receipt().disposition,
        PromptDeliveryDisposition::Rejected
    );
    promoted.finish();

    // Writer wins.
    let promoted = PromotedCodexReceipt::new("writer-wins");
    let token = RuntimeToken::Codex(promoted.runtime.runtime_id.clone());
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let mut wire = Vec::new();
    handle_shared_codex_start_turn(
        &mut wire,
        &pending_requests,
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    )
    .expect("turn/start is written");
    assert!(String::from_utf8_lossy(&wire).contains("turn/start"));
    promoted
        .state
        .fail_turn_if_runtime_matches(&promoted.session, &token, "the turn failed after the write")
        .expect("the failure settles");
    assert_eq!(
        promoted.receipt().disposition,
        PromptDeliveryDisposition::Ambiguous
    );
    refuse_turn_start(&pending_requests);
    promoted.finish();
}

/// A receipted command whose receipt row is gone (here removed) when the
/// writer reaches turn/start is not mistaken for an ordinary prompt: it
/// fails closed and writes nothing. A genuinely non-receipted prompt is
/// written as before.
#[test]
fn a_receipted_command_whose_receipt_is_gone_is_denied_and_an_ordinary_prompt_is_written() {
    let promoted = PromotedCodexReceipt::new("receipt-gone");
    {
        let mut inner = promoted.state.inner.lock().unwrap();
        let index = inner.find_session_index(&promoted.session).unwrap();
        inner
            .session_mut_by_index(index)
            .unwrap()
            .prompt_deliveries
            .remove_mut(&promoted.id);
    }
    let mut wire = Vec::new();
    let _ = handle_shared_codex_start_turn(
        &mut wire,
        &Arc::new(Mutex::new(HashMap::new())),
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    );
    assert!(
        !String::from_utf8_lossy(&wire).contains("turn/start"),
        "a receipted command fails closed without its receipt"
    );
    let mut command = promoted.command.clone();
    promoted.finish();

    // An ordinary prompt on a Codex session, never receipted.
    let state = test_app_state();
    let session = test_session_id(&state, Agent::Codex);
    let (runtime, input_rx, process) = test_shared_codex_runtime("ordinary-codex-prompt");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: session.clone(),
            }),
        });
        record.session.status = SessionStatus::Active;
        record.active_turn_generation = 3;
    }
    command.active_turn_generation = 3;
    // Never receipted: it carries no attempt.
    command.delivery_receipt = None;
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let mut wire = Vec::new();
    handle_shared_codex_start_turn(
        &mut wire,
        &pending_requests,
        &state,
        &runtime.runtime_id,
        &runtime.sessions,
        &runtime.thread_sessions,
        None,
        &session,
        "thread-ordinary",
        None,
        command,
    )
    .expect("an ordinary prompt is written");
    assert!(
        String::from_utf8_lossy(&wire).contains("turn/start"),
        "written as before"
    );
    refuse_turn_start(&pending_requests);
    drop((runtime, input_rx));
    release_state(state);
}

/// Once turn/start is written, a reply that never arrives leaves the
/// receipted prompt ambiguous.
#[test]
fn a_turn_start_reply_timeout_after_the_write_leaves_the_receipted_prompt_ambiguous() {
    let promoted = PromotedCodexReceipt::new("reply-timeout");
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let mut wire = Vec::new();
    handle_shared_codex_start_turn(
        &mut wire,
        &pending_requests,
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    )
    .expect("turn/start is written");
    let (_request_id, reply) = take_pending_codex_request(&pending_requests);
    reply
        .send(Err(CodexResponseError::Timeout(
            "no turn/start reply".to_owned(),
        )))
        .unwrap();
    let settled = phase_sync::PollGuard::new();
    while promoted.receipt().disposition == PromptDeliveryDisposition::HandingOff {
        settled.wait("the timed-out reply settles the receipt");
    }
    assert_eq!(
        promoted.receipt().disposition,
        PromptDeliveryDisposition::Ambiguous
    );
    promoted.finish();
}

/// Once the turn/start write has begun, part of the prompt may have reached
/// Codex: a failed write leaves the receipt ambiguous.
#[test]
fn a_failed_turn_start_write_leaves_the_receipted_prompt_ambiguous() {
    struct FailingWriter;
    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "codex stdin closed",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let promoted = PromotedCodexReceipt::new("write-failure");
    let result = handle_shared_codex_start_turn(
        &mut FailingWriter,
        &Arc::new(Mutex::new(HashMap::new())),
        &promoted.state,
        &promoted.runtime.runtime_id,
        &promoted.runtime.sessions,
        &promoted.runtime.thread_sessions,
        None,
        &promoted.session,
        "thread-receipted",
        None,
        promoted.command.clone(),
    );
    assert!(result.is_err(), "the failed write reaches the writer loop");
    assert_eq!(
        promoted.receipt().disposition,
        PromptDeliveryDisposition::Ambiguous
    );
    promoted.finish();
}
