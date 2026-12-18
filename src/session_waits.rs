// Unified read-only projection of a session's pending delegation and test-run
// waits (W1). Owns the wire read model (`SessionWaitView`), the single
// in-memory published table and its process-local view sequence
// (`PublishedSessionWaits`), the keyed session-id lookup index (`SessionIdIndex`)
// used so hold/owner lookups never scan session history, and the publication
// helper called after coherent state transitions.
//
// Does not own wait registration, consumption, prompt queueing, persistence,
// verification record delivery, or federation transport.

use crate::SessionSequence;
use crate::delegations::{delegation_hold_is_live, delegation_is_terminal};
use crate::engram::verification_record::{
    TestRunVerificationAck, engram_verification_record_registration_bound,
};
use crate::message_sequence::SequenceStamp;
use crate::state::{AppState, StateInner};
use crate::test_run::{
    TestRunPreset, TestRunState, TestRunSummary, TestRunUnknownReason,
    TestRunWaitObservationUnknownReason, TestRunWaitRecord, TestRunWaitRunLabel,
    TestRunWaitVerdict, remote_test_run_wait_current, remote_test_run_wait_verdict,
    test_run_wait_identity_matches, test_run_wait_label_registration_any_locked,
    test_run_wait_observation_verdict, test_run_wait_record_verdict_effective_locked,
};
use crate::wire::{DelegationStatus, DelegationWaitMode, DelegationWaitRecord, DeltaEvent};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_REPORT_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_PENDING_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_WAIT_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_WAIT_COPIED_VIEWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_SESSION_WAIT_PROJECTION_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_SESSION_WAIT_LOOKUP_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn count_projection_visit() {
    #[cfg(test)]
    TEST_SESSION_WAIT_PROJECTION_VISITS.with(|count| count.set(count.get() + 1));
}

pub(crate) fn count_lookup_visit() {
    #[cfg(test)]
    TEST_SESSION_WAIT_LOOKUP_VISITS.with(|count| count.set(count.get() + 1));
}

/// Keyed `session_id -> index` map kept aligned with `StateInner::sessions`'s
/// structural stamp so wait projection and hold checks never scan the session
/// vector. Lock order is `StateInner` then `session_id_index`; never reverse.
#[derive(Default)]
pub(crate) struct SessionIdIndex {
    stamp: Option<SequenceStamp>,
    by_id: HashMap<String, usize>,
}

impl SessionIdIndex {
    pub(crate) fn from_sessions(sessions: &SessionSequence) -> Self {
        let mut by_id = HashMap::with_capacity(sessions.len());
        for (index, record) in sessions.iter().enumerate() {
            by_id.insert(record.session.id.clone(), index);
        }
        Self {
            stamp: Some(sessions.stamp()),
            by_id,
        }
    }

    pub(crate) fn observe_push(
        &mut self,
        sessions: &SessionSequence,
        session_id: String,
        index: usize,
    ) {
        let current = sessions.stamp();
        if self
            .stamp
            .as_ref()
            .is_some_and(|prior| current.is_next_structure_of(prior))
            && index + 1 == sessions.len()
        {
            self.by_id.insert(session_id, index);
            self.stamp = Some(current);
        } else {
            self.rebuild(sessions);
        }
    }

    pub(crate) fn observe_remove_at(
        &mut self,
        sessions: &SessionSequence,
        removed_id: &str,
        removed_index: usize,
    ) {
        let current = sessions.stamp();
        if self
            .stamp
            .as_ref()
            .is_some_and(|prior| current.is_next_structure_of(prior))
            && removed_index <= sessions.len()
        {
            self.by_id.remove(removed_id);
            for (index, record) in sessions.iter().enumerate().skip(removed_index) {
                self.by_id.insert(record.session.id.clone(), index);
            }
            self.stamp = Some(current);
        } else {
            self.rebuild(sessions);
        }
    }

    pub(crate) fn rebuild(&mut self, sessions: &SessionSequence) {
        #[cfg(test)]
        crate::state::record_persist_delta_plan_stat(|stats| {
            stats.session_index_rebuilds += 1;
        });
        *self = Self::from_sessions(sessions);
    }

    pub(crate) fn lookup(&mut self, sessions: &SessionSequence, session_id: &str) -> Option<usize> {
        let current = sessions.stamp();
        if !self
            .stamp
            .as_ref()
            .is_some_and(|prior| prior.same_structure(&current))
        {
            #[cfg(test)]
            crate::state::record_persist_delta_plan_stat(|stats| {
                stats.session_index_rebuilds += 1;
            });
            self.by_id.clear();
            self.by_id.reserve(sessions.len());
            for (index, record) in sessions.iter().enumerate() {
                count_lookup_visit();
                self.by_id.insert(record.session.id.clone(), index);
            }
            self.stamp = Some(current);
        }
        count_lookup_visit();
        let index = *self.by_id.get(session_id)?;
        sessions
            .get(index)
            .is_some_and(|record| record.session.id == session_id)
            .then_some(index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitKind {
    Delegations,
    TestRuns,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitMode {
    All,
    Any,
}

impl From<DelegationWaitMode> for SessionWaitMode {
    fn from(mode: DelegationWaitMode) -> Self {
        match mode {
            DelegationWaitMode::All => Self::All,
            DelegationWaitMode::Any => Self::Any,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitRegistrationState {
    Pending,
    ResumedAwaitingEvidence,
    Consumed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitDeliveryState {
    AwaitingCondition,
    ResumeQueuedStartUnknown,
    Queued,
    Started,
    Stopped,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum SessionWaitMemberOrigin {
    Local,
    #[serde(rename_all = "camelCase")]
    Remote {
        host_id: String,
        host_generation: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitMemberCondition {
    Outstanding,
    Satisfied,
    NeedsAttention,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitRunVerdict {
    Pass,
    Fail,
    Unknown,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionWaitRunEvidence {
    Pending,
    Received,
    Settled,
    Unassociated,
    Rejected,
    RefusedByHost,
    Unknown,
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionWaitMemberView {
    pub(crate) id: String,
    pub(crate) origin: SessionWaitMemberOrigin,
    pub(crate) condition: SessionWaitMemberCondition,
    pub(crate) reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verdict: Option<SessionWaitRunVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) evidence: Option<SessionWaitRunEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) awaiting_record: Option<bool>,
}

// A clone witness attached only to an unchanged owner's published reports.
#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReportCopyProbe(pub(crate) bool);

#[cfg(test)]
impl Clone for ReportCopyProbe {
    fn clone(&self) -> Self {
        if self.0 {
            TEST_REPORT_COPIES.with(|n| n.set(n.get() + 1));
        }
        Self(self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionWaitView {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) copy_probe: ReportCopyProbe,
    pub(crate) wait_id: String,
    pub(crate) kind: SessionWaitKind,
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_generation: Option<u64>,
    pub(crate) mode: SessionWaitMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    pub(crate) created_at: String,
    pub(crate) registration: SessionWaitRegistrationState,
    pub(crate) members: Vec<SessionWaitMemberView>,
    pub(crate) satisfied_count: usize,
    pub(crate) attention_count: usize,
    pub(crate) total_count: usize,
    pub(crate) delivery: SessionWaitDeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resume: Option<crate::prompt_queue::wait_delivery::ResumeView>,
}

/// Snapshots and state diffs keep this ordered root alongside its sequence.
/// Replacing one session shares every other entry, including its report vector.
/// Serde traverses the same map shape when the consumer writes the response.
pub(crate) type SessionWaitTable = rpds::RedBlackTreeMapSync<String, Vec<SessionWaitView>>;

/// Single in-memory published wait-view table and its process-local monotonic
/// sequence. Snapshots, state diffs, derived deltas, and the agent inventory
/// all serve this table; reads never recompute into it or advance `seq`.
#[derive(Clone, Debug, Default)]
pub(crate) struct PublishedSessionWaits {
    // Full commits revisit pending registrations and only the delivery owners
    // touched since the last cut. Settled history never enlarges that walk.
    pending: BTreeSet<String>,
    dirty: BTreeSet<String>,
    // The ordinary head and session availability can change without a
    // receipt mutation, for example when an older prompt is canceled.
    report_versions: BTreeMap<String, (std::sync::Arc<()>, Option<String>)>,
    pub(crate) seq: u64,
    pub(crate) by_session: SessionWaitTable,
}

impl PublishedSessionWaits {
    pub(crate) fn touch(&mut self, id: &str) {
        if self.by_session.contains_key(id) {
            self.dirty.insert(id.to_owned());
        }
    }

    pub(crate) fn new_resume(&mut self, id: &str) {
        self.dirty.insert(id.to_owned());
    }

    pub(crate) fn from_state_inner(inner: &StateInner) -> Self {
        let mut map = project_all_session_waits_locked(inner);
        let mut report_versions = BTreeMap::new();
        Self {
            pending: map.keys().cloned().collect(),
            dirty: BTreeSet::new(),
            seq: 0,
            by_session: {
                for record in inner
                    .sessions
                    .iter()
                    .filter(|r| !r.hidden && r.is_local_session())
                {
                    // Merge with any pending verification condition just as
                    // a live update does. Only the receipt describes start.
                    let Some(version) = record.wait_prompt_ids.projection() else {
                        continue;
                    };
                    let manual = crate::prompt_queue::wait_delivery::manual_resume_head(record);
                    report_versions.insert(
                        record.session.id.clone(),
                        (version.clone(), manual.map(str::to_owned)),
                    );
                    let mut resumes = Vec::new();
                    let views = map.get_mut(&record.session.id).unwrap_or(&mut resumes);
                    crate::prompt_queue::wait_delivery::append_report_views(record, views, manual);
                    if !resumes.is_empty() {
                        map.insert(record.session.id.clone(), resumes);
                    }
                }
                map.into_iter().collect()
            },
            report_versions,
        }
    }
}

fn unknown_reason_code(reason: Option<TestRunUnknownReason>) -> &'static str {
    match reason {
        Some(TestRunUnknownReason::ProcessGone) => "processGone",
        Some(TestRunUnknownReason::ResultsUnreadable) => "resultsUnreadable",
        Some(TestRunUnknownReason::NoPid) => "noPid",
        Some(TestRunUnknownReason::HeartbeatStale) => "heartbeatStale",
        None => "unknown",
    }
}

fn verification_ack_evidence(ack: &TestRunVerificationAck) -> SessionWaitRunEvidence {
    match ack {
        TestRunVerificationAck::BindingRetry { .. } => SessionWaitRunEvidence::Pending,
        TestRunVerificationAck::Received { .. } => SessionWaitRunEvidence::Received,
        TestRunVerificationAck::Settled { .. } => SessionWaitRunEvidence::Settled,
        TestRunVerificationAck::Unassociated { .. } => SessionWaitRunEvidence::Unassociated,
        TestRunVerificationAck::Rejected { .. } => SessionWaitRunEvidence::Rejected,
        TestRunVerificationAck::LocalUnclassified { .. } => SessionWaitRunEvidence::RefusedByHost,
    }
}

fn project_delegation_wait_locked(
    inner: &StateInner,
    wait: &DelegationWaitRecord,
    project_id: Option<String>,
    host_id: Option<String>,
    host_generation: Option<u64>,
) -> SessionWaitView {
    let mut members = Vec::with_capacity(wait.delegation_ids.len());
    let mut satisfied_count = 0usize;
    let mut attention_count = 0usize;
    for delegation_id in &wait.delegation_ids {
        count_projection_visit();
        let (condition, reason) = match inner
            .indexed_delegation(delegation_id)
            .map(|index| &inner.delegations[index])
        {
            None => (
                SessionWaitMemberCondition::Unknown,
                "recordMissing".to_owned(),
            ),
            Some(delegation) => {
                if delegation_hold_is_live(inner, delegation) {
                    (
                        SessionWaitMemberCondition::NeedsAttention,
                        "held".to_owned(),
                    )
                } else if delegation_is_terminal(delegation.status)
                    && !inner
                        .delegation_followup_admissions
                        .contains_key(&delegation.id)
                {
                    let reason = match delegation.status {
                        DelegationStatus::Completed => "completed",
                        DelegationStatus::Failed => "failed",
                        DelegationStatus::Canceled => "canceled",
                        DelegationStatus::Queued
                        | DelegationStatus::Running
                        | DelegationStatus::Held => "running",
                    };
                    (SessionWaitMemberCondition::Satisfied, reason.to_owned())
                } else {
                    let reason = match delegation.status {
                        DelegationStatus::Queued => "queued",
                        _ => "running",
                    };
                    (SessionWaitMemberCondition::Outstanding, reason.to_owned())
                }
            }
        };
        match condition {
            SessionWaitMemberCondition::Satisfied => satisfied_count += 1,
            SessionWaitMemberCondition::NeedsAttention => attention_count += 1,
            SessionWaitMemberCondition::Outstanding | SessionWaitMemberCondition::Unknown => {}
        }
        members.push(SessionWaitMemberView {
            id: delegation_id.clone(),
            origin: SessionWaitMemberOrigin::Local,
            condition,
            reason,
            verdict: None,
            evidence: None,
            awaiting_record: None,
        });
    }
    let total_count = members.len();
    SessionWaitView {
        #[cfg(test)]
        copy_probe: ReportCopyProbe::default(),
        resume: None,
        wait_id: wait.id.clone(),
        kind: SessionWaitKind::Delegations,
        session_id: wait.parent_session_id.clone(),
        project_id,
        host_id,
        host_generation,
        mode: wait.mode.into(),
        title: wait.title.clone(),
        created_at: wait.created_at.clone(),
        registration: SessionWaitRegistrationState::Pending,
        members,
        satisfied_count,
        attention_count,
        total_count,
        delivery: SessionWaitDeliveryState::AwaitingCondition,
    }
}

fn project_local_summary_state(
    summary: &TestRunSummary,
) -> (SessionWaitMemberCondition, String, SessionWaitRunVerdict) {
    match summary.state {
        TestRunState::Passed => (
            SessionWaitMemberCondition::Satisfied,
            "passed".to_owned(),
            SessionWaitRunVerdict::Pass,
        ),
        TestRunState::Failed => (
            SessionWaitMemberCondition::Satisfied,
            "failed".to_owned(),
            SessionWaitRunVerdict::Fail,
        ),
        TestRunState::Running => (
            SessionWaitMemberCondition::Outstanding,
            "running".to_owned(),
            SessionWaitRunVerdict::None,
        ),
        TestRunState::Unknown => {
            let verdict = match summary.unknown_reason {
                Some(TestRunUnknownReason::NoPid | TestRunUnknownReason::HeartbeatStale) => {
                    SessionWaitRunVerdict::None
                }
                _ => SessionWaitRunVerdict::Unknown,
            };
            (
                SessionWaitMemberCondition::Unknown,
                unknown_reason_code(summary.unknown_reason).to_owned(),
                verdict,
            )
        }
    }
}

/// Whether an exact host-observed run's latest in-memory transition has not yet
/// been durably accepted (either its background persistence fence is still
/// pending or persistence failed).
pub(crate) fn observation_write_unconfirmed(inner: &StateInner, run_id: &str) -> bool {
    inner.test_runs.observations_failed.contains(run_id)
        || inner
            .test_runs
            .observation_persistence
            .0
            .lock()
            .expect("test observation mutex poisoned")
            .contains_key(run_id)
}

fn compacted_wait_verdict_summary<'a>(
    inner: &'a StateInner,
    label: &TestRunWaitRunLabel,
) -> Option<&'a TestRunSummary> {
    let row = inner.test_run_compacted.get(&label.run_id)?;
    // Only a durable, conflict-free, compacted terminal verdict whose identity
    // matches the wait label can supply a verdict after a live indexed entry
    // disappears. An uncompacted discovery identity row (`!row.compacted`)
    // retained across artifact loss never supplies a live Running state or
    // verdict.
    if !row.compacted
        || row.artifact_conflict
        || row.artifact_unavailable
        || !inner
            .test_runs
            .compactions_durable
            .contains(&row.summary.run_id)
        || inner
            .test_runs
            .compactions_revalidating
            .contains(&row.summary.run_id)
        || !matches!(
            row.summary.state,
            TestRunState::Passed | TestRunState::Failed
        )
        || row.summary.run_id != label.run_id
    {
        return None;
    }
    if let Some(identity) = label.request_identity.as_ref() {
        if row.request_identity.as_ref() != Some(identity) || label.locator_identity.is_none() {
            return None;
        }
        let locator_matches = match row.registration.as_ref() {
            Some(registration) => label.locator_identity == registration.locator_identity,
            None => !label.run_dir.is_empty() && row.summary.run_dir == label.run_dir,
        };
        if !locator_matches {
            return None;
        }
    }
    Some(&row.summary)
}

fn project_test_run_member_locked(
    inner: &StateInner,
    prior_members: Option<&HashMap<&str, &SessionWaitMemberView>>,
    wait: &TestRunWaitRecord,
    label: &TestRunWaitRunLabel,
    project_removed: bool,
) -> SessionWaitMemberView {
    count_projection_visit();
    if let Some(remote) = &label.remote {
        let origin = SessionWaitMemberOrigin::Remote {
            host_id: remote.host.host_id.clone(),
            host_generation: remote.host.host_generation,
        };
        let (condition, reason, verdict) = match remote_test_run_wait_verdict(inner, wait, remote) {
            Some(TestRunWaitVerdict::Pass) => (
                SessionWaitMemberCondition::Satisfied,
                "passed".to_owned(),
                SessionWaitRunVerdict::Pass,
            ),
            Some(TestRunWaitVerdict::Fail) => (
                SessionWaitMemberCondition::Satisfied,
                "failed".to_owned(),
                SessionWaitRunVerdict::Fail,
            ),
            Some(TestRunWaitVerdict::RemoteConflict) => (
                SessionWaitMemberCondition::Unknown,
                "remoteConflict".to_owned(),
                SessionWaitRunVerdict::Unknown,
            ),
            Some(
                TestRunWaitVerdict::Unknown(_)
                | TestRunWaitVerdict::UnknownRegistration(_)
                | TestRunWaitVerdict::UnknownObservation(_),
            ) => (
                SessionWaitMemberCondition::Unknown,
                "unknown".to_owned(),
                SessionWaitRunVerdict::Unknown,
            ),
            None => {
                if remote.confirmed && !remote_test_run_wait_current(inner, wait, remote) {
                    (
                        SessionWaitMemberCondition::Unknown,
                        "observationUnavailable".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                } else if remote.detail.starts_with("producer_unsupported:") {
                    (
                        SessionWaitMemberCondition::Unknown,
                        "producerUnsupported".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                } else if remote.detail.starts_with("association_stale:")
                    && (remote.confirmed
                        || remote.detail
                            != "association_stale: awaiting authenticated native origin facts")
                {
                    (
                        SessionWaitMemberCondition::Unknown,
                        "observationUnavailable".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                } else if !remote.confirmed {
                    (
                        SessionWaitMemberCondition::Outstanding,
                        "unconfirmed".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                } else if remote.detail.starts_with("result_not_pass:") {
                    (
                        SessionWaitMemberCondition::Outstanding,
                        "completionPending".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                } else {
                    (
                        SessionWaitMemberCondition::Outstanding,
                        "running".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                }
            }
        };
        return SessionWaitMemberView {
            id: label.run_id.clone(),
            origin,
            condition,
            reason,
            verdict: Some(verdict),
            // A remote verdict never implies or supplies a local evidence state.
            evidence: None,
            awaiting_record: None,
        };
    }

    if label.observation.is_some() {
        // While an observation write is still pending its background fence or
        // failed persistence, keep the previously published member view so
        // neither premature TestRunChanged deltas nor sibling reprojections
        // adopt an unconfirmed or rejected transition. Once the owning project
        // is removed, availability no longer depends on the observation row,
        // so project `unknown`/`recordMissing` immediately to match the wait
        // producer.
        if !project_removed
            && observation_write_unconfirmed(inner, &label.run_id)
            && let Some(prior) = prior_members
                .and_then(|members| {
                    count_lookup_visit();
                    members.get(label.run_id.as_str()).copied()
                })
                .cloned()
        {
            return prior;
        }
        let (condition, reason, verdict) =
            match test_run_wait_observation_verdict(inner, label, project_removed) {
                Some(TestRunWaitVerdict::Pass) => (
                    SessionWaitMemberCondition::Satisfied,
                    "passed".to_owned(),
                    SessionWaitRunVerdict::Pass,
                ),
                Some(TestRunWaitVerdict::Fail) => (
                    SessionWaitMemberCondition::Satisfied,
                    "failed".to_owned(),
                    SessionWaitRunVerdict::Fail,
                ),
                Some(TestRunWaitVerdict::UnknownObservation(reason)) => {
                    let code = match reason {
                        TestRunWaitObservationUnknownReason::Unavailable => "recordMissing",
                        TestRunWaitObservationUnknownReason::Interrupted => "interrupted",
                        TestRunWaitObservationUnknownReason::Terminal => "unknown",
                    };
                    (
                        SessionWaitMemberCondition::Unknown,
                        code.to_owned(),
                        SessionWaitRunVerdict::Unknown,
                    )
                }
                Some(_) => (
                    SessionWaitMemberCondition::Unknown,
                    "unknown".to_owned(),
                    SessionWaitRunVerdict::Unknown,
                ),
                None => (
                    SessionWaitMemberCondition::Outstanding,
                    "running".to_owned(),
                    SessionWaitRunVerdict::None,
                ),
            };
        return SessionWaitMemberView {
            id: label.run_id.clone(),
            origin: SessionWaitMemberOrigin::Local,
            condition,
            reason,
            verdict: Some(verdict),
            evidence: Some(SessionWaitRunEvidence::NotApplicable),
            awaiting_record: Some(false),
        };
    }

    // Bound registration lookup matches run, request, and locator identity so
    // a replacement run under a reused run id cannot lend its evidence.
    let exact_registration = test_run_wait_label_registration_any_locked(inner, label);
    let evidence = match exact_registration {
        Some(row) => {
            if !engram_verification_record_registration_bound(row) {
                SessionWaitRunEvidence::NotApplicable
            } else {
                let override_ack = inner
                    .unpersisted_verification_ack_overrides
                    .lock()
                    .expect("unpersisted verification ack overrides mutex poisoned")
                    .get(&label.run_id)
                    .cloned();
                let effective_ack = match override_ack.as_ref() {
                    Some(prior) => prior.as_ref(),
                    None => row.verification_record.as_ref(),
                };
                effective_ack.map_or(SessionWaitRunEvidence::Unknown, verification_ack_evidence)
            }
        }
        None if !label.registration_backed && label.request_identity.is_none() => {
            SessionWaitRunEvidence::NotApplicable
        }
        None => SessionWaitRunEvidence::Unknown,
    };
    let awaiting_record = Some(label.registration_progress.record_follow_up);

    let live_summary = inner
        .test_runs
        .find(&label.run_id)
        .filter(|entry| test_run_wait_identity_matches(label, &entry.disk))
        .map(|entry| &entry.summary);
    let compacted_summary = live_summary
        .is_none()
        .then(|| compacted_wait_verdict_summary(inner, label))
        .flatten();
    let summary = live_summary.or(compacted_summary);

    let (condition, reason, verdict) = match summary {
        Some(summary) if matches!(summary.state, TestRunState::Passed | TestRunState::Failed) => {
            project_local_summary_state(summary)
        }
        other => match test_run_wait_record_verdict_effective_locked(inner, label, other) {
            Some(TestRunWaitVerdict::Pass) => (
                SessionWaitMemberCondition::Satisfied,
                "passed".to_owned(),
                SessionWaitRunVerdict::Pass,
            ),
            Some(TestRunWaitVerdict::Fail) => (
                SessionWaitMemberCondition::Satisfied,
                "failed".to_owned(),
                SessionWaitRunVerdict::Fail,
            ),
            Some(_) => match other {
                Some(summary) => project_local_summary_state(summary),
                None => (
                    SessionWaitMemberCondition::Unknown,
                    "recordMissing".to_owned(),
                    SessionWaitRunVerdict::Unknown,
                ),
            },
            None => match other {
                Some(summary) => project_local_summary_state(summary),
                None if label.registration_backed
                    && !label.registration_progress.indexed
                    && exact_registration.is_some() =>
                {
                    (
                        SessionWaitMemberCondition::Outstanding,
                        "running".to_owned(),
                        SessionWaitRunVerdict::None,
                    )
                }
                None => (
                    SessionWaitMemberCondition::Unknown,
                    "recordMissing".to_owned(),
                    SessionWaitRunVerdict::Unknown,
                ),
            },
        },
    };

    SessionWaitMemberView {
        id: label.run_id.clone(),
        origin: SessionWaitMemberOrigin::Local,
        condition,
        reason,
        verdict: Some(verdict),
        evidence: Some(evidence),
        awaiting_record,
    }
}

fn project_test_run_wait_locked(
    inner: &StateInner,
    prior_wait: Option<&SessionWaitView>,
    wait: &TestRunWaitRecord,
    project_id: Option<String>,
    project_removed: bool,
    host_id: Option<String>,
    host_generation: Option<u64>,
) -> SessionWaitView {
    let mut members = Vec::with_capacity(wait.run_ids.len().max(wait.runs.len()));
    let mut satisfied_count = 0usize;
    let mut attention_count = 0usize;
    let mut any_follow_up = false;
    let prior_members: Option<HashMap<&str, &SessionWaitMemberView>> = prior_wait
        .filter(|_| wait.runs.iter().any(|label| label.observation.is_some()))
        .map(|view| {
            view.members
                .iter()
                .map(|member| {
                    count_lookup_visit();
                    (member.id.as_str(), member)
                })
                .collect()
        });
    if wait.runs.is_empty() && !wait.run_ids.is_empty() {
        for run_id in &wait.run_ids {
            let synthetic = TestRunWaitRunLabel {
                remote: None,
                observation: None,
                run_id: run_id.clone(),
                run_dir: String::new(),
                preset: TestRunPreset::Focused,
                worktree: String::new(),
                owner_session_id: None,
                started_at: None,
                request_identity: None,
                locator_identity: None,
                registration_backed: false,
                registration_progress: Default::default(),
            };
            let member =
                project_test_run_member_locked(inner, None, wait, &synthetic, project_removed);
            match member.condition {
                SessionWaitMemberCondition::Satisfied => satisfied_count += 1,
                SessionWaitMemberCondition::NeedsAttention => attention_count += 1,
                SessionWaitMemberCondition::Outstanding | SessionWaitMemberCondition::Unknown => {}
            }
            members.push(member);
        }
    } else {
        for label in &wait.runs {
            let member = project_test_run_member_locked(
                inner,
                prior_members.as_ref(),
                wait,
                label,
                project_removed,
            );
            if member.awaiting_record == Some(true) {
                any_follow_up = true;
            }
            match member.condition {
                SessionWaitMemberCondition::Satisfied => satisfied_count += 1,
                SessionWaitMemberCondition::NeedsAttention => attention_count += 1,
                SessionWaitMemberCondition::Outstanding | SessionWaitMemberCondition::Unknown => {}
            }
            members.push(member);
        }
    }
    let total_count = members.len();
    let (registration, delivery) = if any_follow_up {
        (
            SessionWaitRegistrationState::ResumedAwaitingEvidence,
            SessionWaitDeliveryState::ResumeQueuedStartUnknown,
        )
    } else {
        (
            SessionWaitRegistrationState::Pending,
            SessionWaitDeliveryState::AwaitingCondition,
        )
    };
    SessionWaitView {
        #[cfg(test)]
        copy_probe: ReportCopyProbe::default(),
        resume: None,
        wait_id: wait.id.clone(),
        kind: SessionWaitKind::TestRuns,
        session_id: wait.session_id.clone(),
        project_id,
        host_id,
        host_generation,
        mode: wait.mode.into(),
        title: wait.title.clone(),
        created_at: wait.created_at.clone(),
        registration,
        members,
        satisfied_count,
        attention_count,
        total_count,
        delivery,
    }
}

// Both from_state_inner and live publication append consumed reports after
// the registrations, including any still awaiting verification evidence.
fn pending_registrations(views: &[SessionWaitView]) -> impl Iterator<Item = &SessionWaitView> {
    views.iter().take_while(|view| {
        #[cfg(test)]
        TEST_PENDING_VISITS.with(|n| n.set(n.get() + 1));
        view.registration != SessionWaitRegistrationState::Consumed
    })
}

pub(crate) fn project_grouped_session_waits_locked(
    inner: &StateInner,
    prior_by_session: Option<&SessionWaitTable>,
    session_id: &str,
    delegation_waits: &[&DelegationWaitRecord],
    test_run_waits: &[&TestRunWaitRecord],
    host_id: &Option<String>,
    host_generation: Option<u64>,
) -> Vec<SessionWaitView> {
    if delegation_waits.is_empty() && test_run_waits.is_empty() {
        return Vec::new();
    }
    let session_index = inner.indexed_session(session_id);
    let project_id =
        session_index.and_then(|index| inner.sessions[index].session.project_id.clone());
    let project_removed = session_index
        .filter(|&index| !inner.sessions[index].hidden)
        .and_then(|index| inner.sessions[index].session.project_id.as_deref())
        .is_none_or(|project_id| inner.find_project(project_id).is_none());
    let mut views = Vec::with_capacity(delegation_waits.len() + test_run_waits.len());
    for wait in delegation_waits {
        views.push(project_delegation_wait_locked(
            inner,
            wait,
            project_id.clone(),
            host_id.clone(),
            host_generation,
        ));
    }
    let prior_waits_by_id: HashMap<&str, &SessionWaitView> = if test_run_waits.is_empty() {
        HashMap::new()
    } else {
        prior_by_session
            .and_then(|by_session| by_session.get(session_id))
            .map(|waits| {
                pending_registrations(waits)
                    .filter(|view| view.kind == SessionWaitKind::TestRuns)
                    .map(|view| {
                        count_lookup_visit();
                        (view.wait_id.as_str(), view)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    for wait in test_run_waits {
        let prior_wait = prior_waits_by_id.get(wait.id.as_str()).copied();
        views.push(project_test_run_wait_locked(
            inner,
            prior_wait,
            wait,
            project_id.clone(),
            project_removed,
            host_id.clone(),
            host_generation,
        ));
    }
    views
}

fn group_pending_waits_by_owner<'a>(
    inner: &'a StateInner,
    only_owners: Option<&BTreeSet<String>>,
    include_delegation_waits: bool,
) -> BTreeMap<&'a str, (Vec<&'a DelegationWaitRecord>, Vec<&'a TestRunWaitRecord>)> {
    let mut grouped: BTreeMap<
        &'a str,
        (Vec<&'a DelegationWaitRecord>, Vec<&'a TestRunWaitRecord>),
    > = BTreeMap::new();
    if include_delegation_waits {
        for wait in inner.delegation_waits.iter() {
            count_projection_visit();
            if only_owners.is_none_or(|owners| owners.contains(&wait.parent_session_id)) {
                grouped
                    .entry(wait.parent_session_id.as_str())
                    .or_default()
                    .0
                    .push(wait);
            }
        }
    }
    for wait in inner.test_run_waits.iter() {
        count_projection_visit();
        if only_owners.is_none_or(|owners| owners.contains(&wait.session_id)) {
            grouped
                .entry(wait.session_id.as_str())
                .or_default()
                .1
                .push(wait);
        }
    }
    grouped
}

/// Pure host-side wait projection for one session over the locked state.
/// Touches pending waits in one linear traversal and their members via keyed
/// lookups; performs no file I/O, no result reads, no history scans, and no
/// mutation of published state.
#[cfg(test)]
pub(crate) fn project_session_waits_locked(
    inner: &StateInner,
    session_id: &str,
) -> Vec<SessionWaitView> {
    if inner.delegation_waits.is_empty() && inner.test_run_waits.is_empty() {
        return Vec::new();
    }
    let mut delegation_waits = Vec::new();
    for wait in inner.delegation_waits.iter() {
        count_projection_visit();
        if wait.parent_session_id == session_id {
            delegation_waits.push(wait);
        }
    }
    let mut test_run_waits = Vec::new();
    for wait in inner.test_run_waits.iter() {
        count_projection_visit();
        if wait.session_id == session_id {
            test_run_waits.push(wait);
        }
    }
    if delegation_waits.is_empty() && test_run_waits.is_empty() {
        return Vec::new();
    }
    let (host_id, host_generation) = inner
        .federation
        .local
        .as_ref()
        .map_or((None, None), |local| {
            (Some(local.host_id.clone()), Some(local.host_generation))
        });
    project_grouped_session_waits_locked(
        inner,
        None,
        session_id,
        &delegation_waits,
        &test_run_waits,
        &host_id,
        host_generation,
    )
}

/// Projects the initial published wait table for all sessions that currently
/// own at least one pending wait in one linear traversal of pending waits.
pub(crate) fn project_all_session_waits_locked(
    inner: &StateInner,
) -> BTreeMap<String, Vec<SessionWaitView>> {
    if inner.delegation_waits.is_empty() && inner.test_run_waits.is_empty() {
        return BTreeMap::new();
    }
    let (host_id, host_generation) = inner
        .federation
        .local
        .as_ref()
        .map_or((None, None), |local| {
            (Some(local.host_id.clone()), Some(local.host_generation))
        });
    let grouped = group_pending_waits_by_owner(inner, None, true);
    let mut map = BTreeMap::new();
    for (session_id, (delegation_waits, test_run_waits)) in grouped {
        let views = project_grouped_session_waits_locked(
            inner,
            None,
            session_id,
            &delegation_waits,
            &test_run_waits,
            &host_id,
            host_generation,
        );
        if !views.is_empty() {
            map.insert(session_id.to_owned(), views);
        }
    }
    map
}

/// Lightweight owned selector extracted from `&DeltaEvent` before moving the
/// event into the broadcast mailbox, avoiding deep cloning of hot streaming
/// events such as `TextDelta`, `MessageCreated`, and `CommandUpdate`.
pub(crate) enum SessionWaitDeltaTrigger {
    Session(String),
    Delegation(String),
    Run(String),
    AllTestRunOwners,
}

impl SessionWaitDeltaTrigger {
    pub(crate) fn from_event(event: &DeltaEvent) -> Option<Self> {
        match event {
            DeltaEvent::DelegationWaitCreated { wait, .. } => {
                Some(Self::Session(wait.parent_session_id.clone()))
            }
            DeltaEvent::DelegationWaitConsumed {
                parent_session_id, ..
            } => Some(Self::Session(parent_session_id.clone())),
            DeltaEvent::TestRunWaitCreated { wait, .. } => {
                Some(Self::Session(wait.session_id.clone()))
            }
            DeltaEvent::TestRunWaitConsumed { session_id, .. } => {
                Some(Self::Session(session_id.clone()))
            }
            DeltaEvent::DelegationCreated { delegation, .. } => {
                Some(Self::Delegation(delegation.id.clone()))
            }
            DeltaEvent::DelegationUpdated { delegation_id, .. }
            | DeltaEvent::DelegationCompleted { delegation_id, .. }
            | DeltaEvent::DelegationFailed { delegation_id, .. }
            | DeltaEvent::DelegationCanceled { delegation_id, .. } => {
                Some(Self::Delegation(delegation_id.clone()))
            }
            DeltaEvent::TestRunChanged { run, .. } => Some(Self::Run(run.run_id.clone())),
            DeltaEvent::TestRunRemoved { run_id, .. } => Some(Self::Run(run_id.clone())),
            DeltaEvent::TestRunsInvalidated { .. } => Some(Self::AllTestRunOwners),
            _ => None,
        }
    }
}

impl AppState {
    /// Recomputes and publishes replacement wait lists for `session_ids` under
    /// the caller's `StateInner` lock in one linear pass over pending waits.
    /// Emits at most one local-UI `SessionWaitsUpdated` delta per changed
    /// session (including an empty list once when a session's last wait
    /// leaves), advancing the process-local view sequence only on actual
    /// changes.
    pub(crate) fn publish_session_waits_for_sessions_locked<I>(
        &self,
        inner: &StateInner,
        session_ids: I,
    ) where
        I: IntoIterator<Item = String>,
    {
        self.publish_session_waits_for_sessions_inner_locked(inner, session_ids, false);
    }

    fn publish_session_waits_for_sessions_inner_locked<I>(
        &self,
        inner: &StateInner,
        session_ids: I,
        preserve_prior_delegation_waits: bool,
    ) where
        I: IntoIterator<Item = String>,
    {
        let mut unique = BTreeSet::new();
        for session_id in session_ids {
            unique.insert(session_id);
        }
        if unique.is_empty() {
            return;
        }
        let grouped = if inner.delegation_waits.is_empty() && inner.test_run_waits.is_empty() {
            BTreeMap::new()
        } else {
            group_pending_waits_by_owner(inner, Some(&unique), !preserve_prior_delegation_waits)
        };
        let (host_id, host_generation) = inner
            .federation
            .local
            .as_ref()
            .map_or((None, None), |local| {
                (Some(local.host_id.clone()), Some(local.host_generation))
            });
        let mut updates = Vec::new();
        {
            let mut published = inner
                .published_session_waits
                .lock()
                .expect("published session waits mutex poisoned");
            for session_id in unique {
                let mut next = if preserve_prior_delegation_waits {
                    let mut combined = published
                        .by_session
                        .get(&session_id)
                        .map(|prior| {
                            pending_registrations(prior)
                                .filter(|view| view.kind == SessionWaitKind::Delegations)
                                .cloned()
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if let Some((_, test_run_waits)) = grouped.get(session_id.as_str()) {
                        combined.extend(project_grouped_session_waits_locked(
                            inner,
                            Some(&published.by_session),
                            &session_id,
                            &[],
                            test_run_waits,
                            &host_id,
                            host_generation,
                        ));
                    }
                    combined
                } else {
                    grouped.get(session_id.as_str()).map_or_else(
                        Vec::new,
                        |(delegation_waits, test_run_waits)| {
                            project_grouped_session_waits_locked(
                                inner,
                                Some(&published.by_session),
                                &session_id,
                                delegation_waits,
                                test_run_waits,
                                &host_id,
                                host_generation,
                            )
                        },
                    )
                };
                let has_pending = !next.is_empty();
                published.dirty.remove(&session_id);
                let visible = inner
                    .indexed_session(&session_id)
                    .map(|index| &inner.sessions[index])
                    .filter(|r| !r.hidden && r.is_local_session());
                if let Some((record, version)) =
                    visible.and_then(|r| Some((r, r.wait_prompt_ids.projection()?)))
                {
                    let manual = crate::prompt_queue::wait_delivery::manual_resume_head(record);
                    // A transcript stamp can dirty the session without changing
                    // any wait. Pending registrations still need their join.
                    if !has_pending
                        && !published.pending.contains(&session_id)
                        && published.report_versions.get(&session_id).is_some_and(
                            |(prior, head)| {
                                std::sync::Arc::ptr_eq(prior, version) && head.as_deref() == manual
                            },
                        )
                    {
                        continue;
                    }
                    published.report_versions.insert(
                        session_id.clone(),
                        (version.clone(), manual.map(str::to_owned)),
                    );
                    crate::prompt_queue::wait_delivery::append_report_views(
                        record, &mut next, manual,
                    );
                } else {
                    published.report_versions.remove(&session_id);
                }
                if has_pending {
                    published.pending.insert(session_id.clone());
                } else {
                    published.pending.remove(&session_id);
                }
                let unchanged = match published.by_session.get(&session_id) {
                    Some(current) => {
                        #[cfg(test)]
                        TEST_WAIT_COMPARISONS.with(|n| n.set(n.get() + 1));
                        current == &next
                    }
                    None => next.is_empty(),
                };
                if unchanged {
                    continue;
                }
                published.seq = published
                    .seq
                    .checked_add(1)
                    .expect("session waits sequence exhausted");
                let seq = published.seq;
                if next.is_empty() {
                    published.by_session.remove_mut(&session_id);
                } else {
                    #[cfg(test)]
                    TEST_WAIT_COPIED_VIEWS.with(|n| n.set(n.get() + next.len()));
                    published
                        .by_session
                        .insert_mut(session_id.clone(), next.clone());
                }
                updates.push((seq, session_id, next));
            }
        }
        // Keep the derived event on the local UI stream (`local_ui_only = true`)
        // so `nativeOnly=1` peer mirror streams remain wire-compatible with
        // older peers that reject unknown `DeltaEvent` variants.
        for (seq, session_id, waits) in updates {
            self.emit_delta_event_locked(
                inner,
                DeltaEvent::SessionWaitsUpdated {
                    revision: inner.revision,
                    server_instance_id: self.server_instance_id.clone(),
                    seq,
                    session_id,
                    waits,
                },
                true,
            );
        }
    }

    /// Publishes wait-view updates for any pending delegation wait watching
    /// `delegation_id`.
    pub(crate) fn publish_session_waits_for_delegation_locked(
        &self,
        inner: &StateInner,
        delegation_id: &str,
    ) {
        if inner.delegation_waits.is_empty() {
            return;
        }
        let owners: Vec<String> = inner
            .delegation_waits
            .iter()
            .filter(|wait| wait.delegation_ids.iter().any(|id| id == delegation_id))
            .map(|wait| wait.parent_session_id.clone())
            .collect();
        self.publish_session_waits_for_sessions_locked(inner, owners);
    }

    /// Publishes wait-view updates for any pending test-run wait watching
    /// `run_id`.
    pub(crate) fn publish_session_waits_for_run_locked(&self, inner: &StateInner, run_id: &str) {
        if inner.test_run_waits.is_empty() {
            return;
        }
        let owners: Vec<String> = inner
            .test_run_waits
            .iter()
            .filter(|wait| {
                count_projection_visit();
                wait.run_ids.iter().any(|id| id == run_id)
            })
            .map(|wait| wait.session_id.clone())
            .collect();
        self.publish_session_waits_for_sessions_locked(inner, owners);
    }

    /// Publishes recovered test-run wait updates for every pending test-run
    /// wait watching any run id in `run_ids`. Preserves previously published
    /// delegation waits verbatim so a side-effect metadata recovery during a
    /// narrow or row-rejected session commit never leaks unconfirmed or
    /// unrolled-back delegation/hold state before its owning path commits.
    pub(crate) fn publish_session_waits_for_runs_locked(
        &self,
        inner: &StateInner,
        run_ids: &BTreeSet<String>,
    ) {
        if run_ids.is_empty() || inner.test_run_waits.is_empty() {
            return;
        }
        let owners: Vec<String> = inner
            .test_run_waits
            .iter()
            .filter(|wait| {
                count_projection_visit();
                wait.run_ids.iter().any(|id| run_ids.contains(id))
            })
            .map(|wait| wait.session_id.clone())
            .collect();
        self.publish_session_waits_for_sessions_inner_locked(inner, owners, true);
    }

    /// Drains pending unpersisted verification-ACK overrides after a
    /// successful persistence write and returns the affected run ids without
    /// publishing yet, so a caller that finishes in-memory state updates under
    /// the same lock can publish once against the final coherent state.
    pub(crate) fn take_unpersisted_verification_ack_override_run_ids_locked(
        inner: &StateInner,
    ) -> BTreeSet<String> {
        let mut overrides = inner
            .unpersisted_verification_ack_overrides
            .lock()
            .expect("unpersisted verification ack overrides mutex poisoned");
        if overrides.is_empty() {
            return BTreeSet::new();
        }
        overrides.drain().map(|(run_id, _)| run_id).collect()
    }

    /// Clears all pending unpersisted verification-ACK overrides after a
    /// successful persistence write and publishes wait-view updates for both
    /// `primary_run_id` and every previously overridden run whose persisted ACK
    /// just became effective.
    pub(crate) fn clear_unpersisted_verification_ack_overrides_and_publish_locked(
        &self,
        inner: &StateInner,
        primary_run_id: &str,
    ) {
        let mut run_ids = Self::take_unpersisted_verification_ack_override_run_ids_locked(inner);
        run_ids.insert(primary_run_id.to_owned());
        self.publish_session_waits_for_runs_locked(inner, &run_ids);
    }

    /// Publishes wait-view updates for every session that currently owns a
    /// pending test-run wait with at least one remote member (including mixed
    /// local/remote waits). Returns without projecting when no such wait
    /// exists.
    pub(crate) fn publish_session_waits_for_remote_test_run_owners_locked(
        &self,
        inner: &StateInner,
    ) {
        if inner.test_run_waits.is_empty() {
            return;
        }
        let owners: Vec<String> = inner
            .test_run_waits
            .iter()
            .filter(|wait| wait.runs.iter().any(|label| label.remote.is_some()))
            .map(|wait| wait.session_id.clone())
            .collect();
        self.publish_session_waits_for_sessions_locked(inner, owners);
    }

    /// Publishes wait-view updates for every session that currently owns a
    /// pending wait or has changed its delivery state since publication.
    pub(crate) fn publish_session_waits_for_active_owners_locked(&self, inner: &StateInner) {
        let published_owners: Vec<String> = {
            let published = inner
                .published_session_waits
                .lock()
                .expect("published session waits mutex poisoned");
            if inner.delegation_waits.is_empty()
                && inner.test_run_waits.is_empty()
                && published.pending.is_empty()
                && published.dirty.is_empty()
            {
                return;
            }
            published.pending.union(&published.dirty).cloned().collect()
        };
        let owners = published_owners
            .into_iter()
            .chain(
                inner
                    .delegation_waits
                    .iter()
                    .map(|wait| wait.parent_session_id.clone()),
            )
            .chain(
                inner
                    .test_run_waits
                    .iter()
                    .map(|wait| wait.session_id.clone()),
            );
        self.publish_session_waits_for_sessions_locked(inner, owners);
    }

    /// Publishes wait-view updates for every session currently owning a pending
    /// test-run wait (used when a batched `TestRunsInvalidated` flushes).
    pub(crate) fn publish_session_waits_for_test_run_wait_owners_locked(&self, inner: &StateInner) {
        if inner.test_run_waits.is_empty() {
            return;
        }
        let owners: Vec<String> = inner
            .test_run_waits
            .iter()
            .map(|wait| wait.session_id.clone())
            .collect();
        self.publish_session_waits_for_sessions_locked(inner, owners);
    }

    /// Derives and publishes session wait-view updates from a pre-extracted
    /// trigger without cloning the full `DeltaEvent`.
    pub(crate) fn publish_session_waits_for_trigger_locked(
        &self,
        inner: &StateInner,
        trigger: SessionWaitDeltaTrigger,
    ) {
        match trigger {
            SessionWaitDeltaTrigger::Session(session_id) => {
                self.publish_session_waits_for_sessions_locked(inner, std::iter::once(session_id));
            }
            SessionWaitDeltaTrigger::Delegation(delegation_id) => {
                self.publish_session_waits_for_delegation_locked(inner, &delegation_id);
            }
            SessionWaitDeltaTrigger::Run(run_id) => {
                self.publish_session_waits_for_run_locked(inner, &run_id);
            }
            SessionWaitDeltaTrigger::AllTestRunOwners => {
                self.publish_session_waits_for_test_run_wait_owners_locked(inner);
            }
        }
    }
}
