// The in-flight thread-setup slot of a shared session: whether a request
// is still the current setup, releasing it with the prompt parked on it,
// the guard that releases a claimed slot unless its request reached the
// wire, completing it by binding the thread and taking the parked
// prompt, and applying a setup reply error only while the setup is
// current. New file, split from codex.rs.

use crate::codex::failures::handle_shared_codex_startup_response_error;
use crate::codex::turn_cleanup::clear_shared_codex_turn_session_state;
use crate::prompt_delivery::PromptDeliveryOutcome;
use crate::runtime::{
    CodexPromptCommand, CodexResponseError, SharedCodexSessionMap, SharedCodexThreadMap,
};
use crate::session_runtime::RuntimeToken;
use crate::state::AppState;
use std::time::Duration;

/// Reports whether `request_id` is still this session's current thread setup.
///
/// Peeks WITHOUT clearing. The in-flight marker must survive until the thread is
/// actually bound: a session observed as neither `{setup in flight}` nor
/// `{thread bound}` is free to start a new setup, which is exactly how one prompt
/// used to make the app-server mint several threads.
pub(crate) fn shared_codex_thread_setup_is_current(
    sessions: &SharedCodexSessionMap,
    session_id: &str,
    request_id: &str,
) -> bool {
    let sessions = sessions
        .lock()
        .expect("shared Codex session mutex poisoned");
    sessions.get(session_id).is_some_and(|session_state| {
        session_state
            .pending_thread_setup
            .as_ref()
            .is_some_and(|setup| setup.request_id == request_id)
    })
}

/// Outcome of releasing an in-flight Codex thread setup.
///
/// `#[must_use]`: discarding this silently assumes the setup was still ours. A
/// caller that then fails "the session's turn" can be failing a turn that now
/// belongs to somebody else.
#[must_use]
pub(crate) enum CodexThreadSetupAbort {
    /// The setup was ours: it is released and any prompt parked on it is dropped.
    Released { active_turn_generation: u64 },
    /// The slot has already moved on to a different setup. Nothing was touched.
    NotCurrent,
}

/// Releases an in-flight thread setup and drops the prompt parked on it.
///
/// For setups that can never complete: the request never went out, the
/// app-server errored or timed out, or the response carried no thread id.
/// Clearing the marker and dropping the parked prompt in the SAME critical
/// section keeps the state machine honest — a later prompt must find
/// `{no thread, no setup}` and be free to start a fresh setup, and must never
/// inherit a command belonging to a dead one.
pub(crate) fn abort_shared_codex_thread_setup(
    sessions: &SharedCodexSessionMap,
    session_id: &str,
    request_id: &str,
) -> CodexThreadSetupAbort {
    let mut sessions = sessions
        .lock()
        .expect("shared Codex session mutex poisoned");
    let Some(session_state) = sessions.get_mut(session_id) else {
        return CodexThreadSetupAbort::NotCurrent;
    };
    let is_current = session_state
        .pending_thread_setup
        .as_ref()
        .is_some_and(|setup| setup.request_id == request_id);
    if !is_current {
        return CodexThreadSetupAbort::NotCurrent;
    }
    // Drops the parked prompt with the setup — they are one value precisely so a
    // later setup cannot inherit a command belonging to a dead one.
    let setup = session_state
        .pending_thread_setup
        .take()
        .expect("setup presence checked above");
    CodexThreadSetupAbort::Released {
        active_turn_generation: setup.command.active_turn_generation,
    }
}

/// Releases a claimed thread-setup slot unless the request reached the wire.
///
/// Guards the window in `handle_shared_codex_prompt_command` between claiming the
/// slot and the setup request actually going out. Every early return in that window
/// — including a `?` nobody has written yet — must release the slot, or the session
/// wedges in `{setup in flight}` and parks every later prompt behind a setup that
/// can never fire.
///
/// This exists because "release the slot in each failure arm" is a rule a human has
/// to keep, and we did not keep it: of the two hand-written aborts it replaces, the
/// one on the MCP-config path was exercised by no test at all — deleting it left the
/// suite green. A `Drop` cannot be forgotten by the next `?`, and it is exercised by
/// every test that fails a setup before the write.
///
/// Deliberately NOT used for post-write failures. Once the request is on the wire the
/// waiter owns the slot, and releasing it from here would abort a live setup — which
/// is why the disarm is explicit rather than implied by reaching the end of the
/// function.
pub(crate) struct PendingCodexThreadSetupGuard<'a> {
    pub(crate) armed: bool,
    pub(crate) request_id: &'a str,
    pub(crate) session_id: &'a str,
    pub(crate) sessions: &'a SharedCodexSessionMap,
    /// The state and runtime whose receipted prompt a release settles.
    unsent_prompt_owner: Option<(&'a AppState, &'a str)>,
}

impl<'a> PendingCodexThreadSetupGuard<'a> {
    pub(crate) fn new(
        sessions: &'a SharedCodexSessionMap,
        session_id: &'a str,
        request_id: &'a str,
    ) -> Self {
        Self {
            armed: true,
            request_id,
            session_id,
            sessions,
            unsent_prompt_owner: None,
        }
    }

    /// A release also settles the parked prompt's receipt on `runtime_id`'s
    /// session as rejected: the setup request never reached Codex, so
    /// neither did the prompt waiting for it (prompt_delivery.rs).
    pub(super) fn rejecting_unsent_prompt(
        mut self,
        state: &'a AppState,
        runtime_id: &'a str,
    ) -> Self {
        self.unsent_prompt_owner = Some((state, runtime_id));
        self
    }

    /// The request is in flight; the waiter owns the slot from here.
    pub(crate) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingCodexThreadSetupGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The caller is returning `Err` either way; the slot just must not stay
        // claimed. `NotCurrent` is fine and expected — a detach can have taken the
        // whole session out from under us while we were failing.
        let released =
            abort_shared_codex_thread_setup(self.sessions, self.session_id, self.request_id);
        let (
            CodexThreadSetupAbort::Released {
                active_turn_generation,
            },
            Some((state, runtime_id)),
        ) = (released, self.unsent_prompt_owner)
        else {
            return;
        };
        // Settled before the caller's error retires the runtime, whose exit
        // would otherwise leave the receipt unknown and drop its retry entry.
        if state.session_matches_runtime_token(
            self.session_id,
            &RuntimeToken::Codex(runtime_id.to_owned()),
        ) {
            state.note_prompt_delivery_outcome(
                self.session_id,
                Some(active_turn_generation),
                PromptDeliveryOutcome::Rejected(
                    "the Codex thread setup failed before its request was sent; the prompt was not sent"
                        .to_owned(),
                ),
            );
        }
    }
}

/// Outcome of completing an in-flight Codex thread setup.
pub(super) enum CodexThreadSetupCompletion {
    /// Thread bound. Carries the prompt parked on the setup — the newest one
    /// handed to it, not necessarily the one that opened it.
    ///
    /// Not an `Option`: a setup always owns its prompt, so there is no "fall back
    /// to the command that opened the setup" case. That fallback would answer the
    /// *older* prompt, silently — the exact failure this change exists to prevent.
    Completed(CodexPromptCommand),
    /// The session was detached, stopped, or rebound while the response was in
    /// flight. The thread belongs to nobody; the caller must disown it.
    Superseded,
}

/// Binds `thread_id` to the session, takes the parked prompt, and clears the
/// in-flight marker — in ONE critical section.
///
/// Ordering here is the whole point. The marker is cleared *last*, after the
/// thread is bound, so the session steps straight from `{setup in flight}` to
/// `{thread bound}` with no observable gap: previously the marker was cleared
/// first and `thread_id` set only after a persist round-trip, and a prompt
/// landing in that window saw neither and started a second thread.
///
/// The setup — and with it the parked prompt — is taken *before*
/// `clear_shared_codex_turn_session_state` runs, so this does not depend on that
/// routine's field-by-field behaviour. It has no exhaustiveness guard, and it does
/// clear `pending_thread_setup`; taking the prompt first means a reordering there
/// cannot make the waiter answer the *older* prompt.
pub(super) fn complete_shared_codex_thread_setup(
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    session_id: &str,
    request_id: &str,
    thread_id: &str,
) -> CodexThreadSetupCompletion {
    let (previous_thread_id, parked_command) = {
        let mut sessions = sessions
            .lock()
            .expect("shared Codex session mutex poisoned");
        let Some(session_state) = sessions.get_mut(session_id) else {
            return CodexThreadSetupCompletion::Superseded;
        };
        let is_current = session_state
            .pending_thread_setup
            .as_ref()
            .is_some_and(|setup| setup.request_id == request_id);
        if !is_current {
            return CodexThreadSetupCompletion::Superseded;
        }
        // Take the setup (and with it the parked prompt) BEFORE the per-turn reset:
        // `clear_shared_codex_turn_session_state` also clears the setup, and it has
        // no exhaustiveness guard, so relying on its field-by-field behaviour is a
        // trap. Clearing the setup here is also what closes the in-flight window —
        // it happens only now, after `thread_id` is bound below, so the session
        // steps straight from `{setup in flight}` to `{thread bound}` with no gap
        // for another prompt to start a second thread in.
        let setup = session_state
            .pending_thread_setup
            .take()
            .expect("setup presence checked above");
        clear_shared_codex_turn_session_state(session_state);
        let previous_thread_id = session_state.thread_id.replace(thread_id.to_owned());
        (previous_thread_id, setup.command)
    };

    let mut thread_sessions = thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned");
    if let Some(previous_thread_id) = previous_thread_id {
        if previous_thread_id != thread_id {
            thread_sessions.remove(&previous_thread_id);
        }
    }
    thread_sessions.insert(thread_id.to_owned(), session_id.to_owned());

    CodexThreadSetupCompletion::Completed(parked_command)
}

/// Applies thread-setup failures only for the currently pending setup
/// request, so stale waiters from a stopped/restarted session cannot retire
/// a newer turn on the same shared Codex app-server.
pub(crate) fn handle_shared_codex_thread_setup_response_error_if_current(
    sessions: &SharedCodexSessionMap,
    state: &AppState,
    runtime_id: &str,
    session_id: &str,
    request_id: &str,
    response_timeout: Duration,
    err: CodexResponseError,
) {
    // Release the setup and drop the prompt parked on it in one step: the setup
    // this prompt was waiting for has failed, so a later prompt must be free to
    // start a fresh one and must not inherit this dead command.
    let active_turn_generation =
        match abort_shared_codex_thread_setup(sessions, session_id, request_id) {
            CodexThreadSetupAbort::Released {
                active_turn_generation,
            } => active_turn_generation,
            CodexThreadSetupAbort::NotCurrent => return,
        };
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    if !state.session_matches_runtime_token(session_id, &runtime_token) {
        return;
    }
    // The prompt was parked on this setup and is dropped with it: turn/start
    // was never written, so a receipted prompt's delivery records a rejection
    // before the turn ends (prompt_delivery.rs).
    state.note_prompt_delivery_outcome(
        session_id,
        Some(active_turn_generation),
        PromptDeliveryOutcome::Rejected(
            "the Codex thread setup failed before the prompt was sent".to_owned(),
        ),
    );
    handle_shared_codex_startup_response_error(
        state,
        runtime_id,
        session_id,
        active_turn_generation,
        response_timeout,
        err,
    );
}
