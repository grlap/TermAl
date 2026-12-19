// Session lifecycle: the kill/stop/cancel-queued-prompt entry points on
// `AppState`. Three operations, three levels of destructiveness:
//
//   kill_session                > stop_session                > cancel_queued_prompt
//   (tears runtime + record)      (stops turn, keeps record)    (drops one queued prompt)
//
// `stop_session` has a `_with_options` variant because the user-facing default
// suppresses every automatic continuation after Stop, while narrowly scoped
// internal callers may opt into queue dispatch. Orchestrator cleanup also tags
// the stop as part of an instance's cleanup wave so transition scheduling skips
// the session while cleanup is in flight. Callers outside orchestrator cleanup
// use the default options and go through the plain `stop_session` wrapper. See
// `src/tests/orchestrator.rs::aborted_stop_*` for orchestrator-stop invariants.
//
// Each route branches on the session's runtime: Claude dedicated runtimes are
// killed by terminating the child process; Codex sessions on the shared
// app-server send a `turn/interrupt` JSON-RPC and detach the session (the
// shared helper keeps running for the other sessions still attached to it);
// ACP sessions send a `cancel` notification to the ACP agent. See
// `src/session/runtime.rs::shutdown_removed_runtime` + `KillableRuntime`.
//
// Stop semantics are non-trivial because the runtime may not confirm stop
// immediately (or at all). `stop_session_with_options` sets
// `runtime_stop_in_progress` on the `SessionRecord` before dispatching the
// stop; during this window, incoming runtime callbacks for the stopping
// session (`turn_completed`, `runtime_exit`, ...) get buffered onto
// `deferred_stop_callbacks` rather than applied inline — applying them
// mid-stop would race the stop machinery. See
// `src/state.rs::handle_shared_codex_runtime_exit` + the deferred-callback
// replay path in `src/tests/session_stop.rs`. If a second stop arrives while
// the user-facing asynchronous Stop is still in flight, the route returns the
// same `Stopping` snapshot without starting another worker. Synchronous
// internal cleanup retains the stricter 409 contract (see
// `src/tests/session_stop_runtime.rs::stop_session_returns_conflict_when_already_stopping`).
//
// Remote proxying: if `session.remote_target` is set, each route short-circuits
// to the remote backend (`proxy_remote_kill_session`,
// `proxy_remote_cancel_queued_prompt`, `proxy_remote_stop_session` in
// `src/remote/`) and never touches a local runtime.

use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch};
use crate::codex::retain_followup_archive_compensation_locked;
use crate::delegations::{
    DelegationWaitRefresh, DetachedDelegationChildRuntime,
    consume_delegation_waits_for_stopped_parent_locked,
    detach_terminal_delegation_child_runtime_locked,
    reconcile_delegations_for_removed_session_locked,
    reconcile_removed_followup_prompt_with_submission_locked, refresh_delegation_waits_locked,
    strip_parent_card_delta,
};
use crate::engram::host_adapter::{EngramProjectSettings, engram_project_for_session_locked};
use crate::engram::source::{
    EngramObservedTurnOutcome, SOURCE_OBSERVATION_ACTIVE_DELETE_RETAINED,
    SOURCE_OBSERVATION_DELETE_RETAINED, finish_engram_named_root_selection_locked,
    retain_source_observation_removal_locked, runtime_observation_terminal_removal_notice,
    source_observation_removal_blocker, source_observation_removal_set,
    source_observation_terminal_removal_notice,
};
use crate::engram::unadmitted::{
    ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL, engram_closing_focus_pending,
    engram_closing_focus_refuses_explicit_start,
};
use crate::federation::mailbox::federation_mailbox_root_locked;
use crate::messages::{
    SESSION_STOPPED_BY_USER_MESSAGE, SESSION_STOPPING_MESSAGE, cancel_pending_interaction_messages,
    clear_active_turn_file_change_tracking, finish_active_turn_file_change_tracking,
    message_created_delta_parts_for_indices, message_updated_delta_parts_for_indices,
    push_active_turn_file_changes_on_record, push_message_on_record,
};
use crate::persist::PersistSessionWriteStamp;
use crate::prompt_queue::QueuedTurnOwner;
use crate::prompt_queue::selected_ordinary_resume_matches;
use crate::prompt_queue::{HumanIntakeGenerations, HumanPromptDrain, HumanPromptPersistenceImage};
use crate::prompt_queue::{
    PromotedPromptReceiptOwner, QUEUE_REMOVAL_UNSENT_REASON, ReceiptedResume,
    discard_deferred_stop_callbacks, handing_off_head, keep_delivery_history_of_removed_row,
    receipted_head_awaiting_write_ahead, receipted_resume_identity,
    settle_removed_handing_off_head, settle_retired_runtime_attempt,
};
use crate::prompt_queue::{QueuePauseCause, QueuePauseReason};
use crate::prompt_queue::{
    RuntimeRetrySlot, clear_provider_capacity_retry, provider_capacity_resume_owned,
};
use crate::prompt_queue::{ordinary_queue_position, session_resource_reset_in_progress};
use crate::prompt_queue::{
    queued_head_durability_resume_refusal, queued_prompt_durability_resume_refusal,
};
use crate::session::interaction::{
    QueuedPromptSource, clear_all_pending_requests, clear_queued_prompts_by_source,
    clear_queued_prompts_by_source_except_delivery_owner, record_has_archived_codex_thread,
    set_record_external_session_id,
};
use crate::session::runtime::{
    KillableRuntime, RuntimeToken, SessionRuntime, shutdown_removed_runtime,
    shutdown_stopped_runtime,
};
use crate::state::{
    AppState, RuntimeStopOwnerKind, SESSION_NOT_RUNNING_CONFLICT_MESSAGE, SessionRecord,
    StateInner, StopSessionOptions,
};
use crate::test_run::{
    TestRunWaitConsumedReason, consume_test_run_waits_for_stopped_session_locked,
};
use crate::turn::{
    BOOT_QUEUE_RECOVERY_RESUME_REFUSAL, EngramMcpRuntimeRevocationBatch,
    EngramMcpRuntimeRevocationShutdown, EngramMcpRuntimeRevocationShutdownBatch,
    EngramMcpRuntimeRevocationTarget, QueuedResumeIntent, StartedQueuedTurn,
};
use crate::turns::{LOCAL_REMOTE_ID, make_preview, stamp_now};
use crate::wire::{
    ApiError, Author, DelegationMode, DelegationStatus, HumanPromptSelection, Message,
    SessionStatus, StateResponse,
};
use anyhow::Result;
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

/// The refusal of a planned Resume after an operator's Stop or Delete came
/// since.
pub(crate) const RESUME_FENCED_BY_OPERATOR_STOP: &str = "an operator stopped or deleted this session after the resume was planned; only its own Resume lifts that pause";

/// The operator's Stops a caller saw when it planned a Resume. A Stop since
/// then wins, and so does a pending Delete: the fenced Resume lifts nothing
/// and cancels no Delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OperatorStopFence {
    generation: u64,
}

impl OperatorStopFence {
    pub(crate) fn capture(record: &SessionRecord) -> Self {
        Self {
            generation: record.operator_stop_generation,
        }
    }

    pub(crate) fn matches(self, record: &SessionRecord) -> bool {
        self.generation == record.operator_stop_generation
            && !record.engram.observation_delete_requested
    }
}

#[cfg(test)]
pub(crate) const TEST_PHASE_DEADLOCK_GUARD: Duration = Duration::from_secs(60);

#[cfg(test)]
thread_local! {
    // Observe the public worker after its failure handler has also returned.
    pub(crate) static TEST_STOP_WORKER_DONE: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestStopFenceGate {
    pub(crate) claimed_tx: std::sync::mpsc::Sender<()>,
    pub(crate) release_rx: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
pub(crate) type TestStopFenceGateKey = (usize, String);

#[cfg(test)]
pub(crate) static TEST_STOP_FENCE_GATES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<TestStopFenceGateKey, TestStopFenceGate>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) struct TestStopFenceGateControl {
    pub(crate) key: TestStopFenceGateKey,
    pub(crate) claimed_rx: std::sync::mpsc::Receiver<()>,
    pub(crate) release_tx: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
impl TestStopFenceGateControl {
    pub(crate) fn wait_until_claimed(&self) {
        let started = std::time::Instant::now();
        self.claimed_rx
            .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
            .unwrap_or_else(|error| {
                panic!(
                    "Stop fixture claim phase for {} did not complete after {:?}: {error}",
                    self.key.1,
                    started.elapsed()
                )
            });
    }

    pub(crate) fn release(&self) {
        self.release_tx
            .send(())
            .expect("Stop gate should remain connected");
    }
}

#[cfg(test)]
impl Drop for TestStopFenceGateControl {
    fn drop(&mut self) {
        // Unwind/cancellation must release a claimed worker as well as remove
        // an unclaimed registration. A fixture is never synchronized by expiry.
        let _ = self.release_tx.send(());
        TEST_STOP_FENCE_GATES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

#[cfg(test)]
fn test_stop_fence_gate_key(state: &AppState, session_id: &str) -> TestStopFenceGateKey {
    (Arc::as_ptr(&state.inner) as usize, session_id.to_owned())
}

#[cfg(test)]
pub(crate) fn install_test_stop_fence_gate(
    state: &AppState,
    session_id: &str,
) -> TestStopFenceGateControl {
    let (claimed_tx, claimed_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let key = test_stop_fence_gate_key(state, session_id);
    TEST_STOP_FENCE_GATES
        .lock()
        .expect("test Stop fence gate mutex poisoned")
        .insert(
            key.clone(),
            TestStopFenceGate {
                claimed_tx,
                release_rx,
            },
        );
    TestStopFenceGateControl {
        key,
        claimed_rx,
        release_tx,
    }
}

#[cfg(test)]
pub(crate) fn wait_at_test_stop_fence_gate(state: &AppState, session_id: &str) {
    let gate = TEST_STOP_FENCE_GATES
        .lock()
        .expect("test Stop fence gate mutex poisoned")
        .remove(&test_stop_fence_gate_key(state, session_id));
    if let Some(gate) = gate {
        if gate.claimed_tx.send(()).is_ok() {
            // The observer owns the release, including Drop on panic. Grant
            // revocation may perform process I/O while it holds this phase.
            let _ = gate.release_rx.recv();
        }
    }
}

#[derive(Clone)]
pub(crate) struct RequestedStopClaim {
    pub(crate) runtime_token: Option<RuntimeToken>,
    pub(crate) owner_generation: u64,
    pub(crate) active_turn_generation: u64,
    was_active: bool,
    delivery_owner: Option<QueuedTurnOwner>,
    receipt_owner: Option<PromotedPromptReceiptOwner>,
}

impl RequestedStopClaim {
    pub(crate) fn owns_stop(&self, record: &SessionRecord) -> bool {
        let owns_stop = match self.runtime_token.as_ref() {
            Some(token) => record.runtime_stop_is_owned_by(
                RuntimeStopOwnerKind::UserStop,
                token,
                self.owner_generation,
            ),
            None => record.missing_runtime_stop_is_owned_by(
                RuntimeStopOwnerKind::UserStop,
                self.owner_generation,
            ),
        };
        owns_stop
            && record.session.status == SessionStatus::Stopping
            && record.runtime.runtime_token() == self.runtime_token
            && record.active_turn_generation == self.active_turn_generation
    }
}

// A direct Stop and a Stop completed by revocation have different
// runtime owners. Pin the one that committed the withdrawal before
// dropping the lock to wait for the writer.
pub(crate) struct StopWithdrawalOwner {
    pub(crate) generation: u64,
    pub(crate) turn: u64,
    pub(crate) operator: OperatorStopFence,
}

/// Transfers a failed ordinary Stop's existing callback fence to the pending
/// revocation without a lock gap in which a queued prompt could run.
pub(crate) fn take_pending_engram_mcp_revocation_after_stop_failure_locked(
    inner: &mut StateInner,
    index: usize,
    stop_owner_generation: u64,
    stop_options: StopSessionOptions,
    requested_claim: Option<&RequestedStopClaim>,
) -> Option<EngramMcpRuntimeRevocationTarget> {
    let record = &inner.sessions[index];
    if !record.engram_mcp_revocation_pending || !record.runtime_stop_in_progress {
        return None;
    }
    let token = record.runtime.runtime_token()?;
    if !record.runtime_stop_is_owned_by(
        RuntimeStopOwnerKind::UserStop,
        &token,
        stop_owner_generation,
    ) || requested_claim
        .is_some_and(|claim| !claim.owns_stop(record) || record.engram.observation_delete_requested)
    {
        return None;
    }
    let runtime = match &record.runtime {
        SessionRuntime::Claude(handle) => KillableRuntime::Claude(handle.clone()),
        SessionRuntime::Codex(handle) => KillableRuntime::Codex(handle.clone()),
        SessionRuntime::Acp(handle) => KillableRuntime::Acp(handle.clone()),
        SessionRuntime::None => return None,
    };
    let session_id = record.session.id.clone();
    let record = inner
        .session_mut_by_index(index)
        .expect("session index should be valid");
    record.engram_mcp_revocation_pending = false;
    let owner_generation =
        record.claim_runtime_stop(RuntimeStopOwnerKind::EngramMcpRevocation, token.clone());
    Some(EngramMcpRuntimeRevocationTarget {
        session_id,
        token,
        runtime,
        owner_generation,
        stop_options: Some(stop_options),
        requested_stop_turn: requested_claim.map(|claim| claim.active_turn_generation),
    })
}

impl AppState {
    /// Destructively removes a session: tears down its runtime (kill
    /// child process for Claude/ACP, `turn/interrupt` + detach for shared
    /// Codex), removes the `SessionRecord` from `StateInner`, garbage-collects
    /// any delegated child sessions it owns transitively, suppresses rediscovery
    /// of detached Codex threads, and persists the new state. No undo. Triggered
    /// from the UI trash icon. Proxied to the remote backend when
    /// `session.remote_target` is set.
    pub(crate) fn kill_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_kill_session(session_id);
        }
        let federation_creation = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            federation_mailbox_root_locked(&inner, session_id)
                .ok()
                .filter(|record| record.mailbox_binding().is_some())
                .map(|record| record.federation_native_creation_id.clone())
        };
        let engram_session_ids_to_terminate =
            self.prepare_source_observation_delete(session_id, true)?;
        for terminating_session_id in &engram_session_ids_to_terminate {
            let has_engram_resource = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                engram_project_for_session_locked(&inner, terminating_session_id)
                    .and_then(|project| project.engram.as_ref())
                    .is_some_and(|settings| {
                        settings.binary_path.is_some() && settings.home.is_some()
                    })
                    || inner
                        .find_session_index(terminating_session_id)
                        .is_some_and(|index| {
                            let record = &inner.sessions[index];
                            record.engram_mcp_installed.is_some()
                                || record.engram_mcp_runtime_quarantined
                        })
                    || inner
                        .engram_host_adapter
                        .transport
                        .has_live_child(terminating_session_id)
            };
            if has_engram_resource {
                self.shutdown_engram_session_process(terminating_session_id);
            }
        }
        let (
            runtime_to_kill,
            delegation_runtimes_to_kill,
            revision,
            _delegation_lifecycle_deltas,
            delegation_wait_refresh,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            // Recompute the subtree under the final lock: a concurrent child
            // or capture must not turn a whole-set refusal into partial removal.
            let sessions = source_observation_removal_set(&inner, session_id);
            if let Some(blocker) = source_observation_removal_blocker(&inner, &sessions) {
                retain_source_observation_removal_locked(&mut inner, &sessions);
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!(
                        "Session retained; source tracking persistence is uncertain: {error:#}"
                    ))
                })?;
                if let Some(notice) = source_observation_terminal_removal_notice(&inner, &sessions)
                {
                    return Err(ApiError::conflict(notice));
                }
                return Err(ApiError::conflict(format!(
                    "{SOURCE_OBSERVATION_DELETE_RETAINED} Affected session: {blocker}."
                )));
            }
            let agent = inner.sessions[index].session.agent;
            let external_session_id = inner.sessions[index].external_session_id.clone();
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");

            let runtime = match &record.runtime {
                SessionRuntime::Claude(handle) => Some(KillableRuntime::Claude(handle.clone())),
                SessionRuntime::Codex(handle) => Some(KillableRuntime::Codex(handle.clone())),
                SessionRuntime::Acp(handle) => Some(KillableRuntime::Acp(handle.clone())),
                SessionRuntime::None => None,
            };
            let delegation_reconciliation =
                reconcile_delegations_for_removed_session_locked(&mut inner, session_id);
            // Delegation reconciliation may remove child sessions before the
            // requested parent is removed, which can shift session indexes.
            let index = inner
                .find_visible_session_index(session_id)
                .expect("session should still exist after delegation reconciliation");
            inner.remove_session_at(index);

            for thread_id in &delegation_reconciliation.codex_thread_ids_to_ignore {
                inner.ignore_discovered_codex_thread(Some(thread_id));
            }

            if agent.supports_codex_prompt_settings() {
                inner.ignore_discovered_codex_thread(external_session_id.as_deref());
            }
            inner.normalize_orchestrator_instances();
            let delegation_wait_refresh = refresh_delegation_waits_locked(&mut inner);

            let revision = self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist session state: {err:#}"))
            })?;
            for delta in &delegation_reconciliation.lifecycle_deltas {
                self.publish_delegation_lifecycle_delta(&inner, revision, delta.clone());
            }
            self.publish_delegation_wait_consumed_deltas(
                &inner,
                revision,
                &delegation_wait_refresh.consumed_waits,
            );
            (
                runtime,
                delegation_reconciliation.runtimes_to_kill,
                revision,
                delegation_reconciliation.lifecycle_deltas,
                delegation_wait_refresh,
            )
        };

        if let Some(creation) = federation_creation {
            if let Err(error) = self
                .mailbox_store
                .retire_federation_intent_owner(session_id, &creation)
            {
                eprintln!("mailbox cleanup> sender namespace retirement pending: {error:#}");
            }
        }
        if let Err(err) = self.mailbox_store.mark_session_left(session_id) {
            eprintln!(
                "mailbox cleanup> failed to mark deleted session `{session_id}` as left: {err:#}"
            );
        }

        if let Err(err) = self.prune_telegram_state_for_deleted_session(session_id) {
            eprintln!(
                "telegram settings> failed to prune deleted session `{session_id}`: {}",
                err.message
            );
        }

        if let Some(runtime) = runtime_to_kill {
            if let Err(err) = shutdown_removed_runtime(runtime, &format!("session `{session_id}`"))
            {
                eprintln!("session cleanup warning> {err:#}");
            }
        }
        for runtime in delegation_runtimes_to_kill {
            if let Err(err) = shutdown_removed_runtime(runtime, "a removed parent delegation child")
            {
                eprintln!("session cleanup warning> {err:#}");
            }
        }
        self.dispatch_delegation_wait_resumes(revision, delegation_wait_refresh.dispatch_parents);

        self.resume_pending_orchestrator_transitions()
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to reconcile orchestrator transitions: {err:#}"
                ))
            })?;
        Ok(self.snapshot())
    }

    /// Non-destructively removes a single queued prompt from a session
    /// without touching the currently-running turn or the runtime. Matches
    /// the queued prompt by its `pending_prompt.id`; returns 404 if no
    /// queued prompt with that id exists on the session. Used when the user
    /// has queued multiple prompts and wants to cancel one specific entry.
    /// Proxied to the remote backend when `session.remote_target` is set.
    pub(crate) fn cancel_queued_prompt(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_cancel_queued_prompt(session_id, prompt_id);
        }
        // Probe the durable review mailbox off the state lock before queue
        // removal can certify zero output for a Reviewer follow-up.
        let review_submission_probe = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_delegation_index_by_child_session_id(session_id)
                .and_then(|index| {
                    let delegation = &inner.delegations[index];
                    (delegation.mode == DelegationMode::Reviewer
                        && delegation.status == DelegationStatus::Running
                        && delegation.queued_followup_prompt_id.as_deref() == Some(prompt_id)
                        && delegation.review_result_submission_attempt > 0)
                        .then_some((
                            delegation.id.clone(),
                            delegation.review_result_submission_attempt,
                        ))
                })
        };
        let durable_review_submission_present = match review_submission_probe.as_ref() {
            Some((delegation_id, attempt)) => {
                self.durable_review_submission_present(session_id, delegation_id, *attempt)
            }
            None => false,
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let original_len = record.queued_prompts.len();
        let removed_head = handing_off_head(record);
        let withdrawal =
            crate::prompt_queue::wait_delivery::Withdrawal::cancel(&mut inner, index, prompt_id);
        let record = &mut inner.sessions[index];
        // Keep the cancellation in the same durable session row as the queue.
        // A delayed retry or boot scan still has the original message identity.
        let cancelled_typed = record
            .queued_prompts
            .iter()
            .find(|row| {
                row.pending_prompt.id == prompt_id && row.source == QueuedPromptSource::TypedMailbox
            })
            .and_then(|row| row.pending_prompt.source.as_ref()?.mailbox.as_ref())
            .map(|source| source.message_id.clone());
        if let Some(message) = &cancelled_typed {
            record
                .cancelled_typed_mailbox_messages
                .insert(message.clone());
        }
        let canceling_human = record.queued_prompts.iter().any(|row| {
            row.pending_prompt.id == prompt_id && row.source == QueuedPromptSource::Human
        });
        #[cfg(windows)]
        let canceling_head = canceling_human
            && crate::prompt_queue::ordinary_queue_position(record)
                .is_some_and(|pos| record.queued_prompts[pos].pending_prompt.id == prompt_id);
        // A delivery history row keeps its receipt, gaining a durable one if
        // it only had the view its queue entry projected.
        let removed_history = keep_delivery_history_of_removed_row(record, prompt_id);
        record
            .queued_prompts
            .retain(|queued| queued.pending_prompt.id != prompt_id);
        if record.queued_prompts.len() == original_len {
            return Err(ApiError::not_found("queued prompt not found"));
        }
        let revoked_wait_ids = if canceling_human {
            record.revoke_last_wait_carrier(prompt_id)
        } else {
            Vec::new()
        };
        let revoked_wait = !revoked_wait_ids.is_empty();
        clear_provider_capacity_retry(record);
        // A canceled head promoted for its hand-off was never sent: its
        // receipt turns terminal in the cancel's own write.
        settle_removed_handing_off_head(record, removed_head, QUEUE_REMOVAL_UNSENT_REASON);
        // Native withdrawal already removed this row and updated the keyed
        // receipt, holds and queue-derived views under this same guard.
        if withdrawal.is_none() {
            record.sync_removed_queue([prompt_id.to_owned()]);
        }
        inner.wait_behind_predecessor_wakes.remove(prompt_id);

        // Dismissing delivery history never reports a follow-up as canceled
        // before it started: its delivery may already have happened.
        let lifecycle = if removed_history {
            None
        } else {
            let durable_submission_for_current = inner
                .find_delegation_index_by_child_session_id(session_id)
                .is_some_and(|delegation_index| {
                    let delegation = &inner.delegations[delegation_index];
                    delegation.mode == DelegationMode::Reviewer
                        && delegation.status == DelegationStatus::Running
                        && delegation.queued_followup_prompt_id.as_deref() == Some(prompt_id)
                        && (durable_review_submission_present
                            || review_submission_probe.as_ref()
                                != Some(&(
                                    delegation.id.clone(),
                                    delegation.review_result_submission_attempt,
                                )))
                });
            reconcile_removed_followup_prompt_with_submission_locked(
                &mut inner,
                session_id,
                prompt_id,
                durable_submission_for_current,
            )
        };
        let detached = if lifecycle.is_some() {
            let delegation = inner
                .find_delegation_index_by_child_session_id(session_id)
                .expect("reconciled delegation exists");
            let mut detached =
                detach_terminal_delegation_child_runtime_locked(&mut inner, delegation);
            retain_followup_archive_compensation_locked(&mut inner, delegation, &mut detached);
            detached
        } else {
            DetachedDelegationChildRuntime::default()
        };
        let reconcile_waits = lifecycle.is_some();
        let committed = self.commit_session_locked_with_dispatch(&mut inner, session_id);
        let is_boot_tracked = inner
            .wait_rows
            .pending_boot_rejected_proofs
            .get(session_id)
            .is_some_and(|ids| ids.iter().any(|existing| existing == prompt_id));
        let (withdrawal, boot_retry_withdrawal) = match committed.as_ref() {
            Ok((_, dispatch)) => {
                if let Some(mut w) = withdrawal {
                    w.retire_behind_predecessor_wakes_locked(&mut inner);
                    w.refresh_minimum(&inner.sessions[index]);
                    let retry_target = (is_boot_tracked
                        && *dispatch
                            == crate::state::sse_broadcast::PersistDispatch::BackgroundQueued)
                        .then(|| std::sync::Arc::new(w.clone()));
                    (w.committed(&inner.sessions[index], *dispatch), retry_target)
                } else {
                    (None, None)
                }
            }
            Err(_) => {
                let retry_target = withdrawal.and_then(|mut w| {
                    is_boot_tracked.then(|| {
                        w.refresh_minimum(&inner.sessions[index]);
                        std::sync::Arc::new(w)
                    })
                });
                (None, retry_target)
            }
        };
        if committed.is_ok() {
            inner.sessions[index].close_revoked_wait_releases(&revoked_wait_ids);
            if inner
                .wait_behind_predecessor_wakes
                .get(prompt_id)
                .is_some_and(|target| target.session_id == session_id)
            {
                inner.wait_behind_predecessor_wakes.remove(prompt_id);
            }
            inner.retire_wait_predecessor_dependency(session_id, prompt_id);
            #[cfg(windows)]
            if canceling_head {
                inner.sessions[index].note_revoked_reset_cancel(prompt_id);
            }
            for delta in &detached.transcript_deltas {
                self.publish_delegation_child_transcript_delta(
                    &inner,
                    inner.revision,
                    delta.clone(),
                );
            }
            if let Some(delta) = lifecycle {
                self.publish_delegation_lifecycle_delta(
                    &inner,
                    inner.revision,
                    strip_parent_card_delta(delta),
                );
            }
        }
        let wait_commit = if committed.is_ok() && reconcile_waits {
            self.commit_followup_wait_refresh_locked(&mut inner, None)
        } else {
            Ok((inner.revision, DelegationWaitRefresh::default()))
        };
        let revision = inner.revision;
        let cancellation_row =
            (cancelled_typed.is_some() || revoked_wait).then(|| HumanPromptPersistenceImage {
                session_id: session_id.to_owned(),
                minimum: PersistSessionWriteStamp::capture(&inner.sessions[index]),
            });
        let boot_retry = boot_retry_withdrawal.map(|w| {
            (
                w,
                committed.is_err(),
                cancellation_row.as_ref().map(|row| row.minimum.clone()),
            )
        });
        // Hold a process-local withdrawal barrier for this exact cancelled
        // predecessor before dropping `StateInner` whenever commit failed or
        // off-lock persistence confirmations are still required, so neither a
        // racing sibling ACK nor a reset rebind can start ahead of confirmed
        // withdrawal (and a failed confirmation never authorizes a late ACK).
        let withdrawal_barrier_token =
            (committed.is_err() || withdrawal.is_some() || cancellation_row.is_some())
                .then(|| inner.claim_pending_wait_withdrawal_barrier(session_id, prompt_id));
        drop(inner);
        let withdrawal_barrier_guard = withdrawal_barrier_token.map(|token| {
            self.pending_wait_withdrawal_barrier_guard(session_id, prompt_id, token, boot_retry)
        });
        let (wait_error, waits) = match wait_commit {
            Ok((_, waits)) => (None, waits),
            Err(error) => (Some(error), DelegationWaitRefresh::default()),
        };
        if reconcile_waits || detached.did_mutate() || waits.did_mutate() {
            self.publish_delegation_refresh_side_effects(revision, None, detached, waits);
        }
        committed.map_err(|err| {
            ApiError::internal(format!("failed to persist session state: {err:#}"))
        })?;
        self.confirm_wait_withdrawal(withdrawal)?;
        self.confirm_human_prompt_persistence(cancellation_row)?;
        let unblocked_batch_target = match withdrawal_barrier_guard {
            Some(guard) => guard.confirm_and_take_ready_target(),
            None => {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if !inner.boot_queue_predecessors_ready_for_session(session_id) {
                    crate::prompt_queue::promote_ready_wait_behind_predecessor_to_boot_owned_locked(
                        &mut inner, session_id, prompt_id,
                    );
                    None
                } else {
                    crate::prompt_queue::take_ready_wait_behind_predecessor_target_after_removal_locked(
                        &mut inner, session_id, prompt_id,
                    )
                }
            }
        };
        let _unblocked_guard = unblocked_batch_target.as_ref().map(|(target, _, token)| {
            self.in_flight_wait_behind_predecessor_guard(&target.prompt_id, *token)
        });
        if let Some((target, kind, _)) = unblocked_batch_target {
            self.dispatch_wait_behind_predecessor_target(session_id, target, kind);
        }
        self.reconcile_boot_rejected_wait_proof_after_withdrawal(session_id, Some(prompt_id));
        if let Some(error) = wait_error {
            return Err(ApiError::internal(format!(
                "failed to persist delegation wait: {error:#}"
            )));
        }
        // A canceled retained head releases a held delegation child.
        self.sync_delegation_attempt_for_child_session(session_id);
        self.resume_pending_orchestrator_transitions()
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to reconcile orchestrator transitions: {err:#}"
                ))
            })?;
        Ok(self.snapshot())
    }

    /// Resumes a queue that a user Stop left parked behind the explicit-resume
    /// latch. The latch is NOT cleared up front: the queue head is promoted
    /// with `allow_blocked_dispatch`, and only the promotion path clears the
    /// latch when the turn actually starts, so a spawn, persist, or delivery
    /// failure leaves the session paused and a later Resume retries the same
    /// head instead of finding an unblocked idle queue that nobody drains.
    /// Only an empty paused queue is released directly, because there is
    /// nothing to promote. A head still waiting for its durability
    /// acknowledgement refuses the Resume with a conflict that says why, and
    /// the pause stays. A durable receipted head is accepted as being
    /// prepared: its hand-off record is saved first, and the head is sent
    /// once it is, unless a Stop, pause or Cancel came since; the pause stays
    /// until the turn starts. Idempotent on an unpaused session. Remote sessions
    /// forward to their owning server so the latch stays authoritative there.
    pub(crate) fn resume_session_queue(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        #[cfg(test)]
        let _handler = self.test_api_phase_timer("resume_handler", Some(session_id));
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_resume_session_queue(session_id);
        }
        self.resume_local_session_queue_fenced(session_id, None)?;
        #[cfg(test)]
        let _snapshot = self.test_api_phase_timer("resume_snapshot", Some(session_id));
        Ok(self.snapshot())
    }

    /// The local per-session Resume of `resume_session_queue`, without its
    /// state snapshot. With `fence`, captured when a caller planned this
    /// Resume, nothing resumes once an operator's Stop has come since: the
    /// Human drain holds on it, and the locked queue step refuses with
    /// `RESUME_FENCED_BY_OPERATOR_STOP`.
    pub(crate) fn resume_local_session_queue_fenced(
        &self,
        session_id: &str,
        fence: Option<OperatorStopFence>,
    ) -> std::result::Result<(), ApiError> {
        let intake = match fence {
            Some(fence) => Some(self.check_operator_stop_fence(session_id, fence)?),
            None => None,
        };
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner
                .find_visible_session_index(session_id)
                .is_some_and(|index| {
                    let record = &inner.sessions[index];
                    (ordinary_queue_position(record).is_some()
                        || record.orchestrator_auto_dispatch_blocked)
                        && !inner.boot_queue_predecessors_ready_for_session(session_id)
                })
            {
                return Err(ApiError::conflict(BOOT_QUEUE_RECOVERY_RESUME_REFUSAL));
            }
        }
        // Only a session's own Resume cancels its pending Delete. A fenced
        // Resume never does: the Human drain holds on a pending Delete, and
        // the locked queue step below refuses on it.
        if fence.is_none() {
            self.cancel_observation_delete_for_resume(session_id)?;
        }
        self.cancel_provider_capacity_retry(session_id);
        match self
            .start_human_queued_turn_owned(session_id, true, None, intake)
            .map_err(|error| {
                ApiError::internal(format!("failed to resume human prompt: {error:#}"))
            })? {
            HumanPromptDrain::Started(started) => {
                deliver_turn_dispatch(self, started.dispatch).into_public_result()?;
                return Ok(());
            }
            HumanPromptDrain::Held => {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if inner
                    .find_visible_session_index(session_id)
                    .is_some_and(|index| {
                        let record = &inner.sessions[index];
                        !record.orchestrator_auto_dispatch_blocked
                            && queued_head_durability_resume_refusal(record).is_none()
                    })
                {
                    return Ok(());
                }
                let record = inner
                    .find_visible_session_index(session_id)
                    .map(|index| &inner.sessions[index]);
                let reason = record
                    .and_then(queued_head_durability_resume_refusal)
                    .or_else(|| {
                        record
                            .filter(|record| engram_closing_focus_pending(record))
                            .map(|_| ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL.to_owned())
                    })
                    .unwrap_or_else(|| "the human prompt is held by its runtime, reset, Stop or delivery owner; Resume did not start a turn".to_owned());
                return Err(ApiError::conflict(reason));
            }
            HumanPromptDrain::Absent => {}
        }
        let delivery = {
            #[cfg(test)]
            let _local = self.test_api_phase_timer("resume_local_mutation", Some(session_id));
            self.cancel_provider_capacity_retry(session_id);
            // A historical projected row can leave the manual action without a
            // choice. The ordinary drain still captures its exact runnable head.
            self.resume_local_session_queue_inner_with_selection(
                session_id, None, None, None, true, fence,
            )?
        };
        if let Some(delivery) = delivery {
            delivery.into_public_result()?;
        }
        Ok(())
    }

    /// Refuses a fenced Resume when an operator's Stop came after its fence
    /// was captured. Otherwise returns the intake that holds the Human drain
    /// on a Stop that comes later.
    fn check_operator_stop_fence(
        &self,
        session_id: &str,
        fence: OperatorStopFence,
    ) -> std::result::Result<HumanIntakeGenerations, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let record = &inner.sessions[index];
        if fence.matches(record) {
            Ok(HumanIntakeGenerations::capture(record))
        } else {
            Err(ApiError::conflict(RESUME_FENCED_BY_OPERATOR_STOP))
        }
    }

    /// The local part of `resume_session_queue`, returning how the resumed
    /// head's turn was left (none when nothing was promoted), so a caller
    /// that reports the turn (a delegation resume) keeps a scheduled or
    /// superseded outcome instead of reading one off the session. With
    /// `owner`, only that exact head may be resumed: a caller that checked a
    /// held prompt never admits a successor exposed meanwhile.
    pub(crate) fn resume_local_session_queue(
        &self,
        session_id: &str,
        owner: Option<QueuedTurnOwner>,
    ) -> std::result::Result<Option<TurnDispatchDeliveryOutcome>, ApiError> {
        self.cancel_provider_capacity_retry(session_id);
        self.resume_local_session_queue_inner(session_id, owner, None)
    }

    pub(crate) fn resume_local_session_queue_inner(
        &self,
        session_id: &str,
        owner: Option<QueuedTurnOwner>,
        capacity_nonce: Option<&str>,
    ) -> std::result::Result<Option<TurnDispatchDeliveryOutcome>, ApiError> {
        self.resume_local_session_queue_inner_with_selection(
            session_id,
            owner,
            capacity_nonce,
            None,
            false,
            None,
        )
    }

    pub(crate) fn resume_local_session_queue_inner_with_selection(
        &self,
        session_id: &str,
        mut owner: Option<QueuedTurnOwner>,
        capacity_nonce: Option<&str>,
        ordinary_selection: Option<&HumanPromptSelection>,
        explicit_human: bool,
        operator_stop_fence: Option<OperatorStopFence>,
    ) -> Result<Option<TurnDispatchDeliveryOutcome>, ApiError> {
        let (checked_head, receipted) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &inner.sessions[index];
            // Under the same lock that lifts the pause, cancels a pending
            // Delete or captures the head: a Stop or Delete that came after
            // the fence keeps the operator's pause.
            if operator_stop_fence.is_some_and(|fence| !fence.matches(record)) {
                return Err(ApiError::conflict(RESUME_FENCED_BY_OPERATOR_STOP));
            }
            if ordinary_selection.is_some_and(|selection| {
                record.mutation_stamp != selection.session_mutation_stamp
                    || !selected_ordinary_resume_matches(&inner, record, selection)
                    || owner.as_ref().is_some_and(|owner| !owner.matches(record))
            }) {
                return Err(ApiError::conflict(
                    "the selected queued prompt changed; refresh before resuming",
                ));
            }
            if owner.as_ref().is_some_and(|owner| !owner.matches(record)) {
                return Ok(capacity_nonce.map(|_| TurnDispatchDeliveryOutcome::Superseded));
            }
            // A validated explicit choice cancels automatic capacity recovery
            // under the same lock, just as the selected Human path does.
            if ordinary_selection.is_some()
                && clear_provider_capacity_retry(&mut inner.sessions[index])
            {
                inner.stamp_session_at_index(index);
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!(
                        "failed persisting selected Resume capacity cancellation: {error:#}"
                    ))
                })?;
            }
            if capacity_nonce.is_none() {
                self.cancel_observation_delete_for_resume_locked(&mut inner, index)?;
            }
            let record = &inner.sessions[index];
            if capacity_nonce.is_some_and(|nonce| !provider_capacity_resume_owned(record, nonce)) {
                return Ok(Some(TurnDispatchDeliveryOutcome::Superseded));
            }
            let engram_queue = record.is_local_session()
                && engram_project_for_session_locked(&inner, session_id).is_some_and(|project| {
                    project.remote_id == LOCAL_REMOTE_ID
                        && project
                            .engram
                            .as_ref()
                            .is_some_and(EngramProjectSettings::is_base_enabled)
                });
            // Engram queues keep their busy-first Resume contract. Plain
            // sessions retain the unpaused local no-op after identity checks.
            if engram_queue
                && (record.runtime_stop_in_progress
                    || session_resource_reset_in_progress(&inner, record)
                    || matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    ))
            {
                return Err(ApiError::conflict("session is busy, resetting or stopping"));
            }
            if record.codex_terminal_identity_unresolved || record_has_archived_codex_thread(record)
            {
                return Err(ApiError::conflict(
                    "session runtime identity is unavailable",
                ));
            }
            if capacity_nonce.is_none()
                && let Some(id) = crate::prompt_queue::wait_delivery::failed_head(record)
            {
                self.retry_wait_row_locked(&mut inner, index, &id, None, explicit_human)
                    .map_err(|e| ApiError::internal(e.to_string()))?;
                drop(inner);
                self.request_queued_prompt_durability(session_id, &id);
                return Ok(Some(TurnDispatchDeliveryOutcome::Scheduled));
            }
            if !engram_queue
                && !record.orchestrator_auto_dispatch_blocked
                && !crate::prompt_queue::wait_delivery::resumable_unpaused_head(
                    record,
                    explicit_human,
                )
            {
                return Ok(None);
            }
            // The ended turn's closing read is still deciding the focus. A
            // Resume of a paused head cannot be kept until it has, and its
            // release never passes a pause: refuse now, so no Resume
            // succeeds having started nothing.
            if ordinary_queue_position(record).is_some()
                && engram_closing_focus_refuses_explicit_start(record)
            {
                return Err(ApiError::conflict(ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL));
            }
            // Post-listen boot is still materializing mailbox and recovery
            // predecessors; refuse with a retryable conflict rather than
            // returning success without starting or bypassing a pause later.
            if (ordinary_queue_position(record).is_some()
                || record.orchestrator_auto_dispatch_blocked)
                && !inner.boot_queue_predecessors_ready_for_session(session_id)
            {
                return Err(ApiError::conflict(BOOT_QUEUE_RECOVERY_RESUME_REFUSAL));
            }
            if let Some(position) = ordinary_queue_position(record)
                && let Some(reason) = queued_prompt_durability_resume_refusal(
                    record,
                    &record.queued_prompts[position],
                )
            {
                return Err(ApiError::conflict(reason));
            }
            if ordinary_queue_position(record).is_none() {
                if record.orchestrator_auto_dispatch_blocked {
                    let before = record.clone();
                    inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid")
                        .set_auto_dispatch_blocked(false);
                    if let Err(error) = self.commit_session_locked(&mut inner, session_id) {
                        inner.sessions[index] = before;
                        return Err(ApiError::internal(format!(
                            "failed persisting Resume: {error:#}"
                        )));
                    }
                }
                return Ok(None);
            }
            // Capture the exact head under the original selection lock. A
            // cancellation cannot lend this Resume to the exposed successor.
            if owner.is_none() {
                owner = QueuedTurnOwner::capture(record);
            }
            if let Some(owner) = &mut owner {
                owner.capacity_nonce = capacity_nonce.map(str::to_owned);
            }
            let record = &inner.sessions[index];
            let receipted = receipted_resume_identity(record, owner.as_ref());
            (
                owner.as_ref().map(|owner| owner.prompt_id.clone()),
                receipted,
            )
        };
        if let Some(receipted) = receipted {
            match self.resume_receipted_head(session_id, owner.as_ref(), &receipted) {
                ReceiptedResume::NotReceipted => {}
                ReceiptedResume::Preparing => {
                    return Ok(Some(TurnDispatchDeliveryOutcome::Scheduled));
                }
                ReceiptedResume::Refused(reason) => return Err(ApiError::conflict(reason)),
            }
        }
        let dispatch =
            self.drain_resumed_queue_with_human_intent(session_id, owner.clone(), explicit_human)?;
        let dispatch =
            self.finish_resume_drain(session_id, owner, checked_head.as_deref(), dispatch)?;
        Ok(dispatch.map(|started| self.deliver_queued_turn_dispatch(started)))
    }

    /// One drain of a resumed queue: bound to `owner` when given, otherwise
    /// to the head the drain finds first.
    pub(crate) fn drain_resumed_queue(
        &self,
        session_id: &str,
        owner: Option<QueuedTurnOwner>,
    ) -> std::result::Result<Option<StartedQueuedTurn>, ApiError> {
        self.drain_resumed_queue_with_human_intent(session_id, owner, false)
    }

    fn drain_resumed_queue_with_human_intent(
        &self,
        session_id: &str,
        owner: Option<QueuedTurnOwner>,
        explicit_human: bool,
    ) -> std::result::Result<Option<StartedQueuedTurn>, ApiError> {
        match owner {
            Some(owner) => self.dispatch_next_queued_turn_for_resume_with_prompt(
                session_id,
                owner,
                if explicit_human {
                    QueuedResumeIntent::HumanResume
                } else {
                    QueuedResumeIntent::Continuation
                },
            ),
            None => self.dispatch_next_queued_turn_with_prompt(session_id, true),
        }
        .map_err(|err| {
            ApiError::internal(format!(
                "failed to dispatch the resumed queue head: {err:#}"
            ))
        })
    }

    /// Public entry point for stopping a session's current turn while
    /// keeping the session alive. Convenience wrapper around
    /// `stop_session_with_options` with `StopSessionOptions::default()`
    /// (leave queued work paused on success, not part of an orchestrator
    /// cleanup wave).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn stop_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        self.stop_session_with_options(session_id, StopSessionOptions::default())
    }

    /// Starts the user-facing Stop operation and returns the persisted
    /// `Stopping` snapshot without waiting for the agent interrupt. The runtime-stop ownership claim is established before the
    /// state becomes visible, so runtime callbacks are deferred throughout the
    /// handoff to the background worker. Repeated requests while that claim is
    /// active are idempotent.
    pub(crate) fn request_stop_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_stop_session(session_id);
        }
        self.retry_retained_dedicated_cleanup(session_id)
            .map_err(|error| ApiError::conflict(format!("{error:#}")))?;
        // An Idle session waiting for delegations or test runs has no turn
        // to interrupt, but Stop still has to keep that work from resuming it.
        if let Some(response) = self.stop_idle_waiting_session(session_id)? {
            return Ok(response);
        }

        let options = StopSessionOptions::default();
        let (response, claim) = self.begin_requested_stop_session(session_id, &options)?;
        let Some(claim) = claim else {
            return Ok(response);
        };
        self.spawn_requested_stop_session(session_id, options, claim, None)?;
        Ok(response)
    }

    fn spawn_requested_stop_session(
        &self,
        session_id: &str,
        options: StopSessionOptions,
        claim: RequestedStopClaim,
        slot: Option<RuntimeRetrySlot>,
    ) -> Result<(), ApiError> {
        let state = self.clone();
        let worker_session_id = session_id.to_owned();
        let worker_claim = claim.clone();
        #[cfg(test)]
        let done = TEST_STOP_WORKER_DONE.take();
        if let Err(error) = std::thread::Builder::new()
            .name(format!("termal-stop-{session_id}"))
            .spawn(move || {
                let _slot = slot;
                if let Err(error) = state.stop_local_session_with_options(
                    &worker_session_id,
                    options,
                    Some(worker_claim.clone()),
                ) {
                    state.record_requested_stop_failure(
                        &worker_session_id,
                        &worker_claim,
                        &error.message,
                        false,
                    );
                }
                #[cfg(test)]
                if let Some(done) = done {
                    let _ = done.send(());
                }
            })
        {
            let detail = format!("failed to start background Stop worker: {error}");
            self.record_requested_stop_failure(session_id, &claim, &detail, true);
            return Err(ApiError::internal(detail));
        }

        Ok(())
    }

    pub(crate) fn begin_requested_stop_session(
        &self,
        session_id: &str,
        options: &StopSessionOptions,
    ) -> std::result::Result<(StateResponse, Option<RequestedStopClaim>), ApiError> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;

        if inner.sessions[index].provider_capacity_retry.is_some()
            && !matches!(
                inner.sessions[index].session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
        {
            let record = &mut inner.sessions[index];
            clear_provider_capacity_retry(record);
            record.pause_queue_for_operator_stop();
            record.session.status = SessionStatus::Idle;
            record.session.preview = "Provider capacity recovery stopped; queue paused.".to_owned();
            inner.stamp_session_at_index(index);
            self.commit_locked(&mut inner).map_err(|error| {
                ApiError::internal(format!(
                    "failed to persist stopped capacity recovery: {error:#}"
                ))
            })?;
            let snapshot = self.immutable_state_snapshot_locked(&inner);
            drop(inner);
            return Ok((snapshot.materialize(), None));
        }

        if inner.sessions[index].session.status == SessionStatus::Stopping {
            if options.pause_automatic_resumes_on_success {
                let record = &mut inner.sessions[index];
                record.pause_queue_for_operator_stop();
                inner.stamp_session_at_index(index);
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!("failed to persist operator pause: {error:#}"))
                })?;
            }
            let snapshot = self.immutable_state_snapshot_locked(&inner);
            drop(inner);
            return Ok((snapshot.materialize(), None));
        }
        if inner.sessions[index].runtime_stop_in_progress {
            return Err(ApiError::conflict("session is already stopping"));
        }
        if !matches!(
            inner.sessions[index].session.status,
            SessionStatus::Active | SessionStatus::Approval
        ) && !(inner.sessions[index].session.status == SessionStatus::Error
            && (inner.sessions[index]
                .runtime
                .dedicated_cleanup_failure()
                .is_some()))
        {
            return Err(ApiError::conflict(SESSION_NOT_RUNNING_CONFLICT_MESSAGE));
        }

        clear_provider_capacity_retry(&mut inner.sessions[index]);
        let original = inner.sessions[index].clone();
        let mut delivery_owner = QueuedTurnOwner::capture_promoted(&original);
        let mut receipt_owner = PromotedPromptReceiptOwner::capture(&original);
        let runtime_token = inner.sessions[index].runtime.runtime_token();
        let owner_generation = {
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            let owner_generation = match runtime_token.as_ref() {
                Some(runtime_token) => {
                    record.claim_runtime_stop(RuntimeStopOwnerKind::UserStop, runtime_token.clone())
                }
                None => record.claim_missing_runtime_stop(RuntimeStopOwnerKind::UserStop),
            };
            record.session.status = SessionStatus::Stopping;
            record.session.preview = SESSION_STOPPING_MESSAGE.to_owned();
            if options.pause_automatic_resumes_on_success {
                record.pause_queue_for_operator_stop();
                // A promoted delivery may still be racing this Stop.
                // Keep that exact owner until shutdown commits or rolls back;
                // ordinary Orchestrator successors retain Stop's drop policy.
                if let Some(owner) = delivery_owner.as_mut() {
                    owner.stop_generation = record.runtime_stop_generation;
                    owner.operator_stop_generation = Some(record.operator_stop_generation);
                    owner.pause_epoch = record.auto_dispatch_pause_epoch;
                }
                clear_queued_prompts_by_source_except_delivery_owner(
                    record,
                    QueuedPromptSource::Orchestrator,
                    delivery_owner.as_ref(),
                );
            }
            owner_generation
        };

        if let Some(owner) = delivery_owner.as_mut() {
            owner.stop_generation = inner.sessions[index].runtime_stop_generation;
            owner.operator_stop_generation = Some(inner.sessions[index].operator_stop_generation);
            owner.pause_epoch = inner.sessions[index].auto_dispatch_pause_epoch;
        }
        if let Some(owner) = receipt_owner.as_mut() {
            owner.stop_generation = inner.sessions[index].runtime_stop_generation;
            owner.pause_epoch = inner.sessions[index].auto_dispatch_pause_epoch;
        }
        if let Err(error) = self.commit_locked(&mut inner) {
            inner.sessions[index] = original;
            // The capacity clear predates this rollback image and must
            // remain visible to a delta writer past its old stamp.
            inner.stamp_session_at_index(index);
            return Err(ApiError::internal(format!(
                "failed to persist stopping session state: {error:#}"
            )));
        }
        let snapshot = self.immutable_state_snapshot_locked(&inner);
        drop(inner);
        Ok((
            snapshot.materialize(),
            Some(RequestedStopClaim {
                runtime_token,
                owner_generation,
                active_turn_generation: original.active_turn_generation,
                was_active: original.session.status == SessionStatus::Active,
                delivery_owner,
                receipt_owner,
            }),
        ))
    }

    fn record_requested_stop_failure(
        &self,
        session_id: &str,
        claim: &RequestedStopClaim,
        detail: &str,
        resume_admitted_turn: bool,
    ) {
        let cleaned = detail.trim();
        let failure_text = if cleaned.is_empty() {
            "Stop failed in the background.".to_owned()
        } else {
            format!("Stop failed in the background: {cleaned}")
        };
        let replay = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_visible_session_index(session_id) else {
                return;
            };
            let record = &inner.sessions[index];
            if record.session.status != SessionStatus::Stopping
                || record.runtime_stop_generation != claim.owner_generation
                || record.active_turn_generation != claim.active_turn_generation
                || record.engram.observation_delete_requested
                || record
                    .runtime
                    .runtime_token()
                    .is_some_and(|token| Some(&token) != claim.runtime_token.as_ref())
            {
                return;
            }
            let owns_stop = match claim.runtime_token.as_ref() {
                Some(runtime_token) => inner.sessions[index].runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::UserStop,
                    runtime_token,
                    claim.owner_generation,
                ),
                None => inner.sessions[index].missing_runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::UserStop,
                    claim.owner_generation,
                ),
            };
            // A failing finalizer may already have released its own fence
            // before returning the error. Record that failure, but never let
            // an obsolete worker overwrite a newer stop owner's Stopping
            // state.
            if !owns_stop && inner.sessions[index].runtime_stop_in_progress {
                return;
            }
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            // Only a failed shutdown (or a worker that never started) may
            // restore the original admitted turn. Other finalization failures
            // may follow a successful kill and must never release its handoff.
            let restore_admitted = resume_admitted_turn
                && owns_stop
                && claim.was_active
                && record.active_turn_generation == claim.active_turn_generation
                && claim
                    .runtime_token
                    .as_ref()
                    .is_some_and(|token| record.runtime.matches_runtime_token(token))
                && (claim
                    .receipt_owner
                    .as_ref()
                    .is_some_and(|owner| owner.matches(record))
                    || claim.delivery_owner.as_ref().is_some_and(|owner| {
                        owner.matches(record)
                            && handing_off_head(record).is_some_and(|(prompt_id, generation)| {
                                prompt_id == owner.prompt_id
                                    && generation == owner.active_turn_generation
                            })
                    }));
            let replay = owns_stop.then(|| {
                let runtime_token = record.runtime.runtime_token();
                record.clear_runtime_stop();
                let callbacks = std::mem::take(&mut record.deferred_stop_callbacks);
                (runtime_token, callbacks)
            });
            record.session.status = if restore_admitted {
                SessionStatus::Active
            } else {
                SessionStatus::Error
            };
            self.publish_stop_failure_locked(&mut inner, index, failure_text);
            replay
        };
        if let Some((Some(runtime_token), callbacks)) = replay {
            self.replay_deferred_runtime_stop_callbacks(session_id, &runtime_token, callbacks);
        }
    }

    pub(crate) fn report_stop_commit_failure_locked(&self, inner: &mut StateInner, index: usize) {
        inner.sessions[index].session.status = SessionStatus::Error;
        self.publish_stop_failure_locked(
            inner,
            index,
            "Turn interrupted. Stop commit failed. Persistence is unconfirmed.".into(),
        );
    }

    pub(crate) fn confirm_stop_withdrawal(
        &self,
        session_id: &str,
        mut stop_withdrawal: Option<
            crate::prompt_queue::wait_delivery::StopWaitWithdrawalBarrierGuard<'_>,
        >,
        withdrawal_owner: Option<StopWithdrawalOwner>,
    ) -> Result<(), ApiError> {
        let wait_proof = stop_withdrawal
            .as_mut()
            .and_then(|guard| guard.take_proof());
        let withdrawal = self.confirm_wait_withdrawal(wait_proof);
        match (&withdrawal, stop_withdrawal) {
            (Ok(()), Some(guard)) => {
                guard.confirm_and_reconcile_boot_rejected_wait_proofs();
            }
            (Err(_), Some(guard)) => {
                drop(guard);
            }
            (_, None) => {}
        }
        if withdrawal.is_err()
            && let Some(owner) = withdrawal_owner
        {
            // The fence waited off lock. Only the interrupted turn left by
            // this Stop can still receive its error, never a later Idle turn.
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_visible_session_index(session_id) {
                let record = &inner.sessions[index];
                if owner.operator.matches(record)
                    && record.runtime_stop_generation == owner.generation
                    && record.active_turn_generation == owner.turn
                    && !record.runtime_stop_in_progress
                    && matches!(record.runtime, SessionRuntime::None)
                    && record.session.status == SessionStatus::Idle
                {
                    let record = inner
                        .session_mut_by_index(index)
                        .expect("locked stop session");
                    record.session.status = SessionStatus::Error;
                    self.publish_stop_failure_locked(
                        &mut inner,
                        index,
                        "Turn interrupted. Persistence of the wait withdrawal is unconfirmed."
                            .into(),
                    );
                }
            }
        }
        withdrawal
    }

    /// Confirms every Stop/Workflow withdrawal guard in a batch without
    /// skipping remaining members if one member's confirmation fails, returning
    /// the first error after all members have been processed.
    pub(crate) fn confirm_stop_withdrawal_batch(
        &self,
        guards: Vec<crate::prompt_queue::wait_delivery::StopWaitWithdrawalBarrierGuard<'_>>,
    ) -> Result<(), ApiError> {
        let mut first_error = None;
        for guard in guards {
            let session_id = guard.session_id().to_owned();
            if let Err(err) = self.confirm_stop_withdrawal(&session_id, Some(guard), None)
                && first_error.is_none()
            {
                first_error = Some(err);
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn publish_stop_failure_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        failure_text: String,
    ) {
        let message_id = inner.next_message_id();
        let record = &mut inner.sessions[index];
        let session_id = record.session.id.clone();
        record.session.preview = make_preview(&failure_text);
        let message_index = push_message_on_record(
            record,
            Message::Text {
                attachments: Vec::new(),
                id: message_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: failure_text,
                expanded_text: None,
                source: None,
            },
        );
        let creates = message_created_delta_parts_for_indices(record, vec![message_index]);
        let revision = match self.commit_locked(inner) {
            Ok(revision) => revision,
            Err(error) => {
                eprintln!(
                    "session stop> failed persisting background failure for `{session_id}`: {error:#}"
                );
                self.publish_state_locked(inner);
                inner.revision
            }
        };
        self.publish_message_created_delta_parts(inner, revision, creates);
    }

    /// Full stop implementation. Enters the `runtime_stop_in_progress`
    /// guard (returning HTTP 409 Conflict if a stop is already in flight),
    /// routes to the right runtime (Claude kill, Codex shared-app
    /// `turn/interrupt`, ACP `cancel` notification), defers terminal
    /// callbacks until the runtime confirms stop or times out, then clears
    /// the runtime, marks the session `Idle`, appends a "Turn stopped by
    /// user." message, and persists. Proxied to the remote backend when
    /// `session.remote_target` is set.
    ///
    /// Options:
    /// - `dispatch_queued_prompts_on_success`: if `true`, the next queued
    ///   prompt is auto-dispatched once the stop completes. The default is
    ///   `false`.
    /// - `pause_automatic_resumes_on_success`: if `true` (the default),
    ///   explicit Stop pauses automatic mailbox/workflow wakes and consumes
    ///   outstanding delegation waits until a new user prompt explicitly
    ///   resumes the session. Internal orchestrator cleanup sets this to
    ///   `false` so aborted cleanup can preserve its durable work queue.
    /// - `orchestrator_stop_instance_id`: if `Some`, tags the stop as part
    ///   of that orchestrator instance's cleanup wave so transition
    ///   scheduling skips the session while cleanup is in flight (the
    ///   session id is appended to `stopped_session_ids_during_stop` on
    ///   the instance).
    pub(crate) fn stop_session_with_options(
        &self,
        session_id: &str,
        options: StopSessionOptions,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_stop_session(session_id);
        }
        self.stop_local_session_with_options(session_id, options, None)
    }

    pub(crate) fn stop_local_session_with_options(
        &self,
        session_id: &str,
        options: StopSessionOptions,
        requested_claim: Option<RequestedStopClaim>,
    ) -> std::result::Result<StateResponse, ApiError> {
        let (
            runtime_to_stop,
            stop_failure_is_best_effort,
            stop_token,
            stop_owner_generation,
            delivery_owner,
            workflow_wake,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");

            if let Some(claim) = requested_claim.as_ref() {
                if !claim.owns_stop(record) {
                    return Err(ApiError::conflict(
                        "background Stop no longer owns the session",
                    ));
                }
            } else {
                if record.runtime_stop_in_progress {
                    return Err(ApiError::conflict("session is already stopping"));
                }

                if !matches!(
                    record.session.status,
                    SessionStatus::Active | SessionStatus::Approval
                ) && !(record.session.status == SessionStatus::Error
                    && record.runtime.dedicated_cleanup_failure().is_some())
                {
                    return Err(ApiError::conflict(SESSION_NOT_RUNNING_CONFLICT_MESSAGE));
                }
            }

            let runtime = match &record.runtime {
                SessionRuntime::Claude(handle) => Some(KillableRuntime::Claude(handle.clone())),
                SessionRuntime::Codex(handle) => Some(KillableRuntime::Codex(handle.clone())),
                SessionRuntime::Acp(handle) => Some(KillableRuntime::Acp(handle.clone())),
                SessionRuntime::None => None,
            };
            let stop_failure_is_best_effort = runtime
                .as_ref()
                .is_some_and(KillableRuntime::stop_failure_is_best_effort);
            let stop_token = record.runtime.runtime_token();

            // Preserve the public session status until the stop succeeds so borrowed
            // state reads never observe a contradictory transient Idle snapshot while
            // shutdown is still pending. A Workflow Stop may already be
            // holding the member's prepared native handoff here.
            let workflow_wake = if requested_claim.is_none()
                && options.orchestrator_stop_instance_id.is_some()
                && !options.pause_automatic_resumes_on_success
            {
                crate::prompt_queue::wait_delivery::WorkflowWake::capture(record)
            } else {
                None
            };
            let stop_owner_generation = match requested_claim.as_ref() {
                Some(claim) => claim.owner_generation,
                None => match stop_token.as_ref() {
                    Some(stop_token) => record
                        .claim_runtime_stop(RuntimeStopOwnerKind::UserStop, stop_token.clone()),
                    None => record.claim_missing_runtime_stop(RuntimeStopOwnerKind::UserStop),
                },
            };

            (
                runtime,
                stop_failure_is_best_effort,
                stop_token,
                stop_owner_generation,
                requested_claim.as_ref().map_or_else(
                    || QueuedTurnOwner::capture_promoted(record),
                    |claim| claim.delivery_owner.clone(),
                ),
                workflow_wake,
            )
        };

        #[cfg(test)]
        wait_at_test_stop_fence_gate(self, session_id);

        let clear_external_session_id = if let Some(runtime_to_stop) = runtime_to_stop {
            match shutdown_stopped_runtime(runtime_to_stop, &format!("session `{session_id}`")) {
                Ok(()) => false,
                Err(err) => {
                    if stop_failure_is_best_effort {
                        let pending_revocation_target = {
                            let mut inner = self.inner.lock().expect("state mutex poisoned");
                            let index = inner
                                .find_visible_session_index(session_id)
                                .ok_or_else(|| ApiError::not_found("session not found"))?;
                            take_pending_engram_mcp_revocation_after_stop_failure_locked(
                                &mut inner,
                                index,
                                stop_owner_generation,
                                options.clone(),
                                requested_claim.as_ref(),
                            )
                        };
                        if let Some(target) = pending_revocation_target {
                            // A shared Codex interrupt failure already detached the
                            // session. Finalize that exact failure under the
                            // transferred revocation fence instead of retrying an
                            // interrupt that can only no-op after detachment.
                            let mut outcome = self.finalize_revoked_engram_mcp_runtimes(
                                EngramMcpRuntimeRevocationShutdownBatch {
                                    shutdowns: vec![EngramMcpRuntimeRevocationShutdown {
                                        target,
                                        shutdown_error: Some(format!(
                                            "shared Codex interrupt failed after detach; \
                                             the old thread may remain alive with its prior MCP \
                                             capabilities until Codex unloads it: {err:#}"
                                        )),
                                        retain_runtime_for_retry: false,
                                        suppress_codex_thread_resume: true,
                                    }],
                                    pending_session_ids: Vec::new(),
                                },
                            );
                            self.resume_revoked_engram_mcp_sessions(&mut outcome);
                            return match self.finish_revoked_engram_mcp_runtime_outcome(outcome) {
                                Ok(_) => Err(ApiError::internal(format!(
                                    "failed to stop session `{session_id}` cleanly after shared Codex detach: {err:#}"
                                ))),
                                Err(cleanup_error) => Err(ApiError::internal(format!(
                                    "failed to stop session `{session_id}` cleanly: {err:#}; {}",
                                    cleanup_error.message
                                ))),
                            };
                        }
                        eprintln!(
                            "session cleanup warning> failed to stop session `{session_id}` cleanly: {err:#}"
                        );
                        true
                    } else {
                        let (deferred_callbacks, token, pending_revocation_target) = {
                            let mut inner = self.inner.lock().expect("state mutex poisoned");
                            let index = inner
                                .find_visible_session_index(session_id)
                                .ok_or_else(|| ApiError::not_found("session not found"))?;
                            let pending_revocation_target =
                                take_pending_engram_mcp_revocation_after_stop_failure_locked(
                                    &mut inner,
                                    index,
                                    stop_owner_generation,
                                    options.clone(),
                                    requested_claim.as_ref(),
                                );
                            if pending_revocation_target.is_some() {
                                (Vec::new(), None, pending_revocation_target)
                            } else {
                                let record = inner
                                    .session_mut_by_index(index)
                                    .expect("session index should be valid");
                                if !record.runtime_stop_is_owned_by(
                                    RuntimeStopOwnerKind::UserStop,
                                    stop_token
                                        .as_ref()
                                        .expect("a failed runtime shutdown must retain its token"),
                                    stop_owner_generation,
                                ) {
                                    return Err(ApiError::internal(format!(
                                        "failed to stop session `{session_id}` cleanly after stop ownership changed: {err:#}"
                                    )));
                                }
                                if let Some(claim) = requested_claim.as_ref() {
                                    // Keep the fence and payload until the public
                                    // failure transition restores the original turn.
                                    drop(inner);
                                    self.record_requested_stop_failure(
                                        session_id,
                                        claim,
                                        &format!("failed to stop session cleanly: {err:#}"),
                                        true,
                                    );
                                    return Err(ApiError::internal(format!(
                                        "failed to stop session `{session_id}` cleanly: {err:#}"
                                    )));
                                }
                                if options.orchestrator_stop_instance_id.is_some() {
                                    record.transfer_failed_workflow_handoff();
                                }
                                if let Some(wake) = workflow_wake
                                    && record.runtime.runtime_token() == stop_token
                                {
                                    wake.restore(record);
                                }
                                record.clear_runtime_stop();
                                let deferred_callbacks =
                                    std::mem::take(&mut record.deferred_stop_callbacks);
                                let token = record.runtime.runtime_token();
                                (deferred_callbacks, token, None)
                            }
                        };

                        if let Some(target) = pending_revocation_target {
                            let cleanup_result = self.teardown_revoked_engram_mcp_runtimes(
                                EngramMcpRuntimeRevocationBatch {
                                    targets: vec![target],
                                    pending_session_ids: Vec::new(),
                                    newly_pending_session_ids: Vec::new(),
                                },
                                "pending Engram MCP revocation after failed Stop",
                            );
                            return match cleanup_result {
                                Ok(_) => Ok(self.snapshot()),
                                Err(cleanup_error) => Err(ApiError::internal(format!(
                                    "failed to stop session `{session_id}` cleanly: {err:#}; pending Engram MCP revocation also degraded: {}",
                                    cleanup_error.message
                                ))),
                            };
                        }

                        // Replay any terminal callbacks that arrived during the failed
                        // shutdown window. The flag is now cleared so the callback methods
                        // will proceed normally.
                        if let Some(token) = token {
                            self.replay_deferred_runtime_stop_callbacks(
                                session_id,
                                &token,
                                deferred_callbacks,
                            );
                        }

                        return Err(ApiError::internal(format!(
                            "failed to stop session `{session_id}` cleanly: {err:#}"
                        )));
                    }
                }
            }
        } else {
            false
        };
        // Retire only the Stop-owned promoted delivery before any successor.
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &mut inner.sessions[index];
            let owns_stop = match stop_token.as_ref() {
                Some(token) => record.runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::UserStop,
                    token,
                    stop_owner_generation,
                ),
                None => record.missing_runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::UserStop,
                    stop_owner_generation,
                ),
            };
            if !owns_stop {
                let snapshot = self.immutable_state_snapshot_locked(&inner);
                drop(inner);
                return Ok(snapshot.materialize());
            }
            if delivery_owner
                .as_ref()
                .is_some_and(|owner| owner.matches(record))
            {
                let owner = delivery_owner.as_ref().expect("matched delivery owner");
                let position = record
                    .queued_prompts
                    .iter()
                    .position(|queued| queued.pending_prompt.id == owner.prompt_id)
                    .expect("owned prompt exists");
                let removed = record
                    .queued_prompts
                    .remove(position)
                    .expect("owned prompt exists");
                let removed_delivery = record
                    .prompt_deliveries
                    .get(&removed.pending_prompt.id)
                    .and_then(|delivery| delivery.turn_generation)
                    .map(|generation| (removed.pending_prompt.id.clone(), generation));
                settle_removed_handing_off_head(
                    record,
                    removed_delivery,
                    QUEUE_REMOVAL_UNSENT_REASON,
                );
                record.sync_removed_queue([removed.pending_prompt.id]);
                // This retirement has its own delta wake after off-lock
                // shutdown; a preceding or later stamp cannot cover its cut.
                inner.stamp_session_at_index(index);
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!(
                        "failed to persist stopped delivery retirement: {error:#}"
                    ))
                })?;
            }
        }
        // Where the session writes, for the overlap marks the drained turn's
        // start makes under the lock.
        if options.dispatch_queued_prompts_on_success {
            self.engram_host().turn_starting(session_id);
        }
        let orchestrator_stop_instance_id = options.orchestrator_stop_instance_id.clone();
        let suppress_automatic_resume = options.pause_automatic_resumes_on_success;
        let mut queued_followup_start_error = None;
        // A successor the Stop's promotion refused as a receipted head whose
        // hand-off has not begun: woken only after the Stop's commit.
        let mut receipted_successor = None;
        let mut wait_proof = None;
        let mut withdrawal_owner = None;
        let registered_check_notices = self.prepare_registered_check_notices(session_id);
        let transition = {
            let Some(_observation_install) = self.runtime_observation_lifetime.enter("terminal")
            else {
                return Ok(self.snapshot());
            };
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let owns_stop = match stop_token.as_ref() {
                Some(stop_token) => inner.sessions[index].runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::UserStop,
                    stop_token,
                    stop_owner_generation,
                ),
                None => inner.sessions[index].missing_runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::UserStop,
                    stop_owner_generation,
                ),
            };
            if !owns_stop
                || requested_claim
                    .as_ref()
                    .is_some_and(|claim| !claim.owns_stop(&inner.sessions[index]))
            {
                drop(inner);
                return Ok(self.snapshot());
            }
            self.queue_runtime_observation_close_with_notices_locked(
                &mut inner,
                index,
                EngramObservedTurnOutcome::Cancelled,
                &registered_check_notices,
            );
            let message_id = inner.next_message_id();
            let file_change_message_id =
                (!inner.sessions[index].active_turn_file_changes.is_empty())
                    .then(|| inner.next_message_id());
            let mut thread_id_to_suppress = None;
            let (
                pending_interaction_indices,
                mut created_message_indices,
                stopped_mailbox_notification,
            ) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let stopped_mailbox_notification = record.active_turn_mailbox_notification.take();
                // The stopped runtime's turn, captured before it is retired.
                let ending_turn = record.active_turn_generation;
                record.clear_runtime();
                record.clear_runtime_reset();
                record.clear_runtime_stop();
                // Unsent deferred hand-offs first, then whatever the stopped
                // runtime never acknowledged, in this write (prompt_delivery.rs).
                discard_deferred_stop_callbacks(record);
                // The prepared dispatch may still be outside the lock and
                // have no deferred callback yet. A completed enqueue clears
                // this proof in the same critical section as the send.
                if (orchestrator_stop_instance_id.is_some() || suppress_automatic_resume)
                    && record.native_wait_before_send(ending_turn)
                {
                    crate::prompt_queue::apply_prompt_delivery_outcome(
                        record,
                        ending_turn,
                        crate::prompt_queue::PromptDeliveryOutcome::Rejected(
                            "Workflow stopped before provider handoff".to_owned(),
                        ),
                    );
                } else {
                    settle_retired_runtime_attempt(record, ending_turn);
                }
                if suppress_automatic_resume {
                    record.pause_queue_for_operator_stop();
                }
                let pending_interaction_indices =
                    cancel_pending_interaction_messages(&mut record.session.messages);
                let mut created_message_indices = Vec::new();
                clear_all_pending_requests(record);
                if clear_external_session_id {
                    // Interrupt failures can leave the detached Codex thread running, so any
                    // queued or future prompt must start a fresh thread instead of resuming it.
                    // Capture the thread id before clearing so we can suppress its rediscovery
                    // after the record borrow is released.
                    if record.session.agent.supports_codex_prompt_settings() {
                        thread_id_to_suppress = record.external_session_id.clone();
                    }
                    set_record_external_session_id(record, None);
                }
                let terminal_status = SessionStatus::Idle;
                let terminal_text = SESSION_STOPPED_BY_USER_MESSAGE.to_owned();
                record.session.status = terminal_status;
                record.session.preview = make_preview(&terminal_text);
                let stopped_message_index = record.session.messages.len();
                record.mark_body_changed(&message_id);
                record.session.messages.push(Message::Text {
                    attachments: Vec::new(),
                    id: message_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: terminal_text,
                    expanded_text: None,
                    source: None,
                });
                created_message_indices.push(stopped_message_index);
                if let Some(message_id) = file_change_message_id {
                    let file_change_message_index = record.session.messages.len();
                    if push_active_turn_file_changes_on_record(record, message_id) {
                        created_message_indices.push(file_change_message_index);
                    }
                }
                finish_active_turn_file_change_tracking(record);
                (
                    pending_interaction_indices,
                    created_message_indices,
                    stopped_mailbox_notification,
                )
            };

            // Suppress rediscovery of the detached thread after the record
            // borrow is released. Without this, the still-running thread
            // would resurface as a new imported session on the next
            // import_discovered_codex_threads pass.
            if let Some(ref thread_id) = thread_id_to_suppress {
                inner.ignore_discovered_codex_thread(Some(thread_id));
            }

            // The runtime has already been interrupted. On commit failure
            // keep its Stop and the withdrawal of unsent reports in memory,
            // pause dispatch and report the error. Neither change is proven
            // durable. Restore pending registrations in their original order.
            // Idle Stop can roll back the whole record before any interruption.
            let withdrawal = if suppress_automatic_resume {
                let stopped =
                    crate::prompt_queue::wait_delivery::Withdrawal::stop(&mut inner, index);
                clear_queued_prompts_by_source(
                    &mut inner.sessions[index],
                    QueuedPromptSource::Orchestrator,
                );
                stopped
            } else if orchestrator_stop_instance_id.is_none()
                && !options.dispatch_queued_prompts_on_success
            {
                crate::prompt_queue::wait_delivery::Withdrawal::stop_child(&mut inner, index)
            } else {
                None
            };
            let delegation_waits_before_stop =
                suppress_automatic_resume.then(|| inner.delegation_waits.clone());
            let stopped_wait_refresh = if suppress_automatic_resume {
                consume_delegation_waits_for_stopped_parent_locked(&mut inner, session_id)
            } else {
                DelegationWaitRefresh::default()
            };
            // Run waits follow the same rule: consumed only as part of the
            // durable Stop commit, restored if it fails.
            let test_run_waits_before_stop =
                suppress_automatic_resume.then(|| inner.test_run_waits.clone());
            let stopped_test_run_waits = if suppress_automatic_resume {
                consume_test_run_waits_for_stopped_session_locked(&mut inner, session_id)
            } else {
                Vec::new()
            };

            let mut stopped_orchestrator_instance_index = None;
            let mut added_stopped_session_id = false;
            if let Some(orchestrator_instance_id) = orchestrator_stop_instance_id.as_deref() {
                if let Some(instance_index) = inner
                    .orchestrator_instances
                    .iter()
                    .position(|instance| instance.id == orchestrator_instance_id)
                {
                    stopped_orchestrator_instance_index = Some(instance_index);
                    let stopped_session_ids = &mut inner.orchestrator_instances[instance_index]
                        .stopped_session_ids_during_stop;
                    if !stopped_session_ids
                        .iter()
                        .any(|candidate| candidate == session_id)
                    {
                        stopped_session_ids.push(session_id.to_owned());
                        stopped_session_ids.sort();
                        added_stopped_session_id = true;
                    }
                }
            }
            let should_dispatch_next = options.dispatch_queued_prompts_on_success;
            let post_stop_record = should_dispatch_next.then(|| inner.sessions[index].clone());
            let queued_turn_result = if should_dispatch_next {
                let result = self
                    .start_next_queued_turn_locked(&mut inner, index, false)
                    .map_err(|err| {
                        let api_error = ApiError::internal(format!("{err:#}"));
                        queued_followup_start_error = Some(err);
                        api_error
                    });
                match &result {
                    Ok(Some(_)) => {
                        // This caller publishes the successor in the complete
                        // stop batch below, not via StartedTurn.message_delta.
                        // Discard its unpublished reservation while still under
                        // the mutex, then allocate the batch in publish order.
                        inner.sessions[index].body_sequence = post_stop_record
                            .as_ref()
                            .expect("stop snapshot exists")
                            .body_sequence
                            .clone();
                        let successor_message_index = inner.sessions[index]
                            .session
                            .messages
                            .len()
                            .checked_sub(1)
                            .expect("started queued turn should append one message");
                        created_message_indices.push(successor_message_index);
                    }
                    Ok(None) => {
                        receipted_successor =
                            receipted_head_awaiting_write_ahead(&inner.sessions[index]);
                    }
                    Err(_) => {
                        inner.sessions[index] = post_stop_record
                            .as_ref()
                            .expect("queued dispatch should retain a rollback record")
                            .clone();
                    }
                }
                result
            } else {
                Ok(None)
            };

            // Building a part allocates its body sequence, so the parts are
            // built in the order they are enqueued below: creates first, then
            // updates. Sequence order then equals mailbox order.
            let (mut pending_interaction_updates, mut created_messages) = {
                let record = &mut inner.sessions[index];
                let created_parts =
                    message_created_delta_parts_for_indices(record, created_message_indices);
                let updated_parts =
                    message_updated_delta_parts_for_indices(record, pending_interaction_indices);
                (updated_parts, created_parts)
            };

            match self.commit_session_locked_with_dispatch(&mut inner, session_id) {
                Ok((revision, dispatch)) => {
                    wait_proof = withdrawal
                        .map(|w| w.finish_committed_stop_locked(&mut inner, index, dispatch));
                    if wait_proof.as_ref().is_some_and(|w| w.has_pending_proof())
                        && let Some(claim) = requested_claim.as_ref()
                    {
                        withdrawal_owner = Some(StopWithdrawalOwner {
                            generation: claim.owner_generation,
                            turn: claim.active_turn_generation,
                            operator: OperatorStopFence::capture(&inner.sessions[index]),
                        });
                    }
                    Ok((
                        {
                            if matches!(&queued_turn_result, Ok(Some(_))) {
                                finish_engram_named_root_selection_locked(&mut inner, index);
                            }
                            self.publish_test_run_waits_consumed(
                                &inner,
                                revision,
                                &stopped_test_run_waits,
                                TestRunWaitConsumedReason::SessionStopped,
                            );
                            self.publish_message_created_delta_parts(
                                &inner,
                                revision,
                                std::mem::take(&mut created_messages),
                            );
                            self.publish_message_updated_delta_parts(
                                &inner,
                                revision,
                                std::mem::take(&mut pending_interaction_updates),
                            );
                            self.publish_delegation_wait_consumed_deltas(
                                &inner,
                                revision,
                                &stopped_wait_refresh.consumed_waits,
                            );
                            queued_turn_result
                        },
                        pending_interaction_updates,
                        created_messages,
                        stopped_wait_refresh,
                        stopped_mailbox_notification,
                        revision,
                    ))
                }
                Err(err) => {
                    if let Some(w) = withdrawal.as_ref() {
                        w.note_failed_boot_withdrawals_locked(&mut inner);
                    }
                    if let Some(delegation_waits_before_stop) = delegation_waits_before_stop {
                        inner.delegation_waits = delegation_waits_before_stop.into();
                    }
                    if let Some(test_run_waits_before_stop) = test_run_waits_before_stop {
                        inner.test_run_waits = test_run_waits_before_stop.into();
                    }
                    if added_stopped_session_id {
                        if let Some(instance_index) = stopped_orchestrator_instance_index {
                            inner.orchestrator_instances[instance_index]
                                .stopped_session_ids_during_stop
                                .retain(|candidate| candidate != session_id);
                        }
                    }

                    let queued_runtime_to_shutdown =
                        match (queued_turn_result.as_ref(), &inner.sessions[index].runtime) {
                            (Ok(Some(_)), SessionRuntime::Claude(handle)) => {
                                Some(KillableRuntime::Claude(handle.clone()))
                            }
                            (Ok(Some(_)), SessionRuntime::Codex(handle)) => {
                                Some(KillableRuntime::Codex(handle.clone()))
                            }
                            (Ok(Some(_)), SessionRuntime::Acp(handle)) => {
                                Some(KillableRuntime::Acp(handle.clone()))
                            }
                            (Ok(Some(_)), SessionRuntime::None) | (Ok(None), _) | (Err(_), _) => {
                                None
                            }
                        };

                    if let Some(post_stop_record) = post_stop_record {
                        inner.sessions[index] = post_stop_record;
                    }

                    let record = inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid");
                    record
                        .pause_auto_dispatch(QueuePauseReason::now(QueuePauseCause::PersistFailed));
                    clear_active_turn_file_change_tracking(record);
                    // The public worker has already interrupted this exact turn.
                    // Report the failed commit before releasing the lock. The
                    // generic shutdown error handler only owns Stopping.
                    if requested_claim.is_some() {
                        self.report_stop_commit_failure_locked(&mut inner, index);
                    }
                    Err((
                        ApiError::internal(format!("failed to persist session state: {err:#}")),
                        queued_runtime_to_shutdown,
                        stopped_mailbox_notification,
                    ))
                }
            }
        };
        let stop_withdrawal_guard = wait_proof.map(|w| w.into_guard(self));
        let (
            queued_turn_result,
            _pending_interaction_updates,
            _created_messages,
            _stopped_wait_refresh,
            stopped_mailbox_notification,
            _revision,
        ) = match transition {
            Ok(transition) => transition,
            Err((error, queued_runtime_to_shutdown, stopped_mailbox_notification)) => {
                if let Some(runtime) = queued_runtime_to_shutdown {
                    if let Err(cleanup_err) = shutdown_removed_runtime(
                        runtime,
                        &format!("uncommitted queued successor for session `{session_id}`"),
                    ) {
                        eprintln!(
                            "session cleanup warning> failed to tear down uncommitted queued successor for session `{session_id}`: {cleanup_err:#}"
                        );
                    }
                }
                if let Some(notification) = stopped_mailbox_notification.as_ref() {
                    if let Err(requeue_error) =
                        self.requeue_rejected_mailbox_notification(notification)
                    {
                        eprintln!(
                            "mailbox> failed restoring the stopped wake after persistence failure for `{}` / `{}`: {requeue_error:#}",
                            notification.session_id, notification.mailbox_id
                        );
                    }
                }
                if let Some(start_error) = queued_followup_start_error {
                    let settled = self.finish_queued_followup_start_error(start_error);
                    eprintln!(
                        "queued follow-up start after stop failed: {}",
                        settled.message
                    );
                }
                return Err(error);
            }
        };
        if let Some(notification) = stopped_mailbox_notification.as_ref() {
            if let Err(error) = self.requeue_rejected_mailbox_notification(notification) {
                eprintln!(
                    "mailbox> failed restoring the stopped wake for `{}` / `{}`: {error:#}",
                    notification.session_id, notification.mailbox_id
                );
            }
        }

        if let Some(orchestrator_instance_id) = orchestrator_stop_instance_id.as_deref() {
            self.note_stopped_orchestrator_session(orchestrator_instance_id, session_id);
        }

        // A promoted successor already belongs to the committed Stop. A
        // withdrawal proof error must not strand its prepared dispatch.
        let withdrawal =
            self.confirm_stop_withdrawal(session_id, stop_withdrawal_guard, withdrawal_owner);
        // Publish this stop commit before any newer failed-attempt commit.
        if let Some(error) = queued_followup_start_error {
            return Err(self.finish_queued_followup_start_error(error));
        }
        match queued_turn_result? {
            Some(started) => {
                deliver_turn_dispatch(self, started.dispatch).into_public_result()?;
            }
            // The Stop's commit succeeded and its deltas are published: the
            // receipted successor its promotion refused is drained now, and
            // that drain begins its write-ahead (prompt_delivery.rs).
            None => {
                if let Some(prompt_id) = receipted_successor {
                    self.wake_receipted_head_after_commit(session_id, &prompt_id);
                }
            }
        }

        withdrawal?;
        Ok(self.snapshot())
    }
}

impl AppState {
    pub(crate) fn cancel_observation_delete_for_resume(
        &self,
        session_id: &str,
    ) -> Result<(), ApiError> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        self.cancel_observation_delete_for_resume_locked(&mut inner, index)
    }

    fn cancel_observation_delete_for_resume_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
    ) -> Result<(), ApiError> {
        if !inner.sessions[index].engram.observation_delete_requested {
            return Ok(());
        }
        let before = inner.sessions[index].clone();
        let retained_notice = runtime_observation_terminal_removal_notice(&before);
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.engram.observation_delete_requested = false;
        // Replace the Delete presentation, while preserving any newer runtime
        // preview. The retained observation facts themselves stay untouched.
        if record.session.preview == SOURCE_OBSERVATION_DELETE_RETAINED
            || record.session.preview == SOURCE_OBSERVATION_ACTIVE_DELETE_RETAINED
            || retained_notice.as_deref() == Some(record.session.preview.as_str())
        {
            record.session.preview = record
                .session
                .messages
                .iter()
                .rev()
                .find_map(Message::preview_text)
                .unwrap_or_else(|| "Ready for a prompt.".to_owned());
        }
        if let Err(error) = self.commit_session_locked(inner, &before.session.id) {
            inner.sessions[index] = before;
            return Err(ApiError::internal(format!(
                "failed to cancel pending Delete: {error:#}"
            )));
        }
        Ok(())
    }
}
