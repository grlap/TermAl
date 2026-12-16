// acp + codex agents speak json-rpc over stdio; TermAl's runtime thread writes
// each outbound request with a monotonic id and parks a reply channel in the
// per-agent `PendingRequestMap` keyed by that id. when a response frame
// arrives on stdout, the reader looks up the id and signals the waiter via
// the stashed `Sender`, which wakes the caller blocked on `recv`.
// two wait flavors live side by side: `wait_*_without_timeout` blocks
// indefinitely and is used for operations that can legitimately take seconds
// (e.g. claude-code session init), while the timed variant arms a deadline
// and removes the pending entry on expiry so a late response cannot leak a
// dangling sender. json-rpc-level failures (method rejected, bad params) are
// distinct from transport failures: the wait helpers preserve the original
// `JsonRpc(code, message)` shape so callers can inspect it. when the agent
// process exits mid-request, `fail_pending_*_requests` drains the map and
// releases every waiter with a `Transport` error so nobody parks forever.
// the writer loop must also stay responsive to approvals + notifications
// while a prompt request is still pending. production surfaces exercised:
// `AcpPendingRequestMap`, `CodexPendingRequestMap`, `wait_acp_*_response`,
// `wait_codex_*_response`, `fail_pending_acp_requests`,
// `fail_pending_codex_requests`.

use super::*;

#[test]
fn acp_dispatch_publishes_queued_turn_before_writer_consumption() {
    let state = test_app_state();
    let session = test_session_id(&state, Agent::Cursor);
    let (runtime, input_rx) = test_acp_runtime_handle(AcpAgent::Cursor, "queued-acp-runtime");
    let turn_lifecycle = runtime.turn_lifecycle.clone();
    let dispatch = {
        let mut inner = state.inner.lock().unwrap();
        let message = inner.next_message_id();
        let record = inner.session_mut(&session).unwrap();
        record.runtime = SessionRuntime::Acp(runtime);
        record.session.status = SessionStatus::Idle;
        let started = state
            .start_turn_on_record(
                record,
                message,
                "queued before stop".into(),
                Vec::new(),
                None,
                None,
                None,
                false,
            )
            .unwrap();
        state.commit_locked(&mut inner).unwrap();
        started.dispatch
    };
    deliver_turn_dispatch(&state, dispatch)
        .expect("live ACP writer channel should accept the prompt");

    assert!(
        *turn_lifecycle
            .0
            .lock()
            .expect("ACP turn lifecycle mutex poisoned"),
        "stop must observe a queued/starting prompt before the writer consumes it"
    );
    assert!(
        matches!(input_rx.try_recv().unwrap(), AcpRuntimeCommand::Prompt(command)
        if command.prompt.ends_with("queued before stop"))
    );
    assert!(input_rx.try_recv().is_err());
}

// pins the untimed ACP waiter: after the request id is written and parked in
// the pending map, the caller blocks until a late response lands on the
// stashed sender, then returns the raw result value and drains the entry.
// guards against regressions that would short-circuit the wait or leak the
// pending entry after the late reply is delivered.
#[test]
fn acp_json_rpc_request_without_timeout_waits_for_late_response() {
    let pending_requests: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let (result_tx, result_rx) = mpsc::channel();
    let request_pending_requests = pending_requests.clone();

    std::thread::spawn(move || {
        let mut writer = Vec::new();
        let result = send_acp_json_rpc_request_without_timeout(
            &mut writer,
            &request_pending_requests,
            "session/prompt",
            json!({
                "sessionId": "cursor-session-1",
                "prompt": [],
            }),
            AcpAgent::Cursor,
        )
        .expect("prompt request should resolve once a response arrives");
        result_tx
            .send((
                String::from_utf8(writer).expect("request payload should be UTF-8"),
                result,
            ))
            .unwrap();
    });

    let (request_id, sender) = take_pending_acp_request(&pending_requests);

    sender.send(Ok(json!({ "ok": true }))).unwrap();

    let (written, result) = recv_within_guard(
        &result_rx,
        "late ACP response should unblock the prompt request",
    )
    .expect("late ACP response should unblock the prompt request");
    assert!(written.contains("\"method\":\"session/prompt\""));
    assert!(written.contains(&format!("\"id\":\"{request_id}\"")));
    assert_eq!(result, json!({ "ok": true }));
    assert!(
        pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned")
            .is_empty()
    );
}

// pins the codex mirror of the untimed waiter: a queued `turn/start` request
// parks in the codex pending map and only unblocks once a late ok-response
// arrives, after which the entry is removed.
// guards against codex-specific drift from the ACP contract — both agents
// must share the same "wait forever for slow replies" semantics.
#[test]
fn codex_json_rpc_request_without_timeout_waits_for_late_response() {
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let (result_tx, result_rx) = mpsc::channel();
    let request_pending_requests = pending_requests.clone();

    std::thread::spawn(move || {
        let mut writer = Vec::new();
        let result = send_codex_json_rpc_request_without_timeout(
            &mut writer,
            &request_pending_requests,
            "turn/start",
            json!({
                "threadId": "thread-1",
            }),
        )
        .expect("Codex request should resolve once a response arrives");
        result_tx
            .send((
                String::from_utf8(writer).expect("request payload should be UTF-8"),
                result,
            ))
            .unwrap();
    });

    let (request_id, sender) = take_pending_codex_request(&pending_requests);

    sender.send(Ok(json!({ "ok": true }))).unwrap();

    let (written, result) =
        recv_within_guard(&result_rx, "late Codex response should unblock the request")
            .expect("late Codex response should unblock the request");
    assert!(written.contains("\"method\":\"turn/start\""));
    assert!(written.contains(&format!("\"id\":\"{request_id}\"")));
    assert_eq!(result, json!({ "ok": true }));
    assert!(
        pending_requests
            .lock()
            .expect("Codex pending requests mutex poisoned")
            .is_empty()
    );
}

// pins error-shape preservation: when the response channel delivers a
// `CodexResponseError::JsonRpc(message)`, the untimed waiter surfaces that
// same variant rather than flattening it into a transport or string error.
// guards against callers losing the ability to distinguish a method-level
// rejection from a dropped connection when inspecting the result.
#[test]
fn codex_json_rpc_request_without_timeout_preserves_json_rpc_errors() {
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let (result_tx, result_rx) = mpsc::channel();
    let request_pending_requests = pending_requests.clone();

    std::thread::spawn(move || {
        let mut writer = Vec::new();
        let result = send_codex_json_rpc_request_without_timeout(
            &mut writer,
            &request_pending_requests,
            "turn/start",
            json!({
                "threadId": "thread-1",
            }),
        );
        result_tx.send(result).unwrap();
    });

    let (request_id, sender) = take_pending_codex_request(&pending_requests);

    assert!(!request_id.is_empty());
    sender
        .send(Err(CodexResponseError::JsonRpc(
            "thread/start rejected the request".to_owned(),
        )))
        .unwrap();

    assert_eq!(
        recv_within_guard(&result_rx, "result_rx publication").unwrap(),
        Err(CodexResponseError::JsonRpc(
            "thread/start rejected the request".to_owned(),
        ))
    );
    assert!(
        pending_requests
            .lock()
            .expect("Codex pending requests mutex poisoned")
            .is_empty()
    );
}

// pins the timed waiter's cleanup invariant: when the 10ms deadline elapses
// with no response, the helper returns `Timeout` AND removes the pending
// entry so a subsequent late reply cannot hit a dangling sender.
// guards against a leak where an expired waiter leaves its id + channel in
// the map, growing the map unbounded across retried calls.
#[test]
fn codex_json_rpc_response_wait_timeout_clears_pending_request() {
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let mut writer = Vec::new();

    let pending_request = start_codex_json_rpc_request(
        &mut writer,
        &pending_requests,
        "turn/start",
        json!({
            "threadId": "thread-1",
        }),
    )
    .expect("Codex request should be queued");

    let result = wait_for_codex_json_rpc_response(
        &pending_requests,
        pending_request,
        "turn/start",
        Some(Duration::from_millis(10)),
    );

    assert!(matches!(
        result,
        Err(CodexResponseError::Timeout(detail))
            if detail.contains("timed out waiting for Codex app-server response to `turn/start`")
    ));
    assert!(
        pending_requests
            .lock()
            .expect("Codex pending requests mutex poisoned")
            .is_empty()
    );
}

// pins the ACP mirror of the timed waiter's cleanup invariant, the branch the
// initialize handshake deadline takes: an expired wait returns a transport
// "timed out" error AND removes the pending entry. A zero deadline with the
// sender still parked expires at once, so the test waits on no clock.
#[test]
fn acp_json_rpc_response_wait_timeout_clears_pending_request() {
    let pending_requests: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let mut writer = Vec::new();

    let pending_request = start_acp_json_rpc_request(
        &mut writer,
        &pending_requests,
        "initialize",
        json!({ "protocolVersion": 1 }),
        AcpAgent::Kimi,
    )
    .expect("ACP request should be queued");
    assert_eq!(
        pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned")
            .len(),
        1,
        "the request's sender stays parked while it is awaited"
    );

    let err = wait_for_acp_json_rpc_response(
        &pending_requests,
        pending_request,
        "initialize",
        Some(Duration::ZERO),
        AcpAgent::Kimi,
    )
    .expect_err("an unanswered request expires at its deadline");

    assert!(acp_error_is_transport_failure(&err), "{err:#}");
    let expected = format!(
        "timed out waiting for {} ACP response to `initialize`",
        AcpAgent::Kimi.label()
    );
    assert!(
        matches!(
            err.downcast_ref::<AcpResponseError>(),
            Some(AcpResponseError::Transport(detail)) if detail.starts_with(&expected)
        ),
        "{err:#}"
    );
    assert!(
        String::from_utf8(writer)
            .expect("request payload should be UTF-8")
            .contains("\"method\":\"initialize\"")
    );
    assert!(
        pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned")
            .is_empty(),
        "an expired wait must not leave its sender behind"
    );
}

// pins writer-loop responsiveness: while a `session/prompt` request is
// parked in the pending map, the runtime writer still drains and writes
// subsequent queued messages (approval responses, notifications) rather
// than serializing everything behind the in-flight prompt.
// guards against a regression where the writer would block on the prompt's
// response and stall approvals the user needs to send to unblock it.
#[test]
fn acp_prompt_command_keeps_writer_loop_responsive_while_waiting_for_response() {
    let state = test_app_state();
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Cursor),
            name: Some("Cursor Prompt Loop".to_owned()),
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
        .unwrap();
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        current_session_id: Some("cursor-session-1".to_owned()),
        capabilities: Some(AcpCapabilities {
            supports_session_load: Some(true),
            supports_session_resume: None,
        }),
        ..AcpRuntimeState::default()
    }));
    let turn_lifecycle: AcpTurnLifecycle = Arc::new((Mutex::new(false), Condvar::new()));
    let writer = SharedBufferWriter::default();
    let thread_writer = writer.clone();
    let thread_pending_requests = pending_requests.clone();
    let thread_runtime_state = runtime_state.clone();
    let thread_turn_lifecycle = turn_lifecycle.clone();
    let thread_state = state.clone();
    let thread_session_id = created.session_id.clone();
    let runtime_token = RuntimeToken::Acp("cursor-runtime-1".to_owned());
    let (input_tx, input_rx) = mpsc::channel();

    let writer_thread = std::thread::spawn(move || {
        let mut stdin = thread_writer;
        // The fixture publishes exactly a prompt and an approval response;
        // scheduler idleness is not a writer shutdown signal. Return the
        // receiver so the join handle retains it through prompt settlement.
        for _ in 0..2 {
            let command = phase_sync::receive(&input_rx, "ACP prompt-loop command");
            match command {
                AcpRuntimeCommand::Prompt(prompt) => handle_acp_prompt_command(
                    &mut stdin,
                    &thread_pending_requests,
                    &thread_state,
                    &thread_session_id,
                    &thread_runtime_state,
                    &thread_turn_lifecycle,
                    &runtime_token,
                    None,
                    AcpAgent::Cursor,
                    prompt,
                )
                .unwrap(),
                AcpRuntimeCommand::JsonRpcMessage(message) => {
                    write_acp_json_rpc_message(&mut stdin, &message, AcpAgent::Cursor).unwrap();
                }
                AcpRuntimeCommand::Cancel => {
                    panic!("unexpected cancellation in prompt loop test");
                }
                AcpRuntimeCommand::RefreshSessionConfig { .. } => {
                    panic!("unexpected config refresh in prompt loop test");
                }
                AcpRuntimeCommand::ApplyOpenCodeConfig { .. } => {
                    panic!("unexpected OpenCode config update in Cursor prompt loop test");
                }
                AcpRuntimeCommand::ReconcileOpenCodeConfig { .. } => {
                    panic!("unexpected OpenCode reconciliation in Cursor prompt loop test");
                }
            }
        }
        input_rx
    });

    input_tx
        .send(AcpRuntimeCommand::Prompt(AcpPromptCommand {
            cwd: state.default_workdir.clone(),
            cursor_mode: Some(CursorMode::Ask),
            model: "auto".to_owned(),
            opencode_effort: None,
            opencode_mode: None,
            prompt: "review-code".to_owned(),
            resume_session_id: Some("cursor-session-1".to_owned()),
        }))
        .unwrap();

    let deadline = phase_sync::PollGuard::new();
    loop {
        if pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned")
            .len()
            == 1
        {
            break;
        }
        deadline.wait(format_args!(
            "prompt request should stay pending while waiting for a response"
        ));
    }

    input_tx
        .send(AcpRuntimeCommand::JsonRpcMessage(
            json_rpc_result_response_message(
                "approval-1".to_owned(),
                json!({
                    "outcome": {
                        "outcome": "selected",
                        "optionId": "allow-once",
                    }
                }),
            ),
        ))
        .unwrap();

    let deadline = phase_sync::PollGuard::new();
    loop {
        let written = writer.contents();
        if written.contains("\"method\":\"session/prompt\"")
            && written.contains("\"id\":\"approval-1\"")
            && written.contains("\"jsonrpc\":\"2.0\"")
        {
            break;
        }
        deadline.wait(format_args!(
            "writer loop should remain able to write approval responses while prompt is pending"
        ));
    }

    let sender = {
        let mut locked = pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned");
        let request_id = locked
            .keys()
            .next()
            .cloned()
            .expect("prompt request id should exist");
        locked
            .remove(&request_id)
            .expect("prompt request sender should still be pending")
            .sender
    };
    assert!(*turn_lifecycle.0.lock().unwrap());
    sender.send(Ok(json!({ "ok": true }))).unwrap();
    {
        let (lock, settled) = &*turn_lifecycle;
        let (active, _) = settled
            .wait_timeout_while(lock.lock().unwrap(), phase_sync::DEADLOCK_GUARD, |active| {
                *active
            })
            .unwrap();
        assert!(
            !*active,
            "ACP prompt response did not settle the active turn"
        );
    }

    let input_rx = writer_thread.join().unwrap();
    assert!(
        matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "ACP prompt-loop fixture received an extra command after prompt and approval reply"
    );
    drop(input_tx);
}

// pins the ACP exit-path cleanup: `fail_pending_acp_requests` drains every
// entry in the map and delivers `Transport(detail)` to each sender so no
// waiter parks forever after the runtime exits.
// guards against leaking waiters that would hang the UI indefinitely if
// the cursor/claude agent process dies mid-request.
#[test]
fn fail_pending_acp_requests_releases_waiters() {
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let (tx, rx) = mpsc::channel::<std::result::Result<Value, AcpResponseError>>();

    pending_requests
        .lock()
        .expect("ACP pending requests mutex poisoned")
        .insert(
            "req-1".to_owned(),
            AcpPendingResponder {
                is_prompt: false,
                sender: tx,
                gemini_config_reply: None,
            },
        );

    fail_pending_acp_requests(&pending_requests, "Cursor ACP runtime exited.");

    assert!(
        pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned")
            .is_empty()
    );
    assert_eq!(
        recv_within_guard(&rx, "rx publication").unwrap(),
        Err(AcpResponseError::Transport(
            "Cursor ACP runtime exited.".to_owned()
        ))
    );
}

// pins the codex mirror: `fail_pending_codex_requests` drains the shared
// app-server's pending map and releases each waiter with the transport
// detail when the codex app-server exits mid-request.
// guards against divergence from the ACP path — codex requests must also
// be rescued on process exit so the shared app-server never orphans them.
#[test]
fn fail_pending_codex_requests_releases_waiters() {
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let (tx, rx) = mpsc::channel::<std::result::Result<Value, CodexResponseError>>();

    pending_requests
        .lock()
        .expect("Codex pending requests mutex poisoned")
        .insert("req-1".to_owned(), tx);

    fail_pending_codex_requests(
        &pending_requests,
        "shared Codex app-server exited while waiting for a pending response",
    );

    assert!(
        pending_requests
            .lock()
            .expect("Codex pending requests mutex poisoned")
            .is_empty()
    );
    assert_eq!(
        recv_within_guard(&rx, "rx publication").unwrap(),
        Err(CodexResponseError::Transport(
            "shared Codex app-server exited while waiting for a pending response".to_owned()
        ))
    );
}
