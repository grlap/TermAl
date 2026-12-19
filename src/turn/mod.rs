// One turn of a session, from its start to its end. Four children:
// - boot_deferral: pre-readiness queue-dispatch hold, typed boot-deferred
//   ordinary wake records, and boot-release replay;
// - turn_dispatch: turn kickoff and the queued-turn dispatcher: the entry
//   path that takes a prompt for a session and either starts a turn on its
//   runtime or queues the prompt, and the drain that starts the next queued
//   turn;
// - turn_lifecycle: the turn state machine, guarded by the runtime token,
//   and the registers of pending approvals and other interaction requests;
//   it also holds the revocation of runtimes whose Engram MCP descriptor a
//   settings change made stale (EngramMcpRuntimeRevocation*);
// - recorders: the turn recorders, the vocabulary every agent-runtime
//   handler uses to deposit events as `Message` entries in a session
//   transcript.
//
// turn_dispatch and turn_lifecycle are private. This module re-exports by
// name what production code in the rest of termal takes from them, and
// under cfg(test) re-exports every crate-visible item of both, as the crate
// root globbed them for the test build. recorders is declared pub(crate)
// and nothing of it is re-exported here: its items are named by path, as
// turn::recorders::item, or through the import in main.rs.
//
// Does not own: the queue (src/session/interaction.rs) or what surrounds it
// (src/prompt_queue/), the runtime handles (src/session/runtime.rs), a
// session's kill and stop (src/session/lifecycle.rs), the agent drivers
// (src/claude/, src/codex/, src/acp/), or src/turns.rs, which holds the
// blocking turn runner of the REPL, application preferences and shared
// helpers.
//
// The children were the files of the same names in src/.

mod boot_deferral;
mod turn_dispatch;
mod turn_lifecycle;

// Named by path from outside; see the header.
pub(crate) mod recorders;

pub(crate) use self::boot_deferral::{
    BOOT_QUEUE_RECOVERY_RESUME_REFUSAL, BootAllUnreadCarrierIdentity, BootAllUnreadProofAttempt,
    BootAllUnreadProvedBoundary, BootAllUnreadRecoveredBoundary, BootAllUnreadRowProofState,
    BootDeferredOrdinaryWake, BootLeadingMailboxRetryGuard, BootLeadingMailboxRetryState,
    BootSessionRecoveryHold, BootSessionRecoveryPhase, InFlightBootWorkflowRetry,
    MAX_CARRIER_HEAD_RECAPTURE_ATTEMPTS, attach_boot_deferred_in_flight_wait_guards,
    boot_deferred_human_send_can_reach_human_head_locked,
    claim_boot_deferred_in_flight_wait_tokens_locked,
    has_live_boot_deferred_wait_activation_locked, ordinary_queue_dispatch_is_held,
    ordinary_queue_dispatch_is_held_without_boot, pause_after_completed_reset_if_still_owned,
    queue_has_orphaned_workflow_locked, record_boot_deferred_automatic_human_wake_locked,
    record_boot_deferred_ordinary_wake_locked, record_boot_deferred_owned_wake_locked,
    record_boot_deferred_receipted_wait_wake_locked, session_can_cold_orphan_recover_workflow,
};
pub(crate) use self::turn_dispatch::{
    CodexServiceTierPreparation, QueuedDrainOwner, QueuedResumeIntent, StartedQueuedTurn,
    claude_reset_needs_off_lock_cleanup,
};
pub(crate) use self::turn_lifecycle::{
    EngramMcpRuntimeRevocationBatch, EngramMcpRuntimeRevocationOutcome,
    EngramMcpRuntimeRevocationShutdown, EngramMcpRuntimeRevocationShutdownBatch,
    EngramMcpRuntimeRevocationTarget, claim_engram_mcp_runtime_revocations_locked,
    rollback_engram_mcp_runtime_revocations_locked,
};

#[cfg(test)]
pub(crate) use self::{boot_deferral::*, turn_dispatch::*, turn_lifecycle::*};
