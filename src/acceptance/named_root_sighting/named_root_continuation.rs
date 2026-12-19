// Host-owned one-shot continuation when a newly named source root needs a
// later turn: one that opens in it after a naming given during a turn, or one
// that follows the closing sighting settlement an acceptance evaluation waits
// for. Reuses the session's existing Orchestrator pending-prompt queue without
// starting an evaluator outside `termal_evaluate_acceptance` or bypassing
// any Stop, pause, FIFO, claim, root or sighting check.

use super::acceptance_named_root_turn_pending_locked;
use crate::acceptance::evaluation::AcceptanceEvaluationTask;
use crate::engram::host_adapter::EngramHeldClaim;
use crate::engram::host_adapter::{
    EngramAuthorityStoreKey, EngramBindingTarget, EngramConnectionConfig, EngramControlWorkBinding,
    EngramTransportError, engram_project_for_session_locked,
};
use crate::engram::named_root::engram_authority_work_unresolved_reason;
use crate::engram::named_root::{
    EngramNamedRootState, engram_root_capture_explained_locked, engram_same_recovery_run,
};
use crate::engram::source::{
    AcceptanceEvaluationSourceRoot, EngramPendingNamingSelection, EngramWorkSourceRoot,
    engram_named_root_selection_applicable_locked, engram_source_root_display,
    engram_work_source_root_for_claim,
};
use crate::engram::unadmitted::ordinary_runtime_observation_enabled;
use crate::messages::{clear_active_turn_file_change_tracking, push_message_on_record};
use crate::prompt_queue::QueuedTurnOwner;
use crate::prompt_queue::{
    DeliveryReceipts, PromotedPromptReceiptOwner, PromptDeliveryOutcome,
    QUEUE_REMOVAL_UNSENT_REASON, apply_prompt_delivery_outcome, handing_off_head,
    queue_receipted_orchestrator_prompt_on_record, settle_removed_handing_off_head,
};
use crate::prompt_queue::{QueuedPromptDurabilityHold, queued_prompt_held_for_durability};
use crate::prompt_queue::{
    dispatch_queue_position, ordinary_queue_entry_is_runnable, ordinary_queue_position,
    session_resource_reset_in_progress,
};
use crate::session::{
    QueuedPromptRecord, QueuedPromptSource, record_has_archived_codex_thread, sync_queue_metadata,
};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::turn::{QueuedDrainOwner, QueuedResumeIntent, ordinary_queue_dispatch_is_held};
use crate::turns::stamp_now;
use crate::wire::{ApiError, Author, Message, PendingPrompt, SessionStatus};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramNamedRootContinuationKind {
    /// Queued by a naming given during a turn that did not open in the root,
    /// or by an evaluation request of that turn
    /// (`named_root_turn_pending`), whichever comes first.
    OpenNamedRoot,
    /// Queued at most once per `(store, claim_id, generation)` when an
    /// eligible turn has already opened in the named root, its closing report
    /// can supply the measured sighting, and Engram has no sighting yet.
    SettleSighting,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramNamedRootSettledKey {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) claim_id: String,
    pub(crate) generation: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramNamedRootContinuation {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) work_id: String,
    pub(crate) work_ref: String,
    pub(crate) claim_id: String,
    pub(crate) claim_fence: i64,
    pub(crate) generation: u64,
    pub(crate) root: String,
    pub(crate) origin_turn_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wait_for_turn_ref: Option<String>,
    pub(crate) kind: EngramNamedRootContinuationKind,
}

impl EngramNamedRootContinuation {
    pub(crate) fn settled_key(&self) -> EngramNamedRootSettledKey {
        EngramNamedRootSettledKey {
            store: self.store.clone(),
            claim_id: self.claim_id.clone(),
            generation: self.generation,
        }
    }

    fn sighting_settled(&self, inner: &StateInner) -> bool {
        self.kind == EngramNamedRootContinuationKind::SettleSighting
            && inner.sessions.iter().any(|record| {
                record
                    .engram
                    .settled_named_root_continuations
                    .iter()
                    .any(|key| {
                        key.store == self.store
                            && key.claim_id == self.claim_id
                            && key.generation == self.generation
                    })
            })
    }

    fn root_matches(&self, inner: &StateInner) -> bool {
        engram_work_source_root_for_claim(
            &inner.engram_work_source_roots,
            &self.store,
            &self.work_id,
            &self.claim_id,
        )
        .is_some_and(|entry| {
            entry.generation == self.generation
                && entry.root == self.root
                && entry.claim_fence == self.claim_fence
        })
    }

    fn matches_binding(&self, binding: &EngramControlWorkBinding) -> bool {
        binding_matches_continuation(binding, &self.work_id, &self.claim_id, self.claim_fence)
    }

    fn read_focused_binding(
        &self,
        target: &EngramBindingTarget,
    ) -> Result<Option<EngramControlWorkBinding>, EngramTransportError> {
        let held = target
            .adapter
            .read_held_claims(&target.connection, target.settings.call_timeout())?;
        if held
            .items
            .iter()
            .any(|claim| claim.focused && claim.claim_id != self.claim_id)
        {
            return Ok(None);
        }
        Ok(held
            .items
            .into_iter()
            .find(|claim| {
                claim.focused
                    && claim.work_id == self.work_id
                    && claim.claim_id == self.claim_id
                    && claim.claim_fence == self.claim_fence
            })
            .and_then(|claim| claim.control_binding)
            .filter(|binding| self.matches_binding(binding)))
    }

    fn same_request_key(&self, other: &Self) -> bool {
        let same_scope = self.store == other.store
            && self.work_id == other.work_id
            && self.claim_id == other.claim_id
            && self.claim_fence == other.claim_fence
            && self.generation == other.generation
            && self.root == other.root
            && self.kind == other.kind;
        match self.kind {
            EngramNamedRootContinuationKind::OpenNamedRoot => {
                same_scope && self.origin_turn_ref == other.origin_turn_ref
            }
            // SettleSighting is strictly one-shot per (store, claim, generation)
            // across turns, so an intervening FIFO turn in the same root cannot
            // append a second pending SettleSighting continuation.
            EngramNamedRootContinuationKind::SettleSighting => same_scope,
        }
    }
}

pub(crate) fn prune_obsolete_settled_named_root_continuations_locked(
    settled: &mut Vec<EngramNamedRootSettledKey>,
    active_roots: &[EngramWorkSourceRoot],
) {
    settled.retain(|key| {
        active_roots.iter().any(|entry| {
            entry.store == key.store
                && entry.claim_id == key.claim_id
                && entry.generation == key.generation
        })
    });
}

/// Records a consumed `SettleSighting` fence for an active named root while
/// retiring keys whose root identity is no longer active. Because TermAl caps
/// live named roots at `ENGRAM_WORK_SOURCE_ROOT_LIMIT`, every current claim/root
/// retains its one-shot fence without evicting live entries.
pub(crate) fn record_settled_named_root_continuation(
    settled: &mut Vec<EngramNamedRootSettledKey>,
    active_roots: &[EngramWorkSourceRoot],
    key: EngramNamedRootSettledKey,
) {
    prune_obsolete_settled_named_root_continuations_locked(settled, active_roots);
    if !settled.contains(&key) {
        settled.push(key);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamedRootContinuationDropOutcome {
    Dropped { owner_invalidated: bool },
    NotFound,
    PersistFailed,
}

/// Why a queued named-root continuation leaves the queue without running.
/// Each cause has its own transcript notice.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NamedRootContinuationDropCause<'a> {
    /// What it was queued for no longer holds for the session.
    Stale,
    /// The live focused claim or the opening could not be verified.
    Unverified(&'a str),
    /// The next opening would discard the staged name it waits for.
    StagedNameDiscarded,
    /// Its hand-off record could not be confirmed saved; it was not sent.
    HandOffUnsaved(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramNamedRootContinuationQueueOutcome {
    NotEligible,
    Queued { paused: bool },
    AlreadyQueued { paused: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NamedRootContinuationDispatchCheck {
    Ready(EngramControlWorkBinding),
    WaitingForObservation,
    DropStale,
    DropUnverified(String),
    DropStagedNameDiscarded,
}

fn named_root_continuation_expired() -> ApiError {
    ApiError::conflict(
        "The named-root continuation expired before delivery because its focused work binding or source root changed.",
    )
}

pub(crate) fn check_named_root_continuation_handoff_locked(
    inner: &StateInner,
    record: &SessionRecord,
    continuation: &EngramNamedRootContinuation,
    prepared_binding: Option<&EngramControlWorkBinding>,
    connection: &EngramConnectionConfig,
    live_binding: &EngramControlWorkBinding,
) -> Result<(), ApiError> {
    if prepared_binding == Some(live_binding)
        && record.engram.active_cached_work_binding() == Some(live_binding)
        && continuation.root_matches(inner)
        && !engram_named_root_continuation_authority_unresolved_locked(inner, continuation)
        && AppState::engram_source_root_target_locked(inner, &record.session.id)
            .ok()
            .flatten()
            .is_some_and(|target| {
                target.connection == *connection
                    && target.settings.authority_store_key.as_ref() == Some(&continuation.store)
            })
    {
        Ok(())
    } else {
        Err(named_root_continuation_expired())
    }
}

pub(crate) fn engram_turn_observation_delivery_pending(
    record: &SessionRecord,
    turn_ref: &str,
) -> bool {
    if record
        .engram
        .unadmitted_active_turn
        .as_ref()
        .is_some_and(|trace| trace.host_turn_ref == turn_ref)
    {
        return true;
    }
    if record
        .engram
        .unadmitted_closing_jobs
        .iter()
        .any(|job| job.trace.host_turn_ref == turn_ref && job.terminal_failure.is_none())
    {
        return true;
    }
    record
        .engram
        .unadmitted_reports
        .iter()
        .any(|report| report.host_turn_ref == turn_ref && !report.is_settled())
}

pub(crate) fn engram_named_root_continuation_waiting(
    record: &SessionRecord,
    continuation: &EngramNamedRootContinuation,
) -> bool {
    continuation
        .wait_for_turn_ref
        .as_deref()
        .is_some_and(|turn_ref| engram_turn_observation_delivery_pending(record, turn_ref))
}

pub(crate) fn engram_has_settled_named_root_continuation_wait(
    record: &SessionRecord,
    turn_ref: &str,
) -> bool {
    !engram_turn_observation_delivery_pending(record, turn_ref)
        && record
            .engram
            .named_root_continuations
            .values()
            .any(|continuation| continuation.wait_for_turn_ref.as_deref() == Some(turn_ref))
}

pub(crate) fn engram_has_ready_named_root_continuation_for_boot(record: &SessionRecord) -> bool {
    !record.orchestrator_auto_dispatch_blocked
        && record
            .queued_prompts
            .iter()
            .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
            .find(|queued| !queued.source.is_mailbox())
            .and_then(|entry| {
                record
                    .engram
                    .named_root_continuations
                    .get(&entry.pending_prompt.id)
            })
            .is_some_and(|continuation| {
                !engram_named_root_continuation_waiting(record, continuation)
            })
}

fn binding_matches_continuation(
    binding: &EngramControlWorkBinding,
    work_id: &str,
    claim_id: &str,
    claim_fence: i64,
) -> bool {
    binding.work_id == work_id && binding.claim_id == claim_id && binding.claim_fence == claim_fence
}

fn pending_selection_matches_continuation(
    selection: &EngramPendingNamingSelection,
    store: &EngramAuthorityStoreKey,
    work_id: &str,
    claim_id: &str,
    claim_fence: i64,
    root: &str,
    generation: u64,
) -> bool {
    selection.store == *store
        && binding_matches_continuation(&selection.binding, work_id, claim_id, claim_fence)
        && matches!(
            &selection.root,
            EngramNamedRootState::Bound {
                workspace_id,
                generation: selected_generation,
                ..
            } if workspace_id == root && *selected_generation == generation as i64
        )
}

fn session_is_delegation_child_locked(inner: &StateInner, session_id: &str) -> bool {
    inner
        .delegations
        .iter()
        .any(|delegation| delegation.child_session_id == session_id)
}

pub(crate) fn engram_named_root_continuation_matches_local_locked(
    inner: &StateInner,
    session_id: &str,
    continuation: &EngramNamedRootContinuation,
) -> bool {
    let Some(index) = inner.find_visible_session_index(session_id) else {
        return false;
    };
    let record = &inner.sessions[index];
    if !record.is_local_session()
        || session_is_delegation_child_locked(inner, session_id)
        || record.runtime_stop_in_progress
        || record.engram.observation_delete_requested
        || session_resource_reset_in_progress(inner, record)
        || record_has_archived_codex_thread(record)
    {
        return false;
    }
    let store_matches = engram_project_for_session_locked(inner, session_id)
        .and_then(|project| project.engram.as_ref())
        .is_some_and(|settings| {
            settings.is_base_enabled()
                && settings.authority_store_key.as_ref() == Some(&continuation.store)
        });
    if !store_matches {
        return false;
    }
    if !continuation.root_matches(inner) || continuation.sighting_settled(inner) {
        return false;
    }
    let matches_binding = record.engram.work_binding.as_ref().is_some_and(|binding| {
        binding_matches_continuation(
            binding,
            &continuation.work_id,
            &continuation.claim_id,
            continuation.claim_fence,
        )
    });
    let matches_pending =
        record
            .engram
            .pending_naming_selection
            .as_ref()
            .is_some_and(|selection| {
                pending_selection_matches_continuation(
                    selection,
                    &continuation.store,
                    &continuation.work_id,
                    &continuation.claim_id,
                    continuation.claim_fence,
                    &continuation.root,
                    continuation.generation,
                )
            });
    if record.engram.pending_naming_selection.is_some() && !matches_pending {
        return false;
    }
    if record.engram.work_binding.is_some() && !matches_binding && !matches_pending {
        return false;
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NamedRootContinuationAuthorityState {
    Settled,
    NamingInFlight,
    Unresolved(String),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EngramNamingInFlightEntry {
    pub(crate) count: usize,
    pub(crate) wake_sessions: BTreeSet<String>,
    /// The new names a call still in flight has installed, each by the
    /// generation its root carries, with the number of such calls. A name's
    /// publication is not complete before the call that installed it
    /// returns. A later name of the same claim has another generation and
    /// is not among them.
    pub(crate) staged_names: BTreeMap<u64, usize>,
}

pub(crate) struct EngramNamingWorkInFlightGuard {
    state: AppState,
    key: (EngramAuthorityStoreKey, String),
    session_id: String,
    /// The names this call staged. They leave the entry with this call,
    /// also while another call for the same work is still in flight.
    staged: std::sync::Mutex<BTreeSet<u64>>,
}

impl EngramNamingWorkInFlightGuard {
    pub(crate) fn enter(
        state: &AppState,
        store: &EngramAuthorityStoreKey,
        work_id: &str,
        session_id: &str,
    ) -> Self {
        let key = (store.clone(), work_id.to_owned());
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            inner
                .engram_naming_in_flight
                .entry(key.clone())
                .or_default()
                .count += 1;
        }
        Self {
            state: state.clone(),
            key,
            session_id: session_id.to_owned(),
            staged: std::sync::Mutex::new(BTreeSet::new()),
        }
    }

    /// This call installed the new name whose root carries `generation` and
    /// has yet to publish it.
    pub(crate) fn mark_staged_name_locked(&self, inner: &mut StateInner, generation: u64) {
        let mut staged = match self.staged.lock() {
            Ok(staged) => staged,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(entry) = inner.engram_naming_in_flight.get_mut(&self.key) else {
            return;
        };
        if staged.insert(generation) {
            *entry.staged_names.entry(generation).or_default() += 1;
        }
    }

    pub(crate) fn mark_wake_session_locked(&self, inner: &mut StateInner) {
        if let Some(entry) = inner.engram_naming_in_flight.get_mut(&self.key) {
            entry.wake_sessions.insert(self.session_id.clone());
        }
    }
}

impl Drop for EngramNamingWorkInFlightGuard {
    fn drop(&mut self) {
        let wake_sessions = {
            let mut inner = match self.state.inner.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let staged = match self.staged.get_mut() {
                Ok(staged) => std::mem::take(staged),
                Err(poisoned) => std::mem::take(poisoned.into_inner()),
            };
            if let Some(entry) = inner.engram_naming_in_flight.get_mut(&self.key) {
                for name in staged {
                    if let Some(calls) = entry.staged_names.get_mut(&name) {
                        *calls = calls.saturating_sub(1);
                        if *calls == 0 {
                            entry.staged_names.remove(&name);
                        }
                    }
                }
            }
            let settled_wakes = match inner.engram_naming_in_flight.get_mut(&self.key) {
                Some(entry) if entry.count > 1 => {
                    entry.count -= 1;
                    None
                }
                Some(_) => inner
                    .engram_naming_in_flight
                    .remove(&self.key)
                    .map(|entry| entry.wake_sessions),
                None => Some(BTreeSet::new()),
            };
            let Some(pending_wakes) = settled_wakes else {
                return;
            };
            if !inner.boot_queue_predecessors_ready {
                inner.engram_post_naming_boot_wakes.extend(pending_wakes);
                Vec::new()
            } else {
                let mut ready_wakes = BTreeSet::new();
                for session_id in pending_wakes {
                    if inner.boot_queue_predecessors_ready_for_session(&session_id) {
                        ready_wakes.insert(session_id);
                    } else {
                        inner.engram_post_naming_boot_wakes.insert(session_id);
                    }
                }
                inner
                    .sessions
                    .iter()
                    .filter(|record| {
                        inner.boot_queue_predecessors_ready_for_session(&record.session.id)
                            && !ordinary_queue_dispatch_is_held(&inner, record, false)
                            && !record.queued_prompts.is_empty()
                            && (ready_wakes.contains(&record.session.id)
                                || ordinary_queue_position(record)
                                    .and_then(|pos| record.queued_prompts.get(pos))
                                    .and_then(|head| {
                                        record
                                            .engram
                                            .named_root_continuations
                                            .get(&head.pending_prompt.id)
                                    })
                                    .is_some_and(|cont| {
                                        cont.store == self.key.0
                                            && cont.work_id == self.key.1
                                            && !engram_named_root_continuation_waiting(record, cont)
                                    }))
                    })
                    .map(|record| record.session.id.clone())
                    .collect::<Vec<_>>()
            }
        };
        for session in wake_sessions {
            let state = self.state.clone();
            let session_for_wake = session.clone();
            if let Err(error) = self.state.capture_lifetime.spawn_observer(
                "termal-named-root-post-naming-wake",
                move || {
                    state.dispatch_after_named_predecessor_settlement(&session_for_wake);
                },
            ) {
                eprintln!(
                    "engram> named-root post-naming queue wake failed for `{session}`: {error}"
                );
            }
        }
    }
}

pub(crate) fn mark_named_root_in_flight_wake_locked(
    inner: &mut StateInner,
    store: &EngramAuthorityStoreKey,
    work_id: &str,
    session_id: &str,
) -> bool {
    if let Some(entry) = inner
        .engram_naming_in_flight
        .get_mut(&(store.clone(), work_id.to_owned()))
    {
        entry.wake_sessions.insert(session_id.to_owned());
        true
    } else {
        false
    }
}

pub(crate) fn engram_named_root_continuation_authority_state_locked(
    inner: &StateInner,
    continuation: &EngramNamedRootContinuation,
) -> NamedRootContinuationAuthorityState {
    let in_flight = inner
        .engram_naming_in_flight
        .contains_key(&(continuation.store.clone(), continuation.work_id.clone()));
    if in_flight {
        return NamedRootContinuationAuthorityState::NamingInFlight;
    }
    match engram_authority_work_unresolved_reason(inner, &continuation.store, &continuation.work_id)
    {
        None => NamedRootContinuationAuthorityState::Settled,
        Some(reason) => NamedRootContinuationAuthorityState::Unresolved(format!(
            "named-root authority is unresolved ({reason:?})"
        )),
    }
}

pub(crate) fn engram_named_root_continuation_authority_unresolved_locked(
    inner: &StateInner,
    continuation: &EngramNamedRootContinuation,
) -> bool {
    !matches!(
        engram_named_root_continuation_authority_state_locked(inner, continuation),
        NamedRootContinuationAuthorityState::Settled
    )
}

/// Whether the session's next opening runs under a matching staged
/// selection's binding and root: an applied one is already installed, an
/// unapplied one must still be applicable.
fn named_root_continuation_selection_opens_locked(
    inner: &StateInner,
    index: usize,
    selection: &EngramPendingNamingSelection,
) -> bool {
    if selection.applied_in_generation.is_some() {
        return inner.sessions[index].engram.work_binding.as_ref() == Some(&selection.binding);
    }
    engram_named_root_selection_applicable_locked(inner, index, selection)
}

fn opening_binding_can_use_held_revision(
    opening: &EngramControlWorkBinding,
    held: &EngramControlWorkBinding,
) -> bool {
    opening.claim_fence == held.claim_fence
        && opening.work_revision <= held.work_revision
        && engram_same_recovery_run(opening, held)
}

/// Prepares the cached or staged selection before the opening is frozen.
/// Only the same run and fence can advance to the held work revision.
pub(crate) fn ensure_named_root_continuation_opening_binding_locked(
    inner: &mut StateInner,
    index: usize,
    continuation: &EngramNamedRootContinuation,
    validated_binding: &EngramControlWorkBinding,
) -> bool {
    if engram_named_root_continuation_authority_unresolved_locked(inner, continuation) {
        return false;
    }
    let session_id = inner.sessions[index].session.id.clone();
    let Some(entry) = engram_work_source_root_for_claim(
        &inner.engram_work_source_roots,
        &continuation.store,
        &continuation.work_id,
        &continuation.claim_id,
    )
    .filter(|entry| {
        entry.generation == continuation.generation
            && entry.root == continuation.root
            && entry.claim_fence == continuation.claim_fence
    })
    .cloned() else {
        return false;
    };
    if !binding_matches_continuation(
        validated_binding,
        &continuation.work_id,
        &continuation.claim_id,
        continuation.claim_fence,
    ) {
        return false;
    }
    if let Some(selection) = inner.sessions[index]
        .engram
        .pending_naming_selection
        .as_ref()
    {
        // The opening installs a staged selection only while it still
        // applies, and discards it otherwise: the turn would then open under
        // the binding the naming replaced while its prompt says the named
        // root is in effect.
        if !pending_selection_matches_continuation(
            selection,
            &continuation.store,
            &continuation.work_id,
            &continuation.claim_id,
            continuation.claim_fence,
            &continuation.root,
            continuation.generation,
        ) || !named_root_continuation_selection_opens_locked(inner, index, selection)
            || !opening_binding_can_use_held_revision(&selection.binding, validated_binding)
        {
            return false;
        }
        let already_applied = selection.applied_in_generation.is_some();
        let engram = &mut inner.sessions[index].engram;
        engram
            .pending_naming_selection
            .as_mut()
            .expect("checked staged selection")
            .binding = validated_binding.clone();
        if already_applied {
            engram.set_confirmed_work_binding(validated_binding.clone());
        }
        return true;
    }
    let previous_binding = inner.sessions[index].engram.work_binding.clone();
    let previous_root = inner.sessions[index].engram.named_root.clone();
    let previous_unheld = inner.sessions[index].engram.unheld_work_binding.clone();
    if previous_binding
        .as_ref()
        .is_some_and(|binding| !opening_binding_can_use_held_revision(binding, validated_binding))
    {
        return false;
    }
    inner.sessions[index]
        .engram
        .set_confirmed_work_binding(validated_binding.clone());
    if previous_binding.is_none() {
        inner.sessions[index].engram.named_root = Some(EngramNamedRootState::Bound {
            workspace_id: entry.root,
            generation: entry.generation as i64,
            named_at: entry.named_at,
        });
    }
    if engram_root_capture_explained_locked(inner, &session_id).is_err() {
        inner.sessions[index].engram.work_binding = previous_binding;
        inner.sessions[index].engram.named_root = previous_root;
        inner.sessions[index].engram.unheld_work_binding = previous_unheld;
        return false;
    }
    true
}

pub(crate) fn prune_invalid_named_root_continuations_for_work_locked(
    record: &mut SessionRecord,
    store: &EngramAuthorityStoreKey,
    work_id: &str,
    claim_id: &str,
    kept: Option<&EngramWorkSourceRoot>,
) -> bool {
    let settled_before = record.engram.settled_named_root_continuations.len();
    record
        .engram
        .settled_named_root_continuations
        .retain(|key| {
            !(key.store == *store
                && key.claim_id == claim_id
                && !kept.is_some_and(|entry| entry.generation == key.generation))
        });
    let pruned_settled = record.engram.settled_named_root_continuations.len() != settled_before;
    let invalid_ids: HashSet<String> = record
        .engram
        .named_root_continuations
        .iter()
        .filter(|(_, continuation)| {
            continuation.store == *store
                && continuation.work_id == work_id
                && continuation.claim_id == claim_id
                && !kept.is_some_and(|entry| {
                    entry.generation == continuation.generation
                        && entry.root == continuation.root
                        && entry.claim_fence == continuation.claim_fence
                })
        })
        .map(|(prompt_id, _)| prompt_id.clone())
        .collect();
    if invalid_ids.is_empty() {
        return pruned_settled;
    }
    let preserved_head = handing_off_head(record).map(|(prompt_id, _)| prompt_id);
    let before = record.queued_prompts.len();
    record.queued_prompts.retain(|queued| {
        !invalid_ids.contains(&queued.pending_prompt.id)
            || preserved_head.as_deref() == Some(queued.pending_prompt.id.as_str())
    });
    for prompt_id in &invalid_ids {
        if preserved_head.as_deref() != Some(prompt_id.as_str()) {
            record.engram.named_root_continuations.remove(prompt_id);
        }
    }
    if record.queued_prompts.len() != before {
        record.sync_removed_queue(
            invalid_ids
                .into_iter()
                .filter(|id| Some(id) != preserved_head.as_ref()),
        );
        return true;
    }
    pruned_settled
}

fn build_named_root_continuation_prompt(continuation: &EngramNamedRootContinuation) -> String {
    let display_root = engram_source_root_display(&continuation.root);
    match continuation.kind {
        // Queued by the naming itself or by an evaluation request of the
        // naming turn, whichever came first, so the one text serves both. It
        // states the binding the host installed for this turn and promises
        // no measurement: runtime observation may be off by now, and the
        // turn's own source-basis line says where it is measured.
        EngramNamedRootContinuationKind::OpenNamedRoot => format!(
            "[TermAl] Host-owned continuation for `{}` (named source root generation {}): \
             this turn opened under the named root {display_root}, so the named root is in \
             effect. A turn's own source-basis line says where its work is measured. \
             Continue the work for `{}`. If an acceptance evaluation was waiting for this \
             turn, retry `termal_evaluate_acceptance` for `{}` now, while you still hold the \
             focused claim.",
            continuation.work_ref,
            continuation.generation,
            continuation.work_ref,
            continuation.work_ref
        ),
        EngramNamedRootContinuationKind::SettleSighting => format!(
            "[TermAl] Host-owned continuation for `{}` (named source root generation {}): \
             the prior turn in {display_root} has settled its observation. Retry \
             `termal_evaluate_acceptance` for `{}` now if you still hold the focused claim \
             and are ready to evaluate.",
            continuation.work_ref, continuation.generation, continuation.work_ref
        ),
    }
}

/// Retires a queued named-root continuation whose save check failed. Nothing
/// promotes a prompt that is not known saved, and a host-owned continuation
/// has no sender to cancel or retry it, so it would hold every later prompt
/// of the session behind it. The transcript says why the host starts no turn.
pub(crate) fn retire_unsaved_named_root_continuation_on_record(
    record: &mut SessionRecord,
    prompt_id: &str,
    reason: &str,
    message_id: String,
) -> bool {
    let Some(continuation) = record.engram.named_root_continuations.remove(prompt_id) else {
        return false;
    };
    record
        .queued_prompts
        .retain(|queued| queued.pending_prompt.id != prompt_id);
    record.queued_prompt_durability_holds.remove(prompt_id);
    record.discard_prompt_receipt(prompt_id);
    record.sync_queue_layout();
    push_message_on_record(
        record,
        Message::Text {
            attachments: Vec::new(),
            id: message_id,
            timestamp: stamp_now(),
            author: Author::System,
            text: format!(
                "Named-root continuation for `{}` (generation {}) was dropped without running \
                 because TermAl could not confirm it was saved: {reason}. The host starts no \
                 turn for it: the session's next prompt opens its next turn.",
                continuation.work_ref, continuation.generation
            ),
            expanded_text: None,
            source: None,
        },
    );
    true
}

/// The queue state an association reset replaced when it retired a session's
/// named-root continuations, kept so a reset whose commit failed puts it back.
pub(crate) struct RetiredNamedRootContinuationQueue {
    queued_prompts: VecDeque<QueuedPromptRecord>,
    durability_holds: BTreeMap<String, QueuedPromptDurabilityHold>,
    deliveries: DeliveryReceipts,
    attempts: rpds::RedBlackTreeMapSync<u64, crate::prompt_queue::LivePromptAttempt>,
    views: crate::prompt_queue::PromptDeliveryViews,
    waits: crate::prompt_queue::wait_delivery::WaitIndex,
}

impl RetiredNamedRootContinuationQueue {
    /// Puts the queue back as it was. The caller restores the session's
    /// Engram state, which holds the continuations' metadata, first.
    pub(crate) fn restore(self, record: &mut SessionRecord) {
        record.queued_prompts = self.queued_prompts;
        record.queued_prompt_durability_holds = self.durability_holds;
        record.prompt_deliveries = self.deliveries;
        record.live_prompt_attempts = self.attempts;
        record.session.prompt_deliveries = self.views;
        record.wait_prompt_ids = self.waits;
        sync_queue_metadata(record);
    }
}

/// Takes every queued named-root continuation out of a session's queue as
/// its Engram association ends. The reset drops the metadata that makes such
/// a prompt a continuation, and what stayed queued would run as an ordinary
/// prompt saying that a root of the ended association is in effect. Returns
/// the replaced queue state for a rollback and one line naming every retired
/// continuation for the session's next prompt, or nothing when none was
/// queued. It is one line so that the retirements cannot push each other out
/// of the few lines kept for that prompt.
pub(crate) fn retire_named_root_continuations_for_association_reset(
    record: &mut SessionRecord,
) -> Option<(RetiredNamedRootContinuationQueue, String)> {
    let retired = record
        .queued_prompts
        .iter()
        .filter_map(|queued| {
            let prompt_id = &queued.pending_prompt.id;
            record
                .engram
                .named_root_continuations
                .get(prompt_id)
                .map(|continuation| (prompt_id.clone(), continuation.clone()))
        })
        .collect::<Vec<_>>();
    if retired.is_empty() {
        return None;
    }
    let previous = RetiredNamedRootContinuationQueue {
        queued_prompts: record.queued_prompts.clone(),
        durability_holds: record.queued_prompt_durability_holds.clone(),
        deliveries: record.prompt_deliveries.clone(),
        attempts: record.live_prompt_attempts.clone(),
        views: record.session.prompt_deliveries.clone(),
        waits: record.wait_prompt_ids.clone(),
    };
    let several = retired.len() > 1;
    let mut named = Vec::with_capacity(retired.len());
    let mut removed = Vec::with_capacity(retired.len());
    for (prompt_id, continuation) in retired {
        let removed_head = handing_off_head(record).filter(|(head, _)| *head == prompt_id);
        record
            .queued_prompts
            .retain(|queued| queued.pending_prompt.id != prompt_id);
        record.queued_prompt_durability_holds.remove(&prompt_id);
        record.engram.named_root_continuations.remove(&prompt_id);
        // The one-shot marker stays while a receipt does, so a head settled
        // here as unsent keeps no entry to queue again; it is pruned with
        // the receipt.
        settle_removed_handing_off_head(record, removed_head, QUEUE_REMOVAL_UNSENT_REASON);
        // Two kinds of continuation may wait for one work and generation.
        let name = format!(
            "`{}` (generation {})",
            continuation.work_ref, continuation.generation
        );
        removed.push(prompt_id);
        if !named.contains(&name) {
            named.push(name);
        }
    }
    record.sync_removed_queue(removed);
    let (subject, verb, object) = if !several {
        ("continuation", "was", "it")
    } else {
        ("continuations", "were", "them")
    };
    let line = format!(
        "Named-root {subject} for {} {verb} dropped without running because the session's \
         Engram association ended. The host starts no turn for {object}.",
        named.join(", ")
    );
    Some((previous, line))
}

pub(crate) fn engram_named_root_continuation_notice_suffix(
    outcome: EngramNamedRootContinuationQueueOutcome,
    kind: EngramNamedRootContinuationKind,
) -> &'static str {
    match (outcome, kind) {
        (EngramNamedRootContinuationQueueOutcome::NotEligible, _) => "",
        (
            EngramNamedRootContinuationQueueOutcome::Queued { paused: false },
            EngramNamedRootContinuationKind::OpenNamedRoot,
        ) => {
            " TermAl queued a one-shot host continuation for your next turn so it can open in the \
             named root; end this turn without asking the user for a manual prompt, then retry \
             acceptance evaluation when that turn opens."
        }
        (
            EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: false },
            EngramNamedRootContinuationKind::OpenNamedRoot,
        ) => {
            " A one-shot host continuation for this named root is already queued for your next \
             turn; end this turn without asking the user for a manual prompt, then retry \
             acceptance evaluation when that turn opens."
        }
        (
            EngramNamedRootContinuationQueueOutcome::Queued { paused: true }
            | EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: true },
            EngramNamedRootContinuationKind::OpenNamedRoot,
        ) => {
            " A one-shot host continuation for this named root is queued behind your paused \
             queue; resume the queue when ready to open the next turn in the named root."
        }
        (
            EngramNamedRootContinuationQueueOutcome::Queued { paused: false },
            EngramNamedRootContinuationKind::SettleSighting,
        ) => {
            " This turn is already open in the named root; TermAl queued a one-shot host \
             continuation that will run after this turn closes and settles its source sighting. \
             End this turn without asking the user for a manual prompt, then retry acceptance \
             evaluation in that next turn."
        }
        (
            EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: false },
            EngramNamedRootContinuationKind::SettleSighting,
        ) => {
            " A one-shot host continuation for this turn's sighting settlement is already queued; \
             end this turn without asking the user for a manual prompt, then retry acceptance \
             evaluation in that next turn."
        }
        (
            EngramNamedRootContinuationQueueOutcome::Queued { paused: true }
            | EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: true },
            EngramNamedRootContinuationKind::SettleSighting,
        ) => {
            " A one-shot host continuation for this turn's sighting settlement is queued behind \
             your paused queue; resume the queue when ready."
        }
    }
}

/// What a naming's answer says of the continuation the host queued, so the
/// agent ends its turn and neither asks for a prompt nor waits for a peer.
/// The continuation runs after any prompt queued before it, so the text
/// promises a turn in the named root, not the very next one.
pub(crate) fn engram_named_root_naming_continuation_notice(
    outcome: EngramNamedRootContinuationQueueOutcome,
) -> &'static str {
    match outcome {
        EngramNamedRootContinuationQueueOutcome::NotEligible => "",
        EngramNamedRootContinuationQueueOutcome::Queued { paused: false } => {
            " TermAl queued a one-shot host continuation that opens a turn in the named root, \
             after any prompts already queued for this session, and tells you there that the \
             root is in effect; end this turn without asking the user for a manual prompt and \
             without asking a peer for a wake."
        }
        EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: false } => {
            " A one-shot host continuation that opens a turn in the named root, after any \
             prompts queued before it, is already queued; end this turn without asking the \
             user for a manual prompt and without asking a peer for a wake."
        }
        EngramNamedRootContinuationQueueOutcome::Queued { paused: true }
        | EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused: true } => {
            " A one-shot host continuation that opens a turn in the named root is queued \
             behind your paused queue; resume the queue when ready."
        }
    }
}

impl AppState {
    /// Retire a promoted continuation while the final enqueue still owns its
    /// unsent carrier. With no provider turn there is no closing observation.
    pub(crate) fn retire_unsent_named_root_promotion_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        reason: &str,
    ) -> Result<Option<String>, ApiError> {
        let record = &inner.sessions[index];
        let Some(owner) = PromotedPromptReceiptOwner::capture(record).filter(|owner| {
            record
                .engram
                .non_requeueable_named_root_receipts
                .contains(&owner.prompt_id)
                && record
                    .provider_handoff_observations
                    .prepared
                    .as_ref()
                    .is_some_and(|prepared| {
                        prepared.prompt_id == owner.prompt_id
                            && prepared.turn_generation == owner.active_turn_generation
                    })
        }) else {
            return Ok(None);
        };
        let id = inner.next_message_id();
        inner.invalidate_workspace_watch_roots();
        let record = inner
            .session_mut_by_index(index)
            .expect("checked promotion");
        let session_id = record.session.id.clone();
        let generation = owner.active_turn_generation;
        // Settling the receipt can prune the marker that owns this trace.
        record.discard_unsent_named_root_observation();
        apply_prompt_delivery_outcome(
            record,
            generation,
            PromptDeliveryOutcome::Rejected(reason.to_owned()),
        );
        record.provider_handoff_observations.prepared = None;
        record.rollback_session_role_notice_for_unsent_turn(generation);
        clear_active_turn_file_change_tracking(record);
        record.session.status = SessionStatus::Idle;
        record.session.live_activity = None;
        record.session.preview = reason.to_owned();
        push_message_on_record(
            record,
            Message::Text {
                attachments: Vec::new(),
                id,
                timestamp: stamp_now(),
                author: Author::System,
                text: reason.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        self.commit_session_locked(inner, &session_id)
            .map_err(|error| {
                ApiError::internal(format!(
                    "{reason} Failed to persist the unsent continuation retirement: {error:#}"
                ))
            })?;
        Ok(Some(owner.prompt_id))
    }

    /// Recheck the holder after provider preparation, which can outlast the
    /// queue's admission read. The final enqueue rechecks local authority
    /// under the state lock.
    pub(crate) fn revalidate_named_root_continuation_for_handoff(
        &self,
        session_id: &str,
        continuation: &EngramNamedRootContinuation,
    ) -> Result<(EngramConnectionConfig, EngramControlWorkBinding), ApiError> {
        let target = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            Self::engram_source_root_target_locked(&inner, session_id)
                .map_err(ApiError::conflict)?
                .filter(|target| {
                    target.settings.authority_store_key.as_ref() == Some(&continuation.store)
                })
                .ok_or_else(named_root_continuation_expired)?
        };
        let binding = continuation.read_focused_binding(&target)
            .map_err(|error| ApiError::conflict(format!(
                "TermAl could not verify the named-root continuation's focused claim before delivery: {error}"
            )))?
            .ok_or_else(named_root_continuation_expired)?;
        Ok((target.connection, binding))
    }

    pub(crate) fn queue_named_root_acceptance_continuation(
        &self,
        parent_session_id: &str,
        store: &EngramAuthorityStoreKey,
        task: &AcceptanceEvaluationTask,
        root: &AcceptanceEvaluationSourceRoot,
        kind: EngramNamedRootContinuationKind,
    ) -> EngramNamedRootContinuationQueueOutcome {
        // Require positive focus on the exact held claim so moving Engram focus
        // to an unclaimed item or holding unfocused siblings never queues a
        // continuation for an unfocused claim.
        let Some(current_claim) = task.current_claim.as_ref().filter(|claim| {
            claim.focused && !claim.another_held_focused && claim.claim_id == root.claim_id
        }) else {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        };
        self.queue_named_root_continuation(
            parent_session_id,
            store,
            &task.work_ref,
            current_claim.claim_fence,
            root,
            kind,
            false,
        )
    }

    /// Queues the continuation that opens a turn for a holder that named or
    /// adopted its root during a turn that did not open there. `claim` is
    /// the claim the naming's own held read listed,
    /// `another_held_focused` whether that read listed another focused claim
    /// (the same positive focus an evaluation request needs, so a name given
    /// for an unfocused claim queues nothing), and `generation` the root
    /// generation this naming acknowledged, so a name that replaced it since
    /// queues nothing here.
    pub(crate) fn queue_named_root_opening_continuation(
        &self,
        session_id: &str,
        store: &EngramAuthorityStoreKey,
        claim: &EngramHeldClaim,
        another_held_focused: bool,
        generation: u64,
    ) -> EngramNamedRootContinuationQueueOutcome {
        if !claim.focused || another_held_focused {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        let root = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(root) = engram_work_source_root_for_claim(
                &inner.engram_work_source_roots,
                store,
                &claim.work_id,
                &claim.claim_id,
            )
            .filter(|entry| {
                entry.generation == generation && entry.claim_fence == claim.claim_fence
            })
            .map(AcceptanceEvaluationSourceRoot::from_entry) else {
                return EngramNamedRootContinuationQueueOutcome::NotEligible;
            };
            root
        };
        self.queue_named_root_continuation(
            session_id,
            store,
            &claim.short_ref,
            claim.claim_fence,
            &root,
            EngramNamedRootContinuationKind::OpenNamedRoot,
            true,
        )
    }

    /// Queues the continuation for `root`. `naming` says the naming itself
    /// asks for it, not an evaluation request.
    fn queue_named_root_continuation(
        &self,
        parent_session_id: &str,
        store: &EngramAuthorityStoreKey,
        work_ref: &str,
        claim_fence: i64,
        root: &AcceptanceEvaluationSourceRoot,
        kind: EngramNamedRootContinuationKind,
        naming: bool,
    ) -> EngramNamedRootContinuationQueueOutcome {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_visible_session_index(parent_session_id) else {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        };
        let Some(entry) = engram_work_source_root_for_claim(
            &inner.engram_work_source_roots,
            store,
            &root.work_id,
            &root.claim_id,
        )
        .filter(|entry| {
            entry.generation == root.generation
                && entry.root == root.root
                && entry.claim_fence == claim_fence
        })
        .cloned() else {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        };
        let store_matches = engram_project_for_session_locked(&inner, parent_session_id)
            .and_then(|project| project.engram.as_ref())
            .is_some_and(|settings| {
                settings.is_base_enabled() && settings.authority_store_key.as_ref() == Some(store)
            });
        if !store_matches || session_is_delegation_child_locked(&inner, parent_session_id) {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        let observation_enabled = ordinary_runtime_observation_enabled(&inner, parent_session_id);
        // A naming queues its own continuation only under runtime observation,
        // read under the lock that inserts the prompt: a turn that opened
        // before observation was switched off still carries its trace.
        if naming && !observation_enabled {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        let record = &inner.sessions[index];
        if !record.is_local_session()
            || !matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval
            )
            || record.runtime_stop_in_progress
            || record.engram.observation_delete_requested
            || session_resource_reset_in_progress(&inner, record)
            || record_has_archived_codex_thread(record)
        {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        let Some(origin_turn_ref) = record.engram.observed_turn_ref().map(str::to_owned) else {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        };
        // Decided under the lock that takes the origin turn and inserts the
        // prompt: a turn that opened in the root since the caller looked
        // needs no turn opened for it.
        if kind == EngramNamedRootContinuationKind::OpenNamedRoot
            && !acceptance_named_root_turn_pending_locked(
                &inner,
                parent_session_id,
                store,
                claim_fence,
                root,
            )
        {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        let matches_binding = record.engram.work_binding.as_ref().is_some_and(|binding| {
            binding_matches_continuation(
                binding,
                &entry.work_id,
                &entry.claim_id,
                entry.claim_fence,
            )
        });
        let matches_pending =
            record
                .engram
                .pending_naming_selection
                .as_ref()
                .is_some_and(|selection| {
                    pending_selection_matches_continuation(
                        selection,
                        store,
                        &entry.work_id,
                        &entry.claim_id,
                        entry.claim_fence,
                        &entry.root,
                        entry.generation,
                    )
                });
        let wait_for_turn_ref = match kind {
            EngramNamedRootContinuationKind::OpenNamedRoot => {
                if record.engram.pending_naming_selection.is_some() && !matches_pending {
                    return EngramNamedRootContinuationQueueOutcome::NotEligible;
                }
                if !matches_binding && !matches_pending {
                    return EngramNamedRootContinuationQueueOutcome::NotEligible;
                }
                if matches_binding
                    && record.engram.pending_naming_selection.is_none()
                    && observation_enabled
                {
                    Some(origin_turn_ref.clone())
                } else {
                    None
                }
            }
            EngramNamedRootContinuationKind::SettleSighting => {
                if !observation_enabled
                    || !matches_binding
                    || record.engram.pending_naming_selection.is_some()
                {
                    return EngramNamedRootContinuationQueueOutcome::NotEligible;
                }
                let opened_cleanly =
                    record
                        .engram
                        .unadmitted_active_turn
                        .as_ref()
                        .is_some_and(|trace| {
                            trace.generation == record.active_turn_generation
                                && !trace.source_attribution_uncertain
                                && trace.opening_root.as_ref().is_some_and(|opening| {
                                    opening.store == *store
                                        && binding_matches_continuation(
                                            &opening.binding,
                                            &entry.work_id,
                                            &entry.claim_id,
                                            entry.claim_fence,
                                        )
                                        && opening.source_root.as_ref().is_some_and(|source_root| {
                                            source_root.root == entry.root
                                                && source_root.claim_id == entry.claim_id
                                                && source_root.generation == entry.generation
                                        })
                                })
                        });
                if !opened_cleanly {
                    return EngramNamedRootContinuationQueueOutcome::NotEligible;
                }
                Some(origin_turn_ref.clone())
            }
        };

        let continuation = EngramNamedRootContinuation {
            store: store.clone(),
            work_id: entry.work_id.clone(),
            work_ref: work_ref.to_owned(),
            claim_id: entry.claim_id.clone(),
            claim_fence: entry.claim_fence,
            generation: entry.generation,
            root: entry.root.clone(),
            origin_turn_ref,
            wait_for_turn_ref,
            kind,
        };
        let paused = record.orchestrator_auto_dispatch_blocked;
        let already_queued = record.queued_prompts.iter().any(|queued| {
            record
                .engram
                .named_root_continuations
                .get(&queued.pending_prompt.id)
                .is_some_and(|existing| existing.same_request_key(&continuation))
        });
        if already_queued {
            return EngramNamedRootContinuationQueueOutcome::AlreadyQueued { paused };
        }
        if continuation.sighting_settled(&inner) {
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }

        let prompt_text = build_named_root_continuation_prompt(&continuation);
        let message_id = inner.next_message_id();
        let original = inner.sessions[index].clone();
        {
            let record = inner
                .session_mut_by_index(index)
                .expect("parent session index should be valid");
            queue_receipted_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: message_id.clone(),
                    timestamp: stamp_now(),
                    text: prompt_text,
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
            );
            record
                .engram
                .named_root_continuations
                .insert(message_id.clone(), continuation);
            record
                .engram
                .non_requeueable_named_root_receipts
                .insert(message_id.clone());
        }
        if let Err(error) = self.commit_session_locked(&mut inner, parent_session_id) {
            inner.sessions[index] = original;
            inner.stamp_session_at_index(index);
            eprintln!(
                "acceptance evaluation> failed persisting named-root continuation for `{parent_session_id}`: {error:#}"
            );
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        drop(inner);
        if !self.request_queued_prompt_durability(parent_session_id, &message_id) {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_session_index(parent_session_id) {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("parent session index should be valid");
                let still_unacknowledged = record
                    .queued_prompt_durability_holds
                    .get(&message_id)
                    .is_some_and(|hold| !hold.acknowledged);
                if still_unacknowledged {
                    record
                        .queued_prompts
                        .retain(|queued| queued.pending_prompt.id != message_id);
                    record.engram.named_root_continuations.remove(&message_id);
                    record.queued_prompt_durability_holds.remove(&message_id);
                    record.discard_prompt_receipt(&message_id);
                    record.sync_queue_layout();
                    if let Err(commit_error) =
                        self.commit_session_locked(&mut inner, parent_session_id)
                    {
                        eprintln!(
                            "acceptance evaluation> failed persisting rollback of unacknowledged named-root continuation `{message_id}` in `{parent_session_id}`: {commit_error:#}"
                        );
                    }
                }
            }
            eprintln!(
                "acceptance evaluation> could not request durability acknowledgement for named-root continuation `{message_id}` in `{parent_session_id}`"
            );
            return EngramNamedRootContinuationQueueOutcome::NotEligible;
        }
        EngramNamedRootContinuationQueueOutcome::Queued { paused }
    }

    pub(crate) fn check_named_root_continuation_for_dispatch_off_lock(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> NamedRootContinuationDispatchCheck {
        let (target, continuation) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return NamedRootContinuationDispatchCheck::DropStale;
            };
            let record = &inner.sessions[index];
            let Some(continuation) = record
                .engram
                .named_root_continuations
                .get(prompt_id)
                .cloned()
            else {
                return NamedRootContinuationDispatchCheck::DropStale;
            };
            if !engram_named_root_continuation_matches_local_locked(
                &inner,
                session_id,
                &continuation,
            ) {
                return NamedRootContinuationDispatchCheck::DropStale;
            }
            if !inner.boot_queue_predecessors_ready_for_session(session_id)
                || engram_named_root_continuation_waiting(record, &continuation)
            {
                return NamedRootContinuationDispatchCheck::WaitingForObservation;
            }
            match engram_named_root_continuation_authority_state_locked(&inner, &continuation) {
                NamedRootContinuationAuthorityState::Settled => {}
                NamedRootContinuationAuthorityState::NamingInFlight => {
                    return NamedRootContinuationDispatchCheck::WaitingForObservation;
                }
                NamedRootContinuationAuthorityState::Unresolved(reason) => {
                    return NamedRootContinuationDispatchCheck::DropUnverified(reason);
                }
            }
            let target = match Self::engram_source_root_target_locked(&inner, session_id) {
                Ok(Some(target)) => target,
                Ok(None) => return NamedRootContinuationDispatchCheck::DropStale,
                Err(reason) => {
                    return NamedRootContinuationDispatchCheck::DropUnverified(reason);
                }
            };
            if target.settings.authority_store_key.as_ref() != Some(&continuation.store) {
                return NamedRootContinuationDispatchCheck::DropStale;
            }
            (target, continuation)
        };
        let live_binding = match continuation.read_focused_binding(&target) {
            Ok(Some(binding)) => binding,
            Ok(None) => return NamedRootContinuationDispatchCheck::DropStale,
            Err(error) => {
                return NamedRootContinuationDispatchCheck::DropUnverified(error.to_string());
            }
        };
        // Verify prospective post-reload capture confirmation before returning
        // Ready so an unconfirmed capture drops cleanly with a transcript
        // notice instead of silently parking at the promotion lock.
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_session_index(session_id) {
                match engram_named_root_continuation_authority_state_locked(&inner, &continuation) {
                    NamedRootContinuationAuthorityState::Settled => {}
                    NamedRootContinuationAuthorityState::NamingInFlight => {
                        return NamedRootContinuationDispatchCheck::WaitingForObservation;
                    }
                    NamedRootContinuationAuthorityState::Unresolved(reason) => {
                        return NamedRootContinuationDispatchCheck::DropUnverified(reason);
                    }
                }
                // The held read is scoped to this session. Recheck the queue
                // entry, root, and fence under lock before using its answer.
                if inner.sessions[index]
                    .engram
                    .named_root_continuations
                    .get(prompt_id)
                    != Some(&continuation)
                    || !engram_named_root_continuation_matches_local_locked(
                        &inner,
                        session_id,
                        &continuation,
                    )
                {
                    return NamedRootContinuationDispatchCheck::DropStale;
                }
                // A staged selection the next opening would discard cannot
                // open this turn in the named root: retire the head with a
                // notice instead of parking it at the promotion lock.
                let staged_cannot_open = inner.sessions[index]
                    .engram
                    .pending_naming_selection
                    .as_ref()
                    .is_some_and(|selection| {
                        pending_selection_matches_continuation(
                            selection,
                            &continuation.store,
                            &continuation.work_id,
                            &continuation.claim_id,
                            continuation.claim_fence,
                            &continuation.root,
                            continuation.generation,
                        ) && !named_root_continuation_selection_opens_locked(
                            &inner, index, selection,
                        )
                    });
                if staged_cannot_open {
                    return NamedRootContinuationDispatchCheck::DropStagedNameDiscarded;
                }
                let engram = &inner.sessions[index].engram;
                let opening_binding = engram
                    .pending_naming_selection
                    .as_ref()
                    .map(|selection| &selection.binding)
                    .or(engram.work_binding.as_ref());
                if opening_binding.is_some_and(|opening| {
                    !opening_binding_can_use_held_revision(opening, &live_binding)
                }) {
                    return NamedRootContinuationDispatchCheck::DropUnverified(
                        "named-root opening work binding no longer matches the held binding"
                            .to_owned(),
                    );
                }
                if inner.sessions[index]
                    .engram
                    .pending_naming_selection
                    .is_none()
                    && inner.sessions[index].engram.work_binding.is_none()
                {
                    let prev_binding = inner.sessions[index].engram.work_binding.clone();
                    let prev_root = inner.sessions[index].engram.named_root.clone();
                    let prev_unheld = inner.sessions[index].engram.unheld_work_binding.clone();
                    let explained = ensure_named_root_continuation_opening_binding_locked(
                        &mut inner,
                        index,
                        &continuation,
                        &live_binding,
                    );
                    inner.sessions[index].engram.work_binding = prev_binding;
                    inner.sessions[index].engram.named_root = prev_root;
                    inner.sessions[index].engram.unheld_work_binding = prev_unheld;
                    if !explained {
                        return NamedRootContinuationDispatchCheck::DropUnverified(
                            "named-root opening capture could not be confirmed".to_owned(),
                        );
                    }
                }
            } else {
                return NamedRootContinuationDispatchCheck::DropStale;
            }
        }
        NamedRootContinuationDispatchCheck::Ready(live_binding)
    }

    pub(crate) fn drop_stale_named_root_continuation_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
        automatic_owner: &mut Option<QueuedTurnOwner>,
        bypass_owner: &mut Option<QueuedTurnOwner>,
        activation_owner: &mut Option<QueuedTurnOwner>,
        allow_blocked_dispatch: bool,
        cause: NamedRootContinuationDropCause<'_>,
    ) -> NamedRootContinuationDropOutcome {
        let Some(position) = inner.sessions[index]
            .queued_prompts
            .iter()
            .position(|queued| queued.pending_prompt.id == prompt_id)
        else {
            return NamedRootContinuationDropOutcome::NotFound;
        };
        let original = inner.sessions[index].clone();
        let original_automatic_owner = automatic_owner.clone();
        let original_bypass_owner = bypass_owner.clone();
        let original_activation_owner = activation_owner.clone();
        let continuation = inner.sessions[index]
            .engram
            .named_root_continuations
            .get(prompt_id)
            .cloned();
        // A naming's answer told the agent to end its turn and wait for this
        // continuation, so the transcript says when the host retires it
        // unrun, and why. The stale case names no cause, since several end
        // it, and is written only for an opening continuation of a visible
        // session that is not stopping, deleting its observation, being
        // reset or archived.
        let notice_text = continuation.as_ref().and_then(|cont| match cause {
            NamedRootContinuationDropCause::Unverified(reason) => Some(format!(
                "Named-root continuation for `{}` (generation {}) was dropped without \
                 running because TermAl could not verify the live focused claim or its \
                 opening: {reason}. The host starts no turn for it: the session's next \
                 prompt opens its next turn, and `termal_evaluate_acceptance` can be \
                 retried there when Engram is reachable.",
                cont.work_ref, cont.generation
            )),
            NamedRootContinuationDropCause::StagedNameDiscarded => Some(format!(
                "Named-root continuation for `{}` (generation {}) was dropped without \
                 running because the session's binding or root changed after the naming, \
                 so the next opening cannot install the named root. The host starts no \
                 turn for it: the session's next prompt opens its next turn outside that \
                 root. Name the root again there, with the claim focused, to put it in \
                 effect.",
                cont.work_ref, cont.generation
            )),
            NamedRootContinuationDropCause::HandOffUnsaved(reason) => Some(format!(
                "Named-root continuation for `{}` (generation {}) was dropped without \
                 running because TermAl could not confirm its hand-off record was saved: \
                 {reason}. It was not sent, and the host starts no turn for it: the \
                 session's next prompt opens its next turn.",
                cont.work_ref, cont.generation
            )),
            NamedRootContinuationDropCause::Stale => {
                let record = &inner.sessions[index];
                let quiet = cont.kind != EngramNamedRootContinuationKind::OpenNamedRoot
                    || inner.find_visible_session_index(&record.session.id) != Some(index)
                    || record.runtime_stop_in_progress
                    || record.engram.observation_delete_requested
                    || session_resource_reset_in_progress(inner, record)
                    || record_has_archived_codex_thread(record);
                (!quiet).then(|| {
                    format!(
                        "Named-root continuation for `{}` (generation {}) was dropped \
                         without running because what it was queued for no longer holds \
                         for this session. The host starts no turn for it: the session's \
                         next prompt opens its next turn.",
                        cont.work_ref, cont.generation
                    )
                })
            }
        });
        let notice_message = notice_text.map(|text| Message::Text {
            attachments: Vec::new(),
            id: inner.next_message_id(),
            timestamp: stamp_now(),
            author: Author::System,
            text,
            expanded_text: None,
            source: None,
        });
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let removed_head = (position == 0).then(|| handing_off_head(record)).flatten();
        record.queued_prompts.remove(position);
        record.engram.named_root_continuations.remove(prompt_id);
        settle_removed_handing_off_head(record, removed_head, QUEUE_REMOVAL_UNSENT_REASON);
        record.sync_removed_queue([prompt_id.to_owned()]);
        if let Some(message) = notice_message {
            push_message_on_record(record, message);
        }
        let next_record = &inner.sessions[index];
        let mut owner_invalidated = false;
        let mut advance_owner = |slot: &mut Option<QueuedTurnOwner>,
                                 original_slot: &Option<QueuedTurnOwner>,
                                 permit_paused: bool| {
            if let Some(old) = original_slot
                .as_ref()
                .filter(|old| old.prompt_id == prompt_id)
            {
                if !old.matches(&original)
                    || (!permit_paused && next_record.orchestrator_auto_dispatch_blocked)
                    || next_record.runtime_stop_in_progress
                    || next_record.runtime_stop_generation != old.stop_generation
                    || next_record.auto_dispatch_pause_epoch != old.pause_epoch
                {
                    owner_invalidated = true;
                    return;
                }
                if let Some(next_owner) =
                    QueuedTurnOwner::capture(next_record).and_then(|mut next| {
                        next.required_carriers = old.required_carriers.clone();
                        next.capacity_nonce = old.capacity_nonce.clone();
                        next.matches(next_record).then_some(next)
                    })
                {
                    *slot = Some(next_owner);
                } else {
                    owner_invalidated = true;
                }
            }
        };
        advance_owner(automatic_owner, &original_automatic_owner, false);
        advance_owner(bypass_owner, &original_bypass_owner, allow_blocked_dispatch);
        advance_owner(activation_owner, &original_activation_owner, false);
        let session_id = inner.sessions[index].session.id.clone();
        if let Err(error) = self.commit_session_locked(inner, &session_id) {
            // A continuation whose hand-off record could not be saved leaves
            // the queue even when this retirement cannot be saved either: put
            // back, it would wait at the queue head for a drain nothing
            // brings. The saved row may keep it until the next save.
            if matches!(cause, NamedRootContinuationDropCause::HandOffUnsaved(_)) {
                eprintln!(
                    "acceptance evaluation> failed persisting the retirement of an unsent named-root continuation for `{session_id}`; it stays retired in memory: {error:#}"
                );
                return NamedRootContinuationDropOutcome::Dropped { owner_invalidated };
            }
            inner.sessions[index] = original;
            *automatic_owner = original_automatic_owner;
            *bypass_owner = original_bypass_owner;
            *activation_owner = original_activation_owner;
            inner.stamp_session_at_index(index);
            eprintln!(
                "acceptance evaluation> failed persisting stale named-root continuation drop for `{session_id}`: {error:#}"
            );
            return NamedRootContinuationDropOutcome::PersistFailed;
        }
        NamedRootContinuationDropOutcome::Dropped { owner_invalidated }
    }

    /// Evaluates the locked pre-dispatch gate for a named-root continuation at
    /// the queue head. Holds the head through any in-flight naming boundary
    /// before checking local root match so a rename never exposes its FIFO
    /// successor while naming still owns the transition.
    pub(crate) fn gate_named_root_continuation_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        session_id: &str,
        queued: &QueuedPromptRecord,
        continuation: &EngramNamedRootContinuation,
        ctx: &mut NamedRootContinuationDrainContext<'_>,
    ) -> NamedRootContinuationLockedGate {
        let prompt_id = queued.pending_prompt.id.as_str();
        if mark_named_root_in_flight_wake_locked(
            inner,
            &continuation.store,
            &continuation.work_id,
            session_id,
        ) {
            return NamedRootContinuationLockedGate::Done;
        }
        if !engram_named_root_continuation_matches_local_locked(inner, session_id, continuation) {
            return self.drop_and_decide_named_root_continuation_locked(
                inner,
                index,
                prompt_id,
                ctx,
                NamedRootContinuationDropCause::Stale,
            );
        }
        if !inner.boot_queue_predecessors_ready_for_session(session_id)
            || engram_named_root_continuation_waiting(&inner.sessions[index], continuation)
        {
            return NamedRootContinuationLockedGate::Done;
        }
        match engram_named_root_continuation_authority_state_locked(inner, continuation) {
            NamedRootContinuationAuthorityState::Settled => {}
            NamedRootContinuationAuthorityState::NamingInFlight => {
                mark_named_root_in_flight_wake_locked(
                    inner,
                    &continuation.store,
                    &continuation.work_id,
                    session_id,
                );
                return NamedRootContinuationLockedGate::Done;
            }
            NamedRootContinuationAuthorityState::Unresolved(reason) => {
                return self.drop_and_decide_named_root_continuation_locked(
                    inner,
                    index,
                    prompt_id,
                    ctx,
                    NamedRootContinuationDropCause::Unverified(&reason),
                );
            }
        }
        if queued_prompt_held_for_durability(&inner.sessions[index], queued) {
            return NamedRootContinuationLockedGate::Done;
        }
        if ctx
            .validated_continuation
            .as_ref()
            .map(|(id, _)| id.as_str())
            != Some(prompt_id)
        {
            return NamedRootContinuationLockedGate::CheckOffLock;
        }
        NamedRootContinuationLockedGate::Proceed
    }

    /// Runs the off-lock live claim check for a named-root continuation and
    /// applies the resulting drop or retry under lock, rechecking the
    /// in-flight naming boundary before retiring any stale or unverified head.
    pub(crate) fn resolve_named_root_continuation_off_lock(
        &self,
        session_id: &str,
        prompt_id: &str,
        continuation: &EngramNamedRootContinuation,
        ctx: &mut NamedRootContinuationDrainContext<'_>,
    ) -> NamedRootContinuationOffLockStep {
        match self.check_named_root_continuation_for_dispatch_off_lock(session_id, prompt_id) {
            NamedRootContinuationDispatchCheck::Ready(binding) => {
                *ctx.validated_continuation = Some((prompt_id.to_owned(), binding));
                NamedRootContinuationOffLockStep::Retry
            }
            NamedRootContinuationDispatchCheck::WaitingForObservation => {
                NamedRootContinuationOffLockStep::Done
            }
            NamedRootContinuationDispatchCheck::DropStale => self
                .apply_off_lock_named_root_continuation_drop(
                    session_id,
                    prompt_id,
                    continuation,
                    ctx,
                    NamedRootContinuationDropCause::Stale,
                ),
            NamedRootContinuationDispatchCheck::DropUnverified(reason) => self
                .apply_off_lock_named_root_continuation_drop(
                    session_id,
                    prompt_id,
                    continuation,
                    ctx,
                    NamedRootContinuationDropCause::Unverified(&reason),
                ),
            NamedRootContinuationDispatchCheck::DropStagedNameDiscarded => self
                .apply_off_lock_named_root_continuation_drop(
                    session_id,
                    prompt_id,
                    continuation,
                    ctx,
                    NamedRootContinuationDropCause::StagedNameDiscarded,
                ),
        }
    }

    fn apply_off_lock_named_root_continuation_drop(
        &self,
        session_id: &str,
        prompt_id: &str,
        continuation: &EngramNamedRootContinuation,
        ctx: &mut NamedRootContinuationDrainContext<'_>,
        cause: NamedRootContinuationDropCause<'_>,
    ) -> NamedRootContinuationOffLockStep {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            *ctx.validated_continuation = None;
            return NamedRootContinuationOffLockStep::Retry;
        };
        if mark_named_root_in_flight_wake_locked(
            &mut inner,
            &continuation.store,
            &continuation.work_id,
            session_id,
        ) {
            return NamedRootContinuationOffLockStep::Done;
        }
        if inner.sessions[index]
            .engram
            .named_root_continuations
            .get(prompt_id)
            != Some(continuation)
        {
            *ctx.validated_continuation = None;
            return NamedRootContinuationOffLockStep::Retry;
        }
        match self.drop_and_decide_named_root_continuation_locked(
            &mut inner, index, prompt_id, ctx, cause,
        ) {
            NamedRootContinuationLockedGate::Done => NamedRootContinuationOffLockStep::Done,
            NamedRootContinuationLockedGate::ReenterHumanDrain(next_owner) => {
                NamedRootContinuationOffLockStep::ReenterHumanDrain(next_owner)
            }
            NamedRootContinuationLockedGate::Retry
            | NamedRootContinuationLockedGate::Proceed
            | NamedRootContinuationLockedGate::CheckOffLock => {
                NamedRootContinuationOffLockStep::Retry
            }
        }
    }

    fn drop_and_decide_named_root_continuation_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        prompt_id: &str,
        ctx: &mut NamedRootContinuationDrainContext<'_>,
        cause: NamedRootContinuationDropCause<'_>,
    ) -> NamedRootContinuationLockedGate {
        match self.drop_stale_named_root_continuation_locked(
            inner,
            index,
            prompt_id,
            ctx.automatic_owner,
            ctx.bypass_owner,
            ctx.activation_owner,
            ctx.allow_blocked_dispatch,
            cause,
        ) {
            NamedRootContinuationDropOutcome::PersistFailed
            | NamedRootContinuationDropOutcome::Dropped {
                owner_invalidated: true,
            } => NamedRootContinuationLockedGate::Done,
            NamedRootContinuationDropOutcome::Dropped {
                owner_invalidated: false,
            }
            | NamedRootContinuationDropOutcome::NotFound => {
                if let Some(next_owner) = ctx.reenter_human_owner_if_head(inner, index) {
                    return NamedRootContinuationLockedGate::ReenterHumanDrain(next_owner);
                }
                *ctx.validated_continuation = None;
                NamedRootContinuationLockedGate::Retry
            }
        }
    }
}

pub(crate) struct NamedRootContinuationDrainContext<'a> {
    pub(crate) orphaned_workflow_only: bool,
    pub(crate) resume_intent: Option<QueuedResumeIntent>,
    pub(crate) had_activation_owner: bool,
    pub(crate) had_non_human_owner: bool,
    pub(crate) allow_blocked_dispatch: bool,
    pub(crate) automatic_owner: &'a mut Option<QueuedTurnOwner>,
    pub(crate) bypass_owner: &'a mut Option<QueuedTurnOwner>,
    pub(crate) activation_owner: &'a mut Option<QueuedTurnOwner>,
    pub(crate) validated_continuation: &'a mut Option<(String, EngramControlWorkBinding)>,
}

impl NamedRootContinuationDrainContext<'_> {
    fn reenter_human_owner_if_head(
        &self,
        inner: &StateInner,
        index: usize,
    ) -> Option<Option<QueuedDrainOwner>> {
        if self.orphaned_workflow_only {
            return None;
        }
        let is_human = dispatch_queue_position(inner, index)
            .and_then(|pos| inner.sessions[index].queued_prompts.get(pos))
            .is_some_and(|head| head.source == QueuedPromptSource::Human);
        if !is_human {
            return None;
        }
        match self.resume_intent {
            Some(intent) => self
                .bypass_owner
                .clone()
                .map(|queue| Some(QueuedDrainOwner::Resume { queue, intent })),
            None if self.had_activation_owner => self
                .activation_owner
                .clone()
                .map(|queue| Some(QueuedDrainOwner::Activation(queue))),
            None if !self.had_non_human_owner => Some(None),
            None => None,
        }
    }
}

pub(crate) enum NamedRootContinuationLockedGate {
    Proceed,
    CheckOffLock,
    Done,
    ReenterHumanDrain(Option<QueuedDrainOwner>),
    Retry,
}

pub(crate) enum NamedRootContinuationOffLockStep {
    Done,
    ReenterHumanDrain(Option<QueuedDrainOwner>),
    Retry,
}
