// Reading delegations: one record, a parent's list, a result and its output
// pages, and whether the child's original output can still be read.
// Owns: the read endpoints' state lookups. Does not own how a result is
// taken from the child or shaped for a client (child_outcome.rs,
// result_view.rs). New file, split from delegations.rs.

#[cfg(test)]
use crate::delegations::TEST_RESULT_OUTPUT_AFTER_WINDOW_CHECK;
use crate::delegations::child_outcome::{
    assistant_delegation_result_candidate_raw_text,
    child_current_turn_window_complete_before_prompt,
    delegation_child_authoritative_output_for_delegation,
    delegation_child_authoritative_output_for_delegation_before_prompt,
    latest_non_stop_current_turn_assistant_message_id_before_prompt,
};
use crate::delegations::find_parent_delegation_index_locked;
use crate::delegations::lifecycle::{
    delegation_is_terminal, detach_terminal_delegation_child_runtime_locked,
};
use crate::delegations::refresh::refresh_delegation_from_child_locked;
use crate::delegations::result_parser::is_delegation_stop_marker;
use crate::delegations::result_view::{
    delegation_record_for_client_in_state, delegation_result_for_record_in_state,
    delegation_result_output_page, delegation_summary_from_record,
    validate_delegation_result_output_page,
};
use crate::delegations::waits::refresh_delegation_waits_for_delegation_locked;
use crate::messages::{SESSION_IN_MEMORY_MESSAGE_LIMIT, session_message_count};
use crate::paths::normalize_optional_identifier;
use crate::state::{AppState, StateInner};
use crate::wire::{
    ApiError, DelegationAcceptanceEvaluation, DelegationListResponse, DelegationMode,
    DelegationRecord, DelegationResponse, DelegationResultOutputResponse, DelegationResultResponse,
    DelegationStatus, DelegationStatusResponse,
};
use anyhow::Result;

impl AppState {
    pub(crate) fn delegation_response_from_state(
        &self,
        delegation_id: &str,
    ) -> Result<DelegationResponse, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        self.delegation_response_from_state_locked(&inner, delegation_id)
    }

    pub(crate) fn delegation_response_from_state_locked(
        &self,
        inner: &StateInner,
        delegation_id: &str,
    ) -> Result<DelegationResponse, ApiError> {
        let delegation = inner
            .find_delegation_index(delegation_id)
            .and_then(|index| inner.delegations.get(index))
            .map(|record| delegation_record_for_client_in_state(inner, record))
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
                .as_deref()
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OriginalOutputAvailability {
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

pub(super) fn delegation_is_legacy_unstarted_followup_cancel(
    delegation: &DelegationRecord,
) -> bool {
    delegation_uses_transcript_completeness_provenance(delegation)
        && delegation.status == DelegationStatus::Canceled
        && delegation
            .result
            .as_ref()
            .is_some_and(|result| result.summary == FOLLOWUP_CANCELED_BEFORE_START_SUMMARY)
}

pub(super) fn delegation_is_legacy_canceled_with_unconfirmed_attribution(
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

pub(super) fn delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(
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

pub(super) fn delegation_original_output_availability_in_state(
    inner: &StateInner,
    delegation: &DelegationRecord,
) -> OriginalOutputAvailability {
    delegation_original_output_availability_in_state_before_prompt(inner, delegation, None)
}

pub(super) fn delegation_original_output_availability_in_state_before_prompt(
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
