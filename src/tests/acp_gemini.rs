// ACP (Agent Client Protocol) is the JSON-RPC dialect spoken by Gemini CLI,
// Cursor, and OpenCode; TermAl implements the client side and drives
// each agent through `initialize`, `session/new`, optional `session/resume` or
// `session/load`, and prompt turns. Resume is used only when explicitly
// advertised under `sessionCapabilities.resume`; `session/load` likewise
// requires explicit support. Continuation errors never replace the saved id.
// Antigravity CLI is launched through this adapter for Gemini sessions.
// Its own cached credentials and settings remain operator-owned.

use super::*;

fn assert_emitted_acp_delegation_mcp_descriptor(
    written: &str,
    method: &str,
    parent_session_id: &str,
) {
    let request: Value = written
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|request: &Value| request["method"].as_str() == Some(method))
        .unwrap_or_else(|| panic!("{method} request should be emitted as JSON\n{written}"));
    let servers = request
        .pointer("/params/mcpServers")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{method} should emit mcpServers as an array\n{written}"));
    assert_eq!(
        servers.len(),
        1,
        "{method} should emit exactly the parent-scoped TermAl MCP bridge"
    );
    let server = &servers[0];
    assert_eq!(
        server.get("name").and_then(Value::as_str),
        Some(TERMAL_DELEGATION_MCP_SERVER_NAME)
    );
    assert!(
        server
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| !command.trim().is_empty()),
        "{method} should emit a non-empty delegation MCP command"
    );
    let args = server
        .get("args")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{method} should emit delegation MCP args"));
    assert!(
        args.iter()
            .any(|arg| arg.as_str() == Some("delegation-mcp")),
        "{method} should select delegation-mcp mode"
    );
    assert!(
        args.iter()
            .any(|arg| arg.as_str() == Some(parent_session_id)),
        "{method} should bind the parent session id"
    );
    assert_eq!(
        server.get("env"),
        Some(&json!([])),
        "{method} ACP McpServer.env must use the spec EnvVariable array shape"
    );
}

#[test]
fn acp_config_option_display_text_is_bounded_before_persistence() {
    let oversized_label = "L".repeat(MAX_ACP_OPTION_LABEL_CHARS + 1);
    let oversized_description = "D".repeat(MAX_ACP_OPTION_DESCRIPTION_CHARS + 1);
    let options = acp_session_config_options(
        &json!({
            "configOptions": [{
                "id": "model",
                "options": [{
                    "value": "openai/gpt-5.6-sol",
                    "name": oversized_label,
                    "description": oversized_description,
                }]
            }]
        }),
        "model",
        Some(MAX_OPENCODE_MODEL_CHARS),
    );

    assert_eq!(options.len(), 1);
    assert_eq!(
        options[0].label, "openai/gpt-5.6-sol",
        "invalid agent labels should fall back to the already-bounded value"
    );
    assert_eq!(
        options[0].description, None,
        "invalid agent descriptions must not enter persistence or SSE state"
    );
}

// Pins `acp_supports_session_load` reading the modern `agentCapabilities.loadSession`
// boolean from an `initialize` response. Guards against drift in the JSON pointer
// path or boolean polarity, which would silently break resume support detection.
#[test]
fn acp_supports_session_load_reads_agent_capabilities() {
    assert_eq!(
        acp_supports_session_load(&json!({
            "agentCapabilities": {
                "loadSession": false,
            }
        })),
        Some(false)
    );
    assert_eq!(
        acp_supports_session_load(&json!({
            "agentCapabilities": {
                "loadSession": true,
            }
        })),
        Some(true)
    );
}

// Capability authority comes only from the ACP v1 envelope and shapes.
#[test]
fn acp_capabilities_reject_legacy_envelopes_and_malformed_flags() {
    assert_eq!(
        acp_supports_session_load(&json!({
            "capabilities": { "loadSession": true }
        })),
        None
    );
    assert_eq!(
        acp_supports_session_load(&json!({
            "agentCapabilities": { "loadSession": "true" }
        })),
        None
    );
    assert_eq!(acp_supports_session_load(&json!({})), None);
    assert_eq!(
        acp_supports_session_resume(&json!({
            "agentCapabilities": { "sessionCapabilities": { "resume": {} } }
        })),
        Some(true)
    );
    for value in [
        json!(true),
        json!(false),
        json!(null),
        json!([]),
        json!("resume"),
    ] {
        assert_eq!(
            acp_supports_session_resume(&json!({
                "agentCapabilities": { "sessionCapabilities": { "resume": value } }
            })),
            Some(false)
        );
    }
    assert_eq!(
        acp_supports_session_resume(&json!({
            "capabilities": { "sessionCapabilities": { "resume": {} } }
        })),
        None
    );
    assert_eq!(acp_supports_session_resume(&json!({})), None);
}

// Pins `AcpRuntimeState::default().capabilities == None`. Guards against a
// default with pre-filled capabilities, which would bias resume behavior
// before `initialize` has actually been processed.
#[test]
fn acp_runtime_state_defaults_session_load_support_to_unknown() {
    let default_state = AcpRuntimeState::default();
    assert!(
        default_state.capabilities.is_none(),
        "default capabilities must not authorize a session/load probe"
    );
}

// Explicit loadSession support resumes the saved conversation and suppresses replay.
#[test]
fn acp_session_resume_loads_when_explicitly_advertised() {
    let state = test_app_state();
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Cursor),
            name: Some("Cursor Resume".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: Some("auto".to_owned()),
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: Some(CursorMode::Ask),
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .expect("Cursor session should be created");
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState::default()));
    update_acp_runtime_capabilities(
        &runtime_state,
        &json!({
            "agentCapabilities": { "loadSession": true }
        }),
    );
    let writer = SharedBufferWriter::default();
    let thread_writer = writer.clone();
    let thread_pending_requests = pending_requests.clone();
    let thread_state = state.clone();
    let thread_runtime_state = runtime_state.clone();
    let thread_session_id = created.session_id.clone();
    let handle = std::thread::spawn(move || {
        let mut stdin = thread_writer;
        ensure_acp_session_ready(
            &mut stdin,
            &thread_pending_requests,
            &thread_state,
            &thread_session_id,
            &thread_runtime_state,
            AcpAgent::Cursor,
            &AcpPromptCommand {
                cwd: thread_state.default_workdir.clone(),
                cursor_mode: Some(CursorMode::Ask),
                model: "auto".to_owned(),
                opencode_effort: None,
                opencode_mode: None,
                prompt: "Resume the prior session".to_owned(),
                resume_session_id: Some("cursor-session-1".to_owned()),
            },
        )
    });

    let (_load_request_id, load_sender) = take_pending_acp_request(&pending_requests);
    load_sender
        .send(Ok(json!({
            "configOptions": [
                {
                    "id": "model",
                    "currentValue": "auto",
                    "options": [
                        {
                            "value": "auto",
                            "name": "Auto"
                        }
                    ]
                },
                {
                    "id": "mode",
                    "currentValue": "ask",
                    "options": [
                        {
                            "value": "ask",
                            "name": "Ask"
                        }
                    ]
                }
            ]
        })))
        .expect("session/load response should send");

    let external_session_id = handle
        .join()
        .expect("Cursor ACP worker should finish")
        .expect("Cursor resume should reuse the persisted session");
    assert_eq!(external_session_id, "cursor-session-1");

    let written = writer.contents();
    assert!(
        written.contains("\"method\":\"session/load\""),
        "session/load request should be written\n{written}"
    );
    assert_emitted_acp_delegation_mcp_descriptor(&written, "session/load", &created.session_id);
    assert!(
        !written.contains("\"method\":\"session/new\""),
        "session/new should not be written when resuming with advertised load support\n{written}"
    );

    let session = state
        .snapshot()
        .sessions
        .into_iter()
        .find(|session| session.id == created.session_id)
        .expect("updated Cursor session should be present");
    assert_eq!(
        session.external_session_id.as_deref(),
        Some("cursor-session-1")
    );

    let runtime_state = runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned");
    assert_eq!(
        runtime_state.current_session_id.as_deref(),
        Some("cursor-session-1")
    );
    assert_eq!(
        runtime_state
            .capabilities
            .as_ref()
            .and_then(|caps| caps.supports_session_load),
        Some(true)
    );
}

// A missing capability must not replace an existing conversation.
#[test]
fn acp_session_resume_without_advertised_capability_preserves_saved_id() {
    for agent in [Agent::Cursor, Agent::Gemini, Agent::OpenCode, Agent::Kimi] {
        for capabilities in [
            None,
            Some(AcpCapabilities::default()),
            Some(AcpCapabilities {
                supports_session_load: Some(false),
                supports_session_resume: Some(false),
            }),
        ] {
            let state = test_app_state();
            let session_id = test_session_id(&state, agent);
            state
                .set_external_session_id(&session_id, "saved-session".to_owned())
                .unwrap();
            let pending = Arc::new(Mutex::new(HashMap::new()));
            let runtime = Arc::new(Mutex::new(AcpRuntimeState {
                capabilities,
                ..AcpRuntimeState::default()
            }));
            let mut writer = SharedBufferWriter::default();
            let error = ensure_acp_session_ready(
                &mut writer,
                &pending,
                &state,
                &session_id,
                &runtime,
                agent.acp_runtime().unwrap(),
                &AcpPromptCommand {
                    cwd: state.default_workdir.clone(),
                    cursor_mode: None,
                    model: "auto".to_owned(),
                    opencode_effort: None,
                    opencode_mode: None,
                    prompt: "Continue".to_owned(),
                    resume_session_id: Some("saved-session".to_owned()),
                },
            )
            .expect_err("missing capability cannot start or replace a conversation");
            assert!(error.to_string().contains("did not advertise"), "{error:#}");
            assert!(writer.contents().is_empty());
            assert!(pending.lock().unwrap().is_empty());
            let inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            assert_eq!(
                inner.sessions[index].external_session_id.as_deref(),
                Some("saved-session")
            );
            assert!(runtime.lock().unwrap().current_session_id.is_none());
        }
    }
}

// Pins the preferred restart path: an explicitly advertised resume capability
// sends `session/resume` with cwd + MCP descriptors and never replays through
// `session/load` or creates a replacement conversation.
#[test]
fn acp_session_resume_prefers_resume_when_explicitly_supported() {
    let state = test_app_state();
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Cursor),
            name: Some("Cursor Resume".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: Some("auto".to_owned()),
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: Some(CursorMode::Ask),
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .expect("Cursor session should be created");
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        capabilities: Some(AcpCapabilities {
            supports_session_load: Some(true),
            supports_session_resume: Some(true),
        }),
        ..AcpRuntimeState::default()
    }));
    let writer = SharedBufferWriter::default();
    let thread_writer = writer.clone();
    let thread_pending_requests = pending_requests.clone();
    let thread_state = state.clone();
    let thread_runtime_state = runtime_state.clone();
    let thread_session_id = created.session_id.clone();
    let handle = std::thread::spawn(move || {
        let mut stdin = thread_writer;
        ensure_acp_session_ready(
            &mut stdin,
            &thread_pending_requests,
            &thread_state,
            &thread_session_id,
            &thread_runtime_state,
            AcpAgent::Cursor,
            &AcpPromptCommand {
                cwd: thread_state.default_workdir.clone(),
                cursor_mode: Some(CursorMode::Ask),
                model: "auto".to_owned(),
                opencode_effort: None,
                opencode_mode: None,
                prompt: "Resume the prior session".to_owned(),
                resume_session_id: Some("cursor-session-1".to_owned()),
            },
        )
    });

    let (_resume_request_id, resume_sender) = take_pending_acp_request(&pending_requests);
    resume_sender
        .send(Ok(json!({
            "configOptions": [
                {
                    "id": "model",
                    "currentValue": "auto",
                    "options": [{ "value": "auto", "name": "Auto" }]
                },
                {
                    "id": "mode",
                    "currentValue": "ask",
                    "options": [{ "value": "ask", "name": "Ask" }]
                }
            ]
        })))
        .expect("session/resume response should send");

    let external_session_id = handle
        .join()
        .expect("Cursor ACP worker should finish")
        .expect("Cursor resume should reuse the persisted session");
    assert_eq!(external_session_id, "cursor-session-1");

    let written = writer.contents();
    assert!(
        written.contains("\"method\":\"session/resume\""),
        "session/resume request should be written\n{written}"
    );
    assert_emitted_acp_delegation_mcp_descriptor(&written, "session/resume", &created.session_id);
    assert!(
        !written.contains("\"method\":\"session/load\"")
            && !written.contains("\"method\":\"session/new\""),
        "resume support must avoid transcript-replaying load and replacement new requests\n{written}"
    );
    assert!(
        !runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .is_loading_history,
        "session/resume must not suppress live updates as replay history"
    );
}

// Neither a generic error code nor nested/prose invalid-id hints authorize
// replacing the conversation after an advertised continuation method fails.
#[test]
fn acp_continuation_errors_preserve_saved_id_and_advertised_capabilities() {
    for agent in [Agent::Cursor, Agent::Gemini, Agent::OpenCode] {
        for resume in [false, true] {
            for (code, message, data) in [
                (-32601, "Method not found", Value::Null),
                (
                    -32602,
                    "resume rejected",
                    json!({"type": "invalidSessionIdentifier"}),
                ),
                (
                    -32603,
                    "Invalid session identifier",
                    json!({"details": [{"error": "invalidSessionId"}]}),
                ),
            ] {
                let state = test_app_state();
                let session_id = test_session_id(&state, agent);
                state
                    .set_external_session_id(&session_id, "saved-session".to_owned())
                    .unwrap();
                let pending = Arc::new(Mutex::new(HashMap::new()));
                let runtime = Arc::new(Mutex::new(AcpRuntimeState {
                    capabilities: Some(AcpCapabilities {
                        supports_session_load: Some(true),
                        supports_session_resume: Some(resume),
                    }),
                    ..AcpRuntimeState::default()
                }));
                let writer = SharedBufferWriter::default();
                let worker_state = state.clone();
                let worker_session = session_id.clone();
                let worker_pending = pending.clone();
                let worker_runtime = runtime.clone();
                let mut worker_writer = writer.clone();
                let worker = std::thread::spawn(move || {
                    ensure_acp_session_ready(
                        &mut worker_writer,
                        &worker_pending,
                        &worker_state,
                        &worker_session,
                        &worker_runtime,
                        agent.acp_runtime().unwrap(),
                        &AcpPromptCommand {
                            cwd: worker_state.default_workdir.clone(),
                            cursor_mode: None,
                            model: "auto".to_owned(),
                            opencode_effort: None,
                            opencode_mode: None,
                            prompt: "Continue".to_owned(),
                            resume_session_id: Some("saved-session".to_owned()),
                        },
                    )
                });
                let (_, response) = take_pending_acp_request(&pending);
                assert_eq!(runtime.lock().unwrap().is_loading_history, !resume);
                response
                    .send(Err(AcpResponseError::JsonRpc(AcpJsonRpcError {
                        code: Some(code),
                        message: message.to_owned(),
                        data: Some(data),
                    })))
                    .unwrap();
                worker
                    .join()
                    .unwrap()
                    .expect_err("continuation must fail visibly");
                let requests = writer
                    .contents()
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(requests.len(), 1, "no session/new fallback is permitted");
                assert_eq!(
                    requests[0]["method"],
                    if resume {
                        "session/resume"
                    } else {
                        "session/load"
                    }
                );
                let inner = state.inner.lock().unwrap();
                let index = inner.find_session_index(&session_id).unwrap();
                assert_eq!(
                    inner.sessions[index].external_session_id.as_deref(),
                    Some("saved-session")
                );
                let runtime = runtime.lock().unwrap();
                assert!(!runtime.is_loading_history);
                assert!(runtime.current_session_id.is_none());
                assert_eq!(
                    runtime.capabilities.as_ref().unwrap().supports_session_load,
                    Some(true)
                );
                assert_eq!(
                    runtime
                        .capabilities
                        .as_ref()
                        .unwrap()
                        .supports_session_resume,
                    Some(resume)
                );
            }
        }
    }
}

#[test]
fn established_cursor_config_refresh_preserves_legacy_noop_contract() {
    let state = test_app_state();
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Cursor),
            name: Some("Cursor Refresh".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: Some("auto".to_owned()),
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: Some(CursorMode::Ask),
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .expect("Cursor session should be created");
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        current_session_id: Some("cursor-existing".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let writer = SharedBufferWriter::default();
    let mut stdin = writer.clone();

    handle_acp_session_config_refresh(
        &mut stdin,
        &pending_requests,
        &state,
        &created.session_id,
        &runtime_state,
        AcpAgent::Cursor,
        AcpPromptCommand {
            cwd: state.default_workdir.clone(),
            cursor_mode: Some(CursorMode::Ask),
            model: "auto".to_owned(),
            opencode_effort: None,
            opencode_mode: None,
            prompt: String::new(),
            resume_session_id: Some("cursor-existing".to_owned()),
        },
    )
    .expect("established Cursor refresh should remain a successful no-op");
    assert!(writer.contents().is_empty());
}

// Pins the ACP cancel wire contract: the active external session id is sent in
// a fire-and-forget `session/cancel` notification without allocating a pending
// request or waiting for a response that the protocol never sends.
#[test]
fn acp_cancel_sends_notification_for_active_external_session() {
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        current_session_id: Some("cursor-session-1".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let writer = SharedBufferWriter::default();
    let mut cancel_writer = writer.clone();
    handle_acp_cancel_command(&mut cancel_writer, &runtime_state, AcpAgent::Cursor)
        .expect("cancel notification should be written");

    let written = writer.contents();
    let notification: Value =
        serde_json::from_str(written.trim()).expect("cancel notification should be JSON");
    assert!(
        notification.get("id").is_none()
            && notification.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && notification.get("method").and_then(Value::as_str) == Some("session/cancel")
            && notification
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                == Some("cursor-session-1"),
        "session/cancel must be a notification for the active external session\n{written}"
    );
}

// Pins the initialization race: a stop before session readiness has no wire
// target and must not turn that ordinary no-op into a runtime failure.
#[test]
fn acp_cancel_before_external_session_ready_is_a_noop() {
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState::default()));
    let writer = SharedBufferWriter::default();
    let mut cancel_writer = writer.clone();

    handle_acp_cancel_command(&mut cancel_writer, &runtime_state, AcpAgent::OpenCode)
        .expect("cancel before session readiness should be harmless");

    assert!(
        writer.contents().is_empty(),
        "no cancellation frame should be written without an external session"
    );
}

// Pins the graceful stop path: notification delivery plus a settled prompt
// preserves the external-session continuity signal while still
// terminating the detached subprocess.
#[test]
fn acp_stop_preserves_continuity_after_cancelled_prompt_settles() {
    let fixture = phase_sync::ParkedProcess::spawn();
    let process = fixture.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    let turn_lifecycle: AcpTurnLifecycle = Arc::new((Mutex::new(true), Condvar::new()));
    let runtime = AcpRuntimeHandle {
        agent: AcpAgent::OpenCode,
        runtime_id: "acp-clean-cancel".to_owned(),
        input_tx,
        #[cfg(windows)]
        process_tree: None,
        process: process.clone(),
        turn_lifecycle: turn_lifecycle.clone(),
    };
    let responder = std::thread::spawn(move || {
        match recv_within_guard(&input_rx, "cancel command should arrive")
            .expect("cancel command should arrive")
        {
            AcpRuntimeCommand::Cancel => {
                set_acp_turn_active(&turn_lifecycle, false);
            }
            _ => panic!("expected ACP cancellation command"),
        }
    });

    runtime
        .stop_with_grace(Duration::from_secs(1))
        .expect("clean ACP stop should succeed");
    responder.join().expect("cancel responder should finish");
    phase_sync::process_exit(&process, "cleanly canceled ACP subprocess reaped");
}

// Pins the never-settles branch without timing assertions: once cancel was
// queued but the prompt lifecycle remains active beyond the injected
// grace, the subprocess is killed but the external session id remains owned by
// the explicit continuation contract rather than this local process observation.
#[test]
fn acp_stop_kills_after_cancel_grace_when_prompt_never_settles() {
    let fixture = phase_sync::ParkedProcess::spawn();
    let process = fixture.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    let turn_lifecycle: AcpTurnLifecycle = Arc::new((Mutex::new(true), Condvar::new()));
    let runtime = AcpRuntimeHandle {
        agent: AcpAgent::OpenCode,
        runtime_id: "acp-stuck-cancel".to_owned(),
        input_tx,
        #[cfg(windows)]
        process_tree: None,
        process: process.clone(),
        turn_lifecycle,
    };
    let responder = std::thread::spawn(move || {
        match recv_within_guard(&input_rx, "cancel command should arrive")
            .expect("cancel command should arrive")
        {
            AcpRuntimeCommand::Cancel => {}
            _ => panic!("expected ACP cancellation command"),
        }
    });

    runtime
        .stop_with_grace(Duration::from_millis(20))
        .expect("fallback ACP stop should kill the process");
    responder.join().expect("cancel responder should finish");
    phase_sync::process_exit(
        &process,
        "never-settling ACP subprocess killed after cancel grace",
    );
}

// Pins the dead-writer fallback and continuity ownership. Failure to enqueue a
// local cancel command still kills the detached process, but it cannot prove
// the external ACP session invalid and therefore must not request id clearing.
#[test]
fn acp_stop_with_disconnected_writer_kills_but_preserves_continuity() {
    let fixture = phase_sync::ParkedProcess::spawn();
    let process = fixture.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    drop(input_rx);
    let runtime = AcpRuntimeHandle {
        agent: AcpAgent::OpenCode,
        runtime_id: "acp-disconnected-cancel".to_owned(),
        input_tx,
        #[cfg(windows)]
        process_tree: None,
        process: process.clone(),
        turn_lifecycle: Arc::new((Mutex::new(true), Condvar::new())),
    };

    shutdown_stopped_runtime(KillableRuntime::Acp(runtime), "disconnected ACP test")
        .expect("disconnected cancel should fall back to process termination");
    phase_sync::process_exit(&process, "disconnected ACP subprocess reaped");
}

#[test]
fn cursor_deliberate_stop_keeps_immediate_termination_contract() {
    let fixture = phase_sync::ParkedProcess::spawn();
    let process = fixture.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    let runtime = AcpRuntimeHandle {
        agent: AcpAgent::Cursor,
        runtime_id: "cursor-immediate-stop".to_owned(),
        input_tx,
        #[cfg(windows)]
        process_tree: None,
        process: process.clone(),
        turn_lifecycle: Arc::new((Mutex::new(true), Condvar::new())),
    };

    shutdown_stopped_runtime(KillableRuntime::Acp(runtime), "Cursor immediate stop test")
        .expect("Cursor stop should terminate without ACP cancel grace");

    assert!(
        matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
        "the OpenCode-only graceful stop must not enqueue session/cancel for Cursor"
    );
    phase_sync::process_exit(
        &process,
        "Cursor subprocess reaped without ACP cancellation",
    );
}

fn agy_fixture_executable(dir: &FsPath) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(if cfg!(windows) { "agy.exe" } else { "agy" });
    fs::write(&path, "native executable discovery fixture; never executed").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::canonicalize(path).unwrap()
}

#[test]
fn gemini_launches_antigravity_acp_with_each_approval_mode() {
    let root = TestTempRoot::create("agy-launch");
    let exe = agy_fixture_executable(&root.path().join("native path with spaces"));
    // Assert the command delivered to the process boundary, including no legacy
    // flags, rather than testing a second implementation of the mapping.
    for (mode, expected) in [
        (None, vec!["acp"]),
        (Some(GeminiApprovalMode::Default), vec!["acp"]),
        (
            Some(GeminiApprovalMode::Yolo),
            vec!["acp", "--dangerously-skip-permissions"],
        ),
        (
            Some(GeminiApprovalMode::AutoEdit),
            vec!["acp", "--mode", "accept-edits"],
        ),
        (
            Some(GeminiApprovalMode::Plan),
            vec!["acp", "--mode", "plan"],
        ),
    ] {
        let command = gemini_acp_command(Some(exe.clone()), mode).unwrap();
        assert_eq!(command.get_program(), exe.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            expected
                .iter()
                .map(std::ffi::OsStr::new)
                .collect::<Vec<_>>()
        );
        assert!(
            command.get_envs().next().is_none(),
            "launch must not inject credential or settings overrides"
        );
    }
    assert!(gemini_acp_command(None, None).is_err());
}

#[test]
fn gemini_discovery_uses_native_agy_and_pins_it_before_changing_cwd() {
    let root = TestTempRoot::create("agy-discovery");
    let shim = root.path().join("shim");
    fs::create_dir_all(&shim).unwrap();
    for name in ["agy.cmd", "agy.bat", "agy.ps1", "gemini.exe", "gemini"] {
        fs::write(shim.join(name), "not the Antigravity native executable").unwrap();
    }
    let path = std::env::join_paths([&shim]).unwrap();
    assert!(resolve_gemini_executable_with(Some(&path), None).is_none());
    let install = agy_fixture_executable(&root.path().join("agy/bin"));
    if cfg!(windows) {
        assert_eq!(
            resolve_gemini_executable_with(Some(&path), Some(root.path())),
            Some(install.clone())
        );
        assert_eq!(
            resolve_gemini_executable_with(None, Some(root.path())),
            Some(install)
        );
    }
    let path_dir = root.path().join("path with spaces");
    let native = agy_fixture_executable(&path_dir);
    let path = std::env::join_paths([&shim, &path_dir]).unwrap();
    assert_eq!(
        resolve_gemini_executable_with(Some(&path), Some(root.path())),
        Some(native.clone())
    );
    let ready = gemini_agent_readiness_with(|| Some(native));
    assert_eq!(ready.agent, Agent::Gemini);
    assert_eq!(ready.status, AgentReadinessStatus::Ready);
    assert!(!ready.blocking);
    assert!(gemini_agent_readiness_with(|| None).blocking);
}

#[cfg(unix)]
#[test]
fn gemini_discovery_skips_nonexecutable_agy_files() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestTempRoot::create("agy-nonexecutable");
    let first = root.path().join("nonexecutable");
    let first_exe = agy_fixture_executable(&first);
    fs::set_permissions(first_exe, fs::Permissions::from_mode(0o644)).unwrap();
    let second = root.path().join("executable");
    let native = agy_fixture_executable(&second);
    let path = std::env::join_paths([first, second]).unwrap();
    assert_eq!(
        resolve_gemini_executable_with(Some(&path), None),
        Some(native)
    );
}

#[test]
fn gemini_auth_uses_only_advertised_noninteractive_methods() {
    let advertised = json!({"authMethods":[
        {"id":"oauth-personal"}, {"id":"oauth-business"}, {"id":"terminal-login"},
        {"id":"gemini-api-key"}, {"id":"agent-platform"}
    ]});
    assert_eq!(agy_auth_method_with(&advertised, false, false), None);
    assert_eq!(
        agy_auth_method_with(&advertised, true, false).as_deref(),
        Some("gemini-api-key")
    );
    assert_eq!(
        agy_auth_method_with(&advertised, false, true).as_deref(),
        Some("agent-platform")
    );
    for initialization in [
        json!({}),
        json!({"authMethods":[]}),
        json!({"authMethods":[{"id":"oauth-personal"},{"id":"terminal-login"},{"id":"vertex-ai"}]}),
    ] {
        assert_eq!(agy_auth_method_with(&initialization, true, true), None);
    }
}

#[test]
fn gemini_readiness_and_auth_do_not_consume_legacy_settings_or_dotenv() {
    home_fixture::run(
        "tests::acp_gemini::gemini_readiness_and_auth_do_not_consume_legacy_settings_or_dotenv",
        |home| {
            let legacy = home.join(".gemini");
            fs::create_dir_all(&legacy).unwrap();
            let settings = legacy.join("settings.json");
            let dotenv = legacy.join(".env");
            fs::write(
                &settings,
                r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
            )
            .unwrap();
            fs::write(&dotenv, "GEMINI_API_KEY=fixture-not-a-real-key\n").unwrap();
            let before = fs::read(&settings).unwrap();
            let ready = gemini_agent_readiness_with(|| Some(home.join("agy.exe")));
            assert!(
                !ready.blocking,
                "cached login is checked by agy, not legacy file heuristics"
            );
            assert_eq!(
                select_acp_auth_method(
                    &json!({"authMethods":[{"id":"gemini-api-key"},{"id":"oauth-personal"}]}),
                    AcpAgent::Gemini,
                    home.to_str().unwrap()
                ),
                None
            );
            assert_eq!(fs::read(&settings).unwrap(), before);
        },
    );
}

#[path = "acp_gemini/permissions.rs"]
mod permissions;

fn gemini_reasoning_fixture(model: &str, effort: Option<&str>) -> Value {
    let mut options = vec![json!({
        "id": "model", "type": "select", "currentValue": model,
        "options": [{"value": "gemini-pro", "name": "Gemini Pro"},
                    {"value": "gemini-flash", "name": "Gemini Flash"},
                    {"value": "auto", "name": "Auto"}]
    })];
    if let Some(effort) = effort {
        options.push(json!({
            "id": "reasoning-tier", "category": "thought_level", "type": "select",
            "currentValue": effort,
            "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"},
                        {"value": "high", "name": "High"}]
        }));
    }
    json!({"sessionId": "agy-conversation", "configOptions": options})
}

struct GeminiConfigWriter<F> {
    frame: Vec<u8>,
    on_request: F,
}

impl<F: FnMut(&Value)> Write for GeminiConfigWriter<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.frame.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let request = serde_json::from_slice(&self.frame)?;
        self.frame.clear();
        // Publish the entire scripted exchange before the writer consumes its
        // reply. No race or clock determines which observation is newer.
        (self.on_request)(&request);
        Ok(())
    }
}

struct GeminiConfigFixture {
    state: AppState,
    session_id: String,
    handle: AcpRuntimeHandle,
    pending: AcpPendingRequestMap,
    runtime: Arc<Mutex<AcpRuntimeState>>,
}

/// A prompt that has been written; its reply thread may still be running.
/// That thread clears the in-flight flag before it ends the turn, and ending
/// the turn changes the state. So the prompt is over when the thread says it
/// has finished, not when the flag is clear. Only the thread's exit makes
/// that word, and both answers below hand it on: neither can be given from
/// the flag.
struct GeminiPromptInFlight<'a> {
    lifecycle: &'a AcpTurnLifecycle,
    reply_done: crate::acp::TestAcpPromptReplyDoneWait,
}

impl GeminiPromptInFlight<'_> {
    /// The reply thread's word that the prompt is over, if it has given it.
    /// Does not wait. The thread gives its word once, so this takes the
    /// prompt: it hands back the word, or the prompt still in flight.
    fn try_finish(self) -> Result<crate::acp::TestAcpPromptReplyFinished, Self> {
        match self.reply_done.finished().try_recv() {
            Ok(finished) => Ok(finished),
            Err(mpsc::TryRecvError::Empty) => Err(self),
            Err(mpsc::TryRecvError::Disconnected) => {
                panic!("the prompt reply thread ended without giving its word")
            }
        }
    }

    /// Waits for the reply thread's word that the prompt is over.
    fn finish(self) -> crate::acp::TestAcpPromptReplyFinished {
        assert!(wait_for_acp_turn_settle(
            self.lifecycle,
            crate::TEST_PHASE_DEADLOCK_GUARD,
        ));
        phase_sync::receive(
            self.reply_done.finished(),
            "the prompt reply thread finished",
        )
    }
}

impl GeminiConfigFixture {
    fn new(default_effort: &str) -> Self {
        Self::with_model(default_effort, "gemini-pro")
    }

    fn with_model(default_effort: &str, model: &str) -> Self {
        Self::with_requested_effort(default_effort, model, None)
    }

    fn with_requested_effort(default_effort: &str, model: &str, requested: Option<&str>) -> Self {
        let state = test_app_state();
        state
            .update_app_settings(
                serde_json::from_value(json!({"defaultGeminiEffort": default_effort})).unwrap(),
            )
            .unwrap();
        let session_id = state
            .create_session_with_agent_setup_validator(
                serde_json::from_value(
                    json!({"agent": "Gemini", "model": model, "geminiRequestedEffort": requested}),
                )
                .unwrap(),
                |_, _| Ok(()),
            )
            .unwrap()
            .session_id;
        let (handle, _rx) = test_acp_runtime_handle(AcpAgent::Gemini, "agy-config-fixture");
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            inner.session_mut_by_index(index).unwrap().runtime =
                SessionRuntime::Acp(handle.clone());
        }
        Self {
            state,
            session_id,
            handle,
            pending: Arc::new(Mutex::new(HashMap::new())),
            runtime: Arc::new(Mutex::new(AcpRuntimeState::default())),
        }
    }

    fn restore_conversation(&mut self, capabilities: Value) {
        let mut saved = load_state(&self.state.persistence_path).unwrap().unwrap();
        let index = saved.find_session_index(&self.session_id).unwrap();
        let mut record = saved.sessions.remove(index);
        assert!(record.session.model_options.is_empty());
        let (replacement, _rx) = test_acp_runtime_handle(AcpAgent::Gemini, "agy-replacement");
        record.runtime = SessionRuntime::Acp(replacement.clone());
        let mut inner = self.state.inner.lock().unwrap();
        let index = inner.find_session_index(&self.session_id).unwrap();
        inner.sessions[index] = record;
        drop(inner);
        self.handle = replacement;
        self.runtime = Arc::new(Mutex::new(AcpRuntimeState::default()));
        update_acp_runtime_capabilities(&self.runtime, &capabilities);
    }

    fn read(&self, message: Value) {
        handle_acp_message(
            &message,
            &self.state,
            &self.session_id,
            &RuntimeToken::Acp(self.handle.runtime_id.clone()),
            &self.pending,
            &self.runtime,
            &self.handle.input_tx,
            &mut AcpTurnState::default(),
            &mut SessionRecorder::new(self.state.clone(), self.session_id.clone()),
            AcpAgent::Gemini,
        )
        .unwrap();
    }

    fn notify_config(&self, model: &str, effort: Option<&str>) {
        let mut update = gemini_reasoning_fixture(model, effort);
        update["sessionUpdate"] = json!("config_option_update");
        self.read(json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "agy-conversation", "update": update}
        }));
    }

    fn reply(&self, request: &Value, config: Value) {
        self.read(json!({"jsonrpc": "2.0", "id": request["id"], "result": config}));
    }

    fn command(&self, model: &str) -> AcpPromptCommand {
        AcpPromptCommand {
            cwd: self.state.default_workdir.clone(),
            model: model.to_owned(),
            prompt: String::new(),
            resume_session_id: None,
            cursor_mode: None,
            opencode_effort: None,
            opencode_mode: None,
        }
    }

    fn configure_command(
        &self,
        command: AcpPromptCommand,
        on_request: impl FnMut(&Value),
    ) -> Result<String> {
        ensure_acp_session_ready(
            &mut GeminiConfigWriter {
                frame: Vec::new(),
                on_request,
            },
            &self.pending,
            &self.state,
            &self.session_id,
            &self.runtime,
            AcpAgent::Gemini,
            &command,
        )
    }

    fn configure(&self, model: &str, on_request: impl FnMut(&Value)) {
        let session = self
            .configure_command(self.command(model), on_request)
            .unwrap();
        assert_eq!(session, "agy-conversation");
    }

    fn refresh(&self, model: &str, on_request: impl FnMut(&Value)) -> Result<()> {
        self.refresh_with_budget(model, None, on_request)
    }

    fn refresh_with_budget(
        &self,
        model: &str,
        budget: Option<&GeminiRefreshBudget>,
        on_request: impl FnMut(&Value),
    ) -> Result<()> {
        let mut command = self.command(model);
        command.resume_session_id = self.durable_id();
        handle_acp_session_config_refresh_bounded(
            &mut GeminiConfigWriter {
                frame: Vec::new(),
                on_request,
            },
            &self.pending,
            &self.state,
            &self.session_id,
            &self.runtime,
            AcpEngramMcpSource::Runtime {
                token: &RuntimeToken::Acp(self.handle.runtime_id.clone()),
                engram: None,
            },
            AcpAgent::Gemini,
            command,
            budget,
        )
    }

    /// Writes one prompt and returns once it is written; the agent has
    /// answered it by then only when `on_request` replies as it is called.
    /// Its reply thread may still be running: the prompt is over only when
    /// [`GeminiPromptInFlight`] says so.
    fn start_prompt(
        &self,
        model: &str,
        on_request: impl FnMut(&Value),
    ) -> Result<GeminiPromptInFlight<'_>> {
        let mut command = self.command(model);
        command.resume_session_id = self.durable_id();
        let reply_done = crate::acp::register_acp_prompt_reply_done(&self.handle.turn_lifecycle);
        handle_acp_prompt_command(
            &mut GeminiConfigWriter {
                frame: Vec::new(),
                on_request,
            },
            &self.pending,
            &self.state,
            &self.session_id,
            &self.runtime,
            &self.handle.turn_lifecycle,
            &RuntimeToken::Acp(self.handle.runtime_id.clone()),
            None,
            AcpAgent::Gemini,
            command,
        )?;
        Ok(GeminiPromptInFlight {
            lifecycle: &self.handle.turn_lifecycle,
            reply_done,
        })
    }

    /// Runs one prompt to its end and hands back the reply thread's word for
    /// it: what the caller does next must not run beside that thread's
    /// change of state.
    fn prompt(
        &self,
        model: &str,
        on_request: impl FnMut(&Value),
    ) -> Result<crate::acp::TestAcpPromptReplyFinished> {
        Ok(self.start_prompt(model, on_request)?.finish())
    }

    fn prompt_until_settled(
        &self,
        model: &str,
        on_request: impl FnMut(&Value),
    ) -> Result<crate::acp::TestAcpPromptReplyFinished> {
        let in_flight = self.start_prompt(model, on_request)?;
        // Require the synchronous test callback to have already answered
        // `session/prompt` before waiting; once answered, the spawned response
        // thread unconditionally clears `turn_lifecycle` (on both Ok and Err)
        // with no wall-clock timeout dependency.
        assert!(
            self.pending
                .lock()
                .expect("ACP pending requests mutex poisoned")
                .is_empty(),
            "prompt_until_settled requires on_request to answer session/prompt synchronously"
        );
        let (active_lock, condvar) = &*self.handle.turn_lifecycle;
        let active = active_lock
            .lock()
            .expect("ACP turn lifecycle mutex poisoned");
        let active = condvar
            .wait_while(active, |active| *active)
            .expect("ACP turn lifecycle mutex poisoned while waiting");
        drop(active);
        Ok(in_flight.finish())
    }

    fn prepare_prompt_discovery(
        &self,
        discovery: &GeminiPromptDiscovery<'_>,
        on_request: impl FnMut(&Value),
    ) -> Result<PreparedAcpSession> {
        let mut command = self.command(&self.session().model);
        command.resume_session_id = self.durable_id();
        prepare_acp_session_with_budget(
            &mut GeminiConfigWriter {
                frame: Vec::new(),
                on_request,
            },
            &self.pending,
            &self.state,
            &self.session_id,
            &self.runtime,
            AcpEngramMcpSource::Runtime {
                token: &RuntimeToken::Acp(self.handle.runtime_id.clone()),
                engram: None,
            },
            AcpAgent::Gemini,
            &command,
            AcpSessionPurpose::Prompt,
            None,
            Some(discovery),
        )
    }

    fn durable_id(&self) -> Option<String> {
        let inner = self.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&self.session_id).unwrap()]
            .external_session_id
            .clone()
    }

    fn session(&self) -> Session {
        self.state.get_session(&self.session_id).unwrap().session
    }

    fn update_settings(&self, request: Value) -> Result<StateResponse, ApiError> {
        self.state
            .update_session_settings(&self.session_id, serde_json::from_value(request).unwrap())
    }
}

#[test]
fn gemini_reasoning_prompt_reconciles_catalog_notification_after_setup_reply() {
    for (requested, expected) in [(None, "high"), (Some("auto"), "auto")] {
        let fixture = GeminiConfigFixture::with_requested_effort("high", "gemini-pro", requested);
        let catalog = |effort| {
            let mut config = gemini_reasoning_fixture("gemini-pro", Some(effort));
            config["configOptions"][1]["options"]
                .as_array_mut()
                .unwrap()
                .push(json!({"value":"auto","name":"Auto"}));
            config
        };
        std::thread::scope(|scope| {
            let (waiting, reader) = mpsc::channel();
            let writer = scope.spawn(|| {
                TEST_GEMINI_DISCOVERY_WAITING.with(|signal| *signal.borrow_mut() = Some(waiting));
                fixture
                    .prompt("gemini-pro", |request| {
                        match request["method"].as_str().unwrap() {
                            "session/new" => {
                                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None))
                            }
                            "session/set_config_option" => {
                                assert_eq!(request["params"]["configId"], "reasoning-tier");
                                assert_eq!(request["params"]["value"], expected);
                                fixture.reply(request, catalog(expected));
                            }
                            "session/prompt" => {
                                assert_eq!(
                                    fixture.session().gemini_reasoning.current.as_deref(),
                                    Some(expected)
                                );
                                fixture.reply(request, json!({"stopReason":"end_turn"}));
                            }
                            method => panic!("unexpected request: {method}"),
                        }
                    })
                    .unwrap();
            });
            phase_sync::receive(&reader, "discovery is waiting");
            assert!(!fixture.session().gemini_reasoning.catalog_observed);
            let mut config = catalog("low");
            config["sessionUpdate"] = json!("config_option_update");
            fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"agy-conversation","update":config
            }}));
            writer.join().unwrap();
        });
        let reasoning = fixture.session().gemini_reasoning;
        assert!(reasoning.catalog_observed);
        assert_eq!(reasoning.current.as_deref(), Some(expected));
    }
}

#[test]
fn gemini_reasoning_prompt_deadline_uses_provider_effort_and_keeps_intent() {
    for model in ["gemini-pro", "default"] {
        let fixture = GeminiConfigFixture::with_model("high", model);
        let catalog = |effort| {
            let mut config = gemini_reasoning_fixture("gemini-pro", effort);
            if model == "default" {
                config["configOptions"].as_array_mut().unwrap().remove(0);
            }
            config
        };
        let discovery = GeminiPromptDiscovery::begin(&fixture.runtime, std::time::Instant::now());
        let prepared = fixture
            .prepare_prompt_discovery(&discovery, |request| {
                assert_eq!(request["method"], "session/new");
                let initial = if model == "default" {
                    json!({"sessionId":"agy-conversation"})
                } else {
                    catalog(None)
                };
                fixture.reply(request, initial);
            })
            .unwrap();
        drop(discovery);
        let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
        let pending = start_gemini_prompt_request(
            &mut GeminiConfigWriter {
                frame: Vec::new(),
                on_request: |request: &Value| {
                    assert_eq!(request["method"], "session/prompt");
                    assert_eq!(request["params"]["sessionId"], "agy-conversation");
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                },
            },
            &fixture.pending,
            &fixture.state,
            &fixture.session_id,
            &fixture.runtime,
            &token,
            &prepared.external_id,
            prepared.gemini_config_generation.unwrap(),
            true,
            false,
            json!({"sessionId":"agy-conversation","prompt":[{"type":"text","text":"fallback"}]}),
        )
        .unwrap();
        assert!(pending.response_rx.try_recv().unwrap().is_ok());
        assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
        let reasoning = fixture.session().gemini_reasoning;
        assert!(!reasoning.catalog_observed);
        assert!(reasoning.current.is_none());
        assert_eq!(reasoning.inherited.as_deref(), Some("high"));
        let (waiting_tx, waiting_rx) = mpsc::channel();
        TEST_GEMINI_DISCOVERY_WAITING.with(|slot| slot.replace(Some(waiting_tx)));
        fixture
            .prompt(model, |request| {
                assert_eq!(request["method"], "session/prompt");
                fixture.reply(request, json!({"stopReason":"end_turn"}));
            })
            .unwrap();
        assert!(
            waiting_rx.try_recv().is_err(),
            "settled model-only conversation waited again"
        );
        let mut update = catalog(Some("low"));
        update["sessionUpdate"] = json!("config_option_update");
        fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":"agy-conversation","update":update
        }}));
        fixture
            .prompt(model, |request| match request["method"].as_str().unwrap() {
                "session/set_config_option" => {
                    assert_eq!(request["params"]["value"], "high");
                    fixture.reply(request, catalog(Some("high")));
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            })
            .unwrap();
        assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
        assert_eq!(
            fixture.session().gemini_reasoning.current.as_deref(),
            Some("high")
        );
    }
}

#[test]
fn gemini_reasoning_create_keeps_unsupported_requested_effort_until_model_supports_it() {
    let fixture = GeminiConfigFixture::with_requested_effort("low", "gemini-flash", Some("high"));
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.requested.as_deref(), Some("high"));
    assert_eq!(reasoning.inherited.as_deref(), Some("low"));
    assert!(!reasoning.catalog_observed);
    assert!(reasoning.current.is_none());
    let mut flash = gemini_reasoning_fixture("gemini-flash", Some("low"));
    flash["configOptions"][1]["options"] = json!([{"value":"low","name":"Low"}]);
    fixture
        .prompt("gemini-flash", |request| {
            match request["method"].as_str().unwrap() {
                "session/new" => fixture.reply(request, flash.clone()),
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            }
        })
        .unwrap();
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.requested.as_deref(), Some("high"));
    assert_eq!(reasoning.current.as_deref(), Some("low"));
    assert!(reasoning.catalog_observed);
    fixture
        .update_settings(json!({"model":"gemini-pro"}))
        .unwrap();
    let mut setters = Vec::new();
    fixture
        .prompt("gemini-pro", |request| {
            match request["method"].as_str().unwrap() {
                "session/set_config_option" => {
                    let id = request["params"]["configId"].as_str().unwrap();
                    let value = request["params"]["value"].as_str().unwrap();
                    setters.push((id.to_owned(), value.to_owned()));
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture(
                            "gemini-pro",
                            Some(if id == "model" { "low" } else { "high" }),
                        ),
                    );
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            }
        })
        .unwrap();
    assert_eq!(
        setters,
        [
            ("model".to_owned(), "gemini-pro".to_owned()),
            ("reasoning-tier".to_owned(), "high".to_owned()),
        ]
    );
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("high")
    );
}

#[test]
fn gemini_reasoning_applies_preference_and_explicit_effort_through_acp() {
    let fixture = GeminiConfigFixture::new("high");
    let mut requests = Vec::new();
    fixture.configure("gemini-pro", |request| {
        requests.push(request["method"].clone());
        match request["method"].as_str().unwrap() {
            "session/new" => fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low"))),
            "session/set_config_option" => {
                assert_eq!(
                    request["params"],
                    json!({"sessionId": "agy-conversation", "configId": "reasoning-tier", "value": "high"})
                );
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("high")));
            }
            method => panic!("unexpected request: {method}"),
        }
    });
    assert_eq!(
        requests,
        [json!("session/new"), json!("session/set_config_option")]
    );
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("high")
    );

    fixture
        .update_settings(json!({"geminiEffort": "low"}))
        .unwrap();
    fixture.configure("gemini-pro", |request| {
        assert_eq!(request["method"], "session/set_config_option");
        assert_eq!(
            request["params"],
            json!({"sessionId": "agy-conversation", "configId": "reasoning-tier", "value": "low"})
        );
        fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
    });
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.requested.as_deref(), Some("low"));
    assert_eq!(reasoning.current.as_deref(), Some("low"));

    for (model, effort) in [("gemini-flash", None), ("auto", Some("low"))] {
        fixture.update_settings(json!({"model": model})).unwrap();
        let mut setters = 0;
        fixture.configure(model, |request| {
            setters += 1;
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(
                request["params"],
                json!({"sessionId": "agy-conversation", "configId": "model", "value": model})
            );
            fixture.reply(request, gemini_reasoning_fixture(model, effort));
        });
        assert_eq!(setters, 1, "model change needs only one setter here");
        let session = fixture.session();
        assert_eq!(session.model, model);
        assert_eq!(session.gemini_reasoning.requested.as_deref(), Some("low"));
        assert_eq!(session.gemini_reasoning.current.as_deref(), effort);
        assert_eq!(
            session.gemini_reasoning.options.is_empty(),
            effort.is_none()
        );
    }
}

#[test]
fn gemini_reasoning_reconciles_replies_and_notifications_in_receive_order() {
    for newer_notification in [false, true] {
        let fixture = GeminiConfigFixture::new("high");
        let mut setters = 0;
        fixture.configure("gemini-pro", |request| {
            if request["method"] == "session/new" {
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                return;
            }
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(
                request["params"],
                json!({"sessionId": "agy-conversation", "configId": "reasoning-tier", "value": "high"})
            );
            setters += 1;
            fixture.notify_config("gemini-pro", Some("medium"));
            fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("high")));
            if newer_notification && setters == 1 {
                fixture.notify_config("gemini-pro", Some("low"));
            }
        });
        assert_eq!(setters, if newer_notification { 2 } else { 1 });
        assert_eq!(
            fixture.session().gemini_reasoning.current.as_deref(),
            Some("high")
        );
    }
}

#[test]
fn gemini_reasoning_clears_and_repopulates_observation_on_model_notifications() {
    let fixture = GeminiConfigFixture::new("auto");
    fixture.configure("gemini-pro", |request| {
        assert_eq!(request["method"], "session/new");
        fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
    });
    fixture
        .update_settings(json!({"geminiEffort": "low"}))
        .unwrap();

    fixture.notify_config("gemini-flash", Some("medium"));
    let mismatched = fixture.session();
    assert_eq!(mismatched.model, "gemini-pro");
    assert_eq!(
        mismatched.gemini_reasoning.requested.as_deref(),
        Some("low")
    );
    assert!(mismatched.gemini_reasoning.current.is_none());
    assert!(mismatched.gemini_reasoning.options.is_empty());
    assert!(
        fixture
            .update_settings(json!({"geminiEffort": "high"}))
            .is_err()
    );

    fixture.notify_config("gemini-pro", Some("medium"));
    let matching = fixture.session();
    assert_eq!(matching.model, "gemini-pro");
    assert_eq!(matching.gemini_reasoning.current.as_deref(), Some("medium"));
    assert!(
        matching
            .gemini_reasoning
            .options
            .iter()
            .any(|option| option.value == "high")
    );
    fixture
        .update_settings(json!({"geminiEffort": "high"}))
        .unwrap();
}

#[test]
fn gemini_reasoning_only_explicit_provider_default_resets_the_effort() {
    let fixture = GeminiConfigFixture::new("auto");
    let config = |effort| {
        let mut config = gemini_reasoning_fixture("gemini-pro", Some(effort));
        config["configOptions"][1]["options"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "Auto", "value": "auto"}));
        config
    };
    fixture.configure("gemini-pro", |request| {
        assert_eq!(request["method"], "session/new");
        fixture.reply(request, config("high"));
    });
    let reasoning = fixture.session().gemini_reasoning;
    assert!(reasoning.inherited.is_none());
    assert_eq!(reasoning.current.as_deref(), Some("high"));

    fixture
        .update_settings(json!({"geminiEffort": "auto"}))
        .unwrap();
    let mut setters = 0;
    fixture.configure("gemini-pro", |request| {
        setters += 1;
        assert_eq!(request["method"], "session/set_config_option");
        assert_eq!(request["params"]["value"], "auto");
        fixture.reply(request, config("auto"));
    });
    assert_eq!(setters, 1);
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("auto")
    );
}

#[test]
fn gemini_reasoning_keeps_scoped_bootstrap_config_in_reader_order() {
    for setup in ["session/new", "session/load", "session/resume"] {
        let fixture = GeminiConfigFixture::new("high");
        let mut command = fixture.command("gemini-pro");
        if setup != "session/new" {
            command.resume_session_id = Some("agy-conversation".to_owned());
            let capabilities = if setup == "session/load" {
                json!({"agentCapabilities":{"loadSession":true}})
            } else {
                json!({"agentCapabilities":{"sessionCapabilities":{"resume":{}}}})
            };
            update_acp_runtime_capabilities(&fixture.runtime, &capabilities);
        }

        let mut setters = 0;
        let session = fixture.configure_command(command, |request| {
            let method = request["method"].as_str().unwrap();
            if method == setup {
                if setup == "session/load" {
                    fixture.notify_config("gemini-pro", Some("low"));
                    fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"agy-conversation","update":{
                            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old transcript"}
                        }
                    }}));
                    fixture.reply(request, json!({}));
                } else {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
                    fixture.notify_config("gemini-pro", Some("low"));
                }
                fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"another-conversation","update":{
                        "sessionUpdate":"config_option_update",
                        "configOptions":gemini_reasoning_fixture("gemini-flash", None)["configOptions"]
                    }
                }}));
                return;
            }
            setters += 1;
            assert_eq!(method, "session/set_config_option");
            assert_eq!(request["params"]["configId"], "reasoning-tier");
            assert_eq!(request["params"]["value"], "high");
            fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("high")));
        }).unwrap();
        assert_eq!(session, "agy-conversation");
        assert_eq!(setters, 1, "{setup} retained the scoped effort catalog");
        let session = fixture.session();
        assert_eq!(session.gemini_reasoning.current.as_deref(), Some("high"));
        assert!(
            session.messages.is_empty(),
            "load does not replay the transcript"
        );
    }
}

#[test]
fn gemini_reasoning_newer_catalog_supersedes_an_effort_refusal() {
    let fixture = GeminiConfigFixture::with_requested_effort("medium", "gemini-pro", Some("high"));
    let mut methods = Vec::new();
    fixture.prompt("gemini-pro", |request| {
        let method = request["method"].as_str().unwrap();
        methods.push(method.to_owned());
        match method {
            "session/new" => fixture.reply(
                request,
                gemini_reasoning_fixture("gemini-pro", Some("low")),
            ),
            "session/set_config_option" => {
                assert_eq!(request["params"]["value"], "high");
                fixture.read(json!({
                    "jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602, "message":"Unsupported value",
                        "data":{"reason":"unsupported_value","configId":"reasoning-tier","value":"high"}
                    }
                }));
                fixture.notify_config("gemini-pro", Some("high"));
            }
            "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
            _ => panic!("unexpected request: {request}"),
        }
    }).unwrap();
    assert_eq!(
        methods,
        ["session/new", "session/set_config_option", "session/prompt"]
    );
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.current.as_deref(), Some("high"));
    assert!(
        reasoning
            .options
            .iter()
            .any(|option| option.value == "high")
    );
}

#[test]
fn gemini_review_duplicate_current_value_after_refusal_uses_inherited_effort() {
    let fixture = GeminiConfigFixture::with_requested_effort("medium", "gemini-pro", Some("high"));
    let mut attempts = Vec::new();
    fixture.prompt("gemini-pro", |request| match request["method"].as_str().unwrap() {
        "session/new" => fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low"))),
        "session/set_config_option" => {
            let value = request["params"]["value"].as_str().unwrap();
            attempts.push(value.to_owned());
            match attempts.len() {
                1 => {
                    assert_eq!(value, "high");
                    fixture.notify_config("gemini-pro", Some("high"));
                    fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602,"message":"Unsupported value",
                        "data":{"reason":"unsupported_value","configId":"reasoning-tier","value":"high"}
                    }}));
                    fixture.notify_config("gemini-pro", Some("high"));
                }
                2 => {
                    assert_eq!(value, "medium");
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some(value)));
                }
                _ => panic!("retried rejected effort: {attempts:?}"),
            }
        }
        "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
        method => panic!("unexpected request: {method}"),
    }).unwrap();
    assert_eq!(attempts, ["high", "medium"]);
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.current.as_deref(), Some("medium"));
    assert!(
        reasoning
            .options
            .iter()
            .all(|option| option.value != "high")
    );
}

fn gemini_fixture_with_bound_conversation() -> GeminiConfigFixture {
    let fixture = GeminiConfigFixture::new("auto");
    fixture
        .prompt("gemini-pro", |request| {
            match request["method"].as_str().unwrap() {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None))
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            }
        })
        .unwrap();
    fixture
        .update_settings(json!({"model":"gemini-flash"}))
        .unwrap();
    fixture
}

fn answer_first_gemini_prompt(fixture: &GeminiConfigFixture) -> impl FnMut(&Value) + '_ {
    |request| match request["method"].as_str().unwrap() {
        "session/new" => fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None)),
        "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
        method => panic!("unexpected request: {method}"),
    }
}

// The reply thread of a prompt clears the in-flight flag, which a graceful
// stop waits on, before it records the delivery and ends the turn. Those are
// changes of state. So a clear flag does not mean that thread is done, and
// the fixture calls a prompt over on the thread's word alone. Asked where
// the flag and the thread differ, with the thread parked after it cleared
// the flag and before it ended the turn, the fixture has no such word, and
// has it once the thread is released and the state has changed. The ways a
// test runs a whole prompt return that word by their types, so they need no
// run of their own here.
#[test]
fn gemini_fixture_prompt_is_not_over_until_its_reply_thread_finishes() {
    let fixture = GeminiConfigFixture::new("auto");
    let lifecycle = &fixture.handle.turn_lifecycle;
    let hold = crate::acp::hold_acp_prompt_reply_before_turn_end(lifecycle);
    let prompt = fixture
        .start_prompt("gemini-pro", answer_first_gemini_prompt(&fixture))
        .unwrap();

    phase_sync::receive(hold.parked(), "the reply thread parked after the flag");
    assert!(
        !*lifecycle.0.lock().unwrap(),
        "the in-flight flag is clear when the thread parks"
    );
    let parked_at = fixture.state.inner.lock().unwrap().revision;
    let early: Result<crate::acp::TestAcpPromptReplyFinished, _> = prompt.try_finish();
    let Err(prompt) = early else {
        panic!("the fixture called the prompt over while its reply thread was parked")
    };

    // Refuses a thread that gave up waiting, so the readings above stand.
    hold.release();
    let _finished: crate::acp::TestAcpPromptReplyFinished = prompt.finish();
    // The thread gave its word after ending the turn, so this is not a race.
    assert!(
        fixture.state.inner.lock().unwrap().revision > parked_at,
        "the reply thread gave its word before it ended the turn"
    );
}

// A prompt that fails before its reply thread starts leaves no signal
// registered: the next prompt on the same lifecycle is neither parked nor
// answered for it.
#[test]
fn gemini_prompt_that_fails_early_leaves_no_reply_signal_behind() {
    let fixture = GeminiConfigFixture::new("auto");
    let lifecycle = &fixture.handle.turn_lifecycle;
    let hold = crate::acp::hold_acp_prompt_reply_before_turn_end(lifecycle);
    let reply_done = crate::acp::register_acp_prompt_reply_done(lifecycle);
    let failed = handle_acp_prompt_command(
        &mut GeminiConfigWriter {
            frame: Vec::new(),
            on_request: |request: &Value| {
                assert_eq!(request["method"], "session/new");
                fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                    "code":-32000,"message":"the agent refused the session"
                }}));
            },
        },
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        lifecycle,
        &RuntimeToken::Acp(fixture.handle.runtime_id.clone()),
        None,
        AcpAgent::Gemini,
        fixture.command("gemini-pro"),
    );
    assert!(
        failed.is_err(),
        "the prompt should fail before it is written"
    );
    // The failed prompt took both signals with it and dropped them.
    assert!(matches!(
        reply_done.finished().try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    assert!(matches!(
        hold.parked().try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn gemini_bound_model_switch_preserves_stream_revision_order() {
    let fixture = gemini_fixture_with_bound_conversation();
    let id = &fixture.session_id;
    fixture
        .state
        .push_message(
            id,
            Message::Text {
                id: "assistant".into(),
                author: Author::Assistant,
                text: String::new(),
                timestamp: stamp_now(),
                attachments: Vec::new(),
                expanded_text: None,
                source: None,
            },
        )
        .unwrap();
    let mut stream = fixture.state.subscribe_stream_events();
    let mut revision = fixture.state.inner.lock().unwrap().revision;
    fixture
        .refresh("gemini-flash", |request| {
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(request["params"]["value"], "gemini-flash");
            fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
        })
        .unwrap();
    fixture
        .state
        .append_text_delta(id, "assistant", "next")
        .unwrap();
    let last = fixture.state.inner.lock().unwrap().revision;
    assert!(last > revision);
    while revision < last {
        let event = stream.try_recv().unwrap();
        let payload = match event {
            SseStreamEvent::State(body)
            | SseStreamEvent::StateDiff(body)
            | SseStreamEvent::Delta(body) => body,
            _ => panic!("unexpected stream event during Gemini model switch"),
        };
        let next = serde_json::from_str::<Value>(&payload).unwrap()["revision"]
            .as_u64()
            .unwrap();
        assert_eq!(next, revision + 1);
        revision = next;
    }
}

fn assert_contiguous_gemini_revisions(
    stream: &mut broadcast::Receiver<SseStreamEvent>,
    initial: u64,
    final_revision: u64,
) {
    for expected in initial + 1..=final_revision {
        let body = match stream.try_recv().expect("missing Gemini revision") {
            SseStreamEvent::State(body)
            | SseStreamEvent::StateDiff(body)
            | SseStreamEvent::Delta(body) => body,
            _ => panic!("unexpected event during Gemini turn failure"),
        };
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["revision"],
            expected
        );
    }
}

#[test]
fn gemini_failed_first_catalog_save_preserves_stream_order_and_rejects_prompt() {
    let fixture = GeminiConfigFixture::new("auto");
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
    let db = open_sqlite_state_connection(&fixture.state.persistence_path).unwrap();
    let initial = fixture.state.full_snapshot().revision;
    let mut stream = fixture.state.subscribe_stream_events();
    let mut methods = Vec::new();
    let error = fixture
        .prompt("gemini-pro", |request| {
            methods.push(request["method"].as_str().unwrap().to_owned());
            assert_eq!(request["method"], "session/new");
            db.execute_batch(
                "CREATE TRIGGER reject_catalog_save BEFORE INSERT ON sessions
             BEGIN SELECT RAISE(ABORT, 'fixture catalog persistence failure'); END;",
            )
            .unwrap();
            fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
        })
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("fixture catalog persistence failure"),
        "{error:#}"
    );
    assert_eq!(methods, ["session/new"]);
    assert!(fixture.session().gemini_reasoning.catalog_observed);
    assert_eq!(fixture.durable_id(), None);
    let mut terminal_snapshots = fixture.state.subscribe_events();
    let exit_error = fixture
        .state
        .handle_runtime_exit_if_matches(&fixture.session_id, &token, Some(&format!("{error:#}")))
        .unwrap_err();
    assert!(format!("{exit_error:#}").contains("fixture catalog persistence failure"));
    let last = fixture.state.full_snapshot().revision;
    assert!(last >= initial + 2);
    assert_contiguous_gemini_revisions(&mut stream, initial, last);
    let terminal: StateResponse =
        serde_json::from_str(&terminal_snapshots.try_recv().unwrap()).unwrap();
    assert_eq!(terminal.revision, last);
    let row = terminal
        .sessions
        .iter()
        .find(|row| row.id == fixture.session_id)
        .unwrap();
    assert_eq!(row.status, SessionStatus::Error);
    assert!(!row.gemini_reasoning.catalog_observed);
    assert_eq!(row.preview, make_preview(&format!("{error:#}")));
}

#[test]
fn gemini_failed_first_binding_publishes_every_revision_through_turn_failure() {
    for reject_own_row in [false, true] {
        let fixture = GeminiConfigFixture::new("auto");
        let discovery = GeminiPromptDiscovery::begin(&fixture.runtime, std::time::Instant::now());
        let prepared = fixture
            .prepare_prompt_discovery(&discovery, |request| {
                assert_eq!(request["method"], "session/new");
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
            })
            .unwrap();
        drop(discovery);
        let mut admission = fixture.state.clone();
        let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
        let id = &fixture.session_id;
        {
            let mut inner = admission.inner.lock().unwrap();
            let index = inner.find_session_index(id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
            if reject_own_row {
                // An incomplete remote identity rejects only this session's row.
                inner.sessions[index].remote_id = Some("remote-without-session".to_owned());
            }
        }
        if !reject_own_row {
            // A directory cannot be opened as the SQLite database.
            admission.persistence_path =
                Arc::new(admission.persistence_path.parent().unwrap().to_owned());
        }

        let mut stream = admission.subscribe_stream_events();
        let initial = admission.full_snapshot().revision;
        let mut wire = Vec::new();
        let error = start_gemini_prompt_request(
            &mut wire,
            &fixture.pending,
            &admission,
            id,
            &fixture.runtime,
            &token,
            &prepared.external_id,
            prepared.gemini_config_generation.unwrap(),
            true,
            true,
            json!({"sessionId": prepared.external_id, "prompt":[]}),
        )
        .err()
        .expect("failed persistence must defer the first prompt");
        assert!(error.is::<GeminiPromptDeferred>(), "{error:#}");
        if reject_own_row {
            assert!(format!("{error:#}").contains("was not saved"), "{error:#}");
            let mut inner = admission.inner.lock().unwrap();
            let index = inner.find_session_index(id).unwrap();
            inner.sessions[index].remote_id = None;
        }
        assert!(wire.is_empty());
        assert_eq!(
            fixture.durable_id().as_deref(),
            Some(prepared.external_id.as_str())
        );
        fixture
            .state
            .fail_turn_if_runtime_matches(id, &token, &error.to_string())
            .unwrap();
        let final_revision = fixture.state.full_snapshot().revision;
        assert!(final_revision >= initial + 2);
        assert_contiguous_gemini_revisions(&mut stream, initial, final_revision);
        assert_eq!(fixture.session().status, SessionStatus::Error);
    }
}

#[test]
fn gemini_review_ambiguous_prompt_model_setter_preserves_override_in_sqlite() {
    for protocol_error in [false, true] {
        let fixture = gemini_fixture_with_bound_conversation();
        let connection =
            open_sqlite_state_read_connection(&fixture.state.persistence_path).unwrap();
        let target = PersistFenceTarget::GeminiConversation {
            session_id: fixture.session_id.clone(),
            expected: GeminiConversationState {
                external_id: "agy-conversation".into(),
                model_override_applied: true,
                confirmed_reset: None,
                guidance_owed: false,
            },
        };
        let mut setter_seen = false;
        fixture
            .prompt("gemini-flash", |request| {
                assert_eq!(request["method"], "session/set_config_option");
                assert_eq!(request["params"]["value"], "gemini-flash");
                assert!(target.is_already_durable(&connection).unwrap());
                setter_seen = true;
                fixture.notify_config("gemini-flash", None);
                if protocol_error {
                    fixture.read(json!({"jsonrpc":"2.0", "id":request["id"],
                    "error":{"code":-32603, "message":"Internal error"}}));
                    return;
                }
                let responder = fixture
                    .pending
                    .lock()
                    .unwrap()
                    .remove(request["id"].as_str().unwrap())
                    .unwrap();
                responder
                    .sender
                    .send(Err(AcpResponseError::Transport("lost setter reply".into())))
                    .unwrap();
            })
            .unwrap_err();
        assert!(setter_seen);
        assert!(target.is_already_durable(&connection).unwrap());
    }
}

fn next_gemini_row_fence(rx: &mpsc::Receiver<PersistRequest>) -> Box<PersistFence> {
    loop {
        match rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
            PersistRequest::Fence(fence) => return fence,
            PersistRequest::Delta => {}
            PersistRequest::Shutdown => panic!("worker stopped before conversation save"),
        }
    }
}

fn write_gemini_fixture_delta(fixture: &GeminiConfigFixture, fence: Option<Box<PersistFence>>) {
    let path = &fixture.state.persistence_path;
    let connection = open_sqlite_state_connection(path).unwrap();
    let mut cache = SqlitePersistConnectionCache::from_validated_connection(Some((
        path.to_path_buf(),
        connection,
    )));
    let mut batch = PersistFenceBatch::default();
    if let Some(fence) = fence {
        batch.accept(PersistRequest::Fence(fence));
    }
    let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
    persist_delta_with_fences(&mut cache, path, &delta, &mut batch).unwrap();
}

#[test]
fn gemini_stop_claim_during_model_reservation_prevents_setter_and_rolls_back() {
    let mut fixture = legacy_gemini_conversation();
    fixture
        .update_settings(json!({"model": "gemini-flash"}))
        .unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
    }
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    std::thread::scope(|scope| {
        let prompt = scope.spawn(|| {
            fixture.prompt("gemini-flash", |request| {
                assert_eq!(
                    request["method"], "session/load",
                    "unexpected frame: {request}"
                );
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
            })
        });
        let fence = next_gemini_row_fence(&rx);
        assert!(matches!(
            &fence.target,
            PersistFenceTarget::GeminiConversation { session_id, expected }
                if session_id == &fixture.session_id && expected.model_override_applied
        ));
        let (_, claim) = fixture
            .state
            .begin_requested_stop_session(&fixture.session_id, &StopSessionOptions::default())
            .unwrap();
        assert!(claim.is_some());
        assert!(fixture.state.session_matches_runtime_token(
            &fixture.session_id,
            &RuntimeToken::Acp(fixture.handle.runtime_id.clone())
        ));
        write_gemini_fixture_delta(&fixture, Some(fence));
        let error = prompt.join().unwrap().unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<GeminiPromptDeferred>(),
                Some(GeminiPromptDeferred::ConfigChanged)
            ),
            "{error:#}"
        );
    });
    write_gemini_fixture_delta(&fixture, None);
    let saved = load_state(&fixture.state.persistence_path)
        .unwrap()
        .unwrap();
    let record = &saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()];
    assert!(
        !record
            .gemini_conversation_for("agy-conversation")
            .unwrap()
            .model_override_applied
    );
}

#[test]
fn gemini_model_refresh_reports_write_failure_even_if_the_model_changed() {
    let mut fixture = gemini_fixture_with_bound_conversation();
    let (input_tx, input_rx) = mpsc::channel();
    fixture.handle.input_tx = input_tx;
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Acp(fixture.handle.clone());
    }
    let (persist_tx, persist_rx) = mpsc::channel();
    fixture.state.persist_tx = persist_tx;
    std::thread::scope(|scope| {
        let api = scope.spawn(|| {
            fixture
                .state
                .refresh_session_model_options(&fixture.session_id)
        });
        let AcpRuntimeCommand::RefreshSessionConfig {
            command,
            response_tx,
        } = input_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap()
        else {
            panic!("expected model refresh");
        };
        let worker = scope.spawn(|| {
            handle_acp_session_config_refresh_for_runtime(
                &mut GeminiConfigWriter {
                    frame: Vec::new(),
                    on_request: |frame: &Value| panic!("unexpected setter: {frame}"),
                },
                &fixture.pending,
                &fixture.state,
                &fixture.session_id,
                &fixture.runtime,
                &RuntimeToken::Acp(fixture.handle.runtime_id.clone()),
                None,
                AcpAgent::Gemini,
                command,
                response_tx.tx,
            )
        });
        let fence = next_gemini_row_fence(&persist_rx);
        fixture.update_settings(json!({"model":"default"})).unwrap();
        fence.finish(Err(PersistFenceError::WriteFailed(
            "fixture SQLite write failure".into(),
        )));
        worker.join().unwrap().unwrap();
        let error = api
            .join()
            .unwrap()
            .err()
            .expect("refresh must report the save failure");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            error.message.contains("fixture SQLite write failure"),
            "{}",
            error.message
        );
    });
}

#[test]
fn gemini_review_unsent_model_change_corrects_even_a_delayed_row_write() {
    for (superseded, rotate_runtime) in [(false, false), (true, false), (true, true)] {
        let mut fixture = gemini_fixture_with_bound_conversation();
        let (persist_tx, persist_rx) = mpsc::channel();
        fixture.state.persist_tx = persist_tx;
        std::thread::scope(|scope| {
            let refresh = scope
                .spawn(|| fixture.refresh("gemini-flash", |frame| panic!("stale frame: {frame}")));
            let fence = next_gemini_row_fence(&persist_rx);
            let target = fence.target.clone();
            let old = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
            let path = &fixture.state.persistence_path;
            let db = open_sqlite_state_connection(path).unwrap();
            let mut cache = SqlitePersistConnectionCache::from_validated_connection(Some((
                path.to_path_buf(),
                db,
            )));
            let mut batch = PersistFenceBatch::default();
            if superseded {
                fixture.update_settings(json!({"model":"default"})).unwrap();
                if rotate_runtime {
                    let (replacement, _rx) =
                        test_acp_runtime_handle(AcpAgent::Gemini, "agy-replacement");
                    let mut inner = fixture.state.inner.lock().unwrap();
                    let index = inner.find_session_index(&fixture.session_id).unwrap();
                    inner.sessions[index].runtime = SessionRuntime::Acp(replacement);
                }
                batch.accept(PersistRequest::Fence(fence));
                persist_delta_with_fences(&mut cache, path, &old, &mut batch).unwrap();
            } else {
                drop(fence);
            }
            refresh.join().unwrap().unwrap_err();
            if !superseded {
                persist_delta_with_fences(&mut cache, path, &old, &mut batch).unwrap();
            }
            let reader = open_sqlite_state_read_connection(path).unwrap();
            assert!(target.is_already_durable(&reader).unwrap());
            let correction = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
            persist_delta_with_fences(&mut cache, path, &correction, &mut batch).unwrap();
            let corrected = PersistFenceTarget::GeminiConversation {
                session_id: fixture.session_id.clone(),
                expected: GeminiConversationState {
                    external_id: "agy-conversation".into(),
                    model_override_applied: false,
                    confirmed_reset: None,
                    guidance_owed: false,
                },
            };
            assert!(corrected.is_already_durable(&reader).unwrap());
        });
    }
}

// Hold the owning-row acknowledgement after the provider has answered a reset.
fn refresh_during_reset_save(
    intervene: impl FnOnce(&GeminiConfigFixture),
    after_clear_queued: impl FnOnce(&GeminiConfigFixture),
) -> (GeminiConfigFixture, Result<()>) {
    let mut fixture = gemini_fixture_with_bound_conversation();
    fixture
        .refresh("gemini-flash", |request| {
            assert_eq!(request["params"]["value"], "gemini-flash");
            fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
        })
        .unwrap();
    fixture.update_settings(json!({"model":"default"})).unwrap();
    // Model an in-flight unpersisted override write so the reset save genuinely
    // requires a persistence fence before clearing `model_override_applied`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].mark_gemini_conversation_dirty();
    }
    let (tx, rx) = mpsc::channel();
    let original = std::mem::replace(&mut fixture.state.persist_tx, tx);
    let result = std::thread::scope(|scope| {
        let refresh = scope.spawn(|| {
            fixture.refresh("default", |request| {
                assert_eq!(request["method"], "session/set_config_option");
                assert_eq!(request["params"]["value"], "auto");
                fixture.reply(
                    request,
                    gemini_reasoning_fixture("gemini-pro", Some("high")),
                );
            })
        });
        let fence = next_gemini_row_fence(&rx);
        intervene(&fixture);
        let path = &fixture.state.persistence_path;
        let db = open_sqlite_state_connection(path).unwrap();
        let mut cache =
            SqlitePersistConnectionCache::from_validated_connection(Some((path.to_path_buf(), db)));
        let mut batch = PersistFenceBatch::default();
        batch.accept(PersistRequest::Fence(fence));
        let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
        persist_delta_with_fences(&mut cache, path, &delta, &mut batch).unwrap();
        let result = refresh.join().unwrap();
        if result.is_ok() {
            // Capture the queued clear before the reader receives a conflicting
            // notification. The old snapshot may still be written to SQLite.
            let queued_clear = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
            after_clear_queued(&fixture);
            persist_delta_with_fences(&mut cache, path, &queued_clear, &mut batch).unwrap();
            let correction = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
            persist_delta_with_fences(&mut cache, path, &correction, &mut batch).unwrap();
        }
        result
    });
    fixture.state.persist_tx = original;
    (fixture, result)
}

#[test]
fn gemini_revoked_reset_keeps_saved_override_on_next_load() {
    let (mut fixture, result) = refresh_during_reset_save(
        |fixture| {
            fixture.notify_config("gemini-flash", Some("low"));
        },
        |_| panic!("revoked reset cleared"),
    );
    let error = result.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<GeminiPromptDeferred>(),
        Some(GeminiPromptDeferred::ModelResetUnsettled)
    ));
    fixture.restore_conversation(json!({"agentCapabilities":{"loadSession":true}}));
    let mut loaded = false;
    let error = fixture
        .prompt("default", |request| {
            assert_eq!(request["method"], "session/load");
            loaded = true;
            let mut config = gemini_reasoning_fixture("gemini-flash", Some("low"));
            config["configOptions"][0]["options"]
                .as_array_mut()
                .unwrap()
                .pop();
            fixture.reply(request, config);
        })
        .unwrap_err();
    assert!(loaded);
    assert!(matches!(
        error.downcast_ref::<GeminiPromptDeferred>(),
        Some(GeminiPromptDeferred::ModelResetUnsettled)
    ));
    assert!(!fixture.session().gemini_reasoning.catalog_observed);
}

#[test]
fn gemini_superseded_refresh_defers_at_publication() {
    let (fixture, result) = refresh_during_reset_save(
        |fixture| {
            fixture
                .update_settings(json!({"model":"gemini-flash"}))
                .unwrap();
        },
        |_| panic!("superseded refresh published"),
    );
    let error = result.unwrap_err();
    assert!(error.is::<GeminiConfigRefreshDeferred>(), "{error:#}");
    assert_eq!(fixture.session().model, "gemini-flash");
    assert!(!fixture.session().gemini_reasoning.catalog_observed);
}

#[test]
fn gemini_resume_cannot_reuse_revoked_reset_even_if_the_model_returns() {
    for (observed, resumed) in [
        ("gemini-flash", "gemini-flash"),
        ("gemini-flash", "gemini-pro"),
        ("gemini-pro", "gemini-pro"),
    ] {
        let (mut fixture, result) = refresh_during_reset_save(
            |_| {},
            |fixture| {
                fixture.notify_config(observed, Some("low"));
            },
        );
        result.unwrap();
        let saved = load_state(&fixture.state.persistence_path)
            .unwrap()
            .unwrap();
        let row = &saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()];
        let conversation = row.gemini_conversation_for("agy-conversation").unwrap();
        let revoked = observed == "gemini-flash";
        assert_eq!(conversation.model_override_applied, revoked);
        assert_eq!(conversation.confirmed_reset.is_none(), revoked);
        assert_reset_after_resume(&mut fixture, resumed, !revoked);
    }
}

#[test]
fn gemini_prompt_preparation_preserves_a_newer_durable_revocation() {
    let (fixture, saved) = refresh_during_reset_save(|_| {}, |_| {});
    saved.unwrap();
    let fixture = Arc::new(fixture);
    let observer = Arc::clone(&fixture);
    TEST_GEMINI_PROMPT_PREPARING.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            observer.notify_config("gemini-flash", Some("low"));
        }));
    });
    let error = fixture
        .prompt("default", |frame| panic!("unexpected ACP frame {frame}"))
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<GeminiPromptDeferred>(),
        Some(GeminiPromptDeferred::ConfigChanged)
    ));
    let mut fixture = Arc::try_unwrap(fixture).ok().unwrap();
    let saved = load_state(&fixture.state.persistence_path)
        .unwrap()
        .unwrap();
    let row = &saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()];
    let saved = row.gemini_conversation_for("agy-conversation").unwrap();
    assert!(saved.model_override_applied);
    assert!(saved.confirmed_reset.is_none());
    assert_reset_after_resume(&mut fixture, "gemini-pro", false);
}

#[test]
fn gemini_failed_revocation_keeps_the_connection_and_defers_the_prompt() {
    for during_continuation in [false, true] {
        let (mut fixture, saved) = refresh_during_reset_save(|_| {}, |_| {});
        saved.unwrap();
        if during_continuation {
            fixture.restore_conversation(json!({"agentCapabilities":{"loadSession":true}}));
        }
        let db = open_sqlite_state_connection(&fixture.state.persistence_path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_revocation BEFORE INSERT ON sessions
            BEGIN SELECT RAISE(ABORT, 'fixture revocation save failure'); END;",
        )
        .unwrap();
        let mut wire = Vec::new();
        let outstanding = start_acp_json_rpc_request(
            &mut wire,
            &fixture.pending,
            "ping",
            json!({}),
            AcpAgent::Gemini,
        )
        .unwrap();
        if during_continuation {
            let error = fixture
                .prompt("default", |request| {
                    assert_eq!(request["method"], "session/load");
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-flash", Some("low")),
                    );
                })
                .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<GeminiPromptDeferred>(),
                    Some(GeminiPromptDeferred::ConversationNotDurable)
                ),
                "{error:#}"
            );
            assert!(format!("{error:#}").contains("fixture revocation save failure"));
            assert!(!acp_error_is_transport_failure(&error));
        } else {
            fixture.notify_config("gemini-flash", Some("low"));
            let cache = fixture.runtime.lock().unwrap();
            assert!(cache.gemini_model_override_applied);
            assert!(matches!(
                cache.gemini_default_reset,
                GeminiDefaultReset::Unconfirmed { .. }
            ));
            assert_eq!(
                cache
                    .gemini_config
                    .as_ref()
                    .and_then(|catalog| current_acp_config_option_value(catalog, "model"))
                    .as_deref(),
                Some("gemini-flash")
            );
        }
        let row = fixture
            .state
            .gemini_conversation(&fixture.session_id, "agy-conversation")
            .unwrap();
        assert!(row.model_override_applied);
        assert!(row.confirmed_reset.is_none());
        fixture.reply(
            &serde_json::from_slice(&wire).unwrap(),
            json!({"alive":true}),
        );
        let pong = wait_for_acp_json_rpc_response(
            &fixture.pending,
            outstanding,
            "ping",
            Some(Duration::ZERO),
            AcpAgent::Gemini,
        )
        .unwrap();
        assert_eq!(pong, json!({"alive":true}));
        db.execute_batch("DROP TRIGGER reject_revocation").unwrap();
        // A fresh catalog for the old model without a reset cannot admit a
        // prompt, even after storage recovers and the runtime answers requests.
        let mut config = gemini_reasoning_fixture("gemini-pro", Some("low"));
        config["configOptions"][0]["options"]
            .as_array_mut()
            .unwrap()
            .pop();
        if !during_continuation {
            config["sessionUpdate"] = json!("config_option_update");
            fixture.read(json!({"method":"session/update","params":{
                "sessionId":"agy-conversation","update":config}}));
        }
        let error = fixture
            .prompt("default", |request| {
                assert!(during_continuation);
                assert_eq!(request["method"], "session/load");
                fixture.reply(request, config.clone());
            })
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<GeminiPromptDeferred>(),
                Some(GeminiPromptDeferred::ModelResetUnsettled)
            ),
            "{error:#}"
        );
    }
}

#[test]
fn gemini_continuation_keeps_contradictory_models_only_on_success() {
    for (method, capabilities) in [
        ("session/load", json!({"loadSession":true})),
        (
            "session/resume",
            json!({"sessionCapabilities":{"resume":{}}}),
        ),
    ] {
        for accepted in [false, true] {
            let (mut fixture, saved) = refresh_during_reset_save(|_| {}, |_| {});
            saved.unwrap();
            fixture.restore_conversation(json!({"agentCapabilities":capabilities}));
            let error = fixture.prompt("default", |request| {
                assert_eq!(request["method"], method);
                for model in ["gemini-flash", "gemini-pro"] {
                    let mut config = gemini_reasoning_fixture(model, Some("low"));
                    config["configOptions"][0]["options"].as_array_mut().unwrap().pop();
                    config["sessionUpdate"] = json!("config_option_update");
                    fixture.read(json!({"method":"session/update", "params":{
                        "sessionId":"agy-conversation", "update":config
                    }}));
                }
                if accepted {
                    fixture.reply(request, json!({}));
                } else {
                    fixture.read(json!({"id":request["id"], "error":{"code":-32602,"message":"refused"}}));
                }
            }).unwrap_err();
            if accepted {
                assert!(matches!(
                    error.downcast_ref::<GeminiPromptDeferred>(),
                    Some(GeminiPromptDeferred::ModelResetUnsettled)
                ));
            }
            assert_reset_after_resume(&mut fixture, "gemini-pro", !accepted);
        }
    }
}

#[test]
fn gemini_prompt_restores_model_from_scoped_catalog_after_continuation_ack() {
    for (method, capabilities, reply) in [
        ("session/load", json!({"loadSession":true}), json!({})),
        (
            "session/resume",
            json!({"sessionCapabilities":{"resume":{}}}),
            json!({"configOptions":[]}),
        ),
    ] {
        let (mut fixture, saved) = refresh_during_reset_save(|_| {}, |_| {});
        saved.unwrap();
        fixture.restore_conversation(json!({"agentCapabilities":capabilities}));
        std::thread::scope(|scope| {
            let (waiting, reader) = mpsc::channel();
            let writer = scope.spawn(|| {
                TEST_GEMINI_DISCOVERY_WAITING.with(|slot| *slot.borrow_mut() = Some(waiting));
                let mut frames = Vec::new();
                fixture
                    .prompt("default", |request| {
                        let frame = request["method"].as_str().unwrap();
                        frames.push(frame.to_owned());
                        if frame == method {
                            fixture.reply(request, reply.clone());
                        } else {
                            assert_eq!(frame, "session/prompt");
                            fixture.reply(request, json!({"stopReason":"end_turn"}));
                        }
                    })
                    .unwrap();
                assert_eq!(frames, [method, "session/prompt"]);
            });
            phase_sync::receive(&reader, "prompt waiting after ACK");
            fixture.notify_config("gemini-pro", Some("low"));
            writer.join().unwrap();
        });
    }
}

#[test]
fn gemini_expired_refresh_leaves_bound_reset_proof_for_a_later_command() {
    let fixture = gemini_fixture_with_bound_conversation();
    fixture
        .refresh("gemini-flash", |request| {
            assert_eq!(request["params"]["value"], "gemini-flash");
            fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
        })
        .unwrap();
    fixture.update_settings(json!({"model":"default"})).unwrap();
    let started = std::time::Instant::now();
    let deadline = started + GEMINI_MODEL_REFRESH_TIMEOUT;
    let now = Arc::new(Mutex::new(started));
    let sampled = now.clone();
    let budget = GeminiRefreshBudget::with_clock(deadline, move || *sampled.lock().unwrap());
    let error = fixture
        .refresh_with_budget("default", Some(&budget), |request| {
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(request["params"]["value"], "auto");
            let now = now.clone();
            TEST_GEMINI_BEFORE_RESET_SAVE.with(|slot| {
                slot.replace(Some(Box::new(move || *now.lock().unwrap() = deadline)));
            });
            let mut config = gemini_reasoning_fixture("gemini-pro", Some("high"));
            config["configOptions"][0]["options"]
                .as_array_mut()
                .unwrap()
                .pop();
            fixture.reply(request, config);
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("reached its deadline"));
    assert!(!budget.publication_admitted());
    assert!(!fixture.session().gemini_reasoning.catalog_observed);
    let saved_conversation = || {
        let saved = load_state(&fixture.state.persistence_path)
            .unwrap()
            .unwrap();
        saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()]
            .gemini_conversation_for("agy-conversation")
            .unwrap()
            .clone()
    };
    let expired = saved_conversation();
    assert!(expired.model_override_applied);
    assert!(expired.confirmed_reset.is_none());
    fixture
        .refresh("default", |request| {
            panic!("the retained ACK should settle: {request}")
        })
        .unwrap();
    let confirmed = saved_conversation();
    assert!(!confirmed.model_override_applied);
    assert_eq!(
        confirmed.confirmed_reset.unwrap().resolved_model,
        "gemini-pro"
    );
    assert!(fixture.session().gemini_reasoning.catalog_observed);
}

#[test]
fn gemini_refresh_persists_reset_for_a_legacy_bound_conversation() {
    for (model, hold_proof) in [
        ("gemini-flash", true),
        ("gemini-flash", false),
        ("gemini-pro", false),
    ] {
        let mut fixture = legacy_gemini_conversation();
        let (tx, rx) = mpsc::channel();
        let original = hold_proof.then(|| std::mem::replace(&mut fixture.state.persist_tx, tx));
        std::thread::scope(|scope| {
            let refresh = scope.spawn(|| {
                let mut frames = Vec::new();
                fixture
                    .refresh("default", |request| {
                        let method = request["method"].as_str().unwrap();
                        frames.push(method.to_owned());
                        match method {
                            "session/load" => fixture
                                .reply(request, gemini_reasoning_fixture("gemini-flash", None)),
                            "session/set_config_option" => {
                                assert_eq!(request["params"]["value"], "auto");
                                fixture
                                    .reply(request, gemini_reasoning_fixture("gemini-pro", None));
                            }
                            _ => panic!("unexpected frame {request}"),
                        }
                    })
                    .unwrap();
                assert_eq!(frames, ["session/load", "session/set_config_option"]);
            });
            if hold_proof {
                let path = &fixture.state.persistence_path;
                let db = open_sqlite_state_connection(path).unwrap();
                let mut cache = SqlitePersistConnectionCache::from_validated_connection(Some((
                    path.to_path_buf(),
                    db,
                )));
                let mut batch = PersistFenceBatch::default();
                // Service the reservation fence before dispatch; the post-reply
                // check fast-paths on the already-durable row, leaving the
                // subsequent proof delta queued.
                batch.accept(PersistRequest::Fence(next_gemini_row_fence(&rx)));
                let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
                persist_delta_with_fences(&mut cache, path, &delta, &mut batch).unwrap();
            }
            refresh.join().unwrap();
        });
        if let Some(original) = original {
            // Restart from SQLite with the acknowledged intermediate row on disk
            // and the subsequent proof write still in the interrupted worker's queue.
            assert!(matches!(rx.try_recv(), Ok(PersistRequest::Delta)));
            fixture.state.persist_tx = original;
        }
        assert_reset_after_resume(&mut fixture, model, model == "gemini-pro");
    }
}

fn legacy_gemini_conversation() -> GeminiConfigFixture {
    let mut fixture = GeminiConfigFixture::with_model("auto", "default");
    fixture
        .state
        .set_external_session_id(&fixture.session_id, "agy-conversation".into())
        .unwrap();
    fixture.restore_conversation(json!({"agentCapabilities":{"loadSession":true}}));
    fixture
}

fn assert_reset_after_resume(
    fixture: &mut GeminiConfigFixture,
    model: &str,
    prompt_expected: bool,
) {
    fixture
        .restore_conversation(json!({"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}));
    let mut frames = Vec::new();
    let outcome = fixture.prompt("default", |request| {
        let method = request["method"].as_str().unwrap();
        frames.push(method.to_owned());
        match method {
            "session/resume" => {
                let mut config = gemini_reasoning_fixture(model, Some("low"));
                config["configOptions"][0]["options"]
                    .as_array_mut()
                    .unwrap()
                    .pop();
                fixture.reply(request, config);
            }
            "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
            _ => panic!("unexpected frame {request}"),
        }
    });
    if !prompt_expected {
        assert!(matches!(
            outcome.unwrap_err().downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ModelResetUnsettled)
        ));
        assert_eq!(frames, ["session/resume"]);
        assert!(!fixture.session().gemini_reasoning.catalog_observed);
    } else {
        outcome.unwrap();
        assert_eq!(frames, ["session/resume", "session/prompt"]);
        assert!(fixture.session().gemini_reasoning.catalog_observed);
    }
}

#[test]
fn gemini_refresh_defers_if_runtime_is_replaced_during_reset_save() {
    let (_, result) = refresh_during_reset_save(
        |fixture| {
            let (replacement, _rx) = test_acp_runtime_handle(AcpAgent::Gemini, "replacement");
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(replacement);
        },
        |_| panic!("retired runtime published"),
    );
    assert!(result.unwrap_err().is::<GeminiConfigRefreshDeferred>());
}

#[test]
fn gemini_refresh_defers_if_stopped_before_reset_persistence() {
    let fixture = Arc::new(gemini_fixture_with_bound_conversation());
    fixture.update_settings(json!({"model":"default"})).unwrap();
    let owner = Arc::clone(&fixture);
    let error = fixture
        .refresh("default", |request| {
            assert_eq!(request["params"]["value"], "auto");
            let owner = Arc::clone(&owner);
            TEST_GEMINI_BEFORE_RESET_SAVE.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    let mut inner = owner.state.inner.lock().unwrap();
                    let index = inner.find_session_index(&owner.session_id).unwrap();
                    inner.sessions[index].runtime_stop_in_progress = true;
                })))
            });
            fixture.reply(
                request,
                gemini_reasoning_fixture("gemini-pro", Some("high")),
            );
        })
        .unwrap_err();
    assert!(error.is::<GeminiConfigRefreshDeferred>(), "{error:#}");
    assert!(!fixture.session().gemini_reasoning.catalog_observed);
}

#[test]
fn gemini_legacy_reset_requires_confirmation_after_stop_or_revocation() {
    for stop in [true, false] {
        let mut fixture = legacy_gemini_conversation();
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.session_id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
        }
        let error = fixture
            .prompt("default", |request| {
                if request["method"] == "session/load" {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
                    return;
                }
                assert_eq!(request["method"], "session/set_config_option");
                assert_eq!(request["params"]["value"], "auto");
                // Read SQLite at the provider boundary, before returning any ACK.
                let saved = load_state(&fixture.state.persistence_path)
                    .unwrap()
                    .unwrap();
                let index = saved.find_session_index(&fixture.session_id).unwrap();
                let row = saved.sessions[index]
                    .gemini_conversation_for("agy-conversation")
                    .unwrap();
                assert!(row.model_override_applied);
                assert!(row.confirmed_reset.is_none());
                if stop {
                    let state = fixture.state.clone();
                    let session_id = fixture.session_id.clone();
                    TEST_GEMINI_BEFORE_RESET_SAVE.with(|slot| {
                        slot.replace(Some(Box::new(move || {
                            state.stop_session(&session_id).unwrap();
                        })))
                    });
                }
                fixture.reply(
                    request,
                    gemini_reasoning_fixture("gemini-pro", Some("high")),
                );
                if !stop {
                    fixture.notify_config("gemini-flash", Some("low"));
                }
            })
            .unwrap_err();
        if stop {
            assert!(
                matches!(
                    error.downcast_ref::<GeminiPromptDeferred>(),
                    Some(GeminiPromptDeferred::ConfigChanged)
                ),
                "{error:#}"
            );
        } else {
            assert!(
                matches!(
                    error.downcast_ref::<GeminiPromptDeferred>(),
                    Some(GeminiPromptDeferred::ModelResetUnsettled)
                ),
                "{error:#}"
            );
        }
        assert!(!fixture.session().gemini_reasoning.catalog_observed);
        assert_reset_after_resume(&mut fixture, "gemini-flash", false);
    }
}

#[test]
fn gemini_reasoning_duplicate_catalog_preserves_definitive_refusal() {
    let fixture = GeminiConfigFixture::new("high");
    let mut attempts = Vec::new();
    fixture.prompt("gemini-pro", |request| {
        match request["method"].as_str().unwrap() {
            "session/new" => fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low"))),
            "session/set_config_option" => {
                attempts.push(request["params"]["value"].as_str().unwrap().to_owned());
                assert_eq!(attempts, ["high"]);
                fixture.read(json!({
                    "jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602,"message":"Unsupported value",
                        "data":{"reason":"unsupported_value","configId":"reasoning-tier","value":"high"}
                    }
                }));
                fixture.notify_config("gemini-pro", Some("low"));
            }
            "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
            method => panic!("unexpected request: {method}"),
        }
    }).unwrap();
    assert_eq!(attempts, ["high"]);
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.current.as_deref(), Some("low"));
    assert!(
        !reasoning
            .options
            .iter()
            .any(|option| option.value == "high")
    );
}

#[test]
fn gemini_reasoning_effort_refusal_supersedes_an_earlier_catalog_update() {
    let fixture = GeminiConfigFixture::with_requested_effort("medium", "gemini-pro", Some("high"));
    let mut setters = Vec::new();
    fixture
        .prompt("gemini-pro", |request| match request["method"].as_str().unwrap() {
            "session/new" => fixture.reply(
                request,
                gemini_reasoning_fixture("gemini-pro", Some("low")),
            ),
            "session/set_config_option" => {
                setters.push(request["params"]["value"].as_str().unwrap().to_owned());
                assert_eq!(setters, ["high"]);
                fixture.notify_config("gemini-pro", Some("medium"));
                fixture.read(json!({
                    "jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602, "message":"Unsupported value",
                        "data":{"reason":"unsupported_value","configId":"reasoning-tier","value":"high"}
                    }
                }));
            }
            "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
            _ => panic!("unexpected request: {request}"),
        })
        .unwrap();
    assert_eq!(setters, ["high"]);
    let reasoning = fixture.session().gemini_reasoning;
    assert_eq!(reasoning.current.as_deref(), Some("medium"));
    assert!(
        reasoning
            .options
            .iter()
            .all(|option| option.value != "high")
    );
}

#[test]
fn gemini_reasoning_definitive_refusal_falls_back_and_invalidates_the_choice() {
    for explicit in [false, true] {
        let fixture = GeminiConfigFixture::new(if explicit { "medium" } else { "high" });
        if explicit {
            fixture.configure("gemini-pro", |request| {
                assert_eq!(request["method"], "session/new");
                fixture.reply(
                    request,
                    gemini_reasoning_fixture("gemini-pro", Some("medium")),
                );
            });
            fixture
                .update_settings(json!({"geminiEffort": "high"}))
                .unwrap();
            fixture.notify_config("gemini-pro", Some("low"));
        }
        let mut attempts = Vec::new();
        fixture.configure("gemini-pro", |request| {
            if request["method"] == "session/new" {
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                return;
            }
            assert_eq!(request["method"], "session/set_config_option");
            let value = request["params"]["value"].as_str().unwrap();
            attempts.push(value.to_owned());
            if value == "high" {
                fixture.read(json!({
                    "jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602, "message":"Unsupported value",
                        "data":{"reason":"unsupported_value","configId":"reasoning-tier","value":"high"}
                    }
                }));
            } else {
                assert_eq!(value, "medium");
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some(value)));
            }
        });
        let expected = if explicit {
            vec!["high", "medium"]
        } else {
            vec!["high"]
        };
        assert_eq!(attempts, expected);
        let reason = fixture.session().gemini_reasoning;
        assert_eq!(
            reason.current.as_deref(),
            Some(if explicit { "medium" } else { "low" })
        );
        assert_eq!(reason.requested.as_deref(), explicit.then_some("high"));
        assert_eq!(
            reason.inherited.as_deref(),
            Some(if explicit { "medium" } else { "high" })
        );
        assert!(!reason.options.iter().any(|option| option.value == "high"));
        fixture.configure("gemini-pro", |request| {
            panic!("repeated invalid selection: {request}")
        });
    }
}

#[test]
fn gemini_reasoning_ambiguous_and_transport_errors_still_reject_the_prompt() {
    for transport in [false, true] {
        let fixture = GeminiConfigFixture::new("high");
        let error = fixture
            .prompt("gemini-pro", |request| {
                if request["method"] == "session/new" {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                    return;
                }
                assert_eq!(request["method"], "session/set_config_option");
                if transport {
                    fail_pending_acp_requests(&fixture.pending, "Gemini fixture transport closed");
                } else {
                    let mut update = gemini_reasoning_fixture("gemini-pro", Some("low"));
                    update["sessionUpdate"] = json!("config_option_update");
                    update["configOptions"][1]["options"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|option| option["value"] != "high");
                    fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"agy-conversation","update":update
                    }}));
                    fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602,"message":"Invalid session id"
                    }}));
                }
            })
            .unwrap_err();
        assert_eq!(acp_error_is_transport_failure(&error), transport);
        let detail = if transport {
            "fixture transport closed"
        } else {
            "Invalid session id"
        };
        assert!(format!("{error:#}").contains(detail));
        assert_eq!(
            fixture
                .session()
                .gemini_reasoning
                .options
                .iter()
                .any(|option| option.value == "high"),
            transport
        );
        assert_eq!(fixture.durable_id(), None);
    }
}

#[test]
fn gemini_reasoning_requires_confirmed_explicit_model_before_prompt_write() {
    for (model, acknowledged, superseded, failure) in [
        ("manual-gemini", false, false, Some("Unknown model")),
        (
            "gemini-flash",
            false,
            false,
            Some("did not acknowledge the selected model"),
        ),
        (
            "gemini-flash",
            true,
            true,
            Some("changed the model after acknowledging"),
        ),
        ("manual-gemini", true, false, None),
    ] {
        let fixture = GeminiConfigFixture::with_model("auto", model);
        let mut methods = Vec::new();
        let result = fixture.prompt(model, |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
                }
                "session/set_config_option" => {
                    assert_eq!(request["params"]["configId"], "model");
                    assert_eq!(request["params"]["value"], model);
                    let config = gemini_reasoning_fixture(
                        if acknowledged { model } else { "gemini-pro" },
                        None,
                    );
                    if model == "manual-gemini" && !acknowledged {
                        fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                            "code":-32602,"message":"Unknown model"
                        }}));
                    } else {
                        fixture.reply(request, config);
                    }
                    if superseded {
                        fixture.notify_config("gemini-pro", None);
                    }
                }
                "session/prompt" if failure.is_none() => {
                    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        });
        if let Some(failure) = failure {
            assert!(format!("{:#}", result.unwrap_err()).contains(failure));
            assert_eq!(methods, ["session/new", "session/set_config_option"]);
            assert_eq!(fixture.session().model, model);
            assert_eq!(fixture.durable_id(), None);
        } else {
            result.unwrap();
            assert_eq!(
                methods,
                ["session/new", "session/set_config_option", "session/prompt"]
            );
        }
    }
}

#[test]
fn gemini_reasoning_failed_load_cannot_seed_an_empty_successful_retry() {
    let fixture = GeminiConfigFixture::new("high");
    fixture
        .state
        .set_external_session_id(&fixture.session_id, "agy-conversation".to_owned())
        .unwrap();
    update_acp_runtime_capabilities(
        &fixture.runtime,
        &json!({"agentCapabilities":{"loadSession":true}}),
    );
    let error = fixture
        .refresh("gemini-pro", |request| {
            assert_eq!(request["method"], "session/load");
            fixture.notify_config("gemini-pro", Some("high"));
            fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                "code":-32602,"message":"Load rejected"
            }}));
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("Load rejected"));
    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));

    let mut setters = Vec::new();
    fixture
        .prompt("gemini-pro", |request| {
            match request["method"].as_str().unwrap() {
                "session/load" => fixture.reply(request, json!({})),
                "session/set_config_option" => {
                    let id = request["params"]["configId"].as_str().unwrap();
                    let value = request["params"]["value"].as_str().unwrap();
                    setters.push((id.to_owned(), value.to_owned()));
                    let effort = if id == "model" { "low" } else { "high" };
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-pro", Some(effort)),
                    );
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(
        setters,
        [
            ("model".to_owned(), "gemini-pro".to_owned()),
            ("reasoning-tier".to_owned(), "high".to_owned()),
        ]
    );
}

#[test]
fn gemini_reasoning_default_switch_uses_advertised_auto_then_new_model_effort() {
    let fixture = GeminiConfigFixture::new("high");
    fixture
        .refresh("gemini-pro", |request| {
            assert_eq!(request["method"], "session/new");
            fixture.reply(
                request,
                gemini_reasoning_fixture("gemini-pro", Some("high")),
            );
        })
        .unwrap();
    fixture.update_settings(json!({"model":"default"})).unwrap();
    assert_eq!(fixture.session().model, "default");
    fixture.notify_config("gemini-pro", Some("high"));
    let before_reset = fixture.session();
    assert!(!before_reset.model_options.is_empty());
    assert!(before_reset.gemini_reasoning.options.is_empty());
    assert!(!before_reset.gemini_reasoning.catalog_observed);
    let mut setters = Vec::new();
    fixture
        .prompt("default", |request| {
            match request["method"].as_str().unwrap() {
                "session/set_config_option" => {
                    let id = request["params"]["configId"].as_str().unwrap();
                    let value = request["params"]["value"].as_str().unwrap();
                    setters.push((id.to_owned(), value.to_owned()));
                    let effort = if id == "model" { "low" } else { "high" };
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-flash", Some(effort)),
                    );
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(
        setters,
        [
            ("model".to_owned(), "auto".to_owned()),
            ("reasoning-tier".to_owned(), "high".to_owned()),
        ]
    );
    assert_eq!(fixture.session().model, "default");
    assert!(fixture.session().gemini_reasoning.catalog_observed);
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("high")
    );
}

#[test]
fn gemini_reasoning_superseded_default_ack_blocks_effort_and_prompt() {
    for refresh in [false, true] {
        let fixture = GeminiConfigFixture::with_model("high", "gemini-pro");
        fixture
            .refresh("gemini-pro", |request| {
                assert_eq!(request["method"], "session/new");
                let mut config = gemini_reasoning_fixture("gemini-pro", Some("low"));
                config["configOptions"][0]["options"] = json!([
                    {"value":"auto","name":"Default"},
                    {"value":"DeFaUlT","name":"Provider choice"},
                    {"value":"gemini-pro","name":"Pro"}
                ]);
                fixture.reply(request, config);
            })
            .unwrap();
        fixture.update_settings(json!({"model":"DeFaUlT"})).unwrap();
        assert_eq!(fixture.session().model, "default");
        let mut snapshots = fixture.state.subscribe_events();
        let exchange = |request: &Value| match request["method"].as_str().unwrap() {
            "session/new" => {
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
            }
            "session/set_config_option" => {
                assert_eq!(request["params"]["configId"], "model");
                assert_eq!(request["params"]["value"], "DeFaUlT");
                fixture.reply(request, gemini_reasoning_fixture("gemini-new", Some("low")));
                // Returning to the reply's model cannot reinstate evidence
                // revoked by this intervening model change.
                fixture.notify_config("gemini-pro", Some("low"));
                let mut newer = gemini_reasoning_fixture("gemini-new", Some("low"));
                newer["configOptions"][0]["options"] = json!([
                    {"value":"gemini-new","name":"New model"}
                ]);
                newer["sessionUpdate"] = json!("config_option_update");
                fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"agy-conversation","update":newer
                }}));
            }
            _ => panic!("unexpected request after superseded model acknowledgement: {request}"),
        };
        let error = if refresh {
            fixture.refresh("default", exchange)
        } else {
            fixture.prompt("default", exchange).map(drop)
        }
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ModelResetUnsettled)
        ));
        assert_eq!(fixture.durable_id(), None);
        let session = fixture.session();
        assert!(
            session
                .model_options
                .iter()
                .any(|option| option.value == "gemini-new")
        );
        assert!(
            !session
                .model_options
                .iter()
                .any(|option| option.value == "gemini-flash")
        );
        assert!(!session.gemini_reasoning.catalog_observed);
        assert!(session.gemini_reasoning.options.is_empty());
        let retry = fixture.prompt("default", |request| {
            panic!("unconfirmed reset sent {request}")
        });
        assert!(matches!(
            retry.unwrap_err().downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ModelResetUnsettled)
        ));
        let mut saw_alternatives = false;
        while let Ok(event) = snapshots.try_recv() {
            let snapshot: StateResponse = serde_json::from_str(&event).unwrap();
            let row = snapshot
                .sessions
                .iter()
                .find(|row| row.id == fixture.session_id)
                .unwrap();
            saw_alternatives |= row
                .model_options
                .iter()
                .any(|option| option.value == "gemini-new");
            assert!(!row.gemini_reasoning.catalog_observed);
            assert!(row.gemini_reasoning.options.is_empty());
            assert!(row.gemini_reasoning.current.is_none());
        }
        assert!(saw_alternatives);
        let selection = if refresh {
            fixture
                .update_settings(json!({"model":"gemini-new"}))
                .unwrap();
            "gemini-new"
        } else {
            // Both literals are advertised. Even the first option's label
            // matches the selection, but its wire value is the other alias.
            let mut settled = gemini_reasoning_fixture("default", Some("high"));
            settled["configOptions"][0]["options"] = json!([
                {"value":"auto","name":"Default"},
                {"value":"default","name":"Provider choice"}
            ]);
            settled["sessionUpdate"] = json!("config_option_update");
            fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"agy-conversation","update":settled
            }}));
            assert_eq!(
                fixture.session().gemini_reasoning.current.as_deref(),
                Some("high")
            );
            "default"
        };
        let mut sent_prompt = false;
        fixture
            .prompt(selection, |request| {
                match request["method"].as_str().unwrap() {
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["configId"], "reasoning-tier");
                        fixture.reply(request, gemini_reasoning_fixture(selection, Some("high")));
                    }
                    "session/prompt" => {
                        sent_prompt = true;
                        fixture.reply(request, json!({"stopReason":"end_turn"}));
                    }
                    _ => panic!("unexpected recovery request: {request}"),
                }
            })
            .unwrap();
        assert!(sent_prompt);
    }
}

#[test]
fn gemini_reasoning_mixed_case_reset_uses_advertised_wire_value() {
    for (wire, alias) in [("AUTO", "auto"), ("DeFaUlT", "default")] {
        let fixture = GeminiConfigFixture::with_model("low", "gemini-pro");
        fixture
            .refresh("gemini-pro", |request| {
                assert_eq!(request["method"], "session/new");
                let mut config = gemini_reasoning_fixture("gemini-pro", Some("low"));
                config["configOptions"][0]["options"] = json!([
                    {"value":"gemini-pro","name":alias},
                    {"value":wire,"name":"Provider choice"}
                ]);
                fixture.reply(request, config);
            })
            .unwrap();
        fixture.update_settings(json!({"model":wire})).unwrap();
        let selected = fixture.session().model;
        assert_eq!(selected, alias);
        let mut actions = Vec::new();
        fixture
            .prompt(&selected, |request| {
                match request["method"].as_str().unwrap() {
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["configId"], "model");
                        assert_eq!(request["params"]["value"], wire);
                        actions.push("reset");
                        fixture.reply(
                            request,
                            gemini_reasoning_fixture("gemini-flash", Some("low")),
                        );
                    }
                    "session/prompt" => {
                        actions.push("prompt");
                        fixture.reply(request, json!({"stopReason":"end_turn"}));
                    }
                    method => panic!("unexpected request: {method}"),
                }
            })
            .unwrap();
        assert_eq!(actions, ["reset", "prompt"]);
    }
}

#[test]
fn gemini_reasoning_metadata_changes_preserve_resolved_default_model() {
    let fixture = GeminiConfigFixture::with_model("high", "auto");
    let catalog = |label: &str, effort: &str| {
        let mut config = gemini_reasoning_fixture("gemini-flash", Some(effort));
        config["configOptions"][0]["options"] = json!([
            {"value":"gemini-flash","name":label},
            {"value":"gemini-pro","name":"Pro"}
        ]);
        config
    };
    let notify = |mut config: Value| {
        config["sessionUpdate"] = json!("config_option_update");
        fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":"agy-conversation","update":config
        }}));
    };
    let mut actions = Vec::new();
    fixture
        .prompt("auto", |request| {
            match request["method"].as_str().unwrap() {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")))
                }
                "session/set_config_option" if request["params"]["configId"] == "model" => {
                    actions.push("reset");
                    assert_eq!(request["params"]["value"], "auto");
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-flash", Some("low")),
                    );
                    notify(catalog("Flash renamed", "low"));
                }
                "session/set_config_option" => {
                    actions.push("effort");
                    assert_eq!(request["params"]["configId"], "reasoning-tier");
                    assert_eq!(request["params"]["value"], "high");
                    fixture.reply(request, catalog("Flash renamed", "high"));
                }
                "session/prompt" => {
                    actions.push("prompt");
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(actions, ["reset", "effort", "prompt"]);
    notify(catalog("Flash updated again", "high"));
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("high")
    );
    let mut prompts = 0;
    fixture
        .prompt("auto", |request| {
            assert_eq!(request["method"], "session/prompt");
            prompts += 1;
            fixture.reply(request, json!({"stopReason":"end_turn"}));
        })
        .unwrap();
    assert_eq!(prompts, 1);
}

#[test]
fn gemini_reasoning_provider_default_can_resolve_to_a_concrete_model() {
    let fixture = GeminiConfigFixture::with_model("auto", "auto");
    let mut methods = Vec::new();
    fixture
        .prompt("auto", |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
                }
                "session/set_config_option" => {
                    assert_eq!(request["params"]["configId"], "model");
                    assert_eq!(request["params"]["value"], "auto");
                    fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
                }
                "session/prompt" => {
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(
        methods,
        ["session/new", "session/set_config_option", "session/prompt"]
    );
    assert_eq!(fixture.session().model, "auto");
    fixture
        .prompt("auto", |request| {
            assert_eq!(request["method"], "session/prompt");
            fixture.reply(request, json!({"stopReason":"end_turn"}));
        })
        .unwrap();
    fixture
        .refresh("auto", |request| {
            panic!("the resolved default is already acknowledged: {request}");
        })
        .unwrap();

    fixture.notify_config("gemini-pro", None);
    let mut methods = Vec::new();
    fixture
        .prompt("auto", |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/set_config_option" => {
                    assert_eq!(request["params"]["value"], "auto");
                    fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(methods, ["session/set_config_option", "session/prompt"]);
}

#[test]
fn gemini_reasoning_model_only_default_remains_usable_without_a_prior_override() {
    let fixture = GeminiConfigFixture::with_model("auto", "default");
    let mut methods = Vec::new();
    fixture
        .prompt("default", |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/new" => {
                    let mut config = gemini_reasoning_fixture("gemini-pro", None);
                    config["configOptions"][0]["options"]
                        .as_array_mut()
                        .unwrap()
                        .pop();
                    fixture.reply(request, config);
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                _ => panic!("unexpected provider-default setter: {request}"),
            }
        })
        .unwrap();
    assert_eq!(methods, ["session/new", "session/prompt"]);
    assert!(!fixture.session().gemini_reasoning.catalog_observed);
}

#[test]
fn gemini_reasoning_unconfirmed_default_model_after_override_withholds_old_catalog() {
    let fixture = GeminiConfigFixture::with_model("low", "gemini-flash");
    let config = |model| {
        let mut config = gemini_reasoning_fixture(model, Some("low"));
        config["configOptions"][0]["options"] = json!([
            {"value":"gemini-flash","name":"Default"},
            {"value":"gemini-pro","name":"Pro"}
        ]);
        config
    };
    fixture
        .prompt("gemini-flash", |request| {
            match request["method"].as_str().unwrap() {
                "session/new" => fixture.reply(request, config("gemini-pro")),
                "session/set_config_option" => {
                    assert_eq!(request["params"]["configId"], "model");
                    assert_eq!(request["params"]["value"], "gemini-flash");
                    fixture.reply(request, config("gemini-flash"));
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            }
        })
        .unwrap();
    assert!(fixture.session().gemini_reasoning.catalog_observed);
    fixture.update_settings(json!({"model":"default"})).unwrap();
    let mut update = config("gemini-flash");
    update["sessionUpdate"] = json!("config_option_update");
    fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
        "sessionId":"agy-conversation","update":update
    }}));
    let session = fixture.session();
    assert!(!session.model_options.is_empty());
    assert!(session.gemini_reasoning.options.is_empty());
    assert!(!session.gemini_reasoning.catalog_observed);
    let result = fixture.prompt("default", |request| {
        panic!("unsettled default must not send a setter or prompt: {request}")
    });
    assert!(matches!(
        result.unwrap_err().downcast_ref::<GeminiPromptDeferred>(),
        Some(GeminiPromptDeferred::ModelResetUnsettled)
    ));
    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));

    let saved = load_state(&fixture.state.persistence_path)
        .unwrap()
        .unwrap();
    let record = &saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()];
    assert!(
        record
            .gemini_conversation
            .as_ref()
            .unwrap()
            .model_override_applied
    );
    fixture.notify_config("gemini-flash", Some("low"));
    let error = fixture
        .prompt("default", |request| {
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(request["params"]["configId"], "model");
            assert_eq!(request["params"]["value"], "auto");
            fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                "code":-32602,"message":"Reset refused"
            }}));
        })
        .unwrap_err();
    assert!(error.is::<GeminiPromptDeferred>());
    assert!(format!("{error:#}").contains("Reset refused"));
    assert!(!fixture.session().gemini_reasoning.catalog_observed);

    for result in [
        json!({}),
        gemini_reasoning_fixture("", Some("low")),
        gemini_reasoning_fixture("   ", Some("low")),
    ] {
        let error = fixture
            .prompt("default", |request| {
                assert_eq!(request["method"], "session/set_config_option");
                assert_eq!(request["params"]["configId"], "model");
                fixture.notify_config("auto", Some("low"));
                assert!(!fixture.session().gemini_reasoning.catalog_observed);
                fixture.reply(request, result.clone());
            })
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ModelResetUnsettled)
        ));
        assert!(!fixture.session().gemini_reasoning.catalog_observed);
        let saved = load_state(&fixture.state.persistence_path)
            .unwrap()
            .unwrap();
        let record = &saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()];
        assert!(
            record
                .gemini_conversation
                .as_ref()
                .unwrap()
                .model_override_applied
        );
    }

    // Return the ACK within the RPC budget, then expire before saving it.
    // Its catalog no longer offers any reset option to resend on retry.
    let mut mixed = gemini_reasoning_fixture("gemini-flash", Some("low"));
    mixed["configOptions"][0]["options"][2]["value"] = json!("AUTO");
    mixed["sessionUpdate"] = json!("config_option_update");
    fixture.read(json!({"jsonrpc":"2.0","method":"session/update",
        "params":{"sessionId":"agy-conversation","update":mixed}}));
    let started = std::time::Instant::now();
    let deadline = started + GEMINI_MODEL_REFRESH_TIMEOUT;
    let rpc_checks = Arc::new(Mutex::new(None::<usize>));
    let ticks = Arc::clone(&rpc_checks);
    let budget =
        GeminiRefreshBudget::with_clock(deadline, move || match ticks.lock().unwrap().as_mut() {
            None => started,
            Some(0) => deadline,
            Some(left) => {
                *left -= 1;
                started
            }
        });
    let error = fixture
        .refresh_with_budget("default", Some(&budget), |request| {
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(request["params"]["configId"], "model");
            assert_eq!(request["params"]["value"], "AUTO");
            fixture.reply(request, config("gemini-pro"));
            // send_acp_config_request checks remaining time before and after receiving.
            *rpc_checks.lock().unwrap() = Some(2);
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("reached its deadline"));
    let saved_override = || {
        let saved = load_state(&fixture.state.persistence_path)
            .unwrap()
            .unwrap();
        let row = &saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()];
        row.gemini_conversation
            .as_ref()
            .unwrap()
            .model_override_applied
    };
    assert!(saved_override());
    let mut prompts = 0;
    fixture
        .prompt("default", |request| {
            assert_eq!(request["method"], "session/prompt");
            prompts += 1;
            fixture.reply(request, json!({"stopReason":"end_turn"}));
        })
        .unwrap();
    assert_eq!(prompts, 1);
    assert!(!saved_override());
    assert!(fixture.session().gemini_reasoning.catalog_observed);
    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
}

#[test]
fn gemini_reasoning_recovers_model_override_across_load_and_resume() {
    for (method, prompt_first) in [
        ("session/load", false),
        ("session/resume", false),
        ("session/load", true),
        ("session/resume", true),
    ] {
        let mut fixture = GeminiConfigFixture::with_model("auto", "gemini-flash");
        let model_only = |model| {
            let mut config = gemini_reasoning_fixture(model, None);
            config["configOptions"][0]["options"]
                .as_array_mut()
                .unwrap()
                .pop();
            config
        };
        fixture
            .prompt("gemini-flash", |request| {
                match request["method"].as_str().unwrap() {
                    "session/new" => fixture.reply(request, model_only("gemini-pro")),
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["configId"], "model");
                        assert_eq!(request["params"]["value"], "gemini-flash");
                        fixture.reply(request, model_only("gemini-flash"));
                    }
                    "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                    _ => panic!("unexpected request {request}"),
                }
            })
            .unwrap();
        fixture.update_settings(json!({"model":"default"})).unwrap();
        fixture.restore_conversation(if method == "session/load" {
            json!({"agentCapabilities":{"loadSession":true}})
        } else {
            json!({"agentCapabilities":{"sessionCapabilities":{"resume":{}}}})
        });
        let mut calls = Vec::new();
        let answer_load = |request: &Value| {
            calls.push(request["method"].as_str().unwrap().to_owned());
            assert_eq!(request["method"], method);
            assert_eq!(request["params"]["sessionId"], "agy-conversation");
            fixture.reply(request, model_only("gemini-flash"));
        };
        let error = if prompt_first {
            fixture.prompt("default", answer_load).map(drop)
        } else {
            fixture.refresh("default", answer_load)
        }
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ModelResetUnsettled)
        ));
        assert_eq!(calls, [method]);
        let session = fixture.session();
        assert_eq!(session.model, "default");
        for choice in ["gemini-pro", "gemini-flash"] {
            assert!(
                session
                    .model_options
                    .iter()
                    .any(|model| model.value == choice)
            );
        }
        assert!(!session.gemini_reasoning.catalog_observed);
        assert!(session.gemini_reasoning.options.is_empty());
        let deferred = fixture
            .prompt("default", |request| panic!("unexpected frame: {request}"))
            .unwrap_err();
        assert!(matches!(
            deferred.downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ModelResetUnsettled)
        ));

        fixture.notify_config("gemini-flash", None);
        fixture
            .prompt("default", |request| {
                match request["method"].as_str().unwrap() {
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["value"], "auto");
                        fixture.reply(request, model_only("gemini-pro"));
                    }
                    "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                    _ => panic!("unexpected request {request}"),
                }
            })
            .unwrap();
        let connection =
            open_sqlite_state_read_connection(&fixture.state.persistence_path).unwrap();
        assert!(
            PersistFenceTarget::GeminiConversation {
                session_id: fixture.session_id.clone(),
                expected: GeminiConversationState {
                    external_id: "agy-conversation".to_owned(),
                    model_override_applied: false,
                    confirmed_reset: Some(GeminiResetConfirmation {
                        selection: "default".into(),
                        resolved_model: "gemini-pro".into()
                    }),
                    guidance_owed: false,
                },
            }
            .is_already_durable(&connection)
            .unwrap()
        );
    }
}

#[test]
fn gemini_first_prompt_does_not_bind_a_revoked_reset() {
    let fixture = GeminiConfigFixture::with_model("auto", "default");
    let discovery = GeminiPromptDiscovery::begin(&fixture.runtime, std::time::Instant::now());
    let mut frames = Vec::new();
    let prepared = fixture
        .prepare_prompt_discovery(&discovery, |request| {
            let method = request["method"].as_str().unwrap();
            frames.push(method.to_owned());
            match method {
                "session/new" => fixture.reply(
                    request,
                    gemini_reasoning_fixture("gemini-flash", Some("low")),
                ),
                "session/set_config_option" => {
                    assert_eq!(request["params"]["value"], "auto");
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                }
                _ => panic!("unexpected frame {request}"),
            }
        })
        .unwrap();
    drop(discovery);
    assert_eq!(frames, ["session/new", "session/set_config_option"]);
    fixture.notify_config("gemini-flash", Some("low"));
    let mut wire = Vec::new();
    let result = start_gemini_prompt_request(
        &mut wire,
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        &RuntimeToken::Acp(fixture.handle.runtime_id.clone()),
        &prepared.external_id,
        prepared.gemini_config_generation.unwrap(),
        true,
        false,
        json!({"sessionId":"agy-conversation","prompt":[]}),
    );
    let Err(error) = result else {
        panic!("revoked prompt admitted")
    };
    assert!(matches!(
        error.downcast_ref::<GeminiPromptDeferred>(),
        Some(GeminiPromptDeferred::ConfigChanged)
    ));
    assert!(wire.is_empty());
    assert!(fixture.durable_id().is_none());
    let saved = load_state(&fixture.state.persistence_path)
        .unwrap()
        .unwrap();
    assert!(
        saved.sessions[saved.find_session_index(&fixture.session_id).unwrap()]
            .external_session_id
            .is_none()
    );
}

#[test]
fn gemini_first_prompt_only_persists_a_reset_still_confirmed_after_binding() {
    for revoke in [true, false] {
        let mut fixture = GeminiConfigFixture::with_model("auto", "default");
        let (tx, rx) = mpsc::channel();
        let original = std::mem::replace(&mut fixture.state.persist_tx, tx);
        std::thread::scope(|scope| {
            let prompt = scope.spawn(|| {
                fixture.prompt("default", |request| {
                    match request["method"].as_str().unwrap() {
                        "session/new" => fixture.reply(
                            request,
                            gemini_reasoning_fixture("gemini-flash", Some("low")),
                        ),
                        "session/set_config_option" => {
                            assert_eq!(request["params"]["value"], "auto");
                            fixture.reply(
                                request,
                                gemini_reasoning_fixture("gemini-pro", Some("low")),
                            );
                        }
                        "session/prompt" if !revoke => {
                            fixture.reply(request, json!({"stopReason":"end_turn"}))
                        }
                        _ => panic!("unexpected frame: {request}"),
                    }
                })
            });
            let fence = next_gemini_row_fence(&rx);
            assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
            if revoke {
                fixture.notify_config("gemini-flash", Some("low"));
            }
            write_gemini_fixture_delta(&fixture, Some(fence));
            let result = prompt.join().unwrap();
            if revoke {
                let error = result.unwrap_err();
                assert!(
                    matches!(
                        error.downcast_ref::<GeminiPromptDeferred>(),
                        Some(GeminiPromptDeferred::ConfigChanged)
                    ),
                    "{error:#}"
                );
            } else {
                result.unwrap();
            }
        });
        write_gemini_fixture_delta(&fixture, None);
        fixture.state.persist_tx = original;
        // Both continuations report the original ACK model and offer no reset.
        assert_reset_after_resume(&mut fixture, "gemini-pro", !revoke);
    }
}

#[test]
fn gemini_reasoning_revalidates_prompt_after_fallible_conversation_preparation() {
    let fixture = Arc::new(GeminiConfigFixture::new("auto"));
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
    let prepared = prepare_acp_session(
        &mut GeminiConfigWriter {
            frame: Vec::new(),
            on_request: |request: &Value| {
                assert_eq!(request["method"], "session/new");
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
            },
        },
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        AcpEngramMcpSource::Runtime {
            token: &token,
            engram: None,
        },
        AcpAgent::Gemini,
        &fixture.command("gemini-pro"),
        AcpSessionPurpose::Prompt,
    )
    .unwrap();
    assert_eq!(prepared.external_id, "agy-conversation");

    // Apply a real scoped reader notification as the writer enters its
    // fallible conversation preparation, before final frame admission.
    let observer = Arc::clone(&fixture);
    TEST_GEMINI_PROMPT_PREPARING.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            assert!(observer.runtime.try_lock().is_ok());
            assert_eq!(observer.durable_id(), None);
            observer.notify_config("gemini-flash", None);
        }));
    });
    let mut wire = Vec::new();
    let result = start_gemini_prompt_request(
        &mut wire,
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        &token,
        &prepared.external_id,
        prepared.gemini_config_generation.unwrap(),
        true,
        false,
        json!({"sessionId":"agy-conversation","prompt":[{"type":"text","text":"test"}]}),
    );
    let Err(error) = result else {
        panic!("stale Gemini prompt was sent")
    };
    assert!(format!("{error:#}").contains("configuration changed before the prompt"));
    assert!(!acp_error_is_transport_failure(&error));
    assert!(wire.is_empty());
    assert!(fixture.pending.lock().unwrap().is_empty());
    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
}

#[test]
fn gemini_prompt_waits_for_owning_sqlite_row_and_revalidates_after_ack() {
    for (change_config, reject_write) in [(false, false), (true, false), (false, true)] {
        let mut fixture = GeminiConfigFixture::new("auto");
        let discovery = GeminiPromptDiscovery::begin(&fixture.runtime, std::time::Instant::now());
        let prepared = fixture
            .prepare_prompt_discovery(&discovery, |request| {
                assert_eq!(request["method"], "session/new");
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
            })
            .unwrap();
        drop(discovery);
        let (persist_tx, persist_rx) = mpsc::channel();
        fixture.state.persist_tx = persist_tx;
        let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
        let wire = SharedBufferWriter::default();
        let mut writer = wire.clone();
        std::thread::scope(|scope| {
            let send_prompt = scope.spawn(|| start_gemini_prompt_request(
                &mut writer, &fixture.pending, &fixture.state, &fixture.session_id,
                &fixture.runtime, &token, &prepared.external_id, prepared.gemini_config_generation.unwrap(),
                true, false, json!({"sessionId":"agy-conversation","prompt":[{"type":"text","text":"fenced"}]}),
            ));
            let fence = loop {
                match persist_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
                    PersistRequest::Fence(fence) => break fence,
                    PersistRequest::Delta => {}
                    PersistRequest::Shutdown => panic!("persistence stopped before registration"),
                }
            };
            let path = fixture.state.persistence_path.as_path();
            let reader = open_sqlite_state_read_connection(path).unwrap();
            let target = fence.target.clone();
            assert!(!target.is_already_durable(&reader).unwrap());
            assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
            assert!(wire.contents().is_empty());
            if change_config {
                fixture.notify_config("gemini-flash", None);
            }
            let connection = open_sqlite_state_connection(path).unwrap();
            if reject_write {
                connection.execute_batch("PRAGMA query_only = ON").unwrap();
            }
            let mut cache = SqlitePersistConnectionCache::from_validated_connection(Some((
                path.to_path_buf(),
                connection,
            )));
            let mut batch = PersistFenceBatch::default();
            batch.accept(PersistRequest::Fence(fence));
            let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
            let written = persist_delta_with_fences(&mut cache, path, &delta, &mut batch);
            assert_eq!(written.is_err(), reject_write);
            assert_eq!(target.is_already_durable(&reader).unwrap(), !reject_write);
            let result = send_prompt.join().unwrap();
            if change_config || reject_write {
                let error = result.err().expect("unconfirmed prompt must defer");
                assert!(error.is::<GeminiPromptDeferred>());
                assert!(wire.contents().is_empty());
            } else {
                let pending = result.unwrap();
                let frame: Value = serde_json::from_str(&wire.contents()).unwrap();
                assert_eq!(frame["method"], "session/prompt");
                fixture.reply(&frame, json!({"stopReason":"end_turn"}));
                assert_eq!(
                    pending.response_rx.recv().unwrap().unwrap()["stopReason"],
                    "end_turn"
                );
            }
        });
    }
}

#[test]
fn gemini_stop_during_first_prompt_fence_retains_guidance_for_loaded_conversation() {
    let mut fixture = GeminiConfigFixture::new("auto");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
    }
    let (persist_tx, persist_rx) = mpsc::channel();
    let ordinary = std::mem::replace(&mut fixture.state.persist_tx, persist_tx);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            fixture.prompt("gemini-pro", |request| {
                assert_eq!(
                    request["method"], "session/new",
                    "Stop must prevent the first prompt"
                );
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
            })
        });
        let fence = loop {
            match persist_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
                PersistRequest::Fence(fence) => break fence,
                PersistRequest::Delta => {}
                PersistRequest::Shutdown => panic!("persistence stopped"),
            }
        };
        fixture.state.stop_session(&fixture.session_id).unwrap();
        let path = &fixture.state.persistence_path;
        let db = open_sqlite_state_connection(path).unwrap();
        let mut cache =
            SqlitePersistConnectionCache::from_validated_connection(Some((path.to_path_buf(), db)));
        let mut batch = PersistFenceBatch::default();
        batch.accept(PersistRequest::Fence(fence));
        let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
        persist_delta_with_fences(&mut cache, path, &delta, &mut batch).unwrap();
        let err = first.join().unwrap().unwrap_err();
        assert!(matches!(
            err.downcast_ref::<GeminiPromptDeferred>(),
            Some(GeminiPromptDeferred::ConfigChanged)
        ));
    });
    fixture.state.persist_tx = ordinary;
    fixture.restore_conversation(json!({"agentCapabilities":{"loadSession":true}}));
    let guidance = render_termal_host_guidance();
    let mut loads = 0;
    for expected in [1, 0] {
        fixture
            .prompt("gemini-pro", |request| {
                match request["method"].as_str().unwrap() {
                    "session/load" => {
                        loads += 1;
                        assert_eq!(request["params"]["sessionId"], "agy-conversation");
                        fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
                    }
                    "session/prompt" => {
                        let blocks = request["params"]["prompt"].as_array().unwrap();
                        assert_eq!(
                            blocks
                                .iter()
                                .filter(|block| {
                                    block["text"].as_str() == Some(guidance.as_str())
                                })
                                .count(),
                            expected
                        );
                        fixture.reply(request, json!({"stopReason":"end_turn"}));
                    }
                    method => panic!("unexpected request: {method}"),
                }
            })
            .unwrap();
    }
    assert_eq!(loads, 1);
}

#[test]
fn gemini_first_frame_retries_guidance_after_known_unsent_deferral() {
    let fixture = Arc::new(GeminiConfigFixture::new("auto"));
    TEST_GEMINI_PROMPT_PREPARING.with(|slot| {
        let fixture = fixture.clone();
        slot.replace(Some(Box::new(move || {
            fixture.notify_config("gemini-pro", Some("medium"))
        })));
    });
    let error = fixture
        .prompt("gemini-pro", |request| {
            assert_eq!(request["method"], "session/new");
            fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
        })
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<GeminiPromptDeferred>(),
        Some(GeminiPromptDeferred::ConfigChanged)
    ));
    let guidance = render_termal_host_guidance();
    for expected in [1, 0] {
        fixture
            .prompt("gemini-pro", |request| {
                assert_eq!(request["method"], "session/prompt");
                let count = request["params"]["prompt"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|block| block["text"].as_str() == Some(guidance.as_str()))
                    .count();
                assert_eq!(count, expected);
                fixture.reply(request, json!({"stopReason":"end_turn"}));
            })
            .unwrap();
    }
}

#[test]
fn gemini_reasoning_admitted_prompt_does_not_block_reader_during_stdin_write() {
    struct DuringWrite<F> {
        wire: Vec<u8>,
        observe: Option<F>,
    }

    impl<F: FnOnce()> Write for DuringWrite<F> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(observe) = self.observe.take() {
                observe();
            }
            self.wire.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let fixture = GeminiConfigFixture::new("auto");
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
    let prepared = prepare_acp_session(
        &mut GeminiConfigWriter {
            frame: Vec::new(),
            on_request: |request: &Value| {
                assert_eq!(request["method"], "session/new");
                fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None));
            },
        },
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        AcpEngramMcpSource::Runtime {
            token: &token,
            engram: None,
        },
        AcpAgent::Gemini,
        &fixture.command("gemini-pro"),
        AcpSessionPurpose::Prompt,
    )
    .unwrap();
    let mut writer = DuringWrite {
        wire: Vec::new(),
        observe: Some(|| {
            assert!(
                fixture.runtime.try_lock().is_ok(),
                "stdout must be able to proceed"
            );
            fixture.notify_config("gemini-flash", None);
        }),
    };
    let pending = start_gemini_prompt_request(
        &mut writer,
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        &token,
        &prepared.external_id,
        prepared.gemini_config_generation.unwrap(),
        true,
        false,
        json!({"sessionId":"agy-conversation","prompt":[{"type":"text","text":"reserved"}]}),
    )
    .unwrap();
    let frame: Value = serde_json::from_slice(&writer.wire).unwrap();
    assert_eq!(frame["method"], "session/prompt");
    assert_eq!(frame["params"]["prompt"][0]["text"], "reserved");
    let current = fixture.runtime.lock().unwrap();
    assert_ne!(
        Some(current.gemini_config_generation),
        prepared.gemini_config_generation
    );
    drop(current);
    fixture.reply(&frame, json!({"stopReason":"end_turn"}));
    assert!(pending.response_rx.try_recv().unwrap().is_ok());
}

#[test]
fn gemini_reasoning_refresh_deadline_bounds_queue_setup_and_late_setter_publication() {
    for expires_at in ["queue", "setup", "setter", "completed"] {
        let fixture = GeminiConfigFixture::with_model("high", "gemini-flash");
        let original = fixture.session();
        let started = std::time::Instant::now();
        let deadline = started + GEMINI_MODEL_REFRESH_TIMEOUT;
        let clock = Arc::new(Mutex::new(if expires_at == "queue" {
            deadline
        } else {
            started
        }));
        let sampled = clock.clone();
        let budget = GeminiRefreshBudget::with_clock(deadline, move || *sampled.lock().unwrap());
        let mut methods = Vec::new();
        let outcome = fixture.refresh_with_budget("gemini-flash", Some(&budget), |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/new" => {
                    if expires_at == "setup" {
                        *clock.lock().unwrap() = deadline;
                    }
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                }
                "session/set_config_option" => {
                    if expires_at == "setter" {
                        *clock.lock().unwrap() = deadline;
                        fixture.notify_config("gemini-flash", Some("high"));
                        assert_eq!(
                            fixture.session().gemini_reasoning,
                            original.gemini_reasoning
                        );
                    }
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-flash", Some("high")),
                    );
                }
                _ => panic!("unexpected request: {request}"),
            }
        });
        let expected = match expires_at {
            "queue" => vec![],
            "setup" => vec!["session/new"],
            _ => vec!["session/new", "session/set_config_option"],
        };
        assert_eq!(methods, expected);
        let current = fixture.session();
        assert_eq!(current.model, original.model);
        if expires_at == "completed" {
            outcome.unwrap();
            *clock.lock().unwrap() = deadline;
            assert!(budget.publication_admitted());
            assert!(
                !budget.expire(),
                "the owner must return the admitted outcome"
            );
            assert_eq!(current.gemini_reasoning.current.as_deref(), Some("high"));
        } else {
            let error = outcome.unwrap_err();
            assert!(format!("{error:#}").contains("reached its deadline"));
            assert!(!budget.publication_admitted());
            assert!(budget.expire());
            assert_eq!(current.model_options, original.model_options);
            assert_eq!(current.gemini_reasoning, original.gemini_reasoning);
            if expires_at == "setter" {
                fixture.notify_config("gemini-flash", Some("medium"));
                assert_eq!(
                    fixture.session().gemini_reasoning.current.as_deref(),
                    Some("medium")
                );
                // A later explicit prompt can use the already-selected model.
                // After switching to Default, the same conversation still owes a reset.
                fixture
                    .prompt("gemini-flash", |request| {
                        match request["method"].as_str().unwrap() {
                            "session/set_config_option" => fixture.reply(
                                request,
                                gemini_reasoning_fixture("gemini-flash", Some("high")),
                            ),
                            "session/prompt" => {
                                fixture.reply(request, json!({"stopReason":"end_turn"}))
                            }
                            method => panic!("unexpected request: {method}"),
                        }
                    })
                    .unwrap();
                fixture.update_settings(json!({"model":"default"})).unwrap();
                let mut fixed = gemini_reasoning_fixture("gemini-flash", Some("high"));
                fixed["configOptions"][0]["options"]
                    .as_array_mut()
                    .unwrap()
                    .pop();
                fixed["sessionUpdate"] = json!("config_option_update");
                fixture.read(json!({"jsonrpc":"2.0","method":"session/update",
                    "params":{"sessionId":"agy-conversation","update":fixed}}));
                let error = fixture
                    .prompt("default", |request| {
                        panic!("unconfirmed model reset sent a frame: {request}")
                    })
                    .unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<GeminiPromptDeferred>(),
                    Some(GeminiPromptDeferred::ModelResetUnsettled)
                ));
            }
        }
        assert!(fixture.pending.lock().unwrap().is_empty());
    }
}

#[test]
fn gemini_reasoning_manual_refresh_discovers_only_the_selected_model_before_prompt() {
    let fixture = GeminiConfigFixture::new("high");
    fixture
        .refresh("gemini-pro", |request| {
            assert_eq!(request["method"], "session/new");
            fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
        })
        .unwrap();
    fixture
        .update_settings(json!({"model":"gemini-flash"}))
        .unwrap();
    assert!(fixture.session().gemini_reasoning.options.is_empty());
    let mut refreshed = false;
    fixture
        .refresh("gemini-flash", |request| {
            assert!(!refreshed);
            refreshed = true;
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(
                request["params"],
                json!({"sessionId":"agy-conversation","configId":"model","value":"gemini-flash"})
            );
            fixture.reply(
                request,
                gemini_reasoning_fixture("gemini-flash", Some("medium")),
            );
        })
        .unwrap();
    assert!(refreshed);
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("medium")
    );
    fixture
        .update_settings(json!({"geminiEffort":"low"}))
        .unwrap();
    assert_eq!(
        fixture.session().gemini_reasoning.requested.as_deref(),
        Some("low")
    );
    assert_eq!(fixture.durable_id(), None);
}

#[test]
fn gemini_reasoning_refresh_exposes_alternatives_when_saved_model_is_rejected() {
    let fixture = GeminiConfigFixture::with_model("high", "retired-model");
    fixture
        .state
        .set_external_session_id(&fixture.session_id, "agy-conversation".to_owned())
        .unwrap();
    update_acp_runtime_capabilities(
        &fixture.runtime,
        &json!({"agentCapabilities":{"loadSession":true}}),
    );
    let error = fixture
        .refresh("retired-model", |request| {
            match request["method"].as_str().unwrap() {
                "session/load" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                }
                "session/set_config_option" => {
                    assert_eq!(request["params"]["value"], "retired-model");
                    fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                        "code":-32602,"message":"Unknown model"
                    }}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("Unknown model"));
    let session = fixture.session();
    assert_eq!(session.model, "retired-model");
    assert!(
        session
            .model_options
            .iter()
            .any(|model| model.value == "gemini-pro")
    );
    assert!(session.gemini_reasoning.options.is_empty());

    let error = fixture
        .prompt("retired-model", |request| {
            assert_eq!(request["method"], "session/set_config_option");
            assert_eq!(request["params"]["value"], "retired-model");
            fixture.read(json!({"jsonrpc":"2.0","id":request["id"],"error":{
                "code":-32602,"message":"Unknown model"
            }}));
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("Unknown model"));
    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
}

#[test]
fn gemini_reasoning_clone_discovery_is_disposable_until_prompt_admission() {
    let mut fixture = GeminiConfigFixture::new("low");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.engram_mcp_installed = Some(EngramMcpInstalledDescriptor {
            binary_path: "engram".to_owned(),
            home: fixture.state.default_workdir.clone(),
            actor_id: engram_seat_id("dev", &record.session),
            actor_context: engram_actor_context(&record.session),
            store_key: None,
        });
    }
    fixture
        .refresh("gemini-pro", |request| {
            assert_eq!(request["method"], "session/new");
            let mut discovery = gemini_reasoning_fixture("gemini-pro", Some("low"));
            discovery["sessionId"] = json!("discovery-only");
            fixture.reply(request, discovery);
        })
        .unwrap();
    assert_eq!(fixture.durable_id(), None);
    fixture
        .update_settings(json!({"geminiEffort":"high"}))
        .unwrap();
    let (fresh_handle, _rx) = test_acp_runtime_handle(AcpAgent::Gemini, "agy-clone-prompt");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        assert!(record.runtime_reset_required);
        assert!(record.external_session_id.is_none());
        record.runtime = SessionRuntime::Acp(fresh_handle.clone());
        record.runtime_reset_required = false;
    }
    fixture.handle = fresh_handle;
    fixture.runtime = Arc::new(Mutex::new(AcpRuntimeState::default()));

    let mut methods = Vec::new();
    fixture
        .prompt("gemini-pro", |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
                }
                "session/set_config_option" => {
                    assert_eq!(request["params"]["value"], "high");
                    assert_eq!(fixture.durable_id(), None);
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-pro", Some("high")),
                    );
                }
                "session/prompt" => {
                    assert_eq!(request["params"]["sessionId"], "agy-conversation");
                    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(
        methods,
        ["session/new", "session/set_config_option", "session/prompt"]
    );

    fixture.runtime = Arc::new(Mutex::new(AcpRuntimeState::default()));
    update_acp_runtime_capabilities(
        &fixture.runtime,
        &json!({"agentCapabilities":{"loadSession":true}}),
    );
    let mut methods = Vec::new();
    fixture
        .prompt("gemini-pro", |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            assert_eq!(request["params"]["sessionId"], "agy-conversation");
            match method {
                "session/load" => {
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-pro", Some("high")),
                    );
                }
                "session/prompt" => {
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(methods, ["session/load", "session/prompt"]);
    assert_eq!(fixture.durable_id().as_deref(), Some("agy-conversation"));
}

#[test]
fn gemini_reasoning_provider_default_accepts_bound_effort_only_updates() {
    let fixed = |effort| {
        let mut config = gemini_reasoning_fixture("fixed-model", Some(effort));
        config["configOptions"].as_array_mut().unwrap().remove(0);
        config
    };
    let fixture = GeminiConfigFixture::with_model("high", "default");
    fixture
        .refresh("default", |request| {
            assert_eq!(request["method"], "session/new");
            fixture.reply(request, fixed("high"));
        })
        .unwrap();
    assert_eq!(
        fixture.session().gemini_reasoning.current.as_deref(),
        Some("high")
    );
    for (external_id, effort, expected) in [
        ("another-conversation", "medium", "high"),
        ("agy-conversation", "low", "low"),
    ] {
        let mut update = fixed(effort);
        update["sessionUpdate"] = json!("config_option_update");
        fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":external_id,"update":update
        }}));
        assert_eq!(
            fixture.session().gemini_reasoning.current.as_deref(),
            Some(expected)
        );
    }
    let mut methods = Vec::new();
    fixture
        .prompt("default", |request| {
            let method = request["method"].as_str().unwrap();
            methods.push(method.to_owned());
            match method {
                "session/set_config_option" => {
                    assert_eq!(request["params"]["configId"], "reasoning-tier");
                    assert_eq!(request["params"]["value"], "high");
                    fixture.reply(request, fixed("high"));
                }
                "session/prompt" => {
                    fixture.reply(request, json!({"stopReason":"end_turn"}));
                }
                _ => panic!("unexpected request: {request}"),
            }
        })
        .unwrap();
    assert_eq!(methods, ["session/set_config_option", "session/prompt"]);
}

#[test]
fn gemini_cold_refresh_waits_for_the_owned_catalog_after_the_setup_reply() {
    for (empty_catalog, expires) in [(false, false), (false, true), (true, false)] {
        let fixture = GeminiConfigFixture::with_model("high", "gemini-pro");
        let started = std::time::Instant::now();
        let deadline = started + GEMINI_MODEL_REFRESH_TIMEOUT;
        let now = Arc::new(Mutex::new(started));
        let sampled = now.clone();
        let budget = GeminiRefreshBudget::with_clock(deadline, move || *sampled.lock().unwrap());

        std::thread::scope(|scope| {
            let (waiting, reader) = mpsc::channel();
            let writer = scope.spawn(|| {
                TEST_GEMINI_DISCOVERY_WAITING.with(|slot| *slot.borrow_mut() = Some(waiting));
                fixture.refresh_with_budget("gemini-pro", Some(&budget), |request| {
                    assert_eq!(request["method"], "session/new");
                    let mut reply = json!({"sessionId":"agy-conversation"});
                    if empty_catalog {
                        reply["configOptions"] = json!([]);
                    }
                    fixture.reply(request, reply);
                })
            });

            // The writer consumed the bare ACK. Only a later scoped update
            // can populate the catalog, and discovery does not set effort.
            phase_sync::receive(
                &reader,
                "refresh should wait for the catalog after consuming the ACK",
            );
            assert!(fixture.session().gemini_reasoning.options.is_empty());
            if expires {
                *now.lock().unwrap() = deadline;
            }
            fixture.notify_config("gemini-pro", Some("low"));

            let result = writer.join().unwrap();
            if expires {
                assert!(format!("{:#}", result.unwrap_err()).contains("reached its deadline"));
                assert!(!budget.publication_admitted());
            } else {
                result.unwrap();
                assert!(budget.publication_admitted());
            }
        });
        let reasoning = fixture.session().gemini_reasoning;
        // A live observation belongs to the runtime even if it arrives as the
        // refresh expires. No later refresh or prompt should be needed.
        assert_eq!(reasoning.current.as_deref(), Some("low"));
        assert!(!reasoning.options.is_empty());
        assert!(fixture.durable_id().is_none());
        assert!(fixture.pending.lock().unwrap().is_empty());
    }
}

#[test]
fn gemini_reasoning_first_effort_only_notification_initializes_scoped_catalog() {
    for continuing in [false, true] {
        let fixture = GeminiConfigFixture::with_model("high", "default");
        if continuing {
            fixture
                .state
                .set_external_session_id(&fixture.session_id, "agy-conversation".to_owned())
                .unwrap();
            update_acp_runtime_capabilities(
                &fixture.runtime,
                &json!({"agentCapabilities":{"loadSession":true}}),
            );
        }
        let fixed = |effort| {
            let mut config = gemini_reasoning_fixture("fixed-model", Some(effort));
            config["configOptions"].as_array_mut().unwrap().remove(0);
            config
        };
        let notify = |external_id, effort| {
            let mut update = fixed(effort);
            update["sessionUpdate"] = json!("config_option_update");
            fixture.read(json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":external_id,"update":update
            }}));
        };
        fixture
            .refresh("default", |request| {
                if continuing {
                    assert_eq!(request["method"], "session/load");
                } else {
                    assert_eq!(request["method"], "session/new");
                    fixture.reply(request, json!({"sessionId":"agy-conversation"}));
                }
                notify("another-conversation", "high");
                assert!(fixture.runtime.lock().unwrap().gemini_config.is_none());
                notify("agy-conversation", "low");
                if continuing {
                    fixture.reply(request, json!({}));
                }
            })
            .unwrap();
        assert_eq!(
            fixture.session().gemini_reasoning.current.as_deref(),
            Some("low")
        );
        fixture
            .update_settings(json!({"geminiEffort":"high"}))
            .unwrap();
        let mut methods = Vec::new();
        fixture
            .prompt("default", |request| {
                let method = request["method"].as_str().unwrap();
                methods.push(method.to_owned());
                match method {
                    "session/set_config_option" => {
                        assert_eq!(request["params"]["value"], "high");
                        fixture.reply(request, fixed("high"));
                    }
                    "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                    _ => panic!("unexpected request: {request}"),
                }
            })
            .unwrap();
        assert_eq!(methods, ["session/set_config_option", "session/prompt"]);
    }
}

#[test]
fn gemini_reasoning_delayed_refresh_cannot_write_over_a_newer_prompt() {
    let fixture = GeminiConfigFixture::new("auto");
    fixture.configure("gemini-pro", |request| {
        assert_eq!(request["method"], "session/new");
        fixture.reply(request, gemini_reasoning_fixture("gemini-pro", Some("low")));
    });
    let delayed_refresh = fixture.command("gemini-pro");
    fixture
        .update_settings(json!({"model":"gemini-flash"}))
        .unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.session_mut_by_index(index).unwrap().session.status = SessionStatus::Active;
    }
    let mut prompt_request = None;
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
    handle_acp_prompt_command(
        &mut GeminiConfigWriter {
            frame: Vec::new(),
            on_request: |request: &Value| match request["method"].as_str().unwrap() {
                "session/set_config_option" => {
                    assert_eq!(request["params"]["value"], "gemini-flash");
                    fixture.reply(
                        request,
                        gemini_reasoning_fixture("gemini-flash", Some("low")),
                    );
                }
                "session/prompt" => prompt_request = Some(request.clone()),
                method => panic!("unexpected request: {method}"),
            },
        },
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        &fixture.handle.turn_lifecycle,
        &token,
        None,
        AcpAgent::Gemini,
        fixture.command("gemini-flash"),
    )
    .unwrap();
    let prompt_request = prompt_request.expect("newer prompt reached the provider before refresh");
    let (response_tx, response_rx) = mpsc::channel();
    let refresh_result = handle_acp_session_config_refresh_for_runtime(
        &mut GeminiConfigWriter {
            frame: Vec::new(),
            on_request: |request: &Value| {
                panic!("stale refresh wrote to an active runtime: {request}");
            },
        },
        &fixture.pending,
        &fixture.state,
        &fixture.session_id,
        &fixture.runtime,
        &token,
        None,
        AcpAgent::Gemini,
        delayed_refresh,
        response_tx,
    );
    let prompt_was_active = *fixture.handle.turn_lifecycle.0.lock().unwrap();
    fixture.reply(&prompt_request, json!({"stopReason":"end_turn"}));
    assert!(wait_for_acp_turn_settle(
        &fixture.handle.turn_lifecycle,
        crate::TEST_PHASE_DEADLOCK_GUARD
    ));
    assert!(
        refresh_result.is_ok(),
        "refresh deferral must not exit the writer"
    );
    assert!(matches!(
        response_rx.try_recv().unwrap(),
        Err(AcpConfigRefreshError::Deferred)
    ));
    assert!(prompt_was_active);
    assert_eq!(fixture.session().model, "gemini-flash");
}

#[test]
fn gemini_reasoning_preference_persists_and_only_applies_to_new_gemini_sessions() {
    let state = test_app_state();
    let create = |agent| {
        state
            .create_session_with_agent_setup_validator(
                serde_json::from_value(json!({"agent": agent})).unwrap(),
                |_, _| Ok(()),
            )
            .unwrap()
            .session
    };
    let earlier = create("Gemini");
    state
        .update_app_settings(
            serde_json::from_value(json!({
                "defaultGeminiEffort": "high", "defaultCodexReasoningEffort": "low"
            }))
            .unwrap(),
        )
        .unwrap();
    let later = create("Gemini");
    let codex = create("Codex");
    let forwarded = state
        .create_session_with_agent_setup_validator(
            serde_json::from_value(json!({"agent": "Gemini", "geminiInheritedEffort": "low"}))
                .unwrap(),
            |_, _| Ok(()),
        )
        .unwrap();
    assert_eq!(
        forwarded.session.gemini_reasoning.inherited.as_deref(),
        Some("low")
    );
    state
        .observe_gemini_acp_config(
            &later.id,
            None,
            Some(&later.model),
            &gemini_reasoning_fixture(&later.model, Some("high")),
            true,
            &AcpRuntimeState::default(),
        )
        .unwrap();
    state
        .update_session_settings(
            &later.id,
            serde_json::from_value(json!({"geminiEffort": "low"})).unwrap(),
        )
        .unwrap();
    let tracker = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(tracker.preferences.default_gemini_effort, "high");
    assert_eq!(
        tracker.preferences.default_codex_reasoning_effort,
        CodexReasoningEffort::Low
    );
    assert!(
        state
            .get_session(&earlier.id)
            .unwrap()
            .session
            .gemini_reasoning
            .requested
            .is_none()
    );
    assert_eq!(later.gemini_reasoning.inherited.as_deref(), Some("high"));
    let restored = &tracker.sessions[tracker.find_session_index(&later.id).unwrap()];
    assert!(matches!(&restored.runtime, SessionRuntime::None));
    assert!(restored.session.model_options.is_empty());
    assert_eq!(
        restored.session.gemini_reasoning,
        GeminiReasoning {
            requested: Some("low".to_owned()),
            inherited: Some("high".to_owned()),
            ..GeminiReasoning::default()
        }
    );
    assert!(codex.gemini_reasoning.is_empty());
    assert_eq!(codex.reasoning_effort, Some(CodexReasoningEffort::Low));
    assert!(
        state
            .update_session_settings(
                &codex.id,
                serde_json::from_value(json!({"geminiEffort": "auto"})).unwrap()
            )
            .is_err()
    );
}

#[test]
fn gemini_save_conversation_fast_paths_unchanged_already_durable_row_without_fencing_persist_tx() {
    let mut fixture = gemini_fixture_with_bound_conversation();
    fixture
        .refresh("gemini-flash", |request| {
            assert_eq!(request["params"]["value"], "gemini-flash");
            fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
        })
        .unwrap();

    // Stall the background persistence worker completely: nothing drains `rx`.
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());

    // An unchanged, already-durable row must return immediately without
    // enqueuing a PersistFence onto `persist_tx`, even with a zero timeout.
    let saved = fixture
        .state
        .save_gemini_conversation(
            &fixture.session_id,
            &token,
            "agy-conversation",
            true,
            None,
            None,
            Duration::ZERO,
        )
        .unwrap()
        .expect("bound Gemini conversation should resolve");
    assert!(saved.model_override_applied);
    assert!(
        matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "unchanged already-durable row must not enqueue a fence on persist_tx"
    );

    // Reloading from SQLite at boot must also establish the durable witness so
    // the first steady-state turn after restart does not block on `persist_tx`.
    let loaded = load_state(&fixture.state.persistence_path)
        .unwrap()
        .unwrap();
    let index = loaded.find_session_index(&fixture.session_id).unwrap();
    assert!(
        loaded.sessions[index].gemini_conversation_is_durable("agy-conversation", &saved),
        "SQLite-loaded Gemini row should start with a durable witness"
    );
}

#[test]
fn gemini_save_conversation_still_fences_aba_transition_when_sqlite_has_old_matching_row() {
    let mut fixture = GeminiConfigFixture::new("auto");
    // Choose a scripted budget clock before any Gemini persistence call so the
    // fence wait is completely event-driven with no wall-clock dependency.
    fixture.state.select_test_scripted_engram_budget_clock();
    fixture
        .prompt_until_settled("gemini-pro", |request| {
            match request["method"].as_str().unwrap() {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None))
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            }
        })
        .unwrap();
    fixture
        .update_settings(json!({"model":"gemini-flash"}))
        .unwrap();
    fixture
        .refresh("gemini-flash", |request| {
            assert_eq!(request["params"]["value"], "gemini-flash");
            fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
        })
        .unwrap();
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
    let state_a = fixture
        .state
        .gemini_conversation(&fixture.session_id, "agy-conversation")
        .expect("bound Gemini conversation");
    assert!(state_a.model_override_applied);

    // Drive the persistence worker explicitly so we can interleave A -> B -> A
    // while the intermediate B delta is still in flight.
    let (tx, rx) = mpsc::channel();
    let wake_tx = tx.clone();
    fixture.state.persist_tx = tx;

    // A -> B: record a confirmed reset (clears model_override_applied in memory).
    fixture
        .state
        .save_confirmed_gemini_reset(
            &fixture.session_id,
            &token,
            &state_a,
            GeminiResetConfirmation {
                selection: "default".into(),
                resolved_model: "gemini-pro".into(),
            },
            None,
        )
        .unwrap();
    let delta_b = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);

    // B -> A: a contradictory catalog revokes the reset back to A in memory,
    // while SQLite still holds the old A row and `delta_b` has not committed yet.
    let revoked = fixture
        .state
        .observe_gemini_conversation_model(
            &fixture.session_id,
            &token,
            "agy-conversation",
            &GeminiObservedModels::One("gemini-flash".into()),
        )
        .unwrap()
        .expect("revoked Gemini conversation");
    assert_eq!(revoked, state_a);

    let reader = open_sqlite_state_read_connection(&fixture.state.persistence_path).unwrap();
    assert!(
        PersistFenceTarget::GeminiConversation {
            session_id: fixture.session_id.clone(),
            expected: state_a.clone(),
        }
        .is_already_durable(&reader)
        .unwrap(),
        "precondition: SQLite still contains the stale A row before delta_b commits"
    );

    enum AbaEvent {
        Fence(Box<PersistFence>),
        Completed(Result<Option<GeminiConversationState>>),
    }

    let (event_tx, event_rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let fence_tx = event_tx.clone();
        scope.spawn(move || {
            for request in rx {
                match request {
                    PersistRequest::Fence(fence)
                        if matches!(
                            fence.target,
                            PersistFenceTarget::GeminiConversation { .. }
                        ) =>
                    {
                        let _ = fence_tx.send(AbaEvent::Fence(fence));
                        break;
                    }
                    PersistRequest::Shutdown => break,
                    PersistRequest::Delta | PersistRequest::Fence(_) => {}
                }
            }
        });
        let done_tx = event_tx;
        let state = &fixture.state;
        let session_id = fixture.session_id.as_str();
        let token = &token;
        scope.spawn(move || {
            let result = state.save_gemini_conversation(
                session_id,
                token,
                "agy-conversation",
                true,
                None,
                None,
                SQLITE_BUSY_TIMEOUT,
            );
            let _ = done_tx.send(AbaEvent::Completed(result));
            let _ = wake_tx.send(PersistRequest::Shutdown);
        });

        // Must NOT fast-path: an early completion reports the missing fence directly.
        let fence = match event_rx.recv().unwrap() {
            AbaEvent::Fence(fence) => fence,
            AbaEvent::Completed(result) => {
                panic!("ABA transition fast-pathed without fencing: {result:?}");
            }
        };
        let path = &fixture.state.persistence_path;
        let db = open_sqlite_state_connection(path).unwrap();
        let mut cache =
            SqlitePersistConnectionCache::from_validated_connection(Some((path.to_path_buf(), db)));
        let mut batch = PersistFenceBatch::default();
        batch.accept(PersistRequest::Fence(fence));

        // Commit in-flight `delta_b`: writes B to SQLite; fence must stay pending.
        persist_delta_with_fences(&mut cache, path, &delta_b, &mut batch).unwrap();
        assert!(
            batch.has_pending(),
            "committing intermediate B delta must not acknowledge A fence"
        );

        // Next tick commits A: fence acknowledges and `save_gemini_conversation` finishes.
        let delta_a = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
        persist_delta_with_fences(&mut cache, path, &delta_a, &mut batch).unwrap();
        assert!(!batch.has_pending());

        let saved = match event_rx.recv().unwrap() {
            AbaEvent::Completed(result) => result.unwrap().unwrap(),
            AbaEvent::Fence(_) => panic!("unexpected second Gemini conversation fence"),
        };
        assert_eq!(saved, state_a);
    });

    assert!(
        PersistFenceTarget::GeminiConversation {
            session_id: fixture.session_id.clone(),
            expected: state_a,
        }
        .is_already_durable(&reader)
        .unwrap()
    );
}

#[test]
fn record_persisted_gemini_conversations_only_marks_committed_sessions_durable() {
    let mut fixture = GeminiConfigFixture::new("auto");
    fixture.state.select_test_scripted_engram_budget_clock();
    fixture
        .prompt_until_settled("gemini-pro", |request| {
            match request["method"].as_str().unwrap() {
                "session/new" => {
                    fixture.reply(request, gemini_reasoning_fixture("gemini-pro", None))
                }
                "session/prompt" => fixture.reply(request, json!({"stopReason":"end_turn"})),
                method => panic!("unexpected request: {method}"),
            }
        })
        .unwrap();
    fixture
        .update_settings(json!({"model":"gemini-flash"}))
        .unwrap();
    fixture
        .refresh("gemini-flash", |request| {
            assert_eq!(request["params"]["value"], "gemini-flash");
            fixture.reply(request, gemini_reasoning_fixture("gemini-flash", None));
        })
        .unwrap();
    let token = RuntimeToken::Acp(fixture.handle.runtime_id.clone());
    let state_a = fixture
        .state
        .gemini_conversation(&fixture.session_id, "agy-conversation")
        .expect("bound Gemini conversation");

    // Mark the Gemini row dirty and add an unrelated non-Gemini session so one
    // delta carries both a Gemini snapshot and a non-Gemini snapshot.
    let unrelated_id = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        inner.sessions[index].mark_gemini_conversation_dirty();
        inner.stamp_session_at_index(index);
        let workdir = inner.sessions[index].session.workdir.clone();
        let unrelated = inner.create_session(
            Agent::Codex,
            Some("Unrelated Codex".into()),
            workdir,
            None,
            None,
        );
        unrelated.session.id
    };
    let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);

    // If only the unrelated non-Gemini session committed (the Gemini row was
    // rejected/quarantined and omitted from `persisted_session_ids`), the
    // Gemini session must NOT gain a durable witness.
    record_persisted_gemini_conversations(&fixture.state.inner, &delta, &[unrelated_id.clone()]);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.session_id).unwrap();
        assert!(
            !inner.sessions[index].gemini_conversation_is_durable("agy-conversation", &state_a),
            "rejected Gemini session must not be marked durable"
        );
    }

    // With a stalled persist worker, a rejected Gemini row still enqueues a fence.
    let (tx, rx) = mpsc::channel();
    let wake_tx = tx.clone();
    fixture.state.persist_tx = tx;
    std::thread::scope(|scope| {
        let save = scope.spawn(|| {
            let result = fixture.state.save_gemini_conversation(
                &fixture.session_id,
                &token,
                "agy-conversation",
                true,
                None,
                None,
                SQLITE_BUSY_TIMEOUT,
            );
            let _ = wake_tx.send(PersistRequest::Shutdown);
            result
        });
        let fence = loop {
            match rx.recv().unwrap() {
                PersistRequest::Fence(fence)
                    if matches!(fence.target, PersistFenceTarget::GeminiConversation { .. }) =>
                {
                    break fence;
                }
                PersistRequest::Shutdown => {
                    panic!("rejected Gemini row fast-pathed without fencing");
                }
                PersistRequest::Delta | PersistRequest::Fence(_) => {}
            }
        };
        fence.finish(Err(PersistFenceError::WorkerStopped));
        assert!(save.join().unwrap().is_err());
        assert!(matches!(rx.recv(), Ok(PersistRequest::Shutdown)));
    });

    // Once the delta commits the Gemini session id, the witness is recorded and
    // `save_gemini_conversation` fast-paths without touching the stalled worker.
    record_persisted_gemini_conversations(
        &fixture.state.inner,
        &delta,
        &[unrelated_id, fixture.session_id.clone()],
    );
    let saved = fixture
        .state
        .save_gemini_conversation(
            &fixture.session_id,
            &token,
            "agy-conversation",
            true,
            None,
            None,
            Duration::ZERO,
        )
        .unwrap()
        .expect("committed Gemini row should fast-path");
    assert_eq!(saved, state_a);
    assert!(
        matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "committed Gemini row must not enqueue a fence on persist_tx"
    );
}
