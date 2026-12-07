// A prompt on the writer thread: deciding, in one critical section,
// whether it starts a turn on the bound thread, parks on the setup in
// flight or claims the setup slot and starts a setup; and failing only
// the turn when a prompt command ends in a JSON-RPC error or a timeout.
// Does not own the setup request (thread_setup.rs) or `turn/start`
// (start_turn.rs). New file, split from codex.rs.

use crate::codex::failures::fail_shared_codex_turn_after_start_error;
use crate::codex::start_turn::handle_shared_codex_start_turn;
use crate::codex::stdin_watchdog::SharedCodexStdinContextState;
use crate::codex::thread_setup::{
    CodexThreadSetupRequest, start_shared_codex_thread_setup_request,
};
use crate::codex::turn_started::SHARED_CODEX_TURN_STARTED_WATCHDOG;
use crate::runtime::{
    CodexPendingRequestMap, CodexPromptCommand, CodexResponseError, CodexRuntimeCommand,
    PendingCodexThreadSetup, SharedCodexSessionMap, SharedCodexThreadMap,
};
use crate::session_runtime::RuntimeToken;
use crate::state::AppState;
use anyhow::{Result, anyhow};
use std::io::Write;
use std::path::Path as FsPath;
use std::sync::mpsc::Sender;
use uuid::Uuid;

/// Handles shared Codex prompt command.
///
/// When the session already has a thread id, this sends `turn/start`
/// immediately (fire-and-forget). When the session needs a new thread, this
/// sends `thread/start` or `thread/resume` as a fire-and-forget write and
/// spawns a waiter thread that extracts the thread id from the response and
/// feeds a `StartTurnAfterSetup` command back through `input_tx`. The writer
/// thread returns immediately in both cases so other commands are never
/// blocked behind thread setup.
pub(crate) fn handle_shared_codex_prompt_command(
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
    command: CodexPromptCommand,
) -> Result<()> {
    // Decide and commit in ONE critical section. Reading the session state and
    // then acting on it under a second lock is a check-then-act race: the waiter
    // can complete in between, take the parked prompt, and start its turn — and
    // the command parked afterwards is then owned by nobody (the fast path never
    // reads the parked prompt, and the next setup overwrites it), so the user's
    // prompt vanishes with no error.
    //
    // The session must always be observably in exactly one of three states:
    // `{no thread, no setup}`, `{setup in flight}`, `{thread bound}`. Every
    // transition happens under this lock or the waiter's (see
    // `complete_shared_codex_thread_setup`).
    let request_id = Uuid::new_v4().to_string();
    let decision = {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        let session_state = sessions.entry(session_id.to_owned()).or_default();
        // Test the in-flight setup BEFORE `thread_id`. The `thread/started`
        // notification can land ahead of the `thread/start` response and set
        // `thread_id` while the setup is still pending (`codex_events.rs`), so a
        // session really can be in both states at once. Checking `thread_id`
        // first would let this prompt run immediately and the parked one run
        // again afterwards — two turns from one setup.
        match session_state.pending_thread_setup.as_mut() {
            // A setup is in flight: ALWAYS park. Never start a second one.
            //
            // Parking cannot inherit the wrong thread, because a prompt can never
            // arrive wanting a different thread while a setup is still pending:
            //
            //   * `resume_thread_id` comes from `record.external_session_id`
            //     (`turn_dispatch.rs`). While a setup is in flight and the session
            //     is attached, the only thing that writes that field is this very
            //     setup — via the `thread/started` notification or its own response
            //     — so it can only ever become THIS setup's thread.
            //   * Anything that would give the session a *different* thread identity
            //     goes through stop/detach, and `interrupt_and_detach` calls
            //     `detach()` UNCONDITIONALLY (`session_runtime.rs`) — even when the
            //     interrupt itself fails. `detach()` removes the whole shared-session
            //     entry, and with it this setup. There is nothing left to park on.
            //     (`try_detach` is the one detach that can decline: it returns `false`
            //     on `WouldBlock` instead of blocking. Not a counterexample — it runs
            //     only from natural turn-completion cleanup, where the turn has already
            //     run, so no setup can be in flight for it to strand.)
            //
            // Earlier revisions compared thread identities here and superseded on a
            // mismatch. That machinery was guarding an unreachable state, and it is
            // what produced the redundant `thread/resume` + suppression of the
            // session's own LIVE thread. Not comparing is not a shortcut; it is the
            // invariant.
            //
            // Its waiter runs whatever is parked, so the newest command still wins —
            // exactly what happened before, when superseded waiters bailed out and
            // dropped their turns — while the app-server only ever creates one thread.
            Some(setup) => {
                setup.command = command;
                CodexThreadSetupDecision::Parked
            }
            None => {
                if let Some(thread_id) = session_state.thread_id.clone() {
                    // Fast path: thread already bound and no setup pending.
                    CodexThreadSetupDecision::StartTurn(thread_id, command)
                } else {
                    // Cloned before the command is MOVED into the slot below. Cloning
                    // the whole `CodexPromptCommand` instead would copy its prompt text
                    // and its base64 image attachments and then drop the original;
                    // these are two short `String`s, an `Option<String>`, and two `Copy`
                    // enums, and only this arm pays for them.
                    let request = CodexThreadSetupRequest {
                        approval_policy: command.approval_policy,
                        cwd: command.cwd.clone(),
                        model: command.model.clone(),
                        service_tier: command.service_tier.clone(),
                        resume_thread_id: command.resume_thread_id.clone(),
                        sandbox_mode: command.sandbox_mode,
                    };
                    // Claim the slot BEFORE the request goes out, so a command
                    // arriving while we are still writing to stdin parks instead of
                    // racing us into another `thread/start`.
                    session_state.pending_thread_setup = Some(PendingCodexThreadSetup {
                        request_id: request_id.clone(),
                        command,
                    });
                    session_state.reviewer_mcp_setup_started = Some(std::time::Instant::now());
                    session_state.reviewer_mcp_failure = None;
                    session_state.reviewer_mcp_gate = None;
                    CodexThreadSetupDecision::StartSetup(request)
                }
            }
        }
    };

    let setup_request = match decision {
        // Fast path: thread already exists, go straight to turn/start.
        CodexThreadSetupDecision::StartTurn(thread_id, command) => {
            return handle_shared_codex_start_turn(
                writer,
                pending_requests,
                state,
                runtime_id,
                sessions,
                thread_sessions,
                writer_context,
                session_id,
                &thread_id,
                Some(SHARED_CODEX_TURN_STARTED_WATCHDOG),
                command,
            );
        }
        CodexThreadSetupDecision::Parked => {
            // Coalescing: the prompt already parked here never reaches Codex. That
            // matches the old behaviour (superseded waiters dropped their turns too),
            // but it is a deliberate design point now rather than an accident, so say
            // so out loud — a silent drop is what made the original "one prompt, eight
            // threads" incident so hard to see. A user-facing signal should
            // eventually replace this stderr-only diagnostic.
            //
            // Logged out here, not in the arm above: nothing writes to stderr while
            // holding the shared-session lock, which every Codex event contends on.
            eprintln!(
                "shared codex> session `{session_id}` already has a thread setup in \
                 flight; the newer prompt replaces the one parked on it"
            );
            return Ok(());
        }
        CodexThreadSetupDecision::StartSetup(request) => request,
    };

    start_shared_codex_thread_setup_request(
        writer,
        pending_requests,
        state,
        runtime_id,
        codex_home,
        sessions,
        thread_sessions,
        input_tx,
        writer_context,
        session_id,
        request_id,
        setup_request,
    )
}

/// What a prompt should do about this session's Codex thread, decided in a
/// single critical section so the session can never be caught mid-transition.
enum CodexThreadSetupDecision {
    /// `{thread bound}` — go straight to `turn/start`.
    ///
    /// Carries the prompt back out so the other arms can MOVE it into the setup
    /// instead of cloning: a `CodexPromptCommand` owns its prompt text and its
    /// base64 image attachments, and parking used to copy all of that and then
    /// drop the original.
    StartTurn(String, CodexPromptCommand),
    /// `{setup in flight}` — the prompt was parked on it; its waiter will run it.
    Parked,
    /// `{no thread, no setup}` — we claimed the setup slot and must now fire it.
    ///
    /// Carries what the setup REQUEST needs, cloned out of the command inside the one
    /// arm that actually uses it. The command itself has been moved into the slot by
    /// then, so these cannot be read back off it — and cloning them *before* the
    /// decision, as this used to, made every prompt on the `StartTurn` fast path pay
    /// for two `String`s it immediately threw away.
    StartSetup(CodexThreadSetupRequest),
}

/// Handles shared Codex prompt command results.
pub(crate) fn handle_shared_codex_prompt_command_result(
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    active_turn_generation: u64,
    result: Result<()>,
) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err) => {
            if let Some(CodexResponseError::JsonRpc(detail) | CodexResponseError::Timeout(detail)) =
                err.downcast_ref::<CodexResponseError>()
            {
                fail_shared_codex_turn_after_start_error(
                    state,
                    session_id,
                    match runtime_token {
                        RuntimeToken::Codex(runtime_id) => runtime_id,
                        _ => {
                            return Err(anyhow!(
                                "shared Codex prompt failure carried a non-Codex runtime token"
                            ));
                        }
                    },
                    active_turn_generation,
                    detail,
                )?;
                return Ok(());
            }
            Err(err)
        }
    }
}
