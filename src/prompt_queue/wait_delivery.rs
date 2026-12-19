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
    pub(crate) static TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK: std::cell::RefCell<
        Option<Arc<dyn Fn() -> Option<ApiError> + Send + Sync>>,
    > = const { std::cell::RefCell::new(None) };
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

#[derive(Clone)]
pub(crate) struct BootWithdrawalProofAttempt {
    pub(crate) attempt_id: u64,
    /// Shared target across all boot-tracked prompt IDs withdrawn by the same
    /// Cancel/Stop/Workflow operation (no full-set copy per `W`).
    pub(crate) withdrawal: Arc<Withdrawal>,
    /// True when the triggering commit failed or has not yet proved this
    /// session's row saved, so retry must persist the current state before
    /// running the `WaitWithdrawal` fence.
    pub(crate) needs_commit_before_fence: bool,
    /// Optional `HumanPromptRow` stamp also required by Cancel's second
    /// confirmation when a cancelled typed/carrier row was recorded.
    pub(crate) require_human_row: Option<PersistSessionWriteStamp>,
    /// True while staged under `StateInner` by `clear_stopped_orchestrator_queued_prompts`
    /// so `orchestrators/lifecycle.rs` can claim it right after its single
    /// batch commit, while locked-only callers leave it for the retry tick.
    pub(crate) staged_workflow: bool,
}

impl std::fmt::Debug for BootWithdrawalProofAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootWithdrawalProofAttempt")
            .field("attempt_id", &self.attempt_id)
            .field("session_id", &self.withdrawal.session_id)
            .field("needs_commit_before_fence", &self.needs_commit_before_fence)
            .field("staged_workflow", &self.staged_workflow)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BootWithdrawalRetryPhase {
    WaitWithdrawal,
    HumanPromptRow,
}

#[derive(Clone)]
struct InFlightBootWithdrawalRetry {
    /// Monotonic per-dispatch run identity, distinct from `group_attempt_id`
    /// so a post-timeout retry of the same group never collides with a late
    /// callback from an earlier dispatch.
    run_id: u64,
    group_attempt_id: u64,
    prompt_ids: Vec<String>,
    phase: BootWithdrawalRetryPhase,
    deadline: std::time::Instant,
    require_human_row: Option<PersistSessionWriteStamp>,
}

impl std::fmt::Debug for InFlightBootWithdrawalRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InFlightBootWithdrawalRetry")
            .field("run_id", &self.run_id)
            .field("group_attempt_id", &self.group_attempt_id)
            .field("prompt_ids", &self.prompt_ids)
            .field("phase", &self.phase)
            .field("has_human_row", &self.require_human_row.is_some())
            .finish()
    }
}

#[derive(Default, Clone, Debug)]
pub(crate) struct WaitRows {
    pub(super) stopping: BTreeMap<String, super::workflow_waits::MemberStop>,
    // A public Cancel can withdraw on refresh, detach, or both. Keep
    // those exact IDs through a failed shared commit or writer fence.
    child_cancels: BTreeMap<String, Arc<BTreeSet<String>>>,
    // Populated only during row load. A crash can separate a durable
    // refusal from the replacement prompt's commit. Keyed by `session_id`
    // (O(log S) lookup/removal) with original ascending sequence order inside
    // each session bucket.
    rejected: BTreeMap<String, Vec<String>>,
    // Boot-placed rejected wait IDs whose `commit_session_locked_with_dispatch`
    // returned `PersistDispatch::BackgroundQueued` and whose exact durability
    // proofs are still pending before the session's `RejectedWaitPlacement`
    // barrier may open.
    pub(crate) pending_boot_rejected_proofs: BTreeMap<String, Vec<String>>,
    next_boot_withdrawal_attempt_id: u64,
    next_boot_withdrawal_retry_run_id: u64,
    // Shared retryable withdrawal proof targets keyed by `(session_id ->
    // prompt_id)`. Multiple IDs from one Stop/Workflow share one `Arc<Withdrawal>`
    // and one `attempt_id`.
    boot_withdrawal_proof_retries: BTreeMap<String, BTreeMap<String, BootWithdrawalProofAttempt>>,
    // At most one active non-blocking boot-withdrawal proof retry per session.
    in_flight_boot_withdrawal_retries: BTreeMap<String, InFlightBootWithdrawalRetry>,
    // The terminal delegation may reach disk before its child's queue.
    loaded_children: BTreeSet<String>,
    // Only rows rebuilt from a marker lack a saved queue position. Keep
    // their prompt IDs and owners until boot requests their first proofs.
    recovered: BTreeMap<String, String>,
    pub(crate) deferred_test_refresh: bool,
    // Sessions whose deferred test-run wait refresh stayed held behind a
    // failed `AllUnreadAfterBoot` recovery while healthy sessions progressed.
    pub(crate) deferred_test_refresh_sessions: BTreeSet<String>,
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

    #[cfg(test)]
    pub(crate) fn insert_recovered_for_test(&mut self, prompt_id: &str, session: &str) {
        self.recovered
            .insert(prompt_id.to_owned(), session.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn insert_rejected_for_test(&mut self, session: &str, prompt_id: &str) {
        self.rejected
            .entry(session.to_owned())
            .or_default()
            .push(prompt_id.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn has_recovered_for_session_for_test(&self, session: &str) -> bool {
        self.recovered.values().any(|s| s == session)
    }

    #[cfg(test)]
    pub(crate) fn has_rejected_for_session_for_test(&self, session: &str) -> bool {
        self.rejected
            .get(session)
            .is_some_and(|ids| !ids.is_empty())
    }

    pub(crate) fn purge_session_ephemeral_boot_entries(&mut self, session_id: &str) -> Vec<String> {
        self.recovered.retain(|_, session| session != session_id);
        self.rejected.remove(session_id);
        let purged_boot_proofs = self
            .pending_boot_rejected_proofs
            .remove(session_id)
            .unwrap_or_default();
        self.boot_withdrawal_proof_retries.remove(session_id);
        self.in_flight_boot_withdrawal_retries.remove(session_id);
        self.deferred_test_refresh_sessions.remove(session_id);
        purged_boot_proofs
    }

    fn alloc_boot_withdrawal_attempt_id(&mut self) -> u64 {
        self.next_boot_withdrawal_attempt_id =
            self.next_boot_withdrawal_attempt_id.wrapping_add(1).max(1);
        self.next_boot_withdrawal_attempt_id
    }

    fn alloc_boot_withdrawal_retry_run_id(&mut self) -> u64 {
        self.next_boot_withdrawal_retry_run_id = self
            .next_boot_withdrawal_retry_run_id
            .wrapping_add(1)
            .max(1);
        self.next_boot_withdrawal_retry_run_id
    }

    /// Registers one shared `Arc<Withdrawal>` proof attempt across the exact
    /// boot-tracked prompt IDs that are still in `pending_boot_rejected_proofs`
    /// for `session_id`. No-ops when none of `prompt_ids` are boot-tracked.
    pub(crate) fn register_boot_withdrawal_proof_retry(
        &mut self,
        session_id: &str,
        prompt_ids: &[String],
        withdrawal: Arc<Withdrawal>,
        needs_commit_before_fence: bool,
        require_human_row: Option<PersistSessionWriteStamp>,
        staged_workflow: bool,
    ) -> Option<u64> {
        let tracked = self.pending_boot_rejected_proofs.get(session_id)?;
        let matching: Vec<String> = prompt_ids
            .iter()
            .filter(|id| tracked.iter().any(|existing| existing == *id))
            .cloned()
            .collect();
        if matching.is_empty() {
            return None;
        }
        let attempt_id = self.alloc_boot_withdrawal_attempt_id();
        let entry_map = self
            .boot_withdrawal_proof_retries
            .entry(session_id.to_owned())
            .or_default();
        for id in matching {
            entry_map.insert(
                id,
                BootWithdrawalProofAttempt {
                    attempt_id,
                    withdrawal: Arc::clone(&withdrawal),
                    needs_commit_before_fence,
                    require_human_row: require_human_row.clone(),
                    staged_workflow,
                },
            );
        }
        Some(attempt_id)
    }

    pub(crate) fn remove_boot_withdrawal_proof_retry_for_id(
        &mut self,
        session_id: &str,
        prompt_id: &str,
    ) {
        let remove_session = self
            .boot_withdrawal_proof_retries
            .get_mut(session_id)
            .is_some_and(|map| {
                map.remove(prompt_id);
                map.is_empty()
            });
        if remove_session {
            self.boot_withdrawal_proof_retries.remove(session_id);
        }
    }

    /// Stages a locked `Withdrawal::clear_workflow` ONLY when it withdrew at
    /// least one currently boot-tracked prompt ID. Preserves a single shared
    /// `Arc<Withdrawal>` across all affected boot IDs in that session so
    /// locked-only callers (the stopped-orchestrator clear helper in
    /// `orchestrators/mod.rs` and the deadlock-stop loop in
    /// `orchestrators/transitions.rs`) are confirmed on retry while
    /// `orchestrators/lifecycle.rs` claims and confirms them immediately after
    /// its single batch commit.
    pub(crate) fn register_pending_workflow_boot_withdrawal(&mut self, withdrawal: Withdrawal) {
        let session_id = withdrawal.session_id.clone();
        let Some(tracked) = self.pending_boot_rejected_proofs.get(&session_id) else {
            return;
        };
        let matching: Vec<String> = withdrawal
            .prompts
            .iter()
            .filter(|id| tracked.iter().any(|existing| existing == *id))
            .cloned()
            .collect();
        if matching.is_empty() {
            return;
        }
        let shared = Arc::new(withdrawal);
        let _ = self.register_boot_withdrawal_proof_retry(
            &session_id,
            &matching,
            shared,
            false,
            None,
            true,
        );
    }

    pub(crate) fn has_rejected_for_session(&self, session: &str) -> bool {
        self.rejected
            .get(session)
            .is_some_and(|ids| !ids.is_empty())
    }

    pub(crate) fn has_pending_boot_rejected_proofs_for_session(&self, session: &str) -> bool {
        self.pending_boot_rejected_proofs
            .get(session)
            .is_some_and(|ids| !ids.is_empty())
    }

    pub(crate) fn remember_loaded_waits(&mut self, record: &SessionRecord) {
        if record.hidden
            || !record.is_local_session()
            || record.wait_prompt_ids.milestones.is_empty()
        {
            return;
        }
        // Restore in original ascending sequence order so host-startup recovery
        // places multiple rejected waits FIFO behind protected stored history,
        // recovered leading mailbox wakes, and any restart-recovery prompt.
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
        rejected.sort_by_key(|(_, d)| d.sequence);
        if !rejected.is_empty() {
            self.rejected
                .entry(record.session.id.clone())
                .or_default()
                .extend(rejected.into_iter().map(|(id, _)| id.clone()));
        }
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
    for child in &children {
        inner.wait_rows.rejected.remove(child);
    }
}

pub(crate) struct BootRejectedWaitRequeueOutcome {
    /// Background-queued `(session_id, new_prompt_id)` pairs that need exact
    /// durability ACK requests from the live persistence worker.
    pub(crate) durability_requests: Vec<(String, String)>,
    /// Sessions whose row-bound commit failed; they were rolled back, their
    /// still-eligible original IDs restored in order, and their
    /// `RejectedWaitPlacement` hold recorded under the same `StateInner` lock.
    pub(crate) failed_sessions: BTreeSet<String>,
    /// Sessions whose row-bound commit returned `PersistDispatch::BackgroundQueued`
    /// and must stay behind their `RejectedWaitPlacement` hold until the exact
    /// proofs for the newly placed waits settle (or are confirmed withdrawn).
    pub(crate) awaiting_proof_sessions: BTreeSet<String>,
}

pub(crate) enum BootRejectedProofRetryOutcome {
    /// All pending boot-placed waits for this session are now proven durable
    /// (or confirmed withdrawn) and the session is ready for release.
    ReadyToRelease,
    /// Retried only the previously failed boot-placed waits via the live
    /// persistence worker; caller must request durability proofs off-lock.
    AwaitingProofs(Vec<String>),
    /// Either proofs are still in flight, a withdrawal barrier is pending or
    /// failed, or the retry commit failed; keep the session held.
    StillPendingOrFailed,
}

pub(crate) enum BootRejectedProofSettlement<'a> {
    Acknowledged,
    Orphaned,
    WithdrawalConfirmed,
    Failed(&'a str),
    Changed,
}

fn settle_synchronous_boot_rejected_wait_locked(
    inner: &mut StateInner,
    index: usize,
    prompt_id: &str,
    expected_nonce: &str,
    expected_content: &serde_json::Value,
) -> bool {
    let record = &mut inner.sessions[index];
    let current = record
        .queued_prompts
        .iter()
        .find(|queued| queued.pending_prompt.id == prompt_id)
        .map(super::queued_prompt_durability::queued_prompt_durability_content);
    if current.as_ref() != Some(expected_content) {
        return false;
    }
    let Some(hold) = record.queued_prompt_durability_holds.get_mut(prompt_id) else {
        return false;
    };
    if hold.nonce != expected_nonce || hold.acknowledged || &hold.content != expected_content {
        return false;
    }
    hold.acknowledged = true;
    hold.failure = None;
    let tagged = hold.wait_key.is_some();
    if tagged {
        record.wait_prompt_ids.touch_projection();
    }
    if let Some(resume) = record
        .prompt_deliveries
        .get_mut(prompt_id)
        .and_then(|d| d.wait_resume.as_mut())
    {
        resume.awaiting_row = false;
        let key = resume.key.clone();
        let _ = take_row_activation(record, prompt_id);
        release_marker(inner, &key, prompt_id);
    }
    true
}

fn boot_rejected_wait_blocked_by_withdrawal(
    inner: &StateInner,
    session_id: &str,
    prompt_id: &str,
) -> bool {
    inner.wait_withdrawal_predecessor_blocked(session_id, prompt_id)
        || inner.prompt_blocked_by_wait_withdrawal(session_id, prompt_id)
}

fn prune_pending_boot_rejected_proofs_locked(inner: &mut StateInner, session_id: &str) {
    let Some(ids) = inner
        .wait_rows
        .pending_boot_rejected_proofs
        .remove(session_id)
    else {
        return;
    };
    let Some(index) = inner.indexed_session(session_id) else {
        for id in &ids {
            inner.try_prune_failed_wait_withdrawal_predecessor_for_boot_proof(session_id, id);
        }
        return;
    };
    let mut kept = Vec::with_capacity(ids.len());
    let mut pruned = Vec::new();
    for id in ids {
        let record = &inner.sessions[index];
        let in_queue = record
            .queued_prompts
            .iter()
            .any(|queued| queued.pending_prompt.id == id);
        if in_queue {
            let still_unacked = record
                .queued_prompt_durability_holds
                .get(&id)
                .is_some_and(|hold| !hold.acknowledged);
            if still_unacked || boot_rejected_wait_blocked_by_withdrawal(inner, session_id, &id) {
                kept.push(id);
            } else {
                pruned.push(id);
            }
        } else {
            // Absence from `queued_prompts` alone (e.g. after Cancel/Stop
            // removal before SQLite confirmation or an Orphaned durability ACK)
            // never proves withdrawal. Keep tracked until an explicit
            // `WithdrawalConfirmed` settlement with no remaining barrier or
            // failure removes it, or the session becomes ineligible and purges.
            kept.push(id);
        }
    }
    if !kept.is_empty() {
        inner
            .wait_rows
            .pending_boot_rejected_proofs
            .insert(session_id.to_owned(), kept);
    }
    for id in &pruned {
        inner
            .wait_rows
            .remove_boot_withdrawal_proof_retry_for_id(session_id, id);
        inner.try_prune_failed_wait_withdrawal_predecessor_for_boot_proof(session_id, id);
    }
    // Also discard any retry entry whose prompt returned to `queued_prompts`
    // (rollback) or is no longer tracked in `pending_boot_rejected_proofs`.
    let active_tracked: BTreeSet<String> = inner
        .wait_rows
        .pending_boot_rejected_proofs
        .get(session_id)
        .map(|ids| ids.iter().cloned().collect())
        .unwrap_or_default();
    let queued_ids: BTreeSet<String> = inner.sessions[index]
        .queued_prompts
        .iter()
        .map(|q| q.pending_prompt.id.clone())
        .collect();
    let remove_retry_session = inner
        .wait_rows
        .boot_withdrawal_proof_retries
        .get_mut(session_id)
        .is_some_and(|map| {
            map.retain(|id, _| active_tracked.contains(id) && !queued_ids.contains(id));
            map.is_empty()
        });
    if remove_retry_session {
        inner
            .wait_rows
            .boot_withdrawal_proof_retries
            .remove(session_id);
    }
}

fn session_is_terminal_child_locked(inner: &StateInner, record: &SessionRecord) -> bool {
    record.session.parent_delegation_id.is_some()
        && inner
            .indexed_delegation_for_child(&record.session.id)
            .is_some_and(|i| {
                let d = &inner.delegations[i];
                record.session.parent_delegation_id.as_ref() == Some(&d.id)
                    && crate::delegations::delegation_is_terminal(d.status)
            })
}

fn boot_rejected_wait_insert_index(inner: &StateInner, index: usize) -> usize {
    let mut insert_at = crate::mailbox_relay::mailbox_fifo_protected_floor(inner, index);
    let record = &inner.sessions[index];
    while insert_at < record.queued_prompts.len()
        && record.queued_prompts[insert_at].has_stored_history()
    {
        insert_at += 1;
    }
    while insert_at < record.queued_prompts.len()
        && crate::mailbox_relay::mailbox_fifo_entry_is_runnable(
            record,
            &record.queued_prompts[insert_at],
        )
    {
        insert_at += 1;
    }
    if let Some(recovery_prompt_id) = record
        .restart_recovery
        .as_ref()
        .and_then(|recovery| recovery.prompt_id.as_deref())
        && record
            .queued_prompts
            .get(insert_at)
            .is_some_and(|queued| queued.pending_prompt.id == recovery_prompt_id)
    {
        insert_at += 1;
    }
    insert_at
}

impl AppState {
    /// Places host-startup recovered rejected wait rows in ascending sequence
    /// order behind protected stored history, recovered leading mailbox wakes,
    /// and any restart-recovery prompt while the boot predecessor barrier is
    /// still active. Uses row-bound `commit_session_locked` and explicitly
    /// separates committed durability requests from row commit failures.
    pub(crate) fn requeue_boot_rejected_wait_rows(&self) -> BootRejectedWaitRequeueOutcome {
        self.requeue_boot_rejected_wait_rows_matching(None)
    }

    pub(crate) fn requeue_boot_rejected_wait_rows_for_session(
        &self,
        session_id: &str,
    ) -> BootRejectedWaitRequeueOutcome {
        self.requeue_boot_rejected_wait_rows_matching(Some(session_id))
    }

    fn requeue_boot_rejected_wait_rows_matching(
        &self,
        only_session: Option<&str>,
    ) -> BootRejectedWaitRequeueOutcome {
        let grouped: Vec<(String, Vec<String>)> = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if inner.wait_rows.rejected.is_empty() {
                return BootRejectedWaitRequeueOutcome {
                    durability_requests: Vec::new(),
                    failed_sessions: BTreeSet::new(),
                    awaiting_proof_sessions: BTreeSet::new(),
                };
            }
            if let Some(target) = only_session {
                let Some(ids) = inner.wait_rows.rejected.remove(target) else {
                    return BootRejectedWaitRequeueOutcome {
                        durability_requests: Vec::new(),
                        failed_sessions: BTreeSet::new(),
                        awaiting_proof_sessions: BTreeSet::new(),
                    };
                };
                if ids.is_empty() {
                    return BootRejectedWaitRequeueOutcome {
                        durability_requests: Vec::new(),
                        failed_sessions: BTreeSet::new(),
                        awaiting_proof_sessions: BTreeSet::new(),
                    };
                }
                vec![(target.to_owned(), ids)]
            } else {
                let mut taken = Vec::new();
                let mut retained = BTreeMap::new();
                for (session, ids) in std::mem::take(&mut inner.wait_rows.rejected) {
                    if ids.is_empty() {
                        continue;
                    }
                    if !inner
                        .boot_mailbox_recovery_failed_sessions
                        .contains_key(&session)
                    {
                        taken.push((session, ids));
                    } else {
                        retained.insert(session, ids);
                    }
                }
                inner.wait_rows.rejected = retained;
                taken
            }
        };

        let mut durability_requests = Vec::new();
        let mut failed_sessions = BTreeSet::new();
        let mut awaiting_proof_sessions = BTreeSet::new();
        for (session_id, prompt_ids) in grouped {
            let commit_failure_log: Option<String> = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some(index) = inner.indexed_session(&session_id) else {
                    continue;
                };
                {
                    let record = &inner.sessions[index];
                    if record.hidden
                        || !record.is_local_session()
                        || session_is_terminal_child_locked(&inner, record)
                    {
                        continue;
                    }
                }
                let mut insert_at = boot_rejected_wait_insert_index(&inner, index);
                let before = inner.sessions[index].clone();
                let mut placed: Vec<(String, String, Option<(String, serde_json::Value)>)> =
                    Vec::new();
                for prompt_id in &prompt_ids {
                    let valid_reason = {
                        let record = &inner.sessions[index];
                        if record
                            .engram
                            .non_requeueable_named_root_receipts
                            .contains(prompt_id)
                        {
                            Err(anyhow::anyhow!(
                                "named-root continuation `{prompt_id}` is one-shot and cannot be re-queued"
                            ))
                        } else if let Some(delivery) = record
                            .prompt_deliveries
                            .get(prompt_id)
                            .filter(|d| d.disposition == Disposition::Rejected)
                        {
                            if delivery.remote_prompt.is_some()
                                || delivery.federation_operation.is_some()
                            {
                                Err(anyhow::anyhow!(
                                    "remote operation `{prompt_id}` retains its original queue identity"
                                ))
                            } else if delivery.wait_resume.is_some() && !retryable_refusal(delivery)
                            {
                                Err(anyhow::anyhow!(
                                    "wait prompt `{prompt_id}` was withdrawn before requeue"
                                ))
                            } else {
                                Ok(())
                            }
                        } else {
                            Err(anyhow::anyhow!(
                                "prompt `{prompt_id}` has no rejected delivery"
                            ))
                        }
                    };
                    if let Err(error) = valid_reason {
                        eprintln!(
                            "wait delivery> cannot recover rejected prompt {prompt_id}: {error:#}"
                        );
                        continue;
                    }
                    let new_prompt_id = inner.next_message_id();
                    let record = inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid");
                    match Self::move_rejected_prompt_at_index(
                        record,
                        prompt_id,
                        &new_prompt_id,
                        Some(insert_at),
                    ) {
                        Ok(()) => {
                            insert_at += 1;
                            let hold_proof = record
                                .queued_prompt_durability_holds
                                .get(&new_prompt_id)
                                .map(|hold| (hold.nonce.clone(), hold.content.clone()));
                            placed.push((prompt_id.clone(), new_prompt_id, hold_proof));
                        }
                        Err(error) => {
                            eprintln!(
                                "wait delivery> cannot recover rejected prompt {prompt_id}: {error:#}"
                            );
                        }
                    }
                }
                if placed.is_empty() {
                    // Empty success: all entries were already withdrawn or
                    // requeued; never retain a boot barrier hold.
                    None
                } else {
                    match self.commit_session_locked_with_dispatch(&mut inner, &session_id) {
                        Err(error) => {
                            // Under the same StateInner lock: roll back the session,
                            // restore only still-eligible original IDs in original
                            // order, and set/keep the per-session RejectedWaitPlacement
                            // hold so the barrier stays closed until placement commits.
                            inner.sessions[index] = before;
                            let mut restored: Vec<String> =
                                placed.into_iter().map(|(old_id, _, _)| old_id).collect();
                            let bucket = inner
                                .wait_rows
                                .rejected
                                .entry(session_id.clone())
                                .or_default();
                            restored.append(bucket);
                            *bucket = restored;

                            let reason = format!("{error:#}");
                            let phase =
                                crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement;
                            let should_log = match inner
                                .boot_mailbox_recovery_failed_sessions
                                .get_mut(&session_id)
                            {
                                Some(existing) => {
                                    let changed =
                                        existing.phase != phase || existing.reason != reason;
                                    existing.phase = phase;
                                    existing.reason = reason.clone();
                                    existing.proof_ready_for_release = false;
                                    changed
                                }
                                None => {
                                    inner.boot_mailbox_recovery_failed_sessions.insert(
                                        session_id.clone(),
                                        crate::turn::BootSessionRecoveryHold {
                                            phase,
                                            reason: reason.clone(),
                                            proof_ready_for_release: false,
                                        },
                                    );
                                    true
                                }
                            };
                            failed_sessions.insert(session_id.clone());
                            should_log.then_some(reason)
                        }
                        Ok((_, PersistDispatch::Synchronous)) => {
                            // Synchronous own-row save already proved this session's
                            // placed rows durable on SQLite. Settle each exact
                            // matching hold under the same lock with full passive ACK
                            // semantics (no send to dead `persist_tx`, no new grant).
                            let mut settled_any = false;
                            for (_, new_prompt_id, hold_proof) in placed {
                                if let Some((nonce, content)) = hold_proof {
                                    settled_any |= settle_synchronous_boot_rejected_wait_locked(
                                        &mut inner,
                                        index,
                                        &new_prompt_id,
                                        &nonce,
                                        &content,
                                    );
                                }
                            }
                            if settled_any {
                                self.publish_state_locked(&inner);
                            }
                            None
                        }
                        Ok((_, PersistDispatch::BackgroundQueued)) => {
                            // Live persistence worker queued the delta asynchronously:
                            // keep this session held behind `RejectedWaitPlacement`
                            // until exact durability proofs for these placed rows
                            // settle (or are confirmed withdrawn).
                            let pending_ids: Vec<String> = placed
                                .into_iter()
                                .filter_map(|(_, new_prompt_id, hold_proof)| {
                                    hold_proof.map(|_| new_prompt_id)
                                })
                                .collect();
                            if !pending_ids.is_empty() {
                                inner
                                    .wait_rows
                                    .pending_boot_rejected_proofs
                                    .entry(session_id.clone())
                                    .or_default()
                                    .extend(pending_ids.iter().cloned());
                                inner.boot_mailbox_recovery_failed_sessions.insert(
                                    session_id.clone(),
                                    crate::turn::BootSessionRecoveryHold {
                                        phase: crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement,
                                        reason: "awaiting durable persistence proof for recovered rejected wait rows".to_owned(),
                                        proof_ready_for_release: false,
                                    },
                                );
                                awaiting_proof_sessions.insert(session_id.clone());
                                for new_prompt_id in pending_ids {
                                    durability_requests.push((session_id.clone(), new_prompt_id));
                                }
                            }
                            None
                        }
                    }
                }
            };
            if let Some(reason) = commit_failure_log {
                eprintln!(
                    "wait delivery> failed persisting recovered rejected prompts for `{session_id}`: {reason}"
                );
            }
        }
        BootRejectedWaitRequeueOutcome {
            durability_requests,
            failed_sessions,
            awaiting_proof_sessions,
        }
    }

    /// Retries persistence & durability proof ONLY for currently failed
    /// boot-placed rejected waits in `pending_boot_rejected_proofs[session_id]`
    /// at their existing IDs and FIFO positions, with a fresh nonce and cleared
    /// failure. Never touches already-acknowledged or still-in-flight waits,
    /// never restores a full snapshot, and never repeats mailbox/restart recovery.
    pub(crate) fn retry_failed_boot_rejected_wait_proofs_for_session(
        &self,
        session_id: &str,
    ) -> BootRejectedProofRetryOutcome {
        let (outcome, failure_log): (BootRejectedProofRetryOutcome, Option<String>) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            prune_pending_boot_rejected_proofs_locked(&mut inner, session_id);
            let Some(pending_ids) = inner
                .wait_rows
                .pending_boot_rejected_proofs
                .get(session_id)
                .cloned()
            else {
                let ready = !inner.wait_rows.has_rejected_for_session(session_id);
                return if ready {
                    BootRejectedProofRetryOutcome::ReadyToRelease
                } else {
                    BootRejectedProofRetryOutcome::StillPendingOrFailed
                };
            };
            let Some(index) = inner.indexed_session(session_id) else {
                inner
                    .wait_rows
                    .pending_boot_rejected_proofs
                    .remove(session_id);
                return BootRejectedProofRetryOutcome::StillPendingOrFailed;
            };

            let mut failed_targets: Vec<(String, serde_json::Value)> = Vec::new();
            {
                let record = &inner.sessions[index];
                for prompt_id in &pending_ids {
                    let Some(queued) = record
                        .queued_prompts
                        .iter()
                        .find(|q| q.pending_prompt.id == *prompt_id)
                    else {
                        continue;
                    };
                    let valid_delivery = record.prompt_deliveries.get(prompt_id).is_some_and(|d| {
                        d.disposition == Disposition::Pending
                            && d.turn_generation.is_none()
                            && d.wait_resume.is_some()
                    });
                    let failed_hold = record
                        .queued_prompt_durability_holds
                        .get(prompt_id)
                        .is_some_and(|hold| !hold.acknowledged && hold.failure.is_some());
                    if valid_delivery && failed_hold {
                        failed_targets.push((
                            prompt_id.clone(),
                            super::queued_prompt_durability::queued_prompt_durability_content(
                                queued,
                            ),
                        ));
                    }
                }
            }

            if failed_targets.is_empty() {
                drop(inner);
                return self.retry_pending_boot_withdrawal_proof_for_session(session_id);
            }

            let mut saved_holds: Vec<(String, String, serde_json::Value, Option<String>)> =
                Vec::with_capacity(failed_targets.len());
            let mut refreshed_holds: Vec<(String, String, serde_json::Value)> =
                Vec::with_capacity(failed_targets.len());
            {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                for (prompt_id, content) in failed_targets {
                    if let Some(hold) = record.queued_prompt_durability_holds.get_mut(&prompt_id) {
                        let old_nonce = hold.nonce.clone();
                        let old_content = hold.content.clone();
                        let old_failure = hold.failure.clone();
                        let new_nonce = uuid::Uuid::new_v4().to_string();
                        hold.nonce = new_nonce.clone();
                        hold.content = content.clone();
                        hold.failure = None;
                        saved_holds.push((prompt_id.clone(), old_nonce, old_content, old_failure));
                        refreshed_holds.push((prompt_id, new_nonce, content));
                    }
                }
            }

            if refreshed_holds.is_empty() {
                return BootRejectedProofRetryOutcome::StillPendingOrFailed;
            }

            match self.commit_session_locked_with_dispatch(&mut inner, session_id) {
                Err(error) => {
                    let record = inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid");
                    for (prompt_id, old_nonce, old_content, old_failure) in saved_holds {
                        if let Some(hold) =
                            record.queued_prompt_durability_holds.get_mut(&prompt_id)
                        {
                            hold.nonce = old_nonce;
                            hold.content = old_content;
                            hold.failure = old_failure;
                        }
                    }
                    let reason = format!("{error:#}");
                    let should_log = match inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(session_id)
                    {
                        Some(existing) => {
                            let changed = existing.reason != reason;
                            existing.reason = reason.clone();
                            existing.proof_ready_for_release = false;
                            changed
                        }
                        None => false,
                    };
                    (
                        BootRejectedProofRetryOutcome::StillPendingOrFailed,
                        should_log.then_some(reason),
                    )
                }
                Ok((_, PersistDispatch::Synchronous)) => {
                    let mut settled_any = false;
                    for (prompt_id, new_nonce, new_content) in refreshed_holds {
                        settled_any |= settle_synchronous_boot_rejected_wait_locked(
                            &mut inner,
                            index,
                            &prompt_id,
                            &new_nonce,
                            &new_content,
                        );
                    }
                    if settled_any {
                        self.publish_state_locked(&inner);
                    }
                    prune_pending_boot_rejected_proofs_locked(&mut inner, session_id);
                    let ready = !inner
                        .wait_rows
                        .has_pending_boot_rejected_proofs_for_session(session_id)
                        && !inner.wait_rows.has_rejected_for_session(session_id);
                    let outcome = if ready {
                        BootRejectedProofRetryOutcome::ReadyToRelease
                    } else {
                        BootRejectedProofRetryOutcome::StillPendingOrFailed
                    };
                    (outcome, None)
                }
                Ok((_, PersistDispatch::BackgroundQueued)) => {
                    if let Some(existing) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(session_id)
                    {
                        existing.proof_ready_for_release = false;
                    }
                    let ids = refreshed_holds.into_iter().map(|(id, _, _)| id).collect();
                    (BootRejectedProofRetryOutcome::AwaitingProofs(ids), None)
                }
            }
        };
        if let Some(reason) = failure_log {
            eprintln!(
                "wait delivery> failed retrying durability proof for boot-recovered waits in `{session_id}`: {reason}"
            );
        }
        outcome
    }

    /// Starts at most ONE non-blocking boot-withdrawal proof attempt group per
    /// session per tick off-lock (`WaitWithdrawal` -> optional `HumanPromptRow`
    /// via `on_resolved` on `persist_settlement_lifetime`). Never waits on a
    /// fence in the shared runtime retry tick or under `StateInner`. Active
    /// attempts holding a pending barrier token always take priority. Re-persists
    /// the current session state only when needed (never re-running Stop/Cancel),
    /// skips re-fencing while an attempt is still within its injected-clock
    /// budget, distinguishes retries after timeout via a fresh `run_id`, and
    /// routes confirmed completion through the single shared in-flight handoff.
    fn retry_pending_boot_withdrawal_proof_for_session(
        &self,
        session_id: &str,
    ) -> BootRejectedProofRetryOutcome {
        let clock = self.engram_budget_clock();
        let now = clock.now();
        let selected = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            prune_pending_boot_rejected_proofs_locked(&mut inner, session_id);
            let Some(index) = inner.indexed_session(session_id) else {
                inner
                    .wait_rows
                    .in_flight_boot_withdrawal_retries
                    .remove(session_id);
                return BootRejectedProofRetryOutcome::StillPendingOrFailed;
            };
            let tracked: BTreeSet<String> = inner
                .wait_rows
                .pending_boot_rejected_proofs
                .get(session_id)
                .map(|ids| ids.iter().cloned().collect())
                .unwrap_or_default();
            if tracked.is_empty() {
                inner
                    .wait_rows
                    .in_flight_boot_withdrawal_retries
                    .remove(session_id);
                return if !inner.wait_rows.has_rejected_for_session(session_id) {
                    BootRejectedProofRetryOutcome::ReadyToRelease
                } else {
                    BootRejectedProofRetryOutcome::StillPendingOrFailed
                };
            }
            if let Some(active) = inner
                .wait_rows
                .in_flight_boot_withdrawal_retries
                .get(session_id)
                .cloned()
            {
                let still_has_eligible_member = active.prompt_ids.iter().any(|id| {
                    tracked.contains(id)
                        && inner
                            .wait_rows
                            .boot_withdrawal_proof_retries
                            .get(session_id)
                            .and_then(|map| map.get(id))
                            .is_some_and(|entry| entry.attempt_id == active.group_attempt_id)
                        && !inner.sessions[index]
                            .queued_prompts
                            .iter()
                            .any(|q| q.pending_prompt.id == *id)
                        && !inner.has_pending_wait_withdrawal_barrier(session_id, id)
                        && !inner.prompt_blocked_by_wait_withdrawal(session_id, id)
                });
                if now < active.deadline && still_has_eligible_member {
                    // One active non-blocking withdrawal retry per session
                    // within its injected-clock budget: never spawn duplicates
                    // or block unrelated sessions on the shared retry tick.
                    return BootRejectedProofRetryOutcome::StillPendingOrFailed;
                }
                inner
                    .wait_rows
                    .in_flight_boot_withdrawal_retries
                    .remove(session_id);
                if active.phase == BootWithdrawalRetryPhase::WaitWithdrawal
                    && now >= active.deadline
                    && let Some(map) = inner
                        .wait_rows
                        .boot_withdrawal_proof_retries
                        .get_mut(session_id)
                {
                    for id in &active.prompt_ids {
                        if let Some(entry) = map.get_mut(id)
                            && entry.attempt_id == active.group_attempt_id
                            && entry.staged_workflow
                        {
                            entry.needs_commit_before_fence = true;
                        }
                    }
                }
            }
            let eligible_attempt_id = inner
                .wait_rows
                .boot_withdrawal_proof_retries
                .get(session_id)
                .and_then(|map| {
                    map.iter()
                        .filter(|(id, _)| {
                            tracked.contains(*id)
                                && !inner.sessions[index]
                                    .queued_prompts
                                    .iter()
                                    .any(|q| q.pending_prompt.id == **id)
                                && !inner.has_pending_wait_withdrawal_barrier(session_id, id)
                                && !inner.prompt_blocked_by_wait_withdrawal(session_id, id)
                        })
                        .map(|(_, attempt)| attempt.attempt_id)
                        .min()
                });
            let Some(attempt_id) = eligible_attempt_id else {
                return BootRejectedProofRetryOutcome::StillPendingOrFailed;
            };
            let (prompt_ids, mut withdrawal, needs_commit, require_human_row) = {
                let map = inner
                    .wait_rows
                    .boot_withdrawal_proof_retries
                    .get(session_id)
                    .expect("eligible retry map exists");
                let mut ids = Vec::new();
                let mut sample: Option<&BootWithdrawalProofAttempt> = None;
                for (id, entry) in map {
                    if entry.attempt_id == attempt_id {
                        ids.push(id.clone());
                        if sample.is_none() {
                            sample = Some(entry);
                        }
                    }
                }
                let sample = sample.expect("eligible attempt entry exists");
                (
                    ids,
                    (*sample.withdrawal).clone(),
                    sample.needs_commit_before_fence,
                    sample.require_human_row.clone(),
                )
            };

            let (withdrawal, final_human_row) = if needs_commit {
                match self.commit_session_locked_with_dispatch(&mut inner, session_id) {
                    Err(_) => {
                        return BootRejectedProofRetryOutcome::StillPendingOrFailed;
                    }
                    Ok((_, PersistDispatch::Synchronous)) => {
                        // Synchronous row-bound save persisted both the session
                        // row and dirty wait metadata in one SQLite transaction.
                        let (settled_ready, claimed_guard) = self
                            .settle_confirmed_boot_withdrawal_retry_locked(
                                &mut inner,
                                session_id,
                                attempt_id,
                                &prompt_ids,
                            );
                        debug_assert!(
                            !claimed_guard,
                            "synchronous boot withdrawal retry runs under the retry tick's in-flight guard"
                        );
                        return if settled_ready {
                            BootRejectedProofRetryOutcome::ReadyToRelease
                        } else {
                            BootRejectedProofRetryOutcome::StillPendingOrFailed
                        };
                    }
                    Ok((_, PersistDispatch::BackgroundQueued)) => {
                        withdrawal.refresh_minimum(&inner.sessions[index]);
                        let updated_human_row = require_human_row
                            .as_ref()
                            .map(|_| PersistSessionWriteStamp::capture(&inner.sessions[index]));
                        let refreshed = Arc::new(withdrawal.clone());
                        if let Some(map) = inner
                            .wait_rows
                            .boot_withdrawal_proof_retries
                            .get_mut(session_id)
                        {
                            for id in &prompt_ids {
                                if let Some(entry) = map.get_mut(id)
                                    && entry.attempt_id == attempt_id
                                {
                                    entry.withdrawal = Arc::clone(&refreshed);
                                    entry.needs_commit_before_fence = false;
                                    entry.staged_workflow = false;
                                    entry.require_human_row = updated_human_row.clone();
                                }
                            }
                        }
                        (withdrawal, updated_human_row)
                    }
                }
            } else {
                (withdrawal, require_human_row)
            };

            let run_id = inner.wait_rows.alloc_boot_withdrawal_retry_run_id();
            let deadline = now + super::QUEUED_PROMPT_DURABILITY_BUDGET;
            // Register in-flight phase under `StateInner` BEFORE dropping the
            // lock or sending the fence so an immediate callback can never
            // race ahead of registration.
            inner.wait_rows.in_flight_boot_withdrawal_retries.insert(
                session_id.to_owned(),
                InFlightBootWithdrawalRetry {
                    run_id,
                    group_attempt_id: attempt_id,
                    prompt_ids,
                    phase: BootWithdrawalRetryPhase::WaitWithdrawal,
                    deadline,
                    require_human_row: final_human_row,
                },
            );
            (run_id, attempt_id, withdrawal, deadline)
        };

        let (run_id, attempt_id, withdrawal, deadline) = selected;
        self.dispatch_boot_withdrawal_retry_fence(
            session_id,
            run_id,
            attempt_id,
            BootWithdrawalRetryPhase::WaitWithdrawal,
            PersistFenceTarget::WaitWithdrawal(Box::new(withdrawal)),
            deadline,
            clock,
        );
        BootRejectedProofRetryOutcome::StillPendingOrFailed
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_boot_withdrawal_retry_fence(
        &self,
        session_id: &str,
        run_id: u64,
        group_attempt_id: u64,
        phase: BootWithdrawalRetryPhase,
        target: PersistFenceTarget,
        deadline: std::time::Instant,
        clock: crate::engram::host_adapter::EngramBudgetClock,
    ) {
        #[cfg(test)]
        if phase == BootWithdrawalRetryPhase::WaitWithdrawal
            && let Some(hook) =
                TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| slot.borrow_mut().take())
            && let Some(err) = hook()
        {
            self.settle_boot_withdrawal_retry_phase(
                session_id,
                run_id,
                group_attempt_id,
                phase,
                Err(PersistFenceError::WriteFailed(err.message)),
            );
            return;
        }
        let (fence, _unwaited) = PersistFence::new_with_clock(target, deadline, clock);
        let state = self.clone();
        let sid = session_id.to_owned();
        #[cfg(test)]
        let durability_result_hook =
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let durability_after_settle_hook =
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| slot.borrow().clone());
        let fence = fence.on_resolved(move |result| {
            let settlement_lifetime = state.persist_settlement_lifetime.clone();
            let log_sid = sid.clone();
            #[cfg(test)]
            let durability_result_hook = durability_result_hook;
            #[cfg(test)]
            let durability_after_settle_hook = durability_after_settle_hook;
            match settlement_lifetime.spawn("boot-withdrawal-proof-retry", move || {
                #[cfg(test)]
                {
                    crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK
                        .with(|slot| *slot.borrow_mut() = durability_result_hook);
                    crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                        .with(|slot| *slot.borrow_mut() = durability_after_settle_hook);
                }
                state.settle_boot_withdrawal_retry_phase(
                    &sid,
                    run_id,
                    group_attempt_id,
                    phase,
                    result,
                );
                #[cfg(test)]
                {
                    crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK
                        .with(|slot| *slot.borrow_mut() = None);
                    crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                        .with(|slot| *slot.borrow_mut() = None);
                }
            }) {
                Ok(true) => {}
                Ok(false) => eprintln!(
                    "wait delivery> suppressed boot withdrawal proof retry settlement for `{log_sid}` during persist shutdown; session stays held"
                ),
                Err(error) => eprintln!(
                    "wait delivery> could not start boot withdrawal proof retry settlement thread for `{log_sid}`; session stays held: {error}"
                ),
            }
        });
        if self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_err()
        {
            // Dropping the unsent fence invoked `on_resolved(WorkerStopped)`
            // when spawning is open; settle synchronously off-lock when
            // spawning has closed or failed (idempotent via `run_id` + `phase`).
            self.settle_boot_withdrawal_retry_phase(
                session_id,
                run_id,
                group_attempt_id,
                phase,
                Err(PersistFenceError::WorkerStopped),
            );
        }
    }

    fn settle_boot_withdrawal_retry_phase(
        &self,
        session_id: &str,
        run_id: u64,
        group_attempt_id: u64,
        phase: BootWithdrawalRetryPhase,
        result: crate::persist::PersistFenceResult,
    ) {
        if self.host_is_shutting_down() {
            return;
        }
        let clock = self.engram_budget_clock();
        enum NextAction {
            Done,
            DispatchHumanRow {
                next_run_id: u64,
                minimum: PersistSessionWriteStamp,
                deadline: std::time::Instant,
            },
            ReleaseNow,
        }
        let mut failure_log: Option<String> = None;
        let next = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if self.host_is_shutting_down() {
                return;
            }
            if !Self::session_eligible_for_boot_rejected_wait_placement_locked(&inner, session_id) {
                Self::purge_ineligible_session_boot_recovery_state_for_session_locked(
                    &mut inner, session_id,
                );
                return;
            }
            let matches_active = inner
                .wait_rows
                .in_flight_boot_withdrawal_retries
                .get(session_id)
                .is_some_and(|active| {
                    active.run_id == run_id
                        && active.group_attempt_id == group_attempt_id
                        && active.phase == phase
                });
            if !matches_active {
                return;
            }
            let active = inner
                .wait_rows
                .in_flight_boot_withdrawal_retries
                .remove(session_id)
                .expect("matched active boot withdrawal retry");
            match result {
                Err(err) => {
                    let require_recommit = matches!(err, PersistFenceError::WorkerStopped);
                    if let Some(map) = inner
                        .wait_rows
                        .boot_withdrawal_proof_retries
                        .get_mut(session_id)
                    {
                        for id in &active.prompt_ids {
                            if let Some(entry) = map.get_mut(id)
                                && entry.attempt_id == group_attempt_id
                                && (require_recommit
                                    || (phase == BootWithdrawalRetryPhase::WaitWithdrawal
                                        && entry.staged_workflow))
                            {
                                // If a locked-only caller's commit had not
                                // reached SQLite yet (or writer stopped), allow
                                // the next tick to commit before fencing again.
                                entry.needs_commit_before_fence = true;
                            }
                        }
                    }
                    let reason = format!("boot withdrawal persistence unconfirmed: {err:?}");
                    if let Some(hold) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(session_id)
                        && hold.phase
                            == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement
                    {
                        let changed = hold.reason != reason;
                        hold.reason = reason.clone();
                        hold.proof_ready_for_release = false;
                        if changed {
                            failure_log = Some(reason);
                        }
                    }
                    NextAction::Done
                }
                Ok(()) => {
                    let Some(index) = inner.indexed_session(session_id) else {
                        Self::purge_ineligible_session_boot_recovery_state_for_session_locked(
                            &mut inner, session_id,
                        );
                        return;
                    };
                    let still_rejected_phase = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get(session_id)
                        .is_some_and(|hold| {
                            hold.phase
                                == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement
                        });
                    if phase == BootWithdrawalRetryPhase::WaitWithdrawal
                        && let Some(min_stamp) = active.require_human_row.clone()
                    {
                        if !still_rejected_phase {
                            // Never settle a two-phase withdrawal proof on the
                            // first ACK alone after the hold phase changed.
                            NextAction::Done
                        } else {
                            let still_eligible_ids: Vec<String> = active
                                .prompt_ids
                                .iter()
                                .filter(|id| {
                                    inner
                                        .wait_rows
                                        .boot_withdrawal_proof_retries
                                        .get(session_id)
                                        .and_then(|map| map.get(*id))
                                        .is_some_and(|entry| entry.attempt_id == group_attempt_id)
                                        && inner
                                            .wait_rows
                                            .pending_boot_rejected_proofs
                                            .get(session_id)
                                            .is_some_and(|ids| {
                                                ids.iter().any(|existing| existing == *id)
                                            })
                                        && !inner.sessions[index]
                                            .queued_prompts
                                            .iter()
                                            .any(|q| q.pending_prompt.id == **id)
                                        && !inner
                                            .has_pending_wait_withdrawal_barrier(session_id, id)
                                        && !inner.prompt_blocked_by_wait_withdrawal(session_id, id)
                                })
                                .cloned()
                                .collect();
                            if !still_eligible_ids.is_empty() {
                                let next_run_id =
                                    inner.wait_rows.alloc_boot_withdrawal_retry_run_id();
                                let next_deadline =
                                    clock.now() + super::HUMAN_PROMPT_PERSISTENCE_BUDGET;
                                inner.wait_rows.in_flight_boot_withdrawal_retries.insert(
                                    session_id.to_owned(),
                                    InFlightBootWithdrawalRetry {
                                        run_id: next_run_id,
                                        group_attempt_id,
                                        prompt_ids: still_eligible_ids,
                                        phase: BootWithdrawalRetryPhase::HumanPromptRow,
                                        deadline: next_deadline,
                                        require_human_row: None,
                                    },
                                );
                                NextAction::DispatchHumanRow {
                                    next_run_id,
                                    minimum: min_stamp,
                                    deadline: next_deadline,
                                }
                            } else {
                                // Revalidate and clean up any non-eligible members
                                // through the existing settle path.
                                let (ready, claimed_guard) = self
                                    .settle_confirmed_boot_withdrawal_retry_locked(
                                        &mut inner,
                                        session_id,
                                        group_attempt_id,
                                        &active.prompt_ids,
                                    );
                                if claimed_guard {
                                    NextAction::ReleaseNow
                                } else if ready
                                    && let Some(hold) = inner
                                        .boot_mailbox_recovery_failed_sessions
                                        .get_mut(session_id)
                                    && hold.phase
                                        == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement
                                {
                                    hold.proof_ready_for_release = true;
                                    if inner.boot_initial_recovery_phase_complete
                                        && inner.boot_queue_predecessors_ready
                                        && !inner
                                            .boot_mailbox_recovery_retry_in_flight
                                            .contains(session_id)
                                    {
                                        inner
                                            .boot_mailbox_recovery_retry_in_flight
                                            .insert(session_id.to_owned());
                                        NextAction::ReleaseNow
                                    } else {
                                        NextAction::Done
                                    }
                                } else {
                                    NextAction::Done
                                }
                            }
                        }
                    } else {
                        let (ready, claimed_guard) = self
                            .settle_confirmed_boot_withdrawal_retry_locked(
                                &mut inner,
                                session_id,
                                group_attempt_id,
                                &active.prompt_ids,
                            );
                        if claimed_guard {
                            NextAction::ReleaseNow
                        } else if ready
                            && let Some(hold) = inner
                                .boot_mailbox_recovery_failed_sessions
                                .get_mut(session_id)
                            && hold.phase
                                == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement
                        {
                            hold.proof_ready_for_release = true;
                            if inner.boot_initial_recovery_phase_complete
                                && inner.boot_queue_predecessors_ready
                                && !inner
                                    .boot_mailbox_recovery_retry_in_flight
                                    .contains(session_id)
                            {
                                inner
                                    .boot_mailbox_recovery_retry_in_flight
                                    .insert(session_id.to_owned());
                                NextAction::ReleaseNow
                            } else {
                                NextAction::Done
                            }
                        } else {
                            NextAction::Done
                        }
                    }
                }
            }
        };
        if let Some(reason) = failure_log {
            eprintln!(
                "wait delivery> boot withdrawal proof retry failed for `{session_id}`: {reason}"
            );
        }
        match next {
            NextAction::Done => {}
            NextAction::DispatchHumanRow {
                next_run_id,
                minimum,
                deadline,
            } => {
                self.dispatch_boot_withdrawal_retry_fence(
                    session_id,
                    next_run_id,
                    group_attempt_id,
                    BootWithdrawalRetryPhase::HumanPromptRow,
                    PersistFenceTarget::HumanPromptRow {
                        session_id: session_id.to_owned(),
                        minimum,
                    },
                    deadline,
                    clock,
                );
            }
            NextAction::ReleaseNow => {
                self.finish_boot_session_recovery_with_in_flight_guard(session_id);
            }
        }
    }

    fn settle_confirmed_boot_withdrawal_retry_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
        attempt_id: u64,
        prompt_ids: &[String],
    ) -> (bool, bool) {
        let Some(index) = inner.indexed_session(session_id) else {
            return (false, false);
        };
        let mut claimed_release_guard = false;
        for id in prompt_ids {
            let matches_attempt = inner
                .wait_rows
                .boot_withdrawal_proof_retries
                .get(session_id)
                .and_then(|map| map.get(id))
                .is_some_and(|entry| entry.attempt_id == attempt_id);
            if !matches_attempt {
                continue;
            }
            let still_tracked = inner
                .wait_rows
                .pending_boot_rejected_proofs
                .get(session_id)
                .is_some_and(|ids| ids.iter().any(|existing| existing == id));
            let in_queue = inner.sessions[index]
                .queued_prompts
                .iter()
                .any(|q| q.pending_prompt.id == *id);
            if !still_tracked || in_queue {
                inner
                    .wait_rows
                    .remove_boot_withdrawal_proof_retry_for_id(session_id, id);
                continue;
            }
            // Active overlapping barrier tokens or predecessor blocks must
            // remain authoritative: never clear foreign locks!
            if inner.has_pending_wait_withdrawal_barrier(session_id, id)
                || inner.prompt_blocked_by_wait_withdrawal(session_id, id)
            {
                continue;
            }
            inner
                .wait_rows
                .remove_boot_withdrawal_proof_retry_for_id(session_id, id);
            inner.clear_failed_wait_withdrawal_predecessor_for_confirmed_boot_proof(session_id, id);
            let (claimed, _) = self.reconcile_boot_rejected_wait_proof_locked(
                inner,
                session_id,
                Some(id),
                BootRejectedProofSettlement::WithdrawalConfirmed,
            );
            claimed_release_guard |= claimed;
        }
        prune_pending_boot_rejected_proofs_locked(inner, session_id);
        let ready = !inner
            .wait_rows
            .has_pending_boot_rejected_proofs_for_session(session_id)
            && !inner.wait_rows.has_rejected_for_session(session_id);
        (ready, claimed_release_guard)
    }

    /// Reconciles one boot-placed rejected-wait durability settlement or
    /// confirmed withdrawal under `StateInner`. Returns `(should_release,
    /// deduped_failure_log)` so the caller performs off-lock logging and runs
    /// the single shared session release path with an in-flight guard.
    pub(crate) fn reconcile_boot_rejected_wait_proof_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
        prompt_id: Option<&str>,
        outcome: BootRejectedProofSettlement<'_>,
    ) -> (bool, Option<String>) {
        let tracked = inner
            .wait_rows
            .pending_boot_rejected_proofs
            .get(session_id)
            .is_some_and(|ids| match (&outcome, prompt_id) {
                (BootRejectedProofSettlement::WithdrawalConfirmed, Some(_)) => !ids.is_empty(),
                (_, Some(id)) => ids.iter().any(|existing| existing == id),
                (_, None) => !ids.is_empty(),
            });
        if !tracked {
            return (false, None);
        }
        match outcome {
            BootRejectedProofSettlement::Failed(reason) => {
                let should_log = match inner
                    .boot_mailbox_recovery_failed_sessions
                    .get_mut(session_id)
                {
                    Some(existing)
                        if existing.phase
                            == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement =>
                    {
                        let changed = existing.reason != reason;
                        existing.reason = reason.to_owned();
                        existing.proof_ready_for_release = false;
                        changed
                    }
                    _ => false,
                };
                (false, should_log.then(|| reason.to_owned()))
            }
            BootRejectedProofSettlement::Changed => {
                if let Some(existing) = inner
                    .boot_mailbox_recovery_failed_sessions
                    .get_mut(session_id)
                    && existing.phase
                        == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement
                {
                    existing.proof_ready_for_release = false;
                }
                (false, None)
            }
            BootRejectedProofSettlement::Orphaned => {
                // An Orphaned durability ACK only shows the prompt left memory;
                // it never confirms a Cancel/Stop withdrawal reached SQLite.
                prune_pending_boot_rejected_proofs_locked(inner, session_id);
                (false, None)
            }
            BootRejectedProofSettlement::Acknowledged
            | BootRejectedProofSettlement::WithdrawalConfirmed => {
                if let Some(id) = prompt_id {
                    let blocked_by_withdrawal =
                        boot_rejected_wait_blocked_by_withdrawal(inner, session_id, id);
                    if !blocked_by_withdrawal {
                        let mut removed = false;
                        if let Some(ids) = inner
                            .wait_rows
                            .pending_boot_rejected_proofs
                            .get_mut(session_id)
                        {
                            let before_len = ids.len();
                            ids.retain(|existing| existing != id);
                            removed = ids.len() != before_len;
                            if ids.is_empty() {
                                inner
                                    .wait_rows
                                    .pending_boot_rejected_proofs
                                    .remove(session_id);
                            }
                        }
                        if removed {
                            inner
                                .wait_rows
                                .remove_boot_withdrawal_proof_retry_for_id(session_id, id);
                            inner.try_prune_failed_wait_withdrawal_predecessor_for_boot_proof(
                                session_id, id,
                            );
                        }
                    }
                }
                prune_pending_boot_rejected_proofs_locked(inner, session_id);
                if inner
                    .wait_rows
                    .has_pending_boot_rejected_proofs_for_session(session_id)
                    || inner.wait_rows.has_rejected_for_session(session_id)
                {
                    return (false, None);
                }
                let is_rejected_phase = inner
                    .boot_mailbox_recovery_failed_sessions
                    .get(session_id)
                    .is_some_and(|hold| {
                        hold.phase == crate::turn::BootSessionRecoveryPhase::RejectedWaitPlacement
                    });
                if !is_rejected_phase {
                    return (false, None);
                }
                let can_release_now = !self.host_is_shutting_down()
                    && inner.boot_initial_recovery_phase_complete
                    && inner.boot_queue_predecessors_ready
                    && !inner
                        .boot_mailbox_recovery_retry_in_flight
                        .contains(session_id);
                if can_release_now {
                    inner
                        .boot_mailbox_recovery_retry_in_flight
                        .insert(session_id.to_owned());
                    if let Some(hold) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(session_id)
                    {
                        hold.proof_ready_for_release = true;
                    }
                    (true, None)
                } else {
                    if let Some(hold) = inner
                        .boot_mailbox_recovery_failed_sessions
                        .get_mut(session_id)
                    {
                        hold.proof_ready_for_release = true;
                    }
                    (false, None)
                }
            }
        }
    }

    /// Called ONLY AFTER withdrawal persistence confirmation succeeds so a
    /// confirmed Cancel or Stop withdrawal of the last pending boot-placed wait
    /// triggers the exact same shared session release path without ever
    /// bypassing a pending or failed withdrawal barrier.
    pub(crate) fn reconcile_boot_rejected_wait_proof_after_withdrawal(
        &self,
        session_id: &str,
        withdrawn_prompt_id: Option<&str>,
    ) {
        let should_release = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            self.reconcile_boot_rejected_wait_proof_locked(
                &mut inner,
                session_id,
                withdrawn_prompt_id,
                BootRejectedProofSettlement::WithdrawalConfirmed,
            )
            .0
        };
        if should_release {
            self.finish_boot_session_recovery_with_in_flight_guard(session_id);
        }
    }

    /// Standalone recovery entry point preserved for unit tests that call
    /// recovery directly without running the full post-listen boot sequence.
    #[cfg(test)]
    pub(crate) fn request_recovered_wait_rows(&self) {
        let rejected = self.requeue_boot_rejected_wait_rows();
        for (session, id) in rejected.durability_requests {
            self.request_queued_prompt_durability(&session, &id);
        }
        self.request_recovered_wait_rows_after_boot_placement();
    }

    /// Requests durability proofs for rebuilt wait rows and runs deferred
    /// test-run wait refresh after boot has already placed rejected waits
    /// behind the per-session barrier. Never re-runs rejected-wait placement
    /// after the barrier has opened.
    pub(crate) fn request_recovered_wait_rows_after_boot_placement(&self) {
        let (rows, refresh_tests) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Partition recovered rows by per-session boot predecessor
            // readiness so sessions whose boot recovery failed keep
            // `reconstructed_for` and recovered markers intact until their
            // retry succeeds, while unaffected sessions proceed normally.
            let mut rows = BTreeMap::new();
            let mut retained_recovered = BTreeMap::new();
            for (id, session) in std::mem::take(&mut inner.wait_rows.recovered) {
                if !inner
                    .boot_mailbox_recovery_failed_sessions
                    .contains_key(&session)
                {
                    rows.insert(id, session);
                } else {
                    retained_recovered.insert(id, session);
                }
            }
            inner.wait_rows.recovered = retained_recovered;

            let refresh_tests = std::mem::take(&mut inner.wait_rows.deferred_test_refresh);
            if refresh_tests {
                let held_sessions: Vec<String> = inner
                    .boot_mailbox_recovery_failed_sessions
                    .keys()
                    .cloned()
                    .collect();
                inner
                    .wait_rows
                    .deferred_test_refresh_sessions
                    .extend(held_sessions);
            }
            (rows, refresh_tests)
        };
        for (id, session) in rows {
            self.request_queued_prompt_durability(&session, &id);
        }
        if refresh_tests {
            self.refresh_test_run_waits_for_boot_recovery();
        }
    }

    /// Requests durability proofs for one session's rebuilt wait rows and runs
    /// its deferred test-run wait refresh after per-session retry has already
    /// placed rejected waits behind the barrier and released it. Never re-runs
    /// rejected-wait placement after the barrier has opened.
    pub(crate) fn request_recovered_wait_rows_for_session_after_boot_placement(
        &self,
        session_id: &str,
    ) {
        let (rows, refresh_tests) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let mut rows = BTreeMap::new();
            let mut retained_recovered = BTreeMap::new();
            for (id, session) in std::mem::take(&mut inner.wait_rows.recovered) {
                if session == session_id {
                    rows.insert(id, session);
                } else {
                    retained_recovered.insert(id, session);
                }
            }
            inner.wait_rows.recovered = retained_recovered;

            let refresh_tests = inner
                .wait_rows
                .deferred_test_refresh_sessions
                .remove(session_id)
                || inner
                    .test_run_waits
                    .iter()
                    .any(|wait| wait.session_id == session_id);
            (rows, refresh_tests)
        };
        for (id, session) in rows {
            self.request_queued_prompt_durability(&session, &id);
        }
        if refresh_tests {
            self.refresh_test_run_waits_for_boot_recovery_session(session_id);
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
pub(crate) fn queued_kind(record: &SessionRecord, id: &str) -> Option<Kind> {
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

    pub(crate) fn clear_workflow(inner: &mut StateInner, index: usize) -> Option<Self> {
        let prompts = withdrawable_prompts(&inner.sessions[index]);
        Self::withdraw(
            inner,
            index,
            BTreeSet::new(),
            prompts,
            "Workflow stopped before dispatch",
        )
    }

    pub(crate) fn refresh_minimum(&mut self, record: &SessionRecord) {
        self.minimum = PersistSessionWriteStamp::capture(record);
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

    pub(crate) fn retire_behind_predecessor_wakes_locked(&self, inner: &mut StateInner) {
        for prompt_id in &self.prompts {
            if inner
                .wait_behind_predecessor_wakes
                .get(prompt_id)
                .is_some_and(|target| target.session_id == self.session_id)
            {
                inner.wait_behind_predecessor_wakes.remove(prompt_id);
            }
            inner.retire_wait_predecessor_dependency(&self.session_id, prompt_id);
        }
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

    /// Captures exact boot-tracked prompt IDs BEFORE `.committed(...)` drops
    /// `self` for `PersistDispatch::Synchronous`, retires predecessor wake
    /// targets, and claims per-ID withdrawal barrier tokens under `StateInner`
    /// whenever off-lock confirmation is required. Shared by idle Stop, active
    /// Stop, and runtime revocation Stop.
    pub(crate) fn finish_committed_stop_locked(
        mut self,
        inner: &mut StateInner,
        index: usize,
        dispatch: PersistDispatch,
    ) -> CommittedStopWaitWithdrawal {
        self.retire_behind_predecessor_wakes_locked(inner);
        let session_id = self.session_id.clone();
        let withdrawn_boot_ids: Vec<String> = inner
            .wait_rows
            .pending_boot_rejected_proofs
            .get(&session_id)
            .map(|tracked| {
                self.prompts
                    .iter()
                    .filter(|id| tracked.iter().any(|existing| existing == *id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        self.minimum = PersistSessionWriteStamp::capture(&inner.sessions[index]);
        let shared_withdrawal = (!withdrawn_boot_ids.is_empty()).then(|| Arc::new(self.clone()));
        let proof = self.committed(&inner.sessions[index], dispatch);
        let barrier_tokens = if proof.is_some() {
            withdrawn_boot_ids
                .iter()
                .map(|id| {
                    let token = inner.claim_pending_wait_withdrawal_barrier(&session_id, id);
                    (id.clone(), token)
                })
                .collect()
        } else {
            Vec::new()
        };
        CommittedStopWaitWithdrawal {
            session_id,
            proof,
            shared_withdrawal,
            withdrawn_boot_ids,
            barrier_tokens,
        }
    }

    /// Records failed withdrawal marks AND retains ONE shared retryable proof
    /// target for any boot-tracked prompts that remain removed from memory
    /// after an active/revocation Stop commit fails.
    pub(crate) fn note_failed_boot_withdrawals_locked(&self, inner: &mut StateInner) {
        let withdrawn_boot_ids: Vec<String> = inner
            .wait_rows
            .pending_boot_rejected_proofs
            .get(&self.session_id)
            .map(|tracked| {
                self.prompts
                    .iter()
                    .filter(|id| tracked.iter().any(|existing| existing == *id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if withdrawn_boot_ids.is_empty() {
            return;
        }
        // Retire ONLY own predecessor dependencies for withdrawn prompts that
        // are actually absent from the live queue after the failed Stop commit,
        // via existing dependency cleanup; never remove other successors'
        // barriers or these prompts' own withdrawal proof obligations.
        let absent_ids: Vec<String> = inner
            .indexed_session(&self.session_id)
            .map(|index| {
                let record = &inner.sessions[index];
                withdrawn_boot_ids
                    .iter()
                    .filter(|id| {
                        !record
                            .queued_prompts
                            .iter()
                            .any(|q| q.pending_prompt.id == **id)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_else(|| withdrawn_boot_ids.clone());
        for id in &absent_ids {
            if inner
                .wait_behind_predecessor_wakes
                .get(id)
                .is_some_and(|target| target.session_id == self.session_id)
            {
                inner.wait_behind_predecessor_wakes.remove(id);
            }
            inner.retire_wait_predecessor_dependency(&self.session_id, id);
        }
        let shared = Arc::new(self.clone());
        let _ = inner.wait_rows.register_boot_withdrawal_proof_retry(
            &self.session_id,
            &withdrawn_boot_ids,
            shared,
            true,
            None,
            false,
        );
        for id in withdrawn_boot_ids {
            inner.note_failed_wait_withdrawal_predecessor(&self.session_id, &id);
        }
    }
}

/// Converts staged Workflow-stop boot withdrawals for `session_ids` after a
/// single batch commit (`commit_locked_with_persist_outcome` or
/// `commit_persisted_delta_locked_with_outcome`) into shared
/// `CommittedStopWaitWithdrawal` handles. On `PersistDispatch::Synchronous`,
/// checks `outcome.require_session_saved(sid)` per member so one rejected row
/// never drops settlement for healthy siblings.
pub(crate) fn finish_committed_workflow_boot_withdrawals_locked(
    inner: &mut StateInner,
    session_ids: &[String],
    outcome: &crate::state::sse_broadcast::PersistDispatchOutcome,
) -> Vec<CommittedStopWaitWithdrawal> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for session_id in session_ids {
        if !seen.insert(session_id.as_str()) {
            continue;
        }
        let Some(index) = inner.indexed_session(session_id) else {
            continue;
        };
        let staged: Vec<(String, BootWithdrawalProofAttempt)> = inner
            .wait_rows
            .boot_withdrawal_proof_retries
            .get_mut(session_id)
            .map(|map| {
                let ids: Vec<String> = map
                    .iter()
                    .filter(|(_, entry)| entry.staged_workflow)
                    .map(|(id, _)| id.clone())
                    .collect();
                ids.into_iter()
                    .filter_map(|id| map.remove(&id).map(|entry| (id, entry)))
                    .collect()
            })
            .unwrap_or_default();
        if inner
            .wait_rows
            .boot_withdrawal_proof_retries
            .get(session_id)
            .is_some_and(BTreeMap::is_empty)
        {
            inner
                .wait_rows
                .boot_withdrawal_proof_retries
                .remove(session_id);
        }
        if staged.is_empty() {
            continue;
        }
        let withdrawn_boot_ids: Vec<String> = staged.iter().map(|(id, _)| id.clone()).collect();
        if matches!(outcome.dispatch, PersistDispatch::Synchronous)
            && outcome.require_session_saved(session_id).is_ok()
        {
            result.push(CommittedStopWaitWithdrawal {
                session_id: session_id.clone(),
                proof: None,
                shared_withdrawal: None,
                withdrawn_boot_ids,
                barrier_tokens: Vec::new(),
            });
            continue;
        }
        let mut seen_attempts = BTreeSet::new();
        let mut combined: Option<Withdrawal> = None;
        for (_, entry) in &staged {
            if !seen_attempts.insert(entry.attempt_id) {
                continue;
            }
            match &mut combined {
                None => combined = Some((*entry.withdrawal).clone()),
                Some(target) => {
                    target
                        .prompts
                        .extend(entry.withdrawal.prompts.iter().cloned());
                    target
                        .pending
                        .extend(entry.withdrawal.pending.iter().cloned());
                }
            }
        }
        let mut combined = combined.expect("non-empty staged withdrawals");
        combined.refresh_minimum(&inner.sessions[index]);
        match outcome.dispatch {
            PersistDispatch::Synchronous => {
                let shared = Arc::new(combined);
                let _ = inner.wait_rows.register_boot_withdrawal_proof_retry(
                    session_id,
                    &withdrawn_boot_ids,
                    shared,
                    true,
                    None,
                    false,
                );
                for id in &withdrawn_boot_ids {
                    inner.note_failed_wait_withdrawal_predecessor(session_id, id);
                }
            }
            PersistDispatch::BackgroundQueued => {
                let shared = Arc::new(combined.clone());
                let barrier_tokens = withdrawn_boot_ids
                    .iter()
                    .map(|id| {
                        let token = inner.claim_pending_wait_withdrawal_barrier(session_id, id);
                        (id.clone(), token)
                    })
                    .collect();
                result.push(CommittedStopWaitWithdrawal {
                    session_id: session_id.clone(),
                    proof: Some(combined),
                    shared_withdrawal: Some(shared),
                    withdrawn_boot_ids,
                    barrier_tokens,
                });
            }
        }
    }
    result
}

/// Marks staged Workflow-stop boot withdrawals failed with
/// `needs_commit_before_fence = true` when the batch commit itself failed so
/// the existing retry tick can persist and confirm them.
pub(crate) fn mark_staged_workflow_boot_withdrawals_failed_locked(
    inner: &mut StateInner,
    session_ids: &[String],
) {
    for session_id in session_ids {
        let affected_ids: Vec<String> = inner
            .wait_rows
            .boot_withdrawal_proof_retries
            .get_mut(session_id)
            .map(|map| {
                let mut ids = Vec::new();
                for (id, entry) in map.iter_mut() {
                    if entry.staged_workflow {
                        entry.staged_workflow = false;
                        entry.needs_commit_before_fence = true;
                        ids.push(id.clone());
                    }
                }
                ids
            })
            .unwrap_or_default();
        for id in affected_ids {
            inner.note_failed_wait_withdrawal_predecessor(session_id, &id);
        }
    }
}

/// Lock-claimed Stop withdrawal state carried off-lock across
/// `confirm_stop_withdrawal`. Preserves exact boot-tracked IDs for both
/// `BackgroundQueued` fences and `Synchronous` own-row saves.
pub(crate) struct CommittedStopWaitWithdrawal {
    session_id: String,
    proof: Option<Withdrawal>,
    shared_withdrawal: Option<Arc<Withdrawal>>,
    withdrawn_boot_ids: Vec<String>,
    barrier_tokens: Vec<(String, u64)>,
}

impl CommittedStopWaitWithdrawal {
    pub(crate) fn has_pending_proof(&self) -> bool {
        self.proof.is_some()
    }

    pub(crate) fn into_guard(self, state: &AppState) -> StopWaitWithdrawalBarrierGuard<'_> {
        StopWaitWithdrawalBarrierGuard {
            state,
            session_id: self.session_id,
            proof: self.proof,
            shared_withdrawal: self.shared_withdrawal,
            withdrawn_boot_ids: self.withdrawn_boot_ids,
            barrier_tokens: self.barrier_tokens,
            confirmed: false,
        }
    }
}

/// Off-lock RAII guard for Stop withdrawal barriers. Never carries Cancel's
/// automatic start grant or drops inherited targets. On error or unwind before
/// confirmation, records each failed withdrawal mark and registers ONE shared
/// retryable proof target BEFORE releasing its barrier tokens so there is zero
/// unblocked window.
pub(crate) struct StopWaitWithdrawalBarrierGuard<'a> {
    state: &'a AppState,
    session_id: String,
    proof: Option<Withdrawal>,
    shared_withdrawal: Option<Arc<Withdrawal>>,
    withdrawn_boot_ids: Vec<String>,
    barrier_tokens: Vec<(String, u64)>,
    confirmed: bool,
}

impl StopWaitWithdrawalBarrierGuard<'_> {
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn take_proof(&mut self) -> Option<Withdrawal> {
        self.proof.take()
    }

    pub(crate) fn confirm_and_reconcile_boot_rejected_wait_proofs(mut self) {
        self.confirmed = true;
        if self.barrier_tokens.is_empty() && self.withdrawn_boot_ids.is_empty() {
            return;
        }
        let should_release = {
            let mut inner = self.state.inner.lock().expect("state mutex poisoned");
            for (id, token) in &self.barrier_tokens {
                inner.release_pending_wait_withdrawal_barrier(&self.session_id, id, *token);
            }
            let mut release = false;
            for id in &self.withdrawn_boot_ids {
                release |= self
                    .state
                    .reconcile_boot_rejected_wait_proof_locked(
                        &mut inner,
                        &self.session_id,
                        Some(id),
                        BootRejectedProofSettlement::WithdrawalConfirmed,
                    )
                    .0;
            }
            release
        };
        if should_release {
            self.state
                .finish_boot_session_recovery_with_in_flight_guard(&self.session_id);
        }
    }
}

impl Drop for StopWaitWithdrawalBarrierGuard<'_> {
    fn drop(&mut self) {
        if self.confirmed || self.barrier_tokens.is_empty() {
            return;
        }
        if let Ok(mut inner) = self.state.inner.lock() {
            if let Some(shared) = self.shared_withdrawal.as_ref() {
                let ids: Vec<String> = self
                    .barrier_tokens
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect();
                let still_removed: Vec<String> = inner
                    .indexed_session(&self.session_id)
                    .map(|idx| {
                        ids.into_iter()
                            .filter(|id| {
                                !inner.sessions[idx]
                                    .queued_prompts
                                    .iter()
                                    .any(|q| q.pending_prompt.id == *id)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !still_removed.is_empty() {
                    let _ = inner.wait_rows.register_boot_withdrawal_proof_retry(
                        &self.session_id,
                        &still_removed,
                        Arc::clone(shared),
                        false,
                        None,
                        false,
                    );
                }
            }
            for (id, token) in &self.barrier_tokens {
                // Record failure BEFORE releasing this barrier token so no
                // concurrent ACK or retry observes an unblocked gap.
                inner.note_failed_wait_withdrawal_predecessor(&self.session_id, id);
                inner.release_pending_wait_withdrawal_barrier(&self.session_id, id, *token);
            }
        }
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
        #[cfg(test)]
        if let Some(hook) = TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| slot.borrow_mut().take())
        {
            if let Some(err) = hook() {
                return Err(err);
            }
        }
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

impl WaitResume {
    pub(super) fn close_row_release(&self) {
        if let Some(release) = self.row_release.upgrade() {
            release.close();
        }
    }
}

pub(crate) fn has_row_activation(record: &SessionRecord, id: &str) -> bool {
    record
        .prompt_deliveries
        .get(id)
        .and_then(|delivery| delivery.wait_resume.as_ref())
        .is_some_and(|wait| wait.row_activation.is_some())
}

/// Returns `false` when `prompt_id` is a native wait whose explicit-wake
/// revocation flag is set or whose live carrier-bound activation no longer has
/// a matching confirmed carrier in `record.queued_prompts` (or whose release
/// handle is already closed). Cold-boot orphan recovery must never treat such
/// a revoked wait as authority to start a leading dormant mailbox wake.
pub(crate) fn native_wait_allows_orphan_workflow_recovery(
    record: &SessionRecord,
    prompt_id: &str,
) -> bool {
    let Some(wait) = record
        .prompt_deliveries
        .get(prompt_id)
        .and_then(|delivery| delivery.wait_resume.as_ref())
    else {
        return true;
    };
    if wait.requires_explicit_wake {
        return false;
    }
    if wait
        .row_release
        .upgrade()
        .is_some_and(|release| !release.open())
    {
        return false;
    }
    let live_grant = wait
        .attempt_activation
        .as_deref()
        .or_else(|| wait.row_activation.as_deref().map(|(_, grant)| grant));
    if let Some(grant) = live_grant
        && !grant.required_carriers.is_empty()
        && !record.queued_prompts.iter().any(|row| {
            grant
                .required_carriers
                .get(&row.pending_prompt.id)
                .is_some_and(|intent| *intent == super::receipted_prompt_intent(row))
        })
    {
        return false;
    }
    true
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DedicatedResetAttemptPosition {
    DirectHead,
    /// Displaced receipted wait promoted to FIFO head solely because its
    /// leading mailbox wake was deleted during dedicated reset cleanup.
    /// Excludes `requires_explicit_wake` and `receipt_resume` without loosening
    /// ordinary `DirectHead`.
    DirectHeadAfterMailRemoval,
    DisplacedByMailbox,
}

/// Locally transfers `attempt_activation.stop_generation` onto `generation`
/// ONLY within a proven completed Windows `DedicatedReset` after verifying the
/// exact open attempt release, origin, row & write-ahead nonces, durability
/// ACK, grant, FIFO position (direct head OR displaced solely by non-held
/// mailbox wakes), intent, epochs, confirmed carriers, and pre-retirement
/// runtime configuration. Returns `Some(previous_stop_generation)` when mutated
/// so the caller can roll back cleanly on any subsequent validation failure.
#[cfg(any(windows, test))]
pub(crate) fn transfer_dedicated_reset_attempt_activation(
    record: &mut SessionRecord,
    owner: &QueuedTurnOwner,
    generation: u64,
    position: DedicatedResetAttemptPosition,
) -> Option<u64> {
    let release = owner.wait_release.as_ref()?;
    if !release.open()
        || owner.stop_generation.wrapping_add(1).max(1) != generation
        || record.runtime_stop_generation != generation
        || record.runtime_stop_in_progress
        || record.orchestrator_auto_dispatch_blocked
        || record.active_turn_generation != owner.active_turn_generation
        || owner
            .operator_stop_generation
            .is_some_and(|expected| record.operator_stop_generation != expected)
        || record.auto_dispatch_pause_epoch != owner.pause_epoch
        || owner
            .required_status
            .is_some_and(|status| record.session.status != status)
        || owner
            .expected_runtime_config
            .as_ref()
            .is_some_and(|expected| {
                *expected
                    != crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(record)
            })
    {
        return None;
    }
    let head_pos = ordinary_queue_position(record)?;
    match position {
        DedicatedResetAttemptPosition::DirectHead => {
            let head = record.queued_prompts.get(head_pos)?;
            if head.pending_prompt.id != owner.prompt_id
                || head.promoted_message_index != owner.promoted_message_index
                || super::receipted_prompt_intent(head) != owner.intent
            {
                return None;
            }
        }
        DedicatedResetAttemptPosition::DirectHeadAfterMailRemoval => {
            if owner.receipt_resume.is_some() {
                return None;
            }
            let head = record.queued_prompts.get(head_pos)?;
            if head.pending_prompt.id != owner.prompt_id
                || head.promoted_message_index != owner.promoted_message_index
                || super::receipted_prompt_intent(head) != owner.intent
            {
                return None;
            }
        }
        DedicatedResetAttemptPosition::DisplacedByMailbox => {
            if owner.receipt_resume.is_some() {
                return None;
            }
            let carrier_pos = record.queued_prompts.iter().position(|queued| {
                queued.pending_prompt.id == owner.prompt_id
                    && queued.promoted_message_index == owner.promoted_message_index
                    && super::receipted_prompt_intent(queued) == owner.intent
                    && super::ordinary_queue_entry_is_runnable(record, queued)
            })?;
            if carrier_pos <= head_pos {
                return None;
            }
            if !record
                .queued_prompts
                .iter()
                .skip(head_pos)
                .take(carrier_pos - head_pos)
                .filter(|queued| super::ordinary_queue_entry_is_runnable(record, queued))
                .all(|queued| {
                    queued.source.is_mailbox()
                        && !super::queued_prompt_held_for_durability(record, queued)
                })
            {
                return None;
            }
        }
    }
    let delivery = record.prompt_deliveries.get(&owner.prompt_id)?;
    let wait = delivery.wait_resume.as_ref()?;
    if matches!(
        position,
        DedicatedResetAttemptPosition::DisplacedByMailbox
            | DedicatedResetAttemptPosition::DirectHeadAfterMailRemoval
    ) && wait.requires_explicit_wake
    {
        return None;
    }
    let origin = &release.origin;
    let current = match delivery.disposition {
        Disposition::Pending => delivery.write_ahead == origin.pending_nonce,
        Disposition::HandingOff => delivery.write_ahead_acknowledged,
        _ => false,
    };
    let live = wait.attempt_activation.as_deref()?;
    let row_ok = record
        .queued_prompt_durability_holds
        .get(&owner.prompt_id)
        .is_some_and(|row| {
            row.acknowledged
                && row.failure.is_none()
                && row.nonce == origin.row_nonce
                && row.wait_key.as_ref() == Some(&wait.key)
        });
    let carriers_ok = live.required_carriers.is_empty()
        || record.queued_prompts.iter().any(|row| {
            live.required_carriers
                .get(&row.pending_prompt.id)
                .is_some_and(|intent| *intent == super::receipted_prompt_intent(row))
        });
    if !current
        || !row_ok
        || !carriers_ok
        || delivery.turn_generation.is_some()
        || wait.stop_generation != generation
        || wait.attempt_origin.as_deref() != Some(origin)
        || owner.write_ahead.as_deref() != Some(delivery.write_ahead.as_str())
        || live.stop_generation != owner.stop_generation
        || live.prompt_id != owner.prompt_id
        || live.intent != owner.intent
        || live.write_ahead != owner.write_ahead
        || live.promoted_message_index != owner.promoted_message_index
        || live.active_turn_generation != owner.active_turn_generation
        || live.operator_stop_generation != owner.operator_stop_generation
        || live.pause_epoch != owner.pause_epoch
        || live.required_carriers.is_empty() != owner.required_carriers.is_empty()
        || !super::selection::restored_wait_allows_dispatch(record, &owner.prompt_id)
    {
        return None;
    }
    let previous = live.stop_generation;
    record
        .prompt_deliveries
        .get_mut(&owner.prompt_id)
        .and_then(|d| d.wait_resume.as_mut())
        .and_then(|w| w.attempt_activation.as_mut())
        .expect("verified live attempt_activation")
        .stop_generation = generation;
    Some(previous)
}

#[cfg(any(windows, test))]
pub(crate) fn restore_dedicated_reset_attempt_activation(
    record: &mut SessionRecord,
    prompt_id: &str,
    previous_stop_generation: u64,
) {
    if let Some(live) = record
        .prompt_deliveries
        .get_mut(prompt_id)
        .and_then(|d| d.wait_resume.as_mut())
        .and_then(|w| w.attempt_activation.as_mut())
    {
        live.stop_generation = previous_stop_generation;
    }
}

#[cfg(test)]
pub(crate) fn test_wait_attempt_state(
    record: &SessionRecord,
    prompt_id: &str,
) -> Option<(Option<(usize, bool)>, Vec<String>, u64, bool)> {
    let wait = record
        .prompt_deliveries
        .get(prompt_id)?
        .wait_resume
        .as_ref()?;
    let release = wait
        .row_release
        .upgrade()
        .map(|release| (std::sync::Arc::as_ptr(&release) as usize, release.open()));
    let live = wait.attempt_activation.as_deref()?;
    let mut carriers: Vec<String> = live.required_carriers.keys().cloned().collect();
    carriers.sort();
    Some((
        release,
        carriers,
        live.stop_generation,
        wait.requires_explicit_wake,
    ))
}

/// Returns `true` only when `id` has a live, proven-unsent native wait-resume
/// `HandingOff` write-ahead attempt with matching owner, receipt, durability
/// row nonce, epochs, and intent. Never treats an already-sent or ambiguous
/// `HandingOff` receipt as a live predecessor.
pub(crate) fn has_live_unsent_attempt_activation(record: &SessionRecord, id: &str) -> bool {
    let Some(delivery) = record.prompt_deliveries.get(id) else {
        return false;
    };
    let Some(wait) = delivery.wait_resume.as_ref() else {
        return false;
    };
    let Some(grant) = wait.attempt_activation.as_deref() else {
        return false;
    };
    let Some(origin) = wait.attempt_origin.as_deref() else {
        return false;
    };
    let Some(queued) = record
        .queued_prompts
        .iter()
        .find(|q| q.pending_prompt.id == id)
    else {
        return false;
    };
    delivery.disposition == Disposition::HandingOff
        && delivery.turn_generation.is_none()
        && delivery.federation_operation.is_none()
        && !delivery.federation_handoff_started
        && delivery.runtime_write == super::prompt_delivery::PromptRuntimeWrite::Untracked
        && wait.stop_generation == record.runtime_stop_generation
        && grant.prompt_id == id
        && grant.intent == super::receipted_prompt_intent(queued)
        && grant.write_ahead.as_deref() == Some(delivery.write_ahead.as_str())
        && grant.matches(record)
        && super::selection::restored_wait_allows_dispatch(record, id)
        && record
            .queued_prompt_durability_holds
            .get(id)
            .is_some_and(|hold| {
                hold.acknowledged
                    && hold.failure.is_none()
                    && hold.nonce == origin.row_nonce
                    && hold.wait_key.as_ref() == Some(&wait.key)
                    && hold.content == super::queued_prompt_durability_content(queued)
            })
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
