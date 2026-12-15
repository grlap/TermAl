// The `AppState` struct, a clonable handle: the process identity and
// paths, the stores, channels and registries, runtime-only coordination,
// and the state behind its mutex (`inner`). Its methods are in the files
// of the areas they serve; this file has only the test helper for the
// temporary root. New file, split from state.rs.

use crate::codex::owned_server::OwnedCodexServerRegistry;
use crate::codex::{CodexAccountControl, CodexTokenUsageDiagnostics};
use crate::coordination::board::CoordinationBoardStore;
#[cfg(test)]
use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::unadmitted::EngramRuntimeObservationLifetime;
use crate::federation::executor::FederationExecutorWakeSignal;
use crate::federation::runtime::FederationPeerHandles;
use crate::host;
use crate::host_reads::capture_lifetime::CaptureLifetime;
use crate::mailboxes::MailboxStore;
use crate::persist::PersistObserver;
use crate::prompt_queue::RuntimeRetrySlots;
use crate::remote::RemoteRegistry;
use crate::session::SharedCodexRuntime;
#[cfg(test)]
use crate::session::TestAcpRuntimeOverride;
use crate::state::app_boot::PersistSettlementLifetime;
use crate::state::broadcast::{StateBroadcastMailbox, StateBroadcastSenders};
use crate::state::broadcast_worker::StateBroadcastWorker;
use crate::state::inner::StateInner;
use crate::state::mutex::StateMutex;
use crate::state::persist_delta::PersistRequest;
use crate::state::readiness::AgentReadinessCache;
use crate::state::remote_delta_replay::{RemoteDeltaHydrationKey, RemoteDeltaReplayCache};
use crate::telegram::TelegramRelayRuntime;
use crate::test_run::TestRunPhaseTraces;
#[cfg(test)]
use crate::test_support::temp_root::TestTempRoot;
#[cfg(test)]
use crate::wire::Agent;
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::path::Path as FsPath;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use tokio::sync::broadcast;

#[derive(Clone)]
pub(crate) struct AppState {
    /// Per-process UUID generated at `AppState::new_with_paths` boot.
    /// Carried on every `StateResponse` and `HealthResponse` so clients
    /// can distinguish "revision decreased because the server just
    /// restarted" from "revision decreased because this response is
    /// stale". The frontend's `shouldAdoptSnapshotRevision` uses a
    /// mismatch between this id and its `lastSeenServerInstanceIdRef`
    /// as the signal to accept a revision downgrade.
    pub(crate) server_instance_id: String,
    pub(crate) default_workdir: String,
    /// Local HTTP origin for agent-facing bridge processes that need to call
    /// TermAl's own API. Set after the server socket is bound; falls back to
    /// TERMAL_BASE_URL/TERMAL_PORT for tests and non-server modes.
    pub(crate) local_http_base_url: Arc<Mutex<Option<String>>>,
    pub(crate) persistence_path: Arc<PathBuf>,
    /// Durable neutral coordination mailboxes use their own long-lived SQLite
    /// connection. This deliberately bypasses the asynchronous state persist
    /// worker: append/fetch/ack must remain available during and after worker
    /// shutdown, and committed messages must be visible before any receiver
    /// wake-up is attempted.
    pub(crate) mailbox_store: Arc<MailboxStore>,
    /// Level-triggered sibling of the mailbox store for versioned,
    /// per-repository coordination facts. Mailbox and board each keep one
    /// long-lived connection to coordination.sqlite and share that file's FIFO
    /// writer admission, isolated from termal.sqlite session/transcript writes.
    /// Board writes never wake a session — activation stays mailbox-only.
    pub(crate) coordination_board_store: Arc<CoordinationBoardStore>,
    pub(crate) orchestrator_templates_path: Arc<PathBuf>,
    /// Must not be held at the same time as `self.inner`; template file I/O happens
    /// outside the main state mutex so we never invert lock ordering.
    pub(crate) orchestrator_templates_lock: Arc<Mutex<()>>,
    /// Serializes carried-run polls (`EngramHost::test_run_tick`), so a
    /// terminal read made off the state lock is stored before another poll,
    /// or a checkpoint's settlement after it, can read the same run.
    pub(crate) engram_carried_poll_lock: Arc<Mutex<()>>,
    /// The host-wide retry slots, at most four held at once
    /// (`RuntimeRetrySlots` in provider_capacity_retry.rs): the
    /// provider-capacity retry tick holds one for each session it looks at,
    /// and the runtime-observation worker one for each closing capture and
    /// each delivery step.
    pub(crate) runtime_retry_slots: RuntimeRetrySlots,
    /// Where published snapshots and deltas go: the ordered stream
    /// `/api/events` reads, plus per-kind observer channels in test builds.
    pub(crate) state_broadcast_senders: StateBroadcastSenders,
    pub(crate) file_events: broadcast::Sender<String>,
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) file_events_revision: Arc<AtomicU64>,
    /// Background persistence channel. `persist_internal_locked` sends a
    /// pre-cloned `PersistedState` snapshot through this channel; a
    /// dedicated thread serializes it to JSON and writes the file so the
    /// state mutex is never held during I/O.
    pub(crate) persist_tx: mpsc::Sender<PersistRequest>,
    pub(crate) persist_observer: Arc<PersistObserver>,
    /// Handle to the background persist thread. Wrapped in
    /// `Arc<Mutex<Option<_>>>` so that:
    ///   - `AppState` stays `Clone` (the handle is shared, not duplicated),
    ///   - exactly one shutdown caller can `take()` the handle and join,
    ///   - subsequent shutdown calls block behind the join owner and then
    ///     become a safe no-op.
    /// Populated by `AppState::new_with_paths` after spawning the thread.
    /// `None` for test-only constructors that don't spawn the thread —
    /// `shutdown_persist_blocking` then has nothing to wait on.
    pub(crate) persist_thread_handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// `true` while the background persist worker may still be alive and able
    /// to drain `PersistRequest::Delta` signals; flipped to `false` by
    /// `shutdown_persist_blocking` only AFTER the worker thread has joined.
    /// Read by `commit_delta_locked` (and any other path that stamps a
    /// mutation without sending its own persist signal) to switch from
    /// the async-worker path to a synchronous full-state JSON write. Once the
    /// flag is false, the worker is demonstrably gone and cannot race the
    /// synchronous fallback with its final drain/write; no future worker drain
    /// can persist a mutation stamped after that point.
    /// See bugs.md "Post-shutdown persistence writes still leave a
    /// post-collection-pre-join window".
    pub(crate) persist_worker_alive: Arc<std::sync::atomic::AtomicBool>,
    /// Graceful-shutdown signal for long-lived SSE streams. Triggered by
    /// `main.rs::shutdown_signal` (Ctrl+C / SIGTERM) before the
    /// `axum::serve` graceful-shutdown future resolves; SSE handlers
    /// `subscribe()` and exit their `tokio::select!` loops when the
    /// channel value flips to `true`. Without this, `with_graceful_shutdown`
    /// would block forever waiting for SSE streams to finish — the
    /// broadcast receivers in `state_events` only return `Closed` when the
    /// last `AppState` clone drops, but `shutdown_state` keeps a clone
    /// alive for the post-serve persist drain.
    ///
    /// Uses `tokio::sync::watch` rather than `tokio::sync::Notify` because
    /// `Notify::notify_waiters()` is *not* sticky: a waiter that subscribes
    /// after the notification fires never wakes. With `watch`, the value
    /// `true` is durable — a receiver constructed *after* `send(true)` can
    /// `borrow_and_update()` and see it immediately, so `/api/events`
    /// connections accepted just before Ctrl+C are guaranteed to observe
    /// the shutdown signal regardless of registration ordering. See
    /// bugs.md "One-shot SSE shutdown notification can be missed before
    /// waiter registration" / "Graceful shutdown blocks forever waiting
    /// for SSE streams to drain".
    pub(crate) shutdown_signal_tx: Arc<tokio::sync::watch::Sender<bool>>,
    pub(crate) runtime_observation_lifetime: Arc<EngramRuntimeObservationLifetime>,
    /// Host-owned persist-fence settlement workers, joined on persist shutdown.
    pub(crate) persist_settlement_lifetime: Arc<PersistSettlementLifetime>,
    /// Host-owned capture handles and cancellation, outside the state mutex.
    pub(crate) capture_lifetime: Arc<CaptureLifetime>,
    /// Background SSE state/delta broadcast mailbox. `publish_snapshot`
    /// stores a pre-built `StateResponse` here; a dedicated thread serializes
    /// snapshots to JSON and forwards each queued item to the matching SSE
    /// broadcast channel, so the state mutex is never held during the
    /// O(sessions × messages) serialization pass. Consecutive snapshots
    /// coalesce, but retained snapshot-before-delta ordering is preserved so
    /// browsers do not observe delta N+1 before state N. The queue is bounded
    /// and drops the oldest pending work when full, matching the bounded nature
    /// of the downstream broadcast channels without blocking producers that
    /// still hold the state mutex. Dropped deltas surface as ordinary revision
    /// gaps to clients, which then repair from `/api/state`.
    pub(crate) state_broadcast_mailbox: Option<Arc<StateBroadcastMailbox>>,
    pub(crate) state_broadcast_worker: Option<Arc<StateBroadcastWorker>>,
    /// Owns the optional in-process Telegram relay runtime for this app
    /// instance. Kept outside `StateInner` because it is live process state
    /// (thread handle, shutdown flag, status), not durable app data.
    pub(crate) telegram_relay_runtime: Arc<Mutex<TelegramRelayRuntime>>,
    /// Lazily created shared Codex app-server reused across Codex sessions.
    pub(crate) shared_codex_runtime: Arc<Mutex<Option<SharedCodexRuntime>>>,
    /// The app-server for read-only-sandbox Codex sessions on Windows
    /// (`SharedCodexProfile::ReadOnlySandbox`), started on first demand like
    /// the default one.
    pub(crate) shared_codex_read_only_runtime: Arc<Mutex<Option<SharedCodexRuntime>>>,
    /// A separate Windows workspace-write worker process; its lifecycle must
    /// not retire read-only reviewers or default-profile root threads.
    pub(crate) shared_codex_workspace_write_runtime: Arc<Mutex<Option<SharedCodexRuntime>>>,
    /// Delegation-owned app-servers by runtime id, with the profile whose
    /// Codex home they use (`codex/owned_server.rs`).
    pub(crate) owned_codex_servers: OwnedCodexServerRegistry,
    pub(crate) codex_account: Arc<CodexAccountControl>,
    /// Bounded in-memory per-turn Codex token-usage diagnostics. Kept outside
    /// `StateInner` so event ingestion and diagnostic reads never contend on
    /// the main state lock or touch SQLite.
    pub(crate) codex_token_usage: Arc<CodexTokenUsageDiagnostics>,
    /// Runtime ids whose exit cascade has already been claimed. Several
    /// worker threads may report one shared-process death; only the first may
    /// terminalize sessions or rebind Engram.
    pub(crate) shared_codex_exit_claims: Arc<Mutex<HashSet<String>>>,
    /// Whether this state may launch real local agent subprocesses. Production
    /// states enable spawning; lightweight test states disable it so ordinary
    /// state-transition tests cannot accidentally retain real agent runtimes.
    pub(crate) agent_runtime_spawning_enabled: bool,
    #[cfg(test)]
    pub(crate) test_acp_runtime_overrides: Arc<Mutex<Vec<TestAcpRuntimeOverride>>>,
    #[cfg(test)]
    pub(crate) test_agent_setup_failures: Arc<Mutex<Vec<(Agent, String)>>>,
    // Controlled success fixtures share the fence's existing scripted clock.
    // Production states always run federation durability fences on real time.
    #[cfg(test)]
    pub(crate) test_federation_durability_clock: EngramBudgetClock,
    /// Cached app-level agent readiness lives outside `self.inner` so full
    /// snapshots can clone the latest value without filesystem work under the
    /// main state mutex.
    pub(crate) agent_readiness_cache: Arc<RwLock<AgentReadinessCache>>,
    /// Serializes cache refreshes so concurrent snapshot requests do not all
    /// repeat the same readiness filesystem probes.
    pub(crate) agent_readiness_refresh_lock: Arc<Mutex<()>>,
    /// Owns SSH-backed remote connections and their event bridges.
    pub(crate) remote_registry: Arc<RemoteRegistry>,
    /// Runtime-only handles; the supervisor owns insert/remove and shutdown.
    pub(crate) federation_peer_handles: FederationPeerHandles,
    /// Observational cache; never persisted or used for execution admission.
    pub(crate) host_utilization: Arc<host::utilization::Cache>,
    pub(crate) federation_executor_wake_signal: Arc<FederationExecutorWakeSignal>,
    pub(crate) test_run_phase_traces: TestRunPhaseTraces,
    /// Tracks the newest `_sseFallback` revision already recovered per remote
    /// so duplicate or older fallback events do not trigger redundant
    /// blocking `/api/state` fetches.
    pub(crate) remote_sse_fallback_resynced_revision: Arc<Mutex<HashMap<String, u64>>>,
    /// Exact remote-delta payload identities for every successfully applied
    /// inbound delta. Suppresses same-revision payload-identical replays from a
    /// misbehaving remote/SSE retry; sibling same-revision deltas with different
    /// payloads still apply. Per-remote entries are cleared on event-stream
    /// continuity loss.
    pub(crate) remote_delta_replay_cache: Arc<Mutex<RemoteDeltaReplayCache>>,
    /// Remote session transcript hydrations currently being fetched because a
    /// delta reached an unloaded proxy session. The key includes the authority
    /// generation so endpoint B is never blocked by endpoint A's retired
    /// request for the same remote/session ids. Same-generation duplicates skip
    /// the narrow unloaded-transcript path and are left un-replayed until a
    /// later event or the in-flight fetch repairs the transcript.
    pub(crate) remote_delta_hydrations_in_flight: Arc<Mutex<HashSet<RemoteDeltaHydrationKey>>>,
    /// Remote register/upgrade lifecycle actions currently running. The UI
    /// disables buttons while pending, but this backend guard is the
    /// correctness boundary for duplicate browser tabs or direct API retries.
    pub(crate) remote_lifecycle_actions_in_flight: Arc<Mutex<HashSet<String>>>,
    pub(crate) terminal_local_command_semaphore: Arc<tokio::sync::Semaphore>,
    pub(crate) terminal_remote_command_semaphore: Arc<tokio::sync::Semaphore>,
    /// Shared by submission, replay and evidence reads for this server.
    pub(crate) acceptance_evaluation_submit_permits: Arc<tokio::sync::Semaphore>,
    pub(crate) stopping_orchestrator_ids: Arc<Mutex<HashSet<String>>>,
    pub(crate) stopping_orchestrator_session_ids: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    /// Lock-free fast-path flag shared across all clones of this `AppState`
    /// indicating that startup delegation inventory loading has reached
    /// finalized `DelegationInventoryState::Ready`. Set once by production
    /// startup (either built over a fresh `Ready` state with no load pending,
    /// or after `commit_locked` succeeded in `load_delegation_inventory_observed`).
    ///
    /// Written only while holding `self.inner` and read without locking by
    /// `delegation_inventory_http_guard`. When clear, the guard falls back to
    /// locking `self.inner`. Any future production writer that writes a
    /// non-`Ready` value to `StateInner::delegation_inventory` on a live state
    /// must clear this flag in the same `self.inner` lock hold.
    pub(crate) delegation_inventory_ready: Arc<AtomicBool>,
    pub(crate) inner: Arc<StateMutex<StateInner>>,
    /// Test directories live until the final AppState clone drops. This field
    /// stays last so every store, SQLite connection, and state handle above is
    /// closed before Windows attempts recursive removal.
    #[cfg(test)]
    pub(crate) test_temp_root: Option<Arc<TestTempRoot>>,
}

#[cfg(test)]
impl AppState {
    pub(crate) fn test_temp_root_path(&self) -> Option<&FsPath> {
        self.test_temp_root.as_deref().map(TestTempRoot::path)
    }
}
