// What surrounds a session's prompt queue. Twelve children:
// - workflow_waits: native drains held by a member Workflow Stop;
// - wait_delivery: native wait milestones across queue and runtime receipts;
// - human_prompts: explicit Human intake and exact ordinary promotion;
// - human_queue_choices: the explicit exact-content choice on the queue
//   Resume action;
// - prompt_delivery: the durable delivery receipt of a host-dispatched
//   prompt;
// - prompt_delivery_shutdown: what host shutdown does with a dispatch its
//   caller still holds unsent: the prompt returns to the queue as pending,
//   or leaves the queue with an ambiguous receipt when its effect evidence
//   is unknown, or otherwise with a rejected receipt when it is a one-shot
//   named-root continuation;
// - queued_prompt_durability: the opt-in durability prerequisite of a
//   queued prompt;
// - selection: ordinary queue selection: which queued entry is runnable
//   and which one is next, and two checks beside it, for an orphaned
//   workflow entry and for a project reset in progress;
// - queued_turn_owner: exact ordinary queue ownership across off-lock
//   preparation and WAL acknowledgement, and the slot that carries a turn
//   dispatch deferred while a Stop is in progress;
// - provider_capacity_retry: capacity recovery's bounded Resume budget;
// - queue_pause_reason: the typed reason a session's queue was paused for,
//   and the bounded failure kind a failed turn carries into it;
// - queue_resume_all: the operator's bulk Resume: a plan that marks paused
//   local root session queues resume or skip, and the run that attempts
//   the ones marked resume within its time budget.
//
// Does not own: the queue itself (src/session/interaction.rs), the turn
// kickoff and the queued-turn dispatcher (src/turn/turn_dispatch.rs), a
// local session's queue Resume (src/session/lifecycle.rs), or the pause
// writer (src/state/session_record.rs).
//
// selection was src/engram_control_mode.rs and queued_turn_owner
// src/engram_queued_admission.rs; each other child was the file of its own
// name in src/.

mod delivery_views;
mod human_prompts;
mod human_queue_choices;
mod prompt_delivery;
mod prompt_delivery_shutdown;
mod provider_capacity_retry;
mod queue_pause_reason;
mod queue_resume_all;
mod queued_prompt_durability;
mod queued_turn_owner;
mod selection;
pub(crate) mod wait_delivery;
pub(crate) mod workflow_waits;

// Session snapshots, promotion rollback and persisted rows retain the same
// immutable root. Updating one key shares untouched nodes and receipt values.
pub(crate) type DeliveryReceipts = rpds::RedBlackTreeMapSync<String, PromptDelivery>;
pub(crate) use self::delivery_views::PromptDeliveryViews;
pub(crate) use self::human_prompts::{
    BootHumanSendCarrier, HUMAN_PROMPT_PERSISTENCE_BUDGET, HumanIntakeGenerations,
    HumanPromptDrain, HumanPromptOwnerChanged, HumanPromptPersistenceImage, HumanPromptTurn,
    HumanResetTarget, explicit_human_request, human_position_may_start,
    human_prompt_handoff_allowed, human_prompt_turn_is_current, require_human_runtime_reset_owner,
};
#[cfg(windows)]
pub(crate) use self::human_prompts::{capture_human_reset_resume, transfer_human_reset_resume};
pub(crate) use self::human_queue_choices::{
    HumanResumeOwner, ordinary_known_unpromoted_head, selected_ordinary_resume_matches,
};
#[cfg(test)]
pub(crate) use self::prompt_delivery::PromptDeliveryView;
pub(crate) use self::prompt_delivery::{
    CodexPromptReceipt, LivePromptAttempt, PromotedPromptReceiptOwner, PromptDelivery,
    PromptDeliveryDisposition, PromptDeliveryOutcome, PromptRuntimeWrite,
    ProviderHandoffHistoryView, ProviderHandoffObservations, ProviderHandoffOutcome,
    ProviderHandoffPrompt, ProviderHandoffView, QUEUE_REMOVAL_UNSENT_REASON, ReceiptedResume,
    apply_prompt_delivery_outcome, claude_lifecycle_receipt_uuid, discard_deferred_stop_callbacks,
    handing_off_head, keep_delivery_history_of_removed_row, mark_prompt_delivery_promoted,
    observe_provider_handoff, prune_prompt_deliveries,
    queue_receipted_orchestrator_prompt_on_record, receipted_head_awaiting_write_ahead,
    receipted_prompt_intent, receipted_resume_identity, session_has_runnable_queued_prompt,
    settle_prompt_deliveries_after_load, settle_removed_handing_off_head,
    settle_retired_runtime_attempt, sync_prompt_delivery_view,
};
#[cfg(test)]
pub(crate) use self::prompt_delivery::{
    PROMPT_DELIVERY_SETTLED_LIMIT, PromptDeliveryResume, TEST_RECEIPT_WORK, TEST_SETTLEMENT_VISITS,
    TEST_WAIT_OUTPUT,
};
pub(crate) use self::provider_capacity_retry::{
    ProviderCapacityRetry, RuntimeRetrySlot, RuntimeRetrySlots, clear_provider_capacity_retry,
    is_typed_provider_capacity, provider_capacity_resume_owned,
};
pub(crate) use self::queue_pause_reason::{
    QueuePauseCause, QueuePauseReason, TurnFailureKind, queue_pause_summary,
};
pub(crate) use self::queue_resume_all::{RESUME_PAUSED_CALL_TIMEOUT, resume_paused_queues};
pub(crate) use self::queued_prompt_durability::{
    InFlightWaitBehindPredecessorGuard, QUEUED_PROMPT_DURABILITY_BUDGET,
    QueuedPromptDurabilityHold, promote_ready_wait_behind_predecessor_to_boot_owned_locked,
    prune_queued_prompt_durability_holds, queue_durable_orchestrator_prompt_on_record,
    queued_head_durability_resume_refusal, queued_head_held_for_durability,
    queued_prompt_durability_content, queued_prompt_durability_fence_content,
    queued_prompt_durability_persisted_content, queued_prompt_durability_resume_refusal,
    queued_prompt_has_durability_hold, queued_prompt_held_for_durability,
    queued_prompt_kept_standalone, take_ready_wait_behind_predecessor_target_after_removal_locked,
};
pub(crate) use self::queued_turn_owner::{DeferredTurnHandoff, QueuedTurnOwner};
pub(crate) use self::selection::{
    dispatch_queue_position, ordinary_queue_entry_is_runnable, ordinary_queue_position,
    queue_has_orphaned_workflow, session_resource_reset_in_progress,
};

#[cfg(test)]
pub(crate) use self::{
    human_prompts::*, human_queue_choices::*, prompt_delivery::*, provider_capacity_retry::*,
    queue_resume_all::*, queued_prompt_durability::*,
};
