// A notification from the agent. A `session/update` is dropped while the
// session loads its history. For Kimi it first passes the read-only
// gate: a read-only child that ran an approved call with other
// arguments, or that reports a mode which acts without asking while the
// prompt's mode gate is armed, has its turn cancelled and failed; the
// reported mode is then recorded for display. A Kimi config update is
// stored and goes no further; an OpenCode one is recorded for its config
// flow. The update is then applied to the transcript
// (session_update.rs). An `error` fails the turn; any other method is
// logged. Also which update kinds carry config options.
// New file, split from acp.rs.

use crate::acp::messages::log_unhandled_acp_event;
use crate::acp::opencode_config::record_opencode_config_notification;
use crate::acp::session_update::handle_acp_session_update;
use crate::claude::EngramObservationProvenance;
use crate::kimi::{kimi_mode_gate_armed, kimi_mode_keeps_permission_gate, kimi_reported_mode};
use crate::runtime::{AcpRuntimeCommand, AcpRuntimeState, AcpTurnState};
use crate::session::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use crate::turn::recorders::SessionRecorder;
use crate::turns::summarize_error;
use anyhow::Result;
use serde_json::Value;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// Handles ACP notification.
pub(crate) fn handle_acp_notification(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    input_tx: &Sender<AcpRuntimeCommand>,
    turn_state: &mut AcpTurnState,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    match method {
        "session/update" => {
            let generation = {
                let runtime = runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned");
                if runtime.is_loading_history {
                    return Ok(());
                }
                // Tool IDs are local to the provider conversation. Never give
                // another conversation's frame the current prompt's owner.
                if agent == AcpAgent::Gemini
                    && matches!(
                        message
                            .pointer("/params/update/sessionUpdate")
                            .and_then(Value::as_str),
                        Some("tool_call" | "tool_call_update")
                    )
                {
                    let conversation = message.pointer("/params/sessionId").and_then(Value::as_str);
                    if !runtime.gemini_prompt_active
                        || runtime.observation_turn_generation.is_none()
                        || conversation.is_none_or(|id| id.trim().is_empty())
                        || conversation != runtime.current_session_id.as_deref()
                    {
                        return Ok(());
                    }
                    if turn_state.gemini_call_conversation.as_deref() != conversation {
                        turn_state.gemini_calls.clear();
                        turn_state.gemini_finished_calls.clear();
                        turn_state.gemini_call_conversation = runtime.current_session_id.clone();
                    }
                }
                runtime.observation_turn_generation
            };
            recorder.set_reported_start_runtime(Some(runtime_token.clone()));
            recorder.set_observation_provenance(match generation {
                Some(turn_generation) => EngramObservationProvenance::Runtime {
                    token: runtime_token.clone(),
                    turn_generation,
                },
                None => EngramObservationProvenance::Ambient,
            });
            let Some(update) = message.pointer("/params/update") else {
                log_unhandled_acp_event(agent, "ACP session/update missing params.update", message);
                return Ok(());
            };
            if agent == AcpAgent::Kimi {
                // The read-only gate's evidence: streamed arguments before a
                // permission request, and the rawInput reported after it.
                if let Some(mismatch) = turn_state.kimi_read_only.observe(update) {
                    state.stop_kimi_read_only_violation(
                        session_id,
                        runtime_token,
                        input_tx,
                        &format!(
                            "Kimi ran `{}` with arguments other than the ones TermAl approved for this read-only delegation, so TermAl stopped the turn",
                            mismatch.title
                        ),
                    )?;
                }
                let reported_mode = kimi_reported_mode(update);
                // Enforcement comes before the display record below, so a
                // failure to persist the display can never skip the Cancel.
                // Only inside the prompt window that began with TermAl's own
                // effective-mode ACK: a mode Kimi reports during session setup
                // is about to be replaced, and the ACK itself refuses the
                // prompt if it is not. Only a read-only child, whose effective
                // mode is always `default`, is stopped.
                if let Some(mode) = reported_mode
                    .as_deref()
                    .filter(|mode| !kimi_mode_keeps_permission_gate(mode))
                    .filter(|_| kimi_mode_gate_armed(runtime_state))
                {
                    state.stop_kimi_read_only_violation(
                        session_id,
                        runtime_token,
                        input_tx,
                        &format!(
                            "Kimi switched to `{mode}` mode, in which it acts without asking, so TermAl stopped this read-only delegation's turn"
                        ),
                    )?;
                }
                // The reported mode is shown to the user; it never decides an
                // approval or changes the session's chosen mode.
                if let Some(mode) = reported_mode.as_deref() {
                    state.record_kimi_current_mode(session_id, runtime_token, mode)?;
                }
            }
            if agent == AcpAgent::Kimi
                && update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| is_acp_config_update_kind(kind, agent))
            {
                return state.sync_kimi_config_observation(
                    session_id,
                    update,
                    None,
                    Some(runtime_token),
                    true,
                );
            }
            if agent == AcpAgent::OpenCode
                && update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| is_acp_config_update_kind(kind, agent))
            {
                record_opencode_config_notification(runtime_state, update);
            }
            handle_acp_session_update(
                update, state, session_id, input_tx, turn_state, recorder, agent,
            )?;
        }
        "error" => {
            if agent == AcpAgent::Gemini {
                runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned")
                    .gemini_prompt_active = false;
                turn_state.retire_gemini_calls();
            } else if agent == AcpAgent::Kimi {
                turn_state.clear_kimi_pending_placeholders();
            }
            let payload = message.get("params").unwrap_or(message);
            let detail = summarize_error(payload);
            state.fail_turn_if_runtime_matches(session_id, runtime_token, &detail)?;
        }
        _ => {
            log_unhandled_acp_event(
                agent,
                &format!("unhandled ACP notification `{method}`"),
                message,
            );
        }
    }

    Ok(())
}

/// Returns whether an ACP session update carries dynamic config options.
///
/// Both the reader-side OpenCode wake-up path and the writer-side dispatcher
/// must use this predicate so a newly supported protocol spelling cannot wake
/// only one half of the model-dependent config flow.
/// Gemini and Kimi also use ACP's singular spelling.
pub(crate) fn is_acp_config_update_kind(kind: &str, agent: AcpAgent) -> bool {
    matches!(kind, "config_options_update" | "config_update")
        || (matches!(agent, AcpAgent::Gemini | AcpAgent::Kimi) && kind == "config_option_update")
}
