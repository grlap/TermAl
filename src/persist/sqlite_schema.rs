// Split out of persist/mod.rs: owns the current state schema inventory, validation,
// initialization, metadata-authority checks and shared schema fixture seeds.
// Does not own connection lifetimes, path locks, transaction orchestration,
// physical message layout conversion, overview backfill or transcript reads.

use super::{
    SQLITE_CHECKPOINT_RESULT_PREDECESSOR, SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR,
    SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR, SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR,
    SQLITE_DIRECT_PROMPT_PREDECESSOR, SQLITE_METADATA_KEY,
    SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR, SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR,
    SQLITE_PROMPT_HISTORY_STORAGE_KEY, SQLITE_PROMPT_HISTORY_STORAGE_VERSION,
    SQLITE_SCHEMA_VERSION, SQLITE_SESSION_OBSERVATIONS_IMPORT_PREDECESSOR,
    SQLITE_SESSION_OBSERVATIONS_PREDECESSOR, SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR,
    SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR, configure_sqlite_state_connection,
};
use crate::engram::session_obligations::EngramSessionObligationLedger;
use crate::persist::PersistedState;
use crate::persist::SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION;
use crate::persist::{
    SQLITE_METADATA_UNITS_SCHEMA, SQLITE_SESSION_OBSERVATIONS_SCHEMA_SQL,
    ensure_sqlite_message_overview_columns, ensure_sqlite_message_rowid_storage,
    ensure_sqlite_metadata_units_rowid_storage, is_sqlite_obligation_predecessor,
    metadata_unit_generation, prepare_sqlite_obligation_reader_floor, project_metadata_units,
    read_persisted_metadata_json, sqlite_schema_version_has_session_observations_table,
    validate_sqlite_checkpoint_mirrors, write_metadata_units,
};
use crate::persist::{
    ensure_federation_host_identity, seed_federation_host_identity,
    validate_optional_federation_host_identity,
};
#[cfg(test)]
use crate::persist::{metadata_units_to_value, metadata_value_to_units};
use crate::response_board::ensure_sqlite_response_board_schema;
use crate::state::StateInner;
use anyhow::{Context, Result, anyhow};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::BTreeSet;

pub(crate) fn sqlite_state_user_table_names(
    connection: &rusqlite::Connection,
) -> Result<BTreeSet<String>> {
    let mut statement = connection
        .prepare(
            "SELECT name
             FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )
        .context("failed to inspect state database tables")?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .context("failed to query state database tables")?
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .context("failed to decode state database tables")
}

pub(super) fn sqlite_state_table_columns(
    connection: &rusqlite::Connection,
    table_name: &str,
) -> Result<BTreeSet<String>> {
    // Callers only pass names from CURRENT_SQLITE_STATE_TABLE_COLUMNS. SQLite
    // PRAGMA table_info does not accept a bound table-name parameter.
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table_name})"))
        .with_context(|| format!("failed to inspect state table `{table_name}`"))?;
    statement
        .query_map([], |row| row.get::<_, String>(1))
        .with_context(|| format!("failed to query state table `{table_name}`"))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .with_context(|| format!("failed to decode state table `{table_name}`"))
}

pub(crate) const CURRENT_SQLITE_STATE_TABLE_COLUMNS: &[(&str, &[&str])] = &[
    ("meta", &["key", "value"]),
    ("sessions", &["id", "value_json"]),
    (
        "messages",
        &[
            "session_id",
            "position",
            "message_id",
            "value_json",
            "overview_kind",
            "is_user",
        ],
    ),
    ("session_overviews", &["session_id", "value_blob"]),
    ("app_state", &["key", "value_json"]),
    (
        "state_metadata_units",
        &["field_name", "item_key", "kind", "value_json"],
    ),
    ("session_prompt_histories", &["session_id", "value_json"]),
    (
        "session_engram_observations",
        &["session_id", "kind", "turn_ref", "seq", "value_json"],
    ),
    ("delegations", &["id", "value_json"]),
    (
        "response_board_tabs",
        &[
            "id",
            "name",
            "kind",
            "project_id",
            "sort_order",
            "created_at",
        ],
    ),
    (
        "board_cards",
        &[
            "id",
            "x",
            "y",
            "w",
            "h",
            "snapshot_json",
            "source_session_id",
            "source_message_id",
            "created_at",
            "tab_id",
            "placement",
            "has_canvas_position",
        ],
    ),
];

// These normalized tables contain durable state that a fresh in-memory
// bootstrap must never adopt without the matching global metadata authority.
// `response_board_tabs` is intentionally absent: schema initialization seeds
// the deterministic default tab before the first metadata snapshot is written.
const SQLITE_STATE_METADATA_AUTHORITY_TABLES: &[&str] = &[
    "state_metadata_units",
    "sessions",
    "messages",
    "session_overviews",
    "session_prompt_histories",
    "session_engram_observations",
    "delegations",
    "board_cards",
];

pub(super) fn expected_sqlite_state_table_columns_for_version(
    version: &str,
) -> Vec<(&'static str, &'static [&'static str])> {
    let has_session_observations = sqlite_schema_version_has_session_observations_table(version);
    CURRENT_SQLITE_STATE_TABLE_COLUMNS
        .iter()
        .copied()
        .filter(|(table_name, _)| {
            has_session_observations || *table_name != "session_engram_observations"
        })
        .collect()
}

fn sqlite_state_column_may_be_added_by_maintenance(table_name: &str, column_name: &str) -> bool {
    matches!(
        (table_name, column_name),
        ("messages", "overview_kind" | "is_user")
    )
}

pub(super) fn validate_sqlite_state_table_columns(
    connection: &rusqlite::Connection,
    expected_tables: &[(&str, &[&str])],
    allow_maintenance_missing: bool,
) -> Result<()> {
    for (table_name, expected_columns) in expected_tables {
        let actual_columns = sqlite_state_table_columns(connection, table_name)?;
        let expected_columns = expected_columns
            .iter()
            .map(|column_name| (*column_name).to_owned())
            .collect::<BTreeSet<_>>();
        let unexpected_columns = actual_columns
            .difference(&expected_columns)
            .cloned()
            .collect::<Vec<_>>();
        let missing_columns = expected_columns
            .difference(&actual_columns)
            .filter(|column_name| {
                !allow_maintenance_missing
                    || !sqlite_state_column_may_be_added_by_maintenance(table_name, column_name)
            })
            .cloned()
            .collect::<Vec<_>>();
        if !unexpected_columns.is_empty() || !missing_columns.is_empty() {
            let mut differences = Vec::new();
            if !missing_columns.is_empty() {
                differences.push(format!("missing columns {missing_columns:?}"));
            }
            if !unexpected_columns.is_empty() {
                differences.push(format!("unexpected columns {unexpected_columns:?}"));
            }
            return Err(reject_unsupported_state_schema(format!(
                "table `{table_name}` has {}; expected columns {expected_columns:?}, found \
                 {actual_columns:?}",
                differences.join(" and ")
            )));
        }
    }
    Ok(())
}

pub(super) const SQLITE_STATE_CORE_SCHEMA_SQL: &str = "
    CREATE TABLE meta (
      key TEXT PRIMARY KEY,
      value TEXT NOT NULL
    );

    CREATE TABLE sessions (
      id TEXT PRIMARY KEY,
      value_json TEXT NOT NULL
    );

    CREATE TABLE messages (
      session_id TEXT NOT NULL,
      position INTEGER NOT NULL CHECK(position >= 0),
      message_id TEXT NOT NULL,
      value_json TEXT NOT NULL,
      overview_kind INTEGER NOT NULL DEFAULT 0,
      is_user INTEGER NOT NULL DEFAULT 0,
      PRIMARY KEY(session_id, position),
      UNIQUE(session_id, message_id),
      FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
    );

    CREATE TABLE session_overviews (
      session_id TEXT PRIMARY KEY,
      value_blob BLOB NOT NULL,
      FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
    ) WITHOUT ROWID;
";

pub(super) const SQLITE_STATE_AUXILIARY_SCHEMA_SQL: &str = "
    CREATE TABLE app_state (
      key TEXT PRIMARY KEY,
      value_json TEXT NOT NULL
    );

    CREATE TABLE session_prompt_histories (
      session_id TEXT PRIMARY KEY,
      value_json TEXT NOT NULL,
      FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
    ) WITHOUT ROWID;

    CREATE TABLE delegations (
      id TEXT PRIMARY KEY,
      value_json TEXT NOT NULL
    );

    CREATE TABLE response_board_tabs (
      id TEXT PRIMARY KEY,
      name TEXT NOT NULL,
      kind TEXT NOT NULL,
      project_id TEXT UNIQUE,
      sort_order INTEGER NOT NULL,
      created_at TEXT NOT NULL
    );

    CREATE TABLE board_cards (
      id TEXT PRIMARY KEY,
      x REAL NOT NULL,
      y REAL NOT NULL,
      w REAL NOT NULL,
      h REAL NOT NULL,
      snapshot_json TEXT NOT NULL,
      source_session_id TEXT NOT NULL,
      source_message_id TEXT NOT NULL,
      created_at TEXT NOT NULL,
      tab_id TEXT NOT NULL DEFAULT 'response-board-default',
      placement TEXT NOT NULL DEFAULT 'placed',
      has_canvas_position INTEGER NOT NULL DEFAULT 1
    );
";

pub(crate) fn reject_unsupported_state_schema(detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow!(
        "unsupported state database schema ({detail}); this schema cannot be migrated by this build. \
         Move or delete `termal.sqlite` to reset local app state, then restart TermAl"
    )
}

pub(crate) fn required_state_meta_value(
    connection: &rusqlite::Connection,
    key: &str,
) -> Result<String> {
    connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            rusqlite::params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .with_context(|| format!("failed to read state metadata key `{key}`"))?
        .ok_or_else(|| reject_unsupported_state_schema(format!("missing `{key}` metadata")))
}

fn embedded_state_field_has_records_or_invalid_shape(value: &Value, key: &str) -> bool {
    match value.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Array(entries)) => !entries.is_empty(),
        Some(_) => true,
    }
}

pub(super) fn first_normalized_state_authority_table_with_rows(
    connection: &rusqlite::Connection,
) -> Result<Option<&'static str>> {
    for table_name in SQLITE_STATE_METADATA_AUTHORITY_TABLES {
        let schema_version = required_state_meta_value(connection, "schema_version")?;
        if *table_name == "state_metadata_units" && schema_version == "2" {
            // This table is created only after the legacy authority has been
            // validated, inside the migration transaction.
            continue;
        }
        if *table_name == "session_engram_observations"
            && !sqlite_schema_version_has_session_observations_table(&schema_version)
        {
            // This table is created only when advancing to the
            // session-observations reader floor, inside the migration transaction.
            continue;
        }
        // Table names come only from the static inventory above. SQLite does
        // not allow a bound identifier in this EXISTS query.
        let has_rows = connection
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table_name} LIMIT 1)"),
                [],
                |row| row.get::<_, bool>(0),
            )
            .with_context(|| format!("failed to inspect normalized `{table_name}` authority"))?;
        if has_rows {
            return Ok(Some(table_name));
        }
    }
    Ok(None)
}

#[cfg(test)]
thread_local! {
    static LEGACY_EMBEDDED_SESSION_SCAN_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(super) static PERSISTED_STATE_METADATA_DESERIALIZE_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_legacy_embedded_session_scan_count() {
    LEGACY_EMBEDDED_SESSION_SCAN_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(super) fn legacy_embedded_session_scan_count() -> usize {
    LEGACY_EMBEDDED_SESSION_SCAN_COUNT.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(super) fn reset_persisted_state_metadata_deserialize_count() {
    PERSISTED_STATE_METADATA_DESERIALIZE_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
pub(super) fn persisted_state_metadata_deserialize_count() -> usize {
    PERSISTED_STATE_METADATA_DESERIALIZE_COUNT.with(std::cell::Cell::get)
}

pub(super) fn reject_invalid_persisted_state_metadata_shape(
    error: serde_json::Error,
) -> anyhow::Error {
    let mut detail = error.to_string();
    let location = format!(" at line {} column {}", error.line(), error.column());
    if detail.ends_with(&location) {
        detail.truncate(detail.len() - location.len());
    }
    reject_unsupported_state_schema(format!(
        "persisted state metadata does not match the current metadata shape: {detail}"
    ))
}

pub(super) fn validate_no_legacy_embedded_state(
    connection: &rusqlite::Connection,
) -> Result<Option<PersistedState>> {
    let persisted = read_startup_metadata(connection)?;
    if let Some(state) = &persisted {
        validate_sqlite_checkpoint_mirrors(connection, &state.engram_session_obligations)?;
    }
    reject_embedded_prompt_history(connection)?;
    Ok(persisted)
}

fn read_startup_metadata(connection: &rusqlite::Connection) -> Result<Option<PersistedState>> {
    let metadata = read_persisted_metadata_json(connection).map_err(|error| {
        reject_unsupported_state_schema(format!(
            "persisted state metadata units are invalid: {error:#}"
        ))
    })?;
    let persisted = if let Some(encoded) = metadata {
        let mut value: Value = serde_json::from_str(&encoded).map_err(|error| {
            reject_unsupported_state_schema(format!(
                "persisted state metadata is not valid JSON: {error}"
            ))
        })?;
        for key in ["sessions", "delegations"] {
            if embedded_state_field_has_records_or_invalid_shape(&value, key) {
                return Err(reject_unsupported_state_schema(format!(
                    "app_state contains embedded `{key}` records or an invalid `{key}` shape"
                )));
            }
        }
        let version = required_state_meta_value(connection, "schema_version")?;
        if is_sqlite_obligation_predecessor(&version) {
            let object = value.as_object_mut().ok_or_else(|| {
                reject_unsupported_state_schema("state metadata is not an object".to_owned())
            })?;
            // Only the supported predecessor migration may supply absence.
            // Current readers require the serialized field unconditionally.
            if object.contains_key("engramSessionObligations") {
                return Err(reject_unsupported_state_schema(
                    "experimental obligation metadata under a predecessor floor",
                ));
            }
            object.insert(
                "engramSessionObligations".to_owned(),
                serde_json::to_value(EngramSessionObligationLedger::empty())?,
            );
        }
        #[cfg(test)]
        PERSISTED_STATE_METADATA_DESERIALIZE_COUNT.with(|count| count.set(count.get() + 1));
        let mut persisted = serde_json::from_value::<PersistedState>(value)
            .map_err(reject_invalid_persisted_state_metadata_shape)?;
        let generation = metadata_unit_generation(connection)?;
        persisted
            .metadata_capture
            .known
            .store(generation, std::sync::atomic::Ordering::Release);
        persisted.metadata_capture.predecessor = generation;
        Some(persisted)
    } else if let Some(table_name) = first_normalized_state_authority_table_with_rows(connection)? {
        return Err(reject_unsupported_state_schema(format!(
            "missing app_state `{SQLITE_METADATA_KEY}` metadata while normalized table \
             `{table_name}` contains rows"
        )));
    } else if matches!(
        required_state_meta_value(connection, "schema_version")?.as_str(),
        SQLITE_SCHEMA_VERSION
            | SQLITE_SESSION_OBSERVATIONS_PREDECESSOR
            | SQLITE_SESSION_OBSERVATIONS_IMPORT_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR
            | SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR
            | SQLITE_CHECKPOINT_RESULT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR
            | SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR
            | SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR
            | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
    ) {
        return Err(reject_unsupported_state_schema(
            "missing mandatory Engram session obligation metadata".to_owned(),
        ));
    } else if metadata_unit_generation(connection)? != 0 {
        return Err(reject_unsupported_state_schema(
            "missing metadata authority with an initialized metadata generation",
        ));
    } else {
        None
    };
    Ok(persisted)
}

fn reject_embedded_prompt_history(connection: &rusqlite::Connection) -> Result<()> {
    #[cfg(test)]
    LEGACY_EMBEDDED_SESSION_SCAN_COUNT.with(|count| count.set(count.get() + 1));
    let embedded_prompt_history_session = connection
        .query_row(
            "SELECT id
             FROM sessions
             WHERE typeof(id) = 'text'
               AND typeof(value_json) = 'text'
               AND CASE
                     WHEN json_valid(value_json)
                     THEN json_type(value_json, '$.session.promptHistory')
                   END = 'array'
             LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .context("failed to inspect embedded prompt-history authority")?;
    if let Some(session_id) = embedded_prompt_history_session {
        return Err(reject_unsupported_state_schema(format!(
            "session `{session_id}` still contains embedded `session.promptHistory`"
        )));
    }
    Ok(())
}

pub(super) fn sqlite_state_schema_header(
    connection: &rusqlite::Connection,
) -> Result<(BTreeSet<String>, String)> {
    let actual_tables = sqlite_state_user_table_names(connection)?;
    if !actual_tables.contains("meta") {
        return Err(reject_unsupported_state_schema(format!(
            "missing `meta` table; found tables {actual_tables:?}"
        )));
    }
    let meta_table = CURRENT_SQLITE_STATE_TABLE_COLUMNS
        .iter()
        .find(|(table_name, _)| *table_name == "meta")
        .ok_or_else(|| anyhow!("current state schema inventory is missing the `meta` table"))?;
    validate_sqlite_state_table_columns(connection, std::slice::from_ref(meta_table), false)?;
    let stored_schema_version = required_state_meta_value(connection, "schema_version")?;
    Ok((actual_tables, stored_schema_version))
}

pub(crate) fn validate_current_sqlite_state_schema(
    connection: &rusqlite::Connection,
) -> Result<()> {
    // The import-reconciliation successor keeps every table of the current
    // floor; only its metadata inventory differs. Activation is explicit;
    // migration of an already activated predecessor preserves that state.
    let (_, stored_schema_version) = sqlite_state_schema_header(connection)?;
    let expected = if stored_schema_version == SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION {
        SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
    } else {
        SQLITE_SCHEMA_VERSION
    };
    validate_sqlite_state_schema_for_version(connection, expected)
}

pub(crate) fn validate_sqlite_state_schema_for_version(
    connection: &rusqlite::Connection,
    expected_version: &str,
) -> Result<()> {
    let (actual_tables, stored_schema_version) = sqlite_state_schema_header(connection)?;
    if stored_schema_version != expected_version {
        return Err(reject_unsupported_state_schema(format!(
            "found version `{stored_schema_version}`, expected `{expected_version}`"
        )));
    }

    let expected_tables = expected_sqlite_state_table_columns_for_version(expected_version);
    let missing_tables = expected_tables
        .iter()
        .map(|(table_name, _)| *table_name)
        .filter(|table_name| !actual_tables.contains(*table_name))
        .collect::<Vec<_>>();
    if !missing_tables.is_empty() {
        return Err(reject_unsupported_state_schema(format!(
            "missing required tables {missing_tables:?}; found tables {actual_tables:?}"
        )));
    }
    if !sqlite_schema_version_has_session_observations_table(expected_version)
        && actual_tables.contains("session_engram_observations")
    {
        return Err(reject_unsupported_state_schema(
            "`session_engram_observations` table under an unsupported predecessor floor",
        ));
    }
    validate_sqlite_state_table_columns(connection, &expected_tables, true)?;
    let prompt_history_storage_version =
        required_state_meta_value(connection, SQLITE_PROMPT_HISTORY_STORAGE_KEY)?;
    if prompt_history_storage_version != SQLITE_PROMPT_HISTORY_STORAGE_VERSION {
        return Err(reject_unsupported_state_schema(format!(
            "found `{SQLITE_PROMPT_HISTORY_STORAGE_KEY}` value \
             `{prompt_history_storage_version}`, expected `{SQLITE_PROMPT_HISTORY_STORAGE_VERSION}`"
        )));
    }
    validate_optional_federation_host_identity(connection)?;
    Ok(())
}

/// Preserve the complete predecessor handoff contract and install the joint
/// observation/obligation reader floor atomically, before maintenance or mutation.
pub(crate) fn prepare_existing_sqlite_state_reader_floor(
    connection: &rusqlite::Connection,
    for_load: bool,
) -> Result<Option<PersistedState>> {
    prepare_sqlite_obligation_reader_floor(connection, for_load)
}

fn initialize_current_sqlite_state_schema(connection: &rusqlite::Connection) -> Result<bool> {
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin current state schema initialization")?;
    if !sqlite_state_user_table_names(&transaction)?.is_empty() {
        transaction
            .commit()
            .context("failed to finish concurrent state schema initialization check")?;
        return Ok(false);
    }
    transaction
        .execute_batch(SQLITE_STATE_CORE_SCHEMA_SQL)
        .context("failed to initialize current SQLite core state schema")?;
    transaction
        .execute_batch(SQLITE_STATE_AUXILIARY_SCHEMA_SQL)
        .context("failed to initialize current SQLite auxiliary state schema")?;
    transaction
        .execute_batch(SQLITE_SESSION_OBSERVATIONS_SCHEMA_SQL)
        .context("failed to initialize `session_engram_observations` table")?;
    transaction.execute_batch(SQLITE_METADATA_UNITS_SCHEMA)?;
    ensure_sqlite_message_overview_columns(&transaction)?;
    ensure_sqlite_response_board_schema(&transaction)?;
    validate_sqlite_state_table_columns(&transaction, CURRENT_SQLITE_STATE_TABLE_COLUMNS, false)?;
    transaction
        .execute(
            "INSERT INTO meta(key, value) VALUES('schema_version', ?1)",
            rusqlite::params![SQLITE_SCHEMA_VERSION],
        )
        .context("failed to record SQLite state schema version")?;
    // Initialization changes metadata authority. Pre-seeding snapshots must
    // remain stale; live sources capture again after confirmed initialization.
    let metadata = PersistedState::metadata_from_inner(&StateInner::new());
    write_metadata_units(
        &transaction,
        project_metadata_units(&metadata)?,
        None,
        &[],
        None,
        true,
    )?;
    transaction
        .execute(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)",
            rusqlite::params![
                SQLITE_PROMPT_HISTORY_STORAGE_KEY,
                SQLITE_PROMPT_HISTORY_STORAGE_VERSION
            ],
        )
        .context("failed to record SQLite prompt-history storage authority")?;
    seed_federation_host_identity(&transaction)?;
    transaction
        .commit()
        .context("failed to commit current state schema initialization")?;
    Ok(true)
}

/// Performs the bounded schema setup required by write-only connections.
///
/// Deep metadata deserialization and the legacy session-JSON authority scan
/// belong exclusively to [`ensure_sqlite_state_schema_for_load_with`].
pub(crate) fn ensure_sqlite_state_schema(connection: &rusqlite::Connection) -> Result<()> {
    ensure_sqlite_state_schema_with_initialization(connection).map(|_| ())
}

pub(super) fn ensure_sqlite_state_schema_with_initialization(
    connection: &rusqlite::Connection,
) -> Result<bool> {
    if sqlite_state_user_table_names(connection)?.is_empty()
        && initialize_current_sqlite_state_schema(connection)?
    {
        configure_sqlite_state_connection(connection)?;
        return Ok(true);
    }

    // Existing databases must pass every read-only compatibility check before
    // a persistent PRAGMA, CREATE/ALTER, backfill, or metadata write can run.
    prepare_existing_sqlite_state_reader_floor(connection, false)?;
    finish_existing_sqlite_state_schema_setup(connection)?;
    Ok(false)
}

/// Applies maintenance after the caller's applicable read-only checks.
///
/// The startup load path captures validated metadata units after any supported
/// format migration and before calling this helper. Maintenance here must not
/// change that metadata authority; the loader must receive the same image it
/// validated. The old `app_state` row remains migration provenance.
fn finish_existing_sqlite_state_schema_setup(connection: &rusqlite::Connection) -> Result<()> {
    configure_sqlite_state_connection(connection)?;
    ensure_sqlite_message_overview_columns(connection)?;
    ensure_sqlite_message_rowid_storage(connection)?;
    ensure_sqlite_metadata_units_rowid_storage(connection)?;
    ensure_sqlite_response_board_schema(connection)?;
    validate_sqlite_state_table_columns(connection, CURRENT_SQLITE_STATE_TABLE_COLUMNS, false)?;
    ensure_federation_host_identity(connection)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn ensure_sqlite_state_schema_for_load(
    connection: &rusqlite::Connection,
) -> Result<Option<PersistedState>> {
    ensure_sqlite_state_schema_for_load_with(connection, |persisted| {
        validate_sqlite_checkpoint_mirrors(connection, &persisted.engram_session_obligations)
    })
}

/// Return the metadata image used for startup validation. On a current store
/// the caller must check historical mirrors while loading the session rows,
/// including ones it will discard. This read uses only required core columns.
pub(super) fn ensure_sqlite_state_schema_for_load_with(
    connection: &rusqlite::Connection,
    load_current_sessions: impl FnOnce(&PersistedState) -> Result<()>,
) -> Result<Option<PersistedState>> {
    if sqlite_state_user_table_names(connection)?.is_empty()
        && initialize_current_sqlite_state_schema(connection)?
    {
        configure_sqlite_state_connection(connection)?;
        return Ok(None);
    }

    // Existing databases must pass every read-only compatibility and startup
    // authority check before a persistent PRAGMA or maintenance write can run.
    let (_, version) = sqlite_state_schema_header(connection)?;
    let persisted = if matches!(
        version.as_str(),
        SQLITE_SCHEMA_VERSION | SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
    ) {
        validate_sqlite_state_schema_for_version(connection, &version)?;
        let persisted = read_startup_metadata(connection)?;
        let history = reject_embedded_prompt_history(connection);
        if let Some(state) = &persisted {
            if history.is_ok() {
                load_current_sessions(state)?;
            } else {
                // Preserve mirror error priority on an already rejected store
                // without rebuilding sessions, transcript tails or histories.
                validate_sqlite_checkpoint_mirrors(connection, &state.engram_session_obligations)?;
            }
        }
        history?;
        persisted
    } else {
        // Upgrades validate the old and new images inside their own transactions.
        prepare_existing_sqlite_state_reader_floor(connection, true)?
    };
    finish_existing_sqlite_state_schema_setup(connection)?;
    Ok(persisted)
}

#[cfg(test)]
pub(crate) fn seed_current_state_auxiliary_tables(connection: &rusqlite::Connection) {
    let existing = sqlite_state_user_table_names(connection).unwrap();
    if !existing.contains("state_metadata_units") {
        connection
            .execute_batch(SQLITE_METADATA_UNITS_SCHEMA)
            .unwrap();
    }
    connection
        .execute_batch(SQLITE_STATE_AUXILIARY_SCHEMA_SQL)
        .expect("current auxiliary state tables should initialize");
    if !existing.contains("session_engram_observations") {
        connection
            .execute_batch(SQLITE_SESSION_OBSERVATIONS_SCHEMA_SQL)
            .expect("current session_engram_observations table should initialize");
    }
}

/// Shared current core fixture. Tests may explicitly drop only the two
/// maintenance-owned message columns to exercise validate-before-backfill.
#[cfg(test)]
pub(crate) fn seed_current_state_core_tables(connection: &rusqlite::Connection) {
    connection
        .execute_batch(SQLITE_STATE_CORE_SCHEMA_SQL)
        .expect("current core state tables should initialize");
    connection
        .execute_batch(SQLITE_METADATA_UNITS_SCHEMA)
        .unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .expect("fixture writes must enforce foreign keys");
    for (key, value) in [
        ("schema_version", SQLITE_SCHEMA_VERSION),
        (
            SQLITE_PROMPT_HISTORY_STORAGE_KEY,
            SQLITE_PROMPT_HISTORY_STORAGE_VERSION,
        ),
    ] {
        connection
            .execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2)",
                rusqlite::params![key, value],
            )
            .expect("current authority marker should seed");
    }
}

#[cfg(test)]
pub(crate) fn seed_current_state_metadata(connection: &rusqlite::Connection) {
    let metadata = PersistedState::metadata_from_inner(&StateInner::new());
    replace_metadata_units_for_test(connection, serde_json::to_value(metadata).unwrap());
}

// Deliberate fixture injection, bypassing production semantic validation. A
// caller with concurrent readers supplies its existing transaction boundary.
#[cfg(test)]
pub(crate) fn replace_metadata_units_for_test(connection: &rusqlite::Connection, value: Value) {
    // Whole-struct serde omits default collections; the durable format requires
    // every descriptor. Fill only omitted fields from a complete default
    // projection, then overlay raw fixture values (including deliberate errors).
    let mut complete = metadata_units_to_value(
        &project_metadata_units(&PersistedState::metadata_from_inner(&StateInner::new())).unwrap(),
    )
    .unwrap();
    for (field, value) in value.as_object().unwrap() {
        complete[field] = value.clone();
    }
    connection
        .execute("DELETE FROM state_metadata_units", [])
        .unwrap();
    for ((field, key), (kind, encoded)) in metadata_value_to_units(complete).unwrap() {
        connection.execute("INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES(?1,?2,?3,?4)",
            rusqlite::params![field,key,kind,encoded]).unwrap();
    }
}

#[cfg(test)]
pub(crate) fn seed_primary2_state_schema_for_test(connection: &rusqlite::Connection) {
    connection
        .execute_batch(include_str!("../tests/fixtures/state_schema2.sql"))
        .unwrap();
    for (key, value) in [
        ("schema_version", "2"),
        (
            SQLITE_PROMPT_HISTORY_STORAGE_KEY,
            SQLITE_PROMPT_HISTORY_STORAGE_VERSION,
        ),
    ] {
        connection
            .execute("INSERT INTO meta(key,value) VALUES(?1,?2)", [key, value])
            .unwrap();
    }
    seed_federation_host_identity(connection).unwrap();
}
