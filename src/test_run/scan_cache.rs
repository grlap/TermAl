// Incremental scan caches for `termal-test-runs`:
// - `TestRunHotSessionWorkdirsCache`: O(1) steady-state and O(mutated)
//   streaming-safe cache of live session workdirs, exact session-ID lookup,
//   carried-check indices, and a narrow `relevant_session_generation` counter
//   that ignores unrelated transcript streaming (`append_text_delta`).
// - `TestRunIncrementalScanState`: incremental settled/active run map with
//   canonical `(common_key, run_dir)` duplicate `run_id` precedence and an
//   O(log N + budget) `BTreeSet` path-cursor rotating revalidation selector.
// - `TestRunCommitCutStamps`: exact `StateInner` stamps enabling zero-projection
//   fast commits when neither disk state nor test-run-relevant state changed.
// - `TestRunCompactedTargetsCache`: stamp-validated index of durable compacted
//   targets and uninstalled compacted directories.

use crate::engram::turn_checks::{
    ENGRAM_CARRIED_CHECK_TTL_SECONDS, engram_carried_check_polls, engram_carried_check_retires,
    engram_parse_time,
};
use crate::message_sequence::SequenceStamp;
use crate::paths::normalize_user_facing_path;
use crate::persist::PersistMetadataStamp;
use crate::state::{SessionRecord, StateInner};
use crate::test_run::{
    TestRunFileStamp, TestRunScanned, test_run_display_path, test_run_list_order, test_run_path_key,
};
use crate::wire::SessionStatus;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

/// Maximum compacted runs audited per steady-state background compacted-audit
/// tick so filesystem metadata ops stay O(1) bounded regardless of total
/// historical compacted-run count.
pub(crate) const TEST_RUN_COMPACTED_AUDIT_BATCH: usize = 64;
/// Maximum settled uncompacted runs re-statted per steady-state periodic sweep
/// tick when their parent `review-runs` directory's modification time did not
/// change, so file-stat I/O stays O(1) bounded while still detecting in-place
/// edits or deletions under unchanged parents.
pub(crate) const TEST_RUN_TERMINAL_REVALIDATION_BATCH: usize = 32;
/// Maximum cold historical worktree `review-runs` directories probed per idle
/// `test_run_tracked_dirs_changed` tick (in addition to every repo's
/// `.git/worktrees`, main `review-runs`, hot/session worktrees, and pending
/// `test-*` run directories).
pub(crate) const TEST_RUN_IDLE_PROBE_COLD_BUDGET: usize = 16;
/// Maximum immediate retries (active or idle ticks) for a newly registered
/// `review-runs` directory after a transient `read_dir` failure before falling
/// back to periodic backstop sweeps.
pub(crate) const TEST_RUN_REGISTERED_DIR_RETRY_LIMIT: u8 = 4;
/// Maximum settled confirmed-`Unknown` run directories probed per active or
/// idle tick for change-triggered CLI recovery (`recover`) so steady-state
/// metadata and lock work stays O(1) bounded regardless of abandoned history.
pub(crate) const TEST_RUN_UNKNOWN_PROBE_BUDGET: usize = 4;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RUN_LOCK_COMPACTED_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_LOCK_TRACKED_OPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_REGISTRATION_DISCOVERY_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_SESSION_WORKDIRS_SCANNED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_WORKDIR_DOT_GIT_STATS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_SCANNED_EVALUATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_PROJECTION_SKIPPED_FAST: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_REVALIDATION_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_COLLECT_SCANNED_OFF_LOCK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

type CarriedProjectionKey = (Option<PathBuf>, Option<String>, bool, bool);

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedSessionTestRunMeta {
    id: String,
    name: String,
    hidden: bool,
    message_start_index: usize,
    transcript_replacement_generation: u64,
    carried: Vec<CarriedProjectionKey>,
}

fn extract_session_test_run_meta(record: &SessionRecord) -> CachedSessionTestRunMeta {
    let carried = record
        .engram
        .carried_checks
        .iter()
        .map(|check| {
            (
                check.run_directory.clone(),
                check.terminal_digest.clone(),
                check.terminal_conflict,
                check.ambiguous,
            )
        })
        .collect();
    CachedSessionTestRunMeta {
        id: record.session.id.clone(),
        name: record.session.name.clone(),
        hidden: record.hidden,
        message_start_index: record.message_start_index,
        transcript_replacement_generation: record.body_sequence.replacement_generation,
        carried,
    }
}

fn extract_session_hot_workdirs(
    record: &SessionRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    if !record.is_local_session() {
        return Vec::new();
    }
    let is_live_status = matches!(
        record.session.status,
        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
    );
    let has_active_turn_checks = !record.engram.active_turn_checks.is_empty();
    let mut dirs = Vec::new();
    let mut has_polling_carried = false;
    for carried in &record.engram.carried_checks {
        if engram_carried_check_polls(carried, now) {
            has_polling_carried = true;
            let root = carried.check.target.root.to_string_lossy().into_owned();
            if !root.trim().is_empty() && !dirs.contains(&root) {
                dirs.push(root);
            }
        }
    }
    if is_live_status || has_active_turn_checks || has_polling_carried {
        if !record.session.workdir.trim().is_empty() && !dirs.contains(&record.session.workdir) {
            dirs.push(record.session.workdir.clone());
        }
        if let Some(source) = record.engram.observed_source_root() {
            if !source.root.trim().is_empty() && !dirs.contains(&source.root) {
                dirs.push(source.root.clone());
            }
        }
    }
    dirs
}

fn extract_session_carried_actionability(
    record: &SessionRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> (bool, bool, Option<chrono::DateTime<chrono::Utc>>) {
    let mut immediate_retire = false;
    let mut polls = false;
    let mut next_expiry: Option<chrono::DateTime<chrono::Utc>> = None;
    for carried in &record.engram.carried_checks {
        if carried.ends_by_report {
            continue;
        }
        if engram_carried_check_retires(carried, now) {
            immediate_retire = true;
            continue;
        }
        if engram_carried_check_polls(carried, now) {
            polls = true;
        }
        if let Some(launched) = engram_parse_time(&carried.check.started_at) {
            // `engram_carried_check_expired` checks `(now - launched).num_seconds() > TTL`,
            // so expiry crosses strictly at `launched + TTL + 1s`.
            let expiry =
                launched + chrono::TimeDelta::seconds(ENGRAM_CARRIED_CHECK_TTL_SECONDS + 1);
            next_expiry = Some(match next_expiry {
                Some(current) => current.min(expiry),
                None => expiry,
            });
        }
    }
    (immediate_retire, polls, next_expiry)
}

/// Cached live session workdirs, O(1) session-ID lookup, carried-check
/// indices (separating actionable poll and due-retirement sessions from
/// passive `ends_by_report` or unexpired fenced history), and narrow
/// `relevant_session_generation` updated in O(mutated) via
/// `SharedSequence::dirty_indices_since`. Unrelated transcript streaming
/// (`append_text_delta`) visits only the mutated session and does not bump
/// `relevant_session_generation` or rescan historical sessions.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunHotSessionWorkdirsCache {
    pub(crate) sessions_stamp: Option<SequenceStamp>,
    pub(crate) relevant_session_generation: u64,
    pub(crate) workdirs: Vec<String>,
    pub(crate) id_to_index: HashMap<String, usize>,
    per_session_meta: Vec<CachedSessionTestRunMeta>,
    hot_by_index: HashMap<usize, Vec<String>>,
    pub(crate) sessions_with_carried_checks: HashSet<usize>,
    pub(crate) polling_carried_sessions: BTreeSet<usize>,
    pub(crate) immediate_retire_carried_sessions: BTreeSet<usize>,
    carried_retire_deadlines: BTreeSet<(chrono::DateTime<chrono::Utc>, usize)>,
    carried_retire_deadline_by_session: HashMap<usize, chrono::DateTime<chrono::Utc>>,
    last_actionability_now: Option<chrono::DateTime<chrono::Utc>>,
}

impl TestRunHotSessionWorkdirsCache {
    pub(crate) fn is_fresh_for(&self, live_stamp: &SequenceStamp) -> bool {
        self.sessions_stamp.as_ref() == Some(live_stamp)
    }

    pub(crate) fn exact_session_index(&self, inner: &StateInner, id: &str) -> Option<usize> {
        let idx = *self.id_to_index.get(id)?;
        inner
            .sessions
            .get(idx)
            .is_some_and(|record| record.session.id == id)
            .then_some(idx)
    }

    fn set_session_carried_actionability(
        &mut self,
        idx: usize,
        record: &SessionRecord,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let (immediate_retire, polls, next_expiry) =
            extract_session_carried_actionability(record, now);
        if immediate_retire {
            self.immediate_retire_carried_sessions.insert(idx);
        } else {
            self.immediate_retire_carried_sessions.remove(&idx);
        }
        if polls {
            self.polling_carried_sessions.insert(idx);
        } else {
            self.polling_carried_sessions.remove(&idx);
        }
        if let Some(old_expiry) = self.carried_retire_deadline_by_session.remove(&idx) {
            self.carried_retire_deadlines.remove(&(old_expiry, idx));
        }
        if let Some(expiry) = next_expiry {
            self.carried_retire_deadline_by_session.insert(idx, expiry);
            self.carried_retire_deadlines.insert((expiry, idx));
        }
    }

    fn rebuild_workdirs_from_hot(&mut self) {
        self.workdirs.clear();
        let mut seen = HashSet::<String>::new();
        for dirs in self.hot_by_index.values() {
            for dir in dirs {
                if seen.insert(dir.clone()) {
                    self.workdirs.push(dir.clone());
                }
            }
        }
    }

    fn update_single_session(
        &mut self,
        idx: usize,
        record: &SessionRecord,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let new_meta = extract_session_test_run_meta(record);
        if self.per_session_meta[idx] != new_meta {
            if self.per_session_meta[idx].id != new_meta.id {
                let old_id = &self.per_session_meta[idx].id;
                if self.id_to_index.get(old_id) == Some(&idx) {
                    self.id_to_index.remove(old_id);
                }
                self.id_to_index.entry(new_meta.id.clone()).or_insert(idx);
            }
            if new_meta.carried.is_empty() {
                self.sessions_with_carried_checks.remove(&idx);
            } else {
                self.sessions_with_carried_checks.insert(idx);
            }
            self.per_session_meta[idx] = new_meta;
            self.relevant_session_generation = self.relevant_session_generation.wrapping_add(1);
        }
        self.set_session_carried_actionability(idx, record, now);
        let new_hot_dirs = extract_session_hot_workdirs(record, now);
        if new_hot_dirs.is_empty() {
            self.hot_by_index.remove(&idx).is_some()
        } else if self.hot_by_index.get(&idx) == Some(&new_hot_dirs) {
            false
        } else {
            self.hot_by_index.insert(idx, new_hot_dirs);
            true
        }
    }

    fn rebuild_all(&mut self, inner: &StateInner, now: chrono::DateTime<chrono::Utc>) {
        #[cfg(test)]
        TEST_RUN_SESSION_WORKDIRS_SCANNED
            .with(|count| count.set(count.get() + inner.sessions.len()));
        let was_initialized = self.sessions_stamp.is_some();
        let mut new_meta = Vec::with_capacity(inner.sessions.len());
        self.id_to_index.clear();
        self.hot_by_index.clear();
        self.sessions_with_carried_checks.clear();
        self.polling_carried_sessions.clear();
        self.immediate_retire_carried_sessions.clear();
        self.carried_retire_deadlines.clear();
        self.carried_retire_deadline_by_session.clear();
        for (idx, record) in inner.sessions.iter().enumerate() {
            let meta = extract_session_test_run_meta(record);
            self.id_to_index.entry(meta.id.clone()).or_insert(idx);
            if !meta.carried.is_empty() {
                self.sessions_with_carried_checks.insert(idx);
                self.set_session_carried_actionability(idx, record, now);
            }
            new_meta.push(meta);
            let hot_dirs = extract_session_hot_workdirs(record, now);
            if !hot_dirs.is_empty() {
                self.hot_by_index.insert(idx, hot_dirs);
            }
        }
        let meta_changed = !was_initialized || self.per_session_meta != new_meta;
        self.per_session_meta = new_meta;
        self.rebuild_workdirs_from_hot();
        if meta_changed {
            self.relevant_session_generation = self.relevant_session_generation.wrapping_add(1);
        }
        self.sessions_stamp = Some(inner.sessions.stamp());
        self.last_actionability_now = Some(now);
    }

    pub(crate) fn refresh_if_needed(
        &mut self,
        inner: &StateInner,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let Some(prev_stamp) = self.sessions_stamp.as_ref() else {
            self.rebuild_all(inner, now);
            return;
        };
        let clock_stepped_back = self
            .last_actionability_now
            .is_some_and(|previous| now < previous);
        let due_deadline_indices: Vec<usize> = if clock_stepped_back {
            self.sessions_with_carried_checks.iter().copied().collect()
        } else if self
            .carried_retire_deadlines
            .first()
            .is_some_and(|(expiry, _)| now >= *expiry)
        {
            self.carried_retire_deadlines
                .range(..=(now, usize::MAX))
                .map(|&(_, idx)| idx)
                .collect()
        } else {
            Vec::new()
        };
        match inner.sessions.dirty_indices_since(prev_stamp) {
            Ok(None) => {
                self.last_actionability_now = Some(now);
                if due_deadline_indices.is_empty() {
                    return;
                }
                #[cfg(test)]
                TEST_RUN_SESSION_WORKDIRS_SCANNED
                    .with(|count| count.set(count.get() + due_deadline_indices.len()));
                let mut hot_changed = false;
                for idx in due_deadline_indices {
                    if let Some(record) = inner.sessions.get(idx) {
                        hot_changed |= self.update_single_session(idx, record, now);
                    }
                }
                if hot_changed {
                    self.rebuild_workdirs_from_hot();
                }
            }
            Ok(Some(dirty_indices)) => {
                if self.per_session_meta.len() != inner.sessions.len() {
                    self.rebuild_all(inner, now);
                    return;
                }
                let mut indices = dirty_indices;
                if !due_deadline_indices.is_empty() {
                    let mut seen: HashSet<usize> = indices.iter().copied().collect();
                    for idx in due_deadline_indices {
                        if seen.insert(idx) {
                            indices.push(idx);
                        }
                    }
                }
                #[cfg(test)]
                TEST_RUN_SESSION_WORKDIRS_SCANNED
                    .with(|count| count.set(count.get() + indices.len()));
                let mut hot_changed = false;
                for idx in indices {
                    if let Some(record) = inner.sessions.get(idx) {
                        hot_changed |= self.update_single_session(idx, record, now);
                    }
                }
                if hot_changed {
                    self.rebuild_workdirs_from_hot();
                }
                self.sessions_stamp = Some(inner.sessions.stamp());
                self.last_actionability_now = Some(now);
            }
            Err(()) => {
                self.rebuild_all(inner, now);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TestRunIncrementalEntry {
    pub(crate) common_key: PathBuf,
    pub(crate) scanned: TestRunScanned,
    pub(crate) settled: bool,
}

/// Persistent incremental scan state so steady-state partial ticks only
/// evaluate active/unsettled runs, runs in changed/reconciled directories, and
/// a bounded rotating batch of settled uncompacted runs instead of cloning,
/// normalizing, sorting, and re-projecting the entire historical corpus.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunIncrementalScanState {
    pub(crate) valid: bool,
    pub(crate) projects_key: Vec<(String, String, Option<PathBuf>)>,
    pub(crate) compacted_membership_generation: u64,
    pub(crate) last_uninstalled_compacted_dirs: HashSet<PathBuf>,
    pub(crate) entries_by_dir: BTreeMap<PathBuf, TestRunIncrementalEntry>,
    pub(crate) dirs_by_parent: HashMap<PathBuf, HashSet<PathBuf>>,
    pub(crate) active_dirs: BTreeSet<PathBuf>,
    /// Canonical duplicate-`run_id` priority keyed by `(common_key, run_dir)`
    /// matching full-scan `BTreeMap` repository + sorted-path ordering.
    pub(crate) dirs_by_run_id: HashMap<String, BTreeSet<(PathBuf, PathBuf)>>,
    /// Reverse index `run_dir_key -> run_dir` so installed compacted targets
    /// prune directly by directory key in O(1) even if the directory was
    /// re-indexed under a different `run_id`.
    pub(crate) dirs_by_dir_key: HashMap<String, HashSet<PathBuf>>,
    /// Incrementally maintained sorted set of settled uncompacted `run_dir`s
    /// for O(log N + budget) rotating revalidation without full vector rebuilds.
    pub(crate) settled_dirs: BTreeSet<PathBuf>,
    pub(crate) revalidation_cursor: Option<PathBuf>,
    /// Correctable `Unsupported` run directories retained for bounded rotating
    /// revalidation (`run_dir -> common_key`) so an in-place fix to an invalid
    /// `request.json` under an unchanged parent mtime is still rediscovered.
    pub(crate) unsupported_dirs: BTreeMap<PathBuf, PathBuf>,
    pub(crate) unsupported_by_parent: HashMap<PathBuf, HashSet<PathBuf>>,
    pub(crate) unsupported_revalidation_cursor: Option<PathBuf>,
}

impl TestRunIncrementalScanState {
    pub(crate) fn clear_entries(&mut self) {
        self.entries_by_dir.clear();
        self.dirs_by_parent.clear();
        self.active_dirs.clear();
        self.dirs_by_run_id.clear();
        self.dirs_by_dir_key.clear();
        self.settled_dirs.clear();
        self.unsupported_dirs.clear();
        self.unsupported_by_parent.clear();
    }

    pub(crate) fn note_unsupported_dir(&mut self, common_key: PathBuf, run_dir: PathBuf) {
        if let Some(parent) = run_dir.parent() {
            self.unsupported_by_parent
                .entry(parent.to_path_buf())
                .or_default()
                .insert(run_dir.clone());
        }
        self.unsupported_dirs.insert(run_dir, common_key);
    }

    pub(crate) fn remove_unsupported_dir(&mut self, run_dir: &FsPath) {
        if self.unsupported_dirs.remove(run_dir).is_some()
            && let Some(parent) = run_dir.parent()
            && let Some(children) = self.unsupported_by_parent.get_mut(parent)
        {
            children.remove(run_dir);
            if children.is_empty() {
                self.unsupported_by_parent.remove(parent);
            }
        }
    }

    pub(crate) fn next_unsupported_revalidation_batch(&mut self, budget: usize) -> Vec<PathBuf> {
        let total = self.unsupported_dirs.len();
        if total == 0 || budget == 0 {
            return Vec::new();
        }
        let take = budget.min(total);
        let mut batch = Vec::with_capacity(take);
        if let Some(cursor) = &self.unsupported_revalidation_cursor {
            for dir in self
                .unsupported_dirs
                .range((Bound::Excluded(cursor.clone()), Bound::Unbounded))
                .map(|(dir, _)| dir)
                .take(take)
            {
                batch.push(dir.clone());
            }
        }
        if batch.len() < take {
            let remaining = take - batch.len();
            for dir in self.unsupported_dirs.keys().take(remaining) {
                batch.push(dir.clone());
            }
        }
        self.unsupported_revalidation_cursor = batch.last().cloned();
        batch
    }

    /// Removes `run_dir` from incremental state. Returns `(winner_changed,
    /// newly_promoted_duplicate_dir)`.
    pub(crate) fn remove_dir(&mut self, run_dir: &FsPath) -> (bool, Option<PathBuf>) {
        let Some(old) = self.entries_by_dir.remove(run_dir) else {
            return (false, None);
        };
        self.active_dirs.remove(run_dir);
        if old.settled {
            self.settled_dirs.remove(run_dir);
        }
        if let Some(parent) = run_dir.parent() {
            if let Some(children) = self.dirs_by_parent.get_mut(parent) {
                children.remove(run_dir);
                if children.is_empty() {
                    self.dirs_by_parent.remove(parent);
                }
            }
        }
        if let Some(bucket) = self.dirs_by_dir_key.get_mut(old.scanned.disk.run_dir_key()) {
            bucket.remove(run_dir);
            if bucket.is_empty() {
                self.dirs_by_dir_key.remove(old.scanned.disk.run_dir_key());
            }
        }
        let mut winner_changed = false;
        let mut promoted = None;
        if let Some(set) = self.dirs_by_run_id.get_mut(&old.scanned.disk.run_id) {
            winner_changed = set.first().is_some_and(|(_, dir)| dir == run_dir);
            set.remove(&(old.common_key, run_dir.to_path_buf()));
            if set.is_empty() {
                self.dirs_by_run_id.remove(&old.scanned.disk.run_id);
            } else if winner_changed {
                promoted = set.first().map(|(_, dir)| dir.clone());
            }
        }
        (winner_changed, promoted)
    }

    /// Inserts or updates `run_dir`. Returns `(winner_changed,
    /// newly_promoted_duplicate_dir)`.
    pub(crate) fn upsert_dir(
        &mut self,
        common_key: PathBuf,
        run_dir: PathBuf,
        scanned: TestRunScanned,
        settled: bool,
    ) -> (bool, Option<PathBuf>) {
        let mut removed_winner = false;
        let mut promoted = None;
        if let Some(old) = self.entries_by_dir.get(&run_dir) {
            if old.common_key == common_key
                && old.scanned.disk.run_id == scanned.disk.run_id
                && Arc::ptr_eq(&old.scanned.disk, &scanned.disk)
                && old.scanned.state == scanned.state
                && old.scanned.unknown_reason == scanned.unknown_reason
                && old.scanned.project_id == scanned.project_id
            {
                if old.settled != settled {
                    if let Some(entry) = self.entries_by_dir.get_mut(&run_dir) {
                        entry.settled = settled;
                    }
                    if settled {
                        self.active_dirs.remove(&run_dir);
                        self.settled_dirs.insert(run_dir);
                    } else {
                        self.settled_dirs.remove(&run_dir);
                        self.active_dirs.insert(run_dir);
                    }
                }
                return (false, None);
            }
            if old.common_key != common_key
                || old.scanned.disk.run_id != scanned.disk.run_id
                || old.scanned.disk.run_dir_key() != scanned.disk.run_dir_key()
            {
                let (changed, next_promoted) = self.remove_dir(&run_dir);
                removed_winner = changed;
                promoted = next_promoted;
            }
        }
        let run_id = scanned.disk.run_id.clone();
        let run_dir_key = scanned.disk.run_dir_key().to_owned();
        if let Some(parent) = run_dir.parent() {
            self.dirs_by_parent
                .entry(parent.to_path_buf())
                .or_default()
                .insert(run_dir.clone());
        }
        let was_settled = self
            .entries_by_dir
            .get(&run_dir)
            .is_some_and(|old| old.settled);
        if settled {
            self.active_dirs.remove(&run_dir);
            if !was_settled {
                self.settled_dirs.insert(run_dir.clone());
            }
        } else {
            if was_settled {
                self.settled_dirs.remove(&run_dir);
            }
            self.active_dirs.insert(run_dir.clone());
        }
        self.entries_by_dir.insert(
            run_dir.clone(),
            TestRunIncrementalEntry {
                common_key: common_key.clone(),
                scanned,
                settled,
            },
        );
        self.dirs_by_dir_key
            .entry(run_dir_key)
            .or_default()
            .insert(run_dir.clone());
        let set = self.dirs_by_run_id.entry(run_id).or_default();
        set.insert((common_key, run_dir.clone()));
        let is_winner = set.first().is_some_and(|(_, dir)| dir == &run_dir);
        (removed_winner || is_winner, promoted)
    }

    pub(crate) fn next_revalidation_batch(&mut self, budget: usize) -> Vec<PathBuf> {
        let total = self.settled_dirs.len();
        if total == 0 || budget == 0 {
            return Vec::new();
        }
        let take = budget.min(total);
        let mut batch = Vec::with_capacity(take);
        if let Some(cursor) = &self.revalidation_cursor {
            for dir in self
                .settled_dirs
                .range((Bound::Excluded(cursor.clone()), Bound::Unbounded))
                .take(take)
            {
                #[cfg(test)]
                TEST_RUN_REVALIDATION_VISITS.with(|count| count.set(count.get() + 1));
                batch.push(dir.clone());
            }
        }
        if batch.len() < take {
            let remaining = take - batch.len();
            for dir in self.settled_dirs.iter().take(remaining) {
                #[cfg(test)]
                TEST_RUN_REVALIDATION_VISITS.with(|count| count.set(count.get() + 1));
                batch.push(dir.clone());
            }
        }
        self.revalidation_cursor = batch.last().cloned();
        batch
    }

    pub(crate) fn collect_scanned(&self) -> Vec<TestRunScanned> {
        let mut scanned = Vec::with_capacity(self.dirs_by_run_id.len());
        for dirs in self.dirs_by_run_id.values() {
            if let Some((_, winner_dir)) = dirs.first() {
                if let Some(entry) = self.entries_by_dir.get(winner_dir) {
                    scanned.push(entry.scanned.clone());
                }
            }
        }
        scanned.sort_by(|left, right| test_run_list_order(&left.disk, &right.disk));
        scanned
    }
}

/// Exact live `StateInner` stamps from the last clean committed scan so an
/// unchanged partial scan can verify in O(1) that no projection, test-run-
/// relevant session field, registration, observation, compaction, project, or
/// card input changed and skip rebuilding `TestRunProjectionCut` and
/// `TestRunEntry` projections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestRunCommitCutStamps {
    pub(crate) registrations: PersistMetadataStamp,
    pub(crate) compacted: PersistMetadataStamp,
    pub(crate) observations: PersistMetadataStamp,
    pub(crate) entries: PersistMetadataStamp,
    pub(crate) registered: PersistMetadataStamp,
    pub(crate) registration_failures: PersistMetadataStamp,
    pub(crate) compactions_durable: PersistMetadataStamp,
    pub(crate) compactions_revalidating: PersistMetadataStamp,
    pub(crate) observations_durable: PersistMetadataStamp,
    pub(crate) observations_failed: PersistMetadataStamp,
    pub(crate) lifecycle_revalidated: PersistMetadataStamp,
    pub(crate) projects: PersistMetadataStamp,
    pub(crate) delegations: PersistMetadataStamp,
    pub(crate) cards: PersistMetadataStamp,
    pub(crate) waits: PersistMetadataStamp,
    pub(crate) relevant_session_generation: u64,
    pub(crate) observation_persistence: PersistMetadataStamp,
    pub(crate) cards_enabled: bool,
    pub(crate) cards_epoch_set: bool,
    pub(crate) scanned_once: bool,
}

impl TestRunCommitCutStamps {
    pub(crate) fn capture(inner: &StateInner) -> Self {
        Self {
            registrations: inner.test_run_registrations.stamp(),
            compacted: inner.test_run_compacted.stamp(),
            observations: inner.test_run_observations.stamp(),
            entries: inner.test_runs.entries.stamp(),
            registered: inner.test_runs.registered.stamp(),
            registration_failures: inner.test_runs.registration_failures.stamp(),
            compactions_durable: inner.test_runs.compactions_durable.stamp(),
            compactions_revalidating: inner.test_runs.compactions_revalidating.stamp(),
            observations_durable: inner.test_runs.observations_durable.stamp(),
            observations_failed: inner.test_runs.observations_failed.stamp(),
            lifecycle_revalidated: inner.test_runs.lifecycle_revalidated.stamp(),
            projects: inner.projects.stamp(),
            delegations: inner.delegations.stamp(),
            cards: inner.test_run_cards.stamp(),
            waits: inner.test_run_waits.stamp(),
            relevant_session_generation: inner
                .test_runs
                .hot_session_workdirs_cache
                .relevant_session_generation,
            observation_persistence: inner
                .test_runs
                .observation_persistence
                .0
                .lock()
                .expect("test observation mutex poisoned")
                .stamp(),
            cards_enabled: inner.test_runs.cards_enabled,
            cards_epoch_set: inner.test_run_cards_epoch.is_some(),
            scanned_once: inner.test_runs.scanned_once,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompactedDirTarget {
    pub(crate) run_id: String,
    pub(crate) run_dir: String,
    pub(crate) request_stamp: TestRunFileStamp,
    pub(crate) results_stamp: TestRunFileStamp,
    pub(crate) artifact_unavailable: bool,
    pub(crate) artifact_conflict: bool,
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
    /// Parent `review-runs` directories whose compacted membership lost an
    /// entry or had an installed compacted run become uninstalled, drained by
    /// the scanner to reconcile incremental state so uncompacted artifacts
    /// resurface.
    pub(crate) reconcile_parent_dirs: HashSet<PathBuf>,
    /// Run IDs newly compacted or newly re-installed since the last scan,
    /// drained by the scanner to prune only those runs in O(1) without
    /// queueing their parent directory or evaluating unchanged siblings.
    pub(crate) prune_run_ids: HashSet<String>,
    /// Cached uninstalled compacted runs/dirs invalidated in O(1) by
    /// `entries`, `test_run_registrations`, and `test_run_observations` stamps.
    pub(crate) uninstalled_entries_stamp: Option<PersistMetadataStamp>,
    pub(crate) uninstalled_registrations_stamp: Option<PersistMetadataStamp>,
    pub(crate) uninstalled_observations_stamp: Option<PersistMetadataStamp>,
    pub(crate) uninstalled_run_ids: HashSet<String>,
    pub(crate) uninstalled_dirs: HashSet<PathBuf>,
}

impl TestRunCompactedTargetsCache {
    pub(crate) fn is_valid(&self, inner: &StateInner) -> bool {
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

    pub(crate) fn is_installed(&self, target: &CompactedDirTarget) -> bool {
        !self.uninstalled_run_ids.contains(&target.run_id)
    }

    pub(crate) fn refresh_uninstalled_if_needed(&mut self, inner: &StateInner) {
        let entries_stamp = inner.test_runs.entries.stamp();
        let registrations_stamp = inner.test_run_registrations.stamp();
        let observations_stamp = inner.test_run_observations.stamp();
        if self.uninstalled_entries_stamp.as_ref() == Some(&entries_stamp)
            && self.uninstalled_registrations_stamp.as_ref() == Some(&registrations_stamp)
            && self.uninstalled_observations_stamp.as_ref() == Some(&observations_stamp)
        {
            return;
        }
        let previous_uninstalled_run_ids = std::mem::take(&mut self.uninstalled_run_ids);
        self.uninstalled_dirs.clear();
        if !self.targets.is_empty() {
            let mut mark_uninstalled = |run_id: &str| {
                if let Some(dir_key) = self.dir_key_by_run_id.get(run_id) {
                    self.uninstalled_run_ids.insert(run_id.to_owned());
                    if let Some(target) = self.targets.get(dir_key) {
                        if let Some(parent) = FsPath::new(&target.run_dir).parent() {
                            self.uninstalled_dirs
                                .insert(normalize_user_facing_path(parent));
                        }
                    }
                }
            };
            for entry in &inner.test_runs.entries {
                mark_uninstalled(&entry.summary.run_id);
            }
            if self.dir_key_by_run_id.len() <= inner.test_run_registrations.len() {
                let ids: Vec<String> = self
                    .dir_key_by_run_id
                    .keys()
                    .filter(|id| inner.test_run_registrations.contains_key(id.as_str()))
                    .cloned()
                    .collect();
                for id in ids {
                    mark_uninstalled(&id);
                }
            } else {
                for id in inner.test_run_registrations.keys() {
                    mark_uninstalled(id);
                }
            }
            if !self.by_observation_id.is_empty() && !inner.test_run_observations.is_empty() {
                let mut obs_run_ids = Vec::new();
                if self.by_observation_id.len() <= inner.test_run_observations.len() {
                    for (obs_id, dir_keys) in &self.by_observation_id {
                        if inner.test_run_observations.contains_key(obs_id) {
                            for dir_key in dir_keys {
                                if let Some(target) = self.targets.get(dir_key) {
                                    obs_run_ids.push(target.run_id.clone());
                                }
                            }
                        }
                    }
                } else {
                    for obs_id in inner.test_run_observations.keys() {
                        if let Some(dir_keys) = self.by_observation_id.get(obs_id) {
                            for dir_key in dir_keys {
                                if let Some(target) = self.targets.get(dir_key) {
                                    obs_run_ids.push(target.run_id.clone());
                                }
                            }
                        }
                    }
                }
                for id in obs_run_ids {
                    mark_uninstalled(&id);
                }
            }
        }
        for run_id in &self.uninstalled_run_ids {
            if !previous_uninstalled_run_ids.contains(run_id)
                && !self.prune_run_ids.contains(run_id)
                && let Some(dir_key) = self.dir_key_by_run_id.get(run_id)
                && let Some(target) = self.targets.get(dir_key)
                && let Some(parent) = FsPath::new(&target.run_dir).parent()
            {
                self.reconcile_parent_dirs
                    .insert(normalize_user_facing_path(parent));
            }
        }
        for run_id in &previous_uninstalled_run_ids {
            if !self.uninstalled_run_ids.contains(run_id)
                && self.dir_key_by_run_id.contains_key(run_id)
            {
                self.prune_run_ids.insert(run_id.clone());
            }
        }
        self.uninstalled_entries_stamp = Some(entries_stamp);
        self.uninstalled_registrations_stamp = Some(registrations_stamp);
        self.uninstalled_observations_stamp = Some(observations_stamp);
    }

    pub(crate) fn rebuild(&mut self, inner: &StateInner) {
        #[cfg(test)]
        TEST_RUN_LOCK_COMPACTED_SCANS
            .with(|count| count.set(count.get() + inner.test_run_compacted.len()));
        let previous_membership = std::mem::take(&mut self.dir_key_by_run_id);
        let previous_targets = std::mem::take(&mut self.targets);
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
                    request_stamp: row.request_stamp,
                    results_stamp: row.results_stamp,
                    artifact_unavailable: row.artifact_unavailable,
                    artifact_conflict: row.artifact_conflict,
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
            for (run_id, old_key) in &previous_membership {
                if self.dir_key_by_run_id.get(run_id) != Some(old_key) {
                    if let Some(target) = previous_targets.get(old_key) {
                        if let Some(parent) = FsPath::new(&target.run_dir).parent() {
                            self.reconcile_parent_dirs
                                .insert(normalize_user_facing_path(parent));
                        }
                    }
                }
            }
            for (run_id, new_key) in &self.dir_key_by_run_id {
                if previous_membership.get(run_id) != Some(new_key) {
                    self.prune_run_ids.insert(run_id.clone());
                }
            }
            self.membership_generation = self.membership_generation.saturating_add(1).max(1);
        }
        self.compacted_stamp = Some(inner.test_run_compacted.stamp());
        self.compactions_durable_stamp = Some(inner.test_runs.compactions_durable.stamp());
        self.durable_len = inner.test_runs.compactions_durable.len();
        self.uninstalled_entries_stamp = None;
        self.uninstalled_registrations_stamp = None;
        self.uninstalled_observations_stamp = None;
    }

    pub(crate) fn next_audit_batch(&mut self, budget: usize) -> Vec<String> {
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
