// The producer's look at a run's record: what the latest look came to,
// kept in memory for a run wait, and the AppState wrapper that prepares a
// record and keeps that look. Does not own the preparation itself
// (prepare.rs). New file, split from engram_verification_record.rs.

use crate::engram_verification_record::prepare::engram_verification_record_prepare_noting;
use crate::engram_verification_record::progress::{
    EngramVerificationRecordPending, EngramVerificationRecordPrepared,
};
use crate::state::{AppState, StateInner};
use crate::test_run_registration::TestRunRegistration;

/// Keeps `look` as the run's latest look, under the state lock.
fn store_engram_verification_record_look_locked(
    inner: &mut StateInner,
    run_id: &str,
    look: EngramVerificationRecordLook,
) {
    inner
        .test_run_record_pending
        .insert(run_id.to_owned(), look);
    // A held receipt found unassociated belongs to the look that found it:
    // only this look's own completion, which follows it, may find it again.
    inner.test_run_unassociated_receipts.remove(run_id);
}

/// What the producer's latest look at a run's record came to, kept in memory
/// (`StateInner::test_run_record_pending`) for a run wait to decide from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngramVerificationRecordLook {
    /// The look left the record pending, for this reason.
    Pending(EngramVerificationRecordPending),
    /// The look found nothing holding the record back: it is being sent or
    /// settled, or read again later.
    NoBlocker,
    /// The run's own request or results, as this look read them, make no
    /// record (`EngramVerificationRecordInputs::make_no_record_of_a_finished_run`).
    /// For a finished run that means its run directory was removed or its
    /// files rewritten; a look that began before the run was known to have
    /// finished may only have read it mid-publication. `begun` is the look's
    /// place in `StateInner::test_run_look_sequence`, taken before it read
    /// any file, so that a run wait counts only a look begun after it marked
    /// the run (test_run_wait_records.rs).
    NoRecord { begun: u64 },
}

impl AppState {
    /// `engram_verification_record_prepare` for the producer's look, keeping
    /// what the look came to in memory (`test_run_record_pending`): its
    /// pending reason, or that it found none. A run wait decides from this
    /// latest look, even when the state file beside the run cannot be
    /// written or is older.
    pub(crate) fn prepare_engram_verification_record(
        &self,
        registration: &TestRunRegistration,
    ) -> EngramVerificationRecordPrepared {
        // The look's place in the sequence, taken before it reads any file,
        // and the look in flight until it publishes what it came to.
        let begun = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let begun = inner.test_run_look_sequence;
            inner.test_run_look_sequence += 1;
            inner
                .test_run_record_looks_in_flight
                .insert(registration.run_id.clone(), begun);
            begun
        };
        let no_record = std::cell::Cell::new(false);
        let prepared = engram_verification_record_prepare_noting(registration, &no_record);
        // A frozen body this process may send from memory.
        let built = matches!(
            prepared,
            EngramVerificationRecordPrepared::Ready(_)
                | EngramVerificationRecordPrepared::ReceiptHeld { .. }
        );
        let look = match &prepared {
            EngramVerificationRecordPrepared::Pending(reason) => {
                EngramVerificationRecordLook::Pending(reason.clone())
            }
            // The same read the look came from says whether the run's own
            // files still make a record. For a run still going, or one read
            // while its terminal results were being published, that says
            // nothing yet: a run wait counts it only when the look began
            // after the wait knew the run had finished.
            EngramVerificationRecordPrepared::NotEligible
            | EngramVerificationRecordPrepared::Waiting
                if no_record.get() =>
            {
                EngramVerificationRecordLook::NoRecord { begun }
            }
            _ => EngramVerificationRecordLook::NoBlocker,
        };
        // The look, its frozen body and its end, published together: a run
        // wait never sees one without the others.
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if built {
            inner
                .test_run_record_bodies_built
                .insert(registration.run_id.clone());
        }
        store_engram_verification_record_look_locked(&mut inner, &registration.run_id, look);
        let published = inner
            .test_run_record_look_published
            .entry(registration.run_id.clone())
            .or_insert(begun);
        *published = (*published).max(begun);
        if inner
            .test_run_record_looks_in_flight
            .get(&registration.run_id)
            == Some(&begun)
        {
            inner
                .test_run_record_looks_in_flight
                .remove(&registration.run_id);
        }
        drop(inner);
        prepared
    }

    /// Keeps what the run's latest look came to: `reason`, or no blocker.
    pub(super) fn note_engram_verification_record_look(
        &self,
        run_id: &str,
        reason: Option<EngramVerificationRecordPending>,
    ) {
        let look = match reason {
            Some(reason) => EngramVerificationRecordLook::Pending(reason),
            None => EngramVerificationRecordLook::NoBlocker,
        };
        self.store_engram_verification_record_look(run_id, look);
    }

    /// Keeps `look` as the run's latest look.
    fn store_engram_verification_record_look(
        &self,
        run_id: &str,
        look: EngramVerificationRecordLook,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        store_engram_verification_record_look_locked(&mut inner, run_id, look);
    }
}
