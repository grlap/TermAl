// Resolved-detail retention beside src/test_run/index.rs. New boundary.
// Owns minimal durable identities/proofs and content-fenced compaction;
// does not delete artifacts, mint credit, poll work or introduce an archive.

use crate::engram::host_adapter::{EngramAuthorityStoreKey, EngramControlWorkBinding};
use crate::engram::named_root::EngramNamedRootReadResponse;
use crate::engram::verification_record::TestRunVerificationAck;
use crate::persist::{PersistFence, PersistFenceTarget, PersistFenceWaiter};
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{AppState, PersistRequest, StateInner};
use crate::test_run::evidence::test_run_lifecycle_binding_matches;
use crate::test_run::history_store::TestRunLifecycleKey;
#[cfg(test)]
use crate::test_run::observations::TEST_TEST_RUN_INDEXED_CANDIDATES;
#[cfg(test)]
use crate::test_run::observations::TEST_TEST_RUN_WAIT_VISITS;
#[cfg(test)]
use crate::test_run::observations::test_run_summaries_locked;
use crate::test_run::observations::{
    TestRunCommandObservation, TestRunProjectionSource, test_run_compaction_summary,
    test_run_observation_risk,
};
use crate::test_run::phase_trace::TestRunTracePersistence;
use crate::test_run::registration::TestRunRegistration;
use crate::test_run::{
    TEST_RUN_TERMINAL_RUNS_PER_PROJECT, TestRunIndex, TestRunState, TestRunSummary,
    TestRunUnknownReason, test_run_effective_project_id,
};
use crate::test_run::{TestRunDisk, TestRunFileStamp, test_run_display_path, test_run_path_key};
use crate::wire::DeltaEvent;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(test)]
thread_local! {
    /// Number of candidate run IDs examined under `StateInner` by
    /// `compact_test_runs_scoped_traced_locked`.
    pub(crate) static TEST_RUN_COMPACTION_CANDIDATES_EXAMINED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of registered-terminal intersection entries refreshed or visited
    /// during project-scoped compaction candidate selection.
    pub(crate) static TEST_RUN_COMPACTION_INTERSECTION_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of `parsed` cache entries visited during compaction detail
    /// retirement under `StateInner`.
    pub(crate) static TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of pending-compaction-fence lookups and per-project pending
    /// entries visited during scoped compaction under `StateInner`.
    pub(crate) static TEST_RUN_COMPACTION_PENDING_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// One-shot fault hook for tests exercising the `queue_test_run_compaction_fence`
    /// failure path after `BackgroundQueued` dispatch.
    pub(crate) static TEST_RUN_COMPACTION_FENCE_SEND_FAIL: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunCompacted {
    pub(crate) compacted: bool,
    pub(crate) request_identity: Option<String>,
    pub(crate) summary: TestRunSummary,
    pub(crate) registration: Option<TestRunRegistration>,
    pub(crate) observations: Vec<TestRunCommandObservation>,
    pub(crate) request_stamp: TestRunFileStamp,
    pub(crate) results_stamp: TestRunFileStamp,
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) artifact_conflict: bool,
    #[serde(default)]
    pub(crate) artifact_unavailable: bool,
}

#[derive(Default)]
struct TestRunCompactionPersistenceInner {
    by_run_id: HashMap<String, (TestRunCompacted, PersistFenceWaiter)>,
    by_project: HashMap<Option<String>, BTreeSet<String>>,
}

#[derive(Clone, Default)]
pub(crate) struct TestRunCompactionPersistence(Arc<Mutex<TestRunCompactionPersistenceInner>>);

impl TestRunCompactionPersistence {
    pub(crate) fn insert(&self, run_id: String, row: TestRunCompacted, waiter: PersistFenceWaiter) {
        let mut guard = self.0.lock().expect("test compaction mutex poisoned");
        let next_project = row.summary.project_id.clone();
        if let Some((previous, _)) = guard.by_run_id.insert(run_id.clone(), (row, waiter))
            && previous.summary.project_id != next_project
            && let Some(bucket) = guard.by_project.get_mut(&previous.summary.project_id)
        {
            bucket.remove(&run_id);
            if bucket.is_empty() {
                guard.by_project.remove(&previous.summary.project_id);
            }
        }
        guard
            .by_project
            .entry(next_project)
            .or_default()
            .insert(run_id);
    }

    pub(crate) fn remove(&self, run_id: &str) {
        let mut guard = self.0.lock().expect("test compaction mutex poisoned");
        if let Some((row, _)) = guard.by_run_id.remove(run_id)
            && let Some(bucket) = guard.by_project.get_mut(&row.summary.project_id)
        {
            bucket.remove(run_id);
            if bucket.is_empty() {
                guard.by_project.remove(&row.summary.project_id);
            }
        }
        if guard.by_run_id.is_empty() {
            guard.by_run_id.shrink_to_fit();
            guard.by_project.shrink_to_fit();
        } else {
            let live_runs = guard.by_run_id.len();
            if guard.by_run_id.capacity() > 32
                && live_runs.saturating_mul(4) < guard.by_run_id.capacity()
            {
                guard
                    .by_run_id
                    .shrink_to(live_runs.saturating_mul(2).max(16));
            }
            let live_projects = guard.by_project.len();
            if guard.by_project.capacity() > 32
                && live_projects.saturating_mul(4) < guard.by_project.capacity()
            {
                guard
                    .by_project
                    .shrink_to(live_projects.saturating_mul(2).max(16));
            }
        }
    }

    pub(crate) fn contains_key(&self, run_id: &str) -> bool {
        self.0
            .lock()
            .expect("test compaction mutex poisoned")
            .by_run_id
            .contains_key(run_id)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0
            .lock()
            .expect("test compaction mutex poisoned")
            .by_run_id
            .is_empty()
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.0
            .lock()
            .expect("test compaction mutex poisoned")
            .by_run_id
            .capacity()
    }

    fn projects_for_runs(&self, run_ids: &BTreeSet<String>) -> HashSet<Option<String>> {
        let guard = self.0.lock().expect("test compaction mutex poisoned");
        let mut touched = HashSet::new();
        for run_id in run_ids {
            #[cfg(test)]
            TEST_RUN_COMPACTION_PENDING_VISITS.with(|count| count.set(count.get() + 1));
            if let Some((row, _)) = guard.by_run_id.get(run_id) {
                touched.insert(row.summary.project_id.clone());
            }
        }
        touched
    }

    fn collect_ids_for_projects(
        &self,
        projects: &HashSet<Option<String>>,
        already_examined: &HashSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        let guard = self.0.lock().expect("test compaction mutex poisoned");
        for project in projects {
            if let Some(ids) = guard.by_project.get(project) {
                for id in ids {
                    #[cfg(test)]
                    TEST_RUN_COMPACTION_PENDING_VISITS.with(|count| count.set(count.get() + 1));
                    if !already_examined.contains(id) {
                        out.insert(id.clone());
                    }
                }
            }
        }
    }

    fn collect_completed(
        &self,
    ) -> Vec<(
        String,
        TestRunCompacted,
        Result<(), crate::persist::PersistFenceError>,
    )> {
        let guard = self.0.lock().expect("test compaction mutex poisoned");
        let mut completed: Vec<_> = guard
            .by_run_id
            .iter()
            .filter_map(|(id, (row, waiter))| {
                waiter
                    .wait_until(waiter.now())
                    .map(|result| (id.clone(), row.clone(), result))
            })
            .collect();
        completed.sort_by(|a, b| a.0.cmp(&b.0));
        completed
    }
}

impl std::fmt::Debug for TestRunCompactionPersistence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestRunCompactionPersistence")
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunHistory {
    detail_history_limit: usize,
    pub(crate) compacted_count: usize,
    pub(crate) omitted_count: usize,
    unresolved_backlog: usize,
}

pub(crate) fn test_run_minimal_summary(mut summary: TestRunSummary) -> TestRunSummary {
    summary.command = None;
    summary.command_truncated = false;
    summary.current_stage = None;
    summary.stages.clear();
    summary.error = None;
    summary.notify_to = None;
    summary.notify_session_id = None;
    summary.registration.planned_stage_names.clear();
    summary
}

pub(crate) fn test_run_minimal_observation(
    mut row: TestRunCommandObservation,
) -> TestRunCommandObservation {
    row.summary = test_run_minimal_summary(row.summary);
    row
}

pub(crate) fn test_run_unavailable_artifact(mut run: TestRunSummary) -> TestRunSummary {
    run.registration.artifact_unavailable = Some(true);
    if matches!(run.state, TestRunState::Running | TestRunState::Unknown) {
        run.state = TestRunState::Unknown;
        run.interrupted = true;
        run.unknown_reason = Some(TestRunUnknownReason::ResultsUnreadable);
        run.current_stage = None;
    }
    run
}

pub(crate) fn test_run_summary_ids(run: &TestRunSummary) -> impl Iterator<Item = &str> {
    std::iter::once(run.run_id.as_str()).chain(
        run.registration
            .superseded_run_ids
            .iter()
            .map(String::as_str),
    )
}

pub(crate) fn test_run_compact_is_installed(
    inner: &impl TestRunProjectionSource,
    row: &TestRunCompacted,
) -> bool {
    test_run_compact_is_installed_with(inner, row, |id| inner.projection_index().find(id).is_some())
}

/// The run ids of the indexed entries, built once by a pass over history rows
/// so each row's installation check is not a linear entry lookup.
pub(crate) fn test_run_indexed_ids(index: &TestRunIndex) -> HashSet<&str> {
    index
        .entries
        .iter()
        .map(|entry| entry.summary.run_id.as_str())
        .collect()
}

/// `indexed(run_id)` answers whether the run is an indexed entry, exactly as
/// `TestRunIndex::find(run_id).is_some()` would.
pub(crate) fn test_run_compact_is_installed_with(
    inner: &impl TestRunProjectionSource,
    row: &TestRunCompacted,
    indexed: impl FnOnce(&str) -> bool,
) -> bool {
    let index = inner.projection_index();
    let registrations = inner.projection_registrations();
    (!row.compacted
        || (index.compactions_durable.contains(&row.summary.run_id)
            && !indexed(&row.summary.run_id)))
        && !registrations.contains_key(&row.summary.run_id)
        && row
            .observations
            .iter()
            .all(|observation| !inner.projection_has_observation(&observation.execution_id))
}

pub(crate) fn test_run_compacted_summary(
    inner: &impl TestRunProjectionSource,
    row: &TestRunCompacted,
) -> TestRunSummary {
    let index = inner.projection_index();
    let mut summary = row.summary.clone();
    summary.registration.causal_binding = row
        .registration
        .as_ref()
        .filter(|registration| registration.typed_launch_admitted)
        .and_then(|registration| registration.causal_binding.clone());
    summary.registration.history_compacted = Some(row.compacted);
    summary.registration.artifact_unavailable = if !row.compacted && !index.scanned_once {
        None
    } else {
        Some(row.artifact_unavailable || (!row.compacted && index.find(&summary.run_id).is_none()))
    };
    summary.registration.compaction_reason = Some(row.reason.clone());
    if !row.compacted {
        if summary.registration.artifact_unavailable == Some(true) {
            summary = test_run_unavailable_artifact(summary);
        }
        summary.registration.restart_would_void_evidence = None;
        summary.registration.restart_evidence_reason =
            "Retained artifact identity does not establish verification settlement or work completion."
                .to_owned();
        return summary;
    }
    let mut unknown = !index.compactions_durable.contains(&summary.run_id)
        || index.compactions_revalidating.contains(&summary.run_id)
        || row.artifact_conflict;
    let mut positive = false;
    for observation in &row.observations {
        let risk = test_run_observation_risk(
            inner,
            observation,
            index.compactions_durable.contains(&summary.run_id),
        );
        positive |= risk == Some(true);
        unknown |= risk.is_none();
    }
    summary.registration.restart_would_void_evidence = if positive {
        Some(true)
    } else if unknown {
        None
    } else {
        Some(false)
    };
    summary.registration.restart_evidence_reason = if positive {
        "Retained exact verification requires settlement or work completion."
    } else if unknown {
        "Retained proof requires current canonical revalidation."
    } else {
        "Durable compact identity retains every resolved execution and verification proof."
    }
    .to_owned();
    summary
}

pub(crate) fn test_run_compaction_eligible(inner: &StateInner, run: &TestRunSummary) -> bool {
    test_run_compaction_eligible_with(inner, run, &test_run_waited_ids(inner))
}

/// Every run id some wait names, read once per selection pass rather than
/// once per candidate run.
pub(crate) fn test_run_waited_ids(inner: &StateInner) -> HashSet<String> {
    inner
        .test_run_waits
        .iter()
        .flat_map(|wait| {
            #[cfg(test)]
            TEST_TEST_RUN_WAIT_VISITS.with(|count| count.set(count.get() + 1));
            wait.run_ids.iter().cloned()
        })
        .collect()
}

/// `waited` is `test_run_waited_ids` of the same state.
fn test_run_compaction_eligible_with(
    inner: &StateInner,
    run: &TestRunSummary,
    waited: &HashSet<String>,
) -> bool {
    let index = &inner.test_runs;
    if !matches!(run.state, TestRunState::Passed | TestRunState::Failed)
        || run.ended_at.is_none()
        || run.registration.restart_would_void_evidence != Some(false)
    {
        return false;
    }
    let ids: HashSet<_> = test_run_summary_ids(run).collect();
    if ids.iter().any(|id| waited.contains(*id))
        || inner
            .test_run_cards
            .get(&run.run_id)
            .is_some_and(|card| !card.terminal)
        || index.registration_failures.contains(&run.run_id)
        || (inner.test_run_registrations.contains_key(&run.run_id)
            && !index.registered.contains(&run.run_id))
        // A record Engram received is still being settled, possibly after a
        // retry: its Settled ack and the owner's notice are written to the
        // live registration only.
        // A binding wait can resume while its original initiating session exists.
        || inner
            .test_run_registrations
            .get(&run.run_id)
            .is_some_and(|registration| {
                matches!(
                    registration.verification_record,
                    Some(TestRunVerificationAck::Received { .. })
                )
                    || (matches!(
                        registration.verification_record,
                        Some(TestRunVerificationAck::BindingRetry { .. })
                    ) && inner.find_session_index(&registration.initiating_session_id).is_some())
            })
        // A settlement notice its owner has not yet received survives a
        // restart only on the live registration; a gone owner never will.
        || inner
            .test_run_registrations
            .get(&run.run_id)
            .is_some_and(|registration| {
                registration.settlement_notice_undelivered
                    && inner
                        .find_session_index(&registration.owning_session_id)
                        .is_some()
            })
    {
        return false;
    }
    let pending = index
        .observation_persistence
        .0
        .lock()
        .expect("test observation mutex poisoned");
    ids.iter()
        .filter_map(|id| inner.test_run_observations.get(*id))
        .all(|row| {
            !row.declared_verdict_pending
                && index.observations_durable.contains(&row.execution_id)
                && !index.observations_failed.contains(&row.execution_id)
                && !pending.contains_key(&row.execution_id)
        })
}

pub(crate) fn test_run_compact_artifact_matches(
    row: &TestRunCompacted,
    disk: &TestRunDisk,
) -> bool {
    disk.run_id == row.summary.run_id
        && disk.owner == row.summary.owner_session_id
        && test_run_path_key(&disk.worktree) == test_run_path_key(&row.summary.worktree)
        && test_run_path_key(&test_run_display_path(&disk.run_dir))
            == test_run_path_key(&row.summary.run_dir)
        && disk.results.as_ref().map(|result| &result.digest) == row.summary.detail_version.as_ref()
        && row.registration.as_ref().is_none_or(|registration| {
            disk.request_identity.as_ref() == Some(&registration.request_identity)
        })
        && row.observations.iter().all(|observation| {
            observation.artifact.as_ref().is_none_or(|artifact| {
                artifact
                    .request_identity
                    .as_ref()
                    .is_none_or(|identity| disk.request_identity.as_ref() == Some(identity))
            })
        })
}

#[cfg(test)]
pub(crate) fn test_run_history_locked(inner: &StateInner, project: Option<&str>) -> TestRunHistory {
    test_run_history_from_projection(inner, &test_run_summaries_locked(inner), project)
}

pub(crate) fn test_run_compacted_history_by_project(
    inner: &impl TestRunProjectionSource,
) -> BTreeMap<Option<String>, (usize, usize)> {
    let mut by_project: BTreeMap<Option<String>, (usize, usize)> = BTreeMap::new();
    let indexed = test_run_indexed_ids(inner.projection_index());
    for row in inner.projection_compacted().values().filter(|row| {
        row.compacted && test_run_compact_is_installed_with(inner, row, |id| indexed.contains(id))
    }) {
        let entry = by_project
            .entry(row.summary.project_id.clone())
            .or_default();
        entry.0 += 1;
        entry.1 += usize::from(
            test_run_compacted_summary(inner, row)
                .registration
                .restart_would_void_evidence
                == Some(false),
        );
    }
    by_project
}

pub(crate) fn test_run_history_from_counts(
    by_project: &BTreeMap<Option<String>, (usize, usize)>,
    runs: &[TestRunSummary],
    project: Option<&str>,
) -> TestRunHistory {
    let (compacted_count, omitted_count) = match project {
        Some(id) => by_project
            .get(&Some(id.to_owned()))
            .copied()
            .unwrap_or((0, 0)),
        None => by_project
            .values()
            .fold((0, 0), |(c, o), &(dc, do_)| (c + dc, o + do_)),
    };
    let unresolved_backlog = runs
        .iter()
        .filter(|run| {
            project.is_none_or(|id| run.project_id.as_deref() == Some(id))
                && run.registration.restart_would_void_evidence != Some(false)
        })
        .count();
    TestRunHistory {
        detail_history_limit: TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
        compacted_count,
        omitted_count,
        unresolved_backlog,
    }
}

#[cfg(test)]
pub(crate) fn test_run_history_from_projection(
    inner: &impl TestRunProjectionSource,
    runs: &[TestRunSummary],
    project: Option<&str>,
) -> TestRunHistory {
    let by_project = test_run_compacted_history_by_project(inner);
    test_run_history_from_counts(&by_project, runs, project)
}

#[derive(Default)]
pub(crate) struct TestRunCompactionTrace {
    pub(crate) population: usize,
    pub(crate) eligible: usize,
    pub(crate) persistence: TestRunTracePersistence,
}

pub(crate) enum TestRunCompactionScope<'a> {
    Unscoped,
    Scoped {
        projects: &'a HashSet<Option<String>>,
        run_ids: &'a HashSet<String>,
        kept_projects: &'a HashSet<Option<String>>,
    },
}

/// Collects the full unscoped terminal compaction candidate population from
/// `inner`. Shared by the production unscoped pass and test equivalence oracles.
pub(crate) fn collect_unscoped_compaction_candidates(inner: &StateInner) -> BTreeSet<String> {
    let mut candidate_ids = BTreeSet::<String>::new();
    for run_id in inner.test_runs.entries.all_terminal_run_ids() {
        candidate_ids.insert(run_id.clone());
    }
    for obs_key in inner.test_run_observations.index().all_terminal_keys() {
        candidate_ids.insert(obs_key.clone());
        if let Some(artifact) = inner
            .test_run_observations
            .get(obs_key)
            .and_then(|row| row.artifact.as_ref())
        {
            candidate_ids.insert(artifact.run_id.clone());
        }
    }
    for run_id in inner.test_run_observations.index().terminal_artifact_runs() {
        candidate_ids.insert(run_id.clone());
    }
    if inner.test_run_compacted.len() > inner.test_runs.compactions_durable.len() {
        for (id, row) in inner.test_run_compacted.iter() {
            if row.compacted
                && !inner.test_runs.compactions_durable.contains(id)
                && matches!(
                    row.summary.state,
                    TestRunState::Passed | TestRunState::Failed
                )
                && row.summary.ended_at.is_some()
            {
                candidate_ids.insert(id.clone());
            }
        }
    }
    candidate_ids
}

/// Marks `run_id` and, by point lookup, the artifact run its observation is
/// associated with as compaction subjects without clearing the global
/// `compaction_examined_revision` marker.
pub(crate) fn mark_compaction_run_locked(inner: &mut StateInner, run_id: &str) {
    let artifact_run_id = inner
        .test_run_observations
        .get(run_id)
        .and_then(|row| row.artifact.as_ref())
        .map(|artifact| artifact.run_id.clone());
    inner
        .test_runs
        .pending_compaction_runs
        .insert(run_id.to_owned());
    if let Some(artifact_run_id) = artifact_run_id {
        inner
            .test_runs
            .pending_compaction_runs
            .insert(artifact_run_id);
    }
}

impl TestRunIndex {
    fn replace_all_compaction_kept(&mut self, mut next: HashMap<Option<String>, BTreeSet<String>>) {
        next.retain(|_, ids| !ids.is_empty());
        self.compaction_kept_project_by_run.clear();
        for (project, ids) in &next {
            for id in ids {
                self.compaction_kept_project_by_run
                    .insert(id.clone(), project.clone());
            }
        }
        self.compaction_kept_by_project = next;
    }

    fn replace_project_compaction_kept(
        &mut self,
        project: Option<String>,
        next_kept: BTreeSet<String>,
    ) {
        if let Some(old_kept) = self.compaction_kept_by_project.remove(&project) {
            for old_id in old_kept {
                if self.compaction_kept_project_by_run.get(&old_id) == Some(&project) {
                    self.compaction_kept_project_by_run.remove(&old_id);
                }
            }
        }
        if !next_kept.is_empty() {
            for new_id in &next_kept {
                if let Some(previous_project) = self
                    .compaction_kept_project_by_run
                    .insert(new_id.clone(), project.clone())
                    && previous_project != project
                    && let Some(other_set) =
                        self.compaction_kept_by_project.get_mut(&previous_project)
                {
                    other_set.remove(new_id);
                    if other_set.is_empty() {
                        self.compaction_kept_by_project.remove(&previous_project);
                    }
                }
            }
            self.compaction_kept_by_project.insert(project, next_kept);
        }
    }
}

impl AppState {
    pub(crate) fn persist_test_run_compacted_locked(
        &self,
        inner: &mut StateInner,
        row: TestRunCompacted,
    ) -> Result<bool> {
        // This private proof save has no visible revision of its own. The
        // scan or compaction delta publishes the corresponding list change.
        let dispatch = self.persist_internal_locked_with_dispatch(inner)?;
        if matches!(dispatch, PersistDispatch::Synchronous) {
            inner
                .test_runs
                .compactions_durable
                .insert(row.summary.run_id.clone());
            inner
                .test_runs
                .compactions_revalidating
                .remove(&row.summary.run_id);
            Ok(true)
        } else if self.queue_test_run_compaction_fence(inner, row) {
            Ok(false)
        } else {
            anyhow::bail!("compaction persistence fence channel closed")
        }
    }
    pub(crate) fn queue_test_run_compaction_fence(
        &self,
        inner: &StateInner,
        row: TestRunCompacted,
    ) -> bool {
        #[cfg(test)]
        if TEST_RUN_COMPACTION_FENCE_SEND_FAIL.with(|flag| flag.replace(false)) {
            return false;
        }
        let pending = &inner.test_runs.compaction_persistence;
        let clock = inner.engram_budget_clock_snapshot();
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::TestRunCompaction(Box::new(row.clone())),
            clock.now() + Duration::from_secs(5),
            clock,
        );
        if self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok()
        {
            pending.insert(row.summary.run_id.clone(), row, waiter);
            true
        } else {
            false
        }
    }
    pub(crate) fn compact_test_runs_locked(&self, inner: &mut StateInner) {
        self.compact_test_runs_traced_locked(inner);
    }

    pub(crate) fn compact_test_runs_traced_locked(
        &self,
        inner: &mut StateInner,
    ) -> TestRunCompactionTrace {
        self.compact_test_runs_scoped_traced_locked(inner, TestRunCompactionScope::Unscoped)
    }

    pub(crate) fn run_pending_test_run_compaction_locked(
        &self,
        inner: &mut StateInner,
        extra_run_ids: HashSet<String>,
        extra_kept_projects: HashSet<Option<String>>,
    ) -> Option<TestRunCompactionTrace> {
        if inner.test_runs.compaction_examined_revision.is_none() {
            inner.test_runs.pending_compaction_projects.clear();
            inner.test_runs.pending_compaction_runs.clear();
            return Some(self.compact_test_runs_traced_locked(inner));
        }
        let projects = std::mem::take(&mut inner.test_runs.pending_compaction_projects);
        let mut run_ids = extra_run_ids;
        run_ids.extend(inner.test_runs.pending_compaction_runs.drain());
        if projects.is_empty() && run_ids.is_empty() && extra_kept_projects.is_empty() {
            return None;
        }
        Some(self.compact_test_runs_scoped_traced_locked(
            inner,
            TestRunCompactionScope::Scoped {
                projects: &projects,
                run_ids: &run_ids,
                kept_projects: &extra_kept_projects,
            },
        ))
    }

    pub(crate) fn compact_test_runs_scoped_traced_locked(
        &self,
        inner: &mut StateInner,
        scope: TestRunCompactionScope<'_>,
    ) -> TestRunCompactionTrace {
        // One canonical population, terminal time + stable identity, including
        // the explicit null-project bucket. Unknown obligations are unbounded.
        // Narrow to marked runs plus the last pass's kept and pending runs for
        // their projects (or project-wide candidates when an observation or
        // compaction fence queued a project) instead of rebuilding and sorting
        // every ineligible historical run under `StateInner`.
        let projects_stamp = inner.projects.stamp();
        let effective_scope = match scope {
            TestRunCompactionScope::Scoped { .. }
                if inner.test_runs.last_compaction_projects_stamp.as_ref()
                    != Some(&projects_stamp) =>
            {
                TestRunCompactionScope::Unscoped
            }
            other => other,
        };
        let mut candidate_ids = BTreeSet::<String>::new();
        let mut runs = Vec::<TestRunSummary>::new();
        let mut already_examined = HashSet::<String>::new();
        let examined_projects: Option<HashSet<Option<String>>> = match effective_scope {
            TestRunCompactionScope::Scoped {
                projects,
                run_ids,
                kept_projects,
            } => {
                // Keep the registered-terminal cache cursor current on every
                // scoped pass (including run-only passes) so interleaved
                // registration or observation updates do not overflow the
                // bounded dirty-key log before a later project-wide pass,
                // while keeping run-only passes off global rebuild if a single
                // burst already overflowed the dirty-key log between passes.
                #[cfg_attr(not(test), allow(unused_variables))]
                let intersection_refresh_visits = {
                    let mut cache =
                        std::mem::take(&mut inner.test_runs.registered_terminal_by_project_cache);
                    let visits = if projects.is_empty() {
                        cache.refresh_incremental_only(
                            &inner.test_run_registrations,
                            &inner.test_run_observations,
                        )
                    } else {
                        cache.refresh_if_needed(
                            &inner.test_run_registrations,
                            &inner.test_run_observations,
                        )
                    };
                    inner.test_runs.registered_terminal_by_project_cache = cache;
                    visits
                };
                #[cfg(test)]
                TEST_RUN_COMPACTION_INTERSECTION_VISITS
                    .with(|count| count.set(count.get() + intersection_refresh_visits));
                if !projects.is_empty() {
                    let obs_index = inner.test_run_observations.index();
                    for project in projects {
                        for run_id in inner.test_runs.entries.terminal_for_project(project) {
                            candidate_ids.insert(run_id.clone());
                        }
                        for obs_key in obs_index.terminal_for_project(project) {
                            candidate_ids.insert(obs_key.clone());
                            if let Some(artifact) = inner
                                .test_run_observations
                                .get(obs_key)
                                .and_then(|row| row.artifact.as_ref())
                            {
                                candidate_ids.insert(artifact.run_id.clone());
                            }
                        }
                        for reg_id in inner
                            .test_runs
                            .registered_terminal_by_project_cache
                            .for_project(project)
                        {
                            #[cfg(test)]
                            TEST_RUN_COMPACTION_INTERSECTION_VISITS
                                .with(|count| count.set(count.get() + 1));
                            candidate_ids.insert(reg_id.clone());
                        }
                    }
                }
                let mut expanded_run_ids = BTreeSet::<String>::new();
                for run_id in run_ids {
                    expanded_run_ids.insert(run_id.clone());
                    if let Some(artifact) = inner
                        .test_run_observations
                        .get(run_id)
                        .and_then(|row| row.artifact.as_ref())
                    {
                        expanded_run_ids.insert(artifact.run_id.clone());
                    }
                }
                let mut run_touched_projects: HashSet<Option<String>> = kept_projects.clone();
                if !expanded_run_ids.is_empty() {
                    run_touched_projects.extend(
                        inner
                            .test_runs
                            .compaction_persistence
                            .projects_for_runs(&expanded_run_ids),
                    );
                }
                for run_id in &expanded_run_ids {
                    if let Some(old_project) =
                        inner.test_runs.compaction_kept_project_by_run.get(run_id)
                    {
                        run_touched_projects.insert(old_project.clone());
                    }
                    already_examined.insert(run_id.clone());
                    #[cfg(test)]
                    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED
                        .with(|count| count.set(count.get() + 1));
                    if let Some(run) = test_run_compaction_summary(inner, run_id) {
                        run_touched_projects.insert(run.project_id.clone());
                        runs.push(run);
                    }
                }
                for project in &run_touched_projects {
                    if projects.contains(project) {
                        continue;
                    }
                    if let Some(kept_ids) = inner.test_runs.compaction_kept_by_project.get(project)
                    {
                        for kept_id in kept_ids {
                            if !already_examined.contains(kept_id) {
                                candidate_ids.insert(kept_id.clone());
                            }
                        }
                    }
                }
                let mut all_examined = projects.clone();
                all_examined.extend(run_touched_projects);
                inner
                    .test_runs
                    .compaction_persistence
                    .collect_ids_for_projects(&all_examined, &already_examined, &mut candidate_ids);
                Some(all_examined)
            }
            TestRunCompactionScope::Unscoped => {
                // Keep the registered-terminal cache warm for any later
                // project-wide pass after an unscoped pass.
                {
                    let mut cache =
                        std::mem::take(&mut inner.test_runs.registered_terminal_by_project_cache);
                    cache.refresh_if_needed(
                        &inner.test_run_registrations,
                        &inner.test_run_observations,
                    );
                    inner.test_runs.registered_terminal_by_project_cache = cache;
                }
                candidate_ids.extend(collect_unscoped_compaction_candidates(inner));
                None
            }
        };
        runs.reserve(candidate_ids.len());
        for run_id in candidate_ids {
            if already_examined.contains(&run_id) {
                continue;
            }
            #[cfg(test)]
            TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|count| count.set(count.get() + 1));
            let Some(run) = test_run_compaction_summary(inner, &run_id) else {
                continue;
            };
            if examined_projects
                .as_ref()
                .is_some_and(|projects| !projects.contains(&run.project_id))
            {
                continue;
            }
            runs.push(run);
        }
        let mut trace = TestRunCompactionTrace {
            population: runs.len(),
            ..Default::default()
        };
        runs.sort_by(|a, b| {
            b.ended_at
                .cmp(&a.ended_at)
                .then_with(|| a.run_id.cmp(&b.run_id))
        });
        let mut kept_by_project = HashMap::<Option<String>, BTreeSet<String>>::new();
        let mut retry = false;
        // Nothing below changes a wait, so one read serves the whole pass.
        let waited = test_run_waited_ids(inner);
        for run in runs {
            if !test_run_compaction_eligible_with(inner, &run, &waited) {
                continue;
            }
            trace.eligible += 1;
            let kept_set = kept_by_project.entry(run.project_id.clone()).or_default();
            if kept_set.len() < TEST_RUN_TERMINAL_RUNS_PER_PROJECT {
                kept_set.insert(run.run_id.clone());
                continue;
            }
            if inner
                .test_runs
                .compaction_persistence
                .contains_key(&run.run_id)
            {
                continue;
            }
            let ids: BTreeSet<_> = test_run_summary_ids(&run).collect();
            // Preserve the canonical execution order in the durable proof.
            let observations = ids
                .iter()
                .filter_map(|id| inner.test_run_observations.get(*id))
                .cloned()
                .map(test_run_minimal_observation)
                .collect();
            let disk = inner
                .test_runs
                .entries
                .with_run_id(&run.run_id)
                .next()
                .map(|entry| &entry.disk);
            let compacted = TestRunCompacted {
                compacted: true,
                request_identity: disk.and_then(|disk| disk.request_identity.clone()),
                request_stamp: disk.and_then(|disk| disk.request_stamp),
                results_stamp: disk.and_then(|disk| disk.results_stamp),
                registration: inner.test_run_registrations.get(&run.run_id).cloned().map(
                    |mut registration| {
                        registration.stage_names.clear();
                        registration
                    },
                ),
                observations,
                artifact_unavailable: run.run_dir.is_empty(),
                summary: test_run_minimal_summary(run),
                reason: "Resolved terminal detail exceeds the per-project history limit."
                    .to_owned(),
                artifact_conflict: false,
            };
            let id = compacted.summary.run_id.clone();
            let previous = inner
                .test_run_compacted
                .insert(id.clone(), compacted.clone());
            let persisted = self.persist_test_run_compacted_locked(inner, compacted.clone());
            trace.persistence.observe_compaction(&persisted);
            match persisted {
                Ok(true) => {
                    // Finishing/publication may call their own persistence owners;
                    // this trace observes the proof save, not those nested calls.
                    trace.persistence.unobserved_helpers += 2;
                    retry |= !self.finish_test_run_compaction_locked(inner, &compacted);
                    self.publish_test_run_compact_risk_locked(inner, &compacted);
                }
                Ok(false) => {}
                Err(_) => {
                    retry = true;
                    if let Some(previous) = previous {
                        inner.test_run_compacted.insert(id, previous);
                    } else {
                        inner.test_run_compacted.remove(&id);
                    }
                }
            }
        }
        if !retry {
            match examined_projects {
                None => {
                    inner.test_runs.replace_all_compaction_kept(kept_by_project);
                    inner.test_runs.last_compaction_projects_stamp = Some(projects_stamp);
                    inner.test_runs.pending_compaction_projects.clear();
                    inner.test_runs.pending_compaction_runs.clear();
                }
                Some(projects) => {
                    for project in projects {
                        let next_kept = kept_by_project.remove(&project).unwrap_or_default();
                        inner
                            .test_runs
                            .replace_project_compaction_kept(project, next_kept);
                    }
                }
            }
        }
        inner.test_runs.compaction_examined_revision = (!retry).then_some(inner.revision);
        trace
    }

    fn finish_test_run_compaction_locked(
        &self,
        inner: &mut StateInner,
        expected: &TestRunCompacted,
    ) -> bool {
        let id = &expected.summary.run_id;
        if inner.test_run_compacted.get(id) != Some(expected) {
            return false;
        }
        let current = test_run_compaction_summary(inner, id);
        if !current.as_ref().is_some_and(|run| {
            test_run_compaction_eligible(inner, run)
                && test_run_minimal_summary(run.clone()) == expected.summary
        }) {
            return false;
        }
        if expected.observations.iter().any(|row| {
            inner
                .test_run_observations
                .get(&row.execution_id)
                .is_none_or(|actual| test_run_minimal_observation(actual.clone()) != *row)
        }) {
            return false;
        }
        if expected.registration.as_ref().is_some_and(|row| {
            inner.test_run_registrations.get(id).is_none_or(|actual| {
                let mut actual = actual.clone();
                actual.stage_names.clear();
                // Unlike an identity read, retirement requires the complete
                // retained evidence in the durable survivor. A newly appended
                // native completion defers retirement until that copy is saved.
                actual != *row
            })
        }) {
            return false;
        }
        // The exact survivor/proofs are already durable. A subsequent removal
        // commit may fail; then retain all old detail and retry on a later tick.
        let registration = inner.test_run_registrations.remove(id);
        // Process-local; a restored registration's next look finds it again.
        inner.test_run_unassociated_receipts.remove(id);
        inner.test_run_record_pending.remove(id);
        inner.test_run_record_final_at_scan.remove(id);
        inner.test_run_record_bodies_built.remove(id);
        inner.test_run_record_looks_in_flight.remove(id);
        inner.test_run_record_look_published.remove(id);
        inner.test_run_record_wait_follow_up_after.remove(id);
        let observations: Vec<_> = expected
            .observations
            .iter()
            .filter_map(|row| inner.test_run_observations.remove(&row.execution_id))
            .collect();
        if self.commit_locked_with_persist_dispatch(inner).is_err() {
            if let Some(registration) = registration {
                inner
                    .test_run_registrations
                    .insert(id.clone(), registration);
            }
            for row in observations {
                inner
                    .test_run_observations
                    .insert(row.execution_id.clone(), row);
            }
            return false;
        }
        let has_card = inner.test_run_cards.contains_key(id);
        let index = &mut inner.test_runs;
        index.entries.remove_run_id(id);
        index.parsed.remove_run_id(id);
        index.first_sight.remove(id);
        index.remove_excerpt_need(id);
        if has_card {
            index.unindexed_card_ids.insert(id.clone());
        }
        for row in &expected.observations {
            index.observations_durable.remove(&row.execution_id);
            index.observations_failed.remove(&row.execution_id);
        }
        true
    }

    pub(crate) fn step_test_run_compaction(&self) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let pending = inner.test_runs.compaction_persistence.clone();
        let completed = pending.collect_completed();
        let mut failed_revalidations = Vec::new();
        for (id, row, result) in completed {
            pending.remove(&id);
            let mut affected = vec![row.summary.project_id.clone()];
            if let Some(entry) = inner.test_runs.entries.with_run_id(&id).next() {
                affected.push(test_run_effective_project_id(&inner, entry));
            } else if let Some(reg) = inner.test_run_registrations.get(&id) {
                affected.push(reg.project_id.clone());
            }
            if let Some(live_compacted) = inner.test_run_compacted.get(&id) {
                affected.push(live_compacted.summary.project_id.clone());
            }
            inner.test_runs.pending_compaction_projects.extend(affected);
            if result.is_ok() && inner.test_run_compacted.get(&id) == Some(&row) {
                inner.test_runs.compaction_revalidation_retry.remove(&id);
                inner.test_runs.compactions_revalidating.remove(&id);
                inner.test_runs.compactions_durable.insert(id);
                // Even a refused finish is followed by fresh selection below;
                // its exact current inputs decide whether to retain/retry it.
                self.finish_test_run_compaction_locked(&mut inner, &row);
                self.publish_test_run_compact_risk_locked(&mut inner, &row);
            } else if inner.test_runs.compactions_revalidating.contains(&id)
                && inner
                    .test_run_compacted
                    .get(&id)
                    .is_some_and(|current| test_run_compact_is_installed(&inner, current))
            {
                // Preserve exact-row confirmation above, and schedule a fresh
                // fence for the current installed row on the next tick when a
                // fence failed, expired, or saw concurrent metadata drift
                // (e.g. `artifact_unavailable` updated by the scanner).
                failed_revalidations.push(id);
            }
        }
        self.retry_compaction_revalidation_proofs_locked(&mut inner);
        for id in failed_revalidations {
            if inner.test_runs.compactions_revalidating.contains(&id)
                && inner
                    .test_run_compacted
                    .get(&id)
                    .is_some_and(|current| test_run_compact_is_installed(&inner, current))
            {
                inner.test_runs.compaction_revalidation_retry.insert(id);
            }
        }
        // Select again only for the affected project(s) or run(s) queued by
        // fence settlement or run-level writers, or globally when a writer or
        // failed pass cleared `compaction_examined_revision`. Fences are polled
        // above on every tick. Another subsystem's revision does not select.
        // Deferring a selection never removes detail.
        self.run_pending_test_run_compaction_locked(&mut inner, HashSet::new(), HashSet::new());
    }

    fn retry_compaction_revalidation_proofs_locked(&self, inner: &mut StateInner) {
        if inner.test_runs.compaction_revalidation_retry.is_empty() {
            return;
        }
        let mut retries: Vec<(String, TestRunCompacted)> =
            std::mem::take(&mut inner.test_runs.compaction_revalidation_retry)
                .into_iter()
                .filter_map(|id| {
                    if !inner.test_runs.compactions_revalidating.contains(&id)
                        || inner.test_runs.compaction_persistence.contains_key(&id)
                    {
                        return None;
                    }
                    let current = inner.test_run_compacted.get(&id)?;
                    test_run_compact_is_installed(inner, current).then(|| (id, current.clone()))
                })
                .collect();
        if retries.is_empty() {
            return;
        }
        retries.sort_by(|a, b| a.0.cmp(&b.0));
        match self.persist_internal_locked_with_dispatch(inner) {
            Ok(PersistDispatch::Synchronous) => {
                for (id, row) in retries {
                    inner.test_runs.compactions_revalidating.remove(&id);
                    inner.test_runs.compactions_durable.insert(id);
                    self.publish_test_run_compact_risk_locked(inner, &row);
                }
            }
            Ok(PersistDispatch::BackgroundQueued) => {
                let mut unfenced = Vec::new();
                for (id, row) in retries {
                    if !self.queue_test_run_compaction_fence(inner, row.clone()) {
                        unfenced.push((id, row));
                    }
                }
                if !unfenced.is_empty() {
                    if self.persist_synchronous_locked(inner).is_ok() {
                        for (id, row) in unfenced {
                            inner.test_runs.compactions_revalidating.remove(&id);
                            inner.test_runs.compactions_durable.insert(id);
                            self.publish_test_run_compact_risk_locked(inner, &row);
                        }
                    } else {
                        for (id, _) in unfenced {
                            inner.test_runs.compaction_revalidation_retry.insert(id);
                        }
                    }
                }
            }
            Err(_) => {
                for (id, _) in retries {
                    inner.test_runs.compaction_revalidation_retry.insert(id);
                }
            }
        }
    }

    pub(crate) fn publish_test_run_compact_risk_locked(
        &self,
        inner: &mut StateInner,
        row: &TestRunCompacted,
    ) {
        if !test_run_compact_is_installed(inner, row) {
            return;
        }
        let run = test_run_compacted_summary(inner, row);
        if let Ok(revision) = self.commit_delta_locked(inner) {
            let event = if run.registration.restart_would_void_evidence == Some(false) {
                DeltaEvent::TestRunRemoved {
                    revision,
                    run_id: run.run_id,
                }
            } else {
                DeltaEvent::TestRunChanged { revision, run }
            };
            self.publish_delta_locked(inner, event);
        }
    }

    pub(crate) fn revalidate_test_run_compacted_locked(
        &self,
        inner: &mut StateInner,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
        read: &Arc<EngramNamedRootReadResponse>,
    ) -> Vec<TestRunCompacted> {
        let generation = read.latest_event.as_ref().map(|event| event.generation);
        let mut changed = Vec::new();
        let mut validated = Vec::new();
        // The exact lifecycle's compacted bucket, in key order, replaces the
        // full compacted scan; the original predicates still decide.
        let key = TestRunLifecycleKey::new(
            store,
            &binding.root_execution_id,
            &binding.work_id,
            &binding.run_id,
            &binding.claim_id,
        );
        let rows: Vec<String> = inner
            .test_run_compacted
            .index()
            .lifecycle(&key)
            .cloned()
            .collect();
        #[cfg(test)]
        TEST_TEST_RUN_INDEXED_CANDIDATES.with(|count| count.set(count.get() + rows.len()));
        for row_key in &rows {
            // Revalidation fills only nested lifecycle reads: no indexed field.
            let revalidated = inner
                .test_run_compacted
                .update_unindexed_fields(row_key, |row| {
                    let mut updated = false;
                    for observation in &mut row.observations {
                        let Some(first) = observation.evidence.iter().position(|association| {
                            test_run_lifecycle_binding_matches(association, store, binding)
                        }) else {
                            continue;
                        };
                        for association in &mut observation.evidence[first..] {
                            if test_run_lifecycle_binding_matches(association, store, binding)
                                && generation == association.source_basis.source_root_generation
                            {
                                association.lifecycle_read = Some(Arc::clone(read));
                                validated.push((
                                    observation.execution_id.clone(),
                                    association.producer_observation_id.clone(),
                                ));
                                updated = true;
                            }
                        }
                    }
                    updated.then(|| row.clone())
                });
            if let Some(Some(row)) = revalidated {
                changed.push(row);
            }
        }
        if !validated.is_empty() {
            inner.test_runs.lifecycle_revalidated.extend(validated);
        }
        // The caller persists live and compacted changes together, retaining
        // the same per-row exact fences and revalidation flags.
        changed
    }
}
