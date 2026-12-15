// Remote state synchronization — applies inbound remote snapshots + delta
// events from a proxied backend into the local state, performing ID
// localization so remote `project_id` / `session_id` / orchestrator ids get
// remapped to their local proxy equivalents.
//
// Covers: snapshot sync (`sync_remote_state_inner`,
// `apply_remote_state_if_newer_locked`), per-session proxy record upsert
// (`apply_remote_session_summary_to_record`,
// `upsert_remote_proxy_session_summary_record` for broad metadata snapshots;
// the full-session variants remain on targeted hydration paths), remote→local
// ID localization (`localize_remote_session_summary`, `localize_remote_session`,
// `remote_project_id_map`,
// `local_project_id_for_remote_project`, `local_session_id_for_remote_session`),
// orchestrator mirroring (`localize_remote_orchestrator_instance`,
// `ensure_remote_orchestrator_instance`, `sync_remote_orchestrators_inner`),
// and the event-stream fan-out (`process_remote_event_stream`,
// `dispatch_remote_event`, `resync_remote_state_snapshot_with_authority`).
//
// Extracted from remote.rs into its own module so remote.rs
// stays focused on SSH + HTTP transport and terminal stream forwarding.

use crate::MessageSequence;
use crate::SessionSequence;
use crate::claude::ClaudeOutstandingWork;
use crate::coordination::instructions::SessionRoleNoticeState;
use crate::engram::host_adapter::EngramSessionState;
use crate::engram::turn_checks::{
    EngramDeferredRemoteWriterMark, EngramRemoteWriterWorkdirs, EngramWriterAct,
    capture_engram_remote_writer_mark, engram_has_open_writer_checks, engram_writer_status_in_turn,
    mark_engram_remote_writer, note_engram_remote_writer_resolution, same_writer_process,
};
use crate::federation::mailbox::new_federation_native_creation_id;
use crate::mailboxes::MailboxContinuationCoverage;
use crate::messages::{
    build_message_positions, normalize_prompt_history, prompt_history_from_messages,
    session_message_count,
};
use crate::orchestrators::{OrchestratorInstance, OrchestratorSessionInstance, PendingTransition};
use crate::persist::PersistedSessionRecord;
use crate::project_environment::AppliedProjectEnvironment;
use crate::prompt_queue::ProviderHandoffObservations;
use crate::remote::authority::{
    REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST, remote_authority_apply_error,
};
use crate::remote::ids::LocalProjectId;
use crate::remote::ids::LocalSessionId;
use crate::remote::ids::RemoteProjectId;
use crate::remote::ids::RemoteSessionId;
use crate::remote::{
    REMOTE_STREAM_LIVE, REMOTE_STREAM_OUTPUT_LIMIT, REMOTE_STREAM_PENDING, RemoteConnection,
    RemoteRegistry,
};
use crate::session::{
    SessionBodySequence, SessionRuntime, clear_all_pending_requests, normalize_body_sequence_pair,
    normalize_conversation_marker_color, sync_codex_thread_state,
};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::turns::{
    RemoteConfig, RemoteTransport, default_codex_approval_policy, default_codex_reasoning_effort,
    default_codex_sandbox_mode,
};
use crate::wire::{
    ApiError, ConversationMarker, DeltaEvent, RemoteTransportStatus, Session, StateResponse,
    StateSessionSummary,
};
use anyhow::{Context, Result, anyhow};
use reqwest::Method;
use reqwest::blocking::Response as BlockingHttpResponse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use uuid::Uuid;

pub(crate) mod summary_compat;

/// Returns the originating remote revision for a delta event.
pub(crate) fn delta_event_revision(event: &DeltaEvent) -> u64 {
    match event {
        DeltaEvent::SessionCreated { revision, .. }
        | DeltaEvent::MessageCreated { revision, .. }
        | DeltaEvent::MessageUpdated { revision, .. }
        | DeltaEvent::TextDelta { revision, .. }
        | DeltaEvent::TextReplace { revision, .. }
        | DeltaEvent::CommandUpdate { revision, .. }
        | DeltaEvent::ParallelAgentsUpdate { revision, .. }
        | DeltaEvent::ConversationMarkerCreated { revision, .. }
        | DeltaEvent::ConversationMarkerUpdated { revision, .. }
        | DeltaEvent::ConversationMarkerDeleted { revision, .. }
        | DeltaEvent::CodexUpdated { revision, .. }
        | DeltaEvent::OrchestratorsUpdated { revision, .. }
        | DeltaEvent::DelegationCreated { revision, .. }
        | DeltaEvent::DelegationWaitCreated { revision, .. }
        | DeltaEvent::DelegationWaitConsumed { revision, .. }
        | DeltaEvent::DelegationWaitResumeDispatchFailed { revision, .. }
        | DeltaEvent::DelegationUpdated { revision, .. }
        | DeltaEvent::DelegationCompleted { revision, .. }
        | DeltaEvent::DelegationFailed { revision, .. }
        | DeltaEvent::DelegationCanceled { revision, .. }
        | DeltaEvent::TestRunChanged { revision, .. }
        | DeltaEvent::TestRunRemoved { revision, .. }
        | DeltaEvent::TestRunsInvalidated { revision, .. }
        | DeltaEvent::TestRunCardUpdated { revision, .. }
        | DeltaEvent::TestRunWaitCreated { revision, .. }
        | DeltaEvent::TestRunWaitConsumed { revision, .. }
        | DeltaEvent::TestRunWaitResumeDispatchFailed { revision, .. } => *revision,
    }
}

pub(crate) fn remote_delta_session_transcript_metadata(
    event: &DeltaEvent,
) -> Option<(&str, u32, Option<u64>)> {
    match event {
        DeltaEvent::MessageCreated {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::MessageUpdated {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::TextDelta {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::TextReplace {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::CommandUpdate {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::ParallelAgentsUpdate {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        }
        | DeltaEvent::TestRunCardUpdated {
            session_id,
            message_count,
            session_mutation_stamp,
            ..
        } => Some((session_id.as_str(), *message_count, *session_mutation_stamp)),
        _ => None,
    }
}

pub(crate) struct RemoteSyncRollback {
    pub(crate) next_session_number: usize,
    pub(crate) sessions: SessionSequence,
    pub(crate) orchestrator_instances: Vec<OrchestratorInstance>,
    pub(crate) removed_session_ids: Vec<String>,
}

impl RemoteSyncRollback {
    pub(crate) fn capture(inner: &StateInner) -> Self {
        Self {
            next_session_number: inner.next_session_number,
            sessions: inner.sessions.clone(),
            orchestrator_instances: inner.orchestrator_instances.clone(),
            removed_session_ids: inner.removed_session_ids.clone(),
        }
    }

    pub(crate) fn restore(self, inner: &mut StateInner) {
        inner.next_session_number = self.next_session_number;
        inner.sessions = self.sessions;
        inner.orchestrator_instances = self.orchestrator_instances.into();
        inner.removed_session_ids = self.removed_session_ids;
    }
}

/// Folds an inbound remote `StateResponse` into local state.
///
/// This is the single under-lock entry point for snapshot-shaped
/// updates from a remote backend. It runs two kinds of sync depending
/// on `focus_remote_session_id`:
///
/// - **Broad snapshot sync** (`focus = None`): the remote's entire
///   state replaces the mirrored projection for this remote id. The
///   function first captures a rollback shape of sessions,
///   orchestrators, session numbering, and queued session-delete
///   tombstones so a mid-apply failure can restore the pre-sync view;
///   builds a read-only remote→local project id lookup map (it does
///   NOT mutate `inner.projects` — project rows are managed by the
///   project-create/delete API paths); runs `retain_sessions` to
///   drop local proxies not in the snapshot and tombstone them via
///   `record_removed_session`; applies the summary of every remaining
///   remote session with `apply_remote_session_summary_to_record`,
///   stamping only those it changed (see "Mutation stamps"); then syncs every remote
///   orchestrator instance via `sync_remote_orchestrators_inner`,
///   each id translated from remote to local proxy ids. A failure
///   inside orchestrator sync triggers `rollback.restore(inner)`
///   so partial writes do not ship.
/// - **Focused sync** (`focus = Some(remote_session_id)`): only the
///   single session is updated. No `retain_sessions` (other local
///   sessions for this remote stay as-is even if they were dropped
///   from this response). Rollback is still captured — AFTER the
///   session update but BEFORE the orchestrator sync — so a
///   per-session 404-retry path can roll back its own apply if the
///   orchestrator sync fails.
///
/// **Revision gate.** This function does not check revisions itself;
/// callers should first test via
/// `StateInner::should_skip_remote_applied_revision`
/// (see [`apply_remote_state_if_newer_locked`]) so stale responses
/// from out-of-order delivery don't clobber a newer mirrored state.
/// The one exception is the focused path where the caller has
/// already chosen to force an apply (e.g. after a 404 from a
/// targeted fetch).
///
/// **ID localization.** Every `remote_*_id` on the wire is remapped
/// to the local proxy id via `remote_project_id_map` / `localize_*`
/// before it lands on any `SessionRecord`, `OrchestratorInstance`,
/// or `Project`, so downstream code never has to disambiguate "whose
/// id is this".
///
/// **Mutation stamps.** Every mirrored session takes the remote summary,
/// but only one whose `RemoteProxyChangeView` differs before and after is
/// stamped, through `stamp_session_at_index`, so the delta-persist path and
/// the broadcast cache pick up real changes while an unchanged snapshot
/// stamps nothing. A broad snapshot carries every mirrored session; stamping
/// unchanged ones would rewrite all of them on the next persist tick.
///
/// **Called from:** the SSE bridge (`process_remote_event_stream`),
/// the periodic resync path (`resync_remote_state_snapshot_with_authority`), the
/// remote-proxy session-creation helpers in
/// `create_proxies.rs`, and
/// `sync_remote_state_for_target` in `routes.rs`.
///
/// Control flow with rollback:
///
/// ```mermaid
/// flowchart TD
///   Start([sync_remote_state_inner]) --> Focus{focus_remote_session_id?}
///   Focus -- None --> PreCapture[RemoteSyncRollback::capture<br/>sessions + orchestrators +<br/>next_session_number + removed_session_ids<br/>BEFORE retain_sessions writes tombstones]
///   Focus -- Some --> BuildMap
///   PreCapture --> BuildMap[build remote→local project id map<br/>read-only scan of inner.projects]
///   BuildMap --> BroadRetain{broad-sync?}
///   BroadRetain -- yes --> Retain[retain_sessions: drop local proxies<br/>not in snapshot, queue tombstones]
///   BroadRetain -- no --> SessionUpdates[two-phase session updates:<br/>collect indexes, then<br/>apply_remote_session_summary_to_record,<br/>stamp only if RemoteProxyChangeView differs]
///   Retain --> SessionUpdates
///   SessionUpdates --> FocusedCapture{focused path?}
///   FocusedCapture -- yes --> PostCapture[RemoteSyncRollback::capture<br/>AFTER session updates]
///   FocusedCapture -- no --> OrchestratorSync
///   PostCapture --> OrchestratorSync[sync_remote_orchestrators_inner]
///   OrchestratorSync --> OrchestratorResult{localization failure?}
///   OrchestratorResult -- yes --> Restore[rollback.restore:<br/>restore captured fields]
///   OrchestratorResult -- no --> End
///   Restore --> End([return])
/// ```
///
/// The project-id map build is intentionally read-only — this
/// function does NOT upsert `inner.projects`; see the "Mutation
/// contract" comment in the function body for the exact set of
/// mutated fields. `note_remote_applied_revision` is the caller's
/// job (the revision gate lives in
/// [`apply_remote_state_if_newer_locked`]).
fn sync_remote_state_inner(
    inner: &mut StateInner,
    remote_id: &str,
    remote_state: &StateResponse,
    focus_remote_session_id: Option<&str>,
    writer_workdirs: &EngramRemoteWriterWorkdirs,
) -> RemoteSnapshotApplyOutcome {
    let writer_process = writer_workdirs.writer_process.as_ref();
    // Mutation contract — this function mutates only these fields of
    // `StateInner`: `sessions` (via retain_sessions /
    // upsert_remote_proxy_session_summary_record / the summary apply),
    // `orchestrator_instances` (via localize_remote_orchestrator_instance),
    // `next_session_number` (via push_session), `removed_session_ids` (via
    // retain_sessions → record_removed_session), and `last_mutation_stamp`
    // (side-effect of stamp_session_at_index / push_session). If a future
    // change adds mutation of any other `StateInner` field here (e.g.
    // `projects`, `remote_applied_revisions`), extend `RemoteSyncRollback`
    // to capture that field too or the rollback below will silently
    // restore a partial view.
    //
    // Broad-sync path captures rollback BEFORE `retain_sessions` runs so
    // the tombstones it queues can be unwound on failure.
    let pre_retain_rollback_state = focus_remote_session_id
        .is_none()
        .then(|| RemoteSyncRollback::capture(inner));

    // Inline-build the remote→local project id map with the typed
    // keys/values so it plugs into `localize_remote_*` helpers
    // without a conversion step. Kept inline (rather than reusing
    // `remote_project_id_map`) because this hot-path sync runs under
    // the state mutex and already has `&inner.projects` in scope.
    let mut local_project_ids_by_remote_project_id: HashMap<RemoteProjectId, LocalProjectId> =
        HashMap::new();
    for project in &inner.projects {
        if project.remote_id == remote_id {
            if let Some(remote_project_id) = project.remote_project_id.as_deref() {
                local_project_ids_by_remote_project_id.insert(
                    RemoteProjectId::from(remote_project_id),
                    LocalProjectId::from(project.id.as_str()),
                );
            }
        }
    }

    let mut mutated = false;
    if focus_remote_session_id.is_none() {
        let sessions_before_retain = inner.sessions.len();
        let live_remote_session_ids = remote_state
            .sessions
            .iter()
            .filter(|session| session.remote_id.is_none())
            .map(|session| session.id.as_str())
            .collect::<HashSet<_>>();
        inner.retain_sessions(|record| {
            if record.remote_id.as_deref() != Some(remote_id) {
                return true;
            }
            let Some(remote_session_id) = record.remote_session_id.as_deref() else {
                return true;
            };
            live_remote_session_ids.contains(remote_session_id)
        });
        if inner.sessions.len() != sessions_before_retain {
            mutated = true;
        }
    }

    // Broad `/api/state` and SSE `state` payloads are metadata only by type;
    // transcript materialization is exclusively owned by bounded session-tail
    // and history routes. Only sessions natively owned by the peer
    // (`remote_id.is_none()`) are mirrored.
    let remote_sessions_by_id = remote_state
        .sessions
        .iter()
        .filter(|session| session.remote_id.is_none())
        .map(|session| (session.id.as_str(), session))
        .collect::<HashMap<_, _>>();

    // Two-phase update: first scan immutably to collect `(index,
    // remote_session_id, local_project_id)` tuples, then apply each summary
    // and stamp the record only if it changed. The record is reached through
    // `inner.sessions` directly, not a stamping accessor, so the stamp below
    // is the only one; omitting it for a real change would drop that update
    // from the SQLite delta persist and leave the broadcast cache stale.
    let updates: Vec<(usize, String, Option<LocalProjectId>)> = inner
        .sessions
        .iter()
        .enumerate()
        .filter_map(|(idx, record)| {
            if record.remote_id.as_deref() != Some(remote_id) {
                return None;
            }
            let remote_session_id = record.remote_session_id.as_deref()?;
            if focus_remote_session_id.is_some_and(|focus| focus != remote_session_id) {
                return None;
            }
            let remote_session = remote_sessions_by_id.get(remote_session_id)?;
            let local_project_id = remote_session
                .project_id
                .as_deref()
                .and_then(|remote_project_id| {
                    local_project_ids_by_remote_project_id
                        .get(remote_project_id)
                        .cloned()
                })
                .or_else(|| {
                    record
                        .session
                        .project_id
                        .as_deref()
                        .map(LocalProjectId::from)
                });
            Some((idx, remote_session_id.to_string(), local_project_id))
        })
        .collect();

    for (idx, remote_session_id, local_project_id) in updates {
        let Some(remote_session) = remote_sessions_by_id.get(remote_session_id.as_str()) else {
            continue;
        };
        // A focused tail can apply a newer cut before the broad snapshot
        // watermark catches up. Keep the newer per-session classification,
        // workdir, and transcript sequence/messages on an older broad cut.
        let preserve_newer_tail = inner
            .remote_session_transcript_applied_revision(remote_id, &remote_session_id)
            .is_some_and(|revision| revision > remote_state.revision);
        // The mirror always takes the remote summary. It is stamped only
        // when something a stamp consumer observes changed: a broad snapshot
        // carries every mirrored session, so stamping unchanged ones would
        // send them all to the next persist delta, each rewritten in full
        // when it has no transcript baseline. Contract: any state a stamp
        // consumer reads that none of `RemoteProxyChangeView`'s views covers
        // must be added to that view, or its change goes unstamped.
        let Some(record) = inner.sessions.get_mut(idx) else {
            continue;
        };
        let before = RemoteProxyChangeView::capture(record);
        let previous_classification = record.session.mirrored_delegation_child;
        let previous_workdir = record.session.workdir.clone();
        let previous_tail_state = preserve_newer_tail.then(|| {
            (
                record.session.status,
                record.session.messages.clone(),
                record.message_start_index,
                record.session.message_count,
                record.session.messages_loaded,
                record.session.session_mutation_stamp,
                record.session.body_seq,
                record.session.body_seq_epoch.clone(),
                record.body_sequence.remote_applied,
                record.body_sequence.remote_epoch.clone(),
                record.engram.remote_writer_process.clone(),
                record.engram.workdir_worktree.clone(),
            )
        });
        let workdir_changed = previous_workdir != remote_session.workdir;
        apply_remote_session_summary_to_record(
            record,
            remote_id,
            local_project_id.map(LocalProjectId::into_inner),
            remote_session,
        );
        if let Some((
            status,
            messages,
            message_start_index,
            message_count,
            messages_loaded,
            session_mutation_stamp,
            body_seq,
            body_seq_epoch,
            remote_applied,
            remote_epoch,
            remote_writer_process,
            previous_workdir_worktree,
        )) = previous_tail_state
        {
            record.session.mirrored_delegation_child = previous_classification;
            record.session.workdir = previous_workdir;
            record.session.status = status;
            record.session.messages = messages;
            record.message_start_index = message_start_index;
            record.session.message_count = message_count;
            record.session.messages_loaded = messages_loaded;
            record.session.session_mutation_stamp = session_mutation_stamp;
            record.session.body_seq = body_seq;
            record.session.body_seq_epoch = body_seq_epoch;
            record.body_sequence.remote_applied = remote_applied;
            record.body_sequence.remote_epoch = remote_epoch;
            record.message_positions = build_message_positions(&record.session.messages);
            record.engram.remote_writer_process = remote_writer_process;
            record.engram.workdir_worktree = previous_workdir_worktree;
            if same_writer_process(record.engram.remote_writer_process.as_ref(), writer_process) {
                note_engram_remote_writer_resolution(record, writer_process, writer_workdirs);
            }
        } else {
            record
                .engram
                .note_remote_workdir_cut(remote_state.revision, workdir_changed);
            note_engram_remote_writer_resolution(record, writer_process, writer_workdirs);
        }
        if before.differs_from(&RemoteProxyChangeView::capture(record)) {
            inner.stamp_session_at_index(idx);
            mutated = true;
        }
    }

    let rollback_state = if focus_remote_session_id.is_some() {
        Some(RemoteSyncRollback::capture(inner))
    } else {
        pre_retain_rollback_state
    };

    if focus_remote_session_id.is_none() {
        let confirmed_native = remote_state
            .sessions
            .iter()
            .filter(|session| session.remote_id.is_none())
            .map(|session| session.id.clone())
            .collect::<HashSet<_>>();
        let ignored_non_native = remote_state
            .sessions
            .iter()
            .filter(|session| session.remote_id.is_some())
            .map(|session| session.id.clone())
            .collect::<HashSet<_>>();
        inner.replace_remote_session_ownership_observations(
            remote_id,
            confirmed_native,
            ignored_non_native,
        );
    }

    let before_orchestrator_sessions = inner.sessions.len();
    match sync_remote_orchestrators_inner(
        inner,
        remote_id,
        &remote_state.orchestrators,
        &local_project_ids_by_remote_project_id,
        Some(&remote_sessions_by_id),
    ) {
        Ok(orchestrators_mutated) => {
            for index in before_orchestrator_sessions..inner.sessions.len() {
                let record = &mut inner.sessions[index];
                if record.remote_id.as_deref() == Some(remote_id) {
                    note_engram_remote_writer_resolution(record, writer_process, writer_workdirs);
                }
            }
            mutated |= orchestrators_mutated;
            if mutated {
                RemoteSnapshotApplyOutcome::AppliedChanged
            } else {
                RemoteSnapshotApplyOutcome::AppliedUnchanged
            }
        }
        Err(err) => {
            if let Some(rollback_state) = rollback_state {
                rollback_state.restore(inner);
            }
            eprintln!(
                "remote state warning> failed to sync remote orchestrators for `{remote_id}` at revision {}: {err:#}",
                remote_state.revision
            );
            if focus_remote_session_id.is_some() {
                if mutated {
                    RemoteSnapshotApplyOutcome::AppliedChanged
                } else {
                    RemoteSnapshotApplyOutcome::AppliedUnchanged
                }
            } else {
                RemoteSnapshotApplyOutcome::RolledBack
            }
        }
    }
}

/// What a consumer of a mirrored proxy's mutation stamp can observe, so a
/// broad remote snapshot stamps only the proxies it actually changed:
/// - the broadcast summary, which the SSE state cache reuses while the stamp
///   is unchanged;
/// - the full live activity: persistence drops it, and the summary carries
///   only a whitespace-normalized, truncated form of it, while the full
///   session response exports it beside the stamp;
/// - the record persistence writes, without its transcript;
/// - the transcript identity, which decides whether the cached transcript
///   suffix is kept.
///
/// The summary, live activity and persisted record are compared serialized,
/// so a field added to any of them is covered without a list kept here. Only
/// the stamp itself (the summary's `session_mutation_stamp`) and the
/// per-write `source_stamp` are left out. A view that cannot be serialized
/// counts as changed.
struct RemoteProxyChangeView {
    summary: Option<Vec<u8>>,
    live_activity: Option<Vec<u8>>,
    persisted: Option<Vec<u8>>,
    transcript: RemoteProxyTranscriptIdentity,
}

#[derive(PartialEq)]
struct RemoteProxyTranscriptIdentity {
    message_start_index: usize,
    retained_messages: usize,
    message_count: u32,
    remote_mutation_stamp: Option<u64>,
    body_seq: Option<u64>,
    body_seq_epoch: Option<String>,
    remote_applied: Option<u64>,
    remote_epoch: Option<String>,
}

impl RemoteProxyChangeView {
    fn capture(record: &SessionRecord) -> Self {
        // A proxy is never a local session, so the summary does not depend on
        // the local instance id.
        let mut summary = AppState::wire_session_summary_from_record("", record);
        summary.session_mutation_stamp = None;
        let mut persisted = PersistedSessionRecord::from_record(record).clone_without_messages();
        persisted.source_stamp = None;
        Self {
            summary: serde_json::to_vec(&summary).ok(),
            live_activity: serde_json::to_vec(&record.session.live_activity).ok(),
            persisted: serde_json::to_vec(&persisted).ok(),
            transcript: RemoteProxyTranscriptIdentity {
                message_start_index: record.message_start_index,
                retained_messages: record.session.messages.len(),
                message_count: record.session.message_count,
                remote_mutation_stamp: record.session.session_mutation_stamp,
                body_seq: record.session.body_seq,
                body_seq_epoch: record.session.body_seq_epoch.clone(),
                remote_applied: record.body_sequence.remote_applied,
                remote_epoch: record.body_sequence.remote_epoch.clone(),
            },
        }
    }

    fn differs_from(&self, after: &Self) -> bool {
        let serialized = [
            &self.summary,
            &after.summary,
            &self.live_activity,
            &after.live_activity,
            &self.persisted,
            &after.persisted,
        ];
        if serialized.iter().any(|view| view.is_none()) {
            return true;
        }
        self.summary != after.summary
            || self.live_activity != after.live_activity
            || self.persisted != after.persisted
            || self.transcript != after.transcript
    }
}

/// Revision-gated wrapper around [`sync_remote_state_inner`]. Returns
/// `true` if the snapshot was applied, `false` if skipped as stale.
///
/// Checks the stored state-snapshot watermark for the remote via
/// `StateInner::should_skip_remote_applied_snapshot_revision`. Remote events
/// can arrive out of order (especially after a reconnect where the
/// full snapshot races the buffered event stream), so stale snapshots
/// are dropped. Same-revision snapshots are still accepted after ordinary
/// deltas so fallback repair can materialize the rest of that revision.
/// Broad-snapshot callers should always use this; focused
/// per-session applies from the forced-resync path
/// (`resync_remote_state_snapshot_with_authority` → 404 retry) bypass the gate and
/// call `sync_remote_state_inner` directly. The remote SSE bridge uses
/// `RemoteSnapshotApplyMode::ForceAfterLaggedEvent` only for the state frame
/// immediately following a remote `lagged` marker, matching the browser-side
/// recovery contract.
#[derive(Clone, Copy)]
pub(crate) enum RemoteSnapshotApplyMode {
    GateBySnapshotRevision,
    ForceAfterLaggedEvent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemoteSnapshotApplyOutcome {
    AppliedChanged,
    AppliedUnchanged,
    SkippedStale,
    RolledBack,
}

impl RemoteSnapshotApplyOutcome {
    pub(crate) fn is_applied(self) -> bool {
        matches!(self, Self::AppliedChanged | Self::AppliedUnchanged)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn remote_session_indices_for_remote<'a>(
    inner: &'a StateInner,
    remote_id: &str,
) -> HashMap<&'a str, usize> {
    let mut indices = HashMap::new();
    for (index, record) in inner.sessions.iter().enumerate() {
        #[cfg(test)]
        TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS.with(|count| count.set(count.get() + 1));
        if record.remote_id.as_deref() == Some(remote_id)
            && let Some(remote_session_id) = record.remote_session_id.as_deref()
        {
            indices.entry(remote_session_id).or_insert(index);
        }
    }
    indices
}

struct RemoteSnapshotWriterPlan<'a> {
    new_writers: Vec<(
        &'a StateSessionSummary,
        Option<usize>,
        EngramWriterAct<'static>,
    )>,
    removed_writer_indices: Vec<usize>,
}

fn remote_snapshot_writer_plan<'a>(
    inner: &mut StateInner,
    remote_id: &str,
    remote_state: &'a StateResponse,
    focus: Option<&str>,
) -> RemoteSnapshotWriterPlan<'a> {
    if !engram_has_open_writer_checks(inner)
        || (focus.is_some() && remote_state.sessions.is_empty())
    {
        return RemoteSnapshotWriterPlan {
            new_writers: Vec::new(),
            removed_writer_indices: Vec::new(),
        };
    }
    let remote_indices = remote_session_indices_for_remote(inner, remote_id);
    let mut live_remote_session_ids = focus
        .is_none()
        .then(|| HashSet::with_capacity(remote_state.sessions.len()));
    let new_writers = remote_state
        .sessions
        .iter()
        .filter_map(|session| {
            if session.remote_id.is_some() {
                return None;
            }
            if let Some(live) = live_remote_session_ids.as_mut() {
                live.insert(session.id.as_str());
            }
            if focus.is_some_and(|id| id != session.id) {
                return None;
            }
            if inner
                .remote_session_transcript_applied_revision(remote_id, &session.id)
                .is_some_and(|revision| revision > remote_state.revision)
            {
                return None;
            }
            let prior_index = remote_indices.get(session.id.as_str()).copied();
            let prior = prior_index.map(|index| &inner.sessions[index]);
            let body_seq_advanced = prior.is_some_and(|record| {
                let prior_seq = record
                    .body_sequence
                    .remote_applied
                    .or(record.session.body_seq);
                let prior_epoch = record
                    .body_sequence
                    .remote_epoch
                    .as_deref()
                    .or(record.session.body_seq_epoch.as_deref());
                match (
                    prior_seq,
                    prior_epoch,
                    session.body_seq,
                    session.body_seq_epoch.as_deref(),
                ) {
                    (Some(prev), Some(prev_epoch), Some(next), Some(next_epoch)) => {
                        prev_epoch == next_epoch && next > prev
                    }
                    _ => false,
                }
            });
            let act = if prior.is_some_and(|record| {
                session.message_count > session_message_count(record) || body_seq_advanced
            }) {
                // Once the summary is applied, a tail can no longer tell
                // these new or updated slots from old history using metadata alone.
                EngramWriterAct::RemoteTranscriptAdvance
            } else if engram_writer_status_in_turn(session.status)
                && prior.is_none_or(|record| {
                    !engram_writer_status_in_turn(record.session.status)
                        || record.session.workdir != session.workdir
                })
            {
                EngramWriterAct::Presence
            } else {
                return None;
            };
            Some((session, prior_index, act))
        })
        .collect();
    let removed_writer_indices = match live_remote_session_ids {
        Some(live) => remote_indices
            .into_iter()
            .filter_map(|(remote_session_id, index)| {
                (!live.contains(remote_session_id)).then_some(index)
            })
            .collect(),
        None => Vec::new(),
    };
    RemoteSnapshotWriterPlan {
        new_writers,
        removed_writer_indices,
    }
}

impl AppState {
    pub(crate) fn prepare_engram_remote_snapshot_writers(
        &self,
        remote_id: &str,
        remote_state: &StateResponse,
        focus: Option<&str>,
        writer_process: Option<&Arc<()>>,
    ) -> EngramRemoteWriterWorkdirs {
        let paths = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            self.collect_engram_remote_snapshot_writer_paths_locked(
                &mut inner,
                remote_id,
                remote_state,
                focus,
            )
        };
        self.resolve_engram_remote_writer_workdirs(remote_id, paths, writer_process)
    }

    pub(crate) fn prepare_engram_remote_kill_writers(
        &self,
        remote_id: &str,
        local_session_id: &str,
        remote_session_id: &str,
        remote_state: &StateResponse,
        writer_process: Option<&Arc<()>>,
    ) -> EngramRemoteWriterWorkdirs {
        let paths = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let mut paths = self.collect_engram_remote_snapshot_writer_paths_locked(
                &mut inner,
                remote_id,
                remote_state,
                Some(remote_session_id),
            );
            if engram_has_open_writer_checks(&mut inner)
                && let Some(index) = inner.find_session_index(local_session_id)
            {
                paths.push(inner.sessions[index].session.workdir.clone());
            }
            paths
        };
        self.resolve_engram_remote_writer_workdirs(remote_id, paths, writer_process)
    }

    fn collect_engram_remote_snapshot_writer_paths_locked(
        &self,
        inner: &mut StateInner,
        remote_id: &str,
        remote_state: &StateResponse,
        focus: Option<&str>,
    ) -> Vec<String> {
        let plan = remote_snapshot_writer_plan(inner, remote_id, remote_state, focus);
        let mut paths = Vec::new();
        for (session, prior_index, _) in plan.new_writers {
            paths.push(session.workdir.clone());
            if let Some(index) = prior_index
                && inner.sessions[index].session.workdir != session.workdir
            {
                paths.push(inner.sessions[index].session.workdir.clone());
            }
        }
        for index in plan.removed_writer_indices {
            paths.push(inner.sessions[index].session.workdir.clone());
        }
        paths
    }
}

fn capture_engram_remote_proxy_removal_mark(
    inner: &mut StateInner,
    index: usize,
    writer_workdirs: &EngramRemoteWriterWorkdirs,
    unknown_path_workdirs: &EngramRemoteWriterWorkdirs,
) -> Option<EngramDeferredRemoteWriterMark> {
    let effective_workdirs = if same_writer_process(
        inner.sessions[index].engram.remote_writer_process.as_ref(),
        writer_workdirs.writer_process.as_ref(),
    ) {
        writer_workdirs
    } else {
        unknown_path_workdirs
    };
    capture_engram_remote_writer_mark(
        inner,
        index,
        effective_workdirs,
        EngramWriterAct::RemoteTranscriptAdvance,
    )
}

/// Removes an acknowledged remote proxy session through the shared C2
/// last-scope writer-mark path so kill-first ordering never loses the final
/// overlap mark for a same-machine proxy while proven-foreign proxies keep
/// credit.
pub(crate) fn remove_remote_proxy_session_with_writer_mark_locked(
    inner: &mut StateInner,
    index: usize,
    writer_workdirs: &EngramRemoteWriterWorkdirs,
) -> bool {
    let unknown_path_workdirs = writer_workdirs.with_unknown_paths();
    let removal_mark = capture_engram_remote_proxy_removal_mark(
        inner,
        index,
        writer_workdirs,
        &unknown_path_workdirs,
    );
    let removed = inner.remove_session_at(index).is_some();
    if removed && let Some(deferred) = removal_mark {
        deferred.apply(inner);
    }
    removed
}

pub(crate) fn apply_remote_state_if_newer_locked(
    inner: &mut StateInner,
    remote_id: &str,
    remote_state: &StateResponse,
    focus_remote_session_id: Option<&str>,
    mode: RemoteSnapshotApplyMode,
    writer_workdirs: &EngramRemoteWriterWorkdirs,
) -> RemoteSnapshotApplyOutcome {
    let force_after_lagged = matches!(mode, RemoteSnapshotApplyMode::ForceAfterLaggedEvent);
    if force_after_lagged
        && inner
            .remote_applied_revisions
            .get(remote_id)
            .is_some_and(|latest_revision| *latest_revision > remote_state.revision)
    {
        return RemoteSnapshotApplyOutcome::SkippedStale;
    }
    if !force_after_lagged
        && inner.should_skip_remote_applied_snapshot_revision(remote_id, remote_state.revision)
    {
        return RemoteSnapshotApplyOutcome::SkippedStale;
    }
    let plan = remote_snapshot_writer_plan(inner, remote_id, remote_state, focus_remote_session_id);
    // Capture every removed proxy's last scope (and the old scope of any
    // write-bearing summary that also moves a proxy's workdir) before
    // `sync_remote_state_inner` mutates or prunes records, and apply those
    // marks only if the snapshot is actually admitted (never on rollback).
    let unknown_path_workdirs = writer_workdirs.with_unknown_paths();
    let mut deferred_pre_sync_marks = Vec::with_capacity(plan.removed_writer_indices.len());
    for index in plan.removed_writer_indices {
        if let Some(deferred) = capture_engram_remote_proxy_removal_mark(
            inner,
            index,
            writer_workdirs,
            &unknown_path_workdirs,
        ) {
            deferred_pre_sync_marks.push(deferred);
        }
    }
    for (session, prior_index, act) in &plan.new_writers {
        if let Some(index) = *prior_index
            && inner.sessions[index].session.workdir != session.workdir
        {
            let effective_workdirs = if same_writer_process(
                inner.sessions[index].engram.remote_writer_process.as_ref(),
                writer_workdirs.writer_process.as_ref(),
            ) {
                writer_workdirs
            } else {
                &unknown_path_workdirs
            };
            if let Some(deferred) =
                capture_engram_remote_writer_mark(inner, index, effective_workdirs, *act)
            {
                deferred_pre_sync_marks.push(deferred);
            }
        }
    }
    let outcome = sync_remote_state_inner(
        inner,
        remote_id,
        remote_state,
        focus_remote_session_id,
        writer_workdirs,
    );
    // Observe only metadata and removals that survived synchronization and rollback.
    if outcome.is_applied() {
        for deferred in deferred_pre_sync_marks {
            deferred.apply(inner);
        }
        if !plan.new_writers.is_empty() {
            let mut fallback_indices: Option<HashMap<String, usize>> = None;
            for (session, prior_index, act) in plan.new_writers {
                let index = prior_index
                    .filter(|&idx| {
                        inner.sessions.get(idx).is_some_and(|record| {
                            record.remote_id.as_deref() == Some(remote_id)
                                && record.remote_session_id.as_deref() == Some(session.id.as_str())
                        })
                    })
                    .or_else(|| {
                        let indices = fallback_indices.get_or_insert_with(|| {
                            remote_session_indices_for_remote(inner, remote_id)
                                .into_iter()
                                .map(|(id, idx)| (id.to_owned(), idx))
                                .collect()
                        });
                        indices.get(&session.id).copied()
                    });
                if let Some(index) = index
                    && inner.sessions[index].session.status == session.status
                    && inner.sessions[index].session.workdir == session.workdir
                    && session_message_count(&inner.sessions[index]) == session.message_count
                {
                    mark_engram_remote_writer(inner, index, writer_workdirs, act);
                }
            }
        }
    }
    outcome
}

pub(crate) fn note_remote_applied_state_snapshot_revision(
    inner: &mut StateInner,
    remote_id: &str,
    remote_state: &StateResponse,
) {
    inner.note_remote_applied_snapshot_revision(remote_id, remote_state.revision);
}

/// Applies remote session to record.
pub(crate) fn apply_remote_session_to_record(
    record: &mut SessionRecord,
    remote_id: &str,
    local_project_id: Option<String>,
    remote_session: &Session,
) {
    let local_session_id = record.session.id.clone();
    let preserve_cached_messages =
        !remote_session.messages_loaded && remote_session.messages.is_empty();
    let previous_messages = preserve_cached_messages.then(|| record.session.messages.clone());
    let previous_message_start_index = record.message_start_index;
    let previous_messages_loaded = record.session.messages_loaded;
    let previous_prompt_history = record.session.prompt_history.clone();
    let previous_remote_mutation_stamp = record.session.session_mutation_stamp;
    let previous_body_seq = record.body_sequence.remote_applied;
    let previous_epoch = record.body_sequence.remote_epoch.clone();
    record.session = localize_remote_session(
        remote_id,
        &local_session_id,
        local_project_id,
        remote_session,
    );
    record.body_sequence.remote_applied = record.session.body_seq;
    record.body_sequence.remote_epoch = record.session.body_seq_epoch.clone();
    if remote_session.session_mutation_stamp.is_none() {
        record.session.session_mutation_stamp = previous_remote_mutation_stamp;
    }
    if remote_session.prompt_history_redacted {
        record.session.prompt_history = previous_prompt_history;
    } else if record.session.prompt_history != previous_prompt_history {
        record.prompt_history_mutation_stamp = record.mutation_stamp;
    }
    if let Some(messages) = previous_messages {
        let count_matches = record.session.message_count
            == u32::try_from(previous_message_start_index.saturating_add(messages.len()))
                .unwrap_or(u32::MAX);
        let remote_mutation_stamp_matches = remote_mutation_stamp_allows_cached_transcript(
            previous_remote_mutation_stamp,
            remote_session.session_mutation_stamp,
        );
        let has_complete_previous_transcript =
            previous_messages_loaded && count_matches && remote_mutation_stamp_matches;
        if count_matches
            && remote_mutation_stamp_matches
            && (record.session.body_seq.is_none()
                || (previous_body_seq == record.session.body_seq
                    && previous_epoch == record.session.body_seq_epoch))
        {
            record.body_sequence.remote_applied = record.session.body_seq.and(previous_body_seq);
            record.message_start_index = previous_message_start_index;
            record.session.messages = messages;
            record.session.messages_loaded = has_complete_previous_transcript;
        } else {
            record.message_start_index =
                usize::try_from(record.session.message_count).unwrap_or(usize::MAX);
            record.session.messages.clear();
            record.body_sequence.remote_applied = None;
            record.session.messages_loaded = record.session.message_count == 0;
        }
    } else if remote_session.messages_loaded {
        record.message_start_index = 0;
    } else {
        record.message_start_index = usize::try_from(remote_session.message_count)
            .unwrap_or(usize::MAX)
            .saturating_sub(record.session.messages.len());
    }
    finish_remote_session_record_refresh(record);
}

/// Applies a transcript-free remote session summary to a local proxy record
/// while retaining any targeted transcript, prompt-history, and queued-prompt
/// data already materialized for that proxy.
pub(crate) fn apply_remote_session_summary_to_record(
    record: &mut SessionRecord,
    remote_id: &str,
    local_project_id: Option<String>,
    remote_session: &StateSessionSummary,
) {
    let local_session_id = record.session.id.clone();
    // Moved, not copied: `record.session` is replaced just below, and the
    // transcript is restored or cleared before this function returns. The
    // caller holds StateInner throughout, so no reader sees it taken.
    let previous_messages = std::mem::take(&mut record.session.messages);
    let previous_message_start_index = record.message_start_index;
    let previous_messages_loaded = record.session.messages_loaded;
    let previous_prompt_history = record.session.prompt_history.clone();
    let previous_pending_prompts = record.session.pending_prompts.clone();
    let previous_remote_mutation_stamp = record.session.session_mutation_stamp;
    let previous_body_seq = record.body_sequence.remote_applied;
    let previous_epoch = record.body_sequence.remote_epoch.clone();
    record.session = localize_remote_session_summary(
        remote_id,
        &local_session_id,
        local_project_id,
        remote_session,
    );
    record.mirrored_mailbox_participant_id = remote_session.mailbox_participant_id.clone();
    record.body_sequence.remote_applied = record.session.body_seq;
    record.body_sequence.remote_epoch = record.session.body_seq_epoch.clone();
    if remote_session.session_mutation_stamp.is_none() {
        record.session.session_mutation_stamp = previous_remote_mutation_stamp;
    }
    record.session.prompt_history = previous_prompt_history;
    record.session.pending_prompts = previous_pending_prompts;

    let count_matches = record.session.message_count
        == u32::try_from(previous_message_start_index.saturating_add(previous_messages.len()))
            .unwrap_or(u32::MAX);
    let remote_mutation_stamp_matches = remote_mutation_stamp_allows_cached_transcript(
        previous_remote_mutation_stamp,
        remote_session.session_mutation_stamp,
    );
    if count_matches
        && remote_mutation_stamp_matches
        && (record.session.body_seq.is_none()
            || (previous_body_seq == record.session.body_seq
                && previous_epoch == record.session.body_seq_epoch))
    {
        record.body_sequence.remote_applied = record.session.body_seq.and(previous_body_seq);
        record.message_start_index = previous_message_start_index;
        record.session.messages = previous_messages;
        record.session.messages_loaded = previous_messages_loaded;
    } else {
        record.message_start_index =
            usize::try_from(record.session.message_count).unwrap_or(usize::MAX);
        record.session.messages.clear();
        record.body_sequence.remote_applied = None;
        record.session.messages_loaded = record.session.message_count == 0;
    }
    finish_remote_session_record_refresh(record);
}

fn finish_remote_session_record_refresh(record: &mut SessionRecord) {
    if record.external_session_id != record.session.external_session_id {
        record.mark_gemini_conversation_dirty();
    }
    record.external_session_id = record.session.external_session_id.clone();
    sync_codex_thread_state(record);
    record.codex_approval_policy = record
        .session
        .approval_policy
        .unwrap_or_else(default_codex_approval_policy);
    record.codex_reasoning_effort = record
        .session
        .reasoning_effort
        .unwrap_or_else(default_codex_reasoning_effort);
    record.codex_sandbox_mode = record
        .session
        .sandbox_mode
        .unwrap_or_else(default_codex_sandbox_mode);
    record.clear_runtime();
    record.clear_runtime_reset();
    record.clear_runtime_stop();
    clear_all_pending_requests(record);
    record.message_positions = build_message_positions(&record.session.messages);
}

/// Returns whether a metadata-only remote summary allows retaining the cached
/// transcript suffix. A present incoming stamp is authoritative; an omitted
/// stamp means the upstream cannot provide freshness evidence, so a same-count
/// cached suffix remains usable.
fn remote_mutation_stamp_allows_cached_transcript(
    previous_stamp: Option<u64>,
    incoming_stamp: Option<u64>,
) -> bool {
    match (previous_stamp, incoming_stamp) {
        (Some(previous), Some(incoming)) => previous == incoming,
        (_, None) => true,
        (None, Some(_)) => false,
    }
}

/// Upserts remote proxy session record.
pub(crate) fn upsert_remote_proxy_session_record(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session: &Session,
    local_project_id: Option<String>,
) -> String {
    if let Some(index) = inner.find_remote_session_index(remote_id, &remote_session.id) {
        apply_remote_session_to_record(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            remote_id,
            local_project_id,
            remote_session,
        );
        return inner.sessions[index].session.id.clone();
    }

    let number = inner.next_session_number;
    inner.next_session_number = inner
        .next_session_number
        .checked_add(1)
        .expect("session identity space exhausted");
    let local_session_id = format!("session-{number}");
    let session = localize_remote_session(
        remote_id,
        &local_session_id,
        local_project_id,
        remote_session,
    );
    push_remote_proxy_session_record(inner, remote_id, &remote_session.id, session, None);
    local_session_id
}

fn push_remote_proxy_session_record(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session_id: &str,
    session: Session,
    mirrored_mailbox_participant_id: Option<String>,
) {
    let mut record = SessionRecord {
        federation_mailbox_binding: None,
        federation_automatic_mailbox_binding: None,
        federation_retired_automatic_mailbox_bindings: Vec::new(),
        federation_native_creation_id: new_federation_native_creation_id(),
        mirrored_mailbox_participant_id,
        session_role_notice: SessionRoleNoticeState::default(),
        codex_delegation_release: None,
        codex_terminal_archive: None,
        active_codex_approval_policy: None,
        active_codex_reasoning_effort: None,
        active_codex_sandbox_mode: None,
        restart_recovery: None,
        active_turn_generation: 0,
        human_prompt_turn: None,
        mailbox_continuations: MailboxContinuationCoverage::default(),
        active_turn_mailbox_notification: None,
        active_turn_start_message_count: None,
        file_change_tracking: None,
        active_turn_file_changes: BTreeMap::new(),
        active_turn_file_change_grace_deadline: None,
        unmediated_claude_turn: None,
        adopted_claude_turn_generation: None,
        claude_outstanding: ClaudeOutstandingWork::default(),
        pending_launcher_outputs: Default::default(),
        unassigned_claude_observations: VecDeque::new(),
        agent_commands: Vec::new(),
        codex_approval_policy: session
            .approval_policy
            .unwrap_or_else(default_codex_approval_policy),
        codex_reasoning_effort: session
            .reasoning_effort
            .unwrap_or_else(default_codex_reasoning_effort),
        codex_sandbox_mode: session
            .sandbox_mode
            .unwrap_or_else(default_codex_sandbox_mode),
        codex_thread_profile: None,
        codex_thread_account_generation: None,
        external_session_id: session.external_session_id.clone(),
        gemini_conversation: None,
        gemini_conversation_generation: 0,
        durable_gemini_conversation: None,
        gemini_override_reservation: None,
        pending_claude_approvals: HashMap::new(),
        pending_claude_user_inputs: HashMap::new(),
        pending_codex_approvals: HashMap::new(),
        pending_codex_user_inputs: HashMap::new(),
        pending_codex_mcp_elicitations: HashMap::new(),
        pending_codex_app_requests: HashMap::new(),
        pending_acp_approvals: HashMap::new(),
        pending_acp_approval_order: VecDeque::new(),
        queued_prompts: VecDeque::new(),
        cancelled_typed_mailbox_messages: BTreeSet::new(),
        queued_peer_messages: HashMap::new(),
        queued_prompt_durability_holds: BTreeMap::new(),
        prompt_deliveries: BTreeMap::new(),
        human_queue_choices: BTreeMap::new(),
        provider_handoff_observations: ProviderHandoffObservations::default(),
        message_start_index: if session.messages_loaded {
            0
        } else {
            usize::try_from(session.message_count)
                .unwrap_or(usize::MAX)
                .saturating_sub(session.messages.len())
        },
        message_positions: build_message_positions(&session.messages),
        remote_id: Some(remote_id.to_owned()),
        remote_session_id: Some(remote_session_id.to_owned()),
        runtime: SessionRuntime::None,
        project_environment: AppliedProjectEnvironment::default(),
        engram_mcp_installed: None,
        runtime_reset_required: false,
        codex_mcp_config_refresh_pending: false,
        #[cfg(windows)]
        retained_dedicated_owners: Vec::new(),
        engram_mcp_runtime_quarantined: false,
        orchestrator_auto_dispatch_blocked: false,
        queue_pause_reason: None,
        turn_failure_kind: None,
        provider_capacity_retry: None,
        codex_terminal_identity_unresolved: false,
        runtime_stop_in_progress: false,
        runtime_stop_owner: None,
        runtime_stop_generation: 0,
        auto_dispatch_pause_epoch: 0,
        operator_stop_generation: 0,
        engram_mcp_revocation_pending: false,
        deferred_stop_callbacks: Vec::new(),
        engram: EngramSessionState::default(),
        hidden: false,
        // Freshly created records start unstamped; subsequent edits
        // flow through `session_mut*` which stamps them on access.
        body_sequence: SessionBodySequence {
            remote_epoch: session.body_seq_epoch.clone(),
            remote_applied: if session.messages_loaded || !session.messages.is_empty() {
                session.body_seq
            } else {
                None
            },
            ..SessionBodySequence::default()
        },
        mutation_stamp: 0,
        persist_incarnation: Arc::new(()),
        prompt_history_mutation_stamp: 0,
        session,
    };
    sync_codex_thread_state(&mut record);
    inner.push_session(record);
}

/// Ensures a remote proxy session record exists locally, optionally refreshing
/// the existing record from the response payload.
pub(crate) fn ensure_remote_proxy_session_record(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session: &Session,
    local_project_id: Option<String>,
    update_existing: bool,
    writer_process: Option<&Arc<()>>,
    writer_workdirs: &EngramRemoteWriterWorkdirs,
) -> (String, bool) {
    if let Some(index) = inner.find_remote_session_index(remote_id, &remote_session.id) {
        let local_session_id = inner.sessions[index].session.id.clone();
        if update_existing {
            apply_remote_session_to_record(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                remote_id,
                local_project_id,
                remote_session,
            );
            note_engram_remote_writer_resolution(
                &mut inner.sessions[index],
                writer_process,
                writer_workdirs,
            );
            return (local_session_id, true);
        }
        return (local_session_id, false);
    }

    let local_id =
        upsert_remote_proxy_session_record(inner, remote_id, remote_session, local_project_id);
    if let Some(index) = inner.find_session_index(&local_id) {
        note_engram_remote_writer_resolution(
            &mut inner.sessions[index],
            writer_process,
            writer_workdirs,
        );
    }
    (local_id, true)
}

/// Upserts a remote proxy from the canonical transcript-free state/delta
/// summary without routing that wire payload through the full-session type.
fn upsert_remote_proxy_session_summary_record(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session: &StateSessionSummary,
    local_project_id: Option<String>,
) -> String {
    if let Some(index) = inner.find_remote_session_index(remote_id, &remote_session.id) {
        apply_remote_session_summary_to_record(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            remote_id,
            local_project_id,
            remote_session,
        );
        return inner.sessions[index].session.id.clone();
    }

    let number = inner.next_session_number;
    inner.next_session_number = inner
        .next_session_number
        .checked_add(1)
        .expect("session identity space exhausted");
    let local_session_id = format!("session-{number}");
    let session = localize_remote_session_summary(
        remote_id,
        &local_session_id,
        local_project_id,
        remote_session,
    );
    push_remote_proxy_session_record(
        inner,
        remote_id,
        &remote_session.id,
        session,
        remote_session.mailbox_participant_id.clone(),
    );
    local_session_id
}

pub(crate) fn ensure_remote_proxy_session_summary_record(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session: &StateSessionSummary,
    local_project_id: Option<String>,
    update_existing: bool,
) -> (String, bool) {
    if let Some(index) = inner.find_remote_session_index(remote_id, &remote_session.id) {
        let local_session_id = inner.sessions[index].session.id.clone();
        if update_existing {
            apply_remote_session_summary_to_record(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                remote_id,
                local_project_id,
                remote_session,
            );
            return (local_session_id, true);
        }
        return (local_session_id, false);
    }

    (
        upsert_remote_proxy_session_summary_record(
            inner,
            remote_id,
            remote_session,
            local_project_id,
        ),
        true,
    )
}

pub(crate) fn localize_remote_session(
    remote_id: &str,
    local_session_id: &str,
    local_project_id: Option<String>,
    remote_session: &Session,
) -> Session {
    let mut session = remote_session.clone();
    // These diagnostics belong to the upstream process and its project ids.
    // A local proxy is not another observation of those provider sends.
    session.provider_handoffs.clear();
    session.provider_handoff_history = None;
    normalize_body_sequence_pair(&mut session.body_seq, &mut session.body_seq_epoch);
    session.id = local_session_id.to_owned();
    session.project_id = local_project_id;
    // Never trust an upstream wire `remote_id`; local SessionRecord metadata
    // stores proxy ownership, and `wire_session_from_record` /
    // `wire_session_summary_from_record` re-project it for local clients.
    session.remote_id = None;
    session.prompt_history = if remote_session.prompt_history.is_empty() {
        prompt_history_from_messages(&remote_session.messages)
    } else {
        normalize_prompt_history(remote_session.prompt_history.clone())
    };
    // Projection-only wire metadata must never become durable session state.
    session.prompt_history_redacted = false;
    session.markers = remote_session
        .markers
        .iter()
        .filter_map(|marker| {
            // Snapshot sync is best-effort per marker: one bad remote color
            // should not orphan the whole proxy session. Delta ingestion uses
            // this same helper but returns the validation error before mutate,
            // publish, or replay-note work, so bad per-marker events stay retryable.
            match localize_remote_conversation_marker(marker.clone(), local_session_id) {
                Ok(marker) => Some(marker),
                Err(err) => {
                    eprintln!(
                        "backend warning> skipping remote conversation marker `{}` from remote `{}` session `{}`: {}",
                        marker.id, remote_id, remote_session.id, err.message
                    );
                    None
                }
            }
        })
        .collect();
    // Delegation records are intentionally not mirrored across remotes in this
    // phase, so a remote child link would be dangling in the local proxy state.
    session.mirrored_delegation_child =
        remote_session.mirrored_delegation_child || remote_session.parent_delegation_id.is_some();
    session.parent_delegation_id = None;
    session
}

pub(crate) fn localize_remote_session_summary(
    remote_id: &str,
    local_session_id: &str,
    local_project_id: Option<String>,
    remote_session: &StateSessionSummary,
) -> Session {
    let mut body_seq = remote_session.body_seq;
    let mut body_seq_epoch = remote_session.body_seq_epoch.clone();
    normalize_body_sequence_pair(&mut body_seq, &mut body_seq_epoch);
    Session {
        body_seq,
        body_seq_epoch,
        id: local_session_id.to_owned(),
        name: remote_session.name.clone(),
        role: remote_session.role.clone(),
        emoji: remote_session.emoji.clone(),
        agent: remote_session.agent,
        workdir: remote_session.workdir.clone(),
        project_id: local_project_id,
        remote_id: None,
        model: remote_session.model.clone(),
        model_options: remote_session.model_options.clone(),
        approval_policy: remote_session.approval_policy,
        reasoning_effort: remote_session.reasoning_effort,
        codex_fast_mode: remote_session.codex_fast_mode,
        sandbox_mode: remote_session.sandbox_mode,
        cursor_mode: remote_session.cursor_mode,
        claude_effort: remote_session.claude_effort,
        claude_approval_mode: remote_session.claude_approval_mode,
        gemini_approval_mode: remote_session.gemini_approval_mode,
        opencode_model: remote_session.opencode_model.clone(),
        opencode_effort: remote_session.opencode_effort.clone(),
        opencode_current_effort: remote_session.opencode_current_effort.clone(),
        opencode_effort_options: remote_session.opencode_effort_options.clone(),
        kimi_effort: remote_session.kimi_effort.clone(),
        kimi_current_effort: remote_session.kimi_current_effort.clone(),
        kimi_effort_options: remote_session.kimi_effort_options.clone(),
        gemini_reasoning: remote_session.gemini_reasoning.clone(),
        kimi_approval_mode: remote_session.kimi_approval_mode,
        kimi_mode: remote_session.kimi_mode,
        kimi_current_mode: remote_session.kimi_current_mode.clone(),
        opencode_mode: remote_session.opencode_mode.clone(),
        opencode_approval_mode: remote_session.opencode_approval_mode,
        opencode_current_mode: remote_session.opencode_current_mode.clone(),
        opencode_mode_options: remote_session.opencode_mode_options.clone(),
        external_session_id: remote_session.external_session_id.clone(),
        agent_commands_revision: remote_session.agent_commands_revision,
        codex_thread_state: remote_session.codex_thread_state,
        live_activity: remote_session.live_activity.clone(),
        status: remote_session.status,
        preview: remote_session.preview.clone(),
        messages: MessageSequence::default(),
        prompt_history: Vec::new(),
        prompt_history_redacted: false,
        messages_loaded: remote_session.message_count == 0,
        message_count: remote_session.message_count,
        markers: remote_session
            .markers
            .iter()
            .filter_map(|marker| {
                match localize_remote_conversation_marker(marker.clone(), local_session_id) {
                    Ok(marker) => Some(marker),
                    Err(err) => {
                        eprintln!(
                            "backend warning> skipping remote conversation marker `{}` from remote `{}` session `{}`: {}",
                            marker.id, remote_id, remote_session.id, err.message
                        );
                        None
                    }
                }
            })
            .collect(),
        pending_prompts: Vec::new(),
        prompt_deliveries: Vec::new(),
        provider_handoffs: Vec::new(),
        provider_handoff_history: None,
        queue_paused: remote_session.queue_paused,
        provider_capacity_waiting: remote_session.provider_capacity_waiting,
        source_tracking_recovery: remote_session.source_tracking_recovery,
        queue_projection_hash: remote_session.queue_projection_hash.clone(),
        session_mutation_stamp: remote_session.session_mutation_stamp,
        // Delegation records are intentionally not mirrored across remotes.
        parent_delegation_id: None,
        mirrored_delegation_child: remote_session.is_delegation_child_for_mirror(),
    }
}

/// Localizes a remote marker and applies the same hex-only color
/// normalization used by local marker POST/PATCH routes.
pub(crate) fn localize_remote_conversation_marker(
    mut marker: ConversationMarker,
    local_session_id: &str,
) -> Result<ConversationMarker, ApiError> {
    marker.session_id = local_session_id.to_owned();
    marker.color = normalize_conversation_marker_color(&marker.color)?;
    Ok(marker)
}

/// Builds the `RemoteProjectId -> LocalProjectId` map for one remote
/// host. The typed keys/values make id-kind mixups compile-detectable
/// at every caller that threads this map into localization helpers.
pub(crate) fn remote_project_id_map(
    inner: &StateInner,
    remote_id: &str,
) -> HashMap<RemoteProjectId, LocalProjectId> {
    let mut map = HashMap::new();
    for project in &inner.projects {
        if project.remote_id == remote_id {
            if let Some(remote_project_id) = project.remote_project_id.as_deref() {
                map.insert(
                    RemoteProjectId::from(remote_project_id),
                    LocalProjectId::from(project.id.as_str()),
                );
            }
        }
    }
    map
}

/// Returns the localized project id for a remote project. The raw
/// `&str` input comes from wire payloads (e.g.
/// `Session.project_id: Option<String>`); the map lookup itself
/// traffics in typed `RemoteProjectId` / `LocalProjectId` so a
/// downstream caller cannot accidentally pass the returned local id
/// where a remote id is expected.
pub(crate) fn local_project_id_for_remote_project(
    local_project_ids_by_remote_project_id: &HashMap<RemoteProjectId, LocalProjectId>,
    remote_project_id: Option<&str>,
) -> Option<LocalProjectId> {
    // `Borrow<str>` impl on `RemoteProjectId` (see `src/remote/ids.rs`) lets
    // `HashMap::get` accept the raw `&str` directly without allocating a
    // temporary `RemoteProjectId` wrapper. Matters on the hot remote-sync
    // path where this helper runs under the state mutex for every session
    // + orchestrator instance + transition reference.
    remote_project_id.and_then(|project_id| {
        local_project_ids_by_remote_project_id
            .get(project_id)
            .cloned()
    })
}

/// Returns the local session id for a remote session, creating a proxy record
/// when a full snapshot provides the missing session payload.
///
/// The id arguments mix three identity spaces — `remote_session_id`
/// is now typed as `&RemoteSessionId` so callers have to explicitly
/// convert wire strings at the boundary (usually `RemoteSessionId::from(s)`),
/// preventing accidental reuse of a `LocalSessionId` or bare `&str`
/// for the wrong space. The returned `LocalSessionId` completes the
/// round-trip: the caller is guaranteed it has received a local-side
/// id and cannot feed it back into a remote-id slot without a
/// compile-visible `.into_inner()` / `.as_str()`.
fn local_session_id_for_remote_session(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session_id: &RemoteSessionId,
    remote_sessions_by_id: Option<&HashMap<&str, &StateSessionSummary>>,
    local_project_ids_by_remote_project_id: &HashMap<RemoteProjectId, LocalProjectId>,
    fallback_local_project_id: Option<&str>,
) -> Option<LocalSessionId> {
    if let Some(index) = inner.find_remote_session_index(remote_id, remote_session_id.as_str()) {
        return Some(LocalSessionId::from(
            inner.sessions[index].session.id.clone(),
        ));
    }

    let remote_session = remote_sessions_by_id?.get(remote_session_id.as_str())?;
    if remote_session.remote_id.is_some() {
        return None;
    }
    let local_project_id = local_project_id_for_remote_project(
        local_project_ids_by_remote_project_id,
        remote_session.project_id.as_deref(),
    )
    .or_else(|| fallback_local_project_id.map(LocalProjectId::from));
    Some(LocalSessionId::from(
        upsert_remote_proxy_session_summary_record(
            inner,
            remote_id,
            remote_session,
            local_project_id.map(LocalProjectId::into_inner),
        ),
    ))
}

/// Localizes a remote orchestrator instance. All the `local_*` ids
/// that emerge here (project, per-session, per-transition) flow as
/// typed `LocalProjectId` / `LocalSessionId` through the helpers
/// below, so `remote_orchestrator.id` / `session_id` / `project_id`
/// cannot be accidentally re-used in a local-id slot without a
/// compile error.
fn localize_remote_orchestrator_instance(
    inner: &mut StateInner,
    remote_id: &str,
    remote_orchestrator: &OrchestratorInstance,
    local_project_ids_by_remote_project_id: &HashMap<RemoteProjectId, LocalProjectId>,
    remote_sessions_by_id: Option<&HashMap<&str, &StateSessionSummary>>,
) -> Result<Option<OrchestratorInstance>, anyhow::Error> {
    // `delete_project` (`src/session/crud.rs`) clears
    // `OrchestratorInstance.project_id` to `""` for any orchestrator bound to
    // the deleted project rather than removing the orchestrator outright.
    // Treat that detached-after-delete
    // state as "no local project id" at capture time so the `.or(...)`
    // fallback below never re-materializes `""` as a valid local project id
    // and never persists it back into `template_snapshot.project_id` on the
    // next remote re-sync. This matches the `.trim().is_empty()` convention
    // already used for `remote_project_id` just below, and is why
    // `OrchestratorInstance.project_id` stays a `String` rather than an
    // `Option<String>`: the asymmetry with `Session.project_id` is contained
    // inside this one localization helper.
    let (existing_local_instance_id, existing_local_project_id, existing_detached_instance) = inner
        .find_remote_orchestrator_index(remote_id, &remote_orchestrator.id)
        .and_then(|index| inner.orchestrator_instances.get(index))
        .map(|instance| {
            let project_id = Some(instance.project_id.clone())
                .filter(|id| !id.trim().is_empty())
                .map(LocalProjectId::from);
            let detached = project_id.is_none().then(|| instance.clone());
            (Some(instance.id.clone()), project_id, detached)
        })
        .unwrap_or((None, None, None));
    let remote_project_id = Some(remote_orchestrator.project_id.as_str())
        .filter(|project_id| !project_id.trim().is_empty())
        .or_else(|| {
            remote_orchestrator
                .template_snapshot
                .project_id
                .as_deref()
                .filter(|project_id| !project_id.trim().is_empty())
        });
    // A receiving host may legitimately import only a subset of the peer's
    // projects, or delete its local project reference while the upstream
    // orchestrator stays active. Preserve an already-mirrored detached
    // orchestrator unchanged (without reviving `""` into `template_snapshot`)
    // and skip brand-new unmapped orchestrators so neither blocks broad
    // session reconciliation and duplicate pruning.
    let Some(local_project_id) = local_project_id_for_remote_project(
        local_project_ids_by_remote_project_id,
        remote_project_id,
    )
    .or(existing_local_project_id) else {
        if let Some(detached) = existing_detached_instance {
            return Ok(Some(detached));
        }
        return Ok(None);
    };

    let mut session_instances = Vec::with_capacity(remote_orchestrator.session_instances.len());
    for session_instance in &remote_orchestrator.session_instances {
        let remote_session_id = RemoteSessionId::from(session_instance.session_id.as_str());
        let local_session_id = local_session_id_for_remote_session(
            inner,
            remote_id,
            &remote_session_id,
            remote_sessions_by_id,
            local_project_ids_by_remote_project_id,
            Some(local_project_id.as_str()),
        )
        .ok_or_else(|| anyhow!("remote session `{}` not found", session_instance.session_id))?;
        session_instances.push(OrchestratorSessionInstance {
            session_id: local_session_id.into_inner(),
            ..session_instance.clone()
        });
    }

    let mut template_snapshot = remote_orchestrator.template_snapshot.clone();
    template_snapshot.project_id = Some(local_project_id.as_str().to_owned());

    let mut pending_transitions = Vec::with_capacity(remote_orchestrator.pending_transitions.len());
    for transition in &remote_orchestrator.pending_transitions {
        let remote_source_session_id = RemoteSessionId::from(transition.source_session_id.as_str());
        let source_session_id = local_session_id_for_remote_session(
            inner,
            remote_id,
            &remote_source_session_id,
            remote_sessions_by_id,
            local_project_ids_by_remote_project_id,
            Some(local_project_id.as_str()),
        )
        .ok_or_else(|| {
            anyhow!(
                "remote session `{}` not found",
                transition.source_session_id
            )
        })?;
        let remote_destination_session_id =
            RemoteSessionId::from(transition.destination_session_id.as_str());
        let destination_session_id = local_session_id_for_remote_session(
            inner,
            remote_id,
            &remote_destination_session_id,
            remote_sessions_by_id,
            local_project_ids_by_remote_project_id,
            Some(local_project_id.as_str()),
        )
        .ok_or_else(|| {
            anyhow!(
                "remote session `{}` not found",
                transition.destination_session_id
            )
        })?;
        pending_transitions.push(PendingTransition {
            source_session_id: source_session_id.into_inner(),
            destination_session_id: destination_session_id.into_inner(),
            ..transition.clone()
        });
    }

    let active_session_ids_during_stop = remote_orchestrator
        .active_session_ids_during_stop
        .as_ref()
        .map(|session_ids| {
            session_ids
                .iter()
                .map(|session_id| {
                    let remote_session_id = RemoteSessionId::from(session_id.as_str());
                    local_session_id_for_remote_session(
                        inner,
                        remote_id,
                        &remote_session_id,
                        remote_sessions_by_id,
                        local_project_ids_by_remote_project_id,
                        Some(local_project_id.as_str()),
                    )
                    .map(LocalSessionId::into_inner)
                    .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let stopped_session_ids_during_stop = remote_orchestrator
        .stopped_session_ids_during_stop
        .iter()
        .map(|session_id| {
            let remote_session_id = RemoteSessionId::from(session_id.as_str());
            local_session_id_for_remote_session(
                inner,
                remote_id,
                &remote_session_id,
                remote_sessions_by_id,
                local_project_ids_by_remote_project_id,
                Some(local_project_id.as_str()),
            )
            .map(LocalSessionId::into_inner)
            .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Some(OrchestratorInstance {
        id: existing_local_instance_id
            .unwrap_or_else(|| format!("orchestrator-instance-{}", Uuid::new_v4())),
        remote_id: Some(remote_id.to_owned()),
        remote_orchestrator_id: Some(remote_orchestrator.id.clone()),
        template_id: remote_orchestrator.template_id.clone(),
        project_id: local_project_id.into_inner(),
        template_snapshot,
        status: remote_orchestrator.status,
        session_instances,
        pending_transitions,
        created_at: remote_orchestrator.created_at.clone(),
        error_message: remote_orchestrator.error_message.clone(),
        completed_at: remote_orchestrator.completed_at.clone(),
        stop_in_progress: remote_orchestrator.stop_in_progress,
        active_session_ids_during_stop,
        stopped_session_ids_during_stop,
    }))
}

pub(crate) fn ensure_remote_orchestrator_instance(
    inner: &mut StateInner,
    remote_id: &str,
    remote_orchestrator: &OrchestratorInstance,
    remote_sessions_by_id: Option<&HashMap<&str, &StateSessionSummary>>,
    update_existing: bool,
) -> Result<(OrchestratorInstance, bool), anyhow::Error> {
    if let Some(index) = inner.find_remote_orchestrator_index(remote_id, &remote_orchestrator.id) {
        if !update_existing {
            return Ok((inner.orchestrator_instances[index].clone(), false));
        }
    }

    let rollback_state = RemoteSyncRollback::capture(inner);
    let local_project_ids_by_remote_project_id = remote_project_id_map(inner, remote_id);
    let localized = match localize_remote_orchestrator_instance(
        inner,
        remote_id,
        remote_orchestrator,
        &local_project_ids_by_remote_project_id,
        remote_sessions_by_id,
    ) {
        Ok(Some(localized)) if !localized.project_id.trim().is_empty() => localized,
        Ok(_) => {
            rollback_state.restore(inner);
            return Err(anyhow!(
                "no local project for remote project `{}`",
                remote_orchestrator.project_id
            ));
        }
        Err(err) => {
            rollback_state.restore(inner);
            return Err(err);
        }
    };

    if let Some(index) = inner.find_remote_orchestrator_index(remote_id, &remote_orchestrator.id) {
        inner.orchestrator_instances[index] = localized.clone();
    } else {
        inner.orchestrator_instances.push(localized.clone());
    }

    Ok((localized, true))
}

/// Syncs remote orchestrators. Threads the typed project-id map
/// through so `localize_remote_orchestrator_instance` keeps its
/// compile-time guarantees; the caller must build the map via
/// `remote_project_id_map` to inherit the typed keys/values.
pub(crate) fn sync_remote_orchestrators_inner(
    inner: &mut StateInner,
    remote_id: &str,
    remote_orchestrators: &[OrchestratorInstance],
    local_project_ids_by_remote_project_id: &HashMap<RemoteProjectId, LocalProjectId>,
    remote_sessions_by_id: Option<&HashMap<&str, &StateSessionSummary>>,
) -> Result<bool, anyhow::Error> {
    let sessions_before = inner.sessions.len();
    let mut localized_by_remote_orchestrator_id = HashMap::new();
    let mut localized_remote_orchestrator_ids = Vec::with_capacity(remote_orchestrators.len());
    for remote_orchestrator in remote_orchestrators {
        if remote_orchestrator.remote_id.is_some() {
            continue;
        }
        let Some(localized) = localize_remote_orchestrator_instance(
            inner,
            remote_id,
            remote_orchestrator,
            local_project_ids_by_remote_project_id,
            remote_sessions_by_id,
        )?
        else {
            continue;
        };
        let remote_orchestrator_id = localized
            .remote_orchestrator_id
            .clone()
            .ok_or_else(|| anyhow!("remote orchestrator id missing"))?;
        if !localized_by_remote_orchestrator_id.contains_key(&remote_orchestrator_id) {
            localized_remote_orchestrator_ids.push(remote_orchestrator_id.clone());
        }
        localized_by_remote_orchestrator_id.insert(remote_orchestrator_id, localized);
    }

    let mut next_orchestrator_instances = Vec::with_capacity(
        inner.orchestrator_instances.len() + localized_by_remote_orchestrator_id.len(),
    );
    for instance in inner.orchestrator_instances.iter() {
        if instance.remote_id.as_deref() != Some(remote_id) {
            next_orchestrator_instances.push(instance.clone());
            continue;
        }
        let Some(remote_orchestrator_id) = instance.remote_orchestrator_id.as_deref() else {
            next_orchestrator_instances.push(instance.clone());
            continue;
        };
        if let Some(localized) = localized_by_remote_orchestrator_id.remove(remote_orchestrator_id)
        {
            next_orchestrator_instances.push(localized);
        }
    }
    for remote_orchestrator_id in localized_remote_orchestrator_ids {
        if let Some(localized) = localized_by_remote_orchestrator_id.remove(&remote_orchestrator_id)
        {
            next_orchestrator_instances.push(localized);
        }
    }
    let orchestrators_changed = *inner.orchestrator_instances != next_orchestrator_instances;
    if orchestrators_changed {
        inner.orchestrator_instances = next_orchestrator_instances.into();
    }

    Ok(orchestrators_changed || inner.sessions.len() != sessions_before)
}

/// Processes remote event stream.
pub(crate) fn process_remote_event_stream(
    state: &AppState,
    remote: &RemoteConfig,
    connection: &RemoteConnection,
    writer_process: Option<Arc<()>>,
    response: BlockingHttpResponse,
) -> Result<()> {
    let reader = BufReader::new(response);
    let mut event_name = String::new();
    let mut data_lines = Vec::new();
    let mut recovery = RemoteEventStreamRecovery {
        writer_process,
        ..RemoteEventStreamRecovery::default()
    };
    process_remote_event_stream_reader_with_authority(
        state,
        &remote.id,
        Some((remote, connection)),
        reader,
        &mut event_name,
        &mut data_lines,
        &mut recovery,
    )
}

/// Parses a remote SSE byte stream from any `BufRead`. The mutable buffers are
/// caller-owned scratch state so tests can drive partial streams and keep the
/// same lagged-recovery state across parser invocations.
#[cfg(test)]
pub(crate) fn process_remote_event_stream_reader<R: BufRead>(
    state: &AppState,
    remote_id: &str,
    reader: R,
    event_name: &mut String,
    data_lines: &mut Vec<String>,
    recovery: &mut RemoteEventStreamRecovery,
) -> Result<()> {
    process_remote_event_stream_reader_with_authority(
        state, remote_id, None, reader, event_name, data_lines, recovery,
    )
}

pub(crate) fn process_remote_event_stream_reader_with_authority<R: BufRead>(
    state: &AppState,
    remote_id: &str,
    bridge_authority: Option<(&RemoteConfig, &RemoteConnection)>,
    reader: R,
    event_name: &mut String,
    data_lines: &mut Vec<String>,
    recovery: &mut RemoteEventStreamRecovery,
) -> Result<()> {
    for line in reader.lines() {
        let line =
            line.with_context(|| format!("failed to read SSE line for remote `{remote_id}`"))?;
        if line.is_empty() {
            dispatch_remote_event_with_recovery_and_authority(
                state,
                remote_id,
                bridge_authority,
                event_name,
                data_lines,
                recovery,
            )?;
            event_name.clear();
            data_lines.clear();
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(value) = line.strip_prefix("event:") {
            *event_name = value.trim().to_owned();
            continue;
        }
        if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.trim_start().to_owned());
        }
    }
    // EOF can terminate a frame without the blank-line dispatcher above. A
    // control-only frame such as `event: lagged\n` has no data lines but still
    // must arm recovery; data-bearing arms decide whether an empty body is valid.
    if !event_name.is_empty() || !data_lines.is_empty() {
        dispatch_remote_event_with_recovery_and_authority(
            state,
            remote_id,
            bridge_authority,
            event_name,
            data_lines,
            recovery,
        )?;
        event_name.clear();
        data_lines.clear();
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct RemoteEventStreamRecovery {
    force_next_state_after_lagged: bool,
    lagged_recovery_baseline_revision: u64,
    writer_process: Option<Arc<()>>,
}

#[cfg(test)]
impl RemoteEventStreamRecovery {
    pub(crate) fn with_writer_process(writer_process: Option<Arc<()>>) -> Self {
        Self {
            writer_process,
            ..Self::default()
        }
    }
}

/// Dispatches remote event.
#[cfg(test)]
pub(crate) fn dispatch_remote_event(
    state: &AppState,
    remote_id: &str,
    event_name: &str,
    data_lines: &[String],
) -> Result<()> {
    let mut recovery = RemoteEventStreamRecovery::default();
    dispatch_remote_event_with_recovery(state, remote_id, event_name, data_lines, &mut recovery)
}

#[cfg(test)]
pub(crate) fn dispatch_remote_event_with_recovery(
    state: &AppState,
    remote_id: &str,
    event_name: &str,
    data_lines: &[String],
    recovery: &mut RemoteEventStreamRecovery,
) -> Result<()> {
    dispatch_remote_event_with_recovery_and_authority(
        state, remote_id, None, event_name, data_lines, recovery,
    )
}

pub(crate) fn dispatch_remote_event_with_recovery_and_authority(
    state: &AppState,
    remote_id: &str,
    bridge_authority: Option<(&RemoteConfig, &RemoteConnection)>,
    event_name: &str,
    data_lines: &[String],
    recovery: &mut RemoteEventStreamRecovery,
) -> Result<()> {
    if let Some((remote, connection)) = bridge_authority {
        connection
            .ensure_pinned_route(remote)
            .map_err(|err| anyhow!(err.message))?;
    }
    // Data-bearing events self-guard against empty bodies below. Control-only
    // events like `lagged` intentionally dispatch from the event name alone.
    match event_name {
        "outputLimit" => {
            if let Some((remote, connection)) = bridge_authority {
                state.latch_remote_output_limit(
                    remote,
                    connection,
                    recovery.writer_process.as_ref(),
                )?;
            }
            return Err(RemoteOutputLimitTerminal.into());
        }
        "lagged" => {
            recovery.lagged_recovery_baseline_revision = {
                let mut inner = state.inner.lock().expect("state mutex poisoned");
                if let Some((remote, connection)) = bridge_authority {
                    let _ = state
                        .admit_remote_bridge_writer_proof_and_sync_locked(
                            &mut inner,
                            remote_id,
                            Some(remote),
                            Some(connection),
                            None,
                            recovery.writer_process.as_ref(),
                        )
                        .map_err(|err| anyhow!(err.message))?;
                }
                inner
                    .remote_applied_revisions
                    .get(remote_id)
                    .copied()
                    .unwrap_or_default()
            };
            recovery.force_next_state_after_lagged = true;
        }
        "state" => {
            // Consume the lagged marker before checking for an empty state body.
            // An intervening empty `state` frame is still a frame boundary and
            // must not leave the one-shot force-adopt marker armed for a later
            // same-revision snapshot.
            let force_lagged_recovery_state =
                if std::mem::take(&mut recovery.force_next_state_after_lagged) {
                    let current_remote_revision = {
                        let mut inner = state.inner.lock().expect("state mutex poisoned");
                        if let Some((remote, connection)) = bridge_authority {
                            let _ = state
                                .admit_remote_bridge_writer_proof_and_sync_locked(
                                    &mut inner,
                                    remote_id,
                                    Some(remote),
                                    Some(connection),
                                    None,
                                    recovery.writer_process.as_ref(),
                                )
                                .map_err(|err| anyhow!(err.message))?;
                        }
                        inner
                            .remote_applied_revisions
                            .get(remote_id)
                            .copied()
                            .unwrap_or_default()
                    };
                    current_remote_revision == recovery.lagged_recovery_baseline_revision
                } else {
                    false
                };
            if data_lines.is_empty() {
                return Ok(());
            }
            let payload = data_lines.join("\n");
            let remote_payload = summary_compat::decode_state_event(&payload)
                .with_context(|| format!("failed to decode remote state event `{remote_id}`"))?;
            if remote_payload.sse_fallback {
                let (should_skip, fallback_continuity_generation) =
                    if let Some((remote, connection)) = bridge_authority {
                        let (should_skip, continuity_gen) = state
                            .should_skip_remote_sse_fallback_resync_for_bridge(
                                remote,
                                connection,
                                recovery.writer_process.as_ref(),
                                remote_payload.state.revision,
                            )
                            .map_err(|err| anyhow!(err.message))?;
                        (should_skip, Some(continuity_gen))
                    } else {
                        (
                            state.should_skip_remote_sse_fallback_resync(
                                remote_id,
                                remote_payload.state.revision,
                            ),
                            None,
                        )
                    };
                if should_skip {
                    return Ok(());
                }
                eprintln!(
                    "remote event warning> received fallback SSE state payload from `{remote_id}` at revision {}; forcing full state resync",
                    remote_payload.state.revision
                );
                resync_remote_state_snapshot_with_writer_authority(
                    state,
                    remote_id,
                    bridge_authority,
                    recovery.writer_process.as_ref(),
                    fallback_continuity_generation,
                    force_lagged_recovery_state,
                )?;
                if let Some((remote, connection)) = bridge_authority {
                    state
                        .note_remote_sse_fallback_resync_for_bridge(
                            remote,
                            connection,
                            recovery.writer_process.as_ref(),
                            fallback_continuity_generation,
                            remote_payload.state.revision,
                        )
                        .map_err(|err| anyhow!(err.message))?;
                } else {
                    state.note_remote_sse_fallback_resync(remote_id, remote_payload.state.revision);
                }
                return Ok(());
            }
            if let Some((remote, connection)) = bridge_authority {
                state
                    .apply_remote_state_snapshot_for_bridge(
                        remote,
                        connection,
                        recovery.writer_process.as_ref(),
                        remote_payload.state,
                        if force_lagged_recovery_state {
                            RemoteSnapshotApplyMode::ForceAfterLaggedEvent
                        } else {
                            RemoteSnapshotApplyMode::GateBySnapshotRevision
                        },
                    )
                    .map_err(|err| anyhow!(err.message))?;
            } else if force_lagged_recovery_state {
                state
                    .apply_remote_lagged_recovery_state_snapshot(remote_id, remote_payload.state)
                    .map_err(|err| anyhow!(err.message))?;
            } else {
                state
                    .apply_remote_state_snapshot(remote_id, remote_payload.state)
                    .map_err(|err| anyhow!(err.message))?;
            }
        }
        "delta" => {
            recovery.force_next_state_after_lagged = false;
            if data_lines.is_empty() {
                return Ok(());
            }
            let payload = data_lines.join("\n");
            let delta = summary_compat::decode_delta_event(&payload)
                .with_context(|| format!("failed to decode remote delta event `{remote_id}`"))?;
            let apply_result = if let Some((remote, connection)) = bridge_authority {
                state.apply_remote_delta_event_for_bridge(
                    remote,
                    connection,
                    recovery.writer_process.as_ref(),
                    delta.clone(),
                )
            } else {
                state.apply_remote_delta_event(remote_id, delta.clone())
            };
            if let Err(err) = apply_result {
                eprintln!("remote delta apply failed for `{remote_id}`: {err:#}");
                if remote_authority_apply_error(&err).is_some() {
                    return Err(err);
                }
                if let Some((remote, connection)) = bridge_authority {
                    connection
                        .ensure_pinned_route(remote)
                        .map_err(|authority_err| anyhow!(authority_err.message))?;
                    if let Some(observed) = recovery.writer_process.as_ref()
                        && !connection.is_live_current_writer_process(observed)
                    {
                        return Err(anyhow!(
                            "remote SSH transport replaced while reading event stream for `{remote_id}`"
                        ));
                    }
                }
                let repair_result = if let Some((remote, connection)) = bridge_authority {
                    state.repair_remote_session_tail_after_delta_error_for_bridge(
                        remote, connection, &delta,
                    )
                } else {
                    state.repair_remote_session_tail_after_delta_error(remote_id, &delta)
                };
                match repair_result {
                    Ok(true) => {}
                    Ok(false) => {
                        resync_remote_state_snapshot_with_writer_authority(
                            state,
                            remote_id,
                            bridge_authority,
                            recovery.writer_process.as_ref(),
                            None,
                            false,
                        )?;
                    }
                    Err(repair_err) => {
                        eprintln!(
                            "remote bounded-tail repair failed for `{remote_id}`: {repair_err:#}; falling back to a full state resync"
                        );
                        resync_remote_state_snapshot_with_writer_authority(
                            state,
                            remote_id,
                            bridge_authority,
                            recovery.writer_process.as_ref(),
                            None,
                            false,
                        )?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct RemoteOutputLimitTerminal;

impl std::fmt::Display for RemoteOutputLimitTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Remote live output exceeded its limit; data may be stale. Disable and re-enable the remote to retry.")
    }
}
impl std::error::Error for RemoteOutputLimitTerminal {}

impl RemoteRegistry {
    pub(crate) fn transport_statuses(&self) -> Vec<RemoteTransportStatus> {
        let configs = self.configs.lock().expect("remote configs poisoned");
        let connections = self
            .connections
            .lock()
            .expect("remote connections poisoned");
        let mut statuses = Vec::new();
        for remote in configs
            .values()
            .filter(|remote| remote.transport == RemoteTransport::Ssh)
        {
            let status = connections
                .get(&remote.id)
                .map(|connection| connection.event_stream_status.load(Ordering::SeqCst))
                .unwrap_or(REMOTE_STREAM_PENDING);
            if remote.enabled && status == REMOTE_STREAM_LIVE {
                continue;
            }
            let (code, detail, recovery_action) = if !remote.enabled {
                (
                    "remote_disabled",
                    "Remote live updates are disabled; displayed data may be stale.",
                    "enable_remote",
                )
            } else if status == REMOTE_STREAM_OUTPUT_LIMIT {
                (
                    "output_limit_exceeded",
                    "Remote live updates exceeded the output limit; displayed data may be stale.",
                    "disable_then_enable_remote",
                )
            } else {
                (
                    "remote_resync_pending",
                    "Waiting for authoritative remote state; displayed data may be stale.",
                    "wait_for_full_state",
                )
            };
            statuses.push(RemoteTransportStatus {
                remote_id: remote.id.clone(),
                code: code.to_owned(),
                stale: true,
                detail: detail.to_owned(),
                recovery_action: recovery_action.to_owned(),
            });
        }
        statuses.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));
        statuses
    }
}

impl AppState {
    pub(crate) fn latch_remote_output_limit(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
        writer_process: Option<&Arc<()>>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        self.ensure_remote_apply_authority_locked(&inner, remote, Some(connection))
            .map_err(|error| anyhow!(error.message))?;
        connection
            .latch_output_limit_for_writer_locked(remote, writer_process, || {
                self.clear_remote_applied_revision_locked(&mut inner, &remote.id);
                self.clear_remote_sse_fallback_resync(&remote.id);
            })
            .map_err(|error| anyhow!(error.message))?;
        self.commit_local_ui_only_locked(&mut inner)?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn resync_remote_state_snapshot_with_authority(
    state: &AppState,
    remote_id: &str,
    bridge_authority: Option<(&RemoteConfig, &RemoteConnection)>,
    force_lagged_recovery_state: bool,
) -> Result<()> {
    resync_remote_state_snapshot_with_writer_authority(
        state,
        remote_id,
        bridge_authority,
        None,
        None,
        force_lagged_recovery_state,
    )
}

pub(crate) fn resync_remote_state_snapshot_with_writer_authority(
    state: &AppState,
    remote_id: &str,
    bridge_authority: Option<(&RemoteConfig, &RemoteConnection)>,
    expected_writer_process: Option<&Arc<()>>,
    expected_continuity_generation: Option<u64>,
    force_lagged_recovery_state: bool,
) -> Result<()> {
    let remote = if let Some((remote, connection)) = bridge_authority {
        connection
            .ensure_pinned_route(remote)
            .map_err(|err| anyhow!(err.message))?;
        if let Some(expected_gen) = expected_continuity_generation {
            connection
                .ensure_state_continuity_generation(expected_gen)
                .map_err(|err| anyhow!(err.message))?;
        }
        if let Some(expected) = expected_writer_process
            && !connection.is_live_current_writer_process(expected)
        {
            return Err(anyhow!(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        remote.clone()
    } else {
        state
            .lookup_remote_config(remote_id)
            .map_err(|err| anyhow!(err.message))?
    };
    let (full_state, response_lease) = state
        .remote_registry
        .request_state_with_lease(
            &remote,
            Method::GET,
            "/api/state",
            &[("nativeOnly".to_owned(), "1".to_owned())],
            None,
        )
        .map_err(|err| anyhow!(err.message))?;
    if let Some((_, connection)) = bridge_authority {
        if !std::ptr::eq(connection, response_lease.connection.as_ref()) {
            return Err(anyhow!(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        let same_writer = match (
            expected_writer_process,
            response_lease.writer_process.as_ref(),
        ) {
            (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
            (None, None) => true,
            _ => false,
        };
        if !same_writer {
            return Err(anyhow!(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        if expected_continuity_generation
            .is_some_and(|expected| expected != response_lease.state_continuity_generation)
        {
            return Err(anyhow!(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
    }
    let mode = if force_lagged_recovery_state {
        RemoteSnapshotApplyMode::ForceAfterLaggedEvent
    } else {
        RemoteSnapshotApplyMode::GateBySnapshotRevision
    };
    let (expected_remote, expected_connection, generation) = match bridge_authority {
        Some((remote, connection)) => (
            remote,
            connection,
            expected_continuity_generation.or(Some(response_lease.state_continuity_generation)),
        ),
        None => (
            &response_lease.pinned,
            response_lease.connection.as_ref(),
            Some(response_lease.state_continuity_generation),
        ),
    };
    state
        .apply_remote_state_snapshot_with_authority(
            remote_id,
            Some(&response_lease),
            Some(expected_remote),
            Some(expected_connection),
            generation,
            response_lease.writer_process.as_ref(),
            full_state,
            mode,
        )
        .map_err(|err| anyhow!(err.message))?;
    Ok(())
}
