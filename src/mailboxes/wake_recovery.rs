// Keeping queued mailbox wakes true and recovering missed ones. Owns
// revalidating the queue's head and the queued wakes against the durable
// participant cursor before dispatch, queueing again the wakes that were
// never delivered, and queueing unread wakes after boot. Does not own how
// a wake is queued (wake_queue.rs). New file, split from mailboxes.rs.

use crate::mailbox_relay::{MailboxRelayLocator, mailbox_relay_admission_held};
use crate::mailboxes::acknowledged_wake::rewrite_queued_wake_as_continuation;
use crate::mailboxes::wake_queue::mailbox_notification_text;
use crate::mailboxes::{FrontMailboxHead, FrontMailboxRevalidation, MailboxWakeupRecovery};
use crate::prompt_queue::dispatch_queue_position;
use crate::prompt_queue::queued_prompt_has_durability_hold;
use crate::session::{QueuedPromptSource, sync_queue_metadata};
use crate::state::AppState;
use crate::turns::stamp_now;
use crate::wire::{MailboxMessageSource, MessageSource};
use anyhow::{Result, anyhow};

impl AppState {
    fn reconcile_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
        recovery: MailboxWakeupRecovery,
    ) -> Result<bool> {
        let mut wakeups = Vec::new();
        for key in self.local_mailbox_storage_keys(session_id) {
            wakeups.extend(self.mailbox_store.wakeups_for_session(&key, recovery)?);
        }
        self.queue_mailbox_wakeups_for_session(session_id, wakeups, recovery)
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
        let wakeup = if head.typed {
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
                            .find_delegation_index_by_child_session_id(&record.session.id)
                            .is_none()
                })
                .map(|record| record.session.id.clone())
                .collect::<Vec<_>>()
        };
        for session_id in session_ids {
            if let Err(err) = self.reconcile_mailbox_wakeups_for_session(
                &session_id,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            ) {
                eprintln!(
                    "mailbox> failed recovering unread notification for `{session_id}` after boot: {err:#}"
                );
            }
        }
    }
}
