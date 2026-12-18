// Cancelling a delegation and sending a follow-up turn to its child.
// Owns: the cancel and follow-up requests and the follow-up child's
// validation. Does not own follow-up admission rules
// (followup_admission.rs) or the terminal marking they lead to
// (lifecycle.rs). New file, split from delegations.rs.

use crate::acceptance::acceptance_evaluation_followup_admission_with_origin_locked;
use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch};
use crate::codex::retain_followup_archive_compensation_locked;
use crate::delegations::attempt_state::{
    delegation_current_hold, delegation_hold_actions_label, delegation_hold_reason_label,
};
use crate::delegations::find_parent_delegation_index_locked;
use crate::delegations::followup_admission::{
    DelegationFollowupAdmission, FollowupAdmissionReservation, codex_followup_may_restore_record,
    delegation_followup_awaits_first_turn, delegation_last_user_prompt_id_locked,
};
use crate::delegations::lifecycle::{
    delegation_is_terminal, detach_terminal_delegation_child_runtime_locked,
    mark_delegation_canceled_with_options_and_submission_locked,
};
use crate::delegations::refresh::{
    delegation_child_cancel_reason_locked, refresh_delegation_from_child_locked,
};
use crate::delegations::result_view::delegation_record_for_client_in_state;
#[cfg(test)]
use crate::delegations::review_attempts::TEST_REVIEW_BEFORE_FOLLOWUP_RESERVATION;
use crate::delegations::review_attempts::{
    MAX_RETAINED_REVIEW_ATTEMPTS, review_snapshot_matches_inner,
};
use crate::delegations::waits::refresh_delegation_waits_locked;
use crate::delegations::worker_handoff::worker_followup_request;
use crate::delegations::worktree_owner::confirm_followup_worktree_locked;
use crate::engram::source::SOURCE_OBSERVATION_DELETE_RETAINED;
use crate::runtime::DispatchTurnResult;
use crate::state::{AppState, StateInner, StopSessionOptions};
use crate::turns::parse_prompt_image_attachments;
use crate::wire::{
    Agent, ApiError, DelegationMode, DelegationStatus, DelegationStatusResponse,
    SendMessageRequest, SessionStatus,
};
use anyhow::Result;
use axum::http::StatusCode;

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

impl AppState {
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
            inner.wait_rows.begin_child_cancel(&child_session_id);
            let lifecycle_delta = refresh_delegation_from_child_locked(&mut inner, index);
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
            let wait_refresh = refresh_delegation_waits_locked(&mut inner);
            let changed = lifecycle_delta.is_some()
                || detached_child.did_mutate()
                || wait_refresh.did_mutate();
            let (revision, proof) = self
                .commit_child_cancel_locked(&mut inner, &child_session_id, changed)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist delegation status before cancel: {err:#}"
                    ))
                })?;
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
                self.confirm_child_cancel(proof)?;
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
            self.confirm_child_cancel(proof)?;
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
        inner.wait_rows.begin_child_cancel(&child_session_id);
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
        let changed =
            lifecycle_delta.is_some() || detached_child.did_mutate() || wait_refresh.did_mutate();
        let (revision, proof) = self
            .commit_child_cancel_locked(&mut inner, &child_session_id, changed)
            .map_err(|err| {
                ApiError::internal(format!("failed to persist delegation cancelation: {err:#}"))
            })?;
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
        self.confirm_child_cancel(proof)?;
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
            .map(|snapshot| self.reserve_next_review_capture_for_followup(snapshot))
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
                && (inner.delegations[index].review_result_submission_attempt
                    >= MAX_RETAINED_REVIEW_ATTEMPTS
                    || review_capture_reservation.as_ref().is_some_and(|reserved| {
                        reserved.next_submission_attempt > MAX_RETAINED_REVIEW_ATTEMPTS
                    }))
            {
                Some(ApiError::conflict(
                    "review retention capacity is exhausted; use a new delegation before another attempt",
                ))
            } else if retained_review
                .as_ref()
                .is_some_and(|saved| !review_snapshot_matches_inner(&inner, saved))
                || (custody_required
                    && review_capture_reservation.as_ref().is_none_or(|reserved| {
                        reserved.next_submission_attempt
                            <= inner.delegations[index].review_result_submission_attempt
                    }))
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
            reservation.review_capture_reservation = review_capture_reservation
                .as_ref()
                .map(|reserved| reserved.capture_key.clone());
            reservation.next_review_submission_attempt = review_capture_reservation
                .as_ref()
                .map(|reserved| reserved.next_submission_attempt);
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
                self.publish_session_waits_for_delegation_locked(&inner, delegation_id);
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
}
