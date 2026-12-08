/*
State and persistence core
                 +------------------------+
REST / runtimes ->| AppState              |-> stream_events (state + delta, in order)
remote bridge  -> | - coordination shell  |-> file_events
                  | - remote registry      |
                  | - shared Codex runtime |
                  +-----------+------------+
                              |
                              v
                       +------+------+
                       | StateInner  |
                       | projects    |
                       | sessions    |
                       | orchestrators
                       | workspaces  |
                       +------+------+
                              |
                              v
                    ~/.termal/termal.sqlite
AppState owns live coordination primitives that should not be serialized.
StateInner is the durable model plus counters and indexes protected by one
mutex.
*/

// This file is the module's parent: it declares the child modules, one per
// area, re-exports what the rest of termal names, and keeps four constants:
// `SESSION_NOT_RUNNING_CONFLICT_MESSAGE`, the two terminal command
// concurrency limits and `ACTIVE_TURN_FILE_CHANGE_GRACE`. The children are
// split from the former single state.rs. The other methods of `StateInner`
// (state_inner.rs, state_boot.rs and the areas' own files) and the methods
// of `AppState`, except a test helper in app_state.rs, live outside this
// module.
//
// Children:
// - app_state: the `AppState` struct.
// - inner: the `StateInner` struct, its constructor and the bookkeeping of
//   each remote's applied revisions.
// - session_record: `SessionRecord` and its methods.
// - mutex: `StateMutex`, its guard and the reports of long waits and holds.
// - broadcast: the broadcaster's mailbox and the channels it publishes to.
// - remote_delta_replay: suppressing exact redeliveries of a remote's
//   deltas.
// - persist_delta: what the persist thread is asked and what it writes.
// - readiness: the agent readiness cache.
// - stop: the options of a session stop and the owner of a runtime stop.
// - normalize: normalizing remote configs and workspace layout paths.
// - reset_fences: the per-project fences of an Engram connection reset.
// - codex_fork: what a forked Codex session takes from the fork's reply.

use std::time::Duration;

mod app_state;
mod broadcast;
mod codex_fork;
mod inner;
mod mutex;
mod normalize;
mod persist_delta;
mod readiness;
mod remote_delta_replay;
mod reset_fences;
mod session_record;
mod stop;

// What the rest of termal uses from the child modules.
pub(crate) use self::app_state::AppState;
pub(crate) use self::broadcast::{
    SseStreamEvent, StateBroadcastMailbox, StateBroadcastSenders, StateBroadcastWork,
    forward_state_broadcast_work,
};
pub(crate) use self::codex_fork::{
    codex_approval_policy_from_json_value, codex_reasoning_effort_from_json_value,
    codex_sandbox_mode_from_json_value, default_forked_codex_session_name,
    resolve_forked_codex_workdir,
};
pub(crate) use self::inner::{RuntimeMatchOutcome, StateInner, bootstrap_default_local_state};
pub(crate) use self::mutex::{FileChangeTrackingDiagnostic, StateMutex, StateMutexGuard};
pub(crate) use self::normalize::{
    collect_workspace_layout_summaries, normalize_local_user_facing_path, normalize_remote_configs,
    normalize_workspace_layout_paths, validate_persisted_remote_configs,
};
pub(crate) use self::persist_delta::{
    PersistCandidateMaterialization, PersistDelegationCandidate, PersistDelta, PersistDeltaPlan,
    PersistRequest, PersistSessionCandidate,
};
pub(crate) use self::readiness::{AgentReadinessCache, fresh_agent_readiness_cache};
pub(crate) use self::remote_delta_replay::{
    RemoteDeltaHydrationKey, RemoteDeltaReplayCache, RemoteDeltaReplayKey, RemoteDeltaReplayPayload,
};
pub(crate) use self::reset_fences::EngramProjectResetFences;
pub(crate) use self::session_record::{
    DurableGeminiConversation, EngramMcpInstalledDescriptor, QueuePromotionSnapshot, SessionRecord,
};
pub(crate) use self::stop::{RuntimeStopOwnerKind, StopSessionOptions};

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::{broadcast::*, mutex::*, readiness::*, remote_delta_replay::*};

pub(crate) const SESSION_NOT_RUNNING_CONFLICT_MESSAGE: &str = "session is not currently running";
pub(crate) const TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT: usize = 4;
pub(crate) const TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT: usize = 4;

pub(crate) const ACTIVE_TURN_FILE_CHANGE_GRACE: Duration = Duration::from_millis(750);
