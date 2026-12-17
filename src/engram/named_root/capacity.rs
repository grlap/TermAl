// Owns the capacity rules that keep the global named-root table from filling
// with roots nobody can use: a root whose claim Engram shows closed
// (released or completed; or, while no session holds its binding, lapsed long
// enough) is retired on that canonical proof; a legacy root without a
// canonical association, or one whose claim Engram no longer counts as its
// run's, is disposed of
// automatically by a recorded rule; a naming session releases its own root
// even mid-turn; and a release under writer contention waits a bounded time
// or answers definitively that nothing was applied.
// Does not own the status view or the operator release itself
// (release.rs), the automatic pass and its canonical
// proof rule (reclamation.rs), or the canonical authority
// (authority.rs).
// New module.

use crate::api::{api_json_rejection, run_blocking_api};
use crate::engram::host_adapter::engram_session_reader_view_locked;
use crate::engram::host_adapter::{ENGRAM_MIN_CALL_TIMEOUT, EngramAuthorityStoreKey};
use crate::engram::named_root::authority::engram_same_recovery_run;
use crate::engram::named_root::binding::{
    EngramNamedRootReadResponse, EngramRootRetirement, engram_root_journal,
};
use crate::engram::named_root::reclamation::{
    ENGRAM_ROOT_RECLAMATION_BUDGET, ENGRAM_ROOT_RECLAMATION_COOLDOWN, EngramRootReclamationFlight,
    engram_root_reclamation_emit,
};
use crate::engram::named_root::release::{
    ENGRAM_NAMED_ROOT_RELEASE_PERSIST_BUDGET, EngramNamedRootReleaseAudit,
    EngramNamedRootReleaseRequest, EngramNamedRootReleaseResponse, EngramNamedRootReleaseRoute,
    engram_named_root_association, engram_named_root_audit_owned_by_session,
    engram_named_root_claim_holder, engram_named_root_lifecycle_text,
    engram_named_root_own_session_authorized, engram_named_root_record_release_locked,
    engram_named_root_release_line, engram_named_root_release_record,
    engram_named_root_release_text, engram_named_root_session_held_claim,
};
use crate::engram::named_root::retained_runs::EngramNamedRootReadRefusal;
use crate::engram::source::EngramWorkSourceRoot;
use crate::output::encoding::Json;
use crate::state::{AppState, StateInner};
use crate::wire::ApiError;
use crate::work_visualizer::{run_work_read_command, validate_work_read_target, work_host_reader};
use anyhow::Result;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path as FsPath;
use std::time::Duration;
use uuid::Uuid;

/// How long a lapsed claim keeps its root while its naming session is
/// present: workers routinely let a claim lapse and recover it.
pub(crate) const ENGRAM_ROOT_CLAIM_LAPSE_GRACE: Duration = Duration::from_secs(2 * 60 * 60);

/// How long a release waits for a running reclamation pass to finish before
/// answering that nothing was applied.
pub(crate) const ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT: Duration =
    Duration::from_secs(ENGRAM_NAMED_ROOT_DISPOSITION_BUDGET.as_secs() + 10);

/// The authority budget a release spends under the single reclamation flight.
pub(crate) const ENGRAM_NAMED_ROOT_RELEASE_AUTHORITY_BUDGET: Duration =
    Duration::from_secs(ENGRAM_ROOT_RECLAMATION_BUDGET.as_secs() + 10);

/// Engram's refusal of a named-root read whose claim is no longer its run's
/// claim: a newer claim replaced it, so the root's claim is closed.
pub(crate) const ENGRAM_NAMED_ROOT_CLAIM_NOT_CURRENT: &str = "the claim does not belong to the run";

/// The typed reason newer Engram builds give that same refusal.
const ENGRAM_NAMED_ROOT_CLAIM_NOT_CURRENT_REASON: &str = "claim_not_current_for_run";

/// The audit route of a release the reclamation pass makes on its own rule.
const ENGRAM_NAMED_ROOT_AUTOMATIC_ROUTE: &str = "automatic";

/// The audit route of a naming session's release of its own root.
pub(crate) const ENGRAM_NAMED_ROOT_OWN_ROUTE: &str = "own";

/// Why `proof` shows `root`'s claim closed, if it does: released or
/// completed; or, only while no session holds a binding for the root's claim
/// (`claim_held` false), lapsed beyond the grace (or at all once its naming
/// session is gone). A later fence is not closure: a holder that recovers its
/// own lapsed claim gets a new fence under the same claim, and a same-
/// generation re-name keeps the root's recorded fence (it is recorded, not
/// matched). An active claim that has not lapsed is live and keeps its root.
pub(crate) fn engram_root_claim_retirement_reason(
    root: &EngramWorkSourceRoot,
    proof: &EngramNamedRootReadResponse,
    now: chrono::DateTime<chrono::Utc>,
    naming_session_present: bool,
    claim_held: bool,
) -> Option<&'static str> {
    // As for run facts, a read older than the local naming proves nothing.
    let generation = proof
        .latest_event
        .as_ref()
        .and_then(|event| u64::try_from(event.generation).ok())?;
    if generation < root.generation {
        return None;
    }
    let claim = proof.claim.as_ref()?;
    match claim.state.as_str() {
        "released" => return Some("its claim was released"),
        "completed" => return Some("its claim was completed"),
        _ => {}
    }
    // A held binding's claim may lapse and be recovered by its holder at any
    // time; only an unheld claim's lapse retires its root.
    if claim_held || claim.state != "active" {
        return None;
    }
    let expires = chrono::DateTime::parse_from_rfc3339(claim.expires_at.as_deref()?)
        .ok()?
        .with_timezone(&chrono::Utc);
    if expires >= now {
        return None;
    }
    if !naming_session_present {
        return Some("its claim lapsed and its naming session is gone");
    }
    let lapsed = (now - expires).to_std().unwrap_or_default();
    (lapsed > ENGRAM_ROOT_CLAIM_LAPSE_GRACE).then_some("its claim lapsed more than two hours ago")
}

/// Retires the claim journal of `root`, which a capacity rule just removed,
/// so compaction can drop that history once nothing else references it: as
/// the canonical pass does when Engram shows a binding definitively ended.
/// A closed claim's journal retires as unbound; one Engram refused as no
/// longer its run's claim retires as displaced by that run's newer claim.
/// Left alone while another retained root names the same claim, or while the
/// journal needs reconciliation (a pending naming event, an unsettled read).
pub(crate) fn engram_named_root_retire_claim_journal_locked(
    inner: &mut StateInner,
    root: &EngramWorkSourceRoot,
    retirement: EngramRootRetirement,
) {
    if inner
        .engram_work_source_roots
        .iter()
        .any(|other| other.store == root.store && other.claim_id == root.claim_id)
    {
        return;
    }
    if let Some(index) = inner.engram_named_root_journal.iter().position(|journal| {
        journal.store == root.store
            && journal.claim_id == root.claim_id
            && !journal.obsolete
            && !journal.requires_reconciliation()
    }) {
        inner.engram_named_root_journal[index].retire(retirement);
    }
}

/// Whether a refused named-root read says the root's claim is no longer its
/// run's claim: by its typed reason, or by the message older builds send.
pub(crate) fn engram_named_root_read_refusal_closes_claim(message: &str) -> bool {
    message.contains(ENGRAM_NAMED_ROOT_CLAIM_NOT_CURRENT_REASON)
        || message.contains(ENGRAM_NAMED_ROOT_CLAIM_NOT_CURRENT)
}

/// Whether `session_id` is still a session of this host, or one kept aside
/// at restore that may load again.
pub(crate) fn engram_named_root_session_present(inner: &StateInner, session_id: &str) -> bool {
    inner.find_session_index(session_id).is_some()
        || inner.quarantined_persisted_session_ids.contains(session_id)
}

/// Whether no automatic disposition may touch `root` now, whatever its path
/// or item: a session holds a binding for its claim, its naming session was
/// kept aside at restore, its naming event is pending, or a naming call for
/// that store and work may still compare against the current selection.
fn engram_named_root_disposition_blocked(inner: &StateInner, root: &EngramWorkSourceRoot) -> bool {
    // Naming retains the old selection through the remote bind and local
    // installation, regardless of what made the old root eligible for release.
    if inner
        .engram_naming_in_flight
        .contains_key(&(root.store.clone(), root.work_id.clone()))
    {
        return true;
    }
    // A naming session kept aside at restore may load again, and its binding
    // and activity cannot be read meanwhile: the operator route refuses it
    // for the same reason.
    engram_named_root_claim_holder(inner, root).is_some()
        || inner
            .quarantined_persisted_session_ids
            .contains(&root.named_by_session)
        || engram_root_journal(
            &inner.engram_named_root_journal,
            &root.store,
            &root.claim_id,
        )
        .is_some_and(|journal| journal.pending.is_some())
}

/// Why a retained root may be disposed of automatically, if it may: a
/// legacy root (no canonical run association) whose path is gone, whose item
/// is completed or cancelled, or whose naming session is gone with no
/// session holding its claim; or any root whose claim Engram refused as no
/// longer its run's. Never a root a session holds a binding for, nor one with
/// a pending naming event or a naming call in flight for its work.
pub(crate) fn engram_named_root_automatic_disposition(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
    path_exists: bool,
    item_lifecycle: Option<&str>,
    claim_refused: bool,
) -> Option<&'static str> {
    if engram_named_root_disposition_blocked(inner, root) {
        return None;
    }
    if claim_refused {
        return Some(match engram_named_root_run_retired(inner, root) {
            Some(
                EngramNamedRootReadRefusal::RunUnknown | EngramNamedRootReadRefusal::OtherProject,
            ) => "Engram definitively refused its run's canonical read",
            _ => "Engram no longer counts its claim as its run's claim",
        });
    }
    if engram_named_root_association(inner, root).is_some() {
        return None;
    }
    if !path_exists {
        return Some("its root path no longer exists");
    }
    match item_lifecycle {
        Some("completed") => return Some("its item is completed"),
        Some("cancelled") => return Some("its item is cancelled"),
        _ => {}
    }
    (!engram_named_root_session_present(inner, &root.named_by_session))
        .then_some("its naming session is gone and no session holds its claim")
}

/// The status view's account of what the disposition pass does with `root`,
/// which has no canonical run association. Lock-only.
pub(crate) fn engram_named_root_disposition_text(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
    now: std::time::Instant,
) -> String {
    if engram_named_root_disposition_blocked(inner, root) {
        return "skipped: no retained canonical run association; kept while a session holds its \
                claim, its naming session is kept aside at restore, or a naming operation is active"
            .to_owned();
    }
    if let Some((_, until)) = inner
        .engram_root_reclamation
        .disposition_cooldowns
        .iter()
        .find(|(cooling, until)| cooling == root && now < *until)
    {
        return format!(
            "disposition: kept for now (no rule applied, or its tracker read was deferred); \
             examined again in {} s",
            until.saturating_duration_since(now).as_secs()
        );
    }
    "disposition: no retained canonical run association; the automatic pass releases it when its \
     path no longer exists, its item is completed or cancelled, or its naming session is gone"
        .to_owned()
}

/// How long the disposition pass leaves a root it examined and kept.
const ENGRAM_NAMED_ROOT_DISPOSITION_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// How long a reclamation pass may hold the single flight before its
/// disposition stops, counted from the pass's start (its canonical reads
/// included): less than a release waits for that flight, so a release that
/// arrives during a pass still applies.
const ENGRAM_NAMED_ROOT_DISPOSITION_BUDGET: Duration = Duration::from_secs(
    ENGRAM_ROOT_RECLAMATION_BUDGET.as_secs() + ENGRAM_MIN_CALL_TIMEOUT.as_secs() + 10,
);

/// The time left in the pass's budget that a tracker read needs to start:
/// the bound on one Work read, so admission leaves a full operation window.
const ENGRAM_NAMED_ROOT_DISPOSITION_READ_RESERVE: Duration = ENGRAM_MIN_CALL_TIMEOUT;

/// How many item tracker reads one disposition pass may make.
const ENGRAM_NAMED_ROOT_DISPOSITION_READ_LIMIT: usize = 8;

/// A release record the writer has not acknowledged although its selection
/// is gone, which some route other than the canonical one reserves a slot
/// for: the disposition pass confirms it again.
fn engram_named_root_release_pending(
    inner: &StateInner,
    record: &EngramNamedRootReleaseAudit,
) -> bool {
    !record.acknowledged
        && record.route != EngramNamedRootReleaseRoute::Canonical.label()
        && !inner.engram_work_source_roots.contains(&record.selection)
}

/// Whether a disposition pass has work now: a pending release to confirm, or
/// a legacy or claim-refused root it has not examined lately. Test oracle for
/// the snapshot scheduler; production disposition still revalidates its work.
#[cfg(test)]
pub(crate) fn engram_named_root_disposition_due_locked(
    inner: &StateInner,
    now: std::time::Instant,
) -> bool {
    let schedule = &inner.engram_root_reclamation;
    inner
        .engram_named_root_release_audit
        .iter()
        .any(|record| engram_named_root_release_pending(inner, record))
        || inner.engram_work_source_roots.iter().any(|root| {
            (engram_named_root_association(inner, root).is_none()
                || engram_named_root_claim_refused(inner, root))
                && !engram_named_root_disposition_blocked(inner, root)
                && !schedule
                    .disposition_cooldowns
                    .iter()
                    .any(|(cooling, until)| cooling == root && *until > now)
        })
}

// Test-only: replaces the item tracker read, so a test decides the answer
// without a process.
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_ENGRAM_NAMED_ROOT_ITEM_LIFECYCLE: std::cell::RefCell<
        Option<Box<dyn Fn(&EngramWorkSourceRoot) -> Option<String>>>,
    > = const { std::cell::RefCell::new(None) };
}

/// Whether a canonical read of `root`'s claim was refused as no longer its
/// run's claim since the last restart.
pub(crate) fn engram_named_root_claim_refused(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
) -> bool {
    inner
        .engram_root_reclamation
        .refused_claims
        .iter()
        .any(|(store, claim_id)| *store == root.store && *claim_id == root.claim_id)
        // A retired run is never read again; its durable record keeps the
        // refusal across a restart (retained_runs.rs).
        || engram_named_root_run_retired(inner, root).is_some()
}

/// The definitive refusal that retired `root`'s own run, through the run its
/// journal reads, when that run was retired.
pub(crate) fn engram_named_root_run_retired(
    inner: &StateInner,
    root: &EngramWorkSourceRoot,
) -> Option<EngramNamedRootReadRefusal> {
    let binding = engram_root_journal(
        &inner.engram_named_root_journal,
        &root.store,
        &root.claim_id,
    )?
    .read_binding
    .as_ref()?;
    inner
        .engram_work_naming_history
        .iter()
        .filter(|history| history.store == root.store && history.work_id == binding.work_id)
        .flat_map(|history| &history.retired_runs)
        .find(|retired| engram_same_recovery_run(&retired.binding, binding))
        .map(|retired| retired.refusal)
}

/// Records that a canonical read of `claim_id` in `store` was refused as no
/// longer its run's claim, for the disposition pass.
pub(crate) fn engram_named_root_record_refused_claim_locked(
    inner: &mut StateInner,
    store: &EngramAuthorityStoreKey,
    claim_id: &str,
) {
    let refused = &mut inner.engram_root_reclamation.refused_claims;
    if !refused
        .iter()
        .any(|(known, claim)| known == store && claim == claim_id)
    {
        refused.push((store.clone(), claim_id.to_owned()));
    }
}

/// A naming session's release of its own root. The caller is the session the
/// route names; the MCP bridge always names its own serving session.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EngramNamedRootOwnReleaseRequest {
    pub(crate) work: String,
    pub(crate) generation: u64,
    pub(crate) reason: String,
}

/// Every required field of a release body that is missing or of the wrong
/// type, in body order, so one answer names them all.
pub(crate) fn engram_named_root_release_missing_fields(body: &Value) -> Vec<&'static str> {
    const TEXT: [&str; 6] = [
        "projectId",
        "databasePath",
        "workId",
        "claimId",
        "root",
        "reason",
    ];
    let mut missing = Vec::new();
    for field in [
        "projectId",
        "databasePath",
        "workId",
        "claimId",
        "generation",
        "root",
        "reason",
    ] {
        let value = body.get(field);
        let valid = if TEXT.contains(&field) {
            value.is_some_and(Value::is_string)
        } else {
            value.is_some_and(Value::is_u64)
        };
        if !valid {
            missing.push(field);
        }
    }
    missing
}

impl AppState {
    /// Takes the single reclamation flight for one release, waiting a bounded
    /// time for a running pass to finish; a pass that outlasts the wait means
    /// nothing was applied.
    pub(crate) fn acquire_engram_named_root_release_flight(
        &self,
    ) -> Result<EngramRootReclamationFlight, ApiError> {
        let clock = self.engram_budget_clock();
        let deadline = clock.now() + ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT;
        // The same bound in wall time, so a clock nobody advances still ends.
        let wall_deadline = std::time::Instant::now() + ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT;
        let id = format!("named-root-release-{}", Uuid::new_v4());
        loop {
            {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if inner.engram_root_reclamation.flight.is_none() {
                    inner.engram_root_reclamation.flight = Some(id.clone());
                    return Ok(EngramRootReclamationFlight {
                        state: self.clone(),
                        id,
                    });
                }
            }
            if clock.now() >= deadline || std::time::Instant::now() >= wall_deadline {
                return Err(ApiError::conflict(
                    "a named-root reclamation pass or another release is still running; nothing \
                     was applied. Retry the same request shortly",
                ));
            }
            #[cfg(test)]
            self.test_engram_authority_ack_boundary("named_root_release_waiting_for_flight");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Releases `session_id`'s own retained root of `request.work` at
    /// `request.generation`, even while that session is in a turn.
    pub(crate) fn release_own_engram_named_root(
        &self,
        session_id: &str,
        request: EngramNamedRootOwnReleaseRequest,
    ) -> Result<EngramNamedRootReleaseResponse, ApiError> {
        let work = request.work.trim();
        let full = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner.find_session_index(session_id).is_none() {
                return Err(ApiError::not_found("session not found"));
            }
            let caller_store = engram_session_reader_view_locked(&inner, session_id)
                .and_then(|view| view.store)
                .cloned();
            let names = |root: &EngramWorkSourceRoot| {
                (root.work_id == work || root.short_ref == work)
                    && root.generation == request.generation
            };
            let matches_caller_store = |root: &EngramWorkSourceRoot| {
                caller_store
                    .as_ref()
                    .is_none_or(|store| *store == root.store)
            };
            // The caller's own retained root first (its naming session, or
            // for a canonically associated root a post-handoff holder that
            // adopted this claim's generation); then any match, so a wrong
            // caller learns whose it is; then an earlier own-release audit
            // authenticated for this session; then an already-published
            // canonical retirement for this caller when no unacknowledged
            // release audit exists.
            let selection = inner
                .engram_work_source_roots
                .iter()
                .find(|root| names(root) && root.named_by_session == session_id)
                .or_else(|| {
                    inner.engram_work_source_roots.iter().find(|root| {
                        names(root)
                            && engram_named_root_own_session_authorized(&inner, session_id, root)
                    })
                })
                .or_else(|| {
                    inner
                        .engram_work_source_roots
                        .iter()
                        .find(|root| names(root))
                })
                .cloned()
                .or_else(|| {
                    inner
                        .engram_named_root_release_audit
                        .iter()
                        .rev()
                        .find(|record| {
                            names(&record.selection)
                                && matches_caller_store(&record.selection)
                                && engram_named_root_audit_owned_by_session(record, session_id)
                        })
                        .map(|record| record.selection.clone())
                });
            let selection = match selection {
                Some(selection) => selection,
                None => {
                    if !inner.engram_named_root_release_audit.iter().any(|record| {
                        names(&record.selection)
                            && matches_caller_store(&record.selection)
                            && !record.acknowledged
                    }) && let Some(notice) = inner
                        .engram_work_naming_history
                        .iter()
                        .flat_map(|history| &history.retirements)
                        .rev()
                        .find(|notice| {
                            notice.published
                                && names(&notice.selection)
                                && matches_caller_store(&notice.selection)
                                && (notice.selection.named_by_session == session_id
                                    || engram_named_root_session_held_claim(
                                        &inner,
                                        session_id,
                                        &notice.selection,
                                    ))
                        })
                    {
                        let trimmed_reason = request.reason.trim();
                        if trimmed_reason.is_empty() {
                            return Err(ApiError::bad_request(
                                "a named-root release needs a reason, which its audit records",
                            ));
                        }
                        engram_named_root_release_text("reason", trimmed_reason)?;
                        return Ok(EngramNamedRootReleaseResponse {
                            released: true,
                            route: EngramNamedRootReleaseRoute::Canonical.label().to_owned(),
                            resolution: "current_state",
                            notice: format!(
                                "Named source root {} ({}) generation {} was already retired \
                                 (run {}); its slot is free.",
                                notice.selection.short_ref,
                                notice.selection.work_id,
                                notice.selection.generation,
                                notice.read.run.state
                            ),
                        });
                    }
                    return Err(ApiError::conflict(format!(
                        "no retained named root of {work} at generation {}. Nothing was released",
                        request.generation
                    )));
                }
            };
            if !engram_named_root_own_session_authorized(&inner, session_id, &selection)
                && !inner.engram_named_root_release_audit.iter().any(|record| {
                    record.selection == selection
                        && engram_named_root_audit_owned_by_session(record, session_id)
                })
            {
                return Err(ApiError::conflict(format!(
                    "only its naming session may release a root as its own; this root's naming \
                     session is {}. Nothing was released",
                    selection.named_by_session
                )));
            }
            EngramNamedRootReleaseRequest {
                project_id: selection.store.project_id.clone(),
                database_path: selection.store.database_path.to_string_lossy().into_owned(),
                work_id: selection.work_id.clone(),
                claim_id: selection.claim_id.clone(),
                generation: selection.generation,
                root: selection.root.clone(),
                reason: request.reason.clone(),
                requested_by: Some(session_id.to_owned()),
            }
        };
        self.release_engram_named_root_as(Some(session_id), Some(session_id), full)
    }

    /// The tracker lifecycle of `root`'s item (open, completed, cancelled),
    /// read off the lock through the Work host reader of the project whose
    /// established store is `root`'s; `None` whenever it cannot be read, so
    /// the root is kept.
    pub(crate) fn read_engram_named_root_item_lifecycle(
        &self,
        root: &EngramWorkSourceRoot,
    ) -> Option<String> {
        #[cfg(test)]
        if let Some(lifecycle) = TEST_ENGRAM_NAMED_ROOT_ITEM_LIFECYCLE
            .with(|hook| hook.borrow().as_ref().map(|read| read(root)))
        {
            return lifecycle;
        }
        let target = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.projects.iter().find_map(|project| {
                work_host_reader(&inner, project)
                    .ok()
                    .filter(|target| target.store == root.store)
            })?
        };
        validate_work_read_target(&target).ok()?;
        let value = run_work_read_command(
            &target.connection,
            &["show".to_owned(), root.work_id.clone(), "--json".to_owned()],
            &self.engram_host_launch_workdir(),
        )
        .ok()?;
        value["status"]["work"]["lifecycle"]
            .as_str()
            .map(str::to_owned)
    }

    /// Confirms again the releases the writer has not acknowledged although
    /// their selection is gone, then disposes of the retained roots
    /// `engram_named_root_automatic_disposition` allows, each with its own
    /// audit record. Bounded in time and in tracker reads; a root it examines
    /// and keeps is left alone for a cooldown. `item_lifecycle` answers an
    /// item's tracker lifecycle when it can. `flight_started` is when the
    /// flight's pass began, which the budget runs from.
    pub(crate) fn run_engram_named_root_disposition_pass(
        &self,
        flight_started: std::time::Instant,
        item_lifecycle: &dyn Fn(&EngramWorkSourceRoot) -> Option<String>,
    ) {
        let clock = self.engram_budget_clock();
        let deadline = flight_started + ENGRAM_NAMED_ROOT_DISPOSITION_BUDGET;
        let pending = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .engram_named_root_release_audit
                .iter()
                .filter(|record| engram_named_root_release_pending(&inner, record))
                .cloned()
                .collect::<Vec<_>>()
        };
        for record in pending {
            if clock.now() >= deadline {
                return;
            }
            self.acknowledge_engram_named_root_release(&record, deadline);
        }
        let now = clock.now();
        let candidates = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .engram_work_source_roots
                .iter()
                .filter(|root| {
                    !inner
                        .engram_root_reclamation
                        .disposition_cooldowns
                        .iter()
                        .any(|(cooling, until)| cooling == *root && *until > now)
                })
                // Blocked roots go before any path check or tracker read.
                .filter(|root| !engram_named_root_disposition_blocked(&inner, root))
                .filter_map(|root| {
                    let refused = engram_named_root_claim_refused(&inner, root);
                    let legacy = engram_named_root_association(&inner, root).is_none();
                    (refused || legacy).then(|| {
                        let present =
                            engram_named_root_session_present(&inner, &root.named_by_session);
                        (root.clone(), refused, present)
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut reads = 0;
        for (root, claim_refused, naming_present) in candidates {
            if clock.now() >= deadline {
                return;
            }
            // Off the lock: the path check, and the tracker read only when
            // nothing cheaper decides.
            let path_exists = FsPath::new(&root.root).exists();
            let needs_read = !claim_refused && path_exists && naming_present;
            let read_skipped = needs_read
                && (reads >= ENGRAM_NAMED_ROOT_DISPOSITION_READ_LIMIT
                    || clock.now() + ENGRAM_NAMED_ROOT_DISPOSITION_READ_RESERVE > deadline);
            let lifecycle = if needs_read && !read_skipped {
                reads += 1;
                item_lifecycle(&root)
            } else {
                None
            };
            let audit = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some(index) = inner
                    .engram_work_source_roots
                    .iter()
                    .position(|current| *current == root)
                else {
                    continue;
                };
                let Some(reason) = engram_named_root_automatic_disposition(
                    &inner,
                    &root,
                    path_exists,
                    lifecycle.as_deref(),
                    claim_refused,
                ) else {
                    // A root the read limit skipped comes back soon, so later
                    // passes reach every root; one examined in full waits longer.
                    let until = clock.now()
                        + if read_skipped {
                            ENGRAM_ROOT_RECLAMATION_COOLDOWN
                        } else {
                            ENGRAM_NAMED_ROOT_DISPOSITION_COOLDOWN
                        };
                    let cooldowns = &mut inner.engram_root_reclamation.disposition_cooldowns;
                    cooldowns.retain(|(cooling, until)| *cooling != root && *until > now);
                    cooldowns.push((root.clone(), until));
                    continue;
                };
                let lifecycle_text = engram_named_root_lifecycle_text(&inner, &root);
                // Removed in memory; the unacknowledged record reserves its
                // slot until the writer commits both.
                inner.engram_work_source_roots.remove(index);
                let mut record = engram_named_root_release_record(
                    &root,
                    EngramNamedRootReleaseRoute::Operator,
                    reason,
                    Some("termal"),
                    &lifecycle_text,
                );
                record.route = ENGRAM_NAMED_ROOT_AUTOMATIC_ROUTE.to_owned();
                engram_named_root_record_release_locked(&mut inner, record.clone());
                inner
                    .engram_root_reclamation
                    .refused_claims
                    .retain(|(store, claim)| !(*store == root.store && *claim == root.claim_id));
                if claim_refused {
                    engram_named_root_retire_claim_journal_locked(
                        &mut inner,
                        &root,
                        EngramRootRetirement::Displaced,
                    );
                }
                let committed = self.commit_engram_root_locked(&mut inner);
                drop(inner);
                if let Err(error) = committed {
                    // The record stays pending; a later pass confirms it.
                    engram_root_reclamation_emit(
                        self,
                        &format!(
                            "engram> named-root automatic release of {} generation {} not \
                             committed yet: {error}",
                            root.short_ref, root.generation
                        ),
                    );
                    continue;
                }
                record
            };
            self.acknowledge_engram_named_root_release(&audit, deadline);
        }
    }

    /// Confirms the release `audit` with the writer, by `deadline` at the
    /// latest, and acknowledges it, freeing its reserved slot. A failure is
    /// logged and the record stays pending for a later pass.
    fn acknowledge_engram_named_root_release(
        &self,
        audit: &EngramNamedRootReleaseAudit,
        deadline: std::time::Instant,
    ) {
        let deadline = deadline
            .min(self.engram_budget_clock().now() + ENGRAM_NAMED_ROOT_RELEASE_PERSIST_BUDGET);
        if let Err(error) = self.confirm_engram_named_root_release_until(audit, deadline) {
            engram_root_reclamation_emit(
                self,
                &format!(
                    "engram> named-root release of {} generation {} still unconfirmed; its slot \
                     stays reserved: {}",
                    audit.selection.short_ref, audit.selection.generation, error.message
                ),
            );
            return;
        }
        let committed = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(record) = inner
                .engram_named_root_release_audit
                .iter_mut()
                .find(|record| record.id == audit.id)
            {
                record.acknowledged = true;
            }
            self.commit_engram_root_locked(&mut inner)
        };
        if let Err(error) = committed {
            engram_root_reclamation_emit(
                self,
                &format!("engram> named-root release acknowledgement not committed: {error}"),
            );
        }
        engram_root_reclamation_emit(self, &engram_named_root_release_line(audit));
    }
}

pub(crate) async fn release_own_engram_named_root_route(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    request: Result<Json<EngramNamedRootOwnReleaseRequest>, JsonRejection>,
) -> Result<Json<EngramNamedRootReleaseResponse>, ApiError> {
    let Json(request) = request
        .map_err(|rejection| api_json_rejection("own named-root release request", rejection))?;
    let response =
        run_blocking_api(move || state.release_own_engram_named_root(&session_id, request)).await?;
    Ok(Json(response))
}
