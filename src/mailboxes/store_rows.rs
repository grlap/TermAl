// The SQL helpers the store's operations share: starting a write
// transaction, validating an append's input, participant keys and rows,
// message rows, mailbox summaries, participant checks and cursors, and
// the message preview. Does not own a whole operation. New file, split
// from mailboxes.rs.

use crate::delegation_review_results::{
    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN, reserved_delegation_review_message,
};
use crate::mailbox_status_text::mailbox_wake_state_sentence;
use crate::mailbox_test_request_custody::{
    mailbox_test_payload_from_row, mailbox_test_scope_from_row,
};
use crate::mailboxes::{
    MAX_MAILBOX_BODY_BYTES, MAX_MAILBOX_METADATA_BYTES, MailboxAppendInput,
    MailboxIdempotencyRecord, MailboxMessage, MailboxParticipant, MailboxStoreError,
    MailboxStoreErrorKind, MailboxSummary, mailbox_preview, mailbox_store_error,
};
use crate::wire::{ApiError, ApiErrorKind};
use anyhow::{Context, Result, anyhow};

pub(crate) fn begin_mailbox_write<'connection>(
    connection: &'connection mut rusqlite::Connection,
    operation: &str,
) -> Result<rusqlite::Transaction<'connection>> {
    connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| mailbox_sqlite_write_error(operation, err))
}

pub(crate) fn mailbox_sqlite_write_error(operation: &str, err: rusqlite::Error) -> anyhow::Error {
    if matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    ) {
        return mailbox_store_error(
            MailboxStoreErrorKind::Retryable,
            format!(
                "mailbox storage is temporarily busy while {operation}; no mailbox write was \
                 committed by this operation, so retry the same request"
            ),
        );
    }
    anyhow!(err).context(format!("failed while {operation}"))
}

pub(crate) fn validate_mailbox_append_input(input: &MailboxAppendInput) -> Result<()> {
    validate_mailbox_append_shape(input)?;
    if reserved_delegation_review_message(input.topic.as_deref(), &input.idempotency_key) {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "delegation review topics and keys are reserved for internal result custody",
        ));
    }
    Ok(())
}

pub(super) fn validate_mailbox_append_shape(input: &MailboxAppendInput) -> Result<()> {
    if input.sender_session_id == input.target_session_id {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox messages must target another session",
        ));
    }
    if input.sender_session_id.trim().is_empty()
        || input.target_session_id.trim().is_empty()
        || input.idempotency_key.trim().is_empty()
    {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox sender, target, and idempotency key are required",
        ));
    }
    if input.body.trim().is_empty() {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox message cannot be empty",
        ));
    }
    if input.idempotency_key.len() > 256 {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox idempotency key exceeds 256 bytes",
        ));
    }
    if input.body.len() > MAX_MAILBOX_BODY_BYTES {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            format!("mailbox body exceeds {MAX_MAILBOX_BODY_BYTES} bytes"),
        ));
    }
    if input
        .topic
        .as_ref()
        .is_some_and(|topic| topic.len() > MAX_MAILBOX_METADATA_BYTES)
    {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            format!("mailbox topic exceeds {MAX_MAILBOX_METADATA_BYTES} bytes"),
        ));
    }
    if input
        .state_stamp
        .as_ref()
        .is_some_and(|state_stamp| state_stamp.len() > MAX_MAILBOX_METADATA_BYTES)
    {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            format!("mailbox state stamp exceeds {MAX_MAILBOX_METADATA_BYTES} bytes"),
        ));
    }
    Ok(())
}

pub(crate) fn mailbox_participant_key(left: &str, right: &str) -> String {
    let mut participants = [left, right];
    participants.sort_unstable();
    serde_json::to_string(&participants).expect("mailbox participant ids should serialize")
}

pub(crate) fn upsert_mailbox_participant(
    transaction: &rusqlite::Transaction<'_>,
    mailbox_id: &str,
    session_id: &str,
    display_name: &str,
    now: &str,
    preserve_name: bool,
) -> Result<()> {
    transaction
        .execute(
            "INSERT INTO mailbox_participants(
               mailbox_id, session_id, display_name, processed_through, joined_at, left_at
             ) VALUES(?1, ?2, ?3, 0, ?4, NULL)
             ON CONFLICT(mailbox_id, session_id) DO UPDATE SET
               display_name = CASE WHEN ?5 THEN display_name ELSE excluded.display_name END",
            rusqlite::params![mailbox_id, session_id, display_name, now, preserve_name],
        )
        .context("failed to upsert mailbox participant")?;
    Ok(())
}

pub(crate) fn mailbox_message_for_idempotency_key(
    connection: &rusqlite::Connection,
    sender_session_id: &str,
    idempotency_key: &str,
) -> Result<Option<MailboxIdempotencyRecord>> {
    match connection.query_row(
        "SELECT mailbox_id, id, sequence, sender_name, target_session_id,
                target_name, body, topic, state_stamp, unread_depth_at_append,
                dispatch_outcome, test_request_json, test_request_scope_json
         FROM mailbox_messages
         WHERE sender_session_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![sender_session_id, idempotency_key],
        |row| {
            Ok(MailboxIdempotencyRecord {
                test_request: mailbox_test_payload_from_row(row, 11)?,
                test_request_scope: mailbox_test_scope_from_row(row, 12)?,
                sender_session_id: sender_session_id.to_owned(),
                idempotency_key: idempotency_key.to_owned(),
                mailbox_id: row.get(0)?,
                message_id: row.get(1)?,
                sequence: row.get(2)?,
                sender_name: row.get(3)?,
                target_session_id: row.get(4)?,
                target_name: row.get(5)?,
                body: row.get(6)?,
                topic: row.get(7)?,
                state_stamp: row.get(8)?,
                unread_depth_at_append: row.get(9)?,
                dispatch_outcome: row.get(10)?,
            })
        },
    ) {
        Ok(message) => Ok(Some(message)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(err).context("failed to look up mailbox idempotency key"),
    }
}

pub(crate) fn mailbox_message_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<MailboxMessage> {
    let notification_state: String = row.get(14)?;
    Ok(MailboxMessage {
        test_request: mailbox_test_payload_from_row(row, 15)?,
        notification_cause: None,
        id: row.get(0)?,
        mailbox_id: row.get(1)?,
        sequence: row.get(2)?,
        sender_session_id: row.get(3)?,
        sender_name: row.get(4)?,
        target_session_id: row.get(5)?,
        target_name: row.get(6)?,
        created_at: row.get(7)?,
        class: row.get(8)?,
        topic: row.get(9)?,
        state_stamp: row.get(10)?,
        body: row.get(11)?,
        idempotency_key: row.get(12)?,
        unread_depth_at_append: row.get(13)?,
        notification_summary: mailbox_wake_state_sentence(&notification_state),
        notification_state,
        current_status: None,
    })
}

pub(crate) fn mailbox_summaries_for_session(
    connection: &rusqlite::Connection,
    session_id: &str,
) -> Result<Vec<MailboxSummary>> {
    mailbox_summaries_for_session_with_empty(connection, session_id, false)
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_MAILBOX_SUMMARY_ROW: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(crate) fn mailbox_summaries_for_session_with_empty(
    connection: &rusqlite::Connection,
    session_id: &str,
    include_empty: bool,
) -> Result<Vec<MailboxSummary>> {
    mailbox_summaries_in_scope(connection, session_id, include_empty, None)
}

pub(super) fn mailbox_summaries_in_scope(
    connection: &rusqlite::Connection,
    session_id: &str,
    include_empty: bool,
    mailbox_id: Option<&str>,
) -> Result<Vec<MailboxSummary>> {
    // An acknowledgement holds the writer and connection. Use the mailbox key
    // in SQL so unread counts, latest messages and participants stay target-only.
    let mailbox_filter = if mailbox_id.is_some() {
        "AND m.id = ?4"
    } else {
        ""
    };
    let mut statement = connection
        .prepare(&format!(
            "SELECT m.id, COALESCE(latest.sequence, 0),
                    (
                      SELECT COUNT(*)
                      FROM mailbox_messages unread
                      WHERE unread.mailbox_id = m.id
                        AND unread.target_session_id = ?1
                        AND unread.sequence > mine.processed_through
                        AND COALESCE(unread.topic, '') NOT GLOB ?2
                    ),
                    latest.body, latest.created_at
             FROM mailboxes m
             JOIN mailbox_participants mine
               ON mine.mailbox_id = m.id AND mine.session_id = ?1
             LEFT JOIN mailbox_messages latest
               ON latest.mailbox_id = m.id
              AND latest.sequence = (
                SELECT MAX(candidate.sequence)
                FROM mailbox_messages candidate
                WHERE candidate.mailbox_id = m.id
                  AND COALESCE(candidate.topic, '') NOT GLOB ?2
              )
             WHERE mine.left_at IS NULL AND (?3 OR latest.id IS NOT NULL) {mailbox_filter}
             ORDER BY COALESCE(latest.created_at, m.created_at) DESC, m.id",
        ))
        .context("failed to prepare mailbox summary query")?;
    let params: [&dyn rusqlite::ToSql; 3] = [
        &session_id,
        &DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN,
        &include_empty,
    ];
    let params = params
        .into_iter()
        .chain(mailbox_id.iter().map(|id| id as &dyn rusqlite::ToSql));
    let rows = statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .context("failed to query mailbox summaries")?;
    let mut summaries = Vec::new();
    for row in rows {
        let (id, latest_sequence, unread_count, latest_body, latest_message_at) =
            row.context("failed to decode mailbox summary")?;
        #[cfg(test)]
        TEST_MAILBOX_SUMMARY_ROW.with(|slot| {
            if let Some(observe) = slot.borrow_mut().as_mut() {
                observe(&id);
            }
        });
        summaries.push(MailboxSummary {
            participants: mailbox_participants(connection, &id)?,
            id,
            latest_sequence,
            unread_count,
            latest_message_preview: latest_body.map(|body| mailbox_preview(&body)),
            latest_message_at,
        });
    }
    Ok(summaries)
}

pub(crate) fn mailbox_participants(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
) -> Result<Vec<MailboxParticipant>> {
    let mut statement = connection
        .prepare(
            "SELECT session_id, display_name, processed_through, left_at
             FROM mailbox_participants
             WHERE mailbox_id = ?1
             ORDER BY session_id",
        )
        .context("failed to prepare mailbox participant query")?;
    let rows = statement
        .query_map(rusqlite::params![mailbox_id], |row| {
            Ok(MailboxParticipant {
                session_id: row.get(0)?,
                display_name: row.get(1)?,
                processed_through: row.get(2)?,
                left_at: row.get(3)?,
            })
        })
        .context("failed to query mailbox participants")?;
    rows.map(|row| row.context("failed to decode mailbox participant"))
        .collect()
}

pub(crate) fn mailbox_participant_retired_during_read(before_page: bool) -> ApiError {
    ApiError::conflict(
        "participant_retired_during_read; this mailbox participant is marked as departed; verify current session membership before repeating the identical read",
    )
    .with_kind(ApiErrorKind::MailboxParticipantRetiredDuringRead { before_page })
}

pub(crate) fn require_mailbox_read_participant(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
    session_id: &str,
) -> Result<()> {
    if let Err(error) = require_mailbox_participant(connection, mailbox_id, session_id) {
        // Only an existing row for this exact reader distinguishes retirement
        // from an unknown mailbox. The caller owns the same read transaction.
        if error
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|error| error.kind == MailboxStoreErrorKind::NotFound)
        {
            let retired: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox_participants
                 WHERE mailbox_id=?1 AND session_id=?2 AND left_at IS NOT NULL)",
                    rusqlite::params![mailbox_id, session_id],
                    |row| row.get(0),
                )
                .context("failed to inspect retired mailbox reader")?;
            if retired {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::ParticipantRetiredDuringRead,
                    "mailbox participant is marked as departed during this read",
                ));
            }
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn require_mailbox_participant(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
    session_id: &str,
) -> Result<()> {
    let exists = connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM mailbox_participants
               WHERE mailbox_id = ?1 AND session_id = ?2 AND left_at IS NULL
             )",
            rusqlite::params![mailbox_id, session_id],
            |row| row.get::<_, bool>(0),
        )
        .context("failed to authorize mailbox participant")?;
    if !exists {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::NotFound,
            "mailbox not found for this session",
        ));
    }
    Ok(())
}

pub(crate) fn mailbox_processed_through(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
    session_id: &str,
) -> Result<u64> {
    connection
        .query_row(
            "SELECT processed_through FROM mailbox_participants
             WHERE mailbox_id = ?1 AND session_id = ?2",
            rusqlite::params![mailbox_id, session_id],
            |row| row.get(0),
        )
        .context("failed to read mailbox participant cursor")
}
