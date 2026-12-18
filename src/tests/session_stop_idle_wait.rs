//! Stop on an Idle session that is waiting for automatic work.
//!
//! A root session that registers a delegation wait or a test-run wait and then
//! ends its turn is Idle until the awaited work resumes it. The public Stop
//! route is the operator's brake on that resume: it consumes the session's
//! waits, leaves the session Idle behind the explicit-resume latch, and starts
//! nothing until an explicit Resume or a new user prompt. Idle with no pending
//! wait still has nothing to stop.
//!
//! Owns these route-level tests only. It does not own Stop of an Active
//! session (`session_stop.rs`, `session_stop_runtime.rs`,
//! `delegation_wait.rs`) or run-wait settling (`test_run_waits.rs`). New
//! module; not split from an existing file.

use super::delegation_support::{
    finish_delegation_child_with_assistant_text, test_app_state_with_delegation_codex_runtime,
};
use super::*;

async fn post_stop(state: &AppState, session_id: &str) -> (StatusCode, Value) {
    let app = app_router(state.clone());
    tokio::time::timeout(
        super::phase_sync::DEADLOCK_GUARD,
        request_json(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/stop"))
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("Stop route should answer")
}

fn user_prompt(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        text: text.to_owned(),
        expanded_text: None,
        attachments: Vec::new(),
        source_session_id: None,
        source_mailbox: None,
    }
}

fn session_record(state: &AppState, session_id: &str) -> SessionRecord {
    let inner = state.inner.lock().expect("state mutex poisoned");
    inner
        .sessions
        .iter()
        .find(|record| record.session.id == session_id)
        .expect("session should exist")
        .clone()
}

fn wire_session<'a>(response: &'a Value, session_id: &str) -> &'a Value {
    response["sessions"]
        .as_array()
        .expect("Stop should answer with a state snapshot")
        .iter()
        .find(|session| session["id"] == session_id)
        .expect("stopped session should stay visible")
}

#[tokio::test]
async fn stop_on_an_idle_parent_consumes_its_delegation_wait_and_nothing_resumes_it() {
    let (state, input_rx) =
        test_app_state_with_delegation_codex_runtime("idle-wait-stop-delegation");
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review work the parent waits for while Idle.".to_owned(),
                title: Some("Idle-parent review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    match recv_within_guard(&input_rx, "delegation child prompt should be delivered")
        .expect("delegation child prompt should be delivered")
    {
        CodexRuntimeCommand::Prompt { session_id, .. } => {
            assert_eq!(session_id, created.delegation.child_session_id);
        }
        _ => panic!("delegation should dispatch the child review prompt"),
    }
    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Idle parent fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    assert_eq!(
        session_record(&state, &parent_session_id).session.status,
        SessionStatus::Idle,
        "the parent ended its turn and waits Idle"
    );
    let mut delta_events = state.subscribe_delta_events();

    let (status, response) = post_stop(&state, &parent_session_id).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "Stop on a waiting Idle parent: {response}"
    );
    let stopped = wire_session(&response, &parent_session_id);
    assert_eq!(stopped["status"], "idle");
    assert_eq!(stopped["queuePaused"], true);
    let mut saw_stopped_wait = false;
    while let Ok(payload) = delta_events.try_recv() {
        let event: DeltaEvent =
            serde_json::from_str(&payload).expect("stop delta should deserialize");
        if matches!(
            event,
            DeltaEvent::DelegationWaitConsumed {
                wait_id,
                parent_session_id: delta_parent_session_id,
                reason: DelegationWaitConsumedReason::ParentSessionStopped,
                ..
            } if wait_id == wait.wait.id && delta_parent_session_id == parent_session_id
        ) {
            saw_stopped_wait = true;
        }
    }
    assert!(
        saw_stopped_wait,
        "Stop should publish why the wait was consumed"
    );
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        assert!(
            inner
                .delegation_waits
                .iter()
                .all(|wait| wait.parent_session_id != parent_session_id),
            "Stop must consume the waits that would resume the parent"
        );
    }
    let record = session_record(&state, &parent_session_id);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(record.engram.operator_paused);
    assert!(matches!(record.runtime, SessionRuntime::None));

    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nLate review result.",
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .expect("late child completion should reconcile without resuming the parent");

    assert!(
        matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "no fan-in prompt may reach the stopped parent"
    );
    let record = session_record(&state, &parent_session_id);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(
        record
            .queued_prompts
            .iter()
            .all(|queued| queued.source != QueuedPromptSource::Orchestrator),
        "no fan-in prompt may wait to resume the stopped parent"
    );

    // An explicit Resume lifts the latch, and the session runs a new prompt
    // as usual.
    state
        .resume_session_queue(&parent_session_id)
        .expect("Resume should lift the latch");
    assert!(!session_record(&state, &parent_session_id).orchestrator_auto_dispatch_blocked);
    let dispatched = state
        .dispatch_turn(&parent_session_id, user_prompt("Carry on."))
        .expect("a user prompt after Resume should be accepted");
    assert!(
        matches!(dispatched, DispatchTurnResult::Dispatched(_)),
        "a resumed session dispatches a user prompt at once"
    );
    assert_eq!(
        session_record(&state, &parent_session_id).session.status,
        SessionStatus::Active
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[tokio::test]
async fn stop_on_an_idle_session_consumes_its_test_run_wait_and_its_result_starts_nothing() {
    let state = test_app_state();
    let root = state
        .test_temp_root
        .as_ref()
        .expect("test root should exist")
        .path()
        .join("idle-wait-stop-test-run");
    fs::create_dir_all(&root).unwrap();
    run_git_test_command(&root, &["init", "--quiet"]);
    let project_id = create_test_project(&state, &root, "Idle waits");
    let session_id = create_test_project_session(&state, Agent::Claude, &project_id, &root);
    let run_dir = root.join(".git").join("review-runs").join("test-idle-stop");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        run_dir.join("request.json"),
        json!({ "runId": "test-idle-stop", "root": root.to_string_lossy(),
            "full": true, "started": "2026-09-26T10:00:00.000Z" })
        .to_string(),
    )
    .unwrap();
    let write_results = |results: Value| {
        let mut results = results;
        results["runId"] = json!("test-idle-stop");
        fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    };
    let scan = |alive: Vec<u32>| {
        state.refresh_test_runs_with(&move |pid, _| alive.contains(&pid), &|inner, event| {
            state.publish_delta_locked(inner, event.clone())
        });
        state.refresh_test_run_waits();
    };
    write_results(json!({ "state": "running", "pid": 7,
        "stages": [{ "name": "rust-tests", "state": "running" }] }));
    scan(vec![7]);
    state
        .create_test_run_wait_with(
            &session_id,
            serde_json::from_value(json!({ "runIds": ["test-idle-stop"], "mode": "all" })).unwrap(),
            &|| {},
        )
        .expect("run wait should register");
    assert_eq!(
        session_record(&state, &session_id).session.status,
        SessionStatus::Idle,
        "the session ended its turn and waits Idle"
    );
    let mut delta_events = state.subscribe_delta_events();

    let (status, response) = post_stop(&state, &session_id).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "Stop on a waiting Idle session: {response}"
    );
    assert_eq!(wire_session(&response, &session_id)["status"], "idle");
    let mut consumed = Vec::new();
    while let Ok(payload) = delta_events.try_recv() {
        if let Ok(DeltaEvent::TestRunWaitConsumed {
            reason,
            session_id: consumed_session,
            ..
        }) = serde_json::from_str::<DeltaEvent>(&payload)
        {
            consumed.push((reason, consumed_session));
        }
    }
    assert_eq!(
        consumed,
        vec![(
            TestRunWaitConsumedReason::SessionStopped,
            session_id.clone()
        )]
    );
    assert!(state.inner.lock().unwrap().test_run_waits.is_empty());

    write_results(json!({ "state": "passed", "exitCode": 0,
        "ended": "2026-09-26T10:10:00.000Z",
        "stages": [{ "name": "rust-tests", "state": "passed", "code": 0 }] }));
    scan(Vec::new());
    let record = session_record(&state, &session_id);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(
        record
            .queued_prompts
            .iter()
            .all(|queued| !queued.pending_prompt.text.contains("test-idle-stop")),
        "the settled run may not queue a resume for the stopped session"
    );

    // A new user prompt is itself the explicit resume.
    let (runtime, _runtime_rx) = test_claude_runtime_handle("idle-wait-stop-user-prompt");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
    }
    let dispatched = state
        .dispatch_turn(&session_id, user_prompt("Look at the result."))
        .expect("a user prompt should be accepted");
    assert!(
        matches!(dispatched, DispatchTurnResult::Dispatched(_)),
        "a user prompt lifts the latch and dispatches at once"
    );
    let record = session_record(&state, &session_id);
    assert!(!record.orchestrator_auto_dispatch_blocked);
    assert_eq!(record.session.status, SessionStatus::Active);

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[tokio::test]
async fn stop_on_an_idle_session_without_a_pending_wait_still_conflicts() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);
    assert_eq!(
        session_record(&state, &session_id).session.status,
        SessionStatus::Idle
    );

    let (status, response) = post_stop(&state, &session_id).await;

    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    let record = session_record(&state, &session_id);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(
        !record.orchestrator_auto_dispatch_blocked,
        "a refused Stop pauses nothing"
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

pub(super) fn seeded_delegation_wait(id: &str, parent_session_id: &str) -> DelegationWaitRecord {
    DelegationWaitRecord {
        id: id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        delegation_ids: vec![format!("delegation-for-{id}")],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: None,
    }
}

fn queue_seeded_prompt(record: &mut SessionRecord, id: &str, source: QueuedPromptSource) {
    queue_prompt_on_record_with_source(
        record,
        PendingPrompt {
            engram_interrupted: false,
            is_engram_retained: false,
            attachments: Vec::new(),
            id: id.to_owned(),
            timestamp: stamp_now(),
            text: format!("queued {id}"),
            expanded_text: None,
            source: None,
        },
        Vec::new(),
        source,
    );
}

#[tokio::test]
async fn stop_after_the_last_wait_queues_its_resume_preserves_workflow_and_blocks_dispatch() {
    let (state, input) = test_app_state_with_delegation_codex_runtime("stop-last-wait");
    let session_id = test_session_id(&state, Agent::Codex);
    // The missing child settles the last wait. Hold its dispatch request
    // until after Stop, with a separate Workflow entry behind the resume.
    let (revision, dispatch) = {
        let mut inner = state.inner.lock().unwrap();
        inner
            .delegation_waits
            .push(seeded_delegation_wait("last-wait", &session_id));
        let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
        assert_eq!(refresh.dispatch_parents.len(), 1);
        assert_eq!(refresh.dispatch_parents[0].0, session_id);
        assert!(inner.delegation_waits.is_empty());
        let record = inner.session_mut(&session_id).unwrap();
        assert_eq!(record.queued_prompts.len(), 1);
        queue_seeded_prompt(record, "workflow", QueuedPromptSource::Orchestrator);
        (
            state.commit_locked(&mut inner).unwrap(),
            refresh.dispatch_parents,
        )
    };

    let (status, response) = post_stop(&state, &session_id).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    state.dispatch_delegation_wait_resumes(revision, dispatch);
    let views = state.snapshot();
    assert_eq!(
        views.session_waits[&session_id][0].delivery,
        crate::session_waits::SessionWaitDeliveryState::Stopped
    );
    let restored = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let parent = &restored.sessions[restored.find_session_index(&session_id).unwrap()];
    assert!(parent.orchestrator_auto_dispatch_blocked);
    assert_eq!(parent.queued_prompts.len(), 1);
    assert_eq!(parent.queued_prompts[0].pending_prompt.id, "workflow");

    let record = session_record(&state, &session_id);
    assert!(record.session.queue_paused);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert_eq!(record.queued_prompts.len(), 1);
    assert_eq!(record.queued_prompts[0].pending_prompt.id, "workflow");
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn public_stop_requires_the_session_and_wait_withdrawal_write_before_success() {
    use super::prompt_delivery::{DeliveryWriter, HeldFence};
    for mixed in [false, true] {
        let (mut state, input) = test_app_state_with_delegation_codex_runtime("stop-held-write");
        let writer = DeliveryWriter::controlled(&mut state, true);
        let session_id = test_session_id(&state, Agent::Codex);
        let id = {
            let mut inner = state.inner.lock().unwrap();
            inner
                .delegation_waits
                .push(seeded_delegation_wait("queued", &session_id));
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            if mixed {
                inner
                    .delegation_waits
                    .push(seeded_delegation_wait("pending", &session_id));
            }
            queue_seeded_prompt(
                inner.session_mut(&session_id).unwrap(),
                "workflow",
                QueuedPromptSource::Orchestrator,
            );
            state.commit_locked(&mut inner).unwrap();
            refresh.dispatch_parents[0].1.clone()
        };
        state.request_queued_prompt_durability(&session_id, &id);
        let row = writer.take(HeldFence::Durability);
        let (tx, rx) = mpsc::channel();
        let caller = state.clone();
        let session = session_id.clone();
        let request = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tx.send(runtime.block_on(post_stop(&caller, &session)))
                .unwrap();
        });
        let withdrawal = writer.take(HeldFence::Withdrawal);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let saved = crate::persist::PersistedState::from_inner(&state.inner.lock().unwrap());
        assert!(saved.delegation_waits.is_empty());
        let restored = saved.into_inner().unwrap();
        let parent = &restored.sessions[restored.find_session_index(&session_id).unwrap()];
        assert!(parent.orchestrator_auto_dispatch_blocked);
        assert_eq!(parent.queued_prompts.len(), 1);
        assert_eq!(parent.queued_prompts[0].pending_prompt.id, "workflow");
        row.finish(Ok(()));
        withdrawal.finish(if mixed {
            Err(PersistFenceError::WorkerStopped)
        } else {
            Ok(())
        });
        let (status, _) = phase_sync::receive(&rx, "public Stop after withdrawal proof");
        request.join().unwrap();
        assert_eq!(
            status,
            if mixed {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::OK
            }
        );
        state.persist_settlement_lifetime.stop_and_join();
        assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
}

#[test]
fn stop_on_an_idle_waiting_session_drops_continuations_and_keeps_other_prompts_paused() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        *inner.delegation_waits = vec![seeded_delegation_wait("wait-mixed", &session_id)];
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_seeded_prompt(record, "from-workflow", QueuedPromptSource::Orchestrator);
        queue_seeded_prompt(record, "from-user", QueuedPromptSource::User);
        queue_seeded_prompt(record, "from-mailbox", QueuedPromptSource::Mailbox);
        state.commit_locked(&mut inner).unwrap();
    }

    state
        .request_stop_session(&session_id)
        .expect("Stop on a waiting Idle session should succeed");

    let record = session_record(&state, &session_id);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(record.session.queue_paused);
    let mut kept = record
        .queued_prompts
        .iter()
        .map(|queued| (queued.pending_prompt.id.clone(), queued.source))
        .collect::<Vec<_>>();
    kept.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        kept,
        vec![
            ("from-mailbox".to_owned(), QueuedPromptSource::Mailbox),
            ("from-user".to_owned(), QueuedPromptSource::User),
        ],
        "Stop drops only the workflow continuation"
    );
    assert!(
        state
            .dispatch_next_queued_turn(&session_id, false)
            .expect("paused queue inspection should succeed")
            .is_none(),
        "the kept prompts wait behind the latch"
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn stop_before_human_fifo_capture_keeps_both_prompts_queued() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let (runtime, input) = test_claude_runtime_handle("idle-stop-before-fifo-capture");
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.runtime = SessionRuntime::Claude(runtime);
        queue_seeded_prompt(record, "older-fifo-head", QueuedPromptSource::User);
        *inner.test_run_waits = vec![test_run_wait_record(
            "wait-before-fifo-capture",
            &session_id,
        )];
        state.commit_locked(&mut inner).unwrap();
    }
    let stopping_state = state.clone();
    let stopping_session = session_id.clone();
    TEST_HUMAN_BEFORE_FIFO_CAPTURE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            stopping_state
                .request_stop_session(&stopping_session)
                .unwrap();
        }));
    });
    let mut accepted = None;
    let result = state
        .dispatch_human_turn_with_acceptance(
            &session_id,
            user_prompt("Keep my Send behind the stopped head."),
            &mut accepted,
        )
        .unwrap();
    assert!(matches!(result, DispatchTurnResult::Queued));
    let stopped = session_record(&state, &session_id);
    assert!(state.inner.lock().unwrap().test_run_waits.is_empty());
    assert!(stopped.session.queue_paused);
    assert_eq!(stopped.session.preview, SESSION_STOPPED_BY_USER_MESSAGE);
    assert_eq!(stopped.queued_prompts.len(), 2);
    assert_eq!(
        stopped.queued_prompts[0].pending_prompt.id,
        "older-fifo-head"
    );
    assert_eq!(
        stopped.queued_prompts[1].pending_prompt.id,
        accepted.unwrap()
    );
    assert!(
        stopped
            .queued_prompts
            .iter()
            .all(|row| row.promoted_message_index.is_none())
    );
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn idle_stop_keeps_an_earlier_human_send_queued_until_fresh_resume() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let (runtime, input) = test_claude_runtime_handle("idle-stop-before-human-promotion");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
        *inner.test_run_waits = vec![test_run_wait_record("wait-during-human-send", &session_id)];
        state.commit_locked(&mut inner).unwrap();
    }

    let stopping_state = state.clone();
    let stopping_session = session_id.clone();
    TEST_HUMAN_BEFORE_PROMOTION.with(|slot| {
        slot.replace(Some(Box::new(move || {
            stopping_state
                .request_stop_session(&stopping_session)
                .expect("Stop should consume the Idle session's pending run wait");
        })));
    });
    let prompt = "Keep this accepted prompt behind Stop.";
    let mut accepted = None;
    let result = state
        .dispatch_human_turn_with_acceptance(&session_id, user_prompt(prompt), &mut accepted)
        .expect("the Human Send was durably accepted");
    let accepted_id = accepted.expect("the Send should report the accepted prompt ID");
    assert!(
        matches!(result, DispatchTurnResult::Queued),
        "the pre-Stop Send must stay queued when it reaches promotion"
    );
    assert!(state.inner.lock().unwrap().test_run_waits.is_empty());
    let stopped = session_record(&state, &session_id);
    assert_eq!(stopped.session.status, SessionStatus::Idle);
    assert!(stopped.session.queue_paused);
    assert_eq!(stopped.session.preview, SESSION_STOPPED_BY_USER_MESSAGE);
    assert_eq!(stopped.queued_prompts.len(), 1);
    let retained = &stopped.queued_prompts[0];
    assert_eq!(retained.pending_prompt.id, accepted_id);
    assert_eq!(retained.pending_prompt.text, prompt);
    assert!(retained.promoted_message_index.is_none());
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));

    state
        .resume_session_queue(&session_id)
        .expect("a new explicit Resume should dispatch the retained prompt");
    assert!(matches!(
        input.try_recv(),
        Ok(ClaudeRuntimeCommand::Prompt(command)) if command.text.contains(prompt)
    ));
    let resumed = session_record(&state, &session_id);
    assert!(!resumed.session.queue_paused);
    assert_eq!(
        resumed
            .human_prompt_turn
            .as_ref()
            .map(|turn| &turn.prompt_id),
        Some(&accepted_id)
    );
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn one_stop_of_an_idle_waiting_session_consumes_all_of_its_waits() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        *inner.delegation_waits = vec![seeded_delegation_wait("wait-still-pending", &session_id)];
        *inner.test_run_waits = vec![test_run_wait_record("run-wait-still-pending", &session_id)];
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        // Two workflow continuations already queued by settled waits, and a
        // human prompt that Stop keeps behind the latch.
        queue_seeded_prompt(record, "first-workflow", QueuedPromptSource::Orchestrator);
        queue_seeded_prompt(record, "later-workflow", QueuedPromptSource::Orchestrator);
        queue_seeded_prompt(record, "from-user", QueuedPromptSource::User);
        state.commit_locked(&mut inner).unwrap();
    }
    let messages_before = session_record(&state, &session_id).session.messages.len();
    let mut delta_events = state.subscribe_delta_events();

    state
        .request_stop_session(&session_id)
        .expect("Stop of an idle waiting session should succeed");

    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        assert!(
            inner.delegation_waits.is_empty() && inner.test_run_waits.is_empty(),
            "the same Stop consumes the session's other waits"
        );
    }
    let record = session_record(&state, &session_id);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(record.engram.operator_paused);
    assert_eq!(
        record
            .queued_prompts
            .iter()
            .map(|queued| queued.pending_prompt.id.as_str())
            .collect::<Vec<_>>(),
        vec!["from-user"],
        "every workflow continuation goes; the human prompt stays paused"
    );
    assert_eq!(record.session.preview, SESSION_STOPPED_BY_USER_MESSAGE);
    assert_eq!(
        record.session.messages.len(),
        messages_before + 1,
        "one Stop records exactly one stopped message"
    );
    let mut consumed_reasons = Vec::new();
    while let Ok(payload) = delta_events.try_recv() {
        match serde_json::from_str::<DeltaEvent>(&payload) {
            Ok(DeltaEvent::DelegationWaitConsumed { reason, .. }) => {
                consumed_reasons.push(format!("{reason:?}"))
            }
            Ok(DeltaEvent::TestRunWaitConsumed { reason, .. }) => {
                consumed_reasons.push(format!("{reason:?}"))
            }
            _ => {}
        }
    }
    consumed_reasons.sort();
    assert_eq!(
        consumed_reasons,
        vec![
            "ParentSessionStopped".to_owned(),
            "SessionStopped".to_owned()
        ]
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn stop_on_an_idle_waiting_session_restores_everything_when_its_commit_fails() {
    let mut state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);
    let baseline_waits = vec![
        seeded_delegation_wait("wait-other-parent", "session-other-parent"),
        seeded_delegation_wait("wait-stopped-first", &session_id),
        seeded_delegation_wait("wait-stopped-second", &session_id),
    ];
    let baseline_run_waits = vec![
        test_run_wait_record("run-wait-stopped", &session_id),
        test_run_wait_record("run-wait-other", "session-other-parent"),
    ];
    let baseline_record = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        *inner.delegation_waits = baseline_waits.clone();
        *inner.test_run_waits = baseline_run_waits.clone();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_seeded_prompt(record, "from-workflow", QueuedPromptSource::Orchestrator);
        queue_seeded_prompt(record, "from-user", QueuedPromptSource::User);
        let baseline_record = record.clone();
        state.commit_locked(&mut inner).unwrap();
        baseline_record
    };

    let failing_persistence_path =
        test_temp_dir().join(format!("termal-idle-stop-rollback-{}", Uuid::new_v4()));
    fs::create_dir_all(&failing_persistence_path)
        .expect("failing persistence directory should exist");
    state.shutdown_persist_blocking();
    state.persistence_path = Arc::new(failing_persistence_path.clone());
    let mut delta_events = state.subscribe_delta_events();

    let error = match state.request_stop_session(&session_id) {
        Ok(_) => panic!("a persistence failure should reject the Stop"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        error
            .message
            .contains("failed to persist the stopped waits"),
        "{}",
        error.message
    );
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        assert_eq!(
            inner.delegation_waits, baseline_waits,
            "a failed Stop commit restores every delegation wait in its order"
        );
        assert_eq!(
            inner.test_run_waits, baseline_run_waits,
            "and every run wait in its order"
        );
    }
    let record = session_record(&state, &session_id);
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(!record.orchestrator_auto_dispatch_blocked);
    assert!(!record.engram.operator_paused);
    assert!(!record.session.queue_paused);
    assert_eq!(record.session.preview, baseline_record.session.preview);
    assert_eq!(
        record.session.messages.len(),
        baseline_record.session.messages.len(),
        "no stopped message survives a failed commit"
    );
    let queued_ids = |record: &SessionRecord| {
        record
            .queued_prompts
            .iter()
            .map(|queued| queued.pending_prompt.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        queued_ids(&record),
        queued_ids(&baseline_record),
        "the dropped continuation comes back, in its place"
    );
    assert_eq!(record.queued_prompts.len(), 2);
    assert!(
        matches!(
            delta_events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "nothing is published for an uncommitted Stop"
    );

    remove_test_directory(failing_persistence_path);
}
