// Waiting for an app-server reply: the wait that extends while the
// server's stdout shows activity, up to a cap, with its poll slice and
// cap, and the fire-and-forget JSON-RPC command whose waiter answers the
// caller's channel. Does not own the request map or the flat-timeout
// wait (codex_rpc.rs). New file, split from codex.rs.

use crate::codex_rpc::{start_codex_json_rpc_request_with_id, wait_for_codex_json_rpc_response};
use crate::runtime::{CodexPendingRequestMap, CodexResponseError, PendingCodexJsonRpcRequest};
use crate::state::AppState;
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::io::Write;
use std::sync::mpsc;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// How often `wait_for_shared_codex_response_while_server_active` wakes up to
/// re-check the server's stdout liveness while a response is outstanding.
pub(super) const SHARED_CODEX_RESPONSE_POLL_SLICE: Duration = Duration::from_secs(15);

/// Hard cap on how long a thread-setup / turn-start wait may extend while the
/// app-server keeps showing stdout activity. A demonstrably-alive server gets
/// patience (a `thread/resume` replaying a huge rollout behind another
/// session's streaming turn can legitimately need several minutes); this cap
/// is what keeps a lost request from parking the session on "working"
/// forever. Giving up here fails only the requesting turn — the server is
/// active, so `handle_shared_codex_startup_response_error` takes its scoped
/// branch.
pub(super) const SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE: Duration = Duration::from_secs(900);

pub(crate) fn start_shared_codex_rpc_command(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    request_id: String,
    method: &str,
    params: Value,
    timeout: Duration,
    response_tx: Sender<std::result::Result<Value, CodexResponseError>>,
) -> Result<()> {
    match start_codex_json_rpc_request_with_id(writer, pending_requests, request_id, method, params)
    {
        Ok(pending) => {
            let pending_requests = pending_requests.clone();
            let method = method.to_owned();
            std::thread::spawn(move || {
                let result = wait_for_codex_json_rpc_response(
                    &pending_requests,
                    pending,
                    &method,
                    Some(timeout),
                );
                let _ = response_tx.send(result);
            });
            Ok(())
        }
        Err(error) => {
            // Preserve the typed write failure for the caller before retiring
            // this writer. A partial write/failed flush still has unknown
            // delivery, so Transport must not be interpreted as NotSent.
            let fatal = match &error {
                CodexResponseError::Transport(detail) => Some(anyhow!(detail.clone())),
                _ => None,
            };
            let _ = response_tx.send(Err(error));
            fatal.map_or(Ok(()), Err)
        }
    }
}

/// Waits for a shared-Codex JSON-RPC response with liveness-scaled patience.
///
/// A flat per-request timeout treats two very different servers identically:
/// one that wedged quietly and one that is grinding through expensive work —
/// a `thread/resume` whose rollout runs tens-to-hundreds of MB, queued behind
/// another session's streaming turn. The first deserves the fast failure; the
/// second just needs more time, and failing it is actively harmful: the
/// abandoned request's work still completes server-side, and the retry queues
/// the same expensive replay on top of the very contention that caused the
/// miss (observed live: a ~39MB resume failing at exactly 180s, twice, while
/// a ~170MB sibling thread streamed).
///
/// So instead of one `recv_timeout(limit)`, this waits in `poll_slice` steps
/// and consults the stdout activity stamp on each miss:
///
///   * Server silent for `silence_limit` and counting → give up now. This is
///     the old flat-timeout behaviour to the second, and the downstream
///     `handle_shared_codex_startup_response_error` will observe the same
///     silence and retire the wedge-shaped runtime.
///   * Server emitted stdout within `silence_limit` → keep waiting, up to
///     `max_wait_while_active`. Hitting the cap fails only this turn
///     downstream (the server is demonstrably alive), so a lost request
///     cannot park the session on "working" forever.
///   * Runtime slot no longer holds `runtime_id` → the probe returns `None`
///     and the wait degrades to the silent budget. Normally moot: every
///     teardown path fails pending requests, which lands here as an error on
///     the channel, not a timeout.
///
/// Only used for requests a busy server can legitimately answer late (thread
/// setup, `turn/start`). The initialize request keeps its flat window —
/// nothing else runs on a server that has not even said hello.
pub(crate) fn wait_for_shared_codex_response_while_server_active(
    pending_requests: &CodexPendingRequestMap,
    pending_request: PendingCodexJsonRpcRequest,
    method: &str,
    state: &AppState,
    runtime_id: &str,
    silence_limit: Duration,
    max_wait_while_active: Duration,
    poll_slice: Duration,
) -> std::result::Result<Value, CodexResponseError> {
    let started = std::time::Instant::now();
    wait_for_shared_codex_response_on_clock(
        pending_requests,
        pending_request,
        method,
        silence_limit,
        max_wait_while_active,
        poll_slice,
        || {
            (
                started.elapsed(),
                state.shared_codex_stdout_silence_if_matches(runtime_id),
            )
        },
    )
}

/// The wait above on samples supplied by the caller. One sample is taken
/// after each `poll_slice` that brought no response: the time since the wait
/// began, and how long the server's stdout has been silent (`None` when the
/// runtime is no longer registered).
pub(crate) fn wait_for_shared_codex_response_on_clock(
    pending_requests: &CodexPendingRequestMap,
    pending_request: PendingCodexJsonRpcRequest,
    method: &str,
    silence_limit: Duration,
    max_wait_while_active: Duration,
    poll_slice: Duration,
    mut sample: impl FnMut() -> (Duration, Option<Duration>),
) -> std::result::Result<Value, CodexResponseError> {
    let PendingCodexJsonRpcRequest {
        request_id,
        response_rx,
    } = pending_request;

    loop {
        match response_rx.recv_timeout(poll_slice) {
            Ok(response) => return response,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                pending_requests
                    .lock()
                    .expect("Codex pending requests mutex poisoned")
                    .remove(&request_id);
                return Err(CodexResponseError::Transport(format!(
                    "Codex app-server response channel closed while waiting for `{method}`"
                )));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        let (elapsed, stdout_silence) = sample();
        let server_recently_active = stdout_silence.is_some_and(|silence| silence < silence_limit);
        let deadline = if server_recently_active {
            max_wait_while_active
        } else {
            silence_limit
        };
        if elapsed >= deadline {
            pending_requests
                .lock()
                .expect("Codex pending requests mutex poisoned")
                .remove(&request_id);
            return Err(CodexResponseError::Timeout(format!(
                "timed out waiting for Codex app-server response to `{method}` after {}s",
                elapsed.as_secs()
            )));
        }
    }
}
