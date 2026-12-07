// Thread routing of a shared runtime: finding the session of a thread or
// of a turn, reading the thread id an app-server message carries, and
// forgetting a thread's routing — a provisional registration, or the
// routing an expired turn left, only while the session still holds that
// turn's generation. Does not own the per-turn state reset
// (codex_turn_cleanup.rs). New file, split from codex.rs.

use crate::codex_turn_cleanup::clear_shared_codex_turn_session_state;
use crate::runtime::{SharedCodexSessionMap, SharedCodexThreadMap};
use crate::state::AppState;
use serde_json::Value;

/// Forgets a shared Codex thread mapping that was registered provisionally.
///
/// CALLERS BEWARE: this calls `clear_shared_codex_turn_session_state`, which drops
/// any prompt parked on an in-flight thread setup. The `thread_id` guard below does
/// NOT protect you from that — `thread/started` can bind the thread while the setup
/// is still pending, so a session can be `{setup in flight}` AND `{thread bound}` at
/// once.
///
/// The one existing caller is safe by POSITION: it runs on the `StartTurnAfterSetup`
/// hand-off failure path, i.e. after `complete_shared_codex_thread_setup` has already
/// taken the setup out of the slot. A second caller on any other path must take the
/// setup out itself first, or it will eat a user's prompt and leave the setup's
/// waiter to disown the session's own live thread.
pub(super) fn forget_shared_codex_thread(
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    session_id: &str,
    thread_id: &str,
) {
    {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        if let Some(session_state) = sessions.get_mut(session_id) {
            if session_state.thread_id.as_deref() == Some(thread_id) {
                clear_shared_codex_turn_session_state(session_state);
                session_state.thread_id = None;
            }
        }
    }

    let mut thread_sessions = thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned");
    if matches!(
        thread_sessions.get(thread_id),
        Some(mapped_session_id) if mapped_session_id == session_id
    ) {
        thread_sessions.remove(thread_id);
    }
}

/// Finds shared Codex session ID.
pub(crate) fn find_shared_codex_session_id(
    state: &AppState,
    thread_sessions: &SharedCodexThreadMap,
    thread_id: &str,
) -> Option<String> {
    if let Some(session_id) = thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .get(thread_id)
        .cloned()
    {
        return Some(session_id);
    }

    let session_id = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner.sessions.iter().find_map(|record| {
            (record.external_session_id.as_deref() == Some(thread_id))
                .then(|| record.session.id.clone())
        })
    }?;

    thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert(thread_id.to_owned(), session_id.clone());
    Some(session_id)
}

/// Finds shared Codex session ID by active/completed turn ID.
pub(crate) fn find_shared_codex_session_id_by_turn_id(
    sessions: &SharedCodexSessionMap,
    turn_id: &str,
) -> Option<String> {
    sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .iter()
        .find_map(|(session_id, session_state)| {
            (session_state.turn_id.as_deref() == Some(turn_id)
                || session_state.completed_turn_id.as_deref() == Some(turn_id))
            .then(|| session_id.clone())
        })
}

/// Handles Codex message thread ID.
fn codex_message_thread_id<'a>(message: &'a Value) -> Option<&'a str> {
    message
        .pointer("/params/threadId")
        .and_then(Value::as_str)
        .or_else(|| message.pointer("/params/thread/id").and_then(Value::as_str))
}

/// Handles shared Codex session thread ID.
pub(crate) fn shared_codex_session_thread_id<'a>(
    method: &str,
    message: &'a Value,
) -> Option<&'a str> {
    codex_message_thread_id(message).or_else(|| match method {
        _ if method.starts_with("codex/event/") => message
            .pointer("/params/msg/thread_id")
            .and_then(Value::as_str)
            .or_else(|| {
                message
                    .pointer("/params/conversationId")
                    .and_then(Value::as_str)
            }),
        _ => None,
    })
}

/// Clears watchdog routing only while the shared session still represents the
/// expired turn generation. Terminalization may synchronously dispatch a
/// successor on the same thread; the generation guard preserves that newer
/// attachment while still removing late routing left by the expired turn.
pub(crate) fn forget_shared_codex_thread_if_generation_matches(
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    session_id: &str,
    thread_id: &str,
    active_turn_generation: u64,
) {
    let cleared = {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        sessions.get_mut(session_id).is_some_and(|session_state| {
            if session_state.thread_id.as_deref() != Some(thread_id)
                || session_state.active_turn_generation != Some(active_turn_generation)
            {
                return false;
            }
            clear_shared_codex_turn_session_state(session_state);
            session_state.thread_id = None;
            true
        })
    };
    if !cleared {
        return;
    }
    let mut thread_sessions = thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned");
    if matches!(
        thread_sessions.get(thread_id),
        Some(mapped_session_id) if mapped_session_id == session_id
    ) {
        thread_sessions.remove(thread_id);
    }
}
