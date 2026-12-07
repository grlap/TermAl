// Where the passes over the registered runs go on from: the round-robin
// cursor and its in-memory per-run backoff, with the backoff bounds. New
// file, split from engram_verification_record.rs.

use crate::engram_verification_record::progress::TestRunVerificationAck;
use crate::engram_verification_unclassified::EngramLocalRefusalPresentation;
use crate::test_run_registration::TestRunRegistration;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// The first wait before a run left pending, or with its receipt unsettled,
/// is looked at again; each further look that leaves it so doubles the wait,
/// up to `ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX`.
pub(crate) const ENGRAM_VERIFICATION_RECORD_BACKOFF_START: Duration = Duration::from_secs(2);

/// The longest wait between two looks at a run that stays pending.
pub(crate) const ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

/// Where the passes over the registered runs go on from: the run the last
/// one looked at last. Each pass starts after it, in run id order, wrapping,
/// so a run whose calls spend a pass's budget goes behind the runs it held
/// up, and every run is looked at within a bounded number of passes. Kept by
/// the tick's own thread (src/engram_retry_schedule.rs) across its passes,
/// in memory only, with each run's backoff.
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
}

#[derive(Debug)]
pub(crate) struct EngramVerificationRecordBackoff {
    pub(crate) next: std::time::Instant,
    pub(crate) wait: Duration,
    pub(crate) ack: Option<TestRunVerificationAck>,
}

impl EngramVerificationRecordCursor {
    pub(crate) fn waits(
        &mut self,
        registration: &TestRunRegistration,
        now: std::time::Instant,
    ) -> bool {
        if self
            .backoff
            .get(&registration.run_id)
            .is_some_and(|backoff| backoff.ack != registration.verification_record)
        {
            self.backoff.remove(&registration.run_id);
        }
        self.backoff
            .get(&registration.run_id)
            .is_some_and(|backoff| now < backoff.next)
    }

    pub(super) fn back_off(&mut self, registration: &TestRunRegistration, now: std::time::Instant) {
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
            },
        );
    }

    pub(crate) fn retain(&mut self, selected: &[TestRunRegistration]) {
        let runs: HashSet<&str> = selected
            .iter()
            .map(|registration| registration.run_id.as_str())
            .collect();
        self.backoff
            .retain(|run_id, _| runs.contains(run_id.as_str()));
        self.local_refusals
            .retain(|run_id, _| runs.contains(run_id.as_str()));
    }

    pub(crate) fn order(
        &self,
        mut registrations: Vec<TestRunRegistration>,
    ) -> Vec<TestRunRegistration> {
        registrations.sort_by(|left, right| left.run_id.cmp(&right.run_id));
        let start = self.last.as_ref().map_or(0, |last| {
            registrations
                .iter()
                .position(|registration| registration.run_id > *last)
                .unwrap_or(0)
        });
        registrations.rotate_left(start);
        registrations
    }
}
