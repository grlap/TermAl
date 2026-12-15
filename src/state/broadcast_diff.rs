// Owns the broadcaster's `stateDiff` producer: the last cut it emitted, the
// keys forwarded deltas touched since that cut, and the diff wire payload. It
// runs only on the broadcaster thread and never reads StateInner or the
// projection cache; its inputs are owned cuts and forwarded deltas.
//
// Does not own: mailbox order, coalescing or loss (`broadcast.rs`),
// the worker lifetime (`broadcast_worker.rs`), or which connection
// forwards which event kind (`api/sse.rs`).
//
// A diff is cumulative from the last cut emitted successfully. Without that
// base (worker start, a mailbox loss, a failed emission, a new server
// instance, or a pre-built snapshot), or when the cut was captured after an
// unanswered full-state request (its request generation is newer),
// the cut goes out as a full snapshot marked `stateDiffBase: true` that every
// connection forwards, and becomes the base. Clients build diffs only on a
// marked snapshot. A full snapshot of the same cut accompanies a diff only
// while legacy connections exist; it carries no mark.

use crate::orchestrators::OrchestratorInstance;
use crate::output::encoding::{encode_sse_json, observe_output_limit};
use crate::session_waits::SessionWaitView;
use crate::state::broadcast::filter_state_response_native_only;
use crate::state::broadcast_worker::ImmutableStateSnapshot;
#[cfg(test)]
use crate::state::sse_broadcast::TEST_BEFORE_STATE_SERIALIZE;
use crate::state::{
    SseStreamEvent, StateBroadcastSenders, StateBroadcastWork, forward_state_broadcast_work,
};
use crate::test_run::{TestRunOverviewSnapshot, TestRunWaitRecord};
use crate::turns::AppPreferences;
use crate::wire::{
    AgentReadiness, CodexState, DelegationStateSummary, DelegationWaitRecord, DeltaEvent, Project,
    RemoteTransportStatus, StateResponse, StateSessionSummary, WorkspaceLayoutSummary,
    mirrored_delegation_child_ids, serialize_client_projects_with_engram_status,
};
use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The last cut the broadcaster emitted. Holding the session and delegation
/// Arcs keeps their identity comparable with later cuts: the projection caches
/// mint a new Arc for any captured difference and never mutate one in place.
pub(crate) struct EmittedStateCut {
    pub(crate) revision: u64,
    pub(crate) server_instance_id: String,
    pub(crate) sessions: Vec<Arc<StateSessionSummary>>,
    pub(crate) delegations: Arc<[Arc<DelegationStateSummary>]>,
}

impl EmittedStateCut {
    pub(crate) fn capture(snapshot: &ImmutableStateSnapshot) -> Self {
        Self {
            revision: snapshot.header.revision,
            server_instance_id: snapshot.header.server_instance_id.clone(),
            sessions: snapshot.sessions.clone(),
            delegations: Arc::clone(&snapshot.delegations),
        }
    }
}

/// Keys a forwarded delta changed on clients since the base cut. Their rows go
/// out absolutely even when equal to the base, because a client's copy may
/// still hold the delta's intermediate value.
#[derive(Default)]
pub(crate) struct StateDiffTouchedKeys {
    pub(crate) sessions: BTreeSet<String>,
    pub(crate) delegations: BTreeSet<String>,
}

impl StateDiffTouchedKeys {
    pub(crate) fn record(&mut self, event: &DeltaEvent) {
        // Exhaustive on purpose: a new delta variant must declare its keys.
        match event {
            DeltaEvent::SessionCreated { session_id, .. }
            | DeltaEvent::MessageCreated { session_id, .. }
            | DeltaEvent::MessageUpdated { session_id, .. }
            | DeltaEvent::TextDelta { session_id, .. }
            | DeltaEvent::TextReplace { session_id, .. }
            | DeltaEvent::CommandUpdate { session_id, .. }
            | DeltaEvent::ParallelAgentsUpdate { session_id, .. }
            | DeltaEvent::TestRunCardUpdated { session_id, .. }
            | DeltaEvent::ConversationMarkerCreated { session_id, .. }
            | DeltaEvent::ConversationMarkerUpdated { session_id, .. }
            | DeltaEvent::ConversationMarkerDeleted { session_id, .. }
            | DeltaEvent::TestRunWaitConsumed { session_id, .. }
            | DeltaEvent::TestRunWaitResumeDispatchFailed { session_id, .. } => {
                self.sessions.insert(session_id.clone());
            }
            DeltaEvent::DelegationWaitConsumed {
                parent_session_id, ..
            }
            | DeltaEvent::DelegationWaitResumeDispatchFailed {
                parent_session_id, ..
            } => {
                self.sessions.insert(parent_session_id.clone());
            }
            DeltaEvent::DelegationWaitCreated { wait, .. } => {
                self.sessions.insert(wait.parent_session_id.clone());
            }
            DeltaEvent::TestRunWaitCreated { wait, .. } => {
                self.sessions.insert(wait.session_id.clone());
            }
            // Header slices go out absolutely in every diff.
            DeltaEvent::CodexUpdated { .. } => {}
            DeltaEvent::OrchestratorsUpdated { sessions, .. } => {
                self.sessions
                    .extend(sessions.iter().map(|session| session.id.clone()));
            }
            DeltaEvent::DelegationCreated { delegation, .. } => {
                self.delegations.insert(delegation.id.clone());
                self.sessions.insert(delegation.parent_session_id.clone());
                self.sessions.insert(delegation.child_session_id.clone());
            }
            DeltaEvent::DelegationUpdated { delegation_id, .. }
            | DeltaEvent::DelegationCompleted { delegation_id, .. }
            | DeltaEvent::DelegationFailed { delegation_id, .. }
            | DeltaEvent::DelegationCanceled { delegation_id, .. } => {
                self.delegations.insert(delegation_id.clone());
            }
            DeltaEvent::TestRunChanged { .. }
            | DeltaEvent::TestRunRemoved { .. }
            | DeltaEvent::TestRunsInvalidated { .. }
            | DeltaEvent::SessionWaitsUpdated { .. } => {}
        }
    }
}

/// The `stateDiff` SSE payload. Header slices are absolute and keep the shapes
/// `StateResponse` gives them; keyed collections carry absolute changed rows
/// and removed keys.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StateDiffPayload<'a> {
    pub(crate) base_revision: u64,
    pub(crate) revision: u64,
    pub(crate) server_instance_id: &'a str,
    pub(crate) header: StateDiffHeader<'a>,
    pub(crate) sessions: StateDiffSessions<'a>,
    pub(crate) delegations: StateDiffRows<'a, DelegationStateSummary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StateDiffHeader<'a> {
    pub(crate) remote_transport_statuses: &'a [RemoteTransportStatus],
    pub(crate) codex: &'a CodexState,
    pub(crate) agent_readiness: &'a [AgentReadiness],
    pub(crate) preferences: &'a AppPreferences,
    #[serde(serialize_with = "serialize_state_diff_projects")]
    pub(crate) projects: &'a [Project],
    pub(crate) orchestrators: &'a [OrchestratorInstance],
    pub(crate) workspaces: &'a [WorkspaceLayoutSummary],
    pub(crate) delegation_waits: &'a [DelegationWaitRecord],
    pub(crate) test_run_waits: &'a [TestRunWaitRecord],
    pub(crate) session_waits_seq: u64,
    pub(crate) session_waits: &'a BTreeMap<String, Vec<SessionWaitView>>,
    pub(crate) test_run_overview: &'a TestRunOverviewSnapshot,
    pub(crate) pending_engram_mcp_revocation_session_ids: &'a [String],
}

/// Projects use the same client projection as `StateResponse::projects`.
fn serialize_state_diff_projects<S>(projects: &&[Project], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serialize_client_projects_with_engram_status(projects, serializer)
}

#[derive(Serialize)]
pub(crate) struct StateDiffSessions<'a> {
    pub(crate) changed: Vec<&'a StateSessionSummary>,
    #[serde(
        rename = "mirroredDelegationChildIds",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) mirrored_delegation_child_ids: Vec<&'a str>,
    pub(crate) removed: Vec<&'a str>,
    /// The full id sequence, present only when membership or order changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) order: Option<Vec<&'a str>>,
}

#[derive(Serialize)]
pub(crate) struct StateDiffRows<'a, T> {
    pub(crate) changed: Vec<&'a T>,
    pub(crate) removed: Vec<&'a str>,
}

#[cfg(test)]
thread_local! {
    /// Runs each time `state_diff_delegations` performs a value comparison.
    pub(crate) static TEST_BEFORE_DELEGATION_STATE_SUMMARY_COMPARE: std::cell::RefCell<
        Option<Box<dyn FnMut()>>,
    > = const { std::cell::RefCell::new(None) };
}

fn delegation_summaries_equal(
    left: &DelegationStateSummary,
    right: &DelegationStateSummary,
) -> bool {
    #[cfg(test)]
    TEST_BEFORE_DELEGATION_STATE_SUMMARY_COMPARE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
    left == right
}

/// Base keys absent from the cut, then touched keys absent from both.
fn state_diff_removed_keys<'a>(
    base_keys: impl Iterator<Item = &'a str>,
    touched: &'a BTreeSet<String>,
    current: &HashSet<&'a str>,
) -> Vec<&'a str> {
    let mut removed: Vec<&'a str> = base_keys.filter(|key| !current.contains(key)).collect();
    let mut listed: HashSet<&'a str> = removed.iter().copied().collect();
    for key in touched {
        let key = key.as_str();
        if !current.contains(key) && listed.insert(key) {
            removed.push(key);
        }
    }
    removed
}

fn state_diff_delegations<'a>(
    base: &'a Arc<[Arc<DelegationStateSummary>]>,
    current: &'a Arc<[Arc<DelegationStateSummary>]>,
    touched: &'a BTreeSet<String>,
) -> StateDiffRows<'a, DelegationStateSummary> {
    if touched.is_empty() && Arc::ptr_eq(base, current) {
        return StateDiffRows {
            changed: Vec::new(),
            removed: Vec::new(),
        };
    }
    if touched.is_empty()
        && base.len() == current.len()
        && base
            .iter()
            .zip(current.iter())
            .all(|(base_row, row)| Arc::ptr_eq(base_row, row))
    {
        return StateDiffRows {
            changed: Vec::new(),
            removed: Vec::new(),
        };
    }
    if Arc::ptr_eq(base, current)
        || (base.len() == current.len()
            && base
                .iter()
                .zip(current.iter())
                .all(|(base_row, row)| Arc::ptr_eq(base_row, row) || base_row.id == row.id))
    {
        let mut changed = Vec::new();
        let mut present_touched = if touched.is_empty() {
            HashSet::new()
        } else {
            HashSet::with_capacity(touched.len())
        };
        for (base_row, row) in base.iter().zip(current.iter()) {
            let is_touched = !touched.is_empty() && touched.contains(&row.id);
            if is_touched {
                present_touched.insert(row.id.as_str());
                changed.push(&**row);
            } else if !Arc::ptr_eq(base_row, row) && !delegation_summaries_equal(base_row, row) {
                changed.push(&**row);
            }
        }
        let removed = if touched.is_empty() {
            Vec::new()
        } else {
            touched
                .iter()
                .map(String::as_str)
                .filter(|key| !present_touched.contains(key))
                .collect()
        };
        return StateDiffRows { changed, removed };
    }
    let base_rows: HashMap<&'a str, &'a Arc<DelegationStateSummary>> =
        base.iter().map(|row| (row.id.as_str(), row)).collect();
    let changed = current
        .iter()
        .filter(|row| {
            touched.contains(&row.id)
                || base_rows.get(row.id.as_str()).is_none_or(|base_row| {
                    !Arc::ptr_eq(*base_row, *row) && !delegation_summaries_equal(base_row, row)
                })
        })
        .map(|row| &**row)
        .collect();
    let current_keys: HashSet<&'a str> = current.iter().map(|row| row.id.as_str()).collect();
    StateDiffRows {
        changed,
        removed: state_diff_removed_keys(
            base.iter().map(|row| row.id.as_str()),
            touched,
            &current_keys,
        ),
    }
}

pub(crate) fn state_diff_payload<'a>(
    base: &'a EmittedStateCut,
    cut: &'a ImmutableStateSnapshot,
    touched: &'a StateDiffTouchedKeys,
) -> StateDiffPayload<'a> {
    // Exhaustive on purpose: a new `StateResponse` field must decide whether
    // it is a header slice, a keyed collection, or carried elsewhere.
    let StateResponse {
        remote_transport_statuses,
        revision,
        server_instance_id,
        codex,
        agent_readiness,
        preferences,
        projects,
        orchestrators,
        workspaces,
        // A cut's header lists no sessions or delegations; `cut.sessions` and
        // `cut.delegations` hold them.
        sessions: _,
        mirrored_delegation_child_ids: _,
        queue_pause_reasons: _,
        delegations: _,
        delegation_waits,
        test_run_overview,
        test_run_waits,
        session_waits_seq,
        session_waits,
        pending_engram_mcp_revocation_session_ids,
    } = &cut.header;
    let base_sessions: HashMap<&'a str, &'a Arc<StateSessionSummary>> = base
        .sessions
        .iter()
        .map(|session| (session.id.as_str(), session))
        .collect();
    let changed: Vec<_> = cut
        .sessions
        .iter()
        .filter(|session| {
            touched.sessions.contains(&session.id)
                || base_sessions
                    .get(session.id.as_str())
                    .is_none_or(|base_session| !Arc::ptr_eq(*base_session, *session))
        })
        .map(|session| &**session)
        .collect();
    let current_ids: HashSet<&'a str> = cut
        .sessions
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    let same_order = base.sessions.len() == cut.sessions.len()
        && base
            .sessions
            .iter()
            .zip(&cut.sessions)
            .all(|(base_session, session)| base_session.id == session.id);
    StateDiffPayload {
        base_revision: base.revision,
        revision: *revision,
        server_instance_id,
        header: StateDiffHeader {
            remote_transport_statuses,
            codex,
            agent_readiness,
            preferences,
            projects,
            orchestrators,
            workspaces,
            delegation_waits,
            test_run_waits,
            session_waits_seq: *session_waits_seq,
            session_waits,
            test_run_overview,
            pending_engram_mcp_revocation_session_ids,
        },
        sessions: StateDiffSessions {
            mirrored_delegation_child_ids: mirrored_delegation_child_ids(changed.iter().copied())
                .collect(),
            changed,
            removed: state_diff_removed_keys(
                base.sessions.iter().map(|session| session.id.as_str()),
                &touched.sessions,
                &current_ids,
            ),
            order: (!same_order).then(|| {
                cut.sessions
                    .iter()
                    .map(|session| session.id.as_str())
                    .collect()
            }),
        },
        delegations: state_diff_delegations(
            &base.delegations,
            &cut.delegations,
            &touched.delegations,
        ),
    }
}

/// A full state the broadcaster sends as a diff base: today's bytes plus a
/// trailing `"stateDiffBase":true`. Clients that do not diff ignore the field.
#[derive(Serialize)]
pub(crate) struct MarkedStateResponse<'a> {
    #[serde(flatten)]
    pub(crate) state: &'a StateResponse,
    #[serde(rename = "stateDiffBase")]
    pub(crate) state_diff_base: bool,
}

/// Serializes a materialized cut exactly as the full `state` event has always
/// carried it, with the diff-base mark when `marked`.
fn serialize_full_state_response(state: &StateResponse, marked: bool) -> Option<String> {
    let payload = if marked {
        encode_sse_json(
            "state",
            &MarkedStateResponse {
                state,
                state_diff_base: true,
            },
        )
    } else {
        encode_sse_json("state", state)
    };
    match payload {
        Ok(payload) => Some(payload),
        Err(err) => {
            observe_output_limit("sse_full_cut", &err, Some(state.revision));
            None
        }
    }
}

/// Serializes a materialized cut filtered down to native-only sessions and
/// orchestrators for `nativeOnly=1` host-to-host subscribers.
fn serialize_native_state_response(state: StateResponse) -> Option<String> {
    let revision = state.revision;
    let native = filter_state_response_native_only(state);
    match encode_sse_json("state", &native) {
        Ok(payload) => Some(payload),
        Err(err) => {
            observe_output_limit("sse_native_cut", &err, Some(revision));
            None
        }
    }
}

/// Why the broadcaster sent a marked full state instead of a diff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StateDiffRebase {
    /// Worker start, or a pre-built snapshot left no comparable base.
    NoBase,
    Lag,
    /// The previous emission failed to serialize.
    Failure,
    /// The previous emission reached no subscriber: nothing failed, but no
    /// client holds that cut either.
    NoReceivers,
    AlignmentRequest,
    NewInstance,
}

/// Host-wide broadcaster counters, read by the persistence diagnostics route.
#[derive(Default)]
pub(crate) struct StateDiffCounters {
    pub(crate) diffs_emitted: AtomicU64,
    marked_no_base: AtomicU64,
    marked_lag: AtomicU64,
    marked_failure: AtomicU64,
    marked_no_receivers: AtomicU64,
    marked_alignment_request: AtomicU64,
    marked_new_instance: AtomicU64,
    legacy_paired_full_states: AtomicU64,
    /// `POST /api/events/full-state` calls with `mode: "cut"`.
    pub(crate) cut_requests: AtomicU64,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StateDiffCountersSnapshot {
    pub(crate) diffs_emitted: u64,
    pub(crate) marked_full_states: StateDiffMarkedCounts,
    legacy_paired_full_states: u64,
    pub(crate) cut_requests: u64,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StateDiffMarkedCounts {
    no_base: u64,
    pub(crate) lag: u64,
    pub(crate) failure: u64,
    no_receivers: u64,
    pub(crate) alignment_request: u64,
    new_instance: u64,
}

impl StateDiffCounters {
    fn count_marked(&self, reason: StateDiffRebase) {
        let counter = match reason {
            StateDiffRebase::NoBase => &self.marked_no_base,
            StateDiffRebase::Lag => &self.marked_lag,
            StateDiffRebase::Failure => &self.marked_failure,
            StateDiffRebase::NoReceivers => &self.marked_no_receivers,
            StateDiffRebase::AlignmentRequest => &self.marked_alignment_request,
            StateDiffRebase::NewInstance => &self.marked_new_instance,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> StateDiffCountersSnapshot {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        StateDiffCountersSnapshot {
            diffs_emitted: read(&self.diffs_emitted),
            marked_full_states: StateDiffMarkedCounts {
                no_base: read(&self.marked_no_base),
                lag: read(&self.marked_lag),
                failure: read(&self.marked_failure),
                no_receivers: read(&self.marked_no_receivers),
                alignment_request: read(&self.marked_alignment_request),
                new_instance: read(&self.marked_new_instance),
            },
            legacy_paired_full_states: read(&self.legacy_paired_full_states),
            cut_requests: read(&self.cut_requests),
        }
    }
}

/// Worker-local diff state. Created when the broadcaster thread starts and
/// dropped only after its final drain, so closing never discards a base that
/// late work still diffs from.
pub(crate) struct StateDiffProducer {
    pub(crate) base: Option<EmittedStateCut>,
    pub(crate) touched: StateDiffTouchedKeys,
    /// Why there is no base; the next marked full state is counted under it.
    pub(crate) rebase: StateDiffRebase,
    /// The newest full-state request generation a delivered marked full
    /// state has answered. A cut captured at a newer generation goes out
    /// marked; an older cut cannot answer a later request.
    pub(crate) satisfied_generation: u64,
}

impl Default for StateDiffProducer {
    fn default() -> Self {
        Self {
            base: None,
            touched: StateDiffTouchedKeys::default(),
            rebase: StateDiffRebase::NoBase,
            satisfied_generation: 0,
        }
    }
}

impl StateDiffProducer {
    pub(crate) fn forward(&mut self, work: StateBroadcastWork, senders: &StateBroadcastSenders) {
        match work {
            StateBroadcastWork::ImmutableSnapshot(snapshot) => {
                self.forward_cut(snapshot, true, senders)
            }
            StateBroadcastWork::LocalUiImmutableSnapshot(snapshot) => {
                self.forward_cut(snapshot, false, senders)
            }
            StateBroadcastWork::Delta(event) => {
                self.touched.record(&event);
                if !forward_state_broadcast_work(StateBroadcastWork::Delta(event), senders) {
                    self.reset(StateDiffRebase::Failure);
                }
            }
            StateBroadcastWork::LocalUiDelta(event) => {
                self.touched.record(&event);
                if !forward_state_broadcast_work(StateBroadcastWork::LocalUiDelta(event), senders) {
                    self.reset(StateDiffRebase::Failure);
                }
            }
            // A pre-built snapshot goes to every connection unmarked and
            // leaves no comparable base; diffs restart from the next cut.
            work @ (StateBroadcastWork::Snapshot(_) | StateBroadcastWork::LocalUiSnapshot(_)) => {
                self.reset(StateDiffRebase::NoBase);
                if !forward_state_broadcast_work(work, senders) {
                    self.reset(StateDiffRebase::Failure);
                }
            }
            // A loss means clients recover from a full state; the base and
            // touched keys are discarded before the marker goes out.
            StateBroadcastWork::Lagged => {
                self.reset(StateDiffRebase::Lag);
                forward_state_broadcast_work(StateBroadcastWork::Lagged, senders);
            }
            StateBroadcastWork::UiLagged => {
                self.reset(StateDiffRebase::Lag);
                forward_state_broadcast_work(StateBroadcastWork::UiLagged, senders);
            }
            StateBroadcastWork::NativeLagged => {
                forward_state_broadcast_work(StateBroadcastWork::NativeLagged, senders);
            }
            StateBroadcastWork::Drain => panic!("drain is handled by the owned broadcaster"),
        }
    }

    pub(crate) fn reset(&mut self, reason: StateDiffRebase) {
        self.base = None;
        self.touched = StateDiffTouchedKeys::default();
        self.rebase = reason;
    }

    fn emit_native_state_response(state: StateResponse, senders: &StateBroadcastSenders) {
        if let Some(native_payload) = serialize_native_state_response(state) {
            let _ = senders.send_native_state(native_payload);
        } else {
            senders.send_native_lagged();
        }
    }

    /// Sends the cut as a marked full state to every UI connection, and
    /// independently emits a native-only snapshot when native state changed.
    /// Only a delivered UI snapshot becomes the diff base.
    fn emit_marked_cut(
        &mut self,
        snapshot: ImmutableStateSnapshot,
        reason: StateDiffRebase,
        native_relevant: bool,
        senders: &StateBroadcastSenders,
    ) {
        let next_base = EmittedStateCut::capture(&snapshot);
        let request_generation = snapshot.request_generation;
        let state = snapshot.materialize();
        if let Some(payload) = serialize_full_state_response(&state, true) {
            if senders.send_state(payload) {
                senders.diff_counters.count_marked(reason);
                self.base = Some(next_base);
                // Every request this cut was captured after is answered.
                self.satisfied_generation = self.satisfied_generation.max(request_generation);
            } else {
                self.rebase = StateDiffRebase::NoReceivers;
            }
        } else {
            self.reset(StateDiffRebase::Failure);
            let _ = senders.stream_events.send(SseStreamEvent::Lagged);
        }
        if native_relevant && senders.native_only_demand() {
            Self::emit_native_state_response(state, senders);
        }
    }

    /// Sends the unmarked full state legacy UI connections receive, and
    /// independently emits the native-only snapshot `nativeOnly=1` peer
    /// connections receive. Returns only the legacy UI outcome so a UI budget
    /// failure cannot suppress an encodable native snapshot and a native-only
    /// error cannot reset the UI diff base.
    fn send_full_pairs(
        snapshot: ImmutableStateSnapshot,
        senders: &StateBroadcastSenders,
        legacy_demand: bool,
        native_demand: bool,
    ) -> Result<(), StateDiffRebase> {
        let state = snapshot.materialize();
        let legacy_outcome = if legacy_demand {
            if let Some(payload) = serialize_full_state_response(&state, false) {
                if senders.send_legacy_state(payload) {
                    senders
                        .diff_counters
                        .legacy_paired_full_states
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(())
                } else {
                    Err(StateDiffRebase::NoReceivers)
                }
            } else {
                let _ = senders.stream_events.send(SseStreamEvent::Lagged);
                Err(StateDiffRebase::Failure)
            }
        } else {
            Ok(())
        };
        if native_demand {
            Self::emit_native_state_response(state, senders);
        }
        legacy_outcome
    }

    pub(crate) fn forward_cut(
        &mut self,
        mut snapshot: ImmutableStateSnapshot,
        native_relevant: bool,
        senders: &StateBroadcastSenders,
    ) {
        // The worker holds no StateInner guard here.
        snapshot.project_pending_sessions();
        snapshot.prepare_test_run_activity();
        // The same consumer hooks as the full-state path, which a diff skips.
        #[cfg(test)]
        let snapshot = {
            let mut snapshot = snapshot;
            TEST_BEFORE_STATE_SERIALIZE.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
            if let Some(hook) = snapshot.before_materialize.take() {
                hook();
            }
            snapshot
        };
        let touched = std::mem::take(&mut self.touched);
        // Only a cut captured after an unanswered request answers it; an
        // older cut still in flight carries an older generation.
        let alignment_requested = snapshot.request_generation > self.satisfied_generation;
        // Every path below leaves no base unless its emission succeeded.
        let base = match self.base.take() {
            None => Err(self.rebase),
            Some(base) if base.server_instance_id != snapshot.header.server_instance_id => {
                Err(StateDiffRebase::NewInstance)
            }
            Some(_) if alignment_requested => Err(StateDiffRebase::AlignmentRequest),
            Some(base) => Ok(base),
        };
        let base = match base {
            Ok(base) => base,
            Err(reason) => return self.emit_marked_cut(snapshot, reason, native_relevant, senders),
        };
        if snapshot.header.revision <= base.revision {
            // A publication without a revision bump: a client at the base's
            // revision would ignore a diff to this one, so its changes must
            // ride the next diff instead. Keep the old base and every touched
            // key; Arc identity against that base still finds this cut's
            // changes. Legacy UI and native-only peer connections get full state.
            self.base = Some(base);
            self.touched = touched;
            let legacy_demand = senders.legacy_state_demand();
            let native_demand = native_relevant && senders.native_only_demand();
            if legacy_demand || native_demand {
                // A failed legacy pair emits Lagged on stream_events, so reset
                // the diff base on failure; no-receivers leaves it intact.
                if Self::send_full_pairs(snapshot, senders, legacy_demand, native_demand)
                    == Err(StateDiffRebase::Failure)
                {
                    self.reset(StateDiffRebase::Failure);
                }
            }
            return;
        }
        // Ends the payload's borrow of `snapshot` before a failure needs it.
        let diff = encode_sse_json("stateDiff", &state_diff_payload(&base, &snapshot, &touched));
        let diff = match diff {
            Ok(diff) => diff,
            Err(err) => {
                observe_output_limit("sse_state_diff", &err, Some(snapshot.header.revision));
                let _ = senders.stream_events.send(SseStreamEvent::Lagged);
                // No base: the next cut goes out marked, counted as a
                // failure. Legacy and native-only connections still get this
                // cut in full.
                self.rebase = StateDiffRebase::Failure;
                let legacy_demand = senders.legacy_state_demand();
                let native_demand = native_relevant && senders.native_only_demand();
                if legacy_demand || native_demand {
                    let _ = Self::send_full_pairs(snapshot, senders, legacy_demand, native_demand);
                }
                return;
            }
        };
        let next_base = EmittedStateCut::capture(&snapshot);
        let mut outcome = if senders.send_state_diff(diff) {
            senders
                .diff_counters
                .diffs_emitted
                .fetch_add(1, Ordering::Relaxed);
            Ok(())
        } else {
            Err(StateDiffRebase::NoReceivers)
        };
        // Read after the diff is out: legacy and native-only connections count
        // themselves before subscribing, so any that could have seen this diff
        // are counted here.
        let legacy_demand = senders.legacy_state_demand();
        let native_demand = native_relevant && senders.native_only_demand();
        if legacy_demand || native_demand {
            let paired = Self::send_full_pairs(snapshot, senders, legacy_demand, native_demand);
            if legacy_demand {
                outcome = outcome.and(paired);
            }
        }
        match outcome {
            Ok(()) => self.base = Some(next_base),
            Err(reason) => self.rebase = reason,
        }
    }
}
