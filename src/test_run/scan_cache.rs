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
use crate::test_run::history_store::{
    DirtyKeyEpoch, DirtyKeyLog, TestRunObservationStore, TestRunRegistrationStore, TrackedStringSet,
};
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
    pub(crate) static TEST_RUN_COMPACTED_UNINSTALLED_VISITS: std::cell::Cell<usize> =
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
    pub(crate) carried_generation: u64,
    pub(crate) identity_deltas: DirtyKeyLog,
    pub(crate) transcript_deltas: DirtyKeyLog,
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

    /// Returns `true` when session changes since the saved epochs could affect
    /// indexed run summaries or persisted test-run cards. Unrelated session
    /// spawns, renames, hides, and cold-transcript trims return `false`.
    pub(crate) fn changes_affect_scan(
        &self,
        since_identity: DirtyKeyEpoch,
        since_transcript: DirtyKeyEpoch,
        since_carried: u64,
        all_refs_exact_ids: bool,
        referenced_session_ids: &HashSet<String>,
        card_owner_counts: &HashMap<String, usize>,
    ) -> bool {
        if since_carried != self.carried_generation {
            return true;
        }
        match self.identity_deltas.keys_since(since_identity) {
            Ok(None) => {}
            Ok(Some(ids)) => {
                if !all_refs_exact_ids
                    || ids.iter().any(|id| {
                        referenced_session_ids.contains(id) || card_owner_counts.contains_key(id)
                    })
                {
                    return true;
                }
            }
            Err(()) => return true,
        }
        match self.transcript_deltas.keys_since(since_transcript) {
            Ok(None) => false,
            Ok(Some(ids)) => ids.iter().any(|id| card_owner_counts.contains_key(id)),
            Err(()) => true,
        }
    }

    fn record_meta_diff(&mut self, old: &CachedSessionTestRunMeta, new: &CachedSessionTestRunMeta) {
        if old.carried != new.carried {
            self.carried_generation = self.carried_generation.wrapping_add(1);
        }
        if old.id != new.id || old.name != new.name || old.hidden != new.hidden {
            self.identity_deltas.record(&old.id);
            if old.id != new.id {
                self.identity_deltas.record(&new.id);
            }
        }
        if old.message_start_index != new.message_start_index
            || old.transcript_replacement_generation != new.transcript_replacement_generation
        {
            self.transcript_deltas.record(&new.id);
        }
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
            let old_meta = std::mem::replace(&mut self.per_session_meta[idx], new_meta.clone());
            if old_meta.id != new_meta.id {
                if self.id_to_index.get(&old_meta.id) == Some(&idx) {
                    self.id_to_index.remove(&old_meta.id);
                }
                self.id_to_index.entry(new_meta.id.clone()).or_insert(idx);
            }
            if new_meta.carried.is_empty() {
                self.sessions_with_carried_checks.remove(&idx);
            } else {
                self.sessions_with_carried_checks.insert(idx);
            }
            self.record_meta_diff(&old_meta, &new_meta);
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
        if !was_initialized {
            self.identity_deltas.mark_overflow();
            self.transcript_deltas.mark_overflow();
            self.carried_generation = self.carried_generation.wrapping_add(1);
        } else if meta_changed {
            let old_meta = std::mem::take(&mut self.per_session_meta);
            if new_meta.len() >= old_meta.len() && new_meta[..old_meta.len()] == old_meta[..] {
                // Common append-only session creation path: only the newly
                // appended sessions changed.
                for added in &new_meta[old_meta.len()..] {
                    self.identity_deltas.record(&added.id);
                    if !added.carried.is_empty() {
                        self.carried_generation = self.carried_generation.wrapping_add(1);
                    }
                }
            } else {
                let mut old_by_id: HashMap<&str, &CachedSessionTestRunMeta> =
                    HashMap::with_capacity(old_meta.len());
                for old in &old_meta {
                    old_by_id.insert(old.id.as_str(), old);
                }
                for new in &new_meta {
                    if let Some(old) = old_by_id.remove(new.id.as_str()) {
                        if old != new {
                            self.record_meta_diff(old, new);
                        }
                    } else {
                        self.identity_deltas.record(&new.id);
                        if !new.carried.is_empty() {
                            self.carried_generation = self.carried_generation.wrapping_add(1);
                        }
                    }
                }
                for removed in old_by_id.values() {
                    self.identity_deltas.record(&removed.id);
                    if !removed.carried.is_empty() {
                        self.carried_generation = self.carried_generation.wrapping_add(1);
                    }
                }
            }
        }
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
    /// Winner `run_id`s whose canonical `TestRunScanned` changed during the
    /// current incremental disk pass (cleared at the start of each scan).
    pub(crate) dirty_winner_run_ids: HashSet<String>,
    pub(crate) dirty_winner_overflow: bool,
}

impl TestRunIncrementalScanState {
    pub(crate) fn begin_scan_delta(&mut self) {
        self.dirty_winner_run_ids.clear();
        self.dirty_winner_overflow = false;
    }

    pub(crate) fn take_dirty_winners(&mut self) -> Option<HashSet<String>> {
        let overflow = self.dirty_winner_overflow;
        self.dirty_winner_overflow = false;
        let dirty = std::mem::take(&mut self.dirty_winner_run_ids);
        (!overflow && dirty.len() <= 64).then_some(dirty)
    }

    pub(crate) fn clear_entries(&mut self) {
        self.entries_by_dir.clear();
        self.dirs_by_parent.clear();
        self.active_dirs.clear();
        self.dirs_by_run_id.clear();
        self.dirs_by_dir_key.clear();
        self.settled_dirs.clear();
        self.unsupported_dirs.clear();
        self.unsupported_by_parent.clear();
        self.dirty_winner_run_ids.clear();
        self.dirty_winner_overflow = true;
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
        if winner_changed {
            self.dirty_winner_run_ids
                .insert(old.scanned.disk.run_id.clone());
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
        let set = self.dirs_by_run_id.entry(run_id.clone()).or_default();
        set.insert((common_key, run_dir.clone()));
        let is_winner = set.first().is_some_and(|(_, dir)| dir == &run_dir);
        if is_winner {
            self.dirty_winner_run_ids.insert(run_id);
        }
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

    pub(crate) fn winner_for_run_id(&self, run_id: &str) -> Option<TestRunScanned> {
        let (_, winner_dir) = self.dirs_by_run_id.get(run_id)?.first()?;
        self.entries_by_dir
            .get(winner_dir)
            .map(|entry| entry.scanned.clone())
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

/// Classification of `StateInner` mutations since the last clean committed scan.
pub(crate) enum TestRunCommitDelta {
    /// Zero indexed `TestRunEntry` projections or cards could be affected.
    /// When `check_transport` is `true`, a non-entry transport input (such as
    /// `test_run_waits`, `observation_persistence`, or a non-indexed
    /// observation/registration) changed, so `fast_commit` still verifies
    /// `transport_version_current` without re-projecting any `TestRunEntry`.
    Unchanged { check_transport: bool },
    /// Only these indexed run IDs could have changed their projected summary.
    DirtyRuns(HashSet<String>),
    /// A broad or unindexed input changed (projects, cards, carried checks,
    /// non-exact session/delegation references, or dirty-log overflow).
    FullFallback,
}

/// Exact live `StateInner` stamps and bounded dirty epochs from the last clean
/// committed scan so an unchanged partial scan can fast-commit in O(1)/O(dirty)
/// even across unrelated delegations, session spawns/trims, waits, or
/// host-observed-only executions, and localized state changes re-project only
/// affected run IDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestRunCommitCutStamps {
    pub(crate) registrations: PersistMetadataStamp,
    pub(crate) registrations_dirty: DirtyKeyEpoch,
    pub(crate) compacted: PersistMetadataStamp,
    pub(crate) compacted_dirty: DirtyKeyEpoch,
    pub(crate) observations: PersistMetadataStamp,
    pub(crate) observations_hints_dirty: DirtyKeyEpoch,
    pub(crate) entries: PersistMetadataStamp,
    pub(crate) registered: PersistMetadataStamp,
    pub(crate) registered_dirty: DirtyKeyEpoch,
    pub(crate) registration_failures: PersistMetadataStamp,
    pub(crate) registration_failures_dirty: DirtyKeyEpoch,
    pub(crate) compactions_durable: PersistMetadataStamp,
    pub(crate) compactions_durable_dirty: DirtyKeyEpoch,
    pub(crate) compactions_revalidating: PersistMetadataStamp,
    pub(crate) compactions_revalidating_dirty: DirtyKeyEpoch,
    pub(crate) observations_durable: PersistMetadataStamp,
    pub(crate) observations_durable_dirty: DirtyKeyEpoch,
    pub(crate) observations_failed: PersistMetadataStamp,
    pub(crate) observations_failed_dirty: DirtyKeyEpoch,
    pub(crate) lifecycle_revalidated: PersistMetadataStamp,
    pub(crate) projects: PersistMetadataStamp,
    pub(crate) delegations: PersistMetadataStamp,
    pub(crate) cards: PersistMetadataStamp,
    pub(crate) waits: PersistMetadataStamp,
    pub(crate) relevant_session_generation: u64,
    pub(crate) session_identity_dirty: DirtyKeyEpoch,
    pub(crate) session_transcript_dirty: DirtyKeyEpoch,
    pub(crate) session_carried_generation: u64,
    pub(crate) all_refs_exact_ids: bool,
    pub(crate) referenced_session_ids: HashSet<String>,
    pub(crate) observation_persistence: PersistMetadataStamp,
    pub(crate) cards_enabled: bool,
    pub(crate) cards_epoch_set: bool,
    pub(crate) scanned_once: bool,
}

impl TestRunCommitCutStamps {
    pub(crate) fn capture(
        inner: &StateInner,
        all_refs_exact_ids: bool,
        referenced_session_ids: HashSet<String>,
    ) -> Self {
        let hot = &inner.test_runs.hot_session_workdirs_cache;
        Self {
            registrations: inner.test_run_registrations.stamp(),
            registrations_dirty: inner.test_run_registrations.dirty_epoch(),
            compacted: inner.test_run_compacted.stamp(),
            compacted_dirty: inner.test_run_compacted.dirty_epoch(),
            observations: inner.test_run_observations.stamp(),
            observations_hints_dirty: inner.test_run_observations.dirty_hints_epoch(),
            entries: inner.test_runs.entries.stamp(),
            registered: inner.test_runs.registered.stamp(),
            registered_dirty: inner.test_runs.registered.dirty_epoch(),
            registration_failures: inner.test_runs.registration_failures.stamp(),
            registration_failures_dirty: inner.test_runs.registration_failures.dirty_epoch(),
            compactions_durable: inner.test_runs.compactions_durable.stamp(),
            compactions_durable_dirty: inner.test_runs.compactions_durable.dirty_epoch(),
            compactions_revalidating: inner.test_runs.compactions_revalidating.stamp(),
            compactions_revalidating_dirty: inner.test_runs.compactions_revalidating.dirty_epoch(),
            observations_durable: inner.test_runs.observations_durable.stamp(),
            observations_durable_dirty: inner.test_runs.observations_durable.dirty_epoch(),
            observations_failed: inner.test_runs.observations_failed.stamp(),
            observations_failed_dirty: inner.test_runs.observations_failed.dirty_epoch(),
            lifecycle_revalidated: inner.test_runs.lifecycle_revalidated.stamp(),
            projects: inner.projects.stamp(),
            delegations: inner.delegations.stamp(),
            cards: inner.test_run_cards.stamp(),
            waits: inner.test_run_waits.stamp(),
            relevant_session_generation: hot.relevant_session_generation,
            session_identity_dirty: hot.identity_deltas.epoch(),
            session_transcript_dirty: hot.transcript_deltas.epoch(),
            session_carried_generation: hot.carried_generation,
            all_refs_exact_ids,
            referenced_session_ids,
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

    pub(crate) fn refresh_stamps_preserving_sets(&mut self, inner: &StateInner) {
        let referenced = std::mem::take(&mut self.referenced_session_ids);
        let exact = self.all_refs_exact_ids;
        *self = Self::capture(inner, exact, referenced);
    }

    pub(crate) fn classify_state_delta(&self, inner: &StateInner) -> TestRunCommitDelta {
        let live = &inner.test_runs;
        if self.projects != inner.projects.stamp()
            || self.cards != inner.test_run_cards.stamp()
            || self.entries != live.entries.stamp()
            || self.lifecycle_revalidated != live.lifecycle_revalidated.stamp()
            || self.cards_enabled != live.cards_enabled
            || self.cards_epoch_set != inner.test_run_cards_epoch.is_some()
            || self.scanned_once != live.scanned_once
        {
            return TestRunCommitDelta::FullFallback;
        }
        if !self.all_refs_exact_ids && self.delegations != inner.delegations.stamp() {
            return TestRunCommitDelta::FullFallback;
        }
        let hot = &live.hot_session_workdirs_cache;
        if self.relevant_session_generation != hot.relevant_session_generation {
            if !inner.test_run_cards.is_empty()
                && live.card_index_cards_stamp != Some(inner.test_run_cards.stamp())
            {
                return TestRunCommitDelta::FullFallback;
            }
            if hot.changes_affect_scan(
                self.session_identity_dirty,
                self.session_transcript_dirty,
                self.session_carried_generation,
                self.all_refs_exact_ids,
                &self.referenced_session_ids,
                &live.card_owner_counts,
            ) {
                return TestRunCommitDelta::FullFallback;
            }
        }

        let mut check_transport = self.waits != inner.test_run_waits.stamp()
            || self.observation_persistence
                != live
                    .observation_persistence
                    .0
                    .lock()
                    .expect("test observation mutex poisoned")
                    .stamp();
        let mut dirty_runs = HashSet::<String>::new();
        let record_if_indexed =
            |run_id: String, dirty_runs: &mut HashSet<String>, check_transport: &mut bool| {
                if live.entries.contains_run_id(&run_id) {
                    dirty_runs.insert(run_id);
                } else {
                    *check_transport = true;
                }
            };

        if self.registrations != inner.test_run_registrations.stamp() {
            match inner
                .test_run_registrations
                .dirty_keys_since(self.registrations_dirty)
            {
                Ok(Some(keys)) => {
                    for key in keys {
                        record_if_indexed(key, &mut dirty_runs, &mut check_transport);
                    }
                }
                Ok(None) => {}
                Err(()) => return TestRunCommitDelta::FullFallback,
            }
        }
        if self.compacted != inner.test_run_compacted.stamp() {
            match inner
                .test_run_compacted
                .dirty_keys_since(self.compacted_dirty)
            {
                Ok(Some(keys)) => {
                    for key in keys {
                        record_if_indexed(key, &mut dirty_runs, &mut check_transport);
                    }
                }
                Ok(None) => {}
                Err(()) => return TestRunCommitDelta::FullFallback,
            }
        }
        if self.observations != inner.test_run_observations.stamp() {
            check_transport = true;
            match inner
                .test_run_observations
                .dirty_hints_since(self.observations_hints_dirty)
            {
                Ok(Some(run_ids)) => {
                    for run_id in run_ids {
                        record_if_indexed(run_id, &mut dirty_runs, &mut check_transport);
                    }
                }
                Ok(None) => {}
                Err(()) => return TestRunCommitDelta::FullFallback,
            }
        }
        let check_run_marker = |saved_stamp: &PersistMetadataStamp,
                                saved_epoch: DirtyKeyEpoch,
                                set: &TrackedStringSet,
                                dirty_runs: &mut HashSet<String>,
                                check_transport: &mut bool|
         -> bool {
            if *saved_stamp == set.stamp() {
                return true;
            }
            match set.dirty_keys_since(saved_epoch) {
                Ok(Some(keys)) => {
                    for key in keys {
                        record_if_indexed(key, dirty_runs, check_transport);
                    }
                    true
                }
                Ok(None) => true,
                Err(()) => false,
            }
        };
        if !check_run_marker(
            &self.registered,
            self.registered_dirty,
            &live.registered,
            &mut dirty_runs,
            &mut check_transport,
        ) || !check_run_marker(
            &self.registration_failures,
            self.registration_failures_dirty,
            &live.registration_failures,
            &mut dirty_runs,
            &mut check_transport,
        ) || !check_run_marker(
            &self.compactions_durable,
            self.compactions_durable_dirty,
            &live.compactions_durable,
            &mut dirty_runs,
            &mut check_transport,
        ) || !check_run_marker(
            &self.compactions_revalidating,
            self.compactions_revalidating_dirty,
            &live.compactions_revalidating,
            &mut dirty_runs,
            &mut check_transport,
        ) {
            return TestRunCommitDelta::FullFallback;
        }
        let check_obs_marker = |saved_stamp: &PersistMetadataStamp,
                                saved_epoch: DirtyKeyEpoch,
                                set: &TrackedStringSet,
                                dirty_runs: &mut HashSet<String>,
                                check_transport: &mut bool|
         -> bool {
            if *saved_stamp == set.stamp() {
                return true;
            }
            *check_transport = true;
            match set.dirty_keys_since(saved_epoch) {
                Ok(Some(exec_ids)) => {
                    for exec_id in exec_ids {
                        if let Some(row) = inner.test_run_observations.get(&exec_id) {
                            if let Some(artifact) = &row.artifact {
                                record_if_indexed(
                                    artifact.run_id.clone(),
                                    dirty_runs,
                                    check_transport,
                                );
                            }
                        }
                    }
                    true
                }
                Ok(None) => true,
                Err(()) => false,
            }
        };
        if !check_obs_marker(
            &self.observations_durable,
            self.observations_durable_dirty,
            &live.observations_durable,
            &mut dirty_runs,
            &mut check_transport,
        ) || !check_obs_marker(
            &self.observations_failed,
            self.observations_failed_dirty,
            &live.observations_failed,
            &mut dirty_runs,
            &mut check_transport,
        ) {
            return TestRunCommitDelta::FullFallback;
        }

        if dirty_runs.is_empty() {
            TestRunCommitDelta::Unchanged { check_transport }
        } else {
            TestRunCommitDelta::DirtyRuns(dirty_runs)
        }
    }
}

/// Stamp-guarded, incrementally maintained map from `registration.project_id`
/// to registered run IDs that currently have at least one terminal artifact
/// observation. Covers cross-project observation/registration pairs in
/// project-scoped compaction without traversing unrelated projects' terminal
/// artifact runs under `StateInner`.
#[derive(Clone, Debug, Default)]
pub(crate) struct RegisteredTerminalByProjectCache {
    registrations_stamp: Option<PersistMetadataStamp>,
    registrations_dirty: DirtyKeyEpoch,
    observations_stamp: Option<PersistMetadataStamp>,
    observations_hints_dirty: DirtyKeyEpoch,
    by_project: HashMap<Option<String>, HashSet<String>>,
    project_by_run: HashMap<String, Option<String>>,
}

impl RegisteredTerminalByProjectCache {
    pub(crate) fn refresh_if_needed(
        &mut self,
        registrations: &TestRunRegistrationStore,
        observations: &TestRunObservationStore,
    ) -> usize {
        self.refresh_inner(registrations, observations, true)
    }

    pub(crate) fn refresh_incremental_only(
        &mut self,
        registrations: &TestRunRegistrationStore,
        observations: &TestRunObservationStore,
    ) -> usize {
        self.refresh_inner(registrations, observations, false)
    }

    fn refresh_inner(
        &mut self,
        registrations: &TestRunRegistrationStore,
        observations: &TestRunObservationStore,
        allow_rebuild: bool,
    ) -> usize {
        let reg_stamp = registrations.stamp();
        let obs_stamp = observations.stamp();
        if self.registrations_stamp.as_ref() == Some(&reg_stamp)
            && self.observations_stamp.as_ref() == Some(&obs_stamp)
        {
            return 0;
        }
        if self.registrations_stamp.is_some() && self.observations_stamp.is_some() {
            let mut dirty_runs = HashSet::<String>::new();
            let mut ok = true;
            if self.registrations_stamp.as_ref() != Some(&reg_stamp) {
                match registrations.dirty_keys_since(self.registrations_dirty) {
                    Ok(Some(keys)) => dirty_runs.extend(keys),
                    Ok(None) | Err(()) => ok = false,
                }
            }
            if ok && self.observations_stamp.as_ref() != Some(&obs_stamp) {
                match observations.dirty_hints_since(self.observations_hints_dirty) {
                    Ok(Some(hints)) => dirty_runs.extend(hints),
                    Ok(None) => {}
                    Err(()) => ok = false,
                }
            }
            if ok {
                let visited = dirty_runs.len();
                for run_id in dirty_runs {
                    self.reconcile_run(&run_id, registrations, observations);
                }
                self.registrations_stamp = Some(reg_stamp);
                self.registrations_dirty = registrations.dirty_epoch();
                self.observations_stamp = Some(obs_stamp);
                self.observations_hints_dirty = observations.dirty_hints_epoch();
                return visited;
            }
        }
        if !allow_rebuild {
            return 0;
        }
        self.rebuild(registrations, observations)
    }

    fn reconcile_run(
        &mut self,
        run_id: &str,
        registrations: &TestRunRegistrationStore,
        observations: &TestRunObservationStore,
    ) {
        if let Some(old_project) = self.project_by_run.remove(run_id)
            && let Some(bucket) = self.by_project.get_mut(&old_project)
        {
            bucket.remove(run_id);
            if bucket.is_empty() {
                self.by_project.remove(&old_project);
            }
        }
        if observations.index().has_terminal_artifact_run(run_id)
            && let Some(reg) = registrations.get(run_id)
        {
            self.by_project
                .entry(reg.project_id.clone())
                .or_default()
                .insert(run_id.to_owned());
            self.project_by_run
                .insert(run_id.to_owned(), reg.project_id.clone());
        }
    }

    fn rebuild(
        &mut self,
        registrations: &TestRunRegistrationStore,
        observations: &TestRunObservationStore,
    ) -> usize {
        self.by_project.clear();
        self.project_by_run.clear();
        let mut visited = 0usize;
        for run_id in observations.index().terminal_artifact_runs() {
            visited += 1;
            if let Some(reg) = registrations.get(run_id) {
                self.by_project
                    .entry(reg.project_id.clone())
                    .or_default()
                    .insert(run_id.clone());
                self.project_by_run
                    .insert(run_id.clone(), reg.project_id.clone());
            }
        }
        self.registrations_stamp = Some(registrations.stamp());
        self.registrations_dirty = registrations.dirty_epoch();
        self.observations_stamp = Some(observations.stamp());
        self.observations_hints_dirty = observations.dirty_hints_epoch();
        visited
    }

    pub(crate) fn for_project(&self, project_id: &Option<String>) -> impl Iterator<Item = &String> {
        self.by_project
            .get(project_id)
            .into_iter()
            .flat_map(|bucket| bucket.iter())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompactedDirTarget {
    pub(crate) run_id: String,
    pub(crate) run_dir: String,
    pub(crate) observation_ids: Vec<String>,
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
    pub(crate) compacted_dirty: DirtyKeyEpoch,
    pub(crate) compactions_durable_dirty: DirtyKeyEpoch,
    /// Incremented ONLY when the set of compacted `(run_id, run_dir_key)`
    /// memberships changes, never on status-only flag updates or uncompacted
    /// live-run identity inserts.
    pub(crate) membership_generation: u64,
    pub(crate) targets: HashMap<String, CompactedDirTarget>,
    pub(crate) dir_key_by_run_id: HashMap<String, String>,
    pub(crate) by_parent: HashMap<String, HashSet<String>>,
    pub(crate) by_observation_id: HashMap<String, HashSet<String>>,
    pub(crate) audit_order: BTreeSet<String>,
    pub(crate) audit_cursor: Option<String>,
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
    /// `entries`, `test_run_registrations`, and `test_run_observations` stamps
    /// and updated incrementally from their bounded dirty-key logs.
    pub(crate) uninstalled_entries_stamp: Option<PersistMetadataStamp>,
    pub(crate) uninstalled_registrations_stamp: Option<PersistMetadataStamp>,
    pub(crate) uninstalled_observations_stamp: Option<PersistMetadataStamp>,
    pub(crate) uninstalled_entries_dirty: DirtyKeyEpoch,
    pub(crate) uninstalled_registrations_dirty: DirtyKeyEpoch,
    pub(crate) uninstalled_observations_dirty: DirtyKeyEpoch,
    pub(crate) uninstalled_run_ids: HashSet<String>,
    pub(crate) uninstalled_dir_counts: HashMap<PathBuf, usize>,
    pub(crate) uninstalled_dirs: HashSet<PathBuf>,
}

impl TestRunCompactedTargetsCache {
    pub(crate) fn is_valid(&self, inner: &StateInner) -> bool {
        self.compacted_stamp
            .as_ref()
            .is_some_and(|stamp| *stamp == inner.test_run_compacted.stamp())
            && self
                .compactions_durable_stamp
                .as_ref()
                .is_some_and(|stamp| *stamp == inner.test_runs.compactions_durable.stamp())
    }

    pub(crate) fn note_uncompacted_live_insert(
        &mut self,
        stamp_before: &PersistMetadataStamp,
        stamp_after: PersistMetadataStamp,
        dirty_after: DirtyKeyEpoch,
        durable_stamp_before: &PersistMetadataStamp,
        durable_stamp_after: PersistMetadataStamp,
        durable_dirty_after: DirtyKeyEpoch,
    ) {
        if self.compacted_stamp.as_ref() == Some(stamp_before) {
            self.compacted_stamp = Some(stamp_after);
            self.compacted_dirty = dirty_after;
        }
        if self.compactions_durable_stamp.as_ref() == Some(durable_stamp_before) {
            self.compactions_durable_stamp = Some(durable_stamp_after);
            self.compactions_durable_dirty = durable_dirty_after;
        }
    }

    pub(crate) fn is_installed(&self, target: &CompactedDirTarget) -> bool {
        !self.uninstalled_run_ids.contains(&target.run_id)
    }

    fn normalized_parent_dir(target: &CompactedDirTarget) -> Option<PathBuf> {
        FsPath::new(&target.run_dir)
            .parent()
            .map(normalize_user_facing_path)
    }

    fn add_uninstalled_dir_ref(&mut self, parent: PathBuf) {
        let count = self
            .uninstalled_dir_counts
            .entry(parent.clone())
            .or_insert(0);
        *count += 1;
        if *count == 1 {
            self.uninstalled_dirs.insert(parent);
        }
    }

    fn remove_uninstalled_dir_ref(&mut self, parent: &PathBuf) {
        if let Some(count) = self.uninstalled_dir_counts.get_mut(parent) {
            if *count <= 1 {
                self.uninstalled_dir_counts.remove(parent);
                self.uninstalled_dirs.remove(parent);
            } else {
                *count -= 1;
            }
        }
    }

    fn uninstalled_is_initialized(&self) -> bool {
        self.uninstalled_entries_stamp.is_some()
            && self.uninstalled_registrations_stamp.is_some()
            && self.uninstalled_observations_stamp.is_some()
    }

    fn reconcile_single_target_uninstalled(&mut self, inner: &StateInner, run_id: &str) {
        let Some(dir_key) = self.dir_key_by_run_id.get(run_id) else {
            return;
        };
        let Some(target) = self.targets.get(dir_key) else {
            return;
        };
        #[cfg(test)]
        TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|count| count.set(count.get() + 1));
        let in_entries = inner.test_runs.entries.contains_run_id(run_id);
        let in_registrations = if in_entries {
            false
        } else {
            #[cfg(test)]
            TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|count| count.set(count.get() + 1));
            inner.test_run_registrations.contains_key(run_id)
        };
        let in_observations = if in_entries || in_registrations {
            false
        } else if target.run_id == run_id {
            target.observation_ids.iter().any(|obs_id| {
                #[cfg(test)]
                TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|count| count.set(count.get() + 1));
                inner.test_run_observations.contains_key(obs_id)
            })
        } else {
            false
        };
        let now_uninstalled = in_entries || in_registrations || in_observations;
        let was_uninstalled = self.uninstalled_run_ids.contains(run_id);
        if !was_uninstalled && now_uninstalled {
            let parent = Self::normalized_parent_dir(target);
            self.uninstalled_run_ids.insert(run_id.to_owned());
            if let Some(parent) = parent {
                self.add_uninstalled_dir_ref(parent.clone());
                if !self.prune_run_ids.contains(run_id) {
                    self.reconcile_parent_dirs.insert(parent);
                }
            }
        } else if was_uninstalled && !now_uninstalled {
            let parent = Self::normalized_parent_dir(target);
            self.uninstalled_run_ids.remove(run_id);
            if let Some(parent) = parent {
                self.remove_uninstalled_dir_ref(&parent);
            }
            self.prune_run_ids.insert(run_id.to_owned());
        }
    }

    fn remove_target_for_dir_key(&mut self, dir_key: &str) -> Option<CompactedDirTarget> {
        let old_target = self.targets.remove(dir_key)?;
        self.audit_order.remove(dir_key);
        if self.audit_order.is_empty() {
            self.audit_cursor = None;
        }
        if let Some(parent_key) = FsPath::new(&old_target.run_dir)
            .parent()
            .map(|parent| test_run_path_key(&test_run_display_path(parent)))
            && let Some(bucket) = self.by_parent.get_mut(&parent_key)
        {
            bucket.remove(dir_key);
            if bucket.is_empty() {
                self.by_parent.remove(&parent_key);
            }
        }
        for obs_id in &old_target.observation_ids {
            if let Some(bucket) = self.by_observation_id.get_mut(obs_id) {
                bucket.remove(dir_key);
                if bucket.is_empty() {
                    self.by_observation_id.remove(obs_id);
                }
            }
        }
        Some(old_target)
    }

    fn insert_target_for_dir_key(&mut self, dir_key: String, target: CompactedDirTarget) {
        if let Some(parent_key) = FsPath::new(&target.run_dir)
            .parent()
            .map(|parent| test_run_path_key(&test_run_display_path(parent)))
        {
            self.by_parent
                .entry(parent_key)
                .or_default()
                .insert(dir_key.clone());
        }
        for obs_id in &target.observation_ids {
            self.by_observation_id
                .entry(obs_id.clone())
                .or_default()
                .insert(dir_key.clone());
        }
        self.audit_order.insert(dir_key.clone());
        self.targets.insert(dir_key, target);
    }

    /// Reconciles `TestRunCompactedTargetsCache` incrementally from the
    /// bounded dirty-key logs of `test_run_compacted` and `compactions_durable`,
    /// falling back to a full `rebuild` only on first build, store replacement,
    /// dirty-key ring overflow, or rare directory-key collisions.
    pub(crate) fn reconcile_or_rebuild(&mut self, inner: &StateInner) {
        if self.is_valid(inner) {
            return;
        }
        if !self.try_reconcile_dirty(inner) {
            self.rebuild(inner);
        }
    }

    fn try_reconcile_dirty(&mut self, inner: &StateInner) -> bool {
        if self.compacted_stamp.is_none() || self.compactions_durable_stamp.is_none() {
            return false;
        }
        let compacted_stamp = inner.test_run_compacted.stamp();
        let compactions_durable_stamp = inner.test_runs.compactions_durable.stamp();
        let compacted_dirty = inner.test_run_compacted.dirty_epoch();
        let compactions_durable_dirty = inner.test_runs.compactions_durable.dirty_epoch();

        let mut dirty_run_ids = HashSet::new();
        if self.compacted_stamp.as_ref() != Some(&compacted_stamp) {
            match inner
                .test_run_compacted
                .dirty_keys_since(self.compacted_dirty)
            {
                Ok(Some(keys)) => dirty_run_ids.extend(keys),
                Ok(None) => {}
                Err(()) => return false,
            }
        }
        if self.compactions_durable_stamp.as_ref() != Some(&compactions_durable_stamp) {
            match inner
                .test_runs
                .compactions_durable
                .dirty_keys_since(self.compactions_durable_dirty)
            {
                Ok(Some(keys)) => dirty_run_ids.extend(keys),
                Ok(None) => {}
                Err(()) => return false,
            }
        }

        // Pre-check for rare normalized `run_dir` collisions between distinct
        // compacted `run_id`s before mutating cache state so any existing or
        // newly introduced collision falls back cleanly to a full rebuild
        // without partial mutations or HashSet-order dependence.
        if self.dir_key_by_run_id.len() != self.targets.len() {
            return false;
        }
        let mut claimed_new_keys = HashSet::new();
        for run_id in &dirty_run_ids {
            if let Some(old_key) = self.dir_key_by_run_id.get(run_id)
                && self
                    .targets
                    .get(old_key)
                    .is_some_and(|existing| existing.run_id != *run_id)
            {
                return false;
            }
            if let Some(row) = inner.test_run_compacted.get(run_id)
                && row.compacted
                && !row.summary.run_dir.is_empty()
                && inner.test_runs.compactions_durable.contains(run_id)
            {
                let new_key = test_run_path_key(&row.summary.run_dir);
                if !claimed_new_keys.insert(new_key.clone()) {
                    return false;
                }
                if self
                    .targets
                    .get(&new_key)
                    .is_some_and(|existing| existing.run_id != *run_id)
                {
                    return false;
                }
            }
        }

        let uninstalled_initialized = self.uninstalled_is_initialized();
        let mut membership_changed = false;
        for run_id in dirty_run_ids {
            let row = inner.test_run_compacted.get(&run_id);
            let old_key = self.dir_key_by_run_id.get(&run_id).cloned();
            if row.is_none() && old_key.is_none() {
                continue;
            }
            #[cfg(test)]
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|count| count.set(count.get() + 1));

            let desired = row
                .filter(|row| {
                    row.compacted
                        && !row.summary.run_dir.is_empty()
                        && inner.test_runs.compactions_durable.contains(&run_id)
                })
                .map(|row| {
                    let key = test_run_path_key(&row.summary.run_dir);
                    let observation_ids = row
                        .observations
                        .iter()
                        .map(|obs| obs.execution_id.clone())
                        .collect();
                    (
                        key,
                        CompactedDirTarget {
                            run_id: row.summary.run_id.clone(),
                            run_dir: row.summary.run_dir.clone(),
                            observation_ids,
                            request_stamp: row.request_stamp,
                            results_stamp: row.results_stamp,
                            artifact_unavailable: row.artifact_unavailable,
                            artifact_conflict: row.artifact_conflict,
                        },
                    )
                });

            match (old_key, desired) {
                (None, None) => {
                    // Artifact-free proof or uncompacted/non-durable row with no
                    // cached directory target: zero target or uninstalled work.
                }
                (Some(old_key), None) => {
                    self.dir_key_by_run_id.remove(&run_id);
                    if let Some(old_target) = self.remove_target_for_dir_key(&old_key) {
                        let old_parent = Self::normalized_parent_dir(&old_target);
                        if self.uninstalled_run_ids.remove(&run_id)
                            && let Some(parent) = old_parent.as_ref()
                        {
                            self.remove_uninstalled_dir_ref(parent);
                        }
                        if let Some(parent) = old_parent {
                            self.reconcile_parent_dirs.insert(parent);
                        }
                    } else {
                        self.uninstalled_run_ids.remove(&run_id);
                    }
                    self.prune_run_ids.remove(&run_id);
                    membership_changed = true;
                }
                (Some(old_key), Some((new_key, new_target))) if old_key == new_key => {
                    let obs_changed = self.targets.get(&old_key).is_none_or(|existing| {
                        existing.observation_ids != new_target.observation_ids
                    });
                    if let Some(existing) = self.targets.get(&old_key) {
                        if obs_changed {
                            for obs_id in &existing.observation_ids {
                                if let Some(bucket) = self.by_observation_id.get_mut(obs_id) {
                                    bucket.remove(&old_key);
                                    if bucket.is_empty() {
                                        self.by_observation_id.remove(obs_id);
                                    }
                                }
                            }
                            for obs_id in &new_target.observation_ids {
                                self.by_observation_id
                                    .entry(obs_id.clone())
                                    .or_default()
                                    .insert(old_key.clone());
                            }
                        }
                    }
                    self.targets.insert(old_key, new_target);
                    if obs_changed && uninstalled_initialized {
                        self.reconcile_single_target_uninstalled(inner, &run_id);
                    }
                }
                (old_key, Some((new_key, new_target))) => {
                    if let Some(old_key) = old_key {
                        if let Some(old_target) = self.remove_target_for_dir_key(&old_key) {
                            let old_parent = Self::normalized_parent_dir(&old_target);
                            if self.uninstalled_run_ids.remove(&run_id)
                                && let Some(parent) = old_parent.as_ref()
                            {
                                self.remove_uninstalled_dir_ref(parent);
                            }
                            if let Some(parent) = old_parent {
                                self.reconcile_parent_dirs.insert(parent);
                            }
                        }
                    }
                    self.dir_key_by_run_id
                        .insert(run_id.clone(), new_key.clone());
                    self.insert_target_for_dir_key(new_key, new_target);
                    self.prune_run_ids.insert(run_id.clone());
                    if uninstalled_initialized {
                        self.reconcile_single_target_uninstalled(inner, &run_id);
                    }
                    membership_changed = true;
                }
            }
        }
        if membership_changed {
            self.membership_generation = self.membership_generation.saturating_add(1).max(1);
        }
        self.compacted_stamp = Some(compacted_stamp);
        self.compactions_durable_stamp = Some(compactions_durable_stamp);
        self.compacted_dirty = compacted_dirty;
        self.compactions_durable_dirty = compactions_durable_dirty;
        true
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
        let entries_dirty = inner.test_runs.entries.dirty_epoch();
        let registrations_dirty = inner.test_run_registrations.dirty_epoch();
        let observations_dirty = inner.test_run_observations.dirty_epoch();

        if self.targets.is_empty() {
            self.uninstalled_run_ids.clear();
            self.uninstalled_dir_counts.clear();
            self.uninstalled_dirs.clear();
            self.uninstalled_entries_stamp = Some(entries_stamp);
            self.uninstalled_registrations_stamp = Some(registrations_stamp);
            self.uninstalled_observations_stamp = Some(observations_stamp);
            self.uninstalled_entries_dirty = entries_dirty;
            self.uninstalled_registrations_dirty = registrations_dirty;
            self.uninstalled_observations_dirty = observations_dirty;
            return;
        }

        let initialized = self.uninstalled_entries_stamp.is_some()
            && self.uninstalled_registrations_stamp.is_some()
            && self.uninstalled_observations_stamp.is_some();

        if initialized {
            let mut candidate_run_ids = HashSet::new();
            let mut need_full_rebuild = false;

            if self.uninstalled_entries_stamp.as_ref() != Some(&entries_stamp) {
                match inner
                    .test_runs
                    .entries
                    .dirty_keys_since(self.uninstalled_entries_dirty)
                {
                    Ok(Some(keys)) => {
                        for run_id in keys {
                            if self.dir_key_by_run_id.contains_key(&run_id) {
                                candidate_run_ids.insert(run_id);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(()) => need_full_rebuild = true,
                }
            }

            if !need_full_rebuild
                && self.uninstalled_registrations_stamp.as_ref() != Some(&registrations_stamp)
            {
                match inner
                    .test_run_registrations
                    .dirty_keys_since(self.uninstalled_registrations_dirty)
                {
                    Ok(Some(keys)) => {
                        for run_id in keys {
                            if self.dir_key_by_run_id.contains_key(&run_id) {
                                candidate_run_ids.insert(run_id);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(()) => need_full_rebuild = true,
                }
            }

            if !need_full_rebuild
                && self.uninstalled_observations_stamp.as_ref() != Some(&observations_stamp)
            {
                match inner
                    .test_run_observations
                    .dirty_keys_since(self.uninstalled_observations_dirty)
                {
                    Ok(Some(keys)) => {
                        for obs_id in keys {
                            if let Some(dir_keys) = self.by_observation_id.get(&obs_id) {
                                for dir_key in dir_keys {
                                    if let Some(target) = self.targets.get(dir_key) {
                                        candidate_run_ids.insert(target.run_id.clone());
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(()) => need_full_rebuild = true,
                }
            }

            if !need_full_rebuild {
                for run_id in candidate_run_ids {
                    self.reconcile_single_target_uninstalled(inner, &run_id);
                }
                self.uninstalled_entries_stamp = Some(entries_stamp);
                self.uninstalled_registrations_stamp = Some(registrations_stamp);
                self.uninstalled_observations_stamp = Some(observations_stamp);
                self.uninstalled_entries_dirty = entries_dirty;
                self.uninstalled_registrations_dirty = registrations_dirty;
                self.uninstalled_observations_dirty = observations_dirty;
                return;
            }
        }

        let previous_uninstalled_run_ids = std::mem::take(&mut self.uninstalled_run_ids);
        self.uninstalled_dir_counts.clear();
        self.uninstalled_dirs.clear();
        {
            let mut mark_uninstalled = |run_id: &str| {
                if let Some(dir_key) = self.dir_key_by_run_id.get(run_id)
                    && self.uninstalled_run_ids.insert(run_id.to_owned())
                    && let Some(target) = self.targets.get(dir_key)
                    && let Some(parent) = Self::normalized_parent_dir(target)
                {
                    let count = self
                        .uninstalled_dir_counts
                        .entry(parent.clone())
                        .or_insert(0);
                    *count += 1;
                    if *count == 1 {
                        self.uninstalled_dirs.insert(parent);
                    }
                }
            };
            for entry in &inner.test_runs.entries {
                #[cfg(test)]
                TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|count| count.set(count.get() + 1));
                mark_uninstalled(&entry.summary.run_id);
            }
            if self.dir_key_by_run_id.len() <= inner.test_run_registrations.len() {
                let ids: Vec<String> = self
                    .dir_key_by_run_id
                    .keys()
                    .filter(|id| {
                        #[cfg(test)]
                        TEST_RUN_COMPACTED_UNINSTALLED_VISITS
                            .with(|count| count.set(count.get() + 1));
                        inner.test_run_registrations.contains_key(id.as_str())
                    })
                    .cloned()
                    .collect();
                for id in ids {
                    mark_uninstalled(&id);
                }
            } else {
                for id in inner.test_run_registrations.keys() {
                    #[cfg(test)]
                    TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|count| count.set(count.get() + 1));
                    mark_uninstalled(id);
                }
            }
            if !self.by_observation_id.is_empty() && !inner.test_run_observations.is_empty() {
                let mut obs_run_ids = Vec::new();
                if self.by_observation_id.len() <= inner.test_run_observations.len() {
                    for (obs_id, dir_keys) in &self.by_observation_id {
                        #[cfg(test)]
                        TEST_RUN_COMPACTED_UNINSTALLED_VISITS
                            .with(|count| count.set(count.get() + 1));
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
                        #[cfg(test)]
                        TEST_RUN_COMPACTED_UNINSTALLED_VISITS
                            .with(|count| count.set(count.get() + 1));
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
                && let Some(parent) = Self::normalized_parent_dir(target)
            {
                self.reconcile_parent_dirs.insert(parent);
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
        self.uninstalled_entries_dirty = entries_dirty;
        self.uninstalled_registrations_dirty = registrations_dirty;
        self.uninstalled_observations_dirty = observations_dirty;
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
        for row in inner.test_run_compacted.values() {
            if !row.compacted || row.summary.run_dir.is_empty() {
                continue;
            }
            if !inner
                .test_runs
                .compactions_durable
                .contains(&row.summary.run_id)
            {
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
                    .insert(key.clone());
            }
            let observation_ids: Vec<String> = row
                .observations
                .iter()
                .map(|obs| obs.execution_id.clone())
                .collect();
            self.dir_key_by_run_id
                .insert(row.summary.run_id.clone(), key.clone());
            self.audit_order.insert(key.clone());
            self.targets.insert(
                key,
                CompactedDirTarget {
                    run_id: row.summary.run_id.clone(),
                    run_dir: row.summary.run_dir.clone(),
                    observation_ids,
                    request_stamp: row.request_stamp,
                    results_stamp: row.results_stamp,
                    artifact_unavailable: row.artifact_unavailable,
                    artifact_conflict: row.artifact_conflict,
                },
            );
        }
        for (dir_key, target) in &self.targets {
            for obs_id in &target.observation_ids {
                self.by_observation_id
                    .entry(obs_id.clone())
                    .or_default()
                    .insert(dir_key.clone());
            }
        }
        if self.audit_order.is_empty() {
            self.audit_cursor = None;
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
        self.compacted_dirty = inner.test_run_compacted.dirty_epoch();
        self.compactions_durable_dirty = inner.test_runs.compactions_durable.dirty_epoch();
        self.uninstalled_entries_stamp = None;
        self.uninstalled_registrations_stamp = None;
        self.uninstalled_observations_stamp = None;
    }

    pub(crate) fn next_audit_batch(&mut self, budget: usize) -> Vec<String> {
        let total = self.audit_order.len();
        if total == 0 || budget == 0 {
            return Vec::new();
        }
        let take = budget.min(total);
        let mut batch = Vec::with_capacity(take);
        if let Some(cursor) = &self.audit_cursor {
            for key in self
                .audit_order
                .range((Bound::Excluded(cursor.clone()), Bound::Unbounded))
                .take(take)
            {
                batch.push(key.clone());
            }
        }
        if batch.len() < take {
            let remaining = take - batch.len();
            for key in self.audit_order.iter().take(remaining) {
                batch.push(key.clone());
            }
        }
        self.audit_cursor = batch.last().cloned();
        batch
    }
}
