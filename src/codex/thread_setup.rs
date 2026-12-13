// Thread setup: the request's parameters and silence budget, building
// the `thread/start` or `thread/resume` request with the session's MCP
// configuration, writing it (after the Engram config read where that
// applies), and the waiter that binds the thread, disowns one it cannot
// bind, hands the parked prompt back to the writer or starts lost-rollout
// recovery. A resume waits here for another load of its thread to end, and
// is reloaded first when the thread is held with other configuration
// (thread_reload.rs). Does not own the slot's transitions (setup_slot.rs).
// New file, split from codex.rs.

use crate::codex::approval_sandbox::codex_native_approval_policy;
use crate::codex::engram_bootstrap::start_shared_codex_engram_config_read;
use crate::codex::failures::{
    fail_shared_codex_turn_after_start_error, fail_shared_codex_turn_without_runtime_exit,
};
use crate::codex::prompt::handle_shared_codex_prompt_command_result;
use crate::codex::responses::{
    SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE, SHARED_CODEX_RESPONSE_POLL_SLICE,
    wait_for_shared_codex_response_while_server_active,
};
use crate::codex::rpc::start_codex_json_rpc_request_with_id;
use crate::codex::setup_slot::{
    CodexThreadSetupAbort, CodexThreadSetupCompletion, PendingCodexThreadSetupGuard,
    abort_shared_codex_thread_setup, complete_shared_codex_thread_setup,
    handle_shared_codex_thread_setup_response_error_if_current,
    shared_codex_thread_setup_is_current,
};
use crate::codex::stdin_watchdog::{SharedCodexStdinContextState, set_shared_codex_writer_context};
use crate::codex::thread_recovery::{
    is_archived_codex_thread_refusal, is_lost_codex_rollout_error,
};
use crate::codex::thread_reload::{
    current_shared_codex_setup_generation, start_shared_codex_thread_reload,
};
use crate::codex::thread_routing::forget_shared_codex_thread;
use crate::prompt_queue::PromptDeliveryOutcome;
use crate::runtime::{
    CodexPendingRequestMap, CodexResponseError, CodexRuntimeCommand, SharedCodexSessionMap,
    SharedCodexSessions, SharedCodexThreadLoad, SharedCodexThreadMap,
};
use crate::session::RuntimeToken;
use crate::state::{AppState, RuntimeMatchOutcome};
use crate::wire::{CodexApprovalPolicy, CodexSandboxMode};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path as FsPath;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

pub(crate) const SHARED_CODEX_THREAD_SETUP_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) fn start_shared_codex_thread_setup_request(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    codex_home: &FsPath,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    setup_request: CodexThreadSetupRequest,
) -> Result<()> {
    // Slow path: need to create or resume a thread first. Fire-and-forget the
    // setup request and spawn a waiter so the writer thread is not blocked.
    //
    // The slot is claimed. From here until the request is actually on the wire, EVERY
    // early return must release it — one that walks past the release leaves the
    // session wedged in `{setup in flight}`: the setup never completes, and every
    // later prompt parks behind it forever. This used to be a hand-written abort in
    // each failure arm, i.e. a rule you had to remember at each new `?`; one of the
    // two arms was in fact never exercised by a test. The guard makes releasing the
    // default and holding the slot the thing you have to opt into.
    let setup_guard = PendingCodexThreadSetupGuard::new(sessions, session_id, &request_id)
        .rejecting_unsent_prompt(state, runtime_id);

    let (mcp_config, engram_enabled) = state
        .termal_delegation_mcp_codex_config_for_shared_runtime(
            session_id,
            &RuntimeToken::Codex(runtime_id.to_owned()),
            codex_home,
            setup_request.approval_policy,
        )
        .context("failed to build Codex delegation MCP config")?;

    // The command itself now lives in the setup slot; the request is built from the
    // parameters the decision carried back out.
    let (method, params) = match setup_request.resume_thread_id.as_deref() {
        Some(thread_id) => (
            "thread/resume",
            json!({
                "threadId": thread_id,
                // TermAl only consumes `/thread/id` from this response. Asking
                // Codex to reconstruct the full turn history can produce one
                // JSON-RPC line larger than our stdout safety cap for long,
                // compaction-heavy rollouts, which discards the response and
                // strands this setup until its timeout.
                "excludeTurns": true,
                "cwd": setup_request.cwd,
                "model": setup_request.model,
                "serviceTier": setup_request.service_tier,
                "sandbox": setup_request.sandbox_mode.as_cli_value(),
                "approvalPolicy": codex_native_approval_policy(setup_request.approval_policy, setup_request.sandbox_mode),
                "config": mcp_config,
            }),
        ),
        None => (
            "thread/start",
            json!({
                "cwd": setup_request.cwd,
                "model": setup_request.model,
                "serviceTier": setup_request.service_tier,
                "sandbox": setup_request.sandbox_mode.as_cli_value(),
                "approvalPolicy": codex_native_approval_policy(setup_request.approval_policy, setup_request.sandbox_mode),
                "personality": "pragmatic",
                "config": mcp_config,
            }),
        ),
    };

    // Eligibility and MCP configuration come from the same descriptor snapshot.
    // Seeded user environment values are not proof of an enabled integration.
    if method == "thread/start" && engram_enabled {
        start_shared_codex_engram_config_read(
            writer,
            pending_requests,
            state,
            runtime_id,
            sessions,
            input_tx,
            writer_context,
            session_id,
            &request_id,
            params,
        )?;
        setup_guard.disarm();
        return Ok(());
    }

    setup_guard.disarm();
    if method == "thread/resume" {
        return continue_shared_codex_thread_resume(
            writer,
            pending_requests,
            state,
            runtime_id,
            sessions,
            thread_sessions,
            input_tx,
            writer_context,
            session_id,
            request_id,
            params,
        );
    }
    // Transfer ownership synchronously to the unchanged thread-setup handshake.
    finish_shared_codex_thread_setup(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        thread_sessions,
        input_tx,
        writer_context,
        session_id,
        request_id,
        method,
        params,
        None,
    )
}

/// Decides what the resume in `params` must send, once no other load of its
/// thread is in flight. The app-server ignores the configuration of a resume
/// for a thread it still holds in memory, so a resume that carries
/// configuration the thread was not loaded with first unloads the thread.
/// Whether it does is known only when the load before it has settled: until
/// then the setup keeps its slot and waits.
fn continue_shared_codex_thread_resume(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    params: Value,
) -> Result<()> {
    if !shared_codex_thread_setup_is_current(sessions, session_id, &request_id) {
        return Ok(());
    }
    let setup_guard = PendingCodexThreadSetupGuard::new(sessions, session_id, &request_id)
        .rejecting_unsent_prompt(state, runtime_id);
    let thread_id = params["threadId"].as_str().unwrap_or_default().to_owned();
    let Some(load) = SharedCodexSessions::begin_thread_load(sessions, input_tx, &thread_id, || {
        CodexRuntimeCommand::ContinueThreadSetup {
            session_id: session_id.to_owned(),
            request_id: request_id.clone(),
            params: params.clone(),
        }
    }) else {
        setup_guard.disarm();
        return Ok(());
    };
    if sessions.thread_needs_reload(&thread_id, &params["config"]) {
        start_shared_codex_thread_reload(
            writer,
            pending_requests,
            state,
            runtime_id,
            sessions,
            input_tx,
            writer_context,
            session_id,
            &request_id,
            params,
            load,
        )?;
        setup_guard.disarm();
        return Ok(());
    }
    setup_guard.disarm();
    finish_shared_codex_thread_setup(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        thread_sessions,
        input_tx,
        writer_context,
        session_id,
        request_id,
        "thread/resume",
        params,
        Some(load),
    )
}

/// The writer's half of a resume that waited for another load of its thread:
/// that load has settled. A stop or detach may have taken the setup since.
pub(crate) fn handle_shared_codex_continue_thread_setup(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    params: Value,
) -> Result<()> {
    let Some(generation) = current_shared_codex_setup_generation(sessions, session_id, &request_id)
    else {
        return Ok(());
    };
    handle_shared_codex_prompt_command_result(
        state,
        session_id,
        &RuntimeToken::Codex(runtime_id.to_owned()),
        generation,
        continue_shared_codex_thread_resume(
            writer,
            pending_requests,
            state,
            runtime_id,
            sessions,
            thread_sessions,
            input_tx,
            writer_context,
            session_id,
            request_id,
            params,
        ),
    )
}

/// The config waiter returns to the writer through a command. Recheck the slot
/// here: stop/detach may have happened after the config response was queued.
/// The request must be one whose configuration the thread takes: a start, or
/// a resume of a thread the app-server does not hold with another one.
pub(crate) fn finish_shared_codex_thread_setup(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    method: &str,
    params: Value,
    load: Option<Arc<SharedCodexThreadLoad>>,
) -> Result<()> {
    finish_shared_codex_thread_setup_or_return_load(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        thread_sessions,
        input_tx,
        writer_context,
        session_id,
        request_id,
        method,
        params,
        load,
    )
    .map(|_| ())
}

/// [`finish_shared_codex_thread_setup`], telling the caller when nothing was
/// sent: a setup that no longer owns its session sends no request, and its
/// parameters and the thread's load come back so the caller can still decide
/// what becomes of a thread it has unloaded.
pub(crate) fn finish_shared_codex_thread_setup_or_return_load(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    method: &str,
    params: Value,
    load: Option<Arc<SharedCodexThreadLoad>>,
) -> Result<Option<(Value, Arc<SharedCodexThreadLoad>)>> {
    if !shared_codex_thread_setup_is_current(sessions, session_id, &request_id) {
        return Ok(load.map(|load| (params, load)));
    }
    let taken_config = params.get("config").cloned();
    let setup_guard = PendingCodexThreadSetupGuard::new(sessions, session_id, &request_id)
        .rejecting_unsent_prompt(state, runtime_id);
    // Bind recovery to the thread in this RPC, not a later parked command.
    let resumed_thread_id = (method == "thread/resume")
        .then(|| {
            params
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .flatten();

    set_shared_codex_writer_context(
        writer_context,
        format!("jsonrpc_request method={method} id={request_id} session={session_id}"),
    );
    let pending = start_codex_json_rpc_request_with_id(
        writer,
        pending_requests,
        request_id.clone(),
        method,
        params,
    )?;
    // The request is on the wire, so the waiter spawned below now owns the slot's
    // lifecycle: it releases it on an error response, a timeout, or a response that
    // carries no thread id, and hands it to `complete_shared_codex_thread_setup` on
    // success. Releasing it here as well would abort a setup that is genuinely live.
    setup_guard.disarm();

    let waiter_pending = pending_requests.clone();
    let waiter_state = state.clone();
    let waiter_sessions = sessions.clone();
    let waiter_thread_sessions = thread_sessions.clone();
    let waiter_runtime_id = runtime_id.to_owned();
    let waiter_session_id = session_id.to_owned();
    let waiter_input_tx = input_tx.clone();
    let waiter_method = method.to_owned();
    std::thread::spawn(move || {
        // The load of a resumed thread settles once what the reply says of
        // the thread is recorded: the setups waiting for it decide on that.
        let load = load;
        // Liveness-scaled wait: a resume replaying a large rollout behind a
        // busy sibling turn may legitimately outlast the flat window. See the
        // helper's docs for the exact extend/give-up rules.
        let result = wait_for_shared_codex_response_while_server_active(
            &waiter_pending,
            pending,
            &waiter_method,
            &waiter_state,
            &waiter_runtime_id,
            SHARED_CODEX_THREAD_SETUP_TIMEOUT,
            SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE,
            SHARED_CODEX_RESPONSE_POLL_SLICE,
        );

        // Suppress startup rediscovery of a newly created (`thread/start`)
        // thread whose session is already gone or superseded by the time we
        // learn its id. The Codex app-server writes the thread to disk before
        // we bind it, so an unbindable new thread would otherwise be re-imported
        // as a phantom, unlinked top-level session on the next discovery scan
        // (the delegation-child re-import leak). Resumed threads are pre-existing
        // and must stay discoverable.
        //
        // Every caller below may be suppressing a thread the session record STILL
        // CLAIMS: `set_external_session_id_if_runtime_matches` writes
        // `external_session_id` (and un-ignores the thread) BEFORE the
        // `commit_locked` that is the only thing able to fail, and `thread/started`
        // writes it unconditionally. So "suppressed" and "claimed" genuinely
        // overlap here.
        //
        // That is safe, and the reason lives in `import_discovered_codex_threads`,
        // not here: discovery looks for a record whose `external_session_id` matches
        // the thread FIRST, and when it finds one it calls
        // `allow_discovered_codex_thread` — un-ignoring the thread — before it ever
        // consults the ignore set. A thread someone still owns therefore cannot be
        // stranded on the never-rediscover list; only a genuinely unowned one stays
        // suppressed.
        //
        // This is load-bearing. Round after round, the failure mode that hurt was
        // suppressing a LIVE thread, and the thing that made it hurt was clearing the
        // record's claim on it at the same time. Do not add a rollback of
        // `external_session_id` next to a suppression without re-reading
        // `state/boot.rs`.
        // `import_discovered_codex_threads_reclaims_a_suppressed_thread_a_session_still_owns`
        // pins the invariant.
        let suppress_orphaned_new_thread = |thread_id: &str| {
            if waiter_method == "thread/start" {
                if let Err(err) = waiter_state.suppress_orphaned_codex_thread(thread_id) {
                    eprintln!(
                        "runtime state warning> failed to suppress rediscovery of \
                         orphaned Codex thread for session `{}`: {err:#}",
                        waiter_session_id
                    );
                }
            }
        };

        match result {
            Ok(setup_result) => {
                // The app-server holds the thread with this configuration
                // whoever owns the session by now.
                if let (Some(config), Some(thread_id)) = (
                    taken_config,
                    setup_result.pointer("/thread/id").and_then(Value::as_str),
                ) {
                    waiter_sessions.note_thread_config(thread_id, config);
                }
                drop(load);
                // Peek WITHOUT clearing. The in-flight marker has to survive until
                // the thread is actually bound below: clearing it here left the
                // session in a `{no thread, no setup}` limbo across the persist
                // call, and a prompt landing in that gap saw neither state, took
                // the slow path, and made the app-server mint a second thread.
                if !shared_codex_thread_setup_is_current(
                    &waiter_sessions,
                    &waiter_session_id,
                    &request_id,
                ) {
                    // Detached, stopped, or superseded by a newer setup request
                    // before this response arrived. The slot belongs to that newer
                    // setup now, so leave it alone and just disown this thread.
                    if let Some(orphan_thread_id) =
                        setup_result.pointer("/thread/id").and_then(Value::as_str)
                    {
                        suppress_orphaned_new_thread(orphan_thread_id);
                    }
                    return;
                }

                let thread_id = match setup_result.pointer("/thread/id").and_then(Value::as_str) {
                    Some(id) => id.to_owned(),
                    None => {
                        // Only fail the turn if the setup was still OURS. If the slot
                        // has moved on, the session's current turn belongs to somebody
                        // else and failing it would kill their work.
                        if let CodexThreadSetupAbort::Released {
                            active_turn_generation,
                        } = abort_shared_codex_thread_setup(
                            &waiter_sessions,
                            &waiter_session_id,
                            &request_id,
                        ) {
                            // The parked prompt is dropped with the setup:
                            // turn/start was never written (prompt_delivery.rs).
                            waiter_state.note_prompt_delivery_outcome(
                                &waiter_session_id,
                                Some(active_turn_generation),
                                PromptDeliveryOutcome::Rejected(
                                    "the Codex thread setup returned no thread id; the prompt was not sent"
                                        .to_owned(),
                                ),
                            );
                            let _ = fail_shared_codex_turn_after_start_error(
                                &waiter_state,
                                &waiter_session_id,
                                &waiter_runtime_id,
                                active_turn_generation,
                                "Codex app-server did not return a thread id",
                            );
                        }
                        return;
                    }
                };

                // Atomically verify the session still belongs to this runtime
                // and set the external session id. This closes the TOCTOU gap
                // between the old separate runtime-token check and the
                // subsequent set_external_session_id call.
                let runtime_token = RuntimeToken::Codex(waiter_runtime_id.clone());
                match waiter_state.set_external_session_id_if_runtime_matches(
                    &waiter_session_id,
                    &runtime_token,
                    thread_id.clone(),
                ) {
                    Ok(
                        RuntimeMatchOutcome::SessionMissing | RuntimeMatchOutcome::RuntimeMismatch,
                    ) => {
                        // Session was stopped or rebound while we waited for
                        // thread setup — discard the stale result and suppress
                        // rediscovery of the orphaned new thread. Release the setup
                        // slot too, so a later prompt is free to start a fresh one
                        // and never inherits this dead command.
                        // The session is gone either way, so the thread is an orphan
                        // regardless of who owns the slot now.
                        let _ = abort_shared_codex_thread_setup(
                            &waiter_sessions,
                            &waiter_session_id,
                            &request_id,
                        );
                        suppress_orphaned_new_thread(&thread_id);
                        return;
                    }
                    Err(err) => {
                        eprintln!(
                            "runtime state warning> failed to persist shared Codex thread \
                             registration for session `{}`: {err:#}",
                            waiter_session_id
                        );
                        // Disown the thread, like every sibling branch.
                        //
                        // Be precise about what failed: only `commit_locked` can Err
                        // here, and it runs AFTER the record was already given this
                        // thread id in memory. So the record does claim it — the claim
                        // just may never reach disk. If it does reach disk (a later
                        // commit succeeds), discovery reclaims the thread for that
                        // record and this suppression is undone; see the closure above.
                        // If it never does (the process dies first), nothing claims the
                        // thread and the suppression is what keeps it from coming back
                        // as a phantom top-level session — though on a genuinely full
                        // disk the suppression will not have persisted either.
                        //
                        // So this is insurance, not a guarantee, and it is consistent
                        // with the other three branches rather than the odd one out.
                        suppress_orphaned_new_thread(&thread_id);
                        // As above: only fail the turn if the setup was still ours.
                        let active_turn_generation = match abort_shared_codex_thread_setup(
                            &waiter_sessions,
                            &waiter_session_id,
                            &request_id,
                        ) {
                            CodexThreadSetupAbort::Released {
                                active_turn_generation,
                            } => active_turn_generation,
                            CodexThreadSetupAbort::NotCurrent => return,
                        };
                        fail_shared_codex_turn_without_runtime_exit(
                            &waiter_state,
                            &waiter_session_id,
                            &waiter_runtime_id,
                            active_turn_generation,
                            "Failed to save session state. Check disk space and permissions.",
                            "persisting shared Codex thread registration",
                        );
                        return;
                    }
                    Ok(RuntimeMatchOutcome::Applied) => {}
                }

                // Bind the thread, take the parked prompt, and only THEN clear the
                // in-flight marker — all in one critical section, so the session is
                // never observably `{no thread, no setup}`. Run the newest prompt
                // handed to this setup; commands that arrived while the request was
                // in flight replaced the parked one rather than starting a second
                // thread, so this is where they get their turn.
                let command = match complete_shared_codex_thread_setup(
                    &waiter_sessions,
                    &waiter_thread_sessions,
                    &waiter_session_id,
                    &request_id,
                    &thread_id,
                ) {
                    CodexThreadSetupCompletion::Completed(parked) => parked,
                    CodexThreadSetupCompletion::Superseded => {
                        // The session was detached or reset while we waited. Since a
                        // prompt never supersedes an in-flight setup (it parks), that
                        // is the only way to get here. Reachable on a plain Stop:
                        // `stop_session` detaches from the shared map before it retakes
                        // the state lock to clear `record.runtime`, so a waiter landing
                        // in that window still gets `Applied` above and lands here.
                        //
                        // Deliberately NO rollback of `external_session_id`. An earlier
                        // revision cleared it, and that is exactly what turned a
                        // suppression into a bug: a thread that is both unclaimed AND
                        // suppressed is stranded forever. Leaving the record's claim
                        // intact is what lets discovery reclaim the thread (see the
                        // closure above) — and `stop_session` deliberately preserves
                        // `external_session_id` precisely so the thread stays resumable.
                        // (`kill_session` is not the owner here: it deletes the record
                        // outright.)
                        suppress_orphaned_new_thread(&thread_id);
                        return;
                    }
                };

                // Feed the turn/start back through the writer thread so it
                // can write to stdin (which only the writer thread owns).
                let start_turn_command = CodexRuntimeCommand::StartTurnAfterSetup {
                    session_id: waiter_session_id.clone(),
                    thread_id: thread_id.clone(),
                    command,
                };
                if let Err(err) = waiter_input_tx.send(start_turn_command) {
                    let runtime_token = RuntimeToken::Codex(waiter_runtime_id.clone());
                    forget_shared_codex_thread(
                        &waiter_sessions,
                        &waiter_thread_sessions,
                        &waiter_session_id,
                        &thread_id,
                    );
                    // Suppress rediscovery only for newly created threads
                    // (thread/start). Resumed pre-existing threads should
                    // remain discoverable — they are not orphans.
                    let suppress_rediscovery = waiter_method == "thread/start";
                    if let Err(clear_err) = waiter_state
                        .clear_external_session_id_if_runtime_matches(
                            &waiter_session_id,
                            &runtime_token,
                            &thread_id,
                            suppress_rediscovery,
                        )
                    {
                        eprintln!(
                            "runtime state warning> failed to roll back shared Codex thread \
                             registration for `{}` after writer shutdown: {clear_err:#}",
                            waiter_session_id
                        );
                    }
                    let detail = format!(
                        "failed to queue shared Codex turn/start after thread setup: {err}"
                    );
                    let _ = waiter_state
                        .handle_shared_codex_runtime_exit(&waiter_runtime_id, Some(&detail));
                }
            }
            Err(err) => {
                // No reply says nothing of the thread: the app-server may yet
                // load it with this request's configuration, or have done so.
                // What it holds is unknown, so the next resume that carries
                // configuration reloads it and does not join it as it is.
                if let (
                    Some(thread_id),
                    CodexResponseError::Timeout(_) | CodexResponseError::Transport(_),
                ) = (resumed_thread_id.as_deref(), &err)
                {
                    waiter_sessions.note_thread_config(thread_id, Value::Null);
                }
                // Nothing told TermAl of this archive (a reload cut short by
                // an app-server exit, or another client). Showing it lets the
                // session unarchive its thread.
                // Only for the setup that still owns the session: a stopped
                // resume's refusal says nothing of a thread restored since.
                if let Some(thread_id) = resumed_thread_id
                    .as_deref()
                    .filter(|thread_id| is_archived_codex_thread_refusal(&err, thread_id))
                    && let Some(generation) = current_shared_codex_setup_generation(
                        &waiter_sessions,
                        &waiter_session_id,
                        &request_id,
                    )
                {
                    // The turn and the thread are checked again where the
                    // state is written.
                    let _ = waiter_state.mark_codex_thread_archived_for_turn(
                        &waiter_session_id,
                        &RuntimeToken::Codex(waiter_runtime_id.clone()),
                        thread_id,
                        generation,
                    );
                }
                if let Some(thread_id) = resumed_thread_id.filter(|thread_id| {
                    is_lost_codex_rollout_error(&err)
                        && waiter_state.lost_codex_thread_may_restart(&waiter_session_id, thread_id)
                }) {
                    // A thread the store cannot read is not in memory either.
                    waiter_sessions.forget_thread_config(&thread_id);
                    if !shared_codex_thread_setup_is_current(
                        &waiter_sessions,
                        &waiter_session_id,
                        &request_id,
                    ) {
                        return;
                    }
                    let recovery = CodexRuntimeCommand::RecoverLostThread {
                        session_id: waiter_session_id.clone(),
                        request_id: request_id.clone(),
                        thread_id,
                        detail: err.to_string(),
                    };
                    if waiter_input_tx.send(recovery).is_ok() {
                        return; // Same setup keeps ownership until the writer handles recovery.
                    }
                }
                handle_shared_codex_thread_setup_response_error_if_current(
                    &waiter_sessions,
                    &waiter_state,
                    &waiter_runtime_id,
                    &waiter_session_id,
                    &request_id,
                    SHARED_CODEX_THREAD_SETUP_TIMEOUT,
                    err,
                );
            }
        }
    });
    Ok(None)
}

/// The parameters of the `thread/start` / `thread/resume` request itself.
///
/// These come from the prompt that OPENED the setup. The turn that eventually runs
/// uses the PARKED command's parameters instead — see `PendingCodexThreadSetup`.
/// These shape the thread; that shapes the turn.
pub(crate) struct CodexThreadSetupRequest {
    pub(crate) approval_policy: CodexApprovalPolicy,
    pub(crate) cwd: String,
    pub(crate) model: String,
    pub(crate) service_tier: Option<String>,
    pub(crate) resume_thread_id: Option<String>,
    pub(crate) sandbox_mode: CodexSandboxMode,
}
