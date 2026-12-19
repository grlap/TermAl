// Keeping queued mailbox wakes true and recovering missed ones. Owns
// revalidating the queue's head and the queued wakes against the durable
// participant cursor before dispatch, queueing again the wakes that were
// never delivered, and queueing unread wakes after boot. Does not own how
// a wake is queued (wake_queue.rs). New file, split from mailboxes.rs.

use crate::mailbox_relay::{MailboxRelayLocator, mailbox_relay_admission_held};
use crate::mailboxes::acknowledged_wake::rewrite_queued_wake_as_continuation;
use crate::mailboxes::wake_queue::{
    BootAllUnreadWakeOutcome, PendingBootAllUnreadFence, mailbox_notification_text,
    proved_boundary_still_matches_locked,
};
use crate::mailboxes::{FrontMailboxHead, FrontMailboxRevalidation, MailboxWakeupRecovery};
use crate::prompt_queue::dispatch_queue_position;
use crate::prompt_queue::queued_prompt_has_durability_hold;
use crate::session::{QueuedPromptSource, sync_queue_metadata};
use crate::state::AppState;
use crate::turns::stamp_now;
use crate::wire::{MailboxMessageSource, MessageSource};
use anyhow::{Result, anyhow};

#[cfg(test)]
type BootMailboxRecoveryFaultHook =
    Box<dyn FnMut(&str, MailboxWakeupRecovery) -> Option<anyhow::Error>>;

#[cfg(test)]
std::thread_local! {
    static TEST_BOOT_MAILBOX_RECOVERY_FAULT_HOOK: std::cell::RefCell<
        Option<BootMailboxRecoveryFaultHook>,
    > = const { std::cell::RefCell::new(None) };
}

impl AppState {
    #[cfg(test)]
    pub(crate) fn set_test_boot_mailbox_recovery_fault_hook(
        hook: Option<BootMailboxRecoveryFaultHook>,
    ) {
        TEST_BOOT_MAILBOX_RECOVERY_FAULT_HOOK.with(|slot| {
            *slot.borrow_mut() = hook;
        });
    }

    fn reconcile_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
        recovery: MailboxWakeupRecovery,
    ) -> Result<bool> {
        #[cfg(test)]
        {
            let injected = TEST_BOOT_MAILBOX_RECOVERY_FAULT_HOOK.with(|slot| {
                slot.borrow_mut()
                    .as_mut()
                    .and_then(|hook| hook(session_id, recovery))
            });
            if let Some(error) = injected {
                return Err(error);
            }
        }
        let mut wakeups = Vec::new();
        for key in self.local_mailbox_storage_keys(session_id) {
            wakeups.extend(self.mailbox_store.wakeups_for_session(&key, recovery)?);
        }
        self.queue_mailbox_wakeups_for_session(session_id, wakeups, recovery)
    }

    fn reconcile_boot_all_unread_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
    ) -> Result<BootAllUnreadWakeOutcome> {
        #[cfg(test)]
        {
            let injected = TEST_BOOT_MAILBOX_RECOVERY_FAULT_HOOK.with(|slot| {
                slot.borrow_mut()
                    .as_mut()
                    .and_then(|hook| hook(session_id, MailboxWakeupRecovery::AllUnreadAfterBoot))
            });
            if let Some(error) = injected {
                return Err(error);
            }
        }
        let mut wakeups = Vec::new();
        for key in self.local_mailbox_storage_keys(session_id) {
            wakeups.extend(
                self.mailbox_store
                    .wakeups_for_session(&key, MailboxWakeupRecovery::AllUnreadAfterBoot)?,
            );
        }
        self.queue_boot_all_unread_mailbox_wakeups_for_session(session_id, wakeups)
    }

    pub(crate) fn reconcile_never_woken_mailbox_notifications_for_session(
        &self,
        session_id: &str,
    ) -> Result<bool> {
        self.reconcile_mailbox_wakeups_for_session(session_id, MailboxWakeupRecovery::NeverWoken)
    }

    /// Revalidates the queue head against the durable participant cursor.
    ///
    /// A mailbox wake can sit behind a long-running turn while the receiver
    /// independently reads and acknowledges the same mailbox. Acknowledgement
    /// advances the data cursor only: an accepted wake whose mail is all
    /// acknowledged stays as the continuation turn, with text that claims no
    /// unread mail. It is dropped only when its boundary row is no longer
    /// visible or the row's delivery record shows a handoff already covered
    /// it. Returns `true` when the queue head changed and the caller should
    /// inspect it again.
    pub(crate) fn revalidate_front_mailbox_wakeup_for_session(
        &self,
        session_id: &str,
    ) -> Result<bool> {
        let Some(read) = self.read_front_mailbox_revalidation(session_id)? else {
            return Ok(false);
        };
        self.apply_front_mailbox_revalidation(session_id, read)
    }

    /// Snapshots the queue head under the state lock, then reads its mailbox
    /// off the lock. Never hold the mailbox connection mutex together with
    /// StateInner.
    pub(crate) fn read_front_mailbox_revalidation(
        &self,
        session_id: &str,
    ) -> Result<Option<FrontMailboxRevalidation>> {
        let Some(head) = ({
            let inner = self.inner.lock().expect("state mutex poisoned");
            // An entry enqueued with a durability prerequisite keeps the
            // content proven durable: revalidation never rewrites or drops it.
            inner
                .find_session_index(session_id)
                .and_then(|index| {
                    let record = &inner.sessions[index];
                    dispatch_queue_position(&inner, index)
                        .and_then(|position| record.queued_prompts.get(position))
                        .filter(|queued| {
                            !queued.has_stored_history()
                                && !queued_prompt_has_durability_hold(record, queued)
                        })
                })
                .and_then(|queued| {
                    let mailbox = queued.pending_prompt.source.as_ref()?.mailbox.as_ref()?;
                    Some(FrontMailboxHead {
                        typed: queued.source == QueuedPromptSource::TypedMailbox,
                        prompt_id: queued.pending_prompt.id.clone(),
                        mailbox_id: mailbox.mailbox_id.clone(),
                        message_id: mailbox.message_id.clone(),
                        sequence: mailbox.sequence,
                        text: queued.pending_prompt.text.clone(),
                        source: queued.pending_prompt.source.clone(),
                    })
                })
        }) else {
            return Ok(None);
        };
        if let Some(locator) = MailboxRelayLocator::decode(&head.mailbox_id, false)
            .map_err(|error| anyhow!(error.message))?
        {
            return self.read_native_mailbox_relay_revalidation(session_id, head, &locator);
        }
        let Some(storage_key) = self.local_mailbox_storage_key(session_id, &head.mailbox_id)?
        else {
            return Ok(None);
        };
        let is_stored_typed = head.typed
            || self
                .mailbox_store
                .failed_mailbox_wakeup(&storage_key, &head.mailbox_id, head.sequence, true)?
                .is_some_and(|row| row.message_id == head.message_id);
        let wakeup = if is_stored_typed {
            self.mailbox_store
                .unread_wakeup_for_mailbox_through(&storage_key, &head.mailbox_id, head.sequence)?
                .filter(|row| row.message_id == head.message_id)
        } else {
            self.mailbox_store.unread_wakeup_before_next_typed(
                &storage_key,
                &head.mailbox_id,
                Some(head.sequence),
            )?
        };
        let boundary = match wakeup {
            Some(_) => None,
            None => self.mailbox_store.mailbox_wake_boundary(
                &storage_key,
                &head.mailbox_id,
                &head.message_id,
            )?,
        };
        Ok(Some(FrontMailboxRevalidation {
            head,
            wakeup,
            boundary,
        }))
    }

    /// Applies an off-lock read to the queue head it was taken from.
    ///
    /// The read is optimistic. It applies only while the head is unchanged
    /// since the snapshot: same prompt, text and source. A send or an
    /// acknowledgement that rewrote the head in the meantime keeps the head's
    /// identity and boundary, so identity alone cannot tell; any such change
    /// makes the caller re-inspect instead of writing the older snapshot back.
    pub(crate) fn apply_front_mailbox_revalidation(
        &self,
        session_id: &str,
        read: FrontMailboxRevalidation,
    ) -> Result<bool> {
        let FrontMailboxRevalidation {
            head,
            wakeup,
            boundary,
        } = read;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(false);
        };
        let position = dispatch_queue_position(&inner, index);
        let front_matches = position
            .and_then(|position| inner.sessions[index].queued_prompts.get(position))
            .is_some_and(|queued| {
                queued.pending_prompt.id == head.prompt_id
                    && queued.pending_prompt.text == head.text
                    && queued.pending_prompt.source == head.source
            });
        if !front_matches {
            return Ok(true);
        }
        let FrontMailboxHead {
            mailbox_id,
            message_id: head_message_id,
            sequence: head_sequence,
            ..
        } = head;
        // Authorization may have been prepared during the off-lock mailbox
        // read. Its text/source is now replay input, not a coalescible wake.
        // The same holds for an entry that took a durability hold meanwhile.
        if position
            .and_then(|position| inner.sessions[index].queued_prompts.get(position))
            .is_some_and(|queued| {
                queued.has_stored_history()
                    || queued_prompt_has_durability_hold(&inner.sessions[index], queued)
            })
        {
            return Ok(false);
        }

        let Some(wakeup) = wakeup else {
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            let queued = record
                .queued_prompts
                .get_mut(position.expect("validated mailbox queue position"))
                .expect("validated mailbox queue head should exist");
            let Some(boundary) = boundary.filter(|boundary| !boundary.delivered) else {
                record
                    .queued_prompts
                    .remove(position.expect("validated mailbox queue position"));
                record.sync_removed_queue([head.prompt_id]);
                self.commit_locked(&mut inner)?;
                return Ok(true);
            };
            let changed = rewrite_queued_wake_as_continuation(
                queued,
                &mailbox_id,
                &head_message_id,
                head_sequence,
                boundary,
            );
            if changed {
                if record.is_local_session() {
                    sync_queue_metadata(record);
                }
                self.commit_locked(&mut inner)?;
            }
            return Ok(false);
        };

        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let queued = record
            .queued_prompts
            .get_mut(position.expect("validated mailbox queue position"))
            .expect("validated mailbox queue head should exist");
        let text = mailbox_notification_text(
            &wakeup.mailbox_id,
            wakeup.unread_count,
            wakeup.sequence,
            &wakeup.sender_name,
            wakeup.topic.as_deref(),
        );
        let source = MessageSource::mailbox(
            wakeup.sender_session_id,
            wakeup.sender_name,
            MailboxMessageSource {
                mailbox_id: wakeup.mailbox_id,
                message_id: wakeup.message_id,
                sequence: wakeup.sequence,
                unread_count: wakeup.unread_count,
            },
        );
        if queued.pending_prompt.text != text
            || queued.pending_prompt.source.as_ref() != Some(&source)
        {
            queued.pending_prompt.timestamp = stamp_now();
            queued.pending_prompt.text = text;
            queued.pending_prompt.source = Some(source);
            // A second arrival can refresh the head here before coalescing.
            // The validated row keeps its ID, position and delivery state.
            if record.is_local_session() {
                sync_queue_metadata(record);
            }
            self.commit_locked(&mut inner)?;
        }
        Ok(false)
    }

    /// Revalidate mailbox heads without making their side channel an executor.
    ///
    /// Ordinary mailbox failures are best-effort. A relay carrier stays held
    /// on unavailable authority; its typed hold is nonfatal to generic drains.
    pub(crate) fn revalidate_queued_mailbox_wakeups_before_dispatch(
        &self,
        session_id: &str,
    ) -> Result<()> {
        if let Err(error) = self.settle_covered_mailbox_continuations(session_id, None) {
            eprintln!("mailbox coverage> deferred at drain: {error:#}");
        }
        loop {
            match self.revalidate_front_mailbox_wakeup_for_session(session_id) {
                Ok(true) => continue,
                Ok(false) => return Ok(()),
                Err(err) => {
                    eprintln!(
                        "mailbox> failed revalidating queued notification for `{session_id}`: {err:#}"
                    );
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    if inner
                        .find_session_index(session_id)
                        .and_then(|index| inner.sessions[index].queued_prompts.front())
                        .and_then(|queued| queued.pending_prompt.source.as_ref())
                        .and_then(|source| source.mailbox.as_ref())
                        .is_some_and(|source| source.mailbox_id.starts_with("relay-mailbox-"))
                    {
                        return Err(mailbox_relay_admission_held(err));
                    }
                    return Ok(());
                }
            }
        }
    }

    pub(crate) fn reconcile_unread_mailbox_wakeups_after_boot(&self) {
        let session_ids = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .sessions
                .iter()
                .filter(|record| {
                    !record.hidden
                        && record.is_local_session()
                        && record.session.parent_delegation_id.is_none()
                        && inner
                            .indexed_delegation_for_child(&record.session.id)
                            .is_none()
                })
                .map(|record| record.session.id.clone())
                .collect::<Vec<_>>()
        };
        let mut pending_row_proofs = Vec::new();
        for session_id in session_ids {
            match self.reconcile_boot_all_unread_mailbox_wakeups_for_session(&session_id) {
                Ok(BootAllUnreadWakeOutcome::Completed) => {
                    let mut inner = self.inner.lock().expect("state mutex poisoned");
                    let proof_valid_or_absent =
                        !inner.boot_all_unread_row_proofs.contains_key(&session_id)
                            || boot_all_unread_proof_matches_live_carriers_locked(
                                &inner,
                                &session_id,
                                None,
                            );
                    if proof_valid_or_absent {
                        inner
                            .boot_mailbox_recovery_failed_sessions
                            .remove(&session_id);
                        inner.boot_all_unread_row_proofs.remove(&session_id);
                    } else if let Some(hold) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(&session_id)
                    {
                        if hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox {
                            hold.proof_ready_for_release = false;
                        }
                    } else {
                        inner.boot_mailbox_recovery_failed_sessions.insert(
                            session_id.clone(),
                            crate::turn::BootSessionRecoveryHold {
                                phase: crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox,
                                reason: "unread mailbox carrier changed before recovery release"
                                    .to_owned(),
                                proof_ready_for_release: false,
                            },
                        );
                    }
                }
                Ok(BootAllUnreadWakeOutcome::PendingRowProof(pending)) => {
                    // `AllUnreadMailbox` hold and attempt identity are already
                    // registered under `StateInner`; proceed immediately to the
                    // next session while this row's `HumanPromptRow` fence
                    // settles off-lock via `on_resolved`.
                    if let Some(handle) = pending {
                        pending_row_proofs.push(handle);
                    }
                }
                Err(err) => {
                    let reason = format!("{err:#}");
                    let should_log = {
                        let mut inner = self.inner.lock().expect("state mutex poisoned");
                        let phase = crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox;
                        let previous = inner.boot_mailbox_recovery_failed_sessions.insert(
                            session_id.clone(),
                            crate::turn::BootSessionRecoveryHold {
                                phase,
                                reason: reason.clone(),
                                proof_ready_for_release: false,
                            },
                        );
                        previous
                            .as_ref()
                            .is_none_or(|prev| prev.phase != phase || prev.reason != reason)
                    };
                    if should_log {
                        eprintln!(
                            "mailbox> failed recovering unread notification for `{session_id}` after boot: {reason}"
                        );
                    }
                }
            }
        }
        // Pass 2 (boot-only, never in `retry_failed_boot_mailbox_recovery_tick`):
        // flush healthy sessions' own-row proofs in one persist tick so initial
        // boot sees them settled synchronously without waiting for any
        // rejected/unmatched row's deadline.
        if !pending_row_proofs.is_empty() {
            let persist_tick_signal = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner.persist_tick_signal.clone()
            };
            let mut pending_with_tick_seen: Vec<(PendingBootAllUnreadFence, bool)> =
                pending_row_proofs
                    .into_iter()
                    .map(|handle| (handle, false))
                    .collect();
            {
                let mut tick_guard = persist_tick_signal
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                loop {
                    if self.host_is_shutting_down() {
                        break;
                    }
                    let mut all_settled = true;
                    for (handle, seen_tick) in &mut pending_with_tick_seen {
                        if !*seen_tick && handle.tick_settled() {
                            *seen_tick = true;
                        }
                        all_settled &= *seen_tick;
                    }
                    if all_settled {
                        break;
                    }
                    tick_guard = persist_tick_signal
                        .1
                        .wait(tick_guard)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
            for (handle, _) in pending_with_tick_seen {
                if self.host_is_shutting_down() {
                    break;
                }
                if !handle.resolved_ok() {
                    continue;
                }
                handle.wait_settled();
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if !inner.boot_queue_predecessors_ready
                    && !inner.boot_initial_recovery_phase_complete
                    && inner
                        .boot_mailbox_recovery_failed_sessions
                        .get(&handle.session_id)
                        .is_some_and(|hold| {
                            hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                                && hold.proof_ready_for_release
                        })
                {
                    if boot_all_unread_proof_matches_live_carriers_locked(
                        &inner,
                        &handle.session_id,
                        None,
                    ) {
                        inner
                            .boot_mailbox_recovery_failed_sessions
                            .remove(&handle.session_id);
                        inner.boot_all_unread_row_proofs.remove(&handle.session_id);
                    } else if let Some(hold) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(&handle.session_id)
                    {
                        hold.proof_ready_for_release = false;
                    }
                }
            }
        }
    }

    /// Settles one non-blocking `HumanPromptRow` durability fence for
    /// `AllUnreadAfterBoot` off-lock (invoked from `persist_settlement_lifetime`
    /// or synchronously if the persist channel has already closed). Never holds
    /// `StateInner` across mailbox I/O, never runs on the persist writer
    /// thread, marks only still-covered boundaries, preserves `proven_minimum`
    /// across `mark` failures, and routes continuation through the single
    /// shared `boot_mailbox_recovery_retry_in_flight` handoff.
    pub(crate) fn settle_boot_all_unread_row_proof(
        &self,
        session_id: &str,
        attempt_id: u64,
        result: crate::persist::PersistFenceResult,
        #[cfg(test)] mark_hook: Option<crate::mailboxes::wake_queue::SharedWakeQueueMarkFaultHook>,
    ) {
        if self.host_is_shutting_down() {
            return;
        }
        let mut failure_log: Option<String> = None;
        let mark_plan = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !session_eligible_for_boot_mailbox_recovery(&inner, session_id) {
                purge_ineligible_session_boot_recovery_state_locked(&mut inner, session_id);
                return;
            }
            let Some(proof_state) = inner.boot_all_unread_row_proofs.get_mut(session_id) else {
                return;
            };
            if proof_state
                .in_flight
                .as_ref()
                .map(|attempt| attempt.attempt_id)
                != Some(attempt_id)
            {
                return;
            }
            let attempt = proof_state
                .in_flight
                .take()
                .expect("matched in-flight attempt");
            match result {
                Err(err) => {
                    let reason =
                        format!("human prompt persistence acknowledgement failed: {err:?}");
                    if let Some(hold) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(session_id)
                        && hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                    {
                        let changed = hold.reason != reason;
                        hold.reason = reason.clone();
                        hold.proof_ready_for_release = false;
                        if changed {
                            failure_log = Some(reason);
                        }
                    }
                    None
                }
                Ok(()) => {
                    let still_all_unread = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get(session_id)
                        .is_some_and(|hold| {
                            hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                        });
                    if !still_all_unread {
                        return;
                    }
                    let Some(index) = inner.indexed_session(session_id) else {
                        purge_ineligible_session_boot_recovery_state_locked(&mut inner, session_id);
                        return;
                    };
                    let matched: Vec<crate::turn::BootAllUnreadProvedBoundary> = {
                        let record = &inner.sessions[index];
                        attempt
                            .bound_carriers
                            .iter()
                            .filter(|proved| proved_boundary_still_matches_locked(record, proved))
                            .cloned()
                            .collect()
                    };
                    let all_covered = matched.len() == attempt.recovered_through.len()
                        && matched.len() == attempt.bound_carriers.len();
                    if let Some(proof_state) = inner.boot_all_unread_row_proofs.get_mut(session_id)
                    {
                        proof_state.proven_minimum = Some(attempt.minimum.clone());
                        proof_state.proven_boundaries = matched.clone();
                        proof_state.last_settled_attempt_id = Some(attempt_id);
                    }
                    Some((matched, all_covered))
                }
            }
        };
        if let Some(reason) = failure_log {
            eprintln!(
                "mailbox> failed recovering unread notification for `{session_id}` after boot: {reason}"
            );
        }
        let Some((covered_boundaries, all_covered)) = mark_plan else {
            return;
        };
        for boundary in &covered_boundaries {
            #[cfg(test)]
            if let Some(err) = mark_hook.as_ref().and_then(|hook| {
                hook.lock().expect("mark fault hook mutex poisoned")(
                    session_id,
                    &boundary.mailbox_id,
                    MailboxWakeupRecovery::AllUnreadAfterBoot,
                )
            }) {
                self.record_boot_all_unread_mark_failure(session_id, attempt_id, &err);
                return;
            }
            if let Err(err) = self.mailbox_store.mark_notifications_recovered_through(
                &boundary.storage_key,
                &boundary.mailbox_id,
                boundary.sequence,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            ) {
                self.record_boot_all_unread_mark_failure(session_id, attempt_id, &err);
                return;
            }
        }
        if !all_covered {
            // At least one boundary disappeared or changed carrier before ACK
            // (e.g. Cancel/Stop/coalesce); only still-matched proved carriers
            // were marked, and the session stays in `AllUnreadMailbox` so the
            // retry tick re-queries unread state and proves any new carrier.
            return;
        }
        let should_run_now = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if self.host_is_shutting_down() {
                return;
            }
            if !session_eligible_for_boot_mailbox_recovery(&inner, session_id) {
                purge_ineligible_session_boot_recovery_state_locked(&mut inner, session_id);
                return;
            }
            let proof_still_valid = boot_all_unread_proof_matches_live_carriers_locked(
                &inner,
                session_id,
                Some(attempt_id),
            );
            if !proof_still_valid {
                return;
            }
            let Some(hold) = inner
                .boot_mailbox_recovery_failed_sessions
                .get_mut(session_id)
                .filter(|hold| {
                    hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                })
            else {
                return;
            };
            hold.proof_ready_for_release = true;
            if inner.boot_initial_recovery_phase_complete
                && inner.boot_queue_predecessors_ready
                && !inner
                    .boot_mailbox_recovery_retry_in_flight
                    .contains(session_id)
            {
                inner
                    .boot_mailbox_recovery_retry_in_flight
                    .insert(session_id.to_owned());
                true
            } else {
                false
            }
        };
        if should_run_now {
            self.finish_boot_session_recovery_with_in_flight_guard(session_id);
        }
    }

    fn record_boot_all_unread_mark_failure(
        &self,
        session_id: &str,
        attempt_id: u64,
        err: &anyhow::Error,
    ) {
        let reason = format!("{err:#}");
        let should_log = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let same_settled_attempt = inner
                .boot_all_unread_row_proofs
                .get(session_id)
                .is_some_and(|proof| {
                    proof.in_flight.is_none() && proof.last_settled_attempt_id == Some(attempt_id)
                });
            if same_settled_attempt
                && let Some(hold) = inner
                    .boot_mailbox_recovery_failed_sessions
                    .get_mut(session_id)
                && hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                && !hold.proof_ready_for_release
            {
                let changed = hold.reason != reason;
                hold.reason = reason.clone();
                changed
            } else {
                false
            }
        };
        if should_log {
            eprintln!(
                "mailbox> failed marking recovered unread notification for `{session_id}` after boot: {reason}"
            );
        }
    }

    /// Atomically claims `boot_mailbox_recovery_retry_in_flight` for any held
    /// boot-recovery session (`AllUnreadMailbox` or `RejectedWaitPlacement`)
    /// whose proof already settled before `boot_initial_recovery_phase_complete`
    /// opened.
    pub(crate) fn claim_boot_proof_ready_sessions_locked(
        inner: &mut crate::state::StateInner,
    ) -> Vec<String> {
        if !inner.boot_initial_recovery_phase_complete || !inner.boot_queue_predecessors_ready {
            return Vec::new();
        }
        let ready: Vec<String> = inner
            .boot_mailbox_recovery_failed_sessions
            .iter()
            .filter(|(id, hold)| {
                hold.proof_ready_for_release
                    && !inner.boot_mailbox_recovery_retry_in_flight.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ready {
            inner
                .boot_mailbox_recovery_retry_in_flight
                .insert(id.clone());
        }
        ready
    }

    /// Runs the single shared per-session boot-recovery completion path while
    /// holding an already-claimed `boot_mailbox_recovery_retry_in_flight` entry,
    /// draining any concurrent `proof_ready_for_release` transition atomically
    /// before releasing the in-flight guard.
    pub(crate) fn finish_boot_session_recovery_with_in_flight_guard(&self, session_id: &str) {
        let guard = BootMailboxRetryInFlightGuard {
            state: self,
            session_id: session_id.to_owned(),
            released: false,
        };
        let initial_phase = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .boot_mailbox_recovery_failed_sessions
                .get(session_id)
                .map(|hold| (hold.phase, hold.proof_ready_for_release))
        };
        match initial_phase {
            Some((crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox, true)) => {
                self.finish_boot_all_unread_recovery_after_proof(session_id);
            }
            Some((crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement, _)) => {
                self.finish_boot_session_recovery_after_placement(session_id);
            }
            _ => {}
        }
        guard.drain_and_release();
    }

    fn drain_boot_proof_ready_and_release_in_flight(&self, session_id: &str) {
        loop {
            let next_phase = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let ready_phase = (!self.host_is_shutting_down()
                    && inner.boot_initial_recovery_phase_complete
                    && inner.boot_queue_predecessors_ready)
                    .then(|| {
                        inner
                            .boot_mailbox_recovery_failed_sessions
                            .get(session_id)
                            .filter(|hold| hold.proof_ready_for_release)
                            .map(|hold| hold.phase)
                    })
                    .flatten();
                if ready_phase.is_none() {
                    inner
                        .boot_mailbox_recovery_retry_in_flight
                        .remove(session_id);
                }
                ready_phase
            };
            match next_phase {
                None => break,
                Some(crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox) => {
                    self.finish_boot_all_unread_recovery_after_proof(session_id);
                }
                Some(crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement) => {
                    self.finish_boot_session_recovery_after_placement(session_id);
                }
            }
        }
    }

    fn finish_boot_all_unread_recovery_after_proof(&self, session_id: &str) {
        let can_advance = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !session_eligible_for_boot_mailbox_recovery(&inner, session_id) {
                purge_ineligible_session_boot_recovery_state_locked(&mut inner, session_id);
                return;
            }
            let hold_ready = inner
                .boot_mailbox_recovery_failed_sessions
                .get(session_id)
                .is_some_and(|hold| {
                    hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                        && hold.proof_ready_for_release
                });
            if !hold_ready {
                return;
            }
            if !boot_all_unread_proof_matches_live_carriers_locked(&inner, session_id, None) {
                if let Some(hold) = inner
                    .boot_mailbox_recovery_failed_sessions
                    .get_mut(session_id)
                    && hold.phase == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                {
                    hold.proof_ready_for_release = false;
                }
                return;
            }
            if let Some(hold) = inner
                .boot_mailbox_recovery_failed_sessions
                .get_mut(session_id)
            {
                hold.proof_ready_for_release = false;
            }
            inner.boot_all_unread_row_proofs.remove(session_id);
            true
        };
        if !can_advance || self.host_is_shutting_down() {
            return;
        }
        self.resume_interrupted_root_session_after_boot_for_session(session_id);
        let boot_rejected = self.requeue_boot_rejected_wait_rows_for_session(session_id);
        if boot_rejected.failed_sessions.contains(session_id) {
            return;
        }
        if boot_rejected.awaiting_proof_sessions.contains(session_id) {
            for (sid, prompt_id) in boot_rejected.durability_requests {
                self.request_queued_prompt_durability(&sid, &prompt_id);
            }
            return;
        }
        self.finish_boot_session_recovery_after_placement(session_id);
    }

    fn finish_boot_session_recovery_after_placement(&self, session_id: &str) {
        let can_release = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !inner
                .boot_mailbox_recovery_failed_sessions
                .contains_key(session_id)
            {
                return;
            }
            if !session_eligible_for_boot_rejected_wait_placement(&inner, session_id) {
                purge_ineligible_session_boot_recovery_state_locked(&mut inner, session_id);
                return;
            }
            if inner.wait_rows.has_rejected_for_session(session_id)
                || inner
                    .wait_rows
                    .has_pending_boot_rejected_proofs_for_session(session_id)
            {
                if let Some(hold) = inner
                    .boot_mailbox_recovery_failed_sessions
                    .get_mut(session_id)
                {
                    hold.proof_ready_for_release = false;
                }
                return;
            }
            true
        };
        if !can_release || self.host_is_shutting_down() {
            return;
        }
        let deferred_ordinary = self.release_boot_queue_predecessors_for_session(session_id);
        self.request_recovered_wait_rows_for_session_after_boot_placement(session_id);
        let allow_wait_and_workflow_post_release = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            session_eligible_for_boot_rejected_wait_placement(&inner, session_id)
        };
        let attempted_workflows = if allow_wait_and_workflow_post_release {
            if let Err(err) = self.reconcile_delegation_waits_after_boot_for_session(session_id) {
                eprintln!(
                    "delegation wait> failed reconciling pending waits after boot recovery retry for `{session_id}`: {err:#}"
                );
            }
            self.dispatch_orphaned_workflow_prompt_for_session(session_id)
        } else {
            std::collections::HashSet::new()
        };
        self.dispatch_boot_deferred_ordinary_wakes(deferred_ordinary, &attempted_workflows);
    }

    pub(crate) fn session_eligible_for_boot_rejected_wait_placement_locked(
        inner: &crate::state::StateInner,
        session_id: &str,
    ) -> bool {
        session_eligible_for_boot_rejected_wait_placement(inner, session_id)
    }

    pub(crate) fn purge_ineligible_session_boot_recovery_state_for_session_locked(
        inner: &mut crate::state::StateInner,
        session_id: &str,
    ) {
        purge_ineligible_session_boot_recovery_state_locked(inner, session_id);
    }

    /// Runs at most one boot-recovery retry per affected session on the
    /// existing runtime retry signal once the initial boot recovery phase has
    /// finished, distinguishing `AllUnreadMailbox` from `RejectedWaitPlacement`.
    /// Never scans healthy sessions, never spawns a parallel owner, and never
    /// holds `StateInner` across mailbox I/O or dispatch.
    pub(crate) fn retry_failed_boot_mailbox_recovery_tick(&self) {
        if self.host_is_shutting_down() {
            return;
        }
        let failed_sessions: Vec<String> = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !inner.boot_initial_recovery_phase_complete
                || !inner.boot_queue_predecessors_ready
                || inner.boot_mailbox_recovery_failed_sessions.is_empty()
            {
                return;
            }
            let candidates: Vec<String> = inner
                .boot_mailbox_recovery_failed_sessions
                .keys()
                .filter(|id| !inner.boot_mailbox_recovery_retry_in_flight.contains(*id))
                .cloned()
                .collect();
            for id in &candidates {
                inner
                    .boot_mailbox_recovery_retry_in_flight
                    .insert(id.clone());
            }
            candidates
        };

        for session_id in failed_sessions {
            let guard = BootMailboxRetryInFlightGuard {
                state: self,
                session_id: session_id.clone(),
                released: false,
            };
            let phase = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some(phase) = inner
                    .boot_mailbox_recovery_failed_sessions
                    .get(&session_id)
                    .map(|hold| hold.phase)
                else {
                    drop(inner);
                    guard.drain_and_release();
                    continue;
                };
                let eligible = match phase {
                    crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox => {
                        session_eligible_for_boot_mailbox_recovery(&inner, &session_id)
                    }
                    crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement => {
                        session_eligible_for_boot_rejected_wait_placement(&inner, &session_id)
                    }
                };
                if !eligible {
                    purge_ineligible_session_boot_recovery_state_locked(&mut inner, &session_id);
                    drop(inner);
                    guard.drain_and_release();
                    continue;
                }
                phase
            };

            match phase {
                crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox => {
                    let clock_now = self.engram_budget_clock().now();
                    let skip_reconcile = {
                        let mut inner = self.inner.lock().expect("state mutex poisoned");
                        let ready_now = inner
                            .boot_mailbox_recovery_failed_sessions
                            .get(&session_id)
                            .is_some_and(|hold| hold.proof_ready_for_release);
                        if ready_now {
                            true
                        } else if let Some(proof) =
                            inner.boot_all_unread_row_proofs.get_mut(&session_id)
                            && let Some(attempt) = &proof.in_flight
                        {
                            if clock_now < attempt.deadline {
                                // Proof fence is still actively in flight within
                                // its injected-clock budget: do not spawn a
                                // duplicate fence or block unrelated sessions.
                                true
                            } else {
                                // Budget expired (or callback spawn failed):
                                // clear stale in-flight state and retry cleanly.
                                proof.in_flight = None;
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if skip_reconcile {
                        guard.drain_and_release();
                        continue;
                    }
                    match self.reconcile_boot_all_unread_mailbox_wakeups_for_session(&session_id) {
                        Ok(BootAllUnreadWakeOutcome::PendingRowProof(_)) => {
                            // Row proof is in flight asynchronously; `drain_and_release`
                            // picks up any immediate ACK that raced this tick.
                            guard.drain_and_release();
                            continue;
                        }
                        Ok(BootAllUnreadWakeOutcome::Completed) => {
                            // Revalidate eligibility AND live carriers under lock
                            // after off-lock mailbox I/O so an ineligible session
                            // purges ephemeral state and any carrier that changed
                            // during `mark` stays held for fresh proof.
                            let can_advance = {
                                let mut inner = self.inner.lock().expect("state mutex poisoned");
                                let eligible =
                                    session_eligible_for_boot_mailbox_recovery(&inner, &session_id);
                                if !eligible {
                                    purge_ineligible_session_boot_recovery_state_locked(
                                        &mut inner,
                                        &session_id,
                                    );
                                    false
                                } else {
                                    let proof_valid_or_absent =
                                        !inner.boot_all_unread_row_proofs.contains_key(&session_id)
                                            || boot_all_unread_proof_matches_live_carriers_locked(
                                                &inner,
                                                &session_id,
                                                None,
                                            );
                                    if proof_valid_or_absent {
                                        inner.boot_all_unread_row_proofs.remove(&session_id);
                                        true
                                    } else {
                                        if let Some(hold) = inner
                                            .boot_mailbox_recovery_failed_sessions
                                            .get_mut(&session_id)
                                            && hold.phase
                                                == crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox
                                        {
                                            hold.proof_ready_for_release = false;
                                        }
                                        false
                                    }
                                }
                            };
                            if !can_advance {
                                guard.drain_and_release();
                                continue;
                            }
                            // Keep the session in its per-session boot predecessor
                            // hold while inserting any deferred restart-recovery
                            // prompt behind the newly recovered mailbox prefix.
                            self.resume_interrupted_root_session_after_boot_for_session(
                                &session_id,
                            );
                            let boot_rejected =
                                self.requeue_boot_rejected_wait_rows_for_session(&session_id);
                            if boot_rejected.failed_sessions.contains(&session_id) {
                                guard.drain_and_release();
                                continue;
                            }
                            if boot_rejected.awaiting_proof_sessions.contains(&session_id) {
                                for (sid, prompt_id) in boot_rejected.durability_requests {
                                    self.request_queued_prompt_durability(&sid, &prompt_id);
                                }
                                guard.drain_and_release();
                                continue;
                            }
                            self.finish_boot_session_recovery_after_placement(&session_id);
                            guard.drain_and_release();
                        }
                        Err(err) => {
                            let reason = format!("{err:#}");
                            let should_log = {
                                let mut inner = self.inner.lock().expect("state mutex poisoned");
                                if !inner
                                    .boot_mailbox_recovery_failed_sessions
                                    .contains_key(&session_id)
                                {
                                    false
                                } else if !session_eligible_for_boot_mailbox_recovery(
                                    &inner,
                                    &session_id,
                                ) {
                                    purge_ineligible_session_boot_recovery_state_locked(
                                        &mut inner,
                                        &session_id,
                                    );
                                    false
                                } else {
                                    let phase =
                                        crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox;
                                    let previous =
                                        inner.boot_mailbox_recovery_failed_sessions.insert(
                                            session_id.clone(),
                                            crate::turn::BootSessionRecoveryHold {
                                                phase,
                                                reason: reason.clone(),
                                                proof_ready_for_release: false,
                                            },
                                        );
                                    previous.as_ref().is_none_or(|prev| {
                                        prev.phase != phase || prev.reason != reason
                                    })
                                }
                            };
                            if should_log {
                                eprintln!(
                                    "mailbox> retry recovering unread notification for `{session_id}` after boot failed: {reason}"
                                );
                            }
                            guard.drain_and_release();
                            continue;
                        }
                    }
                }
                crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement => {
                    let (has_rejected, has_pending_proofs) = {
                        let inner = self.inner.lock().expect("state mutex poisoned");
                        (
                            inner.wait_rows.has_rejected_for_session(&session_id),
                            inner
                                .wait_rows
                                .has_pending_boot_rejected_proofs_for_session(&session_id),
                        )
                    };
                    if has_rejected {
                        let boot_rejected =
                            self.requeue_boot_rejected_wait_rows_for_session(&session_id);
                        if boot_rejected.failed_sessions.contains(&session_id) {
                            guard.drain_and_release();
                            continue;
                        }
                        if boot_rejected.awaiting_proof_sessions.contains(&session_id) {
                            for (sid, prompt_id) in boot_rejected.durability_requests {
                                self.request_queued_prompt_durability(&sid, &prompt_id);
                            }
                            guard.drain_and_release();
                            continue;
                        }
                        self.finish_boot_session_recovery_after_placement(&session_id);
                    } else if has_pending_proofs {
                        match self.retry_failed_boot_rejected_wait_proofs_for_session(&session_id) {
                            crate::prompt_queue::wait_delivery::BootRejectedProofRetryOutcome::ReadyToRelease => {
                                self.finish_boot_session_recovery_after_placement(&session_id);
                            }
                            crate::prompt_queue::wait_delivery::BootRejectedProofRetryOutcome::AwaitingProofs(ids) => {
                                for prompt_id in ids {
                                    self.request_queued_prompt_durability(&session_id, &prompt_id);
                                }
                            }
                            crate::prompt_queue::wait_delivery::BootRejectedProofRetryOutcome::StillPendingOrFailed => {}
                        }
                    } else {
                        self.finish_boot_session_recovery_after_placement(&session_id);
                    }
                    guard.drain_and_release();
                }
            }
        }
    }
}

struct BootMailboxRetryInFlightGuard<'a> {
    state: &'a AppState,
    session_id: String,
    released: bool,
}

impl BootMailboxRetryInFlightGuard<'_> {
    fn drain_and_release(mut self) {
        self.state
            .drain_boot_proof_ready_and_release_in_flight(&self.session_id);
        self.released = true;
    }
}

impl Drop for BootMailboxRetryInFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.released
            && let Ok(mut inner) = self.state.inner.lock()
        {
            inner
                .boot_mailbox_recovery_retry_in_flight
                .remove(&self.session_id);
        }
    }
}

/// Shared locked predicate verifying that an `AllUnreadAfterBoot` own-row
/// proof is settled (not in flight), covers `required_minimum`, optionally
/// matches `expected_attempt_id`, and still matches every live carrier in
/// `proven_boundaries`. Performs zero I/O under `StateInner`.
fn boot_all_unread_proof_matches_live_carriers_locked(
    inner: &crate::state::StateInner,
    session_id: &str,
    expected_attempt_id: Option<u64>,
) -> bool {
    let Some(index) = inner.indexed_session(session_id) else {
        return false;
    };
    let Some(proof) = inner.boot_all_unread_row_proofs.get(session_id) else {
        return false;
    };
    if proof.in_flight.is_some() {
        return false;
    }
    if let Some(expected) = expected_attempt_id
        && proof.last_settled_attempt_id != Some(expected)
    {
        return false;
    }
    if !proof
        .proven_minimum
        .as_ref()
        .is_some_and(|proven| proven.covers(&proof.required_minimum))
    {
        return false;
    }
    if proof.proven_boundaries.is_empty() {
        return false;
    }
    let record = &inner.sessions[index];
    proof
        .proven_boundaries
        .iter()
        .all(|proved| proved_boundary_still_matches_locked(record, proved))
}

fn session_eligible_for_boot_mailbox_recovery(
    inner: &crate::state::StateInner,
    session_id: &str,
) -> bool {
    inner.indexed_session(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        !record.hidden
            && record.is_local_session()
            && record.session.parent_delegation_id.is_none()
            && inner
                .indexed_delegation_for_child(&record.session.id)
                .is_none()
    })
}

/// Eligibility for retrying deferred boot rejected-wait placement. Unlike
/// `AllUnreadAfterBoot`, non-terminal child delegations retain their own
/// pending rejected waits and are NOT purged solely because they are not
/// `AllUnread` recipients (without widening child permissions).
fn session_eligible_for_boot_rejected_wait_placement(
    inner: &crate::state::StateInner,
    session_id: &str,
) -> bool {
    inner.indexed_session(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        if record.hidden || !record.is_local_session() {
            return false;
        }
        let is_terminal_child = record.session.parent_delegation_id.is_some()
            && inner
                .indexed_delegation_for_child(&record.session.id)
                .is_some_and(|i| {
                    let d = &inner.delegations[i];
                    record.session.parent_delegation_id.as_ref() == Some(&d.id)
                        && crate::delegations::delegation_is_terminal(d.status)
                });
        !is_terminal_child
    })
}

/// Purges only process-local ephemeral boot recovery entries when a session is
/// definitively ineligible for boot mailbox recovery (deleted, hidden,
/// non-local, or a child delegation). Never invoked on pause, Stop, or
/// transient errors, and never deletes durable state.
fn purge_ineligible_session_boot_recovery_state_locked(
    inner: &mut crate::state::StateInner,
    session_id: &str,
) {
    inner
        .boot_mailbox_recovery_failed_sessions
        .remove(session_id);
    inner.boot_all_unread_row_proofs.remove(session_id);
    inner.boot_deferred_ordinary_wakes.remove(session_id);
    inner.engram_post_naming_boot_wakes.remove(session_id);
    let purged_boot_proofs = inner
        .wait_rows
        .purge_session_ephemeral_boot_entries(session_id);
    for prompt_id in &purged_boot_proofs {
        inner.try_prune_failed_wait_withdrawal_predecessor_for_boot_proof(session_id, prompt_id);
    }
}
