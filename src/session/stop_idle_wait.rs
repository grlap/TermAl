// Stop on an Idle waiting session or an unsent wait left in Error.
//
// Owns: the public Stop path for an Idle session that holds a pending
// delegation wait or test-run wait. Such a session ended its turn and will be
// resumed by the awaited work; Stop is the operator's brake on that resume. It
// consumes the session's waits, sets the explicit-resume latch, drops queued
// workflow continuations only for a still-pending wait without a queued
// resume, and records one stopped message, all in one durable
// commit that is rolled back whole if persistence fails.
//
// Does not own: Stop of a running session and its runtime interrupt
// (`lifecycle.rs`), wait settling
// (`delegations/waits.rs`, `test_run/waits.rs`), or the explicit Resume
// (`lifecycle.rs`). An Idle session with no pending wait or unsent resume is left to
// the caller, which still refuses it as not running.
//
// New module; not split from an existing file.

use crate::delegations::consume_delegation_waits_for_stopped_parent_locked;
use crate::messages::{
    SESSION_STOPPED_BY_USER_MESSAGE, message_created_delta_parts_for_indices,
    push_message_on_record,
};
use crate::prompt_queue::{
    QUEUE_REMOVAL_UNSENT_REASON, handing_off_head, settle_removed_handing_off_head,
};
use crate::session::interaction::QueuedPromptSource;
use crate::state::{AppState, SessionRecord};
use crate::test_run::{
    TestRunWaitConsumedReason, consume_test_run_waits_for_stopped_session_locked,
};
use crate::turns::{make_preview, stamp_now};
use crate::wire::{ApiError, Author, Message, SessionStatus, StateResponse};

impl AppState {
    /// Withdraw automatic work without interrupting a runtime. Error is
    /// eligible only for a queued native resume, with cleanup taking priority.
    pub(crate) fn stop_idle_waiting_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<Option<StateResponse>, ApiError> {
        self.stop_pending_waits(session_id)
    }

    fn stop_pending_waits(
        &self,
        session_id: &str,
    ) -> std::result::Result<Option<StateResponse>, ApiError> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_visible_session_index(session_id) else {
            return Ok(None);
        };
        let record = &inner.sessions[index];
        if record.runtime_stop_in_progress {
            return Ok(None);
        }
        let queued_wait = match record.session.status {
            SessionStatus::Idle => {
                crate::prompt_queue::wait_delivery::withdrawal_candidates(record)
                    .next()
                    .is_some()
            }
            SessionStatus::Error
                if record.runtime_stop_owner.is_none()
                    && record.active_turn_start_message_count.is_none()
                    && !record.dedicated_cleanup_holds_admission()
                    && !record
                        .live_prompt_attempts
                        .contains_key(&record.active_turn_generation)
                    && record.queued_prompts.iter().any(|q| {
                        crate::prompt_queue::wait_delivery::unsent(record, &q.pending_prompt.id)
                    }) =>
            {
                true
            }
            _ => return Ok(None),
        };
        let has_pending_wait = inner
            .delegation_waits
            .iter()
            .any(|wait| wait.parent_session_id == session_id)
            || inner
                .test_run_waits
                .iter()
                .any(|wait| wait.session_id == session_id);
        if !has_pending_wait && !queued_wait {
            return Ok(None);
        }

        // Consuming a wait is valid only as part of the durable Stop commit:
        // keep everything this Stop changes for the rollback below.
        let wait_rows_before_stop = inner.wait_rows.clone();
        let original_record = inner.sessions[index].clone();
        let delegation_waits_before_stop = inner.delegation_waits.clone();
        let test_run_waits_before_stop = inner.test_run_waits.clone();
        let withdrawal = crate::prompt_queue::wait_delivery::Withdrawal::stop(&mut inner, index);
        let stopped_delegation_waits =
            consume_delegation_waits_for_stopped_parent_locked(&mut inner, session_id);
        let stopped_test_run_waits =
            consume_test_run_waits_for_stopped_session_locked(&mut inner, session_id);
        let message_id = Some(inner.next_message_id());
        let created_messages = {
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            record.pause_queue_for_operator_stop();
            // A wait that settled just before Stop may already have queued
            // its continuation; user and mailbox prompts stay, paused.
            if !queued_wait {
                drop_queued_workflow_continuations_keeping_held_head(record);
            }
            match message_id {
                Some(message_id) => {
                    record.session.preview = make_preview(SESSION_STOPPED_BY_USER_MESSAGE);
                    let message_index = push_message_on_record(
                        record,
                        Message::Text {
                            attachments: Vec::new(),
                            id: message_id,
                            timestamp: stamp_now(),
                            author: Author::Assistant,
                            text: SESSION_STOPPED_BY_USER_MESSAGE.to_owned(),
                            expanded_text: None,
                            source: None,
                        },
                    );
                    message_created_delta_parts_for_indices(record, vec![message_index])
                }
                None => Vec::new(),
            }
        };

        let (snapshot, stop_withdrawal) =
            match self.commit_session_locked_with_dispatch(&mut inner, session_id) {
                Ok((revision, dispatch)) => {
                    self.publish_test_run_waits_consumed(
                        &inner,
                        revision,
                        &stopped_test_run_waits,
                        TestRunWaitConsumedReason::SessionStopped,
                    );
                    self.publish_message_created_delta_parts(&inner, revision, created_messages);
                    self.publish_delegation_wait_consumed_deltas(
                        &inner,
                        revision,
                        &stopped_delegation_waits.consumed_waits,
                    );
                    let stop_withdrawal = withdrawal
                        .map(|w| w.finish_committed_stop_locked(&mut inner, index, dispatch));
                    (
                        self.immutable_state_snapshot_locked(&inner),
                        stop_withdrawal,
                    )
                }
                Err(error) => {
                    inner.wait_rows = wait_rows_before_stop;
                    inner.sessions[index] = original_record;
                    inner.delegation_waits = delegation_waits_before_stop.into();
                    inner.test_run_waits = test_run_waits_before_stop.into();
                    return Err(ApiError::internal(format!(
                        "failed to persist the stopped waits: {error:#}"
                    )));
                }
            };
        drop(inner);
        let stop_withdrawal_guard = stop_withdrawal.map(|w| w.into_guard(self));
        self.confirm_stop_withdrawal(session_id, stop_withdrawal_guard, None)?;
        Ok(Some(snapshot.materialize()))
    }
}

/// Drops unsent workflow continuations while preserving historical records
/// and possible provider deliveries. Stop is not evidence they were unsent.
fn drop_queued_workflow_continuations_keeping_held_head(record: &mut SessionRecord) {
    let head = handing_off_head(record);
    let mut removed = Vec::new();
    record.queued_prompts.retain(|queued| {
        if queued.source != QueuedPromptSource::Orchestrator || queued.has_stored_history() {
            return true;
        }
        removed.push(queued.pending_prompt.id.clone());
        false
    });
    if !removed.is_empty() {
        settle_removed_handing_off_head(record, head, QUEUE_REMOVAL_UNSENT_REASON);
        record.sync_removed_queue(removed);
    }
}
