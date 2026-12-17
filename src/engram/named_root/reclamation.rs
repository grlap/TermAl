// Owns acknowledged host-side retirement of exact retained named roots.
// Uses the existing authority owner and canonical reader; does not create
// producer events, infer claim end from disk state, or adopt session focus.

use crate::engram::host_adapter::engram_session_reader_view_locked;
use crate::engram::host_adapter::{
    ENGRAM_MIN_CALL_TIMEOUT, EngramAuthorityStoreKey, EngramControlWorkBinding,
};
use crate::engram::named_root::authority::{
    ENGRAM_AUTHORITY_IMAGE_SUPERSEDED_ERROR, EngramSelectionRead, engram_authority_work_unresolved,
    engram_root_recovery_readers, engram_same_recovery_run,
};
use crate::engram::named_root::binding::{
    EngramNamedRootReadResponse, EngramNamedRootState, EngramRootRetirement,
    engram_named_root_read_obsoletes, engram_root_journal,
};
use crate::engram::named_root::capacity::{
    engram_named_root_retire_claim_journal_locked, engram_named_root_session_present,
    engram_root_claim_retirement_reason,
};
use crate::engram::named_root::release::{
    engram_named_root_claim_holder, engram_named_root_own_session_authorized,
    engram_named_root_session_held_claim, engram_named_root_status_line,
    engram_named_root_status_locked, engram_named_root_unacknowledged_releases,
    engram_retained_root_reason,
};
#[cfg(test)]
use crate::engram::named_root::retained_runs::engram_run_retired;
use crate::engram::source::{
    ENGRAM_WORK_SOURCE_ROOT_LIMIT, EngramSourceRootNotice, EngramSourceRootResponse,
    EngramWorkSourceRoot,
};
use crate::prompt_queue::session_resource_reset_in_progress;
use crate::state::{AppState, StateInner};
#[cfg(test)]
use crate::wire::{AcceptanceEvaluationSubmission, DelegationStatus};
use crate::wire::{ApiError, SessionStatus};
use anyhow::Result;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use uuid::Uuid;

/// How many roots one pass takes up. Each costs one read, and a root with
/// something to settle a second, so a pass makes at most twice this many, and
/// the pass's shared budget and each root's cooldown bound them all.
pub(crate) const ENGRAM_ROOT_RECLAMATION_READ_LIMIT: usize = 8;
pub(crate) const ENGRAM_ROOT_RECLAMATION_BUDGET: Duration = ENGRAM_MIN_CALL_TIMEOUT;
// Scheduling cadence is independent of the admitted operation's hard limit.
pub(crate) const ENGRAM_ROOT_RECLAMATION_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const ENGRAM_ROOT_RECLAMATION_COOLDOWN: Duration = Duration::from_secs(30);
/// The least of a pass's shared budget a planned root's recovery starts
/// with: its per-root share. A scheduling floor only, not a budget that
/// suffices for a publication: a slow task can still overrun it.
const ENGRAM_ROOT_RECLAMATION_TASK_FLOOR: Duration = Duration::from_millis(
    ENGRAM_ROOT_RECLAMATION_BUDGET.as_millis() as u64 / ENGRAM_ROOT_RECLAMATION_READ_LIMIT as u64,
);
/// The longest refusal text a recorded pass attempt keeps, in characters.
pub(crate) const ENGRAM_ROOT_PASS_ATTEMPT_DETAIL_CHARS: usize = 160;

/// Runtime scheduling only. Durable publication obligations stay in the
/// existing work history; restarting cannot lose a pending retirement.
#[derive(Default)]
pub(crate) struct EngramRootReclamationSchedule {
    pub(crate) flight: Option<String>,
    pub(crate) last_store: Option<EngramAuthorityStoreKey>,
    pub(crate) next_due: Option<std::time::Instant>,
    pub(crate) cooldowns: Vec<(EngramWorkSourceRoot, std::time::Instant)>,
    /// The one exact selection the last pass reached below its floor and
    /// left untouched: the next plan puts it first while it stays eligible.
    pub(crate) deferred: Option<EngramWorkSourceRoot>,
    /// The last automatic pass attempt on each retained selection, at most
    /// one each and never more than the named-root capacity: diagnostic only.
    pub(crate) attempts: Vec<EngramRootPassAttempt>,
    /// Claims whose canonical read Engram refused as no longer their run's
    /// claim (capacity.rs): runtime only, so a restart
    /// reads them again before any disposition.
    pub(crate) refused_claims: Vec<(EngramAuthorityStoreKey, String)>,
    /// Roots the disposition pass examined and kept, until when it leaves
    /// them alone (capacity.rs).
    pub(crate) disposition_cooldowns: Vec<(EngramWorkSourceRoot, std::time::Instant)>,
    /// Stamp-validated incremental cache of reader and open-evaluation inputs
    /// for recurring scheduler ticks (snapshot.rs). Runtime only.
    pub(crate) capture_cache: EngramRootReclamationCache,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngramRootReclamationRoute {
    Unfocused,
    Current(String),
    OwnClear(String),
}

#[derive(Clone, Debug)]
pub(crate) struct EngramRootReclamationTask {
    pub(crate) root: EngramWorkSourceRoot,
    pub(crate) route: EngramRootReclamationRoute,
}

/// The last automatic pass attempt on one exact retained selection. Never
/// authority: it decides no eligibility, classification or admission. It
/// is runtime state, so it may be absent after a restart, and its absence
/// is no evidence that a pass is running.
#[derive(Clone, Debug)]
pub(crate) struct EngramRootPassAttempt {
    pub(crate) root: EngramWorkSourceRoot,
    pub(crate) at: std::time::Instant,
    /// `None`: the attempt completed and canonical authority kept the root.
    /// `Some`: it was refused, with its HTTP status and bounded, clean text.
    pub(crate) refusal: Option<(u16, String)>,
}

/// Whether `root` is still retained: named, or awaiting its retirement's
/// publication.
fn engram_root_reclamation_still_retained(inner: &StateInner, root: &EngramWorkSourceRoot) -> bool {
    inner.engram_work_source_roots.contains(root)
        || inner
            .engram_work_naming_history
            .iter()
            .flat_map(|history| &history.retirements)
            .any(|notice| notice.selection == *root && !notice.published)
}

/// A refusal's text as an attempt keeps it: control characters and runs of
/// whitespace become one space, and it is cut to a fixed length.
fn engram_root_pass_attempt_detail(message: &str) -> String {
    let cleaned = message
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.chars().count() <= ENGRAM_ROOT_PASS_ATTEMPT_DETAIL_CHARS {
        return cleaned;
    }
    let mut cut = cleaned
        .chars()
        .take(ENGRAM_ROOT_PASS_ATTEMPT_DETAIL_CHARS - 1)
        .collect::<String>();
    cut.push('…');
    cut
}

/// Drop every attempt whose selection is no longer retained.
fn engram_prune_root_pass_attempts_locked(inner: &mut StateInner) {
    let attempts = std::mem::take(&mut inner.engram_root_reclamation.attempts);
    inner.engram_root_reclamation.attempts = attempts
        .into_iter()
        .filter(|attempt| engram_root_reclamation_still_retained(inner, &attempt.root))
        .collect();
}

/// Record a pass's attempt on `root`, replacing its earlier one. A retired
/// root keeps none.
pub(crate) fn engram_record_root_pass_attempt_locked(
    inner: &mut StateInner,
    root: &EngramWorkSourceRoot,
    at: std::time::Instant,
    outcome: &Result<bool, ApiError>,
) {
    engram_prune_root_pass_attempts_locked(inner);
    inner
        .engram_root_reclamation
        .attempts
        .retain(|attempt| attempt.root != *root);
    if matches!(outcome, Ok(true)) || !engram_root_reclamation_still_retained(inner, root) {
        return;
    }
    let refusal = outcome.as_ref().err().map(|error| {
        (
            error.status.as_u16(),
            engram_root_pass_attempt_detail(&error.message),
        )
    });
    let attempts = &mut inner.engram_root_reclamation.attempts;
    attempts.push(EngramRootPassAttempt {
        root: root.clone(),
        at,
        refusal,
    });
    let excess = attempts.len().saturating_sub(ENGRAM_WORK_SOURCE_ROOT_LIMIT);
    attempts.drain(..excess);
}

/// The last automatic pass attempt on a retained `root`, as the named-root
/// status view shows it: a past attempt, not the state of any transition.
pub(crate) fn engram_root_pass_attempt_text(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
    now: std::time::Instant,
) -> Option<String> {
    if !engram_root_reclamation_still_retained(inner, root) {
        return None;
    }
    let attempt = inner
        .engram_root_reclamation
        .attempts
        .iter()
        .find(|attempt| attempt.root == *root)?;
    let age = now.saturating_duration_since(attempt.at).as_secs();
    Some(match &attempt.refusal {
        None => format!(
            "last automatic pass attempt {age} s ago: completed, and canonical authority kept the root"
        ),
        Some((status, detail)) => {
            format!("last automatic pass attempt {age} s ago: refused: {detail} (HTTP {status})")
        }
    })
}

mod snapshot;
pub(crate) use snapshot::*;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_ENGRAM_ROOT_RECLAMATION_PLANNING: std::cell::RefCell<
        Option<Box<dyn Fn(&str, &[EngramRootReclamationTask])>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn engram_root_reclamation_planning_boundary(
    phase: &str,
    plan: &[EngramRootReclamationTask],
) {
    TEST_ENGRAM_ROOT_RECLAMATION_PLANNING.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(phase, plan);
        }
    });
}

pub(crate) struct EngramRootReclamationFlight {
    pub(crate) state: AppState,
    pub(crate) id: String,
}

impl Drop for EngramRootReclamationFlight {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.state.inner.lock()
            && inner.engram_root_reclamation.flight.as_ref() == Some(&self.id)
        {
            inner.engram_root_reclamation.flight = None;
        }
    }
}

// These eligibility and owner questions read the narrow reader view
// (engram/host_adapter/session_authority.rs), never a full binding target: a target also
// captures a root read fence cloning every root, journal and project store,
// and these run under the global lock for every root and session.
pub(crate) fn engram_root_reclamation_session_is_reader(
    inner: &StateInner,
    session_id: &str,
    store: &EngramAuthorityStoreKey,
) -> bool {
    engram_session_reader_view_locked(inner, session_id)
        .is_some_and(|view| view.store == Some(store))
}

pub(crate) fn engram_root_reclamation_reader_exists(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
) -> bool {
    inner
        .sessions
        .iter()
        .any(|record| engram_root_reclamation_session_is_reader(inner, &record.session.id, store))
}

pub(crate) fn engram_named_root_current_owner(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
) -> Option<String> {
    let binding = engram_root_journal(
        &inner.engram_named_root_journal,
        &root.store,
        &root.claim_id,
    )?
    .read_binding
    .as_ref()?;
    // A retained local run view is not current store authority. Use this same
    // predicate when planning and when revalidating an off-lock read.
    inner
        .sessions
        .iter()
        .find(|record| {
            record
                .engram
                .active_cached_work_binding()
                .is_some_and(|current| engram_same_recovery_run(current, binding))
                && engram_root_reclamation_session_is_reader(inner, &record.session.id, &root.store)
        })
        .map(|record| record.session.id.clone())
}

pub(crate) fn engram_named_root_current_binding(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
) -> bool {
    engram_named_root_current_owner(inner, root).is_some()
}

// A newer fence supersedes a cached hold even when the same session
// reacquired the claim. Keep the binding itself for turn-closing observations.
fn supersede_older_run_bindings(
    inner: &mut StateInner,
    store: &EngramAuthorityStoreKey,
    run: &EngramControlWorkBinding,
    fence: i64,
) {
    for index in 0..inner.sessions.len() {
        let record = &inner.sessions[index];
        if let Some(cached) = record.engram.active_cached_work_binding()
            && cached.claim_fence < fence
            && engram_same_recovery_run(cached, run)
            && engram_root_reclamation_session_is_reader(inner, &record.session.id, store)
        {
            let cached = cached.clone();
            inner.sessions[index]
                .engram
                .mark_work_binding_unheld(&cached);
        }
    }
}

pub(crate) fn engram_root_reclamation_idle_owner(inner: &StateInner, session_id: &str) -> bool {
    inner.find_session_index(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        !record.runtime_stop_in_progress
            && record.engram.source_root_bind_owner.is_none()
            && !session_resource_reset_in_progress(inner, record)
            && matches!(
                record.session.status,
                SessionStatus::Idle | SessionStatus::Error
            )
            && record.unmediated_claude_turn.is_none()
            && engram_session_reader_view_locked(inner, session_id).is_some()
    })
}

pub(crate) fn engram_root_reclamation_route_current(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
    route: &EngramRootReclamationRoute,
) -> bool {
    match route {
        EngramRootReclamationRoute::Unfocused => !engram_named_root_current_binding(inner, root),
        EngramRootReclamationRoute::Current(session_id) => {
            engram_named_root_current_owner(inner, root).as_ref() == Some(session_id)
                && engram_root_reclamation_idle_owner(inner, session_id)
        }
        EngramRootReclamationRoute::OwnClear(session_id) => {
            engram_named_root_own_session_authorized(inner, session_id, root)
                && engram_session_reader_view_locked(inner, session_id)
                    .is_some_and(|view| view.store == Some(&root.store))
        }
    }
}

/// Whether an evaluator delegation of `work_id` in `store` is open (queued,
/// running or held) and has not submitted: its evaluation still has to pass
/// the root check. Its own budget ends it, so it never pins a root for good.
#[cfg(test)]
fn engram_work_has_open_evaluation_locked(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    work_id: &str,
) -> bool {
    inner.delegations.iter().any(|delegation| {
        matches!(
            delegation.status,
            DelegationStatus::Queued | DelegationStatus::Running | DelegationStatus::Held
        ) && delegation
            .acceptance_evaluation
            .as_ref()
            .is_some_and(|target| {
                target.store.as_ref() == Some(store)
                    && matches!(target.submission, AcceptanceEvaluationSubmission::None)
                    && (target
                        .naming_history
                        .as_ref()
                        .is_some_and(|token| token.work_id == work_id)
                        || target
                            .source_root
                            .as_ref()
                            .is_some_and(|root| root.work_id == work_id))
            })
    })
}

/// The start of a plan: the last pass's deferred selection, taken out of its
/// store's queue of eligible roots, when it is there. Only an eligible,
/// exactly equal selection is found, so a replaced, retired, cooling-down or
/// otherwise ineligible one gets no priority. It goes before the read-limit
/// cutoff; the other roots keep their order and store rotation.
fn engram_root_reclamation_deferred_first(
    stores: &mut BTreeMap<
        EngramAuthorityStoreKey,
        std::collections::VecDeque<EngramRootReclamationTask>,
    >,
    deferred: Option<&EngramWorkSourceRoot>,
) -> Vec<EngramRootReclamationTask> {
    deferred
        .and_then(|deferred| {
            let queue = stores.get_mut(&deferred.store)?;
            let position = queue.iter().position(|task| task.root == *deferred)?;
            queue.remove(position)
        })
        .into_iter()
        .collect()
}

// Retain the former locked planner as a differential test oracle. Production
// scheduling uses the narrow owned snapshot, never this state-wide scan.
#[cfg(test)]
pub(crate) fn engram_root_reclamation_plan_locked(
    inner: &StateInner,
    now: std::time::Instant,
) -> Vec<EngramRootReclamationTask> {
    let mut roots = inner.engram_work_source_roots.clone();
    roots.extend(
        inner
            .engram_work_naming_history
            .iter()
            .flat_map(|history| &history.retirements)
            .filter(|notice| {
                !notice.published && !inner.engram_work_source_roots.contains(&notice.selection)
            })
            .map(|notice| notice.selection.clone()),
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
        if !engram_root_reclamation_reader_exists(inner, &root.store)
            || inner
                .engram_root_reclamation
                .cooldowns
                .iter()
                .any(|(selection, until)| selection == &root && now < *until)
        {
            continue;
        }
        let Some(journal) = engram_root_journal(
            &inner.engram_named_root_journal,
            &root.store,
            &root.claim_id,
        ) else {
            continue;
        };
        if journal.pending.is_some()
            || journal.read_binding.as_ref().is_none_or(|binding| {
                binding.work_id != root.work_id || binding.claim_id != root.claim_id
            })
        {
            continue;
        }
        // A retired run has nothing to answer, as in the snapshot's plan.
        if journal.read_binding.as_ref().is_some_and(|binding| {
            engram_run_retired(&inner.engram_work_naming_history, &root.store, binding)
        }) {
            continue;
        }
        let route = match engram_named_root_current_owner(inner, &root) {
            // A pass over a root whose work is being evaluated only re-learns
            // the same binding, and its unpublished window would refuse the
            // evaluator's submission as retryable: leave the root alone
            // until the evaluation is submitted or ends. Retiring an ended
            // claim's root (the Unfocused route) is never held back.
            Some(_)
                if engram_work_has_open_evaluation_locked(inner, &root.store, &root.work_id) =>
            {
                continue;
            }
            Some(session_id) if engram_root_reclamation_idle_owner(inner, &session_id) => {
                EngramRootReclamationRoute::Current(session_id)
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
    if let Some(last) = &inner.engram_root_reclamation.last_store
        && !order.is_empty()
    {
        let start = order.partition_point(|store| store <= last) % order.len();
        order.rotate_left(start);
    }
    let mut plan = engram_root_reclamation_deferred_first(
        &mut stores,
        inner.engram_root_reclamation.deferred.as_ref(),
    );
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

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramNamedRootRetirementNotice {
    pub(crate) id: String,
    pub(crate) selection: EngramWorkSourceRoot,
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) read: EngramNamedRootReadResponse,
    pub(crate) line: String,
    #[serde(default)]
    pub(crate) published: bool,
    #[serde(default)]
    pub(crate) delivered: bool,
    /// The authority transition that removed the selection: the only owner
    /// a removal can happen under. An operator's canonical release credits a
    /// retirement to itself only when this is its own transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) owner: Option<String>,
}

/// The retirement notice of exactly `root` made under the authority
/// transition `owner`, if one exists.
pub(crate) fn engram_named_root_retired_by<'a>(
    inner: &'a StateInner,
    root: &EngramWorkSourceRoot,
    owner: &str,
) -> Option<&'a EngramNamedRootRetirementNotice> {
    inner
        .engram_work_naming_history
        .iter()
        .flat_map(|history| &history.retirements)
        .find(|notice| notice.selection == *root && notice.owner.as_deref() == Some(owner))
}

/// A completed binding may already have been retired by maintenance. Reading
/// that exact published result grants no naming or producer-write authority.
pub(crate) fn engram_completed_own_root_clear_locked(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    session_id: &str,
    work: &str,
) -> Option<EngramSourceRootResponse> {
    let history = inner.engram_work_naming_history.iter().find(|history| {
        &history.store == store
            && (history.work_id == work
                || history
                    .retirements
                    .iter()
                    .any(|notice| notice.selection.short_ref == work))
    })?;
    if engram_authority_work_unresolved(inner, store, &history.work_id)
        || inner
            .engram_work_source_roots
            .iter()
            .any(|root| &root.store == store && root.work_id == history.work_id)
    {
        return None;
    }
    let owner = history.transition.as_ref()?;
    let notice = history.retirements.iter().rev().find(|notice| {
        notice.published
            && notice.selection.store == *store
            && notice.selection.work_id == history.work_id
            && (notice.selection.named_by_session == session_id
                || engram_named_root_session_held_claim(inner, session_id, &notice.selection))
            && notice.read.run.state == "completed"
            && notice.owner.as_deref() == Some(owner.id.as_str())
            && engram_same_recovery_run(&notice.binding, &owner.binding)
    })?;
    // A newer locally held claim cannot inherit the old completion result.
    if inner.sessions.iter().any(|record| {
        record
            .engram
            .active_cached_work_binding()
            .is_some_and(|binding| {
                binding.work_id == history.work_id && binding.claim_id != notice.selection.claim_id
            })
    }) {
        return None;
    }
    Some(EngramSourceRootResponse {
        work_ref: notice.selection.short_ref.clone(),
        work_id: history.work_id.clone(),
        root: None,
        source_basis: None,
        unmeasured: None,
        generation: 0,
        sealed: None,
        evaluation_notice: None,
        notice: format!(
            "`{}`: already ended by completion; no name was changed and no producer event was created.",
            notice.selection.short_ref
        ),
    })
}

pub(crate) fn engram_named_root_capacity(inner: &StateInner) -> usize {
    inner.engram_work_source_roots.len()
        + inner.engram_work_naming_history.iter().flat_map(|history| &history.retirements)
            .filter(|notice| !notice.published
                && !inner.engram_work_source_roots.contains(&notice.selection))
            .count()
        // An operator release reserves its slot until the writer commits it.
        + engram_named_root_unacknowledged_releases(inner)
}

/// Marks the work's retirement notices published and returns their stderr
/// lines; the caller writes them with `engram_root_reclamation_emit` once it
/// has released the global guard.
#[must_use]
pub(crate) fn engram_publish_root_retirements_locked(
    inner: &mut StateInner,
    store: &EngramAuthorityStoreKey,
    work: &str,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(history) = inner.engram_work_naming_history.find_mut(|history| {
        &history.store == store
            && history.work_id == work
            && history.retirements.iter().any(|notice| !notice.published)
    }) {
        for notice in &mut history.retirements {
            if !notice.published {
                notice.published = true;
                lines.push(format!("engram> {}", notice.line));
            }
        }
    }
    lines
}

// Test-only record of the reclamation lines written to stderr, so a witness
// can show they were written, and written without the global lock.
#[cfg(test)]
thread_local! {
    static TEST_ENGRAM_RECLAMATION_EMITTED: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn take_engram_root_reclamation_emitted() -> Vec<String> {
    TEST_ENGRAM_RECLAMATION_EMITTED.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

/// Writes one reclamation line to stderr. Never under the global state lock:
/// a slow or blocked stderr must not extend the guard every session waits on.
pub(crate) fn engram_root_reclamation_emit(state: &AppState, line: &str) {
    #[cfg(test)]
    {
        assert!(
            state.inner.is_not_held_by_current_thread_for_test(),
            "named-root reclamation wrote stderr under the global state lock: {line}"
        );
        TEST_ENGRAM_RECLAMATION_EMITTED.with(|lines| lines.borrow_mut().push(line.to_owned()));
    }
    #[cfg(not(test))]
    let _ = state;
    eprintln!("{line}");
}

pub(crate) fn engram_root_retirement_reason(
    root: &EngramWorkSourceRoot,
    proof: &EngramNamedRootReadResponse,
) -> Option<&'static str> {
    // Even terminal facts must not erase a local generation ahead of the
    // canonical event. A missing event is not proof about a named selection.
    let generation = proof
        .latest_event
        .as_ref()
        .and_then(|event| u64::try_from(event.generation).ok())?;
    if generation < root.generation {
        return None;
    }
    match proof.run.state.as_str() {
        "completed" => Some("its run completed"),
        "cancelled" => Some("its run was cancelled"),
        _ if matches!(
            proof.named_root,
            EngramNamedRootState::UnboundByRelease { .. }
        ) =>
        {
            Some("its root was released")
        }
        _ if proof.definitively_unbound() => Some("its canonical binding ended"),
        _ if engram_named_root_read_obsoletes(root, Some(&proof.named_root), generation) => {
            Some("its canonical named-root binding superseded this selection")
        }
        _ => None,
    }
}

pub(crate) fn engram_retire_exact_root_locked(
    inner: &mut StateInner,
    root: &EngramWorkSourceRoot,
    binding: &EngramControlWorkBinding,
    proof: &EngramNamedRootReadResponse,
) {
    // A run fact first; otherwise the read claim's own state
    // (capacity.rs) may show the claim closed, judging a
    // lapse only while no session holds a binding for it.
    let naming_session_present = engram_named_root_session_present(inner, &root.named_by_session);
    // A naming session kept aside at restore may still hold the claim, and
    // its binding cannot be read meanwhile: it counts as holding it, as the
    // disposition and operator routes treat it.
    let claim_held = engram_named_root_claim_holder(inner, root).is_some()
        || inner
            .quarantined_persisted_session_ids
            .contains(&root.named_by_session);
    let run_reason = engram_root_retirement_reason(root, proof);
    let claim_reason = run_reason
        .is_none()
        .then(|| {
            engram_root_claim_retirement_reason(
                root,
                proof,
                chrono::Utc::now(),
                naming_session_present,
                claim_held,
            )
        })
        .flatten();
    let Some(reason) = run_reason.or(claim_reason) else {
        return;
    };
    let Some(index) = inner
        .engram_work_source_roots
        .iter()
        .position(|current| current == root)
    else {
        return;
    };
    let Some(history) = inner
        .engram_work_naming_history
        .find_mut(|history| history.store == root.store && history.work_id == root.work_id)
    else {
        return;
    };
    // Keep exact proof/history with the removal, before the complete-image
    // fence. No success, capacity release or notice delivery precedes its ACK.
    let owner = history
        .transition
        .as_ref()
        .map(|transition| transition.id.clone());
    history.retirements.push(EngramNamedRootRetirementNotice {
        id: Uuid::new_v4().to_string(), selection: root.clone(), binding: binding.clone(),
        read: proof.clone(),
        line: format!(
            "[TermAl] Retired named source root {} / {} ({}) at {} (generation {}): {}; canonical read cut {} / {}.",
            format!("{} / {}", root.store.database_path.display(), root.store.project_id),
            root.short_ref, root.work_id, root.root, root.generation,
            reason, proof.read_cut.feed.id, proof.read_cut.position),
        published: false, delivered: false, owner,
    });
    inner.engram_work_source_roots.remove(index);
    // Engram may still show this binding Bound (a lapsed claim's open run),
    // which would keep its journal forever; the claim itself is closed.
    if claim_reason.is_some() {
        engram_named_root_retire_claim_journal_locked(inner, root, EngramRootRetirement::Unbound);
    }
}

pub(crate) fn acknowledge_engram_root_retirements_locked(
    inner: &mut StateInner,
    session_id: &str,
    delivered: &[EngramSourceRootNotice],
) {
    let matching_indices: Vec<usize> = inner
        .engram_work_naming_history
        .iter()
        .enumerate()
        .filter_map(|(index, history)| {
            history
                .retirements
                .iter()
                .any(|notice| {
                    notice.published
                        && !notice.delivered
                        && notice.selection.named_by_session == session_id
                        && delivered.iter().any(|item| item.id == notice.id)
                })
                .then_some(index)
        })
        .collect();
    for index in matching_indices {
        for notice in &mut inner.engram_work_naming_history[index].retirements {
            if notice.published
                && notice.selection.named_by_session == session_id
                && delivered.iter().any(|item| item.id == notice.id)
            {
                notice.delivered = true;
            }
        }
    }
}

impl AppState {
    /// Called by the unconditional test-run index tick. A single global flight
    /// also implies single-flight per store. Control reads stay off its thread.
    pub(crate) fn schedule_engram_root_reclamation(&self, force: bool) -> &'static str {
        let now = self.engram_budget_clock().now();
        let (id, snapshot) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !inner.delegation_inventory_complete() {
                return "delegation inventory is unavailable; reclamation is deferred";
            }
            if inner.engram_root_reclamation.flight.is_some() {
                return "a bounded reclamation pass is already running";
            }
            if !force
                && inner
                    .engram_root_reclamation
                    .next_due
                    .is_some_and(|due| now < due)
            {
                return "the recurring pass is not due yet";
            }
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            // A deferral gives priority to exactly this next plan: whether it
            // plans the root or nothing at all, it is not carried further.
            inner.engram_root_reclamation.deferred = None;
            let id = Uuid::new_v4().to_string();
            inner.engram_root_reclamation.flight = Some(id.clone());
            inner.engram_root_reclamation.next_due = Some(now + ENGRAM_ROOT_RECLAMATION_INTERVAL);
            (id, snapshot)
        };
        // Reserve the flight before unlocking: another scheduler or an
        // operator release cannot overtake this planning pass. Every exit,
        // including an empty plan or failed spawn, releases only this flight.
        let flight = EngramRootReclamationFlight {
            state: self.clone(),
            id,
        };
        let plan = snapshot.plan(now);
        #[cfg(test)]
        engram_root_reclamation_planning_boundary("selected", &plan);
        // A disposition that is due runs in the same flight even when no
        // canonical read is planned (capacity.rs).
        if plan.is_empty() && !snapshot.disposition_due(now) {
            return "no eligible reclamation pass was scheduled";
        }
        drop(snapshot);
        let state = self.clone();
        match std::thread::Builder::new()
            .name("engram-root-reclamation".to_owned())
            .spawn(move || {
                let flight = flight;
                state.run_engram_root_reclamation_pass(plan);
                drop(flight);
                #[cfg(test)]
                state.test_engram_authority_ack_boundary("after_reclamation_pass");
            }) {
            Ok(_) => "a bounded reclamation pass was scheduled",
            Err(error) => {
                // Dropping the unstarted closure also drops its flight guard.
                eprintln!("engram> named-root reclamation could not start: {error}");
                "no reclamation pass was scheduled because its worker could not start"
            }
        }
    }

    pub(crate) fn run_engram_root_reclamation_pass(&self, plan: Vec<EngramRootReclamationTask>) {
        let clock = self.engram_budget_clock();
        let started = clock.now();
        let deadline = started + ENGRAM_ROOT_RECLAMATION_BUDGET;
        let mut attempted = 0;
        {
            // The plan already put the last deferral first, if it stayed
            // eligible; a selection it left out carries no priority further.
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            inner.engram_root_reclamation.deferred = None;
            engram_prune_root_pass_attempts_locked(&mut inner);
        }
        for task in plan.into_iter().take(ENGRAM_ROOT_RECLAMATION_READ_LIMIT) {
            // Below the floor, starting a recovery would knowingly leave it
            // too little of the shared budget: defer this one root untouched,
            // with no recovery and no cooldown, and end the pass. Its next
            // pass is the ordinary recurring one, never an earlier one.
            if deadline.saturating_duration_since(clock.now()) < ENGRAM_ROOT_RECLAMATION_TASK_FLOOR
            {
                self.defer_engram_root_reclamation(&task);
                break;
            }
            self.inner
                .lock()
                .expect("state mutex poisoned")
                .engram_root_reclamation
                .last_store = Some(task.root.store.clone());
            attempted += 1;
            let outcome =
                match self.engram_root_read_first_leaves_it(&task.root, &task.route, deadline) {
                    Some(outcome) => outcome,
                    None => {
                        // The read found something to settle, and may have spent
                        // the share that takes: this root waits, untouched, as
                        // one the pass never reached does.
                        if deadline.saturating_duration_since(clock.now())
                            < ENGRAM_ROOT_RECLAMATION_TASK_FLOOR
                        {
                            self.defer_engram_root_reclamation(&task);
                            break;
                        }
                        // Current bindings go to the existing canonical recovery
                        // owner, never a second directory-probe or provider turn.
                        self.recover_one_engram_root_until(&task.root, &task.route, deadline)
                    }
                };
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let still_retained = engram_root_reclamation_still_retained(&inner, &task.root);
            inner
                .engram_root_reclamation
                .cooldowns
                .retain(|(root, until)| root != &task.root && *until > clock.now());
            if still_retained {
                inner.engram_root_reclamation.cooldowns.push((
                    task.root.clone(),
                    clock.now() + ENGRAM_ROOT_RECLAMATION_COOLDOWN,
                ));
            }
            engram_record_root_pass_attempt_locked(&mut inner, &task.root, clock.now(), &outcome);
            drop(inner);
            // Formatted and written after the guard is released.
            engram_root_reclamation_emit(
                self,
                &format!(
                    "engram> named-root reclamation store={} work={} generation={} route={:?} outcome={}",
                    task.root.store.project_id,
                    task.root.work_id,
                    task.root.generation,
                    task.route,
                    match outcome {
                        Ok(true) => "retired".to_owned(),
                        Ok(false) => "retained by canonical authority".to_owned(),
                        Err(error) => format!("retained: {}", error.message),
                    }
                ),
            );
        }
        // Inside the same flight: legacy and claim-refused roots by their
        // recorded rule, reading an item's tracker lifecycle through the Work
        // host reader when it decides (capacity.rs).
        // Its budget runs from this pass's start, so the whole flight stays
        // within a release's wait for it.
        self.run_engram_named_root_disposition_pass(started, &|root| {
            self.read_engram_named_root_item_lifecycle(root)
        });
        engram_root_reclamation_emit(
            self,
            &format!(
                "engram> named-root reclamation pass attempted={} limit={} elapsed_ms={}",
                attempted,
                ENGRAM_ROOT_RECLAMATION_READ_LIMIT,
                clock.now().saturating_duration_since(started).as_millis()
            ),
        );
    }

    fn defer_engram_root_reclamation(&self, task: &EngramRootReclamationTask) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if engram_root_reclamation_still_retained(&inner, &task.root) {
            inner.engram_root_reclamation.deferred = Some(task.root.clone());
        }
        drop(inner);
        engram_root_reclamation_emit(
            self,
            &format!(
                "engram> named-root reclamation store={} work={} generation={} route={:?} outcome=deferred: less than {} ms of the pass budget left",
                task.root.store.project_id,
                task.root.work_id,
                task.root.generation,
                task.route,
                ENGRAM_ROOT_RECLAMATION_TASK_FLOOR.as_millis()
            ),
        );
    }

    /// Reads a settled root before anything touches its work's authority:
    /// preparing an owner takes the work out of Published, so a turn opening
    /// during the pass, or after it left that unfinished, would be unconfirmed
    /// over a read with nothing to settle. For authority this only decides whether
    /// to stop here, with the attempt's outcome. `None` goes on to the ordinary
    /// recovery, which makes all its own checks and its own read after its owner,
    /// and settles nothing on this read, so a stale answer costs only a wait or an
    /// owner it would have prepared anyway. Not settled, or not this pass's to read:
    /// `None` too.
    fn engram_root_read_first_leaves_it(
        &self,
        root: &EngramWorkSourceRoot,
        route: &EngramRootReclamationRoute,
        deadline: std::time::Instant,
    ) -> Option<Result<bool, ApiError>> {
        let binding = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !inner.engram_work_source_roots.contains(root)
                || !engram_root_reclamation_route_current(&inner, root, route)
                || engram_authority_work_unresolved(&inner, &root.store, &root.work_id)
            {
                return None;
            }
            engram_root_journal(
                &inner.engram_named_root_journal,
                &root.store,
                &root.claim_id,
            )
            .filter(|journal| journal.pending.is_none())
            .and_then(|journal| journal.read_binding.clone())
            .filter(|binding| {
                binding.work_id == root.work_id && binding.claim_id == root.claim_id
            })?
        };
        let target = {
            let snapshot = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                EngramRootReclamationSnapshot::capture_reader_cached(&mut inner)
            };
            let readers = snapshot.readers();
            engram_root_recovery_readers(&readers, &root.store, Some(&root.named_by_session))
                .into_iter()
                .find_map(|session| {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    Self::engram_source_root_target_locked(&inner, session)
                        .ok()
                        .flatten()
                        .filter(|target| {
                            target.settings.authority_store_key.as_ref() == Some(&root.store)
                        })
                })?
        };
        #[cfg(test)]
        self.test_engram_authority_ack_boundary("before_recurring_read");
        let clock = self.engram_budget_clock();
        let reserve = deadline.saturating_duration_since(clock.now()) / 4;
        let read =
            self.read_engram_authority_fact_classified_until(&target, &binding, deadline - reserve);
        self.engram_root_read_learns_nothing(root, &binding, &read)
            .then(|| match read {
                Ok(_) => Ok(false),
                // Reported as this attempt's outcome. No authority was touched.
                Err(failure) => Err(failure.into_api()),
            })
    }

    pub(crate) fn engram_root_capacity_refusal(&self) -> ApiError {
        let scheduled = self.schedule_engram_root_reclamation(true);
        let now = self.engram_budget_clock().now();
        let inner = self.inner.lock().expect("state mutex poisoned");
        // One row per retained root (release.rs), so an
        // operator can route an own-clear or an audited release.
        let retained = engram_named_root_status_locked(&inner, now)
            .iter()
            .map(engram_named_root_status_line)
            .collect::<Vec<_>>()
            .join(" | ");
        ApiError::conflict(format!(
            "TermAl retains at most {} named source roots globally; {}. No slot release or successful retry is promised. Unacknowledged retirements still reserve capacity. Retained: {}",
            ENGRAM_WORK_SOURCE_ROOT_LIMIT, scheduled, retained
        ))
    }

    pub(crate) fn recover_one_engram_root_until(
        &self,
        root: &EngramWorkSourceRoot,
        route: &EngramRootReclamationRoute,
        deadline: std::time::Instant,
    ) -> Result<bool, ApiError> {
        self.recover_one_engram_root_traced_until(root, route, deadline, None)
            .map(|(retired, _)| retired)
    }

    /// Explicit releases attach their audit before the prepared-image fence
    /// and resume its retained owner. Maintenance passes no release audit and
    /// keeps the ordinary preparation/publication path.
    pub(crate) fn recover_one_engram_root_traced_until(
        &self,
        root: &EngramWorkSourceRoot,
        route: &EngramRootReclamationRoute,
        deadline: std::time::Instant,
        release_audit: Option<&str>,
    ) -> Result<(bool, EngramSelectionRead), ApiError> {
        let (binding, journal_snapshot, pending_publication) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !engram_root_reclamation_reader_exists(&inner, &root.store) {
                return Err(ApiError::conflict(
                    "state unknown: no eligible reader in the original store; entry retained",
                ));
            }
            match route {
                EngramRootReclamationRoute::Unfocused
                    if engram_named_root_current_binding(&inner, root) =>
                {
                    return Err(ApiError::conflict(
                        "the entry now has a current binding; its existing owner must reconcile it",
                    ));
                }
                EngramRootReclamationRoute::Current(session_id)
                    if engram_named_root_current_owner(&inner, root).as_ref()
                        != Some(session_id)
                        || !engram_root_reclamation_idle_owner(&inner, session_id) =>
                {
                    return Err(ApiError::conflict(
                        "the current reconciliation owner changed or is active; entry retained",
                    ));
                }
                EngramRootReclamationRoute::OwnClear(session_id)
                    if !engram_named_root_own_session_authorized(&inner, session_id, root) =>
                {
                    return Err(ApiError::conflict("not the naming session; entry retained"));
                }
                _ => {}
            }
            let journal = engram_root_journal(
                &inner.engram_named_root_journal,
                &root.store,
                &root.claim_id,
            )
            .ok_or_else(|| {
                ApiError::conflict(
                    "state unknown: no retained canonical run association; entry retained",
                )
            })?;
            if journal.pending.is_some() {
                return Err(ApiError::conflict(
                    "pending producer intent belongs to its existing owner; entry retained",
                ));
            }
            let binding = journal
                .read_binding
                .clone()
                .filter(|binding| {
                    binding.work_id == root.work_id && binding.claim_id == root.claim_id
                })
                .ok_or_else(|| {
                    ApiError::conflict(
                        "state unknown: retained run association does not match the entry",
                    )
                })?;
            let pending_publication = inner
                .engram_work_naming_history
                .iter()
                .find(|history| history.store == root.store && history.work_id == root.work_id)
                .filter(|history| {
                    history.retirements.iter().any(|notice| {
                        notice.selection == *root && notice.binding == binding && !notice.published
                    })
                })
                .and_then(|history| history.transition.clone());
            if !inner.engram_work_source_roots.contains(root)
                && (pending_publication.is_none()
                    || inner.engram_work_source_roots.iter().any(|current| {
                        current.store == root.store && current.work_id == root.work_id
                    }))
            {
                return Err(ApiError::conflict(
                    "the exact retained selection was replaced; entry retained",
                ));
            }
            (binding, journal.clone(), pending_publication)
        };
        let mut selection_read = EngramSelectionRead::NotRead;
        if let Some(owner) = pending_publication {
            // This is the old publication obligation, not a new lifecycle
            // read or removal. Retrying its exact image cannot mint a notice.
            self.publish_engram_authority_image_until(&root.store, &owner, deadline)?;
        } else {
            let owner = match release_audit {
                Some(audit) => {
                    self.prepare_engram_release_authority_until(root, &binding, audit, deadline)?
                }
                None => self.prepare_engram_authority_until(&root.store, &binding, deadline)?,
            };
            {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if !inner.engram_work_source_roots.contains(root)
                    || engram_root_journal(
                        &inner.engram_named_root_journal,
                        &root.store,
                        &root.claim_id,
                    ) != Some(&journal_snapshot)
                {
                    return Err(ApiError::conflict(
                        "selection or journal changed while the existing authority owner was prepared",
                    ));
                }
            }
            selection_read = self.recover_engram_authority_batch_until(
                &root.store,
                &owner,
                deadline,
                false,
                Some((root, route)),
            )?;
            self.publish_engram_authority_image_until(&root.store, &owner, deadline)?;
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let retired = inner
            .engram_work_naming_history
            .iter()
            .filter(|history| history.store == root.store && history.work_id == root.work_id)
            .flat_map(|history| &history.retirements)
            .any(|notice| {
                notice.selection == *root && notice.binding == binding && notice.published
            })
            && !inner
                .engram_work_source_roots
                .iter()
                .any(|current| current.store == root.store && current.work_id == root.work_id);
        // Recheck the retained selection and route after publication. A mark
        // must not change who can perform this pass or what it retires.
        if let EngramSelectionRead::Confirmed {
            claim_fence: Some(fence),
        } = selection_read
            && inner.engram_work_source_roots.contains(root)
            && engram_root_journal(
                &inner.engram_named_root_journal,
                &root.store,
                &root.claim_id,
            ) == Some(&journal_snapshot)
            && engram_root_reclamation_route_current(&inner, root, route)
        {
            supersede_older_run_bindings(&mut inner, &root.store, &binding, fence);
        }
        Ok((retired, selection_read))
    }

    pub(crate) fn clear_obsolete_own_engram_root_until(
        &self,
        session_id: &str,
        root: &EngramWorkSourceRoot,
        deadline: std::time::Instant,
    ) -> Result<EngramSourceRootResponse, ApiError> {
        let (retired, selection_read) = self.recover_one_engram_root_traced_until(root,
            &EngramRootReclamationRoute::OwnClear(session_id.to_owned()), deadline, None)
            .map_err(|mut error| {
                if error.status == StatusCode::CONFLICT
                    && error.message == ENGRAM_AUTHORITY_IMAGE_SUPERSEDED_ERROR
                {
                    error.message = format!(
                        "retained_name_release_unconfirmed: {}; completion alone does not confirm this local clear. Refresh authority in the original store and read the current named-root status before another release; no producer mutation was authorized",
                        error.message);
                }
                error
            })?;
        if !retired {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let reason = engram_retained_root_reason(&inner, root, &selection_read);
            return Err(ApiError::conflict(format!(
                "The retained name was not cleared. {reason}"
            )));
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        if let Some(completed) =
            engram_completed_own_root_clear_locked(&inner, &root.store, session_id, &root.work_id)
        {
            return Ok(completed);
        }
        Ok(EngramSourceRootResponse {
            work_ref: root.short_ref.clone(),
            work_id: root.work_id.clone(),
            root: None,
            source_basis: None,
            unmeasured: None,
            generation: 0,
            sealed: None,
            evaluation_notice: None,
            notice: format!(
                "`{}`: obsolete retained name retired with canonical authority; no producer event was created.",
                root.short_ref
            ),
        })
    }
}
