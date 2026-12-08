// Delegation waits: a parent's durable request to be resumed when its
// children finish. Owns: creating a wait, validating its targets, refreshing
// and consuming waits, queueing and dispatching the resume, and the wait
// deltas. Does not own the text of the resume prompt (fan_in_prompt.rs).
// New file, split from delegations.rs.

use crate::api::deliver_turn_dispatch;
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
    MAX_DELEGATION_TITLE_CHARS, MAX_DELEGATION_WAIT_IDS,
};
use crate::engram_control_mode::ordinary_queue_position;
use crate::paths::normalize_optional_identifier;
use crate::session_interaction::{
    queue_orchestrator_prompt_on_record, record_has_archived_codex_thread,
};
use crate::state::{AppState, StateInner};
use crate::turns::stamp_now;
use crate::wire::{
    ApiError, CreateDelegationWaitRequest, DelegationStatus, DelegationWaitConsumedReason,
    DelegationWaitMode, DelegationWaitRecord, DelegationWaitResponse, DeltaEvent, SessionStatus,
};
use crate::wire_messages::PendingPrompt;
use anyhow::{Result, anyhow};
use std::collections::BTreeSet;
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
