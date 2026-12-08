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
use crate::engram_control_mode::session_resource_reset_in_progress;
use crate::engram_host_adapter::{EngramAuthorityStoreKey, EngramControlWorkBinding};
use crate::engram_named_root::release::EngramNamedRootReleaseRoute;
use crate::engram_root_authority::engram_same_recovery_run;
use crate::engram_source_roots::EngramWorkSourceRoot;
use crate::state::StateInner;
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{AcceptanceEvaluationSubmission, DelegationStatus, SessionStatus};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
pub(crate) struct EngramRootReclamationSnapshot {
    pub(crate) roots: Vec<EngramWorkSourceRoot>,
    pub(crate) unpublished: Vec<EngramWorkSourceRoot>,
    pub(crate) journals: Vec<EngramReclamationJournal>,
    pub(crate) reader_snapshot: EngramRootReaderSnapshot,
    pub(crate) evaluations: Vec<(EngramAuthorityStoreKey, String)>,
    pending_releases: Vec<EngramWorkSourceRoot>,
    pub(crate) quarantined: BTreeSet<String>,
    pub(crate) last_store: Option<EngramAuthorityStoreKey>,
    pub(crate) cooldowns: Vec<(EngramWorkSourceRoot, std::time::Instant)>,
    pub(crate) deferred: Option<EngramWorkSourceRoot>,
    pub(crate) refused_claims: Vec<(EngramAuthorityStoreKey, String)>,
    /// Runs Engram definitively refused (engram_retained_run_settlement.rs):
    /// never read again, and their roots are due for disposition.
    pub(crate) retired: Vec<(EngramAuthorityStoreKey, EngramControlWorkBinding)>,
    pub(crate) disposition_cooldowns: Vec<(EngramWorkSourceRoot, std::time::Instant)>,
}

pub(crate) struct EngramReclamationJournal {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) claim_id: String,
    pub(crate) binding: Option<EngramControlWorkBinding>,
    pub(crate) pending: bool,
}

pub(crate) struct EngramReclamationSession {
    pub(crate) id: String,
    pub(crate) project_id: Option<String>,
    child_shape: bool,
    pub(crate) local: bool,
    pub(crate) enabled: bool,
    pub(crate) idle: bool,
    pub(crate) binding: Option<EngramControlWorkBinding>,
}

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
}

impl EngramRootReaderSnapshot {
    pub(crate) fn capture(inner: &StateInner) -> Self {
        Self {
            inventory_available: inner.require_delegation_inventory().is_ok(),
            sessions: inner
                .sessions
                .iter()
                .inspect(|_| {
                    #[cfg(test)]
                    engram_root_reclamation_planning_boundary("reader_capture_session", &[]);
                })
                .map(|record| EngramReclamationSession {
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
                })
                .collect(),
            projects: inner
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
                .collect(),
            parents: inner
                .delegations
                .iter()
                .map(|delegation| {
                    #[cfg(test)]
                    engram_root_reclamation_planning_boundary("reader_capture_parent", &[]);
                    (
                        delegation.child_session_id.clone(),
                        delegation.parent_session_id.clone(),
                    )
                })
                .collect(),
        }
    }

    // Mirrors the reader-view predicates in engram_session_authority.rs.
    // Resolve ancestry on the owned metadata, never by re-entering StateInner.
    // First-match order, orphan child refusal and cycle refusal are preserved.
    fn reader_project<'a>(
        &'a self,
        session: &EngramReclamationSession,
        sessions: &HashMap<&str, &EngramReclamationSession>,
        parents: &HashMap<&str, &str>,
        projects: &HashMap<&str, &'a EngramReclamationProject>,
    ) -> Option<&'a EngramReclamationProject> {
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
                current = sessions.get(parents.get(current.id.as_str())?)?;
            }
        } else {
            session.project_id.as_deref()?
        };
        projects
            .get(project_id)
            .copied()
            .filter(|project| project.eligible)
    }

    pub(crate) fn readers(&self) -> Vec<(&EngramReclamationSession, &EngramAuthorityStoreKey)> {
        if !self.inventory_available {
            return Vec::new();
        }
        let mut sessions = HashMap::new();
        for session in &self.sessions {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("reader_index_session", &[]);
            sessions.entry(session.id.as_str()).or_insert(session);
        }
        let mut parents = HashMap::new();
        for (child, parent) in &self.parents {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("reader_index_parent", &[]);
            parents.entry(child.as_str()).or_insert(parent.as_str());
        }
        let mut projects = HashMap::new();
        for project in &self.projects {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("reader_index_project", &[]);
            projects.entry(project.id.as_str()).or_insert(project);
        }
        self.sessions
            .iter()
            .filter_map(|session| {
                #[cfg(test)]
                engram_root_reclamation_planning_boundary("reader_select_session", &[]);
                sessions.get(session.id.as_str()).copied()
            })
            .filter_map(|session| {
                self.reader_project(session, &sessions, &parents, &projects)
                    .and_then(|project| project.store.as_ref())
                    .map(|store| (session, store))
            })
            .collect()
    }
}

impl EngramRootReclamationSnapshot {
    pub(crate) fn capture(inner: &StateInner) -> Self {
        let schedule = &inner.engram_root_reclamation;
        Self {
            roots: inner.engram_work_source_roots.clone(),
            unpublished: inner
                .engram_work_naming_history
                .iter()
                .flat_map(|history| &history.retirements)
                .filter(|notice| !notice.published)
                .map(|notice| notice.selection.clone())
                .collect(),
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
            reader_snapshot: EngramRootReaderSnapshot::capture(inner),
            evaluations: inner
                .delegations
                .iter()
                .filter(|delegation| {
                    matches!(
                        delegation.status,
                        DelegationStatus::Queued
                            | DelegationStatus::Running
                            | DelegationStatus::Held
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
                        .filter_map(move |work| {
                            target.store.clone().map(|store| (store, work.clone()))
                        })
                })
                .collect(),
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
            retired: inner
                .engram_work_naming_history
                .iter()
                .flat_map(|history| {
                    history
                        .retired_runs
                        .iter()
                        .map(|retired| (history.store.clone(), retired.binding.clone()))
                })
                .collect(),
            disposition_cooldowns: schedule.disposition_cooldowns.clone(),
        }
    }

    pub(crate) fn retired(
        &self,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
    ) -> bool {
        self.retired.iter().any(|(retired_store, retired)| {
            retired_store == store && engram_same_recovery_run(retired, binding)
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
        let readers = self.readers();
        let mut roots = self.roots.clone();
        roots.extend(
            self.unpublished
                .iter()
                .filter(|root| !self.roots.contains(root))
                .cloned(),
        );
        roots.sort_by(|a, b| {
            a.named_at
                .cmp(&b.named_at)
                .then(a.generation.cmp(&b.generation))
        });
        let mut stores: BTreeMap<
            EngramAuthorityStoreKey,
            std::collections::VecDeque<EngramRootReclamationTask>,
        > = BTreeMap::new();
        for root in roots {
            if !readers.iter().any(|(_, store)| **store == root.store)
                || self
                    .cooldowns
                    .iter()
                    .any(|(selection, until)| selection == &root && now < *until)
            {
                continue;
            }
            let Some(journal) = self.journal(&root) else {
                continue;
            };
            let Some(binding) = journal.binding.as_ref().filter(|binding| {
                !journal.pending
                    && binding.work_id == root.work_id
                    && binding.claim_id == root.claim_id
            }) else {
                continue;
            };
            // A retired run has nothing to answer; disposition removes its root.
            if self.retired(&root.store, binding) {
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
        self.pending_releases
            .iter()
            .any(|selection| !self.roots.contains(selection))
            || self.roots.iter().any(|root| {
                let journal = self.journal(root);
                let association = journal
                    .and_then(|journal| journal.binding.as_ref())
                    .is_some_and(|binding| {
                        binding.work_id == root.work_id && binding.claim_id == root.claim_id
                    });
                let refused = self
                    .refused_claims
                    .iter()
                    .any(|(store, claim)| *store == root.store && *claim == root.claim_id)
                    || journal
                        .and_then(|journal| journal.binding.as_ref())
                        .is_some_and(|binding| self.retired(&root.store, binding));
                let held = self.reader_snapshot.sessions.iter().any(|session| {
                    session.binding.as_ref().is_some_and(|binding| {
                        binding.work_id == root.work_id && binding.claim_id == root.claim_id
                    })
                });
                (!association || refused)
                    && !held
                    && !self.quarantined.contains(&root.named_by_session)
                    && !journal.is_some_and(|journal| journal.pending)
                    && !self
                        .disposition_cooldowns
                        .iter()
                        .any(|(cooling, until)| cooling == root && *until > now)
            })
    }
}
