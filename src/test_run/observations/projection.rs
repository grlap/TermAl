// Immutable inputs for the existing test-run projection. A scan materializes
// summaries off-lock, then validates these exact inputs at its commit cut.
// This is disposable work, not a cache; unstamped mutations are compared too.
// A child module of test_run/observations.rs, beside its borrowed projection owner.
// Session bodies, runtime state and persistence waiters are not summary inputs.

use super::{TestRunCommandObservation, TestRunProjection};
use crate::federation::mailbox::mailbox_reference_handle;
use crate::message_sequence::SequenceStamp;
use crate::persist::PersistMetadataStamp;
use crate::state::StateInner;
use crate::test_run::compaction::{TestRunCompacted, test_run_compacted_history_by_project};
use crate::test_run::history_store::{DirtyKeyEpoch, TrackedStringSet};
use crate::test_run::observations::test_run_project_history;
use crate::test_run::overview::test_run_attention_ids;
use crate::test_run::registration::{TestRunRegistration, test_run_terminal_digest_matches};
use crate::test_run::{
    TestRunEntry, TestRunIndex, TestRunScanned, TestRunSummary, test_run_summary_from_observations,
};
use crate::test_run::{test_run_display_path, test_run_list_order, test_run_path_key};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(test)]
thread_local! {
    /// Number of per-row comparisons performed by `TestRunProjectionCut::matches`
    /// when collection mutation stamps do not short-circuit in O(1).
    pub(crate) static TEST_PROJECTION_CUT_ROW_CHECKS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of `lifecycle_revalidated` entries visited during
    /// `TestRunProjectionCut::capture`.
    pub(crate) static TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of `test_run_project_entries` executions (off-lock + fallback).
    pub(crate) static TEST_RUN_PROJECTION_BUILDS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of sessions visited while capturing or validating a projection cut.
    pub(crate) static TEST_PROJECTION_SESSION_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of history rows (entries, registrations, observations, compacted)
    /// cloned under `StateInner` during `TestRunHistoryCut::capture` or
    /// `capture_from` (and `TestRunProjectionCut::capture_history`).
    pub(crate) static TEST_RUN_HISTORY_CUT_CLONED_ROWS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Number of off-lock full history materializations performed by
    /// `TestRunHistoryCut::materialize_source_off_lock`.
    pub(crate) static TEST_RUN_HISTORY_MATERIALIZATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(crate) struct TestRunProjectionSession {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) hidden: bool,
    pub(crate) child: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TestRunProjectionSessionRef<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) hidden: bool,
    pub(crate) child: bool,
}

pub(crate) struct TestRunProjectionCarried {
    pub(crate) run_directory: Option<PathBuf>,
    pub(crate) terminal_digest: Option<String>,
    pub(crate) terminal_conflict: bool,
    pub(crate) ambiguous: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TestRunProjectionCarriedRef<'a> {
    pub(crate) run_directory: Option<&'a FsPath>,
    pub(crate) terminal_digest: Option<&'a str>,
    pub(crate) terminal_conflict: bool,
    pub(crate) ambiguous: bool,
}

// Both the live model and an owned cut use the same proof/summary functions.
// Keeping their readable surface explicit makes new summary inputs an audit.
pub(crate) trait TestRunProjectionSource {
    fn projection_index(&self) -> &TestRunIndex;
    fn projection_registrations(&self) -> &BTreeMap<String, TestRunRegistration>;
    fn projection_observations(&self) -> &BTreeMap<String, TestRunCommandObservation>;
    fn projection_compacted(&self) -> &BTreeMap<String, TestRunCompacted>;
    fn projection_project_exists(&self, id: &str) -> bool;
    fn projection_sessions(&self) -> impl Iterator<Item = TestRunProjectionSessionRef<'_>>;
    fn projection_carried(&self) -> impl Iterator<Item = TestRunProjectionCarriedRef<'_>>;
    fn projection_session_by_id(&self, id: &str) -> Option<TestRunProjectionSessionRef<'_>> {
        self.projection_sessions().find(|row| row.id == id)
    }
    fn projection_has_observation(&self, id: &str) -> bool {
        self.projection_observations().contains_key(id)
    }
}

impl TestRunProjectionSource for StateInner {
    fn projection_index(&self) -> &TestRunIndex {
        &self.test_runs
    }
    fn projection_registrations(&self) -> &BTreeMap<String, TestRunRegistration> {
        &self.test_run_registrations
    }
    fn projection_observations(&self) -> &BTreeMap<String, TestRunCommandObservation> {
        &self.test_run_observations
    }
    fn projection_compacted(&self) -> &BTreeMap<String, TestRunCompacted> {
        &self.test_run_compacted
    }
    fn projection_project_exists(&self, id: &str) -> bool {
        self.projects.iter().any(|project| project.id == id)
    }
    fn projection_session_by_id(&self, id: &str) -> Option<TestRunProjectionSessionRef<'_>> {
        let record = &self.sessions[self.find_session_index(id)?];
        // Child status has no role in exact-id resolution.
        Some(TestRunProjectionSessionRef {
            id: &record.session.id,
            name: &record.session.name,
            hidden: record.hidden,
            child: false,
        })
    }
    fn projection_sessions(&self) -> impl Iterator<Item = TestRunProjectionSessionRef<'_>> {
        let children: HashSet<_> = self
            .delegations
            .iter()
            .map(|row| row.child_session_id.as_str())
            .collect();
        self.sessions
            .iter()
            .map(move |record| TestRunProjectionSessionRef {
                id: &record.session.id,
                name: &record.session.name,
                hidden: record.hidden,
                child: children.contains(record.session.id.as_str()),
            })
    }
    fn projection_carried(&self) -> impl Iterator<Item = TestRunProjectionCarriedRef<'_>> {
        self.sessions
            .iter()
            .flat_map(|record| &record.engram.carried_checks)
            .map(|check| TestRunProjectionCarriedRef {
                run_directory: check.run_directory.as_deref(),
                terminal_digest: check.terminal_digest.as_deref(),
                terminal_conflict: check.terminal_conflict,
                ambiguous: check.ambiguous,
            })
    }
}

pub(crate) fn test_run_projection_carried_matches(
    source: &impl TestRunProjectionSource,
    directory: &FsPath,
    digest: Option<&str>,
    require_unambiguous: bool,
) -> bool {
    source.projection_carried().any(|check| {
        check.run_directory.is_some_and(|path| {
            test_run_path_key(&test_run_display_path(path))
                == test_run_path_key(&test_run_display_path(directory))
        }) && check
            .terminal_digest
            .is_some_and(|terminal| test_run_terminal_digest_matches(digest, terminal))
            && (!require_unambiguous || (!check.terminal_conflict && !check.ambiguous))
    })
}

pub(crate) fn test_run_project_entries(
    source: &impl TestRunProjectionSource,
    scanned: &[TestRunScanned],
) -> Vec<TestRunEntry> {
    #[cfg(test)]
    TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(c.get() + 1));
    let projection = TestRunProjection::new(source);
    scanned
        .iter()
        .map(|run| TestRunEntry {
            summary: test_run_summary_from_observations(
                source,
                run,
                projection.observations(&run.disk.run_id).iter().copied(),
            ),
            disk: run.disk.clone(),
            discovered_project_id: run.project_id.clone(),
        })
        .collect()
}

impl<T: std::ops::Deref<Target = StateInner>> TestRunProjectionSource for T {
    fn projection_index(&self) -> &TestRunIndex {
        (**self).projection_index()
    }
    fn projection_registrations(&self) -> &BTreeMap<String, TestRunRegistration> {
        (**self).projection_registrations()
    }
    fn projection_observations(&self) -> &BTreeMap<String, TestRunCommandObservation> {
        (**self).projection_observations()
    }
    fn projection_compacted(&self) -> &BTreeMap<String, TestRunCompacted> {
        (**self).projection_compacted()
    }
    fn projection_project_exists(&self, id: &str) -> bool {
        (**self).projection_project_exists(id)
    }
    fn projection_sessions(&self) -> impl Iterator<Item = TestRunProjectionSessionRef<'_>> {
        (**self).projection_sessions()
    }
    fn projection_carried(&self) -> impl Iterator<Item = TestRunProjectionCarriedRef<'_>> {
        (**self).projection_carried()
    }
    fn projection_session_by_id(&self, id: &str) -> Option<TestRunProjectionSessionRef<'_>> {
        (**self).projection_session_by_id(id)
    }
}

pub(crate) struct TestRunProjectionScope {
    pub(crate) complete: bool,
    pub(crate) run_ids: HashSet<String>,
    pub(crate) references: HashSet<String>,
    reference_names: HashSet<String>,
    pub(crate) paths: HashSet<String>,
}

impl TestRunProjectionScope {
    pub(crate) fn new(scanned: &[TestRunScanned]) -> Self {
        let references: HashSet<_> = scanned
            .iter()
            .flat_map(|run| run.disk.owner.iter().chain(run.disk.notify_to.iter()))
            .map(|reference| reference.trim().to_owned())
            .collect();
        Self {
            complete: false,
            run_ids: scanned.iter().map(|run| run.disk.run_id.clone()).collect(),
            reference_names: references
                .iter()
                .map(|reference| reference.to_ascii_lowercase())
                .collect(),
            references,
            paths: scanned
                .iter()
                .map(|run| run.disk.run_dir_key().to_owned())
                .collect(),
        }
    }
    pub(crate) fn observation(&self, row: &TestRunCommandObservation) -> bool {
        self.complete
            || row
                .artifact
                .as_ref()
                .is_some_and(|artifact| self.run_ids.contains(&artifact.run_id))
    }
    pub(crate) fn session(&self, row: TestRunProjectionSessionRef<'_>) -> bool {
        self.complete
            || self.references.contains(row.id)
            || self
                .reference_names
                .contains(&row.name.to_ascii_lowercase())
    }
    pub(crate) fn carried(&self, row: TestRunProjectionCarriedRef<'_>) -> bool {
        self.complete
            || row.run_directory.is_some_and(|path| {
                self.paths
                    .contains(&test_run_path_key(&test_run_display_path(path)))
            })
    }
}

fn test_run_selected_map_matches<T: PartialEq>(
    saved: &BTreeMap<String, T>,
    live: &BTreeMap<String, T>,
    select: impl Fn(&T) -> bool,
) -> bool {
    let mut count = 0;
    for (key, row) in live.iter().filter(|(_, row)| select(row)) {
        count += 1;
        if saved.get(key) != Some(row) {
            return false;
        }
    }
    count == saved.len()
}

fn test_run_lifecycle_revalidated_for_id<'a>(
    set: &'a BTreeSet<(String, String)>,
    id: &str,
) -> impl Iterator<Item = &'a (String, String)> {
    set.range((
        std::ops::Bound::Included((id.to_owned(), String::new())),
        std::ops::Bound::Unbounded,
    ))
    .take_while(move |(entry_id, _)| entry_id == id)
}

struct TestRunProjectionCutStamps {
    registrations: PersistMetadataStamp,
    compacted: PersistMetadataStamp,
    observations: PersistMetadataStamp,
    entries: PersistMetadataStamp,
    registered: PersistMetadataStamp,
    registration_failures: PersistMetadataStamp,
    compactions_durable: PersistMetadataStamp,
    compactions_revalidating: PersistMetadataStamp,
    observations_durable: PersistMetadataStamp,
    observations_failed: PersistMetadataStamp,
    lifecycle_revalidated: PersistMetadataStamp,
    cards: PersistMetadataStamp,
    waits: PersistMetadataStamp,
    delegations: PersistMetadataStamp,
    sessions: SequenceStamp,
    observation_persistence_ids: Vec<String>,
}

pub(crate) struct TestRunProjectionCut {
    pub(crate) attention_ids: HashSet<String>,
    pub(crate) scope: TestRunProjectionScope,
    /// True when `!scope.complete` and every session reference in
    /// `scope.references` resolved directly by session ID (or is a mailbox
    /// handle that `test_run_resolve_session` ignores), so neither display-name
    /// scanning nor `inner.delegations` child checks affect summary resolution.
    all_refs_exact_ids: bool,
    /// Maps `inner.sessions` index -> position in `self.sessions` when
    /// `all_refs_exact_ids` is true so dirty-index validation runs in O(dirty).
    exact_session_indices: HashMap<usize, usize>,
    /// Indices in `inner.sessions` that contributed to `self.carried` at
    /// capture time, so dirty-index validation checks carried checks in O(dirty).
    carried_session_indices: HashSet<usize>,
    observation_ids: HashSet<String>,
    observation_presence: BTreeMap<String, bool>,
    pub(crate) project_ids: HashSet<String>,
    pub(crate) index: TestRunIndex,
    pub(crate) registrations: BTreeMap<String, TestRunRegistration>,
    pub(crate) observations: BTreeMap<String, TestRunCommandObservation>,
    pub(crate) compacted: BTreeMap<String, TestRunCompacted>,
    pub(crate) projects: Vec<String>,
    pub(crate) sessions: Vec<TestRunProjectionSession>,
    pub(crate) carried: Vec<TestRunProjectionCarried>,
    // Exact collection mutation stamps captured alongside the cut. Because
    // every mutation or replacement of each wrapped store/set bumps its stamp,
    // an equal stamp proves zero changes in O(1) without iterating thousands of
    // historical compacted rows under `StateInner`; any stamp mismatch falls
    // back to exact per-row comparison so no-op borrows still hit accurately,
    // and refreshes the validated live stamps on an equal fallback so the next
    // hit returns to O(1).
    stamps: Mutex<TestRunProjectionCutStamps>,
}

impl TestRunProjectionCut {
    // The same summary/proof inputs as a scanner cut, covering the complete
    // catalogue for off-lock overview and paged reads. No files, runtime
    // handles, persistence waiters, or mutable StateInner borrow escape.
    pub(crate) fn capture_history(inner: &StateInner) -> Self {
        let run_ids = inner
            .test_runs
            .entries
            .iter()
            .map(|row| row.summary.run_id.clone())
            .chain(inner.test_run_registrations.keys().cloned())
            .chain(inner.test_run_compacted.keys().cloned())
            .collect();
        Self::capture(
            inner,
            TestRunProjectionScope {
                complete: true,
                run_ids,
                references: HashSet::new(),
                reference_names: HashSet::new(),
                paths: HashSet::new(),
            },
        )
    }

    pub(crate) fn capture(inner: &StateInner, mut scope: TestRunProjectionScope) -> Self {
        // Candidate rows are selected by artifact run id before the shared
        // exact association predicates run. Validation repeats that selection
        // over live rows, so a previously absent/newly relevant association
        // cannot be hidden by retaining only the old candidate keys.
        let observations: BTreeMap<_, _> = if scope.complete {
            inner
                .test_run_observations
                .iter()
                .map(|(key, row)| (key.clone(), row.clone()))
                .collect()
        } else {
            let mut selected = BTreeMap::new();
            for id in &scope.run_ids {
                for key in inner.test_run_observations.index().artifact_run(id) {
                    if let Some(row) = inner.test_run_observations.get(key)
                        && scope.observation(row)
                    {
                        selected.entry(key.clone()).or_insert_with(|| row.clone());
                    }
                }
            }
            selected
        };
        let compacted: BTreeMap<_, _> = scope
            .run_ids
            .iter()
            .filter_map(|id| {
                inner
                    .test_run_compacted
                    .get(id)
                    .map(|row| (id.clone(), row.clone()))
            })
            .collect();
        scope.paths.extend(
            compacted
                .values()
                .map(|row| test_run_path_key(&row.summary.run_dir)),
        );
        let observation_presence: BTreeMap<_, _> = compacted
            .values()
            .flat_map(|row| &row.observations)
            .map(|row| {
                (
                    row.execution_id.clone(),
                    inner.test_run_observations.contains_key(&row.execution_id),
                )
            })
            .collect();
        // Installation only needs presence of retained execution ids. Do not
        // clone unrelated live rows just to answer that membership question.
        let observation_ids: HashSet<_> = observations
            .values()
            .map(|row| row.execution_id.clone())
            .chain(observation_presence.keys().cloned())
            .collect();
        let registrations: BTreeMap<_, _> = scope
            .run_ids
            .iter()
            .filter_map(|id| {
                inner
                    .test_run_registrations
                    .get(id)
                    .map(|row| (id.clone(), row.clone()))
            })
            .collect();
        let project_ids: HashSet<_> = registrations
            .values()
            .filter_map(|row| row.project_id.clone())
            .collect();
        let run_markers = |markers: &HashSet<String>| -> TrackedStringSet {
            scope
                .run_ids
                .iter()
                .filter(|id| markers.contains(*id))
                .cloned()
                .collect()
        };
        let observation_markers = |markers: &HashSet<String>| -> TrackedStringSet {
            observation_ids
                .iter()
                .filter(|id| markers.contains(*id))
                .cloned()
                .collect()
        };
        // Only fields read by summary/proof projection, never the disk parse
        // cache, cards, scheduling state, mutexes or persistence waiters.
        let entries_vec: Vec<TestRunEntry> = if scope.complete {
            inner.test_runs.entries.iter().cloned().collect()
        } else {
            let mut positions = Vec::new();
            for id in &scope.run_ids {
                if let Some(run_positions) = inner.test_runs.entries.positions.get(id) {
                    positions.extend(run_positions.iter().copied());
                }
            }
            positions.sort_unstable();
            positions
                .into_iter()
                .filter_map(|pos| inner.test_runs.entries.get(pos).cloned())
                .collect()
        };
        if scope.complete {
            #[cfg(test)]
            TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|count| {
                count.set(
                    count.get()
                        + entries_vec.len()
                        + registrations.len()
                        + observations.len()
                        + compacted.len(),
                );
            });
        }
        let index = TestRunIndex {
            entries: entries_vec.into(),
            registered: run_markers(&inner.test_runs.registered),
            registration_failures: run_markers(&inner.test_runs.registration_failures),
            observations_durable: observation_markers(&inner.test_runs.observations_durable),
            observations_failed: observation_markers(&inner.test_runs.observations_failed),
            lifecycle_revalidated: {
                let mut selected = BTreeSet::new();
                for id in &observation_ids {
                    for pair in test_run_lifecycle_revalidated_for_id(
                        &inner.test_runs.lifecycle_revalidated,
                        id,
                    ) {
                        #[cfg(test)]
                        TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS.with(|c| c.set(c.get() + 1));
                        selected.insert(pair.clone());
                    }
                }
                selected.into()
            },
            compactions_durable: run_markers(&inner.test_runs.compactions_durable),
            compactions_revalidating: run_markers(&inner.test_runs.compactions_revalidating),
            scanned_once: inner.test_runs.scanned_once,
            ..TestRunIndex::default()
        };
        let live_sessions_stamp = inner.sessions.stamp();
        let session_cache_fresh = inner
            .test_runs
            .hot_session_workdirs_cache
            .is_fresh_for(&live_sessions_stamp);
        let mut all_refs_exact_ids = !scope.complete;
        let mut exact_session_indices = HashMap::new();
        let sessions: Vec<TestRunProjectionSession> = if all_refs_exact_ids {
            let non_mailbox_refs: Vec<&str> = scope
                .references
                .iter()
                .map(String::as_str)
                .filter(|reference| matches!(mailbox_reference_handle(reference), Ok(None)))
                .collect();
            if non_mailbox_refs.is_empty() {
                Vec::new()
            } else if session_cache_fresh {
                // O(|refs|) via the maintained `id_to_index` map — never O(R * H).
                let mut exact_sessions = Vec::with_capacity(non_mailbox_refs.len());
                for reference in &non_mailbox_refs {
                    #[cfg(test)]
                    TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + 1));
                    if let Some(index) = inner
                        .test_runs
                        .hot_session_workdirs_cache
                        .exact_session_index(inner, reference)
                    {
                        let record = &inner.sessions[index];
                        exact_session_indices.insert(index, exact_sessions.len());
                        exact_sessions.push(TestRunProjectionSession {
                            id: record.session.id.clone(),
                            name: record.session.name.clone(),
                            hidden: record.hidden,
                            child: false,
                        });
                    } else {
                        all_refs_exact_ids = false;
                        break;
                    }
                }
                if all_refs_exact_ids {
                    exact_sessions
                } else {
                    exact_session_indices.clear();
                    #[cfg(test)]
                    TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
                    inner
                        .projection_sessions()
                        .filter(|row| scope.session(*row))
                        .map(|row| TestRunProjectionSession {
                            id: row.id.to_owned(),
                            name: row.name.to_owned(),
                            hidden: row.hidden,
                            child: row.child,
                        })
                        .collect()
                }
            } else {
                // Cache cold: do a single linear pass over `inner.sessions` (O(H)),
                // never R separate `find_session_index` scans (O(R * H)).
                #[cfg(test)]
                TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
                let wanted: HashSet<&str> = non_mailbox_refs.iter().copied().collect();
                let mut exact_sessions = Vec::with_capacity(wanted.len());
                let mut matched_ids = HashSet::with_capacity(wanted.len());
                for (index, record) in inner.sessions.iter().enumerate() {
                    if wanted.contains(record.session.id.as_str())
                        && matched_ids.insert(record.session.id.as_str())
                    {
                        exact_session_indices.insert(index, exact_sessions.len());
                        exact_sessions.push(TestRunProjectionSession {
                            id: record.session.id.clone(),
                            name: record.session.name.clone(),
                            hidden: record.hidden,
                            child: false,
                        });
                    }
                }
                if matched_ids.len() == wanted.len() {
                    exact_sessions
                } else {
                    all_refs_exact_ids = false;
                    exact_session_indices.clear();
                    #[cfg(test)]
                    TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
                    inner
                        .projection_sessions()
                        .filter(|row| scope.session(*row))
                        .map(|row| TestRunProjectionSession {
                            id: row.id.to_owned(),
                            name: row.name.to_owned(),
                            hidden: row.hidden,
                            child: row.child,
                        })
                        .collect()
                }
            }
        } else {
            #[cfg(test)]
            TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
            inner
                .projection_sessions()
                .filter(|row| scope.session(*row))
                .map(|row| TestRunProjectionSession {
                    id: row.id.to_owned(),
                    name: row.name.to_owned(),
                    hidden: row.hidden,
                    child: row.child,
                })
                .collect()
        };
        let mut carried_session_indices = HashSet::new();
        let carried: Vec<TestRunProjectionCarried> = if session_cache_fresh {
            let mut sorted_indices: Vec<usize> = inner
                .test_runs
                .hot_session_workdirs_cache
                .sessions_with_carried_checks
                .iter()
                .copied()
                .collect();
            sorted_indices.sort_unstable();
            let mut out = Vec::new();
            for idx in sorted_indices {
                let Some(record) = inner.sessions.get(idx) else {
                    continue;
                };
                for check in &record.engram.carried_checks {
                    let row = TestRunProjectionCarriedRef {
                        run_directory: check.run_directory.as_deref(),
                        terminal_digest: check.terminal_digest.as_deref(),
                        terminal_conflict: check.terminal_conflict,
                        ambiguous: check.ambiguous,
                    };
                    if scope.carried(row) {
                        carried_session_indices.insert(idx);
                        out.push(TestRunProjectionCarried {
                            run_directory: row.run_directory.map(FsPath::to_path_buf),
                            terminal_digest: row.terminal_digest.map(str::to_owned),
                            terminal_conflict: row.terminal_conflict,
                            ambiguous: row.ambiguous,
                        });
                    }
                }
            }
            out
        } else {
            #[cfg(test)]
            TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
            let mut out = Vec::new();
            for (idx, record) in inner.sessions.iter().enumerate() {
                for check in &record.engram.carried_checks {
                    let row = TestRunProjectionCarriedRef {
                        run_directory: check.run_directory.as_deref(),
                        terminal_digest: check.terminal_digest.as_deref(),
                        terminal_conflict: check.terminal_conflict,
                        ambiguous: check.ambiguous,
                    };
                    if scope.carried(row) {
                        carried_session_indices.insert(idx);
                        out.push(TestRunProjectionCarried {
                            run_directory: row.run_directory.map(FsPath::to_path_buf),
                            terminal_digest: row.terminal_digest.map(str::to_owned),
                            terminal_conflict: row.terminal_conflict,
                            ambiguous: row.ambiguous,
                        });
                    }
                }
            }
            out
        };
        Self {
            index,
            attention_ids: if scope.complete {
                test_run_attention_ids(inner)
            } else {
                HashSet::new()
            },
            all_refs_exact_ids,
            exact_session_indices,
            carried_session_indices,
            registrations,
            observations,
            compacted,
            projects: inner
                .projects
                .iter()
                .filter(|row| project_ids.contains(&row.id))
                .map(|row| row.id.clone())
                .collect(),
            sessions,
            carried,
            scope,
            observation_ids,
            observation_presence,
            project_ids,
            stamps: Mutex::new(TestRunProjectionCutStamps {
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
                cards: inner.test_run_cards.stamp(),
                waits: inner.test_run_waits.stamp(),
                delegations: inner.delegations.stamp(),
                sessions: live_sessions_stamp,
                observation_persistence_ids: inner
                    .test_runs
                    .observation_persistence
                    .0
                    .lock()
                    .expect("test observation mutex poisoned")
                    .keys()
                    .cloned()
                    .collect(),
            }),
        }
    }

    pub(crate) fn all_refs_exact_ids(&self) -> bool {
        self.all_refs_exact_ids
    }

    pub(crate) fn matches(&self, inner: &StateInner) -> bool {
        let live = &inner.test_runs;
        if self.index.scanned_once != live.scanned_once {
            return false;
        }
        let mut stamps = self
            .stamps
            .lock()
            .expect("projection cut stamps mutex poisoned");
        let live_registrations_stamp = inner.test_run_registrations.stamp();
        let live_compacted_stamp = inner.test_run_compacted.stamp();
        let live_observations_stamp = inner.test_run_observations.stamp();
        let live_entries_stamp = live.entries.stamp();
        let live_registered_stamp = live.registered.stamp();
        let live_reg_fail_stamp = live.registration_failures.stamp();
        let live_comp_dur_stamp = live.compactions_durable.stamp();
        let live_comp_rev_stamp = live.compactions_revalidating.stamp();
        let live_obs_dur_stamp = live.observations_durable.stamp();
        let live_obs_fail_stamp = live.observations_failed.stamp();
        let live_lifecycle_stamp = live.lifecycle_revalidated.stamp();
        let live_cards_stamp = inner.test_run_cards.stamp();
        let live_waits_stamp = inner.test_run_waits.stamp();
        let live_delegations_stamp = inner.delegations.stamp();
        let live_sessions_stamp = inner.sessions.stamp();

        let registrations_same = stamps.registrations == live_registrations_stamp;
        let compacted_same = stamps.compacted == live_compacted_stamp;
        let observations_same = stamps.observations == live_observations_stamp;
        let entries_same = stamps.entries == live_entries_stamp;
        let registered_same = stamps.registered == live_registered_stamp;
        let reg_fail_same = stamps.registration_failures == live_reg_fail_stamp;
        let comp_dur_same = stamps.compactions_durable == live_comp_dur_stamp;
        let comp_rev_same = stamps.compactions_revalidating == live_comp_rev_stamp;
        let obs_dur_same = stamps.observations_durable == live_obs_dur_stamp;
        let obs_fail_same = stamps.observations_failed == live_obs_fail_stamp;
        let lifecycle_same = stamps.lifecycle_revalidated == live_lifecycle_stamp;
        let cards_same = stamps.cards == live_cards_stamp;
        let waits_same = stamps.waits == live_waits_stamp;
        let delegations_same = stamps.delegations == live_delegations_stamp;
        let sessions_same = stamps.sessions == live_sessions_stamp;
        let mut refreshed_pending_ids: Option<Vec<String>> = None;
        if self.scope.complete {
            if self.registrations.len() != inner.test_run_registrations.len()
                || self.compacted.len() != inner.test_run_compacted.len()
                || self.index.entries.len() != live.entries.len()
            {
                return false;
            }
            let pending_same = {
                let pending = live
                    .observation_persistence
                    .0
                    .lock()
                    .expect("test observation mutex poisoned");
                let same = stamps.observation_persistence_ids.len() == pending.len()
                    && stamps
                        .observation_persistence_ids
                        .iter()
                        .map(String::as_str)
                        .eq(pending.keys().map(String::as_str));
                if !same {
                    refreshed_pending_ids = Some(pending.keys().cloned().collect());
                }
                same
            };
            let attention_fast_same =
                cards_same && waits_same && reg_fail_same && obs_fail_same && pending_same;
            if !attention_fast_same {
                #[cfg(test)]
                TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| {
                    c.set(c.get() + inner.test_run_cards.len() + inner.test_run_waits.len() + 1)
                });
                if self.attention_ids != test_run_attention_ids(inner) {
                    return false;
                }
            }
        }

        let run_rows_match = if registered_same
            && reg_fail_same
            && comp_dur_same
            && comp_rev_same
            && registrations_same
            && compacted_same
        {
            true
        } else {
            self.scope.run_ids.iter().all(|id| {
                #[cfg(test)]
                TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + 1));
                (registered_same
                    || self.index.registered.contains(id) == live.registered.contains(id))
                    && (reg_fail_same
                        || self.index.registration_failures.contains(id)
                            == live.registration_failures.contains(id))
                    && (comp_dur_same
                        || self.index.compactions_durable.contains(id)
                            == live.compactions_durable.contains(id))
                    && (comp_rev_same
                        || self.index.compactions_revalidating.contains(id)
                            == live.compactions_revalidating.contains(id))
                    && (registrations_same
                        || self.registrations.get(id) == inner.test_run_registrations.get(id))
                    && (compacted_same
                        || self.compacted.get(id) == inner.test_run_compacted.get(id))
            })
        };
        if !run_rows_match {
            return false;
        }
        let obs_markers_match = if obs_dur_same && obs_fail_same {
            true
        } else {
            self.observation_ids.iter().all(|id| {
                #[cfg(test)]
                TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + 1));
                (obs_dur_same
                    || self.index.observations_durable.contains(id)
                        == live.observations_durable.contains(id))
                    && (obs_fail_same
                        || self.index.observations_failed.contains(id)
                            == live.observations_failed.contains(id))
            })
        };
        if !obs_markers_match {
            return false;
        }
        if !lifecycle_same {
            #[cfg(test)]
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + 1));
            let mut matched_count = 0usize;
            for id in &self.observation_ids {
                for pair in test_run_lifecycle_revalidated_for_id(&live.lifecycle_revalidated, id) {
                    #[cfg(test)]
                    TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + 1));
                    if !self.index.lifecycle_revalidated.contains(pair) {
                        return false;
                    }
                    matched_count += 1;
                }
            }
            if matched_count != self.index.lifecycle_revalidated.len() {
                return false;
            }
        }
        if !entries_same {
            if !self.scope.complete {
                let mut live_positions = BTreeSet::new();
                for id in &self.scope.run_ids {
                    if let Some(positions) = live.entries.positions.get(id) {
                        live_positions.extend(positions.iter().copied());
                    }
                }
                #[cfg(test)]
                TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + live_positions.len()));
                if self.index.entries.len() != live_positions.len()
                    || !self
                        .index
                        .entries
                        .iter()
                        .zip(live_positions.into_iter().map(|idx| &live.entries[idx]))
                        .all(|(old, current)| {
                            old.summary == current.summary
                                && old.discovered_project_id == current.discovered_project_id
                                && Arc::ptr_eq(&old.disk, &current.disk)
                        })
                {
                    return false;
                }
            } else {
                #[cfg(test)]
                TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + live.entries.len()));
                if self.index.entries.len() != live.entries.len()
                    || !self
                        .index
                        .entries
                        .iter()
                        .zip(live.entries.iter())
                        .all(|(old, current)| {
                            old.summary == current.summary
                                && old.discovered_project_id == current.discovered_project_id
                                && Arc::ptr_eq(&old.disk, &current.disk)
                        })
                {
                    return false;
                }
            }
        }
        if !observations_same {
            if !self.scope.complete {
                let mut live_selected = BTreeMap::new();
                for id in &self.scope.run_ids {
                    for key in inner.test_run_observations.index().artifact_run(id) {
                        if let Some(row) = inner.test_run_observations.get(key)
                            && self.scope.observation(row)
                        {
                            #[cfg(test)]
                            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + 1));
                            live_selected.insert(key, row);
                        }
                    }
                }
                if live_selected.len() != self.observations.len()
                    || !live_selected
                        .into_iter()
                        .all(|(key, row)| self.observations.get(key) == Some(row))
                    || !self.observation_presence.iter().all(|(id, present)| {
                        *present == inner.test_run_observations.contains_key(id)
                    })
                {
                    return false;
                }
            } else {
                #[cfg(test)]
                TEST_PROJECTION_CUT_ROW_CHECKS
                    .with(|c| c.set(c.get() + inner.test_run_observations.len()));
                if !test_run_selected_map_matches(
                    &self.observations,
                    &inner.test_run_observations,
                    |row| self.scope.observation(row),
                ) || !self
                    .observation_presence
                    .iter()
                    .all(|(id, present)| *present == inner.test_run_observations.contains_key(id))
                {
                    return false;
                }
            }
        }
        let dirty_sessions = if sessions_same {
            Ok(None)
        } else {
            inner.sessions.dirty_indices_since(&stamps.sessions)
        };
        let sessions_matched = if !self.scope.complete && self.scope.references.is_empty() {
            true
        } else if self.all_refs_exact_ids {
            match &dirty_sessions {
                Ok(None) => true,
                Ok(Some(dirty_indices)) => {
                    // Only in-place element mutations occurred; check only the
                    // few dirty indices instead of falling back under StateInner.
                    #[cfg(test)]
                    TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + dirty_indices.len()));
                    dirty_indices.iter().all(|&idx| {
                        let Some(record) = inner.sessions.get(idx) else {
                            return false;
                        };
                        if let Some(&pos) = self.exact_session_indices.get(&idx) {
                            let saved = &self.sessions[pos];
                            record.session.id == saved.id
                                && record.session.name == saved.name
                                && record.hidden == saved.hidden
                        } else {
                            !self.scope.references.contains(&record.session.id)
                        }
                    })
                }
                Err(()) => {
                    // Structural change or dirty-log overflow: validate each
                    // referenced exact ID in O(|refs|) if cache is fresh, or
                    // one single O(H) pass otherwise.
                    if inner
                        .test_runs
                        .hot_session_workdirs_cache
                        .is_fresh_for(&live_sessions_stamp)
                    {
                        #[cfg(test)]
                        TEST_PROJECTION_SESSION_SCANS
                            .with(|c| c.set(c.get() + self.sessions.len()));
                        self.sessions.iter().all(|saved| {
                            inner
                                .test_runs
                                .hot_session_workdirs_cache
                                .exact_session_index(inner, &saved.id)
                                .and_then(|idx| inner.sessions.get(idx))
                                .is_some_and(|record| {
                                    record.session.id == saved.id
                                        && record.session.name == saved.name
                                        && record.hidden == saved.hidden
                                })
                        })
                    } else {
                        #[cfg(test)]
                        TEST_PROJECTION_SESSION_SCANS
                            .with(|c| c.set(c.get() + inner.sessions.len()));
                        let saved_by_id: HashMap<&str, &TestRunProjectionSession> = self
                            .sessions
                            .iter()
                            .map(|row| (row.id.as_str(), row))
                            .collect();
                        let mut matched_ids = HashSet::with_capacity(saved_by_id.len());
                        let mut ok = true;
                        for record in inner.sessions.iter() {
                            if let Some(saved) = saved_by_id.get(record.session.id.as_str()) {
                                if matched_ids.insert(record.session.id.as_str())
                                    && (record.session.name != saved.name
                                        || record.hidden != saved.hidden)
                                {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        ok && matched_ids.len() == saved_by_id.len()
                    }
                }
            }
        } else if sessions_same && delegations_same {
            true
        } else {
            #[cfg(test)]
            TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
            self.projection_sessions().eq(inner
                .projection_sessions()
                .filter(|row| self.scope.session(*row)))
        };
        let mut sessions_indices_invariant = sessions_same;
        let carried_matched = match &dirty_sessions {
            Ok(None) => true,
            Ok(Some(dirty_indices)) => {
                // If none of the dirty sessions touched carried checks (and
                // none previously contributed carried checks), O(dirty) proves
                // carried inputs are unchanged without scanning history.
                let touched_carried = dirty_indices.iter().any(|&idx| {
                    self.carried_session_indices.contains(&idx)
                        || inner
                            .sessions
                            .get(idx)
                            .is_none_or(|record| !record.engram.carried_checks.is_empty())
                });
                if !touched_carried {
                    sessions_indices_invariant = true;
                    true
                } else {
                    let mut check_indices: Vec<usize> = self
                        .carried_session_indices
                        .iter()
                        .copied()
                        .chain(dirty_indices.iter().copied())
                        .collect();
                    check_indices.sort_unstable();
                    check_indices.dedup();
                    self.projection_carried().eq(check_indices
                        .into_iter()
                        .filter_map(|idx| inner.sessions.get(idx))
                        .flat_map(|record| &record.engram.carried_checks)
                        .map(|check| TestRunProjectionCarriedRef {
                            run_directory: check.run_directory.as_deref(),
                            terminal_digest: check.terminal_digest.as_deref(),
                            terminal_conflict: check.terminal_conflict,
                            ambiguous: check.ambiguous,
                        })
                        .filter(|row| self.scope.carried(*row)))
                }
            }
            Err(()) => {
                #[cfg(test)]
                TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(c.get() + inner.sessions.len()));
                self.projection_carried().eq(inner
                    .projection_carried()
                    .filter(|row| self.scope.carried(*row)))
            }
        };
        let matched = self.projects.iter().map(String::as_str).eq(inner
            .projects
            .iter()
            .filter(|row| self.project_ids.contains(&row.id))
            .map(|row| row.id.as_str()))
            && sessions_matched
            && carried_matched;
        if matched {
            // Retain the validated live stamps after an equal-content fallback
            // (e.g. a no-op mutable borrow like `lifecycle_revalidated.extend([])`)
            // so subsequent unchanged cache hits return to O(1) without
            // repeating historical row comparisons under `StateInner`.
            stamps.registrations = live_registrations_stamp;
            stamps.compacted = live_compacted_stamp;
            stamps.observations = live_observations_stamp;
            stamps.entries = live_entries_stamp;
            stamps.registered = live_registered_stamp;
            stamps.registration_failures = live_reg_fail_stamp;
            stamps.compactions_durable = live_comp_dur_stamp;
            stamps.compactions_revalidating = live_comp_rev_stamp;
            stamps.observations_durable = live_obs_dur_stamp;
            stamps.observations_failed = live_obs_fail_stamp;
            stamps.lifecycle_revalidated = live_lifecycle_stamp;
            stamps.delegations = live_delegations_stamp;
            if sessions_indices_invariant {
                stamps.sessions = live_sessions_stamp;
            }
            if self.scope.complete {
                stamps.cards = live_cards_stamp;
                stamps.waits = live_waits_stamp;
                if let Some(pending_ids) = refreshed_pending_ids {
                    stamps.observation_persistence_ids = pending_ids;
                }
            }
        }
        matched
    }
}

impl TestRunProjectionSource for TestRunProjectionCut {
    fn projection_index(&self) -> &TestRunIndex {
        &self.index
    }
    fn projection_registrations(&self) -> &BTreeMap<String, TestRunRegistration> {
        &self.registrations
    }
    fn projection_observations(&self) -> &BTreeMap<String, TestRunCommandObservation> {
        &self.observations
    }
    fn projection_compacted(&self) -> &BTreeMap<String, TestRunCompacted> {
        &self.compacted
    }
    fn projection_project_exists(&self, id: &str) -> bool {
        self.projects.iter().any(|project| project == id)
    }
    fn projection_has_observation(&self, id: &str) -> bool {
        self.observations.contains_key(id)
            || self.observation_presence.get(id).copied().unwrap_or(false)
    }
    fn projection_sessions(&self) -> impl Iterator<Item = TestRunProjectionSessionRef<'_>> {
        self.sessions.iter().map(|row| TestRunProjectionSessionRef {
            id: &row.id,
            name: &row.name,
            hidden: row.hidden,
            child: row.child,
        })
    }
    fn projection_carried(&self) -> impl Iterator<Item = TestRunProjectionCarriedRef<'_>> {
        self.carried.iter().map(|row| TestRunProjectionCarriedRef {
            run_directory: row.run_directory.as_deref(),
            terminal_digest: row.terminal_digest.as_deref(),
            terminal_conflict: row.terminal_conflict,
            ambiguous: row.ambiguous,
        })
    }
}

/// Maximum number of dirty rows held in a `TestRunHistoryCut` delta overlay
/// before compacting into a fresh immutable base cut.
const TEST_RUN_HISTORY_OVERLAY_MAX_ENTRIES: usize = 64;

#[derive(Clone, Default)]
struct TestRunHistoryOverlay {
    entries: BTreeMap<String, Option<Vec<TestRunEntry>>>,
    registrations: BTreeMap<String, Option<TestRunRegistration>>,
    observations: BTreeMap<String, Option<TestRunCommandObservation>>,
    compacted: BTreeMap<String, Option<TestRunCompacted>>,
    registered: BTreeMap<String, bool>,
    registration_failures: BTreeMap<String, bool>,
    compactions_durable: BTreeMap<String, bool>,
    compactions_revalidating: BTreeMap<String, bool>,
    observations_durable: BTreeMap<String, bool>,
    observations_failed: BTreeMap<String, bool>,
}

impl TestRunHistoryOverlay {
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
            && self.registrations.is_empty()
            && self.observations.is_empty()
            && self.compacted.is_empty()
            && self.registered.is_empty()
            && self.registration_failures.is_empty()
            && self.compactions_durable.is_empty()
            && self.compactions_revalidating.is_empty()
            && self.observations_durable.is_empty()
            && self.observations_failed.is_empty()
    }

    fn total_len(&self) -> usize {
        self.entries.len()
            + self.registrations.len()
            + self.observations.len()
            + self.compacted.len()
            + self.registered.len()
            + self.registration_failures.len()
            + self.compactions_durable.len()
            + self.compactions_revalidating.len()
            + self.observations_durable.len()
            + self.observations_failed.len()
    }
}

#[derive(Clone)]
struct TestRunHistoryCutStamps {
    registrations: PersistMetadataStamp,
    registrations_dirty: DirtyKeyEpoch,
    compacted: PersistMetadataStamp,
    compacted_dirty: DirtyKeyEpoch,
    observations: PersistMetadataStamp,
    observations_dirty: DirtyKeyEpoch,
    entries: PersistMetadataStamp,
    entries_dirty: DirtyKeyEpoch,
    registered: PersistMetadataStamp,
    registered_dirty: DirtyKeyEpoch,
    registration_failures: PersistMetadataStamp,
    registration_failures_dirty: DirtyKeyEpoch,
    compactions_durable: PersistMetadataStamp,
    compactions_durable_dirty: DirtyKeyEpoch,
    compactions_revalidating: PersistMetadataStamp,
    compactions_revalidating_dirty: DirtyKeyEpoch,
    observations_durable: PersistMetadataStamp,
    observations_durable_dirty: DirtyKeyEpoch,
    observations_failed: PersistMetadataStamp,
    observations_failed_dirty: DirtyKeyEpoch,
    lifecycle_revalidated: PersistMetadataStamp,
    projects: PersistMetadataStamp,
    cards: PersistMetadataStamp,
    waits: PersistMetadataStamp,
    sessions: SequenceStamp,
    session_carried_generation: Option<u64>,
    observation_persistence_ids: Vec<String>,
}

impl TestRunHistoryCutStamps {
    fn capture(inner: &StateInner) -> Self {
        let live = &inner.test_runs;
        let live_sessions_stamp = inner.sessions.stamp();
        let session_carried_generation = live
            .hot_session_workdirs_cache
            .is_fresh_for(&live_sessions_stamp)
            .then_some(live.hot_session_workdirs_cache.carried_generation);
        Self {
            registrations: inner.test_run_registrations.stamp(),
            registrations_dirty: inner.test_run_registrations.dirty_epoch(),
            compacted: inner.test_run_compacted.stamp(),
            compacted_dirty: inner.test_run_compacted.dirty_epoch(),
            observations: inner.test_run_observations.stamp(),
            observations_dirty: inner.test_run_observations.dirty_epoch(),
            entries: live.entries.stamp(),
            entries_dirty: live.entries.dirty_epoch(),
            registered: live.registered.stamp(),
            registered_dirty: live.registered.dirty_epoch(),
            registration_failures: live.registration_failures.stamp(),
            registration_failures_dirty: live.registration_failures.dirty_epoch(),
            compactions_durable: live.compactions_durable.stamp(),
            compactions_durable_dirty: live.compactions_durable.dirty_epoch(),
            compactions_revalidating: live.compactions_revalidating.stamp(),
            compactions_revalidating_dirty: live.compactions_revalidating.dirty_epoch(),
            observations_durable: live.observations_durable.stamp(),
            observations_durable_dirty: live.observations_durable.dirty_epoch(),
            observations_failed: live.observations_failed.stamp(),
            observations_failed_dirty: live.observations_failed.dirty_epoch(),
            lifecycle_revalidated: live.lifecycle_revalidated.stamp(),
            projects: inner.projects.stamp(),
            cards: inner.test_run_cards.stamp(),
            waits: inner.test_run_waits.stamp(),
            sessions: live_sessions_stamp,
            session_carried_generation,
            observation_persistence_ids: live
                .observation_persistence
                .0
                .lock()
                .expect("test observation mutex poisoned")
                .keys()
                .cloned()
                .collect(),
        }
    }
}

/// Structurally shared history projection cut for `TestRunHistoryProjection`.
/// Reuses the previous immutable base cut (`Arc<TestRunProjectionCut>`) under
/// `StateInner` and clones only the bounded dirty keys into an overlay so a
/// single-run delta performs O(1) work under the state lock instead of deep-
/// cloning the full historical run, registration, observation, and compacted
/// tables. Off-lock `project_history_with_compacted_counts_off_lock` builds
/// any overlaid source transiently and drops it before returning.
pub(crate) struct TestRunHistoryCut {
    base: Arc<TestRunProjectionCut>,
    live_project_ids: Arc<HashSet<String>>,
    overlay: TestRunHistoryOverlay,
    pub(crate) attention_ids: Arc<HashSet<String>>,
    scanned_once: bool,
    stamps: Mutex<TestRunHistoryCutStamps>,
}

fn carried_checks_unchanged(
    base: &TestRunProjectionCut,
    prev_stamps: &TestRunHistoryCutStamps,
    inner: &StateInner,
    live_sessions_stamp: &SequenceStamp,
) -> bool {
    if prev_stamps.sessions == *live_sessions_stamp {
        return true;
    }
    let hot = &inner.test_runs.hot_session_workdirs_cache;
    if let Some(saved_carried) = prev_stamps.session_carried_generation
        && hot.is_fresh_for(live_sessions_stamp)
    {
        return hot.carried_generation == saved_carried;
    }
    match inner.sessions.dirty_indices_since(&prev_stamps.sessions) {
        Ok(None) => true,
        Ok(Some(dirty_indices)) => !dirty_indices.iter().any(|&idx| {
            base.carried_session_indices.contains(&idx)
                || inner
                    .sessions
                    .get(idx)
                    .is_none_or(|record| !record.engram.carried_checks.is_empty())
        }),
        Err(()) => false,
    }
}

impl TestRunHistoryCut {
    pub(crate) fn capture(inner: &StateInner) -> Self {
        let base = Arc::new(TestRunProjectionCut::capture_history(inner));
        let live_project_ids = Arc::new(
            inner
                .projects
                .iter()
                .map(|project| project.id.clone())
                .collect(),
        );
        let attention_ids = Arc::new(base.attention_ids.clone());
        Self {
            scanned_once: inner.test_runs.scanned_once,
            stamps: Mutex::new(TestRunHistoryCutStamps::capture(inner)),
            base,
            live_project_ids,
            overlay: TestRunHistoryOverlay::default(),
            attention_ids,
        }
    }

    pub(crate) fn capture_from(inner: &StateInner, previous: &Self) -> Self {
        let live = &inner.test_runs;
        let prev_stamps = previous
            .stamps
            .lock()
            .expect("history cut stamps mutex poisoned")
            .clone();
        let live_stamps = TestRunHistoryCutStamps::capture(inner);
        if previous.scanned_once != live.scanned_once
            || prev_stamps.projects != live_stamps.projects
            || prev_stamps.lifecycle_revalidated != live_stamps.lifecycle_revalidated
            || !carried_checks_unchanged(&previous.base, &prev_stamps, inner, &live_stamps.sessions)
        {
            return Self::capture(inner);
        }

        let mut overlay = previous.overlay.clone();
        #[cfg(test)]
        let mut cloned_rows = 0usize;

        if prev_stamps.entries != live_stamps.entries {
            let Ok(Some(keys)) = live.entries.dirty_keys_since(prev_stamps.entries_dirty) else {
                return Self::capture(inner);
            };
            for id in keys {
                let rows: Vec<TestRunEntry> = live.entries.with_run_id(&id).cloned().collect();
                #[cfg(test)]
                {
                    cloned_rows += rows.len().max(1);
                }
                if rows.is_empty() {
                    overlay.entries.insert(id, None);
                } else {
                    overlay.entries.insert(id, Some(rows));
                }
            }
        }
        if prev_stamps.registrations != live_stamps.registrations {
            let Ok(maybe_keys) = inner
                .test_run_registrations
                .dirty_keys_since(prev_stamps.registrations_dirty)
            else {
                return Self::capture(inner);
            };
            if let Some(keys) = maybe_keys {
                for id in keys {
                    let row = inner.test_run_registrations.get(&id).cloned();
                    #[cfg(test)]
                    {
                        cloned_rows += 1;
                    }
                    overlay.registrations.insert(id, row);
                }
            }
        }
        if prev_stamps.observations != live_stamps.observations {
            let Ok(maybe_keys) = inner
                .test_run_observations
                .dirty_keys_since(prev_stamps.observations_dirty)
            else {
                return Self::capture(inner);
            };
            if let Some(keys) = maybe_keys {
                for id in keys {
                    let row = inner.test_run_observations.get(&id).cloned();
                    #[cfg(test)]
                    {
                        cloned_rows += 1;
                    }
                    overlay.observations.insert(id, row);
                }
            }
        }
        if prev_stamps.compacted != live_stamps.compacted {
            let Ok(maybe_keys) = inner
                .test_run_compacted
                .dirty_keys_since(prev_stamps.compacted_dirty)
            else {
                return Self::capture(inner);
            };
            if let Some(keys) = maybe_keys {
                for id in keys {
                    let row = inner.test_run_compacted.get(&id).cloned();
                    #[cfg(test)]
                    {
                        cloned_rows += 1;
                    }
                    overlay.compacted.insert(id, row);
                }
            }
        }

        let apply_marker = |prev_stamp: &PersistMetadataStamp,
                            live_stamp: &PersistMetadataStamp,
                            prev_epoch: DirtyKeyEpoch,
                            set: &TrackedStringSet,
                            target: &mut BTreeMap<String, bool>|
         -> bool {
            if prev_stamp == live_stamp {
                return true;
            }
            let Ok(maybe_keys) = set.dirty_keys_since(prev_epoch) else {
                return false;
            };
            if let Some(keys) = maybe_keys {
                for id in keys {
                    let present = set.contains(&id);
                    target.insert(id, present);
                }
            }
            true
        };
        if !apply_marker(
            &prev_stamps.registered,
            &live_stamps.registered,
            prev_stamps.registered_dirty,
            &live.registered,
            &mut overlay.registered,
        ) || !apply_marker(
            &prev_stamps.registration_failures,
            &live_stamps.registration_failures,
            prev_stamps.registration_failures_dirty,
            &live.registration_failures,
            &mut overlay.registration_failures,
        ) || !apply_marker(
            &prev_stamps.compactions_durable,
            &live_stamps.compactions_durable,
            prev_stamps.compactions_durable_dirty,
            &live.compactions_durable,
            &mut overlay.compactions_durable,
        ) || !apply_marker(
            &prev_stamps.compactions_revalidating,
            &live_stamps.compactions_revalidating,
            prev_stamps.compactions_revalidating_dirty,
            &live.compactions_revalidating,
            &mut overlay.compactions_revalidating,
        ) || !apply_marker(
            &prev_stamps.observations_durable,
            &live_stamps.observations_durable,
            prev_stamps.observations_durable_dirty,
            &live.observations_durable,
            &mut overlay.observations_durable,
        ) || !apply_marker(
            &prev_stamps.observations_failed,
            &live_stamps.observations_failed,
            prev_stamps.observations_failed_dirty,
            &live.observations_failed,
            &mut overlay.observations_failed,
        ) {
            return Self::capture(inner);
        }

        if overlay.total_len() > TEST_RUN_HISTORY_OVERLAY_MAX_ENTRIES {
            return Self::capture(inner);
        }

        #[cfg(test)]
        TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|count| count.set(count.get() + cloned_rows));

        let attention_same = prev_stamps.cards == live_stamps.cards
            && prev_stamps.waits == live_stamps.waits
            && prev_stamps.registration_failures == live_stamps.registration_failures
            && prev_stamps.observations_failed == live_stamps.observations_failed
            && prev_stamps.observation_persistence_ids == live_stamps.observation_persistence_ids;
        let attention_ids = if attention_same {
            previous.attention_ids.clone()
        } else {
            Arc::new(test_run_attention_ids(inner))
        };

        Self {
            base: previous.base.clone(),
            live_project_ids: previous.live_project_ids.clone(),
            overlay,
            attention_ids,
            scanned_once: live.scanned_once,
            stamps: Mutex::new(live_stamps),
        }
    }

    pub(crate) fn scanned_once(&self) -> bool {
        self.scanned_once
    }

    pub(crate) fn matches(&self, inner: &StateInner) -> bool {
        let live = &inner.test_runs;
        if self.scanned_once != live.scanned_once {
            return false;
        }
        let mut stamps = self
            .stamps
            .lock()
            .expect("history cut stamps mutex poisoned");
        let live_stamps = TestRunHistoryCutStamps::capture(inner);
        let core_stamps_same = stamps.registrations == live_stamps.registrations
            && stamps.compacted == live_stamps.compacted
            && stamps.observations == live_stamps.observations
            && stamps.entries == live_stamps.entries
            && stamps.registered == live_stamps.registered
            && stamps.registration_failures == live_stamps.registration_failures
            && stamps.compactions_durable == live_stamps.compactions_durable
            && stamps.compactions_revalidating == live_stamps.compactions_revalidating
            && stamps.observations_durable == live_stamps.observations_durable
            && stamps.observations_failed == live_stamps.observations_failed
            && stamps.lifecycle_revalidated == live_stamps.lifecycle_revalidated
            && stamps.projects == live_stamps.projects;
        let attention_stamps_same = stamps.cards == live_stamps.cards
            && stamps.waits == live_stamps.waits
            && stamps.registration_failures == live_stamps.registration_failures
            && stamps.observations_failed == live_stamps.observations_failed
            && stamps.observation_persistence_ids == live_stamps.observation_persistence_ids;
        let carried_same =
            carried_checks_unchanged(&self.base, &stamps, inner, &live_stamps.sessions);
        if core_stamps_same && carried_same {
            if attention_stamps_same {
                stamps.sessions = live_stamps.sessions;
                stamps.session_carried_generation = live_stamps.session_carried_generation;
                return true;
            }
            if *self.attention_ids == test_run_attention_ids(inner) {
                *stamps = live_stamps;
                return true;
            }
            return false;
        }
        // Only fall back to base equality for no-op metadata/marker stamp bumps
        // (e.g. a no-op `lifecycle_revalidated` extend) when none of the core
        // history stores or project catalog changed, and never if `self.attention_ids`
        // diverged from `self.base.attention_ids` without matching live attention.
        if self.overlay.is_empty()
            && stamps.entries == live_stamps.entries
            && stamps.registrations == live_stamps.registrations
            && stamps.observations == live_stamps.observations
            && stamps.compacted == live_stamps.compacted
            && stamps.projects == live_stamps.projects
            && *self.attention_ids == self.base.attention_ids
        {
            let matched = self.base.matches(inner);
            if matched {
                *stamps = live_stamps;
            }
            return matched;
        }
        false
    }

    fn materialize_source_off_lock(&self) -> TestRunMaterializedHistorySource {
        #[cfg(test)]
        TEST_RUN_HISTORY_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
        let mut entries_vec: Vec<TestRunEntry> = if self.overlay.entries.is_empty() {
            self.base.index.entries.iter().cloned().collect()
        } else {
            let mut out: Vec<TestRunEntry> = self
                .base
                .index
                .entries
                .iter()
                .filter(|entry| !self.overlay.entries.contains_key(&entry.summary.run_id))
                .cloned()
                .collect();
            for maybe_rows in self.overlay.entries.values() {
                if let Some(rows) = maybe_rows {
                    out.extend(rows.iter().cloned());
                }
            }
            out
        };
        if !self.overlay.entries.is_empty() {
            entries_vec.sort_by(|left, right| test_run_list_order(&left.disk, &right.disk));
        }
        let apply_set =
            |base: &TrackedStringSet, delta: &BTreeMap<String, bool>| -> TrackedStringSet {
                let mut set: HashSet<String> = (**base).clone();
                for (id, present) in delta {
                    if *present {
                        set.insert(id.clone());
                    } else {
                        set.remove(id);
                    }
                }
                set.into()
            };
        let index = TestRunIndex {
            entries: entries_vec.into(),
            registered: apply_set(&self.base.index.registered, &self.overlay.registered),
            registration_failures: apply_set(
                &self.base.index.registration_failures,
                &self.overlay.registration_failures,
            ),
            compactions_durable: apply_set(
                &self.base.index.compactions_durable,
                &self.overlay.compactions_durable,
            ),
            compactions_revalidating: apply_set(
                &self.base.index.compactions_revalidating,
                &self.overlay.compactions_revalidating,
            ),
            observations_durable: apply_set(
                &self.base.index.observations_durable,
                &self.overlay.observations_durable,
            ),
            observations_failed: apply_set(
                &self.base.index.observations_failed,
                &self.overlay.observations_failed,
            ),
            lifecycle_revalidated: self.base.index.lifecycle_revalidated.snapshot_clone(),
            scanned_once: self.scanned_once,
            ..TestRunIndex::default()
        };
        let mut registrations = self.base.registrations.clone();
        for (id, maybe_row) in &self.overlay.registrations {
            match maybe_row {
                Some(row) => {
                    registrations.insert(id.clone(), row.clone());
                }
                None => {
                    registrations.remove(id);
                }
            }
        }
        let mut observations = self.base.observations.clone();
        for (id, maybe_row) in &self.overlay.observations {
            match maybe_row {
                Some(row) => {
                    observations.insert(id.clone(), row.clone());
                }
                None => {
                    observations.remove(id);
                }
            }
        }
        let mut compacted = self.base.compacted.clone();
        for (id, maybe_row) in &self.overlay.compacted {
            match maybe_row {
                Some(row) => {
                    compacted.insert(id.clone(), row.clone());
                }
                None => {
                    compacted.remove(id);
                }
            }
        }
        TestRunMaterializedHistorySource {
            base: self.base.clone(),
            live_project_ids: self.live_project_ids.clone(),
            index,
            registrations,
            observations,
            compacted,
        }
    }

    pub(crate) fn shares_base(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.base, &other.base)
    }

    /// Materializes the complete run history and per-project compacted counts
    /// off-lock (called only inside `TestRunHistoryProjection::value`'s
    /// `OnceLock`). Any overlaid full-history source lives only for this call
    /// and is dropped off-lock before returning.
    pub(crate) fn project_history_with_compacted_counts_off_lock(
        &self,
    ) -> (
        Vec<TestRunSummary>,
        BTreeMap<Option<String>, (usize, usize)>,
    ) {
        if self.overlay.is_empty() {
            return (
                test_run_project_history(self.base.as_ref(), true),
                test_run_compacted_history_by_project(self.base.as_ref()),
            );
        }
        let source = self.materialize_source_off_lock();
        let runs = test_run_project_history(&source, true);
        let compacted = test_run_compacted_history_by_project(&source);
        (runs, compacted)
    }
}

struct TestRunMaterializedHistorySource {
    base: Arc<TestRunProjectionCut>,
    live_project_ids: Arc<HashSet<String>>,
    index: TestRunIndex,
    registrations: BTreeMap<String, TestRunRegistration>,
    observations: BTreeMap<String, TestRunCommandObservation>,
    compacted: BTreeMap<String, TestRunCompacted>,
}

impl TestRunProjectionSource for TestRunMaterializedHistorySource {
    fn projection_index(&self) -> &TestRunIndex {
        &self.index
    }
    fn projection_registrations(&self) -> &BTreeMap<String, TestRunRegistration> {
        &self.registrations
    }
    fn projection_observations(&self) -> &BTreeMap<String, TestRunCommandObservation> {
        &self.observations
    }
    fn projection_compacted(&self) -> &BTreeMap<String, TestRunCompacted> {
        &self.compacted
    }
    fn projection_project_exists(&self, id: &str) -> bool {
        self.live_project_ids.contains(id)
    }
    fn projection_has_observation(&self, id: &str) -> bool {
        self.observations.contains_key(id)
    }
    fn projection_sessions(&self) -> impl Iterator<Item = TestRunProjectionSessionRef<'_>> {
        self.base.projection_sessions()
    }
    fn projection_carried(&self) -> impl Iterator<Item = TestRunProjectionCarriedRef<'_>> {
        self.base.projection_carried()
    }
}
