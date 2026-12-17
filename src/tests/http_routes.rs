// End-to-end HTTP route integration tests. Every case spins up the real
// `axum::Router` returned by `app_router(state)`, fires an actual HTTP
// request through `tower::ServiceExt`, and parses the real JSON or SSE
// response bytes — no handler is called directly.
//
// Contrast with the domain-specific submodules (sessions, orchestrators,
// workspaces, ...), which test production logic via direct `AppState`
// method calls. This module instead confirms the router wires request
// shapes, extractors, and response types (`StatusCode`,
// `CreateSessionResponse`, `SessionResponse`, `StateResponse`) correctly.
// SSE cases use `collect_sse_events` to drain the event stream and verify
// initial-state + delta ordering. The Codex thread action routes proxy to
// real `SharedCodex` runtime calls; tests stub those via fake JSON-RPC
// responses on a test TCP server driven by `test_shared_codex_runtime`.
// Production surfaces: `app_router` plus the `create_session`,
// `get_session`, `state_events`, `archive_codex_thread`, `unarchive_codex_thread`,
// `rollback_codex_thread`, `fork_codex_thread` handlers in src/api/.

use super::*;

#[tokio::test]
async fn session_overview_endpoint_is_removed_without_losing_history() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    seed_loaded_history_messages(&state, &session_id, 3);
    let app = app_router(state);
    let removed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{session_id}/overview?buckets=200"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::NOT_FOUND);
    let (status, history): (StatusCode, SessionHistoryResponse) = request_json(
        &app,
        Request::builder()
            .uri(format!("/api/sessions/{session_id}/history?limit=1"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history.messages.len(), 1);
}

#[path = "session_projection_contract.rs"]
mod session_projection_contract;

// The route body includes legal keep-alive comments. Exercise the reader
// deterministically instead of depending on wall-clock load to produce one.
#[tokio::test]
async fn sse_reader_skips_comment_frames_before_lagged_and_keeps_boundaries() {
    for chunks in [
        vec![
            ":\n\n",
            "event: lagged\ndata: 1\n\n",
            "event: state\ndata: {}\n\n",
        ],
        vec![
            ": pulse\r\n: alive\r\n\r\n",
            "event: lagged\ndata: 1\n\n",
            "event: state\ndata: {}\n\n",
        ],
        vec![
            ":\n",
            "\nevent: lag",
            "ged\ndata: 1\n\n",
            "event: state\ndata: {}\n\n",
        ],
    ] {
        let mut stream = Box::pin(async_stream::stream! {
            for chunk in chunks {
                yield Ok::<_, axum::Error>(axum::body::Bytes::from_static(chunk.as_bytes()));
            }
        });
        assert_eq!(
            next_sse_event(&mut stream).await,
            "event: lagged\ndata: 1\n\n"
        );
        assert_eq!(
            next_sse_event(&mut stream).await,
            "event: state\ndata: {}\n\n"
        );
    }
}

#[tokio::test]
async fn sse_reader_comment_only_eof_does_not_produce_a_phantom_event() {
    let result = tokio::spawn(async {
        let mut stream = Box::pin(async_stream::stream! {
            yield Ok::<_, axum::Error>(axum::body::Bytes::from_static(b":\n\n"));
        });
        next_sse_event(&mut stream).await
    })
    .await;
    assert!(
        result
            .expect_err("comment-only EOF must not return an event")
            .is_panic()
    );
}

#[tokio::test]
async fn sse_reader_preserves_comments_inside_an_application_frame() {
    let mut stream = Box::pin(async_stream::stream! {
        yield Ok::<_, axum::Error>(axum::body::Bytes::from_static(
            b": annotation\nevent: lagged\ndata: 1\n\n"
        ));
    });
    assert_eq!(
        next_sse_event(&mut stream).await,
        ": annotation\nevent: lagged\ndata: 1\n\n"
    );
}

#[tokio::test]
async fn project_digest_and_action_routes_are_disabled() {
    let app = app_router(test_app_state());

    let digest_response = request_response(
        &app,
        Request::get("/api/projects/project-1/digest")
            .body(Body::empty())
            .expect("digest request should build"),
    )
    .await;
    let action_response = request_response(
        &app,
        Request::post("/api/projects/project-1/actions/continue")
            .body(Body::empty())
            .expect("action request should build"),
    )
    .await;

    assert_eq!(digest_response.status(), StatusCode::NOT_FOUND);
    assert_eq!(action_response.status(), StatusCode::NOT_FOUND);
}

struct HttpRouteTestFiles {
    _test_temp_root_path: PathBuf,
}

impl HttpRouteTestFiles {
    fn capture(state: &AppState) -> Self {
        Self {
            _test_temp_root_path: state
                .test_temp_root_path()
                .expect("HTTP route tests should own a shared test temp root")
                .to_path_buf(),
        }
    }
}

fn seed_loaded_history_messages(
    state: &AppState,
    session_id: &str,
    message_count: usize,
) -> Vec<String> {
    let messages: Vec<Message> = (0..message_count)
        .map(|index| Message::Text {
            attachments: Vec::new(),
            id: format!("history-message-{index:05}"),
            timestamp: "12:00".to_owned(),
            author: Author::Assistant,
            text: format!("History message {index}"),
            expanded_text: None,
            source: None,
        })
        .collect();
    let message_ids = messages
        .iter()
        .map(|message| message.id().to_owned())
        .collect();
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let index = inner
        .find_session_index(session_id)
        .expect("seeded session should exist");
    let record = &mut inner.sessions[index];
    record.session.messages = (messages).into();
    record.session.messages_loaded = true;
    record.message_positions = build_message_positions(&record.session.messages);
    record.mutation_stamp = record.mutation_stamp.saturating_add(1);
    message_ids
}

struct TempProjectRoot;

impl TempProjectRoot {
    fn create(prefix: &str) -> TestTempRoot {
        TestTempRoot::create(prefix)
    }
}

struct OrderedStateBroadcasterHarness {
    state: AppState,
    session_id: String,
    mailbox: Arc<StateBroadcastMailbox>,
    start_tx: Option<mpsc::Sender<()>>,
    processed_rx: mpsc::Receiver<()>,
    stop: Arc<AtomicBool>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl OrderedStateBroadcasterHarness {
    fn new() -> Self {
        let state = test_app_state();
        let session_id = test_session_id(&state, Agent::Codex);
        let mailbox = Arc::new(StateBroadcastMailbox::default());
        let senders_for_broadcast = state.state_broadcast_senders.clone();
        let mailbox_for_thread = mailbox.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let (start_tx, start_rx) = mpsc::channel();
        let (processed_tx, processed_rx) = mpsc::channel();

        let thread_handle = std::thread::Builder::new()
            .name("termal-test-state-broadcast".to_owned())
            .spawn(move || {
                if start_rx.recv().is_err() {
                    return;
                }
                loop {
                    let work = mailbox_for_thread.recv_next();
                    if stop_for_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    forward_state_broadcast_work(work, &senders_for_broadcast);
                    let _ = processed_tx.send(());
                }
            })
            .expect("test state broadcaster thread should spawn");

        Self {
            state: AppState {
                state_broadcast_mailbox: Some(mailbox.clone()),
                ..state
            },
            session_id,
            mailbox,
            start_tx: Some(start_tx),
            processed_rx,
            stop,
            thread_handle: Some(thread_handle),
        }
    }

    fn release(&mut self) {
        if let Some(start_tx) = self.start_tx.take() {
            start_tx
                .send(())
                .expect("test broadcaster start gate should open");
        }
    }

    fn wait_for_processed(&self, expected_count: usize) {
        for _ in 0..expected_count {
            recv_within_guard(
                &self.processed_rx,
                "test broadcaster should process queued work",
            )
            .expect("test broadcaster should process queued work");
        }
    }
}

impl Drop for OrderedStateBroadcasterHarness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(start_tx) = self.start_tx.take() {
            let _ = start_tx.send(());
        }
        self.mailbox.publish_snapshot(self.state.summary_snapshot());
        if let Some(thread_handle) = self.thread_handle.take() {
            let _ = thread_handle.join();
        }
    }
}

fn push_test_text_message(state: &AppState, session_id: &str, text: impl Into<String>) -> String {
    let message_id = state.allocate_message_id();
    state
        .push_message(
            session_id,
            Message::Text {
                attachments: Vec::new(),
                id: message_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: text.into(),
                expanded_text: None,
                source: None,
            },
        )
        .expect("test message should be recorded");
    message_id
}

fn create_ordered_sse_test_project(state: &AppState) -> TestTempRoot {
    let project_root = TempProjectRoot::create("termal-ordered-sse-project");
    state
        .create_project(CreateProjectRequest {
            name: Some("Ordered SSE Project".to_owned()),
            root_path: project_root.path.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .expect("project creation should queue a state snapshot");
    project_root
}

// Pins `POST /api/sessions` — asserts 201 Created with a
// `CreateSessionResponse` whose `session` field carries the normalized
// workdir and default `Agent::Codex`. Guards against handler regressions
// that drop the session payload or return the wrong status code.
#[tokio::test]
async fn create_session_route_returns_created_response() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let initial_session_count = state.snapshot().sessions.len();
    let app = app_router(state.clone());
    let body = serde_json::to_vec(&json!({
        "name": "Route Created Session",
        "workdir": state.default_workdir
    }))
    .expect("create session route body should serialize");
    let (status, response_body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/sessions")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(response_body["session"]["messageCount"], 0);
    let response: CreateSessionResponse =
        serde_json::from_value(response_body).expect("create session response should decode");
    let created_session = &response.session;
    assert_eq!(response.session_id, created_session.id);
    assert!(response.revision > 0);
    assert_eq!(state.snapshot().sessions.len(), initial_session_count + 1);
    assert_eq!(created_session.name, "Route Created Session");
    let expected_workdir =
        resolve_session_workdir(&state.default_workdir).expect("route workdir should normalize");
    assert_eq!(created_session.workdir, expected_workdir);
    assert_eq!(created_session.agent, Agent::Codex);
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins `GET /api/sessions/{id}` — asserts 200 OK with bounded session detail
// and the current `revision`, without the caller needing a full
// `StateResponse` snapshot. Guards against the single-session handler drifting
// from the state snapshot revision.
#[tokio::test]
async fn get_session_route_returns_bounded_session_detail() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Detail".to_owned()),
            agent: None,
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
        .expect("session should be created");
    let session_id = created.session_id;

    let (status, response): (StatusCode, SessionResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(response.session.id, session_id);
    assert_eq!(response.session.name, "Route Session Detail");
    assert_eq!(response.revision, state.snapshot().revision);
    // `serverInstanceId` is carried on `SessionResponse` so
    // `adoptFetchedSession` can detect a server restart mid-hydration
    // and accept a revision downgrade. The per-process id must be
    // non-empty (the frontend reserves `""` for the unknown fallback payload
    // and cannot trigger the restart branch on it).
    assert_eq!(response.server_instance_id, state.server_instance_id);
    assert!(!response.server_instance_id.is_empty());
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins bounded session reads: an explicit tail returns exactly that suffix,
// while the no-query route still returns only the default recent tail. Neither
// path has an unbounded-transcript branch.
#[tokio::test]
async fn get_session_route_can_return_tail_only() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Tail".to_owned()),
            agent: None,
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
        .expect("session should be created");
    let session_id = created.session_id;
    let message_ids = seed_loaded_history_messages(&state, &session_id, 80);

    let (status, response): (StatusCode, SessionResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}?tail=3"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(response.session.id, session_id);
    assert_eq!(response.session.message_count, 80);
    assert!(!response.session.messages_loaded);
    assert_eq!(response.session.messages.len(), 3);
    let tail_message_ids: Vec<String> = response
        .session
        .messages
        .iter()
        .map(|message| message.id().to_owned())
        .collect();
    assert_eq!(tail_message_ids, message_ids[77..].to_vec());

    let (default_status, default_response): (StatusCode, SessionResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(default_status, StatusCode::OK);
    assert_eq!(default_response.session.message_count, 80);
    assert!(!default_response.session.messages_loaded);
    assert_eq!(
        default_response.session.messages.len(),
        SESSION_TAIL_DEFAULT_MESSAGES
    );
    let default_suffix_ids: Vec<String> = default_response
        .session
        .messages
        .iter()
        .map(|message| message.id().to_owned())
        .collect();
    assert_eq!(
        default_suffix_ids,
        message_ids[80 - SESSION_TAIL_DEFAULT_MESSAGES..].to_vec()
    );
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins bounded, stable-id backward paging against a 20k-message transcript.
// Each response is capped, ascending, and supplies the exclusive
// cursor for the next page instead of returning one unbounded JSON document.
#[tokio::test]
async fn get_session_history_route_pages_large_transcript_by_message_id() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session History".to_owned()),
            agent: None,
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
        .expect("session should be created");
    let message_ids = seed_loaded_history_messages(&state, &created.session_id, 20_001);
    let app = app_router(state.clone());

    let (status, newest): (StatusCode, SessionHistoryResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{}/history?limit={SESSION_HISTORY_PAGE_MAX_MESSAGES}",
                created.session_id
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(newest.messages.len(), SESSION_HISTORY_PAGE_MAX_MESSAGES);
    assert_eq!(newest.message_count, 20_001);
    assert!(newest.has_more);
    assert_eq!(
        newest.messages.first().map(Message::id),
        Some(message_ids[20_001 - SESSION_HISTORY_PAGE_MAX_MESSAGES].as_str())
    );
    assert_eq!(
        newest.messages.last().map(Message::id),
        Some(message_ids[20_000].as_str())
    );
    assert_eq!(
        newest.next_before.as_deref(),
        Some(message_ids[20_001 - SESSION_HISTORY_PAGE_MAX_MESSAGES].as_str())
    );
    assert!(!newest.has_newer);
    assert!(newest.next_after.is_none());
    assert_eq!(newest.server_instance_id, state.server_instance_id);

    let before = newest.next_before.expect("older history should remain");
    let (older_status, older): (StatusCode, SessionHistoryResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{}/history?before={before}&limit={SESSION_HISTORY_PAGE_MAX_MESSAGES}",
                created.session_id
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(older_status, StatusCode::OK);
    assert_eq!(older.messages.len(), SESSION_HISTORY_PAGE_MAX_MESSAGES);
    assert_eq!(
        older.messages.first().map(Message::id),
        Some(message_ids[20_001 - 2 * SESSION_HISTORY_PAGE_MAX_MESSAGES].as_str())
    );
    assert_eq!(
        older.messages.last().map(Message::id),
        Some(message_ids[20_001 - SESSION_HISTORY_PAGE_MAX_MESSAGES - 1].as_str())
    );
    assert!(older.messages.iter().all(|message| message.id() != before));
    assert!(older.has_newer);
    assert_eq!(
        older.next_after.as_deref(),
        older.messages.last().map(Message::id)
    );

    let (start_status, start): (StatusCode, SessionHistoryResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{}/history?from=start&limit={SESSION_HISTORY_PAGE_MAX_MESSAGES}",
                created.session_id
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(start_status, StatusCode::OK);
    assert_eq!(start.messages.len(), SESSION_HISTORY_PAGE_MAX_MESSAGES);
    assert_eq!(
        start.messages.first().map(Message::id),
        Some(message_ids[0].as_str())
    );
    assert_eq!(
        start.messages.last().map(Message::id),
        Some(message_ids[SESSION_HISTORY_PAGE_MAX_MESSAGES - 1].as_str())
    );
    assert!(!start.has_more);
    assert!(start.next_before.is_none());
    assert!(start.has_newer);
    let after = start
        .next_after
        .clone()
        .expect("forward history should remain");

    let (forward_status, forward): (StatusCode, SessionHistoryResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{}/history?after={after}&limit={SESSION_HISTORY_PAGE_MAX_MESSAGES}",
                created.session_id
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(forward_status, StatusCode::OK);
    assert_eq!(
        forward.messages.first().map(Message::id),
        Some(message_ids[SESSION_HISTORY_PAGE_MAX_MESSAGES].as_str())
    );
    assert!(forward.messages.iter().all(|message| message.id() != after));
}

#[tokio::test]
async fn get_session_history_route_centers_an_around_position() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let message_ids = seed_loaded_history_messages(&state, &session_id, 100);
    let app = app_router(state);

    let (status, page): (StatusCode, SessionHistoryResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{session_id}/history?around=50&limit=20"
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(page.message_start_index, 40);
    assert_eq!(page.messages.len(), 20);
    assert_eq!(
        page.messages.first().map(Message::id),
        Some(message_ids[40].as_str())
    );
    assert_eq!(
        page.messages.last().map(Message::id),
        Some(message_ids[59].as_str())
    );
    assert!(page.has_more);
    assert!(page.has_newer);
}

#[tokio::test]
async fn get_session_history_route_reads_exact_start_ranges() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let ids = seed_loaded_history_messages(&state, &session_id, 100);
    let app = app_router(state);
    for (start, limit, end) in [(0, 20, 20), (47, 20, 67), (95, 20, 100), (0, 64, 64)] {
        let (status, page): (StatusCode, SessionHistoryResponse) = request_json(
            &app,
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/sessions/{session_id}/history?start={start}&limit={limit}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page.message_start_index, start);
        assert_eq!(page.messages.len(), end - start);
        assert_eq!(
            page.messages.first().map(Message::id),
            Some(ids[start].as_str())
        );
        assert_eq!(
            page.messages.last().map(Message::id),
            Some(ids[end - 1].as_str())
        );
        assert_eq!(page.has_more, start > 0);
        assert_eq!(page.has_newer, end < 100);
    }
    for (query, expected) in [
        ("start=100&limit=20", StatusCode::CONFLICT),
        ("start=101&limit=20", StatusCode::CONFLICT),
        ("start=0&limit=65", StatusCode::BAD_REQUEST),
        ("start=0&limit=0", StatusCode::BAD_REQUEST),
        ("start=0&around=10", StatusCode::BAD_REQUEST),
        ("start=0&from=start", StatusCode::BAD_REQUEST),
        ("start=0&before=a", StatusCode::BAD_REQUEST),
        ("start=0&after=a", StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/sessions/{session_id}/history?{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{query}");
    }
}

#[tokio::test]
async fn get_session_history_route_rejects_missing_cursor() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    seed_loaded_history_messages(&state, &session_id, 10);
    let app = app_router(state);

    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{session_id}/history?before=missing-message&limit=5"
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        response.get("error").and_then(Value::as_str),
        Some("session history cursor is no longer available; refresh the session tail")
    );
}

#[tokio::test]
async fn get_session_history_route_reports_missing_persisted_position_as_conflict() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    seed_loaded_history_messages(&state, &session_id, 2);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        persist_state(state.persistence_path.as_path(), &inner)
            .expect("history fixture should persist");
    }
    {
        let connection = rusqlite::Connection::open(state.persistence_path.as_path())
            .expect("history fixture database should open");
        connection
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND position = 0",
                rusqlite::params![session_id],
            )
            .expect("one persisted history position should be removed");
    }
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("session should be mutable");
        record.session.messages.clear();
        record.session.messages_loaded = false;
        record.message_start_index = 2;
        record.message_positions.clear();
    }
    let app = app_router(state);

    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{session_id}/history?from=start&limit=2"
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        response.get("error").and_then(Value::as_str),
        Some("session history is missing persisted position 0; refresh the session tail")
    );
}

#[tokio::test]
async fn get_session_history_route_rejects_out_of_range_page_limits() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let app = app_router(state);

    for (limit, expected_error) in [
        (0, "session history limit must be at least 1".to_owned()),
        (
            SESSION_HISTORY_PAGE_MAX_MESSAGES + 1,
            format!("session history limit must be at most {SESSION_HISTORY_PAGE_MAX_MESSAGES}"),
        ),
    ] {
        let (status, response): (StatusCode, Value) = request_json(
            &app,
            Request::builder()
                .method("GET")
                .uri(format!("/api/sessions/{session_id}/history?limit={limit}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            response.get("error").and_then(Value::as_str),
            Some(expected_error.as_str())
        );
    }
}

#[tokio::test]
async fn get_session_route_without_query_is_bounded_for_large_transcript() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let message_ids = seed_loaded_history_messages(&state, &session_id, 513);
    let app = app_router(state);

    let (status, response): (StatusCode, SessionResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response.session.message_count, 513);
    assert!(!response.session.messages_loaded);
    assert_eq!(
        response.session.messages.len(),
        SESSION_TAIL_DEFAULT_MESSAGES
    );
    assert_eq!(
        response.session.messages.first().map(Message::id),
        Some(message_ids[513 - SESSION_TAIL_DEFAULT_MESSAGES].as_str())
    );
}

#[tokio::test]
async fn get_session_route_tail_limit_covering_transcript_preserves_loaded_flag() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Full Tail".to_owned()),
            agent: None,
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
        .expect("session should be created");
    let session_id = created.session_id;
    for index in 1..=2 {
        let message_id = state.allocate_message_id();
        state
            .push_message(
                &session_id,
                Message::Text {
                    attachments: Vec::new(),
                    id: message_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: format!("Short tail message {index}"),
                    expanded_text: None,
                    source: None,
                },
            )
            .expect("message should append");
    }

    let (status, response): (StatusCode, SessionResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}?tail=5"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(response.session.message_count, 2);
    assert!(response.session.messages_loaded);
    assert_eq!(response.session.messages.len(), 2);
    assert!(matches!(
        response.session.messages.first(),
        Some(Message::Text { text, .. }) if text == "Short tail message 1"
    ));
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[tokio::test]
async fn get_session_route_tail_returns_not_found_for_missing_or_hidden_sessions() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Hidden Tail".to_owned()),
            agent: None,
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
        .expect("session should be created");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&created.session_id)
            .expect("created session should exist");
        inner.sessions[index].hidden = true;
    }

    for session_id in ["missing-session", created.session_id.as_str()] {
        let (status, response): (StatusCode, Value) = request_json(
            &app,
            Request::builder()
                .method("GET")
                .uri(format!("/api/sessions/{session_id}?tail=3"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND, "{session_id}");
        assert_eq!(
            response.get("error").and_then(Value::as_str),
            Some("session not found"),
            "{session_id}"
        );
    }
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins `GET /api/sessions/{id}?tail=0`: zero-length tails are rejected
// instead of returning an ambiguous empty, not-loaded session snapshot that
// would make clients retry forever.
#[tokio::test]
async fn get_session_route_rejects_zero_tail_limit() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Zero Tail".to_owned()),
            agent: None,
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
        .expect("session should be created");

    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{}?tail=0", created.session_id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.get("error").and_then(Value::as_str),
        Some("session tail must be at least 1")
    );
}

// Pins `GET /api/sessions/{id}?tail=N` above the backend cap: callers must get
// an explicit validation error instead of an unannounced truncated window.
#[tokio::test]
async fn get_session_route_rejects_tail_limit_above_cap() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Oversized Tail".to_owned()),
            agent: None,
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
        .expect("session should be created");

    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!(
                "/api/sessions/{}?tail={}",
                created.session_id,
                SESSION_TAIL_HYDRATION_MAX_MESSAGES + 1
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.get("error").and_then(Value::as_str),
        Some(
            format!("session tail must be at most {SESSION_TAIL_HYDRATION_MAX_MESSAGES}").as_str()
        )
    );
}

// Pins malformed query handling on routes that opt into the project envelope:
// Axum query extractor rejections must be returned as JSON `{ "error": ... }`
// instead of the default plain-text body.
#[tokio::test]
async fn get_session_route_query_rejection_uses_api_error_envelope() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Route Session Bad Tail".to_owned()),
            agent: None,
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
        .expect("session should be created");

    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{}?tail=abc", created.session_id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = response
        .get("error")
        .and_then(Value::as_str)
        .expect("query rejection should use the API error envelope");
    assert!(message.starts_with("invalid session query:"));
    assert!(message.contains("tail"));
}

// Pins the metadata-only `/api/state` summary beside the targeted full-session
// route. The count is computed from the transcript at wire-projection time so
// reconnect/state adoption does not need message bodies.
#[tokio::test]
async fn snapshot_bearing_routes_include_message_count() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Counted Session".to_owned()),
            agent: None,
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
        .expect("session should be created");
    let session_id = created.session_id;
    for text in ["First counted message", "Second counted message"] {
        let message_id = state.allocate_message_id();
        state
            .push_message(
                &session_id,
                Message::Text {
                    attachments: Vec::new(),
                    id: message_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: text.to_owned(),
                    expanded_text: None,
                    source: None,
                },
            )
            .expect("message should be recorded");
    }
    let app = app_router(state.clone());

    let (state_status, state_body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/state")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(state_status, StatusCode::OK);
    let state_session = state_body["sessions"]
        .as_array()
        .expect("state sessions should be an array")
        .iter()
        .find(|session| session["id"] == session_id)
        .expect("state should include counted session");
    assert_eq!(state_session["messageCount"], 2);
    assert!(state_session.get("messagesLoaded").is_none());
    assert!(state_session.get("messages").is_none());

    let (session_status, session_body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(session_status, StatusCode::OK);
    assert_eq!(session_body["session"]["id"], session_id);
    assert_eq!(session_body["session"]["messageCount"], 2);
    assert_eq!(session_body["session"]["messagesLoaded"], true);
    assert_eq!(
        session_body["session"]["messages"]
            .as_array()
            .expect("bounded response should include the complete short transcript")
            .len(),
        2
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Global snapshots redact queued prompt bodies, while the authorized targeted
// session tail must include them so a live client can render mailbox wakeups
// without fetching an unbounded transcript.
#[tokio::test]
async fn targeted_session_tail_includes_pending_prompts_redacted_from_global_state() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            name: Some("Queued Prompt Projection".to_owned()),
            agent: None,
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
        .expect("session should be created");
    let session_id = created.session_id;
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("session should exist");
        inner.sessions[index]
            .session
            .pending_prompts
            .push(PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "queued-mailbox-wakeup".to_owned(),
                timestamp: "10:00".to_owned(),
                text: "Queued mailbox wakeup".to_owned(),
                expanded_text: Some("Expanded queued mailbox wakeup".to_owned()),
                source: None,
            });
    }
    let app = app_router(state.clone());

    let (state_status, state_body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/state")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(state_status, StatusCode::OK);
    let state_session = state_body["sessions"]
        .as_array()
        .expect("state sessions should be an array")
        .iter()
        .find(|session| session["id"] == session_id)
        .expect("state should include queued session");
    assert!(
        state_session.get("pendingPrompts").is_none(),
        "global state must redact queued prompt bodies"
    );

    let (session_status, session_body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{session_id}?tail=1"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(session_status, StatusCode::OK);
    assert_eq!(
        session_body["session"]["pendingPrompts"],
        json!([{
            "id": "queued-mailbox-wakeup",
            "timestamp": "10:00",
            "text": "Queued mailbox wakeup",
            "expandedText": "Expanded queued mailbox wakeup"
        }])
    );
}

// Pins `POST /api/sessions/{id}/messages`: prompt start must not advance the
// UI with a metadata-only session. The HTTP response carries the target
// transcript, and SSE carries a narrow `messageCreated` delta for other
// subscribers.
#[tokio::test]
async fn send_message_route_returns_metadata_and_publishes_prompt_delta() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Claude);
    let (runtime, input_rx) = test_claude_runtime_handle("send-message-route-full-session");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("Claude session should exist");
        inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
    }
    let mut state_events = state.subscribe_events();
    let mut delta_events = state.subscribe_delta_events();
    let app = app_router(state.clone());
    let body = serde_json::to_vec(&json!({
        "text": "Visible route prompt"
    }))
    .expect("message route body should serialize");

    let (status, response): (StatusCode, StateResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{session_id}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::ACCEPTED);
    match recv_within_guard(
        &input_rx,
        "route should enqueue the runtime prompt before returning",
    )
    .expect("route should enqueue the runtime prompt before returning")
    {
        ClaudeRuntimeCommand::Prompt(command) => {
            assert_eq!(command.text, "Visible route prompt");
            assert!(command.attachments.is_empty());
        }
        _ => panic!("expected Claude prompt command"),
    }
    let session = response
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("prompt session should be present");
    assert_eq!(session.message_count, 1);
    let response_session =
        serde_json::to_value(session).expect("metadata-only response session should serialize");
    assert!(response_session.get("messages").is_none());
    assert!(response_session.get("pendingPrompts").is_none());
    let session = state
        .get_session(&session_id)
        .expect("prompt session detail should hydrate")
        .session;
    assert_eq!(session.messages.len(), 1);
    assert!(matches!(
        &session.messages[0],
        Message::Text {
            author: Author::You,
            text,
            ..
        } if text == "Visible route prompt"
    ));

    assert!(matches!(
        state_events.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    let payload = delta_events
        .try_recv()
        .expect("prompt start should publish a message delta");
    let delta: DeltaEvent = serde_json::from_str(&payload).expect("delta should decode");
    match delta {
        DeltaEvent::MessageCreated {
            revision,
            session_id: delta_session_id,
            message_index,
            message_count,
            message,
            status,
            ..
        } => {
            assert_eq!(revision, response.revision);
            assert_eq!(delta_session_id, session_id);
            assert_eq!(message_index, 0);
            assert_eq!(message_count, 1);
            assert_eq!(status, SessionStatus::Active);
            assert!(matches!(
                message,
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text == "Visible route prompt"
            ));
        }
        _ => panic!("expected prompt messageCreated delta"),
    }

    let _ = fs::remove_file(state.persistence_path.as_path());
}

fn next_delta_event(delta_events: &mut broadcast::Receiver<String>) -> DeltaEvent {
    let payload = delta_events
        .try_recv()
        .expect("delta event should be published");
    serde_json::from_str(&payload).expect("delta event should decode")
}

fn transcript_delta_mutation_stamp(delta: &DeltaEvent) -> u64 {
    let stamp = match delta {
        DeltaEvent::MessageCreated {
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::MessageUpdated {
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::TextDelta {
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::TextReplace {
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::CommandUpdate {
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::ParallelAgentsUpdate {
            session_mutation_stamp,
            ..
        } => session_mutation_stamp,
        _ => panic!("expected transcript delta"),
    };
    stamp.expect("local transcript delta should carry a mutation stamp")
}

fn assert_transcript_delta_advances_mutation_stamp(
    state: &AppState,
    session_id: &str,
    delta_events: &mut broadcast::Receiver<String>,
    previous_stamp: u64,
) -> u64 {
    let delta = next_delta_event(delta_events);
    let next_stamp = transcript_delta_mutation_stamp(&delta);
    assert!(
        next_stamp > previous_stamp,
        "transcript mutation stamp must advance: previous={previous_stamp}, next={next_stamp}"
    );
    assert_eq!(
        state
            .get_session(session_id)
            .expect("targeted session should load")
            .session
            .session_mutation_stamp,
        Some(next_stamp),
        "targeted session and emitted delta must expose the same mutation stamp"
    );
    next_stamp
}

// Metadata-first broad snapshots cannot repair a resident transcript from
// message bodies. This pins the backend invariant they rely on instead: every
// local transcript create/insert/update path advances sessionMutationStamp.
#[test]
fn every_local_transcript_content_mutation_advances_session_mutation_stamp() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Claude);
    let mut delta_events = state.subscribe_delta_events();
    let mut previous_stamp = state
        .get_session(&session_id)
        .expect("targeted session should load")
        .session
        .session_mutation_stamp
        .expect("created session should expose its mutation stamp");

    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: "text-anchor".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: String::new(),
                expanded_text: None,
                source: None,
            },
        )
        .expect("text placeholder should be recorded");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );

    state
        .insert_message_before(
            &session_id,
            "text-anchor",
            Message::SubagentResult {
                id: "subagent-before-anchor".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Reviewer completed".to_owned(),
                summary: "Reviewed before the final answer".to_owned(),
                conversation_id: None,
                turn_id: None,
            },
        )
        .expect("subagent result should be inserted");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );

    state
        .append_text_delta(&session_id, "text-anchor", "draft")
        .expect("text delta should append");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );

    state
        .replace_text_message(&session_id, "text-anchor", "final")
        .expect("text replacement should publish");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );

    state
        .upsert_command_message(&session_id, "command-1", "pwd", "", CommandStatus::Running)
        .expect("command message should be created");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );
    state
        .upsert_command_message(
            &session_id,
            "command-1",
            "pwd",
            "/tmp",
            CommandStatus::Success,
        )
        .expect("command message should update");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );

    state
        .upsert_parallel_agents_message(
            &session_id,
            "agents-1",
            vec![ParallelAgentProgress {
                detail: Some("Checking files".to_owned()),
                id: "agent-1".to_owned(),
                source: ParallelAgentSource::Tool,
                status: ParallelAgentStatus::Running,
                title: "Reviewer".to_owned(),
            }],
        )
        .expect("parallel-agents message should be created");
    previous_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );
    state
        .upsert_parallel_agents_message(
            &session_id,
            "agents-1",
            vec![ParallelAgentProgress {
                detail: Some("Done".to_owned()),
                id: "agent-1".to_owned(),
                source: ParallelAgentSource::Tool,
                status: ParallelAgentStatus::Completed,
                title: "Reviewer".to_owned(),
            }],
        )
        .expect("parallel-agents message should update");
    let _final_stamp = assert_transcript_delta_advances_mutation_stamp(
        &state,
        &session_id,
        &mut delta_events,
        previous_stamp,
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins `message_count` and byte-continuity offsets on representative local
// streaming delta emitters. The frontend uses this metadata to reconcile
// metadata-first snapshots and reject an append after a missed text chunk, so
// Rust-side wire regressions must fail here instead of only in frontend tests.
#[test]
fn local_streaming_delta_events_include_message_count() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Claude);
    let mut delta_events = state.subscribe_delta_events();

    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: "text-1".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: String::new(),
                expanded_text: None,
                source: None,
            },
        )
        .expect("streaming text placeholder should be recorded");
    let _ = next_delta_event(&mut delta_events);

    state
        .append_text_delta(&session_id, "text-1", "hello")
        .expect("text delta should append");
    match next_delta_event(&mut delta_events) {
        DeltaEvent::TextDelta {
            message_count,
            text_start_byte,
            ..
        } => {
            assert_eq!(message_count, 1);
            assert_eq!(text_start_byte, 0);
        }
        _ => panic!("expected TextDelta"),
    }

    state
        .append_text_delta(&session_id, "text-1", " 👋")
        .expect("unicode text delta should append");
    match next_delta_event(&mut delta_events) {
        DeltaEvent::TextDelta {
            text_start_byte, ..
        } => assert_eq!(text_start_byte, 5),
        _ => panic!("expected TextDelta"),
    }

    state
        .replace_text_message(&session_id, "text-1", "hello final")
        .expect("text replacement should publish");
    match next_delta_event(&mut delta_events) {
        DeltaEvent::TextReplace { message_count, .. } => assert_eq!(message_count, 1),
        _ => panic!("expected TextReplace"),
    }

    state
        .upsert_command_message(&session_id, "command-1", "pwd", "", CommandStatus::Running)
        .expect("command message should be created");
    let _ = next_delta_event(&mut delta_events);
    state
        .upsert_command_message(
            &session_id,
            "command-1",
            "pwd",
            "/tmp",
            CommandStatus::Success,
        )
        .expect("command update should publish");
    match next_delta_event(&mut delta_events) {
        DeltaEvent::CommandUpdate { message_count, .. } => assert_eq!(message_count, 2),
        _ => panic!("expected CommandUpdate"),
    }

    let running_agent = ParallelAgentProgress {
        detail: Some("Checking files".to_owned()),
        id: "agent-1".to_owned(),
        source: ParallelAgentSource::Tool,
        status: ParallelAgentStatus::Running,
        title: "Reviewer".to_owned(),
    };
    state
        .upsert_parallel_agents_message(&session_id, "agents-1", vec![running_agent])
        .expect("parallel agents message should be created");
    let _ = next_delta_event(&mut delta_events);
    state
        .upsert_parallel_agents_message(
            &session_id,
            "agents-1",
            vec![ParallelAgentProgress {
                detail: Some("Done".to_owned()),
                id: "agent-1".to_owned(),
                source: ParallelAgentSource::Tool,
                status: ParallelAgentStatus::Completed,
                title: "Reviewer".to_owned(),
            }],
        )
        .expect("parallel agents update should publish");
    match next_delta_event(&mut delta_events) {
        DeltaEvent::ParallelAgentsUpdate { message_count, .. } => {
            assert_eq!(message_count, 3)
        }
        _ => panic!("expected ParallelAgentsUpdate"),
    }

    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Tests that the empty SSE fallback payload carries an explicit fallback marker.
#[test]
fn empty_state_events_payload_carries_explicit_fallback_marker() {
    let payload_text = fallback_state_events_payload(0, "test-instance".to_owned())
        .expect("SSE fallback payload should encode");
    let payload: Value =
        serde_json::from_str(&payload_text).expect("SSE fallback payload should parse");
    assert_eq!(payload["_sseFallback"], true);
    assert_eq!(payload["revision"], 0);
    assert!(payload.get("preferences").is_some());
    assert!(payload.get("sessions").is_some());

    assert_eq!(payload["serverInstanceId"], "test-instance");
    let decoded: StateEventPayload = serde_json::from_str(&payload_text)
        .expect("fallback payload should decode as a state event payload");
    assert!(decoded.sse_fallback);
    assert_eq!(decoded.state.revision, 0);
}

// Tests that fallback SSE payloads can carry the recovered revision.
#[test]
fn fallback_state_events_payload_uses_supplied_revision() {
    let decoded: StateEventPayload = serde_json::from_str(
        &fallback_state_events_payload(42, "test-instance".to_owned())
            .expect("fallback payload should encode"),
    )
    .expect("fallback payload should decode as a state event payload");
    assert!(decoded.sse_fallback);
    assert_eq!(decoded.state.revision, 42);
    assert_eq!(decoded.state.server_instance_id, "test-instance");
}

// Pins `GET /api/events` when graceful shutdown was already triggered before
// the request reached the SSE handler. The route must drain immediately instead
// of opening a long-lived stream that keeps graceful shutdown blocked.
#[tokio::test]
async fn state_events_route_ends_when_shutdown_precedes_stream_setup() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    state.trigger_shutdown_signal();
    let app = app_router(state.clone());

    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    expect_sse_stream_end(&mut body, "shutdown-before-connect /api/events").await;
}

// Pins `GET /api/events` shutdown after the initial state frame has been sent.
// This exercises the production route's select branch, not only the lower-level
// shutdown watch helper.
#[tokio::test]
async fn state_events_route_ends_when_shutdown_fires_after_initial_state() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let _initial_state: StateResponse =
        serde_json::from_str(&initial_data).expect("initial SSE payload should parse");

    state.trigger_shutdown_signal();
    expect_sse_stream_end(&mut body, "shutdown-after-initial-state /api/events").await;
}

// Pins `GET /api/events` (SSE) — asserts the `text/event-stream`
// content-type, that the first frame is a `state` event carrying a
// `StateResponse`, and that a subsequent `push_message` produces a
// live `delta` event with `type: "messageCreated"`. Guards against SSE
// frame ordering or naming regressions.
#[tokio::test]
async fn state_events_route_streams_initial_state_and_live_deltas() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .expect("SSE route should set a content type");
    assert!(content_type.starts_with("text/event-stream"));
    let mut body = Box::pin(response.into_body().into_data_stream());
    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let initial_json: Value =
        serde_json::from_str(&initial_data).expect("initial SSE JSON should parse");
    let initial_session_json = initial_json["sessions"]
        .as_array()
        .and_then(|sessions| sessions.iter().find(|session| session["id"] == session_id))
        .expect("initial JSON should include test session");
    assert!(initial_session_json.get("messages").is_none());
    assert!(initial_session_json.get("messagesLoaded").is_none());
    assert!(initial_session_json.get("pendingPrompts").is_none());
    let initial_state: StateResponse =
        serde_json::from_value(initial_json).expect("initial SSE payload should parse");
    assert!(
        initial_state
            .sessions
            .iter()
            .any(|session| session.id == session_id)
    );
    let message_id = state.allocate_message_id();
    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: message_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Live delta".to_owned(),
                expanded_text: None,
                source: None,
            },
        )
        .expect("delta message should be recorded");
    let delta_event = next_sse_event(&mut body).await;
    let (delta_name, delta_data) = parse_sse_event(&delta_event);
    assert_eq!(delta_name, "delta");
    let delta: Value = serde_json::from_str(&delta_data).expect("delta SSE payload should parse");
    assert_eq!(delta["type"], "messageCreated");
    assert_eq!(delta["sessionId"], session_id);
    assert_eq!(delta["messageId"], message_id);
    assert_eq!(delta["messageCount"], 1);
    assert_eq!(delta["message"]["type"], "text");
    assert_eq!(delta["message"]["text"], "Live delta");
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins the production ordered state broadcaster, not only the raw SSE mux: a
// full snapshot queued before a delta must reach `/api/events` before that
// delta even when both are pending before the route is polled again.
#[tokio::test]
async fn state_events_route_preserves_queued_snapshot_before_following_delta() {
    let mut harness = OrderedStateBroadcasterHarness::new();
    let state = harness.state.clone();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = harness.session_id.clone();
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());

    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let initial_state: StateResponse =
        serde_json::from_str(&initial_data).expect("initial SSE payload should parse");
    let expected_snapshot_revision = initial_state.revision + 1;
    let expected_delta_revision = expected_snapshot_revision + 1;

    let _project_root = create_ordered_sse_test_project(&state);
    let message_id = push_test_text_message(&state, &session_id, "Ordered delta");
    harness.release();
    harness.wait_for_processed(2);

    let snapshot_event = next_sse_event(&mut body).await;
    let (snapshot_name, snapshot_data) = parse_sse_event(&snapshot_event);
    assert_eq!(snapshot_name, "state");
    let snapshot_state: StateResponse =
        serde_json::from_str(&snapshot_data).expect("queued state payload should parse");
    assert_eq!(snapshot_state.revision, expected_snapshot_revision);
    assert!(
        snapshot_state
            .projects
            .iter()
            .any(|project| project.name == "Ordered SSE Project")
    );

    let delta_event = next_sse_event(&mut body).await;
    let (delta_name, delta_data) = parse_sse_event(&delta_event);
    assert_eq!(delta_name, "delta");
    let delta: Value = serde_json::from_str(&delta_data).expect("delta SSE payload should parse");
    assert_eq!(delta["type"], "messageCreated");
    assert_eq!(delta["sessionId"], session_id);
    assert_eq!(delta["messageId"], message_id);
    assert_eq!(delta["revision"].as_u64(), Some(expected_delta_revision));
}

// The other direction of the same order: a delta queued before a full snapshot
// must reach `/api/events` before that snapshot, even when both are pending
// before the route is polled again. The snapshot carries no message bodies and
// the client ignores a delta older than the snapshot it adopted, so a newer
// snapshot overtaking a messageCreated delta loses that message on the client.
#[tokio::test]
async fn state_events_route_preserves_queued_delta_before_following_snapshot() {
    let mut harness = OrderedStateBroadcasterHarness::new();
    let state = harness.state.clone();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = harness.session_id.clone();
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());

    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let initial_state: StateResponse =
        serde_json::from_str(&initial_data).expect("initial SSE payload should parse");
    let expected_delta_revision = initial_state.revision + 1;
    let expected_snapshot_revision = expected_delta_revision + 1;

    let message_id = push_test_text_message(&state, &session_id, "Delta before snapshot");
    let _project_root = create_ordered_sse_test_project(&state);
    harness.release();
    harness.wait_for_processed(2);

    let delta_event = next_sse_event(&mut body).await;
    let (delta_name, delta_data) = parse_sse_event(&delta_event);
    assert_eq!(
        delta_name, "delta",
        "the delta queued first must not be overtaken by the later snapshot"
    );
    let delta: Value = serde_json::from_str(&delta_data).expect("delta SSE payload should parse");
    assert_eq!(delta["type"], "messageCreated");
    assert_eq!(delta["sessionId"], session_id);
    assert_eq!(delta["messageId"], message_id);
    assert_eq!(delta["revision"].as_u64(), Some(expected_delta_revision));

    let snapshot_event = next_sse_event(&mut body).await;
    let (snapshot_name, snapshot_data) = parse_sse_event(&snapshot_event);
    assert_eq!(snapshot_name, "state");
    let snapshot_state: StateResponse =
        serde_json::from_str(&snapshot_data).expect("queued state payload should parse");
    assert_eq!(snapshot_state.revision, expected_snapshot_revision);
}

// Pins the ordered broadcaster's downstream recovery contract through the real
// `/api/events` route: when the mailbox feeds more deltas into the bounded SSE
// broadcast channel than a client can retain, the route must emit the explicit
// lagged marker followed by an authoritative recovery state.
#[tokio::test]
async fn state_events_route_recovers_after_ordered_broadcaster_delta_overflow() {
    let mut harness = OrderedStateBroadcasterHarness::new();
    let state = harness.state.clone();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = harness.session_id.clone();
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());

    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let initial_state: StateResponse =
        serde_json::from_str(&initial_data).expect("initial SSE payload should parse");

    const DELTA_COUNT: usize = 64;
    for index in 0..DELTA_COUNT {
        push_test_text_message(&state, &session_id, format!("Overflow delta {index}"));
    }
    let expected_recovery_revision = initial_state.revision + DELTA_COUNT as u64;
    harness.release();
    harness.wait_for_processed(DELTA_COUNT);

    let lagged_event = next_sse_event(&mut body).await;
    assert!(
        lagged_event.contains("event: lagged"),
        "expected lagged marker, got {lagged_event:?}"
    );
    assert!(
        lagged_event
            .lines()
            .any(|line| line.trim_end_matches('\r') == "data: 1"),
        "lagged marker must carry a non-empty reserved payload: {lagged_event:?}"
    );
    let (lagged_name, lagged_data) = parse_sse_event(&lagged_event);
    assert_eq!(lagged_name, "lagged");
    assert_eq!(lagged_data, "1");

    let recovery_event = next_sse_event(&mut body).await;
    let (recovery_name, recovery_data) = parse_sse_event(&recovery_event);
    assert_eq!(recovery_name, "state");
    let recovery_state: StateResponse =
        serde_json::from_str(&recovery_data).expect("recovery state payload should parse");
    assert_eq!(recovery_state.revision, expected_recovery_revision);
}

/// Commits and publishes a resume dispatch failure the way the test-run wait
/// dispatcher does: a revision with nothing stored in the state, so its text
/// exists only in the delta and no snapshot can carry it.
fn publish_test_dispatch_failure(state: &AppState, session_id: &str, error: &str) -> u64 {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let revision = state
        .commit_delta_locked(&mut inner)
        .expect("dispatch failure should commit");
    state.publish_delta_locked(
        &inner,
        DeltaEvent::TestRunWaitResumeDispatchFailed {
            revision,
            session_id: session_id.to_owned(),
            error: error.to_owned(),
            server_instance_id: state.server_instance_id.clone(),
        },
    );
    revision
}

/// The revision a `state` or `delta` event carries, read from its payload.
fn sse_event_revision(name: &str, data: &str) -> Option<u64> {
    if name != "state" && name != "delta" {
        return None;
    }
    serde_json::from_str::<Value>(data).ok()?["revision"].as_u64()
}

/// Polls the SSE body once and requires that it has nothing ready. Every
/// retained broadcast event is ready to the route without waiting, so one poll
/// is a complete answer once the broadcaster has processed its queue.
fn assert_no_ready_sse_chunk<S>(body: &mut std::pin::Pin<Box<S>>, context: &str)
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    match body.as_mut().poll_next(&mut cx) {
        std::task::Poll::Pending => {}
        std::task::Poll::Ready(chunk) => panic!(
            "{context}: no event may be ready, got {:?}",
            chunk.map(|chunk| chunk.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
        ),
    }
}

// Catch-up snapshots are built for one client outside the broadcast order, so
// retained broadcast events of a lower revision may follow them and are not
// suppressed for that revision: whether an older event is redundant depends on
// what it means, and only the consumer knows that. A lag-recovery snapshot at R is followed by the events
// the channel still retains, in broadcast order, those below R included; one
// is a dispatch-failure notice that no snapshot carries.
#[tokio::test]
async fn state_events_route_yields_retained_lower_revision_events_after_a_lag_recovery() {
    let mut harness = OrderedStateBroadcasterHarness::new();
    let state = harness.state.clone();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = harness.session_id.clone();
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    let initial = sse_event_revision(&name, &data).expect("initial revision");

    // 64 events past the 16-slot channel; the dispatch failure is among the
    // last 16 the channel retains, and three later commits sit above it.
    const EVENT_COUNT: u64 = 64;
    for index in 0..EVENT_COUNT - 4 {
        push_test_text_message(&state, &session_id, format!("Overflow delta {index}"));
    }
    let failure_revision = publish_test_dispatch_failure(&state, "owner", "cannot dispatch");
    for index in 0..3 {
        push_test_text_message(&state, &session_id, format!("After failure {index}"));
    }
    let recovery_revision = initial + EVENT_COUNT;
    assert_eq!(failure_revision, recovery_revision - 3);
    harness.release();
    harness.wait_for_processed(EVENT_COUNT as usize);

    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!((name.as_str(), data.as_str()), ("lagged", "1"));
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    assert_eq!(sse_event_revision(&name, &data), Some(recovery_revision));

    // The retained events follow, all of them, in broadcast order: R-15 to R.
    let mut retained = Vec::new();
    for _ in 0..16 {
        let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
        assert_eq!(name, "delta");
        let delta: Value = serde_json::from_str(&data).expect("retained delta should parse");
        retained.push((
            delta["revision"].as_u64().expect("delta revision"),
            delta["type"].as_str().unwrap_or_default().to_owned(),
        ));
    }
    let revisions: Vec<u64> = retained.iter().map(|(revision, _)| *revision).collect();
    assert_eq!(
        revisions,
        (recovery_revision - 15..=recovery_revision).collect::<Vec<_>>()
    );
    assert!(
        retained.contains(&(
            failure_revision,
            "testRunWaitResumeDispatchFailed".to_owned()
        )),
        "the notice below the recovery snapshot must still reach the client: {retained:?}"
    );
    assert_no_ready_sse_chunk(&mut body, "after the retained events");
}

// Connect window: a dispatch failure broadcast after the route subscribed but
// built into no snapshot (it stores nothing) is yielded after the initial
// snapshot, even though that snapshot's revision is higher.
#[tokio::test]
async fn state_events_route_yields_a_connect_window_notice_below_the_initial_snapshot() {
    let mut harness = OrderedStateBroadcasterHarness::new();
    let state = harness.state.clone();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = harness.session_id.clone();
    // Committed while the broadcaster is held, so both reach the channel only
    // after the route has subscribed and built its initial snapshot above them.
    let failure_revision = publish_test_dispatch_failure(&state, "owner", "cannot dispatch");
    let message_id = push_test_text_message(&state, &session_id, "After the failure");
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    let initial = sse_event_revision(&name, &data).expect("initial revision");
    assert!(failure_revision < initial);

    harness.release();
    harness.wait_for_processed(2);

    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "delta");
    let failure: Value = serde_json::from_str(&data).expect("failure delta should parse");
    assert_eq!(failure["type"], "testRunWaitResumeDispatchFailed");
    assert_eq!(failure["revision"].as_u64(), Some(failure_revision));
    assert_eq!(failure["error"], "cannot dispatch");
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(sse_event_revision(&name, &data), Some(initial));
    let message: Value = serde_json::from_str(&data).expect("message delta should parse");
    assert_eq!(message["messageId"], message_id);
    assert_no_ready_sse_chunk(&mut body, "after the connect-window events");
}

#[tokio::test]
async fn state_events_route_streams_parallel_agents_update_sources() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let _ = next_sse_event(&mut body).await;

    state
        .upsert_parallel_agents_message(
            &session_id,
            "agents-source-wire",
            vec![
                ParallelAgentProgress {
                    detail: Some("Tool is running".to_owned()),
                    id: "tool-1".to_owned(),
                    source: ParallelAgentSource::Tool,
                    status: ParallelAgentStatus::Running,
                    title: "Tool task".to_owned(),
                },
                ParallelAgentProgress {
                    detail: Some("Delegation is running".to_owned()),
                    id: "delegation-1".to_owned(),
                    source: ParallelAgentSource::Delegation,
                    status: ParallelAgentStatus::Running,
                    title: "Delegation task".to_owned(),
                },
            ],
        )
        .expect("parallel agents message should be created");
    let create_event = next_sse_event(&mut body).await;
    let (event_name, event_data) = parse_sse_event(&create_event);
    assert_eq!(event_name, "delta");
    let delta: Value = serde_json::from_str(&event_data).expect("delta SSE payload should parse");
    assert_eq!(delta["type"], "messageCreated");
    assert_eq!(delta["sessionId"], session_id);
    assert_eq!(delta["messageId"], "agents-source-wire");
    assert_eq!(delta["message"]["type"], "parallelAgents");
    assert_eq!(delta["message"]["agents"][0]["source"], "tool");
    assert_eq!(delta["message"]["agents"][0]["status"], "running");
    assert_eq!(delta["message"]["agents"][1]["source"], "delegation");
    assert_eq!(delta["message"]["agents"][1]["status"], "running");

    state
        .upsert_parallel_agents_message(
            &session_id,
            "agents-source-wire",
            vec![
                ParallelAgentProgress {
                    detail: Some("Tool completed".to_owned()),
                    id: "tool-1".to_owned(),
                    source: ParallelAgentSource::Tool,
                    status: ParallelAgentStatus::Completed,
                    title: "Tool task".to_owned(),
                },
                ParallelAgentProgress {
                    detail: Some("Delegation completed".to_owned()),
                    id: "delegation-1".to_owned(),
                    source: ParallelAgentSource::Delegation,
                    status: ParallelAgentStatus::Completed,
                    title: "Delegation task".to_owned(),
                },
            ],
        )
        .expect("parallel agents update should publish");
    let update_event = next_sse_event(&mut body).await;
    let (event_name, event_data) = parse_sse_event(&update_event);
    assert_eq!(event_name, "delta");
    let delta: Value = serde_json::from_str(&event_data).expect("delta SSE payload should parse");
    assert_eq!(delta["type"], "parallelAgentsUpdate");
    assert_eq!(delta["sessionId"], session_id);
    assert_eq!(delta["messageId"], "agents-source-wire");
    assert_eq!(delta["agents"][0]["source"], "tool");
    assert_eq!(delta["agents"][1]["source"], "delegation");

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[tokio::test]
async fn state_events_route_repairs_producer_mailbox_overflow_before_channel_lag() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    assert_eq!(parse_sse_event(&next_sse_event(&mut body).await).0, "state");

    // Loss occurs before the broadcast channel. Multiple queue capacities
    // cannot evict the pending control, and one forwarded control alone must
    // repair the wire stream without relying on receiver-channel overflow.
    let mailbox = StateBroadcastMailbox::default();
    for index in 0..STATE_BROADCAST_MAILBOX_CAPACITY * 3 {
        mailbox.publish_delta(DeltaEvent::TestRunRemoved {
            revision: index as u64,
            run_id: format!("lost-or-retained-{index}"),
        });
    }
    let mut pending = mailbox.take_pending_for_test().into_iter();
    let control = pending
        .next()
        .expect("loss control should precede retained work");
    assert!(matches!(control, StateBroadcastWork::Lagged));
    forward_state_broadcast_work(control, &state.state_broadcast_senders);

    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!((name.as_str(), data.as_str()), ("lagged", "1"));
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    let recovered: StateResponse = serde_json::from_str(&data).unwrap();
    assert_eq!(recovered.revision, state.summary_snapshot().revision);
}

// Pins `GET /api/events` lagged recovery wire format. Browsers can skip
// empty-data EventSource frames, so the backend must serialize the control
// marker with a non-empty reserved body before the recovery `state` frame.
#[tokio::test]
async fn state_events_route_emits_non_empty_lagged_marker_before_recovery_state() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());

    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, _) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");

    // `test_app_state()` uses a 16-slot broadcast channel; 64 sends is safely
    // past that capacity even if the route drains a few frames while we loop.
    // The route reads the ordered stream channel.
    for _ in 0..64 {
        let payload =
            serde_json::to_string(&state.summary_snapshot()).expect("state should serialize");
        state
            .state_broadcast_senders
            .stream_events
            .send(SseStreamEvent::State(Arc::from(payload.as_str())))
            .expect("route receiver should still be subscribed");
    }

    let lagged_event = next_sse_event(&mut body).await;
    assert!(lagged_event.contains("event: lagged"));
    assert!(
        lagged_event
            .lines()
            .any(|line| line.trim_end_matches('\r') == "data: 1"),
        "lagged marker must carry a non-empty reserved payload: {lagged_event:?}"
    );
    let (lagged_name, lagged_data) = parse_sse_event(&lagged_event);
    assert_eq!(lagged_name, "lagged");
    assert_eq!(lagged_data, "1");

    let recovery_event = next_sse_event(&mut body).await;
    let (recovery_name, recovery_data) = parse_sse_event(&recovery_event);
    assert_eq!(recovery_name, "state");
    let recovery_state: StateResponse =
        serde_json::from_str(&recovery_data).expect("recovery state payload should parse");
    assert_eq!(recovery_state.revision, state.summary_snapshot().revision);
}

/// Opens `/api/events` at `uri` and reads its initial full `state` frame.
async fn open_state_events(
    app: &Router,
    uri: &str,
) -> std::pin::Pin<Box<axum::body::BodyDataStream>> {
    open_state_events_with_initial(app, uri).await.0
}

async fn open_state_events_with_initial(
    app: &Router,
    uri: &str,
) -> (std::pin::Pin<Box<axum::body::BodyDataStream>>, Value) {
    let response = request_response(
        app,
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    (body, serde_json::from_str(&data).unwrap())
}

async fn post_full_state_request(app: &Router) -> StatusCode {
    post_full_state_request_as(app, Some("application/json"), "{}").await
}

async fn post_full_state_request_as(
    app: &Router,
    content_type: Option<&str>,
    body: &'static str,
) -> StatusCode {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/events/full-state");
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    request_response(app, request.body(Body::from(body)).unwrap())
        .await
        .status()
}

fn full_state_request_generation(senders: &StateBroadcastSenders) -> u64 {
    senders.full_state_request_generation.load(Ordering::SeqCst)
}

fn legacy_state_subscriber_count(state: &AppState) -> usize {
    state
        .state_broadcast_senders
        .legacy_state_subscribers
        .load(Ordering::SeqCst)
}

// Pins the per-connection forwarding of the three state kinds: an opted-in
// connection takes `stateDiff` and drops the full state paired with it; a
// legacy connection does the reverse; a full state sent without a diff
// reaches both.
#[tokio::test]
async fn state_events_route_forwards_state_diffs_only_to_opted_in_connections() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let mut opted_in = open_state_events(&app, "/api/events?stateDiff=1").await;
    let mut legacy = open_state_events(&app, "/api/events").await;
    let mut unknown = open_state_events(&app, "/api/events?stateDiff=yes&other=1").await;

    let senders = &state.state_broadcast_senders;
    for event in [
        SseStreamEvent::StateDiff(Arc::from(r#"{"revision":2,"baseRevision":1}"#)),
        SseStreamEvent::LegacyState(Arc::from(r#"{"revision":2,"paired":true}"#)),
        SseStreamEvent::State(Arc::from(r#"{"revision":3,"paired":false}"#)),
    ] {
        senders.stream_events.send(event).unwrap();
    }

    let read = |raw: String| parse_sse_event(&raw);
    assert_eq!(
        read(next_sse_event(&mut opted_in).await),
        (
            "stateDiff".to_owned(),
            r#"{"revision":2,"baseRevision":1}"#.to_owned()
        )
    );
    assert_eq!(
        read(next_sse_event(&mut opted_in).await),
        (
            "state".to_owned(),
            r#"{"revision":3,"paired":false}"#.to_owned()
        )
    );
    assert_no_ready_sse_chunk(
        &mut opted_in,
        "opted-in connection after the unpaired state",
    );
    for body in [&mut legacy, &mut unknown] {
        assert_eq!(
            read(next_sse_event(&mut *body).await),
            (
                "state".to_owned(),
                r#"{"revision":2,"paired":true}"#.to_owned()
            )
        );
        assert_eq!(
            read(next_sse_event(&mut *body).await),
            (
                "state".to_owned(),
                r#"{"revision":3,"paired":false}"#.to_owned()
            )
        );
        assert_no_ready_sse_chunk(&mut *body, "legacy connection after the unpaired state");
    }
}

// Lag recovery stays a `lagged` marker plus a full `state` for an opted-in
// connection, exactly as for a legacy one.
#[tokio::test]
async fn state_events_route_recovers_an_opted_in_connection_with_a_full_state() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let mut body = open_state_events(&app, "/api/events?stateDiff=1").await;
    state
        .state_broadcast_senders
        .stream_events
        .send(SseStreamEvent::Lagged)
        .unwrap();
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!((name.as_str(), data.as_str()), ("lagged", "1"));
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    assert_eq!(name, "state");
    let recovered: StateResponse = serde_json::from_str(&data).unwrap();
    assert_eq!(recovered.revision, state.summary_snapshot().revision);
}

// A legacy connection is counted before its initial capture and uncounted
// when its stream drops or ends; an opted-in connection is never counted.
#[tokio::test]
async fn state_events_route_counts_legacy_connections_for_the_stream_lifetime() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    assert_eq!(legacy_state_subscriber_count(&state), 0);

    let (observed, observations) = mpsc::channel();
    let counter = state
        .state_broadcast_senders
        .legacy_state_subscribers
        .clone();
    let receivers = state.state_broadcast_senders.stream_events.clone();
    state
        .inner
        .lock()
        .unwrap()
        .state_projection_cache
        .lock()
        .unwrap()
        .before_materialize = Some(Box::new(move || {
        observed
            .send((counter.load(Ordering::SeqCst), receivers.receiver_count()))
            .unwrap();
    }));
    let legacy = open_state_events(&app, "/api/events").await;
    assert_eq!(
        observations.try_recv().unwrap(),
        (1, 1),
        "the initial capture runs after the connection is counted and subscribed"
    );
    assert_eq!(legacy_state_subscriber_count(&state), 1);

    let opted_in = open_state_events(&app, "/api/events?stateDiff=1").await;
    assert_eq!(legacy_state_subscriber_count(&state), 1);
    drop(legacy);
    assert_eq!(legacy_state_subscriber_count(&state), 0);
    drop(opted_in);
    assert_eq!(legacy_state_subscriber_count(&state), 0);

    // A stream that ends at once still releases its count.
    state.trigger_shutdown_signal();
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let mut body = Box::pin(response.into_body().into_data_stream());
    expect_sse_stream_end(&mut body, "legacy connection after shutdown").await;
    assert_eq!(legacy_state_subscriber_count(&state), 0);
}

// Convergence under steady load: an opted-in connection's registration asks
// for one marked full state, after which every cut is a diff chained on the
// previous emitted cut, through the real route and producer. Nothing else is
// sent in full until a client asks again through `POST /api/events/full-state`.
#[tokio::test]
async fn state_events_route_aligns_an_opted_in_connection_once_then_chains_diffs() {
    let mut state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    state.state_broadcast_senders.stream_events = broadcast::channel(1024).0;
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    state.state_broadcast_mailbox = Some(mailbox.clone());
    let senders = state.state_broadcast_senders.clone();
    let mut producer = StateDiffProducer::default();
    let flush = |producer: &mut StateDiffProducer| {
        for work in mailbox.take_pending_for_test() {
            producer.forward(work, &senders);
        }
    };
    let commit = |name: String| {
        let mut inner = state.inner.lock().unwrap();
        inner.session_mut(&session_id).unwrap().session.name = name;
        state.commit_locked(&mut inner).unwrap()
    };
    // Another listener already gave the broadcaster a base.
    let _other_listener = senders.stream_events.subscribe();
    commit("base".to_owned());
    flush(&mut producer);

    let app = app_router(state.clone());
    let (mut body, initial) = open_state_events_with_initial(&app, "/api/events?stateDiff=1").await;
    assert!(
        initial.get("stateDiffBase").is_none(),
        "the initial capture is no diff base"
    );
    assert_eq!(
        full_state_request_generation(&senders),
        1,
        "registration requests a base"
    );

    const CUTS: usize = 4;
    let mut revisions = Vec::new();
    for index in 0..CUTS {
        push_test_text_message(&state, &session_id, format!("Steady delta {index}"));
        revisions.push(commit(format!("Steady cut {index}")));
        flush(&mut producer);
    }
    let mut previous = None;
    for (index, revision) in revisions.iter().enumerate() {
        assert_eq!(parse_sse_event(&next_sse_event(&mut body).await).0, "delta");
        let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
        let payload: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(payload["revision"].as_u64(), Some(*revision));
        if index == 0 {
            assert_eq!(name, "state", "the alignment is the only full state");
            assert_eq!(payload["stateDiffBase"], true);
        } else {
            assert_eq!(name, "stateDiff");
            assert_eq!(payload["baseRevision"].as_u64(), previous);
        }
        previous = Some(*revision);
    }
    assert_no_ready_sse_chunk(&mut body, "no full state without a new request");
    assert_eq!(producer.satisfied_generation, 1);

    // A client that cannot apply a diff asks; repeats are idempotent. On an
    // idle host the request itself publishes the current cut: no commit, no
    // revision bump, and the answer is a marked full state at that revision.
    let idle_revision = state.inner.lock().unwrap().revision;
    assert_eq!(post_full_state_request(&app).await, StatusCode::NO_CONTENT);
    assert_eq!(post_full_state_request(&app).await, StatusCode::NO_CONTENT);
    assert_eq!(full_state_request_generation(&senders), 3);
    flush(&mut producer);
    assert_eq!(state.inner.lock().unwrap().revision, idle_revision);
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    let payload: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(name, "state");
    assert_eq!(payload["stateDiffBase"], true);
    assert_eq!(payload["revision"].as_u64(), Some(idle_revision));
    assert_eq!(previous, Some(idle_revision));
    assert_no_ready_sse_chunk(&mut body, "after the requested full state");
    assert_eq!(producer.satisfied_generation, 3);

    let (status, diagnostics): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .uri("/api/diagnostics/persistence")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        diagnostics["stateBroadcast"],
        json!({
            "diffsEmitted": CUTS - 1,
            "markedFullStates": {
                "noBase": 1,
                "lag": 0,
                "failure": 0,
                "noReceivers": 0,
                "alignmentRequest": 2,
                "newInstance": 0,
            },
            "legacyPairedFullStates": 0,
            "cutRequests": 0,
        })
    );
}

// On an idle host no commit will come along to carry an alignment. The
// request publishes the current cut itself, without a revision bump, and the
// broadcaster sends it as the marked full state at the unchanged revision.
#[tokio::test]
async fn full_state_request_on_an_idle_host_publishes_a_marked_full_state_without_a_commit() {
    let mut state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    test_session_id(&state, Agent::Codex);
    state.state_broadcast_senders.stream_events = broadcast::channel(64).0;
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    state.state_broadcast_mailbox = Some(mailbox.clone());
    let senders = state.state_broadcast_senders.clone();
    let mut producer = StateDiffProducer::default();
    let flush = |producer: &mut StateDiffProducer| {
        for work in mailbox.take_pending_for_test() {
            producer.forward(work, &senders);
        }
    };
    let _other_listener = senders.stream_events.subscribe();
    {
        let mut inner = state.inner.lock().unwrap();
        state.commit_locked(&mut inner).unwrap();
    }
    flush(&mut producer);
    let idle_revision = state.inner.lock().unwrap().revision;

    let app = app_router(state.clone());
    let mut body = open_state_events(&app, "/api/events?stateDiff=1").await;
    flush(&mut producer);
    assert_no_ready_sse_chunk(&mut body, "registration alone publishes nothing");

    assert_eq!(post_full_state_request(&app).await, StatusCode::NO_CONTENT);
    flush(&mut producer);
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    let payload: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(name, "state");
    assert_eq!(payload["stateDiffBase"], true);
    assert_eq!(payload["revision"].as_u64(), Some(idle_revision));
    assert_eq!(
        state.inner.lock().unwrap().revision,
        idle_revision,
        "no commit"
    );
    assert_eq!(full_state_request_generation(&senders), 2);
    assert_eq!(producer.satisfied_generation, 2);
    assert_no_ready_sse_chunk(&mut body, "one answer");
}

// An in-chain client asks for the current cut (`mode: "cut"`), not a marked
// full state: no new request generation, so the cut takes the normal path. A
// cut newer than the shared base goes out as a diff from it, carrying the row
// a delta-only commit touched; a cut at the base's revision sends nothing.
#[tokio::test]
async fn full_state_cut_request_publishes_a_diff_without_a_new_generation() {
    let mut state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    state.state_broadcast_senders.stream_events = broadcast::channel(64).0;
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    state.state_broadcast_mailbox = Some(mailbox.clone());
    let senders = state.state_broadcast_senders.clone();
    let mut producer = StateDiffProducer::default();
    let flush = |producer: &mut StateDiffProducer| {
        for work in mailbox.take_pending_for_test() {
            producer.forward(work, &senders);
        }
    };
    let _other_listener = senders.stream_events.subscribe();
    {
        let mut inner = state.inner.lock().unwrap();
        state.commit_locked(&mut inner).unwrap();
    }
    flush(&mut producer);
    let base_revision = state.inner.lock().unwrap().revision;

    let app = app_router(state.clone());
    let mut body = open_state_events(&app, "/api/events?stateDiff=1").await;
    assert_eq!(post_full_state_request(&app).await, StatusCode::NO_CONTENT);
    flush(&mut producer);
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    let payload: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(name, "state");
    assert_eq!(payload["stateDiffBase"], true);
    assert_eq!(payload["revision"].as_u64(), Some(base_revision));
    assert_eq!(full_state_request_generation(&senders), 2);

    // A delta-only commit moves the revision and publishes no cut.
    push_test_text_message(&state, &session_id, "Delta-only commit");
    flush(&mut producer);
    assert_eq!(parse_sse_event(&next_sse_event(&mut body).await).0, "delta");
    let delta_revision = state.inner.lock().unwrap().revision;
    assert!(delta_revision > base_revision);
    assert_no_ready_sse_chunk(&mut body, "no cut without a request");

    assert_eq!(
        post_full_state_request_as(&app, Some("application/json"), r#"{"mode":"cut"}"#).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        full_state_request_generation(&senders),
        2,
        "a cut request opens no generation"
    );
    flush(&mut producer);
    let (name, data) = parse_sse_event(&next_sse_event(&mut body).await);
    let payload: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(name, "stateDiff");
    assert_eq!(payload["baseRevision"].as_u64(), Some(base_revision));
    assert_eq!(payload["revision"].as_u64(), Some(delta_revision));
    let changed: Vec<&str> = payload["sessions"]["changed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        changed,
        [session_id.as_str()],
        "the touched row rides the diff"
    );
    assert_eq!(
        state.inner.lock().unwrap().revision,
        delta_revision,
        "no commit"
    );
    assert_no_ready_sse_chunk(&mut body, "one diff");

    // At the base's revision the cut has nothing to send.
    assert_eq!(
        post_full_state_request_as(&app, Some("application/json"), r#"{"mode":"cut"}"#).await,
        StatusCode::NO_CONTENT
    );
    flush(&mut producer);
    assert_no_ready_sse_chunk(&mut body, "a cut at the base revision sends nothing");
    assert_eq!(full_state_request_generation(&senders), 2);
    assert_eq!(producer.satisfied_generation, 2);

    let (status, diagnostics): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .uri("/api/diagnostics/persistence")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        diagnostics["stateBroadcast"],
        json!({
            "diffsEmitted": 1,
            "markedFullStates": {
                "noBase": 1,
                "lag": 0,
                "failure": 0,
                "noReceivers": 0,
                "alignmentRequest": 1,
                "newInstance": 0,
            },
            "legacyPairedFullStates": 0,
            "cutRequests": 2,
        })
    );
}

// The alignment request rides the same router and layers as `/api/events`.
// That route has no authentication of its own (only the shared CORS layer),
// so the request is accepted or refused exactly as `/api/events` is: both
// answer a foreign origin's preflight without an allow-origin header, and the
// allowed origin's with one. The request must be JSON, never a CORS simple
// request, so a cross-origin caller cannot skip that preflight.
#[tokio::test]
async fn full_state_request_shares_the_event_stream_access_policy() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    for origin in ["http://evil.example", "http://127.0.0.1:8787"] {
        let mut allowed = Vec::new();
        for (uri, method) in [("/api/events", "GET"), ("/api/events/full-state", "POST")] {
            let response = request_response(
                &app,
                Request::builder()
                    .method("OPTIONS")
                    .uri(uri)
                    .header("origin", origin)
                    .header("access-control-request-method", method)
                    .header("access-control-request-headers", "content-type")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            allowed.push(
                response
                    .headers()
                    .get("access-control-allow-origin")
                    .map(|value| value.to_str().unwrap().to_owned()),
            );
        }
        assert_eq!(allowed[0], allowed[1], "{origin}");
        assert_eq!(
            allowed[0].is_some(),
            origin == "http://127.0.0.1:8787",
            "{origin}"
        );
    }
    // Simple-request shapes are refused before anything is requested.
    for (content_type, body) in [
        (None, ""),
        (None, "{}"),
        (Some("text/plain"), "{}"),
        (Some("text/plain"), r#"{"mode":"cut"}"#),
        (Some("application/x-www-form-urlencoded"), "a=b"),
    ] {
        assert_eq!(
            post_full_state_request_as(&app, content_type, body).await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{content_type:?}"
        );
        assert_eq!(
            full_state_request_generation(&state.state_broadcast_senders),
            0
        );
    }
    for body in ["not json", r#"{"mode":"unknown"}"#] {
        assert_eq!(
            post_full_state_request_as(&app, Some("application/json"), body).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
    }
    assert_eq!(
        full_state_request_generation(&state.state_broadcast_senders),
        0
    );
    assert_eq!(
        state
            .state_broadcast_senders
            .diff_counters
            .snapshot()
            .cut_requests,
        0,
        "a refused cut request is not counted"
    );
    assert_eq!(post_full_state_request(&app).await, StatusCode::NO_CONTENT);
    assert_eq!(
        full_state_request_generation(&state.state_broadcast_senders),
        1
    );
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events/full-state")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

// A quiet `/api/events` stream carries a named `heartbeat` event at its
// interval. Unlike the SSE keep-alive comment, a browser's EventSource sees it,
// so a client can replace a stream that stopped delivering. The interval is
// shortened here through the stream builder's parameter only; the route itself
// uses STATE_EVENTS_HEARTBEAT_INTERVAL. Nothing here asserts a duration: the
// test only waits for two heartbeats, bounded by the shared deadlock guard.
#[tokio::test]
async fn state_events_stream_sends_named_heartbeats_on_a_quiet_stream() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let response = state_events_stream(state.clone(), true, Duration::from_millis(50))
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());
    assert_eq!(parse_sse_event(&next_sse_event(&mut body).await).0, "state");

    let mut heartbeats = 0;
    for _ in 0..20 {
        let (name, data) = parse_sse_event(&next_sse_event_including_heartbeats(&mut body).await);
        if name == "heartbeat" {
            assert_eq!(data, "1", "a heartbeat carries non-empty data");
            heartbeats += 1;
            if heartbeats == 2 {
                break;
            }
        }
    }
    assert_eq!(heartbeats, 2, "heartbeats repeat on a quiet stream");
}

// Pins `GET /api/events` + `PUT/DELETE /api/workspaces/{id}` — asserts
// every workspace-layout mutation (create, update, delete) republishes
// a fresh `state` SSE frame whose `workspaces` summaries reflect the
// new revision and control-panel side. Guards against layout mutations
// that persist but fail to refresh the SSE stream.
#[tokio::test]
async fn state_events_route_streams_workspace_layout_summary_updates() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());

    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let initial_state: StateResponse =
        serde_json::from_str(&initial_data).expect("initial SSE payload should parse");
    assert!(initial_state.workspaces.is_empty());

    let create_layout_body = serde_json::to_vec(&json!({
        "controlPanelSide": "left",
        "workspace": { "panes": [] }
    }))
    .expect("workspace layout body should serialize");
    let (save_status, _save_response): (StatusCode, WorkspaceLayoutResponse) = request_json(
        &app,
        Request::builder()
            .method("PUT")
            .uri("/api/workspaces/workspace-live")
            .header("content-type", "application/json")
            .body(Body::from(create_layout_body))
            .unwrap(),
    )
    .await;
    assert_eq!(save_status, StatusCode::OK);

    let saved_event = next_sse_event(&mut body).await;
    let (saved_name, saved_data) = parse_sse_event(&saved_event);
    assert_eq!(saved_name, "state");
    let saved_state: StateResponse =
        serde_json::from_str(&saved_data).expect("saved SSE payload should parse");
    assert_eq!(saved_state.workspaces.len(), 1);
    assert_eq!(saved_state.workspaces[0].id, "workspace-live");
    assert_eq!(saved_state.workspaces[0].revision, 1);
    assert_eq!(
        saved_state.workspaces[0].control_panel_side,
        WorkspaceControlPanelSide::Left
    );

    let update_layout_body = serde_json::to_vec(&json!({
        "controlPanelSide": "right",
        "workspace": {
            "panes": [
                {
                    "id": "pane-1",
                    "tabs": []
                }
            ]
        }
    }))
    .expect("updated workspace layout body should serialize");
    let (update_status, _update_response): (StatusCode, WorkspaceLayoutResponse) = request_json(
        &app,
        Request::builder()
            .method("PUT")
            .uri("/api/workspaces/workspace-live")
            .header("content-type", "application/json")
            .body(Body::from(update_layout_body))
            .unwrap(),
    )
    .await;
    assert_eq!(update_status, StatusCode::OK);

    let updated_event = next_sse_event(&mut body).await;
    let (updated_name, updated_data) = parse_sse_event(&updated_event);
    assert_eq!(updated_name, "state");
    let updated_state: StateResponse =
        serde_json::from_str(&updated_data).expect("updated SSE payload should parse");
    assert_eq!(updated_state.workspaces.len(), 1);
    assert_eq!(updated_state.workspaces[0].id, "workspace-live");
    assert_eq!(updated_state.workspaces[0].revision, 2);
    assert_eq!(
        updated_state.workspaces[0].control_panel_side,
        WorkspaceControlPanelSide::Right
    );

    let (delete_status, _delete_response): (StatusCode, WorkspaceLayoutsResponse) = request_json(
        &app,
        Request::builder()
            .method("DELETE")
            .uri("/api/workspaces/workspace-live")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(delete_status, StatusCode::OK);

    let deleted_event = next_sse_event(&mut body).await;
    let (deleted_name, deleted_data) = parse_sse_event(&deleted_event);
    assert_eq!(deleted_name, "state");
    let deleted_state: StateResponse =
        serde_json::from_str(&deleted_data).expect("deleted SSE payload should parse");
    assert!(deleted_state.workspaces.is_empty());
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins `GET /api/events` — asserts that creating an orchestrator
// instance republishes the full `state` frame (including the new
// instance and its session fan-out), and that pausing it emits a
// `delta` frame with `type: "orchestratorsUpdated"` listing the
// referenced sessions. Guards against orchestrator SSE routing
// that drops status transitions or session references.
#[tokio::test]
async fn state_events_route_streams_orchestrator_creation_state_and_live_orchestrator_deltas() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let project_root = state
        .test_temp_root_path()
        .expect("HTTP route tests should own a shared test temp root")
        .join(format!("orchestrator-events-route-{}", Uuid::new_v4()));
    fs::create_dir_all(&project_root).expect("events project root should exist");
    let project_id = create_test_project(&state, &project_root, "Events Orchestrator Project");
    let template = state
        .create_orchestrator_template(sample_orchestrator_template_draft())
        .expect("template should be created")
        .template;
    let app = app_router(state.clone());
    let response = request_response(
        &app,
        Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = Box::pin(response.into_body().into_data_stream());

    let initial_event = next_sse_event(&mut body).await;
    let (initial_name, initial_data) = parse_sse_event(&initial_event);
    assert_eq!(initial_name, "state");
    let initial_state: StateResponse =
        serde_json::from_str(&initial_data).expect("initial SSE payload should parse");
    assert!(initial_state.orchestrators.is_empty());

    let created = state
        .create_orchestrator_instance(CreateOrchestratorInstanceRequest {
            template_id: template.id,
            project_id: Some(project_id),
            template: None,
        })
        .expect("orchestrator instance should be created");
    let instance_id = created.orchestrator.id.clone();
    let created_session_ids = created
        .orchestrator
        .session_instances
        .iter()
        .map(|instance| instance.session_id.clone())
        .collect::<Vec<_>>();

    let created_event = next_sse_event(&mut body).await;
    let (created_name, created_data) = parse_sse_event(&created_event);
    assert_eq!(created_name, "state");
    let created_state: StateResponse =
        serde_json::from_str(&created_data).expect("create SSE payload should parse");
    let created_orchestrator = created_state
        .orchestrators
        .iter()
        .find(|instance| instance.id == instance_id)
        .expect("create SSE state should include the orchestrator instance");
    assert_eq!(
        created_orchestrator.status,
        OrchestratorInstanceStatus::Running
    );
    for session_id in &created_session_ids {
        assert!(
            created_state
                .sessions
                .iter()
                .any(|session| session.id == *session_id),
            "create SSE state should include orchestrator session {session_id}"
        );
    }

    state
        .pause_orchestrator_instance(&instance_id)
        .expect("pause route should update orchestrator state");

    let delta_event = next_sse_event(&mut body).await;
    let (delta_name, delta_data) = parse_sse_event(&delta_event);
    assert_eq!(delta_name, "delta");
    let delta: Value = serde_json::from_str(&delta_data).expect("delta SSE payload should parse");
    assert_eq!(delta["type"], "orchestratorsUpdated");
    assert!(
        delta["orchestrators"]
            .as_array()
            .is_some_and(|instances| instances.iter().any(|instance| {
                instance["id"] == Value::String(instance_id.clone())
                    && instance["status"] == Value::String("paused".to_owned())
            }))
    );
    let delta_session_ids = delta["sessions"]
        .as_array()
        .expect("orchestrator delta should include referenced sessions")
        .iter()
        .map(|session| {
            session["id"]
                .as_str()
                .expect("delta session should include an ID")
                .to_owned()
        })
        .collect::<HashSet<_>>();
    assert_eq!(
        delta_session_ids,
        created_session_ids.into_iter().collect::<HashSet<_>>()
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

// Pins `GET /api/sessions/{id}/codex/mcp-servers` to the app-server's
// paginated `mcpServerStatus/list` contract. The response intentionally keeps
// only display metadata; input schemas and other raw MCP protocol fields must
// not leak through this composer-facing endpoint.
#[test]
fn codex_mcp_request_timeout_enforces_the_shared_deadline() {
    let expired_deadline = std::time::Instant::now()
        .checked_sub(Duration::from_millis(1))
        .expect("test deadline should be representable");
    assert!(
        codex_mcp_request_timeout(expired_deadline).is_err(),
        "an elapsed overall deadline must reject the next page"
    );

    let distant_deadline = std::time::Instant::now() + Duration::from_secs(120);
    let timeout = codex_mcp_request_timeout(distant_deadline)
        .expect("a future deadline should allow another request");
    assert!(timeout > Duration::ZERO);
    assert!(timeout <= CODEX_MCP_STATUS_TIMEOUT);
}

#[tokio::test]
async fn codex_mcp_servers_route_paginates_and_sanitizes_status() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let (runtime, input_rx, _process) = test_shared_codex_runtime("shared-codex-mcp-status");
    install_single_wire_codex_fixture(&state, Some(runtime));

    let server = std::thread::spawn(move || {
        for expected_cursor in [None, Some("page-2")] {
            let command = recv_within_guard(&input_rx, "Codex MCP status request should arrive")
                .expect("Codex MCP status request should arrive");
            match command {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    params,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, "mcpServerStatus/list");
                    assert_eq!(params["detail"], "toolsAndAuthOnly");
                    assert_eq!(params["limit"], 100);
                    assert_eq!(
                        params.get("cursor").and_then(Value::as_str),
                        expected_cursor
                    );
                    let result = if expected_cursor.is_none() {
                        json!({
                            "data": [{
                                "name": "zeta",
                                "authStatus": "oAuth",
                                "tools": {
                                    "write": {
                                        "name": "write",
                                        "title": "Write",
                                        "description": "Writes a value",
                                        "inputSchema": {"type": "object"}
                                    },
                                    "read": {
                                        "name": "read",
                                        "description": "Reads a value",
                                        "inputSchema": {"type": "object"}
                                    }
                                },
                                "resources": [{"uri": "secret://not-forwarded"}]
                            }],
                            "nextCursor": "page-2"
                        })
                    } else {
                        json!({
                            "data": [{
                                "name": "alpha",
                                "authStatus": "notLoggedIn",
                                "tools": {}
                            }],
                            "nextCursor": null
                        })
                    };
                    let _ = response_tx.send(Ok(result));
                }
                _ => panic!("expected shared Codex JSON-RPC request"),
            }
        }
    });

    let app = app_router(state);
    let (status, response): (StatusCode, CodexMcpServersResponse) = request_json(
        &app,
        Request::get(format!("/api/sessions/{session_id}/codex/mcp-servers"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        CodexMcpServersResponse {
            servers: vec![
                CodexMcpServerStatus {
                    name: "alpha".to_owned(),
                    auth_status: "notLoggedIn".to_owned(),
                    tools: Vec::new(),
                },
                CodexMcpServerStatus {
                    name: "zeta".to_owned(),
                    auth_status: "oAuth".to_owned(),
                    tools: vec![
                        CodexMcpToolSummary {
                            name: "read".to_owned(),
                            title: None,
                            description: Some("Reads a value".to_owned()),
                        },
                        CodexMcpToolSummary {
                            name: "write".to_owned(),
                            title: Some("Write".to_owned()),
                            description: Some("Writes a value".to_owned()),
                        },
                    ],
                },
            ],
        }
    );
    join_test_server(server);
}

#[tokio::test]
async fn codex_mcp_servers_route_bounds_unfinished_pagination() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let (runtime, input_rx, _process) = test_shared_codex_runtime("shared-codex-mcp-limit");
    install_single_wire_codex_fixture(&state, Some(runtime));

    let server = std::thread::spawn(move || {
        for page_index in 0..CODEX_MCP_STATUS_MAX_PAGES {
            let command =
                recv_within_guard(&input_rx, "bounded Codex MCP status request should arrive")
                    .expect("bounded Codex MCP status request should arrive");
            match command {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    params,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, "mcpServerStatus/list");
                    let expected_cursor = (page_index > 0).then(|| format!("cursor-{page_index}"));
                    assert_eq!(
                        params.get("cursor").and_then(Value::as_str),
                        expected_cursor.as_deref()
                    );
                    let _ = response_tx.send(Ok(json!({
                        "data": [],
                        "nextCursor": format!("cursor-{}", page_index + 1)
                    })));
                }
                _ => panic!("expected shared Codex JSON-RPC request"),
            }
        }
    });

    let app = app_router(state);
    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::get(format!("/api/sessions/{session_id}/codex/mcp-servers"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response["error"].as_str(),
        Some("Codex MCP status exceeded the pagination safety limit")
    );
    join_test_server(server);
}

#[tokio::test]
async fn codex_mcp_servers_route_rejects_a_repeated_pagination_cursor() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    let (runtime, input_rx, _process) =
        test_shared_codex_runtime("shared-codex-mcp-repeated-cursor");
    install_single_wire_codex_fixture(&state, Some(runtime));

    let server = std::thread::spawn(move || {
        for expected_cursor in [None, Some("loop")] {
            let command = recv_within_guard(&input_rx, "Codex MCP status request should arrive")
                .expect("Codex MCP status request should arrive");
            match command {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    params,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, "mcpServerStatus/list");
                    assert_eq!(
                        params.get("cursor").and_then(Value::as_str),
                        expected_cursor
                    );
                    let _ = response_tx.send(Ok(json!({
                        "data": [],
                        "nextCursor": "loop"
                    })));
                }
                _ => panic!("expected shared Codex JSON-RPC request"),
            }
        }
    });

    let app = app_router(state);
    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::get(format!("/api/sessions/{session_id}/codex/mcp-servers"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response["error"].as_str(),
        Some("Codex MCP status pagination repeated a cursor")
    );
    join_test_server(server);
}

#[tokio::test]
async fn codex_mcp_servers_route_proxies_remote_sessions_to_their_owner() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let remote = RemoteConfig {
        id: "ssh-mcp".to_owned(),
        name: "SSH MCP".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_project_id = create_test_remote_project(
        &state,
        &remote,
        "/remote/repo",
        "Remote Project",
        "remote-project-1",
    );
    let remote_session = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    )
    .sessions
    .into_iter()
    .find(|session| session.agent == Agent::Codex)
    .expect("sample remote state should contain a Codex session");
    let remote_session_id = remote_session.id.clone();
    let local_session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let local_session_id = upsert_remote_proxy_session_record(
            &mut inner,
            &remote.id,
            &remote_session,
            Some(local_project_id),
        );
        state
            .commit_locked(&mut inner)
            .expect("remote proxy session should persist");
        local_session_id
    };

    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let requests_for_server = requests.clone();
    let expected_request_prefix =
        format!("GET /api/sessions/{remote_session_id}/codex/mcp-servers ");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test listener should bind");
    let port = listener.local_addr().expect("listener addr").port();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let mut stream = accept_test_connection(&listener, "remote MCP proxy listener");
            let request = read_test_http_request(&mut stream);
            requests_for_server
                .lock()
                .expect("requests mutex poisoned")
                .push(request.request_line.clone());

            if request.request_line.starts_with("GET /api/health ") {
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                );
            } else if request.request_line.starts_with(&expected_request_prefix) {
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"servers":[{"name":"remote-mcp","authStatus":"oAuth","tools":[]}]}"#,
                );
            } else {
                panic!("unexpected request: {}", request.request_line);
            }
        }
    });
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let app = app_router(state);
    let (status, response): (StatusCode, CodexMcpServersResponse) = request_json(
        &app,
        Request::get(format!(
            "/api/sessions/{local_session_id}/codex/mcp-servers"
        ))
        .body(Body::empty())
        .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        CodexMcpServersResponse {
            servers: vec![CodexMcpServerStatus {
                name: "remote-mcp".to_owned(),
                auth_status: "oAuth".to_owned(),
                tools: Vec::new(),
            }],
        }
    );
    let requests = requests.lock().expect("requests mutex poisoned");
    assert!(
        requests.iter().any(|request| request.starts_with(&format!(
            "GET /api/sessions/{remote_session_id}/codex/mcp-servers "
        ))),
        "expected the remote session id in proxied requests, saw {requests:?}"
    );
    drop(requests);
    join_test_server(server);
}

#[tokio::test]
async fn codex_mcp_servers_route_rejects_non_codex_sessions() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Gemini);
    let app = app_router(state);

    let response = request_response(
        &app,
        Request::get(format!("/api/sessions/{session_id}/codex/mcp-servers"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// Pins `POST /api/sessions/{id}/codex/thread/{archive,unarchive,rollback}`
// — asserts each action returns 200 OK with a `StateResponse` whose
// session reflects the new `codex_thread_state`, and that rollback
// replaces stale local messages with the freshly-returned thread
// history. Guards against handler drift in the JSON-RPC thread action
// routes and their session-state synchronisation.
#[tokio::test]
async fn codex_thread_action_routes_update_session_state() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    state
        .set_external_session_id(&session_id, "thread-live".to_owned())
        .unwrap();
    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: state.allocate_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "stale local message".to_owned(),
                expanded_text: None,
                source: None,
            },
        )
        .unwrap();
    let (runtime, input_rx, _process) = test_shared_codex_runtime("shared-codex-route-actions");
    install_single_wire_codex_fixture(&state, Some(runtime));

    let (request_started_tx, request_started_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for expected_method in ["thread/archive", "thread/unarchive", "thread/rollback"] {
            request_started_rx
                .recv()
                .expect("matching Codex thread action request should start");
            let command = recv_within_guard(&input_rx, "Codex thread action should arrive")
                .expect("Codex thread action should arrive");
            match command {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    params,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, expected_method);
                    assert_eq!(params["threadId"], "thread-live");
                    if method == "thread/rollback" {
                        assert_eq!(params["numTurns"], 2);
                        let _ = response_tx.send(Ok(json!({
                            "thread": {
                                "preview": "Rolled back preview",
                                "turns": [
                                    {
                                        "id": "turn-rollback",
                                        "status": "completed",
                                        "items": [
                                            {
                                                "id": "rollback-user",
                                                "type": "userMessage",
                                                "content": [
                                                    {
                                                        "type": "text",
                                                        "text": "Current diff state"
                                                    }
                                                ]
                                            },
                                            {
                                                "id": "rollback-agent",
                                                "type": "agentMessage",
                                                "text": "Rollback synced."
                                            }
                                        ]
                                    }
                                ]
                            }
                        })));
                        continue;
                    }
                    let _ = response_tx.send(Ok(json!({})));
                }
                _ => panic!("expected shared Codex JSON-RPC request"),
            }
        }
    });

    let app = app_router(state.clone());
    request_started_tx
        .send(())
        .expect("archive request start should be observed");
    let (archive_status, archive_response): (StatusCode, StateResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{session_id}/codex/thread/archive"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(archive_status, StatusCode::OK);
    let archived_session = archive_response
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("updated session should be present");
    assert_eq!(
        archived_session.codex_thread_state,
        Some(CodexThreadState::Archived)
    );

    request_started_tx
        .send(())
        .expect("unarchive request start should be observed");
    let (unarchive_status, unarchive_response): (StatusCode, StateResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{session_id}/codex/thread/unarchive"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(unarchive_status, StatusCode::OK);
    let restored_session = unarchive_response
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("updated session should be present");
    assert_eq!(
        restored_session.codex_thread_state,
        Some(CodexThreadState::Active)
    );

    request_started_tx
        .send(())
        .expect("rollback request start should be observed");
    let (rollback_status, rollback_response): (StatusCode, StateResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{session_id}/codex/thread/rollback"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"numTurns":2}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(rollback_status, StatusCode::OK);
    let rollback_session = rollback_response
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("updated session should be present");
    assert_eq!(rollback_session.message_count, 2);
    let rollback_session = state
        .get_session(&session_id)
        .expect("rolled back session should hydrate")
        .session;
    assert!(matches!(
        rollback_session.messages.first(),
        Some(Message::Text { author: Author::You, text, .. }) if text == "Current diff state"
    ));
    assert!(matches!(
        rollback_session.messages.get(1),
        Some(Message::Text { author: Author::Assistant, text, .. }) if text == "Rollback synced."
    ));
    assert!(!rollback_session.messages.iter().any(
        |message| matches!(message, Message::Markdown { title, .. }
            if title == "Archived Codex thread"
                || title == "Restored Codex thread"
                || title == "Rolled back Codex thread")
    ));
    assert!(!rollback_session.messages.iter().any(
        |message| matches!(message, Message::Text { text, .. } if text == "stale local message")
    ));
}

// Pins `POST /api/sessions/{id}/codex/thread/rollback` — asserts that when
// Codex returns missing, malformed, or unprojectable non-empty `turns`, the
// handler still replies 200 OK with a `StateResponse`, preserves the existing
// local history and its original timestamps, and appends the `Markdown` notice
// explaining the missing thread payload. Each distinct unavailable payload runs
// once.
#[tokio::test]
async fn codex_thread_rollback_route_falls_back_when_history_is_unavailable() {
    for (label, thread_payload) in [
        ("missing-turns", json!({ "preview": "Fallback preview" })),
        (
            "malformed-turn-missing-items",
            json!({ "turns": [{ "status": "completed" }] }),
        ),
        (
            "unprojectable-nonempty-turns",
            json!({ "turns": [{ "items": [] }] }),
        ),
    ] {
        let state = test_app_state();
        let _files = HttpRouteTestFiles::capture(&state);
        let session_id = test_session_id(&state, Agent::Codex);
        state
            .set_external_session_id(&session_id, "thread-live".to_owned())
            .unwrap();
        let original_timestamp = "09:42:17";
        state
            .push_message(
                &session_id,
                Message::Text {
                    attachments: Vec::new(),
                    id: state.allocate_message_id(),
                    timestamp: original_timestamp.to_owned(),
                    author: Author::Assistant,
                    text: format!("local history {label}"),
                    expanded_text: None,
                    source: None,
                },
            )
            .unwrap();
        let (runtime, input_rx, _process) =
            test_shared_codex_runtime(&format!("shared-codex-route-rollback-{label}"));
        install_single_wire_codex_fixture(&state, Some(runtime));

        let payload = thread_payload.clone();
        std::thread::spawn(move || {
            let command = recv_within_guard(&input_rx, "Codex rollback command should arrive")
                .expect("Codex rollback command should arrive");
            match command {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    params,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, "thread/rollback");
                    assert_eq!(params["threadId"], "thread-live");
                    assert_eq!(params["numTurns"], 1);
                    let _ = response_tx.send(Ok(json!({ "thread": payload })));
                }
                _ => panic!("expected shared Codex JSON-RPC request"),
            }
        });

        let app = app_router(state.clone());
        let (status, response): (StatusCode, StateResponse) = request_json(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/codex/thread/rollback"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"numTurns":1}"#))
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "case {label}");
        let session = response
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .expect("updated session should be present");
        assert_eq!(session.message_count, 2, "case {label}");
        let hydrated = state
            .get_session(&session_id)
            .expect("rolled back fallback session should hydrate")
            .session;
        assert!(
            matches!(
                hydrated.messages.first(),
                Some(Message::Text { text, timestamp, .. })
                    if text == &format!("local history {label}") && timestamp == original_timestamp
            ),
            "case {label}: local transcript and original timestamp must be preserved"
        );
        assert!(
            matches!(
                hydrated.messages.last(),
                Some(Message::Markdown { title, markdown, .. })
                    if title == "Rolled back Codex thread"
                        && markdown.contains("Codex did not return the updated thread history")
            ),
            "case {label}: fallback notice must be appended"
        );
    }
}

// Pins `POST /api/sessions/{id}/codex/thread/rollback` when Codex confirms zero
// remaining turns with an explicit empty `turns: []` array — asserts the
// discarded transcript, prompt history, and stale preview are cleared both in
// the response and after reloading persisted state from SQLite.
#[tokio::test]
async fn codex_thread_rollback_route_clears_transcript_and_persists_empty_reload_on_empty_turns() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let session_id = test_session_id(&state, Agent::Codex);
    state
        .set_external_session_id(&session_id, "thread-live".to_owned())
        .unwrap();
    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: state.allocate_message_id(),
                timestamp: "10:00:01".to_owned(),
                author: Author::You,
                text: "discarded prompt".to_owned(),
                expanded_text: None,
                source: None,
            },
        )
        .unwrap();
    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: state.allocate_message_id(),
                timestamp: "10:00:02".to_owned(),
                author: Author::Assistant,
                text: "discarded reply".to_owned(),
                expanded_text: None,
                source: None,
            },
        )
        .unwrap();
    let (runtime, input_rx, _process) =
        test_shared_codex_runtime("shared-codex-route-rollback-empty-turns");
    install_single_wire_codex_fixture(&state, Some(runtime));

    std::thread::spawn(move || {
        let command = recv_within_guard(&input_rx, "Codex rollback command should arrive")
            .expect("Codex rollback command should arrive");
        match command {
            CodexRuntimeCommand::JsonRpcRequest {
                method,
                params,
                response_tx,
                ..
            } => {
                assert_eq!(method, "thread/rollback");
                assert_eq!(params["threadId"], "thread-live");
                assert_eq!(params["numTurns"], 1);
                let _ = response_tx.send(Ok(json!({
                    "thread": {
                        "id": "thread-live",
                        "preview": "discarded prompt",
                        "turns": []
                    }
                })));
            }
            _ => panic!("expected shared Codex JSON-RPC request"),
        }
    });

    let app = app_router(state.clone());
    let (status, response): (StatusCode, StateResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{session_id}/codex/thread/rollback"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"numTurns":1}"#))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let session = response
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("updated session should be present");
    assert_eq!(session.message_count, 0);
    assert_eq!(session.preview, "Ready for a prompt.");
    assert_eq!(session.status, SessionStatus::Idle);

    let hydrated = state
        .get_session(&session_id)
        .expect("rolled back empty session should hydrate")
        .session;
    assert!(hydrated.messages.is_empty());
    assert!(hydrated.prompt_history.is_empty());
    assert_eq!(hydrated.message_count, 0);
    assert_eq!(hydrated.preview, "Ready for a prompt.");

    let workdir = state.default_workdir.clone();
    let persistence_path = state.persistence_path.as_ref().clone();
    let orchestrator_templates_path = state.orchestrator_templates_path.as_ref().clone();
    state.shutdown_persist_blocking();

    let reloaded = AppState::new_with_paths(workdir, persistence_path, orchestrator_templates_path)
        .expect("reloaded state should boot from persisted SQLite");
    let reloaded_session = reloaded
        .get_session(&session_id)
        .expect("reloaded empty session should exist")
        .session;
    assert!(
        reloaded_session.messages.is_empty(),
        "discarded messages must not reappear after reload"
    );
    assert!(reloaded_session.prompt_history.is_empty());
    assert_eq!(reloaded_session.message_count, 0);
    assert_eq!(reloaded_session.preview, "Ready for a prompt.");
    reloaded.shutdown_persist_blocking();
}

// Pins the narrow empty-turns rollback guard against a late `turns: []` reply:
// when a newer real prompt starts while `thread/rollback` is in flight, a late
// `turns: []` reply returns 409 Conflict without erasing the newer prompt,
// prompt history, assistant reply, or status — both while the newer turn is
// still `Active` and after it has already returned to `Idle` — and reload from
// SQLite preserves the newer transcript intact.
#[tokio::test]
async fn codex_thread_rollback_route_preserves_newer_prompt_when_empty_reply_arrives_late() {
    for (label, finish_turn_before_reply) in [("active-turn", false), ("returned-to-idle", true)] {
        let state = test_app_state();
        let _files = HttpRouteTestFiles::capture(&state);
        let session_id = test_session_id(&state, Agent::Codex);
        state
            .set_external_session_id(&session_id, "thread-live".to_owned())
            .unwrap();
        state
            .push_message(
                &session_id,
                Message::Text {
                    attachments: Vec::new(),
                    id: state.allocate_message_id(),
                    timestamp: "10:00:01".to_owned(),
                    author: Author::You,
                    text: "older prompt".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            )
            .unwrap();
        let (runtime, input_rx, _process) =
            test_shared_codex_runtime(&format!("shared-codex-route-rollback-late-empty-{label}"));
        install_single_wire_codex_fixture(&state, Some(runtime));

        let (rollback_in_flight_tx, rollback_in_flight_rx) = mpsc::channel();
        let (prompt_dispatched_tx, prompt_dispatched_rx) = mpsc::channel();
        let (release_rollback_tx, release_rollback_rx) = mpsc::channel();

        let runtime_thread = std::thread::spawn(move || {
            let first = recv_within_guard(&input_rx, "Codex rollback command should arrive")
                .expect("Codex rollback command should arrive");
            let rollback_response_tx = match first {
                CodexRuntimeCommand::JsonRpcRequest {
                    method,
                    params,
                    response_tx,
                    ..
                } => {
                    assert_eq!(method, "thread/rollback");
                    assert_eq!(params["threadId"], "thread-live");
                    assert_eq!(params["numTurns"], 1);
                    rollback_in_flight_tx
                        .send(())
                        .expect("rollback in-flight signal should send");
                    response_tx
                }
                _ => panic!("expected shared Codex JSON-RPC rollback request"),
            };

            let second = recv_within_guard(&input_rx, "concurrent prompt should reach Codex")
                .expect("concurrent prompt should reach Codex");
            match second {
                CodexRuntimeCommand::Prompt { command, .. } => {
                    prompt_dispatched_tx
                        .send(command.prompt)
                        .expect("dispatched prompt signal should send");
                }
                _ => panic!("expected Codex prompt while rollback is in flight"),
            }

            recv_within_guard(
                &release_rollback_rx,
                "rollback release signal should arrive",
            )
            .expect("rollback release signal should arrive");
            let _ = rollback_response_tx.send(Ok(json!({
                "thread": {
                    "id": "thread-live",
                    "preview": "older prompt",
                    "turns": []
                }
            })));
        });

        let app = app_router(state.clone());
        let rollback_app = app.clone();
        let rollback_session_id = session_id.clone();
        let rollback_task = tokio::spawn(async move {
            request_json::<Value>(
                &rollback_app,
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/sessions/{rollback_session_id}/codex/thread/rollback"
                    ))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"numTurns":1}"#))
                    .unwrap(),
            )
            .await
        });

        tokio::task::spawn_blocking(move || {
            recv_within_guard(
                &rollback_in_flight_rx,
                "rollback should enter RPC before concurrent prompt",
            )
            .expect("rollback should enter RPC before concurrent prompt");
        })
        .await
        .expect("rollback in-flight waiter should join cleanly");

        let newer_prompt_text = format!("newer prompt {label}");
        let (send_status, _): (StatusCode, StateResponse) = request_json(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/messages"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "text": newer_prompt_text }).to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(send_status, StatusCode::ACCEPTED, "case {label}");

        let dispatched_prompt = tokio::task::spawn_blocking(move || {
            recv_within_guard(
                &prompt_dispatched_rx,
                "newer prompt should reach Codex runtime",
            )
            .expect("newer prompt should reach Codex runtime")
        })
        .await
        .expect("dispatched prompt waiter should join cleanly");
        assert_eq!(dispatched_prompt, newer_prompt_text, "case {label}");

        if finish_turn_before_reply {
            state
                .push_message(
                    &session_id,
                    Message::Text {
                        attachments: Vec::new(),
                        id: state.allocate_message_id(),
                        timestamp: "10:00:05".to_owned(),
                        author: Author::Assistant,
                        text: format!("newer reply {label}"),
                        expanded_text: None,
                        source: None,
                    },
                )
                .unwrap();
            let runtime_token = {
                let inner = state.inner.lock().expect("state mutex poisoned");
                let index = inner
                    .find_session_index(&session_id)
                    .expect("session should exist");
                inner.sessions[index]
                    .runtime
                    .runtime_token()
                    .expect("active Codex turn should have a runtime token")
            };
            state
                .finish_turn_ok_if_runtime_matches(&session_id, &runtime_token)
                .expect("newer turn should complete cleanly");
            assert_eq!(
                state
                    .get_session(&session_id)
                    .expect("completed session should hydrate")
                    .session
                    .status,
                SessionStatus::Idle,
                "case {label}: session should be back to Idle before late rollback reply"
            );
        }

        release_rollback_tx
            .send(())
            .expect("rollback release should send");
        let (rollback_status, rollback_error) = rollback_task
            .await
            .expect("rollback route task should join cleanly");
        runtime_thread
            .join()
            .expect("fake Codex runtime thread should finish cleanly");

        let hydrated = state
            .get_session(&session_id)
            .expect("session should hydrate after late empty rollback")
            .session;
        assert_eq!(
            rollback_status,
            StatusCode::CONFLICT,
            "case {label}: status={rollback_status} messages={} status_after={:?}",
            hydrated.messages.len(),
            hydrated.status
        );
        let error_message = rollback_error
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            error_message.contains("changed") && error_message.contains("refresh"),
            "case {label}: conflict error should explain stale session and refresh: {error_message}"
        );

        let expected_status = if finish_turn_before_reply {
            SessionStatus::Idle
        } else {
            SessionStatus::Active
        };
        assert_eq!(hydrated.status, expected_status, "case {label}");
        assert!(
            hydrated.messages.iter().any(|message| matches!(
                message,
                Message::Text { author: Author::You, text, .. } if text == &newer_prompt_text
            )),
            "case {label}: newer prompt must remain in transcript"
        );
        if finish_turn_before_reply {
            assert!(
                hydrated.messages.iter().any(|message| matches!(
                    message,
                    Message::Text { author: Author::Assistant, text, .. }
                        if text == &format!("newer reply {label}")
                )),
                "case {label}: newer assistant reply must remain in transcript"
            );
        }
        assert!(
            !hydrated.messages.iter().any(|message| matches!(
                message,
                Message::Markdown { title, .. } if title == "Rolled back Codex thread"
            )),
            "case {label}: stale empty rollback must not append a missing-history notice"
        );
        assert!(
            hydrated
                .prompt_history
                .iter()
                .any(|entry| entry == &newer_prompt_text),
            "case {label}: newer prompt must remain in prompt_history"
        );

        let workdir = state.default_workdir.clone();
        let persistence_path = state.persistence_path.as_ref().clone();
        let orchestrator_templates_path = state.orchestrator_templates_path.as_ref().clone();
        state.shutdown_persist_blocking();

        let reloaded =
            AppState::new_with_paths(workdir, persistence_path, orchestrator_templates_path)
                .expect("reloaded state should boot from persisted SQLite");
        let reloaded_session = reloaded
            .get_session(&session_id)
            .expect("reloaded session should exist")
            .session;
        assert!(
            reloaded_session.messages.iter().any(|message| matches!(
                message,
                Message::Text { author: Author::You, text, .. } if text == &newer_prompt_text
            )),
            "case {label}: newer prompt must survive SQLite reload"
        );
        if finish_turn_before_reply {
            assert!(
                reloaded_session.messages.iter().any(|message| matches!(
                    message,
                    Message::Text { author: Author::Assistant, text, .. }
                        if text == &format!("newer reply {label}")
                )),
                "case {label}: newer assistant reply must survive SQLite reload"
            );
        }
        assert!(
            reloaded_session
                .prompt_history
                .iter()
                .any(|entry| entry == &newer_prompt_text),
            "case {label}: newer prompt_history must survive SQLite reload"
        );
        reloaded.shutdown_persist_blocking();
    }
}

// Pins `POST /api/sessions/{id}/codex/thread/rollback` through a remote proxy:
// after the owner confirms zero remaining turns and returns a transcript-free
// `StateResponse` summary with `messageCount: 0`, the proxy clears cached
// prompt history so subsequent targeted `GET /api/sessions/{id}` and SQLite
// reload do not resurrect discarded prompts.
#[tokio::test]
async fn remote_proxy_codex_rollback_to_empty_clears_cached_prompt_history_across_get_and_reload() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-rollback".to_owned(),
        name: "SSH Rollback".to_owned(),
        transport: RemoteTransport::Ssh,
        host: Some("rollback.example".to_owned()),
        port: Some(22),
        user: Some("greg".to_owned()),
        enabled: true,
    };
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        inner.preferences.remotes.push(remote.clone());
        state.commit_locked(&mut inner).unwrap();
    }
    let _local_project_id = create_test_remote_project(
        &state,
        &remote,
        "/remote/repo",
        "Remote Rollback Project",
        "remote-project-1",
    );

    let mut initial_state = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    );
    let mut hydrated_remote_session = initial_state
        .sessions
        .iter()
        .find(|session| session.id == "remote-session-1")
        .expect("sample remote session should exist")
        .clone();
    hydrated_remote_session.agent = Agent::Codex;
    hydrated_remote_session.claude_approval_mode = None;
    hydrated_remote_session.claude_effort = None;
    hydrated_remote_session.approval_policy = Some(default_codex_approval_policy());
    hydrated_remote_session.reasoning_effort = Some(default_codex_reasoning_effort());
    hydrated_remote_session.sandbox_mode = Some(default_codex_sandbox_mode());
    hydrated_remote_session.status = SessionStatus::Idle;
    hydrated_remote_session.messages = vec![
        Message::Text {
            attachments: Vec::new(),
            id: "remote-msg-1".to_owned(),
            timestamp: "10:00:01".to_owned(),
            author: Author::You,
            text: "Discarded remote prompt".to_owned(),
            expanded_text: None,
            source: None,
        },
        Message::Text {
            attachments: Vec::new(),
            id: "remote-msg-2".to_owned(),
            timestamp: "10:00:02".to_owned(),
            author: Author::Assistant,
            text: "Discarded remote reply".to_owned(),
            expanded_text: None,
            source: None,
        },
    ]
    .into();
    hydrated_remote_session.message_count = 2;
    hydrated_remote_session.messages_loaded = true;
    hydrated_remote_session.prompt_history = vec!["Discarded remote prompt".to_owned()];
    hydrated_remote_session.prompt_history_redacted = false;
    hydrated_remote_session.preview = "Discarded remote reply".to_owned();
    hydrated_remote_session.session_mutation_stamp = Some(10);
    for session in &mut initial_state.sessions {
        if session.id == "remote-session-1" {
            *session = hydrated_remote_session.clone();
        }
    }
    state
        .apply_remote_state_snapshot(&remote.id, initial_state.clone().into_state_response())
        .expect("initial remote snapshot should apply");
    crate::tests::remote::materialize_remote_proxy_session_transcript_for_test(
        &state,
        &remote,
        &hydrated_remote_session,
    );
    let proxy_session_id = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .sessions
            .iter()
            .find(|record| record.remote_session_id.as_deref() == Some("remote-session-1"))
            .expect("remote proxy session should exist")
            .session
            .id
            .clone()
    };

    // Baseline: before rollback, targeted GET serves the hydrated prompt history.
    let app = app_router(state.clone());
    let (before_status, before_body) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{proxy_session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(before_status, StatusCode::OK);
    let before_session: SessionResponse =
        serde_json::from_value(before_body).expect("baseline session response should decode");
    assert_eq!(
        before_session.session.prompt_history,
        vec!["Discarded remote prompt".to_owned()]
    );
    assert!(!before_session.session.prompt_history_redacted);

    // Owner post-rollback summary: zero remaining turns, transcript-free StateResponse.
    let mut rolled_back_state = initial_state;
    rolled_back_state.revision += 1;
    for session in &mut rolled_back_state.sessions {
        if session.id == "remote-session-1" {
            session.messages = MessageSequence::default();
            session.message_count = 0;
            session.messages_loaded = true;
            session.prompt_history.clear();
            session.preview = "Ready for a prompt.".to_owned();
            session.session_mutation_stamp = Some(11);
        }
    }
    let rollback_summary_response =
        serde_json::to_value(rolled_back_state.into_state_response()).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener should bind");
    let port = listener.local_addr().unwrap().port();
    let captured_requests = Arc::new(Mutex::new(Vec::new()));
    let captured_for_server = Arc::clone(&captured_requests);
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let mut stream = accept_test_connection(&listener, "remote rollback listener");
            let request = read_test_http_request(&mut stream);
            captured_for_server
                .lock()
                .expect("captured requests mutex poisoned")
                .push((request.request_line.clone(), request.body));
            let body = if request.request_line.starts_with("GET /api/health ") {
                json!({"ok": true, "serverInstanceId": "remote-rollback-instance"})
            } else {
                assert_eq!(
                    request.request_line,
                    "POST /api/sessions/remote-session-1/codex/thread/rollback HTTP/1.1"
                );
                rollback_summary_response.clone()
            };
            write_test_http_response(
                &mut stream,
                StatusCode::OK,
                "application/json",
                &body.to_string(),
            );
        }
    });
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let pre_rollback_watermark = state
        .inner
        .lock()
        .expect("state mutex poisoned")
        .last_mutation_stamp;

    let (rollback_status, _) = request_json::<Value>(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{proxy_session_id}/codex/thread/rollback"
            ))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "numTurns": 1 }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rollback_status, StatusCode::OK);
    join_test_server(server);

    {
        let requests = captured_requests
            .lock()
            .expect("captured requests mutex poisoned");
        assert_eq!(requests.len(), 2, "one health check and one rollback POST");
        let sent_body: Value =
            serde_json::from_str(&requests[1].1).expect("rollback body should decode");
        assert_eq!(sent_body["numTurns"], 1);
    }

    // Verify the incremental persistence delta carries the cleared prompt history
    // (not only synchronous full-state persistence).
    let delta = collect_persist_delta_from_shared_state(&state.inner, pre_rollback_watermark);
    let changed_proxy = delta
        .changed_sessions
        .iter()
        .find(|record| record.session.id == proxy_session_id)
        .expect("empty rollback must select proxy session in persist delta");
    assert!(
        changed_proxy.persist_prompt_history,
        "empty rollback must stamp prompt_history for incremental delta persistence"
    );
    assert!(changed_proxy.session.prompt_history.is_empty());

    // Targeted GET must serve empty prompt history and empty messages without
    // returning discarded composer prompts.
    let (after_status, after_body) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{proxy_session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(after_status, StatusCode::OK);
    let after_session: SessionResponse =
        serde_json::from_value(after_body).expect("post-rollback session response should decode");
    assert_eq!(after_session.session.message_count, 0);
    assert!(after_session.session.messages.is_empty());
    assert!(after_session.session.messages_loaded);
    assert!(after_session.session.prompt_history.is_empty());
    assert!(!after_session.session.prompt_history_redacted);
    assert_eq!(after_session.session.preview, "Ready for a prompt.");

    // SQLite reload must also preserve the cleared prompt history.
    state.shutdown_persist_blocking();
    let reloaded = load_state(state.persistence_path.as_path())
        .expect("persisted SQLite state should load")
        .expect("persisted SQLite state should exist");
    let reloaded_record = reloaded
        .sessions
        .iter()
        .find(|record| record.session.id == proxy_session_id)
        .expect("reloaded remote proxy session should exist");
    assert_eq!(reloaded_record.session.message_count, 0);
    assert!(reloaded_record.session.messages.is_empty());
    assert!(
        reloaded_record.session.prompt_history.is_empty(),
        "reloaded remote proxy must not resurrect discarded prompt history"
    );

    // Also cover the redacted-session fallback branch of `apply_remote_session_to_record`.
    let mut redacted_session = hydrated_remote_session.clone();
    redacted_session.messages = MessageSequence::default();
    redacted_session.message_count = 0;
    redacted_session.messages_loaded = false;
    redacted_session.prompt_history.clear();
    redacted_session.prompt_history_redacted = true;
    redacted_session.session_mutation_stamp = Some(12);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&proxy_session_id)
            .expect("proxy session should exist");
        let record = inner.session_mut_by_index(index).unwrap();
        record.session.messages = hydrated_remote_session.messages.clone();
        record.session.message_count = 2;
        record.session.messages_loaded = true;
        record.session.prompt_history = vec!["Stale redacted prompt".to_owned()];
        record.session.session_mutation_stamp = Some(10);
        apply_remote_session_to_record(record, &remote.id, None, &redacted_session);
        assert!(record.session.messages.is_empty());
        assert!(record.session.messages_loaded);
        assert!(record.session.prompt_history.is_empty());
        assert_eq!(record.prompt_history_mutation_stamp, record.mutation_stamp);
    }
}

// Pins that a delayed older-revision empty rollback summary (rev 2) cannot
// overwrite a newer prompt hydrated through targeted GET (rev 3) whose
// per-session transcript watermark is already ahead of the summary.
#[tokio::test]
async fn delayed_remote_empty_rollback_summary_does_not_overwrite_newer_targeted_hydration() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-rollback-stale".to_owned(),
        name: "SSH Rollback Stale".to_owned(),
        transport: RemoteTransport::Ssh,
        host: Some("rollback-stale.example".to_owned()),
        port: Some(22),
        user: Some("greg".to_owned()),
        enabled: true,
    };
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        inner.preferences.remotes.push(remote.clone());
        state.commit_locked(&mut inner).unwrap();
    }
    let _local_project_id = create_test_remote_project(
        &state,
        &remote,
        "/remote/repo",
        "Remote Stale Rollback Project",
        "remote-project-1",
    );

    let mut rev1_state = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    );
    let mut base_session = rev1_state
        .sessions
        .iter()
        .find(|session| session.id == "remote-session-1")
        .expect("sample remote session should exist")
        .clone();
    base_session.agent = Agent::Codex;
    base_session.claude_approval_mode = None;
    base_session.claude_effort = None;
    base_session.approval_policy = Some(default_codex_approval_policy());
    base_session.reasoning_effort = Some(default_codex_reasoning_effort());
    base_session.sandbox_mode = Some(default_codex_sandbox_mode());
    base_session.status = SessionStatus::Idle;
    base_session.messages = MessageSequence::default();
    base_session.message_count = 2;
    base_session.messages_loaded = false;
    base_session.prompt_history.clear();
    base_session.session_mutation_stamp = Some(10);
    for session in &mut rev1_state.sessions {
        if session.id == "remote-session-1" {
            *session = base_session.clone();
        }
    }
    state
        .apply_remote_state_snapshot(&remote.id, rev1_state.clone().into_state_response())
        .expect("rev 1 remote snapshot should apply");
    let proxy_session_id = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .sessions
            .iter()
            .find(|record| record.remote_session_id.as_deref() == Some("remote-session-1"))
            .expect("remote proxy session should exist")
            .session
            .id
            .clone()
    };

    // Targeted GET hydrates a newer prompt at owner revision 3, advancing the
    // per-session transcript watermark to 3 while remote_applied_revisions stays at 1.
    let mut rev3_session = base_session;
    rev3_session.messages = vec![
        Message::Text {
            attachments: Vec::new(),
            id: "remote-msg-new-1".to_owned(),
            timestamp: "10:01:01".to_owned(),
            author: Author::You,
            text: "Newer hydrated prompt".to_owned(),
            expanded_text: None,
            source: None,
        },
        Message::Text {
            attachments: Vec::new(),
            id: "remote-msg-new-2".to_owned(),
            timestamp: "10:01:02".to_owned(),
            author: Author::Assistant,
            text: "Newer hydrated reply".to_owned(),
            expanded_text: None,
            source: None,
        },
    ]
    .into();
    rev3_session.message_count = 2;
    rev3_session.messages_loaded = true;
    rev3_session.prompt_history = vec!["Newer hydrated prompt".to_owned()];
    rev3_session.prompt_history_redacted = false;
    rev3_session.preview = "Newer hydrated reply".to_owned();
    rev3_session.session_mutation_stamp = Some(12);

    // Delayed empty rollback response from owner revision 2 (< rev 3).
    let mut rev2_empty_state = rev1_state;
    rev2_empty_state.revision = 2;
    for session in &mut rev2_empty_state.sessions {
        if session.id == "remote-session-1" {
            session.messages = MessageSequence::default();
            session.message_count = 0;
            session.messages_loaded = true;
            session.prompt_history.clear();
            session.preview = "Ready for a prompt.".to_owned();
            session.session_mutation_stamp = Some(11);
        }
    }
    let rev3_tail_body = serde_json::to_value(SessionResponse {
        revision: 3,
        session: rev3_session,
        server_instance_id: "remote-stale-instance".to_owned(),
    })
    .unwrap();
    let rev2_rollback_body = serde_json::to_value(rev2_empty_state.into_state_response()).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener should bind");
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        // Handle health probes plus the rev 3 targeted tail GET and delayed rev 2 rollback POST.
        loop {
            let mut stream = accept_test_connection(&listener, "stale rollback listener");
            let request = read_test_http_request(&mut stream);
            let (body, done) = if request.request_line.starts_with("GET /api/health ") {
                (
                    json!({"ok": true, "serverInstanceId": "remote-stale-instance"}),
                    false,
                )
            } else if request
                .request_line
                .starts_with("GET /api/sessions/remote-session-1")
            {
                (rev3_tail_body.clone(), false)
            } else {
                assert_eq!(
                    request.request_line,
                    "POST /api/sessions/remote-session-1/codex/thread/rollback HTTP/1.1"
                );
                (rev2_rollback_body.clone(), true)
            };
            write_test_http_response(
                &mut stream,
                StatusCode::OK,
                "application/json",
                &body.to_string(),
            );
            if done {
                break;
            }
        }
    });
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let app = app_router(state.clone());
    let (tail_status, tail_body) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{proxy_session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(tail_status, StatusCode::OK);
    let hydrated: SessionResponse =
        serde_json::from_value(tail_body).expect("rev 3 session response should decode");
    assert_eq!(
        hydrated.session.prompt_history,
        vec!["Newer hydrated prompt".to_owned()]
    );
    assert_eq!(hydrated.session.message_count, 2);

    // Delayed rev 2 empty rollback summary arrives after rev 3 hydration.
    let (rollback_status, _) = request_json::<Value>(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{proxy_session_id}/codex/thread/rollback"
            ))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "numTurns": 1 }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(rollback_status, StatusCode::OK);
    join_test_server(server);

    // Newer rev 3 transcript and prompt history must remain intact across GET and reload.
    let (after_status, after_body) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{proxy_session_id}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(after_status, StatusCode::OK);
    let after: SessionResponse =
        serde_json::from_value(after_body).expect("post-stale-rollback response should decode");
    assert_eq!(after.session.message_count, 2);
    assert_eq!(after.session.messages.len(), 2);
    assert!(after.session.messages_loaded);
    assert_eq!(
        after.session.prompt_history,
        vec!["Newer hydrated prompt".to_owned()]
    );
    assert_eq!(after.session.preview, "Newer hydrated reply");

    state.shutdown_persist_blocking();
    let reloaded = load_state(state.persistence_path.as_path())
        .expect("persisted SQLite state should load")
        .expect("persisted SQLite state should exist");
    let reloaded_record = reloaded
        .sessions
        .iter()
        .find(|record| record.session.id == proxy_session_id)
        .expect("reloaded remote proxy session should exist");
    assert_eq!(reloaded_record.session.message_count, 2);
    assert_eq!(
        reloaded_record.session.prompt_history,
        vec!["Newer hydrated prompt".to_owned()]
    );
}

// Pins that after a newer targeted hydration confirms an empty rollback (rev 4),
// a delayed older snapshot (rev 2) with a stale pre-rollback transcript cut
// cannot resurrect discarded count/preview/stamp or unclassify the proxy, while
// a later still-older snapshot (rev 3) whose transcript cut matches still
// applies non-conflicting summary metadata (`preview`) and preserves
// classification.
#[test]
fn delayed_remote_summary_preserves_newer_empty_rollback_and_applies_matching_metadata() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-rollback-reverse-stale".to_owned(),
        name: "SSH Rollback Reverse Stale".to_owned(),
        transport: RemoteTransport::Ssh,
        host: Some("rollback-reverse.example".to_owned()),
        port: Some(22),
        user: Some("greg".to_owned()),
        enabled: true,
    };
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        inner.preferences.remotes.push(remote.clone());
        state.commit_locked(&mut inner).unwrap();
    }
    let _local_project_id = create_test_remote_project(
        &state,
        &remote,
        "/remote/repo",
        "Remote Reverse Stale Rollback Project",
        "remote-project-1",
    );

    let mut rev1_state = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    );
    let mut base_session = rev1_state
        .sessions
        .iter()
        .find(|session| session.id == "remote-session-1")
        .expect("sample remote session should exist")
        .clone();
    base_session.agent = Agent::Codex;
    base_session.messages = MessageSequence::default();
    base_session.message_count = 2;
    base_session.messages_loaded = false;
    base_session.preview = "Initial pre-rollback reply".to_owned();
    base_session.session_mutation_stamp = Some(10);
    for session in &mut rev1_state.sessions {
        if session.id == "remote-session-1" {
            *session = base_session.clone();
        }
    }
    state
        .apply_remote_state_snapshot(&remote.id, rev1_state.clone().into_state_response())
        .expect("rev 1 remote snapshot should apply");
    let proxy_session_id = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .find_remote_session_index(&remote.id, "remote-session-1")
            .map(|index| inner.sessions[index].session.id.clone())
            .expect("remote proxy session should exist")
    };

    // Hydrate a newer confirmed empty rollback at owner revision 4 with
    // delegation-child classification.
    let mut rev4_cleared = base_session.clone();
    rev4_cleared.messages = MessageSequence::default();
    rev4_cleared.message_count = 0;
    rev4_cleared.messages_loaded = true;
    rev4_cleared.prompt_history.clear();
    rev4_cleared.preview = "Ready for a prompt.".to_owned();
    rev4_cleared.session_mutation_stamp = Some(13);
    rev4_cleared.parent_delegation_id = Some("owner-delegation".to_owned());
    let (port, _, server) = super::remote::spawn_remote_session_response_server(SessionResponse {
        revision: 4,
        server_instance_id: "remote-reverse-stale-instance".to_owned(),
        session: rev4_cleared,
    });
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );
    state
        .get_session(&proxy_session_id)
        .expect("rev 4 empty rollback hydration should succeed");
    join_test_server(server);

    // Delayed rev 2 snapshot with stale pre-rollback count/stamp must not
    // resurrect discarded state or unclassify the proxy.
    let mut rev2_stale = rev1_state.clone();
    rev2_stale.revision = 2;
    for session in &mut rev2_stale.sessions {
        if session.id == "remote-session-1" {
            session.message_count = 2;
            session.messages_loaded = false;
            session.preview = "Stale pre-rollback reply".to_owned();
            session.session_mutation_stamp = Some(12);
            session.parent_delegation_id = None;
        }
    }
    state
        .apply_remote_state_snapshot(&remote.id, rev2_stale.into_state_response())
        .expect("rev 2 stale snapshot should apply cleanly");
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&proxy_session_id)
            .expect("proxy session should exist");
        let record = &inner.sessions[index];
        assert_eq!(record.session.message_count, 0);
        assert!(record.session.messages.is_empty());
        assert!(record.session.messages_loaded);
        assert!(record.session.prompt_history.is_empty());
        assert_eq!(record.session.preview, "Ready for a prompt.");
        assert_eq!(record.session.session_mutation_stamp, Some(13));
        assert!(record.session.mirrored_delegation_child);
    }

    // Delayed rev 3 snapshot (< rev 4) whose transcript cut matches rev 4 still
    // updates non-conflicting summary metadata (`preview`) while keeping
    // classification.
    let mut rev3_matching_cut = rev1_state;
    rev3_matching_cut.revision = 3;
    for session in &mut rev3_matching_cut.sessions {
        if session.id == "remote-session-1" {
            session.message_count = 0;
            session.messages_loaded = true;
            session.preview = "Late matching summary".to_owned();
            session.session_mutation_stamp = Some(13);
            session.parent_delegation_id = None;
        }
    }
    state
        .apply_remote_state_snapshot(&remote.id, rev3_matching_cut.into_state_response())
        .expect("rev 3 matching-cut snapshot should apply cleanly");
    let published = state.summary_snapshot();
    let row = published
        .sessions
        .iter()
        .find(|row| row.id == proxy_session_id)
        .expect("published proxy summary should exist");
    assert_eq!(row.preview, "Late matching summary");
    assert_eq!(row.message_count, 0);
    assert!(
        published
            .mirrored_delegation_child_ids
            .contains(&proxy_session_id)
    );
}

// Pins `POST /api/sessions/{id}/codex/thread/fork` — asserts 201 Created
// with a `CreateSessionResponse` whose `session` carries the forked
// `external_session_id`, `CodexThreadState::Active`, and the hydrated
// user/agent messages rebuilt from the fake `thread/fork` JSON-RPC
// response. Guards against fork regressions that drop thread metadata
// or return the wrong status code.
#[tokio::test]
async fn codex_thread_fork_route_returns_created_response() {
    let state = test_app_state();
    let _files = HttpRouteTestFiles::capture(&state);
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Codex),
            name: Some("Codex Route Review".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: Some("gpt-5.4".to_owned()),
            approval_policy: Some(CodexApprovalPolicy::Never),
            reasoning_effort: Some(CodexReasoningEffort::Medium),
            sandbox_mode: Some(CodexSandboxMode::WorkspaceWrite),
            cursor_mode: None,
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .unwrap();
    state
        .set_external_session_id(&created.session_id, "thread-origin".to_owned())
        .unwrap();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&created.session_id)
            .expect("source Codex session should exist");
        inner.sessions[index].session.model_options =
            vec![SessionModelOption::plain("gpt-5.4", "gpt-5.4")];
    }

    let (runtime, input_rx, _process) = test_shared_codex_runtime("shared-codex-route-fork");
    install_single_wire_codex_fixture(&state, Some(runtime));

    std::thread::spawn(move || {
        let command = recv_within_guard(&input_rx, "Codex fork command should arrive")
            .expect("Codex fork command should arrive");
        match command {
            CodexRuntimeCommand::JsonRpcRequest {
                method,
                params,
                response_tx,
                ..
            } => {
                assert_eq!(method, "thread/fork");
                assert_eq!(params["threadId"], "thread-origin");
                let _ = response_tx.send(Ok(json!({
                    "thread": {
                        "id": "thread-forked",
                        "name": "Forked Review",
                        "preview": "Forked preview",
                        "turns": [
                            {
                                "id": "turn-forked",
                                "status": "completed",
                                "items": [
                                    {
                                        "id": "fork-user",
                                        "type": "userMessage",
                                        "content": [
                                            {
                                                "type": "text",
                                                "text": "Fork context"
                                            }
                                        ]
                                    },
                                    {
                                        "id": "fork-agent",
                                        "type": "agentMessage",
                                        "text": "Ready to continue."
                                    }
                                ]
                            }
                        ]
                    },
                    "model": "gpt-5.5",
                    "approvalPolicy": "on-request",
                    "sandbox": {
                        "type": "workspaceWrite"
                    },
                    "reasoningEffort": "high",
                    "cwd": "/tmp/forked",
                })));
            }
            _ => panic!("expected shared Codex JSON-RPC request"),
        }
    });

    let app = app_router(state);
    let (status, response): (StatusCode, CreateSessionResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{}/codex/thread/fork",
                created.session_id
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    let forked_session = &response.session;
    assert_eq!(response.session_id, forked_session.id);
    assert!(response.revision > 0);
    assert_eq!(
        forked_session.codex_thread_state,
        Some(CodexThreadState::Active)
    );
    assert_eq!(
        forked_session.external_session_id.as_deref(),
        Some("thread-forked")
    );
    assert!(matches!(
        forked_session.messages.first(),
        Some(Message::Text { author: Author::You, text, .. }) if text == "Fork context"
    ));
    assert!(matches!(
        forked_session.messages.get(1),
        Some(Message::Text { author: Author::Assistant, text, .. }) if text == "Ready to continue."
    ));
}
