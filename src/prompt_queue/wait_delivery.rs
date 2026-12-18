// Native wait producers decide when and what to report. This module owns
// only the identity, durable queue handoff and read model of that report.
// Its drain preflight comes from turn_dispatch.rs, which retains promotion
// and runtime dispatch for every source.
use super::{
    PromptDeliveryDisposition as Disposition, QueuedTurnOwner, ordinary_queue_position,
    prompt_delivery::append_wait_prompt,
};
use crate::persist::{
    PersistFence, PersistFenceError, PersistFenceTarget, PersistSessionWriteStamp, PersistedState,
};
use crate::session_waits::{
    SessionWaitDeliveryState as Stage, SessionWaitKind as Kind, SessionWaitRegistrationState,
    SessionWaitView, project_grouped_session_waits_locked,
};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::state::{PersistRequest, sse_broadcast::PersistDispatch};
use crate::test_run::{
    TestRunWaitRecord, TestRunWaitRunLabel, TestRunWaitVerdict, test_run_wait_verdict_label,
};
use crate::wire::ApiError;
use crate::wire::{DelegationWaitRecord, PendingPrompt, SessionStatus};
use rpds::{RedBlackTreeMapSync as OrderedMap, RedBlackTreeSetSync as OrderedSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WAIT_ACK_OWNER_CAPTURED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_REPORT_VISITS: std::cell::RefCell<BTreeMap<String, usize>> = const { std::cell::RefCell::new(BTreeMap::new()) };
    pub(crate) static TEST_WITHDRAWAL_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn count_withdrawal_visit() {
    #[cfg(test)]
    TEST_WITHDRAWAL_VISITS.with(|n| n.set(n.get() + 1));
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Milestone {
    FirstResume,
    RecordFollowUp,
}

// The native wait id fixes registration order. A follow-up is consumed
// independently for each exact registration in that order.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Member {
    run_id: String,
    request: Option<String>,
    locator: Option<String>,
    started_at: Option<String>,
}

impl From<&TestRunWaitRunLabel> for Member {
    fn from(label: &TestRunWaitRunLabel) -> Self {
        Self {
            run_id: label.run_id.clone(),
            request: label.request_identity.clone(),
            locator: label.locator_identity.clone(),
            started_at: label.started_at.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WaitKey {
    kind: Kind,
    wait_id: String,
    milestone: Milestone,
    members: Vec<Member>,
}

// Attach only to unrelated receipts in the exit fixture. Cloning a private
// payload counts even inside a derived Clone. Projecting its public view and
// serializing by reference are separate operations.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ReceiptCopyProbe(pub(crate) std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl Clone for ReceiptCopyProbe {
    fn clone(&self) -> Self {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(self.0.clone())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WaitResume {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) copy_probe: Option<ReceiptCopyProbe>,
    pub(crate) key: WaitKey,
    view: SessionWaitView,
    #[serde(default)]
    stopped: bool,
    // Cancel or shutdown preserved an unsent row after its last grant was revoked.
    // Recovering its content alone cannot authorize a new automatic turn.
    #[serde(default, skip_serializing_if = "crate::persist::session_flag_is_false")]
    pub(super) requires_explicit_wake: bool,
    #[serde(skip)]
    pub(crate) awaiting_row: bool,
    #[serde(skip)]
    pub(crate) stop_generation: u64,
    // Only the refusing turn's own drain is suppressed. Generations are local.
    #[serde(skip)]
    pub(super) refused_turn: Option<u64>,
    // Only the initial replacement write is passive. A fresh row proof
    // requested by Resume or an independent drain carries its own wake.
    #[serde(skip)]
    pub(super) suppress_row_wake: bool,
    // The producer or an independent activation owns the release. Bind
    // both queue identity and proof nonce before the acknowledgement.
    #[serde(skip)]
    pub(super) row_activation: Option<Box<(String, QueuedTurnOwner)>>,
    // Only an operator Resume can authorize a carrier-free retry of a
    // revoked row. Its proof belongs to this write, never to recovery.
    #[serde(skip)]
    pub(super) explicit_retry_nonce: Option<String>,
    // From row release until promotion the receipt owns the live alternatives.
    // They name the Pending nonce first, then the fresh attempt nonce.
    #[serde(skip)]
    pub(super) attempt_activation: Option<Box<QueuedTurnOwner>>,
    // Identifies the single Pending -> HandingOff transition shared by
    // the callback and competing drains. Neither nonce grants authority.
    #[serde(skip)]
    pub(super) attempt_origin: Option<Box<super::prompt_delivery::WaitRowOrigin>>,
    // Only join a row callback still in flight (including a Workflow
    // hold). After it returns, a new Send must drive its own drain.
    #[serde(skip)]
    row_release: std::sync::Weak<super::queued_turn_owner::WaitRelease>,
    // Only the live write may carry a shutdown-restored head past Pending.
    #[serde(skip)]
    pub(super) restored_attempt: Option<Box<super::selection::RestoredWaitAttempt>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResumeView {
    pub(crate) milestone: Milestone,
    pub(crate) prompt_id: String,
    disposition: Disposition,
    #[serde(default, skip_serializing_if = "crate::persist::session_flag_is_false")]
    can_resume: bool,
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_generation: Option<u64>,
}

// Metadata and a session row can be written in different ticks. Keep the
// already-decided prompt with its source until that exact row is durable.
// Only these outstanding writes are visited at metadata capture.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    prompt_id: String,
    timestamp: String,
    text: String,
    resume: WaitResume,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredWait<T> {
    #[serde(flatten)]
    pub(crate) source: T,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rows: Vec<Row>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    consumed: bool,
}

impl<T> StoredWait<T> {
    // A consumed marker protects a queued resume, not a live registration.
    pub(crate) fn pending_source(&self) -> Option<&T> {
        (!self.consumed).then_some(&self.source)
    }
}

impl<T> std::ops::Deref for StoredWait<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.source
    }
}

#[derive(Default, Clone, Debug)]
pub(crate) struct WaitRows {
    pub(super) stopping: BTreeMap<String, super::workflow_waits::MemberStop>,
    // A public Cancel can withdraw on refresh, detach, or both. Keep
    // those exact IDs through a failed shared commit or writer fence.
    child_cancels: BTreeMap<String, Arc<BTreeSet<String>>>,
    // Populated only during row load. A crash can separate a durable
    // refusal from the replacement prompt's commit.
    rejected: Vec<(String, String)>,
    // The terminal delegation may reach disk before its child's queue.
    loaded_children: BTreeSet<String>,
    // Only rows rebuilt from a marker lack a saved queue position. Keep
    // their prompt IDs and owners until boot requests their first proofs.
    recovered: BTreeMap<String, String>,
    pub(crate) deferred_test_refresh: bool,
    // Rows retained on producer commit failure, pending that commit.
    pub(crate) uncommitted: Vec<(String, String)>,
    pub(crate) delegations: BTreeMap<String, StoredWait<DelegationWaitRecord>>,
    pub(crate) tests: BTreeMap<String, StoredWait<TestRunWaitRecord>>,
}

pub(crate) fn capture<T: Clone>(
    pending: Vec<T>,
    outstanding: &BTreeMap<String, StoredWait<T>>,
    id: impl Fn(&T) -> &str,
) -> Vec<StoredWait<T>> {
    let mut waiting = outstanding.clone();
    let mut stored: Vec<_> = pending
        .into_iter()
        .map(|source| {
            let rows = waiting
                .remove(id(&source))
                .map(|w| w.rows)
                .unwrap_or_default();
            StoredWait {
                source,
                rows,
                consumed: false,
            }
        })
        .collect();
    stored.extend(waiting.into_values());
    stored
}

fn retain<T: Clone>(map: &mut BTreeMap<String, StoredWait<T>>, source: &T, row: Row) {
    let stored = map
        .entry(row.resume.key.wait_id.clone())
        .or_insert_with(|| StoredWait {
            source: source.clone(),
            rows: Vec::new(),
            consumed: true,
        });
    stored.rows.push(row);
}

fn release<T>(map: &mut BTreeMap<String, StoredWait<T>>, key: &WaitKey, prompt_id: &str) {
    if let Some(stored) = map.get_mut(&key.wait_id) {
        stored.rows.retain(|row| row.prompt_id != prompt_id);
        if stored.rows.is_empty() {
            map.remove(&key.wait_id);
        }
    }
}

pub(crate) fn release_marker(inner: &mut StateInner, key: &WaitKey, prompt_id: &str) {
    inner.wait_rows.recovered.remove(prompt_id);
    // DerefMut marks the existing PersistTracked metadata unit dirty.
    // Releasing a marker changes that unit even when its wait list is unchanged.
    match key.kind {
        Kind::Delegations => {
            release(&mut inner.wait_rows.delegations, key, prompt_id);
            let _ = &mut *inner.delegation_waits;
        }
        Kind::TestRuns => {
            release(&mut inner.wait_rows.tests, key, prompt_id);
            let _ = &mut *inner.test_run_waits;
        }
    }
}

pub(crate) enum Source<'a> {
    Delegation(&'a DelegationWaitRecord),
    Verdicts(&'a TestRunWaitRecord, &'a [Option<TestRunWaitVerdict>]),
    Records(&'a TestRunWaitRecord, &'a [(String, String)]),
}

impl Source<'_> {
    fn resume(&self, inner: &StateInner, session: &str) -> WaitResume {
        use crate::session_waits::{
            SessionWaitMemberCondition as Condition, SessionWaitRunVerdict as Verdict,
        };
        let (delegations, tests) = match self {
            Self::Delegation(wait) => (vec![*wait], vec![]),
            Self::Verdicts(wait, _) | Self::Records(wait, _) => (vec![], vec![*wait]),
        };
        let host = inner.federation.local.as_ref();
        let mut view = project_grouped_session_waits_locked(
            inner,
            None,
            session,
            &delegations,
            &tests,
            &host.map(|local| local.host_id.clone()),
            host.map(|local| local.host_generation),
        )
        .pop()
        .expect("one native wait");
        view.registration = SessionWaitRegistrationState::Consumed;
        let mut key = WaitKey {
            kind: view.kind,
            wait_id: view.wait_id.clone(),
            milestone: Milestone::FirstResume,
            members: Vec::new(),
        };
        // W1 supplies identity and provenance. A pending index projection
        // cannot reconstruct the producer's off-lock result or final record.
        match self {
            Self::Delegation(_) => {}
            Self::Verdicts(_, verdicts) => {
                for (member, verdict) in view.members.iter_mut().zip(verdicts.iter().copied()) {
                    let (condition, value, reason) = match verdict {
                        Some(TestRunWaitVerdict::Pass) => {
                            (Condition::Satisfied, Verdict::Pass, "passed".to_owned())
                        }
                        Some(TestRunWaitVerdict::Fail) => {
                            (Condition::Satisfied, Verdict::Fail, "failed".to_owned())
                        }
                        Some(_) => (
                            Condition::Unknown,
                            Verdict::Unknown,
                            test_run_wait_verdict_label(verdict),
                        ),
                        None => (Condition::Outstanding, Verdict::None, "running".to_owned()),
                    };
                    member.condition = condition;
                    member.verdict = Some(value);
                    member.reason = reason;
                }
            }
            Self::Records(wait, reported) => {
                key.milestone = Milestone::RecordFollowUp;
                let outcomes: BTreeMap<_, _> =
                    reported.iter().map(|(id, text)| (id, text)).collect();
                key.members = wait
                    .runs
                    .iter()
                    .filter(|label| outcomes.contains_key(&label.run_id))
                    .map(Member::from)
                    .collect();
                view.members.retain_mut(|member| {
                    let Some(&state) = outcomes.get(&member.id) else {
                        return false;
                    };
                    member.awaiting_record = Some(false);
                    member.condition = Condition::Satisfied;
                    member.reason = state.clone();
                    // This milestone reports record disposition, not a new verdict.
                    member.verdict = None;
                    true
                });
            }
        }
        view.total_count = view.members.len();
        view.attention_count = view
            .members
            .iter()
            .filter(|m| m.condition == Condition::NeedsAttention)
            .count();
        view.satisfied_count = view
            .members
            .iter()
            .filter(|m| m.condition == Condition::Satisfied)
            .count();
        WaitResume {
            #[cfg(test)]
            copy_probe: None,
            key,
            view,
            stopped: false,
            requires_explicit_wake: false,
            awaiting_row: true,
            stop_generation: 0,
            refused_turn: None,
            suppress_row_wake: false,
            row_activation: None,
            explicit_retry_nonce: None,
            attempt_activation: None,
            attempt_origin: None,
            row_release: Default::default(),
            restored_attempt: None,
        }
    }
}

// Derived from the session's receipts. Producers address one milestone;
// only callers projecting or retiring a whole session need all its IDs.
#[derive(Default, Clone, Debug)]
pub(crate) struct WaitIndex {
    // Shared across snapshots and rollback. Queue holds also affect the
    // published reason, so receipt-tree identity alone is insufficient.
    projection: Option<std::sync::Arc<()>>,
    refusals: OrderedMap<String, (u32, String)>,
    milestones: OrderedMap<(Kind, String, Milestone), OrderedSet<String>>,
    // Publication merges these in delivery order. An unresolved start
    // never competes for one of the sixteen resolved display slots.
    open: OrderedSet<(u64, String)>,
    resolved: OrderedSet<(u64, String)>,
    // Only a live settlement can supply a retirement candidate. Boot handles
    // durable, retained refusals separately during row load.
    pub(super) refusal: Option<RefusedAttempt>,
}

#[derive(Clone, Debug)]
pub(super) struct RefusedAttempt {
    pub(super) prompt_id: String,
    pub(super) turn: u64,
    pub(super) write_ahead: String,
}

impl WaitIndex {
    pub(crate) fn projection(&self) -> Option<&std::sync::Arc<()>> {
        self.projection.as_ref()
    }

    pub(super) fn touch_projection(&mut self) {
        self.projection = Some(std::sync::Arc::new(()));
    }

    fn insert(&mut self, key: &WaitKey, id: &str) {
        let group = (key.kind, key.wait_id.clone(), key.milestone);
        if let Some(ids) = self.milestones.get_mut(&group) {
            ids.insert_mut(id.to_owned());
        } else {
            self.milestones
                .insert_mut(group, [id.to_owned()].into_iter().collect());
        }
    }

    pub(crate) fn from_receipts(deliveries: &super::DeliveryReceipts) -> Self {
        let mut index = Self::default();
        for (id, delivery) in deliveries {
            super::prompt_delivery::count_receipt_work();
            index.observe(id, delivery);
        }
        index
    }

    pub(super) fn observe(&mut self, id: &str, delivery: &super::PromptDelivery) {
        let Some(resume) = &delivery.wait_resume else {
            return;
        };
        self.touch_projection();
        if retryable_refusal(delivery) {
            self.refusals.insert_mut(
                id.to_owned(),
                (delivery.attempt, delivery.write_ahead.clone()),
            );
        } else {
            self.refusals.remove_mut(id);
        }
        self.insert(&resume.key, id);
        let order = (delivery.sequence, id.to_owned());
        if (delivery.disposition == Disposition::Accepted
            && delivery.turn_generation.is_some()
            && delivery.message_id.is_some())
            || (delivery.disposition == Disposition::Rejected && resume.stopped)
        {
            self.open.remove_mut(&order);
            self.resolved.insert_mut(order);
        } else {
            self.resolved.remove_mut(&order);
            self.open.insert_mut(order);
        }
    }

    pub(super) fn remove(&mut self, id: &str, delivery: &super::PromptDelivery) {
        let Some(resume) = &delivery.wait_resume else {
            return;
        };
        let order = (delivery.sequence, id.to_owned());
        self.refusals.remove_mut(id);
        self.open.remove_mut(&order);
        self.resolved.remove_mut(&order);
        let key = (
            resume.key.kind,
            resume.key.wait_id.clone(),
            resume.key.milestone,
        );
        if let Some(ids) = self.milestones.get_mut(&key) {
            ids.remove_mut(id);
            if ids.is_empty() {
                self.milestones.remove_mut(&key);
            }
        }
        if self.milestones.is_empty() {
            self.projection = None;
        } else {
            self.touch_projection();
        }
    }

    fn visible(&self) -> impl Iterator<Item = &String> {
        let mut open = self.open.iter().rev().peekable();
        let mut recent = self.resolved.iter().rev().take(16).peekable();
        std::iter::from_fn(move || {
            let next = if open.peek() > recent.peek() {
                open.next()
            } else {
                recent.next()
            }?;
            Some(&next.1)
        })
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &String> {
        self.milestones
            .values()
            .flatten()
            .inspect(|_| super::prompt_delivery::count_receipt_work())
    }
}

fn milestone_receipts<'a>(
    record: &'a SessionRecord,
    kind: Kind,
    wait_id: &str,
    milestone: Milestone,
) -> impl Iterator<Item = &'a WaitResume> {
    record
        .wait_prompt_ids
        .milestones
        .get(&(kind, wait_id.to_owned(), milestone))
        .into_iter()
        .flatten()
        .filter_map(|id| {
            crate::session_waits::count_lookup_visit();
            record.prompt_deliveries.get(id)?.wait_resume.as_deref()
        })
}

fn already_queued(record: &SessionRecord, key: &WaitKey) -> bool {
    milestone_receipts(record, key.kind, &key.wait_id, key.milestone)
        .any(|resume| resume.key == *key)
}

fn retained_refusals(
    record: &SessionRecord,
) -> impl Iterator<Item = (&String, &super::PromptDelivery)> {
    record
        .wait_prompt_ids
        .refusals
        .iter()
        .filter_map(|(id, (attempt, nonce))| {
            count_withdrawal_visit();
            let delivery = record.prompt_deliveries.get(id)?;
            (delivery.attempt == *attempt
                && delivery.write_ahead == *nonce
                && retryable_refusal(delivery)
                && delivery
                    .entry
                    .as_ref()
                    .is_some_and(|entry| entry.pending_prompt.id == *id))
            .then_some((id, delivery))
        })
}

pub(crate) fn exclude_reported(inner: &StateInner, wait: &mut TestRunWaitRecord) -> bool {
    let Some(index) = inner.indexed_session(&wait.session_id) else {
        return false;
    };
    let mut changed = false;
    for resume in milestone_receipts(
        &inner.sessions[index],
        Kind::TestRuns,
        &wait.id,
        Milestone::RecordFollowUp,
    ) {
        let key = &resume.key;
        for label in &mut wait.runs {
            if label.registration_progress.record_follow_up
                && key.members.contains(&Member::from(&*label))
            {
                label.registration_progress.record_follow_up = false;
                changed = true;
            }
        }
    }
    changed
}

pub(crate) fn queue(
    inner: &mut StateInner,
    index: usize,
    source: Source<'_>,
    text: String,
) -> Option<String> {
    let record = &inner.sessions[index];
    let resume = source.resume(inner, &record.session.id);
    if already_queued(record, &resume.key) {
        return None;
    }
    let row = Row {
        prompt_id: inner.next_message_id(),
        timestamp: crate::turns::stamp_now(),
        text,
        resume,
    };
    inner
        .published_session_waits
        .get_mut()
        .expect("published session waits mutex poisoned")
        .new_resume(&row.resume.view.session_id);
    let id = row.prompt_id.clone();
    inner
        .wait_rows
        .uncommitted
        .push((row.resume.view.session_id.clone(), id.clone()));
    enqueue(
        inner
            .session_mut_by_index(index)
            .expect("locked wait owner"),
        &row,
    );
    match source {
        Source::Delegation(wait) => retain(&mut inner.wait_rows.delegations, wait, row),
        Source::Verdicts(wait, _) | Source::Records(wait, _) => {
            retain(&mut inner.wait_rows.tests, wait, row)
        }
    }
    Some(id)
}

fn enqueue(record: &mut SessionRecord, row: &Row) {
    let prompt = PendingPrompt {
        id: row.prompt_id.clone(),
        timestamp: row.timestamp.clone(),
        text: row.text.clone(),
        attachments: Vec::new(),
        expanded_text: None,
        source: None,
        engram_interrupted: false,
        is_engram_retained: false,
    };
    append_wait_prompt(record, prompt);
    attach(record, &row.prompt_id, Box::new(row.resume.clone()));
}

pub(crate) fn attach(record: &mut SessionRecord, id: &str, mut resume: Box<WaitResume>) {
    resume.stop_generation = record.runtime_stop_generation;
    record
        .queued_prompt_durability_holds
        .get_mut(id)
        .expect("new wait has a queue hold")
        .wait_key = Some(resume.key.clone());
    record
        .prompt_deliveries
        .get_mut(id)
        .expect("wait has a receipt")
        .wait_resume = Some(resume);
    record
        .wait_prompt_ids
        .observe(id, &record.prompt_deliveries[id]);
}

impl WaitRows {
    pub(crate) fn reconstructed_for(&self, prompt_id: &str, session: &str) -> bool {
        self.recovered
            .get(prompt_id)
            .is_some_and(|id| id == session)
    }

    pub(crate) fn remember_loaded_waits(&mut self, record: &SessionRecord) {
        if record.hidden
            || !record.is_local_session()
            || record.wait_prompt_ids.milestones.is_empty()
        {
            return;
        }
        // Recovery inserts at the front, so restore the newest first.
        let mut rejected: Vec<_> = retained_refusals(record).collect();
        // An inventory repair may supply the parent link after row load.
        if !rejected.is_empty()
            || record
                .queued_prompts
                .iter()
                .any(|row| unsent(record, &row.pending_prompt.id))
        {
            self.loaded_children.insert(record.session.id.clone());
        }
        rejected.sort_by_key(|(_, d)| std::cmp::Reverse(d.sequence));
        self.rejected.extend(
            rejected
                .into_iter()
                .map(|(id, _)| (record.session.id.clone(), id.clone())),
        );
    }

    pub(crate) fn restore<T>(
        stored: impl IntoIterator<Item = StoredWait<T>>,
        map: &mut BTreeMap<String, StoredWait<T>>,
    ) -> Vec<T>
    where
        T: Clone,
    {
        let mut active = Vec::new();
        for wait in stored {
            if !wait.consumed {
                active.push(wait.source.clone())
            }
            if let Some(row) = wait.rows.first() {
                map.insert(
                    row.resume.key.wait_id.clone(),
                    StoredWait {
                        consumed: true,
                        ..wait
                    },
                );
            }
        }
        active
    }
}

// Loading a row is itself proof of persistence. A marker alone was never
// eligible for handoff. Restore that exact decision without re-reading
// results or creating a new producer event.
pub(crate) fn recover(inner: &mut StateInner) {
    let rows: Vec<_> = inner
        .wait_rows
        .delegations
        .values()
        .flat_map(|w| &w.rows)
        .chain(inner.wait_rows.tests.values().flat_map(|w| &w.rows))
        .cloned()
        .collect();
    // A marker can outlive a deferred session write. Preserve queue order
    // across both producer collections using their shared allocation order.
    let mut rows = rows;
    rows.sort_by_key(|row| {
        row.prompt_id
            .strip_prefix("message-")
            .and_then(|n| n.parse::<u64>().ok())
    });
    for mut row in rows {
        let session = &row.resume.view.session_id;
        let Some(index) = inner.indexed_session(session) else {
            release_marker(inner, &row.resume.key, &row.prompt_id);
            continue;
        };
        let record = &inner.sessions[index];
        inner.wait_rows.loaded_children.insert(session.clone());
        if record
            .prompt_deliveries
            .get(&row.prompt_id)
            .and_then(|d| d.wait_resume.as_ref())
            .is_some_and(|r| r.awaiting_row)
        {
            // An earlier recovery in this process recreated the row but has
            // not yet heard from the writer.
            continue;
        }
        if record.prompt_deliveries.contains_key(&row.prompt_id)
            || record
                .queued_prompts
                .iter()
                .any(|q| q.pending_prompt.id == row.prompt_id)
            || already_queued(record, &row.resume.key)
        {
            release_marker(inner, &row.resume.key, &row.prompt_id);
        } else {
            row.resume.awaiting_row = true;
            inner
                .wait_rows
                .recovered
                .insert(row.prompt_id.clone(), session.clone());
            enqueue(
                inner
                    .session_mut_by_index(index)
                    .expect("locked wait owner"),
                &row,
            );
        }
    }
    reconcile_loaded_children(inner);
}

// Boot may defer the delegation catalog until after listen. Keep the same
// candidates until the authoritative child links have been installed, before
// publishing readiness or allowing any recovered dispatch.
pub(crate) fn reconcile_loaded_children(inner: &mut StateInner) {
    if !inner.delegation_inventory_complete() {
        return;
    }
    let mut children = std::mem::take(&mut inner.wait_rows.loaded_children);
    // Reconcile a split write only with the exact terminal parent link.
    // No runtime grant survives a restart. Unknown and Started remain
    // untouched, as do a different delegation's results and notifications.
    children.retain(|session| {
        let Some(index) = inner.indexed_session(session) else {
            return false;
        };
        let record = &inner.sessions[index];
        if !record.is_local_session()
            || record.session.parent_delegation_id.is_none()
            || !inner
                .indexed_delegation_for_child(session)
                .is_some_and(|i| {
                    let d = &inner.delegations[i];
                    record.session.parent_delegation_id.as_ref() == Some(&d.id)
                        && crate::delegations::delegation_is_terminal(d.status)
                })
        {
            return false;
        }
        Withdrawal::stop_child(inner, index).is_some()
    });
    inner
        .wait_rows
        .rejected
        .retain(|(session, _)| !children.contains(session));
}

impl AppState {
    pub(crate) fn request_recovered_wait_rows(&self) {
        let (rows, rejected, refresh_tests) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // A producer may already have run since the predecessor phase
            // ended. It requests its own proof, even if still unacknowledged.
            let waits = &mut inner.wait_rows;
            (
                std::mem::take(&mut waits.recovered),
                std::mem::take(&mut waits.rejected),
                std::mem::take(&mut waits.deferred_test_refresh),
            )
        };
        for (session, id) in rejected {
            if let Err(error) = self.requeue_rejected_prompt_delivery_at(&session, &id, true) {
                eprintln!("wait delivery> cannot recover rejected prompt {id}: {error:#}");
            }
        }
        for (id, session) in rows {
            self.request_queued_prompt_durability(&session, &id);
        }
        if refresh_tests {
            self.refresh_test_run_waits();
        }
    }

    pub(super) fn wait_dispatch_failed(&self, session: &str, kind: Option<Kind>, error: String) {
        let Some(kind) = kind else {
            return;
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let revision = match self.commit_delta_locked(&mut inner) {
            Ok(revision) => revision,
            Err(cause) => {
                eprintln!(
                    "wait delivery> failed committing dispatch failure for session {session}: {cause:#} (dispatch: {error})"
                );
                return;
            }
        };
        use crate::wire::DeltaEvent;
        let event = match kind {
            Kind::Delegations => DeltaEvent::DelegationWaitResumeDispatchFailed {
                parent_session_id: session.to_owned(),
                revision,
                error,
            },
            Kind::TestRuns => DeltaEvent::TestRunWaitResumeDispatchFailed {
                session_id: session.to_owned(),
                revision,
                error,
                server_instance_id: self.server_instance_id.clone(),
            },
        };
        self.publish_delta_locked(&inner, event);
    }
}

// Capture before dispatch. A confirmed rejection can move the milestone
// to a new prompt id before the caller publishes the failure.
pub(super) fn queued_kind(record: &SessionRecord, id: &str) -> Option<Kind> {
    record
        .prompt_deliveries
        .get(id)?
        .wait_resume
        .as_ref()
        .map(|r| r.key.kind)
}

pub(crate) fn unsent(record: &SessionRecord, id: &str) -> bool {
    record.prompt_deliveries.get(id).is_some_and(|delivery| {
        delivery.wait_resume.is_some()
            && delivery.turn_generation.is_none()
            && matches!(
                delivery.disposition,
                Disposition::Pending | Disposition::HandingOff
            )
    })
}

pub(super) fn retryable_refusal(d: &super::PromptDelivery) -> bool {
    d.disposition == Disposition::Rejected
        && d.entry.is_some()
        && d.wait_resume.as_ref().is_some_and(|w| !w.stopped)
}

// Only the exact live retirement can restore or withdraw this receipt.
// A loaded refusal has no live owner and goes through boot recovery.
pub(crate) fn current_refusal(record: &SessionRecord) -> Option<&str> {
    let refused = record.wait_prompt_ids.refusal.as_ref()?;
    super::prompt_delivery::count_receipt_work();
    crate::session_waits::count_lookup_visit();
    let delivery = record.prompt_deliveries.get(&refused.prompt_id)?;
    (refused.turn == record.active_turn_generation
        && delivery.turn_generation == Some(refused.turn)
        && delivery.write_ahead == refused.write_ahead
        && retryable_refusal(delivery)
        && delivery.wait_resume.as_ref()?.view.session_id == record.session.id
        && delivery.entry.as_ref()?.pending_prompt.id == refused.prompt_id)
        .then_some(refused.prompt_id.as_str())
}

// A failed Claude descriptor shutdown keeps custody of the ending turn.
// Either its prepared dispatch is still live, or discarding a deferred
// callback has already established a refusal. An enqueue alone is uncertain.
pub(crate) fn quarantined_wait(record: &SessionRecord) -> bool {
    record.engram_mcp_runtime_quarantined
        && matches!(record.runtime, crate::session::SessionRuntime::Claude(_))
        && (current_refusal(record).is_some()
            || record
                .live_prompt_attempt(record.active_turn_generation)
                .is_some_and(|(_, d)| d.wait_resume.is_some()))
}

// Between refusal and requeue the receipt alone owns the unsent prompt.
pub(crate) fn has_workflow_prompt(record: &SessionRecord) -> bool {
    record
        .queued_prompts
        .iter()
        .any(|q| q.source == crate::session::QueuedPromptSource::Orchestrator)
        || retained_refusals(record).next().is_some()
}

fn withdrawable_prompts(record: &SessionRecord) -> BTreeSet<String> {
    withdrawal_candidates(record).cloned().collect()
}

pub(crate) fn withdrawal_candidates(record: &SessionRecord) -> impl Iterator<Item = &String> {
    record
        .queued_prompts
        .iter()
        .inspect(|_| count_withdrawal_visit())
        .map(|q| &q.pending_prompt.id)
        .filter(|id| unsent(record, id))
        .chain(retained_refusals(record).map(|(id, _)| id))
}

// A withdrawal needs both the owning session write (including its pause
// and receipts) and removal of the obsolete producer data. A metadata
// commit alone can skip a session row, or precede its deferred write.
#[derive(Clone)]
pub(crate) struct Withdrawal {
    pub(crate) session_id: String,
    pub(crate) minimum: PersistSessionWriteStamp,
    pending: BTreeSet<String>,
    prompts: BTreeSet<String>,
}

impl Withdrawal {
    pub(crate) fn consumed(&self, saved: &PersistedState) -> bool {
        saved.delegation_waits.iter().all(|w| {
            !self.pending.contains(&w.id)
                && w.rows.iter().all(|r| !self.prompts.contains(&r.prompt_id))
        }) && saved.test_run_waits.iter().all(|w| {
            !self.pending.contains(&w.id)
                && w.rows.iter().all(|r| !self.prompts.contains(&r.prompt_id))
        })
    }

    // Run after settling the stopped runtime. A durable rejection with a
    // retained entry is proof of non-delivery even after queue promotion.
    pub(crate) fn stop(inner: &mut StateInner, index: usize) -> Option<Self> {
        let record = &inner.sessions[index];
        let session = &record.session.id;
        let pending = inner
            .delegation_waits
            .iter()
            .filter(|w| &w.parent_session_id == session)
            .map(|w| w.id.clone())
            .chain(
                inner
                    .test_run_waits
                    .iter()
                    .filter(|w| &w.session_id == session)
                    .map(|w| w.id.clone()),
            )
            .collect();
        let prompts = withdrawable_prompts(record);
        Self::withdraw(inner, index, pending, prompts, "Stopped before dispatch")
    }

    // A canceled child cannot replay the unsent result of its own wait.
    // Before queue removal the child owns both queued resumes and any
    // proven refusal detached from the queue by promotion. Neither the
    // parent's notification nor a possibly delivered turn belongs here.
    pub(crate) fn stop_child(inner: &mut StateInner, index: usize) -> Option<Self> {
        let record = &mut inner.sessions[index];
        record.session.parent_delegation_id.as_ref()?;
        let prompts = withdrawable_prompts(record);
        if current_refusal(record).is_some() {
            record.wait_prompt_ids.refusal = None;
        }
        let withdrawal = Self::withdraw(
            inner,
            index,
            BTreeSet::new(),
            prompts,
            "Child session stopped before dispatch",
        )?;
        if let Some(ids) = inner
            .wait_rows
            .child_cancels
            .get_mut(&withdrawal.session_id)
        {
            Arc::make_mut(ids).extend(withdrawal.prompts.iter().cloned());
        }
        Some(withdrawal)
    }

    pub(crate) fn clear_workflow(inner: &mut StateInner, index: usize) -> bool {
        let prompts = withdrawable_prompts(&inner.sessions[index]);
        Self::withdraw(
            inner,
            index,
            BTreeSet::new(),
            prompts,
            "Workflow stopped before dispatch",
        )
        .is_some()
    }

    pub(crate) fn cancel(inner: &mut StateInner, index: usize, id: &str) -> Option<Self> {
        let record = &inner.sessions[index];
        if !record
            .queued_prompts
            .iter()
            .any(|q| q.pending_prompt.id == id)
            || !record.prompt_deliveries.get(id).is_some_and(|d| {
                d.wait_resume.is_some()
                    && matches!(
                        d.disposition,
                        Disposition::Pending | Disposition::HandingOff
                    )
            })
        {
            return None;
        }
        Self::withdraw(
            inner,
            index,
            BTreeSet::new(),
            BTreeSet::from([id.to_owned()]),
            "Canceled before dispatch",
        )
    }

    fn withdraw(
        inner: &mut StateInner,
        index: usize,
        pending: BTreeSet<String>,
        prompts: BTreeSet<String>,
        reason: &str,
    ) -> Option<Self> {
        if pending.is_empty() && prompts.is_empty() {
            return None;
        }
        for id in &prompts {
            let record = inner
                .session_mut_by_index(index)
                .expect("locked wait owner");
            let delivery = record
                .prompt_deliveries
                .get_mut(id)
                .expect("wait has a receipt");
            let resume = delivery
                .wait_resume
                .as_mut()
                .expect("withdrawing a native wait");
            resume.stopped = true;
            resume.awaiting_row = false;
            delivery.disposition = Disposition::Rejected;
            delivery.entry = None;
            delivery.reason = Some(reason.into());
            delivery.resume = None;
            let key = resume.key.clone();
            super::prompt_delivery::update_delivery_view(record, id);
            release_marker(inner, &key, id);
        }
        let record = inner
            .session_mut_by_index(index)
            .expect("locked wait owner");
        if !prompts.is_empty() {
            record
                .queued_prompts
                .retain(|q| !prompts.contains(&q.pending_prompt.id));
            record.sync_promoted_queue();
        }
        Some(Self {
            session_id: record.session.id.clone(),
            minimum: PersistSessionWriteStamp::capture(record),
            pending,
            prompts,
        })
    }

    pub(crate) fn committed(
        mut self,
        record: &SessionRecord,
        dispatch: PersistDispatch,
    ) -> Option<Self> {
        // The synchronous row-bound commit has already checked this session.
        self.minimum = PersistSessionWriteStamp::capture(record);
        (dispatch == PersistDispatch::BackgroundQueued).then_some(self)
    }
}

pub(crate) struct ChildCancelProof {
    target: Withdrawal,
    ids: Arc<BTreeSet<String>>,
}

impl WaitRows {
    pub(crate) fn begin_child_cancel(&mut self, child: &str) {
        self.child_cancels.entry(child.to_owned()).or_default();
    }
}

impl AppState {
    // A terminal Cancel can be idempotent in memory while its previous
    // shared write failed. Retry the write, never the removed queue rows.
    pub(crate) fn commit_child_cancel_locked(
        &self,
        inner: &mut StateInner,
        child: &str,
        changed: bool,
    ) -> anyhow::Result<(u64, Option<ChildCancelProof>)> {
        let cancels = &mut inner.wait_rows.child_cancels;
        let Some(ids) = cancels.get(child).filter(|ids| !ids.is_empty()).cloned() else {
            cancels.remove(child);
            let revision = if changed {
                self.commit_locked(inner)?
            } else {
                inner.revision
            };
            return Ok((revision, None));
        };
        let index = inner
            .find_session_index(child)
            .ok_or_else(|| anyhow::anyhow!("withdrawn child session missing"))?;
        let (revision, dispatch) = self.commit_session_locked_with_dispatch(inner, child)?;
        if dispatch == PersistDispatch::Synchronous {
            inner.wait_rows.child_cancels.remove(child);
            return Ok((revision, None));
        }
        let target = Withdrawal {
            session_id: child.to_owned(),
            minimum: PersistSessionWriteStamp::capture(&inner.sessions[index]),
            pending: BTreeSet::new(),
            prompts: (*ids).clone(),
        };
        Ok((revision, Some(ChildCancelProof { target, ids })))
    }

    pub(crate) fn confirm_child_cancel(
        &self,
        proof: Option<ChildCancelProof>,
    ) -> Result<(), ApiError> {
        let Some(ChildCancelProof { target, ids }) = proof else {
            return Ok(());
        };
        let child = target.session_id.clone();
        self.confirm_wait_withdrawal(Some(target))?;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        // Another detach during the fence owns a new set.
        let cancels = &mut inner.wait_rows.child_cancels;
        if cancels
            .get(&child)
            .is_some_and(|current| Arc::ptr_eq(current, &ids))
        {
            cancels.remove(&child);
        }
        Ok(())
    }

    pub(crate) fn confirm_wait_withdrawal(
        &self,
        target: Option<Withdrawal>,
    ) -> Result<(), ApiError> {
        let Some(target) = target else { return Ok(()) };
        let clock = self.engram_budget_clock();
        let deadline = clock.now() + super::QUEUED_PROMPT_DURABILITY_BUDGET;
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::WaitWithdrawal(Box::new(target)),
            deadline,
            clock,
        );
        self.persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .map_err(|_| ApiError::internal("Wait withdrawal writer stopped"))?;
        waiter
            .wait_until(deadline)
            .unwrap_or(Err(PersistFenceError::Deadline))
            .map_err(|e| {
                ApiError::internal(format!("Wait withdrawal persistence unconfirmed: {e:?}"))
            })
    }
}

#[cfg(test)]
pub(crate) fn append_views(record: &SessionRecord, views: &mut Vec<SessionWaitView>) {
    append_report_views(record, views, manual_resume_head(record));
}

pub(crate) fn append_report_views(
    record: &SessionRecord,
    views: &mut Vec<SessionWaitView>,
    manual_head: Option<&str>,
) {
    let index = &record.wait_prompt_ids;
    if index.milestones.is_empty() {
        return;
    }
    // The receipt may be older than the visible settled history.
    for view in views.iter_mut() {
        crate::session_waits::count_lookup_visit();
        if view.kind == Kind::TestRuns
            && view.resume.is_none()
            && view.registration == SessionWaitRegistrationState::ResumedAwaitingEvidence
            && index.milestones.contains_key(&(
                Kind::TestRuns,
                view.wait_id.clone(),
                Milestone::FirstResume,
            ))
        {
            view.delivery = Stage::AwaitingCondition;
        }
    }
    for id in index.visible() {
        #[cfg(test)]
        TEST_REPORT_VISITS.with(|visits| {
            *visits
                .borrow_mut()
                .entry(record.session.id.clone())
                .or_default() += 1;
        });
        crate::session_waits::count_lookup_visit();
        let Some(d) = record.prompt_deliveries.get(id) else {
            continue;
        };
        let Some(resume) = &d.wait_resume else {
            continue;
        };
        #[cfg(test)]
        super::TEST_WAIT_OUTPUT.with(|count| count.set(count.get() + 1));
        let mut view = resume.view.clone();
        let held = record
            .queued_prompt_durability_holds
            .get(id)
            .filter(|hold| !hold.acknowledged);
        let mut reason = held
            .map(|h| {
                h.failure
                    .clone()
                    .unwrap_or_else(|| "Waiting for queue persistence".into())
            })
            .or_else(|| d.reason.clone());
        view.delivery = match d.disposition {
            Disposition::Accepted if d.turn_generation.is_some() && d.message_id.is_some() => {
                Stage::Started
            }
            Disposition::Rejected if resume.stopped => Stage::Stopped,
            Disposition::Pending => Stage::Queued,
            Disposition::HandingOff if d.turn_generation.is_none() => {
                reason = Some("Waiting for handoff persistence".into());
                Stage::Queued
            }
            _ => {
                reason.get_or_insert_with(|| {
                    "Runtime start unconfirmed. Check the original result before retrying.".into()
                });
                Stage::Unknown
            }
        };
        view.resume = Some(ResumeView {
            milestone: resume.key.milestone,
            prompt_id: id.clone(),
            disposition: d.disposition,
            can_resume: manual_head == Some(id.as_str()),
            reason,
            message_id: d
                .message_id
                .clone()
                .filter(|_| view.delivery == Stage::Started),
            turn_generation: d
                .turn_generation
                .filter(|_| view.delivery == Stage::Started),
        });
        views.push(view);
    }
}

pub(crate) fn fail_row_commit(record: &mut SessionRecord, id: &str, error: &anyhow::Error) -> bool {
    if let Some(hold) = record.queued_prompt_durability_holds.get_mut(id)
        && hold.wait_key.is_some()
        && !hold.acknowledged
    {
        hold.failure = Some(format!("Wait queue commit failed: {error:#}"));
        record.wait_prompt_ids.touch_projection();
        return true;
    }
    false
}

// A failed producer commit never reaches its post-commit fence request.
// Some callers keep memory authoritative, others roll back their new rows.
pub(crate) fn producer_commit_failed(
    inner: &mut StateInner,
    error: &anyhow::Error,
) -> BTreeSet<String> {
    let mut owners = BTreeSet::new();
    for (session, id) in std::mem::take(&mut inner.wait_rows.uncommitted) {
        if let Some(index) = inner.indexed_session(&session)
            && fail_row_commit(&mut inner.sessions[index], &id, error)
        {
            owners.insert(session);
        }
    }
    owners
}

pub(crate) fn replacement_at_head(record: &SessionRecord) -> bool {
    ordinary_queue_position(record)
        .and_then(|pos| {
            record
                .prompt_deliveries
                .get(&record.queued_prompts[pos].pending_prompt.id)
        })
        .and_then(|d| d.wait_resume.as_ref())
        .is_some_and(|r| r.refused_turn == Some(record.active_turn_generation))
}

pub(crate) fn can_drain_after_turn(record: &SessionRecord) -> bool {
    !record.queued_prompts.is_empty() && !replacement_at_head(record)
}

// Surface the operator action only for a failed proof or a proven unsent
// report that needs a fresh wake. An ordinary pending write owns no action.
pub(crate) fn manual_resume_head(record: &SessionRecord) -> Option<&str> {
    if record.queued_prompt_durability_holds.is_empty()
        || record.orchestrator_auto_dispatch_blocked
        || !matches!(
            record.session.status,
            SessionStatus::Idle | SessionStatus::Error
        )
        || record.runtime_stop_in_progress
        || record.runtime_stop_owner.is_some()
        || record.dedicated_cleanup_holds_admission()
        || record
            .live_prompt_attempts
            .contains_key(&record.active_turn_generation)
        || record.codex_terminal_identity_unresolved
        || crate::session::record_has_archived_codex_thread(record)
    {
        return None;
    }
    let id = &record.queued_prompts[ordinary_queue_position(record)?]
        .pending_prompt
        .id;
    let delivery = record.prompt_deliveries.get(id)?;
    let wait = delivery.wait_resume.as_ref()?;
    let hold = record.queued_prompt_durability_holds.get(id)?;
    (delivery.disposition == Disposition::Pending
        && delivery.turn_generation.is_none()
        && hold.wait_key.as_ref() == Some(&wait.key)
        && if hold.acknowledged {
            wait.requires_explicit_wake || delivery.reason.is_some()
        } else {
            hold.failure.is_some()
        })
    .then_some(id.as_str())
}

// Revocation can precede the first successful row proof. Such a row has
// no failure reason, but still needs an operator or a new confirmed Send.
pub(crate) fn resumable_unpaused_head(record: &SessionRecord, explicit_human: bool) -> bool {
    let Some(position) = ordinary_queue_position(record) else {
        return false;
    };
    let id = &record.queued_prompts[position].pending_prompt.id;
    record.prompt_deliveries.get(id).is_some_and(|delivery| {
        delivery.wait_resume.as_ref().is_some_and(|wait| {
            delivery.reason.is_some()
                || (explicit_human
                    && wait.requires_explicit_wake
                    && delivery.disposition == Disposition::Pending
                    && delivery.turn_generation.is_none()
                    && record
                        .queued_prompt_durability_holds
                        .get(id)
                        .is_some_and(|hold| {
                            hold.wait_key.as_ref() == Some(&wait.key) && hold.acknowledged
                        }))
        })
    })
}

pub(crate) fn failed_head(record: &SessionRecord) -> Option<String> {
    failed_activation_head(record, None)
}

// An accepted composer Send may arrive between a refusal and its terminal
// callback. Only the replacement of that very turn can inherit the Send.
fn active_replacement(record: &SessionRecord, owner: &QueuedTurnOwner) -> bool {
    record.session.status == SessionStatus::Active
        && !owner.required_carriers.is_empty()
        && record
            .prompt_deliveries
            .get(&owner.prompt_id)
            .and_then(|d| d.wait_resume.as_ref())
            .is_some_and(|wait| {
                wait.suppress_row_wake && wait.refused_turn == Some(record.active_turn_generation)
            })
}

pub(crate) fn failed_activation_head(
    record: &SessionRecord,
    owner: Option<&QueuedTurnOwner>,
) -> Option<String> {
    held_head(record, owner)
        .filter(|id| record.queued_prompt_durability_holds[id].failure.is_some())
}

fn held_head(record: &SessionRecord, owner: Option<&QueuedTurnOwner>) -> Option<String> {
    let during_refusal = owner.is_some_and(|owner| active_replacement(record, owner));
    // A Send can bind during the claim that is ending this very refusal.
    // It cannot promote until take_row_activation sees the claim released.
    let claimed_refusal = during_refusal
        && record.runtime_stop_owner.as_ref().is_some_and(|claim| {
            claim.kind == crate::state::RuntimeStopOwnerKind::LostRuntimeTerminalization
                && claim.generation == record.runtime_stop_generation
                && match &claim.token {
                    Some(token) => record.runtime.matches_runtime_token(token),
                    None => matches!(record.runtime, crate::session::SessionRuntime::None),
                }
        });
    if record.orchestrator_auto_dispatch_blocked
        || (record.runtime_stop_in_progress && !claimed_refusal)
        || (!during_refusal
            && matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            ))
    {
        return None;
    }
    let id = &record.queued_prompts[ordinary_queue_position(record)?]
        .pending_prompt
        .id;
    let delivery = record.prompt_deliveries.get(id)?;
    let hold = record.queued_prompt_durability_holds.get(id)?;
    (delivery.disposition == Disposition::Pending
        && delivery.wait_resume.as_ref().is_some_and(|wait| {
            hold.wait_key.as_ref() == Some(&wait.key)
                && (!record.runtime_stop_in_progress
                    || wait.stop_generation == record.runtime_stop_generation)
        })
        && delivery.turn_generation.is_none()
        && (during_refusal || !hold.acknowledged))
        .then(|| id.clone())
}

pub(crate) fn grant_producer_wake(record: &mut SessionRecord, id: &str) {
    if let Some(owner) = QueuedTurnOwner::capture(record)
        && owner.prompt_id == id
    {
        activate_held_head(record, &owner);
    }
}

impl WaitResume {
    pub(super) fn attempt_release(&self) -> Option<QueuedTurnOwner> {
        let mut owner = self.attempt_activation.as_deref()?.clone();
        owner.wait_release = self
            .attempt_origin
            .as_deref()
            .cloned()
            .map(super::queued_turn_owner::WaitRelease::new)
            .map(Arc::new);
        Some(owner)
    }

    // A competing drain may reach the write gate before the row callback.
    // Use the same live release there, including when a Workflow Stop holds
    // it. A closed callback or a different Pending nonce owns nothing.
    pub(super) fn independent_row_release(
        &self,
        record: &SessionRecord,
    ) -> Option<QueuedTurnOwner> {
        let release = self.row_release.upgrade()?;
        let grant = self.attempt_activation.as_deref()?;
        if !grant.required_carriers.is_empty()
            || (self.requires_explicit_wake
                && self.explicit_retry_nonce.as_ref() != Some(&release.origin.row_nonce))
        {
            return None;
        }
        let mut owner = grant.clone();
        owner.wait_release = Some(release);
        owner.matches(record).then_some(owner)
    }
}

// Callers check the row or attempt nonce and validate the incoming owner.
// Keep only grants for the same live head. A new independent activation
// needs no Human, and an earlier independent wake stays independent.
pub(super) fn combine_activations(
    record: &SessionRecord,
    owner: &QueuedTurnOwner,
    previous: &QueuedTurnOwner,
) -> QueuedTurnOwner {
    if owner.required_carriers.is_empty()
        || previous.prompt_id != owner.prompt_id
        || !previous.matches(record)
    {
        return owner.clone();
    }
    if previous.required_carriers.is_empty() {
        return previous.clone();
    }
    let mut combined = owner.clone();
    for row in &record.queued_prompts {
        let id = &row.pending_prompt.id;
        if let Some(intent) = previous.required_carriers.get(id)
            && *intent == super::receipted_prompt_intent(row)
        {
            combined
                .required_carriers
                .insert(id.clone(), intent.clone());
        }
    }
    combined
}

// While the replacement proof is in flight an independent Send attaches
// to it instead of starting a second write. Cleanup may still be pending.
pub(crate) fn activate_held_head(record: &mut SessionRecord, owner: &QueuedTurnOwner) -> bool {
    let id = &owner.prompt_id;
    if held_head(record, Some(owner)).as_ref() != Some(id) || !owner.matches(record) {
        return false;
    }
    let hold = &record.queued_prompt_durability_holds[id];
    if hold.failure.is_some() {
        return false;
    }
    let Some(wait) = record.prompt_deliveries[id].wait_resume.as_ref() else {
        return false;
    };
    if wait.requires_explicit_wake && owner.required_carriers.is_empty() {
        // An automatic drain cannot replace a confirmed Send or Resume.
        return false;
    }
    let grant = match wait.row_activation.as_deref() {
        Some((nonce, previous)) if *nonce == hold.nonce => {
            combine_activations(record, owner, previous)
        }
        _ => owner.clone(),
    };
    let resume = record
        .prompt_deliveries
        .get_mut(id)
        .and_then(|delivery| delivery.wait_resume.as_mut())
        .expect("held wait head has a native receipt");
    resume.stop_generation = owner.stop_generation;
    resume.row_activation = Some(Box::new((hold.nonce.clone(), grant)));
    true
}

impl AppState {
    /// A closed account must retain the Pending owner. The writer callback
    /// retires an unpromoted attempt as soon as this drain returns, so parking
    /// its write-ahead nonce would leave sign-in with a stale activation.
    pub(crate) fn codex_activation_is_held(
        &self,
        inner: &mut StateInner,
        index: usize,
        queued: &crate::session::QueuedPromptRecord,
        owner: &mut QueuedTurnOwner,
    ) -> bool {
        let record = &inner.sessions[index];
        let id = &queued.pending_prompt.id;
        if let Some(delivery) = record.prompt_deliveries.get(id)
            && let Some(wait) = &delivery.wait_resume
            && delivery.disposition == Disposition::HandingOff
            && delivery.write_ahead_acknowledged
            && delivery.turn_generation.is_none()
            && delivery.resume.is_none()
        {
            if self.codex_account.check_dispatch().is_ok() {
                return false;
            }
            // Resolve the live alternatives before rotating the nonce. A
            // competing drain cannot replace the attempt's original grant.
            let mut grant = wait.attempt_activation.as_deref().unwrap_or(owner).clone();
            let Some(origin) = &wait.attempt_origin else {
                return true;
            };
            if grant.prompt_id != *id
                || !grant.matches(record)
                || wait.stop_generation != record.runtime_stop_generation
                || !super::selection::restored_wait_allows_dispatch(record, id)
            {
                return true;
            }
            let row_nonce = origin.row_nonce.clone();
            let explicit = wait.requires_explicit_wake
                && wait.attempt_activation.is_some()
                && grant.required_carriers.is_empty();
            self.return_unsent_attempt_to_pending_locked(inner, index, id);
            let record = &mut inner.sessions[index];
            let delivery = record.prompt_deliveries.get_mut(id).expect("retained wait");
            let wait = delivery.wait_resume.as_mut().expect("native wait");
            grant.write_ahead = Some(delivery.write_ahead.clone());
            grant.wait_release = None;
            wait.explicit_retry_nonce = explicit.then(|| row_nonce.clone());
            wait.row_activation = Some(Box::new((row_nonce, grant)));
            let Some(release) = take_row_activation(record, id) else {
                return true;
            };
            *owner = release;
        }
        // Sign-in may have completed during the return to Pending. Either
        // park the fresh release atomically or continue to a new write-ahead.
        self.codex_account.workflow_dispatch_is_held(
            &inner.sessions[index],
            queued,
            Some(crate::turn::QueuedDrainOwner::Activation(owner.clone())),
        )
    }
}

// A confirmed Send can join an outstanding release or attempt. A row
// callback which has already lost its last carrier may have returned, so
// the fresh Send must then run its own ordinary drain.
pub(crate) fn bind_fresh_send(record: &mut SessionRecord, owner: &QueuedTurnOwner) -> bool {
    if owner.required_carriers.is_empty()
        || record.orchestrator_auto_dispatch_blocked
        || record.runtime_stop_in_progress
        || !owner.matches(record)
    {
        return false;
    }
    let id = &owner.prompt_id;
    let Some(delivery) = record.prompt_deliveries.get(id) else {
        return false;
    };
    let Some(wait) = &delivery.wait_resume else {
        return false;
    };
    let Some(old) = &wait.attempt_activation else {
        return false;
    };
    let released = delivery.disposition == Disposition::Pending
        && wait.row_release.upgrade().is_some_and(|release| {
            release.open() && wait.attempt_origin.as_deref() == Some(&release.origin)
        })
        // The old carrier may already have been canceled. Its identity
        // still binds the callback, but only the new Send grants a wake.
        && old.matches_queue(record)
        && wait
            .attempt_origin
            .as_ref()
            .is_some_and(|origin| origin.pending_nonce == delivery.write_ahead);
    if (released || delivery.disposition == Disposition::HandingOff)
        && delivery.turn_generation.is_none()
        && wait.stop_generation == record.runtime_stop_generation
        && old.write_ahead == owner.write_ahead
        && old.stop_generation == owner.stop_generation
        && old.active_turn_generation == owner.active_turn_generation
        && record
            .queued_prompt_durability_holds
            .get(id)
            .is_some_and(|hold| {
                hold.acknowledged
                    && hold.failure.is_none()
                    && hold.wait_key.as_ref() == Some(&wait.key)
                    && wait
                        .attempt_origin
                        .as_ref()
                        .is_some_and(|origin| origin.row_nonce == hold.nonce)
            })
    {
        let grant = combine_activations(record, owner, old);
        record
            .prompt_deliveries
            .get_mut(id)
            .and_then(|d| d.wait_resume.as_mut())
            .expect("checked native attempt")
            .attempt_activation = Some(Box::new(grant));
        return true;
    }
    false
}

pub(crate) fn transfer_row_generation(wait: &mut WaitResume, generation: u64) {
    if let Some(bound) = &mut wait.row_activation
        && bound.1.stop_generation == wait.stop_generation
        && wait.stop_generation.wrapping_add(1).max(1) == generation
    {
        bound.1.stop_generation = generation;
    }
    wait.stop_generation = generation;
}

// Shared Codex claims a terminalization generation before ending the
// refusing turn. This is the same cleanup, not an operator Stop.
pub(crate) fn transfer_refusing_turn(record: &mut SessionRecord, generation: u64) {
    let Some(pos) = ordinary_queue_position(record) else {
        return;
    };
    let id = &record.queued_prompts[pos].pending_prompt.id;
    if let Some(wait) = record
        .prompt_deliveries
        .get(id)
        .and_then(|d| d.wait_resume.as_ref())
        && wait.refused_turn == Some(record.active_turn_generation)
        && wait.suppress_row_wake
        && wait.stop_generation == record.runtime_stop_generation
        && let Some(wait) = record
            .prompt_deliveries
            .get_mut(id)
            .and_then(|d| d.wait_resume.as_mut())
    {
        transfer_row_generation(wait, generation);
    }
}

// Row confirmation and turn cleanup can arrive in either order. Only the
// last one consumes the bound owner, while both still name the same head.
pub(super) fn take_row_activation(record: &mut SessionRecord, id: &str) -> Option<QueuedTurnOwner> {
    let hold = record.queued_prompt_durability_holds.get(id)?;
    if !hold.acknowledged
        || hold.failure.is_some()
        || record.runtime_stop_in_progress
        || record.orchestrator_auto_dispatch_blocked
        || matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        )
    {
        return None;
    }
    let delivery = record.prompt_deliveries.get(id)?;
    let wait = delivery.wait_resume.as_ref()?;
    let (nonce, owner) = wait.row_activation.as_deref()?;
    if delivery.disposition != Disposition::Pending
        || delivery.turn_generation.is_some()
        || hold.wait_key.as_ref() != Some(&wait.key)
        || *nonce != hold.nonce
        || owner.prompt_id != id
        || !owner.matches(record)
    {
        return None;
    }
    let delivery = record.prompt_deliveries.get_mut(id)?;
    let wait = delivery.wait_resume.as_mut()?;
    let (row_nonce, owner) = *wait.row_activation.take()?;
    wait.attempt_origin = Some(Box::new(super::prompt_delivery::WaitRowOrigin {
        row_nonce,
        pending_nonce: delivery.write_ahead.clone(),
    }));
    wait.attempt_activation = Some(Box::new(owner));
    let release = wait.attempt_release()?;
    wait.row_release = std::sync::Arc::downgrade(release.wait_release.as_ref()?);
    Some(release)
}

// Take the continuation under the same lock that ends this turn. Its
// ordinary queue owner is checked again when dispatch runs off lock.
pub(crate) struct RefusalWake(QueuedTurnOwner, Kind);

impl RefusalWake {
    pub(crate) fn take(record: &mut SessionRecord) -> Option<Self> {
        let pos = ordinary_queue_position(record)?;
        let id = &record.queued_prompts[pos].pending_prompt.id;
        let wait = record.prompt_deliveries.get(id)?.wait_resume.as_ref()?;
        if wait.refused_turn != Some(record.active_turn_generation) || wait.row_activation.is_none()
        {
            return None;
        }
        let kind = wait.key.kind;
        let id = id.clone();
        Some(Self(take_row_activation(record, &id)?, kind))
    }

    pub(crate) fn release(self, state: &AppState, session_id: &str) {
        state.wake_receipted_owner(session_id, self.0, Some(self.1));
    }
}

// Only a failed synchronous Workflow stop may transfer this pending wake.
// Capture before advancing the generation so a later failure cannot revive
// a wake invalidated by a previous Stop or a replacement proof.
pub(crate) struct WorkflowWake {
    grant: (String, QueuedTurnOwner),
}

impl WorkflowWake {
    fn pending_grant(record: &SessionRecord) -> Option<&(String, QueuedTurnOwner)> {
        let id = &record.queued_prompts[ordinary_queue_position(record)?]
            .pending_prompt
            .id;
        let hold = record.queued_prompt_durability_holds.get(id)?;
        let d = record.prompt_deliveries.get(id)?;
        let wait = d.wait_resume.as_ref()?;
        let grant @ (nonce, owner) = wait.row_activation.as_deref()?;
        // A passive replacement has no wake of its own. A confirmed Send
        // can still be waiting for this refusing turn to finish, even if
        // its row was acknowledged before or during the shutdown attempt.
        let eligible = if wait.suppress_row_wake {
            active_replacement(record, owner)
        } else {
            !hold.acknowledged
        };
        (eligible
            && owner.prompt_id == *id
            && nonce == &hold.nonce
            && hold.wait_key.as_ref() == Some(&wait.key)
            && hold.failure.is_none()
            && wait.stop_generation == owner.stop_generation
            && !record.orchestrator_auto_dispatch_blocked
            && d.disposition == Disposition::Pending
            && d.turn_generation.is_none())
        .then_some(grant)
    }

    pub(crate) fn capture(record: &SessionRecord) -> Option<Self> {
        let grant = Self::pending_grant(record)?;
        grant.1.matches(record).then(|| Self {
            grant: grant.clone(),
        })
    }

    // The caller still owns the failed member shutdown and its runtime.
    // Move the unused grant in place. Only take_row_activation may spend it.
    pub(crate) fn restore(self, record: &mut SessionRecord) {
        if Self::pending_grant(record) != Some(&self.grant) {
            return;
        }
        let (_, mut owner) = self.grant;
        let generation = owner.stop_generation.wrapping_add(1).max(1);
        owner.stop_generation = generation;
        if owner.matches(record)
            && let Some(wait) = record
                .prompt_deliveries
                .get_mut(&owner.prompt_id)
                .and_then(|d| d.wait_resume.as_mut())
        {
            transfer_row_generation(wait, generation);
        }
    }
}

impl AppState {
    /// Returns true when this activation must stop here: its owner changed
    /// or the wait now owns the drain through its outstanding proof.
    pub(crate) fn prepare_wait_drain(
        &self,
        session_id: &str,
        owner: Option<&crate::turn::QueuedDrainOwner>,
    ) -> anyhow::Result<bool> {
        use crate::turn::{QueuedDrainOwner, QueuedResumeIntent};
        let activation = match owner {
            Some(QueuedDrainOwner::Activation(expected)) => Some(expected),
            Some(QueuedDrainOwner::Resume {
                queue,
                intent: QueuedResumeIntent::HumanSend(_),
            }) if !queue.required_carriers.is_empty() => Some(queue),
            _ => None,
        };
        if owner.is_none() || activation.is_some() {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.indexed_session(session_id) {
                let record = &inner.sessions[index];
                if activation.is_some_and(|expected| !expected.matches(record)) {
                    return Ok(true);
                }
                if let Some(id) = failed_activation_head(record, activation) {
                    if activation.is_none_or(|owner| owner.required_carriers.is_empty())
                        && record.prompt_deliveries[&id]
                            .wait_resume
                            .as_ref()
                            .is_some_and(|wait| wait.requires_explicit_wake)
                    {
                        return Ok(true);
                    }
                    self.retry_wait_row_locked(&mut inner, index, &id, activation, false)?;
                    drop(inner);
                    self.request_queued_prompt_durability(session_id, &id);
                    return Ok(true);
                }
                if let Some(QueuedDrainOwner::Resume {
                    queue,
                    intent: QueuedResumeIntent::HumanSend(_),
                }) = owner
                {
                    bind_fresh_send(&mut inner.sessions[index], queue);
                }
                if let Some(expected) = activation
                    && activate_held_head(&mut inner.sessions[index], expected)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn retry_wait_row_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        id: &str,
        activation: Option<&QueuedTurnOwner>,
        explicit_resume: bool,
    ) -> anyhow::Result<()> {
        let record = inner
            .session_mut_by_index(index)
            .expect("locked wait owner");
        let grant = activation
            .cloned()
            .or_else(|| QueuedTurnOwner::capture(record))
            .filter(|owner| owner.prompt_id == id && owner.matches(record))
            .ok_or_else(|| anyhow::anyhow!("the failed wait is no longer the queue head"))?;
        record.wait_prompt_ids.touch_projection();
        let hold = record
            .queued_prompt_durability_holds
            .get_mut(id)
            .expect("failed head has a hold");
        hold.nonce = uuid::Uuid::new_v4().to_string();
        hold.failure = None;
        let resume = record
            .prompt_deliveries
            .get_mut(id)
            .expect("failed wait has a receipt")
            .wait_resume
            .as_mut()
            .expect("failed wait retains its milestone");
        resume.stop_generation = record.runtime_stop_generation;
        resume.suppress_row_wake = activation.is_some();
        resume.explicit_retry_nonce = explicit_resume.then(|| hold.nonce.clone());
        resume.row_activation = Some(Box::new((hold.nonce.clone(), grant)));
        if let Err(error) = self.commit_locked(inner) {
            fail_row_commit(&mut inner.sessions[index], id, &error);
            self.publish_session_waits_for_sessions_locked(
                inner,
                [inner.sessions[index].session.id.clone()],
            );
            return Err(error);
        }
        Ok(())
    }
}
