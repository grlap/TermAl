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
// concurrency limits and `ACTIVE_TURN_FILE_CHANGE_GRACE`. Twelve children
// are split from the former single state.rs; six (accessors, boot,
// broadcast_diff, broadcast_worker, inner_methods and lock_observer) were
// files beside it, named state_*.rs; app_boot and sse_broadcast were files
// at the top of src/. Those two are declared pub(crate) and nothing of
// theirs is re-exported here: their items are named by path, as
// state::app_boot::item, or through the test-build imports in main.rs. The
// methods of `StateInner` and of `AppState` that are not in the children
// live outside this module, in the files of the areas they serve.
//
// Children:
// - app_state: the `AppState` struct.
// - app_boot: the `AppState` constructor, the single entry point for
//   bringing a fresh or restored state into a ready-to-serve shape.
// - accessors: the read side of `AppState`, with the state snapshot
//   builders.
// - inner: the `StateInner` struct, its constructor and the bookkeeping of
//   each remote's applied revisions.
// - inner_methods: the bulk of `StateInner`'s methods, collecting the
//   persist delta and the markers of a delegated child session.
// - boot: the boot-time helpers of `StateInner`, run before the server
//   serves requests.
// - session_record: `SessionRecord` and its methods.
// - mutex: `StateMutex`, its guard and the reports of long waits and holds.
// - lock_observer: bounded advisory evidence of the state mutex's holds
//   and waits.
// - broadcast: the broadcaster's mailbox and the channels it publishes to.
// - broadcast_worker: the immutable state cuts and the broadcaster's
//   worker.
// - broadcast_diff: the broadcaster's `stateDiff` producer.
// - sse_broadcast: the commit, persist and SSE broadcast pipeline of
//   `AppState`.
// - remote_delta_replay: suppressing exact redeliveries of a remote's
//   deltas.
// - persist_delta: what the persist thread is asked and what it writes.
// - readiness: the agent readiness cache.
// - stop: the options of a session stop and the owner of a runtime stop.
// - normalize: normalizing remote configs and workspace layout paths.
// - reset_fences: the per-project fences of an Engram connection reset.
// - codex_fork: what a forked Codex session takes from the fork's reply.

use std::time::Duration;

mod accessors;
mod app_state;
mod boot;
mod broadcast;
mod broadcast_diff;
mod broadcast_worker;
mod codex_fork;
mod inner;
mod inner_methods;
mod lock_observer;
mod mutex;
mod normalize;
mod persist_delta;
mod readiness;
mod remote_delta_replay;
mod reset_fences;
mod session_record;
mod stop;

// Named by path from outside; see the header.
pub(crate) mod app_boot;
pub(crate) mod sse_broadcast;

// What the rest of termal uses from the child modules.
pub(crate) use self::accessors::{
    SESSION_HISTORY_PAGE_MAX_MESSAGES, SESSION_TAIL_DEFAULT_MESSAGES,
    SESSION_TAIL_HYDRATION_MAX_MESSAGES, is_recoverable_remote_tail_miss,
};
pub(crate) use self::app_state::AppState;
pub(crate) use self::broadcast::{
    NativeSseStreamEvent, SseStreamEvent, StateBroadcastMailbox, StateBroadcastSenders,
    StateBroadcastWork, forward_state_broadcast_work,
};
pub(crate) use self::broadcast_worker::{
    ImmutableStateSnapshot, StateBroadcastWorker, StateProjectionCache,
};
pub(crate) use self::codex_fork::{
    codex_approval_policy_from_json_value, codex_reasoning_effort_from_json_value,
    codex_sandbox_mode_from_json_value, default_forked_codex_session_name,
    resolve_forked_codex_workdir,
};
pub(crate) use self::inner::{RuntimeMatchOutcome, StateInner, bootstrap_default_local_state};
pub(crate) use self::inner_methods::{
    acknowledge_persisted_observations,
    collect_persist_delta_from_shared_state_with_prompt_history_carry,
    is_delegated_child_bootstrap_title, mark_persisted_observations_uncertain,
    record_persisted_gemini_conversations, retain_unpersisted_session_changes,
    trim_cold_transcript_candidates_from_shared_state,
    trim_persisted_session_tails_from_shared_state,
};
pub(crate) use self::lock_observer::{
    StateLockBlock, StateLockObserver, StateLockSpan, next_state_lock_epoch,
};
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
pub(crate) use self::{
    accessors::*, broadcast::*, broadcast_diff::*, broadcast_worker::*, inner_methods::*,
    lock_observer::*, mutex::*, readiness::*, remote_delta_replay::*,
};

pub(crate) const SESSION_NOT_RUNNING_CONFLICT_MESSAGE: &str = "session is not currently running";
pub(crate) const TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT: usize = 4;
pub(crate) const TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT: usize = 4;

pub(crate) const ACTIVE_TURN_FILE_CHANGE_GRACE: Duration = Duration::from_millis(750);
