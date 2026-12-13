// One Codex app-server process and its threads: the writer, which
// initializes the server and then serves runtime commands on its stdin;
// the stdout reader, which stamps activity and hands each message to the
// event handler or the account wire; the stderr forwarder; and the exit
// waiter, which fails pending requests and reports the exit. It also
// starts the stdin watchdog (stdin_watchdog.rs). The writer itself writes
// responses, notifications and the interrupt request; a prompt, a setup
// continuation, a turn start, recovery and the model list are handled
// elsewhere in the module (prompt.rs, start_turn.rs, engram_bootstrap.rs,
// thread_recovery.rs and rpc.rs). New file, split from codex.rs.

use crate::codex::account::CodexAccountWire;
use crate::codex::engram_bootstrap::handle_shared_codex_start_thread_after_config;
use crate::codex::events::handle_shared_codex_app_server_message;
use crate::codex::handle_shared_codex_continue_thread_setup;
use crate::codex::home::{
    format_runtime_stderr_prefix, runtime_stderr_timestamp, should_forward_runtime_stderr_line,
};
use crate::codex::owned_server::{
    OwnedCodexServer, OwnedCodexServerLaunch, owned_codex_server_exited,
};
use crate::codex::prompt::{
    handle_shared_codex_prompt_command, handle_shared_codex_prompt_command_result,
};
use crate::codex::responses::start_shared_codex_rpc_command;
use crate::codex::rpc::{
    codex_initialize_params, fail_pending_codex_requests, fire_codex_model_list_page,
    send_codex_json_rpc_request, shared_codex_runtime_command_error_detail,
    start_codex_json_rpc_request_with_id, wait_for_codex_json_rpc_response,
};
use crate::codex::shared_profile::SharedCodexProfile;
use crate::codex::start_turn::{
    handle_shared_codex_start_turn, handle_shared_codex_start_turn_inner,
};
use crate::codex::stdin_watchdog::{
    SHARED_CODEX_STDIN_WATCHDOG_POLL_INTERVAL, SHARED_CODEX_STDIN_WRITE_TIMEOUT,
    SharedCodexStdinActivityState, SharedCodexWatchedWriter, spawn_shared_codex_stdin_watchdog,
};
use crate::codex::thread_recovery::handle_shared_codex_lost_thread_recovery;
use crate::codex::thread_reload::{
    handle_shared_codex_restore_thread_after_reload,
    handle_shared_codex_resume_thread_after_reload,
    handle_shared_codex_unarchive_thread_for_reload,
    note_shared_codex_thread_request_outside_reload, shared_codex_command_ready_for_writer,
};
use crate::codex::turn_cleanup::{
    read_capped_child_stdout_line, shared_codex_app_server_error_is_stale_session,
    shared_codex_bad_json_streak_failure_detail, truncate_child_stdout_log_line,
};
use crate::codex::turn_started::SHARED_CODEX_TURN_STARTED_WATCHDOG;
use crate::host::command::Command;
use crate::runtime::process_tree::{DedicatedRuntimeChild, spawn_dedicated_runtime};
use crate::runtime::{
    CodexPendingRequestMap, CodexResponseError, CodexRuntimeCommand,
    SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES, SHARED_CODEX_STDOUT_LINE_MAX_BYTES,
    SHARED_CODEX_STDOUT_LOG_PREVIEW_MAX_CHARS, SharedCodexSessions, SharedCodexThreadMap,
    codex_json_rpc_response_message, json_rpc_notification_message, write_codex_json_rpc_message,
};
use crate::session::{
    RuntimeToken, SharedCodexRuntime, SharedCodexStdoutActivityState, kill_child_process,
};
use crate::state::AppState;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use uuid::Uuid;

pub(super) fn start_codex_runtime_process(
    state: AppState,
    codex_home: PathBuf,
    command: &mut Command,
    owned: Option<(SharedCodexProfile, OwnedCodexServerLaunch)>,
    account_wire: Option<CodexAccountWire>,
) -> Result<SharedCodexRuntime> {
    let private_account_wire = account_wire.is_some();
    let runtime_id = Uuid::new_v4().to_string();
    let DedicatedRuntimeChild {
        process,
        stdin,
        stdout,
        stderr,
        #[cfg(windows)]
        tree,
        #[cfg(windows)]
        mut launch_guard,
    } = spawn_dedicated_runtime(command, "shared Codex app-server")?;
    let (input_tx, input_rx) = mpsc::channel::<CodexRuntimeCommand>();
    let pending_requests: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let sessions = SharedCodexSessions::new();
    let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
    // Seeded with the spawn instant so a server that dies before its first line
    // reads as "silent since spawn", never as "recently active".
    let stdout_activity: SharedCodexStdoutActivityState =
        Arc::new(Mutex::new(std::time::Instant::now()));
    // Owned before anything below can fail, so a failure ends the tree
    // through its owner instead of killing the process outright.
    let owner = owned.map(|(profile, launch)| {
        OwnedCodexServer::register(
            &state,
            &runtime_id,
            &process,
            &stdout_activity,
            profile,
            launch,
        )
    });

    {
        let writer_state = state.clone();
        let writer_pending_requests = pending_requests.clone();
        let writer_sessions = sessions.clone();
        let writer_thread_sessions = thread_sessions.clone();
        let writer_runtime_id = runtime_id.clone();
        let writer_codex_home = codex_home.clone();
        let writer_runtime_token = RuntimeToken::Codex(runtime_id.clone());
        let writer_input_tx = input_tx.clone();
        let writer_activity: SharedCodexStdinActivityState = Arc::new(Mutex::new(None));
        let (watchdog_stop_tx, watchdog_stop_rx) = mpsc::channel();
        if let Err(err) = spawn_shared_codex_stdin_watchdog(
            &writer_state,
            &writer_runtime_id,
            process.clone(),
            &writer_activity,
            watchdog_stop_rx,
            SHARED_CODEX_STDIN_WRITE_TIMEOUT,
            SHARED_CODEX_STDIN_WATCHDOG_POLL_INTERVAL,
        ) {
            match &owner {
                Some(owner) => owner.end(),
                None => {
                    if let Err(kill_err) = kill_child_process(
                        &process,
                        "shared Codex runtime after watchdog startup failure",
                    ) {
                        eprintln!(
                            "[termal] failed to clean up shared Codex app-server after watchdog startup failure: {kill_err:#}"
                        );
                    }
                }
            }
            return Err(err);
        }
        std::thread::spawn(move || {
            let mut stdin = SharedCodexWatchedWriter::new(stdin, writer_activity);
            let writer_context = stdin.activity_context();
            stdin.set_activity_context("initialize request");
            let initialize_result = send_codex_json_rpc_request(
                &mut stdin,
                &writer_pending_requests,
                "initialize",
                codex_initialize_params(),
                Duration::from_secs(180),
            )
            .map_err(anyhow::Error::new)
            .and_then(|_| {
                stdin.set_activity_context("initialized notification");
                write_codex_json_rpc_message(
                    &mut stdin,
                    &json_rpc_notification_message("initialized"),
                )
            });
            stdin.set_activity_context("idle");

            if let Err(err) = initialize_result {
                drop(stdin);
                let _ = watchdog_stop_tx.send(());
                let _ = writer_state.handle_shared_codex_runtime_exit(
                    &writer_runtime_id,
                    Some(&format!(
                        "failed to initialize shared Codex app-server: {err:#}"
                    )),
                );
                return;
            }

            while let Ok(command) = input_rx.recv() {
                // Held with the load of its thread, to come back when it settles.
                let Some(command) =
                    shared_codex_command_ready_for_writer(&writer_sessions, command)
                else {
                    continue;
                };
                stdin.set_command_budget(&command);
                let command_result = match command {
                    CodexRuntimeCommand::ServerExited => break,
                    CodexRuntimeCommand::Prompt {
                        session_id,
                        command,
                    } => {
                        let active_turn_generation = command.active_turn_generation;
                        stdin.set_activity_context(format!("command=Prompt session={session_id}"));
                        handle_shared_codex_prompt_command_result(
                            &writer_state,
                            &session_id,
                            &writer_runtime_token,
                            active_turn_generation,
                            handle_shared_codex_prompt_command(
                                &mut stdin,
                                &writer_pending_requests,
                                &writer_state,
                                &writer_runtime_id,
                                &writer_codex_home,
                                &writer_sessions,
                                &writer_thread_sessions,
                                &writer_input_tx,
                                Some(&writer_context),
                                &session_id,
                                command,
                            ),
                        )
                    }
                    CodexRuntimeCommand::StartThreadAfterConfig {
                        session_id,
                        request_id,
                        params,
                    } => handle_shared_codex_start_thread_after_config(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_runtime_id,
                        &writer_sessions,
                        &writer_thread_sessions,
                        &writer_input_tx,
                        Some(&writer_context),
                        &session_id,
                        request_id,
                        params,
                    ),
                    CodexRuntimeCommand::ContinueThreadSetup {
                        session_id,
                        request_id,
                        params,
                    } => handle_shared_codex_continue_thread_setup(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_runtime_id,
                        &writer_sessions,
                        &writer_thread_sessions,
                        &writer_input_tx,
                        Some(&writer_context),
                        &session_id,
                        request_id,
                        params,
                    ),
                    CodexRuntimeCommand::UnarchiveThreadForReload {
                        session_id,
                        request_id,
                        archive,
                        resume_params,
                        load,
                    } => handle_shared_codex_unarchive_thread_for_reload(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_runtime_id,
                        &writer_sessions,
                        &writer_input_tx,
                        Some(&writer_context),
                        &session_id,
                        request_id,
                        archive,
                        resume_params,
                        load,
                    ),
                    CodexRuntimeCommand::RestoreThreadAfterReload { thread_id } => {
                        handle_shared_codex_restore_thread_after_reload(
                            &mut stdin,
                            &writer_pending_requests,
                            &writer_sessions,
                            &writer_input_tx,
                            Some(&writer_context),
                            thread_id,
                        )
                    }
                    CodexRuntimeCommand::ResumeThreadAfterReload {
                        session_id,
                        request_id,
                        resume_params,
                        load,
                    } => handle_shared_codex_resume_thread_after_reload(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_runtime_id,
                        &writer_sessions,
                        &writer_thread_sessions,
                        &writer_input_tx,
                        Some(&writer_context),
                        &session_id,
                        request_id,
                        resume_params,
                        load,
                    ),
                    CodexRuntimeCommand::StartTurnAfterSetup {
                        session_id,
                        thread_id,
                        command,
                    } => {
                        let active_turn_generation = command.active_turn_generation;
                        stdin.set_activity_context(format!(
                            "command=StartTurnAfterSetup session={session_id} thread={thread_id}"
                        ));
                        handle_shared_codex_prompt_command_result(
                            &writer_state,
                            &session_id,
                            &writer_runtime_token,
                            active_turn_generation,
                            handle_shared_codex_start_turn(
                                &mut stdin,
                                &writer_pending_requests,
                                &writer_state,
                                &writer_runtime_id,
                                &writer_sessions,
                                &writer_thread_sessions,
                                Some(&writer_context),
                                &session_id,
                                &thread_id,
                                Some(SHARED_CODEX_TURN_STARTED_WATCHDOG),
                                command,
                            ),
                        )
                    }
                    CodexRuntimeCommand::ReviewerMcpReady {
                        scope,
                        command,
                        watchdog,
                    } => handle_shared_codex_prompt_command_result(
                        &writer_state,
                        &scope.session_id,
                        &writer_runtime_token,
                        scope.generation,
                        handle_shared_codex_start_turn_inner(
                            &mut stdin,
                            &writer_pending_requests,
                            &writer_state,
                            &writer_runtime_id,
                            &writer_sessions,
                            &writer_thread_sessions,
                            Some(&writer_context),
                            &scope.session_id,
                            &scope.thread_id,
                            watchdog,
                            command,
                            Some(&scope),
                        ),
                    ),
                    CodexRuntimeCommand::RecoverLostThread {
                        session_id,
                        request_id,
                        thread_id,
                        detail,
                    } => handle_shared_codex_lost_thread_recovery(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_runtime_id,
                        &writer_codex_home,
                        &writer_sessions,
                        &writer_thread_sessions,
                        &writer_input_tx,
                        Some(&writer_context),
                        &session_id,
                        &request_id,
                        &thread_id,
                        &detail,
                    ),
                    CodexRuntimeCommand::JsonRpcRequest {
                        method,
                        params,
                        timeout,
                        response_tx,
                        caller_gave_up: _,
                    } => {
                        stdin.set_activity_context(format!(
                            "command=JsonRpcRequest method={method}"
                        ));
                        note_shared_codex_thread_request_outside_reload(
                            &writer_sessions,
                            &method,
                            &params,
                        );
                        let request_id = Uuid::new_v4().to_string();
                        stdin.set_activity_context(format!(
                            "jsonrpc_request method={method} id={request_id}"
                        ));
                        // Fire-and-forget: write the request, then spawn a
                        // waiter thread for the response. The writer thread
                        // returns immediately so other commands are not blocked.
                        start_shared_codex_rpc_command(
                            &mut stdin,
                            &writer_pending_requests,
                            request_id,
                            &method,
                            params,
                            timeout,
                            response_tx,
                        )
                    }
                    CodexRuntimeCommand::JsonRpcResponse { response } => {
                        stdin.set_activity_context(format!(
                            "jsonrpc_response id={}",
                            response.request_id
                        ));
                        write_codex_json_rpc_message(
                            &mut stdin,
                            &codex_json_rpc_response_message(&response),
                        )
                    }
                    CodexRuntimeCommand::JsonRpcNotification { method } => {
                        stdin.set_activity_context(format!(
                            "command=JsonRpcNotification method={method}"
                        ));
                        write_codex_json_rpc_message(
                            &mut stdin,
                            &json_rpc_notification_message(&method),
                        )
                    }
                    CodexRuntimeCommand::InterruptTurn {
                        response_tx,
                        thread_id,
                        turn_id,
                    } => {
                        let request_id = Uuid::new_v4().to_string();
                        stdin.set_activity_context(format!(
                            "jsonrpc_request method=turn/interrupt id={request_id} thread={thread_id} turn={turn_id}"
                        ));
                        // Fire-and-forget: write the interrupt request, then
                        // spawn a waiter thread for the ack. The writer thread
                        // returns immediately so new commands (e.g. a follow-up
                        // prompt) are not blocked behind a slow interrupt ack.
                        match start_codex_json_rpc_request_with_id(
                            &mut stdin,
                            &writer_pending_requests,
                            request_id,
                            "turn/interrupt",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                            }),
                        ) {
                            Ok(pending) => {
                                let waiter_pending = writer_pending_requests.clone();
                                std::thread::spawn(move || match wait_for_codex_json_rpc_response(
                                    &waiter_pending,
                                    pending,
                                    "turn/interrupt",
                                    Some(Duration::from_secs(30)),
                                ) {
                                    Ok(_) => {
                                        let _ = response_tx.send(Ok(()));
                                    }
                                    Err(
                                        CodexResponseError::JsonRpc(detail)
                                        | CodexResponseError::Timeout(detail)
                                        | CodexResponseError::Transport(detail),
                                    ) => {
                                        let _ = response_tx.send(Err(detail));
                                    }
                                });
                                Ok(())
                            }
                            Err(CodexResponseError::Transport(detail)) => Err(anyhow!(detail)),
                            Err(
                                CodexResponseError::JsonRpc(detail)
                                | CodexResponseError::Timeout(detail),
                            ) => {
                                let _ = response_tx.send(Err(detail));
                                Ok(())
                            }
                        }
                    }
                    CodexRuntimeCommand::RefreshModelList { response_tx } => {
                        stdin.set_activity_context("command=RefreshModelList");
                        fire_codex_model_list_page(
                            &mut stdin,
                            &writer_pending_requests,
                            &writer_input_tx,
                            None,
                            Vec::new(),
                            1,
                            response_tx,
                        )
                    }
                    CodexRuntimeCommand::RefreshModelListPage {
                        cursor,
                        accumulated,
                        page_count,
                        response_tx,
                    } => {
                        stdin.set_activity_context(format!(
                            "command=RefreshModelListPage page={page_count}"
                        ));
                        fire_codex_model_list_page(
                            &mut stdin,
                            &writer_pending_requests,
                            &writer_input_tx,
                            Some(cursor),
                            accumulated,
                            page_count,
                            response_tx,
                        )
                    }
                };
                stdin.set_activity_context("idle");

                if let Err(err) = command_result {
                    let _ = writer_state.handle_shared_codex_runtime_exit(
                        &writer_runtime_id,
                        Some(&shared_codex_runtime_command_error_detail(&err)),
                    );
                    break;
                }
            }

            // Close the pipe before thread teardown so the child can observe EOF
            // promptly even if later cleanup work is refactored.
            drop(stdin);
            let _ = watchdog_stop_tx.send(());
        });
    }

    {
        let reader_state = state.clone();
        let reader_pending_requests = pending_requests.clone();
        let reader_sessions = sessions.clone();
        let reader_thread_sessions = thread_sessions.clone();
        let reader_runtime_id = runtime_id.clone();
        let reader_input_tx = input_tx.clone();
        let reader_stdout_activity = stdout_activity.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line_buf = Vec::new();
            let mut consecutive_bad_json_lines = 0usize;
            let mut runtime_failure: Option<String> = None;

            loop {
                let bytes_read = match read_capped_child_stdout_line(
                    &mut reader,
                    &mut line_buf,
                    SHARED_CODEX_STDOUT_LINE_MAX_BYTES,
                    "shared Codex app-server stdout",
                ) {
                    Ok(bytes_read) => bytes_read,
                    Err(err) => {
                        runtime_failure = Some(format!(
                            "failed to read stdout from shared Codex app-server: {err}"
                        ));
                        break;
                    }
                };

                if bytes_read == 0 {
                    break;
                }

                // Any stdout line — event, response, even a bad-JSON one — proves
                // the app-server process is alive and producing output. Stamp
                // BEFORE parsing/validity checks: this feeds the busy-vs-wedged
                // decision in `handle_shared_codex_startup_response_error`, and
                // that decision is about liveness, not about protocol health.
                *reader_stdout_activity
                    .lock()
                    .expect("shared Codex stdout activity mutex poisoned") =
                    std::time::Instant::now();

                let raw_line = String::from_utf8_lossy(&line_buf);
                let trimmed = raw_line.trim_end();
                if trimmed.is_empty() {
                    consecutive_bad_json_lines = 0;
                    continue;
                }
                let message: Value = match serde_json::from_str(trimmed) {
                    Ok(message) => {
                        consecutive_bad_json_lines = 0;
                        message
                    }
                    Err(err) => {
                        consecutive_bad_json_lines += 1;
                        if private_account_wire {
                            if consecutive_bad_json_lines
                                >= SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES
                            {
                                runtime_failure =
                                    Some("Codex account app-server sent invalid JSON".into());
                                break;
                            }
                            continue;
                        }
                        let preview = truncate_child_stdout_log_line(
                            trimmed,
                            SHARED_CODEX_STDOUT_LOG_PREVIEW_MAX_CHARS,
                        );
                        eprintln!(
                            "[termal] skipping non-JSON line from shared Codex app-server \
                             ({err}, {consecutive_bad_json_lines}/{}): {preview}",
                            SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES,
                        );
                        if let Some(detail) = shared_codex_bad_json_streak_failure_detail(
                            consecutive_bad_json_lines,
                            trimmed,
                        ) {
                            runtime_failure = Some(detail);
                            break;
                        }
                        continue;
                    }
                };

                if let Some(wire) = &account_wire {
                    wire.receive(&message, &reader_pending_requests);
                    continue;
                }
                if let Err(err) = handle_shared_codex_app_server_message(
                    &message,
                    &reader_state,
                    &reader_runtime_id,
                    &reader_pending_requests,
                    &reader_sessions,
                    &reader_thread_sessions,
                    &reader_input_tx,
                ) {
                    if shared_codex_app_server_error_is_stale_session(&err) {
                        eprintln!(
                            "[termal] non-fatal error handling shared Codex app-server event: {err:#}"
                        );
                        continue;
                    }
                    runtime_failure = Some(format!(
                        "failed to handle shared Codex app-server event: {err:#}"
                    ));
                    break;
                }
            }

            if let Some(wire) = &account_wire {
                wire.exited();
            }
            // Always fail pending requests and notify sessions, even on
            // clean EOF. Without this, sessions remain "active" in the UI
            // with no events ever arriving.
            let detail = runtime_failure
                .as_deref()
                .unwrap_or("shared Codex app-server exited");
            fail_pending_codex_requests(&reader_pending_requests, detail);
            let _ = reader_state
                .handle_shared_codex_runtime_exit(&reader_runtime_id, runtime_failure.as_deref());

            let mut sessions = reader_sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            for session_state in sessions.values_mut() {
                session_state.pending_turn_start_request_id = None;
                if let Some(cancel_tx) = session_state.turn_started_watchdog_cancel_tx.take() {
                    let _ = cancel_tx.send(());
                }
                session_state.turn_started_before_response = false;
                session_state.recorder.streaming_text_message_id = None;
                session_state.turn_id = None;
                session_state.completed_turn_id = None;
                session_state.turn_started = false;
                session_state.turn_started_at = None;
            }
        });
    }

    {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if private_account_wire || !should_forward_runtime_stderr_line("codex", &line) {
                    continue;
                }
                let timestamp = runtime_stderr_timestamp();
                let prefix = format_runtime_stderr_prefix("codex", &timestamp);
                eprintln!("{prefix} {line}");
            }
        });
    }

    {
        let wait_state = state.clone();
        let wait_process = process.clone();
        let wait_input_tx = input_tx.clone();
        let wait_pending_requests = pending_requests.clone();
        let wait_runtime_id = runtime_id.clone();
        #[cfg(windows)]
        let wait_tree = tree.clone();
        std::thread::spawn(move || {
            let result = wait_process.wait();
            // The waiter owns the job for the app-server's lifetime. Closing
            // the last handle also ends descendants that outlive its root.
            #[cfg(windows)]
            drop(wait_tree);
            // Only now has the process TermAl holds exited, a delegation's
            // keeper included; until then no failure path may kill it.
            if result.is_ok() {
                owned_codex_server_exited(&wait_state, &wait_runtime_id);
                wait_state
                    .codex_account
                    .finish_shared_exit(&wait_runtime_id);
            }
            match result {
                Ok(status) if status.success() => {
                    fail_pending_codex_requests(
                        &wait_pending_requests,
                        "shared Codex app-server exited while waiting for a pending response",
                    );
                    let _ = wait_state.handle_shared_codex_runtime_exit(&wait_runtime_id, None);
                }
                Ok(status) => {
                    let detail = format!("shared Codex app-server exited with status {status}");
                    fail_pending_codex_requests(&wait_pending_requests, &detail);
                    let _ = wait_state
                        .handle_shared_codex_runtime_exit(&wait_runtime_id, Some(&detail));
                }
                Err(err) => {
                    let detail = format!("failed waiting for shared Codex app-server: {err}");
                    fail_pending_codex_requests(&wait_pending_requests, &detail);
                    let _ = wait_state
                        .handle_shared_codex_runtime_exit(&wait_runtime_id, Some(&detail));
                }
            }
            // The writer holds a sender to its own channel, so nothing else
            // ever wakes it once the server is gone. After the exit has been
            // reported, tell it so: it ends, stopping its stdin watchdog and
            // closing the pipe, without writing to it.
            let _ = wait_input_tx.send(CodexRuntimeCommand::ServerExited);
        });
    }

    #[cfg(windows)]
    launch_guard.resume(&process, &tree)?;
    Ok(SharedCodexRuntime {
        runtime_id,
        input_tx,
        process,
        sessions,
        thread_sessions,
        stdout_activity,
        owner,
    })
}
