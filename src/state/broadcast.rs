// The broadcaster's mailbox and the channels it publishes to.
// `StateBroadcastMailbox` keeps published snapshots and deltas in order
// for the consumer: a snapshot replaces a snapshot that is last in the
// queue, and a full queue evicts its oldest entry and raises a loss
// signal the consumer gets first. `StateBroadcastSenders` hold the
// channel of `SseStreamEvent`s that `/api/events` streams, and
// `forward_state_broadcast_work` sends one piece of work through them. The
// mailbox's tests are at the end. New file, split from state.rs.

use crate::output_encoding::{encode_sse_json, observe_output_limit};
#[cfg(test)]
use crate::sse_broadcast::TEST_BEFORE_STATE_SERIALIZE;
use crate::state::broadcast_diff::StateDiffCounters;
use crate::state::broadcast_worker::ImmutableStateSnapshot;
#[cfg(test)]
use crate::test_run_transport_projection::TestRunOverviewSnapshot;
#[cfg(test)]
use crate::turns::AppPreferences;
#[cfg(test)]
use crate::wire::CodexState;
use crate::wire::{DeltaEvent, StateResponse, mirrored_delegation_child_ids};
use serde::Serialize;
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::broadcast;

pub(crate) enum StateBroadcastWork {
    Snapshot(StateResponse),
    ImmutableSnapshot(ImmutableStateSnapshot),
    Drain,
    Delta(DeltaEvent),
    /// Pending work was dropped at capacity: consumers must resync. A loss
    /// signal outside the commit order, with no revision of its own.
    Lagged,
}

#[cfg(test)]
impl StateBroadcastWork {
    pub(crate) fn revision(&self) -> Option<u64> {
        match self {
            Self::Snapshot(snapshot) => Some(snapshot.revision),
            Self::ImmutableSnapshot(snapshot) => Some(snapshot.header.revision),
            Self::Drain => None,
            Self::Delta(event) => Some(event.revision()),
            Self::Lagged => None,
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
    pub(crate) lagged: bool,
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
        if !matches!(
            work,
            StateBroadcastWork::Snapshot(_) | StateBroadcastWork::ImmutableSnapshot(_)
        ) {
            return;
        }
        if self.retired.len() >= STATE_BROADCAST_RETIRED_LIMIT {
            self.retired.remove(0);
        }
        self.retired.push(work);
    }

    pub(crate) fn enqueue(&mut self, work: StateBroadcastWork) {
        if self.work.len() >= STATE_BROADCAST_MAILBOX_CAPACITY {
            if let Some(evicted) = self.work.pop_front() {
                self.retire(evicted);
            }
            // Kept outside the bounded queue: further overflow cannot evict
            // the recovery signal. The consumer sees it before retained work.
            self.lagged = true;
        }
        self.work.push_back(work);
    }

    pub(crate) fn pop_front(&mut self) -> Option<StateBroadcastWork> {
        if std::mem::take(&mut self.lagged) {
            Some(StateBroadcastWork::Lagged)
        } else {
            self.work.pop_front()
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

    pub(crate) fn publish_snapshot_work(&self, work: StateBroadcastWork) {
        let mut pending = self
            .pending
            .lock()
            .expect("state broadcast mailbox mutex poisoned");
        debug_assert!(!pending.stopped);
        if matches!(
            pending.work.back(),
            Some(StateBroadcastWork::Snapshot(_) | StateBroadcastWork::ImmutableSnapshot(_))
        ) {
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
            .expect("state broadcast mailbox mutex poisoned");
        pending.enqueue(StateBroadcastWork::Delta(event));
        self.work_available.notify_one();
    }

    pub(crate) fn recv_next(&self) -> StateBroadcastWork {
        let mut pending = self
            .pending
            .lock()
            .expect("state broadcast mailbox mutex poisoned");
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
                    .expect("state broadcast mailbox mutex poisoned");
                continue;
            }
            pending = self
                .work_available
                .wait(pending)
                .expect("state broadcast mailbox mutex poisoned");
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
    pub(crate) legacy_state_subscribers: Arc<std::sync::atomic::AtomicUsize>,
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

    /// Sends one serialized delta, in the same order as [`Self::send_state`].
    #[cfg(test)]
    pub(crate) fn send_delta(&self, payload: String) {
        let observed = payload.clone();
        let _ = self
            .stream_events
            .send(SseStreamEvent::Delta(Arc::from(payload)));
        let _ = self.delta_events.send(observed);
    }

    pub(crate) fn send_delta_event(&self, event: &DeltaEvent) -> bool {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ClassifiedDelta<'a> {
            #[serde(flatten)]
            event: &'a DeltaEvent,
            mirrored_delegation_child_ids: Vec<&'a str>,
        }
        let ids = mirrored_delegation_child_ids(event.session_summaries()).collect::<Vec<_>>();
        let encoded = if ids.is_empty() {
            encode_sse_json("delta", event)
        } else {
            encode_sse_json(
                "delta",
                &ClassifiedDelta {
                    event,
                    mirrored_delegation_child_ids: ids,
                },
            )
        };
        let payload = match encoded {
            Ok(payload) => payload,
            Err(error) => {
                observe_output_limit("sse_delta", &error, Some(event.revision()));
                let _ = self.stream_events.send(SseStreamEvent::Lagged);
                return false;
            }
        };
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
            .send(SseStreamEvent::Delta(Arc::from(payload)));
        #[cfg(test)]
        if let Some(observed) = observed {
            let _ = self.delta_events.send(observed);
        }
        true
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
        StateBroadcastWork::Snapshot(snapshot) => match encode_sse_json("state", &snapshot) {
            Ok(payload) => {
                senders.send_state(payload);
                true
            }
            Err(err) => {
                observe_output_limit("sse_state", &err, Some(snapshot.revision));
                let _ = senders.stream_events.send(SseStreamEvent::Lagged);
                false
            }
        },
        StateBroadcastWork::ImmutableSnapshot(snapshot) => forward_state_broadcast_work(
            StateBroadcastWork::Snapshot(snapshot.materialize()),
            senders,
        ),
        StateBroadcastWork::Drain => panic!("drain is handled by the owned broadcaster"),
        StateBroadcastWork::Delta(event) => senders.send_delta_event(&event),
        StateBroadcastWork::Lagged => {
            let _ = senders.stream_events.send(SseStreamEvent::Lagged);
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
