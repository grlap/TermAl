// Process-local ownership of read-only capture workers. Caller timeouts do not
// retire workers: the host retains their handles and cancels them at shutdown.

use crate::host_reads::pinned_git_read::SOURCE_READ_TIMEOUT;
#[cfg(test)]
use crate::test_support::temp_root::TestTempRoot;
#[cfg(windows)]
use crate::windows_native;
use anyhow::Result;
#[cfg(not(windows))]
use shared_child::SharedChild;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::time::Duration;
#[derive(Default)]
pub(crate) struct CaptureLifetime {
    pub(crate) state: Mutex<CaptureLifetimeState>,
    pub(crate) changed: std::sync::Condvar,
    #[cfg(test)]
    pub(crate) root: Mutex<Option<Arc<TestTempRoot>>>,
    #[cfg(test)]
    pub(crate) before_capture: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(crate) expire_shutdown: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) before_shutdown_wait: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[derive(Default)]
pub(crate) struct CaptureLifetimeState {
    pub(crate) stopping: bool,
    pub(crate) pending_logged: bool,
    pub(crate) draining: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) workers: Vec<CaptureWorkerHandle>,
}

pub(crate) struct CaptureWorkerHandle {
    pub(crate) thread: std::thread::JoinHandle<()>,
    pub(crate) cancel: Arc<CaptureCancellation>,
    pub(crate) done: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) struct CaptureCancellation {
    pub(crate) deadline: Option<std::time::Instant>,
    pub(crate) state: Mutex<CaptureCancellationState>,
    cleanup_changed: std::sync::Condvar,
    #[cfg(any(unix, windows))]
    pub(crate) owner: std::sync::Weak<CaptureLifetime>,
}

#[derive(Default)]
pub(crate) struct CaptureCancellationState {
    pub(crate) stopped: bool,
    pub(crate) next: u64,
    pub(crate) children: HashMap<u64, Arc<dyn Fn() + Send + Sync>>,
    // Unresolved cleanup outlives its capture thread and the bounded diagnostic
    // table. Only a complete group-cleanup certificate releases this custody.
    #[cfg(unix)]
    pending_reads: HashMap<usize, Arc<SharedChild>>,
    #[cfg(windows)]
    pending_jobs: HashMap<usize, Arc<windows_native::CaptureJob>>,
}

thread_local! {
    // Installed only while an owned worker runs. Nested read helpers inherit
    // the same absolute budget and cancellation, including acceptance reads.
    static CAPTURE_CANCELLATION: std::cell::RefCell<Option<Arc<CaptureCancellation>>> = const {
        std::cell::RefCell::new(None)
    };
}

struct CaptureCancellationScope(Option<Arc<CaptureCancellation>>);
impl CaptureCancellationScope {
    fn enter(cancel: Arc<CaptureCancellation>) -> Self {
        Self(CAPTURE_CANCELLATION.with(|slot| slot.replace(Some(cancel))))
    }
}
impl Drop for CaptureCancellationScope {
    fn drop(&mut self) {
        CAPTURE_CANCELLATION.with(|slot| slot.replace(self.0.take()));
    }
}

pub(crate) fn current_capture_cancellation() -> Option<Arc<CaptureCancellation>> {
    CAPTURE_CANCELLATION.with(|slot| slot.borrow().clone())
}

/// Runs `run` with no capture cancellation in scope, and restores the
/// caller's scope afterwards, even if `run` panics. For checks that only read
/// memory and carry their own deadline: their answer must not depend on when
/// a host shutdown cancels the capture they happen to run on.
pub(crate) fn without_capture_cancellation<T>(run: impl FnOnce() -> T) -> T {
    let _restore = CaptureCancellationScope(CAPTURE_CANCELLATION.with(|slot| slot.replace(None)));
    run()
}

pub(crate) fn check_capture_cancellation() -> Result<()> {
    check_capture_cancellation_at(std::time::Instant::now())
}

pub(crate) fn check_capture_cancellation_at(now: std::time::Instant) -> Result<()> {
    check_capture_stopped()?;
    if let Some(cancel) = current_capture_cancellation() {
        if cancel.deadline.is_some_and(|deadline| now >= deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "capture shared deadline exceeded",
            )
            .into());
        }
    }
    Ok(())
}

/// Only the host's stop, not the capture's deadline: for a wait whose own
/// deadline already carries the capture's.
pub(crate) fn check_capture_stopped() -> Result<()> {
    if current_capture_cancellation().is_some_and(|cancel| {
        cancel
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopped
    }) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "capture cancelled by host shutdown",
        )
        .into());
    }
    Ok(())
}

/// Puts this thread in a capture whose shared deadline has already passed,
/// until the returned guard drops, so a witness crosses that deadline at a
/// point it chooses.
#[cfg(test)]
pub(crate) fn enter_expired_capture_for_test() -> Box<dyn std::any::Any> {
    Box::new(CaptureCancellationScope::enter(Arc::new(
        CaptureCancellation {
            deadline: Some(std::time::Instant::now()),
            state: Mutex::new(CaptureCancellationState::default()),
            cleanup_changed: std::sync::Condvar::new(),
            #[cfg(any(unix, windows))]
            owner: std::sync::Weak::new(),
        },
    )))
}

pub(crate) fn capture_deadline(deadline: std::time::Instant) -> std::time::Instant {
    current_capture_cancellation()
        .and_then(|cancel| cancel.deadline)
        .map_or(deadline, |limit| deadline.min(limit))
}

pub(crate) struct CaptureChildRegistration {
    pub(crate) cancel: Arc<CaptureCancellation>,
    pub(crate) id: u64,
}
impl Drop for CaptureChildRegistration {
    fn drop(&mut self) {
        self.cancel
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .children
            .remove(&self.id);
    }
}

// Register before resuming a suspended Windows child or waiting on a Unix
// child. A stop racing process creation kills the new child immediately.
pub(crate) fn register_capture_child(
    kill: impl Fn() + Send + Sync + 'static,
) -> Option<CaptureChildRegistration> {
    let cancel = current_capture_cancellation()?;
    let kill: Arc<dyn Fn() + Send + Sync> = Arc::new(kill);
    let (id, stopped) = {
        let mut state = cancel
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.next += 1;
        let id = state.next;
        state.children.insert(id, kill.clone());
        (id, state.stopped)
    };
    if stopped {
        kill();
    }
    Some(CaptureChildRegistration { cancel, id })
}

impl CaptureCancellation {
    pub(crate) fn cleanup_pending(&self) -> bool {
        #[cfg(unix)]
        {
            !self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_reads
                .is_empty()
        }
        #[cfg(windows)]
        {
            !self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_jobs
                .is_empty()
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    #[cfg(windows)]
    pub(crate) fn retain_job(self: &Arc<Self>, job: Arc<windows_native::CaptureJob>) {
        let id = Arc::as_ptr(&job) as usize;
        if self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_jobs
            .insert(id, job.clone())
            .is_some()
        {
            return;
        }
        // The bounded worker can finish, but its job and root cannot. A late
        // certificate alone releases this custody. Native errors retain it.
        let retained = Arc::new(Mutex::new(Some((self.owner.upgrade(), self.clone(), job))));
        let draining = retained.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("termal-capture-job-drain".into())
            .spawn(move || {
                let (owner, cancel, job) = draining
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .unwrap();
                match job.finish(None) {
                    Ok(true) => {
                        {
                            let mut state = cancel
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            state.pending_jobs.remove(&id);
                            cancel.cleanup_changed.notify_all();
                        }
                        if let Some(owner) = &owner {
                            let _state = owner
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            owner.changed.notify_all();
                        }
                    }
                    outcome => {
                        eprintln!("capture_cleanup_pending Windows job certificate: {outcome:?}");
                        std::mem::forget((owner, cancel, job));
                    }
                }
            })
        {
            eprintln!("capture_cleanup_pending Windows job drainer: {error}");
            std::mem::forget(retained);
        }
    }

    #[cfg(unix)]
    pub(crate) fn retain_read(&self, process: Arc<SharedChild>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_reads
            .insert(Arc::as_ptr(&process) as usize, process);
    }

    #[cfg(unix)]
    pub(crate) fn complete_read(&self, process: &Arc<SharedChild>) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.pending_reads.remove(&(Arc::as_ptr(process) as usize));
            self.cleanup_changed.notify_all();
        }
        if let Some(owner) = self.owner.upgrade() {
            // Pair with the registry lock used by shutdown's predicate/wait.
            let _state = owner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            owner.changed.notify_all();
        }
    }

    fn wait_for_cleanup(&self) {
        #[cfg(unix)]
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !state.pending_reads.is_empty() {
                state = self
                    .cleanup_changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        #[cfg(windows)]
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !state.pending_jobs.is_empty() {
                state = self
                    .cleanup_changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = &self.cleanup_changed;
    }

    pub(crate) fn stop(&self) {
        let children = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.stopped = true;
            state.children.values().cloned().collect::<Vec<_>>()
        };
        // Process termination never holds the admission or registry mutex.
        for kill in children {
            kill();
        }
    }
}

impl CaptureLifetime {
    #[cfg(test)]
    pub(crate) fn with_test_root(root: Option<Arc<TestTempRoot>>) -> Self {
        Self {
            root: Mutex::new(root),
            ..Self::default()
        }
    }

    pub(crate) fn spawn(
        self: &Arc<Self>,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> io::Result<()> {
        self.spawn_owned(
            name,
            Some(std::time::Instant::now() + SOURCE_READ_TIMEOUT),
            run,
        )
    }

    // Observer workers may run several separately bounded operations. Each
    // nested capture keeps its own budget; shutdown still cancels every child.
    pub(crate) fn spawn_observer(
        self: &Arc<Self>,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> io::Result<()> {
        self.spawn_owned(name, None, run)
    }

    pub(crate) fn spawn_owned(
        self: &Arc<Self>,
        name: &str,
        deadline: Option<std::time::Instant>,
        run: impl FnOnce() + Send + 'static,
    ) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopping {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "capture host is stopping",
            ));
        }
        let mut finished = Vec::new();
        let mut index = 0;
        while index < state.workers.len() {
            if state.workers[index].thread.is_finished()
                && !state.workers[index].cancel.cleanup_pending()
            {
                finished.push(state.workers.swap_remove(index).thread);
            } else {
                index += 1;
            }
        }
        let cancel = Arc::new(CaptureCancellation {
            deadline,
            state: Mutex::new(CaptureCancellationState::default()),
            cleanup_changed: std::sync::Condvar::new(),
            #[cfg(any(unix, windows))]
            owner: Arc::downgrade(self),
        });
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let owner = self.clone();
        let worker_cancel = cancel.clone();
        let worker_done = done.clone();
        #[cfg(test)]
        let before_capture = self
            .before_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let spawned = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _scope = CaptureCancellationScope::enter(worker_cancel);
                    #[cfg(test)]
                    if let Some(hook) = before_capture {
                        hook();
                    }
                    if check_capture_cancellation().is_ok() {
                        run();
                    }
                }));
                // All capture resources and the TLS scope have dropped before the
                // completion publication. The registry mutex is never needed by
                // a joining thread: Condvar::wait_timeout releases it.
                let _state = owner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                worker_done.store(true, std::sync::atomic::Ordering::Release);
                owner.changed.notify_all();
                drop(_state);
                if let Err(panic) = outcome {
                    std::panic::resume_unwind(panic);
                }
            });
        let result = match spawned {
            Ok(thread) => {
                state.workers.push(CaptureWorkerHandle {
                    thread,
                    cancel,
                    done,
                });
                Ok(())
            }
            Err(error) => Err(error),
        };
        drop(state);
        for thread in finished {
            let _ = thread.join();
        }
        result
    }

    pub(crate) fn stop(&self) {
        let workers = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.stopping = true;
            state
                .workers
                .iter()
                .map(|worker| worker.cancel.clone())
                .collect::<Vec<_>>()
        };
        for worker in workers {
            worker.stop();
        }
    }

    /// Returns false only for an uninterruptible read/failed termination. The
    /// retained drainer owns handles and root custody until actual completion;
    /// the exiting host never waits beyond the workers' existing shared budget.
    pub(crate) fn stop_and_join(self: &Arc<Self>) -> bool {
        self.stop();
        let backstop = std::time::Instant::now() + SOURCE_READ_TIMEOUT;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            // A different waiter may have transferred all handles to a drainer
            // while this waiter released the mutex in the condvar wait.
            if let Some(draining) = &state.draining {
                return draining.load(std::sync::atomic::Ordering::Acquire);
            }
            if !state.workers.iter().any(|worker| {
                !worker.done.load(std::sync::atomic::Ordering::Acquire)
                    || worker.cancel.cleanup_pending()
            }) {
                break;
            }
            let deadline = state
                .workers
                .iter()
                .map(|worker| worker.cancel.deadline.unwrap_or(backstop))
                .max()
                .unwrap();
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            #[cfg(test)]
            let remaining = if self
                .expire_shutdown
                .load(std::sync::atomic::Ordering::Acquire)
            {
                Duration::ZERO
            } else {
                remaining
            };
            if remaining.is_zero() {
                let count = state
                    .workers
                    .iter()
                    .filter(|worker| {
                        !worker.done.load(std::sync::atomic::Ordering::Acquire)
                            || worker.cancel.cleanup_pending()
                    })
                    .count();
                let children: usize = state
                    .workers
                    .iter()
                    .map(|worker| {
                        worker
                            .cancel
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .children
                            .len()
                    })
                    .sum();
                if !state.pending_logged {
                    eprintln!("capture_cleanup_pending workers={count} children={children}");
                    state.pending_logged = true;
                }
                // Keep the complete lifetime (including root leases) alive.
                // This dedicated drainer may block; shutdown does not join it.
                let drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
                state.draining = Some(drained.clone());
                self.changed.notify_all();
                let owner = self.clone();
                let workers = std::mem::take(&mut state.workers);
                drop(state);
                // Spawn failure must retain the handles, not drop custody.
                let retained = Arc::new(Mutex::new(Some((owner, workers))));
                let draining = retained.clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("termal-capture-drain".to_owned())
                    .spawn(move || {
                        let (owner, workers) = draining
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                            .unwrap();
                        for worker in workers {
                            let _ = worker.thread.join();
                            worker.cancel.wait_for_cleanup();
                        }
                        drained.store(true, std::sync::atomic::Ordering::Release);
                        drop(owner);
                    })
                {
                    eprintln!("capture_cleanup_pending drainer unavailable: {error}");
                    std::mem::forget(retained);
                }
                return false;
            }
            #[cfg(test)]
            if let Some(hook) = self
                .before_shutdown_wait
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                hook();
            }
            state = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        let workers = std::mem::take(&mut state.workers);
        drop(state);
        for worker in workers {
            let _ = worker.thread.join();
        }
        true
    }
}

#[cfg(test)]
mod drop_recovery_tests {
    use super::*;

    #[test]
    fn capture_child_registration_drop_recovers_poisoned_mutex() {
        let cancel = Arc::new(CaptureCancellation {
            deadline: None,
            state: Mutex::new(CaptureCancellationState::default()),
            cleanup_changed: std::sync::Condvar::new(),
            #[cfg(any(unix, windows))]
            owner: std::sync::Weak::new(),
        });
        {
            let mut state = cancel.state.lock().unwrap();
            state.children.insert(1, Arc::new(|| {}));
            state.children.insert(2, Arc::new(|| {}));
        }
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cancel.state.lock().unwrap();
            panic!("poison capture cancellation mutex");
        }));
        assert!(poisoned.is_err());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _registration = CaptureChildRegistration {
                cancel: Arc::clone(&cancel),
                id: 1,
            };
            panic!("outer unwind");
        }));
        assert!(unwind.is_err());

        let state = cancel
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!state.children.contains_key(&1));
        assert!(state.children.contains_key(&2));
    }

    #[test]
    fn capture_lifetime_spawn_observer_drop_recovers_poisoned_mutexes() {
        let lifetime = Arc::new(CaptureLifetime::default());
        let retained_cancel = Arc::new(CaptureCancellation {
            deadline: None,
            state: Mutex::new(CaptureCancellationState::default()),
            cleanup_changed: std::sync::Condvar::new(),
            #[cfg(any(unix, windows))]
            owner: Arc::downgrade(&lifetime),
        });
        #[cfg(unix)]
        let retained_child = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "exit 0"]);
            let child = Arc::new(SharedChild::spawn(&mut command).expect("spawn dummy child"));
            let _ = child.wait();
            retained_cancel.retain_read(Arc::clone(&child));
            child
        };
        let finished_thread = std::thread::spawn(|| {});
        while !finished_thread.is_finished() {
            std::thread::yield_now();
        }
        lifetime
            .state
            .lock()
            .unwrap()
            .workers
            .push(CaptureWorkerHandle {
                thread: finished_thread,
                cancel: Arc::clone(&retained_cancel),
                done: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            });

        let poison_cancel = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = retained_cancel.state.lock().unwrap();
            panic!("poison worker cancellation mutex");
        }));
        assert!(poison_cancel.is_err());
        let poison_registry = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lifetime.state.lock().unwrap();
            panic!("poison capture lifetime mutex");
        }));
        assert!(poison_registry.is_err());

        let (ran_tx, ran_rx) = std::sync::mpsc::channel();
        struct ObserverWakeOnDrop {
            lifetime: Arc<CaptureLifetime>,
            ran_tx: Option<std::sync::mpsc::Sender<()>>,
        }
        impl Drop for ObserverWakeOnDrop {
            fn drop(&mut self) {
                if let Some(ran_tx) = self.ran_tx.take() {
                    self.lifetime
                        .spawn_observer("test-poisoned-observer", move || {
                            let _ = ran_tx.send(());
                        })
                        .expect("spawn_observer should recover poisoned locks");
                }
            }
        }

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ObserverWakeOnDrop {
                lifetime: Arc::clone(&lifetime),
                ran_tx: Some(ran_tx),
            };
            panic!("outer unwind");
        }));
        assert!(unwind.is_err());
        ran_rx
            .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
            .expect("observer spawned during unwind should run");

        #[cfg(unix)]
        {
            // Retained cleanup custody must not be swept while cleanup_pending is true.
            assert!(retained_cancel.cleanup_pending());
            let worker_count = lifetime
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .workers
                .len();
            assert_eq!(worker_count, 2);
            retained_cancel.complete_read(&retained_child);
            assert!(!retained_cancel.cleanup_pending());
        }
        // Synchronize with the spawned worker's recorded completion under the
        // shared deadlock guard so stop_and_join never relies on the production
        // shutdown backstop.
        let deadlock_deadline = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        let mut state = lifetime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state
            .workers
            .iter()
            .any(|worker| !worker.done.load(std::sync::atomic::Ordering::Acquire))
        {
            let remaining = deadlock_deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "observer spawned during unwind did not record completion within deadlock guard"
            );
            state = lifetime
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        drop(state);
        assert!(lifetime.stop_and_join());
    }
}
