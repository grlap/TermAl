//! Preserve SQLite's default autocheckpoint policy while observing its work.

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use rusqlite::{Connection, ffi};

const NOT_OBSERVED: c_int = -1;

pub(super) struct WalCommitObservation {
    pub(super) callbacks: u64,
    pub(super) wal_frames: u64,
    pub(super) checkpoint_attempts: u64,
    pub(super) checkpoint_us: u64,
    pub(super) checkpoint_result: Option<u64>,
    pub(super) checkpoint_log_frames: Option<u64>,
    pub(super) checkpointed_frames: Option<u64>,
}

pub(super) struct WalObserver {
    threshold: c_int,
    callbacks: AtomicU64,
    wal_frames: AtomicU64,
    checkpoint_attempts: AtomicU64,
    checkpoint_us: AtomicU64,
    checkpoint_result: AtomicI32,
    checkpoint_log_frames: AtomicI32,
    checkpointed_frames: AtomicI32,
}

impl WalObserver {
    pub(super) fn take(&self) -> WalCommitObservation {
        WalCommitObservation {
            callbacks: self.callbacks.swap(0, Relaxed),
            wal_frames: self.wal_frames.swap(0, Relaxed),
            checkpoint_attempts: self.checkpoint_attempts.swap(0, Relaxed),
            checkpoint_us: self.checkpoint_us.swap(0, Relaxed),
            checkpoint_result: u64::try_from(self.checkpoint_result.swap(NOT_OBSERVED, Relaxed))
                .ok(),
            checkpoint_log_frames: u64::try_from(
                self.checkpoint_log_frames.swap(NOT_OBSERVED, Relaxed),
            )
            .ok(),
            checkpointed_frames: u64::try_from(
                self.checkpointed_frames.swap(NOT_OBSERVED, Relaxed),
            )
            .ok(),
        }
    }
}

pub(super) fn attached(connection: &Connection) -> Option<&WalObserver> {
    // SAFETY: live connection owns the typed allocation at this private key.
    // install() never replaces a value; it is released at connection close.
    unsafe {
        ffi::sqlite3_get_clientdata(connection.handle(), c"termal.persist.wal".as_ptr())
            .cast::<WalObserver>()
            .as_ref()
    }
}

pub(crate) fn install(connection: &Connection) {
    if attached(connection).is_some() {
        return;
    }
    // SQLite returns zero for a disabled or custom hook, so leave either one
    // alone. Read the effective threshold before substituting the hook.
    let Ok(threshold) =
        connection.pragma_query_value(None, "wal_autocheckpoint", |row| row.get::<_, c_int>(0))
    else {
        return;
    };
    if threshold <= 0 {
        return;
    }

    let data = Box::into_raw(Box::new(WalObserver {
        threshold,
        callbacks: AtomicU64::new(0),
        wal_frames: AtomicU64::new(0),
        checkpoint_attempts: AtomicU64::new(0),
        checkpoint_us: AtomicU64::new(0),
        checkpoint_result: AtomicI32::new(NOT_OBSERVED),
        checkpoint_log_frames: AtomicI32::new(NOT_OBSERVED),
        checkpointed_frames: AtomicI32::new(NOT_OBSERVED),
    }))
    .cast::<c_void>();
    // SAFETY: the same live handle owns both the WAL hook and its client data.
    // SQLite calls drop_observer once, including on clientdata allocation
    // failure. A hook is installed only after SQLite has accepted custody.
    unsafe {
        let db = connection.handle();
        if ffi::sqlite3_set_clientdata(
            db,
            c"termal.persist.wal".as_ptr(),
            data,
            Some(drop_observer),
        ) == ffi::SQLITE_OK
        {
            // After substitution, PRAGMA wal_autocheckpoint reads zero because
            // it recognizes only SQLite's default hook. Setting it again
            // would replace this observer.
            ffi::sqlite3_wal_hook(db, Some(observe_autocheckpoint), data);
        }
    }
}

unsafe extern "C" fn drop_observer(data: *mut c_void) {
    // SAFETY: SQLite returns the allocation registered by install(), once.
    unsafe { drop(Box::from_raw(data.cast::<WalObserver>())) };
}

unsafe extern "C" fn observe_autocheckpoint(
    data: *mut c_void,
    db: *mut ffi::sqlite3,
    database: *const c_char,
    frames: c_int,
) -> c_int {
    // SAFETY: SQLite passes the observer it owns for this live connection.
    let observer = unsafe { &*data.cast::<WalObserver>() };
    observer.callbacks.fetch_add(1, Relaxed);
    observer
        .wal_frames
        .fetch_add(u64::try_from(frames).unwrap_or_default(), Relaxed);
    if frames >= observer.threshold {
        let mut log = NOT_OBSERVED;
        let mut checkpointed = NOT_OBSERVED;
        let started = Instant::now();
        // SAFETY: SQLite supplies its live handle and a valid schema name.
        // sqlite3_wal_checkpoint() delegates to this same PASSIVE operation.
        let result = unsafe {
            ffi::sqlite3_wal_checkpoint_v2(
                db,
                database,
                ffi::SQLITE_CHECKPOINT_PASSIVE,
                &mut log,
                &mut checkpointed,
            )
        };
        observer.checkpoint_attempts.fetch_add(1, Relaxed);
        observer.checkpoint_us.fetch_add(
            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            Relaxed,
        );
        observer.checkpoint_result.store(result, Relaxed);
        observer.checkpoint_log_frames.store(log, Relaxed);
        observer.checkpointed_frames.store(checkpointed, Relaxed);
    }
    // The default hook returns SQLITE_OK even if the checkpoint failed:
    // SQLite has committed the transaction before it calls the WAL hook.
    ffi::SQLITE_OK
}
