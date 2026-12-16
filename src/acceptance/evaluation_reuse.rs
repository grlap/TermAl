// Explicit evaluator reuse: reserves the existing submission/follow-up boundary
// before reads, then transfers a fully prepared target after its durable ACK.

use crate::acceptance::evaluation::{
    AcceptanceEvaluationTargetSeed, acceptance_evaluation_payload_digest,
};
#[cfg(test)]
use crate::acceptance::evaluation_api::acceptance_test_before_attempt_install;
use crate::acceptance::evaluation_api::{
    AcceptanceEvaluationSubmissionInFlight, AcceptanceEvaluationSubmitAuthority,
    RequestAcceptanceEvaluationRequest, acceptance_evaluation_host_target_locked,
    acceptance_evaluation_target_admission_locked,
};
use crate::acceptance::evaluation_attempts::{
    AcceptanceEvaluationPreparedBrief, AcceptanceEvaluationPreviousAttempt,
    MAX_ACCEPTANCE_EVALUATOR_ATTEMPTS, acceptance_evaluation_attempt_prompt,
    acceptance_evaluation_ordinal_key, next_acceptance_attempt_sequence,
};
use crate::acceptance::evidence_recovery::AcceptanceEvidenceRecovery;
use crate::acceptance::retired_checks::AcceptanceRetiredCheckSnapshot;
use crate::delegations::MAX_DELEGATION_PROMPT_BYTES;
use crate::state::AppState;
use crate::state::sse_broadcast::PersistDispatch;
use crate::wire::{
    AcceptanceEvaluationMode, AcceptanceEvaluationSubmission, ApiError, DelegationMode,
    DelegationRecord, DelegationStatus, DelegationWritePolicy, public_delegation_status,
};
use anyhow::Result;
use std::sync::{Arc, Mutex};
pub(crate) fn acceptance_evaluator_status_reusable(
    status: DelegationStatus,
    automatic: bool,
) -> bool {
    if matches!(status, DelegationStatus::Canceled | DelegationStatus::Held) {
        return false;
    }
    automatic
        || matches!(
            status,
            DelegationStatus::Completed | DelegationStatus::Failed
        )
}

pub(crate) struct AcceptanceEvaluationReuseReservation {
    pub(crate) previous: DelegationRecord,
    pub(crate) _guard: AcceptanceEvaluationSubmissionInFlight,
    pub(crate) automatic: bool,
}

impl AppState {
    pub(crate) fn reserve_acceptance_evaluation_reuse(
        &self,
        parent: &str,
        request: &RequestAcceptanceEvaluationRequest,
        automatic: bool,
    ) -> Result<Option<AcceptanceEvaluationReuseReservation>, ApiError> {
        let Some(id) = request.reuse_delegation_id.as_deref() else {
            return Ok(None);
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let store = acceptance_evaluation_host_target_locked(&inner, parent)?.store;
        let index = inner.find_delegation_index(id).ok_or_else(|| {
            ApiError::bad_request("reuseDelegationId is not an evaluator of this parent and task")
        })?;
        let previous = inner.delegations[index].clone();
        let target = previous
            .acceptance_evaluation
            .as_ref()
            .filter(|t| t.judges(&store, request.work_ref.trim()));
        if previous.parent_session_id != parent
            || previous.mode != DelegationMode::Evaluator
            || target.is_none()
        {
            return Err(ApiError::bad_request(
                "reuseDelegationId must name an Evaluator child of this parent for the same store and item",
            ));
        }
        let target = target.unwrap();
        let status = public_delegation_status(&previous);
        if inner
            .acceptance_evaluation_submissions_in_flight
            .contains_key(id)
            || inner.delegation_followup_admissions.contains_key(id)
            || matches!(
                target.submission,
                AcceptanceEvaluationSubmission::Pending { .. }
                    | AcceptanceEvaluationSubmission::Unconfirmed { .. }
            )
            || (matches!(status, DelegationStatus::Queued | DelegationStatus::Running)
                && !automatic)
        {
            return Err(ApiError::conflict(
                "the preceding evaluation or brief delivery is unsettled or still active; settle its exact stored submission before requesting another judgment",
            ));
        }
        if status == DelegationStatus::Held {
            return Err(ApiError::conflict(
                "the preceding evaluator is held and cannot be reused; resolve or cancel the hold first",
            ));
        }
        if status == DelegationStatus::Canceled {
            if automatic {
                return Err(ApiError::conflict(
                    "the preceding evaluator was canceled and cannot be reused; automatic reuse is unavailable",
                ));
            }
            if target
                .attempt_history
                .as_ref()
                .and_then(|h| h.prepared_brief.as_ref())
                .is_some()
            {
                return Err(ApiError::conflict(
                    "the preceding evaluator was canceled and its retained brief cannot be offered; omit reuseDelegationId to request a fresh evaluator",
                ));
            }
        }
        if automatic
            && !target
                .attempt_history
                .as_ref()
                .and_then(|h| h.refusal.as_ref())
                .is_some_and(|r| r.code == "acceptance_evaluation_resubmit")
        {
            return Err(ApiError::conflict(
                "only a confirmed typed resubmit refusal admits automatic refresh",
            ));
        }
        let guard = AcceptanceEvaluationSubmissionInFlight::admit_locked(self, &mut inner, id)
            .ok_or_else(|| {
                ApiError::conflict("evaluation attempt admission is already in progress")
            })?;
        Ok(Some(AcceptanceEvaluationReuseReservation {
            previous,
            _guard: guard,
            automatic,
        }))
    }

    pub(crate) fn acceptance_evaluation_reuse_reason(
        &self,
        reservation: &AcceptanceEvaluationReuseReservation,
        seed: &AcceptanceEvaluationTargetSeed,
        cwd: &str,
        policy_known: bool,
    ) -> Option<String> {
        let previous = &reservation.previous;
        match public_delegation_status(previous) {
            DelegationStatus::Canceled => {
                return Some(
                    "the preceding evaluator was canceled and cannot be reused".to_owned(),
                );
            }
            DelegationStatus::Held => {
                return Some("the preceding evaluator is held and cannot be reused".to_owned());
            }
            _ => {}
        }
        let old = previous.acceptance_evaluation.as_ref()?;
        let Some(history) = old
            .attempt_history
            .as_ref()
            .filter(|h| h.schema_version == 1)
        else {
            return Some("legacy or unreadable spawn-time evaluator evidence".to_owned());
        };
        if history.ordinal >= MAX_ACCEPTANCE_EVALUATOR_ATTEMPTS {
            return Some("the cap of three attempt keys was reached".to_owned());
        }
        if history.requester_text_tainted {
            return Some(
                "requester text was delivered or its delivery cannot be excluded".to_owned(),
            );
        }
        if history.identity_refused {
            return Some("Engram refused this evaluator's independence".to_owned());
        }
        if history.unfinished_evidence.is_some() {
            return Some(
                "the preceding evidence read ended unfinished; select a fresh evaluator".to_owned(),
            );
        }
        if !policy_known || seed.mode != AcceptanceEvaluationMode::IndependentSession {
            return Some(
                "current policy or task pin does not establish independent_session admission"
                    .to_owned(),
            );
        }
        if previous.write_policy != DelegationWritePolicy::ReadOnly
            || history.parent_session_id != previous.parent_session_id
            || history.child_session_id != previous.child_session_id
            || history.cwd != previous.cwd
            || cwd != history.cwd
        {
            return Some("the persisted spawn-time evaluator scope no longer matches".to_owned());
        }
        let Some(identity) = seed.reuse_identity.as_ref() else {
            return Some("canonical identity is unavailable".to_owned());
        };
        if identity.work_id != history.identity.work_id
            || identity.active_run_id != history.identity.active_run_id
            || identity.root_execution_id != history.identity.root_execution_id
            || identity.run_generation != history.identity.run_generation
        {
            return Some("the canonical work or run changed".to_owned());
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let child = inner
            .find_session_index(&previous.child_session_id)
            .map(|i| &inner.sessions[i]);
        if child.is_none_or(|c| {
            c.hidden
                || !c.is_local_session()
                || c.session.parent_delegation_id.as_deref() != Some(previous.id.as_str())
                || !c.queued_prompts.is_empty()
        }) {
            return Some("the local evaluator is missing or has pending delivery".to_owned());
        }
        let child = child.unwrap();
        if child.session.agent != previous.agent
            || previous.model.as_deref() != Some(child.session.model.as_str())
        {
            return Some(
                "the live evaluator agent or model differs from its persisted spawn configuration"
                    .to_owned(),
            );
        }
        None
    }

    pub(crate) fn install_reused_acceptance_evaluation(
        &self,
        reservation: &AcceptanceEvaluationReuseReservation,
        seed: AcceptanceEvaluationTargetSeed,
        prompt: String,
        retired_snapshot: Option<&AcceptanceRetiredCheckSnapshot>,
    ) -> Result<String, ApiError> {
        let previous = &reservation.previous;
        if !acceptance_evaluator_status_reusable(
            public_delegation_status(previous),
            reservation.automatic,
        ) {
            return Err(ApiError::conflict(
                "the preceding evaluator is not in a reusable status",
            ));
        }
        let old = previous.acceptance_evaluation.as_deref().unwrap();
        // Re-prove the settled prior record before replacing it, including a
        // retry after an acknowledgement was lost in the previous call.
        let old_authority = AcceptanceEvaluationSubmitAuthority {
            delegation_id: previous.id.clone(),
            target: old.clone(),
        };
        self.confirm_acceptance_evaluation_submission_durable(&old_authority, previous)
            .map_err(|e| {
                ApiError::internal(format!(
                    "the previous attempt is not acknowledged durable: {e}"
                ))
            })?;
        let mut history = old
            .attempt_history
            .clone()
            .ok_or_else(|| ApiError::conflict("legacy evaluator cannot be reused"))?;
        if history.schema_version != 1 || history.ordinal >= MAX_ACCEPTANCE_EVALUATOR_ATTEMPTS {
            return Err(ApiError::conflict(
                "this evaluator cannot mint another attempt key",
            ));
        }
        history.previous.push(AcceptanceEvaluationPreviousAttempt {
            ordinal: history.ordinal,
            key: old.attempt_key.clone(),
            acceptance_basis: old.acceptance_basis,
            evidence_basis: old.evidence_basis,
            source_fingerprint: old.source_fingerprint.clone(),
            source_id: old.source_id.clone(),
            submission: old.submission.clone(),
            refusal: history.refusal.take(),
        });
        // A new key is a new attempt, with its own one re-submission.
        history.citation_retry = None;
        history.ordinal += 1;
        history.evidence_recovery_enabled = seed.evidence_recovery.is_some();
        history.unfinished_evidence = None;
        let key = acceptance_evaluation_ordinal_key(&previous.id, history.ordinal);
        let prompt =
            acceptance_evaluation_attempt_prompt(&prompt, &key, history.ordinal, Some(old), &seed);
        if prompt.len() > MAX_DELEGATION_PROMPT_BYTES {
            return Err(ApiError::bad_request(
                "host-authored re-evaluation brief is too large",
            ));
        }
        history.prepared_brief = Some(AcceptanceEvaluationPreparedBrief {
            attempt_key: key.clone(),
            digest: acceptance_evaluation_payload_digest(&[prompt.clone()]),
            prompt: prompt.clone(),
            offered: false,
        });
        #[cfg(test)]
        acceptance_test_before_attempt_install(true);
        let (written, dispatch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_delegation_index(&previous.id)
                .ok_or_else(|| ApiError::conflict("evaluator delegation disappeared"))?;
            if inner.delegations[index] != *previous
                || inner
                    .delegation_followup_admissions
                    .contains_key(&previous.id)
            {
                return Err(ApiError::conflict(
                    "evaluator changed during fresh-attempt preparation",
                ));
            }
            let child = inner
                .find_visible_session_index(&previous.child_session_id)
                .map(|i| &inner.sessions[i])
                .ok_or_else(|| {
                    ApiError::conflict("the evaluator disappeared during preparation")
                })?;
            if !child.is_local_session()
                || child.session.parent_delegation_id.as_deref() != Some(previous.id.as_str())
                || child.session.agent != previous.agent
                || previous.model.as_deref() != Some(child.session.model.as_str())
                || !child.queued_prompts.is_empty()
            {
                return Err(ApiError::conflict(
                    "the evaluator configuration or delivery changed during preparation",
                ));
            }
            acceptance_evaluation_target_admission_locked(
                &inner,
                &previous.parent_session_id,
                &seed,
                Some(&previous.id),
            )?;
            if let Some(snapshot) = retired_snapshot {
                snapshot
                    .require_unchanged_locked(&inner)
                    .map_err(|refusal| refusal.into_api_error(&seed.work_ref))?;
            }
            history.attempt_sequence = next_acceptance_attempt_sequence(&inner);
            let recovery = seed.evidence_recovery.clone();
            let mut target = seed.into_target(key, &previous.parent_session_id);
            target.attempt_history = Some(history);
            inner.acceptance_evidence_recovery.remove(&old.attempt_key);
            if let Some(manifest) = recovery {
                inner.acceptance_evidence_recovery.insert(
                    target.attempt_key.clone(),
                    Arc::new(Mutex::new(AcceptanceEvidenceRecovery::new(
                        manifest,
                        target.clone(),
                    ))),
                );
            }
            inner.delegations[index].acceptance_evaluation = Some(Box::new(target));
            inner.mark_delegation_mutated(index);
            let (_, dispatch) = self.commit_locked_with_persist_dispatch(&mut inner)
                .map_err(|e| ApiError::internal(format!("new attempt retained but not acknowledged; inspect this delegation before retrying: {e:#}")))?;
            (inner.delegations[index].clone(), dispatch)
        };
        let authority = AcceptanceEvaluationSubmitAuthority {
            delegation_id: written.id.clone(),
            target: written.acceptance_evaluation.as_deref().unwrap().clone(),
        };
        if dispatch != PersistDispatch::Synchronous {
            self.confirm_acceptance_evaluation_submission_durable(&authority, &written)
                .map_err(|e| ApiError::internal(format!("new attempt retained but its brief remains withheld until durable acknowledgement: {e}")))?;
        }
        Ok(prompt)
    }
}
