// A message's dispatch outcome and notification state in the store:
// recording the initial or a held dispatch outcome, setting the
// notification state, and marking notifications delivered or recovered up
// to a sequence. Does not own choosing or queueing the wake
// (wake_queue.rs). New file, split from mailboxes.rs.

use crate::mailbox_relay_wakes::MailboxRelayWakeSegment;
use crate::mailboxes::store_rows::{begin_mailbox_write, mailbox_sqlite_write_error};
use crate::mailboxes::{MailboxDispatchOutcomeRecord, MailboxStore, MailboxWakeupRecovery};
#[cfg(test)]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};

impl MailboxStore {
    pub(crate) fn record_initial_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        self.record_initial_dispatch_outcome_advancing(message_id, dispatch_outcome, true)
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
        self.record_initial_dispatch_outcome_advancing(message_id, dispatch_outcome, false)
    }

    fn record_initial_dispatch_outcome_advancing(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
        advance_state: bool,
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
            let state_advanced = if advance_state {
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
