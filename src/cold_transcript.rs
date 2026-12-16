// Owns which finished delegation children keep no resident transcript, both at
// boot (from a delegation-link prepass, because delegation rows load later)
// and after persistence (from the live delegation inventory), and installing
// a cold child's last window again for operations that read it under the lock.
// Does not own transcript storage, history paging or delegation lifecycle;
// session/history.rs reads the window through its pinned snapshot.

use crate::MessageSequence;
use crate::acceptance::acceptance_card_may_still_change;
use crate::delegations::delegation_is_terminal;
use crate::messages::{
    ResidentMessageBytes, SESSION_IN_MEMORY_MESSAGE_LIMIT, SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
    build_message_positions, detach_retained_session_messages,
    detach_retained_session_messages_with_budget, session_message_count,
    session_needs_interruption_recovery,
};
use crate::persist::PersistedSessionRecord;
use crate::session::{LocalSessionTailWindow, SessionRuntime};
use crate::state::{AppState, PersistRequest, SessionRecord, StateInner};
use crate::test_run::{TestRunCardRef, test_run_card_holds_resident_window};
use crate::wire::{ApiError, DelegationRecord, SessionStatus};
use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap, HashSet};

const TERMINAL_DELEGATION_STATUSES: [&str; 3] = ["completed", "failed", "canceled"];

/// The delegation links that decide whether a child's transcript may be cold.
/// A session is a finished child when it is the child of exactly one terminal
/// delegation and the parent of no delegation that may still read its window:
/// an open one, whose recovery, settlement and card updates read it, or a
/// terminal evaluator whose card a submission in progress or a recorded
/// write still to be projected may rewrite.
#[derive(Default)]
pub(crate) struct DelegationLinkCut {
    child_links: HashMap<String, (usize, bool)>,
    parents: HashSet<String>,
}

impl DelegationLinkCut {
    /// Reads only the link fields of the stored delegation rows before the
    /// deferred inventory loads them, decoding just the failed evaluator rows
    /// whose card may still change. A row that is not valid JSON is skipped:
    /// the inventory quarantines it, so it is no link at runtime either.
    pub(crate) fn load(connection: &rusqlite::Connection) -> Result<Self> {
        let mut statement = connection
            .prepare(
                "SELECT json_extract(value_json, '$.childSessionId'),
                        json_extract(value_json, '$.parentSessionId'),
                        json_extract(value_json, '$.status'),
                        CASE WHEN json_extract(value_json, '$.mode') = 'evaluator'
                                  AND json_extract(value_json, '$.status') = 'failed'
                             THEN value_json END
                 FROM delegations
                 WHERE json_valid(value_json)",
            )
            .context("failed to prepare the delegation link prepass")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .context("failed to query the delegation link prepass")?;
        let mut cut = Self::default();
        for row in rows {
            let (child, parent, status, failed_evaluator) =
                row.context("failed to read a delegation link")?;
            let terminal = status
                .as_deref()
                .is_some_and(|status| TERMINAL_DELEGATION_STATUSES.contains(&status));
            // No submission is in progress before boot. A row that does not
            // decode is quarantined by the inventory, so it is no link.
            let card_may_change = match failed_evaluator {
                Some(json) => match serde_json::from_str::<DelegationRecord>(&json) {
                    Ok(record) => acceptance_card_may_still_change(&record, false),
                    Err(_) => continue,
                },
                None => false,
            };
            cut.add(child, parent, terminal, !terminal || card_may_change);
        }
        Ok(cut)
    }

    /// The same links from loaded records, before they are published, when no
    /// submission can be in progress.
    pub(crate) fn from_records<'a>(
        records: impl IntoIterator<Item = &'a DelegationRecord>,
    ) -> Self {
        let mut cut = Self::default();
        for record in records {
            let terminal = delegation_is_terminal(record.status);
            cut.add(
                Some(record.child_session_id.clone()),
                Some(record.parent_session_id.clone()),
                terminal,
                !terminal || acceptance_card_may_still_change(record, false),
            );
        }
        cut
    }

    fn add(
        &mut self,
        child: Option<String>,
        parent: Option<String>,
        terminal: bool,
        reads_parent: bool,
    ) {
        // A row whose child cannot be read is an ambiguous link for nobody in
        // particular; an unreadable parent cannot make any session a parent.
        if let Some(child) = child {
            let link = self.child_links.entry(child).or_insert((0, true));
            link.0 += 1;
            link.1 &= terminal;
        }
        if let Some(parent) = parent.filter(|_| reads_parent) {
            self.parents.insert(parent);
        }
    }

    pub(crate) fn is_finished_child(&self, session_id: &str) -> bool {
        self.child_links.get(session_id) == Some(&(1, true)) && !self.parents.contains(session_id)
    }

    pub(crate) fn has_open_link(&self, session_id: &str) -> bool {
        self.parents.contains(session_id)
            || self
                .child_links
                .get(session_id)
                .is_some_and(|&(count, all_terminal)| count > 1 || !all_terminal)
    }
}

/// Sessions that own a stored test-run card whose run was still live, so the
/// first scan after a restart may update that card from its transcript: such
/// an owner keeps its tail at boot. An owner whose stored cards are all of
/// terminal runs has nothing running and starts cold; its cards keep their
/// stored terminal flag instead of being re-derived (persist/mod.rs).
pub(crate) fn sessions_with_live_test_run_cards<'a>(
    cards: impl IntoIterator<Item = &'a TestRunCardRef>,
) -> HashSet<String> {
    cards
        .into_iter()
        .filter(|card| !card.terminal)
        .map(|card| card.session_id.clone())
        .collect()
}

fn finished_child_status(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Idle | SessionStatus::Error)
}

/// Boot form: decided from the stored session row and the link prepass.
pub(crate) fn persisted_session_transcript_starts_cold(
    record: &PersistedSessionRecord,
    links: &DelegationLinkCut,
    card_owner_sessions: &HashSet<String>,
) -> bool {
    record.session.parent_delegation_id.is_some()
        && record.remote_id.is_none()
        && finished_child_status(record.session.status)
        && record.queued_prompts.is_empty()
        && record.queued_peer_messages.is_empty()
        && record.engram_unadmitted_active_turn.is_none()
        && record.restart_recovery.is_none()
        && !card_owner_sessions.contains(&record.session.id)
        && links.is_finished_child(&record.session.id)
}

/// What a persistence pass may do with a session's resident transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColdTrimDecision {
    /// A finished child with nothing able to read or amend its window: trim
    /// it to nothing.
    Trim,
    /// A finished child that something transient still holds (an open
    /// file-change grace window, an in-flight capture, a pin, a test-run
    /// card, an unsettled delegation, an evaluator card still to be rewritten
    /// by a submission in progress or a recorded write's projection, or an
    /// unloaded inventory): keep the tail and decide again after a later
    /// persistence pass.
    Retry,
    /// Not a finished child: the ordinary 64-message rule applies.
    Never,
}

/// Process-local state of the cold-transcript rule; never persisted. Both
/// maps hold only ids of sessions that exist when they are inserted, and a
/// recheck drops an id whose session is gone, so they stay bounded by the
/// live session set.
#[derive(Default)]
pub(crate) struct ColdTranscriptState {
    /// Finished children kept at 64 messages by a transient blocker only.
    candidates: BTreeSet<String>,
    /// Sessions whose window an operation reads under the lock, counted.
    pins: HashMap<String, usize>,
}

impl ColdTranscriptState {
    /// Queues sessions for the per-pass recheck. Boot uses it for finished
    /// children that only a stored test-run card keeps resident: removing
    /// that card later mutates no session, so no pass would write them again.
    pub(crate) fn enroll_candidates(&mut self, session_ids: impl IntoIterator<Item = String>) {
        self.candidates.extend(session_ids);
    }

    pub(crate) fn is_candidate(&self, session_id: &str) -> bool {
        self.candidates.contains(session_id)
    }

    pub(crate) fn has_candidates(&self) -> bool {
        !self.candidates.is_empty()
    }

    pub(crate) fn is_pinned(&self, session_id: &str) -> bool {
        self.pins.contains_key(session_id)
    }

    #[cfg(test)]
    pub(crate) fn has_pins(&self) -> bool {
        !self.pins.is_empty()
    }
}

/// Runtime form of the rule on a live record, using the published delegation
/// inventory. A hidden internal session, which visible-session reads cannot
/// serve, keeps its tail.
pub(crate) fn cold_trim_decision(
    inner: &StateInner,
    record: &SessionRecord,
    now: std::time::Instant,
) -> ColdTrimDecision {
    if !(record.is_local_session()
        && !record.hidden
        && record.session.parent_delegation_id.is_some()
        && finished_child_status(record.session.status)
        && matches!(record.runtime, SessionRuntime::None)
        && record.queued_prompts.is_empty()
        && record.queued_peer_messages.is_empty()
        && !session_needs_interruption_recovery(record)
        && record.restart_recovery.is_none())
    {
        return ColdTrimDecision::Never;
    }
    if !inner.delegation_inventory_complete() {
        return ColdTrimDecision::Retry;
    }
    let session_id = record.session.id.as_str();
    let mut child_links = 0;
    let mut settled = true;
    let mut card_pending = false;
    for delegation in &inner.delegations {
        if delegation.parent_session_id == session_id {
            if !delegation_is_terminal(delegation.status) {
                return ColdTrimDecision::Never;
            }
            // Its card is rewritten in this window when a pending submission
            // settles, which pins the window and wakes the recheck when the pin
            // drops (acceptance/evaluation_api.rs), or when the recorded result
            // is refreshed, which queues it (acceptance/evaluation_cards.rs).
            card_pending |= acceptance_card_may_still_change(
                delegation,
                inner
                    .acceptance_evaluation_submissions_in_flight
                    .contains_key(&delegation.id),
            );
            continue;
        }
        if delegation.child_session_id == session_id {
            child_links += 1;
            settled &= delegation_is_terminal(delegation.status);
        }
    }
    if child_links != 1 {
        return ColdTrimDecision::Never;
    }
    let held = !settled
        || card_pending
        || inner.cold_transcripts.pins.contains_key(session_id)
        // A card is updated, deduplicated and expired through its message,
        // terminal or not; the owner stays resident while the index has it.
        || inner
            .test_run_cards
            .values()
            .any(|card| card.session_id == session_id)
        // A late watcher capture may still amend this turn's file-change
        // card: the grace window is open, or a capture holds the tracking.
        || record
            .active_turn_file_change_grace_deadline
            .is_some_and(|deadline| now <= deadline)
        || record
            .file_change_tracking
            .as_ref()
            .is_some_and(|tracking| tracking.has_active_captures());
    if held {
        ColdTrimDecision::Retry
    } else {
        ColdTrimDecision::Trim
    }
}

/// True when a local session's resident window may still be read or amended by
/// id in memory (an unsettled delegation child even while its runtime is still
/// attached, a parent with an open delegation or pending evaluator card, a live
/// unfinished test-run card owner, a pending launcher command card, an active
/// `ColdWindowPin`, an open file-change grace window or capture, or an unloaded
/// delegation inventory). Such sessions keep the count-only tail until those
/// transient holds clear.
fn session_resident_window_held_for_live_work(
    inner: &StateInner,
    record: &SessionRecord,
    now: std::time::Instant,
) -> bool {
    let session_id = record.session.id.as_str();
    if !inner.delegation_inventory_complete()
        || !record.pending_launcher_outputs.is_empty()
        || inner.cold_transcripts.is_pinned(session_id)
        || record
            .active_turn_file_change_grace_deadline
            .is_some_and(|deadline| now <= deadline)
        || record
            .file_change_tracking
            .as_ref()
            .is_some_and(|tracking| tracking.has_active_captures())
        || inner.test_run_cards.iter().any(|(run_id, card)| {
            card.session_id == session_id
                && test_run_card_holds_resident_window(inner, run_id, card)
        })
    {
        return true;
    }
    inner.delegations.iter().any(|delegation| {
        (delegation.child_session_id == session_id && !delegation_is_terminal(delegation.status))
            || (delegation.parent_session_id == session_id
                && (!delegation_is_terminal(delegation.status)
                    || acceptance_card_may_still_change(
                        delegation,
                        inner
                            .acceptance_evaluation_submissions_in_flight
                            .contains_key(&delegation.id),
                    )))
    })
}

impl StateInner {
    /// Queues an existing session for the per-pass recheck, for a change that
    /// may release it without writing the session itself.
    pub(crate) fn enroll_cold_transcript_recheck(&mut self, session_id: &str) {
        if self.find_session_index(session_id).is_some() {
            self.cold_transcripts
                .candidates
                .insert(session_id.to_owned());
        }
    }

    /// The resident `(max_messages, max_bytes)` window a committed persistence
    /// pass keeps for a session at `now`, recording a finished child (or an
    /// oversized local session held by live work) so a later pass can trim it
    /// once the hold clears.
    pub(crate) fn retained_trim_budget_at(
        &mut self,
        index: usize,
        now: std::time::Instant,
    ) -> (usize, usize) {
        let decision = cold_trim_decision(self, &self.sessions[index], now);
        let session_id = self.sessions[index].session.id.clone();
        match decision {
            ColdTrimDecision::Trim => {
                self.cold_transcripts.candidates.remove(&session_id);
                (0, 0)
            }
            ColdTrimDecision::Retry => {
                // Keep enrolled so full cold trim `(0, 0)` still runs once the
                // full-cold blocker clears, while applying the ordinary
                // durable-prefix byte budget when no actionable live work holds
                // the child's resident window.
                self.cold_transcripts.candidates.insert(session_id);
                let resident_bytes = {
                    let record = &mut self.sessions[index];
                    record.resident_message_bytes.sync(&record.session.messages)
                };
                if resident_bytes > SESSION_IN_MEMORY_MESSAGE_MAX_BYTES
                    && !session_resident_window_held_for_live_work(self, &self.sessions[index], now)
                {
                    (
                        SESSION_IN_MEMORY_MESSAGE_LIMIT,
                        SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
                    )
                } else {
                    (SESSION_IN_MEMORY_MESSAGE_LIMIT, usize::MAX)
                }
            }
            ColdTrimDecision::Never => {
                if !self.sessions[index].is_local_session() {
                    self.cold_transcripts.candidates.remove(&session_id);
                    return (SESSION_IN_MEMORY_MESSAGE_LIMIT, usize::MAX);
                }
                let resident_bytes = {
                    let record = &mut self.sessions[index];
                    record.resident_message_bytes.sync(&record.session.messages)
                };
                if resident_bytes <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES {
                    self.cold_transcripts.candidates.remove(&session_id);
                    return (
                        SESSION_IN_MEMORY_MESSAGE_LIMIT,
                        SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
                    );
                }
                if session_resident_window_held_for_live_work(self, &self.sessions[index], now) {
                    self.cold_transcripts.candidates.insert(session_id);
                    (SESSION_IN_MEMORY_MESSAGE_LIMIT, usize::MAX)
                } else {
                    self.cold_transcripts.candidates.remove(&session_id);
                    (
                        SESSION_IN_MEMORY_MESSAGE_LIMIT,
                        SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
                    )
                }
            }
        }
    }

    /// After a committed persistence pass, trims the candidates whose
    /// blockers have cleared and whose state is durable at `watermark`, and
    /// drops those that are gone or no longer finished children. The retired
    /// storage is returned so the caller drops it after releasing the lock.
    #[cfg(test)]
    pub(crate) fn trim_cold_transcript_candidates(
        &mut self,
        watermark: u64,
    ) -> Vec<(MessageSequence, HashMap<String, usize>)> {
        self.trim_cold_transcript_candidates_at(watermark, std::time::Instant::now())
    }

    /// The trim above, deciding every grace window at `now`.
    pub(crate) fn trim_cold_transcript_candidates_at(
        &mut self,
        watermark: u64,
        now: std::time::Instant,
    ) -> Vec<(MessageSequence, HashMap<String, usize>)> {
        let mut retired = Vec::new();
        let candidates = self
            .cold_transcripts
            .candidates
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        for session_id in candidates {
            let Some(index) = self.find_session_index(&session_id) else {
                self.cold_transcripts.candidates.remove(&session_id);
                continue;
            };
            if self.sessions[index].mutation_stamp > watermark {
                // Not durable yet; its own persistence pass decides again.
                continue;
            }
            match cold_trim_decision(self, &self.sessions[index], now) {
                ColdTrimDecision::Retry => {
                    // Stay enrolled for full cold trim `(0, 0)` once the
                    // blocker clears, but still enforce the durable-prefix
                    // byte budget when no actionable live work holds the child.
                    let resident_bytes = {
                        let record = &mut self.sessions[index];
                        record.resident_message_bytes.sync(&record.session.messages)
                    };
                    if resident_bytes > SESSION_IN_MEMORY_MESSAGE_MAX_BYTES
                        && !session_resident_window_held_for_live_work(
                            self,
                            &self.sessions[index],
                            now,
                        )
                    {
                        retired.extend(detach_retained_session_messages_with_budget(
                            &mut self.sessions[index],
                            SESSION_IN_MEMORY_MESSAGE_LIMIT,
                            SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
                        ));
                    }
                }
                ColdTrimDecision::Never => {
                    if !self.sessions[index].is_local_session()
                        || matches!(
                            self.sessions[index].session.status,
                            SessionStatus::Active
                                | SessionStatus::Approval
                                | SessionStatus::Stopping
                        )
                    {
                        self.cold_transcripts.candidates.remove(&session_id);
                    } else {
                        let resident_bytes = {
                            let record = &mut self.sessions[index];
                            record.resident_message_bytes.sync(&record.session.messages)
                        };
                        if resident_bytes <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES {
                            self.cold_transcripts.candidates.remove(&session_id);
                        } else if !session_resident_window_held_for_live_work(
                            self,
                            &self.sessions[index],
                            now,
                        ) {
                            self.cold_transcripts.candidates.remove(&session_id);
                            retired.extend(detach_retained_session_messages_with_budget(
                                &mut self.sessions[index],
                                SESSION_IN_MEMORY_MESSAGE_LIMIT,
                                SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
                            ));
                        }
                    }
                }
                ColdTrimDecision::Trim => {
                    self.cold_transcripts.candidates.remove(&session_id);
                    retired.extend(detach_retained_session_messages(
                        &mut self.sessions[index],
                        0,
                    ));
                }
            }
        }
        retired
    }

    /// Just after the earliest grace window still open at `now`, the instant
    /// the trim decided at: no write may follow it, so the persistence worker
    /// wakes then to recheck the candidate.
    pub(crate) fn cold_transcript_grace_recheck_at(
        &self,
        now: std::time::Instant,
    ) -> Option<std::time::Instant> {
        self.cold_transcripts
            .candidates
            .iter()
            .filter_map(|session_id| self.find_session_index(session_id))
            .filter_map(|index| self.sessions[index].active_turn_file_change_grace_deadline)
            .filter(|deadline| now <= *deadline)
            .min()
            .map(|deadline| deadline + std::time::Duration::from_millis(1))
    }
}

fn release_cold_window_pin(state: &AppState, session_id: &str, enroll_on_release: bool) {
    let Ok(mut inner) = state.inner.lock() else {
        return;
    };
    if enroll_on_release && inner.find_session_index(session_id).is_some() {
        inner
            .cold_transcripts
            .candidates
            .insert(session_id.to_owned());
    }
    let released = match inner.cold_transcripts.pins.get_mut(session_id) {
        Some(count) => {
            *count -= 1;
            *count == 0
        }
        None => false,
    };
    if released {
        inner.cold_transcripts.pins.remove(session_id);
        // Wake one persistence recheck only when a prior trim pass deferred
        // trimming this session or an operation that installed/rechecked a
        // window enrolled it in `candidates`; protect-only pins on ordinary
        // under-budget windows avoid unnecessary all-session planner passes.
        if inner.find_session_index(session_id).is_some()
            && inner.cold_transcripts.candidates.contains(session_id)
        {
            let _ = state.persist_tx.send(PersistRequest::Delta);
        }
    }
}

/// Keeps a session's resident window from being trimmed while an operation
/// that installed it reads it under the lock; released on drop, on every path.
pub(crate) struct ColdWindowPin<'a> {
    state: &'a AppState,
    session_id: String,
    active: bool,
    enroll_on_release: bool,
}

impl Drop for ColdWindowPin<'_> {
    fn drop(&mut self) {
        if self.active {
            release_cold_window_pin(self.state, &self.session_id, self.enroll_on_release);
        }
    }
}

/// Outcome of off-lock cold-window hydration for one or more persisted test-run
/// cards belonging to a session.
pub(crate) enum ColdWindowCardHydration<'a> {
    /// At least one target card fell inside the 64-message SQLite tail and the
    /// window was installed and pinned; `missing_runs` lists any other target
    /// `(run_id, message_id, total_message_count)` proven absent from that tail.
    Installed {
        pin: ColdWindowPin<'a>,
        missing_runs: Vec<(String, String, u32)>,
    },
    /// None of the target cards existed in the 64-message SQLite tail, so the
    /// resident window was left untouched (`message_start_index` unchanged)
    /// and the temporary pin was released without spurious persistence wakes.
    BeyondTail {
        missing_runs: Vec<(String, String, u32)>,
    },
}

/// Owned counterpart of [`ColdWindowPin`] for background lifecycle windows
/// (such as Codex's post-turn completion grace period) that outlive a borrow
/// of `AppState`. Released on drop and wakes one persistence recheck.
pub(crate) struct OwnedColdWindowPin {
    state: AppState,
    session_id: String,
}

impl Drop for OwnedColdWindowPin {
    fn drop(&mut self) {
        release_cold_window_pin(&self.state, &self.session_id, false);
    }
}

/// Classifies failures during off-lock cold-window hydration so callers can
/// distinguish a retryable in-memory mutation race from a durable history read
/// failure (which can also report HTTP 409 for a missing persisted position).
pub(crate) enum ColdWindowHydrationError {
    InstallConflict(ApiError),
    HistoryReadFailed(ApiError),
}

impl ColdWindowHydrationError {
    pub(crate) fn into_api_error(self) -> ApiError {
        match self {
            Self::InstallConflict(err) | Self::HistoryReadFailed(err) => err,
        }
    }
}

impl AppState {
    /// For a visible local session whose resident window is shorter than the
    /// one a settled turn is read from, reads that window from SQLite.
    /// Otherwise the resident window is current and nothing is read.
    pub(crate) fn read_cold_session_window(
        &self,
        session_id: &str,
    ) -> Result<Option<LocalSessionTailWindow>, ApiError> {
        let cold = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_visible_session_index(session_id)
                .map(|index| &inner.sessions[index])
                .is_some_and(|record| {
                    record.is_local_session()
                        && record.session.messages.len()
                            < SESSION_IN_MEMORY_MESSAGE_LIMIT
                                .min(session_message_count(record) as usize)
                })
        };
        if !cold {
            return Ok(None);
        }
        #[cfg(test)]
        TEST_COLD_WINDOW_READS.with(|count| count.set(count.get() + 1));
        self.read_local_session_tail_window(session_id, SESSION_IN_MEMORY_MESSAGE_LIMIT)
            .map(Some)
    }

    /// Before loaded delegation records are published, reads the windows of
    /// the sessions that are cold although those records give them an open
    /// link (a child of a live delegation, or a parent that one may still
    /// read). Boot's prepass
    /// read the same rows, so this is normally empty; recovery and parent
    /// card updates must still never meet a cold window.
    pub(crate) fn read_windows_for_open_links(
        &self,
        records: &[DelegationRecord],
    ) -> Result<Vec<(String, LocalSessionTailWindow)>, ApiError> {
        let links = DelegationLinkCut::from_records(records);
        let cold_with_open_links = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .sessions
                .iter()
                .filter(|record| {
                    record.is_local_session()
                        && record.session.messages.len()
                            < SESSION_IN_MEMORY_MESSAGE_LIMIT
                                .min(session_message_count(record) as usize)
                        && (links.has_open_link(&record.session.id)
                            || (record.session.parent_delegation_id.is_some()
                                && !links.is_finished_child(&record.session.id)))
                })
                .map(|record| record.session.id.clone())
                .collect::<Vec<_>>()
        };
        cold_with_open_links
            .into_iter()
            .map(|session_id| {
                self.read_local_session_tail_window(&session_id, SESSION_IN_MEMORY_MESSAGE_LIMIT)
                    .map(|window| (session_id, window))
            })
            .collect()
    }

    /// Makes a cold session's last window resident again, as it was before it
    /// went cold, for an operation that reads it under the state lock. The
    /// window is installed only for the record version it was read from. No
    /// persistence pass trims it while the returned pin lives; afterwards the
    /// usual rule applies again.
    pub(crate) fn hydrate_cold_session_window(
        &self,
        session_id: &str,
    ) -> Result<ColdWindowPin<'_>, ApiError> {
        // Pin first, so no persistence pass trims the window between the
        // read, the install and the operation's last recheck.
        let pin = self.pin_cold_session_window(session_id);
        self.finish_cold_session_window_hydration(session_id, pin)
    }

    /// Completes hydration for a session whose resident window is already
    /// pinned by the caller. Drops the state lock before propagating any
    /// install conflict so `pin` can release without re-locking `self.inner`.
    pub(crate) fn finish_cold_session_window_hydration<'a>(
        &'a self,
        session_id: &str,
        pin: ColdWindowPin<'a>,
    ) -> Result<ColdWindowPin<'a>, ApiError> {
        self.finish_cold_session_window_hydration_classified(session_id, pin)
            .map_err(ColdWindowHydrationError::into_api_error)
    }

    /// Like `finish_cold_session_window_hydration`, but distinguishes a
    /// retryable in-memory install race (`InstallConflict`) from a durable
    /// history read failure (`HistoryReadFailed`, including a persisted
    /// position gap that also reports HTTP 409).
    pub(crate) fn finish_cold_session_window_hydration_classified<'a>(
        &'a self,
        session_id: &str,
        pin: ColdWindowPin<'a>,
    ) -> Result<ColdWindowPin<'a>, ColdWindowHydrationError> {
        if let Some(window) = self
            .read_cold_session_window(session_id)
            .map_err(ColdWindowHydrationError::HistoryReadFailed)?
        {
            #[cfg(test)]
            if let Some(hook) =
                TEST_BEFORE_INSTALL_COLD_WINDOW.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            let installed = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                match inner.find_session_index(session_id) {
                    Some(index) => {
                        let res =
                            install_cold_session_window(&mut inner.sessions[index], window);
                        if res.is_ok() {
                            inner
                                .cold_transcripts
                                .candidates
                                .insert(session_id.to_owned());
                        }
                        res
                    }
                    None => Ok(()),
                }
            };
            installed.map_err(ColdWindowHydrationError::InstallConflict)?;
        }
        Ok(pin)
    }

    /// Completes off-lock cold-window hydration for a session's target test-run
    /// cards (`(run_id, message_id)`). Checks whether any target message sits
    /// inside the read 64-message tail BEFORE installing the window: when none
    /// does, leaves `message_start_index` unchanged, disarms the pin without
    /// spurious persistence wakes, and reports the proven out-of-tail misses.
    pub(crate) fn hydrate_cold_session_window_for_cards<'a>(
        &'a self,
        session_id: &str,
        mut pin: ColdWindowPin<'a>,
        targets: &[(String, String)],
    ) -> Result<ColdWindowCardHydration<'a>, ApiError> {
        let Some(window) = self.read_cold_session_window(session_id)? else {
            return Ok(ColdWindowCardHydration::Installed {
                pin,
                missing_runs: Vec::new(),
            });
        };
        #[cfg(test)]
        if let Some(hook) = TEST_BEFORE_INSTALL_COLD_WINDOW.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        let found_any = targets.iter().any(|(_, message_id)| {
            window
                .messages
                .iter()
                .any(|message| message.id() == message_id)
        });
        let outcome = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                self.disarm_cold_window_pin_locked(&mut inner, &mut pin);
                return Ok(ColdWindowCardHydration::BeyondTail {
                    missing_runs: Vec::new(),
                });
            };
            let count = session_message_count(&inner.sessions[index]);
            let count_usize = count as usize;
            if inner.sessions[index].mutation_stamp != window.session_mutation_stamp
                || window.start_index + window.messages.len() != count_usize
                || window.start_index > inner.sessions[index].message_start_index
            {
                Err(ApiError::conflict(
                    "the session changed while its transcript window was read; retry",
                ))
            } else {
                let covers_full_tail =
                    window.messages.len() == SESSION_IN_MEMORY_MESSAGE_LIMIT.min(count_usize);
                let missing_runs = if covers_full_tail {
                    targets
                        .iter()
                        .filter(|(_, message_id)| {
                            !window
                                .messages
                                .iter()
                                .any(|message| message.id() == message_id)
                        })
                        .map(|(run_id, message_id)| (run_id.clone(), message_id.clone(), count))
                        .collect()
                } else {
                    Vec::new()
                };
                if found_any {
                    let res = install_cold_session_window(&mut inner.sessions[index], window);
                    if res.is_ok() {
                        inner
                            .cold_transcripts
                            .candidates
                            .insert(session_id.to_owned());
                    }
                    res.map(|()| (true, missing_runs))
                } else {
                    self.disarm_cold_window_pin_locked(&mut inner, &mut pin);
                    Ok((false, missing_runs))
                }
            }
        };
        match outcome? {
            (true, missing_runs) => Ok(ColdWindowCardHydration::Installed { pin, missing_runs }),
            (false, missing_runs) => Ok(ColdWindowCardHydration::BeyondTail { missing_runs }),
        }
    }

    fn disarm_cold_window_pin_locked(&self, inner: &mut StateInner, pin: &mut ColdWindowPin<'_>) {
        if !pin.active {
            return;
        }
        pin.active = false;
        let released = match inner.cold_transcripts.pins.get_mut(&pin.session_id) {
            Some(count) => {
                *count -= 1;
                *count == 0
            }
            None => false,
        };
        if released {
            inner.cold_transcripts.pins.remove(&pin.session_id);
            // Only wake persistence if the session was ALREADY a trim candidate
            // (e.g. a concurrent trim hit our temporary pin during SQLite read).
            if inner.cold_transcripts.is_candidate(&pin.session_id) {
                let _ = self.persist_tx.send(PersistRequest::Delta);
            }
        }
    }

    fn pin_cold_session_window(&self, session_id: &str) -> ColdWindowPin<'_> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        self.pin_cold_session_window_locked(&mut inner, session_id)
    }

    pub(crate) fn pin_cold_session_window_owned(&self, session_id: &str) -> OwnedColdWindowPin {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        *inner
            .cold_transcripts
            .pins
            .entry(session_id.to_owned())
            .or_insert(0) += 1;
        OwnedColdWindowPin {
            state: self.clone(),
            session_id: session_id.to_owned(),
        }
    }

    /// Wakes one persistence recheck when removing the final pending launcher
    /// output releases a deferred over-budget candidate, matching
    /// `ColdWindowPin` drop. No wake on partial or duplicate removal, and never
    /// forces an unpersisted trim.
    pub(crate) fn wake_cold_transcript_after_launcher_release_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        removed_any: bool,
    ) {
        if !removed_any {
            return;
        }
        let Some(record) = inner.sessions.get(index) else {
            return;
        };
        if !record.pending_launcher_outputs.is_empty() || !record.is_local_session() {
            return;
        }
        let session_id = record.session.id.clone();
        if inner.cold_transcripts.is_candidate(&session_id) {
            inner.cold_transcripts.candidates.insert(session_id);
            let _ = self.persist_tx.send(PersistRequest::Delta);
        }
    }

    /// The pin above, taken under the state lock the caller holds, for an
    /// operation that releases that lock before it reads the window.
    pub(crate) fn pin_cold_session_window_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
    ) -> ColdWindowPin<'_> {
        self.pin_cold_session_window_with_enroll_locked(inner, session_id, true)
    }

    /// Like [`Self::pin_cold_session_window_locked`], but only protects an
    /// already-resident window: releasing the pin wakes persistence only when a
    /// concurrent trim pass deferred trimming that session into `candidates`.
    pub(crate) fn pin_cold_session_window_protect_only_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
    ) -> ColdWindowPin<'_> {
        self.pin_cold_session_window_with_enroll_locked(inner, session_id, false)
    }

    fn pin_cold_session_window_with_enroll_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
        enroll_on_release: bool,
    ) -> ColdWindowPin<'_> {
        *inner
            .cold_transcripts
            .pins
            .entry(session_id.to_owned())
            .or_insert(0) += 1;
        ColdWindowPin {
            state: self,
            session_id: session_id.to_owned(),
            active: true,
            enroll_on_release,
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_COLD_WINDOW_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_BEFORE_INSTALL_COLD_WINDOW:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Replaces a session's resident window with a window read from SQLite that
/// ends where the transcript ends. Resident bodies were authoritative in that
/// read, so nothing newer is lost; a different record version is refused.
pub(crate) fn install_cold_session_window(
    record: &mut SessionRecord,
    window: LocalSessionTailWindow,
) -> Result<(), ApiError> {
    let count = session_message_count(record) as usize;
    if record.mutation_stamp != window.session_mutation_stamp
        || window.start_index + window.messages.len() != count
        || window.start_index > record.message_start_index
    {
        return Err(ApiError::conflict(
            "the session changed while its transcript window was read; retry",
        ));
    }
    let prepended = record.message_start_index - window.start_index;
    // Direct field access: the bodies are already durable, so installing
    // them is not a mutation to persist or publish.
    record.message_start_index = window.start_index;
    record.session.messages = window.messages.into();
    record.message_positions = build_message_positions(&record.session.messages);
    record.resident_message_bytes = ResidentMessageBytes::from_messages(&record.session.messages);
    if !record.session.messages.is_empty() {
        record.transcript_fully_cold = false;
    }
    record.session.messages_loaded = window.start_index == 0;
    if prepended > 0
        && let Some(start) = record.active_turn_start_message_count.as_mut()
    {
        *start = start.saturating_add(prepended);
    }
    Ok(())
}

/// Puts a session into the cold shape: the whole transcript is durable, its
/// count is kept, and nothing of it is resident.
pub(crate) fn start_persisted_session_cold(record: &mut PersistedSessionRecord) {
    let total = record.session.message_count as usize;
    record.message_start_index = total;
    record.session.messages = MessageSequence::default();
    record.session.messages_loaded = total == 0;
    record.transcript_fully_cold = total > 0;
}
