// The tools over a parent's delegations: list, status, result, cancel,
// resume, follow-up, and a reviewer child's result submission. Does not
// own spawning (spawn.rs) or waiting (wait_tools.rs).
// New file, split from delegation_mcp.rs.

use crate::delegation_mcp::arguments::{required_path_identifier, required_string, required_u64};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::timeouts::DelegationLongCall;
use crate::remote_ssh::encode_uri_component;
use anyhow::{Result, bail};
use serde_json::{Value, json};

impl TermalDelegationMcpBridge {
    pub(super) fn tool_list_delegations(&self, _arguments: Value) -> Result<Value> {
        self.get_json(&format!(
            "/api/sessions/{}/delegations",
            self.serving_session_id
        ))
    }

    pub(super) fn tool_get_session_status(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        self.get_json(&format!(
            "/api/sessions/{}/delegations/{}",
            self.serving_session_id, delegation_id
        ))
    }

    pub(super) fn tool_get_session_result(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        let attempt = arguments
            .get("submissionAttempt")
            .map(|value| required_u64(Some(value), "submissionAttempt"))
            .transpose()?;
        if attempt.is_some_and(|attempt| attempt == 0 || attempt > u32::MAX as u64) {
            bail!("submissionAttempt must be a positive 32-bit integer");
        }
        let result_id = arguments
            .get("resultId")
            .map(|value| required_path_identifier(Some(value), "resultId"))
            .transpose()?;
        if result_id.is_some() && attempt.is_none() {
            bail!("resultId requires submissionAttempt");
        }
        let selection = format!(
            "{}{}",
            attempt
                .map(|a| format!("&submissionAttempt={a}"))
                .unwrap_or_default(),
            result_id
                .map(|id| format!("&resultId={}", encode_uri_component(&id)))
                .unwrap_or_default()
        );
        let output_offset = arguments
            .get("outputOffset")
            .map(|value| required_u64(Some(value), "outputOffset"))
            .transpose()?;
        let output_limit = arguments
            .get("outputLimit")
            .map(|value| required_u64(Some(value), "outputLimit"))
            .transpose()?;
        if output_offset.is_some() || output_limit.is_some() {
            let offset = output_offset.unwrap_or(0);
            let limit = output_limit.unwrap_or(4 * 1024);
            return self.get_json(&format!(
                "/api/sessions/{}/delegations/{}/result/output?offsetBytes={offset}&limitBytes={limit}{selection}",
                self.serving_session_id, delegation_id
            ));
        }
        let query = if selection.is_empty() {
            String::new()
        } else {
            format!("?{}", selection.trim_start_matches('&'))
        };
        self.get_json(&format!(
            "/api/sessions/{}/delegations/{}/result{query}",
            self.serving_session_id, delegation_id
        ))
    }

    pub(super) fn tool_cancel_session(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        self.post_json(
            &format!(
                "/api/sessions/{}/delegations/{}/cancel",
                self.serving_session_id, delegation_id
            ),
            &json!({}),
        )
    }

    pub(super) fn tool_resume_session(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        // Single attempt: a resume starts a fresh admission of the retained
        // prompt; the backend refuses a hold that does not offer it.
        self.post_json(
            &format!(
                "/api/sessions/{}/delegations/{}/resume",
                self.serving_session_id, delegation_id
            ),
            &json!({}),
        )
    }

    pub(super) fn tool_followup_session(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        let message = required_string(arguments.get("message"), "message")?;
        let path = format!(
            "/api/sessions/{}/delegations/{}/followup",
            self.serving_session_id, delegation_id
        );
        self.decode_response_within(
            "POST",
            &path,
            self.allowance(DelegationLongCall::Followup),
            self.followup_request(&path, &json!({ "message": message }))
                .send(),
        )
    }

    pub(crate) fn followup_request(
        &self,
        path: &str,
        body: &Value,
    ) -> reqwest::blocking::RequestBuilder {
        // Single attempt: this operation re-arms a delegation and is NOT safe
        // to replay blindly. Allow all serial recovery waits before the normal
        // HTTP allowance for admission/persistence. Contended recovery fails
        // fast instead of waiting for another caller's resume lock.
        self.client
            .post(self.url(path))
            .timeout(self.allowance(DelegationLongCall::Followup))
            .json(body)
    }

    pub(super) fn tool_submit_review_result(&self, arguments: Value) -> Result<Value> {
        self.post_json_with_safe_replay(
            &format!(
                "/api/sessions/{}/delegation-review-result",
                self.serving_session_id
            ),
            &arguments,
        )
    }
}
