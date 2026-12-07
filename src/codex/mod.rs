// The Codex runtime: giving a session its runtime handle, launching a Codex
// app-server with its writer, stdout, stderr and exit threads, and what the
// writer does with a prompt — thread setup, `turn/start`, the waits for
// their replies and for `turn/started`, and failing the turn or retiring
// the runtime when one of them goes wrong. Does not own handling the
// app-server's messages (codex_events.rs), the JSON-RPC request plumbing
// (codex_rpc.rs), the protocol and session-state types (runtime.rs,
// session_runtime.rs) or the slot that holds a profile's shared runtime
// (shared_codex_mgr.rs).
//
// This file is the module's parent: it declares the child modules, one per
// area, and re-exports what the rest of termal names. All of them are
// split from the former single codex.rs.
//
// Children:
// - spawn: a session's runtime handle, and the command and Codex home an
//   app-server is launched with.
// - runtime_process: starting the process and its threads; the
//   writer thread's dispatch of runtime commands.
// - stdin_watchdog: the watched stdin writer and the watchdog that ends
//   a runtime whose write or flush blocks.
// - responses: waiting for a reply while the server shows stdout activity.
// - prompt: what a prompt does about the session's thread, and what a
//   failed prompt command does.
// - thread_setup: the `thread/start` / `thread/resume` request and the
//   waiter that binds its thread.
// - setup_slot: the in-flight setup slot: peek, release, guard, complete.
// - start_turn: `turn/start` and the waiter for its reply.
// - turn_started: the wait for `turn/started` and its expiry.
// - thread_routing: the session of a thread or a turn, and the thread a
//   message names.
// - failures: failing a turn or retiring the runtime after a reply error.
//
// Outside this module, on the same runtime: the Engram config read before
// `thread/start` (codex_engram_bootstrap.rs), lost-rollout recovery
// (codex_thread_recovery.rs), the reviewer MCP gate before a reviewer's
// turn (codex_reviewer_mcp.rs, codex_reviewer_mcp_lifecycle.rs), terminal
// ownership and launcher output (codex_terminal_ownership.rs,
// codex_launcher_output.rs), per-turn state cleanup and capped stdout
// reads (codex_turn_cleanup.rs), a delegation's own server
// (owned_codex_server.rs) and the account wire (codex_account/).

mod failures;
mod prompt;
mod responses;
mod runtime_process;
mod setup_slot;
mod spawn;
mod start_turn;
mod stdin_watchdog;
mod thread_routing;
mod thread_setup;
mod turn_started;

// What the rest of termal uses from the child modules.
pub(crate) use self::failures::fail_shared_codex_turn_without_runtime_exit;
pub(crate) use self::prompt::handle_shared_codex_prompt_command_result;
pub(crate) use self::setup_slot::{
    CodexThreadSetupAbort, abort_shared_codex_thread_setup,
    handle_shared_codex_thread_setup_response_error_if_current,
    shared_codex_thread_setup_is_current,
};
pub(crate) use self::spawn::{
    codex_profile_home, spawn_codex_account_runtime, spawn_codex_runtime_owned_by,
    spawn_shared_codex_runtime,
};
pub(crate) use self::stdin_watchdog::{
    SharedCodexStdinContextState, set_shared_codex_writer_context,
};
pub(crate) use self::thread_routing::{
    find_shared_codex_session_id, find_shared_codex_session_id_by_turn_id,
    shared_codex_session_thread_id,
};
pub(crate) use self::thread_setup::{
    CodexThreadSetupRequest, SHARED_CODEX_THREAD_SETUP_TIMEOUT, finish_shared_codex_thread_setup,
    start_shared_codex_thread_setup_request,
};
pub(crate) use self::turn_started::SharedCodexTurnStartedWatchdogConfig;

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::{
    failures::*, prompt::*, responses::*, setup_slot::*, spawn::*, start_turn::*,
    stdin_watchdog::*, thread_routing::*, turn_started::*,
};
