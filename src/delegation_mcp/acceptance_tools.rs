// The acceptance tools: requesting an evaluation, an evaluator child's
// evidence read and its submission. Does not own the tool definitions,
// the replay tool or the evaluation itself (src/acceptance/). New file,
// split from delegation_mcp.rs.

use crate::acceptance::compact_acceptance_evaluation_request_result;
use crate::delegation_mcp::arguments::{insert_optional_string, required_string};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::timeouts::{
    DelegationLongCall, termal_delegation_outcome_is_unknown, termal_delegation_unknown_outcome,
};
use anyhow::Result;
use serde_json::Value;

impl TermalDelegationMcpBridge {
    pub(crate) fn tool_evaluate_acceptance(&self, arguments: Value) -> Result<Value> {
        let mut body = serde_json::Map::new();
        body.insert(
            "workRef".to_owned(),
            Value::String(required_string(arguments.get("workRef"), "workRef")?),
        );
        insert_optional_string(&mut body, "agent", arguments.get("agent"));
        insert_optional_string(&mut body, "model", arguments.get("model"));
        if let Some(dispositions) = arguments.get("retiredCheckDispositions") {
            body.insert("retiredCheckDispositions".to_owned(), dispositions.clone());
        }
        if let Some(disposition) = arguments.get("rejectedCheckDisposition") {
            body.insert("rejectedCheckDisposition".to_owned(), disposition.clone());
        }
        if let Some(evidence) = arguments.get("criterionEvidence") {
            body.insert("criterionEvidence".to_owned(), evidence.clone());
        }
        insert_optional_string(
            &mut body,
            "reuseDelegationId",
            arguments.get("reuseDelegationId"),
        );
        let path = format!(
            "/api/sessions/{}/acceptance-evaluations",
            self.serving_session_id
        );
        // Single attempt: the host refuses a second active evaluator, but a
        // replay after the first one finished would still spawn another.
        self.post_long_call(
            DelegationLongCall::EvaluationRequest,
            &path,
            &Value::Object(body),
        )
        .map(|response| compact_acceptance_evaluation_request_result(&response))
        .map_err(|err| {
            if termal_delegation_outcome_is_unknown(&err) {
                let message = format!(
                    "the acceptance evaluation request outcome is unknown: an evaluator may \
                     already be running. Call termal_list_delegations before asking again: {err}"
                );
                return termal_delegation_unknown_outcome(&err, message);
            }
            err
        })
    }

    pub(super) fn tool_read_acceptance_evidence(&self, arguments: Value) -> Result<Value> {
        let path = format!(
            "/api/sessions/{}/acceptance-evidence",
            self.serving_session_id
        );
        // The host's logical read key coalesces retries; this bridge never
        // substitutes another key or restarts the evidence scan.
        self.post_long_call(DelegationLongCall::EvidenceRead, &path, &arguments)
    }

    pub(crate) fn tool_submit_acceptance_evaluation(&self, arguments: Value) -> Result<Value> {
        let path = format!(
            "/api/sessions/{}/acceptance-evaluation",
            self.serving_session_id
        );
        // Single attempt: the tracker's attempt key, not this bridge, makes
        // the evaluator's own resend safe.
        self.post_long_call(DelegationLongCall::EvaluationSubmit, &path, &arguments)
            .map_err(|err| {
                if termal_delegation_outcome_is_unknown(&err) {
                    let message = format!(
                        "the submission's outcome is unknown: the tracker may hold it. Submit exactly \
                         the same verdicts again; the tracker replays them: {err}"
                    );
                    return termal_delegation_unknown_outcome(&err, message);
                }
                err
            })
    }
}
