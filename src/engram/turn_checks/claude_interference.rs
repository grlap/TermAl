// Interference of outstanding Claude work with Engram evidence: the one rule
// that decides whether retained Claude work fences a verification record or
// mixes a grant, and the reconciliation every transition calls.
//
// Owns: the interval clock that orders hazard registrations against record
// ends, the projection of the retained hazards (each live session's
// outstanding and unknown work, and the work deleted sessions left), the
// overlap rule (an interval that may overlap and a place that may hold the
// record, with the exact self-relation of a recognised simple full gate and
// the run it launched as the only exception), the cause told for a fence, and
// the reconciliation in both directions under the caller's state lock: a
// hazard registered, promoted, placed further or orphaned against every
// unpublished check, carried run and live grant; and a check started, carried
// or published, or a grant begun, against every retained hazard. A carried
// run is split at its first terminal read: work registered before it fences
// the run outright, and work registered after it is kept on the run as
// potential interference, which each settlement candidate is judged against
// by its own closure when it is consumed (`carried.rs`). A fence
// and kept potential are sticky: a later end of the work, or a narrower view
// of it, never lifts them.
// The current restriction an agent is told is projected from the same facts
// and differs from the fences once the work ends.
//
// Does not own: the registry of outstanding work and its retirement, the
// exclusion of a grant from another turn's activity, or the notices
// (`claude/outstanding_work.rs`); checks (`lifecycle.rs`), carried
// runs (`carried.rs`) or grants (`engram_host_adapter.rs`).
//
// New file; it centralises the fencing `claude/outstanding_work.rs`,
// `lifecycle.rs` and `carried.rs` each did at their own
// entry points.

use crate::SessionSequence;
use crate::claude::{
    ClaudeHazardCause, ClaudeOrphanedWork, ClaudeOutstandingWork, claude_mark_observation_mixed,
};
use crate::engram::check::{EngramCheckCommand, engram_path_key};
use crate::engram::named_root::EngramNamedRootState;
use crate::engram::turn_checks::carried::engram_is_simple_full_launcher;
#[cfg(test)]
use crate::engram::turn_checks::lifecycle::engram_session_may_write;
use crate::engram::turn_checks::lifecycle::{
    engram_session_in_turn, engram_session_worktree, engram_worktrees_may_hold,
};
use crate::message_sequence::SequenceStamp;
use crate::persist::{PersistMetadataStamp, PersistTracked};
use crate::session::RuntimeToken;
use crate::state::{SessionRecord, StateInner};
use crate::wire::{DelegationRecord, DelegationWritePolicy};
use std::collections::{BTreeSet, HashSet};
use std::path::Path as FsPath;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EngramHazardScanCounts {
    /// Session rows inspected while building or incrementally refreshing the
    /// session hazard index.
    pub(crate) session_index_visits: usize,
    /// Delegation records scanned while rebuilding the cached read-only
    /// delegation child set.
    pub(crate) delegation_scans: usize,
    /// Live sessions evaluated by `engram_session_hazards`.
    pub(crate) session_hazard_evals: usize,
}

#[cfg(test)]
thread_local! {
    static ENGRAM_HAZARD_SCAN_COUNTS: std::cell::Cell<Option<EngramHazardScanCounts>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn observe_engram_hazard_scans<T>(
    operation: impl FnOnce() -> T,
) -> (T, EngramHazardScanCounts) {
    struct Restore(Option<EngramHazardScanCounts>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENGRAM_HAZARD_SCAN_COUNTS.with(|counts| counts.set(self.0));
        }
    }
    let previous = ENGRAM_HAZARD_SCAN_COUNTS
        .with(|counts| counts.replace(Some(EngramHazardScanCounts::default())));
    let _restore = Restore(previous);
    let result = operation();
    let observed = ENGRAM_HAZARD_SCAN_COUNTS.with(|counts| counts.get().unwrap_or_default());
    (result, observed)
}

fn record_session_index_visits(count: usize) {
    #[cfg(test)]
    ENGRAM_HAZARD_SCAN_COUNTS.with(|counts| {
        if let Some(mut current) = counts.get() {
            current.session_index_visits += count;
            counts.set(Some(current));
        }
    });
    #[cfg(not(test))]
    let _ = count;
}

fn record_delegation_scans(count: usize) {
    #[cfg(test)]
    ENGRAM_HAZARD_SCAN_COUNTS.with(|counts| {
        if let Some(mut current) = counts.get() {
            current.delegation_scans += count;
            counts.set(Some(current));
        }
    });
    #[cfg(not(test))]
    let _ = count;
}

fn record_session_hazard_eval() {
    #[cfg(test)]
    ENGRAM_HAZARD_SCAN_COUNTS.with(|counts| {
        if let Some(mut current) = counts.get() {
            current.session_hazard_evals += 1;
            counts.set(Some(current));
        }
    });
}

/// Whether `record` currently holds any unpublished turn check, carried check,
/// or unadmitted observation state that hazard reconciliation can affect.
pub(super) fn engram_session_has_reconcilable_state(record: &SessionRecord) -> bool {
    !record.engram.active_turn_checks.is_empty()
        || !record.engram.carried_checks.is_empty()
        || record.engram.unadmitted_active_turn.is_some()
        || !record.engram.unadmitted_closing_jobs.is_empty()
}

/// Incremental, stamp-validated index over `StateInner::sessions` for hot
/// Claude interference and overlap checks. Every indexed predicate depends
/// solely on fields without interior mutability, so `SharedSequence::stamp`
/// and `dirty_indices_since` capture every mutation.
#[derive(Debug)]
pub(super) struct EngramHazardSessionIndex {
    stamp: SequenceStamp,
    /// Ascending session indices where `record.claude_outstanding.any()` is true.
    pub(super) claude_work_sessions: BTreeSet<usize>,
    /// Ascending session indices with non-empty `engram.active_turn_checks`.
    pub(super) active_turn_check_sessions: BTreeSet<usize>,
    /// Sessions with original launcher output still open, including detached starts.
    pub(super) pending_launcher_sessions: BTreeSet<usize>,
    /// Ascending session indices with non-empty `engram.carried_checks`.
    pub(super) carried_check_sessions: BTreeSet<usize>,
    /// Ascending session indices that have `engram.running_codex_tests` or
    /// currently satisfy `engram_session_in_turn`.
    pub(super) active_writer_sessions: BTreeSet<usize>,
    /// Ascending session indices satisfying `engram_session_has_reconcilable_state`.
    pub(super) reconcilable_sessions: BTreeSet<usize>,
}

impl EngramHazardSessionIndex {
    fn set_membership(set: &mut BTreeSet<usize>, index: usize, present: bool) {
        if present {
            set.insert(index);
        } else {
            set.remove(&index);
        }
    }

    fn update_row(&mut self, index: usize, record: &SessionRecord) {
        Self::set_membership(
            &mut self.claude_work_sessions,
            index,
            record.claude_outstanding.any(),
        );
        Self::set_membership(
            &mut self.active_turn_check_sessions,
            index,
            !record.engram.active_turn_checks.is_empty(),
        );
        Self::set_membership(
            &mut self.pending_launcher_sessions,
            index,
            !record.pending_launcher_outputs.is_empty(),
        );
        Self::set_membership(
            &mut self.carried_check_sessions,
            index,
            !record.engram.carried_checks.is_empty(),
        );
        Self::set_membership(
            &mut self.active_writer_sessions,
            index,
            !record.engram.running_codex_tests.is_empty() || engram_session_in_turn(record),
        );
        Self::set_membership(
            &mut self.reconcilable_sessions,
            index,
            engram_session_has_reconcilable_state(record),
        );
    }

    fn build(sessions: &SessionSequence) -> Self {
        record_session_index_visits(sessions.len());
        let mut index_state = Self {
            stamp: sessions.stamp(),
            claude_work_sessions: BTreeSet::new(),
            active_turn_check_sessions: BTreeSet::new(),
            pending_launcher_sessions: BTreeSet::new(),
            carried_check_sessions: BTreeSet::new(),
            active_writer_sessions: BTreeSet::new(),
            reconcilable_sessions: BTreeSet::new(),
        };
        for (index, record) in sessions.iter().enumerate() {
            index_state.update_row(index, record);
        }
        index_state
    }
}

/// Process-local, stamp-validated index cache inside `StateInner` that keeps
/// command/tool-call completion and Claude interference reconciliation off
/// full session and delegation scans. Never persisted; starts cold on
/// construction or restore.
#[derive(Debug, Default)]
pub(crate) struct EngramHazardIndexCache {
    sessions: Option<EngramHazardSessionIndex>,
    read_only_delegation_children: Option<(PersistMetadataStamp, HashSet<String>)>,
}

impl EngramHazardIndexCache {
    pub(super) fn refresh_sessions(
        &mut self,
        sessions: &SessionSequence,
    ) -> &EngramHazardSessionIndex {
        ensure_sessions_index(&mut self.sessions, sessions)
    }

    pub(super) fn split_refresh_sessions(
        &mut self,
        sessions: &SessionSequence,
    ) -> (
        &EngramHazardSessionIndex,
        &mut Option<(PersistMetadataStamp, HashSet<String>)>,
    ) {
        let Self {
            sessions: session_cache,
            read_only_delegation_children,
        } = self;
        let session_index = ensure_sessions_index(session_cache, sessions);
        (session_index, read_only_delegation_children)
    }
}

fn ensure_sessions_index<'a>(
    cache: &'a mut Option<EngramHazardSessionIndex>,
    sessions: &SessionSequence,
) -> &'a EngramHazardSessionIndex {
    let rebuild = match cache.as_mut() {
        Some(existing) => match sessions.dirty_indices_since(&existing.stamp) {
            Ok(None) => false,
            Ok(Some(dirty_indices)) => {
                record_session_index_visits(dirty_indices.len());
                for index in dirty_indices {
                    existing.update_row(index, &sessions[index]);
                }
                existing.stamp = sessions.stamp();
                false
            }
            Err(()) => true,
        },
        None => true,
    };
    if rebuild {
        *cache = Some(EngramHazardSessionIndex::build(sessions));
    }
    cache.as_ref().expect("session hazard index populated")
}

/// Cached O(1) read-only delegation child lookup invalidated automatically on
/// any `PersistTracked` mutation of `delegations`.
pub(super) fn session_may_write_with_cache(
    cache: &mut Option<(PersistMetadataStamp, HashSet<String>)>,
    sessions: &SessionSequence,
    delegations: &PersistTracked<Vec<DelegationRecord>>,
    index: usize,
) -> bool {
    let current_stamp = delegations.stamp();
    let needs_rebuild = match cache.as_ref() {
        Some((cached_stamp, _)) => *cached_stamp != current_stamp,
        None => true,
    };
    if needs_rebuild {
        record_delegation_scans(delegations.len());
        let read_only_children = delegations
            .iter()
            .filter(|delegation| matches!(delegation.write_policy, DelegationWritePolicy::ReadOnly))
            .map(|delegation| delegation.child_session_id.clone())
            .collect();
        *cache = Some((current_stamp, read_only_children));
    }
    let (_, read_only_children) = cache
        .as_ref()
        .expect("read-only delegation child index populated");
    !read_only_children.contains(&sessions[index].session.id)
}

/// Whether the session at `index` may write, using `StateInner`'s cached
/// read-only delegation child index.
pub(crate) fn engram_session_may_write_cached(inner: &mut StateInner, index: usize) -> bool {
    let StateInner {
        sessions,
        delegations,
        engram_hazard_index,
        ..
    } = inner;
    session_may_write_with_cache(
        &mut engram_hazard_index.read_only_delegation_children,
        sessions,
        delegations,
        index,
    )
}

/// Orders hazard registrations against the ends of the records they may
/// overlap. Process-wide and monotone (one SeqCst counter). It is advanced
/// under the state lock for registrations and off it when a capture
/// completes, where the tick is stored under the capture's own lock with its
/// result.
static ENGRAM_INTERFERENCE_CLOCK: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// The next instant of the interference clock.
pub(crate) fn engram_interference_tick() -> u64 {
    ENGRAM_INTERFERENCE_CLOCK.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Whose work a hazard is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngramHazardOwner {
    /// A live session, by index, and what another session is told of it.
    Session {
        index: usize,
        cause: ClaudeHazardCause,
    },
    /// A deleted session's work, kept on the host.
    Deleted { cause: ClaudeHazardCause },
}

/// One retained piece of outstanding Claude work that restricts: background
/// or subagent work, another runtime's or another turn's, or unknown work
/// (`ClaudeOutstandingEntry::is_hazard`). A root foreground command of its
/// session's current runtime and turn is not one: that turn's running
/// commands mark what it may write under, and it becomes one when its turn
/// or runtime is gone.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct EngramClaudeHazard {
    pub(crate) owner: EngramHazardOwner,
    /// Its tool-use id; `None` for work kept only as unknown.
    pub(crate) key: Option<String>,
    /// A top-level call of a recognised simple full gate.
    pub(crate) self_gate: bool,
    pub(crate) nested: bool,
    /// Its session may write; a deleted session's work counts as writing.
    owner_writes: bool,
    /// Where it may write; `None` is a worktree TermAl could not name.
    pub(crate) locations: Vec<Option<String>>,
    /// When it was first registered: it may have written from then on.
    pub(crate) registered_at: u64,
}

/// One unpublished verification record of the session at `session`.
pub(crate) struct EngramInterferenceSubject<'a> {
    pub(crate) session: usize,
    pub(crate) key: &'a str,
    /// The path key of the worktree it tested.
    pub(crate) root: String,
    /// When its evidence interval closed: for a turn check, after its command
    /// ended and both its snapshots were taken (`EngramTurnCheck::interference_end`);
    /// `None` while it may still be reached. A carried run is always open here,
    /// since any later settlement may record what work wrote; each of its
    /// candidates is judged by its own closure when it is consumed
    /// (`engram_carried_candidate_closure`).
    pub(crate) ended_at: Option<u64>,
    /// Its command is a recognised simple full gate.
    pub(crate) simple_full_gate: bool,
}

/// The hazards of `work`, owned by `owner`, whose session runs `current` at
/// turn `turn_generation`; only those of `keys` when given.
pub(crate) fn engram_hazards_of_work(
    owner: &EngramHazardOwner,
    work: &ClaudeOutstandingWork,
    current: Option<&RuntimeToken>,
    turn_generation: u64,
    adopted_generation: Option<u64>,
    owner_writes: bool,
    keys: Option<&[String]>,
) -> Vec<EngramClaudeHazard> {
    let mut hazards: Vec<EngramClaudeHazard> = work
        .entries
        .iter()
        .filter(|entry| keys.is_none_or(|keys| keys.contains(&entry.key)))
        .filter(|entry| entry.is_hazard(current, turn_generation, adopted_generation))
        .map(|entry| EngramClaudeHazard {
            owner: owner.clone(),
            key: Some(entry.key.clone()),
            self_gate: entry.self_gate,
            nested: entry.nested,
            owner_writes,
            locations: entry.locations.clone(),
            registered_at: entry.registered_at,
        })
        .collect();
    if work.unknown && keys.is_none() {
        hazards.push(EngramClaudeHazard {
            owner: owner.clone(),
            key: None,
            self_gate: false,
            nested: false,
            owner_writes,
            locations: work.unknown_locations.clone(),
            registered_at: work.unknown_registered_at,
        });
    }
    hazards
}

/// Whether `work` has at least one hazard matching `keys` (when given),
/// checked before allocating owner strings or consulting delegation write
/// policy.
fn engram_work_has_matching_hazard(
    work: &ClaudeOutstandingWork,
    current: Option<&RuntimeToken>,
    turn_generation: u64,
    adopted_generation: Option<u64>,
    keys: Option<&[String]>,
) -> bool {
    (work.unknown && keys.is_none())
        || work.entries.iter().any(|entry| {
            keys.is_none_or(|keys| keys.contains(&entry.key))
                && entry.is_hazard(current, turn_generation, adopted_generation)
        })
}

/// The hazards of the live session at `index`, only those of `keys` when
/// given, using the cached read-only delegation child index.
fn engram_session_hazards_in(
    sessions: &SessionSequence,
    delegations: &PersistTracked<Vec<DelegationRecord>>,
    read_only_cache: &mut Option<(PersistMetadataStamp, HashSet<String>)>,
    index: usize,
    keys: Option<&[String]>,
) -> Vec<EngramClaudeHazard> {
    record_session_hazard_eval();
    let record = &sessions[index];
    if !record.claude_outstanding.any() {
        return Vec::new();
    }
    let current = record.runtime.runtime_token();
    if !engram_work_has_matching_hazard(
        &record.claude_outstanding,
        current.as_ref(),
        record.active_turn_generation,
        record.adopted_claude_turn_generation,
        keys,
    ) {
        return Vec::new();
    }
    let owner = EngramHazardOwner::Session {
        index,
        cause: ClaudeHazardCause::OtherSession {
            session_id: record.session.id.clone(),
            name: record.session.name.clone(),
        },
    };
    let owner_writes = session_may_write_with_cache(read_only_cache, sessions, delegations, index);
    engram_hazards_of_work(
        &owner,
        &record.claude_outstanding,
        current.as_ref(),
        record.active_turn_generation,
        record.adopted_claude_turn_generation,
        owner_writes,
        keys,
    )
}

/// The hazards the deleted session `session_id` left on the host.
fn engram_orphaned_hazards_in(
    claude_orphaned_work: &[ClaudeOrphanedWork],
    session_id: Option<&str>,
) -> Vec<EngramClaudeHazard> {
    claude_orphaned_work
        .iter()
        .filter(|orphan| session_id.is_none_or(|id| orphan.session_id == id))
        .flat_map(|orphan| {
            let owner = EngramHazardOwner::Deleted {
                cause: ClaudeHazardCause::DeletedSession {
                    session_id: orphan.session_id.clone(),
                },
            };
            // Nothing of a deleted session is its current turn's own.
            engram_hazards_of_work(&owner, &orphan.work, None, 0, None, true, None)
        })
        .collect()
}

/// Every retained hazard: each live session's (in ascending session-index
/// order), then the deleted sessions'. Uses the stamp-validated session and
/// delegation caches inside `StateInner` to avoid full scans on every call.
pub(crate) fn engram_claude_hazards(inner: &mut StateInner) -> Vec<EngramClaudeHazard> {
    let StateInner {
        sessions,
        delegations,
        claude_orphaned_work,
        engram_hazard_index,
        ..
    } = inner;
    let (session_index, read_only_cache) = engram_hazard_index.split_refresh_sessions(sessions);
    let mut hazards: Vec<EngramClaudeHazard> = session_index
        .claude_work_sessions
        .iter()
        .flat_map(|&index| {
            engram_session_hazards_in(sessions, delegations, read_only_cache, index, None)
        })
        .collect();
    hazards.extend(engram_orphaned_hazards_in(claude_orphaned_work, None));
    hazards
}

/// Uncached reference projection over every live session and orphaned entry,
/// used by parity tests to verify exact semantic equivalence with
/// `engram_claude_hazards`.
#[cfg(test)]
pub(crate) fn engram_claude_hazards_uncached(inner: &StateInner) -> Vec<EngramClaudeHazard> {
    let mut hazards: Vec<EngramClaudeHazard> = (0..inner.sessions.len())
        .flat_map(|index| {
            let record = &inner.sessions[index];
            let owner = EngramHazardOwner::Session {
                index,
                cause: ClaudeHazardCause::OtherSession {
                    session_id: record.session.id.clone(),
                    name: record.session.name.clone(),
                },
            };
            engram_hazards_of_work(
                &owner,
                &record.claude_outstanding,
                record.runtime.runtime_token().as_ref(),
                record.active_turn_generation,
                record.adopted_claude_turn_generation,
                engram_session_may_write(inner, index),
                None,
            )
        })
        .collect();
    hazards.extend(engram_orphaned_hazards_in(
        &inner.claude_orphaned_work,
        None,
    ));
    hazards
}

/// The rule: whether `hazard` may have written under `subject`, and why.
/// It may when its registration is not after the record closed and, for
/// another session's or a deleted session's work, a place it may write in may
/// hold the record's worktree. The session's own restricting work leaves its
/// provenance unresolved whatever workspace it measures. The only exception is
/// relational: the exact call of a recognised simple full gate does not fence
/// the record of the run it launched itself; it fences everything else.
pub(crate) fn engram_claude_interference(
    hazard: &EngramClaudeHazard,
    subject: &EngramInterferenceSubject<'_>,
) -> Option<ClaudeHazardCause> {
    if subject
        .ended_at
        .is_some_and(|ended_at| hazard.registered_at > ended_at)
    {
        return None;
    }
    match &hazard.owner {
        EngramHazardOwner::Session { index, .. } if *index == subject.session => {
            let own_launch = hazard.self_gate
                && !hazard.nested
                && subject.simple_full_gate
                && hazard.key.as_deref() == Some(subject.key);
            (!own_launch).then_some(ClaudeHazardCause::OwnSession)
        }
        EngramHazardOwner::Session { cause, .. } => (hazard.owner_writes
            && engram_worktrees_may_hold(&hazard.locations, &subject.root))
        .then(|| cause.clone()),
        EngramHazardOwner::Deleted { cause } => {
            engram_worktrees_may_hold(&hazard.locations, &subject.root).then(|| cause.clone())
        }
    }
}

/// The first of `hazards` that may have written under `subject`, and why.
fn engram_claude_interference_cause(
    hazards: &[EngramClaudeHazard],
    subject: &EngramInterferenceSubject<'_>,
) -> Option<ClaudeHazardCause> {
    hazards
        .iter()
        .find_map(|hazard| engram_claude_interference(hazard, subject))
}

// Source attribution has no self-launch exception. An unresolved measured
// worktree cannot prove that retained writing work was somewhere else.
fn engram_observation_interference_cause(
    hazards: &[EngramClaudeHazard],
    session: usize,
    root: Option<&str>,
) -> Option<ClaudeHazardCause> {
    if let Some(root) = root {
        return engram_claude_interference_cause(
            hazards,
            &EngramInterferenceSubject {
                session,
                key: "",
                root: root.to_owned(),
                ended_at: None,
                simple_full_gate: false,
            },
        );
    }
    hazards.iter().find_map(|hazard| match &hazard.owner {
        EngramHazardOwner::Session { index, .. } if *index == session => {
            Some(ClaudeHazardCause::OwnSession)
        }
        EngramHazardOwner::Session { cause, .. } if hazard.owner_writes => Some(cause.clone()),
        EngramHazardOwner::Deleted { cause } => Some(cause.clone()),
        _ => None,
    })
}

/// Applies `hazards` to the unpublished records and the live grant of the
/// session at `consumer`, or of every session. Each open or closed turn check
/// they may overlap is fenced with the first cause. Each carried run is fenced
/// outright by work registered no later than its first terminal read, and
/// keeps the earliest later registration, with its cause, as potential
/// interference for its candidates to be judged against at consumption. The
/// grant is mixed by the session's own restricting work, whatever gate it
/// launched. A record already fenced keeps its first cause. Under the state
/// lock, in the section of the transition.
fn engram_apply_claude_hazards_to_record(
    index: usize,
    record: &mut SessionRecord,
    hazards: &[EngramClaudeHazard],
) -> bool {
    for check in &mut record.engram.active_turn_checks {
        let subject = EngramInterferenceSubject {
            session: index,
            key: &check.key,
            root: engram_path_key(&check.target.root),
            ended_at: check.interference_end(),
            simple_full_gate: engram_is_simple_full_launcher(&check.command),
        };
        if let Some(cause) = engram_claude_interference_cause(hazards, &subject) {
            check.overlapped = true;
            check.fenced_by_outstanding.get_or_insert(cause);
        }
    }
    for carried in &mut record.engram.carried_checks {
        if carried.fence.is_some() {
            continue;
        }
        // A carried run stays open until it is consumed or refused: any
        // later settlement may record what the work wrote. Work
        // registered before its run was read as terminal precedes every
        // candidate's closure, so it fences it outright. Work registered
        // after that is kept as potential interference, which each
        // candidate is judged against by its own closure at consumption
        // (`engram_take_settled_carried_checks`).
        let subject = EngramInterferenceSubject {
            session: index,
            key: &carried.check.key,
            root: engram_path_key(&carried.check.target.root),
            ended_at: None,
            simple_full_gate: engram_is_simple_full_launcher(&carried.check.command),
        };
        let terminal_at = carried.ended().then_some(()).and(carried.terminal_at);
        for hazard in hazards {
            let Some(cause) = engram_claude_interference(hazard, &subject) else {
                continue;
            };
            match terminal_at {
                Some(terminal_at) if hazard.registered_at > terminal_at => {
                    if carried
                        .potential
                        .as_ref()
                        .is_none_or(|(earliest, _)| hazard.registered_at < *earliest)
                    {
                        carried.potential = Some((hazard.registered_at, cause));
                    }
                }
                _ => {
                    carried.fence = Some(cause.describe());
                    carried.check.fenced_by_outstanding.get_or_insert(cause);
                    break;
                }
            }
        }
    }
    let worktree = engram_session_worktree(record);
    let mixes_source = record
        .engram
        .unadmitted_active_turn
        .as_ref()
        .filter(|trace| {
            trace.generation == record.active_turn_generation && !trace.source_attribution_uncertain
        })
        .is_some_and(|trace| {
            let root = trace
                .opening_root
                .as_ref()
                .and_then(|opening| opening.source_root.as_ref())
                .map(|named| engram_path_key(FsPath::new(&named.root)))
                .or_else(|| worktree.clone());
            engram_observation_interference_cause(hazards, index, root.as_deref()).is_some()
        });
    if mixes_source {
        claude_mark_observation_mixed(record);
    }
    let mut changed = mixes_source;
    for job in &mut record.engram.unadmitted_closing_jobs {
        if job.trace.source_attribution_uncertain {
            continue;
        }
        let root = match &job.scope.root {
            EngramNamedRootState::Bound { workspace_id, .. } => {
                Some(engram_path_key(FsPath::new(workspace_id)))
            }
            _ if job.scope.workdir == record.session.workdir => worktree.clone(),
            _ => None,
        };
        if engram_observation_interference_cause(hazards, index, root.as_deref()).is_some() {
            job.trace.source_attribution_uncertain = true;
            changed = true;
        }
    }
    changed
}

fn engram_claude_hazards_affect_record(
    index: usize,
    record: &SessionRecord,
    hazards: &[EngramClaudeHazard],
) -> bool {
    for check in &record.engram.active_turn_checks {
        if check.overlapped && check.fenced_by_outstanding.is_some() {
            continue;
        }
        let subject = EngramInterferenceSubject {
            session: index,
            key: &check.key,
            root: engram_path_key(&check.target.root),
            ended_at: check.interference_end(),
            simple_full_gate: engram_is_simple_full_launcher(&check.command),
        };
        if engram_claude_interference_cause(hazards, &subject).is_some() {
            return true;
        }
    }
    for carried in &record.engram.carried_checks {
        if carried.fence.is_some() {
            continue;
        }
        let subject = EngramInterferenceSubject {
            session: index,
            key: &carried.check.key,
            root: engram_path_key(&carried.check.target.root),
            ended_at: None,
            simple_full_gate: engram_is_simple_full_launcher(&carried.check.command),
        };
        let terminal_at = carried.ended().then_some(()).and(carried.terminal_at);
        for hazard in hazards {
            if engram_claude_interference(hazard, &subject).is_none() {
                continue;
            }
            match terminal_at {
                Some(terminal_at) if hazard.registered_at > terminal_at => {
                    if carried
                        .potential
                        .as_ref()
                        .is_none_or(|(earliest, _)| hazard.registered_at < *earliest)
                    {
                        return true;
                    }
                }
                _ => return true,
            }
        }
    }
    let worktree = engram_session_worktree(record);
    let mixes_source = record
        .engram
        .unadmitted_active_turn
        .as_ref()
        .filter(|trace| {
            trace.generation == record.active_turn_generation && !trace.source_attribution_uncertain
        })
        .is_some_and(|trace| {
            let root = trace
                .opening_root
                .as_ref()
                .and_then(|opening| opening.source_root.as_ref())
                .map(|named| engram_path_key(FsPath::new(&named.root)))
                .or_else(|| worktree.clone());
            engram_observation_interference_cause(hazards, index, root.as_deref()).is_some()
        });
    if mixes_source {
        return true;
    }
    for job in &record.engram.unadmitted_closing_jobs {
        if job.trace.source_attribution_uncertain {
            continue;
        }
        let root = match &job.scope.root {
            EngramNamedRootState::Bound { workspace_id, .. } => {
                Some(engram_path_key(FsPath::new(workspace_id)))
            }
            _ if job.scope.workdir == record.session.workdir => worktree.clone(),
            _ => None,
        };
        if engram_observation_interference_cause(hazards, index, root.as_deref()).is_some() {
            return true;
        }
    }
    false
}

fn engram_apply_claude_hazards(
    inner: &mut StateInner,
    hazards: &[EngramClaudeHazard],
    consumer: Option<usize>,
) {
    if hazards.is_empty() {
        return;
    }
    if let Some(consumer) = consumer {
        if !inner.sessions.get(consumer).is_some_and(|record| {
            engram_session_has_reconcilable_state(record)
                && engram_claude_hazards_affect_record(consumer, record, hazards)
        }) {
            return;
        }
        if engram_apply_claude_hazards_to_record(consumer, &mut inner.sessions[consumer], hazards) {
            inner.stamp_session_at_index(consumer);
        }
        return;
    }
    // Visit and detach only rows that actually change so unrelated or
    // non-overlapping sessions are neither scanned nor detached from pending
    // immutable cuts.
    let targets: Vec<usize> = inner
        .engram_hazard_index
        .refresh_sessions(&inner.sessions)
        .reconcilable_sessions
        .iter()
        .copied()
        .filter(|&index| {
            engram_claude_hazards_affect_record(index, &inner.sessions[index], hazards)
        })
        .collect();
    let mut changed_sources = Vec::new();
    for index in targets {
        if engram_apply_claude_hazards_to_record(index, &mut inner.sessions[index], hazards) {
            changed_sources.push(index);
        }
    }
    for index in changed_sources {
        inner.stamp_session_at_index(index);
    }
}

/// Direction one: the work `keys` of the session at `owner` was registered,
/// promoted or placed further, so every unpublished record and live grant it
/// may overlap is reconciled with it, back to when it was registered.
pub(crate) fn engram_reconcile_claude_work(inner: &mut StateInner, owner: usize, keys: &[String]) {
    let hazards = {
        let StateInner {
            sessions,
            delegations,
            engram_hazard_index,
            ..
        } = inner;
        engram_session_hazards_in(
            sessions,
            delegations,
            &mut engram_hazard_index.read_only_delegation_children,
            owner,
            Some(keys),
        )
    };
    engram_apply_claude_hazards(inner, &hazards, None);
}

/// Direction one: the deleted session `session_id` left its work on the
/// host, which now counts wherever it may write.
pub(crate) fn engram_reconcile_orphaned_claude_work(inner: &mut StateInner, session_id: &str) {
    let hazards = engram_orphaned_hazards_in(&inner.claude_orphaned_work, Some(session_id));
    engram_apply_claude_hazards(inner, &hazards, None);
}

/// Direction two: a record of the session at `consumer` started, was
/// carried or is about to be published, so its unpublished records and its
/// live grant are reconciled with every retained hazard.
pub(crate) fn engram_reconcile_claude_consumer(inner: &mut StateInner, consumer: usize) {
    if !inner
        .sessions
        .get(consumer)
        .is_some_and(engram_session_has_reconcilable_state)
    {
        return;
    }
    let hazards = engram_claude_hazards(inner);
    engram_apply_claude_hazards(inner, &hazards, Some(consumer));
}

/// The cause a check of the session at `index`, starting now as the call
/// `key` running `command` in the worktree with path key `root`, is fenced
/// by: direction two at its start.
pub(crate) fn engram_claude_start_cause(
    inner: &mut StateInner,
    index: usize,
    key: &str,
    command: &EngramCheckCommand,
    root: &str,
) -> Option<ClaudeHazardCause> {
    let subject = EngramInterferenceSubject {
        session: index,
        key,
        root: root.to_owned(),
        ended_at: None,
        simple_full_gate: engram_is_simple_full_launcher(command),
    };
    engram_claude_interference_cause(&engram_claude_hazards(inner), &subject)
}

/// The current restriction, projected from the same facts as the fences: why
/// a check of the session at `index` (or of no session), starting now in the
/// worktree with path key `root`, would be fenced by work of any other
/// session or a deleted one. Differs from a stored fence once that work ends.
pub(crate) fn engram_claude_current_restriction(
    inner: &mut StateInner,
    index: Option<usize>,
    root: &str,
) -> Option<ClaudeHazardCause> {
    let subject = EngramInterferenceSubject {
        session: index.unwrap_or(usize::MAX),
        key: "",
        root: root.to_owned(),
        ended_at: None,
        simple_full_gate: false,
    };
    engram_claude_hazards(inner)
        .iter()
        .filter(|hazard| {
            !matches!(hazard.owner, EngramHazardOwner::Session { index: owner, .. } if Some(owner) == index)
        })
        .find_map(|hazard| engram_claude_interference(hazard, &subject))
}
