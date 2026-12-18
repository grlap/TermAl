// State SSE stream handler + initial-snapshot payload builders.
//
// `state_events` is the big one: the Server-Sent Events endpoint
// that the frontend subscribes to for live state updates. It:
//
// 1. Subscribes to the two `broadcast::Receiver` channels created
//    in `state/sse_broadcast.rs` (`subscribe_stream_events` for full
//    snapshots and narrow delta events together, in the order they
//    were published, and `subscribe_file_events` for workspace file
//    changes).
// 2. Pushes an initial state snapshot over the wire so the client
//    has ground truth before any deltas arrive.
// 3. Multiplexes the two channels into one SSE stream with
//    `event:` tags identifying each payload kind. A connection opened with
//    `?stateDiff=1` forwards `stateDiff` events in place of the full `state`
//    paired with them; any other connection is counted as legacy and keeps
//    receiving every cut as a full `state` (the remote hub is one). An
//    opted-in connection, and `POST /api/events/full-state`, ask the
//    broadcaster for its next cut as a full `state` marked
//    `stateDiffBase: true`, the only kind a client builds diffs on. The
//    same route with `mode: "cut"` publishes the current cut unmarked, so a
//    client keeps its diff baseline and receives the cut as a `stateDiff`.
// 4. Configures keep-alive pings so the connection stays live
//    through idle periods and aggressive HTTP proxies, and sends a named
//    `heartbeat` event every 15 s (STATE_EVENTS_HEARTBEAT_INTERVAL). The
//    keep-alive comment never reaches a browser's EventSource; the
//    heartbeat does, so the client can detect a stream that stopped
//    delivering and replace it.
//
// `state_snapshot_payload_for_sse` builds the initial snapshot by
// calling `AppState::snapshot` (see `state/accessors.rs`) and
// serializing it off-thread via a `spawn_blocking` so the async
// runtime doesn't block on JSON serialization.
//
// The `fallback_*` helpers exist for the degraded case where the
// state subscription hasn't emitted yet: we synthesize a minimal
// `StateResponse` carrying the current revision and server identity so the
// client can ack + wait. `stable_text_hash` is a tiny FNV-1a hash used to
// tag fallback payloads so clients can dedup retransmits.
// `empty_state_events_response` is the minimal skeleton.

use crate::api::{api_json_rejection, run_blocking_api};
use crate::output::encoding::{
    Json, OutputEncodingError, encode_sse_json, encode_sse_json_with_limit, observe_output_limit,
    output_budget_bytes, output_encoding_api_error, output_limit_sse_event,
};
use crate::state::{AppState, NativeSseStreamEvent, SseStreamEvent, StateBroadcastSenders};
use crate::test_run::TestRunOverviewSnapshot;
use crate::turns::AppPreferences;
use crate::wire::{ApiError, ApiErrorKind, CodexState, StateResponse};
use crate::workspace_watch::WorkspacePublicationSummary;
use anyhow::Result;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast;

/// How often `/api/events` sends a named `heartbeat` event. Unlike the SSE
/// keep-alive comment, a named event reaches the browser's EventSource, so a
/// client can tell a live but quiet stream from one that silently stopped
/// delivering (for example a proxy that keeps a dead stream open) and restart
/// it after a few missed beats.
const STATE_EVENTS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

pub(crate) fn stable_text_hash(value: &str) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub(crate) fn empty_state_events_response(server_instance_id: String) -> StateResponse {
    debug_assert!(!server_instance_id.trim().is_empty());
    StateResponse {
        remote_transport_statuses: Vec::new(),
        revision: 0,
        server_instance_id,
        codex: CodexState::default(),
        agent_readiness: Vec::new(),
        preferences: AppPreferences::default(),
        projects: Vec::new(),
        orchestrators: Vec::new(),
        workspaces: Vec::new(),
        sessions: Vec::new(),
        mirrored_delegation_child_ids: Vec::new(),
        queue_pause_reasons: BTreeMap::new(),
        delegations: Vec::new(),
        delegation_waits: Vec::new(),
        test_run_overview: TestRunOverviewSnapshot::default(),
        test_run_waits: Vec::new(),
        session_waits_seq: 0,
        session_waits: Default::default(),
        pending_engram_mcp_revocation_session_ids: Vec::new(),
    }
}

#[derive(Deserialize)]
pub(crate) struct StateEventPayload {
    #[serde(default, rename = "_sseFallback")]
    pub(crate) sse_fallback: bool,
    #[serde(flatten)]
    pub(crate) state: StateResponse,
}

#[derive(Serialize)]
struct FallbackStateEventPayload {
    #[serde(rename = "_sseFallback")]
    sse_fallback: bool,
    #[serde(flatten)]
    state: StateResponse,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[cfg_attr(test, allow(dead_code))]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkspaceFileChangeKind {
    Created,
    Modified,
    Deleted,
    Other,
    /// A covering directory invalidation; an empty path covers all roots.
    Subtree,
}

/// Represents a file changed during an agent turn.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChangeSummaryEntry {
    pub(crate) path: String,
    pub(crate) kind: WorkspaceFileChangeKind,
}

#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(test, allow(dead_code))]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceFileChangeEvent {
    pub(crate) path: String,
    pub(crate) kind: WorkspaceFileChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) root_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mtime_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) size_bytes: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(test, allow(dead_code))]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceFilesChangedEvent {
    pub(crate) revision: u64,
    pub(crate) changes: Vec<WorkspaceFileChangeEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<WorkspacePublicationSummary>,
}

pub(crate) fn workspace_files_covering_invalidation(revision: u64) -> WorkspaceFilesChangedEvent {
    WorkspaceFilesChangedEvent {
        revision,
        summary: None,
        changes: vec![WorkspaceFileChangeEvent {
            path: String::new(),
            kind: WorkspaceFileChangeKind::Subtree,
            root_path: None,
            session_id: None,
            mtime_ms: None,
            size_bytes: None,
        }],
    }
}

fn fallback_state_events_response(
    revision: u64,
    server_instance_id: String,
) -> FallbackStateEventPayload {
    let mut state = empty_state_events_response(server_instance_id);
    state.revision = revision;
    FallbackStateEventPayload {
        sse_fallback: true,
        state,
    }
}

pub(crate) fn fallback_state_events_payload(
    revision: u64,
    server_instance_id: String,
) -> Result<String, ApiError> {
    encode_sse_json(
        "state",
        &fallback_state_events_response(revision, server_instance_id),
    )
    .map_err(|err| {
        ApiError::internal(format!(
            "failed to serialize fallback SSE state snapshot: {err}"
        ))
    })
}

/// Serializes a metadata-first state snapshot for SSE on the blocking pool
/// because summary_snapshot() acquires the synchronous app-state mutex.
#[cfg(test)]
pub(crate) async fn state_snapshot_payload_for_sse(state: AppState) -> Result<String, ApiError> {
    state_snapshot_payload_for_sse_with_scope(state, false).await
}

async fn state_snapshot_payload_for_sse_with_scope(
    state: AppState,
    native_only: bool,
) -> Result<String, ApiError> {
    let fallback_server_instance_id = state.server_instance_id.clone();
    let budget = output_budget_bytes();
    run_blocking_api(move || {
        let snapshot = if native_only {
            state.native_only_summary_snapshot()
        } else {
            state.summary_snapshot()
        };
        match encode_sse_json_with_limit("state", &snapshot, budget) {
            Ok(payload) => Ok(payload),
            Err(error @ OutputEncodingError::Limit { .. }) => Err(output_encoding_api_error(error, "sse_recovery")),
            Err(err) => {
                eprintln!(
                    "state events warning> failed to serialize SSE state snapshot at revision {}: {}",
                    snapshot.revision,
                    err
                );
                fallback_state_events_payload(
                    snapshot.revision,
                    snapshot.server_instance_id.clone(),
                )
            }
        }
    })
    .await
    .or_else(|err| {
        if matches!(err.kind, Some(ApiErrorKind::OutputLimitExceeded { .. })) { return Err(err); }
        eprintln!(
            "state events warning> failed to build SSE fallback state snapshot: {}",
            err.message
        );
        fallback_state_events_payload(0, fallback_server_instance_id)
    })
}

/// Awaits a transition of the shutdown signal to `true`. Returns
/// immediately if the receiver's current value is already `true`, even
/// if `send(true)` was called before the receiver was constructed —
/// this is the sticky property the `tokio::sync::watch` choice provides
/// over `Notify`. See bugs.md "One-shot SSE shutdown notification can
/// be missed before waiter registration".
async fn wait_for_shutdown_signal(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
}

fn lagged_state_recovery_marker() -> Event {
    // Lagged means the consumer fell past broadcast channel capacity, so some
    // events were dropped before the client could read them. Emit a non-empty
    // marker first so the client force-adopts the following state snapshot even
    // when its revision equals the client's current revision.
    //
    // The `"1"` payload is intentional: empty `data` can be skipped by browsers
    // because the WHATWG EventSource spec requires a non-empty `data:` line per
    // dispatched event. Clients must NOT parse this body; it is reserved as a
    // control marker. The file-change receiver deliberately does not use this
    // helper because workspace file events are non-authoritative hints.
    Event::default().event("lagged").data("1")
}

/// `GET /api/events` query. Only `stateDiff=1` opts into diffs and
/// `nativeOnly=1` opts into host-to-host native-only projections; an absent,
/// unknown or malformed query keeps the legacy full-`state` stream.
#[derive(Deserialize)]
pub(crate) struct StateEventsQuery {
    #[serde(default, rename = "stateDiff")]
    state_diff: Option<String>,
    #[serde(default, rename = "nativeOnly")]
    native_only: Option<String>,
}

fn state_events_query_opts_into_diffs(
    query: &Result<Query<StateEventsQuery>, QueryRejection>,
) -> bool {
    matches!(
        query,
        Ok(Query(StateEventsQuery {
            state_diff: Some(value),
            ..
        })) if value == "1"
    )
}

fn state_events_query_opts_into_native_only(
    query: &Result<Query<StateEventsQuery>, QueryRejection>,
) -> bool {
    matches!(
        query,
        Ok(Query(StateEventsQuery {
            native_only: Some(value),
            ..
        })) if value == "1"
    )
}

/// Counts one legacy `/api/events` connection for as long as it lives. The
/// broadcaster pairs every diff with a full snapshot while any is counted.
pub(crate) struct LegacyStateSubscriber(pub(crate) Arc<std::sync::atomic::AtomicUsize>);

impl LegacyStateSubscriber {
    pub(crate) fn register(senders: &StateBroadcastSenders) -> Self {
        let count = senders.legacy_state_subscribers.clone();
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for LegacyStateSubscriber {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Counts one `nativeOnly=1` `/api/events` host-to-host connection for as long
/// as it lives. The broadcaster serializes native-only snapshots and filtered
/// orchestrator deltas only while any is counted.
pub(crate) struct NativeOnlyStateSubscriber(pub(crate) Arc<std::sync::atomic::AtomicUsize>);

impl NativeOnlyStateSubscriber {
    pub(crate) fn register(senders: &StateBroadcastSenders) -> Self {
        let count = senders.native_only_subscribers.clone();
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for NativeOnlyStateSubscriber {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Opens a new full-state request generation. Only a cut captured after this
/// (it reads the generation under StateInner) can answer it.
pub(crate) fn request_state_diff_base(senders: &StateBroadcastSenders) {
    senders
        .full_state_request_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// What `POST /api/events/full-state` asks the broadcaster for.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FullStateRequestMode {
    /// The next cut as a full `state` marked `stateDiffBase: true`.
    #[default]
    Base,
    /// The current cut on the normal path: a `stateDiff` from the shared
    /// base when it is newer, nothing when it is not. For a client whose diff
    /// baseline is valid and that needs the commit behind a delta that
    /// carries only part of it, without giving up its baseline.
    Cut,
}

/// `POST /api/events/full-state` body. Requiring JSON keeps the request off
/// the CORS simple-request path, so a cross-origin call needs the preflight
/// the shared CORS layer governs. `{}` asks for a base; `{"mode":"cut"}` for
/// a cut.
#[derive(Deserialize)]
pub(crate) struct FullStateRequest {
    #[serde(default)]
    pub(crate) mode: FullStateRequestMode,
}

/// `POST /api/events/full-state`: an opted-in client that cannot apply a
/// `stateDiff` asks for a marked full state, or an in-chain client asks for
/// the current cut (`mode: "cut"`). Idempotent. It publishes the current cut
/// at once, with no revision bump and nothing to persist, so an idle host
/// answers without waiting for an unrelated commit.
pub(crate) async fn request_full_state(
    State(state): State<AppState>,
    request: Result<Json<FullStateRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(FullStateRequest { mode }) =
        request.map_err(|rejection| api_json_rejection("full-state request", rejection))?;
    run_blocking_api(move || {
        let inner = state.inner.lock().expect("state mutex poisoned");
        match mode {
            // Under the commit lock and before the capture: this cut carries
            // the new generation, and a cut captured earlier (even one the
            // broadcaster already dequeued) carries an older one and cannot
            // answer the request.
            FullStateRequestMode::Base => {
                request_state_diff_base(&state.state_broadcast_senders);
            }
            // No new generation: the cut takes the normal path.
            FullStateRequestMode::Cut => {
                state
                    .state_broadcast_senders
                    .diff_counters
                    .cut_requests
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        state.publish_state_cut_locked(&inner);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Streams state and delta events over SSE. Opted-in connections receive
/// `stateDiff` instead of the full `state` that accompanies a diff; a full
/// `state` sent without a diff, the initial state and lag recovery reach both.
/// Host-to-host peers opt into `nativeOnly=1` so they receive only sessions
/// and orchestrators natively owned by this host.
pub(crate) async fn state_events(
    State(state): State<AppState>,
    query: Result<Query<StateEventsQuery>, QueryRejection>,
) -> Sse<impl futures_core::Stream<Item = std::result::Result<Event, Infallible>>> {
    state_events_stream_with_scope(
        state,
        state_events_query_opts_into_diffs(&query),
        state_events_query_opts_into_native_only(&query),
        STATE_EVENTS_HEARTBEAT_INTERVAL,
    )
    .await
}

/// The `/api/events` stream itself. The heartbeat interval is a parameter so a
/// test can observe heartbeats without waiting the production interval.
#[cfg(test)]
pub(crate) async fn state_events_stream(
    state: AppState,
    state_diffs: bool,
    heartbeat_interval: Duration,
) -> Sse<impl futures_core::Stream<Item = std::result::Result<Event, Infallible>>> {
    state_events_stream_with_scope(state, state_diffs, false, heartbeat_interval).await
}

async fn state_events_stream_with_scope(
    state: AppState,
    state_diffs: bool,
    native_only: bool,
    heartbeat_interval: Duration,
) -> Sse<impl futures_core::Stream<Item = std::result::Result<Event, Infallible>>> {
    let effective_state_diffs = state_diffs && !native_only;
    // Counted before subscribing and before the initial capture: a diff or
    // snapshot this connection can receive is then always paired with its
    // required projection. The guards move into the stream, so every exit,
    // including a dropped request before the stream exists, uncounts them.
    let legacy_subscriber = (!native_only && !effective_state_diffs)
        .then(|| LegacyStateSubscriber::register(&state.state_broadcast_senders));
    let native_only_subscriber =
        native_only.then(|| NativeOnlyStateSubscriber::register(&state.state_broadcast_senders));
    // Snapshots and deltas arrive on one channel per visibility scope, in the
    // order they were published. Native-only peer streams read their own
    // bounded channel so local UI proxy traffic cannot evict native peer frames
    // and vice versa.
    let mut stream_receiver = (!native_only).then(|| state.subscribe_stream_events());
    let mut native_stream_receiver = native_only.then(|| state.subscribe_native_stream_events());
    if effective_state_diffs {
        // Ask for a marked full state so this connection gets a diff base.
        // Requested after subscribing: a cut the broadcaster sends for this
        // request is then always delivered here.
        request_state_diff_base(&state.state_broadcast_senders);
    }
    let mut file_receiver = state.subscribe_file_events();
    let mut shutdown_rx = state.subscribe_shutdown_signal();
    // Sticky pre-check: if shutdown was already triggered before this
    // request even began handler setup, refuse to yield the initial state
    // and exit immediately. This is the case `Notify::notify_waiters`
    // could not handle: a notification fired before the waiter registered
    // simply vanishes, so an `/api/events` connection accepted in the
    // window between Ctrl+C and graceful-shutdown completion would loop
    // forever. With `watch`, the `true` value is durable.
    let already_shutting_down = *shutdown_rx.borrow_and_update();
    let initial_payload =
        state_snapshot_payload_for_sse_with_scope(state.clone(), native_only).await;

    let stream = async_stream::stream! {
        let _legacy_subscriber = legacy_subscriber;
        let _native_only_subscriber = native_only_subscriber;
        if already_shutting_down {
            return;
        }
        match initial_payload {
            Ok(payload) => yield Ok(Event::default().event("state").data(payload)),
            Err(error) => {
                if matches!(error.kind, Some(ApiErrorKind::OutputLimitExceeded { .. })) {
                    yield Ok(output_limit_sse_event());
                } else {
                    eprintln!("state events warning> initial state unavailable: {}", error.message);
                }
                return;
            }
        }

        // Re-check after the initial yield: shutdown may have flipped
        // during snapshot serialization. Without this loop's exit branch
        // the broadcast receivers below only return `Closed` when the
        // last `AppState` clone drops, which is held by `shutdown_state`
        // for the post-serve persist drain — so graceful shutdown would
        // block forever. See bugs.md "Graceful shutdown blocks forever
        // waiting for SSE streams to drain" and "One-shot SSE shutdown
        // notification can be missed before waiter registration".
        if *shutdown_rx.borrow_and_update() {
            return;
        }

        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + heartbeat_interval,
            heartbeat_interval,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;

                _ = wait_for_shutdown_signal(&mut shutdown_rx) => break,

                result = async {
                    stream_receiver
                        .as_mut()
                        .expect("UI stream receiver present when native_only is false")
                        .recv()
                        .await
                }, if !native_only => {
                    match result {
                        Ok(SseStreamEvent::State(payload)) => {
                            yield Ok(Event::default().event("state").data(&*payload));
                        }
                        Ok(SseStreamEvent::LegacyState(payload)) => {
                            if !effective_state_diffs {
                                yield Ok(Event::default().event("state").data(&*payload));
                            }
                        }
                        Ok(SseStreamEvent::StateDiff(payload)) => {
                            if effective_state_diffs {
                                yield Ok(Event::default().event("stateDiff").data(&*payload));
                            }
                        }
                        Ok(SseStreamEvent::Delta(payload)) => {
                            yield Ok(Event::default().event("delta").data(&*payload));
                        }
                        Ok(SseStreamEvent::Lagged) | Err(broadcast::error::RecvError::Lagged(_)) => {
                            yield Ok(lagged_state_recovery_marker());
                            match state_snapshot_payload_for_sse_with_scope(state.clone(), false).await {
                                Ok(payload) => yield Ok(Event::default().event("state").data(payload)),
                                Err(error) => {
                                    if matches!(error.kind, Some(ApiErrorKind::OutputLimitExceeded { .. })) {
                                        yield Ok(output_limit_sse_event());
                                    } else {
                                        eprintln!("state events warning> recovery state unavailable: {}", error.message);
                                    }
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }

                result = async {
                    native_stream_receiver
                        .as_mut()
                        .expect("native stream receiver present when native_only is true")
                        .recv()
                        .await
                }, if native_only => {
                    match result {
                        Ok(NativeSseStreamEvent::State(payload)) => {
                            yield Ok(Event::default().event("state").data(&*payload));
                        }
                        Ok(NativeSseStreamEvent::Delta(payload)) => {
                            yield Ok(Event::default().event("delta").data(&*payload));
                        }
                        Ok(NativeSseStreamEvent::Lagged) | Err(broadcast::error::RecvError::Lagged(_)) => {
                            yield Ok(lagged_state_recovery_marker());
                            match state_snapshot_payload_for_sse_with_scope(state.clone(), true).await {
                                Ok(payload) => yield Ok(Event::default().event("state").data(payload)),
                                Err(error) => {
                                    if matches!(error.kind, Some(ApiErrorKind::OutputLimitExceeded { .. })) {
                                        yield Ok(output_limit_sse_event());
                                    } else {
                                        eprintln!("state events warning> recovery state unavailable: {}", error.message);
                                    }
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }

                result = file_receiver.recv() => {
                    match result {
                        Ok(payload) => yield Ok(Event::default().event("workspaceFilesChanged").data(payload)),
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Lost exact paths become a covering invalidation,
                            // rather than an apparently quiet workspace.
                            let recovery = workspace_files_covering_invalidation(state.file_events_revision.load(Ordering::Relaxed));
                            match encode_sse_json("workspaceFilesChanged", &recovery) {
                                Ok(payload) => yield Ok(Event::default().event("workspaceFilesChanged").data(payload)),
                                Err(error) => {
                                    observe_output_limit("sse_workspace_recovery", &error, Some(recovery.revision));
                                    yield Ok(output_limit_sse_event());
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }

                // Lowest priority: only an otherwise quiet stream needs it.
                // The `"1"` payload follows the `lagged` marker's reason: a
                // browser may skip an event with empty data.
                _ = heartbeat.tick() => {
                    yield Ok(Event::default().event("heartbeat").data("1"));
                }
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
}
