//! Deterministic lock-ownership, equality, revision-cut, and SSE-order tests
//! for off-lock synchronous action responses and the subscriber-guarded
//! stopped-mailbox SSE fallback.

use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;

struct LockAwareProjectionObserver {
    under_lock: Arc<AtomicUsize>,
    off_lock: Arc<AtomicUsize>,
}

impl LockAwareProjectionObserver {
    fn install(state: &AppState) -> Self {
        let under_lock = Arc::new(AtomicUsize::new(0));
        let off_lock = Arc::new(AtomicUsize::new(0));
        let state = state.clone();
        let under_lock_hook = under_lock.clone();
        let off_lock_hook = off_lock.clone();
        TEST_BEFORE_STATE_SNAPSHOT_PROJECT.with(|hook| {
            assert!(
                hook.borrow().is_none(),
                "projection observer already installed on this thread"
            );
            *hook.borrow_mut() = Some(Box::new(move || {
                if state.inner.is_not_held_by_current_thread_for_test() {
                    off_lock_hook.fetch_add(1, Ordering::SeqCst);
                } else {
                    under_lock_hook.fetch_add(1, Ordering::SeqCst);
                }
            }));
        });
        Self {
            under_lock,
            off_lock,
        }
    }

    fn take_counts(&self) -> (usize, usize) {
        (
            self.under_lock.swap(0, Ordering::SeqCst),
            self.off_lock.swap(0, Ordering::SeqCst),
        )
    }
}

impl Drop for LockAwareProjectionObserver {
    fn drop(&mut self) {
        TEST_BEFORE_STATE_SNAPSHOT_PROJECT.with(|hook| {
            hook.borrow_mut().take();
        });
    }
}

fn assert_state_matches_snapshot_from_inner(
    state: &AppState,
    observer: &LockAwareProjectionObserver,
    response: &StateResponse,
    label: &str,
) {
    let baseline = {
        let inner = state.inner.lock().unwrap();
        state.snapshot_from_inner(&inner)
    };
    let (baseline_under, baseline_off) = observer.take_counts();
    assert_eq!(
        (baseline_under, baseline_off),
        (1, 0),
        "{label}: positive control must observe snapshot_from_inner under StateInner"
    );
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        serde_json::to_value(&baseline).unwrap(),
        "{label}: off-lock materialized StateResponse must equal snapshot_from_inner"
    );
}

#[test]
fn stopped_mailbox_fallback_skips_projection_without_subscribers_and_preserves_sse_order_with_subscribers()
 {
    let (mut state, _session, mailbox) = cached_state();
    state.state_broadcast_worker = Some(Arc::new(StateBroadcastWorker::start(state.clone())));
    state.shutdown_state_broadcast_blocking();
    assert!(mailbox.is_stopped());

    let observer = LockAwareProjectionObserver::install(&state);

    // 1. Stopped mailbox with zero SSE subscribers: neither full cut nor
    // local-UI cut projects under StateInner.
    let _rev_no_sub = metadata_commit(&state);
    {
        let inner = state.inner.lock().unwrap();
        state.publish_local_ui_state_locked(&inner);
    }
    assert_eq!(
        observer.take_counts(),
        (0, 0),
        "stopped-mailbox fallback with no active SSE subscribers must perform zero projections"
    );

    // 2. Absent mailbox with zero SSE subscribers also performs zero projections.
    state.state_broadcast_mailbox = None;
    let _rev_no_mailbox = metadata_commit(&state);
    {
        let inner = state.inner.lock().unwrap();
        state.publish_local_ui_state_locked(&inner);
    }
    assert_eq!(
        observer.take_counts(),
        (0, 0),
        "absent-mailbox fallback with no active SSE subscribers must perform zero projections"
    );

    // Restore stopped mailbox for subscriber-guarded checks.
    state.state_broadcast_mailbox = Some(mailbox);

    // 3. Native-only subscriber without UI subscriber: local-UI-only skips
    // projection, while a native-relevant commit still emits NativeSseStreamEvent::State.
    state
        .state_broadcast_senders
        .native_only_subscribers
        .fetch_add(1, Ordering::SeqCst);
    let mut native_rx = state.subscribe_native_stream_events();
    {
        let inner = state.inner.lock().unwrap();
        state.publish_local_ui_state_locked(&inner);
    }
    assert_eq!(
        observer.take_counts(),
        (0, 0),
        "local-UI-only fallback must skip projection when only native-only subscribers exist"
    );
    let native_rev = metadata_commit(&state);
    assert_eq!(
        observer.take_counts(),
        (1, 0),
        "stopped-mailbox fallback projects when native-only subscriber demand is active"
    );
    match native_rx.try_recv().unwrap() {
        NativeSseStreamEvent::State(payload) => {
            let parsed: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(parsed["revision"].as_u64(), Some(native_rev));
        }
        other => panic!("expected native state snapshot, got {other:?}"),
    }
    drop(native_rx);
    state
        .state_broadcast_senders
        .native_only_subscribers
        .fetch_sub(1, Ordering::SeqCst);

    // 4. UI subscriber attached: both full and local-UI stopped fallbacks emit
    // full state snapshots in exact revision order matching snapshot_from_inner.
    let mut stream = state.subscribe_stream_events();
    let rev_a = metadata_commit(&state);
    let rev_b = {
        let mut inner = state.inner.lock().unwrap();
        inner.revision += 1;
        state.publish_local_ui_state_locked(&inner);
        inner.revision
    };
    assert_eq!(observer.take_counts(), (2, 0));
    let expected_b = {
        let inner = state.inner.lock().unwrap();
        state.snapshot_from_inner(&inner)
    };
    let _ = observer.take_counts();

    let first_payload = match stream.try_recv().unwrap() {
        SseStreamEvent::State(payload) => serde_json::from_str::<StateResponse>(&payload).unwrap(),
        other => panic!("expected first fallback State event, got {other:?}"),
    };
    let second_payload = match stream.try_recv().unwrap() {
        SseStreamEvent::State(payload) => serde_json::from_str::<StateResponse>(&payload).unwrap(),
        other => panic!("expected second fallback State event, got {other:?}"),
    };
    assert_eq!(first_payload.revision, rev_a);
    assert_eq!(second_payload.revision, rev_b);
    assert_eq!(
        serde_json::to_value(&second_payload).unwrap(),
        serde_json::to_value(&expected_b).unwrap()
    );
}

#[test]
fn synchronous_action_responses_materialize_off_lock_and_match_snapshot_from_inner() {
    let (state, session_id, mailbox) = cached_state();
    let observer = LockAwareProjectionObserver::install(&state);
    let temp_root = TestTempRoot::create("off-lock-action-project");
    let project_root = temp_root.path().to_string_lossy().into_owned();

    // 1. create_project (new + idempotent re-create)
    let created_project = state
        .create_project(CreateProjectRequest {
            name: Some("Action Project".to_owned()),
            root_path: project_root.clone(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &created_project.state,
        "create_project(new)",
    );
    let project_id = created_project.project_id;

    let recreated_project = state
        .create_project(CreateProjectRequest {
            name: Some("Action Project".to_owned()),
            root_path: project_root.clone(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &recreated_project.state,
        "create_project(existing)",
    );

    // 2. update_project_environment
    let mut env_map = BTreeMap::new();
    env_map.insert("APP_TEST_ENV".to_owned(), "1".to_owned());
    let env_state = state
        .update_project_environment(&project_id, ProjectEnvironment(env_map))
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &env_state,
        "update_project_environment",
    );

    // 3. update_engram_host_settings (mutated + unchanged)
    let host_settings_req = UpdateEngramHostSettingsRequest {
        developer_name: "tester".to_owned(),
        binary_path: String::new(),
        home: String::new(),
    };
    let host_mutated = state
        .update_engram_host_settings(UpdateEngramHostSettingsRequest {
            developer_name: host_settings_req.developer_name.clone(),
            binary_path: host_settings_req.binary_path.clone(),
            home: host_settings_req.home.clone(),
        })
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &host_mutated,
        "update_engram_host_settings(mutated)",
    );

    let host_unchanged = state
        .update_engram_host_settings(host_settings_req)
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &host_unchanged,
        "update_engram_host_settings(unchanged)",
    );

    // 4. update_app_settings
    let app_settings_req: UpdateAppSettingsRequest = serde_json::from_value(json!({
        "defaultCodexModel": "gpt-5.4"
    }))
    .unwrap();
    let app_settings_state = state.update_app_settings(app_settings_req).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &app_settings_state,
        "update_app_settings",
    );

    // 5. update_acceptance_defaults
    {
        let mut inner = state.inner.lock().unwrap();
        let project = inner
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .unwrap();
        project.engram = Some(EngramProjectSettings {
            enabled: true,
            execution_observability: false,
            binary_path: None,
            home: None,
            authority_store_key: None,
            deadline_ms: None,
            acceptance_evaluation: None,
        });
    }
    let acceptance_state = state
        .update_acceptance_defaults(
            &project_id,
            AcceptanceEvaluatorDefaults {
                default_mode: Some(AcceptanceEvaluationMode::IndependentSession),
                evaluator_agent: Some(Agent::Claude),
                evaluator_model: Some("test-model".to_owned()),
            },
        )
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &acceptance_state,
        "update_acceptance_defaults",
    );

    // 6. update_session_settings
    let settings_req: UpdateSessionSettingsRequest = serde_json::from_value(json!({
        "name": "Renamed Off-Lock"
    }))
    .unwrap();
    let session_settings_state = state
        .update_session_settings(&session_id, settings_req)
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &session_settings_state,
        "update_session_settings",
    );

    // 7. stop_idle_waiting_session + SSE ordering (snapshot cut then delta at same revision)
    mailbox.take_pending_for_test();
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "delegation-wait-off-lock".to_owned(),
            parent_session_id: session_id.clone(),
            title: Some("Pending wait".to_owned()),
            mode: DelegationWaitMode::All,
            delegation_ids: vec!["delegation-1".to_owned()],
            created_at: stamp_now(),
        });
    }
    let stopped_wait_state = state
        .stop_idle_waiting_session(&session_id)
        .unwrap()
        .expect("idle waiting session must stop");
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &stopped_wait_state,
        "stop_idle_waiting_session",
    );
    let queued_work = mailbox.take_pending_for_test();
    assert!(
        matches!(
            queued_work.first(),
            Some(StateBroadcastWork::ImmutableSnapshot(snapshot))
                if snapshot.header.revision == stopped_wait_state.revision
        ),
        "commit snapshot cut must precede stop deltas at the same revision"
    );
    assert!(
        queued_work.iter().skip(1).any(|work| matches!(
            work,
            StateBroadcastWork::Delta(DeltaEvent::MessageCreated { revision, .. })
                if *revision == stopped_wait_state.revision
        )),
        "stop message delta must follow the commit snapshot at the same revision"
    );

    // 8. begin_requested_stop_session (capacity retry stopped, active -> stopping, already stopping)
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.session.status = SessionStatus::Idle;
        record.provider_capacity_retry = Some(ProviderCapacityRetry {
            nonce: "cap-nonce".to_owned(),
            server_instance: state.server_instance_id.clone(),
            runtime_id: "runtime-1".to_owned(),
            generation: 1,
            stop_generation: 0,
            pause_epoch: 0,
            settings: String::new(),
            attempts: 1,
            due_at: None,
            recovering: false,
            dispatched: false,
            original_preview: String::new(),
            saved: true,
            fence: None,
        });
    }
    let stop_options = StopSessionOptions {
        dispatch_queued_prompts_on_success: false,
        pause_automatic_resumes_on_success: true,
        orchestrator_stop_instance_id: None,
    };
    let (cap_stop_state, cap_claim) = state
        .begin_requested_stop_session(&session_id, &stop_options)
        .unwrap();
    assert!(cap_claim.is_none());
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &cap_stop_state,
        "begin_requested_stop_session(capacity)",
    );

    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.session.status = SessionStatus::Active;
    }
    let (active_stop_state, active_claim) = state
        .begin_requested_stop_session(&session_id, &stop_options)
        .unwrap();
    assert!(active_claim.is_some());
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &active_stop_state,
        "begin_requested_stop_session(active)",
    );

    let (already_stopping_state, second_claim) = state
        .begin_requested_stop_session(&session_id, &stop_options)
        .unwrap();
    assert!(second_claim.is_none());
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &already_stopping_state,
        "begin_requested_stop_session(already_stopping)",
    );

    // Reset session back to Idle before orchestrator lifecycle tests.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&session_id).unwrap();
        record.session.status = SessionStatus::Idle;
        record.runtime_stop_in_progress = false;
    }

    // 9. create / pause / resume / stop orchestrator instance
    let template = OrchestratorTemplateDraft {
        name: "Off-Lock Template".to_owned(),
        description: String::new(),
        project_id: Some(project_id.clone()),
        sessions: vec![OrchestratorSessionTemplate {
            id: "worker".to_owned(),
            name: "Worker".to_owned(),
            agent: Agent::Codex,
            model: Some("gpt-5.4".to_owned()),
            instructions: String::new(),
            auto_approve: true,
            input_mode: OrchestratorSessionInputMode::Queue,
            position: OrchestratorNodePosition { x: 0.0, y: 0.0 },
        }],
        transitions: Vec::new(),
    };
    let created_orch = state
        .create_orchestrator_instance(CreateOrchestratorInstanceRequest {
            template_id: "off-lock-template".to_owned(),
            project_id: Some(project_id.clone()),
            template: Some(template),
        })
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &created_orch.state,
        "create_orchestrator_instance",
    );
    let orch_id = created_orch.orchestrator.id;

    mailbox.take_pending_for_test();
    let paused_orch = state.pause_orchestrator_instance(&orch_id).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &paused_orch,
        "pause_orchestrator_instance",
    );
    assert!(
        mailbox.take_pending_for_test().iter().any(|work| matches!(
            work,
            StateBroadcastWork::Delta(DeltaEvent::OrchestratorsUpdated { revision, .. })
                if *revision == paused_orch.revision
        )),
        "pause_orchestrator_instance must emit OrchestratorsUpdated at the response revision"
    );

    mailbox.take_pending_for_test();
    let resumed_orch = state.resume_orchestrator_instance(&orch_id).unwrap();
    // Crucially proves both zero under-lock projections AND only 1 off-lock
    // materialization (the discarded intermediate snapshot before transition
    // resumption is completely gone).
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &resumed_orch,
        "resume_orchestrator_instance",
    );
    assert!(
        mailbox.take_pending_for_test().iter().any(|work| matches!(
            work,
            StateBroadcastWork::Delta(DeltaEvent::OrchestratorsUpdated { revision, .. })
                if *revision == resumed_orch.revision
        )),
        "resume_orchestrator_instance must emit OrchestratorsUpdated at the committed revision"
    );

    mailbox.take_pending_for_test();
    let stopped_orch = state.stop_orchestrator_instance(&orch_id).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &stopped_orch,
        "stop_orchestrator_instance",
    );
    assert!(
        mailbox.take_pending_for_test().iter().any(|work| matches!(
            work,
            StateBroadcastWork::Delta(DeltaEvent::OrchestratorsUpdated { revision, .. })
                if *revision == stopped_orch.revision
        )),
        "stop_orchestrator_instance must emit OrchestratorsUpdated at the response revision"
    );
}

#[test]
fn off_lock_action_response_preserves_committed_revision_cut_across_concurrent_mutation() {
    let (state, session_id, _mailbox) = cached_state();
    let temp_root = TestTempRoot::create("off-lock-cut-order");
    let project_id = state
        .create_project(CreateProjectRequest {
            name: Some("Cut Order Project".to_owned()),
            root_path: temp_root.path().to_string_lossy().into_owned(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap()
        .project_id;
    let baseline_revision = state.inner.lock().unwrap().revision;
    let original_name = {
        let inner = state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&session_id).unwrap()]
            .session
            .name
            .clone()
    };

    // During off-lock materialize(), reacquire StateInner (which would deadlock
    // if the action still held the mutex) and commit a later revision.
    let hook_state = state.clone();
    let hook_session_id = session_id.clone();
    let later_revision = Arc::new(AtomicU64::new(0));
    let later_revision_hook = later_revision.clone();
    let triggered = Arc::new(AtomicBool::new(false));
    let triggered_hook = triggered.clone();
    struct ResetProjectionHook;
    impl Drop for ResetProjectionHook {
        fn drop(&mut self) {
            TEST_BEFORE_STATE_SNAPSHOT_PROJECT.with(|hook| {
                hook.borrow_mut().take();
            });
        }
    }
    let _reset = ResetProjectionHook;
    TEST_BEFORE_STATE_SNAPSHOT_PROJECT.with(|hook| {
        assert!(hook.borrow().is_none());
        *hook.borrow_mut() = Some(Box::new(move || {
            if triggered_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            assert!(
                hook_state.inner.is_not_held_by_current_thread_for_test(),
                "action response materialization must run after StateInner release"
            );
            let mut inner = hook_state.inner.lock().unwrap();
            inner.session_mut(&hook_session_id).unwrap().session.name =
                "Mutated After Action Cut".to_owned();
            let next_rev = hook_state.commit_locked(&mut inner).unwrap();
            later_revision_hook.store(next_rev, Ordering::SeqCst);
        }));
    });

    let mut env_map = BTreeMap::new();
    env_map.insert("CUT_CHECK".to_owned(), "before-concurrent-edit".to_owned());
    let response = state
        .update_project_environment(&project_id, ProjectEnvironment(env_map))
        .unwrap();
    drop(_reset);

    let concurrent_rev = later_revision.load(Ordering::SeqCst);
    assert_eq!(response.revision, baseline_revision + 1);
    assert_eq!(concurrent_rev, baseline_revision + 2);
    assert_eq!(
        response
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .unwrap()
            .name,
        original_name,
        "action response must reflect its own committed cut, not a later concurrent commit"
    );
    let latest = state.snapshot();
    assert_eq!(latest.revision, concurrent_rev);
    assert_eq!(
        latest
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .unwrap()
            .name,
        "Mutated After Action Cut"
    );
}

#[test]
fn codex_thread_and_remote_proxy_actions_materialize_off_lock_and_match_snapshot_from_inner() {
    let (state, session_id, _mailbox) = cached_state();
    let observer = LockAwareProjectionObserver::install(&state);
    state
        .set_external_session_id(&session_id, "thread-off-lock".to_owned())
        .unwrap();
    let _ = observer.take_counts();

    let (runtime, input_rx, _process) = test_shared_codex_runtime("shared-codex-off-lock");
    install_single_wire_codex_fixture(&state, Some(runtime));

    let responder = std::thread::spawn(move || {
        for expected_method in [
            "thread/archive",
            "thread/unarchive",
            "thread/compact/start",
            "thread/rollback",
        ] {
            let command = recv_within_guard(&input_rx, "Codex thread action command")
                .expect("Codex thread action command should arrive");
            match command {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, expected_method);
                    let payload = if method == "thread/rollback" {
                        json!({ "thread": { "id": "thread-off-lock", "preview": "Rolled back" } })
                    } else {
                        json!({})
                    };
                    let _ = response_tx.send(Ok(payload));
                }
                _ => panic!("expected shared Codex JSON-RPC request"),
            }
        }
    });

    let archived = state.archive_codex_thread(&session_id).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(&state, &observer, &archived, "archive_codex_thread");

    let unarchived = state.unarchive_codex_thread(&session_id).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &unarchived,
        "unarchive_codex_thread",
    );

    let compacted = state.compact_codex_thread(&session_id).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(&state, &observer, &compacted, "compact_codex_thread");

    let rolled_back = state.rollback_codex_thread(&session_id, 1).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &rolled_back,
        "rollback_codex_thread",
    );

    responder.join().unwrap();

    // Remote proxy actions: create_remote_project_proxy (new + existing),
    // proxy_remote_orchestrator_state_action, and proxy_remote_kill_session.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let remote = RemoteConfig {
        id: "remote-off-lock".to_owned(),
        name: "Remote Off-Lock".to_owned(),
        transport: RemoteTransport::Ssh,
        host: Some("remote.example".to_owned()),
        port: None,
        user: Some("tester".to_owned()),
        enabled: true,
    };
    let publication = {
        let mut inner = state.inner.lock().unwrap();
        inner.preferences.remotes.push(remote.clone());
        let remotes = inner.preferences.remotes.clone();
        state.remote_registry.publish_configs(&remotes)
    };
    let _ = state.remote_registry.finish_config_publication(publication);
    state.remote_registry.connections.lock().unwrap().insert(
        remote.id.clone(),
        Arc::new(RemoteConnection {
            config: remote.clone(),
            authority_generation: 0,
            retired: AtomicBool::new(false),
            state_continuity_generation: AtomicU64::new(1),
            forwarded_port: port,
            process: Mutex::new(None),
            event_bridge_started: AtomicBool::new(false),
            event_bridge_shutdown: AtomicBool::new(false),
            event_stream_status: AtomicU8::new(0),
        }),
    );

    let remote_state_template = {
        let inner = state.inner.lock().unwrap();
        state.snapshot_from_inner(&inner)
    };
    let _ = observer.take_counts();

    let server = std::thread::spawn(move || {
        let mut action_index = 0usize;
        while action_index < 3 {
            let mut stream = accept_test_connection(&listener, "remote off-lock test listener");
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let bytes_read = stream.read(&mut chunk).expect("request should read");
                assert!(bytes_read > 0, "request closed before headers completed");
                buffer.extend_from_slice(&chunk[..bytes_read]);
                if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    break end;
                }
            };
            let request_head = String::from_utf8_lossy(&buffer[..header_end]);
            let request_line = request_head.lines().next().unwrap_or("");
            if request_line.starts_with("GET /api/health ") {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 53\r\n\r\n{\"ok\":true,\"serverInstanceId\":\"remote-test-instance\"}",
                    )
                    .expect("health response should write");
                continue;
            }
            let body = match action_index {
                0 => {
                    let mut st = remote_state_template.clone();
                    st.revision = 10;
                    serde_json::to_string(&CreateProjectResponse {
                        project_id: "remote-proj-1".to_owned(),
                        state: st,
                    })
                    .unwrap()
                }
                1 => {
                    let mut st = remote_state_template.clone();
                    st.revision = 11;
                    serde_json::to_string(&st).unwrap()
                }
                _ => {
                    let mut st = remote_state_template.clone();
                    st.revision = 12;
                    serde_json::to_string(&st).unwrap()
                }
            };
            action_index += 1;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });

    let remote_project_new = state
        .create_project(CreateProjectRequest {
            name: Some("Remote Off-Lock Project".to_owned()),
            root_path: "/remote/off-lock".to_owned(),
            remote_id: remote.id.clone(),
        })
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &remote_project_new.state,
        "create_remote_project_proxy(new)",
    );

    let remote_project_existing = state
        .create_project(CreateProjectRequest {
            name: Some("Remote Off-Lock Project".to_owned()),
            root_path: "/remote/off-lock".to_owned(),
            remote_id: remote.id.clone(),
        })
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &remote_project_existing.state,
        "create_remote_project_proxy(existing)",
    );

    let remote_orch_state = state
        .proxy_remote_orchestrator_state_action(
            RemoteOrchestratorTarget {
                local_instance_id: "local-orch-1".to_owned(),
                remote_orchestrator_id: "remote-orch-1".to_owned(),
                remote: remote.clone(),
            },
            "pause",
        )
        .unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &remote_orch_state,
        "proxy_remote_orchestrator_state_action",
    );

    let proxy_session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Remote Proxy Session".to_owned()),
            "/remote/off-lock".to_owned(),
            Some(remote_project_new.project_id.clone()),
            None,
        );
        let idx = inner.find_session_index(&created.session.id).unwrap();
        inner.sessions[idx].remote_id = Some(remote.id.clone());
        inner.sessions[idx].remote_session_id = Some("remote-sess-1".to_owned());
        created.session.id
    };
    let killed_remote_state = state.proxy_remote_kill_session(&proxy_session_id).unwrap();
    assert_eq!(observer.take_counts(), (0, 1));
    assert_state_matches_snapshot_from_inner(
        &state,
        &observer,
        &killed_remote_state,
        "proxy_remote_kill_session",
    );

    server.join().unwrap();
}
