// Who the bridge serves: whether a session is a root or a delegation
// child, whether the serving session is a reviewer or an evaluator
// child, which tools need a root or a child, and the tool list that
// caller sees. Does not own refusing a tool call (serve.rs).
// New file, split from delegation_mcp.rs.

use crate::acceptance::{
    TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME, TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::compact_tools::compact_mcp_tools_list;
use crate::delegation_mcp::tool_list::{
    TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME, mcp_tools_list_result,
};
use serde_json::Value;
use std::collections::HashSet;

/// Root-versus-child classification of the session a bridge serves. The
/// reviewer-only capability derived alongside it stays in the bridge cache;
/// callers outside the MCP gate only need the root/child answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CallerClassification {
    pub(crate) is_delegation_child: bool,
}

/// Why a caller could not be classified. Neither variant is cached.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CallerClassificationFailure {
    /// `/api/state` could not be fetched or decoded (detail is the transport
    /// or response error text).
    BackendUnavailable(String),
    /// The state snapshot has no session with the serving id yet.
    SessionNotVisible,
}

pub(crate) fn delegation_child_session_ids(state: &Value) -> HashSet<&str> {
    state
        .get("delegations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|delegation| delegation.get("childSessionId").and_then(Value::as_str))
        .filter(|session_id| !session_id.trim().is_empty())
        .collect()
}

pub(crate) fn delegation_child_requires_structured_review_result(
    state: &Value,
    child_session_id: &str,
) -> bool {
    state
        .get("delegations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|delegation| {
            delegation.get("childSessionId").and_then(Value::as_str) == Some(child_session_id)
                && delegation.get("mode").and_then(Value::as_str) == Some("reviewer")
                && delegation
                    .get("reviewResultRequired")
                    .and_then(Value::as_bool)
                    == Some(true)
        })
}

pub(crate) fn is_root_peer_session(session: &Value, delegation_child_ids: &HashSet<&str>) -> bool {
    session
        .get("parentDelegationId")
        .map_or(true, Value::is_null)
        && session
            .get("id")
            .and_then(Value::as_str)
            .map_or(true, |session_id| {
                !delegation_child_ids.contains(session_id)
            })
}

impl TermalDelegationMcpBridge {
    /// Whether the session this bridge serves is a delegation CHILD (a spawned reviewer /
    /// explorer / worker) rather than a root session. Peer tools are root-only, so a child
    /// must not enumerate or message arbitrary sessions. Root classification is
    /// conjunctive: both the session's parent marker and the durable delegation-child index
    /// must be clear. A repair can therefore restore a missing marker only after the index
    /// already classified that session as a child; a root grant cannot precede that repair.
    /// Fail SAFE: if the backend can't be reached or the caller can't be found, treat it as
    /// a child (deny peer tools).
    pub(crate) fn caller_is_delegation_child(&self) -> bool {
        self.caller_classification()
            .map_or(true, |classification| classification.is_delegation_child)
    }

    /// Resolves the serving session's classification from `/api/state`, caching
    /// a successful answer for the bridge lifetime. Failures are returned, not
    /// cached, so a transient backend outage or a state snapshot that does not
    /// yet show the caller can be retried on a later call. The MCP gate maps
    /// every failure to "child" (fail closed); the coordination CLI reports the
    /// exact reason instead.
    pub(crate) fn caller_classification(
        &self,
    ) -> std::result::Result<CallerClassification, CallerClassificationFailure> {
        if let Some(is_child) = self.caller_is_delegation_child.get() {
            return Ok(CallerClassification {
                is_delegation_child: *is_child,
            });
        }
        let state = match self.get_json("/api/state") {
            Ok(state) => state,
            Err(err) => {
                return Err(CallerClassificationFailure::BackendUnavailable(format!(
                    "{err:#}"
                )));
            }
        };
        let delegation_child_ids = delegation_child_session_ids(&state);
        // A snapshot without a sessions array is an unusable response from
        // the backend, not evidence about the caller.
        let Some(sessions) = state.get("sessions").and_then(Value::as_array) else {
            return Err(CallerClassificationFailure::BackendUnavailable(
                "the state snapshot has no `sessions` array".to_owned(),
            ));
        };
        // State delivery can briefly lag the caller's runtime startup, so an
        // absent caller is reported for this call only, never cached as a
        // lifetime denial.
        let Some(session) = sessions.iter().find(|session| {
            session.get("id").and_then(Value::as_str) == Some(self.serving_session_id.as_str())
        }) else {
            return Err(CallerClassificationFailure::SessionNotVisible);
        };
        let is_child = !is_root_peer_session(session, &delegation_child_ids);
        let requires_structured_review_result = is_child
            && delegation_child_requires_structured_review_result(&state, &self.serving_session_id);
        let allows_acceptance_evaluation = is_child
            && state
                .get("delegations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|d| {
                    d.get("childSessionId").and_then(Value::as_str)
                        == Some(self.serving_session_id.as_str())
                        && d.get("mode").and_then(Value::as_str) == Some("evaluator")
                        && d.get("acceptanceEvaluationAllowed")
                            .and_then(Value::as_bool)
                            == Some(true)
                });
        let _ = self
            .caller_allows_acceptance_evaluation
            .set(allows_acceptance_evaluation);
        let _ = self.caller_is_delegation_child.set(is_child);
        let _ = self
            .caller_requires_structured_review_result
            .set(requires_structured_review_result);
        Ok(CallerClassification {
            is_delegation_child: is_child,
        })
    }

    pub(super) fn caller_requires_structured_review_result(&self) -> bool {
        let _ = self.caller_is_delegation_child();
        self.caller_requires_structured_review_result
            .get()
            .copied()
            .unwrap_or(false)
    }

    pub(super) fn caller_allows_acceptance_evaluation(&self) -> bool {
        let _ = self.caller_is_delegation_child();
        self.caller_allows_acceptance_evaluation
            .get()
            .copied()
            .unwrap_or(false)
    }

    /// The advertised tool list for this bridge's caller. Root sessions do not
    /// see child-only submission tools; delegation children do not see peer or
    /// board tools.
    pub(super) fn tools_list_for_caller(&self) -> Value {
        let mut result = mcp_tools_list_result();
        let caller_is_child = self.caller_is_delegation_child();
        if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    return true;
                };
                if matches!(
                    name,
                    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME
                        | TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME
                ) {
                    return caller_is_child && self.caller_allows_acceptance_evaluation();
                }
                if caller_is_child {
                    !tool_requires_root_session(name)
                        && (!tool_requires_delegation_child(name)
                            || self.caller_requires_structured_review_result())
                } else {
                    !tool_requires_delegation_child(name)
                }
            });
        }
        if self.compact_tools {
            compact_mcp_tools_list(&mut result);
        }
        result
    }
}

/// Peer and board tools operate on arbitrary root-session coordination state,
/// so they are restricted to root callers and hidden from / rejected for
/// delegation children. So is the run wait: the backend accepts it from root
/// sessions only (test_run_waits.rs).
pub(super) fn tool_requires_root_session(name: &str) -> bool {
    matches!(
        name,
        "termal_send_to_session"
            | "termal_list_sessions"
            | "termal_federation_status"
            | "termal_list_mailboxes"
            | "termal_read_mailbox"
            | "termal_read_mailbox_message"
            | "termal_acknowledge_mailbox"
            | "termal_board_list"
            | "termal_board_get"
            | "termal_board_set"
            | "termal_resume_after_test_runs"
            | "termal_name_source_root"
            | "termal_release_named_root"
            | "termal_replay_acceptance_evaluation"
    )
}

pub(super) fn tool_requires_delegation_child(name: &str) -> bool {
    name == TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME
}
