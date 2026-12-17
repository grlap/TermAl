// The Codex integration. Its core is the Codex runtime: giving a session
// its runtime handle, launching a Codex app-server with its writer, stdout,
// stderr and exit threads, and what the writer does with a prompt — thread
// setup, `turn/start`, the waits for their replies and for `turn/started`,
// and failing the turn or retiring the runtime when one of them goes wrong.
// Around the runtime: handling the app-server's messages, the JSON-RPC
// request plumbing, routing a user's answers back, thread discovery,
// recovery and actions, the reviewer MCP gate, a delegation's keeper and
// release, the account operation, the slot that holds a profile's shared
// runtime, a profile's spawn settings, a delegation's own server, and the
// REPL driver. Does not own the protocol and session-state types
// (runtime/mod.rs, session/runtime.rs).
//
// This file is the module's parent: it declares the child modules, one per
// area, and re-exports what the rest of termal names. The first eleven
// children below are split from the former single codex.rs. The next were
// files beside it, named codex_*.rs, and the directory codex_account/. The
// last four were files at the top of src/: shared_codex_mgr.rs,
// shared_codex_profile.rs, owned_codex_server.rs and repl_codex.rs. None of
// those four is re-exported here. The items of three are named by path, as
// codex::<child>::item, and in tests also through the globs in main.rs;
// shared_mgr holds only methods of AppState.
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
// - events: handling the messages an app-server sends.
// - app_requests: the app-server's requests (approval, user input, MCP)
//   and its item events.
// - notices: the notices that are not scoped to a thread.
// - text_stream: assembling an agent message's text and buffering
//   subagent results.
// - turn_cleanup: per-turn state cleanup, capped stdout line reads and
//   detecting a stale-session error.
// - terminal_ownership: whether a terminal notification belongs to the
//   session's turn; one that cannot be proven yet is held.
// - terminal_effects: the effect of a terminal notification, applied
//   after the session map's guard is released.
// - launcher_output: bounded, transient intake of the RUN locator of a
//   launcher already observed.
// - reused_terminal: reused-item command-terminal ownership classification
//   and earlier-turn / idle resolution for selected launches.
// - token_usage: bounded in-memory diagnostics of per-turn token usage.
// - rpc: the JSON-RPC request and response plumbing and the model list.
// - validation: validating a user's payload for an app-server request.
// - submissions: routing a user's approval or answer back to the running
//   agent.
// - thread_actions: fork, archive, unarchive, compact and rollback of a
//   thread.
// - discovery: discovering the threads in a Codex home and importing one
//   as a session.
// - thread_recovery: fail-closed recovery from a definitive thread-store
//   failure on resume.
// - engram_bootstrap: a new thread's Engram instructions and the config
//   read before `thread/start`.
// - thread_reload: unloading a thread the app-server still holds before a
//   resume that carries new thread-scoped configuration.
// - home: setting up TermAl's Codex home; formatting the runtime's stderr
//   lines.
// - bin: finding the Codex executable; the display strings of a web
//   search.
// - approval_sandbox: choosing the native approval policy, and the
//   backstop for an explicit permission request from a running turn.
// - reviewer_mcp: a reviewer's or evaluator's exact MCP scope, typed
//   observations and status parsing.
// - reviewer_mcp_lifecycle: the worker that reads that status, and its
//   continuations.
// - keeper: on Linux, the keeper a delegation's own app-server runs
//   under.
// - delegation_release: releasing a finished shared-Codex child's
//   resources, and the barrier before a follow-up.
// - mcp: MCP server status for the composer's `/mcp` command.
// - account: admission and public status of the local Codex account
//   operation, with its routes and its wire.
// - shared_mgr: the slot per profile that holds the shared app-server
//   runtime: its lazy start and the fan-out when it exits.
// - shared_profile: which profile a session runs under, the Codex home
//   scope of each profile, and the PATH of a read-only-sandbox server.
// - owned_server: a delegation's dedicated app-server as a process tree,
//   its registry, and ending the server with what the platform can prove
//   is its tree (on Unix hosts other than Linux, the server alone).
// - repl: the blocking runtime behind `termal repl codex`, one turn at a
//   time against a per-session app-server.

mod account;
mod app_requests;
mod approval_sandbox;
mod bin;
mod delegation_release;
mod discovery;
mod engram_bootstrap;
mod events;
mod failures;
mod home;
#[cfg(target_os = "linux")]
mod keeper;
mod launcher_output;
pub(crate) use self::launcher_output::CodexCancellationCall;
mod mcp;
mod notices;
pub(crate) mod owned_server;
mod prompt;
pub(crate) mod repl;
mod responses;
mod reused_terminal;
mod reviewer_mcp;
mod reviewer_mcp_lifecycle;
mod rpc;
mod runtime_process;
mod setup_slot;
pub(crate) mod shared_mgr;
pub(crate) mod shared_profile;
mod spawn;
mod start_turn;
mod stdin_watchdog;
mod submissions;
mod terminal_effects;
mod terminal_ownership;
mod text_stream;
mod thread_actions;
mod thread_recovery;
mod thread_reload;
mod thread_routing;
mod thread_setup;
mod token_usage;
mod turn_cleanup;
mod turn_started;
mod validation;

// What the rest of termal uses from the child modules.
pub(crate) use self::account::{CodexAccountControl, codex_account_action};
pub(crate) use self::app_requests::{
    codex_mcp_tool_approval_result, describe_codex_app_server_request,
    describe_codex_mcp_elicitation_request, describe_codex_permission_request,
    describe_codex_user_input_request, handle_codex_app_server_item_started,
    parse_codex_approval_request, parse_codex_mcp_tool_approval,
};
pub(crate) use self::bin::{
    codex_command, describe_codex_app_server_web_search_command, display_path_for_user,
    find_command_on_path, home_dir, resolve_codex_executable,
    summarize_codex_app_server_web_search_output,
};
pub(crate) use self::delegation_release::{
    CODEX_CHILD_RELEASE_WAIT_TIMEOUT, CODEX_CHILD_RESULT_FENCE_TIMEOUT,
    CODEX_CHILD_UNARCHIVE_REPLY_TIMEOUT, CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT,
    CodexDelegationRelease, CodexDelegationReleaseTicket, CodexTerminalArchive,
    restore_codex_terminal_archive_barrier, retain_followup_archive_compensation_locked,
};
pub(crate) use self::discovery::{
    DiscoveredCodexThread, DiscoveredCodexThreads, apply_discovered_codex_thread,
    codex_discovery_scope_contains, collect_codex_discovery_scopes, discover_codex_threads,
    discovered_codex_thread_refresh_needed,
};
pub(crate) use self::events::{
    shared_codex_event_matches_active_turn, shared_codex_event_turn_id, trace_shared_codex_event,
};
pub(crate) use self::failures::fail_shared_codex_turn_without_runtime_exit;
pub(crate) use self::home::{
    format_runtime_stderr_prefix, prepare_termal_codex_home, resolve_termal_data_dir,
    runtime_stderr_timestamp,
};
#[cfg(target_os = "linux")]
pub(crate) use self::keeper::{
    CodexKeeperControl, codex_keeper_launch, procfs_shares_our_pid_namespace,
    run_codex_keeper_if_requested,
};
pub(crate) use self::launcher_output::{
    CodexLaunchCalls, CodexLauncherLocator, CodexLauncherOutput, CodexLauncherTurn,
};
#[cfg(test)]
pub(crate) use self::launcher_output::{
    run_before_launch_only_observe_hook, set_before_launch_only_observe_hook,
};
pub(crate) use self::notices::build_shared_codex_global_notice;
pub(crate) use self::prompt::handle_shared_codex_prompt_command_result;
pub(crate) use self::reused_terminal::codex_execution_bound_to_other_directory;
pub(crate) use self::reviewer_mcp::{CodexReviewerMcpObservation, CodexReviewerMcpScope};
pub(crate) use self::rpc::{
    CODEX_MODEL_DISCOVERY_TIMEOUT, codex_initialize_params, read_codex_model_options,
};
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
pub(crate) use self::submissions::codex_approval_result;
pub(crate) use self::terminal_effects::SharedCodexTerminalIdentity;
pub(crate) use self::terminal_ownership::DeferredCodexTerminal;
pub(crate) use self::text_stream::{
    CompletedTextUpdate, append_codex_agent_message_delta, begin_codex_assistant_output,
    buffer_codex_subagent_result, flush_pending_codex_subagent_results,
    next_completed_codex_text_update,
};
pub(crate) use self::thread_routing::{
    find_shared_codex_session_id, find_shared_codex_session_id_by_turn_id,
    shared_codex_session_thread_id,
};
pub(crate) use self::thread_setup::{
    CodexThreadSetupRequest, SHARED_CODEX_THREAD_SETUP_TIMEOUT, finish_shared_codex_thread_setup,
    finish_shared_codex_thread_setup_or_return_load, handle_shared_codex_continue_thread_setup,
    start_shared_codex_thread_setup_request,
};
pub(crate) use self::token_usage::{CodexTokenUsageDiagnostics, get_codex_token_usage_diagnostics};
pub(crate) use self::turn_cleanup::{
    clear_codex_turn_state, spawn_shared_codex_completed_turn_cleanup_worker,
};
pub(crate) use self::turn_started::SharedCodexTurnStartedWatchdogConfig;
pub(crate) use self::validation::{
    validate_codex_mcp_elicitation_submission, validate_codex_user_input_answers,
};

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::{
    app_requests::*, bin::*, delegation_release::*, discovery::*, engram_bootstrap::*, events::*,
    failures::*, home::*, mcp::*, prompt::*, responses::*, reused_terminal::*, reviewer_mcp::*,
    reviewer_mcp_lifecycle::*, rpc::*, setup_slot::*, spawn::*, start_turn::*, stdin_watchdog::*,
    submissions::*, terminal_ownership::*, text_stream::*, thread_recovery::*, thread_reload::*,
    thread_routing::*, token_usage::*, turn_cleanup::*, turn_started::*,
};
