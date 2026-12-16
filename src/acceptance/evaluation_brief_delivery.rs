// Typed host-brief delivery and ordinary requester contamination share the
// evaluation single-flight boundary. Caller text cannot select the host origin.

use crate::acceptance::evaluation::{
    SubmitAcceptanceEvaluationRequest, acceptance_evaluation_payload_digest,
};
#[cfg(test)]
use crate::acceptance::evaluation_api::acceptance_test_after_offer_durable_ack;
use crate::acceptance::evaluation_api::{
    AcceptanceEvaluationSubmissionInFlight, AcceptanceEvaluationSubmitAuthority,
};
use crate::acceptance::evaluation_reuse::{
    AcceptanceEvaluationReuseReservation, acceptance_evaluator_status_reusable,
};
use crate::delegations::{delegation_is_terminal, find_parent_delegation_index_locked};
use crate::state::AppState;
use crate::state::sse_broadcast::PersistDispatch;
use crate::turns::parse_prompt_image_attachments;
use crate::wire::{
    AcceptanceEvaluationSubmission, ApiError, DelegationMode, DelegationResponse, DelegationStatus,
    DelegationWritePolicy, SendMessageRequest, public_delegation_status,
};
use anyhow::Result;
impl AppState {
    pub(crate) fn recover_retained_acceptance_brief(
        &self,
        child: &str,
        request: &SubmitAcceptanceEvaluationRequest,
    ) -> Result<Option<String>, ApiError> {
        let reserved = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_delegation_index_by_child_session_id(child) else {
                return Ok(None);
            };
            let previous = inner.delegations[index].clone();
            let Some(target) = previous.acceptance_evaluation.as_ref() else {
                return Ok(None);
            };
            let retained = target
                .attempt_history
                .as_ref()
                .filter(|h| h.schema_version == 1)
                .and_then(|h| Some((h.prepared_brief.as_ref()?, h.previous.last()?)))
                .filter(|(_, old)| {
                    request.attempt_key.as_deref() == Some(old.key.as_str())
                        && old
                            .refusal
                            .as_ref()
                            .is_some_and(|r| r.code == "acceptance_evaluation_resubmit")
                });
            let Some((brief, _)) = retained else {
                return Ok(None);
            };
            match public_delegation_status(&previous) {
                DelegationStatus::Canceled => {
                    return Err(ApiError::conflict(
                        "the preceding evaluator was canceled and its retained brief cannot be offered",
                    ));
                }
                DelegationStatus::Held => {
                    return Err(ApiError::conflict(
                        "the preceding evaluator is held and its retained brief cannot be offered; resolve or cancel the hold first",
                    ));
                }
                _ => {}
            }
            if previous.mode != DelegationMode::Evaluator
                || previous.write_policy != DelegationWritePolicy::ReadOnly
                || !matches!(target.submission, AcceptanceEvaluationSubmission::None)
                || inner
                    .delegation_followup_admissions
                    .contains_key(&previous.id)
            {
                return Err(ApiError::conflict(
                    "the retained brief cannot be offered while another responsibility is active",
                ));
            }
            let prompt = brief.prompt.clone();
            let guard = AcceptanceEvaluationSubmissionInFlight::admit_locked(
                self,
                &mut inner,
                &previous.id,
            )
            .ok_or_else(|| {
                ApiError::conflict("acceptance attempt admission is already in progress")
            })?;
            (
                AcceptanceEvaluationReuseReservation {
                    previous,
                    _guard: guard,
                    automatic: true,
                },
                prompt,
            )
        };
        let (reservation, prompt) = reserved;
        let authority = AcceptanceEvaluationSubmitAuthority {
            delegation_id: reservation.previous.id.clone(),
            target: reservation
                .previous
                .acceptance_evaluation
                .as_deref()
                .unwrap()
                .clone(),
        };
        self.confirm_acceptance_evaluation_submission_durable(&authority, &reservation.previous)
            .map_err(|e| {
                ApiError::internal(format!(
                    "retained refresh target remains withheld until acknowledged: {e}"
                ))
            })?;
        self.offer_acceptance_evaluation_brief(&reservation, &prompt)?;
        Ok(Some(prompt))
    }

    pub(crate) fn reserve_requester_acceptance_followup(
        &self,
        parent: &str,
        id: &str,
        request: &SendMessageRequest,
    ) -> Result<Option<AcceptanceEvaluationSubmissionInFlight>, ApiError> {
        self.reserve_requester_acceptance_prompt(parent, id, request, false)
    }

    pub(crate) fn reserve_direct_requester_acceptance_prompt(
        &self,
        child: &str,
        request: &SendMessageRequest,
    ) -> Result<Option<AcceptanceEvaluationSubmissionInFlight>, ApiError> {
        let delegation = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_delegation_index_by_child_session_id(child)
                .filter(|i| inner.delegations[*i].mode == DelegationMode::Evaluator)
                .map(|i| {
                    (
                        inner.delegations[i].parent_session_id.clone(),
                        inner.delegations[i].id.clone(),
                    )
                })
        };
        let Some((parent, id)) = delegation else {
            return Ok(None);
        };
        self.reserve_requester_acceptance_prompt(&parent, &id, request, true)
    }

    fn reserve_requester_acceptance_prompt(
        &self,
        parent: &str,
        id: &str,
        request: &SendMessageRequest,
        direct: bool,
    ) -> Result<Option<AcceptanceEvaluationSubmissionInFlight>, ApiError> {
        parse_prompt_image_attachments(&request.attachments)?;
        if request.text.trim().is_empty() && request.attachments.is_empty() {
            return Err(ApiError::bad_request("follow-up message cannot be empty"));
        }
        let (guard, written, dispatch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = find_parent_delegation_index_locked(&inner, parent, id)?;
            if inner.delegations[index].mode != DelegationMode::Evaluator {
                return Ok(None);
            }
            if inner
                .acceptance_evaluation_submissions_in_flight
                .contains_key(id)
                || inner.delegation_followup_admissions.contains_key(id)
                || inner.delegations[index]
                    .acceptance_evaluation
                    .as_ref()
                    .is_some_and(|t| {
                        matches!(
                            t.submission,
                            AcceptanceEvaluationSubmission::Pending { .. }
                                | AcceptanceEvaluationSubmission::Unconfirmed { .. }
                        ) || t
                            .attempt_history
                            .as_ref()
                            .and_then(|h| h.prepared_brief.as_ref())
                            .is_some()
                    })
            {
                return Err(ApiError::conflict(
                    "an evaluator submission or host brief is unsettled; requester follow-up cannot overlap it",
                ));
            }
            if (!direct
                && !matches!(
                    inner.delegations[index].status,
                    DelegationStatus::Completed | DelegationStatus::Failed
                ))
                || (direct && delegation_is_terminal(inner.delegations[index].status))
            {
                return Err(ApiError::conflict(
                    "the evaluator must finish before requester follow-up",
                ));
            }
            if let Some(history) = inner.delegations[index]
                .acceptance_evaluation
                .as_mut()
                .and_then(|t| t.attempt_history.as_mut())
            {
                // Set before possible delivery, including an ambiguous failure.
                history.requester_text_tainted = true;
            }
            inner.mark_delegation_mutated(index);
            let (_, dispatch) = self
                .commit_locked_with_persist_dispatch(&mut inner)
                .map_err(|e| {
                    ApiError::internal(format!(
                        "requester follow-up taint retained but not acknowledged: {e:#}"
                    ))
                })?;
            let written = inner.delegations[index].clone();
            let guard =
                AcceptanceEvaluationSubmissionInFlight::admit_locked(self, &mut inner, id).unwrap();
            (guard, written, dispatch)
        };
        if dispatch != PersistDispatch::Synchronous {
            if let Some(target) = written.acceptance_evaluation.as_deref() {
                self.confirm_acceptance_evaluation_submission_durable(
                    &AcceptanceEvaluationSubmitAuthority {
                        delegation_id: id.to_owned(),
                        target: target.clone(),
                    },
                    &written,
                )
                .map_err(|e| {
                    ApiError::internal(format!(
                        "requester follow-up withheld until its taint is durable: {e}"
                    ))
                })?;
            }
        }
        Ok(Some(guard))
    }

    pub(crate) fn offer_acceptance_evaluation_brief(
        &self,
        reservation: &AcceptanceEvaluationReuseReservation,
        prompt: &str,
    ) -> Result<DelegationResponse, ApiError> {
        let (written, dispatch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_delegation_index(&reservation.previous.id)
                .ok_or_else(|| {
                    ApiError::conflict("evaluator disappeared before host-brief delivery")
                })?;
            let record = &inner.delegations[index];
            if !acceptance_evaluator_status_reusable(
                public_delegation_status(record),
                reservation.automatic,
            ) {
                return Err(ApiError::conflict(
                    "retained host brief remains withheld: the evaluator is not in a reusable status",
                ));
            }
            let child = inner
                .find_visible_session_index(&record.child_session_id)
                .map(|i| &inner.sessions[i])
                .ok_or_else(|| ApiError::conflict("retained brief evaluator is unavailable"))?;
            if !child.is_local_session()
                || child.session.parent_delegation_id.as_deref() != Some(record.id.as_str())
                || child.session.agent != record.agent
                || record.model.as_deref() != Some(child.session.model.as_str())
            {
                return Err(ApiError::conflict(
                    "retained host brief remains withheld: the evaluator configuration changed",
                ));
            }
            let target = inner.delegations[index]
                .acceptance_evaluation
                .as_mut()
                .unwrap();
            let brief = target
                .attempt_history
                .as_mut()
                .and_then(|h| h.prepared_brief.as_mut())
                .ok_or_else(|| ApiError::conflict("no retained host brief is available"))?;
            if brief.attempt_key != target.attempt_key
                || brief.prompt != prompt
                || brief.digest != acceptance_evaluation_payload_digest(&[prompt.to_owned()])
            {
                return Err(ApiError::conflict(
                    "host brief does not match its exact persisted attempt",
                ));
            }
            brief.offered = true;
            inner.mark_delegation_mutated(index);
            let (_, dispatch) = self
                .commit_locked_with_persist_dispatch(&mut inner)
                .map_err(|e| {
                    ApiError::internal(format!(
                        "host brief remains retained after persistence failure: {e:#}"
                    ))
                })?;
            (inner.delegations[index].clone(), dispatch)
        };
        if dispatch != PersistDispatch::Synchronous {
            self.confirm_acceptance_evaluation_submission_durable(
                &AcceptanceEvaluationSubmitAuthority {
                    delegation_id: written.id.clone(),
                    target: written.acceptance_evaluation.as_deref().unwrap().clone(),
                },
                &written,
            )
            .map_err(|e| {
                ApiError::internal(format!(
                    "host brief remains withheld until durable acknowledgement: {e}"
                ))
            })?;
        }
        #[cfg(test)]
        acceptance_test_after_offer_durable_ack();
        // A running evaluator receives the refreshed brief in its submission
        // response. A finished evaluator is rearmed with this exact host text.
        if !reservation.automatic {
            self.followup_delegation_request_with_origin(
                &written.parent_session_id,
                &written.id,
                SendMessageRequest {
                    text: prompt.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
                true,
            )?;
            self.delegation_response_from_state(&written.id)
        } else {
            // Durability acknowledgement waits off the state lock and may
            // retarget its fence onto a record that was canceled or held
            // meanwhile without altering its acceptance target. Revalidate
            // live status, exact offered brief, and capture the response
            // snapshot under one lock before handing the brief back to an
            // automatic caller.
            let expected_attempt_key = written
                .acceptance_evaluation
                .as_deref()
                .map(|target| target.attempt_key.as_str());
            let expected_digest = acceptance_evaluation_payload_digest(&[prompt.to_owned()]);
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner.find_delegation_index(&written.id).ok_or_else(|| {
                ApiError::conflict("evaluator disappeared before host-brief response handoff")
            })?;
            let record = &inner.delegations[index];
            if !acceptance_evaluator_status_reusable(public_delegation_status(record), true) {
                return Err(ApiError::conflict(
                    "retained host brief remains withheld: the evaluator is no longer in a reusable status",
                ));
            }
            let child = inner
                .find_visible_session_index(&record.child_session_id)
                .map(|i| &inner.sessions[i])
                .ok_or_else(|| ApiError::conflict("retained brief evaluator is unavailable"))?;
            if !child.is_local_session()
                || child.session.parent_delegation_id.as_deref() != Some(record.id.as_str())
                || child.session.agent != record.agent
                || record.model.as_deref() != Some(child.session.model.as_str())
            {
                return Err(ApiError::conflict(
                    "retained host brief remains withheld: the evaluator configuration changed",
                ));
            }
            let valid_offer = record
                .acceptance_evaluation
                .as_deref()
                .is_some_and(|target| {
                    Some(target.attempt_key.as_str()) == expected_attempt_key
                        && target
                            .attempt_history
                            .as_ref()
                            .and_then(|h| h.prepared_brief.as_ref())
                            .is_some_and(|brief| {
                                brief.offered
                                    && brief.attempt_key == target.attempt_key
                                    && brief.prompt == prompt
                                    && brief.digest == expected_digest
                            })
                });
            if !valid_offer {
                return Err(ApiError::conflict(
                    "retained host brief changed before automatic response handoff",
                ));
            }
            self.delegation_response_from_state_locked(&inner, &written.id)
        }
    }
}
