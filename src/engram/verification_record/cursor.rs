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

/// The ceiling on the minimum wait before a run left pending, waiting, not
/// eligible, or with its receipt unsettled is eligible for retry again. Actual
/// retry spacing may be longer when many backed-off runs expire together and
/// share the per-tick retry cap.
pub(crate) const ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

/// Maximum number of due historical backoff retries selected and probed in a
/// single tick pass. Due retries are selected round-robin after
/// `last_backoff_retry` during the single `BTreeSet` scan (retaining at most
/// this cap before cloning) so aligned backoff expiries stay O(1) in
/// allocations, clones, probes, and `StateInner` locks.
pub(crate) const ENGRAM_VERIFICATION_RECORD_MAX_BACKOFF_RETRIES_PER_TICK: usize = 2;

/// Maximum number of non-settling looks allowed to start for `ColdNoSignal` and
/// `DueRetry` work in a single tick pass. `ActionableFresh` runs stay reachable
/// under the pass deadline and do not consume this `ColdNoSignal`/`DueRetry`
/// unsettled probe budget (each unsettled fresh run enters backoff immediately),
/// so ready eligible runs—including unindexed `ColdNoSignal` runs—settle
/// promptly even behind dirty fresh runs while `ColdNoSignal` and `DueRetry`
/// stay O(1) in allocations, clones, probes, and locks.
pub(crate) const ENGRAM_VERIFICATION_RECORD_MAX_UNSETTLED_PROBES_PER_TICK: usize = 3;

/// Unsettled probe slots reserved for overdue backoff retries whenever both
/// cold no-signal work and due retries are pending in the same tick, preventing
/// cold `Waiting` churn from starving due recovery.
pub(super) const ENGRAM_VERIFICATION_RECORD_RESERVED_DUE_RETRY_SLOTS: usize = 1;

/// Round-robin cursors and in-memory per-run backoff kept across passes by the
/// tick thread (`tick_thread.rs`). Actionable fresh runs advance `last`, cold
/// no-signal runs advance `last_cold`, and due historical backoff retries
/// advance `last_backoff_retry`.
#[derive(Debug, Default)]
pub(crate) struct EngramVerificationRecordCursor {
    /// Last actionable fresh run looked at; actionable runs wrap after it.
    pub(crate) last: Option<String>,
    /// Last cold no-signal run looked at; bounded cold-start selection wraps after it.
    pub(crate) last_cold: Option<String>,
    /// Last due historical backoff retry looked at; bounded due retries wrap after it.
    pub(crate) last_backoff_retry: Option<String>,
    /// Set when a pass had due retries ready but exited before looking at any of
    /// them (for example, fresh work spent the pass deadline). The next pass
    /// admits one due retry first so overdue historical recovery cannot starve
    /// under continuous fresh work.
    pub(crate) due_retry_owed: bool,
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
        self.due_retry_owed = false;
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

    pub(crate) fn order_after<T>(
        last: Option<&str>,
        mut items: Vec<T>,
        run_id: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        items.sort_by(|left, right| run_id(left).cmp(run_id(right)));
        let start = last.map_or(0, |last| {
            items
                .iter()
                .position(|item| run_id(item) > last)
                .unwrap_or(0)
        });
        items.rotate_left(start);
        items
    }
}
