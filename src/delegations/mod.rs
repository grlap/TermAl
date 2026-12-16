// Delegation records: durable parent-child metadata plus child-session launch
// policy. The child remains a normal session; this layer owns parent cards,
// lifecycle/result metadata, compact `/api/state` summaries, result parsing,
// read-only guard integration, queue cleanup, isolated worktree preparation,
// and delegation SSE deltas. It also owns the startup inventory, an
// attempt's queue state and its Resume, follow-up admission, the structured
// review-result protocol with its retained attempts and custody records, a
// worker's admission and result handoff, and where an isolated worktree may
// live and which delegation created it. It does not remote-forward
// delegation creation or implement shared-worktree policies. Workers use
// fresh committed-base worktrees.
//
// This file is the module's parent. It keeps what several areas share: the
// limits, the delta and wait types, the record index helpers, and the
// marker, message and test-hook constants. Each area lives in a child
// module. Fourteen of them are split from the former single delegations.rs.
// The other twelve were files beside it, named delegation_*.rs:
// attempt_state, followup_admission, git_boundary, inventory, result_parser,
// review_attempts, review_custody, review_results, worker, worker_handoff,
// worktree_location and worktree_owner.

use crate::codex::CodexDelegationReleaseTicket;
use crate::paths::normalize_optional_identifier;
use crate::session::KillableRuntime;
use crate::state::StateInner;
use crate::wire::{
    ApiError, DelegationHold, DelegationRecord, DelegationResult, DelegationStatus,
    DelegationWaitConsumedReason, DelegationWaitRecord, DelegationWritePolicy, Message,
    ParallelAgentProgress, SessionStatus,
};
use anyhow::Result;
use std::collections::BTreeMap;
use uuid::Uuid;

mod attempt_state;
mod child_outcome;
mod create;
mod fan_in_prompt;
mod followup;
mod followup_admission;
mod git_boundary;
mod inventory;
mod isolated_worktree;
mod lifecycle;
mod prompt;
mod publish;
mod read;
mod read_only_gate;
mod refresh;
mod result_parser;
mod result_view;
mod review_attempts;
mod review_custody;
mod review_results;
mod start;
mod waits;
mod worker;
mod worker_handoff;
mod worktree_location;
mod worktree_owner;

// What the rest of termal uses from the child modules.
pub(crate) use self::attempt_state::delegation_hold_is_live;
pub(crate) use self::child_outcome::{
    DelegationChildOutcome, ParsedDelegationResult, child_current_turn_window_complete,
    delegation_child_authoritative_output_for_delegation,
    delegation_child_authoritative_output_for_delegation_before_prompt, delegation_child_outcome,
    delegation_child_result_for_status, latest_non_stop_current_turn_assistant_message_id,
};
pub(crate) use self::create::validate_delegation_cwd_input;
pub(crate) use self::fan_in_prompt::delegation_status_label;
pub(crate) use self::followup::validate_delegation_followup_child_locked;
pub(crate) use self::followup_admission::{
    FollowupAdmissionReservation, QueuedFollowupStartFailure,
    annotate_queued_followup_start_failure,
    reconcile_removed_followup_prompt_with_submission_locked,
    reserved_followup_is_admissible_locked,
};
pub(crate) use self::inventory::{
    DelegationInventoryState, delegation_inventory_file_identity, delegation_inventory_fingerprint,
    delegation_inventory_hash_row, delegation_inventory_http_guard,
    verify_delegation_inventory_source,
};
#[cfg(windows)]
pub(crate) use self::isolated_worktree::git_repo_output;
pub(crate) use self::isolated_worktree::{
    IsolatedWorktreeCleanupGuard, PreparedIsolatedWorktree,
    create_detached_git_worktree_with_common_dir,
};
pub(crate) use self::lifecycle::{
    delegation_is_terminal, detach_terminal_delegation_child_runtime_locked,
    mark_delegation_canceled_locked, mark_delegation_canceled_with_options_and_submission_locked,
    mark_delegation_failed_before_start_locked, reconcile_delegations_for_removed_session_locked,
    settle_terminal_delegation_child_locked, strip_parent_card_delta,
};
pub(crate) use self::read::{
    FOLLOWUP_CANCELED_BEFORE_START_SUMMARY, delegation_result_output_is_summary_only,
    delegation_uses_transcript_completeness_provenance,
};
pub(crate) use self::read_only_gate::{
    delegated_child_dispatch_is_blocked_locked, delegation_control_plane_capability_allowed_locked,
    read_only_session_delegation_block_locked,
};
pub(crate) use self::refresh::{
    delegation_running_detail_locked, delegation_submission_recorded,
    parent_delegation_card_matches_locked, rearm_terminal_delegation_for_followup_locked,
    refresh_delegation_from_child_locked, update_parent_delegation_card_locked,
};
pub(crate) use self::result_view::{
    bound_delegation_workspace_observations, compact_delegation_public_summary,
    compact_delegation_result_summary, default_delegation_result_output_page_bytes,
    delegation_record_for_client_in_state, delegation_result_for_policy,
    delegation_result_for_record, delegation_result_for_record_in_state,
    delegation_result_for_record_in_state_before_prompt, delegation_result_output_page,
    delegation_state_summary_from_record, is_zero_count, non_empty_trimmed,
    record_delegation_workspace_observations, truncate_chars, truncate_to_byte_limit_with_marker,
    validate_delegation_result_output_page,
};
pub(crate) use self::review_attempts::{
    ReviewAttemptProvenance, ReviewAttemptReadState, ReviewPacketRetentionFailure,
};
pub(crate) use self::review_results::{
    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN, DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
    reserved_delegation_review_message,
};
pub(crate) use self::waits::{
    DelegationWaitParentEligibility, consume_delegation_waits_for_stopped_parent_locked,
    delegation_wait_parent_eligibility_locked, queue_delegation_wait_resume_locked,
    refresh_delegation_waits_for_delegation_locked, refresh_delegation_waits_locked,
};
pub(crate) use self::worker_handoff::worker_queued_followup_expanded_text;

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::{
    attempt_state::*, child_outcome::*, create::*, fan_in_prompt::*, followup_admission::*,
    isolated_worktree::*, lifecycle::*, prompt::*, read_only_gate::*, refresh::*, result_parser::*,
    result_view::*, review_attempts::*, review_custody::*, review_results::*, waits::*, worker::*,
    worker_handoff::*, worktree_owner::*,
};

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

// Shared conflict text for create/cancel races before child dispatch starts.
pub(crate) const DELEGATION_NO_LONGER_STARTABLE_MESSAGE: &str = "delegation is no longer running";
#[cfg(test)]
pub(crate) const TEST_FORCE_DELEGATION_START_FAILURE_PROMPT: &str =
    "TERMAL_TEST_FORCE_DELEGATION_START_FAILURE";
#[cfg(test)]
pub(crate) const TEST_CANCEL_DELEGATION_BEFORE_START_PROMPT: &str =
    "TERMAL_TEST_CANCEL_DELEGATION_BEFORE_START";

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

impl DetachedDelegationChildRuntime {
    pub(crate) fn did_mutate(&self) -> bool {
        self.codex_release.is_some()
            || self.codex_compensation_session.is_some()
            || self.runtime.is_some()
            || !self.transcript_deltas.is_empty()
    }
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

    pub(crate) fn indexed_delegation(&self, delegation_id: &str) -> Option<usize> {
        self.delegation_catalog_children
            .lock()
            .expect("catalog child index poisoned")
            .delegation_by_id(&self.delegations, delegation_id)
    }

    pub(crate) fn indexed_delegations_for_session(
        &self,
        session_id: &str,
    ) -> (Vec<usize>, Vec<usize>) {
        self.delegation_catalog_children
            .lock()
            .expect("catalog child index poisoned")
            .delegation_positions_for_session(&self.delegations, session_id)
    }

    pub(crate) fn indexed_child_delegations_for_session(&self, session_id: &str) -> Vec<usize> {
        self.delegation_catalog_children
            .lock()
            .expect("catalog child index poisoned")
            .child_delegation_positions_for_session(&self.delegations, session_id)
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
