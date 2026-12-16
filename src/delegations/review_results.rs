/*
Structured delegated-review result protocol.

This layer owns request validation, durable mailbox projection, recovery, and
boot reconciliation. Generic mailbox transport remains in mailboxes/;
delegation lifecycle terminalization remains in lifecycle.rs.
*/

use crate::cold_transcript::{ColdWindowHydrationError, ColdWindowPin};
use crate::delegations::attempt_state::{
    clear_delegation_attempt_presentation, delegation_attempt_live_before_provider_handoff,
};
use crate::delegations::followup_admission::delegation_followup_awaits_first_turn;
use crate::delegations::{
    DelegationChildOutcome, DelegationLifecycleDelta, DelegationWaitRefresh,
    DetachedDelegationChildRuntime, MAX_DELEGATION_RESULT_FINDINGS,
    child_current_turn_window_complete, compact_delegation_public_summary,
    delegation_child_outcome, delegation_is_terminal, delegation_result_output_is_summary_only,
    detach_terminal_delegation_child_runtime_locked,
    latest_non_stop_current_turn_assistant_message_id, record_delegation_workspace_observations,
    refresh_delegation_from_child_locked, refresh_delegation_waits_locked,
    settle_terminal_delegation_child_locked, update_parent_delegation_card_locked,
};
use crate::mailboxes::{
    MAX_MAILBOX_BODY_BYTES, MailboxAppendInput, MailboxAppendReceipt, MailboxAppendResult,
    MailboxDispatchOutcomeRecord, MailboxIdempotencyRecord, mailbox_api_error,
};
use crate::messages::{SESSION_IN_MEMORY_MESSAGE_LIMIT, session_message_count};
use crate::state::{AppState, StateInner, StateMutex};
use crate::turns::stamp_now;
use crate::wire::{
    ApiError, DelegationCommandResult, DelegationFinding, DelegationMode, DelegationRecord,
    DelegationResult, DelegationReviewMailboxResult, DelegationStatus, ParallelAgentStatus,
    SessionStatus, SubmitDelegationReviewResultRequest,
};
use anyhow::Result;
use std::sync::Arc;

pub(crate) const DELEGATION_REVIEW_RESULT_TOPIC: &str = "delegation-review-result/v1";
pub(crate) const DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN: &str = "delegation-review-*";

pub(crate) fn reserved_delegation_review_message(topic: Option<&str>, key: &str) -> bool {
    topic.is_some_and(|topic| topic.starts_with("delegation-review-"))
        || key.starts_with("delegation-review-result-v1-")
        || key.starts_with("delegation-review-terminal-")
}
pub(crate) const DELEGATION_REVIEW_RESULT_KIND: &str = "delegationReviewResult";
pub(crate) const DELEGATION_REVIEW_RESULT_SCHEMA_VERSION: u32 = 1;
const MAX_DELEGATION_REVIEW_RESULT_LIST_ITEMS: usize = 200;
pub(crate) const MAX_DELEGATION_REVIEW_RESULT_TEXT_CHARS: usize = 16 * 1024;

/// Releases the in-flight submission count on drop. Because `Drop` locks
/// `StateInner`, callers must drop `ValidatedDelegationReviewMailboxSubmission`
/// outside any `StateInner` lock scope.
struct InFlightDelegationReviewSubmissionGuard {
    inner: Arc<StateMutex<StateInner>>,
    key: (String, u32),
    released: bool,
}

enum ReviewSubmissionRecordError {
    /// Concurrent lifecycle work made this submission attempt or envelope
    /// obsolete (link changed, attempt advanced, canceled, or already completed).
    ObsoleteConflict(ApiError),
    /// Transient persistence or parent-window hydration failure; the durable
    /// envelope remains eligible for recovery retry.
    Retryable(ApiError),
}

impl ReviewSubmissionRecordError {
    fn into_api_error(self) -> ApiError {
        match self {
            Self::ObsoleteConflict(err) | Self::Retryable(err) => err,
        }
    }
}

impl std::fmt::Debug for InFlightDelegationReviewSubmissionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InFlightDelegationReviewSubmissionGuard")
            .field("key", &self.key)
            .finish()
    }
}

impl InFlightDelegationReviewSubmissionGuard {
    fn release(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((count, deferred)) = inner
            .in_flight_delegation_review_submissions
            .get_mut(&self.key)
        {
            if *count <= 1 {
                let (_, deferred) = inner
                    .in_flight_delegation_review_submissions
                    .remove(&self.key)
                    .unwrap_or((0, false));
                return deferred;
            }
            *count -= 1;
            return *deferred;
        }
        false
    }
}

impl Drop for InFlightDelegationReviewSubmissionGuard {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[derive(Debug)]
pub(crate) struct ValidatedDelegationReviewMailboxSubmission {
    pub(crate) delegation_id: String,
    pub(crate) parent_session_id: String,
    pub(crate) child_session_id: String,
    pub(crate) submission_attempt: u32,
    pub(crate) sender_name: String,
    pub(crate) target_name: String,
    pub(crate) envelope: DelegationReviewMailboxResult,
    in_flight_guard: Option<InFlightDelegationReviewSubmissionGuard>,
}

impl ValidatedDelegationReviewMailboxSubmission {
    fn release_in_flight(mut self) -> bool {
        self.in_flight_guard
            .as_mut()
            .is_some_and(InFlightDelegationReviewSubmissionGuard::release)
    }
}

impl AppState {
    /// Checks off-lock whether the durable review mailbox already holds an
    /// envelope for `(child_session_id, delegation_id, attempt)`. Fails closed
    /// (`true`) if durable mailbox state cannot be inspected.
    pub(crate) fn durable_review_submission_present(
        &self,
        child_session_id: &str,
        delegation_id: &str,
        attempt: u32,
    ) -> bool {
        #[cfg(test)]
        let mailbox_enabled = self.mailbox_store.connection_if_enabled().is_some();
        #[cfg(not(test))]
        let mailbox_enabled = true;
        if !mailbox_enabled {
            return false;
        }
        match self
            .mailbox_store
            .read_delegation_review_result_for_recovery(
                child_session_id,
                &delegation_review_result_idempotency_key(delegation_id, attempt),
            ) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            // Fail closed when durable mailbox state cannot be inspected.
            Err(_) => true,
        }
    }

    /// Accepts the one mailbox message shape available to delegation children.
    /// The route derives every identity and delivery field from the durable
    /// delegation link; the model supplies only the bounded review payload.
    pub(crate) fn submit_delegation_review_result(
        &self,
        child_session_id: &str,
        request: SubmitDelegationReviewResultRequest,
    ) -> std::result::Result<MailboxAppendReceipt, ApiError> {
        let submission = self.validate_delegation_review_submission(child_session_id, request)?;
        let result = self.persist_validated_delegation_review_submission(&submission);
        let deferred_refresh = submission.release_in_flight();
        if result.is_err() && deferred_refresh {
            let _ = self.refresh_delegation_for_child_session(child_session_id);
        }
        result
    }

    pub(crate) fn persist_validated_delegation_review_submission(
        &self,
        submission: &ValidatedDelegationReviewMailboxSubmission,
    ) -> std::result::Result<MailboxAppendReceipt, ApiError> {
        let input = MailboxAppendInput {
            sender_session_id: submission.child_session_id.clone(),
            sender_name: submission.sender_name.clone(),
            target_session_id: submission.parent_session_id.clone(),
            target_name: submission.target_name.clone(),
            body: serde_json::to_string(&submission.envelope).map_err(|err| {
                ApiError::internal(format!(
                    "failed to encode validated delegation review result: {err}"
                ))
            })?,
            idempotency_key: delegation_review_result_idempotency_key(
                &submission.delegation_id,
                submission.submission_attempt,
            ),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!(
                "{}:{}",
                submission.delegation_id, submission.submission_attempt
            )),
        };
        let appended = self
            .mailbox_store
            .append_delegation_review_result(&input)
            .map_err(mailbox_api_error)?;
        let MailboxAppendResult {
            mut receipt,
            finalization: _dispatch_finalization,
        } = appended;

        // Promote only after the child lifecycle independently reaches a
        // terminal state. Persisting this provisional value after the durable
        // mailbox append keeps normal parent fan-in free from Markdown parsing.
        // Mailbox idempotency accepts only this exact serialized envelope for
        // the attempt; delegation state is projected from that same envelope
        // so the two durable views cannot choose different review payloads.
        let record_result = self.record_delegation_review_submission(&submission);
        record_result?;

        if !receipt.duplicate {
            match self
                .mailbox_store
                .record_initial_dispatch_outcome(&receipt.message_id, "durableButNotWoken")
            {
                Ok(MailboxDispatchOutcomeRecord::Recorded { .. }) => {}
                Ok(MailboxDispatchOutcomeRecord::AlreadyFinalized { dispatch_outcome }) => {
                    receipt.notification_disposition = dispatch_outcome
                }
                Err(err) => {
                    eprintln!(
                        "mailbox> review result {} committed, but its non-waking disposition could not be finalized: {err:#}",
                        receipt.message_id
                    );
                }
            }
        }
        Ok(receipt)
    }

    /// Records one recovery probe only if the delegation still represents the
    /// attempt observed before coordination-store I/O. Rearm increments the
    /// attempt, so a stale miss or quarantine can never suppress the next turn.
    pub(crate) fn record_delegation_review_recovery_probe(
        &self,
        child_session_id: &str,
        delegation_id: &str,
        parent_session_id: &str,
        submission_attempt: u32,
        recovery_error: Option<String>,
    ) -> std::result::Result<(), ApiError> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(delegation_index) = inner.indexed_delegation_for_child(child_session_id) else {
            return Ok(());
        };
        let delegation = &inner.delegations[delegation_index];
        if delegation.id != delegation_id
            || delegation.parent_session_id != parent_session_id
            || delegation.review_result_submission_attempt != submission_attempt
            || delegation.mode != DelegationMode::Reviewer
            || delegation.review_result_schema_version.is_some()
            || delegation.submitted_review_result.is_some()
            || !matches!(
                delegation.status,
                DelegationStatus::Running | DelegationStatus::Failed
            )
        {
            return Ok(());
        }
        if delegation.review_result_recovery_probe_attempt == Some(submission_attempt)
            && delegation.review_result_recovery_error == recovery_error
        {
            return Ok(());
        }

        let diagnostic_note = recovery_error.as_ref().map(|reason| {
            format!("Durable structured review result was quarantined during recovery: {reason}")
        });
        let record = &mut inner.delegations[delegation_index];
        record.review_result_recovery_probe_attempt = Some(submission_attempt);
        record.review_result_recovery_error = recovery_error;
        if let (Some(result), Some(note)) = (record.result.as_mut(), diagnostic_note) {
            if result.status == DelegationStatus::Failed && !result.notes.contains(&note) {
                result.notes.push(note);
            }
        }
        inner.mark_delegation_mutated(delegation_index);
        self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!(
                "failed to persist structured review recovery diagnostic: {err:#}"
            ))
        })?;
        Ok(())
    }

    /// Restores a validated per-attempt review envelope that reached the
    /// durable mailbox but not the primary delegation row (for example after
    /// a process exit between those two independent SQLite commits).
    ///
    /// Mailbox I/O intentionally happens without the main state mutex. The
    /// final record step revalidates the live delegation link and attempt
    /// before applying the recovered envelope.
    pub(crate) fn recover_durable_delegation_review_submission(
        &self,
        child_session_id: &str,
    ) -> std::result::Result<(), ApiError> {
        #[cfg(test)]
        if self.mailbox_store.connection_if_enabled().is_none() {
            // Lightweight state-only tests intentionally disable the separate
            // coordination database; they exercise lifecycle behavior without
            // a durable mailbox to reconcile.
            return Ok(());
        }
        let recovery = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(delegation_index) = inner.indexed_delegation_for_child(child_session_id)
            else {
                return Ok(());
            };
            let delegation = &inner.delegations[delegation_index];
            let canceled_needs_fail_closed = delegation.status == DelegationStatus::Canceled
                && (delegation.attempt.failed_without_output
                    || delegation
                        .result
                        .as_ref()
                        .is_some_and(|result| result.findings_incomplete != Some(true)));
            if delegation.mode != DelegationMode::Reviewer
                || delegation.review_result_schema_version.is_some()
                || delegation.submitted_review_result.is_some()
                || !(matches!(
                    delegation.status,
                    DelegationStatus::Running | DelegationStatus::Failed
                ) || canceled_needs_fail_closed)
            {
                return Ok(());
            }
            if delegation.status == DelegationStatus::Running
                && (delegation_followup_awaits_first_turn(&inner, delegation)
                    || matches!(
                        delegation_child_outcome(&inner, child_session_id),
                        DelegationChildOutcome::Running
                    ))
            {
                return Ok(());
            }
            (
                delegation.id.clone(),
                delegation.parent_session_id.clone(),
                delegation.review_result_submission_attempt,
            )
        };
        let (delegation_id, parent_session_id, submission_attempt) = recovery;
        let idempotency_key =
            delegation_review_result_idempotency_key(&delegation_id, submission_attempt);
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(delegation_index) = inner.indexed_delegation_for_child(child_session_id)
            else {
                return Ok(());
            };
            if inner.delegations[delegation_index].review_result_recovery_probe_attempt
                == Some(submission_attempt)
            {
                return Ok(());
            }
        }
        let Some(stored) = self
            .mailbox_store
            .read_delegation_review_result_for_recovery(child_session_id, &idempotency_key)
            .map_err(mailbox_api_error)?
        else {
            return self.record_delegation_review_recovery_probe(
                child_session_id,
                &delegation_id,
                &parent_session_id,
                submission_attempt,
                None,
            );
        };
        let recovery_error = match validated_review_submission_envelope(
            &stored,
            &parent_session_id,
            child_session_id,
            &delegation_id,
            submission_attempt,
        ) {
            Ok(envelope) => {
                if let Err(err) = self.record_delegation_review_submission_inner(
                    &ValidatedDelegationReviewMailboxSubmission {
                        delegation_id: delegation_id.clone(),
                        parent_session_id: parent_session_id.clone(),
                        child_session_id: child_session_id.to_owned(),
                        submission_attempt,
                        sender_name: stored.sender_name.clone(),
                        target_name: stored.target_name.clone(),
                        envelope,
                        in_flight_guard: None,
                    },
                ) {
                    // An obsolete conflict means concurrent lifecycle work made
                    // this attempt obsolete or already installed terminal truth.
                    // Retryable failures (including parent-window hydration
                    // conflicts and persistence failures) leave the envelope
                    // applicable and must block fan-in so the next call retries.
                    match err {
                        ReviewSubmissionRecordError::ObsoleteConflict(err) => {
                            eprintln!(
                                "delegation review> durable result for child `{child_session_id}` became obsolete during recovery: {}",
                                err.message
                            );
                        }
                        ReviewSubmissionRecordError::Retryable(err) => {
                            return Err(err);
                        }
                    }
                }
                None
            }
            Err(reason) => Some(reason),
        };
        if let Some(reason) = recovery_error {
            eprintln!(
                "delegation review> quarantined durable result for child `{child_session_id}`: {reason}"
            );
            self.record_delegation_review_recovery_probe(
                child_session_id,
                &delegation_id,
                &parent_session_id,
                submission_attempt,
                Some(reason),
            )?;
        }
        match self
            .mailbox_store
            .record_initial_dispatch_outcome(&stored.message_id, "durableButNotWoken")
        {
            Ok(MailboxDispatchOutcomeRecord::Recorded { .. })
            | Ok(MailboxDispatchOutcomeRecord::AlreadyFinalized { .. }) => {}
            Err(err) => eprintln!(
                "mailbox> recovered review result {}, but its non-waking disposition could not be finalized: {err:#}",
                stored.message_id
            ),
        }
        Ok(())
    }

    pub(crate) fn reconcile_durable_delegation_review_submissions_after_boot(&self) {
        let child_session_ids = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .delegations
                .iter()
                .filter(|delegation| {
                    delegation.mode == DelegationMode::Reviewer
                        && delegation.review_result_schema_version.is_none()
                        && delegation.submitted_review_result.is_none()
                })
                .map(|delegation| delegation.child_session_id.clone())
                .collect::<Vec<_>>()
        };
        for child_session_id in child_session_ids {
            if let Err(err) = self.recover_durable_delegation_review_submission(&child_session_id) {
                eprintln!(
                    "delegation review> failed recovering durable result for child `{child_session_id}`: {}",
                    err.message
                );
                continue;
            }
            if let Err(err) = self.refresh_delegation_for_child_session(&child_session_id) {
                eprintln!(
                    "delegation review> failed refreshing child `{child_session_id}` after durable result recovery: {err:#}"
                );
            }
        }
    }

    pub(crate) fn validate_delegation_review_submission(
        &self,
        child_session_id: &str,
        request: SubmitDelegationReviewResultRequest,
    ) -> std::result::Result<ValidatedDelegationReviewMailboxSubmission, ApiError> {
        validate_delegation_review_result_request(&request)?;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let delegation_index = inner
            .find_delegation_index_by_child_session_id(child_session_id)
            .ok_or_else(|| {
                ApiError::bad_request("structured review results require a linked delegation child")
            })?;
        let delegation = &inner.delegations[delegation_index];
        if delegation.child_session_id != child_session_id
            || delegation.mode != DelegationMode::Reviewer
        {
            return Err(ApiError::bad_request(
                "structured review results are accepted only from current reviewer children",
            ));
        }
        if delegation.status != DelegationStatus::Running
            && !((delegation.status == DelegationStatus::Completed
                || delegation.status == DelegationStatus::Failed)
                && delegation.review_result_schema_version
                    == Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION))
        {
            return Err(ApiError::conflict(
                "delegation is no longer accepting a structured review result",
            ));
        }
        if delegation.status == DelegationStatus::Running
            && delegation_attempt_live_before_provider_handoff(
                &inner,
                delegation,
                delegation_followup_awaits_first_turn(&inner, delegation),
            )
        {
            return Err(ApiError::conflict(
                "delegation attempt has not started yet; wait for its turn to begin before submitting a structured review result",
            ));
        }
        let child_index = inner
            .find_session_index(child_session_id)
            .ok_or_else(|| ApiError::not_found("delegation child session not found"))?;
        let parent_index = inner
            .find_visible_session_index(&delegation.parent_session_id)
            .ok_or_else(ApiError::local_session_missing)?;
        let child = &inner.sessions[child_index];
        let parent = &inner.sessions[parent_index];
        if child.hidden
            || !child.is_local_session()
            || child.session.parent_delegation_id.as_deref() != Some(delegation.id.as_str())
        {
            return Err(ApiError::bad_request(
                "review result sender is not the linked local delegation child",
            ));
        }
        if parent.hidden
            || !parent.is_local_session()
            || parent.session.parent_delegation_id.is_some()
            || inner
                .find_delegation_index_by_child_session_id(&parent.session.id)
                .is_some()
        {
            return Err(ApiError::bad_request(
                "review result target must be a local root session",
            ));
        }

        let findings = request
            .findings
            .iter()
            .map(|finding| DelegationFinding {
                severity: finding.severity.clone(),
                file: finding.file.clone(),
                line: finding.line,
                message: finding.message.clone(),
            })
            .collect::<Vec<_>>();
        let commands_run = request
            .commands_run
            .iter()
            .map(|command| DelegationCommandResult {
                command: command.command.clone(),
                status: command.status.as_str().to_owned(),
            })
            .collect::<Vec<_>>();
        let envelope = DelegationReviewMailboxResult {
            schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
            kind: DELEGATION_REVIEW_RESULT_KIND.to_owned(),
            delegation_id: delegation.id.clone(),
            child_session_id: child_session_id.to_owned(),
            submission_attempt: delegation.review_result_submission_attempt,
            status: request.status,
            summary: request.summary.trim().to_owned(),
            findings,
            commands_run,
            files_inspected: request.files_inspected,
            notes: request.notes,
            suggested_tracker_updates: request.suggested_tracker_updates,
        };
        let envelope_bytes = serde_json::to_vec(&envelope).map_err(|err| {
            ApiError::internal(format!(
                "failed to measure validated delegation review result: {err}"
            ))
        })?;
        if envelope_bytes.len() > MAX_MAILBOX_BODY_BYTES {
            return Err(ApiError::bad_request(format!(
                "delegation review result exceeds the {MAX_MAILBOX_BODY_BYTES}-byte aggregate envelope limit; reduce findings, commands, files, notes, or suggested tracker updates and retry"
            )));
        }
        let delegation_id = delegation.id.clone();
        let parent_session_id = delegation.parent_session_id.clone();
        let submission_attempt = delegation.review_result_submission_attempt;
        let sender_name = child.session.name.clone();
        let target_name = parent.session.name.clone();
        let in_flight_key = (delegation_id.clone(), submission_attempt);
        let entry = inner
            .in_flight_delegation_review_submissions
            .entry(in_flight_key.clone())
            .or_insert((0, false));
        entry.0 += 1;
        Ok(ValidatedDelegationReviewMailboxSubmission {
            delegation_id,
            parent_session_id,
            child_session_id: child_session_id.to_owned(),
            submission_attempt,
            sender_name,
            target_name,
            envelope,
            in_flight_guard: Some(InFlightDelegationReviewSubmissionGuard {
                inner: self.inner.clone(),
                key: in_flight_key,
                released: false,
            }),
        })
    }

    fn pin_and_hydrate_windows_for_review_submission<'a>(
        &'a self,
        submission: &ValidatedDelegationReviewMailboxSubmission,
    ) -> std::result::Result<Vec<ColdWindowPin<'a>>, ApiError> {
        let mut pins = Vec::new();
        let mut hydrate_targets = Vec::new();
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(delegation_index) =
                inner.indexed_delegation_for_child(&submission.child_session_id)
            else {
                return Ok(pins);
            };
            let delegation = &inner.delegations[delegation_index];
            if delegation.id != submission.delegation_id
                || delegation.parent_session_id != submission.parent_session_id
                || delegation.mode != DelegationMode::Reviewer
                || delegation.review_result_submission_attempt != submission.submission_attempt
                || (delegation_is_terminal(delegation.status)
                    && delegation.review_result_schema_version
                        == Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION))
                || !matches!(
                    delegation.status,
                    DelegationStatus::Running | DelegationStatus::Failed
                )
            {
                return Ok(pins);
            }
            let reopened_terminal = delegation.status == DelegationStatus::Failed;
            let deferred_refresh = inner
                .in_flight_delegation_review_submissions
                .get(&(
                    submission.delegation_id.clone(),
                    submission.submission_attempt,
                ))
                .is_some_and(|(_, deferred)| *deferred);
            let will_promote = reopened_terminal || deferred_refresh;
            let session_truncated =
                |inner: &StateInner, session_id: &str, skip_fully_cold: bool| {
                    inner
                        .find_visible_session_index(session_id)
                        .map(|index| &inner.sessions[index])
                        .is_some_and(|record| {
                            record.is_local_session()
                                && !(skip_fully_cold
                                    && record.transcript_fully_cold
                                    && record.session.messages.is_empty())
                                && record.session.messages.len()
                                    < SESSION_IN_MEMORY_MESSAGE_LIMIT
                                        .min(session_message_count(record) as usize)
                        })
                };
            let parent_truncated = session_truncated(&inner, &submission.parent_session_id, false);
            let child_truncated = reopened_terminal
                && submission.child_session_id != submission.parent_session_id
                && session_truncated(&inner, &submission.child_session_id, true);
            if will_promote && parent_truncated {
                hydrate_targets.push((
                    submission.parent_session_id.clone(),
                    self.pin_cold_session_window_locked(&mut inner, &submission.parent_session_id),
                ));
            } else if !parent_truncated {
                pins.push(self.pin_cold_session_window_protect_only_locked(
                    &mut inner,
                    &submission.parent_session_id,
                ));
            }
            if reopened_terminal && submission.child_session_id != submission.parent_session_id {
                if child_truncated {
                    hydrate_targets.push((
                        submission.child_session_id.clone(),
                        self.pin_cold_session_window_locked(
                            &mut inner,
                            &submission.child_session_id,
                        ),
                    ));
                } else {
                    pins.push(self.pin_cold_session_window_protect_only_locked(
                        &mut inner,
                        &submission.child_session_id,
                    ));
                }
            }
        }
        for (session_id, pin) in hydrate_targets {
            match self.finish_cold_session_window_hydration_classified(&session_id, pin) {
                Ok(pin) => pins.push(pin),
                Err(ColdWindowHydrationError::InstallConflict(err)) => return Err(err),
                Err(ColdWindowHydrationError::HistoryReadFailed(err)) => {
                    // History read failures (including missing-position gaps,
                    // corrupt rows, or snapshot contention) degrade
                    // presentation hydration best-effort so they never block
                    // delivery of an authoritative durable review result.
                    eprintln!(
                        "delegation review> proceeding without cold window hydration for `{session_id}`: {}",
                        err.message
                    );
                }
            }
        }
        Ok(pins)
    }

    pub(crate) fn record_delegation_review_submission(
        &self,
        submission: &ValidatedDelegationReviewMailboxSubmission,
    ) -> std::result::Result<(), ApiError> {
        self.record_delegation_review_submission_inner(submission)
            .map_err(ReviewSubmissionRecordError::into_api_error)
    }

    fn record_delegation_review_submission_inner(
        &self,
        submission: &ValidatedDelegationReviewMailboxSubmission,
    ) -> std::result::Result<(), ReviewSubmissionRecordError> {
        let mut result = delegation_result_from_review_envelope(&submission.envelope);
        // Pin (and hydrate if byte-evicted) the parent and child transcript
        // windows off-lock before promoting a recovered terminal result so
        // `update_parent_delegation_card_locked` updates the original parent
        // card in place and child observations stay intact. Keep the pins
        // alive past `inner`'s drop so release wakes persistence safely.
        let _window_pins = self
            .pin_and_hydrate_windows_for_review_submission(submission)
            .map_err(ReviewSubmissionRecordError::Retryable)?;
        let (revision, lifecycle_delta, detached_child, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let delegation_index = inner
                .indexed_delegation_for_child(&submission.child_session_id)
                .ok_or_else(|| {
                    ReviewSubmissionRecordError::ObsoleteConflict(ApiError::conflict(
                        "delegation disappeared during result submission",
                    ))
                })?;
            let delegation = &inner.delegations[delegation_index];
            if delegation.id != submission.delegation_id
                || delegation.parent_session_id != submission.parent_session_id
                || delegation.mode != DelegationMode::Reviewer
            {
                return Err(ReviewSubmissionRecordError::ObsoleteConflict(
                    ApiError::conflict("delegation link changed during result submission"),
                ));
            }
            if delegation.review_result_submission_attempt != submission.submission_attempt {
                return Err(ReviewSubmissionRecordError::ObsoleteConflict(
                    ApiError::conflict(
                        "delegation review submission attempt changed while the mailbox result was being stored; submit a fresh structured result for the current attempt",
                    ),
                ));
            }
            if delegation_is_terminal(delegation.status)
                && delegation.review_result_schema_version
                    == Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)
            {
                return Ok(());
            }
            if delegation.status == DelegationStatus::Canceled {
                // Cancellation wins lifecycle status, but a durable submission
                // for the same attempt means cancellation cannot certify zero
                // findings or an available transcript when no prose was emitted.
                let preserve_legacy_summary_only =
                    delegation_result_output_is_summary_only(delegation);
                let child = inner
                    .find_session_index(&submission.child_session_id)
                    .and_then(|child_index| inner.sessions.get(child_index));
                let transcript_unavailable = preserve_legacy_summary_only
                    || child.is_none_or(|child| {
                        latest_non_stop_current_turn_assistant_message_id(&child.session).is_none()
                            && child_current_turn_window_complete(child)
                    });
                let record = &mut inner.delegations[delegation_index];
                let mut mutated = false;
                if record.submitted_review_result.is_none() {
                    record.submitted_review_result = Some(Box::new(result));
                    mutated = true;
                }
                if record.attempt.failed_without_output {
                    record.attempt.failed_without_output = false;
                    mutated = true;
                }
                if let Some(canceled_result) = record.result.as_mut()
                    && canceled_result.findings_incomplete != Some(true)
                {
                    canceled_result.findings_incomplete = Some(true);
                    mutated = true;
                }
                if transcript_unavailable && !record.attempt.original_output_unavailable {
                    record.attempt.original_output_unavailable = true;
                    mutated = true;
                }
                if mutated {
                    inner.mark_delegation_mutated(delegation_index);
                    self.commit_locked(&mut inner).map_err(|err| {
                        ReviewSubmissionRecordError::Retryable(ApiError::internal(format!(
                            "failed to persist fail-closed canceled delegation review provenance: {err:#}"
                        )))
                    })?;
                }
                return Err(ReviewSubmissionRecordError::ObsoleteConflict(
                    ApiError::conflict(
                        "delegation was canceled before its structured result could be recorded",
                    ),
                ));
            }
            if !matches!(
                delegation.status,
                DelegationStatus::Running | DelegationStatus::Failed
            ) {
                return Err(ReviewSubmissionRecordError::ObsoleteConflict(
                    ApiError::conflict(
                        "delegation completed before its structured result could be recorded",
                    ),
                ));
            }
            if let Some(existing) = delegation.submitted_review_result.as_deref() {
                if existing == &result {
                    return Ok(());
                }
                // A running review may have persisted the earlier projection
                // before restart. Compare it with a projection of the proven
                // envelope; never infer inspected-file provenance from prose.
                let mut legacy = result.clone();
                legacy.files_inspected.clear();
                legacy.notes.splice(
                    submission.envelope.notes.len()..submission.envelope.notes.len(),
                    submission
                        .envelope
                        .files_inspected
                        .iter()
                        .map(|path| format!("Inspected {path}")),
                );
                if existing == &legacy {
                    return Ok(());
                }
                return Err(ReviewSubmissionRecordError::ObsoleteConflict(
                    ApiError::conflict(
                        "delegation already submitted a different structured review result",
                    ),
                ));
            }

            // A terminal observer may have acquired the state mutex after the
            // mailbox append committed but before this record step. Re-open
            // only a failed required review from the same attempt, then derive
            // its terminal state again while the envelope is present.
            let reopened_terminal = delegation.status == DelegationStatus::Failed;
            let preserve_legacy_summary_only =
                reopened_terminal && delegation_result_output_is_summary_only(delegation);
            let mut previous_observed_omitted = 0usize;
            if reopened_terminal {
                let record = &mut inner.delegations[delegation_index];
                record.status = DelegationStatus::Running;
                record.completed_at = None;
                if let Some(previous) = record.result.take() {
                    // Preserve same-attempt workspace observations already
                    // snapshotted in the provisional Failed result even if the
                    // child transcript was later byte-evicted or booted cold.
                    // Reconcile the omitted count after terminalization via
                    // `max` so re-scanning a resident or hydrated child does
                    // not double-count paths already truncated once.
                    result
                        .observed_workspace_changes
                        .extend(previous.observed_workspace_changes);
                    previous_observed_omitted = previous.observed_workspace_changes_omitted;
                }
                if preserve_legacy_summary_only {
                    record.attempt.original_output_unavailable = true;
                }
                inner.sync_running_read_only_delegation_index(delegation_index);
            }
            let record = &mut inner.delegations[delegation_index];
            record.review_result_recovery_probe_attempt = None;
            record.review_result_recovery_error = None;
            record.submitted_review_result = Some(Box::new(result));
            inner.mark_delegation_mutated(delegation_index);

            let deferred_refresh = inner
                .in_flight_delegation_review_submissions
                .get_mut(&(
                    submission.delegation_id.clone(),
                    submission.submission_attempt,
                ))
                .map(|entry| std::mem::replace(&mut entry.1, false))
                .unwrap_or(false);
            let (lifecycle_delta, detached_child, wait_refresh) = if reopened_terminal
                || deferred_refresh
            {
                let mut lifecycle_delta =
                    refresh_delegation_from_child_locked(&mut inner, delegation_index);
                if previous_observed_omitted > 0 {
                    if let Some(promoted) = inner.delegations[delegation_index].result.as_mut()
                        && promoted.observed_workspace_changes_omitted < previous_observed_omitted
                    {
                        promoted.observed_workspace_changes_omitted = previous_observed_omitted;
                        inner.mark_delegation_mutated(delegation_index);
                    }
                    if let Some(
                        DelegationLifecycleDelta::Completed { result, .. }
                        | DelegationLifecycleDelta::Failed { result, .. },
                    ) = lifecycle_delta.as_mut()
                        && result.observed_workspace_changes_omitted < previous_observed_omitted
                    {
                        result.observed_workspace_changes_omitted = previous_observed_omitted;
                    }
                }
                let detached_child =
                    detach_terminal_delegation_child_runtime_locked(&mut inner, delegation_index);
                let wait_refresh = refresh_delegation_waits_locked(&mut inner);
                (lifecycle_delta, detached_child, wait_refresh)
            } else {
                (
                    None,
                    DetachedDelegationChildRuntime::default(),
                    DelegationWaitRefresh::default(),
                )
            };
            let revision = self.commit_locked(&mut inner).map_err(|err| {
                ReviewSubmissionRecordError::Retryable(ApiError::internal(format!(
                    "failed to persist structured delegation review result: {err:#}"
                )))
            })?;
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                lifecycle_delta.as_ref(),
                &detached_child,
                &wait_refresh,
            );
            (revision, lifecycle_delta, detached_child, wait_refresh)
        };
        self.publish_delegation_refresh_side_effects(
            revision,
            lifecycle_delta,
            detached_child,
            wait_refresh,
        );
        Ok(())
    }
}

pub(crate) fn delegation_review_result_idempotency_key(
    delegation_id: &str,
    submission_attempt: u32,
) -> String {
    format!("delegation-review-result-v1-{delegation_id}-{submission_attempt}")
}

// Shared provenance validation for active recovery and immutable attempt reads.
// Only the active recovery caller may install a result into the lifecycle.
pub(crate) fn validated_review_submission_envelope(
    stored: &MailboxIdempotencyRecord,
    parent: &str,
    child: &str,
    delegation: &str,
    attempt: u32,
) -> Result<DelegationReviewMailboxResult, String> {
    if stored.target_session_id != parent
        || stored.topic.as_deref() != Some(DELEGATION_REVIEW_RESULT_TOPIC)
        || stored.state_stamp.as_deref() != Some(format!("{delegation}:{attempt}").as_str())
    {
        return Err("envelope metadata does not match its delegation attempt".to_owned());
    }
    let envelope: DelegationReviewMailboxResult = serde_json::from_str(&stored.body)
        .map_err(|err| format!("envelope JSON is invalid: {err}"))?;
    if envelope.schema_version != DELEGATION_REVIEW_RESULT_SCHEMA_VERSION
        || envelope.kind != DELEGATION_REVIEW_RESULT_KIND
        || envelope.delegation_id != delegation
        || envelope.child_session_id != child
        || envelope.submission_attempt != attempt
        || !matches!(
            envelope.status,
            DelegationStatus::Completed | DelegationStatus::Failed
        )
    {
        return Err("envelope identity is invalid".to_owned());
    }
    Ok(envelope)
}

pub(crate) fn delegation_result_from_review_envelope(
    envelope: &DelegationReviewMailboxResult,
) -> DelegationResult {
    let mut notes = envelope.notes.clone();
    notes.extend(
        envelope
            .suggested_tracker_updates
            .iter()
            .map(|update| format!("Suggested tracker update: {update}")),
    );
    DelegationResult {
        base_revision: None,
        worktree_path: None,
        worker_output_unavailable: None,
        original_output_unavailable: None,
        reviewer_mcp_observations: Vec::new(),
        delegation_id: envelope.delegation_id.clone(),
        child_session_id: envelope.child_session_id.clone(),
        status: envelope.status,
        summary: envelope.summary.clone(),
        findings: envelope.findings.clone(),
        findings_incomplete: None,
        changed_files: Vec::new(),
        observed_workspace_changes: Vec::new(),
        observed_workspace_changes_omitted: 0,
        files_inspected: envelope.files_inspected.clone(),
        commands_run: envelope.commands_run.clone(),
        notes,
    }
}

fn validate_delegation_review_result_request(
    request: &SubmitDelegationReviewResultRequest,
) -> std::result::Result<(), ApiError> {
    if request.schema_version != DELEGATION_REVIEW_RESULT_SCHEMA_VERSION {
        return Err(ApiError::bad_request(format!(
            "unsupported delegation review result schemaVersion {}; expected {}",
            request.schema_version, DELEGATION_REVIEW_RESULT_SCHEMA_VERSION
        )));
    }
    if !matches!(
        request.status,
        DelegationStatus::Completed | DelegationStatus::Failed
    ) {
        return Err(ApiError::bad_request(
            "delegation review result status must be `completed` or `failed`",
        ));
    }
    validate_delegation_review_text("summary", &request.summary, true)?;
    if request.findings.len() > MAX_DELEGATION_RESULT_FINDINGS {
        return Err(ApiError::bad_request(format!(
            "delegation review result exceeds {MAX_DELEGATION_RESULT_FINDINGS} findings"
        )));
    }
    for finding in &request.findings {
        if !matches!(
            finding.severity.as_str(),
            "Critical" | "High" | "Medium" | "Low" | "Note"
        ) {
            return Err(ApiError::bad_request(format!(
                "unsupported review finding severity `{}`",
                finding.severity
            )));
        }
        validate_delegation_review_text("finding message", &finding.message, true)?;
        if let Some(file) = finding.file.as_deref() {
            validate_delegation_review_text("finding file", file, true)?;
        }
        if finding.line == Some(0) {
            return Err(ApiError::bad_request(
                "delegation review result finding line must be at least 1",
            ));
        }
    }
    for (label, values) in [
        ("commandsRun", request.commands_run.len()),
        ("filesInspected", request.files_inspected.len()),
        ("notes", request.notes.len()),
        (
            "suggestedTrackerUpdates",
            request.suggested_tracker_updates.len(),
        ),
    ] {
        if values > MAX_DELEGATION_REVIEW_RESULT_LIST_ITEMS {
            return Err(ApiError::bad_request(format!(
                "delegation review result `{label}` exceeds {MAX_DELEGATION_REVIEW_RESULT_LIST_ITEMS} items"
            )));
        }
    }
    for command in &request.commands_run {
        validate_delegation_review_text("command", &command.command, true)?;
    }
    for (label, values) in [
        ("file inspected", &request.files_inspected),
        ("note", &request.notes),
        (
            "suggested tracker update",
            &request.suggested_tracker_updates,
        ),
    ] {
        for value in values {
            validate_delegation_review_text(label, value, true)?;
        }
    }
    Ok(())
}

fn validate_delegation_review_text(
    label: &str,
    value: &str,
    required: bool,
) -> std::result::Result<(), ApiError> {
    let trimmed = value.trim();
    if required && trimmed.is_empty() {
        return Err(ApiError::bad_request(format!(
            "delegation review result {label} cannot be empty"
        )));
    }
    if value.chars().count() > MAX_DELEGATION_REVIEW_RESULT_TEXT_CHARS {
        return Err(ApiError::bad_request(format!(
            "delegation review result {label} exceeds {MAX_DELEGATION_REVIEW_RESULT_TEXT_CHARS} characters"
        )));
    }
    Ok(())
}

pub(crate) fn post_submission_transport_error(outcome: &DelegationChildOutcome) -> Option<String> {
    match outcome {
        DelegationChildOutcome::Running | DelegationChildOutcome::Completed { .. } => None,
        DelegationChildOutcome::Failed { summary, .. } => {
            let detail = summary.trim();
            Some(if detail.is_empty() {
                "Child runtime failed after structured result submission.".to_owned()
            } else {
                format!("Child runtime failed after structured result submission: {detail}")
            })
        }
        DelegationChildOutcome::IdleWithoutResult { .. } => Some(
            "Child became idle without a final assistant packet after structured result submission."
                .to_owned(),
        ),
        DelegationChildOutcome::Missing => Some(
            "Delegation child session disappeared after structured result submission.".to_owned(),
        ),
    }
}

pub(crate) fn terminalize_submitted_review_result_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    delegation: &DelegationRecord,
    mut result: DelegationResult,
    post_submission_transport_error: Option<String>,
) -> Option<DelegationLifecycleDelta> {
    record_delegation_workspace_observations(inner, delegation, &mut result);
    let terminal_at = stamp_now();
    let public_summary = compact_delegation_public_summary(&result.summary);
    let (card_status, lifecycle_status) = match result.status {
        DelegationStatus::Completed => {
            (ParallelAgentStatus::Completed, DelegationStatus::Completed)
        }
        DelegationStatus::Failed => (ParallelAgentStatus::Error, DelegationStatus::Failed),
        _ => return None,
    };
    {
        let record = inner.delegations.get_mut(delegation_index)?;
        record.status = lifecycle_status;
        record.completed_at = Some(terminal_at.clone());
        clear_delegation_attempt_presentation(record);
        record.queued_followup_prompt_id = None;
        record.result = Some(Box::new(result.clone()));
        record.submitted_review_result = None;
        record.post_submission_transport_error = post_submission_transport_error;
        record.review_result_recovery_probe_attempt = None;
        record.review_result_recovery_error = None;
        record.review_result_schema_version = Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION);
    }
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    settle_terminal_delegation_child_locked(
        inner,
        &delegation.child_session_id,
        SessionStatus::Idle,
        &public_summary,
    );
    let parent_card_delta =
        update_parent_delegation_card_locked(inner, delegation, card_status, public_summary);
    Some(match lifecycle_status {
        DelegationStatus::Completed => DelegationLifecycleDelta::Completed {
            delegation_id: delegation.id.clone(),
            result,
            completed_at: terminal_at,
            parent_card_delta,
        },
        DelegationStatus::Failed => DelegationLifecycleDelta::Failed {
            delegation_id: delegation.id.clone(),
            result,
            failed_at: terminal_at,
            parent_card_delta,
        },
        _ => return None,
    })
}
