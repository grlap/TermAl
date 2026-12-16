use super::*;

fn test_session_with_two_messages(state: &AppState) -> String {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner.create_session(
        Agent::Codex,
        Some("Marked".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let session_id = record.session.id.clone();
    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    let record = inner
        .session_mut_by_index(index)
        .expect("session index should be valid");
    push_message_on_record(
        record,
        Message::Text {
            attachments: Vec::new(),
            id: "message-1".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "First".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    push_message_on_record(
        record,
        Message::Text {
            attachments: Vec::new(),
            id: "message-2".to_owned(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: "Second".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    state.commit_locked(&mut inner).unwrap();
    session_id
}

fn test_marker_response(marker: ConversationMarker, revision: u64) -> ConversationMarkerResponse {
    ConversationMarkerResponse {
        marker,
        revision,
        server_instance_id: "remote-instance".to_owned(),
        session_mutation_stamp: Some(11),
    }
}

fn test_marker(
    id: &str,
    session_id: &str,
    message_id: &str,
    kind: ConversationMarkerKind,
) -> ConversationMarker {
    ConversationMarker {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
        kind,
        name: "Remote marker".to_owned(),
        body: None,
        color: "#3b82f6".to_owned(),
        message_id: message_id.to_owned(),
        message_index_hint: 0,
        end_message_id: None,
        end_message_index_hint: None,
        created_at: "2026-05-01 10:00:00".to_owned(),
        updated_at: "2026-05-01 10:00:00".to_owned(),
        created_by: ConversationMarkerAuthor::User,
    }
}

const INVALID_CONVERSATION_MARKER_COLORS: &[&str] = &[
    "url(https://example.test/marker)",
    "var(--signal-blue)",
    "expression(alert(1))",
    "linear-gradient(red, blue)",
    "<script>alert(1)</script>",
    "red",
    "transparent",
    r"\75 rl(https://example.test/marker)",
    "javascript:alert(1)",
    "#xyz",
    "#12",
    "#12345",
    "#1234567",
    "#123456789",
    "",
    "   ",
];

fn assert_marker_color_error(response: &Value) {
    assert_eq!(
        response["error"].as_str(),
        Some(CONVERSATION_MARKER_COLOR_ERROR),
        "unexpected response: {response}"
    );
}

fn marker_session_stamps(state: &AppState, session_id: &str) -> (u64, u64) {
    let inner = state.inner.lock().expect("state mutex poisoned");
    let index = inner
        .find_session_index(session_id)
        .expect("session should exist");
    (
        inner.last_mutation_stamp,
        inner.sessions[index].mutation_stamp,
    )
}

fn remote_proxy_session_with_message(state: &AppState, remote: &RemoteConfig) -> String {
    let local_project_id = create_test_remote_project(
        state,
        remote,
        "/remote/repo",
        "Remote Project",
        "remote-project-1",
    );
    let mut remote_session = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    )
    .sessions
    .into_iter()
    .find(|session| session.id == "remote-session-1")
    .expect("sample remote session should exist");
    remote_session.messages = (vec![Message::Text {
        attachments: Vec::new(),
        id: "remote-message-1".to_owned(),
        timestamp: stamp_now(),
        author: Author::Assistant,
        text: "Remote message".to_owned(),
        expanded_text: None,
        source: None,
    }])
    .into();
    remote_session.messages_loaded = true;
    remote_session.message_count = 1;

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
}

fn spawn_remote_marker_proxy_server(
    expected_request_prefix: &'static str,
    response_status: StatusCode,
    response_body: String,
) -> (
    u16,
    Arc<Mutex<Vec<(String, String)>>>,
    std::thread::JoinHandle<()>,
) {
    let requests = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let requests_for_server = requests.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test listener should bind");
    let port = listener.local_addr().expect("listener addr").port();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let mut stream = accept_test_connection(&listener, "remote marker proxy listener");
            let request = read_test_http_request(&mut stream);
            requests_for_server
                .lock()
                .expect("requests mutex poisoned")
                .push((request.request_line.clone(), request.body.clone()));

            if request.request_line.starts_with("GET /api/health ") {
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                );
                continue;
            }

            if request.request_line.starts_with(expected_request_prefix) {
                write_test_http_response(
                    &mut stream,
                    response_status,
                    "application/json",
                    &response_body,
                );
                continue;
            }

            panic!("unexpected request: {}", request.request_line);
        }
    });

    (port, requests, server)
}

fn spawn_remote_marker_create_server(
    response: ConversationMarkerResponse,
) -> (u16, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
    let response_body = serde_json::to_string(&response).expect("marker response should encode");
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let requests_for_server = requests.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test listener should bind");
    let port = listener.local_addr().expect("listener addr").port();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let mut stream = accept_test_connection(&listener, "remote marker listener");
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
                continue;
            }

            if request
                .request_line
                .starts_with("POST /api/sessions/remote-session-1/markers ")
            {
                write_test_http_response(
                    &mut stream,
                    StatusCode::CREATED,
                    "application/json",
                    &response_body,
                );
                continue;
            }

            panic!("unexpected request: {}", request.request_line);
        }
    });

    (port, requests, server)
}

#[test]
fn conversation_marker_crud_updates_session_and_publishes_deltas() {
    let state = test_app_state();
    let session_id = test_session_with_two_messages(&state);
    let mut delta_events = state.subscribe_delta_events();

    let created = state
        .create_conversation_marker(
            &session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Decision,
                name: " Decision point ".to_owned(),
                body: Some(" Keep the overview rail. ".to_owned()),
                color: "#3B82F6".to_owned(),
                message_id: "message-1".to_owned(),
                end_message_id: None,
            },
        )
        .expect("marker should be created");
    assert_eq!(created.marker.name, "Decision point");
    assert_eq!(
        created.marker.body.as_deref(),
        Some("Keep the overview rail.")
    );
    assert_eq!(created.marker.color, "#3b82f6");
    assert_eq!(created.marker.message_index_hint, 0);

    let payload = delta_events
        .try_recv()
        .expect("create marker should publish a delta");
    let delta: DeltaEvent = serde_json::from_str(&payload).expect("delta should deserialize");
    match delta {
        DeltaEvent::ConversationMarkerCreated {
            session_id: delta_session_id,
            marker,
            session_mutation_stamp,
            ..
        } => {
            assert_eq!(delta_session_id, session_id);
            assert_eq!(marker.id, created.marker.id);
            assert!(session_mutation_stamp.is_some());
        }
        _ => panic!("expected ConversationMarkerCreated delta"),
    }

    let listed = state
        .list_conversation_markers(&session_id)
        .expect("markers should list");
    assert_eq!(listed.markers.len(), 1);

    let updated = state
        .update_conversation_marker(
            &session_id,
            &created.marker.id,
            UpdateConversationMarkerRequest {
                kind: Some(ConversationMarkerKind::Checkpoint),
                name: Some("Checkpoint".to_owned()),
                body: Some(None),
                color: Some("#22c55e".to_owned()),
                message_id: None,
                end_message_id: Some(Some("message-2".to_owned())),
            },
        )
        .expect("marker should update");
    assert_eq!(updated.marker.kind, ConversationMarkerKind::Checkpoint);
    assert_eq!(updated.marker.body, None);
    assert_eq!(updated.marker.end_message_id.as_deref(), Some("message-2"));
    assert_eq!(updated.marker.end_message_index_hint, Some(1));

    let payload = delta_events
        .try_recv()
        .expect("update marker should publish a delta");
    let delta: DeltaEvent = serde_json::from_str(&payload).expect("delta should deserialize");
    match delta {
        DeltaEvent::ConversationMarkerUpdated { marker, .. } => {
            assert_eq!(marker.name, "Checkpoint");
        }
        _ => panic!("expected ConversationMarkerUpdated delta"),
    }

    let deleted = state
        .delete_conversation_marker(&session_id, &created.marker.id)
        .expect("marker should delete");
    assert_eq!(deleted.marker_id, created.marker.id);

    let payload = delta_events
        .try_recv()
        .expect("delete marker should publish a delta");
    let delta: DeltaEvent = serde_json::from_str(&payload).expect("delta should deserialize");
    match delta {
        DeltaEvent::ConversationMarkerDeleted { marker_id, .. } => {
            assert_eq!(marker_id, created.marker.id);
        }
        _ => panic!("expected ConversationMarkerDeleted delta"),
    }

    let listed = state
        .list_conversation_markers(&session_id)
        .expect("markers should list after delete");
    assert!(listed.markers.is_empty());
}

#[tokio::test]
async fn marker_routes_create_list_patch_clear_and_delete() {
    let state = test_app_state();
    let session_id = test_session_with_two_messages(&state);
    let app = app_router(state);
    let encoded_session_id = encode_uri_component(&session_id);

    let (status, created): (StatusCode, ConversationMarkerResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{encoded_session_id}/markers"))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "kind": "decision",
                    "name": "Route marker",
                    "body": "route body",
                    "color": "#3B82F6",
                    "messageId": "message-1",
                    "endMessageId": "message-2"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created.marker.body.as_deref(), Some("route body"));
    assert_eq!(created.marker.end_message_id.as_deref(), Some("message-2"));

    let (status, listed): (StatusCode, ConversationMarkersResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{encoded_session_id}/markers"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.markers.len(), 1);
    assert_eq!(listed.markers[0].id, created.marker.id);

    let encoded_marker_id = encode_uri_component(&created.marker.id);
    let (status, updated): (StatusCode, ConversationMarkerResponse) = request_json(
        &app,
        Request::builder()
            .method("PATCH")
            .uri(format!(
                "/api/sessions/{encoded_session_id}/markers/{encoded_marker_id}"
            ))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "body": null,
                    "endMessageId": null
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated.marker.body, None);
    assert_eq!(updated.marker.end_message_id, None);
    assert_eq!(updated.marker.end_message_index_hint, None);

    let (status, deleted): (StatusCode, DeleteConversationMarkerResponse) = request_json(
        &app,
        Request::builder()
            .method("DELETE")
            .uri(format!(
                "/api/sessions/{encoded_session_id}/markers/{encoded_marker_id}"
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted.marker_id, created.marker.id);

    let (status, listed): (StatusCode, ConversationMarkersResponse) = request_json(
        &app,
        Request::builder()
            .method("GET")
            .uri(format!("/api/sessions/{encoded_session_id}/markers"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(listed.markers.is_empty());
}

#[test]
fn conversation_marker_rejects_missing_message_anchor() {
    let state = test_app_state();
    let session_id = test_session_with_two_messages(&state);

    let err = state
        .create_conversation_marker(
            &session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Bug,
                name: "Missing anchor".to_owned(),
                body: None,
                color: "#ef4444".to_owned(),
                message_id: "missing-message".to_owned(),
                end_message_id: None,
            },
        )
        .expect_err("missing message anchor should be rejected");

    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("message id was not found"));
}

#[test]
fn conversation_marker_crud_resolves_anchors_outside_the_resident_tail() {
    let state = test_app_state();
    let session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let session_id = inner
            .create_session(
                Agent::Codex,
                Some("Paged marker anchors".to_owned()),
                "/tmp".to_owned(),
                None,
                None,
            )
            .session
            .id;
        let index = inner
            .find_session_index(&session_id)
            .expect("session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        for index in 0..80 {
            push_message_on_record(
                record,
                Message::Text {
                    attachments: Vec::new(),
                    id: format!("message-{index}"),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: format!("Message {index}"),
                    expanded_text: None,
                    source: None,
                },
            );
        }
        persist_state(state.persistence_path.as_ref(), &inner)
            .expect("complete transcript should persist before trimming");
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should remain valid");
        trim_retained_session_messages(record, 8);
        assert_eq!(record.message_start_index, 72);
        session_id
    };

    let created = state
        .create_conversation_marker(
            &session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Review,
                name: "Durable range".to_owned(),
                body: None,
                color: "#3b82f6".to_owned(),
                message_id: "message-4".to_owned(),
                end_message_id: Some("message-9".to_owned()),
            },
        )
        .expect("persisted off-window anchors should resolve");
    assert_eq!(created.marker.message_index_hint, 4);
    assert_eq!(created.marker.end_message_index_hint, Some(9));

    let updated = state
        .update_conversation_marker(
            &session_id,
            &created.marker.id,
            UpdateConversationMarkerRequest {
                kind: None,
                name: None,
                body: None,
                color: None,
                message_id: Some("message-12".to_owned()),
                end_message_id: Some(Some("message-18".to_owned())),
            },
        )
        .expect("persisted off-window update anchors should resolve");
    assert_eq!(updated.marker.message_index_hint, 12);
    assert_eq!(updated.marker.end_message_index_hint, Some(18));
}

#[test]
fn conversation_marker_validation_errors_do_not_bump_mutation_stamp() {
    let state = test_app_state();
    let session_id = test_session_with_two_messages(&state);

    let (before_last_stamp, before_session_stamp) = marker_session_stamps(&state, &session_id);

    let err = state
        .create_conversation_marker(
            &session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Bug,
                name: "Missing anchor".to_owned(),
                body: None,
                color: "#ef4444".to_owned(),
                message_id: "missing-message".to_owned(),
                end_message_id: None,
            },
        )
        .expect_err("missing message anchor should be rejected");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);

    let (after_last_stamp, after_session_stamp) = marker_session_stamps(&state, &session_id);
    assert_eq!(after_last_stamp, before_last_stamp);
    assert_eq!(after_session_stamp, before_session_stamp);
}

#[test]
fn conversation_marker_update_and_delete_errors_do_not_bump_mutation_stamp() {
    let state = test_app_state();
    let session_id = test_session_with_two_messages(&state);
    let created = state
        .create_conversation_marker(
            &session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Decision,
                name: "Decision point".to_owned(),
                body: None,
                color: "#3b82f6".to_owned(),
                message_id: "message-1".to_owned(),
                end_message_id: None,
            },
        )
        .expect("marker should create");
    let baseline_stamps = marker_session_stamps(&state, &session_id);

    let err = state
        .update_conversation_marker(
            &session_id,
            &created.marker.id,
            UpdateConversationMarkerRequest {
                kind: None,
                name: None,
                body: None,
                color: None,
                message_id: Some("missing-message".to_owned()),
                end_message_id: None,
            },
        )
        .expect_err("missing update anchor should be rejected");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(marker_session_stamps(&state, &session_id), baseline_stamps);

    let err = state
        .delete_conversation_marker(&session_id, "marker-missing")
        .expect_err("missing marker delete should be rejected");
    assert_eq!(err.status, StatusCode::NOT_FOUND);
    assert_eq!(marker_session_stamps(&state, &session_id), baseline_stamps);
}

#[test]
fn marker_patch_deserializes_explicit_null_as_clear_operation() {
    let request: UpdateConversationMarkerRequest = serde_json::from_value(json!({
        "body": null,
        "endMessageId": null
    }))
    .expect("patch request should deserialize");

    assert_eq!(request.body, Some(None));
    assert_eq!(request.end_message_id, Some(None));
    assert!(update_conversation_marker_request_has_changes(&request));

    let request: UpdateConversationMarkerRequest =
        serde_json::from_value(json!({})).expect("empty patch should deserialize");
    assert_eq!(request.body, None);
    assert_eq!(request.end_message_id, None);
    assert!(!update_conversation_marker_request_has_changes(&request));
}

#[test]
fn marker_request_deserialization_rejects_unknown_kind_typos() {
    let err = serde_json::from_value::<CreateConversationMarkerRequest>(json!({
        "kind": "decison",
        "name": "Typo",
        "color": "#3b82f6",
        "messageId": "message-1"
    }))
    .expect_err("unknown marker kind should be rejected");

    assert!(
        err.to_string()
            .contains("unsupported conversation marker kind `decison`"),
        "unexpected error: {err}"
    );
}

#[test]
fn remote_session_snapshot_localizes_marker_session_ids() {
    let mut remote_session = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    )
    .sessions
    .into_iter()
    .find(|session| session.id == "remote-session-1")
    .expect("sample remote session should exist");
    let mut marker = test_marker(
        "marker-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Decision,
    );
    marker.color = "#ABCDEF".to_owned();
    remote_session.markers = vec![marker];

    let session = localize_remote_session(
        "ssh-lab",
        "local-session-9",
        Some("project-9".to_owned()),
        &remote_session,
    );

    assert_eq!(session.id, "local-session-9");
    assert_eq!(session.markers[0].session_id, "local-session-9");
    assert_eq!(session.markers[0].color, "#abcdef");
}

#[test]
fn remote_session_snapshot_preserves_valid_markers_while_skipping_invalid_marker_colors() {
    let mut remote_session = sample_remote_orchestrator_state(
        "remote-project-1",
        "/remote/repo",
        1,
        OrchestratorInstanceStatus::Running,
    )
    .sessions
    .into_iter()
    .find(|session| session.id == "remote-session-1")
    .expect("sample remote session should exist");
    let mut valid_marker = test_marker(
        "marker-valid",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Decision,
    );
    valid_marker.color = "#ABCDEF".to_owned();
    let mut invalid_marker = test_marker(
        "marker-invalid",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Decision,
    );
    invalid_marker.color = "var(--signal-blue)".to_owned();
    let mut valid_marker_2 = test_marker(
        "marker-valid-2",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    valid_marker_2.color = "#123ABC".to_owned();
    remote_session.markers = vec![valid_marker, invalid_marker, valid_marker_2];

    let session = localize_remote_session(
        "ssh-lab",
        "local-session-9",
        Some("project-9".to_owned()),
        &remote_session,
    );

    assert_eq!(session.markers.len(), 2);
    assert_eq!(session.markers[0].id, "marker-valid");
    assert_eq!(session.markers[0].session_id, "local-session-9");
    assert_eq!(session.markers[0].kind, ConversationMarkerKind::Decision);
    assert_eq!(session.markers[0].color, "#abcdef");
    assert_eq!(session.markers[1].id, "marker-valid-2");
    assert_eq!(session.markers[1].session_id, "local-session-9");
    assert_eq!(session.markers[1].kind, ConversationMarkerKind::Checkpoint);
    assert_eq!(session.markers[1].color, "#123abc");
}

#[test]
fn remote_backed_marker_create_proxies_to_owner_and_localizes_response() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let remote_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    let (port, requests, server) =
        spawn_remote_marker_create_server(test_marker_response(remote_marker, 7));
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let response = state
        .create_conversation_marker(
            &local_session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Checkpoint,
                name: "Checkpoint".to_owned(),
                body: None,
                color: "#3b82f6".to_owned(),
                message_id: "remote-message-1".to_owned(),
                end_message_id: None,
            },
        )
        .expect("remote marker create should proxy");

    assert_eq!(response.marker.session_id, local_session_id);
    assert_eq!(response.marker.id, "marker-remote-1");
    let local_markers = state
        .list_conversation_markers(&local_session_id)
        .expect("local marker list should read");
    assert_eq!(local_markers.markers.len(), 1);
    assert_eq!(local_markers.markers[0].session_id, local_session_id);

    let request_lines = requests.lock().expect("requests mutex poisoned").clone();
    assert!(
        request_lines
            .iter()
            .any(|line| line.starts_with("POST /api/sessions/remote-session-1/markers ")),
        "expected remote marker create request, saw {request_lines:?}"
    );
    join_test_server(server);

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_create_is_rejected_after_post_decode_a_to_b_to_a_cycle() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-marker-post-decode-cycle".to_owned(),
        name: "SSH Marker Post Decode Cycle".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("old.example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let remote_marker = test_marker(
        "marker-post-decode-cycle",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    let (port, _requests, server) =
        spawn_remote_marker_create_server(test_marker_response(remote_marker, 7));
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );
    let state_for_hook = state.clone();
    let original_for_hook = remote.clone();
    let mut replacement = remote.clone();
    replacement.host = Some("replacement.example.com".to_owned());
    replacement.port = Some(2222);
    replacement.user = Some("bob".to_owned());
    state.remote_registry.set_test_after_json_decode(move || {
        state_for_hook
            .update_app_settings(UpdateAppSettingsRequest {
                default_opencode_approval_mode: None,
                default_kimi_approval_mode: None,
                default_kimi_effort: None,
                default_gemini_approval_mode: None,
                default_gemini_effort: None,
                default_codex_model: None,
                default_claude_model: None,
                default_cursor_model: None,
                default_gemini_model: None,
                default_kimi_model: None,
                default_opencode_model: None,
                default_codex_reasoning_effort: None,
                default_codex_sandbox_mode: None,
                default_codex_approval_policy: None,
                default_claude_approval_mode: None,
                default_claude_effort: None,
                remotes: Some(vec![RemoteConfig::local(), replacement]),
            })
            .expect("A -> B replacement should succeed");
        state_for_hook
            .update_app_settings(UpdateAppSettingsRequest {
                default_opencode_approval_mode: None,
                default_kimi_approval_mode: None,
                default_kimi_effort: None,
                default_gemini_approval_mode: None,
                default_gemini_effort: None,
                default_codex_model: None,
                default_claude_model: None,
                default_cursor_model: None,
                default_gemini_model: None,
                default_kimi_model: None,
                default_opencode_model: None,
                default_codex_reasoning_effort: None,
                default_codex_sandbox_mode: None,
                default_codex_approval_policy: None,
                default_claude_approval_mode: None,
                default_claude_effort: None,
                remotes: Some(vec![RemoteConfig::local(), original_for_hook]),
            })
            .expect("B -> A restoration should succeed");
    });

    let error = state
        .create_conversation_marker(
            &local_session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Checkpoint,
                name: "Checkpoint".to_owned(),
                body: None,
                color: "#3b82f6".to_owned(),
                message_id: "remote-message-1".to_owned(),
                end_message_id: None,
            },
        )
        .expect_err("a pre-cycle marker response must not apply after A -> B -> A");

    assert_eq!(error.status, StatusCode::CONFLICT);
    assert_eq!(error.message, REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST);
    assert!(
        state
            .list_conversation_markers(&local_session_id)
            .expect("local marker list should read")
            .markers
            .is_empty()
    );

    join_test_server(server);
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_backed_marker_update_proxies_patch_and_localizes_response() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let mut remote_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Bug,
    );
    remote_marker.name = "Updated marker".to_owned();
    remote_marker.body = None;
    let response_body =
        serde_json::to_string(&test_marker_response(remote_marker, 8)).expect("response encodes");
    let (port, requests, server) = spawn_remote_marker_proxy_server(
        "PATCH /api/sessions/remote-session-1/markers/marker-remote-1 ",
        StatusCode::OK,
        response_body,
    );
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let response = state
        .update_conversation_marker(
            &local_session_id,
            "marker-remote-1",
            UpdateConversationMarkerRequest {
                kind: Some(ConversationMarkerKind::Bug),
                name: Some(" Updated marker ".to_owned()),
                body: Some(None),
                color: Some("#ef4444".to_owned()),
                message_id: None,
                end_message_id: Some(None),
            },
        )
        .expect("remote marker update should proxy");

    assert_eq!(response.marker.session_id, local_session_id);
    assert_eq!(response.marker.id, "marker-remote-1");
    assert_eq!(response.marker.name, "Updated marker");
    let local_markers = state
        .list_conversation_markers(&local_session_id)
        .expect("local marker list should read");
    assert_eq!(local_markers.markers.len(), 1);
    assert_eq!(local_markers.markers[0].session_id, local_session_id);

    let requests = requests.lock().expect("requests mutex poisoned").clone();
    let patch = requests
        .iter()
        .find(|(line, _)| {
            line.starts_with("PATCH /api/sessions/remote-session-1/markers/marker-remote-1 ")
        })
        .unwrap_or_else(|| panic!("expected remote marker PATCH request, saw {requests:?}"));
    let body: Value = serde_json::from_str(&patch.1).expect("PATCH body should decode");
    assert_eq!(body["kind"], "bug");
    assert_eq!(body["name"], " Updated marker ");
    assert_eq!(body["body"], Value::Null);
    assert_eq!(body["endMessageId"], Value::Null);
    join_test_server(server);

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_backed_marker_delete_proxies_delete_and_localizes_response() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 7,
                session_id: "remote-session-1".to_owned(),
                marker: test_marker(
                    "marker-remote-1",
                    "remote-session-1",
                    "remote-message-1",
                    ConversationMarkerKind::Checkpoint,
                ),
                session_mutation_stamp: Some(11),
            },
        )
        .expect("remote marker create should seed local marker");
    let response_body = serde_json::to_string(&DeleteConversationMarkerResponse {
        marker_id: "marker-remote-1".to_owned(),
        revision: 8,
        server_instance_id: "remote-instance".to_owned(),
        session_mutation_stamp: Some(12),
    })
    .expect("response encodes");
    let (port, requests, server) = spawn_remote_marker_proxy_server(
        "DELETE /api/sessions/remote-session-1/markers/marker-remote-1 ",
        StatusCode::OK,
        response_body,
    );
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let response = state
        .delete_conversation_marker(&local_session_id, "marker-remote-1")
        .expect("remote marker delete should proxy");

    assert_eq!(response.marker_id, "marker-remote-1");
    assert!(response.session_mutation_stamp.is_some());
    let local_markers = state
        .list_conversation_markers(&local_session_id)
        .expect("local marker list should read");
    assert!(local_markers.markers.is_empty());

    let requests = requests.lock().expect("requests mutex poisoned").clone();
    let delete = requests
        .iter()
        .find(|(line, _)| {
            line.starts_with("DELETE /api/sessions/remote-session-1/markers/marker-remote-1 ")
        })
        .unwrap_or_else(|| panic!("expected remote marker DELETE request, saw {requests:?}"));
    assert!(
        delete.1.is_empty(),
        "DELETE request should not carry a body"
    );
    join_test_server(server);

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn marker_patch_request_deserialization_rejects_unknown_kind_typos() {
    let err = serde_json::from_value::<UpdateConversationMarkerRequest>(json!({
        "kind": "decison"
    }))
    .expect_err("unknown marker kind should be rejected");

    assert!(
        err.to_string()
            .contains("unsupported conversation marker kind `decison`"),
        "unexpected error: {err}"
    );
}

#[test]
fn remote_marker_proxy_response_carries_localized_stamp_and_dedupes_replayed_event() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let target = state
        .remote_session_target(&local_session_id)
        .expect("remote target lookup should succeed")
        .expect("session should be remote-backed");
    let response_lease = state
        .remote_registry
        .connection(&target.remote)
        .expect("remote marker response lease should resolve");
    let remote_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    let mut delta_events = state.subscribe_delta_events();

    let response = state
        .apply_remote_marker_response(
            target,
            ConversationMarkerResponse {
                marker: remote_marker.clone(),
                revision: 7,
                server_instance_id: "remote-instance".to_owned(),
                session_mutation_stamp: Some(9_999),
            },
            &response_lease,
            true,
            None,
        )
        .expect("remote marker response should apply");
    assert_eq!(response.marker.session_id, local_session_id);
    assert_ne!(response.session_mutation_stamp, Some(9_999));
    let published_delta: DeltaEvent = serde_json::from_str(
        &delta_events
            .try_recv()
            .expect("proxy response should publish localized marker delta"),
    )
    .expect("localized marker delta should decode");
    let published_stamp = match published_delta {
        DeltaEvent::ConversationMarkerCreated {
            session_mutation_stamp: Some(stamp),
            ..
        } => stamp,
        _ => panic!("expected localized marker create delta"),
    };
    assert_eq!(response.session_mutation_stamp, Some(published_stamp));

    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 7,
                session_id: "remote-session-1".to_owned(),
                marker: remote_marker,
                session_mutation_stamp: Some(9_999),
            },
        )
        .expect("matching remote SSE replay should be skipped");
    assert!(
        delta_events.try_recv().is_err(),
        "matching remote SSE replay should not publish a duplicate local delta"
    );
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert_eq!(markers.markers.len(), 1);

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_proxy_response_returns_current_marker_after_stale_skip() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let target = state
        .remote_session_target(&local_session_id)
        .expect("remote target lookup should succeed")
        .expect("session should be remote-backed");
    let response_lease = state
        .remote_registry
        .connection(&target.remote)
        .expect("remote marker response lease should resolve");
    let mut newer_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    newer_marker.name = "Newer remote marker".to_owned();
    newer_marker.updated_at = "2026-05-01 10:02:00".to_owned();
    let mut delta_events = state.subscribe_delta_events();
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 8,
                session_id: "remote-session-1".to_owned(),
                marker: newer_marker,
                session_mutation_stamp: Some(12),
            },
        )
        .expect("newer remote marker delta should apply");
    let _ = delta_events
        .try_recv()
        .expect("newer marker delta should publish locally");

    let mut stale_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    stale_marker.name = "Stale remote marker".to_owned();
    stale_marker.updated_at = "2026-05-01 10:01:00".to_owned();
    let response = state
        .apply_remote_marker_response(
            target,
            ConversationMarkerResponse {
                marker: stale_marker,
                revision: 7,
                server_instance_id: "remote-instance".to_owned(),
                session_mutation_stamp: Some(11),
            },
            &response_lease,
            true,
            None,
        )
        .expect("stale skipped marker response should return current local marker");

    assert_eq!(response.marker.session_id, local_session_id);
    assert_eq!(response.marker.name, "Newer remote marker");
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert_eq!(markers.markers.len(), 1);
    assert_eq!(markers.markers[0].name, "Newer remote marker");
    assert!(
        delta_events.try_recv().is_err(),
        "stale skipped response should not publish another local delta"
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_update_response_rejects_mismatched_marker_id() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let target = state
        .remote_session_target(&local_session_id)
        .expect("remote target lookup should succeed")
        .expect("session should be remote-backed");
    let response_lease = state
        .remote_registry
        .connection(&target.remote)
        .expect("remote marker response lease should resolve");
    let remote_marker = test_marker(
        "marker-other",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );

    let err = state
        .apply_remote_marker_response(
            target,
            ConversationMarkerResponse {
                marker: remote_marker,
                revision: 7,
                server_instance_id: "remote-instance".to_owned(),
                session_mutation_stamp: Some(11),
            },
            &response_lease,
            false,
            Some("marker-expected"),
        )
        .expect_err("mismatched remote marker id should be rejected");
    assert!(
        err.message.contains("did not match requested marker"),
        "unexpected error: {}",
        err.message
    );
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert!(markers.markers.is_empty());

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_update_proxy_rejects_mismatched_marker_id() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let remote_marker = test_marker(
        "marker-other",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    let response_body =
        serde_json::to_string(&test_marker_response(remote_marker, 9)).expect("response encodes");
    let (port, requests, server) = spawn_remote_marker_proxy_server(
        "PATCH /api/sessions/remote-session-1/markers/marker-expected ",
        StatusCode::OK,
        response_body,
    );
    insert_test_remote_connection(
        &state,
        &remote,
        port,
        TestRemoteBridgeOwnership::RequestOnly,
    );

    let err = state
        .update_conversation_marker(
            &local_session_id,
            "marker-expected",
            UpdateConversationMarkerRequest {
                kind: Some(ConversationMarkerKind::Checkpoint),
                name: None,
                body: None,
                color: None,
                message_id: None,
                end_message_id: None,
            },
        )
        .expect_err("mismatched remote marker id should be rejected");
    assert_eq!(err.status, StatusCode::BAD_GATEWAY);
    assert!(
        err.message.contains("did not match requested marker"),
        "unexpected error: {}",
        err.message
    );

    let requests = requests.lock().expect("requests mutex poisoned").clone();
    assert!(
        requests.iter().any(|(line, _)| {
            line.starts_with("PATCH /api/sessions/remote-session-1/markers/marker-expected ")
        }),
        "expected remote marker PATCH request, saw {requests:?}"
    );
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert!(markers.markers.is_empty());
    join_test_server(server);

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_deltas_localize_publish_and_skip_exact_replays() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let create_marker = || {
        test_marker(
            "marker-remote-1",
            "remote-session-1",
            "remote-message-1",
            ConversationMarkerKind::Decision,
        )
    };
    let update_marker = || {
        let mut marker = create_marker();
        marker.kind = ConversationMarkerKind::Checkpoint;
        marker.name = "Remote marker updated".to_owned();
        marker.updated_at = "2026-05-01 10:01:00".to_owned();
        marker
    };
    let create_delta = || DeltaEvent::ConversationMarkerCreated {
        revision: 3,
        session_id: "remote-session-1".to_owned(),
        marker: create_marker(),
        session_mutation_stamp: Some(11),
    };
    let update_delta = || DeltaEvent::ConversationMarkerUpdated {
        revision: 4,
        session_id: "remote-session-1".to_owned(),
        marker: update_marker(),
        session_mutation_stamp: Some(12),
    };
    let delete_delta = || DeltaEvent::ConversationMarkerDeleted {
        revision: 5,
        session_id: "remote-session-1".to_owned(),
        marker_id: "marker-remote-1".to_owned(),
        session_mutation_stamp: Some(13),
    };
    let mut delta_events = state.subscribe_delta_events();

    state
        .apply_remote_delta_event(&remote.id, create_delta())
        .expect("remote marker create delta should apply");
    let published: DeltaEvent = serde_json::from_str(
        &delta_events
            .try_recv()
            .expect("create should publish localized marker delta"),
    )
    .expect("published marker create delta should decode");
    match published {
        DeltaEvent::ConversationMarkerCreated {
            session_id, marker, ..
        } => {
            assert_eq!(session_id, local_session_id);
            assert_eq!(marker.session_id, local_session_id);
            assert_eq!(marker.id, "marker-remote-1");
        }
        _ => panic!("expected ConversationMarkerCreated delta"),
    }
    state
        .apply_remote_delta_event(&remote.id, create_delta())
        .expect("exact create replay should be skipped");
    assert!(delta_events.try_recv().is_err());

    state
        .apply_remote_delta_event(&remote.id, update_delta())
        .expect("remote marker update delta should apply");
    let published: DeltaEvent = serde_json::from_str(
        &delta_events
            .try_recv()
            .expect("update should publish localized marker delta"),
    )
    .expect("published marker update delta should decode");
    match published {
        DeltaEvent::ConversationMarkerUpdated {
            session_id, marker, ..
        } => {
            assert_eq!(session_id, local_session_id);
            assert_eq!(marker.session_id, local_session_id);
            assert_eq!(marker.kind, ConversationMarkerKind::Checkpoint);
            assert_eq!(marker.name, "Remote marker updated");
        }
        _ => panic!("expected ConversationMarkerUpdated delta"),
    }
    state
        .apply_remote_delta_event(&remote.id, update_delta())
        .expect("exact update replay should be skipped");
    assert!(delta_events.try_recv().is_err());

    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert_eq!(markers.markers.len(), 1);
    assert_eq!(markers.markers[0].session_id, local_session_id);
    assert_eq!(markers.markers[0].kind, ConversationMarkerKind::Checkpoint);

    state
        .apply_remote_delta_event(&remote.id, delete_delta())
        .expect("remote marker delete delta should apply");
    let published: DeltaEvent = serde_json::from_str(
        &delta_events
            .try_recv()
            .expect("delete should publish localized marker delta"),
    )
    .expect("published marker delete delta should decode");
    match published {
        DeltaEvent::ConversationMarkerDeleted {
            session_id,
            marker_id,
            ..
        } => {
            assert_eq!(session_id, local_session_id);
            assert_eq!(marker_id, "marker-remote-1");
        }
        _ => panic!("expected ConversationMarkerDeleted delta"),
    }
    state
        .apply_remote_delta_event(&remote.id, delete_delta())
        .expect("exact delete replay should be skipped");
    assert!(delta_events.try_recv().is_err());

    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerDeleted {
                revision: 6,
                session_id: "remote-session-1".to_owned(),
                marker_id: "marker-remote-1".to_owned(),
                session_mutation_stamp: Some(14),
            },
        )
        .expect("newer delete for an already-missing marker should be idempotent");
    assert!(delta_events.try_recv().is_err());
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list after delete");
    assert!(markers.markers.is_empty());

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_delete_persist_failure_does_not_advance_revision_watermark() {
    let mut state = test_app_state();
    let original_persistence_path = state.persistence_path.as_path().to_path_buf();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: test_marker(
                    "marker-remote-1",
                    "remote-session-1",
                    "remote-message-1",
                    ConversationMarkerKind::Decision,
                ),
                session_mutation_stamp: Some(11),
            },
        )
        .expect("remote marker create delta should apply");

    let failing_persistence_path = test_temp_dir().join(format!(
        "termal-marker-delete-persist-failure-{}",
        Uuid::new_v4()
    ));
    fs::create_dir_all(&failing_persistence_path)
        .expect("a directory at the persistence path should force commit failure");
    state.persistence_path = Arc::new(failing_persistence_path.clone());

    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerDeleted {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker_id: "marker-remote-1".to_owned(),
                session_mutation_stamp: Some(12),
            },
        )
        .expect_err("marker deletion should surface the forced persistence failure");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert_eq!(
        inner.remote_applied_revisions.get(&remote.id),
        Some(&3),
        "a failed marker-deletion commit must not advance the remote revision watermark"
    );
    assert!(inner.remote_delta_persist_dirty);
    assert!(
        inner
            .sessions
            .iter()
            .find(|record| record.session.id == local_session_id)
            .expect("local proxy session should remain")
            .session
            .markers
            .is_empty(),
        "memory remains authoritative after a persistence error because SQLite may already have committed"
    );
    drop(inner);

    remove_test_directory(failing_persistence_path);
    state.persistence_path = Arc::new(original_persistence_path.clone());
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerDeleted {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker_id: "marker-remote-1".to_owned(),
                session_mutation_stamp: Some(12),
            },
        )
        .expect("exact replay should retry and durably persist the in-memory deletion");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert_eq!(inner.remote_applied_revisions.get(&remote.id), Some(&4));
    assert!(!inner.remote_delta_persist_dirty);
    drop(inner);

    let reloaded = load_state(&original_persistence_path)
        .expect("the replayed marker deletion should load from SQLite")
        .expect("the replayed marker deletion should produce persisted state");
    assert!(
        reloaded
            .sessions
            .iter()
            .find(|record| record.session.id == local_session_id)
            .expect("persisted local proxy session should remain")
            .session
            .markers
            .is_empty(),
        "the successfully replayed deletion must survive restart"
    );
    let _ = fs::remove_file(original_persistence_path);
}

#[test]
fn equal_remote_snapshot_retries_dirty_delta_persistence_after_failed_recovery() {
    let mut state = test_app_state();
    let original_persistence_path = state.persistence_path.as_path().to_path_buf();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: test_marker(
                    "marker-remote-1",
                    "remote-session-1",
                    "remote-message-1",
                    ConversationMarkerKind::Decision,
                ),
                session_mutation_stamp: Some(11),
            },
        )
        .expect("remote marker create delta should apply");

    let recovery_snapshot = || {
        let mut snapshot = sample_remote_orchestrator_state(
            "remote-project-1",
            "/remote/repo",
            4,
            OrchestratorInstanceStatus::Running,
        );
        let remote_session = snapshot
            .sessions
            .iter_mut()
            .find(|session| session.id == "remote-session-1")
            .expect("sample remote session should exist");
        remote_session.messages = (vec![Message::Text {
            attachments: Vec::new(),
            id: "remote-message-1".to_owned(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: "Remote message".to_owned(),
            expanded_text: None,
            source: None,
        }])
        .into();
        remote_session.messages_loaded = true;
        remote_session.message_count = 1;
        remote_session.markers.clear();
        remote_session.session_mutation_stamp = Some(12);
        snapshot
    };

    let failing_persistence_path = test_temp_dir().join(format!(
        "termal-equal-snapshot-persist-failure-{}",
        Uuid::new_v4()
    ));
    fs::create_dir_all(&failing_persistence_path)
        .expect("a directory at the persistence path should force commit failure");
    state.persistence_path = Arc::new(failing_persistence_path.clone());

    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerDeleted {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker_id: "marker-remote-1".to_owned(),
                session_mutation_stamp: Some(12),
            },
        )
        .expect_err("marker deletion should surface the forced persistence failure");
    state
        .apply_remote_state_snapshot(&remote.id, recovery_snapshot().into_state_response())
        .expect_err("the first recovery snapshot should surface the same persistence failure");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert_eq!(
        inner.remote_snapshot_applied_revisions.get(&remote.id),
        Some(&4),
        "the failed recovery already consumed the snapshot revision in memory"
    );
    assert!(inner.remote_delta_persist_dirty);
    drop(inner);

    fs::remove_dir_all(&failing_persistence_path)
        .expect("failing persistence directory should be removable");
    state.persistence_path = Arc::new(original_persistence_path.clone());
    state
        .apply_remote_state_snapshot(&remote.id, recovery_snapshot().into_state_response())
        .expect("an equal-revision recovery should retry the dirty full-state persistence");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(!inner.remote_delta_persist_dirty);
    drop(inner);
    let reloaded = load_state(&original_persistence_path)
        .expect("the recovered full snapshot should load from SQLite")
        .expect("the recovered full snapshot should be persisted");
    assert!(
        reloaded
            .sessions
            .iter()
            .find(|record| record.session.id == local_session_id)
            .expect("persisted local proxy session should remain")
            .session
            .markers
            .is_empty(),
        "the equal-revision recovery must make the in-memory deletion durable"
    );
    let _ = fs::remove_file(original_persistence_path);
}

#[test]
fn ephemeral_remote_delta_retries_dirty_persistence_before_mutation() {
    let mut state = test_app_state();
    let original_persistence_path = state.persistence_path.as_path().to_path_buf();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: test_marker(
                    "marker-remote-1",
                    "remote-session-1",
                    "remote-message-1",
                    ConversationMarkerKind::Decision,
                ),
                session_mutation_stamp: Some(11),
            },
        )
        .expect("remote marker create delta should apply");

    let failing_persistence_path = test_temp_dir().join(format!(
        "termal-ephemeral-delta-dirty-retry-{}",
        Uuid::new_v4()
    ));
    fs::create_dir_all(&failing_persistence_path)
        .expect("a directory at the persistence path should force commit failure");
    state.persistence_path = Arc::new(failing_persistence_path.clone());
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerDeleted {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker_id: "marker-remote-1".to_owned(),
                session_mutation_stamp: Some(12),
            },
        )
        .expect_err("marker deletion should arm a dirty persistence retry");

    fs::remove_dir_all(&failing_persistence_path)
        .expect("failing persistence directory should be removable");
    state.persistence_path = Arc::new(original_persistence_path.clone());
    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::TextDelta {
                session_seq: None,
                body_seq_epoch: None,
                revision: 5,
                session_id: "remote-session-1".to_owned(),
                message_id: "remote-message-1".to_owned(),
                message_index: 0,
                message_count: 1,
                text_start_byte: "Remote message".len(),
                delta: " updated".to_owned(),
                preview: Some("Remote message updated".to_owned()),
                session_mutation_stamp: Some(13),
            },
        )
        .expect("the next ephemeral delta should first persist the dirty snapshot");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(!inner.remote_delta_persist_dirty);
    assert!(matches!(
        &inner
            .sessions
            .iter()
            .find(|record| record.session.id == local_session_id)
            .expect("local proxy session should remain")
            .session
            .messages[0],
        Message::Text { text, .. } if text == "Remote message updated"
    ));
    drop(inner);

    let reloaded = load_state(&original_persistence_path)
        .expect("the dirty retry should load from SQLite")
        .expect("the dirty retry should persist state");
    let reloaded_session = reloaded
        .sessions
        .iter()
        .find(|record| record.session.id == local_session_id)
        .expect("persisted local proxy session should remain");
    assert!(
        reloaded_session.session.markers.is_empty(),
        "the persistence debt must be durable before the ephemeral mutation is applied"
    );
    assert!(matches!(
        &reloaded_session.session.messages[0],
        Message::Text { text, .. } if text == "Remote message"
    ));
    let _ = fs::remove_file(original_persistence_path);
}

#[test]
fn remote_marker_delta_rejects_mismatched_marker_session_id() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);

    let err = state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: test_marker(
                    "marker-remote-1",
                    "remote-session-2",
                    "remote-message-1",
                    ConversationMarkerKind::Decision,
                ),
                session_mutation_stamp: Some(11),
            },
        )
        .expect_err("mismatched marker/session ids should be rejected");
    assert!(
        err.to_string().contains("did not match event id"),
        "unexpected error: {err:#}"
    );
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert!(markers.markers.is_empty());

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn remote_marker_deltas_reject_invalid_marker_colors() {
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-lab".to_owned(),
        name: "SSH Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("example.com".to_owned()),
        port: Some(22),
        user: Some("alice".to_owned()),
    };
    let local_session_id = remote_proxy_session_with_message(&state, &remote);
    let mut delta_events = state.subscribe_delta_events();
    let mut created_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Decision,
    );
    created_marker.color = "url(https://example.test/marker)".to_owned();
    let mut valid_created_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Decision,
    );
    valid_created_marker.color = "#ABCDEF".to_owned();
    let mut updated_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    updated_marker.color = "var(--signal-blue)".to_owned();
    let mut valid_updated_marker = test_marker(
        "marker-remote-1",
        "remote-session-1",
        "remote-message-1",
        ConversationMarkerKind::Checkpoint,
    );
    valid_updated_marker.name = "Remote marker updated".to_owned();
    valid_updated_marker.color = "#EF4444".to_owned();
    let initial_stamps = marker_session_stamps(&state, &local_session_id);

    let err = state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: created_marker.clone(),
                session_mutation_stamp: Some(11),
            },
        )
        .expect_err("invalid remote marker create color should fail");
    assert!(
        err.to_string().contains(CONVERSATION_MARKER_COLOR_ERROR),
        "unexpected create error: {err:#}"
    );
    assert!(delta_events.try_recv().is_err());
    assert!(
        state
            .list_conversation_markers(&local_session_id)
            .expect("localized markers should list")
            .markers
            .is_empty(),
        "invalid remote marker create should not be stored"
    );
    assert_eq!(
        marker_session_stamps(&state, &local_session_id),
        initial_stamps,
        "invalid remote marker create should not stamp the local session"
    );

    let err = state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: created_marker,
                session_mutation_stamp: Some(11),
            },
        )
        .expect_err("exact invalid remote marker create retry should still fail");
    assert!(
        err.to_string().contains(CONVERSATION_MARKER_COLOR_ERROR),
        "unexpected exact create retry error: {err:#}"
    );
    assert!(delta_events.try_recv().is_err());
    assert!(
        state
            .list_conversation_markers(&local_session_id)
            .expect("localized markers should list")
            .markers
            .is_empty(),
        "exact invalid create retry should not be stored"
    );
    assert_eq!(
        marker_session_stamps(&state, &local_session_id),
        initial_stamps,
        "exact invalid remote marker create retry should not stamp the local session"
    );

    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerCreated {
                revision: 3,
                session_id: "remote-session-1".to_owned(),
                marker: valid_created_marker.clone(),
                session_mutation_stamp: Some(11),
            },
        )
        .expect("valid retry with the same revision should still apply");
    let published: DeltaEvent = serde_json::from_str(
        &delta_events
            .try_recv()
            .expect("valid create retry should publish"),
    )
    .expect("published create retry should decode");
    match published {
        DeltaEvent::ConversationMarkerCreated {
            session_id, marker, ..
        } => {
            assert_eq!(session_id, local_session_id);
            assert_eq!(marker.session_id, local_session_id);
            assert_eq!(marker.kind, ConversationMarkerKind::Decision);
            assert_eq!(marker.color, "#abcdef");
        }
        _ => panic!("expected ConversationMarkerCreated delta"),
    }
    let post_create_stamps = marker_session_stamps(&state, &local_session_id);
    assert_ne!(
        post_create_stamps, initial_stamps,
        "valid remote marker create should stamp the local session"
    );

    let err = state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerUpdated {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker: updated_marker.clone(),
                session_mutation_stamp: Some(12),
            },
        )
        .expect_err("invalid remote marker update color should fail");
    assert!(
        err.to_string().contains(CONVERSATION_MARKER_COLOR_ERROR),
        "unexpected update error: {err:#}"
    );
    assert!(delta_events.try_recv().is_err());
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert_eq!(markers.markers.len(), 1);
    assert_eq!(markers.markers[0].kind, ConversationMarkerKind::Decision);
    assert_eq!(markers.markers[0].name, valid_created_marker.name);
    assert_eq!(markers.markers[0].body, valid_created_marker.body);
    assert_eq!(markers.markers[0].color, "#abcdef");
    assert_eq!(
        marker_session_stamps(&state, &local_session_id),
        post_create_stamps,
        "invalid remote marker update should not stamp the local session"
    );

    let err = state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerUpdated {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker: updated_marker,
                session_mutation_stamp: Some(12),
            },
        )
        .expect_err("exact invalid remote marker update retry should still fail");
    assert!(
        err.to_string().contains(CONVERSATION_MARKER_COLOR_ERROR),
        "unexpected exact update retry error: {err:#}"
    );
    assert!(delta_events.try_recv().is_err());
    let markers = state
        .list_conversation_markers(&local_session_id)
        .expect("localized markers should list");
    assert_eq!(markers.markers.len(), 1);
    assert_eq!(markers.markers[0].kind, ConversationMarkerKind::Decision);
    assert_eq!(markers.markers[0].name, valid_created_marker.name);
    assert_eq!(markers.markers[0].body, valid_created_marker.body);
    assert_eq!(markers.markers[0].color, "#abcdef");
    assert_eq!(
        marker_session_stamps(&state, &local_session_id),
        post_create_stamps,
        "exact invalid remote marker update retry should not stamp the local session"
    );

    state
        .apply_remote_delta_event(
            &remote.id,
            DeltaEvent::ConversationMarkerUpdated {
                revision: 4,
                session_id: "remote-session-1".to_owned(),
                marker: valid_updated_marker,
                session_mutation_stamp: Some(12),
            },
        )
        .expect("valid update retry with the same revision should still apply");
    let published: DeltaEvent = serde_json::from_str(
        &delta_events
            .try_recv()
            .expect("valid update retry should publish"),
    )
    .expect("published update retry should decode");
    match published {
        DeltaEvent::ConversationMarkerUpdated { marker, .. } => {
            assert_eq!(marker.kind, ConversationMarkerKind::Checkpoint);
            assert_eq!(marker.name, "Remote marker updated");
            assert_eq!(marker.color, "#ef4444");
        }
        _ => panic!("expected ConversationMarkerUpdated delta"),
    }

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[tokio::test]
async fn marker_create_rejects_unsupported_color_values() {
    for color in INVALID_CONVERSATION_MARKER_COLORS {
        let state = test_app_state();
        let session_id = test_session_with_two_messages(&state);
        let encoded_session_id = encode_uri_component(&session_id);
        let (status, response): (StatusCode, Value) = request_json(
            &app_router(state.clone()),
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{encoded_session_id}/markers"))
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "kind": "decision",
                        "name": "Unsafe color",
                        "color": *color,
                        "messageId": "message-1"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "color: {color:?}");
        assert_marker_color_error(&response);
        let _ = fs::remove_file(state.persistence_path.as_path());
    }
}

#[tokio::test]
async fn marker_patch_rejects_unsupported_color_values() {
    for color in INVALID_CONVERSATION_MARKER_COLORS {
        let state = test_app_state();
        let session_id = test_session_with_two_messages(&state);
        let created = state
            .create_conversation_marker(
                &session_id,
                CreateConversationMarkerRequest {
                    kind: ConversationMarkerKind::Decision,
                    name: "Safe color".to_owned(),
                    body: None,
                    color: "#3b82f6".to_owned(),
                    message_id: "message-1".to_owned(),
                    end_message_id: None,
                },
            )
            .expect("marker should be created");
        let encoded_session_id = encode_uri_component(&session_id);
        let encoded_marker_id = encode_uri_component(&created.marker.id);
        let (status, response): (StatusCode, Value) = request_json(
            &app_router(state.clone()),
            Request::builder()
                .method("PATCH")
                .uri(format!(
                    "/api/sessions/{encoded_session_id}/markers/{encoded_marker_id}"
                ))
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "color": *color
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "color: {color:?}");
        assert_marker_color_error(&response);
        let _ = fs::remove_file(state.persistence_path.as_path());
    }
}

#[tokio::test]
async fn marker_json_rejection_uses_api_error_envelope() {
    let state = test_app_state();
    let (status, response): (StatusCode, Value) = request_json(
        &app_router(state),
        Request::builder()
            .method("POST")
            .uri("/api/sessions/session-1/markers")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from("{"))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.contains("invalid conversation marker request JSON")),
        "unexpected response: {response}"
    );
}

#[tokio::test]
async fn marker_patch_json_rejection_uses_api_error_envelope() {
    let state = test_app_state();
    let (status, response): (StatusCode, Value) = request_json(
        &app_router(state),
        Request::builder()
            .method("PATCH")
            .uri("/api/sessions/session-1/markers/marker-1")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from("{"))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.contains("invalid conversation marker request JSON")),
        "unexpected response: {response}"
    );
}

#[tokio::test]
async fn marker_patch_unknown_kind_rejection_uses_api_error_envelope() {
    let state = test_app_state();
    let (status, response): (StatusCode, Value) = request_json(
        &app_router(state),
        Request::builder()
            .method("PATCH")
            .uri("/api/sessions/session-1/markers/marker-1")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"kind":"decison"}"#))
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.contains("unsupported conversation marker kind `decison`")),
        "unexpected response: {response}"
    );
}

#[tokio::test]
async fn marker_patch_is_allowed_by_cors_preflight() {
    let response = request_response(
        &app_router(test_app_state()),
        Request::builder()
            .method("OPTIONS")
            .uri("/api/sessions/session-1/markers/marker-1")
            .header(axum::http::header::ORIGIN, "http://127.0.0.1:8787")
            .header(axum::http::header::ACCESS_CONTROL_REQUEST_METHOD, "PATCH")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let allow_methods = response
        .headers()
        .get(axum::http::header::ACCESS_CONTROL_ALLOW_METHODS)
        .expect("CORS preflight should include allowed methods")
        .to_str()
        .expect("allowed methods should be ASCII");
    assert!(
        allow_methods.contains("PATCH"),
        "expected PATCH in allow methods, saw {allow_methods}"
    );
}
