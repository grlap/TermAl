// The compact form of the tool list: shortened tool and schema
// descriptions, with every tool name and schema constraint kept.
// New file, split from delegation_mcp.rs.

use crate::acceptance::{
    TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME, TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
};
use crate::delegation_mcp::tool_list::TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME;
use serde_json::Value;

pub(super) const COMPACT_MCP_TOOL_DESCRIPTION_MAX_BYTES: usize = 260;
pub(super) const COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES: usize = 96;

fn compact_tool_summary(name: &str) -> Option<&'static str> {
    match name {
        "termal_send_to_session" => Some(
            "Append a routine message to a peer root session mailbox and best-effort wake it. Pass sessionId (exact id or host:<UUID>::<native id>) and stable idempotencyKey (retry identical intent/key). Fire-and-forget; read status via termal_read_mailbox_message.",
        ),
        TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME => Some(
            "Request Engram acceptance evaluation for workRef. Optional reuseDelegationId, agent (Claude/Codex), and model (requires agent). Wait via termal_resume_after_delegations if a delegationId is returned; otherwise follow the returned brief.",
        ),
        "termal_read_mailbox" => Some(
            "Read a FIFO mailbox page without acknowledging; omit afterSequence to start at the durable cursor. Process bodies in order (own sends have bodyOmitted:true), then acknowledge the unchanged receipt via termal_acknowledge_mailbox.",
        ),
        "termal_acknowledge_mailbox" => Some(
            "Acknowledge a processed page with mailboxId and unchanged receipt (no numeric fields); a fresh receipt ACK covers contiguous own sends without skipping unread mail. Optional noContinuation:true (standalone local receipt ACK) declares that boundary handled.",
        ),
        "termal_list_sessions" => Some(
            "List root-level sessions for termal_send_to_session (excludes delegation children). Use returned host:<host UUID>::<native session-id> for ordinary remote native mail, or bare local ids; role reports descriptive session role.",
        ),
        "termal_read_mailbox_message" => Some(
            "Fetch one durable mailbox message by exact receipt messageId with its current home-observed delivery/wake status and recipient acknowledgement state. Does not issue a receipt, move cursors, or wake peers.",
        ),
        "termal_get_session_result" => Some(
            "Get a parent-scoped delegation result (originalOutputUnavailable:true means summary fallback only), or a retained reviewer result via submissionAttempt and resultId. Pass outputOffset/outputLimit (256-8192 bytes) for untruncated output.",
        ),
        "termal_spawn_session" => Some(
            "Create a TermAl child delegation under this parent session. Mode defaults to reviewer (Claude/Codex/Kimi only); use explorer for Cursor/Gemini, or explorer/worker with isolatedWorktree for OpenCode.",
        ),
        "termal_name_source_root" => Some(
            "Name the git worktree source root for an Engram work item you hold a live claim on (effective from next turn; omit path to clear). Name before first edit; evaluate while the worktree exists.",
        ),
        "termal_release_named_root" => Some(
            "Release one of your own retained named source roots no longer bound by a live claim, specifying work, generation, and audit reason.",
        ),
        "termal_board_set" => Some(
            "Create, update, or delete one coordination board key using CAS expectedRevision (0=create) and author-scoped idempotencyKey. Pass JSON value (<=4KiB) or delete:true. Never wakes peers.",
        ),
        "termal_board_list" => Some(
            "List this project's coordination board entries (versioned JSON facts; writes never wake peers). Pass knownGeneration for unchanged short-circuit or snapshotGeneration with afterKey to paginate.",
        ),
        "termal_wait_delegations" => Some(
            "Synchronously poll parent-scoped delegations until any/all are terminal or held, or timeout. Prefer termal_resume_after_delegations for long waits.",
        ),
        "termal_resume_after_test_runs" => Some(
            "Schedule a durable backend resume wait for 1-16 test-launcher runIds (bare local or host:<UUID>::<runId> remote). End turn after registering; TermAl resumes once settled.",
        ),
        TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME => Some(
            "Record this evaluator's acceptance verdicts in Engram (one per criterion by number). Pass must cite evidence from the brief; echo attemptKey when supplied.",
        ),
        TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME => Some(
            "Submit this reviewer delegation's structured review result with schemaVersion 1, status, summary, findings, commandsRun, filesInspected, notes, and suggestedTrackerUpdates.",
        ),
        _ => None,
    }
}

fn compact_description_text(text: &str, max_bytes: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.len() <= max_bytes {
        return normalized;
    }
    if max_bytes <= 3 {
        let mut end = max_bytes.min(normalized.len());
        while end > 0 && !normalized.is_char_boundary(end) {
            end -= 1;
        }
        return normalized[..end].to_owned();
    }
    let mut sentence_cut = None;
    for (idx, ch) in normalized.char_indices() {
        let end = idx + ch.len_utf8();
        if end > max_bytes {
            break;
        }
        if matches!(ch, '.' | '!' | '?')
            && normalized[end..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        {
            sentence_cut = Some(end);
        }
    }
    if let Some(end) = sentence_cut {
        if end * 2 >= max_bytes {
            return normalized[..end].to_owned();
        }
    }
    let limit = max_bytes - 3;
    let mut end = limit.min(normalized.len());
    while end > 0 && !normalized.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &normalized[..end];
    let cut = prefix
        .rfind(char::is_whitespace)
        .filter(|pos| *pos * 2 >= limit)
        .unwrap_or(end);
    format!("{}...", normalized[..cut].trim_end())
}

fn compact_schema_descriptions(schema: &mut Value, max_bytes: usize) {
    match schema {
        Value::Object(map) => {
            if let Some(Value::String(description)) = map.get_mut("description") {
                *description = compact_description_text(description, max_bytes);
            }
            for (key, value) in map.iter_mut() {
                if key == "properties" {
                    if let Value::Object(properties) = value {
                        for prop_schema in properties.values_mut() {
                            compact_schema_descriptions(prop_schema, max_bytes);
                        }
                    }
                } else if !matches!(
                    key.as_str(),
                    "description" | "default" | "const" | "enum" | "examples"
                ) {
                    compact_schema_descriptions(value, max_bytes);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                compact_schema_descriptions(item, max_bytes);
            }
        }
        _ => {}
    }
}

pub(crate) fn compact_mcp_tools_list(result: &mut Value) {
    let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).map(str::to_owned);
        if let Some(Value::String(description)) = tool.get_mut("description") {
            let source = name
                .as_deref()
                .and_then(compact_tool_summary)
                .unwrap_or(description.as_str());
            *description = compact_description_text(source, COMPACT_MCP_TOOL_DESCRIPTION_MAX_BYTES);
        }
        if let Some(schema) = tool.get_mut("inputSchema") {
            compact_schema_descriptions(schema, COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES);
        }
    }
}
