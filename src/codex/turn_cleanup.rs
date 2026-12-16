// Codex turn cleanup, stdout log capping, and stale-session error
// detection.
//
// Two categories of cleanup work, both sharing a common "after a
// turn finishes" theme:
//
// - **Per-turn scratch reset**: `clear_codex_turn_state` and
//   `clear_shared_codex_turn_recorder_state` wipe the streaming
//   text caches, subagent-result buffer, current-agent-message-id,
//   and assistant-output-started flag so the next turn starts
//   fresh.
// - **Deferred completed-turn bookkeeping**: Codex sometimes pushes
//   trailing events *after* it signals turn completion (token
//   counts, late notices). We can't drop the per-turn state
//   immediately or those late events would go astray. Instead,
//   `schedule_shared_codex_completed_turn_cleanup` records the turn
//   with a deadline; `spawn_shared_codex_completed_turn_cleanup_worker`
//   runs a dedicated thread that polls and
//   `run_due_shared_codex_completed_turn_cleanups` drains turns
//   whose deadline has passed. `clear_shared_codex_turn_session_state`
//   and `clear_shared_codex_completed_turn_state_fields` are the
//   actual clear routines invoked from the drain.
//
// Unrelated but co-located helpers:
//
// - `read_capped_child_stdout_line` + `truncate_child_stdout_log_line`
//   — read bytes from the Codex child's stdout with a hard cap so a
//   runaway line from Codex can't blow up memory. Log-only truncation
//   preserves start + end context.
// - `shared_codex_bad_json_streak_failure_detail` — formats the
//   error shown when Codex produces too many consecutive
//   non-parseable JSON lines (indicative of a protocol mismatch or
//   a crash-in-progress).
// - `shared_codex_app_server_error_is_stale_session` — pattern-
//   matches "session `X` not found" errors from the runtime so the
//   event dispatcher can silently drop them when a session has been
//   torn down mid-flight.

use crate::codex::launcher_output::CodexLaunchCalls;
use crate::codex::terminal_effects::SharedCodexTerminalIdentity;
use crate::cold_transcript::OwnedColdWindowPin;
use crate::runtime::{
    CodexTurnState, SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES, SessionRecorderState,
    SharedCodexCompletedTurnCleanup, SharedCodexSessionMap, SharedCodexSessionState,
    SharedCodexSessions, reset_recorder_state_fields,
};
use std::io::{self, BufRead};
use std::sync::{Arc, mpsc};

/// Resets the per-turn scratch state so nothing leaks into the next
/// turn: current agent-message id, streamed text/item-id caches,
/// buffered subagent results, the assistant-output-started flag, and
/// the visible-assistant-message anchor.
pub(crate) fn clear_codex_turn_state(turn_state: &mut CodexTurnState) {
    // An original launcher completion can follow turn cleanup or a successor start.
    turn_state
        .launcher_output
        .retain(|_, output| output.is_launch_only());
    turn_state.remote_compaction_progressed = false;
    turn_state.current_agent_message_id = None;
    turn_state.streamed_agent_message_text_by_item_id.clear();
    turn_state.streamed_agent_message_item_ids.clear();
    turn_state.pending_subagent_results.clear();
    turn_state.assistant_output_started = false;
    turn_state.first_visible_assistant_message_id = None;
}

/// Clears shared Codex recorder state that should not leak across turns.
pub(crate) fn clear_shared_codex_turn_recorder_state(recorder_state: &mut SessionRecorderState) {
    reset_recorder_state_fields(recorder_state);
}

/// Spawns a background thread that waits on delayed cleanup notices
/// and clears completed-turn state once their due time passes. Holds
/// only a weak reference to the session map so the worker exits cleanly
/// when the runtime is torn down.
pub(crate) fn spawn_shared_codex_completed_turn_cleanup_worker(
    sessions: &SharedCodexSessionMap,
    cleanup_rx: mpsc::Receiver<SharedCodexCompletedTurnCleanup>,
) {
    let weak_sessions = Arc::downgrade(sessions);
    std::thread::Builder::new()
        .name("termal-codex-cleanup".to_owned())
        .spawn(move || {
            let mut pending = Vec::<SharedCodexCompletedTurnCleanup>::new();
            loop {
                if !run_due_shared_codex_completed_turn_cleanups(&weak_sessions, &mut pending) {
                    break;
                }

                let next_timeout = pending
                    .iter()
                    .map(|cleanup| cleanup.due_at)
                    .min()
                    .map(|due_at| due_at.saturating_duration_since(std::time::Instant::now()));

                let next_cleanup = match next_timeout {
                    Some(timeout) => match cleanup_rx.recv_timeout(timeout) {
                        Ok(cleanup) => Some(cleanup),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    },
                    None => match cleanup_rx.recv() {
                        Ok(cleanup) => Some(cleanup),
                        Err(_) => break,
                    },
                };

                if let Some(cleanup) = next_cleanup {
                    pending.push(cleanup);
                }
            }
        })
        .expect("failed to spawn shared Codex cleanup worker");
}

/// Processes every pending cleanup whose due time has passed, clearing
/// the associated session's completed-turn fields unless a new turn has
/// started in the meantime. Returns `false` when the session map has
/// been dropped so the worker loop can exit.
pub(crate) fn run_due_shared_codex_completed_turn_cleanups(
    weak_sessions: &std::sync::Weak<SharedCodexSessions>,
    pending: &mut Vec<SharedCodexCompletedTurnCleanup>,
) -> bool {
    let now = std::time::Instant::now();
    if !pending.iter().any(|cleanup| cleanup.due_at <= now) {
        return true;
    }

    let Some(sessions) = weak_sessions.upgrade() else {
        return false;
    };
    let mut sessions = sessions
        .lock()
        .expect("shared Codex session mutex poisoned");
    let mut expired_pins = Vec::new();
    let mut index = 0usize;
    while index < pending.len() {
        if pending[index].due_at > now {
            index += 1;
            continue;
        }

        let mut cleanup = pending.swap_remove(index);
        if let Some(pin) = cleanup.window_pin.take() {
            expired_pins.push(pin);
        }
        if let Some((state, executions)) = cleanup.launcher_outputs {
            if let Some(shared) = sessions.get_mut(&cleanup.owner.session_id) {
                shared.turn_state.launcher_output.retain(|_, output| {
                    if let Some((execution, card, _)) = output.launch_execution()
                        && executions.iter().any(|id| id == execution)
                    {
                        if let Err(error) =
                            state.expire_launcher_card(&cleanup.owner.session_id, card)
                        {
                            eprintln!("runtime state warning> expired launcher card: {error:#}");
                        }
                        return false;
                    }
                    true
                });
            }
            for execution in executions {
                state.finish_late_launcher_output(&cleanup.owner.session_id, &execution);
            }
            continue;
        }
        let Some(session_state) = sessions.get_mut(&cleanup.owner.session_id) else {
            continue;
        };
        if !cleanup.owner.matches_attachment(session_state)
            || session_state.turn_id.is_some()
            || session_state.completed_turn_id.as_deref() != Some(&cleanup.completed_turn_id)
        {
            continue;
        }
        clear_shared_codex_completed_turn_state_fields(
            &mut session_state.completed_turn_id,
            &mut session_state.turn_state,
            &mut session_state.recorder,
        );
    }
    drop(sessions);
    drop(expired_pins);
    true
}

/// Reads one newline-delimited line from a child stdout reader with a
/// byte cap. Lines over the cap are drained to the next newline and
/// reported via stderr rather than torn down, because legitimate
/// payloads (e.g. large `aggregatedOutput` from long command runs) can
/// exceed the cap but should not crash the runtime.
pub(crate) fn read_capped_child_stdout_line(
    reader: &mut impl BufRead,
    line_buf: &mut Vec<u8>,
    max_bytes: usize,
    stream_label: &str,
) -> io::Result<usize> {
    line_buf.clear();
    let mut total_read = 0usize;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total_read);
        }

        let newline_index = available.iter().position(|byte| *byte == b'\n');
        let consume_len = newline_index.map_or(available.len(), |index| index + 1);
        if total_read + consume_len > max_bytes {
            // The line exceeds the safety cap.  Drain the remainder so the
            // reader stays aligned with the next newline-delimited message,
            // but discard the content instead of tearing down the runtime.
            // Legitimate large messages (e.g. aggregatedOutput from long
            // command executions) can exceed the cap.
            reader.consume(consume_len);
            total_read += consume_len;
            if newline_index.is_none() {
                loop {
                    let buf = reader.fill_buf()?;
                    if buf.is_empty() {
                        break;
                    }
                    let nl = buf.iter().position(|b| *b == b'\n');
                    let n = nl.map_or(buf.len(), |i| i + 1);
                    reader.consume(n);
                    total_read += n;
                    if nl.is_some() {
                        break;
                    }
                }
            }
            eprintln!(
                "[termal] skipping oversized {stream_label} line \
                 ({total_read} bytes, cap {max_bytes} bytes)"
            );
            line_buf.clear();
            return Ok(total_read);
        }

        line_buf.extend_from_slice(&available[..consume_len]);
        reader.consume(consume_len);
        total_read += consume_len;

        if newline_index.is_some() {
            return Ok(total_read);
        }
    }
}

/// Truncates a child-stdout line to `max_chars` characters, appending
/// an ellipsis if the limit was hit. Used when echoing stdout to the
/// TermAl log so oversized lines do not flood the console.
pub(crate) fn truncate_child_stdout_log_line(line: &str, max_chars: usize) -> String {
    let mut truncated = String::new();
    for (index, ch) in line.chars().enumerate() {
        if index == max_chars {
            truncated.push_str("...");
            return truncated;
        }
        truncated.push(ch);
    }
    truncated
}

/// Returns a user-facing failure detail when the child has emitted
/// enough consecutive non-JSON stdout lines to trip the streak limit.
/// Returns `None` below the threshold so a single bad line does not
/// fail the runtime. The raw line is deliberately omitted since it is
/// already logged per-line to stderr.
pub(crate) fn shared_codex_bad_json_streak_failure_detail(
    consecutive_bad_json_lines: usize,
    _line: &str,
) -> Option<String> {
    if consecutive_bad_json_lines < SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES {
        return None;
    }

    // Use a generic message for the user-facing failure detail.  Raw child
    // stdout content is already logged to stderr per-line as it arrives and
    // should not leak into persisted session state or SSE updates.
    Some(format!(
        "shared Codex app-server produced {consecutive_bad_json_lines} consecutive non-JSON stdout lines"
    ))
}

/// Clears the completed-turn id, per-turn scratch state, and recorder
/// state together — used both by the cleanup worker and before a new
/// turn starts.
fn clear_shared_codex_completed_turn_state_fields(
    completed_turn_id: &mut Option<String>,
    turn_state: &mut CodexTurnState,
    recorder_state: &mut SessionRecorderState,
) {
    *completed_turn_id = None;
    clear_codex_turn_state(turn_state);
    clear_shared_codex_turn_recorder_state(recorder_state);
}

/// Clears every shared-session per-turn field (pending thread setup, turn-start
/// request id, active turn id, turn-started flag, plus completed-turn state) so
/// the next turn starts from a clean slate.
///
/// Note what "pending thread setup" now costs: it is a whole
/// `PendingCodexThreadSetup`, which owns a USER'S PROMPT, not merely a request id.
/// Calling this while a setup is in flight silently discards that prompt.
///
/// All three production callers are safe, but not for the same reason, and the third
/// is the one to watch:
///
/// * `complete_shared_codex_thread_setup` (`codex/setup_slot.rs`) — takes the setup out
///   of the slot before calling this. Nothing is left to discard.
/// * `handle_shared_codex_start_turn` (`codex/start_turn.rs`) — returns early, before
///   reaching this, if a setup is in flight. That early bail is load-bearing and it is NOT the
///   same claim as "the writer thread is serialized". An earlier revision asserted
///   exactly that — prompt handling and turn start both run on the writer thread, so a
///   setup supposedly could not be live — and it was FALSE: the `StartTurnAfterSetup`
///   hand-off is enqueued by a WAITER thread, and the waiter clears the setup slot
///   before it sends, so a detach plus a fresh prompt can slip into that gap and re-arm
///   the session with a new setup. The hand-off then arrives to find one in flight.
///   Serializing the writer says nothing about what a waiter puts on the queue.
/// * `forget_shared_codex_thread` (`codex/thread_routing.rs`) — safe by POSITION, not by
///   its guard. Its `thread_id` check does NOT imply "no setup in flight": `thread/started`
///   can bind the thread while the setup is still pending, so `{setup in flight}` and
///   `{thread bound}` genuinely overlap. It is safe only because its one caller runs
///   on the `StartTurnAfterSetup` hand-off failure path, i.e. after
///   `complete_shared_codex_thread_setup` has already taken the setup.
///
/// That last one is why "a new caller must justify itself" is not boilerplate. A
/// caller reaching `forget_shared_codex_thread` on any other path would eat the
/// parked prompt AND leave the in-flight setup's waiter to see `Superseded` and
/// suppress the session's own LIVE thread — the exact failure this whole change
/// exists to eliminate. If you cannot justify it, take the setup out first.
pub(crate) fn clear_shared_codex_turn_session_state(session_state: &mut SharedCodexSessionState) {
    session_state.pending_thread_setup = None;
    session_state.pending_turn_start_request_id = None;
    if let Some(cancel_tx) = session_state.turn_started_watchdog_cancel_tx.take() {
        let _ = cancel_tx.send(());
    }
    session_state.turn_started_before_response = false;
    session_state.turn_id_provisional = false;
    session_state.deferred_terminals.clear();
    session_state.launch_calls = CodexLaunchCalls::default();
    session_state.terminal_identity_unresolved = false;
    session_state.active_turn_generation = None;
    session_state.turn_id = None;
    session_state.turn_started = false;
    session_state.turn_started_at = None;
    clear_shared_codex_completed_turn_state_fields(
        &mut session_state.completed_turn_id,
        &mut session_state.turn_state,
        &mut session_state.recorder,
    );
}

/// Queues a completed-turn cleanup entry so the background worker can
/// clear the turn state after a short grace period.
pub(crate) fn schedule_shared_codex_completed_turn_cleanup(
    sessions: &SharedCodexSessionMap,
    owner: SharedCodexTerminalIdentity,
    completed_turn_id: &str,
    window_pin: Option<Arc<OwnedColdWindowPin>>,
) {
    sessions.schedule_completed_turn_cleanup(owner, completed_turn_id, window_pin);
}

/// Returns `true` when an error chain contains a `session ... not
/// found` message — signalling that the session has already been torn
/// down so the dispatch failure is benign and should not surface as a
/// runtime error.
pub(crate) fn shared_codex_app_server_error_is_stale_session(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let message = cause.to_string();
        let Some(session_id) = message
            .strip_prefix("session `")
            .and_then(|message| message.strip_suffix("` not found"))
        else {
            return false;
        };

        !session_id.is_empty() && !session_id.contains('`')
    })
}
