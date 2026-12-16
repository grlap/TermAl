// The next opening waits for the ended turn's focus decision. An opening
// copies the session's cached association, and the ended turn's closing read
// may be about to move that association to the item the tracker now focuses.
// A prompt opened in between would run under an item the session has left.
//
// Only a session with an acknowledged root for another claim can have moved to one,
// so only its openings wait; every other opening stays independent of any
// tracker answer. The hold lasts until the closing read shows no change, or
// until the publication it starts has been attempted. A focus that moved
// while the ended turn's own claim is still held is published only after
// that turn's report is recorded in the session, or after the closing job
// has ended by a failure, because the report is prepared under the
// association the turn opened with; the hold lasts that long, through the
// job's own retries, including a retry that fails before it has read the
// focus again. A read that shows no change never waits for the report, and
// the prompt it lets go is started on a thread of its own: an opening may
// wait for the store, and that wait is not the closing pass's to spend. A
// pass whose result was not installed, because the job changed while it ran,
// decides nothing, also when it failed: the job's next pass does. While an
// opening waits for one turn's closing job, no other turn's job publishes a
// focus or leaves advice for the next prompt, and the publication after a
// failure exists only for the opening that waits for that very job.
//
// Nothing else holds an opening: an absent or terminal closing job, a pass
// that fails before any pass has found the focus moved, a job that waits for
// a naming in flight, and a closing job the store holds no saved copy of
// after refusing its session row, because the closing read runs only from a
// saved job. A retiring host ends the hold without starting anything; the
// prompt stays queued.
//
// An explicit Resume or Send cannot be kept for later, so it is refused
// while a paused queue waits here; a release never passes a pause.

use crate::engram::host_adapter::EngramSessionState;
use crate::engram::named_root::{EngramNamedRootKind, engram_root_journal};
use crate::engram::source::engram_named_selection_capture_pending;
use crate::engram::unadmitted::capture::{EngramRuntimeClosingJob, EngramRuntimeClosingScope};
use crate::engram::unadmitted::delivery::runtime_observation_session_entry_is_durable;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::wire::SessionStatus;

/// The refusal of an explicit Resume or Send that met a paused queue while
/// the ended turn's closing read was still deciding the focus.
pub(crate) const ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL: &str = "the previous turn is still closing: its tracker focus is being read. Nothing was started; repeat the action in a moment";

#[derive(Clone)]
pub(crate) struct EngramClosingFocusHold {
    pub(crate) turn_ref: String,
    /// The ended turn's closing job is settled, by its report or by its
    /// terminal failure, and the focus that job discovered is being published.
    pub(crate) publishing: bool,
    /// A pass of the closing job read the focus and found it on another
    /// item. The job's later passes decide the hold, also one that fails
    /// before it has read the focus again, and a job that then ends by a
    /// failure still has the focus read once more for publication.
    pub(crate) focus_moved: bool,
    /// The closing job as it stood in a session row the store refused. It
    /// ends the hold only while it is still the session's job and the store
    /// holds no saved copy of it: an earlier write may have saved this very
    /// job, and the closing read then runs from that copy.
    pub(crate) refused_job: Option<EngramRuntimeClosingJob>,
}

impl EngramClosingFocusHold {
    pub(crate) fn of(turn_ref: &str) -> Self {
        Self {
            turn_ref: turn_ref.to_owned(),
            publishing: false,
            focus_moved: false,
            refused_job: None,
        }
    }
}

/// Whether the session named, and the tracker acknowledged, a root for a
/// claim other than the one the ended turn belongs to: the only place the
/// focus can have moved to that a later opening would use. A new name that
/// a naming call still in flight has installed is not one yet: its
/// publication is not complete, and that naming holds its own successor
/// once it is acknowledged. A name acknowledged earlier stays one while a
/// later call for the same item runs, and so does a newer name of the same
/// claim that another call installed and returned from while an older call
/// is still in flight: each call hides only the name it installed. Whether
/// the item's authority is ready for an opening is not asked here: it may
/// settle before the closing read, and the publication decides it.
pub(crate) fn engram_session_named_another_root(
    inner: &StateInner,
    session_id: &str,
    scope: &EngramRuntimeClosingScope,
) -> bool {
    inner.engram_work_source_roots.iter().any(|root| {
        root.store == scope.store
            && root.named_by_session == session_id
            && scope
                .binding
                .as_ref()
                .is_none_or(|binding| binding.claim_id != root.claim_id)
            && !inner
                .engram_naming_in_flight
                .get(&(root.store.clone(), root.work_id.clone()))
                .is_some_and(|naming| naming.staged_names.contains_key(&root.generation))
            && engram_root_journal(
                &inner.engram_named_root_journal,
                &root.store,
                &root.claim_id,
            )
            .and_then(|journal| journal.confirmed.as_ref())
            .is_some_and(|(event, _)| {
                event.kind == EngramNamedRootKind::Bound && event.root.same_name(root)
            })
    })
}

pub(crate) fn engram_closing_focus_pending(record: &SessionRecord) -> bool {
    record
        .engram
        .closing_focus_hold
        .as_ref()
        .is_some_and(|hold| {
            hold.publishing
                // A capture that waits for a naming in flight reads no focus;
                // that naming holds its own successor once acknowledged.
                || (record.engram.source_root_bind_owner.is_none()
                    && closing_focus_job_pending(&record.engram, &hold.turn_ref))
        })
}

fn closing_focus_job_pending(state: &EngramSessionState, turn_ref: &str) -> bool {
    state
        .unadmitted_closing_jobs
        .iter()
        .any(|job| job.trace.host_turn_ref == turn_ref && job.terminal_failure.is_none())
}

/// Whether an explicit Resume or Send is refused: the session is idle, its
/// queue is paused, and the ended turn's closing read has not decided the
/// focus. Only the explicit action could start a prompt behind a pause, and
/// it cannot be kept until the read has decided.
pub(crate) fn engram_closing_focus_refuses_explicit_start(record: &SessionRecord) -> bool {
    record.orchestrator_auto_dispatch_blocked
        && !record.runtime_stop_in_progress
        && !matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        )
        && engram_closing_focus_pending(record)
}

/// Whether the session's next opening waits for a predecessor: the durable
/// captures an acknowledged naming waits for, or the ended turn's focus
/// decision.
pub(crate) fn engram_opening_waits_for_predecessor(record: &SessionRecord) -> bool {
    engram_named_selection_capture_pending(record) || engram_closing_focus_pending(record)
}

/// The closing job of `turn_ref` is settled and the focus it discovered is
/// about to be published: the next opening waits for that attempt.
pub(crate) fn mark_closing_focus_publishing(state: &mut EngramSessionState, turn_ref: &str) {
    if let Some(hold) = state
        .closing_focus_hold
        .as_mut()
        .filter(|hold| hold.turn_ref == turn_ref)
    {
        hold.publishing = true;
    }
}

/// Whether a pass of the closing job of `turn_ref` found the focus on
/// another item while a later opening waits for that job.
pub(crate) fn closing_focus_moved(state: &EngramSessionState, turn_ref: &str) -> bool {
    state
        .closing_focus_hold
        .as_ref()
        .is_some_and(|hold| hold.turn_ref == turn_ref && hold.focus_moved)
}

/// Whether the closing job of `turn_ref` may publish a focus, or say that
/// it could not. While the next opening waits for another turn's closing
/// job, it may not: that job's own read decides, and its report is prepared
/// under the association the session has now. The publication after a job
/// ended by a failure (`after_failure`) exists only for the opening that
/// waits for that very job.
pub(crate) fn closing_focus_publication_allowed(
    state: &EngramSessionState,
    turn_ref: &str,
    after_failure: bool,
) -> bool {
    match &state.closing_focus_hold {
        Some(hold) => hold.turn_ref == turn_ref && (!after_failure || hold.publishing),
        None => !after_failure,
    }
}

/// The store refused the session row that carries `refused`, the closing
/// jobs of that row. The hold remembers the job it waits for as that row had
/// it. The refusal alone ends nothing: the observation worker ends the hold
/// only once the store proves to hold no saved copy of that exact job
/// (`release_closing_focus_hold_refused_by_store`).
pub(crate) fn mark_closing_focus_row_refused<'a>(
    state: &mut EngramSessionState,
    refused: impl IntoIterator<Item = &'a EngramRuntimeClosingJob>,
) {
    let Some(hold) = state
        .closing_focus_hold
        .as_mut()
        .filter(|hold| !hold.publishing)
    else {
        return;
    };
    if let Some(job) = refused
        .into_iter()
        .find(|job| job.trace.host_turn_ref == hold.turn_ref)
    {
        hold.refused_job = Some(job.clone());
    }
}

/// Retires the observation worker and ends whichever hold remains, in one
/// step under the state lock: a turn that closes afterwards sets its own hold
/// and starts its own worker, and this one can no longer clear it. Returns
/// whether a hold ended, so the caller opens what waited behind it once the
/// lock is released (`dispatch_after_closing_focus_hold`).
pub(crate) fn retire_closing_focus_worker(state: &mut EngramSessionState) -> bool {
    state.unadmitted_worker_running = false;
    state.closing_focus_hold.take().is_some()
}

impl AppState {
    /// Opens what waited behind an ended hold. A retiring host starts
    /// nothing: its observation worker stops without a closing read, so an
    /// end of the hold then says nothing about the focus, and the prompt
    /// stays queued for the next start.
    pub(crate) fn dispatch_after_closing_focus_hold(&self, session_id: &str) {
        if self
            .runtime_observation_lifetime
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
            || self.host_is_shutting_down()
        {
            return;
        }
        self.dispatch_after_named_predecessor_settlement(session_id);
    }

    /// Ends whichever hold remains and opens what waited behind it: nothing
    /// is left that could decide it.
    pub(crate) fn release_closing_focus_hold(&self, session_id: &str) {
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            if inner.sessions[index]
                .engram
                .closing_focus_hold
                .take()
                .is_none()
            {
                return;
            }
        }
        self.dispatch_after_closing_focus_hold(session_id);
    }

    /// Ends the hold of `turn` from inside that turn's closing pass, which
    /// read the focus unchanged, and has the waiting prompt opened on a
    /// thread of its own. Opening a prompt can wait for the store, and the
    /// report this pass goes on to prepare must not pay for that wait out of
    /// its own budget. Where no such thread can be started the prompt is
    /// opened here, as a release outside a pass does it.
    pub(crate) fn release_closing_focus_hold_unchanged(&self, session_id: &str, turn: &str) {
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let hold = &mut inner.sessions[index].engram.closing_focus_hold;
            if hold.as_ref().is_none_or(|hold| hold.turn_ref != turn) {
                return;
            }
            *hold = None;
        }
        let state = self.clone();
        let session = session_id.to_owned();
        let started =
            self.capture_lifetime
                .spawn_observer("termal-closing-focus-release", move || {
                    #[cfg(test)]
                    state
                        .runtime_observation_lifetime
                        .observe("closing_focus_drain");
                    state.dispatch_after_closing_focus_hold(&session);
                });
        if started.is_err() {
            self.dispatch_after_closing_focus_hold(session_id);
        }
    }

    /// A pass of the closing job of `turn` read the focus and found it on
    /// another item. From here on the hold lasts through that job's passes,
    /// also one that fails before it has read the focus again.
    pub(crate) fn note_closing_focus_moved(&self, session_id: &str, turn: &str) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        if let Some(hold) = inner.sessions[index]
            .engram
            .closing_focus_hold
            .as_mut()
            .filter(|hold| hold.turn_ref == turn)
        {
            hold.focus_moved = true;
        }
    }

    /// Ends a hold whose closing job the store refused to save, and opens
    /// what waited behind it. The observation worker calls this whenever a
    /// row it waits for is not saved, so the refusal of one row cannot keep
    /// the session's prompts queued. The refused job decides by its own
    /// read-back, not by the entry the worker happened to wait for: a saved
    /// copy of that exact job keeps the hold, because the closing read runs
    /// from it, and a job that changed since the refusal has a write of its
    /// own still to come.
    pub(crate) fn release_closing_focus_hold_refused_by_store(&self, session_id: &str) {
        let refused = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let state = &inner.sessions[index].engram;
            let Some(refused) = state
                .closing_focus_hold
                .as_ref()
                .and_then(|hold| hold.refused_job.as_ref())
                .filter(|refused| state.unadmitted_closing_jobs.contains(refused))
            else {
                return;
            };
            refused.clone()
        };
        let saved = runtime_observation_session_entry_is_durable(
            &self.persistence_path,
            session_id,
            "engramUnadmittedClosingJobs",
            &serde_json::to_value(&refused).expect("closing job serializes"),
        );
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let state = &mut inner.sessions[index].engram;
            let Some(hold) = state
                .closing_focus_hold
                .as_mut()
                .filter(|hold| hold.refused_job.as_ref() == Some(&refused))
            else {
                return;
            };
            match saved {
                Ok(true) => {
                    hold.refused_job = None;
                    return;
                }
                Ok(false)
                    if !hold.publishing && state.unadmitted_closing_jobs.contains(&refused) => {}
                // A read-back that failed proves nothing about the row.
                _ => return,
            }
            state.closing_focus_hold = None;
        }
        self.dispatch_after_closing_focus_hold(session_id);
    }

    /// Settles the hold of `turn` after one closing pass. While the job
    /// still has a pass to run, the hold stays: that pass reads the focus,
    /// also after a result that was not installed because the job changed
    /// while the pass ran. Only a pass whose failure was installed on the
    /// job (`pass_failed`) ends it then, and only if no pass of the job has
    /// found the focus moved. Once the job is
    /// terminal or gone, the focus is decided or its publication was
    /// attempted: the hold ends and what waited behind it opens.
    pub(crate) fn settle_closing_focus_hold(
        &self,
        session_id: &str,
        turn: &str,
        pass_failed: bool,
    ) {
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let state = &mut inner.sessions[index].engram;
            let Some(hold) = state
                .closing_focus_hold
                .as_ref()
                .filter(|hold| hold.turn_ref == turn)
            else {
                return;
            };
            if closing_focus_job_pending(state, turn) && (!pass_failed || hold.focus_moved) {
                return;
            }
            state.closing_focus_hold = None;
        }
        self.dispatch_after_closing_focus_hold(session_id);
    }

    /// Whether the session's next opening still waits for the ended turn's
    /// focus decision, for a caller that reports why it started nothing.
    pub(crate) fn closing_focus_is_pending(&self, session_id: &str) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .is_some_and(|index| engram_closing_focus_pending(&inner.sessions[index]))
    }
}
