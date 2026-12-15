/*
Current coordination SQLite schema ownership.

Owns the independent `coordination.sqlite` path plus current-schema
initialization and validation. Runtime mailbox and board stores use these
helpers but keep separate long-lived connections and writer-admission domains.
Exact predecessors upgrade atomically to the current reader floor, preserving
the frozen review-custody index and adding immutable intent
and receive records. These records never activate work on load. Earlier upgrades add their missing receipts, intents,
executor records, audits, relay ownership and central executor outcomes. Existing
cursors, messages, delivery and executor records are preserved. Other unsupported
schemas are rejected, never copied from `termal.sqlite`.
The current format adds a partial index for pending mailbox wakes.
*/

use crate::federation::delivery::{
    FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL, FEDERATION_MAILBOX_INTENTS_PENDING_INDEX_SCHEMA_SQL,
    FEDERATION_MAILBOX_WAKES_PENDING_INDEX_SCHEMA_SQL,
};
use crate::federation::executor::{
    FEDERATION_EXECUTOR_OUTCOMES_SCHEMA_SQL, FEDERATION_EXECUTOR_SCHEMA_SQL,
};
#[cfg(test)]
use crate::host::command::Command;
use crate::mailbox_relay::{
    MAILBOX_RELAY_INTENTS_PENDING_INDEX_SCHEMA_SQL,
    MAILBOX_RELAY_NOTIFICATIONS_PENDING_INDEXES_SCHEMA_SQL, MAILBOX_RELAY_SCHEMA_SQL,
    MAILBOX_RELAY_WAKE_FORMAT_SCHEMA_SQL, initialize_mailbox_relay_schema,
    validate_mailbox_relay_records,
};
#[cfg(all(not(windows), test))]
use crate::persist::sqlite_sidecar_path;
use crate::persist::{
    configure_sqlite_state_connection, create_local_state_directory,
    finish_sqlite_state_file_setup, lock_sqlite_state_writer, open_sqlite_connection_unconfigured,
    reject_existing_sqlite_state_path_redirection, sqlite_state_write_lock,
    test_request_custody_floor_fault, verify_persist_commit_integrity,
};
use crate::remote_prompt::{remote_prompt_storage_schema_sql, validate_remote_prompt_journals};
#[cfg(test)]
use crate::test_support::temp_paths::test_temp_dir;
#[cfg(test)]
use crate::test_support::temp_root::TestTempRoot;
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::OptionalExtension;
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
#[cfg(test)]
use std::fs;
use std::path::{Path as FsPath, PathBuf};
#[cfg(test)]
use std::process::{Child, Stdio};
#[cfg(test)]
use std::time::Duration;
#[cfg(test)]
use uuid::Uuid;

pub(crate) fn resolve_coordination_persistence_path(persistence_path: &FsPath) -> PathBuf {
    persistence_path.with_file_name("coordination.sqlite")
}

pub(crate) const COORDINATION_DIRECT_PROMPT_PREDECESSOR: &str = "7-review-custody-index-1";
pub(crate) const COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR: &str = "8-direct-prompt-1";
pub(crate) const COORDINATION_REMOTE_VERIFICATION_PREDECESSOR: &str =
    "8-direct-prompt-1-test-request-custody-1";
pub(crate) const COORDINATION_CAUSAL_PENDING_PREDECESSOR: &str =
    "8-direct-prompt-1-test-request-custody-1-remote-verification-1";
pub(crate) const COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR: &str =
    "8-direct-prompt-1-test-request-custody-1-remote-verification-1-causal-pending-1";
pub(crate) const COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR: &str = "8-direct-prompt-1-test-request-custody-1-remote-verification-1-causal-pending-1-home-wake-format-1";
pub(crate) const COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR: &str = "8-direct-prompt-1-test-request-custody-1-remote-verification-1-causal-pending-1-home-wake-format-1-relay-intents-pending-index-1";
pub(crate) const COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR: &str = "8-direct-prompt-1-test-request-custody-1-remote-verification-1-causal-pending-1-home-wake-format-1-relay-intents-pending-index-1-pending-scan-indexes-1";
pub(crate) const COORDINATION_SQLITE_SCHEMA_VERSION: &str = "8-direct-prompt-1-test-request-custody-1-remote-verification-1-causal-pending-1-home-wake-format-1-relay-intents-pending-index-1-pending-scan-indexes-1-wake-pending-index-1";

mod test_request_custody;
pub(crate) use test_request_custody::*;
mod remote_verification;
pub(crate) use remote_verification::*;
mod causal_pending;
pub(crate) use causal_pending::*;

// Built only by boot-time schema admission, before the mailbox connection mutex
// exists. The covering key range keeps orphaned archive reads off message bodies.
pub(crate) const MAILBOX_REVIEW_CUSTODY_INDEX_SCHEMA_SQL: &str = "
    CREATE INDEX IF NOT EXISTS mailbox_messages_topic_key_sender
      ON mailbox_messages(topic, idempotency_key, sender_session_id);
";

// Latest explicit declaration per receipt: durable audit, never restart proof.
pub(crate) const MAILBOX_CONTINUATION_DECLARATIONS_SCHEMA_SQL: &str = "
    CREATE TABLE mailbox_continuation_declarations (
      session_id TEXT NOT NULL,
      mailbox_id TEXT NOT NULL,
      receipt TEXT NOT NULL,
      through_sequence INTEGER NOT NULL CHECK (through_sequence > 0),
      turn_generation INTEGER NOT NULL CHECK (turn_generation >= 0),
      declared_at TEXT NOT NULL,
      PRIMARY KEY (session_id, mailbox_id, receipt),
      FOREIGN KEY (receipt) REFERENCES mailbox_read_pages(receipt) ON DELETE CASCADE
    );
";

#[cfg(test)]
pub(crate) type CoordinationUpgradeCommitHook =
    Box<dyn FnOnce(&rusqlite::Connection) -> Result<()>>;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_COORDINATION_BEFORE_UPGRADE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_COORDINATION_UPGRADE_BEFORE_COMMIT: std::cell::RefCell<Option<CoordinationUpgradeCommitHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod schema_work_tests;

// Version 2 adds durable read receipts without rewriting any mailbox cursor or
// message. Unacknowledged reads from version 1 must be repeated after upgrade.
pub(crate) const MAILBOX_READ_PAGES_SCHEMA_SQL: &str = "
    CREATE TABLE mailbox_read_pages (
      receipt TEXT PRIMARY KEY,
      mailbox_id TEXT NOT NULL,
      session_id TEXT NOT NULL,
      after_sequence INTEGER NOT NULL CHECK (after_sequence >= 0),
      through_sequence INTEGER NOT NULL CHECK (through_sequence > after_sequence),
      UNIQUE (mailbox_id, session_id, after_sequence, through_sequence),
      FOREIGN KEY (mailbox_id, session_id)
        REFERENCES mailbox_participants(mailbox_id, session_id) ON DELETE CASCADE
    );
";

// Compatibility contract: SQLite preserves the schema SQL used to create each
// object, and validation below compares that stored SQL with this canonical
// text after collapsing whitespace runs. The resulting token sequence is an
// on-disk compatibility surface. Any edit that changes it, including cosmetic
// punctuation spacing, must be paired with a schema-version bump and an
// explicit migration or reset decision.
// Frozen historical v1 definition: never edit this when adding later versions.
// Its normalized SHA-256 is independently pinned by a compatibility test.
pub(crate) const COORDINATION_SCHEMA_V1_SQL: &str = "
    CREATE TABLE meta (
      key TEXT PRIMARY KEY,
      value TEXT NOT NULL
    );

    CREATE TABLE mailboxes (
      id TEXT PRIMARY KEY,
      participant_key TEXT NOT NULL UNIQUE,
      created_at TEXT NOT NULL,
      next_sequence INTEGER NOT NULL
    );

    CREATE TABLE mailbox_participants (
      mailbox_id TEXT NOT NULL,
      session_id TEXT NOT NULL,
      display_name TEXT NOT NULL,
      processed_through INTEGER NOT NULL DEFAULT 0,
      joined_at TEXT NOT NULL,
      left_at TEXT,
      PRIMARY KEY (mailbox_id, session_id),
      FOREIGN KEY (mailbox_id) REFERENCES mailboxes(id) ON DELETE CASCADE
    );

    CREATE TABLE mailbox_messages (
      id TEXT PRIMARY KEY,
      mailbox_id TEXT NOT NULL,
      sequence INTEGER NOT NULL,
      sender_session_id TEXT NOT NULL,
      sender_name TEXT NOT NULL,
      target_session_id TEXT NOT NULL,
      target_name TEXT NOT NULL,
      created_at TEXT NOT NULL,
      class TEXT NOT NULL CHECK (class = 'routine'),
      topic TEXT,
      state_stamp TEXT,
      body TEXT NOT NULL,
      idempotency_key TEXT NOT NULL,
      unread_depth_at_append INTEGER NOT NULL,
      notification_disposition TEXT NOT NULL,
      dispatch_outcome TEXT,
      UNIQUE (mailbox_id, sequence),
      UNIQUE (sender_session_id, idempotency_key),
      FOREIGN KEY (mailbox_id) REFERENCES mailboxes(id) ON DELETE CASCADE
    );

    CREATE INDEX mailbox_participants_session
      ON mailbox_participants(session_id, left_at);

    CREATE TABLE coordination_board_scopes (
      scope_id TEXT PRIMARY KEY,
      generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0)
    );

    CREATE TABLE coordination_board_entries (
      scope_id TEXT NOT NULL,
      key TEXT NOT NULL,
      revision INTEGER NOT NULL CHECK (revision > 0),
      generation INTEGER NOT NULL CHECK (generation > 0),
      value_json TEXT,
      author_session_id TEXT NOT NULL,
      author_name TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      state_stamp TEXT,
      PRIMARY KEY (scope_id, key),
      FOREIGN KEY (scope_id)
        REFERENCES coordination_board_scopes(scope_id)
        ON DELETE CASCADE
    );

    CREATE TABLE coordination_board_history (
      scope_id TEXT NOT NULL,
      key TEXT NOT NULL,
      revision INTEGER NOT NULL CHECK (revision > 0),
      generation INTEGER NOT NULL CHECK (generation > 0),
      value_json TEXT,
      author_session_id TEXT NOT NULL,
      author_name TEXT NOT NULL,
      updated_at TEXT NOT NULL,
      state_stamp TEXT,
      PRIMARY KEY (scope_id, key, revision),
      FOREIGN KEY (scope_id)
        REFERENCES coordination_board_scopes(scope_id)
        ON DELETE CASCADE
    );

    CREATE TABLE coordination_board_idempotency (
      scope_id TEXT NOT NULL,
      author_session_id TEXT NOT NULL,
      idempotency_key TEXT NOT NULL,
      request_hash TEXT NOT NULL,
      receipt_json TEXT NOT NULL,
      created_at TEXT NOT NULL,
      PRIMARY KEY (scope_id, author_session_id, idempotency_key),
      FOREIGN KEY (scope_id)
        REFERENCES coordination_board_scopes(scope_id)
        ON DELETE CASCADE
    );

    CREATE TABLE coordination_board_deleted_scopes (
      scope_id TEXT PRIMARY KEY,
      deleted_at TEXT NOT NULL
    );
";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CoordinationSchemaObject {
    object_type: String,
    pub(crate) name: String,
    pub(crate) table_name: String,
    pub(crate) sql: Option<String>,
}

pub(crate) fn coordination_schema_objects(
    connection: &rusqlite::Connection,
) -> Result<Vec<CoordinationSchemaObject>> {
    let mut statement = connection
        .prepare(
            "SELECT type, name, tbl_name, sql
             FROM sqlite_schema
             WHERE type IN ('table', 'index', 'view', 'trigger')
               AND name NOT LIKE 'sqlite_%'
             ORDER BY type, name",
        )
        .context("failed to inspect coordination database schema objects")?;
    statement
        .query_map([], |row| {
            Ok(CoordinationSchemaObject {
                object_type: row.get(0)?,
                name: row.get(1)?,
                table_name: row.get(2)?,
                sql: row
                    .get::<_, Option<String>>(3)?
                    .map(|sql| sql.split_whitespace().collect::<Vec<_>>().join(" ")),
            })
        })
        .context("failed to query coordination database schema objects")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to decode coordination database schema objects")
}

const HISTORICAL_COORDINATION_SCHEMA_VERSIONS: &[&str] = &[
    "1",
    "2",
    "3",
    "4",
    "5",
    "5-mailbox-relay-1",
    "6-executor-outcomes-1",
    COORDINATION_DIRECT_PROMPT_PREDECESSOR,
    COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR,
    COORDINATION_REMOTE_VERIFICATION_PREDECESSOR,
    COORDINATION_CAUSAL_PENDING_PREDECESSOR,
    COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR,
    COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR,
    COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR,
    COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR,
];

// Pairs a lock-free OnceLock read path with a per-version Mutex<()> for
// fallible single-flight initialization: build errors are not cached, poison
// recovery is safe because the mutex guards (), and build() only compiles an
// in-memory SQLite schema without acquiring another slot or file DB lock.
struct CoordinationSchemaCacheSlot {
    value: std::sync::OnceLock<Vec<CoordinationSchemaObject>>,
    init: std::sync::Mutex<()>,
}

impl CoordinationSchemaCacheSlot {
    const fn new() -> Self {
        Self {
            value: std::sync::OnceLock::new(),
            init: std::sync::Mutex::new(()),
        }
    }

    fn get_or_try_init<F>(&self, build: F) -> Result<&[CoordinationSchemaObject]>
    where
        F: FnOnce() -> Result<Vec<CoordinationSchemaObject>>,
    {
        self.get_or_try_init_inner(|| {}, build)
    }

    #[cfg(test)]
    fn get_or_try_init_with_cold_miss_hook<H, F>(
        &self,
        on_cold_miss: H,
        build: F,
    ) -> Result<&[CoordinationSchemaObject]>
    where
        H: FnOnce(),
        F: FnOnce() -> Result<Vec<CoordinationSchemaObject>>,
    {
        self.get_or_try_init_inner(on_cold_miss, build)
    }

    fn get_or_try_init_inner<H, F>(
        &self,
        on_cold_miss: H,
        build: F,
    ) -> Result<&[CoordinationSchemaObject]>
    where
        H: FnOnce(),
        F: FnOnce() -> Result<Vec<CoordinationSchemaObject>>,
    {
        if let Some(cached) = self.value.get() {
            return Ok(cached.as_slice());
        }
        on_cold_miss();
        let _guard = self
            .init
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = self.value.get() {
            return Ok(cached.as_slice());
        }
        let built = build()?;
        Ok(self.value.get_or_init(|| built).as_slice())
    }
}

fn coordination_schema_cache_slot(
    version: &str,
) -> Option<(&'static str, &'static CoordinationSchemaCacheSlot)> {
    static V1: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static V2: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static V3: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static V4: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static V5: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static V5_RELAY: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static V6_OUTCOMES: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static DIRECT_PROMPT: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static TEST_REQUEST_CUSTODY: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static REMOTE_VERIFICATION: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static CAUSAL_PENDING: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static RELAY_WAKE_FORMAT: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static RELAY_INTENTS_PENDING_INDEX: CoordinationSchemaCacheSlot =
        CoordinationSchemaCacheSlot::new();
    static PENDING_SCAN_INDEXES: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static WAKE_PENDING_INDEX: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    static CURRENT: CoordinationSchemaCacheSlot = CoordinationSchemaCacheSlot::new();
    match version {
        "1" => Some(("1", &V1)),
        "2" => Some(("2", &V2)),
        "3" => Some(("3", &V3)),
        "4" => Some(("4", &V4)),
        "5" => Some(("5", &V5)),
        "5-mailbox-relay-1" => Some(("5-mailbox-relay-1", &V5_RELAY)),
        "6-executor-outcomes-1" => Some(("6-executor-outcomes-1", &V6_OUTCOMES)),
        COORDINATION_DIRECT_PROMPT_PREDECESSOR => {
            Some((COORDINATION_DIRECT_PROMPT_PREDECESSOR, &DIRECT_PROMPT))
        }
        COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR => Some((
            COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR,
            &TEST_REQUEST_CUSTODY,
        )),
        COORDINATION_REMOTE_VERIFICATION_PREDECESSOR => Some((
            COORDINATION_REMOTE_VERIFICATION_PREDECESSOR,
            &REMOTE_VERIFICATION,
        )),
        COORDINATION_CAUSAL_PENDING_PREDECESSOR => {
            Some((COORDINATION_CAUSAL_PENDING_PREDECESSOR, &CAUSAL_PENDING))
        }
        COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR => Some((
            COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR,
            &RELAY_WAKE_FORMAT,
        )),
        COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR => Some((
            COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR,
            &RELAY_INTENTS_PENDING_INDEX,
        )),
        COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR => Some((
            COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR,
            &PENDING_SCAN_INDEXES,
        )),
        COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR => Some((
            COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR,
            &WAKE_PENDING_INDEX,
        )),
        COORDINATION_SQLITE_SCHEMA_VERSION => Some((COORDINATION_SQLITE_SCHEMA_VERSION, &CURRENT)),
        _ => None,
    }
}

fn expected_coordination_schema_objects() -> Result<&'static [CoordinationSchemaObject]> {
    cached_coordination_schema_objects_for_version(COORDINATION_SQLITE_SCHEMA_VERSION)
}

#[cfg(test)]
pub(crate) fn expected_coordination_schema_objects_for_version(
    version: &str,
) -> Result<Vec<CoordinationSchemaObject>> {
    cached_coordination_schema_objects_for_version(version).map(<[_]>::to_vec)
}

fn matching_historical_coordination_schema_version(
    schema: &[CoordinationSchemaObject],
) -> Result<Option<&'static str>> {
    #[cfg(test)]
    let _lookup = schema_work_tests::span("historical.lookup", None);
    for &version in HISTORICAL_COORDINATION_SCHEMA_VERSIONS {
        if cached_coordination_schema_objects_for_version(version)? == schema {
            return Ok(Some(version));
        }
    }
    Ok(None)
}

fn cached_coordination_schema_objects_for_version(
    version: &str,
) -> Result<&'static [CoordinationSchemaObject]> {
    let Some((canonical_version, slot)) = coordination_schema_cache_slot(version) else {
        return Err(reject_unsupported_coordination_schema(format!(
            "unknown version {version}"
        )));
    };
    slot.get_or_try_init(|| build_coordination_schema_objects_for_version(canonical_version))
}

fn build_coordination_schema_objects_for_version(
    version: &str,
) -> Result<Vec<CoordinationSchemaObject>> {
    #[cfg(test)]
    let _canonical = schema_work_tests::span("canonical", Some(version));
    let connection = rusqlite::Connection::open_in_memory()
        .context("failed to open the canonical coordination schema database")?;
    connection
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .context("failed to build the canonical coordination schema")?;
    if version != "1" {
        connection.execute_batch(MAILBOX_READ_PAGES_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        "3" | "4"
            | "5"
            | "5-mailbox-relay-1"
            | "6-executor-outcomes-1"
            | COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL)?;
    }
    // Historical version 4 is exactly the landed executor schema.
    if matches!(
        version,
        "4" | "5"
            | "5-mailbox-relay-1"
            | "6-executor-outcomes-1"
            | COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(FEDERATION_EXECUTOR_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        "5" | "5-mailbox-relay-1"
            | "6-executor-outcomes-1"
            | COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_CONTINUATION_DECLARATIONS_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        "5-mailbox-relay-1"
            | "6-executor-outcomes-1"
            | COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_RELAY_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        "6-executor-outcomes-1"
            | COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(FEDERATION_EXECUTOR_OUTCOMES_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_REVIEW_CUSTODY_INDEX_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(&remote_prompt_storage_schema_sql())?;
    }
    if matches!(
        version,
        COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_TEST_REQUEST_CUSTODY_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_TEST_REQUEST_SETTLEMENT_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_CAUSAL_PENDING_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_RELAY_WAKE_FORMAT_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_RELAY_INTENTS_PENDING_INDEX_SCHEMA_SQL)?;
    }
    if matches!(
        version,
        COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        connection.execute_batch(MAILBOX_RELAY_NOTIFICATIONS_PENDING_INDEXES_SCHEMA_SQL)?;
        connection.execute_batch(FEDERATION_MAILBOX_INTENTS_PENDING_INDEX_SCHEMA_SQL)?;
    }
    if version == COORDINATION_SQLITE_SCHEMA_VERSION {
        connection.execute_batch(FEDERATION_MAILBOX_WAKES_PENDING_INDEX_SCHEMA_SQL)?;
    }
    coordination_schema_objects(&connection)
}

fn initialize_current_coordination_schema(transaction: &rusqlite::Transaction<'_>) -> Result<()> {
    transaction
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .context("failed to initialize current SQLite coordination schema")?;
    transaction
        .execute_batch(MAILBOX_READ_PAGES_SCHEMA_SQL)
        .context("failed to initialize mailbox read receipts")?;
    transaction.execute_batch(FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL)?;
    transaction.execute_batch(FEDERATION_EXECUTOR_SCHEMA_SQL)?;
    transaction
        .execute_batch(MAILBOX_CONTINUATION_DECLARATIONS_SCHEMA_SQL)
        .context("failed to initialize mailbox continuation declarations")?;
    initialize_mailbox_relay_schema(transaction)?;
    transaction.execute_batch(FEDERATION_EXECUTOR_OUTCOMES_SCHEMA_SQL)?;
    transaction.execute_batch(MAILBOX_REVIEW_CUSTODY_INDEX_SCHEMA_SQL)?;
    transaction.execute_batch(&remote_prompt_storage_schema_sql())?;
    transaction.execute_batch(MAILBOX_TEST_REQUEST_CUSTODY_SCHEMA_SQL)?;
    transaction.execute_batch(MAILBOX_TEST_REQUEST_SETTLEMENT_SCHEMA_SQL)?;
    transaction.execute_batch(MAILBOX_CAUSAL_PENDING_SCHEMA_SQL)?;
    transaction.execute_batch(MAILBOX_RELAY_WAKE_FORMAT_SCHEMA_SQL)?;
    transaction.execute_batch(MAILBOX_RELAY_INTENTS_PENDING_INDEX_SCHEMA_SQL)?;
    transaction.execute_batch(MAILBOX_RELAY_NOTIFICATIONS_PENDING_INDEXES_SCHEMA_SQL)?;
    transaction.execute_batch(FEDERATION_MAILBOX_INTENTS_PENDING_INDEX_SCHEMA_SQL)?;
    transaction.execute_batch(FEDERATION_MAILBOX_WAKES_PENDING_INDEX_SCHEMA_SQL)?;
    transaction
        .execute(
            "INSERT INTO meta(key, value) VALUES('coordination_schema_version', ?1)",
            rusqlite::params![COORDINATION_SQLITE_SCHEMA_VERSION],
        )
        .context("failed to record SQLite coordination schema version")?;
    Ok(())
}

fn reject_unsupported_coordination_schema(detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow!(
        "unsupported coordination database schema ({detail}); this unreleased local state is not migrated. \
         Move or delete that coordination database to reset mailboxes and coordination boards, then restart TermAl"
    )
}

pub(crate) fn validate_current_coordination_schema(
    connection: &rusqlite::Connection,
) -> Result<()> {
    validate_coordination_schema_version(connection, COORDINATION_SQLITE_SCHEMA_VERSION)
}

pub(crate) fn validate_coordination_schema_version(
    connection: &rusqlite::Connection,
    version: &str,
) -> Result<()> {
    validate_coordination_schema_version_inner(connection, version, false)
}

fn validate_coordination_schema_version_inner(
    connection: &rusqlite::Connection,
    version: &str,
    migrate_damaged_causal_rows: bool,
) -> Result<()> {
    let expected_schema = cached_coordination_schema_objects_for_version(version)?;
    let actual_schema = {
        #[cfg(test)]
        let _inspection = schema_work_tests::span("inspection.validation", None);
        coordination_schema_objects(connection)?
    };
    let expected_inventory = expected_schema
        .iter()
        .map(|object| format!("{} `{}`", object.object_type, object.name))
        .collect::<BTreeSet<_>>();
    let actual_inventory = actual_schema
        .iter()
        .map(|object| format!("{} `{}`", object.object_type, object.name))
        .collect::<BTreeSet<_>>();
    if actual_inventory != expected_inventory {
        return Err(reject_unsupported_coordination_schema(format!(
            "expected schema objects {expected_inventory:?}, found {actual_inventory:?}"
        )));
    }
    if actual_schema.as_slice() != expected_schema {
        let changed_object = expected_schema
            .iter()
            .zip(&actual_schema)
            .find(|(expected, actual)| expected != actual)
            .map(|(expected, _)| format!("{} `{}`", expected.object_type, expected.name))
            .unwrap_or_else(|| "unknown schema object".to_owned());
        return Err(reject_unsupported_coordination_schema(format!(
            "definition for {changed_object} differs from the current schema"
        )));
    }

    validate_coordination_schema_contents(connection, version, migrate_damaged_causal_rows)
}

// Called only after the complete stored schema matches its canonical version.
fn validate_coordination_schema_contents(
    connection: &rusqlite::Connection,
    version: &str,
    migrate_damaged_causal_rows: bool,
) -> Result<()> {
    #[cfg(test)]
    let _contents = schema_work_tests::span("inspection.contents", None);
    let stored_schema_version = connection
        .query_row(
            "SELECT value FROM meta WHERE key = 'coordination_schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .context("failed to read the coordination schema version")?
        .ok_or_else(|| {
            reject_unsupported_coordination_schema("missing coordination schema version")
        })?;
    if stored_schema_version != version {
        return Err(reject_unsupported_coordination_schema(format!(
            "found version `{stored_schema_version}`, expected `{version}`"
        )));
    }
    if matches!(
        version,
        "5-mailbox-relay-1"
            | "6-executor-outcomes-1"
            | COORDINATION_DIRECT_PROMPT_PREDECESSOR
            | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        validate_mailbox_relay_records(
            connection,
            matches!(
                version,
                COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                    | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                    | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                    | COORDINATION_SQLITE_SCHEMA_VERSION
            ),
        )?;
    }
    if matches!(
        version,
        COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
            | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
            | COORDINATION_CAUSAL_PENDING_PREDECESSOR
            | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        validate_remote_prompt_journals(connection)?;
    }
    if matches!(
        version,
        COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
            | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
            | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
            | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
            | COORDINATION_SQLITE_SCHEMA_VERSION
    ) {
        validate_coordination_causal_pending(connection)?;
        validate_coordination_test_request_custody_with_legacy_quarantine(connection)?;
        validate_coordination_test_request_settlement_with_legacy_quarantine(connection)?;
    } else if !migrate_damaged_causal_rows
        && matches!(
            version,
            COORDINATION_REMOTE_VERIFICATION_PREDECESSOR | COORDINATION_CAUSAL_PENDING_PREDECESSOR
        )
    {
        validate_coordination_test_request_custody(connection)?;
    }
    if version == COORDINATION_CAUSAL_PENDING_PREDECESSOR && !migrate_damaged_causal_rows {
        validate_coordination_test_request_settlement(connection)?;
    }
    Ok(())
}

pub(crate) fn ensure_sqlite_coordination_schema(connection: &rusqlite::Connection) -> Result<()> {
    #[cfg(test)]
    let _ensure = schema_work_tests::span("ensure", None);
    // Current and empty stores need no historical canonical schemas. Keep the
    // complete layout and marker/record checks in one snapshot; a matching
    // marker alone never authorizes an open. Historical admission below
    // remains unchanged.
    {
        let inspection = rusqlite::Transaction::new_unchecked(
            connection,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        let actual_schema = {
            #[cfg(test)]
            let _inspection = schema_work_tests::span("inspection.snapshot", None);
            coordination_schema_objects(&inspection)?
        };
        if !actual_schema.is_empty()
            && actual_schema.as_slice() == expected_coordination_schema_objects()?
        {
            validate_coordination_schema_contents(
                &inspection,
                COORDINATION_SQLITE_SCHEMA_VERSION,
                false,
            )?;
            inspection.commit()?;
            return Ok(());
        }
        inspection.commit()?;
    }
    // Inspect the complete layout and marker in one read snapshot. Another
    // opener must not make us combine its new marker with our old inventory.
    let (actual_schema, source_version) = {
        let inspection = rusqlite::Transaction::new_unchecked(
            connection,
            rusqlite::TransactionBehavior::Deferred,
        )?;
        let schema = {
            #[cfg(test)]
            let _inspection = schema_work_tests::span("inspection.snapshot", None);
            coordination_schema_objects(&inspection)?
        };
        let version = if schema.is_empty() {
            None
        } else {
            matching_historical_coordination_schema_version(&schema)?
        };
        if let Some(version) = version {
            // Exact predecessor inventory/header remain mandatory. Damaged
            // causal fields are retained and diagnosed by the one-time seed,
            // never adopted as a completion or silently discarded.
            validate_coordination_schema_version_inner(
                &inspection,
                version,
                version == COORDINATION_CAUSAL_PENDING_PREDECESSOR,
            )?;
        } else if !schema.is_empty() {
            validate_current_coordination_schema(&inspection)?;
        }
        inspection.commit()?;
        (schema, version)
    };
    if !actual_schema.is_empty() {
        // Validate the complete historical schema before any write. Unknown
        // objects and modified definitions are never adopted by migration.
        if source_version.is_some() {
            #[cfg(test)]
            if let Some(hook) =
                TEST_COORDINATION_BEFORE_UPGRADE.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            let transaction = rusqlite::Transaction::new_unchecked(
                connection,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            // Another process may have upgraded while we waited for SQLite.
            let locked_schema = {
                #[cfg(test)]
                let _inspection = schema_work_tests::span("inspection.locked", None);
                coordination_schema_objects(&transaction)?
            };
            if let Some(old_version) =
                matching_historical_coordination_schema_version(&locked_schema)?.as_ref()
            {
                // Validate metadata only after acquiring the transaction:
                // concurrent upgrade may have changed it since the first read.
                // Unreadable metadata remains an operational error, not reset guidance.
                validate_coordination_schema_version_inner(
                    &transaction,
                    old_version,
                    *old_version == COORDINATION_CAUSAL_PENDING_PREDECESSOR,
                )?;
                if *old_version == "1" {
                    transaction.execute_batch(MAILBOX_READ_PAGES_SCHEMA_SQL)?;
                }
                if matches!(*old_version, "1" | "2") {
                    transaction.execute_batch(FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL)?;
                }
                if matches!(*old_version, "1" | "2" | "3") {
                    transaction.execute_batch(FEDERATION_EXECUTOR_SCHEMA_SQL)?;
                }
                if !matches!(
                    *old_version,
                    "5" | "5-mailbox-relay-1"
                        | "6-executor-outcomes-1"
                        | COORDINATION_DIRECT_PROMPT_PREDECESSOR
                        | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
                        | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
                        | COORDINATION_CAUSAL_PENDING_PREDECESSOR
                        | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(MAILBOX_CONTINUATION_DECLARATIONS_SCHEMA_SQL)?;
                }
                // The relay floor already owns its store identity row.
                if !matches!(
                    *old_version,
                    "5-mailbox-relay-1"
                        | "6-executor-outcomes-1"
                        | COORDINATION_DIRECT_PROMPT_PREDECESSOR
                        | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
                        | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
                        | COORDINATION_CAUSAL_PENDING_PREDECESSOR
                        | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    initialize_mailbox_relay_schema(&transaction)?;
                }
                if !matches!(
                    *old_version,
                    "6-executor-outcomes-1"
                        | COORDINATION_DIRECT_PROMPT_PREDECESSOR
                        | COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
                        | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
                        | COORDINATION_CAUSAL_PENDING_PREDECESSOR
                        | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(FEDERATION_EXECUTOR_OUTCOMES_SCHEMA_SQL)?;
                }
                transaction.execute_batch(MAILBOX_REVIEW_CUSTODY_INDEX_SCHEMA_SQL)?;
                if !matches!(
                    *old_version,
                    COORDINATION_TEST_REQUEST_CUSTODY_PREDECESSOR
                        | COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
                        | COORDINATION_CAUSAL_PENDING_PREDECESSOR
                        | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(&remote_prompt_storage_schema_sql())?;
                }
                test_request_custody_floor_fault("coord_validated")?;
                if !matches!(
                    *old_version,
                    COORDINATION_REMOTE_VERIFICATION_PREDECESSOR
                        | COORDINATION_CAUSAL_PENDING_PREDECESSOR
                        | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(MAILBOX_TEST_REQUEST_CUSTODY_SCHEMA_SQL)?;
                }
                test_request_custody_floor_fault("coord_columns")?;
                if !matches!(
                    *old_version,
                    COORDINATION_CAUSAL_PENDING_PREDECESSOR
                        | COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(MAILBOX_TEST_REQUEST_SETTLEMENT_SCHEMA_SQL)?;
                }
                test_request_custody_floor_fault("coord_settlement_columns")?;
                if !matches!(
                    *old_version,
                    COORDINATION_RELAY_WAKE_FORMAT_PREDECESSOR
                        | COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(MAILBOX_CAUSAL_PENDING_SCHEMA_SQL)?;
                    test_request_custody_floor_fault("coord_pending_columns")?;
                    seed_causal_pending(&transaction)?;
                    test_request_custody_floor_fault("coord_pending_seed")?;
                }
                if !matches!(
                    *old_version,
                    COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
                        | COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(MAILBOX_RELAY_WAKE_FORMAT_SCHEMA_SQL)?;
                }
                if !matches!(
                    *old_version,
                    COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
                        | COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR
                ) {
                    transaction.execute_batch(MAILBOX_RELAY_INTENTS_PENDING_INDEX_SCHEMA_SQL)?;
                }
                if *old_version != COORDINATION_WAKE_PENDING_INDEX_PREDECESSOR {
                    transaction
                        .execute_batch(MAILBOX_RELAY_NOTIFICATIONS_PENDING_INDEXES_SCHEMA_SQL)?;
                    transaction
                        .execute_batch(FEDERATION_MAILBOX_INTENTS_PENDING_INDEX_SCHEMA_SQL)?;
                }
                transaction.execute_batch(FEDERATION_MAILBOX_WAKES_PENDING_INDEX_SCHEMA_SQL)?;
                let changed = transaction.execute(
                    "UPDATE meta SET value = ?1 WHERE key = 'coordination_schema_version' AND value = ?2",
                    rusqlite::params![COORDINATION_SQLITE_SCHEMA_VERSION, old_version],
                )?;
                if changed != 1 {
                    bail!("coordination reader floor changed during upgrade");
                }
                test_request_custody_floor_fault("coord_header")?;
            }
            validate_current_coordination_schema(&transaction)?;
            test_request_custody_floor_fault("coord_readback")?;
            #[cfg(test)]
            if let Some(hook) =
                TEST_COORDINATION_UPGRADE_BEFORE_COMMIT.with(|slot| slot.borrow_mut().take())
            {
                hook(&transaction)?;
            }
            transaction.commit()?;
            return Ok(());
        }
        return Ok(());
    }

    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin current coordination schema initialization")?;
    if coordination_schema_objects(&transaction)?.is_empty() {
        initialize_current_coordination_schema(&transaction)?;
    }
    validate_current_coordination_schema(&transaction)?;
    transaction
        .commit()
        .context("failed to commit current coordination schema initialization")
}

pub(crate) fn ensure_sqlite_coordination_schema_for_path(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<()> {
    let write_lock = {
        #[cfg(test)]
        let _domain = schema_work_tests::span("writer.domain", None);
        sqlite_state_write_lock(path)
    };
    let _write_guard = {
        #[cfg(test)]
        let _admission = schema_work_tests::span("writer.admission", None);
        lock_sqlite_state_writer(&write_lock)
    };
    // This connection-local setting must precede the initialization transaction.
    // Persistent PRAGMAs still wait until the current-schema guard succeeds.
    let setup = (|| {
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .context("failed to enable coordination foreign keys")?;
        ensure_sqlite_coordination_schema(connection)
    })()
    .with_context(|| {
        format!(
            "failed to open or validate coordination database `{}`",
            path.display()
        )
    });
    finish_sqlite_state_file_setup(path, setup)
}

pub(crate) fn bootstrap_coordination_database(
    coordination_path: &FsPath,
) -> Result<rusqlite::Connection> {
    if let Some(parent) = coordination_path.parent() {
        create_local_state_directory(parent)?;
    }
    reject_existing_sqlite_state_path_redirection(coordination_path)?;
    let connection = open_sqlite_connection_unconfigured(coordination_path)?;
    ensure_sqlite_coordination_schema_for_path(&connection, coordination_path)?;
    {
        let write_lock = sqlite_state_write_lock(coordination_path);
        let _write_guard = lock_sqlite_state_writer(&write_lock);
        let setup = configure_sqlite_state_connection(&connection).with_context(|| {
            format!(
                "failed to configure SQLite pragmas for `{}`",
                coordination_path.display()
            )
        });
        finish_sqlite_state_file_setup(coordination_path, setup)?;
    }
    verify_persist_commit_integrity(coordination_path)?;
    Ok(connection)
}

#[cfg(test)]
mod sqlite_coordination_tests {
    use super::*;

    #[test]
    fn historical_coordination_v1_schema_is_frozen_and_unknown_versions_rejected() {
        // Independent pin of the shipped v1 SQL, not another invocation of the
        // schema builder used by migrations. Whitespace normalization matches
        // the on-disk comparison contract; token/punctuation changes fail.
        let normalized = COORDINATION_SCHEMA_V1_SQL
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            format!("{:x}", Sha256::digest(normalized.as_bytes())),
            "185e9fbf25eafe9ae4a45a58654a54712853e60ab1f31e1d762f330431eca0b0"
        );
        for version in ["", "0", "6", "future"] {
            assert!(
                expected_coordination_schema_objects_for_version(version).is_err(),
                "{version}"
            );
        }
        assert!(expected_coordination_schema_objects_for_version("1").is_ok());
        assert!(expected_coordination_schema_objects_for_version("2").is_ok());
        assert!(expected_coordination_schema_objects_for_version("3").is_ok());
        assert!(expected_coordination_schema_objects_for_version("4").is_ok());
        assert!(expected_coordination_schema_objects_for_version("5").is_ok());
    }
    use std::time::Instant;

    #[test]
    fn path_aware_coordination_setup_enforces_foreign_keys_before_fixture_writes() {
        let root = TestTempRoot::create("termal-coordination-foreign-keys");
        let path = root.path().join("coordination.sqlite");
        for _ in 0..2 {
            let connection = open_sqlite_connection_unconfigured(&path).unwrap();
            connection
                .execute_batch("PRAGMA foreign_keys = OFF;")
                .unwrap();
            ensure_sqlite_coordination_schema_for_path(&connection, &path).unwrap();
            assert_eq!(
                connection
                    .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i32>(0))
                    .unwrap(),
                1
            );
            connection
                .execute_batch(
                    "INSERT INTO mailboxes(id, participant_key, created_at, next_sequence)
                 VALUES('parent', 'participants', 'now', 1);
                 INSERT INTO mailbox_participants(mailbox_id, session_id, display_name, joined_at)
                 VALUES('parent', 'session', 'Participant', 'now');
                 DELETE FROM mailboxes WHERE id = 'parent';",
                )
                .unwrap();
            assert_eq!(
                connection
                    .query_row("SELECT COUNT(*) FROM mailbox_participants", [], |row| row
                        .get::<_, i64>(
                        0
                    ))
                    .unwrap(),
                0,
                "participant deletion must cascade on fresh and reopened handles"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn coordination_setup_hardens_owned_sidecars_even_when_schema_validation_fails() {
        use std::os::unix::fs::PermissionsExt;
        for fail_schema in [false, true] {
            let root = TestTempRoot::create("termal-coordination-permission-phases");
            let path = root.path().join("coordination.sqlite");
            let connection = bootstrap_coordination_database(&path).unwrap();
            if fail_schema {
                connection
                    .execute(
                        "UPDATE meta SET value = 'wrong' WHERE key = 'coordination_schema_version'",
                        [],
                    )
                    .unwrap();
            } else {
                connection
                    .execute("UPDATE meta SET value = value", [])
                    .unwrap();
            }
            let sidecars = [
                sqlite_sidecar_path(&path, "-wal"),
                sqlite_sidecar_path(&path, "-shm"),
            ];
            for file in &sidecars {
                assert!(file.is_file());
                fs::set_permissions(file, fs::Permissions::from_mode(0o666)).unwrap();
            }
            let expected_error =
                ensure_sqlite_coordination_schema(&connection)
                    .err()
                    .map(|error| {
                        format!(
                            "failed to open or validate coordination database `{}`: {error:#}",
                            path.display()
                        )
                    });
            let result = ensure_sqlite_coordination_schema_for_path(&connection, &path);
            assert_eq!(
                result.err().map(|error| format!("{error:#}")),
                expected_error
            );
            for file in &sidecars {
                assert_eq!(
                    fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    struct SchemaInitializationChild {
        child: Option<Child>,
    }

    impl SchemaInitializationChild {
        fn new(child: Child) -> Self {
            Self { child: Some(child) }
        }

        fn terminate_and_capture(&mut self) -> String {
            let Some(mut child) = self.child.take() else {
                return "child already reaped".to_owned();
            };
            let _ = child.kill();
            match child.wait_with_output() {
                Ok(output) => format!(
                    "status: {}\nstdout:\n{}\nstderr:\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
                Err(error) => format!("failed to collect child output: {error}"),
            }
        }
    }

    impl Drop for SchemaInitializationChild {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn terminate_and_capture_all(children: &mut [SchemaInitializationChild]) -> String {
        children
            .iter_mut()
            .enumerate()
            .map(|(index, child)| format!("child {index}:\n{}", child.terminate_and_capture()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn child_output_report(outputs: &[std::io::Result<std::process::Output>]) -> String {
        outputs
            .iter()
            .enumerate()
            .map(|(index, output)| match output {
                Ok(output) => format!(
                    "child {index}:\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
                Err(error) => format!("child {index}:\nfailed to collect child output: {error}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Waits for every child under one deadlock guard. Returns each child's
    /// output and one report of what was collected from them all, which every
    /// later failure message carries so the children's steps can be read side
    /// by side.
    fn wait_for_children_exit(
        mut children: Vec<SchemaInitializationChild>,
    ) -> (Vec<std::process::Output>, String) {
        let deadline = Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        loop {
            let mut running = false;
            let mut failure = None;
            for child in &mut children {
                let status = child
                    .child
                    .as_mut()
                    .expect("schema initialization child should still be owned")
                    .try_wait();
                match status {
                    Ok(Some(_)) => {}
                    Ok(None) => running = true,
                    Err(error) => {
                        failure = Some(format!(
                            "failed to inspect a schema initialization child: {error}"
                        ));
                    }
                }
            }
            if failure.is_none() && !running {
                let collected = children
                    .into_iter()
                    .map(|mut child| {
                        child
                            .child
                            .take()
                            .expect("finished child should still be owned")
                            .wait_with_output()
                    })
                    .collect::<Vec<_>>();
                let report = child_output_report(&collected);
                let outputs = collected
                    .into_iter()
                    .collect::<std::io::Result<Vec<_>>>()
                    .unwrap_or_else(|error| {
                        panic!(
                            "schema initialization child output should collect: {error}\n{report}"
                        )
                    });
                return (outputs, report);
            }
            if failure.is_none() && Instant::now() >= deadline {
                failure = Some("timed out waiting for schema initialization children".to_owned());
            }
            if let Some(failure) = failure {
                panic!("{failure}\n{}", terminate_and_capture_all(&mut children));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// One line of a child's record of its own steps. The parent shows the
    /// record only when the test fails. The clock reading helps to line the
    /// two children's steps up against each other; it is approximate, and
    /// nothing is asserted about it.
    fn report_child_step(step: &str) {
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_millis());
        eprintln!(
            "schema initialization child {} at {clock} ms: {step}",
            std::process::id()
        );
    }

    /// The operating-system error SQLite holds for the main database file once
    /// the ensure has returned. It is a hint, not proof of cause: the value is
    /// whatever failed file operation stored it last, which need not be the
    /// operation that failed the ensure. On Windows a refused lock stores the
    /// system's error and can surface as a busy database, so the value can
    /// tell a lock another handle holds from a lock the system could not
    /// grant.
    fn last_database_file_os_error(connection: &rusqlite::Connection) -> String {
        let mut code: std::ffi::c_int = 0;
        // SAFETY: the connection is live and borrowed for this call, main names
        // its database, and LAST_ERRNO writes one initialized int.
        let status = unsafe {
            rusqlite::ffi::sqlite3_file_control(
                connection.handle(),
                c"main".as_ptr(),
                rusqlite::ffi::SQLITE_FCNTL_LAST_ERRNO,
                (&mut code as *mut std::ffi::c_int).cast(),
            )
        };
        if status == rusqlite::ffi::SQLITE_OK {
            code.to_string()
        } else {
            format!("unavailable ({status})")
        }
    }

    fn sqlite_extended_code(error: &anyhow::Error) -> Option<std::ffi::c_int> {
        error.chain().find_map(|cause| match cause.downcast_ref() {
            Some(rusqlite::Error::SqliteFailure(failure, _)) => Some(failure.extended_code.get()),
            _ => None,
        })
    }

    fn expected_coordination_tables() -> BTreeSet<String> {
        expected_coordination_schema_objects()
            .expect("canonical coordination schema should build")
            .iter()
            .filter(|object| object.object_type == "table")
            .map(|object| object.name.clone())
            .collect()
    }

    fn wait_for_test_path(path: &FsPath, description: &str) {
        let deadline = Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {description}: {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_child_readiness(
        path: &FsPath,
        description: &str,
        children: &mut [SchemaInitializationChild],
    ) {
        let deadline = Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        while !path.exists() {
            if Instant::now() >= deadline {
                let reports = terminate_and_capture_all(children);
                panic!(
                    "timed out waiting for {description}: {}\n{reports}",
                    path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_reset_guidance(error: &anyhow::Error) {
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("unsupported coordination database schema"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Move or delete that coordination database"),
            "{rendered}"
        );
        assert!(rendered.contains("not migrated"), "{rendered}");
    }

    #[test]
    fn empty_coordination_database_initializes_only_the_current_schema() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");

        ensure_sqlite_coordination_schema(&connection)
            .expect("empty database should initialize the current schema");

        assert_eq!(
            coordination_schema_objects(&connection)
                .expect("schema inventory should read")
                .into_iter()
                .filter(|object| object.object_type == "table")
                .map(|object| object.name)
                .collect::<BTreeSet<_>>(),
            expected_coordination_tables()
        );
        validate_current_coordination_schema(&connection)
            .expect("fresh current schema should validate");
        let metadata = connection
            .prepare("SELECT key, value FROM meta ORDER BY key")
            .expect("metadata query should prepare")
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .expect("metadata query should run")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("metadata should decode");
        assert_eq!(
            metadata,
            vec![(
                "coordination_schema_version".to_owned(),
                COORDINATION_SQLITE_SCHEMA_VERSION.to_owned()
            )],
            "fresh databases contain only the current schema version marker"
        );
    }

    #[test]
    fn current_coordination_schema_validation_is_read_only() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .expect("test connection should enter query-only mode");

        ensure_sqlite_coordination_schema(&connection)
            .expect("current schema checks must not require a write");
    }

    #[test]
    fn current_coordination_schema_initialization_is_safe_across_processes() {
        const TEST_NAME: &str =
            "current_coordination_schema_initialization_is_safe_across_processes";
        const DATABASE_ENV: &str = "TERMAL_TEST_COORDINATION_INIT_DATABASE";
        const READY_ENV: &str = "TERMAL_TEST_COORDINATION_INIT_READY";
        const GO_ENV: &str = "TERMAL_TEST_COORDINATION_INIT_GO";

        if let (Some(database), Some(ready), Some(go)) = (
            std::env::var_os(DATABASE_ENV),
            std::env::var_os(READY_ENV),
            std::env::var_os(GO_ENV),
        ) {
            let connection = open_sqlite_connection_unconfigured(FsPath::new(&database))
                .expect("child SQLite connection should open");
            report_child_step("connection opened");
            fs::write(&ready, b"ready").expect("child readiness marker should write");
            wait_for_test_path(FsPath::new(&go), "schema initialization release marker");
            report_child_step("release marker seen");
            let ensured =
                ensure_sqlite_coordination_schema_for_path(&connection, FsPath::new(&database));
            match &ensured {
                Ok(()) => report_child_step("schema ensure succeeded"),
                Err(error) => report_child_step(&format!(
                    "schema ensure failed; SQLite extended code {:?}; last OS error of the \
                     database file {}",
                    sqlite_extended_code(error),
                    last_database_file_os_error(&connection)
                )),
            }
            ensured.expect("cross-process current-schema ensure should succeed");
            return;
        }

        for upgrade in [false, true] {
            let root = TestTempRoot::create("termal-current-coordination-schema");
            let path = root.path().join("coordination.sqlite");
            if upgrade {
                let connection = rusqlite::Connection::open(&path).unwrap();
                connection
                    .execute_batch(COORDINATION_SCHEMA_V1_SQL)
                    .unwrap();
                connection
                    .execute_batch("INSERT INTO meta VALUES('coordination_schema_version', '1');")
                    .unwrap();
            }
            let go = root.path().join("go");
            let test_executable = std::env::current_exe().expect("test executable should resolve");
            let test_module = module_path!()
                .split_once("::")
                .map_or(module_path!(), |(_, module)| module);
            let exact_test_filter = format!("{test_module}::{TEST_NAME}");
            let mut children = Vec::new();
            let mut ready_paths = Vec::new();
            for index in 0..2 {
                let ready = root.path().join(format!("ready-{index}"));
                let child = Command::new(&test_executable)
                    .arg("--exact")
                    .arg(&exact_test_filter)
                    .arg("--nocapture")
                    .env(DATABASE_ENV, &path)
                    .env(READY_ENV, &ready)
                    .env(GO_ENV, &go)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("schema initialization child should spawn");
                children.push(SchemaInitializationChild::new(child));
                ready_paths.push(ready);
            }
            for ready in &ready_paths {
                wait_for_child_readiness(
                    ready,
                    "schema initialization child readiness marker",
                    &mut children,
                );
            }
            fs::write(&go, b"go").expect("schema initialization release marker should write");
            let (outputs, report) = wait_for_children_exit(children);
            for output in &outputs {
                assert!(
                    output.status.success(),
                    "a schema initialization child failed\n{report}"
                );
                assert!(
                    String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                    "exact child filter `{exact_test_filter}` did not select one test\n{report}"
                );
            }

            let connection = rusqlite::Connection::open(&path)
                .unwrap_or_else(|error| panic!("schema database should reopen: {error}\n{report}"));
            validate_current_coordination_schema(&connection).unwrap_or_else(|error| {
                panic!("concurrently initialized schema should be current: {error:#}\n{report}")
            });
            let metadata_count: u32 = connection
                .query_row("SELECT COUNT(*) FROM meta", [], |row| row.get(0))
                .unwrap_or_else(|error| panic!("metadata count should read: {error}\n{report}"));
            assert_eq!(metadata_count, 1, "{report}");
            drop(connection);
        }
    }

    #[test]
    fn obsolete_coordination_schema_is_rejected_without_backfill() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute_batch("ALTER TABLE mailbox_messages DROP COLUMN dispatch_outcome;")
            .expect("fixture should remove the current immutable outcome column");
        let before = coordination_schema_objects(&connection)
            .expect("obsolete schema inventory should read");

        let error = ensure_sqlite_coordination_schema(&connection)
            .expect_err("obsolete coordination schema must be rejected");
        assert_reset_guidance(&error);
        assert_eq!(
            coordination_schema_objects(&connection)
                .expect("rejected schema inventory should remain readable"),
            before,
            "schema validation must not mutate or backfill obsolete state"
        );
    }

    #[test]
    fn same_column_names_with_noncanonical_physical_schema_are_rejected() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute_batch(
                "
                DROP INDEX mailbox_participants_session;
                DROP TABLE mailbox_participants;
                CREATE TABLE mailbox_participants (
                  mailbox_id TEXT NOT NULL,
                  session_id INTEGER NOT NULL,
                  display_name TEXT NOT NULL,
                  processed_through INTEGER DEFAULT 0,
                  joined_at TEXT NOT NULL,
                  left_at TEXT,
                  PRIMARY KEY (mailbox_id, session_id)
                );
                CREATE INDEX mailbox_participants_session
                  ON mailbox_participants(session_id, left_at);
                ",
            )
            .expect("fixture should install matching names with changed physical constraints");
        let before = coordination_schema_objects(&connection)
            .expect("noncanonical schema inventory should read");
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .expect("test connection should enter query-only mode");

        let error = ensure_sqlite_coordination_schema(&connection)
            .expect_err("same column names must not hide a noncanonical physical schema");
        assert_reset_guidance(&error);
        assert_eq!(
            coordination_schema_objects(&connection)
                .expect("rejected schema inventory should remain readable"),
            before,
            "physical-schema validation must remain read-only"
        );
    }

    #[test]
    fn noncanonical_named_index_definition_is_rejected() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute_batch(
                "
                DROP INDEX mailbox_participants_session;
                CREATE INDEX mailbox_participants_session
                  ON mailbox_participants(left_at, session_id);
                PRAGMA query_only = ON;
                ",
            )
            .expect("fixture should install a noncanonical named index");

        let error = ensure_sqlite_coordination_schema(&connection)
            .expect_err("changed named index definition must be rejected");
        assert_reset_guidance(&error);
    }

    #[test]
    fn partial_mailbox_only_schema_is_rejected_without_mutation() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        connection
            .execute_batch(
                "
                CREATE TABLE mailboxes (
                  id TEXT PRIMARY KEY,
                  participant_key TEXT NOT NULL UNIQUE,
                  created_at TEXT NOT NULL,
                  next_sequence INTEGER NOT NULL
                );
                INSERT INTO mailboxes(id, participant_key, created_at, next_sequence)
                VALUES('partial-mailbox', 'a\\nb', '2026-09-03T00:00:00Z', 1);
                ",
            )
            .expect("partial mailbox fixture should initialize");
        let before =
            coordination_schema_objects(&connection).expect("partial schema inventory should read");
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .expect("test connection should enter query-only mode");

        let error = ensure_sqlite_coordination_schema(&connection)
            .expect_err("partial mailbox-only schema must be rejected");
        assert_reset_guidance(&error);
        assert_eq!(
            coordination_schema_objects(&connection)
                .expect("partial schema inventory should remain readable"),
            before,
            "partial schema rejection must not create missing objects"
        );
        let mailbox_count: u32 = connection
            .query_row("SELECT COUNT(*) FROM mailboxes", [], |row| row.get(0))
            .expect("partial mailbox row should remain readable");
        assert_eq!(mailbox_count, 1);
    }

    #[test]
    fn unsupported_coordination_schema_version_is_rejected_without_rewrite() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute(
                "UPDATE meta SET value = '0' WHERE key = 'coordination_schema_version'",
                [],
            )
            .expect("fixture should install an unsupported version");
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .expect("test connection should enter query-only mode");

        let error = ensure_sqlite_coordination_schema(&connection)
            .expect_err("unsupported version must be rejected");
        assert_reset_guidance(&error);
        let stored_version: String = connection
            .query_row(
                "SELECT value FROM meta WHERE key = 'coordination_schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("rejected version should remain readable");
        assert_eq!(stored_version, "0");
    }

    #[test]
    fn missing_coordination_schema_version_is_rejected_without_rewrite() {
        let connection =
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute(
                "DELETE FROM meta WHERE key = 'coordination_schema_version'",
                [],
            )
            .expect("fixture should remove the schema version");
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .expect("test connection should enter query-only mode");

        let error = ensure_sqlite_coordination_schema(&connection)
            .expect_err("missing schema version must be rejected");
        assert_reset_guidance(&error);
        let metadata_count: u32 = connection
            .query_row("SELECT COUNT(*) FROM meta", [], |row| row.get(0))
            .expect("metadata count should remain readable");
        assert_eq!(metadata_count, 0);
    }

    #[test]
    fn unreadable_coordination_schema_version_is_an_operational_error() {
        let root = TestTempRoot::create("termal-unreadable-coordination-version");
        let path = root.path().join("coordination.sqlite");
        let connection =
            rusqlite::Connection::open(&path).expect("coordination database should open");
        ensure_sqlite_coordination_schema(&connection).expect("current schema should initialize");
        connection
            .execute(
                "UPDATE meta SET value = x'00' WHERE key = 'coordination_schema_version'",
                [],
            )
            .expect("fixture should install an unreadable version value");

        let error = ensure_sqlite_coordination_schema_for_path(&connection, &path)
            .expect_err("unreadable schema version must remain an operational error");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("failed to open or validate coordination database"),
            "{rendered}"
        );
        assert!(rendered.contains(&path.display().to_string()), "{rendered}");
        assert!(
            rendered.contains("failed to read the coordination schema version"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Move or delete `coordination.sqlite`"),
            "operational read errors must not be mislabeled as resettable schema drift: {rendered}"
        );
    }

    #[test]
    fn coordination_bootstrap_creates_and_reopens_only_the_current_database() {
        let root = test_temp_dir().join(format!(
            "termal-current-coordination-bootstrap-{}",
            Uuid::new_v4()
        ));
        let path = root.join("coordination.sqlite");

        bootstrap_coordination_database(&path)
            .expect("bootstrap should initialize a fresh current database");
        bootstrap_coordination_database(&path)
            .expect("bootstrap should reopen an existing current database");

        let connection =
            rusqlite::Connection::open(&path).expect("bootstrapped database should reopen");
        validate_current_coordination_schema(&connection)
            .expect("bootstrapped database should remain current");
        drop(connection);
        fs::remove_dir_all(root).expect("test directory should clean up");
    }

    #[test]
    fn coordination_bootstrap_schema_error_names_the_actual_database_path() {
        let root = test_temp_dir().join(format!(
            "termal-current-coordination-path-error-{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(&root).expect("test directory should exist");
        let path = root.join("custom-coordination.sqlite");
        let connection = rusqlite::Connection::open(&path).expect("schema database should open");
        connection
            .execute_batch("CREATE TABLE obsolete(value TEXT);")
            .expect("obsolete schema should initialize");
        drop(connection);

        let error = bootstrap_coordination_database(&path)
            .expect_err("obsolete coordination schema must fail bootstrap");
        let rendered = format!("{error:#}");
        assert_reset_guidance(&error);
        assert!(rendered.contains(&path.display().to_string()), "{rendered}");
        assert!(
            !rendered.contains("Move or delete `coordination.sqlite`"),
            "reset guidance must not name a different database: {rendered}"
        );

        fs::remove_dir_all(root).expect("test directory should clean up");
    }
}
