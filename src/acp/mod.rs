// The ACP (Agent Client Protocol) runtime for Gemini CLI, Cursor, OpenCode
// and Kimi: launching the agent process with its threads, the handshake,
// preparing and configuring the session, the prompt and cancel commands,
// handling what the agent sends, the JSON-RPC request plumbing, OpenCode's
// dynamic configuration, and the previews for the approval card. Does
// not own executable discovery and launch construction (the agents'
// boundary files) or the ACP protocol types (`AcpRuntimeCommand`,
// `AcpPromptCommand`, `AcpPendingApproval`, `AcpRuntimeState`,
// `AcpTurnState`, `AcpJsonRpcError`, `AcpResponseError`,
// `PendingAcpJsonRpcRequest`), which stay in runtime/mod.rs next to the Codex
// and Claude types.
//
// This file is the module's parent: it declares the child modules, one per
// area, re-exports what the rest of termal names, and keeps the two
// length limits for option text that opencode_config.rs applies. The
// children are split from the former single acp.rs.
//
// Children:
// - spawn: the agent process and its writer, reader, stderr and exit
//   threads; `initialize` and authentication.
// - prompt: the prompt and cancel commands, and the in-flight flag a
//   graceful stop waits on.
// - session_setup: resuming, loading or starting the session and applying
//   its model and mode.
// - config_refresh: the session config refresh command.
// - gemini_guards: Gemini's deferrals, discovery window and refresh budget.
// - messages: one message from the agent: replies, the permission
//   requests TermAl answers at admission, Gemini's config notifications.
// - requests: a request from the agent after admission, and choosing the
//   permission option that answers one.
// - notifications: a notification from the agent.
// - session_update: applying a `session/update` to the transcript.
// - tool_calls: what a tool-call update says, and finishing its command.
// - json_rpc: sending a request, waiting for its reply, failing what is
//   pending.
// - opencode_config: OpenCode's dynamic configuration: reconciling and
//   applying it, waiting for its notifications, recovering dependent
//   options, and the bounded parsing of ACP configuration options.
// - permission_summary: bounded, readable previews for the shared ACP
//   approval card.
//
// Protocol flow contract
// ----------------------
//
// Every ACP session goes through a strictly ordered handshake before it
// can dispatch a prompt. The writer thread sends the first two phases when
// the runtime starts, failing the runtime (and the session) if either
// errors; the session phases run when the first prompt or a config refresh
// prepares the session:
//
// 1. **initialize** — send `initialize` with our protocol version and
//    capability declaration; receive the agent's capabilities +
//    supported auth methods.
// 2. **authenticate** (optional) — if the agent advertises the auth
//    method TermAl uses for it, send `authenticate` and wait for success
//    before proceeding.
// 3. **session/resume, session/load, or session/new** — use resume when
//    explicitly advertised, otherwise use explicitly advertised load support.
//    A saved id with neither capability is an error, not permission to probe
//    or start over. Continuation failures preserve the id for every agent;
//    session/new is only for a conversation without an existing external id.
// 4. **configuration** — apply the user's saved model and mode
//    (`session/set_config_option`, or the agent's own steps) before the
//    first prompt so the agent doesn't default to something the user
//    didn't pick.
// 5. **normal operation** — `session/prompt`, `session/request_permission`
//    (from agent → TermAl), `session/update` notifications, etc.
//
// Pending JSON-RPC request ownership
// ----------------------------------
//
// Every request whose reply a caller awaits is registered in the pending
// map (`AcpPendingRequestMap`) before the write hits the wire; the reader
// thread matches responses by `id` and removes the entry. When the reader
// stops or the process exits, every pending entry is failed with a
// transport error. Callers that await those channels therefore always
// wake up — no response can be lost in the dead-process path. A
// `JsonRpcMessage` command is written as it is, with no entry: TermAl's
// answers to the agent's requests, and the `session/set_config_option`
// requests session/config.rs sends for a live settings change, whose
// replies no caller awaits.
//
// Timeouts
// --------
//
// `initialize`, `authenticate`, and `session/resume`, `session/load` or
// `session/new` each wait a bounded time (`ACP_INITIALIZE_TIMEOUT`,
// `ACP_AUTH_TIMEOUT`, `ACP_SESSION_SETUP_TIMEOUT`) because a misbehaving
// agent would otherwise keep the session stuck in spawn-pending forever.
// Configuration requests are bounded where they are sent: 15 seconds for
// each `session/set_config_option` in session_setup.rs, and the agents'
// own steps by the timeouts in their files. `session/prompt` runs without
// a timeout — agents may legitimately take minutes for a single turn.
//
// Continuity rules for session load/resume
// ---------------------------------------
//
// The pinned agent contracts establish no invalid-id discriminator that
// authorizes replacing conversation memory. Generic error codes, nested hints,
// and prose therefore never trigger automatic session/new or a capability
// downgrade. See docs/features/current-agent-contracts.md for the evidence.

mod config_refresh;
mod gemini_guards;
mod json_rpc;
mod messages;
mod notifications;
mod opencode_config;
mod permission_summary;
mod prompt;
mod requests;
mod session_setup;
mod session_update;
mod spawn;
mod tool_calls;

// What the rest of termal uses from the child modules.
pub(crate) use self::config_refresh::AcpConfigRefreshReply;
pub(crate) use self::gemini_guards::{
    GEMINI_MODEL_REFRESH_TIMEOUT, GeminiConfigRefreshDeferred, GeminiPromptDeferred,
    GeminiPromptDiscovery, GeminiRefreshBudget,
};
pub(crate) use self::json_rpc::{
    GeminiConfigNotSent, acp_error_is_transport_failure, acp_json_rpc_response_error,
    send_acp_config_request, send_acp_json_rpc_request,
};
pub(crate) use self::notifications::is_acp_config_update_kind;
pub(crate) use self::opencode_config::{
    acp_model_options, acp_session_config_options, current_acp_config_option_value,
    has_acp_config_option_list, matching_acp_config_option_value,
};
pub(crate) use self::permission_summary::{
    MAX_ACP_APPROVAL_REFUSAL_CHARS, bounded_acp_approval_text, truncate_acp_approval_detail,
};
pub(crate) use self::prompt::{ACP_CANCEL_GRACE, set_acp_turn_active, wait_for_acp_turn_settle};
#[cfg(test)]
pub(crate) use self::prompt::{
    TestAcpPromptReplyDoneWait, TestAcpPromptReplyFinished, hold_acp_prompt_reply_before_turn_end,
    register_acp_prompt_reply_done,
};
pub(crate) use self::requests::{acp_single_allow_once_option, find_acp_permission_option};
pub(crate) use self::session_setup::ACP_SESSION_SETUP_TIMEOUT;
pub(crate) use self::spawn::{
    ACP_AUTH_TIMEOUT, ACP_INITIALIZE_TIMEOUT, spawn_acp_runtime_with_environment,
};
pub(crate) use self::tool_calls::acp_kimi_tool_output_text;

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::{
    config_refresh::*, gemini_guards::*, json_rpc::*, messages::*, notifications::*,
    opencode_config::*, permission_summary::*, prompt::*, requests::*, session_setup::*,
    session_update::*, spawn::*, tool_calls::*,
};

pub(crate) const MAX_ACP_OPTION_LABEL_CHARS: usize = 200;
pub(crate) const MAX_ACP_OPTION_DESCRIPTION_CHARS: usize = 1_000;
