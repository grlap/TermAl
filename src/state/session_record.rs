// `SessionRecord`, one session in `StateInner`, and its methods, among
// them: the Gemini conversation and whether it is durable, the snapshot
// that undoes a queue promotion whose persist commit failed, pausing the
// queue with its reason, claiming and clearing a runtime stop, and
// whether the record is local or a remote proxy. Also
// `EngramMcpInstalledDescriptor`, `QueuePromotionSnapshot` and
// `DurableGeminiConversation`. New file, split from state.rs.

use crate::acceptance::{EngramNamedRootContinuation, EngramNamedRootSettledKey};
use crate::api::WorkspaceFileChangeKind;
use crate::claude::{ClaudeOutstandingWork, UnassignedClaudeObservation, UnmediatedClaudeTurn};
use crate::codex::shared_profile::SharedCodexProfile;
use crate::codex::{CodexDelegationRelease, CodexTerminalArchive};
use crate::coordination::instructions::SessionRoleNoticeState;
use crate::engram::host_adapter::{
    EngramAuthorityStoreKey, EngramControlWorkBinding, EngramSessionState,
};
use crate::engram::named_root::EngramNamedRootState;
use crate::engram::source::EngramPendingNamingSelection;
use crate::engram::turn_checks::EngramHost;
use crate::engram::unadmitted::EngramRuntimeObservedTurn;
use crate::federation::mailbox::FederationMailboxBinding;
use crate::file_event_attribution::FileChangeTrackingLifetime;
use crate::gemini::GeminiConversationState;
use crate::mailboxes::MailboxContinuationCoverage;
use crate::messages::{build_message_positions, sync_retained_transcript_metadata};
use crate::persist::validate_remote_proxy_identity;
use crate::project_environment::AppliedProjectEnvironment;
use crate::prompt_queue::HumanPromptTurn;
use crate::prompt_queue::ProviderCapacityRetry;
use crate::prompt_queue::QueuedPromptDurabilityHold;
use crate::prompt_queue::{DeliveryReceipts, LivePromptAttempt, ProviderHandoffObservations};
use crate::prompt_queue::{QueuePauseCause, QueuePauseReason, TurnFailureKind};
#[cfg(windows)]
use crate::runtime::process_tree::RetainedDedicatedOwner;
use crate::runtime::{
    AcpPendingApproval, ClaudePendingApproval, ClaudePendingUserInput, CodexPendingAppRequest,
    CodexPendingApproval, CodexPendingMcpElicitation, CodexPendingUserInput,
    MailboxNotificationDelivery,
};
use crate::session::{
    DeferredStopCallback, QueuedPromptRecord, RuntimeToken, SessionBodySequence,
    SessionRestartRecovery, SessionRuntime, sync_queue_metadata,
};
#[cfg(doc)]
use crate::state::inner::StateInner;
use crate::state::stop::{RuntimeStopOwner, RuntimeStopOwnerKind};
use crate::test_run::PendingLauncherOutput;
use crate::wire::{
    AgentCommand, CodexApprovalPolicy, CodexReasoningEffort, CodexSandboxMode, PendingPrompt,
    Session, SessionLiveActivity, SessionStatus,
};
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EngramMcpInstalledDescriptor {
    pub(crate) binary_path: String,
    pub(crate) home: String,
    /// Exact principal installed into the live agent process/thread and its
    /// Engram MCP child. Runtime-reported model synchronization must not
    /// silently change this frozen identity.
    pub(crate) actor_id: String,
    pub(crate) actor_context: Option<String>,
    pub(crate) store_key: Option<EngramAuthorityStoreKey>,
}

impl std::fmt::Debug for EngramMcpInstalledDescriptor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngramMcpInstalledDescriptor")
            .field("binary_path", &self.binary_path)
            .field("home", &self.home)
            .field("actor_id", &self.actor_id)
            .field("actor_context", &self.actor_context)
            .field("store_key", &self.store_key)
            .finish()
    }
}

/// Represents a session record.
#[derive(Clone)]
pub(crate) struct SessionRecord {
    /// Explicit domain participation; never inferred from a name or local id.
    pub(crate) federation_mailbox_binding: Option<FederationMailboxBinding>,
    /// Routing only. Older receivers ignore this field and retain no grant.
    pub(crate) federation_automatic_mailbox_binding: Option<FederationMailboxBinding>,
    pub(crate) federation_retired_automatic_mailbox_bindings: Vec<FederationMailboxBinding>,
    pub(crate) federation_native_creation_id: String,
    /// Display-only mirrored participant id copied from a remote summary for
    /// remote proxy sessions; never persisted and never grants local authority.
    pub(crate) mirrored_mailbox_participant_id: Option<String>,
    /// Process-local host-context delivery tracking for this session's role.
    pub(crate) session_role_notice: SessionRoleNoticeState,
    /// Starts at zero when loaded; never persisted across server instances.
    pub(crate) body_sequence: SessionBodySequence,
    /// Process-local synchronization; rebuilt only from matching archive provenance.
    pub(crate) codex_delegation_release: Option<Arc<CodexDelegationRelease>>,
    /// Private durable ownership of an automatic archive, bound to its thread/home.
    pub(crate) codex_terminal_archive: Option<CodexTerminalArchive>,
    pub(crate) active_codex_approval_policy: Option<CodexApprovalPolicy>,
    pub(crate) active_codex_reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) active_codex_sandbox_mode: Option<CodexSandboxMode>,
    /// Durable once-per-interruption recovery; never an approval or grant.
    pub(crate) restart_recovery: Option<SessionRestartRecovery>,
    /// Process-local identity of the currently active turn. Incremented for
    /// every dispatch so asynchronous callbacks cannot mistake a successor
    /// turn on the same shared runtime for the turn that armed them.
    pub(crate) active_turn_generation: u64,
    /// Process-local exact human opening. It grants no Engram authority and
    /// goes inert when a successor generation starts. Queued provenance and
    /// an unknown handoff remain durable independently of this live owner.
    pub(crate) human_prompt_turn: Option<HumanPromptTurn>,
    /// Process-local coverage; never recovered from a cursor or durable audit.
    pub(crate) mailbox_continuations: MailboxContinuationCoverage,
    /// Exact durable mailbox boundary represented by the active turn, if any.
    /// Failure/Stop recovery takes this value before draining the next queued
    /// turn so it never requeues a successor's delivery.
    pub(crate) active_turn_mailbox_notification: Option<MailboxNotificationDelivery>,
    pub(crate) active_turn_start_message_count: Option<usize>,
    /// Process-local, non-reused ownership of watcher captures; rollback never restores it.
    pub(crate) file_change_tracking: Option<Arc<FileChangeTrackingLifetime>>,
    pub(crate) active_turn_file_changes: BTreeMap<String, WorkspaceFileChangeKind>,
    pub(crate) active_turn_file_change_grace_deadline: Option<std::time::Instant>,
    /// Process-local: a Claude segment no prompt owns is open
    /// (`claude/runtime_turns.rs`). While it is, nothing the recorder sees is
    /// reported to Engram. It closes with its segment's result or runtime.
    pub(crate) unmediated_claude_turn: Option<UnmediatedClaudeTurn>,
    /// Process-local: the turn generation the host adopted for a turn Claude
    /// Code started by itself. It keeps adopted execution separate from a
    /// host prompt and goes inert when a successor generation begins.
    pub(crate) adopted_claude_turn_generation: Option<u64>,
    /// Process-local: the Claude work that may still run and write without
    /// a later frame saying so (`claude/outstanding_work.rs`): subagent tool
    /// calls and background launches, by the runtime and turn that started
    /// them. It prevents checks from claiming an isolated execution while
    /// unrelated work may still write the same sources.
    pub(crate) claude_outstanding: ClaudeOutstandingWork,
    /// Original launcher executions whose provider output can still name a run.
    pub(crate) pending_launcher_outputs: BTreeMap<String, PendingLauncherOutput>,
    /// Process-local: what the recorder saw in turns no prompt owned, kept as
    /// unassigned and never credited, bounded and newest last.
    pub(crate) unassigned_claude_observations: VecDeque<UnassignedClaudeObservation>,
    pub(crate) agent_commands: Vec<AgentCommand>,
    pub(crate) codex_approval_policy: CodexApprovalPolicy,
    pub(crate) codex_reasoning_effort: CodexReasoningEffort,
    pub(crate) codex_sandbox_mode: CodexSandboxMode,
    /// The app-server profile whose Codex home holds this session's thread,
    /// fixed when the session attaches to an app-server before it has a
    /// thread. `None` for a thread created before profiles existed, which
    /// lives in the default home. See `codex/shared_profile.rs`.
    pub(crate) codex_thread_profile: Option<SharedCodexProfile>,
    /// The Codex account generation this thread was saved under
    /// (`codex::account`). `None` for a thread saved before generations
    /// existed, which counts as generation 0.
    pub(crate) codex_thread_account_generation: Option<u64>,
    pub(crate) external_session_id: Option<String>,
    pub(crate) gemini_conversation: Option<GeminiConversationState>,
    // Process-local generation bumped on every in-memory change to
    // `external_session_id` or `gemini_conversation`, paired with the last
    // durably committed witness to fast-path unchanged rows without ABA races.
    pub(crate) gemini_conversation_generation: u64,
    pub(crate) durable_gemini_conversation: Option<DurableGeminiConversation>,
    // Process-local owner of a speculative write to the bound conversation's row.
    pub(crate) gemini_override_reservation: Option<Uuid>,
    pub(crate) pending_claude_approvals: HashMap<String, ClaudePendingApproval>,
    pub(crate) pending_claude_user_inputs: HashMap<String, ClaudePendingUserInput>,
    pub(crate) pending_codex_approvals: HashMap<String, CodexPendingApproval>,
    pub(crate) pending_codex_user_inputs: HashMap<String, CodexPendingUserInput>,
    pub(crate) pending_codex_mcp_elicitations: HashMap<String, CodexPendingMcpElicitation>,
    pub(crate) pending_codex_app_requests: HashMap<String, CodexPendingAppRequest>,
    pub(crate) pending_acp_approvals: HashMap<String, AcpPendingApproval>,
    /// Arrival order for ACP permission requests. The map above owns the
    /// routing payload; this queue makes the protocol's multiple-pending
    /// behavior deterministic and prevents later requests from overtaking the
    /// first unresolved approval.
    pub(crate) pending_acp_approval_order: VecDeque<String>,
    /// FIFO follow-up prompts collected while the runtime is busy.
    pub(crate) queued_prompts: VecDeque<QueuedPromptRecord>,
    pub(crate) cancelled_typed_mailbox_messages: BTreeSet<String>,
    /// Original peer messages represented by a coalesced queued prompt, keyed
    /// by that prompt's stable id. Ordinary queued prompts have no entry.
    pub(crate) queued_peer_messages: HashMap<String, Vec<PendingPrompt>>,
    /// Queued prompts that may not be promoted until their exact content is
    /// durable, keyed by prompt id (`queued_prompt_durability.rs`). Empty for
    /// every ordinary prompt.
    pub(crate) queued_prompt_durability_holds: BTreeMap<String, QueuedPromptDurabilityHold>,
    /// Delivery receipts of receipted prompts, keyed by prompt id
    /// (`prompt_delivery.rs`). Empty for every ordinary prompt.
    pub(crate) prompt_deliveries: DeliveryReceipts,
    // Process-local identity of each promoted, still unsettled handoff by turn.
    pub(crate) live_prompt_attempts: rpds::RedBlackTreeMapSync<u64, LivePromptAttempt>,
    // Monotone across queue rollbacks. Rebuilt when loading the session.
    pub(crate) last_delivery_sequence: u64,
    // Local wait receipts only. Remote delivery history is retained separately.
    pub(crate) wait_prompt_ids: crate::prompt_queue::wait_delivery::WaitIndex,
    /// Exact human choices beside the existing queue/receipt owners. A choice
    /// is provenance for a new decision, never proof of an earlier delivery.
    pub(crate) human_queue_choices: BTreeMap<String, Value>,
    /// Process-local observations only; no receipt or dispatch authority.
    pub(crate) provider_handoff_observations: ProviderHandoffObservations,
    /// Global transcript position represented by `session.messages[0]`.
    ///
    /// Persisted sessions load only a bounded recent tail into memory. New
    /// sessions and fully localized remote sessions start at zero. Message
    /// deltas translate local vec indices through this offset so browser
    /// cursors keep using stable whole-transcript positions.
    pub(crate) message_start_index: usize,
    pub(crate) message_positions: HashMap<String, usize>,
    /// Present only for proxy sessions mirrored from a remote TermAl backend.
    pub(crate) remote_id: Option<String>,
    pub(crate) remote_session_id: Option<String>,
    pub(crate) runtime: SessionRuntime,
    /// Process-local selection applied at provider start/resume, never persisted.
    pub(crate) project_environment: AppliedProjectEnvironment,
    #[cfg(windows)]
    pub(crate) retained_dedicated_owners: Vec<RetainedDedicatedOwner>,
    /// Descriptor actually installed into the currently attached local agent
    /// runtime/thread. This process-local capability record is deliberately
    /// omitted from persistence and wire snapshots; it exists so a later
    /// clear/disable/delete can revoke a superseded grant against the binary
    /// and home that received it, and so Engram control/context work keeps the
    /// exact actor identity installed into that runtime.
    pub(crate) engram_mcp_installed: Option<EngramMcpInstalledDescriptor>,
    pub(crate) runtime_reset_required: bool,
    /// A settings-only Codex MCP config change, consumed before the next turn.
    /// The current turn retains its live approval and interaction ownership.
    pub(crate) codex_mcp_config_refresh_pending: bool,
    /// A stale Engram MCP runtime whose process termination failed and whose
    /// handle is retained for retry. Unlike an ordinary settings reset, its
    /// natural exit must preserve the automatic-resume safety latch.
    pub(crate) engram_mcp_runtime_quarantined: bool,
    /// Persisted explicit-resume guard. User Stop and failed stop persistence
    /// both block mailbox/workflow auto-dispatch until a manual user turn
    /// resets the latch in `start_turn_on_record`.
    pub(crate) orchestrator_auto_dispatch_blocked: bool,
    /// Why the latch above is set, kept until the pause is lifted. Absent for
    /// a pause recorded before reasons existed.
    pub(crate) queue_pause_reason: Option<QueuePauseReason>,
    /// In memory: the typed kind the provider reported for the current turn's
    /// failure, read when that failure pauses the queue. A new turn clears it.
    pub(crate) turn_failure_kind: Option<TurnFailureKind>,
    pub(crate) provider_capacity_retry: Option<ProviderCapacityRetry>,
    pub(crate) codex_terminal_identity_unresolved: bool,
    pub(crate) runtime_stop_in_progress: bool,
    /// Token-scoped owner for the runtime callback fence. The generation
    /// prevents a stale Stop/revocation completion from releasing a newer
    /// owner's fence after the runtime has been replaced.
    pub(crate) runtime_stop_owner: Option<RuntimeStopOwner>,
    /// Monotonic generation of actual runtime Stop ownership.
    pub(crate) runtime_stop_generation: u64,
    /// In memory: advanced by every pause of the queue, from any source, so a
    /// Resume's continuation bound to the pause it crossed is ended by a later
    /// pause even when the queue reads paused again (prompt_delivery.rs).
    pub(crate) auto_dispatch_pause_epoch: u64,
    // In-memory ownership of an operator Stop. Cleanup can reassert the
    // queue latch without superseding a Human Send accepted after that Stop.
    pub(crate) operator_stop_generation: u64,
    /// An immediate Engram MCP revocation arrived while an ordinary Stop owned
    /// the runtime callback fence. Stop completion consumes this marker: a
    /// successful Stop has no runtime left to revoke, while a failed Stop
    /// transfers its fence directly to the revocation teardown.
    pub(crate) engram_mcp_revocation_pending: bool,
    /// Terminal callbacks deferred while `runtime_stop_in_progress` was true. Each
    /// callback keeps the active-turn generation it observed so replay cannot land
    /// on a successor turn that reused the same persistent runtime token. Replayed
    /// in arrival order on dedicated stop failure so the session doesn't get stuck
    /// in a stale Active state or reconstruct the wrong terminal sequence when
    /// completion/error and runtime-exit both land during the shutdown window.
    pub(crate) deferred_stop_callbacks: Vec<DeferredStopCallback>,
    /// Process-local queued workflow records retained across an in-flight
    /// handoff (including Codex Fast background resolution or
    /// `DeferredStopCallback::TurnHandoff`), keyed by `active_turn_generation`.
    /// Removed on any terminal outcome or Stop callback discard; restored once
    /// only on a guarded, proven-unsent `Rejected` outcome.
    pub(crate) in_flight_boot_workflow_retries:
        HashMap<u64, crate::turn::InFlightBootWorkflowRetry>,
    /// Process-local reservation/consumption state for this boot's single
    /// leading-mailbox retry entitlement.
    pub(crate) boot_leading_mailbox_retry: crate::turn::BootLeadingMailboxRetryState,
    /// True only when `SessionStatus::Error` may be recovered by an unowned
    /// orphan scan (persisted pre-restart `Error` or explicit boot `Workflow`
    /// restoration). Cleared on every turn promotion so a new in-process
    /// `Error` cannot be picked up by an orphan scan.
    pub(crate) orphan_error_recovery_eligible: bool,
    /// Process-local identity of an active `DedicatedReset` owned by a
    /// rebindable wait carrier; cleared whenever stop ownership changes or clears.
    pub(crate) active_wait_carrier_dedicated_reset:
        Option<crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset>,
    /// Host-private Engram binding and open-turn state. It is persisted in the
    /// session row but never copied onto the wire-level `Session`.
    pub(crate) engram: EngramSessionState,
    pub(crate) hidden: bool,
    pub(crate) session: Session,
    /// Monotonic mutation stamp assigned by [`StateInner::next_mutation_stamp`]
    /// every time this record is handed out through one of the
    /// `session_mut*` helpers. Not persisted — stamps start at `0` on each
    /// process lifetime and the persist thread's watermark advances
    /// accordingly. A stamp strictly greater than the persist watermark
    /// means this record has in-memory changes that have not yet reached
    /// SQLite.
    pub(crate) mutation_stamp: u64,
    /// Process-local identity of this record's mutation-stamp sequence.
    /// Clones retain it; loading or creating a record starts a new sequence.
    pub(crate) persist_incarnation: Arc<()>,
    /// Last global mutation stamp at which the bounded composer history
    /// changed. The persist delta uses this independent watermark to keep the
    /// potentially large history out of hot session-metadata rewrites.
    pub(crate) prompt_history_mutation_stamp: u64,
}

/// Pre-promotion state captured before a queued prompt is promoted to an
/// active turn, so a failed persist commit can put the record back exactly
/// where it was instead of leaving a half-started turn in memory: head gone,
/// latch cleared, status Active, and nothing delivered to the runtime.
pub(crate) struct QueuePromotionSnapshot {
    pub(crate) work_binding: Option<EngramControlWorkBinding>,
    pub(crate) unheld_work_binding: Option<EngramControlWorkBinding>,
    pub(crate) named_root: Option<EngramNamedRootState>,
    pub(crate) pending_naming_selection: Option<EngramPendingNamingSelection>,
    pub(crate) named_root_continuations: BTreeMap<String, EngramNamedRootContinuation>,
    pub(crate) settled_named_root_continuations: Vec<EngramNamedRootSettledKey>,
    pub(crate) non_requeueable_named_root_receipts: BTreeSet<String>,
    pub(crate) restart_recovery: Option<SessionRestartRecovery>,
    pub(crate) unadmitted_active_turn: Option<EngramRuntimeObservedTurn>,
    queue_order: Vec<String>,
    pub(crate) body_sequence: SessionBodySequence,
    pub(crate) active_turn_generation: u64,
    pub(crate) human_prompt_turn: Option<HumanPromptTurn>,
    pub(crate) status: SessionStatus,
    pub(crate) preview: String,
    pub(crate) live_activity: Option<SessionLiveActivity>,
    pub(crate) auto_dispatch_blocked: bool,
    pub(crate) queue_pause_reason: Option<QueuePauseReason>,
    pub(crate) operator_paused: bool,
    pub(crate) pause_epoch: u64,
    pub(crate) active_turn_mailbox_notification: Option<MailboxNotificationDelivery>,
    pub(crate) active_turn_start_message_count: Option<usize>,
    // Appending the prompt message also appends composer history and resyncs
    // the retained-transcript projections; the rollback must undo those too.
    pub(crate) prompt_history: Vec<String>,
    pub(crate) prompt_history_mutation_stamp: u64,
    pub(crate) message_count: u32,
    pub(crate) messages_loaded: bool,
    // Promotion prunes the promoted entry's durability hold with the queue;
    // a restored entry gets its hold (an acknowledged marker) back.
    pub(crate) queued_prompt_durability_holds: BTreeMap<String, QueuedPromptDurabilityHold>,
    pub(crate) delivery_views: crate::prompt_queue::PromptDeliveryViews,
    // The promoted entry's delivery receipt names the turn it was promoted
    // under; a restored entry gets its receipt as it was before promotion.
    pub(crate) prompt_deliveries: DeliveryReceipts,
    // Process-local identity of each promoted, still unsettled handoff by turn.
    pub(crate) live_prompt_attempts: rpds::RedBlackTreeMapSync<u64, LivePromptAttempt>,
    // Local wait receipts only. Remote delivery history is retained separately.
    pub(crate) wait_prompt_ids: crate::prompt_queue::wait_delivery::WaitIndex,
}

/// Process-local witness of the exact `(external_session_id,
/// gemini_conversation)` pair durably committed for a session at a specific
/// `gemini_conversation_generation`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DurableGeminiConversation {
    pub(crate) external_session_id: Option<String>,
    pub(crate) conversation: Option<GeminiConversationState>,
    pub(crate) generation: u64,
}

impl SessionRecord {
    pub(crate) fn gemini_conversation_for(
        &self,
        external_id: &str,
    ) -> Option<&GeminiConversationState> {
        self.gemini_conversation.as_ref().filter(|conversation| {
            self.external_session_id.as_deref() == Some(external_id)
                && conversation.external_id == external_id
        })
    }

    pub(crate) fn mark_gemini_conversation_dirty(&mut self) {
        self.gemini_conversation_generation = self.gemini_conversation_generation.wrapping_add(1);
        if self
            .durable_gemini_conversation
            .as_ref()
            .is_some_and(|durable| durable.generation == self.gemini_conversation_generation)
        {
            self.durable_gemini_conversation = None;
        }
    }

    pub(crate) fn record_durable_gemini_conversation(
        &mut self,
        generation: u64,
        external_session_id: Option<String>,
        conversation: Option<GeminiConversationState>,
    ) {
        let current_conversation = self
            .gemini_conversation
            .as_ref()
            .filter(|state| self.external_session_id.as_deref() == Some(&state.external_id));
        if generation != self.gemini_conversation_generation
            || external_session_id != self.external_session_id
            || conversation.as_ref() != current_conversation
        {
            return;
        }
        self.durable_gemini_conversation = Some(DurableGeminiConversation {
            external_session_id,
            conversation,
            generation,
        });
    }

    pub(crate) fn gemini_conversation_is_durable(
        &self,
        external_id: &str,
        expected: &GeminiConversationState,
    ) -> bool {
        self.durable_gemini_conversation
            .as_ref()
            .is_some_and(|durable| {
                durable.generation == self.gemini_conversation_generation
                    && durable.external_session_id.as_deref() == Some(external_id)
                    && durable.conversation.as_ref() == Some(expected)
            })
    }

    pub(crate) fn mailbox_binding(&self) -> Option<&FederationMailboxBinding> {
        self.federation_mailbox_binding
            .as_ref()
            .or(self.federation_automatic_mailbox_binding.as_ref())
    }

    pub(crate) fn dedicated_cleanup_holds_admission(&self) -> bool {
        #[cfg(windows)]
        if self
            .runtime_stop_owner
            .as_ref()
            .is_some_and(|owner| owner.kind == RuntimeStopOwnerKind::DedicatedReset)
        {
            return true;
        }
        self.runtime.dedicated_cleanup_failure().is_some() || self.dedicated_predecessor_pending()
    }

    // Transcript observations may continue while exact cleanup remains retryable.
    pub(crate) fn runtime_projection_allowed(&self) -> bool {
        self.runtime.dedicated_cleanup_failure().is_none()
    }

    pub(crate) fn runtime_preview(&self, preview: String) -> String {
        if self.runtime_projection_allowed() && !self.codex_terminal_identity_unresolved {
            preview
        } else {
            self.session.preview.clone()
        }
    }

    pub(crate) fn projected_mailbox_participant_id(&self) -> Option<String> {
        self.mailbox_binding()
            .map(FederationMailboxBinding::participant_key)
            .or_else(|| {
                (!self.is_local_session())
                    .then(|| self.mirrored_mailbox_participant_id.clone())
                    .flatten()
            })
    }

    pub(crate) fn mark_session_role_compaction_refresh(&mut self) {
        self.session_role_notice.mark_compaction_refresh();
    }

    pub(crate) fn rollback_session_role_notice_for_unsent_turn(&mut self, turn_generation: u64) {
        self.session_role_notice
            .rollback_for_unsent_turn(turn_generation);
    }

    /// A prepared prompt owns the current named-root turn until provider enqueue.
    pub(crate) fn named_root_continuation_pending_provider(&self) -> bool {
        self.provider_handoff_observations
            .prepared
            .as_ref()
            .is_some_and(|prompt| {
                prompt.turn_generation == self.active_turn_generation
                    && self
                        .engram
                        .non_requeueable_named_root_receipts
                        .contains(&prompt.prompt_id)
            })
    }

    /// Clears the active-generation trace when its named-root prompt is proven
    /// unsent. Returns whether that provisional prompt owned the turn.
    pub(crate) fn discard_unsent_named_root_observation(&mut self) -> bool {
        if !self.named_root_continuation_pending_provider() {
            return false;
        }
        if self
            .engram
            .unadmitted_active_turn
            .as_ref()
            .is_some_and(|trace| trace.generation == self.active_turn_generation)
        {
            self.engram.unadmitted_active_turn = None;
        }
        true
    }

    pub(crate) fn clear_runtime(&mut self) {
        self.pending_launcher_outputs.clear();
        self.codex_terminal_identity_unresolved = false;
        self.codex_mcp_config_refresh_pending = false;
        #[cfg(windows)]
        self.retained_dedicated_owners
            .retain(|owner| !owner.tree.is_confirmed());
        self.runtime = SessionRuntime::None;
        if self.external_session_id.is_some() {
            self.session_role_notice.prepare_for_resumed_runtime();
        } else {
            self.session_role_notice.reset_for_new_runtime();
        }
        self.session.gemini_reasoning.clear_observation();
        self.engram_mcp_installed = None;
        // A runtime-started turn ends with its runtime.
        self.unmediated_claude_turn = None;
        // So does every Codex test carried until its runtime reports its end.
        EngramHost::runtime_cleared(self);
    }

    pub(crate) fn capture_queue_promotion_snapshot(&self) -> QueuePromotionSnapshot {
        QueuePromotionSnapshot {
            work_binding: self.engram.work_binding.clone(),
            unheld_work_binding: self.engram.unheld_work_binding.clone(),
            named_root: self.engram.named_root.clone(),
            pending_naming_selection: self.engram.pending_naming_selection.clone(),
            named_root_continuations: self.engram.named_root_continuations.clone(),
            settled_named_root_continuations: self.engram.settled_named_root_continuations.clone(),
            non_requeueable_named_root_receipts: self
                .engram
                .non_requeueable_named_root_receipts
                .clone(),
            restart_recovery: self.restart_recovery.clone(),
            unadmitted_active_turn: self.engram.unadmitted_active_turn.clone(),
            queue_order: self
                .queued_prompts
                .iter()
                .map(|queued| queued.pending_prompt.id.clone())
                .collect(),
            body_sequence: self.body_sequence.clone(),
            active_turn_generation: self.active_turn_generation,
            human_prompt_turn: self.human_prompt_turn.clone(),
            status: self.session.status,
            preview: self.session.preview.clone(),
            live_activity: self.session.live_activity.clone(),
            auto_dispatch_blocked: self.orchestrator_auto_dispatch_blocked,
            queue_pause_reason: self.queue_pause_reason.clone(),
            operator_paused: self.engram.operator_paused,
            pause_epoch: self.auto_dispatch_pause_epoch,
            active_turn_mailbox_notification: self.active_turn_mailbox_notification.clone(),
            active_turn_start_message_count: self.active_turn_start_message_count,
            prompt_history: self.session.prompt_history.clone(),
            prompt_history_mutation_stamp: self.prompt_history_mutation_stamp,
            message_count: self.session.message_count,
            messages_loaded: self.session.messages_loaded,
            queued_prompt_durability_holds: self.queued_prompt_durability_holds.clone(),
            delivery_views: self.session.prompt_deliveries.clone(),
            prompt_deliveries: self.prompt_deliveries.clone(),
            live_prompt_attempts: self.live_prompt_attempts.clone(),
            wait_prompt_ids: self.wait_prompt_ids.clone(),
        }
    }

    /// Undoes a promotion whose persist commit failed: drops the prompt
    /// message the promotion appended, returns the queue head to the front,
    /// and restores the captured fields including the explicit-resume latch.
    /// All stored history stays passive. A runtime spawned for the
    /// attempt is left attached; an idle session with a live runtime is an
    /// ordinary state and the next promotion reuses it.
    pub(crate) fn restore_queue_promotion(
        &mut self,
        snapshot: QueuePromotionSnapshot,
        queued: QueuedPromptRecord,
        started_message_id: &str,
    ) {
        self.body_sequence = snapshot.body_sequence;
        if let Some(position) = self
            .session
            .messages
            .iter()
            .rposition(|message| message.id() == started_message_id)
            .filter(|_| queued.promoted_message_index.is_none())
        {
            self.session.messages.remove(position);
            self.message_positions = build_message_positions(&self.session.messages);
            // Mirror of insert_message_on_record: the retained-window
            // projections follow the transcript, and the composer history
            // the insertion appended goes back to its captured contents and
            // persistence stamp so the retry does not record it twice.
            sync_retained_transcript_metadata(self);
        }
        self.session.message_count = snapshot.message_count;
        self.session.messages_loaded = snapshot.messages_loaded;
        self.session.prompt_history = snapshot.prompt_history;
        self.prompt_history_mutation_stamp = snapshot.prompt_history_mutation_stamp;
        if let Some(current) = self
            .queued_prompts
            .iter_mut()
            .find(|current| current.pending_prompt.id == queued.pending_prompt.id)
        {
            *current = queued;
        } else {
            let position = snapshot
                .queue_order
                .iter()
                .take_while(|id| *id != &queued.pending_prompt.id)
                .filter(|id| {
                    self.queued_prompts
                        .iter()
                        .any(|entry| &entry.pending_prompt.id == *id)
                })
                .count();
            self.queued_prompts.insert(position, queued);
        }
        // Holds of entries still queued come back; sync prunes the rest.
        self.queued_prompt_durability_holds = snapshot.queued_prompt_durability_holds;
        self.prompt_deliveries = snapshot.prompt_deliveries;
        self.live_prompt_attempts = snapshot.live_prompt_attempts;
        self.wait_prompt_ids = snapshot.wait_prompt_ids;
        self.engram.named_root_continuations = snapshot.named_root_continuations;
        self.engram.settled_named_root_continuations = snapshot.settled_named_root_continuations;
        self.engram.non_requeueable_named_root_receipts =
            snapshot.non_requeueable_named_root_receipts;
        self.session.prompt_deliveries = snapshot.delivery_views;
        sync_queue_metadata(self);
        self.session.status = snapshot.status;
        self.restart_recovery = snapshot.restart_recovery;
        self.active_turn_generation = snapshot.active_turn_generation;
        self.engram.unadmitted_active_turn = snapshot.unadmitted_active_turn;
        self.engram.work_binding = snapshot.work_binding;
        self.engram.unheld_work_binding = snapshot.unheld_work_binding;
        self.engram.named_root = snapshot.named_root;
        self.engram.pending_naming_selection = snapshot.pending_naming_selection;
        self.human_prompt_turn = snapshot.human_prompt_turn;
        self.file_change_tracking = None;
        self.session.preview = snapshot.preview;
        self.session.live_activity = snapshot.live_activity;
        self.active_turn_mailbox_notification = snapshot.active_turn_mailbox_notification;
        self.active_turn_start_message_count = snapshot.active_turn_start_message_count;
        self.orchestrator_auto_dispatch_blocked = snapshot.auto_dispatch_blocked;
        self.session.queue_paused = snapshot.auto_dispatch_blocked;
        self.queue_pause_reason = snapshot.queue_pause_reason;
        self.engram.operator_paused = snapshot.operator_paused;
        self.auto_dispatch_pause_epoch = snapshot.pause_epoch;
        self.session_role_notice.clear_in_flight();
    }

    /// Sets the explicit-resume latch and mirrors it onto the embedded
    /// session shape in the same step. The record flag is the authority;
    /// wire projections (`wire_session_from_record`, the metadata summary)
    /// re-derive `queue_paused` from it on every build, so the mirror here
    /// only keeps the in-record copy honest for readers that inspect
    /// `record.session` directly. Production code must flip the latch only
    /// through this helper.
    pub(crate) fn set_auto_dispatch_blocked(&mut self, blocked: bool) {
        self.orchestrator_auto_dispatch_blocked = blocked;
        self.session.queue_paused = blocked;
        if blocked {
            self.auto_dispatch_pause_epoch = self.auto_dispatch_pause_epoch.wrapping_add(1);
        }
        if !blocked {
            // Lifting the pause lifts an operator's pause with it, and the
            // source-observation hold that only an explicit Resume lifts.
            self.engram.operator_paused = false;
            self.queue_pause_reason = None;
        }
    }

    /// An operator's Stop pauses the queue, records `stop_requested` as the
    /// reason, and marks the pause as the operator's.
    pub(crate) fn pause_queue_for_operator_stop(&mut self) {
        self.pause_auto_dispatch(QueuePauseReason::now(QueuePauseCause::StopRequested));
        self.engram.operator_paused = true;
        self.operator_stop_generation = self.operator_stop_generation.wrapping_add(1);
    }

    /// Pauses the queue and records why, replacing any earlier reason, so a
    /// coordinator or the sender of a held wake can see the cause without
    /// reading this session. Production pauses go through here.
    pub(crate) fn pause_auto_dispatch(&mut self, reason: QueuePauseReason) {
        self.set_auto_dispatch_blocked(true);
        self.queue_pause_reason = Some(reason);
    }

    /// Pauses for a failed turn, with the typed kind its provider reported for
    /// this turn, if any, and the failure's redacted one-line summary. A
    /// provider-capacity pause that its automatic retry owns keeps that cause,
    /// so the reason does not claim the queue waits for someone to look.
    /// `summary` is the failure's `queue_pause_summary`, computed before the
    /// state lock was taken.
    pub(crate) fn pause_auto_dispatch_for_turn(
        &mut self,
        cause: QueuePauseCause,
        summary: Option<String>,
    ) {
        let kind = self.turn_failure_kind.take();
        let capacity_owns_pause = self.provider_capacity_retry.is_some()
            && self
                .queue_pause_reason
                .as_ref()
                .is_some_and(|reason| reason.cause == QueuePauseCause::ProviderCapacity);
        let cause = if capacity_owns_pause {
            QueuePauseCause::ProviderCapacity
        } else {
            cause
        };
        self.pause_auto_dispatch(QueuePauseReason::turn(cause, kind, summary));
    }

    pub(crate) fn clear_runtime_reset(&mut self) {
        self.runtime_reset_required = false;
        self.engram_mcp_runtime_quarantined = false;
    }

    pub(crate) fn claim_runtime_stop(
        &mut self,
        kind: RuntimeStopOwnerKind,
        token: RuntimeToken,
    ) -> u64 {
        let generation = self.runtime_stop_generation.wrapping_add(1).max(1);
        if kind == RuntimeStopOwnerKind::LostRuntimeTerminalization {
            crate::prompt_queue::wait_delivery::transfer_refusing_turn(self, generation);
        }
        self.runtime_stop_generation = generation;
        self.runtime_stop_in_progress = true;
        self.active_wait_carrier_dedicated_reset = None;
        self.runtime_stop_owner = Some(RuntimeStopOwner {
            kind,
            token: Some(token),
            generation,
        });
        generation
    }

    /// Claims stop ownership for a session whose runtime handle has already
    /// disappeared. The generation fences the off-lock cleanup without
    /// fabricating an agent-specific runtime token.
    pub(crate) fn claim_missing_runtime_stop(&mut self, kind: RuntimeStopOwnerKind) -> u64 {
        let generation = self.runtime_stop_generation.wrapping_add(1).max(1);
        if kind == RuntimeStopOwnerKind::LostRuntimeTerminalization {
            crate::prompt_queue::wait_delivery::transfer_refusing_turn(self, generation);
        }
        self.runtime_stop_generation = generation;
        self.runtime_stop_in_progress = true;
        self.active_wait_carrier_dedicated_reset = None;
        self.runtime_stop_owner = Some(RuntimeStopOwner {
            kind,
            token: None,
            generation,
        });
        generation
    }

    pub(crate) fn clear_runtime_stop(&mut self) {
        // A non-operator terminalization can drain before the writer replies.
        // Transfer only unpromoted waits to the successor drain. Operator
        // Stop withdraws its rows instead and never inherits the old wake.
        if self
            .runtime_stop_owner
            .as_ref()
            .is_some_and(|owner| match owner.kind {
                RuntimeStopOwnerKind::EngramMcpRevocation
                | RuntimeStopOwnerKind::LostRuntimeTerminalization => true,
                #[cfg(windows)]
                RuntimeStopOwnerKind::DedicatedReset => true,
                _ => false,
            })
        {
            for queued in &self.queued_prompts {
                let id = &queued.pending_prompt.id;
                if let Some(d) = self.prompt_deliveries.get(id)
                    && d.turn_generation.is_none()
                    && let Some(wait) = &d.wait_resume
                    && wait.stop_generation != self.runtime_stop_generation
                    && let Some(wait) = self
                        .prompt_deliveries
                        .get_mut(id)
                        .and_then(|d| d.wait_resume.as_mut())
                {
                    crate::prompt_queue::wait_delivery::transfer_row_generation(
                        wait,
                        self.runtime_stop_generation,
                    );
                }
            }
        }
        self.runtime_stop_in_progress = false;
        self.runtime_stop_owner = None;
        self.active_wait_carrier_dedicated_reset = None;
        self.engram_mcp_revocation_pending = false;
    }

    pub(crate) fn runtime_stop_is_owned_by(
        &self,
        kind: RuntimeStopOwnerKind,
        token: &RuntimeToken,
        generation: u64,
    ) -> bool {
        self.runtime_stop_owner.as_ref().is_some_and(|owner| {
            owner.kind == kind
                && owner.token.as_ref() == Some(token)
                && owner.generation == generation
        })
    }

    pub(crate) fn missing_runtime_stop_is_owned_by(
        &self,
        kind: RuntimeStopOwnerKind,
        generation: u64,
    ) -> bool {
        self.runtime_stop_owner.as_ref().is_some_and(|owner| {
            owner.kind == kind && owner.token.is_none() && owner.generation == generation
        })
    }

    /// Returns the paired remote identity when this record is a valid proxy.
    pub(crate) fn remote_proxy_identity(&self) -> Result<Option<(&str, &str)>> {
        validate_remote_proxy_identity(self.remote_id.as_deref(), self.remote_session_id.as_deref())
    }

    /// Returns whether remote proxy.
    pub(crate) fn is_remote_proxy(&self) -> bool {
        self.remote_proxy_identity()
            .is_ok_and(|identity| identity.is_some())
    }

    /// Returns whether this record has the canonical local identity.
    ///
    /// An invalid partial remote identity is deliberately neither local nor a
    /// remote proxy, so local-only paths fail closed instead of acting on it.
    pub(crate) fn is_local_session(&self) -> bool {
        self.remote_proxy_identity()
            .is_ok_and(|identity| identity.is_none())
    }
}
