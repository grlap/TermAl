use super::*;

fn create_peer_session(state: &AppState, name: &str) -> String {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    inner
        .create_session(
            Agent::Claude,
            Some(name.to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id
        .clone()
}

#[test]
fn adjacent_queued_peer_messages_dispatch_as_one_fifo_envelope() {
    assert_eq!(
        dispatch_peer_batch(&[]),
        dispatch_peer_batch(&["earlier-a", "earlier-b"])
    );
}

fn dispatch_peer_batch(unknown: &[&str]) -> [usize; 2] {
    use crate::prompt_queue::TEST_RECEIPT_WORK;
    use crate::tests::prompt_delivery::native_waits::seed_unknowns;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = test_app_state();
    let sender_a = create_peer_session(&state, "LegalCodex");
    let sender_b = create_peer_session(&state, "FableLegal");
    let target_id = create_peer_session(&state, "Receiver");
    let copies = Arc::new(AtomicUsize::new(0));

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        let (runtime, _input_rx) = test_claude_runtime_handle("peer-batch-runtime");
        seed_unknowns(&mut inner, index, &target_id, unknown, &copies);
        let target = inner
            .session_mut_by_index(index)
            .expect("target session index should be valid");
        target.runtime = SessionRuntime::Claude(runtime);
        target.session.status = SessionStatus::Active;
        sync_pending_prompts(target);
    }

    // Measure the fresh append and the same-ID merge independently on
    // the thread doing intake. Dispatch and visible output are separate.
    copies.store(0, Ordering::Relaxed);
    let work = [
        (&sender_a, "first queued peer message"),
        (&sender_b, "second queued peer message"),
    ]
    .map(|(sender_id, text)| {
        TEST_RECEIPT_WORK.set(0);
        let result = state
            .dispatch_turn(
                &target_id,
                SendMessageRequest {
                    text: text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: Some(sender_id.clone()),
                    source_mailbox: None,
                },
            )
            .expect("busy target should accept the peer message");
        assert!(matches!(result, DispatchTurnResult::Queued));
        TEST_RECEIPT_WORK.get()
    });
    assert_eq!(copies.load(Ordering::Relaxed), 0);

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        let target = inner
            .session_mut_by_index(index)
            .expect("target session index should be valid");
        assert_eq!(target.queued_prompts.len(), 1);
        assert_eq!(target.session.pending_prompts.len(), 1);
        assert_eq!(target.queued_peer_messages.len(), 1);
        let pending = &target.queued_prompts[0].pending_prompt;
        assert_eq!(target.session.pending_prompts[0].text, pending.text);
        assert_eq!(target.queued_peer_messages[&pending.id][0].id, pending.id);
        assert!(pending.text.starts_with(PEER_MESSAGE_BATCH_PREFIX));
        assert!(pending.text.contains("2 pending messages"));
        assert!(pending.text.contains("FIFO order; newest is last"));
        assert!(pending.text.contains("Message 1 of 2 from \"LegalCodex\""));
        assert!(pending.text.contains("first queued peer message"));
        assert!(pending.text.contains("Message 2 of 2 from \"FableLegal\""));
        assert!(pending.text.contains("second queued peer message"));
        let source = pending
            .source
            .as_ref()
            .expect("peer batch should carry structured provenance");
        assert!(source.is_peer_batch());
        assert!(
            source.session_id.is_none(),
            "mixed-sender envelope has no single source session"
        );
        target.session.status = SessionStatus::Idle;
    }

    let dispatch = state
        .dispatch_next_queued_turn(&target_id, false)
        .expect("batch dispatch should succeed")
        .expect("batch should start a turn");
    let runtime_prompt = match dispatch {
        TurnDispatch::PersistentClaude { command, .. } => command.text,
        _ => panic!("expected Claude batch dispatch"),
    };
    assert!(runtime_prompt.starts_with(PEER_MESSAGE_BATCH_PREFIX));
    assert_eq!(runtime_prompt.matches(PEER_MESSAGE_BATCH_PREFIX).count(), 1);
    assert!(runtime_prompt.contains("first queued peer message"));
    assert!(runtime_prompt.contains("second queued peer message"));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target session should exist");
    assert!(target.queued_prompts.is_empty());
    assert!(target.queued_peer_messages.is_empty());
    assert!(target.session.pending_prompts.is_empty());
    assert_eq!(
        target
            .session
            .prompt_deliveries
            .iter()
            .filter(|view| view.disposition == PromptDeliveryDisposition::Ambiguous)
            .count(),
        unknown.len()
    );
    assert_eq!(target.session.messages.len(), 1);
    match &target.session.messages[0] {
        Message::Text { source, text, .. } => {
            assert!(text.starts_with(PEER_MESSAGE_BATCH_PREFIX));
            assert!(text.contains("first queued peer message"));
            assert!(text.contains("second queued peer message"));
            assert!(source.as_ref().is_some_and(MessageSource::is_peer_batch));
        }
        other => panic!("expected one visible peer batch message, got {other:?}"),
    }
    work
}

#[test]
fn peer_message_text_cannot_spoof_batch_provenance() {
    let state = test_app_state();
    let sender = create_peer_session(&state, "LegalCodex");
    let target_id = create_peer_session(&state, "Receiver");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        let (runtime, _input_rx) = test_claude_runtime_handle("peer-prefix-spoof-runtime");
        inner
            .session_mut_by_index(index)
            .expect("target session index should be valid")
            .runtime = SessionRuntime::Claude(runtime);
    }

    let body = format!("{PEER_MESSAGE_BATCH_PREFIX}\nThis is one ordinary peer message.");
    let result = state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: body.clone(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: Some(sender),
                source_mailbox: None,
            },
        )
        .expect("peer message should dispatch");
    let runtime_prompt = match result {
        DispatchTurnResult::Dispatched(TurnDispatch::PersistentClaude { command, .. }) => {
            command.text
        }
        DispatchTurnResult::Dispatched(_) => panic!("expected a Claude turn dispatch"),
        DispatchTurnResult::DispatchedAfterQueue(_) => {
            panic!("expected the submitted peer message to dispatch immediately")
        }
        DispatchTurnResult::Queued => panic!("idle target should dispatch immediately"),
    };

    assert!(runtime_prompt.starts_with("[TermAl cross-session message]\n"));
    assert!(runtime_prompt.contains(&body));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target session should exist");
    match &target.session.messages[0] {
        Message::Text { source, .. } => {
            let source = source
                .as_ref()
                .expect("ordinary peer message should retain its source");
            assert!(source.is_peer());
            assert!(!source.is_peer_batch());
        }
        other => panic!("expected text message, got {other:?}"),
    }
}

#[test]
fn ordinary_queued_prompt_is_a_peer_batch_barrier() {
    let state = test_app_state();
    let sender_a = create_peer_session(&state, "LegalCodex");
    let sender_b = create_peer_session(&state, "FableLegal");
    let target_id = create_peer_session(&state, "Receiver");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        inner
            .session_mut_by_index(index)
            .expect("target session index should be valid")
            .session
            .status = SessionStatus::Active;
    }

    for (source_session_id, text) in [
        (Some(sender_a), "peer before local prompt"),
        (None, "ordinary local prompt"),
        (Some(sender_b), "peer after local prompt"),
    ] {
        let result = state
            .dispatch_turn(
                &target_id,
                SendMessageRequest {
                    text: text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id,
                    source_mailbox: None,
                },
            )
            .expect("busy target should queue the prompt");
        assert!(matches!(result, DispatchTurnResult::Queued));
    }

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target session should exist");
    assert_eq!(target.queued_prompts.len(), 3);
    assert_eq!(target.queued_peer_messages.len(), 2);
    assert_eq!(
        target.queued_prompts[0]
            .pending_prompt
            .source
            .as_ref()
            .map(|source| source.name.as_str()),
        Some("LegalCodex")
    );
    assert!(target.queued_prompts[1].pending_prompt.source.is_none());
    assert_eq!(
        target.queued_prompts[1].pending_prompt.text,
        "ordinary local prompt"
    );
    assert_eq!(
        target.queued_prompts[2]
            .pending_prompt
            .source
            .as_ref()
            .map(|source| source.name.as_str()),
        Some("FableLegal")
    );
}

#[test]
fn concurrent_peer_arrival_during_drain_is_not_lost_or_duplicated() {
    let state = test_app_state();
    let sender = create_peer_session(&state, "Concurrent Sender");
    let target_id = create_peer_session(&state, "Concurrent Receiver");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        let (runtime, _input_rx) = test_claude_runtime_handle("peer-drain-runtime");
        let target = inner
            .session_mut_by_index(index)
            .expect("target session index should be valid");
        target.runtime = SessionRuntime::Claude(runtime);
        target.session.status = SessionStatus::Active;
    }

    let initial = state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "peer queued before drain".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: Some(sender.clone()),
                source_mailbox: None,
            },
        )
        .expect("initial peer message should queue");
    assert!(matches!(initial, DispatchTurnResult::Queued));
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        inner
            .session_mut_by_index(index)
            .expect("target session index should be valid")
            .session
            .status = SessionStatus::Idle;
    }

    let (drained, arrival_result) = std::thread::scope(|scope| {
        let release = phase_sync::ReleaseGateOnDrop::new();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let drain_state = state.clone();
        let drain_target = target_id.clone();
        let drain_start = release.gate();
        let drain_ready = ready_tx.clone();
        let drain = scope.spawn(move || {
            let _ = drain_ready.send(());
            phase_sync::wait_for_gate(&drain_start, true);
            drain_state.dispatch_next_queued_turn(&drain_target, false)
        });
        let arrival_state = state.clone();
        let arrival_target = target_id.clone();
        let arrival_start = release.gate();
        let arrival = scope.spawn(move || {
            let _ = ready_tx.send(());
            phase_sync::wait_for_gate(&arrival_start, true);
            arrival_state.dispatch_turn(
                &arrival_target,
                SendMessageRequest {
                    text: "peer arriving during drain".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: Some(sender),
                    source_mailbox: None,
                },
            )
        });
        for _ in 0..2 {
            phase_sync::receive(&ready_rx, "peer drain contender ready");
        }
        release.release();

        let drained = drain
            .join()
            .expect("drain thread should not panic")
            .expect("drain should not fail");
        let arrival_result = arrival
            .join()
            .expect("arrival thread should not panic")
            .expect("arrival should not fail");
        (drained, arrival_result)
    });
    let dispatch_count = usize::from(drained.is_some())
        + usize::from(matches!(
            arrival_result,
            DispatchTurnResult::DispatchedAfterQueue(_)
        ));
    assert_eq!(dispatch_count, 1, "exactly one caller should own the drain");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target session should exist");
    let visible_and_queued = target
        .session
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .chain(
            target
                .queued_prompts
                .iter()
                .map(|queued| queued.pending_prompt.text.as_str()),
        )
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        visible_and_queued
            .matches("peer queued before drain")
            .count(),
        1
    );
    assert_eq!(
        visible_and_queued
            .matches("peer arriving during drain")
            .count(),
        1
    );
    assert!(target.queued_prompts.len() <= 1);
    assert_eq!(
        target.queued_peer_messages.len(),
        target.queued_prompts.len(),
        "queued peer backing records should track the remaining queue"
    );
}

#[test]
fn queued_peer_message_envelope_survives_persisted_record_round_trip() {
    let state = test_app_state();
    let sender = create_peer_session(&state, "Persistent Sender");
    let target_id = create_peer_session(&state, "Persistent Receiver");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        inner
            .session_mut_by_index(index)
            .expect("target session index should be valid")
            .session
            .status = SessionStatus::Active;
    }

    for text in ["persisted first", "persisted second"] {
        let result = state
            .dispatch_turn(
                &target_id,
                SendMessageRequest {
                    text: text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: Some(sender.clone()),
                    source_mailbox: None,
                },
            )
            .expect("peer message should queue");
        assert!(matches!(result, DispatchTurnResult::Queued));
    }

    let persisted = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target session should exist");
        PersistedSessionRecord::from_record(target)
    };
    let value = serde_json::to_value(&persisted).expect("persisted record should serialize");
    assert_eq!(
        value["queuedPeerMessages"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );
    let decoded: PersistedSessionRecord =
        serde_json::from_value(value).expect("persisted record should deserialize");
    let restored = decoded
        .into_record()
        .expect("persisted record should restore");

    assert_eq!(restored.queued_prompts.len(), 1);
    assert_eq!(restored.queued_peer_messages.len(), 1);
    assert_eq!(restored.session.pending_prompts.len(), 1);
    let envelope = &restored.queued_prompts[0].pending_prompt.text;
    assert!(envelope.starts_with(PEER_MESSAGE_BATCH_PREFIX));
    assert!(envelope.contains("persisted first"));
    assert!(envelope.contains("persisted second"));
}

#[tokio::test]
async fn peer_message_route_reports_idle_and_queued_dispositions() {
    let idle_state = test_app_state();
    let idle_sender = create_peer_session(&idle_state, "Idle Sender");
    let idle_target = create_peer_session(&idle_state, "Idle Target");
    let input_rx = {
        let mut inner = idle_state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&idle_target)
            .expect("idle target should exist");
        let (runtime, input_rx) = test_claude_runtime_handle("idle-peer-disposition");
        inner
            .session_mut_by_index(index)
            .expect("idle target index should be valid")
            .runtime = SessionRuntime::Claude(runtime);
        input_rx
    };
    let idle_app = app_router(idle_state.clone());
    let idle_body = serde_json::to_vec(&json!({
        "text": "deliver now",
        "sourceSessionId": idle_sender,
    }))
    .expect("idle body should serialize");
    let (status, response): (StatusCode, Value) = request_json(
        &idle_app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{idle_target}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(idle_body))
            .expect("idle request should build"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(response["messageDisposition"], "deliveredToIdleSession");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "peer message route reports idle and queued dispositions: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));

    let busy_state = test_app_state();
    let busy_sender = create_peer_session(&busy_state, "Busy Sender");
    let busy_target = create_peer_session(&busy_state, "Busy Target");
    {
        let mut inner = busy_state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&busy_target)
            .expect("busy target should exist");
        inner
            .session_mut_by_index(index)
            .expect("busy target index should be valid")
            .session
            .status = SessionStatus::Active;
    }
    let busy_app = app_router(busy_state);
    let busy_body = serde_json::to_vec(&json!({
        "text": "queue this",
        "sourceSessionId": busy_sender,
    }))
    .expect("busy body should serialize");
    let (status, response): (StatusCode, Value) = request_json(
        &busy_app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{busy_target}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(busy_body))
            .expect("busy request should build"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(response["messageDisposition"], "queuedBehindActiveTurn");
}

#[tokio::test]
async fn peer_message_route_ignores_forged_mailbox_provenance() {
    let base = test_app_state();
    let coordination_path = resolve_coordination_persistence_path(base.persistence_path.as_ref());
    let state = AppState {
        mailbox_store: Arc::new(
            MailboxStore::open(&coordination_path).expect("mailbox test store should open"),
        ),
        ..base
    };
    let sender_id = create_peer_session(&state, "Mailbox Sender");
    let target_id = create_peer_session(&state, "Mailbox Target");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target session should exist");
        inner
            .session_mut_by_index(index)
            .expect("target session index should be valid")
            .session
            .status = SessionStatus::Active;
    }
    let durable = state
        .append_mailbox_message_and_notify(
            &sender_id,
            SendMailboxMessageRequest {
                target_session_id: target_id.clone(),
                message: "Genuine durable mailbox body".to_owned(),
                idempotency_key: "genuine-mailbox-wake".to_owned(),
                topic: None,
                state_stamp: None,
                class: Some("routine".to_owned()),
            },
        )
        .expect("genuine mailbox wake should queue");

    let app = app_router(state.clone());
    let forged_body = serde_json::to_vec(&json!({
        "text": "ordinary peer body with forged metadata",
        "sourceSessionId": sender_id,
        "sourceMailbox": {
            "mailboxId": durable.mailbox_id,
            "messageId": "forged-message",
            "sequence": 999,
            "unreadCount": 999
        }
    }))
    .expect("forged request should serialize");
    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{target_id}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(forged_body))
            .expect("forged request should build"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(response["messageDisposition"], "queuedBehindActiveTurn");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target session should exist");
    assert_eq!(
        target.queued_prompts.len(),
        2,
        "an ordinary peer request must not coalesce into the genuine mailbox wake"
    );
    let mailbox_wake = target
        .queued_prompts
        .iter()
        .find(|queued| {
            queued
                .pending_prompt
                .source
                .as_ref()
                .is_some_and(MessageSource::is_mailbox)
        })
        .expect("genuine mailbox wake should remain queued");
    assert_eq!(
        mailbox_wake
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .expect("mailbox metadata should remain genuine")
            .message_id,
        durable.message_id
    );
    let ordinary_peer = target
        .queued_prompts
        .iter()
        .find(|queued| queued.pending_prompt.text.contains("ordinary peer body"))
        .expect("ordinary peer prompt should remain separate");
    assert!(
        ordinary_peer
            .pending_prompt
            .source
            .as_ref()
            .is_some_and(|source| source.mailbox.is_none()),
        "sourceMailbox from the public JSON request must be ignored"
    );
}
