// The `turn/started` handshake after an accepted `turn/start`: its
// silence budget and watchdog configuration, the wait that extends while
// the server shows stdout activity, and the expiry that interrupts the
// turn, fails it and retires the runtime when the interrupt fails.
// New file, split from codex.rs.

use crate::codex::responses::{
    SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE, SHARED_CODEX_RESPONSE_POLL_SLICE,
};
use crate::codex::thread_routing::forget_shared_codex_thread_if_generation_matches;
use crate::runtime::{CodexRuntimeCommand, SharedCodexSessionMap, SharedCodexThreadMap};
use crate::session_runtime::{RuntimeToken, SessionRuntime};
use crate::state::AppState;
use anyhow::anyhow;
use std::sync::mpsc;
use std::time::Duration;

/// A successful `turn/start` response is not enough to begin routing events:
/// `turn/started` establishes the event-side turn identity. Bound that second
/// handshake so a lost notification cannot leave the durable session Active
/// forever after its command-channel handoff already succeeded. Like the
/// response waiter, this uses the 120-second value as a silence budget and
/// extends only while the shared app-server keeps producing stdout, up to the
/// same hard 15-minute cap. That avoids interrupting a legitimate turn queued
/// behind busy sibling work while still bounding a lost notification.
pub(crate) const SHARED_CODEX_TURN_STARTED_EVENT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
pub(crate) struct SharedCodexTurnStartedWatchdogConfig {
    pub(crate) silence_limit: Duration,
    pub(crate) max_wait_while_active: Duration,
    pub(crate) poll_slice: Duration,
}

pub(super) const SHARED_CODEX_TURN_STARTED_WATCHDOG: SharedCodexTurnStartedWatchdogConfig =
    SharedCodexTurnStartedWatchdogConfig {
        silence_limit: SHARED_CODEX_TURN_STARTED_EVENT_TIMEOUT,
        max_wait_while_active: SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE,
        poll_slice: SHARED_CODEX_RESPONSE_POLL_SLICE,
    };

impl SharedCodexTurnStartedWatchdogConfig {
    #[cfg(test)]
    pub(crate) fn fixed(timeout: Duration) -> Self {
        Self {
            silence_limit: timeout,
            max_wait_while_active: timeout,
            poll_slice: timeout,
        }
    }
}

/// Waits for the event-side `turn/started` handshake with the same
/// stdout-liveness scaling as the preceding JSON-RPC response wait.
///
/// `true` means the silence/active cap expired and the caller still owns the
/// watchdog. A cancellation signal or a dropped sender returns `false`.
pub(crate) fn wait_for_shared_codex_turn_started_or_timeout(
    cancel_rx: &mpsc::Receiver<()>,
    config: SharedCodexTurnStartedWatchdogConfig,
    mut stdout_silence: impl FnMut() -> Option<Duration>,
) -> bool {
    let started = std::time::Instant::now();
    loop {
        let elapsed = started.elapsed();
        let server_recently_active =
            stdout_silence().is_some_and(|silence| silence < config.silence_limit);
        let deadline = if server_recently_active {
            config.max_wait_while_active
        } else {
            config.silence_limit
        };
        if elapsed >= deadline {
            return true;
        }
        let wait_for = config.poll_slice.min(deadline - elapsed);
        match cancel_rx.recv_timeout(wait_for) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Expires only the exact turn/start request that armed this watchdog. A
/// `turn/started` event, Stop/detach, or a newer request clears/replaces the
/// marker first and turns the watchdog into a no-op.
pub(crate) fn handle_shared_codex_turn_started_watchdog_expiry(
    state: &AppState,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    runtime_id: &str,
    session_id: &str,
    request_id: &str,
    watchdog_timeout: Duration,
) -> bool {
    let (thread_id, turn_id, active_turn_generation) = {
        let sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        let Some(session_state) = sessions.get(session_id) else {
            return false;
        };
        if session_state.pending_turn_start_request_id.as_deref() != Some(request_id)
            || session_state.turn_started
        {
            return false;
        }
        (
            session_state.thread_id.clone(),
            session_state.turn_id.clone(),
            session_state.active_turn_generation,
        )
    };
    let Some(thread_id) = thread_id else {
        return false;
    };
    let Some(active_turn_generation) = active_turn_generation else {
        return false;
    };

    let detail = format!(
        "Codex app-server accepted turn/start but did not emit turn/started within {}s",
        watchdog_timeout.as_secs_f64()
    );
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    let owner_generation = match state.claim_turn_terminalization_if_runtime_matches(
        session_id,
        &runtime_token,
        active_turn_generation,
    ) {
        Ok(Some(owner_generation)) => owner_generation,
        Ok(None) => return false,
        Err(error) => {
            eprintln!(
                "runtime state warning> failed to claim missing turn/started cleanup for session `{session_id}`: {error:#}"
            );
            return false;
        }
    };
    let watchdog_still_owns_request = {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        sessions.get_mut(session_id).is_some_and(|session_state| {
            if session_state.pending_turn_start_request_id.as_deref() != Some(request_id)
                || session_state.turn_started
                || session_state.thread_id.as_deref() != Some(thread_id.as_str())
                || session_state.turn_id.as_deref() != turn_id.as_deref()
                || session_state.active_turn_generation != Some(active_turn_generation)
            {
                return false;
            }
            session_state.pending_turn_start_request_id = None;
            session_state.turn_started_watchdog_cancel_tx = None;
            session_state.turn_started_before_response = false;
            true
        })
    };
    if !watchdog_still_owns_request {
        state.release_turn_terminalization_if_owned(session_id, &runtime_token, owner_generation);
        return false;
    }

    let shared_runtime = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        match &inner.sessions[index].runtime {
            SessionRuntime::Codex(handle) if handle.runtime_id == runtime_id => handle
                .shared_session
                .as_ref()
                .map(|session| session.runtime.clone()),
            _ => None,
        }
    };
    let interrupt_result = match (shared_runtime, turn_id) {
        (Some(shared_runtime), Some(turn_id)) => {
            let (response_tx, response_rx) = mpsc::channel();
            shared_runtime
                .input_tx
                .send(CodexRuntimeCommand::InterruptTurn {
                    response_tx,
                    thread_id: thread_id.clone(),
                    turn_id,
                })
                .map_err(|error| anyhow!("failed to queue Codex turn interrupt: {error}"))
                .and_then(
                    |()| match response_rx.recv_timeout(Duration::from_secs(10)) {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(detail)) => Err(anyhow!(detail)),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            Err(anyhow!("timed out waiting for Codex turn interrupt"))
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            Err(anyhow!("Codex turn interrupt did not return a result"))
                        }
                    },
                )
        }
        (None, _) => Err(anyhow!("shared Codex runtime handle is unavailable")),
        (_, None) => Err(anyhow!("accepted shared Codex turn has no turn id")),
    };
    let terminal_detail = match interrupt_result {
        Err(interrupt_error) => {
            let retirement_detail = format!(
                "{detail}; interrupt failed, retiring the shared runtime: {interrupt_error:#}"
            );
            if let Err(retirement_error) =
                state.handle_shared_codex_runtime_exit(runtime_id, Some(&retirement_detail))
            {
                eprintln!(
                    "runtime state warning> failed to retire shared Codex runtime after missing turn/started for session `{session_id}`: {retirement_error:#}"
                );
            }
            retirement_detail
        }
        Ok(()) => detail,
    };
    let terminalized = match state.fail_turn_and_clear_runtime_if_owned(
        session_id,
        &runtime_token,
        active_turn_generation,
        owner_generation,
        &terminal_detail,
    ) {
        Ok(true) => true,
        Ok(false) => false,
        Err(err) => {
            eprintln!(
                "runtime state warning> failed to expire missing turn/started for session `{session_id}`: {err:#}"
            );
            false
        }
    };
    forget_shared_codex_thread_if_generation_matches(
        sessions,
        thread_sessions,
        session_id,
        &thread_id,
        active_turn_generation,
    );
    terminalized
}
