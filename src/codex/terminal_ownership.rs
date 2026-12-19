// Terminal notifications and turn/start replies travel on independent channels.
// A candidate cannot establish the identity that authorizes its own effects.

use crate::codex::events::{
    handle_shared_codex_app_server_notification, shared_codex_event_turn_id,
};
use crate::codex::terminal_effects::{SharedCodexTerminalEffect, SharedCodexTerminalIdentity};
use crate::prompt_queue::{QueuePauseCause, QueuePauseReason};
use crate::prompt_queue::{clear_provider_capacity_retry, is_typed_provider_capacity};
use crate::runtime::{SharedCodexSessionState, SharedCodexThreadMap};
use crate::session::RuntimeToken;
use crate::state::AppState;
use crate::turn::recorders::BorrowedSessionRecorder;
use crate::turns::{codex_error_will_retry, is_retryable_connectivity_error};
use crate::wire::SessionStatus;
use anyhow::Result;
use serde_json::Value;
pub(crate) const CODEX_DEFERRED_TERMINAL_LIMIT: usize = 4;
pub(crate) const CODEX_DEFERRED_TERMINAL_BYTES: usize = 64 * 1024;
const CODEX_RETIRED_TURN_LIMIT: usize = 32;

pub(crate) struct DeferredCodexTerminal {
    pub(crate) runtime: RuntimeToken,
    pub(crate) thread_id: Option<String>,
    pub(crate) request_id: String,
    pub(crate) generation: Option<u64>,
    pub(crate) turn_id: String,
    pub(crate) message: Value,
    pub(crate) bytes: usize,
}

pub(crate) fn shared_codex_error_is_retryable(payload: &Value) -> bool {
    let error = payload.get("error").unwrap_or(payload);
    is_retryable_connectivity_error(payload)
        || (is_typed_provider_capacity(error) && codex_error_will_retry(payload))
}

fn codex_terminal_notification(method: &str, message: &Value) -> bool {
    method == "turn/completed"
        || (method == "error"
            && !shared_codex_error_is_retryable(message.get("params").unwrap_or(message)))
}

pub(crate) fn codex_turn_is_retired(shared: &SharedCodexSessionState, turn_id: &str) -> bool {
    shared
        .retired_turn_ids
        .iter()
        .any(|(thread, id)| Some(thread.as_str()) == shared.thread_id.as_deref() && id == turn_id)
}

fn retire_codex_terminal_identity(shared: &mut SharedCodexSessionState, turn_id: &str) {
    let Some(thread_id) = shared.thread_id.clone() else {
        return;
    };
    if !codex_turn_is_retired(shared, turn_id) {
        shared
            .retired_turn_ids
            .push_back((thread_id, turn_id.to_owned()));
        if shared.retired_turn_ids.len() > CODEX_RETIRED_TURN_LIMIT {
            shared.retired_turn_ids.pop_front();
        }
    }
}

pub(crate) fn hold_unresolved_codex_terminal(
    state: &AppState,
    session_id: &str,
    runtime: &RuntimeToken,
    shared: &mut SharedCodexSessionState,
) -> Result<()> {
    shared.deferred_terminals.clear();
    shared.terminal_identity_unresolved = true;
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let Some(index) = inner.find_session_index(session_id) else {
        return Ok(());
    };
    let record = &mut inner.sessions[index];
    if record.runtime.matches_runtime_token(runtime)
        && shared.active_turn_generation == Some(record.active_turn_generation)
        && !record.runtime_stop_in_progress
    {
        clear_provider_capacity_retry(record);
        record.codex_terminal_identity_unresolved = true;
        record.pause_auto_dispatch(QueuePauseReason::now(QueuePauseCause::TerminalUnresolved));
        // The provider request remains unresolved; this is not a terminal
        // failure or an operator pause, and its accepted receipt stays accepted.
        record.session.status = SessionStatus::Active;
        record.session.preview =
            "Paused: Codex terminal identity unresolved; Stop before resuming".to_owned();
        inner.stamp_session_at_index(index);
        state.commit_locked(&mut inner)?;
    }
    Ok(())
}

/// Called under the shared-session lock, before generic event-id adoption.
pub(crate) fn codex_terminal_is_owned_or_deferred(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime: &RuntimeToken,
    shared: &mut SharedCodexSessionState,
) -> Result<bool> {
    if !codex_terminal_notification(method, message) {
        return Ok(true);
    }
    if shared.terminal_identity_unresolved {
        return Ok(false);
    }
    if !state.provider_capacity_event_is_current(session_id, shared.active_turn_generation) {
        return Ok(false);
    }
    let event_id = shared_codex_event_turn_id(message);
    if event_id.is_some_and(|id| {
        codex_turn_is_retired(shared, id)
            || state.codex_turn_id_known_earlier_generation(
                session_id,
                runtime,
                id,
                shared.active_turn_generation,
            )
    }) {
        return Ok(false);
    }
    if !shared.turn_id_provisional && shared.turn_id.is_some() {
        return Ok(event_id.is_none_or(|id| Some(id) == shared.turn_id.as_deref()));
    }
    if event_id.is_none() && shared.turn_started {
        return Ok(true); // Established fully id-less compatibility.
    }
    let Some(request_id) = shared.pending_turn_start_request_id.clone() else {
        // A real fully id-less handshake may already have reconciled a reply
        // without an id. An explicit terminal still cannot identify itself;
        // surface the unresolved attribution instead of silently stranding it.
        if shared.turn_started && shared.active_turn_generation.is_some() {
            hold_unresolved_codex_terminal(state, session_id, runtime, shared)?;
        }
        return Ok(false);
    };
    let Some(event_id) = event_id else {
        hold_unresolved_codex_terminal(state, session_id, runtime, shared)?;
        return Ok(false);
    };
    if shared
        .deferred_terminals
        .iter()
        .any(|candidate| candidate.message == *message)
    {
        return Ok(false);
    }
    let bytes = serde_json::to_vec(message)?.len();
    let conflict = shared.deferred_terminals.iter().any(|candidate| {
        candidate.turn_id == event_id
            && candidate.message.get("method") == message.get("method")
            && candidate.message != *message
    });
    if conflict
        || shared.deferred_terminals.len() >= CODEX_DEFERRED_TERMINAL_LIMIT
        || bytes
            + shared
                .deferred_terminals
                .iter()
                .map(|candidate| candidate.bytes)
                .sum::<usize>()
            > CODEX_DEFERRED_TERMINAL_BYTES
    {
        hold_unresolved_codex_terminal(state, session_id, runtime, shared)?;
        return Ok(false);
    }
    shared.deferred_terminals.push(DeferredCodexTerminal {
        runtime: runtime.clone(),
        thread_id: shared.thread_id.clone(),
        request_id,
        generation: shared.active_turn_generation,
        turn_id: event_id.to_owned(),
        message: message.clone(),
        bytes,
    });
    Ok(false)
}

/// Remove the handshake's candidates atomically before applying at most one.
/// The returned id is independent proof, never the candidate's own id.
pub(crate) fn take_proven_codex_terminal(
    shared: &mut SharedCodexSessionState,
    runtime: &RuntimeToken,
    request_id: &str,
    generation: Option<u64>,
    proven_id: Option<&str>,
) -> Option<Value> {
    let candidates = std::mem::take(&mut shared.deferred_terminals);
    if shared.terminal_identity_unresolved {
        return None;
    }
    candidates
        .into_iter()
        .find(|candidate| {
            candidate.runtime == *runtime
                && candidate.request_id == request_id
                && candidate.generation == generation
                && generation == shared.active_turn_generation
                && candidate.thread_id == shared.thread_id
                && proven_id == Some(candidate.turn_id.as_str())
                && !codex_turn_is_retired(shared, &candidate.turn_id)
        })
        .map(|candidate| candidate.message)
}

pub(crate) fn snapshot_early_close_ordinary_launcher_cards(
    state: &AppState,
    session_id: &str,
    runtime: &RuntimeToken,
    command_messages: &std::collections::HashMap<String, String>,
) -> Option<std::collections::HashMap<String, String>> {
    if command_messages.is_empty() {
        return None;
    }
    let inner = state.inner.lock().expect("state mutex poisoned");
    let cards = inner
        .find_session_index(session_id)
        .and_then(|index| inner.session_by_index(index))
        .map(|record| {
            if !record.runtime.matches_runtime_token(runtime) {
                return std::collections::HashMap::new();
            }
            let mut candidates: Vec<(usize, &String, &String)> = command_messages
                .iter()
                .filter_map(|(key, msg_id)| {
                    let at = crate::messages::cached_message_index_on_record(record, msg_id)
                        .or_else(|| {
                            record
                                .session
                                .messages
                                .iter()
                                .rposition(|message| message.id() == msg_id)
                        })?;
                    let is_eligible_launcher = matches!(
                        record.session.messages.get(at),
                        Some(crate::wire::Message::Command {
                            command,
                            status: crate::wire::CommandStatus::Running,
                            ..
                        }) if super::reused_terminal::codex_command_is_test_launcher(Some(command))
                            && !crate::test_run::is_selected_codex_launcher_command(command)
                    );
                    is_eligible_launcher.then_some((at, key, msg_id))
                })
                .collect();
            candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
            candidates.truncate(crate::engram::turn_checks::ENGRAM_TURN_CHECK_LIMIT);
            candidates
                .into_iter()
                .map(|(_, key, msg_id)| (key.clone(), msg_id.clone()))
                .collect()
        })
        .unwrap_or_default();
    (!cards.is_empty()).then_some(cards)
}

pub(crate) fn apply_owned_shared_codex_notification(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime: &RuntimeToken,
    thread_sessions: &SharedCodexThreadMap,
    shared: &mut SharedCodexSessionState,
) -> Result<Option<SharedCodexTerminalEffect>> {
    let terminal = codex_terminal_notification(method, message);
    let early_close_request = (terminal
        && shared.turn_started_before_response
        && shared_codex_event_turn_id(message).is_none())
    .then(|| shared.pending_turn_start_request_id.clone())
    .flatten();
    let early_close_runtime_generation = early_close_request
        .as_ref()
        .and_then(|_| shared.active_turn_generation)
        .map(|generation| (runtime.clone(), generation));
    let early_close_started_at = early_close_request
        .as_ref()
        .and_then(|_| shared.turn_started_at);
    let early_close_command_cards = early_close_request.as_ref().and_then(|_| {
        snapshot_early_close_ordinary_launcher_cards(
            state,
            session_id,
            runtime,
            &shared.recorder.command_messages,
        )
    });
    let identity = terminal
        .then(|| SharedCodexTerminalIdentity::capture(state, session_id, runtime, shared))
        .flatten();
    if terminal {
        let id = shared_codex_event_turn_id(message)
            .map(str::to_owned)
            .or_else(|| shared.turn_id.clone());
        if let Some(id) = id {
            retire_codex_terminal_identity(shared, &id);
        }
    }
    let launch_frame = shared.turn_started
        && shared.thread_id.as_deref().is_some_and(|thread| {
            message.pointer("/params/threadId").and_then(Value::as_str) == Some(thread)
        })
        && shared
            .turn_id
            .as_deref()
            .is_some_and(|turn| shared_codex_event_turn_id(message) == Some(turn));
    let SharedCodexSessionState {
        pending_turn_start_request_id,
        turn_started_watchdog_cancel_tx,
        turn_started_before_response,
        active_turn_generation,
        recorder,
        thread_id,
        turn_id,
        completed_turn_id,
        turn_started,
        turn_started_at,
        turn_state,
        launch_calls,
        ..
    } = shared;
    let mut recorder = BorrowedSessionRecorder::new(state, session_id, recorder);
    let mut effect = None;
    let mut completion_accepted = false;
    handle_shared_codex_app_server_notification(
        method,
        message,
        state,
        session_id,
        runtime,
        *active_turn_generation,
        shared.turn_id_provisional,
        thread_id,
        turn_id,
        completed_turn_id,
        turn_started,
        turn_started_at,
        pending_turn_start_request_id,
        turn_started_watchdog_cancel_tx,
        turn_started_before_response,
        turn_state,
        launch_calls,
        thread_sessions,
        &mut recorder,
        &mut effect,
        &mut completion_accepted,
    )?;
    if launch_frame {
        let is_completion = matches!(method, "item/completed" | "codex/event/item_completed");
        if shared.turn_id_provisional {
            if (!is_completion || completion_accepted)
                && let Some(request) = shared.pending_turn_start_request_id.as_deref()
            {
                shared
                    .launch_calls
                    .defer(request, method, message, false, false, None);
            }
        } else {
            shared.launch_calls.observe(
                state,
                session_id,
                runtime,
                shared.active_turn_generation,
                method,
                message,
                false,
            );
        }
    }
    if effect.is_some()
        && let Some(request) = early_close_request
    {
        let mut queue = shared
            .launch_calls
            .pending
            .lock()
            .expect("Codex launch queue poisoned");
        queue.closed_request = Some(request);
        queue.closed_runtime_generation = early_close_runtime_generation;
        queue.closed_at = Some(std::time::Instant::now());
        queue.closed_turn_duration_ms = early_close_started_at
            .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        queue.closed_command_cards = early_close_command_cards.unwrap_or_default();
    }
    match (identity, effect) {
        (Some(owner), Some(outcome)) => Ok(Some(SharedCodexTerminalEffect { owner, outcome })),
        (None, Some(_)) => {
            eprintln!(
                "runtime state warning> refusing Codex terminal continuation for session `{session_id}`: runtime or turn owner changed"
            );
            Ok(None)
        }
        (_, None) => Ok(None),
    }
}
