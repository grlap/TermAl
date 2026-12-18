//! Capacity recovery resumes queued work as a new turn, preserving prior work.

use super::*;

#[path = "provider_capacity_terminal_ownership.rs"]
mod terminal_ownership;

struct CapacityFixture {
    state: AppState,
    session_id: String,
    runtime: SharedCodexRuntime,
    input_rx: mpsc::Receiver<CodexRuntimeCommand>,
    failed_generation: u64,
    sender_id: String,
}

impl CapacityFixture {
    fn started_mailbox_turn() -> Self {
        Self::mailbox_turn(true)
    }

    fn mailbox_turn(started: bool) -> Self {
        Self::mailbox_turn_with_history(started, false)
    }

    fn mailbox_turn_with_history(started: bool, reload_unknown: bool) -> Self {
        let (state, sender_id, session_id) = mailboxes::mailbox_test_state();
        let (runtime, input_rx, process) = test_shared_codex_runtime("capacity-recovery");
        {
            let mut inner = state.inner.lock().unwrap();
            let codex_index = inner.find_session_index(&sender_id).unwrap();
            let codex_session = inner.sessions[codex_index].session.clone();
            let index = inner.find_session_index(&session_id).unwrap();
            let record = &mut inner.sessions[index];
            // Reuse the valid Codex wire shape, including agent-specific
            // settings, while keeping this target's identity and busy state.
            record.session = codex_session;
            record.session.id = session_id.clone();
            record.session.name = "Capacity root".to_owned();
            if reload_unknown {
                record.session.status = SessionStatus::Idle;
                crate::tests::prompt_delivery::native_waits::seed_unknowns(
                    &mut inner,
                    index,
                    &session_id,
                    &["prior-boot"],
                    &Default::default(),
                );
                let record = &mut inner.sessions[index];
                let id = record.prompt_deliveries.keys().next().unwrap().clone();
                record
                    .prompt_deliveries
                    .get_mut(&id)
                    .unwrap()
                    .turn_generation = Some(1);
                sync_pending_prompts(record);
                assert!(
                    record
                        .session
                        .prompt_deliveries
                        .has_current_ambiguous_turn(1)
                );
                *record = PersistedSessionRecord::from_record(record)
                    .into_record()
                    .unwrap();
                assert_eq!(record.active_turn_generation, 0);
                assert_eq!(record.prompt_deliveries[&id].turn_generation, Some(1));
            }
            let record = &mut inner.sessions[index];
            record.session.status = SessionStatus::Active;
            record.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
                runtime_id: runtime.runtime_id.clone(),
                input_tx: runtime.input_tx.clone(),
                process,
                shared_session: Some(SharedCodexSessionHandle {
                    runtime: runtime.clone(),
                    session_id: session_id.clone(),
                }),
            });
        }
        state
            .append_mailbox_message_and_notify(
                &sender_id,
                SendMailboxMessageRequest {
                    target_session_id: session_id.clone(),
                    message: "Continue the queued task after checking its current state."
                        .to_owned(),
                    idempotency_key: "capacity-fixture-wake".to_owned(),
                    topic: None,
                    state_stamp: None,
                    class: Some("routine".to_owned()),
                },
            )
            .unwrap();
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Idle;
        }
        let dispatch = state
            .dispatch_next_queued_turn(&session_id, false)
            .unwrap()
            .unwrap();
        deliver_turn_dispatch(&state, dispatch).expect("fixture runtime accepts the mailbox turn");
        let failed_generation = match recv_within_guard(&input_rx, "initial capacity fixture turn")
        {
            Ok(CodexRuntimeCommand::Prompt { command, .. }) => command.active_turn_generation,
            _ => panic!("expected the initial prompt"),
        };
        runtime.sessions.lock().unwrap().insert(
            session_id.clone(),
            SharedCodexSessionState {
                thread_id: Some("capacity-thread".to_owned()),
                active_turn_generation: Some(failed_generation),
                ..SharedCodexSessionState::default()
            },
        );
        runtime
            .thread_sessions
            .lock()
            .unwrap()
            .insert("capacity-thread".to_owned(), session_id.clone());
        let fixture = Self {
            state,
            session_id,
            runtime,
            input_rx,
            failed_generation,
            sender_id,
        };
        if !started {
            fixture
                .runtime
                .sessions
                .lock()
                .unwrap()
                .get_mut(&fixture.session_id)
                .unwrap()
                .turn_id = Some("capacity-turn".to_owned());
            return fixture;
        }
        fixture.event(json!({
            "method": "turn/started",
            "params": { "threadId": "capacity-thread", "turn": { "id": "capacity-turn" } }
        }));
        fixture.event(json!({
            "method": "item/completed",
            "params": {
                "threadId": "capacity-thread", "turnId": "capacity-turn",
                "item": { "id": "prior-answer", "type": "agentMessage", "text": "Prior work is complete." }
            }
        }));
        fixture.event(json!({
            "method": "item/completed",
            "params": {
                "threadId": "capacity-thread", "turnId": "capacity-turn",
                "item": {
                    "id": "prior-tool", "type": "commandExecution", "command": "fixture-check",
                    "aggregatedOutput": "prior tool result", "status": "completed", "exitCode": 0
                }
            }
        }));
        fixture.assert_prior_work();
        fixture
    }

    fn event(&self, message: Value) {
        handle_shared_codex_app_server_message(
            &message,
            &self.state,
            &self.runtime.runtime_id,
            &Arc::new(Mutex::new(HashMap::new())),
            &self.runtime.sessions,
            &self.runtime.thread_sessions,
            &self.runtime.input_tx,
        )
        .expect("fixture event should be handled");
    }

    fn capacity_failure(&self) {
        let turn_id = self.runtime.sessions.lock().unwrap()[&self.session_id]
            .turn_id
            .clone()
            .unwrap();
        // ErrorNotification from the installed app-server schema: willRetry
        // belongs to params; the enum is structured error.codexErrorInfo.
        self.event(json!({
            "method": "error",
            "params": {
                "threadId": "capacity-thread", "turnId": turn_id, "willRetry": false,
                "error": { "message": "Selected model is at capacity.", "codexErrorInfo": "serverOverloaded" }
            }
        }));
    }

    fn due(&self) -> chrono::DateTime<chrono::Utc> {
        let inner = self.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&self.session_id).unwrap()];
        chrono::DateTime::parse_from_rfc3339(
            record
                .provider_capacity_retry
                .as_ref()
                .unwrap()
                .due_at
                .as_ref()
                .unwrap(),
        )
        .unwrap()
        .with_timezone(&chrono::Utc)
    }

    fn fire(&self) {
        let due = self.due();
        // One tick charges and saves the attempt; the next may Resume once
        // that content is acknowledged. Neither tick waits real minutes.
        self.state.provider_capacity_retry_tick(due);
        self.state.provider_capacity_retry_tick(due);
        self.state.provider_capacity_retry_tick(due);
    }

    fn start_recovery(&self) -> CodexPromptCommand {
        let command = match recv_within_guard(&self.input_rx, "automatic capacity Resume") {
            Ok(CodexRuntimeCommand::Prompt { command, .. }) => command,
            _ => panic!("expected a recovered prompt"),
        };
        {
            let mut sessions = self.runtime.sessions.lock().unwrap();
            let session = sessions.get_mut(&self.session_id).unwrap();
            session.active_turn_generation = Some(command.active_turn_generation);
        }
        self.event(json!({ "method": "turn/started", "params": {
            "threadId": "capacity-thread", "turn": { "id": format!("recovery-{}", command.active_turn_generation) }
        }}));
        assert!(matches!(
            self.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        command
    }

    fn assert_manual(&self) {
        let inner = self.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&self.session_id).unwrap()];
        assert!(record.provider_capacity_retry.is_none());
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert!(matches!(
            self.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    fn assert_prior_work(&self) {
        let snapshot = self.state.full_snapshot();
        let session = snapshot
            .sessions
            .iter()
            .find(|s| s.id == self.session_id)
            .unwrap();
        assert!(session.messages.iter().any(
            |message| matches!(message, Message::Text { author: Author::Assistant, text, .. }
                if text == "Prior work is complete.")
        ));
        assert!(session.messages.iter().any(|message|
            matches!(message, Message::Command { command, output, status: CommandStatus::Success, .. }
                if command == "fixture-check" && output == "prior tool result")));
    }
}

fn quota_selection_readiness(state: &AppState) {
    state.agent_readiness_cache.write().unwrap().refresh_probe(
        [Agent::Claude, Agent::Codex]
            .into_iter()
            .map(|agent| AgentReadiness {
                agent,
                status: AgentReadinessStatus::Ready,
                blocking: false,
                detail: String::new(),
                warning_detail: None,
                command_path: None,
            })
            .collect(),
    );
}

#[test]
fn evaluator_quota_codex_uses_only_current_typed_terminals() {
    for (kind, retrying, expected) in [
        ("usageLimitExceeded", false, Agent::Claude),
        ("usageLimitExceeded", true, Agent::Codex),
        ("serverOverloaded", false, Agent::Codex),
        ("other", false, Agent::Codex),
    ] {
        let fixture = CapacityFixture::started_mailbox_turn();
        quota_selection_readiness(&fixture.state);
        let error = json!({"method":"error", "params":{
            "threadId":"capacity-thread", "turnId":"capacity-turn", "willRetry":retrying,
            "error":{"message":"You've hit your usage limit", "codexErrorInfo":kind}
        }});
        fixture.event(error.clone());
        assert_eq!(
            fixture
                .state
                .auto_acceptance_evaluator_selection(Agent::Claude)
                .unwrap()
                .0,
            expected,
            "{kind}"
        );
        if kind == "usageLimitExceeded" && !retrying {
            fixture
                .state
                .agent_readiness_cache
                .write()
                .unwrap()
                .evaluator_usage_limits[1] =
                Some(std::time::Instant::now() - EVALUATOR_USAGE_LIMIT_WINDOW);
            fixture.event(error);
            assert_eq!(
                fixture
                    .state
                    .auto_acceptance_evaluator_selection(Agent::Claude)
                    .unwrap()
                    .0,
                Agent::Codex,
                "a duplicate terminal cannot restart the window"
            );
        }
    }
}

#[test]
fn evaluator_quota_only_a_later_correlated_success_clears_the_vendor() {
    let fixture = CapacityFixture::started_mailbox_turn();
    quota_selection_readiness(&fixture.state);
    fixture.event(json!({"method":"turn/completed", "params":{
        "threadId":"capacity-thread", "turn":{"id":"capacity-turn", "error":{
            "message":"quota exhausted", "codexErrorInfo":"usageLimitExceeded"}}
    }}));
    let runtime = RuntimeToken::Codex(fixture.runtime.runtime_id.clone());
    let next = fixture.failed_generation + 1;
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].active_turn_generation = next;
        inner.sessions[index].session.status = SessionStatus::Active;
    }
    fixture
        .state
        .finish_turn_ok_if_runtime_and_generation_match(
            &fixture.session_id,
            &runtime,
            fixture.failed_generation,
        )
        .unwrap();
    assert_eq!(
        fixture
            .state
            .auto_acceptance_evaluator_selection(Agent::Claude)
            .unwrap()
            .0,
        Agent::Claude,
        "stale success cannot clear the observation"
    );
    fixture
        .state
        .finish_turn_ok_if_runtime_and_generation_match(&fixture.session_id, &runtime, next)
        .unwrap();
    assert_eq!(
        fixture
            .state
            .auto_acceptance_evaluator_selection(Agent::Claude)
            .unwrap()
            .0,
        Agent::Codex
    );
}

#[test]
fn evaluator_quota_stale_generation_and_stop_cannot_block_auto() {
    for stopping in [false, true] {
        let fixture = CapacityFixture::started_mailbox_turn();
        quota_selection_readiness(&fixture.state);
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            if stopping {
                inner.sessions[index].runtime_stop_in_progress = true;
            } else {
                inner.sessions[index].active_turn_generation += 1;
            }
        }
        fixture.event(json!({"method":"turn/completed", "params":{
            "threadId":"capacity-thread", "turn":{"id":"capacity-turn", "error":{
                "message":"quota exhausted", "codexErrorInfo":"usageLimitExceeded"}}
        }}));
        assert_eq!(
            fixture
                .state
                .auto_acceptance_evaluator_selection(Agent::Claude)
                .unwrap()
                .0,
            Agent::Codex,
            "unsettled or stale callback is not an Auto veto"
        );
    }
}

#[test]
fn typed_capacity_after_started_turn_waits_for_automatic_resume() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    fixture.assert_prior_work();
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let snapshot = fixture.state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|s| s.id == fixture.session_id)
        .unwrap();
    // Fail-first witness uses only the existing public snapshot: the baseline
    // leaves Error/queuePaused here instead of scheduling capacity recovery.
    assert!(
        session
            .preview
            .starts_with("Waiting: provider at capacity, retry 1/8 at "),
        "typed terminal capacity must schedule recovery; actual preview: {}",
        session.preview
    );
    assert_ne!(session.status, SessionStatus::Error);
    assert!(session.provider_capacity_waiting);
}

#[test]
fn a_live_connection_reset_defers_execution_but_not_capacity_failure_finalization() {
    let fixture = CapacityFixture::started_mailbox_turn();
    let (project, reset_generation) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let project = inner
            .create_project(
                Some("Capacity during connection cleanup".to_owned()),
                fixture
                    .state
                    .test_temp_root
                    .as_ref()
                    .unwrap()
                    .path()
                    .to_string_lossy()
                    .into_owned(),
                default_local_remote_id(),
            )
            .id;
        inner
            .session_mut(&fixture.session_id)
            .unwrap()
            .session
            .project_id = Some(project.clone());
        let generation = inner.engram_project_resets.claim(&project).unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        assert!(session_resource_reset_in_progress(
            &inner,
            &inner.sessions[index]
        ));
        fixture.state.commit_locked(&mut inner).unwrap();
        (project, generation)
    };

    // The real typed terminal notification runs both prepare and finish while
    // the same connection-reset generation remains live.
    fixture.capacity_failure();
    let (retry, waiting_preview, queued_prompt) = {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .engram_project_resets
                .is_owned_by(&project, reset_generation)
        );
        let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
        let retry = record
            .provider_capacity_retry
            .as_ref()
            .expect("a live reset must not prevent arming a typed capacity failure");
        assert!(
            retry.due_at.is_some(),
            "a live reset must not strand a half-armed retry"
        );
        assert_eq!(retry.generation, fixture.failed_generation);
        assert_eq!(retry.attempts, 0);
        assert!(!retry.recovering && !retry.dispatched);
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(
            record.orchestrator_auto_dispatch_blocked && record.session.provider_capacity_waiting
        );
        assert!(
            record
                .session
                .preview
                .starts_with("Waiting: provider at capacity, retry 1/8 at ")
        );
        // This fixture has no persist worker: the production row-specific
        // synchronous fallback must acknowledge the actual committed image.
        assert!(
            retry.saved,
            "finalization must obtain the capacity durability ACK"
        );
        assert!(retry.fence.is_none());
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::Mailbox);
        (
            retry.clone(),
            record.session.preview.clone(),
            record.queued_prompts[0].pending_prompt.text.clone(),
        )
    };
    {
        let connection =
            rusqlite::Connection::open(fixture.state.persistence_path.as_path()).unwrap();
        let target = PersistFenceTarget::ProviderCapacityRecovery {
            session_id: fixture.session_id.clone(),
            content: serde_json::to_value(Some(&retry)).unwrap(),
        };
        assert!(
            target.is_already_durable(&connection).unwrap(),
            "the exact finalized retry must be visible to a separate SQLite reader"
        );
        let stored: String = connection
            .query_row(
                "SELECT value_json FROM sessions WHERE id = ?1",
                [&fixture.session_id],
                |row| row.get(0),
            )
            .unwrap();
        let persisted: PersistedSessionRecord = serde_json::from_str(&stored).unwrap();
        assert_eq!(persisted.session.status, SessionStatus::Idle);
        assert_eq!(persisted.session.preview, waiting_preview);
        assert!(
            persisted
                .provider_capacity_retry
                .as_ref()
                .unwrap()
                .due_at
                .is_some()
        );
    }

    // Even at its due time, repeated real ticks cannot charge or dispatch
    // this acknowledged retry through the live connection-reset owner.
    let due = fixture.due();
    fixture.fire();
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .engram_project_resets
                .is_owned_by(&project, reset_generation)
        );
        let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert_eq!(record.active_turn_generation, fixture.failed_generation);
        assert_eq!(record.session.preview, waiting_preview);
        assert_eq!(
            serde_json::to_value(&record.provider_capacity_retry).unwrap(),
            serde_json::to_value(Some(&retry)).unwrap()
        );
        assert!(record.provider_capacity_retry.as_ref().unwrap().saved);
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].pending_prompt.text, queued_prompt);
        assert!(
            inner
                .engram_project_resets
                .release(&project, reset_generation)
        );
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        assert!(!session_resource_reset_in_progress(
            &inner,
            &inner.sessions[index]
        ));
    }
    fixture.fire();
    let command = fixture.start_recovery();
    assert_eq!(command.prompt, queued_prompt);
    assert_eq!(
        command.active_turn_generation,
        fixture.failed_generation.wrapping_add(1).max(1)
    );
    for _ in 0..3 {
        fixture.state.provider_capacity_retry_tick(due);
    }
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let inner = fixture.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
    assert_eq!(record.session.status, SessionStatus::Active);
    assert!(record.queued_prompts.is_empty());
    let recovered = record.provider_capacity_retry.as_ref().unwrap();
    assert_eq!(recovered.nonce, retry.nonce);
    assert_eq!(recovered.attempts, 1);
    assert!(recovered.recovering && recovered.dispatched);
}

#[test]
fn manual_resume_promotes_current_mailbox_head_as_one_new_turn() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    let queued_text = {
        let inner = fixture.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert_eq!(record.queued_prompts.len(), 1);
        record
            .queued_prompts
            .front()
            .unwrap()
            .pending_prompt
            .text
            .clone()
    };
    fixture
        .state
        .resume_session_queue(&fixture.session_id)
        .unwrap();
    let (session_id, command) = match recv_within_guard(&fixture.input_rx, "manual capacity Resume")
    {
        Ok(CodexRuntimeCommand::Prompt {
            session_id,
            command,
        }) => (session_id, command),
        _ => panic!("expected the resumed queue head"),
    };
    assert_eq!(session_id, fixture.session_id);
    assert_eq!(command.prompt, queued_text);
    assert!(command.active_turn_generation > fixture.failed_generation);
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    fixture.assert_prior_work();
}

#[test]
fn duplicate_capacity_terminals_preserve_the_same_schedule() {
    for error_first in [false, true] {
        let fixture = CapacityFixture::started_mailbox_turn();
        let completion = json!({ "method": "turn/completed", "params": {
            "threadId": "capacity-thread", "turn": { "id": "capacity-turn", "error": {
                "message": "Selected model is at capacity.", "codexErrorInfo": "serverOverloaded"
            }}
        }});
        if error_first {
            fixture.capacity_failure();
        } else {
            fixture.event(completion.clone());
        }
        let before = {
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
            (
                serde_json::to_value(record.provider_capacity_retry.as_ref().unwrap()).unwrap(),
                record.session.preview.clone(),
            )
        };
        fixture.event(completion.clone());
        fixture.event(completion);
        fixture.event(json!({ "method": "error", "params": {
            "threadId": "capacity-thread", "turnId": "capacity-turn", "willRetry": false,
            "error": { "message": "Selected model is at capacity.", "codexErrorInfo": "serverOverloaded" }
        }}));
        {
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
            assert_eq!(
                serde_json::to_value(record.provider_capacity_retry.as_ref().unwrap()).unwrap(),
                before.0
            );
            assert_eq!(record.session.preview, before.1);
            assert!(record.session.provider_capacity_waiting);
        }
        fixture.fire();
        fixture.start_recovery();
    }
}

#[test]
fn an_unbound_capacity_error_cannot_terminalize_an_unarmed_turn() {
    let fixture = CapacityFixture::mailbox_turn(false);
    fixture
        .runtime
        .sessions
        .lock()
        .unwrap()
        .get_mut(&fixture.session_id)
        .unwrap()
        .turn_id = None;
    fixture.event(json!({ "method": "error", "params": {
        "threadId": "capacity-thread", "turnId": "capacity-turn", "willRetry": false,
        "error": { "message": "Selected model is at capacity.", "codexErrorInfo": "serverOverloaded" }
    }}));
    let snapshot = fixture.state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == fixture.session_id)
        .unwrap();
    assert_eq!(session.status, SessionStatus::Active);
    assert!(!session.preview.contains("Selected model is at capacity"));
    // Neither a handshake nor an established turn associates this event.
    let inner = fixture.state.inner.lock().unwrap();
    assert!(
        inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
            .provider_capacity_retry
            .is_none()
    );
    assert!(fixture.input_rx.try_recv().is_err());
}

#[test]
fn a_delayed_receipt_ack_cannot_outlive_capacity_cancellation_or_settings() {
    use crate::tests::prompt_delivery::{DeliveryWriter, HeldFence};
    for change in ["control", "tail_cancel", "settings"] {
        let mut fixture = CapacityFixture::started_mailbox_turn();
        fixture.capacity_failure();
        let writer = DeliveryWriter::attach(&mut fixture.state);
        let (head_id, tail_id) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            let record = &mut inner.sessions[index];
            let id = record
                .queued_prompts
                .front()
                .unwrap()
                .pending_prompt
                .id
                .clone();
            let mut tail = record.queued_prompts.front().unwrap().clone();
            tail.pending_prompt.id = Uuid::new_v4().to_string();
            tail.source = QueuedPromptSource::User;
            let tail_id = tail.pending_prompt.id.clone();
            record.queued_prompts.push_back(tail);
            let sequence = next_prompt_delivery_sequence(record);
            record.prompt_deliveries.insert_mut(
                id.clone(),
                PromptDelivery {
                    wait_resume: None,
                    remote_prompt: None,
                    federation_operation: None,
                    federation_handoff_started: false,
                    disposition: PromptDeliveryDisposition::Pending,
                    attempt: 0,
                    write_ahead: Uuid::new_v4().to_string(),
                    sequence,
                    message_id: None,
                    turn_generation: None,
                    attempt_key: None,
                    reason: None,
                    entry: None,
                    write_ahead_acknowledged: false,
                    resume: None,
                    runtime_write: PromptRuntimeWrite::Untracked,
                },
            );
            sync_prompt_delivery_view(record);
            fixture.state.commit_locked(&mut inner).unwrap();
            (id, tail_id)
        };
        let (nonce, owner) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            let record = &mut inner.sessions[index];
            let retry = record.provider_capacity_retry.as_mut().unwrap();
            retry.recovering = true;
            retry.dispatched = true;
            retry.attempts = 1;
            retry.due_at = None;
            let nonce = retry.nonce.clone();
            record.session.status = SessionStatus::Error;
            record.session.provider_capacity_waiting = false;
            let mut owner = QueuedTurnOwner::capture(record).unwrap();
            owner.capacity_nonce = Some(nonce.clone());
            (nonce, owner)
        };
        assert!(matches!(
            fixture
                .state
                .resume_local_session_queue_inner(&fixture.session_id, Some(owner), Some(&nonce),)
                .unwrap(),
            Some(TurnDispatchDeliveryOutcome::Scheduled)
        ));
        let fence = writer.take(HeldFence::WriteAhead);
        let write_ahead = {
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
            let receipt = &record.prompt_deliveries[&head_id];
            assert!(receipt.resume.is_some());
            receipt.write_ahead.clone()
        };
        match change {
            "tail_cancel" => {
                fixture
                    .state
                    .cancel_queued_prompt(&fixture.session_id, &tail_id)
                    .unwrap();
            }
            "settings" => {
                let mut inner = fixture.state.inner.lock().unwrap();
                let index = inner.find_session_index(&fixture.session_id).unwrap();
                inner.sessions[index].session.model = "another-model".to_owned();
                drop(inner);
                fixture
                    .state
                    .provider_capacity_retry_tick(chrono::Utc::now());
            }
            _ => {}
        }
        // Deliver the exact delayed ACK through its production settlement seam
        // synchronously, so assertions observe its dispatch decision.
        fixture.state.settle_prompt_delivery_write_ahead(
            &fixture.session_id,
            &head_id,
            &write_ahead,
            Ok(()),
        );
        if change == "control" {
            fixture.start_recovery();
        } else {
            fixture.assert_manual();
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
            assert_eq!(
                record.queued_prompts.front().unwrap().pending_prompt.id,
                head_id
            );
            assert_eq!(
                record.prompt_deliveries[&head_id].disposition,
                PromptDeliveryDisposition::Pending
            );
        }
        drop(fence);
        drop(writer);
    }
}

#[test]
fn automatic_resume_matches_manual_head_once_and_success_clears_budget() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    let queued = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
            .queued_prompts
            .front()
            .unwrap()
            .pending_prompt
            .text
            .clone()
    };
    fixture
        .state
        .provider_capacity_retry_tick(fixture.due() - chrono::Duration::milliseconds(1));
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    fixture.fire();
    let command = fixture.start_recovery();
    assert_eq!(command.prompt, queued);
    assert!(command.active_turn_generation > fixture.failed_generation);
    fixture.assert_prior_work();
    fixture.event(json!({ "method": "turn/completed", "params": {
        "threadId": "capacity-thread", "turn": { "id": format!("recovery-{}", command.active_turn_generation), "error": null }
    }}));
    let inner = fixture.state.inner.lock().unwrap();
    assert!(
        inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
            .provider_capacity_retry
            .is_none()
    );
}

#[test]
fn minute_schedule_and_eight_attempt_budget_never_allow_a_ninth() {
    for attempt in 0..8 {
        let delay = provider_capacity_delay("cadence", attempt).num_milliseconds();
        let base = PROVIDER_CAPACITY_DELAYS_SECONDS[attempt] as i64 * 1000;
        assert!((base * 80 / 100..=base * 120 / 100).contains(&delay));
        assert!(delay >= 60_000);
    }
    assert_eq!(
        PROVIDER_CAPACITY_DELAYS_SECONDS,
        [120, 300, 600, 600, 600, 600, 600, 600]
    );
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    for expected_attempt in 1..=8 {
        fixture.fire();
        fixture.start_recovery();
        fixture.capacity_failure();
        let inner = fixture.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
        assert_eq!(
            record.provider_capacity_retry.as_ref().unwrap().attempts,
            expected_attempt
        );
    }
    fixture
        .state
        .provider_capacity_retry_tick(chrono::Utc::now() + chrono::Duration::hours(3));
    let inner = fixture.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert_eq!(record.session.status, SessionStatus::Error);
    assert_eq!(
        record.session.preview,
        "Paused: provider at capacity, retries exhausted (8 attempts, last error serverOverloaded); Resume to retry"
    );
    assert!(
        record
            .provider_capacity_retry
            .as_ref()
            .unwrap()
            .due_at
            .is_none()
    );
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn empty_queue_only_unpauses_and_preserves_manual_error_preview() {
    let fixture = CapacityFixture::started_mailbox_turn();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].active_turn_mailbox_notification = None;
    }
    fixture.capacity_failure();
    fixture.fire();
    let inner = fixture.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
    assert!(!record.orchestrator_auto_dispatch_blocked);
    assert!(record.provider_capacity_retry.is_none());
    assert_eq!(record.session.status, SessionStatus::Error);
    assert_eq!(record.session.preview, "Selected model is at capacity.");
    assert!(!record.session.provider_capacity_waiting);
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn untyped_prose_and_quota_errors_stay_manual() {
    for code in [
        None,
        Some("usageLimitExceeded"),
        Some("rateLimitExceeded"),
        Some("flexUnavailable"),
    ] {
        let fixture = CapacityFixture::started_mailbox_turn();
        fixture.event(json!({"method": "error", "params": {
            "threadId": "capacity-thread", "turnId": "capacity-turn", "willRetry": false,
            "error": { "message": "Selected model is at capacity.", "codexErrorInfo": code }
        }}));
        fixture.assert_manual();
    }
}

#[test]
fn provider_owned_retry_and_stale_turn_or_generation_never_start_capacity_recovery() {
    for boundary in [
        "provider-retry",
        "stale-turn",
        "stale-generation",
        "stale-runtime",
    ] {
        let fixture = CapacityFixture::started_mailbox_turn();
        if boundary == "stale-generation" {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            inner.sessions[index].active_turn_generation += 1;
        }
        if boundary == "stale-runtime" {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            inner.sessions[index].runtime = SessionRuntime::None;
        }
        fixture.event(json!({ "method": "error", "params": {
            "threadId": "capacity-thread", "turnId": if boundary == "stale-turn" { "other-turn" } else { "capacity-turn" },
            "willRetry": boundary == "provider-retry",
            "error": { "message": "capacity", "codexErrorInfo": "serverOverloaded" }
        }}));
        let inner = fixture.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
        assert!(record.provider_capacity_retry.is_none());
        assert_eq!(record.session.status, SessionStatus::Active);
        assert!(matches!(
            fixture.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
}

#[test]
fn capacity_retry_after_reload_ignores_a_previous_boot_with_the_same_turn_number() {
    let fixture = CapacityFixture::mailbox_turn_with_history(true, true);
    assert_eq!(fixture.failed_generation, 1);
    fixture.capacity_failure();
    fixture.fire();
    let command = fixture.start_recovery();
    assert_eq!(command.active_turn_generation, 2);
    let inner = fixture.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
    let prior = record
        .prompt_deliveries
        .values()
        .find(|d| d.wait_resume.is_some())
        .unwrap();
    assert_eq!(prior.turn_generation, Some(1));
    assert_eq!(prior.disposition, PromptDeliveryDisposition::Ambiguous);
    assert!(
        record
            .session
            .prompt_deliveries
            .iter()
            .any(|v| v.disposition == PromptDeliveryDisposition::Ambiguous)
    );
}

#[test]
fn capacity_admission_and_retry_only_check_the_owned_generation() {
    use crate::prompt_queue::TEST_RECEIPT_WORK;
    use crate::tests::prompt_delivery::native_waits::seed_unknowns;

    let measure = |unknown: &[&str]| {
        let fixture = CapacityFixture::started_mailbox_turn();
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            seed_unknowns(
                &mut inner,
                index,
                &fixture.session_id,
                unknown,
                &Default::default(),
            );
            let record = &mut inner.sessions[index];
            let previous = fixture.failed_generation - 1;
            let ids: Vec<_> = record
                .prompt_deliveries
                .iter()
                .filter(|(_, receipt)| receipt.wait_resume.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            assert_eq!(ids.len(), unknown.len());
            for id in ids {
                record
                    .prompt_deliveries
                    .get_mut(&id)
                    .unwrap()
                    .turn_generation = Some(previous);
            }
            sync_pending_prompts(record);
            assert_eq!(
                record
                    .session
                    .prompt_deliveries
                    .has_current_ambiguous_turn(previous),
                !unknown.is_empty()
            );
        }
        TEST_RECEIPT_WORK.set(0);
        fixture.capacity_failure();
        let admission = TEST_RECEIPT_WORK.get();
        assert!(admission >= 2, "prepare and finish both checked ownership");
        let due = fixture.due();
        TEST_RECEIPT_WORK.set(0);
        fixture
            .state
            .provider_capacity_retry_tick(due - chrono::Duration::milliseconds(1));
        let tick = TEST_RECEIPT_WORK.get();
        assert!(tick > 0);
        assert_eq!(fixture.due(), due);
        assert!(matches!(
            fixture.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        (admission, tick)
    };
    assert_eq!(measure(&[]), measure(&["older-a", "older-b"]));
}

#[test]
fn unknown_delivery_and_remote_compaction_keep_manual_recovery() {
    for boundary in [
        "ambiguous-delivery",
        "not-started",
        "compaction-start",
        "compaction-end",
    ] {
        let fixture = CapacityFixture::mailbox_turn(boundary != "not-started");
        match boundary {
            "ambiguous-delivery" => {
                let mut inner = fixture.state.inner.lock().unwrap();
                let index = inner.find_session_index(&fixture.session_id).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                record.prompt_deliveries.insert_mut("unknown-delivery".into(), PromptDelivery {
                    wait_resume: None,
                    remote_prompt: None,
                    federation_operation: None, federation_handoff_started: false,
                    disposition: PromptDeliveryDisposition::Ambiguous, attempt: 1,
                    write_ahead: "unresolved-runtime-write".into(), sequence: 1,
                    message_id: None, turn_generation: Some(record.active_turn_generation),
                    attempt_key: None, reason: Some("runtime delivery outcome is unknown".into()),
                    entry: None, write_ahead_acknowledged: true, resume: None,
                    runtime_write: PromptRuntimeWrite::Untracked,
                });
                sync_prompt_delivery_view(record);
            }
            "not-started" => {}
            _ => fixture.event(json!({ "method": if boundary == "compaction-start" { "item/started" } else { "item/completed" }, "params": {
                "threadId": "capacity-thread", "turnId": "capacity-turn", "item": { "id": "compact", "type": "contextCompaction" }
            }})),
        }
        fixture.capacity_failure();
        fixture.assert_manual();
    }
}

#[test]
fn manual_resume_stop_cancel_and_changed_owner_fence_schedule() {
    for boundary in ["resume", "stop", "cancel", "pause", "runtime", "settings"] {
        let fixture = CapacityFixture::started_mailbox_turn();
        fixture.capacity_failure();
        let due = fixture.due();
        match boundary {
            "resume" => {
                fixture
                    .state
                    .resume_session_queue(&fixture.session_id)
                    .unwrap();
                fixture.start_recovery();
            }
            "stop" => {
                fixture
                    .state
                    .begin_requested_stop_session(
                        &fixture.session_id,
                        &StopSessionOptions::default(),
                    )
                    .unwrap();
            }
            "cancel" => {
                let prompt_id = {
                    let inner = fixture.state.inner.lock().unwrap();
                    inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
                        .queued_prompts
                        .front()
                        .unwrap()
                        .pending_prompt
                        .id
                        .clone()
                };
                fixture
                    .state
                    .cancel_queued_prompt(&fixture.session_id, &prompt_id)
                    .unwrap();
            }
            _ => {
                let mut inner = fixture.state.inner.lock().unwrap();
                let index = inner.find_session_index(&fixture.session_id).unwrap();
                match boundary {
                    "pause" => inner.sessions[index].set_auto_dispatch_blocked(true),
                    "runtime" => inner.sessions[index].runtime = SessionRuntime::None,
                    _ => inner.sessions[index].session.model = "changed-model".to_owned(),
                }
            }
        }
        fixture.state.provider_capacity_retry_tick(due);
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
                .provider_capacity_retry
                .is_none()
        );
        assert!(matches!(
            fixture.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
}

#[test]
fn capacity_mailbox_disposition_shared_cap_and_pending_ack_hold() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    let previous_retry = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
            .provider_capacity_retry
            .clone()
            .unwrap()
    };
    assert_eq!(
        fixture
            .state
            .mailbox_queued_wake_disposition(&fixture.session_id),
        "waitingForProviderCapacity"
    );
    let receipt = fixture
        .state
        .append_mailbox_message_and_notify(
            &fixture.sender_id,
            SendMailboxMessageRequest {
                target_session_id: fixture.session_id.clone(),
                message: "New wake during capacity wait".to_owned(),
                idempotency_key: "during-capacity-wait".to_owned(),
                topic: None,
                state_stamp: None,
                class: Some("routine".to_owned()),
            },
        )
        .unwrap();
    assert_eq!(
        receipt.notification_disposition,
        "waitingForProviderCapacity"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let retry = inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
            .provider_capacity_retry
            .as_ref()
            .unwrap();
        assert_eq!(retry.nonce, previous_retry.nonce);
        assert_eq!(retry.due_at, previous_retry.due_at);
        assert_eq!(retry.attempts, 0);
        assert!(matches!(
            fixture.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
    let slots = (0..4)
        .map(|_| fixture.state.runtime_retry_slots.try_acquire().unwrap())
        .collect::<Vec<_>>();
    assert!(
        fixture.state.runtime_retry_slots.try_acquire().is_none(),
        "the shared runtime retry cap is four"
    );
    let due = fixture.due();
    fixture.state.provider_capacity_retry_tick(due);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()]
                .provider_capacity_retry
                .as_ref()
                .unwrap()
                .attempts,
            0
        );
    }
    drop(slots);
    fixture.fire();
    fixture.start_recovery();

    let mut pending = CapacityFixture::started_mailbox_turn();
    let (persist_tx, _persist_rx) = mpsc::channel();
    pending.state.persist_tx = persist_tx;
    pending.capacity_failure();
    pending.fire();
    let inner = pending.state.inner.lock().unwrap();
    assert_eq!(
        inner.sessions[inner.find_session_index(&pending.session_id).unwrap()]
            .provider_capacity_retry
            .as_ref()
            .unwrap()
            .attempts,
        0
    );
    assert!(matches!(
        pending.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn stopped_capacity_owner_cannot_dispatch_after_off_lock_resume() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    fixture.state.provider_capacity_retry_tick(fixture.due());
    let (nonce, owner) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        let record = &mut inner.sessions[index];
        let retry = record.provider_capacity_retry.as_mut().unwrap();
        retry.dispatched = true;
        let nonce = retry.nonce.clone();
        record.session.status = SessionStatus::Error;
        record.session.preview = retry.original_preview.clone();
        let mut owner = QueuedTurnOwner::capture(record).unwrap();
        owner.capacity_nonce = Some(nonce.clone());
        (nonce, owner)
    };
    fixture
        .state
        .begin_requested_stop_session(&fixture.session_id, &StopSessionOptions::default())
        .unwrap();
    assert!(matches!(
        fixture
            .state
            .resume_local_session_queue_inner(&fixture.session_id, Some(owner), Some(&nonce))
            .unwrap(),
        Some(TurnDispatchDeliveryOutcome::Superseded)
    ));
    let inner = fixture.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(record.provider_capacity_retry.is_none());
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn terminal_turn_error_schedules_and_restart_leaves_manual_hold() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.event(json!({ "method": "turn/completed", "params": {
        "threadId": "capacity-thread", "turn": { "id": "capacity-turn",
            "error": { "message": "capacity", "codexErrorInfo": "serverOverloaded" }
        }
    }}));
    let persisted = {
        let inner = fixture.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
        assert!(record.provider_capacity_retry.is_some());
        PersistedSessionRecord::from_record(record)
    };
    let restored = persisted.into_record().unwrap();
    assert!(restored.provider_capacity_retry.is_none());
    assert!(restored.orchestrator_auto_dispatch_blocked);
    assert_eq!(restored.session.status, SessionStatus::Error);
    assert!(
        !restored
            .session
            .preview
            .starts_with("Waiting: provider at capacity,")
    );
}

#[test]
fn peer_wake_preserves_capacity_schedule_and_manual_prompt_cancels_it() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.capacity_failure();
    let due = fixture.due();
    let peer = SendMessageRequest {
        text: "Peer wake during capacity wait".to_owned(),
        expanded_text: None,
        attachments: Vec::new(),
        source_session_id: Some(fixture.sender_id.clone()),
        source_mailbox: None,
    };
    assert!(matches!(
        fixture
            .state
            .dispatch_turn(&fixture.session_id, peer)
            .unwrap(),
        DispatchTurnResult::Queued
    ));
    assert_eq!(fixture.due(), due);
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    fixture
        .state
        .dispatch_turn(
            &fixture.session_id,
            SendMessageRequest {
                text: "Manual replacement".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .unwrap();
    let inner = fixture.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&fixture.session_id).unwrap()];
    assert!(record.provider_capacity_retry.is_none());
    assert!(!record.session.provider_capacity_waiting);
}

#[test]
fn peer_without_capacity_hold_keeps_existing_manual_priority() {
    let fixture = CapacityFixture::started_mailbox_turn();
    fixture.event(json!({ "method": "error", "params": {
        "threadId": "capacity-thread", "turnId": "capacity-turn", "willRetry": false,
        "error": { "message": "ordinary failure" }
    }}));
    fixture.assert_manual();
    let result = fixture
        .state
        .dispatch_turn(
            &fixture.session_id,
            SendMessageRequest {
                text: "Existing peer priority".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: Some(fixture.sender_id.clone()),
                source_mailbox: None,
            },
        )
        .unwrap();
    let dispatch = match result {
        DispatchTurnResult::Dispatched(dispatch)
        | DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        _ => panic!("peer without capacity hold should retain today's immediate priority"),
    };
    deliver_turn_dispatch(&fixture.state, dispatch).expect("peer dispatch accepted");
    let command = match recv_within_guard(&fixture.input_rx, "ordinary peer priority") {
        Ok(CodexRuntimeCommand::Prompt { command, .. }) => command,
        _ => panic!("expected the ordinary peer prompt"),
    };
    assert!(command.prompt.contains("Existing peer priority"));
    assert!(command.active_turn_generation > fixture.failed_generation);
    assert!(matches!(
        fixture.input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}
