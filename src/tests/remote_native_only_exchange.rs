//! Deterministic two-host tests for native-only host-to-host session exchange,
//! local UI proxy visibility, bidirectional quiescence, older unupgraded peer
//! compatibility, independent UI/native output-budget handling, replay-cache
//! isolation, and SQLite recovery of pre-existing reflected duplicate proxies.

use super::remote::remote_text_message;
use super::*;

fn create_local_native_session(state: &AppState, name: &str) -> String {
    state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some(name.to_owned()),
            agent: Some(Agent::Gemini),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: None,
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: None,
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .expect("native session should be created")
        .session_id
}

struct ShutdownAppStateOnDrop<'a>(&'a AppState);

impl Drop for ShutdownAppStateOnDrop<'_> {
    fn drop(&mut self) {
        // Avoid double-panicking if a test panicked while holding `StateInner`
        // (a poisoned lock would otherwise panic inside `shutdown_persist_blocking`
        // during unwind and abort the test binary).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.0.shutdown_persist_blocking();
        }));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.0.shutdown_state_broadcast_blocking();
        }));
    }
}

async fn get_state_response(app: &Router, uri: &str) -> StateResponse {
    let response = request_response(
        app,
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("state request should build"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("state response body should read");
    serde_json::from_slice(&body).expect("state response should deserialize")
}

async fn open_sse_stream_with_initial(
    app: &Router,
    uri: &str,
) -> (
    std::pin::Pin<Box<axum::body::BodyDataStream>>,
    StateResponse,
) {
    let response = request_response(
        app,
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("SSE request should build"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    let state: StateResponse =
        serde_json::from_str(&data).expect("initial SSE state event should deserialize");
    (body, state)
}

fn sse_chunk_is_keepalive_or_heartbeat(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed
        .lines()
        .all(|line| line.trim_start().starts_with(':'))
    {
        return true;
    }
    let (name, _) = parse_sse_event(text);
    name == "heartbeat"
}

fn assert_no_ready_sse_event<S>(body: &mut std::pin::Pin<Box<S>>, context: &str)
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    loop {
        match body.as_mut().poll_next(&mut cx) {
            std::task::Poll::Pending => return,
            std::task::Poll::Ready(Some(Ok(bytes))) => {
                let text = String::from_utf8_lossy(&bytes);
                if sse_chunk_is_keepalive_or_heartbeat(&text) {
                    continue;
                }
                panic!("{context}: expected no ready SSE frame, got {text:?}");
            }
            std::task::Poll::Ready(other) => panic!(
                "{context}: expected no ready SSE frame, got {:?}",
                other.map(|chunk| chunk.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
            ),
        }
    }
}

fn ssh_remote_config(id: &str, name: &str, host: &str) -> RemoteConfig {
    RemoteConfig {
        id: id.to_owned(),
        name: name.to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some(host.to_owned()),
        port: Some(22),
        user: Some("operator".to_owned()),
    }
}

fn sample_test_run_card_snapshot(run_id: &str) -> TestRunCardSnapshot {
    TestRunCardSnapshot {
        run_id: run_id.to_owned(),
        worktree: "fixture".to_owned(),
        run_dir: "fixture".to_owned(),
        preset: TestRunPreset::Focused,
        detached: Some(false),
        state: TestRunState::Running,
        unknown_reason: None,
        interrupted: false,
        current_stage: None,
        started_at: None,
        ended_at: None,
        exit_code: None,
        stages: Vec::new(),
        stages_omitted: 0,
        error: None,
        error_truncated: false,
        failure: None,
        command: None,
        command_truncated: false,
    }
}

fn sample_marker(id: &str, session_id: &str, message_id: &str) -> ConversationMarker {
    ConversationMarker {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
        kind: ConversationMarkerKind::Checkpoint,
        name: "Preserved marker".to_owned(),
        body: Some("Important checkpoint".to_owned()),
        color: "#3b82f6".to_owned(),
        message_id: message_id.to_owned(),
        message_index_hint: 0,
        end_message_id: None,
        end_message_index_hint: None,
        created_at: "2026-12-08 03:00:00".to_owned(),
        updated_at: "2026-12-08 03:00:00".to_owned(),
        created_by: ConversationMarkerAuthor::User,
    }
}

fn sqlite_session_ids(sqlite_path: &std::path::Path) -> HashSet<String> {
    let conn = open_sqlite_state_read_connection(sqlite_path)
        .expect("sqlite state read connection should open");
    let mut stmt = conn
        .prepare("SELECT id FROM sessions")
        .expect("sessions query should prepare");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("sessions query should execute")
        .map(|row| row.expect("session id row should decode"))
        .collect()
}

fn fence_session_row_persisted(state: &AppState, session_id: &str) {
    let stamp = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .expect("fenced session should exist");
        PersistSessionWriteStamp::capture(&inner.sessions[index])
    };
    let clock = EngramBudgetClock::scripted();
    let (fence, waiter) = PersistFence::new_with_clock(
        PersistFenceTarget::HumanPromptRow {
            session_id: session_id.to_owned(),
            minimum: stamp,
        },
        clock.now() + Duration::from_secs(30),
        clock,
    );
    state
        .persist_tx
        .send(PersistRequest::Fence(Box::new(fence)))
        .expect("persist fence should send");
    waiter.wait().expect("persist fence should settle cleanly");
}

/// Pins the bidirectional two-host exchange contract:
/// - each host advertises only its native sessions (`remoteId == null`) on
///   `/api/state?nativeOnly=1` and `/api/events?nativeOnly=1` (snapshots,
///   updates, and lag recovery);
/// - each host's own Sessions UI (`/api/state`, `/api/events`, and
///   `/api/events?stateDiff=1`) still sees both local sessions and remote
///   proxies;
/// - applying inbound snapshots or `OrchestratorsUpdated` deltas updates local
///   UI without echoing a new `nativeOnly=1` publication back to the peer, so
///   bidirectional peer streams reach quiescence with zero reflection loops.
#[tokio::test]
async fn two_host_exchange_advertises_only_native_sessions_and_preserves_local_ui_visibility() {
    let central = test_app_state();
    let mac = test_app_state();
    let central_app = app_router(central.clone());
    let mac_app = app_router(mac.clone());

    let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
    let central_remote = ssh_remote_config("central", "Central", "central.example.invalid");
    create_test_remote_project(
        &central,
        &mac_remote,
        "/mac/repo",
        "TermAl on Mac",
        "mac-project-1",
    );
    create_test_remote_project(
        &mac,
        &central_remote,
        "C:/repo",
        "TermAl on Central",
        "central-project-1",
    );

    let central_native_id = create_local_native_session(&central, "Central::Coord");
    let mac_native_id = create_local_native_session(&mac, "Gemini::FeedBuilder");

    let (mut central_ui_sse, central_ui_initial) =
        open_sse_stream_with_initial(&central_app, "/api/events").await;
    let (mut central_diff_sse, _) =
        open_sse_stream_with_initial(&central_app, "/api/events?stateDiff=1").await;
    let (mut central_peer_sse, central_peer_initial) =
        open_sse_stream_with_initial(&central_app, "/api/events?nativeOnly=1").await;
    let (mut mac_ui_sse, mac_ui_initial) =
        open_sse_stream_with_initial(&mac_app, "/api/events").await;
    let (mut mac_peer_sse, mac_peer_initial) =
        open_sse_stream_with_initial(&mac_app, "/api/events?nativeOnly=1").await;

    assert!(
        central_ui_initial
            .sessions
            .iter()
            .any(|session| session.id == central_native_id && session.remote_id.is_none())
    );
    assert!(
        central_peer_initial
            .sessions
            .iter()
            .all(|session| session.remote_id.is_none())
    );
    assert!(
        mac_ui_initial
            .sessions
            .iter()
            .any(|session| session.id == mac_native_id && session.remote_id.is_none())
    );
    assert!(
        mac_peer_initial
            .sessions
            .iter()
            .all(|session| session.remote_id.is_none())
    );

    // Step 1: Mac creates a second native session -> reaches both Mac UI and
    // Mac's native-only peer SSE stream. Central mirrors it via remote delta.
    let mac_second_native_id = create_local_native_session(&mac, "Gemini::FeedBuilder");

    let (mac_ui_event, mac_ui_payload) = parse_sse_event(&next_sse_event(&mut mac_ui_sse).await);
    assert_eq!(mac_ui_event, "delta");
    let (mac_peer_event, mac_peer_payload) =
        parse_sse_event(&next_sse_event(&mut mac_peer_sse).await);
    assert_eq!(mac_peer_event, "delta");
    assert_eq!(mac_ui_payload, mac_peer_payload);

    dispatch_remote_event(&central, &mac_remote.id, "delta", &[mac_peer_payload])
        .expect("Central should localize Mac's native SessionCreated delta");

    let central_proxy_id = {
        let inner = central.inner.lock().expect("central mutex poisoned");
        let index = inner
            .find_remote_session_index(&mac_remote.id, &mac_second_native_id)
            .expect("Central should have one proxy for Mac's native session");
        inner.sessions[index].session.id.clone()
    };

    // Both Central's legacy UI stream AND its `?stateDiff=1` UI stream receive
    // the new remote proxy delta, while Central's `nativeOnly=1` peer stream
    // emits nothing back to Mac.
    for ui_stream in [&mut central_ui_sse, &mut central_diff_sse] {
        let (ui_event, ui_payload) = parse_sse_event(&next_sse_event(ui_stream).await);
        assert_eq!(ui_event, "delta");
        let ui_delta: DeltaEvent =
            serde_json::from_str(&ui_payload).expect("Central UI delta should decode");
        assert!(matches!(
            ui_delta,
            DeltaEvent::SessionCreated {
                ref session_id,
                ref session,
                ..
            } if session_id == &central_proxy_id && session.remote_id.as_deref() == Some("macbookpro")
        ));
    }
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "Central nativeOnly=1 stream must not emit SessionCreated for a remote proxy",
    );

    // Step 2: Mac emits real production message + streaming text deltas on its
    // native session -> Central updates its proxy and publishes to Central UI
    // streams only, never reflecting them on Central's nativeOnly=1 stream.
    mac.push_message(
        &mac_second_native_id,
        remote_text_message("mac-msg-1", "Hello"),
    )
    .expect("Mac push_message should succeed");
    let _ = next_sse_event(&mut mac_ui_sse).await;
    let (mac_msg_event, mac_msg_payload) =
        parse_sse_event(&next_sse_event(&mut mac_peer_sse).await);
    assert_eq!(mac_msg_event, "delta");
    dispatch_remote_event(&central, &mac_remote.id, "delta", &[mac_msg_payload])
        .expect("Central should apply Mac MessageCreated delta");

    for ui_stream in [&mut central_ui_sse, &mut central_diff_sse] {
        let (msg_event, msg_payload) = parse_sse_event(&next_sse_event(ui_stream).await);
        assert_eq!(msg_event, "delta");
        let msg_delta: DeltaEvent =
            serde_json::from_str(&msg_payload).expect("Central UI message delta");
        assert!(matches!(
            msg_delta,
            DeltaEvent::MessageCreated { ref session_id, .. } if session_id == &central_proxy_id
        ));
    }
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "Central nativeOnly=1 stream must not emit MessageCreated for a remote proxy",
    );

    mac.append_text_delta(&mac_second_native_id, "mac-msg-1", " world")
        .expect("Mac append_text_delta should succeed");
    let _ = next_sse_event(&mut mac_ui_sse).await;
    let (mac_text_event, mac_text_payload) =
        parse_sse_event(&next_sse_event(&mut mac_peer_sse).await);
    assert_eq!(mac_text_event, "delta");
    dispatch_remote_event(&central, &mac_remote.id, "delta", &[mac_text_payload])
        .expect("Central should apply Mac TextDelta");
    for ui_stream in [&mut central_ui_sse, &mut central_diff_sse] {
        let (text_event, text_payload) = parse_sse_event(&next_sse_event(ui_stream).await);
        assert_eq!(text_event, "delta");
        let text_delta: DeltaEvent =
            serde_json::from_str(&text_payload).expect("Central UI text delta");
        assert!(matches!(
            text_delta,
            DeltaEvent::TextDelta { ref session_id, ref delta, .. }
                if session_id == &central_proxy_id && delta == " world"
        ));
    }
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "Central nativeOnly=1 stream must not emit TextDelta for a remote proxy",
    );

    // Step 3: HTTP `/api/state` vs `/api/state?nativeOnly=1` on Central.
    let central_ui_state = get_state_response(&central_app, "/api/state").await;
    assert!(
        central_ui_state.sessions.iter().any(|session| {
            session.id == central_proxy_id && session.remote_id.as_deref() == Some("macbookpro")
        }),
        "Central local Sessions UI must keep showing remote proxies"
    );
    assert!(
        central_ui_state
            .sessions
            .iter()
            .any(|session| session.id == central_native_id && session.remote_id.is_none())
    );

    let central_peer_state = get_state_response(&central_app, "/api/state?nativeOnly=1").await;
    assert_eq!(central_peer_state.revision, central_ui_state.revision);
    assert!(
        central_peer_state
            .sessions
            .iter()
            .all(|session| session.remote_id.is_none()),
        "nativeOnly=1 snapshot must exclude all remote proxies"
    );
    assert!(
        central_peer_state
            .sessions
            .iter()
            .any(|session| session.id == central_native_id)
    );
    assert!(
        !central_peer_state
            .sessions
            .iter()
            .any(|session| session.id == central_proxy_id)
    );

    // Step 4: Bidirectional quiescence check — mirror Central's native session
    // onto Mac, then forward a real native snapshot commit from Mac to Central
    // and from Central to Mac, and prove NEITHER host echoes a peer snapshot
    // or peer OrchestratorsUpdated delta back!
    let central_native_summary = central_peer_state
        .sessions
        .iter()
        .find(|session| session.id == central_native_id)
        .expect("Central native summary should be present")
        .clone();
    mac.apply_remote_delta_event(
        &central_remote.id,
        DeltaEvent::SessionCreated {
            revision: central_peer_state.revision,
            session_id: central_native_id.clone(),
            session: central_native_summary,
        },
    )
    .expect("Mac should mirror Central's native session");
    let _ = next_sse_event(&mut mac_ui_sse).await;
    assert_no_ready_sse_event(
        &mut mac_peer_sse,
        "Mac mirroring Central's session must not emit a peer event back to Central",
    );

    // Real native mutation on Mac emits one NativeState on mac_peer_sse.
    {
        let mut inner = mac.inner.lock().expect("mac mutex poisoned");
        let idx = inner
            .find_session_index(&mac_second_native_id)
            .expect("Mac second native session should exist");
        inner
            .session_mut_by_index(idx)
            .expect("Mac session index should be valid")
            .session
            .preview = "Updated preview on Mac".to_owned();
        mac.commit_locked(&mut inner)
            .expect("Mac native commit should succeed");
    }
    let _ = next_sse_event(&mut mac_ui_sse).await;
    let (mac_snap_event, mac_snap_data) = parse_sse_event(&next_sse_event(&mut mac_peer_sse).await);
    assert_eq!(mac_snap_event, "state");
    let mac_snap: StateResponse =
        serde_json::from_str(&mac_snap_data).expect("Mac NativeState should decode");
    assert!(
        mac_snap
            .sessions
            .iter()
            .all(|session| session.remote_id.is_none())
    );

    // Central applies Mac's mutated NativeState -> Central local UI sees the
    // new state, while Central's nativeOnly=1 peer stream emits ZERO echo!
    dispatch_remote_event(&central, &mac_remote.id, "state", &[mac_snap_data])
        .expect("Central should apply Mac NativeState");
    let (central_ui_after_snap, _) = parse_sse_event(&next_sse_event(&mut central_ui_sse).await);
    assert_eq!(central_ui_after_snap, "state");
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "applying Mac's snapshot on Central must not echo a NativeState back to Mac",
    );
    assert_no_ready_sse_event(
        &mut mac_peer_sse,
        "Mac peer stream must stay quiescent after Central applies Mac's snapshot",
    );

    // Mixed-version quiescence: an older unupgraded Mac peer still subscribes
    // to Central's legacy `/api/events` (represented by `central_ui_sse`) and
    // sends an unchanged newer-revision unfiltered snapshot + unchanged
    // OrchestratorsUpdated back to Central. Central advances its watermarks
    // WITHOUT bumping local revision and emits ZERO frames on BOTH legacy
    // `/api/events` and `/api/events?nativeOnly=1`, terminating any feedback
    // loop in one hop.
    let central_rev_before_noop = central.inner.lock().unwrap().revision;
    let mut older_peer_unchanged_snap = get_state_response(&mac_app, "/api/state").await;
    assert!(
        older_peer_unchanged_snap
            .sessions
            .iter()
            .any(|session| session.remote_id.as_deref() == Some("central")),
        "unfiltered /api/state from older peer includes its reflected proxy"
    );
    older_peer_unchanged_snap.revision = mac_snap.revision + 1;
    dispatch_remote_event(
        &central,
        &mac_remote.id,
        "state",
        &[serde_json::to_string(&older_peer_unchanged_snap).unwrap()],
    )
    .expect("Central should accept unchanged unfiltered snapshot without echoing");
    assert_eq!(
        central.inner.lock().unwrap().revision,
        central_rev_before_noop,
        "unchanged mirror snapshot must not bump local revision"
    );
    assert_no_ready_sse_event(
        &mut central_ui_sse,
        "unchanged mirror snapshot must not publish to legacy /api/events (mixed-version quiescence)",
    );
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "unchanged mirror snapshot must not publish to /api/events?nativeOnly=1",
    );

    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::OrchestratorsUpdated {
                revision: mac_snap.revision + 2,
                orchestrators: Vec::new(),
                sessions: Vec::new(),
            },
        )
        .expect("Central should accept unchanged OrchestratorsUpdated without echoing");
    assert_eq!(
        central.inner.lock().unwrap().revision,
        central_rev_before_noop,
        "unchanged OrchestratorsUpdated must not bump local revision"
    );
    assert_no_ready_sse_event(
        &mut central_ui_sse,
        "unchanged OrchestratorsUpdated must not publish to legacy /api/events",
    );
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "unchanged OrchestratorsUpdated must not publish to /api/events?nativeOnly=1",
    );

    // Step 5: Repeated broad resync cycles remain idempotent and never echo.
    for cycle in 1..=3 {
        let mut central_snapshot =
            get_state_response(&central_app, "/api/state?nativeOnly=1").await;
        assert!(
            central_snapshot
                .sessions
                .iter()
                .all(|session| session.remote_id.is_none()),
            "cycle {cycle}: Central nativeOnly snapshot leaked a proxy"
        );
        central_snapshot.revision += cycle;
        dispatch_remote_event(
            &mac,
            &central_remote.id,
            "state",
            &[serde_json::to_string(&central_snapshot).unwrap()],
        )
        .expect("Mac should apply Central nativeOnly snapshot");
        assert_no_ready_sse_event(
            &mut mac_peer_sse,
            "Mac resync of Central snapshot must not echo on Mac peer stream",
        );

        let mut mac_snapshot = get_state_response(&mac_app, "/api/state?nativeOnly=1").await;
        assert!(
            mac_snapshot
                .sessions
                .iter()
                .all(|session| session.remote_id.is_none()),
            "cycle {cycle}: Mac nativeOnly snapshot leaked a proxy"
        );
        mac_snapshot.revision += cycle + 3;
        dispatch_remote_event(
            &central,
            &mac_remote.id,
            "state",
            &[serde_json::to_string(&mac_snapshot).unwrap()],
        )
        .expect("Central should apply Mac nativeOnly snapshot");
        assert_no_ready_sse_event(
            &mut central_peer_sse,
            "Central resync of Mac snapshot must not echo on Central peer stream",
        );
    }

    // Step 6: Lag recovery on Central's dedicated native peer stream recovers
    // with a native-only snapshot, and UI lag never disturbs the peer stream.
    central
        .state_broadcast_senders
        .stream_events
        .send(SseStreamEvent::Lagged)
        .expect("UI lag marker should publish");
    assert_no_ready_sse_event(
        &mut central_peer_sse,
        "UI-only lag event must not disturb nativeOnly=1 peer stream",
    );

    central.state_broadcast_senders.send_native_lagged();
    let (lag_name, lag_data) = parse_sse_event(&next_sse_event(&mut central_peer_sse).await);
    assert_eq!((lag_name.as_str(), lag_data.as_str()), ("lagged", "1"));
    let (recovery_name, recovery_data) =
        parse_sse_event(&next_sse_event(&mut central_peer_sse).await);
    assert_eq!(recovery_name, "state");
    let recovery_state: StateResponse =
        serde_json::from_str(&recovery_data).expect("lag recovery snapshot should decode");
    assert!(
        recovery_state
            .sessions
            .iter()
            .all(|session| session.remote_id.is_none()),
        "nativeOnly=1 lag recovery snapshot must exclude remote proxies"
    );

    // Final invariant across both hosts: exactly one proxy per true remote
    // native identity, zero reflections, and stable proxy ID on Central.
    let central_mac_proxies: Vec<(String, Option<String>)> = {
        let inner = central.inner.lock().expect("central mutex poisoned");
        inner
            .sessions
            .iter()
            .filter(|record| record.remote_id.as_deref() == Some("macbookpro"))
            .map(|record| (record.session.id.clone(), record.remote_session_id.clone()))
            .collect()
    };
    assert_eq!(
        central_mac_proxies,
        vec![(central_proxy_id, Some(mac_second_native_id))]
    );

    let mac_central_proxies: Vec<Option<String>> = {
        let inner = mac.inner.lock().expect("mac mutex poisoned");
        inner
            .sessions
            .iter()
            .filter(|record| record.remote_id.as_deref() == Some("central"))
            .map(|record| record.remote_session_id.clone())
            .collect()
    };
    assert_eq!(mac_central_proxies, vec![Some(central_native_id)]);
}

/// Pins that independent native sessions on a peer with identical display
/// names remain distinct, individually selectable local proxies after repeated
/// synchronization and resync.
#[tokio::test]
async fn two_host_exchange_keeps_independent_same_name_native_sessions_distinct() {
    let central = test_app_state();
    let mac = test_app_state();
    let central_app = app_router(central.clone());
    let mac_app = app_router(mac.clone());

    let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
    create_test_remote_project(
        &central,
        &mac_remote,
        "/mac/repo",
        "TermAl on Mac",
        "mac-project-1",
    );

    let mac_session_a = create_local_native_session(&mac, "Gemini::FeedBuilder");
    let mac_session_b = create_local_native_session(&mac, "Gemini::FeedBuilder");
    assert_ne!(mac_session_a, mac_session_b);

    let mac_snapshot = get_state_response(&mac_app, "/api/state?nativeOnly=1").await;
    let summary_a = mac_snapshot
        .sessions
        .iter()
        .find(|session| session.id == mac_session_a)
        .expect("first same-name native session should be in Mac snapshot")
        .clone();
    let summary_b = mac_snapshot
        .sessions
        .iter()
        .find(|session| session.id == mac_session_b)
        .expect("second same-name native session should be in Mac snapshot")
        .clone();

    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: mac_snapshot.revision,
                session_id: mac_session_a.clone(),
                session: summary_a,
            },
        )
        .expect("first same-name session should mirror");
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: mac_snapshot.revision + 1,
                session_id: mac_session_b.clone(),
                session: summary_b,
            },
        )
        .expect("second same-name session should mirror");

    let mut resync_snapshot = mac_snapshot;
    resync_snapshot.revision += 2;
    dispatch_remote_event(
        &central,
        &mac_remote.id,
        "state",
        &[serde_json::to_string(&resync_snapshot).unwrap()],
    )
    .expect("broad resync should preserve both same-name proxies");

    let ui_state = get_state_response(&central_app, "/api/state").await;
    let same_name_proxies: Vec<&StateSessionSummary> = ui_state
        .sessions
        .iter()
        .filter(|session| {
            session.remote_id.as_deref() == Some("macbookpro")
                && session.name == "Gemini::FeedBuilder"
        })
        .collect();
    assert_eq!(
        same_name_proxies.len(),
        2,
        "two independent native sessions with identical display names must stay distinct"
    );
    assert_ne!(same_name_proxies[0].id, same_name_proxies[1].id);
    for proxy in &same_name_proxies {
        let detail = central
            .get_session(&proxy.id)
            .expect("each same-name proxy must remain individually selectable");
        assert_eq!(detail.session.id, proxy.id);
        assert_eq!(detail.session.name, "Gemini::FeedBuilder");
    }

    let native_only_state = get_state_response(&central_app, "/api/state?nativeOnly=1").await;
    assert!(
        native_only_state
            .sessions
            .iter()
            .all(|session| session.remote_id.is_none()),
        "neither same-name proxy may be advertised back over nativeOnly=1"
    );
}

/// Pins backward compatibility with an older unupgraded peer across ALL 10
/// per-session delta variants, `SessionCreated`, and `OrchestratorsUpdated`:
/// - non-native sessions and orchestrators are never mirrored into proxies;
/// - every per-session delta variant for ignored non-native session IDs
///   (whether learned from snapshots, `SessionCreated`, or
///   `OrchestratorsUpdated`) succeeds cleanly and advances applied revisions;
/// - deltas for genuinely missing native sessions still error for repair.
#[test]
fn older_unfiltered_peer_is_ignored_without_proxy_reflection_or_resync_storm() {
    let central = test_app_state();
    let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
    create_test_remote_project(
        &central,
        &mac_remote,
        "/mac/repo",
        "TermAl on Mac",
        "mac-project-1",
    );

    let mut base_snapshot = sample_remote_orchestrator_state(
        "mac-project-1",
        "/mac/repo",
        10,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    let native_session = base_snapshot
        .sessions
        .first()
        .expect("fixture snapshot should contain a native session")
        .clone();

    let mut reflected_in_snapshot = native_session.clone();
    reflected_in_snapshot.id = "mac-reflected-6956".to_owned();
    reflected_in_snapshot.name = "Central::Reflected".to_owned();
    reflected_in_snapshot.remote_id = Some("central".to_owned());
    base_snapshot.sessions.push(reflected_in_snapshot);

    let mut reflected_orchestrator = base_snapshot
        .orchestrators
        .first()
        .expect("fixture snapshot should contain a native orchestrator")
        .clone();
    reflected_orchestrator.id = "orch-reflected-1".to_owned();
    reflected_orchestrator.remote_id = Some("central".to_owned());
    base_snapshot.orchestrators.push(reflected_orchestrator);

    let lease = central
        .remote_registry
        .connection(&mac_remote)
        .expect("connection should register");
    central
        .apply_remote_state_snapshot_for_request(
            &lease,
            base_snapshot,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .expect("unfiltered peer snapshot should apply cleanly");
    {
        let inner = central.inner.lock().expect("central mutex poisoned");
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "mac-reflected-6956")
                .is_none()
        );
        assert!(inner.is_remote_ignored_non_native_session(&mac_remote.id, "mac-reflected-6956"));
        assert!(
            !inner
                .orchestrator_instances
                .iter()
                .any(|o| o.remote_orchestrator_id.as_deref() == Some("orch-reflected-1"))
        );
    }

    // Also test non-native SessionCreated at an already-covered revision (<= 10)
    // still records the ignored ID before the revision-skip return.
    let mut reflected_stale_create = native_session.clone();
    reflected_stale_create.id = "mac-reflected-stale".to_owned();
    reflected_stale_create.remote_id = Some("central".to_owned());
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: 9,
                session_id: reflected_stale_create.id.clone(),
                session: reflected_stale_create,
            },
        )
        .expect("stale non-native SessionCreated should be ignored cleanly");
    assert!(
        central
            .inner
            .lock()
            .expect("central mutex poisoned")
            .is_remote_ignored_non_native_session(&mac_remote.id, "mac-reflected-stale")
    );

    // Non-native SessionCreated at a newer revision (11) and non-native
    // summary carried in OrchestratorsUpdated (12).
    let mut reflected_in_delta = native_session.clone();
    reflected_in_delta.id = "mac-reflected-6957".to_owned();
    reflected_in_delta.remote_id = Some("central".to_owned());
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: 11,
                session_id: reflected_in_delta.id.clone(),
                session: reflected_in_delta,
            },
        )
        .expect("non-native SessionCreated delta should be skipped cleanly");

    let mut reflected_in_orch = native_session;
    reflected_in_orch.id = "mac-reflected-6958".to_owned();
    reflected_in_orch.remote_id = Some("central".to_owned());
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::OrchestratorsUpdated {
                revision: 12,
                orchestrators: Vec::new(),
                sessions: vec![reflected_in_orch],
            },
        )
        .expect("OrchestratorsUpdated with non-native summary should succeed");
    assert!(
        central
            .inner
            .lock()
            .expect("central mutex poisoned")
            .is_remote_ignored_non_native_session(&mac_remote.id, "mac-reflected-6958")
    );

    // Exercise ALL 10 per-session delta variants against ignored non-native IDs.
    let per_session_deltas = vec![
        DeltaEvent::MessageCreated {
            revision: 13,
            session_id: "mac-reflected-6956".to_owned(),
            message_id: "m-1".to_owned(),
            message_index: 0,
            message_count: 1,
            message: remote_text_message("m-1", "hi"),
            preview: "hi".to_owned(),
            status: SessionStatus::Active,
            session_queue: None,
            session_mutation_stamp: Some(13),
            session_seq: None,
            body_seq_epoch: None,
        },
        DeltaEvent::MessageUpdated {
            revision: 14,
            session_id: "mac-reflected-6956".to_owned(),
            message_id: "m-1".to_owned(),
            message_index: 0,
            message_count: 1,
            message: remote_text_message("m-1", "hi edited"),
            preview: "hi edited".to_owned(),
            status: SessionStatus::Active,
            session_mutation_stamp: Some(14),
            session_seq: None,
            body_seq_epoch: None,
        },
        DeltaEvent::TextDelta {
            revision: 15,
            session_id: "mac-reflected-6957".to_owned(),
            message_id: "m-2".to_owned(),
            message_index: 0,
            message_count: 1,
            text_start_byte: 0,
            delta: "chunk".to_owned(),
            preview: Some("chunk".to_owned()),
            session_mutation_stamp: Some(15),
            session_seq: None,
            body_seq_epoch: None,
        },
        DeltaEvent::TextReplace {
            revision: 16,
            session_id: "mac-reflected-6957".to_owned(),
            message_id: "m-2".to_owned(),
            message_index: 0,
            message_count: 1,
            text: "replaced".to_owned(),
            preview: Some("replaced".to_owned()),
            session_mutation_stamp: Some(16),
            session_seq: None,
            body_seq_epoch: None,
        },
        DeltaEvent::CommandUpdate {
            revision: 17,
            session_id: "mac-reflected-6958".to_owned(),
            message_id: "cmd-1".to_owned(),
            message_index: 0,
            message_count: 1,
            command: "echo hi".to_owned(),
            command_language: None,
            output: "hi".to_owned(),
            output_language: None,
            status: CommandStatus::Success,
            preview: "echo hi".to_owned(),
            session_mutation_stamp: Some(17),
            session_seq: None,
            body_seq_epoch: None,
        },
        DeltaEvent::ParallelAgentsUpdate {
            revision: 18,
            session_id: "mac-reflected-6958".to_owned(),
            message_id: "pa-1".to_owned(),
            message_index: 0,
            message_count: 1,
            agents: Vec::new(),
            preview: "agents".to_owned(),
            session_mutation_stamp: Some(18),
            session_seq: None,
            body_seq_epoch: None,
        },
        DeltaEvent::TestRunCardUpdated {
            revision: 19,
            session_id: "mac-reflected-stale".to_owned(),
            message_id: "tr-1".to_owned(),
            message_index: 0,
            message_count: 1,
            preview: "test run".to_owned(),
            session_seq: None,
            body_seq_epoch: None,
            session_mutation_stamp: Some(19),
            run: sample_test_run_card_snapshot("test-1"),
        },
        DeltaEvent::ConversationMarkerCreated {
            revision: 20,
            session_id: "mac-reflected-6956".to_owned(),
            marker: sample_marker("mk-1", "mac-reflected-6956", "m-1"),
            session_mutation_stamp: Some(20),
        },
        DeltaEvent::ConversationMarkerUpdated {
            revision: 21,
            session_id: "mac-reflected-6956".to_owned(),
            marker: sample_marker("mk-1", "mac-reflected-6956", "m-1"),
            session_mutation_stamp: Some(21),
        },
        DeltaEvent::ConversationMarkerDeleted {
            revision: 22,
            session_id: "mac-reflected-6956".to_owned(),
            marker_id: "mk-1".to_owned(),
            session_mutation_stamp: Some(22),
        },
    ];
    for delta in per_session_deltas {
        central
            .apply_remote_delta_event(&mac_remote.id, delta)
            .expect("per-session delta for ignored non-native session must skip cleanly");
    }

    {
        let inner = central.inner.lock().expect("central mutex poisoned");
        assert_eq!(
            inner.remote_applied_revisions.get(&mac_remote.id),
            Some(&22),
            "ignored non-native deltas must advance applied revision monotonically"
        );
        for ignored_id in [
            "mac-reflected-6956",
            "mac-reflected-6957",
            "mac-reflected-6958",
            "mac-reflected-stale",
        ] {
            assert!(
                inner
                    .find_remote_session_index(&mac_remote.id, ignored_id)
                    .is_none()
            );
        }
    }

    // A delta for an unknown (non-ignored) missing session still errors so
    // genuine missing-native-session repair remains intact.
    let err = central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::ConversationMarkerDeleted {
                revision: 23,
                session_id: "mac-genuinely-missing-native".to_owned(),
                marker_id: "mk-missing".to_owned(),
                session_mutation_stamp: Some(23),
            },
        )
        .expect_err("unknown missing native session delta must still error for repair");
    assert!(
        err.to_string()
            .contains("remote session `mac-genuinely-missing-native` not found"),
        "unexpected error: {err:#}"
    );
}

/// Pins that:
/// 1. An unrelated native orchestrator whose project is not mapped locally does
///    not abort broad duplicate pruning or ignored-ID installation.
/// 2. A genuinely broken orchestrator (mapped project referencing a missing
///    session) rolls back session/orchestrator mutations without acknowledging
///    the rolled-back snapshot revision, while still installing observed
///    ignored non-native session IDs.
#[test]
fn unmapped_remote_orchestrator_does_not_block_duplicate_pruning_and_rollback_preserves_ignored_ids()
 {
    let central = test_app_state();
    let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
    let local_project_id = create_test_remote_project(
        &central,
        &mac_remote,
        "/mac/repo",
        "TermAl on Mac",
        "mac-project-1",
    );

    let mut base = sample_remote_orchestrator_state(
        "mac-project-1",
        "/mac/repo",
        10,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    let mut native_summary = base.sessions[0].clone();
    native_summary.id = "session-6955".to_owned();
    native_summary.remote_id = None;
    let mut dup_summary = native_summary.clone();
    dup_summary.id = "session-6956".to_owned();

    // Seed native proxy + pre-existing reflected duplicate.
    {
        let mut inner = central.inner.lock().expect("central mutex poisoned");
        let _ = ensure_remote_proxy_session_summary_record(
            &mut inner,
            &mac_remote.id,
            &native_summary,
            Some(local_project_id.clone()),
            true,
        );
        let _ = ensure_remote_proxy_session_summary_record(
            &mut inner,
            &mac_remote.id,
            &dup_summary,
            Some(local_project_id),
            true,
        );
        central.commit_locked(&mut inner).unwrap();
    }

    // Case A: Snapshot includes a valid native orchestrator for an UNMAPPED
    // project (`mac-project-unmapped`) alongside native `session-6955` and
    // non-native `session-6956` (`remote_id: Some("central")`).
    let mut unmapped_orch = base.orchestrators[0].clone();
    unmapped_orch.id = "orch-unmapped-project".to_owned();
    unmapped_orch.project_id = "mac-project-unmapped".to_owned();
    unmapped_orch.template_snapshot.project_id = Some("mac-project-unmapped".to_owned());
    unmapped_orch.remote_id = None;

    let mut non_native_dup = dup_summary.clone();
    non_native_dup.remote_id = Some("central".to_owned());
    base.revision = 11;
    base.orchestrators = vec![unmapped_orch];
    base.sessions = vec![native_summary.clone(), non_native_dup];

    central
        .apply_remote_state_snapshot(&mac_remote.id, base.clone())
        .expect("snapshot with unmapped project orchestrator should apply cleanly");
    {
        let inner = central.inner.lock().expect("central mutex poisoned");
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "session-6955")
                .is_some(),
            "native proxy must survive"
        );
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "session-6956")
                .is_none(),
            "unmapped project orchestrator must not block reflected duplicate pruning"
        );
        assert!(inner.is_remote_ignored_non_native_session(&mac_remote.id, "session-6956"));
        assert_eq!(
            inner.remote_snapshot_applied_revisions.get(&mac_remote.id),
            Some(&11)
        );
    }

    // Case B: Snapshot with a broken orchestrator on the MAPPED project
    // referencing a missing session rolls back, does NOT advance
    // `remote_snapshot_applied_revisions`, does NOT mark a pending bridge live,
    // and STILL records observed non-native ID `session-6999` — and even when
    // a pre-existing legacy reflected proxy row for `session-6999` survived
    // rollback, subsequent deltas for `session-6999` honor the explicit
    // non-native classification and are skipped (not applied/published).
    let mut legacy_reflected_seed = native_summary.clone();
    legacy_reflected_seed.id = "session-6999".to_owned();
    legacy_reflected_seed.remote_id = None;
    {
        let mut inner = central.inner.lock().expect("central mutex poisoned");
        let _ = ensure_remote_proxy_session_summary_record(
            &mut inner,
            &mac_remote.id,
            &legacy_reflected_seed,
            None,
            true,
        );
        central.commit_locked(&mut inner).unwrap();
    }

    let mut broken = sample_remote_orchestrator_state(
        "mac-project-1",
        "/mac/repo",
        12,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    broken.orchestrators[0].session_instances[0].session_id = "missing-native-session".to_owned();
    let mut observed_non_native = native_summary.clone();
    observed_non_native.id = "session-6999".to_owned();
    observed_non_native.remote_id = Some("central".to_owned());
    broken.sessions = vec![observed_non_native];

    let lease = central
        .remote_registry
        .connection(&mac_remote)
        .expect("connection should register");
    lease
        .connection
        .event_stream_status
        .store(REMOTE_STREAM_PENDING, Ordering::SeqCst);
    central
        .apply_remote_state_snapshot_for_bridge(
            &mac_remote,
            &lease.connection,
            broken,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .expect("broken orchestrator snapshot logs and rolls back");
    assert_eq!(
        lease.connection.event_stream_status.load(Ordering::SeqCst),
        REMOTE_STREAM_PENDING,
        "rolled-back snapshot must not mark a pending bridge live"
    );
    let rev_before_ignored_marker = {
        let inner = central.inner.lock().expect("central mutex poisoned");
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "session-6955")
                .is_some(),
            "rollback must preserve surviving proxy"
        );
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "session-6999")
                .is_some(),
            "rollback restored the legacy reflected proxy row"
        );
        assert_eq!(
            inner.remote_snapshot_applied_revisions.get(&mac_remote.id),
            Some(&11),
            "rolled-back snapshot must not advance applied snapshot revision"
        );
        assert!(
            inner.is_remote_ignored_non_native_session(&mac_remote.id, "session-6999"),
            "observed non-native ID must still be installed even after orchestrator rollback"
        );
        inner.revision
    };

    // Deliver ConversationMarkerCreated for `session-6999`: explicit non-native
    // classification must skip it even though the legacy row survived rollback.
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 13,
                session_id: "session-6999".to_owned(),
                marker: sample_marker("mk-should-skip", "session-6999", "m-1"),
                session_mutation_stamp: Some(13),
            },
        )
        .expect("explicitly non-native session delta must skip even with retained legacy row");
    {
        let inner = central.inner.lock().expect("central mutex poisoned");
        let idx = inner
            .find_remote_session_index(&mac_remote.id, "session-6999")
            .expect("legacy row still present until next clean broad resync");
        assert!(
            inner.sessions[idx].session.markers.is_empty(),
            "marker delta for explicitly classified non-native session must not apply to legacy row"
        );
        assert_eq!(
            inner.revision, rev_before_ignored_marker,
            "skipped delta for retained legacy row must not bump local revision"
        );
        assert_eq!(
            inner.remote_applied_revisions.get(&mac_remote.id),
            Some(&13)
        );
    }

    // Case C: A locally detached previously-mirrored orchestrator (after
    // deleting the local project reference) is preserved unchanged WITHOUT
    // blocking broad reflected-duplicate pruning for the peer.
    let detached_state = test_app_state();
    let detached_local_project = create_test_remote_project(
        &detached_state,
        &mac_remote,
        "/mac/repo",
        "Detached Project",
        "mac-project-1",
    );
    let initial_orch_state = sample_remote_orchestrator_state(
        "mac-project-1",
        "/mac/repo",
        20,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    detached_state
        .apply_remote_state_snapshot(&mac_remote.id, initial_orch_state.clone())
        .expect("initial orchestrator snapshot should apply");
    let mut dup_for_detached = native_summary.clone();
    dup_for_detached.id = "session-detached-dup".to_owned();
    {
        let mut inner = detached_state.inner.lock().unwrap();
        let _ = ensure_remote_proxy_session_summary_record(
            &mut inner,
            &mac_remote.id,
            &dup_for_detached,
            Some(detached_local_project.clone()),
            true,
        );
        detached_state.commit_locked(&mut inner).unwrap();
    }
    detached_state
        .delete_project(&detached_local_project)
        .expect("deleting local project should detach the mirrored orchestrator");

    let mut post_delete_snapshot = initial_orch_state;
    post_delete_snapshot.revision = 21;
    detached_state
        .apply_remote_state_snapshot(&mac_remote.id, post_delete_snapshot)
        .expect("broad resync with detached orchestrator should succeed");
    {
        let inner = detached_state.inner.lock().unwrap();
        let detached_orch = inner
            .orchestrator_instances
            .iter()
            .find(|instance| {
                instance.remote_orchestrator_id.as_deref() == Some("remote-orchestrator-1")
            })
            .expect("detached orchestrator must remain preserved");
        assert_eq!(detached_orch.project_id, "");
        assert_eq!(
            detached_orch.template_snapshot.project_id.as_deref(),
            Some(detached_local_project.as_str())
        );
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "session-detached-dup")
                .is_none(),
            "locally detached orchestrator must not block broad duplicate pruning"
        );
    }
}

/// Pins that the replay cache distinguishes non-native (`remote_id: Some(..)`)
/// and native (`remote_id: None`) forms of the same `SessionCreated` summary
/// at the same revision so a cached ignored non-native frame cannot suppress a
/// legitimate native create.
#[test]
fn replay_cache_distinguishes_non_native_and_native_session_created_at_same_revision() {
    let central = test_app_state();
    let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
    create_test_remote_project(
        &central,
        &mac_remote,
        "/mac/repo",
        "TermAl on Mac",
        "mac-project-1",
    );

    let mut summary = sample_remote_orchestrator_state(
        "mac-project-1",
        "/mac/repo",
        5,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response()
    .sessions
    .into_iter()
    .next()
    .expect("fixture should have a session");
    summary.id = "session-ambiguous-5".to_owned();

    let mut non_native = summary.clone();
    non_native.remote_id = Some("central".to_owned());
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: 5,
                session_id: non_native.id.clone(),
                session: non_native,
            },
        )
        .expect("non-native SessionCreated should be ignored");
    assert!(
        central
            .inner
            .lock()
            .expect("central mutex poisoned")
            .find_remote_session_index(&mac_remote.id, "session-ambiguous-5")
            .is_none()
    );

    // Same session ID and same revision 5, now advertised as native (`None`):
    // must NOT be suppressed by the replay cache entry of the ignored frame.
    let mut native = summary.clone();
    native.remote_id = None;
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: 5,
                session_id: native.id.clone(),
                session: native,
            },
        )
        .expect("native SessionCreated at same revision should localize");
    {
        let inner = central.inner.lock().expect("central mutex poisoned");
        assert!(
            inner
                .find_remote_session_index(&mac_remote.id, "session-ambiguous-5")
                .is_some(),
            "native SessionCreated must not be suppressed by cached ignored non-native frame"
        );
        assert!(!inner.is_remote_ignored_non_native_session(&mac_remote.id, "session-ambiguous-5"));
    }

    // Exact replay of the first ignored non-native frame AFTER the native
    // proxy exists MUST NOT reclassify the live native proxy as ignored!
    let mut non_native_replay = summary.clone();
    non_native_replay.remote_id = Some("central".to_owned());
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::SessionCreated {
                revision: 5,
                session_id: non_native_replay.id.clone(),
                session: non_native_replay,
            },
        )
        .expect("replay of ignored non-native SessionCreated should short-circuit");
    assert!(
        !central
            .inner
            .lock()
            .expect("central mutex poisoned")
            .is_remote_ignored_non_native_session(&mac_remote.id, "session-ambiguous-5"),
        "replaying an ignored non-native SessionCreated must not reclassify a live native proxy"
    );

    // Subsequent native MessageCreated at revision 6 must reach the live proxy.
    central
        .apply_remote_delta_event(
            &mac_remote.id,
            DeltaEvent::MessageCreated {
                revision: 6,
                session_id: "session-ambiguous-5".to_owned(),
                message_id: "msg-live-6".to_owned(),
                message_index: 0,
                message_count: 1,
                message: remote_text_message("msg-live-6", "still live"),
                preview: "still live".to_owned(),
                status: SessionStatus::Active,
                session_queue: None,
                session_mutation_stamp: Some(6),
                session_seq: None,
                body_seq_epoch: None,
            },
        )
        .expect("live native proxy must still receive rev 6 delta after non-native replay");
    {
        let inner = central.inner.lock().expect("central mutex poisoned");
        let idx = inner
            .find_remote_session_index(&mac_remote.id, "session-ambiguous-5")
            .expect("live native proxy should remain");
        assert_eq!(inner.sessions[idx].session.messages.len(), 1);
        assert_eq!(inner.sessions[idx].session.messages[0].id(), "msg-live-6");
    }

    // A malformed non-native SessionCreated with mismatched IDs must NOT
    // pollute `remote_ignored_non_native_session_ids`.
    let mut mismatched = summary;
    mismatched.id = "payload-id-mismatch".to_owned();
    mismatched.remote_id = Some("central".to_owned());
    let _ = central.apply_remote_delta_event(
        &mac_remote.id,
        DeltaEvent::SessionCreated {
            revision: 4,
            session_id: "event-id-mismatch".to_owned(),
            session: mismatched,
        },
    );
    assert!(
        !central
            .inner
            .lock()
            .expect("central mutex poisoned")
            .is_remote_ignored_non_native_session(&mac_remote.id, "event-id-mismatch"),
        "mismatched non-native SessionCreated must not mutate ignored session set"
    );
}

/// Pins recovery of pre-existing reflected duplicate proxies through supported
/// broad resync (both against an upgraded `nativeOnly=1` peer and against an
/// older unfiltered peer):
/// - verifies all 3 seeded rows physically reach SQLite BEFORE resync;
/// - verifies the normal background delta persist writer physically deletes
///   the 2 reflected duplicate rows from SQLite BEFORE shutdown;
/// - verifies the true native proxy preserves its local ID, project binding,
///   transcript messages, and conversation markers across restart.
#[test]
fn broad_resync_recovers_existing_reflected_duplicates_and_preserves_native_proxy_across_restart() {
    for older_unfiltered_peer in [false, true] {
        let root = TestTempRoot::create("termal-native-only-recovery");
        let state_path = root.path().join("state.json");
        let templates_path = root.path().join("orchestrators.json");
        let (local_project_id, native_local_id, dup_1_local_id, dup_2_local_id) = {
            let central = AppState::new_with_paths(
                root.path().to_string_lossy().into_owned(),
                state_path.clone(),
                templates_path,
            )
            .expect("persisted Central state should initialize");
            let _shutdown_central = ShutdownAppStateOnDrop(&central);

            let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
            let local_project_id = create_test_remote_project(
                &central,
                &mac_remote,
                "/mac/repo",
                "TermAl on Mac",
                "mac-project-1",
            );

            let mut base = sample_remote_orchestrator_state(
                "mac-project-1",
                "/mac/repo",
                20,
                OrchestratorInstanceStatus::Running,
            )
            .into_state_response();
            let mut native_summary = base.sessions[0].clone();
            native_summary.id = "session-6955".to_owned();
            native_summary.name = "Gemini::FeedBuilder".to_owned();
            native_summary.remote_id = None;
            native_summary.project_id = Some("mac-project-1".to_owned());
            native_summary.message_count = 1;
            native_summary.preview = "Native transcript preserved".to_owned();
            native_summary.session_mutation_stamp = Some(55);
            native_summary.markers = vec![sample_marker(
                "marker-keep-1",
                "session-6955",
                "native-msg-1",
            )];

            let mut dup_1 = native_summary.clone();
            dup_1.id = "session-6956".to_owned();
            let mut dup_2 = native_summary.clone();
            dup_2.id = "session-6957".to_owned();

            // Seed pre-existing state mimicking pre-fix Central: 1 real native
            // proxy (with transcript + marker + project) plus 2 reflected duplicates.
            let (native_local_id, dup_1_local_id, dup_2_local_id) = {
                let mut inner = central.inner.lock().expect("central mutex poisoned");
                let (native_local_id, _) = ensure_remote_proxy_session_summary_record(
                    &mut inner,
                    &mac_remote.id,
                    &native_summary,
                    Some(local_project_id.clone()),
                    true,
                );
                let native_idx = inner
                    .find_session_index(&native_local_id)
                    .expect("native proxy should exist");
                {
                    let record = inner
                        .session_mut_by_index(native_idx)
                        .expect("native proxy index should be valid");
                    record.message_start_index = 0;
                    push_message_on_record(
                        record,
                        remote_text_message("native-msg-1", "Native transcript preserved"),
                    );
                    record.session.messages_loaded = true;
                    record.session.message_count = 1;
                    record.session.session_mutation_stamp = Some(55);
                }
                let (dup_1_local_id, _) = ensure_remote_proxy_session_summary_record(
                    &mut inner,
                    &mac_remote.id,
                    &dup_1,
                    Some(local_project_id.clone()),
                    true,
                );
                let (dup_2_local_id, _) = ensure_remote_proxy_session_summary_record(
                    &mut inner,
                    &mac_remote.id,
                    &dup_2,
                    Some(local_project_id.clone()),
                    true,
                );
                central
                    .commit_locked(&mut inner)
                    .expect("pre-fix duplicate seed should commit");
                (native_local_id, dup_1_local_id, dup_2_local_id)
            };

            // Fence the normal persist worker and prove all 3 seeded rows exist in
            // SQLite BEFORE broad resync runs.
            fence_session_row_persisted(&central, &dup_2_local_id);
            let seeded_rows = sqlite_session_ids(central.persistence_path.as_path());
            assert!(seeded_rows.contains(&native_local_id));
            assert!(seeded_rows.contains(&dup_1_local_id));
            assert!(seeded_rows.contains(&dup_2_local_id));

            // Build broad recovery snapshot (update preview on native_summary so
            // native_local_id gets a fresh stamp on this exact resync commit).
            base.revision = 21;
            base.orchestrators.clear();
            let mut recovered_native = native_summary.clone();
            recovered_native.preview = "Native transcript recovered".to_owned();
            base.sessions = vec![recovered_native];
            if older_unfiltered_peer {
                dup_1.remote_id = Some("central".to_owned());
                dup_2.remote_id = Some("central".to_owned());
                base.sessions.push(dup_1);
                base.sessions.push(dup_2);
            }

            let lease = central
                .remote_registry
                .connection(&mac_remote)
                .expect("connection should register");
            central
                .apply_remote_state_snapshot_for_request(
                    &lease,
                    base,
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .expect("supported broad resync should recover duplicate proxies");

            // Fence the normal background delta persist writer BEFORE shutdown and
            // prove tombstone deletion already removed both duplicate rows from
            // SQLite while keeping the native proxy row.
            fence_session_row_persisted(&central, &native_local_id);
            let post_resync_rows = sqlite_session_ids(central.persistence_path.as_path());
            assert!(
                post_resync_rows.contains(&native_local_id),
                "native proxy row must remain in SQLite after delta persist"
            );
            assert!(
                !post_resync_rows.contains(&dup_1_local_id),
                "reflected duplicate 1 must be tombstone-deleted by normal delta writer before shutdown"
            );
            assert!(
                !post_resync_rows.contains(&dup_2_local_id),
                "reflected duplicate 2 must be tombstone-deleted by normal delta writer before shutdown"
            );

            central
                .shutdown_persist_checked()
                .expect("final SQLite persist should succeed");
            central.shutdown_state_broadcast_blocking();
            drop(lease);
            (
                local_project_id,
                native_local_id,
                dup_1_local_id,
                dup_2_local_id,
            )
        };

        // Reload via the production SQLite state loader without spawning a live
        // remote SSH bridge to `mac.example.invalid`, so no background thread
        // retains open database handles when `TestTempRoot` cleans up.
        let reloaded = load_state(&state_path)
            .expect("reloaded Central state should open cleanly")
            .expect("persisted Central state should exist");
        let mac_proxies: Vec<&SessionRecord> = reloaded
            .sessions
            .iter()
            .filter(|record| record.remote_id.as_deref() == Some("macbookpro"))
            .collect();
        assert_eq!(
            mac_proxies.len(),
            1,
            "older_unfiltered_peer={older_unfiltered_peer}: exactly one native proxy must remain after restart"
        );
        let surviving = mac_proxies[0];
        assert_eq!(surviving.session.id, native_local_id);
        assert_eq!(surviving.remote_session_id.as_deref(), Some("session-6955"));
        assert_eq!(
            surviving.session.project_id.as_deref(),
            Some(local_project_id.as_str())
        );
        assert_eq!(surviving.session.messages.len(), 1);
        assert!(matches!(
            &surviving.session.messages[0],
            Message::Text { id, text, .. }
                if id == "native-msg-1" && text == "Native transcript preserved"
        ));
        assert_eq!(surviving.session.markers.len(), 1);
        assert_eq!(surviving.session.markers[0].id, "marker-keep-1");
        assert_eq!(surviving.session.markers[0].session_id, native_local_id);
        assert!(reloaded.find_session_index(&dup_1_local_id).is_none());
        assert!(reloaded.find_session_index(&dup_2_local_id).is_none());
    }
}

/// Pins that:
/// - `StateDiffProducer` serves `nativeOnly=1` peer subscribers on the
///   dedicated `native_stream_events` channel without forcing legacy UI pairs;
/// - `LocalUiImmutableSnapshot` emits UI diffs/states without emitting a
///   `native_stream_events` frame (no peer echo);
/// - when the full UI cut exceeds the output budget (e.g. heavy proxy rows)
///   while the smaller native-only cut fits, `native_stream_events` still
///   receives the native cut without spurious lag.
#[test]
fn state_diff_broadcaster_and_budget_isolation_keep_native_only_cuts_independent() {
    let senders = StateBroadcastSenders {
        stream_events: broadcast::channel(64).0,
        native_stream_events: broadcast::channel(64).0,
        legacy_state_subscribers: Arc::default(),
        native_only_subscribers: Arc::default(),
        full_state_request_generation: Arc::default(),
        diff_counters: Arc::default(),
        state_events: broadcast::channel(16).0,
        delta_events: broadcast::channel(16).0,
        state_diff_events: broadcast::channel(16).0,
    };
    let _native_guard = NativeOnlyStateSubscriber::register(&senders);
    let mut ui_rx = senders.stream_events.subscribe();
    let mut native_rx = senders.native_stream_events.subscribe();
    let mut producer = StateDiffProducer::default();

    let state = test_app_state();
    let native_id = create_local_native_session(&state, "Native::One");
    let mut native_summary = state
        .summary_snapshot()
        .sessions
        .into_iter()
        .find(|session| session.id == native_id)
        .expect("native session summary should exist");
    native_summary.remote_id = None;
    let mut proxy_summary = native_summary.clone();
    proxy_summary.id = "proxy-remote-1".to_owned();
    proxy_summary.name = "Remote::Proxy".to_owned();
    proxy_summary.remote_id = Some("macbookpro".to_owned());

    let make_cut = |revision: u64, sessions: Vec<StateSessionSummary>| {
        let mut header = empty_state_events_response("diff-native-test".to_owned());
        header.revision = revision;
        ImmutableStateSnapshot {
            header,
            sessions: sessions.into_iter().map(Arc::new).collect(),
            delegations: Arc::from([]),
            pending_sessions: None,
            request_generation: 0,
            before_materialize: None,
        }
    };

    // Cut 1: marked base cut -> UI gets State, native channel gets NativeState.
    producer.forward(
        StateBroadcastWork::ImmutableSnapshot(make_cut(
            1,
            vec![native_summary.clone(), proxy_summary.clone()],
        )),
        &senders,
    );
    // Cut 2: diffed native cut -> UI gets StateDiff (NO LegacyState), native gets State.
    let mut updated_native = native_summary.clone();
    updated_native.preview = "updated".to_owned();
    producer.forward(
        StateBroadcastWork::ImmutableSnapshot(make_cut(
            2,
            vec![updated_native.clone(), proxy_summary.clone()],
        )),
        &senders,
    );
    // Cut 3: LocalUiImmutableSnapshot (remote mirror update) -> UI gets StateDiff,
    // native channel receives NOTHING (no echo).
    let mut updated_proxy = proxy_summary.clone();
    updated_proxy.preview = "proxy-only-update".to_owned();
    producer.forward(
        StateBroadcastWork::LocalUiImmutableSnapshot(make_cut(
            3,
            vec![updated_native.clone(), updated_proxy],
        )),
        &senders,
    );

    let mut saw_legacy_state = false;
    let mut state_diff_count = 0;
    while let Ok(event) = ui_rx.try_recv() {
        match event {
            SseStreamEvent::LegacyState(_) => saw_legacy_state = true,
            SseStreamEvent::StateDiff(_) => state_diff_count += 1,
            SseStreamEvent::State(_) | SseStreamEvent::Delta(_) => {}
            SseStreamEvent::Lagged => panic!("unexpected lag before budget test"),
        }
    }
    assert!(!saw_legacy_state);
    assert_eq!(state_diff_count, 2);

    let mut native_states = Vec::new();
    while let Ok(event) = native_rx.try_recv() {
        match event {
            NativeSseStreamEvent::State(payload) => {
                let parsed: StateResponse = serde_json::from_str(&payload).unwrap();
                native_states.push(parsed);
            }
            other => panic!("unexpected native event: {other:?}"),
        }
    }
    assert_eq!(
        native_states.len(),
        2,
        "LocalUi cut must not emit to native channel"
    );
    assert_eq!(native_states[0].revision, 1);
    assert_eq!(native_states[1].revision, 2);
    for native_state in &native_states {
        assert_eq!(native_state.sessions.len(), 1);
        assert_eq!(native_state.sessions[0].id, native_id);
        assert!(native_state.sessions[0].remote_id.is_none());
    }

    // Cut 4: Full UI cut exceeds output budget due to large proxy payload,
    // while native-only cut stays well within budget. UI lags; native peer
    // STILL receives cut 4 cleanly without lag.
    let native_only_size = encode_sse_json(
        "state",
        &filter_state_response_native_only(make_cut(4, vec![updated_native.clone()]).materialize()),
    )
    .expect("native cut should encode")
    .len();
    let mut huge_proxy = proxy_summary;
    huge_proxy.preview = "x".repeat(native_only_size + 4096);
    let _budget_guard = TestOutputBudget::new(native_only_size + 512);
    producer.reset(StateDiffRebase::NoBase);
    producer.forward(
        StateBroadcastWork::ImmutableSnapshot(make_cut(4, vec![updated_native, huge_proxy])),
        &senders,
    );

    assert!(matches!(ui_rx.try_recv(), Ok(SseStreamEvent::Lagged)));
    let Ok(NativeSseStreamEvent::State(native_payload)) = native_rx.try_recv() else {
        panic!("native cut within budget must still be emitted when UI cut overflows budget");
    };
    let parsed_cut_4: StateResponse = serde_json::from_str(&native_payload).unwrap();
    assert_eq!(parsed_cut_4.revision, 4);
    assert_eq!(parsed_cut_4.sessions.len(), 1);
    assert_eq!(parsed_cut_4.sessions[0].id, native_id);
}

/// Pins mailbox coalescing (preserving native relevance when a remote-mirror
/// snapshot coalesces over a pending native snapshot), scope backlog isolation
/// on small channels, and sender-side classification across all 10 per-session
/// delta variants through a real `StateBroadcastMailbox` + `StateDiffProducer`.
#[test]
fn mailbox_coalescing_isolation_and_sender_classification_cover_all_per_session_deltas() {
    let mut state = test_app_state();
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    state.state_broadcast_mailbox = Some(mailbox.clone());
    // Use small bounded channel capacity (2) to prove local proxy bursts on
    // `stream_events` cannot evict unread native frames on `native_stream_events`.
    state.state_broadcast_senders.stream_events = broadcast::channel(2).0;
    state.state_broadcast_senders.native_stream_events = broadcast::channel(2).0;
    let _native_guard = NativeOnlyStateSubscriber::register(&state.state_broadcast_senders);
    let mut ui_rx = state.subscribe_stream_events();
    let mut native_rx = state.subscribe_native_stream_events();
    let mut producer = StateDiffProducer::default();

    let native_id = create_local_native_session(&state, "Native::Sender");
    // Drain initial create delta.
    for work in mailbox.take_pending_for_test() {
        producer.forward(work, &state.state_broadcast_senders);
    }
    while ui_rx.try_recv().is_ok() {}
    while native_rx.try_recv().is_ok() {}

    // Seed a remote proxy session on this host.
    let mac_remote = ssh_remote_config("macbookpro", "S3 Mac", "mac.example.invalid");
    let mut proxy_summary = state
        .summary_snapshot()
        .sessions
        .into_iter()
        .find(|session| session.id == native_id)
        .unwrap();
    proxy_summary.id = "remote-native-77".to_owned();
    proxy_summary.remote_id = None;
    let proxy_id = {
        let mut inner = state.inner.lock().unwrap();
        ensure_remote_proxy_session_summary_record(
            &mut inner,
            &mac_remote.id,
            &proxy_summary,
            None,
            true,
        )
        .0
    };

    // 1. Mailbox coalescing: native commit followed by local-UI-only commit
    // coalesces into one snapshot that STILL preserves native relevance.
    {
        let mut inner = state.inner.lock().unwrap();
        state.commit_locked(&mut inner).unwrap();
        state.commit_local_ui_only_locked(&mut inner).unwrap();
    }
    let coalesced = mailbox.take_pending_for_test();
    assert_eq!(coalesced.len(), 1);
    for work in coalesced {
        producer.forward(work, &state.state_broadcast_senders);
    }
    assert!(matches!(ui_rx.try_recv(), Ok(SseStreamEvent::State(_))));
    assert!(matches!(
        native_rx.try_recv(),
        Ok(NativeSseStreamEvent::State(_))
    ));

    // 2. Scope isolation: 1 native delta followed by 4 proxy-only deltas on a
    // capacity-2 channel overflows `stream_events` ONLY; `native_stream_events`
    // retains its native delta without Lagged.
    {
        let mut inner = state.inner.lock().unwrap();
        let rev = state.commit_delta_locked(&mut inner).unwrap();
        state.publish_delta_locked(
            &inner,
            DeltaEvent::ConversationMarkerDeleted {
                revision: rev,
                session_id: native_id.clone(),
                marker_id: "mk-native".to_owned(),
                session_mutation_stamp: None,
            },
        );
        for step in 0..4 {
            let rev = state.commit_delta_locked(&mut inner).unwrap();
            state.publish_delta_locked(
                &inner,
                DeltaEvent::ConversationMarkerDeleted {
                    revision: rev,
                    session_id: proxy_id.clone(),
                    marker_id: format!("mk-proxy-{step}"),
                    session_mutation_stamp: None,
                },
            );
        }
    }
    for work in mailbox.take_pending_for_test() {
        producer.forward(work, &state.state_broadcast_senders);
    }
    assert!(
        matches!(
            ui_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ),
        "capacity-2 UI channel should lag under 5 UI deltas"
    );
    let Ok(NativeSseStreamEvent::Delta(native_delta)) = native_rx.try_recv() else {
        panic!("native channel must keep its native delta without eviction by UI proxy traffic");
    };
    assert!(native_delta.contains("mk-native"));
    assert!(matches!(
        native_rx.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    // 3. Sender-side classification across ALL 10 per-session delta variants
    // through the real mailbox + StateDiffProducer: remote proxy -> UI only;
    // native session -> both UI and native channel.
    let make_variants = |session_id: &str, base_rev: u64| -> Vec<DeltaEvent> {
        vec![
            DeltaEvent::MessageCreated {
                revision: base_rev,
                session_id: session_id.to_owned(),
                message_id: "m1".to_owned(),
                message_index: 0,
                message_count: 1,
                message: remote_text_message("m1", "a"),
                preview: "a".to_owned(),
                status: SessionStatus::Active,
                session_queue: None,
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            },
            DeltaEvent::MessageUpdated {
                revision: base_rev + 1,
                session_id: session_id.to_owned(),
                message_id: "m1".to_owned(),
                message_index: 0,
                message_count: 1,
                message: remote_text_message("m1", "b"),
                preview: "b".to_owned(),
                status: SessionStatus::Active,
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            },
            DeltaEvent::TextDelta {
                revision: base_rev + 2,
                session_id: session_id.to_owned(),
                message_id: "m1".to_owned(),
                message_index: 0,
                message_count: 1,
                text_start_byte: 0,
                delta: "c".to_owned(),
                preview: None,
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            },
            DeltaEvent::TextReplace {
                revision: base_rev + 3,
                session_id: session_id.to_owned(),
                message_id: "m1".to_owned(),
                message_index: 0,
                message_count: 1,
                text: "d".to_owned(),
                preview: None,
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            },
            DeltaEvent::CommandUpdate {
                revision: base_rev + 4,
                session_id: session_id.to_owned(),
                message_id: "c1".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "ls".to_owned(),
                command_language: None,
                output: "".to_owned(),
                output_language: None,
                status: CommandStatus::Success,
                preview: "ls".to_owned(),
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            },
            DeltaEvent::ParallelAgentsUpdate {
                revision: base_rev + 5,
                session_id: session_id.to_owned(),
                message_id: "p1".to_owned(),
                message_index: 0,
                message_count: 1,
                agents: Vec::new(),
                preview: "p".to_owned(),
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            },
            DeltaEvent::TestRunCardUpdated {
                revision: base_rev + 6,
                session_id: session_id.to_owned(),
                message_id: "t1".to_owned(),
                message_index: 0,
                message_count: 1,
                preview: "t".to_owned(),
                session_seq: None,
                body_seq_epoch: None,
                session_mutation_stamp: None,
                run: sample_test_run_card_snapshot("test-card-1"),
            },
            DeltaEvent::ConversationMarkerCreated {
                revision: base_rev + 7,
                session_id: session_id.to_owned(),
                marker: sample_marker("mk1", session_id, "m1"),
                session_mutation_stamp: None,
            },
            DeltaEvent::ConversationMarkerUpdated {
                revision: base_rev + 8,
                session_id: session_id.to_owned(),
                marker: sample_marker("mk1", session_id, "m1"),
                session_mutation_stamp: None,
            },
            DeltaEvent::ConversationMarkerDeleted {
                revision: base_rev + 9,
                session_id: session_id.to_owned(),
                marker_id: "mk1".to_owned(),
                session_mutation_stamp: None,
            },
        ]
    };

    // Enlarge channels for the 10-variant sweep.
    state.state_broadcast_senders.stream_events = broadcast::channel(32).0;
    state.state_broadcast_senders.native_stream_events = broadcast::channel(32).0;
    let mut ui_rx = state.subscribe_stream_events();
    let mut native_rx = state.subscribe_native_stream_events();

    // Proxy variants -> all 10 reach UI, 0 reach native channel.
    let base_rev = state.inner.lock().unwrap().revision + 1;
    for delta in make_variants(&proxy_id, base_rev) {
        let mut inner = state.inner.lock().unwrap();
        let rev = state.commit_delta_locked(&mut inner).unwrap();
        assert_eq!(rev, delta.revision());
        state.publish_delta_locked(&inner, delta);
    }
    for work in mailbox.take_pending_for_test() {
        producer.forward(work, &state.state_broadcast_senders);
    }
    let mut ui_count = 0;
    while let Ok(SseStreamEvent::Delta(_)) = ui_rx.try_recv() {
        ui_count += 1;
    }
    assert_eq!(ui_count, 10);
    assert!(matches!(
        native_rx.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    // Native variants -> all 10 reach BOTH UI and native channel.
    let base_rev = state.inner.lock().unwrap().revision + 1;
    for delta in make_variants(&native_id, base_rev) {
        let mut inner = state.inner.lock().unwrap();
        let rev = state.commit_delta_locked(&mut inner).unwrap();
        assert_eq!(rev, delta.revision());
        state.publish_delta_locked(&inner, delta);
    }
    for work in mailbox.take_pending_for_test() {
        producer.forward(work, &state.state_broadcast_senders);
    }
    let mut ui_native_count = 0;
    while let Ok(SseStreamEvent::Delta(_)) = ui_rx.try_recv() {
        ui_native_count += 1;
    }
    let mut peer_native_count = 0;
    while let Ok(NativeSseStreamEvent::Delta(_)) = native_rx.try_recv() {
        peer_native_count += 1;
    }
    assert_eq!(ui_native_count, 10);
    assert_eq!(peer_native_count, 10);

    // 4. Producer mailbox overflow: 1 pending native SessionCreated followed
    // by > STATE_BROADCAST_MAILBOX_CAPACITY LocalUiDelta items must NEVER
    // evict the native SessionCreated and must signal UiLagged ONLY (no lag
    // on `native_stream_events`).
    let native_summary_for_overflow = state
        .summary_snapshot()
        .sessions
        .into_iter()
        .find(|session| session.id == native_id)
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let rev = state.commit_delta_locked(&mut inner).unwrap();
        state.publish_delta_locked(
            &inner,
            DeltaEvent::SessionCreated {
                revision: rev,
                session_id: native_id.clone(),
                session: native_summary_for_overflow,
            },
        );
        for step in 0..(STATE_BROADCAST_MAILBOX_CAPACITY + 20) {
            let rev = state.commit_delta_locked(&mut inner).unwrap();
            state.publish_delta_locked(
                &inner,
                DeltaEvent::ConversationMarkerDeleted {
                    revision: rev,
                    session_id: proxy_id.clone(),
                    marker_id: format!("mk-overflow-{step}"),
                    session_mutation_stamp: None,
                },
            );
        }
    }
    let overflow_pending = mailbox.take_pending_for_test();
    assert!(
        matches!(overflow_pending.first(), Some(StateBroadcastWork::UiLagged)),
        "local-UI-only overflow must raise UiLagged, not global Lagged"
    );
    state.state_broadcast_senders.stream_events = broadcast::channel(512).0;
    state.state_broadcast_senders.native_stream_events = broadcast::channel(512).0;
    let mut overflow_ui_rx = state.subscribe_stream_events();
    let mut overflow_native_rx = state.subscribe_native_stream_events();
    for work in overflow_pending {
        producer.forward(work, &state.state_broadcast_senders);
    }
    assert!(
        matches!(overflow_ui_rx.try_recv(), Ok(SseStreamEvent::Lagged)),
        "UI stream must receive Lagged after local-UI overflow"
    );
    let Ok(NativeSseStreamEvent::Delta(retained_native_create)) = overflow_native_rx.try_recv()
    else {
        panic!(
            "native SessionCreated must survive local-UI-only mailbox overflow without NativeLagged"
        );
    };
    assert!(retained_native_create.contains("sessionCreated"));
    assert!(retained_native_create.contains(&native_id));
    assert!(
        matches!(
            overflow_native_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ),
        "no NativeLagged or proxy delta may appear on native_stream_events"
    );
}

/// Pins that `OrchestratorsUpdated` deltas split cleanly between local UI
/// subscribers (which receive both native and remote orchestrators) and
/// `nativeOnly=1` peer subscribers (which receive only native orchestrators
/// and native session summaries).
#[tokio::test]
async fn orchestrators_updated_delta_filters_remote_entries_for_native_only_peers() {
    let state = test_app_state();
    let app = app_router(state.clone());
    let (mut ui_sse, _) = open_sse_stream_with_initial(&app, "/api/events").await;
    let (mut peer_sse, _) = open_sse_stream_with_initial(&app, "/api/events?nativeOnly=1").await;

    let sample = sample_remote_orchestrator_state(
        "project-1",
        "C:/repo",
        5,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    let mut native_orch = sample.orchestrators[0].clone();
    native_orch.id = "orch-native".to_owned();
    native_orch.remote_id = None;
    let mut remote_orch = sample.orchestrators[0].clone();
    remote_orch.id = "orch-remote".to_owned();
    remote_orch.remote_id = Some("macbookpro".to_owned());

    let mut native_session = sample.sessions[0].clone();
    native_session.id = "session-native".to_owned();
    native_session.remote_id = None;
    let mut remote_session = sample.sessions[0].clone();
    remote_session.id = "session-remote".to_owned();
    remote_session.remote_id = Some("macbookpro".to_owned());

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let revision = state
            .commit_persisted_delta_locked(&mut inner)
            .expect("commit should succeed");
        state.publish_delta_locked(
            &inner,
            DeltaEvent::OrchestratorsUpdated {
                revision,
                orchestrators: vec![native_orch, remote_orch],
                sessions: vec![native_session, remote_session],
            },
        );
    }

    let (ui_name, ui_data) = parse_sse_event(&next_sse_event(&mut ui_sse).await);
    assert_eq!(ui_name, "delta");
    let ui_delta: DeltaEvent = serde_json::from_str(&ui_data).expect("UI delta should decode");
    let DeltaEvent::OrchestratorsUpdated {
        orchestrators: ui_orchs,
        sessions: ui_sessions,
        ..
    } = ui_delta
    else {
        panic!("expected OrchestratorsUpdated on UI stream");
    };
    assert_eq!(ui_orchs.len(), 2);
    assert_eq!(ui_sessions.len(), 2);

    let (peer_name, peer_data) = parse_sse_event(&next_sse_event(&mut peer_sse).await);
    assert_eq!(peer_name, "delta");
    let peer_delta: DeltaEvent =
        serde_json::from_str(&peer_data).expect("peer delta should decode");
    let DeltaEvent::OrchestratorsUpdated {
        orchestrators: peer_orchs,
        sessions: peer_sessions,
        ..
    } = peer_delta
    else {
        panic!("expected OrchestratorsUpdated on nativeOnly peer stream");
    };
    assert_eq!(peer_orchs.len(), 1);
    assert_eq!(peer_orchs[0].id, "orch-native");
    assert!(peer_orchs[0].remote_id.is_none());
    assert_eq!(peer_sessions.len(), 1);
    assert_eq!(peer_sessions[0].id, "session-native");
    assert!(peer_sessions[0].remote_id.is_none());
}
