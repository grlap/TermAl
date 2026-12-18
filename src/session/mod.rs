// Session handling: what the backend does to one session, one child per
// responsibility:
// - runtime: the runtime handle types a session record can point to and the
//   process kill utilities;
// - crud: creation and configuration of sessions, projects and the global
//   settings;
// - config: per-session settings overrides and model-option refresh;
// - lifecycle: kill, stop and cancel-queued-prompt;
// - stop_idle_wait: Stop on an Idle session that waits for automatic work;
// - restart_recovery: the one recovery opening after a restart notice;
// - identity: message ids, agent-side session ids and Codex thread state;
// - messages: the transcript mutations every runtime event handler calls;
// - interaction: approvals, user input, elicitation, queued prompts and
//   preview text on one session record;
// - markers: conversation marker CRUD;
// - history: a history page from the resident tail and the durable prefix;
// - body_sequence: process-local transcript ordering;
// - sync: runtime-reported session facts mirrored on the record.
//
// The thirteen are private. This module re-exports by name what production
// code in the rest of termal takes from them. Under cfg(test) it also
// re-exports six children whole (crud, history, interaction, lifecycle,
// markers and runtime), which the crate root globbed for the test tree, and
// one name of config that tests take by path.
//
// The children were modules of src/, the files session_*.rs.

mod body_sequence;
mod config;
mod crud;
mod history;
mod identity;
mod interaction;
mod lifecycle;
mod markers;
mod messages;
mod restart_recovery;
mod runtime;
mod stop_idle_wait;
mod sync;

pub(crate) use self::body_sequence::{SessionBodySequence, normalize_body_sequence_pair};
pub(crate) use self::config::normalize_session_role;
pub(crate) use self::crud::{MAX_DEFAULT_MODEL_CHARS, validate_claude_default_model_preference};
pub(crate) use self::history::{LocalSessionTailWindow, SessionHistorySelector};
pub(crate) use self::interaction::{
    QueuedPromptRecord, QueuedPromptSource, approval_preview_text, clear_all_pending_requests,
    clear_queued_prompts_by_source, clear_stopped_orchestrator_queued_prompts,
    codex_app_request_preview_text, dedupe_agent_commands, mcp_elicitation_request_preview_text,
    merge_agent_commands, normalized_codex_thread_state, prioritize_user_queued_prompts,
    projected_pending_prompt_identities, projected_pending_prompts,
    queue_orchestrator_prompt_on_record, queue_prompt_on_record_with_source,
    record_has_archived_codex_thread, set_approval_decision_on_record,
    set_codex_app_request_state_on_record, set_mcp_elicitation_request_state_on_record,
    set_record_codex_thread_state, set_record_external_session_id,
    set_user_input_request_state_on_record, sync_codex_thread_state, sync_pending_prompts,
    sync_queue_metadata, sync_session_interaction_state, user_input_request_preview_text,
};
pub(crate) use self::lifecycle::{OperatorStopFence, StopWithdrawalOwner};
pub(crate) use self::markers::normalize_conversation_marker_color;
pub(crate) use self::restart_recovery::{SessionRestartRecovery, restart_recovery_is_suppressed};
pub(crate) use self::runtime::{
    AcpAgent, AcpRuntimeHandle, ClaudeRuntimeHandle, CodexRuntimeHandle, CodexThreadActionContext,
    DeferredStopCallback, KillableRuntime, RuntimeToken, SessionRuntime, SharedCodexRuntime,
    SharedCodexSessionHandle, SharedCodexStdoutActivityState, kill_child_process,
    shutdown_removed_runtime, shutdown_terminal_delegation_child_runtime,
    wait_for_shared_child_exit_timeout,
};

#[cfg(test)]
pub(crate) use self::config::MAX_SESSION_ROLE_UTF16_UNITS;
#[cfg(test)]
pub(crate) use self::{crud::*, history::*, interaction::*, lifecycle::*, markers::*, runtime::*};
