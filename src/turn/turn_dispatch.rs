// Turn kickoff + queued-turn dispatcher for `AppState`.
//
// This file owns the entry path that takes a prompt for a session and
// hands it to the correct agent driver (Claude, Codex, or ACP). The
// sibling `turn_lifecycle.rs` owns what happens *after* dispatch — the
// `Idle -> Active -> Approval -> Idle` state transitions + the
// `RuntimeToken` staleness guards. The persistent runtimes a prompt is
// handed to are started in `claude/spawn.rs`, `codex/spawn.rs` and
// `acp/spawn.rs`; `turns.rs` holds the REPL's blocking turn runner
// (`run_turn_blocking`), which runs Codex alone, and helpers this file
// uses. This file is the switchboard that picks the right runtime and
// performs the spawn-if-needed bookkeeping.
//
// Queue semantics. Each session has a FIFO of `QueuedPromptRecord`
// entries (see `session/interaction.rs`). When the session is idle
// and a prompt comes in, we dispatch immediately; otherwise we append
// to the queue and drain it one turn at a time as the session
// transitions back to `Idle`. `dispatch_next_queued_turn` is the drain
// callback invoked by `finish_turn_ok` / `mark_turn_error` / similar
// Failed first-follow-up starts carry typed attempt identity to the
// delegations/followup_admission.rs settlement hook. Both the off-lock wrapper
// and direct locked callers must settle that error after releasing state.
// from `turn_lifecycle.rs`. Persisted mailbox and user queues without an
// interrupted turn remain dormant after process restart: the next user prompt,
// explicit resume, new inbound wake, or settled delegation/test-run wait
// behind dormant leading mail activates their drain. An interrupted
// eligible root instead gets one durable restart recovery opening, behind
// runnable mailbox wakes and ahead of ordinary saved work. Workflow-owned
// queue heads are different: delegation waits and orchestrator transitions
// already consumed their durable trigger before committing the queued prompt,
// so startup re-kicks those queue heads to preserve crash recovery. A user
// prompt ahead of a workflow prompt remains a strict FIFO barrier.
//
// Runtime reset. `record.runtime_reset_required` signals that the
// session's long-lived runtime handle must be torn down and respawned
// before the next turn. `start_turn_on_record` honors it for every
// local runtime family: Claude and ACP kill their dedicated handle;
// Codex detaches the logical session from its shared app-server handle.
// Each path clears protocol-specific pending interactions before the
// next turn attaches or spawns a fresh session runtime.
// A deferred Codex MCP config refresh uses that same next-turn detach path,
// while leaving the current turn's live approval recovery available.

use crate::acceptance::{
    EngramNamedRootContinuationKind, NamedRootContinuationDrainContext,
    NamedRootContinuationLockedGate, NamedRootContinuationOffLockStep,
    acceptance_evaluation_followup_admission_locked,
    engram_named_root_continuation_authority_unresolved_locked,
    engram_named_root_continuation_matches_local_locked,
    ensure_named_root_continuation_opening_binding_locked, record_settled_named_root_continuation,
};
use crate::acp::spawn_acp_runtime_with_environment;
use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch};
use crate::claude::{ClaudeRoleHookDelivery, spawn_claude_runtime_with_environment};
use crate::codex::owned_server::CodexServerOwnership;
use crate::codex::{CODEX_MODEL_DISCOVERY_TIMEOUT, spawn_codex_runtime_owned_by};
use crate::coordination::instructions::{
    InFlightSessionRoleNotice, PendingClaudeRoleHookTurn, format_session_role_notice,
};
use crate::delegation_mcp::TermalDelegationMcpStdioConfig;
use crate::delegations::{
    DELEGATION_NO_LONGER_STARTABLE_MESSAGE, QueuedFollowupStartFailure,
    annotate_queued_followup_start_failure, delegated_child_dispatch_is_blocked_locked,
    reserved_followup_is_admissible_locked, validate_delegation_followup_child_locked,
    worker_queued_followup_expanded_text,
};
use crate::engram::host_adapter::EngramControlWorkBinding;
use crate::engram::mcp_config::{
    EngramMcpRuntimeConfig, claude_runtime_needs_launch, engram_context_fence,
    engram_mcp_runtime_config_for_session_locked, is_local_root_claude_locked,
    session_is_acceptance_evaluator_child_locked, session_is_read_only_delegation_child_locked,
};
use crate::engram::named_root::mark_stale_other_claim_holders_unheld_locked;
use crate::engram::source::finish_engram_named_root_selection_locked;
use crate::engram::turn_checks::EngramHost;
use crate::engram::unadmitted::engram_opening_waits_for_predecessor;
use crate::federation::executor::{FederationExecutorLiveOwner, federation_executor_target_locked};
use crate::federation::link::FederationLinkState;
use crate::file_event_attribution::FileChangeTrackingLifetime;
#[cfg(test)]
use crate::mailbox_relay::TEST_MAILBOX_RELAY_AFTER_SEND_REVALIDATION;
use crate::mailbox_relay::{
    MailboxRelayDispatchAuthority, MailboxRelayDrainOwner, MailboxRelayWakeSegment,
    consume_mailbox_relay_hold, mailbox_relay_admission_held,
};
use crate::mailboxes::{mailbox_api_error, note_mailbox_continuation_boundary};
use crate::messages::{
    cached_message_index_on_record, global_message_index, push_message_on_record,
    session_message_count,
};
use crate::orchestrators::transitions::{
    build_orchestrator_destination_prompt, orchestrator_template_session_for_runtime_session,
};
use crate::project_environment::{
    AppliedProjectEnvironment, ProjectEnvironment, project_environment_for_session_locked,
};
use crate::prompt_queue::QueuedTurnOwner;
use crate::prompt_queue::clear_provider_capacity_retry;
#[cfg(test)]
use crate::prompt_queue::run_test_human_drain_capture_hook;
use crate::prompt_queue::{HumanIntakeGenerations, HumanPromptDrain, HumanPromptOwnerChanged};
use crate::prompt_queue::{HumanResumeOwner, ordinary_known_unpromoted_head};
use crate::prompt_queue::{
    PromptDeliveryDisposition, ProviderHandoffPrompt, mark_prompt_delivery_promoted,
    receipted_prompt_intent,
};
use crate::prompt_queue::{
    dispatch_queue_position, ordinary_queue_entry_is_runnable, ordinary_queue_position,
    session_resource_reset_in_progress,
};
use crate::prompt_queue::{queued_head_held_for_durability, queued_prompt_held_for_durability};
use crate::runtime::process_tree::RuntimeResetPreparation;
use crate::runtime::{
    AcpPromptCommand, ClaudePromptCommand, CodexPromptCommand, CodexRuntimeCommand,
    DispatchTurnResult, MailboxNotificationDelivery, PromptImageAttachment, TurnDispatch,
    codex_fast_service_tier_value,
};
#[cfg(test)]
use crate::session::TestAcpRuntimeOverride;
use crate::session::{
    AcpAgent, AcpRuntimeHandle, QueuedPromptRecord, QueuedPromptSource, RuntimeToken,
    SessionRuntime, prioritize_user_queued_prompts, queue_prompt_on_record_with_source,
    record_has_archived_codex_thread, sync_queue_metadata,
};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::turn::boot_deferral::{
    CompletedDedicatedResetProof, collect_reachable_boot_workflows_locked,
    decide_ordinary_reset_held_locked, displaced_mailbox_relay_matches,
    ordinary_queue_dispatch_is_held, rebind_captured_boot_workflow_on_ready_locked,
    record_boot_deferred_for_drain_locked, record_boot_deferred_owned_wake_locked,
    record_captured_boot_workflows_if_valid_locked, register_in_flight_boot_workflow_retry_locked,
};
#[cfg(test)]
use crate::turn::boot_deferral::{
    TEST_BEFORE_FRONT_RELAY_VALIDATION, TEST_BEFORE_ORDINARY_RUNTIME_RESET,
    TEST_BOOT_RESET_HELD_BOUNDARY,
};
use crate::turns::{
    default_claude_approval_mode, default_claude_effort, parse_prompt_image_attachments,
    prompt_preview_text, stamp_now,
};
use crate::wire::{
    Agent, ApiError, Author, DelegationRecord, DeltaEvent, GeminiApprovalMode, Message,
    MessageSource, PendingPrompt, SendMessageRequest, SessionLiveActivity, SessionStatus,
};
use anyhow::{Context, Result, anyhow, bail};
use std::sync::{Arc, mpsc};
use uuid::Uuid;

pub(crate) struct StartedTurn {
    pub(crate) dispatch: TurnDispatch,
    pub(crate) message_delta: StartedTurnMessageDelta,
}

pub(crate) enum CodexServiceTierPreparation {
    Ready(Option<String>),
    PendingStop,
    Superseded,
}

pub(crate) struct StartedTurnMessageDelta {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    pub(crate) message_index: usize,
    pub(crate) message_count: u32,
    pub(crate) message: Message,
    pub(crate) preview: String,
    pub(crate) status: SessionStatus,
    pub(crate) session_mutation_stamp: u64,
    pub(crate) session_seq: u64,
}

pub(crate) fn engram_context_runtime_prompt(context: &str, runtime_prompt: &str) -> String {
    format!("{}\n\n{runtime_prompt}", engram_context_fence(context))
}

pub(crate) struct StartedQueuedTurn {
    pub(crate) dispatch: TurnDispatch,
    pub(crate) queued: QueuedPromptRecord,
    pub(crate) is_named_root_continuation: bool,
    // Captured with the promoted attempt. A synchronous refusal can already
    // have replaced the native row and evicted its old receipt by return.
    pub(crate) is_native_wait: bool,
}

enum InnerQueuedTurnStep {
    Done(Option<StartedQueuedTurn>),
    ReenterHumanDrain(Option<QueuedDrainOwner>),
}

/// Dedicated Windows jobs need confirmed off-lock cleanup before reset.
pub(crate) fn claude_reset_needs_off_lock_cleanup(record: &SessionRecord) -> bool {
    #[cfg(windows)]
    {
        record.runtime_reset_required
            && matches!(&record.runtime, SessionRuntime::Claude(handle)
                if handle.process_tree.as_ref().is_some_and(|tree| !tree.is_confirmed()))
    }
    #[cfg(not(windows))]
    {
        let _ = record;
        false
    }
}

/// Adds transport context that a receiving agent cannot infer from its own
/// repository instructions. Peer sessions may live in entirely different
/// projects, so the prompt must explain both the context boundary and the
/// explicit MCP reply path. This is runtime-only: the transcript keeps the
/// original message plus its structured [`MessageSource`] attribution.
fn peer_message_runtime_prompt(prompt: &str, source: &MessageSource) -> String {
    let session_id = source.session_id.as_deref().unwrap_or("unknown");
    format!(
        "[TermAl cross-session message]\n\
From session: {:?} (`{}`)\n\
The sender may be working in a different repository. Do not assume it shares this session's repository instructions, tracker state, or skills.\n\
To reply to the sender, use the TermAl MCP tool `termal_send_to_session` with `sessionId` set to `{}`. A normal assistant reply stays only in this session and will not reach the sender.\n\n\
--- Message from {:?} ---\n\
{}",
        source.name, session_id, session_id, source.name, prompt
    )
}

impl AppState {
    /// Resolves an admitted Fast turn before any thread/turn request is queued.
    /// Discovery runs on the Fast delivery worker, never the shared stdout reader,
    /// and waits outside StateInner; its result belongs only to the same
    /// runtime and turn generation. Publishing capabilities never changes Fast
    /// authority or re-normalizes the admitted command's model/settings.
    pub(crate) fn prepare_codex_service_tier_off_lock(
        &self,
        session_id: &str,
        runtime_token: &RuntimeToken,
        active_turn_generation: u64,
        model: &str,
        service_tier: &Result<Option<String>>,
        sender: &mpsc::Sender<CodexRuntimeCommand>,
    ) -> Result<CodexServiceTierPreparation> {
        if let Ok(tier) = service_tier {
            return Ok(CodexServiceTierPreparation::Ready(tier.clone()));
        }
        let (response_tx, response_rx) = mpsc::channel();
        #[cfg(test)]
        let wait_without_timeout;
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            #[cfg(test)]
            {
                wait_without_timeout = inner.test_codex_model_discovery_wait_without_timeout;
            }
            let Some(record) = inner.sessions.iter().find(|record| {
                record.session.id == session_id
                    && record.runtime.matches_runtime_token(runtime_token)
                    && record.active_turn_generation == active_turn_generation
            }) else {
                return Ok(CodexServiceTierPreparation::Superseded);
            };
            if record.runtime_stop_in_progress {
                return Ok(CodexServiceTierPreparation::PendingStop);
            }
            if record.session.status != SessionStatus::Active {
                return Ok(CodexServiceTierPreparation::Superseded);
            }
            sender
                .send(CodexRuntimeCommand::RefreshModelList { response_tx })
                .context("failed to queue Codex model discovery; Fast remains enabled")?;
        }
        #[cfg(test)]
        let discovery_result = if wait_without_timeout {
            response_rx
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            response_rx.recv_timeout(CODEX_MODEL_DISCOVERY_TIMEOUT)
        };
        #[cfg(not(test))]
        let discovery_result = response_rx.recv_timeout(CODEX_MODEL_DISCOVERY_TIMEOUT);
        let refreshed = discovery_result
            .context("Codex model discovery did not return a result; Fast remains enabled")
            .and_then(|result| {
                result.map_err(|detail| {
                    anyhow!("Codex model discovery failed; Fast remains enabled: {detail}")
                })
            });

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(CodexServiceTierPreparation::Superseded);
        };
        let record = &inner.sessions[index];
        if !record.runtime.matches_runtime_token(runtime_token)
            || record.active_turn_generation != active_turn_generation
        {
            return Ok(CodexServiceTierPreparation::Superseded);
        }
        if record.runtime_stop_in_progress {
            return Ok(CodexServiceTierPreparation::PendingStop);
        }
        if record.session.status != SessionStatus::Active {
            return Ok(CodexServiceTierPreparation::Superseded);
        }
        let options = refreshed?;
        let resolved = codex_fast_service_tier_value(model, &options, true);
        if record.session.model_options != options {
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid")
                .session
                .model_options = options;
            self.commit_locked(&mut inner)?;
        }
        resolved.map(CodexServiceTierPreparation::Ready)
    }

    #[cfg(test)]
    pub(crate) fn install_test_acp_runtime_override(
        &self,
        agent: AcpAgent,
        runtime: AcpRuntimeHandle,
    ) {
        self.test_acp_runtime_overrides
            .lock()
            .expect("test ACP runtime overrides mutex poisoned")
            .push(TestAcpRuntimeOverride { agent, runtime });
    }

    #[cfg(test)]
    pub(crate) fn has_test_acp_runtime_override(&self, agent: AcpAgent) -> bool {
        self.test_acp_runtime_overrides
            .lock()
            .expect("test ACP runtime overrides mutex poisoned")
            .iter()
            .any(|override_runtime| override_runtime.agent == agent)
    }

    pub(crate) fn start_acp_runtime_for_turn(
        &self,
        session_id: String,
        workdir: String,
        agent: AcpAgent,
        gemini_approval_mode: Option<GeminiApprovalMode>,
        engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
        project_environment: &AppliedProjectEnvironment,
        read_only_git: bool,
        session_role: Option<&str>,
    ) -> Result<AcpRuntimeHandle> {
        #[cfg(test)]
        {
            let mut overrides = self
                .test_acp_runtime_overrides
                .lock()
                .expect("test ACP runtime overrides mutex poisoned");
            if let Some(index) = overrides
                .iter()
                .position(|override_runtime| override_runtime.agent == agent)
            {
                return Ok(overrides.remove(index).runtime);
            }
        }

        spawn_acp_runtime_with_environment(
            self.clone(),
            session_id,
            workdir,
            agent,
            gemini_approval_mode,
            engram_mcp,
            project_environment,
            read_only_git,
            session_role,
        )
    }

    pub(crate) fn publish_started_turn_message_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: StartedTurnMessageDelta,
    ) {
        // Promotion can use a message-only commit. Publish the uncertain
        // handoff before a runtime receipt can identify the actual turn.
        if inner
            .indexed_session(&delta.session_id)
            .and_then(|i| inner.sessions[i].prompt_deliveries.get(&delta.message_id))
            .is_some_and(|d| d.wait_resume.is_some())
        {
            self.publish_session_waits_for_sessions_locked(
                inner,
                std::iter::once(delta.session_id.clone()),
            );
        }
        self.publish_delta_locked(
            &inner,
            DeltaEvent::MessageCreated {
                revision,
                session_id: delta.session_id,
                message_id: delta.message_id,
                message_index: delta.message_index,
                message_count: delta.message_count,
                message: delta.message,
                preview: delta.preview,
                status: delta.status,
                session_queue: None,
                session_mutation_stamp: Some(delta.session_mutation_stamp),
                session_seq: Some(delta.session_seq),
                body_seq_epoch: Some(self.server_instance_id.clone()),
            },
        );
    }

    /// Promotes the current queue head while the caller still owns the state
    /// lock. Keeping selection, turn start, and removal in one critical
    /// section prevents a concurrent sender or lifecycle drain from stealing
    /// the prompt between a queue commit and its dispatch.
    pub(crate) fn start_next_queued_turn_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        allow_blocked_dispatch: bool,
    ) -> Result<Option<StartedTurn>> {
        self.start_next_queued_turn_with_engram_locked(
            inner,
            index,
            allow_blocked_dispatch,
            None,
            None,
        )
    }

    fn start_next_queued_turn_with_engram_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        allow_blocked_dispatch: bool,
        checked_engram_mcp: Option<Option<EngramMcpRuntimeConfig>>,
        validated_named_root_continuation: Option<(&str, &EngramControlWorkBinding)>,
    ) -> Result<Option<StartedTurn>> {
        let record = &inner.sessions[index];
        if ordinary_queue_dispatch_is_held(inner, record, allow_blocked_dispatch) {
            if !inner.boot_queue_predecessors_ready_for_session(&record.session.id)
                && !allow_blocked_dispatch
                && let Some(head) = ordinary_queue_position(record)
                    .and_then(|position| record.queued_prompts.get(position))
                && head.source != QueuedPromptSource::Human
                && !record
                    .engram
                    .named_root_continuations
                    .contains_key(&head.pending_prompt.id)
                && !queued_prompt_held_for_durability(record, head)
            {
                let head_id = head.pending_prompt.id.clone();
                let requeue = crate::turn::queue_has_orphaned_workflow_locked(inner, record);
                record_boot_deferred_owned_wake_locked(
                    inner, index, &head_id, None, false, None, requeue,
                );
            }
            return Ok(None);
        }
        let Some(position) = ordinary_queue_position(record) else {
            return Ok(None);
        };
        let queued = record.queued_prompts[position].clone();
        if record.session.agent == Agent::Codex
            && if allow_blocked_dispatch {
                self.codex_account.check_dispatch().is_err()
            } else {
                self.codex_account
                    .workflow_dispatch_is_held(record, &queued, None)
            }
        {
            return Ok(None);
        }
        // Human sends retain their off-lock reset and exact selected owner.
        // Named-root acceptance continuations require off-lock claim and
        // sighting-wait revalidation before promotion.
        let continuation = record
            .engram
            .named_root_continuations
            .get(&queued.pending_prompt.id)
            .cloned();
        let validated_continuation_binding =
            match (&continuation, validated_named_root_continuation) {
                (Some(_), Some((validated_id, binding)))
                    if validated_id == queued.pending_prompt.id.as_str() =>
                {
                    Some(binding)
                }
                (Some(_), _) => return Ok(None),
                (None, _) => None,
            };
        if let (Some(cont), Some(binding)) = (&continuation, validated_continuation_binding) {
            if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id)
                || !engram_named_root_continuation_matches_local_locked(
                    inner,
                    &inner.sessions[index].session.id,
                    cont,
                )
                || engram_named_root_continuation_authority_unresolved_locked(inner, cont)
                || binding.work_id != cont.work_id
                || binding.claim_id != cont.claim_id
                || binding.claim_fence != cont.claim_fence
            {
                return Ok(None);
            }
        }
        if queued.source == QueuedPromptSource::Human
            || queued_prompt_held_for_durability(&inner.sessions[index], &queued)
            || !self.prompt_delivery_gate_locked(inner, index, &queued.pending_prompt.id, true)
        {
            return Ok(None);
        }
        let session_id = inner.sessions[index].session.id.clone();
        let engram_mcp = checked_engram_mcp
            .unwrap_or_else(|| engram_mcp_runtime_config_for_session_locked(inner, &session_id));
        let host_mcp_servers_only =
            session_is_acceptance_evaluator_child_locked(inner, &session_id);
        let host_shutdown = self.shutdown_signal_tx.borrow();
        if *host_shutdown {
            return Ok(None);
        }
        let previous_continuation_opening = if let (Some(cont), Some(binding)) =
            (&continuation, validated_continuation_binding)
        {
            let previous = (
                inner.sessions[index].engram.work_binding.clone(),
                inner.sessions[index].engram.named_root.clone(),
                inner.sessions[index].engram.unheld_work_binding.clone(),
                inner.sessions[index]
                    .engram
                    .pending_naming_selection
                    .clone(),
            );
            if !ensure_named_root_continuation_opening_binding_locked(inner, index, cont, binding) {
                return Ok(None);
            }
            Some(previous)
        } else {
            None
        };
        let read_only_git = session_is_read_only_delegation_child_locked(inner, &session_id);
        let project_environment = project_environment_for_session_locked(inner, &session_id);
        let expanded_prompt =
            worker_queued_followup_expanded_text(inner, &session_id, &queued.pending_prompt);
        let resume_pause_epoch = inner.sessions[index]
            .orchestrator_auto_dispatch_blocked
            .then_some(inner.sessions[index].auto_dispatch_pause_epoch);
        let mut started = match self.start_turn_on_record_with_environment(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            queued.pending_prompt.id.clone(),
            queued.pending_prompt.text.clone(),
            queued.attachments.clone(),
            expanded_prompt,
            queued.pending_prompt.source.clone(),
            engram_mcp,
            host_mcp_servers_only,
            project_environment,
            read_only_git,
        ) {
            Ok(started) => started,
            Err(error) => {
                if let Some((
                    previous_binding,
                    previous_root,
                    previous_unheld,
                    previous_selection,
                )) = previous_continuation_opening
                {
                    inner.sessions[index].engram.work_binding = previous_binding;
                    inner.sessions[index].engram.named_root = previous_root;
                    inner.sessions[index].engram.unheld_work_binding = previous_unheld;
                    inner.sessions[index].engram.pending_naming_selection = previous_selection;
                }
                return Err(annotate_queued_followup_start_failure(
                    inner,
                    index,
                    anyhow!("failed to dispatch queued prompt: {}", error.message),
                ));
            }
        };
        drop(host_shutdown);
        if continuation.is_some() {
            inner.sessions[index]
                .engram
                .non_requeueable_named_root_receipts
                .insert(queued.pending_prompt.id.clone());
        }
        EngramHost::turn_started(inner, index);
        inner.stamp_session_at_index(index);
        let active_roots = &inner.engram_work_source_roots;
        let record = &mut inner.sessions[index];
        mark_prompt_delivery_promoted(
            record,
            &queued,
            &mut started.dispatch,
            &started.message_delta.message_id,
            &self.server_instance_id,
        );
        if queued.engram_bind.is_some()
            || queued.engram_evaluate.is_some()
            || queued.engram_interrupted
            || queued.engram_waiting
        {
            // Keep the original stored record as history after its own newly
            // proven-unsent content runs once. It cannot be selected again.
            let entry = &mut record.queued_prompts[position];
            entry.engram_ordinary_handoff = true;
            entry.promoted_message_index = Some(started.message_delta.message_index);
        } else {
            record.queued_prompts.remove(position);
        }
        if let (Some(cont), Some(binding)) = (continuation, validated_continuation_binding) {
            if cont.kind == EngramNamedRootContinuationKind::SettleSighting {
                record_settled_named_root_continuation(
                    &mut record.engram.settled_named_root_continuations,
                    active_roots,
                    cont.settled_key(),
                );
            }
            // Save what actually opened under this lock, before naming or
            // provider preparation can refresh the session binding again.
            // With runtime observations off, there is only the opening's
            // installed binding.
            let opening_binding = record
                .engram
                .unadmitted_active_turn
                .as_ref()
                .filter(|trace| trace.generation == record.active_turn_generation)
                .and_then(|trace| trace.opening_root.as_ref())
                .map(|opening| &opening.binding)
                .or_else(|| record.engram.active_cached_work_binding())
                .filter(|opening| *opening == binding)
                .cloned();
            started
                .dispatch
                .set_named_root_continuation(cont, opening_binding, resume_pause_epoch);
        }
        record.sync_promoted_queue();
        started.message_delta.session_mutation_stamp = record.mutation_stamp;
        Ok(Some(started))
    }

    /// Kicks off a turn against the given `SessionRecord`, spawning or
    /// reusing the agent runtime as needed and returning the
    /// [`TurnDispatch`] that the caller wires into the runtime.
    ///
    /// This is the inner routine used once a caller has already located
    /// the record and decided that *this specific session* should run
    /// a new turn right now. Responsibilities:
    ///
    /// - Reject remote-proxy records (they have to go through the
    ///   remote backend — see `remote/routes.rs`).
    /// - Honor `record.runtime_reset_required` for Claude, Codex, and ACP:
    ///   kill or detach the existing handle, clear pending interactions,
    ///   and force a fresh session runtime on this turn.
    /// - Route to the right spawn helper based on `record.session.agent`:
    ///   `spawn_claude_runtime_with_environment`,
    ///   `spawn_codex_runtime_owned_by` (a delegation child's own
    ///   app-server, otherwise the profile's shared one, see
    ///   [`Self::shared_codex_runtime_for`]), or
    ///   `spawn_acp_runtime_with_environment`.
    /// - Stamp `active_turn_start_message_count` so SSE deltas can later
    ///   attribute subsequent messages to this turn.
    /// - Route expanded prompts (slash-command expansions) separately
    ///   from the user-visible `prompt` so the UI still shows the raw
    ///   command but the runtime sees the expanded text.
    ///
    /// Returns a [`TurnDispatch`] bundling the runtime handle + a
    /// RuntimeToken the caller stores on the record for the `_if_matches`
    /// guard path later.
    ///
    /// Every caller must call `EngramHost::turn_started` once this succeeds
    /// (it needs the whole state, which this record-level helper does not
    /// hold): it forgets the commands of the session's earlier turn and marks
    /// another session's open Engram checks in its worktree as overlapped.
    pub(crate) fn start_turn_on_record_with_environment(
        &self,
        record: &mut SessionRecord,
        message_id: String,
        prompt: String,
        attachments: Vec<PromptImageAttachment>,
        expanded_prompt: Option<String>,
        source: Option<MessageSource>,
        engram_mcp: Option<EngramMcpRuntimeConfig>,
        host_mcp_servers_only: bool,
        project_environment: ProjectEnvironment,
        read_only_git: bool,
    ) -> std::result::Result<StartedTurn, ApiError> {
        if record.session.agent == Agent::Codex {
            self.codex_account.check_dispatch()?;
        }
        if record.runtime_stop_in_progress {
            return Err(ApiError::conflict("session is stopping"));
        }
        if record.dedicated_predecessor_pending() {
            return Err(ApiError::conflict(
                "previous runtime cleanup remains pending",
            ));
        }
        if let Some(detail) = record.runtime.dedicated_cleanup_failure() {
            return Err(ApiError::conflict(format!(
                "{detail}; Stop or Delete must finish cleanup before a new turn"
            )));
        }
        match record.remote_proxy_identity() {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(ApiError::internal(
                    "remote proxy sessions must dispatch through the remote backend",
                ));
            }
            Err(err) => {
                return Err(ApiError::internal(format!(
                    "session has invalid remote proxy identity: {err:#}"
                )));
            }
        }

        if crate::prompt_queue::wait_delivery::quarantined_wait(record) {
            return Err(ApiError::conflict(
                "Claude reset must settle the previous wait before starting a turn",
            ));
        }
        let message_attachments = attachments
            .iter()
            .map(|attachment| attachment.metadata.clone())
            .collect::<Vec<_>>();
        record.active_turn_generation = record.active_turn_generation.wrapping_add(1).max(1);
        record.orphan_error_recovery_eligible = false;
        // A failure kind belongs to the turn that reported it.
        record.turn_failure_kind = None;
        // A later ordinary turn is a new interruption owner. Keep the marker
        // while its recovery prompt is active or still queued; a restart of
        // that recovery must not mint a second wake for the original turn.
        if record.restart_recovery.as_ref().is_some_and(|recovery| {
            recovery.prompt_id.as_deref() != Some(message_id.as_str())
                && !record.queued_prompts.iter().any(|queued| {
                    Some(queued.pending_prompt.id.as_str()) == recovery.prompt_id.as_deref()
                })
        }) {
            record.restart_recovery = None;
        }
        let active_turn_generation = record.active_turn_generation;
        // A successor never inherits the previous opening's presentation.
        record.active_turn_start_message_count = Some(record.session.messages.len());
        let expanded_prompt = expanded_prompt
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != prompt)
            .map(str::to_owned);
        let runtime_prompt = expanded_prompt.clone().unwrap_or_else(|| prompt.clone());
        let runtime_prompt = if source
            .as_ref()
            .is_some_and(|source| source.is_peer_batch() || source.is_mailbox())
        {
            runtime_prompt
        } else {
            source
                .as_ref()
                .map(|source| peer_message_runtime_prompt(&runtime_prompt, source))
                .unwrap_or(runtime_prompt)
        };
        // A check an earlier turn left live with no end reported is closed
        // with outcome Unknown here, before the host line below is composed,
        // so this very prompt tells the holder (`EngramHost`).
        EngramHost::turn_prompt_composing(record);
        // A one-time host line about the session's own role on the first turn
        // (when set) or on the next turn after a live role set/update/clear.
        // Cleared/updated only once the runtime accepts this prompt
        // (`acknowledge_session_role_notice_delivery`). Skip Claude leading
        // slash commands so native `/...` commands stay intact.
        let root_session_role = (!record.hidden
            && record.is_local_session()
            && record.session.parent_delegation_id.is_none())
        .then(|| record.session.role.clone());
        let is_claude_slash_prompt =
            record.session.agent == Agent::Claude && runtime_prompt.trim_start().starts_with('/');
        let role_notice_inline = root_session_role.is_some() && !is_claude_slash_prompt;
        let role_notice_via_claude_hook = root_session_role.is_some() && is_claude_slash_prompt;
        let runtime_will_reset = record.runtime_reset_required
            || (record.session.agent == Agent::Codex && record.codex_mcp_config_refresh_pending);
        let (effective_delivered, effective_compaction_refresh) = if runtime_will_reset {
            if record.external_session_id.is_some() {
                (
                    record
                        .session_role_notice
                        .effective_delivered_for_resumed_runtime(),
                    true,
                )
            } else {
                (None, false)
            }
        } else {
            (
                record.session_role_notice.delivered_role.as_ref(),
                record.session_role_notice.compaction_refresh_pending,
            )
        };
        let role_notice_line = if root_session_role.is_some() {
            format_session_role_notice(
                effective_delivered,
                record.session.role.as_deref(),
                effective_compaction_refresh,
            )
        } else {
            None
        };
        let pending_role_delivery = if role_notice_inline {
            Some(InFlightSessionRoleNotice {
                role: record.session.role.clone(),
                turn_generation: active_turn_generation,
                compaction_epoch: record.session_role_notice.compaction_epoch,
                previous_delivered_role: effective_delivered.cloned(),
                previous_compaction_refresh_pending: effective_compaction_refresh,
            })
        } else {
            None
        };
        let pending_claude_hook_turn = if role_notice_via_claude_hook {
            let needs_baseline = effective_delivered.is_none() || effective_compaction_refresh;
            if role_notice_line.is_some() || needs_baseline {
                Some(PendingClaudeRoleHookTurn {
                    turn_generation: active_turn_generation,
                    notice: role_notice_line.clone(),
                    delivery: ClaudeRoleHookDelivery {
                        role: record.session.role.clone(),
                        turn_generation: active_turn_generation,
                        compaction_epoch: record.session_role_notice.compaction_epoch,
                        previous_delivered_role: effective_delivered.cloned(),
                        previous_compaction_refresh_pending: effective_compaction_refresh,
                    },
                })
            } else {
                None
            }
        } else {
            None
        };
        let runtime_prompt = if role_notice_inline {
            match role_notice_line {
                Some(line) => format!("{line}\n\n{runtime_prompt}"),
                None => runtime_prompt,
            }
        } else {
            runtime_prompt
        };
        // A one-time host line about where the agent's turns on claimed work
        // are measured (`engram/source/roots.rs`): after the context fence
        // when one is delivered, before the prompt. It is cleared only once the
        // runtime accepts this prompt, and only if it is still the line this
        // prompt carried (`acknowledge_engram_source_root_line_delivery`), so a
        // dispatch refused or deferred after this point keeps it for the next,
        // and a line set meanwhile is not lost.
        let runtime_prompt = match record.engram.pending_source_root_line.as_deref() {
            Some(line) => {
                let runtime_prompt = format!("{line}\n\n{runtime_prompt}");
                record.engram.source_root_line_delivery =
                    Some((line.to_owned(), active_turn_generation));
                runtime_prompt
            }
            None => {
                record.engram.source_root_line_delivery = None;
                runtime_prompt
            }
        };
        let runtime_prompt = match record.engram.pending_context_nudge.as_deref() {
            Some(context) => {
                record.engram.context_nudge_delivery_generation =
                    Some(record.engram.context_nudge_generation);
                record.engram.context_nudge_delivery_turn_generation = Some(active_turn_generation);
                engram_context_runtime_prompt(context, &runtime_prompt)
            }
            None => {
                record.engram.context_nudge_delivery_generation = None;
                record.engram.context_nudge_delivery_turn_generation = None;
                runtime_prompt
            }
        };
        let mailbox_notification = source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .map(|mailbox| MailboxNotificationDelivery {
                mailbox_id: mailbox.mailbox_id.clone(),
                session_id: record.session.id.clone(),
                through_sequence: mailbox.sequence,
                typed_test_request: record.queued_prompts.iter().any(|queued| {
                    queued.pending_prompt.id == message_id
                        && queued.source == QueuedPromptSource::TypedMailbox
                }),
            });
        record.active_turn_mailbox_notification = mailbox_notification.clone();
        let dispatch = match record.session.agent {
            Agent::Claude => {
                if record.runtime_reset_required {
                    if let SessionRuntime::Claude(handle) = &record.runtime {
                        handle.kill_for_locked_reset().map_err(|err| {
                            ApiError::internal(format!(
                                "failed to restart Claude session runtime: {err:#}"
                            ))
                        })?;
                    }
                    record.clear_runtime();
                    record.pending_claude_approvals.clear();
                    record.pending_claude_user_inputs.clear();
                    record.clear_runtime_reset();
                }

                let handle = match &record.runtime {
                    SessionRuntime::Claude(handle) => handle.clone(),
                    SessionRuntime::Codex(_) => {
                        return Err(ApiError::internal(
                            "unexpected Codex runtime attached to Claude session",
                        ));
                    }
                    SessionRuntime::Acp(_) => {
                        return Err(ApiError::internal(
                            "unexpected ACP runtime attached to Claude session",
                        ));
                    }
                    SessionRuntime::None => {
                        let delegation_mcp_config = self
                            .termal_delegation_mcp_claude_config_json_with_engram(
                                &record.session.id,
                                engram_mcp.as_ref().map(|config| &config.stdio),
                            )
                            .map_err(|err| {
                                ApiError::internal(format!(
                                    "failed to build Claude delegation MCP config: {err:#}"
                                ))
                            })?;
                        let applied = AppliedProjectEnvironment {
                            values: project_environment.clone(),
                        };
                        let handle = spawn_claude_runtime_with_environment(
                            self.clone(),
                            record.session.id.clone(),
                            record.session.workdir.clone(),
                            record.session.model.clone(),
                            record
                                .session
                                .claude_approval_mode
                                .unwrap_or_else(default_claude_approval_mode),
                            record
                                .session
                                .claude_effort
                                .unwrap_or_else(default_claude_effort),
                            record.external_session_id.clone(),
                            delegation_mcp_config,
                            engram_mcp.as_ref().map(|config| &config.stdio),
                            host_mcp_servers_only,
                            None,
                            &applied,
                            read_only_git,
                            root_session_role.as_ref().map(|role| role.as_deref()),
                        )
                        .map_err(|err| {
                            ApiError::internal(format!(
                                "failed to start persistent Claude session: {err:#}"
                            ))
                        })?;
                        record.runtime = SessionRuntime::Claude(handle.clone());
                        record.project_environment = applied;
                        record.register_dedicated_runtime();
                        record.engram_mcp_installed = engram_mcp.map(|config| config.installed);
                        handle
                    }
                };

                TurnDispatch::PersistentClaude {
                    human_prompt_id: None,
                    federation_handoff: None,
                    active_turn_generation,
                    opening_prompt: None,
                    command: ClaudePromptCommand {
                        attachments: attachments.clone(),
                        replay_generation: Uuid::new_v4().to_string(),
                        text: runtime_prompt.clone(),
                        turn_generation: active_turn_generation,
                    },
                    mailbox_notification: mailbox_notification.clone(),
                    runtime_token: record
                        .runtime
                        .runtime_token()
                        .expect("dispatched Claude turn must retain its runtime token"),
                    sender: handle.input_tx,
                    session_id: record.session.id.clone(),
                }
            }
            Agent::Codex => {
                if record.runtime_reset_required || record.codex_mcp_config_refresh_pending {
                    if let SessionRuntime::Codex(handle) = &record.runtime {
                        if let Some(shared_session) = &handle.shared_session {
                            shared_session.detach();
                        } else {
                            handle.kill().map_err(|err| {
                                ApiError::internal(format!(
                                    "failed to restart Codex session runtime: {err:#}"
                                ))
                            })?;
                        }
                    }
                    record.clear_runtime();
                    record.pending_codex_approvals.clear();
                    record.pending_codex_user_inputs.clear();
                    record.pending_codex_mcp_elicitations.clear();
                    record.pending_codex_app_requests.clear();
                    record.clear_runtime_reset();
                }

                let handle = match &record.runtime {
                    SessionRuntime::Codex(handle) => handle.clone(),
                    SessionRuntime::Claude(_) => {
                        return Err(ApiError::internal(
                            "unexpected Claude runtime attached to Codex session",
                        ));
                    }
                    SessionRuntime::Acp(_) => {
                        return Err(ApiError::internal(
                            "unexpected ACP runtime attached to Codex session",
                        ));
                    }
                    SessionRuntime::None => {
                        let profile = record.shared_codex_profile();
                        let handle = spawn_codex_runtime_owned_by(
                            self.clone(),
                            record.session.id.clone(),
                            record.session.workdir.clone(),
                            profile,
                            CodexServerOwnership::of_record(record),
                        )
                        .map_err(|err| {
                            ApiError::internal(format!(
                                "failed to start persistent Codex session: {err:#}"
                            ))
                        })?;
                        record.runtime = SessionRuntime::Codex(handle.clone());
                        record.attach_to_shared_codex_profile(profile);
                        handle
                    }
                };

                TurnDispatch::PersistentCodex {
                    human_prompt_id: None,
                    federation_handoff: None,
                    active_turn_generation,
                    opening_prompt: None,
                    service_tier: codex_fast_service_tier_value(
                        &record.session.model,
                        &record.session.model_options,
                        record.session.codex_fast_mode,
                    ),
                    command: CodexPromptCommand {
                        active_turn_generation,
                        approval_policy: record.codex_approval_policy,
                        attachments,
                        cwd: record.session.workdir.clone(),
                        model: record.session.model.clone(),
                        prompt: runtime_prompt.to_owned(),
                        reasoning_effort: record.codex_reasoning_effort,
                        // Resolved off the state lock before runtime delivery.
                        service_tier: None,
                        resume_thread_id: record.external_session_id.clone(),
                        sandbox_mode: record.codex_sandbox_mode,
                        // A receipted promotion sets it (prompt_delivery.rs).
                        delivery_receipt: None,
                    },
                    mailbox_notification: mailbox_notification.clone(),
                    runtime_token: record
                        .runtime
                        .runtime_token()
                        .expect("dispatched Codex turn must retain its runtime token"),
                    sender: handle.input_tx,
                    session_id: record.session.id.clone(),
                }
            }
            agent @ (Agent::Cursor | Agent::Gemini | Agent::OpenCode | Agent::Kimi) => {
                if !attachments.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "{} sessions do not support image attachments yet",
                        agent.name()
                    )));
                }

                if record.runtime_reset_required {
                    if let SessionRuntime::Acp(handle) = &record.runtime {
                        handle.kill_for_locked_reset().map_err(|err| {
                            ApiError::internal(format!(
                                "failed to restart {} session runtime: {err:#}",
                                agent.name()
                            ))
                        })?;
                    }
                    record.clear_runtime();
                    record.pending_acp_approvals.clear();
                    record.pending_acp_approval_order.clear();
                    record.clear_runtime_reset();
                }

                let expected_acp_agent = agent
                    .acp_runtime()
                    .ok_or_else(|| ApiError::internal("missing ACP runtime config"))?;
                let handle = match &record.runtime {
                    SessionRuntime::Acp(handle) if handle.agent == expected_acp_agent => {
                        handle.clone()
                    }
                    SessionRuntime::Acp(_) => {
                        return Err(ApiError::internal(
                            "unexpected ACP runtime attached to session",
                        ));
                    }
                    SessionRuntime::Claude(_) => {
                        return Err(ApiError::internal(
                            "unexpected Claude runtime attached to ACP session",
                        ));
                    }
                    SessionRuntime::Codex(_) => {
                        return Err(ApiError::internal(
                            "unexpected Codex runtime attached to ACP session",
                        ));
                    }
                    SessionRuntime::None => {
                        let applied = AppliedProjectEnvironment {
                            values: project_environment.clone(),
                        };
                        let handle = self
                            .start_acp_runtime_for_turn(
                                record.session.id.clone(),
                                record.session.workdir.clone(),
                                expected_acp_agent,
                                record.session.gemini_approval_mode,
                                engram_mcp.as_ref().map(|config| &config.stdio),
                                &applied,
                                read_only_git,
                                root_session_role.as_ref().and_then(|role| role.as_deref()),
                            )
                            .map_err(|err| {
                                ApiError::internal(format!(
                                    "failed to start persistent {} session: {err:#}",
                                    agent.name()
                                ))
                            })?;
                        record.runtime = SessionRuntime::Acp(handle.clone());
                        record.project_environment = applied;
                        record.register_dedicated_runtime();
                        record.engram_mcp_installed =
                            engram_mcp.as_ref().map(|config| config.installed.clone());
                        handle
                    }
                };

                TurnDispatch::PersistentAcp {
                    human_prompt_id: None,
                    federation_handoff: None,
                    active_turn_generation,
                    opening_prompt: None,
                    command: AcpPromptCommand {
                        cwd: record.session.workdir.clone(),
                        cursor_mode: record.session.cursor_mode,
                        model: record
                            .session
                            .opencode_model
                            .clone()
                            .unwrap_or_else(|| record.session.model.clone()),
                        opencode_effort: record.session.opencode_effort.clone(),
                        opencode_mode: record.session.opencode_mode.clone(),
                        prompt: runtime_prompt.to_owned(),
                        resume_session_id: record.external_session_id.clone(),
                    },
                    mailbox_notification,
                    runtime_token: record
                        .runtime
                        .runtime_token()
                        .expect("dispatched ACP turn must retain its runtime token"),
                    sender: handle.input_tx,
                    session_id: record.session.id.clone(),
                    turn_lifecycle: handle.turn_lifecycle,
                }
            }
        };

        record.session_role_notice.in_flight = pending_role_delivery.map(|mut pending| {
            pending.compaction_epoch = record.session_role_notice.compaction_epoch;
            pending
        });
        record.session_role_notice.pending_claude_hook_turn =
            pending_claude_hook_turn.map(|mut hook_turn| {
                hook_turn.delivery.compaction_epoch = record.session_role_notice.compaction_epoch;
                hook_turn
            });
        // A continuation promoted by Resume keeps the selected pause until
        // its provider enqueue succeeds.
        if !record
            .engram
            .named_root_continuations
            .contains_key(&message_id)
        {
            record.set_auto_dispatch_blocked(false);
        }
        record.active_turn_file_changes.clear();
        record.active_turn_file_change_grace_deadline = None;
        let observation_source = record
            .queued_prompts
            .iter()
            .find(|head| head.pending_prompt.id == message_id)
            .map(|head| head.source)
            .unwrap_or(if source.as_ref().is_some_and(MessageSource::is_mailbox) {
                QueuedPromptSource::Mailbox
            } else {
                QueuedPromptSource::User
            });
        let message = Message::Text {
            attachments: message_attachments.clone(),
            id: message_id.clone(),
            timestamp: stamp_now(),
            author: Author::You,
            text: prompt.clone(),
            expanded_text: expanded_prompt,
            source,
        };
        let previous_promotion = record
            .queued_prompts
            .iter()
            .find(|queued| queued.pending_prompt.id == message_id)
            .and_then(|queued| queued.promoted_message_index);
        let message_index = previous_promotion.unwrap_or_else(|| {
            let local_index = cached_message_index_on_record(record, &message_id)
                .unwrap_or_else(|| push_message_on_record(record, message.clone()));
            global_message_index(record, local_index)
        });
        record.file_change_tracking = Some(Arc::new(FileChangeTrackingLifetime::new(Some((
            message_id.clone(),
            message_index,
        )))));
        if let Some(queued) = record
            .queued_prompts
            .front_mut()
            .filter(|queued| queued.pending_prompt.id == message_id)
        {
            queued.promoted_message_index = Some(message_index);
            queued.promotion_disposition_known = true;
        }
        record.session.live_activity = Some(SessionLiveActivity {
            prompt: prompt.clone(),
            command: None,
            command_status: None,
        });
        record.session.status = SessionStatus::Active;
        record.session.preview = prompt_preview_text(&prompt, &message_attachments);
        record.provider_handoff_observations.prepared = Some(ProviderHandoffPrompt {
            prompt_id: message_id.clone(),
            source: observation_source,
            turn_generation: active_turn_generation,
        });
        let session_seq = record.next_body_delta_seq(&message_id);
        let message_delta = StartedTurnMessageDelta {
            session_id: record.session.id.clone(),
            message_id,
            message_index,
            message_count: session_message_count(record),
            message,
            preview: record.session.preview.clone(),
            status: record.session.status,
            session_mutation_stamp: record.mutation_stamp,
            session_seq,
        };

        Ok(StartedTurn {
            dispatch,
            message_delta,
        })
    }

    /// Test wrapper around [`Self::dispatch_orphaned_workflow_prompts_returning_attempted`].
    #[cfg(test)]
    pub(crate) fn dispatch_orphaned_workflow_prompts(&self) {
        let _ = self.dispatch_orphaned_workflow_prompts_returning_attempted();
    }

    /// Re-kicks committed workflow prompts whose owning session landed back at
    /// [`SessionStatus::Idle`] before delivery, or retained
    /// [`SessionStatus::Error`] after a previous boot handoff was rejected, and
    /// returns the session IDs attempted.
    ///
    /// Delegation-wait resumes and orchestrator transitions both queue prompts
    /// with [`QueuedPromptSource::Orchestrator`] after consuming their durable
    /// trigger. A crash between that commit and runtime delivery would otherwise
    /// strand the workflow permanently. Ordinary user prompts remain a strict
    /// FIFO barrier because restart is not their activation event. Boot-recovered
    /// mailbox wakes may precede the workflow prompt because recovery inserts
    /// them at the queue front; in that mixed case the already-committed workflow
    /// activation drains the mailbox wake first without overtaking it. An eligible
    /// interrupted root has a separate durable restart recovery opening ahead of
    /// ordinary saved work; its ACK may activate the preceding mailbox wakes.
    pub(crate) fn dispatch_orphaned_workflow_prompts_returning_attempted(
        &self,
    ) -> std::collections::HashSet<String> {
        let session_ids: Vec<String> = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .sessions
                .iter()
                .filter(|record| {
                    inner.boot_queue_predecessors_ready_for_session(&record.session.id)
                        && crate::turn::session_can_cold_orphan_recover_workflow(record)
                        && crate::turn::queue_has_orphaned_workflow_locked(&inner, record)
                })
                .map(|record| record.session.id.clone())
                .collect()
        };

        let mut attempted = std::collections::HashSet::new();
        for session_id in session_ids {
            match self.start_orphaned_workflow_turn(&session_id) {
                Ok(Some(started)) => {
                    attempted.insert(session_id.clone());
                    self.deliver_boot_workflow_turn_dispatch(&session_id, started);
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!(
                        "startup> failed dispatching orphaned workflow prompt for `{session_id}`: {err:#}"
                    );
                }
            }
        }
        attempted
    }

    /// Re-kicks a committed orphaned workflow prompt for one specific session
    /// after its per-session `AllUnreadAfterBoot` retry succeeds, reusing the
    /// exact validation and attempt-tracking semantics of
    /// [`Self::dispatch_orphaned_workflow_prompts_returning_attempted`] without
    /// scanning unrelated sessions.
    pub(crate) fn dispatch_orphaned_workflow_prompt_for_session(
        &self,
        session_id: &str,
    ) -> std::collections::HashSet<String> {
        let eligible = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_session_index(session_id).is_some_and(|index| {
                let record = &inner.sessions[index];
                inner.boot_queue_predecessors_ready_for_session(&record.session.id)
                    && crate::turn::session_can_cold_orphan_recover_workflow(record)
                    && crate::turn::queue_has_orphaned_workflow_locked(&inner, record)
            })
        };
        let mut attempted = std::collections::HashSet::new();
        if !eligible {
            return attempted;
        }
        match self.start_orphaned_workflow_turn(session_id) {
            Ok(Some(started)) => {
                attempted.insert(session_id.to_owned());
                self.deliver_boot_workflow_turn_dispatch(session_id, started);
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "startup> failed dispatching orphaned workflow prompt for `{session_id}`: {err:#}"
                );
            }
        }
        attempted
    }

    /// Atomically revalidates and promotes one queue head that is owned by a
    /// committed workflow activation.
    ///
    /// The preliminary scan in
    /// [`Self::dispatch_orphaned_workflow_prompts_returning_attempted`] is
    /// only an optimization. Queue shape, status, runtime ownership, and prompt
    /// promotion are checked together under the state lock here so a concurrent
    /// activation cannot turn the startup pass into a second live dispatch.
    pub(crate) fn start_orphaned_workflow_turn(
        &self,
        session_id: &str,
    ) -> Result<Option<StartedQueuedTurn>> {
        if let Err(err) = self.reconcile_never_woken_mailbox_notifications_for_session(session_id) {
            eprintln!(
                "mailbox> failed reconciling notifications before workflow recovery for `{session_id}`: {err:#}"
            );
        }
        if let Err(error) = self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id) {
            return consume_mailbox_relay_hold(Err(error));
        }

        self.start_next_queued_turn_off_lock(session_id, false, true)
    }

    /// Restores a workflow prompt whose runtime channel rejected the boot
    /// handoff. The new message id prevents the eventual retry from duplicating
    /// the failed turn's transcript id, while `push_front` preserves the
    /// workflow's original ordering ahead of prompts queued concurrently.
    #[cfg(test)]
    pub(crate) fn requeue_rejected_orphaned_workflow_prompt(
        &self,
        session_id: &str,
        queued: QueuedPromptRecord,
    ) -> Result<()> {
        self.requeue_rejected_workflow_prompt(session_id, queued, false)
    }

    fn requeue_rejected_workflow_prompt(
        &self,
        session_id: &str,
        mut queued: QueuedPromptRecord,
        recovery_only: bool,
    ) -> Result<()> {
        if queued.source != QueuedPromptSource::Orchestrator {
            return Ok(());
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        // Revalidate the producer's identity with the queue mutation: a later
        // turn may already have replaced or cleared the recovery marker.
        if recovery_only
            && !inner.sessions[index]
                .restart_recovery
                .as_ref()
                .is_some_and(|recovery| {
                    recovery.prompt_id.as_deref() == Some(queued.pending_prompt.id.as_str())
                })
        {
            return Ok(());
        }
        // A receipted prompt comes back only under a new prompt id held for a
        // new durability acknowledgement (prompt_delivery.rs).
        if inner.sessions[index]
            .prompt_deliveries
            .get(&queued.pending_prompt.id)
            .is_some_and(|delivery| delivery.disposition == PromptDeliveryDisposition::Rejected)
        {
            drop(inner);
            self.requeue_rejected_prompt_delivery_at(session_id, &queued.pending_prompt.id, true)?;
            return Ok(());
        }
        let previous_prompt_id = queued.pending_prompt.id.clone();
        queued.pending_prompt.id = inner.next_message_id();
        queued.pending_prompt.timestamp = stamp_now();
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.remap_restart_recovery_prompt(&previous_prompt_id, &queued.pending_prompt.id);
        record.queued_prompts.push_front(queued);
        record.sync_queue_layout();
        self.commit_locked(&mut inner)?;
        Ok(())
    }

    /// Makes one bounded retry when a stale runtime rejects a boot-recovered
    /// mailbox wake that is gating an already-committed workflow activation.
    ///
    /// Rejection clears the dead runtime, records the failed turn, and restores
    /// the exact mailbox wake at the queue front. Without a retry, the session
    /// remains `Error` and the durable workflow prompt behind that wake has no
    /// remaining activation event. This helper deliberately retries only this
    /// mixed Mailbox -> Orchestrator shape and only once; another rejection
    /// remains visible for a user or later restart instead of recursively
    /// respawning a broken runtime.
    pub(super) fn retry_orphaned_workflow_after_rejected_mailbox_wake(
        &self,
        guard: crate::turn::BootLeadingMailboxRetryGuard,
    ) {
        let session_id = guard.session_id.as_str();
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !guard.matches_locked(&inner) {
                return;
            }
        }
        if let Err(err) = self.reconcile_never_woken_mailbox_notifications_for_session(session_id) {
            eprintln!(
                "mailbox> failed reconciling notifications before guarded boot mailbox retry for `{session_id}`: {err:#}"
            );
        }
        if let Err(error) = self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id) {
            if let Err(err) = consume_mailbox_relay_hold::<()>(Err(error)) {
                eprintln!(
                    "startup> failed revalidating mailbox wakeups before guarded boot mailbox retry for `{session_id}`: {err:#}"
                );
            }
            return;
        }
        let owner = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            guard.capture_owner_locked(&inner)
        };
        let Some(owner) = owner else {
            return;
        };
        match self.start_next_queued_turn_off_lock_for_owner(
            session_id,
            false,
            true,
            Some(QueuedDrainOwner::Activation(owner)),
        ) {
            Ok(Some(started)) => {
                {
                    let mut inner = self.inner.lock().expect("state mutex poisoned");
                    if !started.is_native_wait {
                        register_in_flight_boot_workflow_retry_locked(
                            &mut inner,
                            session_id,
                            &started.queued,
                            started.is_named_root_continuation,
                            started.dispatch.active_turn_generation(),
                            false,
                        );
                    }
                }
                match deliver_turn_dispatch(self, started.dispatch) {
                    TurnDispatchDeliveryOutcome::Rejected(err) => {
                        eprintln!(
                            "startup> failed retrying recovered mailbox wake before orphaned workflow for `{session_id}`: {}",
                            err.message
                        );
                    }
                    TurnDispatchDeliveryOutcome::Held { error: Some(error) } => eprintln!(
                        "startup> retained recovered mailbox/workflow prompt for `{session_id}` after uncertain persistence: {}",
                        error.message
                    ),
                    TurnDispatchDeliveryOutcome::Delivered
                    | TurnDispatchDeliveryOutcome::Scheduled
                    | TurnDispatchDeliveryOutcome::Held { error: None }
                    | TurnDispatchDeliveryOutcome::Superseded => {}
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "startup> failed preparing recovered mailbox wake retry before orphaned workflow for `{session_id}`: {err:#}"
                );
            }
        }
    }

    /// Pops the front of the session's queued-prompt FIFO and
    /// dispatches it when the session is idle.
    ///
    /// Called from every path that transitions a session to `Idle`:
    /// `finish_turn_ok`, `mark_turn_error`, `handle_runtime_exit`, and
    /// the approval-submission paths that unblock a turn. It is also
    /// used by explicit post-restart activation paths and selective
    /// workflow crash recovery. Guards:
    ///
    /// - Does nothing if the queue is empty.
    /// - Respects `orchestrator_auto_dispatch_blocked` so orchestrator
    ///   parents can manually gate when queued turns run.
    ///
    /// On success, promotes the queue head to an active turn and calls
    /// [`Self::dispatch_turn`] to actually hand it to the agent runner.
    pub(crate) fn dispatch_next_queued_turn(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
    ) -> Result<Option<TurnDispatch>> {
        Ok(self
            .dispatch_next_queued_turn_with_prompt(session_id, allow_blocked_dispatch)?
            .map(|started| started.dispatch))
    }

    /// A queued recovery rejected before send stays owned by its persisted
    /// marker. All other prompts and uncertain/accepted handoffs keep their
    /// existing outcome; restoration never recursively drains the queue.
    pub(crate) fn deliver_queued_turn_dispatch(
        &self,
        started: StartedQueuedTurn,
    ) -> TurnDispatchDeliveryOutcome {
        let session_id = started.dispatch.session_id().to_owned();
        let outcome = deliver_turn_dispatch(self, started.dispatch);
        if matches!(&outcome, TurnDispatchDeliveryOutcome::Rejected(_))
            && !started.is_named_root_continuation
            && !started.is_native_wait
        {
            if let Err(error) =
                self.requeue_rejected_workflow_prompt(&session_id, started.queued, true)
            {
                eprintln!(
                    "restart recovery> failed restoring rejected opening for `{session_id}`: {error:#}"
                );
            }
        }
        outcome
    }

    /// Keeps the prompt actually admitted after mailbox revalidation, so a
    /// Resume can report a delivery hold against that prompt's identity.
    pub(crate) fn dispatch_next_queued_turn_with_prompt(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
    ) -> Result<Option<StartedQueuedTurn>> {
        if let Err(err) = self.reconcile_never_woken_mailbox_notifications_for_session(session_id) {
            eprintln!(
                "mailbox> failed reconciling notifications before queue drain for `{session_id}`: {err:#}"
            );
        }
        if let Err(error) = self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id) {
            return consume_mailbox_relay_hold(Err(error));
        }
        self.start_next_queued_turn_off_lock(session_id, allow_blocked_dispatch, false)
    }

    pub(crate) fn dispatch_next_queued_turn_for_mailbox_relay(
        &self,
        session_id: &str,
        owner: MailboxRelayDrainOwner,
    ) -> Result<Option<TurnDispatch>> {
        self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id)?;
        Ok(self
            .start_next_queued_turn_off_lock_for_owner(
                session_id,
                false,
                false,
                Some(QueuedDrainOwner::MailboxRelay(owner)),
            )?
            .map(|started| started.dispatch))
    }

    pub(crate) fn dispatch_next_queued_turn_for_displaced_mailbox_relay(
        &self,
        session_id: &str,
        head: QueuedTurnOwner,
        carrier: MailboxRelayDrainOwner,
    ) -> Result<Option<TurnDispatch>> {
        self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id)?;
        Ok(self
            .start_next_queued_turn_off_lock_for_owner(
                session_id,
                false,
                false,
                Some(QueuedDrainOwner::DisplacedMailboxRelay { head, carrier }),
            )?
            .map(|started| started.dispatch))
    }

    pub(crate) fn dispatch_next_queued_turn_for_federation_wake(
        &self,
        session_id: &str,
        owner: FederationExecutorLiveOwner,
    ) -> Result<Option<TurnDispatch>> {
        self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id)?;
        Ok(self
            .start_next_queued_turn_off_lock_for_owner(
                session_id,
                false,
                false,
                Some(QueuedDrainOwner::FederationWake(owner)),
            )?
            .map(|started| started.dispatch))
    }

    pub(crate) fn dispatch_next_queued_turn_for_activation(
        &self,
        session_id: &str,
        owner: QueuedTurnOwner,
    ) -> Result<Option<TurnDispatch>> {
        Ok(self
            .dispatch_next_queued_turn_for_activation_with_prompt(session_id, owner)?
            .map(|started| started.dispatch))
    }

    pub(crate) fn dispatch_next_queued_turn_for_activation_with_prompt(
        &self,
        session_id: &str,
        owner: QueuedTurnOwner,
    ) -> Result<Option<StartedQueuedTurn>> {
        self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id)?;
        self.start_next_queued_turn_off_lock_for_owner(
            session_id,
            false,
            false,
            Some(QueuedDrainOwner::Activation(owner)),
        )
    }

    pub(crate) fn resume_codex_account_workflow(&self, session_id: &str, owner: QueuedDrainOwner) {
        let result = (|| -> Result<()> {
            self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id)?;
            if let Some(started) = self.start_next_queued_turn_off_lock_for_owner(
                session_id,
                false,
                false,
                Some(owner),
            )? {
                let _ = deliver_turn_dispatch(self, started.dispatch);
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("codex account> could not resume workflow for `{session_id}`: {error:#}");
        }
    }

    /// An explicit Resume bound to the queue head its caller checked (a held
    /// delegation's retained prompt): it bypasses the paused queue only for
    /// `owner`, so a successor exposed by a concurrent cancellation is never
    /// admitted in its place.
    pub(crate) fn dispatch_next_queued_turn_for_resume(
        &self,
        session_id: &str,
        owner: QueuedTurnOwner,
    ) -> Result<Option<TurnDispatch>> {
        Ok(self
            .dispatch_next_queued_turn_for_resume_with_prompt(
                session_id,
                owner,
                QueuedResumeIntent::Continuation,
            )?
            .map(|started| started.dispatch))
    }

    pub(crate) fn dispatch_next_queued_turn_for_resume_with_prompt(
        &self,
        session_id: &str,
        queue: QueuedTurnOwner,
        intent: QueuedResumeIntent,
    ) -> Result<Option<StartedQueuedTurn>> {
        if let Err(err) = self.reconcile_never_woken_mailbox_notifications_for_session(session_id) {
            eprintln!(
                "mailbox> failed reconciling notifications before the bound resume for                  `{session_id}`: {err:#}"
            );
        }
        self.revalidate_queued_mailbox_wakeups_before_dispatch(session_id)?;
        self.start_next_queued_turn_off_lock_for_owner(
            session_id,
            true,
            false,
            Some(QueuedDrainOwner::Resume { queue, intent }),
        )
    }

    /// Evaluates and promotes one stable queue head. The prompt snapshot and
    /// generation are captured under the state mutex; all Engram work happens
    /// after releasing it; the same queue head/generation is then revalidated
    /// before `start_turn_on_record` mutates the session.
    pub(crate) fn start_next_queued_turn_off_lock(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
        orphaned_workflow_only: bool,
    ) -> Result<Option<StartedQueuedTurn>> {
        self.start_next_queued_turn_off_lock_for_owner(
            session_id,
            allow_blocked_dispatch,
            orphaned_workflow_only,
            None,
        )
    }

    /// `start_next_queued_turn_off_lock`; with an `owner`, the paused-queue
    /// bypass is that owner's alone.
    pub(crate) fn start_next_queued_turn_off_lock_for_owner(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
        orphaned_workflow_only: bool,
        owner: Option<QueuedDrainOwner>,
    ) -> Result<Option<StartedQueuedTurn>> {
        self.start_next_queued_turn_off_lock_for_owner_inner(
            session_id,
            allow_blocked_dispatch,
            orphaned_workflow_only,
            owner,
            false,
            None,
        )
    }

    /// Variant reserved for carrier-bound recapture loops that actually consume
    /// `OrdinaryQueueOwnerChanged::completed_reset_stop_generation` (or a
    /// completed-reset proof reported via `completed_reset_out`) on Windows
    /// dedicated resets.
    pub(crate) fn start_next_queued_turn_off_lock_for_rebindable_owner(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
        orphaned_workflow_only: bool,
        owner: Option<QueuedDrainOwner>,
        completed_reset_out: &mut Option<CompletedDedicatedResetProof>,
    ) -> Result<Option<StartedQueuedTurn>> {
        self.start_next_queued_turn_off_lock_for_owner_inner(
            session_id,
            allow_blocked_dispatch,
            orphaned_workflow_only,
            owner,
            true,
            Some(completed_reset_out),
        )
    }

    fn start_next_queued_turn_off_lock_for_owner_inner(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
        orphaned_workflow_only: bool,
        mut owner: Option<QueuedDrainOwner>,
        allow_completed_reset_rebind: bool,
        mut completed_reset_out: Option<&mut Option<CompletedDedicatedResetProof>>,
    ) -> Result<Option<StartedQueuedTurn>> {
        if !orphaned_workflow_only && self.prepare_wait_drain(session_id, owner.as_ref())? {
            return Ok(None);
        }
        loop {
            if let Some(
                QueuedDrainOwner::Resume {
                    queue: expected, ..
                }
                | QueuedDrainOwner::Activation(expected),
            ) = &owner
            {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if inner.find_session_index(session_id).is_none_or(|index| {
                    !expected.matches_with_withdrawal_barriers(&inner, &inner.sessions[index])
                }) {
                    return Ok(None);
                }
            }
            if let Some(QueuedDrainOwner::FederationWake(live)) = &owner {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if inner.find_session_index(session_id).is_none_or(|index| {
                    !live.matches(&inner.sessions[index])
                        || (inner.boot_queue_predecessors_ready_for_session(session_id)
                            && federation_executor_target_locked(&inner, &live.operation).is_err())
                }) {
                    return Ok(None);
                }
            }
            let mut selected_human = None;
            let human_owner = match owner.as_ref() {
                None => true,
                Some(
                    QueuedDrainOwner::Resume { queue: owner, .. }
                    | QueuedDrainOwner::Activation(owner),
                ) => {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    inner.find_session_index(session_id).is_some_and(|index| {
                        let record = &inner.sessions[index];
                        let eligible = owner.matches(record)
                            && dispatch_queue_position(&inner, index)
                                .and_then(|position| record.queued_prompts.get(position))
                                .is_some_and(|head| head.source == QueuedPromptSource::Human);
                        if eligible {
                            selected_human = HumanResumeOwner::capture(record, owner.clone());
                        }
                        selected_human.is_some()
                    })
                }
                _ => false,
            };
            if human_owner && !orphaned_workflow_only {
                #[cfg(test)]
                let _drain_completion = selected_human
                    .as_ref()
                    .and_then(|_| run_test_human_drain_capture_hook(self, session_id));
                // Ordinary/peer Send also uses allow_blocked_dispatch for its own
                // legacy queue policy. It is not an explicit Human Resume. Only
                // the exact receipted Resume owner may carry that pause bypass;
                // explicit Human UI actions call their own promotion path.
                let human_resume = allow_blocked_dispatch
                    && matches!(owner.as_ref(), Some(QueuedDrainOwner::Resume { .. }));
                let intake = match owner.as_ref() {
                    Some(QueuedDrainOwner::Resume {
                        intent: QueuedResumeIntent::HumanSend(intake),
                        ..
                    }) => Some(*intake),
                    _ => None,
                };
                let drained = self.start_human_queued_turn_owned(
                    session_id,
                    human_resume,
                    selected_human.as_mut(),
                    intake,
                );
                let drained = match drained {
                    Err(error)
                        if selected_human.is_some()
                            && error.downcast_ref::<HumanPromptOwnerChanged>().is_some() =>
                    {
                        return Ok(None);
                    }
                    other => other?,
                };
                match drained {
                    HumanPromptDrain::Started(started) => return Ok(Some(started)),
                    HumanPromptDrain::Held => return Ok(None),
                    HumanPromptDrain::Absent => {}
                }
            }
            if let Some(QueuedDrainOwner::DisplacedMailboxRelay { head, carrier }) = &owner {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if inner.find_session_index(session_id).is_none_or(|index| {
                    let record = &inner.sessions[index];
                    !displaced_mailbox_relay_matches(record, head, carrier)
                        || record.orchestrator_auto_dispatch_blocked
                        || matches!(
                            record.session.status,
                            SessionStatus::Active
                                | SessionStatus::Approval
                                | SessionStatus::Stopping
                        )
                        || record.runtime_stop_in_progress
                        || session_resource_reset_in_progress(&inner, record)
                }) {
                    return Ok(None);
                }
            }
            if let Some(QueuedDrainOwner::Activation(owner)) = &owner {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if inner.find_session_index(session_id).is_none_or(|index| {
                    let record = &inner.sessions[index];
                    !owner.matches(record)
                        || record.orchestrator_auto_dispatch_blocked
                        || matches!(
                            record.session.status,
                            SessionStatus::Active
                                | SessionStatus::Approval
                                | SessionStatus::Stopping
                        )
                        || record.runtime_stop_in_progress
                        || session_resource_reset_in_progress(&inner, record)
                }) {
                    return Ok(None);
                }
            }
            // Where the session writes, for the overlap marks its turn start
            // makes under the lock.
            self.engram_host().turn_starting(session_id);
            let step = match self.start_next_queued_turn_inner_step_off_lock(
                session_id,
                allow_blocked_dispatch,
                orphaned_workflow_only,
                owner,
                allow_completed_reset_rebind,
                completed_reset_out.as_deref_mut(),
            ) {
                Ok(InnerQueuedTurnStep::ReenterHumanDrain(next_owner)) => {
                    owner = next_owner;
                    continue;
                }
                Ok(InnerQueuedTurnStep::Done(started)) => Ok(started),
                Err(error) => Err(error),
            };
            let result = self.settle_unstarted_queued_turn(consume_mailbox_relay_hold(step));
            // A promotion that started nothing may have left a delegation child
            // held (a failed promotion, a parked queued admission); a started turn
            // reaches the delivery path, which refreshes it there.
            if !matches!(result, Ok(Some(_))) {
                self.sync_delegation_attempt_for_child_session(session_id);
            }
            return result;
        }
    }

    fn settle_unstarted_queued_turn(
        &self,
        result: Result<Option<StartedQueuedTurn>>,
    ) -> Result<Option<StartedQueuedTurn>> {
        if let Err(error) = &result {
            if let Some(failure) = error.downcast_ref::<QueuedFollowupStartFailure>() {
                if let Err(cleanup) =
                    self.settle_queued_followup_start_failure(failure, &format!("{error:#}"))
                {
                    return Err(anyhow!(
                        "{error:#}; failed to settle queued follow-up: {cleanup:#}"
                    ));
                }
            }
        }
        result
    }

    // Direct dispatch already committed the enqueue before promoting its head.
    // A failed second commit must restore that durable queue even when the
    // original follow-up request (and its reservation) has long since returned.
    pub(crate) fn start_and_commit_queued_dispatch_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        followup: Option<&DelegationRecord>,
        prompt_id: &str,
    ) -> Result<Option<(u64, StartedTurn)>> {
        let Some(position) = ordinary_queue_position(&inner.sessions[index]) else {
            return Ok(None);
        };
        let queued = inner.sessions[index].queued_prompts[position].clone();
        if queued.source == QueuedPromptSource::Human
            || inner.sessions[index]
                .engram
                .named_root_continuations
                .contains_key(&queued.pending_prompt.id)
        {
            return Ok(None);
        }
        // A head held for its durability acknowledgement keeps the queue,
        // and the prompt just committed behind it, queued; the
        // acknowledgement dispatches them (queued_prompt_durability.rs).
        if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id)
            || engram_opening_waits_for_predecessor(&inner.sessions[index])
            || queued_head_held_for_durability(&inner.sessions[index])
        {
            if !inner.boot_queue_predecessors_ready_for_session(&inner.sessions[index].session.id)
                && !queued_head_held_for_durability(&inner.sessions[index])
            {
                let allow_pause_override = inner.sessions[index].orchestrator_auto_dispatch_blocked;
                record_boot_deferred_owned_wake_locked(
                    inner,
                    index,
                    prompt_id,
                    None,
                    allow_pause_override,
                    None,
                    false,
                );
            }
            return Ok(None);
        }
        let snapshot = inner.sessions[index].capture_queue_promotion_snapshot();
        let receipted_head = inner.sessions[index]
            .prompt_deliveries
            .contains_key(&queued.pending_prompt.id);
        let Some(started) = self
            .start_next_queued_turn_locked(inner, index, true)
            .context("failed to start queued turn")?
        else {
            // A receipted head waits for its write-ahead hand-off record, and
            // the queue with it: the caller wakes the ordinary drain once the
            // lock is released, which begins that record, and its
            // acknowledgement dispatches them (prompt_delivery.rs).
            if receipted_head {
                return Ok(None);
            }
            return Err(anyhow!("queued prompt disappeared before dispatch"));
        };
        let session_id = inner.sessions[index].session.id.clone();
        match self.commit_followup_prompt_locked_for_session(
            inner,
            followup,
            prompt_id,
            false,
            Some(&session_id),
        ) {
            Ok(revision) => {
                finish_engram_named_root_selection_locked(inner, index);
                inner
                    .wait_behind_predecessor_wakes
                    .retain(|_, target| target.session_id != session_id);
                Ok(Some((revision, started)))
            }
            Err(error) => {
                // A live follow-up admission has its own failure owner. For
                // ordinary dispatch restore first, so the typed settlement
                // still recognizes the exact not-yet-delivered attempt.
                if followup.is_none() {
                    inner
                        .session_mut_by_index(index)
                        .expect("validated session")
                        .restore_queue_promotion(
                            snapshot,
                            queued,
                            &started.message_delta.message_id,
                        );
                    // commit_persisted_delta_locked consumed this revision
                    // before its synchronous fallback failed. Persist the
                    // restored record without consuming another revision, then
                    // publish that projection so clients do not remain on the
                    // provisional Active/transcript state.
                    let restore_error = self.persist_internal_locked(&inner).err();
                    self.publish_state_locked(&inner);
                    let error = match restore_error {
                        Some(restore_error) => anyhow!(
                            "{error:#}; failed to persist restored queued promotion: {restore_error:#}"
                        ),
                        None => error,
                    };
                    return Err(annotate_queued_followup_start_failure(
                        inner,
                        index,
                        error.context("failed to persist the promoted queue head"),
                    ));
                }
                Err(error)
            }
        }
    }

    // Implementation detail: all callers use the wrapper above so tagged
    // delegation failures are settled before returning to queue drainers.
    #[cfg(test)]
    pub(crate) fn start_next_queued_turn_inner_off_lock(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
        orphaned_workflow_only: bool,
        owner: Option<QueuedDrainOwner>,
    ) -> Result<Option<StartedQueuedTurn>> {
        match self.start_next_queued_turn_inner_step_off_lock(
            session_id,
            allow_blocked_dispatch,
            orphaned_workflow_only,
            owner,
            false,
            None,
        )? {
            InnerQueuedTurnStep::Done(started) => Ok(started),
            InnerQueuedTurnStep::ReenterHumanDrain(_) => Ok(None),
        }
    }

    fn start_next_queued_turn_inner_step_off_lock(
        &self,
        session_id: &str,
        allow_blocked_dispatch: bool,
        orphaned_workflow_only: bool,
        mut owner: Option<QueuedDrainOwner>,
        allow_completed_reset_rebind: bool,
        mut completed_reset_out: Option<&mut Option<CompletedDedicatedResetProof>>,
    ) -> Result<InnerQueuedTurnStep> {
        // Only an automatic, non-bypassing drain treats an existing hold as
        // a successful no-op. Explicit owners keep their original errors.
        let automatic_queue = (owner.is_none() && !allow_blocked_dispatch).then_some(false);
        let (mut automatic_owner, automatic_reachable_workflows) = match automatic_queue {
            Some(_) => {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner
                    .find_session_index(session_id)
                    .map(|index| {
                        let record = &inner.sessions[index];
                        // Snapshot reachable workflows for pre-readiness drains
                        // and cold-boot orphaned-workflow passes so steady-state
                        // post-boot drains do not hash queue backlogs while
                        // boot recovery can still rebind once if a leading
                        // mailbox wake changes before reset or promotion.
                        let workflows = if !inner
                            .boot_queue_predecessors_ready_for_session(&record.session.id)
                            || orphaned_workflow_only
                        {
                            collect_reachable_boot_workflows_locked(record)
                        } else {
                            Vec::new()
                        };
                        (QueuedTurnOwner::capture(record), workflows)
                    })
                    .unwrap_or((None, Vec::new()))
            }
            None => (None, Vec::new()),
        };
        let resume_intent = match &owner {
            Some(QueuedDrainOwner::Resume { intent, .. }) => Some(*intent),
            _ => None,
        };
        let had_activation_owner = matches!(&owner, Some(QueuedDrainOwner::Activation(_)));
        let had_non_human_owner = matches!(
            &owner,
            Some(
                QueuedDrainOwner::FederationWake(_)
                    | QueuedDrainOwner::MailboxRelay(_)
                    | QueuedDrainOwner::DisplacedMailboxRelay { .. }
            )
        );
        let mut retried_reset_hold = false;
        let mut used_workflow_rebind = false;
        loop {
            let ordinary_owner = match owner.as_mut() {
                Some(
                    QueuedDrainOwner::Resume { queue: owner, .. }
                    | QueuedDrainOwner::Activation(owner)
                    | QueuedDrainOwner::DisplacedMailboxRelay { head: owner, .. },
                ) => Some(owner),
                _ => automatic_owner.as_mut(),
            };
            let prev_stop_generation = ordinary_owner.as_ref().map(|owner| owner.stop_generation);
            #[cfg(test)]
            if let Some(hook) =
                TEST_BEFORE_ORDINARY_RUNTIME_RESET.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            let reset_prep = self.prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock(
                session_id,
                ordinary_owner,
                automatic_queue,
                resume_intent,
                allow_completed_reset_rebind,
            )?;
            if matches!(reset_prep, RuntimeResetPreparation::Ready)
                && let Some(prev) = prev_stop_generation
                && let Some(updated_owner) = match owner.as_ref() {
                    Some(
                        QueuedDrainOwner::Resume { queue: owner, .. }
                        | QueuedDrainOwner::Activation(owner)
                        | QueuedDrainOwner::DisplacedMailboxRelay { head: owner, .. },
                    ) => Some(owner),
                    _ => automatic_owner.as_ref(),
                }
                && updated_owner.stop_generation > prev
                && let Some(out) = completed_reset_out.as_deref_mut()
            {
                *out = Some(CompletedDedicatedResetProof {
                    stop_generation: updated_owner.stop_generation,
                    expected_runtime_config: updated_owner.expected_runtime_config.clone(),
                    displaced_receipted_wait_owner: updated_owner
                        .displaced_receipted_wait_owner
                        .clone(),
                });
            }
            if matches!(reset_prep, RuntimeResetPreparation::Held) {
                #[cfg(test)]
                if let Some(hook) =
                    TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| slot.borrow_mut().take())
                {
                    hook();
                }
                let retry_reset_hold = {
                    let mut inner = self.inner.lock().expect("state mutex poisoned");
                    decide_ordinary_reset_held_locked(
                        &mut inner,
                        session_id,
                        orphaned_workflow_only,
                        allow_blocked_dispatch,
                        resume_intent,
                        owner.as_ref(),
                        &mut automatic_owner,
                        &automatic_reachable_workflows,
                        retried_reset_hold,
                        &mut used_workflow_rebind,
                    )
                };
                if retry_reset_hold {
                    retried_reset_hold = true;
                    continue;
                }
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            break;
        }
        let mut activation_owner = match &owner {
            Some(QueuedDrainOwner::Activation(owner)) => Some(owner.clone()),
            _ => None,
        };
        let live_owner = match &owner {
            Some(QueuedDrainOwner::FederationWake(owner)) => Some(owner.clone()),
            _ => None,
        };
        let relay_owner = match &owner {
            Some(QueuedDrainOwner::MailboxRelay(owner)) => Some(owner.clone()),
            _ => None,
        };
        let displaced_relay_owner = match &owner {
            Some(QueuedDrainOwner::DisplacedMailboxRelay { head, carrier }) => {
                Some((head.clone(), carrier.clone()))
            }
            _ => None,
        };
        let explicit_human = matches!(
            resume_intent,
            Some(QueuedResumeIntent::HumanResume | QueuedResumeIntent::HumanSend(_))
        );
        let mut bypass_owner = match owner {
            Some(QueuedDrainOwner::Resume { queue, .. }) => Some(queue),
            Some(_) => None,
            None => allow_blocked_dispatch
                .then(|| {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    inner
                        .find_session_index(session_id)
                        .and_then(|index| QueuedTurnOwner::capture(&inner.sessions[index]))
                })
                .flatten(),
        };
        let explicit_claude = if explicit_human {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return Ok(InnerQueuedTurnStep::Done(None));
            };
            let record = &inner.sessions[index];
            if !bypass_owner
                .as_ref()
                .is_some_and(|owner| owner.matches_with_withdrawal_barriers(&inner, record))
            {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            is_local_root_claude_locked(&inner, index)
                && ordinary_queue_position(record).is_some_and(|position| {
                    ordinary_known_unpromoted_head(record, &record.queued_prompts[position])
                })
        } else {
            false
        };
        let mut engram_declaration = if explicit_claude {
            self.prepare_engram_declaration_for_claude_launch_off_lock(session_id)
        } else {
            // Preserve the shared declaration refresh for ordinary drains.
            self.refresh_engram_project_declaration_for_session_off_lock(session_id);
            self.schedule_engram_context_nudge(session_id);
            None
        };
        let mut rechecked_launch = false;
        let mut validated_continuation: Option<(String, EngramControlWorkBinding)> = None;
        // Context is advisory. Only already available local context is composed
        // into this prompt; no refresh or ownership wait precedes enqueue.
        loop {
            let relay_authority = self
                .prepare_front_mailbox_relay_authority(session_id)
                .map_err(|error| mailbox_relay_admission_held(error.message))?;
            let carrier_relay_authority = if let Some((head, carrier)) = &displaced_relay_owner {
                let notification = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    let Some(index) = inner.find_session_index(session_id) else {
                        return Ok(InnerQueuedTurnStep::Done(None));
                    };
                    let record = &inner.sessions[index];
                    if !displaced_mailbox_relay_matches(record, head, carrier) {
                        return Ok(InnerQueuedTurnStep::Done(None));
                    }
                    let Some(queued) = record.queued_prompts.iter().find(|queued| {
                        queued.pending_prompt.id == carrier.queue.prompt_id
                            && receipted_prompt_intent(queued) == carrier.queue.intent
                            && ordinary_queue_entry_is_runnable(record, queued)
                    }) else {
                        return Ok(InnerQueuedTurnStep::Done(None));
                    };
                    MailboxNotificationDelivery {
                        session_id: session_id.to_owned(),
                        mailbox_id: carrier.mailbox.clone(),
                        through_sequence: carrier.sequence,
                        typed_test_request: queued.source == QueuedPromptSource::TypedMailbox,
                    }
                };
                Some(
                    self.prepare_mailbox_relay_dispatch_authority(&notification)
                        .map_err(|error| mailbox_relay_admission_held(error.message))?
                        .ok_or_else(|| {
                            mailbox_relay_admission_held(
                                "native relay carrier authority missing".to_owned(),
                            )
                        })?,
                )
            } else {
                None
            };
            let _relay_links = lock_relay_authority_links(
                relay_authority.as_ref().map(|(_, authority)| authority),
                carrier_relay_authority.as_ref(),
            )
            .map_err(mailbox_relay_admission_held)?;
            #[cfg(test)]
            if let Some(hook) =
                TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return Ok(InnerQueuedTurnStep::Done(None));
            };
            if let Err(error) = self.validate_front_mailbox_relay_authority_locked(
                &inner,
                session_id,
                relay_authority.as_ref(),
            ) {
                if automatic_queue.is_some()
                    && let Some(auto_owner) = automatic_owner.as_ref()
                    && !auto_owner.matches(&inner.sessions[index])
                {
                    if !inner.boot_queue_predecessors_ready_for_session(session_id) {
                        record_captured_boot_workflows_if_valid_locked(
                            &mut inner,
                            index,
                            auto_owner,
                            &automatic_reachable_workflows,
                            orphaned_workflow_only,
                        );
                        return Ok(InnerQueuedTurnStep::Done(None));
                    }
                    if !used_workflow_rebind
                        && let Some(rebound) = rebind_captured_boot_workflow_on_ready_locked(
                            &inner,
                            index,
                            auto_owner,
                            &automatic_reachable_workflows,
                            orphaned_workflow_only,
                            allow_blocked_dispatch,
                        )
                    {
                        automatic_owner = Some(rebound);
                        used_workflow_rebind = true;
                        drop(inner);
                        drop(_relay_links);
                        continue;
                    }
                }
                return Err(mailbox_relay_admission_held(error.message));
            }
            if let Some((head, carrier)) = &displaced_relay_owner {
                if !displaced_mailbox_relay_matches(&inner.sessions[index], head, carrier) {
                    return Ok(InnerQueuedTurnStep::Done(None));
                }
                if let Some(authority) = carrier_relay_authority.as_ref() {
                    authority
                        .validate_locked(&inner)
                        .map_err(|error| mailbox_relay_admission_held(error.message))?;
                }
            }
            if live_owner.as_ref().is_some_and(|owner| {
                !owner.matches(&inner.sessions[index])
                    || (inner.boot_queue_predecessors_ready_for_session(session_id)
                        && federation_executor_target_locked(&inner, &owner.operation).is_err())
            }) {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            if relay_owner
                .as_ref()
                .is_some_and(|owner| !owner.matches(&inner.sessions[index]))
            {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            if activation_owner.as_ref().is_some_and(|owner| {
                !owner.matches_with_withdrawal_barriers(&inner, &inner.sessions[index])
            }) {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            if automatic_owner
                .as_ref()
                .is_some_and(|owner| !owner.matches(&inner.sessions[index]))
            {
                if let Some(auto_owner) = automatic_owner.as_ref() {
                    if !inner.boot_queue_predecessors_ready_for_session(session_id) {
                        record_captured_boot_workflows_if_valid_locked(
                            &mut inner,
                            index,
                            auto_owner,
                            &automatic_reachable_workflows,
                            orphaned_workflow_only,
                        );
                    } else if !used_workflow_rebind
                        && let Some(rebound) = rebind_captured_boot_workflow_on_ready_locked(
                            &inner,
                            index,
                            auto_owner,
                            &automatic_reachable_workflows,
                            orphaned_workflow_only,
                            allow_blocked_dispatch,
                        )
                    {
                        automatic_owner = Some(rebound);
                        used_workflow_rebind = true;
                        drop(inner);
                        drop(_relay_links);
                        continue;
                    }
                }
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            if bypass_owner.as_ref().is_some_and(|owner| {
                !owner.matches_with_withdrawal_barriers(&inner, &inner.sessions[index])
            }) || (allow_blocked_dispatch && bypass_owner.is_none())
            {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            let record = &inner.sessions[index];
            if ordinary_queue_dispatch_is_held(&inner, record, allow_blocked_dispatch) {
                if !inner.boot_queue_predecessors_ready_for_session(&record.session.id) {
                    record_boot_deferred_for_drain_locked(
                        &mut inner,
                        index,
                        orphaned_workflow_only,
                        allow_blocked_dispatch,
                        resume_intent,
                        bypass_owner.as_ref(),
                        activation_owner.as_ref(),
                        relay_owner
                            .as_ref()
                            .or_else(|| displaced_relay_owner.as_ref().map(|(_, c)| c)),
                        live_owner.as_ref(),
                        automatic_owner.as_ref(),
                    );
                }
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            if orphaned_workflow_only
                && !(record.is_local_session()
                    && (record.session.status == SessionStatus::Idle
                        || (record.session.status == SessionStatus::Error
                            && ((record.orphan_error_recovery_eligible
                                && matches!(
                                    record.boot_leading_mailbox_retry,
                                    crate::turn::BootLeadingMailboxRetryState::Unused
                                ))
                                || activation_owner.is_some())))
                    && matches!(record.runtime, SessionRuntime::None)
                    && crate::turn::queue_has_orphaned_workflow_locked(&inner, record))
            {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            let Some(queued) = dispatch_queue_position(&inner, index)
                .and_then(|position| record.queued_prompts.get(position))
                .cloned()
            else {
                return Ok(InnerQueuedTurnStep::Done(None));
            };
            let is_named_root_continuation = record
                .engram
                .named_root_continuations
                .contains_key(&queued.pending_prompt.id);
            if let Some(continuation) = record
                .engram
                .named_root_continuations
                .get(&queued.pending_prompt.id)
                .cloned()
            {
                let mut gate_ctx = NamedRootContinuationDrainContext {
                    orphaned_workflow_only,
                    resume_intent,
                    had_activation_owner,
                    had_non_human_owner,
                    allow_blocked_dispatch,
                    automatic_owner: &mut automatic_owner,
                    bypass_owner: &mut bypass_owner,
                    activation_owner: &mut activation_owner,
                    validated_continuation: &mut validated_continuation,
                };
                match self.gate_named_root_continuation_locked(
                    &mut inner,
                    index,
                    session_id,
                    &queued,
                    &continuation,
                    &mut gate_ctx,
                ) {
                    NamedRootContinuationLockedGate::Proceed => {}
                    NamedRootContinuationLockedGate::Done => {
                        return Ok(InnerQueuedTurnStep::Done(None));
                    }
                    NamedRootContinuationLockedGate::ReenterHumanDrain(next_owner) => {
                        drop(inner);
                        drop(_relay_links);
                        return Ok(InnerQueuedTurnStep::ReenterHumanDrain(next_owner));
                    }
                    NamedRootContinuationLockedGate::Retry => continue,
                    NamedRootContinuationLockedGate::CheckOffLock => {
                        drop(inner);
                        drop(_relay_links);
                        match self.resolve_named_root_continuation_off_lock(
                            session_id,
                            &queued.pending_prompt.id,
                            &continuation,
                            &mut gate_ctx,
                        ) {
                            NamedRootContinuationOffLockStep::Done => {
                                return Ok(InnerQueuedTurnStep::Done(None));
                            }
                            NamedRootContinuationOffLockStep::ReenterHumanDrain(next_owner) => {
                                return Ok(InnerQueuedTurnStep::ReenterHumanDrain(next_owner));
                            }
                            NamedRootContinuationOffLockStep::Retry => continue,
                        }
                    }
                }
            }
            let record = &inner.sessions[index];
            // The account gate only remembers durable heads. Bind this
            // completion or orphan drain to the exact pending wait row first,
            // so its ACK can hand the same activation to a closed gate.
            if queued_prompt_held_for_durability(record, &queued) {
                if let Some(owner) = automatic_owner.as_ref() {
                    crate::prompt_queue::wait_delivery::activate_held_head(
                        &mut inner.sessions[index],
                        owner,
                    );
                }
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            if record.session.agent == Agent::Codex
                && if bypass_owner.is_some() {
                    self.codex_account.check_dispatch().is_err()
                } else if let Some(owner) = activation_owner.as_mut() {
                    self.codex_activation_is_held(&mut inner, index, &queued, owner)
                } else {
                    let owner = live_owner
                        .clone()
                        .map(QueuedDrainOwner::FederationWake)
                        .or_else(|| relay_owner.clone().map(QueuedDrainOwner::MailboxRelay))
                        .or_else(|| {
                            displaced_relay_owner.clone().map(|(head, carrier)| {
                                QueuedDrainOwner::DisplacedMailboxRelay { head, carrier }
                            })
                        })
                        .or_else(|| activation_owner.clone().map(QueuedDrainOwner::Activation));
                    self.codex_account
                        .workflow_dispatch_is_held(record, &queued, owner)
                }
            {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            let record = &inner.sessions[index];
            let checked_engram_mcp = if explicit_human
                && is_local_root_claude_locked(&inner, index)
                && ordinary_known_unpromoted_head(record, &queued)
                && claude_runtime_needs_launch(record)
            {
                let Some(declaration) = engram_declaration
                    .take()
                    .filter(|_| !claude_reset_needs_off_lock_cleanup(record))
                else {
                    if rechecked_launch {
                        bail!("Claude runtime changed while preparing its launch. Resume to retry");
                    }
                    drop(inner);
                    drop(_relay_links);
                    if matches!(
                        self.prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock(
                            session_id,
                            bypass_owner.as_mut(),
                            None,
                            resume_intent,
                            false,
                        )?,
                        RuntimeResetPreparation::Held
                    ) {
                        return Ok(InnerQueuedTurnStep::Done(None));
                    }
                    engram_declaration =
                        self.prepare_engram_declaration_for_claude_launch_off_lock(session_id);
                    rechecked_launch = true;
                    continue;
                };
                Some(declaration.runtime_config(&inner, session_id)?)
            } else {
                None
            };
            if !self.prompt_delivery_gate_for_owner_locked(
                &mut inner,
                index,
                &queued.pending_prompt.id,
                false,
                activation_owner.as_ref().or(bypass_owner.as_ref()),
            ) {
                return Ok(InnerQueuedTurnStep::Done(None));
            }
            let promoted_continuation_hold = validated_continuation
                .as_ref()
                .filter(|(id, _)| id == &queued.pending_prompt.id)
                .and_then(|(id, binding)| {
                    inner.sessions[index]
                        .engram
                        .named_root_continuations
                        .get(id)
                        .map(|cont| (cont.store.clone(), binding.clone()))
                });
            let promotion_snapshot = inner.sessions[index].capture_queue_promotion_snapshot();
            let Some(started) = self.start_next_queued_turn_with_engram_locked(
                &mut inner,
                index,
                allow_blocked_dispatch,
                checked_engram_mcp,
                validated_continuation
                    .as_ref()
                    .map(|(id, binding)| (id.as_str(), binding)),
            )?
            else {
                return Ok(InnerQueuedTurnStep::Done(None));
            };
            let is_native_wait = inner.sessions[index]
                .prompt_deliveries
                .get(&queued.pending_prompt.id)
                .is_some_and(|receipt| receipt.wait_resume.is_some());
            let revision = match self.commit_persisted_session_delta_locked(&mut inner, session_id)
            {
                Ok(revision) => revision,
                Err(err) => {
                    // The promotion is only real once it is durable. Put
                    // the record back so the head, the latch, and the
                    // transcript match what the runtime actually saw:
                    // nothing.
                    inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid")
                        .restore_queue_promotion(
                            promotion_snapshot,
                            queued,
                            &started.message_delta.message_id,
                        );
                    let restore_error = self.persist_internal_locked(&inner).err();
                    self.publish_state_locked(&inner);
                    let err = match restore_error {
                        Some(restore_error) => anyhow!(
                            "{err:#}; failed to persist restored queued promotion: {restore_error:#}"
                        ),
                        None => err,
                    };
                    return Err(annotate_queued_followup_start_failure(
                        &inner,
                        index,
                        err.context("failed to persist the promoted queue head"),
                    ));
                }
            };
            finish_engram_named_root_selection_locked(&mut inner, index);
            inner
                .wait_behind_predecessor_wakes
                .retain(|_, target| target.session_id != session_id);
            inner.retire_wait_predecessor_dependency(session_id, &queued.pending_prompt.id);
            if let Some((store, binding)) = promoted_continuation_hold {
                mark_stale_other_claim_holders_unheld_locked(
                    &mut inner, &store, session_id, &binding,
                );
            }
            let StartedTurn {
                dispatch,
                message_delta,
            } = started;
            self.publish_started_turn_message_delta(&inner, revision, message_delta);
            drop(inner);
            return Ok(InnerQueuedTurnStep::Done(Some(StartedQueuedTurn {
                dispatch,
                queued,
                is_named_root_continuation,
                is_native_wait,
            })));
        }
    }

    pub(crate) fn dispatch_turn(
        &self,
        session_id: &str,
        request: SendMessageRequest,
    ) -> std::result::Result<DispatchTurnResult, ApiError> {
        let _acceptance_guard =
            self.reserve_direct_requester_acceptance_prompt(session_id, &request)?;
        self.dispatch_turn_with_followup(session_id, request, None)
    }

    pub(crate) fn dispatch_turn_with_followup(
        &self,
        session_id: &str,
        request: SendMessageRequest,
        followup: Option<&DelegationRecord>,
    ) -> std::result::Result<DispatchTurnResult, ApiError> {
        self.dispatch_or_queue_turn_with_followup(session_id, request, followup, false)
    }

    pub(crate) fn dispatch_typed_mailbox_turn(
        &self,
        session_id: &str,
        request: SendMessageRequest,
    ) -> Result<DispatchTurnResult, ApiError> {
        let _guard = self.reserve_direct_requester_acceptance_prompt(session_id, &request)?;
        self.dispatch_or_queue_turn_with_followup(session_id, request, None, true)
    }

    fn dispatch_or_queue_turn_with_followup(
        &self,
        session_id: &str,
        request: SendMessageRequest,
        followup: Option<&DelegationRecord>,
        typed_request: bool,
    ) -> std::result::Result<DispatchTurnResult, ApiError> {
        // Where the session writes, for the overlap marks its turn start
        // makes under the lock.
        self.engram_host().turn_starting(session_id);
        if self.remote_session_target(session_id)?.is_some() {
            if followup.is_some() {
                return Err(ApiError::conflict(
                    "remote delegation follow-up is not supported",
                ));
            }
            self.proxy_remote_turn_dispatch(session_id, request)?;
            return Ok(DispatchTurnResult::Queued);
        }
        let mut prompt = request.text.trim().to_owned();
        let mut expanded_prompt = request
            .expanded_text
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != prompt)
            .map(str::to_owned);
        let attachments = parse_prompt_image_attachments(&request.attachments)?;
        if prompt.is_empty() && attachments.is_empty() {
            return Err(ApiError::bad_request("prompt cannot be empty"));
        }
        // Background/direct dispatch must not restore a terminal child before
        // rejecting it. Only the explicit follow-up reservation can restore a
        // terminal child here. Recheck its ownership at prompt admission too.
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner
                .find_visible_session_index(session_id)
                .is_some_and(|index| delegated_child_dispatch_is_blocked_locked(&inner, index))
                && !reserved_followup_is_admissible_locked(&inner, session_id, followup)
            {
                return Err(ApiError::conflict(DELEGATION_NO_LONGER_STARTABLE_MESSAGE));
            }
        }
        let review_recut = self.capture_followup_review_recut(followup)?;
        self.prepare_codex_child_followup(session_id)?;
        self.refresh_followup_review_custody(review_recut.as_ref())?;
        self.prepare_dedicated_runtime_reset_off_lock(session_id, false)
            .map_err(|error| {
                ApiError::conflict(format!(
                    "failed preparing dedicated runtime reset: {error:#}"
                ))
            })?;
        if request.source_mailbox.is_none() {
            if let Err(err) =
                self.reconcile_never_woken_mailbox_notifications_for_session(session_id)
            {
                eprintln!(
                    "mailbox> failed reconciling notifications before turn start for `{session_id}`: {err:#}"
                );
            }
        }
        let relay_before_revalidation = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_session_index(session_id).and_then(|index| {
                let record = &inner.sessions[index];
                ordinary_queue_position(record)
                    .and_then(|position| record.queued_prompts.get(position))
                    .and_then(|head| head.pending_prompt.source.as_ref())
                    .and_then(|source| source.mailbox.as_ref())
                    .filter(|source| source.mailbox_id.starts_with("relay-mailbox-"))
                    .and_then(|_| QueuedTurnOwner::capture(record))
            })
        };
        let mut refused_relay_head = match self
            .revalidate_queued_mailbox_wakeups_before_dispatch(session_id)
        {
            Ok(()) => None,
            Err(error) if request.source_mailbox.is_none() => {
                eprintln!(
                    "native relay> preserving fenced carrier during ordinary prompt admission: {error:#}"
                );
                relay_before_revalidation
            }
            Err(error) => return Err(mailbox_api_error(error)),
        };
        #[cfg(test)]
        if let Some(hook) =
            TEST_MAILBOX_RELAY_AFTER_SEND_REVALIDATION.with(|hook| hook.borrow_mut().take())
        {
            hook();
        }
        self.refresh_engram_project_declaration_for_session_off_lock(session_id);
        self.schedule_engram_context_nudge(session_id);
        let mut segment = MailboxRelayWakeSegment::default();
        if !typed_request
            && let Some(mailbox) = request.source_mailbox.as_ref()
            && !mailbox.mailbox_id.starts_with("relay-mailbox-")
            && let Some(owner) = self
                .local_mailbox_storage_key(session_id, &mailbox.mailbox_id)
                .map_err(mailbox_api_error)?
        {
            segment = MailboxRelayWakeSegment::local(
                &*self.mailbox_store.connection().map_err(mailbox_api_error)?,
                &owner,
                &mailbox.mailbox_id,
                mailbox.sequence,
            )
            .map_err(mailbox_api_error)?;
        }
        // Capture outside StateInner, then hold link -> state through all
        // direct promotions. A pre-context proof alone cannot authorize them.
        let relay_authority = self.prepare_front_mailbox_relay_authority(session_id);
        let relay_link = relay_authority
            .as_ref()
            .ok()
            .and_then(|authority| authority.as_ref())
            .map(|(_, authority)| authority.lock_link())
            .transpose();
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let late_relay_refused = relay_authority.is_err()
            || relay_link.is_err()
            || self
                .validate_front_mailbox_relay_authority_locked(
                    &inner,
                    session_id,
                    relay_authority
                        .as_ref()
                        .ok()
                        .and_then(|authority| authority.as_ref()),
                )
                .is_err();
        if late_relay_refused {
            // Qualify the refusal against the exact current metadata carrier;
            // the existing ordinary-user path keeps it and preserves FIFO.
            let record = &inner.sessions[index];
            if ordinary_queue_position(record)
                .and_then(|position| record.queued_prompts.get(position))
                .and_then(|queued| queued.pending_prompt.source.as_ref())
                .and_then(|source| source.mailbox.as_ref())
                .is_some_and(|source| source.mailbox_id.starts_with("relay-mailbox-"))
            {
                refused_relay_head = QueuedTurnOwner::capture(&inner.sessions[index]);
            }
        }
        if delegated_child_dispatch_is_blocked_locked(&inner, index)
            && !reserved_followup_is_admissible_locked(&inner, session_id, followup)
        {
            return Err(ApiError::conflict(DELEGATION_NO_LONGER_STARTABLE_MESSAGE));
        }

        if inner.sessions[index]
            .codex_delegation_release
            .as_ref()
            .is_some_and(|release| {
                release
                    .outcome
                    .lock()
                    .expect("Codex release mutex poisoned")
                    .is_none()
            })
        {
            return Err(ApiError::conflict(
                "Codex thread cleanup started during prompt admission; retry the prompt",
            ));
        }

        // Resolve peer-sender attribution (`termal_send_to_session`) to the
        // sender's current display name while we hold the state lock. The
        // backend owns this lookup so a caller cannot spoof another session's
        // name. An unknown id (e.g. a sender deleted before a queued prompt
        // drains) drops to `None`, so the message simply stays "You".
        let source = request.source_session_id.as_deref().and_then(|source_id| {
            inner
                .find_session_index(source_id)
                .map(|source_index| {
                    let source_name = inner.sessions[source_index].session.name.clone();
                    match request.source_mailbox.clone() {
                        Some(mailbox) => {
                            MessageSource::mailbox(source_id.to_owned(), source_name, mailbox)
                        }
                        None => MessageSource::peer(source_id.to_owned(), source_name),
                    }
                })
                .or_else(|| {
                    let mailbox = request.source_mailbox.clone()?;
                    let participant = inner.federation.mailbox_directory.get(source_id)?;
                    Some(MessageSource::mailbox(
                        source_id.to_owned(),
                        participant.name.clone(),
                        mailbox,
                    ))
                })
        });
        // Only a genuine user turn replaces automatic capacity recovery.
        if inner.sessions[index].codex_terminal_identity_unresolved {
            return Err(ApiError::conflict(
                "Codex terminal identity is unresolved; Stop before sending another prompt",
            ));
        }
        // Peer/mailbox provenance is resolved above; their wakes stay queued.
        if source.is_none()
            && request.source_mailbox.is_none()
            && clear_provider_capacity_retry(&mut inner.sessions[index])
        {
            inner.stamp_session_at_index(index);
        }
        if record_has_archived_codex_thread(&inner.sessions[index]) {
            return Err(ApiError::conflict(
                "the current Codex thread is archived; unarchive it before sending another prompt",
            ));
        }
        if followup.is_some() {
            validate_delegation_followup_child_locked(&inner, session_id, !attachments.is_empty())?;
            if !reserved_followup_is_admissible_locked(&inner, session_id, followup) {
                return Err(ApiError::conflict(
                    "delegation changed during follow-up admission",
                ));
            }
            // This lock is held until the delegation is rearmed below, so an
            // evaluator request cannot create a second active evaluator of the
            // same task in between, nor can this rearm follow one.
            if let Some(previous) = followup {
                self.validate_followup_review_custody_locked(&inner, previous)?;
                acceptance_evaluation_followup_admission_locked(&inner, previous)?;
            }
            // Keep the previous result until a prompt is started or queued.
            // Runtime creation below is fallible, even with this lock held.
        }
        if let Some(template_session) =
            orchestrator_template_session_for_runtime_session(&inner, session_id)
        {
            let rendered_prompt = build_orchestrator_destination_prompt(
                &inner.sessions[index],
                &template_session.instructions,
                expanded_prompt.as_deref().unwrap_or(&prompt),
            );
            if expanded_prompt.is_some() {
                prompt = rendered_prompt.clone();
                expanded_prompt = Some(rendered_prompt);
            } else {
                prompt = rendered_prompt;
            }
        }
        let session_is_busy = engram_opening_waits_for_predecessor(&inner.sessions[index])
            || matches!(
                inner.sessions[index].session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
            || inner.sessions[index].runtime_stop_in_progress
            || inner.sessions[index].engram.observation_delete_requested
            || session_resource_reset_in_progress(&inner, &inner.sessions[index]);
        let has_queued_prompts = !inner.sessions[index].queued_prompts.is_empty();
        let blocked_queue_contains_user_prompt =
            inner.sessions[index].queued_prompts.iter().any(|queued| {
                ordinary_queue_entry_is_runnable(&inner.sessions[index], queued)
                    && matches!(
                        queued.source,
                        QueuedPromptSource::User | QueuedPromptSource::Human
                    )
            });
        let orchestrator_auto_dispatch_blocked =
            inner.sessions[index].orchestrator_auto_dispatch_blocked;
        let paused_fifo_queue = orchestrator_auto_dispatch_blocked
            && (crate::prompt_queue::wait_delivery::replacement_at_head(&inner.sessions[index])
                || inner.sessions[index].queued_prompts.iter().any(|queued| {
                    ordinary_queue_entry_is_runnable(&inner.sessions[index], queued)
                        && queued.source == QueuedPromptSource::Human
                }));
        let typed_request = typed_request && inner.sessions[index].session.agent == Agent::Codex;
        let queued_prompt_source = if typed_request {
            QueuedPromptSource::TypedMailbox
        } else if source
            .as_ref()
            .is_some_and(|message_source| message_source.is_mailbox())
        {
            QueuedPromptSource::Mailbox
        } else {
            QueuedPromptSource::User
        };
        let capacity_automatic_prompt = inner.sessions[index].provider_capacity_retry.is_some()
            && (source.is_some() || request.source_mailbox.is_some());
        // Stop leaves a persisted explicit-resume latch, and an unready
        // per-session boot barrier holds automatic mailbox wakes until older
        // unread mail and deferred boot predecessors settle. Routine mailbox
        // notifications must join the durable queue even when it was empty;
        // explicit User / Human Send precedence remains unchanged.
        let boot_deferred_automatic_prompt = !inner
            .boot_queue_predecessors_ready_for_session(session_id)
            && matches!(
                queued_prompt_source,
                QueuedPromptSource::Mailbox | QueuedPromptSource::TypedMailbox
            );
        let blocked_automatic_prompt = boot_deferred_automatic_prompt
            || (orchestrator_auto_dispatch_blocked
                && (matches!(
                    queued_prompt_source,
                    QueuedPromptSource::Mailbox | QueuedPromptSource::TypedMailbox
                ) || capacity_automatic_prompt
                    || paused_fifo_queue));

        let mut message_id = inner.next_message_id();
        let still_refused = refused_relay_head
            .as_ref()
            .is_some_and(|owner| owner.matches(&inner.sessions[index]));
        let record = &inner.sessions[index];
        let ordinary_head = ordinary_queue_position(record)
            .and_then(|position| record.queued_prompts.get(position));
        let ordinary_head_held_for_durability =
            ordinary_head.is_some_and(|head| queued_prompt_held_for_durability(record, head));
        // Non-runnable history keeps the ordinary pause boundary. Only the
        // exact refused-relay bypass below may pass that retained front row.
        let non_runnable_front = record
            .queued_prompts
            .front()
            .is_some_and(|head| !ordinary_queue_entry_is_runnable(record, head));
        let bypass_refused_carrier = still_refused
            && !session_is_busy
            && !capacity_automatic_prompt
            && record.provider_capacity_retry.is_none()
            && queued_prompt_source == QueuedPromptSource::User
            && !ordinary_head_held_for_durability
            && ordinary_head.is_some();
        // Scheduling isolation only: use the existing explicit-user priority
        // paths without changing the persisted Stop/pause latch. The exact
        // refused carrier remains queued; ordinary-user FIFO is preserved.
        let orchestrator_auto_dispatch_blocked =
            orchestrator_auto_dispatch_blocked || bypass_refused_carrier;
        let manual_can_overtake = bypass_refused_carrier
            || (!session_is_busy
                && orchestrator_auto_dispatch_blocked
                && !blocked_queue_contains_user_prompt
                && !capacity_automatic_prompt
                && queued_prompt_source == QueuedPromptSource::User
                && !ordinary_head_held_for_durability
                && !non_runnable_front);
        if still_refused && !manual_can_overtake {
            // Admission of ordinary work is separate from authority to promote
            // the retained relay carrier. Keep FIFO/durability and resume gates;
            // the relay worker will re-drive the carrier when authority returns.
            queue_prompt_on_record_with_source(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: attachments
                        .iter()
                        .map(|attachment| attachment.metadata.clone())
                        .collect(),
                    id: message_id.clone(),
                    timestamp: stamp_now(),
                    text: prompt,
                    expanded_text: expanded_prompt,
                    source,
                },
                attachments,
                queued_prompt_source,
            );
            self.commit_followup_prompt_locked_for_session(
                &mut inner,
                followup,
                &message_id,
                true,
                Some(session_id),
            )
            .map_err(|error| {
                ApiError::internal(format!(
                    "failed to persist ordinary prompt behind retained relay: {error:#}"
                ))
            })?;
            return Ok(DispatchTurnResult::Queued);
        }
        if !typed_request && (session_is_busy || has_queued_prompts || blocked_automatic_prompt) {
            if let Some(mailbox_id) = source
                .as_ref()
                .and_then(|source| source.mailbox.as_ref())
                .map(|mailbox| mailbox.mailbox_id.clone())
            {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                // An entry enqueued with a durability prerequisite keeps
                // its proven content; a wake never rewrites it.
                let durability_holds = &record.queued_prompt_durability_holds;
                let start = record
                    .queued_prompts
                    .iter()
                    .rposition(|queued| queued.source == QueuedPromptSource::TypedMailbox)
                    .map_or(0, |pos| pos + 1);
                if let Some(existing) =
                    record.queued_prompts.iter_mut().skip(start).find(|queued| {
                        !durability_holds.contains_key(&queued.pending_prompt.id)
                            && !queued.has_stored_history()
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|mailbox| {
                                    mailbox.mailbox_id == mailbox_id
                                        && segment.contains(mailbox.sequence)
                                })
                    })
                {
                    let existing_sequence = existing
                        .pending_prompt
                        .source
                        .as_ref()
                        .and_then(|source| source.mailbox.as_ref())
                        .map(|mailbox| mailbox.sequence)
                        .unwrap_or_default();
                    let incoming_sequence = source
                        .as_ref()
                        .and_then(|source| source.mailbox.as_ref())
                        .map(|mailbox| mailbox.sequence)
                        .unwrap_or_default();
                    if existing_sequence <= incoming_sequence {
                        existing.pending_prompt.timestamp = stamp_now();
                        existing.pending_prompt.text = prompt;
                        existing.pending_prompt.expanded_text = expanded_prompt;
                        existing.pending_prompt.source = source;
                        existing.source = QueuedPromptSource::Mailbox;
                    }
                    message_id = existing.pending_prompt.id.clone();
                    note_mailbox_continuation_boundary(record, &message_id);
                    // Coalescing replaces the payload in the same live slot.
                    sync_queue_metadata(record);
                    self.commit_followup_prompt_locked_for_session(
                        &mut inner,
                        followup,
                        &message_id,
                        true,
                        Some(session_id),
                    )
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to persist mailbox notification: {err:#}"
                        ))
                    })?;
                    if session_is_busy
                        || orchestrator_auto_dispatch_blocked
                        || boot_deferred_automatic_prompt
                    {
                        if boot_deferred_automatic_prompt
                            && !session_is_busy
                            && !orchestrator_auto_dispatch_blocked
                        {
                            crate::turn::record_boot_deferred_ordinary_wake_locked(
                                &mut inner, index, false, false,
                            );
                        }
                        return Ok(DispatchTurnResult::Queued);
                    }
                    if blocked_queue_contains_user_prompt {
                        prioritize_user_queued_prompts(
                            inner
                                .session_mut_by_index(index)
                                .expect("session index should be valid"),
                        );
                    }
                    let (revision, started) = match self.start_and_commit_queued_dispatch_locked(
                        &mut inner,
                        index,
                        followup,
                        &message_id,
                    ) {
                        Ok(Some(started)) => started,
                        Ok(None) => {
                            return Ok(self.queued_after_direct_enqueue(inner, index, session_id));
                        }
                        Err(error) => {
                            drop(inner);
                            return Err(self.finish_queued_followup_start_error(
                                error.context("failed to dispatch coalesced mailbox queue"),
                            ));
                        }
                    };
                    let started_current_mailbox = matches!(
                        &started.message_delta.message,
                        Message::Text {
                            source: Some(source),
                            ..
                        } if source
                            .mailbox
                            .as_ref()
                            .is_some_and(|mailbox| mailbox.mailbox_id == mailbox_id)
                    );
                    self.publish_started_turn_message_delta(
                        &inner,
                        revision,
                        started.message_delta,
                    );
                    drop(inner);
                    return Ok(if started_current_mailbox {
                        DispatchTurnResult::Dispatched(started.dispatch)
                    } else {
                        DispatchTurnResult::DispatchedAfterQueue(started.dispatch)
                    });
                }
            }
        }
        let recover_blocked_queue_with_existing_user_prompt = !session_is_busy
            && !paused_fifo_queue
            && has_queued_prompts
            && orchestrator_auto_dispatch_blocked
            && blocked_queue_contains_user_prompt
            && !capacity_automatic_prompt
            && queued_prompt_source == QueuedPromptSource::User;
        // A head held for its durability acknowledgement is never
        // overtaken: the manual send queues behind it instead.
        let prioritize_manual_dispatch_over_blocked_queue = !session_is_busy
            && !paused_fifo_queue
            && has_queued_prompts
            && orchestrator_auto_dispatch_blocked
            && !blocked_queue_contains_user_prompt
            && !capacity_automatic_prompt
            && queued_prompt_source == QueuedPromptSource::User
            && !ordinary_head_held_for_durability
            && (bypass_refused_carrier || !non_runnable_front);

        if recover_blocked_queue_with_existing_user_prompt {
            let committed_prompt_id = queue_prompt_on_record_with_source(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: attachments
                        .iter()
                        .map(|attachment| attachment.metadata.clone())
                        .collect(),
                    id: message_id.clone(),
                    timestamp: stamp_now(),
                    text: prompt,
                    expanded_text: expanded_prompt.clone(),
                    source: source.clone(),
                },
                attachments,
                queued_prompt_source,
            );
            prioritize_user_queued_prompts(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
            );
            self.commit_followup_prompt_locked_for_session(
                &mut inner,
                followup,
                &message_id,
                true,
                Some(session_id),
            )
            .map_err(|err| {
                ApiError::internal(format!("failed to persist session state: {err:#}"))
            })?;
            let (revision, started) = match self.start_and_commit_queued_dispatch_locked(
                &mut inner,
                index,
                followup,
                &committed_prompt_id,
            ) {
                Ok(Some(started)) => started,
                Ok(None) => {
                    return Ok(self.queued_after_direct_enqueue(inner, index, session_id));
                }
                Err(error) => {
                    drop(inner);
                    return Err(self.finish_queued_followup_start_error(error));
                }
            };
            self.publish_started_turn_message_delta(&inner, revision, started.message_delta);
            drop(inner);
            return Ok(DispatchTurnResult::DispatchedAfterQueue(started.dispatch));
        }

        if prioritize_manual_dispatch_over_blocked_queue {
            let engram_mcp = engram_mcp_runtime_config_for_session_locked(&inner, session_id);
            let host_mcp_servers_only =
                session_is_acceptance_evaluator_child_locked(&inner, session_id);
            let read_only_git = session_is_read_only_delegation_child_locked(&inner, session_id);
            let project_environment = project_environment_for_session_locked(&inner, session_id);
            let mut started = self.start_turn_on_record_with_environment(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                message_id.clone(),
                prompt,
                attachments,
                expanded_prompt,
                source,
                engram_mcp,
                host_mcp_servers_only,
                project_environment,
                read_only_git,
            )?;
            EngramHost::turn_started(&mut inner, index);
            started.message_delta.session_mutation_stamp = inner.sessions[index].mutation_stamp;
            let revision = self
                .commit_followup_prompt_locked_for_session(
                    &mut inner,
                    followup,
                    &message_id,
                    false,
                    Some(session_id),
                )
                .map_err(|err| {
                    ApiError::internal(format!("failed to persist session state: {err:#}"))
                })?;
            finish_engram_named_root_selection_locked(&mut inner, index);
            self.publish_started_turn_message_delta(&inner, revision, started.message_delta);
            drop(inner);
            return Ok(DispatchTurnResult::Dispatched(started.dispatch));
        }

        if typed_request || session_is_busy || has_queued_prompts || blocked_automatic_prompt {
            let committed_prompt_id = queue_prompt_on_record_with_source(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: attachments
                        .iter()
                        .map(|attachment| attachment.metadata.clone())
                        .collect(),
                    id: message_id.clone(),
                    timestamp: stamp_now(),
                    text: prompt,
                    expanded_text: expanded_prompt,
                    source,
                },
                attachments,
                queued_prompt_source,
            );
            self.commit_followup_prompt_locked_for_session(
                &mut inner,
                followup,
                &message_id,
                true,
                Some(session_id),
            )
            .map_err(|err| {
                ApiError::internal(format!("failed to persist session state: {err:#}"))
            })?;
            // Only the explicit priority branches above may release a pause.
            // Appending new input cannot resume an unknown provider handoff.
            if session_is_busy || blocked_automatic_prompt || orchestrator_auto_dispatch_blocked {
                if boot_deferred_automatic_prompt
                    && !session_is_busy
                    && !orchestrator_auto_dispatch_blocked
                {
                    crate::turn::record_boot_deferred_ordinary_wake_locked(
                        &mut inner, index, false, false,
                    );
                }
                return Ok(DispatchTurnResult::Queued);
            }
            let (revision, started) = match self.start_and_commit_queued_dispatch_locked(
                &mut inner,
                index,
                followup,
                &committed_prompt_id,
            ) {
                Ok(Some(started)) => started,
                Ok(None) => {
                    return Ok(self.queued_after_direct_enqueue(inner, index, session_id));
                }
                Err(error) => {
                    drop(inner);
                    return Err(self.finish_queued_followup_start_error(error));
                }
            };
            let started_original =
                typed_request && started.message_delta.message_id == committed_prompt_id;
            self.publish_started_turn_message_delta(&inner, revision, started.message_delta);
            drop(inner);
            if started_original {
                return Ok(DispatchTurnResult::Dispatched(started.dispatch));
            }
            return Ok(DispatchTurnResult::DispatchedAfterQueue(started.dispatch));
        }

        let engram_mcp = engram_mcp_runtime_config_for_session_locked(&inner, session_id);
        let host_mcp_servers_only =
            session_is_acceptance_evaluator_child_locked(&inner, session_id);
        let read_only_git = session_is_read_only_delegation_child_locked(&inner, session_id);
        let project_environment = project_environment_for_session_locked(&inner, session_id);
        let mut started = self.start_turn_on_record_with_environment(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            message_id.clone(),
            prompt,
            attachments,
            expanded_prompt,
            source,
            engram_mcp,
            host_mcp_servers_only,
            project_environment,
            read_only_git,
        )?;
        EngramHost::turn_started(&mut inner, index);
        started.message_delta.session_mutation_stamp = inner.sessions[index].mutation_stamp;
        let revision = self
            .commit_followup_prompt_locked_for_session(
                &mut inner,
                followup,
                &message_id,
                false,
                Some(session_id),
            )
            .map_err(|err| {
                ApiError::internal(format!("failed to persist session state: {err:#}"))
            })?;
        finish_engram_named_root_selection_locked(&mut inner, index);
        self.publish_started_turn_message_delta(&inner, revision, started.message_delta);
        drop(inner);
        return Ok(DispatchTurnResult::Dispatched(started.dispatch));
    }
}

fn lock_relay_authority_links<'a>(
    front: Option<&'a MailboxRelayDispatchAuthority>,
    carrier: Option<&'a MailboxRelayDispatchAuthority>,
) -> Result<Vec<std::sync::MutexGuard<'a, FederationLinkState>>> {
    let mut guards = Vec::new();
    match (front, carrier) {
        (Some(front), Some(carrier)) => match (&front.lease, &carrier.lease) {
            (Some(front_lease), Some(carrier_lease))
                if Arc::ptr_eq(&front_lease.channel.state, &carrier_lease.channel.state) =>
            {
                if let Some(guard) = front.lock_link()? {
                    if guard.incarnation.as_deref() != Some(&carrier_lease.incarnation)
                        || guard.recorded_incarnation.as_deref() != Some(&carrier_lease.incarnation)
                    {
                        return Err(anyhow!("native relay wake link changed; obligation held"));
                    }
                    guards.push(guard);
                }
            }
            (Some(front_lease), Some(carrier_lease)) => {
                let front_key = (
                    front.peer.peer.host_id.as_str(),
                    Arc::as_ptr(&front_lease.channel.state) as usize,
                );
                let carrier_key = (
                    carrier.peer.peer.host_id.as_str(),
                    Arc::as_ptr(&carrier_lease.channel.state) as usize,
                );
                let (first, second) = if front_key <= carrier_key {
                    (front, carrier)
                } else {
                    (carrier, front)
                };
                if let Some(guard) = first.lock_link()? {
                    guards.push(guard);
                }
                if let Some(guard) = second.lock_link()? {
                    guards.push(guard);
                }
            }
            _ => {
                if let Some(guard) = front.lock_link()? {
                    guards.push(guard);
                }
                if let Some(guard) = carrier.lock_link()? {
                    guards.push(guard);
                }
            }
        },
        (Some(authority), None) | (None, Some(authority)) => {
            if let Some(guard) = authority.lock_link()? {
                guards.push(guard);
            }
        }
        (None, None) => {}
    }
    Ok(guards)
}

/// Whose queue head a paused-queue drain may admit, when its caller fixed it
/// in advance.
#[derive(Clone)]
pub(crate) enum QueuedDrainOwner {
    /// Ordinary service of an exact head; never permission to bypass a pause.
    Activation(QueuedTurnOwner),
    /// A metadata wake can re-drive only its captured boundary, never a successor.
    MailboxRelay(MailboxRelayDrainOwner),
    /// A boot-deferred native relay wake temporarily displaced behind an older
    /// recovered local mailbox wake: promotes only `head` while requiring the
    /// intact `carrier` relay prompt and live relay admission authority.
    DisplacedMailboxRelay {
        head: QueuedTurnOwner,
        carrier: MailboxRelayDrainOwner,
    },
    /// Same-process activation of one durable remote wake; never a pause bypass.
    FederationWake(FederationExecutorLiveOwner),
    /// An explicit Resume of the head its caller checked.
    Resume {
        queue: QueuedTurnOwner,
        intent: QueuedResumeIntent,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueuedResumeIntent {
    Continuation,
    HumanResume,
    // An accepted Human Send can activate an earlier ordinary FIFO head.
    HumanSend(HumanIntakeGenerations),
}
