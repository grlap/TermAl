//! SQLite mailbox store tests extracted verbatim from `mailboxes.rs`.
//!
//! This child module owns store-level persistence, idempotency, writer-admission,
//! dispatch-finalization, and lifecycle-transition tests. Production mailbox API
//! behavior remains in the module's other files; keep the tests' access inside
//! that module through this child (`pub(super)` at most in the module's files)
//! rather than widening visibility further for tests.

use super::*;
use crate::coordination::persist::remove_empty_test_request_custody_columns_for_test;
use crate::coordination::persist::{
    COORDINATION_SCHEMA_V1_SQL, MAILBOX_READ_PAGES_SCHEMA_SQL, coordination_schema_objects,
    ensure_sqlite_coordination_schema, validate_coordination_schema_version,
    validate_current_coordination_schema,
};
use crate::delegations::DELEGATION_REVIEW_RESULT_TOPIC;
use crate::federation::delivery::FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL;
use crate::federation::link::federation_stale_link;
use crate::mailbox_relay::{
    NATIVE_MAILBOX_RELAY_PEER_UNAVAILABLE, mailbox_relay_current_status_unavailable,
};
use crate::persist::{
    sqlite_state_writer_issued_tickets, wait_for_sqlite_state_writer_issued_tickets,
};
use crate::test_support::temp_root::TestTempRoot;
use std::sync::mpsc;

mod continuation_migration;

struct MailboxTestRoot;

impl MailboxTestRoot {
    fn new() -> TestTempRoot {
        TestTempRoot::create("termal-mailbox-test")
    }
}

fn test_input() -> MailboxAppendInput {
    MailboxAppendInput {
        sender_session_id: "session-sender".to_owned(),
        sender_name: "Sender".to_owned(),
        target_session_id: "session-target".to_owned(),
        target_name: "Target".to_owned(),
        body: "Durable hello".to_owned(),
        idempotency_key: "send-1".to_owned(),
        topic: Some("coordination".to_owned()),
        state_stamp: Some("rev-7".to_owned()),
    }
}

#[test]
fn mailbox_acknowledgement_rejects_a_message_not_in_the_issued_page() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let first = store.append(&test_input()).unwrap();
    let mut second = test_input();
    second.idempotency_key = "unissued-second".to_owned();
    second.body = "Unissued obligation B".to_owned();
    store.append(&second).unwrap();
    let page = store
        .read_range("session-target", &first.mailbox_id, None, 1)
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].sequence, 1);
    let result = store.acknowledge("session-target", &first.mailbox_id, 0, 2);
    let cursor = mailbox_processed_through(
        &store.connection().unwrap(),
        &first.mailbox_id,
        "session-target",
    )
    .unwrap();
    assert!(
        result.is_err(),
        "ack of unissued obligation B (#2) succeeded; processedThrough={cursor}"
    );
    assert_eq!(cursor, 0, "rejected ack must not process obligation B");
}

#[test]
fn mailbox_preview_neither_acquires_writer_admission_nor_records_issuance() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let first = store.append(&test_input()).unwrap();
    let guard = store
        .lock_writer("holding writer during preview test")
        .unwrap();
    store
        .connection()
        .unwrap()
        .execute_batch("PRAGMA query_only = ON")
        .unwrap();
    let page = store
        .read_range_with_issuance("session-target", &first.mailbox_id, None, 1, false)
        .unwrap();
    assert_eq!(page.messages[0].sequence, 1);
    assert_eq!(page.processed_through, 0);
    assert_eq!(page.receipt, None);
    assert_eq!(page.next_after_sequence, Some(1));
    assert!(!page.has_more);
    assert_eq!(
        store
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM mailbox_read_pages", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    store
        .connection()
        .unwrap()
        .execute_batch("PRAGMA query_only = OFF")
        .unwrap();
    drop(guard);
    assert_eq!(
        mailbox_api_error(
            store
                .acknowledge("session-target", &first.mailbox_id, 0, 1)
                .unwrap_err()
        )
        .status,
        StatusCode::CONFLICT
    );
}

#[test]
fn mailbox_api_status_uses_typed_error_kind_instead_of_message_text() {
    let internal = mailbox_api_error(anyhow!(
        "internal database lookup reported not found and exceeds retry budget"
    ));
    assert_eq!(
        internal.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal wording must never be mistaken for a client classification"
    );

    let not_found = mailbox_api_error(mailbox_store_error(
        MailboxStoreErrorKind::NotFound,
        "mailbox not found",
    ));
    assert_eq!(not_found.status, StatusCode::NOT_FOUND);
    let conflict = mailbox_api_error(mailbox_store_error(
        MailboxStoreErrorKind::Conflict,
        "mailbox cursor conflict",
    ));
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    let validation = mailbox_api_error(mailbox_store_error(
        MailboxStoreErrorKind::Validation,
        "mailbox input exceeds limit",
    ));
    assert_eq!(validation.status, StatusCode::BAD_REQUEST);
    let retryable = mailbox_api_error(mailbox_sqlite_write_error(
        "beginning mailbox acknowledgement",
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_owned()),
        ),
    ));
    assert_eq!(retryable.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        retryable
            .message
            .contains("no mailbox write was committed by this operation"),
        "rollback-safe SQLite errors must carry the structural MCP replay clause"
    );
}

#[test]
fn mailbox_receipts_require_order_and_are_bound_to_the_issued_participant() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let first = store.append(&test_input()).unwrap();
    let mut input = test_input();
    input.idempotency_key = "page-two".into();
    store.append(&input).unwrap();
    let one = store
        .read_range("session-target", &first.mailbox_id, None, 1)
        .unwrap();
    assert!(one.has_more);
    assert_eq!(one.next_after_sequence, Some(1));
    let two = store
        .read_range(
            "session-target",
            &first.mailbox_id,
            one.next_after_sequence,
            1,
        )
        .unwrap();
    assert!(!two.has_more);
    assert_eq!(two.next_after_sequence, Some(2));
    let token = one.receipt.as_deref().unwrap();
    assert_eq!(
        store
            .read_range("session-target", &first.mailbox_id, None, 1)
            .unwrap()
            .receipt,
        one.receipt,
        "an identical lost read response can be recovered"
    );
    for invalid in ["forged-receipt", &format!("{token}-changed")] {
        assert!(
            store
                .acknowledge_page("session-target", &first.mailbox_id, invalid)
                .is_err()
        );
    }
    assert!(
        store
            .acknowledge_page("session-sender", &first.mailbox_id, token)
            .is_err()
    );
    let mut other = test_input();
    other.sender_session_id = "third-peer".into();
    other.idempotency_key = "other-mailbox".into();
    let other = store.append(&other).unwrap();
    assert!(
        store
            .acknowledge_page("session-target", &other.mailbox_id, token)
            .is_err()
    );
    assert!(
        store
            .acknowledge_page(
                "session-target",
                &first.mailbox_id,
                two.receipt.as_deref().unwrap()
            )
            .unwrap_err()
            .to_string()
            .contains("skips an unacknowledged page")
    );
    assert_eq!(
        mailbox_processed_through(
            &store.connection().unwrap(),
            &first.mailbox_id,
            "session-target"
        )
        .unwrap(),
        0
    );
    store
        .acknowledge_page("session-target", &first.mailbox_id, token)
        .unwrap();
    store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            two.receipt.as_deref().unwrap(),
        )
        .unwrap();
    store
        .acknowledge_page("session-target", &first.mailbox_id, token)
        .unwrap();
    let empty = store
        .read_range("session-target", &first.mailbox_id, None, 1)
        .unwrap();
    assert_eq!(empty.processed_through, 2);
    assert!(empty.messages.is_empty());
    assert_eq!(empty.receipt, None);
    assert_eq!(empty.next_after_sequence, None);
    assert!(!empty.has_more);
}

#[test]
fn mailbox_receipt_survives_send_restart_and_lost_ack_response() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).unwrap();
    let first = store.append(&test_input()).unwrap();
    let page = store
        .read_range("session-target", &first.mailbox_id, None, 1)
        .unwrap();
    let mut reply = test_input();
    std::mem::swap(&mut reply.sender_session_id, &mut reply.target_session_id);
    reply.idempotency_key = "reply-before-ack".into();
    let reply_receipt = store.append(&reply).unwrap();
    assert_eq!(reply_receipt.sender_processed_through, 0);
    assert!(!reply_receipt.sender_cursor_advanced);
    let error = store
        .acknowledge("session-target", &first.mailbox_id, 0, 2)
        .unwrap_err();
    assert_eq!(
        mailbox_api_error(error).status,
        StatusCode::CONFLICT,
        "a reply appended after the page was read has not been issued"
    );
    drop(store);
    let store = MailboxStore::open(&path).unwrap();
    store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page.receipt.as_deref().unwrap(),
        )
        .unwrap();
    let own = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    assert_eq!(
        own.processed_through, 2,
        "acknowledging the read page receipt covers the contiguous own reply"
    );
    assert!(own.messages.is_empty());
    reply.idempotency_key = "reply-after-ack".into();
    assert_eq!(store.append(&reply).unwrap().sender_processed_through, 3);
    store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page.receipt.as_deref().unwrap(),
        )
        .unwrap();
    assert_eq!(
        mailbox_processed_through(
            &store.connection().unwrap(),
            &first.mailbox_id,
            "session-target"
        )
        .unwrap(),
        3
    );
}

#[test]
fn mailbox_explicit_read_and_exact_lookup_cannot_bypass_an_unissued_gap() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let first = store.append(&test_input()).unwrap();
    store
        .read_message("session-target", &first.message_id)
        .unwrap();
    assert!(
        store
            .acknowledge("session-target", &first.mailbox_id, 0, 1)
            .is_err(),
        "exact lookup is not page issuance"
    );
    let mut input = test_input();
    input.idempotency_key = "skipped-second".into();
    store.append(&input).unwrap();
    let later = store
        .read_range("session-target", &first.mailbox_id, Some(1), 10)
        .unwrap();
    assert!(
        store
            .acknowledge_page(
                "session-target",
                &first.mailbox_id,
                later.receipt.as_deref().unwrap()
            )
            .is_err()
    );
    assert!(
        store
            .acknowledge("session-target", &first.mailbox_id, 0, 2)
            .is_err()
    );
    store
        .read_range("session-target", &first.mailbox_id, None, 1)
        .unwrap();
    store
        .acknowledge("session-target", &first.mailbox_id, 0, 2)
        .unwrap();
}

/// An upgrade from a schema older than the review custody floor builds that
/// floor's covering index; a historical fixture made from a current store must
/// drop it first, as no database of that version ever had it.
fn assert_review_custody_index(connection: &rusqlite::Connection) {
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='mailbox_messages_topic_key_sender'",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        1,
        "the upgrade builds the review custody covering index"
    );
}

#[test]
fn mailbox_version_one_upgrade_preserves_cursors_and_requires_new_issuance() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let first = {
        let store = MailboxStore::open(&path).unwrap();
        let first = store.append(&test_input()).unwrap();
        store
            .read_range("session-target", &first.mailbox_id, None, 10)
            .unwrap();
        store
            .acknowledge("session-target", &first.mailbox_id, 0, 1)
            .unwrap();
        let mut input = test_input();
        input.idempotency_key = "unprocessed-before-upgrade".into();
        store.append(&input).unwrap();
        // Exact old schema and existing durable state, in an isolated fixture.
        remove_empty_test_request_custody_columns_for_test(&store.connection().unwrap());
        store
            .connection()
            .unwrap()
            .execute_batch(
                "DROP TABLE remote_prompt_intents;
             DROP TABLE remote_prompt_receives;
             DROP TABLE federation_executor_outcomes;
             DROP TABLE mailbox_relay_notifications;
             DROP TABLE mailbox_relay_wakes;
             DROP TABLE mailbox_relay_intents;
             DROP TABLE mailbox_relay_associations;
             DROP TABLE mailbox_relay_store;
             DROP TABLE mailbox_continuation_declarations;
             DROP TABLE federation_executor_operations;
             DROP TABLE federation_mailbox_wake_obligations;
             DROP TABLE federation_mailbox_dedup;
             DROP TABLE federation_mailbox_intents;
             DROP TABLE federation_mailbox_retired_namespaces;
             DROP TABLE mailbox_read_pages;
             DROP INDEX mailbox_messages_topic_key_sender;
             UPDATE meta SET value = '1' WHERE key = 'coordination_schema_version';",
            )
            .unwrap();
        first
    };
    let store = MailboxStore::open(&path).unwrap();
    assert_eq!(
        mailbox_processed_through(
            &store.connection().unwrap(),
            &first.mailbox_id,
            "session-target"
        )
        .unwrap(),
        1
    );
    store
        .acknowledge("session-target", &first.mailbox_id, 0, 1)
        .unwrap();
    assert!(
        store
            .acknowledge("session-target", &first.mailbox_id, 1, 2)
            .is_err()
    );
    let page = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    assert_eq!(page.messages[0].sequence, 2);
    store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page.receipt.as_deref().unwrap(),
        )
        .unwrap();
    validate_current_coordination_schema(&store.connection().unwrap()).unwrap();
    assert_review_custody_index(&store.connection().unwrap());
}

#[test]
fn mailbox_version_two_upgrade_preserves_receipts_and_cursor_without_coverage() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let (message, receipt) = {
        let store = MailboxStore::open(&path).unwrap();
        let message = store.append(&test_input()).unwrap();
        let page = store
            .read_range("session-target", &message.mailbox_id, None, 10)
            .unwrap();
        let receipt = page.receipt.unwrap();
        store
            .acknowledge_page("session-target", &message.mailbox_id, &receipt)
            .unwrap();
        remove_empty_test_request_custody_columns_for_test(&store.connection().unwrap());
        store
            .connection()
            .unwrap()
            .execute_batch(
                "DROP TABLE remote_prompt_intents;
             DROP TABLE remote_prompt_receives;
             DROP TABLE federation_executor_outcomes;
             DROP TABLE mailbox_relay_notifications;
             DROP TABLE mailbox_relay_wakes;
             DROP TABLE mailbox_relay_intents;
             DROP TABLE mailbox_relay_associations;
             DROP TABLE mailbox_relay_store;
             DROP TABLE mailbox_continuation_declarations;
             DROP TABLE federation_executor_operations;
             DROP TABLE federation_mailbox_wake_obligations;
             DROP TABLE federation_mailbox_dedup;
             DROP TABLE federation_mailbox_intents;
             DROP TABLE federation_mailbox_retired_namespaces;
             DROP INDEX mailbox_messages_topic_key_sender;
            UPDATE meta SET value='2' WHERE key='coordination_schema_version';",
            )
            .unwrap();
        (message.receipt.clone(), receipt)
    };
    let store = MailboxStore::open(&path).unwrap();
    store
        .acknowledge_page("session-target", &message.mailbox_id, &receipt)
        .unwrap();
    let connection = store.connection().unwrap();
    assert_eq!(
        mailbox_processed_through(&connection, &message.mailbox_id, "session-target").unwrap(),
        1
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM mailbox_read_pages WHERE receipt=?1",
                [&receipt],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        1
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM mailbox_continuation_declarations",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        0
    );
    validate_current_coordination_schema(&connection).unwrap();
    assert_review_custody_index(&connection);
}

#[test]
fn mailbox_version_three_upgrade_preserves_delivery_records_and_receipts() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let (message, receipt) = {
        let store = MailboxStore::open(&path).unwrap();
        let message = store.append(&test_input()).unwrap();
        let page = store
            .read_range("session-target", &message.mailbox_id, None, 10)
            .unwrap();
        let receipt = page.receipt.unwrap();
        store
            .acknowledge_page("session-target", &message.mailbox_id, &receipt)
            .unwrap();
        let connection = store.connection().unwrap();
        remove_empty_test_request_custody_columns_for_test(&connection);
        connection.execute_batch(
            "DROP TABLE remote_prompt_intents;
             DROP TABLE remote_prompt_receives;
             DROP TABLE federation_executor_outcomes;
             DROP TABLE mailbox_relay_notifications;
             DROP TABLE mailbox_relay_wakes;
             DROP TABLE mailbox_relay_intents;
             DROP TABLE mailbox_relay_associations;
             DROP TABLE mailbox_relay_store;
             DROP TABLE mailbox_continuation_declarations;
             DROP TABLE federation_executor_operations;
             DROP INDEX mailbox_messages_topic_key_sender;
             DROP INDEX federation_mailbox_intents_pending;
             DROP INDEX federation_mailbox_wakes_pending;
             UPDATE meta SET value='3' WHERE key='coordination_schema_version';
             INSERT INTO federation_mailbox_intents
              (sender_session_id,idempotency_key,sender_host_id,owner_session_id,owner_creation_id,
               target_session_id,canonical_digest,envelope_json,state,payload,payload_bytes)
             VALUES('sender','key','host','owner','creation','target','digest','envelope',
                    'appendOutcomeUnknown','payload',7);
             INSERT INTO federation_mailbox_dedup
              (sender_host_id,sender_session_id,idempotency_key,target_session_id,canonical_digest,state)
             VALUES('host','sender','key','target','digest','refused');
             INSERT INTO federation_mailbox_retired_namespaces VALUES('retired','retired-at');"
        ).unwrap();
        connection.execute(
            "INSERT INTO federation_mailbox_wake_obligations VALUES(?1,'target','binding','pending')",
            [&message.message_id],
        ).unwrap();
        validate_coordination_schema_version(&connection, "3").unwrap();
        (message.receipt.clone(), receipt)
    };
    let store = MailboxStore::open(&path).unwrap();
    store
        .acknowledge_page("session-target", &message.mailbox_id, &receipt)
        .unwrap();
    let connection = store.connection().unwrap();
    validate_current_coordination_schema(&connection).unwrap();
    assert_review_custody_index(&connection);
    assert_eq!(
        mailbox_processed_through(&connection, &message.mailbox_id, "session-target").unwrap(),
        1
    );
    for (query, expected) in [
        (
            "SELECT envelope_json || ':' || state || ':' || payload FROM federation_mailbox_intents",
            "envelope:appendOutcomeUnknown:payload",
        ),
        (
            "SELECT canonical_digest || ':' || state FROM federation_mailbox_dedup",
            "digest:refused",
        ),
        (
            "SELECT target_binding_json || ':' || state FROM federation_mailbox_wake_obligations",
            "binding:pending",
        ),
        (
            "SELECT sender_session_id || ':' || retired_at FROM federation_mailbox_retired_namespaces",
            "retired:retired-at",
        ),
    ] {
        assert_eq!(
            connection
                .query_row(query, [], |r| r.get::<_, String>(0))
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM mailbox_continuation_declarations",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM mailbox_read_pages WHERE receipt=?1",
                [&receipt],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        1
    );
}

#[test]
fn mailbox_version_three_failed_upgrade_leaves_the_exact_schema_unchanged() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .unwrap();
    connection
        .execute_batch(MAILBOX_READ_PAGES_SCHEMA_SQL)
        .unwrap();
    connection
        .execute_batch(FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL)
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO meta VALUES('coordination_schema_version','3'); PRAGMA query_only=ON;",
        )
        .unwrap();
    let before = coordination_schema_objects(&connection).unwrap();
    assert!(ensure_sqlite_coordination_schema(&connection).is_err());
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);
    validate_coordination_schema_version(&connection, "3").unwrap();
}

#[test]
fn mailbox_version_one_upgrade_rejects_modified_schema_without_mutation() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO meta VALUES('coordination_schema_version', '1');
         CREATE TABLE foreign_payload(body TEXT);
         INSERT INTO foreign_payload VALUES('retain me');",
        )
        .unwrap();
    let before = coordination_schema_objects(&connection).unwrap();
    assert!(ensure_sqlite_coordination_schema(&connection).is_err());
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);
    assert_eq!(
        connection
            .query_row("SELECT body FROM foreign_payload", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "retain me"
    );
    assert_eq!(
        connection
            .query_row("SELECT value FROM meta", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "1"
    );
}

#[test]
fn mailbox_version_one_unreadable_metadata_is_not_reset_guidance() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .unwrap();
    connection
        .execute_batch("INSERT INTO meta VALUES('coordination_schema_version', x'00');")
        .unwrap();
    let before = coordination_schema_objects(&connection).unwrap();
    let error = ensure_sqlite_coordination_schema(&connection).unwrap_err();
    assert!(format!("{error:#}").contains("failed to read the coordination schema version"));
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);
}

#[test]
fn mailbox_receipt_allows_hidden_review_gaps_but_returns_own_messages() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let mut input = test_input();
    input.topic = Some(DELEGATION_REVIEW_RESULT_TOPIC.into());
    let hidden = store.append_delegation_review_result(&input).unwrap();
    input.topic = None;
    input.idempotency_key = "visible-after-review".into();
    store.append(&input).unwrap();
    let page = store
        .read_range("session-target", &hidden.mailbox_id, None, 1)
        .unwrap();
    assert_eq!(
        page.messages.iter().map(|m| m.sequence).collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(page.next_after_sequence, Some(2));
    assert!(!page.has_more);
    store
        .acknowledge_page(
            "session-target",
            &hidden.mailbox_id,
            page.receipt.as_deref().unwrap(),
        )
        .unwrap();
    let own = store
        .read_range("session-sender", &hidden.mailbox_id, Some(0), 10)
        .unwrap();
    assert_eq!(
        own.messages.iter().map(|m| m.sequence).collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn mailbox_receipt_concurrent_reads_and_replays_share_durable_authority() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).unwrap();
    let first = store.append(&test_input()).unwrap();
    let other = MailboxStore::open(&path).unwrap();
    let receipts =
        crate::tests::phase_sync::run_concurrently([&store, &other].into_iter().map(|reader| {
            let mailbox_id = first.mailbox_id.clone();
            move || {
                let page = reader
                    .read_range("session-target", &mailbox_id, Some(0), 10)
                    .unwrap();
                reader
                    .acknowledge_page(
                        "session-target",
                        &mailbox_id,
                        page.receipt.as_deref().unwrap(),
                    )
                    .unwrap();
                page.receipt
            }
        }));
    assert_eq!(receipts[0], receipts[1]);
    assert_eq!(
        mailbox_processed_through(
            &store.connection().unwrap(),
            &first.mailbox_id,
            "session-target"
        )
        .unwrap(),
        1
    );
}

#[test]
fn mailbox_append_and_acknowledgement_bound_same_file_writer_contention() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open_with_write_admission_timeout(&path, Duration::ZERO)
        .expect("mailbox store should open");
    let coordination_writer_lock = sqlite_state_write_lock(&path);
    assert!(
        Arc::ptr_eq(&coordination_writer_lock, &store.write_lock),
        "writers targeting the same coordination file must share one admission lock"
    );

    let coordination_writer_guard = lock_sqlite_state_writer(&coordination_writer_lock);
    let append_err = store
        .append(&test_input())
        .expect_err("append must fail within its admission deadline");
    assert!(
        append_err
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|err| err.kind == MailboxStoreErrorKind::Retryable),
        "writer admission exhaustion must be a typed retryable error: {append_err:#}"
    );
    assert!(
        append_err
            .to_string()
            .contains("no mailbox write was committed"),
        "pre-transaction rejection must make the safe retry contract explicit: {append_err:#}"
    );
    drop(coordination_writer_guard);
    let receipt = store
        .append(&test_input())
        .expect("append should succeed after writer release");
    store
        .read_range("session-target", &receipt.mailbox_id, None, 10)
        .unwrap();

    let coordination_writer_guard = lock_sqlite_state_writer(&coordination_writer_lock);
    let acknowledge_err = store
        .acknowledge("session-target", &receipt.mailbox_id, 0, 1)
        .expect_err("acknowledgement must fail within its admission deadline");
    assert!(
        acknowledge_err
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|err| err.kind == MailboxStoreErrorKind::Retryable),
        "acknowledgement admission exhaustion must be retryable: {acknowledge_err:#}"
    );
    drop(coordination_writer_guard);
    let summary = store
        .acknowledge("session-target", &receipt.mailbox_id, 0, 1)
        .expect("acknowledgement should succeed after writer release");
    assert_eq!(summary.unread_count, 0);
}

#[test]
fn sqlite_state_writer_admission_serves_request_and_internal_tickets_in_fifo_order() {
    let admission = Arc::new(SqliteStateWriterAdmission::default());
    let first_guard = lock_sqlite_state_writer(&admission);
    let issued_with_holder = sqlite_state_writer_issued_tickets(&admission);

    let request_admission = admission.clone();
    let (request_acquired_tx, request_acquired_rx) = mpsc::channel();
    let (release_request_tx, release_request_rx) = mpsc::channel();
    let request_thread = std::thread::spawn(move || {
        let _guard =
            lock_sqlite_state_writer_for(&request_admission, crate::TEST_PHASE_DEADLOCK_GUARD)
                .expect("queued request writer should acquire before its diagnostic deadline");
        request_acquired_tx
            .send(())
            .expect("request acquisition observer should remain connected");
        release_request_rx
            .recv()
            .expect("request writer should be released");
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 1);

    let internal_admission = admission.clone();
    let (internal_acquired_tx, internal_acquired_rx) = mpsc::channel();
    let internal_thread = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&internal_admission);
        internal_acquired_tx
            .send(())
            .expect("internal acquisition observer should remain connected");
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 2);

    drop(first_guard);
    request_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("the first queued request ticket should acquire first");
    assert!(
        matches!(
            internal_acquired_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ),
        "the later internal ticket must not overtake the request ticket"
    );
    release_request_tx
        .send(())
        .expect("request writer should still be waiting for release");
    internal_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("internal ticket should acquire after request release");

    request_thread
        .join()
        .expect("request writer thread should join");
    internal_thread
        .join()
        .expect("internal writer thread should join");
}

#[test]
fn sqlite_state_writer_admission_skips_a_timed_out_head_ticket() {
    let admission = Arc::new(SqliteStateWriterAdmission::default());
    let first_guard = lock_sqlite_state_writer(&admission);
    let issued_with_holder = sqlite_state_writer_issued_tickets(&admission);

    assert!(
        lock_sqlite_state_writer_for(&admission, Duration::ZERO).is_none(),
        "a queued zero-deadline ticket should cancel"
    );

    let next_admission = admission.clone();
    let (next_acquired_tx, next_acquired_rx) = mpsc::channel();
    let next_thread = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&next_admission);
        next_acquired_tx
            .send(())
            .expect("next-ticket observer should remain connected");
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 2);

    // The canceled ticket becomes queue head only when this holder drops.
    // Advancement must skip it immediately so the next live ticket cannot
    // stall behind a waiter that has already returned a 503.
    drop(first_guard);
    next_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("queue advancement should skip the canceled head ticket");
    next_thread.join().expect("next writer thread should join");
}

#[test]
fn internal_lifecycle_write_waits_through_request_admission_saturation() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = Arc::new(
        MailboxStore::open_with_write_admission_timeout(&path, Duration::ZERO)
            .expect("mailbox store should open"),
    );
    let receipt = store.append(&test_input()).expect("append should succeed");
    let state_writer_lock = sqlite_state_write_lock(&path);
    let state_writer_guard = lock_sqlite_state_writer(&state_writer_lock);

    let lifecycle_store = store.clone();
    let message_id = receipt.message_id.clone();
    let lifecycle_thread = std::thread::spawn(move || {
        lifecycle_store.record_initial_dispatch_outcome(&message_id, "queuedBehindActiveTurn")
    });
    store.wait_for_internal_writer_waiter();

    let mut request_input = test_input();
    request_input.idempotency_key = "request-during-saturation".to_owned();
    request_input.body = "request during saturation".to_owned();
    let request_error = store
        .append(&request_input)
        .expect_err("request writer should retain its bounded admission contract");
    assert!(
        request_error
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|err| err.kind == MailboxStoreErrorKind::Retryable)
    );

    drop(state_writer_guard);
    assert_eq!(
        lifecycle_thread
            .join()
            .expect("lifecycle writer thread should join")
            .expect("lifecycle writer should land after admission releases"),
        MailboxDispatchOutcomeRecord::Recorded {
            state_advanced: true
        }
    );
    assert_eq!(
        store
            .read_message("session-target", &receipt.message_id)
            .expect("message should read")
            .notification_state,
        "queuedBehindActiveTurn"
    );
}

#[test]
fn append_retry_after_reopen_returns_original_durable_receipt() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();

    let first = {
        let store = MailboxStore::open(&path).expect("mailbox store should open");
        store.append(&test_input()).expect("append should succeed")
    };
    assert!(!first.duplicate);
    assert_eq!(first.notification_disposition, "durableButNotWoken");

    let store = MailboxStore::open(&path).expect("mailbox store should reopen");
    store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    store
        .acknowledge("session-target", &first.mailbox_id, 0, 1)
        .expect("target cursor should advance before retry");
    let duplicate = store
        .append(&test_input())
        .expect("idempotent retry should succeed");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.mailbox_id, first.mailbox_id);
    assert_eq!(duplicate.message_id, first.message_id);
    assert_eq!(duplicate.sequence, first.sequence);
    assert_eq!(
        duplicate.unread_depth, first.unread_depth,
        "duplicate must return the original receipt, not recompute depth from the current cursor"
    );
    assert_eq!(duplicate.notification_disposition, "durableButNotWoken");
    assert_eq!(
        store
            .read_range("session-target", &first.mailbox_id, Some(0), 20)
            .expect("messages should read")
            .messages
            .len(),
        1
    );
}

#[test]
fn duplicate_receipt_preserves_dispatch_outcome_while_notification_state_advances() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let committed = store.append(&test_input()).expect("append should succeed");
    assert_eq!(
        store
            .read_message("session-target", &committed.message_id)
            .expect("committed notification state should read")
            .notification_state,
        "durableButNotWoken"
    );

    assert_eq!(
        store
            .record_initial_dispatch_outcome(&committed.message_id, "queuedBehindActiveTurn")
            .expect("initial dispatch outcome should persist"),
        MailboxDispatchOutcomeRecord::Recorded {
            state_advanced: true
        }
    );
    assert_eq!(
        store
            .read_message("session-target", &committed.message_id)
            .expect("queued notification state should read")
            .notification_state,
        "queuedBehindActiveTurn"
    );

    assert_eq!(
        store
            .mark_notifications_delivered_through(
                "session-target",
                &committed.mailbox_id,
                committed.sequence,
            )
            .expect("notification state should advance after runtime acceptance"),
        1
    );
    assert_eq!(
        store
            .read_message("session-target", &committed.message_id)
            .expect("delivered notification state should read")
            .notification_state,
        "deliveredToIdleSession"
    );

    let duplicate = store
        .append(&test_input())
        .expect("idempotent retry should succeed");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, committed.message_id);
    assert_eq!(duplicate.sequence, committed.sequence);
    assert_eq!(duplicate.unread_depth, committed.unread_depth);
    assert_eq!(
        duplicate.notification_disposition, "queuedBehindActiveTurn",
        "duplicate receipts must retain the original dispatch outcome rather than the evolving message state"
    );
}

#[test]
fn concurrent_duplicate_waits_for_the_original_dispatch_outcome() {
    let root = MailboxTestRoot::new();
    let store =
        Arc::new(MailboxStore::open(&root.database_path()).expect("mailbox store should open"));
    let committed = store.append(&test_input()).expect("append should succeed");
    let duplicate_store = store.clone();
    let duplicate_thread = std::thread::spawn(move || duplicate_store.append(&test_input()));

    store.wait_for_dispatch_outcome_waiter(&committed.message_id);
    let mut unrelated_input = test_input();
    unrelated_input.idempotency_key = "unrelated-while-duplicate-waits".to_owned();
    unrelated_input.body = "unrelated message".to_owned();
    let unrelated = store
        .append(&unrelated_input)
        .expect("a parked duplicate must not retain the SQLite writer boundary");
    assert_eq!(unrelated.sequence, committed.sequence + 1);
    store
        .record_initial_dispatch_outcome(&unrelated.message_id, "durableButNotWoken")
        .expect("unrelated dispatch outcome should finalize");

    assert_eq!(
        store
            .record_initial_dispatch_outcome(&committed.message_id, "queuedBehindActiveTurn",)
            .expect("initial dispatch outcome should persist"),
        MailboxDispatchOutcomeRecord::Recorded {
            state_advanced: true
        }
    );

    let duplicate = duplicate_thread
        .join()
        .expect("duplicate append thread should join")
        .expect("duplicate append should succeed");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, committed.message_id);
    assert_eq!(
        duplicate.notification_disposition, "queuedBehindActiveTurn",
        "an in-flight duplicate must not observe the provisional commit state"
    );
}

#[test]
fn duplicate_finalization_wait_returns_retryable_error_at_admission_deadline() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open_with_write_admission_timeout(
        &root.database_path(),
        Duration::from_millis(20),
    )
    .expect("mailbox store should open");
    let committed = store.append(&test_input()).expect("append should succeed");

    let error = store
        .append(&test_input())
        .expect_err("an in-flight duplicate must not wait forever");
    assert!(
        error
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|error| error.kind == MailboxStoreErrorKind::Retryable),
        "duplicate finalization deadline should return the typed retryable error: {error:#}"
    );
    assert!(
        error.to_string().contains("still finalizing"),
        "duplicate error should identify the pending receipt: {error:#}"
    );
    assert!(
        error.to_string().contains(
            "the original mailbox append is durable and replaying the same idempotency key is safe"
        ),
        "duplicate finalization must carry the exact truthful bridge replay clause: {error:#}"
    );

    drop(committed);
    let recovered = store
        .append(&test_input())
        .expect("guard drop should release a later same-key retry");
    assert!(recovered.duplicate);
    assert_eq!(
        recovered.notification_disposition, "durableButNotWoken",
        "an abandoned finalizer must retain the conservative durable receipt"
    );
}

#[test]
fn dropping_dispatch_finalization_guard_releases_waiters_with_durable_fallback() {
    let root = MailboxTestRoot::new();
    let store =
        Arc::new(MailboxStore::open(&root.database_path()).expect("mailbox store should open"));
    let MailboxAppendResult {
        receipt: committed,
        finalization,
    } = store.append(&test_input()).expect("append should succeed");
    let finalization = finalization.expect("fresh append should own finalization");
    let duplicate_store = store.clone();
    let duplicate_thread = std::thread::spawn(move || duplicate_store.append(&test_input()));

    store.wait_for_dispatch_outcome_waiter(&committed.message_id);
    drop(finalization);

    let duplicate = duplicate_thread
        .join()
        .expect("duplicate append thread should join")
        .expect("duplicate append should use the conservative fallback");
    assert!(duplicate.duplicate);
    assert_eq!(
        duplicate.notification_disposition, "durableButNotWoken",
        "guard unwinding must release same-process waiters without fabricating delivery"
    );
}

#[test]
fn initial_dispatch_outcome_cannot_regress_delivered_notification_state() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let committed = store.append(&test_input()).expect("append should succeed");

    assert_eq!(
        store
            .mark_notifications_delivered_through(
                "session-target",
                &committed.mailbox_id,
                committed.sequence,
            )
            .expect("runtime acceptance should mark the notification delivered"),
        1
    );
    assert_eq!(
        store
            .record_initial_dispatch_outcome(&committed.message_id, "queuedBehindActiveTurn",)
            .expect("initial dispatch outcome should persist after runtime acceptance"),
        MailboxDispatchOutcomeRecord::Recorded {
            state_advanced: false
        },
        "delivered state must reject the stale initial transition"
    );

    let message = store
        .read_message("session-target", &committed.message_id)
        .expect("message should read");
    assert_eq!(message.notification_state, "deliveredToIdleSession");
    let duplicate = store
        .append(&test_input())
        .expect("duplicate receipt should read");
    assert_eq!(
        duplicate.notification_disposition, "queuedBehindActiveTurn",
        "immutable receipt outcome remains distinct from delivered lifecycle state"
    );
}

#[test]
fn initial_dispatch_outcome_is_immutable_after_finalization() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let committed = store.append(&test_input()).expect("append should succeed");

    assert_eq!(
        store
            .record_initial_dispatch_outcome(&committed.message_id, "queuedBehindActiveTurn",)
            .expect("first dispatch finalization should persist"),
        MailboxDispatchOutcomeRecord::Recorded {
            state_advanced: true
        }
    );
    assert_eq!(
        store
            .record_initial_dispatch_outcome(&committed.message_id, "deliveredToIdleSession",)
            .expect("duplicate dispatch finalization should be a no-op"),
        MailboxDispatchOutcomeRecord::AlreadyFinalized {
            dispatch_outcome: "queuedBehindActiveTurn".to_owned()
        }
    );

    let duplicate = store
        .append(&test_input())
        .expect("duplicate receipt should read");
    assert_eq!(
        duplicate.notification_disposition, "queuedBehindActiveTurn",
        "a later finalizer must not rewrite the immutable receipt outcome"
    );
    assert_eq!(
        store
            .read_message("session-target", &committed.message_id)
            .expect("message should read")
            .notification_state,
        "queuedBehindActiveTurn",
        "a later finalizer must not advance mutable state using a rejected outcome"
    );
}

#[test]
fn recovery_cannot_regress_delivered_notification_state() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let committed = store.append(&test_input()).expect("append should succeed");
    assert_eq!(
        store
            .record_initial_dispatch_outcome(&committed.message_id, "deliveredToIdleSession",)
            .expect("delivered dispatch outcome should persist"),
        MailboxDispatchOutcomeRecord::Recorded {
            state_advanced: true
        }
    );
    assert_eq!(
        store
            .mark_notifications_recovered_through(
                "session-target",
                &committed.mailbox_id,
                committed.sequence,
                MailboxWakeupRecovery::NeverWoken,
            )
            .expect("recovery bookkeeping should succeed"),
        0,
        "recovery must be a guarded no-op after delivery"
    );

    assert_eq!(
        store
            .read_message("session-target", &committed.message_id)
            .expect("message should read")
            .notification_state,
        "deliveredToIdleSession"
    );
}

#[test]
fn boot_recovery_marks_only_unread_active_participant_notifications() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let first = store.append(&test_input()).expect("append should succeed");
    store
        .record_initial_dispatch_outcome(&first.message_id, "deliveredToIdleSession")
        .expect("delivery should finalize");

    assert_eq!(
        store
            .mark_notifications_recovered_through(
                "session-target",
                &first.mailbox_id,
                first.sequence,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            )
            .expect("boot recovery bookkeeping should succeed"),
        1,
        "an unread active participant's delivered notification should be recovered"
    );
    assert_eq!(
        store
            .mark_notifications_recovered_through(
                "session-target",
                &first.mailbox_id,
                first.sequence,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            )
            .expect("repeating boot recovery should succeed"),
        0,
        "boot recovery must be idempotent"
    );

    store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    store
        .acknowledge("session-target", &first.mailbox_id, 0, first.sequence)
        .expect("acknowledgement should advance the cursor");
    store
        .set_notification_state(&first.message_id, "deliveredToIdleSession")
        .expect("test should isolate the processed-through guard");
    assert_eq!(
        store
            .mark_notifications_recovered_through(
                "session-target",
                &first.mailbox_id,
                first.sequence,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            )
            .expect("acknowledged recovery check should succeed"),
        0,
        "acknowledged rows must not be recovered"
    );

    let mut second_input = test_input();
    second_input.idempotency_key = "send-2".to_owned();
    second_input.body = "Second durable hello".to_owned();
    let second = store
        .append(&second_input)
        .expect("second append should succeed");
    store
        .record_initial_dispatch_outcome(&second.message_id, "deliveredToIdleSession")
        .expect("second delivery should finalize");
    store
        .mark_session_left("session-target")
        .expect("participant should be marked left");
    assert_eq!(
        store
            .mark_notifications_recovered_through(
                "session-target",
                &second.mailbox_id,
                second.sequence,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            )
            .expect("departed participant recovery check should succeed"),
        0,
        "departed participants must not receive recovered notifications"
    );
}

#[test]
fn boot_recovery_lists_every_unread_mailbox_beyond_the_live_pass_cap() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");

    for index in 0..17 {
        let mut input = test_input();
        input.sender_session_id = format!("session-sender-{index}");
        input.sender_name = format!("Sender {index}");
        input.idempotency_key = format!("send-{index}");
        input.body = format!("Durable hello {index}");
        let committed = store.append(&input).expect("append should succeed");
        store
            .record_initial_dispatch_outcome(&committed.message_id, "deliveredToIdleSession")
            .expect("delivery should finalize");
    }

    assert_eq!(
        store
            .wakeups_for_session("session-target", MailboxWakeupRecovery::AllUnreadAfterBoot,)
            .expect("boot wake-up query should succeed")
            .len(),
        17,
        "the one-time boot pass must not strand mailboxes beyond the live recovery cap"
    );
}

#[test]
fn idempotent_retry_ignores_mutable_participant_display_names() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).expect("mailbox store should open");
    let first = store.append(&test_input()).expect("append should succeed");
    store
        .record_initial_dispatch_outcome(&first.message_id, "durableButNotWoken")
        .expect("original receipt should finalize before retry");

    let mut renamed = test_input();
    renamed.sender_name = "Renamed Sender".to_owned();
    renamed.target_name = "Renamed Target".to_owned();
    let duplicate = store
        .append(&renamed)
        .expect("renaming either participant must not change message intent");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, first.message_id);

    let stored = store
        .read_message("session-target", &first.message_id)
        .expect("original durable message should read");
    assert_eq!(stored.sender_name, "Sender");
    assert_eq!(stored.target_name, "Target");
}

#[test]
fn reused_idempotency_key_with_different_intent_is_rejected() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).expect("mailbox store should open");
    store.append(&test_input()).expect("append should succeed");
    let mut conflicting = test_input();
    conflicting.body = "Different message".to_owned();
    let error = store
        .append(&conflicting)
        .expect_err("conflicting retry should fail");
    assert!(error.to_string().contains("different mailbox message"));
}

#[test]
fn acknowledgement_is_forward_only_compare_and_swap() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).expect("mailbox store should open");
    let receipt = store.append(&test_input()).expect("append should succeed");
    store
        .read_range("session-target", &receipt.mailbox_id, None, 10)
        .unwrap();

    let summary = store
        .acknowledge("session-target", &receipt.mailbox_id, 0, 1)
        .expect("matching cursor should advance");
    assert_eq!(summary.unread_count, 0);
    assert_eq!(summary.latest_sequence, 1);
    assert_eq!(
        summary
            .participants
            .iter()
            .find(|participant| participant.session_id == "session-target")
            .expect("target participant should be present")
            .processed_through,
        1,
        "the response prepared inside the transaction must reflect the committed cursor"
    );
    let duplicate = store
        .acknowledge("session-target", &receipt.mailbox_id, 0, 1)
        .expect("an identical retry whose outcome is already satisfied should succeed");
    assert_eq!(duplicate, summary);

    let mut second_input = test_input();
    second_input.idempotency_key = "second-message".to_owned();
    store
        .append(&second_input)
        .expect("second message should append");
    let error = store
        .acknowledge("session-target", &receipt.mailbox_id, 0, 2)
        .expect_err("a stale cursor that requests new progress should conflict");
    assert!(error.to_string().contains("conflict"));
}

#[test]
fn unread_count_includes_only_inbound_messages_above_the_cursor() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).expect("mailbox store should open");
    let first = store.append(&test_input()).expect("append should succeed");

    let mut reply = test_input();
    reply.sender_session_id = "session-target".to_owned();
    reply.sender_name = "Target".to_owned();
    reply.target_session_id = "session-sender".to_owned();
    reply.target_name = "Sender".to_owned();
    reply.idempotency_key = "reply-1".to_owned();
    reply.body = "Outbound from the original target".to_owned();
    store.append(&reply).expect("reply should append");

    let target_summary = store
        .list_for_session("session-target")
        .expect("target summary should read")
        .into_iter()
        .find(|summary| summary.id == first.mailbox_id)
        .expect("target mailbox should exist");
    assert_eq!(
        target_summary.unread_count, 1,
        "the target's own outbound reply must not inflate inbound unread"
    );
    assert_eq!(
        store
            .unread_wakeups_for_session("session-target")
            .expect("wake state should read")[0]
            .unread_count,
        1
    );
}

#[test]
fn mailbox_append_caps_body_and_optional_metadata() {
    let mutations: [fn(&mut MailboxAppendInput); 3] = [
        |input: &mut MailboxAppendInput| {
            input.body = "x".repeat(MAX_MAILBOX_BODY_BYTES + 1);
        },
        |input: &mut MailboxAppendInput| {
            input.topic = Some("x".repeat(MAX_MAILBOX_METADATA_BYTES + 1));
        },
        |input: &mut MailboxAppendInput| {
            input.state_stamp = Some("x".repeat(MAX_MAILBOX_METADATA_BYTES + 1));
        },
    ];
    for mutate in mutations {
        let mut input = test_input();
        mutate(&mut input);
        assert!(
            validate_mailbox_append_input(&input)
                .expect_err("oversized mailbox input should fail")
                .to_string()
                .contains("exceeds")
        );
    }
}

#[test]
fn concurrent_appends_allocate_one_dense_mailbox_sequence() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = Arc::new(MailboxStore::open(&path).expect("mailbox store should open"));
    let mut receipts = crate::tests::phase_sync::run_concurrently((0..4).map(|index| {
        let store = store.clone();
        let mut input = test_input();
        input.idempotency_key = format!("send-{index}");
        input.body = format!("message {index}");
        move || {
            store
                .append(&input)
                .expect("concurrent append should succeed")
        }
    }));
    receipts.sort_by_key(|receipt| receipt.sequence);
    assert_eq!(
        receipts
            .iter()
            .map(|receipt| receipt.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert!(
        receipts
            .windows(2)
            .all(|pair| pair[0].mailbox_id == pair[1].mailbox_id)
    );
}

#[test]
fn appending_again_does_not_resurrect_a_departed_participant() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open(&path).expect("mailbox store should open");
    let first = store.append(&test_input()).expect("append should succeed");
    store
        .mark_session_left("session-target")
        .expect("participant should be marked left");

    let mut second_input = test_input();
    second_input.idempotency_key = "send-2".to_owned();
    second_input.body = "second body".to_owned();
    let error = store
        .append(&second_input)
        .expect_err("append to a departed participant should be rejected");
    assert!(error.to_string().contains("departed mailbox participant"));

    assert!(
        store
            .list_for_session("session-target")
            .expect("departed participant list should read")
            .is_empty(),
        "append upsert must not clear a deletion's left marker"
    );
    let sender_summary = store
        .list_for_session("session-sender")
        .expect("sender mailbox list should read")
        .into_iter()
        .find(|summary| summary.id == first.mailbox_id)
        .expect("sender should retain mailbox history");
    assert!(
        sender_summary
            .participants
            .iter()
            .find(|participant| participant.session_id == "session-target")
            .expect("target snapshot should remain")
            .left_at
            .is_some()
    );
}

#[test]
fn explicit_live_session_reactivation_restores_departed_mailbox_access() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let committed = store.append(&test_input()).expect("append should succeed");
    store
        .mark_session_left("session-target")
        .expect("participant should be marked left");
    assert!(
        store
            .list_for_session("session-target")
            .expect("departed participant list should read")
            .is_empty()
    );

    assert_eq!(
        store
            .reactivate_session("session-target")
            .expect("eligible live participant should reactivate"),
        1
    );
    let summaries = store
        .list_for_session("session-target")
        .expect("reactivated participant should list mailboxes");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, committed.mailbox_id);
    let messages = store
        .read_range("session-target", &committed.mailbox_id, Some(0), 10)
        .expect("reactivated participant should read")
        .messages;
    assert_eq!(messages.len(), 1);
    let acknowledged = store
        .acknowledge(
            "session-target",
            &committed.mailbox_id,
            0,
            committed.sequence,
        )
        .expect("reactivated participant should acknowledge");
    assert_eq!(
        acknowledged
            .participants
            .iter()
            .find(|participant| participant.session_id == "session-target")
            .expect("target participant should remain present")
            .processed_through,
        committed.sequence
    );
}

#[test]
fn mailbox_range_reads_leave_every_participant_cursor_unchanged() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let first = store.append(&test_input()).expect("append should succeed");
    let mailbox_id = first.mailbox_id.clone();
    drop(first);
    let before = store
        .list_for_session("session-target")
        .expect("mailbox summary should read")
        .into_iter()
        .find(|summary| summary.id == mailbox_id)
        .expect("mailbox summary should exist");

    let messages = store
        .read_range("session-target", &mailbox_id, Some(0), 50)
        .expect("mailbox range should read")
        .messages;
    assert_eq!(messages.len(), 1);

    let after = store
        .list_for_session("session-target")
        .expect("mailbox summary should re-read")
        .into_iter()
        .find(|summary| summary.id == mailbox_id)
        .expect("mailbox summary should still exist");
    let before_cursors = before
        .participants
        .iter()
        .map(|participant| (&participant.session_id, participant.processed_through))
        .collect::<Vec<_>>();
    let after_cursors = after
        .participants
        .iter()
        .map(|participant| (&participant.session_id, participant.processed_through))
        .collect::<Vec<_>>();
    assert_eq!(
        after_cursors, before_cursors,
        "human mailbox paging must remain invisible to agent cursors"
    );
}

#[test]
fn reactivation_rollback_restores_only_rows_cleared_by_that_attempt() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");
    let first = store.append(&test_input()).expect("append should succeed");
    store
        .mark_session_left("session-target")
        .expect("participant should be marked left");

    let reactivated = store
        .reactivate_session_rows("session-target")
        .expect("stale participant rows should reactivate");
    assert_eq!(reactivated.len(), 1);

    let mut fresh_input = test_input();
    fresh_input.sender_session_id = "session-other".to_owned();
    fresh_input.sender_name = "Other".to_owned();
    fresh_input.idempotency_key = "other-send".to_owned();
    let fresh = store
        .append(&fresh_input)
        .expect("a fresh mailbox should append after reactivation");

    store
        .restore_reactivated_session_rows("session-target", &reactivated)
        .expect("rollback should restore only the rows it changed");

    assert!(
        store
            .read_range("session-target", &first.mailbox_id, Some(0), 10)
            .is_err(),
        "the originally departed mailbox should be restored to departed"
    );
    assert_eq!(
        store
            .read_range("session-target", &fresh.mailbox_id, Some(0), 10)
            .expect("the newly-created mailbox must remain active")
            .messages
            .len(),
        1
    );
}

#[test]
fn live_session_reactivation_uses_bounded_request_writer_admission() {
    let root = MailboxTestRoot::new();
    let path = root.database_path();
    let store = MailboxStore::open_with_write_admission_timeout(&path, Duration::ZERO)
        .expect("mailbox store should open");
    store.append(&test_input()).expect("append should succeed");
    store
        .mark_session_left("session-target")
        .expect("participant should be marked left");

    let writer_guard = lock_sqlite_state_writer(&store.write_lock);
    let error = store
        .reactivate_session("session-target")
        .expect_err("request-owned reactivation must not wait indefinitely");
    drop(writer_guard);

    assert!(
        error
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|error| error.kind == MailboxStoreErrorKind::Retryable),
        "writer admission exhaustion must remain safely retryable: {error:#}"
    );
    assert!(
        error
            .to_string()
            .contains("reactivating a mailbox participant"),
        "error should identify the contended request operation: {error:#}"
    );
}

// A participant cannot be unread on a message it wrote, so the sender's
// cursor follows its own append. Before this, `unreadCount` (which
// already excludes own sends) and `processedThrough` (which only moved on an
// explicit ack) disagreed, and the natural "ack the sequence I last
// participated in" call failed CAS with a spurious 409.
#[test]
fn mailbox_sender_cursor_follows_its_own_append() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");

    let first = store
        .append(&test_input())
        .expect("first append should commit");
    assert_eq!(first.receipt.sequence, 1);
    drop(first);

    let summaries = store
        .list_for_session("session-sender")
        .expect("sender should list its mailbox");
    let sender_cursor = summaries[0]
        .participants
        .iter()
        .find(|participant| participant.session_id == "session-sender")
        .expect("sender participant should exist")
        .processed_through;
    assert_eq!(
        sender_cursor, 1,
        "the sender's cursor must follow its own message"
    );
    assert_eq!(
        summaries[0].unread_count, 0,
        "a sender is never unread on its own message"
    );

    // The natural ack — expecting the sequence just participated in — must
    // now succeed rather than 409.
    let second = store
        .append(&MailboxAppendInput {
            idempotency_key: "send-2".to_owned(),
            ..test_input()
        })
        .expect("second append should commit");
    assert_eq!(second.receipt.sequence, 2);
    drop(second);
    store
        .acknowledge("session-sender", &summaries[0].id, 2, 2)
        .expect("acking the sequence the sender last participated in must not conflict");
}

// The safety property that makes the above legal: the cursor may only follow
// an own-append when the sender was ALREADY caught up. An unread PEER message
// below the new sequence must block the advance, or an unrelated send would
// silently consume it.
#[test]
fn mailbox_sender_cursor_never_skips_an_unread_peer_message() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).expect("mailbox store should open");

    // Peer writes first; the sender has NOT read it.
    let inbound = store
        .append(&MailboxAppendInput {
            sender_session_id: "session-target".to_owned(),
            sender_name: "Target".to_owned(),
            target_session_id: "session-sender".to_owned(),
            target_name: "Sender".to_owned(),
            idempotency_key: "inbound-1".to_owned(),
            ..test_input()
        })
        .expect("peer append should commit");
    assert_eq!(inbound.receipt.sequence, 1);
    drop(inbound);

    // Now the sender writes its own message at sequence 2.
    let outbound = store
        .append(&MailboxAppendInput {
            idempotency_key: "outbound-1".to_owned(),
            ..test_input()
        })
        .expect("sender append should commit");
    assert_eq!(outbound.receipt.sequence, 2);
    drop(outbound);

    let summaries = store
        .list_for_session("session-sender")
        .expect("sender should list its mailbox");
    let sender_cursor = summaries[0]
        .participants
        .iter()
        .find(|participant| participant.session_id == "session-sender")
        .expect("sender participant should exist")
        .processed_through;
    assert_eq!(
        sender_cursor, 0,
        "the cursor must NOT jump past an unread peer message just because the sender wrote after it"
    );
    assert_eq!(
        summaries[0].unread_count, 1,
        "the unread peer message must remain unread and countable"
    );
}

/// An exact read projects the message's current state: its own wake state
/// and its recipient's cursor, never the sender's. The send receipt stays as
/// it was when the wake state later moves, and a recipient can acknowledge a
/// message that was never woken.
#[test]
fn exact_read_projects_current_wake_and_recipient_acknowledgement() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let receipt = store.append(&test_input()).unwrap();
    let current = |reader: &str| {
        store
            .read_message(reader, &receipt.message_id)
            .expect("a participant reads the exact message")
            .current_status
            .expect("an exact read carries the current status")
    };

    let stored = current("session-sender");
    assert_eq!(stored.notification_state, receipt.notification_disposition);
    assert!(!stored.recipient_acknowledged);
    assert!(chrono::DateTime::parse_from_rfc3339(&stored.observed_at).is_ok());
    assert_eq!(
        stored.summary,
        format!(
            "As of {}: No wake confirmed; the message remains stored. Not yet acknowledged by the recipient.",
            stored.observed_at
        )
    );
    // The sender's own cursor already covers its message: that is no
    // acknowledgement by the recipient.
    assert!(receipt.sender_cursor_advanced);
    assert!(receipt.sender_processed_through >= receipt.sequence);
    // Finalize the original send's outcome, so the duplicate below replays
    // it instead of waiting for a finalizer that this test never runs.
    store
        .record_initial_dispatch_outcome(&receipt.message_id, "durableButNotWoken")
        .expect("the original receipt finalizes before the duplicate");

    for (state, sentence) in [
        (
            "queuedBehindActiveTurn",
            "Wake queued; it waits for the recipient's active turn to end.",
        ),
        (
            "deliveredToIdleSession",
            "Notification delivered to the recipient's session.",
        ),
        (
            "recoveredWake",
            "Wake queued for the recipient by recovery.",
        ),
        (
            "heldBehindPausedQueue",
            "Wake held; it waits for the recipient's paused queue to be resumed.",
        ),
        (
            "waitingForAutomaticRetry",
            "Wake held; it waits for the recipient's due automatic retry, which clears it by itself.",
        ),
        (
            "waitingForProviderCapacity",
            "Wake held; it waits for provider capacity.",
        ),
        (
            "durableButNotWoken",
            "No wake confirmed; the message remains stored.",
        ),
    ] {
        store
            .set_notification_state(&receipt.message_id, state)
            .unwrap();
        for reader in ["session-sender", "session-target"] {
            let message = store.read_message(reader, &receipt.message_id).unwrap();
            assert_eq!(message.notification_summary, sentence, "{reader}: {state}");
            let now = message
                .current_status
                .expect("an exact read carries the current status");
            assert_eq!(now.notification_state, state, "{reader}");
            assert!(!now.recipient_acknowledged, "{reader}: {state}");
            assert_eq!(
                now.summary,
                format!(
                    "As of {}: {sentence} Not yet acknowledged by the recipient.",
                    now.observed_at
                ),
                "{reader}: {state}"
            );
        }
        // A page read carries the same shared sentence for the state. The
        // sender's cursor already covers its own message, so replay from 0.
        let page = store
            .read_range("session-sender", &receipt.mailbox_id, Some(0), 10)
            .unwrap();
        assert_eq!(page.messages.len(), 1, "{state}");
        assert_eq!(page.messages[0].notification_summary, sentence, "{state}");
    }
    assert!(
        mailbox_wake_state_sentence("aFutureState").contains("`aFutureState`"),
        "an unrecognised state is reported as such, never as a failure"
    );

    // The idempotent receipt is unchanged after the wake state moved.
    let duplicate = store.append(&test_input()).unwrap();
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, receipt.message_id);
    assert_eq!(
        duplicate.notification_disposition,
        receipt.notification_disposition
    );

    // Acknowledged without any wake: the state still says no wake was
    // confirmed, and the recipient's acknowledgement is reported on its own.
    store
        .read_range("session-target", &receipt.mailbox_id, None, 10)
        .unwrap();
    store
        .acknowledge("session-target", &receipt.mailbox_id, 0, receipt.sequence)
        .expect("the recipient acknowledges its issued page");
    for reader in ["session-sender", "session-target"] {
        let acknowledged = current(reader);
        assert_eq!(acknowledged.notification_state, "durableButNotWoken");
        assert!(acknowledged.recipient_acknowledged, "{reader}");
        assert_eq!(
            acknowledged.summary,
            format!(
                "As of {}: No wake confirmed; the message remains stored. The recipient has acknowledged it.",
                acknowledged.observed_at
            )
        );
    }
}

/// Every send receipt carries one line beside its disposition: saved, the
/// wake status AT SEND TIME (or "unconfirmed when sent"), that it is not
/// current status, no resend on the receipt alone, and the exact read with
/// the receipt's own returned id. It never asks for a resend or a poll and
/// never promises a wake.
#[test]
fn every_send_receipt_line_names_its_exact_id_and_the_current_status_read() {
    let id = "remote:home-1:mailbox-message-42";
    for duplicate in [false, true] {
        for disposition in [
            "deliveredToIdleSession",
            "queuedBehindActiveTurn",
            "recoveredWake",
            "heldBehindPausedQueue",
            "waitingForAutomaticRetry",
            "waitingForProviderCapacity",
            "durableButNotWoken",
        ] {
            let line = mailbox_send_receipt_note(disposition, id, duplicate);
            let lead = if duplicate {
                "Duplicate send: the original message was saved earlier. "
            } else {
                "Message saved. "
            };
            assert!(line.starts_with(lead), "{line}");
            // A duplicate always names its receipt's disposition AT SEND TIME.
            if disposition == "durableButNotWoken" && !duplicate {
                assert!(
                    line.contains("Wake was unconfirmed when sent; this is not current status."),
                    "{line}"
                );
            } else {
                assert!(
                    line.contains(&format!("Wake status AT SEND TIME: {disposition} (")),
                    "{line}"
                );
                assert!(line.contains("); this is not current status."), "{line}");
            }
            assert!(
                line.contains(" Do not resend based on this receipt alone. "),
                "{line}"
            );
            assert!(
                line.ends_with(&format!(
                    "If current status is needed, use termal_read_mailbox_message({{messageId: \"{id}\"}}) or `termal mailbox read-message --message-id {id}`."
                )),
                "{line}"
            );
            let lower = line.to_lowercase();
            for misleading in [
                "will be woken",
                "will wake",
                "guarantee",
                "poll",
                "retry the send",
                "send it again",
                "resend it",
            ] {
                assert!(
                    !lower.contains(misleading),
                    "{disposition}: `{misleading}` in {line}"
                );
            }
        }
    }
    assert_eq!(
        mailbox_send_receipt_note("durableButNotWoken", "mailbox-message-7", false),
        "Message saved. Wake was unconfirmed when sent; this is not current status. Do not resend based on this receipt alone. If current status is needed, use termal_read_mailbox_message({messageId: \"mailbox-message-7\"}) or `termal mailbox read-message --message-id mailbox-message-7`."
    );

    // The store's receipt gets its line from the HTTP send route; the line
    // names that receipt's own id and disposition, and the JSON fields stay.
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let receipt = store.append(&test_input()).unwrap();
    assert!(receipt.receipt_note.is_none());
    let expected = mailbox_send_receipt_note(
        &receipt.notification_disposition,
        &receipt.message_id,
        false,
    );
    let noted = receipt.clone().with_receipt_note();
    assert_eq!(noted.receipt_note.as_deref(), Some(expected.as_str()));
    let encoded = serde_json::to_value(&noted).unwrap();
    assert_eq!(
        encoded["notificationDisposition"],
        receipt.notification_disposition.as_str()
    );
    assert_eq!(encoded["messageId"], receipt.message_id.as_str());
    assert_eq!(encoded["receiptNote"], expected.as_str());
}

/// The exact read issues no page receipt and moves no cursor, page reads carry
/// no current projection, and only participants can read the message.
#[test]
fn exact_read_moves_no_cursor_and_page_reads_carry_no_current_status() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let receipt = store.append(&test_input()).unwrap();
    let cursor = |session: &str| {
        mailbox_processed_through(&store.connection().unwrap(), &receipt.mailbox_id, session)
            .unwrap()
    };
    let (target_before, sender_before) = (cursor("session-target"), cursor("session-sender"));
    for _ in 0..2 {
        store
            .read_message("session-target", &receipt.message_id)
            .unwrap();
        store
            .read_message("session-sender", &receipt.message_id)
            .unwrap();
    }
    assert_eq!(cursor("session-target"), target_before);
    assert_eq!(cursor("session-sender"), sender_before);
    assert!(
        store
            .acknowledge(
                "session-target",
                &receipt.mailbox_id,
                target_before,
                receipt.sequence
            )
            .is_err(),
        "an exact read issues no page, so it authorizes no acknowledgement"
    );
    let page = store
        .read_range("session-target", &receipt.mailbox_id, None, 10)
        .unwrap();
    assert!(!page.messages.is_empty());
    assert!(
        page.messages
            .iter()
            .all(|message| message.current_status.is_none())
    );
    assert!(
        store
            .read_message("session-stranger", &receipt.message_id)
            .is_err()
    );
}

/// A remote mailbox home that cannot answer makes the exact read say that the
/// current status is unavailable, keeping the status and cause and claiming
/// nothing about delivery. Any other error is left as it was, and the same
/// store's later supported read still projects the current state.
#[test]
fn an_unanswered_mailbox_home_reads_as_current_status_unavailable() {
    for status in [
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        let error =
            mailbox_current_status_unavailable(ApiError::from_status(status, "peer link is down"));
        assert_eq!(error.status, status);
        assert!(
            error.message.starts_with("current status unavailable:"),
            "{}",
            error.message
        );
        assert!(error.message.contains("says nothing about delivery"));
        assert!(error.message.contains("peer link is down"));
        assert_eq!(
            error.message,
            mailbox_current_status_unavailable_text("peer link is down")
        );
        assert!(error.message.contains("try the read again later"));
    }
    // Guidance written for another operation is cut from the cause: an exact
    // read never tells the reader to retry an original send.
    let unknown = mailbox_current_status_unavailable(ApiError::from_status(
        StatusCode::SERVICE_UNAVAILABLE,
        "native mailbox relay reply identity/version mismatch; outcome unknown; retry the original request with the same idempotencyKey",
    ));
    assert!(
        unknown.message.ends_with(
            "try the read again later (native mailbox relay reply identity/version mismatch)"
        ),
        "{}",
        unknown.message
    );
    assert!(
        !unknown.message.contains("retry the original request"),
        "{}",
        unknown.message
    );
    assert!(
        !unknown.message.contains("idempotencyKey"),
        "{}",
        unknown.message
    );
    // A relay link that is down or changed reads as unavailable; a membership
    // or enrollment change is left as it was.
    let stale = mailbox_relay_current_status_unavailable(federation_stale_link());
    assert_eq!(stale.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        stale.message.starts_with("current status unavailable:"),
        "{}",
        stale.message
    );
    assert!(
        !stale.message.contains("reconcile the original operation"),
        "{}",
        stale.message
    );
    for status in [
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        let transport = mailbox_relay_current_status_unavailable(ApiError::from_status(
            status,
            "relay transport gave no answer",
        ));
        assert_eq!(
            transport.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{status}"
        );
        assert_eq!(
            transport.message,
            mailbox_current_status_unavailable_text("relay transport gave no answer")
        );
    }
    let missing = mailbox_relay_current_status_unavailable(ApiError::not_found(
        "native mailbox message not found",
    ));
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.message, "native mailbox message not found");
    let unenrolled = mailbox_relay_current_status_unavailable(ApiError::conflict(
        NATIVE_MAILBOX_RELAY_PEER_UNAVAILABLE,
    ));
    assert_eq!(unenrolled.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        unenrolled
            .message
            .starts_with("current status unavailable:")
    );
    let changed = mailbox_relay_current_status_unavailable(ApiError::conflict(
        "native mailbox enrollment/home changed; no fallback",
    ));
    assert_eq!(changed.status, StatusCode::CONFLICT);
    assert_eq!(
        changed.message,
        "native mailbox enrollment/home changed; no fallback"
    );
    let not_found =
        mailbox_current_status_unavailable(ApiError::not_found("mailbox message not found"));
    assert_eq!(not_found.message, "mailbox message not found");

    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let receipt = store.append(&test_input()).unwrap();
    assert!(
        store
            .read_message("session-sender", &receipt.message_id)
            .unwrap()
            .current_status
            .is_some()
    );
}

#[test]
fn mailbox_dispatch_finalization_guard_drop_recovers_poisoned_mutex() {
    let dispatch_finalization = Arc::new(MailboxDispatchFinalization::default());
    {
        let mut state = dispatch_finalization.state.lock().unwrap();
        state.pending_message_ids.insert("msg-target".to_owned());
        state.pending_message_ids.insert("msg-other".to_owned());
    }
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = dispatch_finalization.state.lock().unwrap();
        panic!("poison dispatch finalization mutex");
    }));
    assert!(poisoned.is_err());

    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = MailboxDispatchFinalizationGuard {
            dispatch_finalization: Arc::clone(&dispatch_finalization),
            message_id: "msg-target".to_owned(),
        };
        panic!("outer unwind");
    }));
    assert!(unwind.is_err());

    let state = dispatch_finalization
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(!state.pending_message_ids.contains("msg-target"));
    assert!(state.pending_message_ids.contains("msg-other"));
}

#[test]
fn receipt_ack_advances_past_contiguous_own_replies_without_reread() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();
    let first = store.append(&test_input()).unwrap();
    let page = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    let receipt = page.receipt.as_deref().unwrap();

    // Reply twice before acknowledging the read page.
    let mut reply_one = test_input();
    std::mem::swap(
        &mut reply_one.sender_session_id,
        &mut reply_one.target_session_id,
    );
    reply_one.idempotency_key = "reply-before-ack-1".into();
    let r1 = store.append(&reply_one).unwrap();
    assert_eq!(r1.sequence, 2);
    assert_eq!(r1.sender_processed_through, 0);
    assert!(!r1.sender_cursor_advanced);

    let mut reply_two = reply_one.clone();
    reply_two.idempotency_key = "reply-before-ack-2".into();
    let r2 = store.append(&reply_two).unwrap();
    assert_eq!(r2.sequence, 3);
    assert_eq!(r2.sender_processed_through, 0);
    assert!(!r2.sender_cursor_advanced);

    // Numeric ack without a receipt still refuses unissued sequences.
    let numeric_err = store
        .acknowledge("session-target", &first.mailbox_id, 0, 2)
        .unwrap_err();
    assert_eq!(mailbox_api_error(numeric_err).status, StatusCode::CONFLICT);

    // Receipt acknowledgement with declaration covers the read page AND the
    // contiguous trailing own replies without a second read, while preserving
    // the exact read-receipt boundary in `receipt_through` and the audit row.
    let (summary, receipt_through) = store
        .acknowledge_page_with_declaration("session-target", &first.mailbox_id, receipt, Some(7))
        .unwrap();
    assert_eq!(receipt_through, 1);
    assert_eq!(summary.unread_count, 0);
    let target_cursor = summary
        .participants
        .iter()
        .find(|p| p.session_id == "session-target")
        .unwrap()
        .processed_through;
    assert_eq!(
        target_cursor, 3,
        "receipt ack must advance cursor past contiguous own replies without a second read"
    );
    let declared_through: u64 = store
        .connection()
        .unwrap()
        .query_row(
            "SELECT through_sequence FROM mailbox_continuation_declarations
             WHERE session_id = ?1 AND mailbox_id = ?2 AND receipt = ?3",
            rusqlite::params!["session-target", &first.mailbox_id, receipt],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(declared_through, 1);

    // Subsequent default read sees an empty page at cursor 3.
    let after = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    assert_eq!(after.processed_through, 3);
    assert!(after.messages.is_empty());

    // Replaying the receipt is idempotent; a later send auto-advances normally.
    let replay = store
        .acknowledge_page("session-target", &first.mailbox_id, receipt)
        .unwrap();
    assert_eq!(
        replay
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        3
    );
    let mut reply_three = reply_one.clone();
    reply_three.idempotency_key = "reply-after-ack-3".into();
    let r3 = store.append(&reply_three).unwrap();
    assert!(r3.sender_cursor_advanced);
    assert_eq!(r3.sender_processed_through, 4);

    // Exercise the shared `acknowledge_authorized` entry point used by relay
    // and federated callers.
    let mut peer_msg = test_input();
    peer_msg.idempotency_key = "peer-msg-for-authorized-ack".into();
    let fifth = store.append(&peer_msg).unwrap();
    assert_eq!(fifth.sequence, 5);
    let page_five = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    let mut reply_six = reply_one;
    reply_six.idempotency_key = "reply-before-authorized-ack".into();
    let r6 = store.append(&reply_six).unwrap();
    assert_eq!(r6.sequence, 6);
    assert!(!r6.sender_cursor_advanced);
    let auth_summary = store
        .acknowledge_authorized(
            "session-target",
            &first.mailbox_id,
            page_five.receipt.as_deref(),
            0,
            0,
            || Ok(()),
        )
        .unwrap();
    assert_eq!(auth_summary.unread_count, 0);
    assert_eq!(
        auth_summary
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        6
    );
}

#[test]
fn receipt_ack_never_skips_inbound_arriving_between_read_and_reply_or_after_reply() {
    let root = MailboxTestRoot::new();
    let store = MailboxStore::open(&root.database_path()).unwrap();

    // Case A: inbound message arrives BETWEEN read (seq 1) and own reply (seq 3).
    let first = store.append(&test_input()).unwrap();
    let page_one = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    let mut inbound_between = test_input();
    inbound_between.idempotency_key = "inbound-between-read-and-reply".into();
    let second = store.append(&inbound_between).unwrap();
    assert_eq!(second.sequence, 2);

    let mut reply_after_inbound = test_input();
    std::mem::swap(
        &mut reply_after_inbound.sender_session_id,
        &mut reply_after_inbound.target_session_id,
    );
    reply_after_inbound.idempotency_key = "reply-after-intervening-inbound".into();
    let third = store.append(&reply_after_inbound).unwrap();
    assert_eq!(third.sequence, 3);
    assert!(!third.sender_cursor_advanced);

    let summary_a = store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page_one.receipt.as_deref().unwrap(),
        )
        .unwrap();
    assert_eq!(
        summary_a
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        1,
        "unread inbound seq 2 between read and reply must never be skipped"
    );
    assert_eq!(summary_a.unread_count, 1);

    let next_page = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    assert_eq!(next_page.processed_through, 1);
    assert_eq!(
        next_page
            .messages
            .iter()
            .map(|m| m.sequence)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );
    // Once a subsequent read issues both the intervening inbound message and
    // the participant's own reply, numeric ACK succeeds and replaying the
    // page receipt remains idempotent.
    let summary_numeric = store
        .acknowledge("session-target", &first.mailbox_id, 1, 3)
        .unwrap();
    assert_eq!(
        summary_numeric
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        3
    );
    assert_eq!(summary_numeric.unread_count, 0);
    let summary_caught_up = store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            next_page.receipt.as_deref().unwrap(),
        )
        .unwrap();
    assert_eq!(
        summary_caught_up
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        3
    );
    assert_eq!(summary_caught_up.unread_count, 0);

    // Case B: own reply (seq 5) arrives right after read (seq 4), THEN peer
    // sends inbound (seq 6) before ack. Cursor advances to 5 and stops before 6.
    let mut fourth_in = test_input();
    fourth_in.idempotency_key = "inbound-4".into();
    let fourth = store.append(&fourth_in).unwrap();
    assert_eq!(fourth.sequence, 4);
    let page_four = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    let mut fifth_reply = reply_after_inbound.clone();
    fifth_reply.idempotency_key = "own-reply-5".into();
    let fifth = store.append(&fifth_reply).unwrap();
    assert_eq!(fifth.sequence, 5);
    assert!(!fifth.sender_cursor_advanced);
    let mut sixth_in = test_input();
    sixth_in.idempotency_key = "inbound-after-reply-6".into();
    let sixth = store.append(&sixth_in).unwrap();
    assert_eq!(sixth.sequence, 6);

    let summary_b = store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page_four.receipt.as_deref().unwrap(),
        )
        .unwrap();
    assert_eq!(
        summary_b
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        5,
        "cursor should cover own reply seq 5 and stop before unread inbound seq 6"
    );
    assert_eq!(summary_b.unread_count, 1);
    let page_six = store
        .read_range("session-target", &first.mailbox_id, None, 10)
        .unwrap();
    assert_eq!(
        page_six
            .messages
            .iter()
            .map(|m| m.sequence)
            .collect::<Vec<_>>(),
        vec![6]
    );
    store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page_six.receipt.as_deref().unwrap(),
        )
        .unwrap();

    // Case C: stale receipt replay cannot skip a new inbound message.
    let mut seventh_in = test_input();
    seventh_in.idempotency_key = "inbound-7".into();
    assert_eq!(store.append(&seventh_in).unwrap().sequence, 7);
    let mut eighth_reply = reply_after_inbound;
    eighth_reply.idempotency_key = "own-reply-8".into();
    assert_eq!(store.append(&eighth_reply).unwrap().sequence, 8);
    let summary_stale = store
        .acknowledge_page(
            "session-target",
            &first.mailbox_id,
            page_four.receipt.as_deref().unwrap(),
        )
        .unwrap();
    assert_eq!(
        summary_stale
            .participants
            .iter()
            .find(|p| p.session_id == "session-target")
            .unwrap()
            .processed_through,
        6
    );
    assert_eq!(summary_stale.unread_count, 1);
}
