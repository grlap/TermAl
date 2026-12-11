// One turn of a session, from its start to its end. Three children:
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

mod turn_dispatch;
mod turn_lifecycle;

// Named by path from outside; see the header.
pub(crate) mod recorders;

pub(crate) use self::turn_dispatch::{
    CodexServiceTierPreparation, QueuedDrainOwner, QueuedResumeIntent, StartedQueuedTurn,
    claude_reset_needs_off_lock_cleanup, ordinary_queue_dispatch_is_held,
};
pub(crate) use self::turn_lifecycle::{
    EngramMcpRuntimeRevocationBatch, EngramMcpRuntimeRevocationOutcome,
    EngramMcpRuntimeRevocationShutdown, EngramMcpRuntimeRevocationShutdownBatch,
    claim_engram_mcp_runtime_revocations_locked, rollback_engram_mcp_runtime_revocations_locked,
    take_pending_engram_mcp_revocation_after_stop_failure_locked,
};

#[cfg(test)]
pub(crate) use self::{turn_dispatch::*, turn_lifecycle::*};
