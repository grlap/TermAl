// Queueing a mailbox wake: the prompt that tells a session it has unread
// mail. Owns the disposition of a held or a queued wake, peer names and
// participant liveness, queueing wakeups for a session (plain, for a
// federation binding, for a native namespace), requeueing a rejected
// notification, marking a notification delivered and the notification
// text. Does not own revalidating queued wakes or recovering missed ones
// (wake_recovery.rs) or the store's wakeup reads (store_wakeups.rs).
// New file, split from mailboxes.rs.

use crate::federation_identity::FederationPeerSnapshot;
use crate::federation_link::FederationLinkLease;
use crate::federation_mailbox_bridge::mailbox_reference_handle;
use crate::federation_mailbox_identity::federation_mailbox_participant_current_locked;
use crate::federation_mailbox_protocol::FederationMailboxBinding;
use crate::federation_snapshots::federation_snapshot_locked;
use crate::mailbox_relay_dispatch::{
    MailboxRelayDrainOwner, local_mailbox_head_for_relay, mailbox_fifo_authority_is_fenced,
    mailbox_fifo_entry_is_runnable, mailbox_fifo_prefix, mailbox_fifo_protected_floor,
    mailbox_relay_peer_current_locked, relay_wake_covers_boundary,
};
use crate::mailbox_relay_protocol::{
    MailboxRelayLocator, MailboxRelayPrincipal, same_mailbox_relay_enrollment,
};
use crate::mailbox_relay_store::relay_store_error;
use crate::mailbox_relay_wakes::MailboxRelayWakeSegment;
#[cfg(test)]
use crate::mailboxes::TEST_MAILBOX_AFTER_PREFIX_OBSERVATION;
use crate::mailboxes::acknowledged_wake::mailbox_continuation_notification_text;
use crate::mailboxes::{
    MailboxUnreadWakeup, MailboxWakeQueueOutcome, MailboxWakeupRecovery, mailbox_preview,
};
use crate::queued_prompt_durability::queued_head_held_for_durability;
use crate::runtime::MailboxNotificationDelivery;
use crate::session_interaction::{QueuedPromptRecord, QueuedPromptSource, sync_pending_prompts};
use crate::state::AppState;
use crate::turns::stamp_now;
use crate::wire::{Agent, ApiError, SessionStatus};
use crate::wire_messages::{MailboxMessageSource, MessageSource, PendingPrompt};
use anyhow::{Result, anyhow};

impl AppState {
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
            return Ok(MailboxWakeQueueOutcome::default());
        }

        let mut prefix_refreshes = 0;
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
                    .map(|index| mailbox_fifo_prefix(&inner.sessions[index]))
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

            if !promote_existing_to_front
                && mailbox_fifo_prefix(&inner.sessions[index]) != observed_prefix
            {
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
            let mut recovered_through = Vec::with_capacity(wakeups.len());
            for (wakeup, storage_key, segment) in wakeups {
                let typed = wakeup.typed_test_request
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
                    wakeup.sequence,
                    storage_key,
                    typed,
                    segment,
                ));
                if inner.sessions[index]
                    .active_turn_mailbox_notification
                    .as_ref()
                    .is_some_and(|active| {
                        active.mailbox_id == wakeup.mailbox_id
                            && if typed {
                                active.typed_test_request
                                    && active.through_sequence == wakeup.sequence
                            } else {
                                !active.typed_test_request
                                    && active.through_sequence >= wakeup.sequence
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
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                if typed
                    && record.queued_prompts.iter().any(|queued| {
                        queued.source == QueuedPromptSource::TypedMailbox
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .zip(source.mailbox.as_ref())
                                .is_some_and(|(saved, incoming)| {
                                    saved.message_id == incoming.message_id
                                })
                    })
                {
                    continue;
                }
                // A retained request is immutable, but it still covers its original
                // boundary. Recovery of that same wake must not append a duplicate.
                if record.queued_prompts.iter().any(|queued| {
                    !typed
                        && queued.has_stored_history()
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
                                        typed,
                                    )
                            })
                }) {
                    continue;
                }
                // An entry enqueued with a durability prerequisite keeps the
                // content proven durable; it is never rewritten as a wake.
                let durability_holds = &record.queued_prompt_durability_holds;
                let following = record
                    .queued_prompts
                    .iter()
                    .position(|queued| {
                        queued.source == QueuedPromptSource::TypedMailbox
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|source| {
                                    source.mailbox_id == wakeup.mailbox_id
                                        && source.sequence > wakeup.sequence
                                })
                    })
                    .unwrap_or(record.queued_prompts.len());
                let coalescing_floor = record
                    .queued_prompts
                    .iter()
                    .take(following)
                    .rposition(|queued| queued.source == QueuedPromptSource::TypedMailbox)
                    .map_or(0, |position| position + 1);
                if let Some((existing_index, _)) = record
                    .queued_prompts
                    .iter()
                    .enumerate()
                    .take(following)
                    .skip(coalescing_floor)
                    .find(|(_, queued)| {
                        !typed
                            && !queued.has_stored_history()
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
                    let mut existing = record
                        .queued_prompts
                        .remove(existing_index)
                        .expect("queued mailbox index should remain valid");
                    let existing_sequence = existing
                        .pending_prompt
                        .source
                        .as_ref()
                        .and_then(|candidate| candidate.mailbox.as_ref())
                        .map_or(0, |mailbox| mailbox.sequence);
                    if existing_sequence > wakeup.sequence {
                        // A narrower recovery query can legitimately find an older
                        // never-woken row while a newer wake is already queued.
                        // The existing wake covers that row; never regress the
                        // prompt's receipt metadata to the older sequence.
                    } else if existing.pending_prompt.text != text
                        || existing.pending_prompt.source.as_ref() != Some(&source)
                    {
                        existing.pending_prompt.timestamp = stamp_now();
                        existing.pending_prompt.text = text;
                        existing.pending_prompt.source = Some(source);
                        changed = true;
                    }
                    // Like an Engram-retained head, a head held for its
                    // durability acknowledgement is never overtaken.
                    if promote_existing_to_front
                        && !record
                            .queued_prompts
                            .front()
                            .is_some_and(QueuedPromptRecord::has_stored_history)
                        && !queued_head_held_for_durability(record)
                    {
                        record.queued_prompts.push_front(existing);
                        changed |= existing_index != 0;
                    } else {
                        record.queued_prompts.insert(existing_index, existing);
                    }
                    continue;
                }

                let prompt_id = inner.next_message_id();
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let mut insert_at = mailbox_fifo_protected_floor(record);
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
                                        && (typed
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
                        source: if typed {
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
                for (mailbox, sequence, _, typed, segment) in &recovered_through {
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
                                        *typed,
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
                                *typed,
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
                                *typed,
                                *segment,
                            );
                        }
                    }
                }
            }
            if changed {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                sync_pending_prompts(record);
                self.commit_locked(&mut inner)?;
            }
            drop(inner);
            drop(relay_link);
            for (mailbox_id, sequence, storage_key, _, _) in recovered_through {
                if expected_relay.is_some() {
                    continue;
                }
                let Some(storage_key) = storage_key else {
                    continue;
                };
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
