// Reading the test launcher's run directories (docs/features/test-runs.md,
// slices 1 and 2). Owns Git common-directory discovery from the filesystem,
// run directory listing and directory stamps, bounded parsing of request.json and results.json, the
// host verdict for non-terminal runs (process liveness), run detail and the
// stage-log tail with canonical path containment. Never writes to a run
// directory and never decides passed or failed itself: those come from the
// launcher's terminal results.json. Does not own the index, the state
// snapshot or deltas (`index.rs`), or HTTP (`routes.rs`).

use crate::api::file_content_hash;
use crate::engram::source::{
    ENGRAM_SOURCE_COMMAND_BUDGET, ENGRAM_SOURCE_JSON_LIMIT, EngramSourceId,
};
use crate::host_reads::bounded_file_read::{
    file_metadata_is_link, read_bounded_file_versioned, same_file_entry,
};
use crate::native_test_completion;
use crate::paths::normalize_user_facing_path;
#[cfg(test)]
use crate::test_run::TEST_HISTORY_PARSED;
use crate::test_run::{
    TestRunCommittedInput, test_run_native_input, test_run_registration_identity,
};
use crate::test_run::{
    TestRunDetail, TestRunDiagnostics, TestRunLogTail, TestRunPreflight, TestRunPreset,
    TestRunStageDetail, TestRunStageState, TestRunStageSummary, TestRunState,
};
use crate::wire::ApiError;
use anyhow::Result;
use axum::http::StatusCode;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;
use std::{fs, io};

/// The most `request.json` or `results.json` bytes read for one run.
pub(crate) const TEST_RUN_JSON_MAX_BYTES: usize = 1024 * 1024;

/// Read the owner's complete value through the shared closed validator. A
/// missing, partial or oversized value is unavailable, including null/null.
pub(crate) fn test_run_source_id(value: Option<&Value>) -> Option<EngramSourceId> {
    let value = value?;
    if serde_json::to_vec(value).ok()?.len() > ENGRAM_SOURCE_JSON_LIMIT {
        return None;
    }
    let source: EngramSourceId = serde_json::from_value(value.clone()).ok()?;
    source
        .validate(std::time::Instant::now() + ENGRAM_SOURCE_COMMAND_BUDGET)
        .ok()?;
    Some(source)
}

pub(crate) fn test_run_source_endpoints(
    results: &Value,
) -> Option<(EngramSourceId, EngramSourceId)> {
    Some((
        test_run_source_id(results.get("sourceIdBefore"))?,
        test_run_source_id(results.get("sourceIdAfter"))?,
    ))
}

fn test_run_source_comparison(before: &EngramSourceId, after: &EngramSourceId) -> &'static str {
    match before.compare(after) {
        Some(true) => "matched",
        Some(false) => "mismatched",
        None => "incomparable",
    }
}

pub(crate) fn test_run_source_input_matches(request: &Value, results: &Value) -> bool {
    let Some(admitted) = test_run_source_id(request.get("sourceId")) else {
        return false;
    };
    test_run_source_endpoints(results).is_some_and(|(before, after)| {
        admitted.compare(&before) == Some(true) && before.compare(&after) == Some(true)
    })
}
/// A focused command in a summary keeps at most this many arguments...
const TEST_RUN_COMMAND_MAX_ITEMS: usize = 32;
/// ...and at most this many bytes in total.
const TEST_RUN_COMMAND_MAX_BYTES: usize = 512;
/// A summary's error text is cut to this many bytes.
const TEST_RUN_ERROR_MAX_BYTES: usize = 512;
/// The index keeps at most this many stages of a run.
pub(crate) const TEST_RUN_STAGES_MAX: usize = 64;
/// The longest identifier, session reference or timestamp the index accepts.
/// Identifiers are never cut, since a cut one could alias another: a run
/// whose run id or session reference is longer is not indexed, a stage with a
/// longer or invalid name is left out, and a longer timestamp reads as null.
pub(crate) const TEST_RUN_TEXT_MAX_BYTES: usize = 128;
/// The longest worktree or run directory path the index accepts; a run with
/// a longer one is not indexed.
pub(crate) const TEST_RUN_PATH_MAX_BYTES: usize = 4096;

/// Whether the index accepts a run directory's path: its displayed form fits
/// `TEST_RUN_PATH_MAX_BYTES`, so a card's core, which is never cut, stays
/// bounded.
pub(crate) fn test_run_dir_within_bounds(run_dir: &FsPath) -> bool {
    test_run_display_path(run_dir).len() <= TEST_RUN_PATH_MAX_BYTES
}

/// `text` when it is within `max` bytes; never a cut copy.
fn test_run_within(text: String, max: usize) -> Option<String> {
    (text.len() <= max).then_some(text)
}

/// A launcher stage name: what the log route accepts.
pub(crate) fn test_run_valid_stage_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= TEST_RUN_TEXT_MAX_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}
/// The default and largest stage-log tail served.
const TEST_RUN_LOG_TAIL_DEFAULT_BYTES: u64 = 64 * 1024;
const TEST_RUN_LOG_TAIL_MAX_BYTES: u64 = 1024 * 1024;

/// The size and modification time of a run file, which decide whether a
/// cached parse is still current.
pub(crate) type TestRunFileStamp = Option<(u64, std::time::SystemTime)>;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RUN_DIR_ENUMERATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_DIR_STATS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_FILE_STATS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_PATH_NORMALIZATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static TEST_RUN_READ_DIR_FAILURE_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_RUN_SYMLINK_METADATA_ERROR_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

const TEST_RUN_DIR_SETTLE_WINDOW: Duration = Duration::from_secs(2);

pub(crate) fn test_run_file_stamp(path: &FsPath) -> TestRunFileStamp {
    #[cfg(test)]
    TEST_RUN_FILE_STATS.with(|count| count.set(count.get() + 1));
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// The Git common directory of the repository holding `root`, found from the
/// filesystem alone, so a periodic rescan never starts a process: the nearest
/// `.git` directory, or a `.git` file's `gitdir:` target and that directory's
/// `commondir`.
pub(crate) fn test_runs_git_common_dir(root: &FsPath) -> Option<PathBuf> {
    // A removed project must not inherit its enclosing repository's runs.
    // Existing subdirectories still discover the repository they belong to.
    if !fs::metadata(root).ok()?.is_dir() {
        return None;
    }
    let mut current = Some(root);
    while let Some(directory) = current {
        let dot_git = directory.join(".git");
        match fs::metadata(&dot_git) {
            Ok(metadata) if metadata.is_dir() => return Some(dot_git),
            Ok(metadata) if metadata.is_file() => {
                let text = fs::read_to_string(&dot_git).ok()?;
                let gitdir = directory.join(text.trim().strip_prefix("gitdir:")?.trim());
                return Some(match fs::read_to_string(gitdir.join("commondir")) {
                    Ok(commondir) => gitdir.join(commondir.trim()),
                    Err(_) => gitdir,
                });
            }
            _ => current = directory.parent(),
        }
    }
    None
}

/// A directory's modification time, which changes when an entry is created,
/// removed or renamed in it. `None` when it cannot be read or does not exist,
/// so a directory that appears later reads as changed.
pub(crate) fn test_run_dir_stamp(dir: &FsPath) -> Option<std::time::SystemTime> {
    #[cfg(test)]
    TEST_RUN_DIR_STATS.with(|count| count.set(count.get() + 1));
    fs::metadata(dir).ok()?.modified().ok()
}

/// Maximum cold historical worktree `review-runs` directories probed per
/// steady-state background sweep tick so metadata ops stay O(1) bounded.
pub(crate) const TEST_RUN_COLD_DIR_SWEEP_BATCH: usize = 32;
/// Maximum unchanged-stamp directories re-enumerated across all repositories
/// per 60 s periodic audit tick so coarse-mtime same-tick discovery stays
/// bounded instead of re-enumerating `.git/worktrees`, main `review-runs`, hot
/// worktrees, and all 32 cold directories every minute.
pub(crate) const TEST_RUN_SAME_STAMP_REENUM_BUDGET: usize = 4;

/// Cached directory entries keyed by modification time. A cached listing is
/// only eligible for reuse if its stamp was ALREADY settled past the
/// timestamp-granularity window when `fs::read_dir` completed without error,
/// preventing coarse-timestamp same-bucket omissions or failed reads from
/// sticking in cache.
#[derive(Clone, Debug)]
pub(crate) struct TestRunCachedDirEntries {
    pub(crate) stamp: Option<std::time::SystemTime>,
    pub(crate) settled_when_enumerated: bool,
    pub(crate) entries: Vec<PathBuf>,
    /// Set to `TestRunCompactedTargetsCache::membership_generation` when every
    /// entry in this cached directory was confirmed installed-compacted during
    /// a scan, allowing skipped cold directories to avoid cloning historical
    /// compacted paths across status-only updates and live-run inserts.
    pub(crate) compacted_only_at_gen: Option<u64>,
}

/// Cached directory listings keyed by modification time so quiescent worktrees
/// and `review-runs` directories are not re-enumerated on every rescan.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunDirCache {
    pub(crate) worktrees: HashMap<PathBuf, TestRunCachedDirEntries>,
    /// O(1) membership index mirroring `worktrees[dir].entries` so partial
    /// active/periodic ticks intersect hot/reconciled directories without
    /// scanning or cloning every historical worktree path.
    pub(crate) worktree_sets: HashMap<PathBuf, HashSet<PathBuf>>,
    /// Sorted index of linked worktree `review-runs` directories currently
    /// present in `worktrees[dir].entries` whose `review_dirs` listing is
    /// settled (`settled_when_enumerated == true`), so cold same-stamp audit
    /// selection runs in O(log K + |hot| + budget) without walking empty,
    /// uncached, or unsettled historical worktrees.
    pub(crate) settled_worktree_review_dirs: HashMap<PathBuf, BTreeSet<PathBuf>>,
    pub(crate) review_dirs: HashMap<PathBuf, TestRunCachedDirEntries>,
    /// Bounded subset of `review_dirs` whose latest observed modification time
    /// fell within `TEST_RUN_HOT_REVIEW_DIR_WINDOW`, avoiding a linear walk of
    /// all cached historical `review_dirs` on every 2 s tick.
    pub(crate) recent_review_dirs: HashMap<PathBuf, std::time::SystemTime>,
    /// Round-robin cursor per `.git/worktrees` directory for bounded steady-state
    /// cold worktree sweeps.
    pub(crate) cold_sweep_cursors: HashMap<PathBuf, usize>,
    /// Independent path-ordered cursor per `.git/worktrees` directory for
    /// same-stamp priority audits (`.git/worktrees`, main `review-runs`, and
    /// hot linked worktrees) so hot worktrees never wait behind cold history.
    pub(crate) audit_priority_cursors: HashMap<PathBuf, Option<PathBuf>>,
    /// Independent path-ordered cursor per `.git/worktrees` directory for
    /// same-stamp cold linked worktree audits over
    /// `settled_worktree_review_dirs`, decoupled from `cold_sweep_cursors` so
    /// modulus alignment cannot skip slots.
    pub(crate) audit_cold_cursors: HashMap<PathBuf, Option<PathBuf>>,
    /// Per-repository alternation bit used when an odd same-stamp audit budget
    /// is split between non-empty priority and cold classes so neither class
    /// can starve even at a 1-slot leftover budget.
    pub(crate) audit_cold_first: HashMap<PathBuf, bool>,
    /// Round-robin repository cursor so the per-tick cold sweep budget
    /// (`TEST_RUN_COLD_DIR_SWEEP_BATCH`) is shared across all local repositories.
    pub(crate) repo_sweep_cursor: usize,
    /// Separate round-robin repository cursor for periodic equal-stamp bypass sweeps.
    pub(crate) audit_repo_sweep_cursor: usize,
    /// Cached `workdir -> ((dot_git_len, dot_git_mtime), linked worktree review-runs dir)`
    /// resolution so active rescans do not re-read `.git` and re-canonicalize on
    /// every 2 s tick, while retrying misses, noticing recreated worktrees, and
    /// pruning closed session workdirs.
    pub(crate) workdir_review_dirs: HashMap<String, ((u64, std::time::SystemTime), PathBuf)>,
    /// `.git/worktrees` directory stamps for which a registration-driven retry
    /// budget was exhausted after persistent `read_dir` failures. Kept separate
    /// from the last successful listing in `worktrees` so ordinary active ticks
    /// reuse known entries without repeated full repository walks while periodic
    /// sweeps, stamp changes, or fresh registrations still retry listing.
    pub(crate) failed_worktrees_stamps: HashMap<PathBuf, Option<std::time::SystemTime>>,
}

impl TestRunDirCache {
    pub(crate) fn is_known_review_dir(&self, dir: &FsPath, common_dirs: &HashSet<PathBuf>) -> bool {
        if let Some(parent) = dir.parent() {
            if dir.file_name().and_then(|name| name.to_str()) == Some("review-runs")
                && common_dirs.contains(parent)
            {
                return true;
            }
            if let Some(worktrees_dir) = parent.parent() {
                if self
                    .worktree_sets
                    .get(worktrees_dir)
                    .is_some_and(|set| set.contains(dir))
                {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn note_recent_review_dir(
        &mut self,
        review_dir: &FsPath,
        stamp: Option<std::time::SystemTime>,
        now: std::time::SystemTime,
        hot_window: Duration,
    ) {
        if !hot_window.is_zero()
            && let Some(modified) = stamp
            && now
                .duration_since(modified)
                .is_ok_and(|age| age < hot_window)
        {
            self.recent_review_dirs
                .insert(review_dir.to_path_buf(), modified);
        } else {
            self.recent_review_dirs.remove(review_dir);
        }
    }

    pub(crate) fn mark_review_dir_unsettled(&mut self, review_dir: &FsPath) {
        Self::mark_review_dir_unsettled_in(
            &mut self.review_dirs,
            &mut self.settled_worktree_review_dirs,
            review_dir,
        );
    }

    pub(crate) fn mark_review_dir_unsettled_in(
        review_dirs: &mut HashMap<PathBuf, TestRunCachedDirEntries>,
        settled_worktree_review_dirs: &mut HashMap<PathBuf, BTreeSet<PathBuf>>,
        review_dir: &FsPath,
    ) {
        if let Some(cached) = review_dirs.get_mut(review_dir) {
            cached.settled_when_enumerated = false;
        }
        if let Some(worktrees_dir) = review_dir.parent().and_then(|admin| admin.parent())
            && let Some(settled) = settled_worktree_review_dirs.get_mut(worktrees_dir)
        {
            settled.remove(review_dir);
        }
    }

    /// Evicts a single rejected or vanished run directory from its parent's
    /// cached listing so that if the path reappears before the next parent
    /// enumeration it is reported as newly added without re-probing siblings.
    pub(crate) fn evict_cached_run_entry_in(
        review_dirs: &mut HashMap<PathBuf, TestRunCachedDirEntries>,
        run_dir: &FsPath,
    ) {
        if let Some(parent) = run_dir.parent()
            && let Some(cached) = review_dirs.get_mut(parent)
        {
            cached.entries.retain(|entry| entry.as_path() != run_dir);
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_review_dir_settled_for_test(&mut self, review_dir: &FsPath) {
        if let Some(cached) = self.review_dirs.get_mut(review_dir) {
            cached.settled_when_enumerated = true;
            if let Some(worktrees_dir) = review_dir.parent().and_then(|admin| admin.parent())
                && self
                    .worktree_sets
                    .get(worktrees_dir)
                    .is_some_and(|set| set.contains(review_dir))
            {
                self.settled_worktree_review_dirs
                    .entry(worktrees_dir.to_path_buf())
                    .or_default()
                    .insert(review_dir.to_path_buf());
            }
        }
    }

    fn ensure_worktree_indexes(&mut self, worktrees: &FsPath) {
        let needs_set = !self.worktree_sets.contains_key(worktrees);
        let needs_settled = !self.settled_worktree_review_dirs.contains_key(worktrees);
        if !needs_set && !needs_settled {
            return;
        }
        let Some(cached) = self.worktrees.get(worktrees) else {
            return;
        };
        if needs_set {
            self.worktree_sets.insert(
                worktrees.to_path_buf(),
                cached.entries.iter().cloned().collect(),
            );
        }
        if needs_settled {
            let settled_dirs: BTreeSet<PathBuf> = cached
                .entries
                .iter()
                .filter(|dir| {
                    self.review_dirs
                        .get(*dir)
                        .is_some_and(|entry| entry.settled_when_enumerated)
                })
                .cloned()
                .collect();
            self.settled_worktree_review_dirs
                .insert(worktrees.to_path_buf(), settled_dirs);
        }
    }
}

/// Selects up to `limit` distinct cyclic successors strictly after `cursor`
/// (wrapping around to the smallest paths `<= cursor`) in one linear O(N * limit)
/// pass with O(limit) memory and zero full-input sort.
struct CyclicTopK {
    limit: usize,
    after: Vec<PathBuf>,
    wrap: Vec<PathBuf>,
}

impl CyclicTopK {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            after: Vec::with_capacity(limit),
            wrap: Vec::with_capacity(limit),
        }
    }

    fn insert_sorted(slot: &mut Vec<PathBuf>, limit: usize, path: PathBuf) {
        if limit == 0 {
            return;
        }
        if slot.len() == limit && slot.last().is_some_and(|last| path >= *last) {
            return;
        }
        match slot.binary_search(&path) {
            Ok(_) => {}
            Err(pos) => {
                if slot.len() == limit {
                    slot.pop();
                }
                slot.insert(pos, path);
            }
        }
    }

    fn push(&mut self, cursor: Option<&PathBuf>, path: PathBuf) {
        match cursor {
            Some(last) if &path <= last => Self::insert_sorted(&mut self.wrap, self.limit, path),
            _ => Self::insert_sorted(&mut self.after, self.limit, path),
        }
    }

    fn available_capped(&self) -> usize {
        (self.after.len() + self.wrap.len()).min(self.limit)
    }

    fn take(self, count: usize, cursor: &mut Option<PathBuf>) -> Vec<PathBuf> {
        if count == 0 {
            return Vec::new();
        }
        let selected: Vec<PathBuf> = self
            .after
            .into_iter()
            .chain(self.wrap)
            .take(count)
            .collect();
        if let Some(last) = selected.last() {
            *cursor = Some(last.clone());
        }
        selected
    }
}

fn split_same_stamp_audit_budget(
    budget: usize,
    priority_avail: usize,
    cold_avail: usize,
    cold_first: &mut bool,
) -> (usize, usize) {
    if budget == 0 || (priority_avail == 0 && cold_avail == 0) {
        return (0, 0);
    }
    if priority_avail == 0 {
        return (0, budget.min(cold_avail));
    }
    if cold_avail == 0 {
        return (budget.min(priority_avail), 0);
    }
    let (mut priority_quota, mut cold_quota) = if budget % 2 == 1 {
        let high = budget / 2 + 1;
        let low = budget / 2;
        let pair = if *cold_first {
            (low, high)
        } else {
            (high, low)
        };
        *cold_first = !*cold_first;
        pair
    } else {
        (budget / 2, budget / 2)
    };
    if priority_quota > priority_avail {
        let extra = priority_quota - priority_avail;
        priority_quota = priority_avail;
        cold_quota = (cold_quota + extra).min(cold_avail);
    } else if cold_quota > cold_avail {
        let extra = cold_quota - cold_avail;
        cold_quota = cold_avail;
        priority_quota = (priority_quota + extra).min(priority_avail);
    }
    (priority_quota, cold_quota)
}

fn select_after_cursor_btreeset(
    candidates: &BTreeSet<PathBuf>,
    cursor: &mut Option<PathBuf>,
    count: usize,
    mut include: impl FnMut(&FsPath) -> bool,
) -> Vec<PathBuf> {
    if count == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let mut selected = Vec::with_capacity(count);
    match cursor.as_ref() {
        Some(last) => {
            for path in candidates.range::<PathBuf, _>((Bound::Excluded(last), Bound::Unbounded)) {
                if include(path) {
                    selected.push(path.clone());
                    if selected.len() == count {
                        break;
                    }
                }
            }
            if selected.len() < count {
                for path in
                    candidates.range::<PathBuf, _>((Bound::Unbounded, Bound::Included(last)))
                {
                    if include(path) {
                        selected.push(path.clone());
                        if selected.len() == count {
                            break;
                        }
                    }
                }
            }
        }
        None => {
            for path in candidates {
                if include(path) {
                    selected.push(path.clone());
                    if selected.len() == count {
                        break;
                    }
                }
            }
        }
    }
    if let Some(last) = selected.last() {
        *cursor = Some(last.clone());
    }
    selected
}

pub(crate) struct TestRunDirectoryScan {
    pub(crate) runs: Vec<PathBuf>,
    /// Subset of `runs` produced by a live `fs::read_dir` during this scan
    /// (verified via `DirEntry::file_type().is_dir()` on this tick); cached
    /// listing paths are excluded so callers still verify symlink admission.
    pub(crate) freshly_enumerated_runs: HashSet<PathBuf>,
    /// Exact run directories added or removed relative to the previously cached
    /// listing of a re-enumerated `review-runs` directory (or all entries on
    /// first enumeration). Unchanged siblings remain governed by the rotating
    /// revalidation/audit budgets instead of being re-probed en masse.
    pub(crate) changed_run_dirs: HashSet<PathBuf>,
    pub(crate) re_enumerated_review_dirs: HashMap<PathBuf, Vec<PathBuf>>,
    pub(crate) visited_review_dirs: HashSet<PathBuf>,
    pub(crate) failed_review_dirs: HashSet<PathBuf>,
    pub(crate) worktrees_read_failed: bool,
    pub(crate) worktrees_stamp: Option<std::time::SystemTime>,
    pub(crate) removed_review_dirs: Vec<PathBuf>,
    pub(crate) cold_dirs_probed: usize,
    pub(crate) same_stamp_audited: usize,
    pub(crate) full_scan_performed: bool,
    pub(crate) active_partial_scan: bool,
    pub(crate) worktrees_dir: PathBuf,
    pub(crate) active_review_dirs: Vec<PathBuf>,
    pub(crate) tracked: Vec<(PathBuf, Option<std::time::SystemTime>)>,
    /// Subset of `tracked` that should always be probed in `test_run_tracked_dirs_changed`
    /// (the `.git/worktrees` dir, main `review-runs`, and hot worktree `review-runs`).
    pub(crate) hot_tracked: Vec<(PathBuf, Option<std::time::SystemTime>)>,
}

fn test_run_diff_dir_entries(
    prev_entries: Option<&[PathBuf]>,
    dir_runs: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    match prev_entries {
        None => (dir_runs.to_vec(), Vec::new()),
        Some(old) => {
            let old_set: HashSet<&PathBuf> = old.iter().collect();
            let new_set: HashSet<&PathBuf> = dir_runs.iter().collect();
            let added = dir_runs
                .iter()
                .filter(|run_dir| !old_set.contains(run_dir))
                .cloned()
                .collect();
            let removed = old
                .iter()
                .filter(|run_dir| !new_set.contains(run_dir))
                .cloned()
                .collect();
            (added, removed)
        }
    }
}

fn test_run_dir_stamp_settled(
    stamp: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> bool {
    let window = {
        #[cfg(test)]
        {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE
                .with(std::cell::Cell::get)
                .unwrap_or(TEST_RUN_DIR_SETTLE_WINDOW)
        }
        #[cfg(not(test))]
        {
            TEST_RUN_DIR_SETTLE_WINDOW
        }
    };
    stamp.is_some_and(|modified| {
        if window.is_zero() {
            now >= modified
        } else {
            now.duration_since(modified).is_ok_and(|age| age >= window)
        }
    })
}

/// Result of checking whether a `test-*` run directory is a real (non-symlink)
/// directory without following symlinks or junctions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestRunDirAdmission {
    /// Confirmed real (non-symlink) directory whose name starts with `test-`.
    Admitted,
    /// Confirmed absent, non-directory, symlink/junction, or non-`test-*` name.
    Rejected,
    /// Transient/inconclusive metadata lookup error (e.g. `PermissionDenied`):
    /// do not follow or read the path, and do not evict cached run state.
    Inconclusive,
}

/// Shared native-name prefix predicate for `test-*` run directories so live
/// enumeration, cached admission, and dirty-probe classification agree even
/// when a non-UTF-8 suffix follows the ASCII `test-` prefix on Unix.
pub(crate) fn test_run_has_dir_prefix(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"test-")
}

/// Exact directory-admission check matching `test_run_read_dir_complete`,
/// distinguishing definitive rejection from inconclusive metadata errors.
pub(crate) fn test_run_check_dir_admission(path: &FsPath) -> TestRunDirAdmission {
    let name_ok = path.file_name().is_some_and(test_run_has_dir_prefix);
    if !name_ok {
        return TestRunDirAdmission::Rejected;
    }
    #[cfg(test)]
    if TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| slot.borrow().as_deref() == Some(path)) {
        return TestRunDirAdmission::Inconclusive;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {
            TestRunDirAdmission::Admitted
        }
        Ok(_) => TestRunDirAdmission::Rejected,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            TestRunDirAdmission::Rejected
        }
        Err(_) => TestRunDirAdmission::Inconclusive,
    }
}

fn test_run_read_dir_complete(dir: &FsPath, filter_runs: bool) -> Option<Vec<PathBuf>> {
    #[cfg(test)]
    {
        TEST_RUN_DIR_ENUMERATIONS.with(|count| count.set(count.get() + 1));
        if TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| slot.borrow().as_deref() == Some(dir)) {
            return None;
        }
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        if filter_runs {
            let kind = entry.file_type().ok()?;
            if kind.is_dir() && test_run_has_dir_prefix(&entry.file_name()) {
                paths.push(entry.path());
            }
        } else {
            paths.push(entry.path().join("review-runs"));
        }
    }
    paths.sort();
    Some(paths)
}

/// Every run directory under a common directory: its own `review-runs` and
/// each linked worktree's, sorted so a duplicate run id resolves the same way
/// on every scan. Each directory listed here is recorded in `tracked` with its
/// modification time, taken before it is listed, so an entry created after
/// the listing changes the stamp: every `review-runs` directory, and the
/// `worktrees` directory, whose stamp changes when a linked worktree is added.
///
/// Reuses cached directory listings only when a complete `read_dir` succeeded
/// after the directory's modification time settled past the granularity
/// window, skips `read_dir` when a directory does not exist, and when
/// `hot_review_dirs` is supplied (fast active ticks while a run is running),
/// avoids re-statting quiescent worktrees on steady-state ticks and
/// `.git/worktrees` membership changes until the next full sweep.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn test_runs_directories_cached(
    common_dir: &FsPath,
    cache: &mut TestRunDirCache,
    now: std::time::SystemTime,
    hot_review_dirs: Option<&HashSet<PathBuf>>,
    full_scan_requested: bool,
    bypass_dir_cache: bool,
    cold_sweep_budget: Option<usize>,
    bypass_periodic_cache: bool,
    compacted_only_gen: Option<u64>,
    uninstalled_compacted_dirs: &HashSet<PathBuf>,
) -> TestRunDirectoryScan {
    let empty_reconcile = HashSet::new();
    let same_stamp_audit_budget =
        (bypass_periodic_cache && !full_scan_requested && !bypass_dir_cache)
            .then_some(TEST_RUN_SAME_STAMP_REENUM_BUDGET);
    test_runs_directories_cached_incremental(
        common_dir,
        cache,
        now,
        hot_review_dirs,
        full_scan_requested,
        bypass_dir_cache,
        cold_sweep_budget,
        bypass_periodic_cache,
        same_stamp_audit_budget,
        compacted_only_gen,
        uninstalled_compacted_dirs,
        false,
        &empty_reconcile,
        Duration::ZERO,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn test_runs_directories_cached_incremental(
    common_dir: &FsPath,
    cache: &mut TestRunDirCache,
    now: std::time::SystemTime,
    hot_review_dirs: Option<&HashSet<PathBuf>>,
    full_scan_requested: bool,
    bypass_dir_cache: bool,
    cold_sweep_budget: Option<usize>,
    bypass_periodic_cache: bool,
    same_stamp_audit_budget: Option<usize>,
    compacted_only_gen: Option<u64>,
    uninstalled_compacted_dirs: &HashSet<PathBuf>,
    incremental_skip_unchanged: bool,
    reconcile_review_dirs: &HashSet<PathBuf>,
    hot_window: Duration,
) -> TestRunDirectoryScan {
    let main_review_dir = common_dir.join("review-runs");
    let worktrees = common_dir.join("worktrees");
    let worktrees_stamp = test_run_dir_stamp(&worktrees);
    let mut tracked = vec![(worktrees.clone(), worktrees_stamp)];
    let mut hot_tracked = vec![(worktrees.clone(), worktrees_stamp)];

    let mut changed_run_dirs = HashSet::new();
    let mut re_enumerated_review_dirs = HashMap::new();
    let (worktrees_stamp_matches, worktrees_settled) = match cache.worktrees.get(&worktrees) {
        Some(cached) => (
            cached.stamp == worktrees_stamp,
            cached.settled_when_enumerated,
        ),
        None => (false, false),
    };
    let bounded_same_stamp_audit = bypass_periodic_cache
        && !bypass_dir_cache
        && !full_scan_requested
        && cold_sweep_budget.is_some()
        && same_stamp_audit_budget.is_some();
    let mut same_stamp_review_dirs = HashSet::<PathBuf>::new();
    let mut worktrees_same_stamp_audit = false;
    let mut same_stamp_cold_quota = 0usize;
    let mut same_stamp_audited = 0usize;
    if bounded_same_stamp_audit {
        cache.ensure_worktree_indexes(&worktrees);
        let budget = same_stamp_audit_budget.unwrap_or(0);
        let cold_probe_allowance = cold_sweep_budget.unwrap_or(0);
        if budget > 0 {
            let priority_cursor_ref = cache
                .audit_priority_cursors
                .get(&worktrees)
                .and_then(|cursor| cursor.as_ref());
            let mut priority_window = CyclicTopK::new(budget);
            if worktrees_stamp.is_some() && worktrees_stamp_matches && worktrees_settled {
                priority_window.push(priority_cursor_ref, worktrees.clone());
            }
            if cache
                .review_dirs
                .get(&main_review_dir)
                .is_some_and(|cached| cached.settled_when_enumerated)
            {
                priority_window.push(priority_cursor_ref, main_review_dir.clone());
            }
            if let (Some(hot), Some(worktree_set)) =
                (hot_review_dirs, cache.worktree_sets.get(&worktrees))
            {
                for dir in hot {
                    if worktree_set.contains(dir)
                        && cache
                            .review_dirs
                            .get(dir)
                            .is_some_and(|cached| cached.settled_when_enumerated)
                    {
                        priority_window.push(priority_cursor_ref, dir.clone());
                    }
                }
            }

            let cold_limit = budget.min(cold_probe_allowance);
            let mut cold_avail_capped = 0usize;
            if cold_limit > 0
                && let Some(settled_cold) = cache.settled_worktree_review_dirs.get(&worktrees)
            {
                for dir in settled_cold {
                    if !hot_review_dirs.is_some_and(|hot| hot.contains(dir)) {
                        cold_avail_capped += 1;
                        if cold_avail_capped == cold_limit {
                            break;
                        }
                    }
                }
            }

            let cold_first = cache
                .audit_cold_first
                .entry(worktrees.clone())
                .or_insert(false);
            let (priority_quota, cold_quota) = split_same_stamp_audit_budget(
                budget,
                priority_window.available_capped(),
                cold_avail_capped,
                cold_first,
            );
            same_stamp_cold_quota = cold_quota;
            let priority_cursor = cache
                .audit_priority_cursors
                .entry(worktrees.clone())
                .or_insert(None);
            for dir in priority_window.take(priority_quota, priority_cursor) {
                if dir == worktrees {
                    worktrees_same_stamp_audit = true;
                } else {
                    same_stamp_review_dirs.insert(dir);
                }
            }
        }
    }

    let exhausted_same_stamp = !bypass_dir_cache
        && !bypass_periodic_cache
        && !full_scan_requested
        && cold_sweep_budget == Some(0)
        && cache
            .failed_worktrees_stamps
            .get(&worktrees)
            .is_some_and(|failed_stamp| *failed_stamp == worktrees_stamp);
    let bypass_worktrees_for_periodic =
        bypass_periodic_cache && (!bounded_same_stamp_audit || worktrees_same_stamp_audit);
    let worktrees_reused = (!bypass_dir_cache
        && !bypass_worktrees_for_periodic
        && worktrees_stamp_matches
        && worktrees_settled)
        || exhausted_same_stamp;

    let had_cached_worktrees = cache.worktrees.contains_key(&worktrees);
    let mut worktrees_read_failed = false;
    let mut newly_discovered_worktree_dirs = HashSet::<PathBuf>::new();
    let mut removed_review_dirs = Vec::<PathBuf>::new();
    if !worktrees_reused {
        if worktrees_stamp.is_none() {
            cache.failed_worktrees_stamps.remove(&worktrees);
            if let Some(previous) = cache.worktrees.get(&worktrees) {
                for old_dir in &previous.entries {
                    removed_review_dirs.push(old_dir.clone());
                    cache.recent_review_dirs.remove(old_dir);
                    cache.review_dirs.remove(old_dir);
                }
            }
            cache
                .worktree_sets
                .insert(worktrees.clone(), HashSet::new());
            cache
                .settled_worktree_review_dirs
                .insert(worktrees.clone(), BTreeSet::new());
            cache.worktrees.insert(
                worktrees.clone(),
                TestRunCachedDirEntries {
                    stamp: None,
                    settled_when_enumerated: true,
                    entries: Vec::new(),
                    compacted_only_at_gen: None,
                },
            );
        } else {
            if worktrees_same_stamp_audit {
                same_stamp_audited += 1;
            }
            let settled_now = test_run_dir_stamp_settled(worktrees_stamp, now);
            match test_run_read_dir_complete(&worktrees, false) {
                Some(discovered) => {
                    cache.failed_worktrees_stamps.remove(&worktrees);
                    let discovered_set: HashSet<PathBuf> = discovered.iter().cloned().collect();
                    if let Some(previous) = cache.worktrees.get(&worktrees) {
                        let previous_set = cache.worktree_sets.get(&worktrees);
                        let settled_cold = cache.settled_worktree_review_dirs.get_mut(&worktrees);
                        let mut removed_for_index = Vec::new();
                        for old_dir in &previous.entries {
                            if !discovered_set.contains(old_dir) {
                                removed_review_dirs.push(old_dir.clone());
                                removed_for_index.push(old_dir.clone());
                                cache.recent_review_dirs.remove(old_dir);
                                cache.review_dirs.remove(old_dir);
                            }
                        }
                        if let Some(settled_cold) = settled_cold {
                            for old_dir in &removed_for_index {
                                settled_cold.remove(old_dir);
                            }
                        }
                        for new_dir in &discovered {
                            let existed = previous_set.is_some_and(|set| set.contains(new_dir))
                                || (previous_set.is_none()
                                    && previous.entries.binary_search(new_dir).is_ok());
                            if !existed {
                                newly_discovered_worktree_dirs.insert(new_dir.clone());
                            }
                        }
                    }
                    cache
                        .worktree_sets
                        .insert(worktrees.clone(), discovered_set);
                    cache
                        .settled_worktree_review_dirs
                        .entry(worktrees.clone())
                        .or_insert_with(|| {
                            discovered
                                .iter()
                                .filter(|dir| {
                                    cache
                                        .review_dirs
                                        .get(*dir)
                                        .is_some_and(|entry| entry.settled_when_enumerated)
                                })
                                .cloned()
                                .collect()
                        });
                    cache.worktrees.insert(
                        worktrees.clone(),
                        TestRunCachedDirEntries {
                            stamp: worktrees_stamp,
                            settled_when_enumerated: settled_now,
                            entries: discovered,
                            compacted_only_at_gen: None,
                        },
                    );
                }
                None => {
                    // Transient enumeration error: do not cache as authoritative
                    // and do not evict previously known worktrees; retry next scan.
                    worktrees_read_failed = true;
                    if let Some(cached) = cache.worktrees.get_mut(&worktrees) {
                        cached.settled_when_enumerated = false;
                    }
                }
            }
        }
    } else {
        cache.ensure_worktree_indexes(&worktrees);
    }

    // If a full scan or cache bypass was requested, or `.git/worktrees` was
    // never cached before (so no prior membership exists for incremental
    // diffing), do a full review-dir check for this repo. When a cached
    // `.git/worktrees` listing already exists, a `.git/worktrees` mtime change
    // has already been diffed into `newly_discovered_worktree_dirs` and
    // `removed_review_dirs`, so keep a bounded partial scan (probing only
    // newly discovered worktrees, hot dirs, and the normal bounded cold-sweep
    // batch). Likewise, a transient `read_dir` error with a prior cached
    // listing keeps the last complete membership for a bounded partial scan
    // while leaving `.git/worktrees` unsettled so later scans retry until
    // recovery.
    let full_repo_scan = full_scan_requested
        || bypass_dir_cache
        || (!had_cached_worktrees && !exhausted_same_stamp)
        || cold_sweep_budget.is_none();

    // Select a bounded round-robin slice of cold worktrees for steady-state
    // periodic sweeps so filesystem stats stay O(1) bounded as total historical
    // worktrees grow.
    let mut cold_batch = HashSet::<PathBuf>::new();
    let mut cold_dirs_probed = 0usize;
    if !full_repo_scan {
        cold_batch.extend(newly_discovered_worktree_dirs);
        let cold_audit_quota = same_stamp_cold_quota.min(cold_sweep_budget.unwrap_or(0));
        if bounded_same_stamp_audit && cold_audit_quota > 0 {
            let selected_cold = if let Some(settled_cold) =
                cache.settled_worktree_review_dirs.get(&worktrees)
            {
                let cold_cursor = cache
                    .audit_cold_cursors
                    .entry(worktrees.clone())
                    .or_insert(None);
                select_after_cursor_btreeset(settled_cold, cold_cursor, cold_audit_quota, |dir| {
                    !hot_review_dirs.is_some_and(|hot| hot.contains(dir))
                })
            } else {
                Vec::new()
            };
            for dir in selected_cold {
                same_stamp_review_dirs.insert(dir.clone());
                if cold_batch.insert(dir) {
                    cold_dirs_probed += 1;
                }
            }
        }
        if let Some(budget) = cold_sweep_budget
            .map(|budget| budget.saturating_sub(cold_dirs_probed))
            .filter(|budget| *budget > 0)
        {
            let total = cache
                .worktrees
                .get(&worktrees)
                .map_or(0, |cached| cached.entries.len());
            if total > 0 {
                let cursor = cache
                    .cold_sweep_cursors
                    .entry(worktrees.clone())
                    .or_insert(0);
                if *cursor >= total {
                    *cursor = 0;
                }
                let entries = &cache.worktrees[&worktrees].entries;
                let mut checked = 0usize;
                let mut scanned_slots = 0usize;
                while checked < budget && scanned_slots < total {
                    let idx = (*cursor + scanned_slots) % total;
                    scanned_slots += 1;
                    let candidate = &entries[idx];
                    let is_hot = hot_review_dirs.is_some_and(|hot| hot.contains(candidate));
                    if !is_hot && cold_batch.insert(candidate.clone()) {
                        checked += 1;
                    }
                }
                *cursor = (*cursor + scanned_slots) % total;
                cold_dirs_probed += checked;
            }
        }
    }

    let skip_unchanged_dirs = incremental_skip_unchanged && !full_repo_scan;
    let mut runs = Vec::new();
    let mut freshly_enumerated_runs = HashSet::new();
    let mut visited_review_dirs = HashSet::new();
    let mut failed_review_dirs = HashSet::new();
    let mut all_visited = !worktrees_read_failed;
    let mut active_review_dirs = Vec::new();

    let dirs_to_iterate: Vec<PathBuf> = if skip_unchanged_dirs {
        // O(hot + cold_batch + reconcile) instead of O(all historical worktrees).
        let total_worktrees = cache
            .worktrees
            .get(&worktrees)
            .map_or(0, |cached| cached.entries.len());
        let worktree_set = cache.worktree_sets.get(&worktrees);
        let mut selected = Vec::with_capacity(
            1 + cold_batch.len()
                + hot_review_dirs.map_or(0, HashSet::len)
                + reconcile_review_dirs.len(),
        );
        let mut seen = HashSet::new();
        if seen.insert(main_review_dir.clone()) {
            selected.push(main_review_dir.clone());
        }
        if let Some(hot) = hot_review_dirs {
            for dir in hot {
                if worktree_set.is_some_and(|set| set.contains(dir)) && seen.insert(dir.clone()) {
                    selected.push(dir.clone());
                }
            }
        }
        for dir in &cold_batch {
            if seen.insert(dir.clone()) {
                selected.push(dir.clone());
            }
        }
        for dir in reconcile_review_dirs {
            if (dir == &main_review_dir || worktree_set.is_some_and(|set| set.contains(dir)))
                && seen.insert(dir.clone())
            {
                selected.push(dir.clone());
            }
        }
        if selected.len() < 1 + total_worktrees {
            all_visited = false;
        }
        selected.sort();
        selected
    } else {
        let worktree_entries = cache
            .worktrees
            .get(&worktrees)
            .map(|cached| cached.entries.as_slice())
            .unwrap_or(&[]);
        let mut review_dirs = Vec::with_capacity(1 + worktree_entries.len());
        review_dirs.push(main_review_dir.clone());
        review_dirs.extend(worktree_entries.iter().cloned());
        if full_repo_scan {
            active_review_dirs = review_dirs.clone();
        }
        review_dirs
    };

    for review_dir in &dirs_to_iterate {
        let is_main = review_dir == &main_review_dir;
        let is_hot = is_main || hot_review_dirs.is_some_and(|hot| hot.contains(review_dir));
        let in_cold_batch = !is_hot && cold_batch.contains(review_dir);
        let is_reconcile = reconcile_review_dirs.contains(review_dir);
        let dir_has_uninstalled_compacted = uninstalled_compacted_dirs.contains(review_dir);
        if dir_has_uninstalled_compacted {
            if let Some(cached) = cache.review_dirs.get_mut(review_dir) {
                cached.compacted_only_at_gen = None;
            }
        }
        if !full_repo_scan && !is_hot && !in_cold_batch && !is_reconcile {
            all_visited = false;
            if let Some(cached) = cache.review_dirs.get(review_dir) {
                let skip_compacted_only = !dir_has_uninstalled_compacted
                    && compacted_only_gen.is_some()
                    && cached.compacted_only_at_gen == compacted_only_gen;
                if !skip_compacted_only {
                    runs.extend(cached.entries.iter().cloned());
                }
            }
            continue;
        }

        visited_review_dirs.insert(review_dir.clone());
        let stamp = test_run_dir_stamp(review_dir);
        tracked.push((review_dir.clone(), stamp));
        if is_hot {
            hot_tracked.push((review_dir.clone(), stamp));
        }
        if stamp.is_none() {
            cache.recent_review_dirs.remove(review_dir);
            if !is_main
                && let Some(settled_cold) = cache.settled_worktree_review_dirs.get_mut(&worktrees)
            {
                settled_cold.remove(review_dir);
            }
            if cache.review_dirs.remove(review_dir).is_some() {
                removed_review_dirs.push(review_dir.clone());
            }
            continue;
        }
        cache.note_recent_review_dir(review_dir, stamp, now, hot_window);

        let selected_for_same_stamp = same_stamp_review_dirs.contains(review_dir);
        let bypass_this_dir = bypass_dir_cache
            || (bypass_periodic_cache && (!bounded_same_stamp_audit || selected_for_same_stamp));
        let (stamp_matches, was_settled, cache_hit_handled) =
            match cache.review_dirs.get(review_dir) {
                Some(cached) => {
                    let matches = cached.stamp == stamp;
                    if !bypass_this_dir && matches && cached.settled_when_enumerated {
                        if !skip_unchanged_dirs || is_reconcile {
                            let skip_compacted_only = !full_repo_scan
                                && !is_reconcile
                                && !dir_has_uninstalled_compacted
                                && compacted_only_gen.is_some()
                                && cached.compacted_only_at_gen == compacted_only_gen;
                            if !skip_compacted_only {
                                runs.extend(cached.entries.iter().cloned());
                                if is_reconcile {
                                    re_enumerated_review_dirs
                                        .insert(review_dir.clone(), cached.entries.clone());
                                }
                            }
                        }
                        (true, true, true)
                    } else {
                        (matches, cached.settled_when_enumerated, false)
                    }
                }
                None => (false, false, false),
            };
        if cache_hit_handled {
            continue;
        }
        if bounded_same_stamp_audit && selected_for_same_stamp && stamp_matches && was_settled {
            same_stamp_audited += 1;
        }

        let settled_now = test_run_dir_stamp_settled(stamp, now);
        match test_run_read_dir_complete(review_dir, true) {
            Some(dir_runs) => {
                let prev_entries = cache.review_dirs.get(review_dir).map(|old| &old.entries);
                let entries_changed = prev_entries.is_none_or(|old| *old != dir_runs);
                let dir_changed = !stamp_matches || entries_changed;
                if !skip_unchanged_dirs || is_reconcile {
                    runs.extend(dir_runs.iter().cloned());
                    freshly_enumerated_runs.extend(dir_runs.iter().cloned());
                    if skip_unchanged_dirs {
                        re_enumerated_review_dirs.insert(review_dir.clone(), dir_runs.clone());
                    }
                    if dir_changed {
                        let (added, removed) =
                            test_run_diff_dir_entries(prev_entries.map(Vec::as_slice), &dir_runs);
                        changed_run_dirs.extend(added);
                        changed_run_dirs.extend(removed);
                    }
                } else if dir_changed {
                    re_enumerated_review_dirs.insert(review_dir.clone(), dir_runs.clone());
                    let (added, removed) =
                        test_run_diff_dir_entries(prev_entries.map(Vec::as_slice), &dir_runs);
                    for run_dir in added {
                        runs.push(run_dir.clone());
                        freshly_enumerated_runs.insert(run_dir.clone());
                        changed_run_dirs.insert(run_dir);
                    }
                    changed_run_dirs.extend(removed);
                }
                cache.review_dirs.insert(
                    review_dir.clone(),
                    TestRunCachedDirEntries {
                        stamp,
                        settled_when_enumerated: settled_now,
                        entries: dir_runs,
                        compacted_only_at_gen: None,
                    },
                );
                if !is_main {
                    if settled_now {
                        cache
                            .settled_worktree_review_dirs
                            .entry(worktrees.clone())
                            .or_default()
                            .insert(review_dir.clone());
                    } else if let Some(settled_cold) =
                        cache.settled_worktree_review_dirs.get_mut(&worktrees)
                    {
                        settled_cold.remove(review_dir);
                    }
                }
            }
            None => {
                // Failed or partial read_dir: never cache as empty or settled.
                // Preserve any previously known entries for this pass and retry
                // on the next scan.
                failed_review_dirs.insert(review_dir.clone());
                if !is_main
                    && let Some(settled_cold) =
                        cache.settled_worktree_review_dirs.get_mut(&worktrees)
                {
                    settled_cold.remove(review_dir);
                }
                if let Some(cached) = cache.review_dirs.get_mut(review_dir) {
                    cached.settled_when_enumerated = false;
                    cached.compacted_only_at_gen = None;
                    if !skip_unchanged_dirs {
                        runs.extend(cached.entries.iter().cloned());
                    }
                }
            }
        }
    }

    runs.sort();
    TestRunDirectoryScan {
        runs,
        freshly_enumerated_runs,
        changed_run_dirs,
        re_enumerated_review_dirs,
        visited_review_dirs,
        failed_review_dirs,
        worktrees_read_failed,
        worktrees_stamp,
        removed_review_dirs,
        cold_dirs_probed,
        same_stamp_audited,
        full_scan_performed: full_repo_scan && !worktrees_read_failed && all_visited,
        active_partial_scan: !full_repo_scan,
        worktrees_dir: worktrees,
        active_review_dirs,
        tracked,
        hot_tracked,
    }
}

/// Display/discovery key only, never a native locator fence: forward slashes,
/// no trailing slash, no Windows
/// verbatim prefix, and lower case on Windows, whose paths ignore case.
pub(crate) fn test_run_path_key(path: &str) -> String {
    #[cfg(test)]
    TEST_RUN_PATH_NORMALIZATIONS.with(|count| count.set(count.get() + 1));
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/");
    let path = path.trim_end_matches('/').to_owned();
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }
}

/// User-facing path; Windows uses forward slashes and no verbatim prefix.
/// Unix literal backslashes remain part of the filename.
pub(crate) fn test_run_display_path(path: &FsPath) -> String {
    let path = normalize_user_facing_path(path);
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        text.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        text.into_owned()
    }
}

// Native bytes, not display text, fence identity. Called only on canonical
// paths; canonicalization and artifact reads remain outside StateInner.
pub(crate) fn test_run_native_path_key(path: &FsPath) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        digest.update(path.as_os_str().as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for word in path.as_os_str().encode_wide() {
            digest.update(word.to_le_bytes());
        }
    }
    format!("{:x}", digest.finalize())
}

pub(crate) fn test_run_locator_identity(path: &FsPath) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|path| test_run_native_path_key(&path))
}

pub(crate) fn test_run_truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// One read of a run's JSON file.
pub(crate) enum TestRunJson {
    /// The parsed file, the digest of the bytes it was parsed from, and the
    /// stamp of the file version those bytes came from. A stamp taken before
    /// or after the read can belong to another version when the launcher
    /// replaces the file in between; this one cannot.
    Parsed(Value, String, TestRunFileStamp),
    /// The file does not exist.
    Missing,
    /// The file could not be read whole: the launcher replaced it during the
    /// read, or the filesystem refused it. Carries a version and OS error
    /// only for an access or I/O failure on an unchanged regular file.
    Failed(Option<(fs::Metadata, i32)>),
    /// The file was read whole, at the version this stamp names, and its
    /// content does not parse. The same bytes fail the same way until the
    /// file changes.
    Malformed(TestRunFileStamp, String),
    /// The file is larger than TermAl reads. Unlike a failed read this is
    /// not a race, so retrying cannot help until the file changes.
    TooLarge,
}

pub(crate) fn test_run_read_json(path: &FsPath) -> TestRunJson {
    test_run_read_json_with(path, read_bounded_file_versioned)
}

pub(crate) fn test_run_read_json_with(
    path: &FsPath,
    read: impl FnOnce(&FsPath, usize) -> Result<(Vec<u8>, fs::Metadata)>,
) -> TestRunJson {
    let before = fs::symlink_metadata(path).ok();
    if before
        .as_ref()
        .is_some_and(|metadata| metadata.len() > TEST_RUN_JSON_MAX_BYTES as u64)
    {
        return TestRunJson::TooLarge;
    }
    match read(path, TEST_RUN_JSON_MAX_BYTES) {
        Ok((bytes, version)) => {
            let stamp = version
                .modified()
                .ok()
                .map(|modified| (version.len(), modified));
            match serde_json::from_slice(&bytes) {
                Ok(value) => TestRunJson::Parsed(value, file_content_hash(&bytes), stamp),
                Err(_) => TestRunJson::Malformed(stamp, file_content_hash(&bytes)),
            }
        }
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) =>
        {
            TestRunJson::Missing
        }
        Err(err) => TestRunJson::Failed(err.downcast_ref::<io::Error>().and_then(|err| {
            let code = err.raw_os_error()?;
            // Sharing violations, changed entries and other ambiguous errors
            // stay retryable. Only a stable access or I/O failure is evidence.
            #[cfg(windows)]
            let stable_error = matches!(
                code as u32,
                windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED
                    | windows_sys::Win32::Foundation::ERROR_IO_DEVICE
            );
            #[cfg(not(windows))]
            let stable_error = matches!(code, libc::EACCES | libc::EPERM | libc::EIO);
            let before = before?;
            (stable_error
                && before.is_file()
                && !file_metadata_is_link(&before)
                && fs::symlink_metadata(path).is_ok_and(|after| same_file_entry(&before, &after)))
            .then_some((before, code))
        })),
    }
}

/// JavaScript truthiness, as the launcher's `Boolean(value)` judges it.
fn test_run_js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// The launcher's `Number.isInteger(value)`.
fn test_run_js_integer(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
}

/// `Passed` or `Failed` for terminal results, `None` otherwise.
pub(crate) fn test_run_terminal_state(results: &Value) -> Option<TestRunState> {
    test_run_results_are_terminal(results).then(|| {
        match results.get("state").and_then(Value::as_str) {
            Some("passed") => TestRunState::Passed,
            _ => TestRunState::Failed,
        }
    })
}

/// The launcher's `isTerminal(result)`.
pub(crate) fn test_run_results_are_terminal(results: &Value) -> bool {
    matches!(
        results.get("state").and_then(Value::as_str),
        Some("passed" | "failed")
    ) && results.get("ended").is_some_and(test_run_js_truthy)
        && results.get("exitCode").is_some_and(test_run_js_integer)
}

pub(crate) fn test_run_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub(crate) fn test_run_argv(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// A positive pid, or nothing: a missing or non-positive pid names no process.
fn test_run_pid(value: &Value, key: &str) -> Option<u32> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
}

/// Fixed-size diagnostics from the same bounded results read as the index.
/// Counts include every entry, including unnamed/unknown entries; unlike the
/// stage summary they are not limited to the first 64 valid stage names.
#[derive(Clone, Debug)]
pub(crate) struct TestRunWaitEvidence {
    pub(crate) stages: Option<[usize; 6]>,
    pub(crate) preflight: Option<[usize; 6]>,
    pub(crate) source_comparison: &'static str,
}

impl TestRunWaitEvidence {
    pub(crate) fn from_results(results: &Value) -> Self {
        let totals = |key: &str, infer_code: bool| {
            results.get(key).and_then(Value::as_array).map(|items| {
                let mut counts = [0; 6];
                for item in items {
                    let state = item.get("state").and_then(Value::as_str);
                    let bucket = if item.get("interrupted").and_then(Value::as_bool) == Some(true) {
                        2
                    } else {
                        match state {
                            Some("passed") => 0,
                            Some("failed") => 1,
                            Some("interrupted") => 2,
                            Some("running") => 3,
                            Some("unrun") => 4,
                            None if infer_code && item.get("state").is_none() => {
                                match item.get("code").and_then(Value::as_i64) {
                                    Some(0) => 0,
                                    Some(_) => 1,
                                    None => 5,
                                }
                            }
                            _ => 5,
                        }
                    };
                    counts[bucket] += 1;
                }
                counts
            })
        };
        let source_comparison = match test_run_source_endpoints(results) {
            Some((before, after)) => test_run_source_comparison(&before, &after),
            _ => "unknown",
        };
        Self {
            stages: totals("stages", false),
            preflight: totals("preflight", true),
            source_comparison,
        }
    }

    /// Admission reserves the largest numeric representation, even for a run
    /// with no published results yet. Actual counts are bounded by the JSON cap.
    pub(crate) fn mandatory_bound() -> Self {
        Self {
            stages: Some([usize::MAX; 6]),
            preflight: Some([usize::MAX; 6]),
            source_comparison: "incomparable",
        }
    }
}

/// What the index keeps of a run's `results.json`: the summary fields, each
/// bounded, and never the parsed file. The detail and log routes read the
/// file afresh. What is kept per run is bounded, listed or not; the total
/// grows with the number of run directories.
#[derive(Clone, Debug)]
pub(crate) struct TestRunResultsExtract {
    /// A terminal failure can outlive the command owner while its child
    /// continues writing. Keep this independent of the displayed verdict.
    pub(crate) plain_worker_finished: bool,
    pub(crate) wait_evidence: TestRunWaitEvidence,
    /// Optional facts projected during this same bounded native results read.
    /// They carry no source/credit qualification or new measurement.
    pub(crate) native_input: native_test_completion::Input,
    /// The digest of the bytes this extract was read from (`detailVersion`).
    pub(crate) digest: String,
    /// `Passed` or `Failed` when the results are terminal.
    pub(crate) terminal_state: Option<TestRunState>,
    /// The first `TEST_RUN_STAGES_MAX` stages with valid names.
    pub(crate) stages: Vec<TestRunStageSummary>,
    /// The running stage, found among all stages, not only the kept ones.
    pub(crate) current_stage: Option<String>,
    pub(crate) interrupted: bool,
    pub(crate) ended: Option<String>,
    pub(crate) exit_code: Option<i64>,
    pub(crate) error: Option<String>,
    /// Whether `error` is shorter than the results.json error, so a card can
    /// say its error was cut (slice 2).
    pub(crate) error_truncated: bool,
    pub(crate) pid: Option<u32>,
    pub(crate) heartbeat: Option<TestRunHeartbeat>,
    pub(crate) started: Option<String>,
}

// A POSIX owner may start a child before the launcher records processOwner.
// A failed command with no pid is therefore still a possible writer.
fn focused_cleanup_confirmed(results: &Value) -> bool {
    fn confirmed(entry: &Value) -> bool {
        if let Some(cleanup) = entry.get("cleanup") {
            return cleanup.get("state").and_then(Value::as_str) == Some("reaped");
        }
        entry.get("state").and_then(Value::as_str) == Some("unrun")
            && entry.get("processOwner").is_none()
            && entry.get("pid").is_none()
            && entry.get("code").is_none()
    }

    let Some([stage]) = results
        .get("stages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return false;
    };
    stage.get("name").and_then(Value::as_str) == Some("focused")
        && results.get("reason").and_then(Value::as_str) != Some("cancellation_cleanup_unresolved")
        && confirmed(stage)
        && ["preflight", "toolchainProbes"].iter().all(|&field| {
            results.get(field).is_none_or(|entries| {
                entries
                    .as_array()
                    .is_some_and(|entries| entries.iter().all(confirmed))
            })
        })
}

// Older workers saved their first probe entry only after owner startup.
// At interruption the stage can still be unrun and a probe entirely absent.
// Check for orphan requests during disk parsing, never under the state lock.
fn unrun_stage_has_no_orphans(run_dir: &FsPath, results: &Value) -> bool {
    let mut probes = HashSet::new();
    for field in ["preflight", "toolchainProbes"] {
        if let Some(entries) = results.get(field).and_then(Value::as_array) {
            for entry in entries {
                if entry.pointer("/cleanup/state").and_then(Value::as_str) == Some("reaped")
                    && let Some(name) = entry.get("name").and_then(Value::as_str)
                {
                    probes.insert(format!("preflight-{name}.log.owner-request.json"));
                }
            }
        }
    }
    fs::read_dir(run_dir).is_ok_and(|mut files| {
        files.all(|file| {
            file.is_ok_and(|file| {
                let name = file.file_name();
                let name = name.to_string_lossy();
                !name.ends_with(".log.owner-request.json") || probes.contains(name.as_ref())
            })
        })
    })
}

impl TestRunResultsExtract {
    fn new(results: &Value, digest: String, plain_worker_finished: bool) -> Self {
        let text = |key: &str| {
            test_run_str(results, key)
                .and_then(|text| test_run_within(text, TEST_RUN_TEXT_MAX_BYTES))
        };
        let valid_stages = || {
            results
                .get("stages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(test_run_stage_summary)
                .filter(|stage| test_run_valid_stage_name(&stage.name))
        };
        let terminal_state = test_run_terminal_state(results);
        Self {
            plain_worker_finished,
            wait_evidence: TestRunWaitEvidence::from_results(results),
            native_input: test_run_native_input(results),
            digest,
            terminal_state,
            current_stage: valid_stages()
                .find(|stage| stage.state == TestRunStageState::Running)
                .map(|stage| stage.name),
            stages: valid_stages()
                .take(TEST_RUN_STAGES_MAX)
                .map(|stage| TestRunStageSummary {
                    started_at: stage
                        .started_at
                        .and_then(|text| test_run_within(text, TEST_RUN_TEXT_MAX_BYTES)),
                    ended_at: stage
                        .ended_at
                        .and_then(|text| test_run_within(text, TEST_RUN_TEXT_MAX_BYTES)),
                    ..stage
                })
                .collect(),
            interrupted: results
                .get("interrupted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ended: text("ended"),
            exit_code: results.get("exitCode").and_then(Value::as_i64),
            error: test_run_str(results, "error")
                .map(|error| test_run_truncate(&error, TEST_RUN_ERROR_MAX_BYTES)),
            error_truncated: test_run_str(results, "error")
                .is_some_and(|error| error.len() > TEST_RUN_ERROR_MAX_BYTES),
            pid: test_run_pid(results, "pid"),
            heartbeat: results.get("heartbeat").and_then(TestRunHeartbeat::parse),
            started: text("started"),
        }
    }
}

/// Bounded producer evidence, not proof of an executor's identity or death.
#[derive(Clone, Debug)]
pub(crate) struct TestRunHeartbeat {
    pub(crate) at: chrono::DateTime<chrono::Utc>,
    pub(crate) every_ms: i64,
}

impl TestRunHeartbeat {
    pub(crate) fn parse(value: &Value) -> Option<Self> {
        let at = value.get("at")?.as_str()?;
        if at.len() > TEST_RUN_TEXT_MAX_BYTES {
            return None;
        }
        let at = chrono::DateTime::parse_from_rfc3339(at)
            .ok()?
            .with_timezone(&chrono::Utc);
        let every_ms = value.get("everyMs")?.as_i64()?;
        (1000..=600_000)
            .contains(&every_ms)
            .then_some(Self { at, every_ms })
    }

    /// `None` for a timestamp beyond one interval into the future. A valid
    /// old timestamp is stale, not malformed. Differences avoid overflowing
    /// an instant near the timestamp range's endpoints.
    pub(crate) fn fresh_at(&self, now: chrono::DateTime<chrono::Utc>) -> Option<bool> {
        let age = now.signed_duration_since(self.at);
        (age >= -chrono::TimeDelta::milliseconds(self.every_ms))
            .then_some(age <= chrono::TimeDelta::milliseconds(3 * self.every_ms))
    }
}

/// What a read of a run directory found.
pub(crate) enum TestRunRead {
    /// A run to index.
    Run(TestRunDisk),
    /// No readable request, and no earlier good read to keep: a directory the
    /// launcher is still creating, or a request lost to a replacement race.
    /// The next rescan reads again, and the directory is tracked meanwhile.
    Pending,
    /// A run that cannot be indexed as its files stand: an oversized request,
    /// or an identifier or path over its bound. It is not tracked, since the
    /// launcher's own writes to a live run would trigger a rescan every tick.
    Unsupported,
}

impl TestRunRead {
    fn into_run(self) -> Option<TestRunDisk> {
        match self {
            Self::Run(disk) => Some(disk),
            Self::Pending | Self::Unsupported => None,
        }
    }
}

/// What one run directory says, parsed once per change of its files.
#[derive(Clone, Debug)]
pub(crate) struct TestRunDisk {
    pub(crate) run_id: String,
    pub(crate) request_identity: Option<String>,
    pub(crate) locator_identity: Option<String>,
    pub(crate) run_dir: PathBuf,
    /// Precomputed display path (`test_run_display_path(&run_dir)`) cached once
    /// when this run is parsed so steady-state ticks never re-normalize paths.
    pub(crate) run_dir_display: String,
    /// Precomputed discovery key (`test_run_path_key(&run_dir_display)`).
    pub(crate) run_dir_key: String,
    pub(crate) request_stamp: TestRunFileStamp,
    /// False only when a failed request read kept a previous entry for
    /// one rescan. A broken results file does not invalidate a fresh request.
    pub(crate) request_read: bool,
    pub(crate) results_stamp: TestRunFileStamp,
    pub(crate) worktree: String,
    /// Precomputed discovery key (`test_run_path_key(&worktree)`).
    pub(crate) worktree_key: String,
    pub(crate) preset: TestRunPreset,
    pub(crate) command: Option<Vec<String>>,
    pub(crate) command_truncated: bool,
    pub(crate) detached: Option<bool>,
    pub(crate) committed_input: bool,
    pub(crate) plain_worker: bool,
    pub(crate) creator_pid: Option<u32>,
    pub(crate) owner: Option<String>,
    pub(crate) notify_to: Option<String>,
    /// The extract of `results.json`, when readable.
    pub(crate) results: Option<TestRunResultsExtract>,
    pub(crate) started_at: Option<String>,
    /// Consecutive rescans whose read of a file failed. Nonzero means the
    /// next rescan reads the files again whatever their stamps, so a failed
    /// read is never cached as if it were an answer, unless
    /// `results_malformed` says the failure was the content itself.
    pub(crate) read_failures: u8,
    /// The last read found `results.json` whole and unparseable, with no
    /// earlier results kept. The same bytes fail the same way, so while both
    /// stamps are unchanged the rescan keeps this entry instead of reading it
    /// again; the run stays unknown (results unreadable).
    pub(crate) results_malformed: bool,
    /// Set when these results were read again after the liveness check found
    /// their responsible process gone (`Some(pid)`), or found no pid at all
    /// (`None`). Such a read is final for that process, so an unchanged run
    /// is not read again on every rescan.
    pub(crate) confirmed_unknown: Option<Option<u32>>,
}

pub(super) fn test_run_preset(request: &Value) -> TestRunPreset {
    if request.get("full").and_then(Value::as_bool) == Some(true) {
        TestRunPreset::Full
    } else if request
        .get("liveEngram")
        .is_some_and(|live| !live.is_null())
    {
        TestRunPreset::Live
    } else {
        TestRunPreset::Focused
    }
}

pub(super) fn plain_worker_terminal(run_dir: &FsPath, run_id: &str, results: &Value) -> bool {
    results.get("runId").and_then(Value::as_str) == Some(run_id)
        && test_run_results_are_terminal(results)
        && focused_cleanup_confirmed(results)
        && (results.pointer("/stages/0/state").and_then(Value::as_str) != Some("unrun")
            || unrun_stage_has_no_orphans(run_dir, results))
}

impl TestRunDisk {
    /// The command shown in history is bounded. For a truncated display, compare
    /// against the full stage from the same immutable request before attaching.
    pub(crate) fn matches_focused_argv(&self, expected: &[String]) -> bool {
        if !self.command_truncated {
            return self.command.as_deref() == Some(expected);
        }
        let TestRunJson::Parsed(request, _, _) =
            test_run_read_json(&self.run_dir.join("request.json"))
        else {
            return false;
        };
        self.request_identity.is_some()
            && test_run_registration_identity(&request).ok() == self.request_identity
            && Self::focused_request_matches(&request, expected)
    }

    /// Compare the full, already read request without I/O or display truncation.
    pub(crate) fn focused_request_matches(request: &Value, expected: &[String]) -> bool {
        let Some(stage) = request.pointer("/stages/0") else {
            return false;
        };
        let Some(args) = stage.get("args").and_then(Value::as_array) else {
            return false;
        };
        stage.get("command").and_then(Value::as_str) == expected.first().map(String::as_str)
            && args
                .iter()
                .map(Value::as_str)
                .eq(expected.iter().skip(1).map(|arg| Some(arg.as_str())))
    }

    /// Reads `run_dir`; `previous` is the last read of the same directory.
    ///
    /// The launcher replaces its files by atomic rename, and a read can still
    /// lose a race with a replacement (on Windows, opening a file mid-rename
    /// can fail). One failed read cannot tell such a race from a file that is
    /// malformed or gone for good, so the policy is a bounded grace on stale
    /// evidence: after a good read, one failed rescan keeps that read, sends
    /// nothing, and reads again; nothing flickers, and a run is not removed
    /// and re-added over one race. If the next read fails as well, the stale
    /// evidence is given up: results that cannot be read leave the run
    /// `unknown` with no stages, and a request that cannot be read drops the
    /// run. An earlier pass is never shown past one rescan of unreadable
    /// results, and every failed read is tried again on the next rescan.
    /// `None` when the run has no readable request to report.
    pub(crate) fn read(run_dir: &FsPath, previous: Option<&Self>) -> Option<Self> {
        Self::read_classified(run_dir, previous).into_run()
    }

    /// `read`, telling a run whose request is not readable yet from one that
    /// can never be indexed as its files stand.
    pub(crate) fn read_classified(run_dir: &FsPath, previous: Option<&Self>) -> TestRunRead {
        Self::read_classified_pausing(run_dir, previous, &|| {})
    }

    /// `read`, calling `after_stamp` between the stamp taken before the reads
    /// and the reads themselves: the window in which the launcher can replace
    /// a file, which a test uses to replace one deterministically.
    #[cfg(test)]
    pub(crate) fn read_pausing(
        run_dir: &FsPath,
        previous: Option<&Self>,
        after_stamp: &dyn Fn(),
    ) -> Option<Self> {
        Self::read_classified_pausing(run_dir, previous, after_stamp).into_run()
    }

    fn read_classified_pausing(
        run_dir: &FsPath,
        previous: Option<&Self>,
        after_stamp: &dyn Fn(),
    ) -> TestRunRead {
        // Unsupported, not failed: nothing to report, and nothing to read.
        if !test_run_dir_within_bounds(run_dir) {
            return TestRunRead::Unsupported;
        }
        let request_path = run_dir.join("request.json");
        let results_path = run_dir.join("results.json");
        // Stamped before the read: it is kept only when there are no parsed
        // results, which carry the stamp of their own version.
        let results_stamp = test_run_file_stamp(&results_path);
        after_stamp();
        // Only evidence from a good read earns the grace.
        let grace = previous.filter(|previous| previous.read_failures == 0);
        let failures = previous.map_or(1, |previous| previous.read_failures.saturating_add(1));
        let (request, request_stamp) = match test_run_read_json(&request_path) {
            TestRunJson::Parsed(request, _, stamp) => (request, stamp),
            // The run directory is still listed (a removed directory leaves
            // the index at once), so a missing request is a failed read like
            // any other.
            // A malformed request is retried like any failed read: only
            // malformed results settle into a kept entry.
            TestRunJson::Missing | TestRunJson::Failed(_) | TestRunJson::Malformed(..) => {
                return match grace {
                    Some(previous) => TestRunRead::Run(Self {
                        request_read: false,
                        read_failures: 1,
                        results_malformed: false,
                        ..previous.clone()
                    }),
                    None => TestRunRead::Pending,
                };
            }
            // Deterministic, not a race: no grace, and nothing to report.
            TestRunJson::TooLarge => return TestRunRead::Unsupported,
        };
        let run_id = test_run_str(&request, "runId").unwrap_or_else(|| {
            run_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        // Identifiers the index cannot hold whole are unsupported, never cut.
        let Some(run_id) = test_run_within(run_id, TEST_RUN_TEXT_MAX_BYTES) else {
            return TestRunRead::Unsupported;
        };
        let preset = test_run_preset(&request);
        let plain_worker = super::plain_writer::is_plain_worker(&request, preset);
        let (command, command_truncated) = if preset == TestRunPreset::Focused {
            let stage = request
                .get("stages")
                .and_then(Value::as_array)
                .and_then(|stages| stages.first());
            let argv = stage.and_then(|stage| {
                let mut argv = vec![test_run_str(stage, "command")?];
                argv.extend(test_run_argv(stage.get("args")).unwrap_or_default());
                Some(argv)
            });
            match argv {
                Some(argv) => {
                    let mut kept = Vec::new();
                    let mut bytes = 0;
                    for item in &argv {
                        if kept.len() == TEST_RUN_COMMAND_MAX_ITEMS
                            || bytes + item.len() > TEST_RUN_COMMAND_MAX_BYTES
                        {
                            break;
                        }
                        bytes += item.len();
                        kept.push(item.clone());
                    }
                    let truncated = kept.len() < argv.len();
                    (Some(kept), truncated)
                }
                None => (None, false),
            }
        } else {
            (None, false)
        };
        let request_identity = test_run_registration_identity(&request).ok();
        let same_request = previous
            .filter(|last| request_identity.is_some() && last.request_identity == request_identity);
        let grace = grace.filter(|_| same_request.is_some());
        let mut read_failures = 0;
        let mut results_malformed = false;
        // A confirmation belongs to the results it was made on, so it is kept
        // only with the grace's copy of those same results.
        let mut confirmed_unknown = None;
        let (results, results_stamp) = match test_run_read_json(&results_path) {
            // The pid in these results is judged against when this version
            // was written, never against a stamp of a replaced version.
            TestRunJson::Parsed(results, digest, stamp) => {
                #[cfg(test)]
                TEST_HISTORY_PARSED.with(|slot| {
                    if let Some(parsed) = slot.borrow_mut().as_mut() {
                        parsed(run_dir, &digest);
                    }
                });
                let finished = plain_worker && plain_worker_terminal(run_dir, &run_id, &results);
                let extract = TestRunResultsExtract::new(&results, digest, finished);
                (Some(extract), stamp)
            }
            // A run is created with both files, but a reader may still find
            // no results. Missing results are an answer only while no good
            // read ever found them; results that vanished are a failed read.
            TestRunJson::Missing
                if previous.is_none_or(|previous| {
                    previous.results.is_none() && previous.read_failures == 0
                }) =>
            {
                (None, results_stamp)
            }
            // Deterministic, not a race: unknown at once, with no grace, and
            // not read again until the file changes.
            TestRunJson::TooLarge => (None, results_stamp),
            failed @ (TestRunJson::Missing
            | TestRunJson::Failed(_)
            | TestRunJson::Malformed(..)) => {
                match (grace, failed) {
                    // The grace: the last good results stand for one rescan,
                    // with what was confirmed about them, so a known reason
                    // does not flicker over one failed read.
                    (Some(grace), _) => {
                        read_failures = 1;
                        confirmed_unknown = grace.confirmed_unknown;
                        (grace.results.clone(), grace.results_stamp)
                    }
                    // Whole and unparseable at this version: unknown, and kept
                    // until a stamp changes, since the same bytes cannot read
                    // differently.
                    (None, TestRunJson::Malformed(stamp, _)) => {
                        read_failures = failures;
                        results_malformed = true;
                        (None, stamp)
                    }
                    // No evidence to keep: unknown, read again next rescan.
                    (None, _) => {
                        read_failures = failures;
                        (None, results_stamp)
                    }
                }
            }
        };
        // A session reference or worktree the index cannot hold whole makes
        // the run unsupported; a cut one could name another session or tree.
        let reference = |key: &str| -> Result<Option<String>, ()> {
            match test_run_str(&request, key).filter(|text| !text.trim().is_empty()) {
                None => Ok(None),
                Some(text) => test_run_within(text, TEST_RUN_TEXT_MAX_BYTES)
                    .map(Some)
                    .ok_or(()),
            }
        };
        let (Ok(owner), Ok(notify_to)) = (reference("owner"), reference("notifyTo")) else {
            return TestRunRead::Unsupported;
        };
        let worktree = match test_run_str(&request, "root") {
            None => String::new(),
            Some(root) => match test_run_within(
                test_run_display_path(FsPath::new(&root)),
                TEST_RUN_PATH_MAX_BYTES,
            ) {
                Some(worktree) => worktree,
                None => return TestRunRead::Unsupported,
            },
        };
        // A timestamp is not an identifier: an over-long one reads as null.
        let started_at = test_run_str(&request, "started")
            .and_then(|text| test_run_within(text, TEST_RUN_TEXT_MAX_BYTES))
            .or_else(|| results.as_ref().and_then(|results| results.started.clone()));
        let run_dir_display = test_run_display_path(run_dir);
        let run_dir_key = test_run_path_key(&run_dir_display);
        let worktree_key = test_run_path_key(&worktree);
        TestRunRead::Run(Self {
            run_id,
            request_identity,
            locator_identity: test_run_locator_identity(run_dir),
            run_dir: run_dir.to_path_buf(),
            run_dir_display,
            run_dir_key,
            request_stamp,
            request_read: true,
            results_stamp,
            worktree,
            worktree_key,
            preset,
            command,
            command_truncated,
            detached: request.get("detached").and_then(Value::as_bool),
            committed_input: request.get("input").and_then(Value::as_str) == Some("commit"),
            plain_worker,
            creator_pid: test_run_pid(&request, "creatorPid"),
            owner,
            notify_to,
            results,
            started_at,
            read_failures,
            results_malformed,
            confirmed_unknown,
        })
    }

    /// Whether an `unknown` verdict may rest on results read before the
    /// liveness check. A launcher writes its terminal results just before it
    /// exits, so results read before the check that found its process gone
    /// (or found no pid) can predate that write. Such a verdict needs one more
    /// read after the check, unless this read already was one for the same
    /// process.
    pub(crate) fn unknown_needs_read_after_check(&self, state: TestRunState) -> bool {
        state == TestRunState::Unknown
            && self.results.is_some()
            && self.confirmed_unknown != Some(self.responsible_pid().map(|(pid, _)| pid))
    }

    pub(crate) fn run_dir_display(&self) -> &str {
        &self.run_dir_display
    }

    pub(crate) fn run_dir_key(&self) -> &str {
        &self.run_dir_key
    }

    pub(crate) fn worktree_key(&self) -> &str {
        &self.worktree_key
    }

    #[cfg(test)]
    pub(crate) fn set_run_dir(&mut self, run_dir: PathBuf) {
        self.run_dir_display = test_run_display_path(&run_dir);
        self.run_dir_key = test_run_path_key(&self.run_dir_display);
        self.run_dir = run_dir;
    }

    /// Whether `results.json` is terminal, exactly as the launcher's
    /// `isTerminal` judges it: a passed or failed state, a truthy `ended`
    /// and an integer `exitCode`.
    pub(crate) fn is_terminal(&self) -> bool {
        self.results
            .as_ref()
            .is_some_and(|results| results.terminal_state.is_some())
    }

    /// Whether this parsed run has clean, settled terminal results and a stable
    /// locator identity.
    pub(crate) fn is_clean_terminal(&self) -> bool {
        self.read_failures == 0 && self.locator_identity.is_some() && self.is_terminal()
    }

    /// Whether this parsed run still needs hot 2 s parent `review-runs`
    /// directory tracking and active incremental evaluation (running, waiting
    /// for results, malformed results awaiting repair, transient read failure,
    /// or unconfirmed unknown).
    /// Clean terminal runs and confirmed-unknown runs without an active
    /// heartbeat settle out of hot parent tracking and `incremental.active_dirs`
    /// so closed worktrees do not stay hot and unrecovered dead runs do not run
    /// PID liveness probes every tick. Recoverable `Unknown` runs are tracked
    /// in a separate bounded rotating slice (`TestRunTrackedDirs::recoverable_unknown`,
    /// capped at `TEST_RUN_UNKNOWN_PROBE_BUDGET` per tick, without heating their
    /// parent `review-runs` directory) and are re-evaluated only when their
    /// run-directory or `results.json` stamp changes (e.g. local CLI `recover`).
    /// Clean terminal runs settle out completely, with in-place edits caught on
    /// parent change, promotion, or bounded rotating revalidation.
    pub(crate) fn needs_hot_tracking(&self) -> bool {
        if self.is_clean_terminal() {
            return false;
        }
        if self.read_failures == 0
            && !self.results_malformed
            && self.locator_identity.is_some()
            && self.confirmed_unknown.is_some()
            && self
                .results
                .as_ref()
                .is_some_and(|results| results.heartbeat.is_none())
        {
            return false;
        }
        true
    }

    /// The process responsible for a non-terminal run, with when the file
    /// that recorded its pid was last written: `results.json`'s pid, else the
    /// process that created the run (`request.json`'s `creatorPid`).
    pub(crate) fn responsible_pid(&self) -> Option<(u32, Option<std::time::SystemTime>)> {
        let written = |stamp: TestRunFileStamp| stamp.map(|(_, modified)| modified);
        match self.results.as_ref().and_then(|results| results.pid) {
            Some(pid) => Some((pid, written(self.results_stamp))),
            None => self
                .creator_pid
                .map(|pid| (pid, written(self.request_stamp))),
        }
    }

    pub(crate) fn writer_exit_confirmed(&self) -> bool {
        self.writer_exit_confirmed_with(test_run_process_may_be_alive)
    }

    pub(crate) fn writer_exit_confirmed_with(
        &self,
        process_may_be_alive: impl FnOnce(u32) -> bool,
    ) -> bool {
        let TestRunJson::Parsed(request, digest, _) =
            test_run_read_json(&self.run_dir.join("request.json"))
        else {
            return false;
        };
        if self.request_identity.is_none()
            || test_run_registration_identity(&request).ok() != self.request_identity
        {
            return false;
        }
        let foreground = self.creator_pid.filter(|_| self.detached == Some(false));
        let worker = match read_bounded_file_versioned(&self.run_dir.join("execution.lock"), 512) {
            Ok((bytes, metadata)) if !file_metadata_is_link(&metadata) => {
                if bytes.is_empty() {
                    foreground
                } else {
                    serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .filter(|marker| {
                            marker.get("requestDigest").and_then(Value::as_str) == Some(&digest)
                        })
                        .and_then(|marker| test_run_pid(&marker, "pid"))
                }
            }
            Err(err)
                if err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) =>
            {
                foreground
            }
            // A contradictory or unreadable marker cannot identify the
            // current worker. A legacy result PID does not name its request.
            _ => None,
        };
        // A reused or inaccessible PID only delays confirmation. Wall-clock
        // ordering is not proof of exit.
        worker.is_some_and(|pid| {
            !process_may_be_alive(pid)
                && matches!(test_run_read_json(&self.run_dir.join("request.json")),
                    TestRunJson::Parsed(_, current, _) if current == digest)
        })
    }

    /// The run's state. Passed and failed come only from a terminal
    /// `results.json`; a non-terminal run is running with a fresh valid
    /// heartbeat or while its responsible process may still be the one
    /// that recorded its pid. Missing evidence alone never proves death.
    #[cfg(test)]
    pub(crate) fn state(&self, writer_may_be_alive: &TestRunLiveness) -> TestRunState {
        self.state_at(writer_may_be_alive, chrono::Utc::now())
    }

    pub(crate) fn state_at(
        &self,
        writer_may_be_alive: &TestRunLiveness,
        now: chrono::DateTime<chrono::Utc>,
    ) -> TestRunState {
        if let Some(terminal) = self
            .results
            .as_ref()
            .and_then(|results| results.terminal_state)
        {
            return terminal;
        }
        if self.heartbeat_fresh_at(now) == Some(true) {
            return TestRunState::Running;
        }
        match (self.results.as_ref(), self.responsible_pid()) {
            (Some(_), Some((pid, written))) if writer_may_be_alive(pid, written) => {
                TestRunState::Running
            }
            _ => TestRunState::Unknown,
        }
    }

    pub(crate) fn heartbeat_fresh_at(&self, now: chrono::DateTime<chrono::Utc>) -> Option<bool> {
        self.results.as_ref()?.heartbeat.as_ref()?.fresh_at(now)
    }

    pub(crate) fn stages(&self) -> Vec<TestRunStageSummary> {
        self.results
            .as_ref()
            .map(|results| results.stages.clone())
            .unwrap_or_default()
    }
}

pub(crate) fn test_run_stage_state(value: Option<&str>) -> TestRunStageState {
    match value {
        Some("running") => TestRunStageState::Running,
        Some("passed") => TestRunStageState::Passed,
        Some("failed") => TestRunStageState::Failed,
        _ => TestRunStageState::Unrun,
    }
}

fn test_run_stage_summary(stage: &Value) -> Option<TestRunStageSummary> {
    Some(TestRunStageSummary {
        name: test_run_str(stage, "name")?,
        state: test_run_stage_state(stage.get("state").and_then(Value::as_str)),
        exit_code: stage.get("code").and_then(Value::as_i64),
        started_at: test_run_str(stage, "started"),
        ended_at: test_run_str(stage, "ended"),
    })
}

pub(crate) fn test_run_diagnostics(value: Option<&Value>) -> Option<TestRunDiagnostics> {
    let value = value?;
    Some(TestRunDiagnostics {
        text: test_run_str(value, "text")?,
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// A log path the launcher recorded, relative to the run directory when it
/// lies inside it. The launcher spells the directory as Git reported it, which
/// can differ from the index's spelling in case or prefix, so a lexical
/// mismatch is retried on canonical paths.
fn test_run_relative_log(run_dir: &FsPath, log: Option<String>) -> Option<String> {
    let log = log?;
    let path = FsPath::new(&log);
    let relative = path
        .strip_prefix(run_dir)
        .map(FsPath::to_path_buf)
        .ok()
        .or_else(|| {
            let run_dir = fs::canonicalize(run_dir).ok()?;
            fs::canonicalize(path)
                .ok()?
                .strip_prefix(&run_dir)
                .map(FsPath::to_path_buf)
                .ok()
        });
    Some(match relative {
        Some(relative) => relative.to_string_lossy().replace('\\', "/"),
        None => test_run_display_path(path),
    })
}

/// Refusal for a results file that exists but could not be read whole: an
/// empty detail would read as "no stages", so the caller is told to retry.
pub(crate) fn test_run_results_unreadable() -> ApiError {
    ApiError::conflict("the run's results could not be read, possibly mid-replacement; retry")
}

/// Refusal for a results file over the read limit: not retryable until the
/// file changes.
pub(crate) fn test_run_results_too_large() -> ApiError {
    ApiError::from_status(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "the run's results exceed the {} MiB read limit",
            TEST_RUN_JSON_MAX_BYTES / (1024 * 1024)
        ),
    )
}

/// The run detail: every stage with command, working directory, log and
/// diagnostics, the preflight probes, and the fingerprints. Empty when the
/// run has no results yet.
#[cfg(test)]
pub(crate) fn test_run_detail(run_dir: &FsPath) -> Result<TestRunDetail, ApiError> {
    test_run_detail_with_writer_check(run_dir, || false).map(|(detail, _)| detail)
}

pub(crate) fn test_run_detail_with_writer_check(
    run_dir: &FsPath,
    writer_exited: impl FnOnce() -> bool,
) -> Result<(TestRunDetail, Option<TestRunState>), ApiError> {
    test_run_detail_reading_results(run_dir, writer_exited, test_run_read_json)
}

pub(crate) fn test_run_detail_reading_results(
    run_dir: &FsPath,
    writer_exited: impl FnOnce() -> bool,
    read_result: impl Fn(&FsPath) -> TestRunJson,
) -> Result<(TestRunDetail, Option<TestRunState>), ApiError> {
    let path = run_dir.join("results.json");
    let read = || {
        let identity = test_run_access_file_id(&path);
        let result = read_result(&path);
        let access_identity = identity.filter(|id| {
            matches!(&result, TestRunJson::Failed(Some(_)))
                && test_run_access_file_id(&path).as_ref() == Some(id)
        });
        (result, access_identity)
    };
    let (first, first_access_id) = read();
    let results = match first {
        TestRunJson::Parsed(results, _, _) => results,
        TestRunJson::Missing => return Ok((TestRunDetail::default(), None)),
        first @ (TestRunJson::Malformed(..) | TestRunJson::Failed(Some(_))) => {
            // The worker may have replaced the artifact just before exiting.
            // Recheck the same failure on the same version after the probe.
            let exited = writer_exited();
            let (second, second_access_id) = read();
            match (first, second) {
                (_, TestRunJson::Parsed(results, _, _)) => results,
                (first, second)
                    if same_unreadable_results(&first, &second)
                        && (!matches!(&first, TestRunJson::Failed(_))
                            || (first_access_id.is_some()
                                && first_access_id == second_access_id)) =>
                {
                    if !exited {
                        return Err(ApiError::conflict(
                            "results.json remains unreadable and the worker's exit could not be confirmed. Preserve the original file and logs. Retry if the worker is still active.",
                        ));
                    }
                    return Ok((TestRunDetail {
                        results_unreadable_after_exit: true,
                        limitations: Some("The test worker has ended. results.json is unreadable and the verdict is unknown. Preserve the original file and logs. Recover from valid evidence or start a new run.".to_owned()),
                        ..TestRunDetail::default()
                    }, None));
                }
                _ => return Err(test_run_results_unreadable()),
            }
        }
        TestRunJson::Failed(None) => {
            return Err(test_run_results_unreadable());
        }
        TestRunJson::TooLarge => return Err(test_run_results_too_large()),
    };
    let request = match test_run_read_json(&run_dir.join("request.json")) {
        TestRunJson::Parsed(request, _, _) => request,
        _ => Value::Null,
    };
    let source_id = test_run_source_id(request.get("sourceId"));
    let source_id_before = test_run_source_id(results.get("sourceIdBefore"));
    let source_id_after = test_run_source_id(results.get("sourceIdAfter"));
    let source_comparison = (request.get("sourceId").is_some()
        || results.get("sourceIdBefore").is_some()
        || results.get("sourceIdAfter").is_some())
    .then(|| {
        match (&source_id, &source_id_before, &source_id_after) {
            (Some(admitted), Some(before), Some(after)) => {
                match (admitted.compare(before), before.compare(after)) {
                    (Some(true), Some(true)) => "matched",
                    (None, _) | (_, None) => "incomparable",
                    _ => "mismatched",
                }
            }
            _ => "unknown",
        }
        .to_owned()
    });
    let stages = results
        .get("stages")
        .and_then(Value::as_array)
        .map(|stages| {
            stages
                .iter()
                .filter_map(|stage| {
                    Some(TestRunStageDetail {
                        summary: test_run_stage_summary(stage)?,
                        command: test_run_argv(stage.get("command")),
                        cwd: test_run_str(stage, "cwd")
                            .map(|cwd| test_run_display_path(FsPath::new(&cwd))),
                        log: test_run_relative_log(run_dir, test_run_str(stage, "log")),
                        diagnostics: test_run_diagnostics(stage.get("diagnostics")),
                        error: test_run_str(stage, "error"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let preflight = results
        .get("preflight")
        .and_then(Value::as_array)
        .map(|probes| {
            probes
                .iter()
                .filter_map(|probe| {
                    Some(TestRunPreflight {
                        name: test_run_str(probe, "name")?,
                        command: test_run_argv(probe.get("command")),
                        exit_code: probe.get("code").and_then(Value::as_i64),
                        log: test_run_relative_log(run_dir, test_run_str(probe, "log")),
                        diagnostics: test_run_diagnostics(probe.get("diagnostics")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((
        TestRunDetail {
            native_completion_refusal: None,
            results_unreadable_after_exit: false,
            stages,
            preflight,
            source_id,
            source_id_before,
            source_id_after,
            source_comparison,
            expected_fingerprint: test_run_str(&results, "expectedFingerprint"),
            before: test_run_str(&results, "before"),
            after: test_run_str(&results, "after"),
            limitations: test_run_str(&results, "limitations"),
            committed_input: TestRunCommittedInput::read(&results),
            // The host's own record, never this directory: the exact run read
            // fills it from the registration (src/test_run/routes.rs).
            verification_record: None,
        },
        test_run_terminal_state(&results),
    ))
}

#[cfg(windows)]
fn test_run_access_file_id(path: &FsPath) -> Option<(u64, [u8; 16])> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    // Query identity without reading file contents or following a reparse point.
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || file_metadata_is_link(&metadata) {
        return None;
    }
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the synchronous call fills the POD while the handle is live.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    (read != 0 && info.FileId.Identifier != [0; 16])
        .then_some((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[cfg(not(windows))]
fn test_run_access_file_id(_path: &FsPath) -> Option<()> {
    // same_file_entry already compares device and inode on Unix.
    Some(())
}

fn same_unreadable_results(first: &TestRunJson, second: &TestRunJson) -> bool {
    match (first, second) {
        (
            TestRunJson::Malformed(first_stamp, first_digest),
            TestRunJson::Malformed(stamp, digest),
        ) => first_stamp == stamp && first_digest == digest,
        (
            TestRunJson::Failed(Some((first_meta, first_code))),
            TestRunJson::Failed(Some((meta, code))),
        ) => first_code == code && same_file_entry(first_meta, meta),
        _ => false,
    }
}

/// The last `tail` bytes of stage `name`'s log, read only when the log path
/// `results.json` records resolves, symlinks and junctions included, inside
/// the run directory.
pub(crate) fn test_run_stage_log_tail(
    run_dir: &FsPath,
    name: &str,
    tail: Option<u64>,
) -> Result<TestRunLogTail, ApiError> {
    use std::io::{Read, Seek, SeekFrom};
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(ApiError::bad_request("invalid stage name"));
    }
    let results = match test_run_read_json(&run_dir.join("results.json")) {
        TestRunJson::Parsed(results, _, _) => results,
        TestRunJson::Missing => return Err(ApiError::not_found("run results are unavailable")),
        TestRunJson::Failed(_) | TestRunJson::Malformed(..) => {
            return Err(test_run_results_unreadable());
        }
        TestRunJson::TooLarge => return Err(test_run_results_too_large()),
    };
    let log = results
        .get("stages")
        .and_then(Value::as_array)
        .and_then(|stages| {
            stages
                .iter()
                .find(|stage| stage.get("name").and_then(Value::as_str) == Some(name))
        })
        .ok_or_else(|| ApiError::not_found("unknown stage"))?
        .get("log")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::not_found("the stage has no log"))?
        .to_owned();
    let canonical_run_dir = fs::canonicalize(run_dir)
        .map_err(|_| ApiError::not_found("the run directory is unavailable"))?;
    let canonical_log = fs::canonicalize(run_dir.join(&log))
        .map_err(|_| ApiError::not_found("the stage has no log"))?;
    if !canonical_log.starts_with(&canonical_run_dir) {
        return Err(ApiError::bad_request(
            "the stage log lies outside its run directory",
        ));
    }
    let mut file =
        fs::File::open(&canonical_log).map_err(|_| ApiError::not_found("the stage has no log"))?;
    let size = file
        .metadata()
        .map_err(|err| ApiError::internal(format!("failed to read the stage log: {err}")))?
        .len();
    let tail = tail
        .unwrap_or(TEST_RUN_LOG_TAIL_DEFAULT_BYTES)
        .min(TEST_RUN_LOG_TAIL_MAX_BYTES);
    let start = size.saturating_sub(tail);
    file.seek(SeekFrom::Start(start))
        .map_err(|err| ApiError::internal(format!("failed to read the stage log: {err}")))?;
    let mut bytes = Vec::new();
    file.take(tail)
        .read_to_end(&mut bytes)
        .map_err(|err| ApiError::internal(format!("failed to read the stage log: {err}")))?;
    // Move the cut forward past UTF-8 continuation bytes, so the tail starts
    // at a character boundary.
    let skip = if start > 0 {
        bytes
            .iter()
            .take(3)
            .take_while(|byte| (**byte & 0xC0) == 0x80)
            .count()
    } else {
        0
    };
    Ok(TestRunLogTail {
        text: String::from_utf8_lossy(&bytes[skip..]).into_owned(),
        truncated: start > 0,
        size,
    })
}

/// Judges whether the process at a recorded pid may still be the one that
/// recorded it: the pid, and when the file carrying it was last written.
pub(crate) type TestRunLiveness = dyn Fn(u32, Option<std::time::SystemTime>) -> bool;

/// Slack between a file's modification time and the creation time of the
/// process that wrote it, for coarse file and boot-time resolution.
pub(crate) const TEST_RUN_PID_REUSE_MARGIN: Duration = Duration::from_secs(2);

/// Whether the process at `pid` may still be the one that wrote the file
/// carrying `pid` at `written_at`. It must be alive, as far as anything
/// proves, and it must not have been created after that write: the process
/// that wrote a pid existed when it wrote it, so a process created later
/// only reuses the number. Only proof counts: when either time is unknown,
/// the process may be the writer. This only ever turns running into unknown,
/// and never decides passed or failed.
pub(crate) fn test_run_writer_may_be_alive(
    pid: u32,
    written_at: Option<std::time::SystemTime>,
    may_be_alive: &dyn Fn(u32) -> bool,
    created_at: &dyn Fn(u32) -> Option<std::time::SystemTime>,
) -> bool {
    if !may_be_alive(pid) {
        return false;
    }
    // A modification time can be set to anything; one too late to add the
    // margin to proves nothing, so it cannot turn the run unknown.
    match (
        written_at.and_then(|written| written.checked_add(TEST_RUN_PID_REUSE_MARGIN)),
        created_at(pid),
    ) {
        (Some(latest_writer_creation), Some(created)) => created <= latest_writer_creation,
        _ => true,
    }
}

/// `test_run_writer_may_be_alive` against the real process table.
pub(crate) fn test_run_process_writer_may_be_alive(
    pid: u32,
    written_at: Option<std::time::SystemTime>,
) -> bool {
    test_run_writer_may_be_alive(
        pid,
        written_at,
        &test_run_process_may_be_alive,
        &test_run_process_created_at,
    )
}

/// When the live process `pid` was created, if that can be read.
#[cfg(windows)]
pub(crate) fn test_run_process_created_at(pid: u32) -> Option<std::time::SystemTime> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // FILETIME counts 100 ns intervals since 1601-01-01.
    const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let read =
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    unsafe { CloseHandle(handle) };
    if read == 0 {
        return None;
    }
    let intervals = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    let since_unix = intervals.checked_sub(UNIX_EPOCH_FILETIME)?;
    std::time::UNIX_EPOCH.checked_add(Duration::from_nanos(since_unix.checked_mul(100)?))
}

/// When the live process `pid` was created, if that can be read: its start
/// time in clock ticks after boot (`/proc/<pid>/stat` field 22) plus the boot
/// time (`btime` in `/proc/stat`, whole seconds, so never later than true).
#[cfg(target_os = "linux")]
pub(crate) fn test_run_process_created_at(pid: u32) -> Option<std::time::SystemTime> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is parenthesised and may itself hold spaces or
    // parentheses; the fields after it start at field 3.
    let after_command = stat.get(stat.rfind(')')? + 1..)?;
    let start_ticks: u64 = after_command.split_whitespace().nth(22 - 3)?.parse().ok()?;
    let boot_seconds: u64 = fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    let ticks_per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    if ticks_per_second == 0 {
        return None;
    }
    let since_boot = Duration::from_secs(start_ticks / ticks_per_second)
        + Duration::from_nanos((start_ticks % ticks_per_second) * 1_000_000_000 / ticks_per_second);
    std::time::UNIX_EPOCH
        .checked_add(Duration::from_secs(boot_seconds))?
        .checked_add(since_boot)
}

/// When the live process `pid` was created, if that can be read.
#[cfg(target_os = "macos")]
pub(crate) fn test_run_process_created_at(pid: u32) -> Option<std::time::SystemTime> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    std::time::UNIX_EPOCH
        .checked_add(Duration::from_secs(info.pbi_start_tvsec))?
        .checked_add(Duration::from_micros(info.pbi_start_tvusec))
}

/// Elsewhere the creation time is not read, so pid reuse is not detected.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn test_run_process_created_at(_pid: u32) -> Option<std::time::SystemTime> {
    None
}

/// Whether process `pid` may be alive. Only proof of exit counts, as in the
/// launcher's `processMayBeAlive`: a process that cannot be inspected is
/// alive.
#[cfg(windows)]
pub(crate) fn test_run_process_may_be_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // No such process; any other failure (access denied) is not proof.
        return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
    }
    let mut exit_code = 0;
    let read = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    unsafe { CloseHandle(handle) };
    read == 0 || exit_code == STILL_ACTIVE as u32
}

#[cfg(not(windows))]
pub(crate) fn test_run_process_may_be_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}
