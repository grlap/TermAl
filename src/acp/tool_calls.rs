// What an ACP tool-call update says — its identity, the command it runs
// and where, its output and its status — and finishing the call's
// command card from a terminal update. New file, split from acp.rs.

use crate::engram_check_recognition::EngramCommandExit;
use crate::recorders::{SessionRecorder, TurnRecorder};
use crate::session_runtime::AcpAgent;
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
    recorder.command_described(key, ran, cwd)?;
    recorder.command_completed_with_reported_command(
        key,
        command,
        ran,
        &summarize_acp_tool_output(update, agent),
        acp_tool_status(update),
        exit,
    )
}

/// Handles ACP tool identity.
pub(super) fn acp_tool_identity(update: &Value) -> Option<(String, String)> {
    let key = update.get("toolCallId").and_then(Value::as_str)?.to_owned();
    let command = acp_tool_command(update)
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
/// only names the call.
pub(super) fn acp_tool_command(update: &Value) -> Option<&str> {
    update.pointer("/rawInput/command").and_then(Value::as_str)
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

    serde_json::to_string_pretty(raw_output).unwrap_or_else(|_| raw_output.to_string())
}

/// Handles ACP tool status.
pub(crate) fn acp_tool_status(update: &Value) -> CommandStatus {
    match update.get("status").and_then(Value::as_str) {
        Some("completed") => {
            // ACP completion is successful even for tools with no shell exit
            // code. Keep the existing explicit nonzero-code failure signal;
            // other rawOutput fields are arbitrary tool data, not ACP status.
            if update
                .pointer("/rawOutput/exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            {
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
