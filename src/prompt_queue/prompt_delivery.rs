// The durable delivery receipt of a host-dispatched prompt. A producer that
// must know whether its prompt reached a runtime enqueues it receipted: held
// until its content is durable (queued_prompt_durability.rs), and with a
// delivery record whose disposition is pending, handing-off, accepted,
// rejected or ambiguous.
//
// Before the runtime is called, a write-ahead hand-off record (the attempt and
// a fresh write-ahead nonce) must be acknowledged durable by the persist
// writer; only then is the entry promoted and handed off. The runtime's first
// positive acknowledgement records acceptance; a hand-off that provably never
// reached the runtime records rejection; a hand-off whose outcome cannot be
// known records ambiguity. After a restart a hand-off without acceptance is
// ambiguous and never replayed. A failed or missed write-ahead returns the
// prompt to pending: nothing reached the runtime, since the hand-off waits for
// that acknowledgement.
//
// On a paused queue only an explicit Resume begins the head's write-ahead. It
// attaches a one-shot continuation to that attempt, bound to the head, its
// content, the attempt and the pause it crossed. Its acknowledgement then
// drains for that head alone, and the promotion's gate consumes the
// continuation, or drops it on any Stop, pause, Cancel or edit since.
//
// Owns the record, its view on the wire, the promotion gate, the write-ahead
// fence and its settlement, the explicit Resume's continuation, the outcome
// transitions, restart settlement and the re-queue of a rejected delivery.
// Also owns the separate bounded process-local provider-channel observation
// view. Those rows never create receipts or authorize delivery/retry.
// Does not own the queue or its hold
// (session/interaction.rs, queued_prompt_durability.rs), promotion and
// hand-off (turn_dispatch.rs, api/mod.rs) or the runtimes' events (claude/,
// codex/, acp/), which report here. New module beside
// queued_prompt_durability.rs.

use crate::acceptance::{
    EngramNamedRootContinuationKind, NamedRootContinuationDropCause,
    NamedRootContinuationDropOutcome, engram_named_root_continuation_waiting,
};
use crate::api::{
    HandoffPreparedTurnDispatchOutcome, TurnDispatchDeliveryOutcome, deliver_turn_dispatch,
};
use crate::claude::claude_frame_is_top_level;
use crate::engram::host_adapter::sha256_hex;
use crate::federation::executor::{
    FederationExecutorHandoffIdentity, FederationExecutorOperation,
    federation_executor_target_locked,
};
use crate::persist::{PersistFence, PersistFenceError, PersistFenceResult, PersistFenceTarget};
use crate::prompt_queue::provider_capacity_retry::provider_capacity_resume_owned;
use crate::prompt_queue::queued_prompt_durability::{
    RESUME_QUEUE_CHANGED_REFUSAL, queue_durable_orchestrator_prompt_on_record,
};
use crate::prompt_queue::queued_turn_owner::QueuedTurnOwner;
use crate::prompt_queue::selection::{
    RestoredWaitAttempt, ordinary_queue_position, restored_wait_allows_dispatch,
};
use crate::remote_prompt::RemotePromptPrimaryAssociation;
use crate::runtime::{DispatchTurnResult, PromptImageAttachment, TurnDispatch};
use crate::session::{
    DeferredStopCallback, QueuedPromptRecord, QueuedPromptSource, RuntimeToken,
    sync_pending_prompts, sync_queue_metadata,
};
use crate::state::{AppState, PersistRequest, SessionRecord, StateInner, StateMutexGuard};
use crate::turn::ordinary_queue_dispatch_is_held;
use crate::turns::stamp_now;
use crate::wire::{ApiError, MessageSource, PendingPrompt, SessionStatus};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// How long the writer has to prove a write-ahead hand-off record durable.
/// A fence that runs out returns the prompt to pending; nothing retries it by
/// itself, and the next ordinary dispatch of the queue starts a new attempt.
#[cfg_attr(not(test), allow(dead_code))]
const PROMPT_DELIVERY_WRITE_AHEAD_BUDGET: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    // Counts receipt lookups for settlement separately from publication.
    pub(crate) static TEST_SETTLEMENT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // All receipt maintenance, including indirect generic queue sync.
    pub(crate) static TEST_RECEIPT_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_WAIT_OUTPUT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Runs once between committing `HandingOff` and sending its write-ahead
    // fence so tests can exercise a shutdown racing the disconnected send.
    pub(crate) static TEST_PROMPT_DELIVERY_BEFORE_WRITE_AHEAD_SEND: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Settled receipts a session keeps; the oldest settled ones go first.
pub(crate) const PROMPT_DELIVERY_SETTLED_LIMIT: usize = 64;

pub(super) fn count_receipt_work() {
    #[cfg(test)]
    TEST_RECEIPT_WORK.with(|count| count.set(count.get() + 1));
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PromptDeliveryDisposition {
    /// Queued, and no hand-off has begun (or a write-ahead failed before it).
    Pending,
    /// A write-ahead hand-off record exists; no runtime acknowledgement yet.
    HandingOff,
    /// The runtime acknowledged the prompt.
    Accepted,
    /// The hand-off provably never reached the runtime.
    Rejected,
    /// The hand-off began and its outcome cannot be known.
    Ambiguous,
}

impl PromptDeliveryDisposition {
    pub(crate) fn is_settled(self) -> bool {
        matches!(self, Self::Accepted | Self::Rejected | Self::Ambiguous)
    }
}

/// The delivery record of one receipted prompt, persisted in its session row.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptDelivery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wait_resume: Option<Box<super::wait_delivery::WaitResume>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_prompt: Option<RemotePromptPrimaryAssociation>,
    // Kept beyond the ordinary receipt display limit: losing this association
    // after a possible hand-off must never authorize a second remote wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) federation_operation: Option<FederationExecutorOperation>,
    #[serde(skip)]
    // Valid only for write_ahead below; every fresh nonce clears this latch.
    pub(crate) federation_handoff_started: bool,
    pub(crate) disposition: PromptDeliveryDisposition,
    /// Hand-off attempts begun so far.
    pub(crate) attempt: u32,
    /// Fresh for every write-ahead and every restore to pending, so a late
    /// acknowledgement of an earlier write-ahead settles nothing.
    pub(crate) write_ahead: String,
    /// The receipt's place among the session's, for pruning settled ones.
    pub(crate) sequence: u64,
    /// The transcript message the promoted prompt became.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_id: Option<String>,
    /// The turn generation the prompt was promoted under: runtime events name
    /// their turn by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) turn_generation: Option<u64>,
    /// The runtime's identity for the attempt: for Claude the command uuid of
    /// its first write, otherwise the session, turn and attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) attempt_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// The promoted entry, kept while a rejected delivery may be re-queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) entry: Option<QueuedPromptRecord>,
    /// Whether the write-ahead record was acknowledged durable. In memory
    /// only: after a restart no hand-off is assumed acknowledged.
    #[serde(skip)]
    pub(crate) write_ahead_acknowledged: bool,
    /// The explicit Resume of the paused queue that began this attempt, while
    /// it may still carry the attempt across that pause. In memory only: it
    /// is never a permission after a restart.
    #[serde(skip)]
    pub(crate) resume: Option<PromptDeliveryResume>,
    /// Whether the promoted prompt may have reached its runtime yet, for a
    /// runtime whose one prompt-carrying write the host can name (Codex's
    /// turn/start). In memory only: after a restart a handing-off attempt is
    /// ambiguous, whatever this said.
    #[serde(skip)]
    pub(crate) runtime_write: PromptRuntimeWrite,
}

// The runtime callback supplies a turn, not a place in delivery history.
// Only promotion establishes this association. Boot has no live handoffs.
#[derive(Clone, Debug)]
pub(crate) struct LivePromptAttempt {
    // Live proof only. A restart can never infer non-delivery from it.
    native_before_send: Option<NativeHandoff>,
    prompt_id: String,
    attempt: u32,
    write_ahead: String,
}

#[derive(Clone, Debug)]
struct NativeHandoff {
    origin: Option<Box<WaitRowOrigin>>,
    pause_epoch: u64,
    stop_generation: u64,
    // Promotion removes the head, but a Send that authorized it must
    // still name the same queued prompt at the channel boundary.
    carriers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WaitRowOrigin {
    pub(super) row_nonce: String,
    pub(super) pending_nonce: String,
}

pub(super) struct NativeWaitSendTarget {
    pub(super) turn: u64,
    prompt_id: String,
    intent: String,
    origin: WaitRowOrigin,
    pub(super) attempt: Option<String>,
}

impl NativeWaitSendTarget {
    pub(super) fn matches(&self, current: &Self) -> bool {
        self.turn == current.turn
            && self.prompt_id == current.prompt_id
            && self.intent == current.intent
            && self.origin == current.origin
            && (self.attempt.is_none() || self.attempt == current.attempt)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_REVOKE_LAST_WAIT_CARRIER_ACTIVE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static TEST_REVOKE_LAST_WAIT_CARRIER_INTENT_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static TEST_RECEIPTED_PROMPT_INTENT_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
struct TestRevokeIntentScopeGuard(bool);

#[cfg(test)]
impl TestRevokeIntentScopeGuard {
    fn enter() -> Self {
        let previous = TEST_REVOKE_LAST_WAIT_CARRIER_ACTIVE.with(|active| active.replace(true));
        Self(previous)
    }
}

#[cfg(test)]
impl Drop for TestRevokeIntentScopeGuard {
    fn drop(&mut self) {
        TEST_REVOKE_LAST_WAIT_CARRIER_ACTIVE.with(|active| active.set(self.0));
    }
}

#[cfg(test)]
pub(crate) fn reset_test_revoke_last_wait_carrier_intent_calls() {
    TEST_REVOKE_LAST_WAIT_CARRIER_INTENT_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn test_revoke_last_wait_carrier_intent_calls() -> usize {
    TEST_REVOKE_LAST_WAIT_CARRIER_INTENT_CALLS.with(|count| count.get())
}

#[cfg(test)]
pub(crate) fn reset_test_receipted_prompt_intent_calls() {
    TEST_RECEIPTED_PROMPT_INTENT_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn test_receipted_prompt_intent_calls() -> usize {
    TEST_RECEIPTED_PROMPT_INTENT_CALLS.with(|count| count.get())
}

#[inline]
fn revoke_prompt_intent(row: &QueuedPromptRecord) -> String {
    receipted_prompt_intent(row)
}

impl SessionRecord {
    pub(crate) fn track_promoted_prompt(&mut self, id: &str) {
        let delivery = self
            .prompt_deliveries
            .get_mut(id)
            .expect("promoted receipt");
        let turn = delivery
            .turn_generation
            .expect("promoted receipt names its turn");
        self.live_prompt_attempts.insert_mut(
            turn,
            LivePromptAttempt {
                native_before_send: delivery.wait_resume.as_mut().map(|wait| NativeHandoff {
                    origin: wait.attempt_origin.take(),
                    pause_epoch: self.auto_dispatch_pause_epoch,
                    stop_generation: self.runtime_stop_generation,
                    carriers: wait
                        .attempt_activation
                        .take()
                        .map(|owner| owner.required_carriers)
                        .unwrap_or_default(),
                }),
                prompt_id: id.to_owned(),
                attempt: delivery.attempt,
                write_ahead: delivery.write_ahead.clone(),
            },
        );
    }

    pub(crate) fn native_wait_before_send(&self, turn: u64) -> bool {
        self.live_prompt_attempts
            .get(&turn)
            .is_some_and(|live| live.native_before_send.is_some())
            && self.live_prompt_attempt(turn).is_some_and(|(_, d)| {
                d.wait_resume.is_some()
                    && d.entry.is_some()
                    && d.runtime_write != PromptRuntimeWrite::Begun
                    && d.remote_prompt.is_none()
                    && d.federation_operation.is_none()
                    && !d.federation_handoff_started
            })
    }

    // Intake can precede both writer confirmations. The Pending nonce
    // changes on every return to Pending, even for the same durable row.
    // Promotion replaces the queue entry with an exact live receipt.
    pub(super) fn native_wait_send_target(&self) -> Option<NativeWaitSendTarget> {
        let turn = self.active_turn_generation;
        let (turn, entry, delivery, origin) = if self.native_wait_before_send(turn) {
            let live = &self.live_prompt_attempts[&turn];
            let grant = live.native_before_send.as_ref()?;
            if grant.carriers.is_empty() {
                return None;
            }
            let delivery = &self.prompt_deliveries[&live.prompt_id];
            (
                turn,
                delivery.entry.as_ref()?,
                delivery,
                grant.origin.as_deref()?.clone(),
            )
        } else {
            let entry = &self.queued_prompts[ordinary_queue_position(self)?];
            let id = &entry.pending_prompt.id;
            let delivery = self.prompt_deliveries.get(id)?;
            let wait = delivery.wait_resume.as_ref()?;
            let hold = self.queued_prompt_durability_holds.get(id)?;
            if delivery.turn_generation.is_some()
                || hold.wait_key.as_ref() != Some(&wait.key)
                || hold.failure.is_some()
            {
                return None;
            }
            let origin = match delivery.disposition {
                PromptDeliveryDisposition::Pending => WaitRowOrigin {
                    row_nonce: hold.nonce.clone(),
                    pending_nonce: delivery.write_ahead.clone(),
                },
                PromptDeliveryDisposition::HandingOff => {
                    let origin = wait.attempt_origin.as_deref()?;
                    let activation = wait.attempt_activation.as_ref()?;
                    if origin.row_nonce != hold.nonce
                        || activation.required_carriers.is_empty()
                        || activation.write_ahead.as_ref() != Some(&delivery.write_ahead)
                    {
                        return None;
                    }
                    origin.clone()
                }
                _ => return None,
            };
            (turn.wrapping_add(1).max(1), entry, delivery, origin)
        };
        Some(NativeWaitSendTarget {
            turn,
            prompt_id: entry.pending_prompt.id.clone(),
            intent: receipted_prompt_intent(entry),
            origin,
            attempt: (delivery.disposition == PromptDeliveryDisposition::HandingOff)
                .then(|| delivery.write_ahead.clone()),
        })
    }

    // Called only for a confirmed Send on this same live, unsent turn.
    // Accept either order of Send and Cancel. A producer wake (empty
    // carrier set) must never become dependent on a subsequent Human.
    pub(super) fn bind_send_to_promoted_wait(&mut self, id: &str, intent: String) {
        if !self.runtime_stop_in_progress
            && !self.orchestrator_auto_dispatch_blocked
            && let Some(grant) = self
                .live_prompt_attempts
                .get_mut(&self.active_turn_generation)
                .and_then(|live| live.native_before_send.as_mut())
            && !grant.carriers.is_empty()
            && grant.stop_generation == self.runtime_stop_generation
            && grant.pause_epoch == self.auto_dispatch_pause_epoch
        {
            // Drop withdrawn grants while adding the new one. Empty means
            // independent, so never clear the last requirement on Cancel.
            let mut live = std::collections::BTreeMap::new();
            for row in &self.queued_prompts {
                let key = &row.pending_prompt.id;
                if let Some(expected) = grant.carriers.get(key)
                    && *expected == receipted_prompt_intent(row)
                {
                    live.insert(key.clone(), expected.clone());
                }
                if key == id && intent == receipted_prompt_intent(row) {
                    live.insert(key.clone(), intent.clone());
                }
            }
            if live.contains_key(id) {
                grant.carriers = live;
            }
        }
    }

    // Persist in the same session write as the removal, before a late ACK
    // or failed attempt can drop the live grant. Independent wakes have no
    // required carrier and cannot be revoked by a Human cancellation.
    // Checks both any live promoted before-send native wait and every runnable
    // queued native wait (including shutdown-restored promoted wait heads
    // proven unsent via `selection.rs` and waits displaced behind a leading
    // mailbox wake) in a single O(Q) pass without reactivating sent or
    // ambiguous rows.
    pub(crate) fn revoke_last_wait_carrier(&mut self, canceled: &str) -> Vec<String> {
        #[cfg(test)]
        let _intent_scope_guard = TestRevokeIntentScopeGuard::enter();
        let turn = self.active_turn_generation;
        let live_affected = self
            .native_wait_before_send(turn)
            .then(|| self.live_prompt_attempts.get(&turn))
            .flatten()
            .and_then(|live| {
                let before = live.native_before_send.as_ref()?;
                (!before.carriers.is_empty() && before.carriers.contains_key(canceled))
                    .then_some((live.prompt_id.as_str(), &before.carriers))
            });

        let mut queued_affected: Vec<(&QueuedPromptRecord, &QueuedTurnOwner)> = Vec::new();
        if !self.prompt_deliveries.is_empty() {
            for queued in &self.queued_prompts {
                let id = queued.pending_prompt.id.as_str();
                let Some(delivery) = self.prompt_deliveries.get(id) else {
                    continue;
                };
                let Some(wait) = delivery.wait_resume.as_ref() else {
                    continue;
                };
                let Some(row) = self.queued_prompt_durability_holds.get(id) else {
                    continue;
                };
                if row.wait_key.as_ref() != Some(&wait.key)
                    || row.failure.is_some()
                    || delivery.turn_generation.is_some()
                {
                    continue;
                }
                let owner = if let Some(origin) = &wait.attempt_origin {
                    wait.attempt_activation.as_deref().filter(|_| {
                        origin.row_nonce == row.nonce
                            && (delivery.disposition == PromptDeliveryDisposition::HandingOff
                                || origin.pending_nonce == delivery.write_ahead)
                    })
                } else {
                    wait.row_activation
                        .as_deref()
                        .and_then(|(nonce, grant)| (nonce == &row.nonce).then_some(grant))
                };
                let Some(owner) = owner else {
                    continue;
                };
                if owner.prompt_id == id
                    && owner.promoted_message_index == queued.promoted_message_index
                    && owner.write_ahead.as_ref() == Some(&delivery.write_ahead)
                    && !owner.required_carriers.is_empty()
                    && owner.required_carriers.contains_key(canceled)
                    && super::ordinary_queue_entry_is_runnable(self, queued)
                {
                    queued_affected.push((queued, owner));
                }
            }
        }

        if live_affected.is_none() && queued_affected.is_empty() {
            return Vec::new();
        }

        let queued_by_id: std::collections::HashMap<&str, &QueuedPromptRecord> = self
            .queued_prompts
            .iter()
            .map(|row| (row.pending_prompt.id.as_str(), row))
            .collect();
        let mut intent_cache: std::collections::HashMap<&str, String> =
            std::collections::HashMap::new();
        let mut has_matching_intent = |id: &str, expected: &str| -> bool {
            let Some(row) = queued_by_id.get(id).copied() else {
                return false;
            };
            let actual = intent_cache
                .entry(row.pending_prompt.id.as_str())
                .or_insert_with(|| revoke_prompt_intent(row));
            actual.as_str() == expected
        };

        let mut revoked_ids = Vec::new();
        let mut revoked_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
        if let Some((live_id, carriers)) = live_affected {
            let has_surviving = carriers.iter().any(|(cid, cintent)| {
                cid.as_str() != canceled && has_matching_intent(cid.as_str(), cintent.as_str())
            });
            if !has_surviving && revoked_set.insert(live_id) {
                revoked_ids.push(live_id.to_owned());
            }
        }
        for (queued, owner) in queued_affected {
            let id = queued.pending_prompt.id.as_str();
            if revoked_set.contains(id) {
                continue;
            }
            if !has_matching_intent(id, owner.intent.as_str()) {
                continue;
            }
            let has_surviving = owner.required_carriers.iter().any(|(cid, cintent)| {
                cid.as_str() != canceled && has_matching_intent(cid.as_str(), cintent.as_str())
            });
            if !has_surviving && revoked_set.insert(id) {
                revoked_ids.push(id.to_owned());
            }
        }
        drop(revoked_set);
        drop(intent_cache);
        drop(queued_by_id);
        for id in &revoked_ids {
            if let Some(wait) = self
                .prompt_deliveries
                .get_mut(id)
                .and_then(|receipt| receipt.wait_resume.as_mut())
            {
                wait.requires_explicit_wake = true;
            }
        }
        revoked_ids
    }

    /// Closes the exact live `row_release` handle for each revoked wait that is
    /// no longer at the runnable FIFO head (e.g. displaced behind a leading
    /// mailbox wake), called only after the cancellation session write commits
    /// so rollback never mutates live handles and an in-flight FIFO-head row
    /// release still allows a concurrent confirming `HumanSend` to join via
    /// `bind_fresh_send` without spawning a competing drain.
    pub(crate) fn close_revoked_wait_releases(&self, revoked_ids: &[String]) {
        let head_id = ordinary_queue_position(self)
            .and_then(|pos| self.queued_prompts.get(pos))
            .map(|row| row.pending_prompt.id.as_str());
        for id in revoked_ids {
            if head_id == Some(id.as_str()) {
                continue;
            }
            if let Some(wait) = self
                .prompt_deliveries
                .get(id)
                .and_then(|receipt| receipt.wait_resume.as_ref())
            {
                wait.close_row_release();
            }
        }
    }

    // Only the failed Workflow claim can carry a prepared handoff over its
    // own generation. Keep the original pause epoch until the final send.
    pub(crate) fn transfer_failed_workflow_handoff(&mut self) {
        let turn = self.active_turn_generation;
        if self.native_wait_before_send(turn)
            && let Some(grant) = self
                .live_prompt_attempts
                .get_mut(&turn)
                .and_then(|live| live.native_before_send.as_mut())
            && grant.stop_generation.wrapping_add(1).max(1) == self.runtime_stop_generation
        {
            grant.stop_generation = self.runtime_stop_generation;
        }
    }

    pub(crate) fn native_handoff_invalidated(&self, turn: u64) -> bool {
        self.live_prompt_attempts
            .get(&turn)
            .and_then(|live| live.native_before_send.as_ref())
            .is_some_and(|grant| {
                !self.native_wait_before_send(turn)
                    || grant.pause_epoch != self.auto_dispatch_pause_epoch
                    || grant.stop_generation != self.runtime_stop_generation
                    || (!grant.carriers.is_empty()
                        && !self.queued_prompts.iter().any(|row| {
                            grant
                                .carriers
                                .get(&row.pending_prompt.id)
                                .is_some_and(|intent| *intent == receipted_prompt_intent(row))
                        }))
            })
    }

    /// A durable federation acknowledgement can settle a receipt without
    /// the provider callback. Never retire another attempt at the same turn.
    pub(crate) fn accept_confirmed_federation_receipt(&mut self, id: &str) {
        if let Some(turn) = self
            .prompt_deliveries
            .get(id)
            .and_then(|d| d.turn_generation)
            && self
                .live_prompt_attempt(turn)
                .is_some_and(|(current, _)| current == id)
        {
            self.live_prompt_attempts.remove_mut(&turn);
        }
        let receipt = self
            .prompt_deliveries
            .get_mut(id)
            .expect("validated executor receipt");
        receipt.disposition = PromptDeliveryDisposition::Accepted;
        receipt.reason = None;
        receipt.entry = None;
        update_delivery_view(self, id);
        self.queued_prompt_durability_holds.remove(id);
        let before = self.queued_prompts.len();
        self.queued_prompts
            .retain(|queued| queued.pending_prompt.id != id);
        if before != self.queued_prompts.len() {
            self.sync_promoted_queue();
        } else {
            prune_settled_overflow(self);
        }
    }

    pub(crate) fn live_prompt_attempt(&self, turn: u64) -> Option<(&str, &PromptDelivery)> {
        let current = self.live_prompt_attempts.get(&turn)?;
        #[cfg(test)]
        TEST_SETTLEMENT_VISITS.with(|count| count.set(count.get() + 1));
        count_receipt_work();
        let delivery = self.prompt_deliveries.get(&current.prompt_id)?;
        (delivery.disposition == PromptDeliveryDisposition::HandingOff
            && delivery.turn_generation == Some(turn)
            && delivery
                .entry
                .as_ref()
                .is_none_or(|entry| entry.pending_prompt.id == current.prompt_id)
            && delivery.attempt == current.attempt
            && delivery.write_ahead == current.write_ahead)
            .then_some((current.prompt_id.as_str(), delivery))
    }
}

/// Exact custody of a promoted receipt across a failed Stop. Ordinary
/// promotion removes the queue row, but retains its entry in the receipt.
/// This snapshot never authorizes a new attempt or changes the receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromotedPromptReceiptOwner {
    pub(crate) prompt_id: String,
    pub(crate) active_turn_generation: u64,
    pub(crate) stop_generation: u64,
    pub(crate) pause_epoch: u64,
    pub(crate) attempt: u32,
    pub(crate) write_ahead: String,
    pub(crate) message_id: String,
    pub(crate) attempt_key: String,
    pub(crate) intent: String,
}

impl PromotedPromptReceiptOwner {
    pub(crate) fn capture(record: &SessionRecord) -> Option<Self> {
        let (prompt_id, delivery) = record.live_prompt_attempt(record.active_turn_generation)?;
        if !delivery.write_ahead_acknowledged {
            return None;
        }
        let entry = delivery.entry.as_ref()?;
        Some(Self {
            prompt_id: prompt_id.to_owned(),
            active_turn_generation: record.active_turn_generation,
            stop_generation: record.runtime_stop_generation,
            pause_epoch: record.auto_dispatch_pause_epoch,
            attempt: delivery.attempt,
            write_ahead: delivery.write_ahead.clone(),
            message_id: delivery.message_id.clone()?,
            attempt_key: delivery.attempt_key.clone()?,
            intent: receipted_prompt_intent(entry),
        })
    }

    pub(crate) fn matches(&self, record: &SessionRecord) -> bool {
        Self::capture(record).as_ref() == Some(self)
    }
}

/// Where the promoted prompt stands against its runtime's prompt-carrying
/// write. `Untracked` (Claude, ACP, and every receipt read back after a
/// restart) gives no proof either way. `Pending` is positive proof that the
/// prompt was never exposed to the runtime, so a failure settles it
/// rejected. `Begun` is set before that write's I/O starts, under the state
/// lock, and from then on the prompt may have escaped: a failure leaves it
/// ambiguous. It only moves forward, and only once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PromptRuntimeWrite {
    #[default]
    Untracked,
    Pending,
    Begun,
}

/// The exact receipted attempt a Codex prompt command carries, from its
/// promotion to its turn/start write: a command that carries none was never
/// receipted. A command that carries one is written only while that exact
/// attempt (prompt and write-ahead nonce, under its turn) is still handing
/// off unwritten; otherwise it fails closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexPromptReceipt {
    pub(crate) prompt_id: String,
    pub(crate) write_ahead: String,
}

/// The one-shot continuation of an explicit Resume that began a receipted
/// head's write-ahead on a paused queue. It is bound to exactly that head
/// (its dispatch and turn generations and its content), that attempt (its
/// write-ahead nonce) and the pause it crossed (the stop generation and pause
/// epoch then): a Stop, a later pause, a Cancel, a replacement or a content
/// edit, or another attempt, ends it. Only the promotion it authorizes
/// consumes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromptDeliveryResume {
    pub(crate) capacity_nonce: Option<String>,
    pub(crate) active_turn_generation: u64,
    pub(crate) promoted_message_index: Option<usize>,
    pub(crate) attempt: u32,
    pub(crate) intent: String,
    pub(crate) write_ahead: String,
    pub(crate) stop_generation: u64,
    pub(crate) pause_epoch: u64,
}

impl PromptDeliveryResume {
    /// The owner the continuation's drain is bound to: exactly the head it
    /// was captured for, never one captured afresh.
    pub(crate) fn owner(&self, prompt_id: &str) -> QueuedTurnOwner {
        QueuedTurnOwner {
            intent: self.intent.clone(),
            stop_generation: self.stop_generation,
            operator_stop_generation: None,
            pause_epoch: self.pause_epoch,
            required_status: None,
            write_ahead: Some(self.write_ahead.clone()),
            promoted_message_index: self.promoted_message_index,
            receipt_resume: Some(self.clone()),
            wait_release: None,
            required_carriers: Default::default(),
            displaced_receipted_wait_owner: None,
            required_queued_prompt: None,
            expected_runtime_config: None,
            required_confirmed_withdrawals: Vec::new(),
            capacity_nonce: self.capacity_nonce.clone(),
            prompt_id: prompt_id.to_owned(),
            active_turn_generation: self.active_turn_generation,
        }
    }
}

/// The content an explicit Resume is bound to: the prompt's own intent (its
/// text, expansion, attachments and source), not the Engram admission state
/// that the release and the admission change on the same head.
pub(crate) fn receipted_prompt_intent(head: &QueuedPromptRecord) -> String {
    #[cfg(test)]
    {
        TEST_RECEIPTED_PROMPT_INTENT_CALLS.with(|count| count.set(count.get() + 1));
        TEST_REVOKE_LAST_WAIT_CARRIER_ACTIVE.with(|active| {
            if active.get() {
                TEST_REVOKE_LAST_WAIT_CARRIER_INTENT_CALLS.with(|count| count.set(count.get() + 1));
            }
        });
    }
    queued_prompt_intent_fingerprint(
        &head.pending_prompt.text,
        head.pending_prompt.expanded_text.as_deref(),
        &head.attachments,
        head.pending_prompt.source.as_ref(),
        head.source,
    )
}

/// Whether the explicit Resume that began the head `prompt_id`'s current
/// attempt still authorizes crossing the pause for it: the same head, content
/// and attempt, and no Stop or pause since.
pub(crate) fn prompt_delivery_resume_holds(record: &SessionRecord, prompt_id: &str) -> bool {
    let Some(delivery) = record.prompt_deliveries.get(prompt_id) else {
        return false;
    };
    let Some(resume) = delivery.resume.as_ref() else {
        return false;
    };
    // This attempt already owns its entry. A promoted Pending entry becomes
    // HandingOff when its own write-ahead begins, so reselecting only proven
    // unsent Pending entries here would revoke the continuation itself.
    let Some(head) = record
        .queued_prompts
        .iter()
        .find(|head| head.pending_prompt.id == prompt_id)
    else {
        return false;
    };
    head.promotion_disposition_known
        && !head.engram_ordinary_handoff
        && head.promoted_message_index == resume.promoted_message_index
        && delivery.disposition == PromptDeliveryDisposition::HandingOff
        && delivery.turn_generation.is_none()
        && !delivery.federation_handoff_started
        && delivery.runtime_write == PromptRuntimeWrite::Untracked
        && delivery.attempt == resume.attempt
        && delivery.write_ahead == resume.write_ahead
        && record.active_turn_generation == resume.active_turn_generation
        && record.runtime_stop_generation == resume.stop_generation
        && record.auto_dispatch_pause_epoch == resume.pause_epoch
        && resume
            .capacity_nonce
            .as_deref()
            .is_none_or(|nonce| provider_capacity_resume_owned(record, nonce))
        && !record.runtime_stop_in_progress
        && receipted_prompt_intent(head) == resume.intent
}

/// What an explicit Resume accepted, under its first lock, of a receipted
/// head: exactly that head and content, and the Stop and pause it crossed.
/// Its write-ahead begins only while that original identity still holds.
pub(crate) struct ReceiptedResumeIdentity {
    pub(crate) prompt_id: String,
    pub(crate) intent: String,
    pub(crate) stop_generation: u64,
    pub(crate) pause_epoch: u64,
}

/// The identity a Resume accepts for its receipted head, if the head keeps a
/// receipt and is the one this Resume may start (no owner, or a matching one).
pub(crate) fn receipted_resume_identity(
    record: &SessionRecord,
    owner: Option<&QueuedTurnOwner>,
) -> Option<ReceiptedResumeIdentity> {
    if owner.is_some_and(|owner| !owner.matches(record)) {
        return None;
    }
    let head = record
        .queued_prompts
        .get(ordinary_queue_position(record)?)?;
    record
        .prompt_deliveries
        .contains_key(&head.pending_prompt.id)
        .then(|| ReceiptedResumeIdentity {
            prompt_id: head.pending_prompt.id.clone(),
            intent: receipted_prompt_intent(head),
            stop_generation: record.runtime_stop_generation,
            pause_epoch: record.auto_dispatch_pause_epoch,
        })
}

/// What an explicit Resume of a paused queue does with its head's receipt.
pub(crate) enum ReceiptedResume {
    /// The head keeps no receipt (or another rule decides it): the Resume
    /// goes on as for any head.
    NotReceipted,
    /// This Resume began the head's write-ahead, or one it began is still in
    /// flight: the head is sent once that record is durable, while this
    /// Resume still holds. The pause stays until then.
    Preparing,
    /// The head's hand-off is held by an attempt this Resume did not begin.
    Refused(String),
}

/// Delivery status as clients see it. An ambiguous historical row may have
/// no tracked attempt; this view creates no receipt, nonce or send authority.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptDeliveryView {
    pub(crate) prompt_id: String,
    pub(crate) disposition: PromptDeliveryDisposition,
    pub(crate) attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

/// Observation of a channel send, not a delivery receipt or runtime ACK.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderHandoffView {
    pub(crate) prompt_id: String,
    pub(crate) at: String,
    pub(crate) session_id: String,
    /// The session's project record at enqueue, not a repository/store name.
    pub(crate) project_id: Option<String>,
    pub(crate) source: QueuedPromptSource,
    pub(crate) outcome: ProviderHandoffOutcome,
    pub(crate) attempt: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProviderHandoffOutcome {
    Enqueued,
    EnqueueFailed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderHandoffHistoryView {
    pub(crate) observed_since: String,
    retention_limit: usize,
    pub(crate) dropped: u64,
    pub(crate) truncated: bool,
}

/// Presentation identity captured before the queue head can be removed.
/// It grants nothing and is never consulted by the dispatch/receipt gates.
#[derive(Clone)]
pub(crate) struct ProviderHandoffPrompt {
    pub(crate) prompt_id: String,
    pub(crate) source: QueuedPromptSource,
    pub(crate) turn_generation: u64,
}

/// Bounded process-local history beside the existing delivery owner. It is
/// never saved, restored, retried, or used to decide whether to send a prompt.
#[derive(Clone)]
pub(crate) struct ProviderHandoffObservations {
    pub(crate) prepared: Option<ProviderHandoffPrompt>,
    pub(crate) rows: VecDeque<ProviderHandoffView>,
    pub(crate) observed_since: String,
    pub(crate) dropped: u64,
}

pub(crate) const PROVIDER_HANDOFF_OBSERVATION_LIMIT: usize = 256;

impl Default for ProviderHandoffObservations {
    fn default() -> Self {
        Self {
            prepared: None,
            rows: VecDeque::new(),
            observed_since: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            dropped: 0,
        }
    }
}

impl ProviderHandoffObservations {
    pub(crate) fn history(&self) -> ProviderHandoffHistoryView {
        ProviderHandoffHistoryView {
            observed_since: self.observed_since.clone(),
            retention_limit: PROVIDER_HANDOFF_OBSERVATION_LIMIT,
            dropped: self.dropped,
            truncated: self.dropped != 0,
        }
    }
}

/// Called only after the real send has returned, under its existing lock.
/// A bounded append does no projection, persistence, retry or receipt work.
pub(crate) fn observe_provider_handoff(
    record: &mut SessionRecord,
    turn_generation: u64,
    enqueued: bool,
) {
    if enqueued
        && record.native_wait_before_send(turn_generation)
        && let Some(live) = record.live_prompt_attempts.get_mut(&turn_generation)
    {
        live.native_before_send = None;
    }
    let observations = &mut record.provider_handoff_observations;
    if !observations
        .prepared
        .as_ref()
        .is_some_and(|p| p.turn_generation == turn_generation)
    {
        return;
    }
    let prompt = observations
        .prepared
        .take()
        .expect("matching observation identity");
    if observations.rows.len() == PROVIDER_HANDOFF_OBSERVATION_LIMIT {
        observations.rows.pop_front();
        observations.dropped = observations.dropped.saturating_add(1);
    }
    observations.rows.push_back(ProviderHandoffView {
        prompt_id: prompt.prompt_id,
        at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        session_id: record.session.id.clone(),
        project_id: record.session.project_id.clone(),
        source: prompt.source,
        outcome: if enqueued {
            ProviderHandoffOutcome::Enqueued
        } else {
            ProviderHandoffOutcome::EnqueueFailed
        },
        attempt: turn_generation,
    });
}

/// What a runtime event or a hand-off result says about a delivery.
#[derive(Clone, Debug)]
pub(crate) enum PromptDeliveryOutcome {
    Accepted,
    Rejected(String),
    Ambiguous(String),
}

pub(crate) fn next_prompt_delivery_sequence(record: &mut SessionRecord) -> u64 {
    record.last_delivery_sequence = record.last_delivery_sequence.saturating_add(1);
    record.last_delivery_sequence
}

/// Enqueues a held orchestrator prompt that also keeps a delivery receipt,
/// and returns the hold's nonce. The caller commits, then asks for the
/// durability acknowledgement with `request_queued_prompt_durability`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn queue_receipted_orchestrator_prompt_on_record(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    attachments: Vec<PromptImageAttachment>,
) -> String {
    let prompt_id = pending_prompt.id.clone();
    let nonce = queue_durable_orchestrator_prompt_on_record(record, pending_prompt, attachments);
    insert_pending_receipt(record, prompt_id.clone());
    update_delivery_view(record, &prompt_id);
    nonce
}

// A new native wait is an append, never an edit or removal. Update only
// its two public entries, ahead of any synthetic unreceipted history.
pub(super) fn append_wait_prompt(record: &mut SessionRecord, prompt: PendingPrompt) {
    let id = prompt.id.clone();
    record.session.pending_prompts.push(prompt.clone());
    super::queued_prompt_durability::append_held_prompt(record, prompt, Vec::new());
    insert_pending_receipt(record, id.clone());
    update_delivery_view(record, &id);
}

fn insert_pending_receipt(record: &mut SessionRecord, prompt_id: String) {
    let sequence = next_prompt_delivery_sequence(record);
    record.prompt_deliveries.insert_mut(
        prompt_id,
        PromptDelivery {
            wait_resume: None,
            remote_prompt: None,
            federation_operation: None,
            federation_handoff_started: false,
            disposition: PromptDeliveryDisposition::Pending,
            attempt: 0,
            write_ahead: Uuid::new_v4().to_string(),
            sequence,
            message_id: None,
            turn_generation: None,
            attempt_key: None,
            reason: None,
            entry: None,
            write_ahead_acknowledged: false,
            resume: None,
            runtime_write: PromptRuntimeWrite::Untracked,
        },
    );
}

/// Why a receipt-less history row is shown, and kept, as an ambiguous delivery.
pub(crate) const UNRECEIPTED_HISTORY_REASON: &str = "Earlier provider delivery could not be established; this historical queue entry will not be replayed";

/// Before a queued row leaves the queue, keeps its delivery history: a
/// receipt-less history row has only the ambiguous view its queue entry
/// projects, so it gets a durable ambiguous receipt carrying the same reason.
/// Returns whether the row is delivery history (settled or receipt-less), so
/// a caller removing it claims nothing about whether it was sent.
pub(crate) fn keep_delivery_history_of_removed_row(
    record: &mut SessionRecord,
    prompt_id: &str,
) -> bool {
    let Some(queued) = record
        .queued_prompts
        .iter()
        .find(|queued| queued.pending_prompt.id == prompt_id)
    else {
        return false;
    };
    if let Some(delivery) = record.prompt_deliveries.get(prompt_id) {
        return delivery.disposition.is_settled();
    }
    if !unreceipted_queued_prompt_is_history(queued) {
        return false;
    }
    let sequence = next_prompt_delivery_sequence(record);
    record.prompt_deliveries.insert_mut(
        prompt_id.to_owned(),
        PromptDelivery {
            wait_resume: None,
            remote_prompt: None,
            federation_operation: None,
            federation_handoff_started: false,
            disposition: PromptDeliveryDisposition::Ambiguous,
            attempt: 0,
            write_ahead: Uuid::new_v4().to_string(),
            sequence,
            message_id: None,
            turn_generation: None,
            attempt_key: None,
            reason: Some(UNRECEIPTED_HISTORY_REASON.to_owned()),
            entry: None,
            write_ahead_acknowledged: false,
            resume: None,
            runtime_write: PromptRuntimeWrite::Untracked,
        },
    );
    // A subsequent turn can settle before any full queue refresh. Count
    // this receipt in eviction order as soon as it replaces the history row.
    update_delivery_view(record, prompt_id);
    true
}

/// Whether a queued row with no receipt is kept only as history: its stored
/// record gives no proof that it was never handed off, so clients see it as
/// an ambiguous delivery and it is never replayed.
fn unreceipted_queued_prompt_is_history(queued: &QueuedPromptRecord) -> bool {
    !queued.promotion_disposition_known
        || queued.engram_ordinary_handoff
        || queued.promoted_message_index.is_some()
}

/// Whether a queued row is settled delivery history that never runs again:
/// its receipt is settled (accepted, rejected or ambiguous), or it has no
/// receipt and is kept only as history. A pending row or an in-flight
/// hand-off still counts as queued work.
fn queued_prompt_is_delivery_history(record: &SessionRecord, queued: &QueuedPromptRecord) -> bool {
    match record.prompt_deliveries.get(&queued.pending_prompt.id) {
        Some(delivery) => delivery.disposition.is_settled(),
        None => unreceipted_queued_prompt_is_history(queued),
    }
}

/// Whether the session has queued work that is not settled delivery history.
pub(crate) fn session_has_runnable_queued_prompt(record: &SessionRecord) -> bool {
    record
        .queued_prompts
        .iter()
        .any(|queued| !queued_prompt_is_delivery_history(record, queued))
}

/// Refreshes the receipts clients see on the session.
pub(crate) fn sync_prompt_delivery_view(record: &mut SessionRecord) {
    let mut views = super::PromptDeliveryViews::default();
    let mut waits = super::wait_delivery::WaitIndex::default();
    waits.refusal = record.wait_prompt_ids.refusal.take();
    for (id, delivery) in &record.prompt_deliveries {
        count_receipt_work();
        crate::session_waits::count_lookup_visit();
        record.last_delivery_sequence = record.last_delivery_sequence.max(delivery.sequence);
        views.update(id, delivery);
        waits.observe(id, delivery);
    }
    record.wait_prompt_ids = waits;
    record.session.prompt_deliveries = views;
    record.sync_queue_history();
}

impl SessionRecord {
    // Only queue-derived rows depend on position. Keep the tracked views,
    // including actual uncertain deliveries, even when the queue is empty.
    pub(super) fn sync_queue_history(&mut self) {
        let views = &mut self.session.prompt_deliveries;
        views.clear_queue_history();
        for (position, queued) in self.queued_prompts.iter().enumerate() {
            if unreceipted_queued_prompt_is_history(queued) {
                let id = &queued.pending_prompt.id;
                views.queue_history(position, id, self.prompt_deliveries.contains_key(id));
            }
        }
    }

    // Roll back one known receipt and its indexes. The caller synchronizes
    // the queue layout after restoring or removing the corresponding rows.
    pub(crate) fn discard_prompt_receipt(&mut self, id: &str) {
        if let Some(delivery) = self.prompt_deliveries.get(id) {
            self.session
                .prompt_deliveries
                .remove_receipt(id, delivery.sequence);
            self.wait_prompt_ids.remove(id, delivery);
            self.prompt_deliveries.remove_mut(id);
        }
        self.engram.non_requeueable_named_root_receipts.remove(id);
    }

    // The caller knows which rows left the queue. A promoted or settled
    // receipt still owns its outcome even after the row itself disappears.
    pub(crate) fn sync_removed_queue(&mut self, removed: impl IntoIterator<Item = String>) {
        if !self.is_local_session() {
            return;
        }
        for id in removed {
            count_receipt_work();
            if self
                .prompt_deliveries
                .get(&id)
                .is_none_or(discardable_after_removal)
            {
                self.discard_prompt_receipt(&id);
            }
        }
        self.sync_promoted_queue();
    }

    // Inserting or moving live rows can shift the position of history rows
    // without changing any receipt.
    pub(crate) fn sync_queue_layout(&mut self) {
        sync_queue_metadata(self);
        self.sync_queue_history();
    }

    // Promotion changed one known row. Its receipt, if any, has already
    // been updated and follows the turn even after the row leaves the queue.
    pub(crate) fn sync_promoted_queue(&mut self) {
        self.sync_queue_layout();
        prune_settled_overflow(self);
    }
}

fn discardable_after_removal(delivery: &PromptDelivery) -> bool {
    delivery.remote_prompt.is_none()
        && delivery.federation_operation.is_none()
        && delivery.turn_generation.is_none()
        && !delivery.disposition.is_settled()
}

/// Drops the receipts of prompts that left the queue before any hand-off
/// (Stop, Cancel, removal: nothing reached a runtime), and the oldest settled
/// receipts beyond the limit. Rebuild only when restoring a complete queue.
pub(crate) fn prune_prompt_deliveries(record: &mut SessionRecord) {
    if record.prompt_deliveries.is_empty() && record.session.prompt_deliveries.is_empty() {
        sync_prompt_delivery_view(record);
        return;
    }
    let queued = &record.queued_prompts;
    let removed = record
        .prompt_deliveries
        .iter()
        .filter(|(prompt_id, delivery)| {
            count_receipt_work();
            discardable_after_removal(delivery)
                && !queued
                    .iter()
                    .any(|entry| entry.pending_prompt.id == **prompt_id)
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    for id in removed {
        record.prompt_deliveries.remove_mut(&id);
    }
    record
        .engram
        .non_requeueable_named_root_receipts
        .retain(|prompt_id| record.prompt_deliveries.contains_key(prompt_id));
    sync_prompt_delivery_view(record);
    prune_settled_overflow(record);
}

// A transition of one known receipt leaves all other views and milestones
// intact. The sequence is stable throughout the attempt.
pub(super) fn update_delivery_view(record: &mut SessionRecord, id: &str) {
    count_receipt_work();
    let delivery = &record.prompt_deliveries[id];
    record.session.prompt_deliveries.update(id, delivery);
    record.wait_prompt_ids.observe(id, delivery);
}

fn prune_settled_overflow(record: &mut SessionRecord) {
    while let Some(id) = record.session.prompt_deliveries.pop_excess() {
        count_receipt_work();
        if let Some(delivery) = record.prompt_deliveries.get(&id) {
            record.wait_prompt_ids.remove(&id, delivery);
            record.prompt_deliveries.remove_mut(&id);
        }
        record
            .engram
            .non_requeueable_named_root_receipts
            .remove(&id);
    }
}

/// Restart settlement of a session's receipts, read back from its row. A
/// hand-off that was begun and not accepted is ambiguous: its entry, if
/// still queued, leaves the queue so that it is never replayed. Everything
/// else keeps its disposition.
pub(crate) fn settle_prompt_deliveries_after_load(record: &mut SessionRecord) {
    if record.prompt_deliveries.is_empty() {
        return;
    }
    let mut ambiguous = Vec::new();
    let interrupted = record
        .prompt_deliveries
        .iter()
        .filter(|(_, d)| {
            d.write_ahead_acknowledged || d.disposition == PromptDeliveryDisposition::HandingOff
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    for prompt_id in interrupted {
        let delivery = record
            .prompt_deliveries
            .get_mut(&prompt_id)
            .expect("identified restart receipt");
        delivery.write_ahead_acknowledged = false;
        if delivery.disposition == PromptDeliveryDisposition::HandingOff {
            delivery.disposition = PromptDeliveryDisposition::Ambiguous;
            delivery.reason = Some(
                "TermAl restarted during the hand-off: whether the runtime received the prompt is unknown, so it is never sent again".to_owned(),
            );
            delivery.entry = None;
            ambiguous.push(prompt_id);
        }
    }
    for prompt_id in &ambiguous {
        if let Some(continuation) = record.engram.named_root_continuations.get(prompt_id)
            && continuation.kind == EngramNamedRootContinuationKind::SettleSighting
        {
            let key = continuation.settled_key();
            if !record
                .engram
                .settled_named_root_continuations
                .contains(&key)
            {
                record.engram.settled_named_root_continuations.push(key);
            }
        }
    }
    if record
        .queued_prompts
        .iter()
        .any(|queued| ambiguous.contains(&queued.pending_prompt.id))
    {
        record
            .queued_prompts
            .retain(|queued| !ambiguous.contains(&queued.pending_prompt.id));
        sync_pending_prompts(record);
    }
    sync_prompt_delivery_view(record);
}

/// Takes an ambiguous receipted entry out of the queue, recording a begin
/// its Engram intent may own, as the restart settlement does
/// (`settle_prompt_deliveries_after_load`).
pub(crate) fn retire_queued_prompt(record: &mut SessionRecord, prompt_id: &str) {
    record
        .queued_prompts
        .retain(|queued| queued.pending_prompt.id != prompt_id);
    update_delivery_view(record, prompt_id);
    record.sync_removed_queue([prompt_id.to_owned()]);
}

/// What `note_prompt_delivery_outcome` records, on the record itself, for a
/// caller that commits in its own transaction: the session's handing-off
/// delivery promoted under `turn_generation` takes `outcome`, once. A
/// rejection, the positive proof that nothing was sent, of an entry that is
/// still queued (an admission that kept its head queued) returns it to
/// pending, with a fresh nonce and no Resume. An ambiguity stays ambiguous
/// even then, since queue membership does not prove that nothing was sent:
/// its entry leaves the queue in this same write, as a restart retires one,
/// so no drain, Resume or reload ever sends it again. Returns the prompt id
/// that moved, if any.
pub(crate) fn apply_prompt_delivery_outcome(
    record: &mut SessionRecord,
    turn_generation: u64,
    outcome: PromptDeliveryOutcome,
) -> Option<String> {
    apply_prompt_delivery_outcome_for_prompt(record, turn_generation, outcome, None)
}

fn apply_prompt_delivery_outcome_for_prompt(
    record: &mut SessionRecord,
    turn_generation: u64,
    outcome: PromptDeliveryOutcome,
    exact_prompt: Option<&str>,
) -> Option<String> {
    let (id, _) = record.live_prompt_attempt(turn_generation)?;
    if exact_prompt.is_some_and(|exact| id != exact) {
        return None;
    }
    let prompt_id = id.to_owned();
    record.live_prompt_attempts.remove_mut(&turn_generation);
    let still_queued = record
        .queued_prompts
        .iter()
        .any(|queued| queued.pending_prompt.id == prompt_id);
    let delivery = record
        .prompt_deliveries
        .get_mut(&prompt_id)
        .expect("the delivery was just found");
    // A failure that cannot say what reached the runtime is ambiguous, unless
    // the prompt's one prompt-carrying write had positively not begun: then
    // nothing was exposed to the runtime, and the attempt is rejected. Once
    // that write has begun, the writer is never admitted again for it.
    let outcome = match outcome {
        PromptDeliveryOutcome::Ambiguous(reason)
            if delivery.runtime_write == PromptRuntimeWrite::Pending =>
        {
            PromptDeliveryOutcome::Rejected(format!(
                "{reason}; the prompt was never written to the runtime"
            ))
        }
        outcome => outcome,
    };
    match outcome {
        PromptDeliveryOutcome::Accepted => {
            delivery.disposition = PromptDeliveryDisposition::Accepted;
            delivery.reason = None;
            delivery.entry = None;
        }
        // A rejection proves nothing was sent: an entry still queued (an
        // admission keeps its head queued until the hand-off) returns to
        // pending rather than blocking the queue.
        PromptDeliveryOutcome::Rejected(reason) if still_queued => {
            delivery.disposition = PromptDeliveryDisposition::Pending;
            delivery.turn_generation = None;
            delivery.write_ahead = Uuid::new_v4().to_string();
            delivery.federation_handoff_started = false;
            delivery.write_ahead_acknowledged = false;
            delivery.resume = None;
            delivery.entry = None;
            delivery.reason = Some(reason);
        }
        PromptDeliveryOutcome::Rejected(reason) => {
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.reason = Some(reason);
            if delivery.wait_resume.is_some() && turn_generation == record.active_turn_generation {
                record.wait_prompt_ids.refusal = Some(super::wait_delivery::RefusedAttempt {
                    prompt_id: prompt_id.clone(),
                    turn: turn_generation,
                    write_ahead: delivery.write_ahead.clone(),
                });
            }
            if record
                .engram
                .non_requeueable_named_root_receipts
                .contains(&prompt_id)
            {
                delivery.entry = None;
            }
        }
        PromptDeliveryOutcome::Ambiguous(reason) => {
            delivery.disposition = PromptDeliveryDisposition::Ambiguous;
            delivery.reason = Some(reason);
            delivery.resume = None;
            delivery.entry = None;
            if still_queued {
                if let Some(continuation) = record.engram.named_root_continuations.get(&prompt_id)
                    && continuation.kind == EngramNamedRootContinuationKind::SettleSighting
                {
                    let key = continuation.settled_key();
                    if !record
                        .engram
                        .settled_named_root_continuations
                        .contains(&key)
                    {
                        record.engram.settled_named_root_continuations.push(key);
                    }
                }
                retire_queued_prompt(record, &prompt_id);
                return Some(prompt_id);
            }
        }
    }
    // The queue layout is unchanged. Only this receipt moved.
    update_delivery_view(record, &prompt_id);
    prune_settled_overflow(record);
    Some(prompt_id)
}

/// Whether the session's receipt of `prompt_id` is still the exact unsent
/// attempt written ahead under `write_ahead`: handing off, acknowledged,
/// never promoted, and its entry still queued. Only such an attempt returns
/// to pending; a promoted, settled, superseded or removed one is left to its
/// own path, and nothing is queued again for it.
fn unsent_attempt_matches(record: &SessionRecord, prompt_id: &str, write_ahead: &str) -> bool {
    record
        .prompt_deliveries
        .get(prompt_id)
        .is_some_and(|delivery| {
            delivery.write_ahead == write_ahead
                && delivery.disposition == PromptDeliveryDisposition::HandingOff
                && delivery.write_ahead_acknowledged
                && delivery.turn_generation.is_none()
        })
        && record
            .queued_prompts
            .iter()
            .any(|queued| queued.pending_prompt.id == prompt_id)
}

/// Settles, at a runtime's retirement, the attempt of `ending_turn` that the
/// retired runtime had not acknowledged. Call after the retirement took the
/// provably unsent deferred carriers (`discard_deferred_stop_callbacks`), in
/// the same write, with the turn captured from the exact runtime that ended:
/// an exact native attempt still waiting at the provider boundary was
/// never sent. Otherwise preserve uncertainty unless the runtime write
/// itself proves non-delivery (`apply_prompt_delivery_outcome`).
/// Accepted, settled and other turns' receipts are untouched. Returns
/// whether a receipt was settled.
pub(crate) fn settle_retired_runtime_attempt(record: &mut SessionRecord, ending_turn: u64) -> bool {
    // A discarded deferred dispatch has already settled and removed its
    // live slot. Only an independently surviving non-enqueue proof counts.
    let outcome = if ending_turn == record.active_turn_generation
        && record.native_wait_before_send(ending_turn)
    {
        PromptDeliveryOutcome::Rejected("the runtime was retired before provider handoff".into())
    } else {
        PromptDeliveryOutcome::Ambiguous(
            "the runtime was retired before it acknowledged the prompt; whether it received it is unknown, so it is never sent again"
                .to_owned(),
        )
    };
    apply_prompt_delivery_outcome(record, ending_turn, outcome).is_some()
}

/// The queue head, when it is a receipted prompt whose hand-off has not
/// begun: a promotion refuses it, and its caller wakes the ordinary drain
/// after its own commit (`wake_receipted_head_after_commit`).
pub(crate) fn receipted_head_awaiting_write_ahead(record: &SessionRecord) -> Option<String> {
    let head = record
        .queued_prompts
        .get(ordinary_queue_position(record)?)?;
    let delivery = record.prompt_deliveries.get(&head.pending_prompt.id)?;
    (delivery.disposition == PromptDeliveryDisposition::Pending)
        .then(|| head.pending_prompt.id.clone())
}

/// The reason a removed, never handed-off head's receipt records.
pub(crate) const QUEUE_REMOVAL_UNSENT_REASON: &str =
    "the prompt left the queue before it reached the runtime; it was not sent";

/// The queue head promoted for its hand-off, as a removal captures it before
/// it changes the queue: its prompt and its attempt's turn.
pub(crate) fn handing_off_head(record: &SessionRecord) -> Option<(String, u64)> {
    record.queued_prompts.iter().find_map(|queued| {
        let delivery = record.prompt_deliveries.get(&queued.pending_prompt.id)?;
        (delivery.disposition == PromptDeliveryDisposition::HandingOff
            && delivery.turn_generation == Some(record.active_turn_generation))
        .then(|| {
            (
                queued.pending_prompt.id.clone(),
                record.active_turn_generation,
            )
        })
    })
}

/// Settles the receipt of a head that `handing_off_head` captured before a
/// removal, once that removal has taken it out of the queue: an admission
/// keeps its head queued until the hand-off, so a head removed while still
/// queued was never sent, and its receipt turns terminal in the removal's own
/// write. A head the removal kept stays as it is. Returns whether a receipt
/// was settled.
pub(crate) fn settle_removed_handing_off_head(
    record: &mut SessionRecord,
    head: Option<(String, u64)>,
    reason: &str,
) -> bool {
    let Some((prompt_id, turn_generation)) = head else {
        return false;
    };
    if record
        .queued_prompts
        .iter()
        .any(|queued| queued.pending_prompt.id == prompt_id)
    {
        return false;
    }
    apply_prompt_delivery_outcome_for_prompt(
        record,
        turn_generation,
        PromptDeliveryOutcome::Rejected(reason.to_owned()),
        Some(&prompt_id),
    )
    .is_some()
}

/// Discards a session's deferred Stop callbacks, as a path that ends them
/// without replay does. A deferred Engram hand-off is the only carrier of its
/// attempt's prepared dispatch: taking that dispatch out under the carrier's
/// own mutex proves no other path took it for a hand-off, so the attempt was
/// never sent, and its receipt is settled in this same write (pending while
/// its retained head is still queued, otherwise rejected). A carrier already
/// emptied belongs to the path that took it, which keeps that receipt's own
/// course. Returns whether any receipt was settled.
pub(crate) fn discard_deferred_stop_callbacks(record: &mut SessionRecord) -> bool {
    let callbacks = std::mem::take(&mut record.deferred_stop_callbacks);
    let mut settled = false;
    for callback in callbacks {
        let DeferredStopCallback::TurnHandoff {
            active_turn_generation,
            dispatch,
        } = callback
        else {
            continue;
        };
        let taken = dispatch
            .0
            .lock()
            .expect("deferred handoff mutex poisoned")
            .take();
        if taken.is_some() {
            record
                .in_flight_boot_workflow_retries
                .remove(&active_turn_generation);
            if matches!(
                record.boot_leading_mailbox_retry,
                crate::turn::BootLeadingMailboxRetryState::Reserved {
                    turn_generation,
                    ..
                } if turn_generation == active_turn_generation
            ) {
                record.boot_leading_mailbox_retry =
                    crate::turn::BootLeadingMailboxRetryState::Unused;
            }
            settled |= apply_prompt_delivery_outcome(
                record,
                active_turn_generation,
                PromptDeliveryOutcome::Rejected(
                    "the deferred hand-off was discarded before it reached the runtime; the prompt was not sent"
                        .to_owned(),
                ),
            )
            .is_some();
        }
    }
    settled
}

/// The runtime's identity for a promoted attempt.
fn prompt_delivery_attempt_key(dispatch: &TurnDispatch, attempt: u32) -> String {
    match dispatch {
        TurnDispatch::PersistentClaude { command, .. } => command.replay_generation.clone(),
        _ => format!(
            "{}:{}:{attempt}",
            dispatch.session_id(),
            dispatch.active_turn_generation()
        ),
    }
}

/// The command uuid a top-level Claude `command_lifecycle` frame reports
/// as `queued` or `started`: Claude received that command.
pub(crate) fn claude_lifecycle_receipt_uuid(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("command_lifecycle")
        || !claude_frame_is_top_level(message)
        || !matches!(
            message.get("state").and_then(Value::as_str),
            Some("queued" | "started")
        )
    {
        return None;
    }
    message.get("command_uuid").and_then(Value::as_str)
}

/// Marks the receipted entry being promoted: its write-ahead hand-off record
/// now names the turn, the transcript message and the runtime's attempt key.
/// A Codex command carries that exact attempt from here to its turn/start
/// write, and the attempt is known unwritten until that write begins.
pub(crate) fn mark_prompt_delivery_promoted(
    record: &mut SessionRecord,
    queued: &QueuedPromptRecord,
    dispatch: &mut TurnDispatch,
    message_id: &str,
    server_instance_id: &str,
) {
    let active_turn_generation = dispatch.active_turn_generation();
    let Some(delivery) = record.prompt_deliveries.get_mut(&queued.pending_prompt.id) else {
        return;
    };
    if let Some(wait) = &mut delivery.wait_resume {
        wait.restored_attempt = None;
        wait.requires_explicit_wake = false;
    }
    delivery.turn_generation = Some(active_turn_generation);
    delivery.message_id = Some(message_id.to_owned());
    delivery.attempt_key = Some(prompt_delivery_attempt_key(dispatch, delivery.attempt));
    delivery.entry = Some(queued.clone());
    if let Some(operation) = &delivery.federation_operation {
        dispatch.set_federation_handoff(FederationExecutorHandoffIdentity {
            operation: operation.clone(),
            prompt_id: queued.pending_prompt.id.clone(),
            write_ahead: delivery.write_ahead.clone(),
            server_instance_id: server_instance_id.to_owned(),
        });
    }
    if let TurnDispatch::PersistentCodex { command, .. } = dispatch {
        delivery.runtime_write = PromptRuntimeWrite::Pending;
        command.delivery_receipt = Some(CodexPromptReceipt {
            prompt_id: queued.pending_prompt.id.clone(),
            write_ahead: delivery.write_ahead.clone(),
        });
    }
    record.track_promoted_prompt(&queued.pending_prompt.id);
    update_delivery_view(record, &queued.pending_prompt.id);
}

#[cfg_attr(not(test), allow(dead_code))]
impl AppState {
    /// The gate a receipted queue head passes before promotion. True when it
    /// is not receipted, or when its write-ahead hand-off record has been
    /// acknowledged durable and, on a paused queue, the explicit Resume that
    /// began that attempt still holds (`prompt_delivery_resume_holds`). On a
    /// queue that is not paused it otherwise starts a write-ahead (or waits
    /// for the one in flight) and holds the queue; the acknowledgement
    /// dispatches it. A paused queue's head begins its write-ahead only from
    /// an explicit Resume (`resume_receipted_head`), never from another
    /// drain. With `promote`, this is the promotion's own gate, in the same
    /// critical section as the promotion: it consumes the Resume it relies
    /// on, and it never begins a write-ahead, since its caller's transaction
    /// owns that section's commit. A pending head refuses the promotion
    /// there; the caller wakes the ordinary drain once its own commit
    /// succeeded (`wake_receipted_head_after_commit`), and that drain begins
    /// the write-ahead. Call with the state lock held.
    pub(crate) fn prompt_delivery_gate_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
        promote: bool,
    ) -> bool {
        self.prompt_delivery_gate_for_owner_locked(inner, index, prompt_id, promote, None)
    }

    pub(crate) fn prompt_delivery_gate_for_owner_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
        promote: bool,
        activation: Option<&QueuedTurnOwner>,
    ) -> bool {
        if self.host_is_shutting_down() {
            return false;
        }
        // Ordinary prompts pass without touching the record.
        if !inner.sessions[index]
            .prompt_deliveries
            .contains_key(prompt_id)
        {
            return true;
        }
        let record = &inner.sessions[index];
        if !restored_wait_allows_dispatch(record, prompt_id) {
            return false;
        }
        let receipt = &record.prompt_deliveries[prompt_id];
        if activation.is_some_and(|owner| owner.wait_release.is_some() && !owner.matches(record)) {
            return false;
        }
        let pending_wait = receipt
            .wait_resume
            .as_deref()
            .filter(|_| receipt.disposition == PromptDeliveryDisposition::Pending);
        let independent = pending_wait.and_then(|wait| wait.independent_row_release(record));
        let activation = independent.as_ref().or(activation);
        if pending_wait.is_some_and(|wait| wait.requires_explicit_wake)
            && independent.is_none()
            && !activation.is_some_and(|owner| {
                if owner.prompt_id != prompt_id || !owner.matches(record) {
                    return false;
                }
                let grant = if owner.wait_release.is_some() {
                    receipt
                        .wait_resume
                        .as_ref()
                        .and_then(|w| w.attempt_activation.as_deref())
                } else {
                    Some(owner)
                };
                grant.is_some_and(|grant| {
                    record.queued_prompts.iter().any(|row| {
                        row.source == QueuedPromptSource::Human
                            && grant
                                .required_carriers
                                .get(&row.pending_prompt.id)
                                .is_some_and(|intent| *intent == receipted_prompt_intent(row))
                    })
                })
            })
        {
            // A revoked wait needs a live confirmed Send or the explicit
            // Resume bound to this row proof. A bare ACK never suffices.
            return false;
        }
        // Recheck even on a competing drain after the ACK. An outstanding
        // attempt cannot borrow a different Send's authority to promote.
        if receipt.disposition == PromptDeliveryDisposition::HandingOff
            && let Some(wait) = receipt.wait_resume.as_ref()
            && let Some(owner) = &wait.attempt_activation
            && (!owner.matches(record)
                || record
                    .queued_prompt_durability_holds
                    .get(prompt_id)
                    .is_none_or(|hold| {
                        !hold.acknowledged
                            || hold.wait_key.as_ref() != Some(&wait.key)
                            || wait
                                .attempt_origin
                                .as_ref()
                                .is_none_or(|origin| origin.row_nonce != hold.nonce)
                    }))
        {
            return false;
        }
        if super::workflow_waits::hold(inner, index, prompt_id, promote, activation) {
            return false;
        }
        let record = &inner.sessions[index];
        let paused = record.orchestrator_auto_dispatch_blocked;
        let resume_holds =
            paused && prompt_delivery_resume_holds(&inner.sessions[index], prompt_id);
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let Some(delivery) = record.prompt_deliveries.get_mut(prompt_id) else {
            return true;
        };
        // The receipt association alone grants no scheduling authority.
        // Delivery integration must replace this hold with the current
        // permission/native-identity cut before mounting the remote path.
        if delivery.remote_prompt.is_some() {
            return false;
        }
        match delivery.disposition {
            PromptDeliveryDisposition::HandingOff => {
                if !delivery.write_ahead_acknowledged
                    || (paused && !resume_holds)
                    || delivery
                        .wait_resume
                        .as_ref()
                        .is_some_and(|wait| wait.stop_generation != record.runtime_stop_generation)
                {
                    return false;
                }
                if promote {
                    delivery.resume = None;
                }
                return true;
            }
            PromptDeliveryDisposition::Pending if paused || promote => return false,
            PromptDeliveryDisposition::Pending => {}
            // A settled delivery is never handed off again.
            PromptDeliveryDisposition::Accepted
            | PromptDeliveryDisposition::Rejected
            | PromptDeliveryDisposition::Ambiguous => return false,
        }
        // The row callback is only a reference to a grant. Resolve it
        // before changing either nonce, under the lock starting the write.
        let grant = match (delivery.wait_resume.as_ref(), activation) {
            (Some(wait), Some(owner)) if owner.wait_release.is_some() => {
                if wait.attempt_origin.as_deref()
                    != owner.wait_release.as_ref().map(|release| &release.origin)
                {
                    return false;
                }
                let Some(grant) = wait.attempt_activation.as_deref() else {
                    return false;
                };
                Some(grant.clone())
            }
            (Some(_), Some(owner)) => Some(owner.clone()),
            _ => None,
        };
        if self.begin_prompt_delivery_write_ahead_locked(inner, index, prompt_id, false, None)
            && let Some(mut owner) = grant
        {
            // Still under the lock that began this attempt. The writer cannot
            // release it before the original activation owns the new nonce.
            let delivery = inner.sessions[index]
                .prompt_deliveries
                .get_mut(prompt_id)
                .expect("new native attempt retains its receipt");
            owner.write_ahead = Some(delivery.write_ahead.clone());
            delivery
                .wait_resume
                .as_mut()
                .expect("native attempt retains its milestone")
                .attempt_activation = Some(Box::new(owner));
        }
        false
    }

    /// Begins a new hand-off attempt of the receipted head `prompt_id`: a
    /// write-ahead record under a fresh nonce, committed, and the request for
    /// its acknowledgement. With `explicit_resume`, the attempt carries the
    /// continuation of the explicit Resume of the paused queue that began it.
    /// Returns `false` if persistence shutdown has retired settlement spawning
    /// (preventing a stranded `HandingOff` receipt that boot would mark
    /// `Ambiguous` even though nothing reached the runtime). It also returns
    /// `false` when the writer cannot be reached, with the prompt back to
    /// pending. A named-root continuation then leaves the queue with a
    /// notice, and the drain of what it held back starts on another thread
    /// once the caller releases the lock: a caller must not count on the head
    /// still being queued after this call.
    pub(crate) fn begin_prompt_delivery_write_ahead_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
        explicit_resume: bool,
        capacity_nonce: Option<&str>,
    ) -> bool {
        if self.persist_settlement_lifetime.is_stopped() {
            return false;
        }
        let session_id = inner.sessions[index].session.id.clone();
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let head = record
            .queued_prompts
            .iter()
            .find(|head| head.pending_prompt.id == prompt_id);
        let write_ahead = Uuid::new_v4().to_string();
        let restored_attempt = if !explicit_resume
            && head.is_some_and(|head| head.promoted_message_index.is_some())
            && record
                .prompt_deliveries
                .get(prompt_id)
                .is_some_and(|delivery| delivery.wait_resume.is_some())
        {
            let Some(proof) = RestoredWaitAttempt::capture(record, prompt_id, &write_ahead) else {
                return false;
            };
            Some(proof)
        } else {
            None
        };
        let content = head.map(|head| (receipted_prompt_intent(head), head.promoted_message_index));
        let active_turn_generation = record.active_turn_generation;
        let (stop_generation, pause_epoch) = (
            record.runtime_stop_generation,
            record.auto_dispatch_pause_epoch,
        );
        let Some(delivery) = record.prompt_deliveries.get_mut(prompt_id) else {
            return false;
        };
        if delivery.remote_prompt.is_some() {
            return false;
        }
        if let Some(wait) = &mut delivery.wait_resume {
            wait.stop_generation = stop_generation;
            wait.restored_attempt = restored_attempt;
            wait.explicit_retry_nonce = None;
            wait.attempt_origin = record
                .queued_prompt_durability_holds
                .get(prompt_id)
                .filter(|hold| hold.acknowledged && hold.wait_key.as_ref() == Some(&wait.key))
                .map(|hold| {
                    Box::new(WaitRowOrigin {
                        row_nonce: hold.nonce.clone(),
                        pending_nonce: delivery.write_ahead.clone(),
                    })
                });
            wait.attempt_activation = None;
        }
        delivery.disposition = PromptDeliveryDisposition::HandingOff;
        delivery.attempt = delivery.attempt.saturating_add(1);
        delivery.write_ahead = write_ahead.clone();
        delivery.federation_handoff_started = false;
        delivery.write_ahead_acknowledged = false;
        delivery.resume = match (explicit_resume, content) {
            (true, Some((content, promoted_message_index))) => Some(PromptDeliveryResume {
                capacity_nonce: capacity_nonce.map(str::to_owned),
                active_turn_generation,
                promoted_message_index,
                attempt: delivery.attempt,
                intent: content,
                write_ahead: write_ahead.clone(),
                stop_generation,
                pause_epoch,
            }),
            _ => None,
        };
        delivery.reason = None;
        update_delivery_view(record, prompt_id);
        if let Err(error) = self.commit_locked(inner) {
            // The fence then fails, and the prompt returns to pending.
            eprintln!(
                "prompt delivery> failed to persist the hand-off record of `{prompt_id}` in session `{session_id}`: {error:#}"
            );
        }
        #[cfg(test)]
        if let Some(hook) =
            TEST_PROMPT_DELIVERY_BEFORE_WRITE_AHEAD_SEND.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        if !self.request_prompt_delivery_write_ahead(&session_id, prompt_id, &write_ahead) {
            // The writer channel is already disconnected; `request_prompt_delivery_write_ahead`
            // skipped settlement spawning on the sender thread. Roll back inline
            // under the existing state lock so `HandingOff` never lingers or
            // persists as an unsent `Ambiguous` receipt across restart.
            self.return_write_ahead_to_pending_locked(
                inner,
                index,
                &session_id,
                prompt_id,
                &write_ahead,
                &PersistFenceError::WorkerStopped,
            );
            if self.retire_unsent_named_root_continuation_locked(
                inner,
                index,
                prompt_id,
                &PersistFenceError::WorkerStopped,
            ) {
                // The caller holds the state lock, so the drain of what the
                // continuation held back runs on another thread.
                let state = self.clone();
                let released = prompt_id.to_owned();
                let session = session_id.clone();
                if let Err(error) = self
                    .capture_lifetime
                    .spawn_observer("termal-named-root-continuation-release", move || {
                        state.dispatch_released_queued_prompt(&session, &released)
                    })
                {
                    eprintln!(
                        "prompt delivery> could not start the drain after retiring named-root continuation `{prompt_id}` in session `{session_id}`: {error}"
                    );
                }
            }
            return false;
        }
        true
    }

    /// Retires a host-owned named-root continuation whose hand-off record
    /// could not be confirmed saved, once
    /// `return_write_ahead_to_pending_locked` has made it provably unsent. A
    /// returned prompt waits for the next drain, and a continuation was
    /// promised without a prompt or a wake, so nothing would bring that
    /// drain: it leaves the queue with a notice, also when that retirement
    /// cannot be saved. Returns whether it did; the caller then drains what
    /// it held back. Every other prompt keeps the returned-to-pending state.
    fn retire_unsent_named_root_continuation_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
        error: &PersistFenceError,
    ) -> bool {
        let record = &inner.sessions[index];
        let unsent_continuation = record
            .engram
            .named_root_continuations
            .contains_key(prompt_id)
            && record
                .prompt_deliveries
                .get(prompt_id)
                .is_some_and(|delivery| delivery.disposition == PromptDeliveryDisposition::Pending);
        unsent_continuation
            && matches!(
                self.drop_stale_named_root_continuation_locked(
                    inner,
                    index,
                    prompt_id,
                    &mut None,
                    &mut None,
                    &mut None,
                    false,
                    NamedRootContinuationDropCause::HandOffUnsaved(&format!("{error:?}")),
                ),
                NamedRootContinuationDropOutcome::Dropped { .. }
            )
    }

    fn return_write_ahead_to_pending_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        session_id: &str,
        prompt_id: &str,
        write_ahead: &str,
        error: &PersistFenceError,
    ) {
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let Some(delivery) = record.prompt_deliveries.get_mut(prompt_id) else {
            return;
        };
        if delivery.write_ahead != write_ahead
            || delivery.disposition != PromptDeliveryDisposition::HandingOff
            || delivery.write_ahead_acknowledged
            || delivery.turn_generation.is_some()
        {
            return;
        }
        delivery.disposition = PromptDeliveryDisposition::Pending;
        if let Some(wait) = &mut delivery.wait_resume {
            wait.attempt_activation = None;
            wait.attempt_origin = None;
            wait.restored_attempt = None;
        }
        delivery.write_ahead = Uuid::new_v4().to_string();
        delivery.federation_handoff_started = false;
        delivery.resume = None;
        delivery.reason = Some(format!(
            "the hand-off record was not acknowledged durable ({error:?}); the prompt was not sent"
        ));
        update_delivery_view(record, prompt_id);
        if let Err(error) = self.commit_locked(inner) {
            eprintln!(
                "prompt delivery> failed to persist the return of `{prompt_id}` in session `{session_id}` to pending: {error:#}"
            );
        }
    }

    /// An explicit Resume of the paused queue meeting a receipted head that
    /// is already durable (an unsaved one was refused before this), after the
    /// Engram release: under this lock it re-verifies exactly what the Resume
    /// accepted (`accepted`: the head, its content, the Stop and pause it
    /// crossed) and the resulting owner, and refuses with why if any of it
    /// changed, beginning nothing. It then begins the head's write-ahead
    /// itself, with its continuation captured from this verified state, and
    /// reports that the hand-off is being prepared. A repeated Resume while
    /// that attempt is in flight reports the same operation and begins no
    /// other. A hand-off that another attempt holds is refused with why.
    pub(crate) fn resume_receipted_head(
        &self,
        session_id: &str,
        owner: Option<&QueuedTurnOwner>,
        accepted: &ReceiptedResumeIdentity,
    ) -> ReceiptedResume {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_visible_session_index(session_id) else {
            return ReceiptedResume::NotReceipted;
        };
        let record = &inner.sessions[index];
        let unchanged = ordinary_queue_position(record)
            .and_then(|position| record.queued_prompts.get(position))
            .is_some_and(|head| {
                head.pending_prompt.id == accepted.prompt_id
                    && receipted_prompt_intent(head) == accepted.intent
            })
            && record.runtime_stop_generation == accepted.stop_generation
            && record.auto_dispatch_pause_epoch == accepted.pause_epoch
            && owner.is_none_or(|owner| owner.matches(record));
        if !unchanged {
            return ReceiptedResume::Refused(RESUME_QUEUE_CHANGED_REFUSAL.to_owned());
        }
        let prompt_id = accepted.prompt_id.clone();
        if record
            .prompt_deliveries
            .get(&prompt_id)
            .is_some_and(|delivery| delivery.remote_prompt.is_some())
        {
            return ReceiptedResume::Refused(
                "This remote prompt is held and cannot be resumed".to_owned(),
            );
        }
        // On a busy or stopping session no turn could start: the Resume goes
        // on as for any head and begins no attempt it cannot use.
        if record.runtime_stop_in_progress
            || matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
        {
            return ReceiptedResume::NotReceipted;
        }
        let Some(delivery) = record.prompt_deliveries.get(&prompt_id) else {
            return ReceiptedResume::NotReceipted;
        };
        match delivery.disposition {
            PromptDeliveryDisposition::Pending => {}
            PromptDeliveryDisposition::HandingOff
                if prompt_delivery_resume_holds(record, &prompt_id) =>
            {
                return ReceiptedResume::Preparing;
            }
            PromptDeliveryDisposition::HandingOff => {
                return ReceiptedResume::Refused(
                    "the next queued prompt's hand-off record is being saved by another \
                     dispatch; Resume again once it settles"
                        .to_owned(),
                );
            }
            PromptDeliveryDisposition::Accepted
            | PromptDeliveryDisposition::Rejected
            | PromptDeliveryDisposition::Ambiguous => return ReceiptedResume::NotReceipted,
        }
        if !self.begin_prompt_delivery_write_ahead_locked(
            &mut inner,
            index,
            &prompt_id,
            true,
            owner.and_then(|owner| owner.capacity_nonce.as_deref()),
        ) {
            return ReceiptedResume::Refused(
                "the persistence writer is unavailable; Resume again after restart".to_owned(),
            );
        }
        ReceiptedResume::Preparing
    }

    /// Asks the persist writer to prove the write-ahead hand-off record
    /// durable. Never waits; safe with the state lock held, since it only
    /// sends to the writer and settles on another thread. Returns `false` if
    /// the writer channel is disconnected (skipping settlement spawning so the
    /// caller rolls back inline under the existing state lock).
    fn request_prompt_delivery_write_ahead(
        &self,
        session_id: &str,
        prompt_id: &str,
        write_ahead: &str,
    ) -> bool {
        let (fence, _unwaited) = PersistFence::new(
            PersistFenceTarget::PromptDeliveryWriteAhead {
                session_id: session_id.to_owned(),
                prompt_id: prompt_id.to_owned(),
                write_ahead: write_ahead.to_owned(),
            },
            std::time::Instant::now() + PROMPT_DELIVERY_WRITE_AHEAD_BUDGET,
        );
        let state = self.clone();
        let session_id = session_id.to_owned();
        let prompt_id = prompt_id.to_owned();
        let write_ahead = write_ahead.to_owned();
        let sender_thread = std::thread::current().id();
        let in_send = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let in_send_for_callback = Arc::clone(&in_send);
        // A fence the writer accepts settles on another thread so the writer
        // never takes `StateInner` or unwinds on an OS spawn refusal. A send
        // rejected synchronously by a disconnected channel drops the fence on
        // the sender thread while `in_send` is true; skip spawning a thread so
        // `begin_prompt_delivery_write_ahead_locked` rolls back inline under
        // the existing state lock regardless of settlement admission or OS
        // thread-spawn pressure.
        let fence = fence.on_resolved(move |result| {
            if in_send_for_callback.load(std::sync::atomic::Ordering::Acquire)
                && std::thread::current().id() == sender_thread
            {
                return;
            }
            let settlement_lifetime = state.persist_settlement_lifetime.clone();
            let state_for_fallback = state.clone();
            let session_for_fallback = session_id.clone();
            let prompt_for_fallback = prompt_id.clone();
            let write_ahead_for_fallback = write_ahead.clone();
            let result_for_fallback = result.clone();
            match settlement_lifetime.spawn("prompt-delivery-write-ahead", move || {
                state.settle_prompt_delivery_write_ahead(
                    &session_id,
                    &prompt_id,
                    &write_ahead,
                    result,
                );
            }) {
                Ok(true) => {}
                Ok(false) => {
                    // A pre-existing fence resolved after writer retirement:
                    // settle inline without spawning a detached thread so
                    // `HandingOff` still returns cleanly to `Pending` when
                    // unsent. INVARIANT: this fallback acquires `StateInner`
                    // and must only be reached off the `StateInner` lock
                    // (the persist worker or a dropped receiver channel).
                    state_for_fallback.settle_prompt_delivery_write_ahead(
                        &session_for_fallback,
                        &prompt_for_fallback,
                        &write_ahead_for_fallback,
                        result_for_fallback,
                    );
                }
                Err(error) => {
                    eprintln!(
                        "prompt delivery> could not start the write-ahead settlement thread; the hand-off record stays unacknowledged: {error}"
                    );
                }
            }
        });
        let send_ok = self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok();
        in_send.store(false, std::sync::atomic::Ordering::Release);
        send_ok
    }

    /// Applies a write-ahead fence's outcome. Only the outcome for the
    /// current write-ahead acts. Its acknowledgement lets the entry be
    /// promoted and dispatches the queue. A failure returns the prompt to
    /// pending with a durable write that supersedes the hand-off record, under
    /// a fresh write-ahead nonce, so a late acknowledgement settles nothing.
    pub(crate) fn settle_prompt_delivery_write_ahead(
        &self,
        session_id: &str,
        prompt_id: &str,
        write_ahead: &str,
        result: PersistFenceResult,
    ) {
        let mut retired_continuation = false;
        let release = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            // The explicit Resume that began this attempt carries it across
            // the pause only while it still holds; its drain is bound to the
            // head it was captured for, and the promotion's own gate checks
            // and consumes it again.
            let resume_owner = prompt_delivery_resume_holds(record, prompt_id)
                .then(|| {
                    record.prompt_deliveries[prompt_id]
                        .resume
                        .as_ref()
                        .map(|resume| resume.owner(prompt_id))
                })
                .flatten();
            let Some(delivery) = record.prompt_deliveries.get_mut(prompt_id) else {
                return;
            };
            if delivery.write_ahead != write_ahead
                || delivery.disposition != PromptDeliveryDisposition::HandingOff
                || delivery.write_ahead_acknowledged
                || delivery.turn_generation.is_some()
            {
                return;
            }
            match result {
                Ok(()) => {
                    delivery.write_ahead_acknowledged = true;
                    if resume_owner.is_none() {
                        delivery.resume = None;
                    }
                    Some(resume_owner)
                }
                Err(error) => {
                    self.return_write_ahead_to_pending_locked(
                        &mut inner,
                        index,
                        session_id,
                        prompt_id,
                        write_ahead,
                        &error,
                    );
                    // A named-root continuation leaves the queue here, and
                    // what it held back runs once the lock is released.
                    retired_continuation = self.retire_unsent_named_root_continuation_locked(
                        &mut inner, index, prompt_id, &error,
                    );
                    None
                }
            }
        };
        if let Some(resume_owner) = release {
            self.dispatch_after_write_ahead(session_id, prompt_id, write_ahead, resume_owner);
            self.return_unpromoted_write_ahead_to_pending(session_id, prompt_id, write_ahead);
        } else if retired_continuation {
            self.dispatch_released_queued_prompt(session_id, prompt_id);
        }
    }

    /// The dispatch an acknowledged write-ahead releases: the ordinary drain,
    /// which never passes a pause, or, for an attempt an explicit Resume began
    /// and still holds, the Resume drain bound to `resume_owner`, the head it
    /// was captured for. That drain promotes nothing else, and the promotion's
    /// gate re-checks and consumes the Resume under the promotion's lock.
    pub(crate) fn dispatch_after_write_ahead(
        &self,
        session_id: &str,
        prompt_id: &str,
        write_ahead: &str,
        resume_owner: Option<QueuedTurnOwner>,
    ) {
        let (automatic_owner, wait_kind) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let record = &inner.sessions[index];
            if !record
                .prompt_deliveries
                .get(prompt_id)
                .is_some_and(|delivery| {
                    delivery.write_ahead == write_ahead
                        && delivery.write_ahead_acknowledged
                        && delivery.wait_resume.as_ref().is_none_or(|wait| {
                            wait.stop_generation == record.runtime_stop_generation
                        })
                        && delivery.disposition == PromptDeliveryDisposition::HandingOff
                        && delivery.turn_generation.is_none()
                })
                || !restored_wait_allows_dispatch(record, prompt_id)
                || ordinary_queue_position(record).is_none_or(|position| {
                    record.queued_prompts[position].pending_prompt.id != prompt_id
                })
                || resume_owner
                    .as_ref()
                    .is_some_and(|owner| !owner.matches(record))
            {
                return;
            }
            let automatic_owner = record.prompt_deliveries[prompt_id]
                .wait_resume
                .as_ref()
                .and_then(|wait| wait.attempt_release())
                .or_else(|| QueuedTurnOwner::capture(record));
            (
                automatic_owner,
                super::wait_delivery::queued_kind(record, prompt_id),
            )
        };
        #[cfg(test)]
        if let Some(phase) = super::wait_delivery::TEST_WAIT_ACK_OWNER_CAPTURED.take() {
            phase();
        }
        let drained = match resume_owner {
            Some(owner) => self.dispatch_next_queued_turn_for_resume(session_id, owner),
            None => match automatic_owner {
                Some(owner) if wait_kind.is_some() => {
                    self.wake_receipted_owner(session_id, owner, wait_kind);
                    return;
                }
                Some(owner) => self.dispatch_next_queued_turn_for_activation(session_id, owner),
                None => return,
            },
        };
        match drained {
            Ok(Some(dispatch)) => {
                if let TurnDispatchDeliveryOutcome::Rejected(error) =
                    deliver_turn_dispatch(self, dispatch)
                {
                    self.wait_dispatch_failed(
                        session_id,
                        wait_kind,
                        format!(
                            "failed to dispatch queued resume for session {}: {}",
                            session_id, error.message
                        ),
                    );
                    eprintln!(
                        "prompt delivery> the runtime rejected the dispatch of `{prompt_id}` in session `{session_id}`: {}",
                        error.message
                    );
                }
            }
            Ok(None) => {}
            Err(error) => {
                let detail = format!(
                    "failed to dispatch `{prompt_id}` in session `{session_id}` after its hand-off record: {error:#}"
                );
                eprintln!("prompt delivery> {detail}");
                self.wait_dispatch_failed(
                    session_id,
                    wait_kind,
                    format!("failed to inspect queued resume for session {session_id}: {error:#}"),
                );
            }
        }
    }

    /// The explicit continuation of a transition whose promotion refused a
    /// pending receipted head (a Stop's successor, a direct enqueue), run
    /// only once that transition's own commit succeeded and its deltas were
    /// published: the ordinary drain, which revalidates the session, its head
    /// and every Stop, pause, admission and durability fence under its own
    /// lock, carries no bypass of a pause, and begins the head's write-ahead
    /// (or awaits the one in flight); that acknowledgement then dispatches
    /// it. A head that changed meanwhile is the changing operation's to
    /// drain.
    pub(crate) fn wake_receipted_head_after_commit(&self, session_id: &str, prompt_id: &str) {
        let owner = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_session_index(session_id).and_then(|index| {
                let record = &inner.sessions[index];
                let owner = QueuedTurnOwner::capture(record)?;
                (owner.prompt_id == prompt_id)
                    .then(|| (owner, super::wait_delivery::queued_kind(record, prompt_id)))
            })
        };
        let Some((owner, wait_kind)) = owner else {
            return;
        };
        self.wake_receipted_owner(session_id, owner, wait_kind);
    }

    pub(crate) fn wake_receipted_owner(
        &self,
        session_id: &str,
        owner: QueuedTurnOwner,
        wait_kind: Option<crate::session_waits::SessionWaitKind>,
    ) -> bool {
        let prompt_id = owner.prompt_id.clone();
        if wait_kind.is_none() {
            match self.dispatch_next_queued_turn_for_activation(session_id, owner) {
                Ok(Some(dispatch)) => {
                    if let TurnDispatchDeliveryOutcome::Rejected(error) =
                        deliver_turn_dispatch(self, dispatch)
                    {
                        self.wait_dispatch_failed(
                            session_id,
                            wait_kind,
                            format!(
                                "failed to dispatch queued resume for session {}: {}",
                                session_id, error.message
                            ),
                        );
                        eprintln!(
                            "prompt delivery> the runtime rejected the dispatch after `{prompt_id}`'s wake in session `{session_id}`: {}",
                            error.message
                        );
                    }
                    return true;
                }
                Ok(None) => return false,
                Err(error) => {
                    let detail = format!(
                        "failed to drain session `{session_id}` for `{prompt_id}`: {error:#}"
                    );
                    eprintln!("prompt delivery> {detail}");
                    self.wait_dispatch_failed(
                        session_id,
                        wait_kind,
                        format!(
                            "failed to inspect queued resume for session {session_id}: {error:#}"
                        ),
                    );
                    return false;
                }
            }
        }

        let orig_turn_generation = owner.active_turn_generation;
        let orig_operator_stop_generation = owner.operator_stop_generation;
        let orig_pause_epoch = owner.pause_epoch;
        let mut active_owner = owner;
        let mut used_reset_stop_rebind = false;
        let mut previous_head: Option<(String, String, u64)> = None;
        let mut pending_unpaused_reset_gen: Option<u64> = None;

        let try_claim_promoted_sibling_after_reset = || -> (
            bool,
            Option<(
                crate::delegations::WaitResumeDispatchTarget,
                Option<crate::session_waits::SessionWaitKind>,
                u64,
            )>,
        ) {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let carrier_still_present = inner.find_session_index(session_id).is_some_and(|index| {
                inner.sessions[index]
                    .queued_prompts
                    .iter()
                    .any(|queued| queued.pending_prompt.id == prompt_id)
            });
            if carrier_still_present {
                return (true, None);
            }
            let claimed = super::take_ready_wait_behind_predecessor_target_after_removal_locked(
                &mut inner, session_id, &prompt_id,
            );
            (false, claimed)
        };

        let try_recapture_after_completed_reset = |current: &QueuedTurnOwner,
                                                   reset_gen: u64,
                                                   expected_post_config: Option<
            crate::runtime::process_tree::DedicatedResetRuntimeConfig,
        >|
         -> Option<QueuedTurnOwner> {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(session_id)?;
            let record = &inner.sessions[index];
            if record.runtime_stop_generation != reset_gen
                || record.active_turn_generation != orig_turn_generation
                || orig_operator_stop_generation
                    .is_some_and(|expected| record.operator_stop_generation != expected)
                || record.auto_dispatch_pause_epoch != orig_pause_epoch
                || record.runtime_stop_in_progress
                || record.orchestrator_auto_dispatch_blocked
            {
                return None;
            }
            // Never jump over a new head that arrived ahead of `prompt_id`.
            if ordinary_queue_position(record).is_none_or(|position| {
                record.queued_prompts[position].pending_prompt.id != prompt_id
            }) {
                return None;
            }
            if expected_post_config.as_ref().is_some_and(|expected| {
                *expected
                    != crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(record)
            }) {
                return None;
            }
            let mut rebound = current.clone();
            rebound.stop_generation = reset_gen;
            if let Some(resume) = rebound.receipt_resume.as_mut() {
                resume.stop_generation = reset_gen;
            }
            if let Some(post_config) = expected_post_config {
                rebound.expected_runtime_config = Some(post_config);
            }
            rebound
                .matches_with_withdrawal_barriers(&inner, record)
                .then_some(rebound)
        };

        for attempt in 0..crate::turn::MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS {
            if let Err(error) = self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id) {
                if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
                    crate::turn::pause_after_completed_reset_if_still_owned(
                        self,
                        session_id,
                        &prompt_id,
                        reset_gen,
                        orig_turn_generation,
                        orig_operator_stop_generation,
                        orig_pause_epoch,
                    );
                }
                let detail = format!(
                    "failed to revalidate mailbox wakes for session `{session_id}` before `{prompt_id}`: {error:#}"
                );
                eprintln!("prompt delivery> {detail}");
                self.wait_dispatch_failed(
                    session_id,
                    wait_kind,
                    format!("failed to inspect queued resume for session {session_id}: {error:#}"),
                );
                return false;
            }
            let current_head = (
                active_owner.prompt_id.clone(),
                active_owner.intent.clone(),
                active_owner.stop_generation,
            );
            if previous_head.as_ref() == Some(&current_head) {
                break;
            }
            previous_head = Some(current_head);
            let has_remaining_attempt =
                attempt + 1 < crate::turn::MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS;
            let can_rebind_completed_reset = !used_reset_stop_rebind && has_remaining_attempt;
            let pre_reset_config = if can_rebind_completed_reset {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner.find_session_index(session_id).map(|index| {
                    crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                        &inner.sessions[index],
                    )
                })
            } else {
                None
            };
            let mut completed_reset_out = None;
            let dispatch_result = if can_rebind_completed_reset {
                self.start_next_queued_turn_off_lock_for_rebindable_owner(
                    session_id,
                    false,
                    false,
                    Some(crate::turn::QueuedDrainOwner::Activation(
                        active_owner.clone(),
                    )),
                    &mut completed_reset_out,
                )
            } else {
                self.start_next_queued_turn_off_lock_for_owner(
                    session_id,
                    false,
                    false,
                    Some(crate::turn::QueuedDrainOwner::Activation(
                        active_owner.clone(),
                    )),
                )
            };
            match dispatch_result {
                Ok(Some(started)) => {
                    if let TurnDispatchDeliveryOutcome::Rejected(error) =
                        deliver_turn_dispatch(self, started.dispatch)
                    {
                        self.wait_dispatch_failed(
                            session_id,
                            wait_kind,
                            format!(
                                "failed to dispatch queued resume for session {}: {}",
                                session_id, error.message
                            ),
                        );
                        eprintln!(
                            "prompt delivery> the runtime rejected the dispatch after `{prompt_id}`'s wake in session `{session_id}`: {}",
                            error.message
                        );
                    }
                    return true;
                }
                Ok(None) => {
                    if let Some(proof) = completed_reset_out.take()
                        && proof.stop_generation > active_owner.stop_generation
                    {
                        let reset_gen = proof.stop_generation;
                        let post_config = proof.expected_runtime_config;
                        used_reset_stop_rebind = true;
                        let (carrier_still_present, claimed) =
                            try_claim_promoted_sibling_after_reset();
                        if !carrier_still_present {
                            if let Some((b_target, b_kind, b_token)) = claimed {
                                let _guard = self.in_flight_wait_behind_predecessor_guard(
                                    &b_target.prompt_id,
                                    b_token,
                                );
                                self.dispatch_wait_behind_predecessor_target(
                                    session_id, b_target, b_kind,
                                );
                                return true;
                            }
                            return false;
                        }
                        let write_ahead_started = {
                            let inner = self.inner.lock().expect("state mutex poisoned");
                            inner.find_session_index(session_id).is_some_and(|index| {
                                inner.sessions[index]
                                    .prompt_deliveries
                                    .get(&prompt_id)
                                    .is_some_and(|d| {
                                        d.disposition == PromptDeliveryDisposition::HandingOff
                                            && !d.write_ahead_acknowledged
                                    })
                            })
                        };
                        if write_ahead_started {
                            return true;
                        }
                        pending_unpaused_reset_gen = Some(reset_gen);
                        let expected_post_config = post_config.or_else(|| {
                            pre_reset_config
                                .as_ref()
                                .map(|cfg| cfg.after_runtime_retirement())
                        });
                        if has_remaining_attempt
                            && let Some(rebound) = try_recapture_after_completed_reset(
                                &active_owner,
                                reset_gen,
                                expected_post_config,
                            )
                        {
                            active_owner = rebound;
                            continue;
                        }
                        break;
                    }
                    let write_ahead_started = {
                        let inner = self.inner.lock().expect("state mutex poisoned");
                        inner.find_session_index(session_id).is_some_and(|index| {
                            inner.sessions[index]
                                .prompt_deliveries
                                .get(&prompt_id)
                                .is_some_and(|d| {
                                    d.disposition == PromptDeliveryDisposition::HandingOff
                                        && !d.write_ahead_acknowledged
                                })
                        })
                    };
                    if write_ahead_started {
                        return true;
                    }
                    break;
                }
                Err(error) => {
                    let reset_gen = error
                        .downcast_ref::<crate::runtime::process_tree::OrdinaryQueueOwnerChanged>()
                        .and_then(|changed| changed.completed_reset_stop_generation);
                    if can_rebind_completed_reset
                        && let Some(reset_gen) = reset_gen
                        && reset_gen > active_owner.stop_generation
                    {
                        used_reset_stop_rebind = true;
                        let (carrier_still_present, claimed) =
                            try_claim_promoted_sibling_after_reset();
                        if !carrier_still_present {
                            if let Some((b_target, b_kind, b_token)) = claimed {
                                let _guard = self.in_flight_wait_behind_predecessor_guard(
                                    &b_target.prompt_id,
                                    b_token,
                                );
                                self.dispatch_wait_behind_predecessor_target(
                                    session_id, b_target, b_kind,
                                );
                                return true;
                            }
                            return false;
                        }
                        pending_unpaused_reset_gen = Some(reset_gen);
                        let expected_post_config = pre_reset_config
                            .as_ref()
                            .map(|cfg| cfg.after_runtime_retirement());
                        if let Some(rebound) = try_recapture_after_completed_reset(
                            &active_owner,
                            reset_gen,
                            expected_post_config,
                        ) {
                            active_owner = rebound;
                            continue;
                        }
                        if let Some(rg) = pending_unpaused_reset_gen.take() {
                            crate::turn::pause_after_completed_reset_if_still_owned(
                                self,
                                session_id,
                                &prompt_id,
                                rg,
                                orig_turn_generation,
                                orig_operator_stop_generation,
                                orig_pause_epoch,
                            );
                        }
                        let detail = format!(
                            "failed to drain session `{session_id}` for `{prompt_id}`: {error:#}"
                        );
                        eprintln!("prompt delivery> {detail}");
                        self.wait_dispatch_failed(
                            session_id,
                            wait_kind,
                            format!(
                                "failed to inspect queued resume for session {session_id}: {error:#}"
                            ),
                        );
                        return false;
                    }
                    if let Some(rg) = pending_unpaused_reset_gen.take() {
                        crate::turn::pause_after_completed_reset_if_still_owned(
                            self,
                            session_id,
                            &prompt_id,
                            rg,
                            orig_turn_generation,
                            orig_operator_stop_generation,
                            orig_pause_epoch,
                        );
                    }
                    let detail = format!(
                        "failed to drain session `{session_id}` for `{prompt_id}`: {error:#}"
                    );
                    eprintln!("prompt delivery> {detail}");
                    self.wait_dispatch_failed(
                        session_id,
                        wait_kind,
                        format!(
                            "failed to inspect queued resume for session {session_id}: {error:#}"
                        ),
                    );
                    return false;
                }
            }
        }
        if let Some(reset_gen) = pending_unpaused_reset_gen.take() {
            crate::turn::pause_after_completed_reset_if_still_owned(
                self,
                session_id,
                &prompt_id,
                reset_gen,
                orig_turn_generation,
                orig_operator_stop_generation,
                orig_pause_epoch,
            );
            let detail = format!(
                "completed dedicated runtime reset for session `{session_id}` could not safely rebind `{prompt_id}`; auto-dispatch paused"
            );
            eprintln!("prompt delivery> {detail}");
            self.wait_dispatch_failed(session_id, wait_kind, detail);
        }
        false
    }

    /// A direct enqueue whose committed head did not start: when that head is
    /// a receipted prompt whose hand-off has not begun, the enqueue's commit
    /// is the event that wakes the ordinary drain for it, once the lock is
    /// released.
    pub(crate) fn queued_after_direct_enqueue(
        &self,
        inner: StateMutexGuard<'_, StateInner>,
        index: usize,
        session_id: &str,
    ) -> DispatchTurnResult {
        let wake = receipted_head_awaiting_write_ahead(&inner.sessions[index]);
        let wake_named_root_continuation = {
            let record = &inner.sessions[index];
            inner.boot_queue_predecessors_ready_for_session(&record.session.id)
                && !ordinary_queue_dispatch_is_held(&inner, record, false)
                && ordinary_queue_position(record)
                    .and_then(|position| record.queued_prompts.get(position))
                    .and_then(|head| {
                        record
                            .engram
                            .named_root_continuations
                            .get(&head.pending_prompt.id)
                    })
                    .is_some_and(|continuation| {
                        !engram_named_root_continuation_waiting(record, continuation)
                    })
        };
        drop(inner);
        if let Some(prompt_id) = wake {
            self.wake_receipted_head_after_commit(session_id, &prompt_id);
        } else if wake_named_root_continuation {
            let state = self.clone();
            let session = session_id.to_owned();
            if let Err(error) = self.capture_lifetime.spawn_observer(
                "termal-named-root-continuation-wake",
                move || {
                    state.dispatch_after_named_predecessor_settlement(&session);
                },
            ) {
                eprintln!(
                    "acceptance evaluation> named-root continuation wake failed for `{session_id}`: {error}"
                );
            }
        }
        DispatchTurnResult::Queued
    }

    /// Return an acknowledged but unpromoted exact nonce to pending. Nothing
    /// reached a runtime; a later attempt must obtain a fresh acknowledgement.
    pub(crate) fn return_unpromoted_write_ahead_to_pending(
        &self,
        session_id: &str,
        prompt_id: &str,
        write_ahead: &str,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        use super::workflow_waits::Cleanup;
        match super::workflow_waits::take_cleanup(&mut inner, session_id, prompt_id, write_ahead) {
            Cleanup::AwaitStop => {}
            Cleanup::Retry(release) => {
                drop(inner);
                release.run(self);
            }
            Cleanup::ReturnToPending => {
                if unsent_attempt_matches(&inner.sessions[index], prompt_id, write_ahead) {
                    self.return_unsent_attempt_to_pending_locked(&mut inner, index, prompt_id);
                }
            }
        }
    }

    /// Admits a Codex command to its turn/start write, the one write that
    /// carries its prompt, and records under the state lock, before any I/O,
    /// that the prompt may now escape. A command that carries no receipt was
    /// never receipted and is admitted as before. A receipted one is admitted
    /// once, and only while its exact attempt (runtime, turn, prompt and
    /// write-ahead nonce) is still handing off unwritten; a settled, reset,
    /// superseded or removed attempt fails closed, so an attempt settled
    /// rejected is never written afterwards.
    pub(crate) fn begin_prompt_delivery_runtime_write(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        active_turn_generation: u64,
        receipt: Option<&CodexPromptReceipt>,
    ) -> bool {
        // Admission linearizes before the host signal. A stopped host never
        // starts a new prompt-carrying write, even for an already queued command.
        let Some(receipt) = receipt else {
            return !self.host_is_shutting_down();
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let shutdown = self.shutdown_signal_tx.borrow();
        if *shutdown {
            return false;
        }
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        if let Some(operation) = inner.sessions[index]
            .prompt_deliveries
            .get(&receipt.prompt_id)
            .and_then(|delivery| delivery.federation_operation.as_ref())
        {
            if federation_executor_target_locked(&inner, operation).is_err() {
                return false;
            }
        }
        let record = &mut inner.sessions[index];
        if !record.runtime.matches_runtime_token(token)
            || record.active_turn_generation != active_turn_generation
        {
            return false;
        }
        let Some(delivery) = record.prompt_deliveries.get_mut(&receipt.prompt_id) else {
            return false;
        };
        if delivery.write_ahead != receipt.write_ahead
            || delivery.remote_prompt.is_some()
            || delivery.turn_generation != Some(active_turn_generation)
            || delivery.disposition != PromptDeliveryDisposition::HandingOff
            || delivery.runtime_write != PromptRuntimeWrite::Pending
        {
            return false;
        }
        delivery.runtime_write = PromptRuntimeWrite::Begun;
        true
    }

    /// Returns the session's unsent attempt of `prompt_id` to pending by a
    /// superseding write, and commits. The pause, Stop and retry holds of the
    /// queue are its own and stay as they are. An in-memory pending is not a
    /// durable settlement: until the writer saves it, a restart reads the
    /// earlier row, and no send can follow before a fresh write-ahead is read
    /// back acknowledged.
    pub(super) fn return_unsent_attempt_to_pending_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
    ) {
        let session_id = inner.sessions[index].session.id.clone();
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let delivery = record
            .prompt_deliveries
            .get_mut(prompt_id)
            .expect("the delivery was just found");
        // The superseding write ends the attempt, and with it any Resume that
        // began it: the next one needs a fresh explicit Resume or drain.
        delivery.disposition = PromptDeliveryDisposition::Pending;
        if let Some(wait) = &mut delivery.wait_resume {
            wait.attempt_activation = None;
            wait.attempt_origin = None;
            wait.restored_attempt = None;
        }
        delivery.write_ahead = Uuid::new_v4().to_string();
        delivery.federation_handoff_started = false;
        delivery.write_ahead_acknowledged = false;
        delivery.resume = None;
        delivery.reason = Some(
            "not promoted when its hand-off record became durable; the prompt was not sent"
                .to_owned(),
        );
        update_delivery_view(record, prompt_id);
        if let Err(error) = self.commit_locked(inner) {
            eprintln!(
                "prompt delivery> failed to persist the return of `{prompt_id}` in session `{session_id}` to pending: {error:#}"
            );
        }
    }

    /// Records what a runtime event or a hand-off result says about the
    /// session's handing-off delivery promoted under `turn_generation`. Only
    /// a handing-off delivery moves, and once: the first settlement stands. A
    /// rejection of an entry that is still queued (an admission that will be
    /// retried) returns it to pending instead.
    pub(crate) fn note_prompt_delivery_outcome(
        &self,
        session_id: &str,
        turn_generation: Option<u64>,
        outcome: PromptDeliveryOutcome,
    ) {
        self.note_prompt_delivery_outcome_inner(session_id, turn_generation, outcome, None, false);
    }

    pub(crate) fn note_prompt_handoff_outcome(
        &self,
        session_id: &str,
        turn_generation: Option<u64>,
        outcome: PromptDeliveryOutcome,
        identity: Option<&FederationExecutorHandoffIdentity>,
    ) {
        self.note_prompt_delivery_outcome_inner(
            session_id,
            turn_generation,
            outcome,
            identity,
            true,
        );
    }

    fn note_prompt_delivery_outcome_inner(
        &self,
        session_id: &str,
        turn_generation: Option<u64>,
        outcome: PromptDeliveryOutcome,
        identity: Option<&FederationExecutorHandoffIdentity>,
        guard_handoff: bool,
    ) {
        // Every caller names the turn: an outcome is never matched to
        // whichever receipt happens to be handing off.
        let Some(turn_generation) = turn_generation else {
            return;
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        if matches!(outcome, PromptDeliveryOutcome::Rejected(_))
            && (!guard_handoff
                || identity.is_none_or(|identity| {
                    identity.server_instance_id == self.server_instance_id
                        && identity.matches(&inner.sessions[index])
                }))
        {
            // A definitive pre-turn refusal never reached the model; restore
            // the pre-turn role notice state before the failure path drains the
            // next queued turn on a retained runtime.
            inner.sessions[index].rollback_session_role_notice_for_unsent_turn(turn_generation);
        }
        if inner.sessions[index].prompt_deliveries.is_empty() {
            return;
        }
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if guard_handoff {
            let exact = match identity {
                Some(identity) => {
                    identity.server_instance_id == self.server_instance_id
                        && identity.matches(record)
                }
                None => record
                    .live_prompt_attempt(turn_generation)
                    .is_some_and(|(_, delivery)| delivery.federation_operation.is_none()),
            };
            if !exact {
                return;
            }
        }
        let Some(prompt_id) = apply_prompt_delivery_outcome_for_prompt(
            record,
            turn_generation,
            outcome,
            identity.map(|identity| identity.prompt_id.as_str()),
        ) else {
            return;
        };
        let replacement = if record
            .prompt_deliveries
            .get(&prompt_id)
            .is_some_and(super::wait_delivery::retryable_refusal)
        {
            Some(Self::replace_refused_wait(&mut inner, index, &prompt_id))
        } else {
            None
        };
        if let Err(error) = self.commit_locked(&mut inner) {
            eprintln!(
                "prompt delivery> failed to persist the delivery outcome of `{prompt_id}` in session `{session_id}`: {error:#}"
            );
        }
        drop(inner);
        if let Some(id) = replacement {
            self.request_queued_prompt_durability(session_id, &id);
        }
        self.sync_federation_executor_runtime_receipt(session_id, &prompt_id);
    }

    /// What a direct hand-off of a prepared dispatch says about its attempt's
    /// receipt, for a caller outside the ordinary delivery
    /// (`deliver_turn_dispatch_now`): a parked or deferred dispatch released
    /// later. `handoff_prepared_turn_dispatch` fails only before its channel
    /// send (the Codex Fast tier preparation, or an unbounded channel whose
    /// receiver is gone, which hands the prompt back undelivered), so its error
    /// and its supersession both prove the prompt was never sent: the attempt
    /// is rejected, or returns to pending while its retained head is queued.
    /// A deferred (Scheduled) hand-off moved the attempt to its new carrier,
    /// and a delivered one waits for the runtime's acceptance: both keep the
    /// receipt as it is. Only the attempt promoted under
    /// `active_turn_generation` that is still handing off moves.
    #[cfg(test)]
    pub(crate) fn note_direct_hand_off_outcome(
        &self,
        session_id: &str,
        active_turn_generation: u64,
        outcome: &std::result::Result<HandoffPreparedTurnDispatchOutcome, ApiError>,
    ) {
        self.note_direct_hand_off_outcome_with_federation(
            session_id,
            active_turn_generation,
            outcome,
            None,
        );
    }

    pub(crate) fn note_direct_hand_off_outcome_with_federation(
        &self,
        session_id: &str,
        active_turn_generation: u64,
        outcome: &std::result::Result<HandoffPreparedTurnDispatchOutcome, ApiError>,
        identity: Option<&FederationExecutorHandoffIdentity>,
    ) {
        let reason = match outcome {
            Ok(HandoffPreparedTurnDispatchOutcome::Delivered)
            | Ok(HandoffPreparedTurnDispatchOutcome::Scheduled)
            | Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend) => return,
            Ok(HandoffPreparedTurnDispatchOutcome::Superseded) => {
                "the dispatch was superseded before it reached the runtime".to_owned()
            }
            Err(error) => error.message.clone(),
        };
        self.note_prompt_handoff_outcome(
            session_id,
            Some(active_turn_generation),
            PromptDeliveryOutcome::Rejected(reason),
            identity,
        );
    }

    /// Settles the handing-off receipt of the turn that `token`'s runtime is
    /// running on the session now, if any: for an event that names its
    /// runtime but not its turn (a turn's end, a runtime's exit, a failure
    /// before the prompt was written). An event of an earlier runtime
    /// settles nothing, so a late reply never settles a successor's receipt.
    pub(crate) fn settle_prompt_delivery_of_runtime_turn(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        expected_turn_generation: Option<u64>,
        outcome: PromptDeliveryOutcome,
    ) {
        let turn_generation = self
            .prompt_delivery_turn_of_runtime(session_id, token)
            .filter(|current| expected_turn_generation.is_none_or(|expected| expected == *current));
        self.note_prompt_delivery_outcome(session_id, turn_generation, outcome);
    }

    /// Accepts the session's handing-off delivery whose runtime attempt key
    /// is `attempt_key`, reported by `token`'s runtime (Claude's command
    /// uuid in a lifecycle frame).
    pub(crate) fn accept_prompt_delivery_by_attempt_key(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        attempt_key: &str,
    ) {
        let turn_generation = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let record = &inner.sessions[index];
            if !record.runtime.matches_runtime_token(token) {
                return;
            }
            let Some(turn_generation) = record.live_prompt_attempts.keys().copied().find(|&turn| {
                record
                    .live_prompt_attempt(turn)
                    .is_some_and(|(_, delivery)| {
                        delivery.attempt_key.as_deref() == Some(attempt_key)
                    })
            }) else {
                return;
            };
            turn_generation
        };
        self.note_prompt_delivery_outcome(
            session_id,
            Some(turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
    }

    /// The turn `token`'s runtime is running on the session now, when the
    /// session keeps any receipt. A runtime that cannot name its turn reads
    /// it here when it takes up the prompt, and settles that turn later.
    pub(crate) fn prompt_delivery_turn_of_runtime(
        &self,
        session_id: &str,
        token: &RuntimeToken,
    ) -> Option<u64> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id)?;
        let record = &inner.sessions[index];
        (!record.prompt_deliveries.is_empty() && record.runtime.matches_runtime_token(token))
            .then_some(record.active_turn_generation)
    }

    /// Re-queues a rejected delivery's prompt under a new prompt id, held for
    /// a new durability acknowledgement with a fresh nonce that no earlier
    /// acknowledgement can match. The rejected receipt stays as it was.
    /// Returns the new prompt id.
    pub(crate) fn requeue_rejected_prompt_delivery(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> Result<String> {
        self.requeue_rejected_prompt_delivery_at(session_id, prompt_id, false)
    }

    /// `requeue_rejected_prompt_delivery`, at the front of the queue when
    /// `at_front` (a workflow prompt keeps its place ahead of prompts queued
    /// meanwhile, as the ordinary orphan re-queue does).
    pub(crate) fn requeue_rejected_prompt_delivery_at(
        &self,
        session_id: &str,
        prompt_id: &str,
        at_front: bool,
    ) -> Result<String> {
        let new_prompt_id = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
            let new_prompt_id = inner.next_message_id();
            // What a failed commit restores: the retry entry stays on the
            // rejected receipt, and no tentative prompt, receipt or
            // durability hold is left behind without its acknowledgement
            // request.
            let before = inner.sessions[index].clone();
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            if record
                .engram
                .non_requeueable_named_root_receipts
                .contains(prompt_id)
            {
                bail!(
                    "named-root continuation `{prompt_id}` is one-shot and cannot be re-queued; retry `termal_evaluate_acceptance`"
                );
            }
            let delivery = record
                .prompt_deliveries
                .get_mut(prompt_id)
                .filter(|delivery| delivery.disposition == PromptDeliveryDisposition::Rejected)
                .ok_or_else(|| anyhow!("prompt `{prompt_id}` has no rejected delivery"))?;
            if delivery.remote_prompt.is_some() || delivery.federation_operation.is_some() {
                bail!(
                    "remote operation retains its original queue identity; reconcile its original delivery"
                );
            }
            if delivery.wait_resume.is_some() && !super::wait_delivery::retryable_refusal(delivery)
            {
                bail!("wait prompt `{prompt_id}` was withdrawn before requeue");
            }
            Self::move_rejected_prompt(record, prompt_id, &new_prompt_id, at_front)?;
            if let Err(error) = self.commit_locked(&mut inner) {
                inner.sessions[index] = before;
                return Err(error.context(format!(
                    "failed to persist the re-queue of `{prompt_id}`; it stays retryable"
                )));
            }
            new_prompt_id
        };
        self.request_queued_prompt_durability(session_id, &new_prompt_id);
        Ok(new_prompt_id)
    }
    pub(crate) fn move_rejected_prompt(
        record: &mut SessionRecord,
        prompt_id: &str,
        new_prompt_id: &str,
        at_front: bool,
    ) -> Result<()> {
        Self::move_rejected_prompt_at_index(record, prompt_id, new_prompt_id, at_front.then_some(0))
    }

    pub(crate) fn move_rejected_prompt_at_index(
        record: &mut SessionRecord,
        prompt_id: &str,
        new_prompt_id: &str,
        insert_at: Option<usize>,
    ) -> Result<()> {
        let delivery = record
            .prompt_deliveries
            .get_mut(prompt_id)
            .expect("validated rejected delivery");
        let mut entry = delivery
            .entry
            .take()
            .ok_or_else(|| anyhow!("prompt `{prompt_id}` was already re-queued"))?;
        record.wait_prompt_ids.remove(prompt_id, delivery);
        let mut wait_resume = delivery.wait_resume.take();
        if let Some(resume) = &mut wait_resume {
            record.wait_prompt_ids.refusal = None;
            resume.attempt_activation = None;
            resume.attempt_origin = None;
            resume.restored_attempt = None;
            resume.refused_turn = delivery.turn_generation;
            resume.suppress_row_wake = true;
            resume.row_activation = None;
            resume.explicit_retry_nonce = None;
        }
        let rejection = delivery.reason.clone();
        entry.pending_prompt.id = new_prompt_id.to_owned();
        entry.pending_prompt.timestamp = stamp_now();
        record.remap_restart_recovery_prompt(prompt_id, new_prompt_id);
        if let Some(resume) = wait_resume {
            // Only this row changes. Its queue position is independent of
            // its new delivery sequence, and its first proof stays passive.
            update_delivery_view(record, prompt_id);
            let bounded_index = insert_at.map(|pos| pos.min(record.queued_prompts.len()));
            if let Some(pos) = bounded_index {
                let pending_pos = pos.min(record.session.pending_prompts.len());
                record
                    .session
                    .pending_prompts
                    .insert(pending_pos, entry.pending_prompt.clone());
            } else {
                record
                    .session
                    .pending_prompts
                    .push(entry.pending_prompt.clone());
            }
            super::queued_prompt_durability::append_held_prompt(
                record,
                entry.pending_prompt,
                entry.attachments,
            );
            if let Some(pos) = bounded_index {
                let row = record
                    .queued_prompts
                    .pop_back()
                    .expect("just appended wait replacement");
                record.queued_prompts.insert(pos, row);
                record.sync_queue_history();
            }
            insert_pending_receipt(record, new_prompt_id.to_owned());
            super::wait_delivery::attach(record, new_prompt_id, resume);
            record
                .prompt_deliveries
                .get_mut(new_prompt_id)
                .expect("attached wait replacement has a receipt")
                .reason = rejection;
            update_delivery_view(record, new_prompt_id);
            prune_settled_overflow(record);
            return Ok(());
        }
        queue_receipted_orchestrator_prompt_on_record(
            record,
            entry.pending_prompt,
            entry.attachments,
        );
        if let Some(pos) = insert_at
            && let Some(requeued) = record.queued_prompts.pop_back()
        {
            let bounded = pos.min(record.queued_prompts.len());
            record.queued_prompts.insert(bounded, requeued);
            record.sync_queue_layout();
        }

        Ok(())
    }

    // The provider channel returned the command itself. Claim its FIFO
    // position before another intake can observe the terminalizing turn.
    pub(crate) fn reject_native_channel_locked(
        inner: &mut StateInner,
        index: usize,
        turn: u64,
        reason: &str,
    ) -> Option<String> {
        let record = &mut inner.sessions[index];
        let (_, delivery) = record.live_prompt_attempt(turn)?;
        if delivery.wait_resume.is_none()
            || delivery.entry.is_none()
            || delivery.runtime_write == PromptRuntimeWrite::Begun
            || delivery.federation_operation.is_some()
            || delivery.federation_handoff_started
            || delivery.remote_prompt.is_some()
        {
            return None;
        }
        apply_prompt_delivery_outcome(
            record,
            turn,
            PromptDeliveryOutcome::Rejected(reason.to_owned()),
        )?;
        Self::restore_refused_wait_locked(inner, index)
    }

    // A retirement can prove that the prompt-carrying write never began.
    // Restore the head under the same lock, before exposing a FIFO successor.
    // The caller requests its separate content fence after dropping the lock.
    pub(crate) fn restore_refused_wait_locked(
        inner: &mut StateInner,
        index: usize,
    ) -> Option<String> {
        let record = &mut inner.sessions[index];
        let id = super::wait_delivery::current_refusal(record).map(str::to_owned);
        record.wait_prompt_ids.refusal = None;
        Some(Self::replace_refused_wait(inner, index, &id?))
    }

    fn replace_refused_wait(inner: &mut StateInner, index: usize, id: &str) -> String {
        let replacement = inner.next_message_id();
        let record = inner
            .session_mut_by_index(index)
            .expect("locked wait owner");
        Self::move_rejected_prompt(record, id, &replacement, true)
            .expect("refused native wait retained its unsent entry");
        replacement
    }
}

pub(crate) fn queued_prompt_intent_fingerprint(
    text: &str,
    expanded_text: Option<&str>,
    attachments: &[PromptImageAttachment],
    source: Option<&MessageSource>,
    queued_source: QueuedPromptSource,
) -> String {
    if let Some(mailbox) = source.and_then(|source| source.mailbox.as_ref()) {
        return sha256_hex(
            format!("mailbox\0{}\0{}", mailbox.mailbox_id, mailbox.sequence).as_bytes(),
        );
    }
    let source_kind = match queued_source {
        QueuedPromptSource::User => "user",
        QueuedPromptSource::Human => "human",
        QueuedPromptSource::Mailbox | QueuedPromptSource::TypedMailbox => "mailbox",
        QueuedPromptSource::Orchestrator => "orchestrator",
    };
    let attachment_digests = attachments
        .iter()
        .map(|attachment| sha256_hex(attachment.data.as_bytes()))
        .collect::<Vec<_>>()
        .join("\0");
    sha256_hex(
        format!(
            "text\0{text}\0expanded\0{}\0attachments\0{attachment_digests}\0source\0{source_kind}",
            expanded_text.unwrap_or_default()
        )
        .as_bytes(),
    )
}
