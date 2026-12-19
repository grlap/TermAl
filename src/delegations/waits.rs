// Delegation waits: a parent's durable request to be resumed when its
// children finish. Owns: creating a wait, validating its targets, refreshing
// and consuming waits, queueing and dispatching the resume, and the wait
// deltas. Does not own the text of the resume prompt (fan_in_prompt.rs).
// New file, split from delegations.rs.

use crate::delegations::attempt_state::{
    DelegationAttemptChange, delegation_hold_is_live, sync_delegation_attempt_state_locked,
};
use crate::delegations::fan_in_prompt::{
    build_delegation_wait_resume_prompt_with_availability, limit_delegation_wait_resume_prompt,
};
use crate::delegations::followup_admission::delegation_followup_awaits_first_turn;
use crate::delegations::lifecycle::delegation_is_terminal;
use crate::delegations::read::delegation_original_output_availability_in_state;
use crate::delegations::result_view::non_empty_trimmed;
use crate::delegations::{
    ConsumedDelegationWait, DelegationWaitQueueResult, DelegationWaitRefresh,
    MAX_DELEGATION_TITLE_CHARS, MAX_DELEGATION_WAIT_IDS, WaitPredecessorList,
    WaitResumeDispatchTarget,
};
use crate::paths::normalize_optional_identifier;
use crate::prompt_queue::wait_delivery::{self, Source};
use crate::prompt_queue::{
    ordinary_queue_entry_is_runnable, queued_prompt_held_for_durability, receipted_prompt_intent,
};
use crate::session::{QueuedPromptSource, record_has_archived_codex_thread};
use crate::state::{AppState, StateInner};
use crate::turns::stamp_now;
use crate::wire::{
    ApiError, CreateDelegationWaitRequest, DelegationStatus, DelegationWaitConsumedReason,
    DelegationWaitMode, DelegationWaitRecord, DelegationWaitResponse, DeltaEvent, SessionStatus,
};
use anyhow::{Result, anyhow};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use uuid::Uuid;

impl AppState {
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

    pub(crate) fn dispatch_delegation_wait_resumes(
        &self,
        _revision: u64,
        rows: Vec<(String, String)>,
    ) {
        for (session, id) in rows {
            self.request_queued_prompt_durability(&session, &id);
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
            let wait_refresh = refresh_delegation_waits_for_boot_recovery_locked(&mut inner);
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

    pub(crate) fn reconcile_delegation_waits_after_boot_for_session(
        &self,
        session_id: &str,
    ) -> Result<()> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()
            .map_err(|error| anyhow!(error.message))?;
        let (revision, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let wait_refresh = refresh_delegation_waits_matching_locked(
                &mut inner,
                |wait| wait.parent_session_id == session_id,
                true,
            );
            if !wait_refresh.did_mutate() {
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
    refresh_delegation_waits_matching_locked(inner, |_| true, false)
}

fn refresh_delegation_waits_for_boot_recovery_locked(
    inner: &mut StateInner,
) -> DelegationWaitRefresh {
    refresh_delegation_waits_matching_locked(inner, |_| true, true)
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
    refresh_delegation_waits_matching_locked(
        inner,
        |wait| wait.delegation_ids.iter().any(|id| id == delegation_id),
        false,
    )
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
    during_boot_recovery: bool,
) -> DelegationWaitRefresh {
    // Recovering a reviewer can complete a child before boot restores unread
    // mail. A held report would then pin the queue front until its row ACK.
    // Leave the wait registered for the boot pass after FIFO predecessors.
    if !inner.delegation_inventory_complete() || !inner.boot_queue_predecessors_ready {
        return DelegationWaitRefresh::default();
    }
    if inner.delegation_waits.is_empty() {
        return DelegationWaitRefresh::default();
    }

    let waits = std::mem::take(&mut inner.delegation_waits);
    let mut remaining = Vec::new();
    let mut refresh = DelegationWaitRefresh::default();
    let mut batch_state = WaitRefreshBatchState::new();
    for wait in waits {
        if !should_refresh(&wait)
            || !inner.boot_queue_predecessors_ready_for_session(&wait.parent_session_id)
        {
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
        let queue_result = queue_native_wait_resume_in_batch_locked(
            inner,
            &wait.parent_session_id,
            resume_prompt,
            Source::Delegation(&wait),
            &mut refresh.dispatch_parents,
            &mut batch_state,
            during_boot_recovery,
        );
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
    batch_state.finish(inner);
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

#[cfg(test)]
pub(crate) fn queue_native_wait_resume_locked(
    inner: &mut StateInner,
    parent_session_id: &str,
    prompt: String,
    source: Source<'_>,
    rows: &mut Vec<(String, String)>,
) -> DelegationWaitQueueResult {
    let mut batch_state = WaitRefreshBatchState::new();
    let result = queue_native_wait_resume_in_batch_locked(
        inner,
        parent_session_id,
        prompt,
        source,
        rows,
        &mut batch_state,
        false,
    );
    batch_state.finish(inner);
    result
}

/// Per-(parent, locked refresh) state shared across all waits queued while
/// holding a single `StateInner` lock. Scans each parent's pre-existing queue
/// once on first entry, appends newly queued eligible wait IDs in O(1), and
/// freezes one shared immutable predecessor slice (`Arc<[String]>`) per parent
/// with exclusive prefix boundaries before lock release.
pub(crate) struct WaitRefreshBatchState {
    by_parent: HashMap<String, ParentWaitBatchState>,
}

struct ParentWaitBatchState {
    eligible_without_boot: bool,
    queue_was_empty: bool,
    enqueued_eligible_in_batch: usize,
    predecessors: Vec<String>,
    boot_recovery_leading_mailbox_indices: Vec<usize>,
    boot_recovery_leading_mailboxes: Option<Arc<[(String, String)]>>,
    mid_reset_linkage: Option<(
        Option<crate::runtime::process_tree::DedicatedResetRuntimeConfig>,
        bool,
    )>,
    recorded: Vec<(String, usize, bool)>,
}

impl WaitRefreshBatchState {
    pub(crate) fn new() -> Self {
        Self {
            by_parent: HashMap::new(),
        }
    }

    fn init_parent(
        inner: &StateInner,
        parent_index: usize,
        during_boot_recovery: bool,
    ) -> ParentWaitBatchState {
        let record = &inner.sessions[parent_index];
        let session_ready = !matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        ) && !record.orchestrator_auto_dispatch_blocked
            && !record_has_archived_codex_thread(record);
        if !session_ready {
            return ParentWaitBatchState {
                eligible_without_boot: false,
                queue_was_empty: false,
                enqueued_eligible_in_batch: 0,
                predecessors: Vec::new(),
                boot_recovery_leading_mailbox_indices: Vec::new(),
                boot_recovery_leading_mailboxes: None,
                mid_reset_linkage: Some((None, false)),
                recorded: Vec::new(),
            };
        }
        let mut predecessors = Vec::new();
        let mut boot_mailbox_indices = Vec::new();
        let mut queue_was_empty = true;
        let mut all_eligible = true;
        for (queue_idx, queued) in record.queued_prompts.iter().enumerate() {
            #[cfg(test)]
            TEST_WAIT_BATCH_PREDECESSOR_SCAN_VISITS.with(|count| count.set(count.get() + 1));
            if !ordinary_queue_entry_is_runnable(record, queued) {
                continue;
            }
            queue_was_empty = false;
            if queued.source.is_mailbox() && !queued_prompt_held_for_durability(record, queued) {
                if during_boot_recovery {
                    boot_mailbox_indices.push(queue_idx);
                }
                continue;
            }
            let id = &queued.pending_prompt.id;
            let is_live_wait_predecessor = queued.source == QueuedPromptSource::Orchestrator
                && record
                    .prompt_deliveries
                    .get(id)
                    .and_then(|d| d.wait_resume.as_ref())
                    .is_some()
                && (inner.wait_behind_predecessor_wakes.contains_key(id)
                    || inner
                        .in_flight_wait_behind_predecessor_wakes
                        .contains_key(id)
                    || crate::turn::has_live_boot_deferred_wait_activation_locked(
                        inner, record, id,
                    )
                    || wait_delivery::has_row_activation(record, id)
                    || wait_delivery::has_live_unsent_attempt_activation(record, id));
            if is_live_wait_predecessor {
                predecessors.push(id.clone());
            } else {
                all_eligible = false;
                boot_mailbox_indices.clear();
                break;
            }
        }
        let mid_reset_linkage = if all_eligible
            && record.runtime_stop_in_progress
            && let Some(active_reset) = record.active_wait_carrier_dedicated_reset.as_ref()
            && predecessors
                .iter()
                .any(|pred| pred == &active_reset.carrier_prompt_id)
            && record.active_turn_generation == active_reset.active_turn_generation
            && record.runtime_stop_generation == active_reset.reset_stop_generation
            && record.operator_stop_generation == active_reset.operator_stop_generation
            && record.auto_dispatch_pause_epoch == active_reset.pause_epoch
        {
            let current_config =
                crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(record);
            if current_config == active_reset.pre_reset_config {
                Some((Some(active_reset.expected_post_reset_config.clone()), true))
            } else {
                // Configuration or installed MCP diverged during the
                // predecessor's in-flight reset: preserve the queued wait
                // and its durability hold, but exclude takeover from this
                // reset without synthesizing a matching post-reset proof or
                // degrading to an independent `(None, false)` wake target.
                None
            }
        } else {
            Some((None, false))
        };
        let boot_recovery_leading_mailbox_indices = if all_eligible && during_boot_recovery {
            boot_mailbox_indices
        } else {
            Vec::new()
        };
        ParentWaitBatchState {
            eligible_without_boot: all_eligible,
            queue_was_empty,
            enqueued_eligible_in_batch: 0,
            predecessors,
            boot_recovery_leading_mailbox_indices,
            boot_recovery_leading_mailboxes: None,
            mid_reset_linkage,
            recorded: Vec::new(),
        }
    }

    pub(crate) fn finish(mut self, inner: &mut StateInner) {
        for (parent_session_id, mut parent) in self.by_parent.drain() {
            let max_prefix_len = parent
                .recorded
                .iter()
                .map(|(_, prefix_len, _)| *prefix_len)
                .max()
                .unwrap_or(0);
            if max_prefix_len == 0 {
                continue;
            }
            parent.predecessors.truncate(max_prefix_len);
            let frozen: Arc<[String]> = Arc::from(parent.predecessors);
            for (prompt_id, prefix_len, has_target) in parent.recorded {
                if prefix_len == 0 {
                    continue;
                }
                let prefix =
                    WaitPredecessorList::from_shared_prefix(Arc::clone(&frozen), prefix_len);
                inner.record_wait_predecessor_dependencies(
                    &parent_session_id,
                    &prompt_id,
                    prefix.clone(),
                );
                if has_target
                    && let Some(target) = inner.wait_behind_predecessor_wakes.get_mut(&prompt_id)
                {
                    target.same_batch_predecessors = prefix;
                }
            }
        }
    }
}

#[cfg(debug_assertions)]
impl Drop for WaitRefreshBatchState {
    fn drop(&mut self) {
        debug_assert!(
            self.by_parent.is_empty() || std::thread::panicking(),
            "WaitRefreshBatchState::finish must be called before releasing StateInner"
        );
    }
}

#[cfg(test)]
thread_local! {
    static TEST_WAIT_BATCH_PREDECESSOR_SCAN_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_test_wait_batch_predecessor_scan_visits() {
    TEST_WAIT_BATCH_PREDECESSOR_SCAN_VISITS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn test_wait_batch_predecessor_scan_visits() -> usize {
    TEST_WAIT_BATCH_PREDECESSOR_SCAN_VISITS.with(|count| count.get())
}

pub(crate) fn queue_native_wait_resume_in_batch_locked(
    inner: &mut StateInner,
    parent_session_id: &str,
    prompt: String,
    source: Source<'_>,
    rows: &mut Vec<(String, String)>,
    batch_state: &mut WaitRefreshBatchState,
    during_boot_recovery: bool,
) -> DelegationWaitQueueResult {
    let Some(parent_index) = inner.find_visible_session_index(parent_session_id) else {
        return DelegationWaitQueueResult::default();
    };
    if !batch_state.by_parent.contains_key(parent_session_id) {
        let initial = WaitRefreshBatchState::init_parent(inner, parent_index, during_boot_recovery);
        batch_state
            .by_parent
            .insert(parent_session_id.to_owned(), initial);
    }
    let Some(prompt_id) = wait_delivery::queue(inner, parent_index, source, prompt) else {
        return DelegationWaitQueueResult::default();
    };
    let parent_batch = batch_state
        .by_parent
        .get_mut(parent_session_id)
        .expect("parent batch state initialized above");
    let eligible_without_boot = parent_batch.eligible_without_boot;
    let session_boot_ready = inner.boot_queue_predecessors_ready_for_session(parent_session_id);
    let should_dispatch_now = session_boot_ready && eligible_without_boot;
    let mut dispatch_requested = false;
    if eligible_without_boot {
        let prefix_len = parent_batch.predecessors.len();
        let is_first_new_in_batch = parent_batch.enqueued_eligible_in_batch == 0;
        dispatch_requested = should_dispatch_now && is_first_new_in_batch;
        let queue_was_empty = parent_batch.queue_was_empty;
        parent_batch.queue_was_empty = false;
        let mut has_target = false;
        if queue_was_empty && session_boot_ready {
            wait_delivery::grant_producer_wake(&mut inner.sessions[parent_index], &prompt_id);
        } else if !during_boot_recovery
            || prefix_len > 0
            || !crate::turn::session_can_cold_orphan_recover_workflow(&inner.sessions[parent_index])
        {
            if let Some((expected_runtime_config, awaiting_predecessor_reset_retirement)) =
                parent_batch.mid_reset_linkage.clone()
            {
                let record = &inner.sessions[parent_index];
                let required_intent = record
                    .queued_prompts
                    .back()
                    .filter(|queued| queued.pending_prompt.id == prompt_id)
                    .map(receipted_prompt_intent)
                    .unwrap_or_default();
                let boot_recovery_leading_mailboxes = parent_batch
                    .boot_recovery_leading_mailboxes
                    .get_or_insert_with(|| {
                        if parent_batch
                            .boot_recovery_leading_mailbox_indices
                            .is_empty()
                        {
                            Arc::from([])
                        } else {
                            Arc::from(
                                parent_batch
                                    .boot_recovery_leading_mailbox_indices
                                    .iter()
                                    .filter_map(|&idx| record.queued_prompts.get(idx))
                                    .map(|queued| {
                                        (
                                            queued.pending_prompt.id.clone(),
                                            receipted_prompt_intent(queued),
                                        )
                                    })
                                    .collect::<Vec<_>>(),
                            )
                        }
                    })
                    .clone();
                let target = WaitResumeDispatchTarget {
                    session_id: parent_session_id.to_owned(),
                    prompt_id: prompt_id.clone(),
                    required_intent,
                    active_turn_generation: record.active_turn_generation,
                    stop_generation: record.runtime_stop_generation,
                    operator_stop_generation: record.operator_stop_generation,
                    pause_epoch: record.auto_dispatch_pause_epoch,
                    same_batch_predecessors: WaitPredecessorList::default(),
                    boot_recovery_leading_mailboxes,
                    expected_runtime_config,
                    awaiting_predecessor_reset_retirement,
                };
                inner
                    .wait_behind_predecessor_wakes
                    .insert(prompt_id.clone(), target);
                has_target = true;
            }
        }
        if prefix_len > 0 {
            parent_batch
                .recorded
                .push((prompt_id.clone(), prefix_len, has_target));
        }
        parent_batch.predecessors.push(prompt_id.clone());
        parent_batch.enqueued_eligible_in_batch += 1;
    }
    rows.push((parent_session_id.to_owned(), prompt_id.clone()));
    DelegationWaitQueueResult {
        prompt_queued: true,
        // Preserve the existing API response contract: only the first eligible
        // wait in a refresh batch reports `resume_dispatch_requested = true`,
        // while later waits in the same batch still carry an internal
        // `wait_behind_predecessor_wakes` fallback in case the earlier wait is
        // cancelled before promotion.
        dispatch_requested,
        #[cfg(test)]
        eligible_prompt_id: eligible_without_boot.then_some(prompt_id),
    }
}
