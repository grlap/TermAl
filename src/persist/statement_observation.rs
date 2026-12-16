//! Per-tick SQLite statement-group and writer-connection counters.
//!
//! Owns transient `SQLITE_TRACE_PROFILE` attachment, `sqlite3_stmt_status`
//! full-scan counting, and `sqlite3_db_status64` page-cache counters for an
//! observed persistence tick. Does not own WAL/checkpoint hooks, durability,
//! transaction control, or observer history buffers.

use std::cell::Cell;
use std::ffi::{c_int, c_uint, c_void};
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use rusqlite::{Connection, ffi};

use super::observer::{
    PERSIST_OBSERVATION, PersistObservedMetric, PersistObservedSqliteCounters,
    PersistObservedStatementGroup, PersistObservedStatements, persist_observe,
};

const STATEMENT_GROUP_COUNT: usize = 5;
const GROUP_OUTSIDE: u8 = STATEMENT_GROUP_COUNT as u8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum PersistStatementGroup {
    MetadataUnits = 0,
    Sessions = 1,
    TranscriptRows = 2,
    Delegations = 3,
    Other = 4,
}

struct SqliteStatementTracker {
    active_group: AtomicU8,
    group_statements: [AtomicU64; STATEMENT_GROUP_COUNT],
    group_fullscan_steps: [AtomicU64; STATEMENT_GROUP_COUNT],
    group_elapsed_ns: [AtomicU64; STATEMENT_GROUP_COUNT],
    group_nested_ns: [AtomicU64; STATEMENT_GROUP_COUNT],
    total_fullscan_steps: AtomicU64,
}

impl SqliteStatementTracker {
    fn new() -> Self {
        Self {
            active_group: AtomicU8::new(GROUP_OUTSIDE),
            group_statements: std::array::from_fn(|_| AtomicU64::new(0)),
            group_fullscan_steps: std::array::from_fn(|_| AtomicU64::new(0)),
            group_elapsed_ns: std::array::from_fn(|_| AtomicU64::new(0)),
            group_nested_ns: std::array::from_fn(|_| AtomicU64::new(0)),
            total_fullscan_steps: AtomicU64::new(0),
        }
    }

    fn group_snapshot(&self, group: PersistStatementGroup) -> PersistObservedStatementGroup {
        let index = group as usize;
        let net_ns = self.group_elapsed_ns[index]
            .load(Relaxed)
            .saturating_sub(self.group_nested_ns[index].load(Relaxed));
        PersistObservedStatementGroup {
            elapsed_us: net_ns / 1_000,
            statements: self.group_statements[index].load(Relaxed),
            fullscan_steps: self.group_fullscan_steps[index].load(Relaxed),
        }
    }
}

thread_local! {
    static ACTIVE_STATEMENT_TRACKER: Cell<Option<*const SqliteStatementTracker>> =
        const { Cell::new(None) };
}

pub(crate) struct PersistStatementGroupGuard {
    tracker: Option<*const SqliteStatementTracker>,
    group: usize,
    previous_group: u8,
    started: Option<Instant>,
}

/// Attributes SQL statements and net elapsed time in this lexical scope to
/// `group` while an observed persistence tick is active on this thread.
pub(crate) fn persist_statement_group_scope(
    group: PersistStatementGroup,
) -> PersistStatementGroupGuard {
    let Some(ptr) = ACTIVE_STATEMENT_TRACKER.get() else {
        return PersistStatementGroupGuard {
            tracker: None,
            group: group as usize,
            previous_group: GROUP_OUTSIDE,
            started: None,
        };
    };
    // SAFETY: `ACTIVE_STATEMENT_TRACKER` is installed and cleared strictly by
    // `TraceUninstallGuard` on this thread while its pinned tracker is alive.
    let previous_group = unsafe { &*ptr }.active_group.swap(group as u8, Relaxed);
    PersistStatementGroupGuard {
        tracker: Some(ptr),
        group: group as usize,
        previous_group,
        started: Some(Instant::now()),
    }
}

impl Drop for PersistStatementGroupGuard {
    fn drop(&mut self) {
        let (Some(ptr), Some(started)) = (self.tracker, self.started) else {
            return;
        };
        if ACTIVE_STATEMENT_TRACKER.get() != Some(ptr) {
            return;
        }
        let elapsed_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        // SAFETY: `ACTIVE_STATEMENT_TRACKER` still points to the live pinned
        // tracker owned by the enclosing `observe_sqlite_tick_on_connection`.
        let tracker = unsafe { &*ptr };
        tracker.group_elapsed_ns[self.group].fetch_add(elapsed_ns, Relaxed);
        if (self.previous_group as usize) < STATEMENT_GROUP_COUNT {
            tracker.group_nested_ns[self.previous_group as usize].fetch_add(elapsed_ns, Relaxed);
        }
        tracker.active_group.store(self.previous_group, Relaxed);
    }
}

struct TraceUninstallGuard {
    db: *mut ffi::sqlite3,
    trace_installed: bool,
    previous_tracker: Option<*const SqliteStatementTracker>,
}

impl Drop for TraceUninstallGuard {
    fn drop(&mut self) {
        ACTIVE_STATEMENT_TRACKER.set(self.previous_tracker);
        if self.trace_installed {
            // SAFETY: `db` belongs to the exclusively borrowed `Connection`
            // in `observe_sqlite_tick_on_connection` and outlives this guard.
            unsafe {
                ffi::sqlite3_trace_v2(self.db, 0, None, ptr::null_mut());
            }
        }
    }
}

fn read_db_status_and_reset(db: *mut ffi::sqlite3, op: c_int) -> Option<u64> {
    let mut current: ffi::sqlite3_int64 = 0;
    let mut highwater: ffi::sqlite3_int64 = 0;
    // SAFETY: `db` is a valid live handle borrowed by the caller; out pointers
    // are stack-allocated and valid for the call.
    let rc = unsafe { ffi::sqlite3_db_status64(db, op, &mut current, &mut highwater, 1) };
    if rc == ffi::SQLITE_OK {
        u64::try_from(current).ok()
    } else {
        None
    }
}

fn reset_existing_stmt_fullscan_counters(db: *mut ffi::sqlite3) {
    let mut stmt = ptr::null_mut();
    loop {
        // SAFETY: `db` is a valid live handle; `sqlite3_next_stmt` iterates
        // prepared statements owned by `db` until returning null.
        stmt = unsafe { ffi::sqlite3_next_stmt(db, stmt) };
        if stmt.is_null() {
            break;
        }
        // SAFETY: `stmt` was just returned by `sqlite3_next_stmt` on `db`.
        unsafe {
            ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_FULLSCAN_STEP, 1);
        }
    }
}

unsafe extern "C" fn observe_stmt_profile(
    mask: c_uint,
    ctx: *mut c_void,
    p: *mut c_void,
    _x: *mut c_void,
) -> c_int {
    if (mask & ffi::SQLITE_TRACE_PROFILE) == 0 || ctx.is_null() || p.is_null() {
        return 0;
    }
    // SAFETY: `ctx` is the pinned `SqliteStatementTracker` kept alive until
    // `TraceUninstallGuard::drop` clears this callback.
    let tracker = unsafe { &*ctx.cast::<SqliteStatementTracker>() };
    // SAFETY: for `SQLITE_TRACE_PROFILE`, SQLite passes the halting
    // `sqlite3_stmt` in `p`. Resetting clears the counter for cached reuse.
    let steps = unsafe {
        ffi::sqlite3_stmt_status(
            p.cast::<ffi::sqlite3_stmt>(),
            ffi::SQLITE_STMTSTATUS_FULLSCAN_STEP,
            1,
        )
    };
    let steps = u64::try_from(steps).unwrap_or_default();
    tracker.total_fullscan_steps.fetch_add(steps, Relaxed);
    let group = tracker.active_group.load(Relaxed) as usize;
    if group < STATEMENT_GROUP_COUNT {
        tracker.group_statements[group].fetch_add(1, Relaxed);
        tracker.group_fullscan_steps[group].fetch_add(steps, Relaxed);
    }
    0
}

fn metric_from_option(value: Option<u64>) -> PersistObservedMetric {
    match value {
        Some(value) => PersistObservedMetric::Measured { value },
        None => PersistObservedMetric::Unavailable,
    }
}

/// Borrows the writer connection for an observed tick without exposing `&mut Connection`,
/// so safe closure code cannot swap, replace, or close the underlying `sqlite3`
/// handle while `SQLITE_TRACE_PROFILE` and status cleanup depend on it.
pub(crate) struct ObservedSqliteConnection<'a>(&'a mut Connection);

impl ObservedSqliteConnection<'_> {
    pub(crate) fn transaction(&mut self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        self.0.transaction()
    }
}

impl std::ops::Deref for ObservedSqliteConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

/// Runs one writer tick's SQLite work on `connection`, collecting per-group
/// statement counts/timings and SQLite's own cache and full-scan counters when
/// an active `PersistObserver` scope is present on this thread.
pub(crate) fn observe_sqlite_tick_on_connection<R>(
    connection: &mut Connection,
    work: impl FnOnce(ObservedSqliteConnection<'_>) -> R,
) -> R {
    let observing = PERSIST_OBSERVATION.with(|slot| slot.borrow().is_some());
    if !observing {
        return work(ObservedSqliteConnection(connection));
    }
    // SAFETY: `connection` is exclusively borrowed by this function and `work`
    // receives only `ObservedSqliteConnection<'_>` (no `&mut Connection` or
    // owned handle), so `db` cannot be closed or replaced before return or unwind.
    let db = unsafe { connection.handle() };
    let _ = read_db_status_and_reset(db, ffi::SQLITE_DBSTATUS_CACHE_HIT);
    let _ = read_db_status_and_reset(db, ffi::SQLITE_DBSTATUS_CACHE_MISS);
    let _ = read_db_status_and_reset(db, ffi::SQLITE_DBSTATUS_CACHE_WRITE);
    reset_existing_stmt_fullscan_counters(db);

    let tracker = Box::pin(SqliteStatementTracker::new());
    let tracker_ptr: *const SqliteStatementTracker = &*tracker;
    // SAFETY: `tracker` is pinned on the heap and outlives `trace_guard`,
    // whose Drop clears the SQLite trace callback before `tracker` is dropped.
    let trace_installed = unsafe {
        ffi::sqlite3_trace_v2(
            db,
            ffi::SQLITE_TRACE_PROFILE,
            Some(observe_stmt_profile),
            tracker_ptr.cast_mut().cast::<c_void>(),
        ) == ffi::SQLITE_OK
    };
    let previous_tracker = ACTIVE_STATEMENT_TRACKER.replace(Some(tracker_ptr));
    let trace_guard = TraceUninstallGuard {
        db,
        trace_installed,
        previous_tracker,
    };

    let result = work(ObservedSqliteConnection(connection));
    drop(trace_guard);

    let cache_hits = read_db_status_and_reset(db, ffi::SQLITE_DBSTATUS_CACHE_HIT);
    let cache_misses = read_db_status_and_reset(db, ffi::SQLITE_DBSTATUS_CACHE_MISS);
    let cache_writes = read_db_status_and_reset(db, ffi::SQLITE_DBSTATUS_CACHE_WRITE);
    let fullscan_steps = trace_installed.then(|| tracker.total_fullscan_steps.load(Relaxed));

    let observed = PersistObservedStatements {
        measured: trace_installed,
        metadata_units: tracker.group_snapshot(PersistStatementGroup::MetadataUnits),
        sessions: tracker.group_snapshot(PersistStatementGroup::Sessions),
        transcript_rows: tracker.group_snapshot(PersistStatementGroup::TranscriptRows),
        delegations: tracker.group_snapshot(PersistStatementGroup::Delegations),
        other: tracker.group_snapshot(PersistStatementGroup::Other),
        sqlite: PersistObservedSqliteCounters {
            cache_hits: metric_from_option(cache_hits),
            cache_misses: metric_from_option(cache_misses),
            cache_writes: metric_from_option(cache_writes),
            fullscan_steps: metric_from_option(fullscan_steps),
        },
    };
    persist_observe(|observer| {
        observer.update(|tick| {
            tick.statements = observed;
        })
    });
    result
}
