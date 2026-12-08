// The waiting tools: the durable resume waits on delegations and on
// test runs, the polling delegation wait with its interval and
// timeout bounds, and reading a delegation's status from a response.
// New file, split from delegation_mcp.rs.

use crate::delegation_mcp::arguments::{
    insert_optional_string, optional_string, optional_u64, required_path_identifier,
    required_path_identifier_array, required_string,
};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::timeouts::termal_delegation_wait_poll_sleep;
use crate::test_run_remote_waits::remote_test_run_reference;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::time::Duration;

const TERMAL_DELEGATION_MCP_DEFAULT_WAIT_INTERVAL_MS: u64 = 1000;
pub(crate) const TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS: u64 = 300_000;
const TERMAL_DELEGATION_MCP_MAX_WAIT_TIMEOUT_MS: u64 = 1_800_000;

impl TermalDelegationMcpBridge {
    pub(super) fn tool_resume_after_delegations(&self, arguments: Value) -> Result<Value> {
        let delegation_ids =
            required_path_identifier_array(arguments.get("delegationIds"), "delegationIds")?;
        let mut body = serde_json::Map::new();
        body.insert(
            "delegationIds".to_owned(),
            Value::Array(delegation_ids.into_iter().map(Value::String).collect()),
        );
        if let Some(mode) = optional_string(arguments.get("mode")) {
            body.insert("mode".to_owned(), Value::String(mode));
        }
        insert_optional_string(&mut body, "title", arguments.get("title"));
        self.post_json(
            &format!("/api/sessions/{}/delegation-waits", self.serving_session_id),
            &Value::Object(body),
        )
    }

    /// A sibling of `termal_resume_after_delegations`, not an extension of it
    /// (docs/features/test-runs.md, run waits): a wait never mixes
    /// delegations and runs.
    pub(super) fn tool_resume_after_test_runs(&self, arguments: Value) -> Result<Value> {
        let array = arguments
            .get("runIds")
            .and_then(Value::as_array)
            .context("runIds must be an array")?;
        let run_ids = array
            .iter()
            .map(|value| {
                let reference = required_string(Some(value), "runIds")?;
                if remote_test_run_reference(&reference)
                    .map_err(|error| anyhow!(error.message))?
                    .is_some()
                {
                    Ok(reference)
                } else {
                    required_path_identifier(Some(value), "runIds")
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let mut body = serde_json::Map::new();
        body.insert(
            "runIds".to_owned(),
            Value::Array(run_ids.into_iter().map(Value::String).collect()),
        );
        if let Some(mode) = optional_string(arguments.get("mode")) {
            body.insert("mode".to_owned(), Value::String(mode));
        }
        insert_optional_string(&mut body, "title", arguments.get("title"));
        self.post_json(
            &format!("/api/sessions/{}/test-run-waits", self.serving_session_id),
            &Value::Object(body),
        )
    }

    pub(super) fn tool_wait_delegations(&self, arguments: Value) -> Result<Value> {
        let delegation_ids =
            required_path_identifier_array(arguments.get("delegationIds"), "delegationIds")?;
        let mode = optional_string(arguments.get("mode")).unwrap_or_else(|| "all".to_owned());
        let mode = match mode.as_str() {
            "all" | "any" => mode,
            other => bail!("mode must be `all` or `any`, got `{other}`"),
        };
        let poll_interval_ms = optional_u64(arguments.get("pollIntervalMs"))
            .unwrap_or(TERMAL_DELEGATION_MCP_DEFAULT_WAIT_INTERVAL_MS)
            .clamp(100, 30_000);
        let timeout_ms = optional_u64(arguments.get("timeoutMs"))
            .unwrap_or(TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS)
            .min(TERMAL_DELEGATION_MCP_MAX_WAIT_TIMEOUT_MS);
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let mut statuses = Vec::new();
            for id in &delegation_ids {
                statuses.push(self.get_json(&format!(
                    "/api/sessions/{}/delegations/{}",
                    self.serving_session_id, id
                ))?);
            }
            let terminal_count = statuses
                .iter()
                .filter(|status| {
                    delegation_status_from_response(status)
                        .is_some_and(is_terminal_delegation_status)
                })
                .count();
            // A held child needs the caller now; it ends the wait without
            // counting as terminal, and it has no result to fetch.
            let held_ids = delegation_ids
                .iter()
                .zip(&statuses)
                .filter(|(_, status)| delegation_status_from_response(status) == Some("held"))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let attention_count = terminal_count + held_ids.len();
            let satisfied = if mode == "any" {
                attention_count > 0
            } else {
                attention_count == delegation_ids.len()
            };
            if satisfied {
                let mut results = Vec::new();
                for id in &delegation_ids {
                    if held_ids.contains(id) {
                        continue;
                    }
                    match self.get_json(&format!(
                        "/api/sessions/{}/delegations/{}/result",
                        self.serving_session_id, id
                    )) {
                        Ok(result) => results.push(json!({
                            "delegationId": id,
                            "result": result,
                        })),
                        Err(err) => results.push(json!({
                            "delegationId": id,
                            "error": err.to_string(),
                        })),
                    }
                }
                return Ok(json!({
                    "mode": mode,
                    "timedOut": false,
                    "waitOutcome": if held_ids.is_empty() { "completed" } else { "attentionRequired" },
                    "held": held_ids,
                    "statuses": statuses,
                    "results": results,
                }));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(json!({
                    "mode": mode,
                    "timedOut": true,
                    "statuses": statuses,
                    "results": [],
                }));
            }
            // Never past the deadline: the next round answers timedOut then.
            std::thread::sleep(termal_delegation_wait_poll_sleep(
                Duration::from_millis(poll_interval_ms),
                deadline,
                std::time::Instant::now(),
            ));
        }
    }
}

fn delegation_status_from_response(value: &Value) -> Option<&str> {
    value.pointer("/delegation/status").and_then(Value::as_str)
}

pub(super) fn is_terminal_delegation_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "canceled")
}
