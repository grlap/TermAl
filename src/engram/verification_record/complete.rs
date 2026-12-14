// Completing a record whose receipt is valid: settling within the settle
// fence, mirroring the final progress into the state file beside the run,
// repairing settled mirrors, and waiting for the persistence worker to
// confirm a fence target. Does not own the settlement itself (settle.rs).
// New file, split from engram_verification_record.rs.

use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::unadmitted::{RECEIVED_NOTICE_CAPTURE_BUDGET, ReceivedCheckNotice};
use crate::engram::verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordReceipt,
};
use crate::engram::verification_record::cursor::EngramVerificationRecordCursor;
use crate::engram::verification_record::files::{
    ENGRAM_VERIFICATION_RECORD_STATE_FILE, engram_verification_record_put_progress,
    engram_verification_record_set_progress,
};
use crate::engram::verification_record::progress::{
    EngramVerificationRecordAssociation, EngramVerificationRecordProgress,
    EngramVerificationRecordSettlement, TestRunVerificationAck,
    engram_verification_record_body_digest,
};
use crate::engram::verification_record::receipt::engram_verification_record_receipt_check;
use crate::engram::verification_record::settle::engram_verification_record_unassociable_locked;
use crate::engram::verification_record::tick::count_verification_disk_probe;
use crate::engram::verification_record::view::test_run_registration_live_or_retained;
use crate::persist::open_sqlite_history_snapshot_with_busy_timeout;
use crate::persist::{PersistFence, PersistFenceTarget};
use crate::state::{AppState, PersistRequest};
use crate::test_run::TestRunRegistration;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;
use std::{fs, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MirrorRunDirPresence {
    Directory,
    Absent,
    TransientError,
}

pub(crate) fn classify_mirror_run_dir(metadata: io::Result<bool>) -> MirrorRunDirPresence {
    match metadata {
        Ok(true) => MirrorRunDirPresence::Directory,
        Ok(false) => MirrorRunDirPresence::Absent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => MirrorRunDirPresence::Absent,
        Err(_) => MirrorRunDirPresence::TransientError,
    }
}

/// The most settled runs one producer pass writes the summary's state-file
/// copy for again (`repair_settled_verification_mirrors`).
const ENGRAM_VERIFICATION_MIRROR_REPAIRS_PER_TICK: usize = 16;

/// How long the settlement of a held receipt waits for its associations to be
/// read back durable when no tick budget bounds it.
const ENGRAM_VERIFICATION_RECORD_SETTLE_FENCE: Duration = Duration::from_secs(5);

impl AppState {
    /// `complete_engram_verification_record_until`, waiting at most
    /// `ENGRAM_VERIFICATION_RECORD_SETTLE_FENCE` for durability.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn complete_engram_verification_record(
        &self,
        registration: &TestRunRegistration,
        body: &EngramVerificationRecordBody,
        receipt: &EngramVerificationRecordReceipt,
    ) -> EngramVerificationRecordSettlement {
        let deadline = self.engram_budget_clock().now() + ENGRAM_VERIFICATION_RECORD_SETTLE_FENCE;
        self.complete_engram_verification_record_until(registration, body, receipt, deadline)
    }

    /// Settles a valid receipt's records into the run's own launch
    /// observation, and marks the record settled only once every record
    /// reached a matching row and each such row is read back durable before
    /// `deadline`. Otherwise the receipt stays held beside the run (received)
    /// and a later look settles it again from the receipt alone: never a
    /// resend. Every step is idempotent, so a crash anywhere between them is
    /// repaired by the next look.
    pub(crate) fn complete_engram_verification_record_until(
        &self,
        registration: &TestRunRegistration,
        body: &EngramVerificationRecordBody,
        receipt: &EngramVerificationRecordReceipt,
        deadline: std::time::Instant,
    ) -> EngramVerificationRecordSettlement {
        // The requester's notice is presented in the Settled step itself
        // (`complete_engram_verification_record_state_until`).
        self.complete_engram_verification_record_state_until(registration, body, receipt, deadline)
    }

    fn complete_engram_verification_record_state_until(
        &self,
        registration: &TestRunRegistration,
        body: &EngramVerificationRecordBody,
        receipt: &EngramVerificationRecordReceipt,
        deadline: std::time::Instant,
    ) -> EngramVerificationRecordSettlement {
        // Only a receipt that answers exactly this body settles anything.
        if let Err(why) = engram_verification_record_receipt_check(body, receipt) {
            return EngramVerificationRecordSettlement::ReceiptMismatch {
                detail: why.to_owned(),
            };
        }
        // A receipt the host holds answers one body only: never settled
        // into, nor rebound to, another body of the same run.
        let body_digest = engram_verification_record_body_digest(body);
        let held_elsewhere = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .test_run_registrations
            .get(&registration.run_id)
            .and_then(|row| row.verification_record.as_ref())
            .and_then(TestRunVerificationAck::body_digest)
            .is_some_and(|held| held != body_digest);
        if held_elsewhere || body_digest.is_empty() {
            return EngramVerificationRecordSettlement::AcknowledgedBodyChanged;
        }
        let run_dir = FsPath::new(&registration.run_directory);
        self.note_engram_verification_record_ack(
            registration,
            TestRunVerificationAck::Received {
                receipt: receipt.clone(),
                body_digest: body_digest.clone(),
            },
        );
        engram_verification_record_set_progress(
            run_dir,
            &registration.run_id,
            EngramVerificationRecordProgress::Received {
                receipt: receipt.clone(),
            },
        );
        // Whether a launch observation of the run carries the records, kept
        // for a run wait, which resumes on a receipt none carries.
        let association = self.settle_engram_verification_record(registration, body, receipt);
        // With no row carrying the records, whether one still can: a row that
        // can never carry them makes the held receipt final, decided by what
        // the rows are now, never by a timer.
        let rows = match association {
            EngramVerificationRecordAssociation::Associated(rows) => {
                self.inner
                    .lock()
                    .expect("state mutex poisoned")
                    .test_run_unassociated_receipts
                    .remove(&registration.run_id);
                rows
            }
            EngramVerificationRecordAssociation::NoLaunchRow => {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some(reason) =
                    engram_verification_record_unassociable_locked(&inner, registration)
                else {
                    inner
                        .test_run_unassociated_receipts
                        .insert(registration.run_id.clone(), body_digest);
                    return EngramVerificationRecordSettlement::NoLaunchRow;
                };
                // Decide and record finality under one lock. A concurrent
                // attachment or changed registration cannot slip between them.
                let recorded = self.note_engram_verification_record_ack_locked(
                    &mut inner,
                    registration,
                    TestRunVerificationAck::Unassociated {
                        receipt: receipt.clone(),
                        body_digest,
                        reason: reason.clone(),
                    },
                    None,
                );
                if !recorded {
                    return EngramVerificationRecordSettlement::NoLaunchRow;
                }
                inner
                    .test_run_unassociated_receipts
                    .remove(&registration.run_id);
                drop(inner);
                self.mirror_final_verification_progress(
                    registration,
                    EngramVerificationRecordProgress::Unassociated {
                        receipt: receipt.clone(),
                        reason: reason.clone(),
                    },
                );
                return EngramVerificationRecordSettlement::Unassociated { reason };
            }
        };
        let clock = self.engram_budget_clock();
        for row in rows {
            let execution_id = row.execution_id.clone();
            if let Err(detail) = self.confirm_engram_fence_target_until(
                PersistFenceTarget::TestRunObservation(Box::new(row)),
                clock.clone(),
                deadline,
            ) {
                eprintln!(
                    "engram> run={} verification record held: its association on {execution_id} \
                     is not confirmed durable: {detail}",
                    registration.run_id
                );
                return EngramVerificationRecordSettlement::NotDurable { detail };
            }
        }
        // The requester's notice is read off the lock now that durability is
        // confirmed, however late the confirmation came, and presented in
        // the same state step as the Settled ack, so no turn opens between
        // them and no settlement goes untold.
        let notice = ReceivedCheckNotice::at_settlement(
            registration,
            body,
            receipt,
            std::time::Instant::now() + RECEIVED_NOTICE_CAPTURE_BUDGET,
        );
        self.note_engram_verification_record_ack_presenting(
            registration,
            TestRunVerificationAck::Settled {
                receipt: receipt.clone(),
                body_digest,
            },
            notice,
        );
        // The state file is a copy for the launcher summary: one that cannot
        // be written now is written again by the producer's ticks.
        self.mirror_final_verification_progress(
            registration,
            EngramVerificationRecordProgress::Settled {
                receipt: receipt.clone(),
            },
        );
        EngramVerificationRecordSettlement::Settled
    }

    fn mirror_final_verification_progress(
        &self,
        registration: &TestRunRegistration,
        progress: EngramVerificationRecordProgress,
    ) {
        if !engram_verification_record_set_progress(
            FsPath::new(&registration.run_directory),
            &registration.run_id,
            progress,
        ) {
            self.inner
                .lock()
                .expect("state mutex poisoned")
                .test_run_unmirrored_settlements
                .insert(registration.run_id.clone());
        }
    }

    /// Writes the final state file again, from the host's own acknowledgement
    /// (live or retained registration), for settled runs whose copy could not
    /// be written (`test_run_unmirrored_settlements`). It runs after the
    /// producer's own work, at most `ENGRAM_VERIFICATION_MIRROR_REPAIRS_PER_TICK`
    /// runs a tick in turn from `cursor`, and stops at `deadline` or when
    /// stopping. A run is dropped once its copy holds, once it is no longer
    /// settled, or once its run directory is gone (no summary can read a copy
    /// there; a restart seeds it again from the registration). A state path
    /// that is not a regular file is left alone, never read, and backed off on
    /// `cursor` before retrying.
    pub(super) fn repair_settled_verification_mirrors(
        &self,
        cursor: &mut EngramVerificationRecordCursor,
        deadline: std::time::Instant,
        stopping: &dyn Fn() -> bool,
    ) {
        let clock = self.engram_budget_clock();
        let pending: Vec<(String, Option<(PathBuf, EngramVerificationRecordProgress)>)> = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let ids = &inner.test_run_unmirrored_settlements;
            if ids.is_empty() {
                cursor.clear_mirror_repair_backoffs();
                return;
            }
            cursor.retain_mirror_repairs(ids);
            let now = clock.now();
            if now >= deadline {
                return;
            }
            let after = cursor.last_mirror_repair.clone().unwrap_or_default();
            ids.range::<String, _>((
                std::ops::Bound::Excluded(&after),
                std::ops::Bound::Unbounded,
            ))
            .chain(ids.range::<String, _>(..=&after))
            .filter(|run_id| !cursor.mirror_repair_waits(run_id, now))
            .take(ENGRAM_VERIFICATION_MIRROR_REPAIRS_PER_TICK)
            .map(|run_id| {
                let settled = test_run_registration_live_or_retained(&inner, run_id).and_then(
                    |row| match &row.verification_record {
                        Some(TestRunVerificationAck::Settled { receipt, .. }) => Some((
                            PathBuf::from(&row.run_directory),
                            EngramVerificationRecordProgress::Settled {
                                receipt: receipt.clone(),
                            },
                        )),
                        Some(TestRunVerificationAck::Unassociated {
                            receipt, reason, ..
                        }) => Some((
                            PathBuf::from(&row.run_directory),
                            EngramVerificationRecordProgress::Unassociated {
                                receipt: receipt.clone(),
                                reason: reason.clone(),
                            },
                        )),
                        _ => None,
                    },
                );
                (run_id.clone(), settled)
            })
            .collect()
        };
        for (run_id, settled) in pending {
            if stopping() || clock.now() >= deadline {
                break;
            }
            cursor.last_mirror_repair = Some(run_id.clone());
            let done = settled.is_none_or(|(run_dir, progress)| {
                count_verification_disk_probe();
                match classify_mirror_run_dir(
                    fs::metadata(&run_dir).map(|metadata| metadata.is_dir()),
                ) {
                    MirrorRunDirPresence::Absent => return true,
                    MirrorRunDirPresence::TransientError => return false,
                    MirrorRunDirPresence::Directory => {}
                }
                let state_file = run_dir.join(ENGRAM_VERIFICATION_RECORD_STATE_FILE);
                if fs::symlink_metadata(&state_file).is_ok_and(|meta| !meta.file_type().is_file()) {
                    return false;
                }
                engram_verification_record_put_progress(&run_dir, &progress).is_ok()
            });
            if done {
                cursor.clear_mirror_repair_backoff(&run_id);
                self.inner
                    .lock()
                    .expect("state mutex poisoned")
                    .test_run_unmirrored_settlements
                    .remove(&run_id);
            } else {
                cursor.back_off_mirror_repair(&run_id, clock.now());
            }
        }
    }

    /// Waits, until `deadline` on `clock`, for the persistence worker to read
    /// `target` back from the committed store: the durable confirmation, not
    /// a queued write. A host without a running worker (its channel closed:
    /// shutdown, or a test state built without one) saves the whole state
    /// synchronously instead. A replay-custody fence also checks its exact
    /// registration in a committed SQLite snapshot after the fallback.
    /// Every failure, including the deadline, leaves confirmation pending.
    /// Blocking: the caller holds no state lock.
    pub(crate) fn confirm_engram_fence_target_until(
        &self,
        target: PersistFenceTarget,
        clock: EngramBudgetClock,
        deadline: std::time::Instant,
    ) -> std::result::Result<(), String> {
        let readback = matches!(&target, PersistFenceTarget::TestRunRegistrationReadback(_))
            .then(|| target.clone());
        let (fence, waiter) = PersistFence::new_with_clock(target, deadline, clock.clone());
        if self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok()
        {
            return waiter.wait().map_err(|error| format!("{error:?}"));
        }
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            self.persist_internal_locked(&inner)
                .map_err(|error| format!("{error:#}"))?;
        }
        if let Some(target) = readback {
            let timeout = deadline.saturating_duration_since(clock.now());
            if timeout.is_zero() {
                return Err("verification registration read-back deadline reached".to_owned());
            }
            let connection = open_sqlite_history_snapshot_with_busy_timeout(
                self.persistence_path.as_path(),
                timeout,
            )
            .map_err(|error| format!("{error:#}"))?;
            let matched = target
                .is_already_durable(&connection)
                .map_err(|error| format!("{error:#}"))?;
            if !matched || clock.now() >= deadline {
                return Err("committed verification registration was not confirmed".to_owned());
            }
        }
        Ok(())
    }
}
