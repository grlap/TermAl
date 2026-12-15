// Scheduler and recovery candidates. Capture each table once, copying identifiers and
// predicate facts rather than session messages, runtimes, event proofs or
// complete histories. Cross-table lookups and planning happen after unlock.
// This is a candidate plan, not authority: the worker still revalidates each
// exact root, journal and reader against current state before doing a read.

#[cfg(test)]
use super::engram_root_reclamation_planning_boundary;
use super::{
    ENGRAM_ROOT_RECLAMATION_READ_LIMIT, EngramRootReclamationRoute, EngramRootReclamationTask,
    engram_root_reclamation_deferred_first,
};
use crate::engram::host_adapter::{EngramAuthorityStoreKey, EngramControlWorkBinding};
use crate::engram::named_root::authority::engram_same_recovery_run;
use crate::engram::named_root::release::EngramNamedRootReleaseRoute;
use crate::engram::source::EngramWorkSourceRoot;
use crate::message_sequence::SequenceStamp;
use crate::persist::PersistMetadataStamp;
use crate::prompt_queue::session_resource_reset_in_progress;
use crate::state::{SessionRecord, StateInner};
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{AcceptanceEvaluationSubmission, DelegationStatus, SessionStatus};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

type EngramReclamationRetiredRunsIndex =
    HashMap<EngramAuthorityStoreKey, HashMap<String, Vec<EngramControlWorkBinding>>>;

pub(crate) struct EngramRootReclamationSnapshot {
    pub(crate) roots: Vec<EngramWorkSourceRoot>,
    pub(crate) unpublished: Arc<Vec<EngramWorkSourceRoot>>,
    pub(crate) journals: Vec<EngramReclamationJournal>,
    pub(crate) reader_snapshot: Arc<EngramRootReaderSnapshot>,
    pub(crate) evaluations: Arc<Vec<(EngramAuthorityStoreKey, String)>>,
    pending_releases: Vec<EngramWorkSourceRoot>,
    pub(crate) quarantined: BTreeSet<String>,
    pub(crate) last_store: Option<EngramAuthorityStoreKey>,
    pub(crate) cooldowns: Vec<(EngramWorkSourceRoot, std::time::Instant)>,
    pub(crate) deferred: Option<EngramWorkSourceRoot>,
    pub(crate) refused_claims: Vec<(EngramAuthorityStoreKey, String)>,
    /// Runs Engram definitively refused (retained_runs.rs), indexed by
    /// `(store, claim_id)`: never read again, and their roots are due for
    /// disposition.
    retired: Arc<EngramReclamationRetiredRunsIndex>,
    pub(crate) disposition_cooldowns: Vec<(EngramWorkSourceRoot, std::time::Instant)>,
}

pub(crate) struct EngramReclamationJournal {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) claim_id: String,
    pub(crate) binding: Option<EngramControlWorkBinding>,
    pub(crate) pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramReclamationSession {
    pub(crate) id: String,
    pub(crate) project_id: Option<String>,
    child_shape: bool,
    pub(crate) local: bool,
    pub(crate) enabled: bool,
    pub(crate) idle: bool,
    pub(crate) binding: Option<EngramControlWorkBinding>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramReclamationProject {
    pub(crate) id: String,
    pub(crate) eligible: bool,
    pub(crate) store: Option<EngramAuthorityStoreKey>,
}

// Shared candidate facts for reclamation scheduling and authority recovery.
// Indexing and reader selection use these owned facts after releasing state;
// only the existing current-state target builder grants reader authority.
pub(crate) struct EngramRootReaderSnapshot {
    pub(crate) sessions: Vec<EngramReclamationSession>,
    pub(crate) projects: Vec<EngramReclamationProject>,
    pub(crate) parents: Vec<(String, String)>,
    inventory_available: bool,
    /// Off-lock cache of `(canonical_session_index, project_index)` for each
    /// eligible reader in `self.sessions` order. Populated only inside
    /// `readers()`, never under `StateInner`.
    resolved_readers: OnceLock<Vec<(usize, usize)>>,
}

impl Clone for EngramRootReaderSnapshot {
    fn clone(&self) -> Self {
        Self {
            sessions: self.sessions.clone(),
            projects: self.projects.clone(),
            parents: self.parents.clone(),
            inventory_available: self.inventory_available,
            resolved_readers: OnceLock::new(),
        }
    }
}

/// Stamp-validated incremental cache of naming-history, reader, and
/// open-evaluation inputs used by recurring `schedule_engram_root_reclamation`
/// ticks and read-first checks. Never persisted and never substitutes for
/// current-state authority checks.
#[derive(Default)]
pub(crate) struct EngramRootReclamationCache {
    naming_history: Option<EngramRootReclamationNamingHistoryCache>,
    reader: Option<EngramRootReclamationReaderCache>,
    evaluations: Option<EngramRootReclamationEvaluationsCache>,
}

struct EngramRootReclamationNamingHistoryCache {
    naming_history_stamp: PersistMetadataStamp,
    unpublished: Arc<Vec<EngramWorkSourceRoot>>,
    retired: Arc<EngramReclamationRetiredRunsIndex>,
}

struct EngramRootReclamationReaderCache {
    inventory_available: bool,
    sessions_stamp: SequenceStamp,
    reset_owners: HashMap<String, u64>,
    projects_stamp: Option<PersistMetadataStamp>,
    parents_delegations_stamp: Option<PersistMetadataStamp>,
    snapshot: Arc<EngramRootReaderSnapshot>,
}

struct EngramRootReclamationEvaluationsCache {
    delegations_stamp: PersistMetadataStamp,
    evaluations: Arc<Vec<(EngramAuthorityStoreKey, String)>>,
}

fn capture_reclamation_session(
    inner: &StateInner,
    record: &SessionRecord,
) -> EngramReclamationSession {
    #[cfg(test)]
    engram_root_reclamation_planning_boundary("reader_capture_session", &[]);
    EngramReclamationSession {
        id: record.session.id.clone(),
        project_id: record.session.project_id.clone(),
        child_shape: record.session.parent_delegation_id.is_some(),
        local: record.is_local_session(),
        enabled: true,
        idle: !record.runtime_stop_in_progress
            && record.engram.source_root_bind_owner.is_none()
            && !session_resource_reset_in_progress(inner, record)
            && matches!(
                record.session.status,
                SessionStatus::Idle | SessionStatus::Error
            )
            && record.unmediated_claude_turn.is_none(),
        binding: record.engram.active_cached_work_binding().cloned(),
    }
}

fn capture_reclamation_sessions(inner: &StateInner) -> Vec<EngramReclamationSession> {
    inner
        .sessions
        .iter()
        .map(|record| capture_reclamation_session(inner, record))
        .collect()
}

fn capture_reclamation_projects(inner: &StateInner) -> Vec<EngramReclamationProject> {
    inner
        .projects
        .iter()
        .inspect(|_| {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("reader_capture_project", &[]);
        })
        .map(|project| EngramReclamationProject {
            id: project.id.clone(),
            eligible: !inner.engram_project_resets.contains(&project.id)
                && project.remote_id == LOCAL_REMOTE_ID
                && project.engram.as_ref().is_some_and(|settings| {
                    settings.is_base_enabled()
                        && settings.binary_path.is_some()
                        && settings.home.is_some()
                }),
            store: project
                .engram
                .as_ref()
                .and_then(|settings| settings.authority_store_key.clone()),
        })
        .collect()
}

/// Captures only the first-match parent link for sessions currently in
/// `sessions` whose project resolution can consult `parents` (projectless
/// sessions and child-shaped sessions). Preserves exact first-vector-position
/// semantics even across same-length mutations or duplicate delegation IDs,
/// stops once every live child/projectless session is resolved, and never
/// clones absent historical delegations.
fn capture_reclamation_parents_for_sessions(
    inner: &StateInner,
    sessions: &[EngramReclamationSession],
) -> Vec<(String, String)> {
    if inner.delegations.is_empty() {
        return Vec::new();
    }
    let mut needed: HashSet<&str> = sessions
        .iter()
        .filter(|session| session.project_id.is_none() || session.child_shape)
        .map(|session| session.id.as_str())
        .collect();
    if needed.is_empty() {
        return Vec::new();
    }
    let mut parents = Vec::with_capacity(needed.len());
    for delegation in inner.delegations.iter() {
        if needed.remove(delegation.child_session_id.as_str()) {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("reader_capture_parent", &[]);
            parents.push((
                delegation.child_session_id.clone(),
                delegation.parent_session_id.clone(),
            ));
            if needed.is_empty() {
                break;
            }
        }
    }
    parents
}

fn collect_open_evaluations(inner: &StateInner) -> Vec<(EngramAuthorityStoreKey, String)> {
    inner
        .delegations
        .iter()
        .inspect(|_| {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("reclamation_capture_evaluation", &[]);
        })
        .filter(|delegation| {
            matches!(
                delegation.status,
                DelegationStatus::Queued | DelegationStatus::Running | DelegationStatus::Held
            )
        })
        .filter_map(|delegation| delegation.acceptance_evaluation.as_ref())
        .filter(|target| matches!(target.submission, AcceptanceEvaluationSubmission::None))
        .flat_map(|target| {
            target
                .naming_history
                .as_ref()
                .map(|token| &token.work_id)
                .into_iter()
                .chain(target.source_root.as_ref().map(|root| &root.work_id))
                .filter_map(move |work| target.store.clone().map(|store| (store, work.clone())))
        })
        .collect()
}

fn collect_naming_history_projection(
    inner: &StateInner,
) -> (Vec<EngramWorkSourceRoot>, EngramReclamationRetiredRunsIndex) {
    let mut unpublished = Vec::new();
    let mut retired: EngramReclamationRetiredRunsIndex = HashMap::new();
    for history in inner.engram_work_naming_history.iter() {
        #[cfg(test)]
        engram_root_reclamation_planning_boundary("reclamation_capture_naming_history", &[]);
        for notice in &history.retirements {
            if !notice.published {
                unpublished.push(notice.selection.clone());
            }
        }
        if !history.retired_runs.is_empty() {
            let by_claim = retired.entry(history.store.clone()).or_default();
            for entry in &history.retired_runs {
                by_claim
                    .entry(entry.binding.claim_id.clone())
                    .or_default()
                    .push(entry.binding.clone());
            }
        }
    }
    (unpublished, retired)
}

impl EngramRootReclamationCache {
    fn naming_history(
        &mut self,
        inner: &StateInner,
    ) -> (
        Arc<Vec<EngramWorkSourceRoot>>,
        Arc<EngramReclamationRetiredRunsIndex>,
    ) {
        let naming_history_stamp = inner.engram_work_naming_history.stamp();
        if let Some(cache) = self.naming_history.as_ref()
            && cache.naming_history_stamp == naming_history_stamp
        {
            return (Arc::clone(&cache.unpublished), Arc::clone(&cache.retired));
        }
        let (unpublished, retired) = collect_naming_history_projection(inner);
        let unpublished = Arc::new(unpublished);
        let retired = Arc::new(retired);
        self.naming_history = Some(EngramRootReclamationNamingHistoryCache {
            naming_history_stamp,
            unpublished: Arc::clone(&unpublished),
            retired: Arc::clone(&retired),
        });
        (unpublished, retired)
    }

    fn reader_snapshot(
        &mut self,
        inner: &StateInner,
        need_readers: bool,
    ) -> Arc<EngramRootReaderSnapshot> {
        let inventory_available = inner.require_delegation_inventory().is_ok();
        let sessions_stamp = inner.sessions.stamp();
        let projects_stamp = inner.projects.stamp();
        let delegations_stamp = inner.delegations.stamp();

        let Some(cache) = self.reader.as_mut() else {
            let sessions = capture_reclamation_sessions(inner);
            let (projects, projects_stamp, parents, parents_delegations_stamp) = if need_readers {
                let projects = capture_reclamation_projects(inner);
                let parents = capture_reclamation_parents_for_sessions(inner, &sessions);
                (
                    projects,
                    Some(projects_stamp),
                    parents,
                    Some(delegations_stamp),
                )
            } else {
                (Vec::new(), None, Vec::new(), None)
            };
            let snapshot = Arc::new(EngramRootReaderSnapshot {
                sessions,
                projects,
                parents,
                inventory_available,
                resolved_readers: OnceLock::new(),
            });
            self.reader = Some(EngramRootReclamationReaderCache {
                inventory_available,
                sessions_stamp,
                reset_owners: inner.engram_project_resets.owners.clone(),
                projects_stamp,
                parents_delegations_stamp,
                snapshot: Arc::clone(&snapshot),
            });
            return snapshot;
        };

        let inventory_same = cache.inventory_available == inventory_available;
        let resets_same = cache.reset_owners == inner.engram_project_resets.owners;
        let parents_same = cache.parents_delegations_stamp.as_ref() == Some(&delegations_stamp);
        // When a project reset fence is active and delegations changed, child
        // session `idle` may depend on delegation ancestry, so rebuild sessions.
        let reset_delegation_invalidates_sessions =
            need_readers && !inner.engram_project_resets.owners.is_empty() && !parents_same;

        let mut sessions_need_full_rebuild =
            !inventory_same || !resets_same || reset_delegation_invalidates_sessions;
        let mut changed_sessions: Vec<(usize, EngramReclamationSession)> = Vec::new();
        let mut session_parent_inputs_changed = false;

        if !sessions_need_full_rebuild {
            match inner.sessions.dirty_indices_since(&cache.sessions_stamp) {
                Ok(None) => {}
                Ok(Some(dirty_indices)) => {
                    for idx in dirty_indices {
                        let Some(record) = inner.sessions.get(idx) else {
                            sessions_need_full_rebuild = true;
                            changed_sessions.clear();
                            break;
                        };
                        let updated = capture_reclamation_session(inner, record);
                        match cache.snapshot.sessions.get(idx) {
                            Some(existing) if *existing == updated => {}
                            Some(existing) => {
                                if existing.id != updated.id
                                    || existing.project_id != updated.project_id
                                    || existing.child_shape != updated.child_shape
                                {
                                    session_parent_inputs_changed = true;
                                }
                                changed_sessions.push((idx, updated));
                            }
                            None => {
                                sessions_need_full_rebuild = true;
                                changed_sessions.clear();
                                break;
                            }
                        }
                    }
                }
                Err(()) => {
                    sessions_need_full_rebuild = true;
                }
            }
        }

        // While a project reset fence is active, changing an ancestor's
        // project_id/id/child_shape can change `session_resource_reset_in_progress`
        // (and thus `idle`) for unchanged projectless descendants.
        if session_parent_inputs_changed && !inner.engram_project_resets.owners.is_empty() {
            sessions_need_full_rebuild = true;
            changed_sessions.clear();
        }

        if sessions_need_full_rebuild {
            let snapshot = Arc::make_mut(&mut cache.snapshot);
            snapshot.resolved_readers = OnceLock::new();
            snapshot.inventory_available = inventory_available;
            snapshot.sessions = capture_reclamation_sessions(inner);
            cache.inventory_available = inventory_available;
            cache.sessions_stamp = sessions_stamp;
            if !resets_same {
                cache.reset_owners = inner.engram_project_resets.owners.clone();
                cache.projects_stamp = None;
            }
            cache.parents_delegations_stamp = None;
        } else {
            cache.sessions_stamp = sessions_stamp;
            if !changed_sessions.is_empty() {
                let snapshot = Arc::make_mut(&mut cache.snapshot);
                snapshot.resolved_readers = OnceLock::new();
                for (idx, updated) in changed_sessions {
                    snapshot.sessions[idx] = updated;
                }
                if session_parent_inputs_changed {
                    cache.parents_delegations_stamp = None;
                }
            }
        }

        if need_readers {
            let projects_need_refresh = cache.projects_stamp.as_ref() != Some(&projects_stamp);
            let parents_need_refresh =
                cache.parents_delegations_stamp.as_ref() != Some(&delegations_stamp);
            if projects_need_refresh || parents_need_refresh {
                let snapshot = Arc::make_mut(&mut cache.snapshot);
                snapshot.resolved_readers = OnceLock::new();
                if projects_need_refresh {
                    snapshot.projects = capture_reclamation_projects(inner);
                    cache.projects_stamp = Some(projects_stamp);
                }
                if parents_need_refresh {
                    snapshot.parents =
                        capture_reclamation_parents_for_sessions(inner, &snapshot.sessions);
                    cache.parents_delegations_stamp = Some(delegations_stamp);
                }
            }
        }

        Arc::clone(&cache.snapshot)
    }

    fn evaluations(&mut self, inner: &StateInner) -> Arc<Vec<(EngramAuthorityStoreKey, String)>> {
        let delegations_stamp = inner.delegations.stamp();
        if let Some(cache) = self.evaluations.as_ref()
            && cache.delegations_stamp == delegations_stamp
        {
            return Arc::clone(&cache.evaluations);
        }
        let evaluations = Arc::new(collect_open_evaluations(inner));
        self.evaluations = Some(EngramRootReclamationEvaluationsCache {
            delegations_stamp,
            evaluations: Arc::clone(&evaluations),
        });
        evaluations
    }
}

impl EngramRootReaderSnapshot {
    pub(crate) fn empty() -> Self {
        Self {
            sessions: Vec::new(),
            projects: Vec::new(),
            parents: Vec::new(),
            inventory_available: false,
            resolved_readers: OnceLock::new(),
        }
    }

    pub(crate) fn capture(inner: &StateInner) -> Self {
        let inventory_available = inner.require_delegation_inventory().is_ok();
        let sessions = capture_reclamation_sessions(inner);
        let projects = capture_reclamation_projects(inner);
        let parents = capture_reclamation_parents_for_sessions(inner, &sessions);
        Self {
            sessions,
            projects,
            parents,
            inventory_available,
            resolved_readers: OnceLock::new(),
        }
    }

    // Mirrors the reader-view predicates in engram/host_adapter/session_authority.rs.
    // Resolve ancestry on the owned metadata, never by re-entering StateInner.
    // First-match order, orphan child refusal and cycle refusal are preserved.
    fn reader_project_index(
        &self,
        session: &EngramReclamationSession,
        sessions: &HashMap<&str, (usize, &EngramReclamationSession)>,
        parents: &HashMap<&str, &str>,
        projects: &HashMap<&str, (usize, &EngramReclamationProject)>,
    ) -> Option<usize> {
        if !session.local || !session.enabled {
            return None;
        }
        let child = parents.contains_key(session.id.as_str());
        if session.child_shape && !child {
            return None;
        }
        let project_id = if child {
            let mut current = session;
            let mut visited = HashSet::new();
            loop {
                if !visited.insert(current.id.as_str()) {
                    return None;
                }
                if let Some(project) = current.project_id.as_deref() {
                    break project;
                }
                current = sessions.get(parents.get(current.id.as_str())?)?.1;
            }
        } else {
            session.project_id.as_deref()?
        };
        projects
            .get(project_id)
            .copied()
            .filter(|(_, project)| project.eligible && project.store.is_some())
            .map(|(index, _)| index)
    }

    pub(crate) fn readers(&self) -> Vec<(&EngramReclamationSession, &EngramAuthorityStoreKey)> {
        if !self.inventory_available {
            return Vec::new();
        }
        let indices = self.resolved_readers.get_or_init(|| {
            let mut sessions = HashMap::new();
            for (index, session) in self.sessions.iter().enumerate() {
                #[cfg(test)]
                engram_root_reclamation_planning_boundary("reader_index_session", &[]);
                sessions
                    .entry(session.id.as_str())
                    .or_insert((index, session));
            }
            let mut parents = HashMap::new();
            for (child, parent) in &self.parents {
                #[cfg(test)]
                engram_root_reclamation_planning_boundary("reader_index_parent", &[]);
                parents.entry(child.as_str()).or_insert(parent.as_str());
            }
            let mut projects = HashMap::new();
            for (index, project) in self.projects.iter().enumerate() {
                #[cfg(test)]
                engram_root_reclamation_planning_boundary("reader_index_project", &[]);
                projects
                    .entry(project.id.as_str())
                    .or_insert((index, project));
            }
            self.sessions
                .iter()
                .filter_map(|session| {
                    #[cfg(test)]
                    engram_root_reclamation_planning_boundary("reader_select_session", &[]);
                    sessions.get(session.id.as_str()).copied()
                })
                .filter_map(|(session_index, session)| {
                    self.reader_project_index(session, &sessions, &parents, &projects)
                        .map(|project_index| (session_index, project_index))
                })
                .collect()
        });
        indices
            .iter()
            .filter_map(|&(session_index, project_index)| {
                let session = self.sessions.get(session_index)?;
                let store = self.projects.get(project_index)?.store.as_ref()?;
                Some((session, store))
            })
            .collect()
    }
}

impl EngramRootReclamationSnapshot {
    fn capture_small_tables(
        inner: &StateInner,
        unpublished: Arc<Vec<EngramWorkSourceRoot>>,
        retired: Arc<EngramReclamationRetiredRunsIndex>,
    ) -> Self {
        let schedule = &inner.engram_root_reclamation;
        Self {
            roots: inner.engram_work_source_roots.clone(),
            unpublished,
            journals: inner
                .engram_named_root_journal
                .iter()
                .map(|journal| EngramReclamationJournal {
                    store: journal.store.clone(),
                    claim_id: journal.claim_id.clone(),
                    binding: journal.read_binding.clone(),
                    pending: journal.pending.is_some(),
                })
                .collect(),
            reader_snapshot: Arc::new(EngramRootReaderSnapshot::empty()),
            evaluations: Arc::new(Vec::new()),
            pending_releases: inner
                .engram_named_root_release_audit
                .iter()
                .filter(|record| {
                    !record.acknowledged
                        && record.route != EngramNamedRootReleaseRoute::Canonical.label()
                })
                .map(|record| record.selection.clone())
                .collect(),
            quarantined: inner.quarantined_persisted_session_ids.clone(),
            last_store: schedule.last_store.clone(),
            cooldowns: schedule.cooldowns.clone(),
            deferred: schedule.deferred.clone(),
            refused_claims: schedule.refused_claims.clone(),
            retired,
            disposition_cooldowns: schedule.disposition_cooldowns.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn capture(inner: &StateInner) -> Self {
        let (unpublished, retired) = collect_naming_history_projection(inner);
        let mut snapshot =
            Self::capture_small_tables(inner, Arc::new(unpublished), Arc::new(retired));
        snapshot.reader_snapshot = Arc::new(EngramRootReaderSnapshot::capture(inner));
        snapshot.evaluations = Arc::new(collect_open_evaluations(inner));
        snapshot
    }

    pub(crate) fn capture_reader_cached(inner: &mut StateInner) -> Arc<EngramRootReaderSnapshot> {
        let mut cache = std::mem::take(&mut inner.engram_root_reclamation.capture_cache);
        let reader_snapshot = cache.reader_snapshot(inner, true);
        inner.engram_root_reclamation.capture_cache = cache;
        reader_snapshot
    }

    /// Captures scheduler inputs for a recurring tick at `now`.
    /// When the bounded small reclamation tables show neither a canonical
    /// candidate nor a disposition holder check is due at `now`, skips reading
    /// `sessions`, `projects`, and `delegations` entirely. Otherwise reuses
    /// and incrementally updates the stamp-validated `capture_cache`.
    ///
    /// Callers must pass the same `now` to `plan(now)` and `disposition_due(now)`
    /// and must not call `readers()` directly on a tick snapshot, because reader
    /// fields are omitted or limited to `sessions` when canonical planning is not
    /// due at `now`.
    pub(crate) fn capture_for_tick(inner: &mut StateInner, now: std::time::Instant) -> Self {
        let mut cache = std::mem::take(&mut inner.engram_root_reclamation.capture_cache);
        let (unpublished, retired) = cache.naming_history(inner);
        let mut snapshot = Self::capture_small_tables(inner, unpublished, retired);
        let needs_canonical = snapshot.has_canonical_candidate(now);
        let needs_disposition_holders = !needs_canonical
            && !snapshot.has_pending_release()
            && snapshot.has_disposition_candidate(now);
        if needs_canonical || needs_disposition_holders {
            snapshot.reader_snapshot = cache.reader_snapshot(inner, needs_canonical);
            if needs_canonical {
                snapshot.evaluations = cache.evaluations(inner);
            }
        }
        inner.engram_root_reclamation.capture_cache = cache;
        snapshot
    }

    fn canonical_candidate_binding<'a>(
        &'a self,
        root: &EngramWorkSourceRoot,
        now: std::time::Instant,
    ) -> Option<&'a EngramControlWorkBinding> {
        if self
            .cooldowns
            .iter()
            .any(|(selection, until)| selection == root && now < *until)
        {
            return None;
        }
        let journal = self.journal(root)?;
        let binding = journal.binding.as_ref().filter(|binding| {
            !journal.pending && binding.work_id == root.work_id && binding.claim_id == root.claim_id
        })?;
        (!self.retired(&root.store, binding)).then_some(binding)
    }

    fn has_canonical_candidate(&self, now: std::time::Instant) -> bool {
        self.roots
            .iter()
            .chain(
                self.unpublished
                    .iter()
                    .filter(|root| !self.roots.contains(root)),
            )
            .any(|root| self.canonical_candidate_binding(root, now).is_some())
    }

    fn has_pending_release(&self) -> bool {
        self.pending_releases
            .iter()
            .any(|selection| !self.roots.contains(selection))
    }

    fn root_needs_disposition_holder_check(
        &self,
        root: &EngramWorkSourceRoot,
        now: std::time::Instant,
    ) -> bool {
        if self.quarantined.contains(&root.named_by_session)
            || self
                .disposition_cooldowns
                .iter()
                .any(|(cooling, until)| cooling == root && *until > now)
        {
            return false;
        }
        let journal = self.journal(root);
        if journal.is_some_and(|journal| journal.pending) {
            return false;
        }
        let association = journal
            .and_then(|journal| journal.binding.as_ref())
            .is_some_and(|binding| {
                binding.work_id == root.work_id && binding.claim_id == root.claim_id
            });
        !association
            || self
                .refused_claims
                .iter()
                .any(|(store, claim)| *store == root.store && *claim == root.claim_id)
            || journal
                .and_then(|journal| journal.binding.as_ref())
                .is_some_and(|binding| self.retired(&root.store, binding))
    }

    fn has_disposition_candidate(&self, now: std::time::Instant) -> bool {
        self.roots
            .iter()
            .any(|root| self.root_needs_disposition_holder_check(root, now))
    }

    pub(crate) fn retired(
        &self,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
    ) -> bool {
        self.retired
            .get(store)
            .and_then(|by_claim| by_claim.get(&binding.claim_id))
            .is_some_and(|runs| {
                runs.iter()
                    .any(|retired| engram_same_recovery_run(retired, binding))
            })
    }

    pub(crate) fn journal(&self, root: &EngramWorkSourceRoot) -> Option<&EngramReclamationJournal> {
        self.journals
            .iter()
            .find(|journal| journal.store == root.store && journal.claim_id == root.claim_id)
    }

    pub(crate) fn readers(&self) -> Vec<(&EngramReclamationSession, &EngramAuthorityStoreKey)> {
        self.reader_snapshot.readers()
    }

    pub(crate) fn plan(&self, now: std::time::Instant) -> Vec<EngramRootReclamationTask> {
        #[cfg(test)]
        engram_root_reclamation_planning_boundary("canonical", &[]);
        let mut candidates = self
            .roots
            .iter()
            .chain(
                self.unpublished
                    .iter()
                    .filter(|root| !self.roots.contains(root)),
            )
            .filter_map(|root| {
                self.canonical_candidate_binding(root, now)
                    .map(|binding| (root.clone(), binding))
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Vec::new();
        }
        candidates.sort_by(|(a, _), (b, _)| {
            a.named_at
                .cmp(&b.named_at)
                .then(a.generation.cmp(&b.generation))
        });
        let readers = self.readers();
        let mut stores: BTreeMap<
            EngramAuthorityStoreKey,
            std::collections::VecDeque<EngramRootReclamationTask>,
        > = BTreeMap::new();
        for (root, binding) in candidates {
            if !readers.iter().any(|(_, store)| **store == root.store) {
                continue;
            }
            let owner = readers.iter().find(|(session, store)| {
                **store == root.store
                    && session
                        .binding
                        .as_ref()
                        .is_some_and(|current| engram_same_recovery_run(current, binding))
            });
            let route = match owner {
                Some(_)
                    if self
                        .evaluations
                        .iter()
                        .any(|(store, work)| *store == root.store && *work == root.work_id) =>
                {
                    continue;
                }
                Some((session, _)) if session.idle => {
                    EngramRootReclamationRoute::Current(session.id.clone())
                }
                Some(_) => continue,
                None => EngramRootReclamationRoute::Unfocused,
            };
            stores
                .entry(root.store.clone())
                .or_default()
                .push_back(EngramRootReclamationTask { root, route });
        }
        let mut order = stores.keys().cloned().collect::<Vec<_>>();
        if let Some(last) = &self.last_store
            && !order.is_empty()
        {
            let start = order.partition_point(|store| store <= last) % order.len();
            order.rotate_left(start);
        }
        let mut plan = engram_root_reclamation_deferred_first(&mut stores, self.deferred.as_ref());
        while plan.len() < ENGRAM_ROOT_RECLAMATION_READ_LIMIT {
            let mut advanced = false;
            for store in &order {
                if let Some(task) = stores.get_mut(store).and_then(|roots| roots.pop_front()) {
                    plan.push(task);
                    advanced = true;
                }
                if plan.len() == ENGRAM_ROOT_RECLAMATION_READ_LIMIT {
                    break;
                }
            }
            if !advanced {
                break;
            }
        }
        plan
    }

    pub(crate) fn disposition_due(&self, now: std::time::Instant) -> bool {
        #[cfg(test)]
        engram_root_reclamation_planning_boundary("disposition", &[]);
        self.has_pending_release()
            || self.roots.iter().any(|root| {
                self.root_needs_disposition_holder_check(root, now)
                    && !self.reader_snapshot.sessions.iter().any(|session| {
                        session.binding.as_ref().is_some_and(|binding| {
                            binding.work_id == root.work_id && binding.claim_id == root.claim_id
                        })
                    })
            })
    }
}
