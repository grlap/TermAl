// Reading and acknowledging in the store: listing a session's mailboxes,
// reading a page (recording its issuance) or one message, reading a
// delegation review result for recovery, and acknowledging a page or a
// sequence, with or without a no-continuation declaration. Does not own
// the row helpers it uses (store_rows.rs). New file, split from mailboxes.rs.

use crate::delegations::{
    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN, delegation_review_result_key_bounds,
};
use crate::mailboxes::current_status::attach_mailbox_message_current_status;
use crate::mailboxes::store_rows::{
    begin_mailbox_write, mailbox_message_from_row, mailbox_processed_through,
    mailbox_sqlite_write_error, mailbox_summaries_for_session, mailbox_summaries_in_scope,
    require_mailbox_participant, require_mailbox_read_participant,
};
use crate::mailboxes::{
    MailboxIdempotencyRecord, MailboxMessage, MailboxReadResponse, MailboxStore,
    MailboxStoreErrorKind, MailboxSummary, mailbox_store_error,
};
use crate::turns::stamp_now;
use anyhow::{Context, Result, anyhow};
use rusqlite::OptionalExtension;
use std::sync::atomic::Ordering;

pub(crate) const DELEGATION_REVIEW_RESULT_KEYS_BY_CHILD_SQL: &str = "SELECT idempotency_key
     FROM mailbox_messages
     WHERE sender_session_id = ?1
       AND idempotency_key >= ?2
       AND idempotency_key < ?3";

fn parse_canonical_review_submission_attempt(suffix: &str) -> Option<u32> {
    if suffix.is_empty()
        || (suffix.len() > 1 && suffix.starts_with('0'))
        || !suffix.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    suffix.parse::<u32>().ok().filter(|attempt| *attempt > 0)
}

/// Returns the highest numeric review submission attempt whose idempotency key
/// is already occupied for `(sender_session_id, delegation_id)` in
/// `mailbox_messages`. Uses the covering `UNIQUE(sender_session_id,
/// idempotency_key)` index without touching message bodies or sorting in
/// SQLite. Callers must hold `delegation_review_recovery_guard` when pairing
/// this read with review custody reservation.
pub(crate) fn max_occupied_delegation_review_submission_attempt_on(
    connection: &rusqlite::Connection,
    sender_session_id: &str,
    delegation_id: &str,
) -> Result<Option<u32>> {
    let (prefix, upper) = delegation_review_result_key_bounds(delegation_id);
    let mut statement = connection
        .prepare(DELEGATION_REVIEW_RESULT_KEYS_BY_CHILD_SQL)
        .context("failed to prepare occupied delegation review attempt query")?;
    let rows = statement
        .query_map(
            rusqlite::params![sender_session_id, &prefix, &upper],
            |row| row.get::<_, String>(0),
        )
        .context("failed to query occupied delegation review attempt keys")?;
    let mut max_attempt: Option<u32> = None;
    for row in rows {
        let key = row.context("failed to read occupied delegation review attempt key")?;
        if let Some(attempt) = key
            .strip_prefix(&prefix)
            .and_then(parse_canonical_review_submission_attempt)
        {
            max_attempt = Some(max_attempt.map_or(attempt, |current| current.max(attempt)));
        }
    }
    Ok(max_attempt)
}

impl MailboxStore {
    pub(crate) fn delegation_review_result_generation(&self) -> u64 {
        self.delegation_review_result_generation
            .load(Ordering::Acquire)
    }

    pub(crate) fn read_delegation_review_result_for_recovery(
        &self,
        sender_session_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<MailboxIdempotencyRecord>> {
        let _recovery_guard = self
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        self.read_idempotent_message(sender_session_id, idempotency_key)
    }

    /// Serializes a delegation review-result recovery cache check and lookup
    /// against `append_delegation_review_result` under
    /// `delegation_review_recovery_guard`.
    ///
    /// `should_skip` runs while holding the guard (preserving
    /// mailbox-before-state lock order when the caller inspects `StateInner`)
    /// so a negative cache hit can never bypass a SQLite commit that has not
    /// yet advanced `delegation_review_result_generation`. Returning `true`
    /// skips SQLite I/O; returning `false` reads the idempotency record under
    /// the same guard.
    pub(crate) fn probe_delegation_review_result_for_recovery(
        &self,
        sender_session_id: &str,
        idempotency_key: &str,
        should_skip: impl FnOnce(u64) -> bool,
    ) -> Result<Option<(Option<MailboxIdempotencyRecord>, u64)>> {
        #[cfg(test)]
        if let Some(hook) = self
            .before_review_recovery_probe_guard
            .lock()
            .expect("before_review_recovery_probe_guard mutex poisoned")
            .take()
        {
            hook();
        }
        let _recovery_guard = self
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        let generation = self
            .delegation_review_result_generation
            .load(Ordering::Acquire);
        if should_skip(generation) {
            return Ok(None);
        }
        let record = self.read_idempotent_message(sender_session_id, idempotency_key)?;
        Ok(Some((record, generation)))
    }

    pub(crate) fn list_for_session(&self, session_id: &str) -> Result<Vec<MailboxSummary>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        mailbox_summaries_for_session(&connection, session_id)
    }

    #[cfg(test)]
    pub(crate) fn read_range(
        &self,
        session_id: &str,
        mailbox_id: &str,
        after_sequence: Option<u64>,
        limit: u64,
    ) -> Result<MailboxReadResponse> {
        self.read_range_with_issuance(session_id, mailbox_id, after_sequence, limit, true)
    }

    pub(crate) fn read_range_with_issuance(
        &self,
        session_id: &str,
        mailbox_id: &str,
        after_sequence: Option<u64>,
        limit: u64,
        issue_receipt: bool,
    ) -> Result<MailboxReadResponse> {
        self.read_range_authorized(
            session_id,
            mailbox_id,
            after_sequence,
            limit,
            issue_receipt,
            || Ok(()),
        )
    }

    pub(crate) fn read_range_authorized<G>(
        &self,
        session_id: &str,
        mailbox_id: &str,
        after_sequence: Option<u64>,
        limit: u64,
        issue_receipt: bool,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxReadResponse> {
        let limit = limit.clamp(1, 200);
        let _write_guard = if issue_receipt {
            Some(self.lock_writer("recording mailbox page issuance")?)
        } else {
            None
        };
        let mut connection = self.connection()?;
        // Snapshot authorization, cursor, and rows together, including when
        // another store connection acknowledges concurrently.
        let transaction = if issue_receipt {
            begin_mailbox_write(&mut connection, "recording mailbox page issuance")?
        } else {
            connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                .context("failed to begin mailbox preview snapshot")?
        };
        require_mailbox_read_participant(&transaction, mailbox_id, session_id)?;
        let processed_through = mailbox_processed_through(&transaction, mailbox_id, session_id)?;
        let after_sequence = after_sequence.unwrap_or(processed_through);
        let mut statement = transaction
            .prepare(
                "SELECT id, mailbox_id, sequence, sender_session_id, sender_name,
                        target_session_id, target_name, created_at, class, topic,
                        state_stamp, body, idempotency_key, unread_depth_at_append,
                        notification_disposition, test_request_json
                 FROM mailbox_messages
                 WHERE mailbox_id = ?1 AND sequence > ?2
                   AND NOT (
                     target_session_id = ?4
                     AND COALESCE(topic, '') GLOB ?5
                   )
                 ORDER BY sequence
                 LIMIT ?3",
            )
            .context("failed to prepare mailbox range query")?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    mailbox_id,
                    after_sequence,
                    limit + 1,
                    session_id,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                mailbox_message_from_row,
            )
            .context("failed to query mailbox messages")?;
        let mut messages = rows
            .map(|row| row.context("failed to decode mailbox message"))
            .collect::<Result<Vec<_>>>()?;
        drop(statement);
        let has_more = messages.len() as u64 > limit;
        messages.truncate(limit as usize);
        let next_after_sequence = messages.last().map(|message| message.sequence);
        let receipt = if let Some(through) = next_after_sequence.filter(|_| issue_receipt) {
            let candidate = uuid::Uuid::new_v4().to_string();
            transaction.execute(
                "INSERT INTO mailbox_read_pages(receipt, mailbox_id, session_id, after_sequence, through_sequence)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(mailbox_id, session_id, after_sequence, through_sequence) DO NOTHING",
                rusqlite::params![candidate, mailbox_id, session_id, after_sequence, through],
            )?;
            Some(transaction.query_row(
                "SELECT receipt FROM mailbox_read_pages WHERE mailbox_id = ?1 AND session_id = ?2
                 AND after_sequence = ?3 AND through_sequence = ?4",
                rusqlite::params![mailbox_id, session_id, after_sequence, through],
                |row| row.get(0),
            )?)
        } else {
            None
        };
        let _authority = authorize()?;
        transaction
            .commit()
            .map_err(|err| mailbox_sqlite_write_error("committing mailbox page issuance", err))?;
        Ok(MailboxReadResponse {
            receipt_state: None,
            read_key: None,
            page_id: None,
            cursor_generation: None,
            reader_session_id: None,
            messages,
            after_sequence,
            processed_through,
            receipt,
            has_more,
            next_after_sequence,
        })
    }

    pub(crate) fn read_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<MailboxMessage> {
        let connection = self.connection()?;
        // One read transaction: the message, the caller's membership and the
        // recipient's cursor come from the same snapshot.
        let read = connection
            .unchecked_transaction()
            .context("failed to begin the mailbox message read")?;
        let mut message = read
            .query_row(
                "SELECT id, mailbox_id, sequence, sender_session_id, sender_name,
                        target_session_id, target_name, created_at, class, topic,
                        state_stamp, body, idempotency_key, unread_depth_at_append,
                        notification_disposition, test_request_json
                 FROM mailbox_messages
                 WHERE id = ?1
                   AND NOT (
                     target_session_id = ?2
                     AND COALESCE(topic, '') GLOB ?3
                   )",
                rusqlite::params![
                    message_id,
                    session_id,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                mailbox_message_from_row,
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => mailbox_store_error(
                    MailboxStoreErrorKind::NotFound,
                    "mailbox message not found",
                ),
                other => anyhow!(other),
            })?;
        require_mailbox_read_participant(&read, &message.mailbox_id, session_id)?;
        attach_mailbox_message_current_status(&read, &mut message)?;
        Ok(message)
    }

    pub(crate) fn acknowledge(
        &self,
        session_id: &str,
        mailbox_id: &str,
        expected_processed_through: u64,
        processed_through: u64,
    ) -> Result<MailboxSummary> {
        self.acknowledge_validated(
            session_id,
            mailbox_id,
            None,
            expected_processed_through,
            processed_through,
            None,
        )
        .map(|r| r.0)
    }

    #[cfg(test)]
    pub(crate) fn acknowledge_page(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: &str,
    ) -> Result<MailboxSummary> {
        self.acknowledge_validated(session_id, mailbox_id, Some(receipt), 0, 0, None)
            .map(|r| r.0)
    }

    pub(super) fn acknowledge_page_with_declaration(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: &str,
        generation: Option<u64>,
    ) -> Result<(MailboxSummary, u64)> {
        self.acknowledge_validated(session_id, mailbox_id, Some(receipt), 0, 0, generation)
    }

    fn acknowledge_validated(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: Option<&str>,
        expected_processed_through: u64,
        processed_through: u64,
        declaration_generation: Option<u64>,
    ) -> Result<(MailboxSummary, u64)> {
        self.acknowledge_authorized_with_declaration(
            session_id,
            mailbox_id,
            receipt,
            expected_processed_through,
            processed_through,
            declaration_generation,
            || Ok(()),
        )
    }

    pub(crate) fn acknowledge_authorized<G>(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: Option<&str>,
        expected_processed_through: u64,
        processed_through: u64,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxSummary> {
        self.acknowledge_authorized_with_declaration(
            session_id,
            mailbox_id,
            receipt,
            expected_processed_through,
            processed_through,
            None,
            authorize,
        )
        .map(|result| result.0)
    }

    fn acknowledge_authorized_with_declaration<G>(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: Option<&str>,
        mut expected_processed_through: u64,
        mut processed_through: u64,
        declaration_generation: Option<u64>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<(MailboxSummary, u64)> {
        if processed_through < expected_processed_through {
            return Err(mailbox_store_error(
                MailboxStoreErrorKind::Validation,
                "mailbox acknowledgement cannot move backwards",
            ));
        }
        let write_guard = self.lock_writer("waiting to begin mailbox acknowledgement")?;
        let mut connection = self.connection()?;
        let transaction =
            begin_mailbox_write(&mut connection, "beginning mailbox acknowledgement")?;
        require_mailbox_participant(&transaction, mailbox_id, session_id)?;
        let current = mailbox_processed_through(&transaction, mailbox_id, session_id)?;
        let mut receipt_through = None;
        if let Some(receipt) = receipt {
            let page = transaction.query_row(
                "SELECT after_sequence, through_sequence FROM mailbox_read_pages
                 WHERE receipt = ?1 AND mailbox_id = ?2 AND session_id = ?3",
                rusqlite::params![receipt, mailbox_id, session_id],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            ).optional()?.ok_or_else(|| mailbox_store_error(
                MailboxStoreErrorKind::Validation, "mailbox receipt was not issued to this participant and mailbox; read again",
            ))?;
            // A later page must not acknowledge an earlier unprocessed visible
            // page, even if both have been read. Hidden review rows are not gaps.
            if page.1 > current
                && transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox_messages WHERE mailbox_id = ?1
                 AND sequence > ?2 AND sequence <= ?3
                 AND NOT (target_session_id = ?4 AND COALESCE(topic, '') GLOB ?5))",
                    rusqlite::params![
                        mailbox_id,
                        current,
                        page.0,
                        session_id,
                        DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                    ],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "mailbox receipt skips an unacknowledged page; read from the current cursor and process it first",
                ));
            }
            expected_processed_through = current;
            processed_through = page.1.max(current);
            receipt_through = Some(page.1);
        }
        let latest_sequence: u64 = transaction.query_row(
            "SELECT next_sequence - 1 FROM mailboxes WHERE id = ?1",
            rusqlite::params![mailbox_id],
            |row| row.get(0),
        )?;
        if processed_through > latest_sequence {
            return Err(mailbox_store_error(
                MailboxStoreErrorKind::Validation,
                format!(
                    "mailbox acknowledgement {} exceeds latest sequence {}",
                    processed_through, latest_sequence
                ),
            ));
        }
        if processed_through > current {
            if expected_processed_through != current {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "mailbox acknowledgement conflict: cursor changed; read again",
                ));
            }
            // Numeric compatibility is NOT a bypass. Every visible row in the
            // advance must have been issued; already processed history needs no
            // backfill at upgrade. Own messages remain visible, hidden review
            // payloads do not. Issuance records never certify comprehension.
            let unissued = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM mailbox_messages m WHERE m.mailbox_id = ?1
                 AND m.sequence > ?2 AND m.sequence <= ?3
                 AND NOT (m.target_session_id = ?4 AND COALESCE(m.topic, '') GLOB ?5)
                 AND NOT EXISTS(SELECT 1 FROM mailbox_read_pages p
                     WHERE p.mailbox_id = m.mailbox_id AND p.session_id = ?4
                     AND p.after_sequence < m.sequence
                     AND p.through_sequence >= m.sequence))",
                rusqlite::params![
                    mailbox_id,
                    current,
                    processed_through,
                    session_id,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                |row| row.get::<_, bool>(0),
            )?;
            if unissued {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "mailbox acknowledgement includes messages not issued to this participant; read from the current cursor using the current MCP/CLI bridge, process, then acknowledge. Old bridges without issueReceipt only preview: upgrade/restart the bridge or use the current CLI",
                ));
            }
            if receipt.is_some() {
                // When a participant replies before acknowledging its read page,
                // the send could not auto-advance past the unacknowledged page.
                // After the page itself is validated and issued, advance across
                // any immediately contiguous messages authored by this same
                // participant (using the `(mailbox_id, sequence)` unique index)
                // and stop at the first non-own message so unread inbound mail
                // is never skipped.
                let mut trailing = transaction.prepare(
                    "SELECT sequence, sender_session_id, target_session_id
                     FROM mailbox_messages
                     WHERE mailbox_id = ?1 AND sequence > ?2
                     ORDER BY sequence ASC",
                )?;
                let mut rows = trailing.query(rusqlite::params![mailbox_id, processed_through])?;
                while let Some(row) = rows.next()? {
                    let seq: u64 = row.get(0)?;
                    let sender: String = row.get(1)?;
                    let target: String = row.get(2)?;
                    if seq == processed_through + 1 && sender == session_id && target != session_id
                    {
                        processed_through = seq;
                    } else {
                        break;
                    }
                }
            }
        }
        let updated = transaction
            .execute(
                "UPDATE mailbox_participants
                 SET processed_through = ?4
                 WHERE mailbox_id = ?1
                   AND session_id = ?2
                   AND left_at IS NULL
                   AND processed_through = ?3",
                rusqlite::params![
                    mailbox_id,
                    session_id,
                    expected_processed_through,
                    processed_through
                ],
            )
            .context("failed to update mailbox acknowledgement")?;
        if updated == 0 {
            let current_processed_through = transaction
                .query_row(
                    "SELECT processed_through
                     FROM mailbox_participants
                     WHERE mailbox_id = ?1
                       AND session_id = ?2
                       AND left_at IS NULL",
                    rusqlite::params![mailbox_id, session_id],
                    |row| row.get::<_, u64>(0),
                )
                .map_err(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => mailbox_store_error(
                        MailboxStoreErrorKind::NotFound,
                        "mailbox participant not found",
                    ),
                    other => anyhow!(other),
                })?;
            if current_processed_through < processed_through {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    format!(
                        "mailbox acknowledgement conflict: processedThrough no longer equals {}",
                        expected_processed_through
                    ),
                ));
            }
        }
        let summary =
            mailbox_summaries_in_scope(&transaction, session_id, false, Some(mailbox_id))?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    mailbox_store_error(
                        MailboxStoreErrorKind::NotFound,
                        "mailbox not found while acknowledging",
                    )
                })?;
        if let (Some(receipt), Some(through), Some(generation)) =
            (receipt, receipt_through, declaration_generation)
        {
            transaction.execute(
                "INSERT INTO mailbox_continuation_declarations(session_id, mailbox_id, receipt, through_sequence, turn_generation, declared_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_id, mailbox_id, receipt) DO UPDATE SET
                   turn_generation=excluded.turn_generation, declared_at=excluded.declared_at",
                rusqlite::params![session_id, mailbox_id, receipt, through, generation, stamp_now()],
            )?;
        }
        let _authority = authorize()?;
        transaction
            .commit()
            .map_err(|err| mailbox_sqlite_write_error("committing mailbox acknowledgement", err))?;
        drop(connection);
        drop(write_guard);
        Ok((summary, receipt_through.unwrap_or(processed_through)))
    }
}
