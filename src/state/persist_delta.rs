// What the persist thread is asked and what it writes: `PersistRequest`,
// the plan captured under the state mutex with its session and
// delegation candidates, and the materialized `PersistDelta`. Collecting
// them is in inner_methods.rs and writing in persist/mod.rs.
// New file, split from state.rs.

use crate::persist_fence::PersistFence;
use crate::persisted_state::{PersistedSessionRecord, PersistedState};
use crate::wire::DelegationRecord;
use std::collections::BTreeMap;

/// Wake signal sent to the background persist thread.
///
/// The persist thread owns an `Arc<StateMutex<StateInner>>` and collects
/// the diff itself on each tick — it captures a lightweight selection under
/// the global mutex, then clones each selected session/delegation in a separate
/// acquisition before writing to SQLite via `persist_delta_via_cache` (see
/// `persist/mod.rs`).
/// Ordinary requests carry only a wake signal. Fences additionally carry a
/// narrow content target and a completion handle, never a full state snapshot.
pub(crate) enum PersistRequest {
    /// Incremental persist: the thread looks up the current
    /// `last_mutation_stamp` and writes only the sessions that
    /// advanced past the thread's own watermark.
    Delta,
    /// A content-specific durability acknowledgement. Not yet used by request
    /// handlers; ordinary state writes retain their asynchronous contract.
    #[allow(dead_code)]
    Fence(Box<PersistFence>),
    /// Graceful-shutdown signal: the persist worker performs one final
    /// drain-and-write tick (so any pending mutation reaches SQLite),
    /// then exits its loop. The matching `JoinHandle` lives on
    /// `AppState::persist_thread_handle` and `AppState::shutdown_persist_blocking`
    /// is the documented shutdown entry point — see also bugs.md
    /// "Server restart without browser refresh can lose the last
    /// streamed message" for the durability contract this closes.
    Shutdown,
}

/// Lightweight selection captured in one pass under `AppState::inner`.
///
/// Session transcripts and delegation payloads are deliberately represented by
/// ids here. The persistence worker materializes those large values one record
/// at a time, releasing the global state mutex between records so a batch of
/// dirty transcripts cannot form one long application-wide lock convoy.
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct PersistDeltaPlan {
    pub(crate) metadata: PersistedState,
    pub(crate) changed_sessions: Vec<PersistSessionCandidate>,
    pub(crate) removed_session_ids: Vec<String>,
    pub(crate) changed_delegations: Vec<PersistDelegationCandidate>,
    pub(crate) removed_delegation_ids: Vec<String>,
    pub(crate) drained_delegation_tombstones: BTreeMap<String, u64>,
    pub(crate) drained_explicit_tombstones: Vec<String>,
    pub(crate) watermark: u64,
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) struct PersistSessionCandidate {
    pub(crate) session_id: String,
    pub(crate) mutation_stamp: u64,
    pub(crate) persist_prompt_history: bool,
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) struct PersistDelegationCandidate {
    pub(crate) delegation_id: String,
    pub(crate) mutation_stamp: u64,
}

pub(crate) enum PersistCandidateMaterialization<T> {
    Snapshot(T),
    Changed,
}

/// The fully materialized diff the persist thread writes on each tick.
///
/// `changed_sessions` contains only sessions selected by a preceding
/// [`PersistDeltaPlan`]. `removed_session_ids` is the union of explicit
/// removals and sessions that were hidden when selected. Candidates that
/// change before materialization are omitted from that pass; the plan watermark
/// advances, and their later mutation stamp or tombstone selects them again.
/// Production performs one bounded re-plan pass before returning the delta and
/// retains the remaining deferred ids for diagnostics.
/// The persist thread writes the delta to SQLite with targeted
/// session/delegation upserts and deletes.
/// `drained_explicit_tombstones` keeps only tombstones drained from state so a
/// failed write can restore those without duplicating synthesized deletes.
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct PersistDelta {
    pub(crate) metadata: PersistedState,
    pub(crate) changed_sessions: Vec<PersistedSessionRecord>,
    pub(crate) removed_session_ids: Vec<String>,
    pub(crate) changed_delegations: Option<Vec<DelegationRecord>>,
    pub(crate) removed_delegation_ids: Vec<String>,
    pub(crate) deferred_session_ids: Vec<String>,
    pub(crate) deferred_prompt_history_session_ids: Vec<String>,
    pub(crate) deferred_delegation_ids: Vec<String>,
    pub(crate) drained_delegation_tombstones: BTreeMap<String, u64>,
    pub(crate) drained_explicit_tombstones: Vec<String>,
    pub(crate) watermark: u64,
}
