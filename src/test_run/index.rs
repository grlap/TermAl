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
#[cfg(test)]
use crate::test_run::compaction::TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS;
use crate::test_run::history_store::{DirtyKeyEpoch, DirtyKeyLog, TrackedStringSet};
use crate::test_run::scan_cache::TestRunCommitDelta;
use crate::test_run::serialize_test_run_detail_summary;
use crate::test_run::transport_projection::TestRunHistoryProjection;
use crate::test_run::{
    RegisteredTerminalByProjectCache, TEST_RUN_COLD_DIR_SWEEP_BATCH,
    TEST_RUN_COMPACTED_AUDIT_BATCH, TEST_RUN_IDLE_PROBE_COLD_BUDGET,
    TEST_RUN_REGISTERED_DIR_RETRY_LIMIT, TEST_RUN_SAME_STAMP_REENUM_BUDGET,
    TEST_RUN_TERMINAL_REVALIDATION_BATCH, TEST_RUN_UNKNOWN_PROBE_BUDGET, TestRunCommitCutStamps,
    TestRunCompactedTargetsCache, TestRunDirAdmission, TestRunDirCache, TestRunDirectoryScan,
    TestRunDisk, TestRunFileStamp, TestRunHotSessionWorkdirsCache, TestRunIncrementalScanState,
    TestRunLiveness, TestRunRead, test_run_check_dir_admission, test_run_dir_stamp,
    test_run_display_path, test_run_file_stamp, test_run_has_dir_prefix, test_run_path_key,
    test_run_process_writer_may_be_alive, test_runs_directories_cached_incremental,
    test_runs_git_common_dir,
};
#[cfg(test)]
use crate::test_run::{
    TEST_RUN_COLLECT_SCANNED_OFF_LOCK, TEST_RUN_LOCK_TRACKED_OPS, TEST_RUN_PROJECTION_SKIPPED_FAST,
    TEST_RUN_REGISTRATION_DISCOVERY_VISITS, TEST_RUN_SCANNED_EVALUATIONS,
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE, TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE,
    TEST_RUN_WORKDIR_DOT_GIT_STATS,
};
use crate::test_run::{
    TestRunCardFailureRead, TestRunCardHydrationResult, TestRunCardRef, TestRunCardSnapshot,
    TestRunCommandObservation, TestRunCommittedInput, TestRunCompacted,
    TestRunCompactionPersistence, TestRunFirstSight, TestRunHistory,
    TestRunNativeCompletionRefusal, TestRunObservationCursors, TestRunObservationPersistence,
    TestRunPendingCardWork, TestRunProjectionCut, TestRunProjectionScope, TestRunProjectionSource,
    TestRunRegistrationView, TestRunRescanTrace, TestRunUnclassifiedCommand, TypedTestLaunchTurn,
    test_run_artifact_fallback, test_run_card_failure, test_run_cards_pending_work,
    test_run_cold_card_run_ids, test_run_cold_card_run_ids_for, test_run_compact_artifact_matches,
    test_run_compact_is_installed, test_run_compacted_summary, test_run_enrich_artifact_summary,
    test_run_enrich_artifact_summary_from_observations, test_run_matching_registration,
    test_run_minimal_summary, test_run_observation_summary, test_run_project_entries,
    test_run_registration_view_from_observations, test_run_summaries_locked,
};
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::DeltaEvent;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Iter as HashMapIter;
#[cfg(test)]
use std::collections::hash_map::ValuesMut as HashMapValuesMut;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::ops::Deref;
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
    pub(crate) static TEST_RUN_DELTA_PROJECTION_PREPARED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_RUN_PROJECTION_FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_CARD_MAP_FULL_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_ALIAS_RESTORE_ENTRY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_ENTRY_INSTALL_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_entry_install_visit(count: usize) {
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|visits| visits.set(visits.get() + count));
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

/// Canonical list-order key for [`TestRunEntries`], matching
/// [`test_run_list_order`] with `slot` only as the final tie-breaker so
/// duplicate entries keep deterministic order without scanning the container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestRunOrderKey {
    started_at: Option<String>,
    disk_run_id: String,
    slot: u64,
}

impl TestRunOrderKey {
    fn from_disk(disk: &TestRunDisk, slot: u64) -> Self {
        Self {
            started_at: disk.started_at.clone(),
            disk_run_id: disk.run_id.clone(),
            slot,
        }
    }
}

impl Ord for TestRunOrderKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        test_run_list_order_parts(
            self.started_at.as_deref(),
            &self.disk_run_id,
            other.started_at.as_deref(),
            &other.disk_run_id,
        )
        .then_with(|| self.slot.cmp(&other.slot))
    }
}

impl PartialOrd for TestRunOrderKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The indexed runs in canonical list order, keyed by [`TestRunOrderKey`] with
/// a maintained `summary.run_id` -> ordered keys lookup. Every change goes
/// through a method that keeps the lookup and counters equal to the map.
#[derive(Debug, Default)]
pub(crate) struct TestRunEntries {
    ordered: PersistTracked<BTreeMap<TestRunOrderKey, TestRunEntry>>,
    keys_by_run_id: HashMap<String, BTreeSet<TestRunOrderKey>>,
    next_slot: u64,
    pub(crate) running_count: usize,
    pub(crate) terminal_by_project: HashMap<Option<String>, BTreeSet<String>>,
    dirty_keys: DirtyKeyLog,
}

fn entry_is_terminal(entry: &TestRunEntry) -> bool {
    matches!(
        entry.summary.state,
        TestRunState::Passed | TestRunState::Failed
    ) && entry.summary.ended_at.is_some()
}

impl Clone for TestRunEntries {
    fn clone(&self) -> Self {
        #[cfg(test)]
        if !self.ordered.is_empty() {
            note_entry_install_visit(self.ordered.len());
        }
        Self {
            ordered: (*self.ordered).clone().into(),
            keys_by_run_id: self.keys_by_run_id.clone(),
            next_slot: self.next_slot,
            running_count: self.running_count,
            terminal_by_project: self.terminal_by_project.clone(),
            dirty_keys: self.dirty_keys.clone(),
        }
    }
}

impl TestRunEntries {
    pub(crate) fn len(&self) -> usize {
        self.ordered.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<TestRunEntry> {
        self.ordered.values().cloned().collect()
    }

    pub(crate) fn iter(
        &self,
    ) -> std::collections::btree_map::Values<'_, TestRunOrderKey, TestRunEntry> {
        self.ordered.values()
    }

    pub(crate) fn contains_run_id(&self, run_id: &str) -> bool {
        self.keys_by_run_id.contains_key(run_id)
    }

    pub(crate) fn has_unique_run_ids(&self) -> bool {
        self.keys_by_run_id.len() == self.ordered.len()
    }

    pub(crate) fn keys_for_run_id(&self, run_id: &str) -> impl Iterator<Item = &TestRunOrderKey> {
        self.keys_by_run_id.get(run_id).into_iter().flatten()
    }

    pub(crate) fn get_by_key(&self, key: &TestRunOrderKey) -> Option<&TestRunEntry> {
        self.ordered.get(key)
    }

    pub(crate) fn stamp(&self) -> PersistMetadataStamp {
        self.ordered.stamp()
    }

    pub(crate) fn dirty_epoch(&self) -> DirtyKeyEpoch {
        self.dirty_keys.epoch()
    }

    pub(crate) fn dirty_keys_since(&self, since: DirtyKeyEpoch) -> Result<Option<Vec<String>>, ()> {
        self.dirty_keys.keys_since(since)
    }

    pub(crate) fn terminal_for_project(
        &self,
        project_id: &Option<String>,
    ) -> impl Iterator<Item = &String> {
        self.terminal_by_project
            .get(project_id)
            .into_iter()
            .flatten()
    }

    pub(crate) fn all_terminal_run_ids(&self) -> impl Iterator<Item = &String> {
        self.terminal_by_project.values().flatten()
    }

    fn record_terminal_entry(
        terminal_by_project: &mut HashMap<Option<String>, BTreeSet<String>>,
        entry: &TestRunEntry,
    ) {
        if entry_is_terminal(entry) {
            terminal_by_project
                .entry(entry.summary.project_id.clone())
                .or_default()
                .insert(entry.summary.run_id.clone());
        }
    }

    fn remove_terminal_membership(
        terminal_by_project: &mut HashMap<Option<String>, BTreeSet<String>>,
        project_id: &Option<String>,
        run_id: &str,
    ) {
        if let Some(bucket) = terminal_by_project.get_mut(project_id) {
            bucket.remove(run_id);
            if bucket.is_empty() {
                terminal_by_project.remove(project_id);
            }
        }
    }

    fn install_fresh_ordered(&mut self, entries: Vec<TestRunEntry>) {
        #[cfg(test)]
        {
            let dropped = self.ordered.len();
            if dropped > 0 {
                note_entry_install_visit(dropped);
            }
        }
        let mut ordered = BTreeMap::new();
        self.keys_by_run_id.clear();
        self.running_count = 0;
        self.terminal_by_project.clear();
        self.next_slot = 0;
        for entry in entries {
            #[cfg(test)]
            note_entry_install_visit(1);
            let slot = self.next_slot;
            self.next_slot = self
                .next_slot
                .checked_add(1)
                .expect("test run entry slot exhausted");
            let key = TestRunOrderKey::from_disk(&entry.disk, slot);
            if entry.summary.state == TestRunState::Running {
                self.running_count += 1;
            }
            Self::record_terminal_entry(&mut self.terminal_by_project, &entry);
            self.keys_by_run_id
                .entry(entry.summary.run_id.clone())
                .or_default()
                .insert(key.clone());
            ordered.insert(key, entry);
        }
        self.ordered = ordered.into();
    }

    /// Replaces the full entry map while preserving the dirty-key log by
    /// marking overflow so incremental consumers rebuild cleanly.
    pub(crate) fn replace_all(&mut self, entries: Vec<TestRunEntry>) {
        self.install_fresh_ordered(entries);
        self.dirty_keys.mark_overflow();
    }

    /// Removes every entry keyed under `run_id` in O(k log N), without
    /// mutating the stamp or dirty-key log when `run_id` is absent.
    pub(crate) fn remove_run_id(&mut self, run_id: &str) -> bool {
        let Some(keys) = self.keys_by_run_id.remove(run_id) else {
            return false;
        };
        if keys.is_empty() {
            return false;
        }
        let ordered = &mut *self.ordered;
        for key in keys {
            if let Some(removed) = ordered.remove(&key) {
                #[cfg(test)]
                note_entry_install_visit(1);
                if removed.summary.state == TestRunState::Running {
                    self.running_count = self.running_count.saturating_sub(1);
                }
                if entry_is_terminal(&removed) {
                    Self::remove_terminal_membership(
                        &mut self.terminal_by_project,
                        &removed.summary.project_id,
                        run_id,
                    );
                }
            }
        }
        self.dirty_keys.record(run_id);
        true
    }

    /// Applies localized single-run updates/removals in canonical list order
    /// in O(k log N) without scanning unrelated entries. Unchanged batches
    /// take no mutable borrow on the tracked map and record no dirty key; a
    /// real change advances the tracked stamp once.
    pub(crate) fn apply_delta_entries(
        &mut self,
        updated: Vec<TestRunEntry>,
        removed: &[String],
    ) -> bool {
        let mut updated_counts: HashMap<String, usize> = HashMap::with_capacity(updated.len());
        for entry in &updated {
            #[cfg(test)]
            note_entry_install_visit(1);
            *updated_counts
                .entry(entry.summary.run_id.clone())
                .or_insert(0) += 1;
        }

        let mut in_place_updates: Vec<(TestRunOrderKey, TestRunEntry)> = Vec::new();
        let mut needs_insert_or_reorder: Vec<TestRunEntry> = Vec::new();
        for entry in updated {
            let unique_in_batch = updated_counts.get(&entry.summary.run_id).copied() == Some(1);
            if unique_in_batch
                && let Some(keys) = self.keys_by_run_id.get(&entry.summary.run_id)
                && keys.len() == 1
            {
                let key = keys.iter().next().expect("non-empty key bucket");
                if let Some(old) = self.ordered.get(key) {
                    #[cfg(test)]
                    note_entry_install_visit(1);
                    if old.summary == entry.summary
                        && old.discovered_project_id == entry.discovered_project_id
                        && Arc::ptr_eq(&old.disk, &entry.disk)
                    {
                        continue;
                    }
                    if test_run_list_order(&old.disk, &entry.disk) == std::cmp::Ordering::Equal {
                        in_place_updates.push((key.clone(), entry));
                        continue;
                    }
                }
            }
            needs_insert_or_reorder.push(entry);
        }

        let mut drop_ids: HashSet<String> = HashSet::new();
        for id in removed {
            // An id present in both lists ends as the updated entry.
            if !updated_counts.contains_key(id) && self.keys_by_run_id.contains_key(id) {
                drop_ids.insert(id.clone());
            }
        }
        for entry in &needs_insert_or_reorder {
            if self.keys_by_run_id.contains_key(&entry.summary.run_id) {
                drop_ids.insert(entry.summary.run_id.clone());
            }
        }

        if in_place_updates.is_empty() && drop_ids.is_empty() && needs_insert_or_reorder.is_empty()
        {
            return false;
        }

        let ordered = &mut *self.ordered;
        let mut dirty_recorded: HashSet<String> = HashSet::new();

        for (key, entry) in in_place_updates {
            let run_id = entry.summary.run_id.clone();
            let slot_entry = ordered.get_mut(&key).expect("indexed key present");
            #[cfg(test)]
            note_entry_install_visit(1);
            let was_running = slot_entry.summary.state == TestRunState::Running;
            let is_running = entry.summary.state == TestRunState::Running;
            let old_terminal = entry_is_terminal(slot_entry);
            let old_project = slot_entry.summary.project_id.clone();
            let new_terminal = entry_is_terminal(&entry);
            let new_project = entry.summary.project_id.clone();
            *slot_entry = entry;
            if was_running && !is_running {
                self.running_count = self.running_count.saturating_sub(1);
            } else if !was_running && is_running {
                self.running_count += 1;
            }
            if old_terminal != new_terminal || old_project != new_project {
                if old_terminal {
                    Self::remove_terminal_membership(
                        &mut self.terminal_by_project,
                        &old_project,
                        &run_id,
                    );
                }
                if new_terminal {
                    self.terminal_by_project
                        .entry(new_project)
                        .or_default()
                        .insert(run_id.clone());
                }
            }
            if dirty_recorded.insert(run_id.clone()) {
                self.dirty_keys.record(&run_id);
            }
        }

        // Phase 1: drop every existing key for removed ids and for updated ids
        // that are non-unique or changed list order.
        for id in drop_ids {
            if let Some(keys) = self.keys_by_run_id.remove(&id) {
                for key in keys {
                    if let Some(removed_entry) = ordered.remove(&key) {
                        #[cfg(test)]
                        note_entry_install_visit(1);
                        if removed_entry.summary.state == TestRunState::Running {
                            self.running_count = self.running_count.saturating_sub(1);
                        }
                        if entry_is_terminal(&removed_entry) {
                            Self::remove_terminal_membership(
                                &mut self.terminal_by_project,
                                &removed_entry.summary.project_id,
                                &id,
                            );
                        }
                    }
                }
            }
            if dirty_recorded.insert(id.clone()) {
                self.dirty_keys.record(&id);
            }
        }

        // Phase 2: insert all new, reordered, or non-unique updated entries.
        for entry in needs_insert_or_reorder {
            #[cfg(test)]
            note_entry_install_visit(1);
            let run_id = entry.summary.run_id.clone();
            let slot = self.next_slot;
            self.next_slot = self
                .next_slot
                .checked_add(1)
                .expect("test run entry slot exhausted");
            let key = TestRunOrderKey::from_disk(&entry.disk, slot);
            if entry.summary.state == TestRunState::Running {
                self.running_count += 1;
            }
            Self::record_terminal_entry(&mut self.terminal_by_project, &entry);
            self.keys_by_run_id
                .entry(run_id.clone())
                .or_default()
                .insert(key.clone());
            ordered.insert(key, entry);
            if dirty_recorded.insert(run_id.clone()) {
                self.dirty_keys.record(&run_id);
            }
        }

        true
    }

    /// The entries with this run id, in canonical list order, duplicates included.
    pub(crate) fn with_run_id(&self, run_id: &str) -> impl Iterator<Item = &TestRunEntry> {
        self.keys_by_run_id
            .get(run_id)
            .into_iter()
            .flatten()
            .filter_map(|key| self.ordered.get(key))
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, entry: TestRunEntry) {
        note_entry_install_visit(1);
        let run_id = entry.summary.run_id.clone();
        let slot = self.next_slot;
        self.next_slot = self
            .next_slot
            .checked_add(1)
            .expect("test run entry slot exhausted");
        let key = TestRunOrderKey::from_disk(&entry.disk, slot);
        if entry.summary.state == TestRunState::Running {
            self.running_count += 1;
        }
        Self::record_terminal_entry(&mut self.terminal_by_project, &entry);
        self.dirty_keys.record(&run_id);
        self.keys_by_run_id
            .entry(run_id)
            .or_default()
            .insert(key.clone());
        self.ordered.insert(key, entry);
    }

    #[cfg(test)]
    pub(crate) fn remove(&mut self, position: usize) -> TestRunEntry {
        let key = self
            .ordered
            .keys()
            .nth(position)
            .cloned()
            .expect("entry position in bounds");
        let removed = self.ordered.remove(&key).expect("entry present");
        note_entry_install_visit(1);
        let run_id = removed.summary.run_id.clone();
        if let Some(bucket) = self.keys_by_run_id.get_mut(&run_id) {
            bucket.remove(&key);
            if bucket.is_empty() {
                self.keys_by_run_id.remove(&run_id);
            }
        }
        if removed.summary.state == TestRunState::Running {
            self.running_count = self.running_count.saturating_sub(1);
        }
        if entry_is_terminal(&removed) {
            let still_terminal = self.keys_by_run_id.get(&run_id).is_some_and(|keys| {
                keys.iter().any(|other| {
                    self.ordered.get(other).is_some_and(|e| {
                        entry_is_terminal(e) && e.summary.project_id == removed.summary.project_id
                    })
                })
            });
            if !still_terminal {
                Self::remove_terminal_membership(
                    &mut self.terminal_by_project,
                    &removed.summary.project_id,
                    &run_id,
                );
            }
        }
        self.dirty_keys.record(&run_id);
        removed
    }

    #[cfg(test)]
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&TestRunEntry) -> bool) {
        let mut removed_keys = Vec::new();
        for (key, entry) in self.ordered.iter() {
            note_entry_install_visit(1);
            if !keep(entry) {
                removed_keys.push((key.clone(), entry.summary.run_id.clone()));
            }
        }
        if removed_keys.is_empty() {
            return;
        }
        let ordered = &mut *self.ordered;
        for (key, run_id) in removed_keys {
            if let Some(removed) = ordered.remove(&key) {
                note_entry_install_visit(1);
                if let Some(bucket) = self.keys_by_run_id.get_mut(&run_id) {
                    bucket.remove(&key);
                    if bucket.is_empty() {
                        self.keys_by_run_id.remove(&run_id);
                    }
                }
                if removed.summary.state == TestRunState::Running {
                    self.running_count = self.running_count.saturating_sub(1);
                }
                if entry_is_terminal(&removed) {
                    let still_terminal = self.keys_by_run_id.get(&run_id).is_some_and(|keys| {
                        keys.iter().any(|other| {
                            ordered.get(other).is_some_and(|e| {
                                entry_is_terminal(e)
                                    && e.summary.project_id == removed.summary.project_id
                            })
                        })
                    });
                    if !still_terminal {
                        Self::remove_terminal_membership(
                            &mut self.terminal_by_project,
                            &removed.summary.project_id,
                            &run_id,
                        );
                    }
                }
                self.dirty_keys.record(&run_id);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        let dropped = self.ordered.len();
        if dropped > 0 {
            note_entry_install_visit(dropped);
        }
        self.ordered.clear();
        self.keys_by_run_id.clear();
        self.running_count = 0;
        self.terminal_by_project.clear();
        self.next_slot = 0;
        self.dirty_keys.mark_overflow();
    }

    #[cfg(test)]
    fn rebuild_indexes_from_ordered(&mut self) {
        self.keys_by_run_id.clear();
        self.running_count = 0;
        self.terminal_by_project.clear();
        for (key, entry) in self.ordered.iter() {
            note_entry_install_visit(1);
            if entry.summary.state == TestRunState::Running {
                self.running_count += 1;
            }
            Self::record_terminal_entry(&mut self.terminal_by_project, entry);
            self.keys_by_run_id
                .entry(entry.summary.run_id.clone())
                .or_default()
                .insert(key.clone());
        }
    }

    /// Test-only change of one entry by list ordinal; re-keys and resyncs the
    /// lookup and counters so disk order changes never leave a stale map key.
    #[cfg(test)]
    pub(crate) fn update<R>(
        &mut self,
        position: usize,
        change: impl FnOnce(&mut TestRunEntry) -> R,
    ) -> R {
        let key = self
            .ordered
            .keys()
            .nth(position)
            .cloned()
            .expect("entry position in bounds");
        let mut entry = self.ordered.remove(&key).expect("entry present");
        let old_id = entry.summary.run_id.clone();
        let result = change(&mut entry);
        let new_id = entry.summary.run_id.clone();
        let new_key = TestRunOrderKey::from_disk(&entry.disk, key.slot);
        self.ordered.insert(new_key, entry);
        self.rebuild_indexes_from_ordered();
        self.dirty_keys.record(&old_id);
        if new_id != old_id {
            self.dirty_keys.record(&new_id);
        }
        result
    }

    /// Test-only change of every entry with `run_id`; re-keys and resyncs the
    /// lookup and counters so disk order changes never leave a stale map key.
    #[cfg(test)]
    pub(crate) fn update_by_run_id(
        &mut self,
        run_id: &str,
        mut change: impl FnMut(&mut TestRunEntry),
    ) {
        let keys: Vec<TestRunOrderKey> = self
            .keys_by_run_id
            .get(run_id)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        if keys.is_empty() {
            return;
        }
        let mut dirty_ids = BTreeSet::new();
        {
            let ordered = &mut *self.ordered;
            for key in keys {
                if let Some(mut entry) = ordered.remove(&key) {
                    dirty_ids.insert(entry.summary.run_id.clone());
                    change(&mut entry);
                    dirty_ids.insert(entry.summary.run_id.clone());
                    let new_key = TestRunOrderKey::from_disk(&entry.disk, key.slot);
                    ordered.insert(new_key, entry);
                }
            }
        }
        self.rebuild_indexes_from_ordered();
        for id in dirty_ids {
            self.dirty_keys.record(&id);
        }
    }

    /// Maps each run id to the list ordinals of its keys in `keys_by_run_id`,
    /// preserving the exact per-run-id key set order and asserting no stale
    /// keys or empty buckets exist.
    #[cfg(test)]
    pub(crate) fn keys_by_run_id_ordinals(&self) -> HashMap<String, Vec<usize>> {
        let ordinal_by_key: BTreeMap<&TestRunOrderKey, usize> = self
            .ordered
            .keys()
            .enumerate()
            .map(|(ordinal, key)| (key, ordinal))
            .collect();
        self.keys_by_run_id
            .iter()
            .map(|(run_id, keys)| {
                assert!(
                    !keys.is_empty(),
                    "keys_by_run_id bucket for {run_id} must not be empty"
                );
                let ordinals = keys
                    .iter()
                    .map(|key| {
                        *ordinal_by_key.get(key).unwrap_or_else(|| {
                            panic!("dangling key in keys_by_run_id for {run_id}")
                        })
                    })
                    .collect();
                (run_id.clone(), ordinals)
            })
            .collect()
    }

    /// Rebuilds an independent `TestRunEntries` from scratch from the same
    /// entries, for test-only consistency oracles.
    #[cfg(test)]
    pub(crate) fn rebuilt_from_scratch(&self) -> Self {
        Self::from(self.ordered.values().cloned().collect::<Vec<_>>())
    }

    /// Asserts that canonical order, per-run-id keys, `running_count`, and
    /// `terminal_by_project` all match a fresh container built from scratch
    /// from the same entries.
    #[cfg(test)]
    pub(crate) fn assert_matches_from_scratch(&self, label: &str) {
        let rebuilt = self.rebuilt_from_scratch();
        for (key, entry) in self.ordered.iter() {
            assert_eq!(
                key.started_at, entry.disk.started_at,
                "order key started_at mismatch at {label}"
            );
            assert_eq!(
                key.disk_run_id, entry.disk.run_id,
                "order key disk_run_id mismatch at {label}"
            );
        }
        assert!(
            self.iter()
                .zip(self.iter().skip(1))
                .all(|(left, right)| test_run_list_order(&left.disk, &right.disk)
                    != std::cmp::Ordering::Greater),
            "entries out of test_run_list_order at {label}"
        );
        let actual_order: Vec<_> = self
            .iter()
            .map(|e| {
                (
                    e.summary.run_id.as_str(),
                    e.disk.started_at.as_deref(),
                    e.disk.run_id.as_str(),
                    e.discovered_project_id.as_deref(),
                    Arc::as_ptr(&e.disk),
                )
            })
            .collect();
        let expected_order: Vec<_> = rebuilt
            .iter()
            .map(|e| {
                (
                    e.summary.run_id.as_str(),
                    e.disk.started_at.as_deref(),
                    e.disk.run_id.as_str(),
                    e.discovered_project_id.as_deref(),
                    Arc::as_ptr(&e.disk),
                )
            })
            .collect();
        assert_eq!(
            actual_order, expected_order,
            "entry canonical order mismatch at {label}"
        );
        assert_eq!(
            self.keys_by_run_id_ordinals(),
            rebuilt.keys_by_run_id_ordinals(),
            "per-run-id keys mismatch at {label}"
        );
        assert_eq!(
            self.keys_by_run_id
                .values()
                .map(BTreeSet::len)
                .sum::<usize>(),
            self.ordered.len(),
            "per-run-id key total count mismatch at {label}"
        );
        assert_eq!(
            self.running_count, rebuilt.running_count,
            "running_count mismatch at {label}"
        );
        assert_eq!(
            self.terminal_by_project, rebuilt.terminal_by_project,
            "terminal_by_project mismatch at {label}"
        );
    }
}

impl From<Vec<TestRunEntry>> for TestRunEntries {
    fn from(entries: Vec<TestRunEntry>) -> Self {
        let mut indexed = Self::default();
        indexed.install_fresh_ordered(entries);
        indexed
    }
}

impl FromIterator<TestRunEntry> for TestRunEntries {
    fn from_iter<T: IntoIterator<Item = TestRunEntry>>(entries: T) -> Self {
        entries.into_iter().collect::<Vec<_>>().into()
    }
}

impl<'a> IntoIterator for &'a TestRunEntries {
    type Item = &'a TestRunEntry;
    type IntoIter = std::collections::btree_map::Values<'a, TestRunOrderKey, TestRunEntry>;
    fn into_iter(self) -> Self::IntoIter {
        self.ordered.values()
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
/// - `pending`: incomplete `test-*` run directories waiting for `request.json`
///   or `results.json` (plus bounded inconclusive-admission retries).
/// - `recoverable_unknown` + `recoverable_unknown_cursor`: settled
///   confirmed-`Unknown` run directories probed in bounded round-robin slices
///   (`TEST_RUN_UNKNOWN_PROBE_BUDGET` per active or idle tick) via direct
///   `BTreeMap` range rotation without rebuilding an auxiliary order vector or
///   heating their parent `review-runs` directory.
/// - `cold_order` + `cold_cursor`: round-robin slice for bounded O(1) idle
///   probing in `test_run_tracked_dirs_changed`.
/// - `dirty_probe_dirs`: cold directories noticed as changed by an idle probe
///   plus `review-runs` parent and exact run directories noted at test-run
///   registration (`note_registered_run_dir`) or re-queued after a transient
///   `read_dir` failure. The next rescan always visits them and clears cached
///   parent settlement so equal-mtime or already-listed registrations are
///   still discovered without re-probing unchanged siblings.
/// - `registered_retry_remaining`: bounded per-directory retry budget for
///   registered `review-runs` directories whose listing failed transiently so
///   idle ticks retry discovery even with unchanged directory mtime without
///   spinning indefinitely on permanent read errors.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunTrackedDirs {
    pub(crate) by_common: BTreeMap<PathBuf, BTreeMap<PathBuf, Option<std::time::SystemTime>>>,
    pub(crate) hot_dirs: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    pub(crate) pending: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    pub(crate) recoverable_unknown: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    pub(crate) recoverable_unknown_by_parent: HashMap<PathBuf, HashSet<PathBuf>>,
    pub(crate) recoverable_unknown_cursor: Option<PathBuf>,
    pub(crate) cold_order: Vec<(PathBuf, PathBuf)>,
    pub(crate) cold_cursor: usize,
    pub(crate) dirty_probe_dirs: HashSet<PathBuf>,
    pub(crate) registered_dirty_run_dirs: HashSet<PathBuf>,
    pub(crate) registered_retry_remaining: BTreeMap<PathBuf, u8>,
    pub(crate) inconclusive_admission_retries: HashMap<PathBuf, u8>,
}

impl TestRunTrackedDirs {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
            && self.recoverable_unknown.is_empty()
            && self.by_common.values().all(BTreeMap::is_empty)
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&PathBuf, &Option<std::time::SystemTime>)> {
        self.by_common
            .values()
            .flat_map(|dirs| dirs.iter())
            .chain(self.pending.iter())
            .chain(self.recoverable_unknown.iter())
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
        for (dir, stamp) in &mut self.recoverable_unknown {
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

    pub(crate) fn pending_entries(&self) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
        #[cfg(test)]
        TEST_RUN_LOCK_TRACKED_OPS.with(|count| count.set(count.get() + self.pending.len()));
        self.pending
            .iter()
            .map(|(dir, stamp)| (dir.clone(), *stamp))
            .collect()
    }

    fn take_unknown_probe_entries(
        &mut self,
        budget: usize,
    ) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
        let total = self.recoverable_unknown.len();
        if total == 0 || budget == 0 {
            return Vec::new();
        }
        let take = budget.min(total);
        let mut batch = Vec::with_capacity(take);
        if let Some(cursor) = &self.recoverable_unknown_cursor {
            for (dir, stamp) in self
                .recoverable_unknown
                .range((
                    std::ops::Bound::Excluded(cursor.clone()),
                    std::ops::Bound::Unbounded,
                ))
                .take(take)
            {
                batch.push((dir.clone(), *stamp));
            }
        }
        if batch.len() < take {
            let remaining = take - batch.len();
            for (dir, stamp) in self.recoverable_unknown.iter().take(remaining) {
                batch.push((dir.clone(), *stamp));
            }
        }
        self.recoverable_unknown_cursor = batch.last().map(|(dir, _)| dir.clone());
        batch
    }

    pub(crate) fn next_unknown_probe_batch(
        &mut self,
        budget: usize,
    ) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
        let batch = self.take_unknown_probe_entries(budget);
        #[cfg(test)]
        TEST_RUN_LOCK_TRACKED_OPS.with(|count| count.set(count.get() + batch.len()));
        batch
    }

    pub(crate) fn note_registered_run_dir(&mut self, review_dir: PathBuf, run_dir: PathBuf) {
        self.dirty_probe_dirs.insert(review_dir.clone());
        if run_dir.file_name().is_some_and(test_run_has_dir_prefix) {
            self.registered_dirty_run_dirs.insert(run_dir);
        }
        self.registered_retry_remaining
            .insert(review_dir, TEST_RUN_REGISTERED_DIR_RETRY_LIMIT);
    }

    pub(crate) fn has_dirty_probe_dirs(&self) -> bool {
        !self.dirty_probe_dirs.is_empty()
    }

    pub(crate) fn reconcile_registered_dir_retries(
        &mut self,
        is_known_review_dir: impl Fn(&FsPath) -> bool,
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
            } else if visited_review_dirs.contains(dir) || !is_known_review_dir(dir) {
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

    pub(crate) fn take_registered_dirty_run_dirs(&mut self) -> Vec<PathBuf> {
        self.registered_dirty_run_dirs.drain().collect()
    }

    pub(crate) fn next_idle_probe_batch(
        &mut self,
        cold_budget: usize,
        unknown_budget: usize,
    ) -> Vec<(PathBuf, Option<std::time::SystemTime>, bool)> {
        let mut batch = Vec::with_capacity(
            self.hot_dirs.len()
                + self.pending.len()
                + cold_budget.min(self.cold_order.len())
                + unknown_budget.min(self.recoverable_unknown.len()),
        );
        let mut seen = HashSet::with_capacity(self.hot_dirs.len() + self.pending.len());
        for (dir, stamp) in &self.hot_dirs {
            if seen.insert(dir.clone()) {
                batch.push((dir.clone(), *stamp, false));
            }
        }
        for (dir, stamp) in &self.pending {
            if seen.insert(dir.clone()) {
                batch.push((dir.clone(), *stamp, true));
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
                        batch.push((dir.clone(), *stamp, false));
                        added += 1;
                    }
                }
            }
            self.cold_cursor = (self.cold_cursor + visited) % total;
        }
        for (dir, stamp) in self.take_unknown_probe_entries(unknown_budget) {
            if seen.insert(dir.clone()) {
                batch.push((dir, stamp, true));
            }
        }
        #[cfg(test)]
        TEST_RUN_LOCK_TRACKED_OPS.with(|count| count.set(count.get() + batch.len()));
        batch
    }

    fn insert_recoverable_unknown(&mut self, dir: PathBuf, stamp: Option<std::time::SystemTime>) {
        if let Some(parent) = dir.parent() {
            self.recoverable_unknown_by_parent
                .entry(parent.to_path_buf())
                .or_default()
                .insert(dir.clone());
        }
        self.recoverable_unknown.insert(dir, stamp);
    }

    fn remove_recoverable_unknown(&mut self, dir: &FsPath) {
        if self.recoverable_unknown.remove(dir).is_some()
            && let Some(parent) = dir.parent()
            && let Some(children) = self.recoverable_unknown_by_parent.get_mut(parent)
        {
            children.remove(dir);
            if children.is_empty() {
                self.recoverable_unknown_by_parent.remove(parent);
            }
        }
    }

    pub(crate) fn apply_scan(
        &mut self,
        current_common_dirs: &HashSet<PathBuf>,
        repo_updates: Vec<TestRunTrackedRepoUpdate>,
        pending_dirs: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
        replace_recoverable_unknown: bool,
        recoverable_unknown_add: Vec<(PathBuf, Option<std::time::SystemTime>)>,
        recoverable_unknown_remove: Vec<PathBuf>,
    ) {
        let mut removed_parents = HashSet::<PathBuf>::new();
        let before_repos = self.by_common.len();
        self.by_common.retain(|common, repo_dirs| {
            let keep = current_common_dirs.contains(common);
            if !keep {
                removed_parents.extend(repo_dirs.keys().cloned());
            }
            keep
        });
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
                    removed_parents.insert(removed_dir);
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
        if replace_recoverable_unknown {
            self.recoverable_unknown.clear();
            self.recoverable_unknown_by_parent.clear();
            for (dir, stamp) in recoverable_unknown_add {
                self.insert_recoverable_unknown(dir, stamp);
                #[cfg(test)]
                {
                    lock_ops += 1;
                }
            }
        } else {
            // Apply removals before additions so a run re-classified as
            // settled confirmed-Unknown in the same scan stays tracked.
            for dir in recoverable_unknown_remove {
                self.remove_recoverable_unknown(&dir);
                #[cfg(test)]
                {
                    lock_ops += 1;
                }
            }
            for parent in removed_parents {
                if let Some(children) = self.recoverable_unknown_by_parent.remove(&parent) {
                    for dir in children {
                        self.recoverable_unknown.remove(&dir);
                        #[cfg(test)]
                        {
                            lock_ops += 1;
                        }
                    }
                }
            }
            for (dir, stamp) in recoverable_unknown_add {
                self.insert_recoverable_unknown(dir, stamp);
                #[cfg(test)]
                {
                    lock_ops += 1;
                }
            }
        }
        if self.recoverable_unknown.is_empty() {
            self.recoverable_unknown_cursor = None;
        }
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

/// Parse cache keyed by native run directory with a secondary `run_id` index
/// so compaction detail retirement evicts all cached directories for a run in
/// O(1) without scanning unrelated history under `StateInner`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunParsedCache {
    by_dir: HashMap<PathBuf, Arc<TestRunDisk>>,
    dirs_by_run_id: HashMap<String, HashSet<PathBuf>>,
}

impl TestRunParsedCache {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            by_dir: HashMap::with_capacity(capacity),
            dirs_by_run_id: HashMap::with_capacity(capacity),
        }
    }

    pub(crate) fn insert(
        &mut self,
        dir: PathBuf,
        disk: Arc<TestRunDisk>,
    ) -> Option<Arc<TestRunDisk>> {
        let run_id = disk.run_id.clone();
        let previous = self.by_dir.insert(dir.clone(), disk);
        if let Some(prev) = &previous {
            if prev.run_id != run_id {
                self.remove_dir_from_run_id(&prev.run_id, &dir);
                self.dirs_by_run_id.entry(run_id).or_default().insert(dir);
            }
        } else {
            self.dirs_by_run_id.entry(run_id).or_default().insert(dir);
        }
        previous
    }

    pub(crate) fn remove(&mut self, dir: &FsPath) -> Option<Arc<TestRunDisk>> {
        let removed = self.by_dir.remove(dir)?;
        self.remove_dir_from_run_id(&removed.run_id, dir);
        Some(removed)
    }

    pub(crate) fn remove_run_id(&mut self, run_id: &str) -> usize {
        let Some(dirs) = self.dirs_by_run_id.remove(run_id) else {
            return 0;
        };
        let mut removed = 0;
        for dir in dirs {
            #[cfg(test)]
            TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|count| count.set(count.get() + 1));
            if self.by_dir.remove(&dir).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// Test-only mutable access for non-key fields (`locator_identity`, etc.).
    /// Callers must not mutate `disk.run_id`, which keys `dirs_by_run_id`.
    #[cfg(test)]
    pub(crate) fn values_mut(&mut self) -> HashMapValuesMut<'_, PathBuf, Arc<TestRunDisk>> {
        self.by_dir.values_mut()
    }

    fn remove_dir_from_run_id(&mut self, run_id: &str, dir: &FsPath) {
        if let Some(dirs) = self.dirs_by_run_id.get_mut(run_id) {
            dirs.remove(dir);
            if dirs.is_empty() {
                self.dirs_by_run_id.remove(run_id);
            }
        }
    }
}

impl Deref for TestRunParsedCache {
    type Target = HashMap<PathBuf, Arc<TestRunDisk>>;

    fn deref(&self) -> &Self::Target {
        &self.by_dir
    }
}

impl<'a> IntoIterator for &'a TestRunParsedCache {
    type Item = (&'a PathBuf, &'a Arc<TestRunDisk>);
    type IntoIter = HashMapIter<'a, PathBuf, Arc<TestRunDisk>>;

    fn into_iter(self) -> Self::IntoIter {
        self.by_dir.iter()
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
    /// Projects queued for project-scoped compaction when an observation fence
    /// settles on the background persistence path without clearing the global
    /// `compaction_examined_revision` marker.
    pub(crate) pending_compaction_projects: HashSet<Option<String>>,
    /// `inner.projects.stamp()` at the last full compaction pass so project
    /// additions/removals fall back to examining all projects once.
    pub(crate) last_compaction_projects_stamp: Option<PersistMetadataStamp>,
    pub(crate) compactions_durable: TrackedStringSet,
    pub(crate) compactions_revalidating: TrackedStringSet,
    pub(crate) compaction_persistence: TestRunCompactionPersistence,
    pub(crate) compaction_stamps: HashMap<String, (TestRunFileStamp, TestRunFileStamp, bool)>,
    pub(crate) compacted_targets_cache: TestRunCompactedTargetsCache,
    pub(crate) registered_terminal_by_project_cache: RegisteredTerminalByProjectCache,
    pub(crate) registered: TrackedStringSet,
    pub(crate) registration_failures: TrackedStringSet,
    pub(crate) observations_durable: TrackedStringSet,
    pub(crate) observations_failed: TrackedStringSet,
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
    pub(crate) parsed: TestRunParsedCache,
    /// The directories whose change means a run appeared or became readable,
    /// partitioned by repository common dir, hot/essential set, pending run
    /// dirs, and a bounded round-robin cold slice for O(1) idle probing.
    pub(crate) tracked_dirs: TestRunTrackedDirs,
    /// Cached directory listings keyed by modification time so quiescent
    /// worktrees and `review-runs` directories are not re-enumerated on every
    /// rescan.
    pub(crate) dir_cache: TestRunDirCache,
    /// Cached live session workdirs and carried-check indices invalidated in
    /// O(1) by `StateInner::sessions.stamp()`.
    pub(crate) hot_session_workdirs_cache: TestRunHotSessionWorkdirsCache,
    /// Persistent incremental scan state so steady-state partial ticks evaluate
    /// only active/changed/rotating runs instead of the entire historical corpus.
    pub(crate) incremental_scan: TestRunIncrementalScanState,
    /// Exact `StateInner` stamps from the last clean committed scan for the
    /// zero-projection fast commit path when nothing changed.
    pub(crate) last_commit_stamps: Option<TestRunCommitCutStamps>,
    /// Actionable pending card work (transient failure-excerpt retry, resident
    /// unindexed card transition, or earliest late-sight card expiry) requiring
    /// `sync_test_run_cards_traced_locked` even without index changes.
    pub(crate) last_scan_pending_card_work: TestRunPendingCardWork,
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
    /// True after a full card-sync pass has seeded `first_sight`,
    /// `unindexed_card_ids`, and `cards_needing_excerpt` for the current
    /// index so single-run delta scans avoid O(N) entry/card traversals.
    pub(crate) card_sync_initialized: bool,
    /// `inner.test_run_cards.stamp()` after the last card sync so external
    /// mutations to `test_run_cards` trigger a full sync once.
    pub(crate) card_sync_cards_stamp: Option<PersistMetadataStamp>,
    /// Stamp of `inner.test_run_cards` matching `non_terminal_card_ids` and
    /// `card_owner_counts`. When equal to `inner.test_run_cards.stamp()`,
    /// attention and card-owner queries avoid scanning `inner.test_run_cards`.
    pub(crate) card_index_cards_stamp: Option<PersistMetadataStamp>,
    /// Run IDs in `inner.test_run_cards` whose `terminal` flag is `false`.
    pub(crate) non_terminal_card_ids: HashSet<String>,
    /// Reference counts of `card.session_id` across `inner.test_run_cards`.
    pub(crate) card_owner_counts: HashMap<String, usize>,
    /// Persisted cards whose `run_id` is currently absent from `entries` and
    /// still need active processing (unsettled non-terminal orphans or terminal
    /// cards awaiting late-sight cleanup).
    pub(crate) unindexed_card_ids: HashSet<String>,
    /// Non-terminal unindexed cards already settled to `Unknown(NotIndexed)`
    /// (or `Cold`), grouped by owner `session_id` so unrelated stage updates do
    /// not revisit them.
    pub(crate) settled_orphan_cards_by_owner: HashMap<String, HashSet<String>>,
    /// Reverse index `run_id -> session_id` for O(1) removal from
    /// `settled_orphan_cards_by_owner` when an orphaned run returns.
    pub(crate) settled_orphan_owner_by_run: HashMap<String, String>,
    /// Whether `settled_orphan_*_dirty` epochs were captured from a fresh
    /// `hot_session_workdirs_cache`.
    pub(crate) settled_orphan_epochs_valid: bool,
    pub(crate) settled_orphan_identity_dirty: DirtyKeyEpoch,
    pub(crate) settled_orphan_transcript_dirty: DirtyKeyEpoch,
    /// Persisted cards whose indexed run is `Failed`, whose stored failure
    /// excerpt digest differs from the run's current `results.digest`, and
    /// whose card is not currently known to be `Cold`.
    pub(crate) cards_needing_excerpt: HashSet<String>,
    /// `Cold` failed cards whose stored excerpt digest is stale, grouped by
    /// owner `session_id` so unrelated running-stage deltas do not probe them
    /// until their owner's transcript window or identity changes.
    pub(crate) cold_excerpt_cards_by_owner: HashMap<String, HashSet<String>>,
    /// Reverse index `run_id -> session_id` for O(1) removal from
    /// `cold_excerpt_cards_by_owner`.
    pub(crate) cold_excerpt_owner_by_run: HashMap<String, String>,
    /// Carded runs whose off-lock cold-window hydration hit a transient
    /// conflict (`None` = immediate retry) or transient server/SQLite read
    /// failure (`Some(due_at)` = delayed retry) and still need a retry scan
    /// before compaction may retire them.
    pub(crate) excerpt_hydration_retry_run_ids:
        HashMap<String, Option<chrono::DateTime<chrono::Utc>>>,
    /// Carded runs whose persisted card was proven absent from the owner
    /// session's 64-message SQLite tail at `(session_id, message_id,
    /// total_message_count)`. While the owner's logical message count stays at
    /// or above that watermark, off-lock rescans skip re-reading SQLite.
    pub(crate) cold_card_beyond_tail: HashMap<String, (String, String, u32)>,
    /// Durable `Passed` card snapshots decoded right before boot byte-eviction,
    /// compared against the first scan's projection so unchanged sessions skip
    /// re-hydration while offline changes still reconcile. Cleared once the
    /// first full scan populates `entries`.
    pub(crate) boot_evicted_passed_cards: HashMap<String, TestRunCardSnapshot>,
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
        self.entries.running_count > 0
    }

    pub(crate) fn rebuild_card_index(
        &mut self,
        cards: &PersistTracked<BTreeMap<String, TestRunCardRef>>,
    ) {
        self.non_terminal_card_ids.clear();
        self.card_owner_counts.clear();
        for (run_id, card) in cards.iter() {
            if !card.terminal {
                self.non_terminal_card_ids.insert(run_id.clone());
            }
            *self
                .card_owner_counts
                .entry(card.session_id.clone())
                .or_default() += 1;
        }
        self.card_index_cards_stamp = Some(cards.stamp());
    }

    pub(crate) fn note_card_inserted(
        &mut self,
        stamp_before: PersistMetadataStamp,
        stamp_after: PersistMetadataStamp,
        run_id: &str,
        session_id: &str,
        terminal: bool,
        replaced: Option<&TestRunCardRef>,
    ) {
        self.cold_card_beyond_tail.remove(run_id);
        self.boot_evicted_passed_cards.remove(run_id);
        if self.card_index_cards_stamp != Some(stamp_before) {
            return;
        }
        if let Some(old) = replaced {
            self.decrement_card_owner(&old.session_id);
        }
        if terminal {
            self.non_terminal_card_ids.remove(run_id);
        } else {
            self.non_terminal_card_ids.insert(run_id.to_owned());
        }
        *self
            .card_owner_counts
            .entry(session_id.to_owned())
            .or_default() += 1;
        self.card_index_cards_stamp = Some(stamp_after);
    }

    pub(crate) fn note_card_terminal_updated(
        &mut self,
        stamp_before: PersistMetadataStamp,
        stamp_after: PersistMetadataStamp,
        run_id: &str,
        terminal: bool,
    ) {
        if self.card_index_cards_stamp != Some(stamp_before) {
            return;
        }
        if terminal {
            self.non_terminal_card_ids.remove(run_id);
        } else {
            self.non_terminal_card_ids.insert(run_id.to_owned());
        }
        self.card_index_cards_stamp = Some(stamp_after);
    }

    pub(crate) fn note_card_removed(
        &mut self,
        stamp_before: PersistMetadataStamp,
        stamp_after: PersistMetadataStamp,
        run_id: &str,
        removed: &TestRunCardRef,
    ) {
        self.cold_card_beyond_tail.remove(run_id);
        self.boot_evicted_passed_cards.remove(run_id);
        if self.card_index_cards_stamp != Some(stamp_before) {
            return;
        }
        self.non_terminal_card_ids.remove(run_id);
        self.decrement_card_owner(&removed.session_id);
        self.card_index_cards_stamp = Some(stamp_after);
    }

    fn decrement_card_owner(&mut self, session_id: &str) {
        if let Some(count) = self.card_owner_counts.get_mut(session_id) {
            if *count <= 1 {
                self.card_owner_counts.remove(session_id);
            } else {
                *count -= 1;
            }
        }
    }

    pub(crate) fn insert_settled_orphan_card(&mut self, run_id: &str, session_id: &str) {
        self.remove_settled_orphan_card(run_id);
        self.settled_orphan_cards_by_owner
            .entry(session_id.to_owned())
            .or_default()
            .insert(run_id.to_owned());
        self.settled_orphan_owner_by_run
            .insert(run_id.to_owned(), session_id.to_owned());
    }

    pub(crate) fn remove_settled_orphan_card(&mut self, run_id: &str) {
        if let Some(owner) = self.settled_orphan_owner_by_run.remove(run_id)
            && let Some(bucket) = self.settled_orphan_cards_by_owner.get_mut(&owner)
        {
            bucket.remove(run_id);
            if bucket.is_empty() {
                self.settled_orphan_cards_by_owner.remove(&owner);
            }
        }
    }

    pub(crate) fn clear_settled_orphan_cards(&mut self) {
        self.settled_orphan_cards_by_owner.clear();
        self.settled_orphan_owner_by_run.clear();
    }

    pub(crate) fn insert_cold_excerpt_card(&mut self, run_id: &str, session_id: &str) {
        self.remove_cold_excerpt_card(run_id);
        self.cold_excerpt_cards_by_owner
            .entry(session_id.to_owned())
            .or_default()
            .insert(run_id.to_owned());
        self.cold_excerpt_owner_by_run
            .insert(run_id.to_owned(), session_id.to_owned());
    }

    pub(crate) fn remove_cold_excerpt_card(&mut self, run_id: &str) {
        if let Some(owner) = self.cold_excerpt_owner_by_run.remove(run_id)
            && let Some(bucket) = self.cold_excerpt_cards_by_owner.get_mut(&owner)
        {
            bucket.remove(run_id);
            if bucket.is_empty() {
                self.cold_excerpt_cards_by_owner.remove(&owner);
            }
        }
    }

    pub(crate) fn clear_cold_excerpt_cards(&mut self) {
        self.cold_excerpt_cards_by_owner.clear();
        self.cold_excerpt_owner_by_run.clear();
    }

    pub(crate) fn remove_excerpt_need(&mut self, run_id: &str) {
        self.cards_needing_excerpt.remove(run_id);
        self.remove_cold_excerpt_card(run_id);
    }
}

/// A run read from disk with its state and project, before session
/// attribution, which needs the state lock.
#[derive(Clone, Debug)]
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
        run_dir: disk.run_dir_display().to_owned(),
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

/// Shared list-order comparison: newest first by start time, then by run id.
pub(crate) fn test_run_list_order_parts(
    left_started_at: Option<&str>,
    left_run_id: &str,
    right_started_at: Option<&str>,
    right_run_id: &str,
) -> std::cmp::Ordering {
    right_started_at
        .cmp(&left_started_at)
        .then_with(|| left_run_id.cmp(right_run_id))
}

/// Newest first by start time, then by run id.
pub(crate) fn test_run_list_order(left: &TestRunDisk, right: &TestRunDisk) -> std::cmp::Ordering {
    test_run_list_order_parts(
        left.started_at.as_deref(),
        &left.run_id,
        right.started_at.as_deref(),
        &right.run_id,
    )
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
            &chrono::Utc::now,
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
        self.refresh_test_runs_at_from(
            &chrono::Utc::now,
            "direct",
            writer_may_be_alive,
            publish,
            &std::time::Instant::now,
        )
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
            &|| now,
            "direct",
            writer_may_be_alive,
            publish,
            &std::time::Instant::now,
        )
    }

    #[cfg(test)]
    pub(crate) fn refresh_test_runs_from_with_liveness_and_clock(
        &self,
        origin: &'static str,
        writer_may_be_alive: &TestRunLiveness,
        scan_clock: &dyn Fn() -> std::time::Instant,
    ) -> bool {
        self.refresh_test_runs_at_from(
            &chrono::Utc::now,
            origin,
            writer_may_be_alive,
            &|_, _| {},
            scan_clock,
        )
    }

    fn refresh_test_runs_at_from(
        &self,
        wall_clock: &dyn Fn() -> chrono::DateTime<chrono::Utc>,
        origin: &'static str,
        writer_may_be_alive: &TestRunLiveness,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
        scan_clock: &dyn Fn() -> std::time::Instant,
    ) -> bool {
        let now = wall_clock();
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
        // Card refs, cold-card exclusions, and published detail versions are
        // captured later at the projection cut, and only on the non-fast path.
        let scan_started = scan_clock();
        let scan_system_now = std::time::SystemTime::now();
        points.mark("roots_requested");
        let unknown_probe_budget = {
            #[cfg(test)]
            {
                TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE
                    .with(std::cell::Cell::get)
                    .unwrap_or(TEST_RUN_UNKNOWN_PROBE_BUDGET)
            }
            #[cfg(not(test))]
            {
                TEST_RUN_UNKNOWN_PROBE_BUDGET
            }
        };
        let (
            roots,
            mut previous,
            reevaluate_cards,
            mut compacted_cache,
            mut compact_stamps,
            mut dir_cache,
            mut incremental,
            pending_tracked_entries,
            unknown_probe_entries,
            mut inconclusive_retries,
            dirty_probe_dirs,
            registered_dirty_run_dirs,
            session_workdirs,
            last_full_dir_scan,
            last_compacted_audit,
            last_scan_pending_card_work,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            points.mark("roots_acquired");
            let roots: Vec<(String, String)> = inner
                .projects
                .iter()
                .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
                .map(|project| (project.id.clone(), project.root_path.clone()))
                .collect();
            let mut compacted_cache = std::mem::take(&mut inner.test_runs.compacted_targets_cache);
            compacted_cache.reconcile_or_rebuild(&inner);
            compacted_cache.refresh_uninstalled_if_needed(&inner);
            let pending_tracked_entries = inner.test_runs.tracked_dirs.pending_entries();
            let unknown_probe_entries = inner
                .test_runs
                .tracked_dirs
                .next_unknown_probe_batch(unknown_probe_budget);
            let inconclusive_retries =
                std::mem::take(&mut inner.test_runs.tracked_dirs.inconclusive_admission_retries);
            // Seed bounded retry tracking once on the initial boot scan for any
            // registrations restored from persistence; steady-state ticks stay
            // event-driven via `note_registered_run_dir` with zero lock-held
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
            let registered_dirty_run_dirs = inner
                .test_runs
                .tracked_dirs
                .take_registered_dirty_run_dirs();
            let mut hot_session_cache =
                std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
            hot_session_cache.refresh_if_needed(&inner, wall_clock());
            let session_workdirs = hot_session_cache.workdirs.clone();
            inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
            let last_full_dir_scan = inner.test_runs.last_full_dir_scan;
            let last_compacted_audit = inner.test_runs.last_compacted_audit;
            let last_scan_pending_card_work = inner.test_runs.last_scan_pending_card_work;
            (
                roots,
                std::mem::take(&mut inner.test_runs.parsed),
                inner.test_runs.cards_enabled && inner.test_runs.cards_reevaluate,
                compacted_cache,
                std::mem::take(&mut inner.test_runs.compaction_stamps),
                std::mem::take(&mut inner.test_runs.dir_cache),
                std::mem::take(&mut inner.test_runs.incremental_scan),
                pending_tracked_entries,
                unknown_probe_entries,
                inconclusive_retries,
                dirty_probe_dirs,
                registered_dirty_run_dirs,
                session_workdirs,
                last_full_dir_scan,
                last_compacted_audit,
                last_scan_pending_card_work,
            )
        };
        let forced_full_scan = matches!(origin, "direct" | "wait-forced" | "initial");
        incremental.begin_scan_delta();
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
        let mut dirty_pending_run_dirs = Vec::<PathBuf>::new();
        // Always compute the hot review-dir set (even on forced scans) so
        // `TestRunTrackedDirs::hot_dirs` preserves active/recent/session
        // worktrees immediately after forced/initial scans as well.
        let hot_review_dirs = {
            let mut hot = HashSet::<PathBuf>::new();
            if incremental.valid {
                for run_dir in &incremental.active_dirs {
                    if let Some(parent) = run_dir.parent() {
                        hot.insert(parent.to_path_buf());
                    }
                }
            } else {
                for (run_dir, disk) in &previous {
                    if disk.needs_hot_tracking() {
                        if let Some(parent) = run_dir.parent() {
                            hot.insert(parent.to_path_buf());
                        }
                    }
                }
            }
            // Only pending run directories whose run genuinely needs hot
            // tracking heat their parent `review-runs` directory; settled
            // confirmed-Unknown runs stay tracked by their own run directory
            // without heating closed parent worktrees.
            for (dir, _) in &pending_tracked_entries {
                if previous
                    .get(dir)
                    .is_none_or(|disk| disk.needs_hot_tracking())
                    && let Some(parent) = dir.parent()
                {
                    hot.insert(parent.to_path_buf());
                }
            }
            for run_dir in &registered_dirty_run_dirs {
                // Evict only the newly registered run path from its parent's
                // cached listing so a repaired previously-listed run (e.g.
                // formerly `Unsupported`) is emitted as a membership delta on
                // the next parent enumeration without bypassing `read_dir` or
                // re-probing unchanged siblings.
                TestRunDirCache::evict_cached_run_entry_in(&mut dir_cache.review_dirs, run_dir);
            }
            for dir in &dirty_probe_dirs {
                if dir.file_name().is_some_and(test_run_has_dir_prefix) {
                    dirty_pending_run_dirs.push(dir.clone());
                    if previous
                        .get(dir)
                        .is_none_or(|disk| disk.needs_hot_tracking())
                        && let Some(parent) = dir.parent()
                    {
                        hot.insert(parent.to_path_buf());
                    }
                } else {
                    dir_cache.mark_review_dir_unsettled(dir);
                    if let Some(cached) = dir_cache.review_dirs.get_mut(dir) {
                        cached.compacted_only_at_gen = None;
                    }
                    if let Some(worktrees_dir) = dir.parent().and_then(|admin| admin.parent()) {
                        let missing_from_cache =
                            dir_cache.worktree_sets.get(worktrees_dir).map_or_else(
                                || {
                                    dir_cache.worktrees.get(worktrees_dir).is_none_or(|cached| {
                                        cached.entries.binary_search(dir).is_err()
                                    })
                                },
                                |set| !set.contains(dir),
                            );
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
                #[cfg(test)]
                TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|count| count.set(count.get() + 1));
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
            if hot_window.is_zero() {
                dir_cache.recent_review_dirs.clear();
            } else {
                dir_cache.recent_review_dirs.retain(|review_dir, modified| {
                    let keep = scan_system_now
                        .duration_since(*modified)
                        .is_ok_and(|age| age < hot_window);
                    if keep {
                        hot.insert(review_dir.clone());
                    }
                    keep
                });
            }
            hot
        };
        let uninstalled_compacted_dirs = compacted_cache.uninstalled_dirs.clone();
        let compacted_reconcile_parents =
            std::mem::take(&mut compacted_cache.reconcile_parent_dirs);
        let compacted_prune_run_ids = std::mem::take(&mut compacted_cache.prune_run_ids);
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

        let incremental_mode = !forced_full_scan
            && !direct_directory_change
            && incremental.valid
            && incremental.projects_key == projects;
        let mut scan_delta_changed = !incremental_mode;

        let mut reconcile_review_dirs = HashSet::<PathBuf>::new();
        let mut pending_promoted = HashSet::<PathBuf>::new();
        let mut recoverable_unknown_remove = Vec::<PathBuf>::new();
        let mut prior_scanned_by_dir = HashMap::<PathBuf, TestRunScanned>::new();
        let mut prior_unsupported_dirs = HashSet::<PathBuf>::new();
        if incremental_mode {
            reconcile_review_dirs.extend(compacted_reconcile_parents.iter().cloned());
            for dir in
                uninstalled_compacted_dirs.difference(&incremental.last_uninstalled_compacted_dirs)
            {
                reconcile_review_dirs.insert(dir.clone());
            }
            // Prune newly compacted or newly re-installed runs directly by
            // installed target `dir_key` without queueing their parent
            // directory or evaluating unchanged siblings.
            let mut compacted_to_prune = Vec::new();
            if !compacted_prune_run_ids.is_empty() {
                for run_id in &compacted_prune_run_ids {
                    if let Some(dir_key) = compacted_cache.dir_key_by_run_id.get(run_id)
                        && let Some(target) = compacted_cache.targets.get(dir_key)
                        && compacted_cache.is_installed(target)
                        && let Some(dirs) = incremental.dirs_by_dir_key.get(dir_key)
                    {
                        compacted_to_prune.extend(dirs.iter().cloned());
                    }
                }
            } else if incremental.compacted_membership_generation
                != compacted_cache.membership_generation
                && compacted_reconcile_parents.is_empty()
            {
                for (run_dir, entry) in &incremental.entries_by_dir {
                    if compacted_cache
                        .targets
                        .get(entry.scanned.disk.run_dir_key())
                        .is_some_and(|target| compacted_cache.is_installed(target))
                    {
                        compacted_to_prune.push(run_dir.clone());
                    }
                }
            }
            for run_dir in compacted_to_prune {
                inconclusive_retries.remove(&run_dir);
                recoverable_unknown_remove.push(run_dir.clone());
                let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                previous.remove(&run_dir);
                if winner_changed {
                    scan_delta_changed = true;
                }
                if let Some(dir) = promoted {
                    pending_promoted.insert(dir);
                }
            }
        } else {
            prior_scanned_by_dir = std::mem::take(&mut incremental.entries_by_dir)
                .into_iter()
                .map(|(dir, entry)| (dir, entry.scanned))
                .collect();
            prior_unsupported_dirs = incremental.unsupported_dirs.keys().cloned().collect();
            incremental.clear_entries();
        }

        let mut repo_tracked_updates = Vec::<TestRunTrackedRepoUpdate>::new();
        let mut pending_tracked_updates = BTreeMap::<PathBuf, Option<std::time::SystemTime>>::new();
        let mut recoverable_unknown_add = Vec::<(PathBuf, Option<std::time::SystemTime>)>::new();
        let mut audited_compacted_ids = HashSet::new();
        let mut changed_run_dir_keys = HashSet::new();
        let mut removed_review_dir_keys = HashSet::new();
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
        let mut remaining_same_stamp_budget =
            (bypass_periodic_cache && !full_scan_requested && !bypass_dir_cache)
                .then_some(TEST_RUN_SAME_STAMP_REENUM_BUDGET);
        let mut next_repo_cursor = repo_start;
        let mut repo_cursor_advanced = false;
        // Phase 1: rotate the cold-sweep and same-stamp audit budgets across
        // repositories so total work stays O(1) bounded across all repos.
        let mut repo_scans = Vec::<(usize, TestRunDirectoryScan)>::with_capacity(repo_count);
        for offset in 0..repo_count {
            let repo_idx = (repo_start + offset) % repo_count;
            let (_common_key, common_dir) = &common_dir_list[repo_idx];
            current_common_dirs.insert(common_dir.clone());
            let dir_scan = test_runs_directories_cached_incremental(
                common_dir,
                &mut dir_cache,
                scan_system_now,
                Some(&hot_review_dirs),
                full_scan_requested,
                bypass_dir_cache,
                remaining_cold_budget,
                bypass_periodic_cache,
                remaining_same_stamp_budget,
                compacted_only_gen,
                &uninstalled_compacted_dirs,
                incremental_mode,
                &reconcile_review_dirs,
                hot_window,
            );
            if let Some(remaining) = &mut remaining_cold_budget {
                *remaining = remaining.saturating_sub(dir_scan.cold_dirs_probed);
                if !bypass_periodic_cache && dir_scan.cold_dirs_probed > 0 && !repo_cursor_advanced
                {
                    next_repo_cursor = (repo_idx + 1) % repo_count;
                    repo_cursor_advanced = true;
                }
            }
            if let Some(remaining) = &mut remaining_same_stamp_budget {
                *remaining = remaining.saturating_sub(dir_scan.same_stamp_audited);
                if (dir_scan.same_stamp_audited > 0 || dir_scan.cold_dirs_probed > 0)
                    && !repo_cursor_advanced
                {
                    next_repo_cursor = (repo_idx + 1) % repo_count;
                    repo_cursor_advanced = true;
                }
            }
            repo_scans.push((repo_idx, dir_scan));
        }
        if bypass_periodic_cache {
            dir_cache.audit_repo_sweep_cursor = next_repo_cursor;
        } else {
            dir_cache.repo_sweep_cursor = next_repo_cursor;
        }

        // Select a bounded rotating batch of settled uncompacted runs (and
        // correctable `Unsupported` directories) on due periodic sweeps so
        // in-place edits/deletions/repairs under unchanged parent mtimes are
        // still caught without re-statting every terminal run.
        let terminal_revalidation_budget = {
            #[cfg(test)]
            {
                TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE
                    .with(std::cell::Cell::get)
                    .unwrap_or(TEST_RUN_TERMINAL_REVALIDATION_BATCH)
            }
            #[cfg(not(test))]
            {
                TEST_RUN_TERMINAL_REVALIDATION_BATCH
            }
        };
        let revalidation_batch: HashSet<PathBuf> = if periodic_dir_sweep_due && !forced_full_scan {
            incremental
                .next_revalidation_batch(terminal_revalidation_budget)
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        let unsupported_revalidation_batch: Vec<PathBuf> =
            if periodic_dir_sweep_due && !forced_full_scan {
                incremental.next_unsupported_revalidation_batch(terminal_revalidation_budget)
            } else {
                Vec::new()
            };

        // Phase 2: sort scans back into canonical `BTreeMap` repository order
        // before processing runs so duplicate `run_id` resolution stays
        // deterministic across rotated sweeps.
        repo_scans.sort_by_key(|(repo_idx, _)| *repo_idx);
        let mut full_parsed = if incremental_mode {
            TestRunParsedCache::default()
        } else {
            TestRunParsedCache::with_capacity(previous.len())
        };
        for (repo_idx, dir_scan) in repo_scans {
            let (common_key, common_dir) = &common_dir_list[repo_idx];
            let main_review_dir = common_dir.join("review-runs");
            repo_tracked_updates.push(TestRunTrackedRepoUpdate {
                common_dir: common_dir.clone(),
                full_scan: dir_scan.full_scan_performed,
                tracked: dir_scan.tracked.into_iter().collect(),
                removed: dir_scan.removed_review_dirs.clone(),
                hot_tracked: dir_scan.hot_tracked,
            });
            all_common_dirs_full_scanned &= dir_scan.full_scan_performed;
            if dir_scan.worktrees_read_failed {
                failed_worktree_roots
                    .insert(dir_scan.worktrees_dir.clone(), dir_scan.worktrees_stamp);
            }
            active_worktree_dirs.insert(dir_scan.worktrees_dir.clone());
            active_review_dirs.extend(dir_scan.active_review_dirs.iter().cloned());
            visited_review_dirs_all.extend(dir_scan.visited_review_dirs.iter().cloned());
            failed_review_dirs_all.extend(dir_scan.failed_review_dirs.iter().cloned());
            for changed_run_dir in &dir_scan.changed_run_dirs {
                changed_run_dir_keys
                    .insert(test_run_path_key(&test_run_display_path(changed_run_dir)));
            }
            for removed_dir in &dir_scan.removed_review_dirs {
                removed_review_dir_keys
                    .insert(test_run_path_key(&test_run_display_path(removed_dir)));
            }

            let mut promoted_to_evaluate = Vec::<PathBuf>::new();
            let mut promoted_dirs = HashSet::<PathBuf>::new();
            if incremental_mode {
                let mut still_pending_promoted = HashSet::<PathBuf>::new();
                for dir in pending_promoted.drain() {
                    if incremental
                        .entries_by_dir
                        .get(&dir)
                        .is_some_and(|entry| entry.common_key == *common_key)
                    {
                        promoted_dirs.insert(dir.clone());
                        promoted_to_evaluate.push(dir);
                    } else {
                        still_pending_promoted.insert(dir);
                    }
                }
                pending_promoted = still_pending_promoted;
                if dir_scan.active_partial_scan {
                    // Remove runs under deleted review-runs directories.
                    for removed_dir in &dir_scan.removed_review_dirs {
                        if let Some(children) =
                            incremental.unsupported_by_parent.get(removed_dir).cloned()
                        {
                            for run_dir in children {
                                incremental.remove_unsupported_dir(&run_dir);
                            }
                        }
                        if let Some(children) = incremental.dirs_by_parent.get(removed_dir).cloned()
                        {
                            for run_dir in children {
                                inconclusive_retries.remove(&run_dir);
                                recoverable_unknown_remove.push(run_dir.clone());
                                let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                                previous.remove(&run_dir);
                                if winner_changed {
                                    scan_delta_changed = true;
                                }
                                if let Some(dir) = promoted {
                                    if incremental
                                        .entries_by_dir
                                        .get(&dir)
                                        .is_some_and(|entry| entry.common_key == *common_key)
                                    {
                                        promoted_dirs.insert(dir.clone());
                                        promoted_to_evaluate.push(dir);
                                    } else {
                                        pending_promoted.insert(dir);
                                    }
                                }
                            }
                        }
                    }
                    // Remove runs missing from re-enumerated directories.
                    for (review_dir, fresh_runs) in &dir_scan.re_enumerated_review_dirs {
                        let fresh_set: HashSet<&PathBuf> = fresh_runs.iter().collect();
                        if let Some(existing_unsupported) =
                            incremental.unsupported_by_parent.get(review_dir).cloned()
                        {
                            for run_dir in existing_unsupported {
                                if !fresh_set.contains(&run_dir) {
                                    incremental.remove_unsupported_dir(&run_dir);
                                }
                            }
                        }
                        if let Some(existing) = incremental.dirs_by_parent.get(review_dir).cloned()
                        {
                            for run_dir in existing {
                                if !fresh_set.contains(&run_dir) {
                                    inconclusive_retries.remove(&run_dir);
                                    recoverable_unknown_remove.push(run_dir.clone());
                                    let (winner_changed, promoted) =
                                        incremental.remove_dir(&run_dir);
                                    previous.remove(&run_dir);
                                    if winner_changed {
                                        scan_delta_changed = true;
                                    }
                                    if let Some(dir) = promoted {
                                        if incremental
                                            .entries_by_dir
                                            .get(&dir)
                                            .is_some_and(|entry| entry.common_key == *common_key)
                                        {
                                            promoted_dirs.insert(dir.clone());
                                            promoted_to_evaluate.push(dir);
                                        } else {
                                            pending_promoted.insert(dir);
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // This repo ran a full scan (e.g. `.git/worktrees` mtime changed).
                    // Prune any previously tracked runs of this repo that are no longer
                    // present (excluding directories whose `read_dir` failed).
                    let fresh_set: HashSet<&PathBuf> = dir_scan.runs.iter().collect();
                    let stale_unsupported: Vec<PathBuf> = incremental
                        .unsupported_dirs
                        .iter()
                        .filter(|(run_dir, owner_common)| {
                            *owner_common == common_key
                                && !fresh_set.contains(run_dir)
                                && run_dir.parent().is_none_or(|parent| {
                                    !dir_scan.failed_review_dirs.contains(parent)
                                })
                        })
                        .map(|(run_dir, _)| run_dir.clone())
                        .collect();
                    for run_dir in stale_unsupported {
                        incremental.remove_unsupported_dir(&run_dir);
                    }
                    let stale: Vec<PathBuf> = incremental
                        .entries_by_dir
                        .iter()
                        .filter(|(run_dir, entry)| {
                            entry.common_key == *common_key
                                && !fresh_set.contains(run_dir)
                                && run_dir.parent().is_none_or(|parent| {
                                    !dir_scan.failed_review_dirs.contains(parent)
                                })
                        })
                        .map(|(run_dir, _)| run_dir.clone())
                        .collect();
                    for run_dir in stale {
                        inconclusive_retries.remove(&run_dir);
                        recoverable_unknown_remove.push(run_dir.clone());
                        let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                        previous.remove(&run_dir);
                        if winner_changed {
                            scan_delta_changed = true;
                        }
                        if let Some(dir) = promoted {
                            if incremental
                                .entries_by_dir
                                .get(&dir)
                                .is_some_and(|entry| entry.common_key == *common_key)
                            {
                                promoted_dirs.insert(dir.clone());
                                promoted_to_evaluate.push(dir);
                            } else {
                                pending_promoted.insert(dir);
                            }
                        }
                    }
                }
            }

            let mut candidate_set = HashSet::<PathBuf>::new();
            let mut admitted_run_dirs = HashSet::<PathBuf>::new();
            let freshly_enumerated_runs = dir_scan.freshly_enumerated_runs;
            let mut candidates = Vec::<PathBuf>::new();
            for run_dir in dir_scan.runs {
                if candidate_set.insert(run_dir.clone()) {
                    candidates.push(run_dir);
                }
            }
            if incremental_mode {
                let repo_owns_parent = |parent: &FsPath| -> bool {
                    parent == main_review_dir
                        || dir_cache
                            .worktree_sets
                            .get(&dir_scan.worktrees_dir)
                            .is_some_and(|set| set.contains(parent))
                };
                for run_dir in &incremental.active_dirs {
                    if incremental
                        .entries_by_dir
                        .get(run_dir)
                        .is_some_and(|entry| entry.common_key == *common_key)
                        && candidate_set.insert(run_dir.clone())
                    {
                        candidates.push(run_dir.clone());
                    }
                }
                enum TrackedRunProbeKind {
                    Pending,
                    UnknownProbe,
                    DirtyPending,
                }
                let dirty_pending_set: HashSet<&PathBuf> = dirty_pending_run_dirs.iter().collect();
                let mut handled_tracked_dirs = HashSet::<PathBuf>::new();
                let mut handled_inconclusive_dirs = HashSet::<PathBuf>::new();
                let mut admit_tracked_run_dir =
                    |run_dir: &PathBuf,
                     recorded_stamp: Option<std::time::SystemTime>,
                     kind: TrackedRunProbeKind| {
                        if candidate_set.contains(run_dir)
                            || handled_tracked_dirs.contains(run_dir)
                            || !run_dir.parent().is_some_and(repo_owns_parent)
                        {
                            return;
                        }
                        handled_tracked_dirs.insert(run_dir.clone());
                        let is_unknown_entry = match kind {
                            TrackedRunProbeKind::Pending => false,
                            TrackedRunProbeKind::UnknownProbe => true,
                            TrackedRunProbeKind::DirtyPending => previous
                                .get(run_dir)
                                .is_some_and(|disk| !disk.needs_hot_tracking()),
                        };
                        // Enforce no-follow directory admission BEFORE calling
                        // metadata-following stamp helpers on the run directory
                        // or its `results.json`.
                        match test_run_check_dir_admission(run_dir) {
                            TestRunDirAdmission::Admitted => {
                                inconclusive_retries.remove(run_dir);
                                // Settled confirmed-Unknown runs are probed in bounded
                                // slices (`TEST_RUN_UNKNOWN_PROBE_BUDGET`): skip full
                                // evaluation and PID probes while both stamps are unchanged.
                                if matches!(kind, TrackedRunProbeKind::UnknownProbe)
                                    && !dirty_pending_set.contains(run_dir)
                                    && let Some(disk) = previous.get(run_dir)
                                    && !disk.needs_hot_tracking()
                                {
                                    let current_dir_stamp = test_run_dir_stamp(run_dir);
                                    let current_results_stamp =
                                        test_run_file_stamp(&run_dir.join("results.json"));
                                    if current_dir_stamp.is_some()
                                        && current_dir_stamp == recorded_stamp
                                        && current_results_stamp == disk.results_stamp
                                    {
                                        return;
                                    }
                                }
                                admitted_run_dirs.insert(run_dir.clone());
                                if candidate_set.insert(run_dir.clone()) {
                                    candidates.push(run_dir.clone());
                                }
                            }
                            TestRunDirAdmission::Rejected => {
                                inconclusive_retries.remove(run_dir);
                                recoverable_unknown_remove.push(run_dir.clone());
                                TestRunDirCache::evict_cached_run_entry_in(
                                    &mut dir_cache.review_dirs,
                                    run_dir,
                                );
                                incremental.remove_unsupported_dir(run_dir);
                                let (winner_changed, promoted) = incremental.remove_dir(run_dir);
                                previous.remove(run_dir);
                                if winner_changed {
                                    scan_delta_changed = true;
                                }
                                if let Some(dir) = promoted {
                                    if incremental
                                        .entries_by_dir
                                        .get(&dir)
                                        .is_some_and(|entry| entry.common_key == *common_key)
                                    {
                                        promoted_dirs.insert(dir.clone());
                                        promoted_to_evaluate.push(dir);
                                    } else {
                                        pending_promoted.insert(dir);
                                    }
                                }
                            }
                            TestRunDirAdmission::Inconclusive => {
                                handled_inconclusive_dirs.insert(run_dir.clone());
                                let retries =
                                    inconclusive_retries.entry(run_dir.clone()).or_insert(0);
                                *retries = retries.saturating_add(1);
                                if *retries <= TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
                                    if !is_unknown_entry {
                                        pending_tracked_updates
                                            .insert(run_dir.clone(), recorded_stamp);
                                    }
                                    if let Some(parent) = run_dir.parent() {
                                        TestRunDirCache::mark_review_dir_unsettled_in(
                                            &mut dir_cache.review_dirs,
                                            &mut dir_cache.settled_worktree_review_dirs,
                                            parent,
                                        );
                                    }
                                } else {
                                    // Exhausted retries: evict live state so a
                                    // persistent error cannot pin Running forever,
                                    // but park the path in bounded periodic
                                    // revalidation so restoring access surfaces
                                    // terminal artifacts without a forced scan.
                                    inconclusive_retries.remove(run_dir);
                                    recoverable_unknown_remove.push(run_dir.clone());
                                    let (winner_changed, promoted) =
                                        incremental.remove_dir(run_dir);
                                    previous.remove(run_dir);
                                    incremental
                                        .note_unsupported_dir(common_key.clone(), run_dir.clone());
                                    if winner_changed {
                                        scan_delta_changed = true;
                                    }
                                    if let Some(dir) = promoted {
                                        if incremental
                                            .entries_by_dir
                                            .get(&dir)
                                            .is_some_and(|entry| entry.common_key == *common_key)
                                        {
                                            promoted_dirs.insert(dir.clone());
                                            promoted_to_evaluate.push(dir);
                                        } else {
                                            pending_promoted.insert(dir);
                                        }
                                    }
                                }
                            }
                        }
                    };
                for (run_dir, recorded_stamp) in &pending_tracked_entries {
                    admit_tracked_run_dir(run_dir, *recorded_stamp, TrackedRunProbeKind::Pending);
                }
                for (run_dir, recorded_stamp) in &unknown_probe_entries {
                    admit_tracked_run_dir(
                        run_dir,
                        *recorded_stamp,
                        TrackedRunProbeKind::UnknownProbe,
                    );
                }
                for run_dir in &dirty_pending_run_dirs {
                    admit_tracked_run_dir(run_dir, None, TrackedRunProbeKind::DirtyPending);
                }
                for run_dir in &revalidation_batch {
                    if !handled_inconclusive_dirs.contains(run_dir)
                        && incremental
                            .entries_by_dir
                            .get(run_dir)
                            .is_some_and(|entry| entry.common_key == *common_key)
                        && candidate_set.insert(run_dir.clone())
                    {
                        candidates.push(run_dir.clone());
                    }
                }
                for run_dir in &unsupported_revalidation_batch {
                    if incremental
                        .unsupported_dirs
                        .get(run_dir)
                        .is_some_and(|owner_common| owner_common == common_key)
                        && candidate_set.insert(run_dir.clone())
                    {
                        candidates.push(run_dir.clone());
                    }
                }
                for run_dir in promoted_to_evaluate {
                    if incremental
                        .entries_by_dir
                        .get(&run_dir)
                        .is_some_and(|entry| entry.common_key == *common_key)
                        && candidate_set.insert(run_dir.clone())
                    {
                        candidates.push(run_dir);
                    }
                }
                candidates.sort();
            }

            let mut non_compacted_parent_dirs = HashSet::<PathBuf>::new();
            let mut processed_dirs = HashSet::<PathBuf>::new();
            let mut candidate_queue = std::collections::VecDeque::from(candidates);
            while let Some(run_dir) = candidate_queue.pop_front() {
                processed_dirs.insert(run_dir.clone());
                let earlier = previous.remove(&run_dir);
                let run_dir_key = earlier
                    .as_ref()
                    .map(|disk| disk.run_dir_key().to_owned())
                    .unwrap_or_else(|| test_run_path_key(&test_run_display_path(&run_dir)));
                if let Some(compacted) = compacted_cache
                    .targets
                    .get(&run_dir_key)
                    .filter(|target| compacted_cache.is_installed(target))
                {
                    inconclusive_retries.remove(&run_dir);
                    recoverable_unknown_remove.push(run_dir.clone());
                    if incremental_mode {
                        incremental.remove_unsupported_dir(&run_dir);
                        let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                        if winner_changed {
                            scan_delta_changed = true;
                        }
                        if let Some(dir) = promoted {
                            if incremental
                                .entries_by_dir
                                .get(&dir)
                                .is_some_and(|entry| entry.common_key == *common_key)
                            {
                                let newly_promoted = promoted_dirs.insert(dir.clone());
                                if candidate_set.insert(dir.clone())
                                    || (newly_promoted && processed_dirs.contains(&dir))
                                {
                                    candidate_queue.push_back(dir);
                                }
                            } else {
                                pending_promoted.insert(dir);
                            }
                        }
                    }
                    let in_changed_run = changed_run_dir_keys.contains(&run_dir_key);
                    if !forced_full_scan && !in_changed_run {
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
                let in_revalidation_batch = revalidation_batch.contains(&run_dir);
                let promoted_for_revalidation = promoted_dirs.contains(&run_dir);
                let fast_terminal_reuse = dir_scan.active_partial_scan
                    && !in_revalidation_batch
                    && !promoted_for_revalidation
                    && earlier
                        .as_ref()
                        .is_some_and(|disk| disk.is_clean_terminal());
                let (dir_stamp, disk, disk_reused_unchanged) = if fast_terminal_reuse {
                    (
                        None,
                        earlier.expect("fast_terminal_reuse verified Some"),
                        true,
                    )
                } else {
                    if !freshly_enumerated_runs.contains(&run_dir)
                        && !admitted_run_dirs.contains(&run_dir)
                    {
                        match test_run_check_dir_admission(&run_dir) {
                            TestRunDirAdmission::Admitted => {
                                inconclusive_retries.remove(&run_dir);
                            }
                            TestRunDirAdmission::Rejected => {
                                inconclusive_retries.remove(&run_dir);
                                recoverable_unknown_remove.push(run_dir.clone());
                                TestRunDirCache::evict_cached_run_entry_in(
                                    &mut dir_cache.review_dirs,
                                    &run_dir,
                                );
                                if in_revalidation_batch
                                    || promoted_for_revalidation
                                    || incremental.unsupported_dirs.contains_key(&run_dir)
                                {
                                    if let Some(parent) = run_dir.parent() {
                                        TestRunDirCache::mark_review_dir_unsettled_in(
                                            &mut dir_cache.review_dirs,
                                            &mut dir_cache.settled_worktree_review_dirs,
                                            parent,
                                        );
                                    }
                                }
                                incremental.remove_unsupported_dir(&run_dir);
                                let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                                if winner_changed {
                                    scan_delta_changed = true;
                                }
                                if let Some(dir) = promoted {
                                    if incremental
                                        .entries_by_dir
                                        .get(&dir)
                                        .is_some_and(|entry| entry.common_key == *common_key)
                                    {
                                        let newly_promoted = promoted_dirs.insert(dir.clone());
                                        if candidate_set.insert(dir.clone())
                                            || (newly_promoted && processed_dirs.contains(&dir))
                                        {
                                            candidate_queue.push_back(dir);
                                        }
                                    } else {
                                        pending_promoted.insert(dir);
                                    }
                                }
                                continue;
                            }
                            TestRunDirAdmission::Inconclusive => {
                                // Already parked in bounded periodic revalidation
                                // after retry exhaustion: keep parked without
                                // re-heating the parent or re-entering `pending`.
                                if earlier.is_none()
                                    && (incremental.unsupported_dirs.contains_key(&run_dir)
                                        || prior_unsupported_dirs.contains(&run_dir))
                                {
                                    incremental
                                        .note_unsupported_dir(common_key.clone(), run_dir.clone());
                                    continue;
                                }
                                // Transient metadata error (e.g. `PermissionDenied`):
                                // preserve cached parse and indexed entry up to a
                                // bounded retry limit so transient faults recover
                                // while permanent EACCES does not pin Running forever.
                                let retries =
                                    inconclusive_retries.entry(run_dir.clone()).or_insert(0);
                                *retries = retries.saturating_add(1);
                                if *retries <= TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
                                    let keep_in_pending = earlier
                                        .as_ref()
                                        .is_none_or(|disk| disk.needs_hot_tracking());
                                    if let Some(disk) = earlier {
                                        if incremental_mode {
                                            previous.insert(run_dir.clone(), disk);
                                        } else {
                                            // Carry forward the cached scanned verdict
                                            // verbatim across bounded full-mode grace
                                            // instead of recomputing `state_at` against
                                            // stale bytes, while refreshing project
                                            // attribution from the current project roots.
                                            let settled = !disk.needs_hot_tracking();
                                            let project_id = test_run_project_id(
                                                disk.worktree_key(),
                                                &projects,
                                                common_key,
                                            );
                                            let entry_scanned = if let Some(mut cached) =
                                                prior_scanned_by_dir.remove(&run_dir)
                                            {
                                                cached.project_id = project_id;
                                                cached
                                            } else {
                                                let state = if settled
                                                    && disk.confirmed_unknown.is_some()
                                                {
                                                    TestRunState::Unknown
                                                } else {
                                                    disk.state_at(writer_may_be_alive, now)
                                                };
                                                TestRunScanned {
                                                    unknown_reason: test_run_unknown_reason(
                                                        &disk, state, false, now,
                                                    ),
                                                    disk: disk.clone(),
                                                    state,
                                                    project_id,
                                                }
                                            };
                                            if entry_scanned.state == TestRunState::Unknown
                                                && settled
                                            {
                                                recoverable_unknown_add
                                                    .push((run_dir.clone(), None));
                                            }
                                            full_parsed.insert(run_dir.clone(), disk);
                                            incremental.upsert_dir(
                                                common_key.clone(),
                                                run_dir.clone(),
                                                entry_scanned,
                                                settled,
                                            );
                                        }
                                    }
                                    if keep_in_pending {
                                        pending_tracked_updates.insert(run_dir.clone(), None);
                                    }
                                    if let Some(parent) = run_dir.parent() {
                                        TestRunDirCache::mark_review_dir_unsettled_in(
                                            &mut dir_cache.review_dirs,
                                            &mut dir_cache.settled_worktree_review_dirs,
                                            parent,
                                        );
                                    }
                                } else {
                                    // Exhausted retries: stop pinning live state, but
                                    // keep the path in bounded periodic revalidation
                                    // so restoring access surfaces terminal artifacts
                                    // without requiring a forced scan.
                                    inconclusive_retries.remove(&run_dir);
                                    recoverable_unknown_remove.push(run_dir.clone());
                                    let (winner_changed, promoted) =
                                        incremental.remove_dir(&run_dir);
                                    incremental
                                        .note_unsupported_dir(common_key.clone(), run_dir.clone());
                                    if winner_changed {
                                        scan_delta_changed = true;
                                    }
                                    if let Some(dir) = promoted {
                                        if incremental
                                            .entries_by_dir
                                            .get(&dir)
                                            .is_some_and(|entry| entry.common_key == *common_key)
                                        {
                                            let newly_promoted = promoted_dirs.insert(dir.clone());
                                            if candidate_set.insert(dir.clone())
                                                || (newly_promoted && processed_dirs.contains(&dir))
                                            {
                                                candidate_queue.push_back(dir);
                                            }
                                        } else {
                                            pending_promoted.insert(dir);
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                    } else {
                        inconclusive_retries.remove(&run_dir);
                    }
                    // A run directory still waiting for a file or still
                    // non-terminal (including recoverable `Unknown` runs) is
                    // stamped before its files are read: the launcher creates
                    // the directory, renames `request.json` and `results.json`,
                    // and `recover` rewrites terminal `results.json` inside it.
                    let dir_stamp = earlier
                        .as_ref()
                        .is_none_or(|disk| !disk.is_clean_terminal())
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
                    let (disk, reused) = match earlier {
                        Some(disk)
                            if (disk.read_failures == 0 || disk.results_malformed)
                                && disk.locator_identity.is_some()
                                && disk.request_stamp == request_stamp
                                && disk.results_stamp == results_stamp =>
                        {
                            (disk, true)
                        }
                        earlier => match TestRunDisk::read_classified(&run_dir, earlier.as_deref())
                        {
                            TestRunRead::Run(disk) => (Arc::new(disk), false),
                            TestRunRead::Pending => {
                                recoverable_unknown_remove.push(run_dir.clone());
                                incremental.remove_unsupported_dir(&run_dir);
                                if let Some(stamp) = dir_stamp {
                                    pending_tracked_updates.insert(run_dir.clone(), stamp);
                                } else if in_revalidation_batch
                                    || promoted_for_revalidation
                                    || !run_dir.exists()
                                {
                                    // A vanished run directory discovered under an
                                    // unchanged parent mtime invalidates its parent's
                                    // settled listing and evicts only that child entry
                                    // so reappearance is rediscovered without re-probing
                                    // unchanged siblings.
                                    TestRunDirCache::evict_cached_run_entry_in(
                                        &mut dir_cache.review_dirs,
                                        &run_dir,
                                    );
                                    if let Some(parent) = run_dir.parent() {
                                        TestRunDirCache::mark_review_dir_unsettled_in(
                                            &mut dir_cache.review_dirs,
                                            &mut dir_cache.settled_worktree_review_dirs,
                                            parent,
                                        );
                                    }
                                }
                                let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                                if winner_changed {
                                    scan_delta_changed = true;
                                }
                                if let Some(dir) = promoted {
                                    if incremental
                                        .entries_by_dir
                                        .get(&dir)
                                        .is_some_and(|entry| entry.common_key == *common_key)
                                    {
                                        let newly_promoted = promoted_dirs.insert(dir.clone());
                                        if candidate_set.insert(dir.clone())
                                            || (newly_promoted && processed_dirs.contains(&dir))
                                        {
                                            candidate_queue.push_back(dir);
                                        }
                                    } else {
                                        pending_promoted.insert(dir);
                                    }
                                }
                                continue;
                            }
                            TestRunRead::Unsupported => {
                                recoverable_unknown_remove.push(run_dir.clone());
                                let (winner_changed, promoted) = incremental.remove_dir(&run_dir);
                                incremental.note_unsupported_dir(common_key.clone(), run_dir);
                                if winner_changed {
                                    scan_delta_changed = true;
                                }
                                if let Some(dir) = promoted {
                                    if incremental
                                        .entries_by_dir
                                        .get(&dir)
                                        .is_some_and(|entry| entry.common_key == *common_key)
                                    {
                                        let newly_promoted = promoted_dirs.insert(dir.clone());
                                        if candidate_set.insert(dir.clone())
                                            || (newly_promoted && processed_dirs.contains(&dir))
                                        {
                                            candidate_queue.push_back(dir);
                                        }
                                    } else {
                                        pending_promoted.insert(dir);
                                    }
                                }
                                continue;
                            }
                        },
                    };
                    (dir_stamp, disk, reused)
                };
                #[cfg(test)]
                TEST_RUN_SCANNED_EVALUATIONS.with(|count| count.set(count.get() + 1));
                let mut disk = disk;
                // An unchanged confirmed-Unknown run with no heartbeat skips
                // OS PID liveness probes on ordinary incremental/directory-change
                // scans, while explicit forced refreshes and bounded rotating
                // periodic revalidation still re-check liveness so a corrected
                // wall-clock / restored liveness observation can clear ProcessGone.
                let mut state = if disk_reused_unchanged
                    && !forced_full_scan
                    && !in_revalidation_batch
                    && !disk.needs_hot_tracking()
                    && disk.confirmed_unknown.is_some()
                {
                    TestRunState::Unknown
                } else {
                    disk.state_at(writer_may_be_alive, now)
                };
                // An earlier disappearance confirmation cannot settle a
                // later observation after renewed heartbeat/PID liveness.
                if state == TestRunState::Running && disk.confirmed_unknown.is_some() {
                    Arc::make_mut(&mut disk).confirmed_unknown = None;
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
                }
                if incremental_mode {
                    previous.insert(run_dir.clone(), disk.clone());
                } else {
                    full_parsed.insert(run_dir.clone(), disk.clone());
                }
                // Incomplete runs stay in `pending`; settled confirmed-Unknown
                // runs go into the bounded rotating `recoverable_unknown` slice
                // so abandoned history stays O(1) per tick while CLI `recover`
                // is still discovered promptly without heating closed worktrees.
                if disk.results.is_none() {
                    if let Some(stamp) = dir_stamp {
                        pending_tracked_updates.insert(run_dir.clone(), stamp);
                    }
                    recoverable_unknown_remove.push(run_dir.clone());
                } else if state == TestRunState::Unknown && !disk.needs_hot_tracking() {
                    recoverable_unknown_add.push((run_dir.clone(), dir_stamp.flatten()));
                } else {
                    recoverable_unknown_remove.push(run_dir.clone());
                }
                let project_id = test_run_project_id(disk.worktree_key(), &projects, common_key);
                let settled = !disk.needs_hot_tracking();
                let entry_scanned = TestRunScanned {
                    unknown_reason: test_run_unknown_reason(
                        &disk,
                        state,
                        read_after_check_failed,
                        now,
                    ),
                    disk,
                    state,
                    project_id,
                };
                incremental.remove_unsupported_dir(&run_dir);
                let (winner_changed, promoted) =
                    incremental.upsert_dir(common_key.clone(), run_dir, entry_scanned, settled);
                if winner_changed {
                    scan_delta_changed = true;
                }
                if let Some(dir) = promoted {
                    if incremental
                        .entries_by_dir
                        .get(&dir)
                        .is_some_and(|entry| entry.common_key == *common_key)
                    {
                        let newly_promoted = promoted_dirs.insert(dir.clone());
                        if candidate_set.insert(dir.clone())
                            || (newly_promoted && processed_dirs.contains(&dir))
                        {
                            candidate_queue.push_back(dir);
                        }
                    } else {
                        pending_promoted.insert(dir);
                    }
                }
            }
            for review_dir in &dir_scan.visited_review_dirs {
                let has_non_compacted = non_compacted_parent_dirs.contains(review_dir)
                    || incremental
                        .dirs_by_parent
                        .get(review_dir)
                        .is_some_and(|children| !children.is_empty())
                    || incremental
                        .unsupported_by_parent
                        .get(review_dir)
                        .is_some_and(|children| !children.is_empty());
                if let Some(cached) = dir_cache.review_dirs.get_mut(review_dir) {
                    if cached.settled_when_enumerated
                        && !cached.entries.is_empty()
                        && !has_non_compacted
                        && !uninstalled_compacted_dirs.contains(review_dir)
                        && compacted_cache.membership_generation > 0
                    {
                        if cached.compacted_only_at_gen
                            != Some(compacted_cache.membership_generation)
                            && cached.entries.iter().all(|run_dir| {
                                let key = test_run_path_key(&test_run_display_path(run_dir));
                                compacted_cache
                                    .targets
                                    .get(&key)
                                    .is_some_and(|target| compacted_cache.is_installed(target))
                            })
                        {
                            cached.compacted_only_at_gen =
                                Some(compacted_cache.membership_generation);
                        }
                    } else if has_non_compacted || uninstalled_compacted_dirs.contains(review_dir) {
                        cached.compacted_only_at_gen = None;
                    }
                }
            }
        }
        let parsed = if incremental_mode {
            previous
        } else {
            inconclusive_retries.retain(|dir, _| {
                full_parsed.contains_key(dir) || pending_tracked_updates.contains_key(dir)
            });
            full_parsed
        };
        incremental.valid = true;
        incremental.projects_key = projects;
        incremental.compacted_membership_generation = compacted_cache.membership_generation;
        incremental.last_uninstalled_compacted_dirs = uninstalled_compacted_dirs;
        if all_common_dirs_full_scanned {
            dir_cache
                .worktrees
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .worktree_sets
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .settled_worktree_review_dirs
                .retain(|dir, entries| {
                    if !active_worktree_dirs.contains(dir) {
                        return false;
                    }
                    entries.retain(|review_dir| active_review_dirs.contains(review_dir));
                    true
                });
            dir_cache
                .review_dirs
                .retain(|dir, _| active_review_dirs.contains(dir));
            dir_cache
                .recent_review_dirs
                .retain(|dir, _| active_review_dirs.contains(dir));
            dir_cache
                .cold_sweep_cursors
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .audit_priority_cursors
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .audit_cold_cursors
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .audit_cold_first
                .retain(|dir, _| active_worktree_dirs.contains(dir));
            dir_cache
                .failed_worktrees_stamps
                .retain(|dir, _| active_worktree_dirs.contains(dir));
        }
        // Audit compacted runs:
        // - Forced/direct/initial scans audit all installed compacted runs immediately.
        // - Steady-state ticks audit (a) compacted runs whose own directory was
        //   added/removed or whose parent `review-runs` directory disappeared,
        //   plus (b) at most `TEST_RUN_COMPACTED_AUDIT_BATCH` (64) runs
        //   round-robin when the 60s periodic audit is due.
        let mut compacted_audit_keys = Vec::<String>::new();
        if forced_full_scan {
            compacted_audit_keys.extend(compacted_cache.audit_order.iter().cloned());
        } else {
            for parent_key in &removed_review_dir_keys {
                if let Some(children) = compacted_cache.by_parent.get(parent_key) {
                    compacted_audit_keys.extend(children.iter().cloned());
                }
            }
            for run_key in &changed_run_dir_keys {
                if compacted_cache.targets.contains_key(run_key) {
                    compacted_audit_keys.push(run_key.clone());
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
            if !compacted_cache.is_installed(target)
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

        let test_projection_hooks_armed = {
            #[cfg(test)]
            {
                TEST_RUN_PROJECTION_STARTED.with(|slot| slot.borrow().is_some())
                    || TEST_RUN_SUMMARY_STARTED.with(|slot| slot.borrow().is_some())
                    || TEST_RUN_PROJECTION_PREPARED.with(|slot| slot.borrow().is_some())
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        let eligible_for_fast_commit = !forced_full_scan
            && !scan_delta_changed
            && !reevaluate_cards
            && !last_scan_pending_card_work.is_due(now)
            && !test_projection_hooks_armed;
        let disk_dirty_winners = incremental.take_dirty_winners();
        let can_delta_project = !forced_full_scan
            && incremental_mode
            && !reevaluate_cards
            && !last_scan_pending_card_work.is_due(now)
            && !test_projection_hooks_armed
            && compacted_unavailable_updates.is_empty()
            && compacted_conflict_updates.is_empty();
        // Build only the dirty winners off-lock when a bounded set of disk runs
        // changed; otherwise fall back to collecting the full sorted winner list
        // off-lock whenever this scan already knows it cannot fast-commit.
        let mut pre_collected_delta: Option<(
            HashSet<String>,
            Vec<TestRunScanned>,
            TestRunProjectionScope,
        )> = None;
        let mut pre_collected_projection: Option<(Vec<TestRunScanned>, TestRunProjectionScope)> =
            None;
        if !eligible_for_fast_commit
            || !compacted_unavailable_updates.is_empty()
            || !compacted_conflict_updates.is_empty()
        {
            if can_delta_project
                && let Some(dirty_ids) = disk_dirty_winners.filter(|ids| !ids.is_empty())
            {
                let mut scanned: Vec<TestRunScanned> = dirty_ids
                    .iter()
                    .filter_map(|id| incremental.winner_for_run_id(id))
                    .collect();
                scanned.sort_by(|left, right| test_run_list_order(&left.disk, &right.disk));
                let scope = TestRunProjectionScope::new(&scanned);
                pre_collected_delta = Some((dirty_ids, scanned, scope));
            } else {
                let scanned = incremental.collect_scanned();
                let scope = TestRunProjectionScope::new(&scanned);
                pre_collected_projection = Some((scanned, scope));
            }
        }

        points.mark("projection_cut_requested");
        enum CutOutcome {
            FastCommitted(bool, Option<Arc<TestRunHistoryProjection>>),
            CollectOffLock(TestRunIncrementalScanState),
            CollectDeltaOffLock(TestRunIncrementalScanState, HashSet<String>),
            NeedsProjection {
                delta_run_ids: Option<HashSet<String>>,
                scanned: Vec<TestRunScanned>,
                projection_cut: TestRunProjectionCut,
                card_refs: BTreeMap<String, TestRunCardRef>,
                cold_card_run_ids: HashSet<String>,
                published_versions: HashMap<String, Option<String>>,
                published_card_entries: HashMap<String, TestRunEntry>,
                boot_evicted_passed_cards: HashMap<String, TestRunCardSnapshot>,
                compacted_dir_keys: HashSet<String>,
                prior_hydration_retries: HashMap<String, Option<chrono::DateTime<chrono::Utc>>>,
            },
        }
        let capture_projection_inputs =
            |inner: &StateInner,
             scanned: &[TestRunScanned],
             projection_scope: TestRunProjectionScope,
             delta_run_ids: Option<&HashSet<String>>| {
                let projection_cut = TestRunProjectionCut::capture(inner, projection_scope);
                let (card_refs, cold_card_run_ids, published_versions) =
                    if let Some(dirty_ids) = delta_run_ids {
                        let card_refs: BTreeMap<String, TestRunCardRef> = dirty_ids
                            .iter()
                            .filter_map(|id| {
                                inner
                                    .test_run_cards
                                    .get(id)
                                    .map(|card| (id.clone(), card.clone()))
                            })
                            .collect();
                        let cold_card_run_ids = test_run_cold_card_run_ids_for(inner, dirty_ids);
                        let published_versions: HashMap<String, Option<String>> = dirty_ids
                            .iter()
                            .filter_map(|id| {
                                inner.test_runs.entries.with_run_id(id).next().map(|entry| {
                                    (
                                        entry.summary.run_id.clone(),
                                        entry.summary.detail_version.clone(),
                                    )
                                })
                            })
                            .collect();
                        (card_refs, cold_card_run_ids, published_versions)
                    } else {
                        let card_refs = (*inner.test_run_cards).clone();
                        let cold_card_run_ids = test_run_cold_card_run_ids(inner);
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
                        (card_refs, cold_card_run_ids, published_versions)
                    };
                let published_card_entries: HashMap<String, TestRunEntry> = card_refs
                    .iter()
                    .filter(|(_, card)| card.terminal)
                    .filter_map(|(id, _)| {
                        inner
                            .test_runs
                            .entries
                            .with_run_id(id)
                            .next()
                            .map(|entry| (id.clone(), entry.clone()))
                    })
                    .collect();
                let boot_evicted_passed_cards =
                    if inner.test_runs.boot_evicted_passed_cards.is_empty() {
                        HashMap::new()
                    } else {
                        inner.test_runs.boot_evicted_passed_cards.clone()
                    };
                let compacted_dir_keys: HashSet<String> = scanned
                    .iter()
                    .filter_map(|run| {
                        let key = run.disk.run_dir_key();
                        inner
                            .test_runs
                            .compacted_targets_cache
                            .targets
                            .get(key)
                            .is_some_and(|target| {
                                inner.test_runs.compacted_targets_cache.is_installed(target)
                            })
                            .then(|| key.to_owned())
                    })
                    .collect();
                let prior_hydration_retries =
                    inner.test_runs.excerpt_hydration_retry_run_ids.clone();
                (
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                )
            };
        #[cfg(test)]
        thread_local! {
            static TEST_RUN_SCAN_HOLDS_STATE_LOCK: std::cell::Cell<bool> =
                const { std::cell::Cell::new(false) };
        }
        #[cfg(test)]
        struct ScanStateLockMarker;
        #[cfg(test)]
        impl ScanStateLockMarker {
            fn enter() -> Self {
                TEST_RUN_SCAN_HOLDS_STATE_LOCK.with(|held| held.set(true));
                Self
            }
        }
        #[cfg(test)]
        impl Drop for ScanStateLockMarker {
            fn drop(&mut self) {
                TEST_RUN_SCAN_HOLDS_STATE_LOCK.with(|held| held.set(false));
            }
        }
        let cut_outcome = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            #[cfg(test)]
            let _scan_lock_marker = ScanStateLockMarker::enter();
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
                            if target.run_id == id {
                                if let Some(flag) = unavailable_now {
                                    target.artifact_unavailable = flag;
                                }
                                if let Some(flag) = conflict_now {
                                    target.artifact_conflict = flag;
                                }
                            }
                        }
                    }
                    compact_metadata_changed = true;
                }
            }
            if compacted_cache.compacted_stamp.as_ref() == Some(&compacted_stamp_before_updates) {
                compacted_cache.compacted_stamp = Some(inner.test_run_compacted.stamp());
                compacted_cache.compacted_dirty = inner.test_run_compacted.dirty_epoch();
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
            inner.test_runs.tracked_dirs.inconclusive_admission_retries = inconclusive_retries;
            inner.test_runs.tracked_dirs.apply_scan(
                &current_common_dirs,
                repo_tracked_updates,
                pending_tracked_updates,
                !incremental_mode,
                recoverable_unknown_add,
                recoverable_unknown_remove,
            );
            let exhausted_worktree_roots = {
                let test_runs = &mut inner.test_runs;
                let dir_cache_ref = &test_runs.dir_cache;
                test_runs.tracked_dirs.reconcile_registered_dir_retries(
                    |dir| dir_cache_ref.is_known_review_dir(dir, &current_common_dirs),
                    &visited_review_dirs_all,
                    &failed_review_dirs_all,
                    &failed_worktree_roots,
                )
            };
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
            {
                let mut hot_session_cache =
                    std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
                hot_session_cache.refresh_if_needed(&inner, wall_clock());
                inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
            }
            let state_delta = inner
                .test_runs
                .last_commit_stamps
                .as_ref()
                .map(|saved| saved.classify_state_delta(&inner));
            let delta_entries_eligible = can_delta_project
                && !compact_metadata_changed
                && inner.test_runs.entries.has_unique_run_ids();
            if eligible_for_fast_commit
                && !compact_metadata_changed
                && let Some(TestRunCommitDelta::Unchanged { check_transport }) = state_delta
            {
                inner.test_runs.incremental_scan = incremental;
                #[cfg(test)]
                TEST_RUN_PROJECTION_SKIPPED_FAST.with(|count| count.set(count.get() + 1));
                work.indexed_before = inner.test_runs.entries.len();
                work.sessions = inner.sessions.len();
                work.registrations = inner.test_run_registrations.len();
                work.observations = inner.test_run_observations.len();
                work.compacted = inner.test_run_compacted.len();
                let transport_revision = inner.revision;
                let mut compacted_or_retained = check_transport;
                let entries_stamp_before_tail = inner.test_runs.entries.stamp();
                let cards_stamp_before_tail = inner.test_run_cards.stamp();
                let registrations_stamp_before_tail = inner.test_run_registrations.stamp();
                let observations_stamp_before_tail = inner.test_run_observations.stamp();
                let mut retained_projects = HashSet::new();
                self.retain_test_command_artifact_terminals_for_projects_locked(
                    &mut inner,
                    &mut retained_projects,
                );
                work.persistence.unobserved_helpers += 1;
                inner.test_run_scan_generation += 1;
                if inner.test_runs.compaction_examined_revision.is_none() {
                    inner.test_runs.pending_compaction_projects.clear();
                    let compaction = self.compact_test_runs_traced_locked(&mut inner);
                    work.compaction_population = compaction.population;
                    work.compaction_eligible = compaction.eligible;
                    work.persistence.merge(compaction.persistence);
                    compacted_or_retained = true;
                } else {
                    retained_projects.extend(inner.test_runs.pending_compaction_projects.drain());
                    if !retained_projects.is_empty() {
                        let compaction = self.compact_test_runs_for_projects_traced_locked(
                            &mut inner,
                            Some(&retained_projects),
                        );
                        work.compaction_population = compaction.population;
                        work.compaction_eligible = compaction.eligible;
                        work.persistence.merge(compaction.persistence);
                        compacted_or_retained = true;
                    }
                }
                {
                    let mut hot_session_cache =
                        std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
                    hot_session_cache.refresh_if_needed(&inner, wall_clock());
                    inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
                }
                if inner.test_runs.entries.stamp() != entries_stamp_before_tail
                    || inner.test_run_cards.stamp() != cards_stamp_before_tail
                    || inner.test_run_registrations.stamp() != registrations_stamp_before_tail
                    || inner.test_run_observations.stamp() != observations_stamp_before_tail
                {
                    compacted_or_retained = true;
                }
                let transport_version_current = !compacted_or_retained
                    && inner.revision == transport_revision
                    && inner
                        .state_projection_cache
                        .lock()
                        .expect("projection cache mutex poisoned")
                        .test_runs
                        .as_ref()
                        .is_some_and(|saved| {
                            saved.version
                                == inner.test_runs.transport_version.load(Ordering::Relaxed)
                        });
                let mut fast_projection = None;
                if !transport_version_current {
                    let projection = self.test_run_history_projection_locked(&inner);
                    if projection.version
                        != inner.test_runs.transport_version.load(Ordering::Relaxed)
                    {
                        let can_publish = inner.revision != transport_revision || {
                            work.persistence.unobserved_helpers += 1;
                            self.commit_delta_locked(&mut inner).is_ok()
                        };
                        if can_publish {
                            inner
                                .test_runs
                                .transport_version
                                .store(projection.version, Ordering::Relaxed);
                            self.publish_state_locked(&inner);
                        }
                    }
                    fast_projection = Some(projection);
                }
                if let Some(mut saved_stamps) = inner.test_runs.last_commit_stamps.take() {
                    saved_stamps.refresh_stamps_preserving_sets(&inner);
                    inner.test_runs.last_commit_stamps = Some(saved_stamps);
                }
                CutOutcome::FastCommitted(inner.test_runs.any_running(), fast_projection)
            } else if eligible_for_fast_commit
                && delta_entries_eligible
                && matches!(
                    &state_delta,
                    Some(TestRunCommitDelta::DirtyRuns(state_dirty)) if state_dirty.len() <= 64
                )
            {
                let Some(TestRunCommitDelta::DirtyRuns(state_dirty)) = state_delta else {
                    unreachable!();
                };
                CutOutcome::CollectDeltaOffLock(incremental, state_dirty)
            } else if let Some((disk_dirty, scanned, projection_scope)) = pre_collected_delta {
                if delta_entries_eligible {
                    match state_delta {
                        Some(TestRunCommitDelta::Unchanged { .. }) => {
                            inner.test_runs.incremental_scan = incremental;
                            let (
                                projection_cut,
                                card_refs,
                                cold_card_run_ids,
                                published_versions,
                                published_card_entries,
                                boot_evicted_passed_cards,
                                compacted_dir_keys,
                                prior_hydration_retries,
                            ) = capture_projection_inputs(
                                &inner,
                                &scanned,
                                projection_scope,
                                Some(&disk_dirty),
                            );
                            CutOutcome::NeedsProjection {
                                delta_run_ids: Some(disk_dirty),
                                scanned,
                                projection_cut,
                                card_refs,
                                cold_card_run_ids,
                                published_versions,
                                published_card_entries,
                                boot_evicted_passed_cards,
                                compacted_dir_keys,
                                prior_hydration_retries,
                            }
                        }
                        Some(TestRunCommitDelta::DirtyRuns(mut merged))
                            if merged.len() + disk_dirty.len() <= 64 =>
                        {
                            merged.extend(disk_dirty);
                            CutOutcome::CollectDeltaOffLock(incremental, merged)
                        }
                        _ => CutOutcome::CollectOffLock(incremental),
                    }
                } else {
                    CutOutcome::CollectOffLock(incremental)
                }
            } else if let Some((scanned, projection_scope)) = pre_collected_projection {
                inner.test_runs.incremental_scan = incremental;
                let (
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                ) = capture_projection_inputs(&inner, &scanned, projection_scope, None);
                CutOutcome::NeedsProjection {
                    delta_run_ids: None,
                    scanned,
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                }
            } else {
                // State-only invalidation (e.g. non-exact delegations/session
                // metadata changed with unchanged disk): release `StateInner`
                // before sorting winners and building `TestRunProjectionScope`.
                CutOutcome::CollectOffLock(incremental)
            }
        };
        let (
            mut delta_run_ids,
            scanned,
            projection_cut,
            card_refs,
            cold_card_run_ids,
            published_versions,
            published_card_entries,
            boot_evicted_passed_cards,
            compacted_dir_keys,
            prior_hydration_retries,
        ) = match cut_outcome {
            CutOutcome::FastCommitted(running, projection) => {
                if let Some(projection) = projection {
                    projection.drain_retired_off_lock();
                }
                points.mark("commit_released");
                work.published_events = published_events.get();
                trace.flush(&mut points, Some(&work));
                return running;
            }
            CutOutcome::CollectDeltaOffLock(incremental, dirty_ids) => {
                #[cfg(test)]
                {
                    debug_assert!(
                        !TEST_RUN_SCAN_HOLDS_STATE_LOCK.with(std::cell::Cell::get),
                        "CollectDeltaOffLock must run after releasing this scan's StateInner guard"
                    );
                }
                let mut scanned: Vec<TestRunScanned> = dirty_ids
                    .iter()
                    .filter_map(|id| incremental.winner_for_run_id(id))
                    .collect();
                scanned.sort_by(|left, right| test_run_list_order(&left.disk, &right.disk));
                let projection_scope = TestRunProjectionScope::new(&scanned);
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                inner.test_runs.incremental_scan = incremental;
                {
                    let mut hot_session_cache =
                        std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
                    hot_session_cache.refresh_if_needed(&inner, wall_clock());
                    inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
                }
                let (
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                ) = capture_projection_inputs(&inner, &scanned, projection_scope, Some(&dirty_ids));
                (
                    Some(dirty_ids),
                    scanned,
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                )
            }
            CutOutcome::CollectOffLock(incremental) => {
                #[cfg(test)]
                {
                    debug_assert!(
                        !TEST_RUN_SCAN_HOLDS_STATE_LOCK.with(std::cell::Cell::get),
                        "CollectOffLock must run after releasing this scan's StateInner guard"
                    );
                    TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|count| count.set(count.get() + 1));
                }
                let scanned = incremental.collect_scanned();
                let projection_scope = TestRunProjectionScope::new(&scanned);
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                inner.test_runs.incremental_scan = incremental;
                {
                    let mut hot_session_cache =
                        std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
                    hot_session_cache.refresh_if_needed(&inner, wall_clock());
                    inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
                }
                let (
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                ) = capture_projection_inputs(&inner, &scanned, projection_scope, None);
                (
                    None,
                    scanned,
                    projection_cut,
                    card_refs,
                    cold_card_run_ids,
                    published_versions,
                    published_card_entries,
                    boot_evicted_passed_cards,
                    compacted_dir_keys,
                    prior_hydration_retries,
                )
            }
            CutOutcome::NeedsProjection {
                delta_run_ids,
                scanned,
                projection_cut,
                card_refs,
                cold_card_run_ids,
                published_versions,
                published_card_entries,
                boot_evicted_passed_cards,
                compacted_dir_keys,
                prior_hydration_retries,
            } => (
                delta_run_ids,
                scanned,
                projection_cut,
                card_refs,
                cold_card_run_ids,
                published_versions,
                published_card_entries,
                boot_evicted_passed_cards,
                compacted_dir_keys,
                prior_hydration_retries,
            ),
        };
        work.scanned = scanned.len();
        points.mark("projection_cut_taken");
        let prepared = test_run_project_entries(&projection_cut, &scanned);
        let TestRunCardHydrationResult {
            pins: hydrated_excerpt_pins,
            cold_card_run_ids,
            hydration_retry_run_ids,
            new_beyond_tail,
        } = self.pin_and_hydrate_test_run_card_owners(
            &prepared,
            &card_refs,
            cold_card_run_ids,
            &published_versions,
            &published_card_entries,
            &boot_evicted_passed_cards,
            &compacted_dir_keys,
            &prior_hydration_retries,
            wall_clock(),
        );
        // Failure excerpts, read without the lock: only for a failed run whose
        // resident card was built from other results, or an uncarded one with
        // an owner whose results this index has not published yet (or every
        // uncarded one with an owner, on the scan that re-evaluates them).
        // Cold cards are skipped here and woken when `message_start_index`
        // changes on transcript reload.
        let failures: HashMap<String, TestRunCardFailureRead> = scanned
            .iter()
            .filter_map(|run| {
                if compacted_dir_keys.contains(run.disk.run_dir_key())
                    || cold_card_run_ids.contains(&run.disk.run_id)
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
        points.mark("projection_ready");
        trace.flush(&mut points, Some(&work));
        #[cfg(test)]
        if let Some(ready) = TEST_RUN_PROJECTION_PREPARED.with(|slot| slot.borrow_mut().take()) {
            ready();
        }
        #[cfg(test)]
        if let Some(ready) =
            TEST_RUN_DELTA_PROJECTION_PREPARED.with(|slot| slot.borrow_mut().take())
        {
            ready();
        }
        points.mark("commit_requested");
        let (running, tail_projection) = {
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
            {
                let mut hot_session_cache =
                    std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
                hot_session_cache.refresh_if_needed(&inner, wall_clock());
                inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
            }
            let matches = projection_cut.matches(&inner);
            points.mark("validation_done");
            let mut entries = if matches {
                points.mark("projection_cut_reused");
                prepared
            } else {
                points.mark("projection_cut_changed");
                #[cfg(test)]
                TEST_RUN_PROJECTION_FALLBACKS.with(|count| count.set(count.get() + 1));
                if delta_run_ids.is_some() {
                    let live_cut = TestRunProjectionCut::capture(
                        &inner,
                        TestRunProjectionScope::new(&scanned),
                    );
                    test_run_project_entries(&live_cut, &scanned)
                } else {
                    test_run_project_entries(&inner, &scanned)
                }
            };
            // Re-classify live state against the previous clean commit baseline
            // so concurrent mutations outside `delta_run_ids` (e.g. another run's
            // registration completing while this delta scan ran off-lock) are never
            // silently absorbed into `last_commit_stamps`.
            let mut delta_baseline_covered = true;
            let mut extra_all_refs_exact_ids = true;
            let mut extra_references: Vec<String> = Vec::new();
            if let Some(selected_ids) = delta_run_ids.as_mut() {
                match inner
                    .test_runs
                    .last_commit_stamps
                    .as_ref()
                    .map(|saved| saved.classify_state_delta(&inner))
                {
                    Some(TestRunCommitDelta::Unchanged { .. }) => {}
                    Some(TestRunCommitDelta::DirtyRuns(live_dirty)) => {
                        let extra_ids: Vec<String> = live_dirty
                            .into_iter()
                            .filter(|id| !selected_ids.contains(id))
                            .collect();
                        if !extra_ids.is_empty() {
                            let mut extra_scanned = Vec::new();
                            for id in &extra_ids {
                                if let Some(winner) =
                                    inner.test_runs.incremental_scan.winner_for_run_id(id)
                                {
                                    extra_scanned.push(winner);
                                    selected_ids.insert(id.clone());
                                } else {
                                    delta_baseline_covered = false;
                                }
                            }
                            if !extra_scanned.is_empty() {
                                extra_scanned.sort_by(|left, right| {
                                    test_run_list_order(&left.disk, &right.disk)
                                });
                                let extra_scope = TestRunProjectionScope::new(&extra_scanned);
                                let extra_cut = TestRunProjectionCut::capture(&inner, extra_scope);
                                extra_all_refs_exact_ids = extra_cut.all_refs_exact_ids();
                                extra_references.extend(extra_cut.scope.references.iter().cloned());
                                entries
                                    .extend(test_run_project_entries(&extra_cut, &extra_scanned));
                                entries.sort_by(|left, right| {
                                    test_run_list_order(&left.disk, &right.disk)
                                });
                            }
                        }
                    }
                    Some(TestRunCommitDelta::FullFallback) | None => {
                        delta_baseline_covered = false;
                    }
                }
            }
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
                    let durable_stamp_before = inner.test_runs.compactions_durable.stamp();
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
                    // compacted-run set; advance the cache stamps and dirty
                    // epochs so steady active ticks do not re-inspect it.
                    if !retained_is_compacted && !was_cached_compacted {
                        let stamp_after = inner.test_run_compacted.stamp();
                        let dirty_after = inner.test_run_compacted.dirty_epoch();
                        let durable_stamp_after = inner.test_runs.compactions_durable.stamp();
                        let durable_dirty_after = inner.test_runs.compactions_durable.dirty_epoch();
                        inner
                            .test_runs
                            .compacted_targets_cache
                            .note_uncompacted_live_insert(
                                &stamp_before,
                                stamp_after,
                                dirty_after,
                                &durable_stamp_before,
                                durable_stamp_after,
                                durable_dirty_after,
                            );
                    }
                    work.persistence.observe_compaction(&result);
                }
            }
            points.mark("unresolved_retained");
            let before: HashMap<String, TestRunEntry> = if let Some(dirty_ids) = &delta_run_ids {
                dirty_ids
                    .iter()
                    .filter_map(|id| {
                        inner
                            .test_runs
                            .entries
                            .with_run_id(id)
                            .next()
                            .map(|entry| (id.clone(), entry.clone()))
                    })
                    .collect()
            } else {
                inner
                    .test_runs
                    .entries
                    .iter()
                    .map(|entry| (entry.summary.run_id.clone(), entry.clone()))
                    .collect()
            };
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
            let mut restored_ids: BTreeSet<&str> = before
                .values()
                .flat_map(|entry| &entry.summary.registration.superseded_run_ids)
                .map(String::as_str)
                .filter(|id| !merged.contains(id))
                .collect();
            if let Some(dirty_ids) = &delta_run_ids
                && !restored_ids.is_empty()
            {
                restored_ids.retain(|id| {
                    let Some(artifact) = inner
                        .test_run_observations
                        .get(*id)
                        .and_then(|row| row.artifact.as_ref())
                    else {
                        return true;
                    };
                    !inner
                        .test_runs
                        .entries
                        .with_run_id(&artifact.run_id)
                        .any(|entry| {
                            #[cfg(test)]
                            TEST_RUN_ALIAS_RESTORE_ENTRY_VISITS
                                .with(|count| count.set(count.get() + 1));
                            !dirty_ids.contains(&entry.summary.run_id)
                                && entry
                                    .summary
                                    .registration
                                    .superseded_run_ids
                                    .iter()
                                    .any(|sup| sup == *id)
                        })
                });
            }
            let restored: Vec<TestRunSummary> = restored_ids
                .into_iter()
                .filter_map(|id| inner.test_run_observations.get(id))
                .map(|row| test_run_observation_summary(&inner, row))
                .collect();
            let mut compaction_affected_projects = HashSet::<Option<String>>::new();
            for run in changed.iter().chain(restored.iter()) {
                if matches!(run.state, TestRunState::Passed | TestRunState::Failed)
                    && run.ended_at.is_some()
                {
                    compaction_affected_projects.insert(run.project_id.clone());
                }
            }
            work.removed = removed.len();
            work.changed = changed.len();
            work.restored = restored.len();
            points.mark("diff_alias_done");
            let mut removed = removed;
            removed.sort();
            let removed_for_install = removed.clone();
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
                            Some(run) => {
                                if matches!(run.state, TestRunState::Passed | TestRunState::Failed)
                                    && run.ended_at.is_some()
                                {
                                    compaction_affected_projects.insert(run.project_id.clone());
                                }
                                DeltaEvent::TestRunChanged { revision, run }
                            }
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
            let settled_removed: Vec<String> = if failed {
                let unsent_set: HashSet<&str> = unsent_removed.iter().map(String::as_str).collect();
                removed_for_install
                    .into_iter()
                    .filter(|id| !unsent_set.contains(id.as_str()))
                    .collect()
            } else {
                removed_for_install
            };
            let mut entries_replaced_all = false;
            if delta_run_ids.is_some() {
                inner
                    .test_runs
                    .entries
                    .apply_delta_entries(entries.clone(), &settled_removed);
            } else {
                let entries_unchanged =
                    inner.test_runs.entries.len() == entries.len()
                        && inner.test_runs.entries.iter().zip(entries.iter()).all(
                            |(old, current)| {
                                old.summary == current.summary
                                    && old.discovered_project_id == current.discovered_project_id
                                    && Arc::ptr_eq(&old.disk, &current.disk)
                            },
                        );
                if !entries_unchanged {
                    inner.test_runs.entries.replace_all(entries.clone());
                    entries_replaced_all = true;
                }
            }
            points.mark("index_installed");
            self.retain_test_command_artifact_terminals_for_projects_locked(
                &mut inner,
                &mut compaction_affected_projects,
            );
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
            points.mark("transport_published");
            // The cut precedes these body deltas in the existing broadcaster
            // mailbox. Their revisions therefore remain directly admissible.
            work.cards = inner.test_run_cards.len();
            let card_now = wall_clock();
            let card_persistence = if let Some(dirty_ids) = &delta_run_ids {
                self.sync_test_run_cards_delta_at_locked(
                    &mut inner,
                    dirty_ids,
                    &settled_removed,
                    &published_changed,
                    &failures,
                    card_now,
                    &mut compaction_affected_projects,
                    publish,
                )
            } else {
                self.sync_test_run_cards_full_traced_at_locked(
                    &mut inner,
                    &entries,
                    &published_changed,
                    &failures,
                    card_now,
                    None,
                    publish,
                )
            };
            work.persistence.merge(card_persistence);
            points.mark("cards_done");
            for (run_id, session_id, message_id, total_count) in new_beyond_tail {
                inner
                    .test_runs
                    .cold_card_beyond_tail
                    .insert(run_id, (session_id, message_id, total_count));
            }
            if delta_run_ids.is_none()
                && !inner.test_runs.cold_card_beyond_tail.is_empty()
                && inner.test_runs.card_index_cards_stamp != Some(inner.test_run_cards.stamp())
            {
                let inner_ref = &mut *inner;
                inner_ref
                    .test_runs
                    .cold_card_beyond_tail
                    .retain(|run_id, _| inner_ref.test_run_cards.contains_key(run_id));
            }
            // Preserve per-run pending hydration holds through compaction
            // selection and requeue affected projects once a retry clears.
            let cleared_retry_ids: Vec<String> = if let Some(dirty_ids) = &delta_run_ids {
                let mut cleared = Vec::new();
                for id in dirty_ids.iter().chain(settled_removed.iter()) {
                    if !hydration_retry_run_ids.contains_key(id)
                        && inner
                            .test_runs
                            .excerpt_hydration_retry_run_ids
                            .remove(id)
                            .is_some()
                    {
                        cleared.push(id.clone());
                    }
                }
                for (id, due_at) in hydration_retry_run_ids {
                    inner
                        .test_runs
                        .excerpt_hydration_retry_run_ids
                        .insert(id, due_at);
                }
                cleared
            } else {
                let previous = std::mem::replace(
                    &mut inner.test_runs.excerpt_hydration_retry_run_ids,
                    hydration_retry_run_ids,
                );
                previous
                    .into_keys()
                    .filter(|id| {
                        !inner
                            .test_runs
                            .excerpt_hydration_retry_run_ids
                            .contains_key(id)
                    })
                    .collect()
            };
            for run_id in cleared_retry_ids {
                for entry in inner.test_runs.entries.with_run_id(&run_id) {
                    compaction_affected_projects.insert(entry.summary.project_id.clone());
                }
            }
            // Select only when a writer cleared the examined revision after
            // changing a selection input or when this pass produced a terminal
            // run delta (`Passed`/`Failed` with `ended_at`). Non-terminal
            // stage updates (`Running`/`Unknown`) and removals cannot make any
            // run newly compaction-eligible.
            if inner.test_runs.compaction_examined_revision.is_none() {
                inner.test_runs.pending_compaction_projects.clear();
                let compaction = self.compact_test_runs_traced_locked(&mut inner);
                work.compaction_population = compaction.population;
                work.compaction_eligible = compaction.eligible;
                work.persistence.merge(compaction.persistence);
            } else {
                compaction_affected_projects
                    .extend(inner.test_runs.pending_compaction_projects.drain());
                if !compaction_affected_projects.is_empty() {
                    let compaction = self.compact_test_runs_for_projects_traced_locked(
                        &mut inner,
                        Some(&compaction_affected_projects),
                    );
                    work.compaction_population = compaction.population;
                    work.compaction_eligible = compaction.eligible;
                    work.persistence.merge(compaction.persistence);
                }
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
            if !failed {
                if delta_run_ids.is_none() {
                    inner.test_runs.boot_evicted_passed_cards.clear();
                }
                let tail_now = wall_clock();
                {
                    let mut hot_session_cache =
                        std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
                    hot_session_cache.refresh_if_needed(&inner, tail_now);
                    inner.test_runs.hot_session_workdirs_cache = hot_session_cache;
                }
                if entries_replaced_all && inner.test_runs.compacted_targets_cache.is_valid(&inner)
                {
                    let mut compacted_cache =
                        std::mem::take(&mut inner.test_runs.compacted_targets_cache);
                    compacted_cache.refresh_uninstalled_if_needed(&inner);
                    inner.test_runs.compacted_targets_cache = compacted_cache;
                }
                let mut pending_card_work =
                    test_run_cards_pending_work(&inner, &failures, tail_now);
                for due_at in inner.test_runs.excerpt_hydration_retry_run_ids.values() {
                    match due_at {
                        None => pending_card_work.immediate = true,
                        Some(due_at) => {
                            pending_card_work.earliest_cleanup_at = Some(
                                pending_card_work
                                    .earliest_cleanup_at
                                    .map_or(*due_at, |earliest| earliest.min(*due_at)),
                            );
                        }
                    }
                }
                inner.test_runs.last_scan_pending_card_work = pending_card_work;
                if delta_run_ids.is_some() {
                    if matches
                        && delta_baseline_covered
                        && let Some(mut saved_stamps) = inner.test_runs.last_commit_stamps.take()
                    {
                        saved_stamps.all_refs_exact_ids &=
                            projection_cut.all_refs_exact_ids() && extra_all_refs_exact_ids;
                        saved_stamps
                            .referenced_session_ids
                            .extend(projection_cut.scope.references.iter().cloned());
                        saved_stamps.referenced_session_ids.extend(extra_references);
                        saved_stamps.refresh_stamps_preserving_sets(&inner);
                        inner.test_runs.last_commit_stamps = Some(saved_stamps);
                    } else {
                        inner.test_runs.last_commit_stamps = None;
                    }
                } else if matches {
                    inner.test_runs.last_commit_stamps = Some(TestRunCommitCutStamps::capture(
                        &inner,
                        projection_cut.all_refs_exact_ids(),
                        projection_cut.scope.references.clone(),
                    ));
                } else {
                    inner.test_runs.last_commit_stamps = None;
                }
            } else {
                inner.test_runs.last_commit_stamps = None;
            }
            let running = inner.test_runs.any_running();
            points.mark("tail_done");
            (running, projection)
        };
        drop(hydrated_excerpt_pins);
        tail_projection.drain_retired_off_lock();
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
        let unknown_budget = {
            #[cfg(test)]
            {
                TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE
                    .with(std::cell::Cell::get)
                    .unwrap_or(TEST_RUN_UNKNOWN_PROBE_BUDGET)
            }
            #[cfg(not(test))]
            {
                TEST_RUN_UNKNOWN_PROBE_BUDGET
            }
        };
        let (has_dirty, probe_batch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            (
                inner.test_runs.tracked_dirs.has_dirty_probe_dirs(),
                inner
                    .test_runs
                    .tracked_dirs
                    .next_idle_probe_batch(TEST_RUN_IDLE_PROBE_COLD_BUDGET, unknown_budget),
            )
        };
        let changed_dirs: Vec<PathBuf> = probe_batch
            .into_iter()
            .filter_map(|(dir, stamp, is_run_dir)| {
                let changed = if is_run_dir {
                    match test_run_check_dir_admission(&dir) {
                        TestRunDirAdmission::Admitted => test_run_dir_stamp(&dir) != stamp,
                        TestRunDirAdmission::Rejected | TestRunDirAdmission::Inconclusive => true,
                    }
                } else {
                    test_run_dir_stamp(&dir) != stamp
                };
                changed.then_some(dir)
            })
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
