// The test-run index (docs/features/test-runs.md, slices 1 and 2): which
// launcher runs exist, their summaries in the state snapshot, and the live
// deltas that keep clients current. Owns the wire types, the runtime-only
// index kept in `StateInner`, the rescan that turns disk reads into summaries
// (project and session attribution, the unknown reason, retention, list
// order), change detection, rescan serialization, and the background rescan
// thread with its directory stats. Does not own reading a run directory
// (`disk.rs`) or HTTP (`routes.rs`), and never starts,
// cancels or settles a run.

use crate::declared_run::DeclaredRunExecution;
use crate::engram::source::EngramSourceId;
use crate::engram::verification_record::TestRunVerificationRecordView;
use crate::federation::mailbox::mailbox_reference_handle;
use crate::paths::normalize_user_facing_path;
use crate::persist::{PersistMetadataStamp, PersistTracked};
use crate::state::{AppState, StateInner};
#[cfg(test)]
use crate::test_run::TEST_HISTORY_SCAN_READY;
#[cfg(test)]
use crate::test_run::TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE;
#[cfg(test)]
use crate::test_run::TEST_TEST_RUN_INDEX_FINDS;
use crate::test_run::serialize_test_run_detail_summary;
use crate::test_run::{
    TEST_RUN_COLD_DIR_SWEEP_BATCH, TestRunDirCache, TestRunDirectoryScan, TestRunDisk,
    TestRunFileStamp, TestRunLiveness, TestRunRead, test_run_dir_stamp, test_run_display_path,
    test_run_file_stamp, test_run_path_key, test_run_process_writer_may_be_alive,
    test_runs_directories_cached, test_runs_git_common_dir,
};
use crate::test_run::{
    TestRunCardFailureRead, TestRunCommandObservation, TestRunCommittedInput, TestRunCompacted,
    TestRunCompactionPersistence, TestRunFirstSight, TestRunHistory,
    TestRunNativeCompletionRefusal, TestRunObservationCursors, TestRunObservationPersistence,
    TestRunProjectionCut, TestRunProjectionScope, TestRunProjectionSource, TestRunRegistrationView,
    TestRunRescanTrace, TestRunUnclassifiedCommand, TypedTestLaunchTurn,
    test_run_artifact_fallback, test_run_card_failure, test_run_card_is_resident,
    test_run_compact_artifact_matches, test_run_compact_is_installed, test_run_compacted_summary,
    test_run_enrich_artifact_summary, test_run_enrich_artifact_summary_from_observations,
    test_run_matching_registration, test_run_minimal_summary, test_run_observation_summary,
    test_run_project_entries, test_run_registration_view_from_observations,
    test_run_summaries_locked,
};
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{DeltaEvent, SessionStatus};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RUN_PROJECTION_STARTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_RUN_SUMMARY_STARTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_RUN_PROJECTION_PREPARED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_RUN_PROJECTION_FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The background thread's tick: it rescans on every tick while some indexed
/// run is `running`, and otherwise stats the tracked directories on every
/// tick and rescans when one changed. Tests drive the rescan directly and
/// never start the thread.
#[cfg(not(test))]
const TEST_RUN_TICK: Duration = Duration::from_secs(2);
/// The idle backstop: a full rescan at least this often, for a change made in
/// the same modification-time tick as a stat.
pub(crate) const TEST_RUN_IDLE_RESCAN_INTERVAL: Duration = Duration::from_secs(10);
/// Full artifact-loss and conflict audit interval for already-compacted runs
/// in steady-state background ticks. Directory changes and explicit/forced
/// scans still audit affected or all compacted runs immediately.
pub(crate) const TEST_RUN_COMPACTED_AUDIT_INTERVAL: Duration = Duration::from_secs(60);
/// Keep recently modified `review-runs` directories hot on fast active ticks
/// so follow-up runs in active worktrees are picked up within 2 seconds.
const TEST_RUN_HOT_REVIEW_DIR_WINDOW: Duration = Duration::from_secs(60);
/// Terminal runs kept in the index per project, newest first.
pub(crate) const TEST_RUN_TERMINAL_RUNS_PER_PROJECT: usize = 50;
/// Reads after a liveness check, per run per rescan. A run hands over from its
/// creator to at most one worker, so two reads settle it; one more is slack.
const TEST_RUN_READS_AFTER_CHECK_MAX: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunState {
    Running,
    Passed,
    Failed,
    Unknown,
}

/// Why a run reads `unknown`. Only a proven-gone responsible process settles
/// a wait; missing executor or heartbeat evidence is pending uncertainty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunUnknownReason {
    ProcessGone,
    ResultsUnreadable,
    NoPid,
    HeartbeatStale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunStageState {
    Unrun,
    Running,
    Passed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunPreset {
    Full,
    Focused,
    Live,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunStageSummary {
    pub(crate) name: String,
    pub(crate) state: TestRunStageState,
    pub(crate) exit_code: Option<i64>,
    pub(crate) started_at: Option<String>,
    pub(crate) ended_at: Option<String>,
}

/// One run as the snapshot and deltas carry it: never diagnostics or logs.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunSummary {
    #[serde(flatten)]
    pub(crate) registration: TestRunRegistrationView,
    pub(crate) run_id: String,
    pub(crate) project_id: Option<String>,
    pub(crate) worktree: String,
    pub(crate) run_dir: String,
    pub(crate) preset: TestRunPreset,
    pub(crate) command: Option<Vec<String>>,
    pub(crate) command_truncated: bool,
    pub(crate) detached: Option<bool>,
    pub(crate) state: TestRunState,
    /// Only with `state: unknown`, and only when the reason is known. Sent
    /// only when set, an additive field: a missing reason means "not known".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unknown_reason: Option<TestRunUnknownReason>,
    pub(crate) interrupted: bool,
    pub(crate) current_stage: Option<String>,
    pub(crate) stages: Vec<TestRunStageSummary>,
    pub(crate) owner_session_id: Option<String>,
    pub(crate) notify_to: Option<String>,
    pub(crate) notify_session_id: Option<String>,
    pub(crate) started_at: Option<String>,
    pub(crate) ended_at: Option<String>,
    pub(crate) exit_code: Option<i64>,
    pub(crate) error: Option<String>,
    /// Opaque: the digest of the `results.json` bytes this summary was built
    /// from, which the detail is built from too, so a client can tell an open
    /// detail is stale even when every other summary field is equal. `None`
    /// without readable results.
    pub(crate) detail_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunDiagnostics {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunStageDetail {
    #[serde(flatten)]
    pub(crate) summary: TestRunStageSummary,
    pub(crate) command: Option<Vec<String>>,
    pub(crate) cwd: Option<String>,
    pub(crate) log: Option<String>,
    pub(crate) diagnostics: Option<TestRunDiagnostics>,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunPreflight {
    pub(crate) name: String,
    pub(crate) command: Option<Vec<String>>,
    pub(crate) exit_code: Option<i64>,
    pub(crate) log: Option<String>,
    pub(crate) diagnostics: Option<TestRunDiagnostics>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) native_completion_refusal: Option<TestRunNativeCompletionRefusal>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) results_unreadable_after_exit: bool,
    pub(crate) stages: Vec<TestRunStageDetail>,
    pub(crate) preflight: Vec<TestRunPreflight>,
    pub(crate) source_id: Option<EngramSourceId>,
    pub(crate) source_id_before: Option<EngramSourceId>,
    pub(crate) source_id_after: Option<EngramSourceId>,
    pub(crate) source_comparison: Option<String>,
    // Historical artifacts remain readable; these fields never qualify a
    // new full-source run or become a parent-held expected value.
    pub(crate) expected_fingerprint: Option<String>,
    pub(crate) before: Option<String>,
    pub(crate) after: Option<String>,
    pub(crate) limitations: Option<String>,
    /// Only what results.json's `input` records (src/test_run/committed_input.rs).
    pub(crate) committed_input: Option<TestRunCommittedInput>,
    /// The run's Engram verification record as the host itself holds it
    /// (src/engram/verification_record/view.rs), not the state file beside the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) verification_record: Option<TestRunVerificationRecordView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunLogTail {
    pub(crate) text: String,
    pub(crate) truncated: bool,
    pub(crate) size: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunListResponse {
    pub(crate) revision: u64,
    pub(crate) server_instance_id: String,
    pub(crate) total: usize,
    pub(crate) runs: Vec<TestRunSummary>,
    pub(crate) limit: usize,
    pub(crate) next_cursor: Option<String>,
    #[serde(flatten)]
    pub(crate) history: TestRunHistory,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunDetailResponse {
    pub(crate) source: &'static str,
    #[serde(serialize_with = "serialize_test_run_detail_summary")]
    pub(crate) run: TestRunSummary,
    pub(crate) detail: TestRunDetail,
    // Whether the registration this response was served from, live or
    // retained, bound the run to work. Only the registration view reports it.
    #[serde(skip)]
    pub(crate) registration_bound: bool,
}

/// One indexed run: what its directory said, and the summary built from it.
#[derive(Clone, Debug)]
pub(crate) struct TestRunEntry {
    pub(crate) disk: Arc<TestRunDisk>,
    pub(crate) summary: TestRunSummary,
    // Preserve scanner fallback separately from the live registration override.
    pub(crate) discovered_project_id: Option<String>,
}

/// The indexed runs in list order, with a maintained run id -> positions
/// lookup that keeps vector order and multiplicity. Reads see the vector;
/// every change goes through a method that keeps the lookup equal to it.
#[derive(Debug, Default)]
pub(crate) struct TestRunEntries {
    pub(crate) entries: PersistTracked<Vec<TestRunEntry>>,
    pub(crate) positions: HashMap<String, Vec<usize>>,
}

impl Clone for TestRunEntries {
    fn clone(&self) -> Self {
        Self {
            entries: (*self.entries).clone().into(),
            positions: self.positions.clone(),
        }
    }
}

impl TestRunEntries {
    pub(crate) fn stamp(&self) -> PersistMetadataStamp {
        self.entries.stamp()
    }

    fn reposition(&mut self) {
        self.positions.clear();
        for (position, entry) in self.entries.iter().enumerate() {
            self.positions
                .entry(entry.summary.run_id.clone())
                .or_default()
                .push(position);
        }
    }

    /// The entries with this run id, in vector order, duplicates included.
    pub(crate) fn with_run_id(&self, run_id: &str) -> impl Iterator<Item = &TestRunEntry> {
        self.positions
            .get(run_id)
            .into_iter()
            .flatten()
            .map(|position| &self.entries[*position])
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, entry: TestRunEntry) {
        self.positions
            .entry(entry.summary.run_id.clone())
            .or_default()
            .push(self.entries.len());
        self.entries.push(entry);
    }

    /// Removes like Vec::remove; later positions shift, so the lookup is
    /// rebuilt, at the same order of cost as the vector's own shift.
    #[cfg(test)]
    pub(crate) fn remove(&mut self, position: usize) -> TestRunEntry {
        let removed = self.entries.remove(position);
        self.reposition();
        removed
    }

    pub(crate) fn retain(&mut self, keep: impl FnMut(&TestRunEntry) -> bool) {
        self.entries.retain(keep);
        self.reposition();
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.positions.clear();
    }

    /// Test-only change of one entry in place; the lookup follows its run id.
    #[cfg(test)]
    pub(crate) fn update<R>(
        &mut self,
        position: usize,
        change: impl FnOnce(&mut TestRunEntry) -> R,
    ) -> R {
        let result = change(&mut self.entries[position]);
        self.reposition();
        result
    }

    /// The lookup rebuilt from scratch, for test-only consistency oracles.
    #[cfg(test)]
    pub(crate) fn rebuilt_positions(&self) -> HashMap<String, Vec<usize>> {
        let mut rebuilt = Self {
            entries: self.entries.clone().into(),
            positions: HashMap::new(),
        };
        rebuilt.reposition();
        rebuilt.positions
    }

    #[cfg(test)]
    pub(crate) fn positions(&self) -> &HashMap<String, Vec<usize>> {
        &self.positions
    }
}

impl From<Vec<TestRunEntry>> for TestRunEntries {
    fn from(entries: Vec<TestRunEntry>) -> Self {
        let mut indexed = Self {
            entries: entries.into(),
            positions: HashMap::new(),
        };
        indexed.reposition();
        indexed
    }
}

impl FromIterator<TestRunEntry> for TestRunEntries {
    fn from_iter<T: IntoIterator<Item = TestRunEntry>>(entries: T) -> Self {
        entries.into_iter().collect::<Vec<_>>().into()
    }
}

impl std::ops::Deref for TestRunEntries {
    type Target = Vec<TestRunEntry>;
    fn deref(&self) -> &Vec<TestRunEntry> {
        &self.entries
    }
}

impl<'a> IntoIterator for &'a TestRunEntries {
    type Item = &'a TestRunEntry;
    type IntoIter = std::slice::Iter<'a, TestRunEntry>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

/// Maximum compacted runs audited per steady-state background compacted-audit
/// tick so filesystem metadata ops stay O(1) bounded regardless of total
/// historical compacted-run count.
pub(crate) const TEST_RUN_COMPACTED_AUDIT_BATCH: usize = 64;
/// Maximum cold historical worktree `review-runs` directories probed per idle
/// `test_run_tracked_dirs_changed` tick (in addition to every repo's
/// `.git/worktrees`, main `review-runs`, hot/session worktrees, and pending
/// `test-*` run directories).
pub(crate) const TEST_RUN_IDLE_PROBE_COLD_BUDGET: usize = 16;
/// Maximum immediate retries (active or idle ticks) for a newly registered
/// `review-runs` directory after a transient `read_dir` failure before falling
/// back to periodic backstop sweeps.
pub(crate) const TEST_RUN_REGISTERED_DIR_RETRY_LIMIT: u8 = 4;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RUN_LOCK_COMPACTED_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_LOCK_TRACKED_OPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_REGISTRATION_DISCOVERY_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[derive(Clone, Debug)]
pub(crate) struct CompactedDirTarget {
    pub(crate) run_id: String,
    pub(crate) run_dir: String,
    pub(crate) parent_dir_key: Option<String>,
    pub(crate) request_stamp: TestRunFileStamp,
    pub(crate) results_stamp: TestRunFileStamp,
    pub(crate) artifact_unavailable: bool,
    pub(crate) artifact_conflict: bool,
    pub(crate) observation_ids: Vec<String>,
}

/// Persistent off-lock index of durable compacted runs keyed by normalized
/// `run_dir` key and parent `review-runs` key, invalidated automatically when
/// `StateInner::test_run_compacted.stamp()` or `compactions_durable` changes.
/// Steady-state ticks move this cache out of `StateInner` in O(1) without
/// iterating all historical compacted rows under the state lock.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunCompactedTargetsCache {
    pub(crate) compacted_stamp: Option<PersistMetadataStamp>,
    pub(crate) compactions_durable_stamp: Option<PersistMetadataStamp>,
    /// Incremented ONLY when the set of compacted `(run_id, run_dir_key)`
    /// memberships changes, never on status-only flag updates or uncompacted
    /// live-run identity inserts.
    pub(crate) membership_generation: u64,
    pub(crate) durable_len: usize,
    pub(crate) non_durable_ids: Vec<String>,
    pub(crate) targets: HashMap<String, CompactedDirTarget>,
    pub(crate) dir_key_by_run_id: HashMap<String, String>,
    pub(crate) by_parent: HashMap<String, Vec<String>>,
    pub(crate) by_observation_id: HashMap<String, Vec<String>>,
    pub(crate) audit_order: Vec<String>,
    pub(crate) audit_cursor: usize,
}

impl TestRunCompactedTargetsCache {
    fn is_valid(&self, inner: &StateInner) -> bool {
        self.compacted_stamp
            .as_ref()
            .is_some_and(|stamp| *stamp == inner.test_run_compacted.stamp())
            && (self
                .compactions_durable_stamp
                .as_ref()
                .is_some_and(|stamp| *stamp == inner.test_runs.compactions_durable.stamp())
                || (self.durable_len == inner.test_runs.compactions_durable.len()
                    && self
                        .non_durable_ids
                        .iter()
                        .all(|id| !inner.test_runs.compactions_durable.contains(id))))
    }

    fn rebuild(&mut self, inner: &StateInner) {
        #[cfg(test)]
        TEST_RUN_LOCK_COMPACTED_SCANS
            .with(|count| count.set(count.get() + inner.test_run_compacted.len()));
        let previous_membership = std::mem::take(&mut self.dir_key_by_run_id);
        self.targets.clear();
        self.by_parent.clear();
        self.by_observation_id.clear();
        self.audit_order.clear();
        self.non_durable_ids.clear();
        for row in inner.test_run_compacted.values() {
            if !row.compacted || row.summary.run_dir.is_empty() {
                continue;
            }
            if !inner
                .test_runs
                .compactions_durable
                .contains(&row.summary.run_id)
            {
                self.non_durable_ids.push(row.summary.run_id.clone());
                continue;
            }
            let key = test_run_path_key(&row.summary.run_dir);
            let parent_dir_key = FsPath::new(&row.summary.run_dir)
                .parent()
                .map(|parent| test_run_path_key(&test_run_display_path(parent)));
            if let Some(parent) = &parent_dir_key {
                self.by_parent
                    .entry(parent.clone())
                    .or_default()
                    .push(key.clone());
            }
            for obs in &row.observations {
                self.by_observation_id
                    .entry(obs.execution_id.clone())
                    .or_default()
                    .push(key.clone());
            }
            self.dir_key_by_run_id
                .insert(row.summary.run_id.clone(), key.clone());
            self.audit_order.push(key.clone());
            self.targets.insert(
                key,
                CompactedDirTarget {
                    run_id: row.summary.run_id.clone(),
                    run_dir: row.summary.run_dir.clone(),
                    parent_dir_key,
                    request_stamp: row.request_stamp,
                    results_stamp: row.results_stamp,
                    artifact_unavailable: row.artifact_unavailable,
                    artifact_conflict: row.artifact_conflict,
                    observation_ids: row
                        .observations
                        .iter()
                        .map(|obs| obs.execution_id.clone())
                        .collect(),
                },
            );
        }
        self.audit_order.sort();
        if self.audit_order.is_empty() {
            self.audit_cursor = 0;
        } else {
            self.audit_cursor %= self.audit_order.len();
        }
        if self.membership_generation == 0 || previous_membership != self.dir_key_by_run_id {
            self.membership_generation = self.membership_generation.saturating_add(1).max(1);
        }
        self.compacted_stamp = Some(inner.test_run_compacted.stamp());
        self.compactions_durable_stamp = Some(inner.test_runs.compactions_durable.stamp());
        self.durable_len = inner.test_runs.compactions_durable.len();
    }

    fn next_audit_batch(&mut self, budget: usize) -> Vec<String> {
        let total = self.audit_order.len();
        if total == 0 || budget == 0 {
            return Vec::new();
        }
        if self.audit_cursor >= total {
            self.audit_cursor = 0;
        }
        let take = budget.min(total);
        let mut batch = Vec::with_capacity(take);
        for offset in 0..take {
            let idx = (self.audit_cursor + offset) % total;
            batch.push(self.audit_order[idx].clone());
        }
        self.audit_cursor = (self.audit_cursor + take) % total;
        batch
    }
}

pub(crate) struct TestRunTrackedRepoUpdate {
    pub(crate) common_dir: PathBuf,
    pub(crate) full_scan: bool,
    pub(crate) tracked: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    pub(crate) removed: Vec<PathBuf>,
    pub(crate) hot_tracked: Vec<(PathBuf, Option<std::time::SystemTime>)>,
}

/// Partitioned tracked directories for `termal-test-runs`:
/// - `by_common`: per-repository tracked directories (`.git/worktrees`, main
///   `review-runs`, and linked worktree `review-runs`), enabling O(1) repo swap
///   on full scan and O(visited) partial updates without linearly walking all
///   historical worktrees under `StateInner`.
/// - `hot_dirs`: always-probed subset (`.git/worktrees`, main `review-runs`,
///   and hot/session worktree `review-runs`).
/// - `pending`: `test-*` run directories waiting for `request.json` or
///   `results.json`.
/// - `cold_order` + `cold_cursor`: round-robin slice for bounded O(1) idle
///   probing in `test_run_tracked_dirs_changed`.
/// - `dirty_probe_dirs`: cold directories noticed as changed by an idle probe
///   plus `review-runs` directories noted at test-run registration
///   (`note_registered_review_dir`) or re-queued after a transient `read_dir`
///   failure. The next rescan always visits them and clears their cached
///   directory settlement so equal-mtime registrations are still enumerated.
/// - `registered_retry_remaining`: bounded per-directory retry budget for
///   registered `review-runs` directories whose listing failed transiently so
///   idle ticks retry discovery even with unchanged directory mtime without
///   spinning indefinitely on permanent read errors.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunTrackedDirs {
    pub(crate) by_common: BTreeMap<PathBuf, BTreeMap<PathBuf, Option<std::time::SystemTime>>>,
    pub(crate) hot_dirs: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    pub(crate) pending: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    pub(crate) cold_order: Vec<(PathBuf, PathBuf)>,
    pub(crate) cold_cursor: usize,
    pub(crate) dirty_probe_dirs: HashSet<PathBuf>,
    pub(crate) registered_retry_remaining: BTreeMap<PathBuf, u8>,
}

impl TestRunTrackedDirs {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.by_common.values().all(BTreeMap::is_empty)
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&PathBuf, &Option<std::time::SystemTime>)> {
        self.by_common
            .values()
            .flat_map(|dirs| dirs.iter())
            .chain(self.pending.iter())
    }

    #[cfg(test)]
    pub(crate) fn snapshot_vec(&self) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
        self.iter()
            .map(|(dir, stamp)| (dir.clone(), *stamp))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn set_stamp_for_test(
        &mut self,
        predicate: impl Fn(&PathBuf) -> bool,
        new_stamp: Option<std::time::SystemTime>,
    ) -> bool {
        let mut updated = false;
        for (dir, stamp) in &mut self.pending {
            if predicate(dir) {
                *stamp = new_stamp;
                updated = true;
            }
        }
        for (dir, stamp) in &mut self.hot_dirs {
            if predicate(dir) {
                *stamp = new_stamp;
                updated = true;
            }
        }
        for repo_dirs in self.by_common.values_mut() {
            for (dir, stamp) in repo_dirs {
                if predicate(dir) {
                    *stamp = new_stamp;
                    updated = true;
                }
            }
        }
        updated
    }

    pub(crate) fn pending_dirs(&self) -> Vec<PathBuf> {
        #[cfg(test)]
        TEST_RUN_LOCK_TRACKED_OPS.with(|count| count.set(count.get() + self.pending.len()));
        self.pending.keys().cloned().collect()
    }

    pub(crate) fn note_registered_review_dir(&mut self, review_dir: PathBuf) {
        self.dirty_probe_dirs.insert(review_dir.clone());
        self.registered_retry_remaining
            .insert(review_dir, TEST_RUN_REGISTERED_DIR_RETRY_LIMIT);
    }

    pub(crate) fn has_dirty_probe_dirs(&self) -> bool {
        !self.dirty_probe_dirs.is_empty()
    }

    pub(crate) fn reconcile_registered_dir_retries(
        &mut self,
        active_review_dirs: &HashSet<PathBuf>,
        visited_review_dirs: &HashSet<PathBuf>,
        failed_review_dirs: &HashSet<PathBuf>,
        failed_worktree_roots: &HashMap<PathBuf, Option<std::time::SystemTime>>,
    ) -> Vec<PathBuf> {
        if self.registered_retry_remaining.is_empty() {
            return Vec::new();
        }
        let mut to_remove = Vec::new();
        let mut exhausted_worktree_roots = HashSet::new();
        for (dir, remaining) in &mut self.registered_retry_remaining {
            // A concurrent registration that arrived after this scan drained
            // `dirty_probe_dirs` has not been scanned yet; keep its budget intact.
            if self.dirty_probe_dirs.contains(dir) {
                continue;
            }
            let worktrees_dir = dir.parent().and_then(|admin| admin.parent());
            let worktrees_failed = worktrees_dir
                .is_some_and(|worktrees| failed_worktree_roots.contains_key(worktrees));
            if failed_review_dirs.contains(dir)
                || (worktrees_failed && !visited_review_dirs.contains(dir))
            {
                if *remaining > 0 {
                    *remaining -= 1;
                    self.dirty_probe_dirs.insert(dir.clone());
                } else {
                    if worktrees_failed && let Some(worktrees) = worktrees_dir {
                        exhausted_worktree_roots.insert(worktrees.to_path_buf());
                    }
                    to_remove.push(dir.clone());
                }
            } else if visited_review_dirs.contains(dir) || !active_review_dirs.contains(dir) {
                to_remove.push(dir.clone());
            }
        }
        for dir in to_remove {
            self.registered_retry_remaining.remove(&dir);
        }
        exhausted_worktree_roots.into_iter().collect()
    }

    pub(crate) fn take_dirty_probe_dirs(&mut self) -> Vec<PathBuf> {
        self.dirty_probe_dirs.drain().collect()
    }

    pub(crate) fn next_idle_probe_batch(
        &mut self,
        cold_budget: usize,
    ) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
        let mut batch = Vec::with_capacity(
            self.hot_dirs.len() + self.pending.len() + cold_budget.min(self.cold_order.len()),
        );
        let mut seen = HashSet::with_capacity(self.hot_dirs.len() + self.pending.len());
        for (dir, stamp) in &self.hot_dirs {
            if seen.insert(dir.clone()) {
                batch.push((dir.clone(), *stamp));
            }
        }
        for (dir, stamp) in &self.pending {
            if seen.insert(dir.clone()) {
                batch.push((dir.clone(), *stamp));
            }
        }
        let total = self.cold_order.len();
        if total > 0 && cold_budget > 0 {
            if self.cold_cursor >= total {
                self.cold_cursor = 0;
            }
            let mut added = 0usize;
            let mut visited = 0usize;
            while added < cold_budget && visited < total {
                let idx = (self.cold_cursor + visited) % total;
                visited += 1;
                let (common, dir) = &self.cold_order[idx];
                if let Some(stamp) = self.by_common.get(common).and_then(|map| map.get(dir)) {
                    if seen.insert(dir.clone()) {
                        batch.push((dir.clone(), *stamp));
                        added += 1;
                    }
                }
            }
            self.cold_cursor = (self.cold_cursor + visited) % total;
        }
        #[cfg(test)]
        TEST_RUN_LOCK_TRACKED_OPS.with(|count| count.set(count.get() + batch.len()));
        batch
    }

    pub(crate) fn apply_scan(
        &mut self,
        current_common_dirs: &HashSet<PathBuf>,
        repo_updates: Vec<TestRunTrackedRepoUpdate>,
        pending_dirs: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    ) {
        let before_repos = self.by_common.len();
        self.by_common
            .retain(|common, _| current_common_dirs.contains(common));
        let mut rebuild_cold_order = self.by_common.len() != before_repos;

        let mut next_hot = BTreeMap::new();
        #[cfg(test)]
        let mut lock_ops = pending_dirs.len();
        for update in repo_updates {
            for (dir, stamp) in update.hot_tracked {
                next_hot.insert(dir, stamp);
                #[cfg(test)]
                {
                    lock_ops += 1;
                }
            }
            if update.full_scan {
                self.by_common.insert(update.common_dir, update.tracked);
                rebuild_cold_order = true;
            } else {
                let entry = self.by_common.entry(update.common_dir).or_default();
                for removed_dir in update.removed {
                    if entry.remove(&removed_dir).is_some() {
                        rebuild_cold_order = true;
                    }
                    #[cfg(test)]
                    {
                        lock_ops += 1;
                    }
                }
                for (dir, stamp) in update.tracked {
                    if entry.insert(dir, stamp).is_none() {
                        rebuild_cold_order = true;
                    }
                    #[cfg(test)]
                    {
                        lock_ops += 1;
                    }
                }
            }
        }
        self.hot_dirs = next_hot;
        self.pending = pending_dirs;
        if rebuild_cold_order {
            self.cold_order.clear();
            for (common, dirs) in &self.by_common {
                for dir in dirs.keys() {
                    self.cold_order.push((common.clone(), dir.clone()));
                }
            }
            if self.cold_order.is_empty() {
                self.cold_cursor = 0;
            } else {
                self.cold_cursor %= self.cold_order.len();
            }
            #[cfg(test)]
            {
                lock_ops += self.cold_order.len();
            }
        }
        #[cfg(test)]
        TEST_RUN_LOCK_TRACKED_OPS.with(|count| count.set(count.get() + lock_ops));
    }
}

/// The runtime-only test-run index kept in `StateInner`, in list order. It
/// mirrors disk and is never persisted.
#[derive(Debug, Default)]
pub(crate) struct TestRunIndex {
    // Only the scanner holds this transient batch under StateInner. Its
    // internal lifecycle events precede index installation; public counters
    // are emitted once after installation at the final committed revision.
    pub(crate) transport_batch_pending: bool,
    pub(crate) transport_version: Arc<AtomicU64>,
    /// Scheduling hint only. Proof predicates are always recomputed when
    /// selection runs. A writer that changes a selection input clears it; a
    /// rescan selects only when it changed the index or this is cleared.
    pub(crate) compaction_examined_revision: Option<u64>,
    pub(crate) compactions_durable: PersistTracked<HashSet<String>>,
    pub(crate) compactions_revalidating: PersistTracked<HashSet<String>>,
    pub(crate) compaction_persistence: TestRunCompactionPersistence,
    pub(crate) compaction_stamps: HashMap<String, (TestRunFileStamp, TestRunFileStamp, bool)>,
    pub(crate) compacted_targets_cache: TestRunCompactedTargetsCache,
    pub(crate) registered: PersistTracked<HashSet<String>>,
    pub(crate) registration_failures: PersistTracked<HashSet<String>>,
    pub(crate) observations_durable: PersistTracked<HashSet<String>>,
    pub(crate) observations_failed: PersistTracked<HashSet<String>>,
    pub(crate) observation_persistence: TestRunObservationPersistence,
    pub(crate) observation_cursors: TestRunObservationCursors,
    pub(crate) lifecycle_revalidated: PersistTracked<BTreeSet<(String, String)>>,
    pub(crate) unclassified_commands: BTreeMap<String, TestRunUnclassifiedCommand>,
    pub(crate) typed_launch_turns: HashMap<String, TypedTestLaunchTurn>,
    // Original native executions that may outlive their prompt. Retain the
    // same job (including identity refusal and pending registration), never
    // reconstruct an execution from a later task notification.
    pub(crate) declared_executions: BTreeMap<String, Arc<Mutex<DeclaredRunExecution>>>,
    pub(crate) entries: TestRunEntries,
    /// Every run directory the last rescan parsed, listed or aged out, so a
    /// run whose files did not change is never parsed again. Aged-out runs
    /// outnumber listed ones as run directories accumulate.
    pub(crate) parsed: HashMap<PathBuf, Arc<TestRunDisk>>,
    /// The directories whose change means a run appeared or became readable,
    /// partitioned by repository common dir, hot/essential set, pending run
    /// dirs, and a bounded round-robin cold slice for O(1) idle probing.
    pub(crate) tracked_dirs: TestRunTrackedDirs,
    /// Cached directory listings keyed by modification time so quiescent
    /// worktrees and `review-runs` directories are not re-enumerated on every
    /// rescan.
    pub(crate) dir_cache: TestRunDirCache,
    /// Monotonic time of the last full directory sweep across all linked
    /// worktrees, used to bound fast `active` ticks without starving new
    /// worktree discovery.
    pub(crate) last_full_dir_scan: Option<std::time::Instant>,
    /// Monotonic time of the last full compacted-artifact loss/conflict audit.
    pub(crate) last_compacted_audit: Option<std::time::Instant>,
    /// Held for a whole rescan, so rescans never interleave: a scan that
    /// started earlier can never commit over a newer one.
    pub(crate) rescan: Arc<Mutex<()>>,
    /// When this host process first saw each indexed run, which decides
    /// whether a run already terminal then still gets a card
    /// (`test_run/cards.rs`).
    pub(crate) first_sight: HashMap<String, TestRunFirstSight>,
    /// Whether the card epoch is durable, so cards may be created.
    pub(crate) cards_enabled: bool,
    /// Set when cards become enabled in this process: the next scan
    /// re-evaluates every indexed run without a card once.
    pub(crate) cards_reevaluate: bool,
    /// Whether this process has completed a full scan. Until it has, an
    /// empty index says nothing, so no run wait settles.
    pub(crate) scanned_once: bool,
}

impl TestRunIndex {
    pub(crate) fn summaries(&self) -> Vec<TestRunSummary> {
        self.entries
            .iter()
            .map(|entry| entry.summary.clone())
            .collect()
    }

    /// A linear lookup for a single run. Loops over history rows use a set
    /// built once per pass (`test_run_indexed_ids`) instead.
    pub(crate) fn find(&self, run_id: &str) -> Option<&TestRunEntry> {
        #[cfg(test)]
        TEST_TEST_RUN_INDEX_FINDS.with(|count| count.set(count.get() + 1));
        // The first entry with this run id, as the linear scan found it.
        self.entries.with_run_id(run_id).next()
    }

    /// Whether the host judges some indexed run `running`. An `unknown` run
    /// does not count: nothing it does needs the fast rescan.
    fn any_running(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.summary.state == TestRunState::Running)
    }
}

/// A run read from disk with its state and project, before session
/// attribution, which needs the state lock.
pub(crate) struct TestRunScanned {
    pub(crate) disk: Arc<TestRunDisk>,
    pub(crate) state: TestRunState,
    pub(crate) unknown_reason: Option<TestRunUnknownReason>,
    pub(crate) project_id: Option<String>,
}

/// Why `state` is `unknown`. `processGone` and `noPid` are classified only
/// from results read after the liveness check that found the responsible
/// process gone, or no pid at all: a launcher writes its terminal results just
/// before it exits, so an earlier read can predate them. When that read after
/// the check failed, the reason is `resultsUnreadable`, never `processGone`.
/// When the bounded reads after checks ran out on a run still handing over,
/// the reason is not known.
fn test_run_unknown_reason(
    disk: &TestRunDisk,
    state: TestRunState,
    read_after_check_failed: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<TestRunUnknownReason> {
    if state != TestRunState::Unknown {
        return None;
    }
    // A grace copy may retain an already-confirmed reason, but a failed
    // replacement read must never establish a new disappearance proof.
    if disk.results.is_none()
        || read_after_check_failed
        || (disk.read_failures > 0 && disk.unknown_needs_read_after_check(state))
    {
        return Some(TestRunUnknownReason::ResultsUnreadable);
    }
    if disk.unknown_needs_read_after_check(state) {
        return None;
    }
    Some(match disk.responsible_pid() {
        Some(_) => TestRunUnknownReason::ProcessGone,
        None if disk.heartbeat_fresh_at(now) == Some(false) => TestRunUnknownReason::HeartbeatStale,
        None => TestRunUnknownReason::NoPid,
    })
}

/// Whether the background thread rescans on this tick: on every tick while a
/// run is `running`, at once when a tracked directory changed, and otherwise
/// once the idle interval has passed since the last rescan (or there has been
/// none). `dirs_changed` is only asked when nothing else decides.
#[cfg(test)]
pub(crate) fn test_run_rescan_due(
    active: bool,
    since_last_rescan: Option<Duration>,
    dirs_changed: impl FnOnce() -> bool,
) -> bool {
    test_run_rescan_origin(active, since_last_rescan, dirs_changed).is_some()
}

pub(crate) fn test_run_rescan_origin(
    active: bool,
    since_last_rescan: Option<Duration>,
    dirs_changed: impl FnOnce() -> bool,
) -> Option<&'static str> {
    if active {
        Some("active")
    } else if since_last_rescan.is_none() {
        Some("initial")
    } else if since_last_rescan.is_some_and(|since| since >= TEST_RUN_IDLE_RESCAN_INTERVAL) {
        Some("idle-backstop")
    } else if dirs_changed() {
        Some("directory-change")
    } else {
        None
    }
}

/// The session id `reference` names: an id of a visible session, or the name
/// of exactly one visible root session (not a delegation child), compared
/// without case, as the mailbox resolves `--to`.
pub(crate) fn test_run_resolve_session(
    inner: &impl TestRunProjectionSource,
    reference: &str,
) -> Option<String> {
    let reference = reference.trim();
    // A mailbox-only locator cannot become an owner/notification principal by
    // matching a session's display name.
    if !matches!(mailbox_reference_handle(reference), Ok(None)) {
        return None;
    }
    if let Some(session) = inner.projection_session_by_id(reference) {
        return (!session.hidden).then(|| reference.to_owned());
    }
    let mut matches = inner
        .projection_sessions()
        .filter(|row| !row.hidden && !row.child && row.name.eq_ignore_ascii_case(reference));
    let found = matches.next()?;
    matches.next().is_none().then(|| found.id.to_owned())
}

/// The project a run belongs to: the project rooted at its worktree, else the
/// one with the longest root containing it, else the one with the smallest id
/// sharing its Git common directory.
fn test_run_project_id(
    worktree_key: &str,
    projects: &[(String, String, Option<PathBuf>)],
    common_key: &FsPath,
) -> Option<String> {
    if let Some((id, _, _)) = projects.iter().find(|(_, root, _)| root == worktree_key) {
        return Some(id.clone());
    }
    let containing = projects
        .iter()
        .filter(|(_, root, _)| worktree_key.starts_with(&format!("{root}/")))
        .max_by_key(|(_, root, _)| root.len());
    if let Some((id, _, _)) = containing {
        return Some(id.clone());
    }
    projects
        .iter()
        .filter(|(_, _, common)| common.as_deref() == Some(common_key))
        .map(|(id, _, _)| id.clone())
        .min()
}

fn test_run_registered_project_id(
    inner: &impl TestRunProjectionSource,
    disk: &TestRunDisk,
) -> Option<String> {
    test_run_matching_registration(inner, disk)
        .filter(|_| inner.projection_index().registered.contains(&disk.run_id))
        .and_then(|row| row.project_id.clone())
        .filter(|id| inner.projection_project_exists(id))
}

// Registration can become durable between scans. Read/wait boundaries must
// derive authority from that current proof, not the scanner's older summary.
pub(crate) fn test_run_effective_project_id(
    inner: &impl TestRunProjectionSource,
    entry: &TestRunEntry,
) -> Option<String> {
    test_run_registered_project_id(inner, &entry.disk)
        .or_else(|| entry.discovered_project_id.clone())
}

#[cfg(test)]
pub(crate) fn test_run_summary(inner: &StateInner, scanned: &TestRunScanned) -> TestRunSummary {
    test_run_summary_from_observations(inner, scanned, inner.test_run_observations.values())
}

pub(crate) fn test_run_summary_from_observations<'a>(
    inner: &impl TestRunProjectionSource,
    scanned: &TestRunScanned,
    observations: impl IntoIterator<Item = &'a TestRunCommandObservation> + Clone,
) -> TestRunSummary {
    #[cfg(test)]
    if let Some(started) = TEST_RUN_SUMMARY_STARTED.with(|slot| slot.borrow_mut().take()) {
        started();
    }
    if let Some(compacted) = inner
        .projection_compacted()
        .get(&scanned.disk.run_id)
        .filter(|row| row.compacted && test_run_compact_is_installed(inner, row))
    {
        return test_run_compacted_summary(inner, compacted);
    }
    let disk = &scanned.disk;
    let results = disk.results.as_ref();
    let stages = disk.stages();
    let registration =
        test_run_registration_view_from_observations(inner, disk, observations.clone());
    // A durable registration captures the initiating project's authority.
    // Filesystem discovery can choose another project with an overlapping
    // root/common directory; notification routing does not transfer ownership.
    let project_id =
        test_run_registered_project_id(inner, disk).or_else(|| scanned.project_id.clone());
    // Found among all stages, so a running stage past the kept ones counts.
    let current_stage = results.and_then(|results| results.current_stage.clone());
    let mut summary = TestRunSummary {
        registration,
        run_id: disk.run_id.clone(),
        project_id,
        worktree: disk.worktree.clone(),
        run_dir: test_run_display_path(&disk.run_dir),
        preset: disk.preset,
        command: disk.command.clone(),
        command_truncated: disk.command_truncated,
        detached: disk.detached,
        state: scanned.state,
        unknown_reason: scanned.unknown_reason,
        interrupted: results.is_some_and(|results| results.interrupted),
        current_stage,
        stages,
        owner_session_id: disk
            .owner
            .as_deref()
            .and_then(|owner| test_run_resolve_session(inner, owner)),
        notify_to: disk.notify_to.clone(),
        notify_session_id: disk
            .notify_to
            .as_deref()
            .and_then(|target| test_run_resolve_session(inner, target)),
        started_at: disk.started_at.clone(),
        ended_at: results.and_then(|results| results.ended.clone()),
        exit_code: results.and_then(|results| results.exit_code),
        error: results.and_then(|results| results.error.clone()),
        detail_version: results.map(|results| results.digest.clone()),
    };
    test_run_enrich_artifact_summary_from_observations(
        inner,
        &mut summary,
        Some(disk),
        observations,
    );
    summary
}

/// Membership only: the caller retains removal ordering, publication and the
/// previous entries needed when a delta cannot be sent.
pub(crate) fn test_run_removed_ids<'a>(
    previous_ids: impl IntoIterator<Item = &'a str>,
    current_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let current_ids: HashSet<&str> = current_ids.into_iter().collect();
    previous_ids
        .into_iter()
        .filter(|id| !current_ids.contains(*id))
        .map(str::to_owned)
        .collect()
}

/// The index after a rescan whose deltas were not all sent: a run whose delta
/// was not sent keeps its previous entry (stays absent if it was new, stays
/// listed if it was removed), so the index never claims a change clients did
/// not receive, and the next rescan finds the difference again and sends it.
pub(crate) fn test_run_settle_entries(
    mut entries: Vec<TestRunEntry>,
    before: &HashMap<String, TestRunEntry>,
    unsent_changed: &HashSet<String>,
    unsent_removed: &[String],
) -> Vec<TestRunEntry> {
    entries.retain_mut(|entry| {
        if !unsent_changed.contains(&entry.summary.run_id) {
            return true;
        }
        match before.get(&entry.summary.run_id) {
            Some(old) => {
                *entry = old.clone();
                true
            }
            None => false,
        }
    });
    entries.extend(
        unsent_removed
            .iter()
            .filter_map(|run_id| before.get(run_id).cloned()),
    );
    entries.sort_by(|left, right| test_run_list_order(&left.disk, &right.disk));
    entries
}

/// Newest first by start time, then by run id.
fn test_run_list_order(left: &TestRunDisk, right: &TestRunDisk) -> std::cmp::Ordering {
    right
        .started_at
        .cmp(&left.started_at)
        .then_with(|| left.run_id.cmp(&right.run_id))
}

impl AppState {
    /// Rescans every local project's run directories and publishes what
    /// changed. Returns whether any indexed run is `running`, which sets the
    /// next rescan's interval.
    #[cfg(test)]
    pub(crate) fn refresh_test_runs(&self) -> bool {
        self.refresh_test_runs_from("direct")
    }

    pub(crate) fn refresh_test_runs_from(&self, origin: &'static str) -> bool {
        self.refresh_test_runs_from_with_clock(origin, &std::time::Instant::now)
    }

    pub(crate) fn refresh_test_runs_from_with_clock(
        &self,
        origin: &'static str,
        scan_clock: &dyn Fn() -> std::time::Instant,
    ) -> bool {
        self.refresh_test_runs_at_from(
            chrono::Utc::now(),
            origin,
            &test_run_process_writer_may_be_alive,
            &|inner, event| self.publish_delta_locked(inner, event.clone()),
            scan_clock,
        )
    }

    /// The rescan with process liveness and delta publication injected, so
    /// tests can fix which pids are alive and observe each publication.
    /// `writer_may_be_alive` gets a recorded pid and when the file carrying
    /// it was last written. `publish` is called under the state lock that
    /// allocated the event's revision.
    #[cfg(test)]
    pub(crate) fn refresh_test_runs_with(
        &self,
        writer_may_be_alive: &TestRunLiveness,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
    ) -> bool {
        self.refresh_test_runs_at_with(chrono::Utc::now(), writer_may_be_alive, publish)
    }

    /// One observation time for the scan, including cached parses and
    /// post-liveness rereads. Tests inject time without a state-wide clock.
    #[cfg(test)]
    pub(crate) fn refresh_test_runs_at_with(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        writer_may_be_alive: &TestRunLiveness,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
    ) -> bool {
        self.refresh_test_runs_at_from(
            now,
            "direct",
            writer_may_be_alive,
            publish,
            &std::time::Instant::now,
        )
    }

    fn refresh_test_runs_at_from(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        origin: &'static str,
        writer_may_be_alive: &TestRunLiveness,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
        scan_clock: &dyn Fn() -> std::time::Instant,
    ) -> bool {
        let trace = self.test_run_phase_traces.begin(
            "rescan",
            None,
            &Uuid::new_v4().to_string(),
            std::time::Instant::now(),
        );
        let mut points = trace.buffer();
        let mut work = TestRunRescanTrace {
            origin,
            ..Default::default()
        };
        let published_events = std::cell::Cell::new(0usize);
        let publish = &|inner: &StateInner, event: &DeltaEvent| {
            published_events.set(published_events.get() + 1);
            publish(inner, event);
        };
        // One rescan at a time, from its first read to its last commit. A
        // rescan that panicked leaves nothing half-done behind the lock, so a
        // poisoned lock is still taken.
        points.mark("serialization_requested");
        let rescan = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .test_runs
            .rescan
            .clone();
        let _serialized = rescan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        points.mark("rescan_acquired");
        // Project roots and the previous parses, taken under the lock; all
        // disk reads happen without it. The parse cache is moved out, not
        // copied: rescans are serialized, so only this one uses it.
        // The card map and the published detail versions are copied too: they
        // decide the retention exemption and which failure excerpts to read
        // before the lock.
        let scan_started = scan_clock();
        let scan_system_now = std::time::SystemTime::now();
        points.mark("roots_requested");
        let (
            roots,
            mut previous,
            card_refs,
            _retained_runs,
            published_versions,
            reevaluate_cards,
            mut compacted_cache,
            excluded_compacted_ids,
            live_observation_ids,
            mut compact_stamps,
            mut dir_cache,
            pending_tracked_dirs,
            dirty_probe_dirs,
            session_workdirs,
            last_full_dir_scan,
            last_compacted_audit,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            points.mark("roots_acquired");
            let roots: Vec<(String, String)> = inner
                .projects
                .iter()
                .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
                .map(|project| (project.id.clone(), project.root_path.clone()))
                .collect();
            let published_versions: HashMap<String, Option<String>> = inner
                .test_runs
                .entries
                .iter()
                .map(|entry| {
                    (
                        entry.summary.run_id.clone(),
                        entry.summary.detail_version.clone(),
                    )
                })
                .collect();
            // Only a card that can still take its terminal snapshot keeps its
            // run indexed: one in its session's in-memory window. A card out
            // of that window is not updated yet (tm-ncc6.13.4), so exempting
            // its run would keep it past the retention cap for good.
            // A run a pending wait names stays too, so the wait settles with
            // its verdict, not as not indexed.
            let retained_runs: HashSet<String> = inner
                .test_run_cards
                .iter()
                .filter(|(_, card)| !card.terminal && test_run_card_is_resident(&inner, card))
                .map(|(run_id, _)| run_id.clone())
                .chain(
                    inner
                        .test_run_waits
                        .iter()
                        .flat_map(|wait| wait.run_ids.iter().cloned()),
                )
                .chain(inner.test_run_registrations.keys().cloned())
                .chain(
                    inner
                        .sessions
                        .iter()
                        .flat_map(|record| &record.engram.carried_checks)
                        .filter_map(|carried| carried.run_directory.as_ref())
                        .filter_map(|directory| {
                            directory
                                .file_name()
                                .and_then(|name| name.to_str())
                                .map(str::to_owned)
                        }),
                )
                .collect();
            let excluded_compacted_ids: HashSet<String> = inner
                .test_runs
                .entries
                .iter()
                .map(|entry| entry.summary.run_id.clone())
                .chain(inner.test_run_registrations.keys().cloned())
                .collect();
            let live_observation_ids: HashSet<String> =
                inner.test_run_observations.keys().cloned().collect();
            if !inner.test_runs.compacted_targets_cache.is_valid(&inner) {
                let mut rebuilt = std::mem::take(&mut inner.test_runs.compacted_targets_cache);
                rebuilt.rebuild(&inner);
                inner.test_runs.compacted_targets_cache = rebuilt;
            } else {
                inner
                    .test_runs
                    .compacted_targets_cache
                    .compactions_durable_stamp = Some(inner.test_runs.compactions_durable.stamp());
            }
            let compacted_cache = std::mem::take(&mut inner.test_runs.compacted_targets_cache);
            let pending_tracked_dirs = inner.test_runs.tracked_dirs.pending_dirs();
            // Seed bounded retry tracking once on the initial boot scan for any
            // registrations restored from persistence; steady-state ticks stay
            // event-driven via `note_registered_review_dir` with zero lock-held
            // iteration over retained registrations.
            if !inner.test_runs.scanned_once && !inner.test_run_registrations.is_empty() {
                #[cfg(test)]
                TEST_RUN_REGISTRATION_DISCOVERY_VISITS
                    .with(|count| count.set(count.get() + inner.test_run_registrations.len()));
                let startup_dirs: Vec<PathBuf> = inner
                    .test_run_registrations
                    .values()
                    .filter_map(|registration| {
                        let parent = FsPath::new(&registration.run_directory).parent()?;
                        Some(normalize_user_facing_path(parent).components().collect())
                    })
                    .collect();
                for review_dir in startup_dirs {
                    inner
                        .test_runs
                        .tracked_dirs
                        .registered_retry_remaining
                        .entry(review_dir)
                        .or_insert(TEST_RUN_REGISTERED_DIR_RETRY_LIMIT);
                }
            }
            let dirty_probe_dirs = inner.test_runs.tracked_dirs.take_dirty_probe_dirs();
            let session_workdirs: Vec<String> = inner
                .sessions
                .iter()
                .filter(|record| {
                    record.is_local_session()
                        && (record.session.status == SessionStatus::Active
                            || !record.engram.active_turn_checks.is_empty()
                            || !record.engram.carried_checks.is_empty()
                            || record.engram.observed_source_root().is_some())
                })
                .flat_map(|record| {
                    let mut dirs = Vec::new();
                    if !record.session.workdir.trim().is_empty() {
                        dirs.push(record.session.workdir.clone());
                    }
                    if let Some(source) = record.engram.observed_source_root() {
                        if !source.root.trim().is_empty() {
                            dirs.push(source.root.clone());
                        }
                    }
                    dirs
                })
                .collect();
            let last_full_dir_scan = inner.test_runs.last_full_dir_scan;
            let last_compacted_audit = inner.test_runs.last_compacted_audit;
            (
                roots,
                std::mem::take(&mut inner.test_runs.parsed),
                inner.test_run_cards.clone(),
                retained_runs,
                published_versions,
                inner.test_runs.cards_enabled && inner.test_runs.cards_reevaluate,
                compacted_cache,
                excluded_compacted_ids,
                live_observation_ids,
                std::mem::take(&mut inner.test_runs.compaction_stamps),
                std::mem::take(&mut inner.test_runs.dir_cache),
                pending_tracked_dirs,
                dirty_probe_dirs,
                session_workdirs,
                last_full_dir_scan,
                last_compacted_audit,
            )
        };
        let is_compacted_installed = |target: &CompactedDirTarget| -> bool {
            !excluded_compacted_ids.contains(&target.run_id)
                && target
                    .observation_ids
                    .iter()
                    .all(|id| !live_observation_ids.contains(id))
        };
        let forced_full_scan = matches!(origin, "direct" | "wait-forced" | "initial");
        let direct_directory_change = origin == "directory-change" && dirty_probe_dirs.is_empty();
        let audit_compacted_due = forced_full_scan
            || last_compacted_audit.is_none_or(|at| {
                scan_started.saturating_duration_since(at) >= TEST_RUN_COMPACTED_AUDIT_INTERVAL
            });
        let periodic_dir_sweep_due = forced_full_scan
            || origin == "idle-backstop"
            || audit_compacted_due
            || last_full_dir_scan.is_none_or(|at| {
                scan_started.saturating_duration_since(at) >= TEST_RUN_IDLE_RESCAN_INTERVAL
            });
        let cold_sweep_budget = if forced_full_scan || direct_directory_change {
            None
        } else if periodic_dir_sweep_due {
            Some(TEST_RUN_COLD_DIR_SWEEP_BATCH)
        } else {
            Some(0)
        };
        // Always compute the hot review-dir set (even on forced scans) so
        // `TestRunTrackedDirs::hot_dirs` preserves active/recent/session
        // worktrees immediately after forced/initial scans as well.
        let hot_review_dirs = {
            let hot_window = {
                #[cfg(test)]
                {
                    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE
                        .with(std::cell::Cell::get)
                        .unwrap_or(TEST_RUN_HOT_REVIEW_DIR_WINDOW)
                }
                #[cfg(not(test))]
                {
                    TEST_RUN_HOT_REVIEW_DIR_WINDOW
                }
            };
            let mut hot = HashSet::<PathBuf>::new();
            for (run_dir, disk) in &previous {
                let clean_terminal = disk.read_failures == 0
                    && disk.locator_identity.is_some()
                    && disk
                        .results
                        .as_ref()
                        .and_then(|results| results.terminal_state)
                        .is_some();
                if !clean_terminal {
                    if let Some(parent) = run_dir.parent() {
                        hot.insert(parent.to_path_buf());
                    }
                }
            }
            for dir in &pending_tracked_dirs {
                if let Some(parent) = dir.parent() {
                    hot.insert(parent.to_path_buf());
                }
            }
            for dir in &dirty_probe_dirs {
                if dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("test-"))
                {
                    if let Some(parent) = dir.parent() {
                        hot.insert(parent.to_path_buf());
                    }
                } else {
                    if let Some(cached) = dir_cache.review_dirs.get_mut(dir) {
                        cached.settled_when_enumerated = false;
                        cached.compacted_only_at_gen = None;
                    }
                    if let Some(worktrees_dir) = dir.parent().and_then(|admin| admin.parent()) {
                        let missing_from_cache = dir_cache
                            .worktrees
                            .get(worktrees_dir)
                            .is_none_or(|cached| cached.entries.binary_search(dir).is_err());
                        if missing_from_cache {
                            dir_cache.failed_worktrees_stamps.remove(worktrees_dir);
                            if let Some(cached_worktrees) =
                                dir_cache.worktrees.get_mut(worktrees_dir)
                            {
                                cached_worktrees.settled_when_enumerated = false;
                            }
                        }
                    }
                    hot.insert(dir.clone());
                }
            }
            let resolve_linked_worktree_review_dir =
                |workdir: &str, dot_git: &FsPath| -> Option<(PathBuf, bool)> {
                    let text = fs::read_to_string(dot_git).ok()?;
                    let raw_gitdir = text.trim().strip_prefix("gitdir:")?.trim();
                    let gitdir = FsPath::new(workdir).join(raw_gitdir);
                    match fs::canonicalize(&gitdir) {
                        Ok(canonical_gitdir) => Some((
                            normalize_user_facing_path(&canonical_gitdir).join("review-runs"),
                            true,
                        )),
                        Err(_) => Some((
                            normalize_user_facing_path(&gitdir).join("review-runs"),
                            false,
                        )),
                    }
                };
            let revalidate_workdir_cache = forced_full_scan || audit_compacted_due;
            let mut seen_workdirs = HashSet::<String>::new();
            for workdir in &session_workdirs {
                if !seen_workdirs.insert(workdir.clone()) {
                    continue;
                }
                let dot_git = FsPath::new(workdir).join(".git");
                let dot_git_stamp = fs::metadata(&dot_git)
                    .ok()
                    .filter(|meta| meta.is_file())
                    .and_then(|meta| Some((meta.len(), meta.modified().ok()?)));
                let resolved = match dot_git_stamp {
                    None => {
                        dir_cache.workdir_review_dirs.remove(workdir);
                        None
                    }
                    Some(stamp) => {
                        if !revalidate_workdir_cache {
                            if let Some((cached_stamp, cached_dir)) =
                                dir_cache.workdir_review_dirs.get(workdir)
                            {
                                if *cached_stamp == stamp {
                                    hot.insert(cached_dir.clone());
                                    continue;
                                }
                            }
                        }
                        if let Some((review_dir, canonicalized)) =
                            resolve_linked_worktree_review_dir(workdir, &dot_git)
                        {
                            if canonicalized {
                                dir_cache
                                    .workdir_review_dirs
                                    .insert(workdir.clone(), (stamp, review_dir.clone()));
                            } else {
                                dir_cache.workdir_review_dirs.remove(workdir);
                            }
                            Some(review_dir)
                        } else {
                            dir_cache.workdir_review_dirs.remove(workdir);
                            None
                        }
                    }
                };
                if let Some(review_dir) = resolved {
                    hot.insert(review_dir);
                }
            }
            dir_cache
                .workdir_review_dirs
                .retain(|workdir, _| seen_workdirs.contains(workdir));
            if !hot_window.is_zero() {
                for (review_dir, cached) in &dir_cache.review_dirs {
                    if cached.stamp.is_some_and(|modified| {
                        scan_system_now
                            .duration_since(modified)
                            .is_ok_and(|age| age < hot_window)
                    }) {
                        hot.insert(review_dir.clone());
                    }
                }
            }
            hot
        };
        // Identify any review-runs directory containing a compacted run that is
        // currently uninstalled (present in `entries`, `test_run_registrations`,
        // or `test_run_observations`) so `compacted_only_at_gen` never hides it.
        let mut uninstalled_compacted_dirs = HashSet::<PathBuf>::new();
        for run_id in &excluded_compacted_ids {
            if let Some(dir_key) = compacted_cache.dir_key_by_run_id.get(run_id) {
                if let Some(target) = compacted_cache.targets.get(dir_key) {
                    if let Some(parent) = FsPath::new(&target.run_dir).parent() {
                        uninstalled_compacted_dirs.insert(normalize_user_facing_path(parent));
                    }
                }
            }
        }
        for obs_id in &live_observation_ids {
            if let Some(dir_keys) = compacted_cache.by_observation_id.get(obs_id) {
                for dir_key in dir_keys {
                    if let Some(target) = compacted_cache.targets.get(dir_key) {
                        if let Some(parent) = FsPath::new(&target.run_dir).parent() {
                            uninstalled_compacted_dirs.insert(normalize_user_facing_path(parent));
                        }
                    }
                }
            }
        }
        points.mark("roots_taken");
        work.roots = roots.len();
        trace.flush(&mut points, Some(&work));
        #[cfg(test)]
        if let Some(ready) = TEST_HISTORY_SCAN_READY.with(|slot| slot.borrow_mut().take()) {
            // StateInner is released; no SQLite connection is held here.
            // The scanner retains its normal serialization guard throughout.
            ready();
        }
        let mut projects = Vec::new();
        let mut common_dirs: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        for (id, root) in roots {
            // Enumerate the canonical directory itself, not just a canonical
            // map key. A linked worktree's commondir contains ../..; keeping
            // that spelling would change run locators when another project
            // stops supplying the shared repository's scan root.
            let common_key = test_runs_git_common_dir(FsPath::new(&root))
                .map(|common| fs::canonicalize(&common).unwrap_or(common));
            let common = common_key
                .as_ref()
                .map(|canonical| normalize_user_facing_path(canonical));
            if let (Some(common), Some(key)) = (&common, &common_key) {
                common_dirs
                    .entry(key.clone())
                    .or_insert_with(|| common.clone());
            }
            projects.push((id, test_run_path_key(&root), common_key));
        }
        let mut scanned = Vec::new();
        let mut parsed = HashMap::new();
        let mut seen = HashSet::new();
        let mut repo_tracked_updates = Vec::<TestRunTrackedRepoUpdate>::new();
        let mut pending_tracked_updates = BTreeMap::<PathBuf, Option<std::time::SystemTime>>::new();
        let mut audited_compacted_ids = HashSet::new();
        let mut changed_review_dir_keys = HashSet::new();
        let mut compacted_unavailable_updates = HashMap::<String, bool>::new();
        let mut compacted_conflict_updates = HashMap::<String, bool>::new();
        let mut compacted_conflict_candidates = Vec::<(
            String,
            TestRunFileStamp,
            TestRunFileStamp,
            Option<TestRunDisk>,
        )>::new();
        let mut all_common_dirs_full_scanned = !common_dirs.is_empty() || forced_full_scan;
        let mut current_common_dirs = HashSet::<PathBuf>::new();
        let mut active_worktree_dirs = HashSet::<PathBuf>::new();
        let mut active_review_dirs = HashSet::<PathBuf>::new();
        let mut visited_review_dirs_all = HashSet::<PathBuf>::new();
        let mut failed_review_dirs_all = HashSet::<PathBuf>::new();
        let mut failed_worktree_roots = HashMap::<PathBuf, Option<std::time::SystemTime>>::new();
        let bypass_dir_cache = forced_full_scan;
        let bypass_periodic_cache = audit_compacted_due;
        let full_scan_requested = forced_full_scan || direct_directory_change;
        let compacted_only_gen = (!forced_full_scan && compacted_cache.membership_generation > 0)
            .then_some(compacted_cache.membership_generation);
        let common_dir_list: Vec<(PathBuf, PathBuf)> = common_dirs.into_iter().collect();
        let repo_count = common_dir_list.len();
        let active_repo_cursor = if bypass_periodic_cache {
            dir_cache.audit_repo_sweep_cursor
        } else {
            dir_cache.repo_sweep_cursor
        };
        let repo_start = if repo_count == 0 {
            0
        } else {
            active_repo_cursor % repo_count
        };
        let mut remaining_cold_budget = cold_sweep_budget;
        let mut next_repo_cursor = repo_start;
        // Phase 1: rotate cold-sweep budget allocation across repositories so
        // every repository gets fair coverage without starving later repos.
        let mut repo_scans = Vec::<(usize, TestRunDirectoryScan)>::with_capacity(repo_count);
        for offset in 0..repo_count {
            let repo_idx = (repo_start + offset) % repo_count;
            let (_common_key, common_dir) = &common_dir_list[repo_idx];
            current_common_dirs.insert(common_dir.clone());
            let dir_scan = test_runs_directories_cached(
                common_dir,
                &mut dir_cache,
                scan_system_now,
                Some(&hot_review_dirs),
                full_scan_requested,
                bypass_dir_cache,
                remaining_cold_budget,
                bypass_periodic_cache,
                compacted_only_gen,
                &uninstalled_compacted_dirs,
            );
            if let Some(remaining) = &mut remaining_cold_budget {
                *remaining = remaining.saturating_sub(dir_scan.cold_dirs_probed);
                if dir_scan.cold_dirs_probed > 0 {
                    next_repo_cursor = (repo_idx + 1) % repo_count;
                }
            }
            repo_scans.push((repo_idx, dir_scan));
        }
        if bypass_periodic_cache {
            dir_cache.audit_repo_sweep_cursor = next_repo_cursor;
        } else {
            dir_cache.repo_sweep_cursor = next_repo_cursor;
        }
        // Phase 2: sort scans back into canonical `BTreeMap` repository order
        // before processing runs so duplicate `run_id` resolution via `seen`
        // stays deterministic across rotated sweeps.
        repo_scans.sort_by_key(|(repo_idx, _)| *repo_idx);
        for (repo_idx, dir_scan) in repo_scans {
            let (common_key, common_dir) = &common_dir_list[repo_idx];
            repo_tracked_updates.push(TestRunTrackedRepoUpdate {
                common_dir: common_dir.clone(),
                full_scan: dir_scan.full_scan_performed,
                tracked: dir_scan.tracked.into_iter().collect(),
                removed: dir_scan.removed_review_dirs,
                hot_tracked: dir_scan.hot_tracked,
            });
            all_common_dirs_full_scanned &= dir_scan.full_scan_performed;
            if dir_scan.worktrees_read_failed {
                failed_worktree_roots
                    .insert(dir_scan.worktrees_dir.clone(), dir_scan.worktrees_stamp);
            }
            active_worktree_dirs.insert(dir_scan.worktrees_dir);
            active_review_dirs.extend(dir_scan.active_review_dirs);
            visited_review_dirs_all.extend(dir_scan.visited_review_dirs.iter().cloned());
            failed_review_dirs_all.extend(dir_scan.failed_review_dirs.iter().cloned());
            for changed_dir in &dir_scan.changed_review_dirs {
                changed_review_dir_keys
                    .insert(test_run_path_key(&test_run_display_path(changed_dir)));
            }
            let mut non_compacted_parent_dirs = HashSet::<PathBuf>::new();
            for run_dir in dir_scan.runs {
                let run_dir_key = test_run_path_key(&test_run_display_path(&run_dir));
                if let Some(compacted) = compacted_cache
                    .targets
                    .get(&run_dir_key)
                    .filter(|target| is_compacted_installed(target))
                {
                    let in_changed_dir = compacted
                        .parent_dir_key
                        .as_ref()
                        .is_some_and(|parent| changed_review_dir_keys.contains(parent));
                    if !forced_full_scan && !in_changed_dir {
                        continue;
                    }
                    audited_compacted_ids.insert(compacted.run_id.clone());
                    let request_stamp = test_run_file_stamp(&run_dir.join("request.json"));
                    let results_stamp = test_run_file_stamp(&run_dir.join("results.json"));
                    let unavailable_now = request_stamp.is_none() || results_stamp.is_none();
                    if unavailable_now != compacted.artifact_unavailable {
                        compacted_unavailable_updates
                            .insert(compacted.run_id.clone(), unavailable_now);
                    }
                    if let Some((request, results, cached_conflict)) =
                        compact_stamps.get(&compacted.run_id).copied()
                    {
                        if request == request_stamp && results == results_stamp {
                            if cached_conflict != compacted.artifact_conflict {
                                compacted_conflict_updates
                                    .insert(compacted.run_id.clone(), cached_conflict);
                            }
                            continue;
                        }
                    }
                    if request_stamp == compacted.request_stamp
                        && results_stamp == compacted.results_stamp
                    {
                        compact_stamps.insert(
                            compacted.run_id.clone(),
                            (request_stamp, results_stamp, false),
                        );
                        if compacted.artifact_conflict {
                            compacted_conflict_updates.insert(compacted.run_id.clone(), false);
                        }
                        continue;
                    }
                    let disk = TestRunDisk::read(&run_dir, None);
                    compacted_conflict_candidates.push((
                        compacted.run_id.clone(),
                        request_stamp,
                        results_stamp,
                        disk,
                    ));
                    // A retained identity never returns as a fresh discovery.
                    // Contradictions surface on its original minimal record.
                    continue;
                }
                if let Some(parent) = run_dir.parent() {
                    non_compacted_parent_dirs.insert(parent.to_path_buf());
                }
                let earlier = previous.remove(&run_dir);
                let parent_changed = run_dir
                    .parent()
                    .is_some_and(|parent| dir_scan.changed_review_dirs.contains(parent));
                let parent_visited_for_revalidation = periodic_dir_sweep_due
                    && run_dir
                        .parent()
                        .is_some_and(|parent| dir_scan.visited_review_dirs.contains(parent));
                let fast_terminal_reuse = dir_scan.active_partial_scan
                    && !parent_changed
                    && !parent_visited_for_revalidation
                    && earlier.as_ref().is_some_and(|disk| {
                        disk.read_failures == 0
                            && disk.locator_identity.is_some()
                            && disk
                                .results
                                .as_ref()
                                .and_then(|results| results.terminal_state)
                                .is_some()
                    });
                let (dir_stamp, disk) = if fast_terminal_reuse {
                    (None, earlier.expect("fast_terminal_reuse verified Some"))
                } else {
                    // A run directory still waiting for a file is stamped before
                    // its files are read: the launcher creates the directory, then
                    // renames `request.json` and then `results.json` into it, so a
                    // file arriving after this rescan's read changes the stamp.
                    let dir_stamp = earlier
                        .as_ref()
                        .is_none_or(|disk| disk.results.is_none() || disk.read_failures > 0)
                        .then(|| test_run_dir_stamp(&run_dir));
                    let request_stamp = test_run_file_stamp(&run_dir.join("request.json"));
                    let results_stamp = test_run_file_stamp(&run_dir.join("results.json"));
                    // An entry that kept an earlier read after a failed one is
                    // read again whatever its stamps say, and so is one whose read
                    // failed outright: the failure may be transient. Results read
                    // whole that do not parse read the same way again while both
                    // stamps are unchanged, so that entry is kept: a new one on
                    // every pass would defeat the history projection cache and
                    // republish all state. It stays unknown (results unreadable),
                    // and any stamp change reads it again.
                    let disk = match earlier {
                        Some(disk)
                            if (disk.read_failures == 0 || disk.results_malformed)
                                && disk.locator_identity.is_some()
                                && disk.request_stamp == request_stamp
                                && disk.results_stamp == results_stamp =>
                        {
                            disk
                        }
                        earlier => match TestRunDisk::read_classified(&run_dir, earlier.as_deref())
                        {
                            TestRunRead::Run(disk) => Arc::new(disk),
                            TestRunRead::Pending => {
                                if let Some(stamp) = dir_stamp {
                                    pending_tracked_updates.insert(run_dir.clone(), stamp);
                                }
                                continue;
                            }
                            TestRunRead::Unsupported => continue,
                        },
                    };
                    (dir_stamp, disk)
                };
                parsed.insert(run_dir.clone(), disk.clone());
                // Run ids are random, so a repeat means a copied directory. The
                // first in sorted order wins on every scan; nothing is logged,
                // since the rescan would repeat the line every few seconds.
                if !seen.insert(disk.run_id.clone()) {
                    continue;
                }
                let mut disk = disk;
                let mut state = disk.state_at(writer_may_be_alive, now);
                // An earlier disappearance confirmation cannot settle a
                // later observation after renewed heartbeat/PID liveness.
                if state == TestRunState::Running && disk.confirmed_unknown.is_some() {
                    Arc::make_mut(&mut disk).confirmed_unknown = None;
                    parsed.insert(run_dir.clone(), disk.clone());
                }
                let mut read_after_check_failed = false;
                // Unknown from results read before the check that found the
                // process gone: the launcher may have written its terminal
                // results and exited in between. Read them once more, now that
                // the check is behind us, and judge from that read. A read that
                // names another responsible process (a detached run's creator
                // handing over to its worker) was itself made before that
                // process's check, so it is judged the same way again.
                for _ in 0..TEST_RUN_READS_AFTER_CHECK_MAX {
                    if !disk.unknown_needs_read_after_check(state) {
                        break;
                    }
                    let checked = disk.responsible_pid().map(|(pid, _)| pid);
                    let Some(mut fresh) = TestRunDisk::read(&run_dir, Some(disk.as_ref()))
                        .filter(|fresh| fresh.read_failures == 0)
                    else {
                        // The read after the check failed; the verdict stays
                        // this rescan's, and the next rescan reads again.
                        read_after_check_failed = true;
                        break;
                    };
                    state = fresh.state_at(writer_may_be_alive, now);
                    fresh.confirmed_unknown = (state == TestRunState::Unknown).then_some(checked);
                    disk = Arc::new(fresh);
                    parsed.insert(run_dir.clone(), disk.clone());
                }
                // Indexed before its results were written: tracked until they
                // read, so they are seen within a tick, not at the backstop.
                if disk.results.is_none() {
                    if let Some(stamp) = dir_stamp {
                        pending_tracked_updates.insert(run_dir.clone(), stamp);
                    }
                }
                let project_id =
                    test_run_project_id(&test_run_path_key(&disk.worktree), &projects, common_key);
                scanned.push(TestRunScanned {
                    unknown_reason: test_run_unknown_reason(
                        &disk,
                        state,
                        read_after_check_failed,
                        now,
                    ),
                    disk,
                    state,
                    project_id,
                });
            }
            for review_dir in &dir_scan.visited_review_dirs {
                if let Some(cached) = dir_cache.review_dirs.get_mut(review_dir) {
                    if cached.settled_when_enumerated
                        && !cached.entries.is_empty()
                        && !non_compacted_parent_dirs.contains(review_dir)
                        && !uninstalled_compacted_dirs.contains(review_dir)
                        && compacted_cache.membership_generation > 0
                    {
                        cached.compacted_only_at_gen = Some(compacted_cache.membership_generation);
                    } else if non_compacted_parent_dirs.contains(review_dir)
                        || uninstalled_compacted_dirs.contains(review_dir)
                    {
                        cached.compacted_only_at_gen = None;
                    }
                }
            }
        }
        scanned.sort_by(|left, right| test_run_list_order(&left.disk, &right.disk));
        // Every non-terminal run stays; terminal runs are kept newest first, a
        // bounded number per project. A run whose card has not yet stored its
        // terminal snapshot stays too, so the card gets its verdict (only a
        // card in its session's in-memory window, see above). Only the kept
        // runs get summaries.
        // Retention is decided after the evidence projection under the lock.
        // Artifact terminal state alone cannot prove restart-safe settlement.
        // Failure excerpts, read without the lock: only for a failed run whose
        // card was built from other results, or an uncarded one with an owner
        // whose results this index has not published yet (or every uncarded
        // one with an owner, on the scan that re-evaluates them).
        let failures: HashMap<String, TestRunCardFailureRead> = scanned
            .iter()
            .filter_map(|run| {
                if compacted_cache
                    .targets
                    .get(&test_run_path_key(&test_run_display_path(
                        &run.disk.run_dir,
                    )))
                    .is_some_and(is_compacted_installed)
                {
                    return None;
                }
                let results = run.disk.results.as_ref()?;
                if results.terminal_state != Some(TestRunState::Failed) {
                    return None;
                }
                let digest = Some(results.digest.as_str());
                let needed = match card_refs.get(&run.disk.run_id) {
                    Some(card) => card.failure_detail_version.as_deref() != digest,
                    None => {
                        run.disk.owner.is_some()
                            && (reevaluate_cards
                                || published_versions
                                    .get(&run.disk.run_id)
                                    .map(Option::as_deref)
                                    != Some(digest))
                    }
                };
                needed.then(|| {
                    (
                        run.disk.run_id.clone(),
                        test_run_card_failure(&run.disk.run_dir),
                    )
                })
            })
            .collect();
        if all_common_dirs_full_scanned {
            dir_cache
                .worktrees
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .review_dirs
                .retain(|dir, _| active_review_dirs.contains(dir));
            dir_cache
                .cold_sweep_cursors
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .audit_cold_sweep_cursors
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .failed_worktrees_stamps
                .retain(|dir, _| active_worktree_dirs.contains(dir));
        }
        // Audit compacted runs:
        // - Forced/direct/initial scans audit all installed compacted runs immediately.
        // - Steady-state ticks audit (a) compacted runs whose parent `review-runs`
        //   directory changed via the O(1) `by_parent` index, plus (b) at most
        //   `TEST_RUN_COMPACTED_AUDIT_BATCH` (64) runs round-robin when the 60s
        //   periodic audit is due.
        let mut compacted_audit_keys = Vec::<String>::new();
        if forced_full_scan {
            compacted_audit_keys.extend(compacted_cache.audit_order.iter().cloned());
        } else {
            for parent_key in &changed_review_dir_keys {
                if let Some(children) = compacted_cache.by_parent.get(parent_key) {
                    compacted_audit_keys.extend(children.iter().cloned());
                }
            }
            if audit_compacted_due {
                compacted_audit_keys
                    .extend(compacted_cache.next_audit_batch(TEST_RUN_COMPACTED_AUDIT_BATCH));
            }
        }
        for key in compacted_audit_keys {
            let Some(target) = compacted_cache.targets.get(&key) else {
                continue;
            };
            if !is_compacted_installed(target)
                || !audited_compacted_ids.insert(target.run_id.clone())
            {
                continue;
            }
            let path = FsPath::new(&target.run_dir);
            let request_stamp = test_run_file_stamp(&path.join("request.json"));
            let results_stamp = test_run_file_stamp(&path.join("results.json"));
            let unavailable_now = request_stamp.is_none() || results_stamp.is_none();
            if unavailable_now != target.artifact_unavailable {
                compacted_unavailable_updates.insert(target.run_id.clone(), unavailable_now);
            }
            if unavailable_now {
                continue;
            }
            if let Some((request, results, cached_conflict)) =
                compact_stamps.get(&target.run_id).copied()
            {
                if request == request_stamp && results == results_stamp {
                    if cached_conflict != target.artifact_conflict {
                        compacted_conflict_updates.insert(target.run_id.clone(), cached_conflict);
                    }
                    continue;
                }
            }
            if request_stamp == target.request_stamp && results_stamp == target.results_stamp {
                compact_stamps.insert(target.run_id.clone(), (request_stamp, results_stamp, false));
                if target.artifact_conflict {
                    compacted_conflict_updates.insert(target.run_id.clone(), false);
                }
                continue;
            }
            let disk = TestRunDisk::read(path, None);
            compacted_conflict_candidates.push((
                target.run_id.clone(),
                request_stamp,
                results_stamp,
                disk,
            ));
        }
        points.mark("reads_done");
        work.scanned = scanned.len();
        let projection_scope = TestRunProjectionScope::new(&scanned);
        points.mark("projection_cut_requested");
        let projection_cut = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            points.mark("projection_cut_acquired");
            for (run_id, request_stamp, results_stamp, disk) in compacted_conflict_candidates {
                let Some(compacted) = inner.test_run_compacted.get(&run_id) else {
                    continue;
                };
                let conflict = disk
                    .as_ref()
                    .is_none_or(|disk| !test_run_compact_artifact_matches(compacted, disk));
                compact_stamps.insert(run_id.clone(), (request_stamp, results_stamp, conflict));
                if compacted.artifact_conflict != conflict {
                    compacted_conflict_updates.insert(run_id, conflict);
                }
            }
            inner.test_runs.compaction_stamps = compact_stamps;
            let mut compact_metadata_changed = false;
            let compacted_stamp_before_updates = inner.test_run_compacted.stamp();
            if !compacted_unavailable_updates.is_empty() || !compacted_conflict_updates.is_empty() {
                let flag_ids: HashSet<String> = compacted_unavailable_updates
                    .keys()
                    .chain(compacted_conflict_updates.keys())
                    .cloned()
                    .collect();
                for id in flag_ids {
                    let unavailable_now = compacted_unavailable_updates.get(&id).copied();
                    let conflict_now = compacted_conflict_updates.get(&id).copied();
                    let needs_update = inner.test_run_compacted.get(&id).is_some_and(|compacted| {
                        unavailable_now.is_some_and(|flag| {
                            compacted.compacted
                                && !compacted.summary.run_dir.is_empty()
                                && compacted.artifact_unavailable != flag
                        }) || conflict_now.is_some_and(|flag| compacted.artifact_conflict != flag)
                    });
                    if !needs_update {
                        continue;
                    }
                    inner.test_run_compacted.update(&id, |compacted| {
                        if let Some(flag) = unavailable_now {
                            if compacted.compacted && !compacted.summary.run_dir.is_empty() {
                                compacted.artifact_unavailable = flag;
                            }
                        }
                        if let Some(flag) = conflict_now {
                            compacted.artifact_conflict = flag;
                        }
                    });
                    if let Some(dir_key) = compacted_cache.dir_key_by_run_id.get(&id).cloned() {
                        if let Some(target) = compacted_cache.targets.get_mut(&dir_key) {
                            if let Some(flag) = unavailable_now {
                                target.artifact_unavailable = flag;
                            }
                            if let Some(flag) = conflict_now {
                                target.artifact_conflict = flag;
                            }
                        }
                    }
                    compact_metadata_changed = true;
                }
            }
            if compacted_cache.compacted_stamp.as_ref() == Some(&compacted_stamp_before_updates) {
                compacted_cache.compacted_stamp = Some(inner.test_run_compacted.stamp());
            }
            inner.test_runs.compacted_targets_cache = compacted_cache;
            // Each delta is published under the lock that allocated its
            // revision, as every commit_delta_locked caller must: published
            // after unlock, another thread's later revision could reach
            // clients first, which they treat as a gap and answer with a full
            // resync.
            if compact_metadata_changed {
                let result = self.commit_locked_with_persist_dispatch(&mut inner);
                work.persistence
                    .observe(result.map(|(_, dispatch)| dispatch).map_err(|_| ()));
            }
            inner.test_runs.parsed = parsed;
            inner.test_runs.dir_cache = dir_cache;
            inner.test_runs.tracked_dirs.apply_scan(
                &current_common_dirs,
                repo_tracked_updates,
                pending_tracked_updates,
            );
            let exhausted_worktree_roots = inner
                .test_runs
                .tracked_dirs
                .reconcile_registered_dir_retries(
                    &active_review_dirs,
                    &visited_review_dirs_all,
                    &failed_review_dirs_all,
                    &failed_worktree_roots,
                );
            for worktrees_dir in exhausted_worktree_roots {
                if let Some(stamp) = failed_worktree_roots.get(&worktrees_dir) {
                    inner
                        .test_runs
                        .dir_cache
                        .failed_worktrees_stamps
                        .insert(worktrees_dir, *stamp);
                }
            }
            if periodic_dir_sweep_due {
                inner.test_runs.last_full_dir_scan = Some(scan_started);
            }
            if audit_compacted_due {
                inner.test_runs.last_compacted_audit = Some(scan_started);
            }
            TestRunProjectionCut::capture(&inner, projection_scope)
        };
        points.mark("projection_cut_taken");
        let prepared = test_run_project_entries(&projection_cut, &scanned);
        points.mark("projection_ready");
        trace.flush(&mut points, Some(&work));
        #[cfg(test)]
        if let Some(ready) = TEST_RUN_PROJECTION_PREPARED.with(|slot| slot.borrow_mut().take()) {
            ready();
        }
        points.mark("commit_requested");
        let running = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            points.mark("commit_acquired");
            work.indexed_before = inner.test_runs.entries.len();
            work.sessions = inner.sessions.len();
            work.registrations = inner.test_run_registrations.len();
            work.observations = inner.test_run_observations.len();
            work.compacted = inner.test_run_compacted.len();
            // Like the state broadcaster's immutable cut, preparation never owns
            // publication. Validate actual inputs, including unstamped changes,
            // at the locked commit. A changed cut uses the existing live projector
            // once; it neither retries nor publishes stale authority/evidence.
            let matches = projection_cut.matches(&inner);
            points.mark("validation_done");
            let entries = if matches {
                points.mark("projection_cut_reused");
                prepared
            } else {
                points.mark("projection_cut_changed");
                #[cfg(test)]
                TEST_RUN_PROJECTION_FALLBACKS.with(|count| count.set(count.get() + 1));
                test_run_project_entries(&inner, &scanned)
            };
            points.mark("fallback_done");
            work.projected = entries.len();
            for entry in &entries {
                if entry.summary.registration.restart_would_void_evidence == Some(false)
                    || !entry.summary.registration.superseded_run_ids.is_empty()
                    || inner
                        .test_run_registrations
                        .contains_key(&entry.summary.run_id)
                {
                    continue;
                }
                let disk = &entry.disk;
                let mut retained = TestRunCompacted {
                    compacted: false,
                    request_identity: disk.request_identity.clone(),
                    summary: test_run_minimal_summary(entry.summary.clone()),
                    registration: None,
                    observations: Vec::new(),
                    request_stamp: disk.request_stamp,
                    results_stamp: disk.results_stamp,
                    reason:
                        "Unresolved discovered artifact identity retained across artifact loss."
                            .to_owned(),
                    artifact_conflict: false,
                    artifact_unavailable: false,
                };
                let id = retained.summary.run_id.clone();
                if let Some(old) = inner.test_run_compacted.get(&id) {
                    if old.request_identity != retained.request_identity
                        || (matches!(
                            old.summary.state,
                            TestRunState::Passed | TestRunState::Failed
                        ) && old.summary.detail_version != retained.summary.detail_version)
                    {
                        retained = old.clone();
                        retained.artifact_conflict = true;
                    } else if !matches!(
                        old.summary.state,
                        TestRunState::Passed | TestRunState::Failed
                    ) && !matches!(
                        retained.summary.state,
                        TestRunState::Passed | TestRunState::Failed
                    ) {
                        // Stage progress belongs to the live artifact index. The
                        // retained identity changes only at a terminal boundary.
                        retained = old.clone();
                    }
                }
                if inner.test_run_compacted.get(&id) != Some(&retained) {
                    let stamp_before = inner.test_run_compacted.stamp();
                    let was_cached_compacted = inner
                        .test_runs
                        .compacted_targets_cache
                        .dir_key_by_run_id
                        .contains_key(&id);
                    let retained_is_compacted = retained.compacted;
                    inner
                        .test_run_compacted
                        .insert(id.clone(), retained.clone());
                    let result = self.persist_test_run_compacted_locked(&mut inner, retained);
                    // Inserting or updating an uncompacted live run identity
                    // (`compacted == false`) does not change the installed
                    // compacted-run set; advance the cache stamp/durable count
                    // so steady active ticks do not rebuild the compacted index.
                    if !retained_is_compacted
                        && !was_cached_compacted
                        && inner
                            .test_runs
                            .compacted_targets_cache
                            .compacted_stamp
                            .as_ref()
                            == Some(&stamp_before)
                    {
                        inner.test_runs.compacted_targets_cache.compacted_stamp =
                            Some(inner.test_run_compacted.stamp());
                        inner.test_runs.compacted_targets_cache.durable_len =
                            inner.test_runs.compactions_durable.len();
                    }
                    work.persistence.observe_compaction(&result);
                }
            }
            points.mark("unresolved_retained");
            let before: HashMap<String, TestRunEntry> = inner
                .test_runs
                .entries
                .iter()
                .map(|entry| (entry.summary.run_id.clone(), entry.clone()))
                .collect();
            points.mark("before_copied");
            let removed = test_run_removed_ids(
                before.keys().map(String::as_str),
                entries.iter().map(|entry| entry.summary.run_id.as_str()),
            );
            let changed: Vec<TestRunSummary> = entries
                .iter()
                // The summary carries the detail version, so a changed summary
                // is exactly what clients need to hear about.
                .filter(|entry| {
                    before
                        .get(&entry.summary.run_id)
                        .is_none_or(|old| old.summary != entry.summary)
                })
                .map(|entry| entry.summary.clone())
                .collect();
            // An artifact that disappears or loses its exact correlation must
            // restore its original observation row to SSE clients as well as API
            // readers. This does not remove or recreate the persisted execution.
            let merged: HashSet<&str> = entries
                .iter()
                .flat_map(|entry| &entry.summary.registration.superseded_run_ids)
                .map(String::as_str)
                .collect();
            let restored: std::collections::BTreeSet<&str> = before
                .values()
                .flat_map(|entry| &entry.summary.registration.superseded_run_ids)
                .map(String::as_str)
                .filter(|id| !merged.contains(id))
                .collect();
            let restored: Vec<TestRunSummary> = restored
                .into_iter()
                .filter_map(|id| inner.test_run_observations.get(id))
                .map(|row| test_run_observation_summary(&inner, row))
                .collect();
            work.removed = removed.len();
            work.changed = changed.len();
            work.restored = restored.len();
            points.mark("diff_alias_done");
            let mut removed = removed;
            removed.sort();
            // Once a commit fails, nothing after it is sent; those runs keep
            // their previous entries so the next rescan sends them.
            let mut failed = false;
            let mut unsent_removed = Vec::new();
            let mut unsent_changed = HashSet::new();
            let mut published_changed = HashSet::new();
            let transport_revision = inner.revision;
            inner.test_runs.transport_batch_pending = true;
            // Restore first: a publication failure then retains the old artifact
            // entry so its alias transition is retried on the next scan.
            for run in restored {
                if failed {
                    break;
                }
                work.persistence.unobserved_helpers += 1;
                match self.commit_delta_locked(&mut inner) {
                    Ok(revision) => publish(&inner, &DeltaEvent::TestRunChanged { revision, run }),
                    Err(err) => {
                        eprintln!("test runs> failed to restore an observed run: {err:#}");
                        failed = true;
                    }
                }
            }
            for run_id in removed {
                if failed {
                    unsent_removed.push(run_id);
                    continue;
                }
                let retained = test_run_artifact_fallback(&inner, &run_id).map(|mut run| {
                    test_run_enrich_artifact_summary(&inner, &mut run, None);
                    run
                });
                work.persistence.unobserved_helpers += 1;
                match self.commit_delta_locked(&mut inner) {
                    Ok(revision) => {
                        let event = match retained {
                            Some(run) => DeltaEvent::TestRunChanged { revision, run },
                            None => DeltaEvent::TestRunRemoved { revision, run_id },
                        };
                        publish(&inner, &event);
                    }
                    Err(err) => {
                        eprintln!("test runs> failed to record a removed run: {err:#}");
                        failed = true;
                        unsent_removed.push(run_id);
                    }
                }
            }
            for run in changed {
                if failed {
                    unsent_changed.insert(run.run_id);
                    continue;
                }
                work.persistence.unobserved_helpers += 1;
                match self.commit_delta_locked(&mut inner) {
                    Ok(revision) => {
                        published_changed.insert(run.run_id.clone());
                        publish(&inner, &DeltaEvent::TestRunChanged { revision, run });
                    }
                    Err(err) => {
                        eprintln!("test runs> failed to record a changed run: {err:#}");
                        failed = true;
                        unsent_changed.insert(run.run_id);
                    }
                }
            }
            work.publication_failed = failed;
            points.mark("publication_done");
            let entries = if failed {
                test_run_settle_entries(entries, &before, &unsent_changed, &unsent_removed)
            } else {
                entries
            };
            // Install the settled index before capturing its public counters.
            // A cumulative cut covers the revisions of suppressed lifecycle
            // events before any public card delta spends the next revision.
            // Preserve the existing `TestRunEntries` stamp when the settled
            // entry list is unchanged so O(1) projection cache validation skips
            // re-scanning historical rows under `StateInner`.
            let entries_unchanged = inner.test_runs.entries.len() == entries.len()
                && inner
                    .test_runs
                    .entries
                    .iter()
                    .zip(entries.iter())
                    .all(|(old, current)| {
                        old.summary == current.summary
                            && old.discovered_project_id == current.discovered_project_id
                            && Arc::ptr_eq(&old.disk, &current.disk)
                    });
            if !entries_unchanged {
                inner.test_runs.entries = entries.clone().into();
            }
            points.mark("index_installed");
            self.retain_test_command_artifact_terminals_locked(&mut inner);
            work.persistence.unobserved_helpers += 1;
            points.mark("terminals_retained");
            // Run waits may settle from here on (`refresh_test_run_waits`).
            inner.test_runs.scanned_once = true;
            inner.test_run_scan_generation += 1;
            if inner.revision != transport_revision {
                let projection = self.test_run_history_projection_locked(&inner);
                inner
                    .test_runs
                    .transport_version
                    .store(projection.version, Ordering::Relaxed);
                self.publish_state_locked(&inner);
            }
            // The cut precedes these body deltas in the existing broadcaster
            // mailbox. Their revisions therefore remain directly admissible.
            work.cards = inner.test_run_cards.len();
            let card_persistence = self.sync_test_run_cards_traced_locked(
                &mut inner,
                &entries,
                &published_changed,
                &failures,
                publish,
            );
            work.persistence.merge(card_persistence);
            points.mark("cards_done");
            // Select only when this pass changed the index or a writer cleared
            // the examined revision after changing a selection input. An
            // unchanged pass would rebuild every terminal summary to select
            // nothing; a deferred selection never removes detail.
            if inner.test_runs.compaction_examined_revision.is_none()
                || work.removed + work.changed + work.restored > 0
            {
                let compaction = self.compact_test_runs_traced_locked(&mut inner);
                work.compaction_population = compaction.population;
                work.compaction_eligible = compaction.eligible;
                work.persistence.merge(compaction.persistence);
            }
            points.mark("compaction_done");
            inner.test_runs.transport_batch_pending = false;
            let projection = self.test_run_history_projection_locked(&inner);
            if projection.version != inner.test_runs.transport_version.load(Ordering::Relaxed) {
                // A first empty scan (or a durability-only input change) still
                // needs an advancing revision for ready/counter consumers.
                let can_publish = inner.revision != transport_revision
                    || (!failed && {
                        work.persistence.unobserved_helpers += 1;
                        self.commit_delta_locked(&mut inner).is_ok()
                    });
                if can_publish {
                    inner
                        .test_runs
                        .transport_version
                        .store(projection.version, Ordering::Relaxed);
                    // Card/attention changes may share the last card revision.
                    // The existing stateDiff admission accepts a cumulative cut
                    // at that revision, unlike an equal-revision global delta.
                    self.publish_state_locked(&inner);
                }
            }
            points.mark("published");
            let running = inner.test_runs.any_running();
            points.mark("tail_done");
            running
        };
        // Includes guard/local destruction and the final any_running traversal.
        // The shared trace ring is touched only after the state guard is gone.
        points.mark("commit_released");
        work.published_events = published_events.get();
        trace.flush(&mut points, Some(&work));
        running
    }

    /// The indexed run `run_id` and its directory.
    pub(crate) fn test_run_entry(&self, run_id: &str) -> Option<(TestRunSummary, PathBuf)> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        test_run_entry_locked(&inner, run_id)
    }

    /// Indexed runs, optionally for one project, in list order.
    #[cfg(test)]
    pub(crate) fn test_run_summaries(&self, project_id: Option<&str>) -> Vec<TestRunSummary> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        test_run_summaries_locked(&inner)
            .into_iter()
            .filter(|run| {
                project_id.is_none_or(|project_id| run.project_id.as_deref() == Some(project_id))
            })
            .collect()
    }

    /// Whether a tracked directory's modification time differs from the one
    /// the last rescan recorded, or a registration/retry hint is already queued
    /// in `dirty_probe_dirs`. Always probes the bounded batch (every repo's
    /// `.git/worktrees`, main `review-runs`, hot/session worktrees, pending run
    /// directories, plus `TEST_RUN_IDLE_PROBE_COLD_BUDGET` cold worktrees) and
    /// merges any changed directories with pending `dirty_probe_dirs` so a
    /// registration never suppresses same-tick discovery of a standalone run in
    /// the current idle probe batch.
    pub(crate) fn test_run_tracked_dirs_changed(&self) -> bool {
        let (has_dirty, probe_batch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            (
                inner.test_runs.tracked_dirs.has_dirty_probe_dirs(),
                inner
                    .test_runs
                    .tracked_dirs
                    .next_idle_probe_batch(TEST_RUN_IDLE_PROBE_COLD_BUDGET),
            )
        };
        let changed_dirs: Vec<PathBuf> = probe_batch
            .into_iter()
            .filter_map(|(dir, stamp)| (test_run_dir_stamp(&dir) != stamp).then_some(dir))
            .collect();
        if !changed_dirs.is_empty() {
            self.inner
                .lock()
                .expect("state mutex poisoned")
                .test_runs
                .tracked_dirs
                .dirty_probe_dirs
                .extend(changed_dirs);
            return true;
        }
        has_dirty
    }

    /// Starts the background rescan. It ticks every 2 s: while a run is
    /// `running` it rescans on every tick; otherwise it stats the tracked
    /// directories and rescans when one changed, so a new run is seen within
    /// about 2 s, with a full rescan every 10 s as the backstop. Nothing else
    /// polls. It stops once shutdown is signalled, so no delta is committed
    /// after persistence has shut down.
    #[cfg(not(test))]
    pub(crate) fn spawn_test_run_index(&self) {
        let state = self.clone();
        let shutdown = self.subscribe_shutdown_signal();
        let spawned = std::thread::Builder::new()
            .name("termal-test-runs".to_owned())
            .spawn(move || {
                let mut active = false;
                let mut last_rescan: Option<std::time::Instant> = None;
                let mut cards_enabled = false;
                let mut epoch_fence = None;
                while !*shutdown.borrow() {
                    state.step_test_command_observation_persistence();
                    state.step_test_run_compaction();
                    // The card epoch is durable before any card is created;
                    // until then rescans publish runs but create no card. The
                    // step never waits, so the index is never held up by it.
                    // Tests enable cards directly and never start this thread.
                    if !cards_enabled {
                        cards_enabled = state.step_test_run_cards_epoch(&mut epoch_fence);
                    }
                    if let Some(origin) =
                        test_run_rescan_origin(active, last_rescan.map(|at| at.elapsed()), || {
                            state.test_run_tracked_dirs_changed()
                        })
                    {
                        active = state.refresh_test_runs_from(origin);
                        last_rescan = Some(std::time::Instant::now());
                        // After the rescan's own lock is released: resuming
                        // a wait may dispatch a turn.
                        state.refresh_test_run_waits();
                    }
                    // A carried gate's terminal record is read as soon as the
                    // tick finds it, so its digest is the first terminal read
                    // (`engram/turn_checks/carried.rs`).
                    state.engram_host().test_run_tick();
                    std::thread::sleep(TEST_RUN_TICK);
                }
            });
        if let Err(err) = spawned {
            eprintln!("test runs> failed to start the run index: {err}");
        }
    }
}

// Shared by ordinary lookups and the timed HTTP lookup; diagnostic callers
// keep exactly the same summary selection under the same StateInner guard.
fn test_run_entry_locked(inner: &StateInner, run_id: &str) -> Option<(TestRunSummary, PathBuf)> {
    let entry = inner.test_runs.find(run_id)?;
    let summary = test_run_summaries_locked(inner)
        .into_iter()
        .find(|run| run.run_id == run_id)?;
    Some((summary, entry.disk.run_dir.clone()))
}
