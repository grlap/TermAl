// The producer's pass over the registered, bound runs and the budget the
// tick gives it. Does not own the tick thread (tick_thread.rs) or the
// cursor the passes go on from (cursor.rs). New file, split from
// engram_verification_record.rs.

use crate::engram::host_adapter::ENGRAM_MIN_CALL_TIMEOUT;
use crate::engram::verification_record::cursor::EngramVerificationRecordCursor;
use crate::engram::verification_record::prepare::{
    engram_verification_record_registration_bound, engram_verification_record_retire_legacy,
};
use crate::engram::verification_record::progress::{
    EngramVerificationRecordPending, EngramVerificationRecordPrepared,
    EngramVerificationRecordSettlement, EngramVerificationRecordStep, TestRunVerificationAck,
};
use crate::engram::verification_record::unclassified::unclassified_verification_detail;
use crate::state::AppState;
use crate::test_run::TestRunRegistration;
use std::time::Duration;

/// Stored as the final receipt reason. This run has no launcher mirror to repair.
pub(crate) const ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING: &str =
    "run directory missing before local verification settlement";

/// The budget the tick thread (tick_thread.rs) calls each pass over the
/// registered runs with. It is a cutoff for starting work, not a bound on
/// the pass: `engram_verification_records_tick_within` says what it stops
/// and what can outlast it.
pub(crate) const ENGRAM_VERIFICATION_RECORD_TICK_BUDGET: Duration = ENGRAM_MIN_CALL_TIMEOUT;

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
    /// the pass starts no look at a further run and, after the runs, no
    /// repair of a further state-file copy, though it still reads the
    /// repair's candidates from state. No Engram call is started with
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

    /// `engram_verification_records_tick_within`, starting after the run
    /// `cursor` names and leaving it at the last run this pass looked at.
    /// A run whose look left it pending, or its receipt unsettled, waits out
    /// its backoff in `cursor` before the next look, unless its
    /// acknowledgment changes first. Driven by a thread of its own
    /// (tick_thread.rs), which keeps `cursor` across its passes.
    pub(crate) fn engram_verification_records_tick_from(
        &self,
        budget: Duration,
        stopping: &dyn Fn() -> bool,
        cursor: &mut EngramVerificationRecordCursor,
    ) -> usize {
        let clock = self.engram_budget_clock();
        let deadline = clock.now() + budget;
        // Producer outcomes are finished. Local refusals also retain bounded
        // presentation repair work until this process has completed it.
        let registrations: Vec<TestRunRegistration> = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .test_run_registrations
                .values()
                .filter(|registration| {
                    inner.test_runs.registered.contains(&registration.run_id)
                        && engram_verification_record_registration_bound(registration)
                        && !matches!(
                            registration.verification_record,
                            Some(
                                TestRunVerificationAck::Settled { .. }
                                    | TestRunVerificationAck::Unassociated { .. }
                                    | TestRunVerificationAck::Rejected { .. }
                            )
                        )
                })
                .cloned()
                .collect()
        };
        cursor.retain(&registrations);
        let mut looked = 0;
        for registration in cursor.order(registrations) {
            if stopping() || clock.now() >= deadline {
                break;
            }
            if cursor
                .local_refusals
                .get(&registration.run_id)
                .is_some_and(|presentation| {
                    presentation.registration == registration && presentation.finished()
                })
            {
                continue;
            }
            // A run in its backoff is neither read nor routed.
            if cursor.waits(&registration, clock.now()) {
                continue;
            }
            looked += 1;
            cursor.last = Some(registration.run_id.clone());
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
                    EngramVerificationRecordPrepared::Pending(_) => false,
                    EngramVerificationRecordPrepared::NotEligible
                    | EngramVerificationRecordPrepared::Waiting
                    | EngramVerificationRecordPrepared::Finished => true,
                }
            };
            // Left pending, or with its receipt unsettled: looked at again
            // only after its backoff, unless its acknowledgment changes first.
            if done {
                cursor.backoff.remove(&registration.run_id);
            } else {
                cursor.back_off(&attempted, clock.now());
            }
        }
        // Copies for the launcher summary come after the producer's own work,
        // within what is left of this pass.
        self.repair_settled_verification_mirrors(cursor, deadline, stopping);
        looked
    }
}
