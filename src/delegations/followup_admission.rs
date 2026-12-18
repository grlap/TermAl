// Follow-up admission and pre-prompt archive compensation.
// New admission transaction module, kept out of delegations.rs.
// Owns reservation, commit-bound re-arm publication, and the decision to
// compensate, plus explicit settlement of an admitted but undelivered failure.
// Turn dispatch forwards tagged queued-start errors here after releasing state;
// this module does not own or replace the generic queue dispatcher.
// codex/delegation_release.rs owns archive execution; runtime startup,
// unarchive RPC execution, and ordinary turn lifecycle remain elsewhere.

use crate::codex::retain_followup_archive_compensation_locked;
#[cfg(test)]
use crate::delegations::review_attempts::TEST_REVIEW_FOLLOWUP_AFTER_RECUT;
#[cfg(test)]
use crate::delegations::review_attempts::TEST_REVIEW_FOLLOWUP_AFTER_RECUT_ADOPTION;
use crate::delegations::review_attempts::{
    MAX_RETAINED_REVIEW_ATTEMPTS, ReviewAttemptSnapshot, review_attempt_corrupt,
    review_snapshot_matches_before_prompt, review_snapshot_matches_inner,
};
use crate::delegations::worker_handoff::apply_worker_handoff_expanded_text;
use crate::delegations::{
    DelegationLifecycleDelta, DelegationWaitRefresh, DetachedDelegationChildRuntime,
    FOLLOWUP_CANCELED_BEFORE_START_SUMMARY, delegation_is_terminal,
    detach_terminal_delegation_child_runtime_locked,
    mark_delegation_canceled_with_options_and_submission_locked,
    mark_delegation_failed_before_start_locked,
    rearm_terminal_delegation_for_followup_with_attempt_locked,
    refresh_delegation_waits_for_delegation_locked, refresh_delegation_waits_locked,
    strip_parent_card_delta,
};
use crate::session::{
    QueuedPromptSource, prioritize_user_queued_prompts, record_has_archived_codex_thread,
    sync_queue_metadata,
};
use crate::state::{AppState, SessionRecord, StateInner};
#[cfg(test)]
use crate::wire::DelegationStatusResponse;
use crate::wire::{
    ApiError, Author, DelegationMode, DelegationRecord, DelegationStatus, Message, SessionStatus,
};
use anyhow::{Result, bail};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(crate) struct FollowupAdmissionReservation {
    pub(crate) reservation_id: Uuid,
    pub(crate) host_acceptance_attempt: bool,
    pub(crate) last_user_prompt_id: Option<String>,
    pub(crate) canceled: bool,
    pub(crate) admitted: Option<(u64, DelegationRecord)>,
    pub(crate) failure: Option<DetachedDelegationChildRuntime>,
    pub(crate) review_custody: Option<ReviewAttemptSnapshot>,
    pub(crate) review_capture_reservation: Option<String>,
    pub(crate) next_review_submission_attempt: Option<u32>,
    pub(crate) review_custody_required: bool,
}

pub(crate) struct FollowupReviewRecut {
    pub(crate) reservation_id: Uuid,
    pub(crate) previous: DelegationRecord,
    pub(crate) custody: ReviewAttemptSnapshot,
    capture_reservation: String,
    next_review_submission_attempt: u32,
}

impl FollowupReviewRecut {
    pub(crate) fn still_owned(&self, inner: &StateInner) -> bool {
        inner
            .delegation_followup_admissions
            .get(&self.previous.id)
            .is_some_and(|reservation| {
                reservation.reservation_id == self.reservation_id
                    && !reservation.canceled
                    && reservation.admitted.is_none()
                    && reservation.review_custody_required
                    && reservation.review_custody.as_ref() == Some(&self.custody)
                    && reservation.review_capture_reservation.as_ref()
                        == Some(&self.capture_reservation)
                    && reservation.next_review_submission_attempt
                        == Some(self.next_review_submission_attempt)
                    && reservation.last_user_prompt_id
                        == delegation_last_user_prompt_id_locked(
                            inner,
                            &self.previous.child_session_id,
                        )
            })
            && inner
                .find_delegation_index(&self.previous.id)
                .is_some_and(|index| inner.delegations[index] == self.previous)
    }
}

pub(crate) fn codex_followup_may_restore_record(record: &SessionRecord) -> bool {
    record_has_archived_codex_thread(record)
        || record
            .codex_delegation_release
            .as_ref()
            .is_some_and(|release| release.terminal_release)
}

#[derive(Debug)]
pub(crate) struct QueuedFollowupStartFailure {
    pub(crate) delegation_id: String,
    pub(crate) prompt_id: String,
}

impl std::fmt::Display for QueuedFollowupStartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "queued follow-up {} could not start", self.prompt_id)
    }
}
impl std::error::Error for QueuedFollowupStartFailure {}

// Tag failures at the locked promotion boundary, not before off-lock Engram
// work. Only this exact persisted first-prompt identity may be settled later.
pub(crate) fn annotate_queued_followup_start_failure(
    inner: &StateInner,
    child: usize,
    error: anyhow::Error,
) -> anyhow::Error {
    let record = &inner.sessions[child];
    let Some(index) = inner.find_delegation_index_by_child_session_id(&record.session.id) else {
        return error;
    };
    let delegation = &inner.delegations[index];
    if delegation.status == DelegationStatus::Running
        && delegation_followup_awaits_first_turn(inner, delegation)
        && record.queued_prompts.front().is_some_and(|queued| {
            Some(&queued.pending_prompt.id) == delegation.queued_followup_prompt_id.as_ref()
        })
    {
        return error.context(QueuedFollowupStartFailure {
            delegation_id: delegation.id.clone(),
            prompt_id: delegation
                .queued_followup_prompt_id
                .clone()
                .expect("checked first prompt"),
        });
    }
    error
}

impl FollowupAdmissionReservation {
    pub(crate) fn new(last_user_prompt_id: Option<String>) -> Self {
        Self {
            reservation_id: Uuid::new_v4(),
            host_acceptance_attempt: false,
            last_user_prompt_id,
            canceled: false,
            admitted: None,
            failure: None,
            review_custody: None,
            review_capture_reservation: None,
            next_review_submission_attempt: None,
            review_custody_required: false,
        }
    }
}

impl AppState {
    pub(crate) fn capture_followup_review_recut(
        &self,
        previous: Option<&DelegationRecord>,
    ) -> Result<Option<FollowupReviewRecut>, ApiError> {
        let Some(previous) = previous else {
            return Ok(None);
        };
        let inner = self.inner.lock().expect("state mutex poisoned");
        let reservation = inner
            .delegation_followup_admissions
            .get(&previous.id)
            .ok_or_else(|| ApiError::conflict("follow-up reservation changed before restore"))?;
        if !reservation.review_custody_required {
            return Ok(None);
        }
        let recut = FollowupReviewRecut {
            reservation_id: reservation.reservation_id,
            previous: previous.clone(),
            custody: reservation
                .review_custody
                .clone()
                .ok_or_else(review_attempt_corrupt)?,
            capture_reservation: reservation
                .review_capture_reservation
                .clone()
                .ok_or_else(review_attempt_corrupt)?,
            next_review_submission_attempt: reservation
                .next_review_submission_attempt
                .ok_or_else(review_attempt_corrupt)?,
        };
        if !recut.still_owned(&inner) || !review_snapshot_matches_inner(&inner, &recut.custody) {
            return Err(ApiError::conflict(
                "review terminal custody changed before restore",
            ));
        }
        Ok(Some(recut))
    }

    pub(crate) fn refresh_followup_review_custody(
        &self,
        recut: Option<&FollowupReviewRecut>,
    ) -> Result<(), ApiError> {
        let Some(recut) = recut else {
            return Ok(());
        };
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !recut.still_owned(&inner) {
                return Err(ApiError::conflict(
                    "follow-up reservation changed during restore",
                ));
            }
        }
        // Restore can append a host note. Retain that actual cut without changing
        // either earlier publications or the protected next-attempt capture slot.
        let (snapshot, _) = self.retain_review_attempt(
            &recut.previous.parent_session_id,
            &recut.previous.id,
            recut.previous.review_result_submission_attempt,
        )?;
        #[cfg(test)]
        if let Some(hook) = TEST_REVIEW_FOLLOWUP_AFTER_RECUT.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if !recut.still_owned(&inner)
            || snapshot.parent_session_id != recut.custody.parent_session_id
            || snapshot.delegation_id != recut.custody.delegation_id
            || snapshot.child_session_id != recut.custody.child_session_id
            || snapshot.submission_attempt != recut.custody.submission_attempt
            || snapshot.write_policy != recut.custody.write_policy
            || snapshot.result != recut.custody.result
            || !review_snapshot_matches_inner(&inner, &snapshot)
        {
            return Err(ApiError::conflict(
                "review terminal cut or caller reservation changed during recapture",
            ));
        }
        inner
            .delegation_followup_admissions
            .get_mut(&recut.previous.id)
            .expect("checked reservation")
            .review_custody = Some(snapshot);
        drop(inner);
        #[cfg(test)]
        if let Some(hook) =
            TEST_REVIEW_FOLLOWUP_AFTER_RECUT_ADOPTION.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        Ok(())
    }

    pub(crate) fn validate_followup_review_custody_locked(
        &self,
        inner: &StateInner,
        previous: &DelegationRecord,
    ) -> Result<(), ApiError> {
        if let Some(reservation) = inner.delegation_followup_admissions.get(&previous.id)
            && reservation.review_custody_required
            && (reservation.canceled
                || reservation.admitted.is_some()
                || reservation.review_capture_reservation.is_none()
                || !reservation
                    .next_review_submission_attempt
                    .is_some_and(|next| {
                        next > previous.review_result_submission_attempt
                            && next <= MAX_RETAINED_REVIEW_ATTEMPTS
                    })
                || !reservation
                    .review_custody
                    .as_ref()
                    .is_some_and(|snapshot| review_snapshot_matches_inner(inner, snapshot)))
        {
            return Err(ApiError::conflict(
                "review terminal custody changed before prompt admission",
            ));
        }
        Ok(())
    }

    fn queued_start_api_error(&self, error: anyhow::Error) -> ApiError {
        ApiError::internal(format!("{error:#}"))
    }

    pub(crate) fn finish_queued_followup_start_error(&self, error: anyhow::Error) -> ApiError {
        if let Some(failure) = error.downcast_ref::<QueuedFollowupStartFailure>() {
            if let Err(cleanup) =
                self.settle_queued_followup_start_failure(failure, &format!("{error:#}"))
            {
                return ApiError::internal(format!(
                    "{error:#}; failed to settle queued follow-up: {cleanup:#}"
                ));
            }
        }
        self.queued_start_api_error(error)
    }

    // Wait consumption and the parent's queued wake are one transaction. No
    // runtime work happens here, so restoring these records under the same
    // lock safely leaves the wait available for a later successful refresh.
    pub(crate) fn commit_followup_wait_refresh_locked(
        &self,
        inner: &mut StateInner,
        delegation_id: Option<&str>,
    ) -> Result<(u64, DelegationWaitRefresh)> {
        let waits_before = inner.delegation_waits.clone();
        let parents_before = waits_before
            .iter()
            .filter(|wait| {
                delegation_id
                    .is_none_or(|id| wait.delegation_ids.iter().any(|candidate| candidate == id))
            })
            .filter_map(|wait| inner.find_session_index(&wait.parent_session_id))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            // Queueing a wait wake mutates only these queue projections and
            // the persistence stamp, never the parent's transcript/runtime.
            .map(|index| {
                let record = &inner.sessions[index];
                (
                    index,
                    record.queued_prompts.clone(),
                    record.queued_peer_messages.clone(),
                    record.mutation_stamp,
                )
            })
            .collect::<Vec<_>>();
        let retained = inner.wait_rows.uncommitted.len();
        let refresh = match delegation_id {
            Some(id) => refresh_delegation_waits_for_delegation_locked(inner, id),
            None => refresh_delegation_waits_locked(inner),
        };
        if !refresh.did_mutate() {
            return Ok((inner.revision, refresh));
        }
        // This transaction rolls back its own rows on failure. Only earlier
        // retained rows may publish a retryable failure from the commit.
        inner.wait_rows.uncommitted.truncate(retained);
        match self.commit_locked(inner) {
            Ok(revision) => {
                self.publish_delegation_wait_consumed_deltas(
                    inner,
                    revision,
                    &refresh.consumed_waits,
                );
                Ok((revision, refresh))
            }
            Err(error) => {
                inner.delegation_waits = waits_before.into();
                // Only this refresh's new receipts own these markers. A
                // surviving receipt would suppress the next real enqueue.
                for (session, id) in &refresh.dispatch_parents {
                    if let Some(index) = inner.indexed_session(session) {
                        let record = &mut inner.sessions[index];
                        let key = record
                            .prompt_deliveries
                            .get(id)
                            .and_then(|delivery| delivery.wait_resume.as_ref())
                            .map(|resume| resume.key.clone());
                        record.discard_prompt_receipt(id);
                        if let Some(key) = key {
                            crate::prompt_queue::wait_delivery::release_marker(inner, &key, id);
                        }
                    }
                }
                for (index, queue, peers, stamp) in parents_before {
                    let record = &mut inner.sessions[index];
                    record.queued_prompts = queue;
                    record.queued_peer_messages = peers;
                    record.sync_queue_layout();
                    inner.set_session_mutation_stamp_at_index(index, stamp);
                }
                Err(error)
            }
        }
    }

    pub(crate) fn settle_queued_followup_start_failure(
        &self,
        failure: &QueuedFollowupStartFailure,
        detail: &str,
    ) -> Result<()> {
        let probe = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_delegation_index(&failure.delegation_id) else {
                return Ok(());
            };
            let delegation = &inner.delegations[index];
            if delegation.status != DelegationStatus::Running
                || delegation.queued_followup_prompt_id.as_deref() != Some(&failure.prompt_id)
                || !delegation_followup_awaits_first_turn(&inner, delegation)
            {
                return Ok(());
            }
            (delegation.mode == DelegationMode::Reviewer).then(|| {
                (
                    delegation.child_session_id.clone(),
                    delegation.id.clone(),
                    delegation.review_result_submission_attempt,
                )
            })
        };
        let probed_submission = probe.as_ref().is_some_and(|(child_id, del_id, attempt)| {
            self.durable_review_submission_present(child_id, del_id, *attempt)
        });
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_delegation_index(&failure.delegation_id) else {
            return Ok(());
        };
        let delegation = &inner.delegations[index];
        if delegation.status != DelegationStatus::Running
            || delegation.queued_followup_prompt_id.as_deref() != Some(&failure.prompt_id)
            || !delegation_followup_awaits_first_turn(&inner, delegation)
        {
            return Ok(());
        }
        let durable_submission_present = delegation.mode == DelegationMode::Reviewer
            && (probed_submission
                || probe.as_ref().is_none_or(|(child_id, del_id, attempt)| {
                    delegation.child_session_id != *child_id
                        || delegation.id != *del_id
                        || delegation.review_result_submission_attempt != *attempt
                }));
        if inner
            .delegation_followup_admissions
            .contains_key(&failure.delegation_id)
        {
            self.fail_undelivered_followup_locked(
                &mut inner,
                &failure.delegation_id,
                detail,
                durable_submission_present,
            );
            return Ok(()); // The original admission still owns off-lock cleanup.
        }
        let delta = mark_delegation_failed_before_start_locked(
            &mut inner,
            index,
            detail,
            durable_submission_present,
        )
        .map(strip_parent_card_delta);
        let mut detached = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
        retain_followup_archive_compensation_locked(&mut inner, index, &mut detached);
        let committed = self.commit_locked(&mut inner);
        let revision = inner.revision;
        if committed.is_ok() {
            if let Some(delta) = delta {
                self.publish_delegation_lifecycle_delta(&inner, revision, delta);
            }
        }
        let (wait_commit, waits) = if committed.is_ok() {
            match self.commit_followup_wait_refresh_locked(&mut inner, Some(&failure.delegation_id))
            {
                Ok((revision, waits)) => (Ok(revision), waits),
                Err(error) => (Err(error), DelegationWaitRefresh::default()),
            }
        } else {
            (Ok(revision), DelegationWaitRefresh::default())
        };
        let revision = inner.revision;
        drop(inner);
        // Full snapshots already carry the current child; only run owned
        // cleanup when persistence is unavailable, never replay stale deltas.
        detached.transcript_deltas.clear();
        self.publish_delegation_refresh_side_effects(
            revision,
            None,
            detached,
            if wait_commit.is_ok() {
                waits
            } else {
                DelegationWaitRefresh::default()
            },
        );
        committed?;
        wait_commit?;
        Ok(())
    }

    /// Called only after the prompt was started or put into the queue. Keep
    /// runtime-spawn errors outside re-arm, and publish its delta with this
    /// exact commit revision before releasing the state lock.
    #[cfg(test)]
    pub(crate) fn commit_followup_prompt_locked(
        &self,
        inner: &mut StateInner,
        previous: Option<&DelegationRecord>,
        prompt_id: &str,
        full_snapshot: bool,
    ) -> Result<u64> {
        self.commit_followup_prompt_locked_for_session(
            inner,
            previous,
            prompt_id,
            full_snapshot,
            previous.map(|row| row.child_session_id.as_str()),
        )
    }

    // Keep the existing follow-up custody and error rollback owner. Ordinary
    // dispatch supplies its session too; callers with a separate exact fence
    // keep the existing interface above.
    pub(crate) fn commit_followup_prompt_locked_for_session(
        &self,
        inner: &mut StateInner,
        previous: Option<&DelegationRecord>,
        prompt_id: &str,
        full_snapshot: bool,
        session_id: Option<&str>,
    ) -> Result<u64> {
        if let Some(previous) = previous {
            if previous.mode == DelegationMode::Reviewer {
                let admission = inner.delegation_followup_admissions.get(&previous.id);
                if admission.is_some_and(|admission| admission.review_custody_required) {
                    if !admission
                        .and_then(|admission| admission.review_custody.as_ref())
                        .is_some_and(|snapshot| {
                            review_snapshot_matches_before_prompt(inner, snapshot, Some(prompt_id))
                        })
                        || admission
                            .and_then(|admission| admission.review_capture_reservation.as_ref())
                            .is_none()
                        || !admission
                            .and_then(|admission| admission.next_review_submission_attempt)
                            .is_some_and(|next| {
                                next > previous.review_result_submission_attempt
                                    && next <= MAX_RETAINED_REVIEW_ATTEMPTS
                            })
                    {
                        bail!(
                            "review terminal custody or reserved capture changed before final rearm; no attempt was cleared"
                        );
                    }
                }
            }
        }
        let parent_before = previous
            .and_then(|previous| inner.find_session_index(&previous.parent_session_id))
            .map(|index| (index, inner.sessions[index].clone()));
        let delta = previous.and_then(|previous| {
            inner.find_delegation_index(&previous.id).and_then(|index| {
                if inner.delegations[index] != *previous {
                    return None;
                }
                let child_id = &previous.child_session_id;
                let queued_prompt = inner
                    .delegation_followup_admissions
                    .get(&previous.id)
                    .filter(|before| {
                        before.last_user_prompt_id
                            == delegation_last_user_prompt_id_locked(inner, child_id)
                    })
                    .and_then(|_| inner.find_session_index(child_id))
                    .and_then(|child| {
                        inner.sessions[child]
                            .queued_prompts
                            .iter()
                            .find(|queued| queued.pending_prompt.id == prompt_id)
                    })
                    .map(|queued| queued.pending_prompt.id.clone());
                let next_review_submission_attempt = inner
                    .delegation_followup_admissions
                    .get(&previous.id)
                    .and_then(|admission| admission.next_review_submission_attempt);
                inner.delegations[index].queued_followup_prompt_id = queued_prompt;
                rearm_terminal_delegation_for_followup_with_attempt_locked(
                    inner,
                    index,
                    next_review_submission_attempt,
                )
            })
        });
        let mut recovered_ack_runs = BTreeSet::new();
        let committed = if full_snapshot {
            self.commit_persisted_delta_locked_raw(inner)
        } else {
            self.bump_revision_and_persist_locked_raw(inner)
        }
        .map(|(revision, outcome, ack_runs)| {
            recovered_ack_runs = ack_runs;
            (revision, outcome)
        })
        .and_then(|(revision, outcome)| {
            if let Some(session_id) = session_id {
                outcome.require_session_saved(session_id)?;
            }
            if full_snapshot {
                self.publish_state_locked(inner);
            } else {
                self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
            }
            Ok(revision)
        });
        let revision = match committed {
            Ok(revision) => revision,
            Err(error) => {
                if let Some(previous) = previous {
                    let uncommitted_queue = inner
                        .delegation_followup_admissions
                        .get(&previous.id)
                        .is_some_and(|reservation| reservation.admitted.is_none())
                        && inner
                            .find_delegation_index(&previous.id)
                            .is_some_and(|index| {
                                delegation_followup_awaits_first_turn(
                                    inner,
                                    &inner.delegations[index],
                                )
                            });
                    if uncommitted_queue {
                        if let Some(child) = inner.find_session_index(&previous.child_session_id) {
                            let child = inner.session_mut_by_index(child).expect("validated child");
                            child
                                .queued_prompts
                                .retain(|queued| queued.pending_prompt.id != prompt_id);
                            child.sync_removed_queue([prompt_id.to_owned()]);
                        }
                        if let Some(index) = inner.find_delegation_index(&previous.id) {
                            inner.delegations[index] = previous.clone();
                            inner.sync_running_read_only_delegation_index(index);
                            inner.mark_delegation_mutated(index);
                        }
                        if let Some((index, parent)) = parent_before {
                            *inner.session_mut_by_index(index).expect("validated parent") = parent;
                        }
                        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
                        return Err(error);
                    }
                    self.fail_undelivered_followup_locked(
                        inner,
                        &previous.id,
                        &format!("Follow-up prompt admission could not be persisted: {error:#}"),
                        false,
                    );
                }
                self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
                return Err(error);
            }
        };
        if let Some(previous) = previous {
            if let Some(index) = inner.find_delegation_index(&previous.id) {
                let admitted = inner.delegations[index].clone();
                if let Some(reservation) =
                    inner.delegation_followup_admissions.get_mut(&previous.id)
                {
                    reservation.admitted = Some((revision, admitted));
                }
            }
        }
        if let Some(delta) = delta {
            self.publish_delegation_lifecycle_delta(&inner, revision, delta);
        }
        Ok(revision)
    }

    // The caller still owns dispatch and has not delivered it. Settle under
    // this lock before an unrelated commit can persist a phantom active turn.
    // The reservation carries runtime cleanup to its off-lock release path,
    // including when persistence remains unavailable.
    fn fail_undelivered_followup_locked(
        &self,
        inner: &mut StateInner,
        id: &str,
        detail: &str,
        durable_submission_present: bool,
    ) {
        if !inner.delegation_followup_admissions.contains_key(id) {
            return;
        }
        let Some(index) = inner.find_delegation_index(id) else {
            return;
        };
        if inner.delegations[index].status != DelegationStatus::Running {
            return;
        }
        mark_delegation_failed_before_start_locked(
            inner,
            index,
            detail,
            durable_submission_present,
        );
        let mut detached = detach_terminal_delegation_child_runtime_locked(inner, index);
        retain_followup_archive_compensation_locked(inner, index, &mut detached);
        // Release publishes a fresh full snapshot. Do not replay a saved card
        // or transcript delta stamped with a later, unrelated commit revision.
        detached.transcript_deltas.clear();
        inner
            .delegation_followup_admissions
            .get_mut(id)
            .expect("reservation exists")
            .failure = Some(detached);
    }

    /// Removing a rejected reservation makes its retained terminal result
    /// eligible for waits again. Dispatch resumes only after releasing the lock.
    pub(crate) fn release_delegation_followup_reservation(
        &self,
        delegation_id: &str,
        reservation_id: Uuid,
    ) -> Result<()> {
        let (committed, revision, refresh, failure) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !inner
                .delegation_followup_admissions
                .get(delegation_id)
                .is_some_and(|reservation| reservation.reservation_id == reservation_id)
            {
                return Ok(());
            }
            let Some(reservation) = inner.delegation_followup_admissions.remove(delegation_id)
            else {
                return Ok(());
            };
            // Do not consume waits while the failed attempt itself still cannot
            // be persisted. A later refresh can retry them after storage recovers.
            if reservation.failure.is_some() {
                if let Err(error) = self.commit_locked(&mut inner) {
                    let revision = inner.revision;
                    drop(inner);
                    if let Some(detached) = reservation.failure {
                        self.publish_delegation_refresh_side_effects(
                            revision,
                            None,
                            detached,
                            DelegationWaitRefresh::default(),
                        );
                    }
                    return Err(error);
                }
            }
            let (committed, refresh) =
                match self.commit_followup_wait_refresh_locked(&mut inner, Some(delegation_id)) {
                    Ok((revision, refresh)) => {
                        if !refresh.did_mutate() {
                            self.publish_session_waits_for_delegation_locked(&inner, delegation_id);
                        }
                        (Ok(revision), refresh)
                    }
                    Err(error) => (Err(error), DelegationWaitRefresh::default()),
                };
            (committed, inner.revision, refresh, reservation.failure)
        };
        if let Some(detached) = failure {
            // Cleanup must not be abandoned just because the second persistence
            // attempt failed too. Archive tickets retain their durability fence.
            self.publish_delegation_refresh_side_effects(
                revision,
                None,
                detached,
                DelegationWaitRefresh::default(),
            );
        }
        committed?;
        self.dispatch_delegation_wait_resumes(revision, refresh.dispatch_parents);
        Ok(())
    }
}

/// Before prompt admission, the reservation leaves the prior terminal result intact.
/// Must never be dropped while holding the state mutex: release/Drop locks it.
/// Panic unwinding deliberately leaves the reservation fenced until restart;
/// cleanup must not risk a second panic or admit work through poisoned state.
pub(crate) struct DelegationFollowupAdmission {
    pub(crate) state: AppState,
    pub(crate) reservation_id: Uuid,
    pub(crate) previous: DelegationRecord,
    pub(crate) restore_candidate: bool,
    pub(crate) released: bool,
}

impl Drop for DelegationFollowupAdmission {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return; // Do not panic again while unwinding through a poisoned state mutex.
        }
        if let Err(error) = self.release() {
            eprintln!("failed to refresh waits after follow-up reservation release: {error:#}");
        }
    }
}

// Removing the first prompt does not create a new transcript boundary. If
// another User or Human prompt remains, it owns the same not-yet-started attempt.
// Automatic mailbox/orchestrator wakes cannot replace an explicit follow-up;
// otherwise settle explicitly rather than deriving a result from old output.
#[cfg(test)]
pub(crate) fn reconcile_removed_followup_prompt_locked(
    inner: &mut StateInner,
    child_id: &str,
    removed_id: &str,
) -> Option<DelegationLifecycleDelta> {
    reconcile_removed_followup_prompt_with_submission_locked(inner, child_id, removed_id, false)
}

pub(crate) fn reconcile_removed_followup_prompt_with_submission_locked(
    inner: &mut StateInner,
    child_id: &str,
    removed_id: &str,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    let Some(index) = inner.find_delegation_index_by_child_session_id(child_id) else {
        return None;
    };
    if inner.delegations[index].status != DelegationStatus::Running
        || inner.delegations[index]
            .queued_followup_prompt_id
            .as_deref()
            != Some(removed_id)
        || inner.find_session_index(child_id).is_some_and(|child| {
            inner.sessions[child].session.messages.iter().any(|message| {
                matches!(message, Message::Text { id, author: Author::You, .. } if id == removed_id)
            })
        })
    {
        return None;
    }
    let successor = inner
        .find_session_index(child_id)
        .and_then(|child| {
            inner.sessions[child].queued_prompts.iter().find(|queued| {
                matches!(
                    queued.source,
                    QueuedPromptSource::User | QueuedPromptSource::Human
                )
            })
        })
        .map(|queued| queued.pending_prompt.id.clone());
    if let Some(successor_id) = successor {
        let delegation = inner.delegations[index].clone();
        if let Some(child) = inner.find_session_index(child_id) {
            let record = inner.session_mut_by_index(child).expect("validated child");
            if let Some(queued) = record
                .queued_prompts
                .iter_mut()
                .find(|queued| queued.pending_prompt.id == successor_id)
            {
                apply_worker_handoff_expanded_text(
                    &queued.pending_prompt.text,
                    &mut queued.pending_prompt.expanded_text,
                    &delegation,
                );
            }
            prioritize_user_queued_prompts(record);
            sync_queue_metadata(record);
        }
        inner.delegations[index].queued_followup_prompt_id = Some(successor_id);
        inner.mark_delegation_mutated(index);
        None
    } else {
        mark_delegation_canceled_with_options_and_submission_locked(
            inner,
            index,
            Some(FOLLOWUP_CANCELED_BEFORE_START_SUMMARY.to_owned()),
            true,
            durable_submission_present,
        )
    }
}

pub(crate) fn delegation_followup_awaits_first_turn(
    inner: &StateInner,
    delegation: &DelegationRecord,
) -> bool {
    let Some(prompt_id) = delegation.queued_followup_prompt_id.as_ref() else {
        return false;
    };
    inner
        .find_session_index(&delegation.child_session_id)
        .is_some_and(|index| {
            let child = &inner.sessions[index];
            matches!(
                child.session.status,
                SessionStatus::Idle | SessionStatus::Error
            ) && child
                .queued_prompts
                .iter()
                .any(|queued| queued.pending_prompt.id == *prompt_id)
                && !child.session.messages.iter().any(|message| {
                    matches!(message,
                Message::Text { id, author: Author::You, .. } if id == prompt_id)
                })
        })
}

pub(crate) fn reserved_followup_is_admissible_locked(
    inner: &StateInner,
    session_id: &str,
    previous: Option<&DelegationRecord>,
) -> bool {
    previous.is_some_and(|previous| {
        previous.child_session_id == session_id
            && inner
                .delegation_followup_admissions
                .get(&previous.id)
                .is_some_and(|reservation| !reservation.canceled)
            && inner
                .find_delegation_index(&previous.id)
                .is_some_and(|index| inner.delegations[index] == *previous)
    })
}

pub(crate) fn delegation_last_user_prompt_id_locked(
    inner: &StateInner,
    session_id: &str,
) -> Option<String> {
    inner.find_session_index(session_id).and_then(|index| {
        inner.sessions[index]
            .session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Text {
                    id,
                    author: Author::You,
                    ..
                } => Some(id.clone()),
                _ => None,
            })
    })
}

impl DelegationFollowupAdmission {
    // The admitted snapshot, before delivery; responses read the delegation
    // after it instead (`delegation_status_after_followup_turn`).
    #[cfg(test)]
    pub(crate) fn admitted_response(&self) -> Option<DelegationStatusResponse> {
        let inner = self.state.inner.lock().expect("state mutex poisoned");
        let (revision, delegation) = inner
            .delegation_followup_admissions
            .get(&self.previous.id)
            .filter(|reservation| reservation.reservation_id == self.reservation_id)?
            .admitted
            .as_ref()?;
        Some(DelegationStatusResponse {
            revision: *revision,
            delegation: delegation.clone(),
            turn: None,
            server_instance_id: self.state.server_instance_id.clone(),
        })
    }

    pub(crate) fn fail_queued_start(&self, detail: &str) {
        let probe = {
            let inner = self.state.inner.lock().expect("state mutex poisoned");
            if !inner
                .delegation_followup_admissions
                .get(&self.previous.id)
                .is_some_and(|reservation| reservation.reservation_id == self.reservation_id)
            {
                return;
            }
            let Some(index) = inner.find_delegation_index(&self.previous.id) else {
                return;
            };
            let delegation = &inner.delegations[index];
            if !delegation_followup_awaits_first_turn(&inner, delegation) {
                return;
            }
            (delegation.mode == DelegationMode::Reviewer).then(|| {
                (
                    delegation.child_session_id.clone(),
                    delegation.id.clone(),
                    delegation.review_result_submission_attempt,
                )
            })
        };
        let probed_submission = probe.as_ref().is_some_and(|(child_id, del_id, attempt)| {
            self.state
                .durable_review_submission_present(child_id, del_id, *attempt)
        });
        let mut inner = self.state.inner.lock().expect("state mutex poisoned");
        if !inner
            .delegation_followup_admissions
            .get(&self.previous.id)
            .is_some_and(|reservation| reservation.reservation_id == self.reservation_id)
        {
            return;
        }
        let Some(index) = inner.find_delegation_index(&self.previous.id) else {
            return;
        };
        let delegation = &inner.delegations[index];
        if delegation_followup_awaits_first_turn(&inner, delegation) {
            let durable_submission_present = delegation.mode == DelegationMode::Reviewer
                && (probed_submission
                    || probe.as_ref().is_none_or(|(child_id, del_id, attempt)| {
                        delegation.child_session_id != *child_id
                            || delegation.id != *del_id
                            || delegation.review_result_submission_attempt != *attempt
                    }));
            self.state.fail_undelivered_followup_locked(
                &mut inner,
                &self.previous.id,
                detail,
                durable_submission_present,
            );
        }
    }

    pub(crate) fn release(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        // Drop must not remove a later caller's reservation after this release
        // has already made the terminal delegation available again.
        self.released = true;
        self.state
            .release_delegation_followup_reservation(&self.previous.id, self.reservation_id)
    }

    pub(crate) fn rollback_before_prompt(&self) -> Result<bool, ApiError> {
        let inner = self.state.inner.lock().expect("state mutex poisoned");
        let Some(before_prompt) = inner.delegation_followup_admissions.get(&self.previous.id)
        else {
            return Ok(false);
        };
        if before_prompt.reservation_id != self.reservation_id {
            return Ok(false);
        }
        let child_id = &self.previous.child_session_id;
        if before_prompt.last_user_prompt_id
            != delegation_last_user_prompt_id_locked(&inner, child_id)
            || inner
                .find_session_index(child_id)
                .is_some_and(|index| !inner.sessions[index].queued_prompts.is_empty())
        {
            return Ok(false); // Accepted prompt owns the new attempt, even if delivery failed.
        }
        let Some(index) = inner.find_delegation_index(&self.previous.id) else {
            return Ok(false);
        };
        let restored = self.restore_candidate
            && delegation_is_terminal(inner.delegations[index].status)
            && inner.find_session_index(child_id).is_some_and(|index| {
                inner.sessions[index]
                    .codex_delegation_release
                    .as_ref()
                    .is_some_and(|release| release.needs_followup_compensation())
            });
        drop(inner);
        if restored {
            self.state
                .rearchive_undispatched_codex_child(child_id)
                .map_err(|error| {
                    ApiError::internal(format!(
                        "follow-up rejected; restoring the archive failed: {}",
                        error.message
                    ))
                })?;
        }
        Ok(restored)
    }
}
