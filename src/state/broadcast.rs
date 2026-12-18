// The broadcaster's mailbox and the channels it publishes to.
// `StateBroadcastMailbox` keeps published snapshots and deltas in order
// for the consumer: a snapshot replaces a snapshot that is last in the
// queue, and a full queue evicts its oldest entry and raises a loss
// signal the consumer gets first. `StateBroadcastSenders` hold the
// channel of `SseStreamEvent`s that `/api/events` streams, and
// `forward_state_broadcast_work` sends one piece of work through them. The
// mailbox's tests are at the end. New file, split from state.rs.

use crate::output::encoding::{encode_sse_json, observe_output_limit};
use crate::state::broadcast_diff::StateDiffCounters;
use crate::state::broadcast_worker::ImmutableStateSnapshot;
#[cfg(test)]
use crate::state::sse_broadcast::TEST_BEFORE_STATE_SERIALIZE;
#[cfg(test)]
use crate::test_run::TestRunOverviewSnapshot;
#[cfg(test)]
use crate::turns::AppPreferences;
#[cfg(test)]
use crate::wire::CodexState;
use crate::wire::{DeltaEvent, StateResponse, mirrored_delegation_child_ids};
use serde::Serialize;
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::broadcast;

/// Filters a host state snapshot down to resources natively owned by this host
/// (`remote_id.is_none()`), preserving revision and server identity for
/// host-to-host synchronization.
pub(crate) fn filter_state_response_native_only(mut state: StateResponse) -> StateResponse {
    state.sessions.retain(|session| session.remote_id.is_none());
    state
        .orchestrators
        .retain(|orchestrator| orchestrator.remote_id.is_none());
    let native_session_ids = state
        .sessions
        .iter()
        .map(|session| session.id.as_str())
        .collect::<HashSet<_>>();
    state
        .mirrored_delegation_child_ids
        .retain(|session_id| native_session_ids.contains(session_id.as_str()));
    state
        .queue_pause_reasons
        .retain(|session_id, _| native_session_ids.contains(session_id.as_str()));
    state
        .pending_engram_mcp_revocation_session_ids
        .retain(|session_id| native_session_ids.contains(session_id.as_str()));
    state
}

pub(crate) enum StateBroadcastWork {
    Snapshot(StateResponse),
    LocalUiSnapshot(StateResponse),
    ImmutableSnapshot(ImmutableStateSnapshot),
    LocalUiImmutableSnapshot(ImmutableStateSnapshot),
    Drain,
    Delta(DeltaEvent),
    LocalUiDelta(DeltaEvent),
    /// Pending work was dropped at capacity for both UI and native-only peer
    /// scopes: consumers on both channels must resync.
    Lagged,
    /// Pending local-UI-only work was dropped at capacity without losing any
    /// native-visible peer work: only UI consumers must resync.
    UiLagged,
    /// Pending native-only peer work was dropped at capacity without losing
    /// UI work: only native-only peer consumers must resync.
    #[cfg_attr(not(test), allow(dead_code))]
    NativeLagged,
}

fn is_snapshot_work(work: &StateBroadcastWork) -> bool {
    matches!(
        work,
        StateBroadcastWork::Snapshot(_)
            | StateBroadcastWork::LocalUiSnapshot(_)
            | StateBroadcastWork::ImmutableSnapshot(_)
            | StateBroadcastWork::LocalUiImmutableSnapshot(_)
    )
}

fn is_local_ui_only_work(work: &StateBroadcastWork) -> bool {
    matches!(
        work,
        StateBroadcastWork::LocalUiSnapshot(_)
            | StateBroadcastWork::LocalUiImmutableSnapshot(_)
            | StateBroadcastWork::LocalUiDelta(_)
    )
}

fn snapshot_is_native_relevant(work: &StateBroadcastWork) -> bool {
    matches!(
        work,
        StateBroadcastWork::Snapshot(_) | StateBroadcastWork::ImmutableSnapshot(_)
    )
}

fn promote_snapshot_to_native_relevant(work: StateBroadcastWork) -> StateBroadcastWork {
    match work {
        StateBroadcastWork::LocalUiSnapshot(snapshot) => StateBroadcastWork::Snapshot(snapshot),
        StateBroadcastWork::LocalUiImmutableSnapshot(snapshot) => {
            StateBroadcastWork::ImmutableSnapshot(snapshot)
        }
        other => other,
    }
}

#[cfg(test)]
impl StateBroadcastWork {
    pub(crate) fn revision(&self) -> Option<u64> {
        match self {
            Self::Snapshot(snapshot) | Self::LocalUiSnapshot(snapshot) => Some(snapshot.revision),
            Self::ImmutableSnapshot(snapshot) | Self::LocalUiImmutableSnapshot(snapshot) => {
                Some(snapshot.header.revision)
            }
            Self::Drain => None,
            Self::Delta(event) | Self::LocalUiDelta(event) => Some(event.revision()),
            Self::Lagged | Self::UiLagged | Self::NativeLagged => None,
        }
    }
}

pub(crate) const STATE_BROADCAST_MAILBOX_CAPACITY: usize = 256;

/// The most replaced or evicted snapshots kept for the consumer to dispose of.
pub(crate) const STATE_BROADCAST_RETIRED_LIMIT: usize = 4;

#[derive(Default)]
pub(crate) struct StateBroadcastPending {
    pub(crate) work: VecDeque<StateBroadcastWork>,
    // Replaced or evicted snapshots. Producers hold StateInner while they
    // publish, and an unprojected cut may own the last handle to detached
    // session rows, so the consumer drops these after releasing the mailbox.
    pub(crate) retired: Vec<StateBroadcastWork>,
    pub(crate) ui_lagged: bool,
    pub(crate) native_lagged: bool,
    pub(crate) closing: bool,
    pub(crate) stopped: bool,
}

impl StateBroadcastPending {
    /// Keeps a replaced or evicted snapshot for off-lock disposal, within
    /// `STATE_BROADCAST_RETIRED_LIMIT`. Past it, while the consumer is held
    /// up, the producer drops the oldest itself: that costs only the rows
    /// written since its capture, which their writers already copied.
    /// Deltas and markers own no rows and are dropped here.
    fn retire(&mut self, work: StateBroadcastWork) {
        if !is_snapshot_work(&work) {
            return;
        }
        if self.retired.len() >= STATE_BROADCAST_RETIRED_LIMIT {
            self.retired.remove(0);
        }
        self.retired.push(work);
    }

    pub(crate) fn enqueue(&mut self, work: StateBroadcastWork) {
        if self.work.len() >= STATE_BROADCAST_MAILBOX_CAPACITY {
            let incoming_local_ui_only = is_local_ui_only_work(&work);
            // Prefer evicting the oldest local-UI-only item so local proxy
            // bursts never evict native peer-visible events (such as a native
            // SessionCreated delta) and never trigger spurious peer lag.
            if let Some(evict_index) = self.work.iter().position(is_local_ui_only_work) {
                if let Some(evicted) = self.work.remove(evict_index) {
                    self.retire(evicted);
                }
                self.ui_lagged = true;
                self.work.push_back(work);
                return;
            }
            if incoming_local_ui_only {
                // Queue is full of native-visible work: drop the incoming
                // local-UI-only item rather than evicting peer-visible work.
                self.retire(work);
                self.ui_lagged = true;
                return;
            }
            if let Some(evicted) = self.work.pop_front() {
                self.retire(evicted);
            }
            // Kept outside the bounded queue: further overflow cannot evict
            // the recovery signal. The consumer sees it before retained work.
            self.ui_lagged = true;
            self.native_lagged = true;
        }
        self.work.push_back(work);
    }

    pub(crate) fn pop_front(&mut self) -> Option<StateBroadcastWork> {
        match (
            std::mem::take(&mut self.ui_lagged),
            std::mem::take(&mut self.native_lagged),
        ) {
            (true, true) => Some(StateBroadcastWork::Lagged),
            (true, false) => Some(StateBroadcastWork::UiLagged),
            (false, true) => Some(StateBroadcastWork::NativeLagged),
            (false, false) => self.work.pop_front(),
        }
    }
}

#[derive(Default)]
pub(crate) struct StateBroadcastMailbox {
    pub(crate) pending: Mutex<StateBroadcastPending>,
    pub(crate) work_available: Condvar,
    #[cfg(test)]
    pub(crate) before_forward: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl StateBroadcastMailbox {
    pub(crate) fn publish_snapshot(&self, snapshot: StateResponse) {
        self.publish_snapshot_work(StateBroadcastWork::Snapshot(snapshot));
    }

    pub(crate) fn publish_local_ui_snapshot(&self, snapshot: StateResponse) {
        self.publish_snapshot_work(StateBroadcastWork::LocalUiSnapshot(snapshot));
    }

    pub(crate) fn publish_snapshot_work(&self, work: StateBroadcastWork) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(!pending.stopped);
        if pending.work.back().is_some_and(is_snapshot_work) {
            let keep_native = snapshot_is_native_relevant(pending.work.back().unwrap());
            let work = if keep_native {
                promote_snapshot_to_native_relevant(work)
            } else {
                work
            };
            let replaced = std::mem::replace(pending.work.back_mut().unwrap(), work);
            pending.retire(replaced);
        } else {
            pending.enqueue(work);
        }
        self.work_available.notify_one();
    }

    pub(crate) fn publish_delta(&self, event: DeltaEvent) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.enqueue(StateBroadcastWork::Delta(event));
        self.work_available.notify_one();
    }

    pub(crate) fn publish_local_ui_delta(&self, event: DeltaEvent) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.enqueue(StateBroadcastWork::LocalUiDelta(event));
        self.work_available.notify_one();
    }

    pub(crate) fn recv_next(&self) -> StateBroadcastWork {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            // The consumer holds no StateInner guard: dispose of retired work
            // here, after the mailbox is released.
            let retired = std::mem::take(&mut pending.retired);
            if let Some(work) = pending.pop_front() {
                drop(pending);
                drop(retired);
                return work;
            }
            if pending.closing {
                drop(pending);
                drop(retired);
                return StateBroadcastWork::Drain;
            }
            if !retired.is_empty() {
                drop(pending);
                drop(retired);
                pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            }
            pending = self
                .work_available
                .wait(pending)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    pub(crate) fn take_pending_for_test(&self) -> Vec<StateBroadcastWork> {
        let mut pending = self
            .pending
            .lock()
            .expect("state broadcast mailbox mutex poisoned");
        let retired = std::mem::take(&mut pending.retired);
        let mut drained = Vec::new();
        while let Some(work) = pending.pop_front() {
            drained.push(work);
        }
        drop(pending);
        drop(retired);
        drained
    }
}

/// One `/api/events` event, a state snapshot, a state diff or a delta, as the
/// broadcaster published it (`StateBroadcastSenders::stream_events`).
#[derive(Clone, Debug)]
pub(crate) enum SseStreamEvent {
    /// A full snapshot every connection forwards. The broadcaster marks one it
    /// sends as a diff base with `stateDiffBase: true`; snapshots from paths
    /// that never diff carry no mark.
    State(Arc<str>),
    /// A full snapshot of the same cut as an accompanying `StateDiff`, sent
    /// only while legacy connections exist; opted-in connections drop it.
    LegacyState(Arc<str>),
    /// A cumulative diff from the broadcaster's last emitted cut, forwarded
    /// only by connections that opted in (`/api/events?stateDiff=1`).
    StateDiff(Arc<str>),
    Delta(Arc<str>),
    Lagged,
}

/// One `/api/events?nativeOnly=1` event for host-to-host peer synchronization.
/// Carried on its own bounded channel so local UI proxy traffic cannot evict
/// native peer frames and native peer frames cannot evict UI frames.
#[derive(Clone, Debug)]
pub(crate) enum NativeSseStreamEvent {
    State(Arc<str>),
    Delta(Arc<str>),
    Lagged,
}

/// The broadcast channels a published snapshot or delta goes to.
///
/// `stream_events` carries snapshots and deltas together, in the order they
/// were published: it is what `/api/events` streams. Two channels merged by
/// the reader cannot keep that order, and a snapshot that overtakes an older
/// delta makes the client drop the delta while the snapshot carries none of
/// its message. Test builds also send each payload to a per-kind channel, so a
/// test can observe snapshots or deltas alone; production builds have no such
/// channel and make no second copy of a payload.
///
/// `legacy_state_subscribers` counts live `/api/events` connections that did
/// not opt into `stateDiff`. The broadcaster serializes a full snapshot beside
/// each diff only while that count is positive.
/// `full_state_request_generation` counts requests for a marked full state (a
/// new diff base): an opted-in connection and `POST /api/events/full-state`
/// each increment it. Every cut records the generation it was captured at, so
/// only a cut captured after a request can answer it.
#[derive(Clone)]
pub(crate) struct StateBroadcastSenders {
    pub(crate) stream_events: broadcast::Sender<SseStreamEvent>,
    pub(crate) native_stream_events: broadcast::Sender<NativeSseStreamEvent>,
    pub(crate) legacy_state_subscribers: Arc<AtomicUsize>,
    pub(crate) native_only_subscribers: Arc<AtomicUsize>,
    pub(crate) full_state_request_generation: Arc<AtomicU64>,
    pub(crate) diff_counters: Arc<StateDiffCounters>,
    #[cfg(test)]
    pub(crate) state_events: broadcast::Sender<String>,
    #[cfg(test)]
    pub(crate) delta_events: broadcast::Sender<String>,
    #[cfg(test)]
    pub(crate) state_diff_events: broadcast::Sender<String>,
}

impl StateBroadcastSenders {
    /// Sends one serialized state snapshot that every connection forwards.
    /// The ordered stream gets it first, so a test that has seen a payload on
    /// a per-kind channel knows the ordered stream already holds it. Returns
    /// whether the ordered stream had a receiver.
    pub(crate) fn send_state(&self, payload: String) -> bool {
        #[cfg(test)]
        let observed = payload.clone();
        let sent = self
            .stream_events
            .send(SseStreamEvent::State(Arc::from(payload)))
            .is_ok();
        #[cfg(test)]
        let _ = self.state_events.send(observed);
        sent
    }

    /// Sends the full snapshot that accompanies a diff of the same cut, for
    /// legacy connections only. Test builds observe it with other snapshots.
    pub(crate) fn send_legacy_state(&self, payload: String) -> bool {
        #[cfg(test)]
        let observed = payload.clone();
        let sent = self
            .stream_events
            .send(SseStreamEvent::LegacyState(Arc::from(payload)))
            .is_ok();
        #[cfg(test)]
        let _ = self.state_events.send(observed);
        sent
    }

    /// Sends one serialized native-only state snapshot on the dedicated
    /// `nativeOnly=1` host-to-host peer channel.
    pub(crate) fn send_native_state(&self, payload: String) -> bool {
        self.native_stream_events
            .send(NativeSseStreamEvent::State(Arc::from(payload)))
            .is_ok()
    }

    /// Sends one serialized native-only delta on the dedicated `nativeOnly=1`
    /// host-to-host peer channel.
    pub(crate) fn send_native_delta(&self, payload: String) -> bool {
        self.native_stream_events
            .send(NativeSseStreamEvent::Delta(Arc::from(payload)))
            .is_ok()
    }

    /// Signals lag recovery on the dedicated `nativeOnly=1` host-to-host peer
    /// channel without disturbing local UI connections.
    pub(crate) fn send_native_lagged(&self) {
        let _ = self.native_stream_events.send(NativeSseStreamEvent::Lagged);
    }

    /// Sends one serialized state diff, in the same order as the others.
    pub(crate) fn send_state_diff(&self, payload: String) -> bool {
        #[cfg(test)]
        let observed = payload.clone();
        let sent = self
            .stream_events
            .send(SseStreamEvent::StateDiff(Arc::from(payload)))
            .is_ok();
        #[cfg(test)]
        let _ = self.state_diff_events.send(observed);
        sent
    }

    /// Whether a full snapshot must accompany a diff. Test builds also count
    /// observers of the per-kind snapshot channel, which expect every cut as
    /// a full snapshot exactly as a legacy connection does.
    pub(crate) fn legacy_state_demand(&self) -> bool {
        let legacy = self
            .legacy_state_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0;
        #[cfg(test)]
        let legacy = legacy || self.state_events.receiver_count() > 0;
        legacy
    }

    /// Whether any `nativeOnly=1` peer connection is listening for filtered
    /// native-only state snapshots and deltas.
    pub(crate) fn native_only_demand(&self) -> bool {
        self.native_only_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    }

    /// Whether any SSE state subscriber can observe a synchronously forwarded
    /// snapshot (`stream_events`, or `native_stream_events` when
    /// `native_only_demand()` is active and the cut is not local-UI-only;
    /// test builds also count `state_events` receivers).
    pub(crate) fn has_state_subscribers(&self, local_ui_only: bool) -> bool {
        let has_ui = self.stream_events.receiver_count() > 0;
        #[cfg(test)]
        let has_ui = has_ui || self.state_events.receiver_count() > 0;
        has_ui || (!local_ui_only && self.native_only_demand())
    }

    /// Sends one serialized delta, in the same order as [`Self::send_state`].
    #[cfg(test)]
    pub(crate) fn send_delta(&self, payload: String) {
        let observed = payload.clone();
        let _ = self
            .stream_events
            .send(SseStreamEvent::Delta(Arc::from(payload)));
        let _ = self.delta_events.send(observed);
    }

    fn encode_delta_payload(
        event: &DeltaEvent,
    ) -> Result<String, crate::output::encoding::OutputEncodingError> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ClassifiedDelta<'a> {
            #[serde(flatten)]
            event: &'a DeltaEvent,
            mirrored_delegation_child_ids: Vec<&'a str>,
        }
        let ids = mirrored_delegation_child_ids(event.session_summaries()).collect::<Vec<_>>();
        if ids.is_empty() {
            encode_sse_json("delta", event)
        } else {
            encode_sse_json(
                "delta",
                &ClassifiedDelta {
                    event,
                    mirrored_delegation_child_ids: ids,
                },
            )
        }
    }

    pub(crate) fn send_delta_event(&self, event: &DeltaEvent) -> bool {
        self.send_delta_event_with_scope(event, false)
    }

    pub(crate) fn send_local_ui_delta_event(&self, event: &DeltaEvent) -> bool {
        self.send_delta_event_with_scope(event, true)
    }

    fn send_delta_event_with_scope(&self, event: &DeltaEvent, local_ui_only: bool) -> bool {
        let ui_encoded = Self::encode_delta_payload(event);
        let ui_ok = match &ui_encoded {
            Ok(payload) => {
                // The private lifecycle channel keeps the original canonical event
                // for custody tests. Public transport receives counters/invalidation
                // only; its integration tests observe stream_events.
                #[cfg(test)]
                let observed = match event {
                    DeltaEvent::TestRunsInvalidated {
                        internal: Some(event),
                        ..
                    } => Some(serde_json::to_string(event).expect("canonical test-run event")),
                    DeltaEvent::TestRunsInvalidated { internal: None, .. } => None,
                    _ => Some(payload.clone()),
                };
                let _ = self
                    .stream_events
                    .send(SseStreamEvent::Delta(Arc::from(payload.as_str())));
                #[cfg(test)]
                if let Some(observed) = observed {
                    let _ = self.delta_events.send(observed);
                }
                true
            }
            Err(error) => {
                observe_output_limit("sse_delta", error, Some(event.revision()));
                let _ = self.stream_events.send(SseStreamEvent::Lagged);
                false
            }
        };

        if !local_ui_only && self.native_only_demand() {
            match event {
                DeltaEvent::OrchestratorsUpdated {
                    revision,
                    orchestrators,
                    sessions,
                } if orchestrators
                    .iter()
                    .any(|orchestrator| orchestrator.remote_id.is_some())
                    || sessions.iter().any(|session| session.remote_id.is_some()) =>
                {
                    let native_event = DeltaEvent::OrchestratorsUpdated {
                        revision: *revision,
                        orchestrators: orchestrators
                            .iter()
                            .filter(|orchestrator| orchestrator.remote_id.is_none())
                            .cloned()
                            .collect(),
                        sessions: sessions
                            .iter()
                            .filter(|session| session.remote_id.is_none())
                            .cloned()
                            .collect(),
                    };
                    match Self::encode_delta_payload(&native_event) {
                        Ok(native_payload) => {
                            self.send_native_delta(native_payload);
                        }
                        Err(error) => {
                            observe_output_limit("sse_native_delta", &error, Some(*revision));
                            self.send_native_lagged();
                        }
                    }
                }
                _ => match ui_encoded {
                    Ok(payload) => {
                        self.send_native_delta(payload);
                    }
                    Err(error) => {
                        observe_output_limit("sse_native_delta", &error, Some(event.revision()));
                        self.send_native_lagged();
                    }
                },
            }
        }
        ui_ok
    }
}

pub(crate) fn forward_state_broadcast_work(
    work: StateBroadcastWork,
    senders: &StateBroadcastSenders,
) -> bool {
    #[cfg(test)]
    TEST_BEFORE_STATE_SERIALIZE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    match work {
        StateBroadcastWork::Snapshot(snapshot) => {
            let revision = snapshot.revision;
            let ui_ok = match encode_sse_json("state", &snapshot) {
                Ok(payload) => {
                    senders.send_state(payload);
                    true
                }
                Err(err) => {
                    observe_output_limit("sse_state", &err, Some(revision));
                    let _ = senders.stream_events.send(SseStreamEvent::Lagged);
                    false
                }
            };
            if senders.native_only_demand() {
                let native_snapshot = filter_state_response_native_only(snapshot);
                match encode_sse_json("state", &native_snapshot) {
                    Ok(native_payload) => {
                        senders.send_native_state(native_payload);
                    }
                    Err(err) => {
                        observe_output_limit("sse_native_state", &err, Some(revision));
                        senders.send_native_lagged();
                    }
                }
            }
            ui_ok
        }
        StateBroadcastWork::LocalUiSnapshot(snapshot) => {
            match encode_sse_json("state", &snapshot) {
                Ok(payload) => {
                    senders.send_state(payload);
                    true
                }
                Err(err) => {
                    observe_output_limit("sse_state", &err, Some(snapshot.revision));
                    let _ = senders.stream_events.send(SseStreamEvent::Lagged);
                    false
                }
            }
        }
        StateBroadcastWork::ImmutableSnapshot(snapshot) => forward_state_broadcast_work(
            StateBroadcastWork::Snapshot(snapshot.materialize()),
            senders,
        ),
        StateBroadcastWork::LocalUiImmutableSnapshot(snapshot) => forward_state_broadcast_work(
            StateBroadcastWork::LocalUiSnapshot(snapshot.materialize()),
            senders,
        ),
        StateBroadcastWork::Drain => panic!("drain is handled by the owned broadcaster"),
        StateBroadcastWork::Delta(event) => senders.send_delta_event(&event),
        StateBroadcastWork::LocalUiDelta(event) => senders.send_local_ui_delta_event(&event),
        StateBroadcastWork::Lagged => {
            let _ = senders.stream_events.send(SseStreamEvent::Lagged);
            senders.send_native_lagged();
            true
        }
        StateBroadcastWork::UiLagged => {
            let _ = senders.stream_events.send(SseStreamEvent::Lagged);
            true
        }
        StateBroadcastWork::NativeLagged => {
            senders.send_native_lagged();
            true
        }
    }
}

#[cfg(test)]
mod state_broadcast_mailbox_tests {
    use super::*;

    #[test]
    fn state_broadcast_mailbox_overflow_preserves_a_recovery_notification() {
        let mailbox = StateBroadcastMailbox::default();
        for revision in 0..=STATE_BROADCAST_MAILBOX_CAPACITY as u64 {
            mailbox.publish_delta(delta(revision));
        }
        let pending = mailbox.take_pending_for_test();
        assert_eq!(
            pending.len(),
            STATE_BROADCAST_MAILBOX_CAPACITY + 1,
            "retained work must include a recovery marker for the lost delta"
        );
        assert!(matches!(pending.first(), Some(StateBroadcastWork::Lagged)));
        // The oldest delta was dropped; the retained ones keep their order.
        assert_eq!(pending[1].revision(), Some(1));
        assert_eq!(
            pending.last().and_then(StateBroadcastWork::revision),
            Some(STATE_BROADCAST_MAILBOX_CAPACITY as u64)
        );
        assert!(mailbox.take_pending_for_test().is_empty());
    }

    #[test]
    fn state_broadcast_mailbox_keeps_the_loss_signal_through_coalescing_and_signals_again() {
        let mailbox = StateBroadcastMailbox::default();
        for revision in 0..=STATE_BROADCAST_MAILBOX_CAPACITY as u64 {
            mailbox.publish_delta(delta(revision));
        }
        // Replacing an adjacent snapshot neither clears the flag nor counts
        // as a new overflow.
        mailbox.publish_snapshot(snapshot(1_000));
        mailbox.publish_snapshot(snapshot(1_001));
        let pending = mailbox.take_pending_for_test();
        assert!(matches!(pending.first(), Some(StateBroadcastWork::Lagged)));
        assert_eq!(
            pending
                .iter()
                .filter(|work| matches!(work, StateBroadcastWork::Lagged))
                .count(),
            1
        );
        assert!(
            matches!(pending.last(), Some(StateBroadcastWork::Snapshot(value)) if value.revision == 1_001)
        );

        // Once taken, a later overflow signals again.
        for revision in 0..STATE_BROADCAST_MAILBOX_CAPACITY as u64 {
            mailbox.publish_delta(delta(revision));
        }
        assert!(
            !mailbox
                .take_pending_for_test()
                .iter()
                .any(|work| matches!(work, StateBroadcastWork::Lagged)),
            "a full queue without a loss carries no signal"
        );
        for revision in 0..=STATE_BROADCAST_MAILBOX_CAPACITY as u64 {
            mailbox.publish_delta(delta(revision));
        }
        assert!(matches!(
            mailbox.take_pending_for_test().first(),
            Some(StateBroadcastWork::Lagged)
        ));
    }

    fn snapshot(revision: u64) -> StateResponse {
        StateResponse {
            remote_transport_statuses: Vec::new(),
            revision,
            server_instance_id: "test-instance".to_owned(),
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

    fn delta(revision: u64) -> DeltaEvent {
        DeltaEvent::TestRunRemoved {
            revision,
            run_id: format!("run-{revision}"),
        }
    }

    #[test]
    fn state_broadcast_mailbox_keeps_only_latest_pending_snapshot() {
        let mailbox = StateBroadcastMailbox::default();
        for revision in 1..=3 {
            mailbox.publish_snapshot(snapshot(revision));
        }
        let pending = mailbox.take_pending_for_test();
        assert_eq!(pending.len(), 1);
        assert!(matches!(&pending[0], StateBroadcastWork::Snapshot(value) if value.revision == 3));
        assert!(mailbox.take_pending_for_test().is_empty());
    }

    #[test]
    fn state_broadcast_mailbox_preserves_state_before_following_delta() {
        let mailbox = StateBroadcastMailbox::default();
        mailbox.publish_snapshot(snapshot(1));
        mailbox.publish_snapshot(snapshot(2));
        mailbox.publish_delta(delta(3));
        mailbox.publish_snapshot(snapshot(4));
        mailbox.publish_snapshot(snapshot(5));
        let pending = mailbox.take_pending_for_test();
        assert_eq!(
            pending
                .iter()
                .map(StateBroadcastWork::revision)
                .collect::<Vec<_>>(),
            [Some(2), Some(3), Some(5)]
        );
        assert!(
            matches!(&pending[1], StateBroadcastWork::Delta(DeltaEvent::TestRunRemoved { run_id, .. }) if run_id == "run-3")
        );
    }

    #[test]
    fn state_broadcast_mailbox_coalesces_latest_snapshot_when_full() {
        let mailbox = StateBroadcastMailbox::default();
        for revision in 1..STATE_BROADCAST_MAILBOX_CAPACITY as u64 {
            mailbox.publish_delta(delta(revision));
        }
        mailbox.publish_snapshot(snapshot(256));
        mailbox.publish_snapshot(snapshot(257));
        let pending = mailbox.take_pending_for_test();
        assert_eq!(pending.len(), STATE_BROADCAST_MAILBOX_CAPACITY);
        assert!(
            matches!(pending.last(), Some(StateBroadcastWork::Snapshot(value)) if value.revision == 257)
        );
    }
}
