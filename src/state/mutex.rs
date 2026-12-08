// `StateMutex`, the mutex `AppState` keeps `StateInner` behind, and its
// guard. A lock records its call site. The guard reports an acquisition
// wait and a hold at or above the mutex's threshold
// (`STATE_MUTEX_WARN_AFTER` outside tests), and the mutex keeps the
// longest such hold until it is taken. In production a report is queued
// without waiting, and dropped when the queue is full, for a thread that
// prints it; under test the default reporter does nothing. The guard
// also tells the lock observer (state_lock_observer.rs) of its
// acquisition and release. Also the timings of file-change tracking,
// reported the same way. New file, split from state.rs.

#[cfg(test)]
use crate::state_lock_observer::STATE_LOCK_PROCESS;
use crate::state_lock_observer::{
    StateLockObserver, StateLockSpan, state_lock_point, state_lock_value_epoch,
};
#[cfg(not(test))]
use std::sync::LazyLock;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// The one process-wide durable-state mutex, with production diagnostics for
/// the rare long hold that otherwise presents as several unrelated HTTP
/// requests completing at exactly the same time.
///
/// `#[track_caller]` records the acquisition site without changing hundreds of
/// call sites. The guard reports both excessive acquisition waits and holds;
/// the latter identifies the actual holder that stalled the rest of the app.
pub(crate) const STATE_MUTEX_WARN_AFTER: Duration = Duration::from_millis(250);

pub(crate) const STATE_MUTEX_DIAGNOSTIC_QUEUE_CAPACITY: usize = 64;

/// Aggregate timings only: no workspace paths or transcript content. Path
/// checks are a subset of the inclusive scan, not another additive stage.
/// path_check_* measures the held-lock decision on a frozen match result;
/// off-lock canonicalization and containment I/O belong to preparation.
#[derive(Clone, Debug, Default)]
pub(crate) struct FileChangeTrackingDiagnostic {
    pub(crate) preparation: Duration,
    pub(crate) waited: Duration,
    pub(crate) held_work: Duration,
    pub(crate) scan_inclusive: Duration,
    pub(crate) path_checks_subset: Duration,
    pub(crate) path_check_max: Duration,
    pub(crate) late_summaries: Duration,
    pub(crate) commit: Duration,
    pub(crate) remainder: Duration,
    pub(crate) input_changes: usize,
    pub(crate) visited_sessions: usize,
    pub(crate) eligible_sessions: usize,
    pub(crate) path_checks: usize,
    pub(crate) path_matches: usize,
    pub(crate) late_summary_count: usize,
    pub(crate) commit_attempted: bool,
    pub(crate) commit_failed: bool,
}

impl FileChangeTrackingDiagnostic {
    pub(crate) fn elapsed(&self) -> Duration {
        self.preparation + self.waited + self.held_work
    }

    pub(crate) fn finish_held_work(&mut self, held_work: Duration) {
        self.held_work = held_work;
        // Do not subtract path_checks_subset again: it is already in scan.
        self.remainder =
            held_work.saturating_sub(self.scan_inclusive + self.late_summaries + self.commit);
    }
}

impl std::fmt::Display for FileChangeTrackingDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let milliseconds = |duration: Duration| duration.as_secs_f64() * 1_000.0;
        write!(
            formatter,
            concat!(
                "preparation_ms={:.3} waited_ms={:.3} held_work_ms={:.3} ",
                "scan_inclusive_ms={:.3} path_checks_subset_ms={:.3} path_check_max_ms={:.3} ",
                "late_summaries_ms={:.3} commit_ms={:.3} remainder_ms={:.3} ",
                "input_changes={} visited_sessions={} eligible_sessions={} path_checks={} ",
                "path_matches={} late_summary_count={} commit_attempted={} commit_failed={}"
            ),
            milliseconds(self.preparation),
            milliseconds(self.waited),
            milliseconds(self.held_work),
            milliseconds(self.scan_inclusive),
            milliseconds(self.path_checks_subset),
            milliseconds(self.path_check_max),
            milliseconds(self.late_summaries),
            milliseconds(self.commit),
            milliseconds(self.remainder),
            self.input_changes,
            self.visited_sessions,
            self.eligible_sessions,
            self.path_checks,
            self.path_matches,
            self.late_summary_count,
            self.commit_attempted,
            self.commit_failed,
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) enum StateMutexDiagnostic {
    FileChangeTracking(FileChangeTrackingDiagnostic),
    Waited {
        waited: Duration,
        file: &'static str,
        line: u32,
        column: u32,
    },
    Held {
        held: Duration,
        waited: Duration,
        file: &'static str,
        line: u32,
        column: u32,
    },
}

pub(crate) type StateMutexDiagnosticReporter = Arc<dyn Fn(StateMutexDiagnostic) + Send + Sync>;

#[cfg(not(test))]
fn state_mutex_diagnostic_sender() -> &'static mpsc::SyncSender<StateMutexDiagnostic> {
    static SENDER: LazyLock<mpsc::SyncSender<StateMutexDiagnostic>> = LazyLock::new(|| {
        let (sender, receiver) = mpsc::sync_channel(STATE_MUTEX_DIAGNOSTIC_QUEUE_CAPACITY);
        if let Err(err) = std::thread::Builder::new()
            .name("termal-state-lock-diagnostics".to_owned())
            .spawn(move || {
                while let Ok(diagnostic) = receiver.recv() {
                    match diagnostic {
                        StateMutexDiagnostic::FileChangeTracking(timings) => eprintln!(
                            "state lock> file-change tracking {timings}"
                        ),
                        StateMutexDiagnostic::Waited {
                            waited,
                            file,
                            line,
                            column,
                        } => eprintln!(
                            "state lock> waited {:.0}ms at {file}:{line}:{column}",
                            waited.as_secs_f64() * 1_000.0,
                        ),
                        StateMutexDiagnostic::Held {
                            held,
                            waited,
                            file,
                            line,
                            column,
                        } => eprintln!(
                            "state lock> held {:.0}ms by {file}:{line}:{column} (acquisition wait {:.0}ms)",
                            held.as_secs_f64() * 1_000.0,
                            waited.as_secs_f64() * 1_000.0,
                        ),
                    }
                }
            })
        {
            eprintln!("state lock> failed to start diagnostic reporter: {err}");
        }
        sender
    });
    &SENDER
}

#[cfg(not(test))]
fn report_state_mutex_diagnostic(diagnostic: StateMutexDiagnostic) {
    // Diagnostics must never extend a state-lock convoy. A saturated or
    // unavailable reporter deliberately drops the warning instead of waiting.
    let _ = try_queue_state_mutex_diagnostic(state_mutex_diagnostic_sender(), diagnostic);
}

pub(crate) fn try_queue_state_mutex_diagnostic(
    sender: &mpsc::SyncSender<StateMutexDiagnostic>,
    diagnostic: StateMutexDiagnostic,
) -> bool {
    sender.try_send(diagnostic).is_ok()
}

fn default_state_mutex_diagnostic_reporter() -> StateMutexDiagnosticReporter {
    #[cfg(not(test))]
    {
        let _ = state_mutex_diagnostic_sender();
        return Arc::new(report_state_mutex_diagnostic);
    }

    #[cfg(test)]
    Arc::new(|_| {})
}

/// The longest hold at or above the warning threshold since it was last taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StateMutexLongHold {
    pub(crate) held: Duration,
    pub(crate) location: &'static std::panic::Location<'static>,
}

#[cfg(test)]
thread_local! {
    // One-shot schedule witness only; it neither supplies a guard nor records
    // a diagnostic. The real mutex still decides acquisition and poisoning.
    pub(crate) static TEST_STATE_MUTEX_REQUESTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_STATE_MUTEX_UNLOCKED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) struct StateMutex<T> {
    pub(crate) inner: Mutex<T>,
    pub(crate) lock_observer: Arc<StateLockObserver>,
    pub(crate) diagnostic_reporter: StateMutexDiagnosticReporter,
    pub(crate) warn_after: Duration,
    // Set only on the existing over-threshold report path, never per lock.
    longest_hold: Mutex<Option<StateMutexLongHold>>,
    /// Test-only owner tracking distinguishes a callback that re-enters this
    /// exact mutex on the same thread from harmless contention by a fixture's
    /// background thread. That makes lock-scope assertions deterministic.
    #[cfg(test)]
    owner_thread: Mutex<Option<std::thread::ThreadId>>,
}

impl<T: 'static> StateMutex<T> {
    /// Call only after releasing the guard. The production reporter queues
    /// without waiting and formats on its own thread, including on slow scans
    /// which did not produce a late summary or commit.
    pub(crate) fn report_file_change_tracking(&self, diagnostic: FileChangeTrackingDiagnostic) {
        if diagnostic.elapsed() >= self.warn_after {
            (self.diagnostic_reporter)(StateMutexDiagnostic::FileChangeTracking(diagnostic));
        }
    }

    #[cfg(test)]
    pub(crate) fn new(value: T) -> Self {
        Self::new_for_instance(value, &STATE_LOCK_PROCESS)
    }

    pub(crate) fn new_for_instance(value: T, instance: &str) -> Self {
        Self {
            inner: Mutex::new(value),
            lock_observer: Arc::new(StateLockObserver::new(instance)),
            diagnostic_reporter: default_state_mutex_diagnostic_reporter(),
            warn_after: STATE_MUTEX_WARN_AFTER,
            longest_hold: Mutex::new(None),
            #[cfg(test)]
            owner_thread: Mutex::new(None),
        }
    }

    /// The longest over-threshold hold since the previous call, then reset.
    pub(crate) fn take_longest_hold(&self) -> Option<StateMutexLongHold> {
        self.longest_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    #[cfg(test)]
    pub(crate) fn new_with_diagnostic_reporter(
        value: T,
        warn_after: Duration,
        diagnostic_reporter: StateMutexDiagnosticReporter,
    ) -> Self {
        Self {
            inner: Mutex::new(value),
            lock_observer: Arc::new(StateLockObserver::new(&STATE_LOCK_PROCESS)),
            diagnostic_reporter,
            warn_after,
            longest_hold: Mutex::new(None),
            owner_thread: Mutex::new(None),
        }
    }

    #[track_caller]
    pub(crate) fn lock(&self) -> std::sync::LockResult<StateMutexGuard<'_, T>> {
        let requested_at = std::time::Instant::now();
        let caller = std::panic::Location::caller();
        #[cfg(test)]
        TEST_STATE_MUTEX_REQUESTED.with(|slot| {
            let hook = slot.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
        });
        match self.inner.lock() {
            Ok(guard) => Ok(StateMutexGuard::new(
                guard,
                requested_at,
                caller,
                self.warn_after,
                Arc::clone(&self.diagnostic_reporter),
                &self.longest_hold,
                Arc::clone(&self.lock_observer),
                #[cfg(test)]
                &self.owner_thread,
            )),
            Err(err) => Err(std::sync::PoisonError::new(StateMutexGuard::new(
                err.into_inner(),
                requested_at,
                caller,
                self.warn_after,
                Arc::clone(&self.diagnostic_reporter),
                &self.longest_hold,
                Arc::clone(&self.lock_observer),
                #[cfg(test)]
                &self.owner_thread,
            ))),
        }
    }

    /// `lock` without waiting: `None` when another thread holds the state,
    /// for a caller that must not extend its own deadline to look.
    #[track_caller]
    pub(crate) fn try_lock_now(&self) -> Option<StateMutexGuard<'_, T>> {
        let requested_at = std::time::Instant::now();
        let caller = std::panic::Location::caller();
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(StateMutexGuard::new(
            guard,
            requested_at,
            caller,
            self.warn_after,
            Arc::clone(&self.diagnostic_reporter),
            &self.longest_hold,
            Arc::clone(&self.lock_observer),
            #[cfg(test)]
            &self.owner_thread,
        ))
    }

    #[cfg(test)]
    pub(crate) fn is_not_held_by_current_thread_for_test(&self) -> bool {
        let owner = self
            .owner_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match owner.as_ref() {
            Some(owner) => owner != &std::thread::current().id(),
            None => true,
        }
    }
}

pub(crate) struct StateMutexGuard<'a, T> {
    pub(crate) guard: Option<std::sync::MutexGuard<'a, T>>,
    pub(crate) acquired_at: std::time::Instant,
    pub(crate) caller: &'static std::panic::Location<'static>,
    pub(crate) diagnostic_reporter: StateMutexDiagnosticReporter,
    pub(crate) lock_observer: Arc<StateLockObserver>,
    pub(crate) lock_span: StateLockSpan,
    pub(crate) waited: Duration,
    pub(crate) warn_after: Duration,
    longest_hold: &'a Mutex<Option<StateMutexLongHold>>,
    #[cfg(test)]
    owner_thread: &'a Mutex<Option<std::thread::ThreadId>>,
}

impl<'a, T: 'static> StateMutexGuard<'a, T> {
    pub(crate) fn new(
        guard: std::sync::MutexGuard<'a, T>,
        requested_at: std::time::Instant,
        caller: &'static std::panic::Location<'static>,
        warn_after: Duration,
        diagnostic_reporter: StateMutexDiagnosticReporter,
        longest_hold: &'a Mutex<Option<StateMutexLongHold>>,
        lock_observer: Arc<StateLockObserver>,
        #[cfg(test)] owner_thread: &'a Mutex<Option<std::thread::ThreadId>>,
    ) -> Self {
        let acquired_at = std::time::Instant::now();
        let epoch = state_lock_value_epoch(&*guard, lock_observer.fallback_epoch);
        let lock_span = lock_observer.acquired(epoch, caller, requested_at, acquired_at);
        let waited = acquired_at.saturating_duration_since(requested_at);
        if waited >= warn_after {
            diagnostic_reporter(StateMutexDiagnostic::Waited {
                waited,
                file: caller.file(),
                line: caller.line(),
                column: caller.column(),
            });
        }
        #[cfg(test)]
        {
            let mut owner = owner_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert!(owner.is_none());
            *owner = Some(std::thread::current().id());
        }
        Self {
            guard: Some(guard),
            acquired_at,
            caller,
            diagnostic_reporter,
            lock_observer,
            lock_span,
            waited,
            warn_after,
            longest_hold,
            #[cfg(test)]
            owner_thread,
        }
    }
}

impl<T> std::ops::Deref for StateMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_deref()
            .expect("state mutex guard accessed after release")
    }
}

impl<T> std::ops::DerefMut for StateMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_deref_mut()
            .expect("state mutex guard accessed after release")
    }
}

impl<T> Drop for StateMutexGuard<'_, T> {
    fn drop(&mut self) {
        let mut span = self.lock_span;
        span.released = Some(state_lock_point(std::time::Instant::now()));
        let held = self.acquired_at.elapsed();
        let waited = self.waited;
        let file = self.caller.file();
        let line = self.caller.line();
        let column = self.caller.column();
        #[cfg(test)]
        {
            let mut owner = self
                .owner_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert_eq!(owner.as_ref(), Some(&std::thread::current().id()));
            *owner = None;
        }
        // Publish the release in flight before handing the primary mutex to
        // a successor. History remains an off-lock, nonblocking append.
        self.lock_observer.begin_release();
        drop(self.guard.take());
        #[cfg(test)]
        TEST_STATE_MUTEX_UNLOCKED.with(|slot| {
            let hook = slot.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
        });
        self.lock_observer.finish_release(span);
        if held >= self.warn_after {
            // After release, on the rare over-threshold path only.
            let mut longest = self
                .longest_hold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if longest.is_none_or(|longest| held > longest.held) {
                *longest = Some(StateMutexLongHold {
                    held,
                    location: self.caller,
                });
            }
            drop(longest);
            (self.diagnostic_reporter)(StateMutexDiagnostic::Held {
                held,
                waited,
                file,
                line,
                column,
            });
        }
    }
}
