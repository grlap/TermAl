// Starting a turn: the checks before `turn/start` is written (a stale
// hand-off, the reviewer MCP gate, the runtime still owning the session,
// the prompt's delivery attempt), the request, and the waiter that takes
// the reply, records the prompt's delivery and the turn's identity, arms
// the `turn/started` watchdog and handles a reply error. Under test, the
// hook that reports a reply waiter's end. Does not own the watchdog's
// wait and expiry (turn_started.rs). New file, split from codex.rs.

use crate::codex::approval_sandbox::codex_native_approval_policy;
use crate::codex::failures::{
    fail_shared_codex_turn_after_start_error, fail_shared_codex_turn_without_runtime_exit,
    handle_shared_codex_startup_response_error,
};
use crate::codex::launcher_output::{
    confirm_codex_launch_calls, discard_codex_launch_queue, replay_codex_launch_frames,
};
use crate::codex::responses::{
    SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE, SHARED_CODEX_RESPONSE_POLL_SLICE,
    wait_for_shared_codex_response_while_server_active,
};
use crate::codex::reviewer_mcp::{
    CODEX_REVIEWER_MCP_BUDGET, CodexReviewerMcpObservation, CodexReviewerMcpOutcome,
    CodexReviewerMcpScope, codex_reviewer_mcp_current, codex_reviewer_mcp_params,
    codex_reviewer_mcp_scope, codex_reviewer_mcp_scope_with_stop,
    record_codex_reviewer_mcp_observation,
};
use crate::codex::reviewer_mcp_lifecycle::{
    fail_codex_reviewer_mcp, spawn_codex_reviewer_mcp_observation,
};
use crate::codex::rpc::{
    shared_codex_runtime_command_error_detail, start_codex_json_rpc_request,
    start_codex_json_rpc_request_with_id,
};
use crate::codex::stdin_watchdog::{SharedCodexStdinContextState, set_shared_codex_writer_context};
use crate::codex::terminal_ownership::{
    apply_owned_shared_codex_notification, hold_unresolved_codex_terminal,
    take_proven_codex_terminal,
};
use crate::codex::turn_cleanup::clear_shared_codex_turn_session_state;
use crate::codex::turn_started::{
    SharedCodexTurnStartedWatchdogConfig, handle_shared_codex_turn_started_watchdog_expiry,
    wait_for_shared_codex_turn_started_or_timeout,
};
use crate::prompt_queue::PromptDeliveryOutcome;
use crate::runtime::{
    CodexPendingRequestMap, CodexPromptCommand, CodexResponseError, SharedCodexSessionMap,
    SharedCodexThreadMap, codex_sandbox_policy_value,
};
use crate::session::RuntimeToken;
use crate::state::{AppState, RuntimeMatchOutcome};
use crate::turns::codex_user_input_items;
use crate::wire::DelegationMode;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
#[cfg(test)]
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, mpsc};
#[cfg(test)]
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use uuid::Uuid;

#[cfg(test)]
static TEST_CODEX_REPLY_WAITER_DONE: LazyLock<Mutex<HashMap<String, mpsc::Sender<()>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Test-only: held by the thread that waits for one request's reply. Its drop
/// tells a registered test that the thread has done everything it will do.
#[cfg(test)]
pub(crate) struct TestCodexReplyWaiterDone(pub(crate) String);

#[cfg(test)]
impl Drop for TestCodexReplyWaiterDone {
    fn drop(&mut self) {
        if let Some(tx) = TEST_CODEX_REPLY_WAITER_DONE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0)
        {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
pub(crate) fn register_codex_reply_waiter_done(request_id: &str) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    TEST_CODEX_REPLY_WAITER_DONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(request_id.to_owned(), tx);
    rx
}

/// Sends `turn/start` as a fire-and-forget request and spawns a waiter thread
/// for the response. Called directly when the thread id is already known, or
/// via the `StartTurnAfterSetup` command after thread setup completes.
pub(crate) fn handle_shared_codex_start_turn(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    thread_id: &str,
    turn_started_watchdog_config: Option<SharedCodexTurnStartedWatchdogConfig>,
    command: CodexPromptCommand,
) -> Result<()> {
    handle_shared_codex_start_turn_inner(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        thread_sessions,
        writer_context,
        session_id,
        thread_id,
        turn_started_watchdog_config,
        command,
        None,
    )
}

pub(crate) fn handle_shared_codex_start_turn_inner(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    thread_id: &str,
    turn_started_watchdog_config: Option<SharedCodexTurnStartedWatchdogConfig>,
    command: CodexPromptCommand,
    approved_scope: Option<&CodexReviewerMcpScope>,
) -> Result<()> {
    const SHARED_CODEX_TURN_START_TIMEOUT: Duration = Duration::from_secs(120);
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    let active_turn_generation = command.active_turn_generation;
    let request_id = Uuid::new_v4().to_string();

    // A setup in flight here means this is a STALE `StartTurnAfterSetup` hand-off and
    // the session has re-armed underneath it. Abandon it, touching nothing.
    //
    // Why a setup can be here at all — the earlier claim that it could not was wrong,
    // and it was wrong in an expensive way, so state the real shape:
    //
    //   * The waiter clears the setup slot in `complete_shared_codex_thread_setup` and
    //     only THEN sends the hand-off. The writer runs freely in that gap, so a detach
    //     plus a fresh prompt can land in between — and the fresh prompt, finding no
    //     thread and no setup, claims a NEW one.
    //   * Serializing prompt handling and turn start on the writer thread does not help.
    //     The hand-off is enqueued by a WAITER; writer serialization says nothing about
    //     what a waiter puts on the queue.
    //   * The runtime-id check below does not catch it either: every session on the
    //     shared app-server carries the same `runtime_id` (cloned from
    //     `SharedCodexRuntime` in `spawn_codex_runtime_owned_by`), so detach + re-attach yields
    //     the SAME id and the check returns `Applied`. It is a PROCESS check, not an
    //     ATTACHMENT check.
    //
    // This is checked BEFORE the record is touched so a stale hand-off cannot persist
    // the detached attachment's sandbox/approval/effort onto the re-armed session
    // either. It runs on the writer thread and only the writer claims setups, so the
    // slot cannot fill behind us between here and the block below.
    //
    // The prompt-command fast path never reaches this branch: it decides `StartTurn`
    // only when the slot is empty, and parks otherwise.
    //
    // NOTE: the thread this stale hand-off was carrying is now unowned — nothing
    // suppresses it, so discovery can re-import it. That deeper attachment-
    // generation gap is not something this bail can fix.
    let superseding_setup_request_id = {
        let sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        sessions
            .get(session_id)
            .and_then(|session_state| session_state.pending_thread_setup.as_ref())
            .map(|setup| setup.request_id.clone())
    };
    if let Some(superseding_setup_request_id) = superseding_setup_request_id {
        eprintln!(
            "shared codex> abandoning a stale turn hand-off for session `{session_id}` \
             (thread `{thread_id}`): the session re-armed with thread setup \
             `{superseding_setup_request_id}` while the hand-off was in flight"
        );
        return Ok(());
    }

    // Drop the state guard before scope construction/settlement locks it again.
    let mcp_mode = if approved_scope.is_none() {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .delegations
            .iter()
            .find(|d| {
                d.child_session_id == session_id
                    && matches!(d.mode, DelegationMode::Reviewer | DelegationMode::Evaluator)
            })
            .map(|d| d.mode)
    } else {
        None
    };
    if let Some(scope) = approved_scope {
        let gate_matches = sessions
            .lock()
            .expect("shared Codex session mutex poisoned")
            .get(session_id)
            .is_some_and(|s| {
                s.thread_id.as_deref() == Some(thread_id)
                    && s.reviewer_mcp_gate.as_deref() == Some(&scope.gate)
            });
        if !gate_matches {
            return Ok(());
        }
        if !codex_reviewer_mcp_current(&state.inner.lock().expect("state mutex poisoned"), scope) {
            fail_codex_reviewer_mcp(
                state,
                scope,
                &format!(
                    "{} lost send eligibility before model work started.",
                    scope.label()
                ),
            );
            return Ok(());
        }
    } else if let Some(mode) = mcp_mode {
        let label = if mode == DelegationMode::Evaluator {
            "Evaluator MCP"
        } else {
            "Reviewer MCP"
        };
        let Some(scope) = codex_reviewer_mcp_scope(state, session_id, thread_id, runtime_id)
            .filter(|s| s.generation == command.active_turn_generation)
        else {
            if let Some(scope) = codex_reviewer_mcp_scope_with_stop(
                state, session_id, thread_id, runtime_id, true, false,
            )
            .filter(|s| s.generation == command.active_turn_generation)
            {
                fail_codex_reviewer_mcp(
                    state,
                    &scope,
                    &format!(
                        "{} startup fenced by a runtime stop; model work was not started.",
                        scope.label()
                    ),
                );
            } else if state
                .inner
                .lock()
                .expect("state mutex poisoned")
                .sessions
                .iter()
                .any(|r| {
                    r.session.id == session_id
                        && r.external_session_id.as_deref() == Some(thread_id)
                })
            {
                fail_shared_codex_turn_without_runtime_exit(
                    state,
                    session_id,
                    runtime_id,
                    command.active_turn_generation,
                    &format!("{label} startup scope is unavailable; model work was not started."),
                    "delegation MCP startup scope",
                );
            }
            return Ok(());
        };
        {
            let mut sessions = sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            let Some(s) = sessions
                .get_mut(session_id)
                .filter(|s| s.thread_id.as_deref() == Some(thread_id))
            else {
                return Ok(());
            };
            if s.reviewer_mcp_gate
                .as_deref()
                .is_some_and(|g| g.starts_with("finish:"))
            {
                return Ok(());
            }
            s.reviewer_mcp_gate = Some(scope.gate.clone());
        }
        let request = start_codex_json_rpc_request(
            writer,
            pending_requests,
            "mcpServerStatus/list",
            codex_reviewer_mcp_params(&scope, None),
        );
        spawn_codex_reviewer_mcp_observation(
            state.clone(),
            sessions.clone(),
            scope,
            Some((pending_requests.clone(), request)),
            Some((command, turn_started_watchdog_config)),
            None,
        );
        return Ok(());
    }

    // Session may have been killed between thread setup and StartTurnAfterSetup
    // arriving. Fail the turn gracefully instead of crashing the shared runtime.
    match state.record_codex_runtime_config_if_runtime_matches(
        session_id,
        &runtime_token,
        active_turn_generation,
        command.sandbox_mode,
        command.approval_policy,
        command.reasoning_effort,
    ) {
        Ok(RuntimeMatchOutcome::Applied) => {}
        Ok(RuntimeMatchOutcome::SessionMissing | RuntimeMatchOutcome::RuntimeMismatch) => {
            return Ok(());
        }
        Err(err) => {
            eprintln!(
                "runtime state warning> failed to persist shared Codex runtime config \
                 for session `{session_id}`: {err:#}"
            );
            fail_shared_codex_turn_without_runtime_exit(
                state,
                session_id,
                runtime_id,
                active_turn_generation,
                "Failed to save session state. Check disk space and permissions.",
                "persisting shared Codex runtime config",
            );
            return Ok(());
        }
    }

    let (launcher_queue, launch_attachment) = {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        let session_state = sessions.entry(session_id.to_owned()).or_default();
        // `clear_shared_codex_turn_session_state` clears `pending_thread_setup` — which
        // owns a user's PROMPT, not just a marker. It cannot be eating one here: we
        // returned early above if a setup was in flight, and only this (writer) thread
        // ever claims one, so the slot cannot have filled behind us.
        //
        // That early bail is the ONLY thing standing between this line and destroying a
        // prompt the user just typed. An earlier revision relied on a `debug_assert!`
        // and a claim that the writer thread's serialization made this unreachable. It
        // was reachable —
        // `stale_start_turn_handoff_leaves_the_setup_that_re_armed_the_session_alone`
        // is the test that proves it. Do not reintroduce that reasoning.
        let same_thread = session_state.thread_id.as_deref() == Some(thread_id);
        let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
        let retained_closed = same_thread
            .then(|| {
                session_state
                    .launch_calls
                    .take_retained_closed_queues(thread_id, &runtime_token)
            })
            .unwrap_or_default();
        session_state.thread_id = Some(thread_id.to_owned());
        clear_shared_codex_turn_session_state(session_state);
        session_state
            .launch_calls
            .restore_retained_closed_queues(retained_closed);
        session_state.pending_turn_start_request_id = Some(request_id.clone());
        session_state.active_turn_generation = Some(active_turn_generation);
        session_state.turn_started = false;
        (
            session_state.launch_calls.pending.clone(),
            session_state.attachment.clone(),
        )
    };

    let project_environment_notice = state.project_environment_notice(session_id);
    let prompt = project_environment_notice
        .as_ref()
        .map(|notice| format!("{notice}\n\n{}", command.prompt));
    set_shared_codex_writer_context(
        writer_context,
        format!(
            "jsonrpc_request method=turn/start id={request_id} session={session_id} thread={thread_id}"
        ),
    );
    // Check approved-send eligibility under the guards, then release before I/O.
    // In-flight Stop/replacement handling owns the ordinary check-to-write window.
    let reviewer_shared_guard = approved_scope.map(|_| {
        sessions
            .lock()
            .expect("shared Codex session mutex poisoned")
    });
    if approved_scope.is_some_and(|scope| {
        !reviewer_shared_guard
            .as_deref()
            .expect("reviewer guard")
            .get(session_id)
            .is_some_and(|s| s.reviewer_mcp_gate.as_deref() == Some(&scope.gate))
    }) {
        return Ok(());
    }
    let reviewer_send_guard =
        approved_scope.map(|_| state.inner.lock().expect("state mutex poisoned"));
    if approved_scope.is_some_and(|scope| {
        !codex_reviewer_mcp_current(
            reviewer_send_guard.as_deref().expect("reviewer guard"),
            scope,
        )
    }) {
        drop(reviewer_send_guard);
        drop(reviewer_shared_guard);
        fail_codex_reviewer_mcp(
            state,
            approved_scope.expect("approved reviewer"),
            &format!(
                "{} lost send eligibility before model work started.",
                approved_scope.expect("approved scope").label()
            ),
        );
        return Ok(());
    }
    if let Some((scope, reason)) = approved_scope.and_then(|scope| {
        reviewer_shared_guard
            .as_deref()
            .and_then(|shared| shared.get(session_id))
            .and_then(|s| s.reviewer_mcp_failure.clone())
            .map(|reason| (scope, reason))
    }) {
        drop(reviewer_send_guard);
        let saved = record_codex_reviewer_mcp_observation(
            state,
            scope,
            CodexReviewerMcpObservation {
                phase: "startup".to_owned(),
                outcome: CodexReviewerMcpOutcome::Failed,
                elapsed_ms: scope
                    .query_started
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
                budget_ms: CODEX_REVIEWER_MCP_BUDGET.as_millis() as u64,
                measurement: "readiness query to failed send-boundary recheck".to_owned(),
                reason,
            },
        );
        drop(reviewer_shared_guard);
        if !matches!(saved, Ok(false)) {
            fail_codex_reviewer_mcp(
                state,
                scope,
                &if saved.is_err() {
                    format!(
                        "Failed to persist {} startup failure; model work was not started.",
                        scope.label()
                    )
                } else {
                    format!(
                        "{} startup failed before send; see the persisted typed observation.",
                        scope.label()
                    )
                },
            );
        }
        return Ok(());
    }
    drop(reviewer_send_guard);
    drop(reviewer_shared_guard);
    // From here the prompt may reach Codex. A receipted prompt is admitted
    // only while its exact attempt is still unwritten; one already settled
    // (rejected, so known unsent) or gone is never written now, and this
    // request's own marker, if it is still this request's, is cleared.
    if !state.begin_prompt_delivery_runtime_write(
        session_id,
        &runtime_token,
        active_turn_generation,
        command.delivery_receipt.as_ref(),
    ) {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        if let Some(session_state) = sessions.get_mut(session_id)
            && session_state.pending_turn_start_request_id.as_deref() == Some(&request_id)
            && session_state.active_turn_generation == Some(active_turn_generation)
        {
            session_state.pending_turn_start_request_id = None;
            session_state.turn_started_before_response = false;
            session_state.turn_started = false;
        }
        return Ok(());
    }
    let turn_start_result = start_codex_json_rpc_request_with_id(
        writer,
        pending_requests,
        request_id.clone(),
        "turn/start",
        json!({
            "threadId": thread_id,
            "cwd": command.cwd,
            "approvalPolicy": codex_native_approval_policy(command.approval_policy, command.sandbox_mode),
            "effort": command.reasoning_effort.as_api_value(),
            "model": command.model,
            // Explicit null clears any sticky thread tier when the session
            // returns from Fast to Standard.
            "serviceTier": command.service_tier,
            "sandboxPolicy": codex_sandbox_policy_value(command.sandbox_mode),
            "input": codex_user_input_items(prompt.as_deref().unwrap_or(&command.prompt), &command.attachments),
        }),
    );
    let pending_turn_request = match turn_start_result {
        Ok(pending_turn_request) => pending_turn_request,
        Err(err) => {
            let mut sessions = sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            if let Some(session_state) = sessions.get_mut(session_id) {
                if session_state.pending_turn_start_request_id.as_deref() == Some(&request_id) {
                    session_state.deferred_terminals.clear();
                    session_state.turn_id_provisional = false;
                    session_state.pending_turn_start_request_id = None;
                    session_state.turn_started_before_response = false;
                    session_state.turn_started = false;
                }
            }
            drop(sessions);
            // Part of the request may have reached Codex: a receipted
            // prompt's delivery is unknown (prompt_delivery.rs).
            state.note_prompt_delivery_outcome(
                session_id,
                Some(active_turn_generation),
                PromptDeliveryOutcome::Ambiguous(format!(
                    "writing turn/start to Codex failed: {err:?}"
                )),
            );
            return Err(err.into());
        }
    };

    let wait_pending_requests = pending_requests.clone();
    let wait_sessions = sessions.clone();
    let wait_thread_sessions = thread_sessions.clone();
    let wait_state = state.clone();
    let wait_runtime_id = runtime_id.to_owned();
    let wait_session_id = session_id.to_owned();
    let launch_thread = thread_id.to_owned();
    std::thread::spawn(move || {
        #[cfg(test)]
        let _waiter_done = TestCodexReplyWaiterDone(request_id.clone());
        // Same liveness-scaled wait as thread setup: a busy server can ack
        // `turn/start` late without being dead, and the ack mattering less
        // than the events does not make a spurious runtime-wide failure okay.
        let result = wait_for_shared_codex_response_while_server_active(
            &wait_pending_requests,
            pending_turn_request,
            "turn/start",
            &wait_state,
            &wait_runtime_id,
            SHARED_CODEX_TURN_START_TIMEOUT,
            SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE,
            SHARED_CODEX_RESPONSE_POLL_SLICE,
        );

        // What the `turn/start` reply says about a receipted prompt's
        // delivery (prompt_delivery.rs): the response accepts it; an error
        // response refuses the turn, so the prompt never reached the model;
        // a timeout or a broken transport leaves it unknown.
        let delivery_outcome = match &result {
            Ok(_) => PromptDeliveryOutcome::Accepted,
            Err(CodexResponseError::JsonRpc(detail)) => {
                PromptDeliveryOutcome::Rejected(format!("Codex refused the turn: {detail}"))
            }
            Err(error) => PromptDeliveryOutcome::Ambiguous(format!(
                "Codex's turn/start reply did not arrive: {error:?}"
            )),
        };
        wait_state.note_prompt_delivery_outcome(
            &wait_session_id,
            Some(active_turn_generation),
            delivery_outcome,
        );
        match result {
            Ok(turn_result) => {
                let mut watchdog_cancel_rx = None;
                let mut terminal_effect = None;
                {
                    let mut sessions = wait_sessions
                        .lock()
                        .expect("shared Codex session mutex poisoned");
                    let Some(session_state) = sessions.get_mut(&wait_session_id) else {
                        return;
                    };
                    if session_state.pending_turn_start_request_id.as_deref() != Some(&request_id) {
                        // An ID-less completion can close the turn while this
                        // exact request still owns proof for its launcher items.
                        let closed = launcher_queue
                            .lock()
                            .expect("Codex launch queue poisoned")
                            .closed_request
                            .as_deref()
                            == Some(&request_id);
                        let token = RuntimeToken::Codex(wait_runtime_id.clone());
                        if closed
                            && Arc::ptr_eq(&launch_attachment, &session_state.attachment)
                            && session_state.thread_id.as_deref() == Some(launch_thread.as_str())
                            && wait_state.session_matches_runtime_token(&wait_session_id, &token)
                        {
                            let native = turn_result.pointer("/turn/id").and_then(Value::as_str);
                            if let Some(native_turn_id) = native {
                                wait_state.note_codex_turn_and_command_cwd(
                                    &wait_session_id,
                                    &token,
                                    active_turn_generation,
                                    Some(native_turn_id),
                                    None,
                                    None,
                                );
                            }
                            let closed_duration_ms = launcher_queue
                                .lock()
                                .expect("Codex launch queue poisoned")
                                .closed_turn_duration_ms
                                .take();
                            if let (Some(native_turn_id), Some(duration_ms)) =
                                (native, closed_duration_ms)
                            {
                                wait_state.codex_token_usage.record_turn_duration(
                                    &wait_session_id,
                                    native_turn_id,
                                    duration_ms,
                                );
                            }
                            session_state.turn_state.confirm_launcher_turn(
                                Some(&launch_thread),
                                Some(active_turn_generation),
                                native,
                            );
                            replay_codex_launch_frames(
                                &wait_state,
                                &wait_session_id,
                                &token,
                                session_state,
                                &request_id,
                                &wait_thread_sessions,
                                &launcher_queue,
                                native,
                                Some(active_turn_generation),
                                true,
                            );
                        } else if closed {
                            let was_closed =
                                discard_codex_launch_queue(&launcher_queue, &request_id);
                            if Arc::ptr_eq(&launch_attachment, &session_state.attachment) {
                                let is_current_pending = Arc::ptr_eq(
                                    &launcher_queue,
                                    &session_state.launch_calls.pending,
                                );
                                session_state.launch_calls.note_closed_request_settled(
                                    &request_id,
                                    was_closed && !is_current_pending,
                                );
                            }
                        }
                        return;
                    }
                    // Keep the request marker until `turn/started` arrives.
                    // The response proves only that Codex accepted the RPC; the
                    // event establishes the routing identity used by every
                    // subsequent item/turn notification.
                    if session_state.active_turn_generation != Some(active_turn_generation)
                        || !wait_state.session_matches_runtime_token(
                            &wait_session_id,
                            &RuntimeToken::Codex(wait_runtime_id.clone()),
                        )
                    {
                        return;
                    }
                    let response_id = turn_result
                        .pointer("/turn/id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if response_id.is_none() && !session_state.deferred_terminals.is_empty() {
                        let _ = hold_unresolved_codex_terminal(
                            &wait_state,
                            &wait_session_id,
                            &RuntimeToken::Codex(wait_runtime_id.clone()),
                            session_state,
                        );
                    }
                    // The matching RPC proves identity independently of item routing.
                    session_state.turn_id = response_id.clone();
                    session_state.turn_id_provisional = false;
                    if let Some(native_turn_id) = response_id.as_deref() {
                        wait_state.note_codex_turn_and_command_cwd(
                            &wait_session_id,
                            &RuntimeToken::Codex(wait_runtime_id.clone()),
                            active_turn_generation,
                            Some(native_turn_id),
                            None,
                            None,
                        );
                    }
                    let deferred_terminal = take_proven_codex_terminal(
                        session_state,
                        &RuntimeToken::Codex(wait_runtime_id.clone()),
                        &request_id,
                        Some(active_turn_generation),
                        response_id.as_deref(),
                    );
                    let reconciled_early_start = session_state.turn_started_before_response;
                    session_state.turn_started_before_response = false;
                    if reconciled_early_start {
                        session_state.turn_state.confirm_launcher_turn(
                            session_state.thread_id.as_deref(),
                            Some(active_turn_generation),
                            response_id.as_deref(),
                        );
                        // The id-less notification arrived first. The response
                        // may supply its missing identity, but the notification
                        // itself is sufficient proof that the sole armed turn
                        // began. Fully id-less app-server builds remain routable
                        // through `turn_started` without arming a stale watchdog.
                        session_state.pending_turn_start_request_id = None;
                        session_state.turn_started = true;
                    } else {
                        // The response alone proves only acceptance. Wait for
                        // the matching notification even when it has no id.
                        session_state.turn_started = false;
                    }
                    confirm_codex_launch_calls(
                        &wait_state,
                        &wait_session_id,
                        &RuntimeToken::Codex(wait_runtime_id.clone()),
                        session_state,
                        &request_id,
                        &wait_thread_sessions,
                    );
                    if !reconciled_early_start && turn_started_watchdog_config.is_some() {
                        let (cancel_tx, cancel_rx) = mpsc::channel();
                        session_state.turn_started_watchdog_cancel_tx = Some(cancel_tx);
                        watchdog_cancel_rx = Some(cancel_rx);
                    }
                    if let Some(terminal) = deferred_terminal {
                        let method = terminal.get("method").and_then(Value::as_str).unwrap_or("");
                        match apply_owned_shared_codex_notification(
                            method,
                            &terminal,
                            &wait_state,
                            &wait_session_id,
                            &RuntimeToken::Codex(wait_runtime_id.clone()),
                            &wait_thread_sessions,
                            session_state,
                        ) {
                            Ok(effect) => terminal_effect = effect,
                            Err(error) => {
                                eprintln!(
                                    "runtime state warning> deferred Codex terminal: {error:#}"
                                );
                            }
                        }
                    }
                }
                if let Some(effect) = terminal_effect {
                    if let Err(error) = effect.apply(&wait_state, &wait_sessions) {
                        eprintln!("runtime state warning> deferred Codex terminal: {error:#}");
                    }
                }

                if let (Some(watchdog_cancel_rx), Some(watchdog_config)) =
                    (watchdog_cancel_rx, turn_started_watchdog_config)
                {
                    if wait_for_shared_codex_turn_started_or_timeout(
                        &watchdog_cancel_rx,
                        watchdog_config,
                        || wait_state.shared_codex_stdout_silence_if_matches(&wait_runtime_id),
                    ) {
                        handle_shared_codex_turn_started_watchdog_expiry(
                            &wait_state,
                            &wait_sessions,
                            &wait_thread_sessions,
                            &wait_runtime_id,
                            &wait_session_id,
                            &request_id,
                            watchdog_config.silence_limit,
                        );
                    }
                }
            }
            Err(error) => {
                let should_fail = {
                    let mut sessions = wait_sessions
                        .lock()
                        .expect("shared Codex session mutex poisoned");
                    let Some(session_state) = sessions.get_mut(&wait_session_id) else {
                        return;
                    };
                    let token = RuntimeToken::Codex(wait_runtime_id.clone());
                    let same_attachment =
                        Arc::ptr_eq(&launch_attachment, &session_state.attachment);
                    let same_thread =
                        session_state.thread_id.as_deref() == Some(launch_thread.as_str());
                    let is_active_pending =
                        session_state.pending_turn_start_request_id.as_deref() == Some(&request_id);
                    session_state.launch_calls.finish_failed_request(
                        &wait_state,
                        &wait_session_id,
                        &token,
                        &launch_thread,
                        &launcher_queue,
                        &request_id,
                        Some(active_turn_generation),
                        session_state.active_turn_generation,
                        &session_state.retired_turn_ids,
                        session_state.terminal_identity_unresolved,
                        same_attachment,
                        same_thread,
                    );
                    if !is_active_pending {
                        false
                    } else {
                        session_state.deferred_terminals.clear();
                        session_state.turn_id_provisional = false;
                        session_state.pending_turn_start_request_id = None;
                        session_state.turn_started_before_response = false;
                        session_state.turn_started = false;
                        true
                    }
                };
                if should_fail {
                    match error {
                        CodexResponseError::JsonRpc(detail) => {
                            if let Err(err) = fail_shared_codex_turn_after_start_error(
                                &wait_state,
                                &wait_session_id,
                                &wait_runtime_id,
                                active_turn_generation,
                                &detail,
                            ) {
                                eprintln!(
                                    "runtime state warning> failed to mark shared Codex turn error for session `{}`: {err:#}",
                                    wait_session_id
                                );
                            }
                        }
                        CodexResponseError::Timeout(detail) => {
                            handle_shared_codex_startup_response_error(
                                &wait_state,
                                &wait_runtime_id,
                                &wait_session_id,
                                active_turn_generation,
                                SHARED_CODEX_TURN_START_TIMEOUT,
                                CodexResponseError::Timeout(detail),
                            );
                        }
                        CodexResponseError::Transport(detail) => {
                            if let Err(err) = wait_state.handle_shared_codex_runtime_exit(
                                &wait_runtime_id,
                                Some(&shared_codex_runtime_command_error_detail(&anyhow!(detail))),
                            ) {
                                eprintln!(
                                    "runtime state warning> failed to tear down shared Codex runtime for session `{}`: {err:#}",
                                    wait_session_id
                                );
                            }
                        }
                    }
                }
            }
        }
    });
    Ok(())
}
