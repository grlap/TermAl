// Exact ordinary queue ownership across off-lock preparation and WAL acknowledgement.
// This module has no authorization, grant, admission or recovery operation.

use crate::prompt_queue::prompt_delivery::{
    PromptDeliveryDisposition, PromptDeliveryResume, WaitRowOrigin, prompt_delivery_resume_holds,
    receipted_prompt_intent,
};
use crate::prompt_queue::provider_capacity_retry::provider_capacity_resume_owned;
use crate::prompt_queue::selection::{ordinary_queue_entry_is_runnable, ordinary_queue_position};
use crate::runtime::TurnDispatch;
use crate::state::SessionRecord;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(crate) struct DeferredTurnHandoff(pub(crate) Arc<Mutex<Option<TurnDispatch>>>);

impl std::fmt::Debug for DeferredTurnHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeferredTurnHandoff")
    }
}

impl PartialEq for DeferredTurnHandoff {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for DeferredTurnHandoff {}

// The callback can still be on the stack after it decided to return.
// Close it at that decision, under the same lock as a competing Send.
#[derive(Debug)]
pub(super) struct WaitRelease {
    pub(super) origin: WaitRowOrigin,
    closed: std::sync::atomic::AtomicBool,
}

impl WaitRelease {
    pub(super) fn new(origin: WaitRowOrigin) -> Self {
        Self {
            origin,
            closed: Default::default(),
        }
    }

    pub(super) fn open(&self) -> bool {
        !self.closed.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl PartialEq for WaitRelease {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for WaitRelease {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueuedTurnOwner {
    pub(crate) prompt_id: String,
    pub(crate) active_turn_generation: u64,
    pub(crate) intent: String,
    pub(crate) stop_generation: u64,
    /// Optional operator-initiated Stop fence captured alongside `stop_generation`.
    pub(crate) operator_stop_generation: Option<u64>,
    pub(crate) pause_epoch: u64,
    /// Optional session status that must still hold at every revalidation
    /// boundary (e.g. `Some(SessionStatus::Error)` for bounded boot retries).
    pub(crate) required_status: Option<crate::wire::SessionStatus>,
    pub(crate) write_ahead: Option<String>,
    pub(crate) promoted_message_index: Option<usize>,
    pub(crate) capacity_nonce: Option<String>,
    // A continuation carries its original acknowledged receipt. A new nonce
    // for the same prompt is a different attempt, even when its text matches.
    pub(crate) receipt_resume: Option<PromptDeliveryResume>,
    // The writer and Workflow callbacks carry the identity of the grant.
    // Its confirmed Human alternatives can change until promotion.
    pub(super) wait_release: Option<Arc<WaitRelease>>,
    // An independent wake needs no carrier. Otherwise at least one confirmed
    // prompt must still be queued with the exact intent that authorized it.
    pub(crate) required_carriers: std::collections::BTreeMap<String, String>,
    /// When this owner drives a leading mailbox wake on behalf of a displaced
    /// receipted native wait, revalidates that exact wait's open `WaitRelease`,
    /// origin/nonces, epochs, withdrawal barriers, and live confirmed carrier
    /// grant (`carriers_match`) at capture, re-acquisition, and final promotion
    /// under lock without transferring wait authority onto the mail alone.
    pub(crate) displaced_receipted_wait_owner: Option<Box<QueuedTurnOwner>>,
    /// Optional non-Human carrier prompt `(id, intent)` that must remain queued
    /// and runnable for this activation to proceed (kept separate from
    /// confirmed Human Send `required_carriers`).
    pub(crate) required_queued_prompt: Option<(String, String)>,
    /// Optional runtime configuration snapshot pinned by a completed-reset
    /// sibling transfer (early or late ACK) and enforced at every locked
    /// revalidation boundary through final promotion.
    pub(crate) expected_runtime_config:
        Option<crate::runtime::process_tree::DedicatedResetRuntimeConfig>,
    /// Predecessor prompt IDs whose cancellation withdrawals must have no
    /// active `pending_wait_withdrawal_barriers` entry at capture, revalidation,
    /// or final locked promotion.
    pub(crate) required_confirmed_withdrawals: Vec<String>,
}

impl QueuedTurnOwner {
    pub(crate) fn capture(record: &SessionRecord) -> Option<Self> {
        let queued = &record.queued_prompts[ordinary_queue_position(record)?];
        Some(Self {
            prompt_id: queued.pending_prompt.id.clone(),
            active_turn_generation: record.active_turn_generation,
            intent: receipted_prompt_intent(queued),
            stop_generation: record.runtime_stop_generation,
            operator_stop_generation: Some(record.operator_stop_generation),
            pause_epoch: record.auto_dispatch_pause_epoch,
            required_status: None,
            write_ahead: record
                .prompt_deliveries
                .get(&queued.pending_prompt.id)
                .map(|delivery| delivery.write_ahead.clone()),
            promoted_message_index: queued.promoted_message_index,
            capacity_nonce: None,
            receipt_resume: None,
            wait_release: None,
            required_carriers: Default::default(),
            displaced_receipted_wait_owner: None,
            required_queued_prompt: None,
            expected_runtime_config: None,
            required_confirmed_withdrawals: Vec::new(),
        })
    }

    pub(crate) fn capture_promoted(record: &SessionRecord) -> Option<Self> {
        let queued = record.queued_prompts.iter().find(|queued| {
            queued.promoted_message_index.is_some()
                && (record
                    .prompt_deliveries
                    .get(&queued.pending_prompt.id)
                    .is_some_and(|delivery| {
                        delivery.turn_generation == Some(record.active_turn_generation)
                            && delivery.disposition == PromptDeliveryDisposition::HandingOff
                    })
                    || record.human_prompt_turn.as_ref().is_some_and(|owner| {
                        owner.generation == record.active_turn_generation
                            && owner.prompt_id == queued.pending_prompt.id
                    })
                    || queued.promoted_message_index == record.active_turn_start_message_count)
        })?;
        Some(Self {
            prompt_id: queued.pending_prompt.id.clone(),
            active_turn_generation: record.active_turn_generation,
            intent: receipted_prompt_intent(queued),
            stop_generation: record.runtime_stop_generation,
            operator_stop_generation: Some(record.operator_stop_generation),
            pause_epoch: record.auto_dispatch_pause_epoch,
            required_status: None,
            write_ahead: record
                .prompt_deliveries
                .get(&queued.pending_prompt.id)
                .map(|delivery| delivery.write_ahead.clone()),
            promoted_message_index: queued.promoted_message_index,
            capacity_nonce: None,
            receipt_resume: None,
            wait_release: None,
            required_carriers: Default::default(),
            displaced_receipted_wait_owner: None,
            required_queued_prompt: None,
            expected_runtime_config: None,
            required_confirmed_withdrawals: Vec::new(),
        })
    }

    fn carriers_match(&self, record: &SessionRecord) -> bool {
        let carriers = if let Some(release) = &self.wait_release {
            if !release.open() {
                return false;
            }
            let origin = &release.origin;
            let Some(delivery) = record.prompt_deliveries.get(&self.prompt_id) else {
                return false;
            };
            let Some(wait) = &delivery.wait_resume else {
                return false;
            };
            let Some(live) = &wait.attempt_activation else {
                return false;
            };
            // A released row names the Pending nonce until the gate
            // exchanges it for the nonce of its one write-ahead attempt.
            let current = match delivery.disposition {
                PromptDeliveryDisposition::Pending => delivery.write_ahead == origin.pending_nonce,
                PromptDeliveryDisposition::HandingOff => delivery.write_ahead_acknowledged,
                _ => false,
            };
            if !current
                || delivery.turn_generation.is_some()
                || wait.attempt_origin.as_deref() != Some(origin)
                || wait.stop_generation != self.stop_generation
                || live.write_ahead != self.write_ahead
                || live.prompt_id != self.prompt_id
                || live.intent != self.intent
                || live.promoted_message_index != self.promoted_message_index
                || live.active_turn_generation != self.active_turn_generation
                || live.stop_generation != self.stop_generation
                || live.pause_epoch != self.pause_epoch
                // Confirmed alternatives may change. A carrier-dependent
                // release cannot turn into an independent wake or vice versa.
                || live.required_carriers.is_empty() != self.required_carriers.is_empty()
                || record
                    .queued_prompt_durability_holds
                    .get(&self.prompt_id)
                    .is_none_or(|row| {
                        !row.acknowledged
                            || row.failure.is_some()
                            || row.nonce != origin.row_nonce
                            || row.wait_key.as_ref() != Some(&wait.key)
                    })
            {
                return false;
            }
            &live.required_carriers
        } else {
            &self.required_carriers
        };
        let valid = carriers.is_empty()
            || record.queued_prompts.iter().any(|queued| {
                carriers
                    .get(&queued.pending_prompt.id)
                    .is_some_and(|intent| *intent == receipted_prompt_intent(queued))
            });
        if !valid && let Some(release) = &self.wait_release {
            release
                .closed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        valid
    }

    pub(crate) fn matches(&self, record: &SessionRecord) -> bool {
        self.matches_queue(record)
            && self.carriers_match(record)
            && self
                .displaced_receipted_wait_owner
                .as_deref()
                .is_none_or(|wait_owner| wait_owner.matches_displaced_by_mailbox(record))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn has_wait_release(&self) -> bool {
        self.wait_release.is_some()
    }

    pub(crate) fn withdrawal_barriers_clear(
        &self,
        inner: &crate::state::StateInner,
        record: &SessionRecord,
        block_failed_self: bool,
    ) -> bool {
        let session_id = record.session.id.as_str();
        self.required_confirmed_withdrawals
            .iter()
            .all(|pred| !inner.wait_withdrawal_predecessor_blocked(session_id, pred))
            && !inner.prompt_has_pending_wait_withdrawal_barrier(session_id, &self.prompt_id)
            && (!block_failed_self
                || !inner.prompt_blocked_by_wait_withdrawal(session_id, &self.prompt_id))
            && self
                .required_queued_prompt
                .as_ref()
                .is_none_or(|(req_id, _)| {
                    !inner.prompt_blocked_by_wait_withdrawal(session_id, req_id)
                })
    }

    pub(crate) fn matches_with_withdrawal_barriers(
        &self,
        inner: &crate::state::StateInner,
        record: &SessionRecord,
    ) -> bool {
        self.matches(record)
            && self.withdrawal_barriers_clear(inner, record, false)
            && self
                .displaced_receipted_wait_owner
                .as_deref()
                .is_none_or(|wait_owner| wait_owner.withdrawal_barriers_clear(inner, record, true))
    }

    /// Returns `true` when this receipted-wait owner is no longer the FIFO head
    /// solely because non-durability-held mailbox wakes sit ahead of
    /// `self.prompt_id`, while the exact wait, its open `wait_release` / live
    /// confirmed `required_carriers` (`carriers_match`), epochs, write-ahead
    /// nonce, and expected runtime config all still match and the wait does not
    /// require an explicit head wake.
    pub(crate) fn matches_displaced_by_mailbox(&self, record: &SessionRecord) -> bool {
        if record.active_turn_generation != self.active_turn_generation
            || record.runtime_stop_generation != self.stop_generation
            || self
                .operator_stop_generation
                .is_some_and(|expected| record.operator_stop_generation != expected)
            || record.auto_dispatch_pause_epoch != self.pause_epoch
            || self
                .required_status
                .is_some_and(|status| record.session.status != status)
            || record
                .prompt_deliveries
                .get(&self.prompt_id)
                .map(|delivery| &delivery.write_ahead)
                != self.write_ahead.as_ref()
            || self
                .capacity_nonce
                .as_ref()
                .is_some_and(|nonce| !provider_capacity_resume_owned(record, nonce))
            || self.receipt_resume.is_some()
            || self
                .expected_runtime_config
                .as_ref()
                .is_some_and(|expected| {
                    *expected
                        != crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        )
                })
            || record
                .prompt_deliveries
                .get(&self.prompt_id)
                .and_then(|delivery| delivery.wait_resume.as_ref())
                .is_none_or(|wait| wait.requires_explicit_wake)
        {
            return false;
        }
        let Some(head_pos) = ordinary_queue_position(record) else {
            return false;
        };
        let Some(carrier_pos) = record.queued_prompts.iter().position(|queued| {
            queued.pending_prompt.id == self.prompt_id
                && queued.promoted_message_index == self.promoted_message_index
                && receipted_prompt_intent(queued) == self.intent
                && ordinary_queue_entry_is_runnable(record, queued)
        }) else {
            return false;
        };
        if carrier_pos <= head_pos {
            return false;
        }
        if !record
            .queued_prompts
            .iter()
            .skip(head_pos)
            .take(carrier_pos - head_pos)
            .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
            .all(|queued| {
                queued.source.is_mailbox()
                    && !crate::prompt_queue::queued_prompt_held_for_durability(record, queued)
            })
        {
            return false;
        }
        self.carriers_match(record)
    }

    pub(crate) fn matches_displaced_by_mailbox_with_withdrawal_barriers(
        &self,
        inner: &crate::state::StateInner,
        record: &SessionRecord,
    ) -> bool {
        self.matches_displaced_by_mailbox(record)
            && self.withdrawal_barriers_clear(inner, record, true)
    }

    pub(super) fn matches_queue(&self, record: &SessionRecord) -> bool {
        record.active_turn_generation == self.active_turn_generation
            && record.runtime_stop_generation == self.stop_generation
            && self
                .operator_stop_generation
                .is_none_or(|expected| record.operator_stop_generation == expected)
            && record.auto_dispatch_pause_epoch == self.pause_epoch
            && self
                .required_status
                .is_none_or(|status| record.session.status == status)
            && record
                .prompt_deliveries
                .get(&self.prompt_id)
                .map(|delivery| &delivery.write_ahead)
                == self.write_ahead.as_ref()
            && self
                .capacity_nonce
                .as_ref()
                .is_none_or(|nonce| provider_capacity_resume_owned(record, nonce))
            && self.receipt_resume.as_ref().is_none_or(|resume| {
                record.runtime_stop_generation == resume.stop_generation
                    && record.auto_dispatch_pause_epoch == resume.pause_epoch
                    && record
                        .prompt_deliveries
                        .get(&self.prompt_id)
                        .is_some_and(|delivery| {
                            delivery.resume.as_ref() == Some(resume)
                                && prompt_delivery_resume_holds(record, &self.prompt_id)
                                && delivery.write_ahead == resume.write_ahead
                                && delivery.disposition == PromptDeliveryDisposition::HandingOff
                                && delivery.turn_generation.is_none()
                                && delivery.write_ahead_acknowledged
                        })
            })
            && self
                .required_queued_prompt
                .as_ref()
                .is_none_or(|(required_id, required_intent)| {
                    record.queued_prompts.iter().any(|queued| {
                        queued.pending_prompt.id == *required_id
                            && receipted_prompt_intent(queued) == *required_intent
                            && ordinary_queue_entry_is_runnable(record, queued)
                    })
                })
            && self
                .expected_runtime_config
                .as_ref()
                .is_none_or(|expected| {
                    *expected
                        == crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        )
                })
            && record
                .queued_prompts
                .iter()
                .find(|queued| queued.pending_prompt.id == self.prompt_id)
                .is_some_and(|queued| {
                    queued.promoted_message_index == self.promoted_message_index
                        && receipted_prompt_intent(queued) == self.intent
                        && if self.receipt_resume.is_some()
                            || self.promoted_message_index.is_none()
                            || ordinary_queue_entry_is_runnable(record, queued)
                        {
                            ordinary_queue_position(record).is_some_and(|position| {
                                record.queued_prompts[position].pending_prompt.id == self.prompt_id
                            })
                        } else {
                            Self::capture_promoted(record).is_some_and(|owner| {
                                owner.prompt_id == self.prompt_id && owner.intent == self.intent
                            })
                        }
                })
    }
}
