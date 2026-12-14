/*
 * Delegation MCP bridge unit/integration tests and their local HTTP fixtures.
 *
 * This module owns only test support and assertions for the production bridge in
 * `src/delegation_mcp/`; it does not define runtime behavior or public APIs.
 * It intentionally lives in that production module instead of under
 * `src/tests/`, whose files are declared through `src/tests/mod.rs`. The
 * placement avoids accidental double compilation and makes the test module's
 * path unambiguous. Its child modules are the files of `tests/`.
 */

use super::*;
use crate::acceptance::{
    TERMAL_EVALUATE_ACCEPTANCE_TOOL_DESCRIPTION, acceptance_evaluation_request_tracker_budget,
};
use crate::codex::{
    CODEX_CHILD_RELEASE_WAIT_TIMEOUT, CODEX_CHILD_RESULT_FENCE_TIMEOUT,
    CODEX_CHILD_UNARCHIVE_REPLY_TIMEOUT, CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT,
};
use crate::delegation_mcp::{
    TermalDelegationUnknownOutcome, termal_delegation_default_wait_span,
    termal_delegation_mcp_codex_tool_timeout,
};
use crate::delegations::delegation_state_summary_from_record;
use crate::engram::host_adapter::ENGRAM_MIN_CALL_TIMEOUT;
use crate::engram::source::ENGRAM_SOURCE_ROOT_NAMING_BUDGET;
use crate::engram::source::{ENGRAM_SOURCE_METADATA_BUDGET, ENGRAM_SOURCE_PROCESS_BUDGET};
use crate::federation::registry::FederationHostIdentity;
use crate::mailbox_relay::{MailboxRelayHome, MailboxRelayLocator};
use crate::mailboxes::mailbox_sqlite_write_error;
#[cfg(target_os = "linux")]
use crate::test_support::temp_root::TestTempRoot;
use crate::wire::{
    AgentCommand, AgentCommandKind, DelegationAttemptState, DelegationMode, DelegationRecord,
    DelegationStatus,
};
use crate::workspace_queries::resolve_agent_command_payload;
use std::io::Read;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use uuid::Uuid;

mod spawn_brief;

mod evaluation_replay;

mod retired_checks;

mod test_request;

mod mailbox_names;

mod compact_tools;

const TEST_MCP_HTTP_ACCEPT_DEADLINE: Duration = crate::TEST_PHASE_DEADLOCK_GUARD;

#[test]
fn mailbox_ack_schema_has_no_top_level_combinators() {
    let tools = mcp_tools_list_result();
    let schema = &tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "termal_acknowledge_mailbox")
        .unwrap()["inputSchema"];
    for keyword in ["oneOf", "anyOf", "allOf", "not"] {
        assert!(
            schema.get(keyword).is_none(),
            "unexpected top-level {keyword}"
        );
    }
    assert_eq!(schema["required"], json!(["mailboxId"]));
}

#[test]
fn mailbox_ack_schema_and_docs_expose_optional_explicit_coverage() {
    let tools = mcp_tools_list_result();
    let tool = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "termal_acknowledge_mailbox")
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["noContinuation"],
        json!({"type":"boolean", "default":false})
    );
    let description = tool["description"].as_str().unwrap();
    for required in [
        "ACK alone never suppresses",
        "same-later-active-turn",
        "noContinuation",
        "Numeric ACK",
        "Later messages",
        "durably audited",
    ] {
        assert!(description.contains(required), "{required}");
    }
}

#[test]
fn mailbox_wake_tool_descriptions_teach_read_first_and_snapshot_ack() {
    let tools = mcp_tools_list_result();
    let description = |name: &str| {
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()["description"]
            .as_str()
            .unwrap()
    };
    let list = description("termal_list_mailboxes");
    for name in [
        "termal_list_mailboxes",
        "termal_send_to_session",
        "termal_acknowledge_mailbox",
    ] {
        assert_eq!(
            description(name).matches(TERMAL_MAILBOX_GUIDANCE).count(),
            0
        );
        assert!(description(name).contains("Protocol: see termal_read_mailbox description"));
    }
    assert!(list.contains("discovery"));
    assert!(list.contains("not required before reading"));
    let read = description("termal_read_mailbox");
    assert_eq!(read.matches(TERMAL_MAILBOX_GUIDANCE).count(), 1);
    assert!(read.contains("Omit afterSequence"));
    assert!(read.contains("acknowledge it unchanged only after processing the entire page"));
    assert!(read.contains("hasMore"));
    assert!(read.contains("including own sends"));
    let acknowledge = description("termal_acknowledge_mailbox");
    assert!(acknowledge.contains("unchanged receipt"));
    assert!(acknowledge.contains("recorded issuance"));
    assert!(acknowledge.contains("cannot skip an earlier"));
}

#[test]
fn mailbox_guidance_tools_list_contains_one_body_copy() {
    let tools = mcp_tools_list_result();
    let copies: usize = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            tool["description"]
                .as_str()
                .unwrap()
                .matches(TERMAL_MAILBOX_GUIDANCE)
                .count()
        })
        .sum();
    assert_eq!(copies, 1);
}

#[derive(Clone, Debug)]
pub(crate) struct TestMcpHttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) body: String,
}

fn serialized_delegation_child_state(child_session_id: &str, mode: DelegationMode) -> Value {
    let record = DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: "delegation-reviewer-fixture".to_owned(),
        parent_session_id: "session-root".to_owned(),
        child_session_id: child_session_id.to_owned(),
        mode,
        status: DelegationStatus::Running,
        title: "Reviewer fixture".to_owned(),
        prompt: "/review-code".to_owned(),
        cwd: "C:\\repo".to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: "2026-08-26 07:00:00".to_owned(),
        started_at: Some("2026-08-26 07:00:01".to_owned()),
        completed_at: None,
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: u32::from(mode == DelegationMode::Reviewer),
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    };
    let delegation = serde_json::to_value(delegation_state_summary_from_record(&record))
        .expect("broad-state delegation capability should serialize");
    json!({
        "sessions": [{
            "id": child_session_id,
            "name": "Reviewer",
            "parentDelegationId": record.id,
        }],
        "delegations": [delegation],
    })
}

#[test]
fn legacy_reviewer_snapshot_does_not_restore_the_retired_freeze_tool() {
    const RETIRED_TOOL: &str = "termal_review_freeze_check";
    let mut snapshot = serialized_delegation_child_state("review-child", DelegationMode::Reviewer);
    snapshot["delegations"][0]["reviewFreezeAllowed"] = json!(true);
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/state");
        (200, snapshot.clone())
    });
    let bridge = TermalDelegationMcpBridge::new("review-child".into(), base_url).unwrap();
    let list = bridge.tools_list_for_caller();
    let names = list["tools"].as_array().unwrap();
    assert!(!names.iter().any(|tool| tool["name"] == RETIRED_TOOL));
    assert!(
        names
            .iter()
            .any(|tool| tool["name"] == TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME)
    );
    let error = bridge.handle_tool_call(json!({
        "name": RETIRED_TOOL,
        "arguments": {"manifestPath": ".git/freeze.json", "expectedFingerprint": "a".repeat(64)},
    })).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unknown TermAl delegation MCP tool")
    );
    server.join().unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
}

fn try_read_test_mcp_http_request(stream: &mut std::net::TcpStream) -> Result<TestMcpHttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let bytes_read = stream
            .read(&mut chunk)
            .context("test request headers should read")?;
        if bytes_read == 0 {
            bail!("test request closed before headers completed");
        }
        buffer.extend_from_slice(&chunk[..bytes_read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]);
    let request_line = headers
        .lines()
        .next()
        .expect("request line should be present");
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts
        .next()
        .expect("request method should be present")
        .to_owned();
    let path = request_parts
        .next()
        .expect("request path should be present")
        .to_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then_some(value.trim())
                .and_then(|value| value.parse::<usize>().ok())
        })
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let bytes_read = stream
            .read(&mut chunk)
            .context("test request body should read")?;
        if bytes_read == 0 {
            bail!("test request closed before its declared body completed");
        }
        buffer.extend_from_slice(&chunk[..bytes_read]);
    }
    let body =
        String::from_utf8_lossy(&buffer[body_start..body_start + content_length]).to_string();
    Ok(TestMcpHttpRequest { method, path, body })
}

fn read_test_mcp_http_request(stream: &mut std::net::TcpStream) -> TestMcpHttpRequest {
    try_read_test_mcp_http_request(stream).expect("test request should read")
}

fn write_test_mcp_http_json_response(stream: &mut std::net::TcpStream, status: u16, body: Value) {
    write_test_mcp_http_response(stream, status, &body.to_string());
}

fn write_test_mcp_http_response(stream: &mut std::net::TcpStream, status: u16, body: &str) {
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        )
        .expect("response should write");
}

fn accept_test_mcp_http_stream(
    listener: &std::net::TcpListener,
    listener_address: std::net::SocketAddr,
) -> Result<std::net::TcpStream> {
    accept_test_mcp_http_stream_with_watchdog(listener, listener_address, |cancel_watchdog_rx| {
        cancel_watchdog_rx
            .recv_timeout(TEST_MCP_HTTP_ACCEPT_DEADLINE)
            .is_err()
    })
}

fn accept_test_mcp_http_stream_with_watchdog(
    listener: &std::net::TcpListener,
    listener_address: std::net::SocketAddr,
    wait_for_cancel_or_expiry: impl FnOnce(mpsc::Receiver<()>) -> bool + Send + 'static,
) -> Result<std::net::TcpStream> {
    // `TcpListener` has no portable accept timeout. Block normally and use one
    // deadline watchdog connection solely to unblock a broken fixture
    // deterministically; the ordinary path cancels it as soon as the real
    // client connects. No polling or scheduler-sensitive sleeps.
    let (cancel_watchdog_tx, cancel_watchdog_rx) = mpsc::channel();
    let watchdog = thread::spawn(move || {
        if wait_for_cancel_or_expiry(cancel_watchdog_rx) {
            let _ = std::net::TcpStream::connect(listener_address);
        }
    });
    let accepted = listener.accept();
    let _ = cancel_watchdog_tx.send(());
    watchdog
        .join()
        .map_err(|_| anyhow!("test accept watchdog panicked"))?;
    let (stream, _) =
        accepted.context("test request should connect before the fixture deadline")?;
    stream
        .set_read_timeout(Some(crate::TEST_PHASE_DEADLOCK_GUARD))
        .context("test request should have a bounded read deadline")?;
    Ok(stream)
}

pub(crate) fn spawn_test_mcp_http_server(
    expected_requests: usize,
    handler: impl Fn(TestMcpHttpRequest) -> (u16, Value) + Send + Sync + 'static,
) -> (
    String,
    Arc<Mutex<Vec<TestMcpHttpRequest>>>,
    thread::JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test server should bind");
    let base_url = format!(
        "http://{}",
        listener
            .local_addr()
            .expect("test server address should be readable")
    );
    let listener_address = listener
        .local_addr()
        .expect("test server address should be readable");
    let handler = Arc::new(handler);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let thread_requests = requests.clone();
    let server = thread::spawn(move || {
        for _ in 0..expected_requests {
            let mut stream = accept_test_mcp_http_stream(&listener, listener_address)
                .expect("test request should connect");
            let request = read_test_mcp_http_request(&mut stream);
            thread_requests
                .lock()
                .expect("request log mutex poisoned")
                .push(request.clone());
            let (status, body) = handler(request);
            write_test_mcp_http_json_response(&mut stream, status, body);
        }
    });
    (base_url, requests, server)
}

fn spawn_test_mcp_http_server_with_raw_response(
    status: u16,
    body: String,
) -> (String, thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test server should bind");
    let base_url = format!(
        "http://{}",
        listener
            .local_addr()
            .expect("test server address should be readable")
    );
    let listener_address = listener
        .local_addr()
        .expect("test server address should be readable");
    let server = thread::spawn(move || {
        let mut stream = accept_test_mcp_http_stream(&listener, listener_address)
            .expect("test request should connect");
        let _request = read_test_mcp_http_request(&mut stream);
        write_test_mcp_http_response(&mut stream, status, &body);
    });
    (base_url, server)
}

fn spawn_test_mcp_http_server_without_response() -> (
    String,
    mpsc::Receiver<TestMcpHttpRequest>,
    mpsc::Sender<()>,
    thread::JoinHandle<Result<TestMcpHttpRequest>>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test server should bind");
    let listener_address = listener
        .local_addr()
        .expect("test server address should be readable");
    let base_url = format!("http://{}", listener_address);
    let (request_tx, request_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = thread::spawn(move || -> Result<TestMcpHttpRequest> {
        let mut stream = accept_test_mcp_http_stream(&listener, listener_address)?;
        let request = try_read_test_mcp_http_request(&mut stream)?;
        request_tx
            .send(request.clone())
            .context("test request observer should remain connected")?;
        release_rx
            .recv()
            .context("test response hold should be released")?;
        Ok(request)
    });
    (base_url, request_rx, release_tx, server)
}

#[test]
fn test_mcp_http_accept_watchdog_bounds_a_missing_request() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("test server should bind");
    let listener_address = listener
        .local_addr()
        .expect("test server address should be readable");
    let (expire_watchdog_tx, expire_watchdog_rx) = mpsc::channel();
    let server = thread::spawn(move || -> Result<()> {
        let mut stream = accept_test_mcp_http_stream_with_watchdog(
            &listener,
            listener_address,
            move |_cancel_watchdog_rx| {
                expire_watchdog_rx
                    .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
                    .expect("explicit watchdog expiry signal should arrive");
                true
            },
        )?;
        try_read_test_mcp_http_request(&mut stream)?;
        Ok(())
    });

    expire_watchdog_tx
        .send(())
        .expect("watchdog expiry signal should send");

    let result = server
        .join()
        .expect("bounded missing-request fixture should not panic");
    assert!(
        result.is_err(),
        "watchdog connection should turn a missing request into a bounded fixture error"
    );
}

#[test]
fn delegation_mcp_base_tools_list_includes_role_scoped_tools() {
    let tools = mcp_tools_list_result();
    let names = tools
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools list should be an array")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        vec![
            "termal_spawn_session",
            "termal_list_delegations",
            "termal_get_session_status",
            "termal_get_session_result",
            "termal_cancel_session",
            "termal_resume_session",
            "termal_wait_delegations",
            "termal_resume_after_delegations",
            "termal_resume_after_test_runs",
            "termal_name_source_root",
            "termal_release_named_root",
            "termal_followup_session",
            "termal_evaluate_acceptance",
            "termal_replay_acceptance_evaluation",
            "termal_submit_review_result",
            "termal_submit_acceptance_evaluation",
            "termal_read_acceptance_evidence",
            "termal_send_to_session",
            "termal_list_sessions",
            "termal_federation_status",
            "termal_list_mailboxes",
            "termal_read_mailbox",
            "termal_read_mailbox_message",
            "termal_acknowledge_mailbox",
            "termal_board_list",
            "termal_board_get",
            "termal_board_set",
        ]
    );
    // The delegation inventory is parent-scoped; termal_list_sessions is the one
    // intentionally broad peer-discovery tool.
    assert_eq!(
        names
            .iter()
            .copied()
            .filter(|name| name.contains("list"))
            .collect::<Vec<_>>(),
        vec![
            "termal_list_delegations",
            "termal_list_sessions",
            "termal_list_mailboxes",
            "termal_board_list"
        ]
    );
}

#[test]
fn delegation_review_result_tool_advertises_bounded_control_plane_semantics() {
    let tools = mcp_tools_list_result();
    let tool = tools["tools"]
        .as_array()
        .expect("tools list should be an array")
        .iter()
        .find(|tool| tool["name"] == TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME)
        .expect("review result tool should be advertised");

    assert_eq!(
        tool["description"],
        TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION
    );
    assert_eq!(tool["annotations"]["readOnlyHint"], false);
    assert_eq!(tool["annotations"]["destructiveHint"], false);
    assert_eq!(tool["annotations"]["idempotentHint"], true);
    assert_eq!(tool["annotations"]["openWorldHint"], false);
    assert_eq!(
        tool["inputSchema"]["properties"]["commandsRun"]["items"]["properties"]["status"]["enum"],
        json!(["success", "error"])
    );
}

#[test]
fn claude_control_plane_tool_identity_requires_the_injected_server_scope() {
    assert_eq!(
        delegation_control_plane_capability_for_claude_tool_name(
            TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME
        ),
        Some(DelegationControlPlaneCapability::SubmitReviewResult)
    );
    assert_eq!(
        delegation_control_plane_capability_for_claude_tool_name(
            "mcp__termal_delegation__termal_submit_review_result"
        ),
        None,
        "a foreign server whose name resembles a normalized alias must not inherit approval"
    );
    assert_eq!(
        delegation_control_plane_capability_for_claude_tool_name(
            TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME
        ),
        None,
        "an unscoped leaf name cannot authenticate the TermAl MCP server"
    );
    assert_eq!(
        delegation_control_plane_capability_for_claude_tool_name("termal_send_to_session"),
        None
    );
}

#[test]
fn delegation_mcp_result_tool_advertises_bounded_full_output_paging() {
    let tools = mcp_tools_list_result();
    let result_tool = tools["tools"]
        .as_array()
        .expect("tools list should be an array")
        .iter()
        .find(|tool| tool["name"] == "termal_get_session_result")
        .expect("result tool should be advertised");

    assert!(
        result_tool["description"]
            .as_str()
            .expect("result tool should have a description")
            .contains("authoritative untruncated child output")
    );
    assert!(
        result_tool["description"]
            .as_str()
            .unwrap()
            .contains("command statuses and child claims are not host-recorded verification")
    );
    assert_eq!(
        result_tool["inputSchema"]["properties"]["outputOffset"]["minimum"],
        0
    );
    assert_eq!(
        result_tool["inputSchema"]["properties"]["outputLimit"]["minimum"],
        256
    );
    assert_eq!(
        result_tool["inputSchema"]["properties"]["outputLimit"]["maximum"],
        8192
    );
    assert_eq!(
        result_tool["inputSchema"]["properties"]["submissionAttempt"]["minimum"],
        1
    );
    assert!(result_tool["inputSchema"]["properties"]["resultId"].is_object());
}

#[test]
fn delegation_mcp_result_tool_pins_the_explicit_attempt_on_packet_and_page_requests() {
    for serving_root in ["session-parent", "session-eligible-reader"] {
        let (base_url, requests, server) = spawn_test_mcp_http_server(2, |request| {
            assert!(
                request
                    .path
                    .contains("submissionAttempt=3&resultId=review-result-abc")
            );
            (
                200,
                json!({"submissionAttempt":3,"resultId":"review-result-abc"}),
            )
        });
        let bridge = TermalDelegationMcpBridge::new(serving_root.to_owned(), base_url).unwrap();
        bridge.tool_get_session_result(json!({"delegationId":"delegation-retained","submissionAttempt":3,"resultId":"review-result-abc"})).unwrap();
        bridge.tool_get_session_result(json!({"delegationId":"delegation-retained","submissionAttempt":3,"resultId":"review-result-abc","outputOffset":256,"outputLimit":256})).unwrap();
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests[0].path,
            format!(
                "/api/sessions/{serving_root}/delegations/delegation-retained/result?submissionAttempt=3&resultId=review-result-abc"
            )
        );
        assert_eq!(
            requests[1].path,
            format!(
                "/api/sessions/{serving_root}/delegations/delegation-retained/result/output?offsetBytes=256&limitBytes=256&submissionAttempt=3&resultId=review-result-abc"
            )
        );
    }
}

#[test]
fn delegation_mcp_result_tool_encodes_query_metacharacters_in_result_identity() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, |_| (200, json!({})));
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url).unwrap();
    for output in [false, true] {
        let mut arguments = json!({
            "delegationId": "delegation-retained",
            "submissionAttempt": 3,
            "resultId": "x&offsetBytes=0 +\"value\""
        });
        if output {
            arguments["outputOffset"] = json!(256);
        }
        bridge.tool_get_session_result(arguments).unwrap();
    }
    server.join().unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert!(
            request
                .path
                .ends_with("submissionAttempt=3&resultId=x%26offsetBytes%3D0%20%2B%22value%22")
        );
        assert!(!request.path.contains("&offsetBytes=0"));
    }
}

#[test]
fn delegation_mcp_result_tool_switches_to_paged_output_when_requested() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "GET");
        if request.path.ends_with("/result") {
            return (
                200,
                json!({ "result": {
                "summary": "compact",
                "baseRevision": "1234567890abcdef1234567890abcdef12345678",
                "worktreePath": "C:/workspace/worker",
                "notes": ["Child-reported native test outcome: unavailable; not host-recorded verification."],
            } }),
            );
        }
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/delegations/delegation-large/result/output?offsetBytes=8192&limitBytes=4096"
        );
        (
            200,
            json!({
                "delegationId": "delegation-large",
                "output": "page",
                "offsetBytes": 8192,
                "nextOffsetBytes": 12288,
                "totalBytes": 20000,
                "complete": false
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let compact = bridge
        .tool_get_session_result(json!({ "delegationId": "delegation-large" }))
        .expect("compact result should succeed");
    assert_eq!(compact["result"]["summary"], "compact");
    assert_eq!(
        compact["result"]["baseRevision"],
        "1234567890abcdef1234567890abcdef12345678"
    );
    assert_eq!(compact["result"]["worktreePath"], "C:/workspace/worker");
    assert_eq!(
        compact["result"]["notes"][0],
        "Child-reported native test outcome: unavailable; not host-recorded verification."
    );

    let page = bridge
        .tool_get_session_result(json!({
            "delegationId": "delegation-large",
            "outputOffset": 8192,
            "outputLimit": 4096
        }))
        .expect("paged output should succeed");
    assert_eq!(page["output"], "page");
    assert_eq!(page["nextOffsetBytes"], 12288);

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_acknowledgement_description_teaches_idempotent_replay() {
    let tools = mcp_tools_list_result();
    let description = tools["tools"]
        .as_array()
        .expect("tools list should be an array")
        .iter()
        .find(|tool| tool["name"] == "termal_acknowledge_mailbox")
        .and_then(|tool| tool["description"].as_str())
        .expect("acknowledgement tool should have a description");

    assert!(description.contains("durable and safe to retry"));
    assert!(description.contains("another acknowledgement advanced the cursor"));
    assert!(description.contains(
        "Legacy expectedProcessedThrough/processedThrough remains a forward-only compare-and-swap"
    ));
}

#[test]
fn delegation_mcp_initialize_reports_tool_capability() {
    let result = mcp_initialize_result();
    assert_eq!(
        result.get("protocolVersion").and_then(Value::as_str),
        Some(TERMAL_DELEGATION_MCP_PROTOCOL_VERSION)
    );
    assert!(result.pointer("/capabilities/tools").is_some());
    assert_eq!(
        result.pointer("/serverInfo/name").and_then(Value::as_str),
        Some(TERMAL_DELEGATION_MCP_SERVER_NAME)
    );
}

#[test]
fn delegation_mcp_configs_bind_parent_session_and_base_url() {
    let command = "C:\\termal\\termal.exe";
    let parent = "session-parent";
    let base_url = "http://127.0.0.1:9999/";

    let claude = termal_delegation_mcp_claude_config_json_with_command(command, parent, base_url);
    let claude: Value = serde_json::from_str(&claude).expect("Claude config should be JSON");
    assert_eq!(
        claude.pointer("/mcpServers/termal-delegation/command"),
        Some(&Value::String(command.to_owned()))
    );
    assert_eq!(
        claude.pointer("/mcpServers/termal-delegation/args/2"),
        Some(&Value::String(parent.to_owned()))
    );
    assert_eq!(
        claude.pointer("/mcpServers/termal-delegation/args/4"),
        Some(&Value::String("http://127.0.0.1:9999".to_owned()))
    );

    let acp = termal_delegation_mcp_acp_servers_with_command(command, parent, base_url);
    assert_eq!(
        acp.pointer("/0/name").and_then(Value::as_str),
        Some(TERMAL_DELEGATION_MCP_SERVER_NAME)
    );
    assert_eq!(
        acp.pointer("/0/command"),
        Some(&Value::String(command.to_owned()))
    );
    assert_eq!(
        acp.pointer("/0/args/2"),
        Some(&Value::String(parent.to_owned()))
    );
    assert_eq!(acp.pointer("/0/env"), Some(&json!([])));

    let codex = termal_delegation_mcp_codex_config_with_command(command, parent, base_url);
    assert_eq!(
        codex.pointer("/mcp_servers/termal-delegation/args/2"),
        Some(&Value::String(parent.to_owned()))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn delegation_mcp_and_cli_remain_runnable_after_host_executable_replacement() {
    const CHILD_ENV: &str = "TERMAL_TEST_REPLACED_EXECUTABLE_CHILD";
    const SOURCE_ENV: &str = "TERMAL_TEST_SOURCE_EXECUTABLE";
    const REPLACE_ENV: &str = "TERMAL_TEST_REPLACE_EXECUTABLE";
    const CLI_MARKER: &str = "TERMAL_TEST_RESOLVED_CLI=";
    let test_name = std::thread::current()
        .name()
        .expect("libtest names the test thread")
        .to_owned();
    if let Some(expected_copy) = std::env::var_os(CHILD_ENV) {
        let original = std::env::current_exe().expect("fixture executable path");
        let source_executable = fs::canonicalize(PathBuf::from(
            std::env::var_os(SOURCE_ENV).expect("parent identifies the original test image"),
        ))
        .unwrap();
        let fixture_directory = original.parent().unwrap().parent().unwrap();
        assert_eq!(original, PathBuf::from(expected_copy));
        assert_ne!(original, source_executable);
        assert_eq!(fixture_directory.parent(), source_executable.parent());
        assert!(fs::symlink_metadata(fixture_directory).unwrap().is_dir());
        let fixture_id = fixture_directory
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("termal-replaced-executable-")
            .expect("fixture directory has its dedicated prefix");
        assert!(Uuid::parse_str(fixture_id).is_ok());
        assert_eq!(original.file_name().unwrap(), "termal-test-host");
        if std::env::var_os(REPLACE_ENV).as_deref() == Some(std::ffi::OsStr::new("1")) {
            fs::remove_file(&original).expect("unlink only the running fixture link");
            fs::write(&original, b"a different installed image")
                .expect("replace the fixture's old executable path");
            assert!(
                !std::env::current_exe().unwrap().exists(),
                "Linux reports the unlinked running image with a deleted path"
            );
        }

        let command = termal_delegation_mcp_current_exe().unwrap();
        let codex = termal_delegation_mcp_codex_config_with_command(
            &command,
            "session-fixture",
            "http://127.0.0.1:9999",
        );
        let shell_env =
            termal_agent_process_env("session-fixture", "http://127.0.0.1:9999").unwrap();
        println!("{CLI_MARKER}{}", shell_env[TERMAL_CLI_ENV]);
        for executable in [
            codex["mcp_servers"][TERMAL_DELEGATION_MCP_SERVER_NAME]["command"]
                .as_str()
                .unwrap(),
            shell_env[TERMAL_CLI_ENV].as_str(),
        ] {
            // A provider is a different executable from the host. Launch through
            // sh so /proc/self/exe would incorrectly select sh, not our image.
            let output = crate::host::command::Command::new("/bin/sh")
                .args(["-c", "exec \"$1\" --list", "termal-client", executable])
                .output()
                .expect("configured command should remain executable");
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains(test_name.as_str()));
        }
        return;
    }

    let source_executable = std::env::current_exe().unwrap();
    // Cargo may put its output on another filesystem. An adjacent fresh
    // directory keeps the hard link on that filesystem without copying bytes.
    let directory = source_executable
        .parent()
        .unwrap()
        .join(format!("termal-replaced-executable-{}", Uuid::new_v4()));
    fs::create_dir(&directory).unwrap();
    let root = TestTempRoot::own(directory);
    for replace in [false, true] {
        let directory = root.join(if replace { "replaced" } else { "ordinary" });
        fs::create_dir(&directory).unwrap();
        let fixture_executable = directory.join("termal-test-host");
        // No writable executable descriptor for another test's fork to inherit.
        fs::hard_link(&source_executable, &fixture_executable)
            .expect("link the test image without changing the real host");
        let output = crate::host::command::Command::new(&fixture_executable)
            .args(["--exact", test_name.as_str(), "--nocapture"])
            .env(CHILD_ENV, &fixture_executable)
            .env(SOURCE_ENV, &source_executable)
            .env(REPLACE_ENV, if replace { "1" } else { "0" })
            .output()
            .expect("start the disposable host image");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("1 passed"));
        if !replace {
            let command = stdout
                .lines()
                .find_map(|line| line.split_once(CLI_MARKER).map(|(_, path)| path))
                .expect("fixture reports its actual CLI command");
            // The resolver process has exited; an ordinary CLI must still run.
            let output = crate::host::command::Command::new("/bin/sh")
                .args(["-c", "exec \"$1\" --list", "termal-client", command])
                .output()
                .expect("ordinary CLI should outlive its resolving host");
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains(test_name.as_str()));
        }
    }
}

#[test]
fn delegation_mcp_acp_server_emits_spec_env_variable_array() {
    let server = TermalDelegationMcpStdioConfig {
        command: "termal".to_owned(),
        args: vec!["delegation-mcp".to_owned()],
        env: BTreeMap::from([
            ("EMPTY".to_owned(), String::new()),
            ("FOO".to_owned(), "bar".to_owned()),
        ]),
    };

    let descriptor = json!(termal_delegation_mcp_acp_server_from_stdio_config(&server));
    let env = descriptor
        .get("env")
        .and_then(Value::as_array)
        .expect("emitted ACP McpServer.env should be an array");

    assert_eq!(env.len(), 2);
    assert!(env.contains(&json!({ "name": "EMPTY", "value": "" })));
    assert!(env.contains(&json!({ "name": "FOO", "value": "bar" })));
    assert!(
        env.iter()
            .all(|variable| { variable.as_object().is_some_and(|object| object.len() == 2) })
    );
}

#[test]
fn delegation_mcp_rejects_path_unsafe_parent_and_delegation_ids() {
    let err = match TermalDelegationMcpBridge::new(
        "session-parent/other".to_owned(),
        "http://127.0.0.1:9999".to_owned(),
    ) {
        Ok(_) => panic!("path-unsafe parent id should be rejected"),
        Err(err) => err,
    };
    assert!(
        err.to_string()
            .contains("delegation MCP serving session id must not contain")
    );

    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:9999".to_owned(),
    )
    .expect("path-safe parent id should be accepted");

    let err = bridge
        .tool_get_session_status(json!({ "delegationId": "delegation-bad/result" }))
        .expect_err("path-unsafe status delegation id should be rejected");
    assert!(
        err.to_string()
            .contains("delegationId must not contain /, \\, ?, #, %, or control characters")
    );

    let err = bridge
        .tool_wait_delegations(json!({
            "delegationIds": ["delegation-good", "delegation-bad?x"],
            "timeoutMs": 1
        }))
        .expect_err("path-unsafe wait delegation id should be rejected before polling");
    assert!(
        err.to_string()
            .contains("delegationIds must not contain /, \\, ?, #, %, or control characters")
    );

    let err = bridge
        .tool_get_session_status(json!({ "delegationId": "delegation%2Fbad" }))
        .expect_err("encoded slash delegation id should be rejected");
    assert!(
        err.to_string()
            .contains("delegationId must not contain /, \\, ?, #, %, or control characters")
    );

    let err = bridge
        .tool_get_session_status(json!({ "delegationId": ".." }))
        .expect_err("navigation-only delegation id should be rejected");
    assert!(err.to_string().contains("delegationId must not be . or .."));
}

#[test]
fn parse_mcp_slash_command_prompt_pins_ui_compatible_shape() {
    let parsed = parse_mcp_slash_command_prompt("/review-code staged -- include tests")
        .expect("valid slash command should parse");
    assert_eq!(parsed.command_name, "review-code");
    assert_eq!(parsed.arguments.as_deref(), Some("staged"));
    assert_eq!(parsed.note.as_deref(), Some("include tests"));

    let parsed = parse_mcp_slash_command_prompt("/review-code   ")
        .expect("trailing whitespace should not prevent parsing");
    assert_eq!(parsed.command_name, "review-code");
    assert_eq!(parsed.arguments, None);
    assert_eq!(parsed.note, None);

    let parsed = parse_mcp_slash_command_prompt("/review-code staged -- include tests\r")
        .expect("trailing carriage return should be trimmed like other trailing whitespace");
    assert_eq!(parsed.command_name, "review-code");
    assert_eq!(parsed.arguments.as_deref(), Some("staged"));
    assert_eq!(parsed.note.as_deref(), Some("include tests"));

    for prompt in [
        " /review-code",
        "/ review-code",
        "/",
        "/review/local",
        "/review-code\nextra",
        "/review-code\rextra",
        "review-code",
    ] {
        assert!(
            parse_mcp_slash_command_prompt(prompt).is_none(),
            "`{prompt}` should not be treated as an MCP slash command"
        );
    }
}

#[test]
fn split_mcp_agent_command_tail_pins_note_separator_edges() {
    let cases = [
        ("", None, None),
        ("staged", Some("staged"), None),
        (
            "staged -- include tests",
            Some("staged"),
            Some("include tests"),
        ),
        ("--", None, None),
        ("  --  ", None, None),
        ("-- include tests", None, Some("include tests")),
        ("staged --", Some("staged"), None),
        ("staged -- -- second", Some("staged"), Some("-- second")),
        ("staged ---x", Some("staged ---x"), None),
        (
            "compare `git diff --no-index -- <round1> <current>`",
            Some("compare `git diff --no-index -- <round1> <current>`"),
            None,
        ),
        (
            "compare `git diff -- a b` -- include tests",
            Some("compare `git diff -- a b`"),
            Some("include tests"),
        ),
        (
            "compare ``literal ` -- example`` -- include tests",
            Some("compare ``literal ` -- example``"),
            Some("include tests"),
        ),
        (
            "unfinished `git diff -- a b",
            Some("unfinished `git diff -- a b"),
            None,
        ),
        ("`` -- note", Some("`` -- note"), None),
        (
            "compare `a -- b` and `c -- d` -- note",
            Some("compare `a -- b` and `c -- d`"),
            Some("note"),
        ),
        (
            "review → `diff -- a b`",
            Some("review → `diff -- a b`"),
            None,
        ),
        (
            "staged-- include tests",
            Some("staged-- include tests"),
            None,
        ),
        (
            "  staged   --   include tests  ",
            Some("staged"),
            Some("include tests"),
        ),
        (
            "\tstaged\t--\tinclude tests\t",
            Some("staged"),
            Some("include tests"),
        ),
        ("\u{2003}staged\u{2003}", Some("staged"), None),
        (
            "staged\u{2003}--\u{2003}include tests",
            Some("staged\u{2003}--\u{2003}include tests"),
            None,
        ),
    ];

    for (tail, expected_arguments, expected_note) in cases {
        let (arguments, note) = split_mcp_agent_command_tail(tail);
        assert_eq!(
            arguments.as_deref(),
            expected_arguments,
            "arguments mismatch for `{tail}`"
        );
        assert_eq!(note.as_deref(), expected_note, "note mismatch for `{tail}`");
    }
}

#[test]
fn delegation_mcp_indexed_child_with_null_marker_is_not_a_root_peer() {
    let session = json!({
        "id": "session-indexed-child",
        "name": "Reattached reviewer",
        "parentDelegationId": null
    });
    let delegation_child_ids = HashSet::from(["session-indexed-child"]);

    assert!(
        !is_root_peer_session(&session, &delegation_child_ids),
        "the durable delegation-child index must deny root eligibility even while link repair has not restored the redundant parent marker"
    );
}

#[test]
fn delegation_mcp_list_sessions_returns_root_sessions_only() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/state");
        (
            200,
            json!({
                "sessions": [
                    { "id": "session-root-a", "name": "HelloMe", "agent": "Codex", "status": "idle", "workdir": "C:/a", "preview": "hi" },
                    { "id": "session-root-b", "name": "HelloMe2", "agent": "Codex", "status": "active", "workdir": "C:/b", "preview": "yo" },
                    { "id": "session-child", "name": "Codex /review-code", "agent": "Codex", "status": "idle", "parentDelegationId": "delegation-x" },
                    { "id": "session-child-unlinked", "name": "Leaked child", "agent": "Codex", "status": "idle" }
                ],
                "delegations": [
                    { "id": "delegation-y", "childSessionId": "session-child-unlinked" }
                ]
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_list_sessions(json!({}))
        .expect("list should succeed");
    let sessions = response
        .get("sessions")
        .and_then(Value::as_array)
        .expect("sessions should be an array");
    let ids = sessions
        .iter()
        .filter_map(|session| session.get("sessionId").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["session-root-a", "session-root-b"]);
    assert_eq!(sessions[1]["name"], "HelloMe2");
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_hides_and_rejects_peer_tools_for_delegation_child() {
    let state_snapshot =
        serialized_delegation_child_state("session-parent", DelegationMode::Reviewer);
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/state");
        (200, state_snapshot.clone())
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    // tools/list omits the peer tools for a delegation-child caller...
    let names = bridge
        .tools_list_for_caller()
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect::<Vec<_>>();
    assert!(!names.iter().any(|name| name == "termal_send_to_session"));
    assert!(!names.iter().any(|name| name == "termal_list_sessions"));
    assert!(
        names
            .iter()
            .any(|name| name == "termal_submit_review_result"),
        "delegation children should receive only the dedicated result submission capability"
    );
    assert!(
        names.iter().any(|name| name == "termal_spawn_session"),
        "delegation tools stay available to children"
    );
    assert!(
        names.iter().any(|name| name == "termal_list_delegations"),
        "parent-scoped delegation recovery stays available to children"
    );

    // ...and invoking one through the dispatch is rejected.
    let err = bridge
        .handle_tool_call(json!({
            "name": "termal_send_to_session",
            "arguments": { "sessionId": "session-x", "message": "hi" }
        }))
        .expect_err("a delegation child must not invoke a peer tool");
    assert!(
        err.to_string().contains("root sessions"),
        "error should explain the root-only restriction: {err}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_hides_and_rejects_peer_tools_for_unlinked_durable_child() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/state");
        (
            200,
            json!({
                "sessions": [
                    { "id": "session-parent", "name": "Reattached reviewer" }
                ],
                "delegations": [
                    {
                        "id": "delegation-x",
                        "childSessionId": "session-parent",
                        "mode": "reviewer",
                        "reviewResultRequired": true
                    }
                ]
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let names = bridge
        .tools_list_for_caller()
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect::<Vec<_>>();
    assert!(!names.iter().any(|name| name == "termal_send_to_session"));
    assert!(!names.iter().any(|name| name == "termal_list_sessions"));
    assert!(
        names
            .iter()
            .any(|name| name == "termal_submit_review_result")
    );

    let err = bridge
        .handle_tool_call(json!({
            "name": "termal_send_to_session",
            "arguments": { "sessionId": "session-x", "message": "hi" }
        }))
        .expect_err("a durable delegation child must not invoke a peer tool");
    assert!(
        err.to_string().contains("root sessions"),
        "error should explain the root-only restriction: {err}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_hides_and_rejects_review_submission_for_non_reviewer_child() {
    for mode in [DelegationMode::Explorer, DelegationMode::Worker] {
        let child_session_id = format!("session-non-reviewer-{mode:?}").to_lowercase();
        let state_snapshot = serialized_delegation_child_state(&child_session_id, mode);
        let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/state");
            (200, state_snapshot.clone())
        });
        let bridge = TermalDelegationMcpBridge::new(child_session_id, base_url)
            .expect("bridge should initialize");

        let tools = bridge.tools_list_for_caller();
        let names = tools["tools"]
            .as_array()
            .expect("tools should be an array")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect::<Vec<_>>();
        assert!(
            !names.contains(&TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME),
            "{mode:?} child must not receive structured review submission"
        );
        let error = bridge
            .handle_tool_call(json!({
                "name": TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
                "arguments": {}
            }))
            .expect_err(&format!(
                "{mode:?} child must not invoke structured review submission"
            ));
        assert!(
            error.to_string().contains("reviewer child"),
            "{mode:?} rejection should explain reviewer-child authority: {error}"
        );
        server
            .join()
            .unwrap_or_else(|_| panic!("{mode:?} test server should join"));
    }
}

#[test]
fn delegation_mcp_acceptance_submission_tool_is_scoped_to_evaluator_children() {
    // (mode, the broad-state capability bit, whether the tool is offered)
    for (mode, capability, offered) in [
        (DelegationMode::Evaluator, Some(true), true),
        (DelegationMode::Evaluator, Some(false), false),
        (DelegationMode::Evaluator, None, false),
        (DelegationMode::Reviewer, Some(true), false),
        (DelegationMode::Explorer, None, false),
    ] {
        let mut snapshot = serialized_delegation_child_state("evaluator-child", mode);
        let delegation = snapshot["delegations"][0].as_object_mut().unwrap();
        delegation.remove("acceptanceEvaluationAllowed");
        if let Some(value) = capability {
            delegation.insert("acceptanceEvaluationAllowed".to_owned(), json!(value));
        }
        let (base_url, _, server) =
            spawn_test_mcp_http_server(if offered { 2 } else { 1 }, move |request| {
                if request.method == "GET" {
                    assert_eq!(request.path, "/api/state");
                    (200, snapshot.clone())
                } else {
                    assert!(offered, "unauthorized submission reached the backend");
                    assert_eq!(
                        request.path,
                        "/api/sessions/evaluator-child/acceptance-evaluation"
                    );
                    let body: Value = serde_json::from_str(&request.body).unwrap();
                    assert_eq!(body["verdicts"][0]["criterion"], 1);
                    (200, json!({"recordedAt": "now"}))
                }
            });
        let bridge = TermalDelegationMcpBridge::new("evaluator-child".into(), base_url).unwrap();
        let names = bridge.tools_list_for_caller()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        assert_eq!(
            names
                .iter()
                .any(|name| name == TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME),
            offered,
            "{mode:?} {capability:?}"
        );
        if mode == DelegationMode::Evaluator {
            assert!(
                !names
                    .iter()
                    .any(|name| name == TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME),
                "an evaluator never receives the reviewer-only tools"
            );
        }
        let result = bridge.handle_tool_call(json!({
            "name": TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
            "arguments": {"schemaVersion": 1, "verdicts": [{
                "criterion": 1, "verdict": "fail", "rationale": "Checked and found it missing."
            }]}
        }));
        assert_eq!(result.is_ok(), offered, "{mode:?} {capability:?}");
        if let Err(error) = result {
            assert!(error.to_string().contains("acceptance evaluator child"));
        }
        server.join().unwrap();
    }
}

// A lost HTTP response leaves the tracker write unknown: the evaluator is told
// the one thing that is safe, never to try other verdicts.
#[test]
fn delegation_mcp_acceptance_submission_transport_failure_prescribes_the_same_verdicts() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let bridge = TermalDelegationMcpBridge::new("evaluator-child".into(), base_url).unwrap();
    let message = bridge
        .tool_submit_acceptance_evaluation(json!({"schemaVersion": 1, "verdicts": [{
            "criterion": 1, "verdict": "fail", "rationale": "Checked and found it missing."
        }]}))
        .expect_err("nothing is listening")
        .to_string();
    assert!(
        message.contains("outcome is unknown")
            && message.contains("Submit exactly the same verdicts again")
            && message.contains("/api/sessions/evaluator-child/acceptance-evaluation"),
        "{message}"
    );
}

#[test]
fn delegation_mcp_evaluate_acceptance_is_listed_and_forwards_to_the_caller_endpoint() {
    let tools = mcp_tools_list_result();
    let tool = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME)
        .expect("the request tool should be advertised");
    assert_eq!(
        tool["description"],
        TERMAL_EVALUATE_ACCEPTANCE_TOOL_DESCRIPTION
    );
    assert_eq!(tool["inputSchema"]["required"], json!(["workRef"]));
    assert_eq!(
        tool["inputSchema"]["properties"]["agent"]["enum"],
        json!(["Codex", "Claude"])
    );
    // Agents never spawn evaluators through the general spawn tool.
    let spawn = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "termal_spawn_session")
        .unwrap();
    assert_eq!(
        spawn["inputSchema"]["properties"]["mode"]["enum"],
        json!(["reviewer", "explorer", "worker"])
    );

    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-root/acceptance-evaluations"
        );
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body, json!({"workRef": "w-task", "agent": "Claude"}));
        (
            201,
            json!({"mode": "independent_session", "workRef": "w-task"}),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-root".to_owned(), base_url).unwrap();
    let result = bridge
        .handle_tool_call(json!({
            "name": TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
            "arguments": {"workRef": "w-task", "agent": "Claude"}
        }))
        .expect("the request should reach the caller's endpoint");
    assert_eq!(result["isError"], false);
    server.join().unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(
        bridge
            .handle_tool_call(
                json!({"name": TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME, "arguments": {}})
            )
            .unwrap_err()
            .to_string()
            .contains("workRef is required")
    );
}

#[test]
fn delegation_mcp_submit_review_result_forwards_only_to_child_endpoint() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-reviewer/delegation-review-result"
        );
        let body: Value =
            serde_json::from_str(&request.body).expect("review result body should parse");
        assert_eq!(body["schemaVersion"], 1);
        assert_eq!(body["status"], "completed");
        assert_eq!(body["findings"][0]["severity"], "High");
        (
            202,
            json!({
                "mailboxId": "mailbox-review",
                "messageId": "mailbox-message-review",
                "sequence": 1,
                "unreadDepth": 1,
                "notificationDisposition": "durableButNotWoken",
                "duplicate": false
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-reviewer".to_owned(), base_url)
        .expect("bridge should initialize");
    let response = bridge
        .tool_submit_review_result(json!({
            "schemaVersion": 1,
            "status": "completed",
            "summary": "One high issue.",
            "findings": [{
                "severity": "High",
                "file": "src/example.rs",
                "line": 7,
                "message": "Example finding"
            }],
            "commandsRun": [],
            "filesInspected": ["src/example.rs"],
            "notes": [],
            "suggestedTrackerUpdates": []
        }))
        .expect("structured result should reach the dedicated endpoint");
    assert_eq!(response["notificationDisposition"], "durableButNotWoken");
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_caller_eligibility_fails_closed_without_caching_transport_failure() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let handler_attempts = attempts.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/state");
        if handler_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                503,
                json!({ "error": "temporary eligibility lookup failure" }),
            )
        } else {
            (
                200,
                json!({
                    "sessions": [
                        { "id": "session-parent", "name": "Root coordinator" }
                    ],
                    "delegations": []
                }),
            )
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let first_names = bridge.tools_list_for_caller()["tools"]
        .as_array()
        .expect("tools should be an array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    assert!(
        !first_names
            .iter()
            .any(|name| name == "termal_send_to_session"),
        "uncertain caller eligibility must fail closed"
    );

    for _ in 0..2 {
        let recovered_names = bridge.tools_list_for_caller()["tools"]
            .as_array()
            .expect("tools should be an array")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        assert!(
            recovered_names
                .iter()
                .any(|name| name == "termal_send_to_session"),
            "a successful root classification should recover and then cache"
        );
        assert!(
            !recovered_names
                .iter()
                .any(|name| name == "termal_submit_review_result"),
            "root sessions must not see the child-only review submission tool"
        );
    }

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2,
        "the failed lookup must not cache, while the successful lookup must"
    );
}

#[test]
fn delegation_mcp_caller_eligibility_recovers_after_parent_becomes_visible() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let handler_attempts = attempts.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/state");
        if handler_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                200,
                json!({
                    "sessions": [],
                    "delegations": []
                }),
            )
        } else {
            (
                200,
                json!({
                    "sessions": [
                        { "id": "session-parent", "name": "Visible parent" }
                    ],
                    "delegations": []
                }),
            )
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let first_names = bridge.tools_list_for_caller()["tools"]
        .as_array()
        .expect("tools should be an array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    assert!(
        !first_names
            .iter()
            .any(|name| name == "termal_send_to_session"),
        "a hidden caller omitted from state must fail closed before promotion"
    );

    for _ in 0..2 {
        let promoted_names = bridge.tools_list_for_caller()["tools"]
            .as_array()
            .expect("tools should be an array")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        assert!(
            promoted_names
                .iter()
                .any(|name| name == "termal_send_to_session"),
            "the promoted visible root should recover and then cache"
        );
    }

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2,
        "missing callers must not cache, while a present root classification must"
    );
}

#[test]
fn delegation_mcp_send_to_session_resolves_name_across_projects() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/state") => (
                200,
                json!({
                    "sessions": [
                        { "id": "session-kadry", "name": "Kadry", "projectId": "project-kadry" },
                        { "id": "session-legal", "name": "LegalCodex", "projectId": "project-rincon" }
                    ]
                }),
            ),
            ("POST", "/api/sessions/session-parent/mailboxes/send") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("send body should be JSON");
                assert_eq!(body["targetSessionId"], "session-legal");
                assert_eq!(body["message"], "hi legal");
                assert_eq!(body["idempotencyKey"], "legal-1");
                (
                    202,
                    json!({
                        "mailboxId": "mailbox-1",
                        "messageId": "mailbox-message-1",
                        "sequence": 1,
                        "unreadDepth": 1,
                        "notificationDisposition": "deliveredToIdleSession",
                        "duplicate": false,
                        "senderProcessedThrough": 1,
                        "senderCursorAdvanced": true
                    }),
                )
            }
            _ => (
                404,
                json!({ "error": format!("unexpected {} {}", request.method, request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_send_to_session(json!({
            "sessionId": "LegalCodex",
            "message": "hi legal",
            "idempotencyKey": "legal-1"
        }))
        .expect("send by name should resolve + deliver");
    assert_eq!(response["sessionId"], "session-legal");
    assert_eq!(response["resolvedFrom"], "LegalCodex");
    assert_eq!(response["mailboxId"], "mailbox-1");
    assert_eq!(
        response["notificationDisposition"],
        "deliveredToIdleSession"
    );
    assert_eq!(response["duplicate"], false);
    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), 2);
}

#[test]
fn delegation_mcp_send_to_session_unknown_name_errors() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.path, "/api/state");
        (
            200,
            json!({ "sessions": [ { "id": "session-a", "name": "Alpha", "projectId": "p" } ] }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let err = bridge
        .tool_send_to_session(json!({
            "sessionId": "Nonexistent",
            "message": "hi",
            "idempotencyKey": "unknown-1"
        }))
        .expect_err("unknown name should error");
    assert!(
        err.to_string().contains("termal_list_sessions"),
        "error should guide to termal_list_sessions: {err}"
    );
    server.join().expect("test server should join");
}

// Exact ids take the sustained-traffic fast path: the backend authoritatively validates
// peer eligibility, so the bridge must not serialize /api/state before every append.
#[test]
fn delegation_mcp_send_to_session_posts_message_to_target() {
    let idempotency_key = r"peer/1?#%\stable";
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/sessions/session-parent/mailboxes/send") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("send body should be JSON");
                assert_eq!(body["targetSessionId"], "session-peer");
                assert_eq!(body["message"], "hello peer");
                assert_eq!(body["idempotencyKey"], idempotency_key);
                (
                    202,
                    json!({
                        "mailboxId": "mailbox-1",
                        "messageId": "mailbox-message-1",
                        "sequence": 1,
                        "unreadDepth": 1,
                        "notificationDisposition": "queuedBehindActiveTurn",
                        "duplicate": false,
                        "senderProcessedThrough": 1,
                        "senderCursorAdvanced": true
                    }),
                )
            }
            _ => (
                404,
                json!({ "error": format!("unexpected {} {}", request.method, request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_send_to_session(json!({
            "sessionId": "session-peer",
            "message": "hello peer",
            "idempotencyKey": idempotency_key
        }))
        .expect("send-to-session should succeed");

    assert_eq!(response["sessionId"], "session-peer");
    assert_eq!(response["mailboxId"], "mailbox-1");
    assert_eq!(
        response["notificationDisposition"],
        "queuedBehindActiveTurn"
    );
    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
}

#[test]
fn delegation_mcp_exact_id_burst_fetches_caller_eligibility_once() {
    const BURST_SIZE: usize = 32;
    let sequence = Arc::new(AtomicUsize::new(0));
    let handler_sequence = sequence.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(BURST_SIZE + 1, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/state") => (
                200,
                json!({
                    "sessions": [
                        { "id": "session-parent", "name": "Root coordinator" }
                    ],
                    "delegations": []
                }),
            ),
            ("POST", "/api/sessions/session-parent/mailboxes/send") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("send body should be JSON");
                assert_eq!(body["targetSessionId"], "session-peer");
                let next = handler_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                assert_eq!(body["idempotencyKey"], format!("burst-{next}"));
                (
                    202,
                    json!({
                        "mailboxId": "mailbox-1",
                        "messageId": format!("mailbox-message-{next}"),
                        "sequence": next,
                        "unreadDepth": next,
                        "notificationDisposition": "queuedBehindActiveTurn",
                        "duplicate": false,
                        "senderProcessedThrough": next,
                        "senderCursorAdvanced": true
                    }),
                )
            }
            _ => (
                404,
                json!({ "error": format!("unexpected {} {}", request.method, request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    for expected_sequence in 1..=BURST_SIZE {
        let tool_result = bridge
            .handle_tool_call(json!({
                "name": "termal_send_to_session",
                "arguments": {
                    "sessionId": "session-peer",
                    "message": format!("burst message {expected_sequence}"),
                    "idempotencyKey": format!("burst-{expected_sequence}")
                }
            }))
            .expect("every exact-id burst send should return its receipt");
        let receipt: Value = serde_json::from_str(
            tool_result["content"][0]["text"]
                .as_str()
                .expect("tool result should contain receipt JSON"),
        )
        .expect("tool receipt should decode");
        assert_eq!(receipt["sequence"], expected_sequence);
        assert_eq!(receipt["duplicate"], false);
    }

    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), BURST_SIZE + 1);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method == "GET" && request.path == "/api/state")
            .count(),
        1,
        "caller eligibility should be cached for the bridge lifetime: {requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| {
                request.method == "POST" && request.path.ends_with("/mailboxes/send")
            })
            .count(),
        BURST_SIZE
    );
}

#[test]
fn delegation_mcp_send_timeout_reports_unknown_outcome_and_safe_retry() {
    let (base_url, request_rx, release_server, server) =
        spawn_test_mcp_http_server_without_response();
    // The production client exposes one total request deadline, not a separate
    // response-read deadline. Use enough headroom that full-suite scheduling,
    // connect, and request upload cannot become the condition under test; the
    // server handshake below proves the request arrived before it withholds
    // the response.
    // No wake budget either, so the send waits that deadline alone.
    let bridge = TermalDelegationMcpBridge::new_with_timeout(
        "session-parent".to_owned(),
        base_url,
        Duration::from_secs(5),
    )
    .expect("bridge should initialize")
    .with_turn_delivery_budget(Duration::ZERO);

    let client = thread::spawn(move || {
        bridge.tool_send_to_session(json!({
            "sessionId": "session-peer",
            "message": "durable intent",
            "idempotencyKey": "timeout-retry-1"
        }))
    });
    let observed_request = request_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("server should observe the request before holding its response");
    let result = client.join().expect("test client should join");
    release_server
        .send(())
        .expect("test response hold should release");
    let request = server
        .join()
        .expect("test server should join")
        .expect("test server should receive the request");
    assert_eq!(request.path, observed_request.path);
    let err = result.expect_err("missing response must report a transport timeout");
    let message = err.to_string();
    assert!(
        message.contains("append outcome is unknown"),
        "committed-vs-uncommitted ambiguity must be explicit: {message}"
    );
    assert!(
        message.contains("same idempotencyKey"),
        "the diagnostic must prescribe the safe recovery path: {message}"
    );
    assert!(
        message.contains("POST /api/sessions/session-parent/mailboxes/send")
            && message.contains("timed out after"),
        "the diagnostic must retain route and transport classification: {message}"
    );
    // It names the send's whole allowance, not what its last attempt had left.
    assert!(
        message.contains("timed out after 5s while"),
        "the diagnostic must name the configured wait: {message}"
    );

    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/sessions/session-parent/mailboxes/send");
}

#[test]
fn delegation_mcp_send_unusable_success_prescribes_same_key_retry() {
    for body in [
        "{".to_owned(),
        json!({
            "mailboxId": "mailbox-1",
            "messageId": "mailbox-message-1"
        })
        .to_string(),
    ] {
        let (base_url, server) = spawn_test_mcp_http_server_with_raw_response(202, body);
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
            .expect("bridge should initialize");

        let error = bridge
            .tool_send_to_session(json!({
                "sessionId": "session-peer",
                "message": "durable intent",
                "idempotencyKey": "unusable-success-1"
            }))
            .expect_err("an unusable successful response must be an unknown outcome");
        let message = error.to_string();
        assert!(
            message.contains("append outcome is unknown")
                && message.contains("same idempotencyKey")
                && message.contains("unusable successful response"),
            "send decode/shape failures must retain the safe retry prescription: {message}"
        );
        server.join().expect("test server should join");
    }
}

#[test]
fn delegation_mcp_send_preserves_retryable_backend_details() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |_request| {
        (
            503,
            json!({
                "error": "mailbox storage is temporarily busy; retry the same request"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let error = bridge
        .tool_send_to_session(json!({
            "sessionId": "session-peer",
            "message": "durable intent",
            "idempotencyKey": "busy-1"
        }))
        .expect_err("backend admission exhaustion must stay typed");
    assert_eq!(
        error.to_string(),
        "TermAl delegation API returned 503 Service Unavailable: mailbox storage is temporarily busy; retry the same request"
    );
    server.join().expect("test server should join");
}

// `sessionId` is interpolated into the request path, and the `url` crate resolves
// dot segments — so an unvalidated `session-`-prefixed reference turned
// termal_send_to_session into a POST primitive against arbitrary routes. The path
// validator must reject the traversal shape BEFORE any request is issued.
// Neuter-verified: swapping `required_path_identifier` back to `required_string` makes
// this fail (the reference reaches the resolver instead of being rejected outright).
#[test]
fn delegation_mcp_send_to_session_rejects_path_traversal_reference() {
    // Zero expected requests: rejection must happen before any HTTP call.
    let (base_url, requests, server) = spawn_test_mcp_http_server(0, move |request| {
        (
            500,
            json!({ "error": format!("no request expected: {} {}", request.method, request.path) }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    for reference in [
        "session-x/../../sessions/victim/stop#",
        "session-x/../../sessions/victim/stop",
        "session-a%2f..%2fvictim",
        "../session-victim",
        "session-x\\..\\victim",
    ] {
        let err = bridge
            .tool_send_to_session(json!({
                "sessionId": reference,
                "message": "hi",
                "idempotencyKey": "traversal-1"
            }))
            .expect_err("a path-traversal reference must be rejected");
        assert!(
            err.to_string().contains("sessionId must not contain"),
            "reference `{reference}` should be rejected by the path validator: {err}"
        );
    }

    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert!(
        requests.is_empty(),
        "a rejected reference must not reach the backend: {requests:?}"
    );
}

// Exact-id sends intentionally skip target discovery, so the backend remains
// the authoritative root-only boundary. This fixture pins exact pass-through
// formatting using the production error text; the actual backend eligibility
// behavior is exercised by `mailbox_backend_rejects_exact_delegation_child_target_before_append`.
#[test]
fn delegation_mcp_send_to_session_rejects_delegation_child_and_self_targets() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.path, "/api/sessions/session-parent/mailboxes/send");
        (
            400,
            json!({
                "error": "target must be a local root session"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let child_err = bridge
        .tool_send_to_session(json!({
            "sessionId": "session-child",
            "message": "hi",
            "idempotencyKey": "child-1"
        }))
        .expect_err("a delegation child must not be a peer target");
    assert!(
        child_err.to_string().contains(
            "TermAl delegation API returned 400 Bad Request: target must be a local root session"
        ),
        "the production backend error text must survive the bridge: {child_err}"
    );

    let unlinked_child_err = bridge
        .tool_send_to_session(json!({
            "sessionId": "session-child-unlinked",
            "message": "hi",
            "idempotencyKey": "unlinked-child-1"
        }))
        .expect_err("a child named only by the durable delegation row must not be a peer target");
    assert!(
        unlinked_child_err
            .to_string()
            .contains("target must be a local root session"),
        "the backend error must pass through for an exact child id: {unlinked_child_err}"
    );

    let self_err = bridge
        .tool_send_to_session(json!({
            "sessionId": "session-parent",
            "message": "hi",
            "idempotencyKey": "self-1"
        }))
        .expect_err("a session must not peer-message itself");
    assert!(
        self_err.to_string().contains("is this session"),
        "self target should be rejected explicitly: {self_err}"
    );

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2,
        "self-target rejection must remain local while child ids reach backend validation"
    );
}

#[test]
fn delegation_mcp_acknowledgement_preserves_backend_conflict_details() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/mailboxes/mailbox-1/acknowledge"
        );
        (
            409,
            json!({
                "error": "mailbox acknowledgement conflict: processedThrough no longer equals 35"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let err = bridge
        .tool_acknowledge_mailbox(json!({
            "mailboxId": "mailbox-1",
            "expectedProcessedThrough": 35,
            "processedThrough": 62
        }))
        .expect_err("stale acknowledgement must conflict");
    assert_eq!(
        err.to_string(),
        "TermAl delegation API returned 409 Conflict: mailbox acknowledgement conflict: processedThrough no longer equals 35"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_acknowledgement_timeout_prescribes_cursor_reconciliation() {
    let (base_url, request_rx, release_server, server) =
        spawn_test_mcp_http_server_without_response();
    // See the send-timeout test: this isolates response loss from local
    // scheduling/connect time, and the channel handshake carries the proof.
    let bridge = TermalDelegationMcpBridge::new_with_timeout(
        "session-parent".to_owned(),
        base_url,
        Duration::from_secs(5),
    )
    .expect("bridge should initialize");

    let client = thread::spawn(move || {
        bridge.tool_acknowledge_mailbox(json!({
            "mailboxId": "mailbox-1",
            "expectedProcessedThrough": 35,
            "processedThrough": 62
        }))
    });
    let observed_request = request_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("server should observe the request before holding its response");
    let result = client.join().expect("test client should join");
    release_server
        .send(())
        .expect("test response hold should release");
    let request = server
        .join()
        .expect("test server should join")
        .expect("test server should receive the request");
    assert_eq!(request.path, observed_request.path);
    let err = result.expect_err("missing acknowledgement response must report an unknown outcome");
    let message = err.to_string();
    assert!(
        message.contains("cursor outcome is unknown")
            && message.contains("termal_read_mailbox with afterSequence omitted")
            && message.contains("expectedProcessedThrough"),
        "acknowledgement transport diagnostics must prescribe cursor reconciliation: {message}"
    );
    assert!(
        message.contains("POST /api/sessions/session-parent/mailboxes/mailbox-1/acknowledge")
            && message.contains("timed out after"),
        "the route and timeout classification must survive: {message}"
    );
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.path,
        "/api/sessions/session-parent/mailboxes/mailbox-1/acknowledge"
    );
}

#[test]
fn delegation_mcp_acknowledgement_unusable_success_prescribes_cursor_reconciliation() {
    for body in [
        "{".to_owned(),
        json!({
            "id": "mailbox-1",
            "participants": []
        })
        .to_string(),
    ] {
        let (base_url, server) = spawn_test_mcp_http_server_with_raw_response(200, body);
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
            .expect("bridge should initialize");

        let error = bridge
            .tool_acknowledge_mailbox(json!({
                "mailboxId": "mailbox-1",
                "expectedProcessedThrough": 35,
                "processedThrough": 62
            }))
            .expect_err("an unusable successful acknowledgement must be an unknown outcome");
        let message = error.to_string();
        assert!(
            message.contains("cursor outcome is unknown")
                && message.contains("termal_read_mailbox with afterSequence omitted")
                && message.contains("expectedProcessedThrough")
                && message.contains("unusable successful response"),
            "ack decode/shape failures must prescribe cursor reconciliation: {message}"
        );
        server.join().expect("test server should join");
    }
}

#[test]
fn delegation_mcp_mailbox_tools_list_read_exact_and_acknowledge() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(4, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/sessions/session-parent/mailboxes?includeRelayAvailability=true") => (
                200,
                json!([{
                    "id": "mailbox-1",
                    "participants": [],
                    "latestSequence": 3,
                    "unreadCount": 2
                }]),
            ),
            ("POST", "/api/sessions/session-parent/mailboxes/mailbox-1/read") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("read body should be JSON");
                assert_eq!(body["afterSequence"], 1);
                assert_eq!(body["limit"], 25);
                (
                    200,
                    json!({
                        "afterSequence": 1,
                        "processedThrough": 1,
                        "messages": [{
                            "id": "mailbox-message-2", "mailboxId": "mailbox-1", "sequence": 2,
                            "senderSessionId": "session-peer", "senderName": "Peer",
                            "targetSessionId": "session-parent", "targetName": "Parent",
                            "createdAt": "2026-09-05T00:00:00Z", "class": "routine",
                            "body": "reply", "notificationState": "queuedBehindActiveTurn"
                        }]
                    }),
                )
            }
            ("GET", "/api/sessions/session-parent/mailbox-messages/mailbox-message-2") => {
                (200, json!({ "id": "mailbox-message-2", "sequence": 2 }))
            }
            ("POST", "/api/sessions/session-parent/mailboxes/mailbox-1/acknowledge") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("ack body should be JSON");
                assert_eq!(body["expectedProcessedThrough"], 1);
                assert_eq!(body["processedThrough"], 3);
                (
                    200,
                    json!({
                        "id": "mailbox-1",
                        "participants": [],
                        "latestSequence": 3,
                        "unreadCount": 0
                    }),
                )
            }
            _ => (
                404,
                json!({ "error": format!("unexpected {} {}", request.method, request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let listed = bridge
        .tool_list_mailboxes(json!({}))
        .expect("mailboxes should list");
    assert_eq!(listed["mailboxes"][0]["id"], "mailbox-1");
    let range = bridge
        .tool_read_mailbox(json!({
            "mailboxId": "mailbox-1",
            "afterSequence": 1,
            "limit": 25
        }))
        .expect("mailbox range should read");
    assert_eq!(range["messages"][0]["sequence"], 2);
    let exact = bridge
        .tool_read_mailbox_message(json!({
            "messageId": "mailbox-message-2"
        }))
        .expect("exact mailbox message should read");
    assert_eq!(exact["sequence"], 2);
    let ack = bridge
        .tool_acknowledge_mailbox(json!({
            "mailboxId": "mailbox-1",
            "expectedProcessedThrough": 1,
            "processedThrough": 3
        }))
        .expect("mailbox acknowledgement should succeed");
    assert_eq!(ack["unreadCount"], 0);

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        4
    );
}

#[test]
fn delegation_mcp_mailbox_relay_list_preserves_unavailable_home_without_fabricating_counts() {
    let expected = json!({"mailboxes":[{"id":"mailbox-local","participants":[],"unreadCount":1,"latestSequence":1}],
        "unavailableRelayHomes":[{"home":{"host":{"hostId":"home","hostGeneration":1},"storeId":"store"},
            "availability":"unavailable_unverified","status":503,"error":"home unavailable"}],
        "unavailableCentralDomain":{"central":{"hostId":"central","hostGeneration":1},
            "availability":"unavailable_unverified","status":409,"error":"domain authority changed"}});
    let response = expected.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/mailboxes?includeRelayAvailability=true"
        );
        (200, response.clone())
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
    assert_eq!(bridge.tool_list_mailboxes(json!({})).unwrap(), expected);
    server.join().unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
}

#[test]
fn delegation_mcp_spawn_session_posts_parent_scoped_request() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/sessions/session-parent/delegations");
        let body: Value = serde_json::from_str(&request.body).expect("spawn body should be JSON");
        assert_eq!(body["prompt"], "Review this patch");
        assert_eq!(body["title"], "Codex review");
        assert_eq!(body["cwd"], "C:\\repo");
        assert_eq!(body["agent"], "Codex");
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(body["mode"], "reviewer");
        assert_eq!(body.pointer("/writePolicy/kind"), Some(&json!("readOnly")));
        (
            200,
            json!({
                "delegation": {
                    "id": "delegation-one",
                    "status": "running"
                },
                "childSessionId": "session-child"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_spawn_session(json!({
            "prompt": "Review this patch",
            "title": "Codex review",
            "cwd": "C:\\repo",
            "agent": "Codex",
            "model": "gpt-5.4",
            "mode": "reviewer",
            "writePolicy": { "kind": "readOnly" }
        }))
        .expect("spawn should post delegation request");

    assert_eq!(
        response.pointer("/delegation/id"),
        Some(&json!("delegation-one"))
    );
    assert_eq!(response["childSessionId"], "session-child");
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_spawn_session_rejects_invalid_projection_option_before_post() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, |_| {
        (
            200,
            json!({
                "delegation": {"id": "delegation-one"},
                "childSession": {"id": "session-child"}
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
    for invalid in [json!("yes"), json!(null), json!(1), json!({})] {
        let error = bridge
            .tool_spawn_session(json!({
                "prompt": "Review", "includeSession": invalid
            }))
            .unwrap_err();
        assert_eq!(error.to_string(), "includeSession must be a boolean");
    }
    assert!(requests.lock().unwrap().is_empty());
    // The sole POST is this valid call; it also covers a prompt-less response
    // and the childSession.id fallback when delegation.childSessionId is absent.
    let response = bridge
        .tool_spawn_session(json!({"prompt": "Review"}))
        .unwrap();
    assert_eq!(response["childSessionId"], "session-child");
    assert!(response.get("preview").is_none());
    server.join().unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[test]
fn delegation_mcp_spawn_session_compacts_prompt_copies_unless_requested() {
    for include_session in [false, true] {
        let prompt = "子 prompt ".repeat(2_000);
        let wire = json!({
            "revision": 42, "serverInstanceId": "server-a",
            "delegation": { "id": "delegation-one", "childSessionId": "session-child",
                "agent": "Codex", "model": "model-one", "status": "running", "mode": "reviewer",
                "writePolicy": {"kind": "readOnly"}, "prompt": prompt },
            "childSession": { "id": "session-child", "agent": "Codex", "model": "model-one",
                "workdir": "/repo", "liveActivity": {"prompt": prompt},
                "messages": [{"text": prompt}], "promptHistory": [prompt] }
        });
        let expected = wire.clone();
        let (base_url, _, server) = spawn_test_mcp_http_server(1, move |request| {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            assert!(
                body.get("includeSession").is_none(),
                "projection is bridge-owned"
            );
            (200, wire.clone())
        });
        let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
        let mut args = json!({"prompt": "Review", "writePolicy": {"kind": "readOnly"}});
        if include_session {
            args["includeSession"] = json!(true);
        }
        let response = bridge.tool_spawn_session(args).unwrap();
        server.join().unwrap();
        if include_session {
            assert_eq!(response, expected);
        } else {
            assert_eq!(response["delegationId"], "delegation-one");
            assert_eq!(response["childSessionId"], "session-child");
            assert_eq!(response["childSession"]["id"], "session-child");
            assert_eq!(
                response["delegation"]["writePolicy"],
                json!({"kind": "readOnly"})
            );
            assert_eq!(response["delegation"]["model"], "model-one");
            assert_eq!(response["revision"], 42);
            assert_eq!(response["serverInstanceId"], "server-a");
            assert_eq!(response["preview"].as_str().unwrap().chars().count(), 160);
            assert!(response["delegation"].get("prompt").is_none());
            assert!(response["childSession"].get("messages").is_none());
            assert!(
                response.to_string().len() < 1_200,
                "full prompts must not reach the caller"
            );
        }
    }
}

#[test]
fn delegation_mcp_failed_spawn_keeps_a_bounded_reason() {
    for summary in ["child session failed to start".to_owned(), "子".repeat(600)] {
        let expected_summary = summary.clone();
        let (base_url, _, server) = spawn_test_mcp_http_server(1, move |request| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/api/sessions/session-parent/delegations");
            (
                200,
                json!({
                    "delegation": {"id": "delegation-failed", "status": "failed",
                        "childSessionId": "session-child", "result": {
                            "status": "failed", "summary": summary,
                            "commandsRun": [{"command": "large command".repeat(1_000), "status": "error"}],
                            "notes": ["large note".repeat(1_000)]
                        }},
                    "childSession": {"id": "session-child", "status": "error", "messages": []}
                }),
            )
        });
        let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
        let response = bridge
            .tool_spawn_session(json!({"prompt": "Review"}))
            .unwrap();
        server.join().unwrap();
        assert_eq!(response["delegation"]["status"], "failed");
        let result = &response["delegation"]["result"];
        assert_eq!(result["status"], "failed");
        let actual_summary = result["summary"].as_str().unwrap();
        if expected_summary.chars().count() <= 500 {
            assert_eq!(actual_summary, expected_summary);
        } else {
            assert_eq!(actual_summary, format!("{}...", "子".repeat(500)));
        }
        assert!(result.get("notes").is_none());
        assert!(result.get("commandsRun").is_none());
        assert!(response["childSession"].get("messages").is_none());
    }
}

#[test]
fn delegation_mcp_own_mailbox_body_is_retrievable_without_changing_receipts() {
    let own = json!({
        "id": "message-own", "mailboxId": "mailbox-one", "sequence": 8,
        "senderSessionId": "session-parent", "senderName": "Parent",
        "targetSessionId": "session-peer", "targetName": "Peer", "topic": "Already sent",
        "createdAt": "2026-09-27T00:00:00Z", "class": "routine",
        "body": "own long body ".repeat(1_000), "notificationState": "durableButNotWoken"
    });
    let original = own.clone();
    let mut incoming = own.clone();
    incoming["id"] = json!("message-incoming");
    incoming["sequence"] = json!(7);
    incoming["senderSessionId"] = json!("session-peer");
    incoming["targetSessionId"] = json!("session-parent");
    incoming["body"] = json!("new inbound instructions");
    let (base_url, _, server) = spawn_test_mcp_http_server(3, move |request| {
        if request.path.ends_with("/read") {
            return (
                200,
                json!({"messages": [incoming, own], "afterSequence": 6,
                "processedThrough": 6, "receipt": "opaque-page", "hasMore": true, "nextAfterSequence": 8}),
            );
        }
        if request.path.ends_with("/message-own") {
            return (200, own.clone());
        }
        assert!(request.path.ends_with("/acknowledge"));
        assert_eq!(
            serde_json::from_str::<Value>(&request.body).unwrap(),
            json!({"receipt": "opaque-page"})
        );
        (
            200,
            json!({"id": "mailbox-one", "participants": [], "latestSequence": 8, "unreadCount": 0}),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
    let page = bridge
        .tool_read_mailbox(json!({"mailboxId": "mailbox-one"}))
        .unwrap();
    assert_eq!(page["messages"][0]["body"], "new inbound instructions");
    assert!(page["messages"][0].get("bodyOmitted").is_none());
    assert!(page["messages"][1].get("body").is_none());
    assert_eq!(page["messages"][1]["bodyOmitted"], true);
    assert_eq!(page["messages"][1]["id"], "message-own");
    assert_eq!(page["messages"][1]["sequence"], 8);
    assert_eq!(page["messages"][1]["topic"], "Already sent");
    assert_eq!(page["receipt"], "opaque-page");
    assert_eq!(page["processedThrough"], 6);
    assert_eq!(page["nextAfterSequence"], 8);
    assert_eq!(page["hasMore"], true);
    let exact = bridge
        .tool_read_mailbox_message(json!({"messageId": "message-own"}))
        .unwrap();
    assert_eq!(exact, original);
    bridge
        .tool_acknowledge_mailbox(json!({"mailboxId": "mailbox-one", "receipt": page["receipt"]}))
        .unwrap();
    server.join().unwrap();
}

#[test]
fn mailbox_relay_mcp_preserves_reply_principal_and_opaque_read_ack_handles_without_discovery() {
    let home = MailboxRelayHome {
        host: FederationHostIdentity {
            host_id: Uuid::new_v4().to_string(),
            host_generation: 1,
        },
        store_id: Uuid::new_v4().to_string(),
    };
    let mailbox =
        MailboxRelayLocator::encode(&home, &format!("mailbox-{}", Uuid::new_v4()), false).unwrap();
    let message =
        MailboxRelayLocator::encode(&home, &format!("mailbox-message-{}", Uuid::new_v4()), true)
            .unwrap();
    let peer = format!("relay-principal-{}", "a".repeat(64));
    let expected_mailbox = mailbox.clone();
    let expected_message = message.clone();
    let expected_peer = peer.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(3, move |request| {
        let body: Value = serde_json::from_str(&request.body).unwrap();
        if request.path.ends_with("/send") {
            assert_eq!(body["targetSessionId"], expected_peer);
            assert_eq!(body["idempotencyKey"], "same-relay-key");
            return (
                202,
                json!({"mailboxId":expected_mailbox,"messageId":expected_message,"sequence":1,"unreadDepth":1,
                "notificationDisposition":"durableButNotWoken","duplicate":false,"senderProcessedThrough":1,"senderCursorAdvanced":true}),
            );
        }
        if request.path.ends_with("/read") {
            assert_eq!(
                request.path,
                format!("/api/sessions/session-parent/mailboxes/{expected_mailbox}/read")
            );
            assert_eq!(body["issueReceipt"], true);
            return (
                200,
                json!({"messages":[],"afterSequence":1,"processedThrough":1,"receipt":"relay-page","hasMore":false}),
            );
        }
        assert_eq!(
            request.path,
            format!("/api/sessions/session-parent/mailboxes/{expected_mailbox}/acknowledge")
        );
        assert_eq!(body, json!({"receipt":"relay-page"}));
        (
            200,
            json!({"id":expected_mailbox,"participants":[],"latestSequence":1,"unreadCount":0}),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
    let sent = bridge
        .tool_send_to_session(
            json!({"sessionId":peer,"message":"routine reply","idempotencyKey":"same-relay-key"}),
        )
        .unwrap();
    assert_eq!(sent["mailboxId"], mailbox);
    assert_eq!(sent["messageId"], message);
    let page = bridge
        .tool_read_mailbox(json!({"mailboxId":mailbox}))
        .unwrap();
    bridge
        .tool_acknowledge_mailbox(json!({"mailboxId":mailbox,"receipt":page["receipt"]}))
        .unwrap();
    server.join().unwrap();
    assert_eq!(
        requests.lock().unwrap().len(),
        3,
        "no state/name discovery or hidden re-send"
    );
}

#[test]
fn mailbox_cursor_mcp_send_preserves_both_receipt_snapshots() {
    for (cursor, advanced) in [(9, true), (7, false)] {
        let (base_url, _, server) = spawn_test_mcp_http_server(1, move |request| {
            assert_eq!(request.path, "/api/sessions/session-parent/mailboxes/send");
            (
                202,
                json!({
                    "mailboxId": "mailbox-1",
                    "messageId": "mailbox-message-9",
                    "sequence": 9,
                    "unreadDepth": 1,
                    "notificationDisposition": "queuedBehindActiveTurn",
                    "duplicate": false,
                    "senderProcessedThrough": cursor,
                    "senderCursorAdvanced": advanced
                }),
            )
        });
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url).unwrap();
        let result = bridge
            .tool_send_to_session(json!({
                "sessionId": "session-peer", "message": "reply", "idempotencyKey": "cursor-send"
            }))
            .unwrap();
        server.join().unwrap();
        assert_eq!(result["senderProcessedThrough"], cursor);
        assert_eq!(result["senderCursorAdvanced"], advanced);
    }
}

#[test]
fn mailbox_cursor_mcp_read_preserves_omission_and_explicit_boundary() {
    for explicit in [None, Some(0)] {
        let used = explicit.unwrap_or(7);
        let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |_| {
            (
                200,
                json!({ "afterSequence": used, "processedThrough": 7, "messages": [] }),
            )
        });
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url).unwrap();
        let mut arguments = json!({ "mailboxId": "mailbox-1", "limit": 5, "issueReceipt": false });
        if let Some(explicit) = explicit {
            arguments["afterSequence"] = json!(explicit);
        }
        let result = bridge.tool_read_mailbox(arguments).unwrap();
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        let sent: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(
            sent.get("afterSequence"),
            explicit.map(|value| json!(value)).as_ref()
        );
        assert_eq!(sent["limit"], 5);
        assert_eq!(
            sent["issueReceipt"], true,
            "issuance is transport-owned, not a model argument"
        );
        assert_eq!(result["mailboxId"], "mailbox-1");
        assert_eq!(result["afterSequence"], used);
        assert_eq!(result["processedThrough"], 7);
        assert_eq!(result["messages"], json!([]));
    }
}

#[test]
fn mailbox_receipt_mcp_forwards_page_token_and_rejects_numeric_mix() {
    let (base_url, _, server) = spawn_test_mcp_http_server(2, |request| {
        if request.path.ends_with("/read") {
            return (
                200,
                json!({"messages": [{
                "id": "message-7", "mailboxId": "mailbox-1", "sequence": 7,
                "senderSessionId": "session-peer", "senderName": "Peer",
                "targetSessionId": "session-parent", "targetName": "Parent",
                "createdAt": "2026-09-10T00:00:00Z", "class": "routine",
                "body": "process this page", "notificationState": "durableButNotWoken"
            }], "afterSequence": 6, "processedThrough": 6,
                "receipt": "opaque-page", "hasMore": true, "nextAfterSequence": 7}),
            );
        }
        assert!(request.path.ends_with("/acknowledge"));
        assert_eq!(
            serde_json::from_str::<Value>(&request.body).unwrap(),
            json!({"receipt": "opaque-page"})
        );
        (
            200,
            json!({"id": "mailbox-1", "participants": [], "latestSequence": 7, "unreadCount": 0}),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
    let page = bridge
        .tool_read_mailbox(json!({"mailboxId": "mailbox-1"}))
        .unwrap();
    assert_eq!(page["receipt"], "opaque-page");
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["nextAfterSequence"], 7);
    for arguments in [
        json!({"mailboxId": "mailbox-1", "receipt": "opaque-page", "processedThrough": 7}),
        json!({"mailboxId": "mailbox-1", "receipt": "opaque-page", "expectedProcessedThrough": 0}),
        json!({"mailboxId": "mailbox-1", "receipt": ""}),
    ] {
        assert!(bridge.tool_acknowledge_mailbox(arguments).is_err());
    }
    bridge
        .tool_acknowledge_mailbox(json!({"mailboxId": "mailbox-1", "receipt": page["receipt"]}))
        .unwrap();
    server.join().unwrap();
}

#[test]
fn delegation_mcp_spawn_session_rejects_invalid_write_policies_before_transport() {
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:1".to_owned(),
    )
    .expect("bridge should initialize");

    for write_policy in [
        json!("readOnly"),
        json!({ "kind": "unknown" }),
        json!({ "kind": "readOnly", "ownedPaths": ["src"] }),
    ] {
        let error = bridge
            .tool_spawn_session(json!({
                "prompt": "Review this patch",
                "writePolicy": write_policy
            }))
            .expect_err("invalid writePolicy must fail before transport");
        assert!(
            error
                .to_string()
                .contains("writePolicy must use the canonical tagged object shape"),
            "unexpected error for {write_policy}: {error:#}"
        );
    }
}

#[test]
fn delegation_mcp_spawn_session_rejects_worktree_policy_without_owned_paths() {
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:1".to_owned(),
    )
    .expect("bridge should initialize");

    for kind in ["sharedWorktree", "isolatedWorktree"] {
        let error = bridge
            .tool_spawn_session(json!({
                "prompt": "Review this patch",
                "writePolicy": { "kind": kind }
            }))
            .expect_err("worktree writePolicy without ownedPaths must fail before transport");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("writePolicy must use the canonical tagged object shape")
                && rendered.contains("ownedPaths"),
            "unexpected {kind} error: {error:#}"
        );
    }
}

#[test]
fn delegation_mcp_spawn_schema_documents_mode_and_agent_boundaries() {
    let tools = mcp_tools_list_result();
    let spawn = tools["tools"]
        .as_array()
        .expect("tools should be an array")
        .iter()
        .find(|tool| tool["name"] == "termal_spawn_session")
        .expect("spawn tool should be advertised");
    let description = spawn["description"]
        .as_str()
        .expect("spawn description should be text");
    assert!(
        description.contains("defaults to reviewer")
            && description.contains("reviewer mode supports only Claude, Codex or Kimi")
            && description.contains("Cursor and Gemini")
            && description.contains("pass explorer")
            && description.contains("OpenCode")
            && description.contains("isolatedWorktree"),
        "spawn description must explain the default, reviewer-agent boundary, and ACP alternatives: {description}"
    );
    assert!(
        spawn
            .pointer("/inputSchema/properties/agent/enum")
            .and_then(Value::as_array)
            .is_some_and(|agents| agents.contains(&json!("OpenCode"))),
        "OpenCode must be offered as a first-class delegated agent"
    );
    let agent_description = spawn
        .pointer("/inputSchema/properties/agent/description")
        .and_then(Value::as_str)
        .expect("agent schema should explain reviewer compatibility");
    let mode_description = spawn
        .pointer("/inputSchema/properties/mode/description")
        .and_then(Value::as_str)
        .expect("mode schema should explain its default and compatibility");
    assert!(
        agent_description.contains("Reviewer mode requires Claude, Codex or Kimi")
            && agent_description.contains("explorer")
            && mode_description.contains("Defaults to reviewer")
            && mode_description.contains("ACP agents should pass explorer"),
        "spawn input schema must teach callers the same constraints as the tool description"
    );
    let write_policy = spawn
        .pointer("/inputSchema/properties/writePolicy")
        .expect("writePolicy should be advertised");
    assert!(write_policy.get("type").is_none());
    let policy_variants = write_policy["anyOf"]
        .as_array()
        .expect("writePolicy should advertise exact tagged variants");
    assert_eq!(policy_variants.len(), 3);
    let kinds = ["readOnly", "sharedWorktree", "isolatedWorktree"];
    for (variant, kind) in policy_variants.iter().zip(kinds) {
        assert_eq!(
            variant["properties"]["kind"],
            json!({ "type": "string", "enum": [kind] })
        );
        assert_eq!(variant["type"], "object");
        assert_eq!(variant["additionalProperties"], false);
    }
    assert_eq!(policy_variants[0]["required"], json!(["kind"]));
    for variant in &policy_variants[1..] {
        assert_eq!(variant["required"], json!(["kind", "ownedPaths"]));
        assert_eq!(variant["properties"]["ownedPaths"]["minItems"], 1);
    }
}

#[test]
fn delegation_mcp_list_recovers_ids_for_resume_without_respawning() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/sessions/session-parent/delegations") => (
                200,
                json!({
                    "revision": 7,
                    "delegations": [
                        {
                            "id": "delegation-running",
                            "parentSessionId": "session-parent",
                            "childSessionId": "session-child-running",
                            "mode": "reviewer",
                            "status": "running",
                            "title": "Same review",
                            "agent": "Codex",
                            "writePolicy": { "kind": "readOnly" },
                            "createdAt": "2026-07-22T10:00:00Z"
                        },
                        {
                            "id": "delegation-completed",
                            "parentSessionId": "session-parent",
                            "childSessionId": "session-child-completed",
                            "mode": "reviewer",
                            "status": "completed",
                            "title": "Same review",
                            "agent": "Claude",
                            "writePolicy": { "kind": "readOnly" },
                            "createdAt": "2026-07-22T10:00:01Z"
                        }
                    ],
                    "serverInstanceId": "server-test"
                }),
            ),
            ("POST", "/api/sessions/session-parent/delegation-waits") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("resume wait body should be JSON");
                assert_eq!(
                    body["delegationIds"],
                    json!(["delegation-running", "delegation-completed"])
                );
                assert_eq!(body["mode"], "all");
                (201, json!({ "wait": { "id": "wait-recovered" } }))
            }
            other => panic!("unexpected request: {other:?}"),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let listed = bridge
        .tool_list_delegations(json!({}))
        .expect("delegation inventory should be recoverable");
    let delegations = listed["delegations"]
        .as_array()
        .expect("delegations should be an array");
    assert_eq!(delegations.len(), 2);
    assert_eq!(delegations[0]["id"], "delegation-running");
    assert_eq!(delegations[0]["childSessionId"], "session-child-running");
    assert_eq!(delegations[0]["status"], "running");
    assert_eq!(delegations[1]["id"], "delegation-completed");
    assert_eq!(delegations[1]["childSessionId"], "session-child-completed");
    assert_eq!(delegations[1]["status"], "completed");
    assert_eq!(delegations[0]["title"], delegations[1]["title"]);

    let recovered_ids = delegations
        .iter()
        .map(|delegation| delegation["id"].clone())
        .collect::<Vec<_>>();
    let resumed = bridge
        .tool_resume_after_delegations(json!({
            "delegationIds": recovered_ids,
            "mode": "all"
        }))
        .expect("recovered ids should schedule a resume wait");
    assert_eq!(resumed.pointer("/wait/id"), Some(&json!("wait-recovered")));

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_spawn_session_resolves_known_slash_command_prompt() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/sessions/session-parent/agent-commands/review-code/resolve") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("resolve body should be JSON");
                assert_eq!(body["arguments"], "staged");
                assert_eq!(body["note"], "include tests");
                assert_eq!(body["cwd"], "C:\\repo\\child");
                assert_eq!(body["intent"], "delegate");
                (
                    200,
                    json!({
                        "name": "review-code",
                        "visiblePrompt": "/review-code staged",
                        "expandedPrompt": "Expanded review-code command body",
                        "title": "Review local changes",
                        "delegation": {
                            "mode": "explorer",
                            "writePolicy": { "kind": "isolatedWorktree", "ownedPaths": [] }
                        }
                    }),
                )
            }
            ("POST", "/api/sessions/session-parent/delegations") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("delegation body should be JSON");
                assert_eq!(body["prompt"], "Expanded review-code command body");
                assert_eq!(body["title"], "Review local changes");
                assert_eq!(body["cwd"], "C:\\repo\\child");
                assert_eq!(body["mode"], "explorer");
                assert_eq!(
                    body.pointer("/writePolicy/kind"),
                    Some(&json!("isolatedWorktree"))
                );
                (
                    200,
                    json!({
                        "delegation": {
                            "id": "delegation-one",
                            "status": "running"
                        },
                        "childSessionId": "session-child"
                    }),
                )
            }
            other => panic!("unexpected request: {other:?}"),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_spawn_session(json!({
            "prompt": "/review-code staged -- include tests",
            "agent": "Codex",
            "cwd": "C:\\repo\\child"
        }))
        .expect("spawn should resolve the slash command then post delegation request");

    assert_eq!(
        response.pointer("/delegation/id"),
        Some(&json!("delegation-one"))
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_native_resolution_preserves_backticked_diff_arguments() {
    let arguments = "Compare round 1 → round 2 using `git diff --no-index -- <round1> <current>`; preserve identity.";
    let prompt = format!("/review-code {arguments}");
    let parsed = parse_mcp_slash_command_prompt(&prompt).expect("slash prompt should parse");
    let (base_url, _, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/agent-commands/review-code/resolve"
        );
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["arguments"], arguments);
        assert!(body.get("note").is_none(), "code must not become a note");
        let response = resolve_agent_command_payload(
            AgentCommand {
                kind: AgentCommandKind::NativeSlash,
                name: "review-code".to_owned(),
                description: "Review changes".to_owned(),
                content: "/review-code".to_owned(),
                source: "claude/native".to_owned(),
                argument_hint: None,
                resolver_frontmatter: None,
                resolver_frontmatter_trusted: false,
            },
            serde_json::from_value(body).unwrap(),
            None,
        )
        .expect("native resolver must accept literal code in arguments");
        (200, serde_json::to_value(response).unwrap())
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let resolved = bridge
        .resolve_agent_command_for_spawn("review-code", &parsed, None)
        .expect("resolve request should succeed without a synthetic note");
    assert_eq!(resolved["visiblePrompt"], prompt);
    assert_eq!(resolved["expandedPrompt"], Value::Null);
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_spawn_session_preserves_literal_prompt_for_unknown_slash_command() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/sessions/session-parent/agent-commands/unknown/resolve") => (
                404,
                json!({
                    "error": "agent command not found"
                }),
            ),
            ("POST", "/api/sessions/session-parent/delegations") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("delegation body should be JSON");
                assert_eq!(body["prompt"], "/unknown keep literal");
                (
                    200,
                    json!({
                        "delegation": {
                            "id": "delegation-one",
                            "status": "running"
                        },
                        "childSessionId": "session-child"
                    }),
                )
            }
            other => panic!("unexpected request: {other:?}"),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_spawn_session(json!({
            "prompt": "/unknown keep literal"
        }))
        .expect("unknown slash-like prompts should remain literal");

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_spawn_session_surfaces_non_command_not_found_resolve_errors() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/agent-commands/review-code/resolve"
        );
        (
            404,
            json!({
                "error": "session not found"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let err = bridge
        .tool_spawn_session(json!({
            "prompt": "/review-code"
        }))
        .expect_err("non-command 404 should surface");

    assert!(
        err.to_string()
            .contains("TermAl delegation API returned 404 Not Found: session not found")
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_spawn_session_encodes_slash_command_path_segment() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/sessions/session-parent/agent-commands/review%3Alocal/resolve") => (
                200,
                json!({
                    "name": "review:local",
                    "visiblePrompt": "/review:local",
                    "expandedPrompt": "Expanded colon command"
                }),
            ),
            ("POST", "/api/sessions/session-parent/delegations") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("delegation body should be JSON");
                assert_eq!(body["prompt"], "Expanded colon command");
                (
                    200,
                    json!({
                        "delegation": {
                            "id": "delegation-one",
                            "status": "running"
                        },
                        "childSessionId": "session-child"
                    }),
                )
            }
            other => panic!("unexpected request: {other:?}"),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_spawn_session(json!({
            "prompt": "/review:local"
        }))
        .expect("command names should be encoded as a path segment");

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_spawn_session_allows_percent_in_encoded_command_name() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/sessions/session-parent/agent-commands/review%25local/resolve") => (
                200,
                json!({
                    "name": "review%local",
                    "visiblePrompt": "/review%local",
                    "expandedPrompt": "Expanded percent command"
                }),
            ),
            ("POST", "/api/sessions/session-parent/delegations") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("delegation body should be JSON");
                assert_eq!(body["prompt"], "Expanded percent command");
                (
                    200,
                    json!({
                        "delegation": {
                            "id": "delegation-one",
                            "status": "running"
                        },
                        "childSessionId": "session-child"
                    }),
                )
            }
            other => panic!("unexpected request: {other:?}"),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_spawn_session(json!({
            "prompt": "/review%local"
        }))
        .expect("literal percent command names should be encoded as a path segment");

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_spawn_session_rejects_parent_known_command_missing_from_requested_cwd() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/agent-commands/review-code/resolve"
        );
        let body: Value = serde_json::from_str(&request.body).expect("resolve body should be JSON");
        if body.get("cwd").is_some() {
            return (
                404,
                json!({
                    "error": "agent command not found"
                }),
            );
        }
        (
            200,
            json!({
                "name": "review-code",
                "visiblePrompt": "/review-code",
                "expandedPrompt": "Parent-scope review command"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let err = bridge
        .tool_spawn_session(json!({
            "prompt": "/review-code",
            "cwd": "C:\\repo\\child"
        }))
        .expect_err("parent-known command missing from requested cwd should fail");

    assert!(
        err.to_string()
            .contains("agent command `review-code` was not found in requested cwd")
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_spawn_session_preserves_multiline_slash_like_prompt() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/sessions/session-parent/delegations");
        let body: Value =
            serde_json::from_str(&request.body).expect("delegation body should be JSON");
        assert_eq!(body["prompt"], "/review-code\nleave this literal");
        (
            200,
            json!({
                "delegation": {
                    "id": "delegation-one",
                    "status": "running"
                },
                "childSessionId": "session-child"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_spawn_session(json!({
            "prompt": "/review-code\nleave this literal"
        }))
        .expect("multiline prompts should not be slash-expanded");

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_spawn_session_preserves_spaced_slash_like_prompt() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/sessions/session-parent/delegations");
        let body: Value =
            serde_json::from_str(&request.body).expect("delegation body should be JSON");
        assert_eq!(body["prompt"], "/ review-code");
        (
            200,
            json!({
                "delegation": {
                    "id": "delegation-one",
                    "status": "running"
                },
                "childSessionId": "session-child"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_spawn_session(json!({
            "prompt": "/ review-code"
        }))
        .expect("slash followed by whitespace should stay literal like the UI parser");

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_spawn_session_explicit_options_override_resolved_defaults() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/sessions/session-parent/agent-commands/review-code/resolve") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("resolve body should be JSON");
                assert!(body.get("arguments").is_none());
                assert!(body.get("note").is_none());
                assert_eq!(body["intent"], "delegate");
                (
                    200,
                    json!({
                        "name": "review-code",
                        "visiblePrompt": "/review-code",
                        "expandedPrompt": "Expanded review-code command body",
                        "title": "Resolved title",
                        "delegation": {
                            "mode": "explorer",
                            "writePolicy": { "kind": "isolatedWorktree", "ownedPaths": [] }
                        }
                    }),
                )
            }
            ("POST", "/api/sessions/session-parent/delegations") => {
                let body: Value =
                    serde_json::from_str(&request.body).expect("delegation body should be JSON");
                assert_eq!(body["prompt"], "Expanded review-code command body");
                assert_eq!(body["title"], "Explicit title");
                assert_eq!(body["mode"], "reviewer");
                assert_eq!(body.pointer("/writePolicy/kind"), Some(&json!("readOnly")));
                (
                    200,
                    json!({
                        "delegation": {
                            "id": "delegation-one",
                            "status": "running"
                        },
                        "childSessionId": "session-child"
                    }),
                )
            }
            other => panic!("unexpected request: {other:?}"),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_spawn_session(json!({
            "prompt": "/review-code",
            "title": "Explicit title",
            "mode": "reviewer",
            "writePolicy": { "kind": "readOnly" }
        }))
        .expect("explicit spawn options should override resolved defaults");

    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_spawn_session_rejects_empty_resolved_prompt() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/agent-commands/review-code/resolve"
        );
        (
            200,
            json!({
                "name": "review-code",
                "visiblePrompt": " ",
                "expandedPrompt": ""
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let err = bridge
        .tool_spawn_session(json!({
            "prompt": "/review-code"
        }))
        .expect_err("empty resolved prompts should be rejected before spawning");

    assert!(
        err.to_string()
            .contains("agent command `review-code` resolved without prompt content")
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_resume_after_delegations_posts_backend_wait() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/delegation-waits"
        );
        let body: Value =
            serde_json::from_str(&request.body).expect("resume wait body should be JSON");
        assert_eq!(
            body["delegationIds"],
            json!(["delegation-codex", "delegation-claude"])
        );
        assert_eq!(body["mode"], "all");
        assert_eq!(body["title"], "Delegated review fan-in");
        (
            200,
            json!({
                "waitId": "delegation-wait-one",
                "mode": "all",
                "queued": true
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_resume_after_delegations(json!({
            "delegationIds": ["delegation-codex", "delegation-claude"],
            "mode": "all",
            "title": "Delegated review fan-in"
        }))
        .expect("resume wait should post request");

    assert_eq!(response["waitId"], "delegation-wait-one");
    assert_eq!(response["queued"], true);
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_tools_call_wraps_api_result_as_text_content() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/delegations/delegation-one"
        );
        (200, json!({ "delegation": { "status": "completed" } }))
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .handle_single_message(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "termal_get_session_status",
                "arguments": {
                    "delegationId": "delegation-one"
                }
            }
        }))
        .expect("tools/call should handle request")
        .expect("tools/call should return a response");

    assert_eq!(response["id"], 7);
    assert_eq!(response.pointer("/result/isError"), Some(&json!(false)));
    let text = response
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .expect("tool response should contain JSON text");
    let payload: Value = serde_json::from_str(text).expect("tool text should be JSON");
    assert_eq!(
        payload.pointer("/delegation/status"),
        Some(&json!("completed"))
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_wait_polls_until_terminal_then_fetches_result() {
    let status_calls = Arc::new(AtomicUsize::new(0));
    let handler_status_calls = status_calls.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(3, move |request| {
        assert_eq!(request.method, "GET");
        assert!(request.body.is_empty());
        match request.path.as_str() {
            "/api/sessions/session-parent/delegations/delegation-done" => {
                let call = handler_status_calls.fetch_add(1, Ordering::SeqCst);
                let status = if call == 0 { "running" } else { "completed" };
                (200, json!({ "delegation": { "status": status } }))
            }
            "/api/sessions/session-parent/delegations/delegation-done/result" => (
                200,
                json!({
                    "result": {
                        "status": "completed",
                        "summary": "MCP wait observed completion."
                    }
                }),
            ),
            _ => (
                404,
                json!({ "error": format!("unexpected path {}", request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_wait_delegations(json!({
            "delegationIds": ["delegation-done"],
            "mode": "all",
            "pollIntervalMs": 100,
            "timeoutMs": 2_000
        }))
        .expect("wait should complete");

    assert_eq!(response["timedOut"], false);
    assert_eq!(
        response.pointer("/statuses/0/delegation/status"),
        Some(&Value::String("completed".to_owned()))
    );
    assert_eq!(
        response.pointer("/results/0/result/result/summary"),
        Some(&Value::String("MCP wait observed completion.".to_owned()))
    );
    assert_eq!(status_calls.load(Ordering::SeqCst), 2);
    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .any(|request| request.path.ends_with("/delegation-done/result")),
        "terminal wait must fetch the result packet after status turns terminal"
    );
}

#[test]
fn delegation_mcp_wait_past_its_deadline_still_reads_status_then_result() {
    // A round that starts at or after the deadline still reads the status,
    // and then the result of a finished delegation: a wait may spend two
    // ordinary requests past its deadline, which the span of a default wait,
    // and so Codex's tool timeout, covers.
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "GET");
        match request.path.as_str() {
            "/api/sessions/session-parent/delegations/delegation-late" => {
                (200, json!({ "delegation": { "status": "completed" } }))
            }
            "/api/sessions/session-parent/delegations/delegation-late/result" => (
                200,
                json!({ "result": { "status": "completed", "summary": "late" } }),
            ),
            _ => (
                404,
                json!({ "error": format!("unexpected path {}", request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_wait_delegations(json!({
            "delegationIds": ["delegation-late"],
            "timeoutMs": 0
        }))
        .expect("wait should answer");

    assert_eq!(response["timedOut"], false);
    assert_eq!(
        response.pointer("/results/0/result/result/summary"),
        Some(&json!("late"))
    );
    server.join().expect("test server should join");
    let paths: Vec<String> = requests
        .lock()
        .expect("request log mutex poisoned")
        .iter()
        .map(|request| request.path.clone())
        .collect();
    assert_eq!(
        paths,
        [
            "/api/sessions/session-parent/delegations/delegation-late",
            "/api/sessions/session-parent/delegations/delegation-late/result",
        ]
    );
    assert_eq!(
        termal_delegation_default_wait_span(),
        Duration::from_millis(TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS)
            + TERMAL_DELEGATION_MCP_HTTP_TIMEOUT * paths.len() as u32
    );
}

#[test]
fn delegation_mcp_wait_treats_completed_failed_and_canceled_as_terminal() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(6, move |request| {
        assert_eq!(request.method, "GET");
        assert!(request.body.is_empty());
        match request.path.as_str() {
            "/api/sessions/session-parent/delegations/delegation-completed" => {
                (200, json!({ "delegation": { "status": "completed" } }))
            }
            "/api/sessions/session-parent/delegations/delegation-failed" => {
                (200, json!({ "delegation": { "status": "failed" } }))
            }
            "/api/sessions/session-parent/delegations/delegation-canceled" => {
                (200, json!({ "delegation": { "status": "canceled" } }))
            }
            "/api/sessions/session-parent/delegations/delegation-completed/result" => (
                200,
                json!({ "result": { "status": "completed", "summary": "completed" } }),
            ),
            "/api/sessions/session-parent/delegations/delegation-failed/result" => (
                200,
                json!({ "result": { "status": "failed", "summary": "failed" } }),
            ),
            "/api/sessions/session-parent/delegations/delegation-canceled/result" => (
                200,
                json!({ "result": { "status": "canceled", "summary": "canceled" } }),
            ),
            _ => (
                404,
                json!({ "error": format!("unexpected path {}", request.path) }),
            ),
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_wait_delegations(json!({
            "delegationIds": [
                "delegation-completed",
                "delegation-failed",
                "delegation-canceled"
            ],
            "mode": "all",
            "pollIntervalMs": 100,
            "timeoutMs": 2_000
        }))
        .expect("wait should complete");

    assert_eq!(response["timedOut"], false);
    assert_eq!(
        response.pointer("/statuses/0/delegation/status"),
        Some(&Value::String("completed".to_owned()))
    );
    assert_eq!(
        response.pointer("/statuses/1/delegation/status"),
        Some(&Value::String("failed".to_owned()))
    );
    assert_eq!(
        response.pointer("/statuses/2/delegation/status"),
        Some(&Value::String("canceled".to_owned()))
    );
    let results = response
        .get("results")
        .and_then(Value::as_array)
        .expect("results should be an array");
    assert_eq!(results.len(), 3);
    assert!(
        results.iter().all(|result| result.get("error").is_none()),
        "all terminal statuses should get result fetch attempts without synthetic errors"
    );
    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), 6);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path.ends_with("/result"))
            .count(),
        3
    );
}

thread_local! {
    // Per-test-thread record of retry sleeps; the Rust test harness gives each
    // #[test] its own thread, so recordings never bleed between tests.
    static RECORDED_SAFE_REPLAY_RETRY_SLEEPS: std::cell::RefCell<Vec<Duration>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn recording_safe_replay_retry_sleeper(delay: Duration) {
    RECORDED_SAFE_REPLAY_RETRY_SLEEPS.with(|sleeps| sleeps.borrow_mut().push(delay));
}

fn take_recorded_safe_replay_retry_sleeps() -> Vec<Duration> {
    RECORDED_SAFE_REPLAY_RETRY_SLEEPS.with(|sleeps| std::mem::take(&mut *sleeps.borrow_mut()))
}

// The exact jittered schedule the production bridge derives for a session:
// tests assert recorded sleeps against this so cadence stays pinned while the
// jitter keeps peers dephased.
fn expected_safe_replay_retry_sleeps(session_id: &str, replays: u32) -> Vec<Duration> {
    (1..=replays)
        .map(|attempt| safe_replay_retry_delay(session_id, attempt))
        .collect()
}

// Keep the bridge replay fixture coupled to the production SQLite mapper so
// BEGIN/COMMIT contention cannot silently drift away from the classifier.
fn test_no_commit_busy_error() -> String {
    mailbox_sqlite_write_error(
        "waiting to begin mailbox append",
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_owned()),
        ),
    )
    .to_string()
}
const TEST_SAFE_READ_BUSY_ERROR: &str = "coordination board storage is temporarily busy while \
     waiting for the coordination board connection; no mutation was attempted by this read \
     operation, so retry the same request";

#[test]
fn delegation_mcp_bridge_replays_no_commit_storage_busy_rejections_until_success() {
    let handler_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = handler_attempts.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(3, move |_request| {
        if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
            (503, json!({ "error": test_no_commit_busy_error() }))
        } else {
            (200, json!({ "ok": true }))
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let value = bridge
        .post_json_with_safe_replay("/api/mailboxes/append", &json!({ "payload": 1 }))
        .expect("a no-commit rejection cleared by a later attempt should succeed");
    assert_eq!(value, json!({ "ok": true }));
    assert_eq!(
        take_recorded_safe_replay_retry_sleeps(),
        expected_safe_replay_retry_sleeps("session-parent", 2),
        "sleeps must follow the session's exact jittered doubling schedule"
    );
    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), 3, "two rejected attempts plus the success");
    assert!(
        requests.iter().all(|request| request.method == "POST"
            && request.path == "/api/mailboxes/append"
            && request.body == requests[0].body),
        "every replay must be byte-identical to the original request"
    );
}

#[test]
fn delegation_mcp_bridge_generic_requests_never_inherit_replay_from_prose() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, |_request| {
        (503, json!({ "error": test_no_commit_busy_error() }))
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let error = bridge
        .post_json("/api/future-non-idempotent-route", &json!({ "payload": 1 }))
        .expect_err("generic requests must remain single-attempt even with matching prose");
    assert_eq!(
        error
            .downcast_ref::<TermalDelegationApiError>()
            .expect("failure should surface the API error")
            .status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(
        take_recorded_safe_replay_retry_sleeps().is_empty(),
        "generic requests must not enter the safe-replay policy"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_bridge_fails_fast_on_a_503_without_the_no_commit_marker() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, |_request| {
        (
            503,
            json!({ "error": "service unavailable while restarting; write outcome unknown" }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let error = bridge
        .post_json_with_safe_replay("/api/mailboxes/append", &json!({ "payload": 1 }))
        .expect_err("an unmarked 503 offers no replay guarantee and must fail fast");
    let api_error = error
        .downcast_ref::<TermalDelegationApiError>()
        .expect("failure should surface the API error");
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        take_recorded_safe_replay_retry_sleeps().is_empty(),
        "no sleeps: unmarked rejections must not be retried"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_bridge_bounds_no_commit_replays_and_surfaces_the_final_rejection() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(5, |_request| {
        (503, json!({ "error": test_no_commit_busy_error() }))
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let error = bridge
        .post_json_with_safe_replay("/api/mailboxes/append", &json!({ "payload": 1 }))
        .expect_err("a persistently saturated writer must surface the typed rejection");
    let api_error = error
        .downcast_ref::<TermalDelegationApiError>()
        .expect("failure should surface the API error");
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        message_carries_safe_replay_clause(&api_error.message),
        "the caller must still see the typed no-commit message after exhaustion"
    );
    assert_eq!(
        take_recorded_safe_replay_retry_sleeps(),
        expected_safe_replay_retry_sleeps("session-parent", 4),
        "exactly four bounded jittered replays follow the initial attempt"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        5
    );
}

#[test]
fn delegation_mcp_bridge_applies_no_commit_replay_to_get_requests_too() {
    let handler_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = handler_attempts.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |_request| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            (503, json!({ "error": TEST_SAFE_READ_BUSY_ERROR }))
        } else {
            (200, json!({ "mailboxes": [] }))
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let value = bridge
        .get_json_with_safe_replay("/api/mailboxes")
        .expect("a safe-read rejection on GET should replay and succeed");
    assert_eq!(value, json!({ "mailboxes": [] }));
    assert_eq!(
        take_recorded_safe_replay_retry_sleeps(),
        expected_safe_replay_retry_sleeps("session-parent", 1)
    );
    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.method == "GET"));
}

#[test]
fn delegation_mcp_bridge_replays_a_durable_append_while_dispatch_finalizes() {
    let handler_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = handler_attempts.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |_request| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                503,
                json!({
                    "error": format!(
                        "mailbox dispatch outcome is still finalizing; {}",
                        TERMAL_DELEGATION_DURABLE_APPEND_RETRY_CLAUSE
                    )
                }),
            )
        } else {
            (200, json!({ "ok": true }))
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let value = bridge
        .post_json_with_safe_replay("/api/mailboxes/append", &json!({ "payload": 1 }))
        .expect("durable same-key append replay should wait through finalization");
    assert_eq!(value, json!({ "ok": true }));
    assert_eq!(
        take_recorded_safe_replay_retry_sleeps(),
        expected_safe_replay_retry_sleeps("session-parent", 1)
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_bridge_fails_fast_when_a_write_was_actually_committed() {
    // Cross-review finding: the instruction tail alone must never classify a
    // POSITIVE commit statement as replayable — only a clause carrying the
    // `no …` negation does.
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, |_request| {
        (
            503,
            json!({
                "error": "a mailbox write was committed by this operation, so retry the same request"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should build")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let error = bridge
        .post_json_with_safe_replay("/api/mailboxes/append", &json!({ "payload": 1 }))
        .expect_err("a positive commit statement must never be replayed");
    let api_error = error
        .downcast_ref::<TermalDelegationApiError>()
        .expect("failure should surface the API error");
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        take_recorded_safe_replay_retry_sleeps().is_empty(),
        "no sleeps: positive phrasing carries no structural no-commit guarantee"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_bridge_stops_replaying_when_the_overall_budget_cannot_fund_a_retry() {
    // With a 1s total budget, even the smallest possible first jittered delay
    // (150ms) plus the 2s minimum replay window exceeds what remains, so the
    // bridge must surface the typed rejection after ONE attempt and zero
    // sleeps. The stop decision is one-sided: any additional elapsed time only
    // strengthens it, so this holds under arbitrary scheduler stalls.
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, |_request| {
        (503, json!({ "error": test_no_commit_busy_error() }))
    });
    let bridge = TermalDelegationMcpBridge::new_with_timeout(
        "session-parent".to_owned(),
        base_url,
        Duration::from_secs(1),
    )
    .expect("bridge should build")
    .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let error = bridge
        .post_json_with_safe_replay("/api/mailboxes/append", &json!({ "payload": 1 }))
        .expect_err("budget-starved replay must surface the typed rejection");
    let api_error = error
        .downcast_ref::<TermalDelegationApiError>()
        .expect("failure should surface the API error, not a transport timeout");
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        take_recorded_safe_replay_retry_sleeps().is_empty(),
        "no sleep may start when the budget cannot fund delay plus a useful attempt"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
}

#[test]
fn delegation_mcp_no_commit_jitter_is_bounded_stable_and_session_dephased() {
    for session_id in ["session-parent", "session-a", "session-b", "session-2098"] {
        for attempt in 1..=4u32 {
            let percent = safe_replay_retry_jitter_percent(session_id, attempt);
            assert!(
                (75..=125).contains(&percent),
                "jitter percent {percent} out of range for {session_id} attempt {attempt}"
            );
            assert_eq!(
                percent,
                safe_replay_retry_jitter_percent(session_id, attempt),
                "jitter must be deterministic for a fixed session and attempt"
            );
        }
    }
    assert_ne!(
        expected_safe_replay_retry_sleeps("session-a", 4),
        expected_safe_replay_retry_sleeps("session-b", 4),
        "distinct sessions must dephase onto distinct replay schedules"
    );
}

fn test_board_receipt_for(
    key: &str,
    prior_revision: u64,
    value: Value,
    deleted: bool,
    duplicate: bool,
) -> Value {
    json!({
        "key": key,
        "revision": prior_revision + 1,
        "priorRevision": prior_revision,
        "generation": 7,
        "value": value,
        "deleted": deleted,
        "authorSessionId": "session-parent",
        "authorName": "Fable",
        "updatedAt": "2026-07-26T00:00:00.000Z",
        "duplicate": duplicate
    })
}

#[test]
fn delegation_mcp_board_tools_are_advertised_to_roots_and_hidden_from_children() {
    let advertised = mcp_tools_list_result();
    let names = advertised
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect::<Vec<_>>();
    for tool in ["termal_board_list", "termal_board_get", "termal_board_set"] {
        assert!(
            names.iter().any(|name| name == tool),
            "{tool} must be advertised to root sessions"
        );
    }

    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.path, "/api/state");
        (
            200,
            json!({
                "sessions": [
                    { "id": "session-parent", "name": "Reviewer", "parentDelegationId": "delegation-x" }
                ]
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let child_names = bridge
        .tools_list_for_caller()
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect::<Vec<_>>();
    for tool in ["termal_board_list", "termal_board_get", "termal_board_set"] {
        assert!(
            !child_names.iter().any(|name| name == tool),
            "{tool} must be hidden from delegation children"
        );
    }
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_forwards_null_value_and_delete_distinctly() {
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let calls = handler_calls.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/sessions/session-parent/board/set");
        let body: Value = serde_json::from_str(&request.body).expect("board set body should parse");
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            // Explicit JSON null must arrive as a PRESENT null value, not a
            // delete.
            assert!(body.get("value").is_some_and(Value::is_null));
            assert!(body.get("delete").is_none());
            (
                200,
                test_board_receipt_for("status.gate", 1, Value::Null, false, false),
            )
        } else {
            assert!(body.get("value").is_none());
            assert_eq!(body.get("delete"), Some(&Value::Bool(true)));
            (
                200,
                test_board_receipt_for("status.gate", 2, Value::Null, true, false),
            )
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": null,
            "expectedRevision": 1,
            "idempotencyKey": "set-null-1"
        }))
        .expect("null-value set should succeed");
    bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "delete": true,
            "expectedRevision": 2,
            "idempotencyKey": "delete-1"
        }))
        .expect("delete should succeed");
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_board_get_routes_to_the_key_path() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/board/keys/activity.rust-suite"
        );
        (
            200,
            json!({
                "key": "activity.rust-suite",
                "revision": 2,
                "updatedAtGeneration": 3,
                "scopeGeneration": 7,
                "value": { "holder": "Fable" },
                "deleted": false,
                "authorSessionId": "session-parent",
                "authorName": "Fable",
                "updatedAt": "2026-07-26T00:00:00.000Z"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let head = bridge
        .tool_board_get(json!({ "key": "activity.rust-suite" }))
        .expect("get should succeed");
    assert_eq!(
        head.get("key").and_then(Value::as_str),
        Some("activity.rust-suite")
    );
    assert_eq!(head.get("updatedAtGeneration"), Some(&json!(3)));
    assert_eq!(head.get("scopeGeneration"), Some(&json!(7)));
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_tools_reject_transport_unsafe_keys_client_side() {
    // No server: validation must fail before any request is attempted.
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:9".to_owned(),
    )
    .expect("bridge should initialize");
    for unsafe_key in [".", "..", "../evil", "a/b", "Upper.case", "a b", "k&e=y"] {
        let err = bridge
            .tool_board_get(json!({ "key": unsafe_key }))
            .expect_err("transport-unsafe key must be rejected client-side");
        assert!(
            err.to_string().contains("lowercase alphanumerics"),
            "unexpected rejection for {unsafe_key:?}: {err}"
        );
    }
    // Empty keys are caught one layer earlier by the required-string check —
    // still client-side, different message.
    let err = bridge
        .tool_board_get(json!({ "key": "" }))
        .expect_err("empty key must be rejected client-side");
    assert!(err.to_string().contains("required"));
}

#[test]
fn delegation_mcp_board_set_preserves_state_stamp_bytes_for_idempotency() {
    let state_stamp = "  repo@abc123  ";
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.path, "/api/sessions/session-parent/board/set");
        let body: Value =
            serde_json::from_str(&request.body).expect("board set body should be JSON");
        assert_eq!(body.get("stateStamp"), Some(&json!(state_stamp)));
        let mut receipt = test_board_receipt_for("status.gate", 0, json!(true), false, false);
        receipt
            .as_object_mut()
            .expect("test receipt should be an object")
            .insert("stateStamp".to_owned(), json!(state_stamp));
        (201, receipt)
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");

    let receipt = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": true,
            "expectedRevision": 0,
            "idempotencyKey": "state-stamp-preservation",
            "stateStamp": state_stamp
        }))
        .expect("board set should preserve the exact optional state stamp");

    assert_eq!(receipt.get("stateStamp"), Some(&json!(state_stamp)));
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_rejects_invalid_state_stamp_instead_of_dropping_it() {
    // No server: validation must fail before any request is attempted.
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:9".to_owned(),
    )
    .expect("bridge should initialize");
    for state_stamp in [json!(42), json!(null), json!("   ")] {
        let error = bridge
            .tool_board_set(json!({
                "key": "status.gate",
                "value": true,
                "expectedRevision": 0,
                "idempotencyKey": "invalid-state-stamp",
                "stateStamp": state_stamp
            }))
            .expect_err("present invalid stateStamp must be rejected client-side");
        assert!(
            error
                .to_string()
                .contains("stateStamp must be a non-empty string"),
            "unexpected validation error: {error:#}"
        );
    }
}

#[test]
fn delegation_mcp_board_child_direct_call_is_denied() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.path, "/api/state");
        (
            200,
            json!({
                "sessions": [
                    { "id": "session-parent", "name": "Reviewer", "parentDelegationId": "delegation-x" }
                ]
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let err = bridge
        .handle_tool_call(json!({
            "name": "termal_board_set",
            "arguments": {
                "key": "status.gate",
                "value": 1,
                "expectedRevision": 0,
                "idempotencyKey": "child-attempt"
            }
        }))
        .expect_err("a delegation child must not invoke board tools");
    assert!(
        err.to_string()
            .contains("coordination tools are restricted"),
        "denial should name the coordination restriction: {err}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_passes_typed_conflict_through_unchanged() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |_request| {
        (
            409,
            json!({
                "error": "coordination board revision conflict for `status.gate`: expected 3, current revision is 5; detail: {\"currentGeneration\":9}"
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let err = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": { "x": 1 },
            "expectedRevision": 3,
            "idempotencyKey": "cas-1"
        }))
        .expect_err("a typed conflict must fail");
    let message = err.to_string();
    assert!(
        message.contains("revision conflict") && message.contains("current revision is 5"),
        "typed conflict must pass through unchanged: {message}"
    );
    assert!(
        !message.contains("outcome is unknown"),
        "a typed 409 has a KNOWN outcome and must not carry the unknown-outcome diagnostic"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_marks_unknown_outcome_on_malformed_success() {
    let (base_url, server) =
        spawn_test_mcp_http_server_with_raw_response(200, "not-json!".to_owned());
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let err = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": 1,
            "expectedRevision": 0,
            "idempotencyKey": "unknown-1"
        }))
        .expect_err("malformed success body means the outcome is unknown");
    let message = err.to_string();
    assert!(
        message.contains("outcome is unknown") && message.contains("SAME idempotencyKey"),
        "unknown-outcome diagnostic must teach same-key retry: {message}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_inherits_no_commit_replay_and_validates_duplicate_receipts() {
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let calls = handler_calls.clone();
    let (base_url, requests, server) = spawn_test_mcp_http_server(2, move |_request| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                503,
                json!({
                    "error": "coordination board storage is temporarily busy while beginning coordination board update; no coordination board write was committed by this operation, so retry the same request"
                }),
            )
        } else {
            (
                200,
                test_board_receipt_for(
                    "activity.rust-suite",
                    1,
                    json!({ "holder": "Fable" }),
                    false,
                    true,
                ),
            )
        }
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize")
        .with_safe_replay_retry_sleeper(recording_safe_replay_retry_sleeper);
    let receipt = bridge
        .tool_board_set(json!({
            "key": "activity.rust-suite",
            "value": { "holder": "Fable" },
            "expectedRevision": 1,
            "idempotencyKey": "replay-1"
        }))
        .expect("marked 503 then success should replay and succeed");
    assert_eq!(receipt.get("duplicate"), Some(&Value::Bool(true)));
    assert_eq!(
        take_recorded_safe_replay_retry_sleeps(),
        expected_safe_replay_retry_sleeps("session-parent", 1),
        "board tools must inherit the bridge no-commit replay policy"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        2
    );
}

#[test]
fn delegation_mcp_board_list_routes_first_page_and_continuation_queries() {
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let calls = handler_calls.clone();
    let (base_url, _requests, server) = spawn_test_mcp_http_server(2, move |request| {
        assert_eq!(request.method, "GET");
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            assert_eq!(
                request.path,
                "/api/sessions/session-parent/board?knownGeneration=5"
            );
        } else {
            assert_eq!(
                request.path,
                "/api/sessions/session-parent/board?afterKey=alpha.key&limit=50&snapshotGeneration=7"
            );
        }
        (
            200,
            json!({ "generation": 7, "entries": [], "unchanged": false }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    bridge
        .tool_board_list(json!({ "knownGeneration": 5 }))
        .expect("first-page list should succeed");
    bridge
        .tool_board_list(json!({
            "afterKey": "alpha.key",
            "limit": 50,
            "snapshotGeneration": 7
        }))
        .expect("continuation list should succeed");
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_transport_timeout_is_unknown_outcome() {
    let (base_url, _request_rx, release_tx, server) = spawn_test_mcp_http_server_without_response();
    let bridge = TermalDelegationMcpBridge::new_with_timeout(
        "session-parent".to_owned(),
        base_url,
        Duration::from_millis(300),
    )
    .expect("bridge should initialize");
    let err = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": 1,
            "expectedRevision": 0,
            "idempotencyKey": "timeout-1"
        }))
        .expect_err("a transport timeout leaves the write outcome unknown");
    let message = err.to_string();
    assert!(
        message.contains("outcome is unknown") && message.contains("SAME idempotencyKey"),
        "transport timeout must teach same-key retry: {message}"
    );
    let _ = release_tx.send(());
    let _ = server.join();
}

#[test]
fn delegation_mcp_board_set_rejects_a_receipt_for_the_wrong_key_as_unknown_outcome() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |_request| {
        // Structurally valid receipt — for a DIFFERENT key than requested.
        (
            200,
            test_board_receipt_for("other.key", 0, json!(1), false, false),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let err = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": 1,
            "expectedRevision": 0,
            "idempotencyKey": "wrong-key-1"
        }))
        .expect_err("a receipt for the wrong key must not confirm the mutation");
    let message = err.to_string();
    assert!(
        message.contains("does not correlate") && message.contains("outcome is unknown"),
        "mismatched receipt must map to unknown-outcome guidance: {message}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_rejects_a_delete_receipt_carrying_a_non_null_value() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |_request| {
        (
            200,
            json!({
                "key": "status.gate",
                "revision": 3,
                "priorRevision": 2,
                "generation": 9,
                "value": { "ghost": true },
                "deleted": true,
                "authorSessionId": "session-parent",
                "authorName": "Fable",
                "updatedAt": "2026-07-26T00:00:00.000Z",
                "duplicate": false
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let err = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "delete": true,
            "expectedRevision": 2,
            "idempotencyKey": "ghost-delete-1"
        }))
        .expect_err("a deleted receipt with a non-null value is not our delete");
    let message = err.to_string();
    assert!(
        message.contains("non-null value") && message.contains("outcome is unknown"),
        "unexpected: {message}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_mcp_board_set_treats_a_max_prior_revision_receipt_as_mismatch_not_panic() {
    let (base_url, _requests, server) = spawn_test_mcp_http_server(1, move |_request| {
        (
            200,
            json!({
                "key": "status.gate",
                "revision": 0,
                "priorRevision": u64::MAX,
                "generation": 9,
                "value": 1,
                "deleted": false,
                "authorSessionId": "session-parent",
                "authorName": "Fable",
                "updatedAt": "2026-07-26T00:00:00.000Z",
                "duplicate": false
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
        .expect("bridge should initialize");
    let err = bridge
        .tool_board_set(json!({
            "key": "status.gate",
            "value": 1,
            "expectedRevision": u64::MAX,
            "idempotencyKey": "max-prior-1"
        }))
        .expect_err("an untrusted MAX priorRevision must be a mismatch, never an overflow");
    let message = err.to_string();
    assert!(
        message.contains("does not correlate") && message.contains("outcome is unknown"),
        "unexpected: {message}"
    );
    server.join().expect("test server should join");
}

#[test]
fn delegation_followup_http_budget_covers_release_reconciliation_and_restore() {
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:1".to_owned(),
    )
    .unwrap();
    let request = bridge
        .followup_request(
            "/api/sessions/session-parent/delegations/delegation-child/followup",
            &json!({"message":"Continue"}),
        )
        .build()
        .unwrap();
    let recovery = CODEX_CHILD_RELEASE_WAIT_TIMEOUT
        + CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT * 2
        + CODEX_CHILD_RESULT_FENCE_TIMEOUT
        + CODEX_CHILD_UNARCHIVE_REPLY_TIMEOUT;
    assert_eq!(
        request.timeout().copied().unwrap(),
        recovery + termal_delegation_turn_delivery_budget() + TERMAL_DELEGATION_MCP_HTTP_TIMEOUT,
        "followup HTTP timeout must cover serial release/reconciliation/durability/unarchive plus ordinary request allowance"
    );
    assert_eq!(
        bridge.request_timeout, TERMAL_DELEGATION_MCP_HTTP_TIMEOUT,
        "ordinary requests keep their existing timeout"
    );
}

#[test]
fn evaluation_bridge_returns_the_reply_after_scripted_source_overrun() {
    for status in [200, 409] {
        let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |_| {
            (
                status,
                if status == 200 {
                    json!({"source":"observed"})
                } else {
                    json!({"error":"source preflight expired after its issued observation"})
                },
            )
        });
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url).unwrap();
        let started = std::time::Instant::now();
        let clock = std::cell::Cell::new(
            started + acceptance_evaluation_request_tracker_budget() - Duration::from_millis(1),
        );
        let result = bridge.post_long_call_with_sender(
            DelegationLongCall::EvaluationRequest,
            "/api/sessions/session-parent/acceptance-evaluations",
            &json!({"workRef":"w-task"}),
            |request| {
                // A late version reply leaves two issued preflight source
                // stages, followed by the separately funded final capture.
                // Advance virtual time, never wall time.
                clock.set(clock.get() + ENGRAM_SOURCE_PROCESS_BUDGET - Duration::from_millis(1));
                clock.set(clock.get() + ENGRAM_SOURCE_PROCESS_BUDGET - Duration::from_millis(1));
                clock.set(clock.get() + ENGRAM_SOURCE_METADATA_BUDGET - Duration::from_millis(1));
                let request = request.build().unwrap();
                let elapsed = clock.get().duration_since(started);
                assert!(
                    elapsed + termal_delegation_turn_delivery_budget()
                        < *request.timeout().unwrap(),
                    "the HTTP caller must retain the issued source reply"
                );
                bridge.client.execute(request)
            },
        );
        if status == 200 {
            assert_eq!(result.unwrap(), json!({"source":"observed"}));
        } else {
            let error = result.unwrap_err();
            assert!(error.downcast_ref::<TermalDelegationApiError>().is_some());
            assert!(!termal_delegation_outcome_is_unknown(&error), "{error:#}");
            assert!(error.to_string().contains("source preflight expired"));
        }
        server.join().unwrap();
        assert_eq!(requests.lock().unwrap().len(), 1, "no request replay");
    }
}

#[test]
fn naming_bridge_keeps_a_completed_reply_after_scripted_control_overrun() {
    for status in [200, 409] {
        let reply = if status == 200 {
            json!({"generation":7,"root":"recorded-root"})
        } else {
            json!({"error":"binding refused after its admitted control read"})
        };
        let response = reply.clone();
        let (base_url, requests, server) =
            spawn_test_mcp_http_server(1, move |_| (status, response.clone()));
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url).unwrap();
        let started = std::time::Instant::now();
        let clock = std::cell::Cell::new(
            started + ENGRAM_SOURCE_ROOT_NAMING_BUDGET - Duration::from_millis(1),
        );
        let body = json!({"work":"fixture-work","path":"recorded-root"});
        let result = bridge.post_long_call_with_sender(
            DelegationLongCall::SourceRootNaming,
            "/api/sessions/session-parent/engram-source-root",
            &body,
            |request| {
                // The last control read was admitted before naming's shared
                // allowance expired. It retains its full operation window.
                clock.set(clock.get() + ENGRAM_MIN_CALL_TIMEOUT - Duration::from_millis(1));
                let request = request.build().unwrap();
                assert!(
                    clock.get().duration_since(started) < *request.timeout().unwrap(),
                    "the HTTP caller must retain the completed control reply"
                );
                bridge.client.execute(request)
            },
        );
        if status == 200 {
            assert_eq!(result.unwrap(), reply);
        } else {
            let error = result.unwrap_err();
            assert!(error.downcast_ref::<TermalDelegationApiError>().is_some());
            assert!(!termal_delegation_outcome_is_unknown(&error), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("binding refused after its admitted control read")
            );
        }
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "no naming replay");
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            "/api/sessions/session-parent/engram-source-root"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[0].body).unwrap(),
            body
        );
    }
}

#[test]
fn delegation_mcp_transport_errors_name_the_allowance_that_ran_out() {
    // No URL may name port 99999, so each request fails as it is built, with
    // no socket involved; the error carries the wait that call was given, not
    // the ordinary request timeout.
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:99999".to_owned(),
    )
    .unwrap();
    let timeout_of = |result: Result<Value>| {
        let error = result.expect_err("no request can be sent to port 99999");
        if let Some(transport) = error.downcast_ref::<TermalDelegationTransportError>() {
            return transport.timeout;
        }
        error
            .downcast_ref::<TermalDelegationUnknownOutcome>()
            .and_then(|unknown| unknown.transport_timeout)
            .unwrap_or_else(|| panic!("a transport failure, not: {error:#}"))
    };
    let allowance = |call| bridge.allowance(call);
    // A spawn says its outcome is unknown, since the child may exist, and
    // where to look before spawning again.
    let spawn = bridge.tool_spawn_session(json!({ "agent": "Claude", "prompt": "hello" }));
    assert!(spawn.as_ref().is_err_and(|error| {
        let text = error.to_string();
        text.contains("outcome is unknown") && text.contains("termal_list_delegations")
    }));
    assert_eq!(timeout_of(spawn), allowance(DelegationLongCall::Spawn));
    assert_eq!(
        timeout_of(bridge.tool_name_source_root(json!({ "work": "w-1" }))),
        allowance(DelegationLongCall::SourceRootNaming)
    );
    assert_eq!(
        timeout_of(bridge.tool_followup_session(
            json!({ "delegationId": "delegation-child", "message": "Continue" })
        )),
        allowance(DelegationLongCall::Followup)
    );
    // An evaluation's request and submission, and a mailbox send, say their
    // outcome is unknown and carry the wait that ran out as data.
    let evaluate = bridge.tool_evaluate_acceptance(json!({ "workRef": "w-1" }));
    assert!(
        evaluate
            .as_ref()
            .is_err_and(|error| error.to_string().contains("outcome is unknown"))
    );
    assert_eq!(
        timeout_of(evaluate),
        allowance(DelegationLongCall::EvaluationRequest)
    );
    assert_eq!(
        timeout_of(bridge.tool_submit_acceptance_evaluation(json!({}))),
        allowance(DelegationLongCall::EvaluationSubmit)
    );
    let send = bridge.tool_send_to_session(json!({
        "sessionId": "session-target",
        "message": "hello",
        "idempotencyKey": "k-1",
    }));
    // Rendered whole, as the coordination CLI prints it, the failure shows once.
    let rendered = format!("{:#}", send.as_ref().expect_err("the send fails"));
    assert_eq!(
        rendered.matches("TermAl delegation API POST").count(),
        1,
        "{rendered}"
    );
    // Its safe replays share the allowance, and the error names it whole.
    assert_eq!(timeout_of(send), allowance(DelegationLongCall::MailboxSend));
}

#[test]
fn delegation_mcp_long_calls_treat_an_unreadable_success_as_an_unknown_outcome() {
    // A success status whose body the bridge cannot read means the server may
    // have acted: a spawn and an evaluation request say to look before asking
    // again, and a submission to resend the same verdicts.
    let unreadable = |call: &dyn Fn(&TermalDelegationMcpBridge) -> Result<Value>| {
        let (base_url, server) =
            spawn_test_mcp_http_server_with_raw_response(200, "not-json!".to_owned());
        let bridge = TermalDelegationMcpBridge::new("session-parent".to_owned(), base_url)
            .expect("bridge should initialize");
        let message = call(&bridge)
            .expect_err("an unreadable success leaves the outcome unknown")
            .to_string();
        server.join().expect("test server should join");
        message
    };
    let spawn = unreadable(&|bridge| {
        bridge.tool_spawn_session(json!({ "agent": "Claude", "prompt": "hello" }))
    });
    assert!(
        spawn.contains("outcome is unknown") && spawn.contains("termal_list_delegations"),
        "{spawn}"
    );
    let evaluate =
        unreadable(&|bridge| bridge.tool_evaluate_acceptance(json!({ "workRef": "w-1" })));
    assert!(
        evaluate.contains("outcome is unknown") && evaluate.contains("termal_list_delegations"),
        "{evaluate}"
    );
    let submit = unreadable(&|bridge| bridge.tool_submit_acceptance_evaluation(json!({})));
    assert!(
        submit.contains("outcome is unknown") && submit.contains("same verdicts"),
        "{submit}"
    );
}

#[test]
fn delegation_mcp_bridge_and_codex_wait_out_the_server_budgets() {
    let bridge = TermalDelegationMcpBridge::new(
        "session-parent".to_owned(),
        "http://127.0.0.1:1".to_owned(),
    )
    .unwrap();
    assert_eq!(
        bridge.allowance(DelegationLongCall::Spawn),
        Duration::from_secs(40) + TERMAL_DELEGATION_MCP_HTTP_TIMEOUT
    );
    // Every long call waits longer than an ordinary request, and Codex waits
    // longer than the bridge on each, and than its own 60 s default.
    let codex = termal_delegation_mcp_codex_config_with_command(
        "termal",
        "session-parent",
        "http://127.0.0.1:1",
    );
    let tool_timeout = Duration::from_secs(
        codex
            .pointer("/mcp_servers/termal-delegation/tool_timeout_sec")
            .and_then(Value::as_u64)
            .expect("Codex should be told how long a TermAl tool call may take"),
    );
    for &call in DelegationLongCall::ALL {
        let wait = bridge.allowance(call);
        assert!(wait > TERMAL_DELEGATION_MCP_HTTP_TIMEOUT, "{call:?}");
        assert!(
            tool_timeout > wait,
            "{call:?}: {tool_timeout:?} <= {wait:?}"
        );
    }
    assert!(tool_timeout > Duration::from_secs(60));
    // The follow-up's request goes out with its allowance.
    let followup = bridge
        .followup_request(
            "/api/sessions/session-parent/delegations/d/followup",
            &json!({}),
        )
        .build()
        .unwrap();
    assert_eq!(
        followup.timeout().copied(),
        Some(bridge.allowance(DelegationLongCall::Followup))
    );
}

#[test]
fn delegation_mcp_wait_description_states_the_codex_cut() {
    let tools = mcp_tools_list_result();
    let description = tools["tools"]
        .as_array()
        .expect("a tool list")
        .iter()
        .find(|tool| tool["name"] == "termal_wait_delegations")
        .and_then(|tool| tool["description"].as_str())
        .expect("the wait tool describes itself")
        .to_owned();
    let seconds = termal_delegation_mcp_codex_tool_timeout()
        .as_secs_f64()
        .ceil() as u64;
    assert!(
        description.contains(&format!("cut off after {seconds} seconds")),
        "{description}"
    );
    assert!(
        description.contains("termal_resume_after_delegations"),
        "{description}"
    );
}

#[test]
fn delegation_mcp_resume_after_test_runs_posts_backend_run_wait() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/sessions/session-waiter/test-run-waits");
        let body: Value =
            serde_json::from_str(&request.body).expect("run wait body should be JSON");
        assert_eq!(body["runIds"], json!(["test-full", "test-focused"]));
        assert_eq!(body["mode"], "any");
        assert_eq!(body["title"], "Gate fan-in");
        assert!(
            body.get("delegationIds").is_none(),
            "a wait never mixes delegations and runs"
        );
        (
            201,
            json!({ "waitId": "test-run-wait-one", "runIds": ["test-full", "test-focused"], "mode": "any" }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-waiter".to_owned(), base_url)
        .expect("bridge should initialize");

    let response = bridge
        .tool_resume_after_test_runs(json!({
            "runIds": ["test-full", "test-focused"],
            "mode": "any",
            "title": "Gate fan-in"
        }))
        .expect("run wait should post request");

    assert_eq!(response["waitId"], "test-run-wait-one");
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1
    );
    assert!(
        bridge
            .tool_resume_after_test_runs(json!({ "runIds": [] }))
            .is_err(),
        "at least one run id"
    );
}

#[test]
fn delegation_mcp_run_wait_tool_is_hidden_from_and_rejected_for_children() {
    let (base_url, requests, server) = spawn_test_mcp_http_server(1, move |request| {
        assert_eq!(request.path, "/api/state");
        (
            200,
            json!({
                "sessions": [
                    { "id": "session-child", "name": "Worker", "parentDelegationId": "delegation-x" }
                ]
            }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new("session-child".to_owned(), base_url)
        .expect("bridge should initialize");
    let names = bridge.tools_list_for_caller()["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    assert!(
        !names
            .iter()
            .any(|name| name == "termal_resume_after_test_runs"),
        "a child never sees the run wait: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "termal_name_source_root"),
        "a child names no source root; its turns are measured in its workdir: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name == "termal_resume_after_delegations"),
        "only the run wait is root-only among the waits: {names:?}"
    );
    let error = bridge
        .handle_tool_call(json!({
            "name": "termal_resume_after_test_runs",
            "arguments": { "runIds": ["test-a"] }
        }))
        .expect_err("a child cannot wait on runs");
    assert!(
        error
            .to_string()
            .contains("not available to delegation-child sessions"),
        "{error}"
    );
    server.join().expect("test server should join");
    assert_eq!(
        requests.lock().expect("request log mutex poisoned").len(),
        1,
        "the classification only; nothing reaches the wait route"
    );
}

#[test]
fn delegation_mcp_name_source_root_posts_its_request_and_waits_the_naming_budget() {
    // The stub answers the first request after the bridge's normal timeout:
    // only the naming budget the bridge adds for this call lets the answer
    // through. The rest answer at once.
    let answered = std::sync::atomic::AtomicUsize::new(0);
    let (base_url, requests, server) = spawn_test_mcp_http_server(3, move |_request| {
        if answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(600));
        }
        (
            200,
            json!({ "workRef": "w-a", "workId": "work-a", "generation": 1, "notice": "named" }),
        )
    });
    let bridge = TermalDelegationMcpBridge::new_with_timeout(
        "session-parent".to_owned(),
        base_url,
        Duration::from_millis(200),
    )
    .expect("bridge should initialize");

    let named = bridge
        .tool_name_source_root(json!({ "work": "w-a", "path": ".worktrees/wt" }))
        .expect("the bridge waits the naming budget beyond its normal timeout");
    assert_eq!(named["workRef"], "w-a");
    bridge
        .tool_name_source_root(json!({ "work": "w-a" }))
        .expect("a clear is posted too");
    // A blank path is sent as written, for the server to refuse, never read
    // as a clear; a path that is no string is refused before anything is sent.
    bridge
        .tool_name_source_root(json!({ "work": "w-a", "path": "   " }))
        .expect("the stub answers whatever it is sent");
    for invalid in [json!(null), json!(3)] {
        let error = bridge
            .tool_name_source_root(json!({ "work": "w-a", "path": invalid }))
            .expect_err("a path that is no string is refused");
        assert!(error.to_string().contains("omit it to clear"), "{error}");
    }

    server.join().expect("test server should join");
    let requests = requests.lock().expect("request log mutex poisoned");
    for request in requests.iter() {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            "/api/sessions/session-parent/engram-source-root"
        );
    }
    let bodies = requests
        .iter()
        .map(|request| serde_json::from_str::<Value>(&request.body).expect("a JSON body"))
        .collect::<Vec<_>>();
    assert_eq!(bodies[0], json!({ "work": "w-a", "path": ".worktrees/wt" }));
    assert_eq!(bodies[1], json!({ "work": "w-a" }), "omitted, not blank");
    assert_eq!(
        bodies[2],
        json!({ "work": "w-a", "path": "   " }),
        "blank, kept"
    );
    assert_eq!(
        bodies.len(),
        3,
        "nothing is sent for a path that is no string"
    );
}
