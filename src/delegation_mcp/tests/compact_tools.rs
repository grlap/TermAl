/*
 * Behavioral regressions for compact MCP tool export (`--compact-tools`) used
 * by Gemini Antigravity ACP sessions.
 */

use super::*;
use crate::app_router;
use crate::coordination::persist::resolve_coordination_persistence_path;
use crate::mailboxes::MailboxStore;
use crate::tests;
use std::sync::Arc;
use std::sync::atomic::Ordering;

fn strip_schema_descriptions(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, val) in map {
                if key == "description" && val.is_string() {
                    continue;
                }
                if matches!(key.as_str(), "default" | "const" | "enum" | "examples") {
                    out.insert(key.clone(), val.clone());
                    continue;
                }
                if key == "properties" {
                    if let Value::Object(props) = val {
                        let mut out_props = serde_json::Map::new();
                        for (prop_name, prop_schema) in props {
                            out_props
                                .insert(prop_name.clone(), strip_schema_descriptions(prop_schema));
                        }
                        out.insert(key.clone(), Value::Object(out_props));
                        continue;
                    }
                }
                out.insert(key.clone(), strip_schema_descriptions(val));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(strip_schema_descriptions).collect()),
        other => other.clone(),
    }
}

fn collect_schema_descriptions<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(desc)) = map.get("description") {
                out.push(desc.as_str());
            }
            for (key, val) in map {
                if key == "properties" {
                    if let Value::Object(props) = val {
                        for prop_schema in props.values() {
                            collect_schema_descriptions(prop_schema, out);
                        }
                    }
                } else if key != "description" {
                    collect_schema_descriptions(val, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_schema_descriptions(item, out);
            }
        }
        _ => {}
    }
}

fn root_state_response(session_id: &str) -> Value {
    json!({
        "sessions": [{
            "id": session_id,
            "name": "Root Gemini",
            "agent": "Gemini",
            "parentDelegationId": null
        }],
        "delegations": []
    })
}

fn child_state_response(
    child_session_id: &str,
    mode: &str,
    review_result_required: bool,
    acceptance_evaluation_allowed: bool,
) -> Value {
    json!({
        "sessions": [{
            "id": child_session_id,
            "name": "Delegated Child",
            "agent": "Gemini",
            "parentDelegationId": "delegation-1"
        }],
        "delegations": [{
            "id": "delegation-1",
            "parentSessionId": "session-root",
            "childSessionId": child_session_id,
            "mode": mode,
            "reviewResultRequired": review_result_required,
            "acceptanceEvaluationAllowed": acceptance_evaluation_allowed
        }]
    })
}

#[test]
fn delegation_mcp_compact_tools_flag_parses_and_defaults_false() {
    let Mode::DelegationMcp {
        parent_session_id,
        base_url,
        compact_tools,
    } = Mode::parse(
        [
            "delegation-mcp",
            "--parent-session-id",
            "session-gemini",
            "--base-url",
            "http://127.0.0.1:8787",
            TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    )
    .expect("delegation-mcp with --compact-tools should parse")
    else {
        panic!("expected Mode::DelegationMcp");
    };
    assert_eq!(parent_session_id, "session-gemini");
    assert_eq!(base_url.as_deref(), Some("http://127.0.0.1:8787"));
    assert!(compact_tools);

    let Mode::DelegationMcp {
        compact_tools: default_compact,
        ..
    } = Mode::parse(
        ["delegation-mcp", "--parent-session-id", "session-other"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
    .expect("delegation-mcp without --compact-tools should parse")
    else {
        panic!("expected Mode::DelegationMcp");
    };
    assert!(!default_compact);
}

#[test]
fn delegation_mcp_acp_servers_enables_compact_tools_only_for_gemini() {
    let state = tests::test_app_state();
    let workdir = state.default_workdir.clone();
    let create = |agent: Agent, name: &str| {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record =
            inner.create_session(agent, Some(name.to_owned()), workdir.clone(), None, None);
        let id = record.session.id.clone();
        inner.sessions.push(record);
        state
            .commit_locked(&mut inner)
            .expect("session should persist");
        id
    };
    let gemini_id = create(Agent::Gemini, "Gemini Root");
    let cursor_id = create(Agent::Cursor, "Cursor Root");
    let opencode_id = create(Agent::OpenCode, "OpenCode Root");
    let kimi_id = create(Agent::Kimi, "Kimi Root");

    let gemini_servers = state
        .termal_delegation_mcp_acp_servers(&gemini_id)
        .expect("Gemini ACP MCP servers should compose");
    let gemini_args = gemini_servers[0]["args"]
        .as_array()
        .expect("Gemini args should be an array");
    assert!(
        gemini_args
            .iter()
            .any(|arg| arg.as_str() == Some(TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG)),
        "Gemini ACP sessions must pass --compact-tools: {gemini_args:?}"
    );

    for (label, session_id) in [
        ("Cursor", cursor_id),
        ("OpenCode", opencode_id),
        ("Kimi", kimi_id),
    ] {
        let servers = state
            .termal_delegation_mcp_acp_servers(&session_id)
            .expect("non-Gemini ACP MCP servers should compose");
        let args = servers[0]["args"]
            .as_array()
            .expect("ACP args should be an array");
        assert!(
            !args
                .iter()
                .any(|arg| arg.as_str() == Some(TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG)),
            "{label} ACP sessions must retain full descriptions: {args:?}"
        );
    }
}

#[test]
fn delegation_mcp_compact_tools_preserves_schemas_and_stays_within_budget() {
    let (base_url, _requests, server) =
        spawn_test_mcp_http_server(2, |_request| (200, root_state_response("session-root")));

    let full_bridge =
        TermalDelegationMcpBridge::new("session-root".to_owned(), base_url.clone()).unwrap();
    let compact_bridge = TermalDelegationMcpBridge::new("session-root".to_owned(), base_url)
        .unwrap()
        .with_compact_tools(true);

    let full_resp = full_bridge
        .handle_message(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .unwrap()
        .unwrap();
    let compact_resp = compact_bridge
        .handle_message(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}))
        .unwrap()
        .unwrap();
    server.join().unwrap();

    let full_tools = full_resp["result"]["tools"].as_array().unwrap();
    let compact_tools = compact_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(full_tools.len(), compact_tools.len());

    let full_names: Vec<&str> = full_tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    let compact_names: Vec<&str> = compact_tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(full_names, compact_names);
    assert!(compact_names.contains(&TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME));
    assert!(compact_names.contains(&"termal_send_to_session"));

    let mut total_full_bytes = 0usize;
    let mut total_compact_bytes = 0usize;
    for (full_tool, compact_tool) in full_tools.iter().zip(compact_tools.iter()) {
        let name = full_tool["name"].as_str().unwrap();
        let full_bytes = serde_json::to_vec(full_tool).unwrap().len();
        let compact_bytes = serde_json::to_vec(compact_tool).unwrap().len();
        total_full_bytes += full_bytes;
        total_compact_bytes += compact_bytes;

        let desc = compact_tool["description"].as_str().unwrap();
        assert!(!desc.is_empty(), "{name} description should not be empty");
        assert!(
            desc.len() <= COMPACT_MCP_TOOL_DESCRIPTION_MAX_BYTES,
            "{name} compact description exceeded budget: {} > {}",
            desc.len(),
            COMPACT_MCP_TOOL_DESCRIPTION_MAX_BYTES
        );
        if name == "termal_acknowledge_mailbox" {
            assert!(
                desc.contains("contiguous own sends")
                    && desc.contains("noContinuation:true")
                    && desc.contains("standalone local"),
                "{name} compact description must keep both contiguous own-send and noContinuation guidance: {desc}"
            );
        }
        assert_eq!(
            strip_schema_descriptions(&full_tool["inputSchema"]),
            strip_schema_descriptions(&compact_tool["inputSchema"]),
            "{name} inputSchema structure must stay identical under compact export"
        );
        let mut nested_descs = Vec::new();
        collect_schema_descriptions(&compact_tool["inputSchema"], &mut nested_descs);
        for nested in nested_descs {
            assert!(
                !nested.is_empty() && nested.len() <= COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES,
                "{name} nested description out of bounds ({} bytes): {nested}",
                nested.len()
            );
        }
    }

    assert!(
        total_compact_bytes <= total_full_bytes,
        "compacted catalog ({total_compact_bytes}) should not exceed full catalog ({total_full_bytes})"
    );
    // Keep the compacted TermAl root catalog well below 20 KiB so that
    // TermAl + Engram (~30 KiB) stays comfortably below Antigravity's ~54 KiB
    // session-wide eager MCP schema budget.
    assert!(
        total_compact_bytes <= 20_000,
        "compacted root catalog exceeded 20 KiB budget: {total_compact_bytes} bytes"
    );

    // Ensure a property literally named "description" is never mistaken for
    // the JSON Schema keyword "description", and that value-literal keywords
    // (`default`, `const`, `enum`, `examples`) keep nested "description" keys
    // byte-identical.
    let long_literal_desc = "L".repeat(COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES + 40);
    let mut synthetic = json!({
        "tools": [{
            "name": "synthetic_tool",
            "description": "Short summary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "description": {
                        "type": "string",
                        "description": "A very long explanation of the description field that should be compacted without disturbing the property schema itself.",
                        "default": { "description": long_literal_desc },
                        "const": { "description": long_literal_desc },
                        "enum": [{ "description": long_literal_desc }],
                        "examples": [{ "description": long_literal_desc }]
                    }
                }
            }
        }]
    });
    compact_mcp_tools_list(&mut synthetic);
    let prop = &synthetic["tools"][0]["inputSchema"]["properties"]["description"];
    assert_eq!(prop["type"], "string");
    let prop_desc = prop["description"].as_str().unwrap();
    assert!(prop_desc.len() <= COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES);
    assert_eq!(prop["default"]["description"], long_literal_desc);
    assert_eq!(prop["const"]["description"], long_literal_desc);
    assert_eq!(prop["enum"][0]["description"], long_literal_desc);
    assert_eq!(prop["examples"][0]["description"], long_literal_desc);
}

#[test]
fn delegation_mcp_compact_tools_preserves_role_and_child_capability_filtering() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(3, |request| {
        if request.path == "/api/state" {
            // Serve sequentially: explorer child (tools/list), reviewer child
            // (tools/list), and evaluator child (tools/list). Explorer
            // tools/call reuses its cached classification.
            static CALLS: AtomicUsize = AtomicUsize::new(0);
            let idx = CALLS.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                return (
                    200,
                    child_state_response("session-explorer", "explorer", false, false),
                );
            }
            if idx == 1 {
                return (
                    200,
                    child_state_response("session-reviewer", "reviewer", true, false),
                );
            }
            return (
                200,
                child_state_response("session-evaluator", "evaluator", false, true),
            );
        }
        panic!(
            "unexpected HTTP request: {} {}",
            request.method, request.path
        );
    });

    // Explorer child: root-only and child-submission tools stay hidden AND
    // invoking root-only termal_send_to_session is still rejected.
    let explorer = TermalDelegationMcpBridge::new("session-explorer".to_owned(), base_url.clone())
        .unwrap()
        .with_compact_tools(true);
    let explorer_tools = explorer
        .handle_message(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .unwrap()
        .unwrap();
    let explorer_names: Vec<&str> = explorer_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(!explorer_names.contains(&"termal_send_to_session"));
    assert!(!explorer_names.contains(&"termal_list_sessions"));
    assert!(!explorer_names.contains(&"termal_board_set"));
    assert!(!explorer_names.contains(&TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME));
    assert!(!explorer_names.contains(&TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME));

    let refused_send = explorer
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "termal_send_to_session",
                "arguments": {
                    "sessionId": "session-peer",
                    "message": "blocked",
                    "idempotencyKey": "child-attempt"
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_eq!(refused_send["result"]["isError"], json!(true));

    // Reviewer child: sees termal_submit_review_result (compacted), hides root tools.
    let reviewer = TermalDelegationMcpBridge::new("session-reviewer".to_owned(), base_url.clone())
        .unwrap()
        .with_compact_tools(true);
    let reviewer_tools = reviewer
        .handle_message(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}))
        .unwrap()
        .unwrap();
    let reviewer_names: Vec<&str> = reviewer_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(reviewer_names.contains(&TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME));
    assert!(!reviewer_names.contains(&"termal_send_to_session"));
    assert!(!reviewer_names.contains(&TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME));

    // Evaluator child: sees acceptance submission & evidence tools, hides root tools.
    let evaluator = TermalDelegationMcpBridge::new("session-evaluator".to_owned(), base_url)
        .unwrap()
        .with_compact_tools(true);
    let evaluator_tools = evaluator
        .handle_message(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {}}))
        .unwrap()
        .unwrap();
    let evaluator_names: Vec<&str> = evaluator_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(evaluator_names.contains(&TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME));
    assert!(evaluator_names.contains(&TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME));
    assert!(!evaluator_names.contains(&"termal_send_to_session"));

    server.join().unwrap();
}

#[test]
fn delegation_mcp_compact_tools_preserves_eval_and_mailbox_execution_and_idempotency() {
    let mut state = tests::test_app_state();
    let coordination_path = resolve_coordination_persistence_path(&state.persistence_path);
    state.mailbox_store =
        Arc::new(MailboxStore::open(&coordination_path).expect("mailbox test store should open"));
    let workdir = state.default_workdir.clone();
    let (sender_id, peer_id) = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let sender = inner.create_session(
            Agent::Gemini,
            Some("Gemini Sender".to_owned()),
            workdir.clone(),
            None,
            None,
        );
        let sender_id = sender.session.id.clone();
        inner.sessions.push(sender);
        let peer = inner.create_session(
            Agent::Codex,
            Some("Peer Receiver".to_owned()),
            workdir,
            None,
            None,
        );
        let peer_id = peer.session.id.clone();
        inner.sessions.push(peer);
        state
            .commit_locked(&mut inner)
            .expect("sessions should persist");
        (sender_id, peer_id)
    };

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (base_url, shutdown_tx, server_thread) = {
        let state = state.clone();
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = thread::spawn(move || {
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                addr_tx.send(addr).unwrap();
                let app = app_router(state);
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .unwrap();
            });
        });
        let addr = addr_rx.recv().expect("test HTTP listener should bind");
        (format!("http://{addr}"), shutdown_tx, handle)
    };

    let bridge = TermalDelegationMcpBridge::new(sender_id.clone(), base_url)
        .unwrap()
        .with_compact_tools(true);

    // 1. Authorized mailbox send succeeds, identical retry replays idempotently,
    //    conflicting content under the same key is rejected, and invalid
    //    testRequest payload is rejected server-side.
    let first_send = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "termal_send_to_session",
                "arguments": {
                    "sessionId": peer_id,
                    "message": "hello from compact gemini",
                    "idempotencyKey": "compact-key-1"
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_ne!(first_send["result"]["isError"], json!(true), "{first_send}");
    let first_body: Value =
        serde_json::from_str(first_send["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(first_body["duplicate"], json!(false));
    let message_id = first_body["messageId"].as_str().unwrap().to_owned();

    let replay_send = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "termal_send_to_session",
                "arguments": {
                    "sessionId": peer_id,
                    "message": "hello from compact gemini",
                    "idempotencyKey": "compact-key-1"
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_ne!(
        replay_send["result"]["isError"],
        json!(true),
        "{replay_send}"
    );
    let replay_body: Value = serde_json::from_str(
        replay_send["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replay_body["duplicate"], json!(true));
    assert_eq!(replay_body["messageId"], json!(message_id));

    let conflict_send = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "termal_send_to_session",
                "arguments": {
                    "sessionId": peer_id,
                    "message": "DIFFERENT payload with reused key",
                    "idempotencyKey": "compact-key-1"
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_eq!(conflict_send["result"]["isError"], json!(true));

    let invalid_test_request = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "termal_send_to_session",
                "arguments": {
                    "sessionId": peer_id,
                    "message": "bad test request",
                    "idempotencyKey": "compact-key-2",
                    "testRequest": {
                        "mode": "focused",
                        "targets": [{
                            "workRef": "w-test",
                            "use": {
                                "kind": "committed_input",
                                "expected_commit": "not-a-40-hex-sha",
                                "purpose": "verification"
                            }
                        }]
                    }
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_eq!(invalid_test_request["result"]["isError"], json!(true));

    // 2. Server-side acceptance evaluation validation (model requires explicit
    //    agent) is still enforced before any tracker read.
    let invalid_eval = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
                "arguments": {
                    "workRef": "w-test",
                    "model": "opus"
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_eq!(invalid_eval["result"]["isError"], json!(true));
    let invalid_eval_text = invalid_eval["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        invalid_eval_text
            .contains("An evaluator model override requires an explicit agent (Claude or Codex)"),
        "expected model-requires-agent refusal: {invalid_eval_text}"
    );

    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();

    // 3. Authorized termal_evaluate_acceptance call through a compact bridge
    //    forwards cleanly to the caller's acceptance-evaluations endpoint.
    let (eval_base_url, eval_requests, eval_server) = spawn_test_mcp_http_server(1, |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-gemini-eval/acceptance-evaluations"
        );
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body, json!({"workRef": "w-compact-eval", "agent": "Codex"}));
        (
            201,
            json!({"mode": "independent_session", "workRef": "w-compact-eval", "delegationId": "delegation-compact-1"}),
        )
    });
    let eval_bridge =
        TermalDelegationMcpBridge::new("session-gemini-eval".to_owned(), eval_base_url)
            .unwrap()
            .with_compact_tools(true);
    let eval_resp = eval_bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
                "arguments": {
                    "workRef": "w-compact-eval",
                    "agent": "Codex"
                }
            }
        }))
        .unwrap()
        .unwrap();
    assert_ne!(eval_resp["result"]["isError"], json!(true), "{eval_resp}");
    let eval_body: Value =
        serde_json::from_str(eval_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(eval_body["delegationId"], json!("delegation-compact-1"));
    assert_eq!(eval_requests.lock().unwrap().len(), 1);
    eval_server.join().unwrap();
}
