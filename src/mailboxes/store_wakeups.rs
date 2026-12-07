// Reading from the store which wakes a session is owed: the unread wakeup
// of one mailbox (whole, before the next typed message, or up to a failed
// delivery's boundary) and the wakeups of a session for a recovery kind.
// Does not own queueing them (wake_queue.rs). New file, split from mailboxes.rs.

use crate::delegation_review_results::DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN;
use crate::mailboxes::{MailboxStore, MailboxUnreadWakeup, MailboxWakeupRecovery};
use anyhow::{Context, Result, anyhow};

impl MailboxStore {
    pub(crate) fn unread_wakeup_for_mailbox(
        &self,
        session_id: &str,
        mailbox_id: &str,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        self.unread_wakeup_before_next_typed(session_id, mailbox_id, None)
    }

    pub(super) fn unread_wakeup_before_next_typed(
        &self,
        session_id: &str,
        mailbox_id: &str,
        head: Option<u64>,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(None);
        };
        let result = connection.query_row(
            "SELECT message.id, message.sequence,
                    (
                      SELECT COUNT(*)
                      FROM mailbox_messages unread
                      WHERE unread.mailbox_id = mine.mailbox_id
                        AND unread.target_session_id = ?1
                        AND unread.sequence > mine.processed_through
                        AND COALESCE(unread.topic, '') NOT GLOB ?3
                    ),
                    message.sender_session_id, message.sender_name, message.topic
             FROM mailbox_participants mine
             JOIN mailbox_messages message
               ON message.mailbox_id = mine.mailbox_id
              AND message.sequence = (
                SELECT MAX(candidate.sequence)
                FROM mailbox_messages candidate
                WHERE candidate.mailbox_id = mine.mailbox_id
                  AND candidate.sequence > mine.processed_through
                  AND candidate.target_session_id = ?1
                  AND COALESCE(candidate.topic, '') NOT GLOB ?3
                  AND (?4 IS NULL OR NOT EXISTS (
                    SELECT 1 FROM mailbox_messages barrier
                    WHERE barrier.mailbox_id = candidate.mailbox_id AND barrier.target_session_id = ?1
                      AND barrier.test_request_json IS NOT NULL
                      AND barrier.sequence > ?4 AND barrier.sequence <= candidate.sequence))
              )
             WHERE mine.session_id = ?1
               AND mine.mailbox_id = ?2
               AND mine.left_at IS NULL",
            rusqlite::params![
                session_id,
                mailbox_id,
                DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN, head
            ],
            |row| {
                Ok(MailboxUnreadWakeup {
                    typed_test_request: false,
                    mailbox_id: mailbox_id.to_owned(),
                    message_id: row.get(0)?,
                    sequence: row.get(1)?,
                    unread_count: row.get(2)?,
                    sender_session_id: row.get(3)?,
                    sender_name: row.get(4)?,
                    topic: row.get(5)?,
                })
            },
        );
        match result {
            Ok(wakeup) => Ok(Some(wakeup)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(anyhow!(err).context("failed to query current mailbox wake-up")),
        }
    }

    /// Reconstructs only the unread wake covered by one failed delivery.
    /// Newer mailbox rows must not be folded into this recovery because they
    /// may already belong to a successor active or queued turn.
    pub(crate) fn unread_wakeup_for_mailbox_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        self.failed_mailbox_wakeup(session_id, mailbox_id, through_sequence, false)
    }

    pub(super) fn failed_mailbox_wakeup(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
        retry_exact_typed: bool,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(None);
        };
        let result = connection.query_row(
            "SELECT message.id, message.sequence,
                    (
                      SELECT COUNT(*)
                      FROM mailbox_messages unread
                      WHERE unread.mailbox_id = mine.mailbox_id
                        AND unread.target_session_id = ?1
                        AND unread.sequence > mine.processed_through
                        AND unread.sequence <= ?3
                        AND COALESCE(unread.topic, '') NOT GLOB ?4
                    ),
                    message.sender_session_id, message.sender_name, message.topic,
                    message.test_request_json IS NOT NULL
             FROM mailbox_participants mine
             JOIN mailbox_messages message
               ON message.mailbox_id = mine.mailbox_id
              AND message.sequence = (
                SELECT MAX(candidate.sequence)
                FROM mailbox_messages candidate
                WHERE candidate.mailbox_id = mine.mailbox_id
                  AND ((?5=0 AND candidate.sequence > mine.processed_through)
                       OR (?5=1 AND candidate.sequence=?3 AND candidate.test_request_json IS NOT NULL))
                  AND candidate.sequence <= ?3
                  AND candidate.target_session_id = ?1
                  AND COALESCE(candidate.topic, '') NOT GLOB ?4
              )
             WHERE mine.session_id = ?1
               AND mine.mailbox_id = ?2
               AND mine.left_at IS NULL",
            rusqlite::params![
                session_id,
                mailbox_id,
                through_sequence,
                DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN,
                retry_exact_typed
            ],
            |row| {
                Ok(MailboxUnreadWakeup {
                    typed_test_request: row.get(6)?,
                    mailbox_id: mailbox_id.to_owned(),
                    message_id: row.get(0)?,
                    sequence: row.get(1)?,
                    unread_count: row.get(2)?,
                    sender_session_id: row.get(3)?,
                    sender_name: row.get(4)?,
                    topic: row.get(5)?,
                })
            },
        );
        match result {
            Ok(wakeup) => Ok(Some(wakeup)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(anyhow!(err).context("failed to query failed mailbox wake-up")),
        }
    }

    pub(crate) fn wakeups_for_session(
        &self,
        session_id: &str,
        recovery: MailboxWakeupRecovery,
    ) -> Result<Vec<MailboxUnreadWakeup>> {
        // Structured review results use mailbox durability as a result
        // transport, not as an edge-triggered prompt. Excluding that one
        // versioned topic keeps both ordinary and boot recovery from racing
        // the delegation wait that owns parent fan-in.
        let recovery_mode = match recovery {
            MailboxWakeupRecovery::NeverWoken => 0_i64,
            MailboxWakeupRecovery::AllUnreadAfterBoot => 1_i64,
        };
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare(
                "WITH unread AS (
                    SELECT msg.mailbox_id, msg.id, msg.sequence, msg.sender_session_id, msg.sender_name,
                           msg.topic, msg.notification_disposition, msg.test_request_json IS NOT NULL AS typed,
                           COUNT(*) OVER (PARTITION BY msg.mailbox_id) AS depth,
                           MAX(msg.created_at) OVER (PARTITION BY msg.mailbox_id) AS newest,
                           COUNT(msg.test_request_json) OVER (
                               PARTITION BY msg.mailbox_id ORDER BY msg.sequence
                           ) AS segment
                    FROM mailbox_participants mine JOIN mailbox_messages msg ON msg.mailbox_id=mine.mailbox_id
                    WHERE mine.session_id=?1 AND mine.left_at IS NULL AND msg.target_session_id=?1
                      AND msg.sequence>mine.processed_through AND COALESCE(msg.topic,'') NOT GLOB ?3
                 ), eligible AS (
                    SELECT *, ROW_NUMBER() OVER (
                        PARTITION BY mailbox_id, segment, typed ORDER BY sequence DESC
                    ) AS position
                    FROM unread WHERE ?2=1 OR notification_disposition='durableButNotWoken'
                 )
                 SELECT mailbox_id,id,sequence,depth,sender_session_id,sender_name,topic,typed
                 FROM eligible WHERE position=1
                 ORDER BY newest DESC,mailbox_id,sequence
                 LIMIT CASE WHEN ?2=1 THEN -1 ELSE 16 END",
            )
            .context("failed to prepare unread mailbox wake-up query")?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    session_id,
                    recovery_mode,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                |row| {
                    Ok(MailboxUnreadWakeup {
                        typed_test_request: row.get(7)?,
                        mailbox_id: row.get(0)?,
                        message_id: row.get(1)?,
                        sequence: row.get(2)?,
                        unread_count: row.get(3)?,
                        sender_session_id: row.get(4)?,
                        sender_name: row.get(5)?,
                        topic: row.get(6)?,
                    })
                },
            )
            .context("failed to query unread mailbox wake-ups")?;
        rows.map(|row| row.context("failed to decode unread mailbox wake-up"))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn unread_wakeups_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<MailboxUnreadWakeup>> {
        self.wakeups_for_session(session_id, MailboxWakeupRecovery::NeverWoken)
    }
}
