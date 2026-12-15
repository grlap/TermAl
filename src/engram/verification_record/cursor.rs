// Where the passes over the registered runs go on from: the round-robin
// cursor and its in-memory per-run backoff, with the backoff bounds. New
// file, split from engram_verification_record.rs.

use crate::engram::verification_record::progress::TestRunVerificationAck;
use crate::engram::verification_record::unclassified::EngramLocalRefusalPresentation;
use crate::test_run::{TestRunFileStamp, TestRunRegistration, TestRunState};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

/// Lightweight in-memory snapshot of a run's indexed disk state used to clear
/// `NotEligible`/`Waiting` backoff promptly as soon as the test-run scanner
/// observes a state or file-stamp change (without touching disk on backed-off
/// ticks).
pub(crate) type VerificationIndexedDiskSignal =
    Option<(TestRunState, TestRunFileStamp, TestRunFileStamp)>;

/// The first wait before a run left pending, waiting, not eligible, or with
/// its receipt unsettled is looked at again; each further look that leaves it
/// so doubles the wait, up to `ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX`. A
/// change in acknowledgment, declared terminal presence, indexed disk
/// state/stamps, or wait follow-up mark clears the backoff immediately.
pub(crate) const ENGRAM_VERIFICATION_RECORD_BACKOFF_START: Duration = Duration::from_secs(2);

/// The longest wait between two looks at a run that stays pending.
pub(crate) const ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

/// Where the passes over the registered runs go on from: the run the last
/// one looked at last. Each pass starts after it, in run id order, wrapping,
/// so a run whose calls spend a pass's budget goes behind the runs it held
/// up, and every run is looked at within a bounded number of passes. Kept by
/// the tick's own thread (tick_thread.rs) across its passes, in memory only,
/// with each run's backoff.
#[derive(Debug, Default)]
pub(crate) struct EngramVerificationRecordCursor {
    pub(crate) last: Option<String>,
    pub(crate) backoff: HashMap<String, EngramVerificationRecordBackoff>,
    // Presentation repaired once per unchanged registration in this process.
    // A fresh process retries from the authoritative local disposition.
    pub(crate) local_refusals: HashMap<String, EngramLocalRefusalPresentation>,
    /// The settled run whose state-file copy the last repair looked at; the
    /// next repair goes on after it (`repair_settled_verification_mirrors`).
    pub(crate) last_mirror_repair: Option<String>,
    /// Per-run exponential backoff for mirror repairs that failed to write
    /// (for example, a non-file blocking the state path or transient I/O error).
    pub(crate) mirror_repair_backoff: HashMap<String, EngramVerificationMirrorBackoff>,
}

#[derive(Debug)]
pub(crate) struct EngramVerificationMirrorBackoff {
    pub(crate) next: std::time::Instant,
    pub(crate) wait: Duration,
}

#[derive(Debug)]
pub(crate) struct EngramVerificationRecordBackoff {
    pub(crate) next: std::time::Instant,
    pub(crate) wait: Duration,
    pub(crate) ack: Option<TestRunVerificationAck>,
    pub(crate) declared_terminal_present: bool,
    pub(crate) indexed_disk: VerificationIndexedDiskSignal,
    pub(crate) wait_follow_up_after: Option<u64>,
}

impl EngramVerificationRecordCursor {
    pub(crate) fn waits(
        &mut self,
        registration: &TestRunRegistration,
        indexed_disk: VerificationIndexedDiskSignal,
        wait_follow_up_after: Option<u64>,
        now: std::time::Instant,
    ) -> bool {
        let declared_terminal_present = registration.declared_terminal.is_some();
        if self
            .backoff
            .get(&registration.run_id)
            .is_some_and(|backoff| {
                backoff.ack != registration.verification_record
                    || backoff.declared_terminal_present != declared_terminal_present
                    || backoff.indexed_disk != indexed_disk
                    || backoff.wait_follow_up_after != wait_follow_up_after
            })
        {
            self.backoff.remove(&registration.run_id);
        }
        self.backoff
            .get(&registration.run_id)
            .is_some_and(|backoff| now < backoff.next)
    }

    pub(super) fn back_off(
        &mut self,
        registration: &TestRunRegistration,
        indexed_disk: VerificationIndexedDiskSignal,
        wait_follow_up_after: Option<u64>,
        now: std::time::Instant,
    ) {
        let wait = self
            .backoff
            .get(&registration.run_id)
            .map_or(ENGRAM_VERIFICATION_RECORD_BACKOFF_START, |backoff| {
                (backoff.wait * 2).min(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX)
            });
        self.backoff.insert(
            registration.run_id.clone(),
            EngramVerificationRecordBackoff {
                next: now + wait,
                wait,
                ack: registration.verification_record.clone(),
                declared_terminal_present: registration.declared_terminal.is_some(),
                indexed_disk,
                wait_follow_up_after,
            },
        );
    }

    pub(crate) fn is_finished_local_refusal(&self, registration: &TestRunRegistration) -> bool {
        self.local_refusals
            .get(&registration.run_id)
            .is_some_and(|presentation| {
                presentation.registration == *registration && presentation.finished()
            })
    }

    pub(crate) fn clear_pending(&mut self) {
        self.backoff.clear();
        self.local_refusals.clear();
    }

    pub(crate) fn retain_ids(&mut self, runs: &HashSet<String>) {
        self.backoff.retain(|run_id, _| runs.contains(run_id));
        self.local_refusals
            .retain(|run_id, _| runs.contains(run_id));
    }

    pub(super) fn clear_mirror_repair_backoffs(&mut self) {
        self.mirror_repair_backoff.clear();
    }

    pub(super) fn retain_mirror_repairs(&mut self, pending: &BTreeSet<String>) {
        self.mirror_repair_backoff
            .retain(|run_id, _| pending.contains(run_id));
    }

    pub(super) fn mirror_repair_waits(&self, run_id: &str, now: std::time::Instant) -> bool {
        self.mirror_repair_backoff
            .get(run_id)
            .is_some_and(|backoff| now < backoff.next)
    }

    pub(super) fn back_off_mirror_repair(&mut self, run_id: &str, now: std::time::Instant) {
        let wait = self
            .mirror_repair_backoff
            .get(run_id)
            .map_or(ENGRAM_VERIFICATION_RECORD_BACKOFF_START, |backoff| {
                (backoff.wait * 2).min(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX)
            });
        self.mirror_repair_backoff.insert(
            run_id.to_owned(),
            EngramVerificationMirrorBackoff {
                next: now + wait,
                wait,
            },
        );
    }

    pub(super) fn clear_mirror_repair_backoff(&mut self, run_id: &str) {
        self.mirror_repair_backoff.remove(run_id);
    }

    pub(crate) fn order_by_run_id<T>(
        &self,
        mut items: Vec<T>,
        run_id: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        items.sort_by(|left, right| run_id(left).cmp(run_id(right)));
        let start = self.last.as_ref().map_or(0, |last| {
            items
                .iter()
                .position(|item| run_id(item) > last.as_str())
                .unwrap_or(0)
        });
        items.rotate_left(start);
        items
    }
}
