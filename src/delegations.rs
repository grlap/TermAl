// Delegation records: durable parent-child metadata plus child-session launch
// policy. The child remains a normal session; this layer owns parent cards,
// lifecycle/result metadata, compact `/api/state` summaries, result parsing,
// read-only guard integration, queue cleanup, isolated worktree preparation,
// and delegation SSE deltas. It does not remote-forward delegation creation or
// implement shared-worktree policies. Workers use fresh committed-base worktrees.

#[cfg(test)]
use crate::acceptance::acceptance_test_before_attempt_install;
use crate::acceptance::{
    AcceptanceEvaluationAttemptHistory, AcceptanceEvaluationSubmitAuthority,
    AcceptanceEvaluationTargetSeed, AcceptanceEvidenceRecovery, AcceptanceRejectedCheckSelection,
    AcceptanceRetiredCheckSnapshot, acceptance_card_detail, acceptance_evaluation_attempt_prompt,
    acceptance_evaluation_followup_admission_with_origin_locked, acceptance_evaluation_ordinal_key,
    acceptance_evaluation_outcome_line, acceptance_evaluation_spawn_admission_locked,
    acceptance_evaluation_submit_authority_locked, acceptance_evaluator_terminal_outcome,
    acceptance_evaluator_unavailable_result, delegation_result_card_detail,
    next_acceptance_attempt_sequence, refresh_recorded_acceptance_result_locked,
};
use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch};
use crate::codex_delegation_release::{
    CodexDelegationRelease, CodexDelegationReleaseTicket, CodexTerminalArchive,
    retain_followup_archive_compensation_locked,
};
use crate::codex_events::trace_shared_codex_event;
use crate::delegation_attempt_state::{
    DelegationAttemptChange, clear_delegation_attempt_presentation,
    delegation_attempt_delta_locked, delegation_current_hold, delegation_hold_actions_label,
    delegation_hold_is_live, delegation_hold_reason_label, delegation_wait_hold_section,
    sync_delegation_attempt_state_locked,
};
use crate::delegation_followup_admission::{
    DelegationFollowupAdmission, FollowupAdmissionReservation, codex_followup_may_restore_record,
    delegation_followup_awaits_first_turn, delegation_last_user_prompt_id_locked,
};
use crate::delegation_mcp::DelegationControlPlaneCapability;
use crate::delegation_result_parser::{
    is_delegation_stop_marker, parse_delegation_result_packet,
    synthesize_delegation_result_from_assistant_output,
};
#[cfg(test)]
use crate::delegation_review_attempts::TEST_REVIEW_BEFORE_FOLLOWUP_RESERVATION;
use crate::delegation_review_attempts::{
    MAX_RETAINED_REVIEW_ATTEMPTS, review_snapshot_matches_inner,
};
use crate::delegation_review_results::{
    post_submission_transport_error, terminalize_submitted_review_result_locked,
};
use crate::delegation_worker::{
    configure_worker_prompt_settings, prepare_committed_worker_worktree_with_common_dir,
    validate_worker_write_policy,
};
use crate::delegation_worker_handoff::{
    record_worker_handoff, worker_followup_request, worker_handoff_prompt,
};
use crate::delegation_worktree_location::{
    DELEGATION_WORKTREES_DIR, delegation_worktree_folder_name, ensure_isolated_worktree_ignored,
    isolated_worktree_relative_path, refuse_worktree_beyond_git_path_limit_with_common_dir,
};
use crate::delegation_worktree_owner::{
    confirm_followup_worktree_locked, record_delegation_worktree_owner,
};
use crate::engram_control_mode::ordinary_queue_position;
use crate::engram_source_observation_removal::SOURCE_OBSERVATION_DELETE_RETAINED;
use crate::git::{extract_git_command_error, git_command, resolve_git_repo_root_and_common_dir};
use crate::messages::{
    SESSION_IN_MEMORY_MESSAGE_LIMIT, cancel_pending_interaction_messages, global_message_index,
    push_message_on_record, session_message_count,
};
use crate::opencode::normalize_opencode_model;
use crate::paths::{
    canonicalize_path_with_existing_ancestor, normalize_optional_identifier,
    normalize_path_best_effort, normalize_user_facing_path, path_contains, resolve_requested_path,
    resolve_session_workdir,
};
use crate::prompt_delivery::{
    QUEUE_REMOVAL_UNSENT_REASON, discard_deferred_stop_callbacks, handing_off_head,
    settle_removed_handing_off_head, settle_retired_runtime_attempt,
};
use crate::runtime::DispatchTurnResult;
use crate::session_interaction::{
    QueuedPromptRecord, clear_all_pending_requests, queue_orchestrator_prompt_on_record,
    record_has_archived_codex_thread, sync_pending_prompts,
};
use crate::session_runtime::{
    KillableRuntime, SessionRuntime, shutdown_removed_runtime,
    shutdown_terminal_delegation_child_runtime,
};
use crate::state::{AppState, SessionRecord, StateInner, StopSessionOptions};
use crate::turns::{LOCAL_REMOTE_ID, parse_prompt_image_attachments, stamp_now};
use crate::wire::{
    AcceptanceEvaluationMode, AcceptanceEvaluationSubmission, Agent, ApiError, Author,
    ClaudeApprovalMode, CodexApprovalPolicy, CodexSandboxMode, CreateDelegationRequest,
    CreateDelegationWaitRequest, CursorMode, DelegationAcceptanceEvaluation,
    DelegationAttemptState, DelegationCommandResult, DelegationFinding, DelegationHold,
    DelegationListResponse, DelegationMode, DelegationRecord, DelegationResponse, DelegationResult,
    DelegationResultOutputResponse, DelegationResultResponse, DelegationResultSummary,
    DelegationStateSummary, DelegationStatus, DelegationStatusResponse, DelegationSummary,
    DelegationWaitConsumedReason, DelegationWaitMode, DelegationWaitRecord, DelegationWaitResponse,
    DelegationWritePolicy, DeltaEvent, GeminiApprovalMode, KimiApprovalMode, KimiMode,
    SendMessageRequest, Session, SessionStatus, public_delegation_status,
};
use crate::wire_messages::{
    Message, ParallelAgentProgress, ParallelAgentSource, ParallelAgentStatus, PendingPrompt,
    parallel_agents_preview_text,
};
use anyhow::{Result, anyhow};
use axum::http::StatusCode;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[path = "delegation_git_boundary.rs"]
pub(crate) mod delegation_git_boundary;

// Keep prompts bounded because they are embedded into child-agent startup input.
// Keep in sync with `MAX_DELEGATION_PROMPT_BYTES` in
// `ui/src/delegation-commands.ts`; if this changes, update the parity-pin test
// in `ui/src/delegation-commands.test.ts`.
pub(crate) const MAX_DELEGATION_PROMPT_BYTES: usize = 64 * 1024;
// Child session names are exposed through redacted delegation summaries; cap
// caller-supplied titles as metadata, not prompt-sized payloads. Keep in sync
// with `MAX_DELEGATION_TITLE_CHARS` in `ui/src/delegation-commands.ts`.
pub(crate) const MAX_DELEGATION_TITLE_CHARS: usize = 200;
// Explicit model names are metadata echoed in summaries and child cards, not
// prompt payloads. Keep in sync with `MAX_DELEGATION_MODEL_CHARS` in
// `ui/src/delegation-commands.ts`.
pub(crate) const MAX_DELEGATION_MODEL_CHARS: usize = 200;
// CWD is path metadata; cap it before canonicalization or persistence.
pub(crate) const MAX_DELEGATION_CWD_CHARS: usize = 4096;
// Public summaries ride in `/api/state`; full summaries stay behind result reads.
pub(crate) const MAX_DELEGATION_PUBLIC_SUMMARY_CHARS: usize = 1000;
// Synthesized no-packet results can contain a full child transcript; keep the
// stored result summary bounded before persisting and rebroadcasting it.
pub(crate) const MAX_DELEGATION_RESULT_SUMMARY_CHARS: usize = 8000;
// Keep parsed ordinary result packets bounded alongside the summary cap.
pub(crate) const MAX_DELEGATION_RESULT_FINDINGS: usize = 100;
// Full child output is intentionally separate from the compact result packet.
// Keep pages small enough to survive MCP/tool-output limits while allowing a
// caller to reconstruct arbitrarily large UTF-8 output via nextOffsetBytes.
pub(crate) const DEFAULT_DELEGATION_RESULT_OUTPUT_PAGE_BYTES: usize = 4 * 1024;
pub(crate) const MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES: usize = 256;

#[cfg(test)]
thread_local! {
    /// Runs once between a result-output read's window check and its lock.
    pub(crate) static TEST_RESULT_OUTPUT_AFTER_WINDOW_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}
const MAX_DELEGATION_RESULT_OUTPUT_PAGE_BYTES: usize = 8 * 1024;
// Result packets are expected near the end of long assistant output.
pub(crate) const DELEGATION_RESULT_PACKET_SEARCH_BYTES: usize = 32 * 1024;
// Bound immediate fan-out; read-only review rounds can use three pairs.
pub(crate) const MAX_RUNNING_DELEGATIONS_PER_PARENT: usize = 4;
const MAX_RUNNING_DELEGATIONS_FOR_READ_ONLY_REVIEWER: usize = 6;
// Keep nesting shallow until delegation ownership/scheduling is explicit.
const MAX_DELEGATION_DEPTH: usize = 3;
// Parent resume prompts should only wait on a small fan-in set.
const MAX_DELEGATION_WAIT_IDS: usize = 10;
// The synthesized parent fan-in prompt is persisted and sent to a model.
pub(crate) const MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES: usize = 64 * 1024;
// Isolated worktrees materialize dirty tracked state through binary patches.
pub(crate) const MAX_ISOLATED_WORKTREE_PATCH_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const DELEGATION_WAIT_RESUME_TRUNCATED_MARKER: &str = "\n\n[TermAl truncated this compact delegation fan-in prompt. Retrieve each delegation's retained compact result with `termal_get_session_result` using `{\"delegationId\":\"...\"}`; fetch paged original child output with `outputOffset` and `outputLimit` only when that result reports the original output is available.]";
pub(crate) const DELEGATED_CHILD_SESSION_MARKER: &str =
    "You are a delegated child session for TermAl delegation";
const DELEGATION_REVIEW_RESULT_PROTOCOL_INSTRUCTIONS: &str = r#"
TermAl reviewer result protocol (TERMAL_STRUCTURED_REVIEW_RESULT_V1):
- This protocol is injected by TermAl and takes precedence over conflicting result-delivery instructions in the task.
- After completing the review, call `termal_submit_review_result` exactly once before returning the human-readable final answer.
- The tool is TermAl control plane, not a workspace mutation. `writePolicy: readOnly` does not prohibit it.
- The tool call is the authoritative result. Human-readable Markdown is retained only as full output and is never parsed as the compact result.
- Submit every required array even when it is empty. Use `status: completed` after a completed review and `status: failed` only when the review could not be completed.
- Finding severity must be exactly `Critical`, `High`, `Medium`, `Low`, or `Note`. Omit `file` and `line` only when no meaningful source location exists.
- Command status must be exactly `success` or `error`.
- If you reviewed a real change set and found no issues, submit a completed result with an explanatory summary and an empty findings array.
- If there is no change set or no supplied input to review, submit status failed with the reason; do not report a clean completed review.
- Read-only startup recovery required by project instructions is allowed. Do not mutate the tracker or query it to reconcile review findings; the parent owns that work. Do not include tracker identifiers in review findings.
- If submission validation fails, correct the payload and retry. Do not replace the tool call with prose or a JSON code block.

Required tool payload:
{"schemaVersion":1,"status":"completed","summary":"Concise overall assessment.","findings":[{"severity":"Medium","file":"path/to/file","line":1,"message":"Complete finding with impact and fix direction."}],"commandsRun":[{"command":"git status --short","status":"success"}],"filesInspected":["path/to/file"],"notes":[],"suggestedTrackerUpdates":[]}
"#;
// Shared conflict text for create/cancel races before child dispatch starts.
pub(crate) const DELEGATION_NO_LONGER_STARTABLE_MESSAGE: &str = "delegation is no longer running";
#[cfg(test)]
pub(crate) const TEST_FORCE_DELEGATION_START_FAILURE_PROMPT: &str =
    "TERMAL_TEST_FORCE_DELEGATION_START_FAILURE";
#[cfg(test)]
pub(crate) const TEST_CANCEL_DELEGATION_BEFORE_START_PROMPT: &str =
    "TERMAL_TEST_CANCEL_DELEGATION_BEFORE_START";

pub(crate) struct PreparedIsolatedWorktree {
    pub(crate) child_cwd: String,
    pub(crate) source_repo_root: String,
    pub(crate) worktree_root: String,
    pub(crate) base_revision: Option<String>,
}

pub(crate) struct IsolatedWorktreeCleanupGuard {
    pub(crate) armed: bool,
    pub(crate) source_repo_root: PathBuf,
    pub(crate) worktree_root: PathBuf,
}

impl IsolatedWorktreeCleanupGuard {
    pub(crate) fn new(source_repo_root: &FsPath, worktree_root: &FsPath) -> Self {
        Self {
            armed: true,
            source_repo_root: source_repo_root.to_path_buf(),
            worktree_root: worktree_root.to_path_buf(),
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for IsolatedWorktreeCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let _ = git_command()
            .arg("-C")
            .arg(&self.source_repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_root)
            .output();
        let _ = fs::remove_dir_all(&self.worktree_root);
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ParentDelegationCardDelta {
    Created {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        message: Message,
        preview: String,
        status: SessionStatus,
        session_mutation_stamp: u64,
        session_seq: u64,
    },
    Updated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        agents: Vec<ParallelAgentProgress>,
        preview: String,
        session_mutation_stamp: u64,
        session_seq: u64,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum DelegationChildTranscriptDelta {
    MessageCreated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        message: Message,
        preview: String,
        status: SessionStatus,
        session_mutation_stamp: u64,
        session_seq: u64,
    },
    MessageUpdated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        message: Message,
        preview: String,
        status: SessionStatus,
        session_mutation_stamp: u64,
        session_seq: u64,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum DelegationLifecycleDelta {
    Updated {
        delegation_id: String,
        status: DelegationStatus,
        updated_at: String,
        /// The hold while `status` is held; none otherwise.
        hold: Option<DelegationHold>,
        parent_card_delta: Option<ParentDelegationCardDelta>,
    },
    Completed {
        delegation_id: String,
        result: DelegationResult,
        completed_at: String,
        parent_card_delta: Option<ParentDelegationCardDelta>,
    },
    Failed {
        delegation_id: String,
        result: DelegationResult,
        failed_at: String,
        parent_card_delta: Option<ParentDelegationCardDelta>,
    },
    Canceled {
        delegation_id: String,
        canceled_at: String,
        reason: Option<String>,
        parent_card_delta: Option<ParentDelegationCardDelta>,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DelegationWaitRefresh {
    pub(crate) dispatch_parents: Vec<String>,
    pub(crate) consumed_waits: Vec<ConsumedDelegationWait>,
    queue_results_by_wait_id: BTreeMap<String, DelegationWaitQueueResult>,
}

impl DelegationWaitRefresh {
    pub(crate) fn did_mutate(&self) -> bool {
        !self.consumed_waits.is_empty()
    }

    fn queue_result_for_wait(&self, wait_id: &str) -> DelegationWaitQueueResult {
        self.queue_results_by_wait_id
            .get(wait_id)
            .copied()
            .unwrap_or_default()
    }

    fn consume_wait(&mut self, wait: DelegationWaitRecord, reason: DelegationWaitConsumedReason) {
        self.consumed_waits
            .push(ConsumedDelegationWait { wait, reason });
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DelegationWaitQueueResult {
    pub(crate) prompt_queued: bool,
    pub(crate) dispatch_requested: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ConsumedDelegationWait {
    pub(crate) wait: DelegationWaitRecord,
    pub(crate) reason: DelegationWaitConsumedReason,
}

pub(crate) struct RemovedSessionDelegationReconciliation {
    pub(crate) lifecycle_deltas: Vec<DelegationLifecycleDelta>,
    pub(crate) runtimes_to_kill: Vec<KillableRuntime>,
    pub(crate) codex_thread_ids_to_ignore: Vec<String>,
}

#[derive(Default)]
pub(crate) struct DetachedDelegationChildRuntime {
    pub(crate) codex_release: Option<CodexDelegationReleaseTicket>,
    pub(crate) codex_compensation_session: Option<String>,
    pub(crate) runtime: Option<KillableRuntime>,
    pub(crate) transcript_deltas: Vec<DelegationChildTranscriptDelta>,
}

// Pure checks repeated at re-arm admission so an invalid follow-up never
// clears a terminal result. Payload parsing happens before recovery too.
pub(crate) fn validate_delegation_followup_child_locked(
    inner: &StateInner,
    child_id: &str,
    has_attachments: bool,
) -> Result<(), ApiError> {
    let index = inner.find_visible_session_index(child_id).ok_or_else(|| {
        ApiError::conflict("delegation child session no longer exists and cannot be resumed")
    })?;
    let record = &inner.sessions[index];
    if record.engram.observation_delete_requested {
        return Err(ApiError::conflict(SOURCE_OBSERVATION_DELETE_RETAINED));
    }
    if record.runtime_stop_in_progress || record.session.status == SessionStatus::Stopping {
        return Err(ApiError::conflict("session is stopping"));
    }
    record.remote_proxy_identity().map_err(|error| {
        ApiError::internal(format!(
            "session has invalid remote proxy identity: {error:#}",
        ))
    })?;
    if has_attachments && !matches!(record.session.agent, Agent::Codex | Agent::Claude) {
        return Err(ApiError::bad_request(format!(
            "{} sessions do not support image attachments yet",
            record.session.agent.name(),
        )));
    }
    Ok(())
}

impl DetachedDelegationChildRuntime {
    pub(crate) fn did_mutate(&self) -> bool {
        self.codex_release.is_some()
            || self.codex_compensation_session.is_some()
            || self.runtime.is_some()
            || !self.transcript_deltas.is_empty()
    }
}

fn delegation_lifecycle_trace_reason(
    lifecycle_delta: Option<&DelegationLifecycleDelta>,
) -> &'static str {
    match lifecycle_delta {
        Some(DelegationLifecycleDelta::Updated { .. }) => "updated",
        Some(DelegationLifecycleDelta::Completed { .. }) => "completed",
        Some(DelegationLifecycleDelta::Failed { .. }) => "failed",
        Some(DelegationLifecycleDelta::Canceled { .. }) => "canceled",
        None => "none",
    }
}

fn killable_runtime_shared_codex_session_id(runtime: &KillableRuntime) -> Option<&str> {
    match runtime {
        KillableRuntime::Codex(handle) => handle
            .shared_session
            .as_ref()
            .map(|shared_session| shared_session.session_id.as_str()),
        KillableRuntime::Claude(_) | KillableRuntime::Acp(_) => None,
    }
}

#[derive(Default)]
struct RemovedDelegationChildSession {
    runtime: Option<KillableRuntime>,
    codex_thread_id_to_ignore: Option<String>,
}

impl StateInner {
    pub(crate) fn rebuild_running_read_only_delegations(&mut self) {
        self.running_read_only_delegations = self
            .delegations
            .iter()
            .enumerate()
            .filter_map(|(index, delegation)| {
                running_read_only_delegation_index_entry(delegation, index)
            })
            .collect();
    }

    pub(crate) fn sync_running_read_only_delegation_index(&mut self, delegation_index: usize) {
        if let Some(delegation) = self.delegations.get(delegation_index) {
            if !matches!(
                delegation.status,
                DelegationStatus::Queued | DelegationStatus::Running
            ) {
                if let Some(target) = &delegation.acceptance_evaluation {
                    self.acceptance_evidence_recovery
                        .remove(&target.attempt_key);
                }
            }
            if running_read_only_delegation_index_entry(delegation, delegation_index).is_some() {
                self.running_read_only_delegations.insert(delegation_index);
            } else {
                self.running_read_only_delegations.remove(&delegation_index);
            }
        } else {
            self.running_read_only_delegations.remove(&delegation_index);
        }
    }

    pub(crate) fn next_delegation_id(&self) -> String {
        format!("delegation-{}", Uuid::new_v4())
    }

    pub(crate) fn find_delegation_index(&self, delegation_id: &str) -> Option<usize> {
        self.delegations
            .iter()
            .position(|record| record.id == delegation_id)
    }

    pub(crate) fn find_delegation_index_by_child_session_id(
        &self,
        child_session_id: &str,
    ) -> Option<usize> {
        #[cfg(test)]
        TEST_DELEGATION_CHILD_SCAN_COUNT.with(|count| count.set(count.get() + 1));
        self.delegations
            .iter()
            .position(|record| record.child_session_id == child_session_id)
    }

    pub(crate) fn indexed_delegation_for_child(&self, child_session_id: &str) -> Option<usize> {
        self.delegation_catalog_children
            .lock()
            .expect("catalog child index poisoned")
            .delegation_for_child(&self.delegations, child_session_id)
    }

    fn indexed_delegation(&self, delegation_id: &str) -> Option<usize> {
        self.delegation_catalog_children
            .lock()
            .expect("catalog child index poisoned")
            .delegation_by_id(&self.delegations, delegation_id)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_DELEGATION_CHILD_SCAN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn running_read_only_delegation_index_entry(
    delegation: &DelegationRecord,
    index: usize,
) -> Option<usize> {
    (!delegation_is_terminal(delegation.status)
        && delegation.write_policy == DelegationWritePolicy::ReadOnly)
        .then_some(index)
}

pub(crate) const OPENCODE_READ_ONLY_DELEGATION_ERROR: &str = "OpenCode delegations do not support writePolicy `readOnly`; use `isolatedWorktree` for bounded writable work";
pub(crate) const ACP_REVIEWER_DELEGATION_ERROR: &str = "reviewer mode requires Claude, Codex or Kimi because Cursor, Gemini and OpenCode permission requests do not provide an authenticated MCP tool identity; for those agents pass mode `explorer` with a supported write policy";
const ACP_EVALUATOR_DELEGATION_ERROR: &str = "acceptance evaluators require Claude or Codex because ACP permission requests do not provide an authenticated MCP tool identity; pass agent `Claude` or `Codex`";
const EVALUATOR_DELEGATION_HOST_ONLY_ERROR: &str = "evaluator delegations are created only by an acceptance evaluation request (`termal_evaluate_acceptance` or POST /api/sessions/{id}/acceptance-evaluations), never by a delegation create request";

pub(crate) fn find_parent_delegation_index_locked(
    inner: &StateInner,
    parent_session_id: &str,
    delegation_id: &str,
) -> Result<usize, ApiError> {
    inner.require_delegation_inventory()?;
    let Some(parent_session_id) = normalize_optional_identifier(Some(parent_session_id)) else {
        return Err(ApiError::not_found("delegation not found"));
    };
    if inner
        .find_visible_session_index(parent_session_id)
        .is_none()
    {
        return Err(ApiError::not_found("delegation not found"));
    }
    let index = inner
        .find_delegation_index(delegation_id)
        .ok_or_else(|| ApiError::not_found("delegation not found"))?;
    if inner.delegations[index].parent_session_id != parent_session_id {
        return Err(ApiError::not_found("delegation not found"));
    }
    Ok(index)
}

impl AppState {
    pub(crate) fn create_read_only_delegation(
        &self,
        parent_session_id: &str,
        request: CreateDelegationRequest,
    ) -> Result<DelegationResponse, ApiError> {
        self.create_delegation_with_evaluation_target(parent_session_id, request, None, None, None)
    }

    /// The one creation path. `evaluation` is supplied only by the host's
    /// acceptance-evaluation request; a caller-built request can never carry
    /// one, which is what keeps evaluator mode host-created.
    pub(crate) fn create_delegation_with_evaluation_target(
        &self,
        parent_session_id: &str,
        request: CreateDelegationRequest,
        evaluation: Option<AcceptanceEvaluationTargetSeed>,
        rejected_selection: Option<&AcceptanceRejectedCheckSelection>,
        retired_snapshot: Option<&AcceptanceRetiredCheckSnapshot>,
    ) -> Result<DelegationResponse, ApiError> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()?;
        let parent_session_id = normalize_optional_identifier(Some(parent_session_id))
            .ok_or_else(|| ApiError::bad_request("parent session id is required"))?
            .to_owned();
        let prompt = request.prompt.trim();
        if prompt.is_empty() {
            return Err(ApiError::bad_request("delegation prompt cannot be empty"));
        }
        if prompt.len() > MAX_DELEGATION_PROMPT_BYTES {
            return Err(ApiError::bad_request(format!(
                "delegation prompt must be at most {} bytes",
                MAX_DELEGATION_PROMPT_BYTES
            )));
        }
        let title = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Delegated review".to_owned());
        if title.chars().count() > MAX_DELEGATION_TITLE_CHARS {
            return Err(ApiError::bad_request(format!(
                "delegation title must be at most {} characters",
                MAX_DELEGATION_TITLE_CHARS
            )));
        }
        let model = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if model
            .as_deref()
            .is_some_and(|value| value.chars().count() > MAX_DELEGATION_MODEL_CHARS)
        {
            return Err(ApiError::bad_request(format!(
                "delegation model must be at most {} characters",
                MAX_DELEGATION_MODEL_CHARS
            )));
        }
        let mode = request.mode.unwrap_or(DelegationMode::Reviewer);
        let requested_write_policy = request
            .write_policy
            .unwrap_or(DelegationWritePolicy::ReadOnly);
        if mode == DelegationMode::Evaluator && evaluation.is_none() {
            return Err(ApiError::bad_request(EVALUATOR_DELEGATION_HOST_ONLY_ERROR));
        }
        if mode != DelegationMode::Evaluator && evaluation.is_some() {
            return Err(ApiError::internal(
                "an evaluation target was supplied for a non-evaluator delegation",
            ));
        }
        if mode == DelegationMode::Evaluator
            && requested_write_policy != DelegationWritePolicy::ReadOnly
        {
            return Err(ApiError::bad_request(
                "evaluator delegations are always writePolicy `readOnly`",
            ));
        }
        if matches!(
            requested_write_policy,
            DelegationWritePolicy::SharedWorktree { .. }
        ) {
            return Err(ApiError::from_status(
                StatusCode::NOT_IMPLEMENTED,
                "sharedWorktree delegation write policy is not implemented yet",
            ));
        }
        validate_worker_write_policy(mode, &requested_write_policy)?;
        let delegation_id = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.next_delegation_id()
        };

        let (parent_workdir, parent_project_id, parent_agent, parent_is_remote_backed) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let parent_index = inner
                .find_visible_session_index(&parent_session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let parent_record = &inner.sessions[parent_index];
            if parent_record.engram.observation_delete_requested {
                return Err(ApiError::conflict(SOURCE_OBSERVATION_DELETE_RETAINED));
            }
            let parent = &parent_record.session;
            let parent_remote_identity = parent_record.remote_proxy_identity().map_err(|err| {
                ApiError::internal(format!("invalid parent session proxy: {err:#}"))
            })?;
            (
                parent.workdir.clone(),
                parent.project_id.clone(),
                parent.agent,
                parent_remote_identity.is_some(),
            )
        };
        if parent_is_remote_backed {
            return Err(ApiError::from_status(
                StatusCode::NOT_IMPLEMENTED,
                "delegations for remote-backed sessions are not implemented in Phase 1",
            ));
        }

        let requested_cwd = request
            .cwd
            .as_deref()
            .map(|cwd| {
                validate_delegation_cwd_input(cwd)?;
                resolve_session_workdir(cwd)
            })
            .transpose()?;
        let source_cwd = requested_cwd.unwrap_or(parent_workdir);
        if let Some(project_id) = parent_project_id.as_deref() {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let project = inner
                .find_project(project_id)
                .ok_or_else(|| ApiError::bad_request(format!("unknown project `{project_id}`")))?;
            if project.remote_id != LOCAL_REMOTE_ID {
                return Err(ApiError::from_status(
                    StatusCode::NOT_IMPLEMENTED,
                    "delegations for remote-backed projects are not implemented in Phase 1",
                ));
            }
            if !path_contains(&project.root_path, FsPath::new(&source_cwd)) {
                return Err(ApiError::bad_request(format!(
                    "delegation cwd `{source_cwd}` must stay inside project `{}`",
                    project.name
                )));
            }
        }

        let agent = request.agent.unwrap_or(parent_agent);
        validate_delegation_agent_admission(agent, mode, &requested_write_policy)?;
        // OpenCode model ingress: the generic delegation length check above
        // runs before `agent` is known, so it cannot apply the agent-specific
        // contract. Normalize here — the only point where both the requested
        // model and the resolved agent are in scope — so a delegation child
        // can never be created or persisted with a model string that
        // `create_session`, app defaults, and session settings would all
        // reject. Inherited parent models flow through the same gate.
        let model = match model {
            Some(model) if agent.supports_opencode_settings() => Some(
                normalize_opencode_model(&model)
                    .map_err(|err| ApiError::bad_request(err.to_string()))?,
            ),
            model => model,
        };
        let has_test_runtime_override = {
            #[cfg(test)]
            {
                agent
                    .acp_runtime()
                    .is_some_and(|acp_agent| self.has_test_acp_runtime_override(acp_agent))
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !has_test_runtime_override {
            self.validate_agent_session_setup_for_state(agent, &source_cwd)
                .map_err(ApiError::bad_request)?;
        }

        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_visible_session_index(&parent_session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            ensure_delegation_capacity(&inner, &parent_session_id, mode, &requested_write_policy)?;
            if delegation_depth_for_parent(&inner, &parent_session_id) >= MAX_DELEGATION_DEPTH {
                return Err(ApiError::conflict(format!(
                    "delegation nesting depth is limited to {MAX_DELEGATION_DEPTH}"
                )));
            }
        }

        let mut isolated_worktree_cleanup_guard: Option<IsolatedWorktreeCleanupGuard> = None;
        let (cwd, child_project_id, write_policy, base_revision) = match requested_write_policy {
            DelegationWritePolicy::ReadOnly => (
                source_cwd.clone(),
                parent_project_id.clone(),
                DelegationWritePolicy::ReadOnly,
                None,
            ),
            DelegationWritePolicy::SharedWorktree { .. } => unreachable!(
                "sharedWorktree policy should be rejected before workspace preparation"
            ),
            DelegationWritePolicy::IsolatedWorktree {
                owned_paths,
                worktree_path,
                base,
            } => {
                let prepared = prepare_isolated_delegation_worktree(
                    &source_cwd,
                    worktree_path.as_deref(),
                    &delegation_id,
                    (mode == DelegationMode::Worker).then_some(base.as_deref().unwrap_or("HEAD")),
                )?;
                isolated_worktree_cleanup_guard = Some(IsolatedWorktreeCleanupGuard::new(
                    FsPath::new(&prepared.source_repo_root),
                    FsPath::new(&prepared.worktree_root),
                ));
                (
                    prepared.child_cwd,
                    None,
                    DelegationWritePolicy::IsolatedWorktree {
                        owned_paths,
                        worktree_path: Some(prepared.worktree_root),
                        base,
                    },
                    prepared.base_revision,
                )
            }
        };
        self.invalidate_agent_readiness_cache();
        let _ = self.agent_readiness_snapshot();

        #[cfg(test)]
        if evaluation.is_some() {
            acceptance_test_before_attempt_install(false);
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let parent_index = inner
            .find_visible_session_index(&parent_session_id)
            .ok_or_else(ApiError::local_session_missing)?;
        if inner.sessions[parent_index]
            .engram
            .observation_delete_requested
        {
            return Err(ApiError::conflict(SOURCE_OBSERVATION_DELETE_RETAINED));
        }
        if inner.sessions[parent_index].session.project_id != parent_project_id {
            return Err(ApiError::conflict(
                "parent project changed during delegation commissioning",
            ));
        }
        ensure_delegation_capacity(&inner, &parent_session_id, mode, &write_policy)?;
        if delegation_depth_for_parent(&inner, &parent_session_id) >= MAX_DELEGATION_DEPTH {
            return Err(ApiError::conflict(format!(
                "delegation nesting depth is limited to {MAX_DELEGATION_DEPTH}"
            )));
        }
        // Same lock as the insert below: the store the brief was read from is
        // still the project's, and no other evaluator of the task is active.
        if let Some(seed) = evaluation.as_ref() {
            acceptance_evaluation_spawn_admission_locked(&inner, &parent_session_id, seed)?;
            if let Some(snapshot) = retired_snapshot {
                snapshot
                    .require_unchanged_locked(&inner)
                    .map_err(|refusal| refusal.into_api_error(&seed.work_ref))?;
            }
            if let Some(selection) = rejected_selection {
                selection.require_unchanged_locked(&inner, &seed.work_ref)?;
            }
        }
        let prompt = evaluation
            .as_ref()
            .filter(|s| s.reuse_identity.is_some())
            .map(|seed| {
                let key = if seed.mode == AcceptanceEvaluationMode::IndependentSession {
                    acceptance_evaluation_ordinal_key(&delegation_id, 1)
                } else {
                    delegation_id.clone()
                };
                acceptance_evaluation_attempt_prompt(prompt, &key, 1, None, seed)
            })
            .unwrap_or_else(|| prompt.to_owned());
        if prompt.len() > MAX_DELEGATION_PROMPT_BYTES {
            return Err(ApiError::bad_request(
                "host-authored evaluation brief is too large",
            ));
        }
        let now = stamp_now();
        let child_record = inner.create_session(
            agent,
            Some(title.clone()),
            cwd.clone(),
            child_project_id,
            model,
        );
        let child_session_id = child_record.session.id.clone();
        let child_index = inner
            .find_session_index(&child_session_id)
            .expect("just-created child session should be indexed");
        {
            let child_record = inner
                .session_mut_by_index(child_index)
                .expect("child session index should be valid");
            configure_delegation_child_prompt_settings(child_record, mode, &write_policy);
            child_record.session.parent_delegation_id = Some(delegation_id.clone());
        }
        let child_session =
            Self::wire_session_from_record(&self.server_instance_id, &inner.sessions[child_index]);
        let child_delta_session = Self::wire_session_summary_from_record(
            &self.server_instance_id,
            &inner.sessions[child_index],
        );
        // Identity is captured under the same lock that creates the actual
        // child and its delegation. It is not part of the request seed.
        let acceptance_evaluation = evaluation.map(|seed| {
            let identity = seed.reuse_identity.clone();
            let recovery = seed.evidence_recovery.clone();
            let ordinal_key =
                seed.mode == AcceptanceEvaluationMode::IndependentSession && identity.is_some();
            let mut target = seed.into_target(
                if ordinal_key {
                    acceptance_evaluation_ordinal_key(&delegation_id, 1)
                } else {
                    delegation_id.clone()
                },
                &parent_session_id,
            );
            target.attempt_history = identity.map(|identity| AcceptanceEvaluationAttemptHistory {
                schema_version: 1,
                parent_session_id: parent_session_id.clone(),
                child_session_id: child_session_id.clone(),
                cwd: cwd.clone(),
                identity,
                ordinal: 1,
                attempt_sequence: next_acceptance_attempt_sequence(&inner),
                evidence_recovery_enabled: recovery.is_some(),
                unfinished_evidence: None,
                requester_text_tainted: false,
                identity_refused: false,
                previous: Vec::new(),
                refusal: None,
                prepared_brief: None,
                citation_retry: None,
                refused_submissions: Vec::new(),
            });
            if let Some(manifest) = recovery {
                inner.acceptance_evidence_recovery.insert(
                    target.attempt_key.clone(),
                    Arc::new(Mutex::new(AcceptanceEvidenceRecovery::new(
                        manifest,
                        target.clone(),
                    ))),
                );
            }
            target
        });
        let record = DelegationRecord {
            original_project_id: parent_project_id.clone(),
            project_basis_recorded: true,
            id: delegation_id.clone(),
            parent_session_id,
            child_session_id: child_session_id.clone(),
            mode,
            status: DelegationStatus::Running,
            title,
            prompt,
            cwd,
            agent: child_session.agent,
            model: Some(child_session.model.clone()),
            write_policy,
            base_revision,
            created_at: now.clone(),
            started_at: Some(now),
            completed_at: None,
            result: None,
            submitted_review_result: None,
            post_submission_transport_error: None,
            review_result_recovery_probe_attempt: None,
            review_result_recovery_error: None,
            review_result_schema_version: None,
            queued_followup_prompt_id: None,
            review_result_submission_attempt: if mode == DelegationMode::Reviewer {
                1
            } else {
                0
            },
            acceptance_evaluation,
            attempt: DelegationAttemptState::default(),
        };
        let delegation_index = inner.delegations.len();
        inner.delegations.push(record.clone());
        inner.mark_delegation_mutated(delegation_index);
        inner.sync_running_read_only_delegation_index(delegation_index);
        let parent_card_delta = add_parent_delegation_card_locked(&mut inner, &record);
        // A failed save leaves the delegation in memory with unknown
        // durability. Name it, so a caller recovers it instead of spawning a
        // duplicate; its first turn is not started.
        let revision = self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!(
                "failed to persist delegation `{delegation_id}` (child session `{child_session_id}`); whether it survives is unknown and its first turn was not started. List delegations (termal_list_delegations) before spawning again: {err:#}"
            ))
        })?;
        if let Some(mut guard) = isolated_worktree_cleanup_guard.take() {
            guard.disarm();
        }
        self.publish_delta_locked(
            &inner,
            DeltaEvent::SessionCreated {
                revision,
                session_id: child_session.id.clone(),
                session: child_delta_session,
            },
        );
        if let Some(delta) = parent_card_delta {
            self.publish_parent_delegation_card_delta(&inner, revision, delta);
        }
        self.publish_delta_locked(
            &inner,
            DeltaEvent::DelegationCreated {
                revision,
                delegation: delegation_summary_from_record(&record),
            },
        );

        // Binding is external process I/O and must never run under the global
        // state mutex. It completes before the child's first synchronous turn
        // dispatch so that evaluate can use the persisted routing token.
        drop(inner);
        if let Some(target) = record
            .acceptance_evaluation
            .as_ref()
            .filter(|t| t.attempt_history.is_some())
        {
            if let Err(reason) = self.confirm_acceptance_evaluation_submission_durable(
                &AcceptanceEvaluationSubmitAuthority {
                    delegation_id: record.id.clone(),
                    target: target.clone(),
                },
                &record,
            ) {
                return Err(self.retire_unacknowledged_acceptance_evaluator(&record, &reason));
            }
        }

        #[cfg(test)]
        if record
            .prompt
            .contains(TEST_CANCEL_DELEGATION_BEFORE_START_PROMPT)
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_delegation_index(&record.id) {
                if let Some(delta) = mark_delegation_canceled_locked(
                    &mut inner,
                    index,
                    Some("test canceled delegation before child start".to_owned()),
                ) {
                    let revision = self.commit_locked(&mut inner).map_err(|err| {
                        ApiError::internal(format!(
                            "failed to persist test delegation cancelation: {err:#}"
                        ))
                    })?;
                    self.publish_delegation_lifecycle_delta(&inner, revision, delta);
                    drop(inner);
                }
            }
        }

        let runtime_prompt = build_delegation_prompt(&record);
        let delivery = match self.start_delegation_child_turn(
            &record.id,
            &record.child_session_id,
            runtime_prompt,
        ) {
            TurnDispatchDeliveryOutcome::Rejected(err) => {
                if err.status == StatusCode::CONFLICT
                    && err.message == DELEGATION_NO_LONGER_STARTABLE_MESSAGE
                {
                    return self.delegation_response_from_state(&record.id);
                }
                // The reason travels with the failure, so a refused start
                // says why rather than only that it failed.
                self.mark_delegation_failed_after_start_error(
                    &record.id,
                    &record.child_session_id,
                    &format!("child session failed to start: {}", err.message),
                )?;
                return self.delegation_response_from_state(&record.id);
            }
            delivery => delivery,
        };
        // The delegation is durable whatever happened to its first turn: a
        // held turn is reported with the delegation, never as an error that
        // would invite a duplicate spawn.
        self.delegation_response_after_turn(&record.id, delivery)
    }

    pub(crate) fn delegation_response_from_state(
        &self,
        delegation_id: &str,
    ) -> Result<DelegationResponse, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let delegation = inner
            .find_delegation_index(delegation_id)
            .and_then(|index| inner.delegations.get(index))
            .map(|record| delegation_record_for_client_in_state(&inner, record))
            .ok_or_else(|| ApiError::not_found("delegation not found"))?;
        let child_session = inner
            .find_session_index(&delegation.child_session_id)
            .and_then(|index| inner.sessions.get(index))
            .map(|record| Self::wire_session_from_record(&self.server_instance_id, record))
            .ok_or_else(|| ApiError::not_found("delegation child session not found"))?;
        Ok(DelegationResponse {
            revision: inner.revision,
            delegation,
            child_session,
            first_turn: None,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn get_delegation(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
    ) -> Result<DelegationStatusResponse, ApiError> {
        let child_session_id = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            inner.delegations[index].child_session_id.clone()
        };
        self.recover_durable_delegation_review_submission(&child_session_id)?;
        let (revision, delegation, lifecycle_delta, detached_child, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            let lifecycle_delta = refresh_delegation_from_child_locked(&mut inner, index);
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
            // Status/result reads are active freshness checks: they may observe
            // terminal child output and queue a matching wait's resume prompt.
            // Keep the wait refresh scoped to the requested delegation so
            // unrelated waits are not consumed by opportunistic polling.
            let wait_refresh =
                refresh_delegation_waits_for_delegation_locked(&mut inner, delegation_id);
            let revision = if lifecycle_delta.is_some()
                || detached_child.did_mutate()
                || wait_refresh.did_mutate()
            {
                self.commit_locked(&mut inner).map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist delegation status refresh: {err:#}"
                    ))
                })?
            } else {
                inner.revision
            };
            let delegation =
                delegation_record_for_client_in_state(&inner, &inner.delegations[index]);
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                lifecycle_delta.as_ref(),
                &detached_child,
                &wait_refresh,
            );
            (
                revision,
                delegation,
                lifecycle_delta,
                detached_child,
                wait_refresh,
            )
        };
        self.publish_delegation_refresh_side_effects(
            revision,
            lifecycle_delta,
            detached_child,
            wait_refresh,
        );
        Ok(DelegationStatusResponse {
            revision,
            delegation,
            turn: None,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    /// Lists only delegations owned by one visible parent session.
    ///
    /// Each status read uses the same active freshness path as
    /// `get_delegation`, so a parent recovering ids after context compaction
    /// also sees children that became terminal since its last state snapshot.
    pub(crate) fn list_delegations(
        &self,
        parent_session_id: &str,
    ) -> Result<DelegationListResponse, ApiError> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()?;
        let parent_session_id = normalize_optional_identifier(Some(parent_session_id))
            .ok_or_else(|| ApiError::not_found("session not found"))?
            .to_owned();
        let (mut revision, delegation_ids) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner
                .find_visible_session_index(&parent_session_id)
                .is_none()
            {
                return Err(ApiError::not_found("session not found"));
            }
            (
                inner.revision,
                inner
                    .delegations
                    .iter()
                    .filter(|record| record.parent_session_id == parent_session_id)
                    .map(|record| record.id.clone())
                    .collect::<Vec<_>>(),
            )
        };

        let mut delegations = Vec::with_capacity(delegation_ids.len());
        for delegation_id in delegation_ids {
            let response = self.get_delegation(&parent_session_id, &delegation_id)?;
            revision = revision.max(response.revision);
            delegations.push(delegation_summary_from_record(&response.delegation));
        }
        Ok(DelegationListResponse {
            revision,
            delegations,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn get_delegation_result(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
    ) -> Result<DelegationResultResponse, ApiError> {
        let child_session_id = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            inner.delegations[index].child_session_id.clone()
        };
        self.recover_durable_delegation_review_submission(&child_session_id)?;
        let (
            revision,
            result,
            acceptance_evaluation,
            submission_attempt,
            lifecycle_delta,
            detached_child,
            wait_refresh,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            let lifecycle_delta = refresh_delegation_from_child_locked(&mut inner, index);
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
            // Result polling has the same refresh contract as status polling,
            // even when the result remains unavailable and the endpoint returns
            // 409 after publishing any observed side effects.
            let wait_refresh =
                refresh_delegation_waits_for_delegation_locked(&mut inner, delegation_id);
            let revision = if lifecycle_delta.is_some()
                || detached_child.did_mutate()
                || wait_refresh.did_mutate()
            {
                self.commit_locked(&mut inner).map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist delegation result refresh: {err:#}"
                    ))
                })?
            } else {
                inner.revision
            };
            let record = &inner.delegations[index];
            let result = delegation_result_for_record_in_state(&inner, record)
                .map(std::borrow::Cow::into_owned);
            let acceptance_evaluation = inner.delegations[index]
                .acceptance_evaluation
                .as_ref()
                .map(DelegationAcceptanceEvaluation::client_view);
            let submission_attempt = (record.mode == DelegationMode::Reviewer)
                .then_some(record.review_result_submission_attempt);
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                lifecycle_delta.as_ref(),
                &detached_child,
                &wait_refresh,
            );
            (
                revision,
                result,
                acceptance_evaluation,
                submission_attempt,
                lifecycle_delta,
                detached_child,
                wait_refresh,
            )
        };
        self.publish_delegation_refresh_side_effects(
            revision,
            lifecycle_delta,
            detached_child,
            wait_refresh,
        );
        let result =
            result.ok_or_else(|| ApiError::conflict("delegation result is not available yet"))?;
        let (retained_review_attempts, retained_review_attempts_error) =
            match self.retained_review_attempt_identities(parent_session_id, delegation_id) {
                Ok(identities) => (identities, None),
                Err(error) => (Vec::new(), Some(error.message)),
            };
        Ok(DelegationResultResponse {
            retained_review_attempts,
            retained_review_attempts_error,
            review_attempt_state: None,
            revision,
            result,
            acceptance_evaluation,
            submission_attempt,
            result_id: None,
            review_attempt_provenance: None,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn get_delegation_result_output(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
        offset_bytes: usize,
        limit_bytes: usize,
    ) -> Result<DelegationResultOutputResponse, ApiError> {
        validate_delegation_result_output_page(limit_bytes)?;

        let child_session_id = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            inner.delegations[index].child_session_id.clone()
        };
        self.recover_durable_delegation_review_submission(&child_session_id)?;

        // Refresh while the result is unavailable. Terminal results are
        // immutable: reviewer truth comes from the validated mailbox payload,
        // while non-reviewer results are captured when their turn settles.
        // This remains independent of the requested offset so callers may
        // begin at any valid UTF-8 boundary.
        let needs_result_refresh = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            let delegation = &inner.delegations[index];
            !delegation_is_terminal(delegation.status) || delegation.result.is_none()
        };
        if needs_result_refresh {
            self.get_delegation_result(parent_session_id, delegation_id)?;
        }
        // A Worker result whose attempt attribution was unavailable is always
        // summary-only; serve its persisted summary directly without hydrating
        // or validating a cold child transcript window.
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            let delegation = &inner.delegations[index];
            if !delegation_is_terminal(delegation.status) || delegation.result.is_none() {
                return Err(ApiError::conflict("delegation result is not available yet"));
            }
            if delegation_result_output_is_summary_only(delegation) {
                let summary = delegation
                    .result
                    .as_ref()
                    .expect("terminal delegation result checked above")
                    .summary
                    .as_str();
                let page = delegation_result_output_page(summary, offset_bytes, limit_bytes)?;
                return Ok(DelegationResultOutputResponse {
                    review_attempt_state: None,
                    revision: inner.revision,
                    delegation_id: delegation_id.to_owned(),
                    child_session_id: delegation.child_session_id.clone(),
                    submission_attempt: None,
                    result_id: None,
                    output: page.output,
                    offset_bytes,
                    next_offset_bytes: page.next_offset_bytes,
                    total_bytes: summary.len(),
                    complete: page.next_offset_bytes.is_none(),
                    summary_fallback: true,
                    server_instance_id: self.server_instance_id.clone(),
                });
            }
        }
        // A finished child's transcript may not be resident: read the window
        // its output comes from off-lock, then use it only for the same
        // record version.
        let mut window_reads = 0;
        let (revision, child_session_id, page, total_bytes, summary_fallback) = loop {
            let cold_child_window = self.read_cold_session_window(&child_session_id)?;
            #[cfg(test)]
            TEST_RESULT_OUTPUT_AFTER_WINDOW_CHECK.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            let delegation = &inner.delegations[index];
            if !delegation_is_terminal(delegation.status) || delegation.result.is_none() {
                return Err(ApiError::conflict("delegation result is not available yet"));
            }
            let summary_only_output = delegation_result_output_is_summary_only(delegation);
            let child = inner
                .find_session_index(&delegation.child_session_id)
                .and_then(|child_index| inner.sessions.get(child_index));
            // A persistence pass may have trimmed the child after its window
            // was checked, without moving its stamp: read the window again.
            if !summary_only_output
                && cold_child_window.is_none()
                && child.is_some_and(|child| {
                    child.is_local_session()
                        && child.session.messages.len()
                            < SESSION_IN_MEMORY_MESSAGE_LIMIT
                                .min(session_message_count(child) as usize)
                })
            {
                window_reads += 1;
                if window_reads < 3 {
                    continue;
                }
                return Err(ApiError::conflict(
                    "the delegation child's transcript kept moving while its output was read; retry",
                ));
            }
            let cold_session = match (child, &cold_child_window) {
                (Some(child), Some(window)) if !summary_only_output => {
                    if child.mutation_stamp != window.session_mutation_stamp {
                        return Err(ApiError::conflict(
                            "the delegation child changed while its output was read; retry",
                        ));
                    }
                    let mut session = child.session.clone();
                    session.messages = window.messages.clone().into();
                    Some(session)
                }
                _ => None,
            };
            let transcript_output = if summary_only_output {
                None
            } else {
                cold_session
                    .as_ref()
                    .or(child.map(|child| &child.session))
                    .and_then(|session| {
                        delegation_child_authoritative_output_for_delegation(session, delegation)
                    })
            };
            let (output, summary_fallback) = match transcript_output {
                Some(output) => (output, false),
                None => (
                    delegation
                        .result
                        .as_ref()
                        .expect("terminal delegation result checked above")
                        .summary
                        .as_str(),
                    true,
                ),
            };
            let page = delegation_result_output_page(output, offset_bytes, limit_bytes)?;
            break (
                // The output page and its revision must describe the same
                // locked snapshot. A lifecycle refresh may have returned an
                // earlier revision before another state commit acquired this
                // final lock.
                inner.revision,
                delegation.child_session_id.clone(),
                page,
                output.len(),
                summary_fallback,
            );
        };

        Ok(DelegationResultOutputResponse {
            review_attempt_state: None,
            revision,
            delegation_id: delegation_id.to_owned(),
            child_session_id,
            submission_attempt: None,
            result_id: None,
            output: page.output,
            offset_bytes,
            next_offset_bytes: page.next_offset_bytes,
            total_bytes,
            complete: page.next_offset_bytes.is_none(),
            summary_fallback,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn create_delegation_wait(
        &self,
        parent_session_id: &str,
        request: CreateDelegationWaitRequest,
    ) -> Result<DelegationWaitResponse, ApiError> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()?;
        let parent_session_id = normalize_optional_identifier(Some(parent_session_id))
            .ok_or_else(|| ApiError::bad_request("parent session id is required"))?
            .to_owned();
        let delegation_ids = normalize_delegation_wait_ids(request.delegation_ids)?;
        let title = request.title.as_deref().and_then(non_empty_trimmed);
        if title
            .as_ref()
            .is_some_and(|value| value.chars().count() > MAX_DELEGATION_TITLE_CHARS)
        {
            return Err(ApiError::bad_request(format!(
                "delegation wait title must be at most {MAX_DELEGATION_TITLE_CHARS} characters"
            )));
        }
        let wait_id = format!("delegation-wait-{}", Uuid::new_v4());
        let wait = DelegationWaitRecord {
            id: wait_id.clone(),
            parent_session_id: parent_session_id.clone(),
            delegation_ids,
            mode: request.mode,
            created_at: stamp_now(),
            title,
        };

        let created_revision = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            validate_delegation_wait_parent_locked(&inner, &parent_session_id)?;
            validate_delegation_wait_targets_locked(&inner, &wait)?;
            inner.delegation_waits.push(wait.clone());
            let created_revision = self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist delegation wait: {err:#}"))
            })?;
            self.publish_delegation_wait_created(&inner, created_revision, wait.clone());
            created_revision
        };

        let (revision, wait_queue_result, refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let refresh = refresh_delegation_waits_locked(&mut inner);
            if refresh.did_mutate() {
                let revision = self.commit_locked(&mut inner).map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist delegation wait refresh: {err:#}"
                    ))
                })?;
                self.publish_delegation_wait_consumed_deltas(
                    &inner,
                    revision,
                    &refresh.consumed_waits,
                );
                (revision, refresh.queue_result_for_wait(&wait_id), refresh)
            } else {
                (
                    created_revision,
                    DelegationWaitQueueResult::default(),
                    refresh,
                )
            }
        };
        let resume_prompt_queued = wait_queue_result.prompt_queued;
        let resume_dispatch_requested = wait_queue_result.dispatch_requested;
        self.dispatch_delegation_wait_resumes(revision, refresh.dispatch_parents.clone());

        Ok(DelegationWaitResponse {
            revision,
            wait,
            resume_prompt_queued,
            resume_dispatch_requested,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn cancel_delegation(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
    ) -> Result<DelegationStatusResponse, ApiError> {
        let child_session_id = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            inner.delegations[index].child_session_id.clone()
        };
        self.recover_durable_delegation_review_submission(&child_session_id)?;
        let (child_session_id, cancel_reason, review_submission_check) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            if delegation_is_terminal(inner.delegations[index].status) {
                if let Some(reservation) =
                    inner.delegation_followup_admissions.get_mut(delegation_id)
                {
                    // Cancel the not-yet-admitted follow-up, not its historical
                    // result. Keep its owner until any restore is compensated.
                    reservation.canceled = true;
                }
            }
            let lifecycle_delta = refresh_delegation_from_child_locked(&mut inner, index);
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
            let wait_refresh = refresh_delegation_waits_locked(&mut inner);
            let revision = if lifecycle_delta.is_some()
                || detached_child.did_mutate()
                || wait_refresh.did_mutate()
            {
                self.commit_locked(&mut inner).map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist delegation status before cancel: {err:#}"
                    ))
                })?
            } else {
                inner.revision
            };
            let delegation = &inner.delegations[index];
            if delegation_is_terminal(delegation.status) {
                let response = DelegationStatusResponse {
                    revision,
                    delegation: delegation_record_for_client_in_state(&inner, delegation),
                    turn: None,
                    server_instance_id: self.server_instance_id.clone(),
                };
                self.enqueue_delegation_refresh_locked(
                    &inner,
                    revision,
                    lifecycle_delta.as_ref(),
                    &detached_child,
                    &wait_refresh,
                );
                drop(inner);
                self.publish_delegation_refresh_side_effects(
                    revision,
                    lifecycle_delta,
                    detached_child,
                    wait_refresh,
                );
                return Ok(response);
            }
            let child_session_id = delegation.child_session_id.clone();
            let cancel_reason = delegation_child_cancel_reason_locked(&inner, &child_session_id);
            let review_submission_check = (delegation.mode == DelegationMode::Reviewer
                && delegation.review_result_submission_attempt > 0)
                .then_some(delegation.review_result_submission_attempt);
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                lifecycle_delta.as_ref(),
                &detached_child,
                &wait_refresh,
            );
            drop(inner);
            self.publish_delegation_refresh_side_effects(
                revision,
                lifecycle_delta,
                detached_child,
                wait_refresh,
            );
            (child_session_id, cancel_reason, review_submission_check)
        };

        let stop_conflicted = match self.stop_session_with_options(
            &child_session_id,
            StopSessionOptions {
                dispatch_queued_prompts_on_success: false,
                pause_automatic_resumes_on_success: false,
                orchestrator_stop_instance_id: None,
            },
        ) {
            Ok(_) => false,
            Err(err)
                if err.status == StatusCode::CONFLICT || err.status == StatusCode::NOT_FOUND =>
            {
                true
            }
            Err(err) => return Err(err),
        };

        let durable_submission_present = match review_submission_check {
            Some(attempt) => {
                self.durable_review_submission_present(&child_session_id, delegation_id, attempt)
            }
            None => false,
        };

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
        let submission_in_flight = inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation_id.to_owned(),
                inner.delegations[index].review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
        let submission_present = durable_submission_present || submission_in_flight;
        // Capture ownership before cancellation clears the queued-attempt
        // marker. Generic terminal reads must not undo manual Unarchive.
        let canceling_unstarted_followup =
            delegation_followup_awaits_first_turn(&inner, &inner.delegations[index]);
        let lifecycle_delta = if stop_conflicted {
            let refreshed_delta = refresh_delegation_from_child_locked(&mut inner, index);
            if delegation_is_terminal(inner.delegations[index].status) {
                refreshed_delta
            } else {
                mark_delegation_canceled_with_options_and_submission_locked(
                    &mut inner,
                    index,
                    cancel_reason,
                    canceling_unstarted_followup,
                    submission_present,
                )
            }
        } else {
            mark_delegation_canceled_with_options_and_submission_locked(
                &mut inner,
                index,
                cancel_reason,
                canceling_unstarted_followup,
                submission_present,
            )
        };
        let mut detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
        if canceling_unstarted_followup {
            retain_followup_archive_compensation_locked(&mut inner, index, &mut detached_child);
        }
        let wait_refresh = refresh_delegation_waits_locked(&mut inner);
        let revision = if lifecycle_delta.is_some()
            || detached_child.did_mutate()
            || wait_refresh.did_mutate()
        {
            self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist delegation cancelation: {err:#}"))
            })?
        } else {
            inner.revision
        };
        let delegation = delegation_record_for_client_in_state(&inner, &inner.delegations[index]);
        self.enqueue_delegation_refresh_locked(
            &inner,
            revision,
            lifecycle_delta.as_ref(),
            &detached_child,
            &wait_refresh,
        );
        drop(inner);
        self.publish_delegation_refresh_side_effects(
            revision,
            lifecycle_delta,
            detached_child,
            wait_refresh,
        );
        Ok(DelegationStatusResponse {
            revision,
            delegation,
            turn: None,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    /// Delivers a follow-up prompt to a COMPLETED delegation's child, resuming it.
    ///
    /// On completion the child was detached (runtime dropped) but its record,
    /// transcript, and external session/thread id survive, so delivering a prompt
    /// respawns + resumes it (Claude `--resume`, Codex `thread/resume`) and dispatches a
    /// new turn. Fails if the delegation is still running (the caller must wait first) or
    /// if the child session was removed (unresumable). Re-arms the delegation terminal ->
    /// running so the parent can wait on it again for the follow-up result.
    pub(crate) fn followup_delegation(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
        message: String,
    ) -> Result<DelegationStatusResponse, ApiError> {
        self.followup_delegation_request(
            parent_session_id,
            delegation_id,
            SendMessageRequest {
                text: message,
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
    }

    pub(crate) fn followup_delegation_request(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
        request: SendMessageRequest,
    ) -> Result<DelegationStatusResponse, ApiError> {
        let _acceptance_guard =
            self.reserve_requester_acceptance_followup(parent_session_id, delegation_id, &request)?;
        self.followup_delegation_request_with_origin(
            parent_session_id,
            delegation_id,
            request,
            false,
        )
    }

    pub(crate) fn followup_delegation_request_with_origin(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
        request: SendMessageRequest,
        host_acceptance_attempt: bool,
    ) -> Result<DelegationStatusResponse, ApiError> {
        self.followup_delegation_request_with_prompt_origin(
            parent_session_id,
            delegation_id,
            request,
            host_acceptance_attempt,
            false,
        )
    }

    pub(crate) fn followup_human_delegation_request(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
        request: SendMessageRequest,
    ) -> Result<DelegationStatusResponse, ApiError> {
        let _acceptance =
            self.reserve_requester_acceptance_followup(parent_session_id, delegation_id, &request)?;
        self.followup_delegation_request_with_prompt_origin(
            parent_session_id,
            delegation_id,
            request,
            false,
            true,
        )
    }

    fn followup_delegation_request_with_prompt_origin(
        &self,
        parent_session_id: &str,
        delegation_id: &str,
        request: SendMessageRequest,
        host_acceptance_attempt: bool,
        human: bool,
    ) -> Result<DelegationStatusResponse, ApiError> {
        // Reject malformed payloads before recovery/re-arm can clear a review.
        parse_prompt_image_attachments(&request.attachments)?;
        if request.text.trim().is_empty() && request.attachments.is_empty() {
            return Err(ApiError::bad_request("follow-up message cannot be empty"));
        }

        let checked_worktree = self.check_followup_worktree(parent_session_id, delegation_id)?;
        let (child_session_id, _codex_admission) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            let child = inner.delegations[index].child_session_id.clone();
            confirm_followup_worktree_locked(&inner, index, checked_worktree.as_deref())?;
            validate_delegation_followup_child_locked(
                &inner,
                &child,
                !request.attachments.is_empty(),
            )?;
            // A local Codex child's follow-up may run provider preflight, such
            // as archive recovery, before its start. Both need the Codex account
            // to admit work, and the launch admission held until the start keeps
            // any account action from beginning in between.
            let admission = match inner
                .find_session_index(&child)
                .map(|child_index| &inner.sessions[child_index])
            {
                Some(record)
                    if record.session.agent == Agent::Codex && record.is_local_session() =>
                {
                    Some(
                        self.codex_account
                            .admit_launch()
                            .map_err(|error| ApiError::conflict(error.to_string()))?,
                    )
                }
                _ => None,
            };
            (child, admission)
        };
        self.recover_durable_delegation_review_submission(&child_session_id)?;
        // A finished child may keep no resident transcript. Review capture,
        // the previous prompt anchor and worker handoff read the same window
        // as before, so make it resident before anything reads it.
        let _cold_window_pin = self.hydrate_cold_session_window(&child_session_id)?;
        // Re-arming the delegation rewrites its card in the parent, which may
        // be a finished child with no resident transcript itself.
        let _parent_window_pin = self.hydrate_cold_session_window(parent_session_id)?;

        // Complete post-commit release before re-arming; while waiting, status
        // readers must still see the previous terminal result, not an idle
        // Running child whose old transcript could be completed a second time.
        // Keep the thread archived until reservation succeeds; dispatch owns
        // restoration so a rejected Phase 1 cannot leak a restored child.
        let previous = self.get_delegation(parent_session_id, delegation_id)?;
        let review_storage_enabled = self.review_attempt_storage_enabled();
        let retained_review = if review_storage_enabled
            && previous.delegation.mode == DelegationMode::Reviewer
            && matches!(
                previous.delegation.status,
                DelegationStatus::Completed | DelegationStatus::Failed
            ) {
            if previous.delegation.review_result_submission_attempt >= MAX_RETAINED_REVIEW_ATTEMPTS
            {
                return Err(ApiError::conflict(
                    "review retention capacity is exhausted; use a new delegation before another attempt",
                ));
            }
            Some(
                self.retain_review_attempt(
                    parent_session_id,
                    delegation_id,
                    previous.delegation.review_result_submission_attempt,
                )?
                .0,
            )
        } else {
            None
        };
        let review_capture_reservation = retained_review
            .as_ref()
            .map(|snapshot| self.reserve_next_review_capture(snapshot))
            .transpose()?;
        #[cfg(test)]
        if let Some(hook) =
            TEST_REVIEW_BEFORE_FOLLOWUP_RESERVATION.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        if matches!(
            previous.delegation.status,
            DelegationStatus::Completed | DelegationStatus::Failed
        ) {
            self.prepare_codex_child_rearm(&child_session_id)?;
        }
        // The worktree is checked again just before the lock that admits the
        // follow-up, off that lock; under it, only that it is unchanged.
        let worktree_check = self.check_followup_worktree(parent_session_id, delegation_id);

        // Phase 1 (atomic): reserve one resumable terminal attempt. Concurrent
        // follow-ups cannot share this reservation; ordinary dispatch cannot
        // bypass the terminal-state gate. Re-arm is deferred to prompt admission.
        let mut admission = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                find_parent_delegation_index_locked(&inner, parent_session_id, delegation_id)?;
            validate_delegation_followup_child_locked(
                &inner,
                &inner.delegations[index].child_session_id,
                !request.attachments.is_empty(),
            )?;
            let refresh_delta = refresh_delegation_from_child_locked(&mut inner, index);
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);

            let status = inner.delegations[index].status;
            let child_session_id = inner.delegations[index].child_session_id.clone();
            let child_present = inner.find_session_index(&child_session_id).is_some();
            // Only completed/failed delegations are resumable. Canceled is terminal but a
            // deliberate teardown — re-arming it would silently undo the cancellation.
            let custody_required = review_storage_enabled
                && inner.delegations[index].mode == DelegationMode::Reviewer
                && matches!(
                    status,
                    DelegationStatus::Completed | DelegationStatus::Failed
                );
            let gate_error = if custody_required
                && (retained_review.is_none() || review_capture_reservation.is_none())
            {
                Some(ApiError::conflict(
                    "review became terminal before reservation and requires retained custody; retry the unchanged follow-up after retaining its terminal result",
                ))
            } else if custody_required
                && inner.delegations[index].review_result_submission_attempt
                    >= MAX_RETAINED_REVIEW_ATTEMPTS
            {
                Some(ApiError::conflict(
                    "review retention capacity is exhausted; use a new delegation before another attempt",
                ))
            } else if retained_review
                .as_ref()
                .is_some_and(|saved| !review_snapshot_matches_inner(&inner, saved))
            {
                Some(ApiError::conflict(
                    "review terminal attempt changed after retention; no follow-up was admitted",
                ))
            } else if let Some(error) = match worktree_check {
                Ok(checked) => {
                    confirm_followup_worktree_locked(&inner, index, checked.as_deref()).err()
                }
                Err(error) => Some(error),
            } {
                Some(error)
            } else if inner
                .delegation_followup_admissions
                .contains_key(delegation_id)
            {
                Some(ApiError::conflict(
                    "delegation follow-up admission is already in progress",
                ))
            } else if let Some(hold) = delegation_current_hold(&inner.delegations[index]) {
                // Waiting would not help: a held child needs its hold acted on.
                Some(ApiError::conflict(format!(
                    "delegation is held ({}), not finished; act on the hold first (supported actions: {}: termal_resume_session / termal_cancel_session)",
                    delegation_hold_reason_label(hold.reason),
                    delegation_hold_actions_label(&hold.actions),
                )))
            } else if !delegation_is_terminal(status) {
                Some(ApiError::conflict(
                    "delegation is still running; wait for it to complete (termal_resume_after_delegations) before following up",
                ))
            } else if !matches!(
                status,
                DelegationStatus::Completed | DelegationStatus::Failed
            ) {
                Some(ApiError::conflict(
                    "delegation was canceled and cannot be resumed",
                ))
            } else if !child_present {
                Some(ApiError::conflict(
                    "delegation child session no longer exists and cannot be resumed",
                ))
            } else {
                // Early answer only: prompt admission repeats this under the
                // lock that rearms, where a concurrent request cannot pass it.
                acceptance_evaluation_followup_admission_with_origin_locked(
                    &inner,
                    &inner.delegations[index],
                    host_acceptance_attempt,
                )
                .err()
            };

            if let Some(gate_error) = gate_error {
                let wait_refresh = refresh_delegation_waits_locked(&mut inner);
                let revision = if refresh_delta.is_some()
                    || detached_child.did_mutate()
                    || wait_refresh.did_mutate()
                {
                    self.commit_locked(&mut inner).map_err(|err| {
                        ApiError::internal(format!(
                            "failed to persist delegation status before follow-up: {err:#}"
                        ))
                    })?
                } else {
                    inner.revision
                };
                self.enqueue_delegation_refresh_locked(
                    &inner,
                    revision,
                    refresh_delta.as_ref(),
                    &detached_child,
                    &wait_refresh,
                );
                drop(inner);
                self.publish_delegation_refresh_side_effects(
                    revision,
                    refresh_delta,
                    detached_child,
                    wait_refresh,
                );
                return Err(gate_error);
            }

            // Reserve without clearing the previous attempt. Restoration can block
            // or fail; polling must continue to see the exact terminal record.
            let previous = inner.delegations[index].clone();
            let last_prompt = delegation_last_user_prompt_id_locked(&inner, &child_session_id);
            let restore_candidate = inner
                .find_session_index(&child_session_id)
                .is_some_and(|index| codex_followup_may_restore_record(&inner.sessions[index]));
            let mut reservation = FollowupAdmissionReservation::new(last_prompt);
            let reservation_id = reservation.reservation_id;
            reservation.host_acceptance_attempt = host_acceptance_attempt;
            reservation.review_custody = retained_review.clone();
            reservation.review_capture_reservation = review_capture_reservation.clone();
            reservation.review_custody_required = custody_required;
            inner
                .delegation_followup_admissions
                .insert(delegation_id.to_owned(), reservation);
            let wait_refresh = refresh_delegation_waits_locked(&mut inner);
            let revision = if refresh_delta.is_some()
                || detached_child.did_mutate()
                || wait_refresh.did_mutate()
            {
                match self.commit_locked(&mut inner) {
                    Ok(revision) => revision,
                    Err(err) => {
                        inner.delegation_followup_admissions.remove(delegation_id);
                        return Err(ApiError::internal(format!(
                            "failed to persist delegation follow-up: {err:#}"
                        )));
                    }
                }
            } else {
                inner.revision
            };
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                refresh_delta.as_ref(),
                &detached_child,
                &wait_refresh,
            );
            drop(inner);
            let admission = DelegationFollowupAdmission {
                state: self.clone(),
                reservation_id,
                previous,
                restore_candidate,
                released: false,
            };
            self.publish_delegation_refresh_side_effects(
                revision,
                refresh_delta,
                detached_child,
                wait_refresh,
            );
            admission
        };

        // Phase 2: restore off-lock, then start/queue and re-arm under one state
        // lock. A rejected start never clears the previous terminal attempt.
        let request = worker_followup_request(request, &admission.previous);
        let mut accepted_prompt_id = None;
        let started = if human {
            self.dispatch_human_turn_with_followup(
                &child_session_id,
                request,
                Some(&admission.previous),
                &mut accepted_prompt_id,
            )
        } else {
            self.dispatch_turn_with_followup(&child_session_id, request, Some(&admission.previous))
        };
        let dispatch = match started {
            Ok(dispatch) => dispatch,
            Err(mut error) => {
                admission.fail_queued_start(&error.message);
                match admission.rollback_before_prompt() {
                    Ok(true) => error
                        .message
                        .push_str("; archive compensation scheduled; cleanup may still be pending"),
                    Ok(false) => {}
                    Err(cleanup_error) => error
                        .message
                        .push_str(&format!("; {}", cleanup_error.message)),
                }
                if let Err(wait_error) = admission.release() {
                    error.message.push_str(&format!(
                        "; failed to refresh follow-up waits: {wait_error:#}"
                    ));
                }
                return Err(error);
            }
        };
        let mut delivery = match dispatch {
            DispatchTurnResult::Dispatched(dispatch)
            | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                deliver_turn_dispatch(self, dispatch)
            }
            DispatchTurnResult::Queued => TurnDispatchDeliveryOutcome::Held { error: None },
        };
        let released = admission.release();
        if let Some(prompt_id) = accepted_prompt_id.as_deref() {
            if let TurnDispatchDeliveryOutcome::Rejected(error) = delivery {
                self.retain_accepted_human_start_failure(
                    &child_session_id,
                    prompt_id,
                    &error.message,
                );
                delivery = TurnDispatchDeliveryOutcome::Held { error: Some(error) };
            }
            if let Err(error) = released {
                let error =
                    ApiError::internal(format!("failed to refresh follow-up waits: {error:#}"));
                self.retain_accepted_human_start_failure(
                    &child_session_id,
                    prompt_id,
                    &error.message,
                );
                delivery = TurnDispatchDeliveryOutcome::Held { error: Some(error) };
            }
            drop(admission);
            return self.delegation_status_after_followup_turn(
                parent_session_id,
                delegation_id,
                delivery,
            );
        }
        if let TurnDispatchDeliveryOutcome::Rejected(mut error) = delivery {
            if let Err(wait_error) = released {
                error.message.push_str(&format!(
                    "; failed to refresh follow-up waits: {wait_error:#}"
                ));
            }
            return Err(error);
        }
        released.map_err(|error| {
            ApiError::internal(format!("failed to refresh follow-up waits: {error:#}"))
        })?;
        drop(admission);
        // The admission's snapshot predates delivery; report the delegation as
        // it stands now, with how its turn was left and any hold.
        self.delegation_status_after_followup_turn(parent_session_id, delegation_id, delivery)
    }

    pub(crate) fn refresh_delegation_for_child_session(
        &self,
        child_session_id: &str,
    ) -> Result<()> {
        self.recover_durable_delegation_review_submission(child_session_id)
            .map_err(|err| anyhow!(err.message))?;
        let (revision, lifecycle_delta, detached_child, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.indexed_delegation_for_child(child_session_id) else {
                return Ok(());
            };
            let Some(lifecycle_delta) = refresh_delegation_from_child_locked(&mut inner, index)
            else {
                return Ok(());
            };
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
            let delegation_id = inner.delegations[index].id.clone();
            let mut affected_sessions = BTreeSet::from([
                child_session_id.to_owned(),
                inner.delegations[index].parent_session_id.clone(),
            ]);
            let wait_refresh =
                refresh_delegation_waits_for_delegation_locked(&mut inner, &delegation_id);
            affected_sessions.extend(
                wait_refresh
                    .consumed_waits
                    .iter()
                    .map(|consumed| consumed.wait.parent_session_id.clone()),
            );
            let revision = self.commit_delegation_refresh_locked(&mut inner, &affected_sessions)?;
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                Some(&lifecycle_delta),
                &detached_child,
                &wait_refresh,
            );
            (revision, lifecycle_delta, detached_child, wait_refresh)
        };
        self.publish_delegation_refresh_side_effects(
            revision,
            Some(lifecycle_delta),
            detached_child,
            wait_refresh,
        );
        Ok(())
    }

    pub(crate) fn enqueue_delegation_refresh_locked(
        &self,
        inner: &StateInner,
        revision: u64,
        lifecycle_delta: Option<&DelegationLifecycleDelta>,
        detached_child: &DetachedDelegationChildRuntime,
        wait_refresh: &DelegationWaitRefresh,
    ) {
        for delta in &detached_child.transcript_deltas {
            self.publish_delegation_child_transcript_delta(inner, revision, delta.clone());
        }
        if let Some(delta) = lifecycle_delta {
            self.publish_delegation_lifecycle_delta(inner, revision, delta.clone());
        }
        if wait_refresh.did_mutate() {
            self.publish_delegation_wait_consumed_deltas(
                inner,
                revision,
                &wait_refresh.consumed_waits,
            );
        }
    }

    // Runtime cleanup and provider delivery deliberately happen after the
    // locked caller has enqueued every event for its committed revision.
    pub(crate) fn publish_delegation_refresh_side_effects(
        &self,
        revision: u64,
        lifecycle_delta: Option<DelegationLifecycleDelta>,
        mut detached_child: DetachedDelegationChildRuntime,
        wait_refresh: DelegationWaitRefresh,
    ) {
        if let Some(release) = detached_child.codex_release.take() {
            release.start(self);
        }
        if let Some(session_id) = detached_child.codex_compensation_session.take() {
            if let Err(error) = self.rearchive_undispatched_codex_child(&session_id) {
                eprintln!(
                    "delegation archive compensation retained for retry: {}",
                    error.message
                );
            }
        }
        let lifecycle_reason = delegation_lifecycle_trace_reason(lifecycle_delta.as_ref());
        let canceled_child_cleanup = matches!(
            &lifecycle_delta,
            Some(DelegationLifecycleDelta::Canceled { .. })
        );
        let transcript_delta_count = detached_child.transcript_deltas.len().to_string();
        let wait_refresh_reason = if wait_refresh.did_mutate() {
            "wait_refresh"
        } else {
            "no_wait_refresh"
        };
        trace_shared_codex_event(
            "delegation_side_effects_start",
            "delegation/side_effects",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(lifecycle_reason),
        );
        if let Some(runtime) = detached_child.runtime {
            let cleanup_session_id =
                killable_runtime_shared_codex_session_id(&runtime).map(str::to_owned);
            let cleanup_reason = if canceled_child_cleanup {
                "canceled_interrupt"
            } else {
                "terminal_detach"
            };
            trace_shared_codex_event(
                "delegation_runtime_cleanup_start",
                "delegation/runtime_cleanup",
                cleanup_session_id.as_deref(),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(cleanup_reason),
            );
            let shutdown_result = if canceled_child_cleanup {
                shutdown_removed_runtime(runtime, "canceled read-only delegation child")
            } else {
                shutdown_terminal_delegation_child_runtime(
                    runtime,
                    "terminal read-only delegation child",
                )
            };
            if let Err(err) = shutdown_result {
                trace_shared_codex_event(
                    "delegation_runtime_cleanup_error",
                    "delegation/runtime_cleanup",
                    cleanup_session_id.as_deref(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(cleanup_reason),
                );
                eprintln!("delegation cleanup warning> {err:#}");
            } else {
                trace_shared_codex_event(
                    "delegation_runtime_cleanup_done",
                    "delegation/runtime_cleanup",
                    cleanup_session_id.as_deref(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(cleanup_reason),
                );
            }
        }
        self.dispatch_delegation_wait_resumes(revision, wait_refresh.dispatch_parents);
        trace_shared_codex_event(
            "delegation_side_effects_done",
            "delegation/side_effects",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(wait_refresh_reason),
        );
        trace_shared_codex_event(
            "delegation_transcript_deltas",
            "delegation/side_effects",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(transcript_delta_count.as_str()),
        );
    }

    pub(crate) fn ensure_read_only_delegation_allows_write_action(
        &self,
        session_id: Option<&str>,
        project_id: Option<&str>,
        workdir: Option<&str>,
        action: &str,
    ) -> Result<(), ApiError> {
        self.ensure_read_only_delegation_allows_scoped_action(
            session_id,
            project_id,
            workdir,
            action,
            DelegationWriteScopeMode::Project,
        )
    }

    pub(crate) fn ensure_read_only_delegation_allows_approval(
        &self,
        session_id: &str,
    ) -> Result<(), ApiError> {
        self.ensure_read_only_delegation_allows_scoped_action(
            Some(session_id),
            None,
            None,
            "approval acceptance",
            DelegationWriteScopeMode::Approval,
        )
    }

    fn ensure_read_only_delegation_allows_scoped_action(
        &self,
        session_id: Option<&str>,
        project_id: Option<&str>,
        workdir: Option<&str>,
        action: &str,
        scope_mode: DelegationWriteScopeMode,
    ) -> Result<(), ApiError> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()?;
        let session_id = normalize_optional_identifier(session_id);
        let project_id = normalize_optional_identifier(project_id);
        let workdir = workdir.map(str::trim).filter(|value| !value.is_empty());
        if session_id.is_none() && project_id.is_none() && workdir.is_none() {
            return Ok(());
        }
        let (
            blocked_by_session_delegation,
            mut write_targets,
            delegated_write_scopes,
            local_projects,
        ) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let blocked_by_session_delegation =
                read_only_session_delegation_block_locked(&inner, session_id);
            if blocked_by_session_delegation.is_some() {
                (
                    blocked_by_session_delegation,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                // Missing/non-visible sessions do not short-circuit here: explicit
                // project/workdir scope may still overlap a running delegation.
                let session_record = session_id
                    .and_then(|session_id| inner.find_visible_session_index(session_id))
                    .and_then(|session_index| inner.sessions.get(session_index));

                let mut write_targets = Vec::new();
                if project_id.is_some() || workdir.is_some() {
                    write_targets.push(DelegationWriteTarget {
                        project_id: project_id.map(str::to_owned),
                        workdir: workdir.map(str::to_owned),
                    });
                }
                if let Some(record) = session_record {
                    let session_workdir = record.session.workdir.trim();
                    write_targets.push(DelegationWriteTarget {
                        project_id: record.session.project_id.clone(),
                        workdir: if session_workdir.is_empty() {
                            None
                        } else {
                            Some(session_workdir.to_owned())
                        },
                    });
                }

                let delegated_write_scopes = if write_targets
                    .iter()
                    .any(|target| target.project_id.is_some() || target.workdir.is_some())
                {
                    inner
                        .running_read_only_delegations
                        .iter()
                        .filter_map(|delegation_index| inner.delegations.get(*delegation_index))
                        .filter_map(|delegation| {
                            let session_scope = inner
                                .find_session_index(&delegation.child_session_id)
                                .and_then(|index| inner.sessions.get(index));
                            let (project_id, workdir) = session_scope
                                .map(|record| {
                                    (
                                        record.session.project_id.clone(),
                                        record.session.workdir.trim().to_owned(),
                                    )
                                })
                                .unwrap_or_else(|| (None, delegation.cwd.trim().to_owned()));
                            Some(DelegationWriteScope {
                                title: delegation.title.clone(),
                                project_id,
                                workdir,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let needs_local_project_inference =
                    matches!(scope_mode, DelegationWriteScopeMode::Project)
                        && write_targets.iter().any(|target| {
                            target.workdir.is_some()
                                || (target.project_id.is_some() && target.workdir.is_none())
                        });
                let local_projects: Vec<LocalProjectWriteScope> = if needs_local_project_inference {
                    inner
                        .projects
                        .iter()
                        .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
                        .filter_map(|project| {
                            let root_path = project.root_path.trim();
                            (!root_path.is_empty()).then(|| LocalProjectWriteScope {
                                project_id: project.id.clone(),
                                root_path: root_path.to_owned(),
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (
                    blocked_by_session_delegation,
                    write_targets,
                    delegated_write_scopes,
                    local_projects,
                )
            }
        };
        append_local_project_write_targets(&mut write_targets, &local_projects);
        let blocked_by_scope_delegation = delegated_write_scopes.iter().find(|scope| {
            write_targets.iter().any(|target| match scope_mode {
                DelegationWriteScopeMode::Project => delegation_write_scope_matches(
                    scope,
                    target.project_id.as_deref(),
                    target.workdir.as_deref(),
                ),
                DelegationWriteScopeMode::Approval => {
                    delegation_approval_scope_matches(scope, target.workdir.as_deref())
                }
            })
        });
        if blocked_by_session_delegation.is_some() || blocked_by_scope_delegation.is_some() {
            let delegation_title = blocked_by_session_delegation
                .and_then(|block| block.title)
                .or_else(|| blocked_by_scope_delegation.map(|scope| scope.title.clone()));
            let detail = delegation_title
                .map(|title| format!(" while read-only delegation `{title}` is running"))
                .unwrap_or_else(|| {
                    " while an expired read-only delegation is still attached".to_owned()
                });
            return Err(ApiError::from_status(
                StatusCode::FORBIDDEN,
                format!("{action} is disabled for read-only delegated sessions{detail}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn ensure_read_only_delegation_allows_session_write_action(
        &self,
        session_id: Option<&str>,
        action: &str,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner.require_delegation_inventory()?;
        if let Some(block) = read_only_session_delegation_block_locked(&inner, session_id) {
            let detail = block
                .title
                .map(|title| format!(" while read-only delegation `{title}` is running"))
                .unwrap_or_else(|| {
                    " while an expired read-only delegation is still attached".to_owned()
                });
            return Err(ApiError::from_status(
                StatusCode::FORBIDDEN,
                format!("{action} is disabled for read-only delegated sessions{detail}"),
            ));
        }
        Ok(())
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn mark_delegation_failed_after_start_error(
        &self,
        delegation_id: &str,
        child_session_id: &str,
        detail: &str,
    ) -> Result<(), ApiError> {
        let (revision, _lifecycle_delta, detached_child, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_delegation_index(delegation_id)
                .ok_or_else(|| ApiError::not_found("delegation not found"))?;
            let Some(lifecycle_delta) = mark_delegation_failed_locked(&mut inner, index, detail)
            else {
                return Ok(());
            };
            let detached_child =
                detach_delegation_child_runtime_locked(&mut inner, child_session_id, None);
            let wait_refresh = refresh_delegation_waits_locked(&mut inner);
            let revision = self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist delegation failure: {err:#}"))
            })?;
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                Some(&lifecycle_delta),
                &detached_child,
                &wait_refresh,
            );
            (revision, lifecycle_delta, detached_child, wait_refresh)
        };

        if let Some(runtime) = detached_child.runtime {
            if let Err(err) =
                shutdown_removed_runtime(runtime, &format!("failed delegation `{delegation_id}`"))
            {
                eprintln!("delegation cleanup warning> {err:#}");
            }
        }
        self.dispatch_delegation_wait_resumes(revision, wait_refresh.dispatch_parents);
        Ok(())
    }

    pub(crate) fn publish_delegation_lifecycle_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: DelegationLifecycleDelta,
    ) {
        match delta {
            DelegationLifecycleDelta::Updated {
                delegation_id,
                status,
                updated_at,
                hold,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationUpdated {
                        revision,
                        delegation_id,
                        status,
                        updated_at,
                        hold,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
            DelegationLifecycleDelta::Completed {
                delegation_id,
                result,
                completed_at,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationCompleted {
                        revision,
                        delegation_id,
                        result: delegation_result_summary(&result),
                        completed_at,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
            DelegationLifecycleDelta::Failed {
                delegation_id,
                result,
                failed_at,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationFailed {
                        revision,
                        delegation_id,
                        result: delegation_result_summary(&result),
                        failed_at,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
            DelegationLifecycleDelta::Canceled {
                delegation_id,
                canceled_at,
                reason,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationCanceled {
                        revision,
                        delegation_id,
                        canceled_at,
                        reason,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
        }
    }

    fn publish_delegation_wait_created(
        &self,
        inner: &StateInner,
        revision: u64,
        wait: DelegationWaitRecord,
    ) {
        self.publish_delta_locked(
            &inner,
            DeltaEvent::DelegationWaitCreated {
                revision,
                server_instance_id: self.server_instance_id.clone(),
                wait,
            },
        );
    }

    pub(crate) fn publish_delegation_wait_consumed_deltas(
        &self,
        inner: &StateInner,
        revision: u64,
        waits: &[ConsumedDelegationWait],
    ) {
        for consumed in waits {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::DelegationWaitConsumed {
                    revision,
                    server_instance_id: self.server_instance_id.clone(),
                    wait_id: consumed.wait.id.clone(),
                    parent_session_id: consumed.wait.parent_session_id.clone(),
                    reason: consumed.reason,
                },
            );
        }
    }

    fn publish_delegation_wait_resume_dispatch_failed(
        &self,
        _origin_revision: u64,
        parent_session_id: &str,
        error: String,
    ) {
        // External dispatch has already released its commit lock. This new
        // observation needs its own revision rather than replaying that old one.
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let revision = match self.commit_delta_locked(&mut inner) {
            Ok(revision) => revision,
            Err(error) => {
                eprintln!("delegation wait warning> failed committing dispatch failure: {error:#}");
                return;
            }
        };
        self.publish_delta_locked(
            &inner,
            DeltaEvent::DelegationWaitResumeDispatchFailed {
                revision,
                parent_session_id: parent_session_id.to_owned(),
                error,
            },
        );
    }

    pub(crate) fn publish_parent_delegation_card_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: ParentDelegationCardDelta,
    ) {
        match delta {
            ParentDelegationCardDelta::Created {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    message,
                    preview,
                    status,
                    session_queue: None,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
            ParentDelegationCardDelta::Updated {
                session_id,
                message_id,
                message_index,
                message_count,
                agents,
                preview,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::ParallelAgentsUpdate {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    agents,
                    preview,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
        }
    }

    pub(crate) fn publish_delegation_child_transcript_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: DelegationChildTranscriptDelta,
    ) {
        match delta {
            DelegationChildTranscriptDelta::MessageCreated {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    message,
                    preview,
                    status,
                    session_queue: None,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
            DelegationChildTranscriptDelta::MessageUpdated {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageUpdated {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    message,
                    preview,
                    status,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
        }
    }

    fn start_delegation_child_turn(
        &self,
        delegation_id: &str,
        child_session_id: &str,
        runtime_prompt: String,
    ) -> TurnDispatchDeliveryOutcome {
        #[cfg(test)]
        if runtime_prompt.contains(TEST_FORCE_DELEGATION_START_FAILURE_PROMPT) {
            return TurnDispatchDeliveryOutcome::Rejected(ApiError::internal(
                "forced delegation start failure",
            ));
        }
        if let Err(error) =
            self.ensure_delegation_can_start_child_turn(delegation_id, child_session_id)
        {
            return TurnDispatchDeliveryOutcome::Rejected(error);
        }
        // A test can hold the child here, after its best-effort bind and
        // before its admission, as a late-scheduled thread would be.
        #[cfg(test)]
        {
            let stall = self
                .inner
                .lock()
                .expect("state mutex poisoned")
                .test_delegation_child_admission_stall;
            if let Some(stall) = stall {
                std::thread::sleep(stall);
            }
        }
        // The initial delegation prompt is host-authored. Requester messages
        // still enter through dispatch_turn and its evaluator-taint guard.
        let dispatch = match self.dispatch_turn_with_followup(
            child_session_id,
            SendMessageRequest {
                text: runtime_prompt,
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
            None,
        ) {
            Ok(dispatch) => dispatch,
            Err(error) => return TurnDispatchDeliveryOutcome::Rejected(error),
        };
        match dispatch {
            DispatchTurnResult::Dispatched(dispatch)
            | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                deliver_turn_dispatch(self, dispatch)
            }
            DispatchTurnResult::Queued => TurnDispatchDeliveryOutcome::Held { error: None },
        }
    }

    pub(crate) fn dispatch_delegation_wait_resumes(
        &self,
        revision: u64,
        parent_session_ids: Vec<String>,
    ) {
        let mut seen = BTreeSet::new();
        for parent_session_id in parent_session_ids {
            if !seen.insert(parent_session_id.clone()) {
                continue;
            }
            match self.dispatch_next_queued_turn(&parent_session_id, false) {
                Ok(Some(dispatch)) => {
                    if let Err(err) = deliver_turn_dispatch(self, dispatch)
                        .into_background_result("delegation follow-up")
                    {
                        let error = format!(
                            "failed to dispatch queued resume for session `{}`: {}",
                            parent_session_id, err.message
                        );
                        eprintln!("delegation wait warning> {error}");
                        self.publish_delegation_wait_resume_dispatch_failed(
                            revision,
                            &parent_session_id,
                            error,
                        );
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    let error = format!(
                        "failed to inspect queued resume for session `{parent_session_id}`: {err:#}"
                    );
                    eprintln!("delegation wait warning> {error}");
                    self.publish_delegation_wait_resume_dispatch_failed(
                        revision,
                        &parent_session_id,
                        error,
                    );
                }
            }
        }
    }

    pub(crate) fn reconcile_delegation_waits_after_boot(&self) -> Result<()> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()
            .map_err(|error| anyhow!(error.message))?;
        let (revision, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Holds are read from the loaded children before any wait is
            // judged, so a wait over a child held across the restart reports
            // it once, and one over a child released meanwhile keeps waiting.
            let mut attempts_changed = false;
            for index in 0..inner.delegations.len() {
                if inner.delegations[index].status != DelegationStatus::Running {
                    continue;
                }
                let followup_awaits_first_turn =
                    delegation_followup_awaits_first_turn(&inner, &inner.delegations[index]);
                attempts_changed |= sync_delegation_attempt_state_locked(
                    &mut inner,
                    index,
                    followup_awaits_first_turn,
                ) != DelegationAttemptChange::Unchanged;
            }
            let wait_refresh = refresh_delegation_waits_locked(&mut inner);
            if !wait_refresh.did_mutate() && !attempts_changed {
                return Ok(());
            }
            let revision = self.commit_locked(&mut inner)?;
            self.publish_delegation_wait_consumed_deltas(
                &inner,
                revision,
                &wait_refresh.consumed_waits,
            );
            (revision, wait_refresh)
        };
        self.dispatch_delegation_wait_resumes(revision, wait_refresh.dispatch_parents);
        Ok(())
    }

    fn ensure_delegation_can_start_child_turn(
        &self,
        delegation_id: &str,
        child_session_id: &str,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let delegation = inner
            .find_delegation_index(delegation_id)
            .and_then(|index| inner.delegations.get(index))
            .ok_or_else(|| ApiError::not_found("delegation not found"))?;
        if delegation.child_session_id != child_session_id {
            return Err(ApiError::conflict("delegation child session mismatch"));
        }
        if delegation_is_terminal(delegation.status) {
            return Err(ApiError::conflict(DELEGATION_NO_LONGER_STARTABLE_MESSAGE));
        }
        Ok(())
    }
}

pub(crate) fn build_delegation_prompt(record: &DelegationRecord) -> String {
    build_delegation_prompt_on(record, cfg!(windows))
}

/// [`build_delegation_prompt`] for a host that runs on Windows when `windows`
/// is set. Only `build_delegation_prompt` passes the real platform, so tests
/// reach both the Windows and the other branch on any host.
pub(crate) fn build_delegation_prompt_on(record: &DelegationRecord, windows: bool) -> String {
    let write_policy = delegation_prompt_write_policy(&record.write_policy);
    // Keep the leading marker, `DelegationRecord::id`, and child-session line in
    // lockstep with startup repair in `state_inner.rs`.
    let mut prompt = format!(
        "{} `{}`.\n\
\n\
Mode: {:?}\n\
Parent session: `{}`\n\
Child session: `{}`\n\
Working directory: `{}`\n\
{}\n\
Other sessions may be active in the same workspace. Do not revert unrelated changes.\n\
\n\
Tooling constraints:\n\
- Do not use browser, Chrome DevTools, or other external MCP tools unless the task explicitly asks for them.\n\
- If required local file or terminal access is unavailable, do not wait for interactive approval. Return a failed `## Result` packet explaining the missing tool.\n\
- If an approval, input, or MCP prompt blocks progress, report it in the `## Result` packet instead of leaving the delegation pending.\n\
\n\
Task:\n{}\n\
\n\
Final answer requirements:\n\
- Start with `## Result`.\n\
- Include `Status: completed` or `Status: failed`.\n\
- Include a concise `Summary:` section.\n\
- Include `Findings:`, `Commands Run:`, and `Files Inspected:` sections, using `- None` when empty.",
        DELEGATED_CHILD_SESSION_MARKER,
        record.id,
        record.mode,
        record.parent_session_id,
        record.child_session_id,
        record.cwd,
        write_policy,
        record.prompt,
    );
    if record.mode == DelegationMode::Worker {
        prompt.push_str("\n\n");
        prompt.push_str(&worker_handoff_prompt(record));
    }
    if windows
        && record.agent == Agent::Codex
        && !matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
    {
        prompt.push_str("\n\n");
        prompt.push_str(WINDOWS_CODEX_WRITABLE_SHELL);
    }
    if record.mode == DelegationMode::Reviewer {
        prompt.push_str("\n\n");
        prompt.push_str(DELEGATION_REVIEW_RESULT_PROTOCOL_INSTRUCTIONS.trim());
    }
    if record.agent == Agent::Kimi && matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
    {
        prompt.push_str(KIMI_READ_ONLY_CHILD_INSTRUCTIONS);
        prompt.push_str(if record.mode == DelegationMode::Reviewer {
            KIMI_READ_ONLY_REVIEWER_REFUSALS
        } else {
            KIMI_READ_ONLY_EXPLORER_REFUSALS
        });
    }
    if windows
        && record.agent == Agent::Codex
        && matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
    {
        prompt.push_str("\n\n");
        prompt.push_str(WINDOWS_CODEX_READ_ONLY_SOURCE_READS);
    }
    prompt
}

/// Every writable Codex child uses the same Windows shell profile, regardless
/// of its delegation mode. Its brief covers both parser and file-encoding
/// differences without changing the child's write policy.
const WINDOWS_CODEX_WRITABLE_SHELL: &str = "Windows Codex writable-child shell: new delegated workspace-write threads use Windows PowerShell 5.1. It rejects && and || as statement separators. Use separate commands, or express the intended success/failure condition explicitly in PowerShell; do not silently translate a command and change its meaning. If a parser error occurs, report it and correct the syntax. Read source through native Git or rg output. Do not write or rewrite source through PowerShell text cmdlets (including Get-Content/Set-Content pipelines and Out-File) or > / >> redirection: their encoding defaults can corrupt non-ASCII bytes or change BOMs while exiting 0. Use apply_patch or native editing tools that preserve the file's encoding, and inspect git diff for unintended encoding changes. Existing threads keep their original shell environment. Shell selection does not change the child's workspace-write sandbox or approval policy.";

/// Appended to a read-only Codex child's prompt on Windows. Its restricted
/// default shell renders text through PowerShell, which can corrupt non-ASCII
/// source while still exiting 0, so the child is told to read source through
/// native Git or rg output instead. This is guidance, not enforcement: the
/// child is told to report inspection unavailable when it cannot obtain the
/// exact text or complete coverage.
pub(crate) const WINDOWS_CODEX_READ_ONLY_SOURCE_READS: &str = "Windows read-only Codex inspection: use the default shell; do not request bash or change sandbox, policy, or encoding settings. Read source through direct native Git or rg output, one inspection command per call, without piping that output through PowerShell cmdlets. For an index blob use git --no-pager -C <worktree> show :path; for a frozen blob use git --no-pager -C <worktree> show <tree-or-commit>:path. These show the selected Git object, not unstaged working-tree changes. For a current file use git --no-pager -C <worktree> diff --no-index --no-ext-diff --no-textconv --color=never -- NUL <absolute-file>, or rg --encoding utf-8 --line-number --context 12 -e <pattern> -- <absolute-file>. Quote paths and patterns for the default shell. A no-index diff normally exits 1 when it displays the file; rg exits 1 for no match. Inspect stderr and coverage instead of equating these statuses with a read failure. Do not use Get-Content (including -Encoding UTF8), Select-Object, Out-String or other PowerShell pipeline rendering to inspect source whose exact text matters. ConstrainedLanguage may refuse .NET constructors, static methods and Console.OutputEncoding assignments; nonterminating errors can still leave exit code 0, and a swallowed encoding error may be invisible. Re-read affected text with a native form. If exact text or complete coverage cannot be obtained, report inspection unavailable rather than a clean review.";

/// Appended to a read-only Kimi child's prompt: what the host's permission
/// gate allows (kimi_read_only.rs), so the child does not spend its turn on
/// refusals. The refusal line depends on the mode: only a reviewer has the
/// TermAl result tools.
const KIMI_READ_ONLY_CHILD_INSTRUCTIONS: &str = "\n\nTermAl read-only gate for Kimi (TermAl answers your permission requests itself):\n- Read, Grep and Glob work as usual.\n- Bash runs only simple read-only commands (for example `git status`, `git diff`, `git log`, `ls`, `sed -n`), in the working directory, in the foreground. Do not pass `cwd`, `run_in_background` or `disable_timeout`; no redirection, `;`, backticks or `$(`.\n- When the host admits tracker reads, use the Engram MCP tools for reads only: next with peek:true, ls, search, show and memories without context_generation. Only known read arguments are allowed; writes and advancing reads are refused.\n- Do not use Agent or AgentSwarm: a subagent's requests are always refused.\n- A refused tool is not a failure of your task; continue with what is allowed.";
const KIMI_READ_ONLY_REVIEWER_REFUSALS: &str = "\n- Write, Edit, CronCreate and every other tool that asks permission are refused, except admitted tracker reads and the TermAl result tools named above.";
const KIMI_READ_ONLY_EXPLORER_REFUSALS: &str = "\n- Write, Edit, CronCreate and every other tool that asks permission are refused, except admitted tracker reads.";

impl AppState {
    pub(crate) fn delegation_control_plane_capability_allowed(
        &self,
        child_session_id: &str,
        capability: DelegationControlPlaneCapability,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        delegation_control_plane_capability_allowed_locked(&inner, child_session_id, capability)
    }
}

/// Whether `agent` may run a delegation in `mode` under `write_policy`.
pub(crate) fn validate_delegation_agent_admission(
    agent: Agent,
    mode: DelegationMode,
    write_policy: &DelegationWritePolicy,
) -> Result<(), ApiError> {
    if mode == DelegationMode::Reviewer && !agent.supports_structured_review_results() {
        return Err(ApiError::bad_request(ACP_REVIEWER_DELEGATION_ERROR));
    }
    // Same reason as reviewer mode: the submission tool is admitted by
    // authenticated MCP tool identity, and evaluators stay Claude or Codex.
    if mode == DelegationMode::Evaluator && !agent.supports_acceptance_evaluations() {
        return Err(ApiError::bad_request(ACP_EVALUATOR_DELEGATION_ERROR));
    }
    if agent == Agent::OpenCode && *write_policy == DelegationWritePolicy::ReadOnly {
        return Err(ApiError::bad_request(OPENCODE_READ_ONLY_DELEGATION_ERROR));
    }
    // Kimi read-only children run in Kimi's Default (manual) mode and the host
    // answers every permission request they make (kimi_read_only.rs), so
    // `readOnly` is enforced for Kimi.
    Ok(())
}

/// `delegation_control_plane_capability_allowed` for a caller that already
/// holds the state lock.
pub(crate) fn delegation_control_plane_capability_allowed_locked(
    inner: &StateInner,
    child_session_id: &str,
    capability: DelegationControlPlaneCapability,
) -> bool {
    let Some(delegation_index) = inner.find_delegation_index_by_child_session_id(child_session_id)
    else {
        return false;
    };
    let delegation = &inner.delegations[delegation_index];
    match capability {
        DelegationControlPlaneCapability::SubmitAcceptanceEvaluation => {
            acceptance_evaluation_submit_authority_locked(inner, child_session_id).is_ok()
        }
        DelegationControlPlaneCapability::ReadAcceptanceEvidence => {
            acceptance_evaluation_submit_authority_locked(inner, child_session_id).is_ok_and(|a| {
                matches!(a.target.submission, AcceptanceEvaluationSubmission::None)
                    && a.target
                        .attempt_history
                        .as_ref()
                        .is_some_and(|h| h.evidence_recovery_enabled)
            })
        }
        DelegationControlPlaneCapability::SubmitReviewResult => {
            delegation.child_session_id == child_session_id
                && delegation.mode == DelegationMode::Reviewer
                && delegation.status == DelegationStatus::Running
                && inner
                    .find_session_index(child_session_id)
                    .and_then(|index| inner.sessions.get(index))
                    .is_some_and(|child| {
                        !child.hidden
                            && child.is_local_session()
                            && child.session.parent_delegation_id.as_deref()
                                == Some(delegation.id.as_str())
                    })
        }
    }
}

pub(crate) fn configure_delegation_child_prompt_settings(
    child_record: &mut SessionRecord,
    mode: DelegationMode,
    write_policy: &DelegationWritePolicy,
) {
    if mode == DelegationMode::Worker {
        configure_worker_prompt_settings(child_record);
        return;
    }
    if child_record.session.agent.supports_codex_prompt_settings() {
        child_record.codex_approval_policy = CodexApprovalPolicy::Never;
        child_record.codex_sandbox_mode = delegation_codex_sandbox_mode(write_policy);
        child_record.session.approval_policy = Some(CodexApprovalPolicy::Never);
        child_record.session.sandbox_mode = Some(child_record.codex_sandbox_mode);
    } else if child_record.session.agent.supports_claude_approval_mode()
        && matches!(mode, DelegationMode::Reviewer | DelegationMode::Evaluator)
        && matches!(write_policy, DelegationWritePolicy::ReadOnly)
    {
        child_record.session.claude_approval_mode = Some(ClaudeApprovalMode::ReadOnlyAutoApprove);
    } else if child_record.session.agent.supports_cursor_mode() {
        child_record.session.cursor_mode = Some(CursorMode::Plan);
    } else if child_record.session.agent.supports_gemini_approval_mode() {
        child_record.session.gemini_approval_mode = Some(GeminiApprovalMode::Plan);
    } else if child_record.session.agent == Agent::Kimi {
        // A Kimi child never inherits the app default or its parent's
        // auto-approve or yolo/auto mode. A read-only child is answered by the
        // host gate in `default` mode whatever these say; any other child asks.
        child_record.session.kimi_approval_mode = Some(KimiApprovalMode::Ask);
        child_record.session.kimi_mode = Some(KimiMode::Default);
    }
}

fn normalize_delegation_wait_ids(ids: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut normalized = Vec::with_capacity(ids.len());
    let mut seen = BTreeSet::new();
    for id in ids {
        let Some(id) = non_empty_trimmed(&id) else {
            return Err(ApiError::bad_request("delegation wait ids cannot be empty"));
        };
        if seen.insert(id.clone()) {
            normalized.push(id);
        }
    }
    if normalized.is_empty() {
        return Err(ApiError::bad_request(
            "delegation wait requires at least one delegation id",
        ));
    }
    if normalized.len() > MAX_DELEGATION_WAIT_IDS {
        return Err(ApiError::bad_request(format!(
            "delegation wait accepts at most {MAX_DELEGATION_WAIT_IDS} delegation ids"
        )));
    }
    Ok(normalized)
}

fn validate_delegation_wait_targets_locked(
    inner: &StateInner,
    wait: &DelegationWaitRecord,
) -> Result<(), ApiError> {
    for delegation_id in &wait.delegation_ids {
        let index = inner
            .find_delegation_index(delegation_id)
            .ok_or_else(|| ApiError::not_found("delegation not found"))?;
        let delegation = &inner.delegations[index];
        if delegation.parent_session_id != wait.parent_session_id {
            return Err(ApiError::bad_request(format!(
                "delegation `{delegation_id}` does not belong to parent session `{}`",
                wait.parent_session_id
            )));
        }
    }
    Ok(())
}

fn validate_delegation_wait_parent_locked(
    inner: &StateInner,
    parent_session_id: &str,
) -> Result<(), ApiError> {
    inner.require_delegation_inventory()?;
    match delegation_wait_parent_eligibility_locked(inner, parent_session_id) {
        DelegationWaitParentEligibility::Eligible => Ok(()),
        DelegationWaitParentEligibility::Missing => Err(ApiError::local_session_missing()),
        DelegationWaitParentEligibility::Unavailable => Err(ApiError::conflict(
            "delegation wait parent session is archived; unarchive it before scheduling a wait",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DelegationWaitParentEligibility {
    Eligible,
    Missing,
    Unavailable,
}

pub(crate) fn delegation_wait_parent_eligibility_locked(
    inner: &StateInner,
    parent_session_id: &str,
) -> DelegationWaitParentEligibility {
    let Some(index) = inner.find_visible_session_index(parent_session_id) else {
        return DelegationWaitParentEligibility::Missing;
    };
    let parent = &inner.sessions[index];
    if record_has_archived_codex_thread(parent) {
        return DelegationWaitParentEligibility::Unavailable;
    }
    DelegationWaitParentEligibility::Eligible
}

// Delegation wait lifecycle:
// 1. Mutate `inner.delegation_waits` only while the state lock is held.
// 2. Treat consumed waits as state mutations even when the parent resume cannot
//    be queued, so callers commit deletions and do not resurrect waits on boot.
// 3. Drop the lock before dispatching queued parent turns. Dispatch failures are
//    currently best-effort and logged to stderr; the consumed wait has already
//    been persisted and announced through `delegationWaitConsumed`.
pub(crate) fn refresh_delegation_waits_locked(inner: &mut StateInner) -> DelegationWaitRefresh {
    refresh_delegation_waits_matching_locked(inner, |_| true)
}

pub(crate) fn refresh_delegation_waits_for_delegation_locked(
    inner: &mut StateInner,
    delegation_id: &str,
) -> DelegationWaitRefresh {
    if !inner
        .delegation_waits
        .iter()
        .any(|wait| wait.delegation_ids.iter().any(|id| id == delegation_id))
    {
        return DelegationWaitRefresh::default();
    }
    // A wait is eligible if it watches the delegation being actively polled.
    // For `Any` waits, other sibling statuses stay cached until their own
    // status/result is refreshed or the global wait refresher runs.
    refresh_delegation_waits_matching_locked(inner, |wait| {
        wait.delegation_ids.iter().any(|id| id == delegation_id)
    })
}

/// Consumes every pending wait owned by a parent whose active turn was
/// explicitly stopped. A stopped parent must not be reactivated later when a
/// child reaches a terminal state; the child result remains available through
/// the delegation record for an explicit user-driven follow-up.
pub(crate) fn consume_delegation_waits_for_stopped_parent_locked(
    inner: &mut StateInner,
    parent_session_id: &str,
) -> DelegationWaitRefresh {
    if inner.delegation_waits.is_empty() {
        return DelegationWaitRefresh::default();
    }

    let waits = std::mem::take(&mut inner.delegation_waits);
    let mut remaining = Vec::new();
    let mut refresh = DelegationWaitRefresh::default();
    for wait in waits {
        if wait.parent_session_id == parent_session_id {
            refresh.consume_wait(wait, DelegationWaitConsumedReason::ParentSessionStopped);
        } else {
            remaining.push(wait);
        }
    }
    inner.delegation_waits = remaining.into();
    refresh
}

fn refresh_delegation_waits_matching_locked(
    inner: &mut StateInner,
    should_refresh: impl Fn(&DelegationWaitRecord) -> bool,
) -> DelegationWaitRefresh {
    if !inner.delegation_inventory_complete() {
        return DelegationWaitRefresh::default();
    }
    if inner.delegation_waits.is_empty() {
        return DelegationWaitRefresh::default();
    }

    let waits = std::mem::take(&mut inner.delegation_waits);
    let mut remaining = Vec::new();
    let mut refresh = DelegationWaitRefresh::default();
    for wait in waits {
        if !should_refresh(&wait) {
            remaining.push(wait);
            continue;
        }
        match delegation_wait_parent_eligibility_locked(inner, &wait.parent_session_id) {
            DelegationWaitParentEligibility::Eligible => {}
            DelegationWaitParentEligibility::Missing => {
                refresh.consume_wait(wait, DelegationWaitConsumedReason::ParentSessionRemoved);
                continue;
            }
            DelegationWaitParentEligibility::Unavailable => {
                refresh.consume_wait(wait, DelegationWaitConsumedReason::ParentSessionUnavailable);
                continue;
            }
        }
        let Some((resume_prompt, attention_required)) =
            delegation_wait_resume_prompt_locked(inner, &wait)
        else {
            remaining.push(wait);
            continue;
        };
        let queue_result =
            queue_delegation_wait_resume_locked(inner, &wait.parent_session_id, resume_prompt);
        if queue_result.dispatch_requested {
            refresh
                .dispatch_parents
                .push(wait.parent_session_id.clone());
        }
        refresh
            .queue_results_by_wait_id
            .insert(wait.id.clone(), queue_result);
        refresh.consume_wait(
            wait,
            if attention_required {
                DelegationWaitConsumedReason::AttentionRequired
            } else {
                DelegationWaitConsumedReason::Completed
            },
        );
    }
    inner.delegation_waits = remaining.into();
    refresh
}

/// The parent prompt of a satisfied wait, and whether it reports a held
/// child (`attentionRequired`) rather than only terminal ones.
pub(crate) fn delegation_wait_resume_prompt_locked(
    inner: &StateInner,
    wait: &DelegationWaitRecord,
) -> Option<(String, bool)> {
    let records = wait
        .delegation_ids
        .iter()
        .filter_map(|id| {
            inner
                .indexed_delegation(id)
                .map(|index| &inner.delegations[index])
        })
        .collect::<Vec<_>>();
    if records.len() != wait.delegation_ids.len() {
        return Some((
            limit_delegation_wait_resume_prompt(format!(
                "Delegation wait `{}` ended because one or more delegation records disappeared.\n\nRequested delegations:\n{}",
                wait.id,
                wait.delegation_ids
                    .iter()
                    .map(|id| format!("- `{id}`"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )),
            false,
        ));
    }

    let terminal_records = records
        .iter()
        .copied()
        .filter(|delegation| {
            delegation_is_terminal(delegation.status)
                && !inner
                    .delegation_followup_admissions
                    .contains_key(&delegation.id)
        })
        .collect::<Vec<_>>();
    // A held child needs its parent's attention now, but it has not ended: it
    // satisfies the wait without counting as terminal or completed anywhere.
    let held_records = records
        .iter()
        .copied()
        .filter(|delegation| delegation_hold_is_live(inner, delegation))
        .collect::<Vec<_>>();
    let attention_count = terminal_records.len() + held_records.len();
    let satisfied = match wait.mode {
        DelegationWaitMode::Any => attention_count > 0,
        DelegationWaitMode::All => attention_count == records.len(),
    };
    if !satisfied {
        return None;
    }

    Some((
        limit_delegation_wait_resume_prompt(build_delegation_wait_resume_prompt_with_availability(
            wait,
            &records,
            &terminal_records,
            &held_records,
            |delegation| delegation_original_output_availability_in_state(inner, delegation),
        )),
        !held_records.is_empty(),
    ))
}

pub(crate) fn queue_delegation_wait_resume_locked(
    inner: &mut StateInner,
    parent_session_id: &str,
    prompt: String,
) -> DelegationWaitQueueResult {
    let Some(parent_index) = inner.find_visible_session_index(parent_session_id) else {
        return DelegationWaitQueueResult::default();
    };
    let should_dispatch_now = {
        let record = &inner.sessions[parent_index];
        !matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        ) && !record.orchestrator_auto_dispatch_blocked
            && ordinary_queue_position(record).is_none()
            && !record_has_archived_codex_thread(record)
    };
    let message_id = inner.next_message_id();
    let record = inner
        .session_mut_by_index(parent_index)
        .expect("parent session index should be valid");
    queue_orchestrator_prompt_on_record(
        record,
        PendingPrompt {
            engram_interrupted: false,
            is_engram_retained: false,
            attachments: Vec::new(),
            id: message_id,
            timestamp: stamp_now(),
            text: prompt,
            expanded_text: None,
            source: None,
        },
        Vec::new(),
    );
    DelegationWaitQueueResult {
        prompt_queued: true,
        dispatch_requested: should_dispatch_now,
    }
}

#[cfg(test)]
pub(crate) fn build_delegation_wait_resume_prompt(
    wait: &DelegationWaitRecord,
    records: &[&DelegationRecord],
    terminal_records: &[&DelegationRecord],
    held_records: &[&DelegationRecord],
) -> String {
    build_delegation_wait_resume_prompt_with_availability(
        wait,
        records,
        terminal_records,
        held_records,
        |_| OriginalOutputAvailability::Available,
    )
}

const FAN_IN_COMPACT_BULK_FIELD_THRESHOLD_BYTES: usize = 512;
const FAN_IN_COMPACT_SUMMARY_SOFT_BYTES: usize = 512;
const FAN_IN_COMPACT_SUMMARY_HARD_BYTES: usize = 160;
const FAN_IN_COMPACT_TITLE_BYTES: usize = 256;
const FAN_IN_COMPACT_FINDING_LINE_BYTES: usize = 240;
const FAN_IN_COMPACT_FINDINGS_SOFT_BYTES: usize = 2048;
const FAN_IN_COMPACT_HOLD_DETAIL_BYTES: usize = 512;

fn build_delegation_wait_resume_prompt_with_availability(
    wait: &DelegationWaitRecord,
    records: &[&DelegationRecord],
    terminal_records: &[&DelegationRecord],
    held_records: &[&DelegationRecord],
    original_output_availability: impl Fn(&DelegationRecord) -> OriginalOutputAvailability,
) -> String {
    let attention_required = !held_records.is_empty();
    let title = wait.title.as_deref().unwrap_or(if attention_required {
        "Delegation wait needs attention"
    } else {
        "Delegation wait completed"
    });
    let mode = match wait.mode {
        DelegationWaitMode::Any => "any",
        DelegationWaitMode::All => "all",
    };
    let outcome = if attention_required {
        "attentionRequired"
    } else {
        "completed"
    };
    let mut section_parts = terminal_records
        .iter()
        .map(|delegation| {
            delegation_wait_result_section_parts(
                delegation,
                original_output_availability(delegation),
            )
        })
        .collect::<Vec<_>>();
    let full_held_sections = held_records
        .iter()
        .filter_map(|delegation| {
            delegation_current_hold(delegation)
                .map(|hold| delegation_wait_hold_section(delegation, hold))
        })
        .collect::<Vec<_>>();
    let assemble = |budgeted: bool,
                    compact_titles: bool,
                    sections: &[DelegationWaitResultSectionParts],
                    held_sections: &[String]|
     -> String {
        let rendered_title = if compact_titles {
            truncate_to_byte_limit_with_marker(title.to_owned(), FAN_IN_COMPACT_TITLE_BYTES, "...")
        } else {
            title.to_owned()
        };
        let overview = records
            .iter()
            .map(|delegation| {
                let hold = delegation_current_hold(delegation).map_or_else(String::new, |hold| {
                    format!(
                        " ({}, hold generation {})",
                        delegation_hold_reason_label(hold.reason),
                        hold.generation
                    )
                });
                let item_title = if compact_titles {
                    truncate_to_byte_limit_with_marker(
                        delegation.title.clone(),
                        FAN_IN_COMPACT_TITLE_BYTES,
                        "...",
                    )
                } else {
                    delegation.title.clone()
                };
                format!(
                    "- `{}`: {}{hold} - {item_title}",
                    delegation.id,
                    delegation_status_label(public_delegation_status(delegation)),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let results = if sections.is_empty() {
            "- None yet".to_owned()
        } else {
            sections
                .iter()
                .map(|section| section.render(budgeted, compact_titles))
                .collect::<Vec<_>>()
                .join("\n\n---\n\n")
        };
        let mut prompt = format!(
            "{rendered_title}\n\nWait id: `{}`\nMode: `{mode}`\nWait outcome: `{outcome}`\nParent session: `{}`\n\nDelegations:\n{}\n\nResults:\n{}",
            wait.id, wait.parent_session_id, overview, results
        );
        if attention_required {
            let held = held_sections.join("\n\n---\n\n");
            prompt.push_str(&format!(
                "\n\nNeeds attention (held, not completed; this wait has ended):\n{held}"
            ));
        }
        prompt
    };

    let full_prompt = assemble(false, false, &section_parts, &full_held_sections);
    if full_prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return full_prompt;
    }

    // Progressive, priority-preserving compaction within the 64 KiB fan-in cap:
    // trim bulk low-priority fields (Notes, Changed files, Summary) across
    // terminal sections before condensing Findings, while preserving every
    // delegation's findings/incomplete/original-availability disclosures and
    // any held-child attention sections.
    let mut held_sections = full_held_sections;
    let mut compact_titles = false;

    // 1a. Omit oversized Notes sections (> 512 B) first so small host notes survive.
    for section in &mut section_parts {
        if section.notes_rendered_bytes() > FAN_IN_COMPACT_BULK_FIELD_THRESHOLD_BYTES {
            section.omit_notes();
        }
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 1b. Omit remaining non-empty Notes sections.
    for section in &mut section_parts {
        section.omit_notes();
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 2a. Omit oversized Changed files sections (> 512 B), then remaining non-empty ones.
    for section in &mut section_parts {
        if section.changed_files_rendered_bytes() > FAN_IN_COMPACT_BULK_FIELD_THRESHOLD_BYTES {
            section.omit_changed_files();
        }
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }
    for section in &mut section_parts {
        section.omit_changed_files();
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 3. Truncate oversized Summary blocks while keeping quote-prefixing when incomplete.
    for limit in [
        FAN_IN_COMPACT_SUMMARY_SOFT_BYTES,
        FAN_IN_COMPACT_SUMMARY_HARD_BYTES,
    ] {
        for section in &mut section_parts {
            section.truncate_summary(limit);
        }
        let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
        if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
            return candidate;
        }
    }

    // 4. Bound oversized titles and held-child Detail lines while keeping all hold metadata.
    compact_titles = true;
    held_sections = held_records
        .iter()
        .filter_map(|delegation| {
            delegation_current_hold(delegation)
                .map(|hold| compact_delegation_wait_hold_section(delegation, hold))
        })
        .collect();
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 5a. Cap individual long finding messages on large finding lists first, then all lists.
    for section in &mut section_parts {
        if section.findings_rendered_bytes() > FAN_IN_COMPACT_FINDINGS_SOFT_BYTES {
            section.cap_finding_lines(FAN_IN_COMPACT_FINDING_LINE_BYTES);
        }
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }
    for section in &mut section_parts {
        section.cap_finding_lines(FAN_IN_COMPACT_FINDING_LINE_BYTES);
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 5b. Condense the largest uncondensed findings sections to exact severity
    // counts one by one (always preserving incomplete/unavailability disclosures)
    // until the combined prompt fits within 64 KiB.
    loop {
        let Some((largest_index, _)) = section_parts
            .iter()
            .enumerate()
            .filter(|(_, section)| section.can_condense_findings())
            .max_by_key(|(_, section)| section.findings_rendered_bytes())
        else {
            break;
        };
        section_parts[largest_index].condense_findings();
        let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
        if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
            return candidate;
        }
    }

    assemble(true, compact_titles, &section_parts, &held_sections)
}

fn compact_delegation_wait_hold_section(
    delegation: &DelegationRecord,
    hold: &DelegationHold,
) -> String {
    let mut compact_delegation = delegation.clone();
    compact_delegation.title = truncate_to_byte_limit_with_marker(
        delegation.title.clone(),
        FAN_IN_COMPACT_TITLE_BYTES,
        "...",
    );
    let mut compact_hold = hold.clone();
    compact_hold.detail = truncate_to_byte_limit_with_marker(
        hold.detail.trim().to_owned(),
        FAN_IN_COMPACT_HOLD_DETAIL_BYTES,
        "... [detail truncated; inspect delegation status for full text]",
    );
    delegation_wait_hold_section(&compact_delegation, &compact_hold)
}

fn summarize_delegation_finding_severities(findings: &[DelegationFinding]) -> String {
    const CANONICAL_ORDER: [&str; 5] = ["Critical", "High", "Medium", "Low", "Note"];
    let mut canonical_counts = [0usize; 5];
    let mut other_counts = BTreeMap::<String, usize>::new();
    for finding in findings {
        let trimmed = finding.severity.trim();
        if let Some(position) = CANONICAL_ORDER
            .iter()
            .position(|label| label.eq_ignore_ascii_case(trimmed))
        {
            canonical_counts[position] += 1;
        } else {
            let label = if trimmed.is_empty() {
                "Unspecified".to_owned()
            } else {
                trimmed.to_owned()
            };
            *other_counts.entry(label).or_insert(0) += 1;
        }
    }
    let mut parts = Vec::new();
    for (label, count) in CANONICAL_ORDER.iter().zip(canonical_counts) {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    for (label, count) in other_counts {
        parts.push(format!("{count} {label}"));
    }
    parts.join(", ")
}

struct DelegationWaitResultSectionParts {
    recovery_selector: String,
    header_prefix: String,
    compact_header_prefix: String,
    budgeted_header_prefix: String,
    budgeted_compact_header_prefix: String,
    findings_incomplete: bool,
    raw_summary: String,
    rendered_summary: String,
    incomplete_line: Option<String>,
    finding_lines: Vec<String>,
    finding_lines_truncated: bool,
    finding_count: usize,
    finding_severity_summary: String,
    findings_condensed: bool,
    changed_files_lines: Vec<String>,
    changed_files_omitted_count: Option<usize>,
    notes_lines: Vec<String>,
    notes_omitted_count: Option<usize>,
    footer: String,
}

impl DelegationWaitResultSectionParts {
    fn notes_rendered_bytes(&self) -> usize {
        if self.notes_omitted_count.is_some() || self.notes_lines.is_empty() {
            0
        } else {
            self.notes_lines.iter().map(|line| line.len() + 1).sum()
        }
    }

    fn omit_notes(&mut self) {
        if self.notes_omitted_count.is_none() && !self.notes_lines.is_empty() {
            self.notes_omitted_count = Some(self.notes_lines.len());
            self.notes_lines.clear();
        }
    }

    fn changed_files_rendered_bytes(&self) -> usize {
        if self.changed_files_omitted_count.is_some() || self.changed_files_lines.is_empty() {
            0
        } else {
            self.changed_files_lines
                .iter()
                .map(|line| line.len() + 1)
                .sum()
        }
    }

    fn omit_changed_files(&mut self) {
        if self.changed_files_omitted_count.is_none() && !self.changed_files_lines.is_empty() {
            self.changed_files_omitted_count = Some(self.changed_files_lines.len());
            self.changed_files_lines.clear();
        }
    }

    fn truncate_summary(&mut self, max_bytes: usize) {
        if self.raw_summary.len() <= max_bytes {
            return;
        }
        let marker = format!(
            "... [summary truncated to fit fan-in budget; retrieve with `termal_get_session_result` using {}]",
            self.recovery_selector
        );
        let truncated = truncate_to_byte_limit_with_marker(
            self.raw_summary.clone(),
            max_bytes.max(marker.len() + 32),
            &marker,
        );
        self.rendered_summary = if self.findings_incomplete {
            quote_markdown_block(&truncated)
        } else {
            truncated
        };
    }

    fn findings_rendered_bytes(&self) -> usize {
        if self.findings_condensed {
            0
        } else {
            self.finding_lines.iter().map(|line| line.len() + 1).sum()
        }
    }

    fn cap_finding_lines(&mut self, max_line_bytes: usize) {
        if self.findings_condensed {
            return;
        }
        for line in &mut self.finding_lines {
            if line.len() > max_line_bytes {
                *line = truncate_to_byte_limit_with_marker(line.clone(), max_line_bytes, "...");
                self.finding_lines_truncated = true;
            }
        }
    }

    fn can_condense_findings(&self) -> bool {
        !self.findings_condensed && !self.finding_lines.is_empty()
    }

    fn condense_findings(&mut self) {
        if !self.can_condense_findings() {
            return;
        }
        self.findings_condensed = true;
        self.finding_lines.clear();
        self.finding_lines_truncated = false;
    }

    fn render(&self, budgeted: bool, compact_titles: bool) -> String {
        let mut findings = Vec::new();
        if let Some(incomplete_line) = self.incomplete_line.as_ref() {
            findings.push(incomplete_line.clone());
        }
        if self.findings_condensed {
            findings.push(format!(
                "- Findings condensed to fit fan-in budget ({}; total {}). Retrieve the full findings list with `termal_get_session_result` using {}.",
                self.finding_severity_summary, self.finding_count, self.recovery_selector
            ));
        } else {
            findings.extend(self.finding_lines.iter().cloned());
            if self.finding_lines_truncated {
                findings.push(format!(
                    "- Finding details truncated to fit fan-in budget; retrieve the full findings list with `termal_get_session_result` using {}.",
                    self.recovery_selector
                ));
            }
        }
        let findings = if findings.is_empty() {
            "- None".to_owned()
        } else {
            findings.join("\n")
        };
        let changed_files = if let Some(omitted) = self.changed_files_omitted_count {
            format!(
                "- {omitted} changed file(s) omitted to fit fan-in budget; retrieve with `termal_get_session_result` using {}.",
                self.recovery_selector
            )
        } else if self.changed_files_lines.is_empty() {
            "- None".to_owned()
        } else {
            self.changed_files_lines.join("\n")
        };
        let notes = if let Some(omitted) = self.notes_omitted_count {
            format!(
                "- {omitted} note(s) omitted to fit fan-in budget; retrieve with `termal_get_session_result` using {}.",
                self.recovery_selector
            )
        } else if self.notes_lines.is_empty() {
            "- None".to_owned()
        } else {
            self.notes_lines.join("\n")
        };
        let header = match (budgeted, compact_titles) {
            (false, false) => &self.header_prefix,
            (false, true) => &self.compact_header_prefix,
            (true, false) => &self.budgeted_header_prefix,
            (true, true) => &self.budgeted_compact_header_prefix,
        };
        format!(
            "{header}\n\nSummary:\n{}\n\nFindings:\n{findings}\n\nChanged files:\n{changed_files}\n\nNotes:\n{notes}{}",
            self.rendered_summary, self.footer
        )
    }
}

pub(crate) fn limit_delegation_wait_resume_prompt(prompt: String) -> String {
    truncate_to_byte_limit_with_marker(
        prompt,
        MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES,
        DELEGATION_WAIT_RESUME_TRUNCATED_MARKER,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginalOutputAvailability {
    Available,
    ColdUnchecked,
    StopMarkerMasked,
    LegacyUnconfirmedAttribution,
    Unavailable,
}

pub(crate) const FOLLOWUP_CANCELED_BEFORE_START_SUMMARY: &str =
    "Follow-up prompt canceled before it started.";

pub(crate) fn delegation_uses_transcript_completeness_provenance(
    delegation: &DelegationRecord,
) -> bool {
    matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker
    ) || (delegation.mode == DelegationMode::Reviewer
        && matches!(
            delegation.status,
            DelegationStatus::Failed | DelegationStatus::Canceled
        )
        && delegation.review_result_schema_version.is_none())
}

fn delegation_is_legacy_unstarted_followup_cancel(delegation: &DelegationRecord) -> bool {
    delegation_uses_transcript_completeness_provenance(delegation)
        && delegation.status == DelegationStatus::Canceled
        && delegation
            .result
            .as_ref()
            .is_some_and(|result| result.summary == FOLLOWUP_CANCELED_BEFORE_START_SUMMARY)
}

fn delegation_is_legacy_canceled_with_unconfirmed_attribution(
    delegation: &DelegationRecord,
) -> bool {
    delegation_uses_transcript_completeness_provenance(delegation)
        && delegation.status == DelegationStatus::Canceled
        && !delegation.attempt.failed_without_output
        && !delegation.attempt.original_output_unavailable
        && !delegation_is_legacy_unstarted_followup_cancel(delegation)
        && delegation.result.as_ref().is_some_and(|result| {
            result.findings_incomplete.is_none()
                && !(delegation.mode == DelegationMode::Worker
                    && result.worker_output_unavailable == Some(true))
        })
}

fn delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(
    delegation: &DelegationRecord,
) -> bool {
    delegation.mode == DelegationMode::Reviewer
        && delegation.status == DelegationStatus::Failed
        && delegation.review_result_schema_version.is_none()
        && delegation.review_result_submission_attempt > 1
        && !delegation.attempt.failed_without_output
        && !delegation.attempt.original_output_unavailable
        && delegation.attempt.failed_output_message_id.is_none()
        && delegation
            .result
            .as_ref()
            .is_some_and(|result| result.findings_incomplete != Some(true))
}

pub(crate) fn delegation_result_output_is_summary_only(delegation: &DelegationRecord) -> bool {
    delegation.attempt.original_output_unavailable
        || (delegation.mode == DelegationMode::Worker
            && delegation
                .result
                .as_ref()
                .is_some_and(|result| result.worker_output_unavailable == Some(true)))
        || (delegation_uses_transcript_completeness_provenance(delegation)
            && (delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(delegation)
                || (delegation.status == DelegationStatus::Canceled
                    && (delegation_is_legacy_unstarted_followup_cancel(delegation)
                        || delegation_is_legacy_canceled_with_unconfirmed_attribution(
                            delegation,
                        )))))
}

fn delegation_original_output_availability_in_state(
    inner: &StateInner,
    delegation: &DelegationRecord,
) -> OriginalOutputAvailability {
    delegation_original_output_availability_in_state_before_prompt(inner, delegation, None)
}

fn delegation_original_output_availability_in_state_before_prompt(
    inner: &StateInner,
    delegation: &DelegationRecord,
    admitted_prompt: Option<&str>,
) -> OriginalOutputAvailability {
    if delegation.attempt.original_output_unavailable {
        return OriginalOutputAvailability::Unavailable;
    }
    if !delegation_uses_transcript_completeness_provenance(delegation) {
        return OriginalOutputAvailability::Available;
    }
    if delegation_is_legacy_unstarted_followup_cancel(delegation) {
        return OriginalOutputAvailability::Unavailable;
    }
    if delegation.mode == DelegationMode::Worker
        && delegation
            .result
            .as_ref()
            .is_some_and(|result| result.worker_output_unavailable == Some(true))
    {
        return OriginalOutputAvailability::Unavailable;
    }
    let Some(child) = inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|child_index| inner.sessions.get(child_index))
    else {
        return OriginalOutputAvailability::Unavailable;
    };
    let child_window_is_cold = child.is_local_session()
        && child.session.messages.len()
            < SESSION_IN_MEMORY_MESSAGE_LIMIT.min(session_message_count(child) as usize);
    if delegation_is_legacy_canceled_with_unconfirmed_attribution(delegation)
        || delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(delegation)
    {
        if child_window_is_cold
            || child.message_start_index > 0
            || child.session.messages.iter().any(|message| {
                assistant_delegation_result_candidate_raw_text(message)
                    .is_some_and(|raw| !raw.trim().is_empty() && !is_delegation_stop_marker(raw))
            })
        {
            return OriginalOutputAvailability::LegacyUnconfirmedAttribution;
        }
        return OriginalOutputAvailability::Unavailable;
    }
    if child_window_is_cold {
        // The output endpoint hydrates only the retained cold SQLite tail on
        // demand; never perform transcript I/O during fan-in rendering, and
        // warn conditionally because the cold tail's content is unchecked.
        return OriginalOutputAvailability::ColdUnchecked;
    }
    match delegation_child_authoritative_output_for_delegation_before_prompt(
        &child.session,
        delegation,
        admitted_prompt,
    ) {
        Some(output)
            if delegation.status == DelegationStatus::Canceled
                && is_delegation_stop_marker(output) =>
        {
            if latest_non_stop_current_turn_assistant_message_id_before_prompt(
                &child.session,
                admitted_prompt,
            )
            .is_some()
                || !child_current_turn_window_complete_before_prompt(child, admitted_prompt)
            {
                OriginalOutputAvailability::StopMarkerMasked
            } else if delegation.mode == DelegationMode::Reviewer
                && delegation.submitted_review_result.is_some()
            {
                OriginalOutputAvailability::Unavailable
            } else {
                OriginalOutputAvailability::Available
            }
        }
        Some(_) => OriginalOutputAvailability::Available,
        None => OriginalOutputAvailability::Unavailable,
    }
}

#[cfg(test)]
pub(crate) fn delegation_wait_result_section(delegation: &DelegationRecord) -> String {
    delegation_wait_result_section_parts(delegation, OriginalOutputAvailability::Available)
        .render(false, false)
}

fn delegation_wait_result_section_parts(
    delegation: &DelegationRecord,
    state_original_output_availability: OriginalOutputAvailability,
) -> DelegationWaitResultSectionParts {
    let normalized = delegation_result_for_record(delegation);
    let result = normalized.as_deref();
    let summary = result
        .map(|result| result.summary.trim())
        .filter(|summary| !summary.is_empty())
        .unwrap_or("No result summary was recorded.");
    let evidence = result.map_or_else(
        || "unavailable (no result was recorded)".to_owned(),
        |result| {
            let command_count = result.commands_run.len();
            let command_errors = result
                .commands_run
                .iter()
                .filter(|command| command.status == "error")
                .count();
            let command_unfinished = result
                .commands_run
                .iter()
                .filter(|command| !matches!(command.status.as_str(), "success" | "error"))
                .count();
            let inspected_count = result.files_inspected.len();
            format!("recorded commands: {command_count}; errors: {command_errors}; unfinished/unknown: {command_unfinished}; inspected files: {inspected_count}")
        },
    );
    let changed_files_lines = result
        .map(|result| {
            result
                .changed_files
                .iter()
                .map(|path| format!("- `{path}`"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let finding_count = result.map_or(0, |result| result.findings.len());
    let finding_severity_summary = result
        .map(|result| summarize_delegation_finding_severities(&result.findings))
        .unwrap_or_default();
    let finding_lines = result
        .map(|result| {
            result
                .findings
                .iter()
                .map(format_delegation_finding)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let notes_lines = result
        .map(|result| {
            result
                .notes
                .iter()
                .map(|note| format!("- {note}"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let worker_output_unavailable =
        result.is_some_and(|result| result.worker_output_unavailable == Some(true));
    let original_output_availability = if worker_output_unavailable
        || delegation.attempt.original_output_unavailable
        || state_original_output_availability == OriginalOutputAvailability::Unavailable
    {
        OriginalOutputAvailability::Unavailable
    } else if state_original_output_availability == OriginalOutputAvailability::Available
        && (delegation_is_legacy_canceled_with_unconfirmed_attribution(delegation)
            || delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(delegation))
    {
        OriginalOutputAvailability::LegacyUnconfirmedAttribution
    } else {
        state_original_output_availability
    };
    let findings_incomplete = result.is_some_and(|result| result.findings_incomplete == Some(true));
    let rendered_summary = if findings_incomplete {
        quote_markdown_block(summary)
    } else {
        summary.to_owned()
    };
    let pinned_reviewer_attempt = (delegation.mode == DelegationMode::Reviewer
        && delegation.review_result_submission_attempt > 0)
        .then_some(delegation.review_result_submission_attempt);
    let incomplete_line = if findings_incomplete {
        Some(if worker_output_unavailable {
            format!(
                "- Findings incomplete. The current-attempt worker transcript is unavailable on the host, so `termal_get_session_result` can only return the summary fallback; inspect child session `{}` separately if its transcript is available.",
                delegation.child_session_id
            )
        } else {
            match original_output_availability {
                OriginalOutputAvailability::Unavailable => format!(
                    "- Findings incomplete. The original child transcript is unavailable on the host (child session `{}` is no longer present or no longer retains the original output), so `termal_get_session_result` can only return the summary fallback.",
                    delegation.child_session_id
                ),
                OriginalOutputAvailability::ColdUnchecked => {
                    if let Some(attempt) = pinned_reviewer_attempt {
                        if delegation.status == DelegationStatus::Canceled {
                            format!(
                                "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); fetch `{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` first (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt}), check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains; for a canceled child, if paged output stops at the host cancellation marker instead of pre-stop output, inspect child session `{}` directly for any pre-stop findings).",
                                delegation.child_session_id,
                                delegation.id,
                                delegation.id,
                                delegation.child_session_id
                            )
                        } else {
                            format!(
                                "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); fetch `{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` first (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt}), check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains).",
                                delegation.child_session_id, delegation.id, delegation.id
                            )
                        }
                    } else if delegation.status == DelegationStatus::Canceled {
                        format!(
                            "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); try reading the original with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"outputOffset\":0,\"outputLimit\":4096}}` and page until `complete` (for a canceled child, if paged output stops at the host cancellation marker instead of pre-stop output, inspect child session `{}` directly for any pre-stop findings; `summaryFallback: true` means only the summary fallback remains in the retained cold tail).",
                            delegation.child_session_id, delegation.id, delegation.child_session_id
                        )
                    } else {
                        format!(
                            "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); try reading the original with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"outputOffset\":0,\"outputLimit\":4096}}` and page until `complete`, noting that `summaryFallback: true` means only the summary fallback remains in the retained cold tail.",
                            delegation.child_session_id, delegation.id
                        )
                    }
                }
                OriginalOutputAvailability::StopMarkerMasked => format!(
                    "- Findings incomplete. Pre-stop assistant output may exist before the host stop marker; paged `termal_get_session_result` output stops at the cancellation boundary, so inspect child session `{}` directly for any pre-stop findings.",
                    delegation.child_session_id
                ),
                OriginalOutputAvailability::LegacyUnconfirmedAttribution => {
                    let record_kind = if delegation.status == DelegationStatus::Canceled {
                        "legacy canceled record"
                    } else {
                        "legacy failed record"
                    };
                    format!(
                        "- Findings incomplete. Current-attempt attribution is unconfirmed for this {record_kind}, so `termal_get_session_result` can only return the summary fallback (`summaryFallback: true`); child session `{}` remains available on the host as transcript history with unconfirmed attempt attribution and can be inspected separately.",
                        delegation.child_session_id
                    )
                }
                OriginalOutputAvailability::Available => {
                    if let Some(attempt) = pinned_reviewer_attempt {
                        format!(
                            "- Findings incomplete. Read the original with `termal_get_session_result` by fetching `{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` first (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt}), checking `reviewAttemptProvenance.rawOutputAvailable`, and passing its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete`.",
                            delegation.id, delegation.id
                        )
                    } else {
                        format!(
                            "- Findings incomplete. Read the original with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"outputOffset\":0,\"outputLimit\":4096}}`, then page until `complete`.",
                            delegation.id
                        )
                    }
                }
            }
        })
    } else {
        None
    };

    let full_output_guidance = match original_output_availability {
        OriginalOutputAvailability::Unavailable => {
            if findings_incomplete {
                " Original child output is unavailable on the host (summary fallback only; findings may be incomplete).".to_owned()
            } else {
                " Original child output is unavailable on the host (summary fallback only).".to_owned()
            }
        }
        OriginalOutputAvailability::ColdUnchecked => {
            if delegation.status == DelegationStatus::Canceled {
                if findings_incomplete {
                    format!(
                        " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete` (for a canceled child, if paged output stops at the host cancellation marker, inspect child session `{}` directly for pre-stop output; if the original is no longer in the retained cold tail, the endpoint returns only the summary fallback (`summaryFallback: true`) and findings may be incomplete).",
                        delegation.child_session_id
                    )
                } else {
                    format!(
                        " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete` (for a canceled child, if paged output stops at the host cancellation marker, inspect child session `{}` directly for pre-stop output; returns summary fallback if the original is no longer in the retained cold tail).",
                        delegation.child_session_id
                    )
                }
            } else if findings_incomplete {
                " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete`, noting that if the original is no longer in the retained cold tail, the endpoint returns only the summary fallback (`summaryFallback: true`) and findings may be incomplete.".to_owned()
            } else {
                " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete` (returns summary fallback if the original is no longer in the retained cold tail).".to_owned()
            }
        }
        OriginalOutputAvailability::StopMarkerMasked => format!(
            " Paged output stops at the host cancellation marker; inspect child session `{}` directly for pre-stop output.",
            delegation.child_session_id
        ),
        OriginalOutputAvailability::LegacyUnconfirmedAttribution => {
            let record_kind = if delegation.status == DelegationStatus::Canceled {
                "legacy canceled record"
            } else {
                "legacy failed record"
            };
            format!(
                " Current-attempt attribution is unconfirmed for this {record_kind} (summary fallback only; findings may be incomplete); child session `{}` remains available on the host as transcript history with unconfirmed attempt attribution.",
                delegation.child_session_id
            )
        }
        OriginalOutputAvailability::Available => {
            " For full output add `\"outputOffset\":0` and `\"outputLimit\":4096`, then page with `nextOffsetBytes` until `complete`.".to_owned()
        }
    };
    let status_label = delegation_status_label(delegation.status);
    let recovery_selector = if let Some(attempt) = pinned_reviewer_attempt {
        format!(
            "`{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt})",
            delegation.id, delegation.id
        )
    } else {
        format!("`{{\"delegationId\":\"{}\"}}`", delegation.id)
    };
    let budgeted_full_output_guidance = if pinned_reviewer_attempt.is_some() {
        match original_output_availability {
            OriginalOutputAvailability::Available => {
                " For full output, fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete`.".to_owned()
            }
            OriginalOutputAvailability::ColdUnchecked => {
                if delegation.status == DelegationStatus::Canceled {
                    format!(
                        " Child transcript is cold on disk (not checked during fan-in); fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains; for a canceled child, if paged output stops at the host cancellation marker, inspect child session `{}` directly for pre-stop output).",
                        delegation.child_session_id
                    )
                } else {
                    " Child transcript is cold on disk (not checked during fan-in); fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains).".to_owned()
                }
            }
            _ => full_output_guidance.clone(),
        }
    } else {
        full_output_guidance.clone()
    };
    let pin_unbudgeted_header = delegation_uses_transcript_completeness_provenance(delegation)
        && pinned_reviewer_attempt.is_some();
    let unbudgeted_selector = if pin_unbudgeted_header {
        recovery_selector.as_str()
    } else {
        ""
    };
    let unbudgeted_full_output_guidance = if pin_unbudgeted_header {
        &budgeted_full_output_guidance
    } else {
        &full_output_guidance
    };
    let header_prefix = if pin_unbudgeted_header {
        format!(
            "### {} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {unbudgeted_selector}.{unbudgeted_full_output_guidance}",
            delegation.title, delegation.id, delegation.child_session_id
        )
    } else {
        format!(
            "### {} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\"}}`.{full_output_guidance}",
            delegation.title, delegation.id, delegation.child_session_id, delegation.id
        )
    };
    let budgeted_header_prefix = format!(
        "### {} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {recovery_selector}.{budgeted_full_output_guidance}",
        delegation.title, delegation.id, delegation.child_session_id
    );
    let compact_title = truncate_to_byte_limit_with_marker(
        delegation.title.clone(),
        FAN_IN_COMPACT_TITLE_BYTES,
        "...",
    );
    let compact_header_prefix = if pin_unbudgeted_header {
        format!(
            "### {compact_title} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {unbudgeted_selector}.{unbudgeted_full_output_guidance}",
            delegation.id, delegation.child_session_id
        )
    } else {
        format!(
            "### {compact_title} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\"}}`.{full_output_guidance}",
            delegation.id, delegation.child_session_id, delegation.id
        )
    };
    let budgeted_compact_header_prefix = format!(
        "### {compact_title} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {recovery_selector}.{budgeted_full_output_guidance}",
        delegation.id, delegation.child_session_id
    );
    let mut footer = String::new();
    if let Some(result) =
        result.filter(|result| result.base_revision.is_some() || result.worktree_path.is_some())
    {
        footer.push_str(&format!(
            "\n\nHost-recorded worker source (workspace locator, not a snapshot):\nBase revision: `{}`\nWorktree path: `{}`",
            result.base_revision.as_deref().unwrap_or("unavailable"),
            result.worktree_path.as_deref().unwrap_or("unavailable"),
        ));
    }
    if let Some(result) = result.filter(|result| {
        !result.observed_workspace_changes.is_empty()
            || result.observed_workspace_changes_omitted > 0
    }) {
        footer.push_str(&format!(
            "\n\nChanges observed in the workspace during the run (not attributed to the child): {} paths retained; {} additional paths omitted. Retrieve retained paths with `termal_get_session_result`.",
            result.observed_workspace_changes.len(), result.observed_workspace_changes_omitted,
        ));
    }
    // The child's prose is not the record: say what the tracker accepted.
    if let Some(evaluation) = delegation.acceptance_evaluation.as_ref() {
        footer.push_str("\n\n");
        footer.push_str(&acceptance_evaluation_outcome_line(evaluation));
    }
    DelegationWaitResultSectionParts {
        recovery_selector,
        header_prefix,
        compact_header_prefix,
        budgeted_header_prefix,
        budgeted_compact_header_prefix,
        findings_incomplete,
        raw_summary: summary.to_owned(),
        rendered_summary,
        incomplete_line,
        finding_lines,
        finding_lines_truncated: false,
        finding_count,
        finding_severity_summary,
        findings_condensed: false,
        changed_files_lines,
        changed_files_omitted_count: None,
        notes_lines,
        notes_omitted_count: None,
        footer,
    }
}

pub(crate) fn format_delegation_finding(finding: &DelegationFinding) -> String {
    let location = match (finding.file.as_deref(), finding.line) {
        (Some(file), Some(line)) => format!(" `{file}:{line}`"),
        (Some(file), None) => format!(" `{file}`"),
        (None, Some(line)) => format!(" line {line}"),
        (None, None) => String::new(),
    };
    format!("- {}{} - {}", finding.severity, location, finding.message)
}

pub(crate) fn delegation_status_label(status: DelegationStatus) -> &'static str {
    match status {
        DelegationStatus::Queued => "queued",
        DelegationStatus::Running => "running",
        DelegationStatus::Held => "held",
        DelegationStatus::Completed => "completed",
        DelegationStatus::Failed => "failed",
        DelegationStatus::Canceled => "canceled",
    }
}

fn delegation_prompt_write_policy(write_policy: &DelegationWritePolicy) -> String {
    match write_policy {
        DelegationWritePolicy::ReadOnly => {
            "Write policy: read-only. Do not edit, stage, commit, push, or otherwise mutate files."
                .to_owned()
        }
        DelegationWritePolicy::IsolatedWorktree {
            owned_paths,
            worktree_path,
            ..
        } => {
            let worktree_path = worktree_path.as_deref().unwrap_or("(pending)");
            let owned_paths = if owned_paths.is_empty() {
                "No owned paths were declared.".to_owned()
            } else {
                format!("Owned paths: {}.", owned_paths.join(", "))
            };
            format!(
                "Write policy: isolated worktree. You may write only inside the isolated worktree `{worktree_path}`. Do not edit, stage, commit, push, or otherwise mutate the parent workspace. {owned_paths}"
            )
        }
        DelegationWritePolicy::SharedWorktree { owned_paths } => {
            let owned_paths = if owned_paths.is_empty() {
                "No owned paths were declared.".to_owned()
            } else {
                format!("Owned paths: {}.", owned_paths.join(", "))
            };
            format!(
                "Write policy: shared worktree. Do not write outside declared ownership. {owned_paths}"
            )
        }
    }
}

// New cards use the same raw-detail, decorate-once boundary as updates.
pub(crate) fn add_parent_delegation_card_locked(
    inner: &mut StateInner,
    delegation: &DelegationRecord,
) -> Option<ParentDelegationCardDelta> {
    let Some(parent_index) = inner.find_session_index(&delegation.parent_session_id) else {
        return None;
    };
    let message_id = inner.next_message_id();
    let agent = ParallelAgentProgress {
        detail: Some(acceptance_card_detail(
            inner,
            delegation,
            &delegation_default_running_detail(delegation),
            false,
        )),
        id: delegation.id.clone(),
        source: ParallelAgentSource::Delegation,
        status: ParallelAgentStatus::Running,
        title: delegation.title.clone(),
    };
    let record = inner
        .session_mut_by_index(parent_index)
        .expect("parent session index should be valid");
    let message = Message::ParallelAgents {
        id: message_id.clone(),
        timestamp: stamp_now(),
        author: Author::Assistant,
        agents: vec![agent],
    };
    if let Some(preview) = message.preview_text() {
        record.session.preview = preview;
    }
    let message_index = push_message_on_record(record, message.clone());
    let session_seq = record.next_body_delta_seq(&message_id);
    Some(ParentDelegationCardDelta::Created {
        session_id: record.session.id.clone(),
        message_id,
        message_index: global_message_index(record, message_index),
        message_count: session_message_count(record),
        message,
        preview: record.session.preview.clone(),
        status: record.session.status,
        session_mutation_stamp: record.mutation_stamp,
        session_seq,
    })
}

/// Updates the parent parallel-agent card for a delegation lifecycle change.
///
/// The parent-card lookup key is `(parent_session, agent_id, source)`.
/// Tool-sourced rows can share the same visible id shape, but delegation
/// lifecycle updates only own rows whose source is `ParallelAgentSource::Delegation`.
/// See docs/features/agent-delegation-sessions.md and docs/architecture.md.
// `detail` is the raw run description; acceptance decoration is applied here exactly once.
pub(crate) fn update_parent_delegation_card_locked(
    inner: &mut StateInner,
    delegation: &DelegationRecord,
    status: ParallelAgentStatus,
    detail: String,
) -> Option<ParentDelegationCardDelta> {
    let detail = acceptance_card_detail(
        inner,
        delegation,
        &detail,
        matches!(
            status,
            ParallelAgentStatus::Completed | ParallelAgentStatus::Error
        ),
    );
    let Some(parent_index) = inner.find_session_index(&delegation.parent_session_id) else {
        return None;
    };
    let record = inner
        .session_mut_by_index(parent_index)
        .expect("parent session index should be valid");
    for message_index in (0..record.session.messages.len()).rev() {
        if !matches!(&record.session.messages[message_index], Message::ParallelAgents { agents, .. }
            if agents.iter().any(|agent| agent.id == delegation.id && agent.source == ParallelAgentSource::Delegation))
        {
            continue;
        }
        let Message::ParallelAgents { id, agents, .. } =
            &mut record.session.messages[message_index]
        else {
            continue;
        };
        let Some(agent) = agents.iter_mut().find(|agent| {
            agent.id == delegation.id && agent.source == ParallelAgentSource::Delegation
        }) else {
            continue;
        };
        agent.status = status;
        agent.detail = Some(detail);
        let agents = agents.clone();
        let preview = parallel_agents_preview_text(&agents);
        record.session.preview = preview.clone();
        let message_id = id.clone();
        let session_seq = record.next_body_delta_seq(&message_id);
        return Some(ParentDelegationCardDelta::Updated {
            session_id: record.session.id.clone(),
            message_id,
            message_index: global_message_index(record, message_index),
            message_count: session_message_count(record),
            agents,
            preview,
            session_mutation_stamp: record.mutation_stamp,
            session_seq,
        });
    }
    None
}

// Structured submission is authoritative; an open tracker write remains
// uncertain and must never be presented as a recorded evaluation.
pub(crate) fn delegation_submission_recorded(delegation: &DelegationRecord) -> bool {
    match delegation.mode {
        DelegationMode::Reviewer => delegation.submitted_review_result.is_some(),
        DelegationMode::Evaluator => {
            delegation
                .acceptance_evaluation
                .as_ref()
                .is_some_and(|target| {
                    matches!(
                        target.submission,
                        AcceptanceEvaluationSubmission::Recorded { .. }
                    )
                })
        }
        DelegationMode::Explorer | DelegationMode::Worker => false,
    }
}

pub(crate) fn refresh_delegation_from_child_locked(
    inner: &mut StateInner,
    delegation_index: usize,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?;
    if delegation_is_terminal(delegation.status) {
        return refresh_recorded_acceptance_result_locked(inner, delegation_index);
    }

    // A held attempt, one still admitting its prompt, or a follow-up whose turn
    // has not started has no provider outcome yet: report the attempt state and
    // read nothing else. An admitting child can read idle with no result (a
    // queued head admits before its promotion), which is not a finished turn.
    let followup_awaits_first_turn = delegation_followup_awaits_first_turn(inner, delegation);
    let attempt_change =
        sync_delegation_attempt_state_locked(inner, delegation_index, followup_awaits_first_turn);
    let attempt = &inner.delegations[delegation_index].attempt;
    if followup_awaits_first_turn || attempt.pending_start || attempt.hold.is_some() {
        return match attempt_change {
            DelegationAttemptChange::Changed => {
                delegation_attempt_delta_locked(inner, delegation_index)
            }
            DelegationAttemptChange::Unchanged | DelegationAttemptChange::DetailOnly => None,
        };
    }
    let delegation = inner.delegations[delegation_index].clone();

    let child_outcome = delegation_child_outcome(inner, &delegation.child_session_id);
    let child_outcome = acceptance_evaluator_terminal_outcome(inner, &delegation, child_outcome);
    if !matches!(&child_outcome, DelegationChildOutcome::Running) {
        if let Some(result) = delegation
            .submitted_review_result
            .as_ref()
            .filter(|result| {
                matches!(
                    result.status,
                    DelegationStatus::Completed | DelegationStatus::Failed
                )
            })
            .cloned()
        {
            // A validated submission is terminal truth; later child lifecycle
            // failure is transport metadata and must not overwrite its payload.
            let transport_error = post_submission_transport_error(&child_outcome);
            return terminalize_submitted_review_result_locked(
                inner,
                delegation_index,
                &delegation,
                result,
                transport_error,
            );
        }
        if delegation.mode == DelegationMode::Reviewer
            && let Some((count, deferred_refresh)) =
                inner.in_flight_delegation_review_submissions.get_mut(&(
                    delegation.id.clone(),
                    delegation.review_result_submission_attempt,
                ))
            && *count > 0
        {
            // A validated structured review submission is in flight between
            // validation and `record_delegation_review_submission`; defer
            // unstructured terminal settlement so waits cannot be consumed with
            // zero findings before the submission commits or drops, and mark a
            // coalesced refresh so `record_delegation_review_submission`
            // replays terminal promotion immediately on commit.
            *deferred_refresh = true;
            return match attempt_change {
                DelegationAttemptChange::Changed => {
                    delegation_attempt_delta_locked(inner, delegation_index)
                }
                DelegationAttemptChange::Unchanged | DelegationAttemptChange::DetailOnly => None,
            };
        }
    }
    match child_outcome {
        DelegationChildOutcome::Running => {
            if delegation.status == DelegationStatus::Running
                && attempt_change == DelegationAttemptChange::Changed
            {
                // Admitting, or released from a hold: announce the public
                // status even when the parent card already matches.
                return delegation_attempt_delta_locked(inner, delegation_index);
            }
            let running_detail = delegation_running_detail_locked(inner, &delegation);
            if delegation.status == DelegationStatus::Running {
                if parent_delegation_card_matches_locked(
                    inner,
                    &delegation,
                    ParallelAgentStatus::Running,
                    &running_detail,
                ) {
                    None
                } else {
                    let updated_at = stamp_now();
                    let status = public_delegation_status(&inner.delegations[delegation_index]);
                    let parent_card_delta = update_parent_delegation_card_locked(
                        inner,
                        &delegation,
                        ParallelAgentStatus::Running,
                        running_detail,
                    );
                    parent_card_delta.map(|parent_card_delta| DelegationLifecycleDelta::Updated {
                        delegation_id: delegation.id,
                        status,
                        updated_at,
                        hold: None,
                        parent_card_delta: Some(parent_card_delta),
                    })
                }
            } else {
                let updated_at = stamp_now();
                let record = inner.delegations.get_mut(delegation_index)?;
                record.status = DelegationStatus::Running;
                record.started_at.get_or_insert_with(|| updated_at.clone());
                inner.sync_running_read_only_delegation_index(delegation_index);
                inner.mark_delegation_mutated(delegation_index);
                let parent_card_delta = update_parent_delegation_card_locked(
                    inner,
                    &delegation,
                    ParallelAgentStatus::Running,
                    running_detail,
                );
                Some(DelegationLifecycleDelta::Updated {
                    delegation_id: delegation.id,
                    status: DelegationStatus::Running,
                    updated_at,
                    hold: None,
                    parent_card_delta,
                })
            }
        }
        DelegationChildOutcome::Completed {
            summary,
            findings,
            findings_incomplete,
            changed_files,
            files_inspected,
            commands_run,
            notes,
            source_message_id,
        } => {
            let completed_at = stamp_now();
            let unavailable = if delegation.mode == DelegationMode::Reviewer {
                Some((
                    "Reviewer completed without the required structured result. Inspect the full child output; TermAl did not classify this review as clean.",
                    "Structured review result was not submitted; findings are unavailable, not empty.",
                ))
            } else {
                acceptance_evaluator_unavailable_result(&delegation)
            };
            if let Some((unavailable_summary, unavailable_finding)) = unavailable {
                let mut unavailable_notes = vec![
                    "Human-readable child output remains available through paged full-output reads."
                        .to_owned(),
                ];
                if let Some(reason) = delegation.review_result_recovery_error.as_deref() {
                    unavailable_notes.push(format!(
                        "Durable structured review result was quarantined during recovery: {reason}"
                    ));
                }
                let mut result = DelegationResult {
                    base_revision: None,
                    worktree_path: None,
                    worker_output_unavailable: None,
                    original_output_unavailable: None,
                    reviewer_mcp_observations: Vec::new(),
                    delegation_id: delegation.id.clone(),
                    child_session_id: delegation.child_session_id.clone(),
                    status: DelegationStatus::Failed,
                    summary: unavailable_summary.to_owned(),
                    findings: vec![DelegationFinding {
                        severity: "Unavailable".to_owned(),
                        file: None,
                        line: None,
                        message: unavailable_finding.to_owned(),
                    }],
                    findings_incomplete: (delegation.mode == DelegationMode::Reviewer)
                        .then_some(true),
                    changed_files: Vec::new(),
                    observed_workspace_changes: Vec::new(),
                    observed_workspace_changes_omitted: 0,
                    files_inspected: Vec::new(),
                    commands_run: Vec::new(),
                    notes: unavailable_notes,
                };
                record_delegation_workspace_observations(inner, &delegation, &mut result);
                {
                    let record = inner.delegations.get_mut(delegation_index)?;
                    record.status = DelegationStatus::Failed;
                    record.queued_followup_prompt_id = None;
                    record.completed_at = Some(completed_at.clone());
                    clear_delegation_attempt_presentation(record);
                    record.attempt.failed_output_message_id =
                        if delegation.mode == DelegationMode::Reviewer {
                            source_message_id
                        } else {
                            None
                        };
                    record.attempt.failed_without_output = false;
                    record.attempt.original_output_unavailable = false;
                    record.result = Some(result.clone());
                    record.submitted_review_result = None;
                    record.review_result_schema_version = None;
                }
                inner.sync_running_read_only_delegation_index(delegation_index);
                inner.mark_delegation_mutated(delegation_index);
                settle_terminal_delegation_child_locked(
                    inner,
                    &delegation.child_session_id,
                    SessionStatus::Idle,
                    unavailable_summary,
                );
                let parent_card_delta = update_parent_delegation_card_locked(
                    inner,
                    &delegation,
                    ParallelAgentStatus::Error,
                    unavailable_summary.to_owned(),
                );
                return Some(DelegationLifecycleDelta::Failed {
                    delegation_id: delegation.id,
                    result,
                    failed_at: completed_at,
                    parent_card_delta,
                });
            }
            let mut result = DelegationResult {
                base_revision: None,
                worktree_path: None,
                worker_output_unavailable: None,
                original_output_unavailable: None,
                reviewer_mcp_observations: Vec::new(),
                delegation_id: delegation.id.clone(),
                child_session_id: delegation.child_session_id.clone(),
                status: DelegationStatus::Completed,
                summary,
                findings,
                findings_incomplete: Some(findings_incomplete),
                changed_files,
                observed_workspace_changes: Vec::new(),
                observed_workspace_changes_omitted: 0,
                files_inspected,
                commands_run,
                notes,
            };
            record_delegation_workspace_observations(inner, &delegation, &mut result);
            let public_summary = compact_delegation_public_summary(&result.summary);
            let parent_detail = delegation_result_card_detail(&delegation, &result);
            {
                let record = inner.delegations.get_mut(delegation_index)?;
                record.status = DelegationStatus::Completed;
                record.queued_followup_prompt_id = None;
                record.completed_at = Some(completed_at.clone());
                clear_delegation_attempt_presentation(record);
                record.attempt.failed_output_message_id = None;
                record.attempt.failed_without_output = false;
                record.attempt.original_output_unavailable = false;
                record.result = Some(result.clone());
                record.submitted_review_result = None;
                record.post_submission_transport_error = None;
                record.review_result_recovery_probe_attempt = None;
                record.review_result_recovery_error = None;
                record.review_result_schema_version = None;
            }
            inner.sync_running_read_only_delegation_index(delegation_index);
            inner.mark_delegation_mutated(delegation_index);
            settle_terminal_delegation_child_locked(
                inner,
                &delegation.child_session_id,
                SessionStatus::Idle,
                &public_summary,
            );
            let parent_card_delta = update_parent_delegation_card_locked(
                inner,
                &delegation,
                ParallelAgentStatus::Completed,
                parent_detail,
            );
            Some(DelegationLifecycleDelta::Completed {
                delegation_id: delegation.id,
                result,
                completed_at,
                parent_card_delta,
            })
        }
        DelegationChildOutcome::Failed {
            summary,
            findings,
            notes,
            findings_incomplete,
            source_message_id,
        } => {
            let confirmed_no_output =
                !findings_incomplete && source_message_id.is_none() && findings.is_empty();
            mark_delegation_failed_with_details_locked(
                inner,
                delegation_index,
                &summary,
                findings,
                notes,
                findings_incomplete,
                confirmed_no_output,
                false,
                source_message_id,
            )
        }
        DelegationChildOutcome::IdleWithoutResult {
            findings_incomplete,
            source_message_id,
        } => {
            let confirmed_no_output = !findings_incomplete && source_message_id.is_none();
            mark_delegation_failed_with_details_locked(
                inner,
                delegation_index,
                "child finished without a result packet",
                Vec::new(),
                Vec::new(),
                findings_incomplete,
                confirmed_no_output,
                false,
                source_message_id,
            )
        }
        DelegationChildOutcome::Missing => mark_delegation_failed_locked(
            inner,
            delegation_index,
            "delegation child session no longer exists",
        ),
    }
}

/// Re-arms a terminal delegation back to Running for a follow-up turn.
///
/// `refresh_delegation_from_child_locked` deliberately skips terminal delegations, so a
/// resumed follow-up needs this explicit transition: clear the prior terminal result and
/// completion timestamp, flip the record + parent card back to running, and re-track it as
/// a running read-only delegation. Mirrors the Running branch of the refresh with the
/// completion fields inverted.
pub(crate) fn rearm_terminal_delegation_for_followup_locked(
    inner: &mut StateInner,
    delegation_index: usize,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?.clone();
    let updated_at = stamp_now();
    let running_detail = delegation_running_detail_locked(inner, &delegation);
    {
        let record = inner.delegations.get_mut(delegation_index)?;
        record.status = DelegationStatus::Running;
        record.completed_at = None;
        record.result = None;
        record.submitted_review_result = None;
        record.post_submission_transport_error = None;
        record.review_result_recovery_probe_attempt = None;
        record.review_result_recovery_error = None;
        record.review_result_schema_version = None;
        record.attempt.failed_output_message_id = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.attempt.reviewer_mcp_observations.clear();
        if record.mode == DelegationMode::Reviewer {
            record.review_result_submission_attempt = record
                .review_result_submission_attempt
                .saturating_add(1)
                .max(1);
        }
        record.started_at = Some(updated_at.clone());
    }
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    // The re-armed attempt is reported as it stands: queued while its prompt
    // waits or admits, held if its child holds it, running once it runs.
    let followup_awaits_first_turn =
        delegation_followup_awaits_first_turn(inner, &inner.delegations[delegation_index]);
    sync_delegation_attempt_state_locked(inner, delegation_index, followup_awaits_first_turn);
    let status = public_delegation_status(&inner.delegations[delegation_index]);
    let hold = delegation_current_hold(&inner.delegations[delegation_index]).cloned();
    let parent_card_delta = update_parent_delegation_card_locked(
        inner,
        &delegation,
        ParallelAgentStatus::Running,
        running_detail,
    );
    Some(DelegationLifecycleDelta::Updated {
        delegation_id: delegation.id,
        status,
        updated_at,
        hold,
        parent_card_delta,
    })
}

pub(crate) fn delegation_running_detail_locked(
    inner: &StateInner,
    delegation: &DelegationRecord,
) -> String {
    inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|index| inner.sessions.get(index))
        .and_then(delegation_child_pending_interaction_detail)
        .unwrap_or_else(|| delegation_default_running_detail(delegation))
}

fn delegation_default_running_detail(delegation: &DelegationRecord) -> String {
    format!(
        "{} delegation in `{}` using {}{}",
        delegation_write_policy_label(&delegation.write_policy),
        delegation.cwd,
        delegation.agent.name(),
        delegation
            .model
            .as_deref()
            .map(|model| format!(" / {model}"))
            .unwrap_or_default()
    )
}

fn delegation_child_pending_interaction_detail(record: &SessionRecord) -> Option<String> {
    for message in record.session.messages.iter().rev() {
        if let Some(request) = message.pending_interaction_request() {
            return Some(format!(
                "{}: {}",
                request.child_waiting_prefix,
                compact_interaction_request_detail(request.title, request.detail)
            ));
        }
    }
    None
}

fn compact_interaction_request_detail(title: &str, detail: &str) -> String {
    let title = title.trim();
    let detail = detail.trim();
    let combined = match (title.is_empty(), detail.is_empty()) {
        (true, true) => "interaction request".to_owned(),
        (false, true) => title.to_owned(),
        (true, false) => detail.to_owned(),
        (false, false) => format!("{title}: {detail}"),
    };
    compact_delegation_public_summary(&combined)
}

fn delegation_child_cancel_reason_locked(
    inner: &StateInner,
    child_session_id: &str,
) -> Option<String> {
    inner
        .find_session_index(child_session_id)
        .and_then(|index| inner.sessions.get(index))
        .and_then(delegation_child_pending_interaction_detail)
        .map(|detail| format!("Delegation canceled. Last child state: {detail}"))
}

// `detail` is raw, matching the card writer's single acceptance-decoration boundary.
pub(crate) fn parent_delegation_card_matches_locked(
    inner: &StateInner,
    delegation: &DelegationRecord,
    status: ParallelAgentStatus,
    detail: &str,
) -> bool {
    let detail = acceptance_card_detail(
        inner,
        delegation,
        detail,
        matches!(
            status,
            ParallelAgentStatus::Completed | ParallelAgentStatus::Error
        ),
    );
    let Some(parent_index) = inner.find_session_index(&delegation.parent_session_id) else {
        return false;
    };
    let Some(parent) = inner.sessions.get(parent_index) else {
        return false;
    };
    parent.session.messages.iter().rev().any(|message| {
        let Message::ParallelAgents { agents, .. } = message else {
            return false;
        };
        agents.iter().any(|agent| {
            agent.id == delegation.id
                && agent.source == ParallelAgentSource::Delegation
                && agent.status == status
                && agent.detail.as_deref() == Some(detail.as_str())
        })
    })
}

pub(crate) fn detach_terminal_delegation_child_runtime_locked(
    inner: &mut StateInner,
    delegation_index: usize,
) -> DetachedDelegationChildRuntime {
    let Some(delegation) = inner.delegations.get(delegation_index) else {
        return DetachedDelegationChildRuntime::default();
    };
    if !delegation_is_terminal(delegation.status) {
        return DetachedDelegationChildRuntime::default();
    }
    let child_session_id = delegation.child_session_id.clone();
    let release_eligible = matches!(
        delegation.status,
        DelegationStatus::Completed | DelegationStatus::Failed
    ) && delegation.result.is_some();
    let terminal = delegation.clone();
    let mut detached = detach_delegation_child_runtime_locked(inner, &child_session_id, None);
    if release_eligible {
        if let Some(KillableRuntime::Codex(handle)) = &detached.runtime {
            if let Some(shared) = &handle.shared_session {
                if let Some(index) = inner.find_session_index(&child_session_id) {
                    let child = &mut inner.sessions[index];
                    if let Some(thread_id) = child.external_session_id.clone() {
                        let release = Arc::new(CodexDelegationRelease::for_child(
                            shared.clone(),
                            terminal.clone(),
                            CodexTerminalArchive::of_record(child),
                        ));
                        child.codex_delegation_release = Some(release.clone());
                        detached.codex_release = Some(CodexDelegationReleaseTicket {
                            release,
                            session_id: child_session_id,
                            thread_id,
                            runtime: shared.runtime.clone(),
                            armed: true,
                            terminal: terminal.clone(),
                        });
                    }
                }
            }
        }
    }
    if detached.codex_release.is_some() {
        // Transfer cleanup ownership at reservation, before any caller can
        // launch a second detach_async that outlives the release barrier.
        detached.runtime = None;
    }
    detached
}

pub(crate) fn reconcile_delegations_for_removed_session_locked(
    inner: &mut StateInner,
    removed_session_id: &str,
) -> RemovedSessionDelegationReconciliation {
    if inner.defer_source_observation_removal(removed_session_id) {
        return RemovedSessionDelegationReconciliation {
            lifecycle_deltas: Vec::new(),
            runtimes_to_kill: Vec::new(),
            codex_thread_ids_to_ignore: Vec::new(),
        };
    }
    let mut child_session_ids_to_remove = Vec::<String>::new();
    let mut pending_parent_session_ids = vec![removed_session_id.to_owned()];
    while let Some(parent_session_id) = pending_parent_session_ids.pop() {
        for delegation in inner.delegations.iter() {
            if delegation.parent_session_id == parent_session_id
                && delegation.child_session_id != removed_session_id
                && !child_session_ids_to_remove
                    .iter()
                    .any(|child_session_id| child_session_id == &delegation.child_session_id)
            {
                let child_session_id = delegation.child_session_id.clone();
                pending_parent_session_ids.push(child_session_id.clone());
                child_session_ids_to_remove.push(child_session_id);
            }
        }
    }

    let mut impacted = Vec::new();
    let mut terminal_unavailable_indices = Vec::new();
    for (index, delegation) in inner.delegations.iter_mut().enumerate() {
        if delegation_is_terminal(delegation.status) {
            if delegation_uses_transcript_completeness_provenance(delegation)
                && !delegation.attempt.original_output_unavailable
                && (delegation.child_session_id == removed_session_id
                    || child_session_ids_to_remove
                        .iter()
                        .any(|child_session_id| child_session_id == &delegation.child_session_id))
            {
                delegation.attempt.original_output_unavailable = true;
                terminal_unavailable_indices.push(index);
            }
            continue;
        }
        if delegation.child_session_id == removed_session_id {
            impacted.push((index, "delegation child session was removed", false));
        } else if delegation.parent_session_id == removed_session_id
            || child_session_ids_to_remove
                .iter()
                .any(|child_session_id| child_session_id == &delegation.parent_session_id)
        {
            impacted.push((index, "delegation parent session was removed", true));
        }
    }
    for index in terminal_unavailable_indices {
        inner.mark_delegation_mutated(index);
    }

    let mut deltas = Vec::new();
    let mut runtimes_to_kill = Vec::new();
    let mut codex_thread_ids_to_ignore = Vec::new();
    for (index, detail, removed_parent_session) in impacted {
        if let Some(delta) =
            mark_delegation_failed_for_lifecycle_locked(inner, index, detail, true, false, false)
        {
            deltas.push(if removed_parent_session {
                strip_parent_card_delta(delta)
            } else {
                delta
            });
        }
    }
    for child_session_id in child_session_ids_to_remove {
        let removed_child = remove_delegation_child_session_locked(inner, &child_session_id);
        if let Some(runtime) = removed_child.runtime {
            runtimes_to_kill.push(runtime);
        }
        if let Some(thread_id) = removed_child.codex_thread_id_to_ignore {
            codex_thread_ids_to_ignore.push(thread_id);
        }
    }
    RemovedSessionDelegationReconciliation {
        lifecycle_deltas: deltas,
        runtimes_to_kill,
        codex_thread_ids_to_ignore,
    }
}

pub(crate) fn mark_delegation_failed_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_failed_for_lifecycle_locked(
        inner,
        delegation_index,
        detail,
        false,
        false,
        false,
    )
}

pub(crate) fn mark_delegation_failed_before_start_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_failed_for_lifecycle_locked(
        inner,
        delegation_index,
        detail,
        false,
        true,
        durable_submission_present,
    )
}

fn mark_delegation_failed_for_lifecycle_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
    child_removed: bool,
    failed_before_start: bool,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?;
    let failed_before_start =
        failed_before_start || delegation_followup_awaits_first_turn(inner, delegation);
    let child = inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|child_index| inner.sessions.get(child_index));
    let tracks_transcript_completeness = matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker | DelegationMode::Reviewer
    );
    let submission_in_flight = delegation.mode == DelegationMode::Reviewer
        && inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation.id.clone(),
                delegation.review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
    let has_provisional_submission = delegation.mode == DelegationMode::Reviewer
        && (delegation.submitted_review_result.is_some()
            || durable_submission_present
            || submission_in_flight);
    let original_output_unavailable =
        tracks_transcript_completeness && (failed_before_start || child_removed || child.is_none());
    let preserve_before_start_fence_on_promotion = failed_before_start
        && tracks_transcript_completeness
        && !delegation_is_terminal(delegation.status)
        && delegation
            .submitted_review_result
            .as_ref()
            .is_some_and(|result| {
                matches!(
                    result.status,
                    DelegationStatus::Completed | DelegationStatus::Failed
                )
            });
    let (findings_incomplete, confirmed_no_output) = if !tracks_transcript_completeness {
        (false, false)
    } else if failed_before_start {
        if has_provisional_submission {
            (true, false)
        } else {
            (false, true)
        }
    } else if let Some(child) = child {
        let has_output =
            latest_non_stop_current_turn_assistant_message_id(&child.session).is_some();
        let confirmed_no_output =
            !has_output && !has_provisional_submission && child_current_turn_window_complete(child);
        (!confirmed_no_output, confirmed_no_output)
    } else {
        // Child session is absent, so output presence is unknown; fail closed.
        (true, false)
    };
    if preserve_before_start_fence_on_promotion {
        inner.delegations[delegation_index]
            .attempt
            .original_output_unavailable = true;
    }
    mark_delegation_failed_with_details_locked(
        inner,
        delegation_index,
        detail,
        Vec::new(),
        Vec::new(),
        findings_incomplete,
        confirmed_no_output,
        original_output_unavailable,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn mark_delegation_failed_with_details_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
    prose_findings: Vec<DelegationFinding>,
    worker_notes: Vec<String>,
    findings_incomplete: bool,
    confirmed_no_output: bool,
    original_output_unavailable: bool,
    failed_output_message_id: Option<String>,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?.clone();
    if delegation_is_terminal(delegation.status) {
        return None;
    }
    if let Some(result) = delegation
        .submitted_review_result
        .as_ref()
        .filter(|result| {
            matches!(
                result.status,
                DelegationStatus::Completed | DelegationStatus::Failed
            )
        })
        .cloned()
    {
        return terminalize_submitted_review_result_locked(
            inner,
            delegation_index,
            &delegation,
            result,
            Some(format!(
                "Child lifecycle failed after structured result submission: {}",
                detail.trim()
            )),
        );
    }
    let completed_at = stamp_now();
    let summary = detail.trim();
    let summary = if summary.is_empty() {
        "Delegation failed."
    } else {
        summary
    };
    let public_summary = compact_delegation_public_summary(summary);
    let mut recovery_notes = delegation
        .review_result_recovery_error
        .as_deref()
        .map(|reason| {
            vec![format!(
                "Durable structured review result was quarantined during recovery: {reason}"
            )]
        })
        .unwrap_or_default();
    if delegation.mode == DelegationMode::Worker {
        // These Notes came from the exact packet that selected the ordinary
        // failure. No independent scan may mix status and Notes from packets.
        // Missing-boundary handoff construction still clears them below.
        recovery_notes.extend(worker_notes);
    }
    let findings = if delegation.mode == DelegationMode::Reviewer {
        Vec::new()
    } else {
        prose_findings
    };
    let mut result = DelegationResult {
        base_revision: None,
        worktree_path: None,
        worker_output_unavailable: None,
        original_output_unavailable: None,
        reviewer_mcp_observations: Vec::new(),
        delegation_id: delegation.id.clone(),
        child_session_id: delegation.child_session_id.clone(),
        status: DelegationStatus::Failed,
        summary: summary.to_owned(),
        findings,
        findings_incomplete: Some(findings_incomplete),
        changed_files: Vec::new(),
        observed_workspace_changes: Vec::new(),
        observed_workspace_changes_omitted: 0,
        files_inspected: Vec::new(),
        commands_run: Vec::new(),
        notes: recovery_notes,
    };
    record_delegation_workspace_observations(inner, &delegation, &mut result);
    let tracks_transcript_completeness = matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker | DelegationMode::Reviewer
    );
    let submission_in_flight = delegation.mode == DelegationMode::Reviewer
        && inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation.id.clone(),
                delegation.review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
    let confirmed_no_output = confirmed_no_output
        && tracks_transcript_completeness
        && !findings_incomplete
        && !submission_in_flight
        && failed_output_message_id.is_none()
        && result.findings.is_empty()
        && result.worker_output_unavailable != Some(true);
    if !confirmed_no_output && tracks_transcript_completeness {
        result.findings_incomplete = Some(true);
    }
    let record = inner.delegations.get_mut(delegation_index)?;
    record.status = DelegationStatus::Failed;
    record.queued_followup_prompt_id = None;
    record.completed_at = Some(completed_at.clone());
    clear_delegation_attempt_presentation(record);
    record.attempt.failed_output_message_id = if tracks_transcript_completeness {
        failed_output_message_id
    } else {
        None
    };
    record.attempt.failed_without_output = confirmed_no_output;
    record.attempt.original_output_unavailable =
        tracks_transcript_completeness && original_output_unavailable;
    record.result = Some(result.clone());
    record.submitted_review_result = None;
    record.post_submission_transport_error = None;
    record.review_result_schema_version = None;
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    settle_terminal_delegation_child_locked(
        inner,
        &delegation.child_session_id,
        SessionStatus::Error,
        &public_summary,
    );
    let parent_card_delta = update_parent_delegation_card_locked(
        inner,
        &delegation,
        ParallelAgentStatus::Error,
        public_summary,
    );
    Some(DelegationLifecycleDelta::Failed {
        delegation_id: delegation.id,
        result,
        failed_at: completed_at,
        parent_card_delta,
    })
}

pub(crate) fn mark_delegation_canceled_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    reason: Option<String>,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_canceled_with_options_locked(inner, delegation_index, reason, false)
}

pub(crate) fn mark_delegation_canceled_with_options_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    reason: Option<String>,
    canceled_before_start: bool,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_canceled_with_options_and_submission_locked(
        inner,
        delegation_index,
        reason,
        canceled_before_start,
        false,
    )
}

pub(crate) fn mark_delegation_canceled_with_options_and_submission_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    reason: Option<String>,
    canceled_before_start: bool,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?.clone();
    if delegation_is_terminal(delegation.status) {
        return None;
    }
    let canceled_at = stamp_now();
    let raw_summary = reason.as_deref().unwrap_or("Delegation canceled.");
    let public_summary = compact_delegation_public_summary(raw_summary);
    let tracks_transcript_completeness = matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker | DelegationMode::Reviewer
    );
    let child = inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|child_index| inner.sessions.get(child_index));
    let submission_in_flight = delegation.mode == DelegationMode::Reviewer
        && inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation.id.clone(),
                delegation.review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
    let has_provisional_submission = delegation.mode == DelegationMode::Reviewer
        && (delegation.submitted_review_result.is_some()
            || durable_submission_present
            || submission_in_flight);
    let (findings_incomplete, confirmed_no_output, provisional_only_no_prose) =
        if !tracks_transcript_completeness {
            (None, false, false)
        } else if canceled_before_start {
            if has_provisional_submission {
                (Some(true), false, true)
            } else {
                (Some(false), true, false)
            }
        } else if let Some(child) = child {
            let has_prose_output =
                latest_non_stop_current_turn_assistant_message_id(&child.session).is_some();
            let window_complete = child_current_turn_window_complete(child);
            let confirmed_no_output =
                !has_prose_output && !has_provisional_submission && window_complete;
            let provisional_only_no_prose =
                has_provisional_submission && !has_prose_output && window_complete;
            (
                Some(!confirmed_no_output),
                confirmed_no_output,
                provisional_only_no_prose,
            )
        } else {
            // Child session is absent, so output presence is unknown; fail closed.
            (Some(true), false, false)
        };
    let child_absent = child.is_none();
    let mut result = DelegationResult {
        base_revision: None,
        worktree_path: None,
        worker_output_unavailable: None,
        original_output_unavailable: None,
        reviewer_mcp_observations: Vec::new(),
        delegation_id: delegation.id.clone(),
        child_session_id: delegation.child_session_id.clone(),
        status: DelegationStatus::Canceled,
        summary: raw_summary.to_owned(),
        findings: Vec::new(),
        findings_incomplete,
        changed_files: Vec::new(),
        observed_workspace_changes: Vec::new(),
        observed_workspace_changes_omitted: 0,
        files_inspected: Vec::new(),
        commands_run: Vec::new(),
        notes: Vec::new(),
    };
    record_delegation_workspace_observations(inner, &delegation, &mut result);
    let confirmed_no_output = tracks_transcript_completeness
        && ((canceled_before_start && !has_provisional_submission)
            || (confirmed_no_output && result.worker_output_unavailable != Some(true)));
    if !confirmed_no_output && tracks_transcript_completeness {
        result.findings_incomplete = Some(true);
    }
    let record = inner.delegations.get_mut(delegation_index)?;
    record.status = DelegationStatus::Canceled;
    record.queued_followup_prompt_id = None;
    record.completed_at = Some(canceled_at.clone());
    clear_delegation_attempt_presentation(record);
    record.attempt.failed_output_message_id = None;
    record.attempt.failed_without_output = confirmed_no_output;
    record.attempt.original_output_unavailable = tracks_transcript_completeness
        && (canceled_before_start
            || ((child_absent || provisional_only_no_prose) && !confirmed_no_output));
    record.result = Some(result);
    // Explicit user cancellation wins the lifecycle status, but an accepted
    // structured submission remains persisted for diagnostics and future
    // recovery; cancellation does not promote it into the terminal result.
    record.review_result_schema_version = None;
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    settle_terminal_delegation_child_locked(
        inner,
        &delegation.child_session_id,
        SessionStatus::Idle,
        &public_summary,
    );
    let parent_card_delta = update_parent_delegation_card_locked(
        inner,
        &delegation,
        ParallelAgentStatus::Error,
        public_summary,
    );
    Some(DelegationLifecycleDelta::Canceled {
        delegation_id: delegation.id,
        canceled_at,
        reason,
        parent_card_delta,
    })
}

pub(crate) fn settle_terminal_delegation_child_locked(
    inner: &mut StateInner,
    child_session_id: &str,
    status: SessionStatus,
    preview: &str,
) {
    clear_delegation_child_queue_locked(inner, child_session_id);
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return;
    };
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    child.session.status = status;
    child.session.preview = preview.to_owned();
}

fn clear_delegation_child_queue_locked(inner: &mut StateInner, child_session_id: &str) {
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return;
    };
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    child.queued_prompts.clear();
    sync_pending_prompts(child);
}

fn remove_delegation_child_session_locked(
    inner: &mut StateInner,
    child_session_id: &str,
) -> RemovedDelegationChildSession {
    if inner.defer_source_observation_removal(child_session_id) {
        return RemovedDelegationChildSession::default();
    }
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return RemovedDelegationChildSession::default();
    };
    let child = inner
        .sessions
        .get(child_index)
        .expect("child session index should be valid");
    let runtime = match &child.runtime {
        SessionRuntime::Claude(handle) => Some(KillableRuntime::Claude(handle.clone())),
        SessionRuntime::Codex(handle) => Some(KillableRuntime::Codex(handle.clone())),
        SessionRuntime::Acp(handle) => Some(KillableRuntime::Acp(handle.clone())),
        SessionRuntime::None => None,
    };
    let codex_thread_id_to_ignore = child
        .session
        .agent
        .supports_codex_prompt_settings()
        .then(|| child.external_session_id.clone())
        .flatten();
    inner.remove_session_at(child_index);
    RemovedDelegationChildSession {
        runtime,
        codex_thread_id_to_ignore,
    }
}

pub(crate) fn detach_delegation_child_runtime_locked(
    inner: &mut StateInner,
    child_session_id: &str,
    halted_marker_text: Option<&str>,
) -> DetachedDelegationChildRuntime {
    let halted_marker = halted_marker_text.map(|text| (inner.next_message_id(), text.to_owned()));
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return DetachedDelegationChildRuntime::default();
    };
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    let runtime = match &child.runtime {
        SessionRuntime::Claude(handle) => Some(KillableRuntime::Claude(handle.clone())),
        SessionRuntime::Codex(handle) => Some(KillableRuntime::Codex(handle.clone())),
        SessionRuntime::Acp(handle) => Some(KillableRuntime::Acp(handle.clone())),
        SessionRuntime::None => None,
    };
    // The detached runtime's turn, captured before it is retired.
    let ending_turn = child.active_turn_generation;
    child.clear_runtime();
    child.clear_runtime_reset();
    child.clear_runtime_stop();
    child.active_turn_mailbox_notification = None;
    child.active_turn_start_message_count = None;
    child.active_turn_file_changes.clear();
    child.active_turn_file_change_grace_deadline = None;
    let removed_head = handing_off_head(child);
    child.queued_prompts.clear();
    // The queue is gone, so a head promoted for its hand-off and any deferred
    // hand-off are retired unsent, and whatever the detached runtime never
    // acknowledged is ambiguous, all in this same write (prompt_delivery.rs).
    discard_deferred_stop_callbacks(child);
    settle_removed_handing_off_head(child, removed_head, QUEUE_REMOVAL_UNSENT_REASON);
    settle_retired_runtime_attempt(child, ending_turn);
    sync_pending_prompts(child);
    clear_all_pending_requests(child);
    let changed_message_indices = cancel_pending_interaction_messages(&mut child.session.messages);
    let created_marker = halted_marker.map(|(message_id, text)| {
        let message = Message::Text {
            attachments: Vec::new(),
            id: message_id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            text,
            expanded_text: None,
            source: None,
        };
        if let Some(preview) = message.preview_text() {
            child.session.preview = preview;
        }
        let message_index = push_message_on_record(child, message.clone());
        (message_index, message)
    });
    let session_id = child.session.id.clone();
    let message_count = session_message_count(child);
    let preview = child.session.preview.clone();
    let status = child.session.status;
    let session_mutation_stamp = child.mutation_stamp;
    let mut transcript_deltas = changed_message_indices
        .into_iter()
        .filter_map(|message_index| {
            let message = child.session.messages.get(message_index)?.clone();
            let session_seq = child.next_body_delta_seq(message.id());
            Some(DelegationChildTranscriptDelta::MessageUpdated {
                session_id: session_id.clone(),
                message_id: message.id().to_owned(),
                message_index: global_message_index(child, message_index),
                message_count,
                message,
                preview: preview.clone(),
                status,
                session_mutation_stamp,
                session_seq,
            })
        })
        .collect::<Vec<_>>();
    if let Some((message_index, message)) = created_marker {
        let session_seq = child.next_body_delta_seq(message.id());
        transcript_deltas.push(DelegationChildTranscriptDelta::MessageCreated {
            session_id,
            message_id: message.id().to_owned(),
            message_index: global_message_index(child, message_index),
            message_count,
            message,
            preview,
            status,
            session_mutation_stamp,
            session_seq,
        });
    }
    DetachedDelegationChildRuntime {
        codex_release: None,
        codex_compensation_session: None,
        runtime,
        transcript_deltas,
    }
}

pub(crate) fn strip_parent_card_delta(delta: DelegationLifecycleDelta) -> DelegationLifecycleDelta {
    match delta {
        DelegationLifecycleDelta::Updated {
            delegation_id,
            status,
            updated_at,
            hold,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Updated {
            delegation_id,
            status,
            updated_at,
            hold,
            parent_card_delta: None,
        },
        DelegationLifecycleDelta::Completed {
            delegation_id,
            result,
            completed_at,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Completed {
            delegation_id,
            result,
            completed_at,
            parent_card_delta: None,
        },
        DelegationLifecycleDelta::Failed {
            delegation_id,
            result,
            failed_at,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Failed {
            delegation_id,
            result,
            failed_at,
            parent_card_delta: None,
        },
        DelegationLifecycleDelta::Canceled {
            delegation_id,
            canceled_at,
            reason,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Canceled {
            delegation_id,
            canceled_at,
            reason,
            parent_card_delta: None,
        },
    }
}

pub(crate) fn delegation_is_terminal(status: DelegationStatus) -> bool {
    matches!(
        status,
        DelegationStatus::Completed | DelegationStatus::Failed | DelegationStatus::Canceled
    )
}

pub(crate) fn validate_delegation_cwd_input(cwd: &str) -> Result<(), ApiError> {
    if cwd.chars().count() > MAX_DELEGATION_CWD_CHARS {
        return Err(ApiError::bad_request(format!(
            "delegation cwd must be at most {MAX_DELEGATION_CWD_CHARS} characters"
        )));
    }
    #[cfg(windows)]
    {
        let trimmed = cwd.trim();
        let path = FsPath::new(trimmed);
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
            match prefix.kind() {
                std::path::Prefix::Disk(_) if !path.is_absolute() => {
                    return Err(ApiError::bad_request(
                        "delegation cwd cannot be a drive-relative Windows path",
                    ));
                }
                std::path::Prefix::VerbatimDisk(_) if !path.is_absolute() => {
                    return Err(ApiError::bad_request(
                        "delegation cwd cannot be a drive-relative Windows path",
                    ));
                }
                std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _) => {
                    return Err(ApiError::bad_request("delegation cwd cannot be a UNC path"));
                }
                std::path::Prefix::DeviceNS(_) => {
                    return Err(ApiError::bad_request(
                        "delegation cwd cannot be a Windows device namespace path",
                    ));
                }
                std::path::Prefix::Verbatim(prefix) => {
                    let prefix = prefix.to_string_lossy();
                    if prefix.eq_ignore_ascii_case("GLOBALROOT")
                        || prefix.eq_ignore_ascii_case("Mup")
                    {
                        return Err(ApiError::bad_request(
                            "delegation cwd cannot be a Windows device namespace path",
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    let _ = cwd;
    Ok(())
}

/// A read-only Codex child runs in Codex's read-only sandbox on every
/// platform. On Windows that sandbox cannot start the Store-packaged
/// PowerShell 7, so a read-only session runs on an app-server of its own
/// whose shell is Windows PowerShell 5.1 (`shared_codex_profile.rs`).
fn delegation_codex_sandbox_mode(write_policy: &DelegationWritePolicy) -> CodexSandboxMode {
    match write_policy {
        DelegationWritePolicy::ReadOnly => CodexSandboxMode::ReadOnly,
        DelegationWritePolicy::IsolatedWorktree { .. } => CodexSandboxMode::WorkspaceWrite,
        DelegationWritePolicy::SharedWorktree { .. } => CodexSandboxMode::WorkspaceWrite,
    }
}

pub(crate) fn prepare_isolated_delegation_worktree(
    source_cwd: &str,
    requested_worktree_path: Option<&str>,
    delegation_id: &str,
    worker_base: Option<&str>,
) -> Result<PreparedIsolatedWorktree, ApiError> {
    if let Some(path) = requested_worktree_path {
        validate_delegation_cwd_input(path)?;
    }
    let source_cwd_path = fs::canonicalize(FsPath::new(source_cwd))
        .map(|path| normalize_user_facing_path(&path))
        .map_err(|err| {
            ApiError::bad_request(format!(
                "delegation cwd `{source_cwd}` could not be resolved: {err}"
            ))
        })?;
    let (source_repo_root, source_common_dir) =
        resolve_git_repo_root_and_common_dir(&source_cwd_path)?.ok_or_else(|| {
            ApiError::bad_request("isolatedWorktree delegation requires a git repository")
        })?;
    let source_repo_root = fs::canonicalize(&source_repo_root)
        .map(|path| normalize_user_facing_path(&path))
        .map_err(|err| {
            ApiError::internal(format!(
                "failed to canonicalize git repo root {}: {err}",
                source_repo_root.display()
            ))
        })?;
    let relative_cwd = source_cwd_path
        .strip_prefix(&source_repo_root)
        .map_err(|_| {
            ApiError::bad_request(format!(
                "delegation cwd `{}` must stay inside git repository `{}`",
                source_cwd_path.display(),
                source_repo_root.display()
            ))
        })?
        .to_path_buf();

    let worktree_root =
        resolve_isolated_worktree_root(requested_worktree_path, &source_repo_root, delegation_id)?;

    ensure_isolated_worktree_target_available(&worktree_root)?;
    if let Some(base) = worker_base {
        let prepared = prepare_committed_worker_worktree_with_common_dir(
            &source_repo_root,
            source_common_dir.as_deref(),
            &worktree_root,
            &relative_cwd,
            base,
        )?;
        let mut cleanup_guard =
            IsolatedWorktreeCleanupGuard::new(&source_repo_root, &worktree_root);
        record_delegation_worktree_owner(&worktree_root, delegation_id)?;
        cleanup_guard.disarm();
        return Ok(prepared);
    }
    let staged_patch = git_repo_output(
        &source_repo_root,
        &["diff", "--cached", "--binary"],
        "failed to collect staged git diff for isolated worktree",
    )?;
    let unstaged_patch = git_repo_output(
        &source_repo_root,
        &["diff", "--binary"],
        "failed to collect unstaged git diff for isolated worktree",
    )?;
    let untracked_files = git_repo_output(
        &source_repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        "failed to collect untracked files for isolated worktree",
    )?;
    validate_isolated_worktree_no_untracked_files(&untracked_files)?;
    validate_isolated_worktree_patch_size(&staged_patch, &unstaged_patch)?;

    create_detached_git_worktree_with_common_dir(
        &source_repo_root,
        source_common_dir.as_deref(),
        &worktree_root,
        "HEAD",
    )?;
    let mut cleanup_guard = IsolatedWorktreeCleanupGuard::new(&source_repo_root, &worktree_root);
    record_delegation_worktree_owner(&worktree_root, delegation_id)?;
    if git_patch_has_content(&staged_patch) {
        run_git_repo_command_with_input(
            &worktree_root,
            &["apply", "--index", "--binary"],
            &staged_patch,
            "failed to apply staged git diff to isolated worktree",
        )?;
    }
    if git_patch_has_content(&unstaged_patch) {
        run_git_repo_command_with_input(
            &worktree_root,
            &["apply", "--binary"],
            &unstaged_patch,
            "failed to apply unstaged git diff to isolated worktree",
        )?;
    }

    cleanup_guard.disarm();
    let child_cwd = normalize_user_facing_path(&worktree_root.join(relative_cwd));
    Ok(PreparedIsolatedWorktree {
        child_cwd: child_cwd.to_string_lossy().into_owned(),
        source_repo_root: source_repo_root.to_string_lossy().into_owned(),
        worktree_root: worktree_root.to_string_lossy().into_owned(),
        base_revision: None,
    })
}

/// Where an isolated delegation's worktree goes: by default
/// `<source repo>/.worktrees/d-<first twelve hex digits of the id>`, otherwise
/// the requested path. Either way it lies strictly inside the source
/// repository, outside its `.git`, in a directory Git ignores, so the parent's
/// status and dirty-state capture never see it
/// (delegation_worktree_location.rs).
fn resolve_isolated_worktree_root(
    path: Option<&str>,
    source_repo_root: &FsPath,
    delegation_id: &str,
) -> Result<PathBuf, ApiError> {
    let requested_path = match path.map(str::trim).filter(|value| !value.is_empty()) {
        Some(path) => resolve_requested_path(path)?,
        None => source_repo_root
            .join(DELEGATION_WORKTREES_DIR)
            .join(delegation_worktree_folder_name(delegation_id)),
    };
    let worktree_root = canonicalize_path_with_existing_ancestor(&requested_path)?;
    let relative = isolated_worktree_relative_path(source_repo_root, &worktree_root)?;
    ensure_isolated_worktree_ignored(source_repo_root, &relative)?;
    Ok(worktree_root)
}

fn ensure_isolated_worktree_target_available(worktree_root: &FsPath) -> Result<(), ApiError> {
    match fs::metadata(worktree_root) {
        Ok(metadata) if !metadata.is_dir() => Err(ApiError::bad_request(format!(
            "isolated worktree path `{}` must be a directory",
            worktree_root.display()
        ))),
        Ok(_) => {
            let mut entries = fs::read_dir(worktree_root).map_err(|err| {
                ApiError::internal(format!(
                    "failed to inspect isolated worktree path {}: {err}",
                    worktree_root.display()
                ))
            })?;
            if entries.next().is_some() {
                return Err(ApiError::bad_request(format!(
                    "isolated worktree path `{}` must be empty or not exist",
                    worktree_root.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ApiError::internal(format!(
            "failed to inspect isolated worktree path {}: {err}",
            worktree_root.display()
        ))),
    }
}

#[cfg(test)]
pub(crate) fn create_detached_git_worktree(
    source_repo_root: &FsPath,
    worktree_root: &FsPath,
    revision: &str,
) -> Result<(), ApiError> {
    create_detached_git_worktree_with_common_dir(source_repo_root, None, worktree_root, revision)
}

pub(crate) fn create_detached_git_worktree_with_common_dir(
    source_repo_root: &FsPath,
    common_dir: Option<&str>,
    worktree_root: &FsPath,
    revision: &str,
) -> Result<(), ApiError> {
    refuse_worktree_beyond_git_path_limit_with_common_dir(
        source_repo_root,
        worktree_root,
        common_dir,
    )?;
    let parent = worktree_root.parent().ok_or_else(|| {
        ApiError::bad_request(format!(
            "isolated worktree path `{}` is invalid",
            worktree_root.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        ApiError::internal(format!(
            "failed to create isolated worktree parent {}: {err}",
            parent.display()
        ))
    })?;

    let output = git_command()
        .arg("-C")
        .arg(source_repo_root)
        .args(["worktree", "add", "--detach", "--"])
        .arg(worktree_root)
        .arg(revision)
        .output()
        .map_err(|err| ApiError::internal(format!("failed to create git worktree: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = extract_git_command_error(&output);
    if detail.is_empty() {
        Err(ApiError::bad_request(
            "failed to create isolated git worktree",
        ))
    } else {
        Err(ApiError::bad_request(format!(
            "failed to create isolated git worktree: {detail}"
        )))
    }
}

pub(crate) fn git_repo_output(
    repo_root: &FsPath,
    args: &[&str],
    error_context: &str,
) -> Result<Vec<u8>, ApiError> {
    let output = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let detail = extract_git_command_error(&output);
    if detail.is_empty() {
        Err(ApiError::bad_request(error_context))
    } else {
        Err(ApiError::bad_request(format!("{error_context}: {detail}")))
    }
}

fn run_git_repo_command_with_input(
    repo_root: &FsPath,
    args: &[&str],
    input: &[u8],
    error_context: &str,
) -> Result<(), ApiError> {
    let mut child = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err(ApiError::internal(format!(
            "{error_context}: failed to open git stdin"
        )));
    };
    stdin
        .write_all(input)
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    drop(stdin);

    let output = child
        .wait_with_output()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = extract_git_command_error(&output);
    if detail.is_empty() {
        Err(ApiError::bad_request(error_context))
    } else {
        Err(ApiError::bad_request(format!("{error_context}: {detail}")))
    }
}

fn git_patch_has_content(patch: &[u8]) -> bool {
    patch.iter().any(|byte| !byte.is_ascii_whitespace())
}

fn validate_isolated_worktree_patch_size(
    staged_patch: &[u8],
    unstaged_patch: &[u8],
) -> Result<(), ApiError> {
    validate_isolated_worktree_patch_size_bytes(staged_patch.len(), unstaged_patch.len())
}

pub(crate) fn validate_isolated_worktree_patch_size_bytes(
    staged_patch_bytes: usize,
    unstaged_patch_bytes: usize,
) -> Result<(), ApiError> {
    let total = staged_patch_bytes
        .checked_add(unstaged_patch_bytes)
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "isolated worktree dirty-state patch is too large; limit is {MAX_ISOLATED_WORKTREE_PATCH_BYTES} bytes"
            ))
        })?;
    if total > MAX_ISOLATED_WORKTREE_PATCH_BYTES {
        return Err(ApiError::bad_request(format!(
            "isolated worktree dirty-state patch is {total} bytes; limit is {MAX_ISOLATED_WORKTREE_PATCH_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_isolated_worktree_no_untracked_files(untracked_files: &[u8]) -> Result<(), ApiError> {
    let mut paths = untracked_files
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }

    paths.sort();
    let mut listed_paths = paths.iter().take(5).cloned().collect::<Vec<_>>();
    if paths.len() > listed_paths.len() {
        listed_paths.push(format!("and {} more", paths.len() - listed_paths.len()));
    }
    Err(ApiError::bad_request(format!(
        "isolatedWorktree delegation cannot materialize untracked files yet; stage, stash, or remove untracked file(s): {}",
        listed_paths.join(", ")
    )))
}

pub(crate) enum DelegationChildOutcome {
    Running,
    Completed {
        summary: String,
        findings: Vec<DelegationFinding>,
        findings_incomplete: bool,
        changed_files: Vec<String>,
        files_inspected: Vec<String>,
        commands_run: Vec<DelegationCommandResult>,
        notes: Vec<String>,
        source_message_id: Option<String>,
    },
    Failed {
        summary: String,
        findings: Vec<DelegationFinding>,
        notes: Vec<String>,
        findings_incomplete: bool,
        source_message_id: Option<String>,
    },
    IdleWithoutResult {
        findings_incomplete: bool,
        source_message_id: Option<String>,
    },
    Missing,
}

pub(crate) struct ParsedDelegationResult {
    pub(crate) status: DelegationStatus,
    pub(crate) summary: String,
    pub(crate) findings: Vec<DelegationFinding>,
    pub(crate) findings_incomplete: bool,
    pub(crate) files_inspected: Vec<String>,
    pub(crate) notes: Vec<String>,
}

pub(crate) fn delegation_child_outcome(
    inner: &StateInner,
    child_session_id: &str,
) -> DelegationChildOutcome {
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return DelegationChildOutcome::Missing;
    };
    let child = &inner.sessions[child_index];
    // A held authorization has not produced a provider outcome. Polling must
    // not mistake Idle (or a previous follow-up result) for completion/failure.
    if child.orchestrator_auto_dispatch_blocked
        && child
            .queued_prompts
            .front()
            .is_some_and(QueuedPromptRecord::has_stored_history)
    {
        return DelegationChildOutcome::Running;
    }
    match child.session.status {
        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping => {
            if !matches!(child.runtime, SessionRuntime::None) || !child.is_local_session() {
                return DelegationChildOutcome::Running;
            }
            delegation_child_result_for_status(child).unwrap_or_else(|| {
                let source_message_id =
                    latest_non_stop_current_turn_assistant_message_id(&child.session);
                let findings_incomplete =
                    source_message_id.is_some() || !child_current_turn_window_complete(child);
                DelegationChildOutcome::Failed {
                    summary: delegation_child_missing_runtime_summary(child),
                    findings: Vec::new(),
                    notes: Vec::new(),
                    findings_incomplete,
                    source_message_id,
                }
            })
        }
        SessionStatus::Error => {
            // Runtime wrappers can surface a generic child-session error after
            // the reviewer already wrote a well-formed result packet. For this
            // error state, trust only the latest assistant candidate so an older
            // packet followed by newer error text cannot mask the real failure.
            // When an earlier current-turn packet is superseded by trailing
            // error text, preserve Failed and the terminal error summary while
            // pinning the newest parseable current-turn packet only if it
            // carries recognized findings so full-output paging does not hide
            // them behind the trailing error text.
            delegation_child_result_for_status(child).unwrap_or_else(|| {
                let findings_incomplete =
                    latest_non_stop_current_turn_assistant_message_id(&child.session).is_some()
                        || !child_current_turn_window_complete(child);
                let source_message_id =
                    latest_assistant_delegation_result_with_message_id(&child.session, false)
                        .and_then(|(result, message_id)| {
                            (!result.findings.is_empty())
                                .then_some(message_id)
                                .flatten()
                        });
                DelegationChildOutcome::Failed {
                    summary: child.session.preview.clone(),
                    findings: Vec::new(),
                    notes: Vec::new(),
                    findings_incomplete,
                    source_message_id,
                }
            })
        }
        SessionStatus::Idle => delegation_child_result_for_status(child).unwrap_or_else(|| {
            let source_message_id =
                latest_non_stop_current_turn_assistant_message_id(&child.session);
            let findings_incomplete =
                source_message_id.is_some() || !child_current_turn_window_complete(child);
            DelegationChildOutcome::IdleWithoutResult {
                findings_incomplete,
                source_message_id,
            }
        }),
    }
}

// Keep result provenance consistent for lifecycle settlement and evaluator
// presentation. Error trusts only the latest candidate; Idle and lost-runtime
// settlement can find an explicit packet before trailing runtime text within
// the current turn and pin that selected message so full-output paging returns
// the exact packet whose findings were dropped.
pub(crate) fn delegation_child_result_for_status(
    child: &SessionRecord,
) -> Option<DelegationChildOutcome> {
    match child.session.status {
        SessionStatus::Error => delegation_child_latest_result_outcome(child),
        SessionStatus::Idle => delegation_child_result_outcome(child, true),
        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping => {
            delegation_child_result_outcome(child, false)
        }
    }
}

fn delegation_child_result_outcome(
    child: &SessionRecord,
    synthesize_plain_output: bool,
) -> Option<DelegationChildOutcome> {
    let (result, source_message_id) = latest_assistant_delegation_result_with_message_id(
        &child.session,
        synthesize_plain_output,
    )?;
    Some(delegation_child_outcome_from_result(
        child,
        result,
        source_message_id,
    ))
}

fn delegation_child_latest_result_outcome(child: &SessionRecord) -> Option<DelegationChildOutcome> {
    let (result, source_message_id) =
        latest_assistant_message_delegation_result_with_message_id(&child.session)?;
    Some(delegation_child_outcome_from_result(
        child,
        result,
        source_message_id,
    ))
}

fn delegation_child_outcome_from_result(
    child: &SessionRecord,
    result: ParsedDelegationResult,
    source_message_id: Option<String>,
) -> DelegationChildOutcome {
    if result.status == DelegationStatus::Failed {
        let findings_incomplete = result.findings_incomplete || !result.findings.is_empty();
        return DelegationChildOutcome::Failed {
            summary: result.summary,
            findings: result.findings,
            notes: result.notes,
            findings_incomplete,
            source_message_id,
        };
    }

    DelegationChildOutcome::Completed {
        summary: result.summary,
        findings: result.findings,
        findings_incomplete: result.findings_incomplete,
        changed_files: child_workspace_observed_changes(&child.session),
        files_inspected: result.files_inspected,
        commands_run: child_commands_run(&child.session),
        notes: result.notes,
        source_message_id,
    }
}

fn delegation_child_missing_runtime_summary(child: &SessionRecord) -> String {
    format!(
        "{} session exited before the active turn completed",
        child.session.agent.name()
    )
}

pub(crate) struct DelegationWriteScope {
    pub(crate) title: String,
    pub(crate) project_id: Option<String>,
    pub(crate) workdir: String,
}

#[derive(Clone, Copy)]
enum DelegationWriteScopeMode {
    Project,
    Approval,
}

struct DelegationWriteTarget {
    project_id: Option<String>,
    workdir: Option<String>,
}

struct LocalProjectWriteScope {
    project_id: String,
    root_path: String,
}

pub(crate) struct DelegationWriteBlock {
    pub(crate) title: Option<String>,
}

fn append_local_project_write_targets(
    write_targets: &mut Vec<DelegationWriteTarget>,
    local_projects: &[LocalProjectWriteScope],
) {
    let mut inferred_targets = Vec::new();
    for target in write_targets.iter() {
        if let Some(project_id) = target.project_id.as_deref() {
            if let Some(project) = local_projects
                .iter()
                .find(|project| project.project_id == project_id)
            {
                inferred_targets.push(DelegationWriteTarget {
                    project_id: Some(project.project_id.clone()),
                    workdir: Some(project.root_path.clone()),
                });
            }
        }

        let Some(workdir) = target.workdir.as_deref() else {
            continue;
        };
        // A workdir in a Git tree of its own nested in the project, such as an
        // isolated delegation worktree under `.worktrees/`, is not the project.
        for project in local_projects.iter().filter(|project| {
            path_contains(&project.root_path, FsPath::new(workdir))
                && !nested_independent_git_tree(
                    FsPath::new(&project.root_path),
                    FsPath::new(workdir),
                )
        }) {
            inferred_targets.push(DelegationWriteTarget {
                project_id: Some(project.project_id.clone()),
                workdir: Some(project.root_path.clone()),
            });
        }
    }
    write_targets.extend(inferred_targets);
}

pub(crate) fn read_only_session_delegation_block_locked(
    inner: &StateInner,
    session_id: Option<&str>,
) -> Option<DelegationWriteBlock> {
    let session_id = normalize_optional_identifier(session_id)?;
    let session_index = inner.find_visible_session_index(session_id)?;
    let record = inner.sessions.get(session_index)?;
    let delegation_id = record.session.parent_delegation_id.as_deref()?;
    match inner
        .delegations
        .iter()
        .find(|delegation| delegation.id == delegation_id)
    {
        Some(delegation)
            if !delegation_is_terminal(delegation.status)
                && delegation.write_policy == DelegationWritePolicy::ReadOnly =>
        {
            Some(DelegationWriteBlock {
                title: Some(delegation.title.clone()),
            })
        }
        Some(_) => None,
        None => {
            // Production paths should not leave a child session pointing at a
            // missing delegation. If that anomaly appears, keep writes blocked
            // and use fallback wording so the stale link is visible.
            Some(DelegationWriteBlock { title: None })
        }
    }
}

pub(crate) fn delegation_write_scope_matches(
    scope: &DelegationWriteScope,
    project_id: Option<&str>,
    workdir: Option<&str>,
) -> bool {
    if project_id.is_some_and(|project_id| scope.project_id.as_deref() == Some(project_id)) {
        return true;
    }
    let scope_workdir = scope.workdir.trim();
    if scope_workdir.is_empty() {
        return false;
    }
    workdir.is_some_and(|workdir| {
        // Match both directions: callers writing inside the delegated tree and
        // callers targeting a broader ancestor of the delegated tree are blocked.
        // A Git tree of its own nested in the delegated tree is not part of it.
        (path_contains(scope_workdir, FsPath::new(workdir))
            && !nested_independent_git_tree(FsPath::new(scope_workdir), FsPath::new(workdir)))
            || path_contains(workdir, FsPath::new(scope_workdir))
    })
}

/// Whether `inner` lies in a Git tree of its own nested under `outer`, such as
/// an isolated delegation worktree in the repository's `.worktrees/`: the
/// nearest directory from `inner` up to, but not including, `outer` that holds
/// a `.git` marker is a valid Git boundary. Files there are not part of
/// `outer`'s tree. Anything that cannot be confirmed counts as part of it.
/// Inspects the filesystem, so callers hold no state lock.
fn nested_independent_git_tree(outer: &FsPath, inner: &FsPath) -> bool {
    let outer = normalize_path_best_effort(outer);
    let inner = normalize_path_best_effort(inner);
    if inner == outer || !inner.starts_with(&outer) {
        return false;
    }
    for directory in inner
        .ancestors()
        .take_while(|path| *path != outer.as_path())
    {
        // Only a directory holds a Git marker: a file target, or a path not
        // created yet, is judged by the directories that contain it.
        if !directory.is_dir() {
            continue;
        }
        match fs::metadata(directory.join(".git")) {
            // Only a linked worktree is a tree of its own. A submodule or a
            // nested repository is part of the tree that contains it.
            Ok(metadata) if metadata.is_file() => {
                return delegation_git_boundary::is_valid(directory, false).unwrap_or(false)
                    && linked_worktree_git_dir(directory)
                        .is_some_and(|git_dir| git_dir.join("commondir").is_file());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return false,
        }
    }
    false
}

/// The Git directory a `.git` file in `directory` names.
fn linked_worktree_git_dir(directory: &FsPath) -> Option<PathBuf> {
    let text = fs::read_to_string(directory.join(".git")).ok()?;
    let path = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    Some(directory.join(path))
}

fn delegation_approval_scope_matches(scope: &DelegationWriteScope, workdir: Option<&str>) -> bool {
    let scope_workdir = scope.workdir.trim();
    let Some(workdir) = workdir.filter(|_| !scope_workdir.is_empty()) else {
        return false;
    };
    let reviewed = normalize_path_best_effort(FsPath::new(scope_workdir));
    let target = normalize_path_best_effort(FsPath::new(workdir));
    if target.starts_with(&reviewed) {
        // A Git tree of its own nested in the reviewed one, such as an
        // isolated delegation worktree, is not under review.
        return !nested_independent_git_tree(&reviewed, &target);
    }
    if !reviewed.starts_with(&target) {
        return false;
    }

    // Reviews often live in independent worktrees nested under the main checkout.
    // Their Git boundary does not freeze approvals in the containing checkout.
    // This filesystem inspection happens after the state snapshot lock is released.
    for directory in reviewed
        .ancestors()
        .take_while(|path| *path != target.as_path())
    {
        match fs::metadata(directory.join(".git")) {
            Ok(metadata) if metadata.is_file() || metadata.is_dir() => {
                return match delegation_git_boundary::is_valid(directory, metadata.is_dir()) {
                    Ok(valid) => !valid,
                    Err(err) => {
                        eprintln!("delegation approval Git boundary validation failed: {err}");
                        true
                    }
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            // An unreadable or unusual marker cannot establish an independent tree.
            Err(err) => {
                eprintln!("delegation approval Git boundary inspection failed: {err}");
                return true;
            }
            Ok(_) => return true,
        }
    }
    true
}

pub(crate) fn delegated_child_dispatch_is_blocked_locked(
    inner: &StateInner,
    session_index: usize,
) -> bool {
    let Some(record) = inner.sessions.get(session_index) else {
        return false;
    };
    let Some(delegation_id) = record.session.parent_delegation_id.as_deref() else {
        return false;
    };
    inner
        .delegations
        .iter()
        .find(|delegation| {
            delegation.id == delegation_id && delegation.child_session_id == record.session.id
        })
        .is_some_and(|delegation| delegation_is_terminal(delegation.status))
}

#[cfg(test)]
pub(crate) fn latest_assistant_delegation_result(
    session: &Session,
    synthesize_plain_output: bool,
) -> Option<ParsedDelegationResult> {
    latest_assistant_delegation_result_with_message_id(session, synthesize_plain_output)
        .map(|(result, _)| result)
}

fn latest_assistant_delegation_result_with_message_id(
    session: &Session,
    synthesize_plain_output: bool,
) -> Option<(ParsedDelegationResult, Option<String>)> {
    // Walk back through assistant messages and parse each candidate. The agent
    // is asked to put `## Result` last, but realistic runtimes can append a
    // trailing chunk after the result packet (status text, diff summary, etc.).
    // Stopping at the latest assistant message would misclassify those runs as
    // `IdleWithoutResult`; instead, keep scanning until we find a parseable
    // packet.
    let mut latest_assistant_output = None;
    for message in session.messages.iter().rev() {
        // A resumed delegation keeps its transcript. Never let a new follow-up
        // turn fall back to an older turn's valid packet: if the current turn
        // produced plain output, synthesize that output after reaching its
        // user-prompt boundary instead.
        if message.user_prompt_text().is_some() {
            break;
        }
        let Some(text) = assistant_delegation_result_candidate_text(message) else {
            continue;
        };
        if let Some(result) = parse_delegation_result_packet(&text) {
            return Some((result, Some(message.id().to_owned())));
        }
        latest_assistant_output.get_or_insert(text);
    }
    if !synthesize_plain_output {
        return None;
    }
    // Plain-output synthesis is only for idle children whose turn reached a
    // normal stop without emitting a result packet. Active/approval children
    // with no runtime still need the missing-runtime failure path.
    latest_assistant_output
        .as_deref()
        .and_then(synthesize_delegation_result_from_assistant_output)
        .map(|result| (result, None))
}

pub(crate) fn child_current_turn_window_complete(child: &SessionRecord) -> bool {
    child_current_turn_window_complete_before_prompt(child, None)
}

fn child_current_turn_window_complete_before_prompt(
    child: &SessionRecord,
    admitted_prompt: Option<&str>,
) -> bool {
    child.message_start_index == 0
        || child.session.messages.iter().any(|message| {
            message.user_prompt_text().is_some()
                && !admitted_prompt.is_some_and(|id| message.id() == id)
        })
}

pub(crate) fn latest_non_stop_current_turn_assistant_message_id(
    session: &Session,
) -> Option<String> {
    latest_non_stop_current_turn_assistant_message_id_before_prompt(session, None)
}

fn latest_non_stop_current_turn_assistant_message_id_before_prompt(
    session: &Session,
    admitted_prompt: Option<&str>,
) -> Option<String> {
    for message in session.messages.iter().rev() {
        if admitted_prompt.is_some_and(|id| message.id() == id)
            && message.user_prompt_text().is_some()
        {
            continue;
        }
        if message.user_prompt_text().is_some() {
            break;
        }
        if let Some(text) = assistant_delegation_result_candidate_text(message)
            && !is_delegation_stop_marker(&text)
        {
            return Some(message.id().to_owned());
        }
    }
    None
}

fn latest_assistant_message_delegation_result_with_message_id(
    session: &Session,
) -> Option<(ParsedDelegationResult, Option<String>)> {
    // Unlike the idle/completed path, errored children must not scan past the
    // latest assistant candidate: if that latest candidate is non-result text,
    // any earlier result packet is stale relative to the terminal error.
    for message in session.messages.iter().rev() {
        if message.user_prompt_text().is_some() {
            break;
        }
        let Some(text) = assistant_delegation_result_candidate_text(message) else {
            continue;
        };
        return parse_delegation_result_packet(&text)
            .map(|result| (result, Some(message.id().to_owned())));
    }
    None
}

fn assistant_delegation_result_candidate_text(message: &Message) -> Option<String> {
    assistant_delegation_result_candidate_raw_text(message).and_then(non_empty_trimmed)
}

fn assistant_delegation_result_candidate_raw_text(message: &Message) -> Option<&str> {
    match message {
        Message::Text {
            author: Author::Assistant,
            text,
            ..
        } => Some(text.as_str()),
        Message::Markdown {
            author: Author::Assistant,
            markdown,
            title,
            ..
        } => (!markdown.trim().is_empty())
            .then_some(markdown.as_str())
            .or_else(|| (!title.trim().is_empty()).then_some(title.as_str())),
        Message::SubagentResult {
            author: Author::Assistant,
            summary,
            title,
            ..
        } => (!summary.trim().is_empty())
            .then_some(summary.as_str())
            .or_else(|| (!title.trim().is_empty()).then_some(title.as_str())),
        Message::Diff {
            author: Author::Assistant,
            summary,
            ..
        } => Some(summary.as_str()),
        _ => None,
    }
    .filter(|value| !value.trim().is_empty())
}

/// Returns the authoritative current-turn output for a settled delegation.
/// For `Failed` records whose settlement pinned an exact current-turn message
/// (an explicit `Status: failed` packet followed by trailing text, or partial
/// non-stop prose before a user-stop marker on a stopped-Idle or lost-runtime
/// child), returns that exact message within the current prompt boundary; all
/// other cases delegate to `delegation_child_output_before_prompt`'s
/// latest-only fence.
pub(crate) fn delegation_child_authoritative_output_for_delegation<'a>(
    session: &'a Session,
    delegation: &DelegationRecord,
) -> Option<&'a str> {
    delegation_child_authoritative_output_for_delegation_before_prompt(session, delegation, None)
}

pub(crate) fn delegation_child_authoritative_output_for_delegation_before_prompt<'a>(
    session: &'a Session,
    delegation: &DelegationRecord,
    admitted_prompt: Option<&str>,
) -> Option<&'a str> {
    if delegation.status == DelegationStatus::Failed
        && let Some(message_id) = delegation.attempt.failed_output_message_id.as_deref()
    {
        return delegation_child_current_turn_assistant_message_before_prompt(
            session,
            message_id,
            admitted_prompt,
        );
    }
    delegation_child_output_before_prompt(session, delegation.status, admitted_prompt)
}

fn delegation_child_current_turn_assistant_message_before_prompt<'a>(
    session: &'a Session,
    message_id: &str,
    admitted_prompt: Option<&str>,
) -> Option<&'a str> {
    for message in session.messages.iter().rev() {
        if admitted_prompt.is_some_and(|id| message.id() == id)
            && message.user_prompt_text().is_some()
        {
            continue;
        }
        if message.user_prompt_text().is_some() {
            break;
        }
        if message.id() != message_id {
            continue;
        }
        let raw_text = assistant_delegation_result_candidate_raw_text(message)?;
        if !raw_text.trim().is_empty() && !is_delegation_stop_marker(raw_text) {
            return Some(raw_text);
        }
        return None;
    }
    None
}

/// Returns the same current-turn assistant candidate that owns the compact
/// delegation result, but without the result-summary truncation. Failed and
/// canceled children use only their latest candidate so an older successful
/// packet cannot mask newer terminal output.
pub(crate) fn delegation_child_output_before_prompt<'a>(
    session: &'a Session,
    status: DelegationStatus,
    admitted_prompt: Option<&str>,
) -> Option<&'a str> {
    let mut latest_assistant_output = None;
    for message in session.messages.iter().rev() {
        if admitted_prompt.is_some_and(|id| message.id() == id)
            && message.user_prompt_text().is_some()
        {
            continue;
        }
        if message.user_prompt_text().is_some() {
            break;
        }
        let Some(raw_text) = assistant_delegation_result_candidate_raw_text(message) else {
            continue;
        };
        if latest_assistant_output.is_none() {
            latest_assistant_output = Some(raw_text);
            if matches!(
                status,
                DelegationStatus::Failed | DelegationStatus::Canceled
            ) {
                break;
            }
        }
        if parse_delegation_result_packet(raw_text).is_some() {
            return Some(raw_text);
        }
    }
    latest_assistant_output
}

pub(crate) fn default_delegation_result_output_page_bytes() -> usize {
    DEFAULT_DELEGATION_RESULT_OUTPUT_PAGE_BYTES
}

pub(crate) struct DelegationResultOutputPage {
    pub(crate) output: String,
    pub(crate) next_offset_bytes: Option<usize>,
}

pub(crate) fn validate_delegation_result_output_page(limit_bytes: usize) -> Result<(), ApiError> {
    if limit_bytes < MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES {
        return Err(ApiError::bad_request(format!(
            "delegation result output limitBytes must be at least {MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES}"
        )));
    }
    if limit_bytes > MAX_DELEGATION_RESULT_OUTPUT_PAGE_BYTES {
        return Err(ApiError::bad_request(format!(
            "delegation result output limitBytes must be at most {MAX_DELEGATION_RESULT_OUTPUT_PAGE_BYTES}"
        )));
    }
    Ok(())
}

pub(crate) fn delegation_result_output_page(
    output: &str,
    offset_bytes: usize,
    limit_bytes: usize,
) -> Result<DelegationResultOutputPage, ApiError> {
    if offset_bytes > output.len() {
        return Err(ApiError::bad_request(format!(
            "delegation result output offsetBytes must be at most {}",
            output.len()
        )));
    }
    if !output.is_char_boundary(offset_bytes) {
        return Err(ApiError::bad_request(
            "delegation result output offsetBytes must be a UTF-8 boundary",
        ));
    }
    let mut end = offset_bytes.saturating_add(limit_bytes).min(output.len());
    while end > offset_bytes && !output.is_char_boundary(end) {
        end -= 1;
    }
    let next_offset_bytes = (end < output.len()).then_some(end);
    Ok(DelegationResultOutputPage {
        output: output[offset_bytes..end].to_owned(),
        next_offset_bytes,
    })
}

pub(crate) fn compact_delegation_public_summary(summary: &str) -> String {
    let compact = summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let compact = if compact.is_empty() {
        "Delegation updated.".to_owned()
    } else {
        compact
    };
    truncate_chars(&compact, MAX_DELEGATION_PUBLIC_SUMMARY_CHARS)
}

pub(crate) fn compact_delegation_result_summary(summary: &str) -> String {
    truncate_chars(summary, MAX_DELEGATION_RESULT_SUMMARY_CHARS)
}

pub(crate) fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut end = 0;
    for (count, (index, ch)) in value.char_indices().enumerate() {
        if count == max_chars {
            return format!("{}...", &value[..end]);
        }
        end = index + ch.len_utf8();
    }
    value.to_owned()
}

pub(crate) fn truncate_to_byte_limit_with_marker(
    mut value: String,
    max_bytes: usize,
    marker: &str,
) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    if marker.len() >= max_bytes {
        let mut end = max_bytes;
        while end > 0 && !marker.is_char_boundary(end) {
            end -= 1;
        }
        return marker[..end].to_owned();
    }

    let mut end = max_bytes - marker.len();
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.push_str(marker);
    value
}

// FileChanges comes from the workspace watcher, not a record of who wrote.
// Writing delegations retain the legacy changedFiles contract for now.
pub(crate) fn child_workspace_observed_changes(session: &Session) -> Vec<String> {
    let mut files = BTreeSet::new();
    for message in &session.messages {
        if let Message::FileChanges { files: entries, .. } = message {
            for entry in entries {
                files.insert(entry.path.clone());
            }
        }
    }
    files.into_iter().collect()
}

pub(crate) fn delegation_result_for_record(
    record: &DelegationRecord,
) -> Option<std::borrow::Cow<'_, DelegationResult>> {
    let result = record.result.as_ref()?;
    let mut result = delegation_result_for_policy(result, &record.write_policy);
    if record.mode == DelegationMode::Worker
        && result.worker_output_unavailable == Some(true)
        && !result.findings.is_empty()
    {
        // Legacy Worker records persisted with an unavailable transcript must
        // not expose unattributed findings at compact delivery.
        result.to_mut().findings.clear();
    }
    let transcript_provenance = delegation_uses_transcript_completeness_provenance(record);
    let has_provisional_submission =
        record.mode == DelegationMode::Reviewer && record.submitted_review_result.is_some();
    let legacy_unstarted_followup_cancel = delegation_is_legacy_unstarted_followup_cancel(record);
    let prose_incomplete = transcript_provenance
        && (result.status == DelegationStatus::Completed
            || (result.status == DelegationStatus::Failed
                && (!record.attempt.failed_without_output || has_provisional_submission))
            || (result.status == DelegationStatus::Canceled
                && ((!record.attempt.failed_without_output && !legacy_unstarted_followup_cancel)
                    || has_provisional_submission)));
    if prose_incomplete && result.findings_incomplete != Some(true) {
        // Ordinary prose-derived Explorer/Worker results and unstructured
        // Reviewer failures or cancellations without recorded no-output
        // provenance cannot certify finding exhaustiveness at compact delivery.
        // Keep the stored record intact.
        result.to_mut().findings_incomplete = Some(true);
    } else if legacy_unstarted_followup_cancel
        && !has_provisional_submission
        && result.findings_incomplete.is_none()
    {
        result.to_mut().findings_incomplete = Some(false);
    }
    let desired_original_unavailable = (record.attempt.original_output_unavailable
        || (transcript_provenance
            && (legacy_unstarted_followup_cancel
                || delegation_is_legacy_canceled_with_unconfirmed_attribution(record)
                || delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(record)
                || (record.mode == DelegationMode::Worker
                    && result.worker_output_unavailable == Some(true))
                || result.original_output_unavailable == Some(true))))
    .then_some(true);
    if result.original_output_unavailable != desired_original_unavailable {
        result.to_mut().original_output_unavailable = desired_original_unavailable;
    }
    Some(result)
}

pub(crate) fn delegation_result_for_record_in_state<'a>(
    inner: &StateInner,
    record: &'a DelegationRecord,
) -> Option<std::borrow::Cow<'a, DelegationResult>> {
    delegation_result_for_record_in_state_before_prompt(inner, record, None)
}

pub(crate) fn delegation_result_for_record_in_state_before_prompt<'a>(
    inner: &StateInner,
    record: &'a DelegationRecord,
    admitted_prompt: Option<&str>,
) -> Option<std::borrow::Cow<'a, DelegationResult>> {
    let mut result = delegation_result_for_record(record)?;
    let availability = delegation_original_output_availability_in_state_before_prompt(
        inner,
        record,
        admitted_prompt,
    );
    let desired_original_unavailable = matches!(
        availability,
        OriginalOutputAvailability::Unavailable
            | OriginalOutputAvailability::LegacyUnconfirmedAttribution
    )
    .then_some(true);
    if result.original_output_unavailable != desired_original_unavailable {
        result.to_mut().original_output_unavailable = desired_original_unavailable;
    }
    if result.findings_incomplete == Some(true)
        && matches!(
            record.status,
            DelegationStatus::Canceled | DelegationStatus::Failed
        )
    {
        let note = match availability {
            OriginalOutputAvailability::StopMarkerMasked
                if record.status == DelegationStatus::Canceled =>
            {
                Some(format!(
                    "Pre-stop assistant output may exist before the host stop marker; paged termal_get_session_result output returns only the cancellation boundary, so inspect child session `{}` directly for any pre-stop findings.",
                    record.child_session_id
                ))
            }
            OriginalOutputAvailability::ColdUnchecked
                if record.status == DelegationStatus::Canceled =>
            {
                Some(format!(
                    "Child session `{}` has a cold transcript (not checked during compact read); for a canceled child, if paged termal_get_session_result output stops at the host cancellation marker instead of pre-stop output, inspect child session `{}` directly for any pre-stop findings (`summaryFallback: true` means only the summary fallback remains in the retained cold tail).",
                    record.child_session_id, record.child_session_id
                ))
            }
            OriginalOutputAvailability::LegacyUnconfirmedAttribution => {
                let record_kind = if record.status == DelegationStatus::Canceled {
                    "legacy canceled record"
                } else {
                    "legacy failed record"
                };
                Some(format!(
                    "Current-attempt attribution is unconfirmed for this {record_kind}, so termal_get_session_result returns only the summary fallback (`summaryFallback: true`); child session `{}` remains available on the host as transcript history with unconfirmed attempt attribution and can be inspected separately.",
                    record.child_session_id
                ))
            }
            OriginalOutputAvailability::Available
            | OriginalOutputAvailability::Unavailable
            | OriginalOutputAvailability::StopMarkerMasked
            | OriginalOutputAvailability::ColdUnchecked => None,
        };
        if let Some(note) = note
            && !result.notes.iter().any(|existing| existing == &note)
        {
            result.to_mut().notes.push(note);
        }
    }
    Some(result)
}

pub(crate) fn delegation_record_for_client_in_state(
    inner: &StateInner,
    record: &DelegationRecord,
) -> DelegationRecord {
    let mut client = record.clone();
    if let Some(result) = delegation_result_for_record_in_state(inner, record) {
        client.result = Some(result.into_owned());
    }
    client
}

fn quote_markdown_block(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Older read-only packets persisted watcher paths as changedFiles. Reclassify
/// those at the read boundary, accounting for omitted paths without rewriting history.
pub(crate) fn delegation_result_for_policy<'a>(
    result: &'a DelegationResult,
    policy: &DelegationWritePolicy,
) -> std::borrow::Cow<'a, DelegationResult> {
    if *policy != DelegationWritePolicy::ReadOnly
        || (result.changed_files.is_empty() && result.observed_workspace_changes.is_empty())
    {
        return std::borrow::Cow::Borrowed(result);
    }
    let mut normalized = result.clone();
    let mut observed: BTreeSet<_> = normalized.observed_workspace_changes.into_iter().collect();
    observed.extend(std::mem::take(&mut normalized.changed_files));
    normalized.observed_workspace_changes = observed.into_iter().collect();
    bound_delegation_workspace_observations(&mut normalized);
    std::borrow::Cow::Owned(normalized)
}

/// Snapshot observations when the result settles, including structured reviews
/// and unsuccessful children. Later API reads never pull in post-run writes.
pub(crate) fn record_delegation_workspace_observations(
    inner: &StateInner,
    delegation: &DelegationRecord,
    result: &mut DelegationResult,
) {
    result.reviewer_mcp_observations = delegation.attempt.reviewer_mcp_observations.clone();
    if delegation.mode == DelegationMode::Worker {
        record_worker_handoff(inner, delegation, result);
        return;
    }
    if delegation.write_policy != DelegationWritePolicy::ReadOnly {
        return;
    }
    let mut observed: BTreeSet<_> = std::mem::take(&mut result.observed_workspace_changes)
        .into_iter()
        .collect();
    observed.extend(std::mem::take(&mut result.changed_files));
    if let Some(index) = inner.find_session_index(&delegation.child_session_id) {
        let child = &inner.sessions[index];
        observed.extend(child_workspace_observed_changes(&child.session));
        // Removal can settle a child before its normal turn-end transcript flush.
        observed.extend(child.active_turn_file_changes.keys().cloned());
    }
    result.observed_workspace_changes = observed.into_iter().collect();
    bound_delegation_workspace_observations(result);
}

pub(crate) const MAX_DELEGATION_OBSERVED_PATHS: usize = 200;
pub(crate) const MAX_DELEGATION_OBSERVED_PATH_BYTES: usize = 16 * 1024;

pub(crate) fn is_zero_count(count: &usize) -> bool {
    *count == 0
}

pub(crate) fn bound_delegation_workspace_observations(result: &mut DelegationResult) {
    let mut bytes = 0;
    let mut retained = 0;
    // Count encoded bytes so even control characters in a filename stay bounded.
    for path in &result.observed_workspace_changes {
        let encoded_bytes = serde_json::to_string(path)
            .expect("path is JSON serializable")
            .len()
            + 1;
        if retained == MAX_DELEGATION_OBSERVED_PATHS
            || bytes + encoded_bytes > MAX_DELEGATION_OBSERVED_PATH_BYTES
        {
            break;
        }
        bytes += encoded_bytes;
        retained += 1;
    }
    result.observed_workspace_changes_omitted = result
        .observed_workspace_changes_omitted
        .saturating_add(result.observed_workspace_changes.len() - retained);
    result.observed_workspace_changes.truncate(retained);
}

fn child_commands_run(session: &Session) -> Vec<DelegationCommandResult> {
    session
        .messages
        .iter()
        .filter_map(|message| {
            if let Message::Command {
                command, status, ..
            } = message
            {
                Some(DelegationCommandResult {
                    command: command.clone(),
                    status: status.label().to_owned(),
                })
            } else {
                None
            }
        })
        .collect()
}

pub(crate) fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn ensure_delegation_capacity(
    inner: &StateInner,
    parent_session_id: &str,
    mode: DelegationMode,
    write_policy: &DelegationWritePolicy,
) -> Result<(), ApiError> {
    let limit =
        if mode == DelegationMode::Reviewer && *write_policy == DelegationWritePolicy::ReadOnly {
            MAX_RUNNING_DELEGATIONS_FOR_READ_ONLY_REVIEWER
        } else {
            MAX_RUNNING_DELEGATIONS_PER_PARENT
        };
    let active = active_delegation_count_for_parent(inner, parent_session_id);
    if active >= limit {
        return Err(ApiError::conflict(format!(
            "parent session already has {active} active delegations; this request's limit is {limit}. \
             Wait for an existing delegation to become terminal or use fan-in, then retry with the same frozen input."
        )));
    }
    Ok(())
}

fn active_delegation_count_for_parent(inner: &StateInner, parent_session_id: &str) -> usize {
    inner
        .delegations
        .iter()
        .filter(|delegation| {
            delegation.parent_session_id == parent_session_id
                && !delegation_is_terminal(delegation.status)
        })
        .count()
}

fn delegation_depth_for_parent(inner: &StateInner, parent_session_id: &str) -> usize {
    let mut depth = 0;
    let mut current_session_id = parent_session_id;
    let mut seen = HashSet::new();
    while let Some(parent_delegation_id) = inner
        .sessions
        .iter()
        .find(|record| record.session.id == current_session_id)
        .and_then(|record| record.session.parent_delegation_id.as_deref())
    {
        if !seen.insert(parent_delegation_id.to_owned()) {
            break;
        }
        let Some(parent_delegation) = inner
            .delegations
            .iter()
            .find(|delegation| delegation.id == parent_delegation_id)
        else {
            break;
        };
        depth += 1;
        current_session_id = &parent_delegation.parent_session_id;
    }
    depth
}

fn delegation_result_summary(result: &DelegationResult) -> DelegationResultSummary {
    DelegationResultSummary {
        delegation_id: result.delegation_id.clone(),
        child_session_id: result.child_session_id.clone(),
        status: result.status,
        summary: compact_delegation_public_summary(&result.summary),
    }
}

pub(crate) fn delegation_summary_from_record(record: &DelegationRecord) -> DelegationSummary {
    DelegationSummary {
        id: record.id.clone(),
        parent_session_id: record.parent_session_id.clone(),
        child_session_id: record.child_session_id.clone(),
        mode: record.mode,
        status: public_delegation_status(record),
        title: record.title.clone(),
        agent: record.agent,
        model: record.model.clone(),
        write_policy: record.write_policy.clone(),
        base_revision: record.base_revision.clone(),
        created_at: record.created_at.clone(),
        started_at: record.started_at.clone(),
        completed_at: record.completed_at.clone(),
        review_result_required: record.mode == DelegationMode::Reviewer,
        post_submission_transport_error: record.post_submission_transport_error.clone(),
        review_result_recovery_error: record.review_result_recovery_error.clone(),
        result: record.result.as_ref().map(delegation_result_summary),
        acceptance_evaluation: record
            .acceptance_evaluation
            .as_ref()
            .map(DelegationAcceptanceEvaluation::client_view),
        hold: delegation_current_hold(record).cloned(),
    }
}

pub(crate) fn delegation_state_summary_from_record(
    record: &DelegationRecord,
) -> DelegationStateSummary {
    DelegationStateSummary {
        id: record.id.clone(),
        child_session_id: record.child_session_id.clone(),
        mode: record.mode,
        review_result_required: record.mode == DelegationMode::Reviewer,
        acceptance_evaluation_allowed: record.mode == DelegationMode::Evaluator
            && matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
            && record.acceptance_evaluation.is_some(),
    }
}

fn delegation_write_policy_label(write_policy: &DelegationWritePolicy) -> &'static str {
    match write_policy {
        DelegationWritePolicy::ReadOnly => "Read-only",
        DelegationWritePolicy::SharedWorktree { .. } => "Shared-worktree",
        DelegationWritePolicy::IsolatedWorktree { .. } => "Isolated-worktree",
    }
}
