// A message's dispatch outcome and notification state in the store:
// recording the initial or a held dispatch outcome, setting the
// notification state, and marking notifications delivered or recovered up
// to a sequence. Does not own choosing or queueing the wake
// (wake_queue.rs). New file, split from mailboxes.rs.

use crate::mailbox_relay::MailboxRelayWakeSegment;
use crate::mailboxes::store_rows::{begin_mailbox_write, mailbox_sqlite_write_error};
use crate::mailboxes::{MailboxDispatchOutcomeRecord, MailboxStore, MailboxWakeupRecovery};
#[cfg(test)]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};

enum InitialDispatch<'a> {
    Held,
    Standalone,
    Native { encoded_binding: &'a str },
}

// Recheck the exact obligation selected by the native worker. A receipt by
// itself does not give this worker ownership of a remote executor wake.
const SETTLE_NATIVE_WAKE: &str = "UPDATE federation_mailbox_wake_obligations SET state='settled'
     WHERE message_id=?1 AND target_binding_json=?2 AND state='pending'
       AND EXISTS (SELECT 1 FROM mailbox_messages WHERE id=?1 AND dispatch_outcome IS NOT NULL)";

impl MailboxStore {
    pub(crate) fn record_initial_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        self.record_dispatch_outcome(message_id, dispatch_outcome, InitialDispatch::Standalone)
    }

    pub(crate) fn record_native_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
        encoded_binding: &str,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        self.record_dispatch_outcome(
            message_id,
            dispatch_outcome,
            InitialDispatch::Native { encoded_binding },
        )
    }

    // Repair a single page of pre-upgrade outcomes in one short transaction.
    // A busy writer leaves the entries pending for a later fallback.
    pub(crate) fn settle_finalized_native_wakes(&self, wakes: &[(&str, &str)]) -> Result<()> {
        let _write_guard = self.lock_writer("settling finalized native wakes")?;
        let mut connection = self.connection()?;
        let transaction = begin_mailbox_write(&mut connection, "settling finalized native wakes")?;
        {
            let mut settle = transaction.prepare(SETTLE_NATIVE_WAKE)?;
            for &(message_id, encoded_binding) in wakes {
                settle.execute([message_id, encoded_binding])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Records the receipt's immutable `dispatch_outcome` only, leaving the
    /// row's wake lifecycle state `durableButNotWoken`, so the never-woken
    /// recovery still covers it: a wake held before hand-off is not woken,
    /// whatever its receipt names as the hold's reason.
    pub(crate) fn record_held_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        self.record_dispatch_outcome(message_id, dispatch_outcome, InitialDispatch::Held)
    }

    fn record_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
        dispatch: InitialDispatch<'_>,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        let result = (|| {
            let _write_guard = self.lock_internal_writer();
            let mut connection = self.connection()?;
            let transaction = begin_mailbox_write(
                &mut connection,
                "beginning initial mailbox dispatch outcome update",
            )?;
            let outcome_updated = transaction
                .execute(
                    "UPDATE mailbox_messages
                     SET dispatch_outcome = ?2
                     WHERE id = ?1
                       AND dispatch_outcome IS NULL",
                    rusqlite::params![message_id, dispatch_outcome],
                )
                .context("failed to record initial mailbox dispatch outcome")?;
            // Commit the native obligation with its outcome, including when
            // another finalizer has already recorded the immutable receipt.
            if let InitialDispatch::Native { encoded_binding } = dispatch {
                transaction.execute(SETTLE_NATIVE_WAKE, [message_id, encoded_binding])?;
            }
            if outcome_updated == 0 {
                let existing_outcome = transaction
                    .query_row(
                        "SELECT dispatch_outcome
                         FROM mailbox_messages
                         WHERE id = ?1",
                        rusqlite::params![message_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .map_err(|err| match err {
                        rusqlite::Error::QueryReturnedNoRows => {
                            anyhow!("mailbox message `{message_id}` does not exist")
                        }
                        other => anyhow!(other).context("failed to read finalized mailbox outcome"),
                    })?
                    .context("finalized mailbox outcome should not be NULL")?;
                transaction.commit().map_err(|err| {
                    mailbox_sqlite_write_error(
                        "committing duplicate mailbox dispatch finalization",
                        err,
                    )
                })?;
                return Ok(MailboxDispatchOutcomeRecord::AlreadyFinalized {
                    dispatch_outcome: existing_outcome,
                });
            }
            let state_advanced = if !matches!(dispatch, InitialDispatch::Held) {
                transaction
                    .execute(
                        "UPDATE mailbox_messages
                         SET notification_disposition = ?2
                         WHERE id = ?1
                           AND notification_disposition = 'durableButNotWoken'",
                        rusqlite::params![message_id, dispatch_outcome],
                    )
                    .context("failed to advance initial mailbox notification state")?
            } else {
                0
            };
            transaction.commit().map_err(|err| {
                mailbox_sqlite_write_error(
                    "committing initial mailbox dispatch outcome update",
                    err,
                )
            })?;
            Ok(MailboxDispatchOutcomeRecord::Recorded {
                state_advanced: state_advanced > 0,
            })
        })();
        // Finalizers persist while holding the writer boundary, release it when the
        // closure returns, and only then wake duplicate-receipt waiters.
        self.finish_pending_dispatch_outcome(message_id);
        result
    }

    #[cfg(test)]
    pub(crate) fn set_notification_state(
        &self,
        message_id: &str,
        notification_state: &str,
    ) -> Result<()> {
        let _write_guard = self.lock_writer("updating mailbox notification state")?;
        let connection = self.connection()?;
        let updated = connection
            .execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = ?2
                 WHERE id = ?1",
                rusqlite::params![message_id, notification_state],
            )
            .context("failed to update mailbox notification state")?;
        if updated == 0 {
            bail!("mailbox message `{message_id}` does not exist");
        }
        Ok(())
    }

    pub(crate) fn mark_notifications_delivered_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
    ) -> Result<usize> {
        let _write_guard = self.lock_internal_writer();
        let connection = self.connection()?;
        let first =
            MailboxRelayWakeSegment::local(&connection, session_id, mailbox_id, through_sequence)?
                .first_covered(through_sequence);
        let updated = connection
            .execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'deliveredToIdleSession'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence BETWEEN ?4 AND ?3
                   AND notification_disposition != 'deliveredToIdleSession'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            )
            .context("failed to mark mailbox notifications delivered")?;
        Ok(updated)
    }

    pub(super) fn mark_notifications_recovered_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
        recovery: MailboxWakeupRecovery,
    ) -> Result<usize> {
        // Reactivation is initiated by HTTP/MCP mailbox requests. Use the
        // bounded request admission path so contention returns the existing
        // retryable 503 instead of pinning a request thread indefinitely.
        let _write_guard = self.lock_writer("reactivating a mailbox participant")?;
        let connection = self.connection()?;
        let first =
            MailboxRelayWakeSegment::local(&connection, session_id, mailbox_id, through_sequence)?
                .first_covered(through_sequence);
        let updated = match recovery {
            MailboxWakeupRecovery::NeverWoken => connection.execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'recoveredWake'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence BETWEEN ?4 AND ?3
                   AND notification_disposition = 'durableButNotWoken'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            ),
            MailboxWakeupRecovery::AllUnreadAfterBoot => connection.execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'recoveredWake'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND EXISTS (
                     SELECT 1
                     FROM mailbox_participants participant
                     WHERE participant.mailbox_id = mailbox_messages.mailbox_id
                       AND participant.session_id = mailbox_messages.target_session_id
                       AND participant.left_at IS NULL
                       AND mailbox_messages.sequence > participant.processed_through
                   )
                   AND sequence BETWEEN ?4 AND ?3
                   AND notification_disposition != 'recoveredWake'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            ),
        }
        .with_context(|| {
            format!("failed to mark mailbox notifications recovered during {recovery:?}")
        })?;
        Ok(updated)
    }

    /// Marks only the delivered boundary owned by the turn that actually
    /// failed. This is deliberately not a session-wide recovery scan: a newer
    /// accepted mailbox turn may already exist on the same session.
    pub(super) fn mark_failed_delivery_recovered_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
    ) -> Result<usize> {
        let _write_guard = self.lock_writer("recovering a failed mailbox delivery")?;
        let connection = self.connection()?;
        let first =
            MailboxRelayWakeSegment::local(&connection, session_id, mailbox_id, through_sequence)?
                .first_covered(through_sequence);
        connection
            .execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'recoveredWake'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence BETWEEN ?4 AND ?3
                   AND sequence > COALESCE((
                     SELECT processed_through
                     FROM mailbox_participants
                     WHERE mailbox_id = ?1
                       AND session_id = ?2
                       AND left_at IS NULL
                   ), 0)
                   AND notification_disposition = 'deliveredToIdleSession'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            )
            .context("failed to mark the failed mailbox delivery recovered")
    }
}
