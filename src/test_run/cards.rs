// The test-run card (docs/features/test-runs.md, slice 2 "The test-run card"):
// a persisted `testRun` message in the owner session's transcript that the host
// creates when the index first sees a run and updates in place from the index.
//
// Owns: the card wire types (TestRunCardSnapshot and friends), the persisted
// card map entry and the epoch, the snapshot builder with its byte budgets,
// the failure excerpt read from results.json, the rule for when a card is
// created, and applying card creation and updates to transcripts under the
// state lock. Also the durable epoch at boot.
//
// Does not own: reading run directories (disk.rs), the index and its
// rescan (index.rs, which calls into this file), run waits, or rendering
// (ui/, Termal::Codex). A card whose message has left the session's in-memory
// transcript window is not updated by this changeset (see the doc's Card
// updates section).
//
// New module, not split from another file.

use crate::messages::{
    cached_message_index_on_record, global_message_index, message_index_on_record,
    push_message_on_record, session_message_count,
};
use crate::persist::{PersistFence, PersistFenceTarget, PersistFenceWaiter};
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{AppState, PersistRequest, StateInner};
#[cfg(test)]
use crate::test_run::history_probe::TEST_HISTORY_EXCERPT;
use crate::test_run::phase_trace::TestRunTracePersistence;
use crate::test_run::{
    TestRunDirAdmission, TestRunJson, test_run_check_dir_admission, test_run_diagnostics,
    test_run_read_json, test_run_str, test_run_truncate, test_run_valid_stage_name,
};
use crate::test_run::{
    TestRunEntry, TestRunPreset, TestRunStageState, TestRunStageSummary, TestRunState,
    TestRunUnknownReason,
};
use crate::turns::{make_preview, stamp_now};
use crate::wire::{Author, DeltaEvent, Message, SessionStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path as FsPath;
use std::time::Duration;

/// The card message's `schemaVersion`.
const TEST_RUN_CARD_SCHEMA_VERSION: u32 = 1;
/// The serialized core of a snapshot is never cut; a run whose core exceeds
/// this gets no card.
const TEST_RUN_CARD_CORE_MAX_BYTES: usize = 10 * 1024;
/// The optional part is filled in a fixed order within this budget.
const TEST_RUN_CARD_OPTIONAL_MAX_BYTES: usize = 8 * 1024;
/// A failure excerpt is cut to this many bytes at a character boundary.
pub(crate) const TEST_RUN_CARD_EXCERPT_MAX_BYTES: usize = 4 * 1024;
/// A run already terminal at first sight still gets a card when it started at
/// most this long before: a short focused run that ended between two rescans.
const TEST_RUN_CARD_LATE_SIGHT_WINDOW: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunCardUnknownReason {
    ProcessGone,
    ResultsUnreadable,
    NoPid,
    HeartbeatStale,
    /// The run left the index before a terminal result.
    NotIndexed,
}

impl From<TestRunUnknownReason> for TestRunCardUnknownReason {
    fn from(reason: TestRunUnknownReason) -> Self {
        match reason {
            TestRunUnknownReason::ProcessGone => Self::ProcessGone,
            TestRunUnknownReason::ResultsUnreadable => Self::ResultsUnreadable,
            TestRunUnknownReason::NoPid => Self::NoPid,
            TestRunUnknownReason::HeartbeatStale => Self::HeartbeatStale,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunCardFailurePhase {
    Stage,
    Preflight,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunCardFailure {
    pub(crate) phase: TestRunCardFailurePhase,
    /// The first failing stage or preflight check.
    pub(crate) name: String,
    /// Its diagnostics text, at most 4 KiB.
    pub(crate) excerpt: String,
    pub(crate) truncated: bool,
}

/// What a card shows, read only from here by the renderer. It has no volatile
/// field (no detail version, no elapsed time), so an unchanged run never
/// rewrites it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunCardSnapshot {
    // Core: never cut.
    pub(crate) run_id: String,
    pub(crate) worktree: String,
    pub(crate) run_dir: String,
    pub(crate) preset: TestRunPreset,
    pub(crate) detached: Option<bool>,
    pub(crate) state: TestRunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unknown_reason: Option<TestRunCardUnknownReason>,
    pub(crate) interrupted: bool,
    pub(crate) current_stage: Option<String>,
    pub(crate) started_at: Option<String>,
    pub(crate) ended_at: Option<String>,
    pub(crate) exit_code: Option<i64>,
    // Optional part: filled in priority order within its budget.
    pub(crate) stages: Vec<TestRunStageSummary>,
    pub(crate) stages_omitted: usize,
    pub(crate) error: Option<String>,
    pub(crate) error_truncated: bool,
    pub(crate) failure: Option<TestRunCardFailure>,
    pub(crate) command: Option<Vec<String>>,
    pub(crate) command_truncated: bool,
}

impl TestRunCardSnapshot {
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(self.state, TestRunState::Passed | TestRunState::Failed)
    }
}

/// Where a run's card lives, persisted in the `testRunCards` map by run id.
/// The transcript stays the render source; boot never scans transcripts.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunCardRef {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    /// Whether the stored snapshot is terminal. A card that is not is
    /// checked after every scan and keeps its run in the index.
    #[serde(default)]
    pub(crate) terminal: bool,
    /// The `detailVersion` the stored failure excerpt was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failure_detail_version: Option<String>,
}

/// When this host process first saw a run.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TestRunFirstSight {
    pub(crate) at: chrono::DateTime<chrono::Utc>,
    non_terminal: bool,
}

fn test_run_card_json_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

pub(crate) fn test_run_card_cut(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    (test_run_truncate(text, max), true)
}

/// A run's card snapshot, or `None` when its core alone exceeds 10 KiB (only
/// possible with heavily escaped paths). The optional part is filled in the
/// contract's fixed order, so the same run always gives the same snapshot:
/// the failed and the running stage, `error`, `failure` (its excerpt cut to
/// fit), `command` whole or not at all, then the other stages in plan order.
pub(crate) fn test_run_card_snapshot(
    entry: &TestRunEntry,
    failure: Option<TestRunCardFailure>,
) -> Option<TestRunCardSnapshot> {
    let summary = &entry.summary;
    let mut snapshot = TestRunCardSnapshot {
        run_id: summary.run_id.clone(),
        worktree: summary.worktree.clone(),
        run_dir: summary.run_dir.clone(),
        preset: summary.preset,
        detached: summary.detached,
        state: summary.state,
        unknown_reason: summary
            .unknown_reason
            .filter(|_| summary.state == TestRunState::Unknown)
            .map(TestRunCardUnknownReason::from),
        interrupted: summary.interrupted,
        current_stage: summary.current_stage.clone(),
        started_at: summary.started_at.clone(),
        ended_at: summary.ended_at.clone(),
        exit_code: summary.exit_code,
        stages: Vec::new(),
        stages_omitted: 0,
        error: None,
        error_truncated: false,
        failure: None,
        command: None,
        command_truncated: false,
    };
    let core = test_run_card_json_len(&snapshot);
    if core > TEST_RUN_CARD_CORE_MAX_BYTES {
        return None;
    }
    let fits = |snapshot: &TestRunCardSnapshot| {
        test_run_card_json_len(snapshot).saturating_sub(core) <= TEST_RUN_CARD_OPTIONAL_MAX_BYTES
    };
    let plan = &summary.stages;
    let mut kept = vec![false; plan.len()];
    let place = |snapshot: &mut TestRunCardSnapshot, kept: &[bool]| {
        snapshot.stages = plan
            .iter()
            .zip(kept)
            .filter(|(_, keep)| **keep)
            .map(|(stage, _)| stage.clone())
            .collect();
    };

    // 1. The failed stage and the running stage.
    for (index, stage) in plan.iter().enumerate() {
        if matches!(
            stage.state,
            TestRunStageState::Failed | TestRunStageState::Running
        ) {
            kept[index] = true;
            place(&mut snapshot, &kept);
            if !fits(&snapshot) {
                kept[index] = false;
                place(&mut snapshot, &kept);
            }
        }
    }
    // 2. The error, measured against the original results.json error.
    let original_error_truncated = entry
        .disk
        .results
        .as_ref()
        .is_some_and(|results| results.error_truncated);
    if let Some(error) = summary.error.clone() {
        snapshot.error = Some(error);
        snapshot.error_truncated = original_error_truncated;
        if !fits(&snapshot) {
            snapshot.error = None;
            snapshot.error_truncated = true;
        }
    }
    // 3. The failure, terminal failed runs only; the excerpt is cut to fit.
    if let Some(mut failure) = failure.filter(|_| summary.state == TestRunState::Failed) {
        let full_excerpt = failure.excerpt.clone();
        snapshot.failure = Some(failure.clone());
        if !fits(&snapshot) {
            // Find the longest prefix that fits, by halving.
            let (mut low, mut high) = (0, full_excerpt.len());
            while low < high {
                let mid = (low + high).div_ceil(2);
                failure.excerpt = test_run_truncate(&full_excerpt, mid);
                snapshot.failure = Some(failure.clone());
                if fits(&snapshot) {
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            failure.excerpt = test_run_truncate(&full_excerpt, low);
            failure.truncated = true;
            snapshot.failure = Some(failure);
            if !fits(&snapshot) {
                snapshot.failure = None;
            }
        }
    }
    // 4. The command, whole or not at all.
    snapshot.command_truncated = summary.command_truncated;
    if let Some(command) = summary.command.clone() {
        snapshot.command = Some(command);
        if !fits(&snapshot) {
            snapshot.command = None;
            snapshot.command_truncated = true;
        }
    }
    // 5. The other stages in plan order; the first that does not fit ends
    // the list, and every stage left out is counted.
    for index in 0..plan.len() {
        if kept[index] {
            continue;
        }
        kept[index] = true;
        place(&mut snapshot, &kept);
        if !fits(&snapshot) {
            kept[index] = false;
            place(&mut snapshot, &kept);
            break;
        }
    }
    snapshot.stages_omitted = kept.iter().filter(|keep| !**keep).count();
    Some(snapshot)
}

/// One read of a failed run's first failure.
#[derive(Clone, Debug)]
pub(crate) enum TestRunCardFailureRead {
    /// results.json was read: the digest of the bytes read (the version the
    /// excerpt belongs to) and the failure found in them, if any.
    Read {
        digest: String,
        failure: Option<TestRunCardFailure>,
    },
    /// results.json could not be read whole or parsed this time (a
    /// replacement race, a file over the read limit, or run-directory
    /// admission returning `Rejected` or `Inconclusive`). Never recorded as
    /// an answer: the card keeps its previous excerpt and the read is retried.
    Unavailable,
}

/// The first failure of a terminal failed run, read from its results.json
/// with the detail route's 1 MiB guard: the first failing stage, else the
/// first failing preflight check. Its diagnostics text is cut to 4 KiB.
pub(crate) fn test_run_card_failure(run_dir: &FsPath) -> TestRunCardFailureRead {
    let failure = test_run_failure_read(run_dir, TEST_RUN_CARD_EXCERPT_MAX_BYTES);
    #[cfg(test)]
    TEST_HISTORY_EXCERPT.with(|slot| {
        if let Some(observe) = slot.borrow_mut().as_mut() {
            observe(run_dir, &failure);
        }
    });
    failure
}

/// `test_run_card_failure` with the diagnostics cut to `max_excerpt` bytes:
/// a run wait's resume prompt allows more than a card (waits.rs).
pub(crate) fn test_run_failure_read(
    run_dir: &FsPath,
    max_excerpt: usize,
) -> TestRunCardFailureRead {
    if !matches!(
        test_run_check_dir_admission(run_dir),
        TestRunDirAdmission::Admitted
    ) {
        return TestRunCardFailureRead::Unavailable;
    }
    let TestRunJson::Parsed(results, digest, _) = test_run_read_json(&run_dir.join("results.json"))
    else {
        return TestRunCardFailureRead::Unavailable;
    };
    let failed = |key: &str, phase: TestRunCardFailurePhase| {
        results
            .get(key)
            .and_then(Value::as_array)?
            .iter()
            .find(|item| match phase {
                TestRunCardFailurePhase::Stage => {
                    item.get("state").and_then(Value::as_str) == Some("failed")
                }
                TestRunCardFailurePhase::Preflight => item
                    .get("code")
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code != 0),
            })
            .and_then(|item| {
                let name =
                    test_run_str(item, "name").filter(|name| test_run_valid_stage_name(name))?;
                let diagnostics = test_run_diagnostics(item.get("diagnostics"));
                let (excerpt, cut) = test_run_card_cut(
                    diagnostics
                        .as_ref()
                        .map_or("", |diagnostics| &diagnostics.text),
                    max_excerpt,
                );
                Some(TestRunCardFailure {
                    phase,
                    name,
                    excerpt,
                    truncated: cut || diagnostics.is_some_and(|diagnostics| diagnostics.truncated),
                })
            })
    };
    let failure = failed("stages", TestRunCardFailurePhase::Stage)
        .or_else(|| failed("preflight", TestRunCardFailurePhase::Preflight));
    TestRunCardFailureRead::Read { digest, failure }
}

/// A one-line preview for the session list and sidebar.
pub(crate) fn test_run_card_preview_text(run: &TestRunCardSnapshot) -> String {
    let preset = match run.preset {
        TestRunPreset::Full => "full",
        TestRunPreset::Focused => "focused",
        TestRunPreset::Live => "live",
    };
    let state = match run.state {
        TestRunState::Running => "running",
        TestRunState::Passed => "passed",
        TestRunState::Failed => "failed",
        TestRunState::Unknown => "unknown",
    };
    make_preview(&format!("Test run ({preset}): {state}"))
}

/// An RFC 3339 time as the launcher writes it, or `None`.
fn test_run_card_time(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&chrono::Utc))
}

/// Whether a run seen by this index gets a card now: its start is known and
/// at or after the epoch, and it was not terminal at first sight or started
/// at most 10 minutes before it. The owner is checked by the caller.
fn test_run_card_eligible(
    started_at: Option<&str>,
    epoch: &str,
    first_sight: TestRunFirstSight,
) -> bool {
    let (Some(started), Some(epoch)) = (
        started_at.and_then(test_run_card_time),
        test_run_card_time(epoch),
    ) else {
        return false;
    };
    started >= epoch
        && (first_sight.non_terminal || started >= first_sight.at - TEST_RUN_CARD_LATE_SIGHT_WINDOW)
}

/// A card delta to publish once its revision is allocated.
pub(crate) enum TestRunCardDelta {
    Created {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        message: Message,
        preview: String,
        status: SessionStatus,
        session_mutation_stamp: u64,
        session_seq: u64,
    },
    Updated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        preview: String,
        session_mutation_stamp: u64,
        session_seq: u64,
        run: TestRunCardSnapshot,
    },
}

impl TestRunCardDelta {
    pub(crate) fn into_event(self, revision: u64, local_instance_id: &str) -> DeltaEvent {
        match self {
            Self::Created {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => DeltaEvent::MessageCreated {
                revision,
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_queue: None,
                session_mutation_stamp: Some(session_mutation_stamp),
                session_seq: Some(session_seq),
                body_seq_epoch: Some(local_instance_id.to_owned()),
            },
            Self::Updated {
                session_id,
                message_id,
                message_index,
                message_count,
                preview,
                session_mutation_stamp,
                session_seq,
                run,
            } => DeltaEvent::TestRunCardUpdated {
                revision,
                session_id,
                message_id,
                message_index,
                message_count,
                preview,
                session_mutation_stamp: Some(session_mutation_stamp),
                session_seq: Some(session_seq),
                body_seq_epoch: Some(local_instance_id.to_owned()),
                run,
            },
        }
    }
}

/// Appends a new card to its owner's transcript and records it in the map.
/// `None` when the owner cannot hold one: gone, internal, or a remote proxy,
/// whose transcript the remote owns.
pub(crate) fn create_test_run_card_locked(
    inner: &mut StateInner,
    owner_session_id: &str,
    snapshot: TestRunCardSnapshot,
    failure_detail_version: Option<String>,
) -> Option<TestRunCardDelta> {
    let index = inner.find_visible_session_index(owner_session_id)?;
    if inner.sessions[index].remote_id.is_some() {
        return None;
    }
    let message_id = inner.next_message_id();
    let run_id = snapshot.run_id.clone();
    let terminal = snapshot.is_terminal();
    let message = Message::TestRun {
        id: message_id.clone(),
        timestamp: stamp_now(),
        author: Author::System,
        schema_version: TEST_RUN_CARD_SCHEMA_VERSION,
        run: snapshot,
    };
    let record = inner
        .session_mut_by_index(index)
        .expect("session index should be valid");
    if let Some(preview) = message.preview_text() {
        record.session.preview = preview;
    }
    let local_index = push_message_on_record(record, message.clone());
    let session_seq = record.next_body_delta_seq(&message_id);
    let delta = TestRunCardDelta::Created {
        session_id: record.session.id.clone(),
        message_id: message_id.clone(),
        message_index: global_message_index(record, local_index),
        message_count: session_message_count(record),
        message,
        preview: record.session.preview.clone(),
        status: record.session.status,
        session_mutation_stamp: record.mutation_stamp,
        session_seq,
    };
    let stamp_before = inner.test_run_cards.stamp();
    let replaced = inner.test_run_cards.insert(
        run_id.clone(),
        TestRunCardRef {
            session_id: owner_session_id.to_owned(),
            message_id,
            terminal,
            failure_detail_version,
        },
    );
    let stamp_after = inner.test_run_cards.stamp();
    inner.test_runs.note_card_inserted(
        stamp_before,
        stamp_after,
        &run_id,
        owner_session_id,
        terminal,
        replaced.as_ref(),
    );
    Some(delta)
}

/// What an existing card's lookup found.
enum TestRunCardLookup {
    /// The card's message, in the session's in-memory window.
    Resident(TestRunCardSnapshot),
    /// The session exists, but the message is outside its in-memory window.
    Cold,
    /// The session or the message is gone.
    Gone,
}

/// Actionable card work left over after `sync_test_run_cards_traced_locked`,
/// used to keep the unchanged-scan fast commit active for stable orphan cards
/// (`Unknown(NotIndexed)`), cold-transcript cards, and recent terminal cards
/// still within their late-sight retention window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestRunPendingCardWork {
    pub(crate) immediate: bool,
    pub(crate) earliest_cleanup_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl TestRunPendingCardWork {
    pub(crate) fn is_due(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.immediate
            || self
                .earliest_cleanup_at
                .is_some_and(|cleanup_at| now >= cleanup_at)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RUN_CARD_LINEAR_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of indexed entries visited by `sync_test_run_cards_*_traced_locked`
    /// under `StateInner`.
    pub(crate) static TEST_RUN_CARD_SYNC_ENTRIES_VISITED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of non-terminal unindexed/orphan cards visited by
    /// `sync_unindexed_cards_locked` or `test_run_cards_pending_work` under
    /// `StateInner`.
    pub(crate) static TEST_RUN_ORPHAN_CARD_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of excerpt-pending cards probed by `test_run_cards_pending_work`
    /// under `StateInner`.
    pub(crate) static TEST_RUN_PENDING_EXCERPT_PROBES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn dirty_owner_bucket_card_ids(
    inner: &StateInner,
    by_owner: &HashMap<String, HashSet<String>>,
    owner_by_run: &HashMap<String, String>,
) -> Vec<String> {
    if by_owner.is_empty() {
        return Vec::new();
    }
    let hot = &inner.test_runs.hot_session_workdirs_cache;
    if !inner.test_runs.settled_orphan_epochs_valid || !hot.is_fresh_for(&inner.sessions.stamp()) {
        return owner_by_run.keys().cloned().collect();
    }
    let mut changed_owners = HashSet::<String>::new();
    match hot
        .identity_deltas
        .keys_since(inner.test_runs.settled_orphan_identity_dirty)
    {
        Ok(None) => {}
        Ok(Some(ids)) => changed_owners.extend(ids),
        Err(()) => {
            return owner_by_run.keys().cloned().collect();
        }
    }
    match hot
        .transcript_deltas
        .keys_since(inner.test_runs.settled_orphan_transcript_dirty)
    {
        Ok(None) => {}
        Ok(Some(ids)) => changed_owners.extend(ids),
        Err(()) => {
            return owner_by_run.keys().cloned().collect();
        }
    }
    let mut out = Vec::new();
    for owner in changed_owners {
        if let Some(runs) = by_owner.get(&owner) {
            out.extend(runs.iter().cloned());
        }
    }
    out
}

fn dirty_settled_orphan_card_ids(inner: &StateInner) -> Vec<String> {
    dirty_owner_bucket_card_ids(
        inner,
        &inner.test_runs.settled_orphan_cards_by_owner,
        &inner.test_runs.settled_orphan_owner_by_run,
    )
}

fn dirty_cold_excerpt_card_ids(inner: &StateInner) -> Vec<String> {
    dirty_owner_bucket_card_ids(
        inner,
        &inner.test_runs.cold_excerpt_cards_by_owner,
        &inner.test_runs.cold_excerpt_owner_by_run,
    )
}

fn record_settled_orphan_epochs_locked(inner: &mut StateInner, now: chrono::DateTime<chrono::Utc>) {
    let mut hot_session_cache = std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
    hot_session_cache.refresh_if_needed(inner, now);
    let identity_epoch = hot_session_cache.identity_deltas.epoch();
    let transcript_epoch = hot_session_cache.transcript_deltas.epoch();
    inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
    inner.test_runs.settled_orphan_epochs_valid = true;
    inner.test_runs.settled_orphan_identity_dirty = identity_epoch;
    inner.test_runs.settled_orphan_transcript_dirty = transcript_epoch;
}

/// Borrowed read-only lookup for an existing card so state-locked scans avoid
/// linear transcript walks and snapshot clones on warm `message_positions`.
enum TestRunCardLookupRef<'a> {
    /// The card's message, in the session's in-memory window.
    Resident(&'a TestRunCardSnapshot),
    /// The session exists, but the message is outside its in-memory window.
    Cold,
    /// The session or the message is gone.
    Gone,
}

fn test_run_card_lookup_readonly<'a>(
    inner: &'a StateInner,
    card: &TestRunCardRef,
) -> TestRunCardLookupRef<'a> {
    let index = inner
        .test_runs
        .hot_session_workdirs_cache
        .exact_session_index(inner, &card.session_id)
        .or_else(|| inner.find_session_index(&card.session_id));
    let Some(index) = index else {
        return TestRunCardLookupRef::Gone;
    };
    let record = &inner.sessions[index];
    let message = if let Some(local_index) =
        cached_message_index_on_record(record, &card.message_id)
    {
        record.session.messages.get(local_index)
    } else if record.message_positions.len() == record.session.messages.len()
        && record
            .session
            .messages
            .first()
            .is_none_or(|first| record.message_positions.get(first.id()) == Some(&0))
        && record.session.messages.last().is_none_or(|last| {
            record.message_positions.get(last.id()) == Some(&(record.session.messages.len() - 1))
        })
    {
        // Fast O(1) miss when `message_positions` is populated and aligned:
        // avoids scanning the entire resident window for every Cold/Gone card.
        None
    } else {
        #[cfg(test)]
        TEST_RUN_CARD_LINEAR_SCANS.with(|count| count.set(count.get() + 1));
        record
            .session
            .messages
            .iter()
            .find(|message| message.id() == card.message_id)
    };
    match message {
        Some(Message::TestRun { run, .. }) => TestRunCardLookupRef::Resident(run),
        Some(_) => TestRunCardLookupRef::Gone,
        None if record.message_start_index > 0 => TestRunCardLookupRef::Cold,
        None => TestRunCardLookupRef::Gone,
    }
}

/// Run IDs whose persisted card currently resides outside the owner session's
/// in-memory transcript window (`Cold`), so off-lock failure-excerpt readers
/// skip disk reads that `sync_test_run_cards_traced_locked` cannot apply yet.
pub(crate) fn test_run_cold_card_run_ids(inner: &StateInner) -> HashSet<String> {
    inner
        .test_run_cards
        .iter()
        .filter(|(_, card)| {
            let index = inner
                .test_runs
                .hot_session_workdirs_cache
                .exact_session_index(inner, &card.session_id)
                .or_else(|| inner.find_session_index(&card.session_id));
            let Some(index) = index else {
                return false;
            };
            if inner.sessions[index].message_start_index == 0 {
                return false;
            }
            matches!(
                test_run_card_lookup_readonly(inner, card),
                TestRunCardLookupRef::Cold
            )
        })
        .map(|(run_id, _)| run_id.clone())
        .collect()
}

/// Run IDs from `run_ids` whose persisted card currently resides outside the
/// owner session's in-memory transcript window (`Cold`).
pub(crate) fn test_run_cold_card_run_ids_for(
    inner: &StateInner,
    run_ids: &HashSet<String>,
) -> HashSet<String> {
    run_ids
        .iter()
        .filter(|run_id| {
            let Some(card) = inner.test_run_cards.get(run_id.as_str()) else {
                return false;
            };
            let index = inner
                .test_runs
                .hot_session_workdirs_cache
                .exact_session_index(inner, &card.session_id)
                .or_else(|| inner.find_session_index(&card.session_id));
            let Some(index) = index else {
                return false;
            };
            if inner.sessions[index].message_start_index == 0 {
                return false;
            }
            matches!(
                test_run_card_lookup_readonly(inner, card),
                TestRunCardLookupRef::Cold
            )
        })
        .cloned()
        .collect()
}

/// Computes whether `sync_test_run_cards_traced_locked` has any actionable work
/// left to perform on an otherwise unchanged scan, excluding cold-transcript
/// cards (which cannot progress until `message_start_index` changes) and
/// already-settled `Unknown(NotIndexed)` orphan cards.
pub(crate) fn test_run_cards_pending_work(
    inner: &StateInner,
    failures: &HashMap<String, TestRunCardFailureRead>,
    now: chrono::DateTime<chrono::Utc>,
) -> TestRunPendingCardWork {
    let mut work = TestRunPendingCardWork::default();
    if failures.iter().any(|(run_id, read)| {
        matches!(read, TestRunCardFailureRead::Unavailable)
            && inner.test_run_cards.get(run_id).is_none_or(|card| {
                !matches!(
                    test_run_card_lookup_readonly(inner, card),
                    TestRunCardLookupRef::Cold
                )
            })
    }) {
        work.immediate = true;
        return work;
    }
    let incremental_ready = inner.test_runs.card_sync_initialized
        && inner.test_runs.card_sync_cards_stamp == Some(inner.test_run_cards.stamp());
    if incremental_ready {
        for run_id in inner
            .test_runs
            .cards_needing_excerpt
            .iter()
            .cloned()
            .chain(dirty_cold_excerpt_card_ids(inner))
        {
            #[cfg(test)]
            TEST_RUN_PENDING_EXCERPT_PROBES.with(|count| count.set(count.get() + 1));
            let Some(entry) = inner.test_runs.entries.with_run_id(&run_id).next() else {
                continue;
            };
            let Some(results) = entry.disk.results.as_ref() else {
                continue;
            };
            if results.terminal_state != Some(TestRunState::Failed) {
                continue;
            }
            let Some(card) = inner.test_run_cards.get(&run_id) else {
                continue;
            };
            if card.failure_detail_version.as_deref() == Some(results.digest.as_str()) {
                continue;
            }
            if !matches!(
                test_run_card_lookup_readonly(inner, card),
                TestRunCardLookupRef::Cold
            ) {
                work.immediate = true;
                return work;
            }
        }
        for run_id in inner
            .test_runs
            .unindexed_card_ids
            .iter()
            .cloned()
            .chain(dirty_settled_orphan_card_ids(inner))
        {
            if inner.test_runs.entries.positions.contains_key(&run_id) {
                continue;
            }
            let Some(card) = inner.test_run_cards.get(&run_id) else {
                continue;
            };
            if !card.terminal {
                #[cfg(test)]
                TEST_RUN_ORPHAN_CARD_VISITS.with(|count| count.set(count.get() + 1));
                match test_run_card_lookup_readonly(inner, card) {
                    TestRunCardLookupRef::Gone => {
                        work.immediate = true;
                        return work;
                    }
                    TestRunCardLookupRef::Resident(stored)
                        if stored.is_terminal()
                            || stored.state != TestRunState::Unknown
                            || stored.unknown_reason
                                != Some(TestRunCardUnknownReason::NotIndexed) =>
                    {
                        work.immediate = true;
                        return work;
                    }
                    TestRunCardLookupRef::Resident(_) | TestRunCardLookupRef::Cold => {}
                }
            } else {
                match test_run_card_lookup_readonly(inner, card) {
                    TestRunCardLookupRef::Resident(stored) => {
                        if let Some(started) =
                            stored.started_at.as_deref().and_then(test_run_card_time)
                        {
                            let cleanup_at = started
                                + TEST_RUN_CARD_LATE_SIGHT_WINDOW
                                + chrono::TimeDelta::seconds(1);
                            if now >= cleanup_at {
                                work.immediate = true;
                                return work;
                            }
                            work.earliest_cleanup_at = Some(match work.earliest_cleanup_at {
                                Some(current) => current.min(cleanup_at),
                                None => cleanup_at,
                            });
                        } else {
                            work.immediate = true;
                            return work;
                        }
                    }
                    TestRunCardLookupRef::Cold | TestRunCardLookupRef::Gone => {
                        work.immediate = true;
                        return work;
                    }
                }
            }
        }
        return work;
    }
    for entry in inner.test_runs.entries.iter() {
        let Some(results) = entry.disk.results.as_ref() else {
            continue;
        };
        if results.terminal_state != Some(TestRunState::Failed) {
            continue;
        }
        let Some(card) = inner.test_run_cards.get(&entry.summary.run_id) else {
            continue;
        };
        if card.failure_detail_version.as_deref() == Some(results.digest.as_str()) {
            continue;
        }
        if !matches!(
            test_run_card_lookup_readonly(inner, card),
            TestRunCardLookupRef::Cold
        ) {
            work.immediate = true;
            return work;
        }
    }
    for (run_id, card) in inner.test_run_cards.iter() {
        if inner.test_runs.entries.positions.contains_key(run_id) {
            continue;
        }
        if !card.terminal {
            match test_run_card_lookup_readonly(inner, card) {
                TestRunCardLookupRef::Gone => {
                    work.immediate = true;
                    return work;
                }
                TestRunCardLookupRef::Resident(stored)
                    if stored.is_terminal()
                        || stored.state != TestRunState::Unknown
                        || stored.unknown_reason != Some(TestRunCardUnknownReason::NotIndexed) =>
                {
                    work.immediate = true;
                    return work;
                }
                TestRunCardLookupRef::Resident(_) | TestRunCardLookupRef::Cold => {}
            }
        } else {
            match test_run_card_lookup_readonly(inner, card) {
                TestRunCardLookupRef::Resident(stored) => {
                    if let Some(started) = stored.started_at.as_deref().and_then(test_run_card_time)
                    {
                        let cleanup_at = started
                            + TEST_RUN_CARD_LATE_SIGHT_WINDOW
                            + chrono::TimeDelta::seconds(1);
                        if now >= cleanup_at {
                            work.immediate = true;
                            return work;
                        }
                        work.earliest_cleanup_at = Some(match work.earliest_cleanup_at {
                            Some(current) => current.min(cleanup_at),
                            None => cleanup_at,
                        });
                    } else {
                        work.immediate = true;
                        return work;
                    }
                }
                TestRunCardLookupRef::Cold | TestRunCardLookupRef::Gone => {
                    work.immediate = true;
                    return work;
                }
            }
        }
    }
    work
}

fn test_run_card_lookup(inner: &mut StateInner, card: &TestRunCardRef) -> TestRunCardLookup {
    let Some(index) = inner.find_session_index(&card.session_id) else {
        return TestRunCardLookup::Gone;
    };
    let record = &mut inner.sessions[index];
    match message_index_on_record(record, &card.message_id) {
        Some(local_index) => match &record.session.messages[local_index] {
            Message::TestRun { run, .. } => TestRunCardLookup::Resident(run.clone()),
            _ => TestRunCardLookup::Gone,
        },
        None if record.message_start_index > 0 => TestRunCardLookup::Cold,
        None => TestRunCardLookup::Gone,
    }
}

/// Replaces a resident card's snapshot when it differs, and updates the map.
/// `None` when nothing changed.
pub(crate) fn update_test_run_card_locked(
    inner: &mut StateInner,
    run_id: &str,
    snapshot: TestRunCardSnapshot,
    failure_detail_version: Option<String>,
) -> Option<TestRunCardDelta> {
    update_test_run_card_inner_locked(inner, run_id, snapshot, failure_detail_version, true).0
}

fn update_test_run_card_inner_locked(
    inner: &mut StateInner,
    run_id: &str,
    snapshot: TestRunCardSnapshot,
    failure_detail_version: Option<String>,
    clear_global_compaction: bool,
) -> (Option<TestRunCardDelta>, bool) {
    let Some(card) = inner.test_run_cards.get(run_id).cloned() else {
        return (None, false);
    };
    let Some(index) = inner.find_session_index(&card.session_id) else {
        return (None, false);
    };
    // Compared before the record is marked mutated, so an unchanged card is
    // neither persisted nor published.
    let Some(local_index) = message_index_on_record(&mut inner.sessions[index], &card.message_id)
    else {
        return (None, false);
    };
    let unchanged = match &inner.sessions[index].session.messages[local_index] {
        Message::TestRun { run, .. } => *run == snapshot,
        _ => return (None, false),
    };
    // Bookkeeping follows the check even when the card is unchanged, so an
    // excerpt read at a new version is not read again on every rescan. Avoid
    // bumping `test_run_cards`'s stamp when neither `terminal` nor
    // `failure_detail_version` changed (e.g. an ordinary running-card stage
    // update).
    let next_terminal = snapshot.is_terminal();
    let became_terminal = !card.terminal && next_terminal;
    if card.terminal != next_terminal || card.failure_detail_version != failure_detail_version {
        let stamp_before = inner.test_run_cards.stamp();
        if let Some(stored) = inner.test_run_cards.get_mut(run_id) {
            stored.terminal = next_terminal;
            stored.failure_detail_version = failure_detail_version.clone();
        }
        let stamp_after = inner.test_run_cards.stamp();
        inner.test_runs.note_card_terminal_updated(
            stamp_before,
            stamp_after,
            run_id,
            next_terminal,
        );
    }
    if became_terminal && clear_global_compaction {
        // A run whose card is no longer live can become compaction-eligible.
        inner.test_runs.compaction_examined_revision = None;
    }
    if unchanged {
        return (None, became_terminal);
    }
    let record = inner
        .session_mut_by_index(index)
        .expect("session index should be valid");
    if let Message::TestRun { run, .. } = &mut record.session.messages[local_index] {
        *run = snapshot.clone();
    }
    let preview = test_run_card_preview_text(&snapshot);
    record.session.preview = preview.clone();
    let session_seq = record.next_body_delta_seq(&card.message_id);
    let delta = TestRunCardDelta::Updated {
        session_id: record.session.id.clone(),
        message_id: card.message_id.clone(),
        message_index: global_message_index(record, local_index),
        message_count: session_message_count(record),
        preview,
        session_mutation_stamp: record.mutation_stamp,
        session_seq,
        run: snapshot.clone(),
    };
    (Some(delta), became_terminal)
}

/// Enables card creation once the epoch is durable. Runs first published
/// while it was not are re-evaluated on the next scan, so a short run that
/// started after the epoch and ended inside that window still gets its card.
fn enable_test_run_cards_locked(inner: &mut StateInner) {
    if !inner.test_runs.cards_enabled {
        inner.test_runs.cards_enabled = true;
        inner.test_runs.cards_reevaluate = true;
    }
}

/// Where making the card epoch durable stands.
enum TestRunCardsEpochProgress {
    /// Durable: cards are enabled.
    Durable,
    /// Queued for the persist worker; the waiter resolves when it is written.
    Pending(PersistFenceWaiter),
    /// Could not be persisted this time; the next attempt persists the same
    /// epoch again.
    Unavailable,
}

/// How long one attempt to make the epoch durable may take before the next
/// attempt starts. Rescans never wait for it.
const TEST_RUN_CARDS_EPOCH_FENCE_DEADLINE: Duration = Duration::from_secs(30);

impl AppState {
    /// Starts making the card epoch durable. The first boot with slice 2
    /// stores the current time; later boots load it (durable already) and
    /// never derive it from "now" again. An epoch set earlier in this process
    /// but not yet proven durable is persisted again, never replaced.
    fn begin_test_run_cards_epoch(&self) -> TestRunCardsEpochProgress {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        // Enabled at load when the epoch came from disk.
        if inner.test_runs.cards_enabled {
            return TestRunCardsEpochProgress::Durable;
        }
        let epoch = match inner.test_run_cards_epoch.clone() {
            Some(epoch) => epoch,
            None => {
                let epoch = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                inner.test_run_cards_epoch = Some(epoch.clone());
                epoch
            }
        };
        match self.persist_internal_locked_with_dispatch(&inner) {
            Ok(PersistDispatch::Synchronous) => {
                enable_test_run_cards_locked(&mut inner);
                TestRunCardsEpochProgress::Durable
            }
            Ok(PersistDispatch::BackgroundQueued) => {
                let (fence, waiter) = PersistFence::new(
                    PersistFenceTarget::TestRunCardsEpoch(epoch),
                    std::time::Instant::now() + TEST_RUN_CARDS_EPOCH_FENCE_DEADLINE,
                );
                if self
                    .persist_tx
                    .send(PersistRequest::Fence(Box::new(fence)))
                    .is_err()
                {
                    return TestRunCardsEpochProgress::Unavailable;
                }
                TestRunCardsEpochProgress::Pending(waiter)
            }
            Err(err) => {
                eprintln!("test runs> failed to persist the card epoch: {err:#}");
                TestRunCardsEpochProgress::Unavailable
            }
        }
    }

    /// One non-blocking step toward a durable epoch, taken on every tick of
    /// the rescan thread before its rescan. Returns whether cards are
    /// enabled. It never waits: until the epoch is durable, rescans keep
    /// publishing runs and create no card, so a slow or failing persist can
    /// never starve the index. A fence that failed or expired starts a new
    /// attempt with the same epoch.
    pub(crate) fn step_test_run_cards_epoch(
        &self,
        pending: &mut Option<PersistFenceWaiter>,
    ) -> bool {
        if let Some(waiter) = pending.take() {
            match waiter.wait_until(std::time::Instant::now()) {
                None => {
                    *pending = Some(waiter);
                    return false;
                }
                Some(Ok(())) => {
                    enable_test_run_cards_locked(
                        &mut self.inner.lock().expect("state mutex poisoned"),
                    );
                    return true;
                }
                Some(Err(err)) => {
                    eprintln!("test runs> the card epoch is not durable yet ({err:?}); retrying");
                }
            }
        }
        match self.begin_test_run_cards_epoch() {
            TestRunCardsEpochProgress::Durable => true,
            TestRunCardsEpochProgress::Pending(waiter) => {
                *pending = Some(waiter);
                false
            }
            TestRunCardsEpochProgress::Unavailable => false,
        }
    }

    /// `step_test_run_cards_epoch` until it settles, for tests that need
    /// cards enabled. Production never blocks on the epoch.
    #[cfg(test)]
    pub(crate) fn ensure_test_run_cards_epoch(&self) -> bool {
        match self.begin_test_run_cards_epoch() {
            TestRunCardsEpochProgress::Durable => true,
            TestRunCardsEpochProgress::Pending(waiter) => {
                let durable = waiter.wait().is_ok();
                if durable {
                    enable_test_run_cards_locked(
                        &mut self.inner.lock().expect("state mutex poisoned"),
                    );
                }
                durable
            }
            TestRunCardsEpochProgress::Unavailable => false,
        }
    }
}

fn track_card_excerpt_need(inner: &mut StateInner, entry: &TestRunEntry) {
    let run_id = &entry.summary.run_id;
    let stale_owner_and_cold = entry.disk.results.as_ref().and_then(|results| {
        if results.terminal_state != Some(TestRunState::Failed) {
            return None;
        }
        let card = inner.test_run_cards.get(run_id)?;
        if card.failure_detail_version.as_deref() == Some(results.digest.as_str()) {
            return None;
        }
        let is_cold = matches!(
            test_run_card_lookup_readonly(inner, card),
            TestRunCardLookupRef::Cold
        );
        Some((card.session_id.clone(), is_cold))
    });
    match stale_owner_and_cold {
        Some((owner, true)) => {
            inner.test_runs.cards_needing_excerpt.remove(run_id);
            inner.test_runs.insert_cold_excerpt_card(run_id, &owner);
        }
        Some((_, false)) => {
            inner.test_runs.remove_cold_excerpt_card(run_id);
            inner.test_runs.cards_needing_excerpt.insert(run_id.clone());
        }
        None => {
            inner.test_runs.remove_excerpt_need(run_id);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_one_entry_card_locked(
    inner: &mut StateInner,
    entry: &TestRunEntry,
    now: chrono::DateTime<chrono::Utc>,
    reevaluate: bool,
    changed: &HashSet<String>,
    failures: &HashMap<String, TestRunCardFailureRead>,
    deltas: &mut Vec<TestRunCardDelta>,
    released_owners: &mut Vec<String>,
    mut released_compaction_projects: Option<&mut HashSet<Option<String>>>,
) {
    #[cfg(test)]
    TEST_RUN_CARD_SYNC_ENTRIES_VISITED.with(|count| count.set(count.get() + 1));
    let run_id = &entry.summary.run_id;
    let first_sight =
        *inner
            .test_runs
            .first_sight
            .entry(run_id.clone())
            .or_insert(TestRunFirstSight {
                at: now,
                non_terminal: !entry.disk.is_terminal(),
            });
    let carded = inner.test_run_cards.contains_key(run_id);
    // A carded run whose excerpt was read (or was due and could not
    // be) is applied even when its summary did not change, so a
    // pending read is retried until it lands.
    if !changed.contains(run_id)
        && !(carded && failures.contains_key(run_id))
        && !(reevaluate && !carded)
    {
        track_card_excerpt_need(inner, entry);
        return;
    }
    let is_failed = entry.summary.state == TestRunState::Failed;
    if let Some(card) = inner.test_run_cards.get(run_id).cloned() {
        let lookup = test_run_card_lookup(inner, &card);
        let stored = match lookup {
            TestRunCardLookup::Resident(stored) => stored,
            // Out of the in-memory window: not updated by this
            // changeset. The run keeps its entry for a later pass.
            TestRunCardLookup::Cold => {
                track_card_excerpt_need(inner, entry);
                return;
            }
            TestRunCardLookup::Gone => {
                let stamp_before = inner.test_run_cards.stamp();
                let removed = inner.test_run_cards.remove(run_id);
                let stamp_after = inner.test_run_cards.stamp();
                if let Some(removed_card) = removed.as_ref() {
                    inner.test_runs.note_card_removed(
                        stamp_before,
                        stamp_after,
                        run_id,
                        removed_card,
                    );
                }
                inner.test_runs.remove_excerpt_need(run_id);
                released_owners.push(card.session_id.clone());
                if !card.terminal {
                    // A live card no longer holds its run back.
                    if let Some(projects) = released_compaction_projects.as_deref_mut() {
                        projects.insert(entry.summary.project_id.clone());
                    } else {
                        inner.test_runs.compaction_examined_revision = None;
                    }
                }
                return;
            }
        };
        let (failure, failure_version) = match failures.get(run_id) {
            _ if !is_failed => (None, None),
            Some(TestRunCardFailureRead::Read { digest, failure }) => {
                (failure.clone(), Some(digest.clone()))
            }
            // Not due (read at this version already), or unreadable
            // this time: keep the stored excerpt and its version.
            Some(TestRunCardFailureRead::Unavailable) | None => {
                (stored.failure.clone(), card.failure_detail_version.clone())
            }
        };
        if let Some(snapshot) = test_run_card_snapshot(entry, failure) {
            let (delta, became_terminal) = update_test_run_card_inner_locked(
                inner,
                run_id,
                snapshot,
                failure_version,
                released_compaction_projects.is_none(),
            );
            deltas.extend(delta);
            if became_terminal && let Some(projects) = released_compaction_projects.as_deref_mut() {
                projects.insert(entry.summary.project_id.clone());
            }
        }
        track_card_excerpt_need(inner, entry);
        return;
    }
    if !inner.test_runs.cards_enabled {
        track_card_excerpt_need(inner, entry);
        return;
    }
    let (Some(owner), Some(epoch)) = (
        entry.summary.owner_session_id.clone(),
        inner.test_run_cards_epoch.clone(),
    ) else {
        track_card_excerpt_need(inner, entry);
        return;
    };
    if !test_run_card_eligible(entry.summary.started_at.as_deref(), &epoch, first_sight) {
        track_card_excerpt_need(inner, entry);
        return;
    }
    // The excerpt's version is recorded only when it was read, so an
    // unread one is read and applied on a later rescan.
    let (failure, failure_version) = match failures.get(run_id).filter(|_| is_failed) {
        Some(TestRunCardFailureRead::Read { digest, failure }) => {
            (failure.clone(), Some(digest.clone()))
        }
        Some(TestRunCardFailureRead::Unavailable) | None => (None, None),
    };
    if let Some(snapshot) = test_run_card_snapshot(entry, failure) {
        deltas.extend(create_test_run_card_locked(
            inner,
            &owner,
            snapshot,
            failure_version,
        ));
    }
    track_card_excerpt_need(inner, entry);
}

fn sync_unindexed_cards_locked(
    inner: &mut StateInner,
    now: chrono::DateTime<chrono::Utc>,
    unindexed_ids: &[String],
    deltas: &mut Vec<TestRunCardDelta>,
    released_owners: &mut Vec<String>,
) {
    // A card that is not terminal and whose run is no longer indexed
    // reads unknown (notIndexed), so no card stays running after its
    // directory is gone. If the run is indexed again, its summary updates
    // the card again. The transcript decides whether a card is terminal:
    // the map's flag is only a hint (reset at load), so a card whose
    // stored snapshot is terminal is left alone and its flag corrected.
    let mut orphaned = Vec::new();
    let mut finished = Vec::new();
    for run_id in unindexed_ids {
        if let Some(card) = inner.test_run_cards.get(run_id) {
            if card.terminal {
                finished.push(run_id.clone());
            } else {
                orphaned.push((run_id.clone(), card.clone()));
            }
        }
    }
    for (run_id, card) in orphaned {
        #[cfg(test)]
        TEST_RUN_ORPHAN_CARD_VISITS.with(|count| count.set(count.get() + 1));
        match test_run_card_lookup(inner, &card) {
            TestRunCardLookup::Resident(stored) if stored.is_terminal() => {
                let stamp_before = inner.test_run_cards.stamp();
                let updated = if let Some(entry) = inner.test_run_cards.get_mut(&run_id) {
                    entry.terminal = true;
                    // The orphaned card was not terminal, so its run can
                    // now become compaction-eligible.
                    inner.test_runs.compaction_examined_revision = None;
                    true
                } else {
                    false
                };
                if updated {
                    let stamp_after = inner.test_run_cards.stamp();
                    inner.test_runs.note_card_terminal_updated(
                        stamp_before,
                        stamp_after,
                        &run_id,
                        true,
                    );
                }
                inner.test_runs.remove_settled_orphan_card(&run_id);
                inner.test_runs.unindexed_card_ids.insert(run_id);
            }
            TestRunCardLookup::Resident(stored) => {
                let snapshot = TestRunCardSnapshot {
                    state: TestRunState::Unknown,
                    unknown_reason: Some(TestRunCardUnknownReason::NotIndexed),
                    ..stored
                };
                deltas.extend(update_test_run_card_locked(
                    inner,
                    &run_id,
                    snapshot,
                    card.failure_detail_version.clone(),
                ));
                inner.test_runs.unindexed_card_ids.remove(&run_id);
                inner
                    .test_runs
                    .insert_settled_orphan_card(&run_id, &card.session_id);
            }
            TestRunCardLookup::Cold => {
                inner.test_runs.unindexed_card_ids.remove(&run_id);
                inner
                    .test_runs
                    .insert_settled_orphan_card(&run_id, &card.session_id);
            }
            TestRunCardLookup::Gone => {
                let stamp_before = inner.test_run_cards.stamp();
                let removed = inner.test_run_cards.remove(&run_id);
                let stamp_after = inner.test_run_cards.stamp();
                if let Some(removed_card) = removed.as_ref() {
                    inner.test_runs.note_card_removed(
                        stamp_before,
                        stamp_after,
                        &run_id,
                        removed_card,
                    );
                }
                inner.test_runs.unindexed_card_ids.remove(&run_id);
                inner.test_runs.remove_settled_orphan_card(&run_id);
                inner.test_runs.remove_excerpt_need(&run_id);
                released_owners.push(card.session_id.clone());
                // Orphans are never terminal: the removed card no
                // longer holds its run back from compaction.
                inner.test_runs.compaction_examined_revision = None;
            }
        }
    }
    // A terminal card whose run left the index needs no more updates, so
    // its entry goes: the map stays bounded by the index, and a deleted
    // owner's entries go with their runs. A run that comes back after that
    // gets no second card, because it is old at its new first sight; so an
    // entry stays while its run started within the late-sight window,
    // where a returning run would still qualify.
    for run_id in finished {
        let Some(card) = inner.test_run_cards.get(&run_id).cloned() else {
            continue;
        };
        let recent = match test_run_card_lookup(inner, &card) {
            TestRunCardLookup::Resident(stored) => stored
                .started_at
                .as_deref()
                .and_then(test_run_card_time)
                .is_some_and(|started| started >= now - TEST_RUN_CARD_LATE_SIGHT_WINDOW),
            TestRunCardLookup::Cold | TestRunCardLookup::Gone => false,
        };
        if !recent {
            let stamp_before = inner.test_run_cards.stamp();
            let removed = inner.test_run_cards.remove(&run_id);
            let stamp_after = inner.test_run_cards.stamp();
            if let Some(removed_card) = removed.as_ref() {
                inner
                    .test_runs
                    .note_card_removed(stamp_before, stamp_after, &run_id, removed_card);
            }
            inner.test_runs.unindexed_card_ids.remove(&run_id);
            inner.test_runs.remove_excerpt_need(&run_id);
            released_owners.push(card.session_id);
        }
    }
}

impl AppState {
    fn publish_card_deltas_locked(
        &self,
        inner: &mut StateInner,
        deltas: Vec<TestRunCardDelta>,
        released_owners: &[String],
        publish: &dyn Fn(&StateInner, &DeltaEvent),
    ) -> TestRunTracePersistence {
        let mut persistence = TestRunTracePersistence::default();
        // A card that held a finished child resident is gone, and nothing
        // here may write the child: wake the pass that rechecks it.
        if released_owners
            .iter()
            .any(|owner| inner.cold_transcripts.is_candidate(owner))
        {
            let _ = self.persist_tx.send(PersistRequest::Delta);
        }
        for delta in deltas {
            // This is the same dispatch owner used by commit_persisted_delta_locked;
            // retain its returned disposition rather than infer it from liveness.
            match self.bump_revision_and_persist_locked_with_dispatch(inner) {
                Ok((revision, dispatch)) => {
                    persistence.observe(Ok(dispatch));
                    publish(inner, &delta.into_event(revision, &self.server_instance_id));
                }
                Err(err) => {
                    persistence.observe(Err(()));
                    // The transcript and the map already changed in memory and
                    // are persisted by the next commit; clients resync on the
                    // revision gap.
                    eprintln!("test runs> failed to record a card change: {err:#}");
                }
            }
        }
        inner.test_runs.card_sync_initialized = true;
        inner.test_runs.card_sync_cards_stamp = Some(inner.test_run_cards.stamp());
        persistence
    }

    /// Creates and updates cards under the lock that committed the run deltas.
    /// Failure excerpts are read before taking that lock.
    pub(crate) fn sync_test_run_cards_traced_locked(
        &self,
        inner: &mut StateInner,
        entries: &[TestRunEntry],
        changed: &HashSet<String>,
        failures: &HashMap<String, TestRunCardFailureRead>,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
    ) -> TestRunTracePersistence {
        self.sync_test_run_cards_full_traced_locked(
            inner, entries, changed, failures, None, publish,
        )
    }

    fn sync_test_run_cards_full_traced_locked(
        &self,
        inner: &mut StateInner,
        entries: &[TestRunEntry],
        changed: &HashSet<String>,
        failures: &HashMap<String, TestRunCardFailureRead>,
        mut released_compaction_projects: Option<&mut HashSet<Option<String>>>,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
    ) -> TestRunTracePersistence {
        let now = chrono::Utc::now();
        let indexed: HashSet<&str> = entries
            .iter()
            .map(|entry| entry.summary.run_id.as_str())
            .collect();
        // Once, on the scan after cards became enabled: runs first published
        // while they were not get a card if they qualify.
        let reevaluate =
            inner.test_runs.cards_enabled && std::mem::take(&mut inner.test_runs.cards_reevaluate);
        let mut deltas = Vec::new();
        let mut released_owners = Vec::new();
        inner.test_runs.cards_needing_excerpt.clear();
        inner.test_runs.clear_cold_excerpt_cards();
        for entry in entries {
            sync_one_entry_card_locked(
                inner,
                entry,
                now,
                reevaluate,
                changed,
                failures,
                &mut deltas,
                &mut released_owners,
                released_compaction_projects.as_deref_mut(),
            );
        }
        let unindexed: Vec<String> = inner
            .test_run_cards
            .keys()
            .filter(|run_id| !indexed.contains(run_id.as_str()))
            .cloned()
            .collect();
        inner.test_runs.clear_settled_orphan_cards();
        inner.test_runs.unindexed_card_ids = unindexed.iter().cloned().collect();
        sync_unindexed_cards_locked(inner, now, &unindexed, &mut deltas, &mut released_owners);
        record_settled_orphan_epochs_locked(inner, now);
        // First sights are kept only for runs still indexed.
        inner
            .test_runs
            .first_sight
            .retain(|run_id, _| indexed.contains(run_id.as_str()));
        inner.test_runs.rebuild_card_index(&inner.test_run_cards);
        self.publish_card_deltas_locked(inner, deltas, &released_owners, publish)
    }

    /// Bounded delta card sync for single-run / localized rescans: touches only
    /// `dirty_run_ids`, `removed_ids`, `failures`, and tracked unindexed cards
    /// instead of scanning every historical entry and card under `StateInner`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_test_run_cards_delta_traced_locked(
        &self,
        inner: &mut StateInner,
        dirty_run_ids: &HashSet<String>,
        removed_ids: &[String],
        changed: &HashSet<String>,
        failures: &HashMap<String, TestRunCardFailureRead>,
        released_compaction_projects: &mut HashSet<Option<String>>,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
    ) -> TestRunTracePersistence {
        let needs_full = (inner.test_runs.cards_enabled && inner.test_runs.cards_reevaluate)
            || !inner.test_runs.card_sync_initialized
            || inner.test_runs.card_sync_cards_stamp != Some(inner.test_run_cards.stamp());
        if needs_full {
            let entries: Vec<TestRunEntry> = inner.test_runs.entries.iter().cloned().collect();
            return self.sync_test_run_cards_full_traced_locked(
                inner,
                &entries,
                changed,
                failures,
                Some(released_compaction_projects),
                publish,
            );
        }
        let now = chrono::Utc::now();
        // Capture settled-orphan and cold-excerpt wakeups BEFORE
        // `sync_one_entry_card_locked` mutates any unrelated session's card
        // message (which bumps `inner.sessions.stamp()` without changing
        // session identity or transcript window epochs).
        let dirty_settled = dirty_settled_orphan_card_ids(inner);
        let dirty_cold_excerpt = dirty_cold_excerpt_card_ids(inner);
        let mut deltas = Vec::new();
        let mut released_owners = Vec::new();
        let mut candidate_ids: BTreeSet<String> = dirty_run_ids.iter().cloned().collect();
        candidate_ids.extend(changed.iter().cloned());
        candidate_ids.extend(failures.keys().cloned());
        candidate_ids.extend(dirty_cold_excerpt);
        // Demote any active excerpt-pending card whose owner's transcript
        // window has since moved it Cold so pending-work checks stop probing it.
        let active_excerpt_ids: Vec<String> = inner
            .test_runs
            .cards_needing_excerpt
            .iter()
            .cloned()
            .collect();
        for run_id in active_excerpt_ids {
            if let Some(card) = inner.test_run_cards.get(&run_id)
                && matches!(
                    test_run_card_lookup_readonly(inner, card),
                    TestRunCardLookupRef::Cold
                )
            {
                let owner = card.session_id.clone();
                inner.test_runs.cards_needing_excerpt.remove(&run_id);
                inner.test_runs.insert_cold_excerpt_card(&run_id, &owner);
            }
        }
        for run_id in candidate_ids {
            let matching: Vec<TestRunEntry> = inner
                .test_runs
                .entries
                .with_run_id(&run_id)
                .cloned()
                .collect();
            if matching.is_empty() {
                inner.test_runs.first_sight.remove(&run_id);
                inner.test_runs.remove_excerpt_need(&run_id);
                inner.test_runs.remove_settled_orphan_card(&run_id);
                if inner.test_run_cards.contains_key(&run_id) {
                    inner.test_runs.unindexed_card_ids.insert(run_id);
                }
            } else {
                inner.test_runs.unindexed_card_ids.remove(&run_id);
                inner.test_runs.remove_settled_orphan_card(&run_id);
                for entry in &matching {
                    sync_one_entry_card_locked(
                        inner,
                        entry,
                        now,
                        false,
                        changed,
                        failures,
                        &mut deltas,
                        &mut released_owners,
                        Some(released_compaction_projects),
                    );
                }
            }
        }
        for run_id in removed_ids {
            if !inner.test_runs.entries.positions.contains_key(run_id) {
                inner.test_runs.first_sight.remove(run_id);
                inner.test_runs.remove_excerpt_need(run_id);
                inner.test_runs.remove_settled_orphan_card(run_id);
                if inner.test_run_cards.contains_key(run_id) {
                    inner.test_runs.unindexed_card_ids.insert(run_id.clone());
                }
            }
        }
        let mut unindexed_set: BTreeSet<String> =
            inner.test_runs.unindexed_card_ids.iter().cloned().collect();
        for run_id in dirty_settled {
            if !inner.test_runs.entries.positions.contains_key(&run_id) {
                unindexed_set.insert(run_id);
            }
        }
        if !unindexed_set.is_empty() {
            let unindexed: Vec<String> = unindexed_set.into_iter().collect();
            sync_unindexed_cards_locked(inner, now, &unindexed, &mut deltas, &mut released_owners);
        }
        record_settled_orphan_epochs_locked(inner, now);
        self.publish_card_deltas_locked(inner, deltas, &released_owners, publish)
    }
}
