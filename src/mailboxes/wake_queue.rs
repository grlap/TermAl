// Queueing a mailbox wake: the prompt that tells a session it has unread
// mail. Owns the disposition of a held or a queued wake, peer names and
// participant liveness, queueing wakeups for a session (plain, for a
// federation binding, for a native namespace), requeueing a rejected
// notification, marking a notification delivered and the notification
// text. Does not own revalidating queued wakes or recovering missed ones
// (wake_recovery.rs) or the store's wakeup reads (store_wakeups.rs).
// New file, split from mailboxes.rs.

use crate::federation::link::FederationLinkLease;
use crate::federation::mailbox::{
    FederationMailboxBinding, federation_mailbox_participant_current_locked,
    mailbox_reference_handle,
};
use crate::federation::registry::{FederationPeerSnapshot, federation_snapshot_locked};
use crate::mailbox_relay::{
    MailboxRelayDrainOwner, MailboxRelayLocator, MailboxRelayPrincipal, MailboxRelayWakeSegment,
    local_mailbox_head_for_relay, mailbox_fifo_authority_is_fenced, mailbox_fifo_entry_is_runnable,
    mailbox_fifo_prefix, mailbox_fifo_protected_floor, mailbox_relay_peer_current_locked,
    relay_store_error, relay_wake_covers_boundary, same_mailbox_relay_enrollment,
};
#[cfg(test)]
use crate::mailboxes::TEST_MAILBOX_AFTER_PREFIX_OBSERVATION;
use crate::mailboxes::acknowledged_wake::mailbox_continuation_notification_text;
use crate::mailboxes::{
    MailboxUnreadWakeup, MailboxWakeQueueOutcome, MailboxWakeupRecovery, mailbox_preview,
};
use crate::prompt_queue::queued_head_held_for_durability;
use crate::runtime::MailboxNotificationDelivery;
use crate::session::{QueuedPromptRecord, QueuedPromptSource};
use crate::state::AppState;
use crate::turns::stamp_now;
use crate::wire::{
    Agent, ApiError, MailboxMessageSource, MessageSource, PendingPrompt, SessionStatus,
};
use anyhow::{Result, anyhow};

#[cfg(test)]
type WakeQueueCommitFaultHook =
    Box<dyn FnMut(&str, MailboxWakeupRecovery) -> Option<anyhow::Error>>;
#[cfg(test)]
type WakeQueueMarkFaultHook =
    Box<dyn FnMut(&str, &str, MailboxWakeupRecovery) -> Option<anyhow::Error> + Send>;
#[cfg(test)]
pub(crate) type SharedWakeQueueMarkFaultHook =
    std::sync::Arc<std::sync::Mutex<WakeQueueMarkFaultHook>>;
#[cfg(test)]
pub(crate) type BootAllUnreadRowProofResultHook = std::sync::Arc<
    dyn Fn(&str, u64, crate::persist::PersistFenceResult) -> crate::persist::PersistFenceResult
        + Send
        + Sync,
>;

pub(crate) struct PendingBootAllUnreadFence {
    pub(crate) session_id: String,
    pub(crate) waiter: crate::persist::PersistFenceWaiter,
    pub(crate) settled: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl PendingBootAllUnreadFence {
    pub(crate) fn tick_settled(&self) -> bool {
        let resolved = self
            .waiter
            .completion
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if resolved {
            return true;
        }
        let progress = self.waiter.progress();
        matches!(
            progress.phase,
            crate::persist::PersistFencePhase::WrittenUnmatched
        ) || progress.last_tick.is_some()
    }

    pub(crate) fn resolved_ok(&self) -> bool {
        matches!(
            *self
                .waiter
                .completion
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(Ok(()))
        )
    }

    pub(crate) fn wait_settled(&self) {
        let mut done = self
            .settled
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*done {
            done = self
                .settled
                .1
                .wait(done)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

struct BootAllUnreadSettledSignal(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Drop for BootAllUnreadSettledSignal {
    fn drop(&mut self) {
        let mut done = self
            .0
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *done = true;
        self.0.1.notify_all();
    }
}

pub(crate) enum BootAllUnreadWakeOutcome {
    Completed,
    PendingRowProof(Option<PendingBootAllUnreadFence>),
}

#[cfg(test)]
std::thread_local! {
    static TEST_WAKE_QUEUE_COMMIT_FAULT_HOOK: std::cell::RefCell<
        Option<WakeQueueCommitFaultHook>,
    > = const { std::cell::RefCell::new(None) };
    static TEST_WAKE_QUEUE_MARK_FAULT_HOOK: std::cell::RefCell<
        Option<SharedWakeQueueMarkFaultHook>,
    > = const { std::cell::RefCell::new(None) };
    static TEST_BOOT_ALL_UNREAD_ROW_PROOF_RESULT_HOOK: std::cell::RefCell<
        Option<BootAllUnreadRowProofResultHook>,
    > = const { std::cell::RefCell::new(None) };
}

impl AppState {
    #[cfg(test)]
    pub(crate) fn set_test_wake_queue_commit_fault_hook(hook: Option<WakeQueueCommitFaultHook>) {
        TEST_WAKE_QUEUE_COMMIT_FAULT_HOOK.with(|slot| {
            *slot.borrow_mut() = hook;
        });
    }

    #[cfg(test)]
    pub(crate) fn set_test_boot_all_unread_row_proof_result_hook(
        hook: Option<BootAllUnreadRowProofResultHook>,
    ) {
        TEST_BOOT_ALL_UNREAD_ROW_PROOF_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = hook;
        });
    }

    #[cfg(test)]
    pub(crate) fn set_test_wake_queue_mark_fault_hook(hook: Option<WakeQueueMarkFaultHook>) {
        TEST_WAKE_QUEUE_MARK_FAULT_HOOK.with(|slot| {
            *slot.borrow_mut() = hook.map(|h| std::sync::Arc::new(std::sync::Mutex::new(h)));
        });
    }

    #[cfg(test)]
    pub(crate) fn clone_test_wake_queue_mark_fault_hook() -> Option<SharedWakeQueueMarkFaultHook> {
        TEST_WAKE_QUEUE_MARK_FAULT_HOOK.with(|slot| slot.borrow().clone())
    }

    #[cfg(test)]
    pub(crate) fn test_boot_all_unread_fence_tick_settled(
        waiter: &crate::persist::PersistFenceWaiter,
    ) -> bool {
        PendingBootAllUnreadFence {
            session_id: String::new(),
            waiter: waiter.clone(),
            settled: std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
        }
        .tick_settled()
    }
    /// A held wake may name an existing provider-capacity recovery, but it
    /// remains unwoken. Other holds keep the ordinary durable-but-not-woken
    /// disposition; stored control history never supplies a retry owner.
    pub(crate) fn mailbox_held_wake_disposition(
        &self,
        target_session_id: &str,
    ) -> Option<&'static str> {
        let disposition = self.mailbox_queued_wake_disposition(target_session_id);
        (disposition == "waitingForProviderCapacity").then_some(disposition)
    }

    /// The disposition of a mailbox wake that was queued rather than started:
    /// behind a turn that is running, or held, when no turn runs and the
    /// session's queue is paused (a retained prompt, a Stop, or a failed
    /// mailbox turn). Provider-capacity recovery keeps its existing distinct
    /// disposition. Neither stored control history nor acknowledgement
    /// authorizes a queued wake to pass a pause.
    pub(crate) fn mailbox_queued_wake_disposition(&self, target_session_id: &str) -> &'static str {
        let inner = self.inner.lock().expect("state mutex poisoned");
        if inner
            .find_session_index(target_session_id)
            .is_some_and(|index| {
                inner.sessions[index]
                    .provider_capacity_retry
                    .as_ref()
                    .is_some_and(|retry| {
                        retry.due_at.is_some() || (retry.recovering && !retry.dispatched)
                    })
            })
        {
            return "waitingForProviderCapacity";
        }
        let held = inner
            .find_session_index(target_session_id)
            .map(|index| &inner.sessions[index])
            .is_some_and(|record| {
                record.orchestrator_auto_dispatch_blocked
                    && !matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
            });
        if held {
            "heldBehindPausedQueue"
        } else {
            "queuedBehindActiveTurn"
        }
    }

    pub(crate) fn mailbox_peer_names(
        &self,
        sender_session_id: &str,
        target_session_id: &str,
    ) -> std::result::Result<(String, String), ApiError> {
        if !matches!(mailbox_reference_handle(target_session_id), Ok(None)) {
            return Err(ApiError::not_found(
                "mailbox reference requires explicit resolution",
            ));
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let sender_index = inner
            .find_session_index(sender_session_id)
            .ok_or_else(|| ApiError::not_found("sender session not found"))?;
        let target_index = inner
            .find_session_index(target_session_id)
            .ok_or_else(|| ApiError::not_found("target session not found"))?;
        for (label, index) in [("sender", sender_index), ("target", target_index)] {
            let record = &inner.sessions[index];
            if record.hidden
                || !record.is_local_session()
                || record.session.parent_delegation_id.is_some()
                || inner
                    .find_delegation_index_by_child_session_id(&record.session.id)
                    .is_some()
            {
                return Err(ApiError::bad_request(format!(
                    "{label} must be a local root session"
                )));
            }
        }
        if sender_session_id == target_session_id {
            return Err(ApiError::bad_request(
                "mailbox messages must target another session",
            ));
        }
        Ok((
            inner.sessions[sender_index].session.name.clone(),
            inner.sessions[target_index].session.name.clone(),
        ))
    }

    pub(crate) fn mailbox_participants_still_active(
        &self,
        sender_session_id: &str,
        target_session_id: &str,
    ) -> (bool, bool) {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let active = |session_id: &str| {
            inner.find_session_index(session_id).is_some_and(|index| {
                let record = &inner.sessions[index];
                !record.hidden
                    && record.is_local_session()
                    && record.session.parent_delegation_id.is_none()
                    && inner
                        .find_delegation_index_by_child_session_id(session_id)
                        .is_none()
            })
        };
        (active(sender_session_id), active(target_session_id))
    }

    pub(crate) fn requeue_rejected_mailbox_notification(
        &self,
        notification: &MailboxNotificationDelivery,
    ) -> Result<bool> {
        self.requeue_mailbox_notification_with_rejection(notification, false)
    }

    pub(crate) fn requeue_mailbox_notification_with_rejection(
        &self,
        notification: &MailboxNotificationDelivery,
        known_rejected: bool,
    ) -> Result<bool> {
        if MailboxRelayLocator::decode(&notification.mailbox_id, false)
            .map_err(|error| anyhow!(error.message))?
            .is_some()
        {
            return self.requeue_native_mailbox_relay_notification(notification, known_rejected);
        }
        let Some(storage_key) =
            self.local_mailbox_storage_key(&notification.session_id, &notification.mailbox_id)?
        else {
            return Ok(false);
        };
        let Some(wakeup) = self.mailbox_store.failed_mailbox_wakeup(
            &storage_key,
            &notification.mailbox_id,
            notification.through_sequence,
            notification.typed_test_request && known_rejected,
        )?
        else {
            return Ok(false);
        };
        let outcome = self.queue_mailbox_wakeups_for_session_outcome(
            &notification.session_id,
            vec![wakeup],
            MailboxWakeupRecovery::NeverWoken,
            true,
        )?;
        if outcome.accepted {
            self.mailbox_store.mark_failed_delivery_recovered_through(
                &storage_key,
                &notification.mailbox_id,
                notification.through_sequence,
            )?;
        }
        Ok(outcome.changed)
    }

    pub(crate) fn queue_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
    ) -> Result<bool> {
        Ok(self
            .queue_mailbox_wakeups_for_session_outcome(session_id, wakeups, recovery, false)?
            .changed)
    }

    pub(crate) fn queue_mailbox_wakeups_for_session_outcome(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
    ) -> Result<MailboxWakeQueueOutcome> {
        self.queue_mailbox_wakeups_for_binding_outcome(
            session_id,
            wakeups,
            recovery,
            promote_existing_to_front,
            None,
        )
    }

    pub(crate) fn queue_mailbox_wakeups_for_binding_outcome(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
        expected_binding: Option<&FederationMailboxBinding>,
    ) -> Result<MailboxWakeQueueOutcome> {
        self.queue_mailbox_wakeups_for_native_outcome(
            session_id,
            wakeups,
            recovery,
            promote_existing_to_front,
            expected_binding,
            None,
        )
    }

    pub(crate) fn queue_boot_all_unread_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
    ) -> Result<BootAllUnreadWakeOutcome> {
        let mut pending_row_proof: Option<Option<PendingBootAllUnreadFence>> = None;
        let _outcome = self.queue_mailbox_wakeups_for_native_outcome_inner(
            session_id,
            wakeups,
            MailboxWakeupRecovery::AllUnreadAfterBoot,
            false,
            None,
            None,
            Some(&mut pending_row_proof),
        )?;
        if let Some(pending) = pending_row_proof {
            Ok(BootAllUnreadWakeOutcome::PendingRowProof(pending))
        } else {
            Ok(BootAllUnreadWakeOutcome::Completed)
        }
    }

    pub(crate) fn queue_mailbox_wakeups_for_native_outcome(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
        expected_binding: Option<&FederationMailboxBinding>,
        expected_relay: Option<(
            &MailboxRelayPrincipal,
            Option<&FederationLinkLease>,
            &FederationPeerSnapshot,
        )>,
    ) -> Result<MailboxWakeQueueOutcome> {
        self.queue_mailbox_wakeups_for_native_outcome_inner(
            session_id,
            wakeups,
            recovery,
            promote_existing_to_front,
            expected_binding,
            expected_relay,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn queue_mailbox_wakeups_for_native_outcome_inner(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
        expected_binding: Option<&FederationMailboxBinding>,
        expected_relay: Option<(
            &MailboxRelayPrincipal,
            Option<&FederationLinkLease>,
            &FederationPeerSnapshot,
        )>,
        pending_row_proof_out: Option<&mut Option<Option<PendingBootAllUnreadFence>>>,
    ) -> Result<MailboxWakeQueueOutcome> {
        let mut owned_wakeups = Vec::with_capacity(wakeups.len());
        for wakeup in wakeups {
            let key = if let Some((principal, _, _)) = expected_relay {
                Some(principal.participant_key())
            } else {
                self.local_mailbox_storage_key(session_id, &wakeup.mailbox_id)?
            };
            if expected_binding
                .is_some_and(|binding| key.as_ref() != Some(&binding.participant_key()))
            {
                continue;
            }
            // Queue insertion retains its root/lease guards below. A missing
            // store row must not change accepted carrier ordering; only a
            // proven storage owner may receive the recovery bookkeeping.
            let segment = if let Some((principal, _, _)) = expected_relay
                && !wakeup.typed_test_request
                && let Some(locator) = MailboxRelayLocator::decode(&wakeup.mailbox_id, false)
                    .map_err(|error| anyhow!(error.message))?
            {
                MailboxRelayWakeSegment::read(
                    &*self.mailbox_store.connection()?,
                    principal,
                    &locator.id,
                    wakeup.sequence,
                )?
            } else if expected_relay.is_none()
                && !wakeup.typed_test_request
                && let Some(key) = &key
            {
                MailboxRelayWakeSegment::local(
                    &*self.mailbox_store.connection()?,
                    key,
                    &wakeup.mailbox_id,
                    wakeup.sequence,
                )?
            } else {
                MailboxRelayWakeSegment::default()
            };
            owned_wakeups.push((wakeup, key, segment));
        }
        let wakeups = owned_wakeups;
        if wakeups.is_empty() {
            if recovery == MailboxWakeupRecovery::AllUnreadAfterBoot {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                inner.boot_all_unread_row_proofs.remove(session_id);
            }
            return Ok(MailboxWakeQueueOutcome::default());
        }

        let mut prefix_refreshes = 0;
        let budget_clock = (recovery == MailboxWakeupRecovery::AllUnreadAfterBoot)
            .then(|| self.engram_budget_clock());
        loop {
            // Queue eligibility includes relay authority, unlike the generic
            // delivery-state predicate. Observe it off-lock through the dispatch
            // owner; an unrelated fenced carrier remains owed but cannot trap a
            // new runnable wake. This observation grants no dispatch authority.
            let observed_prefix = if promote_existing_to_front {
                Vec::new()
            } else {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner
                    .find_session_index(session_id)
                    .map(|index| mailbox_fifo_prefix(&inner, index))
                    .unwrap_or_default()
            };
            let relay_candidates = observed_prefix
                .iter()
                .filter_map(|(id, source)| {
                    let (mailbox, sequence) = source.as_ref()?;
                    mailbox.starts_with("relay-mailbox-").then(|| {
                        (
                            id.clone(),
                            MailboxNotificationDelivery {
                                typed_test_request: false,
                                session_id: session_id.to_owned(),
                                mailbox_id: mailbox.clone(),
                                through_sequence: *sequence,
                            },
                        )
                    })
                })
                .map(|(id, notification)| {
                    let authority = self.prepare_mailbox_relay_dispatch_authority(&notification);
                    (id, notification, authority)
                })
                .collect::<Vec<_>>();
            #[cfg(test)]
            if let Some(hook) =
                TEST_MAILBOX_AFTER_PREFIX_OBSERVATION.with(|hook| hook.borrow_mut().take())
            {
                hook();
            }
            let relay_link = expected_relay
                .and_then(|(_, lease, _)| lease)
                .map(|lease| {
                    let guard = lease
                        .channel
                        .state
                        .lock()
                        .expect("federation link mutex poisoned");
                    if guard.incarnation.as_deref() != Some(lease.incarnation.as_str())
                        || guard.recorded_incarnation.as_deref() != Some(lease.incarnation.as_str())
                    {
                        return Err(relay_store_error(
                            "native mailbox notification link changed",
                        ));
                    }
                    Ok(guard)
                })
                .transpose()?;
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_visible_session_index(session_id) else {
                return Ok(MailboxWakeQueueOutcome::default());
            };
            if let Some((principal, lease, peer)) = expected_relay {
                let current = federation_snapshot_locked(&inner, &peer.peer.host_id)
                    .map_err(|error| relay_store_error(&error.message))?;
                if !mailbox_relay_peer_current_locked(&inner, &current, peer.enrollment_generation)
                    || !same_mailbox_relay_enrollment(peer, &current)
                {
                    return Err(relay_store_error(
                        "native relay wake enrollment changed before queue admission",
                    ));
                }
                if !inner.preferences.federation.enabled
                    || principal.native_session_id != session_id
                    || inner.federation.local.as_ref() != Some(&principal.host)
                    || inner.sessions[index].federation_native_creation_id
                        != principal.native_creation_id
                {
                    return Ok(MailboxWakeQueueOutcome::default());
                }
                if let Some(lease) = lease {
                    self.refresh_federation_transport_snapshot_locked(
                        &inner,
                        &lease.channel.transport_basis(),
                        &lease.incarnation,
                    )
                    .map_err(|error| relay_store_error(&error.message))?;
                }
            }
            if let Some(binding) = expected_binding {
                // Revalidate while applying the queue change, after all store I/O.
                // A delayed committed wake never targets a recreated native root.
                if inner.sessions[index].mailbox_binding() != Some(binding)
                    || inner
                        .federation
                        .mailbox_directory
                        .get(&binding.participant_key())
                        .is_none_or(|row| {
                            row.binding != *binding
                                || !federation_mailbox_participant_current_locked(&inner, row)
                        })
                {
                    return Ok(MailboxWakeQueueOutcome::default());
                }
            }
            if !inner.sessions[index].is_local_session()
                || inner.sessions[index].session.parent_delegation_id.is_some()
                || inner
                    .find_delegation_index_by_child_session_id(session_id)
                    .is_some()
            {
                return Ok(MailboxWakeQueueOutcome::default());
            }

            if !promote_existing_to_front && mailbox_fifo_prefix(&inner, index) != observed_prefix {
                // Releasing both guards is essential: preparing a newly exposed
                // carrier performs store I/O and takes the dispatch owner's locks.
                drop(inner);
                drop(relay_link);
                prefix_refreshes += 1;
                if prefix_refreshes >= 3 {
                    // No queue mutation occurred. The durable producer retains
                    // its unconfirmed wake and can retry through its existing owner.
                    return Err(anyhow!(
                        "mailbox queue changed during FIFO admission; wake remains owed"
                    ));
                }
                continue;
            }
            let fenced_relays = relay_candidates
                .iter()
                .filter_map(|(id, notification, authority)| {
                    let fenced = match authority {
                        Ok(Some(authority)) => {
                            mailbox_fifo_authority_is_fenced(authority.validate_locked(&inner))
                        }
                        Ok(None) => false,
                        Err(error) if error.status.is_client_error() => true,
                        Err(error) => {
                            eprintln!(
                                "mailbox> FIFO authority observation unavailable: {}",
                                mailbox_preview(&error.message)
                            );
                            false
                        }
                    };
                    fenced.then(|| {
                        (
                            id.as_str(),
                            notification.mailbox_id.as_str(),
                            notification.through_sequence,
                        )
                    })
                })
                .collect::<Vec<_>>();
            let mut changed = false;
            let original_record = (recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !wakeups.is_empty())
            .then(|| inner.sessions[index].clone());
            let mut recovered_through = Vec::with_capacity(wakeups.len());
            for (wakeup, storage_key, segment) in wakeups {
                let stored_typed = wakeup.typed_test_request;
                let runtime_typed = stored_typed
                    && (expected_relay.is_some()
                        || inner.sessions[index].session.agent == Agent::Codex);
                if inner.sessions[index]
                    .cancelled_typed_mailbox_messages
                    .contains(&wakeup.message_id)
                {
                    continue;
                }
                recovered_through.push((
                    wakeup.mailbox_id.clone(),
                    wakeup.message_id.clone(),
                    wakeup.sequence,
                    storage_key,
                    stored_typed,
                    runtime_typed,
                    segment,
                ));
                if inner.sessions[index]
                    .active_turn_mailbox_notification
                    .as_ref()
                    .is_some_and(|active| {
                        active.mailbox_id == wakeup.mailbox_id
                            && active.typed_test_request == runtime_typed
                            && if stored_typed {
                                active.through_sequence == wakeup.sequence
                            } else {
                                active.through_sequence >= wakeup.sequence
                                    && segment.contains(active.through_sequence)
                            }
                    })
                {
                    // A successor turn already owns this mailbox boundary. The
                    // failed delivery is covered, but queuing it again would
                    // duplicate the live wake after the terminal transition.
                    continue;
                }
                let text = if wakeup.unread_count == 0 {
                    mailbox_continuation_notification_text(
                        &wakeup.mailbox_id,
                        wakeup.sequence,
                        &wakeup.sender_name,
                        wakeup.topic.as_deref(),
                    )
                } else {
                    mailbox_notification_text(
                        &wakeup.mailbox_id,
                        wakeup.unread_count,
                        wakeup.sequence,
                        &wakeup.sender_name,
                        wakeup.topic.as_deref(),
                    )
                };
                let source = MessageSource::mailbox(
                    wakeup.sender_session_id,
                    wakeup.sender_name,
                    MailboxMessageSource {
                        mailbox_id: wakeup.mailbox_id.clone(),
                        message_id: wakeup.message_id,
                        sequence: wakeup.sequence,
                        unread_count: wakeup.unread_count,
                    },
                );
                // Inspect the session read-only before mutating so an identical
                // deduplicated or unchanged coalesced carrier does not advance
                // `mutation_stamp` and invalidate a reusable own-row proof.
                let record = &inner.sessions[index];
                if stored_typed
                    && record.queued_prompts.iter().any(|queued| {
                        (queued.source == QueuedPromptSource::TypedMailbox) == runtime_typed
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .zip(source.mailbox.as_ref())
                                .is_some_and(|(saved, incoming)| {
                                    saved.mailbox_id == incoming.mailbox_id
                                        && saved.message_id == incoming.message_id
                                        && saved.sequence == incoming.sequence
                                })
                    })
                {
                    continue;
                }
                // A retained request is immutable, but it still covers its original
                // boundary. Recovery of that same wake must not append a duplicate.
                if !stored_typed
                    && record.queued_prompts.iter().any(|queued| {
                        queued.has_stored_history()
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|mailbox| {
                                    mailbox.mailbox_id == wakeup.mailbox_id
                                        && segment.contains(mailbox.sequence)
                                        && relay_wake_covers_boundary(
                                            queued,
                                            mailbox.sequence,
                                            wakeup.sequence,
                                            false,
                                        )
                                })
                    })
                {
                    continue;
                }
                // An entry enqueued with a durability prerequisite keeps the
                // content proven durable; it is never rewritten as a wake.
                if !stored_typed {
                    let durability_holds = &record.queued_prompt_durability_holds;
                    let following = record
                        .queued_prompts
                        .iter()
                        .position(|queued| {
                            queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|source| {
                                    source.mailbox_id == wakeup.mailbox_id
                                        && source.sequence > wakeup.sequence
                                        && (queued.source == QueuedPromptSource::TypedMailbox
                                            || !segment.contains(source.sequence))
                                })
                        })
                        .unwrap_or(record.queued_prompts.len());
                    let coalescing_floor = record
                        .queued_prompts
                        .iter()
                        .take(following)
                        .rposition(|queued| {
                            queued.source == QueuedPromptSource::TypedMailbox
                                || queued
                                    .pending_prompt
                                    .source
                                    .as_ref()
                                    .and_then(|source| source.mailbox.as_ref())
                                    .is_some_and(|mailbox| {
                                        mailbox.mailbox_id == wakeup.mailbox_id
                                            && !segment.contains(mailbox.sequence)
                                    })
                        })
                        .map_or(0, |position| position + 1);
                    if let Some((existing_index, existing)) = record
                        .queued_prompts
                        .iter()
                        .enumerate()
                        .take(following)
                        .skip(coalescing_floor)
                        .find(|(_, queued)| {
                            !queued.has_stored_history()
                                && !durability_holds.contains_key(&queued.pending_prompt.id)
                                && queued
                                    .pending_prompt
                                    .source
                                    .as_ref()
                                    .and_then(|candidate| candidate.mailbox.as_ref())
                                    .is_some_and(|mailbox| {
                                        mailbox.mailbox_id == wakeup.mailbox_id
                                            && segment.contains(mailbox.sequence)
                                    })
                        })
                    {
                        let existing_sequence = existing
                            .pending_prompt
                            .source
                            .as_ref()
                            .and_then(|candidate| candidate.mailbox.as_ref())
                            .map_or(0, |mailbox| mailbox.sequence);
                        // A narrower recovery query can legitimately find an older
                        // never-woken row while a newer wake is already queued.
                        // The existing wake covers that row; never regress the
                        // prompt's receipt metadata to the older sequence.
                        let needs_content_update = existing_sequence <= wakeup.sequence
                            && (existing.pending_prompt.text != text
                                || existing.pending_prompt.source.as_ref() != Some(&source));
                        // Like an Engram-retained head, a head held for its
                        // durability acknowledgement is never overtaken.
                        let can_promote = promote_existing_to_front
                            && existing_index != 0
                            && !record
                                .queued_prompts
                                .front()
                                .is_some_and(QueuedPromptRecord::has_stored_history)
                            && !queued_head_held_for_durability(record);
                        if !needs_content_update && !can_promote {
                            continue;
                        }
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        let mut existing = record
                            .queued_prompts
                            .remove(existing_index)
                            .expect("queued mailbox index should remain valid");
                        if needs_content_update {
                            existing.pending_prompt.timestamp = stamp_now();
                            existing.pending_prompt.text = text;
                            existing.pending_prompt.source = Some(source);
                            changed = true;
                        }
                        if can_promote {
                            record.queued_prompts.push_front(existing);
                            changed = true;
                        } else {
                            record.queued_prompts.insert(existing_index, existing);
                        }
                        continue;
                    }
                }

                let prompt_id = inner.next_message_id();
                let mut insert_at = mailbox_fifo_protected_floor(&inner, index);
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                // New arrivals join the leading runnable mailbox run in FIFO
                // order. A user prompt or protected entry remains a barrier.
                // Failed-delivery recovery still restores the dispatched carrier
                // ahead of its successors, as the existing recovery owner requires.
                if !promote_existing_to_front {
                    while record.queued_prompts.get(insert_at).is_some_and(|queued| {
                        mailbox_fifo_entry_is_runnable(record, queued)
                            && !queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|mailbox| {
                                    (mailbox.mailbox_id == wakeup.mailbox_id
                                        && mailbox.sequence > wakeup.sequence
                                        && (stored_typed
                                            || queued.source == QueuedPromptSource::TypedMailbox
                                            || !segment.contains(mailbox.sequence)))
                                        || fenced_relays.iter().any(|(id, name, sequence)| {
                                            *id == queued.pending_prompt.id
                                                && *name == mailbox.mailbox_id
                                                && *sequence == mailbox.sequence
                                        })
                                })
                    }) {
                        insert_at += 1;
                    }
                }
                record.queued_prompts.insert(
                    insert_at,
                    QueuedPromptRecord {
                        engram_ordinary_handoff: false,
                        engram_waiting: false,
                        promoted_message_index: None,
                        promotion_disposition_known: true,
                        engram_bind: None,
                        engram_evaluate: None,
                        engram_interrupted: false,
                        source: if runtime_typed {
                            QueuedPromptSource::TypedMailbox
                        } else {
                            QueuedPromptSource::Mailbox
                        },
                        attachments: Vec::new(),
                        pending_prompt: PendingPrompt {
                            engram_interrupted: false,
                            is_engram_retained: false,
                            attachments: Vec::new(),
                            id: prompt_id,
                            timestamp: stamp_now(),
                            text,
                            expanded_text: None,
                            source: Some(source),
                        },
                    },
                );
                changed = true;
            }
            let mut relay_owner = None;
            let mut local_head_owner = None;
            if let Some((principal, _, _)) = expected_relay {
                for (mailbox, _, sequence, _, _stored_typed, runtime_typed, segment) in
                    &recovered_through
                {
                    let Some(locator) = MailboxRelayLocator::decode(mailbox, false)
                        .map_err(|error| anyhow!(error.message))?
                    else {
                        continue;
                    };
                    let record = &inner.sessions[index];
                    let covered = record.queued_prompts.iter().any(|queued| {
                        queued
                            .pending_prompt
                            .source
                            .as_ref()
                            .and_then(|source| source.mailbox.as_ref())
                            .is_some_and(|source| {
                                source.mailbox_id == *mailbox
                                    && segment.contains(source.sequence)
                                    && relay_wake_covers_boundary(
                                        queued,
                                        source.sequence,
                                        *sequence,
                                        *runtime_typed,
                                    )
                            })
                    });
                    if covered {
                        // Record before releasing the same lock that first exposes
                        // the cancellable carrier, even if either later write fails.
                        self.mailbox_store.note_live_mailbox_relay_queued(
                            principal,
                            &locator.id,
                            *sequence,
                        );
                        relay_owner = relay_owner.or_else(|| {
                            MailboxRelayDrainOwner::capture_boundary(
                                record,
                                &locator.home,
                                &locator.id,
                                *sequence,
                                *runtime_typed,
                                *segment,
                                self.federation_executor_wake_signal.clone(),
                            )
                        });
                        if relay_owner.is_none() {
                            // A relay joining behind a dormant local mailbox must
                            // drive that exact head, not bypass it or a user barrier.
                            local_head_owner = local_mailbox_head_for_relay(
                                record,
                                &locator.home,
                                &locator.id,
                                *sequence,
                                *runtime_typed,
                                *segment,
                            );
                        }
                    }
                }
            }
            let mut async_boot_row_proof: Option<(
                u64,
                crate::persist::PersistSessionWriteStamp,
                std::time::Instant,
                crate::engram::host_adapter::EngramBudgetClock,
                std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
            )> = None;
            let mut boot_row_proof_already_in_flight = false;
            if recovery == MailboxWakeupRecovery::AllUnreadAfterBoot {
                let local_boundaries: Vec<crate::turn::BootAllUnreadRecoveredBoundary> =
                    if expected_relay.is_none() {
                        recovered_through
                            .iter()
                            .filter_map(
                                |(
                                    mailbox_id,
                                    message_id,
                                    sequence,
                                    storage_key,
                                    stored_typed,
                                    runtime_typed,
                                    segment,
                                )| {
                                    storage_key.as_ref().map(|storage_key| {
                                        crate::turn::BootAllUnreadRecoveredBoundary {
                                            mailbox_id: mailbox_id.clone(),
                                            message_id: message_id.clone(),
                                            sequence: *sequence,
                                            storage_key: storage_key.clone(),
                                            stored_typed: *stored_typed,
                                            runtime_typed: *runtime_typed,
                                            segment: *segment,
                                        }
                                    })
                                },
                            )
                            .collect()
                    } else {
                        Vec::new()
                    };
                if local_boundaries.is_empty() {
                    inner.boot_all_unread_row_proofs.remove(session_id);
                    if changed {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.sync_queue_layout();
                        #[cfg(test)]
                        let injected_commit_error =
                            TEST_WAKE_QUEUE_COMMIT_FAULT_HOOK.with(|slot| {
                                slot.borrow_mut()
                                    .as_mut()
                                    .and_then(|hook| hook(session_id, recovery))
                            });
                        #[cfg(not(test))]
                        let injected_commit_error: Option<anyhow::Error> = None;
                        let commit_result = match injected_commit_error {
                            Some(err) => Err(err),
                            None => {
                                self.commit_session_locked_with_dispatch(&mut inner, session_id)
                            }
                        };
                        if let Err(err) = commit_result {
                            if let Some(original) = original_record {
                                inner.sessions[index] = original;
                                inner.stamp_session_at_index(index);
                            }
                            return Err(err);
                        }
                    }
                } else {
                    let clock = budget_clock
                        .clone()
                        .unwrap_or_else(|| inner.engram_budget_clock_snapshot());
                    let now = clock.now();
                    let current_stamp =
                        crate::persist::PersistSessionWriteStamp::capture(&inner.sessions[index]);
                    let current_bound_carriers: Vec<crate::turn::BootAllUnreadProvedBoundary> =
                        local_boundaries
                            .iter()
                            .filter_map(|boundary| {
                                capture_boot_all_unread_carrier_locked(
                                    &inner.sessions[index],
                                    boundary,
                                )
                            })
                            .collect();
                    let all_local_boundaries_bound =
                        current_bound_carriers.len() == local_boundaries.len();
                    // Reuse an earlier own-row proof across `mark` failures ONLY
                    // when no queue change occurred, the current session write
                    // stamp is still covered by `proven_minimum`, AND every
                    // boundary in this batch is backed by the exact same proved
                    // carrier (session, storage_key, segment, typed, prompt/active
                    // identity, and range).
                    let already_proven = !changed
                        && all_local_boundaries_bound
                        && inner
                            .boot_all_unread_row_proofs
                            .get(session_id)
                            .is_some_and(|proof| {
                                proof.in_flight.is_none()
                                    && proof.proven_minimum.as_ref().is_some_and(|proven| {
                                        proven.covers(&proof.required_minimum)
                                            && proven.covers(&current_stamp)
                                    })
                                    && current_bound_carriers
                                        .iter()
                                        .all(|b| proof.proven_boundaries.contains(b))
                            });
                    // Keep an active in-flight proof untouched (without shifting
                    // its target on unrelated stamp changes) ONLY when every
                    // current boundary/carrier is already bound in that attempt.
                    // Any new or changed carrier starts a fresh attempt.
                    let active_in_flight = !changed
                        && all_local_boundaries_bound
                        && inner
                            .boot_all_unread_row_proofs
                            .get(session_id)
                            .and_then(|proof| proof.in_flight.as_ref())
                            .is_some_and(|attempt| {
                                now < attempt.deadline
                                    && current_bound_carriers
                                        .iter()
                                        .all(|b| attempt.bound_carriers.contains(b))
                            });
                    if active_in_flight {
                        // One active proof per session: keep the existing
                        // `AllUnreadMailbox` hold without spawning duplicates.
                        inner
                            .boot_mailbox_recovery_failed_sessions
                            .entry(session_id.to_owned())
                            .or_insert_with(|| crate::turn::BootSessionRecoveryHold {
                                phase: crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox,
                                reason: "awaiting own-row persistence proof".to_owned(),
                                proof_ready_for_release: false,
                            });
                        boot_row_proof_already_in_flight = true;
                    } else if !already_proven {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        if changed {
                            // Recovery may move a live wake or insert one before history.
                            record.sync_queue_layout();
                        } else {
                            // Deduplicated carrier with no proven own-row cut
                            // still needs a session stamp so the writer
                            // validates and commits this row before recovery
                            // marks `recoveredWake`.
                            inner.stamp_session_at_index(index);
                        }
                        #[cfg(test)]
                        let injected_commit_error =
                            TEST_WAKE_QUEUE_COMMIT_FAULT_HOOK.with(|slot| {
                                slot.borrow_mut()
                                    .as_mut()
                                    .and_then(|hook| hook(session_id, recovery))
                            });
                        #[cfg(not(test))]
                        let injected_commit_error: Option<anyhow::Error> = None;
                        let commit_result = match injected_commit_error {
                            Some(err) => Err(err),
                            None => {
                                self.commit_session_locked_with_dispatch(&mut inner, session_id)
                            }
                        };
                        match commit_result {
                            Err(err) => {
                                if changed && let Some(original) = original_record {
                                    inner.sessions[index] = original;
                                    inner.stamp_session_at_index(index);
                                }
                                return Err(err);
                            }
                            Ok((_, crate::state::sse_broadcast::PersistDispatch::Synchronous)) => {
                                // Synchronous own-row commit already proved
                                // this session's row saved on SQLite; no extra
                                // fence. Retain the proven stamp and exact
                                // bound carriers in case marking `recoveredWake`
                                // fails and retries.
                                let proven = crate::persist::PersistSessionWriteStamp::capture(
                                    &inner.sessions[index],
                                );
                                let post_commit_bound_carriers: Vec<
                                    crate::turn::BootAllUnreadProvedBoundary,
                                > = local_boundaries
                                    .iter()
                                    .filter_map(|boundary| {
                                        capture_boot_all_unread_carrier_locked(
                                            &inner.sessions[index],
                                            boundary,
                                        )
                                    })
                                    .collect();
                                let all_bound =
                                    post_commit_bound_carriers.len() == local_boundaries.len();
                                inner.boot_all_unread_row_proofs.insert(
                                    session_id.to_owned(),
                                    crate::turn::BootAllUnreadRowProofState {
                                        required_minimum: proven.clone(),
                                        proven_minimum: all_bound.then_some(proven),
                                        proven_boundaries: post_commit_bound_carriers,
                                        last_settled_attempt_id: None,
                                        in_flight: None,
                                    },
                                );
                            }
                            Ok((
                                _,
                                crate::state::sse_broadcast::PersistDispatch::BackgroundQueued,
                            )) => {
                                let minimum = crate::persist::PersistSessionWriteStamp::capture(
                                    &inner.sessions[index],
                                );
                                let post_commit_bound_carriers = local_boundaries
                                    .iter()
                                    .filter_map(|boundary| {
                                        capture_boot_all_unread_carrier_locked(
                                            &inner.sessions[index],
                                            boundary,
                                        )
                                    })
                                    .collect();
                                inner.next_boot_all_unread_proof_attempt_id = inner
                                    .next_boot_all_unread_proof_attempt_id
                                    .saturating_add(1);
                                let attempt_id = inner.next_boot_all_unread_proof_attempt_id;
                                let deadline =
                                    now + crate::prompt_queue::HUMAN_PROMPT_PERSISTENCE_BUDGET;
                                // Install both the `AllUnreadMailbox` hold and
                                // attempt identity under `StateInner` BEFORE
                                // dropping the lock or sending the fence so no
                                // early callback can race ahead of registration.
                                inner.boot_all_unread_row_proofs.insert(
                                    session_id.to_owned(),
                                    crate::turn::BootAllUnreadRowProofState {
                                        required_minimum: minimum.clone(),
                                        proven_minimum: None,
                                        proven_boundaries: Vec::new(),
                                        last_settled_attempt_id: None,
                                        in_flight: Some(crate::turn::BootAllUnreadProofAttempt {
                                            attempt_id,
                                            minimum: minimum.clone(),
                                            deadline,
                                            recovered_through: local_boundaries,
                                            bound_carriers: post_commit_bound_carriers,
                                        }),
                                    },
                                );
                                inner.boot_mailbox_recovery_failed_sessions.insert(
                                    session_id.to_owned(),
                                    crate::turn::BootSessionRecoveryHold {
                                        phase:
                                            crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox,
                                        reason: "awaiting own-row persistence proof".to_owned(),
                                        proof_ready_for_release: false,
                                    },
                                );
                                async_boot_row_proof = Some((
                                    attempt_id,
                                    minimum,
                                    deadline,
                                    clock,
                                    inner.persist_tick_signal.clone(),
                                ));
                            }
                        }
                    }
                }
            } else if changed {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                // Recovery may move a live wake or insert one before history.
                record.sync_queue_layout();
                #[cfg(test)]
                let injected_commit_error = TEST_WAKE_QUEUE_COMMIT_FAULT_HOOK.with(|slot| {
                    slot.borrow_mut()
                        .as_mut()
                        .and_then(|hook| hook(session_id, recovery))
                });
                #[cfg(not(test))]
                let injected_commit_error: Option<anyhow::Error> = None;
                let commit_result = match injected_commit_error {
                    Some(err) => Err(err),
                    None => self.commit_locked(&mut inner).map(|_| ()),
                };
                if let Err(err) = commit_result {
                    if let Some(original) = original_record {
                        inner.sessions[index] = original;
                        inner.stamp_session_at_index(index);
                    }
                    return Err(err);
                }
            }
            drop(inner);
            drop(relay_link);
            if let Some((attempt_id, minimum, deadline, clock, persist_tick_signal)) =
                async_boot_row_proof
            {
                let pending_fence = self.dispatch_boot_all_unread_row_proof_fence(
                    session_id,
                    attempt_id,
                    minimum,
                    deadline,
                    clock,
                    persist_tick_signal,
                );
                if let Some(pending) = pending_row_proof_out {
                    *pending = Some(Some(pending_fence));
                }
                return Ok(MailboxWakeQueueOutcome {
                    accepted: true,
                    changed,
                    relay_owner,
                    local_head_owner,
                });
            }
            if boot_row_proof_already_in_flight {
                if let Some(pending) = pending_row_proof_out {
                    *pending = Some(None);
                }
                return Ok(MailboxWakeQueueOutcome {
                    accepted: true,
                    changed,
                    relay_owner,
                    local_head_owner,
                });
            }
            for (mailbox_id, _, sequence, storage_key, _, _, _) in recovered_through {
                if expected_relay.is_some() {
                    continue;
                }
                let Some(storage_key) = storage_key else {
                    continue;
                };
                #[cfg(test)]
                {
                    let mark_hook = Self::clone_test_wake_queue_mark_fault_hook();
                    let injected_mark_error = mark_hook.and_then(|hook| {
                        hook.lock().expect("mark fault hook mutex poisoned")(
                            session_id,
                            &mailbox_id,
                            recovery,
                        )
                    });
                    if let Some(err) = injected_mark_error {
                        return Err(err);
                    }
                }
                self.mailbox_store.mark_notifications_recovered_through(
                    &storage_key,
                    &mailbox_id,
                    sequence,
                    recovery,
                )?;
            }
            return Ok(MailboxWakeQueueOutcome {
                accepted: true,
                changed,
                relay_owner,
                local_head_owner,
            });
        }
    }

    fn dispatch_boot_all_unread_row_proof_fence(
        &self,
        session_id: &str,
        attempt_id: u64,
        minimum: crate::persist::PersistSessionWriteStamp,
        deadline: std::time::Instant,
        clock: crate::engram::host_adapter::EngramBudgetClock,
        persist_tick_signal: std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
    ) -> PendingBootAllUnreadFence {
        let (fence, waiter) = crate::persist::PersistFence::new_with_clock(
            crate::persist::PersistFenceTarget::HumanPromptRow {
                session_id: session_id.to_owned(),
                minimum,
            },
            deadline,
            clock,
        );
        let settled =
            std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let settled_signal = BootAllUnreadSettledSignal(settled.clone());
        let state = self.clone();
        let sid = session_id.to_owned();
        #[cfg(test)]
        let mark_hook = Self::clone_test_wake_queue_mark_fault_hook();
        #[cfg(test)]
        let result_hook =
            TEST_BOOT_ALL_UNREAD_ROW_PROOF_RESULT_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let durability_result_hook =
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let durability_after_settle_hook =
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| slot.borrow().clone());
        let fence = fence.on_resolved(move |result| {
            {
                let mut tick = persist_tick_signal
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *tick = tick.wrapping_add(1);
                persist_tick_signal.1.notify_all();
            }
            let settlement_lifetime = state.persist_settlement_lifetime.clone();
            let log_sid = sid.clone();
            #[cfg(test)]
            let mark_hook = mark_hook;
            #[cfg(test)]
            let result_hook = result_hook;
            #[cfg(test)]
            let durability_result_hook = durability_result_hook;
            #[cfg(test)]
            let durability_after_settle_hook = durability_after_settle_hook;
            match settlement_lifetime.spawn("boot-all-unread-row-proof", move || {
                let _settled = settled_signal;
                #[cfg(test)]
                {
                    crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK
                        .with(|slot| *slot.borrow_mut() = durability_result_hook);
                    crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                        .with(|slot| *slot.borrow_mut() = durability_after_settle_hook);
                }
                #[cfg(test)]
                let result = if let Some(hook) = result_hook {
                    hook(&sid, attempt_id, result)
                } else {
                    result
                };
                #[cfg(test)]
                state.settle_boot_all_unread_row_proof(&sid, attempt_id, result, mark_hook);
                #[cfg(not(test))]
                state.settle_boot_all_unread_row_proof(&sid, attempt_id, result);
                #[cfg(test)]
                {
                    crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK
                        .with(|slot| *slot.borrow_mut() = None);
                    crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                        .with(|slot| *slot.borrow_mut() = None);
                }
            }) {
                Ok(true) => {}
                Ok(false) => eprintln!(
                    "mailbox> suppressed boot own-row durability settlement for `{log_sid}` during persist shutdown; session stays held"
                ),
                Err(error) => eprintln!(
                    "mailbox> could not start boot own-row durability settlement thread for `{log_sid}`; session stays held: {error}"
                ),
            }
        });
        if self
            .persist_tx
            .send(crate::PersistRequest::Fence(Box::new(fence)))
            .is_err()
        {
            // Dropping the unsent fence already invoked `on_resolved` with
            // `WorkerStopped` when settlement spawning is open; when spawning
            // has closed or failed, settle synchronously off-lock so `in_flight`
            // clears for the synchronous retry fallback.
            #[cfg(test)]
            self.settle_boot_all_unread_row_proof(
                session_id,
                attempt_id,
                Err(crate::persist::PersistFenceError::WorkerStopped),
                Self::clone_test_wake_queue_mark_fault_hook(),
            );
            #[cfg(not(test))]
            self.settle_boot_all_unread_row_proof(
                session_id,
                attempt_id,
                Err(crate::persist::PersistFenceError::WorkerStopped),
            );
        }
        PendingBootAllUnreadFence {
            session_id: session_id.to_owned(),
            waiter,
            settled,
        }
    }

    pub(crate) fn mark_mailbox_notification_delivered(
        &self,
        notification: &MailboxNotificationDelivery,
    ) {
        if matches!(
            MailboxRelayLocator::decode(&notification.mailbox_id, false),
            Ok(Some(_))
        ) {
            if let Err(error) = self.mark_native_mailbox_relay_handoff(notification) {
                eprintln!("native mailbox relay handoff metadata remains unsettled: {error:#}");
            }
            return;
        }
        let storage_key = match self
            .local_mailbox_storage_key(&notification.session_id, &notification.mailbox_id)
        {
            Ok(Some(key)) => key,
            Ok(None) => return,
            Err(error) => {
                eprintln!("mailbox> failed selecting delivered notification owner: {error:#}");
                return;
            }
        };
        if let Err(err) = self.mailbox_store.mark_notifications_delivered_through(
            &storage_key,
            &notification.mailbox_id,
            notification.through_sequence,
        ) {
            eprintln!(
                "mailbox> failed marking notification delivered through #{} for `{}`: {err:#}",
                notification.through_sequence, notification.session_id
            );
        }
    }
}

pub(crate) fn capture_boot_all_unread_carrier_locked(
    record: &crate::state::SessionRecord,
    boundary: &crate::turn::BootAllUnreadRecoveredBoundary,
) -> Option<crate::turn::BootAllUnreadProvedBoundary> {
    if boundary.stored_typed
        && record
            .cancelled_typed_mailbox_messages
            .contains(&boundary.message_id)
    {
        return None;
    }
    if let Some(active) = record
        .active_turn_mailbox_notification
        .as_ref()
        .filter(|active| {
            active.mailbox_id == boundary.mailbox_id
                && active.typed_test_request == boundary.runtime_typed
                && if boundary.stored_typed {
                    active.through_sequence == boundary.sequence
                } else {
                    active.through_sequence >= boundary.sequence
                        && boundary.segment.contains(active.through_sequence)
                }
        })
    {
        return Some(crate::turn::BootAllUnreadProvedBoundary {
            session_id: record.session.id.clone(),
            storage_key: boundary.storage_key.clone(),
            mailbox_id: boundary.mailbox_id.clone(),
            message_id: boundary.message_id.clone(),
            sequence: boundary.sequence,
            stored_typed: boundary.stored_typed,
            runtime_typed: boundary.runtime_typed,
            segment: boundary.segment,
            carrier: crate::turn::BootAllUnreadCarrierIdentity::ActiveTurn {
                sequence: active.through_sequence,
            },
        });
    }
    for queued in &record.queued_prompts {
        let Some(mailbox) = queued
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
        else {
            continue;
        };
        let matches = (queued.source == QueuedPromptSource::TypedMailbox) == boundary.runtime_typed
            && mailbox.mailbox_id == boundary.mailbox_id
            && if boundary.stored_typed {
                mailbox.message_id == boundary.message_id && mailbox.sequence == boundary.sequence
            } else {
                mailbox.sequence >= boundary.sequence && boundary.segment.contains(mailbox.sequence)
            };
        if matches {
            return Some(crate::turn::BootAllUnreadProvedBoundary {
                session_id: record.session.id.clone(),
                storage_key: boundary.storage_key.clone(),
                mailbox_id: boundary.mailbox_id.clone(),
                message_id: boundary.message_id.clone(),
                sequence: boundary.sequence,
                stored_typed: boundary.stored_typed,
                runtime_typed: boundary.runtime_typed,
                segment: boundary.segment,
                carrier: crate::turn::BootAllUnreadCarrierIdentity::Queued {
                    prompt_id: queued.pending_prompt.id.clone(),
                    message_id: mailbox.message_id.clone(),
                    sequence: mailbox.sequence,
                },
            });
        }
    }
    None
}

pub(crate) fn proved_boundary_still_matches_locked(
    record: &crate::state::SessionRecord,
    proved: &crate::turn::BootAllUnreadProvedBoundary,
) -> bool {
    if record.session.id != proved.session_id {
        return false;
    }
    if proved.stored_typed
        && record
            .cancelled_typed_mailbox_messages
            .contains(&proved.message_id)
    {
        return false;
    }
    match &proved.carrier {
        crate::turn::BootAllUnreadCarrierIdentity::ActiveTurn { sequence } => record
            .active_turn_mailbox_notification
            .as_ref()
            .is_some_and(|active| {
                active.mailbox_id == proved.mailbox_id
                    && active.typed_test_request == proved.runtime_typed
                    && active.through_sequence == *sequence
                    && if proved.stored_typed {
                        active.through_sequence == proved.sequence
                    } else {
                        active.through_sequence >= proved.sequence
                            && proved.segment.contains(active.through_sequence)
                    }
            }),
        crate::turn::BootAllUnreadCarrierIdentity::Queued {
            prompt_id,
            message_id,
            sequence,
        } => record.queued_prompts.iter().any(|queued| {
            queued.pending_prompt.id == *prompt_id
                && (queued.source == QueuedPromptSource::TypedMailbox) == proved.runtime_typed
                && queued
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|source| source.mailbox.as_ref())
                    .is_some_and(|mailbox| {
                        mailbox.mailbox_id == proved.mailbox_id
                            && mailbox.message_id == *message_id
                            && mailbox.sequence == *sequence
                            && if proved.stored_typed {
                                mailbox.message_id == proved.message_id
                                    && mailbox.sequence == proved.sequence
                            } else {
                                mailbox.sequence >= proved.sequence
                                    && proved.segment.contains(mailbox.sequence)
                            }
                    })
        }),
    }
}

pub(crate) fn mailbox_notification_text(
    mailbox_id: &str,
    unread_count: u64,
    sequence: u64,
    sender_name: &str,
    topic: Option<&str>,
) -> String {
    // Display metadata is bounded and single-line; durable fields stay intact.
    // The protocol is taught by tools/help and managed instructions, not wakes.
    let sender_name = mailbox_preview(sender_name);
    let topic_line = topic.map_or(String::new(), |topic| {
        format!("Topic: {}\n", mailbox_preview(topic))
    });
    format!(
        "[TermAl mailbox notification]\n\
         Mailbox `{mailbox_id}` has {unread_count} unread message(s). Latest inbound: #{sequence} from {sender_name}.\n\
         {topic_line}Read: `termal_read_mailbox`; acknowledge after processing."
    )
}
