// `AppState` constructor — the single entry point for bringing a
// fresh or restored state into a healthy, ready-to-serve shape.
//
// This is the heaviest single function in the server. It:
//
// 1. Resolves canonical on-disk paths (`~/.termal/termal.sqlite`,
//    orchestrator templates dir) and loads persisted state if
//    present.
// 2. Builds the `StateInner` tree: sessions, projects, remotes,
//    workspace layouts, preferences, orchestrator instances.
// 3. Boot-time fixups via the helpers in `state/boot.rs`:
//    `import_discovered_codex_threads` (pull in threads found on
//    disk), `validate_projects_consistent` (abort on corruption),
//    `normalize_local_paths` (canonicalize workdirs),
//    `recover_interrupted_sessions` (reset Active/Approval sessions
//    back to Idle with runtime_reset_required).
// 4. Spawns the dedicated coordination-cleanup worker. Durable project
//    deletion outbox entries are handed to it only after their primary-state
//    commit, so large board cascades never block boot or termal.sqlite writes.
// 5. Spawns the background persist thread (which drains
//    the split-lock persist-delta collector in a loop and writes to SQLite).
// 6. Spawns the SSE broadcaster thread (JSON-serialize state snapshots
//    off the state-mutex critical path — see `sse_broadcast.rs`).
// 7. Persists any boot-time fixups so the first mutation after
//    startup doesn't churn the whole file.
// 8. Restores remote SSE event bridges (`remote/sync.rs`).
// 9. (Non-test only) Spawns the workspace file watcher and
//    orchestrator transition resumer.
// 10. Performs the one-time broad recovery of durable unread mailbox wake-ups,
//    then re-kicks committed workflow-owned queue heads. For roots without an
//    interrupted turn, ordinary queued prompts still need an activation event.
//    Interrupted root turns receive a separate, durable recovery opening after
//    inventory restore, behind restored mailbox wakes. Its normal completion
//    drains saved work; explicit pause/Stop holds still prevent activation.
//
// Returns the `AppState` owning all of the above. The caller (in
// `main.rs`) then hands it to Axum + the HTTP server.
//
// Separated out of `state.rs` because the sheer length of this
// function made the types + struct definitions hard to navigate
// when editing; nothing else needs to live in this file.

use crate::acceptance::ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY;
use crate::codex::owned_server::OwnedCodexServerRegistry;
use crate::codex::{
    DiscoveredCodexThreads, collect_codex_discovery_scopes, discover_codex_threads,
};
use crate::coordination::board::{
    CoordinationBoardStore, CoordinationBoardStoreError, CoordinationBoardStoreErrorKind,
};
use crate::coordination::persist::{
    bootstrap_coordination_database, resolve_coordination_persistence_path,
};
#[cfg(test)]
use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::host_adapter::EngramHostAdapter;
#[cfg(test)]
use crate::engram::host_adapter::TEST_ENGRAM_BOOT_BUDGET_CLOCK;
#[cfg(test)]
use crate::engram::host_adapter::TEST_ENGRAM_BOOT_TRANSPORT;
use crate::engram::host_adapter::engram_host_workdir;
use crate::engram::unadmitted::EngramRuntimeObservationLifetime;
use crate::federation::executor::FederationExecutorWakeSignal;
use crate::federation::runtime::FederationPeerHandles;
use crate::host;
use crate::host_reads::capture_lifetime::CaptureLifetime;
use crate::mailboxes::{MAILBOX_WRITER_ADMISSION_TIMEOUT, MailboxStore};
#[cfg(test)]
use crate::persist::PersistObservedTick;
use crate::persist::PersistTickTimings;
use crate::persist::prepare_federation_boot;
use crate::persist::{PersistFenceBatch, PersistFenceError, persist_delta_with_fences_timed};
use crate::persist::{
    PersistObserver, persist_observe_delta, persist_observe_phase, persist_observed_us,
};
use crate::persist::{
    SqlitePersistConnectionCache, create_local_state_directory,
    ensure_sqlite_state_schema_for_path, load_state_for_boot, metadata_unit_generation,
    open_sqlite_state_connection_unconfigured,
};
use crate::prompt_queue::RuntimeRetrySlots;
use crate::remote::RemoteRegistry;
use crate::response_board::convert_deleted_project_response_board_tab;
use crate::session_waits::PublishedSessionWaits;
#[cfg(test)]
use crate::state::PersistDelta;
#[cfg(test)]
use crate::state::StateLockObserver;
use crate::state::{
    AppState, PersistRequest, RemoteDeltaReplayCache, StateBroadcastMailbox, StateBroadcastSenders,
    StateBroadcastWorker, StateInner, StateMutex, TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT,
    TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT, bootstrap_default_local_state,
    collect_persist_delta_from_shared_state_with_prompt_history_carry, fresh_agent_readiness_cache,
    normalize_local_user_facing_path, record_persisted_gemini_conversations,
    retain_unpersisted_session_changes, trim_cold_transcript_candidates_from_shared_state,
    trim_persisted_session_tails_from_shared_state,
};
use crate::telegram::TelegramRelayRuntime;
use crate::test_run::TestRunPhaseTraces;
#[cfg(test)]
use crate::test_support::temp_root::test_boot_temp_root;
use anyhow::{Context, Result, anyhow};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::Duration;
use tokio::sync::broadcast;
use uuid::Uuid;

pub(crate) const PERSIST_RETRY_SEED_DELAY: Duration = Duration::from_millis(250);
const PERSIST_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
pub(crate) const PERSIST_FENCE_RETRY_SEED_DELAY: Duration = Duration::from_millis(250);
pub(crate) const PERSIST_FENCE_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const COORDINATION_CLEANUP_RETRY_SEED_DELAY: Duration = Duration::from_millis(250);
const COORDINATION_CLEANUP_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    // Disposable production-worker fixtures can observe the original mutex
    // and isolate unrelated Codex discovery from the developer's real homes.
    pub(crate) static TEST_BOOT_STATE_MUTEX: std::cell::RefCell<Option<Box<dyn FnOnce(StateInner) -> StateMutex<StateInner>>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_BOOT_SKIP_CODEX_DISCOVERY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static TEST_BOOT_PERSIST_TICK_SINK: std::cell::RefCell<Option<mpsc::Sender<(std::time::Instant, PersistObservedTick)>>> =
        const { std::cell::RefCell::new(None) };
    // Optional per-boot write hook moved into the spawned `termal-persist`
    // thread so tests can inject deterministic primary-write failures and
    // observe whether shutdown has already been requested for that tick.
    pub(crate) static TEST_BOOT_PERSIST_WRITE_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(&PersistDelta, bool) -> Result<()> + Send>>,
    > = const { std::cell::RefCell::new(None) };
}

/// Tracks persist-fence settlement threads (`queued-prompt-durability`,
/// `prompt-delivery-write-ahead`, `human-prompt-persistence-retry`) so
/// graceful persistence shutdown closes settlement admission and joins every
/// in-flight settlement before taking the final synchronous cut and returning.
#[derive(Default)]
pub(crate) struct PersistSettlementLifetime {
    state: Mutex<PersistSettlementLifetimeState>,
    changed: std::sync::Condvar,
    #[cfg(test)]
    pub(crate) before_join: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[derive(Default)]
struct PersistSettlementLifetimeState {
    stopped: bool,
    joining: usize,
    workers: Vec<std::thread::JoinHandle<()>>,
}

struct PersistSettlementJoinGuard<'a> {
    lifetime: &'a PersistSettlementLifetime,
    count: usize,
}

impl Drop for PersistSettlementJoinGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .lifetime
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.joining -= self.count;
        self.lifetime.changed.notify_all();
    }
}

fn join_settlement_worker(worker: std::thread::JoinHandle<()>) {
    let name = worker.thread().name().unwrap_or("unnamed").to_owned();
    if worker.join().is_err() {
        eprintln!("persist settlement> worker `{name}` panicked before join");
    }
}

impl PersistSettlementLifetime {
    /// Returns whether persistence shutdown has retired settlement spawning.
    pub(crate) fn is_stopped(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopped
    }

    /// Re-enables settlement spawning after a test swaps in a replacement
    /// `persist_tx` following `shutdown_persist_blocking`.
    #[cfg(test)]
    pub(crate) fn reopen(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopped = false;
    }

    /// Spawns a tracked settlement thread unless persistence shutdown has
    /// retired settlement spawning. Returns `Ok(true)` if spawned, `Ok(false)`
    /// if suppressed by shutdown, or `Err(io::Error)` on OS refusal.
    pub(crate) fn spawn(
        &self,
        name: &str,
        run: impl FnOnce() + Send + 'static,
    ) -> io::Result<bool> {
        // Runs inside `PersistFence::on_resolved` (including on `termal-persist`):
        // recover from mutex poisoning rather than unwinding the persist worker.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped {
            return Ok(false);
        }
        let mut finished = Vec::new();
        let mut index = 0;
        while index < state.workers.len() {
            if state.workers[index].is_finished() {
                finished.push(state.workers.swap_remove(index));
            } else {
                index += 1;
            }
        }
        let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(run);
        let result = match spawned {
            Ok(thread) => {
                state.workers.push(thread);
                Ok(true)
            }
            Err(error) => Err(error),
        };
        let finished_count = finished.len();
        if finished_count > 0 {
            state.joining += finished_count;
        }
        drop(state);
        if finished_count > 0 {
            let _join_guard = PersistSettlementJoinGuard {
                lifetime: self,
                count: finished_count,
            };
            for thread in finished {
                join_settlement_worker(thread);
            }
        }
        result
    }

    /// Permanently closes settlement spawning for this retired writer and joins
    /// every already-spawned settlement thread before returning, including
    /// across concurrent callers.
    pub(crate) fn stop_and_join(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stopped = true;
        loop {
            let workers = std::mem::take(&mut state.workers);
            if !workers.is_empty() {
                let count = workers.len();
                state.joining += count;
                drop(state);
                let _join_guard = PersistSettlementJoinGuard {
                    lifetime: self,
                    count,
                };
                #[cfg(test)]
                if let Some(hook) = self
                    .before_join
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                {
                    hook();
                }
                for worker in workers {
                    join_settlement_worker(worker);
                }
                drop(_join_guard);
                state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            }
            if state.joining == 0 {
                return;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PersistWorkerRetryState {
    pub(crate) retry_after_failure: bool,
    pub(crate) retry_delay: Duration,
    pub(crate) fence_retry_delay: Option<Duration>,
    /// Latched once `PersistRequest::Shutdown` is observed so a failed primary
    /// write retries for durability and exits immediately once a write succeeds
    /// without needing a second shutdown signal.
    pub(crate) shutdown_requested: bool,
    /// When a finished child's file-change grace window ends, so the pass
    /// that rechecks it runs even if nothing else is written by then.
    pub(crate) cold_transcript_recheck_at: Option<std::time::Instant>,
}

impl Default for PersistWorkerRetryState {
    fn default() -> Self {
        Self {
            retry_after_failure: false,
            retry_delay: PERSIST_RETRY_SEED_DELAY,
            fence_retry_delay: None,
            shutdown_requested: false,
            cold_transcript_recheck_at: None,
        }
    }
}

/// Outcome of a persist-worker wait. Distinguishes:
/// - a normal tick (process pending work and continue),
/// - a shutdown tick (process pending work one last time so the very last
///   commit reaches SQLite, then exit — see bugs.md "Server restart
///   without browser refresh can lose the last streamed message"),
/// - a clean exit (channel disconnected, nothing to do).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PersistWorkerWaitOutcome {
    Process,
    Shutdown,
    Exit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CoordinationCleanupRequest {
    Process,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CoordinationCleanupWaitOutcome {
    Process,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoordinationCleanupRetryState {
    retry_pending: bool,
    pub(crate) retry_delay: Duration,
}

impl Default for CoordinationCleanupRetryState {
    fn default() -> Self {
        Self {
            retry_pending: false,
            retry_delay: COORDINATION_CLEANUP_RETRY_SEED_DELAY,
        }
    }
}

impl CoordinationCleanupRetryState {
    pub(crate) fn wait_for_next_tick(
        &self,
        cleanup_rx: &mpsc::Receiver<CoordinationCleanupRequest>,
    ) -> CoordinationCleanupWaitOutcome {
        if self.retry_pending {
            let deadline = std::time::Instant::now()
                .checked_add(self.retry_delay)
                .unwrap_or_else(std::time::Instant::now);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return CoordinationCleanupWaitOutcome::Process;
                }
                match cleanup_rx.recv_timeout(remaining) {
                    Ok(CoordinationCleanupRequest::Shutdown) => {
                        return CoordinationCleanupWaitOutcome::Shutdown;
                    }
                    Ok(CoordinationCleanupRequest::Process) => {
                        // The durable outbox remains level-triggered. Persist
                        // commits can therefore emit redundant Process wakes
                        // while a failed scope is backing off; consume those
                        // wakes without shortening the current retry window.
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        return CoordinationCleanupWaitOutcome::Process;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return CoordinationCleanupWaitOutcome::Shutdown;
                    }
                }
            }
        }
        match cleanup_rx.recv() {
            Ok(CoordinationCleanupRequest::Process) => CoordinationCleanupWaitOutcome::Process,
            Ok(CoordinationCleanupRequest::Shutdown) | Err(_) => {
                CoordinationCleanupWaitOutcome::Shutdown
            }
        }
    }

    pub(crate) fn record_pending(&mut self, pending: bool) {
        if pending {
            self.retry_pending = true;
            self.retry_delay =
                std::cmp::min(self.retry_delay * 2, COORDINATION_CLEANUP_RETRY_MAX_DELAY);
        } else {
            self.retry_pending = false;
            self.retry_delay = COORDINATION_CLEANUP_RETRY_SEED_DELAY;
        }
    }
}

impl PersistWorkerRetryState {
    pub(crate) fn next_tick_delay(&self) -> Option<Duration> {
        let retry = match (
            self.retry_after_failure.then_some(self.retry_delay),
            self.fence_retry_delay,
        ) {
            (Some(failure), Some(fence)) => Some(failure.min(fence)),
            (failure, fence) => failure.or(fence),
        };
        let recheck = self
            .cold_transcript_recheck_at
            .map(|at| at.saturating_duration_since(std::time::Instant::now()));
        match (retry, recheck) {
            (Some(retry), Some(recheck)) => Some(retry.min(recheck)),
            (retry, recheck) => retry.or(recheck),
        }
    }

    pub(crate) fn wait_for_next_tick(
        &self,
        persist_rx: &mpsc::Receiver<PersistRequest>,
        fences: &mut PersistFenceBatch,
    ) -> PersistWorkerWaitOutcome {
        self.wait_for_next_tick_using(fences, |delay| match delay {
            Some(delay) => persist_rx.recv_timeout(delay),
            None => persist_rx
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        })
    }

    pub(crate) fn wait_for_next_tick_using(
        &self,
        fences: &mut PersistFenceBatch,
        receive: impl FnOnce(
            Option<Duration>,
        ) -> std::result::Result<PersistRequest, mpsc::RecvTimeoutError>,
    ) -> PersistWorkerWaitOutcome {
        match receive(self.next_tick_delay()) {
            Ok(request) => fences.accept(request),
            Err(mpsc::RecvTimeoutError::Timeout) => PersistWorkerWaitOutcome::Process,
            Err(mpsc::RecvTimeoutError::Disconnected) => PersistWorkerWaitOutcome::Exit,
        }
    }

    pub(crate) fn record_result(&mut self, result: &Result<()>) {
        if result.is_err() {
            self.retry_after_failure = true;
            self.retry_delay = std::cmp::min(self.retry_delay * 2, PERSIST_RETRY_MAX_DELAY);
        } else {
            self.retry_after_failure = false;
            self.retry_delay = PERSIST_RETRY_SEED_DELAY;
        }
    }

    pub(crate) fn request_shutdown(&mut self) {
        self.shutdown_requested = true;
    }

    pub(crate) fn should_exit_after_tick(&self, shutdown_requested: bool) -> bool {
        // A failed primary-state write must keep shutdown blocked so the last
        // mutation is not lost. Coordination cleanup runs on its own worker;
        // its unfinished outbox entries remain durable and never affect this
        // primary-state exit decision.
        (self.shutdown_requested || shutdown_requested) && !self.retry_after_failure
    }

    pub(crate) fn finish_fenced_tick(
        &mut self,
        result: &Result<()>,
        shutdown_requested: bool,
        fences: &mut PersistFenceBatch,
    ) -> bool {
        self.shutdown_requested |= shutdown_requested;
        self.record_result(result);
        if self.should_exit_after_tick(self.shutdown_requested) {
            // A successful final write need not contain a superseded target.
            // Such a fence gets an explicit shutdown result, not a lost sender.
            fences.fail(PersistFenceError::Shutdown);
            self.fence_retry_delay = None;
            return true;
        }
        // Successful SQL does not mean a deferred content target materialized.
        // Back off that work independently, so successful but unproductive ticks
        // cannot reset its cadence. New channel messages still wake immediately.
        fences.expire_resolved();
        self.fence_retry_delay = fences.has_pending().then(|| {
            self.fence_retry_delay
                .map_or(PERSIST_FENCE_RETRY_SEED_DELAY, |delay| {
                    (delay * 2).min(PERSIST_FENCE_RETRY_MAX_DELAY)
                })
        });
        false
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CoordinationCleanupPass {
    pub(crate) completed: usize,
    pub(crate) pending: bool,
}

pub(crate) fn process_pending_coordination_scope_deletions<F>(
    inner: &Arc<StateMutex<StateInner>>,
    mut delete_scope: F,
) -> CoordinationCleanupPass
where
    F: FnMut(&str) -> Result<bool>,
{
    let pending_scope_deletions = {
        inner
            .lock()
            .expect("state mutex poisoned")
            .pending_coordination_scope_deletions
            .iter()
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut completed = Vec::new();
    for scope_project_id in pending_scope_deletions {
        match delete_scope(&scope_project_id) {
            Ok(_) => completed.push(scope_project_id),
            Err(err) => {
                let retryable = err
                    .downcast_ref::<CoordinationBoardStoreError>()
                    .is_some_and(|store_error| {
                        store_error.kind == CoordinationBoardStoreErrorKind::Retryable
                    });
                eprintln!(
                    "[termal] coordination cleanup for deleted project \
                     `{scope_project_id}` {} leaving its durable outbox item queued for a \
                     later cleanup pass: {err:#}",
                    if retryable {
                        "is temporarily busy;"
                    } else {
                        "failed;"
                    }
                );
            }
        }
    }
    let mut inner = inner.lock().expect("state mutex poisoned");
    let mut completed_count = 0;
    for scope_project_id in completed {
        if inner
            .pending_coordination_scope_deletions
            .remove(&scope_project_id)
        {
            completed_count += 1;
        }
    }
    CoordinationCleanupPass {
        completed: completed_count,
        pending: !inner.pending_coordination_scope_deletions.is_empty(),
    }
}

pub(crate) fn process_pending_response_board_project_detachments<F>(
    inner: &Arc<StateMutex<StateInner>>,
    mut detach_project_tab: F,
) -> CoordinationCleanupPass
where
    F: FnMut(&str, &str) -> std::result::Result<(), String>,
{
    let pending_detachments = {
        inner
            .lock()
            .expect("state mutex poisoned")
            .pending_response_board_project_detachments
            .iter()
            .map(|(project_id, last_project_name)| (project_id.clone(), last_project_name.clone()))
            .collect::<Vec<_>>()
    };
    let mut completed = Vec::new();
    for (project_id, last_project_name) in pending_detachments {
        match detach_project_tab(&project_id, &last_project_name) {
            Ok(()) => completed.push((project_id, last_project_name)),
            Err(err) => {
                eprintln!(
                    "[termal] response-board tab detachment for deleted project \
                     `{project_id}` failed; leaving its durable outbox item queued for a \
                     later cleanup pass: {err}"
                );
            }
        }
    }
    let mut inner = inner.lock().expect("state mutex poisoned");
    let mut completed_count = 0;
    for (project_id, last_project_name) in completed {
        if inner
            .pending_response_board_project_detachments
            .get(&project_id)
            .is_some_and(|pending_name| pending_name == &last_project_name)
        {
            inner
                .pending_response_board_project_detachments
                .remove(&project_id);
            completed_count += 1;
        }
    }
    CoordinationCleanupPass {
        completed: completed_count,
        pending: !inner.pending_response_board_project_detachments.is_empty(),
    }
}

fn run_coordination_cleanup_worker(
    cleanup_rx: mpsc::Receiver<CoordinationCleanupRequest>,
    inner: Arc<StateMutex<StateInner>>,
    coordination_board_store: Arc<CoordinationBoardStore>,
    persistence_path: Arc<PathBuf>,
    persist_tx: mpsc::Sender<PersistRequest>,
) {
    let mut retry_state = CoordinationCleanupRetryState::default();
    loop {
        if matches!(
            retry_state.wait_for_next_tick(&cleanup_rx),
            CoordinationCleanupWaitOutcome::Shutdown
        ) {
            break;
        }
        // Coalesce redundant wake signals. Shutdown wins before any new
        // cleanup starts, so graceful shutdown never begins another possibly
        // large cascade while it is trying to join this worker.
        let mut shutdown_requested = false;
        while let Ok(request) = cleanup_rx.try_recv() {
            if matches!(request, CoordinationCleanupRequest::Shutdown) {
                shutdown_requested = true;
            }
        }
        if shutdown_requested {
            break;
        }

        let coordination_pass =
            process_pending_coordination_scope_deletions(&inner, |scope_project_id| {
                coordination_board_store.delete_scope_for_project_lifecycle(scope_project_id)
            });
        let response_board_pass = process_pending_response_board_project_detachments(
            &inner,
            |project_id, last_project_name| {
                convert_deleted_project_response_board_tab(
                    persistence_path.as_path(),
                    project_id,
                    last_project_name,
                )
                .map_err(|err| err.message)
            },
        );
        if coordination_pass.completed + response_board_pass.completed > 0
            && persist_tx.send(PersistRequest::Delta).is_err()
        {
            // The primary worker has stopped. The on-disk outbox deliberately
            // still contains these idempotently completed scopes, so the next
            // boot can replay them and durably clear the bookkeeping.
            break;
        }
        retry_state.record_pending(coordination_pass.pending || response_board_pass.pending);
    }
}

// Fixed phase labels and durations only: startup diagnostics never print
// persisted content, credentials, project names or filesystem paths.
pub(crate) fn log_startup_phase(phase: &'static str, started: &mut std::time::Instant) {
    eprintln!(
        "startup> phase={phase} elapsed_ms={}",
        started.elapsed().as_millis()
    );
    *started = std::time::Instant::now();
}

impl AppState {
    /// Builds a fully-initialized [`AppState`] from explicit paths.
    ///
    /// Heavy-lifting entry point — see the file-level comment above
    /// for the numbered list of boot steps. Safe to call from tests
    /// with a temp path (the workspace file watcher + orchestrator
    /// transition resumer are `#[cfg(not(test))]` gated so a test
    /// AppState doesn't spawn background threads that outlive the
    /// test). Errors surface I/O / parse failures from the persisted
    /// state file; consistency failures from `state/boot.rs` helpers
    /// also bubble up here. It takes no instance lock: the server
    /// enters through `AppState::new_server` (`server_instance_lock.rs`),
    /// which locks the data directory before calling it.
    #[cfg(test)]
    pub(crate) fn new_with_paths(
        default_workdir: String,
        persistence_path: PathBuf,
        orchestrator_templates_path: PathBuf,
    ) -> Result<Self> {
        let state = Self::new_before_listen_with_paths(
            default_workdir,
            persistence_path,
            orchestrator_templates_path,
        )?;
        // Direct test constructors preserve their ready-state convenience.
        // The server entry point always chooses the explicit pre-listen seam,
        // including when compiled in a test binary.
        state.run_post_listen_boot()?;
        Ok(state)
    }

    pub(crate) fn new_before_listen_with_paths(
        default_workdir: String,
        persistence_path: PathBuf,
        orchestrator_templates_path: PathBuf,
    ) -> Result<Self> {
        let mut phase_started = std::time::Instant::now();
        // Defensive: tests and other direct callers may pass an un-normalized workdir.
        let default_workdir = normalize_local_user_facing_path(&default_workdir);
        let (loaded_state, mut boot_persistence_connection) =
            load_state_for_boot(&persistence_path)?;
        if boot_persistence_connection.is_none() {
            if let Some(parent) = persistence_path.parent() {
                create_local_state_directory(parent)?;
            }
            let connection = open_sqlite_state_connection_unconfigured(&persistence_path)?;
            ensure_sqlite_state_schema_for_path(&connection, &persistence_path)?;
            boot_persistence_connection = Some(connection);
        }
        let mut inner =
            loaded_state.unwrap_or_else(|| bootstrap_default_local_state(&default_workdir));
        // Real boot keeps named-root continuations fenced until post-listen
        // boot has materialized unread mailbox wakes and restart-recovery prompts.
        inner.boot_queue_predecessors_ready = false;
        inner.boot_initial_recovery_phase_complete = false;
        if inner
            .metadata_predecessor
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
        {
            // Fresh initialization committed before this live source exists.
            // Capture its confirmed predecessor before any boot effects.
            inner.metadata_predecessor.store(
                metadata_unit_generation(
                    boot_persistence_connection.as_ref().ok_or_else(|| {
                        anyhow!("initialized boot metadata connection disappeared")
                    })?,
                )?,
                std::sync::atomic::Ordering::Release,
            );
        }
        log_startup_phase("state_load", &mut phase_started);
        prepare_federation_boot(
            &mut inner,
            &persistence_path,
            &mut boot_persistence_connection,
        )?;
        *inner
            .published_session_waits
            .lock()
            .expect("published session waits mutex poisoned") =
            PublishedSessionWaits::from_state_inner(&inner);
        log_startup_phase("federation_boot", &mut phase_started);
        let host_workdir = engram_host_workdir(&persistence_path)?;
        inner.engram_host_adapter = Arc::new(EngramHostAdapter::new(host_workdir.clone()));
        #[cfg(test)]
        TEST_ENGRAM_BOOT_TRANSPORT.with(|slot| {
            if let Some(transport) = slot.borrow().clone() {
                inner.engram_host_adapter = Arc::new(EngramHostAdapter {
                    host_workdir: host_workdir.clone(),
                    transport,
                    capabilities: Arc::default(),
                });
            }
        });
        #[cfg(test)]
        TEST_ENGRAM_BOOT_BUDGET_CLOCK.with(|slot| {
            if let Some(clock) = slot.borrow().clone() {
                inner
                    .select_test_engram_budget_clock(clock)
                    .expect("a test boot chooses its clock before any snapshot");
            }
        });
        log_startup_phase("engram_adapter", &mut phase_started);
        let discovery_scopes = collect_codex_discovery_scopes(&default_workdir, &inner.projects);
        #[cfg(test)]
        let skip_discovery = TEST_BOOT_SKIP_CODEX_DISCOVERY.with(|skip| skip.get());
        #[cfg(not(test))]
        let skip_discovery = false;
        match if skip_discovery {
            Ok(DiscoveredCodexThreads {
                threads: Vec::new(),
                subagent_thread_ids: Default::default(),
                delegation_thread_ids: Default::default(),
            })
        } else {
            discover_codex_threads(&default_workdir, &discovery_scopes)
        } {
            Ok(discovery) => {
                let DiscoveredCodexThreads { threads, .. } = discovery;
                inner.import_discovered_codex_threads(&default_workdir, threads);
            }
            Err(err) => {
                eprintln!("codex discovery> failed to load Codex thread metadata: {err:#}");
            }
        }

        log_startup_phase("codex_discovery_and_import", &mut phase_started);
        let agent_readiness_cache =
            Arc::new(RwLock::new(fresh_agent_readiness_cache(&default_workdir)));
        log_startup_phase("agent_readiness", &mut phase_started);
        let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
        let persist_observer = Arc::new(PersistObserver::default());
        persist_observer.attach_state_inner(&mut inner);
        #[cfg(test)]
        TEST_BOOT_PERSIST_TICK_SINK.with(|sink| {
            *persist_observer.test_tick_sink.lock().unwrap() = sink.borrow_mut().take();
        });
        let observer_for_persist = Arc::clone(&persist_observer);

        let persist_path_for_persist = Arc::new(persistence_path.clone());
        let persist_path_for_state = Arc::clone(&persist_path_for_persist);
        let coordination_path = resolve_coordination_persistence_path(&persistence_path);
        // Coordination bootstrap is a hard boot barrier: a fresh current schema
        // is initialized, or an existing database is validated, before either
        // store exists, before the persist worker starts, and therefore before
        // run_server can expose an HTTP listener. Legacy local schemas are
        // rejected with reset guidance rather than migrated.
        let coordination_bootstrap_connection =
            bootstrap_coordination_database(&coordination_path)?;
        let mailbox_store = Arc::new(MailboxStore::from_validated_connection(
            &coordination_path,
            coordination_bootstrap_connection,
            MAILBOX_WRITER_ADMISSION_TIMEOUT,
        )?);
        // Mailboxes and the level-triggered board deliberately share the small
        // coordination database and its FIFO writer admission, while session
        // and transcript persistence remain isolated in termal.sqlite.
        let coordination_board_store = Arc::new(CoordinationBoardStore::open(&coordination_path)?);
        log_startup_phase("coordination_store", &mut phase_started);
        // `AppState::inner` is built here (rather than inside the struct
        // literal further below) so we can share an `Arc` clone with the
        // background persist thread. The thread briefly re-locks it on
        // each tick to collect the diff; see
        // `collect_persist_delta_from_shared_state`.
        let server_instance_id = Uuid::new_v4().to_string();
        let delegation_inventory_ready =
            Arc::new(AtomicBool::new(inner.delegation_inventory_complete()));
        #[cfg(test)]
        let inner_mutex = TEST_BOOT_STATE_MUTEX.with(|hook| match hook.borrow_mut().take() {
            Some(make) => {
                let mut mutex = make(inner);
                mutex.lock_observer = Arc::new(StateLockObserver::new(&server_instance_id));
                mutex
            }
            None => StateMutex::new_for_instance(inner, &server_instance_id),
        });
        #[cfg(not(test))]
        let inner_mutex = StateMutex::new_for_instance(inner, &server_instance_id);
        let inner_arc = Arc::new(inner_mutex);
        let inner_for_persist = Arc::clone(&inner_arc);
        let inner_for_coordination_cleanup = Arc::clone(&inner_arc);
        let coordination_board_store_for_persist = Arc::clone(&coordination_board_store);
        let coordination_board_store_for_cleanup = Arc::clone(&coordination_board_store);
        let persist_path_for_coordination_cleanup = Arc::clone(&persist_path_for_persist);
        let persist_tx_for_coordination_cleanup = persist_tx.clone();
        let (coordination_cleanup_tx, coordination_cleanup_rx) =
            mpsc::channel::<CoordinationCleanupRequest>();
        let (coordination_cleanup_done_tx, coordination_cleanup_done_rx) = mpsc::channel::<()>();
        // Scope cascades run outside both boot and the primary persistence
        // worker. The project-removal outbox is already durable before this
        // worker is signaled, and a missing project cannot authorize new board
        // access while cleanup is pending. A large scope or a backlog of
        // scopes therefore cannot delay termal.sqlite persistence or opening
        // the HTTP listener.
        let coordination_cleanup_thread_handle = std::thread::Builder::new()
            .name("termal-coordination-cleanup".to_owned())
            .spawn(move || {
                run_coordination_cleanup_worker(
                    coordination_cleanup_rx,
                    inner_for_coordination_cleanup,
                    coordination_board_store_for_cleanup,
                    persist_path_for_coordination_cleanup,
                    persist_tx_for_coordination_cleanup,
                );
                let _ = coordination_cleanup_done_tx.send(());
            })
            .expect("failed to spawn coordination cleanup thread");

        // Background persist thread: drains `PersistRequest::Delta`
        // wake signals and writes the accumulated diff to SQLite.
        //
        // On each signal the thread captures a lightweight plan under
        // `inner_for_persist`, then snapshots each selected session/delegation
        // in a separate lock acquisition. This prevents a batch of large
        // transcripts from becoming one application-wide lock hold. It then
        // writes the delta with targeted
        // `INSERT OR UPDATE` per changed session and
        // `DELETE WHERE id = ?` per removed id. No `DELETE FROM sessions`
        // sweep is issued — unchanged rows stay untouched. See
        // `state/persist_delta.rs::PersistDeltaPlan` +
        // `collect_persist_delta_from_shared_state`
        // for the delta contract.
        //
        // The thread owns a `SqlitePersistConnectionCache` so the SQLite
        // connection and schema-validation cost are amortized across
        // every queued write — previously every persist opened a fresh
        // connection and re-ran the schema validation and maintenance
        // checks.
        let boot_persist_cache_seed =
            boot_persistence_connection.map(|connection| (persistence_path.clone(), connection));
        let persist_tick_signal_for_persist = inner_for_persist
            .lock()
            .expect("state mutex poisoned")
            .persist_tick_signal
            .clone();
        #[cfg(test)]
        let mut test_persist_write_hook =
            TEST_BOOT_PERSIST_WRITE_HOOK.with(|slot| slot.borrow_mut().take());
        let persist_thread_handle = std::thread::Builder::new()
            .name("termal-persist".to_owned())
            .spawn(move || {
                let mut cache = SqlitePersistConnectionCache::from_validated_connection(
                    boot_persist_cache_seed,
                );
                let mut watermark: u64 = 0;
                let mut prompt_history_carry = BTreeSet::new();
                let mut retry_state = PersistWorkerRetryState::default();
                let mut fences = PersistFenceBatch::default();
                loop {
                    let outcome = retry_state.wait_for_next_tick(&persist_rx, &mut fences);
                    if matches!(outcome, PersistWorkerWaitOutcome::Exit) {
                        fences.fail(PersistFenceError::WorkerStopped);
                        break;
                    }
                    if matches!(outcome, PersistWorkerWaitOutcome::Shutdown) {
                        retry_state.request_shutdown();
                    }
                    let observation = observer_for_persist.begin_at(std::time::Instant::now());
                    let drain_started = std::time::Instant::now();
                    // Drain any queued signals — the delta collection
                    // below captures everything that has changed since
                    // the last tick regardless of how many Delta
                    // signals queued up, so extra signals are pure
                    // duplicates. A `Shutdown` request mixed in with
                    // queued deltas latches on `retry_state` so the very
                    // last delta reaches SQLite before we exit, even if
                    // one or more write attempts fail and retry first.
                    // See bugs.md "Server restart without browser
                    // refresh can lose the last streamed message".
                    let (shutdown, drained) =
                        fences.drain_observed(&persist_rx, retry_state.shutdown_requested);
                    if shutdown {
                        retry_state.request_shutdown();
                    }
                    let (accepted, age_us) = fences.take_observer_acceptance();
                    observer_for_persist.update(|tick| {
                        tick.phases.drain_us = persist_observed_us(drain_started.elapsed());
                        tick.counts.drained_requests = drained;
                        tick.counts.accepted_fences = accepted;
                        tick.counts.pending_fences_before = fences.pending.len();
                        tick.counts.new_fence_age_max_us = age_us;
                    });

                    let mut timings = PersistTickTimings::default();
                    let mut bookkeeping_started = None;
                    // A failed tick sets none: its own retry recomputes it.
                    let mut cold_transcript_recheck_at = None;
                    let result: Result<()> = (|| {
                        fences.mark_in_tick();
                        persist_observe_phase("collect");
                        let collect_started = std::time::Instant::now();
                        let delta =
                            collect_persist_delta_from_shared_state_with_prompt_history_carry(
                                &inner_for_persist,
                                watermark,
                                &prompt_history_carry,
                            );
                        timings.collect = collect_started.elapsed();
                        persist_observe_delta(&delta);
                        let next_watermark = delta.watermark;
                        let next_prompt_history_carry = delta
                            .deferred_prompt_history_session_ids
                            .iter()
                            .cloned()
                            .collect::<BTreeSet<_>>();
                        let pending_scope_deletions = delta
                            .metadata
                            .pending_coordination_scope_deletions
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>();
                        let has_pending_response_board_detachments = !delta
                            .metadata
                            .pending_response_board_project_detachments
                            .is_empty();
                        // Persist the exact collected content. Allocation counters,
                        // individual metadata fields and collection entries have
                        // independent rows; this never rewrites app_state.
                        #[cfg(test)]
                        let persisted = match test_persist_write_hook
                            .as_mut()
                            .and_then(|hook| hook(&delta, retry_state.shutdown_requested).err())
                        {
                            Some(err) => {
                                fences.fail(PersistFenceError::WriteFailed(format!("{err:#}")));
                                Err(err)
                            }
                            None => persist_delta_with_fences_timed(
                                &mut cache,
                                &persist_path_for_persist,
                                &delta,
                                &mut fences,
                                &mut timings,
                            ),
                        };
                        #[cfg(not(test))]
                        let persisted = persist_delta_with_fences_timed(
                            &mut cache,
                            &persist_path_for_persist,
                            &delta,
                            &mut fences,
                            &mut timings,
                        );
                        {
                            let mut tick = persist_tick_signal_for_persist
                                .0
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            *tick = tick.wrapping_add(1);
                            persist_tick_signal_for_persist.1.notify_all();
                        }
                        persist_observe_phase("bookkeeping");
                        bookkeeping_started = Some(std::time::Instant::now());
                        let persisted_session_ids = match persisted {
                            Ok(persisted_session_ids) => persisted_session_ids,
                            Err(err) => {
                                // On write failure, restore only the drained
                                // explicit `removed_session_ids` into `inner` so
                                // the next tick can retry the tombstones.
                                // Without this, a transient SQLite error
                                // (locked DB, disk full, I/O error) would
                                // silently leak an orphan `sessions` row
                                // into SQLite — persist-delta planning
                                // drained the vec via `mem::take`, and
                                // since the watermark wasn't advanced the
                                // `changed_sessions` side auto-retries on
                                // the next tick, but the tombstone side
                                // has no equivalent per-row signal.
                                // `changed_sessions` and synthesized hidden-session
                                // deletes recover via mutation-stamp re-collection;
                                // only drained explicit tombstones need manual
                                // restoration.
                                if !delta.drained_explicit_tombstones.is_empty() {
                                    let mut inner =
                                        inner_for_persist.lock().expect("state mutex poisoned");
                                    inner.restore_drained_explicit_tombstones(
                                        &delta.drained_explicit_tombstones,
                                    );
                                }
                                if !delta.drained_delegation_tombstones.is_empty() {
                                    let mut inner =
                                        inner_for_persist.lock().expect("state mutex poisoned");
                                    inner.restore_drained_delegation_tombstones(
                                        &delta.drained_delegation_tombstones,
                                    );
                                }
                                return Err(err);
                            }
                        };
                        record_persisted_gemini_conversations(
                            &inner_for_persist,
                            &delta,
                            &persisted_session_ids,
                        );
                        retain_unpersisted_session_changes(
                            &inner_for_persist,
                            &delta,
                            &persisted_session_ids,
                        );
                        trim_persisted_session_tails_from_shared_state(
                            &inner_for_persist,
                            next_watermark,
                            &persisted_session_ids,
                        );
                        cold_transcript_recheck_at =
                            trim_cold_transcript_candidates_from_shared_state(
                                &inner_for_persist,
                                next_watermark,
                            );
                        // The captured bodies must outlive COMMIT and trim,
                        // then release outside StateInner. The baseline owns
                        // only weak identities and may now discard dead prefixes.
                        drop(delta);
                        cache.release_evicted_transcript_prefixes(&persisted_session_ids);
                        watermark = next_watermark;
                        prompt_history_carry = next_prompt_history_carry;
                        if !pending_scope_deletions.is_empty()
                            || has_pending_response_board_detachments
                        {
                            // Only a successful primary commit authorizes
                            // secondary cleanup. The dedicated worker removes
                            // completed outbox items in memory and wakes this
                            // worker again to persist that bookkeeping.
                            let _ =
                                coordination_cleanup_tx.send(CoordinationCleanupRequest::Process);
                        }
                        Ok(())
                    })();

                    if let Err(err) = &result {
                        eprintln!("[termal] background persist failed: {err:#}");
                    }
                    retry_state.cold_transcript_recheck_at = cold_transcript_recheck_at;
                    let should_exit = retry_state.finish_fenced_tick(
                        &result,
                        retry_state.shutdown_requested,
                        &mut fences,
                    );
                    observer_for_persist.update(|tick| {
                        tick.counts.pending_fences_after = fences.pending.len();
                        tick.phases.bookkeeping_us = bookkeeping_started
                            .map_or(0, |started| persist_observed_us(started.elapsed()));
                    });
                    observation.finish(result.is_ok(), &timings);
                    if should_exit {
                        break;
                    }
                }
                let _ = coordination_cleanup_tx.send(CoordinationCleanupRequest::Shutdown);
                // A scope cascade already in progress must not make graceful
                // shutdown wait indefinitely. Keep interrupting until the
                // worker reports completion (or its completion sender drops
                // after a panic); the short repeated check also closes the
                // race where the first interrupt lands immediately before a
                // SQLite statement starts. Then join so no cleanup thread
                // outlives its temp paths or AppState on Windows.
                loop {
                    coordination_board_store_for_persist.interrupt_current_operation();
                    match coordination_cleanup_done_rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
                if let Err(err) = coordination_cleanup_thread_handle.join() {
                    eprintln!(
                        "[termal] coordination cleanup worker join failed during shutdown: {err:?}"
                    );
                }
            })
            .expect("failed to spawn persist thread");

        log_startup_phase("primary_workers", &mut phase_started);
        let state_broadcast_mailbox = Arc::new(StateBroadcastMailbox::default());

        // Background state-broadcast thread: drains a bounded ordered mailbox
        // of immutable metadata cuts and typed deltas. Adjacent metadata cuts
        // coalesce; no snapshot crosses a delta. Only capacity loss emits a
        // recovery marker. Full DTO materialization happens on this worker.
        // Serialization and forwarding hold neither state nor mailbox lock. If a
        // large snapshot stalls this thread, the mailbox drops the oldest
        // pending work at capacity rather than blocking the commit lock.
        //
        // The stream channel holds 512 events of either kind. Tokio rounds a
        // broadcast capacity up to a power of two, so 512 is the smallest
        // capacity that covers the 128 snapshots plus 256 deltas the former
        // separate channels held together; a burst that fit them does not
        // lag here. A client that stays connected without reading keeps the
        // latest 512 events alive until they are overwritten; in a quiet
        // period when they are all snapshots that is up to 512 serialized
        // snapshots where the former state channel held 128, so the memory a
        // stalled client can pin scales with the snapshot's size. A client
        // past the capacity gets `lagged` and a recovery snapshot.
        let state_broadcast_senders = StateBroadcastSenders {
            stream_events: broadcast::channel(512).0,
            native_stream_events: broadcast::channel(512).0,
            legacy_state_subscribers: Arc::default(),
            native_only_subscribers: Arc::default(),
            full_state_request_generation: Arc::default(),
            diff_counters: Arc::default(),
            #[cfg(test)]
            state_events: broadcast::channel(128).0,
            #[cfg(test)]
            delta_events: broadcast::channel(256).0,
            #[cfg(test)]
            state_diff_events: broadcast::channel(128).0,
        };
        let mut state = Self {
            // Per-process UUID generated at boot. Every `StateResponse`
            // and `HealthResponse` carries this value so clients can
            // distinguish server-restart-driven revision rewinds from
            // out-of-order stale responses. A fresh UUID on every boot
            // guarantees the id changes exactly when the client should
            // accept a revision downgrade.
            server_instance_id,
            default_workdir,
            local_http_base_url: Arc::new(Mutex::new(None)),
            persistence_path: persist_path_for_state,
            mailbox_store,
            coordination_board_store,
            orchestrator_templates_path: Arc::new(orchestrator_templates_path),
            orchestrator_templates_lock: Arc::new(Mutex::new(())),
            engram_carried_poll_lock: Arc::new(Mutex::new(())),
            runtime_retry_slots: RuntimeRetrySlots::default(),
            state_broadcast_senders,
            file_events: broadcast::channel(256).0,
            file_events_revision: Arc::new(AtomicU64::new(0)),
            persist_tx,
            persist_observer,
            persist_thread_handle: Arc::new(Mutex::new(Some(persist_thread_handle))),
            persist_worker_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            persist_settlement_lifetime: Arc::new(PersistSettlementLifetime::default()),
            shutdown_signal_tx: Arc::new(tokio::sync::watch::channel(false).0),
            runtime_observation_lifetime: Arc::new(EngramRuntimeObservationLifetime::default()),
            capture_lifetime: Arc::new(CaptureLifetime::default()),
            state_broadcast_mailbox: Some(state_broadcast_mailbox),
            state_broadcast_worker: None,
            telegram_relay_runtime: Arc::new(Mutex::new(TelegramRelayRuntime::default())),
            shared_codex_runtime: Arc::new(Mutex::new(None)),
            shared_codex_read_only_runtime: Arc::new(Mutex::new(None)),
            shared_codex_workspace_write_runtime: Arc::new(Mutex::new(None)),
            owned_codex_servers: OwnedCodexServerRegistry::default(),
            codex_account: Arc::default(),
            codex_token_usage: Arc::default(),
            shared_codex_exit_claims: Arc::new(Mutex::new(HashSet::new())),
            agent_runtime_spawning_enabled: true,
            #[cfg(test)]
            test_acp_runtime_overrides: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            test_agent_setup_failures: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            test_federation_durability_clock: EngramBudgetClock::Real,
            agent_readiness_cache,
            agent_readiness_refresh_lock: Arc::new(Mutex::new(())),
            federation_peer_handles: FederationPeerHandles::default(),
            host_utilization: Arc::new(host::utilization::Cache::default()),
            federation_executor_wake_signal: Arc::new(FederationExecutorWakeSignal::default()),
            test_run_phase_traces: TestRunPhaseTraces::default(),
            remote_registry: Arc::new(
                std::thread::spawn(RemoteRegistry::new)
                    .join()
                    .expect("remote registry init thread panicked")?,
            ),
            remote_sse_fallback_resynced_revision: Arc::new(Mutex::new(HashMap::new())),
            remote_delta_replay_cache: Arc::new(Mutex::new(RemoteDeltaReplayCache::default())),
            remote_delta_hydrations_in_flight: Arc::new(Mutex::new(HashSet::new())),
            remote_lifecycle_actions_in_flight: Arc::new(Mutex::new(HashSet::new())),
            terminal_local_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
                TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT,
            )),
            terminal_remote_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
                TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT,
            )),
            acceptance_evaluation_submit_permits: Arc::new(tokio::sync::Semaphore::new(
                ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY,
            )),
            stopping_orchestrator_ids: Arc::new(Mutex::new(HashSet::new())),
            stopping_orchestrator_session_ids: Arc::new(Mutex::new(HashMap::new())),
            delegation_inventory_ready,
            inner: inner_arc,
            // A test boot's guarded root is held from construction, so every
            // clone that boot hands to a worker below shares it.
            #[cfg(test)]
            test_temp_root: test_boot_temp_root(),
        };
        log_startup_phase("state_assembly_and_remote_registry", &mut phase_started);
        state.warm_state_projection_cache();
        state.state_broadcast_worker = Some(Arc::new(StateBroadcastWorker::start(state.clone())));
        log_startup_phase("state_projection", &mut phase_started);
        let remote_config_publication = {
            let inner = state.inner.lock().expect("state mutex poisoned");
            // Persist first so a boot failure cannot abandon a publication
            // before its retired-connection teardown phase. The registry is
            // new here, but preserving the publish/finish invariant keeps this
            // path safe if boot ever seeds connections earlier.
            state.persist_internal_locked(&inner)?;
            // Seed settings-owned registry authority before any restored bridge
            // can issue a remote request after restart.
            state
                .remote_registry
                .publish_configs(&inner.preferences.remotes)
        };
        let bridges_to_restart = state
            .remote_registry
            .finish_config_publication(remote_config_publication);
        if !bridges_to_restart.is_empty() {
            eprintln!(
                "[termal] boot remote registry unexpectedly returned bridge restarts before restore: {}",
                bridges_to_restart.join(", ")
            );
            for remote_id in bridges_to_restart {
                state.start_remote_event_bridge_by_id(&remote_id);
            }
        }
        log_startup_phase("remote_configuration", &mut phase_started);
        state.restore_remote_event_bridges();
        log_startup_phase("remote_bridges", &mut phase_started);
        #[cfg(not(test))]
        state.spawn_workspace_file_watcher();
        #[cfg(not(test))]
        state.spawn_test_run_index();
        log_startup_phase("background_discovery", &mut phase_started);
        // Full delegation inventory and runtime recovery start only after the
        // listener binds and publishes the base URL. The returned state carries
        // the completeness fence even in tests of the production entry point.
        Ok(state)
    }

    /// Boot work that RESUMES or SPAWNS session runtimes. MUST run only after the HTTP
    /// listener is bound and `set_local_http_base_url` has published the real address, so the
    /// TermAl MCP bridges these runtimes spawn are configured with the correct base URL and
    /// can reach a listening backend. Each step self-persists / self-commits, so
    /// deferring this work past the boot persist above is safe.
    #[cfg(test)]
    pub(crate) fn run_post_listen_boot(&self) -> Result<()> {
        let inventory = self.load_delegation_inventory_observed(|_| {});
        self.restore_codex_account();
        inventory?;
        self.run_post_listen_boot_after_inventory();
        Ok(())
    }

    /// Inventory-dependent routes remain fenced while an owned worker restores
    /// the full inventory and only then prepares and runs boot recovery.
    pub(crate) fn start_post_listen_boot(&self) -> Result<std::thread::JoinHandle<()>> {
        self.start_post_listen_boot_observed(|_| {})
    }

    pub(crate) fn start_post_listen_boot_observed(
        &self,
        observe: impl FnMut(&str) + Send + 'static,
    ) -> Result<std::thread::JoinHandle<()>> {
        let state = self.clone();
        std::thread::Builder::new()
            .name("termal-post-listen-boot".to_owned())
            .spawn(move || {
                let inventory = state.load_delegation_inventory_observed(observe);
                // Restore the account before any boot recovery can dispatch a
                // saved Codex prompt. The inventory is already published.
                state.restore_codex_account();
                let result = (|| -> Result<()> {
                    inventory?;
                    state.run_post_listen_boot_after_inventory();
                    Ok(())
                })();
                if let Err(error) = result {
                    // Fail closed: delegation_inventory_http_guard keeps
                    // session/state/mailbox routes returning 503 while
                    // delegation inventory readiness remains false, and
                    // boot_queue_predecessors_ready stays false so background
                    // drains never bypass unrecovered mailbox or restart
                    // predecessors.
                    eprintln!("startup> post-listen recovery unavailable: {error:#}");
                }
            })
            .context("failed spawning post-listen boot recovery worker")
    }

    fn run_post_listen_boot_after_inventory(&self) {
        #[cfg(not(test))]
        {
            self.spawn_runtime_retry_tick();
            self.spawn_engram_verification_ticks();
        }
        // Structured reviewer envelopes live in coordination.sqlite. Recover
        // them before wait reconciliation so a restart between mailbox append
        // and primary-state recording cannot resume a parent with a false
        // unavailable result.
        self.reconcile_durable_delegation_review_submissions_after_boot();
        self.resume_runtime_observation_reports();
        self.recover_federation_executor_after_boot();
        // Materialize unread mailbox wakes before either workflow reconciler can
        // queue and dispatch a durable resume. That preserves FIFO ordering:
        // the workflow activation drains the recovered mailbox wake first.
        self.reconcile_unread_mailbox_wakeups_after_boot();
        self.resume_interrupted_root_sessions_after_boot();
        // Place recovered rejected waits in FIFO order behind protected stored
        // history, recovered leading mailbox wakes, and any restart-recovery
        // prompt while the boot predecessor barrier is still active. Any
        // session whose row-bound commit fails stays held behind its
        // per-session barrier while healthy sessions proceed through release.
        let boot_rejected = self.requeue_boot_rejected_wait_rows();
        // Activate persisted or newly settled named-root continuations only
        // after boot has materialized unread mailbox wakes, restart-recovery
        // prompts, and recovered rejected waits ahead of them in FIFO order.
        let deferred_ordinary = self.release_boot_queue_predecessors_and_wake_continuations();
        for (session_id, prompt_id) in boot_rejected.durability_requests {
            self.request_queued_prompt_durability(&session_id, &prompt_id);
        }
        self.request_recovered_wait_rows_after_boot_placement();
        if let Err(err) = self.reconcile_delegation_waits_after_boot() {
            eprintln!("delegation wait> failed reconciling pending waits after boot: {err:#}");
        }
        if let Err(err) = self.resume_pending_orchestrator_transitions() {
            eprintln!("orchestrator> failed resuming pending transitions: {err:#}");
        }
        let attempted_workflows = self.dispatch_orphaned_workflow_prompts_returning_attempted();
        self.dispatch_boot_deferred_ordinary_wakes(deferred_ordinary, &attempted_workflows);
        let ready_after_boot = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            inner.boot_initial_recovery_phase_complete = true;
            if self.host_is_shutting_down() {
                Vec::new()
            } else {
                Self::claim_boot_proof_ready_sessions_locked(&mut inner)
            }
        };
        for session_id in ready_after_boot {
            self.finish_boot_session_recovery_with_in_flight_guard(&session_id);
        }
        // The handoff watchdog starts only after the boot reconcile above, so
        // its first pass cannot race it; that first pass is the ledger's own
        // boot reconcile (a changed claim, a lost offer prompt).
        #[cfg(not(test))]
        self.spawn_handoff_watchdog();
    }
}
