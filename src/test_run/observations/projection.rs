// Immutable inputs for the existing test-run projection. A scan materializes
// summaries off-lock, then validates these exact inputs at its commit cut.
// This is disposable work, not a cache; unstamped mutations are compared too.
// A child module of test_run/observations.rs, beside its borrowed projection owner.
// Session bodies, runtime state and persistence waiters are not summary inputs.

use super::{TestRunCommandObservation, TestRunProjection};
use crate::federation::mailbox::mailbox_reference_handle;
use crate::message_sequence::SequenceStamp;
use crate::persist::{PersistMetadataStamp, PersistTracked};
use crate::state::StateInner;
use crate::test_run::compaction::TestRunCompacted;
use crate::test_run::overview::test_run_attention_ids;
use crate::test_run::registration::{TestRunRegistration, test_run_terminal_digest_matches};
use crate::test_run::{
    TestRunEntry, TestRunIndex, TestRunScanned, test_run_summary_from_observations,
};
use crate::test_run::{test_run_display_path, test_run_path_key};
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
        let observations: BTreeMap<_, _> = inner
            .test_run_observations
            .iter()
            .filter(|(_, row)| scope.observation(row))
            .map(|(key, row)| (key.clone(), row.clone()))
            .collect();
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
        let run_markers = |markers: &HashSet<String>| -> PersistTracked<HashSet<String>> {
            scope
                .run_ids
                .iter()
                .filter(|id| markers.contains(*id))
                .cloned()
                .collect()
        };
        let observation_markers = |markers: &HashSet<String>| -> PersistTracked<HashSet<String>> {
            observation_ids
                .iter()
                .filter(|id| markers.contains(*id))
                .cloned()
                .collect()
        };
        // Only fields read by summary/proof projection, never the disk parse
        // cache, cards, scheduling state, mutexes or persistence waiters.
        let index = TestRunIndex {
            entries: inner
                .test_runs
                .entries
                .iter()
                .filter(|row| scope.run_ids.contains(&row.summary.run_id))
                .cloned()
                .collect(),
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
            #[cfg(test)]
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(c.get() + live.entries.len()));
            if self.index.entries.len()
                != live
                    .entries
                    .iter()
                    .filter(|row| self.scope.run_ids.contains(&row.summary.run_id))
                    .count()
                || !self
                    .index
                    .entries
                    .iter()
                    .zip(
                        live.entries
                            .iter()
                            .filter(|row| self.scope.run_ids.contains(&row.summary.run_id)),
                    )
                    .all(|(old, current)| {
                        old.summary == current.summary
                            && old.discovered_project_id == current.discovered_project_id
                            && Arc::ptr_eq(&old.disk, &current.disk)
                    })
            {
                return false;
            }
        }
        if !observations_same {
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
