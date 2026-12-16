//! Two-session shared Codex runtime regression tests for Human prompt
//! persistence acknowledgements. Proves that one session's pending, expired,
//! or failed promotion acknowledgement never blocks or stops sibling sessions
//! sharing the same Codex app-server reader, and that an expired queue
//! recovers autonomously in FIFO order once persistence catches up.
use super::*;

fn accept_human_fence(fixture: &mut FenceFixture) -> PersistFenceWaiter {
    loop {
        let request =
            phase_sync::receive(&fixture.rx, "Human own-row fence arrives off StateInner");
        let waiter = match &request {
            PersistRequest::Fence(fence)
                if matches!(&fence.target, PersistFenceTarget::HumanPromptRow { .. }) =>
            {
                Some(PersistFenceWaiter {
                    completion: fence.completion.clone(),
                })
            }
            _ => None,
        };
        fixture.batch.accept(request);
        if let Some(waiter) = waiter {
            return waiter;
        }
    }
}

fn attach_shared_codex_session(
    state: &AppState,
    runtime: &SharedCodexRuntime,
    process: &Arc<SharedChild>,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
    generation: u64,
) {
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .expect("Codex session should exist");
        let record = &mut inner.sessions[index];
        record.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process: process.clone(),
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: session_id.to_owned(),
            }),
        });
        record.active_turn_generation = generation;
        record.session.status = SessionStatus::Active;
        record.engram.context_nudge_pending = false;
    }
    attach_shared_codex_turn(runtime, session_id, thread_id, turn_id, generation);
}

fn attach_shared_codex_turn(
    runtime: &SharedCodexRuntime,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
    generation: u64,
) {
    runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .insert(
            session_id.to_owned(),
            SharedCodexSessionState {
                pending_thread_setup: None,
                attachment: Arc::default(),
                reviewer_mcp_setup_started: None,
                reviewer_mcp_failure: None,
                reviewer_mcp_gate: None,
                pending_turn_start_request_id: None,
                turn_started_watchdog_cancel_tx: None,
                turn_started_before_response: false,
                turn_id_provisional: false,
                deferred_terminals: Vec::new(),
                launch_calls: Default::default(),
                terminal_identity_unresolved: false,
                retired_turn_ids: VecDeque::new(),
                active_turn_generation: Some(generation),
                recorder: SessionRecorderState::default(),
                thread_id: Some(thread_id.to_owned()),
                turn_id: Some(turn_id.to_owned()),
                completed_turn_id: None,
                turn_started: true,
                turn_started_at: None,
                turn_state: CodexTurnState::default(),
            },
        );
    runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert(thread_id.to_owned(), session_id.to_owned());
}

fn agent_message_delta(thread_id: &str, turn_id: &str, item_id: &str, delta: &str) -> Value {
    json!({
        "method": "item/agentMessage/delta",
        "params": {
            "threadId": thread_id,
            "turnId": turn_id,
            "itemId": item_id,
            "delta": delta,
        }
    })
}

fn turn_completed(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "method": "turn/completed",
        "params": {
            "threadId": thread_id,
            "turn": {
                "id": turn_id,
                "status": "completed",
            }
        }
    })
}

fn turn_failed(thread_id: &str, turn_id: &str, message: &str) -> Value {
    json!({
        "method": "turn/completed",
        "params": {
            "threadId": thread_id,
            "turn": {
                "id": turn_id,
                "status": "failed",
                "error": {
                    "message": message,
                }
            }
        }
    })
}

struct SharedCodexReaderHarness {
    event_tx: Option<mpsc::Sender<Value>>,
    processed_rx: mpsc::Receiver<()>,
    exit_rx: mpsc::Receiver<String>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SharedCodexReaderHarness {
    fn spawn(state: AppState, runtime: SharedCodexRuntime) -> Self {
        let (event_tx, event_rx) = mpsc::channel::<Value>();
        let (processed_tx, processed_rx) = mpsc::channel::<()>();
        let (exit_tx, exit_rx) = mpsc::channel::<String>();
        let handle = std::thread::spawn(move || {
            let pending_requests = Arc::new(Mutex::new(HashMap::new()));
            let mut runtime_failure: Option<String> = None;
            while let Ok(message) = event_rx.recv() {
                if let Err(err) = handle_shared_codex_app_server_message(
                    &message,
                    &state,
                    &runtime.runtime_id,
                    &pending_requests,
                    &runtime.sessions,
                    &runtime.thread_sessions,
                    &runtime.input_tx,
                ) {
                    if shared_codex_app_server_error_is_stale_session(&err) {
                        let _ = processed_tx.send(());
                        continue;
                    }
                    runtime_failure = Some(format!(
                        "failed to handle shared Codex app-server event: {err:#}"
                    ));
                    break;
                }
                let _ = processed_tx.send(());
            }
            if let Some(detail) = runtime_failure {
                let _ = state.handle_shared_codex_runtime_exit(&runtime.runtime_id, Some(&detail));
                let _ = exit_tx.send(detail);
            }
        });
        Self {
            event_tx: Some(event_tx),
            processed_rx,
            exit_rx,
            handle: Some(handle),
        }
    }

    fn send(&self, message: Value) {
        self.event_tx
            .as_ref()
            .expect("reader channel still open")
            .send(message)
            .expect("shared Codex reader thread exited unexpectedly");
    }

    fn wait_processed(&self, phase: &str) {
        phase_sync::receive(&self.processed_rx, phase);
    }

    fn assert_alive(&self) {
        assert!(
            matches!(self.exit_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "shared Codex reader must stay alive"
        );
    }

    fn finish(mut self) {
        drop(self.event_tx.take());
        if let Some(handle) = self.handle.take() {
            handle
                .join()
                .expect("shared Codex reader should exit cleanly");
        }
    }
}

fn queue_human_prompt(state: &AppState, session_id: &str, text: &str) -> String {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let id = inner.next_message_id();
    let record = inner.session_mut(session_id).expect("session should exist");
    queue_prompt_on_record_with_source(
        record,
        PendingPrompt {
            id: id.clone(),
            timestamp: stamp_now(),
            text: text.to_owned(),
            expanded_text: None,
            source: None,
            attachments: Vec::new(),
            engram_interrupted: false,
            is_engram_retained: false,
        },
        Vec::new(),
        QueuedPromptSource::Human,
    );
    state.commit_session_locked(&mut inner, session_id).unwrap();
    id
}

#[test]
fn shared_codex_sibling_completes_while_human_promotion_ack_is_pending() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let project = create_test_project(&state, fixture.root.path(), "Shared Codex pending ACK");
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_b =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-pending-ack");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );
    let prompt_a_id = queue_human_prompt(&state, &session_a, "Session A delayed ACK Human");
    state.persist_tx = fixture.tx.clone();

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let a_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed("session A turn/completed must not block the shared Codex reader");
    assert_eq!(
        poll(&a_promotion),
        None,
        "session A's promotion ACK is still pending"
    );
    assert!(
        input.try_recv().is_err(),
        "session A must not reach the provider before persistence ACK"
    );

    // While session A's Human promotion ACK is held pending, sibling session B
    // on the same shared Codex runtime must continue receiving events and finish.
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-1",
        "item-b-1",
        "Sibling B completed while A waited",
    ));
    reader.wait_processed("sibling B delta arrives while A's ACK is pending");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    reader.wait_processed("sibling B turn/completed finishes while A's ACK is pending");
    assert_eq!(
        poll(&a_promotion),
        None,
        "sibling B must complete before session A's persistence ACK is released"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
        assert!(record_b.session.messages.iter().any(|message| matches!(
            message,
            Message::Text { text, .. } if text == "Sibling B completed while A waited"
        )));
    }

    // Now release session A's persistence ACK before the deadline; A's Human
    // prompt must be delivered once without any duplicate or runtime error.
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&a_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id,
        command,
    } = phase_sync::receive(&input, "session A queued Human delivered after delayed ACK")
    else {
        panic!("expected CodexRuntimeCommand::Prompt for session A");
    };
    assert_eq!(session_id, session_a);
    assert!(command.prompt.contains("Session A delayed ACK Human"));
    assert!(
        input.try_recv().is_err(),
        "session A queued Human must be delivered strictly once"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Active);
        assert!(!record_a.orchestrator_auto_dispatch_blocked);
        assert!(record_a.queued_prompts.is_empty());
        assert_eq!(
            record_a
                .human_prompt_turn
                .as_ref()
                .map(|turn| turn.prompt_id.as_str()),
            Some(prompt_a_id.as_str())
        );
    }
    reader.assert_alive();
    reader.finish();
    state.persist_settlement_lifetime.stop_and_join();
}

#[test]
fn shared_codex_human_persistence_deadline_isolates_sibling_and_recovers_queue_in_order() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let clock = state.engram_budget_clock();
    let project = create_test_project(
        &state,
        fixture.root.path(),
        "Shared Codex deadline recovery",
    );
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_b =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-deadline-recovery");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );
    let first_id = queue_human_prompt(&state, &session_a, "First queued Human");
    let second_id = queue_human_prompt(&state, &session_a, "Second queued Human");
    state.persist_tx = fixture.tx.clone();

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let original_fence = accept_human_fence(&mut fixture);
    reader.wait_processed("session A completion returns while promotion ACK is pending");
    let stalled_write = fixture.collect();
    assert!(input.try_recv().is_err());

    // Sibling B completes work while A's ACK is pending.
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-1",
        "item-b-1",
        "Sibling B turn 1",
    ));
    reader.wait_processed("sibling B delta 1");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    reader.wait_processed("sibling B turn 1 completed");
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
    }

    // Drive session A's persistence acknowledgement past its deadline.
    clock.advance(std::time::Duration::from_secs(20));
    let recovery_fence = accept_human_fence(&mut fixture);
    assert_eq!(
        poll(&original_fence),
        Some(Err(PersistFenceError::Deadline))
    );
    assert!(
        input.try_recv().is_err(),
        "expired promotion must not deliver to the provider"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Error);
        assert!(record_a.orchestrator_auto_dispatch_blocked);
        assert_eq!(record_a.queued_prompts.len(), 2);
        assert_eq!(record_a.queued_prompts[0].pending_prompt.id, first_id);
        assert_eq!(record_a.queued_prompts[1].pending_prompt.id, second_id);
        assert!(record_a.queued_prompts[0].promoted_message_index.is_none());
        assert!(
            !record_a
                .session
                .messages
                .iter()
                .any(|message| message.id() == first_id)
        );
    }

    // The shared Codex runtime stays alive and sibling B continues completing
    // work even after session A's persistence deadline expired.
    reader.assert_alive();
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-2", 2,
    );
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-2",
        "item-b-2",
        "Sibling B turn 2 after A deadline",
    ));
    reader.wait_processed("sibling B delta 2 after A deadline");
    reader.send(turn_completed("thread-b", "turn-b-2"));
    reader.wait_processed("sibling B turn 2 completed after A deadline");
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
        assert!(record_b.session.messages.iter().any(|message| matches!(
            message,
            Message::Text { text, .. } if text == "Sibling B turn 2 after A deadline"
        )));
    }

    // Persistence recovers without any operator Resume or extra prompt.
    clock.advance(std::time::Duration::from_secs(38));
    fixture.write(&stalled_write).unwrap();
    assert_eq!(
        poll(&recovery_fence),
        None,
        "the stale pre-rollback promotion write cannot wake recovery"
    );
    let restored = collect_persist_delta_from_shared_state(&fixture.inner, stalled_write.watermark);
    fixture.write(&restored).unwrap();
    assert_eq!(poll(&recovery_fence), Some(Ok(())));

    // First queued Human promotes and delivers once autonomously.
    let first_retry_promotion = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&first_retry_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id: first_session,
        command: first_command,
    } = phase_sync::receive(
        &input,
        "first queued Human delivered autonomously after recovery",
    )
    else {
        panic!("expected first queued Human prompt");
    };
    assert_eq!(first_session, session_a);
    assert!(first_command.prompt.contains("First queued Human"));
    assert!(input.try_recv().is_err());
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Active);
        assert!(!record_a.orchestrator_auto_dispatch_blocked);
        assert_eq!(record_a.queued_prompts.len(), 1);
        assert_eq!(record_a.queued_prompts[0].pending_prompt.id, second_id);
        assert_eq!(
            record_a
                .session
                .messages
                .iter()
                .filter(|message| message.id() == first_id)
                .count(),
            1
        );
    }

    // When the first recovered turn finishes on the shared Codex runtime, the
    // second queued Human continues autonomously in order and delivers once.
    attach_shared_codex_turn(
        &runtime,
        &session_a,
        "thread-a",
        "turn-a-2",
        first_command.active_turn_generation,
    );
    reader.send(turn_completed("thread-a", "turn-a-2"));
    let second_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed("session A second turn/completed returns immediately");
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&second_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id: second_session,
        command: second_command,
    } = phase_sync::receive(
        &input,
        "second queued Human delivered autonomously in order",
    )
    else {
        panic!("expected second queued Human prompt");
    };
    assert_eq!(second_session, session_a);
    assert!(second_command.prompt.contains("Second queued Human"));
    assert!(
        input.try_recv().is_err(),
        "each queued Human prompt must be delivered strictly once"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Active);
        assert!(!record_a.orchestrator_auto_dispatch_blocked);
        assert!(record_a.queued_prompts.is_empty());
        assert_eq!(
            record_a
                .session
                .messages
                .iter()
                .filter(|message| message.id() == second_id)
                .count(),
            1
        );
    }
    reader.assert_alive();
    reader.finish();
    state.persist_settlement_lifetime.stop_and_join();
}

#[test]
fn shared_codex_non_deadline_human_persistence_failure_does_not_stop_shared_runtime() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    let clock = state.select_test_scripted_engram_budget_clock();
    let project = create_test_project(&state, fixture.root.path(), "Shared Codex write failure");
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_b =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-write-failure");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );
    let first_id = queue_human_prompt(&state, &session_a, "First write-failure Human");
    let second_id = queue_human_prompt(&state, &session_a, "Second write-failure Human");
    state.persist_tx = fixture.tx.clone();

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let a_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed("session A turn/completed returns immediately");

    fixture.batch.fail(PersistFenceError::WriteFailed(
        "scripted write failure".into(),
    ));
    assert!(matches!(
        poll(&a_promotion),
        Some(Err(PersistFenceError::WriteFailed(_)))
    ));
    let recovery_fence = accept_human_fence(&mut fixture);
    assert!(
        input.try_recv().is_err(),
        "failed promotion write must not deliver to the provider"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Error);
        assert_eq!(record_a.queued_prompts.len(), 2);
        assert_eq!(record_a.queued_prompts[0].pending_prompt.id, first_id);
        assert_eq!(record_a.queued_prompts[1].pending_prompt.id, second_id);
        assert!(!record_a.queued_prompts[0].engram_ordinary_handoff);
        assert!(record_a.queued_prompts[0].promoted_message_index.is_none());
        assert!(record_a.human_prompt_turn.is_none());
    }

    // Sibling B on the same shared Codex runtime must remain unaffected.
    reader.assert_alive();
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-1",
        "item-b-1",
        "Sibling B survived A write failure",
    ));
    reader.wait_processed("sibling B delta after A write failure");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    reader.wait_processed("sibling B completed after A write failure");
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
        assert!(record_b.session.messages.iter().any(|message| matches!(
            message,
            Message::Text { text, .. } if text == "Sibling B survived A write failure"
        )));
    }

    // A subsequent transient write failure keeps the recovery wake alive, and
    // expiring its recovery budget re-arms an owned wake rather than dropping it.
    fixture.batch.fail(PersistFenceError::WriteFailed(
        "second scripted write failure".into(),
    ));
    assert_eq!(
        poll(&recovery_fence),
        None,
        "recovery wake must survive subsequent transient write failures"
    );
    clock.advance(crate::HUMAN_PROMPT_RECOVERY_BUDGET + std::time::Duration::from_secs(1));
    fixture.batch.expire_resolved();
    assert_eq!(
        poll(&recovery_fence),
        Some(Err(PersistFenceError::Deadline))
    );
    let rearmed_recovery = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());

    // Once persistence recovers, the recovery wake triggers a retry promotion.
    // Even if that retry promotion itself encounters WriteFailed and then
    // Deadline, exact-owner rollback keeps the queue runnable and re-arms
    // recovery without any operator input.
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&rearmed_recovery), Some(Ok(())));
    let failed_retry_promotion = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());
    fixture.batch.fail(PersistFenceError::WriteFailed(
        "scripted retry promotion write failure".into(),
    ));
    assert!(matches!(
        poll(&failed_retry_promotion),
        Some(Err(PersistFenceError::WriteFailed(_)))
    ));
    let recovery_after_retry_write_fail = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.queued_prompts.len(), 2);
        assert_eq!(record_a.queued_prompts[0].pending_prompt.id, first_id);
        assert!(!record_a.queued_prompts[0].engram_ordinary_handoff);
        assert!(ordinary_queue_entry_is_runnable(
            record_a,
            &record_a.queued_prompts[0]
        ));
    }

    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&recovery_after_retry_write_fail), Some(Ok(())));
    let expired_retry_promotion = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());
    clock.advance(std::time::Duration::from_secs(21));
    fixture.batch.expire_resolved();
    assert_eq!(
        poll(&expired_retry_promotion),
        Some(Err(PersistFenceError::Deadline))
    );
    let recovery_after_retry_deadline = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());

    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&recovery_after_retry_deadline), Some(Ok(())));
    let first_retry_promotion = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&first_retry_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id: first_session,
        command: first_command,
    } = phase_sync::receive(
        &input,
        "first write-failure Human delivered autonomously after recovery",
    )
    else {
        panic!("expected first write-failure Human prompt");
    };
    assert_eq!(first_session, session_a);
    assert!(first_command.prompt.contains("First write-failure Human"));
    assert!(input.try_recv().is_err());

    attach_shared_codex_turn(
        &runtime,
        &session_a,
        "thread-a",
        "turn-a-2",
        first_command.active_turn_generation,
    );
    reader.send(turn_completed("thread-a", "turn-a-2"));
    let second_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed("session A second turn/completed returns immediately");
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&second_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id: second_session,
        command: second_command,
    } = phase_sync::receive(
        &input,
        "second write-failure Human delivered autonomously in FIFO order",
    )
    else {
        panic!("expected second write-failure Human prompt");
    };
    assert_eq!(second_session, session_a);
    assert!(second_command.prompt.contains("Second write-failure Human"));
    assert!(input.try_recv().is_err());
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Active);
        assert!(record_a.queued_prompts.is_empty());
        assert_eq!(
            record_a
                .session
                .messages
                .iter()
                .filter(|message| message.id() == first_id)
                .count(),
            1
        );
        assert_eq!(
            record_a
                .session
                .messages
                .iter()
                .filter(|message| message.id() == second_id)
                .count(),
            1
        );
    }
    reader.assert_alive();
    reader.finish();
    state.persist_settlement_lifetime.stop_and_join();
}

#[test]
fn shared_codex_graceful_shutdown_retains_known_unsent_human_promotion() {
    for ack_before_shutdown in [false, true] {
        let _scope = TestTempRootDirectoryScope::repository_local();
        let mut fixture = FenceFixture::new();
        let mut state = fixture.app_state();
        state.inner = fixture.inner.clone();
        state.select_test_scripted_engram_budget_clock();
        let project = create_test_project(&state, fixture.root.path(), "Shared Codex shutdown");
        let session_a =
            create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
        {
            let mut inner = state.inner.lock().unwrap();
            inner
                .projects
                .iter_mut()
                .find(|entry| entry.id == project)
                .unwrap()
                .engram = Some(EngramProjectSettings::default());
        }
        let (runtime, input, process) = test_shared_codex_runtime("shared-codex-shutdown");
        attach_shared_codex_session(
            &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
        );
        let prompt_id = queue_human_prompt(&state, &session_a, "Queued Human across shutdown");
        state.persist_tx = fixture.tx.clone();

        let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
        reader.send(turn_completed("thread-a", "turn-a-1"));
        let a_promotion = accept_human_fence(&mut fixture);
        reader.wait_processed("session A turn/completed returns immediately");

        // Trigger graceful shutdown before the worker can send to the provider.
        state.trigger_shutdown_signal();
        if ack_before_shutdown {
            fixture.write(&fixture.collect()).unwrap();
            assert_eq!(poll(&a_promotion), Some(Ok(())));
        } else {
            fixture.batch.fail(PersistFenceError::Shutdown);
            assert_eq!(poll(&a_promotion), Some(Err(PersistFenceError::Shutdown)));
        }
        state.persist_settlement_lifetime.stop_and_join();
        assert!(
            input.try_recv().is_err(),
            "known-unsent Human prompt must not be sent after shutdown starts"
        );
        {
            let inner = state.inner.lock().unwrap();
            let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
            assert_eq!(record_a.session.status, SessionStatus::Idle);
            assert!(!record_a.session.queue_paused);
            assert!(record_a.human_prompt_turn.is_none());
            assert_eq!(record_a.queued_prompts.len(), 1);
            let head = &record_a.queued_prompts[0];
            assert_eq!(head.pending_prompt.id, prompt_id);
            assert!(!head.engram_ordinary_handoff);
            assert!(head.promoted_message_index.is_none());
            assert!(ordinary_queue_entry_is_runnable(record_a, head));
        }
        reader.finish();
    }
}

#[test]
fn shared_codex_graceful_shutdown_during_fast_discovery_retains_known_unsent_human_promotion() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let project = create_test_project(&state, fixture.root.path(), "Shared Codex Fast shutdown");
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let record_a = inner
            .session_mut(&session_a)
            .expect("session A should exist");
        record_a.session.model = "catalog-model".to_owned();
        record_a.session.codex_fast_mode = true;
        record_a.session.model_options.clear();
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-fast-shutdown");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    let prompt_id = queue_human_prompt(
        &state,
        &session_a,
        "Queued Human parked in Fast discovery at shutdown",
    );
    state.persist_tx = fixture.tx.clone();

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let a_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed("session A turn/completed returns immediately");

    // Acknowledge the promotion row so delivery enters off-lock Codex Fast discovery.
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&a_promotion), Some(Ok(())));
    let CodexRuntimeCommand::RefreshModelList { response_tx } = phase_sync::receive(
        &input,
        "async promotion worker requests Fast catalog discovery",
    ) else {
        panic!("expected RefreshModelList before any provider Prompt");
    };

    // Graceful shutdown begins while Fast discovery is in flight, before any send.
    state.trigger_shutdown_signal();
    let _ = response_tx.send(Ok(vec![SessionModelOption {
        label: "Catalog Model".to_owned(),
        value: "catalog-model".to_owned(),
        description: None,
        badges: Vec::new(),
        supported_claude_effort_levels: Vec::new(),
        default_reasoning_effort: None,
        supported_reasoning_efforts: Vec::new(),
        service_tiers: Vec::new(),
    }]));
    // Final persistence shutdown joins the settlement worker before taking its cut.
    state.persist_settlement_lifetime.stop_and_join();

    assert!(
        input.try_recv().is_err(),
        "known-unsent Human prompt must not be sent after shutdown starts during Fast discovery"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Idle);
        assert!(!record_a.session.queue_paused);
        assert!(record_a.human_prompt_turn.is_none());
        assert_eq!(record_a.queued_prompts.len(), 1);
        let head = &record_a.queued_prompts[0];
        assert_eq!(head.pending_prompt.id, prompt_id);
        assert!(!head.engram_ordinary_handoff);
        assert!(head.promoted_message_index.is_none());
        assert!(ordinary_queue_entry_is_runnable(record_a, head));
    }
    reader.finish();
}

#[test]
fn shared_codex_failed_provider_turn_moves_human_ack_off_reader() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let project = create_test_project(&state, fixture.root.path(), "Shared Codex failed turn");
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_b =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-failed-turn");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );
    queue_human_prompt(&state, &session_a, "Session A queued after failed turn");
    state.persist_tx = fixture.tx.clone();

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_failed(
        "thread-a",
        "turn-a-1",
        "scripted provider turn error",
    ));
    let a_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed("session A failed turn/completed returns immediately");
    assert!(input.try_recv().is_err());

    // Sibling B completes before session A's held persistence fence resolves.
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-1",
        "item-b-1",
        "Sibling B completed while A failed-turn ACK waited",
    ));
    reader.wait_processed("sibling B delta during A failed-turn ACK");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    reader.wait_processed("sibling B completed during A failed-turn ACK");
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
        assert!(record_b.session.messages.iter().any(|message| matches!(
            message,
            Message::Text { text, .. } if text == "Sibling B completed while A failed-turn ACK waited"
        )));
    }
    assert_eq!(poll(&a_promotion), None);

    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&a_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id: delivered_session,
        command,
    } = phase_sync::receive(
        &input,
        "session A queued Human delivered after failed turn ACK",
    )
    else {
        panic!("expected Codex prompt command");
    };
    assert_eq!(delivered_session, session_a);
    assert!(
        command
            .prompt
            .contains("Session A queued after failed turn")
    );
    assert!(input.try_recv().is_err());
    reader.assert_alive();
    reader.finish();
    state.persist_settlement_lifetime.stop_and_join();
}

#[test]
fn shared_codex_orchestrator_destination_hold_preserves_queue_and_shared_reader() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let project = create_test_project(&state, fixture.root.path(), "Shared Codex orchestrator");
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_b =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_c =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        let mut instance = sample_remote_orchestrator_state(
            &project,
            &fixture.root.path().to_string_lossy(),
            1,
            OrchestratorInstanceStatus::Running,
        )
        .orchestrators
        .remove(0);
        instance.session_instances[0].session_id = session_a.clone();
        instance.session_instances[1].session_id = session_c.clone();
        inner.orchestrator_instances.push(instance);
        let dest = inner
            .session_mut(&session_c)
            .expect("destination session exists");
        dest.session.status = SessionStatus::Idle;
        dest.engram.observation_delete_requested = true;
    }
    let (runtime, _input, process) = test_shared_codex_runtime("shared-codex-orchestrator-hold");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(agent_message_delta(
        "thread-a",
        "turn-a-1",
        "item-a-1",
        "Source turn result for held orchestrator follow-up",
    ));
    reader.wait_processed("session A delta before orchestrator transition");
    reader.send(turn_completed("thread-a", "turn-a-1"));
    reader.wait_processed("session A completion with held orchestrator destination");
    reader.assert_alive();

    // Destination C keeps its queued orchestrator follow-up while held, and
    // sibling B continues completing on the shared Codex runtime.
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-1",
        "item-b-1",
        "Sibling B survived held orchestrator destination",
    ));
    reader.wait_processed("sibling B delta after held orchestrator transition");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    reader.wait_processed("sibling B completed after held orchestrator transition");
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
        let record_c = &inner.sessions[inner.find_session_index(&session_c).unwrap()];
        assert_eq!(record_c.session.status, SessionStatus::Idle);
        assert_eq!(record_c.queued_prompts.len(), 1);
        assert!(
            record_c.queued_prompts[0]
                .pending_prompt
                .text
                .contains("Source turn result for held orchestrator follow-up")
        );
    }
    reader.assert_alive();
    reader.finish();
    state.persist_settlement_lifetime.stop_and_join();
}

#[test]
fn shared_codex_shutdown_in_promotion_gap_persists_rolled_back_runnable_queue() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let project_root = TestTempRoot::create("shared-codex-shutdown-gap-root");
    let state_root = TestTempRoot::create("shared-codex-shutdown-gap-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should initialize with real SQLite persist worker");
    state.agent_runtime_spawning_enabled = false;
    let project = create_test_project(&state, &project_root, "Shared Codex shutdown gap");
    let session_a = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        state
            .commit_locked(&mut inner)
            .expect("engram project setting should commit");
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-shutdown-gap");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    let prompt_id = queue_human_prompt(
        &state,
        &session_a,
        "Queued Human across post-promotion shutdown gap",
    );

    let (entered_gap_tx, entered_gap_rx) = mpsc::channel();
    let (release_gap_tx, release_gap_rx) = mpsc::channel();
    let _gap_hook = install_test_human_after_promotion_commit_hook(
        &state,
        &session_a,
        Box::new(move || {
            let _ = entered_gap_tx.send(());
            phase_sync::receive(
                &release_gap_rx,
                "release starter after shutdown signals waiting_in_stop_and_join or final_cut_written",
            );
        }),
    );

    let (shutdown_signal_tx, shutdown_signal_rx) = mpsc::channel();
    let join_signal_tx = shutdown_signal_tx.clone();
    *state
        .persist_settlement_lifetime
        .before_join
        .lock()
        .unwrap() = Some(Arc::new(move || {
        let _ = join_signal_tx.send("waiting_in_stop_and_join");
    }));

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    phase_sync::receive(
        &entered_gap_rx,
        "starter parked in post-promotion gap before fence/handoff",
    );

    let state_for_shutdown = state.clone();
    let final_signal_tx = shutdown_signal_tx.clone();
    let shutdown_thread = std::thread::spawn(move || {
        state_for_shutdown.trigger_shutdown_signal();
        let result = state_for_shutdown.shutdown_persist_checked();
        let _ = final_signal_tx.send("final_cut_written");
        result
    });

    let first_signal = phase_sync::receive(
        &shutdown_signal_rx,
        "shutdown reaches stop_and_join or writes final cut",
    );
    let _ = release_gap_tx.send(());
    let shutdown_result = shutdown_thread
        .join()
        .expect("shutdown thread should join cleanly");
    *state
        .persist_settlement_lifetime
        .before_join
        .lock()
        .unwrap() = None;
    shutdown_result.expect("final SQLite shutdown cut should succeed");
    reader.finish();

    assert_eq!(
        first_signal, "waiting_in_stop_and_join",
        "stop_and_join must wait for the tracked promotion worker before writing the final cut"
    );
    assert!(
        input.try_recv().is_err(),
        "known-unsent Human prompt must never be sent to provider during shutdown"
    );

    // When settlement is already stopped, a subsequent AsyncBackground drain
    // must leave the prompt untouched without promoting it.
    assert!(
        matches!(
            state.start_human_queued_turn_owned_with_mode(
                &session_a,
                false,
                None,
                None,
                HumanPersistenceConfirmMode::AsyncBackground,
            ),
            Ok(HumanPromptDrain::Held)
        ),
        "stopped settlement lifetime must suppress new async promotions"
    );
    drop(state);

    // Reload the persisted SQLite database from disk and verify the stored
    // session keeps the prompt runnable without the unknown-handoff marker.
    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load persisted SQLite cut");
    {
        let inner = restarted.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Idle);
        assert!(!record_a.session.queue_paused);
        assert!(record_a.human_prompt_turn.is_none());
        assert_eq!(record_a.queued_prompts.len(), 1);
        let head = &record_a.queued_prompts[0];
        assert_eq!(head.pending_prompt.id, prompt_id);
        assert!(!head.engram_ordinary_handoff);
        assert!(head.promoted_message_index.is_none());
        assert!(ordinary_queue_entry_is_runnable(record_a, head));
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted test state should shut down cleanly");
}

#[test]
fn shared_codex_shutdown_with_expired_promotion_fence_reloads_unpaused_runnable_queue() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let project_root = TestTempRoot::create("shared-codex-shutdown-deadline-root");
    let state_root = TestTempRoot::create("shared-codex-shutdown-deadline-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should initialize with real SQLite database");
    state.agent_runtime_spawning_enabled = false;
    state
        .shutdown_persist_checked()
        .expect("initial persist worker should retire cleanly before installing fence capture");
    state.persist_settlement_lifetime.reopen();
    let (fence_tx, fence_rx) = mpsc::channel();
    state.persist_tx = fence_tx;
    state.select_test_scripted_engram_budget_clock();
    let clock = state.engram_budget_clock();

    let project = create_test_project(&state, &project_root, "Shared Codex shutdown deadline");
    let session_a = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        state
            .commit_locked(&mut inner)
            .expect("engram project setting should commit");
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-shutdown-deadline");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    let prompt_id = queue_human_prompt(
        &state,
        &session_a,
        "Queued Human whose promotion fence expires after shutdown begins",
    );

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let held_fence = loop {
        let request = phase_sync::receive(
            &fence_rx,
            "Human own-row promotion fence reaches controlled channel",
        );
        if let PersistRequest::Fence(fence) = request
            && matches!(&fence.target, PersistFenceTarget::HumanPromptRow { .. })
        {
            break fence;
        }
    };
    reader.wait_processed("session A turn/completed returns immediately with pending fence");

    // Graceful shutdown begins, and the scripted clock expires the pending
    // promotion fence before the writer finishes draining.
    state.trigger_shutdown_signal();
    clock.advance(std::time::Duration::from_secs(21));
    state
        .shutdown_persist_checked()
        .expect("final SQLite shutdown cut should succeed after joining confirmation worker");
    drop(held_fence);
    drop(fence_rx);
    reader.finish();

    assert!(
        input.try_recv().is_err(),
        "known-unsent Human prompt must not be sent after shutdown starts"
    );
    drop(state);

    // Reload from SQLite and verify the prompt is unpromoted, unpaused, and runnable.
    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load persisted SQLite cut");
    {
        let inner = restarted.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Idle);
        assert!(!record_a.session.queue_paused);
        assert!(record_a.human_prompt_turn.is_none());
        assert_eq!(record_a.queued_prompts.len(), 1);
        let head = &record_a.queued_prompts[0];
        assert_eq!(head.pending_prompt.id, prompt_id);
        assert!(!head.engram_ordinary_handoff);
        assert!(head.promoted_message_index.is_none());
        assert!(ordinary_queue_entry_is_runnable(record_a, head));
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted test state should shut down cleanly");
}

#[test]
fn shared_codex_shutdown_after_initial_check_before_failure_lock_reloads_unpaused_runnable_queue() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let project_root = TestTempRoot::create("shared-codex-shutdown-lock-race-root");
    let state_root = TestTempRoot::create("shared-codex-shutdown-lock-race-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should initialize with real SQLite database");
    state.agent_runtime_spawning_enabled = false;
    state
        .shutdown_persist_checked()
        .expect("initial persist worker should retire cleanly before installing fence capture");
    state.persist_settlement_lifetime.reopen();
    let (fence_tx, fence_rx) = mpsc::channel();
    state.persist_tx = fence_tx;
    state.select_test_scripted_engram_budget_clock();
    let clock = state.engram_budget_clock();

    let project = create_test_project(&state, &project_root, "Shared Codex shutdown lock race");
    let session_a = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        state
            .commit_locked(&mut inner)
            .expect("engram project setting should commit");
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-shutdown-lock-race");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    let prompt_id = queue_human_prompt(
        &state,
        &session_a,
        "Queued Human whose shutdown races failure settlement lock acquisition",
    );

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let _hook = install_test_human_before_failure_settlement_lock_hook(
        &state,
        &session_a,
        Box::new(move || {
            let _ = entered_tx.send(());
            phase_sync::receive(
                &release_rx,
                "release failure settlement after shutdown signal is published",
            );
        }),
    );

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let held_fence = loop {
        let request = phase_sync::receive(
            &fence_rx,
            "Human own-row promotion fence reaches controlled channel",
        );
        if let PersistRequest::Fence(fence) = request
            && matches!(&fence.target, PersistFenceTarget::HumanPromptRow { .. })
        {
            break fence;
        }
    };
    reader.wait_processed("session A turn/completed returns immediately with pending fence");

    // Advance the scripted clock while shutdown is STILL false so the worker
    // observes shutdown_active() == false and enters failure settlement.
    clock.advance(std::time::Duration::from_secs(21));
    phase_sync::receive(
        &entered_rx,
        "confirmation worker enters failure settlement before acquiring StateInner",
    );
    // Publish graceful shutdown before releasing the worker to acquire StateInner.
    state.trigger_shutdown_signal();
    let _ = release_tx.send(());
    state
        .shutdown_persist_checked()
        .expect("final SQLite shutdown cut should succeed after joining confirmation worker");
    drop(held_fence);
    drop(fence_rx);
    reader.finish();

    assert!(
        input.try_recv().is_err(),
        "known-unsent Human prompt must not be sent after shutdown starts"
    );
    drop(state);

    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load persisted SQLite cut");
    {
        let inner = restarted.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Idle);
        assert!(!record_a.session.queue_paused);
        assert!(record_a.queue_pause_reason.is_none());
        assert!(record_a.human_prompt_turn.is_none());
        assert!(!record_a.session.preview.contains("Resume"));
        assert_eq!(record_a.queued_prompts.len(), 1);
        let head = &record_a.queued_prompts[0];
        assert_eq!(head.pending_prompt.id, prompt_id);
        assert!(!head.engram_ordinary_handoff);
        assert!(head.promoted_message_index.is_none());
        assert!(ordinary_queue_entry_is_runnable(record_a, head));
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted test state should shut down cleanly");
}

#[test]
fn shared_codex_shutdown_during_auto_recovery_retry_fence_reloads_unpaused_runnable_queue() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let project_root = TestTempRoot::create("shared-codex-shutdown-retry-root");
    let state_root = TestTempRoot::create("shared-codex-shutdown-retry-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should initialize with real SQLite database");
    state.agent_runtime_spawning_enabled = false;
    state
        .shutdown_persist_checked()
        .expect("initial persist worker should retire cleanly before installing fence capture");
    state.persist_settlement_lifetime.reopen();
    let (fence_tx, fence_rx) = mpsc::channel();
    state.persist_tx = fence_tx;
    state.select_test_scripted_engram_budget_clock();
    let clock = state.engram_budget_clock();

    let project = create_test_project(&state, &project_root, "Shared Codex shutdown retry");
    let session_a = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        state
            .commit_locked(&mut inner)
            .expect("engram project setting should commit");
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-shutdown-retry");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    let prompt_id = queue_human_prompt(
        &state,
        &session_a,
        "Queued Human interrupted by shutdown during automatic retry fence",
    );

    let recv_human_fence = |label: &str| loop {
        let request = phase_sync::receive(&fence_rx, label);
        if let PersistRequest::Fence(fence) = request
            && matches!(&fence.target, PersistFenceTarget::HumanPromptRow { .. })
        {
            break fence;
        }
    };

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let first_fence = recv_human_fence("initial Human promotion fence reaches channel");
    reader.wait_processed("session A turn/completed returns immediately with pending fence");

    // 1. Live deadline expires while NOT shutting down -> pauses queue with
    //    HumanStartFailed + Error and arms the automatic recovery fence.
    clock.advance(std::time::Duration::from_secs(21));
    let recovery_fence = recv_human_fence("automatic recovery fence armed after live deadline");
    drop(first_fence);
    {
        let inner = state.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Error);
        assert!(record_a.session.queue_paused);
        assert_eq!(
            record_a
                .queue_pause_reason
                .as_ref()
                .map(|reason| reason.cause),
            Some(QueuePauseCause::HumanStartFailed)
        );
    }

    // 2. Recovery fence acknowledges -> automatic retry clears the pause,
    //    promotes the Human head, and queues the retry's promotion fence.
    recovery_fence.finish(Ok(()));
    let retry_fence = recv_human_fence("automatic retry promotion fence reaches channel");

    // 3. Graceful shutdown begins while the retry's promotion fence is pending.
    state.trigger_shutdown_signal();
    retry_fence.finish(Err(PersistFenceError::Shutdown));
    state
        .shutdown_persist_checked()
        .expect("final SQLite shutdown cut should succeed after joining retry worker");
    drop(fence_rx);
    reader.finish();

    assert!(
        input.try_recv().is_err(),
        "known-unsent retry Human prompt must not be sent after shutdown starts"
    );
    drop(state);

    // Reload from SQLite: the obsolete automatic persistence-failure pause must
    // be released so the confirmed-unsent prompt reloads Idle and runnable.
    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load persisted SQLite cut");
    {
        let inner = restarted.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Idle);
        assert!(!record_a.session.queue_paused);
        assert!(record_a.queue_pause_reason.is_none());
        assert!(record_a.human_prompt_turn.is_none());
        assert!(!record_a.session.preview.contains("Resume"));
        assert_eq!(
            record_a.session.preview,
            make_preview("Queued Human interrupted by shutdown during automatic retry fence")
        );
        assert_eq!(record_a.queued_prompts.len(), 1);
        let head = &record_a.queued_prompts[0];
        assert_eq!(head.pending_prompt.id, prompt_id);
        assert!(!head.engram_ordinary_handoff);
        assert!(head.promoted_message_index.is_none());
        assert!(ordinary_queue_entry_is_runnable(record_a, head));
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted test state should shut down cleanly");
}

#[test]
fn shared_codex_shutdown_before_recovery_fence_ack_reloads_unpaused_and_preserves_operator_stop() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let project_root = TestTempRoot::create("shared-codex-shutdown-pre-ack-root");
    let state_root = TestTempRoot::create("shared-codex-shutdown-pre-ack-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should initialize with real SQLite database");
    state.agent_runtime_spawning_enabled = false;
    state
        .shutdown_persist_checked()
        .expect("initial persist worker should retire cleanly before installing fence capture");
    state.persist_settlement_lifetime.reopen();
    let (fence_tx, fence_rx) = mpsc::channel();
    state.persist_tx = fence_tx;
    state.select_test_scripted_engram_budget_clock();
    let clock = state.engram_budget_clock();

    let project = create_test_project(&state, &project_root, "Shared Codex shutdown pre-ack");
    let session_a = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    let session_b = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    let session_c = create_test_project_session(&state, Agent::Codex, &project, &project_root);
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        state
            .commit_locked(&mut inner)
            .expect("engram project setting should commit");
    }
    let (runtime, input, process) = test_shared_codex_runtime("shared-codex-shutdown-pre-ack");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_c, "thread-c", "turn-c-1", 1,
    );
    let prompt_a_text = "Queued Human interrupted by shutdown before recovery ACK";
    let prompt_b_text = "Operator-stopped Human must remain paused across shutdown";
    let prompt_c_text = "Queued Human whose recovery fence missed final drain";
    let prompt_a_id = queue_human_prompt(&state, &session_a, prompt_a_text);
    let prompt_b_id = queue_human_prompt(&state, &session_b, prompt_b_text);
    let prompt_c_id = queue_human_prompt(&state, &session_c, prompt_c_text);

    let recv_human_fence_for = |target_session: &str, label: &str| loop {
        let request = phase_sync::receive(&fence_rx, label);
        if let PersistRequest::Fence(fence) = request
            && matches!(
                &fence.target,
                PersistFenceTarget::HumanPromptRow { session_id, .. } if session_id == target_session
            )
        {
            break fence;
        }
    };

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let first_fence_a = recv_human_fence_for(&session_a, "session A initial promotion fence");
    reader.wait_processed("session A turn/completed returns immediately with pending fence");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    let first_fence_b = recv_human_fence_for(&session_b, "session B initial promotion fence");
    reader.wait_processed("session B turn/completed returns immediately with pending fence");
    reader.send(turn_completed("thread-c", "turn-c-1"));
    let first_fence_c = recv_human_fence_for(&session_c, "session C initial promotion fence");
    reader.wait_processed("session C turn/completed returns immediately with pending fence");

    // 1. Live deadline expires while NOT shutting down -> all three sessions
    //    pause with HumanStartFailed + Error and arm exact-owner recovery fences.
    clock.advance(std::time::Duration::from_secs(21));
    let mut recovery_a = None;
    let mut recovery_b = None;
    let mut recovery_c = None;
    while recovery_a.is_none() || recovery_b.is_none() || recovery_c.is_none() {
        let request = phase_sync::receive(&fence_rx, "recovery fence after live deadline");
        if let PersistRequest::Fence(fence) = request {
            if let PersistFenceTarget::HumanPromptRow { session_id, .. } = &fence.target {
                if session_id == &session_a {
                    recovery_a = Some(fence);
                } else if session_id == &session_b {
                    recovery_b = Some(fence);
                } else if session_id == &session_c {
                    recovery_c = Some(fence);
                }
            }
        }
    }
    let recovery_a = recovery_a.expect("session A recovery fence armed");
    let recovery_b = recovery_b.expect("session B recovery fence armed");
    let recovery_c = recovery_c.expect("session C recovery fence armed");
    drop(first_fence_a);
    drop(first_fence_b);
    drop(first_fence_c);

    // 2. Operator explicitly stops session B before shutdown begins -> session
    //    B's pause is now operator-owned and must be preserved across shutdown.
    {
        let mut inner = state.inner.lock().unwrap();
        let index_b = inner.find_session_index(&session_b).unwrap();
        inner.sessions[index_b].pause_queue_for_operator_stop();
        inner.stamp_session_at_index(index_b);
    }

    // 3. Graceful shutdown starts BEFORE any recovery fence settles:
    //    - sessions A and B are acknowledged Ok(()) in the final writer tick,
    //    - session C's unread recovery fence is dropped when the writer exits
    //      (resolving PersistFence::drop -> Err(PersistFenceError::WorkerStopped)).
    //    Neither A, B, nor C may send to the provider; A and C release their
    //    owned HumanStartFailed pauses while B preserves its operator Stop pause.
    state.trigger_shutdown_signal();
    recovery_a.finish(Ok(()));
    recovery_b.finish(Ok(()));
    drop(recovery_c);
    state
        .shutdown_persist_checked()
        .expect("final SQLite shutdown cut should succeed after pre-ack recovery fences settle");
    drop(fence_rx);
    reader.finish();

    assert!(
        input.try_recv().is_err(),
        "no Human prompt may be sent to provider once graceful shutdown starts"
    );
    drop(state);

    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load persisted SQLite cut");
    {
        let inner = restarted.inner.lock().unwrap();
        let record_a = &inner.sessions[inner.find_session_index(&session_a).unwrap()];
        assert_eq!(record_a.session.status, SessionStatus::Idle);
        assert!(!record_a.session.queue_paused);
        assert!(record_a.queue_pause_reason.is_none());
        assert!(record_a.human_prompt_turn.is_none());
        assert!(!record_a.session.preview.contains("Resume"));
        assert_eq!(record_a.session.preview, make_preview(prompt_a_text));
        assert_eq!(record_a.queued_prompts.len(), 1);
        assert_eq!(record_a.queued_prompts[0].pending_prompt.id, prompt_a_id);
        assert!(ordinary_queue_entry_is_runnable(
            record_a,
            &record_a.queued_prompts[0]
        ));

        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert!(record_b.session.queue_paused);
        assert!(record_b.engram.operator_paused);
        assert_eq!(
            record_b
                .queue_pause_reason
                .as_ref()
                .map(|reason| reason.cause),
            Some(QueuePauseCause::StopRequested)
        );
        assert_eq!(record_b.queued_prompts.len(), 1);
        assert_eq!(record_b.queued_prompts[0].pending_prompt.id, prompt_b_id);

        let record_c = &inner.sessions[inner.find_session_index(&session_c).unwrap()];
        assert_eq!(record_c.session.status, SessionStatus::Idle);
        assert!(!record_c.session.queue_paused);
        assert!(record_c.queue_pause_reason.is_none());
        assert!(record_c.human_prompt_turn.is_none());
        assert!(!record_c.session.preview.contains("Resume"));
        assert_eq!(record_c.session.preview, make_preview(prompt_c_text));
        assert_eq!(record_c.queued_prompts.len(), 1);
        assert_eq!(record_c.queued_prompts[0].pending_prompt.id, prompt_c_id);
        assert!(ordinary_queue_entry_is_runnable(
            record_c,
            &record_c.queued_prompts[0]
        ));
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted test state should shut down cleanly");
}

#[test]
fn shared_codex_orchestrator_destination_replacement_human_head_does_not_block_shared_reader() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let project = create_test_project(
        &state,
        fixture.root.path(),
        "Shared Codex orchestrator replacement Human",
    );
    let session_a =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_b =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_c =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let session_d =
        create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let mut instance = sample_remote_orchestrator_state(
            &project,
            &fixture.root.path().to_string_lossy(),
            1,
            OrchestratorInstanceStatus::Running,
        )
        .orchestrators
        .remove(0);
        instance.session_instances[0].session_id = session_a.clone();
        instance.session_instances[1].session_id = session_c.clone();
        let mut second_instance = sample_remote_orchestrator_state(
            &project,
            &fixture.root.path().to_string_lossy(),
            1,
            OrchestratorInstanceStatus::Running,
        )
        .orchestrators
        .remove(0);
        second_instance.id = "orchestrator-2".to_owned();
        second_instance.session_instances[0].session_id = session_a.clone();
        second_instance.session_instances[1].session_id = session_d.clone();
        inner.orchestrator_instances.push(instance);
        inner.orchestrator_instances.push(second_instance);
        for dest_id in [&session_c, &session_d] {
            let dest = inner
                .session_mut(dest_id)
                .expect("destination session exists");
            dest.session.status = SessionStatus::Idle;
        }
    }
    let (runtime, input, process) =
        test_shared_codex_runtime("shared-codex-orchestrator-replacement-human");
    attach_shared_codex_session(
        &state, &runtime, &process, &session_a, "thread-a", "turn-a-1", 1,
    );
    attach_shared_codex_session(
        &state, &runtime, &process, &session_b, "thread-b", "turn-b-1", 1,
    );
    {
        let mut inner = state.inner.lock().unwrap();
        for (dest_id, thread_id) in [(&session_c, "thread-c"), (&session_d, "thread-d")] {
            let dest = inner
                .session_mut(dest_id)
                .expect("destination session exists");
            dest.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
                runtime_id: runtime.runtime_id.clone(),
                input_tx: runtime.input_tx.clone(),
                process: process.clone(),
                shared_session: Some(SharedCodexSessionHandle {
                    runtime: runtime.clone(),
                    session_id: dest_id.clone(),
                }),
            });
            dest.external_session_id = Some(thread_id.to_owned());
            dest.session.status = SessionStatus::Idle;
        }
    }
    state.persist_tx = fixture.tx.clone();

    // Between committing the orchestrator transition and draining session C,
    // cancel the transition prompt and insert a replacement Human head.
    let replaced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let state_in_hook = state.clone();
        let dest_id = session_c.clone();
        let replaced = replaced.clone();
        *state
            .runtime_observation_lifetime
            .install_hook
            .lock()
            .unwrap() = Some(Arc::new(move |phase| {
            if phase == "orchestrator_transition_accepted"
                && !replaced.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let mut inner = state_in_hook.inner.lock().unwrap();
                let record = inner
                    .session_mut(&dest_id)
                    .expect("destination session exists");
                record.queued_prompts.clear();
                sync_pending_prompts(record);
                drop(inner);
                let _ = queue_human_prompt(
                    &state_in_hook,
                    &dest_id,
                    "Replacement Human head during orchestrator drain",
                );
            }
        }));
    }

    let reader = SharedCodexReaderHarness::spawn(state.clone(), runtime.clone());
    reader.send(agent_message_delta(
        "thread-a",
        "turn-a-1",
        "item-a-1",
        "Transition payload",
    ));
    reader.wait_processed("session A delta recorded");
    reader.send(turn_completed("thread-a", "turn-a-1"));
    let c_promotion = accept_human_fence(&mut fixture);
    reader.wait_processed(
        "session A turn/completed returns immediately while replacement Human fence on C is held",
    );
    *state
        .runtime_observation_lifetime
        .install_hook
        .lock()
        .unwrap() = None;
    assert!(replaced.load(std::sync::atomic::Ordering::SeqCst));
    // Another ready orchestrator transition in the same pass still advances
    // and delivers to session D while session C's replacement Human fence
    // remains pending.
    let CodexRuntimeCommand::Prompt {
        session_id: sibling_transition_session,
        command: sibling_transition_command,
    } = phase_sync::receive(
        &input,
        "second ready orchestrator transition delivers to session D while C Human fence is held",
    )
    else {
        panic!("expected Codex prompt command for second orchestrator transition");
    };
    assert_eq!(sibling_transition_session, session_d);
    assert!(
        sibling_transition_command
            .prompt
            .contains("Transition payload")
    );
    assert!(input.try_recv().is_err());
    {
        let inner = state.inner.lock().unwrap();
        assert!(
            inner
                .orchestrator_instances
                .iter()
                .all(|instance| instance.pending_transitions.is_empty()),
            "all ready transitions in the pass must be accepted despite session C prompt replacement"
        );
    }

    // Sibling B completes on the shared Codex reader while session C's
    // replacement Human persistence fence is still held.
    reader.send(agent_message_delta(
        "thread-b",
        "turn-b-1",
        "item-b-1",
        "Sibling B completed while C orchestrator replacement Human waited",
    ));
    reader.wait_processed("sibling B delta during C replacement Human fence");
    reader.send(turn_completed("thread-b", "turn-b-1"));
    reader.wait_processed("sibling B completed during C replacement Human fence");
    {
        let inner = state.inner.lock().unwrap();
        let record_b = &inner.sessions[inner.find_session_index(&session_b).unwrap()];
        assert_eq!(record_b.session.status, SessionStatus::Idle);
        assert!(record_b.session.messages.iter().any(|message| matches!(
            message,
            Message::Text { text, .. }
                if text == "Sibling B completed while C orchestrator replacement Human waited"
        )));
    }
    assert_eq!(poll(&c_promotion), None);

    // Once C's fence resolves, the replacement Human prompt delivers cleanly.
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&c_promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id: delivered_session,
        command,
    } = phase_sync::receive(
        &input,
        "session C replacement Human delivered after async persistence confirmation",
    )
    else {
        panic!("expected Codex prompt command");
    };
    assert_eq!(delivered_session, session_c);
    assert!(
        command
            .prompt
            .contains("Replacement Human head during orchestrator drain")
    );
    assert!(input.try_recv().is_err());
    reader.assert_alive();
    reader.finish();
    state.persist_settlement_lifetime.stop_and_join();
}
