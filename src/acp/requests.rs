// A request from the agent after admission: `session/request_permission`
// becomes a Kimi question, an answer from the Cursor mode, or an
// approval card, and any other method is refused as unsupported. Also
// choosing the permission option of an exact kind, whether a Gemini or
// OpenCode session auto-approves, and the session notice for a refusal.
// New file, split from acp.rs.

use crate::acp::messages::log_unhandled_acp_event;
use crate::acp_permission_summary::summarize_acp_permission_request;
use crate::delegations::read_only_session_delegation_block_locked;
use crate::kimi_questions::{kimi_permission_is_question, kimi_permission_question};
use crate::messages::{message_created_delta_parts_for_indices, push_message_on_record};
use crate::recorders::SessionRecorder;
use crate::runtime::{
    AcpPendingApproval, AcpRuntimeCommand, json_rpc_error_response_message,
    json_rpc_result_response_message,
};
use crate::session_runtime::AcpAgent;
use crate::state::{AppState, StateInner};
use crate::turns::{make_preview, stamp_now};
use crate::wire::{
    Agent, Author, CursorMode, GeminiApprovalMode, OpenCodeApprovalMode, SessionStatus,
};
use crate::wire_messages::Message;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::sync::mpsc::Sender;

// Direct-handler tests do not have a running reader to perform admission.
#[cfg(test)]
pub(crate) fn handle_acp_request(
    message: &Value,
    state: &AppState,
    session_id: &str,
    input_tx: &Sender<AcpRuntimeCommand>,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    let cursor_mode = if agent == AcpAgent::Cursor {
        Some(state.cursor_mode(session_id)?)
    } else {
        None
    };
    handle_admitted_acp_request(message, input_tx, recorder, agent, cursor_mode)
}

/// Handles an ACP request after admission by the reader.
pub(super) fn handle_admitted_acp_request(
    message: &Value,
    input_tx: &Sender<AcpRuntimeCommand>,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
    cursor_mode: Option<CursorMode>,
) -> Result<()> {
    let request_id = message
        .get("id")
        .cloned()
        .ok_or_else(|| anyhow!("ACP request missing id"))?;
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("ACP request missing method"))?;
    let params = message.get("params").unwrap_or(&Value::Null);

    match method {
        "session/request_permission" => {
            let options = params
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if agent == AcpAgent::Kimi && kimi_permission_is_question(params, &options) {
                let Some(question) = kimi_permission_question(params, &options) else {
                    // A malformed choice cannot fall back to generic Approve.
                    input_tx
                        .send(AcpRuntimeCommand::JsonRpcMessage(
                            json_rpc_result_response_message(
                                request_id,
                                json!({ "outcome": { "outcome": "cancelled" } }),
                            ),
                        ))
                        .map_err(|err| {
                            anyhow!("failed to dismiss malformed Kimi question: {err}")
                        })?;
                    return Ok(());
                };
                let approval = AcpPendingApproval {
                    question: Some(question),
                    allow_once_option_id: None,
                    allow_always_option_id: None,
                    reject_option_id: find_acp_permission_option(
                        &options,
                        &["reject_once", "reject_always"],
                    ),
                    request_id,
                };
                recorder.push_acp_user_input_request(approval)?;
                return Ok(());
            }

            let (description, detail) = summarize_acp_permission_request(params, agent);
            let approval = AcpPendingApproval {
                question: None,
                allow_once_option_id: find_acp_permission_option(&options, &["allow_once"]),
                allow_always_option_id: find_acp_permission_option(&options, &["allow_always"]),
                // Prefer a one-time refusal. If only persistent refusal exists,
                // deny the effect; the agent owns the scope of that denial.
                reject_option_id: find_acp_permission_option(
                    &options,
                    &["reject_once", "reject_always"],
                ),
                request_id,
            };

            let automatic_option =
                cursor_mode.and_then(|mode| cursor_permission_response_option_id(mode, &approval));
            if let Some(option_id) = automatic_option {
                input_tx
                    .send(AcpRuntimeCommand::JsonRpcMessage(
                        json_rpc_result_response_message(
                            approval.request_id.clone(),
                            json!({
                                "outcome": {
                                    "outcome": "selected",
                                    "optionId": option_id,
                                }
                            }),
                        ),
                    ))
                    .map_err(|err| {
                        anyhow!(
                            "failed to deliver automatic {} approval response: {err}",
                            agent.label()
                        )
                    })?;
            } else {
                recorder.push_acp_approval(
                    &format!("{} needs approval", agent.label()),
                    &description,
                    &detail,
                    approval,
                )?;
            }
        }
        _ => {
            let _ = input_tx.send(AcpRuntimeCommand::JsonRpcMessage(
                json_rpc_error_response_message(
                    request_id.clone(),
                    -32601,
                    format!("unsupported ACP request `{method}`"),
                ),
            ));
            log_unhandled_acp_event(agent, &format!("unhandled ACP request `{method}`"), message);
        }
    }

    Ok(())
}

fn cursor_permission_response_option_id(
    mode: CursorMode,
    approval: &AcpPendingApproval,
) -> Option<String> {
    match mode {
        CursorMode::Agent => approval
            .allow_once_option_id
            .clone()
            .or_else(|| approval.allow_always_option_id.clone()),
        CursorMode::Ask => None,
        // Only direct-handler tests exercise this arm. The reader handles Plan
        // before the generic request path.
        CursorMode::Plan => approval.reject_option_id.clone(),
    }
}

#[cfg(test)]
pub(crate) fn acp_permission_response_option_id(
    agent: AcpAgent,
    state: &AppState,
    session_id: &str,
    approval: &AcpPendingApproval,
) -> Result<Option<String>> {
    match agent {
        AcpAgent::Cursor => Ok(cursor_permission_response_option_id(
            state.cursor_mode(session_id)?,
            approval,
        )),
        AcpAgent::OpenCode => {
            // Policy is session-scoped and cannot change during an active turn.
            // Never promote a one-operation grant to a persistent allow_always.
            let inner = state.inner.lock().expect("state mutex poisoned");
            let allowed = opencode_auto_approval_allowed_locked(&inner, session_id);
            Ok(if allowed {
                approval.allow_once_option_id.clone()
            } else {
                None
            })
        }
        AcpAgent::Gemini | AcpAgent::Kimi => Ok(None),
    }
}

// Gemini's native approval mode is consumed at process launch. A settings
// change marks the existing reset owner; a future Yolo mode is not authority
// for the current process. No additional runtime policy snapshot is needed.
pub(super) fn gemini_auto_approval_allowed_locked(inner: &StateInner, session_id: &str) -> bool {
    inner.find_session_index(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        record.session.agent == Agent::Gemini
            && record.session.status == SessionStatus::Active
            && !record.runtime_stop_in_progress
            && !record.runtime_reset_required
            && record.session.gemini_approval_mode == Some(GeminiApprovalMode::Yolo)
            && read_only_session_delegation_block_locked(inner, Some(session_id)).is_none()
    })
}

// Reasons are bounded static policy text. Identity and Stop remain locked
// through answer handoff and the existing id/stamp/commit/delta owners.
pub(super) fn note_acp_permission_refusal_locked(
    state: &AppState,
    inner: &mut StateInner,
    session_id: &str,
    reason: &'static str,
) -> Result<()> {
    let index = inner
        .find_session_index(session_id)
        .expect("current ACP session");
    let message = Message::Text {
        attachments: Vec::new(),
        id: inner.next_message_id(),
        timestamp: stamp_now(),
        author: Author::System,
        text: reason.to_owned(),
        expanded_text: None,
        source: None,
    };
    let record = inner
        .session_mut_by_index(index)
        .expect("current ACP session");
    if record.runtime_projection_allowed() {
        record.session.preview = make_preview(reason);
    }
    let message_index = push_message_on_record(record, message);
    let creates = message_created_delta_parts_for_indices(record, vec![message_index]);
    let revision = state.commit_persisted_delta_locked(inner)?;
    state.publish_message_created_delta_parts(inner, revision, creates);
    Ok(())
}

pub(super) fn opencode_auto_approval_allowed_locked(inner: &StateInner, session_id: &str) -> bool {
    inner.find_session_index(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        // A pending manual card suspends auto-approval until status returns Active.
        record.session.agent == Agent::OpenCode
            && record.session.status == SessionStatus::Active
            && !record.runtime_stop_in_progress
            && record.session.opencode_approval_mode.unwrap_or_default()
                == OpenCodeApprovalMode::AutoApprove
            && read_only_session_delegation_block_locked(inner, Some(session_id)).is_none()
    })
}

/// The one option a request offers whose kind is exactly `allow_once`. Zero
/// or two or more mean the request is a choice (a question's answers) or
/// unknown, and it stays manual. `allow_always` is never selected.
pub(crate) fn acp_single_allow_once_option(options: &[Value]) -> Option<String> {
    let mut allow_once = options
        .iter()
        .filter(|option| option.get("kind").and_then(Value::as_str) == Some("allow_once"));
    let option = allow_once.next()?;
    if allow_once.next().is_some() {
        return None;
    }
    option
        .get("optionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Selects an exact ACP v1 kind and returns its opaque optionId unchanged.
/// Neither display text nor identifier spelling grants permission authority.
pub(crate) fn find_acp_permission_option(options: &[Value], kinds: &[&str]) -> Option<String> {
    kinds.iter().find_map(|kind| {
        options.iter().find_map(|option| {
            if option.get("kind").and_then(Value::as_str) != Some(*kind) {
                return None;
            }
            option
                .get("optionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
    })
}
