// The producer's pass over the registered, bound runs within the tick's
// budget. Does not own the tick thread (src/engram_retry_schedule.rs) or
// the cursor the passes go on from (cursor.rs). New file, split from
// engram_verification_record.rs.

use crate::engram_host_adapter::ENGRAM_MIN_CALL_TIMEOUT;
use crate::engram_verification_record::cursor::EngramVerificationRecordCursor;
use crate::engram_verification_record::prepare::{
    engram_verification_record_registration_bound, engram_verification_record_retire_legacy,
};
use crate::engram_verification_record::progress::{
    EngramVerificationRecordPending, EngramVerificationRecordPrepared,
    EngramVerificationRecordSettlement, EngramVerificationRecordStep, TestRunVerificationAck,
};
use crate::engram_verification_unclassified::unclassified_verification_detail;
use crate::state::AppState;
use crate::test_run_registration::TestRunRegistration;
use std::time::Duration;

/// Stored as the final receipt reason. This run has no launcher mirror to repair.
pub(crate) const ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING: &str =
    "run directory missing before local verification settlement";

/// The most one pass over the registered runs may take, on its own thread
/// (src/engram_retry_schedule.rs), so it never holds up the owed binds; each
/// Engram call and durability wait gets what is left of it.
pub(crate) const ENGRAM_VERIFICATION_RECORD_TICK_BUDGET: Duration = ENGRAM_MIN_CALL_TIMEOUT;

impl AppState {
    /// One pass over the registered, bound runs within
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
    /// send. The pass ends once `budget` is spent or `stopping` (the host's
    /// shutdown) says so, both looked at before each run, and each Engram call
    /// and forward durability wait uses what remains of `budget`. A proved
    /// unsent binding resend has its own bounded rollback confirmation.
    /// Driven by a thread of its own (src/engram_retry_schedule.rs). Returns
    /// how many runs it looked at.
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
    /// its backoff in `cursor` before the next look.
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
