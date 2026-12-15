// Remote delta localization and application.
//
// Extracted from remote_routes.rs so route resolution/proxying stays
// separate from the high-volume state-delta apply machinery. This file is
// a child of remote and names what it uses by path.
//
// The event match intentionally keeps per-variant mutation, persistence, and
// publish ordering explicit. Those variants differ in hydration, idempotency,
// and narrow-delta semantics; hiding them behind a generic closure would make
// the authority and durability audit harder without crossing the Rust module
// size threshold.

use crate::engram::turn_checks::{
    EngramRemoteWriterWorkdirs, EngramWriterAct, engram_has_open_writer_checks,
    engram_writer_status_in_turn, mark_engram_remote_writer, mark_engram_remote_writer_for_workdir,
    mark_engram_remote_writer_unknown_scope, mark_engram_untracked_remote_writer,
    note_engram_remote_writer_resolution, note_engram_remote_writer_status, same_writer_process,
};
use crate::messages::{
    build_message_positions, global_message_index, insert_message_on_record,
    message_index_on_record, session_message_count,
};
use crate::remote::ids::LocalProjectId;
use crate::remote::routes::RemoteDeltaHydrationExpectation;
use crate::remote::{REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST, RemoteAuthorityApplyError};
use crate::remote::{RemoteConnection, RemoteRequestLease};
use crate::remote::{
    delta_event_revision, ensure_remote_proxy_session_summary_record,
    local_project_id_for_remote_project, localize_remote_conversation_marker,
    remote_project_id_map, sync_remote_orchestrators_inner,
};
use crate::state::{AppState, RemoteDeltaReplayKey, SessionRecord, StateInner};
use crate::turns::{RemoteConfig, stamp_now};
use crate::wire::{ApiError, Author, DeltaEvent, Message};
use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub(crate) fn remote_message_writer_act(message: &Message) -> Option<EngramWriterAct<'static>> {
    match message {
        Message::Command { .. } => Some(EngramWriterAct::UnreportedCommand),
        Message::Diff { .. } | Message::FileChanges { .. } => Some(EngramWriterAct::Edit),
        _ => None,
    }
}

struct RemoteDeltaReceiptMark {
    remote_session_id: String,
    act: EngramWriterAct<'static>,
    probed_workdir: Option<String>,
    explicit_workdir: Option<String>,
    scope_unknown: bool,
}

fn remote_delta_predates_workdir_change(
    record: Option<&SessionRecord>,
    remote_revision: u64,
) -> bool {
    record.is_some_and(|record| {
        record
            .engram
            .remote_workdir_changed_revision
            .is_some_and(|changed| remote_revision < changed)
    })
}

fn remote_delta_has_unexplained_body_seq_gap(
    record: Option<&SessionRecord>,
    incoming_seq: Option<u64>,
    incoming_epoch: Option<&str>,
) -> bool {
    let Some(record) = record else {
        return false;
    };
    let prior_seq = record
        .body_sequence
        .remote_applied
        .or(record.session.body_seq);
    let prior_epoch = record
        .body_sequence
        .remote_epoch
        .as_deref()
        .or(record.session.body_seq_epoch.as_deref());
    match (prior_seq, prior_epoch, incoming_seq, incoming_epoch) {
        // The incoming delta itself explains at most `prev + 1` in the same
        // epoch (or `1` after an epoch change); a strictly larger sequence
        // proves at least one skipped body mutation occurred before this frame.
        (Some(prev), Some(prev_epoch), Some(next), Some(next_epoch)) => {
            if prev_epoch == next_epoch {
                next > prev.saturating_add(1)
            } else {
                next > 1
            }
        }
        _ => false,
    }
}

fn remote_delta_receipt_marks(
    inner: &mut StateInner,
    remote_id: &str,
    remote_revision: u64,
    event: &DeltaEvent,
) -> Vec<RemoteDeltaReceiptMark> {
    if !engram_has_open_writer_checks(inner) {
        return Vec::new();
    }
    match event {
        DeltaEvent::SessionCreated {
            session,
            session_id,
            ..
        } => {
            if session.id != *session_id || session.remote_id.is_some() {
                return Vec::new();
            }
            let prior = inner
                .find_remote_session_index(remote_id, session_id)
                .map(|index| &inner.sessions[index]);
            let act = if prior
                .is_some_and(|record| session.message_count > session_message_count(record))
            {
                EngramWriterAct::RemoteTranscriptAdvance
            } else if engram_writer_status_in_turn(session.status) {
                EngramWriterAct::Presence
            } else {
                return Vec::new();
            };
            let mut marks = vec![RemoteDeltaReceiptMark {
                remote_session_id: session_id.clone(),
                act,
                probed_workdir: Some(session.workdir.clone()),
                explicit_workdir: Some(session.workdir.clone()),
                scope_unknown: false,
            }];
            if let Some(record) = prior
                && record.session.workdir != session.workdir
            {
                marks.push(RemoteDeltaReceiptMark {
                    remote_session_id: session_id.clone(),
                    act,
                    probed_workdir: Some(record.session.workdir.clone()),
                    explicit_workdir: None,
                    scope_unknown: false,
                });
            }
            marks
        }
        DeltaEvent::MessageCreated {
            session_id,
            message,
            status,
            message_count,
            session_seq,
            body_seq_epoch,
            ..
        } => {
            if inner.is_remote_ignored_non_native_session(remote_id, session_id) {
                return Vec::new();
            }
            let prior = inner
                .find_remote_session_index(remote_id, session_id)
                .map(|index| &inner.sessions[index]);
            let Some(act) = remote_message_writer_act(message)
                .or_else(|| {
                    (prior.is_some_and(|record| {
                        *message_count > session_message_count(record).saturating_add(1)
                    }) || remote_delta_has_unexplained_body_seq_gap(
                        prior,
                        *session_seq,
                        body_seq_epoch.as_deref(),
                    ))
                    .then_some(EngramWriterAct::RemoteTranscriptAdvance)
                })
                .or_else(|| {
                    engram_writer_status_in_turn(*status).then_some(EngramWriterAct::Presence)
                })
            else {
                return Vec::new();
            };
            let scope_unknown = remote_delta_predates_workdir_change(prior, remote_revision);
            vec![RemoteDeltaReceiptMark {
                remote_session_id: session_id.clone(),
                act,
                probed_workdir: (!scope_unknown)
                    .then(|| prior.map(|record| record.session.workdir.clone()))
                    .flatten(),
                explicit_workdir: None,
                scope_unknown,
            }]
        }
        DeltaEvent::MessageUpdated {
            session_id,
            message,
            status,
            message_count,
            session_seq,
            body_seq_epoch,
            ..
        } => {
            if inner.is_remote_ignored_non_native_session(remote_id, session_id) {
                return Vec::new();
            }
            let prior = inner
                .find_remote_session_index(remote_id, session_id)
                .map(|index| &inner.sessions[index]);
            let Some(act) = remote_message_writer_act(message)
                .or_else(|| {
                    (prior.is_some_and(|record| *message_count > session_message_count(record))
                        || remote_delta_has_unexplained_body_seq_gap(
                            prior,
                            *session_seq,
                            body_seq_epoch.as_deref(),
                        ))
                    .then_some(EngramWriterAct::RemoteTranscriptAdvance)
                })
                .or_else(|| {
                    engram_writer_status_in_turn(*status).then_some(EngramWriterAct::Presence)
                })
            else {
                return Vec::new();
            };
            let scope_unknown = remote_delta_predates_workdir_change(prior, remote_revision);
            vec![RemoteDeltaReceiptMark {
                remote_session_id: session_id.clone(),
                act,
                probed_workdir: (!scope_unknown)
                    .then(|| prior.map(|record| record.session.workdir.clone()))
                    .flatten(),
                explicit_workdir: None,
                scope_unknown,
            }]
        }
        DeltaEvent::CommandUpdate { session_id, .. } => {
            if inner.is_remote_ignored_non_native_session(remote_id, session_id) {
                return Vec::new();
            }
            let prior = inner
                .find_remote_session_index(remote_id, session_id)
                .map(|index| &inner.sessions[index]);
            let scope_unknown = remote_delta_predates_workdir_change(prior, remote_revision);
            vec![RemoteDeltaReceiptMark {
                remote_session_id: session_id.clone(),
                act: EngramWriterAct::UnreportedCommand,
                probed_workdir: (!scope_unknown)
                    .then(|| prior.map(|record| record.session.workdir.clone()))
                    .flatten(),
                explicit_workdir: None,
                scope_unknown,
            }]
        }
        DeltaEvent::TextDelta {
            session_id,
            message_count,
            session_seq,
            body_seq_epoch,
            ..
        }
        | DeltaEvent::TextReplace {
            session_id,
            message_count,
            session_seq,
            body_seq_epoch,
            ..
        }
        | DeltaEvent::ParallelAgentsUpdate {
            session_id,
            message_count,
            session_seq,
            body_seq_epoch,
            ..
        }
        | DeltaEvent::TestRunCardUpdated {
            session_id,
            message_count,
            session_seq,
            body_seq_epoch,
            ..
        } => {
            if inner.is_remote_ignored_non_native_session(remote_id, session_id) {
                return Vec::new();
            }
            let prior = inner
                .find_remote_session_index(remote_id, session_id)
                .map(|index| &inner.sessions[index]);
            if prior.is_some_and(|record| *message_count > session_message_count(record))
                || remote_delta_has_unexplained_body_seq_gap(
                    prior,
                    *session_seq,
                    body_seq_epoch.as_deref(),
                )
            {
                let scope_unknown = remote_delta_predates_workdir_change(prior, remote_revision);
                vec![RemoteDeltaReceiptMark {
                    remote_session_id: session_id.clone(),
                    act: EngramWriterAct::RemoteTranscriptAdvance,
                    probed_workdir: (!scope_unknown)
                        .then(|| prior.map(|record| record.session.workdir.clone()))
                        .flatten(),
                    explicit_workdir: None,
                    scope_unknown,
                }]
            } else {
                Vec::new()
            }
        }
        DeltaEvent::OrchestratorsUpdated { sessions, .. } => {
            let mut marks = Vec::new();
            for session in sessions
                .iter()
                .filter(|session| session.remote_id.is_none())
            {
                if inner.is_remote_ignored_non_native_session(remote_id, &session.id) {
                    continue;
                }
                let prior = inner
                    .find_remote_session_index(remote_id, &session.id)
                    .map(|index| &inner.sessions[index]);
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
                    EngramWriterAct::RemoteTranscriptAdvance
                } else if engram_writer_status_in_turn(session.status) {
                    EngramWriterAct::Presence
                } else {
                    continue;
                };
                marks.push(RemoteDeltaReceiptMark {
                    remote_session_id: session.id.clone(),
                    act,
                    probed_workdir: Some(session.workdir.clone()),
                    explicit_workdir: Some(session.workdir.clone()),
                    scope_unknown: false,
                });
                if let Some(record) = prior
                    && record.session.workdir != session.workdir
                {
                    marks.push(RemoteDeltaReceiptMark {
                        remote_session_id: session.id.clone(),
                        act,
                        probed_workdir: Some(record.session.workdir.clone()),
                        explicit_workdir: None,
                        scope_unknown: false,
                    });
                }
            }
            marks
        }
        _ => Vec::new(),
    }
}

impl AppState {
    /// Commits state localized from a remote response while preserving a
    /// full-snapshot retry obligation if the synchronous persistence fallback
    /// fails after mutating memory or advancing remote recovery watermarks.
    pub(crate) fn commit_remote_localization_locked(&self, inner: &mut StateInner) -> Result<u64> {
        match self.commit_local_ui_only_locked(inner) {
            Ok(revision) => Ok(revision),
            Err(error) => {
                inner.remote_delta_persist_dirty = true;
                Err(error)
            }
        }
    }

    /// Session-create counterpart to [`Self::commit_remote_localization_locked`].
    /// A failed synchronous create persist leaves the proxy authoritative in
    /// memory, so later remote recovery must retry the full snapshot before
    /// treating an equal response or delta as a no-op.
    pub(crate) fn commit_remote_session_created_locked(
        &self,
        inner: &mut StateInner,
        record: &SessionRecord,
    ) -> Result<u64> {
        let publish_recovered_snapshot = inner.remote_delta_persist_dirty;
        match self.commit_session_created_locked_with_outcome(inner, record) {
            Ok((revision, outcome)) => {
                if let Err(error) = outcome.require_remote_rows_saved(inner) {
                    inner.remote_delta_persist_dirty = true;
                    return Err(error);
                }
                inner.remote_delta_persist_dirty = false;
                // The synchronous create fallback persists the full current
                // snapshot. If that write also discharged an earlier remote
                // localization debt, publish the recovered snapshot before
                // the caller emits the narrow SessionCreated delta so peers
                // observe every mutation the successful write made durable.
                if publish_recovered_snapshot {
                    self.publish_local_ui_state_locked(inner);
                }
                Ok(revision)
            }
            Err(error) => {
                inner.remote_delta_persist_dirty = true;
                Err(error)
            }
        }
    }

    /// Commits a state-bearing remote delta while remembering a failed
    /// synchronous persistence attempt. The mutation may already be durable
    /// when a post-commit integrity check fails, so rolling memory back would
    /// risk inverting memory and SQLite; a full-snapshot retry is safe in both
    /// the pre-commit and post-commit failure cases.
    pub(crate) fn commit_remote_delta_persisted_locked(
        &self,
        inner: &mut StateInner,
    ) -> Result<u64> {
        match self.commit_persisted_delta_locked_with_outcome(inner) {
            Ok((revision, outcome)) => {
                if let Err(error) = outcome.require_remote_rows_saved(inner) {
                    inner.remote_delta_persist_dirty = true;
                    return Err(error);
                }
                inner.remote_delta_persist_dirty = false;
                Ok(revision)
            }
            Err(error) => {
                inner.remote_delta_persist_dirty = true;
                Err(error)
            }
        }
    }

    /// Commits a narrow streaming delta while preserving recovery state if the
    /// post-shutdown synchronous full-snapshot fallback fails. These mutations
    /// are already authoritative in memory. Mark the remote revision applied
    /// on failure as well as arming persistence debt; the next remote frame or
    /// recovery snapshot first persists and publishes the current full state
    /// before the watermark can skip replay.
    fn commit_remote_streaming_delta_locked(
        &self,
        inner: &mut StateInner,
        remote_id: &str,
        remote_revision: u64,
        replay_key: &Option<RemoteDeltaReplayKey>,
    ) -> Result<u64> {
        match self.commit_delta_locked(inner) {
            Ok(revision) => Ok(revision),
            Err(error) => {
                inner.remote_delta_persist_dirty = true;
                inner.note_remote_applied_revision(remote_id, remote_revision);
                self.note_remote_applied_delta_replay(replay_key);
                Err(error)
            }
        }
    }

    /// Retries a failed state-bearing remote-delta persist before an exact
    /// replay is accepted as a semantic no-op. Re-publish the current snapshot
    /// at the revision already allocated by the failed apply so clients also
    /// observe the mutation whose narrow delta was never emitted.
    pub(crate) fn retry_remote_delta_persist_if_dirty_locked(
        &self,
        inner: &mut StateInner,
    ) -> Result<()> {
        if !inner.remote_delta_persist_dirty {
            return Ok(());
        }
        let outcome = self.persist_internal_locked_with_outcome(inner)?;
        outcome.require_remote_rows_saved(inner)?;
        inner.remote_delta_persist_dirty = false;
        self.publish_local_ui_state_locked(inner);
        Ok(())
    }

    /// Applies a single `DeltaEvent` from a remote's SSE stream to local
    /// state and re-publishes it under the matching local session /
    /// orchestrator ids. Remote ids in the payload (session_id,
    /// project_id, orchestrator_id) are remapped to their local proxy
    /// counterparts before publish. Errors here cause
    /// `dispatch_remote_event` (src/remote/sync.rs) to fall back to
    /// `resync_remote_state_snapshot_with_authority`.
    pub(crate) fn apply_remote_delta_event(
        &self,
        remote_id: &str,
        event: DeltaEvent,
    ) -> Result<(), anyhow::Error> {
        self.apply_remote_delta_event_with_expected_route(
            remote_id, None, None, None, None, None, event,
        )
    }

    /// Applies a delta returned by a request while retaining the exact lease.
    /// Marker responses use this path so an A -> B -> A settings cycle cannot
    /// make a retired pre-cycle response current again by routing-byte equality.
    pub(crate) fn apply_remote_delta_event_for_request(
        &self,
        lease: &RemoteRequestLease,
        event: DeltaEvent,
    ) -> Result<(), anyhow::Error> {
        self.apply_remote_delta_event_with_expected_route(
            &lease.pinned.id,
            Some(lease),
            Some(&lease.pinned),
            Some(&lease.connection),
            Some(lease.state_continuity_generation),
            lease.writer_process.as_ref(),
            event,
        )
    }

    pub(crate) fn apply_remote_delta_event_for_bridge(
        &self,
        expected_remote: &RemoteConfig,
        expected_connection: &RemoteConnection,
        writer_process: Option<&Arc<()>>,
        event: DeltaEvent,
    ) -> Result<(), anyhow::Error> {
        self.apply_remote_delta_event_with_expected_route(
            &expected_remote.id,
            None,
            Some(expected_remote),
            Some(expected_connection),
            None,
            writer_process,
            event,
        )
    }

    fn apply_remote_delta_event_with_expected_route(
        &self,
        remote_id: &str,
        request_lease: Option<&RemoteRequestLease>,
        expected_remote: Option<&RemoteConfig>,
        expected_connection: Option<&RemoteConnection>,
        expected_state_continuity_generation: Option<u64>,
        writer_process: Option<&Arc<()>>,
        mut event: DeltaEvent,
    ) -> Result<(), anyhow::Error> {
        event.normalize_body_sequence_pair();
        let ensure_expected_route =
            |inner: &mut StateInner| -> Result<Option<bool>, anyhow::Error> {
                if let Some(lease) = request_lease {
                    if let Some(expected_remote) = expected_remote {
                        self.ensure_remote_apply_authority_locked(
                            inner,
                            expected_remote,
                            expected_connection,
                        )
                        .map_err(|err| anyhow::Error::new(RemoteAuthorityApplyError(err)))?;
                    }
                    if let Some(connection) = expected_connection
                        && !std::ptr::eq(connection, lease.connection.as_ref())
                    {
                        return Err(anyhow::Error::new(RemoteAuthorityApplyError(
                            ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST),
                        )));
                    }
                    if expected_state_continuity_generation
                        .is_some_and(|generation| generation != lease.state_continuity_generation)
                    {
                        return Err(anyhow::Error::new(RemoteAuthorityApplyError(
                            ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST),
                        )));
                    }
                    return self
                        .admit_remote_request_writer_proof_locked(inner, lease)
                        .map_err(|err| anyhow::Error::new(RemoteAuthorityApplyError(err)));
                }
                self.admit_remote_bridge_writer_proof_and_sync_locked(
                    inner,
                    remote_id,
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                    writer_process,
                )
                .map(|(proof, _)| proof)
                .map_err(|err| anyhow::Error::new(RemoteAuthorityApplyError(err)))
            };
        let remote_revision = delta_event_revision(&event);
        let authority_generation = expected_connection.map_or_else(
            || {
                self.remote_registry
                    .config_generation
                    .load(Ordering::Acquire)
            },
            |connection| connection.authority_generation,
        );
        let remote_delta_replay_key =
            Self::remote_delta_replay_key_for_generation(remote_id, authority_generation, &event);
        let is_recorded_replay = request_lease
            .map(|lease| lease.connection.as_ref())
            .or(expected_connection)
            .is_none_or(RemoteConnection::is_continuity_synced)
            && self.should_skip_remote_applied_delta_replay(&remote_delta_replay_key);
        // Pre-probe candidate workdirs off-lock before the single authoritative
        // critical section below. Even when no paths are pre-probed, settle and
        // capture the observing frame's live connection/child so an unknown or
        // newly opened check inside the critical section still applies the
        // direct foreign-peer proof without touching the filesystem under lock.
        let mut writer_workdirs = if is_recorded_replay {
            EngramRemoteWriterWorkdirs::default()
        } else {
            let candidate_workdirs: Vec<String> = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                remote_delta_receipt_marks(&mut inner, remote_id, remote_revision, &event)
                    .into_iter()
                    .filter_map(|mark| mark.probed_workdir)
                    .collect()
            };
            self.resolve_engram_remote_writer_workdirs(
                remote_id,
                candidate_workdirs,
                writer_process,
            )
        };
        #[cfg(test)]
        self.remote_registry
            .run_test_before_remote_delta_authority_check();
        // Single authoritative critical section (C1a/C4a): decide route and
        // live SSH child authority, then mark every currently open check before
        // releasing `StateInner`, before discharging persist debt, and before
        // stale or replay shortcuts. All delta marking happens here only.
        let stale_revision = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let admitted_proof = ensure_expected_route(&mut inner)?;
            writer_workdirs.set_admitted_foreign_proof(admitted_proof);
            #[cfg(test)]
            self.remote_registry
                .run_test_after_remote_writer_admission();
            if !is_recorded_replay {
                let receipt_marks =
                    remote_delta_receipt_marks(&mut inner, remote_id, remote_revision, &event);
                if !receipt_marks.is_empty() {
                    let unknown_path_workdirs = writer_workdirs.with_unknown_paths();
                    for mark in &receipt_marks {
                        if let Some(index) =
                            inner.find_remote_session_index(remote_id, &mark.remote_session_id)
                        {
                            if let Some(workdir) = mark.explicit_workdir.as_deref() {
                                mark_engram_remote_writer_for_workdir(
                                    &mut inner,
                                    index,
                                    workdir,
                                    &writer_workdirs,
                                    mark.act,
                                );
                            } else {
                                let use_probed = writer_process.is_none()
                                    || same_writer_process(
                                        inner.sessions[index].engram.remote_writer_process.as_ref(),
                                        writer_process,
                                    );
                                let effective_workdirs = if use_probed {
                                    &writer_workdirs
                                } else {
                                    &unknown_path_workdirs
                                };
                                let scope_unknown = mark.scope_unknown
                                    || !use_probed
                                    || remote_delta_predates_workdir_change(
                                        Some(&inner.sessions[index]),
                                        remote_revision,
                                    );
                                if scope_unknown {
                                    mark_engram_remote_writer_unknown_scope(
                                        &mut inner,
                                        index,
                                        effective_workdirs,
                                        mark.act,
                                    );
                                } else {
                                    mark_engram_remote_writer(
                                        &mut inner,
                                        index,
                                        effective_workdirs,
                                        mark.act,
                                    );
                                }
                            }
                        } else {
                            mark_engram_untracked_remote_writer(
                                &mut inner,
                                remote_id,
                                &mark.remote_session_id,
                                (!mark.scope_unknown)
                                    .then_some(mark.probed_workdir.as_deref())
                                    .flatten(),
                                &writer_workdirs,
                                mark.act,
                            );
                        }
                    }
                }
            }
            // Persistence debt belongs to the already-authoritative in-memory
            // state, so discharge it before any revision or replay shortcut can
            // accept this remote frame as a successful no-op.
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
            inner.should_skip_remote_applied_delta_revision(remote_id, remote_revision)
        };
        if is_recorded_replay {
            return Ok(());
        }
        if stale_revision {
            // Even when an older non-native SessionCreated arrives past the
            // revision watermark, record its ID if valid and not already
            // confirmed native so later per-session deltas skip cleanly.
            if let DeltaEvent::SessionCreated {
                session,
                session_id,
                ..
            } = &event
                && session.id == *session_id
                && session.remote_id.is_some()
            {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                ensure_expected_route(&mut inner)?;
                inner.note_stale_remote_ignored_non_native_session(remote_id, session_id);
            }
            return Ok(());
        }
        let skip_ignored_non_native_session = |session_id: &str| -> Result<bool, anyhow::Error> {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            ensure_expected_route(&mut inner)?;
            if !inner.is_remote_ignored_non_native_session(remote_id, session_id) {
                return Ok(false);
            }
            if inner.should_skip_remote_session_applied_delta_revision(
                remote_id,
                session_id,
                remote_revision,
            ) {
                return Ok(true);
            }
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
            inner.note_remote_applied_revision(remote_id, remote_revision);
            drop(inner);
            self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            Ok(true)
        };
        match event {
            DeltaEvent::SessionCreated {
                session,
                session_id,
                ..
            } => {
                if session.id != session_id {
                    return Err(anyhow!(
                        "remote created session payload id `{}` did not match event id `{session_id}`",
                        session.id
                    ));
                }
                if session.remote_id.is_some() {
                    let mut inner = self.inner.lock().expect("state mutex poisoned");
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        inner.note_stale_remote_ignored_non_native_session(remote_id, &session_id);
                        return Ok(());
                    }
                    inner.note_remote_ignored_non_native_session(remote_id, &session_id);
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    drop(inner);
                    self.note_remote_applied_delta_replay(&remote_delta_replay_key);
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some((published_session_id, delta_session, revision)) = ({
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    inner.note_remote_confirmed_native_session(remote_id, &session_id);
                    let local_project_ids_by_remote_project_id =
                        remote_project_id_map(&inner, remote_id);
                    let local_project_id = local_project_id_for_remote_project(
                        &local_project_ids_by_remote_project_id,
                        session.project_id.as_deref(),
                    );
                    let prior_workdir = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .map(|index| inner.sessions[index].session.workdir.clone());
                    let (local_session_id, changed) = ensure_remote_proxy_session_summary_record(
                        &mut inner,
                        remote_id,
                        &session,
                        local_project_id.map(LocalProjectId::into_inner),
                        // Keep exact redelivery state-bearing: if a prior
                        // SessionCreated persist failed after mutating memory,
                        // replay rewrites and commits the record again instead
                        // of taking the no-op branch below.
                        true,
                    );
                    let local_index =
                        inner.find_session_index(&local_session_id).ok_or_else(|| {
                            anyhow!("local proxy session `{local_session_id}` not found")
                        })?;
                    let workdir_changed =
                        prior_workdir.is_some_and(|workdir| workdir != session.workdir);
                    inner.sessions[local_index]
                        .engram
                        .note_remote_workdir_cut(remote_revision, workdir_changed);
                    note_engram_remote_writer_resolution(
                        &mut inner.sessions[local_index],
                        writer_process,
                        &writer_workdirs,
                    );
                    if !changed {
                        self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                        inner.note_remote_applied_revision(remote_id, remote_revision);
                        None
                    } else {
                        let local_record =
                            inner.sessions.get(local_index).cloned().ok_or_else(|| {
                                anyhow!("local proxy session `{local_session_id}` not found")
                            })?;
                        let revision =
                            self.commit_remote_session_created_locked(&mut inner, &local_record)?;
                        let local_record = inner.sessions.get(local_index).ok_or_else(|| {
                            anyhow!("local proxy session `{local_session_id}` not found")
                        })?;
                        let delta_session = AppState::wire_session_summary_from_record(
                            &self.server_instance_id,
                            local_record,
                        );
                        let published_session_id = delta_session.id.clone();
                        inner.note_remote_applied_revision(remote_id, remote_revision);
                        Some((published_session_id, delta_session, revision))
                    }
                }) else {
                    drop(inner);
                    self.note_remote_applied_delta_replay(&remote_delta_replay_key);
                    return Ok(());
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::SessionCreated {
                        revision,
                        session_id: published_session_id,
                        session: delta_session,
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::MessageCreated {
                message,
                message_count: remote_message_count,
                message_id,
                message_index,
                preview,
                session_id,
                session_queue,
                session_mutation_stamp: remote_session_mutation_stamp,
                session_seq: remote_session_seq,
                body_seq_epoch: remote_sequence_epoch,
                status,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                if message.id() != message_id {
                    return Err(anyhow!(
                        "remote created message payload id `{}` did not match event id `{message_id}`",
                        message.id()
                    ));
                }
                if message_index >= usize::try_from(remote_message_count).unwrap_or(usize::MAX) {
                    return Err(anyhow!(
                        "remote MessageCreated index `{message_index}` is outside messageCount `{remote_message_count}` for session `{session_id}`"
                    ));
                }
                let hydration_outcome = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_session_mutation_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self.should_skip_delta_after_remote_hydration(
                    hydration_outcome,
                    &remote_delta_replay_key,
                ) {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (
                    local_session_id,
                    applied_message_index,
                    revision,
                    message_count,
                    session_mutation_stamp,
                ) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let (
                        local_session_id,
                        applied_message_index,
                        message_count,
                        session_mutation_stamp,
                    ) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.ensure_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.as_deref(),
                        )?;
                        let applied_message_index = if let Some(existing_index) =
                            message_index_on_record(record, &message_id)
                        {
                            let local_message_index = message_index
                                .checked_sub(record.message_start_index)
                                .ok_or_else(|| {
                                    anyhow!(
                                        "remote MessageCreated index `{message_index}` predates the retained transcript window for existing message `{message_id}` in session `{session_id}`"
                                    )
                                })?;
                            let max_index_after_removal =
                                record.session.messages.len().saturating_sub(1);
                            if local_message_index > max_index_after_removal {
                                return Err(anyhow!(
                                    "remote MessageCreated index `{message_index}` is out of bounds for existing message `{message_id}` in session `{session_id}`"
                                ));
                            }
                            record.session.messages.remove(existing_index);
                            record
                                .session
                                .messages
                                .insert(local_message_index, message.clone());
                            record.message_positions =
                                build_message_positions(&record.session.messages);
                            message_index
                        } else {
                            if record.session.messages.is_empty() {
                                record.message_start_index = message_index;
                            }
                            let local_message_index = message_index
                                .checked_sub(record.message_start_index)
                                .ok_or_else(|| {
                                    anyhow!(
                                        "remote MessageCreated index `{message_index}` predates the retained transcript window in session `{session_id}`"
                                    )
                                })?;
                            if local_message_index > record.session.messages.len() {
                                return Err(anyhow!(
                                    "remote MessageCreated index `{message_index}` leaves a gap in session `{session_id}`"
                                ));
                            }
                            insert_message_on_record(record, local_message_index, message.clone());
                            message_index
                        };
                        record.session.preview = preview.clone();
                        record.session.status = status;
                        note_engram_remote_writer_status(record, writer_process, &writer_workdirs);
                        if let Some(queue) = session_queue.as_ref() {
                            record.session.pending_prompts = queue.pending_prompts.clone();
                            record.set_auto_dispatch_blocked(queue.queue_paused);
                            if queue.queue_projection_hash.is_some() {
                                record.session.queue_projection_hash =
                                    queue.queue_projection_hash.clone();
                            }
                        }
                        record.apply_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.clone(),
                        );
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (
                            record.session.id.clone(),
                            applied_message_index,
                            session_message_count(record),
                            record.mutation_stamp,
                        )
                    };
                    let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        applied_message_index,
                        revision,
                        message_count,
                        session_mutation_stamp,
                    )
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::MessageCreated {
                        revision,
                        session_id: local_session_id,
                        message_id,
                        message_index: applied_message_index,
                        message_count,
                        message,
                        preview,
                        status,
                        session_queue,
                        session_mutation_stamp: Some(session_mutation_stamp),
                        session_seq: remote_session_seq,
                        body_seq_epoch: remote_sequence_epoch,
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::MessageUpdated {
                message,
                message_count: remote_message_count,
                message_id,
                message_index: _,
                preview,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                session_seq: remote_session_seq,
                body_seq_epoch: remote_sequence_epoch,
                status,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                {
                    let mut inner = self.inner.lock().expect("state mutex poisoned");
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                }
                if message.id() != message_id {
                    return Err(anyhow!(
                        "remote updated message payload id `{}` did not match event id `{message_id}`",
                        message.id()
                    ));
                }
                let hydration_outcome = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_session_mutation_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self.should_skip_delta_after_remote_hydration(
                    hydration_outcome,
                    &remote_delta_replay_key,
                ) {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (
                    local_session_id,
                    applied_message_index,
                    message_count,
                    revision,
                    session_mutation_stamp,
                ) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let (
                        local_session_id,
                        applied_message_index,
                        message_count,
                        session_mutation_stamp,
                    ) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.ensure_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.as_deref(),
                        )?;
                        let Some(local_message_index) =
                            message_index_on_record(record, &message_id)
                        else {
                            return Err(anyhow!(
                                "remote MessageUpdated for unknown message `{message_id}` in session `{session_id}`"
                            ));
                        };
                        let existing_message = record
                            .session
                            .messages
                            .get_mut(local_message_index)
                            .expect("message_index_on_record returned an out-of-bounds index");
                        *existing_message = message.clone();
                        record.session.preview = preview.clone();
                        record.session.status = status;
                        note_engram_remote_writer_status(record, writer_process, &writer_workdirs);
                        record.apply_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.clone(),
                        );
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (
                            record.session.id.clone(),
                            global_message_index(record, local_message_index),
                            session_message_count(record),
                            record.mutation_stamp,
                        )
                    };
                    let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        applied_message_index,
                        message_count,
                        revision,
                        session_mutation_stamp,
                    )
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::MessageUpdated {
                        revision,
                        session_id: local_session_id,
                        message_id,
                        message_index: applied_message_index,
                        message_count,
                        message,
                        preview,
                        status,
                        session_mutation_stamp: Some(session_mutation_stamp),
                        session_seq: remote_session_seq,
                        body_seq_epoch: remote_sequence_epoch,
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::TextDelta {
                delta,
                message_count: remote_message_count,
                message_id,
                preview,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                session_seq: remote_session_seq,
                body_seq_epoch: remote_sequence_epoch,
                text_start_byte: remote_text_start_byte,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                let hydration_outcome = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_session_mutation_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self.should_skip_delta_after_remote_hydration(
                    hydration_outcome,
                    &remote_delta_replay_key,
                ) {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (
                    local_session_id,
                    message_index,
                    message_count,
                    revision,
                    text_start_byte,
                    session_mutation_stamp,
                ) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let record = inner
                        .session_by_index(index)
                        .expect("remote session index should be valid");
                    let message = record
                        .session
                        .messages
                        .iter()
                        .find(|message| message.id() == message_id)
                        .ok_or_else(|| anyhow!("remote message `{message_id}` not found"))?;
                    let actual = match message {
                        Message::Text { text, .. } => text.len(),
                        _ => {
                            return Err(anyhow!(
                                "remote message `{message_id}` is not a text message"
                            ));
                        }
                    };
                    if remote_text_start_byte != actual {
                        return Err(anyhow!(
                            "remote text delta for message `{message_id}` starts at byte {remote_text_start_byte} but the local mirror is at byte {actual}"
                        ));
                    }
                    let (
                        local_session_id,
                        message_index,
                        message_count,
                        text_start_byte,
                        session_mutation_stamp,
                    ) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.ensure_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.as_deref(),
                        )?;
                        let local_message_index = message_index_on_record(record, &message_id)
                            .ok_or_else(|| anyhow!("remote message `{message_id}` not found"))?;
                        let Some(message) = record.session.messages.get_mut(local_message_index)
                        else {
                            return Err(anyhow!(
                                "remote message index `{local_message_index}` is out of bounds"
                            ));
                        };
                        let text_start_byte = match message {
                            Message::Text { text, .. } => {
                                let text_start_byte = text.len();
                                text.push_str(&delta);
                                text_start_byte
                            }
                            _ => {
                                return Err(anyhow!(
                                    "remote message `{message_id}` is not a text message"
                                ));
                            }
                        };
                        if let Some(next_preview) = preview.as_ref() {
                            record.session.preview = next_preview.clone();
                        }
                        record.apply_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.clone(),
                        );
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (
                            record.session.id.clone(),
                            global_message_index(record, local_message_index),
                            session_message_count(record),
                            text_start_byte,
                            record.mutation_stamp,
                        )
                    };
                    let revision = self.commit_remote_streaming_delta_locked(
                        &mut inner,
                        remote_id,
                        remote_revision,
                        &remote_delta_replay_key,
                    )?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        message_index,
                        message_count,
                        revision,
                        text_start_byte,
                        session_mutation_stamp,
                    )
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::TextDelta {
                        revision,
                        session_id: local_session_id,
                        message_id,
                        message_index,
                        message_count,
                        text_start_byte,
                        delta,
                        preview,
                        session_mutation_stamp: Some(session_mutation_stamp),
                        session_seq: remote_session_seq,
                        body_seq_epoch: remote_sequence_epoch,
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::TextReplace {
                message_count: remote_message_count,
                message_id,
                preview,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                session_seq: remote_session_seq,
                body_seq_epoch: remote_sequence_epoch,
                text,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                let hydration_outcome = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_session_mutation_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self.should_skip_delta_after_remote_hydration(
                    hydration_outcome,
                    &remote_delta_replay_key,
                ) {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (
                    local_session_id,
                    message_index,
                    message_count,
                    revision,
                    session_mutation_stamp,
                ) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let (local_session_id, message_index, message_count, session_mutation_stamp) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.ensure_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.as_deref(),
                        )?;
                        let local_message_index = message_index_on_record(record, &message_id)
                            .ok_or_else(|| anyhow!("remote message `{message_id}` not found"))?;
                        let Some(message) = record.session.messages.get_mut(local_message_index)
                        else {
                            return Err(anyhow!(
                                "remote message index `{local_message_index}` is out of bounds"
                            ));
                        };
                        match message {
                            Message::Text {
                                text: current_text, ..
                            } => {
                                current_text.clear();
                                current_text.push_str(&text);
                            }
                            _ => {
                                return Err(anyhow!(
                                    "remote message `{message_id}` is not a text message"
                                ));
                            }
                        }
                        if let Some(next_preview) = preview.as_ref() {
                            record.session.preview = next_preview.clone();
                        }
                        record.apply_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.clone(),
                        );
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (
                            record.session.id.clone(),
                            global_message_index(record, local_message_index),
                            session_message_count(record),
                            record.mutation_stamp,
                        )
                    };
                    let revision = self.commit_remote_streaming_delta_locked(
                        &mut inner,
                        remote_id,
                        remote_revision,
                        &remote_delta_replay_key,
                    )?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        message_index,
                        message_count,
                        revision,
                        session_mutation_stamp,
                    )
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::TextReplace {
                        revision,
                        session_id: local_session_id,
                        message_id,
                        message_index,
                        message_count,
                        text,
                        preview,
                        session_mutation_stamp: Some(session_mutation_stamp),
                        session_seq: remote_session_seq,
                        body_seq_epoch: remote_sequence_epoch,
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::CommandUpdate {
                command,
                command_language,
                message_count: remote_message_count,
                message_id,
                message_index,
                output,
                output_language,
                preview,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                session_seq: remote_session_seq,
                body_seq_epoch: remote_sequence_epoch,
                status,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                if message_index >= usize::try_from(remote_message_count).unwrap_or(usize::MAX) {
                    return Err(anyhow!(
                        "remote CommandUpdate index `{message_index}` is outside messageCount `{remote_message_count}` for session `{session_id}`"
                    ));
                }
                let hydration_outcome = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_session_mutation_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self.should_skip_delta_after_remote_hydration(
                    hydration_outcome,
                    &remote_delta_replay_key,
                ) {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (
                    local_session_id,
                    created_message,
                    applied_message_index,
                    message_count,
                    revision,
                    session_status,
                    session_mutation_stamp,
                ) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let (
                        local_session_id,
                        created_message,
                        applied_message_index,
                        message_count,
                        session_status,
                        session_mutation_stamp,
                    ) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.ensure_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.as_deref(),
                        )?;
                        let (created_message, applied_message_index) = if let Some(existing_index) =
                            message_index_on_record(record, &message_id)
                        {
                            let Some(message) = record.session.messages.get_mut(existing_index)
                            else {
                                return Err(anyhow!(
                                    "remote message index `{existing_index}` is out of bounds"
                                ));
                            };
                            match message {
                                Message::Command {
                                    command: existing_command,
                                    command_language: existing_command_language,
                                    output: existing_output,
                                    output_language: existing_output_language,
                                    status: existing_status,
                                    ..
                                } => {
                                    *existing_command = command.clone();
                                    *existing_command_language = command_language.clone();
                                    *existing_output = output.clone();
                                    *existing_output_language = output_language.clone();
                                    *existing_status = status;
                                    (None, global_message_index(record, existing_index))
                                }
                                _ => {
                                    return Err(anyhow!(
                                        "remote message `{message_id}` is not a command message"
                                    ));
                                }
                            }
                        } else {
                            if record.session.messages.is_empty() {
                                record.message_start_index = message_index;
                            }
                            let local_message_index = message_index
                                .checked_sub(record.message_start_index)
                                .ok_or_else(|| {
                                    anyhow!(
                                        "remote CommandUpdate index `{message_index}` predates the retained transcript window in session `{session_id}`"
                                    )
                                })?;
                            if local_message_index > record.session.messages.len() {
                                return Err(anyhow!(
                                    "remote CommandUpdate index `{message_index}` leaves a gap in session `{session_id}`"
                                ));
                            }
                            let message = Message::Command {
                                id: message_id.clone(),
                                timestamp: stamp_now(),
                                author: Author::Assistant,
                                command: command.clone(),
                                command_language: command_language.clone(),
                                output: output.clone(),
                                output_language: output_language.clone(),
                                status,
                            };
                            insert_message_on_record(record, local_message_index, message.clone());
                            (Some(message), message_index)
                        };
                        record.session.preview = preview.clone();
                        record.apply_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.clone(),
                        );
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (
                            record.session.id.clone(),
                            created_message,
                            applied_message_index,
                            session_message_count(record),
                            record.session.status,
                            record.mutation_stamp,
                        )
                    };
                    let revision = if created_message.is_some() {
                        self.commit_remote_delta_persisted_locked(&mut inner)?
                    } else {
                        self.commit_remote_streaming_delta_locked(
                            &mut inner,
                            remote_id,
                            remote_revision,
                            &remote_delta_replay_key,
                        )?
                    };
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        created_message,
                        applied_message_index,
                        message_count,
                        revision,
                        session_status,
                        session_mutation_stamp,
                    )
                };
                if let Some(message) = created_message {
                    self.publish_delta_locked(
                        &inner,
                        DeltaEvent::MessageCreated {
                            revision,
                            session_id: local_session_id,
                            message_id,
                            message_index: applied_message_index,
                            message_count,
                            message,
                            preview,
                            status: session_status,
                            session_queue: None,
                            session_mutation_stamp: Some(session_mutation_stamp),
                            session_seq: remote_session_seq,
                            body_seq_epoch: remote_sequence_epoch,
                        },
                    );
                } else {
                    self.publish_delta_locked(
                        &inner,
                        DeltaEvent::CommandUpdate {
                            revision,
                            session_id: local_session_id,
                            message_id,
                            message_index: applied_message_index,
                            message_count,
                            command,
                            command_language,
                            output,
                            output_language,
                            status,
                            preview,
                            session_mutation_stamp: Some(session_mutation_stamp),
                            session_seq: remote_session_seq,
                            body_seq_epoch: remote_sequence_epoch,
                        },
                    );
                }
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::ParallelAgentsUpdate {
                agents,
                message_count: remote_message_count,
                message_id,
                message_index,
                preview,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                session_seq: remote_session_seq,
                body_seq_epoch: remote_sequence_epoch,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                if message_index >= usize::try_from(remote_message_count).unwrap_or(usize::MAX) {
                    return Err(anyhow!(
                        "remote ParallelAgentsUpdate index `{message_index}` is outside messageCount `{remote_message_count}` for session `{session_id}`"
                    ));
                }
                let hydration_outcome = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_session_mutation_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self.should_skip_delta_after_remote_hydration(
                    hydration_outcome,
                    &remote_delta_replay_key,
                ) {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (
                    local_session_id,
                    created_message,
                    applied_message_index,
                    message_count,
                    revision,
                    session_status,
                    session_mutation_stamp,
                ) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let (
                        local_session_id,
                        created_message,
                        applied_message_index,
                        message_count,
                        session_status,
                        session_mutation_stamp,
                    ) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        record.ensure_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.as_deref(),
                        )?;
                        let (created_message, applied_message_index) = if let Some(existing_index) =
                            message_index_on_record(record, &message_id)
                        {
                            let Some(message) = record.session.messages.get_mut(existing_index)
                            else {
                                return Err(anyhow!(
                                    "remote message index `{existing_index}` is out of bounds"
                                ));
                            };
                            match message {
                                Message::ParallelAgents {
                                    agents: existing_agents,
                                    ..
                                } => {
                                    *existing_agents = agents.clone();
                                    (None, global_message_index(record, existing_index))
                                }
                                _ => {
                                    return Err(anyhow!(
                                        "remote message `{message_id}` is not a parallel-agents message"
                                    ));
                                }
                            }
                        } else {
                            if record.session.messages.is_empty() {
                                record.message_start_index = message_index;
                            }
                            let local_message_index = message_index
                                .checked_sub(record.message_start_index)
                                .ok_or_else(|| {
                                    anyhow!(
                                        "remote ParallelAgentsUpdate index `{message_index}` predates the retained transcript window in session `{session_id}`"
                                    )
                                })?;
                            if local_message_index > record.session.messages.len() {
                                return Err(anyhow!(
                                    "remote ParallelAgentsUpdate index `{message_index}` leaves a gap in session `{session_id}`"
                                ));
                            }
                            let message = Message::ParallelAgents {
                                id: message_id.clone(),
                                timestamp: stamp_now(),
                                author: Author::Assistant,
                                agents: agents.clone(),
                            };
                            insert_message_on_record(record, local_message_index, message.clone());
                            (Some(message), message_index)
                        };
                        record.session.preview = preview.clone();
                        record.apply_remote_body_sequence(
                            remote_session_seq,
                            remote_sequence_epoch.clone(),
                        );
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (
                            record.session.id.clone(),
                            created_message,
                            applied_message_index,
                            session_message_count(record),
                            record.session.status,
                            record.mutation_stamp,
                        )
                    };
                    let revision = if created_message.is_some() {
                        self.commit_remote_delta_persisted_locked(&mut inner)?
                    } else {
                        self.commit_remote_streaming_delta_locked(
                            &mut inner,
                            remote_id,
                            remote_revision,
                            &remote_delta_replay_key,
                        )?
                    };
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        created_message,
                        applied_message_index,
                        message_count,
                        revision,
                        session_status,
                        session_mutation_stamp,
                    )
                };
                if let Some(message) = created_message {
                    self.publish_delta_locked(
                        &inner,
                        DeltaEvent::MessageCreated {
                            revision,
                            session_id: local_session_id,
                            message_id,
                            message_index: applied_message_index,
                            message_count,
                            message,
                            preview,
                            status: session_status,
                            session_queue: None,
                            session_mutation_stamp: Some(session_mutation_stamp),
                            session_seq: remote_session_seq,
                            body_seq_epoch: remote_sequence_epoch,
                        },
                    );
                } else {
                    self.publish_delta_locked(
                        &inner,
                        DeltaEvent::ParallelAgentsUpdate {
                            revision,
                            session_id: local_session_id,
                            message_id,
                            message_index: applied_message_index,
                            message_count,
                            agents,
                            preview,
                            session_mutation_stamp: Some(session_mutation_stamp),
                            session_seq: remote_session_seq,
                            body_seq_epoch: remote_sequence_epoch,
                        },
                    );
                }
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::TestRunCardUpdated {
                session_id,
                message_id,
                message_count: remote_message_count,
                run,
                preview,
                session_seq,
                body_seq_epoch,
                session_mutation_stamp: remote_stamp,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                let hydration = self.hydrate_unloaded_remote_session_for_delta(
                    remote_id,
                    &session_id,
                    authority_generation,
                    remote_revision,
                    RemoteDeltaHydrationExpectation {
                        message_count: remote_message_count,
                        session_mutation_stamp: remote_stamp,
                    },
                    expected_remote,
                    expected_connection,
                    expected_state_continuity_generation,
                )?;
                if self
                    .should_skip_delta_after_remote_hydration(hydration, &remote_delta_replay_key)
                {
                    return Ok(());
                }
                // Enqueued under the lock that committed it, as every delta is.
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (local_session_id, message_index, message_count, stamp, revision) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let record = inner
                        .session_mut_by_index(index)
                        .expect("valid session index");
                    record.ensure_remote_body_sequence(session_seq, body_seq_epoch.as_deref())?;
                    let local_index = message_index_on_record(record, &message_id)
                        .ok_or_else(|| anyhow!("remote test-run card `{message_id}` not found"))?;
                    match &mut record.session.messages[local_index] {
                        Message::TestRun { run: current, .. } => *current = run.clone(),
                        _ => {
                            return Err(anyhow!(
                                "remote message `{message_id}` is not a test-run card"
                            ));
                        }
                    }
                    record.session.preview = preview.clone();
                    record.apply_remote_body_sequence(session_seq, body_seq_epoch.clone());
                    if remote_stamp.is_some() {
                        record.session.session_mutation_stamp = remote_stamp;
                    }
                    let parts = (
                        record.session.id.clone(),
                        global_message_index(record, local_index),
                        session_message_count(record),
                        record.mutation_stamp,
                    );
                    let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (parts.0, parts.1, parts.2, parts.3, revision)
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::TestRunCardUpdated {
                        revision,
                        session_id: local_session_id,
                        message_id,
                        message_index,
                        message_count,
                        preview,
                        session_seq,
                        body_seq_epoch,
                        session_mutation_stamp: Some(stamp),
                        run,
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::ConversationMarkerCreated {
                marker,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                if marker.session_id != session_id {
                    return Err(anyhow!(
                        "remote marker payload session id `{}` did not match event id `{session_id}`",
                        marker.session_id
                    ));
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (local_session_id, localized_marker, revision, session_mutation_stamp) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let local_session_id = inner.sessions[index].session.id.clone();
                    let localized_marker =
                        localize_remote_conversation_marker(marker, &local_session_id).map_err(
                            |err| anyhow!("remote marker color was invalid: {}", err.message),
                        )?;
                    let session_mutation_stamp = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        if let Some(existing_index) = record
                            .session
                            .markers
                            .iter()
                            .position(|entry| entry.id == localized_marker.id)
                        {
                            record.session.markers[existing_index] = localized_marker.clone();
                        } else {
                            record.session.markers.push(localized_marker.clone());
                        }
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        record.mutation_stamp
                    };
                    let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        localized_marker,
                        revision,
                        session_mutation_stamp,
                    )
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::ConversationMarkerCreated {
                        revision,
                        session_id: local_session_id,
                        marker: localized_marker,
                        session_mutation_stamp: Some(session_mutation_stamp),
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::ConversationMarkerUpdated {
                marker,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                if marker.session_id != session_id {
                    return Err(anyhow!(
                        "remote marker payload session id `{}` did not match event id `{session_id}`",
                        marker.session_id
                    ));
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let (local_session_id, localized_marker, revision, session_mutation_stamp) = {
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let local_session_id = inner.sessions[index].session.id.clone();
                    let localized_marker =
                        localize_remote_conversation_marker(marker, &local_session_id).map_err(
                            |err| anyhow!("remote marker color was invalid: {}", err.message),
                        )?;
                    let session_mutation_stamp = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        if let Some(existing_index) = record
                            .session
                            .markers
                            .iter()
                            .position(|entry| entry.id == localized_marker.id)
                        {
                            record.session.markers[existing_index] = localized_marker.clone();
                        } else {
                            record.session.markers.push(localized_marker.clone());
                        }
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        record.mutation_stamp
                    };
                    let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    (
                        local_session_id,
                        localized_marker,
                        revision,
                        session_mutation_stamp,
                    )
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::ConversationMarkerUpdated {
                        revision,
                        session_id: local_session_id,
                        marker: localized_marker,
                        session_mutation_stamp: Some(session_mutation_stamp),
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::ConversationMarkerDeleted {
                marker_id,
                session_id,
                session_mutation_stamp: remote_session_mutation_stamp,
                ..
            } => {
                if skip_ignored_non_native_session(&session_id)? {
                    return Ok(());
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some((local_session_id, revision, session_mutation_stamp)) = ({
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_session_applied_delta_revision(
                        remote_id,
                        &session_id,
                        remote_revision,
                    ) {
                        return Ok(());
                    }
                    let index = inner
                        .find_remote_session_index(remote_id, &session_id)
                        .ok_or_else(|| anyhow!("remote session `{session_id}` not found"))?;
                    let existing_index = inner.sessions[index]
                        .session
                        .markers
                        .iter()
                        .position(|entry| entry.id == marker_id);
                    let Some(existing_index) = existing_index else {
                        self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                        inner.note_remote_applied_revision(remote_id, remote_revision);
                        drop(inner);
                        self.note_remote_applied_delta_replay(&remote_delta_replay_key);
                        return Ok(());
                    };
                    let (local_session_id, session_mutation_stamp) = {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("session index should be valid");
                        let local_session_id = record.session.id.clone();
                        record.session.markers.remove(existing_index);
                        if remote_session_mutation_stamp.is_some() {
                            record.session.session_mutation_stamp = remote_session_mutation_stamp;
                        }
                        (local_session_id, record.mutation_stamp)
                    };
                    let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                    inner.note_remote_applied_revision(remote_id, remote_revision);
                    Some((local_session_id, revision, session_mutation_stamp))
                }) else {
                    drop(inner);
                    self.note_remote_applied_delta_replay(&remote_delta_replay_key);
                    return Ok(());
                };
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::ConversationMarkerDeleted {
                        revision,
                        session_id: local_session_id,
                        marker_id,
                        session_mutation_stamp: Some(session_mutation_stamp),
                    },
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::OrchestratorsUpdated {
                orchestrators,
                sessions,
                ..
            } => {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some((revision, localized_orchestrators)) = ({
                    ensure_expected_route(&mut inner)?;
                    if inner.should_skip_remote_applied_delta_revision(remote_id, remote_revision) {
                        return Ok(());
                    }
                    let local_project_ids_by_remote_project_id =
                        remote_project_id_map(&inner, remote_id);
                    let remote_sessions_by_id = (!sessions.is_empty()).then(|| {
                        sessions
                            .iter()
                            .filter(|session| session.remote_id.is_none())
                            .map(|session| (session.id.as_str(), session))
                            .collect::<HashMap<_, _>>()
                    });
                    let rollback_state = (
                        inner.next_session_number,
                        inner.sessions.clone(),
                        inner.orchestrator_instances.clone(),
                    );
                    let before_orchestrator_sessions = inner.sessions.len();
                    let mut mutated = match sync_remote_orchestrators_inner(
                        &mut inner,
                        remote_id,
                        &orchestrators,
                        &local_project_ids_by_remote_project_id,
                        remote_sessions_by_id.as_ref(),
                    ) {
                        Ok(changed) => {
                            for index in before_orchestrator_sessions..inner.sessions.len() {
                                let record = &mut inner.sessions[index];
                                if record.remote_id.as_deref() == Some(remote_id) {
                                    note_engram_remote_writer_resolution(
                                        record,
                                        writer_process,
                                        &writer_workdirs,
                                    );
                                }
                            }
                            changed
                        }
                        Err(err) => {
                            inner.next_session_number = rollback_state.0;
                            inner.sessions = rollback_state.1;
                            inner.orchestrator_instances = rollback_state.2.into();
                            return Err(err);
                        }
                    };
                    // Orchestrator localization only resolves existing proxy IDs.
                    // Adopt the supplied classification without replacing their
                    // cached metadata or transcript.
                    for summary in &sessions {
                        if summary.remote_id.is_some() {
                            inner.note_remote_ignored_non_native_session(remote_id, &summary.id);
                            continue;
                        }
                        inner.note_remote_confirmed_native_session(remote_id, &summary.id);
                        if inner.should_skip_remote_session_applied_delta_revision(
                            remote_id,
                            &summary.id,
                            remote_revision,
                        ) {
                            continue;
                        }
                        let Some(index) = inner.find_remote_session_index(remote_id, &summary.id)
                        else {
                            continue;
                        };
                        let classified = summary.is_delegation_child_for_mirror();
                        let session = &mut inner.sessions[index].session;
                        if session.mirrored_delegation_child != classified {
                            session.mirrored_delegation_child = classified;
                            inner.stamp_session_at_index(index);
                            mutated = true;
                        }
                    }
                    if !mutated {
                        self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                        inner.note_remote_applied_revision(remote_id, remote_revision);
                        None
                    } else {
                        let revision = self.commit_remote_delta_persisted_locked(&mut inner)?;
                        inner.note_remote_applied_revision(remote_id, remote_revision);
                        Some((revision, inner.orchestrator_instances.clone()))
                    }
                }) else {
                    drop(inner);
                    self.note_remote_applied_delta_replay(&remote_delta_replay_key);
                    return Ok(());
                };
                self.publish_local_ui_orchestrators_updated(
                    &inner,
                    revision,
                    localized_orchestrators,
                );
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::CodexUpdated {
                revision: _,
                codex: _,
            } => {
                // CodexState is process-global runtime metadata, not localized
                // remote proxy state. Mark the remote revision consumed for
                // monotonicity, but intentionally do not fold the Codex payload
                // into local state; this watermark means "consumed" for this
                // informational variant, not "reflected in the proxy model".
                #[cfg(test)]
                self.remote_registry
                    .run_test_before_remote_informational_delta_watermark();
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                ensure_expected_route(&mut inner)?;
                if inner.should_skip_remote_applied_delta_revision(remote_id, remote_revision) {
                    return Ok(());
                }
                self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                inner.note_remote_applied_revision(remote_id, remote_revision);
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
            DeltaEvent::DelegationCreated { .. }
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
            | DeltaEvent::TestRunWaitResumeDispatchFailed { .. } => {
                // Delegations are local parent/child session relationships.
                // Cross-machine delegation is a non-goal for this phase, so
                // consume the remote revision without mirroring the payload.
                // Test runs are indexed from this host's own disk; a remote's
                // runs are not mirrored in slice 1. A remote's card update is
                // not yet mirrored into the proxied transcript either: the
                // card shows its created snapshot until the session is
                // hydrated again (docs/features/test-runs.md, Card updates).
                #[cfg(test)]
                self.remote_registry
                    .run_test_before_remote_informational_delta_watermark();
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                ensure_expected_route(&mut inner)?;
                if inner.should_skip_remote_applied_delta_revision(remote_id, remote_revision) {
                    return Ok(());
                }
                self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
                inner.note_remote_applied_revision(remote_id, remote_revision);
                drop(inner);
                self.note_remote_applied_delta_replay(&remote_delta_replay_key);
            }
        }
        Ok(())
    }
}
