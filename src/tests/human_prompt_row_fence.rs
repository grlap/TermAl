//! Human sends acknowledge a committed own-row cut, independent of later
//! queue edits. Reuses the real SQLite fence writer and runtime fixtures.
use super::*;

fn row_target(inner: &StateInner, id: &str) -> PersistFenceTarget {
    let record = &inner.sessions[inner.find_session_index(id).unwrap()];
    PersistFenceTarget::HumanPromptRow {
        session_id: id.to_owned(),
        minimum: PersistSessionWriteStamp::capture(record),
    }
}

fn accept_human_fence(fixture: &mut FenceFixture) -> PersistFenceWaiter {
    accept_fence_for(fixture, |target| {
        matches!(target, PersistFenceTarget::HumanPromptRow { .. })
    })
}

fn accept_fence_for(
    fixture: &mut FenceFixture,
    matches_target: impl Fn(&PersistFenceTarget) -> bool,
) -> PersistFenceWaiter {
    loop {
        let request = phase_sync::receive(&fixture.rx, "Expected fence arrives off StateInner");
        let waiter = match &request {
            PersistRequest::Fence(fence) if matches_target(&fence.target) => {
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

fn human_request(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        text: text.into(),
        expanded_text: None,
        attachments: Vec::new(),
        source_session_id: None,
        source_mailbox: None,
    }
}

fn inspect_state_before_ack(
    state: &AppState,
    pending: &[&PersistFenceWaiter],
    phase: &str,
    inspect: impl FnOnce(&mut StateInner) + Send + 'static,
) {
    let state = state.clone();
    let pending = pending
        .iter()
        .map(|waiter| waiter.completion.clone())
        .collect::<Vec<_>>();
    let (acquired_tx, acquired_rx) = mpsc::channel();
    let helper = std::thread::spawn(move || {
        // Another sender may briefly hold the lock after its intake ACK.
        // Acquire it while the selected fence remains unresolved instead of
        // requiring every concurrent sender to be quiescent at one instant.
        let mut inner = state.inner.lock().unwrap();
        for completion in pending {
            assert_eq!(
                completion.poll_at(std::time::Instant::now()),
                None,
                "StateInner must be available before the fence resolves"
            );
        }
        inspect(&mut inner);
        acquired_tx.send(()).unwrap();
    });
    phase_sync::receive(&acquired_rx, phase);
    helper.join().unwrap();
}

#[test]
fn concurrent_human_sends_ack_latest_rows_and_deliver_each_prompt_once() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    let project = create_test_project(&state, fixture.root.path(), "Human row cuts");
    let session = create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    {
        let mut inner = state.inner.lock().unwrap();
        assert!(
            human_prompt_persistence_fence(&inner, &session)
                .unwrap()
                .is_none(),
            "plain sessions retain master's fence-free path"
        );
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        assert!(
            human_prompt_persistence_fence(&inner, &session)
                .unwrap()
                .is_some(),
            "scope depends on the Engram project, not enabled observations or a grant"
        );
    }
    let (runtime, input, _process) = test_shared_codex_runtime("concurrent-human-row-cuts");
    install_single_wire_codex_fixture(&state, Some(runtime));
    state.persist_tx = fixture.tx.clone();
    let start = |text: &'static str| {
        let state = state.clone();
        let session = session.clone();
        std::thread::spawn(move || state.dispatch_human_turn(&session, human_request(text)))
    };
    let first = start("first concurrent Human");
    let intake_first = accept_human_fence(&mut fixture);
    let second = start("second concurrent Human");
    let intake_second = accept_human_fence(&mut fixture);
    let inspected_session = session.clone();
    inspect_state_before_ack(
        &state,
        &[&intake_first, &intake_second],
        "both intake waits release StateInner before acknowledgement",
        move |inner| {
            let record = &inner.sessions[inner.find_session_index(&inspected_session).unwrap()];
            assert_eq!(record.queued_prompts.len(), 2);
            assert_ne!(record.session.status, SessionStatus::Error);
        },
    );
    assert_eq!(poll(&intake_first), None);
    assert_eq!(poll(&intake_second), None);
    // The writer never saves the first sender's old queue image. It commits
    // only the newer combined row, proving both captured cuts at once.
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&intake_first), Some(Ok(())));
    assert_eq!(poll(&intake_second), Some(Ok(())));
    let promotion_first = accept_human_fence(&mut fixture);
    let inspected_session = session.clone();
    let inspected_state = state.clone();
    inspect_state_before_ack(
        &state,
        &[&promotion_first],
        "promotion releases StateInner before acknowledgement",
        move |inner| {
            let record = inner.session_mut(&inspected_session).unwrap();
            let pending = PendingPrompt {
                id: "later-mailbox".into(),
                timestamp: stamp_now(),
                text: "unrelated mailbox work".into(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
                engram_interrupted: false,
                is_engram_retained: false,
            };
            queue_prompt_on_record_with_source(
                record,
                pending,
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            inspected_state
                .commit_session_locked(inner, &inspected_session)
                .unwrap();
        },
    );
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(
        poll(&promotion_first),
        Some(Ok(())),
        "the newer mailbox row ACKs promotion"
    );
    let mut dispatched = 0;
    for result in [first.join().unwrap(), second.join().unwrap()] {
        match result.unwrap() {
            DispatchTurnResult::Dispatched(dispatch)
            | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                deliver_turn_dispatch(&state, dispatch)
                    .into_public_result()
                    .unwrap();
                dispatched += 1;
            }
            DispatchTurnResult::Queued => {}
        }
    }
    assert_eq!(
        dispatched, 1,
        "only the FIFO head owns the first runtime turn"
    );
    assert!(
        matches!(phase_sync::receive(&input, "first Human provider delivery"),
        CodexRuntimeCommand::Prompt { command, .. } if command.prompt.contains("first concurrent Human"))
    );
    assert!(input.try_recv().is_err());
    let token = {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Active);
        record.runtime.runtime_token().unwrap()
    };
    let completion_state = state.clone();
    let completion_session = session.clone();
    let completed = std::thread::spawn(move || {
        completion_state.finish_turn_ok_if_runtime_matches(&completion_session, &token)
    });
    let promotion_second = accept_human_fence(&mut fixture);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&promotion_second), Some(Ok(())));
    completed.join().unwrap().unwrap();
    assert!(
        matches!(phase_sync::receive(&input, "second Human provider delivery"),
        CodexRuntimeCommand::Prompt { command, .. } if command.prompt.contains("second concurrent Human"))
    );
    assert!(
        input.try_recv().is_err(),
        "each Human reaches the provider once"
    );
    let inner = state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
    assert_eq!(record.session.status, SessionStatus::Active);
    assert!(!record.orchestrator_auto_dispatch_blocked);
    assert_eq!(record.queued_prompts.len(), 1);
    assert_eq!(record.queued_prompts[0].pending_prompt.id, "later-mailbox");
}

#[test]
fn human_prompt_promotion_deadline_recovers_once_after_the_writer_catches_up() {
    let baseline = measure_human_deadline(&[]);
    let with_unknown = measure_human_deadline(&["prior-wait", "concurrent-wait"]);
    assert_eq!(
        baseline, with_unknown,
        "receipt work restoring the Human prompt"
    );
}

fn measure_human_deadline(unknown: &[&str]) -> usize {
    use crate::prompt_queue::{PromptDeliveryDisposition, TEST_RECEIPT_WORK};
    use crate::tests::prompt_delivery::native_waits::seed_unknowns;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    state.select_test_scripted_engram_budget_clock();
    let clock = state.engram_budget_clock();
    let project = create_test_project(&state, fixture.root.path(), "Human promotion deadline");
    let session = create_test_project_session(&state, Agent::Codex, &project, fixture.root.path());
    let (runtime, input, _process) = test_shared_codex_runtime("human-promotion-deadline");
    install_single_wire_codex_fixture(&state, Some(runtime));
    state.persist_tx = fixture.tx.clone();
    let copies = Arc::new(AtomicUsize::new(0));
    let (prior, concurrent) = unknown.split_at(unknown.len().min(1));
    let original_id = {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        seed_unknowns(&mut inner, index, &session, prior, &copies);
        sync_pending_prompts(&mut inner.sessions[index]);
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let id = inner.next_message_id();
        let record = inner.session_mut(&session).unwrap();
        record.engram.context_nudge_pending = false;
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: id.clone(),
                timestamp: stamp_now(),
                text: "Original queued Human".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        state.commit_session_locked(&mut inner, &session).unwrap();
        id
    };
    let drain = {
        let state = state.clone();
        let session = session.clone();
        std::thread::spawn(move || {
            TEST_RECEIPT_WORK.with(|n| n.set(0));
            let result = state.dispatch_next_queued_turn_with_prompt(&session, false);
            (result, TEST_RECEIPT_WORK.with(|n| n.get()))
        })
    };
    let original = accept_human_fence(&mut fixture);
    let stalled_write = fixture.collect();
    assert!(input.try_recv().is_err());
    // Another wait may have become uncertain since the promotion snapshot.
    // Keep that receipt and the old SSE revision across the actual rollback.
    let cut = {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        if !concurrent.is_empty() {
            seed_unknowns(&mut inner, index, &session, concurrent, &copies);
            sync_pending_prompts(&mut inner.sessions[index]);
            state.commit_session_locked(&mut inner, &session).unwrap();
        }
        state.immutable_state_snapshot_locked(&inner)
    };
    copies.store(0, Ordering::Relaxed);
    clock.advance(std::time::Duration::from_secs(20));
    let (result, work) = drain.join().unwrap();
    assert!(result.unwrap().is_none());
    assert_eq!(poll(&original), Some(Err(PersistFenceError::Deadline)));
    let recovery = accept_human_fence(&mut fixture);
    {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
        assert!(record.orchestrator_auto_dispatch_blocked);
        let head = &record.queued_prompts[ordinary_queue_position(record).unwrap()];
        assert_eq!(head.pending_prompt.id, original_id);
        assert!(head.promoted_message_index.is_none());
        assert!(
            !record
                .session
                .messages
                .iter()
                .any(|message| message.id() == original_id)
        );
    }
    assert!(input.try_recv().is_err());

    assert_eq!(copies.load(Ordering::Relaxed), 0);
    let before = cut.materialize();
    let detail = state.get_session(&session).unwrap();
    assert!(detail.revision > before.revision);
    let restored = &detail.session;
    assert!(restored.queue_paused);
    assert_eq!(restored.status, SessionStatus::Error);
    assert!(!restored.source_tracking_recovery);
    assert_eq!(restored.pending_prompts.len(), 1);
    assert_eq!(restored.pending_prompts[0].id, original_id);
    let deliveries = &restored.prompt_deliveries;
    assert!(
        !deliveries.iter().any(|d| d.prompt_id == original_id),
        "the only runnable Human must not be presented as uncertain"
    );
    assert_eq!(deliveries.iter().count(), unknown.len());
    for delivery in deliveries.iter() {
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::Ambiguous);
    }

    // Model the writer coming back after an outage longer than two
    // interactive deadlines. The real SQLite commit wakes recovery.
    clock.advance(std::time::Duration::from_secs(38));
    fixture.write(&stalled_write).unwrap();
    assert_eq!(
        poll(&recovery),
        None,
        "the old promotion cannot wake recovery"
    );
    let restored = collect_persist_delta_from_shared_state(&fixture.inner, stalled_write.watermark);
    fixture.write(&restored).unwrap();
    let stored_messages: u32 = fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND message_id = ?2",
            [&session, &original_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_messages, 0, "the old committed promotion was undone");
    assert_eq!(poll(&original), Some(Err(PersistFenceError::Deadline)));
    assert_eq!(poll(&recovery), Some(Ok(())));
    let promotion = accept_human_fence(&mut fixture);
    assert!(input.try_recv().is_err());
    let promoted = fixture.collect();
    fixture.write(&promoted).unwrap();
    assert_eq!(poll(&promotion), Some(Ok(())));
    let CodexRuntimeCommand::Prompt {
        session_id,
        command,
    } = phase_sync::receive(
        &input,
        "original Human reaches provider after automatic recovery",
    )
    else {
        panic!("expected the original Human prompt");
    };
    assert_eq!(session_id, session);
    assert!(command.prompt.contains("Original queued Human"));
    let inner = state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
    let owner = record.human_prompt_turn.as_ref().unwrap();
    assert_eq!(owner.prompt_id, original_id);
    assert_eq!(owner.generation, command.active_turn_generation);
    assert_eq!(
        record
            .session
            .messages
            .iter()
            .filter(|message| message.id() == original_id)
            .count(),
        1
    );
    assert!(input.try_recv().is_err());
    work
}

#[test]
fn idle_stop_during_human_intake_ack_keeps_the_older_fifo_head_paused() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    let project = create_test_project(&state, fixture.root.path(), "Idle Stop during intake");
    let session = create_test_project_session(&state, Agent::Claude, &project, fixture.root.path());
    let (runtime, input) = test_claude_runtime_handle("idle-stop-during-human-intake");
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let record = inner.session_mut(&session).unwrap();
        record.runtime = SessionRuntime::Claude(runtime);
        queue_ordinary_prompt(record, "older-fifo-head");
        *inner.test_run_waits = vec![test_run_wait_record("wait-during-intake", &session)];
        state.commit_locked(&mut inner).unwrap();
    }
    state.persist_tx = fixture.tx.clone();

    let sending_state = state.clone();
    let sending_session = session.clone();
    let worker = std::thread::spawn(move || {
        sending_state.dispatch_human_turn(&sending_session, human_request("new Human Send"))
    });
    let intake = accept_human_fence(&mut fixture);
    let stopping_state = state.clone();
    let stopping_session = session.clone();
    let stop = std::thread::spawn(move || stopping_state.request_stop_session(&stopping_session));
    let withdrawal = accept_fence_for(
        &mut fixture,
        |target| matches!(target, PersistFenceTarget::WaitWithdrawal(w) if w.session_id == session),
    );
    let paused_session = session.clone();
    inspect_state_before_ack(
        &state,
        &[&intake, &withdrawal],
        "Stop pauses the queue before either acknowledgement",
        move |inner| {
            assert!(inner.test_run_waits.is_empty());
            assert!(
                inner
                    .session_mut(&paused_session)
                    .unwrap()
                    .session
                    .queue_paused
            );
        },
    );
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&intake), Some(Ok(())));
    assert_eq!(poll(&withdrawal), Some(Ok(())));
    stop.join()
        .unwrap()
        .expect("Idle Stop must consume the pending run wait");
    assert!(matches!(
        worker.join().unwrap().unwrap(),
        DispatchTurnResult::Queued
    ));

    let inner = state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
    assert!(inner.test_run_waits.is_empty());
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.session.queue_paused);
    assert_eq!(record.session.preview, SESSION_STOPPED_BY_USER_MESSAGE);
    assert_eq!(record.queued_prompts.len(), 2);
    assert_eq!(
        record.queued_prompts[0].pending_prompt.id,
        "older-fifo-head"
    );
    assert_eq!(
        record.queued_prompts[1].pending_prompt.text,
        "new Human Send"
    );
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn clean_idle_exit_during_intake_keeps_a_post_stop_human_send_runnable() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    let project = create_test_project(&state, fixture.root.path(), "Idle exit after Stop");
    let session = create_test_project_session(&state, Agent::Claude, &project, fixture.root.path());
    let (runtime, _old_input) = test_claude_runtime_handle("old-claude-after-stop");
    let token = RuntimeToken::Claude(runtime.runtime_id.clone());
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        inner.session_mut(&session).unwrap().runtime = SessionRuntime::Claude(runtime);
        *inner.test_run_waits = vec![test_run_wait_record("wait-before-idle-exit", &session)];
        state.commit_locked(&mut inner).unwrap();
    }
    state.request_stop_session(&session).unwrap();
    state.persist_tx = fixture.tx.clone();

    let sending_state = state.clone();
    let sending_session = session.clone();
    let prompt = "Send this after Stop, even if the old runtime exits.";
    let worker = std::thread::spawn(move || {
        sending_state.dispatch_human_turn(&sending_session, human_request(prompt))
    });
    let intake = accept_human_fence(&mut fixture);
    assert_eq!(poll(&intake), None);

    state
        .handle_runtime_root_exit_if_matches(&session, &token, None)
        .unwrap();
    let (replacement, input) = test_claude_runtime_handle("replacement-after-idle-exit");
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session).unwrap();
        assert!(record.session.queue_paused);
        assert_eq!(record.session.preview, SESSION_STOPPED_BY_USER_MESSAGE);
        assert!(matches!(record.runtime, SessionRuntime::None));
        record.runtime = SessionRuntime::Claude(replacement);
    }

    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&intake), Some(Ok(())));
    let promotion = accept_human_fence(&mut fixture);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&promotion), Some(Ok(())));
    let DispatchTurnResult::DispatchedAfterQueue(dispatch) = worker.join().unwrap().unwrap() else {
        panic!("a Send accepted after Stop must start on the replacement runtime");
    };
    deliver_turn_dispatch(&state, dispatch)
        .into_public_result()
        .unwrap();
    assert!(matches!(
        input.try_recv(),
        Ok(ClaudeRuntimeCommand::Prompt(command)) if command.text.contains(prompt)
    ));
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[cfg(windows)]
#[test]
fn completed_model_refresh_reset_does_not_park_an_accepted_human_send() {
    use crate::tests::delegation_process_cleanup::ProductionWorkerTree;

    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let mut state = fixture.app_state();
    state.inner = fixture.inner.clone();
    let project = create_test_project(&state, fixture.root.path(), "Models during intake");
    let session = create_test_project_session(&state, Agent::Claude, &project, fixture.root.path());
    state.agent_runtime_spawning_enabled = true;
    let owner = ProductionWorkerTree::spawn(&state, &session, fixture.root.path(), false);
    state.agent_runtime_spawning_enabled = false;
    let (pause_epoch, stop_generation) = {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|entry| entry.id == project)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let record = inner.session_mut(&session).unwrap();
        record.session.status = SessionStatus::Idle;
        let generations = (
            record.auto_dispatch_pause_epoch,
            record.runtime_stop_generation,
        );
        state.commit_locked(&mut inner).unwrap();
        generations
    };
    state.persist_tx = fixture.tx.clone();
    let sending_state = state.clone();
    let sending_session = session.clone();
    let prompt = "Send this to the refreshed Claude runtime.";
    let worker = std::thread::spawn(move || {
        sending_state.dispatch_human_turn(&sending_session, human_request(prompt))
    });
    let intake = accept_human_fence(&mut fixture);
    assert_eq!(poll(&intake), None);

    state
        .prepare_dedicated_runtime_reset_off_lock(&session, true)
        .expect("the model refresh reset should retire the old runtime");
    owner.await_exit();
    owner.assert_peers_exited();
    let (replacement, input) = test_claude_runtime_handle("replacement-after-model-refresh");
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session).unwrap();
        assert_ne!(record.runtime_stop_generation, stop_generation);
        assert_eq!(record.auto_dispatch_pause_epoch, pause_epoch);
        assert!(!record.session.queue_paused);
        assert!(matches!(record.runtime, SessionRuntime::None));
        record.runtime = SessionRuntime::Claude(replacement);
    }

    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&intake), Some(Ok(())));
    let promotion = accept_human_fence(&mut fixture);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&promotion), Some(Ok(())));
    let DispatchTurnResult::DispatchedAfterQueue(dispatch) = worker.join().unwrap().unwrap() else {
        panic!("the accepted prompt must start on the refreshed runtime");
    };
    deliver_turn_dispatch(&state, dispatch)
        .into_public_result()
        .unwrap();
    assert!(matches!(
        input.try_recv(),
        Ok(ClaudeRuntimeCommand::Prompt(command)) if command.text.contains(prompt)
    ));
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn human_row_proof_rejects_old_stamps_and_siblings_but_accepts_later_cancellation() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let (id, sibling) = {
        let mut inner = fixture.inner.lock().unwrap();
        let cwd = fixture.root.path().to_string_lossy().into_owned();
        (
            inner
                .create_session(Agent::Codex, None, cwd.clone(), None, None)
                .session
                .id,
            inner
                .create_session(Agent::Codex, None, cwd, None, None)
                .session
                .id,
        )
    };
    let old = fixture.collect();
    let target = {
        let mut inner = fixture.inner.lock().unwrap();
        queue_ordinary_prompt(inner.session_mut(&id).unwrap(), "later-accepted-Human");
        row_target(&inner, &id)
    };
    let waiter = fixture.enqueue(target.clone());
    fixture.receive(false);
    fixture.write(&old).unwrap();
    assert_eq!(
        poll(&waiter),
        None,
        "an older own row cannot ACK a later prompt"
    );
    {
        let mut inner = fixture.inner.lock().unwrap();
        queue_ordinary_prompt(inner.session_mut(&sibling).unwrap(), "newer-sibling");
    }
    let mut sibling_delta = fixture.collect();
    sibling_delta
        .changed_sessions
        .retain(|record| record.session.id == sibling);
    fixture.write(&sibling_delta).unwrap();
    assert_eq!(
        poll(&waiter),
        None,
        "a newer global watermark or sibling is not own-row proof"
    );
    {
        let mut inner = fixture.inner.lock().unwrap();
        let record = inner.session_mut(&id).unwrap();
        record.queued_prompts.clear();
        sync_pending_prompts(record);
    }
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(
        poll(&waiter),
        Some(Ok(())),
        "the later saved cancellation supersedes the intake cut"
    );
    let late = fixture.enqueue(target);
    fixture.receive(false);
    let mut empty = fixture.collect();
    empty.changed_sessions.clear();
    fixture.write(&empty).unwrap();
    assert_eq!(
        poll(&late),
        Some(Ok(())),
        "a fence accepted after the write uses the same cached proof"
    );
    let encoded: String = fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT value_json FROM sessions WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let stored: PersistedSessionRecord = serde_json::from_str(&encoded).unwrap();
    assert!(stored.queued_prompts.is_empty());
    assert!(
        stored.source_stamp.is_none(),
        "runtime proof is never restored from SQLite"
    );
    assert!(!encoded.contains("sourceStamp") && !encoded.contains("persistIncarnation"));
}

#[test]
fn human_row_proof_does_not_cross_a_real_reload_incarnation() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let id = fixture
        .inner
        .lock()
        .unwrap()
        .create_session(
            Agent::Codex,
            None,
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        )
        .session
        .id;
    fixture.write(&fixture.collect()).unwrap();
    let restored = load_state(&fixture.root.path().join("termal.sqlite"))
        .unwrap()
        .unwrap();
    let restored_record = &restored.sessions[restored.find_session_index(&id).unwrap()];
    let old_incarnation = fixture.cache.transcripts[&id]
        .row_stamp
        .as_ref()
        .unwrap()
        .clone();
    let minimum = PersistSessionWriteStamp::capture(restored_record);
    assert!(
        !old_incarnation.covers(&minimum),
        "equal or newer numbers cannot cross reload identity"
    );
    let waiter = fixture.enqueue(PersistFenceTarget::HumanPromptRow {
        session_id: id.clone(),
        minimum,
    });
    fixture.receive(false);
    let mut empty = fixture.collect();
    empty.changed_sessions.clear();
    fixture.write(&empty).unwrap();
    assert_eq!(poll(&waiter), None);
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.session_mut(&id).unwrap().persist_incarnation =
            restored_record.persist_incarnation.clone();
    }
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(
        poll(&waiter),
        Some(Ok(())),
        "only a committed row from the new incarnation ACKs"
    );
}

#[test]
fn human_row_proof_cannot_ack_a_quarantined_own_row_from_a_saved_sibling() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (mut fixture, state, bad, good) = partial_synchronous_fixture(false);
    let (bad_target, good_target) = {
        let mut inner = state.inner.lock().unwrap();
        queue_ordinary_prompt(inner.session_mut(&bad).unwrap(), "unwritten-Human");
        queue_ordinary_prompt(inner.session_mut(&good).unwrap(), "written-sibling");
        (row_target(&inner, &bad), row_target(&inner, &good))
    };
    let bad_waiter = fixture.enqueue(bad_target);
    let good_waiter = fixture.enqueue(good_target);
    fixture.receive(false);
    fixture.batch.drain(&fixture.rx, false);
    let saved = fixture.write(&fixture.collect()).unwrap();
    assert!(!saved.contains(&bad) && saved.contains(&good));
    assert_eq!(poll(&good_waiter), Some(Ok(())));
    assert_eq!(
        poll(&bad_waiter),
        None,
        "a rejected row retains its old cached stamp"
    );
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&bad).unwrap();
        record.session.messages[0] = message("body-2");
        record.message_positions = build_message_positions(&record.session.messages);
    }
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(
        poll(&bad_waiter),
        Some(Ok(())),
        "a later corrected own-row commit can ACK"
    );
}

#[test]
fn human_row_proof_does_not_ack_a_rolled_back_transaction() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let id = fixture
        .inner
        .lock()
        .unwrap()
        .create_session(
            Agent::Codex,
            None,
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        )
        .session
        .id;
    fixture.write(&fixture.collect()).unwrap();
    let target = {
        let mut inner = fixture.inner.lock().unwrap();
        queue_ordinary_prompt(inner.session_mut(&id).unwrap(), "must-be-committed");
        row_target(&inner, &id)
    };
    let minimum = match &target {
        PersistFenceTarget::HumanPromptRow { minimum, .. } => minimum.clone(),
        _ => unreachable!(),
    };
    let waiter = fixture.enqueue(target);
    fixture.receive(false);
    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_human_row BEFORE INSERT ON sessions
         BEGIN SELECT RAISE(ABORT, 'scripted Human row write failure'); END;",
        )
        .unwrap();
    assert!(fixture.write(&fixture.collect()).is_err());
    assert!(
        matches!(poll(&waiter), Some(Err(PersistFenceError::WriteFailed(error)))
        if error.contains("scripted Human row write failure"))
    );
    let row = &fixture.cache.transcripts[&id];
    assert!(!row.transcript_valid && row.identities.is_empty());
    assert!(
        !row.row_stamp.as_ref().unwrap().covers(&minimum),
        "a rollback never advances the last verified own-row receipt"
    );
}

#[test]
fn late_human_fence_keeps_its_verified_cut_across_body_cache_invalidation() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let id = fixture
        .inner
        .lock()
        .unwrap()
        .create_session(
            Agent::Codex,
            None,
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        )
        .session
        .id;
    let target = {
        let mut inner = fixture.inner.lock().unwrap();
        let record = inner.session_mut(&id).unwrap();
        record.session.messages.push(message("cached-human-body"));
        record.session.message_count = 1;
        record.message_positions = build_message_positions(&record.session.messages);
        row_target(&inner, &id)
    };
    fixture.write(&fixture.collect()).unwrap();
    assert!(fixture.cache.transcripts[&id].transcript_valid);
    assert_eq!(fixture.cache.transcripts[&id].identities.len(), 1);
    let predecessor = fixture.cache.transcript_data_version.unwrap();
    let path = fixture.root.path().join("termal.sqlite");
    let other = rusqlite::Connection::open(&path).unwrap();
    let before: String = other
        .query_row(
            "SELECT value_json FROM sessions WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        other
            .execute(
                "UPDATE sessions SET value_json=value_json || ' ' WHERE id=?1",
                [&id]
            )
            .unwrap(),
        1
    );
    let after: String = other
        .query_row(
            "SELECT value_json FROM sessions WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(before, after, "the foreign commit changes stored bytes");
    assert_eq!(
        serde_json::from_str::<Value>(&before).unwrap(),
        serde_json::from_str::<Value>(&after).unwrap(),
        "the row remains the same valid JSON value"
    );
    drop(other);
    let changed_version: i64 = fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap();
    assert_ne!(
        changed_version, predecessor,
        "the writer must observe an actual external commit"
    );
    let late = fixture.enqueue(target.clone());
    fixture.receive(false);
    assert_eq!(poll(&late), None);
    let mut empty = fixture.collect();
    empty.changed_sessions.clear();
    assert!(
        fixture.write(&empty).unwrap().is_empty(),
        "the late fence does not rewrite its row"
    );
    assert_eq!(
        poll(&late),
        Some(Ok(())),
        "a foreign rewrite cannot erase an already verified cut"
    );
    assert!(
        !fixture.cache.transcripts[&id].transcript_valid,
        "the old sparse body predecessor is still invalidated"
    );
    assert!(fixture.cache.transcripts[&id].identities.is_empty());
    let retained: String = fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT value_json FROM sessions WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        retained, after,
        "acknowledgement preserves the foreign committed bytes"
    );
    fixture.cache.invalidate();
    let reopened = fixture.enqueue(target);
    fixture.receive(false);
    let mut empty = fixture.collect();
    empty.changed_sessions.clear();
    fixture.write(&empty).unwrap();
    assert_eq!(
        poll(&reopened),
        Some(Ok(())),
        "same-store reconnect retains the historical row receipt"
    );
    assert!(!fixture.cache.transcripts[&id].transcript_valid);
}

#[test]
fn human_row_receipts_are_discarded_by_path_switch_and_tombstone() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    for remove in [false, true] {
        let other = (!remove).then(FenceFixture::new);
        let mut fixture = FenceFixture::new();
        let id = fixture
            .inner
            .lock()
            .unwrap()
            .create_session(
                Agent::Codex,
                None,
                fixture.root.path().to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id;
        let target = {
            let inner = fixture.inner.lock().unwrap();
            row_target(&inner, &id)
        };
        let initial = fixture.collect();
        fixture.write(&initial).unwrap();
        let watermark = if remove {
            {
                let mut inner = fixture.inner.lock().unwrap();
                let index = inner.find_session_index(&id).unwrap();
                assert!(inner.remove_session_at(index).is_some());
            }
            let tombstone =
                collect_persist_delta_from_shared_state(&fixture.inner, initial.watermark);
            assert!(tombstone.changed_sessions.is_empty());
            assert!(tombstone.removed_session_ids.contains(&id));
            fixture.write(&tombstone).unwrap();
            let count: i64 = fixture
                .cache
                .connection
                .as_ref()
                .unwrap()
                .query_row("SELECT count(*) FROM sessions WHERE id=?1", [&id], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0);
            tombstone.watermark
        } else {
            // A second fixture supplies a separately startup-validated store.
            fixture
                .cache
                .connection_for(&other.as_ref().unwrap().root.path().join("termal.sqlite"))
                .unwrap();
            initial.watermark
        };
        assert!(!fixture.cache.transcripts.contains_key(&id));
        let waiter = fixture.enqueue(target);
        fixture.receive(false);
        // Capture the source's current durable predecessor after deletion,
        // without resubmitting the removed row or its tombstone.
        let empty = collect_persist_delta_from_shared_state(&fixture.inner, watermark);
        assert!(empty.changed_sessions.is_empty());
        assert!(empty.removed_session_ids.is_empty());
        fixture.write(&empty).unwrap();
        assert_eq!(
            poll(&waiter),
            None,
            "an old store or deleted row cannot ACK a late fence"
        );
        fixture.batch.fail(PersistFenceError::Shutdown);
    }
}
