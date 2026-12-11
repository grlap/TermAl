// Serving the protocol: the `delegation-mcp` launch arguments, the stdio
// loop, JSON-RPC dispatch of a message and of a tool call to its handler
// after the per-caller checks, the initialize result and the result and
// error envelopes. Does not own the handlers or the caller
// classification and tool predicates those checks use (caller.rs).
// New file, split from delegation_mcp.rs.

use crate::Mode;
use crate::acceptance::{
    TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME, TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
};
use crate::coordination::cli::coordination_cli_help;
use crate::delegation_mcp::agent_config::{
    TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG, TERMAL_DELEGATION_MCP_SERVER_NAME,
};
use crate::delegation_mcp::arguments::required_string;
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::caller::{tool_requires_delegation_child, tool_requires_root_session};
use crate::delegation_mcp::durability_pending::{
    TermalDurabilityPendingError, mcp_json_rpc_durability_pending_error,
};
use crate::delegation_mcp::http::TermalDelegationApiError;
use crate::delegation_mcp::unknown_outcome::{
    mailbox_unknown_outcome_envelope, mcp_json_rpc_unknown_outcome_error,
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io;
use std::io::{BufRead, Write};

pub(super) const TERMAL_DELEGATION_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub(crate) fn parse_delegation_mcp_mode_args(args: impl Iterator<Item = String>) -> Result<Mode> {
    let mut parent_session_id: Option<String> = None;
    let mut base_url: Option<String> = None;
    let mut compact_tools = false;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--parent-session-id" | "--base-url" => {
                let value = args
                    .next()
                    .with_context(|| format!("delegation-mcp requires a value after {arg}"))?;
                // Flags can request help even after a missing value. Bare
                // 'help' is still a valid consumed session id or URL value.
                if matches!(value.as_str(), "--help" | "-h") {
                    return Ok(Mode::CoordinationCli(coordination_cli_help()));
                }
                if arg == "--parent-session-id" {
                    parent_session_id = Some(value);
                } else {
                    base_url = Some(value);
                }
            }
            TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG => {
                compact_tools = true;
            }
            "--help" | "-h" | "help" => {
                return Ok(Mode::CoordinationCli(coordination_cli_help()));
            }
            other => bail!("unknown delegation-mcp argument `{other}`"),
        }
    }
    let parent_session_id = parent_session_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .context("delegation-mcp requires --parent-session-id <id>")?;
    Ok(Mode::DelegationMcp {
        parent_session_id,
        base_url,
        compact_tools,
    })
}

impl TermalDelegationMcpBridge {
    pub(crate) fn handle_message(&self, message: Value) -> Result<Option<Value>> {
        if let Some(batch) = message.as_array() {
            let mut responses = Vec::new();
            for item in batch {
                if let Some(response) = self.handle_single_message(item.clone())? {
                    responses.push(response);
                }
            }
            return Ok((!responses.is_empty()).then_some(Value::Array(responses)));
        }
        self.handle_single_message(message)
    }

    pub(super) fn handle_single_message(&self, message: Value) -> Result<Option<Value>> {
        let id = message.get("id").cloned();
        let Some(id_for_response) = id.clone() else {
            if message.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
                return Ok(None);
            }
            return Ok(None);
        };
        let method = match message.get("method").and_then(Value::as_str) {
            Some(method) => method,
            None => {
                return Ok(Some(mcp_json_rpc_error(
                    id_for_response,
                    -32600,
                    "Invalid request",
                )));
            }
        };
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = match method {
            "initialize" => Ok(mcp_initialize_result()),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(self.tools_list_for_caller()),
            "tools/call" => self.handle_tool_call(params),
            "notifications/initialized" => return Ok(None),
            _ => {
                return Ok(Some(mcp_json_rpc_error(
                    id_for_response,
                    -32601,
                    &format!("method `{method}` is not supported"),
                )));
            }
        };
        Ok(Some(match result {
            Ok(result) => mcp_json_rpc_result(id_for_response, result),
            Err(err) if err.downcast_ref::<TermalDurabilityPendingError>().is_some() => {
                mcp_json_rpc_durability_pending_error(
                    id_for_response,
                    err.downcast_ref::<TermalDurabilityPendingError>().unwrap(),
                )
            }
            Err(err) => {
                if let Some(failure) = err
                    .downcast_ref::<TermalDelegationApiError>()
                    .and_then(|error| error.output_limit)
                {
                    let envelope = failure.envelope();
                    let mut result = mcp_tool_text_result(&envelope, true);
                    result["structuredContent"] = envelope;
                    mcp_json_rpc_result(id_for_response, result)
                } else if let Some(envelope) = mailbox_unknown_outcome_envelope(&err) {
                    mcp_json_rpc_unknown_outcome_error(id_for_response, envelope)
                } else {
                    mcp_json_rpc_tool_error(id_for_response, err.to_string())
                }
            }
        }))
    }

    pub(crate) fn handle_tool_call(&self, params: Value) -> Result<Value> {
        let name = required_string(params.get("name"), "tool name")?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        // Peer/coordination tools (messaging, enumerating arbitrary sessions,
        // the project coordination board) are root-session only. A delegation
        // child (e.g. a read-only reviewer chewing on untrusted code) must not
        // reach them, so reject here as well as hiding them from tools/list.
        // Board scoping and every write authorization are also enforced by
        // the backend.
        if tool_requires_root_session(&name) || tool_requires_delegation_child(&name) {
            let caller_is_child = self.caller_is_delegation_child();
            if tool_requires_root_session(&name) && caller_is_child {
                bail!(
                    "`{name}` is not available to delegation-child sessions; peer and \
                     coordination tools are restricted to root sessions"
                );
            }
            if tool_requires_delegation_child(&name)
                && (!caller_is_child || !self.caller_requires_structured_review_result())
            {
                bail!(
                    "`{name}` is available only to a reviewer child that requires a structured result"
                );
            }
        }
        if matches!(
            name.as_str(),
            TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME
                | TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME
        ) && !self.caller_allows_acceptance_evaluation()
        {
            bail!("`{name}` is available only to an acceptance evaluator child");
        }
        let result = match name.as_str() {
            "termal_spawn_session" => self.tool_spawn_session(arguments),
            "termal_list_delegations" => self.tool_list_delegations(arguments),
            "termal_get_session_status" => self.tool_get_session_status(arguments),
            "termal_get_session_result" => self.tool_get_session_result(arguments),
            "termal_cancel_session" => self.tool_cancel_session(arguments),
            "termal_resume_session" => self.tool_resume_session(arguments),
            "termal_followup_session" => self.tool_followup_session(arguments),
            "termal_submit_review_result" => self.tool_submit_review_result(arguments),
            "termal_evaluate_acceptance" => self.tool_evaluate_acceptance(arguments),
            "termal_replay_acceptance_evaluation" => {
                self.tool_replay_acceptance_evaluation(arguments)
            }
            "termal_submit_acceptance_evaluation" => {
                self.tool_submit_acceptance_evaluation(arguments)
            }
            "termal_read_acceptance_evidence" => self.tool_read_acceptance_evidence(arguments),
            "termal_send_to_session" => self.tool_send_to_session(arguments),
            "termal_list_sessions" => self.tool_list_sessions(arguments),
            "termal_federation_status" => self.tool_federation_status(arguments),
            "termal_list_mailboxes" => self.tool_list_mailboxes(arguments),
            "termal_read_mailbox" => self.tool_read_mailbox(arguments),
            "termal_read_mailbox_message" => self.tool_read_mailbox_message(arguments),
            "termal_acknowledge_mailbox" => self.tool_acknowledge_mailbox(arguments),
            "termal_board_list" => self.tool_board_list(arguments),
            "termal_board_get" => self.tool_board_get(arguments),
            "termal_board_set" => self.tool_board_set(arguments),
            "termal_wait_delegations" => self.tool_wait_delegations(arguments),
            "termal_resume_after_delegations" => self.tool_resume_after_delegations(arguments),
            "termal_resume_after_test_runs" => self.tool_resume_after_test_runs(arguments),
            "termal_name_source_root" => self.tool_name_source_root(arguments),
            "termal_release_named_root" => self.tool_release_named_root(arguments),
            other => Err(anyhow!("unknown TermAl delegation MCP tool `{other}`")),
        }?;
        Ok(mcp_tool_text_result(&result, false))
    }
}

pub(crate) fn run_delegation_mcp_bridge_with_options(
    serving_session_id: String,
    base_url: String,
    compact_tools: bool,
) -> Result<()> {
    let bridge = TermalDelegationMcpBridge::new(serving_session_id, base_url)?
        .with_compact_tools(compact_tools);
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line.context("failed to read MCP stdin")?;
        let line = line.trim_start_matches('\u{feff}');
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = serde_json::from_str(&line)
            .with_context(|| format!("failed to parse MCP JSON-RPC message: {line}"))?;
        if let Some(response) = bridge.handle_message(message)? {
            serde_json::to_writer(&mut stdout, &response)
                .context("failed to write MCP response JSON")?;
            stdout
                .write_all(b"\n")
                .context("failed to write MCP response newline")?;
            stdout.flush().context("failed to flush MCP response")?;
        }
    }
    Ok(())
}

pub(super) fn mcp_initialize_result() -> Value {
    json!({
        "protocolVersion": TERMAL_DELEGATION_MCP_PROTOCOL_VERSION,
        "capabilities": {
            "tools": {},
        },
        "serverInfo": {
            "name": TERMAL_DELEGATION_MCP_SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

pub(crate) fn mcp_json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn mcp_json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

fn mcp_json_rpc_tool_error(id: Value, message: String) -> Value {
    mcp_json_rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    )
}

pub(crate) fn mcp_tool_text_result(value: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}
