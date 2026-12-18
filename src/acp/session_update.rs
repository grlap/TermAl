// Applying a `session/update` to the transcript: thought and message
// chunks, and tool calls and their updates (tool_calls.rs). A config
// update is synced to the session's model options, with Cursor's mode,
// or for OpenCode queued for the writer to reconcile; on the reader
// path Gemini's are consumed in messages.rs and Kimi's in
// notifications.rs before they reach this file. Cursor's `mode_update`
// sets the session's mode. Also flushing buffered thinking and
// streaming text when the turn's state ends. New file, split from acp.rs.

use crate::acp::messages::log_unhandled_acp_event;
use crate::acp::notifications::is_acp_config_update_kind;
use crate::acp::opencode_config::{acp_model_options, current_acp_config_option_value};
use crate::acp::tool_calls::{
    acp_tool_command, acp_tool_cwd, acp_tool_identity, finish_acp_tool_call,
};
use crate::engram::check::EngramCommandExit;
use crate::engram::turn_checks::{EngramHost, engram_interference_tick};
use crate::runtime::{AcpRuntimeCommand, AcpTurnState};
use crate::session::AcpAgent;
use crate::state::AppState;
use crate::turn::recorders::{SessionRecorder, TurnRecorder};
use crate::wire::CursorMode;
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::sync::mpsc::Sender;

/// Handles ACP session update.
pub(crate) fn handle_acp_session_update(
    update: &Value,
    state: &AppState,
    session_id: &str,
    input_tx: &Sender<AcpRuntimeCommand>,
    turn_state: &mut AcpTurnState,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    let Some(update_type) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return Ok(());
    };

    match update_type {
        "agent_thought_chunk" => {
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                turn_state.thinking_buffer.push_str(text);
            }
        }
        "agent_message_chunk" => {
            finish_acp_thinking(recorder, &mut turn_state.thinking_buffer, agent)?;
            let next_message_id = update
                .get("messageId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if turn_state.current_agent_message_id != next_message_id {
                recorder.finish_streaming_text()?;
                turn_state.current_agent_message_id = next_message_id;
            }
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                recorder.text_delta(text)?;
            }
        }
        "tool_call" | "tool_call_update" => {
            // Capture the interference tick on adapter entry before buffered
            // thinking or streaming-text flushes acquire the state lock.
            let frame_observed_at = engram_interference_tick();
            let create = update_type == "tool_call";
            let identity = acp_tool_identity(update, agent);
            let gemini = agent == AcpAgent::Gemini;
            if gemini && identity.is_some() {
                let origin = &recorder.recorder_state.observation_provenance;
                if turn_state.gemini_call_origin != *origin {
                    turn_state.retire_gemini_calls();
                    turn_state.gemini_call_origin = origin.clone();
                }
            }
            if agent == AcpAgent::Kimi && identity.is_some() {
                turn_state.reset_kimi_pending_placeholders_if_origin_changed(
                    &recorder.recorder_state.observation_provenance,
                );
            }
            // An identified frame must be visible to admission before a
            // concurrent scan can retire a writer during either flush.
            // Ignored frames still drain the same transcript prefix.
            let needs_flush = create || !turn_state.thinking_buffer.is_empty();
            let mut flush = |recorder: &mut SessionRecorder| -> Result<()> {
                finish_acp_thinking(recorder, &mut turn_state.thinking_buffer, agent)?;
                if create {
                    recorder.finish_streaming_text()?;
                }
                Ok(())
            };
            let Some((key, command)) = identity else {
                return flush(recorder);
            };
            let status = update.get("status").and_then(Value::as_str);
            let cancelled = matches!(status, Some("cancelled" | "canceled"));
            let terminal = cancelled || matches!(status, Some("completed" | "failed" | "error"));
            let starts = !terminal && (create || matches!(status, Some("pending" | "in_progress")));
            let ran = acp_tool_command(update, agent);
            let cwd = acp_tool_cwd(update);
            if gemini {
                // Only a create opens an invocation. A progress delta must
                // never recreate a closed call, even if it repeats rawInput.
                if key.trim().is_empty()
                    || turn_state.gemini_finished_calls.contains(&key)
                    || (!create && !turn_state.gemini_calls.contains_key(&key))
                {
                    return flush(recorder);
                }
                if create && !terminal {
                    if let Some(previous) = turn_state.gemini_calls.get_mut(&key) {
                        previous.conflicted = true;
                    }
                    turn_state.gemini_calls.entry(key.clone()).or_default();
                }
                if terminal {
                    turn_state.gemini_finished_calls.insert(key.clone());
                }
                if let Some(call) = turn_state.gemini_calls.get_mut(&key) {
                    // An end cannot supply its own missing start evidence.
                    if terminal && call.command.is_none() {
                        call.conflicted = true;
                    }
                    call.observe(update, ran, cwd);
                }
            }
            let gemini_conflicted = gemini
                && turn_state
                    .gemini_calls
                    .get(&key)
                    .is_some_and(|call| call.conflicted);
            if starts {
                // Kimi streams inputs into a pending placeholder before dispatch.
                let placeholder = if create {
                    status == Some("pending")
                } else {
                    update.get("rawInput").is_none()
                };
                if agent == AcpAgent::Kimi && placeholder {
                    if create {
                        AcpTurnState::note_kimi_pending_placeholder(
                            &mut turn_state.kimi_pending_placeholders,
                            &key,
                        );
                    }
                    return flush(recorder);
                }
                let kimi_first_dispatch = if agent == AcpAgent::Kimi {
                    if create {
                        AcpTurnState::clear_kimi_pending_placeholder(
                            &mut turn_state.kimi_pending_placeholders,
                            &key,
                        );
                        false
                    } else {
                        AcpTurnState::take_kimi_pending_placeholder(
                            &mut turn_state.kimi_pending_placeholders,
                            &key,
                        )
                    }
                } else {
                    false
                };
                let display = ran.or_else(|| turn_state.gemini_calls.get(&key)?.command.as_deref());
                return recorder.command_started_in_at_with_conflict(
                    &key,
                    display.unwrap_or(&command),
                    ran,
                    cwd,
                    !create && !kimi_first_dispatch,
                    gemini_conflicted,
                    frame_observed_at,
                    flush,
                );
            }
            if needs_flush {
                recorder.command_described_with_flush(
                    &key,
                    ran,
                    cwd,
                    !terminal,
                    gemini_conflicted,
                    flush,
                )?;
            } else {
                recorder.command_described_with_flush(
                    &key,
                    ran,
                    cwd,
                    !terminal,
                    gemini_conflicted,
                    |_| Ok(()),
                )?;
            }
            if terminal {
                if agent == AcpAgent::Kimi {
                    AcpTurnState::clear_kimi_pending_placeholder(
                        &mut turn_state.kimi_pending_placeholders,
                        &key,
                    );
                }
                // Consume the open invocation on either terminal frame shape.
                // An unmatched end can still update its card, never prove a run.
                let open = turn_state.gemini_calls.remove(&key);
                let conflicted = gemini && open.as_ref().is_some_and(|call| call.conflicted);
                let reported = if gemini {
                    open.as_ref()
                        .filter(|call| !call.conflicted && !cancelled)
                        .and_then(|call| call.command.as_deref())
                } else {
                    ran
                };
                let exit = if cancelled || (gemini && reported.is_none()) {
                    EngramCommandExit::Unknown
                } else {
                    EngramHost::acp_command_exit(agent, update)
                };
                finish_acp_tool_call(
                    recorder,
                    &key,
                    reported.unwrap_or(&command),
                    reported,
                    conflicted,
                    update,
                    agent,
                    exit,
                )?;
            }
        }
        kind if is_acp_config_update_kind(kind, agent) => {
            if agent == AcpAgent::Kimi {
                bail!("Kimi config notifications require runtime identity");
            }
            if agent == AcpAgent::OpenCode {
                input_tx
                    .send(AcpRuntimeCommand::ReconcileOpenCodeConfig {
                        config_result: update.clone(),
                    })
                    .map_err(|err| {
                        anyhow!("failed to queue OpenCode config reconciliation: {err}")
                    })?;
            } else {
                // Kimi uses the runtime-fenced notification path above. Keep
                // the other adapters' existing full-replacement semantics.
                state.sync_session_model_options(
                    session_id,
                    current_acp_config_option_value(update, "model"),
                    acp_model_options(update, agent),
                )?;
                if agent == AcpAgent::Cursor {
                    state.sync_session_cursor_mode(session_id, acp_cursor_mode(update))?;
                }
            }
        }
        "available_commands_update" => {}
        "current_mode_update" if agent == AcpAgent::Kimi => {
            // Kimi mode is enforced by the pre-prompt manual approval ACK,
            // never adopted as a TermAl auto-approval policy.
        }
        "mode_update" => {
            if agent == AcpAgent::Cursor {
                state.sync_session_cursor_mode(session_id, acp_cursor_mode(update))?;
            }
        }
        other => {
            log_unhandled_acp_event(
                agent,
                &format!("unhandled ACP session/update `{other}`"),
                update,
            );
        }
    }

    Ok(())
}

/// Finishes ACP turn state.
pub(super) fn finish_acp_turn_state(
    recorder: &mut SessionRecorder,
    turn_state: &mut AcpTurnState,
    agent: AcpAgent,
) -> Result<()> {
    turn_state.retire_gemini_calls();
    turn_state.clear_kimi_pending_placeholders();
    finish_acp_thinking(recorder, &mut turn_state.thinking_buffer, agent)?;
    recorder.finish_streaming_text()
}

#[cfg(test)]
thread_local! {
    // Optional one-shot test hook invoked in `finish_acp_thinking` right after
    // flushing buffered thinking, before publishing a following tool card.
    pub(crate) static TEST_ACP_AFTER_THINKING_FLUSH:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Finishes ACP thinking.
fn finish_acp_thinking(
    recorder: &mut SessionRecorder,
    thinking_buffer: &mut String,
    agent: AcpAgent,
) -> Result<()> {
    if thinking_buffer.trim().is_empty() {
        thinking_buffer.clear();
        return Ok(());
    }

    let lines = thinking_buffer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    thinking_buffer.clear();
    if lines.is_empty() {
        return Ok(());
    }
    recorder.push_thinking(&format!("{} is thinking", agent.label()), lines)?;
    #[cfg(test)]
    if let Some(hook) = TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    Ok(())
}

/// Parses cursor mode ACP value.
fn parse_cursor_mode_acp_value(value: &str) -> Option<CursorMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "agent" => Some(CursorMode::Agent),
        "ask" => Some(CursorMode::Ask),
        "plan" => Some(CursorMode::Plan),
        _ => None,
    }
}

/// Handles ACP cursor mode.
fn acp_cursor_mode(update: &Value) -> Option<CursorMode> {
    current_acp_config_option_value(update, "mode")
        .or_else(|| {
            update
                .get("mode")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            update
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .and_then(|value| parse_cursor_mode_acp_value(&value))
}
