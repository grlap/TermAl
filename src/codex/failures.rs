// What a reply error does: a JSON-RPC error fails the turn; a timeout
// fails only the turn while the server's stdout was active within the
// request's budget and retires the runtime otherwise; a transport error
// retires the runtime. With the two helpers that fail a turn without
// retiring the runtime. New file, split from codex.rs.

use crate::codex_rpc::shared_codex_runtime_command_error_detail;
use crate::runtime::CodexResponseError;
use crate::session_runtime::RuntimeToken;
use crate::state::AppState;
use anyhow::{Result, anyhow};
use std::time::Duration;

/// `response_timeout` is the silence budget the timed-out request waited under
/// (`SHARED_CODEX_THREAD_SETUP_TIMEOUT` / `SHARED_CODEX_TURN_START_TIMEOUT` —
/// the liveness-scaled waiter may have stayed longer, but only while the
/// server kept talking); the `Timeout` arm compares it against the server's
/// stdout silence to pick between failing one turn and retiring the runtime.
pub(crate) fn handle_shared_codex_startup_response_error(
    state: &AppState,
    runtime_id: &str,
    session_id: &str,
    active_turn_generation: u64,
    response_timeout: Duration,
    err: CodexResponseError,
) {
    match err {
        CodexResponseError::JsonRpc(detail) => {
            if let Err(err) = fail_shared_codex_turn_after_start_error(
                state,
                session_id,
                runtime_id,
                active_turn_generation,
                &detail,
            ) {
                eprintln!(
                    "runtime state warning> failed to mark shared Codex turn error for session `{session_id}`: {err:#}"
                );
            }
        }
        CodexResponseError::Timeout(detail) => {
            // A response timeout on its own does not prove the server is gone.
            // Dead servers are detected independently of these per-request
            // timeouts — the stdout reader's EOF path and the `wait()` thread
            // fail all pending requests and retire the runtime the moment the
            // process actually dies — so a timeout only ever fires against a
            // process that is still running. Two very different states look
            // identical from the unanswered request alone:
            //
            //   * BUSY: the server is grinding through expensive work (e.g.
            //     resuming a thread whose rollout is tens or hundreds of MB
            //     while another session's turn streams). Tearing down here
            //     kills every sibling session's in-flight turn AND forces the
            //     replacement server to re-parse the same rollouts from
            //     scratch — which is precisely the condition that produced
            //     the timeout, so the teardown seeds its own repeat.
            //   * WEDGED: the event loop is stuck. Keeping the runtime would
            //     route every later Codex session into the same dead process,
            //     and nothing else would ever retire it (the stdin watchdog
            //     only covers blocked WRITES).
            //
            // The stdout reader's activity stamp separates them: a server
            // that emitted ANYTHING during this request's wait window is
            // alive and merely slow — fail only this turn and leave the
            // runtime (and every other session's turn) alone. A server that
            // was silent for the entire window is wedge-shaped — keep the
            // old teardown so it cannot poison later sessions. When the
            // runtime slot no longer holds this runtime the probe returns
            // `None` and the teardown path is a token-guarded no-op cascade,
            // matching the pre-probe behaviour.
            //
            // A late response from a server left alive is harmless: the
            // pending entry was removed on timeout and unknown-id responses
            // are dropped (`codex_events.rs`).
            let server_spoke_during_wait = state
                .shared_codex_stdout_silence_if_matches(runtime_id)
                .is_some_and(|silence| silence < response_timeout);
            if server_spoke_during_wait {
                fail_shared_codex_turn_without_runtime_exit(
                    state,
                    session_id,
                    runtime_id,
                    active_turn_generation,
                    &format!(
                        "{detail}; the shared app-server is still emitting events for \
                         other sessions, so only this turn was abandoned — send the \
                         prompt again to retry"
                    ),
                    "shared Codex response timeout on a busy app-server",
                );
            } else if let Err(err) = state.handle_shared_codex_runtime_exit(
                runtime_id,
                Some(&shared_codex_runtime_command_error_detail(&anyhow!(detail))),
            ) {
                eprintln!(
                    "runtime state warning> failed to tear down shared Codex runtime for session `{session_id}`: {err:#}"
                );
            }
        }
        CodexResponseError::Transport(detail) => {
            if let Err(err) = state.handle_shared_codex_runtime_exit(
                runtime_id,
                Some(&shared_codex_runtime_command_error_detail(&anyhow!(detail))),
            ) {
                eprintln!(
                    "runtime state warning> failed to tear down shared Codex runtime for session `{session_id}`: {err:#}"
                );
            }
        }
    }
}

pub(crate) fn fail_shared_codex_turn_without_runtime_exit(
    state: &AppState,
    session_id: &str,
    runtime_id: &str,
    active_turn_generation: u64,
    detail: &str,
    context: &str,
) {
    if let Err(err) = fail_shared_codex_turn_after_start_error(
        state,
        session_id,
        runtime_id,
        active_turn_generation,
        detail,
    ) {
        eprintln!(
            "runtime state warning> failed to mark shared Codex turn error for session `{}` after {}: {err:#}",
            session_id, context,
        );
    }
}

pub(super) fn fail_shared_codex_turn_after_start_error(
    state: &AppState,
    session_id: &str,
    runtime_id: &str,
    active_turn_generation: u64,
    detail: &str,
) -> Result<()> {
    let _terminalized = state.fail_turn_if_runtime_matches_or_missing(
        session_id,
        &RuntimeToken::Codex(runtime_id.to_owned()),
        active_turn_generation,
        detail,
    )?;
    Ok(())
}
