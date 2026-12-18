// Commit + persist + SSE broadcast pipeline for `AppState`.
//
// Every client-visible mutation in TermAl lands here. The contract is
// a monotonic `revision` counter on `StateInner`: each `commit_locked`
// call bumps it by one, clients subscribe to the revision stream via
// SSE, and clients that reconnect can resume from a known revision
// and replay any deltas they missed. The counter is load-bearing for
// the remote-proxy sync path too — see `remote/sync.rs` for how
// remote followers compare their own applied revision against the
// source's.
//
// Two flavours of event leave the backend, both on one ordered channel
// (`StateBroadcastSenders::stream_events`, which `/api/events` reads):
//
// - **State snapshots** — the metadata-first `StateResponse` shape, queued
//   after coalescing general commits by the owned broadcaster thread. Used by
//   new SSE clients and remote proxies that need a ground-truth
//   snapshot after reconnect.
//   Once it has emitted a cut, the broadcaster sends later cuts as a
//   cumulative `stateDiff` from that cut (`state/broadcast_diff.rs`) for
//   connections that opted in, plus the full snapshot only while legacy
//   connections are counted.
// - **Delta events** (`DeltaEvent` in `wire/delta.rs`) — narrow per-field
//   updates queued behind any earlier state snapshot and then pushed by
//   that same broadcaster thread. Clients that stay connected apply them to
//   their local copy without re-parsing the whole state tree.
//
// Snapshots and deltas must reach a client in the order they were
// published, so they share the one channel; a reader merging two channels
// could let a newer snapshot overtake an older delta. Test builds also send
// each payload to a per-kind observer channel (`state_events`,
// `delta_events`) so a test can watch one kind alone; production has none.
//
// There is also a separate channel — `file_events` — for file-system
// watch notifications (see `workspace_watch/`). These are not tied
// to the revision counter and fire independently whenever a watched
// path changes; they exist so the UI's workspace tree can repaint
// without waiting for a full state refresh, and because file-change
// bursts would overwhelm the state and delta stream.
//
// Mutation-stamp → persist pattern. `commit_locked` bumps every
// mutated session's `mutation_stamp` via `session_mut_by_index`, and
// the background persist thread wakes on each commit, collects the
// diff of sessions whose stamp is newer than its last watermark, and
// writes them to disk. This keeps the state mutex off the I/O path.
// The `_delta_*` variants of commit exist for mutations that change
// *only* a narrow per-session field; they skip the full snapshot
// broadcast and emit a delta event instead. Internal bookkeeping
// (watermarks, readiness cache eviction, etc.) that shouldn't tick
// the client-visible revision uses [`Self::persist_internal_locked`].
//
// General commits capture immutable metadata at the commit's exact revision.
// Session projections are cached by mutation stamp; unchanged summaries share
// Arcs across captures. The worker materializes the full DTO and serializes it
// outside StateInner. Adjacent snapshots coalesce without crossing any delta.
// The bounded queue retains the base eviction policy: drop
// the oldest pending work rather than block a producer under the state mutex.
// An overflow also sets a lagged flag kept outside the bounded queue, which the
// worker takes before the next retained item and forwards as a lagged marker:
// SSE consumers then resync summaries and hydrate transcripts, since revision
// gaps alone cannot prove a metadata-first transcript is complete. The marker
// has no revision or body sequence and is not part of the commit order.
// This keeps the state mutex off the slow-serialization critical path for
// commit-heavy routes like `put_workspace_layout`. When there is no broadcaster
// mailbox (notably: test builds that construct `AppState` without spawning the
// broadcaster thread) we fall back to synchronous serialize + broadcast so tests
// can still assert SSE behaviour.

use crate::api::{
    WorkspaceFileChangeEvent, WorkspaceFilesChangedEvent, workspace_files_covering_invalidation,
};
use crate::engram::unadmitted::EngramRuntimeObservationLifetime;
use crate::federation::executor::FederationExecutorWakeSignal;
use crate::host_reads::capture_lifetime::CaptureLifetime;
use crate::output::encoding::{encode_sse_json, observe_output_limit};
use crate::persist::{
    PersistSessionRejection, persist_created_session, persist_locked_state_to_sqlite_report,
};
use crate::session_waits::SessionWaitDeltaTrigger;
use crate::state::{
    AppState, NativeSseStreamEvent, PersistRequest, SessionRecord, SseStreamEvent,
    StateBroadcastWork, StateInner, forward_state_broadcast_work,
};
use crate::test_run::{
    TestRunActivitiesSnapshot, TestRunHistoryProjection, TestRunOverviewSnapshot,
};
use crate::wire::{DeltaEvent, StateResponse, StateSessionSummary};
use crate::workspace_watch::bound_workspace_publication;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::broadcast;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PersistDispatch {
    BackgroundQueued,
    // Global metadata committed. Session-bound owners still require their
    // exact row proof; an isolated sibling is not a failed metadata write.
    Synchronous,
}

#[derive(Debug)]
pub(crate) struct PersistDispatchOutcome {
    pub(crate) dispatch: PersistDispatch,
    pub(crate) rejected_sessions: Vec<PersistSessionRejection>,
}

impl PersistDispatchOutcome {
    pub(crate) fn require_session_saved(&self, session_id: &str) -> Result<()> {
        if let Some(rejected) = self
            .rejected_sessions
            .iter()
            .find(|row| row.session_id == session_id)
        {
            bail!(
                "session `{}` was not saved: {}",
                rejected.session_id,
                rejected.error
            );
        }
        Ok(())
    }

    fn rejected_remote_session<'a>(
        &'a self,
        inner: &StateInner,
    ) -> Option<&'a PersistSessionRejection> {
        self.rejected_sessions.iter().find(|row| {
            inner
                .find_session_index(&row.session_id)
                .is_some_and(|index| inner.sessions[index].remote_id.is_some())
        })
    }

    pub(crate) fn require_remote_rows_saved(&self, inner: &StateInner) -> Result<()> {
        if let Some(rejected) = self.rejected_remote_session(inner) {
            bail!(
                "remote session `{}` was not saved: {}",
                rejected.session_id,
                rejected.error
            );
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_AFTER_TEXT_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_BEFORE_STATE_SERIALIZE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

// Shared by production host retirement and fixture hosts. No StateInner or
// persistent store is needed to own these process-local workers.
pub(crate) fn retire_capture_observation_workers(
    captures: &Arc<CaptureLifetime>,
    observations: &Arc<EngramRuntimeObservationLifetime>,
    federation: &FederationExecutorWakeSignal,
    shutdown: &tokio::sync::watch::Sender<bool>,
) {
    observations.request_stop();
    captures.stop();
    federation.stop();
    observations.stop_and_join();
    shutdown.send_replace(true);
    captures.stop_and_join();
}

/// Returns whether a delta targets a remote proxy session on this host and
/// must therefore reach only local UI subscribers, never `nativeOnly=1`
/// host-to-host peer subscribers.
fn delta_is_remote_proxy_local_ui_only(inner: &StateInner, event: &DeltaEvent) -> bool {
    let session_is_remote_proxy = |session_id: &str| {
        inner
            .find_session_index(session_id)
            .is_some_and(|index| inner.sessions[index].remote_id.is_some())
    };
    // Exhaustive on purpose: any new per-session delta variant must classify
    // its host-exchange visibility explicitly.
    match event {
        DeltaEvent::SessionCreated {
            session_id,
            session,
            ..
        } => session.remote_id.is_some() || session_is_remote_proxy(session_id),
        DeltaEvent::MessageCreated { session_id, .. }
        | DeltaEvent::MessageUpdated { session_id, .. }
        | DeltaEvent::TextDelta { session_id, .. }
        | DeltaEvent::TextReplace { session_id, .. }
        | DeltaEvent::CommandUpdate { session_id, .. }
        | DeltaEvent::ParallelAgentsUpdate { session_id, .. }
        | DeltaEvent::TestRunCardUpdated { session_id, .. }
        | DeltaEvent::ConversationMarkerCreated { session_id, .. }
        | DeltaEvent::ConversationMarkerUpdated { session_id, .. }
        | DeltaEvent::ConversationMarkerDeleted { session_id, .. } => {
            session_is_remote_proxy(session_id)
        }
        // OrchestratorsUpdated is split in StateBroadcastSenders::send_delta_event_with_scope
        // so native-only subscribers still receive filtered native orchestrators.
        DeltaEvent::OrchestratorsUpdated { .. }
        | DeltaEvent::CodexUpdated { .. }
        | DeltaEvent::DelegationCreated { .. }
        | DeltaEvent::DelegationWaitCreated { .. }
        | DeltaEvent::DelegationWaitConsumed { .. }
        | DeltaEvent::DelegationWaitResumeDispatchFailed { .. }
        | DeltaEvent::DelegationUpdated { .. }
        | DeltaEvent::DelegationCompleted { .. }
        | DeltaEvent::DelegationFailed { .. }
        | DeltaEvent::DelegationCanceled { .. }
        | DeltaEvent::TestRunChanged { .. }
        | DeltaEvent::TestRunRemoved { .. }
        | DeltaEvent::TestRunsInvalidated { .. }
        | DeltaEvent::TestRunWaitCreated { .. }
        | DeltaEvent::TestRunWaitConsumed { .. }
        | DeltaEvent::TestRunWaitResumeDispatchFailed { .. }
        | DeltaEvent::SessionWaitsUpdated { .. } => false,
    }
}

impl AppState {
    /// Central commit path: bumps the revision, wakes the persist
    /// thread, and broadcasts a metadata-first state snapshot over SSE.
    ///
    /// Call this after *any* mutation that should be visible to
    /// clients. The metadata-first snapshot is suitable for mutations
    /// that affect many fields at once (settings, workspace layouts,
    /// project CRUD) or that touch the sessions array shape (create,
    /// remove, reorder). For narrow per-field updates, prefer
    /// [`Self::commit_delta_locked`] to avoid re-serializing the
    /// whole state.
    pub(crate) fn commit_locked(&self, inner: &mut StateInner) -> Result<u64> {
        let (revision, _) = self.commit_locked_with_persist_dispatch(inner)?;
        Ok(revision)
    }

    /// Commits a mutation that affects only remote-proxy or transport-mirror
    /// state on this host: bumps revision, persists, and broadcasts to local UI
    /// subscribers without emitting a `nativeOnly=1` peer snapshot (preventing
    /// bidirectional snapshot echo loops).
    pub(crate) fn commit_local_ui_only_locked(&self, inner: &mut StateInner) -> Result<u64> {
        let (revision, _) = self.commit_persisted_delta_locked_with_outcome(inner)?;
        self.publish_local_ui_state_locked(inner);
        Ok(revision)
    }

    /// A row-bound commit keeps the ordinary queueing contract, but a
    /// synchronous fallback must have saved this session before reporting
    /// success. A rejected sibling does not invalidate this row or metadata.
    pub(crate) fn commit_session_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
    ) -> Result<u64> {
        self.commit_session_locked_with_dispatch(inner, session_id)
            .map(|(revision, _)| revision)
    }

    pub(crate) fn commit_session_locked_with_dispatch(
        &self,
        inner: &mut StateInner,
        session_id: &str,
    ) -> Result<(u64, PersistDispatch)> {
        let (revision, outcome, recovered_ack_runs) =
            self.commit_persisted_delta_locked_raw(inner)?;
        if let Err(error) = outcome.require_session_saved(session_id) {
            self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
            return Err(error);
        }
        self.publish_state_locked(inner);
        Ok((revision, outcome.dispatch))
    }

    pub(crate) fn commit_persisted_session_delta_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
    ) -> Result<u64> {
        let (revision, outcome, recovered_ack_runs) =
            self.bump_revision_and_persist_locked_raw(inner)?;
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        outcome.require_session_saved(session_id)?;
        Ok(revision)
    }

    /// Central commit path with an explicit persistence disposition.
    ///
    /// Most callers only need [`Self::commit_locked`]. Project deletion also
    /// needs to know whether the primary-state mutation was queued for the
    /// background worker or synchronously persisted after a disconnected
    /// channel, because destructive cleanup in `coordination.sqlite` is safe
    /// only after `termal.sqlite` is durable.
    pub(crate) fn commit_locked_with_persist_dispatch(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatch)> {
        let (revision, outcome) = self.commit_locked_with_persist_outcome(inner)?;
        Ok((revision, outcome.dispatch))
    }

    pub(crate) fn commit_locked_with_persist_outcome(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatchOutcome)> {
        let (revision, outcome, _) = self.commit_persisted_delta_locked_raw(inner)?;
        self.publish_state_locked(inner);
        Ok((revision, outcome))
    }

    /// Preserves the full commit's persistence disposition and housekeeping
    /// without building a global snapshot. Publication stays with the caller
    /// under this same lock. A failed persistence attempt still consumes its
    /// revision, which a narrow caller can use to expose that factual failure.
    #[cfg(test)]
    pub(crate) fn commit_persisted_delta_locked_with_dispatch(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatch)> {
        let (revision, outcome) = self.commit_persisted_delta_locked_with_outcome(inner)?;
        Ok((revision, outcome.dispatch))
    }

    /// Variant of [`Self::commit_persisted_delta_locked_with_dispatch`] that
    /// returns any verification-ACK override run ids cleared by this commit so
    /// a caller finishing in-memory state updates under the same lock can
    /// publish wait updates once against the final coherent state.
    pub(crate) fn commit_persisted_delta_locked_with_dispatch_and_recovered_acks(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatch, BTreeSet<String>)> {
        let (revision, outcome, recovered_ack_runs) =
            self.commit_persisted_delta_locked_raw(inner)?;
        Ok((revision, outcome.dispatch, recovered_ack_runs))
    }

    pub(crate) fn commit_persisted_delta_locked_with_outcome(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatchOutcome)> {
        let (revision, outcome, recovered_ack_runs) =
            self.commit_persisted_delta_locked_raw(inner)?;
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        Ok((revision, outcome))
    }

    pub(crate) fn commit_persisted_delta_locked_raw(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatchOutcome, BTreeSet<String>)> {
        inner.retain_hidden_source_observation_sessions();
        let (revision, outcome, recovered_ack_runs) =
            self.bump_revision_and_persist_locked_raw(inner)?;
        self.finish_persist_dispatch_locked(inner, &outcome);
        Ok((revision, outcome, recovered_ack_runs))
    }

    /// A child refresh finishes only its affected body certificates. It shares
    /// the existing revision/persistence owner while global retention and
    /// snapshot publication remain with their ordinary maintenance callers.
    pub(crate) fn commit_delegation_refresh_locked(
        &self,
        inner: &mut StateInner,
        affected_sessions: &BTreeSet<String>,
    ) -> Result<u64> {
        for session_id in affected_sessions {
            if let Some(index) = inner.find_session_index(session_id) {
                let record = &mut inner.sessions[index];
                if record.is_local_session() {
                    record.body_sequence.finish_commit();
                }
            }
        }
        let (revision, outcome, recovered_ack_runs) =
            self.persist_committed_revision_locked_raw(inner)?;
        self.finish_persist_dispatch_locked(inner, &outcome);
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        Ok(revision)
    }

    fn finish_persist_dispatch_locked(
        &self,
        inner: &mut StateInner,
        outcome: &PersistDispatchOutcome,
    ) {
        // Dirty settings markers arise only when the disconnected-channel
        // synchronous fallback failed. If any later commit reaches the same
        // synchronous persistence path successfully, the full preferences
        // snapshot is durable and those retry markers are no longer needed.
        // The production receiver is owned by one worker and `persist_tx` is
        // never replaced, so a disconnected queue cannot later recover into a
        // background-queued path that would leave these markers stale.
        if outcome.dispatch == PersistDispatch::Synchronous {
            inner.settings_persist_dirty = false;
            inner.remote_settings_persist_dirty = false;
            // A failed remote-delta fallback also leaves memory authoritative.
            // Metadata committed, but an isolated proxy row may still need its
            // existing retry owner. Sibling metadata success cannot clear it.
            inner.remote_delta_persist_dirty = outcome.rejected_remote_session(inner).is_some();
        }
    }

    /// Commits a newly visible session and wakes the background persist
    /// thread so the new record lands in SQLite without holding the
    /// state mutex across disk I/O.
    ///
    /// Previously this called `persist_created_session` synchronously
    /// under the caller's mutex lock, so every session create blocked
    /// every concurrent request (SSE publishers, other handlers, the
    /// background persist thread itself) behind a full SQLite
    /// transaction — connection open, `ensure_sqlite_state_schema`
    /// upsert, metadata + session INSERT OR UPDATE, commit with
    /// fsync. On slow disks that adds 10–100 ms to every session
    /// creation while holding the global state lock.
    ///
    /// The session's `mutation_stamp` was already advanced by
    /// `session_mut_by_index` / `push_session` in the caller, so
    /// split-lock delta collection on the background thread
    /// picks this record up on the next tick and writes it via the
    /// cached `SqlitePersistConnectionCache`. The crash-before-
    /// persist window loses at most a just-created empty session
    /// shell (metadata + config, no user content) — the same
    /// durability posture `persist_internal_locked` already has for
    /// every subsequent mutation on the session.
    ///
    /// Test + shutdown fallback: when `persist_tx.send` fails
    /// (channel disconnected — tests construct `AppState` with a
    /// receiver-dropped channel; shutdown happens if the persist
    /// thread exited early), fall back to the original synchronous
    /// `persist_created_session` path. That fallback writes a full
    /// snapshot so any sibling mutations from the create flow land
    /// with the created session.
    pub(crate) fn commit_session_created_locked(
        &self,
        inner: &mut StateInner,
        record: &SessionRecord,
    ) -> Result<u64> {
        self.commit_session_created_locked_with_outcome(inner, record)
            .map(|(revision, _)| revision)
    }

    pub(crate) fn commit_session_created_locked_with_outcome(
        &self,
        inner: &mut StateInner,
        record: &SessionRecord,
    ) -> Result<(u64, PersistDispatchOutcome)> {
        // Ordering note: the revision tick happens before the
        // persist-route selection to match `persist_internal_locked`
        // (see [`Self::persist_internal_locked`] / `bump_revision_and_persist_locked`).
        // On the fallback path, if `persist_created_session` returns
        // `Err` the revision has already advanced but no persist
        // work landed — the caller surfaces that as
        // `ApiError::internal`, the record is not in SQLite, and the
        // next successful commit produces a non-contiguous revision.
        // Nothing today requires strict contiguity (clients gap-detect
        // and resync via `/api/state`), and keeping the ordering
        // symmetric with the sibling means the two paths share one
        // durability posture.
        inner.finish_body_sequence_commits();
        inner.revision = inner
            .revision
            .checked_add(1)
            .context("state revision space exhausted")?;
        let outcome = if self.persist_tx.send(PersistRequest::Delta).is_err() {
            let rejected_sessions = persist_created_session(&self.persistence_path, inner, record)?;
            self.persist_observer
                .record_session_rejections(&rejected_sessions);
            PersistDispatchOutcome {
                dispatch: PersistDispatch::Synchronous,
                rejected_sessions,
            }
        } else {
            PersistDispatchOutcome {
                dispatch: PersistDispatch::BackgroundQueued,
                rejected_sessions: Vec::new(),
            }
        };
        let recovered_ack_runs =
            Self::take_unpersisted_verification_ack_override_run_ids_locked(inner);
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        outcome.require_session_saved(&record.session.id)?;
        Ok((inner.revision, outcome))
    }

    // Internal bookkeeping changes should be persisted without advancing the
    // client-visible revision.
    /// Persists internal locked.
    ///
    /// Sends a `PersistRequest::Delta` wake signal to the background
    /// persist thread; the thread captures a lightweight plan and then
    /// snapshots each changed record under a separate lock acquisition. This
    /// means `commit_locked` no
    /// longer pays to clone `PersistedState::from_inner(inner)` under
    /// the state mutex on every mutation — for a visible-session list
    /// with long transcripts, that clone used to dominate the
    /// mutation hot path.
    ///
    /// In `#[cfg(test)]` builds, `AppState` is typically constructed
    /// manually with a disconnected persist channel; the send fails
    /// and we fall back to the old synchronous JSON persist so
    /// existing test infrastructure keeps working.
    pub(crate) fn persist_internal_locked(&self, inner: &StateInner) -> Result<()> {
        self.persist_internal_locked_with_dispatch(inner)
            .map(|_| ())
    }

    /// Session-bound bookkeeping and synchronous fence fallbacks must not
    /// mistake a partial full-state write for acknowledgement of their row.
    /// A live worker still acknowledges exact content through its fence.
    pub(crate) fn persist_session_internal_locked(
        &self,
        inner: &StateInner,
        session_id: &str,
    ) -> Result<()> {
        self.persist_internal_locked_with_outcome(inner)?
            .require_session_saved(session_id)
    }

    pub(crate) fn persist_internal_locked_with_dispatch(
        &self,
        inner: &StateInner,
    ) -> Result<PersistDispatch> {
        // Metadata/delegation consumers retain their existing disposition.
        // Session-row retry owners use the detailed outcome below instead.
        self.persist_internal_locked_with_outcome(inner)
            .map(|outcome| outcome.dispatch)
    }

    pub(crate) fn persist_internal_locked_with_dispatch_and_recovered_acks(
        &self,
        inner: &StateInner,
    ) -> Result<(PersistDispatch, BTreeSet<String>)> {
        let (outcome, recovered_ack_runs) = self.persist_internal_locked_with_outcome_raw(inner)?;
        Ok((outcome.dispatch, recovered_ack_runs))
    }

    fn persist_synchronous_locked_raw(
        &self,
        inner: &StateInner,
    ) -> Result<(PersistDispatchOutcome, BTreeSet<String>)> {
        let (_, rejected_sessions) =
            persist_locked_state_to_sqlite_report(&self.persistence_path, inner)?;
        self.persist_observer
            .record_session_rejections(&rejected_sessions);
        let recovered_ack_runs =
            Self::take_unpersisted_verification_ack_override_run_ids_locked(inner);
        Ok((
            PersistDispatchOutcome {
                dispatch: PersistDispatch::Synchronous,
                rejected_sessions,
            },
            recovered_ack_runs,
        ))
    }

    pub(crate) fn persist_synchronous_locked(
        &self,
        inner: &StateInner,
    ) -> Result<PersistDispatchOutcome> {
        let (outcome, recovered_ack_runs) = self.persist_synchronous_locked_raw(inner)?;
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        Ok(outcome)
    }

    fn persist_internal_locked_with_outcome_raw(
        &self,
        inner: &StateInner,
    ) -> Result<(PersistDispatchOutcome, BTreeSet<String>)> {
        if self.persist_tx.send(PersistRequest::Delta).is_err() {
            // Channel disconnected — synchronous fallback for tests
            // and any shutdown path where the persist thread has
            // already exited. Build the full persist payload here
            // because we have no background worker to do it.
            return self.persist_synchronous_locked_raw(inner);
        }
        let recovered_ack_runs =
            Self::take_unpersisted_verification_ack_override_run_ids_locked(inner);
        Ok((
            PersistDispatchOutcome {
                dispatch: PersistDispatch::BackgroundQueued,
                rejected_sessions: Vec::new(),
            },
            recovered_ack_runs,
        ))
    }

    pub(crate) fn persist_internal_locked_with_outcome(
        &self,
        inner: &StateInner,
    ) -> Result<PersistDispatchOutcome> {
        let (outcome, recovered_ack_runs) = self.persist_internal_locked_with_outcome_raw(inner)?;
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        Ok(outcome)
    }

    /// Drains any pending persist work and joins the background persist
    /// thread. Intended to run as the last step of a graceful shutdown
    /// (after `axum::serve` returns) so the very last `commit_locked` /
    /// `commit_persisted_delta_locked` reaches SQLite before the
    /// process exits — closing the durability window described in
    /// bugs.md "Server restart without browser refresh can lose the
    /// last streamed message".
    ///
    /// Idempotent: subsequent calls are a no-op once the handle has
    /// been taken. Safe to call from `AppState` clones — the handle is
    /// shared via `Arc<Mutex<Option<_>>>`. Test-only constructors that
    /// don't spawn the worker store `None`; this method then has no
    /// thread to wait on and returns immediately. The handle mutex is
    /// held through `handle.join()` so a concurrent shutdown caller cannot
    /// observe `None` and publish `persist_worker_alive == false` while
    /// the join owner is still waiting for the worker to exit.
    ///
    /// Sends `PersistRequest::Shutdown` and joins the thread. The
    /// worker's loop drains every queued `Delta` (including any
    /// commits queued between the shutdown signal and the worker's
    /// next iteration) and runs one final split-lock delta collection /
    /// `persist_delta_via_cache` pass before exiting. After `join()`
    /// returns this method performs one final synchronous full-state
    /// persist while holding `inner`, then flips `persist_worker_alive`
    /// before releasing `inner`. That closes the narrow window where a
    /// delta-only mutation could land after the worker's final
    /// collection but before shutdown returned.
    ///
    /// `commit_delta_locked` calls AFTER this method returns are safe:
    /// the alive flag is flipped to `false` only after `handle.join()`
    /// completes, so the synchronous fallback path is never racing the
    /// worker's still-in-progress final drain. `commit_locked` and
    /// `commit_persisted_delta_locked` already infer fallback from
    /// `persist_tx.send` failure when the worker has exited and the
    /// channel becomes disconnected after the last sender drops; that
    /// inference can lag while other `AppState` clones still hold senders,
    /// so callers that need strict durability for those variants should
    /// quiesce their producers before invoking this method.
    #[cfg(test)]
    pub(crate) fn shutdown_persist_blocking(&self) {
        // Fixture constructors intentionally own no worker. Preserve their
        // no-op teardown while production always checks the final full cut.
        if let Err(err) = self.shutdown_persist_result(false) {
            eprintln!(
                "[termal] final synchronous persist failed during graceful shutdown: {err:#}"
            );
        }
    }

    /// Retire the worker and prove the final full cut, including any session
    /// the normal writer isolated. A partial save cannot prove graceful exit.
    pub(crate) fn shutdown_persist_checked(&self) -> Result<()> {
        self.shutdown_persist_result(true)
    }

    fn shutdown_persist_result(&self, require_final_cut: bool) -> Result<()> {
        // This only retires the writer (tests also swap it while the host
        // keeps running). Real host retirement is owned by
        // trigger_shutdown_signal, which joins observation installs first.
        #[cfg(test)]
        self.federation_executor_wake_signal
            .observe("persistShutdown");
        let mut guard = self
            .persist_thread_handle
            .lock()
            .expect("persist thread handle mutex poisoned");
        let handle = guard.take();
        let _shutdown_guard = guard;
        if handle.is_none() && !require_final_cut {
            self.persist_settlement_lifetime.stop_and_join();
            self.persist_worker_alive
                .store(false, std::sync::atomic::Ordering::Release);
            return Ok(());
        }
        // Best-effort signal: if the channel is already disconnected
        // (worker panicked or exited early) there is nothing to drain
        // — the join below still waits for the OS thread to fully exit.
        // Important: we do NOT flip `persist_worker_alive` to `false`
        // here. Any concurrent `commit_delta_locked` call on another
        // `AppState` clone observing `alive == false` would synchronously
        // write a full-state snapshot in parallel with the worker's
        // still-running final drain — racing two writers on the same
        // file. The flag is flipped AFTER `handle.join()` returns, so
        // the synchronous fallback only fires when the worker is
        // guaranteed not to drain anything. See bugs.md "Post-shutdown
        // persistence writes are not durably ordered" for the failure
        // mode this ordering closes.
        let join_result = if let Some(handle) = handle {
            let _ = self.persist_tx.send(PersistRequest::Shutdown);
            handle
                .join()
                .map_err(|err| anyhow!("persist worker join failed during shutdown: {err:?}"))
        } else {
            // A repeated caller must prove its current cut as well: a prior
            // call may have failed, and handle absence proves no durability.
            Ok(())
        };
        // Close settlement admission permanently for this retired writer and
        // join every persist-fence settlement worker spawned before or during
        // the persist thread's final tick before taking the final synchronous
        // cut, so no settlement thread can outlive shutdown or spawn after the
        // cut to write stale state against a restarted instance.
        self.persist_settlement_lifetime.stop_and_join();
        // Worker and settlement threads have now exited. Persist one final
        // full-state snapshot while holding `inner`, then publish
        // `alive == false` before releasing that lock. This makes
        // shutdown a durability fence: mutations that landed while the
        // worker was joining are included in this write, and mutations
        // after this point see `alive == false` and take the synchronous
        // fallback in `commit_delta_locked`.
        let final_persist_result = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let result = self.persist_synchronous_locked(&inner).and_then(|outcome| {
                let rejected = outcome.rejected_sessions;
                if rejected.is_empty() {
                    Ok(())
                } else {
                    bail!(
                        "final persistence retained last-good rows for {} rejected session(s): {}",
                        rejected.len(),
                        rejected
                            .iter()
                            .take(8)
                            .map(|row| format!("{}: {}", row.session_id, row.error))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            });
            self.persist_worker_alive
                .store(false, std::sync::atomic::Ordering::Release);
            result
        };
        match (join_result, final_persist_result) {
            (Err(join), Err(persist)) => Err(persist.context(format!("{join:#}"))),
            (Err(join), Ok(())) => Err(join),
            (Ok(()), result) => result,
        }
    }

    // Delta-producing changes advance the revision without publishing a full
    // snapshot; the delta event carries the new revision instead. Persisting the
    // full state on every streamed chunk makes long responses increasingly slow,
    // so durable persistence is deferred until the next non-delta commit.
    /// Commit variant that bumps the revision without publishing a snapshot.
    /// Persistence is deferred until the next persist-triggering commit.
    ///
    /// Callers commit first, then enqueue the owned `DeltaEvent` carrying
    /// the returned revision via [`Self::publish_delta_locked`] before
    /// releasing this same state lock. Revision allocation and enqueue
    /// therefore follow one commit order. Used from
    /// the per-session mutation helpers in `session/messages.rs` and
    /// `turn_lifecycle.rs` where full snapshots would be overkill.
    pub(crate) fn commit_delta_locked(&self, inner: &mut StateInner) -> Result<u64> {
        let (revision, recovered_ack_runs) = self.commit_delta_locked_raw(inner)?;
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        Ok(revision)
    }

    pub(crate) fn commit_delta_locked_raw(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, BTreeSet<String>)> {
        inner.finish_body_sequence_commits();
        inner.revision = inner
            .revision
            .checked_add(1)
            .context("state revision space exhausted")?;
        // Post-shutdown durability: this commit shape doesn't send its own
        // `PersistRequest::Delta`. Normally the next persist-triggering
        // commit (via `commit_locked` / `commit_persisted_delta_locked`)
        // wakes the worker, which then drains everything past its
        // watermark — including the mutation_stamps this commit just
        // bumped. After `shutdown_persist_blocking` has run, the worker
        // is gone, so no future signal will drain this. Fall back to a
        // synchronous full-state JSON write on the same path the
        // disconnected-channel test fallback uses.
        //
        // Acquire-load: paired with the Release-store in
        // `shutdown_persist_blocking`, which flips the flag AFTER
        // `handle.join()` returns. Observing `alive == false` therefore
        // means the worker thread has demonstrably exited, so the
        // synchronous write below cannot race the worker's final drain.
        // (Earlier rounds flipped the flag BEFORE the join, which left a
        // window where a concurrent fallback writer and the worker's
        // final drain raced on the same persistence path; see bugs.md
        // "Post-shutdown persistence writes are not durably ordered".)
        // Note: this fallback runs synchronous file I/O while holding
        // `&mut StateInner`. That is acceptable post-shutdown because no
        // concurrent producers should still be running by the time the
        // worker has joined.
        let mut recovered_ack_runs = BTreeSet::new();
        if !self
            .persist_worker_alive
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let (outcome, recovered) = self.persist_synchronous_locked_raw(inner)?;
            recovered_ack_runs = recovered;
            if outcome.rejected_remote_session(inner).is_some() {
                inner.remote_delta_persist_dirty = true;
            }
        }
        Ok((inner.revision, recovered_ack_runs))
    }

    // Some live-update paths still need durable persistence, but should not force a full-state
    // SSE snapshot when a small targeted delta is enough for the UI.
    /// Like [`Self::commit_delta_locked`] but used by paths where
    /// the mutation has already been persisted (or will be persisted
    /// out-of-band) — skips the wake-persist-thread step.
    pub(crate) fn commit_persisted_delta_locked(&self, inner: &mut StateInner) -> Result<u64> {
        self.bump_revision_and_persist_locked(inner)
    }

    /// Inner helper: ticks `inner.revision` by one and signals the
    /// background persist thread to pick up whatever sessions got
    /// stamped by this commit. Does not broadcast — the caller
    /// (`commit_locked` or the delta variants) publishes separately.
    pub(crate) fn bump_revision_and_persist_locked(&self, inner: &mut StateInner) -> Result<u64> {
        let (revision, _) = self.bump_revision_and_persist_locked_with_dispatch(inner)?;
        Ok(revision)
    }

    pub(crate) fn bump_revision_and_persist_locked_with_dispatch(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatch)> {
        let (revision, outcome) = self.bump_revision_and_persist_locked_with_outcome(inner)?;
        Ok((revision, outcome.dispatch))
    }

    pub(crate) fn bump_revision_and_persist_locked_raw(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatchOutcome, BTreeSet<String>)> {
        inner.finish_body_sequence_commits();
        self.persist_committed_revision_locked_raw(inner)
    }

    pub(crate) fn bump_revision_and_persist_locked_with_outcome(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatchOutcome)> {
        let (revision, outcome, recovered_ack_runs) =
            self.bump_revision_and_persist_locked_raw(inner)?;
        self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        Ok((revision, outcome))
    }

    /// Callers finish the body certificates belonging to their mutation first.
    /// Allocation and dispatch stay inside the same StateInner transaction.
    fn persist_committed_revision_locked_raw(
        &self,
        inner: &mut StateInner,
    ) -> Result<(u64, PersistDispatchOutcome, BTreeSet<String>)> {
        inner.revision = inner
            .revision
            .checked_add(1)
            .context("state revision space exhausted")?;
        let (outcome, recovered_ack_runs) = self
            .persist_internal_locked_with_outcome_raw(inner)
            .inspect_err(|e| {
                let retained = crate::prompt_queue::wait_delivery::producer_commit_failed(inner, e);
                self.publish_session_waits_for_sessions_locked(inner, retained);
            })?;
        inner.wait_rows.uncommitted.clear();
        Ok((inner.revision, outcome, recovered_ack_runs))
    }

    /// Returns a receiver on the test-only `state_events` broadcast channel
    /// (JSON-serialized metadata-first `StateResponse` snapshots), for tests
    /// that observe snapshots alone; `/api/events` reads `stream_events`.
    #[cfg(test)]
    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<String> {
        self.state_broadcast_senders.state_events.subscribe()
    }

    /// Returns a receiver on the test-only `delta_events` broadcast channel
    /// (JSON-serialized `DeltaEvent` payloads), for tests that observe deltas
    /// alone; `/api/events` reads `stream_events`.
    #[cfg(test)]
    pub(crate) fn subscribe_delta_events(&self) -> broadcast::Receiver<String> {
        self.state_broadcast_senders.delta_events.subscribe()
    }

    /// Returns a receiver on the `stream_events` broadcast channel: state
    /// snapshots and deltas together, in the order they were published. The
    /// `/api/events` stream reads this one, never the per-kind channels.
    pub(crate) fn subscribe_stream_events(&self) -> broadcast::Receiver<SseStreamEvent> {
        self.state_broadcast_senders.stream_events.subscribe()
    }

    /// Returns a receiver on the dedicated `native_stream_events` broadcast
    /// channel for `/api/events?nativeOnly=1` host-to-host peer sync.
    pub(crate) fn subscribe_native_stream_events(
        &self,
    ) -> broadcast::Receiver<NativeSseStreamEvent> {
        self.state_broadcast_senders
            .native_stream_events
            .subscribe()
    }

    /// Returns a receiver on the `file_events` broadcast channel
    /// (JSON-serialized `WorkspaceFileChangeEvent` batches). Fires
    /// independently of the revision counter — driven by the
    /// workspace file watcher in `workspace_watch/`.
    pub(crate) fn subscribe_file_events(&self) -> broadcast::Receiver<String> {
        self.file_events.subscribe()
    }

    /// Returns a fresh `tokio::sync::watch::Receiver` for the shutdown
    /// signal. Sticky: if `send(true)` already ran before this call, the
    /// returned receiver's `borrow_and_update()` immediately reads `true`,
    /// so SSE handlers accepted in the brief window between Ctrl+C and
    /// graceful-shutdown completion observe the signal regardless of
    /// timing. Used by `api/sse.rs::state_events` and the production
    /// graceful-shutdown plumbing in `main.rs::run_server`.
    pub(crate) fn subscribe_shutdown_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_signal_tx.subscribe()
    }

    /// Triggers graceful shutdown: SSE handlers that currently hold a
    /// receiver for this signal will exit their `tokio::select!` loops on
    /// the next iteration, and any handler started after this call will
    /// see the sticky `true` value during its initial `borrow_and_update()`
    /// pre-check. Idempotent — repeated calls just re-store `true`.
    ///
    /// `send_replace` rather than `send`: the latter returns an error and
    /// **does not update the value** when there are zero live receivers,
    /// which would defeat the sticky contract — a `trigger` call made
    /// before any SSE handler subscribes would silently fail and a later
    /// subscriber would see `false`. `send_replace` updates the value
    /// regardless of receiver count, which is the documented "sticky
    /// single-producer broadcast" pattern. See bugs.md "One-shot SSE
    /// shutdown notification can be missed before waiter registration".
    pub(crate) fn trigger_shutdown_signal(&self) {
        retire_capture_observation_workers(
            &self.capture_lifetime,
            &self.runtime_observation_lifetime,
            &self.federation_executor_wake_signal,
            &self.shutdown_signal_tx,
        );
        self.codex_account.cancel_on_shutdown();
    }

    pub(crate) fn host_is_shutting_down(&self) -> bool {
        *self.shutdown_signal_tx.borrow()
    }

    /// Enqueues the owned delta after its commit, before releasing the same
    /// state lock. The broadcaster serializes it off-lock in commit order.
    /// An incomplete body-sequence pair is normalized first, so the mailbox
    /// and the synchronous fallback carry the same event. The synchronous
    /// fallback exists for test states without a worker.
    pub(crate) fn publish_delta_locked(&self, inner: &StateInner, event: DeltaEvent) {
        let local_ui_only = delta_is_remote_proxy_local_ui_only(inner, &event);
        self.publish_delta_with_scope_locked(inner, event, local_ui_only, true);
    }

    /// Publishes a test-run tracking delta while deferring derived session-wait
    /// projection to the caller's batch pass under the same lock.
    pub(crate) fn publish_test_run_delta_deferring_waits_locked(
        &self,
        inner: &StateInner,
        event: DeltaEvent,
    ) {
        let local_ui_only = delta_is_remote_proxy_local_ui_only(inner, &event);
        self.publish_delta_with_scope_locked(inner, event, local_ui_only, false);
    }

    /// Publishes a delta exclusively to local UI subscribers (never forwarded
    /// to `nativeOnly=1` peers). Used when applying inbound remote-mirror
    /// `OrchestratorsUpdated` deltas so peer updates never echo back.
    pub(crate) fn publish_local_ui_delta_locked(&self, inner: &StateInner, event: DeltaEvent) {
        self.publish_delta_with_scope_locked(inner, event, true, true);
    }

    fn publish_delta_with_scope_locked(
        &self,
        inner: &StateInner,
        mut event: DeltaEvent,
        local_ui_only: bool,
        publish_test_run_waits: bool,
    ) {
        debug_assert_eq!(inner.revision, event.revision());
        #[cfg(test)]
        assert!(
            !self.inner.is_not_held_by_current_thread_for_test(),
            "delta enqueue requires the commit lock"
        );
        event.normalize_body_sequence_pair();
        if matches!(
            &event,
            DeltaEvent::TestRunChanged { .. } | DeltaEvent::TestRunRemoved { .. }
        ) {
            if inner.test_runs.transport_batch_pending {
                // The original lifecycle callback is still observable for
                // custody tests. It is not a public transport snapshot.
                #[cfg(test)]
                if let Ok(payload) = serde_json::to_string(&event) {
                    let _ = self.state_broadcast_senders.delta_events.send(payload);
                }
                return;
            }
            let source = self.test_run_history_projection_locked(inner);
            self.publish_test_run_invalidation_locked(
                inner,
                source,
                Some(event),
                publish_test_run_waits,
            );
            return;
        }
        let wait_trigger = if matches!(event, DeltaEvent::TestRunsInvalidated { .. }) {
            None
        } else {
            SessionWaitDeltaTrigger::from_event(&event)
        };
        self.emit_delta_event_locked(inner, event, local_ui_only);
        if let Some(trigger) = wait_trigger {
            self.publish_session_waits_for_trigger_locked(inner, trigger);
        }
    }

    pub(crate) fn emit_delta_event_locked(
        &self,
        inner: &StateInner,
        event: DeltaEvent,
        local_ui_only: bool,
    ) {
        debug_assert_eq!(inner.revision, event.revision());
        if let Some(mailbox) = &self.state_broadcast_mailbox {
            // Stopped can change only under this same StateInner mutex.
            if !mailbox.is_stopped() {
                if local_ui_only {
                    mailbox.publish_local_ui_delta(event);
                } else {
                    mailbox.publish_delta(event);
                }
                return;
            }
        }
        if local_ui_only {
            self.state_broadcast_senders
                .send_local_ui_delta_event(&event);
        } else {
            self.state_broadcast_senders.send_delta_event(&event);
        }
    }

    fn publish_test_run_invalidation_locked(
        &self,
        inner: &StateInner,
        source: Arc<TestRunHistoryProjection>,
        original: Option<DeltaEvent>,
        publish_waits: bool,
    ) {
        let target_run_id = match &original {
            Some(DeltaEvent::TestRunChanged { run, .. }) => Some(run.run_id.clone()),
            Some(DeltaEvent::TestRunRemoved { run_id, .. }) => Some(run_id.clone()),
            _ => None,
        };
        inner
            .test_runs
            .transport_version
            .store(source.version, Ordering::Relaxed);
        #[cfg(not(test))]
        drop(original);
        self.publish_delta_locked(
            inner,
            DeltaEvent::TestRunsInvalidated {
                revision: inner.revision,
                server_instance_id: self.server_instance_id.clone(),
                overview: TestRunOverviewSnapshot::captured(source.clone()),
                activity: TestRunActivitiesSnapshot {
                    source: Some(source),
                    wire: BTreeMap::new(),
                },
                #[cfg(test)]
                internal: original.map(Box::new),
            },
        );
        if !publish_waits {
            return;
        }
        if let Some(run_id) = target_run_id {
            // Unconfirmed (pending background fence or failed) observation
            // writes still emit TestRunChanged / TestRunsInvalidated for live
            // tracking visibility, while derived wait facts wait for the
            // accepted observation transition.
            if !crate::session_waits::observation_write_unconfirmed(inner, &run_id) {
                self.publish_session_waits_for_run_locked(inner, &run_id);
            }
        } else {
            self.publish_session_waits_for_test_run_wait_owners_locked(inner);
        }
    }

    /// Publishes a `SessionCreated` delta for the remote-proxy
    /// session-upsert paths iff the upsert actually changed the
    /// local record.
    ///
    /// `remote/create_proxies.rs` and `remote/codex_proxies.rs`
    /// both run the same locked commit/enqueue flow: call
    /// `ensure_remote_proxy_session_record`, observe a `changed`
    /// boolean, and emit a `SessionCreated` delta only when that
    /// boolean is true. Emitting the delta unconditionally would
    /// be protocol-smell — the client silently drops same-revision
    /// deltas via `decideDeltaRevisionAction`, but advertising a
    /// mutation that did not happen leaks a subtle drift risk when
    /// two remote-proxy call sites start to diverge (e.g., one
    /// adds a new delta variant and the other misses it).
    ///
    /// Routing both sites through this helper keeps the
    /// "announce only when the record actually changed"
    /// invariant in one place. Takes an already-projected summary so
    /// callers build `SessionCreated` metadata from `SessionRecord`
    /// instead of cloning a retained transcript-bearing `Session` and
    /// clearing its messages.
    ///
    /// Deliberately NOT used by
    /// `remote/delta_apply.rs::apply_remote_delta_event`. That path
    /// forwards an inbound `SessionCreated` delta from a remote
    /// TermAl where the revision bump has already happened on
    /// the source. The inbound side's
    /// `should_skip_remote_applied_delta_revision` guard already
    /// filters true revision duplicates; gating THAT site on
    /// local-record `changed` would silence legitimate re-
    /// broadcasts (e.g., a duplicate apply whose local mirror
    /// was already in sync) and break chained-remote topologies
    /// where downstream clients have not yet seen the delta via
    /// any other path. Different semantic layer, different gate.
    pub(crate) fn announce_remote_session_created_if_changed(
        &self,
        inner: &StateInner,
        changed: bool,
        revision: u64,
        session_id: &str,
        delta_session: Option<StateSessionSummary>,
    ) {
        if !changed {
            return;
        }
        let delta_session =
            delta_session.expect("changed remote session creation must include a delta summary");
        self.publish_delta_locked(
            &inner,
            DeltaEvent::SessionCreated {
                revision,
                session_id: session_id.to_owned(),
                session: delta_session,
            },
        );
    }

    /// Broadcasts a batch of file-change events on the `file_events`
    /// channel and also records them against the currently active
    /// turn (if any) via [`Self::record_active_turn_file_changes`].
    /// Called from the workspace file watcher thread.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn publish_workspace_files_changed(&self, changes: Vec<WorkspaceFileChangeEvent>) {
        if changes.is_empty() {
            return;
        }

        let (changes, summary) = bound_workspace_publication(changes);
        let event = WorkspaceFilesChangedEvent {
            revision: self.file_events_revision.fetch_add(1, Ordering::Relaxed) + 1,
            changes,
            summary,
        };
        match encode_sse_json("workspaceFilesChanged", &event) {
            Ok(payload) => {
                let _ = self.file_events.send(payload);
            }
            Err(error) => {
                observe_output_limit("sse_workspace", &error, Some(event.revision));
                // Exact paths were lost. Preserve the existing covering
                // invalidation instead of pretending the workspace is quiet.
                match encode_sse_json(
                    "workspaceFilesChanged",
                    &workspace_files_covering_invalidation(event.revision),
                ) {
                    Ok(payload) => {
                        let _ = self.file_events.send(payload);
                    }
                    Err(_) => {
                        let _ = self
                            .state_broadcast_senders
                            .stream_events
                            .send(SseStreamEvent::Lagged);
                    }
                }
            }
        }
    }

    /// Attaches the given file-change events to any active turn in
    /// the session whose workdir scope overlaps the changed paths.
    /// This is how the "files changed during this turn" UI widget
    /// gets its data — the events are stored on the active
    /// `TurnRecord` and replayed as part of the final turn summary.
    pub(crate) fn record_active_turn_file_changes(&self, changes: &[WorkspaceFileChangeEvent]) {
        self.record_file_change_captures(changes);
    }

    /// Captures an immutable metadata cut at this commit's actual revision
    /// after updating the published wait-view table for active owners.
    /// Unchanged session projections are shared; DTO cloning is worker-owned.
    pub(crate) fn publish_state_locked(&self, inner: &StateInner) {
        self.publish_session_waits_for_active_owners_locked(inner);
        self.publish_state_cut_locked(inner);
    }

    /// Captures an immutable metadata cut using the already-published session
    /// wait-view table without recomputing against uncommitted producer state
    /// or advancing `session_waits_seq`. Used by read-only SSE cut requests.
    /// When the broadcaster mailbox is absent or stopped, skips snapshot
    /// projection completely if no SSE state subscriber is attached.
    pub(crate) fn publish_state_cut_locked(&self, inner: &StateInner) {
        if let Some(mailbox) = &self.state_broadcast_mailbox {
            if !mailbox.is_stopped() {
                mailbox.publish_snapshot_work(StateBroadcastWork::ImmutableSnapshot(
                    self.immutable_state_snapshot_locked(inner),
                ));
                return;
            }
        }
        if !self.state_broadcast_senders.has_state_subscribers(false) {
            return;
        }
        let snapshot = self.snapshot_from_inner(inner);
        self.publish_snapshot_locked(inner, snapshot);
    }

    /// Captures an immutable metadata cut for local UI subscribers only (no
    /// `nativeOnly=1` peer snapshot emission unless coalesced with an already
    /// pending native-relevant snapshot). When the broadcaster mailbox is
    /// absent or stopped, skips snapshot projection completely if no UI SSE
    /// state subscriber is attached.
    pub(crate) fn publish_local_ui_state_locked(&self, inner: &StateInner) {
        if let Some(mailbox) = &self.state_broadcast_mailbox {
            if !mailbox.is_stopped() {
                mailbox.publish_snapshot_work(StateBroadcastWork::LocalUiImmutableSnapshot(
                    self.immutable_state_snapshot_locked(inner),
                ));
                return;
            }
        }
        if !self.state_broadcast_senders.has_state_subscribers(true) {
            return;
        }
        let snapshot = self.snapshot_from_inner(inner);
        self.publish_local_ui_snapshot_locked(inner, snapshot);
    }

    fn publish_local_ui_snapshot_locked(&self, inner: &StateInner, snapshot: StateResponse) {
        debug_assert_eq!(inner.revision, snapshot.revision);
        #[cfg(test)]
        assert!(
            !self.inner.is_not_held_by_current_thread_for_test(),
            "snapshot enqueue requires the commit lock"
        );
        if let Some(mailbox) = &self.state_broadcast_mailbox {
            if !mailbox.is_stopped() {
                mailbox.publish_local_ui_snapshot(snapshot);
                return;
            }
        }

        forward_state_broadcast_work(
            StateBroadcastWork::LocalUiSnapshot(snapshot),
            &self.state_broadcast_senders,
        );
    }

    /// Publishes a pre-built snapshot as an SSE state event.
    ///
    /// Sends the owned snapshot to the background broadcaster mailbox, whose
    /// thread serializes to JSON and forwards to the broadcast channels off the
    /// critical path. The mailbox coalesces consecutive snapshots, preserves
    /// retained snapshot-before-delta order, and drops oldest pending work on
    /// overflow instead of blocking a producer under the state mutex. Falls
    /// back to synchronous serialize + broadcast if no mailbox exists (test
    /// builds that construct `AppState` manually without a broadcaster thread).
    fn publish_snapshot_locked(&self, inner: &StateInner, snapshot: StateResponse) {
        debug_assert_eq!(inner.revision, snapshot.revision);
        #[cfg(test)]
        assert!(
            !self.inner.is_not_held_by_current_thread_for_test(),
            "snapshot enqueue requires the commit lock"
        );
        if let Some(mailbox) = &self.state_broadcast_mailbox {
            if !mailbox.is_stopped() {
                mailbox.publish_snapshot(snapshot);
                return;
            }
        }

        forward_state_broadcast_work(
            StateBroadcastWork::Snapshot(snapshot),
            &self.state_broadcast_senders,
        );
    }
}
