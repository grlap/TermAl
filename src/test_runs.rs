// The test-run index (docs/features/test-runs.md, slices 1 and 2): which
// launcher runs exist, their summaries in the state snapshot, and the live
// deltas that keep clients current. Owns the wire types, the runtime-only
// index kept in `StateInner`, the rescan that turns disk reads into summaries
// (project and session attribution, the unknown reason, retention, list
// order), change detection, rescan serialization, and the background rescan
// thread with its directory stats. Does not own reading a run directory
// (`test_runs_disk.rs`) or HTTP (`test_runs_api.rs`), and never starts,
// cancels or settles a run.

use super::*;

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
    /// Only what results.json's `input` records (src/test_run_committed_input.rs).
    pub(crate) committed_input: Option<TestRunCommittedInput>,
    /// The run's Engram verification record as the host itself holds it
    /// (src/engram_verification_record.rs), not the state file beside the run.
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
#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunEntries {
    pub(crate) entries: Vec<TestRunEntry>,
    pub(crate) positions: HashMap<String, Vec<usize>>,
}

impl TestRunEntries {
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
            entries: self.entries.clone(),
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
            entries,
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

/// The runtime-only test-run index kept in `StateInner`, in list order. It
/// mirrors disk and is never persisted.
#[derive(Clone, Debug, Default)]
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
    pub(crate) compactions_durable: HashSet<String>,
    pub(crate) compactions_revalidating: HashSet<String>,
    pub(crate) compaction_persistence: TestRunCompactionPersistence,
    pub(crate) compaction_stamps: HashMap<String, (TestRunFileStamp, TestRunFileStamp, bool)>,
    pub(crate) registered: HashSet<String>,
    pub(crate) registration_failures: HashSet<String>,
    pub(crate) observations_durable: HashSet<String>,
    pub(crate) observations_failed: HashSet<String>,
    pub(crate) observation_persistence: TestRunObservationPersistence,
    pub(crate) observation_cursors: TestRunObservationCursors,
    pub(crate) lifecycle_revalidated: HashSet<(String, String)>,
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
    /// with the modification time each had when the last rescan listed or
    /// read it: every `review-runs` directory, and every run directory the
    /// rescan skipped for want of a readable request (the launcher creates the
    /// directory, then renames `request.json` into it). The background thread
    /// stats them between rescans (`test_run_tracked_dirs_changed`).
    pub(crate) tracked_dirs: Vec<(PathBuf, Option<std::time::SystemTime>)>,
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
    /// (`test_run_cards.rs`).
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
        self.refresh_test_runs_at_from(
            chrono::Utc::now(),
            origin,
            &test_run_process_writer_may_be_alive,
            &|inner, event| self.publish_delta_locked(inner, event.clone()),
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
        self.refresh_test_runs_at_from(now, "direct", writer_may_be_alive, publish)
    }

    fn refresh_test_runs_at_from(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        origin: &'static str,
        writer_may_be_alive: &TestRunLiveness,
        publish: &dyn Fn(&StateInner, &DeltaEvent),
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
        struct CompactedDirTarget {
            run_id: String,
            run_dir: String,
            parent_dir_key: Option<String>,
            request_stamp: TestRunFileStamp,
            results_stamp: TestRunFileStamp,
            artifact_unavailable: bool,
            artifact_conflict: bool,
        }
        let scan_started = std::time::Instant::now();
        let scan_system_now = std::time::SystemTime::now();
        points.mark("roots_requested");
        let (
            roots,
            mut previous,
            card_refs,
            _retained_runs,
            published_versions,
            reevaluate_cards,
            compacted_dirs,
            mut compact_stamps,
            mut dir_cache,
            pending_tracked_dirs,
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
            let pending_tracked_dirs: Vec<PathBuf> = inner
                .test_runs
                .tracked_dirs
                .iter()
                .filter_map(|(dir, _)| {
                    dir.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("test-"))
                        .then(|| dir.clone())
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
                {
                    let indexed = test_run_indexed_ids(&inner.test_runs);
                    inner
                        .test_run_compacted
                        .values()
                        .filter(|row| {
                            row.compacted
                                && test_run_compact_is_installed_with(&*inner, row, |id| {
                                    indexed.contains(id)
                                })
                        })
                        .filter(|row| !row.summary.run_dir.is_empty())
                        .map(|row| {
                            let key = test_run_path_key(&row.summary.run_dir);
                            let parent_dir_key = FsPath::new(&row.summary.run_dir)
                                .parent()
                                .map(|parent| test_run_path_key(&test_run_display_path(parent)));
                            (
                                key,
                                CompactedDirTarget {
                                    run_id: row.summary.run_id.clone(),
                                    run_dir: row.summary.run_dir.clone(),
                                    parent_dir_key,
                                    request_stamp: row.request_stamp,
                                    results_stamp: row.results_stamp,
                                    artifact_unavailable: row.artifact_unavailable,
                                    artifact_conflict: row.artifact_conflict,
                                },
                            )
                        })
                        .collect::<HashMap<_, _>>()
                },
                std::mem::take(&mut inner.test_runs.compaction_stamps),
                std::mem::take(&mut inner.test_runs.dir_cache),
                pending_tracked_dirs,
                last_full_dir_scan,
                last_compacted_audit,
            )
        };
        let audit_compacted = matches!(origin, "direct" | "wait-forced" | "initial")
            || last_compacted_audit.is_none_or(|at| {
                scan_started.saturating_duration_since(at) >= TEST_RUN_COMPACTED_AUDIT_INTERVAL
            });
        let full_dir_scan = origin != "active"
            || audit_compacted
            || last_full_dir_scan.is_none_or(|at| {
                scan_started.saturating_duration_since(at) >= TEST_RUN_IDLE_RESCAN_INTERVAL
            });
        let hot_review_dirs = (!full_dir_scan).then(|| {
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
        });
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
        let mut tracked_dirs = Vec::new();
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
        let mut all_common_dirs_full_scanned = !common_dirs.is_empty() || full_dir_scan;
        let mut full_scanned_common_dirs = Vec::<PathBuf>::new();
        let mut current_common_dirs = Vec::<PathBuf>::new();
        let mut active_worktree_dirs = HashSet::<PathBuf>::new();
        let mut active_review_dirs = HashSet::<PathBuf>::new();
        let bypass_dir_cache = matches!(origin, "wait-forced" | "initial") || audit_compacted;
        for (common_key, common_dir) in &common_dirs {
            current_common_dirs.push(common_dir.clone());
            let dir_scan = test_runs_directories_cached(
                common_dir,
                &mut dir_cache,
                scan_system_now,
                hot_review_dirs.as_ref(),
                bypass_dir_cache,
            );
            tracked_dirs.extend(dir_scan.tracked);
            if dir_scan.full_scan_performed {
                full_scanned_common_dirs.push(common_dir.clone());
            }
            all_common_dirs_full_scanned &= dir_scan.full_scan_performed;
            active_worktree_dirs.insert(dir_scan.worktrees_dir);
            active_review_dirs.extend(dir_scan.active_review_dirs);
            for changed_dir in &dir_scan.changed_review_dirs {
                changed_review_dir_keys
                    .insert(test_run_path_key(&test_run_display_path(changed_dir)));
            }
            for run_dir in dir_scan.runs {
                let run_dir_key = test_run_path_key(&test_run_display_path(&run_dir));
                if let Some(compacted) = compacted_dirs.get(&run_dir_key) {
                    let in_changed_dir = compacted
                        .parent_dir_key
                        .as_ref()
                        .is_some_and(|parent| changed_review_dir_keys.contains(parent));
                    if !audit_compacted && !in_changed_dir {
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
                let earlier = previous.remove(&run_dir);
                let parent_changed = run_dir
                    .parent()
                    .is_some_and(|parent| dir_scan.changed_review_dirs.contains(parent));
                let fast_terminal_reuse = dir_scan.active_partial_scan
                    && !parent_changed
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
                                    tracked_dirs.push((run_dir.clone(), stamp));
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
                        tracked_dirs.push((run_dir.clone(), stamp));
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
                if compacted_dirs.contains_key(&test_run_path_key(&test_run_display_path(
                    &run.disk.run_dir,
                ))) {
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
        }
        // Only check compacted runs that were not already stat'd during
        // discovery above, and only on a full compacted audit or when their
        // parent review-runs directory changed (e.g. deleted run or worktree).
        if audit_compacted || !changed_review_dir_keys.is_empty() {
            for target in compacted_dirs.values() {
                if audited_compacted_ids.contains(&target.run_id) {
                    continue;
                }
                if !audit_compacted
                    && !target
                        .parent_dir_key
                        .as_ref()
                        .is_some_and(|parent| changed_review_dir_keys.contains(parent))
                {
                    continue;
                }
                let path = FsPath::new(&target.run_dir);
                let unavailable_now = test_run_file_stamp(&path.join("request.json")).is_none()
                    || test_run_file_stamp(&path.join("results.json")).is_none();
                if unavailable_now != target.artifact_unavailable {
                    compacted_unavailable_updates.insert(target.run_id.clone(), unavailable_now);
                }
            }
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
                    compact_metadata_changed = true;
                }
            }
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
            if all_common_dirs_full_scanned {
                inner.test_runs.tracked_dirs = tracked_dirs;
                inner.test_runs.last_full_dir_scan = Some(scan_started);
            } else {
                // Replace tracked entries for any repo that ran a full scan,
                // drop entries for removed repos and resolved pending `test-*`
                // runs, and refresh stamps for hot dirs scanned in skipped
                // repos without discarding quiescent repos' entries.
                let is_pending_run_dir = |dir: &FsPath| {
                    dir.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("test-"))
                };
                inner.test_runs.tracked_dirs.retain(|(dir, _)| {
                    if is_pending_run_dir(dir) {
                        return false;
                    }
                    // Attribute each tracked path to its deepest matching
                    // common directory so a nested submodule's `.git/modules/*`
                    // stays owned by the submodule even when the superproject's
                    // `.git` runs a full sweep.
                    let Some(owner_common) = current_common_dirs
                        .iter()
                        .filter(|common| dir.starts_with(common))
                        .max_by_key(|common| common.components().count())
                    else {
                        return false;
                    };
                    !full_scanned_common_dirs
                        .iter()
                        .any(|common| common == owner_common)
                });
                let mut updated: HashMap<PathBuf, Option<std::time::SystemTime>> =
                    tracked_dirs.into_iter().collect();
                for (dir, stamp) in &mut inner.test_runs.tracked_dirs {
                    if let Some(new_stamp) = updated.remove(dir) {
                        *stamp = new_stamp;
                    }
                }
                inner.test_runs.tracked_dirs.extend(updated);
            }
            if audit_compacted {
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
                    inner
                        .test_run_compacted
                        .insert(id.clone(), retained.clone());
                    let result = self.persist_test_run_compacted_locked(&mut inner, retained);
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
            inner.test_runs.entries = entries.clone().into();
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
    /// the last rescan recorded: a run was created or removed in a
    /// `review-runs` directory, or a skipped run directory got its request.
    /// Stats only; the state lock is not held while they run.
    pub(crate) fn test_run_tracked_dirs_changed(&self) -> bool {
        let tracked = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .test_runs
            .tracked_dirs
            .clone();
        tracked
            .iter()
            .any(|(dir, stamp)| test_run_dir_stamp(dir) != *stamp)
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
                    // (`engram_carried_checks.rs`).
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
