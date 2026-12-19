/*
SQLite-backed session state persistence.

Owns connection lifecycle, writer admission, path-aware schema setup,
global state loading and persistence transaction orchestration. Startup uses
`ensure_sqlite_state_schema_for_load_with` (including metadata authority checks),
while already boot-validated stores use bounded `ensure_sqlite_state_schema`
on write-connection reopens. Also owns connection
lifecycle (`open_sqlite_state_connection`, `SqlitePersistConnectionCache`),
load path (`load_state_for_boot`, `load_state_from_sqlite_with_connection`),
and the transaction entry points used by the background persist thread
(`persist_state_parts_via_connection`, `persist_delta_via_cache`,
`persist_created_session`, `persist_locked_state_to_sqlite`, `persist_state`).
Current-schema validation, initialization and authority checks live in
`persist/sqlite_schema.rs`; their unchanged regressions live in
`persist/sqlite_schema_tests.rs`. Normalized session quarantine and transcript
reads live in `persist/sqlite_transcript_read.rs`; session serialization and
transaction-local writes live in `persist/sqlite_transcript_write.rs`.
Compatibility repair for the retained overview columns lives in
`persist/sqlite_overview.rs`. Physical transcript layout, rowid conversion and
differential message writes live in `persist/sqlite_messages.rs`.

Extracted from `api.rs` so HTTP handler code and SQLite persistence live
in separate files. The crate still compiles as one `include!()`-assembled
module, so no visibility changes are required.
*/

// The eight children below were top-level files of src/: persisted_state.rs
// under its own name and the others as persist_<child>.rs.
pub(crate) mod cold_history;
mod federation;
mod federation_image;
mod federation_reference_publication;
mod fence;
mod import_reconciliation;
mod observer;
mod persisted_state;
mod statement_observation;
mod tick_timings;
mod wal_observation;
pub(crate) use statement_observation::{
    PersistStatementGroup, observe_sqlite_tick_on_connection, persist_statement_group_scope,
};
#[cfg(test)]
pub(crate) use wal_observation::install as install_test_wal_observation;

pub(crate) use federation::{
    bind_loaded_federation, ensure_federation_host_identity, prepare_federation_boot,
    read_federation_host_identity, seed_federation_host_identity,
    validate_optional_federation_host_identity, write_federation_host_generation,
    write_federation_host_generation_values,
};
#[cfg(test)]
pub(crate) use federation_image::{TEST_FEDERATION_IMAGE_READS, verify_federation_write};
pub(crate) use federation_image::{
    federation_committed_image_matches, federation_meta_version, federation_persist_image,
    federation_persist_image_values, normalize_federation_persist_image,
    read_federation_persist_image, verify_federation_image_marker,
};
pub(crate) use federation_reference_publication::{
    FederationReferencePublication, federation_reference_publication_busy,
    restore_federation_reference_publications,
};
#[cfg(test)]
pub(crate) use federation_reference_publication::{
    committed_federation_reference_publication, federation_reference_publication_key,
    read_federation_reference_publication,
};
pub(crate) use fence::{
    PersistFence, PersistFenceBatch, PersistFenceError, PersistFencePhase, PersistFenceProgress,
    PersistFenceResult, PersistFenceTarget, PersistFenceWaiter, PersistSessionWriteStamp,
    persist_delta_with_fences_timed,
};
#[cfg(test)]
pub(crate) use fence::{
    engram_observation_persisted_content, ordinary_session_row_persisted_content,
    persist_delta_with_fences, persist_delta_with_fences_using,
};
pub(crate) use import_reconciliation::{
    ENGRAM_IMPORT_RECONCILIATION_FIELD, SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION,
    deserialize_engram_import_reconciliation, engram_import_reconciliation_units,
    engram_import_reconciliation_writer_floor_retained, validate_metadata_unit_inventory_for_store,
};
#[cfg(test)]
pub(crate) use import_reconciliation::{
    EngramImportActivationCapability, TEST_ENGRAM_IMPORT_ACTIVATION_FAULT,
    activate_engram_import_reconciliation_sqlite, adopt_engram_import_activation_locked,
    engram_import_reconciliation_floor_is_successor, read_engram_import_reconciliation_state,
    validate_engram_import_successor_inventory,
};
#[cfg(test)]
pub(crate) use observer::PersistCollectionUpdateCounts;
#[cfg(test)]
pub(crate) use observer::{PERSIST_OBSERVATION, PersistObservedCounts, PersistObservedTick};
pub(crate) use observer::{
    PersistCollectionUpdateCounters, PersistMetadataUnitObservation, PersistObserver,
    get_persistence_diagnostics, persist_collect_locked, persist_commit_transaction_observed,
    persist_observe, persist_observe_delta, persist_observe_metadata_commit,
    persist_observe_payload, persist_observe_phase, persist_observe_session_rejections,
    persist_observed_us,
};
pub(crate) use persisted_state::{
    PersistedSessionRecord, PersistedState, normalize_persisted_session_prompt_history,
    same_codex_notice_identity, session_flag_is_false, validate_persisted_session_fields,
    validate_remote_proxy_identity,
};
#[cfg(test)]
pub(crate) use tick_timings::PERSIST_SLOW_TICK_LOG_THRESHOLD;
pub(crate) use tick_timings::PersistTickTimings;

use crate::codex::resolve_termal_data_dir;
use crate::cold_transcript::{DelegationLinkCut, sessions_with_live_test_run_cards};
use crate::delegations::{
    DelegationInventoryState, delegation_inventory_file_identity, delegation_inventory_fingerprint,
    delegation_inventory_hash_row, verify_delegation_inventory_source,
};
use crate::engram::session_obligations::EngramSessionObligationLedger;
use crate::federation::image_identity::FederationImageFileIdentity;
use crate::federation::registry::{FederationSettings, FederationState};
use crate::state::{AppState, PersistDelta, SessionRecord, StateInner, StateMutexGuard};
#[cfg(all(not(windows), test))]
use crate::test_support::temp_paths::{remove_test_directory, test_temp_dir};
use crate::wire::{DelegationRecord, Message};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::OptionalExtension;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sha2::Digest;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;
use std::{fs, io};
use uuid::Uuid;

mod boot_timings;
pub(crate) use boot_timings::*;
#[cfg(test)]
mod sqlite_writer_admission_tests;

/// Resolves persistence path.
pub(crate) fn resolve_persistence_path(default_workdir: &str) -> PathBuf {
    resolve_termal_data_dir(default_workdir).join("termal.sqlite")
}

// The joint floor inherits units-2 and ordinary handoff, and additionally
// requires canonical containment, retirement and checkpoint custody metadata.
pub(crate) const SQLITE_METADATA_UNITS_VERSION: &str = "2-metadata-units-2";
pub(crate) const SQLITE_OBSERVATION_PREDECESSOR: &str = "2-metadata-units-2-handoff-1";
pub(crate) const SQLITE_OBSERVATION_SCHEMA_VERSION: &str =
    "2-metadata-units-2-handoff-1-unadmitted-outbox-1";
pub(crate) const SQLITE_CHECKPOINT_RESULT_PREDECESSOR: &str =
    "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1";
pub(crate) const SQLITE_NATIVE_TEST_COMPLETION_PREDECESSOR: &str =
    "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1";
pub(crate) const SQLITE_NATIVE_TEST_COMPLETION_IMPORT_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-import-reconciliation-1";
pub(crate) const SQLITE_DIRECT_PROMPT_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1";
pub(crate) const SQLITE_DIRECT_PROMPT_IMPORT_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1-import-reconciliation-1";
pub(crate) const SQLITE_DIRECT_PROMPT_DELIVERY_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1-direct-prompt-1";
pub(crate) const SQLITE_DIRECT_PROMPT_DELIVERY_IMPORT_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1-direct-prompt-1-import-reconciliation-1";
const SQLITE_TEST_REQUEST_CUSTODY_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1-direct-prompt-1-direct-prompt-delivery-1";
pub(crate) const SQLITE_TEST_REQUEST_CUSTODY_IMPORT_PREDECESSOR: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1-direct-prompt-1-direct-prompt-delivery-1-import-reconciliation-1";
pub(crate) const SQLITE_SCHEMA_VERSION: &str = "2-metadata-units-2-handoff-1-unadmitted-outbox-1-obligations-1-checkpoint-result-1-native-test-completion-1-direct-prompt-1-direct-prompt-delivery-1-test-request-custody-1";
pub(crate) const SQLITE_METADATA_KEY: &str = "metadataState";
const SQLITE_PROMPT_HISTORY_STORAGE_KEY: &str = "prompt_history_storage_version";
const SQLITE_PROMPT_HISTORY_STORAGE_VERSION: &str = "1";
pub(crate) const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const SQLITE_SESSION_TAIL_MESSAGES: usize = 64;

/// Per-database writer locks shared by every in-process SQLite write path.
///
/// WAL lets readers coexist, but SQLite still permits only one writer. The
/// state persist worker has its own database domain. Within the separate
/// coordination database, mailbox and board stores own independent
/// connections, so relying on SQLite's busy timeout alone can surface ordinary
/// in-process contention as `SQLITE_BUSY`. Serialize writers targeting the same
/// path before `BEGIN`; the timeout remains a boundary for external processes
/// or OS-level locks.
static SQLITE_STATE_WRITE_LOCKS: LazyLock<
    Mutex<HashMap<PathBuf, std::sync::Weak<SqliteStateWriterAdmission>>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
pub(crate) struct SqliteStateWriterAdmissionState {
    pub(crate) next_ticket: u64,
    serving_ticket: u64,
    canceled_tickets: BTreeSet<u64>,
}

#[derive(Default)]
pub(crate) struct SqliteStateWriterAdmission {
    pub(crate) state: Mutex<SqliteStateWriterAdmissionState>,
    pub(crate) changed: Condvar,
}

pub(crate) struct SqliteStateWriterGuard<'a> {
    pub(crate) admission: &'a SqliteStateWriterAdmission,
    pub(crate) ticket: u64,
}

static SQLITE_STATE_WRITER_POISON_WARNING_EMITTED: AtomicBool = AtomicBool::new(false);

fn lock_sqlite_state_writer_admission(
    admission: &SqliteStateWriterAdmission,
) -> std::sync::MutexGuard<'_, SqliteStateWriterAdmissionState> {
    admission.state.lock().unwrap_or_else(|poisoned| {
        if !SQLITE_STATE_WRITER_POISON_WARNING_EMITTED.swap(true, Ordering::Relaxed) {
            eprintln!("[termal] warning: recovered a poisoned SQLite state writer admission");
        }
        poisoned.into_inner()
    })
}

fn wait_sqlite_state_writer_admission<'a>(
    admission: &'a SqliteStateWriterAdmission,
    state: std::sync::MutexGuard<'a, SqliteStateWriterAdmissionState>,
) -> std::sync::MutexGuard<'a, SqliteStateWriterAdmissionState> {
    admission.changed.wait(state).unwrap_or_else(|poisoned| {
        if !SQLITE_STATE_WRITER_POISON_WARNING_EMITTED.swap(true, Ordering::Relaxed) {
            eprintln!("[termal] warning: recovered a poisoned SQLite state writer admission");
        }
        poisoned.into_inner()
    })
}

fn wait_timeout_sqlite_state_writer_admission<'a>(
    admission: &'a SqliteStateWriterAdmission,
    state: std::sync::MutexGuard<'a, SqliteStateWriterAdmissionState>,
    timeout: Duration,
) -> (
    std::sync::MutexGuard<'a, SqliteStateWriterAdmissionState>,
    std::sync::WaitTimeoutResult,
) {
    admission
        .changed
        .wait_timeout(state, timeout)
        .unwrap_or_else(|poisoned| {
            if !SQLITE_STATE_WRITER_POISON_WARNING_EMITTED.swap(true, Ordering::Relaxed) {
                eprintln!("[termal] warning: recovered a poisoned SQLite state writer admission");
            }
            poisoned.into_inner()
        })
}

fn issue_sqlite_state_writer_ticket(
    admission: &SqliteStateWriterAdmission,
    state: &mut SqliteStateWriterAdmissionState,
) -> u64 {
    let ticket = state.next_ticket;
    state.next_ticket = state
        .next_ticket
        .checked_add(1)
        .expect("SQLite state writer ticket space exhausted");
    admission.changed.notify_all();
    ticket
}

fn advance_past_canceled_sqlite_state_writer_tickets(state: &mut SqliteStateWriterAdmissionState) {
    while state.canceled_tickets.remove(&state.serving_ticket) {
        state.serving_ticket = state
            .serving_ticket
            .checked_add(1)
            .expect("SQLite state writer ticket space exhausted");
    }
}

fn cancel_sqlite_state_writer_ticket_locked(
    admission: &SqliteStateWriterAdmission,
    state: &mut SqliteStateWriterAdmissionState,
    ticket: u64,
) {
    state.canceled_tickets.insert(ticket);
    advance_past_canceled_sqlite_state_writer_tickets(state);
    admission.changed.notify_all();
}

struct PendingSqliteStateWriterTicket<'a> {
    admission: &'a SqliteStateWriterAdmission,
    ticket: u64,
    active: bool,
}

impl<'a> PendingSqliteStateWriterTicket<'a> {
    fn new(admission: &'a SqliteStateWriterAdmission, ticket: u64) -> Self {
        Self {
            admission,
            ticket,
            active: true,
        }
    }

    fn into_writer_guard(mut self) -> SqliteStateWriterGuard<'a> {
        self.active = false;
        SqliteStateWriterGuard {
            admission: self.admission,
            ticket: self.ticket,
        }
    }
}

impl Drop for PendingSqliteStateWriterTicket<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = lock_sqlite_state_writer_admission(self.admission);
        cancel_sqlite_state_writer_ticket_locked(self.admission, &mut state, self.ticket);
    }
}

impl Drop for SqliteStateWriterGuard<'_> {
    fn drop(&mut self) {
        let mut state = lock_sqlite_state_writer_admission(self.admission);
        debug_assert_eq!(
            state.serving_ticket, self.ticket,
            "SQLite state writer guard released out of FIFO order"
        );
        state.serving_ticket = state
            .serving_ticket
            .checked_add(1)
            .expect("SQLite state writer ticket space exhausted");
        advance_past_canceled_sqlite_state_writer_tickets(&mut state);
        self.admission.changed.notify_all();
    }
}

pub(crate) fn sqlite_state_write_lock(path: &FsPath) -> Arc<SqliteStateWriterAdmission> {
    let mut locks = SQLITE_STATE_WRITE_LOCKS
        .lock()
        .expect("SQLite state write-lock registry poisoned");
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(path).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(SqliteStateWriterAdmission::default());
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

pub(crate) fn lock_sqlite_state_writer(
    lock: &SqliteStateWriterAdmission,
) -> SqliteStateWriterGuard<'_> {
    let mut state = lock_sqlite_state_writer_admission(lock);
    let ticket = issue_sqlite_state_writer_ticket(lock, &mut state);
    while state.serving_ticket != ticket {
        state = wait_sqlite_state_writer_admission(lock, state);
    }
    drop(state);
    SqliteStateWriterGuard {
        admission: lock,
        ticket,
    }
}

pub(crate) fn lock_sqlite_state_writer_for(
    lock: &SqliteStateWriterAdmission,
    timeout: Duration,
) -> Option<SqliteStateWriterGuard<'_>> {
    let deadline = std::time::Instant::now() + timeout;
    lock_sqlite_state_writer_with_wait(
        lock,
        |ready| {
            if ready {
                Some(Duration::ZERO)
            } else {
                deadline.checked_duration_since(std::time::Instant::now())
            }
        },
        || {},
    )
}

// Own one FIFO ticket across wait intervals. None cancels that ticket;
// another Some interval preserves its place even after a timeout. Both
// callbacks run without the admission mutex, and an active pending guard
// cancels the ticket on None or unwind before admission transfers to the
// writer guard.
fn lock_sqlite_state_writer_with_wait(
    lock: &SqliteStateWriterAdmission,
    mut wait_budget: impl FnMut(bool) -> Option<Duration>,
    mut interval_elapsed: impl FnMut(),
) -> Option<SqliteStateWriterGuard<'_>> {
    let mut state = lock_sqlite_state_writer_admission(lock);
    let ticket = issue_sqlite_state_writer_ticket(lock, &mut state);
    let pending = PendingSqliteStateWriterTicket::new(lock, ticket);
    loop {
        let ready = state.serving_ticket == ticket;
        drop(state);
        let Some(remaining) = wait_budget(ready) else {
            return None;
        };
        if ready {
            return Some(pending.into_writer_guard());
        }
        state = lock_sqlite_state_writer_admission(lock);
        if state.serving_ticket == ticket {
            continue;
        }
        let (next_state, wait_result) =
            wait_timeout_sqlite_state_writer_admission(lock, state, remaining);
        state = next_state;
        if wait_result.timed_out() && state.serving_ticket != ticket {
            drop(state);
            interval_elapsed();
            state = lock_sqlite_state_writer_admission(lock);
        }
    }
}

#[cfg(test)]
pub(crate) fn sqlite_state_writer_issued_tickets(lock: &SqliteStateWriterAdmission) -> u64 {
    lock_sqlite_state_writer_admission(lock).next_ticket
}

#[cfg(test)]
pub(crate) fn wait_for_sqlite_state_writer_issued_tickets(
    lock: &SqliteStateWriterAdmission,
    expected: u64,
) {
    let deadline = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
    let mut state = lock_sqlite_state_writer_admission(lock);
    while state.next_ticket < expected {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .expect("SQLite writer ticket should be issued before diagnostic deadline");
        let (next_state, wait_result) =
            wait_timeout_sqlite_state_writer_admission(lock, state, remaining);
        state = next_state;
        assert!(
            !wait_result.timed_out() || state.next_ticket >= expected,
            "SQLite writer ticket should be issued before diagnostic deadline"
        );
    }
}

/// Opens and hardens the main file and any existing sidecars before persistent
/// PRAGMAs or schema maintenance. This handle is not ready for writes: callers
/// must complete the applicable path-aware schema setup (including foreign-key
/// enforcement and post-WAL hardening), or explicitly configure it themselves.
pub(crate) fn open_sqlite_state_connection_unconfigured(
    path: &FsPath,
) -> Result<rusqlite::Connection> {
    let connection = open_and_harden_sqlite_connection(path, true)?;
    wal_observation::install(&connection);
    Ok(connection)
}

// The secondary coordination store shares file hardening and busy policy,
// but it does not participate in the state writer's WAL observations.
pub(crate) fn open_sqlite_connection_unconfigured(path: &FsPath) -> Result<rusqlite::Connection> {
    open_and_harden_sqlite_connection(path, false)
}

fn open_and_harden_sqlite_connection(
    path: &FsPath,
    observe_state_open: bool,
) -> Result<rusqlite::Connection> {
    if let Some(parent) = path.parent() {
        harden_local_state_directory_permissions(parent)?;
    }
    reject_existing_sqlite_state_file_symlinks(path)?;
    let opened = rusqlite::Connection::open(path);
    if observe_state_open {
        observer::persist_observe_attempt(
            observer::PersistOperation::Open,
            match &opened {
                Ok(_) => observer::PersistAttempt::Succeeded,
                Err(error) => observer::PersistAttempt::failed_sqlite(Some(error)),
            },
        );
    }
    let connection = opened.with_context(|| format!("failed to open `{}`", path.display()))?;
    connection
        .busy_timeout(SQLITE_BUSY_TIMEOUT)
        .with_context(|| format!("failed to set SQLite busy timeout for `{}`", path.display()))?;
    harden_sqlite_state_file_permissions(path)?;
    Ok(connection)
}

/// Bounded SQLite page cache for long-lived state and coordination connections
/// (`-65536` = 64 MiB, allocated lazily by SQLite as pages are read).
pub(crate) const SQLITE_STATE_CACHE_SIZE_KIB: i64 = -65_536;
/// Bounded SQLite page cache for short-lived read-only snapshot connections
/// (`-16384` = 16 MiB, allocated lazily by SQLite as pages are read).
pub(crate) const SQLITE_READ_CACHE_SIZE_KIB: i64 = -16_384;

pub(crate) fn configure_sqlite_state_connection(connection: &rusqlite::Connection) -> Result<()> {
    // WAL lets readers coexist with the background persistence writer. NORMAL
    // sync is the common local-app tradeoff: durable enough for TermAl state,
    // with much lower fsync cost than FULL on every small create-session write.
    // Under #[cfg(test)], disable OS fsyncs on disposable test databases so
    // thousands of short-lived commits do not stall on NTFS/POSIX sync calls
    // while keeping WAL, foreign keys, cache_size, locking, and disk persistence
    // unchanged.
    const SQLITE_STATE_PRAGMAS: &str = if cfg!(test) {
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = OFF;
        PRAGMA foreign_keys = ON;
        "
    } else {
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        "
    };
    connection
        .execute_batch(SQLITE_STATE_PRAGMAS)
        .context("failed to configure SQLite state pragmas")?;
    configure_sqlite_state_cache(connection)
}

fn configure_sqlite_state_cache(connection: &rusqlite::Connection) -> Result<()> {
    connection
        .pragma_update(None, "cache_size", SQLITE_STATE_CACHE_SIZE_KIB)
        .context("failed to configure SQLite state cache_size")
}

pub(crate) fn open_sqlite_state_connection(path: &FsPath) -> Result<rusqlite::Connection> {
    configure_open_sqlite_connection(path, open_sqlite_state_connection_unconfigured(path)?)
}

pub(crate) fn open_sqlite_coordination_connection(path: &FsPath) -> Result<rusqlite::Connection> {
    configure_open_sqlite_connection(path, open_sqlite_connection_unconfigured(path)?)
}

fn configure_open_sqlite_connection(
    path: &FsPath,
    connection: rusqlite::Connection,
) -> Result<rusqlite::Connection> {
    let setup = {
        let write_lock = sqlite_state_write_lock(path);
        let _write_guard = lock_sqlite_state_writer(&write_lock);
        let setup = configure_sqlite_state_connection(&connection).with_context(|| {
            format!(
                "failed to configure SQLite pragmas for `{}`",
                path.display()
            )
        });
        finish_sqlite_state_file_setup(path, setup)
    };
    setup?;
    Ok(connection)
}

/// The opener hardens existing files before PRAGMAs, but enabling WAL or doing
/// maintenance can create new WAL/SHM/journal files. Always perform this second
/// pass, including after a setup error while the connection still owns them.
/// Preserve the original setup error verbatim; report any additional hardening
/// failure separately. Successful setup must never hide a hardening failure.
/// Call while holding the path's writer guard, before releasing the connection,
/// so another in-process writer cannot create sidecars between setup and chmod.
pub(crate) fn finish_sqlite_state_file_setup<T>(path: &FsPath, setup: Result<T>) -> Result<T> {
    let hardening = harden_sqlite_state_file_permissions(path);
    resolve_sqlite_state_setup_result(path, setup, hardening)
}

/// Keep error precedence independent of the platform-specific permission pass.
/// Rewrapping a setup failure would change existing fail-closed error chains;
/// the secondary diagnostic includes both failures so it stands on its own.
fn resolve_sqlite_state_setup_result<T>(
    path: &FsPath,
    setup: Result<T>,
    hardening: Result<()>,
) -> Result<T> {
    match setup {
        Ok(value) => hardening.map(|()| value),
        Err(error) => {
            if let Err(hardening_error) = hardening {
                eprintln!(
                    "persist> setup failed for `{}`: {error:#}; additionally failed to harden SQLite files: {hardening_error:#}",
                    path.display()
                );
            }
            Err(error)
        }
    }
}

pub(crate) fn open_sqlite_state_read_connection(path: &FsPath) -> Result<rusqlite::Connection> {
    open_sqlite_state_read_connection_with_busy_timeout(path, SQLITE_BUSY_TIMEOUT)
}

pub(crate) fn open_sqlite_state_read_connection_with_busy_timeout(
    path: &FsPath,
    busy_timeout: Duration,
) -> Result<rusqlite::Connection> {
    reject_existing_sqlite_state_path_redirection(path)?;
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("failed to open `{}` for transcript paging", path.display()))?;
    connection
        .busy_timeout(busy_timeout)
        .with_context(|| format!("failed to set SQLite read timeout for `{}`", path.display()))?;
    connection
        .execute_batch("PRAGMA query_only = ON;")
        .with_context(|| {
            format!(
                "failed to configure SQLite transcript reader for `{}`",
                path.display()
            )
        })?;
    connection
        .pragma_update(None, "cache_size", SQLITE_READ_CACHE_SIZE_KIB)
        .with_context(|| {
            format!(
                "failed to configure SQLite transcript reader cache_size for `{}`",
                path.display()
            )
        })?;
    Ok(connection)
}

pub(crate) fn open_sqlite_history_snapshot_with_busy_timeout(
    path: &FsPath,
    busy_timeout: Duration,
) -> Result<rusqlite::Connection> {
    let connection = open_sqlite_state_read_connection_with_busy_timeout(path, busy_timeout)?;
    // Cursor resolution and range loading are separate statements. Keep them
    // in one read transaction so a concurrent writer cannot move the cursor
    // between those statements.
    connection
        .execute_batch("BEGIN DEFERRED TRANSACTION;")
        .with_context(|| {
            format!(
                "failed to start SQLite transcript read snapshot for `{}`",
                path.display()
            )
        })?;
    Ok(connection)
}

#[cfg(unix)]
fn allow_insecure_state_permissions() -> bool {
    std::env::var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS")
        .ok()
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

#[cfg(unix)]
fn permission_hardening_failure(path: &FsPath, detail: impl std::fmt::Display) -> Result<()> {
    let message = format!(
        "failed to restrict permissions on `{}`: {detail}",
        path.display()
    );
    if allow_insecure_state_permissions() {
        eprintln!("[termal] warning: {message}");
        Ok(())
    } else {
        Err(anyhow!(message))
    }
}

#[cfg(unix)]
fn harden_local_state_file_permissions(path: &FsPath) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;

    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(err) => return permission_hardening_failure(path, err),
    };
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        permission_hardening_failure(path, io::Error::last_os_error())?;
    }

    let actual_mode = match file.metadata() {
        Ok(metadata) => metadata.permissions().mode() & 0o777,
        Err(err) => return permission_hardening_failure(path, err),
    };
    if actual_mode & 0o077 != 0 {
        permission_hardening_failure(
            path,
            format!("mode {actual_mode:o} still grants group or other access"),
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn harden_local_state_directory_permissions(path: &FsPath) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;

    reject_existing_state_directory_redirection_unix(path)?;
    let directory = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(directory) => directory,
        Err(err) => return permission_hardening_failure(path, err),
    };
    if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
        permission_hardening_failure(path, io::Error::last_os_error())?;
    }

    let actual_mode = match directory.metadata() {
        Ok(metadata) => metadata.permissions().mode() & 0o777,
        Err(err) => return permission_hardening_failure(path, err),
    };
    if actual_mode & 0o077 != 0 {
        permission_hardening_failure(
            path,
            format!("mode {actual_mode:o} still grants group or other access"),
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn reject_existing_state_directory_redirection(path: &FsPath) -> Result<()> {
    reject_existing_state_directory_redirection_unix(path)
}

#[cfg(windows)]
fn harden_local_state_directory_permissions(path: &FsPath) -> Result<()> {
    reject_existing_windows_state_path_redirection(path)
}

#[cfg(windows)]
fn reject_existing_state_directory_redirection(path: &FsPath) -> Result<()> {
    reject_existing_windows_state_path_redirection(path)
}

#[cfg(all(not(test), not(unix), not(windows)))]
fn harden_local_state_directory_permissions(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(all(test, not(unix), not(windows)))]
fn harden_local_state_directory_permissions(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(all(not(test), not(unix), not(windows)))]
fn reject_existing_state_directory_redirection(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(all(not(test), unix))]
pub(crate) fn create_local_state_directory(path: &FsPath) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("failed to create `{}`", path.display()))?;
    harden_local_state_directory_permissions(path)?;
    Ok(())
}

#[cfg(all(not(test), not(unix)))]
pub(crate) fn create_local_state_directory(path: &FsPath) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("failed to create `{}`", path.display()))
}

#[cfg(unix)]
fn harden_sqlite_state_file_permissions(path: &FsPath) -> Result<()> {
    harden_existing_state_file_permissions(path)?;
    harden_existing_state_file_permissions(&sqlite_sidecar_path(path, "-wal"))?;
    harden_existing_state_file_permissions(&sqlite_sidecar_path(path, "-shm"))?;
    harden_existing_state_file_permissions(&sqlite_sidecar_path(path, "-journal"))?;
    Ok(())
}

fn harden_persist_commit_files(path: &FsPath) -> Result<()> {
    harden_sqlite_state_file_permissions(path).with_context(|| {
        format!(
            "committed persisted state to `{}` but failed to re-harden state files",
            path.display()
        )
    })
}

#[cfg(test)]
thread_local! {
    pub(crate) static PERSIST_MESSAGE_COMMIT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
    pub(crate) static METADATA_COMMIT_INTEGRITY_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The synchronous transaction reached COMMIT, but its durable outcome was not verified.
#[derive(Debug)]
pub(crate) struct PersistCommitUnverified(String);

impl PersistCommitUnverified {
    fn annotate(error: anyhow::Error) -> anyhow::Error {
        // The marker classifies the write for its owner. Preserve the
        // diagnostic seen by callers and leave the original causes downcastable.
        let diagnostic = error.to_string();
        error.context(Self(diagnostic))
    }
}

impl std::fmt::Display for PersistCommitUnverified {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

pub(crate) fn verify_persist_commit_integrity(path: &FsPath) -> Result<()> {
    #[cfg(test)]
    if METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.replace(false)) {
        return Err(anyhow!("injected metadata post-commit integrity failure"));
    }
    let hardening_result = harden_persist_commit_files(path);
    if let Err(redirection_err) = reject_existing_sqlite_state_path_redirection(path) {
        if let Err(err) = &hardening_result {
            eprintln!(
                "backend warning> committed persisted state to `{}` but failed to re-harden \
                 state files before post-commit redirection check failed: {err:#}",
                path.display()
            );
        }
        return Err(redirection_err).with_context(|| {
            if let Err(err) = &hardening_result {
                format!("post-commit redirection check failed after hardening error: {err}")
            } else {
                format!(
                    "post-commit redirection check failed after hardening `{}`",
                    path.display()
                )
            }
        });
    }
    hardening_result
}

#[cfg(all(not(test), not(unix)))]
fn harden_sqlite_state_file_permissions(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(all(test, not(unix)))]
fn harden_sqlite_state_file_permissions(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn reject_existing_sqlite_state_file_symlinks(path: &FsPath) -> Result<()> {
    reject_existing_state_file_symlink(path)?;
    reject_existing_state_file_symlink(&sqlite_sidecar_path(path, "-wal"))?;
    reject_existing_state_file_symlink(&sqlite_sidecar_path(path, "-shm"))?;
    reject_existing_state_file_symlink(&sqlite_sidecar_path(path, "-journal"))?;
    Ok(())
}

#[cfg(windows)]
fn reject_existing_sqlite_state_file_symlinks(path: &FsPath) -> Result<()> {
    reject_existing_windows_state_path_redirection(path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(path, suffix);
        reject_windows_state_path_attributes_redirection(
            &sidecar,
            windows_sqlite_sidecar_file_attributes(&sidecar),
        )?;
    }
    Ok(())
}

#[cfg(all(not(test), not(unix), not(windows)))]
fn reject_existing_sqlite_state_file_symlinks(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(all(test, not(unix), not(windows)))]
fn reject_existing_sqlite_state_file_symlinks(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(all(test, windows))]
thread_local! {
    pub(crate) static WINDOWS_STATE_PATH_METADATA_FAILURES: std::cell::RefCell<std::collections::VecDeque<(PathBuf, i32)>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    pub(crate) static WINDOWS_STATE_PATH_METADATA_PAUSES: std::cell::RefCell<Vec<Duration>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(windows)]
fn windows_state_path_file_attributes(path: &FsPath) -> io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};

    #[cfg(test)]
    if let Some(code) = WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| {
        let mut failures = slot.borrow_mut();
        if failures.front().is_some_and(|(target, _)| target == path) {
            failures.pop_front().map(|(_, code)| code)
        } else {
            None
        }
    }) {
        return Err(io::Error::from_raw_os_error(code));
    }

    // `GetFileAttributesW` inspects the reparse point itself via
    // `NtQueryAttributesFile` without creating/closing a file handle
    // (`CreateFileW`/`CloseHandle`), avoiding repeated handle-open/cleanup
    // overhead on multi-GB SQLite files and WAL sidecars. Fall back to
    // `fs::symlink_metadata` only for non-verbatim paths near `MAX_PATH`.
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<u16>>();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        ));
    }
    let has_verbatim_prefix =
        wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
            || wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16]);
    if !has_verbatim_prefix && wide.len() >= 248 {
        return fs::symlink_metadata(path).map(|metadata| metadata.file_attributes());
    }
    wide.push(0);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string for the duration
    // of the synchronous `GetFileAttributesW` call.
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attributes == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    Ok(attributes)
}

#[cfg(windows)]
const WINDOWS_SQLITE_SIDECAR_INSPECTION_BACKOFF_MS: [u64; 4] = [1, 4, 16, 64];

#[cfg(windows)]
fn windows_sqlite_sidecar_file_attributes(path: &FsPath) -> io::Result<u32> {
    // Sidecar inspection can briefly fail before writer admission. A denial
    // is never proof of absence or a safe path.
    // Reinspect only these transient Windows errors, with a fixed attempt cap;
    // main-file and directory checks keep their original one-shot behavior.
    let is_contention = |err: &io::Error| matches!(err.raw_os_error(), Some(5 | 32));
    let first_error = match windows_state_path_file_attributes(path) {
        Err(err) if is_contention(&err) => err,
        result => return result,
    };
    for delay_ms in WINDOWS_SQLITE_SIDECAR_INSPECTION_BACKOFF_MS {
        let delay = Duration::from_millis(delay_ms);
        #[cfg(test)]
        WINDOWS_STATE_PATH_METADATA_PAUSES.with(|slot| slot.borrow_mut().push(delay));
        std::thread::sleep(delay);
        match windows_state_path_file_attributes(path) {
            Err(err) if is_contention(&err) => {}
            result => return result,
        }
    }
    Err(first_error)
}

/// Rejects Windows reparse points before SQLite can open the TermAl state
/// directory, database, or sidecars. A reparse point can redirect persisted
/// session history through a symlink, junction, or mount point; this is path
/// integrity, not Unix-style chmod hardening, so the insecure-permissions
/// escape hatch intentionally does not apply.
#[cfg(windows)]
fn reject_existing_windows_state_path_redirection(path: &FsPath) -> Result<()> {
    reject_windows_state_path_attributes_redirection(path, windows_state_path_file_attributes(path))
}

#[cfg(windows)]
fn reject_windows_state_path_attributes_redirection(
    path: &FsPath,
    attributes: io::Result<u32>,
) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    match attributes {
        Ok(attributes) if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 => Err(anyhow!(
            "refusing to follow redirected state path `{}`",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("failed to inspect state path `{}`", path.display()))
        }
    }
}

pub(crate) fn reject_existing_sqlite_state_path_redirection(path: &FsPath) -> Result<()> {
    if let Some(parent) = path.parent() {
        reject_existing_state_directory_redirection(parent)?;
    }
    reject_existing_sqlite_state_file_symlinks(path)
}

#[cfg(test)]
pub(crate) fn create_local_state_directory(path: &FsPath) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("failed to create `{}`", path.display()))?;
    #[cfg(unix)]
    harden_local_state_directory_permissions(path)?;
    Ok(())
}

#[cfg(all(test, not(unix), not(windows)))]
fn reject_existing_state_directory_redirection(_path: &FsPath) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn reject_existing_state_file_symlink(path: &FsPath) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow!(
            "refusing to follow symlinked state path `{}`",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => permission_hardening_failure(path, err),
    }
}

#[cfg(unix)]
fn reject_existing_state_directory_redirection_unix(path: &FsPath) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow!(
            "refusing to use symlinked state directory `{}`",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => permission_hardening_failure(path, err),
    }
}

#[cfg(unix)]
fn harden_existing_state_file_permissions(path: &FsPath) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            reject_existing_state_file_symlink(path)
        }
        Ok(metadata) if metadata.is_file() => harden_local_state_file_permissions(path),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => permission_hardening_failure(path, err),
    }
}

#[cfg(any(unix, windows))]
pub(crate) fn sqlite_sidecar_path(path: &FsPath, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

#[cfg(all(test, unix))]
mod state_permission_hardening_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    static ENV_MUTEX: std::sync::LazyLock<std::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

    fn temp_permission_root() -> PathBuf {
        let root = test_temp_dir().join(format!("termal-state-permissions-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create temp permission root");
        root
    }

    fn mode(path: &FsPath) -> u32 {
        fs::metadata(path)
            .expect("inspect mode")
            .permissions()
            .mode()
            & 0o777
    }

    fn set_mode(path: &FsPath, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set broad test mode");
    }

    #[test]
    fn state_file_hardening_sets_owner_only_file_mode() {
        let root = temp_permission_root();
        let file = root.join("termal.sqlite");
        fs::write(&file, b"state").expect("write temp file");
        set_mode(&file, 0o666);

        harden_local_state_file_permissions(&file).expect("harden state file");

        assert_eq!(mode(&file), 0o600);
        remove_test_directory(root);
    }

    #[test]
    fn state_directory_hardening_sets_owner_only_directory_mode() {
        let root = temp_permission_root();
        let dir = root.join("state-dir");
        fs::create_dir(&dir).expect("create temp dir");
        set_mode(&dir, 0o777);

        harden_local_state_directory_permissions(&dir).expect("harden state dir");

        assert_eq!(mode(&dir), 0o700);
        remove_test_directory(root);
    }

    #[test]
    fn state_directory_hardening_rejects_symlinked_directories() {
        let root = temp_permission_root();
        let target = root.join("outside-state-dir");
        let link = root.join("state-dir-link");
        fs::create_dir(&target).expect("create state directory target");
        set_mode(&target, 0o777);
        symlink(&target, &link).expect("create state directory symlink");

        let error = harden_local_state_directory_permissions(&link)
            .expect_err("symlinked state directory should be rejected");

        assert!(format!("{error:#}").contains("symlinked state directory"));
        assert_eq!(mode(&target), 0o777);
        remove_test_directory(root);
    }

    #[test]
    fn sqlite_state_hardening_covers_main_file_and_sidecars() {
        let root = temp_permission_root();
        let db = root.join("termal.sqlite");
        let paths = [
            db.clone(),
            sqlite_sidecar_path(&db, "-wal"),
            sqlite_sidecar_path(&db, "-shm"),
            sqlite_sidecar_path(&db, "-journal"),
        ];
        for path in &paths {
            fs::write(path, b"state").expect("write sqlite state file");
            set_mode(path, 0o666);
        }

        harden_sqlite_state_file_permissions(&db).expect("harden sqlite state files");

        for path in &paths {
            assert_eq!(mode(path), 0o600, "{}", path.display());
        }
        remove_test_directory(root);
    }

    #[test]
    fn existing_state_file_hardening_rejects_symlinks() {
        let root = temp_permission_root();
        let target = root.join("outside-target");
        let link = root.join("termal.sqlite-wal");
        fs::write(&target, b"target").expect("write symlink target");
        set_mode(&target, 0o644);
        symlink(&target, &link).expect("create state-file sidecar symlink");

        let error = harden_existing_state_file_permissions(&link)
            .expect_err("symlink sidecar should be rejected");

        assert!(format!("{error:#}").contains("symlinked state path"));
        assert_eq!(mode(&target), 0o644);
        remove_test_directory(root);
    }

    #[test]
    fn sqlite_state_hardening_rejects_symlinked_main_and_sidecar_paths() {
        let root = temp_permission_root();
        let main_target = root.join("outside-main");
        let sidecar_target = root.join("outside-wal");
        let db = root.join("termal.sqlite");
        fs::write(&main_target, b"main").expect("write main target");
        fs::write(&sidecar_target, b"wal").expect("write sidecar target");
        set_mode(&main_target, 0o644);
        set_mode(&sidecar_target, 0o644);
        symlink(&main_target, &db).expect("create main symlink");

        let main_error = harden_sqlite_state_file_permissions(&db)
            .expect_err("symlinked main database should be rejected");
        assert!(format!("{main_error:#}").contains("symlinked state path"));

        fs::remove_file(&db).expect("remove main symlink");
        fs::write(&db, b"state").expect("write real main database");
        symlink(&sidecar_target, sqlite_sidecar_path(&db, "-wal")).expect("create sidecar symlink");

        let sidecar_error = harden_sqlite_state_file_permissions(&db)
            .expect_err("symlinked sidecar should be rejected");
        assert!(format!("{sidecar_error:#}").contains("symlinked state path"));
        assert_eq!(mode(&main_target), 0o644);
        assert_eq!(mode(&sidecar_target), 0o644);
        remove_test_directory(root);
    }

    #[test]
    fn persist_commit_integrity_rehardens_sqlite_files_after_commit() {
        let root = temp_permission_root();
        let db = root.join("termal.sqlite");
        let paths = [
            db.clone(),
            sqlite_sidecar_path(&db, "-wal"),
            sqlite_sidecar_path(&db, "-shm"),
            sqlite_sidecar_path(&db, "-journal"),
        ];
        for path in &paths {
            fs::write(path, b"state").expect("write sqlite state file");
            set_mode(path, 0o666);
        }

        verify_persist_commit_integrity(&db).expect("post-commit integrity should pass");

        for path in &paths {
            assert_eq!(mode(path), 0o600, "{}", path.display());
        }
        remove_test_directory(root);
    }

    #[test]
    fn persist_commit_integrity_rejects_post_commit_redirection() {
        let root = temp_permission_root();
        let db = root.join("termal.sqlite");
        let sidecar_target = root.join("outside-wal");
        fs::write(&db, b"state").expect("write sqlite state file");
        fs::write(&sidecar_target, b"wal").expect("write sidecar target");
        symlink(&sidecar_target, sqlite_sidecar_path(&db, "-wal")).expect("create sidecar symlink");

        let error =
            verify_persist_commit_integrity(&db).expect_err("post-commit symlink should be fatal");

        assert!(format!("{error:#}").contains("post-commit redirection check failed"));
        assert!(format!("{error:#}").contains("symlinked state path"));
        remove_test_directory(root);
    }

    #[test]
    fn insecure_state_permission_override_does_not_allow_symlinks() {
        let _guard = ENV_MUTEX
            .lock()
            .expect("state permission env mutex poisoned");
        let original = std::env::var_os("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS");
        unsafe {
            std::env::set_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS", "true");
        }
        let root = temp_permission_root();
        let target = root.join("outside-target");
        let link = root.join("termal.sqlite");
        fs::write(&target, b"target").expect("write symlink target");
        symlink(&target, &link).expect("create state-file symlink");

        let error = reject_existing_sqlite_state_file_symlinks(&link)
            .expect_err("symlink refusal should ignore insecure-permission override");

        assert!(format!("{error:#}").contains("symlinked state path"));
        remove_test_directory(root);
        unsafe {
            if let Some(value) = original {
                std::env::set_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS", value);
            } else {
                std::env::remove_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS");
            }
        }
    }

    #[test]
    fn insecure_state_permission_override_converts_failure_to_warning() {
        let _guard = ENV_MUTEX
            .lock()
            .expect("state permission env mutex poisoned");
        let original = std::env::var_os("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS");
        unsafe {
            std::env::remove_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS");
        }
        let path = FsPath::new("/tmp/termal-permission-test");

        assert!(permission_hardening_failure(path, "forced failure").is_err());

        unsafe {
            std::env::set_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS", "true");
        }
        assert!(permission_hardening_failure(path, "forced failure").is_ok());

        unsafe {
            if let Some(value) = original {
                std::env::set_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS", value);
            } else {
                std::env::remove_var("TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS");
            }
        }
    }
}

/// Loads state from SQLite.
#[cfg(test)]
pub(crate) fn load_state(path: &FsPath) -> Result<Option<StateInner>> {
    if !path.exists() {
        return Ok(None);
    }
    let (mut state, _connection) = load_state_from_sqlite_with_connection(path, false)?;
    if let Some(inner) = state.as_mut() {
        // `load_state` is a test-only post-boot reload helper (matching
        // `defer_delegations = false`); production boot always uses
        // `load_state_for_boot` + `AppState::new_before_listen_with_paths`,
        // which keeps `boot_queue_predecessors_ready = false` fail-closed
        // until post-listen boot finishes materializing predecessors.
        inner.boot_queue_predecessors_ready = true;
        inner.boot_initial_recovery_phase_complete = true;
    }
    Ok(state)
}

/// Loads state while retaining the validated SQLite connection for the
/// production boot path. Handing this connection directly to the background
/// persistence worker prevents a last-connection close between loading and
/// serving. On Windows, that close can synchronously checkpoint and remove a
/// large WAL/SHM pair and make startup appear hung in `DeleteFileW`.
pub(crate) fn load_state_for_boot(
    path: &FsPath,
) -> Result<(Option<StateInner>, Option<rusqlite::Connection>)> {
    if !path.exists() {
        return Ok((None, None));
    }
    let (state, connection) = load_state_from_sqlite_with_connection(path, true)?;
    Ok((state, Some(connection)))
}

mod metadata_units;
pub(crate) use metadata_units::*;
mod sqlite_schema;
pub(crate) use sqlite_schema::*;
mod sqlite_obligations;
pub(crate) use sqlite_obligations::*;
mod native_test_completion;
pub(crate) use native_test_completion::*;
mod test_request_custody;
pub(crate) use test_request_custody::*;
include!("direct_prompt.rs");

mod sqlite_overview;
use sqlite_overview::*;
mod sqlite_messages;
pub(crate) use sqlite_messages::*;
#[cfg(test)]
mod sqlite_overview_tests;

#[cfg(test)]
mod sqlite_maintenance_tests;

#[cfg(test)]
mod sqlite_messages_tests;

pub(crate) fn ensure_sqlite_state_schema_for_path(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<()> {
    ensure_sqlite_state_schema_for_path_with_initialization(connection, path).map(|_| ())
}

pub(crate) fn ensure_sqlite_state_schema_for_path_with_initialization(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<bool> {
    let write_lock = sqlite_state_write_lock(path);
    let _write_guard = lock_sqlite_state_writer(&write_lock);
    let setup = ensure_sqlite_state_schema_with_initialization(connection).with_context(|| {
        format!(
            "failed to validate or initialize state database `{}`",
            path.display()
        )
    });
    finish_sqlite_state_file_setup(path, setup)
}

#[cfg(test)]
pub(crate) fn ensure_sqlite_state_schema_for_load_path(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<Option<PersistedState>> {
    ensure_sqlite_state_schema_for_load_path_with(connection, path, |persisted| {
        validate_sqlite_checkpoint_mirrors(connection, &persisted.engram_session_obligations)
    })
}

fn ensure_sqlite_state_schema_for_load_path_with(
    connection: &rusqlite::Connection,
    path: &FsPath,
    load_current_sessions: impl FnOnce(&PersistedState) -> Result<()>,
) -> Result<Option<PersistedState>> {
    let write_lock = sqlite_state_write_lock(path);
    let _write_guard = lock_sqlite_state_writer(&write_lock);
    let setup = ensure_sqlite_state_schema_for_load_with(connection, load_current_sessions)
        .with_context(|| {
            format!(
                "failed to validate or initialize state database `{}`",
                path.display()
            )
        });
    finish_sqlite_state_file_setup(path, setup)
}

mod sqlite_schema_tests;

#[cfg(test)]
mod sqlite_reader_floor_tests;
#[cfg(test)]
pub(crate) use sqlite_reader_floor_tests::*;
mod sqlite_obligations_tests;

fn load_state_from_sqlite_with_connection(
    path: &FsPath,
    defer_delegations: bool,
) -> Result<(Option<StateInner>, rusqlite::Connection)> {
    let mut timings = BootStateLoadTimings::new(defer_delegations);
    let result = load_state_from_sqlite_with_timings(path, defer_delegations, &mut timings);
    timings.log();
    result
}

pub(crate) fn load_state_from_sqlite_with_timings(
    path: &FsPath,
    defer_delegations: bool,
    timings: &mut BootStateLoadTimings,
) -> Result<(Option<StateInner>, rusqlite::Connection)> {
    let started = timings.start();
    let opened = open_sqlite_state_connection_unconfigured(path);
    timings.finish(BootStateLoadPhase::Open, started);
    let connection = opened?;
    let mut schema_started = timings.start();
    let mut current_sessions = None;
    let persisted = ensure_sqlite_state_schema_for_load_path_with(&connection, path, |state| {
        // The ordered read and its tail/history lookups now precede WAL setup.
        // Keep their normal connection-local cache budget without writing the store.
        configure_sqlite_state_cache(&connection)?;
        timings.finish(BootStateLoadPhase::SchemaMetadata, schema_started);
        let loaded = load_boot_sessions(
            &connection,
            path,
            timings,
            Some(state),
            Some(&state.engram_session_obligations),
        );
        schema_started = timings.start();
        current_sessions = Some(loaded?);
        Ok(())
    });
    timings.finish(BootStateLoadPhase::SchemaMetadata, schema_started);
    let persisted = persisted?;
    let (mut session_records, mut quarantined_session_ids, mut skipped_session_records) =
        match current_sessions {
            Some(loaded) => loaded,
            // Fresh stores have no image. Upgrades already checked mirrors
            // on the images inside the migration transactions.
            None => load_boot_sessions(&connection, path, timings, persisted.as_ref(), None)?,
        };
    let (delegation_records, quarantined_delegation_ids) = if defer_delegations {
        (Vec::new(), BTreeSet::new())
    } else {
        let _timing = timings.scoped(BootStateLoadPhase::Delegations);
        load_delegation_records_from_sqlite(&connection, path)?
    };
    let Some(mut persisted) = persisted else {
        return Ok((None, connection));
    };
    let adoption_timing = timings.scoped(BootStateLoadPhase::SessionAdoption);
    let project_ids = persisted
        .projects
        .iter()
        .map(|project| project.id.as_str())
        .collect::<HashSet<_>>();
    session_records.retain(|record| {
        let Some(project_id) = record.session.project_id.as_deref() else {
            return true;
        };
        if project_ids.contains(project_id) {
            return true;
        }
        skipped_session_records += 1;
        quarantined_session_ids.insert(record.session.id.clone());
        eprintln!(
            "persist> skipping session `{}` because it references unknown project `{project_id}`",
            record.session.id
        );
        false
    });
    if skipped_session_records > 0 {
        eprintln!(
            "persist> skipped {skipped_session_records} invalid session record(s) while loading `{}`",
            path.display()
        );
    }
    // Every delegation child that boot left resident is rechecked after later
    // persistence passes: a stored card may go, or its delegation may end,
    // without the child itself being written again.
    let resident_children = session_records
        .iter()
        .filter(|record| {
            record.session.parent_delegation_id.is_some() && !record.session.messages.is_empty()
        })
        .map(|record| record.session.id.clone())
        .collect::<Vec<_>>();
    // A cold child's transcript is not scanned to re-derive its cards, so a
    // card stored as terminal keeps that flag; it then leaves the index like
    // any terminal card, and holds no run back.
    let cold_children = session_records
        .iter()
        .filter(|record| {
            record.session.parent_delegation_id.is_some() && record.session.messages.is_empty()
        })
        .map(|record| record.session.id.as_str())
        .collect::<HashSet<_>>();
    let cold_terminal_cards = persisted
        .test_run_cards
        .iter()
        .filter(|(_, card)| card.terminal && cold_children.contains(card.session_id.as_str()))
        .map(|(run_id, _)| run_id.clone())
        .collect::<Vec<_>>();
    drop(cold_children);
    // The normalized `sessions` table is authoritative even when every row was
    // skipped. Falling back to the metadata blob here could resurrect stale or
    // structurally invalid sessions after the row-level isolation above.
    persisted.sessions = session_records;
    persisted.quarantined_persisted_session_ids = quarantined_session_ids;
    persisted.quarantined_persisted_delegation_ids = quarantined_delegation_ids;
    persisted.delegations = delegation_records;
    if defer_delegations {
        persisted.delegation_inventory = DelegationInventoryState::Loading {
            token: Uuid::new_v4().to_string(),
            source: delegation_inventory_file_identity(path)?,
            worker_started: false,
        };
    }
    drop(adoption_timing);
    let mut inner = persisted
        .into_inner_with_boot_timings(timings)
        .with_context(|| format!("failed to validate state from `{}`", path.display()))?;
    inner.cold_transcripts.enroll_candidates(resident_children);
    for run_id in cold_terminal_cards {
        if let Some(card) = inner.test_run_cards.get_mut(&run_id) {
            card.terminal = true;
        }
    }
    let started = timings.start();
    let bound = bind_loaded_federation(&mut inner, &connection, path);
    timings.finish(BootStateLoadPhase::FederationBind, started);
    bound?;
    Ok((Some(inner), connection))
}

fn load_boot_sessions(
    connection: &rusqlite::Connection,
    path: &FsPath,
    timings: &mut BootStateLoadTimings,
    persisted: Option<&PersistedState>,
    ledger: Option<&EngramSessionObligationLedger>,
) -> Result<(Vec<PersistedSessionRecord>, BTreeSet<String>, usize)> {
    // Delegation rows load after serving, so the links that let a finished
    // child start cold come from a prepass that decodes no records. Without
    // it every transcript loads as before.
    let cold_links = match DelegationLinkCut::load(connection) {
        Ok(links) => Some(links),
        Err(err) => {
            eprintln!(
                "persist> delegation link prepass failed for `{}`; loading every transcript tail: {err:#}",
                path.display()
            );
            None
        }
    };
    let card_owner_sessions = persisted
        .map(|persisted| sessions_with_live_test_run_cards(persisted.test_run_cards.values()))
        .unwrap_or_default();
    let cold = cold_links.as_ref().map(|links| ColdTranscriptBoot {
        links,
        card_owner_sessions: &card_owner_sessions,
    });
    let started = timings.start();
    let loaded_sessions = load_session_records_from_sqlite_with_skipped_and_timings(
        connection,
        path,
        timings,
        cold.as_ref(),
        ledger,
    );
    timings.finish(BootStateLoadPhase::Sessions, started);
    loaded_sessions
}

mod sqlite_transcript_read;
pub(crate) use sqlite_transcript_read::*;

#[cfg(test)]
thread_local! {
    static DELEGATION_STARTUP_PAYLOAD_WORK: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    // Exercise one expired own-writer admission without sleeping through the
    // production budget. The real FIFO admission still decides the result.
    pub(crate) static TEST_DELEGATION_INVENTORY_EXPIRE_ADMISSION: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn take_delegation_startup_payload_work() -> (usize, usize) {
    DELEGATION_STARTUP_PAYLOAD_WORK.with(|work| work.replace((0, 0)))
}

fn load_delegation_records_from_sqlite(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<(Vec<DelegationRecord>, BTreeSet<String>)> {
    let (records, quarantined, _) =
        load_delegation_records_with_fingerprint(connection, path, || false)?;
    Ok((records, quarantined))
}

impl AppState {
    /// Fences the final inventory validation and install with existing writer
    /// admission plus SQLite's cross-connection reservation. SQL stays off
    /// StateInner. Never wait for StateInner while holding either writer lock:
    /// synchronous persistence already acquires them in the other order.
    pub(crate) fn lock_delegation_inventory_publication<'state, 'sql, 'writer>(
        &'state self,
        connection: &'sql rusqlite::Connection,
        writer: &'writer SqliteStateWriterAdmission,
        version: i64,
        fingerprint: &str,
        source: &FederationImageFileIdentity,
        observe: &mut impl FnMut(&str),
    ) -> Result<(
        StateMutexGuard<'state, StateInner>,
        rusqlite::Transaction<'sql>,
        SqliteStateWriterGuard<'writer>,
    )> {
        let mut observed = false;
        loop {
            // The process's own writer can legitimately spend longer than a
            // SQLite busy budget on a large persist tick. Keep this owned
            // publication pending while that FIFO admission settles, without
            // holding StateInner or reserving SQLite.
            let started = std::time::Instant::now();
            let mut intervals = 0_u64;
            let admission = lock_sqlite_state_writer_with_wait(
                writer,
                |_| {
                    if self.host_is_shutting_down() {
                        return None;
                    }
                    let remaining = SQLITE_BUSY_TIMEOUT;
                    #[cfg(test)]
                    let remaining = if TEST_DELEGATION_INVENTORY_EXPIRE_ADMISSION
                        .with(|expire| expire.replace(false))
                    {
                        Duration::ZERO
                    } else {
                        remaining
                    };
                    Some(remaining)
                },
                || {
                    intervals = intervals.saturating_add(1);
                    if intervals.is_power_of_two() {
                        eprintln!(
                            "startup> phase=inventory_writer_wait intervals={intervals} elapsed_ms={}",
                            started.elapsed().as_millis()
                        );
                    }
                    observe("writer_admission_timed_out");
                },
            ).context("delegation inventory load interrupted by shutdown")?;
            // External SQL contention has its own unchanged bounded budget.
            // Neither own-writer admission nor a released StateInner wait
            // consumes time from that budget.
            connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
            let transaction = rusqlite::Transaction::new_unchecked(
                connection,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let current_version: i64 =
                transaction.query_row("PRAGMA data_version", [], |row| row.get(0))?;
            if version != current_version {
                anyhow::ensure!(
                    delegation_inventory_fingerprint(&transaction)? == fingerprint,
                    "delegation inventory changed while loading; refusing stale publication"
                );
            }
            if !observed {
                observed = true;
                observe("publication_reserved");
            }
            if let Some(inner) = self.inner.try_lock_now() {
                // Revalidate the pathname at the publication boundary as well
                // as the open connection's SQL generation. No SQL runs here.
                verify_delegation_inventory_source(connection, &self.persistence_path, source)?;
                observe("publication_state_acquired");
                return Ok((inner, transaction, admission));
            }
            drop(transaction);
            drop(admission);
            // Wait on the existing state mutex without reserving SQLite. This
            // is lock admission, not a retry of loading or recovery effects.
            drop(self.inner.lock().expect("state mutex poisoned"));
        }
    }
}

pub(crate) fn load_delegation_records_with_fingerprint(
    connection: &rusqlite::Connection,
    path: &FsPath,
    cancelled: impl Fn() -> bool,
) -> Result<(Vec<DelegationRecord>, BTreeSet<String>, String)> {
    let mut statement = connection
        .prepare("SELECT id, value_json FROM delegations ORDER BY rowid")
        .with_context(|| {
            format!(
                "failed to prepare delegation load from `{}`",
                path.display()
            )
        })?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .with_context(|| {
            format!(
                "failed to query persisted delegations from `{}`",
                path.display()
            )
        })?;
    let mut records = Vec::new();
    let mut quarantined_ids = BTreeSet::new();
    let mut skipped = 0_usize;
    let mut fingerprint = sha2::Sha256::new();
    for row in rows {
        anyhow::ensure!(
            !cancelled(),
            "delegation inventory load interrupted by shutdown"
        );
        // A row conversion/iteration failure cannot identify a complete set of
        // records or quarantine IDs. Refuse rather than certify an omission.
        let (delegation_id, encoded) = row.with_context(|| {
            format!(
                "failed to read complete delegation inventory from `{}`",
                path.display()
            )
        })?;
        delegation_inventory_hash_row(&mut fingerprint, &delegation_id, &encoded);
        #[cfg(test)]
        DELEGATION_STARTUP_PAYLOAD_WORK.with(|work| {
            let (rows, bytes) = work.get();
            work.set((rows + 1, bytes + encoded.len()));
        });
        match serde_json::from_str::<DelegationRecord>(&encoded) {
            Ok(record) if record.id == delegation_id => records.push(record),
            Ok(record) => {
                skipped += 1;
                quarantined_ids.insert(delegation_id.clone());
                eprintln!(
                    "persist> skipping invalid delegation `{delegation_id}` because its embedded id is `{}`",
                    record.id
                );
            }
            Err(err) => {
                skipped += 1;
                quarantined_ids.insert(delegation_id.clone());
                eprintln!(
                    "persist> skipping invalid delegation `{delegation_id}` from `{}`: {err:#}",
                    path.display(),
                );
            }
        }
    }
    if skipped > 0 {
        eprintln!(
            "persist> skipped {skipped} invalid delegation record(s) while loading `{}`",
            path.display()
        );
    }
    Ok((
        records,
        quarantined_ids,
        format!("{:x}", fingerprint.finalize()),
    ))
}

mod sqlite_transcript_write;
pub(crate) use sqlite_transcript_write::*;

fn remove_missing_persisted_delegations(
    tx: &rusqlite::Transaction<'_>,
    retained_delegation_ids: &HashSet<&str>,
    quarantined_delegation_ids: &BTreeSet<String>,
) -> Result<()> {
    let stored_delegation_ids = {
        let mut statement = tx
            .prepare("SELECT id FROM delegations")
            .context("failed to prepare stored-delegation replacement")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .context("failed to query stored delegations for replacement")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to read stored delegations for replacement")?
    };
    for delegation_id in stored_delegation_ids {
        if retained_delegation_ids.contains(delegation_id.as_str())
            || quarantined_delegation_ids.contains(&delegation_id)
        {
            continue;
        }
        tx.execute(
            "DELETE FROM delegations WHERE id = ?1",
            rusqlite::params![delegation_id],
        )
        .context("failed to remove stale persisted delegation")?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn persist_persisted_state_to_sqlite(
    path: &FsPath,
    persisted: &PersistedState,
) -> Result<u64> {
    let metadata = persisted.metadata_only();
    persist_state_parts_to_sqlite(
        path,
        &metadata,
        &persisted.sessions,
        matches!(
            persisted.delegation_inventory,
            DelegationInventoryState::Ready
        ),
        &persisted.quarantined_persisted_session_ids,
        &persisted.delegations,
        matches!(
            persisted.delegation_inventory,
            DelegationInventoryState::Ready
        ),
        &persisted.quarantined_persisted_delegation_ids,
    )
}

pub(crate) fn persist_created_session(
    path: &FsPath,
    inner: &StateInner,
    _record: &SessionRecord,
) -> Result<Vec<PersistSessionRejection>> {
    persist_locked_state_to_sqlite_report(path, inner).map(|(_, rejected)| rejected)
}

// The caller holds StateInner throughout this operation. Admit this writer
// before capturing its predecessor: an earlier background commit can publish
// that predecessor while we wait, without needing to acquire StateInner.
#[cfg(test)]
pub(crate) fn persist_locked_state_to_sqlite(path: &FsPath, inner: &StateInner) -> Result<u64> {
    persist_locked_state_to_sqlite_report(path, inner).map(|(generation, _)| generation)
}

pub(crate) fn persist_locked_state_to_sqlite_report(
    path: &FsPath,
    inner: &StateInner,
) -> Result<(u64, Vec<PersistSessionRejection>)> {
    if let Some(parent) = path.parent() {
        create_local_state_directory(parent)?;
    }
    let mut connection = open_sqlite_state_connection_unconfigured(path)?;
    let initialized = ensure_sqlite_state_schema_for_path_with_initialization(&connection, path)?;
    let writer = sqlite_state_write_lock(path);
    let guard = lock_sqlite_state_writer(&writer);
    if initialized
        && inner
            .metadata_predecessor
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
    {
        let generation = metadata_unit_generation(&connection)?;
        if generation != 1 {
            bail!("fresh metadata predecessor changed before source capture");
        }
        // This source is still held, and no snapshot has been made here yet.
        // Never apply this adoption to an already captured delta.
        inner
            .metadata_predecessor
            .store(generation, std::sync::atomic::Ordering::Release);
    }
    let persisted = PersistedState::from_inner(inner);
    let metadata = persisted.metadata_only();
    persist_state_parts_via_connection(
        &mut connection,
        path,
        &metadata,
        &persisted.sessions,
        inner.delegation_inventory_complete(),
        &persisted.quarantined_persisted_session_ids,
        &persisted.delegations,
        inner.delegation_inventory_complete(),
        &persisted.quarantined_persisted_delegation_ids,
        guard,
        true,
    )
}

#[cfg(test)]
fn persist_state_parts_to_sqlite(
    path: &FsPath,
    metadata: &PersistedState,
    sessions: &[PersistedSessionRecord],
    replace_sessions: bool,
    quarantined_session_ids: &BTreeSet<String>,
    delegations: &[DelegationRecord],
    replace_delegations: bool,
    quarantined_delegation_ids: &BTreeSet<String>,
) -> Result<u64> {
    if let Some(parent) = path.parent() {
        create_local_state_directory(parent)?;
    }

    let mut connection = open_sqlite_state_connection_unconfigured(path)?;
    ensure_sqlite_state_schema_for_path(&connection, path)?;
    let writer = sqlite_state_write_lock(path);
    let guard = lock_sqlite_state_writer(&writer);
    persist_state_parts_via_connection(
        &mut connection,
        path,
        metadata,
        sessions,
        replace_sessions,
        quarantined_session_ids,
        delegations,
        replace_delegations,
        quarantined_delegation_ids,
        guard,
        false,
    )
    .map(|(generation, _)| generation)
}

/// Applies one persist transaction to an already-open SQLite connection.
///
/// Requires successful path-aware schema setup: validate before maintenance,
/// enable foreign keys, and harden newly created sidecars before writes. The
/// background persist thread reuses that validated connection; its hot path
/// does not reopen or repeat schema validation and maintenance on every commit.
fn persist_state_parts_via_connection(
    connection: &mut rusqlite::Connection,
    path: &FsPath,
    metadata: &PersistedState,
    sessions: &[PersistedSessionRecord],
    replace_sessions: bool,
    quarantined_session_ids: &BTreeSet<String>,
    delegations: &[DelegationRecord],
    replace_delegations: bool,
    quarantined_delegation_ids: &BTreeSet<String>,
    write_guard: SqliteStateWriterGuard<'_>,
    adopt_locked_source: bool,
) -> Result<(u64, Vec<PersistSessionRejection>)> {
    let (metadata_units, metadata_patches) = project_metadata_units_with_patches(metadata)?;
    let mut rejected_sessions = Vec::new();
    let (serialized_sessions, any_visible_mirror) =
        serialize_persisted_sessions_with_isolation(sessions, &mut rejected_sessions);
    let serialized_delegations = delegations
        .iter()
        .map(|delegation| {
            serde_json::to_string(delegation)
                .context("failed to serialize persisted delegation")
                .map(|json| (delegation.id.as_str(), json))
        })
        .collect::<Result<Vec<_>>>()?;
    let tx = connection.transaction().with_context(|| {
        format!(
            "failed to start SQLite transaction for `{}`",
            path.display()
        )
    })?;
    write_federation_host_generation(&tx, metadata)?;
    let PersistMetadataWriteResult {
        cache: mut committed_metadata,
        committed_obligation_units,
    } = write_metadata_units_with_patches(
        &tx,
        metadata_units,
        Some(&metadata_patches),
        None,
        &serialized_sessions,
        Some(&metadata.metadata_capture),
        true,
        false,
    )?;
    if replace_sessions {
        // Retain every session from the snapshot, including any session whose
        // current in-memory value failed validation. Such a session is skipped
        // above so its last known-good SQLite row remains recoverable.
        let retained_session_ids = sessions
            .iter()
            .map(|session| session.session.id.as_str())
            .collect::<HashSet<_>>();
        remove_missing_persisted_sessions(&tx, &retained_session_ids, quarantined_session_ids)
            .with_context(|| format!("failed to replace sessions in `{}`", path.display()))?;
    }
    let mut committed_session_ids: Option<Vec<&str>> = if rejected_sessions.is_empty() {
        None
    } else {
        #[cfg(test)]
        sqlite_obligations::record_test_checkpoint_write_cut_stat(|stats| {
            stats.committed_id_collections += 1;
        });
        Some(Vec::with_capacity(serialized_sessions.len()))
    };
    for (index, session) in serialized_sessions.iter().enumerate() {
        let rejected =
            write_serialized_persisted_session_isolated(&tx, session).with_context(|| {
                format!("failed to write persisted session to `{}`", path.display())
            })?;
        if let Some(rejected) = rejected {
            rejected_sessions.push(rejected);
            if committed_session_ids.is_none() {
                #[cfg(test)]
                sqlite_obligations::record_test_checkpoint_write_cut_stat(|stats| {
                    stats.committed_id_collections += 1;
                });
                let mut ids = Vec::with_capacity(serialized_sessions.len().saturating_sub(1));
                ids.extend(
                    serialized_sessions[..index]
                        .iter()
                        .map(|committed| committed.session_id.as_str()),
                );
                committed_session_ids = Some(ids);
            }
        } else if let Some(ids) = &mut committed_session_ids {
            ids.push(session.session_id.as_str());
        }
    }
    if replace_delegations {
        let retained_delegation_ids = serialized_delegations
            .iter()
            .map(|(delegation_id, _)| *delegation_id)
            .collect::<HashSet<_>>();
        remove_missing_persisted_delegations(
            &tx,
            &retained_delegation_ids,
            quarantined_delegation_ids,
        )
        .with_context(|| format!("failed to replace delegations in `{}`", path.display()))?;
    }
    for (delegation_id, delegation_json) in serialized_delegations {
        tx.execute(
            "INSERT INTO delegations(id, value_json) VALUES(?1, ?2)
             ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
            rusqlite::params![delegation_id, delegation_json],
        )
        .with_context(|| {
            format!(
                "failed to write persisted delegation `{}` to `{}`",
                delegation_id,
                path.display()
            )
        })?;
    }
    let checkpoint_writes = match &committed_session_ids {
        Some(ids) => sqlite_obligations::CheckpointWriteCutWrites::CommittedIds(ids),
        None => sqlite_obligations::CheckpointWriteCutWrites::AllCommitted { any_visible_mirror },
    };
    sqlite_obligations::validate_sqlite_checkpoint_write_cut_with_writes(
        &tx,
        &mut committed_metadata,
        &serialized_sessions,
        checkpoint_writes,
    )
    .context("refusing incoherent checkpoint persistence cut")?;
    tx.commit()
        .with_context(|| format!("failed to commit persisted state to `{}`", path.display()))
        .map_err(PersistCommitUnverified::annotate)?;
    metadata
        .metadata_capture
        .committed(committed_metadata.generation, committed_obligation_units);
    if adopt_locked_source {
        // Publish while writer admission is still held, even if the following
        // integrity checks fail. The receipt still fails; only a fresh coherent
        // source capture can follow this committed transaction.
        metadata.metadata_capture.adopt_own_committed(metadata);
    }
    persist_observe_metadata_commit();
    drop(write_guard);
    // Keep post-commit redirection and owner-only permission verification
    // fatal. The chmod helper itself honors
    // TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS when the operator explicitly
    // accepts insecure state-file modes.
    verify_persist_commit_integrity(path).map_err(PersistCommitUnverified::annotate)?;
    Ok((committed_metadata.generation, rejected_sessions))
}

/// Body identities at absolute transcript positions after a verified COMMIT.
/// Weak references pin allocations against address reuse without owning bodies;
/// an evicted prefix can therefore release both payloads and cached identities.
pub(crate) struct PersistTranscriptBaseline {
    pub(crate) start: usize,
    pub(crate) identities: Vec<std::sync::Weak<Message>>,
    pub(crate) transcript_valid: bool,
    // Highest verified own-row cut for this incarnation. Body invalidation
    // cannot revoke a completed write; rejected/failed writes never advance it.
    pub(crate) row_stamp: Option<PersistSessionWriteStamp>,
}

/// Verified committed federation state cached on the persistent writer
/// connection. Reused only when `PRAGMA data_version`, `PRAGMA schema_version`,
/// `total_changes()`, and `metadata_units_generation` all match the last
/// verified commit on this exact connection, and both `federation` and
/// `preferences.federation` are identical to the committed image.
pub(crate) struct PersistFederationCache {
    pub(crate) data_version: i64,
    pub(crate) schema_version: i64,
    pub(crate) total_changes: u64,
    pub(crate) metadata_generation: u64,
    pub(crate) federation: FederationState,
    pub(crate) preferences_federation: FederationSettings,
}

/// Thread-local SQLite connection cache for the background persist thread.
///
/// Every queued persist previously opened a fresh SQLite connection and
/// re-ran `ensure_sqlite_state_schema`. The persist thread writes many times
/// during an active session, so amortizing that cost to one open-and-validate per
/// thread lifetime removes the biggest per-persist overhead.
///
/// Production seeds this cache from the connection validated during process
/// startup. Reopens after invalidation assume the same store path (including a
/// path observed as absent at boot) was startup-validated by this process; they
/// deliberately repeat only bounded write-path schema setup.
/// `AppState::new_with_paths` captures that path once for the persist worker and
/// reuses it for every queued write; production does not switch stores at
/// runtime. The cache's path-change support alone does not establish startup
/// validation for a different store.
pub(crate) struct SqlitePersistConnectionCache {
    pub(crate) path: Option<PathBuf>,
    pub(crate) connection: Option<rusqlite::Connection>,
    pub(crate) metadata_units: Option<PersistMetadataUnitCache>,
    // Adopted only after COMMIT and post-commit integrity verification.
    pub(crate) federation: Option<PersistFederationCache>,
    // Adopted only after COMMIT and post-commit integrity verification.
    pub(crate) transcripts: HashMap<String, PersistTranscriptBaseline>,
    // Same-connection data_version sampled inside that committed transaction.
    // Any different predecessor invalidates all sparse transcript assumptions.
    pub(crate) transcript_data_version: Option<i64>,
}

impl SqlitePersistConnectionCache {
    pub(crate) fn new() -> Self {
        Self {
            path: None,
            connection: None,
            metadata_units: None,
            federation: None,
            transcripts: HashMap::new(),
            transcript_data_version: None,
        }
    }

    /// Seeds the cache with the connection that already loaded and validated
    /// startup state. Ownership moves into the persistence thread without a
    /// zero-connection interval, so SQLite never performs last-close sidecar
    /// cleanup on the startup thread.
    pub(crate) fn from_validated_connection(
        validated: Option<(PathBuf, rusqlite::Connection)>,
    ) -> Self {
        match validated {
            Some((path, connection)) => Self {
                path: Some(path),
                connection: Some(connection),
                metadata_units: None,
                federation: None,
                transcripts: HashMap::new(),
                transcript_data_version: None,
            },
            None => Self::new(),
        }
    }

    /// Returns a mutable reference to a SQLite connection opened for
    /// `path`, reusing the cached connection when the path matches.
    /// Runs bounded schema validation only when a fresh connection is opened;
    /// startup-only metadata and legacy-authority validation is a precondition
    /// already established for this path by the current process boot.
    pub(crate) fn connection_for(&mut self, path: &FsPath) -> Result<&mut rusqlite::Connection> {
        let same_store = self.path.as_deref() == Some(path);
        let matches_cache = same_store && self.connection.is_some();
        if !matches_cache {
            // Path changed (or first open): open+validate the replacement
            // first so a transient failure does not speculatively discard a
            // still-working cached connection.
            if let Some(parent) = path.parent() {
                create_local_state_directory(parent)?;
            }
            let connection = open_sqlite_state_connection_unconfigured(path)?;
            ensure_sqlite_state_schema_for_path(&connection, path)?;
            // Path-aware setup already hardened the files created by WAL and
            // maintenance. Cached reuse hardens them again after each commit.
            self.path = Some(path.to_path_buf());
            self.connection = Some(connection);
            self.metadata_units = None;
            self.federation = None;
            if same_store {
                self.invalidate_transcript_bodies();
            } else {
                self.transcripts.clear();
            }
            self.transcript_data_version = None;
        }
        Ok(self
            .connection
            .as_mut()
            .expect("connection was just cached for the requested path"))
    }

    // Called after live-tail trimming and dropping the captured delta, with
    // no StateInner guard. Drop dead weak prefixes too, so an imported large
    // transcript does not leave its old identity/control-block window cached.
    pub(crate) fn release_evicted_transcript_prefixes(&mut self, persisted_ids: &[String]) {
        for id in persisted_ids {
            let Some(baseline) = self.transcripts.get_mut(id) else {
                continue;
            };
            let expired = baseline
                .identities
                .iter()
                .take_while(|body| body.strong_count() == 0)
                .count();
            if expired != 0 {
                drop(baseline.identities.drain(..expired));
                baseline.identities.shrink_to_fit();
                baseline.start += expired;
            }
        }
    }

    /// Drops the cached connection so the next `connection_for` call
    /// reopens fresh and repeats bounded validate-before-mutate schema setup
    /// and both permission passes (not the startup-only authority scan).
    ///
    /// Invoked when a persist operation fails. The cached connection
    /// may be in a poisoned or transaction-stuck state
    /// (`SQLITE_BUSY`, `SQLITE_CORRUPT`, the backing file unlinked
    /// by a manual reset, a Windows-side handle glitch after an OS
    /// sleep, etc.). Without invalidation every subsequent tick
    /// would reuse the broken handle and log the same error
    /// forever — a "permanent persist broken" state that a backend
    /// restart would otherwise repair. The next tick pays the cost
    /// of one open-plus-schema-ensure; the happy path still reuses
    /// one connection per process lifetime.
    pub(crate) fn invalidate(&mut self) {
        self.connection = None;
        self.metadata_units = None;
        self.federation = None;
        self.invalidate_transcript_bodies();
        self.transcript_data_version = None;
    }

    fn invalidate_transcript_bodies(&mut self) {
        for row in self.transcripts.values_mut() {
            row.transcript_valid = false;
            row.identities.clear();
            row.start = 0;
        }
        // A sparse predecessor is disposable. A verified own-row commit is
        // a historical fact, so the same-store cache keeps its stamp for a
        // fence that arrives after the write. Path switches and row removal
        // still discard the whole entry.
    }
}

/// Applies a `PersistDelta` — metadata upsert, targeted session
/// row `INSERT OR UPDATE`s and `DELETE`s, and targeted delegation row
/// `INSERT OR UPDATE`s and `DELETE`s via the shared connection cache.
///
/// This is the sole production write path. It writes only the rows in
/// `delta.changed_sessions` / `delta.changed_delegations` and removes only
/// `delta.removed_session_ids` / `delta.removed_delegation_ids`; unchanged rows
/// are left untouched so a mutation on one record no longer rewrites every
/// other row every commit.
/// See `state/persist_delta.rs::PersistDelta` and
/// `StateInner::collect_persist_delta` for the authoritative description of
/// how the delta is assembled.
///
/// Error-driven invalidation: on ANY error returned from
/// [`persist_delta_via_cache_inner`] the cached connection is
/// dropped via [`SqlitePersistConnectionCache::invalidate`]
/// before the error propagates. The next persist tick reopens
/// fresh and re-runs `ensure_sqlite_state_schema`. Without this,
/// a connection poisoned by `SQLITE_BUSY` / `SQLITE_CORRUPT` /
/// an unlinked backing file / a Windows handle glitch would be
/// reused tick after tick, logging the same error forever — a
/// permanent persist-broken state that a backend restart would
/// otherwise repair.
///
/// Invalidation is deliberately wide: it fires on transaction-
/// path errors (`transaction()` / `execute` / `commit`) AND on
/// pre-connection failures in the inner helper (metadata JSON
/// serialization, the `fs::create_dir_all` inside
/// `connection_for`, or the open+schema-ensure itself). The
/// reopen cost is bounded — a single open + `ensure_sqlite_state_schema`
/// on the next tick — and the stuck-handle case we actually
/// care about is covered. Narrowing the window to only the
/// transaction calls would require splitting the inner helper
/// into "pre-connection / transaction / post-connection" phases
/// with extra plumbing; not worth it for this severity.
///
/// Test-only: production writes go through `persist_delta_via_cache_timed`.
#[cfg(test)]
pub(crate) fn persist_delta_via_cache(
    cache: &mut SqlitePersistConnectionCache,
    path: &FsPath,
    delta: &PersistDelta,
) -> Result<Vec<String>> {
    persist_delta_via_cache_timed(cache, path, delta, &mut PersistTickTimings::default())
}

/// `persist_delta_via_cache`, also recording how long each write phase took.
pub(crate) fn persist_delta_via_cache_timed(
    cache: &mut SqlitePersistConnectionCache,
    path: &FsPath,
    delta: &PersistDelta,
    timings: &mut PersistTickTimings,
) -> Result<Vec<String>> {
    let result = persist_delta_via_cache_inner(cache, path, delta, timings);
    if result.is_err() {
        cache.invalidate();
    }
    result
}

/// A different connection committed after transcript preparation. The write
/// must be retried from a fresh baseline without resolving its content fences.
#[derive(Debug)]
pub(crate) struct PersistTranscriptPredecessorChanged;

impl std::fmt::Display for PersistTranscriptPredecessorChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("transcript predecessor changed while preparing persistence")
    }
}

impl std::error::Error for PersistTranscriptPredecessorChanged {}

/// A well-formed checkpoint mirror on its own owner's row disagrees with the
/// ledger entry the same cut selects. In the delta writer this is the bounded
/// collector deferring that owner row while the cut still carried its changed
/// ledger entry: nothing is committed, the watermark stays where it was, and a
/// later collection is coherent, so, like a changed transcript predecessor,
/// the write is retried without resolving its content fences
/// (`persist/fence.rs`). The full-snapshot writer shares the validator and so
/// reports the same type, but it holds no fences and treats it as any other
/// refusal. Malformed, noncanonical or misowned mirrors, and every other
/// validation failure, stay ordinary errors.
#[derive(Debug)]
pub(crate) struct PersistCheckpointMirrorLedgerMismatch;

impl std::fmt::Display for PersistCheckpointMirrorLedgerMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("existing checkpoint mirror disagrees with its selected ledger entry")
    }
}

impl std::error::Error for PersistCheckpointMirrorLedgerMismatch {}

fn persist_delta_via_cache_inner(
    cache: &mut SqlitePersistConnectionCache,
    path: &FsPath,
    delta: &PersistDelta,
    timings: &mut PersistTickTimings,
) -> Result<Vec<String>> {
    // Every phase records its elapsed time before its result is checked, so a
    // failed tick still accounts for the time it spent.
    persist_observe_phase("serialize");
    let serialize_started = std::time::Instant::now();
    let predecessor_version = if cache.path.as_deref() == Some(path) {
        cache
            .connection
            .as_ref()
            .map(|connection| {
                connection.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            })
            .transpose()?
    } else {
        None
    };
    if predecessor_version != cache.transcript_data_version {
        cache.invalidate_transcript_bodies();
    }
    let used_baseline = cache.path.as_deref() == Some(path)
        && cache.transcripts.values().any(|row| row.transcript_valid);
    let mut rejected_sessions = Vec::new();
    let serialized = (|| -> Result<_> {
        let (metadata_units, metadata_patches) =
            project_metadata_units_with_patches(&delta.metadata)?;
        // A baseline belongs to the exact cached store connection. A reopen
        // or path switch must send the complete captured coverage again.
        let baseline = (cache.path.as_deref() == Some(path)).then_some(&cache.transcripts);
        let mut any_visible_mirror = false;
        let serialized_sessions = delta
            .changed_sessions
            .iter()
            .filter_map(|record| {
                let previous = baseline
                    .and_then(|rows| rows.get(&record.session.id))
                    .filter(|row| row.transcript_valid);
                match serialize_persisted_session_since(record, previous) {
                    Ok(row) => {
                        any_visible_mirror |= row.checkpoint_mirror.is_some();
                        Some(row)
                    }
                    Err(error) => {
                        rejected_sessions
                            .push(PersistSessionRejection::new(&record.session.id, &error));
                        eprintln!(
                            "persist> preserving invalid session `{}`: {error:#}",
                            record.session.id
                        );
                        None
                    }
                }
            })
            .collect::<Vec<_>>();
        let serialized_delegations = delta
            .changed_delegations
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|delegation| {
                serde_json::to_string(delegation)
                    .context("failed to serialize persisted delegation")
                    .map(|json| (delegation.id.as_str(), json))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((
            metadata_units,
            metadata_patches,
            serialized_sessions,
            any_visible_mirror,
            serialized_delegations,
        ))
    })();
    timings.serialize = serialize_started.elapsed();
    let (
        metadata_units,
        metadata_patches,
        serialized_sessions,
        any_visible_mirror,
        serialized_delegations,
    ) = serialized?;
    persist_observe_payload("", &serialized_sessions, &serialized_delegations);
    let mut persisted_session_ids = Vec::new();
    // Opening covers a reopen after an invalidated cache (schema setup and
    // hardening, under the same writer lock) and the redirection check.
    persist_observe_phase("open");
    let open_started = std::time::Instant::now();
    let reused_connection = cache.path.as_deref() == Some(path) && cache.connection.is_some();
    let connected = cache.connection_for(path);
    let connection_elapsed = open_started.elapsed();
    persist_observe(|observer| {
        observer.update(|tick| {
            tick.phases.open_connection_us = Some(persist_observed_us(connection_elapsed));
            tick.phases.open_reused_connection = Some(reused_connection);
        })
    });
    let opened = connected.and_then(|connection| {
        // Keep state-path redirection failures fatal on cached writes too.
        // Directory chmod hardening runs when the cached connection is opened;
        // the hot path intentionally repeats only symlink/reparse checks
        // before each transaction so path swaps are caught without chmoding
        // the state directory every tick.
        let checks_started = std::time::Instant::now();
        let checked = reject_existing_sqlite_state_path_redirection(path);
        let checks_elapsed = checks_started.elapsed();
        persist_observe(|observer| {
            observer.update(|tick| {
                tick.phases.open_path_checks_us = Some(persist_observed_us(checks_elapsed));
            })
        });
        checked.map(|()| connection)
    });
    timings.open = open_started.elapsed();
    let _ = opened?;
    let previous_metadata_units = cache.metadata_units.take();
    let previous_federation = cache.federation.take();
    let connection = cache.connection_for(path)?;
    let write_lock = sqlite_state_write_lock(path);
    persist_observe_phase("writer_ticket");
    let ticket_started = std::time::Instant::now();
    let write_guard = lock_sqlite_state_writer(&write_lock);
    timings.ticket_wait = ticket_started.elapsed();
    let (
        mut committed_metadata,
        committed_obligation_units,
        federation_cache_hit,
        checked_federation,
        committed_transcript_version,
        committed_schema_version,
        committed_total_changes,
    ) = observe_sqlite_tick_on_connection(connection, |mut connection| {
        persist_observe_phase("statements");
        let statements_started = std::time::Instant::now();
        let written = {
            let _statements_scope = persist_statement_group_scope(PersistStatementGroup::Other);
            let transaction = connection.transaction();
            observer::persist_observe_attempt(
                observer::PersistOperation::Begin,
                match &transaction {
                    Ok(_) => observer::PersistAttempt::Succeeded,
                    Err(error) => observer::PersistAttempt::failed_sqlite(Some(error)),
                },
            );
            transaction
                .with_context(|| {
                    format!(
                        "failed to start SQLite transaction for `{}`",
                        path.display()
                    )
                })
                .and_then(|tx| {
                    // Another connection may commit after preparation. Never apply a
                    // sparse list against that different predecessor; invalidate and
                    // let the normal retry submit complete captured coverage.
                    let tx_metadata_generation = metadata_unit_generation(&tx)?;
                    let tx_data_version =
                        tx.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
                    if used_baseline && Some(tx_data_version) != predecessor_version {
                        return Err(PersistTranscriptPredecessorChanged.into());
                    }
                    let tx_schema_version =
                        tx.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0))?;
                    let tx_total_changes = tx.total_changes();
                    let metadata_version = PersistFenceMetadataVersion {
                        data_version: tx_data_version,
                        schema_version: tx_schema_version,
                        total_changes: tx_total_changes,
                    };
                    let reload_metadata = previous_metadata_units.as_ref().is_none_or(|cached| {
                        cached.generation != tx_metadata_generation
                            || cached.fence_metadata_version.as_ref() != Some(&metadata_version)
                    });
                    let previous_metadata_units = previous_metadata_units.map(|cached| {
                        if reload_metadata {
                            PersistMetadataWriteCache::Revalidate(cached)
                        } else {
                            PersistMetadataWriteCache::Current(cached)
                        }
                    });
                    let federation_omitted =
                        delta.metadata.metadata_collection_is_omitted("federation");
                    let preferences_omitted =
                        delta.metadata.metadata_collection_is_omitted("preferences");
                    let federation_cache_version_matches =
                        previous_federation.as_ref().is_some_and(|cached| {
                            cached.data_version == tx_data_version
                                && cached.schema_version == tx_schema_version
                                && cached.total_changes == tx_total_changes
                                && cached.metadata_generation == tx_metadata_generation
                        });
                    let capture_predecessor_matches = delta
                        .metadata
                        .metadata_capture
                        .verify(tx_metadata_generation)
                        .is_ok();
                    let federation_cache_hit = federation_cache_version_matches
                        && (!(federation_omitted || preferences_omitted)
                            || capture_predecessor_matches)
                        && previous_federation.as_ref().is_some_and(|cached| {
                            (federation_omitted || cached.federation == *delta.metadata.federation)
                                && (preferences_omitted
                                    || cached.preferences_federation
                                        == delta.metadata.preferences.federation)
                        });
                    let checked_federation = if federation_cache_hit {
                        #[cfg(test)]
                        record_test_metadata_write_stat(|stats| stats.federation_cache_hits += 1);
                        None
                    } else {
                        #[cfg(test)]
                        record_test_metadata_write_stat(|stats| stats.federation_full_checks += 1);
                        if !federation_omitted && !preferences_omitted {
                            write_federation_host_generation(&tx, &delta.metadata)?;
                            Some((
                                (*delta.metadata.federation).clone(),
                                delta.metadata.preferences.federation.clone(),
                            ))
                        } else {
                            delta
                                .metadata
                                .metadata_capture
                                .verify(tx_metadata_generation)?;
                            let effective_federation = if federation_omitted {
                                if federation_cache_version_matches {
                                    previous_federation
                                        .as_ref()
                                        .expect("version-matched federation cache must exist")
                                        .federation
                                        .clone()
                                } else {
                                    let stored =
                                        read_persisted_metadata_fields(&tx, &["federation"])?
                                            .and_then(|mut fields| fields.remove("federation"));
                                    match stored {
                                        Some(value) => serde_json::from_value(value)?,
                                        None if federation_meta_version(&tx)? == 0 => {
                                            FederationState::default()
                                        }
                                        None => {
                                            return Err(anyhow!(
                                                "missing committed federation image"
                                            ));
                                        }
                                    }
                                }
                            } else {
                                (*delta.metadata.federation).clone()
                            };
                            let effective_preferences_federation = if preferences_omitted {
                                if federation_cache_version_matches {
                                    previous_federation
                                        .as_ref()
                                        .expect("version-matched federation cache must exist")
                                        .preferences_federation
                                        .clone()
                                } else {
                                    let stored =
                                        read_persisted_metadata_fields(&tx, &["preferences"])?
                                            .and_then(|mut fields| fields.remove("preferences"))
                                            .and_then(|mut prefs| {
                                                prefs
                                                    .as_object_mut()
                                                    .and_then(|o| o.remove("federation"))
                                            });
                                    match stored {
                                        Some(value) => serde_json::from_value(value)?,
                                        None => FederationSettings::default(),
                                    }
                                }
                            } else {
                                delta.metadata.preferences.federation.clone()
                            };
                            write_federation_host_generation_values(
                                &tx,
                                &effective_federation,
                                &effective_preferences_federation,
                            )?;
                            Some((effective_federation, effective_preferences_federation))
                        }
                    };
                    let (mut committed_metadata, committed_obligation_units) = {
                        let _group =
                            persist_statement_group_scope(PersistStatementGroup::MetadataUnits);
                        let PersistMetadataWriteResult {
                            cache: committed_metadata,
                            committed_obligation_units,
                        } = write_metadata_units_with_patches(
                            &tx,
                            metadata_units,
                            Some(&metadata_patches),
                            previous_metadata_units,
                            &serialized_sessions,
                            Some(&delta.metadata.metadata_capture),
                            !delta.changed_sessions.is_empty()
                                || !delta.removed_session_ids.is_empty()
                                || delta
                                    .changed_delegations
                                    .as_ref()
                                    .is_some_and(|rows| !rows.is_empty())
                                || !delta.removed_delegation_ids.is_empty(),
                            reload_metadata,
                        )?;
                        (committed_metadata, committed_obligation_units)
                    };
                    persisted_session_ids = write_persist_delta_statements(
                        &tx,
                        path,
                        delta,
                        &serialized_sessions,
                        serialized_delegations,
                        &mut rejected_sessions,
                    )?;
                    let committed_id_refs;
                    let checkpoint_writes = if rejected_sessions.is_empty() {
                        sqlite_obligations::CheckpointWriteCutWrites::AllCommitted {
                            any_visible_mirror,
                        }
                    } else {
                        #[cfg(test)]
                        sqlite_obligations::record_test_checkpoint_write_cut_stat(|stats| {
                            stats.committed_id_collections += 1;
                        });
                        committed_id_refs = persisted_session_ids
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>();
                        sqlite_obligations::CheckpointWriteCutWrites::CommittedIds(
                            &committed_id_refs,
                        )
                    };
                    sqlite_obligations::validate_sqlite_checkpoint_write_cut_with_writes(
                        &tx,
                        &mut committed_metadata,
                        &serialized_sessions,
                        checkpoint_writes,
                    )
                    .context("refusing incoherent checkpoint persistence cut")?;
                    Ok((
                        tx,
                        committed_metadata,
                        committed_obligation_units,
                        federation_cache_hit,
                        checked_federation,
                    ))
                })
        };
        timings.statements = statements_started.elapsed();
        let (
            tx,
            committed_metadata,
            committed_obligation_units,
            federation_cache_hit,
            checked_federation,
        ) = written?;
        persist_observe_phase("commit");
        let commit_started = std::time::Instant::now();
        // Anchor the body snapshot while this transaction still owns SQLite's
        // write lock. Sampling after COMMIT could adopt an intervening external
        // writer's version alongside our older immutable bodies. Our own commit
        // does not change PRAGMA data_version on this connection.
        let committed_transcript_version =
            tx.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
        let committed_schema_version =
            tx.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0))?;
        let committed_total_changes = tx.total_changes();
        let committed = persist_commit_transaction_observed(tx)
            .with_context(|| format!("failed to commit persisted state to `{}`", path.display()));
        timings.commit = commit_started.elapsed();
        committed?;
        Ok::<_, anyhow::Error>((
            committed_metadata,
            committed_obligation_units,
            federation_cache_hit,
            checked_federation,
            committed_transcript_version,
            committed_schema_version,
            committed_total_changes,
        ))
    })?;
    #[cfg(test)]
    if let Some(hook) = PERSIST_MESSAGE_COMMIT_HOOK.with(|slot| slot.take()) {
        hook();
    }
    delta
        .metadata
        .metadata_capture
        .committed(committed_metadata.generation, committed_obligation_units);
    persist_observe_metadata_commit();
    // This source produced the committed transaction. Cache and fence success
    // still wait for integrity verification; failure requires a fresh capture.
    delta
        .metadata
        .metadata_capture
        .adopt(committed_metadata.generation, &delta.metadata);
    drop(write_guard);
    // Keep post-commit redirection and owner-only permission verification
    // fatal. The chmod helper itself honors
    // TERMAL_ALLOW_INSECURE_STATE_PERMISSIONS when the operator explicitly
    // accepts insecure state-file modes.
    persist_observe_phase("post_commit");
    let post_commit_started = std::time::Instant::now();
    let verified = verify_persist_commit_integrity(path);
    timings.post_commit = post_commit_started.elapsed();
    verified?;
    let committed_metadata_generation = committed_metadata.generation;
    committed_metadata.changed_checkpoint_owners.clear();
    committed_metadata.fence_metadata_version = Some(PersistFenceMetadataVersion {
        data_version: committed_transcript_version,
        schema_version: committed_schema_version,
        total_changes: committed_total_changes,
    });
    cache.metadata_units = Some(committed_metadata);
    cache.transcript_data_version = Some(committed_transcript_version);
    cache.federation = if federation_cache_hit {
        previous_federation.map(|mut cached| {
            cached.data_version = committed_transcript_version;
            cached.schema_version = committed_schema_version;
            cached.total_changes = committed_total_changes;
            cached.metadata_generation = committed_metadata_generation;
            cached
        })
    } else if let Some((federation, preferences_federation)) = checked_federation {
        Some(PersistFederationCache {
            data_version: committed_transcript_version,
            schema_version: committed_schema_version,
            total_changes: committed_total_changes,
            metadata_generation: committed_metadata_generation,
            federation,
            preferences_federation,
        })
    } else {
        None
    };
    persist_observe_session_rejections(&rejected_sessions);
    // Publish only snapshots whose transaction and integrity checks succeeded.
    // Weak identities prevent allocation-address ABA without retaining bodies.
    for id in &delta.removed_session_ids {
        cache.transcripts.remove(id);
    }
    let committed_ids = persisted_session_ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let row_stamps = delta
        .changed_sessions
        .iter()
        .map(|record| (record.session.id.as_str(), record.source_stamp.clone()))
        .collect::<HashMap<_, _>>();
    // A rejected row made no SQL changes, or its savepoint rolled them back.
    // Its prior baseline still describes the last verified durable bodies.
    // Only a successfully written row may replace that predecessor.
    for row in serialized_sessions
        .iter()
        .filter(|row| committed_ids.contains(row.session_id.as_str()))
    {
        let captured = row_stamps.get(row.session_id.as_str()).cloned().flatten();
        let row_stamp = match (
            cache
                .transcripts
                .get(&row.session_id)
                .and_then(|previous| previous.row_stamp.as_ref()),
            captured,
        ) {
            (Some(previous), Some(captured)) if previous.covers(&captured) => {
                Some(previous.clone())
            }
            (_, captured) => captured,
        };
        cache.transcripts.insert(
            row.session_id.clone(),
            PersistTranscriptBaseline {
                start: row.message_start_index,
                identities: row.snapshot.identities(),
                transcript_valid: true,
                row_stamp,
            },
        );
    }
    Ok(persisted_session_ids)
}

/// The statements of one delta write, inside its open transaction.
fn write_persist_delta_statements(
    tx: &rusqlite::Transaction<'_>,
    path: &FsPath,
    delta: &PersistDelta,
    serialized_sessions: &[SerializedPersistedSession],
    serialized_delegations: Vec<(&str, String)>,
    rejected_sessions: &mut Vec<PersistSessionRejection>,
) -> Result<Vec<String>> {
    let mut persisted_session_ids = Vec::new();
    if !delta.removed_session_ids.is_empty() || !serialized_sessions.is_empty() {
        let _group = persist_statement_group_scope(PersistStatementGroup::Sessions);
        for session_id in &delta.removed_session_ids {
            tx.execute(
                "DELETE FROM sessions WHERE id = ?1",
                rusqlite::params![session_id],
            )
            .with_context(|| {
                format!(
                    "failed to remove session `{}` from `{}`",
                    session_id,
                    path.display()
                )
            })?;
        }
        for session in serialized_sessions {
            let rejected =
                write_serialized_persisted_session_isolated(tx, session).with_context(|| {
                    format!(
                        "failed to write persisted session `{}` to `{}`",
                        session.session_id,
                        path.display()
                    )
                })?;
            if let Some(rejected) = rejected {
                rejected_sessions.push(rejected);
            } else {
                persisted_session_ids.push(session.session_id.clone());
            }
        }
    }
    if !delta.removed_delegation_ids.is_empty() || !serialized_delegations.is_empty() {
        let _group = persist_statement_group_scope(PersistStatementGroup::Delegations);
        for delegation_id in &delta.removed_delegation_ids {
            tx.execute(
                "DELETE FROM delegations WHERE id = ?1",
                rusqlite::params![delegation_id],
            )
            .with_context(|| {
                format!(
                    "failed to remove delegation `{}` from `{}`",
                    delegation_id,
                    path.display()
                )
            })?;
        }
        for (delegation_id, delegation_json) in serialized_delegations {
            tx.execute(
                "INSERT INTO delegations(id, value_json) VALUES(?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
                rusqlite::params![delegation_id, delegation_json],
            )
            .with_context(|| {
                format!(
                    "failed to write persisted delegation `{}` to `{}`",
                    delegation_id,
                    path.display()
                )
            })?;
        }
    }
    Ok(persisted_session_ids)
}

/// Persists state from a pre-built `PersistedState` snapshot.
#[cfg(test)]
pub(crate) fn persist_state_from_persisted(
    path: &FsPath,
    persisted: &PersistedState,
) -> Result<u64> {
    persist_persisted_state_to_sqlite(path, persisted)
}

/// Persists state directly from `StateInner` (used in tests for synchronous
/// setup of persisted state files).
#[cfg(test)]
pub(crate) fn persist_state(path: &FsPath, inner: &StateInner) -> Result<()> {
    persist_locked_state_to_sqlite(path, inner)?;
    Ok(())
}
