// Regression tests for Codex per-turn prompt-cache / token-usage telemetry.
// Production surfaces: `src/codex_token_usage.rs`, `src/codex_events.rs`,
// `src/codex_terminal_ownership.rs`, `src/codex.rs`, and
// `GET /api/diagnostics/codex-token-usage` in `src/main.rs`.

use super::*;

struct CodexTokenUsageHarness {
    state: AppState,
    session_id: String,
    runtime_id: String,
    sessions: SharedCodexSessionMap,
    thread_sessions: SharedCodexThreadMap,
    pending_requests: CodexPendingRequestMap,
    input_tx: mpsc::Sender<CodexRuntimeCommand>,
    _input_rx: mpsc::Receiver<CodexRuntimeCommand>,
}

impl CodexTokenUsageHarness {
    fn new(runtime_id: &str) -> Self {
        let state = test_app_state();
        let session_id = test_session_id(&state, Agent::Codex);
        let (runtime, input_rx) = test_codex_runtime_handle(runtime_id);
        let input_tx = runtime.input_tx.clone();
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
        }
        Self {
            state,
            session_id,
            runtime_id: runtime_id.to_owned(),
            sessions: SharedCodexSessions::new(),
            thread_sessions: Arc::new(Mutex::new(HashMap::new())),
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            input_tx,
            _input_rx: input_rx,
        }
    }

    fn bind_thread(&self, thread_id: &str) {
        self.thread_sessions
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), self.session_id.clone());
        let mut sessions = self.sessions.lock().unwrap();
        let entry = sessions.entry(self.session_id.clone()).or_default();
        entry.thread_id = Some(thread_id.to_owned());
    }

    fn deliver(&self, message: Value) {
        handle_shared_codex_app_server_message(
            &message,
            &self.state,
            &self.runtime_id,
            &self.pending_requests,
            &self.sessions,
            &self.thread_sessions,
            &self.input_tx,
        )
        .expect("Codex app-server message should process cleanly");
    }
}

async fn get_diagnostics_json(state: AppState, uri: &str) -> (StatusCode, Value) {
    let response = app_router(state)
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice::<Value>(&body).expect("diagnostics response should be JSON");
    (status, json)
}

#[tokio::test]
async fn codex_token_usage_route_exposes_per_turn_last_counts_and_filters() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-per-turn");
    harness.bind_thread("thread-alpha");

    // Turn 1: thread totals are much larger than per-turn `last`.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-alpha", "turn": { "id": "turn-1" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-alpha",
            "turnId": "turn-1",
            "tokenUsage": {
                "total": {
                    "inputTokens": 99000,
                    "cachedInputTokens": 88000,
                    "outputTokens": 12000,
                    "reasoningOutputTokens": 4000,
                    "totalTokens": 111000
                },
                "last": {
                    "inputTokens": 3500,
                    "cachedInputTokens": 3000,
                    "cacheWriteInputTokens": 250,
                    "outputTokens": 500,
                    "reasoningOutputTokens": 100,
                    "totalTokens": 4000
                },
                "modelContextWindow": 200000
            }
        }
    }));
    harness.deliver(json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-alpha", "turn": { "id": "turn-1", "status": "completed" } }
    }));

    // Turn 2: cumulative thread totals grow, per-turn `last` reflects turn 2 only.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-alpha", "turn": { "id": "turn-2" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-alpha",
            "turnId": "turn-2",
            "tokenUsage": {
                "total": {
                    "inputTokens": 103200,
                    "cachedInputTokens": 91800,
                    "outputTokens": 12700,
                    "totalTokens": 115900
                },
                "last": {
                    "inputTokens": 4200,
                    "cachedInputTokens": 3800,
                    "outputTokens": 700,
                    "totalTokens": 4900
                },
                "modelContextWindow": 200000
            }
        }
    }));

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["limit"], CODEX_TOKEN_USAGE_DIAGNOSTICS_LIMIT);
    assert_eq!(payload["retainedTurns"], 2);
    assert_eq!(payload["evictedTurns"], 0);
    assert_eq!(payload["unmatchedEvents"], 0);
    assert_eq!(payload["malformedEvents"], 0);
    assert_eq!(payload["resetOnRestart"], true);

    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);

    assert_eq!(turns[0]["sessionId"], harness.session_id);
    assert_eq!(turns[0]["threadId"], "thread-alpha");
    assert_eq!(turns[0]["turnId"], "turn-1");
    assert_eq!(turns[0]["inputTokens"], 3500);
    assert_eq!(turns[0]["cachedInputTokens"], 3000);
    assert_eq!(turns[0]["cacheWriteInputTokens"], 250);
    assert_eq!(turns[0]["outputTokens"], 500);
    assert_eq!(turns[0]["reasoningOutputTokens"], 100);
    assert_eq!(turns[0]["totalTokens"], 4000);
    assert_eq!(turns[0]["modelContextWindow"], 200000);
    assert_eq!(turns[0]["updateCount"], 1);
    assert!(
        turns[0]["turnDurationMs"].is_u64(),
        "completed turn should carry a paired numeric turnDurationMs"
    );

    assert_eq!(turns[1]["sessionId"], harness.session_id);
    assert_eq!(turns[1]["turnId"], "turn-2");
    assert_eq!(turns[1]["inputTokens"], 4200);
    assert_eq!(turns[1]["cachedInputTokens"], 3800);
    assert_eq!(turns[1]["turnDurationMs"], Value::Null);

    // Filter by sessionId and turnId.
    let (status, filtered) = get_diagnostics_json(
        harness.state.clone(),
        &format!(
            "/api/diagnostics/codex-token-usage?sessionId={}&turnId=turn-2",
            harness.session_id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["retainedTurns"], 2);
    let filtered_turns = filtered["turns"].as_array().unwrap();
    assert_eq!(filtered_turns.len(), 1);
    assert_eq!(filtered_turns[0]["turnId"], "turn-2");

    // Empty or unknown query parameters are rejected with 400.
    let (status, _) = get_diagnostics_json(
        harness.state.clone(),
        "/api/diagnostics/codex-token-usage?sessionId=",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = get_diagnostics_json(
        harness.state.clone(),
        "/api/diagnostics/codex-token-usage?turnId=%20%20",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = get_diagnostics_json(
        harness.state.clone(),
        "/api/diagnostics/codex-token-usage?unknownParam=1",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn codex_token_usage_repeated_updates_do_not_double_count() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-repeat");
    harness.bind_thread("thread-repeat");

    for (input_tokens, cached_input_tokens, total_tokens) in
        [(1000, 800, 1200), (2500, 2000, 2900), (4000, 3600, 4500)]
    {
        harness.deliver(json!({
            "method": "thread/tokenUsage/updated",
            "params": {
                "threadId": "thread-repeat",
                "turnId": "turn-repeat",
                "tokenUsage": {
                    "total": { "inputTokens": 50000, "cachedInputTokens": 40000 },
                    "last": {
                        "inputTokens": input_tokens,
                        "cachedInputTokens": cached_input_tokens,
                        "totalTokens": total_tokens
                    }
                }
            }
        }));
    }

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["retainedTurns"], 1);
    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["turnId"], "turn-repeat");
    assert_eq!(turns[0]["inputTokens"], 4000);
    assert_eq!(turns[0]["cachedInputTokens"], 3600);
    assert_eq!(turns[0]["totalTokens"], 4500);
    assert_eq!(turns[0]["updateCount"], 3);
}

#[tokio::test]
async fn codex_token_usage_distinguishes_missing_cached_input_from_zero() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-zero-vs-null");
    harness.bind_thread("thread-cache-state");

    // Provider explicitly reports zero cached input tokens.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-cache-state",
            "turnId": "turn-zero",
            "tokenUsage": {
                "last": { "inputTokens": 1200, "cachedInputTokens": 0 }
            }
        }
    }));

    // Provider omits cachedInputTokens altogether.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-cache-state",
            "turnId": "turn-omitted",
            "tokenUsage": {
                "last": { "inputTokens": 1300 }
            }
        }
    }));

    // Provider sends explicit null for cachedInputTokens, after an earlier update
    // that had a cached value (ensuring stale cached counts do not linger).
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-cache-state",
            "turnId": "turn-null",
            "tokenUsage": {
                "last": { "inputTokens": 1400, "cachedInputTokens": 900 }
            }
        }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-cache-state",
            "turnId": "turn-null",
            "tokenUsage": {
                "last": { "inputTokens": 1500, "cachedInputTokens": null }
            }
        }
    }));

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3);

    assert_eq!(turns[0]["turnId"], "turn-zero");
    assert_eq!(turns[0].get("cachedInputTokens"), Some(&json!(0)));
    assert_ne!(turns[0].get("cachedInputTokens"), Some(&Value::Null));

    assert_eq!(turns[1]["turnId"], "turn-omitted");
    assert_eq!(turns[1].get("cachedInputTokens"), Some(&Value::Null));

    assert_eq!(turns[2]["turnId"], "turn-null");
    assert_eq!(turns[2]["inputTokens"], 1500);
    assert_eq!(turns[2].get("cachedInputTokens"), Some(&Value::Null));
    assert_eq!(turns[2]["updateCount"], 2);
}

#[tokio::test]
async fn codex_token_usage_rejects_total_only_and_malformed_payloads() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-malformed");
    harness.bind_thread("thread-malformed");

    // 1. Only thread cumulative `total` present (no `last`): must never fall back to `total`.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-malformed",
            "turnId": "turn-total-only",
            "tokenUsage": {
                "total": { "inputTokens": 50000, "cachedInputTokens": 45000 }
            }
        }
    }));

    // 2. Negative cachedInputTokens.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-malformed",
            "turnId": "turn-negative",
            "tokenUsage": {
                "last": { "inputTokens": 1000, "cachedInputTokens": -1 }
            }
        }
    }));

    // 3. Non-numeric inputTokens.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-malformed",
            "turnId": "turn-bad-type",
            "tokenUsage": {
                "last": { "inputTokens": "1000", "cachedInputTokens": 500 }
            }
        }
    }));

    // 4. Explicit blank turnId.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-malformed",
            "turnId": "   ",
            "tokenUsage": {
                "last": { "inputTokens": 1000, "cachedInputTokens": 500 }
            }
        }
    }));

    // 5. Explicit non-string turnId.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-malformed",
            "turnId": 42,
            "tokenUsage": {
                "last": { "inputTokens": 1000, "cachedInputTokens": 500 }
            }
        }
    }));

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["retainedTurns"], 0);
    assert_eq!(payload["malformedEvents"], 5);
    assert_eq!(payload["turns"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn codex_token_usage_idless_update_does_not_corrupt_successor_turn() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-idless-guard");
    harness.bind_thread("thread-successor");

    // Turn A starts, records usage, and completes.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-successor", "turn": { "id": "turn-a" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-successor",
            "turnId": "turn-a",
            "tokenUsage": { "last": { "inputTokens": 1500, "cachedInputTokens": 1000 } }
        }
    }));
    harness.deliver(json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-successor", "turn": { "id": "turn-a", "status": "completed" } }
    }));

    // Turn B starts and records its own counts.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-successor", "turn": { "id": "turn-b" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-successor",
            "turnId": "turn-b",
            "tokenUsage": { "last": { "inputTokens": 3000, "cachedInputTokens": 2700 } }
        }
    }));

    // Late ID-less and null-turnId notifications arrive on the same thread while
    // turn B is active: they must be counted as unmatched and never overwrite B.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-successor",
            "tokenUsage": { "last": { "inputTokens": 9999, "cachedInputTokens": 0 } }
        }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-successor",
            "turnId": null,
            "tokenUsage": { "last": { "inputTokens": 8888, "cachedInputTokens": 0 } }
        }
    }));

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["unmatchedEvents"], 2);
    assert_eq!(payload["malformedEvents"], 0);
    assert_eq!(payload["retainedTurns"], 2);

    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns[0]["turnId"], "turn-a");
    assert_eq!(turns[0]["inputTokens"], 1500);
    assert_eq!(turns[0]["cachedInputTokens"], 1000);
    assert_eq!(turns[1]["turnId"], "turn-b");
    assert_eq!(turns[1]["inputTokens"], 3000);
    assert_eq!(turns[1]["cachedInputTokens"], 2700);
    assert_eq!(turns[1]["updateCount"], 1);
}

#[tokio::test]
async fn codex_token_usage_handles_late_post_completion_and_threadless_turn_routing() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-late");
    harness.bind_thread("thread-late");

    // Drive real turn/started -> turn/completed events so the handler itself
    // populates `completed_turn_id` and caches the measured turn duration.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-late", "turn": { "id": "turn-grace" } }
    }));
    harness.deliver(json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-late", "turn": { "id": "turn-grace", "status": "completed" } }
    }));

    // Deliver a late usage update WITHOUT `threadId` using an alternate turn-id
    // location (`params.turn.id`) accepted by `shared_codex_event_turn_id`:
    // routing resolves the session via `completed_turn_id` and records under
    // `turn-grace` with the pending duration from `turn/completed`.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "turn": { "id": "turn-grace" },
            "tokenUsage": {
                "last": { "inputTokens": 2100, "cachedInputTokens": 1800 }
            }
        }
    }));

    // Start a successor turn, then deliver another late update explicitly naming
    // `turn-grace`: it must update `turn-grace`, not `turn-next`.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-late", "turn": { "id": "turn-next" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-late",
            "turnId": "turn-grace",
            "tokenUsage": {
                "last": { "inputTokens": 2200, "cachedInputTokens": 1900 }
            }
        }
    }));

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["sessionId"], harness.session_id);
    assert_eq!(turns[0]["threadId"], "thread-late");
    assert_eq!(turns[0]["turnId"], "turn-grace");
    assert_eq!(turns[0]["inputTokens"], 2200);
    assert_eq!(turns[0]["cachedInputTokens"], 1900);
    assert_eq!(turns[0]["updateCount"], 2);
    assert!(
        turns[0]["turnDurationMs"].is_u64(),
        "pending turn duration recorded by turn/completed should pair with late usage"
    );
}

#[tokio::test]
async fn codex_token_usage_pairs_duration_after_idless_early_completion_before_start_reply() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-idless-early-close");
    harness.bind_thread("thread-early-close");
    let dispatch = harness
        .state
        .dispatch_turn(
            &harness.session_id,
            SendMessageRequest {
                text: "Verify idless early close".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("idle session should dispatch");
    assert!(matches!(dispatch, DispatchTurnResult::Dispatched(_)));
    let active_turn_generation = {
        let inner = harness.state.inner.lock().unwrap();
        let index = inner.find_session_index(&harness.session_id).unwrap();
        inner.sessions[index].active_turn_generation
    };

    let mut wire = Vec::new();
    handle_shared_codex_start_turn(
        &mut wire,
        &harness.pending_requests,
        &harness.state,
        &harness.runtime_id,
        &harness.sessions,
        &harness.thread_sessions,
        None,
        &harness.session_id,
        "thread-early-close",
        None,
        CodexPromptCommand {
            active_turn_generation,
            approval_policy: CodexApprovalPolicy::Never,
            attachments: Vec::new(),
            cwd: harness.state.default_workdir.clone(),
            model: "gpt-5.4".to_owned(),
            prompt: "Verify idless early close".to_owned(),
            reasoning_effort: CodexReasoningEffort::Medium,
            service_tier: None,
            resume_thread_id: None,
            sandbox_mode: CodexSandboxMode::WorkspaceWrite,
            delivery_receipt: None,
        },
    )
    .expect("turn/start request should serialize");
    let request: Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(request["method"], "turn/start");
    let rpc_id = request["id"].clone();

    // Both `turn/started` and `turn/completed` arrive without a turn id before
    // the `turn/start` RPC reply returns the native turn id.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-early-close", "turn": {} }
    }));
    harness.deliver(json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-early-close", "turn": { "status": "completed" } }
    }));

    // Now deliver the `turn/start` JSON-RPC reply supplying the native turn id
    // and wait for the reply waiter thread itself to finish (independently of
    // whether it recorded telemetry, so a regression fails the HTTP assertion
    // instead of hanging).
    let rpc_id_str = rpc_id.as_str().expect("turn/start rpc id should be string");
    let waiter_done = register_codex_turn_start_waiter_done(rpc_id_str);
    harness.deliver(json!({
        "id": rpc_id,
        "result": { "turn": { "id": "turn-native-late" } }
    }));
    recv_within_guard(&waiter_done, "turn/start reply waiter completion")
        .expect("turn/start reply waiter should exit after receiving reply");

    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-early-close",
            "turnId": "turn-native-late",
            "tokenUsage": { "last": { "inputTokens": 2700, "cachedInputTokens": 2400 } }
        }
    }));

    let (status, payload) = get_diagnostics_json(
        harness.state.clone(),
        "/api/diagnostics/codex-token-usage?turnId=turn-native-late",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["turnId"], "turn-native-late");
    assert_eq!(turns[0]["inputTokens"], 2700);
    assert_eq!(turns[0]["cachedInputTokens"], 2400);
    assert!(
        turns[0]["turnDurationMs"].is_u64(),
        "early ID-less close duration should backfill once turn/start reply supplies native turn id"
    );
}

#[tokio::test]
async fn codex_token_usage_provisional_id_never_misattributes_successor_duration() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-provisional-guard");
    harness.bind_thread("thread-provisional");

    let start_idless_turn = |prompt: &str| -> Value {
        let dispatch = harness
            .state
            .dispatch_turn(
                &harness.session_id,
                SendMessageRequest {
                    text: prompt.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("idle session should dispatch");
        assert!(matches!(dispatch, DispatchTurnResult::Dispatched(_)));
        let active_turn_generation = {
            let inner = harness.state.inner.lock().unwrap();
            let index = inner.find_session_index(&harness.session_id).unwrap();
            inner.sessions[index].active_turn_generation
        };
        let mut wire = Vec::new();
        handle_shared_codex_start_turn(
            &mut wire,
            &harness.pending_requests,
            &harness.state,
            &harness.runtime_id,
            &harness.sessions,
            &harness.thread_sessions,
            None,
            &harness.session_id,
            "thread-provisional",
            None,
            CodexPromptCommand {
                active_turn_generation,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: harness.state.default_workdir.clone(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("turn/start request should serialize");
        let request: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(request["method"], "turn/start");
        request["id"].clone()
    };

    // Turn A starts and finishes with ID-less notifications before its reply.
    let rpc_a = start_idless_turn("Turn A");
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-provisional", "turn": {} }
    }));
    harness.deliver(json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-provisional", "turn": { "status": "completed" } }
    }));

    // Turn B starts with an ID-less `turn/started` before either reply arrives.
    let rpc_b = start_idless_turn("Turn B");
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-provisional", "turn": {} }
    }));

    // A late usage notification naming Turn A must NOT provisionally assign A's
    // id to Turn B.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-provisional",
            "turnId": "turn-a",
            "tokenUsage": { "last": { "inputTokens": 1200, "cachedInputTokens": 900 } }
        }
    }));
    {
        let sessions = harness.sessions.lock().unwrap();
        let session = &sessions[&harness.session_id];
        assert_eq!(session.turn_id, None);
        assert!(!session.turn_id_provisional);
    }

    // Even if another non-usage notification provisionally hints `turn-a` on
    // Turn B before B finishes with an ID-less `turn/completed`, Turn B's
    // completion must NOT publish a duration under provisional `turn-a`.
    harness.deliver(json!({
        "method": "item/started",
        "params": {
            "threadId": "thread-provisional",
            "turnId": "turn-a",
            "item": { "id": "item-hint", "type": "agentMessage" }
        }
    }));
    assert!(harness.sessions.lock().unwrap()[&harness.session_id].turn_id_provisional);

    harness.deliver(json!({
        "method": "turn/completed",
        "params": { "threadId": "thread-provisional", "turn": { "status": "completed" } }
    }));

    // Before Turn A's exact reply arrives, Turn A must still have `null` duration
    // (Turn B's elapsed time was NOT misattributed to Turn A).
    let (status, before_replies) = get_diagnostics_json(
        harness.state.clone(),
        "/api/diagnostics/codex-token-usage?turnId=turn-a",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let before_turns = before_replies["turns"].as_array().unwrap();
    assert_eq!(before_turns.len(), 1);
    assert_eq!(before_turns[0]["turnDurationMs"], Value::Null);

    // Deliver both exact `turn/start` replies and wait for both waiters to exit.
    let done_a = register_codex_turn_start_waiter_done(rpc_a.as_str().unwrap());
    let done_b = register_codex_turn_start_waiter_done(rpc_b.as_str().unwrap());
    harness.deliver(json!({ "id": rpc_a, "result": { "turn": { "id": "turn-a" } } }));
    harness.deliver(json!({ "id": rpc_b, "result": { "turn": { "id": "turn-b" } } }));
    recv_within_guard(&done_a, "Turn A reply waiter completion").unwrap();
    recv_within_guard(&done_b, "Turn B reply waiter completion").unwrap();

    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-provisional",
            "turnId": "turn-b",
            "tokenUsage": { "last": { "inputTokens": 2400, "cachedInputTokens": 2100 } }
        }
    }));

    let (status, after_replies) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    let turns = after_replies["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["turnId"], "turn-a");
    assert!(turns[0]["turnDurationMs"].is_u64());
    assert_eq!(turns[1]["turnId"], "turn-b");
    assert!(turns[1]["turnDurationMs"].is_u64());
}

#[tokio::test]
async fn codex_token_usage_pairs_error_durations_without_clobbering_earlier_turns() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-errors");
    harness.bind_thread("thread-errors");

    // Turn 1 ends via `turn/completed` with an error payload.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-errors", "turn": { "id": "turn-err-completed" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-errors",
            "turnId": "turn-err-completed",
            "tokenUsage": { "last": { "inputTokens": 1100, "cachedInputTokens": 500 } }
        }
    }));
    harness.deliver(json!({
        "method": "turn/completed",
        "params": {
            "threadId": "thread-errors",
            "turn": {
                "id": "turn-err-completed",
                "status": "failed",
                "error": { "message": "provider failure" }
            }
        }
    }));

    // Turn 2 ends via a fatal `error` notification naming turn 2.
    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-errors", "turn": { "id": "turn-err-fatal" } }
    }));
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-errors",
            "turnId": "turn-err-fatal",
            "tokenUsage": { "last": { "inputTokens": 1600, "cachedInputTokens": 1200 } }
        }
    }));
    harness.deliver(json!({
        "method": "error",
        "params": {
            "threadId": "thread-errors",
            "turnId": "turn-err-fatal",
            "willRetry": false,
            "error": { "message": "fatal turn error" }
        }
    }));

    // Seed an exact known duration on turn 3, then start turn 4 and deliver a
    // stale non-retryable `error` naming turn 3: turn 3's duration must remain
    // intact (not overwritten with turn 4's elapsed time).
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-errors",
            "turnId": "turn-protected",
            "tokenUsage": { "last": { "inputTokens": 1800, "cachedInputTokens": 1500 } }
        }
    }));
    harness.state.codex_token_usage.record_turn_duration(
        &harness.session_id,
        "turn-protected",
        777,
    );

    harness.deliver(json!({
        "method": "turn/started",
        "params": { "threadId": "thread-errors", "turn": { "id": "turn-active-4" } }
    }));
    harness.deliver(json!({
        "method": "error",
        "params": {
            "threadId": "thread-errors",
            "turnId": "turn-protected",
            "willRetry": false,
            "error": { "message": "stale error for earlier turn" }
        }
    }));

    let (status, payload) =
        get_diagnostics_json(harness.state.clone(), "/api/diagnostics/codex-token-usage").await;
    assert_eq!(status, StatusCode::OK);
    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3);

    assert_eq!(turns[0]["turnId"], "turn-err-completed");
    assert!(turns[0]["turnDurationMs"].is_u64());
    assert_eq!(turns[1]["turnId"], "turn-err-fatal");
    assert!(turns[1]["turnDurationMs"].is_u64());
    assert_eq!(turns[2]["turnId"], "turn-protected");
    assert_eq!(turns[2]["turnDurationMs"], 777);
}

#[test]
fn codex_token_usage_route_responds_while_state_inner_is_locked() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-lock-free");
    harness.bind_thread("thread-lock-free");
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-lock-free",
            "id": 99,
            "turn": { "id": "turn-lock-free" },
            "tokenUsage": { "last": { "inputTokens": 900, "cachedInputTokens": 600 } }
        }
    }));

    // Hold `state.inner` on this thread while an independent thread serves the
    // route; guard the receive so a regression that locks `StateInner` releases
    // the lock and reports a test failure rather than deadlocking the runner.
    let state_guard = harness.state.inner.lock().unwrap();
    let route_state = harness.state.clone();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime should start");
        let response = rt.block_on(get_diagnostics_json(
            route_state,
            "/api/diagnostics/codex-token-usage",
        ));
        let _ = tx.send(response);
    });

    let result = recv_within_guard(
        &rx,
        "GET /api/diagnostics/codex-token-usage while StateInner is locked",
    );
    drop(state_guard);
    worker
        .join()
        .expect("route worker thread should exit cleanly");

    let (status, payload) = result.expect(
        "GET /api/diagnostics/codex-token-usage must complete without waiting on StateInner",
    );
    assert_eq!(status, StatusCode::OK);
    let turns = payload["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["turnId"], "turn-lock-free");
    assert_eq!(turns[0]["inputTokens"], 900);
    assert_eq!(turns[0]["cachedInputTokens"], 600);
}

#[test]
fn codex_token_usage_counts_unmatched_events_and_enforces_fifo_capacity() {
    let harness = CodexTokenUsageHarness::new("codex-token-usage-unmatched");
    harness.bind_thread("thread-known");

    // 1. Unknown threadId.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-unknown",
            "turnId": "turn-1",
            "tokenUsage": { "last": { "inputTokens": 500, "cachedInputTokens": 0 } }
        }
    }));

    // 2. Missing threadId and unknown turnId.
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "turnId": "turn-not-found",
            "tokenUsage": { "last": { "inputTokens": 500, "cachedInputTokens": 0 } }
        }
    }));

    // 3. Stale runtime id does not match the session's active runtime token.
    handle_shared_codex_app_server_message(
        &json!({
            "method": "thread/tokenUsage/updated",
            "params": {
                "threadId": "thread-known",
                "turnId": "turn-stale-runtime",
                "tokenUsage": { "last": { "inputTokens": 500, "cachedInputTokens": 0 } }
            }
        }),
        &harness.state,
        "stale-runtime-id",
        &harness.pending_requests,
        &harness.sessions,
        &harness.thread_sessions,
        &harness.input_tx,
    )
    .unwrap();

    // 4. Matched session but incoming threadId conflicts with session_thread_id.
    harness
        .thread_sessions
        .lock()
        .unwrap()
        .insert("thread-other".to_owned(), harness.session_id.clone());
    harness.deliver(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": "thread-other",
            "turnId": "turn-wrong-thread",
            "tokenUsage": { "last": { "inputTokens": 500, "cachedInputTokens": 0 } }
        }
    }));

    let snapshot =
        harness
            .state
            .codex_token_usage
            .snapshot(&harness.state.server_instance_id, None, None);
    assert_eq!(snapshot.unmatched_events, 4);
    assert_eq!(snapshot.retained_turns, 0);

    // Bounded FIFO capacity + snake_case payload fallback.
    let bounded = CodexTokenUsageDiagnostics::with_limit(2);
    let parsed_snake = parse_codex_turn_token_usage(&json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "token_usage": {
                "total_token_usage": { "input_tokens": 99999, "cached_input_tokens": 90000 },
                "last_token_usage": {
                    "input_tokens": 700,
                    "cached_input_tokens": 600,
                    "output_tokens": 50
                },
                "model_context_window": 128000
            }
        }
    }))
    .expect("snake_case per-turn payload should parse");
    assert_eq!(parsed_snake.input_tokens, 700);
    assert_eq!(parsed_snake.cached_input_tokens, Some(600));
    assert_eq!(parsed_snake.output_tokens, Some(50));
    assert_eq!(parsed_snake.model_context_window, Some(128000));

    bounded.record_turn_usage("s1", Some("t1"), "turn-a", parsed_snake);
    bounded.record_turn_usage("s1", Some("t1"), "turn-b", parsed_snake);
    // Updating an existing turn must not evict anything.
    bounded.record_turn_usage("s1", Some("t1"), "turn-a", parsed_snake);
    let mid = bounded.snapshot("srv", None, None);
    assert_eq!(mid.retained_turns, 2);
    assert_eq!(mid.evicted_turns, 0);

    // Inserting a 3rd distinct turn evicts the oldest (`turn-a`).
    bounded.record_turn_usage("s1", Some("t1"), "turn-c", parsed_snake);
    let after = bounded.snapshot("srv", None, None);
    assert_eq!(after.retained_turns, 2);
    assert_eq!(after.evicted_turns, 1);
    assert_eq!(after.turns[0].turn_id, "turn-b");
    assert_eq!(after.turns[1].turn_id, "turn-c");
}
