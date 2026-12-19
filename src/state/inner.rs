// The `StateInner` struct, the state the state mutex (mutex.rs) protects,
// with its constructor and the bookkeeping of each remote's applied
// revisions: whether a remote's snapshot or delta revision is stale, and
// recording the revisions applied. Also `bootstrap_default_local_state`,
// the state the server starts with when none was loaded, and
// `RuntimeMatchOutcome`. The other methods of `StateInner` are in
// inner_methods.rs, boot.rs and, outside this module, the areas' own files.
// New file, split from state.rs.

use crate::SessionSequence;
use crate::acceptance::{
    AcceptanceEvidenceRecovery, AcceptanceRetiredCheckReceipt, EngramNamingInFlightEntry,
};
use crate::claude::ClaudeOrphanedWork;
use crate::cold_transcript::ColdTranscriptState;
#[cfg(test)]
use crate::declared_run::{DeclaredRunSnapshot, DeclaredRunSource};
use crate::delegations::{
    DelegationInventoryState, FollowupAdmissionReservation, ReviewPacketRetentionFailure,
};
#[cfg(test)]
use crate::engram::declared_tests::EngramDeclaredBinding;
use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::host_adapter::{
    EngramAuthorityStoreKey, EngramHostAdapter, EngramRetiredWorkAuthorityGrant,
};
use crate::engram::import::EngramImportReconciliationState;
use crate::engram::named_root::EngramRetainedRunReads;
use crate::engram::named_root::{
    EngramNamedRootJournal, EngramNamedRootReleaseAudit, EngramRootReclamationSchedule,
    EngramWorkNamingHistory,
};
use crate::engram::session_obligations::EngramSessionObligationLedger;
#[cfg(test)]
use crate::engram::source::EngramBasisPlace;
#[cfg(test)]
use crate::engram::source::EngramSourceCapture;
#[cfg(test)]
use crate::engram::source::{EngramSourceOwnerAuthority, EngramSourceOwnerPin};
use crate::engram::source::{EngramSourceSightingOwner, EngramWorkSourceRoot};
use crate::engram::turn_checks::{EngramHazardIndexCache, EngramReportedCommandStarts};
use crate::engram::verification_record::{EngramVerificationRecordLook, TestRunVerificationAck};
use crate::federation::diagnostics::{
    FederationAttestationObservation, FederationDurabilityDiagnostics,
};
use crate::federation::mailbox::FederationCatalogChildren;
use crate::federation::registry::FederationState;
use crate::orchestrators::OrchestratorInstance;
use crate::persist::{PersistMetadataWatermarkState, PersistTracked, PersistTrackedVec};
use crate::session_waits::{PublishedSessionWaits, SessionIdIndex};
#[cfg(test)]
use crate::state::app_state::AppState;
use crate::state::broadcast_worker::StateProjectionCache;
use crate::state::lock_observer::next_state_lock_epoch;
use crate::state::reset_fences::EngramProjectResetFences;
use crate::test_run::TestRunIndex;
use crate::test_run::{
    RemoteTestRunFacts, TestRunCardRef, TestRunCompactedStore, TestRunObservationStore,
    TestRunRegistrationStore, TestRunWaitRecord,
};
use crate::turns::{AppPreferences, default_local_remote_id};
#[cfg(test)]
use crate::wire::ApiError;
use crate::wire::{
    Agent, CodexState, DelegationRecord, DelegationWaitRecord, Project, WorkspaceLayoutDocument,
};
use crate::workspace_watch::WorkspaceWatchLiveRoots;
#[cfg(test)]
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(test)]
use std::path::Path as FsPath;
use std::sync::{Arc, Condvar, Mutex};
#[cfg(test)]
use std::time::Duration;

/// Handles bootstrap default local state.
pub(crate) fn bootstrap_default_local_state(default_workdir: &str) -> StateInner {
    let mut inner = StateInner::new();
    let default_project =
        inner.create_project(None, default_workdir.to_owned(), default_local_remote_id());
    inner.create_session(
        Agent::Codex,
        Some("Codex Live".to_owned()),
        default_workdir.to_owned(),
        Some(default_project.id.clone()),
        None,
    );
    inner.create_session(
        Agent::Claude,
        Some("Claude Live".to_owned()),
        default_workdir.to_owned(),
        Some(default_project.id.clone()),
        None,
    );
    inner
}

/// Describes whether a runtime-gated mutation actually applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum RuntimeMatchOutcome {
    Applied,
    SessionMissing,
    RuntimeMismatch,
}

/// Represents state inner.
pub(crate) struct StateInner {
    pub(crate) metadata_predecessor: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) metadata_watermarks: Arc<Mutex<PersistMetadataWatermarkState>>,
    /// Process-local projections; a restored/replaced StateInner starts cold.
    /// Lock only under StateInner. Its session summary handle is the one part
    /// cut consumers use after release (`broadcast_worker.rs`).
    pub(crate) state_projection_cache: Mutex<StateProjectionCache>,
    // Runtime identity of this whole value, refreshed by construction/restore.
    // Never persisted; replacing it cannot join observations across reloads.
    pub(crate) state_lock_epoch: u64,
    pub(crate) federation: PersistTracked<FederationState>,
    pub(crate) federation_durable: bool,
    pub(crate) federation_durability_diagnostics: FederationDurabilityDiagnostics,
    pub(crate) federation_continuity_lost: bool,
    pub(crate) federation_attestation: HashMap<String, FederationAttestationObservation>,
    pub(crate) codex: PersistTracked<CodexState>,
    /// Process/runtime side of the optional Engram host adapter. Callers may
    /// clone this handle while holding `inner`, but must release the state
    /// mutex before invoking any control operation.
    pub(crate) engram_host_adapter: Arc<EngramHostAdapter>,
    /// One clock domain for control/authority budgets; runtime-only and shared
    /// with targets and recovery workers. Fixtures opt in before operations.
    /// Read only through `StateInner::engram_budget_clock_snapshot`.
    pub(crate) engram_budget_clock: EngramBudgetClock,
    /// Whether a fixture chose this state's clock (a scripted clock, or Real
    /// on purpose); a later choice keeps it (`engram/host_adapter/budget.rs`).
    #[cfg(test)]
    pub(crate) engram_budget_clock_selected: bool,
    /// Snapshots taken of the clock, so a fixture that chooses one after a
    /// target or worker already holds the old clock fails at once.
    #[cfg(test)]
    pub(crate) engram_budget_clock_snapshots: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) test_engram_authority_ack_boundary: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// Real time a delegation child's first turn waits before its admission,
    /// after the child's best-effort bind (`start_delegation_child_turn`): a
    /// scheduler delay a test can apply on purpose.
    #[cfg(test)]
    pub(crate) test_delegation_child_admission_stall: Option<Duration>,
    /// Runtime-only cache of projects whose non-empty `.engram-project`
    /// marker was confirmed off the global state mutex. Hot locked paths may
    /// consult this set but must never touch the filesystem themselves.
    pub(crate) engram_declared_project_ids: HashSet<String>,
    /// Projects whose `.engram-project` marker has been observed in this
    /// process. The first observation seeds the cache; later changes reset
    /// already-created runtimes so their MCP configuration follows the marker.
    pub(crate) engram_declaration_checked_project_ids: HashSet<String>,
    /// Runtime-only project fence used while Engram connection settings drain
    /// the old sidecars. It prevents newly-created delegations from binding to
    /// the old connection between the reset snapshot and commit.
    pub(crate) engram_project_resets: EngramProjectResetFences,
    pub(crate) preferences: PersistTracked<AppPreferences>,
    /// Runtime retry marker for settings mutations that changed memory but
    /// failed synchronous persistence. An identical request must retry the
    /// write instead of reporting success merely because the values already
    /// match memory.
    pub(crate) settings_persist_dirty: bool,
    /// Tracks whether the dirty settings include remote routing so repeated
    /// failures keep the operator warning specific and accurate.
    pub(crate) remote_settings_persist_dirty: bool,
    /// A remote delta mutated in-memory state but its synchronous persistence
    /// attempt returned an error. Exact redelivery may now be a semantic no-op,
    /// so those paths must retry the full snapshot before advancing remote
    /// revision/replay bookkeeping.
    pub(crate) remote_delta_persist_dirty: bool,
    pub(crate) revision: u64,
    pub(crate) next_session_number: usize,
    pub(crate) next_message_number: u64,
    /// Stable project records used by local and remote session routing.
    pub(crate) projects: PersistTracked<Vec<Project>>,
    /// Host-level fail-closed ledger for Engram work-authority tuples that
    /// TermAl retired. Unlike project settings, this survives project deletion
    /// so recreating the same Engram store cannot reuse a retired credential.
    pub(crate) engram_retired_work_authority_grants:
        PersistTracked<Vec<EngramRetiredWorkAuthorityGrant>>,
    pub(crate) engram_session_obligations: PersistTracked<EngramSessionObligationLedger>,
    // Lazily activated import-reconciliation journal: NotActivated until the
    // first enrollment or hold intent (persist/import_reconciliation.rs).
    // Tracked so an unchanged journal is omitted from delta captures.
    pub(crate) engram_import_reconciliation: PersistTracked<EngramImportReconciliationState>,
    /// The source roots agents named for claimed Engram work
    /// (`engram/source/roots.rs`), persisted so a restart keeps them.
    pub(crate) engram_work_source_roots: PersistTracked<Vec<EngramWorkSourceRoot>>,
    pub(crate) engram_named_root_journal: PersistTrackedVec<EngramNamedRootJournal>,
    /// Per-fixture capacity for bounded lifecycle witnesses; never persisted.
    #[cfg(test)]
    pub(crate) test_engram_named_root_journal_limit: Option<usize>,
    pub(crate) engram_work_naming_history: PersistTrackedVec<EngramWorkNamingHistory>,
    /// The operator releases of retained named roots, newest last
    /// (`engram/named_root/release.rs`), persisted as their audit.
    pub(crate) engram_named_root_release_audit: PersistTrackedVec<EngramNamedRootReleaseAudit>,
    pub(crate) engram_source_sightings: PersistTrackedVec<EngramSourceSightingOwner>,
    pub(crate) engram_root_read_cursor: BTreeMap<EngramAuthorityStoreKey, String>,
    pub(crate) engram_authority_read_cursor: BTreeMap<EngramAuthorityStoreKey, String>,
    /// Bounded background reads of retained runs at startup and turn
    /// opening (`engram/named_root/retained_runs.rs`). Not persisted.
    pub(crate) engram_retained_run_reads: EngramRetainedRunReads,
    /// Bounded per-session memory of explicit-ID reported command starts
    /// (`engram/turn_checks/reported_starts.rs`), capped at
    /// `ENGRAM_REPORTED_COMMAND_START_LIMIT` per session and cleared by
    /// `record_removed_session`. Not persisted: a restart drops it so later
    /// completions fail closed as before.
    pub(crate) engram_reported_command_starts: EngramReportedCommandStarts,
    pub(crate) engram_root_reclamation: EngramRootReclamationSchedule,
    /// The generation the last new source-root name got; the next is one
    /// more, so no generation is given twice, even after a clear. Persisted
    /// (`PersistedState`), and on restore raised to the highest generation
    /// stored, the orphans' included. An evaluation's root check
    /// (`AcceptanceEvaluationSourceRoot::still_named`) compares the root as
    /// well as the generation.
    pub(crate) engram_source_root_generation: u64,
    /// Durable outbox of project scopes whose coordination-board data must be
    /// fenced and removed after the project deletion reaches termal.sqlite.
    /// The dedicated cleanup worker removes an item in memory only after the
    /// fence/cascade succeeds, then wakes primary persistence to durably clear
    /// it; a crash leaves the on-disk item for the next boot.
    pub(crate) pending_coordination_scope_deletions: PersistTracked<BTreeSet<String>>,
    /// Durable outbox of deleted projects whose project-default response-board
    /// tabs must become ordinary custom tabs. Values retain the project's last
    /// live name so an idempotent retry cannot fall back to the creation-time
    /// tab label after the project record has disappeared.
    pub(crate) pending_response_board_project_detachments: PersistTracked<BTreeMap<String, String>>,
    pub(crate) ignored_discovered_codex_thread_ids: PersistTracked<BTreeSet<String>>,
    /// Broad remote state is metadata-only. Focused bounded-tail responses use
    /// `remote_session_transcript_applied_revisions` so a same-revision delta is
    /// suppressed only for the session whose retained suffix was materialized.
    /// Tracks the latest remote revision applied for each mirrored remote so
    /// stale snapshots and deltas cannot roll local proxy state backward.
    pub(crate) remote_applied_revisions: HashMap<String, u64>,
    /// Tracks the latest broad full-state snapshot applied for each mirrored
    /// remote. Cleared with `remote_applied_revisions` and the per-remote replay
    /// cache when event-stream continuity is lost.
    pub(crate) remote_snapshot_applied_revisions: HashMap<String, u64>,
    /// Tracks focused bounded-tail materialization per remote session.
    pub(crate) remote_session_transcript_applied_revisions: HashMap<String, HashMap<String, u64>>,
    /// Tracks remote session IDs advertised by an older peer with a non-null
    /// `remote_id` (i.e., remote-owned proxies on that peer) so subsequent
    /// per-session deltas for those IDs advance applied revisions without
    /// triggering missing-session resync loops.
    pub(crate) remote_ignored_non_native_session_ids: HashMap<String, HashSet<String>>,
    /// Tracks remote session IDs explicitly observed as native (`remote_id.is_none()`)
    /// from the peer in this continuity epoch so stale non-native `SessionCreated`
    /// frames cannot override confirmed native ownership, while retained legacy
    /// proxy rows without confirmed native evidence still honor explicit
    /// non-native classification.
    pub(crate) remote_confirmed_native_session_ids: HashMap<String, HashSet<String>>,
    /// Session records carry the serializable session plus runtime-only state.
    pub(crate) sessions: SessionSequence,
    /// Runtime-only keyed `session_id -> index` lookup aligned with `sessions`.
    pub(crate) session_id_index: Mutex<SessionIdIndex>,
    pub(crate) wait_rows: crate::prompt_queue::wait_delivery::WaitRows,
    /// Single in-memory published wait-view table and its monotonic view sequence.
    pub(crate) published_session_waits: Mutex<PublishedSessionWaits>,
    /// Runtime-only prior persisted `verification_record` values for runs whose
    /// in-memory acknowledgement write failed to persist, keeping unpersisted
    /// ACK mutations out of session-wait projections until persistence succeeds.
    pub(crate) unpersisted_verification_ack_overrides:
        Mutex<HashMap<String, Option<TestRunVerificationAck>>>,
    /// Durable session rows isolated during startup validation.
    ///
    /// These records are deliberately absent from `sessions` so corrupted
    /// payloads cannot appear healthy, but full-snapshot fallback persistence
    /// must preserve their SQLite rows for recovery instead of treating them as
    /// user-deleted sessions.
    pub(crate) quarantined_persisted_session_ids: BTreeSet<String>,
    /// Runtime instances for orchestrator templates live beside ordinary sessions.
    pub(crate) orchestrator_instances: PersistTracked<Vec<OrchestratorInstance>>,
    /// Durable parent-child delegation links for ordinary sessions.
    pub(crate) delegations: PersistTracked<Vec<DelegationRecord>>,
    /// Runtime-only completeness of the full durable delegation inventory.
    pub(crate) delegation_inventory: DelegationInventoryState,
    /// In-process admission owners. Terminal records remain durable and readable
    /// until a reserved follow-up reaches prompt admission under the state lock.
    /// Values retain the last Author::You id before admission (None for an
    /// empty transcript). Cancellation blocks admission but retains cleanup
    /// ownership until release. A new user boundary or queue entry transfers
    /// ownership from pre-prompt archive compensation to the new attempt.
    pub(crate) delegation_followup_admissions: HashMap<String, FollowupAdmissionReservation>,
    /// Evaluator delegations with an acceptance submission in progress, from
    /// its admission to its last durability acknowledgement. Memory only: a
    /// restart has no request in flight, and the persisted `pending` already
    /// carries what such a request left open.
    // The value coalesces a child completion observed before this submission
    // owner's final durability acknowledgement; no separate refresh queue.
    pub(crate) acceptance_evaluation_submissions_in_flight: HashMap<String, bool>,
    /// Reviewer delegations with a validated structured review submission in
    /// progress between validation and `record_delegation_review_submission`.
    /// Tracks `(active_count, deferred_terminal_refresh)` so a child terminal
    /// observation deferred during the in-flight window is replayed immediately
    /// when `record_delegation_review_submission` runs. Memory only: a restart
    /// has no request in flight, and durable mailbox recovery covers any
    /// envelope already appended before exit.
    pub(crate) in_flight_delegation_review_submissions: HashMap<(String, u32), (usize, bool)>,
    /// In-memory mailbox review-result append generation at which each
    /// delegation's negative recovery probe (`review_result_recovery_error ==
    /// None`) observed no envelope, keyed by `delegation_id` as
    /// `(submission_attempt, observed_generation)`. Memory only, never
    /// persisted: a restart always starts empty so boot rechecks the mailbox,
    /// and any in-process review-result append advances the generation so a
    /// cached miss never suppresses reading an envelope appended later.
    pub(crate) delegation_review_recovery_probe_generations: HashMap<String, (u32, u64)>,
    /// Attempt-scoped read cursors, replay cache and actual-I/O allowance.
    /// A restart loses these capabilities; it never resets an old allowance.
    pub(crate) acceptance_evidence_recovery:
        HashMap<String, Arc<Mutex<AcceptanceEvidenceRecovery>>>,
    /// The parent packet's last failed publication of a terminal review
    /// attempt, keyed by (canonical parent, delegation, attempt). It is served
    /// instead of a new retention until the delegation record changes, which
    /// removes it, as do removing the delegation or its parent session. Memory
    /// only, never persisted: a restart retries once.
    pub(crate) review_packet_retention_failures:
        HashMap<(String, String, u32), ReviewPacketRetentionFailure>,
    /// Threads taking an acceptance evaluation's source revision that are
    /// still alive, abandoned ones included (`bounded_source_capture`).
    /// Memory only, one count for the host.
    pub(crate) acceptance_source_captures_live: Arc<std::sync::atomic::AtomicUsize>,
    /// Threads taking a turn's begin or closing source basis that are still
    /// alive, abandoned ones included. Memory only, one count for the host.
    pub(crate) engram_turn_basis_captures_live: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-state test dependency for logical capture completion/absence.
    /// Never persisted; production always uses the bounded filesystem owner.
    #[cfg(test)]
    pub(crate) test_engram_source_capture:
        Option<Arc<dyn Fn(&EngramBasisPlace, Duration) -> EngramSourceCapture + Send + Sync>>,
    #[cfg(test)]
    pub(crate) test_observation_source_owner: Option<
        Arc<
            dyn Fn(
                    &FsPath,
                    &FsPath,
                    &[String],
                    std::time::Instant,
                    usize,
                ) -> Result<std::process::Output>
                + Send
                + Sync,
        >,
    >,
    #[cfg(test)]
    pub(crate) test_declared_run_snapshot: Option<
        Arc<dyn Fn(&FsPath, std::time::Instant) -> Result<DeclaredRunSnapshot> + Send + Sync>,
    >,
    #[cfg(test)]
    pub(crate) test_declared_run_clock: Option<Arc<dyn Fn() -> std::time::Instant + Send + Sync>>,
    #[cfg(test)]
    pub(crate) test_declared_run_source: Option<
        Arc<
            dyn Fn(
                    &EngramDeclaredBinding,
                    &EngramSourceOwnerPin,
                    std::time::Instant,
                ) -> Result<DeclaredRunSource>
                + Send
                + Sync,
        >,
    >,
    #[cfg(test)]
    pub(crate) test_native_source_owner_metadata: Option<
        Arc<
            dyn Fn(
                    &AppState,
                    &str,
                    std::time::Instant,
                ) -> std::result::Result<
                    (EngramSourceOwnerPin, EngramSourceOwnerAuthority),
                    ApiError,
                > + Send
                + Sync,
        >,
    >,
    #[cfg(test)]
    pub(crate) test_acceptance_source_owner_capture: Option<
        Arc<
            dyn Fn(
                    &FsPath,
                    &FsPath,
                    &[String],
                    std::time::Instant,
                    usize,
                ) -> Result<std::process::Output>
                + Send
                + Sync,
        >,
    >,
    /// Threads checking a path named as a work's source root that are still
    /// alive, abandoned ones included (`engram_run_source_root_validation_within`).
    /// Memory only, one count for the host.
    pub(crate) engram_source_root_validations_live: Arc<std::sync::atomic::AtomicUsize>,
    /// Memory-only live watch roots registered immediately as projects,
    /// sessions or named source roots become active, so watcher
    /// ingress does not drop nested `.tmp/` worktree edits before the next
    /// periodic root reconciliation.
    pub(crate) workspace_watch_live_roots: Arc<Mutex<WorkspaceWatchLiveRoots>>,
    /// The test launcher's runs, mirrored from their run directories by the
    /// rescan in `test_run/index.rs`. Memory only: disk stays the record.
    pub(crate) test_runs: TestRunIndex,
    // Retained history with maintained candidate indexes
    // (test_run/history_store.rs); mutations go through their helpers.
    pub(crate) test_run_registrations: TestRunRegistrationStore,
    // Live markers for acknowledged notes whose exact registration update
    // has not been confirmed durable. Loaded registrations are already durable.
    pub(crate) pending_retired_check_receipts: HashMap<String, AcceptanceRetiredCheckReceipt>,
    pub(crate) retired_check_note_writes: HashSet<String>,
    pub(crate) test_run_observations: TestRunObservationStore,
    pub(crate) test_run_compacted: TestRunCompactedStore,
    /// Process-local: run id to the body digest of a held receipt whose
    /// settlement found no launch observation of the run carrying its
    /// records (`EngramVerificationRecordSettlement::NoLaunchRow`); a run wait
    /// resumes on it naming the received records. Removed once a launch
    /// observation carries them. A restarted host finds it again on the
    /// producer's first look at the held receipt.
    pub(crate) test_run_unassociated_receipts: HashMap<String, String>,
    /// Process-local: run id to what the producer's latest look at the run's
    /// record came to, a pending reason or no blocker
    /// (`AppState::prepare_engram_verification_record` and the send step).
    /// A run wait decides from it, never from the state file beside the run,
    /// which can be older or unwritten. A restarted host writes it again on
    /// the producer's first look; until then a run wait keeps waiting.
    pub(crate) test_run_record_pending: HashMap<String, EngramVerificationRecordLook>,
    /// Process-local: the place the producer's next look at any run's record
    /// takes, counted up as each look begins and before it reads a file. A
    /// run wait notes it when it marks a run, and counts a look that found no
    /// record only from a look begun at or after that place
    /// (test_run/waits/wait_records.rs).
    pub(crate) test_run_look_sequence: u64,
    /// Process-local: set to `true` after post-listen boot has materialized
    /// unread mailbox wakes and restart-recovery prompts so queued ordinary
    /// dispatch, automatic Human queue promotion, and named-root continuations
    /// never race ahead of older FIFO boot predecessors.
    pub(crate) boot_queue_predecessors_ready: bool,
    /// Process-local: set to `true` once the entire initial post-listen boot
    /// recovery sequence finishes (after deferred ordinary wakes have been
    /// handed off for healthy sessions). Per-session `AllUnreadAfterBoot`
    /// retries on the existing runtime retry signal wait until this is `true`.
    pub(crate) boot_initial_recovery_phase_complete: bool,
    /// Process-local ephemeral per-boot map of sessions whose per-session boot
    /// predecessor recovery failed (`AllUnreadMailbox` read error or row-bound
    /// `RejectedWaitPlacement` commit error), mapped to recovery phase and last
    /// failure reason. While present here, the session's boot predecessor
    /// barrier stays closed without delaying unaffected sessions.
    pub(crate) boot_mailbox_recovery_failed_sessions:
        BTreeMap<String, crate::turn::BootSessionRecoveryHold>,
    /// Process-local single-flight guard ensuring at most one in-flight
    /// `AllUnreadAfterBoot` retry per affected session on the runtime retry
    /// signal.
    pub(crate) boot_mailbox_recovery_retry_in_flight: HashSet<String>,
    /// Process-local monotonic attempt generator for non-blocking
    /// `AllUnreadAfterBoot` own-row `HumanPromptRow` durability proofs.
    pub(crate) next_boot_all_unread_proof_attempt_id: u64,
    /// Process-local per-session own-row persistence proof state for
    /// `AllUnreadAfterBoot` local mailbox wakes (at most one active proof per
    /// session; preserves already-confirmed proof across `mark` retries
    /// without chasing unrelated stamp changes).
    pub(crate) boot_all_unread_row_proofs:
        BTreeMap<String, crate::turn::BootAllUnreadRowProofState>,
    /// Process-local notification incremented and signaled after each persist
    /// worker tick (and on fence resolution) without locking `StateInner`, so
    /// initial boot unread recovery can flush healthy own-row proofs in one
    /// tick without waiting for rejected/unmatched fences' deadlines.
    pub(crate) persist_tick_signal: Arc<(Mutex<u64>, Condvar)>,
    /// Process-local active `name_engram_source_root` calls and pending
    /// post-pruning wakes per `(store, work_id)` so continuation drains hold
    /// while naming is in flight and wake once the last overlapping call exits.
    pub(crate) engram_naming_in_flight:
        HashMap<(EngramAuthorityStoreKey, String), EngramNamingInFlightEntry>,
    /// Process-local sessions whose post-pruning naming wake fired before
    /// `boot_queue_predecessors_ready`, drained once boot predecessors settle.
    pub(crate) engram_post_naming_boot_wakes: BTreeSet<String>,
    /// Process-local sessions whose eligible ordinary queue activation (turn
    /// completion, durability ACK, direct queued send, or wait resume) was
    /// held solely because `boot_queue_predecessors_ready` was still false,
    /// drained once boot predecessors settle while revalidating FIFO, Stop,
    /// pause, and any initiating carrier ownership.
    pub(crate) boot_deferred_ordinary_wakes:
        BTreeMap<String, Vec<crate::turn::BootDeferredOrdinaryWake>>,
    /// Process-local carrier-bound producer wakes for native wait resumes
    /// queued behind dormant mailbox-only (or same-batch) predecessors,
    /// consumed when the wait's durability fence acknowledges.
    pub(crate) wait_behind_predecessor_wakes:
        HashMap<String, crate::delegations::WaitResumeDispatchTarget>,
    /// Monotonic token generator for in-flight carrier-bound wait activations.
    pub(crate) next_in_flight_wait_behind_predecessor_token: u64,
    /// Process-local active tokens for wait-resume carrier activations that
    /// were dequeued from `wait_behind_predecessor_wakes` under `StateInner`
    /// and are currently draining off-lock. Keeps cross-refresh successors
    /// aware of live predecessors until promotion, cancellation, or return.
    pub(crate) in_flight_wait_behind_predecessor_wakes: HashMap<String, HashSet<u64>>,
    /// Monotonic token generator for `pending_wait_withdrawal_barriers`.
    pub(crate) next_pending_wait_withdrawal_barrier_token: u64,
    /// Process-local withdrawal-confirmation barriers keyed by
    /// `session_id -> prompt_id -> active per-attempt tokens`. Blocks sibling
    /// ACK, `take_ready`, rebind, and promotion from deriving dispatch
    /// authority from a cancelled predecessor before persistence confirmations
    /// succeed, while giving sessions with no active barriers an O(1) negative
    /// path without scanning predecessor prefixes.
    pub(crate) pending_wait_withdrawal_barriers: HashMap<String, HashMap<String, HashSet<u64>>>,
    /// Process-local `session_id -> failed predecessor_prompt_id` sets whose
    /// cancellation commit or persistence confirmation failed or unwound after
    /// in-memory removal. Blocks any dependent automatic wake (already-extracted
    /// boot replay copy, late ACK, rebind, or cold orphan scan) from inferring
    /// dispatch authority from that predecessor's unconfirmed absence, while
    /// preserving queued rows, explicit `Resume`, and an O(1) negative path for
    /// sessions without failed withdrawals.
    pub(crate) failed_wait_withdrawal_predecessors: HashMap<String, HashSet<String>>,
    /// Process-local `(blocking_in_flight_prompt_id -> Vec<(session_id, pred)>)`
    /// local retry index for failed-withdrawal tombstones whose retirement was
    /// deferred solely because an in-flight off-lock wait wake token was still
    /// active. Releasing that final token retries pruning for only the affected
    /// `(session_id, pred)` entries (each prune still checks remaining
    /// dependency references for that session).
    pub(crate) deferred_failed_withdrawal_prunes: HashMap<String, Vec<(String, String)>>,
    /// Process-local `(session_id, dependent_prompt_id) -> WaitPredecessorList`
    /// map retaining each queued sibling wait's exact predecessor dependencies
    /// across pre-boot deferral, cold orphan scanning, rebind, and promotion.
    pub(crate) wait_predecessor_dependencies:
        HashMap<(String, String), crate::delegations::WaitPredecessorList>,
    #[cfg(test)]
    pub(crate) test_boot_workflow_retry_settled_tx: Option<std::sync::mpsc::Sender<(String, u64)>>,
    #[cfg(test)]
    pub(crate) test_codex_model_discovery_wait_without_timeout: bool,
    /// Process-local: how many rescans have installed their index since this
    /// host started (`refresh_test_runs`).
    pub(crate) test_run_scan_generation: u64,
    /// Process-local: run id to `test_run_scan_generation` when the run's
    /// verification record became final. A run wait takes the verdict of a run
    /// the index has not listed from its final record once a full rescan
    /// begun after that has completed (test_run/waits.rs). A restarted host
    /// counts from its first rescans.
    pub(crate) test_run_record_final_at_scan: HashMap<String, u64>,
    /// Process-local: runs whose record body a producer look of this process
    /// froze (ready to send, or held with its receipt), so a send of it may be
    /// in flight from memory. A run wait follows such a run's record even when
    /// its verdict is unknown, as when its directory was removed
    /// (test_run/waits/wait_records.rs).
    pub(crate) test_run_record_bodies_built: HashSet<String>,
    /// Process-local: run id to the place of a producer look that has begun
    /// but not yet published what it came to. A run wait's first resume
    /// waits for it before deciding whether a record of the run may be in
    /// flight (test_run/waits/wait_records.rs).
    pub(crate) test_run_record_looks_in_flight: HashMap<String, u64>,
    /// Process-local: run id to the place of the latest producer look that
    /// published what it came to. A run wait that deferred for a look in
    /// flight decides once that look has published (test_run/waits/wait_records.rs).
    pub(crate) test_run_record_look_published: HashMap<String, u64>,
    /// Process-local: run id to the newest `test_run_look_sequence` mark
    /// recorded when a run wait scheduled a follow-up look. The verification
    /// tick invalidates any in-memory backoff for the run when this mark
    /// advances so the wait receives one prompt post-mark look without
    /// disabling steady-state backoff or mutating persisted registrations.
    pub(crate) test_run_record_wait_follow_up_after: HashMap<String, u64>,
    /// Process-local: settled runs whose Settled state file beside the run
    /// (the launcher summary's copy) could not be written; the producer's
    /// ticks write it again. A loaded host starts with every settled run here,
    /// so a copy left behind before a restart is repaired too.
    pub(crate) test_run_unmirrored_settlements: BTreeSet<String>,
    /// When this host first ran with test-run cards; runs that started
    /// earlier never get one (`test_run/cards.rs`). Persisted, never derived
    /// from "now" again once stored.
    pub(crate) test_run_cards_epoch: PersistTracked<Option<String>>,
    /// Each run's card, by run id: the owner session and message. Persisted;
    /// the transcript stays the render source.
    pub(crate) test_run_cards: PersistTracked<BTreeMap<String, TestRunCardRef>>,
    /// Pending run waits (`test_run/waits.rs`). Persisted; a wait exists only
    /// while pending.
    pub(crate) test_run_waits: PersistTracked<Vec<TestRunWaitRecord>>,
    /// Authenticated origin facts, independent of transient destination waits.
    pub(crate) remote_test_run_facts: PersistTracked<BTreeMap<String, RemoteTestRunFacts>>,
    /// Durable delegation rows isolated during startup validation. See
    /// `quarantined_persisted_session_ids` for the preservation contract.
    pub(crate) quarantined_persisted_delegation_ids: BTreeSet<String>,
    /// Pending parent resumes waiting on one or more child delegation results.
    pub(crate) delegation_waits: PersistTracked<Vec<DelegationWaitRecord>>,
    /// Runtime-only mutation stamps for delegation rows. The background persist
    /// worker compares these with its watermark to upsert only delegation rows
    /// that changed since the last successful write.
    pub(crate) delegation_mutation_stamps: BTreeMap<String, u64>,
    /// Secondary `(mutation_stamp, delegation_id)` index over
    /// `delegation_mutation_stamps` so `collect_persist_delta_plan` selects
    /// only delegations with `mutation_stamp > watermark` in O(changed + log N)
    /// instead of scanning every historical delegation on every tick.
    pub(crate) delegation_stamps_by_stamp: BTreeSet<(u64, String)>,
    /// Runtime-only session mutation stamp lookup paired with
    /// `session_stamps_by_stamp` so `collect_persist_delta_plan` selects only
    /// sessions with `mutation_stamp > watermark` without scanning all
    /// historical sessions.
    pub(crate) session_mutation_stamps: HashMap<String, u64>,
    pub(crate) session_stamps_by_stamp: BTreeSet<(u64, String)>,
    /// Set whenever a transition relevant to hidden-ancestor retention occurs
    /// (such as acquiring `source_root_bind_owner` without a session stamp) and
    /// cleared once `retain_hidden_source_observation_sessions` runs.
    pub(crate) hidden_retention_dirty: bool,
    /// Maintains bounded native-catalog child exclusion without status churn.
    pub(crate) delegation_catalog_children: Mutex<FederationCatalogChildren>,
    /// Runtime-only delegation tombstones drained by the persist thread and
    /// restored on write failure, mirroring session tombstone retry behavior.
    pub(crate) removed_delegation_ids: BTreeMap<String, u64>,
    /// Indexes currently running read-only delegation records by `delegations` index.
    pub(crate) running_read_only_delegations: BTreeSet<usize>,
    /// Process-local state of the cold finished-child transcript rule.
    pub(crate) cold_transcripts: ColdTranscriptState,
    /// Server-backed workspace documents keyed by workspace id.
    pub(crate) workspace_layouts: PersistTracked<BTreeMap<String, WorkspaceLayoutDocument>>,
    /// Monotonic counter used to stamp mutated session records. The persist
    /// thread uses this plus its own watermark to write only the sessions
    /// that changed since the last successful persist, so each
    /// `commit_locked` pays only for the sessions it actually touched
    /// rather than rewriting every session row. Starts at 0; advanced by
    /// [`StateInner::next_mutation_stamp`] on every `session_mut*` call.
    pub(crate) last_mutation_stamp: u64,
    /// Session ids removed from `sessions` since the last persist tick.
    /// Drained by the persist thread and applied as targeted `DELETE`
    /// statements so removed rows do not linger after the move to
    /// delta persistence.
    pub(crate) removed_session_ids: Vec<String>,
    /// Process-local: outstanding Claude work removed sessions left, kept so
    /// its interference outlives their records (`claude/outstanding_work.rs`).
    pub(crate) claude_orphaned_work: Vec<ClaudeOrphanedWork>,
    /// Process-local, stamp-validated index cache for Claude interference and
    /// concurrent-writer overlap checks (`engram/turn_checks/claude_interference.rs`).
    pub(crate) engram_hazard_index: EngramHazardIndexCache,
}

impl StateInner {
    /// Creates a new instance.
    pub(crate) fn new() -> Self {
        Self {
            metadata_predecessor: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            metadata_watermarks: Arc::default(),
            state_projection_cache: Mutex::new(StateProjectionCache::default()),
            state_lock_epoch: next_state_lock_epoch(),
            federation: PersistTracked::default(),
            federation_durable: false,
            federation_durability_diagnostics: FederationDurabilityDiagnostics::new(
                false,
                "state_initial",
            ),
            federation_continuity_lost: false,
            federation_attestation: HashMap::new(),
            codex: PersistTracked::default(),
            engram_host_adapter: Arc::new(EngramHostAdapter::default()),
            engram_budget_clock: EngramBudgetClock::default(),
            #[cfg(test)]
            engram_budget_clock_selected: false,
            #[cfg(test)]
            engram_budget_clock_snapshots: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_engram_authority_ack_boundary: None,
            #[cfg(test)]
            test_delegation_child_admission_stall: None,
            engram_declared_project_ids: HashSet::new(),
            engram_declaration_checked_project_ids: HashSet::new(),
            engram_project_resets: EngramProjectResetFences::default(),
            preferences: PersistTracked::default(),
            settings_persist_dirty: false,
            remote_settings_persist_dirty: false,
            remote_delta_persist_dirty: false,
            revision: 0,
            next_session_number: 1,
            next_message_number: 1,
            projects: PersistTracked::default(),
            engram_retired_work_authority_grants: PersistTracked::default(),
            engram_work_source_roots: PersistTracked::default(),
            engram_named_root_journal: PersistTrackedVec::default(),
            #[cfg(test)]
            test_engram_named_root_journal_limit: None,
            engram_work_naming_history: PersistTrackedVec::default(),
            engram_named_root_release_audit: PersistTrackedVec::default(),
            engram_source_sightings: PersistTrackedVec::default(),
            engram_session_obligations: EngramSessionObligationLedger::empty().into(),
            engram_import_reconciliation: PersistTracked::default(),
            engram_root_read_cursor: BTreeMap::new(),
            engram_authority_read_cursor: BTreeMap::new(),
            engram_retained_run_reads: EngramRetainedRunReads::default(),
            engram_reported_command_starts: EngramReportedCommandStarts::default(),
            engram_root_reclamation: EngramRootReclamationSchedule::default(),
            engram_source_root_generation: 0,
            pending_coordination_scope_deletions: PersistTracked::default(),
            pending_response_board_project_detachments: PersistTracked::default(),
            ignored_discovered_codex_thread_ids: PersistTracked::default(),
            remote_applied_revisions: HashMap::new(),
            remote_snapshot_applied_revisions: HashMap::new(),
            remote_session_transcript_applied_revisions: HashMap::new(),
            remote_ignored_non_native_session_ids: HashMap::new(),
            remote_confirmed_native_session_ids: HashMap::new(),
            sessions: SessionSequence::default(),
            session_id_index: Mutex::new(SessionIdIndex::default()),
            wait_rows: Default::default(),
            published_session_waits: Mutex::new(PublishedSessionWaits::default()),
            unpersisted_verification_ack_overrides: Mutex::new(HashMap::new()),
            quarantined_persisted_session_ids: BTreeSet::new(),
            orchestrator_instances: PersistTracked::default(),
            delegations: PersistTracked::default(),
            delegation_followup_admissions: HashMap::new(),
            acceptance_evaluation_submissions_in_flight: HashMap::new(),
            in_flight_delegation_review_submissions: HashMap::new(),
            delegation_review_recovery_probe_generations: HashMap::new(),
            acceptance_evidence_recovery: HashMap::new(),
            review_packet_retention_failures: HashMap::new(),
            acceptance_source_captures_live: Arc::default(),
            engram_turn_basis_captures_live: Arc::default(),
            #[cfg(test)]
            test_engram_source_capture: None,
            #[cfg(test)]
            test_observation_source_owner: None,
            #[cfg(test)]
            test_declared_run_snapshot: None,
            #[cfg(test)]
            test_declared_run_clock: None,
            #[cfg(test)]
            test_declared_run_source: None,
            #[cfg(test)]
            test_native_source_owner_metadata: None,
            #[cfg(test)]
            test_acceptance_source_owner_capture: None,
            engram_source_root_validations_live: Arc::default(),
            workspace_watch_live_roots: Arc::default(),
            test_runs: TestRunIndex::default(),
            test_run_registrations: TestRunRegistrationStore::default(),
            pending_retired_check_receipts: HashMap::new(),
            retired_check_note_writes: HashSet::new(),
            test_run_observations: TestRunObservationStore::default(),
            test_run_compacted: TestRunCompactedStore::default(),
            test_run_unassociated_receipts: HashMap::new(),
            test_run_record_pending: HashMap::new(),
            test_run_look_sequence: 0,
            boot_queue_predecessors_ready: true,
            boot_initial_recovery_phase_complete: true,
            boot_mailbox_recovery_failed_sessions: BTreeMap::new(),
            boot_mailbox_recovery_retry_in_flight: HashSet::new(),
            next_boot_all_unread_proof_attempt_id: 0,
            boot_all_unread_row_proofs: BTreeMap::new(),
            persist_tick_signal: Arc::new((Mutex::new(0), Condvar::new())),
            engram_naming_in_flight: HashMap::new(),
            engram_post_naming_boot_wakes: BTreeSet::new(),
            boot_deferred_ordinary_wakes: BTreeMap::new(),
            wait_behind_predecessor_wakes: HashMap::new(),
            next_in_flight_wait_behind_predecessor_token: 0,
            in_flight_wait_behind_predecessor_wakes: HashMap::new(),
            next_pending_wait_withdrawal_barrier_token: 0,
            pending_wait_withdrawal_barriers: HashMap::new(),
            failed_wait_withdrawal_predecessors: HashMap::new(),
            deferred_failed_withdrawal_prunes: HashMap::new(),
            wait_predecessor_dependencies: HashMap::new(),
            #[cfg(test)]
            test_boot_workflow_retry_settled_tx: None,
            #[cfg(test)]
            test_codex_model_discovery_wait_without_timeout: false,
            test_run_scan_generation: 0,
            test_run_record_final_at_scan: HashMap::new(),
            test_run_record_bodies_built: HashSet::new(),
            test_run_record_looks_in_flight: HashMap::new(),
            test_run_record_look_published: HashMap::new(),
            test_run_record_wait_follow_up_after: HashMap::new(),
            test_run_unmirrored_settlements: BTreeSet::new(),
            test_run_cards_epoch: PersistTracked::default(),
            test_run_cards: PersistTracked::default(),
            test_run_waits: PersistTracked::default(),
            remote_test_run_facts: PersistTracked::default(),
            quarantined_persisted_delegation_ids: BTreeSet::new(),
            delegation_inventory: DelegationInventoryState::Ready,
            delegation_waits: PersistTracked::default(),
            delegation_mutation_stamps: BTreeMap::new(),
            delegation_stamps_by_stamp: BTreeSet::new(),
            session_mutation_stamps: HashMap::new(),
            session_stamps_by_stamp: BTreeSet::new(),
            hidden_retention_dirty: false,
            delegation_catalog_children: Mutex::new(FederationCatalogChildren::default()),
            removed_delegation_ids: BTreeMap::new(),
            running_read_only_delegations: BTreeSet::new(),
            cold_transcripts: ColdTranscriptState::default(),
            workspace_layouts: PersistTracked::default(),
            last_mutation_stamp: 0,
            removed_session_ids: Vec::new(),
            claude_orphaned_work: Vec::new(),
            engram_hazard_index: EngramHazardIndexCache::default(),
        }
    }

    /// Returns whether post-listen boot queue predecessors are ready for this
    /// specific session. Sessions whose `AllUnreadAfterBoot` mailbox recovery
    /// failed keep their barrier closed until a retry succeeds, without
    /// delaying unaffected sessions.
    pub(crate) fn boot_queue_predecessors_ready_for_session(&self, session_id: &str) -> bool {
        self.boot_queue_predecessors_ready
            && !self
                .boot_mailbox_recovery_failed_sessions
                .contains_key(session_id)
    }

    /// Returns whether the supplied remote snapshot revision is stale for this remote.
    pub(crate) fn should_skip_remote_applied_revision(
        &self,
        remote_id: &str,
        remote_revision: u64,
    ) -> bool {
        self.remote_applied_revisions
            .get(remote_id)
            .is_some_and(|latest_revision| *latest_revision >= remote_revision)
    }

    /// Returns whether the supplied remote state snapshot revision is stale for
    /// this remote. Same-revision snapshots are allowed after ordinary deltas so
    /// repair paths can materialize state after a sibling delta at that revision.
    pub(crate) fn should_skip_remote_applied_snapshot_revision(
        &self,
        remote_id: &str,
        remote_revision: u64,
    ) -> bool {
        self.remote_applied_revisions
            .get(remote_id)
            .is_some_and(|latest_revision| *latest_revision > remote_revision)
            || self
                .remote_snapshot_applied_revisions
                .get(remote_id)
                .is_some_and(|latest_revision| *latest_revision >= remote_revision)
    }

    /// Returns whether the supplied remote delta revision is stale for this remote.
    pub(crate) fn should_skip_remote_applied_delta_revision(
        &self,
        remote_id: &str,
        remote_revision: u64,
    ) -> bool {
        self.remote_applied_revisions
            .get(remote_id)
            .is_some_and(|latest_revision| *latest_revision > remote_revision)
            || self
                .remote_snapshot_applied_revisions
                .get(remote_id)
                .is_some_and(|latest_revision| *latest_revision > remote_revision)
    }

    /// Returns whether a session-scoped remote delta is stale for this remote
    /// session. This extends the broad remote delta rule with focused transcript
    /// hydration for one remote session only.
    pub(crate) fn should_skip_remote_session_applied_delta_revision(
        &self,
        remote_id: &str,
        remote_session_id: &str,
        remote_revision: u64,
    ) -> bool {
        self.should_skip_remote_applied_delta_revision(remote_id, remote_revision)
            || self
                .remote_session_transcript_applied_revision(remote_id, remote_session_id)
                .is_some_and(|latest_revision| latest_revision >= remote_revision)
    }

    pub(crate) fn remote_session_transcript_applied_revision(
        &self,
        remote_id: &str,
        remote_session_id: &str,
    ) -> Option<u64> {
        self.remote_session_transcript_applied_revisions
            .get(remote_id)
            .and_then(|sessions| sessions.get(remote_session_id))
            .copied()
    }

    /// Records the latest applied remote revision for a mirrored remote.
    pub(crate) fn note_remote_applied_revision(&mut self, remote_id: &str, remote_revision: u64) {
        self.remote_applied_revisions
            .entry(remote_id.to_owned())
            .and_modify(|latest_revision| {
                *latest_revision = (*latest_revision).max(remote_revision);
            })
            .or_insert(remote_revision);
    }

    /// Records that a broad full-state snapshot, not just a narrow delta or
    /// focused session response, has materialized this remote revision.
    pub(crate) fn note_remote_applied_snapshot_revision(
        &mut self,
        remote_id: &str,
        remote_revision: u64,
    ) {
        self.note_remote_applied_revision(remote_id, remote_revision);
        self.remote_snapshot_applied_revisions
            .entry(remote_id.to_owned())
            .and_modify(|latest_revision| {
                *latest_revision = (*latest_revision).max(remote_revision);
            })
            .or_insert(remote_revision);
    }

    /// Records that a focused bounded-tail response materialized the retained
    /// suffix for one remote session at this revision.
    pub(crate) fn note_remote_session_transcript_applied_revision(
        &mut self,
        remote_id: &str,
        remote_session_id: &str,
        remote_revision: u64,
    ) {
        self.remote_session_transcript_applied_revisions
            .entry(remote_id.to_owned())
            .or_default()
            .entry(remote_session_id.to_owned())
            .and_modify(|latest_revision| {
                *latest_revision = (*latest_revision).max(remote_revision);
            })
            .or_insert(remote_revision);
    }

    pub(crate) fn is_remote_ignored_non_native_session(
        &self,
        remote_id: &str,
        remote_session_id: &str,
    ) -> bool {
        self.remote_ignored_non_native_session_ids
            .get(remote_id)
            .is_some_and(|sessions| sessions.contains(remote_session_id))
    }

    pub(crate) fn is_remote_confirmed_native_session(
        &self,
        remote_id: &str,
        remote_session_id: &str,
    ) -> bool {
        self.remote_confirmed_native_session_ids
            .get(remote_id)
            .is_some_and(|sessions| sessions.contains(remote_session_id))
    }

    pub(crate) fn note_remote_confirmed_native_session(
        &mut self,
        remote_id: &str,
        remote_session_id: &str,
    ) {
        self.clear_remote_ignored_non_native_session(remote_id, remote_session_id);
        self.remote_confirmed_native_session_ids
            .entry(remote_id.to_owned())
            .or_default()
            .insert(remote_session_id.to_owned());
    }

    fn clear_remote_confirmed_native_session(&mut self, remote_id: &str, remote_session_id: &str) {
        let should_remove_remote = self
            .remote_confirmed_native_session_ids
            .get_mut(remote_id)
            .is_some_and(|sessions| {
                sessions.remove(remote_session_id);
                sessions.is_empty()
            });
        if should_remove_remote {
            self.remote_confirmed_native_session_ids.remove(remote_id);
        }
    }

    pub(crate) fn note_remote_ignored_non_native_session(
        &mut self,
        remote_id: &str,
        remote_session_id: &str,
    ) {
        self.clear_remote_confirmed_native_session(remote_id, remote_session_id);
        self.remote_ignored_non_native_session_ids
            .entry(remote_id.to_owned())
            .or_default()
            .insert(remote_session_id.to_owned());
    }

    pub(crate) fn note_stale_remote_ignored_non_native_session(
        &mut self,
        remote_id: &str,
        remote_session_id: &str,
    ) {
        // Stale non-native claims cannot override confirmed native ownership.
        if self.is_remote_confirmed_native_session(remote_id, remote_session_id) {
            return;
        }
        self.remote_ignored_non_native_session_ids
            .entry(remote_id.to_owned())
            .or_default()
            .insert(remote_session_id.to_owned());
    }

    pub(crate) fn clear_remote_ignored_non_native_session(
        &mut self,
        remote_id: &str,
        remote_session_id: &str,
    ) {
        let should_remove_remote = self
            .remote_ignored_non_native_session_ids
            .get_mut(remote_id)
            .is_some_and(|sessions| {
                sessions.remove(remote_session_id);
                sessions.is_empty()
            });
        if should_remove_remote {
            self.remote_ignored_non_native_session_ids.remove(remote_id);
        }
    }

    pub(crate) fn replace_remote_session_ownership_observations(
        &mut self,
        remote_id: &str,
        confirmed_native_session_ids: HashSet<String>,
        ignored_non_native_session_ids: HashSet<String>,
    ) {
        if confirmed_native_session_ids.is_empty() {
            self.remote_confirmed_native_session_ids.remove(remote_id);
        } else {
            self.remote_confirmed_native_session_ids
                .insert(remote_id.to_owned(), confirmed_native_session_ids);
        }
        if ignored_non_native_session_ids.is_empty() {
            self.remote_ignored_non_native_session_ids.remove(remote_id);
        } else {
            self.remote_ignored_non_native_session_ids
                .insert(remote_id.to_owned(), ignored_non_native_session_ids);
        }
    }

    /// Marks `prompt_id` as having an active off-lock `wait_behind_predecessor_wakes`
    /// activation under `StateInner` and returns its unique cleanup token.
    pub(crate) fn claim_in_flight_wait_behind_predecessor_wake(&mut self, prompt_id: &str) -> u64 {
        self.next_in_flight_wait_behind_predecessor_token = self
            .next_in_flight_wait_behind_predecessor_token
            .wrapping_add(1)
            .max(1);
        let token = self.next_in_flight_wait_behind_predecessor_token;
        self.in_flight_wait_behind_predecessor_wakes
            .entry(prompt_id.to_owned())
            .or_default()
            .insert(token);
        token
    }

    /// Removes only the exact `(prompt_id, token)` activation claimed earlier,
    /// and if that was the final in-flight token for `prompt_id`, locally
    /// retries any failed-withdrawal tombstone prunes that waited on it.
    pub(crate) fn release_in_flight_wait_behind_predecessor_wake(
        &mut self,
        prompt_id: &str,
        token: u64,
    ) {
        let should_remove = self
            .in_flight_wait_behind_predecessor_wakes
            .get_mut(prompt_id)
            .is_some_and(|tokens| {
                tokens.remove(&token);
                tokens.is_empty()
            });
        if should_remove {
            self.in_flight_wait_behind_predecessor_wakes
                .remove(prompt_id);
            if let Some(pending_keys) = self.deferred_failed_withdrawal_prunes.remove(prompt_id) {
                for (session_id, pred) in pending_keys {
                    self.try_prune_failed_wait_withdrawal_predecessor(&session_id, &pred, None);
                }
            }
        }
    }

    pub(crate) fn claim_pending_wait_withdrawal_barrier(
        &mut self,
        session_id: &str,
        prompt_id: &str,
    ) -> u64 {
        self.next_pending_wait_withdrawal_barrier_token = self
            .next_pending_wait_withdrawal_barrier_token
            .wrapping_add(1)
            .max(1);
        let token = self.next_pending_wait_withdrawal_barrier_token;
        self.pending_wait_withdrawal_barriers
            .entry(session_id.to_owned())
            .or_default()
            .entry(prompt_id.to_owned())
            .or_default()
            .insert(token);
        token
    }

    pub(crate) fn release_pending_wait_withdrawal_barrier(
        &mut self,
        session_id: &str,
        prompt_id: &str,
        token: u64,
    ) {
        let remove_session = self
            .pending_wait_withdrawal_barriers
            .get_mut(session_id)
            .is_some_and(|prompts| {
                let remove_prompt = prompts.get_mut(prompt_id).is_some_and(|tokens| {
                    tokens.remove(&token);
                    tokens.is_empty()
                });
                if remove_prompt {
                    prompts.remove(prompt_id);
                }
                prompts.is_empty()
            });
        if remove_session {
            self.pending_wait_withdrawal_barriers.remove(session_id);
        }
    }

    pub(crate) fn has_pending_wait_withdrawal_barrier(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> bool {
        self.pending_wait_withdrawal_barriers
            .get(session_id)
            .and_then(|prompts| prompts.get(prompt_id))
            .is_some_and(|tokens| !tokens.is_empty())
    }

    pub(crate) fn has_failed_wait_withdrawal_predecessor(
        &self,
        session_id: &str,
        predecessor_prompt_id: &str,
    ) -> bool {
        self.failed_wait_withdrawal_predecessors
            .get(session_id)
            .is_some_and(|preds| preds.contains(predecessor_prompt_id))
    }

    pub(crate) fn record_wait_predecessor_dependencies(
        &mut self,
        session_id: &str,
        prompt_id: &str,
        predecessors: impl Into<crate::delegations::WaitPredecessorList>,
    ) {
        let predecessors = predecessors.into();
        if predecessors.is_empty() {
            return;
        }
        self.wait_predecessor_dependencies
            .insert((session_id.to_owned(), prompt_id.to_owned()), predecessors);
    }

    pub(crate) fn retire_wait_predecessor_dependency(&mut self, session_id: &str, prompt_id: &str) {
        let Some(removed_preds) = self
            .wait_predecessor_dependencies
            .remove(&(session_id.to_owned(), prompt_id.to_owned()))
        else {
            return;
        };
        if !self
            .failed_wait_withdrawal_predecessors
            .contains_key(session_id)
        {
            return;
        }
        for pred in removed_preds.iter() {
            self.try_prune_failed_wait_withdrawal_predecessor(session_id, pred, Some(prompt_id));
        }
    }

    fn try_prune_failed_wait_withdrawal_predecessor(
        &mut self,
        session_id: &str,
        pred: &str,
        retiring_prompt_id: Option<&str>,
    ) {
        if !self.has_failed_wait_withdrawal_predecessor(session_id, pred) {
            return;
        }
        let still_referenced_in_boot_rejected_proofs = self
            .wait_rows
            .pending_boot_rejected_proofs
            .get(session_id)
            .is_some_and(|ids| ids.iter().any(|p| p == pred));
        if still_referenced_in_boot_rejected_proofs {
            return;
        }
        let still_referenced_in_deps = self
            .wait_predecessor_dependencies
            .iter()
            .any(|((sid, _), preds)| sid == session_id && preds.iter().any(|p| p == pred));
        if still_referenced_in_deps {
            return;
        }
        let still_referenced_in_wait_behind =
            self.wait_behind_predecessor_wakes.values().any(|target| {
                target.session_id == session_id
                    && target.same_batch_predecessors.iter().any(|p| p == pred)
            });
        if still_referenced_in_wait_behind {
            return;
        }
        let still_referenced_in_boot_deferred = self
            .boot_deferred_ordinary_wakes
            .get(session_id)
            .is_some_and(|wakes| {
                wakes.iter().any(|wake| match wake {
                    crate::turn::BootDeferredOrdinaryWake::Owned {
                        required_confirmed_withdrawals,
                        ..
                    } => required_confirmed_withdrawals.iter().any(|p| p == pred),
                    crate::turn::BootDeferredOrdinaryWake::ReceiptedWait { owner, .. } => owner
                        .required_confirmed_withdrawals
                        .iter()
                        .any(|p| p == pred),
                    _ => false,
                })
            });
        if still_referenced_in_boot_deferred {
            return;
        }
        let blocking_in_flight_prompt = retiring_prompt_id
            .filter(|id| {
                self.in_flight_wait_behind_predecessor_wakes
                    .contains_key(*id)
            })
            .map(str::to_owned)
            .or_else(|| {
                self.indexed_session(session_id).and_then(|index| {
                    self.sessions[index]
                        .queued_prompts
                        .iter()
                        .find_map(|queued| {
                            self.in_flight_wait_behind_predecessor_wakes
                                .contains_key(&queued.pending_prompt.id)
                                .then(|| queued.pending_prompt.id.clone())
                        })
                })
            });
        if let Some(blocking_id) = blocking_in_flight_prompt {
            let key = (session_id.to_owned(), pred.to_owned());
            let pending = self
                .deferred_failed_withdrawal_prunes
                .entry(blocking_id)
                .or_default();
            if !pending.contains(&key) {
                pending.push(key);
            }
            return;
        }
        let remove_session = self
            .failed_wait_withdrawal_predecessors
            .get_mut(session_id)
            .is_some_and(|preds| {
                preds.remove(pred);
                preds.is_empty()
            });
        if remove_session {
            self.failed_wait_withdrawal_predecessors.remove(session_id);
        }
    }

    pub(crate) fn try_prune_failed_wait_withdrawal_predecessor_for_boot_proof(
        &mut self,
        session_id: &str,
        pred: &str,
    ) {
        self.try_prune_failed_wait_withdrawal_predecessor(session_id, pred, None);
    }

    /// Clears ONLY the failed-withdrawal mark for `(session_id, prompt_id)`
    /// after an exact `WaitWithdrawal` fence confirmation proves the withdrawn
    /// row and producer marker consumption durable on SQLite with zero
    /// overlapping barrier tokens. Never clears foreign blocks or other IDs.
    pub(crate) fn clear_failed_wait_withdrawal_predecessor_for_confirmed_boot_proof(
        &mut self,
        session_id: &str,
        prompt_id: &str,
    ) {
        let remove_session = self
            .failed_wait_withdrawal_predecessors
            .get_mut(session_id)
            .is_some_and(|preds| {
                preds.remove(prompt_id);
                preds.is_empty()
            });
        if remove_session {
            self.failed_wait_withdrawal_predecessors.remove(session_id);
        }
    }

    pub(crate) fn wait_withdrawal_predecessor_blocked(
        &self,
        session_id: &str,
        predecessor_prompt_id: &str,
    ) -> bool {
        self.has_pending_wait_withdrawal_barrier(session_id, predecessor_prompt_id)
            || self.has_failed_wait_withdrawal_predecessor(session_id, predecessor_prompt_id)
    }

    pub(crate) fn any_predecessor_has_pending_wait_withdrawal_barrier(
        &self,
        session_id: &str,
        predecessors: &crate::delegations::WaitPredecessorList,
    ) -> bool {
        let Some(session_barriers) = self.pending_wait_withdrawal_barriers.get(session_id) else {
            return false;
        };
        predecessors.iter().any(|pred| {
            #[cfg(test)]
            Self::record_test_wait_withdrawal_predecessor_visit();
            session_barriers
                .get(pred.as_str())
                .is_some_and(|tokens| !tokens.is_empty())
        })
    }

    pub(crate) fn any_predecessor_has_failed_wait_withdrawal(
        &self,
        session_id: &str,
        predecessors: &crate::delegations::WaitPredecessorList,
    ) -> bool {
        let Some(session_failed) = self.failed_wait_withdrawal_predecessors.get(session_id) else {
            return false;
        };
        predecessors.iter().any(|pred| {
            #[cfg(test)]
            Self::record_test_wait_withdrawal_predecessor_visit();
            session_failed.contains(pred.as_str())
        })
    }

    pub(crate) fn prompt_has_pending_wait_withdrawal_barrier(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> bool {
        let Some(session_barriers) = self.pending_wait_withdrawal_barriers.get(session_id) else {
            return false;
        };
        self.wait_predecessor_dependencies
            .get(&(session_id.to_owned(), prompt_id.to_owned()))
            .is_some_and(|preds| {
                preds.iter().any(|pred| {
                    #[cfg(test)]
                    Self::record_test_wait_withdrawal_predecessor_visit();
                    session_barriers
                        .get(pred.as_str())
                        .is_some_and(|tokens| !tokens.is_empty())
                })
            })
    }

    pub(crate) fn prompt_failed_by_wait_withdrawal(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> bool {
        let Some(session_failed) = self.failed_wait_withdrawal_predecessors.get(session_id) else {
            return false;
        };
        self.wait_predecessor_dependencies
            .get(&(session_id.to_owned(), prompt_id.to_owned()))
            .is_some_and(|preds| {
                preds.iter().any(|pred| {
                    #[cfg(test)]
                    Self::record_test_wait_withdrawal_predecessor_visit();
                    session_failed.contains(pred.as_str())
                })
            })
    }

    pub(crate) fn prompt_blocked_by_wait_withdrawal(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> bool {
        self.prompt_has_pending_wait_withdrawal_barrier(session_id, prompt_id)
            || self.prompt_failed_by_wait_withdrawal(session_id, prompt_id)
    }

    pub(crate) fn note_failed_wait_withdrawal_predecessor(
        &mut self,
        session_id: &str,
        predecessor_prompt_id: &str,
    ) {
        self.failed_wait_withdrawal_predecessors
            .entry(session_id.to_owned())
            .or_default()
            .insert(predecessor_prompt_id.to_owned());
        let wait_predecessor_dependencies = &self.wait_predecessor_dependencies;
        self.wait_behind_predecessor_wakes
            .retain(|prompt_id, target| {
                if target.session_id != session_id {
                    return true;
                }
                let in_same_batch = target
                    .same_batch_predecessors
                    .iter()
                    .any(|pred| pred == predecessor_prompt_id);
                let in_recorded_deps = wait_predecessor_dependencies
                    .get(&(session_id.to_owned(), prompt_id.clone()))
                    .is_some_and(|preds| preds.iter().any(|pred| pred == predecessor_prompt_id));
                !(in_same_batch || in_recorded_deps)
            });
        if let Some(entries) = self.boot_deferred_ordinary_wakes.get_mut(session_id) {
            entries.retain(|wake| match wake {
                crate::turn::BootDeferredOrdinaryWake::Owned {
                    required_confirmed_withdrawals,
                    ..
                } => !required_confirmed_withdrawals
                    .iter()
                    .any(|pred| pred == predecessor_prompt_id),
                crate::turn::BootDeferredOrdinaryWake::ReceiptedWait { owner, .. } => !owner
                    .required_confirmed_withdrawals
                    .iter()
                    .any(|pred| pred == predecessor_prompt_id),
                _ => true,
            });
            if entries.is_empty() {
                self.boot_deferred_ordinary_wakes.remove(session_id);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_WAIT_WITHDRAWAL_PREDECESSOR_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl StateInner {
    pub(crate) fn reset_test_wait_withdrawal_predecessor_visits() {
        TEST_WAIT_WITHDRAWAL_PREDECESSOR_VISITS.with(|count| count.set(0));
    }

    pub(crate) fn test_wait_withdrawal_predecessor_visits() -> usize {
        TEST_WAIT_WITHDRAWAL_PREDECESSOR_VISITS.with(|count| count.get())
    }

    pub(crate) fn record_test_wait_withdrawal_predecessor_visit() {
        TEST_WAIT_WITHDRAWAL_PREDECESSOR_VISITS.with(|count| count.set(count.get() + 1));
    }
}
