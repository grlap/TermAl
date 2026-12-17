// Delegation state on the wire: mode, status, holds, attempt and turn
// delivery state, write policy, the result with its findings and commands,
// the review-result submission, and the delegation record, wait record and
// summaries. Does not own the acceptance-evaluation types
// (acceptance_evaluation.rs) or the delegation routes' requests and
// responses (delegation_api.rs). New file, split from wire.rs.

use crate::codex::CodexReviewerMcpObservation;
use crate::delegations::is_zero_count;
use crate::wire::acceptance_evaluation::DelegationAcceptanceEvaluation;
use crate::wire::agents::Agent;
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Delegated child session mode.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DelegationMode {
    Reviewer,
    Explorer,
    Worker,
    /// Host-created acceptance evaluator. Only the acceptance-evaluation
    /// request path creates one; the public create route refuses the mode.
    Evaluator,
}

/// Delegated child session lifecycle status.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DelegationStatus {
    Queued,
    Running,
    /// The current attempt is non-terminal but its turn is withheld (an
    /// Engram admission deferred, unconfirmed, interrupted or stopped): no
    /// provider execution is under way and none completed. A stored record
    /// keeps `running` while it holds; clients are told `held` (see
    /// `DelegationAttemptState`).
    Held,
    Completed,
    Failed,
    Canceled,
}

/// Why a delegation's current attempt is held.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DelegationHoldReason {
    /// Engram deferred the admission, or its outcome was parked before any
    /// handoff; the retained prompt was never delivered. Resume retries it.
    AdmissionDeferred,
    /// The host withheld a delivery it proved unsent but could not yet
    /// confirm its own record of that is durable. It retries automatically
    /// once the record is confirmed.
    PersistenceUnknown,
    /// Proven unsent and durably recorded; an automatic retry is scheduled.
    RetryScheduled,
    /// The authorization was interrupted and the host cannot prove the
    /// prompt was not delivered. It will not resend it: cancel it, or
    /// reconcile with Engram first.
    DeliveryUnknown,
    /// The user stopped the authorization. The prompt is retained until it
    /// is canceled.
    Stopped,
}

/// What may be done to a held attempt, offered only when it is safe.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DelegationHoldAction {
    /// Retry the retained prompt now (`termal_resume_session`).
    Resume,
    /// Cancel the delegation (`termal_cancel_session`).
    Cancel,
}

/// A held attempt as clients see it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationHold {
    pub(crate) reason: DelegationHoldReason,
    /// When the attempt's retained prompt was first held (RFC 3339).
    pub(crate) held_since: String,
    /// When the held attempt last changed (it entered the hold, its reason
    /// changed, or a retry was attempted), RFC 3339. Status reads never move
    /// it.
    pub(crate) last_activity_at: String,
    /// Increases each time the attempt enters a hold or its hold changes, so
    /// a notification names the exact hold it reported.
    pub(crate) generation: u64,
    pub(crate) retry_eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next_retry_at: Option<String>,
    #[serde(default)]
    pub(crate) actions: Vec<DelegationHoldAction>,
    /// The child's own guidance line for the held prompt.
    #[serde(default)]
    pub(crate) detail: String,
    /// The retained queued prompt of the child the hold is for.
    #[serde(default)]
    pub(crate) prompt_id: String,
    /// Delivery attempts the host aborted for that prompt so far.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub(crate) attempts: u32,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

/// Presentation of a stored `running` attempt that has not reached provider
/// execution. The stored status stays `running`, so the ownership gates of
/// the current attempt are unchanged; every client projection reports the
/// status `public_delegation_status` derives from this state instead.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationAttemptState {
    // Historical field name retained on disk and wire; also records evaluator
    // readiness, using the same exact-thread observation owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) reviewer_mcp_observations: Vec<CodexReviewerMcpObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hold: Option<DelegationHold>,
    /// The current attempt's prompt is admitting or queued behind a child
    /// that is not executing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) pending_start: bool,
    /// The last hold generation used; kept after a hold clears so the next
    /// hold of this delegation never reuses a generation.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub(crate) hold_generation: u64,
    /// Exact current-turn assistant message id selected at Failed settlement
    /// (either an explicit `Status: failed` result packet before trailing
    /// status text, or partial non-stop output before a user-stop marker), so
    /// output paging recovers that message without relaxing Canceled or
    /// runtime-error boundaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failed_output_message_id: Option<String>,
    /// Recorded at Failed settlement only when the host confirmed the child
    /// produced no current-attempt assistant output, so legacy or prose-derived
    /// failures without this provenance fail closed at compact delivery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) failed_without_output: bool,
    /// Recorded at Failed settlement when the child session was removed or
    /// missing so no host transcript remains to page; stripped from client wire
    /// payloads and used by fan-in to render unavailable-original guidance
    /// without transcript I/O.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) original_output_unavailable: bool,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// The status clients see for a delegation.
pub(crate) fn public_delegation_status(record: &DelegationRecord) -> DelegationStatus {
    if record.status != DelegationStatus::Running {
        return record.status;
    }
    if record.attempt.hold.is_some() {
        DelegationStatus::Held
    } else if record.attempt.pending_start {
        DelegationStatus::Queued
    } else {
        DelegationStatus::Running
    }
}

/// How the first turn of a created delegation (or a follow-up's turn) was
/// left when the create call returned.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DelegationTurnDeliveryState {
    Delivered,
    Scheduled,
    Queued,
    Held,
    /// A newer owner took the turn over; read the delegation's current state.
    Superseded,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationTurnDelivery {
    pub(crate) state: DelegationTurnDeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hold: Option<DelegationHold>,
    /// Why delivery was held when the host reported an uncertainty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

/// Delegated child write policy. Workers require `IsolatedWorktree`;
/// `SharedWorktree` remains deferred.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum DelegationWritePolicy {
    ReadOnly,
    SharedWorktree {
        owned_paths: Vec<String>,
    },
    IsolatedWorktree {
        owned_paths: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        worktree_path: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
}

impl<'de> serde::Deserialize<'de> for DelegationWritePolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Serde's internally-tagged unit variants accept otherwise unknown
        // sibling fields even under `deny_unknown_fields`. Decode through an
        // empty struct variant so `{ "kind": "readOnly", ... }` is held to
        // the same exact-shape contract as the variants with payload fields.
        #[derive(Deserialize)]
        #[serde(
            tag = "kind",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        enum WirePolicy {
            ReadOnly {},
            SharedWorktree {
                owned_paths: Vec<String>,
            },
            IsolatedWorktree {
                owned_paths: Vec<String>,
                worktree_path: Option<String>,
                base: Option<String>,
            },
        }

        Ok(match WirePolicy::deserialize(deserializer)? {
            WirePolicy::ReadOnly {} => Self::ReadOnly,
            WirePolicy::SharedWorktree { owned_paths } => Self::SharedWorktree { owned_paths },
            WirePolicy::IsolatedWorktree {
                owned_paths,
                worktree_path,
                base,
            } => Self::IsolatedWorktree {
                owned_paths,
                worktree_path,
                base,
            },
        })
    }
}

/// Compact result packet for a completed delegation.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResult {
    /// Host-recorded worker source metadata, not a child claim or diff snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) worktree_path: Option<String>,
    /// Host-owned Worker transcript attribution. True means there is no
    /// attributable current-attempt transcript; absent on legacy results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) worker_output_unavailable: Option<bool>,
    /// Host-projected original-output unavailability for Explorer/Worker
    /// results and unstructured Failed/Canceled Reviewer results. Emitted only
    /// as `Some(true)` when the exact original transcript is unavailable on the
    /// host (deleted/absent child, unattributed worker transcript, or missing
    /// resident authoritative output); omitted for available originals, cold
    /// unchecked transcripts, validated structured Reviewer results, and
    /// Evaluator results.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub(crate) original_output_unavailable: Option<bool>,
    // Same historical field name as DelegationAttemptState, for both modes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) reviewer_mcp_observations: Vec<CodexReviewerMcpObservation>,
    pub(crate) delegation_id: String,
    pub(crate) child_session_id: String,
    pub(crate) status: DelegationStatus,
    pub(crate) summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) findings: Vec<DelegationFinding>,
    /// The compact findings do not account for all of the original output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) findings_incomplete: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) changed_files: Vec<String>,
    /// Watcher observations during the run, never attribution to the child.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) observed_workspace_changes: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_count")]
    pub(crate) observed_workspace_changes_omitted: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) files_inspected: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) commands_run: Vec<DelegationCommandResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) notes: Vec<String>,
}

/// Strict result envelope sent by a delegated reviewer through its durable
/// mailbox. Markdown remains available as full child output, but it is not a
/// protocol: new review workflows use this validated envelope for compact
/// cards and parent fan-in.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DelegationReviewMailboxResult {
    pub(crate) schema_version: u32,
    pub(crate) kind: String,
    pub(crate) delegation_id: String,
    pub(crate) child_session_id: String,
    pub(crate) submission_attempt: u32,
    pub(crate) status: DelegationStatus,
    pub(crate) summary: String,
    #[serde(default)]
    pub(crate) findings: Vec<DelegationFinding>,
    #[serde(default)]
    pub(crate) commands_run: Vec<DelegationCommandResult>,
    #[serde(default)]
    pub(crate) files_inspected: Vec<String>,
    #[serde(default)]
    pub(crate) notes: Vec<String>,
    #[serde(default)]
    pub(crate) suggested_tracker_updates: Vec<String>,
}

/// Model-facing request accepted by `termal_submit_review_result`. Identity,
/// routing, topic, and idempotency metadata are derived by TermAl so a review
/// child can submit only its own result to its own coordinator.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SubmitDelegationReviewResultRequest {
    pub(crate) schema_version: u32,
    pub(crate) status: DelegationStatus,
    pub(crate) summary: String,
    pub(crate) findings: Vec<SubmitDelegationReviewFinding>,
    pub(crate) commands_run: Vec<SubmitDelegationReviewCommand>,
    pub(crate) files_inspected: Vec<String>,
    pub(crate) notes: Vec<String>,
    pub(crate) suggested_tracker_updates: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SubmitDelegationReviewFinding {
    pub(crate) severity: String,
    #[serde(default)]
    pub(crate) file: Option<String>,
    #[serde(default)]
    pub(crate) line: Option<u32>,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SubmitDelegationReviewCommand {
    pub(crate) command: String,
    pub(crate) status: DelegationReviewCommandStatus,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DelegationReviewCommandStatus {
    Success,
    Error,
}

impl DelegationReviewCommandStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

/// Summary-safe result metadata for parent-scoped APIs and lifecycle deltas.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationResultSummary {
    pub(crate) delegation_id: String,
    pub(crate) child_session_id: String,
    pub(crate) status: DelegationStatus,
    pub(crate) summary: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationFinding {
    pub(crate) severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line: Option<u32>,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationCommandResult {
    pub(crate) command: String,
    pub(crate) status: String,
}

/// Persisted parent-child delegation metadata.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationRecord {
    /// Distinguishes immutable no-project commissioning from a legacy record.
    #[serde(default)]
    pub(crate) project_basis_recorded: bool,
    /// Original host-recorded project at commissioning; never changed by follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) original_project_id: Option<String>,
    pub(crate) id: String,
    pub(crate) parent_session_id: String,
    pub(crate) child_session_id: String,
    pub(crate) mode: DelegationMode,
    pub(crate) status: DelegationStatus,
    pub(crate) title: String,
    pub(crate) prompt: String,
    pub(crate) cwd: String,
    pub(crate) agent: Agent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    pub(crate) write_policy: DelegationWritePolicy,
    /// Immutable commit used to create a worker workspace; absent on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_revision: Option<String>,
    pub(crate) created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<Box<DelegationResult>>,
    /// Validated reviewer result submitted before the child finishes its
    /// current turn. Once accepted, the submission is authoritative; terminal
    /// child lifecycle observation only decides when it is promoted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) submitted_review_result: Option<Box<DelegationResult>>,
    /// A child transport failure observed after TermAl had already accepted a
    /// validated structured result. The submitted result remains authoritative;
    /// this field preserves the later transport diagnostic separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) post_submission_transport_error: Option<String>,
    /// Attempt for which durable recovery already probed the coordination
    /// store. This is an in-process probe only (`#[serde(skip)]`): a restart
    /// always invalidates cached probes and rechecks the coordination store,
    /// and in-process negative misses are additionally bound to the mailbox's
    /// review-result append generation in `StateInner`.
    #[serde(skip)]
    pub(crate) review_result_recovery_probe_attempt: Option<u32>,
    /// Diagnostic for a durable envelope that recovery quarantined instead of
    /// allowing it to break parent lifecycle APIs. It is serialized for the
    /// current process so operators can see the reason, but ignored on reload
    /// so recovery gets a fresh probe after restart.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub(crate) review_result_recovery_error: Option<String>,
    /// Prevents later prose-parser upgrades from overwriting a result that
    /// arrived through the strict mailbox contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_result_schema_version: Option<u32>,
    /// First accepted follow-up prompt when admission queued rather than started
    /// it. While this exact id is queued and has no user-message boundary, old
    /// child output belongs to the previous attempt. Persisted with the queue;
    /// subsequent turns and their leftover queues must not inherit this fence.
    /// Cleared on terminal settlement; retained during promotion so a failed
    /// queue-promotion commit can restore the queue without losing its fence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queued_followup_prompt_id: Option<String>,
    /// Backend-owned turn number for idempotent structured review submission.
    /// Required reviewer delegations start at one; other delegations keep zero.
    /// The value advances whenever a completed review is rearmed.
    #[serde(default)]
    pub(crate) review_result_submission_attempt: u32,
    /// Evaluation target and recorded outcome; present only in evaluator mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) acceptance_evaluation: Option<Box<DelegationAcceptanceEvaluation>>,
    /// Whether the current attempt is held or has not started; maintained
    /// from the child by `refresh_delegation_from_child_locked`.
    #[serde(flatten)]
    pub(crate) attempt: DelegationAttemptState,
}

/// Determines when a delegation wait resumes its parent session.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DelegationWaitMode {
    Any,
    #[default]
    All,
}

/// Durable pending resume request for one parent waiting on child delegations.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationWaitRecord {
    pub(crate) id: String,
    pub(crate) parent_session_id: String,
    pub(crate) delegation_ids: Vec<String>,
    pub(crate) mode: DelegationWaitMode,
    pub(crate) created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
}

/// Summary-safe delegation metadata for parent-scoped APIs and lifecycle deltas.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationSummary {
    pub(crate) id: String,
    pub(crate) parent_session_id: String,
    pub(crate) child_session_id: String,
    pub(crate) mode: DelegationMode,
    pub(crate) status: DelegationStatus,
    pub(crate) title: String,
    pub(crate) agent: Agent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    pub(crate) write_policy: DelegationWritePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_revision: Option<String>,
    pub(crate) created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completed_at: Option<String>,
    /// Whether this child must publish a validated structured reviewer result.
    /// Parent-scoped delegation APIs, lifecycle deltas, and the minimal broad
    /// state capability summary expose this bit. Broad state still omits the
    /// delegation's lifecycle and result payloads.
    pub(crate) review_result_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) post_submission_transport_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_result_recovery_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<DelegationResultSummary>,
    /// What an evaluator delegation judged and what the tracker recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) acceptance_evaluation: Option<DelegationAcceptanceEvaluation>,
    /// Present while `status` is `held`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hold: Option<DelegationHold>,
}

/// Minimal delegation identity and MCP capability metadata carried by broad
/// state snapshots.
///
/// The frontend and peer-session discovery need the durable link to classify
/// child sessions. The delegation MCP bridge additionally needs `mode` and
/// `review_result_required` to advertise the structured review submission tool
/// only to eligible reviewer children. Full lifecycle/result metadata remains
/// available from the parent-scoped delegation endpoints and delegation SSE
/// deltas.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegationStateSummary {
    pub(crate) id: String,
    pub(crate) child_session_id: String,
    pub(crate) mode: DelegationMode,
    pub(crate) review_result_required: bool,
    /// Static policy capability for the evaluator-only submission tool; the
    /// endpoint separately checks live authority. Written only when true, so
    /// every other delegation's broad-state link keeps its shape.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) acceptance_evaluation_allowed: bool,
}
