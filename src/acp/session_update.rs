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
use crate::engram::turn_checks::EngramHost;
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
            finish_acp_thinking(recorder, turn_state, agent)?;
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
        "tool_call" => {
            finish_acp_thinking(recorder, turn_state, agent)?;
            recorder.finish_streaming_text()?;
            if let Some((key, command)) = acp_tool_identity(update, agent) {
                let (ran, cwd) = (acp_tool_command(update, agent), acp_tool_cwd(update));
                match update.get("status").and_then(Value::as_str) {
                    Some("completed" | "failed" | "error") => {
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            &command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramHost::acp_command_exit(agent, update),
                        )?;
                    }
                    Some("cancelled" | "canceled") => {
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            &command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramCommandExit::Unknown,
                        )?;
                    }
                    status => {
                        // Kimi's pending create is the placeholder its provider streams
                        // the call's arguments into; the call is dispatched only by the
                        // later frame that carries its input, and a command registered
                        // from the placeholder would begin a check before its first
                        // snapshot (`named_late` in the turn's checks).
                        if agent != AcpAgent::Kimi || status != Some("pending") {
                            if let Some(ran_cmd) = ran {
                                turn_state
                                    .tool_call_commands
                                    .insert(key.clone(), ran_cmd.to_owned());
                            }
                            recorder.command_started_in(&key, &command, ran, cwd)?;
                        }
                    }
                }
            }
        }
        "tool_call_update" => {
            finish_acp_thinking(recorder, turn_state, agent)?;
            if let Some((key, command)) = acp_tool_identity(update, agent) {
                let (ran, cwd) = (acp_tool_command(update, agent), acp_tool_cwd(update));
                match update.get("status").and_then(Value::as_str) {
                    Some("pending") | Some("in_progress") => {
                        // Kimi streams the call's arguments as content-only
                        // updates before dispatch; one carrying the call's
                        // input is its start (or re-states it).
                        if agent != AcpAgent::Kimi || update.get("rawInput").is_some() {
                            if let Some(ran_cmd) = ran {
                                turn_state
                                    .tool_call_commands
                                    .insert(key.clone(), ran_cmd.to_owned());
                            }
                            let display_command = ran
                                .or_else(|| {
                                    turn_state.tool_call_commands.get(&key).map(String::as_str)
                                })
                                .unwrap_or(command.as_str());
                            recorder.command_started_in(&key, display_command, ran, cwd)?;
                        }
                    }
                    Some("completed" | "failed" | "error") => {
                        // What the call ran, or where, may be told only as
                        // it ends; when the terminal delta omits rawInput,
                        // keep the command remembered from its start in this turn.
                        let remembered = turn_state.tool_call_commands.remove(&key);
                        let effective_command =
                            ran.or(remembered.as_deref()).unwrap_or(command.as_str());
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            effective_command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramHost::acp_command_exit(agent, update),
                        )?;
                    }
                    Some("cancelled" | "canceled") => {
                        let remembered = turn_state.tool_call_commands.remove(&key);
                        let effective_command =
                            ran.or(remembered.as_deref()).unwrap_or(command.as_str());
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            effective_command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramCommandExit::Unknown,
                        )?;
                    }
                    // An update without a status may still say what the call
                    // runs, or where.
                    _ => {
                        if let Some(ran_cmd) = ran {
                            turn_state
                                .tool_call_commands
                                .insert(key.clone(), ran_cmd.to_owned());
                        }
                        recorder.command_described(&key, ran, cwd)?;
                    }
                }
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
    turn_state.tool_call_commands.clear();
    finish_acp_thinking(recorder, turn_state, agent)?;
    recorder.finish_streaming_text()
}

/// Finishes ACP thinking.
fn finish_acp_thinking(
    recorder: &mut SessionRecorder,
    turn_state: &mut AcpTurnState,
    agent: AcpAgent,
) -> Result<()> {
    if turn_state.thinking_buffer.trim().is_empty() {
        turn_state.thinking_buffer.clear();
        return Ok(());
    }

    let lines = turn_state
        .thinking_buffer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    turn_state.thinking_buffer.clear();
    if lines.is_empty() {
        return Ok(());
    }
    recorder.push_thinking(&format!("{} is thinking", agent.label()), lines)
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
