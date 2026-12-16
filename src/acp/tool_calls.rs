// What an ACP tool-call update says — its identity, the command it runs
// and where, its output and its status — and finishing the call's
// command card from a terminal update. New file, split from acp.rs.

use crate::engram::check::EngramCommandExit;
use crate::runtime::GeminiToolInput;
use crate::session::AcpAgent;
use crate::turn::recorders::{SessionRecorder, TurnRecorder};
use crate::wire::CommandStatus;
use anyhow::Result;
use serde_json::Value;

/// Refines any earlier ACP tool start and completes its command card without
/// synthesizing a retroactive start when a terminal frame arrives first.
pub(super) fn finish_acp_tool_call(
    recorder: &mut SessionRecorder,
    key: &str,
    command: &str,
    ran: Option<&str>,
    cwd: Option<&str>,
    update: &Value,
    agent: AcpAgent,
    exit: EngramCommandExit,
) -> Result<()> {
    recorder.command_described(key, acp_tool_command(update, agent), cwd)?;
    recorder.command_completed_with_reported_command(
        key,
        command,
        if agent == AcpAgent::Gemini {
            ran.unwrap_or("")
        } else {
            command
        },
        ran,
        &summarize_acp_tool_output(update, agent),
        acp_tool_status_for_agent(update, agent),
        exit,
    )
}

impl GeminiToolInput {
    /// Only the provider's input can identify a call. A later description may
    /// fill a missing field, but cannot replace a previously reported value.
    pub(super) fn observe(&mut self, update: &Value, ran: Option<&str>, cwd: Option<&str>) {
        self.conflicted |= ambiguous_gemini_input(update);
        // Once a command has started using the inferred session directory,
        // a new location cannot retroactively establish its original placement.
        self.conflicted |= self.command.is_some() && self.cwd.is_none() && cwd.is_some();
        for (field, value) in [(&mut self.command, ran), (&mut self.cwd, cwd)] {
            if let Some(value) = value {
                self.conflicted |= field.get_or_insert_with(|| value.to_owned()).as_str() != value;
            }
        }
    }
}

fn ambiguous_gemini_input(update: &Value) -> bool {
    let Some(input) = update.get("rawInput") else {
        return false;
    };
    let Some(fields) = input.as_object() else {
        return true;
    };
    // Only lowercase cwd is confirmed. Never interpret an unrecognized
    // spelling as permission to default to the session directory.
    fields
        .keys()
        .any(|key| key != "cwd" && key.eq_ignore_ascii_case("cwd"))
        || ["command", "CommandLine", "cwd"].iter().any(|key| {
            fields
                .get(*key)
                .is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty()))
        })
        || matches!((fields.get("command"), fields.get("CommandLine")), (Some(a), Some(b)) if a != b)
}

/// Handles ACP tool identity.
pub(crate) fn acp_tool_identity(update: &Value, agent: AcpAgent) -> Option<(String, String)> {
    let key = update.get("toolCallId").and_then(Value::as_str)?.to_owned();
    let command = acp_tool_command(update, agent)
        .map(str::to_owned)
        .or_else(|| {
            let title = update.get("title").and_then(Value::as_str)?;
            let kind = update.get("kind").and_then(Value::as_str);
            Some(match kind {
                Some(kind) => format!("{title} ({kind})"),
                None => title.to_owned(),
            })
        })
        .unwrap_or_else(|| "Tool call".to_owned());
    Some((key, command))
}

/// The command line an ACP tool call says it runs, when it says; its title
/// only names the call. Gemini's Windows/CLI `run_command` execute tool sends
/// `rawInput.CommandLine` instead of `rawInput.command`.
pub(crate) fn acp_tool_command(update: &Value, agent: AcpAgent) -> Option<&str> {
    if agent == AcpAgent::Gemini && ambiguous_gemini_input(update) {
        return None;
    }
    update
        .pointer("/rawInput/command")
        .and_then(Value::as_str)
        .or_else(|| {
            (agent == AcpAgent::Gemini
                && update
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| kind == "execute"))
            .then(|| {
                update
                    .pointer("/rawInput/CommandLine")
                    .and_then(Value::as_str)
            })
            .flatten()
        })
}

/// The directory an ACP tool call says its command runs in, when it says.
pub(super) fn acp_tool_cwd(update: &Value) -> Option<&str> {
    update.pointer("/rawInput/cwd").and_then(Value::as_str)
}

/// The output text a Kimi terminal tool update carries. Kimi 2.1.1 sends
/// `rawOutput` as the command's combined output in a bare string — with no
/// stdout, stderr or exitCode fields — and the same text again as the update's
/// first text content block; other ACP agents carry a `rawOutput` object.
pub(crate) fn acp_kimi_tool_output_text(update: &Value) -> Option<String> {
    if let Some(text) = update.get("rawOutput").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    update
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|entry| entry.pointer("/content/text").and_then(Value::as_str))
        .map(str::to_owned)
}

/// Summarizes ACP tool output.
pub(crate) fn summarize_acp_tool_output(update: &Value, agent: AcpAgent) -> String {
    if agent == AcpAgent::Kimi {
        if let Some(text) = acp_kimi_tool_output_text(update) {
            return text;
        }
    }
    let Some(raw_output) = update.get("rawOutput") else {
        return String::new();
    };

    let stdout = raw_output
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stderr = raw_output
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !stdout.is_empty() || !stderr.is_empty() {
        if stdout.is_empty() {
            return stderr.to_owned();
        }
        if stderr.is_empty() {
            return stdout.to_owned();
        }
        return format!("{stdout}\n{stderr}");
    }
    if agent == AcpAgent::Gemini
        && let Some(output) = raw_output.get("output").and_then(Value::as_str)
    {
        return output.to_owned();
    }

    serde_json::to_string_pretty(raw_output).unwrap_or_else(|_| raw_output.to_string())
}

/// Handles ACP tool status.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn acp_tool_status(update: &Value) -> CommandStatus {
    acp_tool_status_for_agent(update, AcpAgent::Cursor)
}

/// Handles ACP tool status with agent-specific rawOutput exit-code fields
/// (Gemini emits `rawOutput.exit_code` rather than `rawOutput.exitCode`).
pub(crate) fn acp_tool_status_for_agent(update: &Value, agent: AcpAgent) -> CommandStatus {
    match update.get("status").and_then(Value::as_str) {
        Some("completed") => {
            // ACP completion is successful even for tools with no shell exit
            // code. Keep the existing explicit nonzero-code failure signal;
            // other rawOutput fields are arbitrary tool data, not ACP status.
            let exit_code = update
                .pointer("/rawOutput/exitCode")
                .and_then(Value::as_i64)
                .or_else(|| {
                    (agent == AcpAgent::Gemini)
                        .then(|| {
                            update
                                .pointer("/rawOutput/exit_code")
                                .and_then(Value::as_i64)
                        })
                        .flatten()
                });
            if exit_code.is_some_and(|code| code != 0) {
                CommandStatus::Error
            } else {
                CommandStatus::Success
            }
        }
        Some("failed") | Some("error") | Some("cancelled") | Some("canceled") => {
            CommandStatus::Error
        }
        _ => CommandStatus::Running,
    }
}
