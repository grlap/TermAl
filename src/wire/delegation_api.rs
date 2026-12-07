// Requests and responses of the delegation routes: create, follow up,
// status, list, result and its output pages, and waits, with the
// serializer that presents a delegation record to parent-scoped APIs.
// Does not own the record and result types (delegations.rs). New file,
// split from wire.rs.

use crate::delegation_review_attempts::{ReviewAttemptProvenance, ReviewAttemptReadState};
use crate::delegations::{
    default_delegation_result_output_page_bytes, delegation_result_for_policy,
    delegation_result_for_record,
};
use crate::wire::acceptance_evaluation::DelegationAcceptanceEvaluation;
use crate::wire::agents::Agent;
use crate::wire::delegations::{
    DelegationMode, DelegationRecord, DelegationResult, DelegationSummary, DelegationTurnDelivery,
    DelegationWaitMode, DelegationWaitRecord, DelegationWritePolicy, public_delegation_status,
};
use crate::wire::deserialize_nonempty_server_instance_id;
use crate::wire::sessions::Session;
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Request payload for creating a delegation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateDelegationRequest {
    pub(crate) prompt: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) agent: Option<Agent>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) mode: Option<DelegationMode>,
    #[serde(default)]
    pub(crate) write_policy: Option<DelegationWritePolicy>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResponse {
    pub(crate) revision: u64,
    #[serde(serialize_with = "serialize_delegation_record_for_api")]
    pub(crate) delegation: DelegationRecord,
    pub(crate) child_session: Session,
    /// How the turn this call started was left: on create the first turn, on
    /// a follow-up its turn. Absent on responses that started no turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_turn: Option<DelegationTurnDelivery>,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationStatusResponse {
    pub(crate) revision: u64,
    #[serde(serialize_with = "serialize_delegation_record_for_api")]
    pub(crate) delegation: DelegationRecord,
    /// On a follow-up: how the turn it started was left. Absent elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) turn: Option<DelegationTurnDelivery>,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Compact parent-scoped delegation inventory used to recover delegation ids.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationListResponse {
    pub(crate) revision: u64,
    pub(crate) delegations: Vec<DelegationSummary>,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Confirmed immutable publications, separate from the mutable current packet.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetainedReviewAttemptIdentity {
    pub(crate) submission_attempt: u32,
    pub(crate) result_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResultResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) retained_review_attempts: Vec<RetainedReviewAttemptIdentity>,
    /// Discovery failure does not hide the parent's available current result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) retained_review_attempts_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_attempt_state: Option<ReviewAttemptReadState>,
    pub(crate) revision: u64,
    pub(crate) result: DelegationResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) submission_attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_attempt_provenance: Option<ReviewAttemptProvenance>,
    /// Evaluator delegations only: the target and the recorded outcome, so a
    /// completed child that recorded nothing is visible as exactly that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) acceptance_evaluation: Option<DelegationAcceptanceEvaluation>,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Byte-oriented page request for child output or the summary fallback.
/// Offsets returned by the server are always UTF-8 boundaries and can be fed
/// back verbatim for the next page.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResultOutputQuery {
    pub(crate) submission_attempt: Option<u32>,
    pub(crate) result_id: Option<String>,
    #[serde(default)]
    pub(crate) offset_bytes: usize,
    #[serde(default = "default_delegation_result_output_page_bytes")]
    pub(crate) limit_bytes: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResultSelection {
    pub(crate) submission_attempt: Option<u32>,
    pub(crate) result_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResultOutputResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_attempt_state: Option<ReviewAttemptReadState>,
    pub(crate) revision: u64,
    pub(crate) delegation_id: String,
    pub(crate) child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) submission_attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result_id: Option<String>,
    pub(crate) output: String,
    pub(crate) offset_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next_offset_bytes: Option<usize>,
    pub(crate) total_bytes: usize,
    pub(crate) complete: bool,
    /// True when no current-attempt assistant output can be attributed and
    /// the compact result summary had to be used instead.
    pub(crate) summary_fallback: bool,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Request payload for scheduling a parent resume after delegations finish.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateDelegationWaitRequest {
    pub(crate) delegation_ids: Vec<String>,
    #[serde(default)]
    pub(crate) mode: DelegationWaitMode,
    #[serde(default)]
    pub(crate) title: Option<String>,
}

/// Response payload for scheduling a delegation wait.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationWaitResponse {
    pub(crate) revision: u64,
    pub(crate) wait: DelegationWaitRecord,
    pub(crate) resume_prompt_queued: bool,
    pub(crate) resume_dispatch_requested: bool,
    pub(crate) server_instance_id: String,
}

/// Reason a delegation wait left the pending wait set.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DelegationWaitConsumedReason {
    Completed,
    /// A watched child is held: the wait ended so its parent can act, and
    /// the child has not completed. A new wait is needed for its result.
    AttentionRequired,
    ParentSessionStopped,
    ParentSessionUnavailable,
    ParentSessionRemoved,
}

/// Serializes the persisted record for parent-scoped APIs while deriving the
/// current reviewer-result capability from its canonical source, `mode`.
fn serialize_delegation_record_for_api<S>(
    record: &DelegationRecord,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ApiDelegationRecord<'a> {
        #[serde(flatten)]
        record: &'a DelegationRecord,
        review_result_required: bool,
    }

    // Current and historical acceptance writes carry host-private argument
    // lists. Strip both even when the current submission is already settled.
    let mut client_record = record
        .acceptance_evaluation
        .as_ref()
        .map(|target| DelegationRecord {
            acceptance_evaluation: Some(target.client_view()),
            ..record.clone()
        });
    // A stored `running` attempt that is held or has not started is reported
    // as such; the stored status itself is host bookkeeping.
    let public_status = public_delegation_status(record);
    if public_status != record.status {
        client_record.get_or_insert_with(|| record.clone()).status = public_status;
    }
    // Clients get the hold; the pending-start flag, hold-generation counter,
    // failed-output message id, no-output provenance, and removed-transcript
    // availability flag are host-private bookkeeping.
    if record.attempt.pending_start
        || record.attempt.hold_generation != 0
        || record.attempt.failed_output_message_id.is_some()
        || record.attempt.failed_without_output
        || record.attempt.original_output_unavailable
    {
        let client = client_record.get_or_insert_with(|| record.clone());
        client.attempt.pending_start = false;
        client.attempt.hold_generation = 0;
        client.attempt.failed_output_message_id = None;
        client.attempt.failed_without_output = false;
        client.attempt.original_output_unavailable = false;
    }
    if let Some(std::borrow::Cow::Owned(result)) = delegation_result_for_record(record) {
        client_record.get_or_insert_with(|| record.clone()).result = Some(result);
    }
    if let Some(submitted) = &record.submitted_review_result
        && let std::borrow::Cow::Owned(result) =
            delegation_result_for_policy(submitted, &record.write_policy)
    {
        client_record
            .get_or_insert_with(|| record.clone())
            .submitted_review_result = Some(result);
    }
    ApiDelegationRecord {
        record: client_record.as_ref().unwrap_or(record),
        review_result_required: record.mode == DelegationMode::Reviewer,
    }
    .serialize(serializer)
}

/// Represents the delegation follow-up request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FollowupDelegationRequest {
    pub(crate) message: String,
}
