// The opt-in durability prerequisite of a queued prompt: a producer that must
// never let its prompt reach a runtime before the prompt is durable enqueues
// it held, asks the persist writer to prove the exact entry durable, and only
// that content-specific acknowledgement releases it for dispatch.
//
// Owns the hold (prompt id, a fresh nonce and the entry's exact serialized
// content), the predicate every promotion path consults, the request for the
// acknowledgement, its settlement off the writer thread, and how a Resume of a
// paused queue that a held head stops is refused. Does not own the
// queue itself (session/interaction.rs), promotion (turn_dispatch.rs), the
// fence's read-back (persist/fence.rs) or any producer's own record. Prompts
// enqueued without a hold behave exactly as before.

use crate::acceptance::retire_unsaved_named_root_continuation_on_record;
use crate::api::TurnDispatchDeliveryOutcome;
#[cfg(test)]
use crate::engram::host_adapter::EngramBudgetClock;
use crate::persist::{PersistFence, PersistFenceResult, PersistFenceTarget};
use crate::persist::{PersistedSessionRecord, session_flag_is_false};
use crate::prompt_queue::prompt_delivery::receipted_prompt_intent;
use crate::prompt_queue::queued_turn_owner::QueuedTurnOwner;
use crate::prompt_queue::selection::{ordinary_queue_entry_is_runnable, ordinary_queue_position};
use crate::runtime::PromptImageAttachment;
use crate::session::{QueuedPromptRecord, QueuedPromptSource, sync_queue_metadata};
use crate::state::{AppState, PersistRequest, SessionRecord, StateInner};
use crate::turn::StartedQueuedTurn;
use crate::wire::{ApiError, PendingPrompt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// How long the writer has to prove a held entry durable. A fence that runs
/// out leaves the entry held with that reason; nothing retries it by itself.
/// The producers of held prompts come in a later change; until then only
/// tests reach the request path.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const QUEUED_PROMPT_DURABILITY_BUDGET: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    // Installed by one test request and transferred to its settlement thread.
    // Observing the content ACK alone does not join its later release attempt.
    pub(crate) static TEST_QUEUED_PROMPT_SETTLEMENT: std::cell::RefCell<Option<Arc<dyn Fn(&str) + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };
    // Runs on the settlement thread before `settle_queued_prompt_durability`
    // acquires `StateInner`, so tests can synchronize with an in-flight
    // settlement without altering the existing acknowledged/released phases.
    pub(crate) static TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY: std::cell::RefCell<Option<Arc<dyn Fn() + Send + Sync>>> =
        const { std::cell::RefCell::new(None) };
    // Optional scripted clock consumed by the next `request_queued_prompt_durability`
    // on this thread so deterministic tests never race a real 30-second deadline.
    pub(crate) static TEST_QUEUED_PROMPT_FENCE_CLOCK: std::cell::RefCell<Option<EngramBudgetClock>> =
        const { std::cell::RefCell::new(None) };
    // Optional scripted clock cloned (not consumed) into every
    // `request_queued_prompt_durability` on this thread while installed.
    pub(crate) static TEST_QUEUED_PROMPT_FENCE_CLOCK_SHARED: std::cell::RefCell<Option<EngramBudgetClock>> =
        const { std::cell::RefCell::new(None) };
    // Optional result transformer cloned into spawned durability settlement
    // threads (never run on the persist writer thread) so tests can inject
    // controlled per-prompt proof failures and synchronize with real live-writer
    // fences without swapping `persist_tx` or calling `settle` manually.
    pub(crate) static TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK: std::cell::RefCell<
        Option<Arc<dyn Fn(&str, &str, &str, PersistFenceResult) -> PersistFenceResult + Send + Sync>>,
    > = const { std::cell::RefCell::new(None) };
    // Optional post-settlement notification hook cloned into spawned durability
    // settlement threads and invoked after `settle_queued_prompt_durability`
    // returns so tests can wait deterministically with `phase_sync::receive`
    // without polling.
    pub(crate) static TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE: std::cell::RefCell<
        Option<Arc<dyn Fn(&str, &str, &str) + Send + Sync>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_queued_prompt_settlement_boundary(phase: &str) {
    let hook = TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| slot.borrow().clone());
    if let Some(hook) = hook {
        hook(phase);
    }
}

/// A queued prompt no entry point may promote until a persistence
/// acknowledgement of exactly this content.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueuedPromptDurabilityHold {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wait_key: Option<super::wait_delivery::WaitKey>,
    /// Fresh for every hold, so an acknowledgement of an earlier hold or of a
    /// replaced entry with the same prompt id never matches this one.
    pub(crate) nonce: String,
    /// The queued entry exactly as it was held.
    pub(crate) content: Value,
    /// Why the last acknowledgement did not arrive, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failure: Option<String>,
    /// The exact entry was proven durable, here or by reading it back after
    /// a restart. The entry may now be promoted; the hold stays, as a marker
    /// that keeps the entry standalone, until the entry leaves the queue.
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) acknowledged: bool,
}

pub(crate) fn queued_prompt_durability_content(queued: &QueuedPromptRecord) -> Value {
    serde_json::to_value(queued).unwrap_or(Value::Null)
}

/// Enqueues an orchestrator prompt held until its exact content is durable,
/// and returns the hold's nonce. The caller commits, then asks for the
/// acknowledgement with `request_queued_prompt_durability`.
///
/// The prompt always gets its own queue entry under its own id: it is never
/// merged into an earlier peer message batch, and while it is queued no later
/// peer prompt is appended to it (`queued_prompt_kept_standalone`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn queue_durable_orchestrator_prompt_on_record(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    attachments: Vec<PromptImageAttachment>,
) -> String {
    let nonce = append_held_prompt(record, pending_prompt, attachments);
    // A fresh held tail neither displaces history nor retires a receipt.
    if record.is_local_session() {
        sync_queue_metadata(record);
    }
    nonce
}

pub(super) fn append_held_prompt(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    attachments: Vec<PromptImageAttachment>,
) -> String {
    let queued = QueuedPromptRecord {
        engram_ordinary_handoff: false,
        engram_waiting: false,
        promoted_message_index: None,
        promotion_disposition_known: true,
        engram_bind: None,
        engram_evaluate: None,
        engram_interrupted: false,
        source: QueuedPromptSource::Orchestrator,
        attachments,
        pending_prompt,
    };
    let prompt_id = queued.pending_prompt.id.clone();
    let nonce = Uuid::new_v4().to_string();
    record.queued_prompt_durability_holds.insert(
        prompt_id,
        QueuedPromptDurabilityHold {
            wait_key: None,
            nonce: nonce.clone(),
            content: queued_prompt_durability_content(&queued),
            failure: None,
            acknowledged: false,
        },
    );
    record.queued_prompts.push_back(queued);
    nonce
}

/// Whether `queued` waits for its durability acknowledgement. Every
/// promotion path consults this; a held head also blocks the entries behind
/// it. Boot materializes missing mailbox and restart predecessors ahead
/// of reconstructed wait markers before their first proof is requested.
pub(crate) fn queued_prompt_held_for_durability(
    record: &SessionRecord,
    queued: &QueuedPromptRecord,
) -> bool {
    record
        .queued_prompt_durability_holds
        .get(&queued.pending_prompt.id)
        .is_some_and(|hold| !hold.acknowledged)
}

/// Whether `queued` was enqueued with a durability prerequisite, held or
/// already acknowledged: its content stays exactly what was proven, so no
/// peer prompt is ever batched into it while it is queued.
pub(crate) fn queued_prompt_kept_standalone(
    record: &SessionRecord,
    queued: &QueuedPromptRecord,
) -> bool {
    queued.source == QueuedPromptSource::TypedMailbox
        || queued_prompt_has_durability_hold(record, queued)
}

pub(crate) fn queued_prompt_has_durability_hold(
    record: &SessionRecord,
    queued: &QueuedPromptRecord,
) -> bool {
    record
        .queued_prompt_durability_holds
        .contains_key(&queued.pending_prompt.id)
}

/// Drops the holds whose entries left the queue (promoted, Stop, Cancel,
/// removal), whatever state their fences are in; a late outcome then finds no
/// hold and settles nothing. Called wherever the queue is synchronized.
pub(crate) fn prune_queued_prompt_durability_holds(record: &mut SessionRecord) {
    if record.queued_prompt_durability_holds.is_empty() {
        return;
    }
    let queued = &record.queued_prompts;
    record
        .queued_prompt_durability_holds
        .retain(|prompt_id, _| {
            queued
                .iter()
                .any(|entry| entry.pending_prompt.id == *prompt_id)
        });
}

/// What a durability fence of `prompt_id` compares, read from a persisted
/// session row: the row's hold nonce and its queued entry. None when the row
/// has no such hold or no such entry, which no acknowledgement can match.
pub(crate) fn queued_prompt_durability_persisted_content(
    record: &PersistedSessionRecord,
    prompt_id: &str,
) -> Option<Value> {
    let hold = record.queued_prompt_durability_holds.get(prompt_id)?;
    let queued = record
        .queued_prompts
        .iter()
        .find(|queued| queued.pending_prompt.id == prompt_id)?;
    Some(queued_prompt_durability_fence_content(
        &hold.nonce,
        &queued_prompt_durability_content(queued),
    ))
}

/// The persisted content a durability fence compares: the hold's nonce and
/// the exact entry, as one value.
pub(crate) fn queued_prompt_durability_fence_content(nonce: &str, content: &Value) -> Value {
    json!({ "nonce": nonce, "entry": content })
}

/// Whether the session's queue head waits for its durability
/// acknowledgement. A direct send behind such a head stays queued.
pub(crate) fn queued_head_held_for_durability(record: &SessionRecord) -> bool {
    record
        .queued_prompts
        .front()
        .is_some_and(|head| queued_prompt_held_for_durability(record, head))
}

/// Why a Resume of the paused queue cannot start its head now: the head still
/// waits for its durability acknowledgement. The Resume is refused with this
/// reason and the pause stays; nothing keeps the Resume, and an
/// acknowledgement never dispatches past a pause, so the user resumes again
/// once the head is saved. None when the head is not held.
pub(crate) fn queued_head_durability_resume_refusal(record: &SessionRecord) -> Option<String> {
    let head = record.queued_prompts.front()?;
    queued_prompt_durability_resume_refusal(record, head)
}

pub(crate) fn queued_prompt_durability_resume_refusal(
    record: &SessionRecord,
    head: &QueuedPromptRecord,
) -> Option<String> {
    let hold = record
        .queued_prompt_durability_holds
        .get(&head.pending_prompt.id)
        .filter(|hold| !hold.acknowledged)?;
    Some(match &hold.failure {
        None => "the next queued prompt is still being saved; Resume again in a moment".to_owned(),
        Some(reason) => format!(
            "the next queued prompt could not be confirmed saved (the save check reported: \
             {reason}); it stays queued and the queue stays paused: cancel that prompt, then \
             Resume to continue the rest of the queue"
        ),
    })
}

/// The refusal of a Resume whose retried drain also started nothing, the
/// head being no longer held: the queue changed while it was resuming.
pub(crate) const RESUME_QUEUE_CHANGED_REFUSAL: &str =
    "nothing was started because the queue changed during Resume; Resume again";

/// What a Resume of a paused queue does next when its drain started nothing.
enum UnstartedResumeStep {
    /// The head is held now: refuse with its durability reason.
    Refuse(String),
    /// The head changed during the Resume to an entry already saved (its
    /// acknowledgement landed meanwhile): drain once more.
    RetryOnce,
    /// Nothing durability-related stopped it: the drain's outcome stands.
    Keep,
}

/// What one durability fence's outcome does to its hold.
#[cfg_attr(not(test), allow(dead_code))]
enum QueuedPromptDurabilitySettlement {
    /// The outcome is for no current hold: nothing changes.
    Stale,
    /// The entry is gone (Stop, Cancel, removal): its hold guards nothing.
    Orphaned,
    /// The entry is still queued but no longer holds the content the fence
    /// proved: it is held again for its current content under a fresh nonce.
    Changed,
    /// The exact held entry was acknowledged.
    Acknowledged,
    /// The acknowledgement failed; the entry stays held with this reason.
    Failed(String),
    /// The acknowledgement failed for a host-owned named-root continuation,
    /// which left the queue with a transcript notice of this reason.
    Retired(String),
}

/// How an acknowledged native wait row's durability settlement releases dispatch.
enum WaitDurabilityRelease {
    Receipted(
        QueuedTurnOwner,
        Option<crate::session_waits::SessionWaitKind>,
        u64,
    ),
    BehindPredecessor(
        crate::delegations::WaitResumeDispatchTarget,
        Option<crate::session_waits::SessionWaitKind>,
        u64,
    ),
    None,
}

/// Off-lock RAII guard releasing ONLY its own `(prompt_id, token)` entry from
/// `StateInner::in_flight_wait_behind_predecessor_wakes`. Must always be
/// constructed strictly AFTER releasing the `StateInner` mutex so `Drop` never
/// re-locks while the mutex is held on the same thread.
pub(crate) struct InFlightWaitBehindPredecessorGuard {
    state: AppState,
    prompt_id: String,
    token: u64,
}

impl Drop for InFlightWaitBehindPredecessorGuard {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.state.inner.lock() {
            inner.release_in_flight_wait_behind_predecessor_wake(&self.prompt_id, self.token);
        }
    }
}

impl AppState {
    pub(crate) fn in_flight_wait_behind_predecessor_guard(
        &self,
        prompt_id: &str,
        token: u64,
    ) -> InFlightWaitBehindPredecessorGuard {
        InFlightWaitBehindPredecessorGuard {
            state: self.clone(),
            prompt_id: prompt_id.to_owned(),
            token,
        }
    }

    pub(crate) fn pending_wait_withdrawal_barrier_guard(
        &self,
        session_id: &str,
        prompt_id: &str,
        token: u64,
        boot_retry: Option<(
            std::sync::Arc<crate::prompt_queue::wait_delivery::Withdrawal>,
            bool,
            Option<crate::persist::PersistSessionWriteStamp>,
        )>,
    ) -> PendingWaitWithdrawalBarrierGuard {
        PendingWaitWithdrawalBarrierGuard {
            state: self.clone(),
            session_id: session_id.to_owned(),
            prompt_id: prompt_id.to_owned(),
            token,
            boot_retry,
            confirmed: false,
        }
    }
}

/// Off-lock RAII guard for a single `cancel_queued_prompt` confirmation attempt.
/// Must always be constructed strictly AFTER releasing `StateInner`.
/// - On confirmation success, `confirm_and_take_ready_target` removes ONLY this
///   attempt's barrier token and claims the first eligible unblocked sibling
///   under a single `StateInner` lock.
/// - On commit/confirmation error or unwind (`Drop` while unconfirmed), retires
///   automatic behind-predecessor wake targets referencing this unconfirmed
///   predecessor BEFORE removing this attempt's token so neither an in-flight
///   nor a late ACK can derive automatic dispatch authority from the
///   predecessor's mere absence, while leaving the sibling queued for existing
///   recovery.
pub(crate) struct PendingWaitWithdrawalBarrierGuard {
    state: AppState,
    session_id: String,
    prompt_id: String,
    token: u64,
    boot_retry: Option<(
        std::sync::Arc<crate::prompt_queue::wait_delivery::Withdrawal>,
        bool,
        Option<crate::persist::PersistSessionWriteStamp>,
    )>,
    confirmed: bool,
}

impl PendingWaitWithdrawalBarrierGuard {
    pub(crate) fn confirm_and_take_ready_target(
        mut self,
    ) -> Option<(
        crate::delegations::WaitResumeDispatchTarget,
        Option<crate::session_waits::SessionWaitKind>,
        u64,
    )> {
        self.confirmed = true;
        let mut inner = self.state.inner.lock().expect("state mutex poisoned");
        inner.release_pending_wait_withdrawal_barrier(
            &self.session_id,
            &self.prompt_id,
            self.token,
        );
        if !inner.boot_queue_predecessors_ready_for_session(&self.session_id) {
            promote_ready_wait_behind_predecessor_to_boot_owned_locked(
                &mut inner,
                &self.session_id,
                &self.prompt_id,
            );
            return None;
        }
        take_ready_wait_behind_predecessor_target_after_removal_locked(
            &mut inner,
            &self.session_id,
            &self.prompt_id,
        )
    }
}

impl Drop for PendingWaitWithdrawalBarrierGuard {
    fn drop(&mut self) {
        if self.confirmed {
            return;
        }
        if let Ok(mut inner) = self.state.inner.lock() {
            if let Some((withdrawal, needs_commit, require_human_row)) = self.boot_retry.as_ref() {
                let still_removed = inner.indexed_session(&self.session_id).is_some_and(|idx| {
                    !inner.sessions[idx]
                        .queued_prompts
                        .iter()
                        .any(|q| q.pending_prompt.id == self.prompt_id)
                });
                if still_removed {
                    let _ = inner.wait_rows.register_boot_withdrawal_proof_retry(
                        &self.session_id,
                        std::slice::from_ref(&self.prompt_id),
                        std::sync::Arc::clone(withdrawal),
                        *needs_commit,
                        require_human_row.clone(),
                        false,
                    );
                }
            }
            inner.note_failed_wait_withdrawal_predecessor(&self.session_id, &self.prompt_id);
            inner.release_pending_wait_withdrawal_barrier(
                &self.session_id,
                &self.prompt_id,
                self.token,
            );
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl AppState {
    /// Asks the persist writer to prove the held entry durable. Its exact
    /// acknowledgement releases the entry and dispatches the session's queue;
    /// a failed one leaves it held with the reason. Returns false when there
    /// is no such hold or the writer cannot be reached (the hold then stays,
    /// fail-closed). Never waits; call with the state lock released.
    pub(crate) fn request_queued_prompt_durability(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> bool {
        let (target, nonce, tagged) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return false;
            };
            let Some(hold) = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(prompt_id)
            else {
                return false;
            };
            (
                PersistFenceTarget::QueuedPromptDurability {
                    session_id: session_id.to_owned(),
                    prompt_id: prompt_id.to_owned(),
                    content: queued_prompt_durability_fence_content(&hold.nonce, &hold.content),
                },
                hold.nonce.clone(),
                hold.wait_key.is_some(),
            )
        };
        #[cfg(test)]
        let (fence, _unwaited) = if let Some(clock) = TEST_QUEUED_PROMPT_FENCE_CLOCK
            .with(|slot| slot.borrow_mut().take())
            .or_else(|| TEST_QUEUED_PROMPT_FENCE_CLOCK_SHARED.with(|slot| slot.borrow().clone()))
        {
            let deadline = clock.now() + QUEUED_PROMPT_DURABILITY_BUDGET;
            PersistFence::new_with_clock(target, deadline, clock)
        } else {
            PersistFence::new(
                target,
                std::time::Instant::now() + QUEUED_PROMPT_DURABILITY_BUDGET,
            )
        };
        #[cfg(not(test))]
        let (fence, _unwaited) = PersistFence::new(
            target,
            std::time::Instant::now() + QUEUED_PROMPT_DURABILITY_BUDGET,
        );
        // Dropping an undeliverable fence also schedules settlement. Keep
        // the same nonce for the synchronous failure path when settlement
        // spawning has already closed. Neither can settle a later retry.
        let wait_failure = tagged.then(|| (session_id, prompt_id, nonce.clone()));
        let state = self.clone();
        let session_id = session_id.to_owned();
        let prompt_id = prompt_id.to_owned();
        #[cfg(test)]
        let settlement_hook = TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| slot.borrow_mut().take());
        #[cfg(test)]
        let settlement_entry_hook =
            TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY.with(|slot| slot.borrow_mut().take());
        #[cfg(test)]
        let result_hook =
            TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let after_settle_hook =
            TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| slot.borrow().clone());
        // The writer thread only hands the outcome over: settling takes the
        // state lock and may dispatch, which never happens on the writer.
        // A thread the OS refuses must not unwind the writer: the hold then
        // stays (fail-closed) and the refusal is logged.
        let fence = fence.on_resolved(move |result| {
            let settlement_lifetime = state.persist_settlement_lifetime.clone();
            let log_session_id = session_id.clone();
            let log_prompt_id = prompt_id.clone();
            match settlement_lifetime.spawn("queued-prompt-durability", move || {
                #[cfg(test)]
                TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = settlement_hook);
                #[cfg(test)]
                TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY
                    .with(|slot| *slot.borrow_mut() = settlement_entry_hook);
                #[cfg(test)]
                let result = if let Some(hook) = result_hook {
                    hook(&session_id, &prompt_id, &nonce, result)
                } else {
                    result
                };
                state.settle_queued_prompt_durability(&session_id, &prompt_id, &nonce, result);
                #[cfg(test)]
                if let Some(hook) = after_settle_hook {
                    hook(&session_id, &prompt_id, &nonce);
                }
            }) {
                Ok(true) => {}
                Ok(false) => eprintln!(
                    "queued prompt durability> suppressed settlement for `{log_prompt_id}` in session `{log_session_id}` during persist shutdown; the prompt stays held"
                ),
                Err(error) => eprintln!(
                    "queued prompt durability> could not start the settlement thread; the prompt stays held: {error}"
                ),
            }
        });
        let sent = self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok();
        if !sent && let Some((session, id, nonce)) = wait_failure {
            self.settle_queued_prompt_durability(
                session,
                id,
                &nonce,
                Err(crate::persist::PersistFenceError::WorkerStopped),
            );
        }
        sent
    }

    /// Applies a durability fence's outcome. Only the outcome for the current,
    /// unacknowledged hold (the same nonce) acts. An acknowledgement releases
    /// the entry only while it holds exactly the content the fence proved; the
    /// hold then stays as an acknowledged marker until the entry leaves the
    /// queue. An entry that was removed loses its hold and releases nothing.
    /// An entry whose content changed in place stays held: it is held again
    /// for its current content and a new acknowledgement is requested. A
    /// failure records its reason and leaves the entry held.
    pub(crate) fn settle_queued_prompt_durability(
        &self,
        session_id: &str,
        prompt_id: &str,
        nonce: &str,
        result: PersistFenceResult,
    ) {
        #[cfg(test)]
        if let Some(hook) = TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY.with(|slot| slot.borrow().clone()) {
            hook();
        }
        let mut wait_release = None;
        let mut unblocked_batch_target = None;
        let (settlement, release_boot_session, boot_proof_failure_log) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            let current = record
                .queued_prompts
                .iter()
                .find(|queued| queued.pending_prompt.id == prompt_id)
                .map(queued_prompt_durability_content);
            let settlement = match record.queued_prompt_durability_holds.get_mut(prompt_id) {
                Some(hold)
                    if hold.nonce == nonce
                        && !hold.acknowledged
                        && (hold.wait_key.is_none() || hold.failure.is_none()) =>
                {
                    match (current, result) {
                        (None, _) => QueuedPromptDurabilitySettlement::Orphaned,
                        (Some(current), _) if current != hold.content => {
                            hold.nonce = Uuid::new_v4().to_string();
                            hold.content = current;
                            hold.failure = None;
                            QueuedPromptDurabilitySettlement::Changed
                        }
                        (Some(_), Ok(())) => {
                            hold.acknowledged = true;
                            hold.failure = None;
                            QueuedPromptDurabilitySettlement::Acknowledged
                        }
                        (Some(_), Err(error)) => {
                            let reason = format!("{error:?}");
                            hold.failure = Some(reason.clone());
                            QueuedPromptDurabilitySettlement::Failed(reason)
                        }
                    }
                }
                // No hold, or a later one: this outcome settles nothing.
                _ => QueuedPromptDurabilitySettlement::Stale,
            };
            // A failed hold waits for its sender to cancel the entry. A
            // host-owned continuation has no sender, so it would hold every
            // later prompt of the session behind it: it leaves the queue.
            let settlement = match settlement {
                QueuedPromptDurabilitySettlement::Failed(reason)
                    if record
                        .engram
                        .named_root_continuations
                        .contains_key(prompt_id) =>
                {
                    QueuedPromptDurabilitySettlement::Retired(reason)
                }
                settlement => settlement,
            };
            match &settlement {
                QueuedPromptDurabilitySettlement::Stale => return,
                QueuedPromptDurabilitySettlement::Orphaned => {
                    record.queued_prompt_durability_holds.remove(prompt_id);
                    inner.wait_behind_predecessor_wakes.remove(prompt_id);
                    inner.retire_wait_predecessor_dependency(session_id, prompt_id);
                    if !inner.boot_queue_predecessors_ready_for_session(session_id) {
                        promote_ready_wait_behind_predecessor_to_boot_owned_locked(
                            &mut inner, session_id, prompt_id,
                        );
                    } else {
                        unblocked_batch_target =
                            take_ready_wait_behind_predecessor_target_after_removal_locked(
                                &mut inner, session_id, prompt_id,
                            );
                    }
                }
                QueuedPromptDurabilitySettlement::Acknowledged
                | QueuedPromptDurabilitySettlement::Changed
                | QueuedPromptDurabilitySettlement::Failed(_)
                | QueuedPromptDurabilitySettlement::Retired(_) => {}
            }
            let record = &mut inner.sessions[index];
            if record
                .queued_prompt_durability_holds
                .get(prompt_id)
                .is_some_and(|h| h.wait_key.is_some())
            {
                record.wait_prompt_ids.touch_projection();
            }
            if matches!(settlement, QueuedPromptDurabilitySettlement::Acknowledged)
                && let Some(resume) = record
                    .prompt_deliveries
                    .get_mut(prompt_id)
                    .and_then(|d| d.wait_resume.as_mut())
            {
                resume.awaiting_row = false;
                let key = resume.key.clone();
                let kind = super::wait_delivery::queued_kind(record, prompt_id);
                // Persistence cannot create a wake. Release only a grant made
                // by the producer or a later independent queue drain.
                let owner = super::wait_delivery::take_row_activation(record, prompt_id);
                let valid_owner = owner.filter(|owner| {
                    owner.prompt_id == prompt_id
                        && owner.matches(record)
                        && !record.orchestrator_auto_dispatch_blocked
                        && !record.runtime_stop_in_progress
                });
                super::wait_delivery::release_marker(&mut inner, &key, prompt_id);
                if !inner.boot_queue_predecessors_ready_for_session(session_id) {
                    if let Some(mut owner) = valid_owner {
                        inner.wait_behind_predecessor_wakes.remove(prompt_id);
                        if let Some(preds) = inner
                            .wait_predecessor_dependencies
                            .get(&(session_id.to_owned(), prompt_id.to_owned()))
                        {
                            for pred in preds.iter() {
                                if !owner.required_confirmed_withdrawals.contains(pred) {
                                    owner.required_confirmed_withdrawals.push(pred.clone());
                                }
                            }
                        }
                        // Preserve the exact receipted-wait grant (`wait_release`,
                        // confirmed `required_carriers`, nonce, epochs, intent,
                        // and withdrawal constraints) across boot deferral; never
                        // degrade it into an ordinary `Owned` or orphan wake.
                        crate::turn::record_boot_deferred_receipted_wait_wake_locked(
                            &mut inner, index, owner, kind,
                        );
                    } else if let Some(target) = inner.wait_behind_predecessor_wakes.get(prompt_id)
                    {
                        let record = &inner.sessions[index];
                        let has_failed_withdrawal_predecessor = inner
                            .prompt_failed_by_wait_withdrawal(session_id, prompt_id)
                            || inner.any_predecessor_has_failed_wait_withdrawal(
                                session_id,
                                &target.same_batch_predecessors,
                            );
                        let has_pending_or_queued_predecessor = inner
                            .prompt_has_pending_wait_withdrawal_barrier(session_id, prompt_id)
                            || inner.any_predecessor_has_pending_wait_withdrawal_barrier(
                                session_id,
                                &target.same_batch_predecessors,
                            )
                            || target.same_batch_predecessors.iter().any(|pred| {
                                record.queued_prompts.iter().any(|queued| {
                                    queued.pending_prompt.id == *pred
                                        && ordinary_queue_entry_is_runnable(record, queued)
                                })
                            });
                        if has_failed_withdrawal_predecessor {
                            inner.wait_behind_predecessor_wakes.remove(prompt_id);
                        } else if !has_pending_or_queued_predecessor {
                            let behind_target =
                                inner.wait_behind_predecessor_wakes.remove(prompt_id);
                            let valid_behind_target =
                                behind_target.as_ref().is_some_and(|target| {
                                    let record = &inner.sessions[index];
                                    target.session_id == session_id
                                        && !target.awaiting_predecessor_reset_retirement
                                        && record.active_turn_generation
                                            == target.active_turn_generation
                                        && record.runtime_stop_generation == target.stop_generation
                                        && record.operator_stop_generation
                                            == target.operator_stop_generation
                                        && record.auto_dispatch_pause_epoch == target.pause_epoch
                                        && !record.orchestrator_auto_dispatch_blocked
                                        && !record.runtime_stop_in_progress
                                        && !inner.prompt_blocked_by_wait_withdrawal(
                                            session_id, prompt_id,
                                        )
                                        && record.queued_prompts.iter().any(|queued| {
                                            queued.pending_prompt.id == prompt_id
                                                && receipted_prompt_intent(queued)
                                                    == target.required_intent
                                                && ordinary_queue_entry_is_runnable(record, queued)
                                        })
                                });
                            if valid_behind_target {
                                // Exact validated pre-boot behind-predecessor wait
                                // preserves workflow mode and mailbox-only predecessor
                                // checks on boot replay (sharing the single session
                                // LeadingMailbox retry budget with orphan recovery).
                                crate::turn::record_boot_deferred_owned_wake_locked(
                                    &mut inner, index, prompt_id, None, false, None, true,
                                );
                            }
                        }
                    }
                    wait_release = Some(WaitDurabilityRelease::None);
                } else if let Some(owner) = valid_owner {
                    inner.wait_behind_predecessor_wakes.remove(prompt_id);
                    let token = inner.claim_in_flight_wait_behind_predecessor_wake(prompt_id);
                    wait_release = Some(WaitDurabilityRelease::Receipted(owner, kind, token));
                } else if let Some(target) = inner.wait_behind_predecessor_wakes.get(prompt_id) {
                    let record = &inner.sessions[index];
                    let has_failed_withdrawal_predecessor = inner
                        .prompt_failed_by_wait_withdrawal(session_id, prompt_id)
                        || inner.any_predecessor_has_failed_wait_withdrawal(
                            session_id,
                            &target.same_batch_predecessors,
                        );
                    if has_failed_withdrawal_predecessor {
                        inner.wait_behind_predecessor_wakes.remove(prompt_id);
                        wait_release = Some(WaitDurabilityRelease::None);
                    } else {
                        let has_pending_withdrawal_predecessor = inner
                            .prompt_has_pending_wait_withdrawal_barrier(session_id, prompt_id)
                            || inner.any_predecessor_has_pending_wait_withdrawal_barrier(
                                session_id,
                                &target.same_batch_predecessors,
                            );
                        let carrier_pos = record
                            .queued_prompts
                            .iter()
                            .position(|queued| queued.pending_prompt.id == prompt_id);
                        let mailbox_only_ahead = !has_pending_withdrawal_predecessor
                            && carrier_pos.is_some_and(|pos| {
                                record
                                    .queued_prompts
                                    .iter()
                                    .take(pos)
                                    .filter(|queued| {
                                        ordinary_queue_entry_is_runnable(record, queued)
                                    })
                                    .all(|queued| {
                                        queued.source.is_mailbox()
                                            && !queued_prompt_held_for_durability(record, queued)
                                    })
                            });
                        if mailbox_only_ahead {
                            #[cfg(windows)]
                            let reset_owner_matches = matches!(
                                record.runtime_stop_owner.as_ref().map(|owner| owner.kind),
                                Some(crate::state::RuntimeStopOwnerKind::DedicatedReset)
                            );
                            #[cfg(not(windows))]
                            let reset_owner_matches = true;
                            let parked_for_exact_predecessor_reset =
                                record.runtime_stop_in_progress
                                    && reset_owner_matches
                                    && record
                                        .active_wait_carrier_dedicated_reset
                                        .as_ref()
                                        .is_some_and(|active_reset| {
                                            crate::runtime::process_tree::wait_target_matches_active_predecessor_reset_locked(
                                                &inner,
                                                record,
                                                target,
                                                active_reset,
                                                true,
                                            )
                                        });
                            if parked_for_exact_predecessor_reset {
                                wait_release = Some(WaitDurabilityRelease::None);
                            } else if target.awaiting_predecessor_reset_retirement {
                                // A mid-reset sibling whose predecessor reset did
                                // not retire cleanly for it must never dispatch
                                // on its own.
                                inner.wait_behind_predecessor_wakes.remove(prompt_id);
                                wait_release = Some(WaitDurabilityRelease::None);
                            } else {
                                let target_still_valid = target.session_id == session_id
                                    && !crate::turn::ordinary_queue_dispatch_is_held(
                                        &inner, record, false,
                                    )
                                    && record.active_turn_generation == target.active_turn_generation
                                    && record.runtime_stop_generation == target.stop_generation
                                    && record.operator_stop_generation
                                        == target.operator_stop_generation
                                    && record.auto_dispatch_pause_epoch == target.pause_epoch
                                    && carrier_pos
                                        .and_then(|pos| record.queued_prompts.get(pos))
                                        .is_some_and(|queued| {
                                            ordinary_queue_entry_is_runnable(record, queued)
                                                && receipted_prompt_intent(queued)
                                                    == target.required_intent
                                        })
                                    && target.expected_runtime_config.as_ref().is_none_or(|cfg| {
                                        matches!(
                                            record.runtime,
                                            crate::session::SessionRuntime::None
                                        ) && record.engram_mcp_installed.is_none()
                                            && *cfg
                                                == crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                                                    record,
                                                )
                                    });
                                if target_still_valid {
                                    let target = inner
                                        .wait_behind_predecessor_wakes
                                        .remove(prompt_id)
                                        .expect("checked wait_behind_predecessor_wakes entry");
                                    let token = inner.claim_in_flight_wait_behind_predecessor_wake(
                                        &target.prompt_id,
                                    );
                                    wait_release = Some(WaitDurabilityRelease::BehindPredecessor(
                                        target, kind, token,
                                    ));
                                } else {
                                    inner.wait_behind_predecessor_wakes.remove(prompt_id);
                                    wait_release = Some(WaitDurabilityRelease::None);
                                }
                            }
                        } else {
                            let has_live_same_batch_predecessor = has_pending_withdrawal_predecessor
                                || carrier_pos.is_some_and(|pos| {
                                    record.queued_prompts.iter().take(pos).any(|queued| {
                                        ordinary_queue_entry_is_runnable(record, queued)
                                            && target
                                                .same_batch_predecessors
                                                .iter()
                                                .any(|pred| pred == &queued.pending_prompt.id)
                                    })
                                });
                            if !has_live_same_batch_predecessor {
                                inner.wait_behind_predecessor_wakes.remove(prompt_id);
                            }
                            wait_release = Some(WaitDurabilityRelease::None);
                        }
                    }
                } else {
                    wait_release = Some(WaitDurabilityRelease::None);
                }
            }
            if let QueuedPromptDurabilitySettlement::Retired(reason) = &settlement {
                let message_id = inner.next_message_id();
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                retire_unsaved_named_root_continuation_on_record(
                    record, prompt_id, reason, message_id,
                );
            }
            if let Err(error) = self.commit_locked(&mut inner) {
                eprintln!(
                    "queued prompt durability> failed to persist the settlement of `{prompt_id}` in session `{session_id}`: {error:#}"
                );
            }
            let (release_boot_session, boot_proof_failure_log) = match &settlement {
                QueuedPromptDurabilitySettlement::Acknowledged => self
                    .reconcile_boot_rejected_wait_proof_locked(
                        &mut inner,
                        session_id,
                        Some(prompt_id),
                        super::wait_delivery::BootRejectedProofSettlement::Acknowledged,
                    ),
                QueuedPromptDurabilitySettlement::Orphaned => self
                    .reconcile_boot_rejected_wait_proof_locked(
                        &mut inner,
                        session_id,
                        Some(prompt_id),
                        super::wait_delivery::BootRejectedProofSettlement::Orphaned,
                    ),
                QueuedPromptDurabilitySettlement::Failed(reason) => self
                    .reconcile_boot_rejected_wait_proof_locked(
                        &mut inner,
                        session_id,
                        Some(prompt_id),
                        super::wait_delivery::BootRejectedProofSettlement::Failed(reason),
                    ),
                QueuedPromptDurabilitySettlement::Changed => self
                    .reconcile_boot_rejected_wait_proof_locked(
                        &mut inner,
                        session_id,
                        Some(prompt_id),
                        super::wait_delivery::BootRejectedProofSettlement::Changed,
                    ),
                QueuedPromptDurabilitySettlement::Retired(_)
                | QueuedPromptDurabilitySettlement::Stale => (false, None),
            };
            (settlement, release_boot_session, boot_proof_failure_log)
        };
        let _unblocked_guard = unblocked_batch_target.as_ref().map(|(target, _, token)| {
            self.in_flight_wait_behind_predecessor_guard(&target.prompt_id, *token)
        });
        let _behind_guard = match &wait_release {
            Some(WaitDurabilityRelease::Receipted(owner, _, token)) => {
                Some(self.in_flight_wait_behind_predecessor_guard(&owner.prompt_id, *token))
            }
            Some(WaitDurabilityRelease::BehindPredecessor(target, _, token)) => {
                Some(self.in_flight_wait_behind_predecessor_guard(&target.prompt_id, *token))
            }
            _ => None,
        };
        match settlement {
            QueuedPromptDurabilitySettlement::Acknowledged => {
                #[cfg(test)]
                test_queued_prompt_settlement_boundary("acknowledged");
                match wait_release {
                    Some(WaitDurabilityRelease::Receipted(owner, kind, _)) => {
                        self.wake_receipted_owner(session_id, owner, kind);
                    }
                    Some(WaitDurabilityRelease::BehindPredecessor(target, kind, _)) => {
                        self.dispatch_wait_behind_predecessor_target(session_id, target, kind);
                    }
                    Some(WaitDurabilityRelease::None) => {}
                    None => self.dispatch_released_queued_prompt(session_id, prompt_id),
                }
                #[cfg(test)]
                test_queued_prompt_settlement_boundary("released");
            }
            QueuedPromptDurabilitySettlement::Changed => {
                if !self.request_queued_prompt_durability(session_id, prompt_id) {
                    eprintln!(
                        "queued prompt durability> could not request the acknowledgement of changed `{prompt_id}` in session `{session_id}`; it stays held"
                    );
                }
            }
            QueuedPromptDurabilitySettlement::Failed(reason) => eprintln!(
                "queued prompt durability> `{prompt_id}` in session `{session_id}` stays held: {reason}"
            ),
            QueuedPromptDurabilitySettlement::Retired(reason) => {
                eprintln!(
                    "queued prompt durability> retired named-root continuation `{prompt_id}` in session `{session_id}`: {reason}"
                );
                #[cfg(test)]
                test_queued_prompt_settlement_boundary("retired");
                // The prompts it held back are free to run.
                self.dispatch_released_queued_prompt(session_id, prompt_id);
                #[cfg(test)]
                test_queued_prompt_settlement_boundary("released");
            }
            QueuedPromptDurabilitySettlement::Orphaned => {
                if let Some((target, kind, _)) = unblocked_batch_target {
                    self.dispatch_wait_behind_predecessor_target(session_id, target, kind);
                }
            }
            QueuedPromptDurabilitySettlement::Stale => {}
        }
        if let Some(reason) = boot_proof_failure_log {
            eprintln!(
                "wait delivery> durability proof failed for boot-recovered wait `{prompt_id}` in `{session_id}`: {reason}"
            );
        }
        if release_boot_session {
            self.finish_boot_session_recovery_with_in_flight_guard(session_id);
        }
    }

    pub(crate) fn dispatch_wait_behind_predecessor_target(
        &self,
        session_id: &str,
        target: crate::delegations::WaitResumeDispatchTarget,
        kind: Option<crate::session_waits::SessionWaitKind>,
    ) {
        match self.dispatch_wait_behind_predecessor_wake_with_prompt(session_id, target, kind) {
            Ok(Some(dispatched)) => {
                let dispatched_predecessor =
                    dispatched.started.queued.pending_prompt.id != dispatched.effective_prompt_id;
                let promotes_boot_leading_mailbox = dispatched_predecessor
                    && dispatched.started.queued.source.is_mailbox()
                    && dispatched
                        .boot_recovery_leading_mailboxes
                        .iter()
                        .any(|(id, intent)| {
                            *id == dispatched.started.queued.pending_prompt.id
                                && *intent == receipted_prompt_intent(&dispatched.started.queued)
                        });
                if promotes_boot_leading_mailbox {
                    self.deliver_boot_workflow_turn_dispatch(session_id, dispatched.started);
                } else if let TurnDispatchDeliveryOutcome::Rejected(error) =
                    crate::api::deliver_turn_dispatch(self, dispatched.started.dispatch)
                {
                    let detail = if dispatched_predecessor {
                        format!(
                            "failed to dispatch predecessor turn ahead of queued resume for session {session_id}: {}",
                            error.message
                        )
                    } else {
                        format!(
                            "failed to dispatch queued resume for session {session_id}: {}",
                            error.message
                        )
                    };
                    self.wait_dispatch_failed(session_id, dispatched.effective_kind, detail);
                }
            }
            Ok(None) => {}
            Err(error) => {
                self.wait_dispatch_failed(
                    session_id,
                    kind,
                    format!("failed to inspect queued resume for session {session_id}: {error:#}"),
                );
            }
        }
    }

    /// The ordinary drain a released hold dispatches. It never passes a
    /// paused queue: a Resume that met the head held was refused, so the
    /// paused queue waits for the next explicit Resume.
    pub(crate) fn dispatch_released_queued_prompt(&self, session_id: &str, prompt_id: &str) {
        match self.dispatch_next_queued_turn_with_prompt(session_id, false) {
            Ok(Some(started)) => {
                if let TurnDispatchDeliveryOutcome::Rejected(error) =
                    self.deliver_queued_turn_dispatch(started)
                {
                    eprintln!(
                        "queued prompt durability> the runtime rejected the dispatch after releasing `{prompt_id}` in session `{session_id}`: {}",
                        error.message
                    );
                }
            }
            Ok(None) => {}
            Err(error) => eprintln!(
                "queued prompt durability> failed to dispatch after releasing `{prompt_id}` in session `{session_id}`: {error:#}"
            ),
        }
    }

    /// Completes a Resume of a paused queue (`resume_local_session_queue`)
    /// whose first drain left `drained`, for the head `checked_head` its
    /// first check saw. A Resume that a durability hold stopped never ends
    /// in a success that started nothing. Re-checked under the lock, for the
    /// head this Resume may start (no owner, or the owner still matches):
    /// - a head held now refuses with its durability reason;
    /// - a head that changed during the Resume to an entry already saved
    ///   (its acknowledgement landed meanwhile) is drained exactly once
    ///   more, and if that also starts nothing the Resume is refused because
    ///   the queue changed.
    ///
    /// Any other drain that started nothing keeps its outcome. Nothing is
    /// kept for later, and the pause is never passed without this Resume.
    pub(crate) fn finish_resume_drain(
        &self,
        session_id: &str,
        owner: Option<QueuedTurnOwner>,
        checked_head: Option<&str>,
        drained: Option<StartedQueuedTurn>,
    ) -> std::result::Result<Option<StartedQueuedTurn>, ApiError> {
        if drained.is_some() {
            return Ok(drained);
        }
        match self.unstarted_resume_step(session_id, owner.as_ref(), checked_head) {
            UnstartedResumeStep::Refuse(refusal) => return Err(ApiError::conflict(refusal)),
            UnstartedResumeStep::Keep => return Ok(None),
            UnstartedResumeStep::RetryOnce => {}
        }
        let retried = self.drain_resumed_queue(session_id, owner)?;
        if retried.is_some() {
            return Ok(retried);
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let refusal = inner
            .find_visible_session_index(session_id)
            .and_then(|index| {
                let record = &inner.sessions[index];
                ordinary_queue_position(record).and_then(|position| {
                    queued_prompt_durability_resume_refusal(
                        record,
                        &record.queued_prompts[position],
                    )
                })
            })
            .unwrap_or_else(|| RESUME_QUEUE_CHANGED_REFUSAL.to_owned());
        Err(ApiError::conflict(refusal))
    }

    fn unstarted_resume_step(
        &self,
        session_id: &str,
        owner: Option<&QueuedTurnOwner>,
        checked_head: Option<&str>,
    ) -> UnstartedResumeStep {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(record) = inner
            .find_visible_session_index(session_id)
            .map(|index| &inner.sessions[index])
        else {
            return UnstartedResumeStep::Keep;
        };
        if !record.orchestrator_auto_dispatch_blocked
            || owner.is_some_and(|owner| !owner.matches(record))
        {
            return UnstartedResumeStep::Keep;
        }
        if let Some(refusal) = ordinary_queue_position(record).and_then(|position| {
            queued_prompt_durability_resume_refusal(record, &record.queued_prompts[position])
        }) {
            return UnstartedResumeStep::Refuse(refusal);
        }
        let changed_to_saved_entry = ordinary_queue_position(record)
            .and_then(|position| record.queued_prompts.get(position))
            .is_some_and(|head| {
                checked_head != Some(head.pending_prompt.id.as_str())
                    && queued_prompt_kept_standalone(record, head)
            });
        if changed_to_saved_entry {
            UnstartedResumeStep::RetryOnce
        } else {
            UnstartedResumeStep::Keep
        }
    }
}

/// Pre-boot counterpart to
/// `take_ready_wait_behind_predecessor_target_after_removal_locked`: when a
/// predecessor withdrawal is confirmed while `!boot_queue_predecessors_ready`,
/// atomically promotes the single first already-ACKed linked sibling wait from
/// `wait_behind_predecessor_wakes` into `BootDeferredOrdinaryWake::Owned`
/// (preserving workflow mode and `required_confirmed_withdrawals`).
pub(crate) fn promote_ready_wait_behind_predecessor_to_boot_owned_locked(
    inner: &mut StateInner,
    session_id: &str,
    removed_prompt_id: &str,
) {
    if inner.boot_queue_predecessors_ready_for_session(session_id) {
        return;
    }
    let Some(index) = inner.find_session_index(session_id) else {
        return;
    };
    let record = &inner.sessions[index];
    if crate::turn::ordinary_queue_dispatch_is_held_without_boot(inner, record, false) {
        return;
    }
    let candidate = record
        .queued_prompts
        .iter()
        .enumerate()
        .find_map(|(pos, queued)| {
            if !ordinary_queue_entry_is_runnable(record, queued)
                || queued_prompt_held_for_durability(record, queued)
            {
                return None;
            }
            let prompt_id = queued.pending_prompt.id.as_str();
            let target = inner.wait_behind_predecessor_wakes.get(prompt_id)?;
            let matches_removed = target
                .same_batch_predecessors
                .iter()
                .any(|pred| pred == removed_prompt_id)
                || inner
                    .wait_predecessor_dependencies
                    .get(&(session_id.to_owned(), prompt_id.to_owned()))
                    .is_some_and(|preds| preds.iter().any(|pred| pred == removed_prompt_id));
            if target.session_id != session_id
                || target.awaiting_predecessor_reset_retirement
                || !matches_removed
                || record.active_turn_generation != target.active_turn_generation
                || record.runtime_stop_generation != target.stop_generation
                || record.operator_stop_generation != target.operator_stop_generation
                || record.auto_dispatch_pause_epoch != target.pause_epoch
                || receipted_prompt_intent(queued) != target.required_intent
                || target
                    .same_batch_predecessors
                    .iter()
                    .any(|pred| inner.wait_withdrawal_predecessor_blocked(session_id, pred))
                || inner.prompt_blocked_by_wait_withdrawal(session_id, prompt_id)
                || record
                    .prompt_deliveries
                    .get(prompt_id)
                    .and_then(|d| d.wait_resume.as_ref())
                    .is_some_and(|resume| resume.awaiting_row)
            {
                return None;
            }
            let mailbox_only_ahead = record
                .queued_prompts
                .iter()
                .take(pos)
                .filter(|pred| ordinary_queue_entry_is_runnable(record, pred))
                .all(|pred| {
                    pred.source.is_mailbox() && !queued_prompt_held_for_durability(record, pred)
                });
            mailbox_only_ahead.then(|| (prompt_id.to_owned(), target.required_intent.clone()))
        });
    let Some((candidate_id, required_intent)) = candidate else {
        return;
    };
    inner.wait_behind_predecessor_wakes.remove(&candidate_id);
    crate::turn::record_boot_deferred_owned_wake_locked(
        inner,
        index,
        &candidate_id,
        Some(&required_intent),
        false,
        None,
        true,
    );
}

/// Checks whether removing `removed_prompt_id` from `session_id` unblocks a
/// parked same-batch `WaitResumeDispatchTarget` whose own durability fence has
/// already acknowledged and whose remaining runnable predecessors are all
/// non-durability-held mailbox wakes under unchanged turn/Stop/pause epochs.
/// Consumes and returns the first eligible surviving target, if any.
pub(crate) fn take_ready_wait_behind_predecessor_target_after_removal_locked(
    inner: &mut StateInner,
    session_id: &str,
    removed_prompt_id: &str,
) -> Option<(
    crate::delegations::WaitResumeDispatchTarget,
    Option<crate::session_waits::SessionWaitKind>,
    u64,
)> {
    if !inner.boot_queue_predecessors_ready_for_session(session_id) {
        return None;
    }
    let index = inner.find_session_index(session_id)?;
    let record = &inner.sessions[index];
    if crate::turn::ordinary_queue_dispatch_is_held(inner, record, false) {
        return None;
    }
    let candidate_id = record
        .queued_prompts
        .iter()
        .enumerate()
        .find_map(|(pos, queued)| {
            if !ordinary_queue_entry_is_runnable(record, queued)
                || queued_prompt_held_for_durability(record, queued)
            {
                return None;
            }
            let prompt_id = queued.pending_prompt.id.as_str();
            let target = inner.wait_behind_predecessor_wakes.get(prompt_id)?;
            let matches_removed = target
                .same_batch_predecessors
                .iter()
                .any(|pred| pred == removed_prompt_id)
                || inner
                    .wait_predecessor_dependencies
                    .get(&(session_id.to_owned(), prompt_id.to_owned()))
                    .is_some_and(|preds| preds.iter().any(|pred| pred == removed_prompt_id));
            if target.session_id != session_id
                || target.awaiting_predecessor_reset_retirement
                || !matches_removed
                || record.active_turn_generation != target.active_turn_generation
                || record.runtime_stop_generation != target.stop_generation
                || record.operator_stop_generation != target.operator_stop_generation
                || record.auto_dispatch_pause_epoch != target.pause_epoch
                || receipted_prompt_intent(queued) != target.required_intent
                || target.expected_runtime_config.as_ref().is_some_and(|cfg| {
                    !matches!(record.runtime, crate::session::SessionRuntime::None)
                        || record.engram_mcp_installed.is_some()
                        || *cfg
                            != crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                                record,
                            )
                })
                || target
                    .same_batch_predecessors
                    .iter()
                    .any(|pred| inner.wait_withdrawal_predecessor_blocked(session_id, pred))
                || inner.prompt_blocked_by_wait_withdrawal(session_id, prompt_id)
                || record
                    .prompt_deliveries
                    .get(prompt_id)
                    .and_then(|d| d.wait_resume.as_ref())
                    .is_some_and(|resume| resume.awaiting_row)
            {
                return None;
            }
            let mailbox_only_ahead = record
                .queued_prompts
                .iter()
                .take(pos)
                .filter(|pred| ordinary_queue_entry_is_runnable(record, pred))
                .all(|pred| {
                    pred.source.is_mailbox() && !queued_prompt_held_for_durability(record, pred)
                });
            mailbox_only_ahead.then(|| prompt_id.to_owned())
        })?;
    let kind = super::wait_delivery::queued_kind(&inner.sessions[index], &candidate_id);
    let target = inner.wait_behind_predecessor_wakes.remove(&candidate_id)?;
    let token = inner.claim_in_flight_wait_behind_predecessor_wake(&target.prompt_id);
    Some((target, kind, token))
}
