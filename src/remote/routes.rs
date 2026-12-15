// Remote HTTP routes — AppState methods that proxy local API calls to
// another termal backend when the target session/project/orchestrator
// lives on a remote rather than in-process.
//
// Proxy pattern. Every inbound route first asks `remote_*_target` /
// `remote_scope_for_request` whether the caller's target belongs to a
// remote. If so the route forwards via this module instead of mutating
// local state directly, then reconciles the local proxy record from the
// response; otherwise it falls through to the local handler.
//
// Transport. Each active remote has a dedicated ssh `-L` forward onto a
// local port (allocated in src/remote/ssh.rs). The
// `BlockingHttpClientHandle` on `RemoteRegistry` issues blocking requests
// to `http://127.0.0.1:<forwarded_port>/api/...` and openssh tunnels them
// to the remote termal's http server on REMOTE_SERVER_PORT — the remote
// serves the same `/api` surface and does not know it is being proxied.
//
// Scoping. `RemoteScope { remote, remote_session_id?, remote_project_id? }`
// travels with every proxied call; `apply_remote_scope_to_query` /
// `apply_remote_scope_to_body` (src/remote/ssh.rs) splice it into a
// `sessionId` / `projectId` query parameter or JSON body field before
// the request goes out. `RemoteSessionTarget`, `RemoteOrchestratorTarget`,
// `RemoteProjectBinding` (src/remote/mod.rs) are the narrower variants.
//
// State sync. State-mutating routes return a `StateResponse`;
// `sync_remote_state_for_target` / `apply_remote_state_snapshot` fold
// those into local state only when the remote revision is newer, then
// persist + publish. Out-of-band, `restore_remote_event_bridges` (called
// on boot) and `RemoteRegistry::start_event_bridge_by_id` spawn a long-running
// thread per remote that opens `/api/events` and feeds it to
// `process_remote_event_stream` in src/remote/sync.rs; that fan-out
// calls back into `apply_remote_state_snapshot` here and
// `apply_remote_delta_event` in src/remote/delta_apply.rs;
// `resync_remote_state_snapshot_with_authority` (src/remote/sync.rs) is the recovery path
// when a delta fails or an SSE-fallback flag is set.
//
// Timeouts. Most calls use REMOTE_REQUEST_TIMEOUT (30s). Terminal streams
// and `/api/events` reads use `request_without_timeout`; terminal command
// paths use REMOTE_TERMINAL_COMMAND_TIMEOUT; `remote_post_json_with_timeout`
// lets a caller pick its own budget.
//
// Errors. `decode_remote_json` (src/remote/ssh.rs) caps response reads at
// MAX_REMOTE_ERROR_BODY_BYTES and runs bodies through
// `sanitize_remote_error_body` before folding into `ApiError`, so hostile
// or oversized remote responses cannot flood local logs or ui toasts.
//
// Cross-references: src/remote/mod.rs (RemoteRegistry, RemoteConnection,
// BlockingHttpClientHandle, scope + target/binding types); src/remote/ssh.rs
// (ssh argv, validators, decode_remote_json, apply_remote_scope_to_*);
// src/remote/sync.rs (remote → local application + event stream);
// src/remote/terminal.rs (terminal stream forwarding); src/tests/remote.rs
// (pin tests).

use crate::engram::turn_checks::{
    EngramWriterAct, capture_engram_remote_writer_mark, engram_has_open_writer_checks,
    engram_writer_status_in_turn, mark_engram_remote_writer, note_engram_remote_writer_resolution,
    same_writer_process,
};
use crate::messages::session_message_count;
use crate::paths::normalize_optional_identifier;
use crate::remote::RemoteCreateMissingProjectStatus;
use crate::remote::delta_apply::remote_message_writer_act;
use crate::remote::ids::LocalProjectId;
use crate::remote::{
    REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST, REMOTE_CONNECTION_CHANGED_DURING_CREATE,
    REMOTE_PROJECT_BINDING_CHANGED_DURING_CREATE, RemoteAuthorityApplyError,
    remote_create_authority_error, same_remote_routing_config,
};
use crate::remote::{
    REMOTE_REQUEST_TIMEOUT, REMOTE_STREAM_LIVE, REMOTE_STREAM_PENDING, RemoteConnection,
    RemoteOrchestratorTarget, RemoteProjectBinding, RemoteRequestLease, RemoteScope,
    RemoteSessionTarget, RemoteStreamingResponse,
};
use crate::remote::{
    RemoteSnapshotApplyMode, RemoteSnapshotApplyOutcome, apply_remote_session_to_record,
    apply_remote_state_if_newer_locked, delta_event_revision, local_project_id_for_remote_project,
    note_remote_applied_state_snapshot_revision, remote_delta_session_transcript_metadata,
    remote_project_id_map,
};
use crate::remote::{
    apply_remote_scope_to_body, apply_remote_scope_to_query, encode_uri_component,
    validate_remote_connection_config,
};
use crate::session::normalize_body_sequence_pair;
use crate::state::{
    AppState, RemoteDeltaHydrationKey, RemoteDeltaReplayKey, RemoteDeltaReplayPayload,
    SESSION_TAIL_HYDRATION_MAX_MESSAGES, SessionRecord, is_recoverable_remote_tail_miss,
};
use crate::turns::{LOCAL_REMOTE_ID, RemoteConfig};
use crate::wire::{
    ApiError, CommandStatus, CreateProjectResponse, DeltaEvent, Message, Session,
    SessionHistoryResponse, SessionResponse, SessionStatus, StateResponse, StateSessionSummary,
};
use anyhow::{Result, anyhow};
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// An admitted tail can contain a newly appended action, an update to a
/// retained action, or a bounded window (`start > 0`) that advances the
/// session's body sequence (in the same epoch) or omits newly appended messages
/// (`start > prior_count`) without showing every message it skips. Remote-wide
/// revision and metadata stamps are never evidence of a write; different epochs
/// or an absent prior sequence are not comparable under this rule.
fn remote_tail_body_seq_advanced(record: &SessionRecord, session: &Session) -> bool {
    let prior_body_seq = record
        .body_sequence
        .remote_applied
        .or(record.session.body_seq);
    let prior_body_epoch = record
        .body_sequence
        .remote_epoch
        .as_deref()
        .or(record.session.body_seq_epoch.as_deref());
    match (
        prior_body_seq,
        prior_body_epoch,
        session.body_seq,
        session.body_seq_epoch.as_deref(),
    ) {
        (Some(prev), Some(prev_epoch), Some(next), Some(next_epoch)) => {
            prev_epoch == next_epoch && next > prev
        }
        _ => false,
    }
}

fn remote_tail_skips_unaccounted_progress(record: &SessionRecord, session: &Session) -> bool {
    let prior_count = session_message_count(record) as usize;
    let start = (session.message_count as usize).saturating_sub(session.messages.len());
    if start == 0 {
        return false;
    }
    if start > prior_count {
        return true;
    }
    remote_tail_body_seq_advanced(record, session)
}

fn remote_tail_writer_act(
    record: &SessionRecord,
    session: &Session,
) -> Option<EngramWriterAct<'static>> {
    let prior_count = session_message_count(record) as usize;
    let start = (session.message_count as usize).saturating_sub(session.messages.len());
    let body_seq_advanced = remote_tail_body_seq_advanced(record, session);
    session
        .messages
        .iter()
        .enumerate()
        .find_map(|(offset, message)| {
            let act = remote_message_writer_act(message)?;
            let index = start + offset;
            if index >= prior_count {
                return Some(act);
            }
            match index
                .checked_sub(record.message_start_index)
                .and_then(|local| record.session.messages.get(local))
            {
                Some(previous) => remote_writer_message_changed(previous, message).then_some(act),
                None => body_seq_advanced.then_some(act),
            }
        })
        .or_else(|| {
            remote_tail_skips_unaccounted_progress(record, session)
                .then_some(EngramWriterAct::RemoteTranscriptAdvance)
        })
}

fn remote_writer_message_changed(previous: &Message, incoming: &Message) -> bool {
    if previous.id() != incoming.id() {
        return true;
    }
    match (previous, incoming) {
        (
            Message::Command {
                command: a,
                output: a_out,
                status: a_status,
                ..
            },
            Message::Command {
                command: b,
                output: b_out,
                status: b_status,
                ..
            },
        ) => (a, a_out, a_status) != (b, b_out, b_status),
        (
            Message::Diff {
                change_set_id: a_set,
                file_path: a_path,
                diff: a_diff,
                change_type: a_type,
                ..
            },
            Message::Diff {
                change_set_id: b_set,
                file_path: b_path,
                diff: b_diff,
                change_type: b_type,
                ..
            },
        ) => (a_set, a_path, a_diff, a_type) != (b_set, b_path, b_diff, b_type),
        (Message::FileChanges { files: a, .. }, Message::FileChanges { files: b, .. }) => {
            a.len() != b.len()
                || a.iter()
                    .zip(b)
                    .any(|(a, b)| a.path != b.path || a.kind != b.kind)
        }
        _ => true,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RemoteDeltaHydrationExpectation {
    pub(crate) message_count: u32,
    pub(crate) session_mutation_stamp: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemoteDeltaHydrationOutcome {
    Continue,
    SkipApplied,
    SkipInFlight,
}

pub(crate) struct RemoteDeltaHydrationInFlightGuard {
    pub(crate) in_flight: Arc<Mutex<HashSet<RemoteDeltaHydrationKey>>>,
    pub(crate) key: RemoteDeltaHydrationKey,
}

impl Drop for RemoteDeltaHydrationInFlightGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .expect("remote delta hydration mutex poisoned")
            .remove(&self.key);
    }
}

impl AppState {
    // -- event bridge lifecycle --

    /// Re-opens an event bridge to every remote that currently owns a local
    /// proxy session. Called once at boot after the persisted state is
    /// loaded so inbound SSE deltas keep flowing without waiting for a
    /// first outbound request to touch each remote.
    pub(crate) fn restore_remote_event_bridges(&self) {
        let mut remote_ids = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .sessions
                .iter()
                .filter_map(|record| record.remote_id.as_deref())
                // Persisted sessions can outlive a removed remote. They remain
                // visible as detached history, but no bridge can be restored
                // until settings define that authority again.
                .filter(|remote_id| inner.find_remote(remote_id).is_some())
                .map(str::to_owned)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        };
        remote_ids.sort();

        for remote_id in remote_ids {
            self.start_remote_event_bridge_by_id(&remote_id);
        }
    }

    /// Starts the event bridge from the current settings-owned configuration.
    ///
    /// Remote operations can retain a config snapshot while network I/O is in
    /// flight. Resolving by id here prevents bridge startup from reintroducing
    /// a stale endpoint after a concurrent settings update.
    pub(crate) fn start_remote_event_bridge_by_id(&self, remote_id: &str) {
        self.remote_registry
            .start_event_bridge_by_id(self.clone(), remote_id);
    }

    /// Starts a bridge only if the decoded response's exact connection still
    /// owns routing authority. Create flows use this instead of resolving by
    /// id so a response from endpoint A cannot accidentally claim endpoint B.
    pub(crate) fn start_remote_event_bridge_for_lease(
        &self,
        lease: &RemoteRequestLease,
    ) -> Result<(), ApiError> {
        self.remote_registry
            .start_event_bridge_for_lease(self.clone(), lease)
    }

    // -- scope resolution --
    // Turn local identifiers into `RemoteSessionTarget` /
    // `RemoteOrchestratorTarget` / `RemoteScope` (or `None` if the target
    // lives locally), looking up the associated `RemoteConfig` and the
    // `remote_session_id` / `remote_orchestrator_id` recorded on the local
    // proxy record. These are the first call every proxy method makes.

    /// Resolves a local session id to its remote counterpart, returning
    /// `None` if the session has no `remote_id`/`remote_session_id` and
    /// therefore lives locally. Errors only if the local session or the
    /// remote config itself is missing.
    pub(crate) fn remote_session_target(
        &self,
        session_id: &str,
    ) -> Result<Option<RemoteSessionTarget>, ApiError> {
        let (remote_id, remote_session_id) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let record = &inner.sessions[index];
            let Some((remote_id, remote_session_id)) = record
                .remote_proxy_identity()
                .map_err(|err| ApiError::internal(format!("invalid session proxy: {err:#}")))?
            else {
                return Ok(None);
            };
            (remote_id.to_owned(), remote_session_id.to_owned())
        };
        let remote = self.lookup_remote_config(&remote_id)?;
        Ok(Some(RemoteSessionTarget {
            local_session_id: session_id.to_owned(),
            remote,
            remote_session_id,
        }))
    }

    /// Mirror of `remote_session_target` for orchestrator instances.
    pub(crate) fn remote_orchestrator_target(
        &self,
        instance_id: &str,
    ) -> Result<Option<RemoteOrchestratorTarget>, ApiError> {
        let (remote_id, remote_orchestrator_id) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let instance = inner
                .orchestrator_instances
                .iter()
                .find(|instance| instance.id == instance_id)
                .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
            let Some(remote_id) = instance.remote_id.clone() else {
                return Ok(None);
            };
            let Some(remote_orchestrator_id) = instance.remote_orchestrator_id.clone() else {
                return Ok(None);
            };
            (remote_id, remote_orchestrator_id)
        };
        let remote = self.lookup_remote_config(&remote_id)?;
        Ok(Some(RemoteOrchestratorTarget {
            local_instance_id: instance_id.to_owned(),
            remote,
            remote_orchestrator_id,
        }))
    }

    /// Peeks whether a terminal request with the given identifiers would
    /// resolve to a remote scope, using only in-memory state (no network
    /// I/O). Callers use this to decide which concurrency semaphore to
    /// acquire before invoking `remote_scope_for_request`, which can
    /// otherwise trigger `ensure_remote_project_binding`'s unbounded
    /// `POST /api/projects` call outside the 429 rate limit on a burst of
    /// first-time remote terminal requests.
    pub(crate) fn terminal_request_is_remote(
        &self,
        session_id: Option<&str>,
        project_id: Option<&str>,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        if let Some(session_id) = normalize_optional_identifier(session_id) {
            if let Some(index) = inner.find_session_index(session_id) {
                let record = &inner.sessions[index];
                // This is only a semaphore-selection hint. Invalid identities
                // deliberately choose the local permit here; the subsequent
                // authoritative resolver rejects them with a typed error.
                if record.is_remote_proxy() {
                    return true;
                }
            }
        }

        if let Some(project_id) = normalize_optional_identifier(project_id) {
            if let Some(project) = inner.find_project(project_id) {
                if project.remote_id != LOCAL_REMOTE_ID {
                    return true;
                }
            }
        }

        false
    }

    /// Generic target resolver used by routes that accept either a session
    /// id or a project id (terminal endpoints, some diagnostics). Prefers
    /// the session's remote when both are provided and, for project-only
    /// requests, calls `ensure_remote_project_binding` which may issue a
    /// `POST /api/projects` if this is the first time the project is being
    /// bound on this remote — callers on a hot path should gate that with
    /// `terminal_request_is_remote` first.
    pub(crate) fn remote_scope_for_request(
        &self,
        session_id: Option<&str>,
        project_id: Option<&str>,
    ) -> Result<Option<RemoteScope>, ApiError> {
        if let Some(session_id) = normalize_optional_identifier(session_id) {
            if let Some(target) = self.remote_session_target(session_id)? {
                return Ok(Some(RemoteScope {
                    remote: target.remote,
                    remote_project_id: None,
                    remote_session_id: Some(target.remote_session_id),
                }));
            }
        }

        if let Some(project_id) = normalize_optional_identifier(project_id) {
            if let Some(binding) = self.ensure_remote_project_binding(project_id)? {
                return Ok(Some(RemoteScope {
                    remote: binding.remote,
                    remote_project_id: Some(binding.remote_project_id),
                    remote_session_id: None,
                }));
            }
        }

        Ok(None)
    }

    // -- scoped http proxy helpers --
    // Thin wrappers around `RemoteRegistry::request_json` that splice the
    // active `RemoteScope` into the query string (GET/DELETE/some PUTs) or
    // body object (POST/PUT) via `apply_remote_scope_to_*` before sending.
    // All default to REMOTE_REQUEST_TIMEOUT; `_with_timeout` overrides it,
    // `_response_without_timeout` returns the raw response so long-running
    // bodies (streams, events) can be read incrementally.

    pub(crate) fn remote_get_json<T: DeserializeOwned>(
        &self,
        scope: &RemoteScope,
        path: &str,
        mut query: Vec<(String, String)>,
    ) -> Result<T, ApiError> {
        apply_remote_scope_to_query(scope, &mut query);
        self.remote_registry
            .request_json(&scope.remote, Method::GET, path, &query, None)
    }

    pub(crate) fn remote_post_json<T: DeserializeOwned>(
        &self,
        scope: &RemoteScope,
        path: &str,
        body: Value,
    ) -> Result<T, ApiError> {
        self.remote_registry.request_json(
            &scope.remote,
            Method::POST,
            path,
            &[],
            Some(apply_remote_scope_to_body(scope, body)),
        )
    }

    pub(crate) fn remote_post_json_with_timeout<T: DeserializeOwned>(
        &self,
        scope: &RemoteScope,
        path: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<T, ApiError> {
        self.remote_registry.request_json_with_timeout(
            &scope.remote,
            Method::POST,
            path,
            &[],
            Some(apply_remote_scope_to_body(scope, body)),
            timeout,
        )
    }

    pub(crate) fn remote_post_response_without_timeout(
        &self,
        scope: &RemoteScope,
        path: &str,
        body: Value,
    ) -> Result<RemoteStreamingResponse, ApiError> {
        self.remote_registry.request_without_timeout(
            &scope.remote,
            Method::POST,
            path,
            &[],
            Some(apply_remote_scope_to_body(scope, body)),
        )
    }

    pub(crate) fn remote_put_json<T: DeserializeOwned>(
        &self,
        scope: &RemoteScope,
        path: &str,
        body: Value,
    ) -> Result<T, ApiError> {
        self.remote_registry.request_json(
            &scope.remote,
            Method::PUT,
            path,
            &[],
            Some(apply_remote_scope_to_body(scope, body)),
        )
    }

    // -- remote config + project binding --
    // Helpers for finding a `RemoteConfig` by id and lazily creating the
    // paired remote project (when a local project first needs a remote
    // counterpart) so subsequent proxy calls can use `remote_project_id`.

    pub(crate) fn lookup_remote_config(&self, remote_id: &str) -> Result<RemoteConfig, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_remote(remote_id)
            .cloned()
            .ok_or_else(|| ApiError::bad_request(format!("unknown remote `{remote_id}`")))
    }

    /// Returns the `RemoteProjectBinding` for a local project, creating the
    /// remote project via `POST /api/projects` and persisting the
    /// `remote_project_id` on the local record if one does not yet exist.
    /// Returns `None` for local-only projects (those with
    /// `remote_id == LOCAL_REMOTE_ID`).
    pub(crate) fn ensure_remote_project_binding(
        &self,
        project_id: &str,
    ) -> Result<Option<RemoteProjectBinding>, ApiError> {
        self.ensure_remote_project_binding_with_missing_status(
            project_id,
            RemoteCreateMissingProjectStatus::NotFound,
        )
    }

    pub(crate) fn ensure_remote_project_binding_with_missing_status(
        &self,
        project_id: &str,
        missing_project_status: RemoteCreateMissingProjectStatus,
    ) -> Result<Option<RemoteProjectBinding>, ApiError> {
        let project = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_project(project_id).cloned().ok_or_else(|| {
                missing_project_status.error(format!("unknown project `{project_id}`"))
            })?
        };
        if project.remote_id == LOCAL_REMOTE_ID {
            return Ok(None);
        }

        let remote = self.lookup_remote_config(&project.remote_id)?;
        validate_remote_connection_config(&remote)?;
        if let Some(remote_project_id) = project.remote_project_id.clone() {
            #[cfg(test)]
            self.remote_registry
                .run_test_before_existing_remote_project_revalidation();
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let current_project = inner.find_project(project_id).ok_or_else(|| {
                missing_project_status.error(format!("unknown project `{project_id}`"))
            })?;
            if current_project.remote_id != project.remote_id
                || current_project.remote_project_id.as_deref() != Some(remote_project_id.as_str())
            {
                return Err(ApiError::conflict(
                    REMOTE_PROJECT_BINDING_CHANGED_DURING_CREATE,
                ));
            }
            let current_remote = inner
                .find_remote(&current_project.remote_id)
                .cloned()
                .ok_or_else(|| {
                    ApiError::bad_request(format!("unknown remote `{}`", current_project.remote_id))
                })?;
            validate_remote_connection_config(&current_remote)?;
            let binding = RemoteProjectBinding {
                local_project_id: current_project.id.clone(),
                remote: current_remote,
                remote_project_id: remote_project_id.clone(),
            };
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to retry remote project binding persistence: {err:#}"
                    ))
                })?;
            return Ok(Some(binding));
        }

        let (response, response_lease): (CreateProjectResponse, RemoteRequestLease) = self
            .remote_registry
            .request_project_with_lease(
                &remote,
                Method::POST,
                "/api/projects",
                &[],
                Some(json!({
                    "name": project.name,
                    "rootPath": project.root_path,
                    "remoteId": LOCAL_REMOTE_ID,
                })),
            )
            .map_err(remote_create_authority_error)?;

        let response_remote_project_id = response.project_id;
        let (remote, remote_project_id) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            self.ensure_remote_create_request_current_locked(&mut inner, &response_lease)?;
            let current_remote = inner
                .find_remote(&remote.id)
                .cloned()
                .ok_or_else(|| ApiError::bad_request(format!("unknown remote `{}`", remote.id)))?;
            if !same_remote_routing_config(&current_remote, &remote) {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_DURING_CREATE));
            }
            let index = inner
                .projects
                .iter()
                .position(|candidate| candidate.id == project.id)
                .ok_or_else(|| {
                    missing_project_status.error(format!("unknown project `{}`", project.id))
                })?;
            if inner.projects[index].remote_id != project.remote_id
                || inner.projects[index].root_path != project.root_path
            {
                return Err(ApiError::conflict(
                    REMOTE_PROJECT_BINDING_CHANGED_DURING_CREATE,
                ));
            }
            let remote_project_id = if let Some(existing) =
                inner.projects[index].remote_project_id.clone()
            {
                // First writer wins when duplicate lazy-binding requests race.
                // The later remote-side project may be orphaned, but local
                // authority must never oscillate between POST responses.
                self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to retry remote project binding persistence: {err:#}"
                        ))
                    })?;
                existing
            } else {
                inner.projects[index].remote_project_id = Some(response_remote_project_id.clone());
                self.commit_remote_localization_locked(&mut inner)
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to persist remote project binding: {err:#}"
                        ))
                    })?;
                response_remote_project_id
            };
            (current_remote, remote_project_id)
        };

        Ok(Some(RemoteProjectBinding {
            local_project_id: project.id,
            remote,
            remote_project_id,
        }))
    }
    // -- project + session + orchestrator creation proxies --
    // These handle the 'first touch' path: create the remote-side object
    // via POST, then upsert a local proxy record so subsequent lookups can
    // resolve through `remote_*_target`. Each one also kicks off or
    // reuses an event bridge on success so the newly-created entity's
    // deltas start streaming back.

    // -- session proxies --
    // One method per remote session route. The shape is uniform: resolve
    // the `RemoteSessionTarget`, forward the call, then fold the returned
    // `StateResponse` (when present) into local state via
    // `sync_remote_state_for_target`. Individual methods below are only
    // annotated when they deviate from that shape.

    /// Session-scoped counterpart to `apply_remote_state_snapshot`: folds
    /// a `StateResponse` returned from a remote session route into local
    /// state only if its revision is newer, persists the change, and
    /// records the applied remote revision. Used by most session proxies
    /// after they forward the call.
    pub(crate) fn sync_remote_state_for_target(
        &self,
        target: &RemoteSessionTarget,
        remote_state: StateResponse,
        response_lease: &RemoteRequestLease,
    ) -> Result<(), ApiError> {
        let mut writer_workdirs = self.prepare_engram_remote_snapshot_writers(
            &target.remote.id,
            &remote_state,
            Some(&target.remote_session_id),
            response_lease.writer_process.as_ref(),
        );
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let admitted_proof =
            self.admit_remote_request_writer_proof_locked(&mut inner, response_lease)?;
        writer_workdirs.set_admitted_foreign_proof(admitted_proof);
        self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to retry dirty remote state persistence: {err:#}"
                ))
            })?;
        if !apply_remote_state_if_newer_locked(
            &mut inner,
            &target.remote.id,
            &remote_state,
            Some(&target.remote_session_id),
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
            &writer_workdirs,
        )
        .is_applied()
        {
            return Ok(());
        }
        inner.note_remote_applied_revision(&target.remote.id, remote_state.revision);
        self.commit_remote_localization_locked(&mut inner)
            .map_err(|err| {
                ApiError::internal(format!("failed to persist remote state: {err:#}"))
            })?;
        Ok(())
    }

    fn command_status_replay_code(status: CommandStatus) -> u8 {
        match status {
            CommandStatus::Running => 0,
            CommandStatus::Success => 1,
            CommandStatus::Error => 2,
        }
    }

    fn session_status_replay_code(status: SessionStatus) -> u8 {
        match status {
            SessionStatus::Active => 0,
            SessionStatus::Idle => 1,
            SessionStatus::Approval => 2,
            SessionStatus::Error => 3,
            SessionStatus::Stopping => 4,
        }
    }

    pub(crate) fn remote_delta_payload_fingerprint<T: Serialize>(payload: &T) -> Option<String> {
        match serde_json::to_vec(payload) {
            Ok(encoded) => Some(format!("{:x}", Sha256::digest(encoded))),
            Err(err) => {
                eprintln!(
                    "remote delta replay> failed to fingerprint {} payload: {err}",
                    std::any::type_name::<T>()
                );
                None
            }
        }
    }

    fn remote_delta_session_projection(session: &StateSessionSummary) -> Option<(String, bool)> {
        let mut normalized = session.clone();
        // Keep whether the peer advertised this session as native (`None`) vs
        // non-native (`Some`), because ingress ignores non-native summaries
        // while normalizing away the peer's particular remote-id string.
        normalized.remote_id = normalized
            .remote_id
            .as_ref()
            .map(|_| "__non_native__".to_owned());
        // Classification travels beside the wire summary and so is not
        // included in its existing fingerprint.
        Some((
            Self::remote_delta_payload_fingerprint(&normalized)?,
            normalized.mirrored_delegation_child,
        ))
    }

    fn remote_delta_text_fingerprint(payload: &str) -> String {
        format!("{:x}", Sha256::digest(payload.as_bytes()))
    }

    /// Builds the exact replay-suppression key for one remote delta.
    ///
    /// Returns `None` when any payload field cannot be JSON-serialized. The
    /// monotonic `remote_applied_revisions` watermark remains the authoritative
    /// ordering defense, so the replay cache is safe to skip per delta.
    pub(crate) fn remote_delta_replay_key_for_generation(
        remote_id: &str,
        authority_generation: u64,
        event: &DeltaEvent,
    ) -> Option<RemoteDeltaReplayKey> {
        let payload = match event {
            DeltaEvent::SessionCreated {
                session_id,
                session,
                ..
            } => RemoteDeltaReplayPayload::SessionCreated {
                session_id: session_id.clone(),
                message_count: session.message_count,
                session_projection: Self::remote_delta_session_projection(session)?,
                session_mutation_stamp: session.session_mutation_stamp,
            },
            DeltaEvent::MessageCreated {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_queue,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::MessageCreated {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                message_fingerprint: Self::remote_delta_payload_fingerprint(message)?,
                preview_fingerprint: Self::remote_delta_text_fingerprint(preview),
                status: Self::session_status_replay_code(*status),
                session_queue_fingerprint: match session_queue {
                    Some(queue) => Some(Self::remote_delta_payload_fingerprint(queue)?),
                    None => None,
                },
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::MessageUpdated {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::MessageUpdated {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                message_fingerprint: Self::remote_delta_payload_fingerprint(message)?,
                preview_fingerprint: Self::remote_delta_text_fingerprint(preview),
                status: Self::session_status_replay_code(*status),
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::TextDelta {
                session_id,
                message_id,
                message_index,
                message_count,
                text_start_byte,
                delta,
                preview,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::TextDelta {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                text_start_byte: *text_start_byte,
                delta_fingerprint: Self::remote_delta_text_fingerprint(delta),
                preview_fingerprint: preview.as_deref().map(Self::remote_delta_text_fingerprint),
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::TextReplace {
                session_id,
                message_id,
                message_index,
                message_count,
                text,
                preview,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::TextReplace {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                text_fingerprint: Self::remote_delta_text_fingerprint(text),
                preview_fingerprint: preview.as_deref().map(Self::remote_delta_text_fingerprint),
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::CommandUpdate {
                session_id,
                message_id,
                message_index,
                message_count,
                command,
                command_language,
                output,
                output_language,
                status,
                preview,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::CommandUpdate {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                command_fingerprint: Self::remote_delta_text_fingerprint(command),
                command_language: command_language.clone(),
                output_fingerprint: Self::remote_delta_text_fingerprint(output),
                output_language: output_language.clone(),
                status: Self::command_status_replay_code(*status),
                preview_fingerprint: Self::remote_delta_text_fingerprint(preview),
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::ParallelAgentsUpdate {
                session_id,
                message_id,
                message_index,
                message_count,
                agents,
                preview,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::ParallelAgentsUpdate {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                // Parallel-agent deltas replace the displayed agent list as a
                // unit, so one list-level fingerprint captures order, add,
                // remove, and per-agent field changes without retaining text.
                agents_fingerprint: Self::remote_delta_payload_fingerprint(agents)?,
                preview_fingerprint: Self::remote_delta_text_fingerprint(preview),
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::TestRunCardUpdated {
                session_id,
                message_id,
                message_index,
                message_count,
                run,
                preview,
                session_mutation_stamp,
                session_seq,
                body_seq_epoch,
                ..
            } => RemoteDeltaReplayPayload::TestRunCardUpdated {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message_index: *message_index,
                message_count: *message_count,
                run_fingerprint: Self::remote_delta_payload_fingerprint(run)?,
                preview_fingerprint: Self::remote_delta_text_fingerprint(preview),
                session_mutation_stamp: *session_mutation_stamp,
                session_seq: *session_seq,
                body_seq_epoch: body_seq_epoch.clone(),
            },
            DeltaEvent::ConversationMarkerCreated {
                session_id,
                marker,
                session_mutation_stamp,
                ..
            } => RemoteDeltaReplayPayload::ConversationMarkerCreated {
                session_id: session_id.clone(),
                marker_id: marker.id.clone(),
                marker_fingerprint: Self::remote_delta_payload_fingerprint(marker)?,
                session_mutation_stamp: *session_mutation_stamp,
            },
            DeltaEvent::ConversationMarkerUpdated {
                session_id,
                marker,
                session_mutation_stamp,
                ..
            } => RemoteDeltaReplayPayload::ConversationMarkerUpdated {
                session_id: session_id.clone(),
                marker_id: marker.id.clone(),
                marker_fingerprint: Self::remote_delta_payload_fingerprint(marker)?,
                session_mutation_stamp: *session_mutation_stamp,
            },
            DeltaEvent::ConversationMarkerDeleted {
                session_id,
                marker_id,
                session_mutation_stamp,
                ..
            } => RemoteDeltaReplayPayload::ConversationMarkerDeleted {
                session_id: session_id.clone(),
                marker_id: marker_id.clone(),
                session_mutation_stamp: *session_mutation_stamp,
            },
            DeltaEvent::CodexUpdated { revision: _, codex } => {
                RemoteDeltaReplayPayload::CodexUpdated {
                    codex_fingerprint: Self::remote_delta_payload_fingerprint(codex)?,
                }
            }
            DeltaEvent::OrchestratorsUpdated {
                orchestrators,
                sessions,
                ..
            } => RemoteDeltaReplayPayload::OrchestratorsUpdated {
                orchestrator_fingerprints: orchestrators
                    .iter()
                    .map(Self::remote_delta_payload_fingerprint)
                    .collect::<Option<Vec<_>>>()?,
                session_projections: sessions
                    .iter()
                    .map(Self::remote_delta_session_projection)
                    .collect::<Option<Vec<_>>>()?,
            },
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
            | DeltaEvent::TestRunWaitResumeDispatchFailed { .. } => return None,
        };
        Some(RemoteDeltaReplayKey {
            remote_id: remote_id.to_owned(),
            authority_generation,
            revision: delta_event_revision(event),
            payload,
        })
    }

    #[cfg(test)]
    pub(crate) fn remote_delta_replay_key(
        remote_id: &str,
        event: &DeltaEvent,
    ) -> Option<RemoteDeltaReplayKey> {
        Self::remote_delta_replay_key_for_generation(remote_id, 0, event)
    }

    /// Explicit no-op for `None` keys so callers can plumb optional replay
    /// keys without branching.
    pub(crate) fn should_skip_remote_applied_delta_replay(
        &self,
        key: &Option<RemoteDeltaReplayKey>,
    ) -> bool {
        key.as_ref().is_some_and(|key| {
            self.remote_delta_replay_cache
                .lock()
                .expect("remote delta replay cache mutex poisoned")
                .contains(key)
        })
    }

    /// Explicit no-op for `None` keys; an unserializable delta still advances
    /// through the monotonic revision watermark after it applies.
    pub(crate) fn note_remote_applied_delta_replay(&self, key: &Option<RemoteDeltaReplayKey>) {
        if let Some(key) = key {
            self.remote_delta_replay_cache
                .lock()
                .expect("remote delta replay cache mutex poisoned")
                .insert(key.clone());
        }
    }

    pub(crate) fn fetch_remote_session_tail_target(
        &self,
        target: &RemoteSessionTarget,
        message_limit: usize,
        min_remote_revision: Option<u64>,
        delta_expectation: Option<RemoteDeltaHydrationExpectation>,
        request_timeout: impl Into<Option<Duration>>,
        expected_remote: Option<&RemoteConfig>,
        expected_connection: Option<&RemoteConnection>,
        expected_state_continuity_generation: Option<u64>,
    ) -> Result<SessionResponse, ApiError> {
        let request_timeout = request_timeout.into();
        self.fetch_remote_session_tail_target_with(
            target,
            message_limit,
            min_remote_revision,
            delta_expectation,
            expected_remote,
            expected_connection,
            expected_state_continuity_generation,
            |target, message_limit| {
                self.request_remote_session_tail(target, message_limit, request_timeout)
            },
        )
    }

    /// Asks the owning host for a session's visible tail and returns its
    /// answer with the lease the request was issued under.
    pub(crate) fn request_remote_session_tail(
        &self,
        target: &RemoteSessionTarget,
        message_limit: usize,
        request_timeout: Option<Duration>,
    ) -> Result<(SessionResponse, RemoteRequestLease), ApiError> {
        let query = vec![("tail".to_owned(), message_limit.to_string())];
        self.remote_registry
            .request_json_with_optional_timeout_and_lease(
                &target.remote,
                Method::GET,
                &format!(
                    "/api/sessions/{}",
                    encode_uri_component(&target.remote_session_id)
                ),
                &query,
                None,
                request_timeout,
            )
    }

    /// Validates the owner's answer to a tail request and applies it to the
    /// local proxy. `request` obtains that answer; everything after it is the
    /// same whichever way the answer arrived.
    pub(crate) fn fetch_remote_session_tail_target_with(
        &self,
        target: &RemoteSessionTarget,
        message_limit: usize,
        min_remote_revision: Option<u64>,
        delta_expectation: Option<RemoteDeltaHydrationExpectation>,
        expected_remote: Option<&RemoteConfig>,
        expected_connection: Option<&RemoteConnection>,
        expected_state_continuity_generation: Option<u64>,
        request: impl FnOnce(
            &RemoteSessionTarget,
            usize,
        ) -> Result<(SessionResponse, RemoteRequestLease), ApiError>,
    ) -> Result<SessionResponse, ApiError> {
        let (remote_response, response_lease) = request(target, message_limit)?;

        let response_validation = (|| -> Result<(), ApiError> {
            if remote_response.session.id != target.remote_session_id {
                return Err(ApiError::bad_gateway(format!(
                    "remote session response id `{}` did not match requested session `{}`",
                    remote_response.session.id, target.remote_session_id
                )));
            }
            if remote_response.session.messages.len() > message_limit {
                return Err(ApiError::bad_gateway(format!(
                    "remote session tail returned {} messages, exceeding requested limit {message_limit}",
                    remote_response.session.messages.len()
                )));
            }
            let loaded_message_count =
                u32::try_from(remote_response.session.messages.len()).unwrap_or(u32::MAX);
            if loaded_message_count > remote_response.session.message_count {
                return Err(ApiError::bad_gateway(format!(
                    "remote session tail length {loaded_message_count} exceeded messageCount {}",
                    remote_response.session.message_count
                )));
            }
            if remote_response.session.messages_loaded
                != (loaded_message_count == remote_response.session.message_count)
            {
                return Err(ApiError::bad_gateway(
                    "remote session tail returned inconsistent messagesLoaded metadata",
                ));
            }
            if let Some(min_revision) = min_remote_revision {
                if remote_response.revision < min_revision {
                    return Err(ApiError::bad_gateway(format!(
                        "remote session response revision {} is older than required revision {min_revision}",
                        remote_response.revision
                    )));
                }
                if remote_response.revision > min_revision {
                    let metadata_matches_triggering_delta =
                        delta_expectation.is_some_and(|expectation| {
                            expectation.session_mutation_stamp.is_some()
                                && remote_response.session.message_count
                                    == expectation.message_count
                                && remote_response.session.session_mutation_stamp
                                    == expectation.session_mutation_stamp
                        });
                    if !metadata_matches_triggering_delta {
                        return Err(ApiError::bad_gateway(format!(
                            "remote session response revision {} is newer than targeted repair revision {min_revision} without matching session mutation metadata",
                            remote_response.revision
                        )));
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = response_validation {
            return Err(self.prefer_current_remote_response_error(&response_lease, error));
        }

        let writer_paths = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let prior_workdir_and_skip = inner
                .find_remote_session_index(&target.remote.id, &target.remote_session_id)
                .or_else(|| inner.find_session_index(&target.local_session_id))
                .map(|index| {
                    let record = &inner.sessions[index];
                    (
                        record.session.workdir.clone(),
                        remote_tail_skips_unaccounted_progress(record, &remote_response.session),
                    )
                });
            let tail_skips_unaccounted_progress = prior_workdir_and_skip
                .as_ref()
                .is_some_and(|(_, skips)| *skips);
            if (engram_writer_status_in_turn(remote_response.session.status)
                || tail_skips_unaccounted_progress
                || remote_response
                    .session
                    .messages
                    .iter()
                    .any(|message| remote_message_writer_act(message).is_some()))
                && engram_has_open_writer_checks(&mut inner)
            {
                let mut paths = vec![remote_response.session.workdir.clone()];
                if let Some((prior_workdir, _)) = prior_workdir_and_skip
                    && prior_workdir != remote_response.session.workdir
                {
                    paths.push(prior_workdir);
                }
                paths
            } else {
                Vec::new()
            }
        };
        let mut writer_workdirs = self.resolve_engram_remote_writer_workdirs(
            &target.remote.id,
            writer_paths,
            response_lease.writer_process.as_ref(),
        );
        let (revision, session) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(expected_remote) = expected_remote {
                self.ensure_remote_apply_authority_locked(
                    &inner,
                    expected_remote,
                    expected_connection,
                )?;
            }
            if let Some(connection) = expected_connection
                && !std::ptr::eq(connection, response_lease.connection.as_ref())
            {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            }
            if expected_state_continuity_generation
                .is_some_and(|generation| generation != response_lease.state_continuity_generation)
            {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            }
            let admitted_proof =
                self.admit_remote_request_writer_proof_locked(&mut inner, &response_lease)?;
            writer_workdirs.set_admitted_foreign_proof(admitted_proof);
            #[cfg(test)]
            self.remote_registry
                .run_test_after_remote_writer_admission();
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to retry dirty remote session persistence: {err:#}"
                    ))
                })?;
            let index = inner
                .find_remote_session_index(&target.remote.id, &target.remote_session_id)
                .or_else(|| inner.find_session_index(&target.local_session_id))
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            if let Some(remote_revision) = min_remote_revision {
                if inner.should_skip_remote_session_applied_delta_revision(
                    &target.remote.id,
                    &target.remote_session_id,
                    remote_revision,
                ) {
                    let record = inner
                        .sessions
                        .get(index)
                        .ok_or_else(|| ApiError::not_found("session not found"))?;
                    return Ok(SessionResponse {
                        revision: inner.revision,
                        session: Self::wire_session_from_record(&self.server_instance_id, record),
                        server_instance_id: self.server_instance_id.clone(),
                    });
                }
            }
            let record = inner
                .sessions
                .get(index)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let latest_remote_revision = inner
                .remote_applied_revisions
                .get(&target.remote.id)
                .copied()
                .unwrap_or_default()
                .max(
                    inner
                        .remote_session_transcript_applied_revisions
                        .get(&target.remote.id)
                        .and_then(|sessions| sessions.get(&target.remote_session_id))
                        .copied()
                        .unwrap_or_default(),
                );
            let response_is_compatible_at_current_revision = match (
                record.session.session_mutation_stamp,
                remote_response.session.session_mutation_stamp,
            ) {
                (Some(current_stamp), Some(response_stamp)) => {
                    response_stamp > current_stamp
                        || (response_stamp == current_stamp
                            && remote_response.session.message_count
                                == record.session.message_count)
                }
                (Some(_), None) => false,
                (None, _) => true,
            };
            if remote_response.revision < latest_remote_revision
                || (remote_response.revision == latest_remote_revision
                    && !response_is_compatible_at_current_revision)
            {
                return Err(ApiError::conflict(format!(
                    "remote session tail revision {} is stale relative to synchronized revision {latest_remote_revision}",
                    remote_response.revision
                )));
            }

            let local_project_ids_by_remote_project_id =
                remote_project_id_map(&inner, &target.remote.id);
            let local_project_id = local_project_id_for_remote_project(
                &local_project_ids_by_remote_project_id,
                remote_response.session.project_id.as_deref(),
            )
            .map(LocalProjectId::into_inner)
            .or_else(|| inner.sessions[index].session.project_id.clone());
            let workdir_changed =
                inner.sessions[index].session.workdir != remote_response.session.workdir;
            let entered = engram_writer_status_in_turn(remote_response.session.status)
                && (!engram_writer_status_in_turn(inner.sessions[index].session.status)
                    || workdir_changed);
            let writer_act = if engram_has_open_writer_checks(&mut inner) {
                remote_tail_writer_act(&inner.sessions[index], &remote_response.session)
                    .or(entered.then_some(EngramWriterAct::Presence))
            } else {
                None
            };
            let deferred_old_scope_mark = if workdir_changed && let Some(act) = writer_act {
                let unknown_path_workdirs = writer_workdirs.with_unknown_paths();
                let effective_workdirs = if same_writer_process(
                    inner.sessions[index].engram.remote_writer_process.as_ref(),
                    writer_workdirs.writer_process.as_ref(),
                ) {
                    &writer_workdirs
                } else {
                    &unknown_path_workdirs
                };
                capture_engram_remote_writer_mark(&mut inner, index, effective_workdirs, act)
            } else {
                None
            };
            let session = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                apply_remote_session_to_record(
                    record,
                    &target.remote.id,
                    local_project_id,
                    &remote_response.session,
                );
                record
                    .engram
                    .note_remote_workdir_cut(remote_response.revision, workdir_changed);
                note_engram_remote_writer_resolution(
                    record,
                    response_lease.writer_process.as_ref(),
                    &writer_workdirs,
                );
                Self::wire_session_from_record(&self.server_instance_id, record)
            };
            if let Some(deferred) = deferred_old_scope_mark {
                deferred.apply(&mut inner);
            }
            if let Some(act) = writer_act {
                mark_engram_remote_writer(&mut inner, index, &writer_workdirs, act);
            }
            let bounded_tail_materialized = remote_response.session.message_count == 0
                || !remote_response.session.messages.is_empty();
            if bounded_tail_materialized {
                inner.note_remote_session_transcript_applied_revision(
                    &target.remote.id,
                    &target.remote_session_id,
                    remote_response.revision,
                );
            }
            if let Some(remote_revision) = min_remote_revision {
                inner.note_remote_applied_revision(&target.remote.id, remote_revision);
            }
            let revision = self
                .commit_remote_localization_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist bounded remote session tail: {err:#}"
                    ))
                })?;
            (revision, session)
        };

        Ok(SessionResponse {
            revision,
            session,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn fetch_remote_session_history_target(
        &self,
        target: &RemoteSessionTarget,
        before: Option<&str>,
        after: Option<&str>,
        around: Option<usize>,
        start: Option<usize>,
        from_start: bool,
        message_limit: usize,
        request_timeout: impl Into<Option<Duration>>,
    ) -> Result<SessionHistoryResponse, ApiError> {
        let mut query = vec![("limit".to_owned(), message_limit.to_string())];
        if let Some(before) = before {
            query.push(("before".to_owned(), before.to_owned()));
        }
        if let Some(after) = after {
            query.push(("after".to_owned(), after.to_owned()));
        }
        if let Some(around) = around {
            query.push(("around".to_owned(), around.to_string()));
        }
        if let Some(start) = start {
            query.push(("start".to_owned(), start.to_string()));
        }
        if from_start {
            query.push(("from".to_owned(), "start".to_owned()));
        }
        let (mut remote_page, response_lease): (SessionHistoryResponse, RemoteRequestLease) = self
            .remote_registry
            .request_json_with_optional_timeout_and_lease(
                &target.remote,
                Method::GET,
                &format!(
                    "/api/sessions/{}/history",
                    encode_uri_component(&target.remote_session_id)
                ),
                &query,
                None,
                request_timeout.into(),
            )?;
        normalize_body_sequence_pair(&mut remote_page.body_seq, &mut remote_page.body_seq_epoch);
        let response_validation = (|| -> Result<(), ApiError> {
            if remote_page.messages.len() > message_limit {
                return Err(ApiError::bad_gateway(format!(
                    "remote session history returned {} messages, exceeding requested limit {message_limit}",
                    remote_page.messages.len()
                )));
            }
            if remote_page.has_more != remote_page.next_before.is_some() {
                return Err(ApiError::bad_gateway(
                    "remote session history returned inconsistent cursor metadata",
                ));
            }
            if remote_page.has_newer != remote_page.next_after.is_some() {
                return Err(ApiError::bad_gateway(
                    "remote session history returned inconsistent forward cursor metadata",
                ));
            }
            if remote_page.has_newer
                && remote_page.next_after.as_deref()
                    != remote_page.messages.last().map(|message| message.id())
            {
                return Err(ApiError::bad_gateway(
                    "remote session history forward cursor did not match the last returned message",
                ));
            }
            if remote_page.has_more
                && remote_page.next_before.as_deref()
                    != remote_page.messages.first().map(|message| message.id())
            {
                return Err(ApiError::bad_gateway(
                    "remote session history cursor did not match the first returned message",
                ));
            }
            Ok(())
        })();
        if let Err(error) = response_validation {
            return Err(self.prefer_current_remote_response_error(&response_lease, error));
        }

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        self.ensure_remote_request_current_locked(&mut inner, &response_lease)?;
        let index = inner
            .find_remote_session_index(&target.remote.id, &target.remote_session_id)
            .or_else(|| inner.find_session_index(&target.local_session_id))
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let record = inner
            .sessions
            .get(index)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let metadata_matches_current_session = remote_page.message_count
            == record.session.message_count
            && record.session.session_mutation_stamp.is_some()
            && Some(remote_page.session_mutation_stamp) == record.session.session_mutation_stamp;
        let latest_remote_revision = inner
            .remote_applied_revisions
            .get(&target.remote.id)
            .copied()
            .unwrap_or_default();
        let compatible_without_remote_mutation_stamp =
            record.session.session_mutation_stamp.is_none()
                && remote_page.message_count == record.session.message_count
                && remote_page.revision >= latest_remote_revision;
        if !metadata_matches_current_session && !compatible_without_remote_mutation_stamp {
            return Err(ApiError::conflict(
                "remote session history changed while the page was loading; retry the request",
            ));
        }
        Ok(SessionHistoryResponse {
            body_seq: remote_page.body_seq,
            body_seq_epoch: remote_page.body_seq_epoch,
            messages: remote_page.messages,
            next_before: remote_page.next_before,
            has_more: remote_page.has_more,
            next_after: remote_page.next_after,
            has_newer: remote_page.has_newer,
            message_start_index: remote_page.message_start_index,
            message_count: remote_page.message_count,
            revision: inner.revision,
            session_mutation_stamp: inner.sessions[index].mutation_stamp,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn repair_remote_session_tail_after_delta_error(
        &self,
        remote_id: &str,
        event: &DeltaEvent,
    ) -> Result<bool, anyhow::Error> {
        self.repair_remote_session_tail_after_delta_error_with_authority(
            remote_id, None, None, event,
        )
    }

    pub(crate) fn repair_remote_session_tail_after_delta_error_for_bridge(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
        event: &DeltaEvent,
    ) -> Result<bool, anyhow::Error> {
        self.repair_remote_session_tail_after_delta_error_with_authority(
            &remote.id,
            Some(remote),
            Some(connection),
            event,
        )
    }

    fn repair_remote_session_tail_after_delta_error_with_authority(
        &self,
        remote_id: &str,
        expected_remote: Option<&RemoteConfig>,
        expected_connection: Option<&RemoteConnection>,
        event: &DeltaEvent,
    ) -> Result<bool, anyhow::Error> {
        let Some((remote_session_id, message_count, session_mutation_stamp)) =
            remote_delta_session_transcript_metadata(event)
        else {
            return Ok(false);
        };
        let target = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(expected_remote) = expected_remote {
                self.ensure_remote_apply_authority_locked(
                    &inner,
                    expected_remote,
                    expected_connection,
                )
                .map_err(|err| anyhow::Error::new(RemoteAuthorityApplyError(err)))?;
            }
            let Some(index) = inner.find_remote_session_index(remote_id, remote_session_id) else {
                return Ok(false);
            };
            let record = &inner.sessions[index];
            let remote = inner
                .find_remote(remote_id)
                .cloned()
                .ok_or_else(|| anyhow!("unknown remote `{remote_id}`"))?;
            RemoteSessionTarget {
                local_session_id: record.session.id.clone(),
                remote,
                remote_session_id: remote_session_id.to_owned(),
            }
        };
        self.fetch_remote_session_tail_target(
            &target,
            SESSION_TAIL_HYDRATION_MAX_MESSAGES,
            Some(delta_event_revision(event)),
            Some(RemoteDeltaHydrationExpectation {
                message_count,
                session_mutation_stamp,
            }),
            REMOTE_REQUEST_TIMEOUT,
            expected_remote,
            expected_connection,
            None,
        )
        .map_err(|err| {
            anyhow!(
                "failed to repair remote session `{remote_session_id}` from a bounded tail: {}",
                err.message
            )
        })?;
        Ok(true)
    }

    /// Ensures an unloaded remote proxy has one bounded tail before applying a
    /// narrow delta. It never asks either backend for an unbounded transcript.
    pub(crate) fn try_begin_remote_delta_hydration(
        &self,
        key: RemoteDeltaHydrationKey,
    ) -> Option<RemoteDeltaHydrationInFlightGuard> {
        let mut in_flight = self
            .remote_delta_hydrations_in_flight
            .lock()
            .expect("remote delta hydration mutex poisoned");
        if !in_flight.insert(key.clone()) {
            return None;
        }
        Some(RemoteDeltaHydrationInFlightGuard {
            in_flight: self.remote_delta_hydrations_in_flight.clone(),
            key,
        })
    }

    pub(crate) fn hydrate_unloaded_remote_session_for_delta(
        &self,
        remote_id: &str,
        remote_session_id: &str,
        authority_generation: u64,
        remote_revision: u64,
        expectation: RemoteDeltaHydrationExpectation,
        expected_remote: Option<&RemoteConfig>,
        expected_connection: Option<&RemoteConnection>,
        expected_state_continuity_generation: Option<u64>,
    ) -> Result<RemoteDeltaHydrationOutcome, anyhow::Error> {
        #[cfg(test)]
        self.remote_registry
            .run_test_before_remote_delta_hydration_target();
        let target = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(expected_remote) = expected_remote {
                self.ensure_remote_apply_authority_locked(
                    &inner,
                    expected_remote,
                    expected_connection,
                )
                .map_err(|err| anyhow::Error::new(RemoteAuthorityApplyError(err)))?;
            }
            if let (Some(connection), Some(generation)) =
                (expected_connection, expected_state_continuity_generation)
            {
                connection
                    .ensure_state_continuity_generation(generation)
                    .map_err(|err| anyhow::Error::new(RemoteAuthorityApplyError(err)))?;
            }
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)?;
            if inner.should_skip_remote_session_applied_delta_revision(
                remote_id,
                remote_session_id,
                remote_revision,
            ) {
                return Ok(RemoteDeltaHydrationOutcome::SkipApplied);
            }
            let Some(index) = inner.find_remote_session_index(remote_id, remote_session_id) else {
                return Ok(RemoteDeltaHydrationOutcome::Continue);
            };
            let record = &inner.sessions[index];
            if record.session.messages_loaded || !record.session.messages.is_empty() {
                return Ok(RemoteDeltaHydrationOutcome::Continue);
            }
            let remote = inner
                .find_remote(remote_id)
                .cloned()
                .ok_or_else(|| anyhow!("unknown remote `{remote_id}`"))?;
            RemoteSessionTarget {
                local_session_id: record.session.id.clone(),
                remote,
                remote_session_id: remote_session_id.to_owned(),
            }
        };

        let hydration_key = RemoteDeltaHydrationKey {
            remote_id: remote_id.to_owned(),
            remote_session_id: remote_session_id.to_owned(),
            authority_generation,
        };
        let Some(_hydration_guard) = self.try_begin_remote_delta_hydration(hydration_key) else {
            return Ok(RemoteDeltaHydrationOutcome::SkipInFlight);
        };

        let hydration_result = self.fetch_remote_session_tail_target(
            &target,
            SESSION_TAIL_HYDRATION_MAX_MESSAGES,
            Some(remote_revision),
            Some(expectation),
            REMOTE_REQUEST_TIMEOUT,
            expected_remote,
            expected_connection,
            expected_state_continuity_generation,
        );
        match hydration_result {
            Ok(_) => {
                let inner = self.inner.lock().expect("state mutex poisoned");
                let retained_tail_loaded = inner
                    .find_remote_session_index(remote_id, remote_session_id)
                    .and_then(|index| inner.sessions.get(index))
                    .is_some_and(|record| !record.session.messages.is_empty());
                if !retained_tail_loaded {
                    return Ok(RemoteDeltaHydrationOutcome::Continue);
                }
            }
            Err(err) if is_recoverable_remote_tail_miss(&err) => {
                return Ok(RemoteDeltaHydrationOutcome::Continue);
            }
            Err(err) => {
                return Err(anyhow!(
                    "failed to fetch bounded tail for remote session `{remote_session_id}`: {}",
                    err.message
                ));
            }
        }
        Ok(RemoteDeltaHydrationOutcome::SkipApplied)
    }

    pub(crate) fn should_skip_delta_after_remote_hydration(
        &self,
        outcome: RemoteDeltaHydrationOutcome,
        remote_delta_replay_key: &Option<RemoteDeltaReplayKey>,
    ) -> bool {
        match outcome {
            RemoteDeltaHydrationOutcome::Continue => false,
            RemoteDeltaHydrationOutcome::SkipApplied => {
                self.note_remote_applied_delta_replay(remote_delta_replay_key);
                true
            }
            RemoteDeltaHydrationOutcome::SkipInFlight => true,
        }
    }

    // -- orchestrator lifecycle proxies --
    // Pause / resume / stop all go through `proxy_remote_orchestrator_state_action`
    // which factors out the common 'forward POST, fold new state if newer,
    // persist' plumbing.

    pub(crate) fn proxy_remote_pause_orchestrator_instance(
        &self,
        target: RemoteOrchestratorTarget,
    ) -> Result<StateResponse, ApiError> {
        self.proxy_remote_orchestrator_state_action(target, "pause")
    }

    pub(crate) fn proxy_remote_resume_orchestrator_instance(
        &self,
        target: RemoteOrchestratorTarget,
    ) -> Result<StateResponse, ApiError> {
        self.proxy_remote_orchestrator_state_action(target, "resume")
    }

    pub(crate) fn proxy_remote_stop_orchestrator_instance(
        &self,
        target: RemoteOrchestratorTarget,
    ) -> Result<StateResponse, ApiError> {
        self.proxy_remote_orchestrator_state_action(target, "stop")
    }

    /// Shared implementation for the `pause`/`resume`/`stop` orchestrator
    /// routes: POSTs to `/api/orchestrators/<remote_id>/<action>`, folds
    /// the returned `StateResponse` in if newer, persists, and returns a
    /// fresh local snapshot.
    pub(crate) fn proxy_remote_orchestrator_state_action(
        &self,
        target: RemoteOrchestratorTarget,
        action: &str,
    ) -> Result<StateResponse, ApiError> {
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/orchestrators/{}/{}",
                    encode_uri_component(&target.remote_orchestrator_id),
                    action
                ),
                &[],
                None,
            )?;
        let mut writer_workdirs = self.prepare_engram_remote_snapshot_writers(
            &target.remote.id,
            &remote_state,
            None,
            response_lease.writer_process.as_ref(),
        );
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let admitted_proof =
            self.admit_remote_request_writer_proof_locked(&mut inner, &response_lease)?;
        writer_workdirs.set_admitted_foreign_proof(admitted_proof);
        self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to retry dirty remote orchestrator state persistence: {err:#}"
                ))
            })?;
        if apply_remote_state_if_newer_locked(
            &mut inner,
            &target.remote.id,
            &remote_state,
            None,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
            &writer_workdirs,
        )
        .is_applied()
        {
            note_remote_applied_state_snapshot_revision(
                &mut inner,
                &target.remote.id,
                &remote_state,
            );
            self.commit_remote_localization_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to persist remote orchestrator `{}` state: {err:#}",
                        target.local_instance_id
                    ))
                })?;
        }
        Ok(self.snapshot_from_inner(&inner))
    }

    // -- inbound remote event application --
    // Called from the event-bridge thread in src/remote/sync.rs to fold
    // inbound `state` snapshots and `delta` frames into local state. Each
    // applied frame also publishes a local `DeltaEvent` so connected
    // browsers see the update on their own SSE stream.

    /// Folds a full `StateResponse` from a remote into local state only
    /// if its revision is newer than what we have applied from that
    /// remote; no-op otherwise. Used both by routes that return a fresh
    /// snapshot and by the `state` event handler in `process_remote_event_stream`.
    pub(crate) fn apply_remote_state_snapshot(
        &self,
        remote_id: &str,
        remote_state: StateResponse,
    ) -> Result<(), ApiError> {
        self.apply_remote_state_snapshot_with_mode(
            remote_id,
            remote_state,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
    }

    pub(crate) fn apply_remote_lagged_recovery_state_snapshot(
        &self,
        remote_id: &str,
        remote_state: StateResponse,
    ) -> Result<(), ApiError> {
        self.apply_remote_state_snapshot_with_mode(
            remote_id,
            remote_state,
            RemoteSnapshotApplyMode::ForceAfterLaggedEvent,
        )
    }

    fn apply_remote_state_snapshot_with_mode(
        &self,
        remote_id: &str,
        remote_state: StateResponse,
        mode: RemoteSnapshotApplyMode,
    ) -> Result<(), ApiError> {
        self.apply_remote_state_snapshot_with_authority(
            remote_id,
            None,
            None,
            None,
            None,
            None,
            remote_state,
            mode,
        )
    }

    pub(crate) fn apply_remote_state_snapshot_for_bridge(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
        writer_process: Option<&Arc<()>>,
        remote_state: StateResponse,
        mode: RemoteSnapshotApplyMode,
    ) -> Result<(), ApiError> {
        self.apply_remote_state_snapshot_with_authority(
            &remote.id,
            None,
            Some(remote),
            Some(connection),
            None,
            writer_process,
            remote_state,
            mode,
        )
    }

    #[cfg(test)]
    pub(crate) fn apply_remote_state_snapshot_for_request(
        &self,
        lease: &RemoteRequestLease,
        remote_state: StateResponse,
        mode: RemoteSnapshotApplyMode,
    ) -> Result<(), ApiError> {
        self.apply_remote_state_snapshot_with_authority(
            &lease.pinned.id,
            Some(lease),
            Some(&lease.pinned),
            Some(&lease.connection),
            Some(lease.state_continuity_generation),
            lease.writer_process.as_ref(),
            remote_state,
            mode,
        )
    }

    pub(crate) fn apply_remote_state_snapshot_with_authority(
        &self,
        remote_id: &str,
        request_lease: Option<&RemoteRequestLease>,
        expected_remote: Option<&RemoteConfig>,
        expected_connection: Option<&RemoteConnection>,
        expected_state_continuity_generation: Option<u64>,
        writer_process: Option<&Arc<()>>,
        remote_state: StateResponse,
        mode: RemoteSnapshotApplyMode,
    ) -> Result<(), ApiError> {
        let mut writer_workdirs = self.prepare_engram_remote_snapshot_writers(
            remote_id,
            &remote_state,
            None,
            writer_process,
        );
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let admitted_proof = if let Some(lease) = request_lease {
            if let Some(expected_remote) = expected_remote {
                self.ensure_remote_apply_authority_locked(
                    &inner,
                    expected_remote,
                    expected_connection,
                )?;
            }
            if let Some(connection) = expected_connection
                && !std::ptr::eq(connection, lease.connection.as_ref())
            {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            }
            if expected_state_continuity_generation
                .is_some_and(|generation| generation != lease.state_continuity_generation)
            {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            }
            self.admit_remote_request_writer_proof_locked(&mut inner, lease)?
        } else {
            self.admit_remote_bridge_writer_proof_and_sync_locked(
                &mut inner,
                remote_id,
                expected_remote,
                expected_connection,
                expected_state_continuity_generation,
                writer_process,
            )?
            .0
        };
        writer_workdirs.set_admitted_foreign_proof(admitted_proof);
        #[cfg(test)]
        self.remote_registry
            .run_test_after_remote_writer_admission();
        let outcome = apply_remote_state_if_newer_locked(
            &mut inner,
            remote_id,
            &remote_state,
            None,
            mode,
            &writer_workdirs,
        );
        match outcome {
            RemoteSnapshotApplyOutcome::AppliedChanged
            | RemoteSnapshotApplyOutcome::AppliedUnchanged => {}
            RemoteSnapshotApplyOutcome::RolledBack => {
                // A rolled-back projection did not materialize authoritative
                // state: keep any pending bridge in REMOTE_STREAM_PENDING and
                // do not advance snapshot watermarks.
                self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to retry dirty remote state persistence: {err:#}"
                        ))
                    })?;
                return Ok(());
            }
            RemoteSnapshotApplyOutcome::SkippedStale => {
                if expected_connection.is_some_and(|connection| {
                    connection
                        .event_stream_status
                        .compare_exchange(
                            REMOTE_STREAM_PENDING,
                            REMOTE_STREAM_LIVE,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
                }) {
                    // A valid authoritative full state can confirm the connection
                    // even when its mirror already holds the same revision.
                    if let Err(err) = self.commit_remote_localization_locked(&mut inner) {
                        if let Some(connection) = expected_connection {
                            let _ = connection.event_stream_status.compare_exchange(
                                REMOTE_STREAM_LIVE,
                                REMOTE_STREAM_PENDING,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            );
                        }
                        return Err(ApiError::internal(format!(
                            "failed to persist remote state: {err:#}"
                        )));
                    }
                }
                self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to retry dirty remote state persistence: {err:#}"
                        ))
                    })?;
                return Ok(());
            }
        }
        note_remote_applied_state_snapshot_revision(&mut inner, remote_id, &remote_state);
        let marked_live = expected_connection.is_some_and(|connection| {
            connection
                .event_stream_status
                .compare_exchange(
                    REMOTE_STREAM_PENDING,
                    REMOTE_STREAM_LIVE,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
        });
        if outcome == RemoteSnapshotApplyOutcome::AppliedUnchanged && !marked_live {
            // An unchanged mirror at a newer peer revision advances the
            // watermark without bumping local revision or republishing to UI
            // streams, preventing snapshot feedback loops with unupgraded
            // peers subscribed to legacy `/api/events`.
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to retry dirty remote state persistence: {err:#}"
                    ))
                })?;
            return Ok(());
        }
        if let Err(err) = self.commit_remote_localization_locked(&mut inner) {
            if marked_live && let Some(connection) = expected_connection {
                let _ = connection.event_stream_status.compare_exchange(
                    REMOTE_STREAM_LIVE,
                    REMOTE_STREAM_PENDING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }
            return Err(ApiError::internal(format!(
                "failed to persist remote state: {err:#}"
            )));
        }
        Ok(())
    }
}
