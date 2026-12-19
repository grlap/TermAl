// Codex event-handling layer for the shared-app-server runtime.
//
// Codex (OpenAI's Codex CLI) runs as one long-lived helper process that
// hosts many TermAl sessions at once. Traffic flows as newline-delimited
// JSON-RPC over stdio: TermAl sends requests (prompts, approvals,
// cancellations), Codex replies with results and emits a stream of
// protocol events.
//
// Two inbound shapes arrive interleaved on the same wire:
//   * messages — carry a `method` + `params` and expect a response back
//     (permission approval, user input, MCP elicitation, generic
//     app-server request).
//   * notifications — same JSON-RPC shape but no response expected
//     (thread/turn lifecycle, task_complete, agent_message, model
//     rerouted, thread compacted, global notices, etc.).
//
// Routing: each inbound line is parsed, the session_id/turn_id/
// conversation_id are extracted from params (or derived from the
// thread_id via `thread_sessions`), the session's record is located in
// `AppState.inner`, a `BorrowedSessionRecorder` (TurnRecorder) is
// instantiated against that record, and the correct handler is
// dispatched.
//
// The three main handler families live here:
//   * `handle_shared_codex_app_server_message` — entry point; splits
//     JSON-RPC responses from method-bearing messages and routes by
//     method.
//   * `handle_shared_codex_app_server_notification` — dispatches
//     fire-and-forget events (thread/turn lifecycle, task complete,
//     agent message, model rerouted, thread compacted, global notices).
//   * `handle_codex_app_server_request` — handles inbound requests that
//     need a response (command/file-change/permissions approvals,
//     user input, MCP elicitation, generic app-server request).
//
// A cluster of event-matching helpers defends against stale events
// arriving from prior turns (Codex sometimes emits them late):
// `shared_codex_event_turn_id` extracts the turn id from the various
// pointer positions Codex uses; `shared_codex_event_matches_active_turn`
// matches only the in-flight turn; `shared_codex_event_matches_visible_turn`
// also accepts the most recently completed turn for finalization
// events; `shared_codex_app_server_event_matches_active_turn` is the
// variant used for method-bearing app-server traffic.
//
// Related modules: `src/codex/runtime_process.rs` owns spawning the
// app-server and its reader and writer threads;
// `src/codex/text_stream.rs` owns appending agent-message deltas;
// `src/codex/turn_cleanup.rs` owns the capped
// stdout line reads; `src/codex/rpc.rs` owns `send_codex_json_rpc_request`
// and `wait_for_codex_json_rpc_response`; `src/codex/validation.rs`
// validates request bodies before dispatch; `src/state/` +
// `src/session/interaction.rs` define the record-mutation pattern the
// recorders use.

use crate::claude::EngramObservationProvenance;
use crate::codex::app_requests::{
    codex_command_status, codex_mcp_tool_approval_result, handle_codex_app_server_item_completed,
    handle_codex_app_server_item_started, handle_codex_app_server_request,
    parse_codex_approval_request, parse_codex_mcp_tool_approval, record_codex_command_completed,
};
use crate::codex::approval_sandbox::{CodexApprovalSandbox, note_codex_sandbox_refusal_locked};
use crate::codex::launcher_output::{
    CodexLaunchCalls, CodexLauncherOutput, CodexLauncherTurn, CodexStreamLocatorStatus,
    DeferUnprovenLauncherFrame, confirm_codex_launch_calls,
};
use crate::codex::notices::{build_shared_codex_runtime_notice, handle_shared_codex_global_notice};
use crate::codex::reused_terminal::{
    CodexEarlierLocatorResolution, CodexReusedTerminalOwnership, codex_command_is_recognized_test,
    codex_terminal_is_clean_declined_abandonment, finish_codex_visible_command_terminal,
};
use crate::codex::reviewer_mcp::codex_reviewer_mcp_reason;
use crate::codex::rpc::reject_undeliverable_codex_server_request;
use crate::codex::submissions::codex_approval_result;
use crate::codex::terminal_effects::SharedCodexTerminalOutcome;
use crate::codex::terminal_ownership::{
    apply_owned_shared_codex_notification, codex_terminal_is_owned_or_deferred,
    codex_turn_is_retired, shared_codex_error_is_retryable, take_proven_codex_terminal,
};
use crate::codex::text_stream::{
    CompletedTextUpdate, begin_codex_assistant_output, buffer_codex_subagent_result,
    flush_pending_codex_subagent_results, next_completed_codex_text_update,
    record_codex_agent_message_delta, remember_codex_first_assistant_message_id,
};
use crate::codex::token_usage::record_shared_codex_token_usage;
use crate::codex::turn_cleanup::{clear_codex_turn_state, clear_shared_codex_turn_recorder_state};
use crate::codex::validation::validate_codex_mcp_elicitation_form_content;
use crate::codex::{
    find_shared_codex_session_id, find_shared_codex_session_id_by_turn_id,
    shared_codex_session_thread_id,
};
use crate::delegation_mcp::{
    TERMAL_DELEGATION_MCP_SERVER_NAME, delegation_control_plane_capability_for_codex_elicitation,
};
use crate::delegations::read_only_session_delegation_block_locked;
use crate::engram::check::{EngramCommandExit, engram_observed_focused_launch};
use crate::engram::turn_checks::{
    CODEX_ORDINARY_COLLISION_CARD_OUTPUT, CodexReportedEndOutcome, ENGRAM_TURN_CHECK_LIMIT,
    EngramHost, ReportedEndTargetFilter,
};
use crate::prompt_queue::PromptDeliveryOutcome;
use crate::prompt_queue::is_typed_provider_capacity;
use crate::runtime::{
    CodexJsonRpcResponseCommand, CodexJsonRpcResponsePayload, CodexPendingRequestMap,
    CodexResponseError, CodexRuntimeCommand, CodexTurnState, SharedCodexSessionMap,
    SharedCodexSessionState, SharedCodexThreadMap, codex_request_id_key,
    summarize_codex_json_rpc_error,
};
use crate::session::{RuntimeToken, SessionRuntime, set_record_codex_thread_state};
use crate::state::{AppState, SessionRecord};
use crate::test_run::is_selected_codex_launcher_command;
use crate::test_run::{CodexArtifactReplayOverride, scope_codex_artifact_replay_override};
use crate::turn::recorders::{BorrowedSessionRecorder, TurnRecorder};
use crate::turns::{codex_error_will_retry, log_unhandled_codex_event, stamp_now, summarize_error};
use crate::wire::{
    ApprovalDecision, Author, CodexApprovalPolicy, CodexRateLimits, CodexThreadState,
    CommandStatus, McpElicitationAction, McpElicitationRequestPayload, Message, SessionStatus,
};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::sync::mpsc::{self, Sender};

/// Entry point for every inbound shared-app-server line. Splits JSON-RPC
/// responses (routed to the pending-request map) from method-bearing
/// messages, registers the session lazily if unseen, auto-rejects server
/// requests for unknown or runtime-mismatched sessions, resets stale
/// recorder/turn state when `turn/started` carries a fresh turn id, and
/// dispatches to the request or notification handler.
pub(crate) fn shared_codex_trace_enabled() -> bool {
    std::env::var("TERMAL_SHARED_CODEX_TRACE").is_ok_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(crate) fn trace_shared_codex_event(
    context: &str,
    method: &str,
    session_id: Option<&str>,
    thread_id: Option<&str>,
    event_turn_id: Option<&str>,
    active_turn_id: Option<&str>,
    completed_turn_id: Option<&str>,
    turn_started: Option<bool>,
    pending_turn_start_request_id: Option<&str>,
    reason: Option<&str>,
) {
    if !shared_codex_trace_enabled() {
        return;
    }
    if method == "item/agentMessage/delta" && matches!(context, "recv" | "route") {
        return;
    }

    eprintln!(
        "shared-codex trace> context={} method={} session={} thread={} event_turn={} active_turn={} completed_turn={} turn_started={} pending_turn_start={} reason={}",
        context,
        method,
        session_id.unwrap_or("-"),
        thread_id.unwrap_or("-"),
        event_turn_id.unwrap_or("-"),
        active_turn_id.unwrap_or("-"),
        completed_turn_id.unwrap_or("-"),
        turn_started
            .map(|value| if value { "true" } else { "false" })
            .unwrap_or("-"),
        pending_turn_start_request_id.unwrap_or("-"),
        reason.unwrap_or("-"),
    );
}

/// Clears one armed turn-start marker and wakes its waiter immediately.
/// Terminal events must not leave the waiter parked until the watchdog
/// deadline, while retryable connectivity errors deliberately keep it armed.
fn cancel_shared_codex_turn_started_watchdog(
    pending_turn_start_request_id: &mut Option<String>,
    turn_started_watchdog_cancel_tx: &mut Option<mpsc::Sender<()>>,
) {
    *pending_turn_start_request_id = None;
    if let Some(cancel_tx) = turn_started_watchdog_cancel_tx.take() {
        let _ = cancel_tx.send(());
    }
}

pub(crate) fn try_auto_respond_delegation_control_plane_request(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    input_tx: &Sender<CodexRuntimeCommand>,
) -> Result<bool> {
    if method != "mcpServer/elicitation/request" {
        return Ok(false);
    }
    let Some(request_id) = message.get("id").cloned() else {
        return Ok(false);
    };
    let Some(params) = message.get("params") else {
        return Ok(false);
    };
    let Ok(request) = serde_json::from_value::<McpElicitationRequestPayload>(params.clone()) else {
        return Ok(false);
    };
    let Some(capability) = delegation_control_plane_capability_for_codex_elicitation(&request)
    else {
        return Ok(false);
    };
    if !state.delegation_control_plane_capability_allowed(session_id, capability) {
        return Ok(false);
    }
    if validate_codex_mcp_elicitation_form_content(&request, json!({})).is_err() {
        return Ok(false);
    }
    input_tx
        .send(CodexRuntimeCommand::JsonRpcResponse {
            response: CodexJsonRpcResponseCommand {
                request_id,
                payload: CodexJsonRpcResponsePayload::Result(json!({
                    "action": "accept",
                    "content": {}
                })),
            },
        })
        .map_err(|err| anyhow!("failed to deliver delegation control-plane response: {err}"))?;
    Ok(true)
}

pub(crate) fn codex_approval_ownership_held(record: &SessionRecord) -> bool {
    record.runtime_stop_in_progress || record.codex_terminal_identity_unresolved
}

/// Answers ordinary approvals and explicitly tagged routine MCP permissions
/// under the current host policy. Genuine input remains interactive. Keep the
/// policy/delegation/Stop decision and response handoff under one state lock.
pub(crate) fn try_auto_respond_codex_approval_request(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    expected_runtime_id: Option<&str>,
    shared_terminal_identity_unresolved: bool,
    input_tx: &Sender<CodexRuntimeCommand>,
) -> Result<bool> {
    if method == "item/commandExecution/requestApproval"
        && message.pointer("/params/kind").and_then(Value::as_str) == Some("humanCommand")
    {
        return Ok(false);
    }
    let described = parse_codex_approval_request(method, message)?;
    let mcp = parse_codex_mcp_tool_approval(method, message);
    if described.is_none() && mcp.is_none() {
        return Ok(false);
    }
    let sandbox = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_visible_session_index(session_id) else {
            return Ok(false);
        };
        let record = &inner.sessions[index];
        if record.codex_approval_policy != CodexApprovalPolicy::AutoApprove {
            return Ok(false);
        }
        CodexApprovalSandbox::capture(record)
    };
    // Classify the request without filesystem I/O. Before handing the response to
    // the runtime, compare the exact turn/cap/workdir used for this decision.
    let sandbox_refusal = described
        .as_ref()
        .and_then(|_| sandbox.refusal(method, &message["params"]));
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let Some(index) = inner.find_visible_session_index(session_id) else {
        return Ok(false);
    };
    let record = &inner.sessions[index];
    if record.codex_approval_policy != CodexApprovalPolicy::AutoApprove {
        return Ok(false);
    }
    let read_only_delegation =
        read_only_session_delegation_block_locked(&inner, Some(session_id)).is_some();
    let unavailable = codex_approval_ownership_held(record)
        || shared_terminal_identity_unresolved
        || (described.is_some() && CodexApprovalSandbox::capture(record) != sandbox)
        || expected_runtime_id.is_some_and(|id| {
            !record
                .runtime
                .matches_runtime_token(&RuntimeToken::Codex(id.to_owned()))
        })
        // A next-turn reset does not revoke current ordinary or MCP approvals.
        // Only actual lifecycle/ownership unavailability prevents the answer.
        || (mcp.is_some()
            && (!record.runtime_projection_allowed()
                || !matches!(
                    record.session.status,
                    SessionStatus::Active | SessionStatus::Approval
                )));
    let decision = if read_only_delegation || unavailable || sandbox_refusal.is_some() {
        ApprovalDecision::Rejected
    } else {
        ApprovalDecision::Accepted
    };
    let (request_id, result) = if let Some(described) = described {
        (
            described.pending.request_id,
            codex_approval_result(&described.pending.kind, decision),
        )
    } else {
        let (request_id, _) = mcp.expect("classified MCP permission");
        let action = if unavailable {
            McpElicitationAction::Cancel
        } else if read_only_delegation {
            McpElicitationAction::Decline
        } else {
            McpElicitationAction::Accept
        };
        (request_id, codex_mcp_tool_approval_result(action))
    };
    eprintln!(
        "shared-codex auto-approval> session={} kind={} request_id={} decision={}",
        session_id,
        method,
        request_id,
        if decision == ApprovalDecision::Rejected {
            "declined"
        } else {
            "accepted"
        },
    );
    input_tx
        .send(CodexRuntimeCommand::JsonRpcResponse {
            response: CodexJsonRpcResponseCommand {
                request_id,
                payload: CodexJsonRpcResponsePayload::Result(result),
            },
        })
        .map_err(|err| anyhow!("failed to deliver Codex AutoApprove response: {err}"))?;
    if !read_only_delegation && !unavailable {
        if let Some(requested) = sandbox_refusal {
            note_codex_sandbox_refusal_locked(state, &mut inner, index, &requested)?;
        }
    }
    Ok(true)
}

pub(crate) fn handle_shared_codex_app_server_message(
    message: &Value,
    state: &AppState,
    runtime_id: &str,
    pending_requests: &CodexPendingRequestMap,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
) -> Result<()> {
    if let Some(response_id) = message.get("id") {
        if message.get("result").is_some() || message.get("error").is_some() {
            let key = codex_request_id_key(response_id);
            let sender = pending_requests
                .lock()
                .expect("Codex pending requests mutex poisoned")
                .remove(&key);
            if let Some(sender) = sender {
                let response = if let Some(result) = message.get("result") {
                    Ok(result.clone())
                } else {
                    Err(CodexResponseError::JsonRpc(summarize_codex_json_rpc_error(
                        message.get("error").unwrap_or(&Value::Null),
                    )))
                };
                let _ = sender.send(response);
            }
            return Ok(());
        }
    }

    let Some(method) = message.get("method").and_then(Value::as_str) else {
        log_unhandled_codex_event("Codex app-server message missing method", message);
        return Ok(());
    };

    if matches!(method, "account/login/completed" | "account/updated") {
        // A session app-server has no account action to receive these. Do not
        // pass account payloads to thread-scoped fallback diagnostics.
        return Ok(());
    }
    if method == "account/rateLimits/updated" {
        let Some(rate_limits) = message.pointer("/params/rateLimits") else {
            log_unhandled_codex_event(
                "Codex rate limit notification missing params.rateLimits",
                message,
            );
            return Ok(());
        };

        match serde_json::from_value::<CodexRateLimits>(rate_limits.clone()) {
            Ok(rate_limits) => state.note_codex_rate_limits(rate_limits)?,
            Err(err) => {
                log_unhandled_codex_event(
                    &format!("failed to parse Codex rate limits notification: {err}"),
                    message,
                );
            }
        }
        return Ok(());
    }

    if handle_shared_codex_global_notice(method, message, state)? {
        return Ok(());
    }

    let message_thread_id = shared_codex_session_thread_id(method, message);
    if let Some(thread_id) = message_thread_id {
        // An archived thread is no longer in the app-server's memory.
        if method == "thread/archived" {
            sessions.forget_thread_config(thread_id);
        }
        // The archive and unarchive of a reload are steps of a resume, not
        // a change of the thread's state (thread_reload.rs). A reload that
        // gave up on its archive before the app-server carried it out leaves
        // nothing else to restore the thread until its next prompt.
        if matches!(method, "thread/archived" | "thread/unarchived") {
            let archived = method == "thread/archived";
            if let Some(restore) = sessions.note_reload_announcement(thread_id, archived) {
                if restore {
                    // The writer decides: a load may begin before it gets there.
                    let _ = input_tx.send(CodexRuntimeCommand::RestoreThreadAfterReload {
                        thread_id: thread_id.to_owned(),
                    });
                }
                return Ok(());
            }
        }
    }
    let event_turn_id = shared_codex_event_turn_id(message);
    trace_shared_codex_event(
        "recv",
        method,
        None,
        message_thread_id,
        event_turn_id,
        None,
        None,
        None,
        None,
        if message.get("id").is_some() {
            Some("request")
        } else {
            Some("notification")
        },
    );
    let session_id_from_thread = message_thread_id
        .and_then(|thread_id| find_shared_codex_session_id(state, thread_sessions, thread_id));
    let session_id_from_turn = || {
        if message_thread_id.is_some() {
            return None;
        }
        event_turn_id.and_then(|turn_id| find_shared_codex_session_id_by_turn_id(sessions, turn_id))
    };

    let Some(session_id) = session_id_from_thread.or_else(session_id_from_turn) else {
        if message_thread_id.is_some() {
            if method == "thread/tokenUsage/updated" {
                state.codex_token_usage.note_unmatched_event();
            }
            trace_shared_codex_event(
                "drop",
                method,
                None,
                message_thread_id,
                event_turn_id,
                None,
                None,
                None,
                None,
                Some("unknown_thread"),
            );
            // Auto-reject server requests for unknown sessions so Codex does
            // not hang waiting for a response that will never come.
            reject_undeliverable_codex_server_request(message, input_tx);
            return Ok(());
        }

        if message.get("id").is_some() {
            trace_shared_codex_event(
                "drop",
                method,
                None,
                None,
                event_turn_id,
                None,
                None,
                None,
                None,
                Some("request_missing_thread"),
            );
            reject_undeliverable_codex_server_request(message, input_tx);
            log_unhandled_codex_event(
                &format!("shared Codex request missing thread id for `{method}`"),
                message,
            );
            return Ok(());
        }

        match method {
            "remoteControl/status/changed"
            | "mcpServer/startupStatus/updated"
            | "thread/archived"
            | "thread/closed"
            | "thread/compacted"
            | "thread/name/updated"
            | "thread/realtime/closed"
            | "thread/realtime/error"
            | "thread/realtime/itemAdded"
            | "thread/realtime/outputAudio/delta"
            | "thread/realtime/started"
            | "thread/status/changed" => return Ok(()),
            "thread/tokenUsage/updated" => {
                state.codex_token_usage.note_unmatched_event();
                return Ok(());
            }
            _ => {
                if let Some(notice) = build_shared_codex_runtime_notice(method, message) {
                    state.note_codex_notice(notice)?;
                    return Ok(());
                }
                trace_shared_codex_event(
                    "drop",
                    method,
                    None,
                    None,
                    event_turn_id,
                    None,
                    None,
                    None,
                    None,
                    Some("event_missing_thread"),
                );
                log_unhandled_codex_event(
                    &format!("shared Codex event missing thread id for `{method}`"),
                    message,
                );
                return Ok(());
            }
        }
    };
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    // Terminal delegation cleanup has removed the runtime token, but archive
    // notifications still describe a persisted thread. Do not discard this
    // evidence solely because its logical session has already detached.
    if matches!(method, "thread/archived" | "thread/unarchived") {
        let current_server = state.shared_codex_profile_holding(runtime_id).is_some();
        if current_server {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_session_index(&session_id) {
                let record = &inner.sessions[index];
                if matches!(record.runtime, SessionRuntime::None)
                    && record.external_session_id.as_deref() == message_thread_id
                    && !record.runtime_stop_in_progress
                    && !matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
                {
                    let next = if method == "thread/archived" {
                        CodexThreadState::Archived
                    } else {
                        CodexThreadState::Active
                    };
                    if record.session.codex_thread_state != Some(next) {
                        set_record_codex_thread_state(
                            inner
                                .session_mut_by_index(index)
                                .expect("validated detached Codex session index"),
                            next,
                        );
                        state.commit_locked(&mut inner)?;
                    }
                    return Ok(());
                }
            }
        }
    }
    if !state.session_matches_runtime_token(&session_id, &runtime_token) {
        if method == "thread/tokenUsage/updated" {
            state.codex_token_usage.note_unmatched_event();
        }
        trace_shared_codex_event(
            "drop",
            method,
            Some(&session_id),
            message_thread_id,
            event_turn_id,
            None,
            None,
            None,
            None,
            Some("runtime_mismatch"),
        );
        reject_undeliverable_codex_server_request(message, input_tx);
        return Ok(());
    }

    if cfg!(windows)
        && method == "item/completed"
        && let (Some(thread), Some(turn), Some(item)) = (
            message_thread_id,
            event_turn_id,
            message.pointer("/params/item"),
        )
        && item.get("type").and_then(Value::as_str) == Some("commandExecution")
    {
        // The cancellation attempt already holds its independently observed
        // start. Accept its exact aggregate even across a later native turn.
        state.observe_private_cancellation_terminal(
            &session_id,
            &runtime_token,
            thread,
            turn,
            item,
        );
    }

    if method == "mcpServer/startupStatus/updated" {
        if message.pointer("/params/name").and_then(Value::as_str)
            == Some(TERMAL_DELEGATION_MCP_SERVER_NAME)
            && message.pointer("/params/status").and_then(Value::as_str) == Some("failed")
        {
            let mut shared = sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            let s = shared.entry(session_id.clone()).or_default();
            if s.thread_id
                .as_deref()
                .is_none_or(|id| Some(id) == message_thread_id)
            {
                s.reviewer_mcp_failure = Some(codex_reviewer_mcp_reason(
                    message
                        .pointer("/params/error")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            message
                                .pointer("/params/failureReason")
                                .and_then(Value::as_str)
                        }),
                ));
            }
        }
        return Ok(());
    }

    let mut shared_sessions = sessions
        .lock()
        .expect("shared Codex session mutex poisoned");
    // Lazy registration: the session may exist in state.inner (via
    // find_shared_codex_session_id) but not yet in the shared session map
    // because complete_shared_codex_thread_setup hasn't run. Insert a default
    // entry so early events from Codex are not dropped.
    let session_state = shared_sessions.entry(session_id.clone()).or_default();
    if method == "turn/started"
        && !state
            .provider_capacity_event_is_current(&session_id, session_state.active_turn_generation)
    {
        return Ok(());
    }
    if !codex_terminal_is_owned_or_deferred(
        method,
        message,
        state,
        &session_id,
        &runtime_token,
        session_state,
    )? {
        return Ok(());
    }
    match session_state.defer_unproven_launcher_frame(
        method,
        message,
        state,
        &session_id,
        &runtime_token,
    ) {
        DeferUnprovenLauncherFrame::NotDeferred => {}
        DeferUnprovenLauncherFrame::Deferred | DeferUnprovenLauncherFrame::DroppedContradiction => {
            return Ok(());
        }
        DeferUnprovenLauncherFrame::EarlierSelectedFull {
            key,
            generation,
            strict_drop,
        } => {
            if state.handle_pre_adoption_earlier_selected_full(
                &session_id,
                &runtime_token,
                method,
                message,
                &key,
                generation,
                session_state,
            ) || strict_drop
            {
                return Ok(());
            }
        }
    }
    let explicit_start = (method == "turn/started")
        .then(|| message.pointer("/params/turn/id").and_then(Value::as_str))
        .flatten();
    let mut deferred_terminal = None;
    let mut proven_request = None;
    if method == "turn/started" && explicit_start.is_none() && session_state.turn_id_provisional {
        // An id-less duplicate start cannot turn an item-routing candidate
        // into proof or consume the pending response needed to resolve it.
        session_state.turn_id = None;
        session_state.turn_id_provisional = false;
    }
    if let Some(start_id) = explicit_start {
        if codex_turn_is_retired(session_state, start_id)
            || state.codex_turn_id_known_earlier_generation(
                &session_id,
                &runtime_token,
                start_id,
                session_state.active_turn_generation,
            )
            || (session_state.pending_turn_start_request_id.is_some()
                && !session_state.turn_id_provisional
                && session_state
                    .turn_id
                    .as_deref()
                    .is_some_and(|id| id != start_id))
        {
            return Ok(());
        }
        if let Some(request_id) = session_state.pending_turn_start_request_id.clone() {
            deferred_terminal = take_proven_codex_terminal(
                session_state,
                &runtime_token,
                &request_id,
                session_state.active_turn_generation,
                Some(start_id),
            );
            proven_request = Some(request_id);
        }
        if session_state.turn_id_provisional {
            session_state.turn_id = None;
        }
        session_state.turn_id_provisional = false;
    }
    let should_adopt_provisional_turn_id = method != "turn/started"
        && method != "thread/tokenUsage/updated"
        && session_state.turn_started_before_response
        && session_state.turn_id.is_none()
        && event_turn_id.is_some_and(|id| {
            !codex_turn_is_retired(session_state, id)
                && !state.codex_turn_id_known_earlier_generation(
                    &session_id,
                    &runtime_token,
                    id,
                    session_state.active_turn_generation,
                )
        });
    let SharedCodexSessionState {
        pending_thread_setup: _,
        pending_turn_start_request_id,
        turn_started_watchdog_cancel_tx: _,
        turn_started_before_response,
        turn_id_provisional,
        active_turn_generation,
        recorder: recorder_state,
        thread_id,
        turn_id,
        completed_turn_id,
        turn_started,
        terminal_identity_unresolved,
        turn_state,
        reviewer_mcp_gate: _,
        ..
    } = session_state;
    let turn_started_turn_id = (method == "turn/started")
        .then(|| message.pointer("/params/turn/id").and_then(Value::as_str))
        .flatten();
    if method == "turn/started"
        && turn_started_turn_id.is_none()
        && turn_id.is_none()
        && pending_turn_start_request_id.is_none()
    {
        trace_shared_codex_event(
            "drop",
            method,
            Some(&session_id),
            thread_id.as_deref().or(message_thread_id),
            None,
            turn_id.as_deref(),
            completed_turn_id.as_deref(),
            Some(*turn_started),
            pending_turn_start_request_id.as_deref(),
            Some("turn_started_missing_turn_id"),
        );
        return Ok(());
    }
    if should_adopt_provisional_turn_id {
        // Useful for item routing, but never proof for a terminal event.
        *turn_id = event_turn_id.map(str::to_owned);
        *turn_id_provisional = true;
    }
    if method == "turn/started"
        && pending_turn_start_request_id.is_some()
        && turn_id.is_some()
        && turn_started_turn_id.is_some()
        && turn_started_turn_id != turn_id.as_deref()
    {
        trace_shared_codex_event(
            "drop",
            method,
            Some(&session_id),
            thread_id.as_deref().or(message_thread_id),
            turn_started_turn_id,
            turn_id.as_deref(),
            completed_turn_id.as_deref(),
            Some(*turn_started),
            pending_turn_start_request_id.as_deref(),
            Some("turn_started_does_not_match_armed_response"),
        );
        return Ok(());
    }
    let confirming_same_provisional_turn = method == "turn/started"
        && turn_started_turn_id.is_some()
        && *turn_started
        && *turn_started_before_response
        && pending_turn_start_request_id.is_some()
        && turn_id.is_none();
    if method == "turn/started"
        && turn_started_turn_id.is_some()
        && turn_started_turn_id != turn_id.as_deref()
        && !confirming_same_provisional_turn
    {
        clear_shared_codex_turn_recorder_state(recorder_state);
        clear_codex_turn_state(turn_state);
        *completed_turn_id = None;
        *turn_started = false;
    }
    let confirmed_wire_turn_provenance = (*turn_started
        && !*turn_id_provisional
        && event_turn_id.is_some()
        && event_turn_id == turn_id.as_deref())
    .then_some(*active_turn_generation)
    .flatten()
    .map(|turn_generation| EngramObservationProvenance::Runtime {
        token: runtime_token.clone(),
        turn_generation,
    });
    recorder_state.native_tool_provenance = matches!(method, "item/started" | "item/completed")
        .then(|| confirmed_wire_turn_provenance.clone())
        .flatten();
    recorder_state.reported_start_provenance = matches!(
        method,
        "item/started" | "item/completed" | "codex/event/item_completed"
    )
    .then_some(confirmed_wire_turn_provenance)
    .flatten();
    recorder_state.reported_start_runtime = Some(runtime_token.clone());
    let mut recorder = BorrowedSessionRecorder::new(state, &session_id, recorder_state);
    trace_shared_codex_event(
        "route",
        method,
        Some(&session_id),
        thread_id.as_deref().or(message_thread_id),
        event_turn_id,
        turn_id.as_deref(),
        completed_turn_id.as_deref(),
        Some(*turn_started),
        pending_turn_start_request_id.as_deref(),
        None,
    );

    if message.get("id").is_some() {
        if !shared_codex_app_server_event_matches_active_turn(
            turn_id.as_deref(),
            *turn_started,
            event_turn_id,
        ) {
            trace_shared_codex_event(
                "drop",
                method,
                Some(&session_id),
                thread_id.as_deref().or(message_thread_id),
                event_turn_id,
                turn_id.as_deref(),
                completed_turn_id.as_deref(),
                Some(*turn_started),
                pending_turn_start_request_id.as_deref(),
                Some("request_not_active_turn"),
            );
            reject_undeliverable_codex_server_request(message, input_tx);
            return Ok(());
        }
        if try_auto_respond_delegation_control_plane_request(
            method,
            message,
            state,
            &session_id,
            input_tx,
        )? {
            return Ok(());
        }
        if try_auto_respond_codex_approval_request(
            method,
            message,
            state,
            &session_id,
            Some(runtime_id),
            *terminal_identity_unresolved,
            input_tx,
        )? {
            return Ok(());
        }
        return handle_codex_app_server_request(method, message, &mut recorder);
    }

    let effect = apply_owned_shared_codex_notification(
        method,
        message,
        state,
        &session_id,
        &runtime_token,
        thread_sessions,
        session_state,
    )?;
    if let Some(request) = proven_request {
        confirm_codex_launch_calls(
            state,
            &session_id,
            &runtime_token,
            session_state,
            &request,
            thread_sessions,
        );
    }
    let deferred_effect = if let Some(terminal) = deferred_terminal {
        let terminal_method = terminal.get("method").and_then(Value::as_str).unwrap_or("");
        apply_owned_shared_codex_notification(
            terminal_method,
            &terminal,
            state,
            &session_id,
            &runtime_token,
            thread_sessions,
            session_state,
        )?
    } else {
        None
    };
    drop(shared_sessions);
    for effect in effect.into_iter().chain(deferred_effect) {
        effect.apply(state, sessions)?;
    }
    Ok(())
}

/// Dispatches fire-and-forget notifications (no response expected) to
/// the appropriate per-event handler. Owns the session-scoped mutable
/// state: thread-id registration on `thread/started`, turn-id tracking
/// and recorder finalize on `turn/started`/`turn/completed`, error
/// handling (retryable vs fatal), subagent-result flushing, and per-turn
/// token-usage telemetry recording. Quietly ignores events whose turn id does
/// not match the active turn via the
/// `shared_codex_app_server_event_matches_active_turn` guard, and drops
/// uninteresting realtime notifications that TermAl does not surface.
pub(crate) fn handle_shared_codex_app_server_notification(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    runtime_generation: Option<u64>,
    turn_id_provisional: bool,
    session_thread_id: &mut Option<String>,
    turn_id: &mut Option<String>,
    completed_turn_id: &mut Option<String>,
    turn_started: &mut bool,
    turn_started_at: &mut Option<std::time::Instant>,
    pending_turn_start_request_id: &mut Option<String>,
    turn_started_watchdog_cancel_tx: &mut Option<mpsc::Sender<()>>,
    turn_started_before_response: &mut bool,
    turn_state: &mut CodexTurnState,
    launch_calls: &mut CodexLaunchCalls,
    thread_sessions: &SharedCodexThreadMap,
    recorder: &mut BorrowedSessionRecorder<'_>,
    terminal_effect: &mut Option<SharedCodexTerminalOutcome>,
    completion_accepted: &mut bool,
) -> Result<()> {
    // Typed and legacy completions can both describe the same provider item.
    // Only its open, turn-scoped capture may associate a launch-only artifact.
    let command_item = match method {
        "item/completed" => message
            .pointer("/params/item")
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("commandExecution")),
        "codex/event/item_completed" => message
            .pointer("/params/msg/item")
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("CommandExecution")),
        _ => None,
    };
    let event_thread = shared_codex_session_thread_id(method, message);
    let event_turn = shared_codex_event_turn_id(message);
    let capture_key = |item: &str| {
        Some((
            event_thread?.to_owned(),
            CodexLauncherTurn::Native(event_turn?.to_owned()),
            item.to_owned(),
        ))
    };
    if let Some(item) = command_item
        && let Some(thread) = event_thread
        && let Some(key) = item.get("id").and_then(Value::as_str)
    {
        let replaying_closed_ordinary_gen = launch_calls.replaying_closed_ordinary_generation();
        let replaying_other_closed_ordinary = replaying_closed_ordinary_gen
            .is_some_and(|closed_gen| runtime_generation != Some(closed_gen));
        let provisional_known_earlier_turn = (*turn_started_before_response || turn_id_provisional)
            && event_turn.is_some_and(|id| {
                state.codex_turn_id_known_earlier_generation(
                    session_id,
                    runtime_token,
                    id,
                    runtime_generation,
                )
            });
        let current = *turn_started
            && !replaying_other_closed_ordinary
            && !provisional_known_earlier_turn
            && event_turn.is_some()
            && event_turn == turn_id.as_deref();
        let current_card = recorder.recorder_state.command_messages.get(key);
        let command = item.get("command").and_then(Value::as_str);
        let mut identity = capture_key(key).filter(|id| {
            turn_state.launcher_output.get(id).is_some_and(|output| {
                output.is_launch_only()
                    && replaying_closed_ordinary_gen.is_none_or(|closed_gen| {
                        output
                            .launch_execution()
                            .is_some_and(|(_, _, orig_gen)| orig_gen == closed_gen)
                    })
            })
        });
        // Some provider completions omit the turn or name the running successor.
        // Recover only one original on this thread and item. A successor's own
        // command, a different command string, or an unrelated turn cannot claim it.
        if identity.is_none() && (event_turn.is_none() || current) {
            let mut originals = turn_state
                .launcher_output
                .iter()
                .filter(|((t, _, k), output)| {
                    t == thread
                        && k == key
                        && output.original_command().is_some()
                        && output.original_command() == command
                        && output.launch_execution().is_some_and(|(_, card, _)| {
                            current_card.is_none_or(|current| current == card)
                        })
                });
            if let Some((id, output)) = originals.next()
                && originals.next().is_none()
                && output.launch_execution().is_some_and(|(execution, _, _)| {
                    state.unique_codex_launcher_execution(execution)
                })
            {
                identity = Some(id.clone());
            }
        }
        if let Some(id) = identity {
            if Some(thread) != session_thread_id.as_deref() {
                return Ok(());
            }
            let output = turn_state
                .launcher_output
                .get_mut(&id)
                .expect("located launcher capture");
            if command != output.original_command()
                || !output.reply_matches_launch(
                    item,
                    launch_calls.replaying_reply_locator(),
                    launch_calls.replaying_artifact_override(),
                )
            {
                // An inconsistent mirror cannot end this execution or rewrite its card.
                // When a different non-focused command terminal arrives on a reused
                // item ID, settle only an unambiguously proven earlier execution
                // without touching this launch-only capture, its card, or its active call.
                let same_command = command == output.original_command();
                let (capture_exec, _, capture_generation) =
                    output.launch_execution().expect("launch-only capture");
                let capture_exec = capture_exec.to_owned();
                let is_terminal_exit =
                    EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished;
                let is_focused_launch = command.is_some_and(|line| {
                    engram_observed_focused_launch(line, &EngramObservationProvenance::Ambient)
                        .is_some()
                });
                if !same_command && is_terminal_exit && !is_focused_launch {
                    let exclude_generation = if *turn_started {
                        runtime_generation.or(Some(capture_generation))
                    } else {
                        Some(capture_generation)
                    };
                    if let Some((target_filter, earlier_locator_key)) =
                        resolve_proven_earlier_codex_terminal_target(
                            state,
                            session_id,
                            runtime_token,
                            exclude_generation,
                            &capture_exec,
                            key,
                            item,
                            launch_calls,
                        )
                    {
                        let outcome = take_shared_codex_late_command_end_excluding(
                            state,
                            session_id,
                            session_thread_id.as_deref(),
                            message,
                            item,
                            exclude_generation,
                            &target_filter,
                            false,
                            launch_calls.replaying_artifact_override(),
                        );
                        if outcome.consumed_terminal
                            && let Some(locator_key) = earlier_locator_key.as_deref()
                        {
                            launch_calls.record_handled_earlier_terminal(key, locator_key);
                        }
                    }
                }
                return Ok(());
            }
            let finished = EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished;
            let generation = output.launch_execution().expect("launch-only capture").2;
            if finished {
                *completion_accepted = true;
                launch_calls.retire_active_terminal_item(
                    key,
                    Some(generation),
                    item,
                    Some(generation) == runtime_generation
                        && (*turn_started_before_response || turn_id_provisional),
                );
            }
            output.observe_launch_only_reply(
                state,
                session_id,
                runtime_token,
                key,
                item,
                finished,
                launch_calls.replaying_reply_locator(),
                launch_calls.replaying_artifact_override(),
            );
            let (execution, message_id, _) =
                output.launch_execution().expect("launch-only capture");
            let original_active = *turn_started
                && id.1.matches(turn_id.as_deref(), runtime_generation)
                && runtime_generation == Some(generation)
                && current_card.is_some_and(|c| c == message_id);
            let result = if original_active {
                let previous = std::mem::replace(
                    &mut recorder.recorder_state.observation_provenance,
                    EngramObservationProvenance::Runtime {
                        token: runtime_token.clone(),
                        turn_generation: generation,
                    },
                );
                let result = record_codex_command_completed(item, recorder, true);
                recorder.recorder_state.observation_provenance = previous;
                result
            } else {
                let body = item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                state.finish_historical_command_message(
                    session_id,
                    message_id,
                    body,
                    codex_command_status(item),
                )
            };
            if finished {
                state.finish_late_launcher_output(session_id, execution);
                turn_state.launcher_output.remove(&id);
            }
            return result;
        }
        if command.is_some_and(|line| {
            engram_observed_focused_launch(line, &EngramObservationProvenance::Ambient).is_some()
        }) {
            // Never feed a replay or foreign aggregate back into ambient artifact admission.
            let visible = !replaying_other_closed_ordinary
                && !provisional_known_earlier_turn
                && (shared_codex_app_server_event_matches_active_turn(
                    turn_id.as_deref(),
                    *turn_started,
                    event_turn,
                ) || (method == "codex/event/item_completed"
                    && event_turn.is_some()
                    && shared_codex_event_matches_visible_turn(
                        turn_id.as_deref(),
                        completed_turn_id.as_deref(),
                        event_turn,
                    )));
            if visible
                && Some(thread) == session_thread_id.as_deref()
                && let Some(card) = current_card
                && let Some(generation) = runtime_generation
                && !state.codex_launcher_has_other_generation(
                    session_id,
                    runtime_token,
                    key,
                    generation,
                )
                && state.codex_command_card_running(session_id, card, command.unwrap_or(""))
            {
                *completion_accepted = true;
                launch_calls.retire_active_terminal_item(
                    key,
                    Some(generation),
                    item,
                    *turn_started_before_response || turn_id_provisional,
                );
                let previous = std::mem::replace(
                    &mut recorder.recorder_state.observation_provenance,
                    EngramObservationProvenance::Runtime {
                        token: runtime_token.clone(),
                        turn_generation: generation,
                    },
                );
                let result = record_codex_command_completed(item, recorder, true);
                recorder.recorder_state.observation_provenance = previous;
                return result;
            }
            return Ok(());
        }
    } else if command_item.is_some_and(|item| {
        item.get("command")
            .and_then(Value::as_str)
            .is_some_and(|line| {
                engram_observed_focused_launch(line, &EngramObservationProvenance::Ambient)
                    .is_some()
            })
    }) {
        return Ok(());
    }
    match method {
        "thread/started" => {
            if let Some(thread_id) = message.pointer("/params/thread/id").and_then(Value::as_str) {
                let previous_thread_id = session_thread_id.replace(thread_id.to_owned());
                // `thread/started` and the turn/start response travel on
                // independent app-server channels. A late thread event must
                // not erase an already armed turn/started watchdog; only the
                // matching `turn/started` notification proves the turn began.
                if pending_turn_start_request_id.is_none() && !*turn_started {
                    *turn_id = None;
                    *completed_turn_id = None;
                    *turn_started = false;
                    *turn_started_at = None;
                    *turn_started_before_response = false;
                }
                let mut thread_sessions = thread_sessions
                    .lock()
                    .expect("shared Codex thread mutex poisoned");
                if let Some(previous_thread_id) = previous_thread_id {
                    if previous_thread_id != thread_id {
                        thread_sessions.remove(&previous_thread_id);
                    }
                }
                thread_sessions.insert(thread_id.to_owned(), session_id.to_owned());
                state.set_external_session_id(session_id, thread_id.to_owned())?;
                recorder.note_external_session(thread_id)?;
            }
        }
        "thread/archived" => {
            state.set_codex_thread_state_if_runtime_matches(
                session_id,
                runtime_token,
                CodexThreadState::Archived,
            )?;
        }
        "thread/unarchived" => {
            state.set_codex_thread_state_if_runtime_matches(
                session_id,
                runtime_token,
                CodexThreadState::Active,
            )?;
        }
        "turn/started" => {
            let event_turn_id = message.pointer("/params/turn/id").and_then(Value::as_str);
            if event_turn_id.is_none()
                && turn_id.is_none()
                && pending_turn_start_request_id.is_some()
            {
                // The reader can observe this notification on either side of
                // the waiter receiving the immediately preceding JSON-RPC
                // response. An armed cancel sender means the response already
                // arrived, so this notification completes the handshake now.
                // Otherwise retain the proof for the response waiter to
                // reconcile without losing the sole request identity.
                *completed_turn_id = None;
                *turn_started = true;
                if turn_started_at.is_none() {
                    *turn_started_at = Some(std::time::Instant::now());
                }
                // The sole armed turn started: Codex took up the prompt, so a
                // receipted delivery is accepted even before the `turn/start`
                // response, which a notification can overtake
                // (prompt_delivery.rs).
                state.settle_prompt_delivery_of_runtime_turn(
                    session_id,
                    runtime_token,
                    None,
                    PromptDeliveryOutcome::Accepted,
                );
                let response_already_arrived = turn_started_watchdog_cancel_tx.is_some();
                *turn_started_before_response = !response_already_arrived;
                if response_already_arrived {
                    cancel_shared_codex_turn_started_watchdog(
                        pending_turn_start_request_id,
                        turn_started_watchdog_cancel_tx,
                    );
                }
                trace_shared_codex_event(
                    "turn_started",
                    method,
                    Some(session_id),
                    session_thread_id.as_deref(),
                    None,
                    None,
                    completed_turn_id.as_deref(),
                    Some(*turn_started),
                    pending_turn_start_request_id.as_deref(),
                    Some(if response_already_arrived {
                        "after_response_without_id"
                    } else {
                        "before_response_without_id"
                    }),
                );
                return Ok(());
            }
            // Some app-server builds omit the id from `turn/started` after
            // returning it in the matching `turn/start` response. There is
            // only one armed request per session, so the response-derived id
            // is the exact fallback. A non-empty mismatched event id was
            // rejected above and never reaches this branch.
            let next_turn_id = message
                .pointer("/params/turn/id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| turn_id.clone());
            let turn_changed = turn_id.as_ref() != next_turn_id.as_ref();
            trace_shared_codex_event(
                "turn_started",
                method,
                Some(session_id),
                session_thread_id.as_deref(),
                next_turn_id.as_deref(),
                turn_id.as_deref(),
                completed_turn_id.as_deref(),
                Some(*turn_started),
                pending_turn_start_request_id.as_deref(),
                if turn_changed {
                    Some("turn_changed")
                } else {
                    Some("same_turn")
                },
            );
            if event_turn_id.is_some() {
                turn_state.confirm_launcher_turn(
                    session_thread_id.as_deref(),
                    runtime_generation,
                    event_turn_id,
                );
            }
            *turn_id = next_turn_id;
            if !turn_id_provisional
                && let (Some(tid), Some(turn_gen)) = (turn_id.as_deref(), runtime_generation)
            {
                state.note_codex_turn_and_command_cwd(
                    session_id,
                    runtime_token,
                    turn_gen,
                    Some(tid),
                    None,
                    None,
                );
            }
            *completed_turn_id = None;
            *turn_started = true;
            if (turn_changed && !*turn_started_before_response) || turn_started_at.is_none() {
                *turn_started_at = Some(std::time::Instant::now());
            }
            *turn_started_before_response = false;
            // Codex took up the prompt: a receipted delivery is accepted,
            // whether or not the `turn/start` response came first.
            state.settle_prompt_delivery_of_runtime_turn(
                session_id,
                runtime_token,
                None,
                PromptDeliveryOutcome::Accepted,
            );
            cancel_shared_codex_turn_started_watchdog(
                pending_turn_start_request_id,
                turn_started_watchdog_cancel_tx,
            );
            if turn_changed {
                recorder.finish_streaming_text()?;
            }
        }
        "turn/completed" => {
            let event_turn_id = shared_codex_event_turn_id(message);
            let (terminal_event_matches, terminal_turn_id) =
                match (turn_id.as_deref(), event_turn_id) {
                    (Some(active), Some(event)) if active != event => (false, None),
                    (Some(active), _) => (true, Some(active.to_owned())),
                    (None, Some(event)) => (true, Some(event.to_owned())),
                    // A turn-scoped terminal notification without an id is
                    // unambiguous only after `turn/started` proved that the
                    // sole armed turn is active. This covers both fully id-less
                    // app-server builds and start+completion overtaking the
                    // `turn/start` response waiter.
                    (None, None) if *turn_started => (true, None),
                    (None, None) => (false, None),
                };
            if !terminal_event_matches {
                trace_shared_codex_event(
                    "drop",
                    method,
                    Some(session_id),
                    session_thread_id.as_deref(),
                    event_turn_id,
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    Some(*turn_started),
                    pending_turn_start_request_id.as_deref(),
                    Some("turn_completed_not_active_turn"),
                );
                return Ok(());
            };
            if let Some(error) = message.pointer("/params/turn/error") {
                if !error.is_null() {
                    let typed_capacity = is_typed_provider_capacity(error);
                    if typed_capacity
                        && (!state
                            .provider_capacity_event_is_current(session_id, runtime_generation)
                            || state.provider_capacity_failure_already_scheduled(
                                session_id,
                                runtime_token,
                                runtime_generation,
                            ))
                    {
                        return Ok(());
                    }
                    trace_shared_codex_event(
                        "turn_completed",
                        method,
                        Some(session_id),
                        session_thread_id.as_deref(),
                        event_turn_id,
                        turn_id.as_deref(),
                        completed_turn_id.as_deref(),
                        Some(*turn_started),
                        pending_turn_start_request_id.as_deref(),
                        Some("error"),
                    );
                    let compacted = turn_state.remote_compaction_progressed;
                    let proven_duration_turn_id = match (
                        turn_id.as_deref().filter(|_| !turn_id_provisional),
                        event_turn_id,
                    ) {
                        (Some(active), Some(event)) if active != event => None,
                        (Some(active), _) => Some(active),
                        (None, Some(event)) => Some(event),
                        (None, None) => None,
                    };
                    let duration_ms = turn_started_at.take().map(|started| {
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                    });
                    if let (Some(tid), Some(ms)) = (proven_duration_turn_id, duration_ms) {
                        state
                            .codex_token_usage
                            .record_turn_duration(session_id, tid, ms);
                    }
                    *turn_id = None;
                    *completed_turn_id = None;
                    *turn_started = false;
                    *turn_started_before_response = false;
                    cancel_shared_codex_turn_started_watchdog(
                        pending_turn_start_request_id,
                        turn_started_watchdog_cancel_tx,
                    );
                    clear_codex_turn_state(turn_state);
                    recorder.reset_turn_state()?;
                    // This terminal event names the session's own turn, so
                    // Codex received the prompt: a receipted delivery is
                    // accepted before the failure settles the turn, which
                    // would otherwise leave it unknown (prompt_delivery.rs).
                    *terminal_effect = Some(SharedCodexTerminalOutcome::Failed {
                        error: error.clone(),
                        usage_limit_refusal: error.get("codexErrorInfo").and_then(Value::as_str)
                            == Some("usageLimitExceeded"),
                        detail: summarize_error(error),
                        confirmed_terminal: true,
                        accept_delivery: true,
                        compacted,
                    });
                    return Ok(());
                }
            }

            trace_shared_codex_event(
                "turn_completed",
                method,
                Some(session_id),
                session_thread_id.as_deref(),
                event_turn_id,
                turn_id.as_deref(),
                completed_turn_id.as_deref(),
                Some(*turn_started),
                pending_turn_start_request_id.as_deref(),
                Some("success"),
            );
            let proven_duration_turn_id = match (
                turn_id.as_deref().filter(|_| !turn_id_provisional),
                event_turn_id,
            ) {
                (Some(active), Some(event)) if active != event => None,
                (Some(active), _) => Some(active),
                (None, Some(event)) => Some(event),
                (None, None) => None,
            };
            let duration_ms = turn_started_at
                .take()
                .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            if let (Some(tid), Some(ms)) = (proven_duration_turn_id, duration_ms) {
                state
                    .codex_token_usage
                    .record_turn_duration(session_id, tid, ms);
            }
            *completed_turn_id = terminal_turn_id;
            *turn_id = None;
            *turn_started = false;
            *turn_started_before_response = false;
            cancel_shared_codex_turn_started_watchdog(
                pending_turn_start_request_id,
                turn_started_watchdog_cancel_tx,
            );
            flush_pending_codex_subagent_results(turn_state, recorder)?;
            // Keep the streaming text message id alive through the completed-turn
            // grace window. Codex can emit the canonical item/completed after
            // turn/completed; if the streamed draft otherwise diverged, that late
            // final must replace the existing bubble
            // in place rather than appending a second message. The cleanup worker
            // or the next turn/started event clears this recorder state.
            *terminal_effect = Some(SharedCodexTerminalOutcome::Completed {
                turn_id: completed_turn_id.clone(),
            });
        }
        "item/started" => {
            let event_turn_id = shared_codex_event_turn_id(message);
            if !shared_codex_app_server_event_matches_active_turn(
                turn_id.as_deref(),
                *turn_started,
                event_turn_id,
            ) {
                trace_shared_codex_event(
                    "drop",
                    method,
                    Some(session_id),
                    session_thread_id.as_deref(),
                    event_turn_id,
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    Some(*turn_started),
                    pending_turn_start_request_id.as_deref(),
                    Some("item_started_not_active_turn"),
                );
                return Ok(());
            }
            if let Some(item) = message.get("params").and_then(|params| params.get("item")) {
                if item.get("type").and_then(Value::as_str) == Some("contextCompaction") {
                    turn_state.remote_compaction_progressed = true;
                }
                let scoped_command = (!turn_id_provisional || event_turn_id.is_none())
                    && *turn_started
                    && event_thread.is_some()
                    && event_thread == session_thread_id.as_deref()
                    && item.get("id").and_then(Value::as_str).is_some()
                    && item.get("type").and_then(Value::as_str) == Some("commandExecution");
                let scoped_launcher = scoped_command
                    && item
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|line| {
                            engram_observed_focused_launch(
                                line,
                                &EngramObservationProvenance::Ambient,
                            )
                            .is_some()
                        });
                let selected_launcher = scoped_command
                    && item
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(is_selected_codex_launcher_command);
                if let Some(turn_generation) = runtime_generation.filter(|_| scoped_command) {
                    let confirmed_turn_id = event_turn_id
                        .or_else(|| turn_id.as_deref().filter(|_| !turn_id_provisional));
                    state.note_codex_turn_and_command_cwd(
                        session_id,
                        runtime_token,
                        turn_generation,
                        confirmed_turn_id,
                        item.get("id").and_then(Value::as_str),
                        item.get("cwd").and_then(Value::as_str),
                    );
                    let previous = std::mem::replace(
                        &mut recorder.recorder_state.observation_provenance,
                        EngramObservationProvenance::Runtime {
                            token: runtime_token.clone(),
                            turn_generation,
                        },
                    );
                    // Scoping the ordinary launch must not promote an ambient
                    // native tool event to a proven turn.
                    let native = &mut recorder.recorder_state.native_tool_provenance;
                    let inherited = native.is_none();
                    if inherited {
                        *native = Some(previous.clone());
                    }
                    let inherited_reported =
                        recorder.recorder_state.reported_start_provenance.is_none();
                    if inherited_reported {
                        recorder.recorder_state.reported_start_provenance = Some(previous.clone());
                    }
                    let result = handle_codex_app_server_item_started(item, recorder);
                    if inherited {
                        recorder.recorder_state.native_tool_provenance = None;
                    }
                    if inherited_reported {
                        recorder.recorder_state.reported_start_provenance = None;
                    }
                    recorder.recorder_state.observation_provenance = previous;
                    result?;
                } else {
                    handle_codex_app_server_item_started(item, recorder)?;
                }
                if event_turn_id.is_none()
                    && *turn_started
                    && event_thread.is_some()
                    && event_thread == session_thread_id.as_deref()
                    && item.get("type").and_then(Value::as_str) == Some("commandExecution")
                    && (!turn_id_provisional || scoped_launcher || selected_launcher)
                {
                    launch_calls.record_active_start(runtime_generation, item, false);
                }
                if let (Some(key), Some(thread), Some(active_turn)) = (
                    item.get("id").and_then(Value::as_str),
                    event_thread,
                    CodexLauncherTurn::from_active(turn_id.as_deref(), runtime_generation),
                ) && item.get("type").and_then(Value::as_str) == Some("commandExecution")
                    && Some(thread) == session_thread_id.as_deref()
                    && ((event_turn_id.is_some() && event_turn_id == turn_id.as_deref())
                        || (event_turn_id.is_none() && scoped_launcher))
                    && let Some(output) = state.capture_codex_launcher_output(
                        session_id,
                        runtime_token,
                        runtime_generation,
                        key,
                        item.get("command").and_then(Value::as_str),
                        recorder.recorder_state.command_messages.get(key),
                    )
                {
                    let turn = if turn_id_provisional && output.is_launch_only() {
                        CodexLauncherTurn::Generation(
                            runtime_generation.expect("scoped launcher generation"),
                        )
                    } else {
                        active_turn
                    };
                    let identity = (thread.to_owned(), turn, key.to_owned());
                    // A lost terminal from an older turn may still be within
                    // its delivery grace. Never let it displace a current start.
                    if turn_state.launcher_output.len() >= ENGRAM_TURN_CHECK_LIMIT
                        && !turn_state.launcher_output.contains_key(&identity)
                        && let Some((id, execution)) = turn_state
                            .launcher_output
                            .iter()
                            .filter(|(id, _)| id.0 != identity.0 || id.1 != identity.1)
                            .filter_map(|(id, output)| {
                                output
                                    .launch_execution()
                                    .map(|(execution, _, generation)| (generation, id, execution))
                            })
                            .min_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)))
                            .map(|(_, id, execution)| (id.clone(), execution.to_owned()))
                    {
                        turn_state.launcher_output.remove(&id);
                        state.finish_late_launcher_output(session_id, &execution);
                    }
                    let full = turn_state.launcher_output.len() >= ENGRAM_TURN_CHECK_LIMIT;
                    match turn_state.launcher_output.entry(identity) {
                        std::collections::hash_map::Entry::Vacant(_) if full => {
                            if let Some((execution, _, _)) = output.launch_execution() {
                                state.finish_launcher_outputs(
                                    session_id,
                                    vec![execution.to_owned()],
                                );
                            }
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(output);
                        }
                        std::collections::hash_map::Entry::Occupied(mut entry) => {
                            if !entry.get().same_start(&output) {
                                entry.get_mut().invalidate();
                            }
                        }
                    }
                }
            }
        }
        "item/commandExecution/outputDelta" => {
            if event_thread.is_some()
                && event_thread == session_thread_id.as_deref()
                && let (Some(key), Some(delta)) = (
                    message.pointer("/params/itemId").and_then(Value::as_str),
                    message.pointer("/params/delta").and_then(Value::as_str),
                )
            {
                let id = capture_key(key)
                    .filter(|id| turn_state.launcher_output.contains_key(id))
                    .or_else(|| {
                        (*turn_started
                            && (event_turn.is_none()
                                || (!turn_id_provisional && event_turn == turn_id.as_deref())))
                        .then_some(())?;
                        // A turnless start and delta share the active native
                        // identity once proven, or the host generation before proof.
                        let native = turn_id
                            .as_deref()
                            .filter(|_| event_turn.is_none() && !turn_id_provisional);
                        Some((
                            event_thread?.to_owned(),
                            CodexLauncherTurn::from_active(native, runtime_generation)?,
                            key.to_owned(),
                        ))
                    });
                if let Some(output) = id
                    .as_ref()
                    .and_then(|id| turn_state.launcher_output.get_mut(id))
                {
                    let attributed = (event_turn.is_some()
                        || output
                            .launch_execution()
                            .is_some_and(|(execution, _, generation)| {
                                Some(generation) == runtime_generation
                                    && state.unique_codex_launcher_execution(execution)
                            }))
                        && (output.is_launch_only()
                            || (*turn_started && event_turn == turn_id.as_deref()));
                    if attributed {
                        state.observe_codex_launcher_output(
                            session_id,
                            runtime_token,
                            runtime_generation,
                            key,
                            output,
                            delta,
                        );
                    } else if event_turn.is_none()
                        && !delta.is_empty()
                        && *turn_started
                        && output.matches_generation(runtime_generation)
                    {
                        output.note_unattributed_turnless_delta();
                    }
                } else if event_turn.is_none()
                    && !delta.is_empty()
                    && *turn_started
                    && (turn_id_provisional || turn_id.is_none())
                    && let Some(thread) = event_thread
                {
                    for ((entry_thread, entry_turn, entry_key), output) in
                        turn_state.launcher_output.iter_mut()
                    {
                        if entry_thread == thread
                            && matches!(entry_turn, CodexLauncherTurn::Native(_))
                            && entry_key == key
                            && output.matches_generation(runtime_generation)
                        {
                            output.note_unattributed_turnless_delta();
                        }
                    }
                }
            }
        }
        "item/completed" => {
            let Some(item) = message.get("params").and_then(|params| params.get("item")) else {
                return Ok(());
            };
            // Manual compaction can have a different turn id; record the
            // completed boundary before filtering ordinary work-turn items.
            if item.get("type").and_then(Value::as_str) == Some("contextCompaction") {
                turn_state.remote_compaction_progressed = true;
                state.cancel_provider_capacity_retry(session_id);
                if state.mark_engram_context_refresh_needed(
                    session_id,
                    item.get("id").and_then(Value::as_str),
                ) {
                    push_shared_codex_turn_notice(
                        state,
                        session_id,
                        turn_state,
                        "Codex compacted the thread context.",
                    )?;
                }
                return Ok(());
            }
            let event_turn_id = shared_codex_event_turn_id(message);
            let is_command_execution =
                item.get("type").and_then(Value::as_str) == Some("commandExecution");
            let item_key = item.get("id").and_then(Value::as_str);
            let (reused_ownership, active_capture_id) = match route_codex_command_terminal(
                state,
                session_id,
                runtime_token,
                runtime_generation,
                session_thread_id.as_deref(),
                turn_id.as_deref(),
                *turn_started,
                *turn_started_before_response || turn_id_provisional,
                event_thread,
                event_turn_id,
                message,
                item,
                is_command_execution,
                turn_state,
                launch_calls,
                completion_accepted,
            ) {
                CodexCommandTerminalRoute::Drop => return Ok(()),
                CodexCommandTerminalRoute::DropCarried => {
                    trace_shared_codex_event(
                        "drop",
                        method,
                        Some(session_id),
                        session_thread_id.as_deref(),
                        event_turn_id,
                        turn_id.as_deref(),
                        completed_turn_id.as_deref(),
                        Some(*turn_started),
                        pending_turn_start_request_id.as_deref(),
                        Some("item_completed_carried_test_end"),
                    );
                    return Ok(());
                }
                CodexCommandTerminalRoute::AmbiguousOrdinaryCurrent { active_capture_id } => {
                    return finish_ambiguous_ordinary_current_card(
                        state,
                        session_id,
                        runtime_token,
                        runtime_generation,
                        item_key,
                        item,
                        active_capture_id.as_ref(),
                        turn_state,
                        recorder,
                    );
                }
                CodexCommandTerminalRoute::Continue {
                    reused_ownership,
                    active_capture_id,
                } => (reused_ownership, active_capture_id),
            };
            let is_current_generation = matches!(
                reused_ownership,
                CodexReusedTerminalOwnership::CurrentGeneration { .. }
            );
            let matches_completed_agent_message = turn_id.is_none()
                && completed_turn_id.is_some()
                && matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("agentMessage")
                )
                && match event_turn_id {
                    Some(event) => completed_turn_id.as_deref() == Some(event),
                    None => true,
                };
            if !matches_completed_agent_message
                && !shared_codex_app_server_event_matches_active_turn(
                    turn_id.as_deref(),
                    *turn_started,
                    event_turn_id,
                )
            {
                trace_shared_codex_event(
                    "drop",
                    method,
                    Some(session_id),
                    session_thread_id.as_deref(),
                    event_turn_id,
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    Some(*turn_started),
                    pending_turn_start_request_id.as_deref(),
                    Some("item_completed_not_visible_turn"),
                );
                return Ok(());
            }
            let active_capture_stream_contradictory = is_command_execution
                && event_thread == session_thread_id.as_deref()
                && active_capture_id
                    .as_ref()
                    .and_then(|id| turn_state.launcher_output.get(id))
                    .is_some_and(|output| {
                        matches!(
                            output.observed_stream_status(),
                            CodexStreamLocatorStatus::Contradictory
                        )
                    });
            finish_codex_visible_command_terminal(
                state,
                session_id,
                runtime_token,
                is_command_execution,
                event_thread == session_thread_id.as_deref(),
                *turn_started,
                *turn_started_before_response || turn_id_provisional,
                runtime_generation,
                item_key,
                item,
                active_capture_id.as_ref(),
                &reused_ownership,
                turn_state,
                launch_calls,
                completion_accepted,
            );
            if is_current_generation && let Some(turn_generation) = runtime_generation {
                let provenance = EngramObservationProvenance::Runtime {
                    token: runtime_token.clone(),
                    turn_generation,
                };
                let previous = std::mem::replace(
                    &mut recorder.recorder_state.observation_provenance,
                    provenance.clone(),
                );
                let artifact_override = match launch_calls.replaying_artifact_override() {
                    Some(CodexArtifactReplayOverride::Refuse(refusal)) => {
                        Some(CodexArtifactReplayOverride::Refuse(refusal.clone()))
                    }
                    _ if active_capture_stream_contradictory => {
                        Some(CodexArtifactReplayOverride::Suppress)
                    }
                    other => other.cloned(),
                };
                let _artifact_guard = artifact_override.and_then(|override_action| {
                    let key = item_key?;
                    let command = item.get("command").and_then(Value::as_str)?;
                    Some(scope_codex_artifact_replay_override(
                        session_id,
                        &provenance,
                        key,
                        command,
                        override_action,
                    ))
                });
                let result = handle_codex_app_server_item_completed(
                    item, state, session_id, turn_state, recorder,
                );
                drop(_artifact_guard);
                recorder.recorder_state.observation_provenance = previous;
                result?;
            } else {
                handle_codex_app_server_item_completed(
                    item, state, session_id, turn_state, recorder,
                )?;
            }
        }
        "item/agentMessage/delta" => {
            let event_turn_id = shared_codex_event_turn_id(message);
            let matches_completed_turn = turn_id.is_none()
                && completed_turn_id.is_some()
                && match event_turn_id {
                    Some(event) => completed_turn_id.as_deref() == Some(event),
                    None => true,
                };
            if !matches_completed_turn
                && !shared_codex_app_server_event_matches_active_turn(
                    turn_id.as_deref(),
                    *turn_started,
                    event_turn_id,
                )
            {
                trace_shared_codex_event(
                    "drop",
                    method,
                    Some(session_id),
                    session_thread_id.as_deref(),
                    event_turn_id,
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    Some(*turn_started),
                    pending_turn_start_request_id.as_deref(),
                    Some("agent_delta_not_visible_turn"),
                );
                return Ok(());
            }
            let Some(delta) = message.pointer("/params/delta").and_then(Value::as_str) else {
                return Ok(());
            };
            let Some(item_id) = message.pointer("/params/itemId").and_then(Value::as_str) else {
                return Ok(());
            };
            record_codex_agent_message_delta(
                turn_state, recorder, state, session_id, item_id, delta,
            )?;
        }
        "model/rerouted" => {
            handle_shared_codex_model_rerouted(
                message,
                state,
                session_id,
                turn_id.as_deref(),
                turn_state,
                recorder,
            )?;
        }
        "thread/compacted" => {
            turn_state.remote_compaction_progressed = true;
            state.cancel_provider_capacity_retry(session_id);
            handle_shared_codex_thread_compacted(
                message,
                state,
                session_id,
                turn_id.as_deref(),
                turn_state,
                recorder,
            )?;
        }
        "thread/tokenUsage/updated" => {
            record_shared_codex_token_usage(
                state,
                session_id,
                session_thread_id.as_deref(),
                event_thread,
                message,
            );
        }
        "thread/status/changed"
        | "turn/diff/updated"
        | "turn/plan/updated"
        | "item/commandExecution/terminalInteraction"
        | "item/fileChange/outputDelta"
        | "item/plan/delta"
        | "item/reasoning/summaryTextDelta"
        | "item/reasoning/summaryPartAdded"
        | "item/reasoning/textDelta"
        | "serverRequest/resolved"
        | "thread/name/updated"
        | "thread/closed"
        | "thread/realtime/started"
        | "thread/realtime/itemAdded"
        | "thread/realtime/outputAudio/delta"
        | "thread/realtime/error"
        | "thread/realtime/closed" => {}
        "error" => {
            let payload = message.get("params").unwrap_or(message);
            let detail = summarize_error(payload);
            let event_turn_id = payload.get("turnId").and_then(Value::as_str);
            let error = payload.get("error").unwrap_or(payload);
            let typed_capacity = is_typed_provider_capacity(error);
            if typed_capacity
                && (!state.provider_capacity_event_is_current(session_id, runtime_generation)
                    || state.provider_capacity_failure_already_scheduled(
                        session_id,
                        runtime_token,
                        runtime_generation,
                    )
                    || (turn_id.is_some()
                        && event_turn_id.is_some()
                        && event_turn_id != turn_id.as_deref()))
            {
                return Ok(());
            }

            if shared_codex_error_is_retryable(payload) {
                state.note_turn_retry_if_runtime_matches(session_id, runtime_token, &detail)?;
            } else {
                let confirmed_terminal = *turn_started && event_turn_id.is_some();
                let compacted = turn_state.remote_compaction_progressed;
                let duration_turn_id = match (
                    turn_id.as_deref().filter(|_| !turn_id_provisional),
                    event_turn_id,
                ) {
                    (Some(active), Some(event)) if active != event => None,
                    (Some(active), _) => Some(active),
                    (None, Some(event)) => Some(event),
                    (None, None) => None,
                };
                let duration_ms = turn_started_at.take().map(|started| {
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                });
                if let (Some(tid), Some(ms)) = (duration_turn_id, duration_ms) {
                    state
                        .codex_token_usage
                        .record_turn_duration(session_id, tid, ms);
                }
                *turn_id = None;
                *completed_turn_id = None;
                *turn_started = false;
                *turn_started_before_response = false;
                cancel_shared_codex_turn_started_watchdog(
                    pending_turn_start_request_id,
                    turn_started_watchdog_cancel_tx,
                );
                clear_codex_turn_state(turn_state);
                recorder.reset_turn_state()?;
                *terminal_effect = Some(SharedCodexTerminalOutcome::Failed {
                    usage_limit_refusal: error.get("codexErrorInfo").and_then(Value::as_str)
                        == Some("usageLimitExceeded")
                        && !codex_error_will_retry(payload),
                    error: error.clone(),
                    detail,
                    confirmed_terminal,
                    accept_delivery: false,
                    compacted,
                });
            }
        }
        "codex/event/item_completed" => {
            // The legacy completion can name a turn older than the visible
            // one too. Give its exact carried item the same terminal handoff
            // as the typed event before applying transcript turn filtering.
            let mut reused_ownership = CodexReusedTerminalOwnership::Unambiguous;
            let mut active_capture_stream_contradictory = false;
            if let Some(item) = message.pointer("/params/msg/item") {
                let is_command_execution =
                    item.get("type").and_then(Value::as_str) == Some("CommandExecution");
                let item_key = item.get("id").and_then(Value::as_str);
                let active_capture_id = match route_codex_command_terminal(
                    state,
                    session_id,
                    runtime_token,
                    runtime_generation,
                    session_thread_id.as_deref(),
                    turn_id.as_deref(),
                    *turn_started,
                    *turn_started_before_response || turn_id_provisional,
                    event_thread,
                    event_turn,
                    message,
                    item,
                    is_command_execution,
                    turn_state,
                    launch_calls,
                    completion_accepted,
                ) {
                    CodexCommandTerminalRoute::Drop | CodexCommandTerminalRoute::DropCarried => {
                        return Ok(());
                    }
                    CodexCommandTerminalRoute::AmbiguousOrdinaryCurrent { active_capture_id } => {
                        return finish_ambiguous_ordinary_current_card(
                            state,
                            session_id,
                            runtime_token,
                            runtime_generation,
                            item_key,
                            item,
                            active_capture_id.as_ref(),
                            turn_state,
                            recorder,
                        );
                    }
                    CodexCommandTerminalRoute::Continue {
                        reused_ownership: ownership,
                        active_capture_id,
                    } => {
                        reused_ownership = ownership;
                        active_capture_id
                    }
                };
                if shared_codex_event_matches_visible_turn(
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    event_turn,
                ) {
                    active_capture_stream_contradictory = is_command_execution
                        && event_thread == session_thread_id.as_deref()
                        && active_capture_id
                            .as_ref()
                            .and_then(|id| turn_state.launcher_output.get(id))
                            .is_some_and(|output| {
                                matches!(
                                    output.observed_stream_status(),
                                    CodexStreamLocatorStatus::Contradictory
                                )
                            });
                    finish_codex_visible_command_terminal(
                        state,
                        session_id,
                        runtime_token,
                        is_command_execution,
                        event_thread == session_thread_id.as_deref(),
                        *turn_started,
                        *turn_started_before_response || turn_id_provisional,
                        runtime_generation,
                        item_key,
                        item,
                        active_capture_id.as_ref(),
                        &reused_ownership,
                        turn_state,
                        launch_calls,
                        completion_accepted,
                    );
                }
            }
            if matches!(
                reused_ownership,
                CodexReusedTerminalOwnership::CurrentGeneration { .. }
            ) && let Some(turn_generation) = runtime_generation
            {
                let provenance = EngramObservationProvenance::Runtime {
                    token: runtime_token.clone(),
                    turn_generation,
                };
                let previous = std::mem::replace(
                    &mut recorder.recorder_state.observation_provenance,
                    provenance.clone(),
                );
                let artifact_override = match launch_calls.replaying_artifact_override() {
                    Some(CodexArtifactReplayOverride::Refuse(refusal)) => {
                        Some(CodexArtifactReplayOverride::Refuse(refusal.clone()))
                    }
                    _ if active_capture_stream_contradictory => {
                        Some(CodexArtifactReplayOverride::Suppress)
                    }
                    other => other.cloned(),
                };
                let _artifact_guard = artifact_override.and_then(|override_action| {
                    let item = message.pointer("/params/msg/item")?;
                    let command = item.get("command").and_then(Value::as_str)?;
                    let key = item.get("id").and_then(Value::as_str).unwrap_or(command);
                    Some(scope_codex_artifact_replay_override(
                        session_id,
                        &provenance,
                        key,
                        command,
                        override_action,
                    ))
                });
                let result = handle_shared_codex_event_item_completed(
                    message,
                    state,
                    session_id,
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    turn_state,
                    recorder,
                );
                drop(_artifact_guard);
                recorder.recorder_state.observation_provenance = previous;
                result?;
            } else {
                handle_shared_codex_event_item_completed(
                    message,
                    state,
                    session_id,
                    turn_id.as_deref(),
                    completed_turn_id.as_deref(),
                    turn_state,
                    recorder,
                )?;
            }
        }
        "codex/event/task_complete" => {
            if shared_codex_session_thread_id(method, message).is_some() {
                handle_shared_codex_task_complete(
                    message,
                    state,
                    session_id,
                    turn_id.as_deref(),
                    turn_state,
                )?;
            }
        }
        _ if method.starts_with("codex/event/") => {}
        _ => {
            log_unhandled_codex_event(
                &format!("unhandled shared Codex app-server notification `{method}`"),
                message,
            );
        }
    }

    Ok(())
}

/// Records a subagent `task_complete` summary. Drops events whose turn
/// id does not match the active turn. If the main assistant output has
/// already started (a visible assistant message id is anchored), the
/// summary is inserted *before* that anchor so subagent results appear
/// above the final assistant reply; otherwise it is buffered and flushed
/// later by `flush_pending_codex_subagent_results`.
fn shared_codex_task_complete_last_agent_message(message: &Value) -> Option<&str> {
    message
        .pointer("/params/msg/last_agent_message")
        .and_then(Value::as_str)
        .or_else(|| {
            message
                .pointer("/params/last_agent_message")
                .and_then(Value::as_str)
        })
}

fn handle_shared_codex_task_complete(
    message: &Value,
    state: &AppState,
    session_id: &str,
    current_turn_id: Option<&str>,
    turn_state: &mut CodexTurnState,
) -> Result<()> {
    let Some(summary) = shared_codex_task_complete_last_agent_message(message) else {
        return Ok(());
    };
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    let conversation_id = message
        .pointer("/params/conversationId")
        .and_then(Value::as_str);
    let turn_id = shared_codex_event_turn_id(message);
    if current_turn_id.is_none() {
        trace_shared_codex_event(
            "drop",
            "codex/event/task_complete",
            Some(session_id),
            conversation_id,
            turn_id,
            current_turn_id,
            None,
            None,
            None,
            Some("subagent_task_complete_no_active_turn"),
        );
        return Ok(());
    }
    if !shared_codex_event_matches_active_turn(current_turn_id, turn_id) {
        trace_shared_codex_event(
            "drop",
            "codex/event/task_complete",
            Some(session_id),
            conversation_id,
            turn_id,
            current_turn_id,
            None,
            None,
            None,
            Some("subagent_task_complete_not_active_turn"),
        );
        return Ok(());
    }

    if let Some(anchor_message_id) = turn_state.first_visible_assistant_message_id.as_deref() {
        trace_shared_codex_event(
            "record",
            "codex/event/task_complete",
            Some(session_id),
            conversation_id,
            turn_id,
            current_turn_id,
            None,
            None,
            None,
            Some("subagent_task_complete_insert_before_answer"),
        );
        state.insert_message_before(
            session_id,
            anchor_message_id,
            Message::SubagentResult {
                id: state.allocate_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Subagent completed".to_owned(),
                summary: trimmed.to_owned(),
                conversation_id: conversation_id.map(str::to_owned),
                turn_id: turn_id.map(str::to_owned),
            },
        )?;
        return Ok(());
    }

    trace_shared_codex_event(
        "record",
        "codex/event/task_complete",
        Some(session_id),
        conversation_id,
        turn_id,
        current_turn_id,
        None,
        None,
        None,
        Some("subagent_task_complete_buffered"),
    );
    buffer_codex_subagent_result(
        turn_state,
        "Subagent completed",
        trimmed,
        conversation_id,
        turn_id,
    );
    Ok(())
}

/// Target filter forwarded to `EngramHost` late-end settlement.
pub(crate) enum CodexReportedEndTarget {
    ByCommand,
    ByLocator {
        execution_id: Option<String>,
        carried_run_dir_key: Option<String>,
        locator_key: String,
        allow_unbound_observation: bool,
        allow_unbound_carried: bool,
    },
    ByUnboundLocator {
        execution_id: Option<String>,
        locator_key: String,
    },
    ByExecution {
        execution_id: Option<String>,
    },
}

/// Outcome of shared Codex command-terminal ownership and late-end routing.
enum CodexCommandTerminalRoute {
    Drop,
    DropCarried,
    AmbiguousOrdinaryCurrent {
        active_capture_id: Option<(String, CodexLauncherTurn, String)>,
    },
    Continue {
        reused_ownership: CodexReusedTerminalOwnership,
        active_capture_id: Option<(String, CodexLauncherTurn, String)>,
    },
}

/// Publishes ONLY the visible error command card (and closes any native
/// declared run handle) after `settle_ambiguous_ordinary_codex_collision_locked`
/// has already atomically installed overlap markers and settled the active
/// check and observations under `StateInner`.
#[allow(clippy::too_many_arguments)]
fn finish_ambiguous_ordinary_current_card(
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    runtime_generation: Option<u64>,
    item_key: Option<&str>,
    item: &Value,
    active_capture_id: Option<&(String, CodexLauncherTurn, String)>,
    turn_state: &mut CodexTurnState,
    recorder: &mut BorrowedSessionRecorder<'_>,
) -> Result<()> {
    if let Some(id) = active_capture_id {
        turn_state.launcher_output.remove(id);
    }
    if let (Some(key), Some(command), Some(turn_generation)) = (
        item_key,
        item.get("command").and_then(Value::as_str),
        runtime_generation,
    ) {
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime_token.clone(),
            turn_generation,
        };
        state.end_native_declared_run(
            session_id,
            &provenance,
            key,
            Some(EngramCommandExit::Unknown),
            false,
        );
        let message_id = recorder
            .recorder_state
            .command_messages
            .entry(key.to_owned())
            .or_insert_with(|| state.allocate_message_id())
            .clone();
        state.upsert_command_message(
            session_id,
            &message_id,
            command,
            CODEX_ORDINARY_COLLISION_CARD_OUTPUT,
            CommandStatus::Error,
        )?;
    }
    Ok(())
}

/// Resolves only an unambiguously proven earlier execution when a terminal for
/// another command hits a detached focused launch-only capture on a reused item
/// ID. Never downgrades to `ByCommand` or targets `capture_execution`.
#[allow(clippy::too_many_arguments)]
fn resolve_proven_earlier_codex_terminal_target(
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    exclude_generation: Option<u64>,
    capture_execution: &str,
    key: &str,
    item: &Value,
    launch_calls: &CodexLaunchCalls,
) -> Option<(CodexReportedEndTarget, Option<String>)> {
    let current_call_is_selected = launch_calls.current_call_state(key, exclude_generation).1;
    match state.resolve_codex_earlier_locator_target(
        session_id,
        runtime_token,
        exclude_generation,
        None,
        current_call_is_selected,
        key,
        item,
        launch_calls,
    ) {
        CodexEarlierLocatorResolution::MatchedOpen {
            execution_id,
            carried_run_dir_key,
            locator_key,
        } if execution_id.as_deref() != Some(capture_execution) => Some((
            CodexReportedEndTarget::ByLocator {
                allow_unbound_observation: execution_id.is_none() && carried_run_dir_key.is_some(),
                allow_unbound_carried: execution_id.is_some() && carried_run_dir_key.is_none(),
                execution_id,
                carried_run_dir_key,
                locator_key: locator_key.clone(),
            },
            Some(locator_key),
        )),
        CodexEarlierLocatorResolution::UnboundLocator {
            execution_id: Some(exec_id),
            locator_key,
        } if exec_id != capture_execution => Some((
            CodexReportedEndTarget::ByUnboundLocator {
                execution_id: Some(exec_id),
                locator_key: locator_key.clone(),
            },
            Some(locator_key),
        )),
        CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
            execution_id: Some(exec_id),
        } if exec_id != capture_execution => Some((
            CodexReportedEndTarget::ByExecution {
                execution_id: Some(exec_id),
            },
            None,
        )),
        CodexEarlierLocatorResolution::AlreadyHandledEarlier
        | CodexEarlierLocatorResolution::DropNoOp
        | CodexEarlierLocatorResolution::NoLocator
        | CodexEarlierLocatorResolution::MatchedOpen { .. }
        | CodexEarlierLocatorResolution::UnboundLocator { .. }
        | CodexEarlierLocatorResolution::MatchedUniqueNoLocator { .. }
        | CodexEarlierLocatorResolution::AmbiguousOrdinarySettled
        | CodexEarlierLocatorResolution::ExactCollisionMarkerCleared { .. }
        | CodexEarlierLocatorResolution::ContradictoryProvenEarlier { .. } => None,
    }
}

/// Shared ownership and late-end routing for both typed `item/completed` and
/// legacy `codex/event/item_completed` command notifications.
#[allow(clippy::too_many_arguments)]
fn route_codex_command_terminal(
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    runtime_generation: Option<u64>,
    session_thread_id: Option<&str>,
    turn_id: Option<&str>,
    turn_started: bool,
    provisional_turn: bool,
    event_thread: Option<&str>,
    event_turn_id: Option<&str>,
    message: &Value,
    item: &Value,
    is_command_execution: bool,
    turn_state: &CodexTurnState,
    launch_calls: &mut CodexLaunchCalls,
    completion_accepted: &mut bool,
) -> CodexCommandTerminalRoute {
    let item_key = item.get("id").and_then(Value::as_str);
    let is_terminal_exit = EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished;
    let replaying_closed_ordinary_gen = launch_calls.replaying_closed_ordinary_generation();
    let replaying_other_closed_ordinary = replaying_closed_ordinary_gen
        .is_some_and(|closed_gen| runtime_generation != Some(closed_gen));
    let provisional_known_earlier_turn = provisional_turn
        && event_turn_id.is_some_and(|id| {
            state.codex_turn_id_known_earlier_generation(
                session_id,
                runtime_token,
                id,
                runtime_generation,
            )
        });
    let explicit_earlier_turn = turn_started
        && event_turn_id.is_some()
        && (event_turn_id != turn_id
            || replaying_other_closed_ordinary
            || provisional_known_earlier_turn);
    let active_call_mismatch = event_thread == session_thread_id
        && is_command_execution
        && item_key.is_some_and(|key| {
            launch_calls.active_call_mismatches_item(key, runtime_generation, item)
        });
    let active_capture_id = event_thread
        .filter(|thread| Some(*thread) == session_thread_id)
        .and_then(|thread| {
            let active_turn = CodexLauncherTurn::from_active(turn_id, runtime_generation)?;
            Some((thread.to_owned(), active_turn, item_key?.to_owned()))
        });
    let (has_current_call, current_call_is_selected, already_retired_current) = item_key
        .map(|key| launch_calls.current_call_state(key, runtime_generation))
        .unwrap_or((false, false, false));
    // Once a real terminal has retired the call or consumed its provider
    // completion, drop any delayed nonterminal `inProgress` snapshot so it
    // cannot overwrite the finished command card back to `Running`.
    if is_command_execution
        && !is_terminal_exit
        && event_thread == session_thread_id
        && !explicit_earlier_turn
        && !active_call_mismatch
        && (already_retired_current
            || item_key.is_some_and(|key| {
                state.has_consumed_codex_terminal_for_turn(
                    session_id,
                    runtime_token,
                    runtime_generation,
                    key,
                )
            }))
    {
        return CodexCommandTerminalRoute::Drop;
    }
    let reused_ownership = if !explicit_earlier_turn
        && !active_call_mismatch
        && turn_started
        && event_thread == session_thread_id
        && is_command_execution
        && is_terminal_exit
        && let (Some(key), Some(current_gen)) = (item_key, runtime_generation)
    {
        let stream_status = active_capture_id
            .as_ref()
            .and_then(|id| turn_state.launcher_output.get(id))
            .map(CodexLauncherOutput::observed_stream_status);
        let confirmed_current_turn_tag = !provisional_turn
            && replaying_closed_ordinary_gen.is_none()
            && event_turn_id.is_some()
            && event_turn_id == turn_id;
        state.classify_codex_reused_terminal(
            session_id,
            runtime_token,
            current_gen,
            key,
            item,
            stream_status.as_ref(),
            confirmed_current_turn_tag,
            event_turn_id.is_none() || provisional_turn,
            has_current_call,
            current_call_is_selected,
            already_retired_current,
            launch_calls,
        )
    } else {
        CodexReusedTerminalOwnership::Unambiguous
    };
    match &reused_ownership {
        CodexReusedTerminalOwnership::Ambiguous | CodexReusedTerminalOwnership::AlreadyHandled => {
            return CodexCommandTerminalRoute::Drop;
        }
        CodexReusedTerminalOwnership::ExactCollisionMarkerCleared { locator_key } => {
            if let Some(key) = item_key {
                launch_calls.record_handled_earlier_terminal(key, locator_key);
            }
            return CodexCommandTerminalRoute::Drop;
        }
        CodexReusedTerminalOwnership::AmbiguousOrdinarySettled { affects_current } => {
            if *affects_current && let Some(key) = item_key {
                *completion_accepted = true;
                launch_calls.retire_active_terminal_item_with_settlement(
                    key,
                    runtime_generation,
                    item,
                    None,
                    None,
                    provisional_turn,
                    false,
                    None,
                );
                return CodexCommandTerminalRoute::AmbiguousOrdinaryCurrent { active_capture_id };
            }
            return CodexCommandTerminalRoute::Drop;
        }
        _ => {}
    }
    let is_earlier_generation = matches!(
        reused_ownership,
        CodexReusedTerminalOwnership::EarlierGeneration { .. }
            | CodexReusedTerminalOwnership::EarlierUnboundLocator { .. }
            | CodexReusedTerminalOwnership::EarlierUniqueNoLocator { .. }
    );
    let is_current_generation = matches!(
        reused_ownership,
        CodexReusedTerminalOwnership::CurrentGeneration { .. }
    );
    let (target_filter, earlier_locator_key) = match &reused_ownership {
        CodexReusedTerminalOwnership::EarlierGeneration {
            execution_id,
            carried_run_dir_key,
            locator_key,
            allow_unbound_observation,
        } => (
            CodexReportedEndTarget::ByLocator {
                allow_unbound_carried: execution_id.is_some() && carried_run_dir_key.is_none(),
                execution_id: execution_id.clone(),
                carried_run_dir_key: carried_run_dir_key.clone(),
                locator_key: locator_key.clone(),
                allow_unbound_observation: *allow_unbound_observation,
            },
            Some(locator_key.clone()),
        ),
        CodexReusedTerminalOwnership::EarlierUnboundLocator {
            execution_id,
            locator_key,
        } => (
            CodexReportedEndTarget::ByUnboundLocator {
                execution_id: execution_id.clone(),
                locator_key: locator_key.clone(),
            },
            Some(locator_key.clone()),
        ),
        CodexReusedTerminalOwnership::EarlierUniqueNoLocator { execution_id } => (
            CodexReportedEndTarget::ByExecution {
                execution_id: execution_id.clone(),
            },
            None,
        ),
        _ if is_command_execution
            && is_terminal_exit
            && event_thread == session_thread_id
            && (explicit_earlier_turn || active_call_mismatch || !turn_started) =>
        {
            let exclude_gen = (explicit_earlier_turn
                || active_call_mismatch
                || replaying_other_closed_ordinary
                || provisional_known_earlier_turn)
                .then_some(runtime_generation)
                .flatten();
            // Pass an earlier-generation turn fence only when the event
            // actually names an earlier turn or arrived while idle; on
            // `active_call_mismatch`, a successor-tagged frame carries the
            // excluded current turn's tag and must not fence out earlier runs.
            let earlier_event_turn_id = if explicit_earlier_turn || !turn_started {
                event_turn_id
            } else {
                None
            };
            if let Some(key) = item_key {
                match state.resolve_codex_earlier_locator_target(
                    session_id,
                    runtime_token,
                    exclude_gen,
                    earlier_event_turn_id,
                    current_call_is_selected,
                    key,
                    item,
                    launch_calls,
                ) {
                    CodexEarlierLocatorResolution::ExactCollisionMarkerCleared { locator_key } => {
                        launch_calls.record_handled_earlier_terminal(key, &locator_key);
                        return CodexCommandTerminalRoute::Drop;
                    }
                    CodexEarlierLocatorResolution::ContradictoryProvenEarlier {
                        turn_generation: earlier_gen,
                    } => {
                        if let (Some(thread), Some(command)) = (
                            session_thread_id,
                            item.get("command").and_then(Value::as_str),
                        ) {
                            let card_id = launch_calls.peek_retained_closed_command_card(
                                thread,
                                runtime_token,
                                earlier_gen,
                                key,
                            );
                            if super::launcher_output::settle_contradictory_closed_ordinary_execution(
                                state,
                                session_id,
                                runtime_token,
                                thread,
                                earlier_gen,
                                turn_started,
                                runtime_generation,
                                key,
                                command,
                                item,
                                card_id.as_deref(),
                            ) {
                                launch_calls.take_retained_closed_command_card(
                                    thread,
                                    runtime_token,
                                    earlier_gen,
                                    key,
                                );
                            }
                        }
                        return CodexCommandTerminalRoute::Drop;
                    }
                    CodexEarlierLocatorResolution::AmbiguousOrdinarySettled
                    | CodexEarlierLocatorResolution::AlreadyHandledEarlier => {
                        return CodexCommandTerminalRoute::Drop;
                    }
                    CodexEarlierLocatorResolution::DropNoOp => {
                        if !explicit_earlier_turn
                            && !active_call_mismatch
                            && !turn_started
                            && runtime_generation.is_some()
                            && !codex_command_is_recognized_test(
                                item.get("command").and_then(Value::as_str),
                            )
                        {
                            // A non-launcher visible command (such as
                            // `test-launcher.mjs summary <dir>`) arriving right
                            // after `turn/completed`: skip late Engram
                            // settlement so earlier selected runs stay intact,
                            // and let the visible-turn filter finish its card
                            // scoped to `runtime_generation`.
                            return CodexCommandTerminalRoute::Continue {
                                reused_ownership: CodexReusedTerminalOwnership::CurrentGeneration {
                                    execution_id: None,
                                    locator_key: None,
                                },
                                active_capture_id,
                            };
                        }
                        return CodexCommandTerminalRoute::Drop;
                    }
                    CodexEarlierLocatorResolution::MatchedOpen {
                        execution_id,
                        carried_run_dir_key,
                        locator_key,
                    } => (
                        CodexReportedEndTarget::ByLocator {
                            allow_unbound_observation: execution_id.is_none()
                                && carried_run_dir_key.is_some(),
                            allow_unbound_carried: execution_id.is_some()
                                && carried_run_dir_key.is_none(),
                            execution_id,
                            carried_run_dir_key,
                            locator_key: locator_key.clone(),
                        },
                        Some(locator_key),
                    ),
                    CodexEarlierLocatorResolution::UnboundLocator {
                        execution_id,
                        locator_key,
                    } => (
                        CodexReportedEndTarget::ByUnboundLocator {
                            execution_id,
                            locator_key: locator_key.clone(),
                        },
                        Some(locator_key),
                    ),
                    CodexEarlierLocatorResolution::MatchedUniqueNoLocator { execution_id } => {
                        (CodexReportedEndTarget::ByExecution { execution_id }, None)
                    }
                    CodexEarlierLocatorResolution::NoLocator => {
                        (CodexReportedEndTarget::ByCommand, None)
                    }
                }
            } else {
                (CodexReportedEndTarget::ByCommand, None)
            }
        }
        _ => (CodexReportedEndTarget::ByCommand, None),
    };
    let exclude_turn_generation = (explicit_earlier_turn
        || active_call_mismatch
        || is_earlier_generation
        || replaying_other_closed_ordinary
        || provisional_known_earlier_turn)
        .then_some(runtime_generation)
        .flatten();
    if is_command_execution
        && is_terminal_exit
        && event_thread.is_some()
        && event_thread == session_thread_id
        && turn_started
        && !explicit_earlier_turn
        && !active_call_mismatch
        && !is_earlier_generation
        && has_current_call
        && (current_call_is_selected || is_current_generation)
        && let Some(key) = item_key
    {
        // Retire a proven current-turn active call before handing off to Engram
        // so detached FULL registration Phase 2 cannot observe a live token
        // while `ended_at` remains unset for the detached worker.
        let (settled_exec, settled_loc) = reused_ownership.current_settlement();
        *completion_accepted = true;
        let declined_abandoned = codex_terminal_is_clean_declined_abandonment(
            provisional_turn,
            settled_loc.as_deref(),
            active_capture_id.as_ref(),
            turn_state,
            item,
            &reused_ownership,
        );
        let settled_exit = (!provisional_turn).then(|| EngramHost::codex_command_exit(item));
        launch_calls.retire_active_terminal_item_with_settlement(
            key,
            runtime_generation,
            item,
            settled_exec,
            settled_loc,
            provisional_turn,
            declined_abandoned,
            settled_exit,
        );
    }
    if !is_current_generation && is_terminal_exit {
        let outcome = take_shared_codex_late_command_end_excluding(
            state,
            session_id,
            session_thread_id,
            message,
            item,
            exclude_turn_generation,
            &target_filter,
            !active_call_mismatch,
            launch_calls.replaying_artifact_override(),
        );
        #[cfg(test)]
        if let Some(key) = item_key {
            crate::codex::run_before_launch_only_observe_hook(key);
        }
        if outcome.consumed_terminal
            && let (Some(key), Some(locator_key)) = (item_key, earlier_locator_key.as_deref())
        {
            launch_calls.record_handled_earlier_terminal(key, locator_key);
        }
        if outcome.taken_carried {
            if exclude_turn_generation.is_none()
                && let Some(key) = item_key
            {
                *completion_accepted = true;
                launch_calls.retire_active_terminal_item(key, runtime_generation, item, false);
            }
            return CodexCommandTerminalRoute::DropCarried;
        }
    }
    if active_call_mismatch
        || is_earlier_generation
        || replaying_closed_ordinary_gen.is_some()
        || provisional_known_earlier_turn
    {
        return CodexCommandTerminalRoute::Drop;
    }
    CodexCommandTerminalRoute::Continue {
        reused_ownership,
        active_capture_id,
    }
}

/// Hands the end in a typed or legacy command `item`, whichever turn
/// it names, to the Engram host, which takes it only for a test a turn's close
/// carried under exactly this item's id (`EngramHost::codex_reported_end`).
/// Only an end on the session's own thread, of an item with an id, that
/// ended, is handed over: a command keyed by its line names no one run.
/// Returns whether it was taken.
pub(crate) fn take_shared_codex_late_command_end(
    state: &AppState,
    session_id: &str,
    session_thread_id: Option<&str>,
    message: &Value,
    item: &Value,
) -> bool {
    take_shared_codex_late_command_end_excluding(
        state,
        session_id,
        session_thread_id,
        message,
        item,
        None,
        &CodexReportedEndTarget::ByCommand,
        true,
        None,
    )
    .taken_carried
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn take_shared_codex_late_command_end_excluding(
    state: &AppState,
    session_id: &str,
    session_thread_id: Option<&str>,
    message: &Value,
    item: &Value,
    exclude_turn_generation: Option<u64>,
    target_filter: &CodexReportedEndTarget,
    allow_forget_uncarried_running: bool,
    artifact_replay_override: Option<&CodexArtifactReplayOverride>,
) -> CodexReportedEndOutcome {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        (method, item.get("type").and_then(Value::as_str)),
        ("item/completed", Some("commandExecution"))
            | ("codex/event/item_completed", Some("CommandExecution"))
    ) {
        return CodexReportedEndOutcome::default();
    }
    let thread = shared_codex_session_thread_id(method, message);
    if thread.is_none() || thread != session_thread_id {
        return CodexReportedEndOutcome::default();
    }
    let (Some(key), Some(command)) = (
        item.get("id").and_then(Value::as_str),
        item.get("command").and_then(Value::as_str),
    ) else {
        return CodexReportedEndOutcome::default();
    };
    let exit = EngramHost::codex_command_exit(item);
    if exit == EngramCommandExit::NotFinished {
        return CodexReportedEndOutcome::default();
    }
    let output = item
        .get("aggregatedOutput")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host = state.engram_host();
    match target_filter {
        CodexReportedEndTarget::ByCommand => {
            if artifact_replay_override.is_some() {
                state.note_engram_reported_end_with_artifact_override_excluding(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    ReportedEndTargetFilter::ByCommand,
                    allow_forget_uncarried_running,
                    artifact_replay_override,
                    #[cfg(test)]
                    || {},
                )
            } else {
                host.codex_reported_end(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    allow_forget_uncarried_running,
                )
            }
        }
        CodexReportedEndTarget::ByLocator {
            execution_id,
            carried_run_dir_key,
            locator_key,
            allow_unbound_observation,
            allow_unbound_carried,
        } => {
            if artifact_replay_override.is_some() {
                state.note_engram_reported_end_with_artifact_override_excluding(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    ReportedEndTargetFilter::ByLocator {
                        execution_id: execution_id.as_deref(),
                        carried_run_dir_key: carried_run_dir_key.as_deref(),
                        locator_key,
                        allow_unbound_observation: *allow_unbound_observation,
                        allow_unbound_carried: *allow_unbound_carried,
                    },
                    allow_forget_uncarried_running,
                    artifact_replay_override,
                    #[cfg(test)]
                    || {},
                )
            } else {
                host.codex_reported_end_for_locator(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    execution_id.as_deref(),
                    carried_run_dir_key.as_deref(),
                    locator_key,
                    *allow_unbound_observation,
                    *allow_unbound_carried,
                    allow_forget_uncarried_running,
                )
            }
        }
        CodexReportedEndTarget::ByUnboundLocator {
            execution_id,
            locator_key,
        } => {
            if artifact_replay_override.is_some() {
                state.note_engram_reported_end_with_artifact_override_excluding(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    ReportedEndTargetFilter::ByUnboundLocator {
                        execution_id: execution_id.as_deref(),
                        locator_key,
                    },
                    allow_forget_uncarried_running,
                    artifact_replay_override,
                    #[cfg(test)]
                    || {},
                )
            } else {
                host.codex_reported_end_for_unbound_locator(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    execution_id.as_deref(),
                    locator_key,
                    allow_forget_uncarried_running,
                )
            }
        }
        CodexReportedEndTarget::ByExecution { execution_id } => {
            if artifact_replay_override.is_some() {
                state.note_engram_reported_end_with_artifact_override_excluding(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    ReportedEndTargetFilter::ByExecution {
                        execution_id: execution_id.as_deref(),
                    },
                    allow_forget_uncarried_running,
                    artifact_replay_override,
                    #[cfg(test)]
                    || {},
                )
            } else {
                host.codex_reported_end_for_execution(
                    session_id,
                    key,
                    command,
                    output,
                    exit,
                    exclude_turn_generation,
                    execution_id.as_deref(),
                    allow_forget_uncarried_running,
                )
            }
        }
    }
}

/// Extracts the turn id from a Codex event by probing the several
/// pointer locations Codex uses across protocol versions (`msg.turn_id`,
/// `turnId`, `turn_id`, `id`, `turn.id`).
pub(crate) fn shared_codex_event_turn_id<'a>(message: &'a Value) -> Option<&'a str> {
    message
        .pointer("/params/msg/turn_id")
        .and_then(Value::as_str)
        .or_else(|| message.pointer("/params/turnId").and_then(Value::as_str))
        .or_else(|| message.pointer("/params/turn_id").and_then(Value::as_str))
        .or_else(|| message.pointer("/params/id").and_then(Value::as_str))
        .or_else(|| message.pointer("/params/turn/id").and_then(Value::as_str))
}

/// Returns `true` when an event belongs to the currently in-flight
/// turn. Events without a turn id ride along with the active turn;
/// events with a turn id must match exactly. Used to drop stale events
/// that Codex sometimes emits after a turn has ended.
pub(crate) fn shared_codex_event_matches_active_turn(
    current_turn_id: Option<&str>,
    event_turn_id: Option<&str>,
) -> bool {
    match current_turn_id {
        Some(current) => {
            event_turn_id.is_none() || matches!(event_turn_id, Some(event) if current == event)
        }
        None => false,
    }
}

/// Matches shared Codex final-output events against either the active turn or
/// the most recently completed turn.
pub(crate) fn shared_codex_event_matches_visible_turn(
    current_turn_id: Option<&str>,
    completed_turn_id: Option<&str>,
    event_turn_id: Option<&str>,
) -> bool {
    if shared_codex_event_matches_active_turn(current_turn_id, event_turn_id) {
        return true;
    }

    matches!(
        (current_turn_id, completed_turn_id, event_turn_id),
        (None, Some(completed), Some(event)) if completed == event
    )
}

/// Variant of `shared_codex_event_matches_active_turn` for
/// method-bearing app-server traffic: events without a turn id are
/// accepted only once `turn/started` has already arrived, preventing
/// events from leaking in before the turn is officially open.
pub(crate) fn shared_codex_app_server_event_matches_active_turn(
    current_turn_id: Option<&str>,
    turn_started: bool,
    event_turn_id: Option<&str>,
) -> bool {
    match current_turn_id {
        Some(current) if turn_started => match event_turn_id {
            Some(event) => current == event,
            None => true,
        },
        None => turn_started && event_turn_id.is_none(),
        Some(_) => false,
    }
}

/// Inserts an assistant-authored notice message into the session,
/// placing it above the final assistant reply if the first visible
/// assistant message has already been anchored; otherwise appends at
/// the tail.
fn push_shared_codex_turn_notice(
    state: &AppState,
    session_id: &str,
    turn_state: &mut CodexTurnState,
    text: &str,
) -> Result<()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    let message = Message::Text {
        attachments: Vec::new(),
        id: state.allocate_message_id(),
        timestamp: stamp_now(),
        author: Author::Assistant,
        text: trimmed.to_owned(),
        expanded_text: None,
        source: None,
    };

    if let Some(anchor_message_id) = turn_state.first_visible_assistant_message_id.as_deref() {
        state.insert_message_before(session_id, anchor_message_id, message)?;
        return Ok(());
    }

    state.push_message(session_id, message)
}

/// Surfaces a `model/rerouted` event as an inline notice explaining
/// that Codex switched models mid-turn (including the cyber-activity
/// reason when reported). Drops events whose turn id does not match
/// the active turn and silently ignores reroutes where the source and
/// destination models are identical.
fn handle_shared_codex_model_rerouted(
    message: &Value,
    state: &AppState,
    session_id: &str,
    current_turn_id: Option<&str>,
    turn_state: &mut CodexTurnState,
    _recorder: &mut impl TurnRecorder,
) -> Result<()> {
    let event_turn_id = shared_codex_event_turn_id(message);
    if !shared_codex_event_matches_active_turn(current_turn_id, event_turn_id) {
        return Ok(());
    }

    let Some(from_model) = message.pointer("/params/fromModel").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(to_model) = message.pointer("/params/toModel").and_then(Value::as_str) else {
        return Ok(());
    };
    if from_model == to_model {
        return Ok(());
    }

    let reason = match message.pointer("/params/reason").and_then(Value::as_str) {
        Some("highRiskCyberActivity") => " because it detected high-risk cyber activity",
        Some(_) | None => "",
    };
    let notice = format!("Codex rerouted this turn from `{from_model}` to `{to_model}`{reason}.");
    push_shared_codex_turn_notice(state, session_id, turn_state, &notice)
}

/// Surfaces a `thread/compacted` event as an inline notice so users
/// see that Codex reduced the thread's context for the current turn.
/// Drops events whose turn id does not match the active turn.
fn handle_shared_codex_thread_compacted(
    message: &Value,
    state: &AppState,
    session_id: &str,
    current_turn_id: Option<&str>,
    turn_state: &mut CodexTurnState,
    _recorder: &mut impl TurnRecorder,
) -> Result<()> {
    let event_turn_id = shared_codex_event_turn_id(message);
    // Even a boundary outside the active work turn requests fresh context.
    // The refresh path preserves undelivered/in-flight pages for delivery.
    state.mark_engram_context_nudge_pending(session_id);
    if !shared_codex_event_matches_active_turn(current_turn_id, event_turn_id) {
        return Ok(());
    }

    push_shared_codex_turn_notice(
        state,
        session_id,
        turn_state,
        "Codex compacted the thread context for this turn.",
    )
}

/// Reconciles a fully-delivered agent-message item against whatever
/// has already been streamed for the same `item_id`. If nothing was
/// streamed, the trimmed text opens a streaming message so later final
/// variants for the same item can still append/replace in place; otherwise
/// completion republishes the canonical body even when the server's stream
/// already matches, so a client that missed a suffix can repair it.
/// Finalizes any prior streaming text
/// when switching to a new `item_id`.
pub(crate) fn record_completed_codex_agent_message(
    turn_state: &mut CodexTurnState,
    recorder: &mut impl TurnRecorder,
    state: &AppState,
    session_id: &str,
    item_id: &str,
    text: &str,
) -> Result<()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    if turn_state.current_agent_message_id.as_deref() != Some(item_id) {
        recorder.finish_streaming_text()?;
        turn_state.current_agent_message_id = Some(item_id.to_owned());
    }

    if !turn_state.streamed_agent_message_item_ids.contains(item_id) {
        turn_state
            .streamed_agent_message_item_ids
            .insert(item_id.to_owned());
        turn_state
            .streamed_agent_message_text_by_item_id
            .insert(item_id.to_owned(), trimmed.to_owned());
        begin_codex_assistant_output(turn_state, recorder)?;
        recorder.text_delta(trimmed)?;
        recorder.replace_streaming_text(trimmed)?;
        return remember_codex_first_assistant_message_id(state, session_id, turn_state);
    }

    let entry = turn_state
        .streamed_agent_message_text_by_item_id
        .entry(item_id.to_owned())
        .or_default();
    let update = next_completed_codex_text_update(entry, trimmed);
    begin_codex_assistant_output(turn_state, recorder)?;
    match update {
        CompletedTextUpdate::NoChange => recorder.republish_streaming_text(trimmed),
        CompletedTextUpdate::Append(unseen_suffix) => {
            recorder.text_delta(&unseen_suffix)?;
            recorder.republish_streaming_text(trimmed)
        }
        CompletedTextUpdate::Replace(replacement_text) => {
            recorder.replace_streaming_text(&replacement_text)
        }
    }?;
    remember_codex_first_assistant_message_id(state, session_id, turn_state)
}

/// Handles the Codex-specific `codex/event/item_completed` payload
/// (agent message or command execution). Accepts events from either
/// the active turn or the most recently completed turn so late-arriving
/// finalizations still land correctly.
pub(crate) fn handle_shared_codex_event_item_completed(
    message: &Value,
    _state: &AppState,
    _session_id: &str,
    current_turn_id: Option<&str>,
    completed_turn_id: Option<&str>,
    _turn_state: &mut CodexTurnState,
    recorder: &mut impl TurnRecorder,
) -> Result<()> {
    let event_turn_id = shared_codex_event_turn_id(message);
    if !shared_codex_event_matches_visible_turn(current_turn_id, completed_turn_id, event_turn_id) {
        return Ok(());
    }

    let Some(item) = message.pointer("/params/msg/item") else {
        return Ok(());
    };

    match item.get("type").and_then(Value::as_str) {
        // Agent-message completion is authoritative only on the typed v2
        // `item/completed` path. Ignore the legacy mirror here so it cannot
        // race typed deltas or replace their in-flight text.
        Some("AgentMessage") => {}
        Some("CommandExecution") => {
            if let Some(command) = item.get("command").and_then(Value::as_str) {
                let explicit_id = item.get("id").and_then(Value::as_str);
                let key = explicit_id.unwrap_or(command);
                let output = item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let status = match item.get("status").and_then(Value::as_str) {
                    Some("completed")
                        if item.get("exitCode").and_then(Value::as_i64) == Some(0) =>
                    {
                        CommandStatus::Success
                    }
                    Some("completed") => CommandStatus::Error,
                    Some("failed") | Some("declined") => CommandStatus::Error,
                    _ => CommandStatus::Running,
                };
                if item.get("status").and_then(Value::as_str) == Some("declined") {
                    // A declined command never ran: a test check it started
                    // is dropped rather than reported as unknown.
                    recorder.command_abandoned_with_explicit_id(key, explicit_id)?;
                }
                recorder.command_completed_with_explicit_id_and_exit(
                    key,
                    explicit_id,
                    command,
                    output,
                    status,
                    EngramHost::codex_command_exit(item),
                )?;
            }
        }
        _ => {}
    }

    Ok(())
}
