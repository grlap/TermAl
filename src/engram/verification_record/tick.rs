// The producer's pass over the registered, bound runs and the budget the
// tick gives it. Does not own the tick thread (tick_thread.rs) or the
// cursor the passes go on from (cursor.rs). New file, split from
// engram_verification_record.rs.

use crate::engram::host_adapter::ENGRAM_MIN_CALL_TIMEOUT;
use crate::engram::verification_record::cursor::{
    ENGRAM_VERIFICATION_RECORD_MAX_BACKOFF_RETRIES_PER_TICK,
    ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK,
    ENGRAM_VERIFICATION_RECORD_RESERVED_DUE_RETRY_SLOTS, EngramVerificationRecordCursor,
    VerificationIndexedDiskSignal,
};
use crate::engram::verification_record::prepare::{
    engram_verification_record_registration_bound, engram_verification_record_retire_legacy,
};
use crate::engram::verification_record::progress::{
    EngramVerificationRecordPending, EngramVerificationRecordPrepared,
    EngramVerificationRecordSettlement, EngramVerificationRecordStep, TestRunVerificationAck,
};
use crate::engram::verification_record::unclassified::unclassified_verification_detail;
use crate::state::{AppState, StateInner};
use crate::test_run::{TestRunRegistration, TestRunState};
use std::collections::HashSet;
use std::time::Duration;

#[cfg(test)]
thread_local! {
    static TEST_VERIFICATION_REGISTRATION_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static TEST_VERIFICATION_REGISTRATION_CLONES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static TEST_VERIFICATION_DISK_PROBES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(super) fn count_verification_registration_visit() {
    #[cfg(test)]
    TEST_VERIFICATION_REGISTRATION_VISITS.with(|count| count.set(count.get() + 1));
}

pub(super) fn count_verification_registration_clone() {
    #[cfg(test)]
    TEST_VERIFICATION_REGISTRATION_CLONES.with(|count| count.set(count.get() + 1));
}

pub(super) fn count_verification_disk_probe() {
    #[cfg(test)]
    TEST_VERIFICATION_DISK_PROBES.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
pub(crate) fn reset_engram_verification_tick_counters() {
    TEST_VERIFICATION_REGISTRATION_VISITS.with(|count| count.set(0));
    TEST_VERIFICATION_REGISTRATION_CLONES.with(|count| count.set(0));
    TEST_VERIFICATION_DISK_PROBES.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn engram_verification_tick_counters() -> (usize, usize, usize) {
    let visits = TEST_VERIFICATION_REGISTRATION_VISITS.with(std::cell::Cell::get);
    let clones = TEST_VERIFICATION_REGISTRATION_CLONES.with(std::cell::Cell::get);
    let probes = TEST_VERIFICATION_DISK_PROBES.with(std::cell::Cell::get);
    (visits, clones, probes)
}

/// Whether a registration can still need producer tick work (sending, settling,
/// binding retry, or in-process local-refusal presentation).
pub(crate) fn engram_verification_record_tick_eligible(registration: &TestRunRegistration) -> bool {
    engram_verification_record_registration_bound(registration)
        && !matches!(
            registration.verification_record,
            Some(
                TestRunVerificationAck::Settled { .. }
                    | TestRunVerificationAck::Unassociated { .. }
                    | TestRunVerificationAck::Rejected { .. }
            )
        )
}

/// Stored as the final receipt reason. This run has no launcher mirror to repair.
pub(crate) const ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING: &str =
    "run directory missing before local verification settlement";

/// The budget the tick thread (tick_thread.rs) calls each pass over the
/// registered runs with. It is a cutoff for starting work, not a bound on
/// the pass: `engram_verification_records_tick_within` says what it stops
/// and what can outlast it.
pub(crate) const ENGRAM_VERIFICATION_RECORD_TICK_BUDGET: Duration = ENGRAM_MIN_CALL_TIMEOUT;

fn verification_indexed_disk_signal(
    inner: &StateInner,
    registration: &TestRunRegistration,
) -> VerificationIndexedDiskSignal {
    let matching = inner
        .test_runs
        .entries
        .with_run_id(&registration.run_id)
        .find(|entry| {
            if let (Some(reg_loc), Some(disk_loc)) = (
                registration.locator_identity.as_deref(),
                entry.disk.locator_identity.as_deref(),
            ) {
                reg_loc == disk_loc
            } else if let Some(disk_req) = entry.disk.request_identity.as_deref() {
                disk_req == registration.request_identity
            } else {
                entry.summary.run_dir == registration.run_directory
            }
        });
    matching.map(|entry| {
        (
            entry.summary.state,
            entry.disk.request_stamp,
            entry.disk.results_stamp,
        )
    })
}

fn verification_has_actionable_signal(
    registration: &TestRunRegistration,
    indexed_disk: VerificationIndexedDiskSignal,
    wait_follow_up_after: Option<u64>,
) -> bool {
    registration.declared_terminal.is_some()
        || registration.verification_record.is_some()
        || wait_follow_up_after.is_some()
        || matches!(
            indexed_disk,
            Some((TestRunState::Passed | TestRunState::Failed, _, _))
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerificationTickBucket {
    ActionableFresh,
    ColdNoSignal,
    DueRetry,
}

/// Retains at most `limit` items in ascending round-robin order starting
/// strictly after `after` (wrapping to the beginning of the sorted sequence)
/// during a single pass over `pending_verification_runs()` (`BTreeSet` order),
/// avoiding O(N) temporary allocations or sorting under `StateInner`.
struct BoundedRoundRobin<T> {
    limit: usize,
    tail: Vec<T>,
    head: Vec<T>,
}

impl<T> BoundedRoundRobin<T> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            tail: Vec::with_capacity(limit),
            head: Vec::with_capacity(limit),
        }
    }

    fn push(&mut self, after: Option<&str>, run_id: &str, item: T) {
        if self.limit == 0 {
            return;
        }
        if after.is_none_or(|last| run_id > last) {
            if self.tail.len() < self.limit {
                self.tail.push(item);
            }
        } else if self.head.len() < self.limit {
            self.head.push(item);
        }
    }

    fn finish(mut self) -> Vec<T> {
        let remaining = self.limit.saturating_sub(self.tail.len());
        self.tail.extend(self.head.into_iter().take(remaining));
        self.tail
    }
}

impl AppState {
    /// One pass over the registered, bound runs, given
    /// `ENGRAM_VERIFICATION_RECORD_TICK_BUDGET`; tests call it directly.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn engram_verification_records_tick(&self) {
        self.engram_verification_records_tick_within(
            ENGRAM_VERIFICATION_RECORD_TICK_BUDGET,
            &|| false,
        );
    }

    /// One pass over the registered, bound runs: each that emits is
    /// prepared off the lock, routed to its initiating session's bound
    /// connection and sent off the lock; a held receipt is settled with no
    /// send. `budget` is a cutoff for starting work, not a bound on the
    /// pass. Once it is spent, or `stopping` (the host's shutdown) says so,
    /// the pass starts no look at a further run and, after the runs, starts no
    /// repair of a further state-file copy (returning early before reading
    /// repair candidates once the deadline has passed or the unmirrored set is
    /// empty). No Engram call is started with
    /// nothing left of `budget`; one that is started asks for no more than
    /// what is left as its timeout, and the adapter raises that to at least
    /// its minimum operation window (`engram_operation_timeout`), so the
    /// call can outlast `budget`. A forward durability wait is given the
    /// pass's deadline. A proved unsent binding resend has its own bounded
    /// rollback confirmation, with a deadline of its own (binding_retry.rs).
    /// Starts from a fresh cursor, so no backoff carries over; only tests
    /// use it, directly or through `engram_verification_records_tick`.
    /// Returns how many runs it looked at.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn engram_verification_records_tick_within(
        &self,
        budget: Duration,
        stopping: &dyn Fn() -> bool,
    ) -> usize {
        self.engram_verification_records_tick_from(
            budget,
            stopping,
            &mut EngramVerificationRecordCursor::default(),
        )
    }

    /// `engram_verification_records_tick_within`, advancing separate round-robin
    /// cursors in `cursor` for actionable fresh runs (`last`), bounded cold
    /// no-signal runs (`last_cold`), and bounded due historical backoff retries
    /// (`last_backoff_retry`). Fresh actionable runs stay reachable under the
    /// pass deadline without consuming the `ColdNoSignal`/`DueRetry` unsettled
    /// probe cap (`ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK`),
    /// while due retries stay capped per pass at
    /// `ENGRAM_VERIFICATION_RECORD_MAX_BACKOFF_RETRIES_PER_TICK` with a reserved
    /// probe slot when both cold no-signal and due retries are present, and one
    /// owed due retry admitted first on the next pass if a pass with due retries
    /// exits before looking at any of them. A run whose look left it pending,
    /// waiting, not eligible, or with its receipt unsettled waits out its
    /// backoff in `cursor` before the next look, unless its acknowledgment,
    /// declared terminal outcome, indexed disk state, or wait follow-up mark
    /// changes first. Driven by a thread of its own (`tick_thread.rs`), which
    /// keeps `cursor` across its passes.
    pub(crate) fn engram_verification_records_tick_from(
        &self,
        budget: Duration,
        stopping: &dyn Fn() -> bool,
        cursor: &mut EngramVerificationRecordCursor,
    ) -> usize {
        let clock = self.engram_budget_clock();
        let now = clock.now();
        let deadline = now + budget;
        // Producer outcomes are finished. Local refusals also retain bounded
        // presentation repair work until this process has completed it.
        let deadline_reached = now >= deadline;
        // Only indexed bound/non-final registrations are visited under the
        // lock, so historical Settled/Unassociated/Rejected/unbound rows add
        // zero per-tick visits.
        let (actionable_runs, cold_runs, mut due_retries, cold_limit, active_ids): (
            Vec<(
                TestRunRegistration,
                VerificationIndexedDiskSignal,
                Option<u64>,
            )>,
            Vec<(
                TestRunRegistration,
                VerificationIndexedDiskSignal,
                Option<u64>,
            )>,
            Vec<(
                TestRunRegistration,
                VerificationIndexedDiskSignal,
                Option<u64>,
            )>,
            usize,
            Option<HashSet<String>>,
        ) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !inner
                .test_run_registrations
                .index()
                .has_pending_verification_runs()
            {
                (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK,
                    None,
                )
            } else {
                let mut actionable_candidates = Vec::new();
                let mut cold_selector = BoundedRoundRobin::new(
                    ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK,
                );
                let mut due_retry_selector =
                    BoundedRoundRobin::new(ENGRAM_VERIFICATION_RECORD_MAX_BACKOFF_RETRIES_PER_TICK);
                let mut active = HashSet::new();
                for key in inner
                    .test_run_registrations
                    .index()
                    .pending_verification_runs()
                {
                    count_verification_registration_visit();
                    let Some(registration) = inner.test_run_registrations.get(key) else {
                        continue;
                    };
                    if !inner.test_runs.registered.contains(&registration.run_id)
                        || !engram_verification_record_tick_eligible(registration)
                    {
                        continue;
                    }
                    active.insert(registration.run_id.clone());
                    if deadline_reached || cursor.is_finished_local_refusal(registration) {
                        continue;
                    }
                    let indexed_disk = verification_indexed_disk_signal(&inner, registration);
                    let wait_follow_up_after = inner
                        .test_run_record_wait_follow_up_after
                        .get(&registration.run_id)
                        .copied();
                    // A run in its backoff is neither cloned, read nor routed.
                    if cursor.waits(registration, indexed_disk, wait_follow_up_after, now) {
                        continue;
                    }
                    let candidate = (
                        registration.run_id.as_str(),
                        indexed_disk,
                        wait_follow_up_after,
                    );
                    if cursor.backoff.contains_key(&registration.run_id) {
                        due_retry_selector.push(
                            cursor.last_backoff_retry.as_deref(),
                            registration.run_id.as_str(),
                            candidate,
                        );
                    } else if verification_has_actionable_signal(
                        registration,
                        indexed_disk,
                        wait_follow_up_after,
                    ) {
                        actionable_candidates.push(candidate);
                    } else {
                        cold_selector.push(
                            cursor.last_cold.as_deref(),
                            registration.run_id.as_str(),
                            candidate,
                        );
                    }
                }
                let due_retry_candidates = due_retry_selector.finish();
                let cold_limit = if due_retry_candidates.is_empty() {
                    ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK
                } else {
                    ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK
                        .saturating_sub(ENGRAM_VERIFICATION_RECORD_RESERVED_DUE_RETRY_SLOTS)
                };
                let mut cold_candidates = cold_selector.finish();
                cold_candidates.truncate(cold_limit);
                let actionable_candidates = EngramVerificationRecordCursor::order_after(
                    cursor.last.as_deref(),
                    actionable_candidates,
                    |(run_id, _, _)| run_id,
                );
                let clone_selected =
                    |candidates: Vec<(&str, VerificationIndexedDiskSignal, Option<u64>)>| {
                        let mut cloned = Vec::with_capacity(candidates.len());
                        for (run_id, indexed_disk, wait_follow_up_after) in candidates {
                            if let Some(registration) = inner.test_run_registrations.get(run_id) {
                                count_verification_registration_clone();
                                cloned.push((
                                    registration.clone(),
                                    indexed_disk,
                                    wait_follow_up_after,
                                ));
                            }
                        }
                        cloned
                    };
                (
                    clone_selected(actionable_candidates),
                    clone_selected(cold_candidates),
                    clone_selected(due_retry_candidates),
                    cold_limit,
                    Some(active),
                )
            }
        };
        match active_ids {
            Some(active) => cursor.retain_ids(&active),
            None => cursor.clear_pending(),
        }
        let had_due_retries = !due_retries.is_empty();
        // When a prior pass skipped all due retries (e.g., fresh work spent the
        // pass deadline or unsettled probe budget), admit one due retry first so
        // overdue historical recovery cannot starve under continuous fresh work.
        let owed_retry = if cursor.due_retry_owed && had_due_retries {
            Some(due_retries.remove(0))
        } else {
            None
        };
        let ordered_runs = owed_retry
            .into_iter()
            .map(|entry| (entry, VerificationTickBucket::DueRetry))
            .chain(
                actionable_runs
                    .into_iter()
                    .map(|entry| (entry, VerificationTickBucket::ActionableFresh)),
            )
            .chain(
                cold_runs
                    .into_iter()
                    .map(|entry| (entry, VerificationTickBucket::ColdNoSignal)),
            )
            .chain(
                due_retries
                    .into_iter()
                    .map(|entry| (entry, VerificationTickBucket::DueRetry)),
            );
        let mut looked = 0;
        let mut due_retries_looked = 0;
        let mut unsettled_looks = 0;
        for ((registration, indexed_disk, wait_follow_up_after), bucket) in ordered_runs {
            if stopping() || clock.now() >= deadline {
                break;
            }
            match bucket {
                VerificationTickBucket::ActionableFresh => {}
                VerificationTickBucket::ColdNoSignal => {
                    if unsettled_looks >= cold_limit {
                        continue;
                    }
                }
                VerificationTickBucket::DueRetry => {
                    if unsettled_looks >= ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK {
                        continue;
                    }
                }
            }
            if cursor.is_finished_local_refusal(&registration) {
                continue;
            }
            // A run in its backoff is neither read nor routed.
            if cursor.waits(
                &registration,
                indexed_disk,
                wait_follow_up_after,
                clock.now(),
            ) {
                continue;
            }
            looked += 1;
            match bucket {
                VerificationTickBucket::ActionableFresh => {
                    cursor.last = Some(registration.run_id.clone());
                }
                VerificationTickBucket::ColdNoSignal => {
                    cursor.last_cold = Some(registration.run_id.clone());
                }
                VerificationTickBucket::DueRetry => {
                    due_retries_looked += 1;
                    cursor.last_backoff_retry = Some(registration.run_id.clone());
                }
            }
            let settled = |settlement: EngramVerificationRecordSettlement| {
                settlement == EngramVerificationRecordSettlement::Settled
            };
            let mut attempted = registration.clone();
            let done = if matches!(
                registration.verification_record,
                Some(TestRunVerificationAck::LocalUnclassified { .. })
            ) {
                cursor.repair_local_refusal(self, &registration)
            } else {
                match self.prepare_engram_verification_record(&registration) {
                    EngramVerificationRecordPrepared::Ready(frozen) => {
                        let step = if let Some(retired) =
                            engram_verification_record_retire_legacy(&frozen)
                        {
                            retired
                        } else {
                            self.send_engram_verification_record_until(
                                &registration,
                                frozen,
                                deadline,
                            )
                        };
                        self.note_engram_verification_record_step(&registration, &step);
                        if matches!(step, EngramVerificationRecordStep::BindingDeferred { .. })
                            || matches!(
                                registration.verification_record,
                                Some(TestRunVerificationAck::BindingRetry { .. })
                            )
                        {
                            let inner = self.inner.lock().expect("state mutex poisoned");
                            if let Some(current) =
                                inner.test_run_registrations.get(&registration.run_id)
                            {
                                attempted.verification_record = current.verification_record.clone();
                            }
                        }
                        match step {
                            EngramVerificationRecordStep::Received { body, receipt } => {
                                settled(self.complete_engram_verification_record_until(
                                    &registration,
                                    &body,
                                    &receipt,
                                    deadline,
                                ))
                            }
                            EngramVerificationRecordStep::Rejected(_)
                            | EngramVerificationRecordStep::ProducerRejected { .. } => true,
                            EngramVerificationRecordStep::BindingDeferred { .. }
                            | EngramVerificationRecordStep::Pending(_) => false,
                        }
                    }
                    EngramVerificationRecordPrepared::ReceiptHeld { frozen, receipt } => {
                        settled(self.complete_engram_verification_record_until(
                            &registration,
                            &frozen.body,
                            &receipt,
                            deadline,
                        ))
                    }
                    EngramVerificationRecordPrepared::MissingRunDirectory {
                        receipt,
                        body_digest,
                    } => {
                        let mut inner = self.inner.lock().expect("state mutex poisoned");
                        let same_receipt = inner
                            .test_run_registrations
                            .get(&registration.run_id)
                            .is_some_and(|row| {
                                row.verification_record == registration.verification_record
                            });
                        same_receipt
                            && self.note_engram_verification_record_ack_locked(
                                &mut inner,
                                &registration,
                                TestRunVerificationAck::Unassociated {
                                    receipt,
                                    body_digest,
                                    reason: ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING.to_owned(),
                                },
                                None,
                            )
                    }
                    EngramVerificationRecordPrepared::Pending(
                        EngramVerificationRecordPending::UnclassifiedStages { stages },
                    ) if registration.declared_native.is_none() => {
                        if self.reject_unclassified_verification_record(&registration, &stages) {
                            attempted.verification_record =
                                Some(TestRunVerificationAck::LocalUnclassified {
                                    detail: unclassified_verification_detail(&stages),
                                });
                            cursor.repair_local_refusal(self, &attempted)
                        } else {
                            false
                        }
                    }
                    EngramVerificationRecordPrepared::Pending(_)
                    | EngramVerificationRecordPrepared::NotEligible
                    | EngramVerificationRecordPrepared::Waiting => false,
                    EngramVerificationRecordPrepared::Finished => true,
                }
            };
            // Left pending, waiting, not eligible, or with its receipt
            // unsettled: looked at again only after its backoff, unless its
            // acknowledgment, declared terminal outcome, indexed disk state, or
            // wait follow-up mark changes first.
            if done {
                cursor.backoff.remove(&registration.run_id);
            } else {
                if bucket != VerificationTickBucket::ActionableFresh {
                    unsettled_looks += 1;
                }
                cursor.back_off(&attempted, indexed_disk, wait_follow_up_after, clock.now());
            }
        }
        if due_retries_looked > 0 || (!deadline_reached && !had_due_retries) {
            cursor.due_retry_owed = false;
        } else if had_due_retries && !stopping() {
            cursor.due_retry_owed = true;
        }
        // Copies for the launcher summary come after the producer's own work,
        // within what is left of this pass.
        self.repair_settled_verification_mirrors(cursor, deadline, stopping);
        looked
    }
}
