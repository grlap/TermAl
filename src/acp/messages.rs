// One message from the agent, on the reader thread. A reply goes to the
// request that waits for it. A `session/request_permission` is admitted
// under the state lock, which Stop and runtime replacement also take.
// Answered here: a stale Gemini or OpenCode request and a stale Cursor
// Plan-mode one are cancelled; Cursor's Plan mode, a read-only Gemini
// delegation and a Gemini Yolo mode awaiting a restart refuse, with a
// session notice; OpenCode and Gemini sessions that auto-approve select
// an allow-once option. Kimi's read-only gate (kimi/read_only.rs) and
// then its auto-approval (kimi/approvals.rs) decide and queue their own
// answers. Any other request goes to requests.rs, with the Cursor mode
// read at admission. Gemini's config notifications are consumed here;
// every other notification goes to notifications.rs. Also the
// diagnostic line for an unhandled event. New file, split from acp.rs.

use crate::acp::json_rpc::{acp_request_id_key, parse_acp_json_rpc_error};
use crate::acp::notifications::{handle_acp_notification, is_acp_config_update_kind};
use crate::acp::requests::{
    acp_single_allow_once_option, find_acp_permission_option, gemini_auto_approval_allowed_locked,
    handle_admitted_acp_request, note_acp_permission_refusal_locked,
    opencode_auto_approval_allowed_locked,
};
use crate::delegations::read_only_session_delegation_block_locked;
use crate::gemini::GeminiObservedModels;
use crate::runtime::{
    AcpPendingRequestMap, AcpResponseError, AcpRuntimeCommand, AcpRuntimeState, AcpTurnState,
    GeminiConfigReply, json_rpc_result_response_message,
};
use crate::session::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use crate::turn::recorders::SessionRecorder;
use crate::turns::default_cursor_mode;
use crate::wire::{CursorMode, GeminiApprovalMode, SessionStatus};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// Handles ACP message.
pub(crate) fn handle_acp_message(
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    pending_requests: &AcpPendingRequestMap,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    input_tx: &Sender<AcpRuntimeCommand>,
    turn_state: &mut AcpTurnState,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    if let Some(response_id) = message.get("id") {
        if message.get("result").is_some() || message.get("error").is_some() {
            let key = acp_request_id_key(response_id);
            let responder = pending_requests
                .lock()
                .expect("ACP pending requests mutex poisoned")
                .remove(&key);
            if let Some(responder) = responder {
                // The reader outlives the prompt. Discard incomplete calls on
                // either response before the writer can dispatch another turn.
                if responder.is_prompt && agent == AcpAgent::Gemini {
                    runtime_state
                        .lock()
                        .expect("ACP runtime state mutex poisoned")
                        .gemini_prompt_active = false;
                    turn_state.retire_gemini_calls();
                } else if responder.is_prompt && agent == AcpAgent::Kimi {
                    turn_state.clear_kimi_pending_placeholders();
                }
                let response = if let Some(result) = message.get("result") {
                    if let Some(scope) = responder.gemini_config_reply {
                        let mut runtime = runtime_state
                            .lock()
                            .expect("ACP runtime state mutex poisoned");
                        runtime
                            .receive_gemini_config_reply(scope, result, |external_id, config| {
                                state
                                    .observe_gemini_conversation_model(
                                        session_id,
                                        runtime_token,
                                        external_id,
                                        config,
                                    )
                                    .map_err(|error| {
                                        AcpResponseError::GeminiPersistence(format!("{error:#}"))
                                    })
                            })
                            .map(|()| result.clone())
                    } else {
                        Ok(result.clone())
                    }
                } else {
                    let error =
                        parse_acp_json_rpc_error(message.get("error").unwrap_or(&Value::Null));
                    let unsupported = match responder.gemini_config_reply {
                        Some(GeminiConfigReply::Setter(expected)) => runtime_state
                            .lock()
                            .expect("ACP runtime state mutex poisoned")
                            .receive_gemini_effort_refusal(&expected, &error),
                        _ => false,
                    };
                    Err(if unsupported {
                        AcpResponseError::GeminiUnsupportedEffort(error)
                    } else {
                        AcpResponseError::JsonRpc(error)
                    })
                };
                let _ = responder.sender.send(response);
            }
            return Ok(());
        }
    }

    let Some(method) = message.get("method").and_then(Value::as_str) else {
        log_unhandled_acp_event(agent, "ACP message missing method", message);
        return Ok(());
    };

    if message.get("id").is_some() {
        let mut cursor_mode = None;
        if matches!(
            agent,
            AcpAgent::OpenCode | AcpAgent::Gemini | AcpAgent::Cursor
        ) && method == "session/request_permission"
        {
            // Admission uses the same lock as Stop ownership and runtime replacement.
            // This is an unbounded std::mpsc send, not an IO/backpressure wait: keep
            // validation and enqueue indivisible so Stop cannot intervene between them.
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(session_id);
            if agent == AcpAgent::Cursor {
                let index = index.ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
                cursor_mode = Some(
                    inner.sessions[index]
                        .session
                        .cursor_mode
                        .unwrap_or_else(default_cursor_mode),
                );
            }
            let cursor_plan = cursor_mode == Some(CursorMode::Plan);
            let current = index.is_some_and(|index| {
                let record = &inner.sessions[index];
                record.session.agent == agent.agent()
                    && record.runtime.matches_runtime_token(runtime_token)
                    && !record.runtime_stop_in_progress
                    && !matches!(
                        record.session.status,
                        SessionStatus::Stopping | SessionStatus::Idle
                    )
            });
            let refusal = if current && cursor_plan {
                Some(
                    "TermAl refused this tool permission because Cursor is in Plan mode. Continue planning without this operation, or use a writable session in Agent mode to run it.",
                )
            } else if current && agent == AcpAgent::Gemini {
                if read_only_session_delegation_block_locked(&inner, Some(session_id)).is_some() {
                    Some(
                        "Gemini's read-only delegation refused a tool permission grant. Continue with operations allowed by Plan mode, or use a writable session for this operation.",
                    )
                } else {
                    inner.find_session_index(session_id).and_then(|index| {
                        let record = &inner.sessions[index];
                        (record.session.gemini_approval_mode == Some(GeminiApprovalMode::Yolo)
                            && record.runtime_reset_required)
                            .then_some("Gemini's selected Yolo mode is pending a runtime restart and cannot grant this turn's permission. Stop and start a new turn to apply the selected mode.")
                    })
                }
            } else {
                None
            };
            let options = message.pointer("/params/options").and_then(Value::as_array);
            // Cursor Agent/Ask keep their existing handling below. Only Plan
            // refusals use this runtime-fenced response and session notice.
            let outcome = if !current && (agent != AcpAgent::Cursor || cursor_plan) {
                Some(json!({"outcome": "cancelled"}))
            } else if refusal.is_some() {
                Some(
                    options
                        .and_then(|options| {
                            let kinds: &[&str] = if cursor_plan {
                                &["reject_once", "reject_always"]
                            } else {
                                &["reject_once"]
                            };
                            find_acp_permission_option(options, kinds)
                        })
                        .map(|option_id| json!({"outcome":"selected", "optionId":option_id}))
                        .unwrap_or_else(|| json!({"outcome":"cancelled"})),
                )
            } else {
                let option_id = match agent {
                    AcpAgent::OpenCode
                        if opencode_auto_approval_allowed_locked(&inner, session_id) =>
                    {
                        options.and_then(|options| {
                            find_acp_permission_option(options, &["allow_once"])
                        })
                    }
                    AcpAgent::Gemini if gemini_auto_approval_allowed_locked(&inner, session_id) => {
                        options.and_then(|options| acp_single_allow_once_option(options))
                    }
                    _ => None,
                };
                option_id.map(|option_id| json!({"outcome":"selected", "optionId":option_id}))
            };
            if let Some(outcome) = outcome {
                input_tx
                    .send(AcpRuntimeCommand::JsonRpcMessage(
                        json_rpc_result_response_message(
                            message["id"].clone(),
                            json!({"outcome": outcome}),
                        ),
                    ))
                    .map_err(|err| {
                        anyhow!(
                            "failed delivering {} permission response: {err}",
                            agent.label()
                        )
                    })?;
                // A failed handoff returns before any notice is fabricated.
                if let Some(reason) = refusal {
                    note_acp_permission_refusal_locked(state, &mut inner, session_id, reason)?;
                }
                return Ok(());
            }
        }
        // Kimi, in this order, each fenced by the same lock as Stop: a
        // read-only delegation child is answered by its gate
        // (kimi/read_only.rs), which always wins; then a session whose TermAl
        // policy is auto-approve answers ordinary tool asks with exactly one
        // allow-once option, regardless of title (kimi/approvals.rs).
        // Questions and plan decisions remain interactive.
        if agent == AcpAgent::Kimi && method == "session/request_permission" {
            if state.answer_kimi_read_only_permission(
                message,
                session_id,
                runtime_token,
                input_tx,
                &mut turn_state.kimi_read_only,
            )? {
                return Ok(());
            }
            if state.answer_kimi_auto_approval(message, session_id, runtime_token, input_tx)? {
                return Ok(());
            }
        }
        // Agent and Ask use the mode from admission, even if settings change
        // before the generic handler parses the request.
        #[cfg(test)]
        if cursor_mode.is_some()
            && let Some(before_fallback) = turn_state.before_cursor_permission_fallback.take()
        {
            before_fallback(state, session_id);
        }
        return handle_admitted_acp_request(message, input_tx, recorder, agent, cursor_mode);
    }

    if agent == AcpAgent::Gemini
        && method == "session/update"
        && let Some(update) = message.pointer("/params/update")
        && update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .is_some_and(|kind| is_acp_config_update_kind(kind, agent))
    {
        let Some(external_id) = message.pointer("/params/sessionId").and_then(Value::as_str) else {
            return Ok(());
        };
        let mut runtime = runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned");
        if !runtime.accepts_gemini_config_update(update) {
            return Ok(());
        }
        if runtime.current_session_id.as_deref() == Some(external_id) {
            let observed = state
                .observe_gemini_conversation_model(
                    session_id,
                    runtime_token,
                    external_id,
                    &GeminiObservedModels::from_config(update),
                )
                .map_err(|error| AcpResponseError::GeminiPersistence(format!("{error:#}")));
            if let Err(error) = runtime.store_gemini_conversation_config(update, observed) {
                eprintln!("Gemini config notification: {error}");
                return Ok(());
            }
            if runtime.gemini_refresh_active {
                return Ok(());
            }
            if let Err(error) = state.observe_gemini_acp_config(
                session_id,
                Some(runtime_token),
                None,
                update,
                true,
                &runtime,
            ) {
                eprintln!("Gemini config notification could not be saved: {error:#}");
            }
            return Ok(());
        }
        if runtime.current_session_id.is_none()
            && let Some(models) = pending_requests
                .lock()
                .expect("ACP pending requests mutex poisoned")
                .values_mut()
                .find_map(|pending| match &mut pending.gemini_config_reply {
                    Some(GeminiConfigReply::Continuation {
                        external_id: id,
                        models,
                    }) if id == external_id => Some(models),
                    _ => None,
                })
        {
            models.observe(update);
            // Keep scoped config during load without replaying transcript deltas.
            // The writer publishes the catalog after continuation succeeds.
            runtime.store_gemini_config(update.clone());
        }
        return Ok(());
    }

    handle_acp_notification(
        method,
        message,
        state,
        session_id,
        runtime_token,
        runtime_state,
        input_tx,
        turn_state,
        recorder,
        agent,
    )
}

pub(super) fn log_unhandled_acp_event(agent: AcpAgent, context: &str, message: &Value) {
    eprintln!(
        "{} acp diagnostic> {context}: {message}",
        agent.label().to_lowercase()
    );
}
