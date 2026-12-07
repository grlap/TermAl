// The TermAl-owned delegation operations that are outside workspace
// mutation policy, and recognising one from a Claude tool name or a Codex
// MCP elicitation. Does not authorize anything: the backend checks the
// parent/child link. New file, split from delegation_mcp.rs.

use crate::acceptance::{
    ReadAcceptanceEvidenceRequest, SubmitAcceptanceEvaluationRequest,
    TERMAL_READ_ACCEPTANCE_EVIDENCE_QUALIFIED_TOOL_NAME,
    TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_DESCRIPTION,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_QUALIFIED_TOOL_NAME,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION,
};
use crate::delegation_mcp::agent_config::TERMAL_DELEGATION_MCP_SERVER_NAME;
use crate::delegation_mcp::tool_list::{
    TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME, TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION,
};
use crate::delegation_review_results::DELEGATION_REVIEW_RESULT_SCHEMA_VERSION;
use crate::wire_messages::{McpElicitationRequestMode, McpElicitationRequestPayload};
use serde_json::Value;

/// TermAl-owned delegation operations that are outside workspace mutation
/// policy. They remain narrowly authorized by the backend against the current
/// parent/child link; classifying one here never grants arbitrary mailbox or
/// MCP access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DelegationControlPlaneCapability {
    SubmitReviewResult,
    SubmitAcceptanceEvaluation,
    ReadAcceptanceEvidence,
}

pub(crate) fn delegation_control_plane_capability_for_claude_tool_name(
    tool_name: &str,
) -> Option<DelegationControlPlaneCapability> {
    // A bare MCP tool name does not identify its server. Claude may have other
    // configured tools with the same leaf name, so granting control-plane
    // approval from that value alone would let an unrelated tool inherit the
    // mailbox exception. Codex uses the separate server-authenticated
    // elicitation classifier below. ACP reviewer mode is rejected at creation
    // because ACP v1 permission requests do not carry a portable,
    // authenticated MCP tool identity.
    match tool_name {
        TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME => {
            Some(DelegationControlPlaneCapability::SubmitReviewResult)
        }
        TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_QUALIFIED_TOOL_NAME => {
            Some(DelegationControlPlaneCapability::SubmitAcceptanceEvaluation)
        }
        TERMAL_READ_ACCEPTANCE_EVIDENCE_QUALIFIED_TOOL_NAME => {
            Some(DelegationControlPlaneCapability::ReadAcceptanceEvidence)
        }
        _ => None,
    }
}

pub(crate) fn delegation_control_plane_capability_for_codex_elicitation(
    request: &McpElicitationRequestPayload,
) -> Option<DelegationControlPlaneCapability> {
    if request.server_name != TERMAL_DELEGATION_MCP_SERVER_NAME {
        return None;
    }
    let McpElicitationRequestMode::Form {
        meta: Some(meta), ..
    } = &request.mode
    else {
        return None;
    };
    let metadata = meta.as_object()?;
    if metadata.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        && metadata.get("tool_description").and_then(Value::as_str)
            == Some(TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION)
        && metadata.get("tool_params").is_some_and(|value| {
            serde_json::from_value::<SubmitAcceptanceEvaluationRequest>(value.clone())
                .is_ok_and(|request| request.validate_shape().is_ok())
        })
    {
        return Some(DelegationControlPlaneCapability::SubmitAcceptanceEvaluation);
    }
    if metadata.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        && metadata.get("tool_description").and_then(Value::as_str)
            == Some(TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_DESCRIPTION)
        && metadata.get("tool_params").is_some_and(|value| {
            serde_json::from_value::<ReadAcceptanceEvidenceRequest>(value.clone())
                .is_ok_and(|request| request.validate().is_ok())
        })
    {
        return Some(DelegationControlPlaneCapability::ReadAcceptanceEvidence);
    }
    (metadata.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        && metadata.get("tool_description").and_then(Value::as_str)
            == Some(TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION)
        && metadata
            .get("tool_params")
            .and_then(|value| value.get("schemaVersion"))
            .and_then(Value::as_u64)
            == Some(u64::from(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)))
    .then_some(DelegationControlPlaneCapability::SubmitReviewResult)
}
