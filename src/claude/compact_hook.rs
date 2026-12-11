// The hooks of one Claude runtime: the SessionStart compact hook and the
// UserPromptSubmit role-notice hook.
//
// Owns: deciding at initialize whether this runtime registers the compact hook
// (a session Engram-enabled at that moment; the registration is a snapshot and
// is not hot-added later), the hook entry written into the initialize request,
// and the answer to Claude Code's `hook_callback` control request: a callback
// for this runtime's registered id, SessionStart and source compact is
// answered once, from a worker, with the session's Engram work context as
// `additionalContext`; a well-formed callback for neither hook gets an empty
// answer; a callback missing its callback id or input gets an error answer.
// Each registered request has one lifecycle, from its context read through the
// queue to the writer: a cancellation before the writer takes the request
// means no answer is written for it, and one that arrives while its answer is
// being written leaves the write to finish with its context counted as not
// delivered; the writer takes it exactly once; and a settled request id is not
// reopened by a duplicate while it is among the settled ids kept (the newest
// 64). Its answer is correlated with the ticket taken as the callback arrives
// (the compaction's generation and the settings identity) and bounded by a
// deadline counted from that arrival to the write. The writer acknowledges the
// delivery only after the answer was written in time (`spawn.rs`).
//
// Also owns the `UserPromptSubmit` role-notice hook: whether a runtime
// registers it at initialize (a local root session that is not hidden, as the
// callers of `spawn_claude_runtime_with_environment` decide, and whose
// approval mode is not `ReadOnlyAutoApprove`, which disables all hooks), its
// entry in the initialize request, and the answer to its callback. A callback
// for the role hook's registered id and UserPromptSubmit is matched before the
// compact one, and a request id is not answered again while it is pending or
// among the settled ids kept (the same limit). The answer carries the delivery
// `coordination/instructions.rs` prepares
// (`prepare_claude_role_hook_delivery`) and is empty when it prepares none.
// The request has its own lifecycle (`ClaudeRoleHook`): as the writer takes
// the request it tries to commit the delivery and writes an empty answer when
// the commit is refused. The methods of `ClaudeRoleHook` state when a
// committed delivery is rolled back.
//
// Does not own: preparing the context page or its generation
// (`engram/mcp_config.rs`), the routing and replay barrier of the callback
// frame (`frame_router.rs`), the compaction's refresh request
// (`frame_application.rs`), or writing the answer (`spawn.rs`).
//
// New file.
//
// Claude Code 2.1.288 sends the callback while it compacts, before the
// compact_boundary frame, and its compaction waits for the answer; the
// registered timeout is how long it waits at most before it cancels. The host
// answers within a budget well under that timeout: a slow context read ends in
// an empty answer, and the next prompt carries the context instead.

use crate::claude::frame_application::ClaudeRuntimeContext;
use crate::delegation_mcp::TermalDelegationMcpStdioConfig;
use crate::engram::host_adapter::ENGRAM_WORK_BINDING_COMMAND_TIMEOUT;
use crate::engram::mcp_config::{EngramCompactHookTicket, engram_context_fence};
use crate::runtime::ClaudeRuntimeCommand;
use crate::session::RuntimeToken;
use crate::state::AppState;
use crate::wire::ClaudeApprovalMode;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

/// How long the host takes at most to answer a compact callback: the context
/// command's own timeout and four seconds more, counted from the callback's
/// arrival to the end of the answer's write. A slow read, or an answer that
/// waits too long for the writer, ends in the empty answer, and its page waits
/// for the next prompt.
pub(crate) const CLAUDE_COMPACT_HOOK_ANSWER_BUDGET: Duration =
    Duration::from_secs(ENGRAM_WORK_BINDING_COMMAND_TIMEOUT.as_secs() + 4);

/// The hook timeout registered with Claude Code: the answer budget with room
/// to spare, so the host's own empty answer always comes before a cancel.
pub(crate) const CLAUDE_COMPACT_HOOK_REGISTERED_TIMEOUT_SECS: u64 =
    CLAUDE_COMPACT_HOOK_ANSWER_BUDGET.as_secs() + 20;

/// Settled request ids kept so a duplicate cannot reopen one.
pub(crate) const CLAUDE_COMPACT_HOOK_SETTLED_LIMIT: usize = 64;

/// Timeout registered with Claude Code for the in-memory `UserPromptSubmit`
/// session-role callback.
pub(crate) const CLAUDE_ROLE_HOOK_REGISTERED_TIMEOUT_SECS: u64 = 15;

/// The SessionStart compact hook a runtime registered at initialize.
pub(crate) struct ClaudeCompactHook {
    pub(crate) callback_id: String,
    pub(crate) requests: Mutex<ClaudeHookRequests>,
    /// How long a callback's context read may take before the empty answer:
    /// `CLAUDE_COMPACT_HOOK_ANSWER_BUDGET`, which a test may shorten.
    pub(crate) answer_budget: Duration,
}

/// The `UserPromptSubmit` session-role hook a local root Claude runtime
/// registered at initialize so model-running `NativeSlash` commands keep their
/// literal `/...` text while still receiving live role notices.
pub(crate) struct ClaudeRoleHook {
    pub(crate) callback_id: String,
    state: Mutex<ClaudeRoleHookState>,
}

#[derive(Default)]
struct ClaudeRoleHookState {
    requests: ClaudeHookRequests,
    /// Pre-write committed role-hook turn generation per `request_id`. Kept
    /// bounded alongside `requests.settled` even after `finish_write(true)` so
    /// an already-emitted `control_cancel_request` processed later on the
    /// reader thread still rolls back that exact turn generation before
    /// `result(ok)`. Always acquired strictly before `AppState::inner`.
    committed_writes: HashMap<String, u64>,
}

impl ClaudeRoleHookState {
    fn settle_and_prune(&mut self, request_id: &str) {
        self.requests.settle(request_id);
        let states = &self.requests.states;
        self.committed_writes
            .retain(|id, _| states.contains_key(id));
    }
}

/// Session-role notice state captured for one `UserPromptSubmit` hook callback,
/// committed atomically before writing the host's hook response and rolled back
/// on cancellation or write failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeRoleHookDelivery {
    pub(crate) role: Option<String>,
    pub(crate) turn_generation: u64,
    pub(crate) compaction_epoch: u64,
    pub(crate) previous_delivered_role: Option<Option<String>>,
    pub(crate) previous_compaction_refresh_pending: bool,
}

/// Which runtime hook registration owns a queued `ClaudeHookResponse`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHookRegistration {
    Unregistered,
    Compact,
    Role,
}

/// Where each registered callback request is in its single lifecycle.
#[derive(Default)]
pub(crate) struct ClaudeHookRequests {
    pub(crate) states: HashMap<String, ClaudeHookRequestState>,
    /// Settled ids, oldest first, at most `CLAUDE_COMPACT_HOOK_SETTLED_LIMIT`.
    pub(crate) settled: VecDeque<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHookRequestState {
    /// Its context is being read.
    Reading,
    /// Its answer waits in the writer's queue; `expired` once its deadline
    /// passed there.
    Queued { expired: bool },
    /// The writer is writing its answer.
    Writing,
    /// Written, cancelled, expired while written, or dropped for a replaced
    /// runtime: done.
    Settled,
}

impl ClaudeHookRequests {
    pub(crate) fn settle(&mut self, request_id: &str) {
        self.states
            .insert(request_id.to_owned(), ClaudeHookRequestState::Settled);
        self.settled.push_back(request_id.to_owned());
        while self.settled.len() > CLAUDE_COMPACT_HOOK_SETTLED_LIMIT {
            if let Some(oldest) = self.settled.pop_front() {
                self.states.remove(&oldest);
            }
        }
    }
}

/// What the host answers one hook callback with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHookAnswer {
    /// The session's Engram work context for the compaction, and the ticket
    /// (generation and settings identity) whose delivery the written answer
    /// acknowledges.
    Context {
        text: String,
        ticket: EngramCompactHookTicket,
    },
    /// The session's role notice (or first-turn unset-role baseline when `text`
    /// is `None`) delivered via `UserPromptSubmit`; committed atomically before
    /// the pipe write and rolled back on cancellation or write failure.
    RoleContext {
        text: Option<String>,
        delivery: ClaudeRoleHookDelivery,
    },
    /// No context: an empty hook output.
    Empty,
    /// A malformed callback, refused.
    Error(String),
}

/// One hook callback's answer, for the runtime's writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeHookResponse {
    pub(crate) request_id: String,
    pub(crate) answer: ClaudeHookAnswer,
    /// Which registered hook owns this request: the writer writes it only if
    /// it can still take that request.
    pub(crate) registration: ClaudeHookRegistration,
    /// When the registered compact request's answer budget ends, counted from
    /// the callback's arrival: context still queued then is written as the
    /// empty answer, and context whose write ends after it is not delivered.
    pub(crate) deadline: Option<std::time::Instant>,
}

/// What the writer settles once its write of a hook answer is over.
pub(crate) struct ClaudeHookWrite {
    pub(crate) request_id: String,
    pub(crate) registration: ClaudeHookRegistration,
    pub(crate) deadline: Option<std::time::Instant>,
    /// The context's ticket, when the answer written carries compact context.
    pub(crate) ticket: Option<EngramCompactHookTicket>,
}

impl ClaudeHookResponse {
    pub(crate) fn write_record(&self) -> ClaudeHookWrite {
        ClaudeHookWrite {
            request_id: self.request_id.clone(),
            registration: self.registration,
            deadline: self.deadline,
            ticket: match &self.answer {
                ClaudeHookAnswer::Context { ticket, .. } => Some(ticket.clone()),
                _ => None,
            },
        }
    }
}

impl ClaudeCompactHook {
    pub(crate) fn new(runtime_id: &str) -> Self {
        Self {
            callback_id: format!("termal-session-start-compact-{runtime_id}"),
            requests: Mutex::new(ClaudeHookRequests::default()),
            answer_budget: CLAUDE_COMPACT_HOOK_ANSWER_BUDGET,
        }
    }

    pub(crate) fn requests(&self) -> std::sync::MutexGuard<'_, ClaudeHookRequests> {
        self.requests
            .lock()
            .expect("Claude compact hook mutex poisoned")
    }

    /// Opens `request_id`'s lifecycle; `false` for an id already known,
    /// pending or settled.
    pub(crate) fn begin(&self, request_id: &str) -> bool {
        let mut requests = self.requests();
        if requests.states.contains_key(request_id) {
            return false;
        }
        requests
            .states
            .insert(request_id.to_owned(), ClaudeHookRequestState::Reading);
        true
    }

    /// The read is over and its answer goes to the writer; `false` when the
    /// request was cancelled meanwhile.
    pub(crate) fn queue(&self, request_id: &str) -> bool {
        let mut requests = self.requests();
        match requests.states.get_mut(request_id) {
            Some(state @ ClaudeHookRequestState::Reading) => {
                *state = ClaudeHookRequestState::Queued { expired: false };
                true
            }
            _ => false,
        }
    }

    /// The writer takes the answer to write: `Some(in_time)`, `false` when
    /// its deadline passed while it was queued; `None` when the request was
    /// cancelled after it was queued, or was already taken.
    pub(crate) fn take_for_write(&self, request_id: &str) -> Option<bool> {
        let mut requests = self.requests();
        let state = requests.states.get_mut(request_id)?;
        let ClaudeHookRequestState::Queued { expired } = *state else {
            return None;
        };
        *state = ClaudeHookRequestState::Writing;
        Some(!expired)
    }

    /// The writer's write is over; `true` when the request was neither
    /// cancelled nor expired while it was written. Its lifecycle ends.
    pub(crate) fn finish_write(&self, request_id: &str) -> bool {
        let mut requests = self.requests();
        if requests.states.get(request_id) != Some(&ClaudeHookRequestState::Writing) {
            return false;
        }
        requests.settle(request_id);
        true
    }

    /// The request's answer budget ended. Queued, its context will be
    /// written as the empty answer; being written, its write delivers
    /// nothing. A request still read is the worker's to end.
    pub(crate) fn expire(&self, request_id: &str) {
        let mut requests = self.requests();
        match requests.states.get_mut(request_id) {
            Some(ClaudeHookRequestState::Queued { expired }) => *expired = true,
            Some(ClaudeHookRequestState::Writing) => requests.settle(request_id),
            _ => {}
        }
    }

    /// Ends the request without a delivered answer: Claude Code cancelled
    /// it, or its runtime is no longer the session's. A write under way
    /// still completes, but delivers nothing.
    pub(crate) fn settle_unanswered(&self, request_id: &str) {
        let mut requests = self.requests();
        if requests
            .states
            .get(request_id)
            .is_some_and(|state| *state != ClaudeHookRequestState::Settled)
        {
            requests.settle(request_id);
        }
    }
}

impl ClaudeRoleHook {
    pub(crate) fn new(runtime_id: &str) -> Self {
        Self {
            callback_id: format!("termal-user-prompt-submit-role-{runtime_id}"),
            state: Mutex::new(ClaudeRoleHookState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ClaudeRoleHookState> {
        self.state.lock().expect("Claude role hook mutex poisoned")
    }

    pub(crate) fn begin_and_queue(&self, request_id: &str) -> bool {
        let mut guard = self.state();
        if guard.requests.states.contains_key(request_id) {
            return false;
        }
        guard.requests.states.insert(
            request_id.to_owned(),
            ClaudeHookRequestState::Queued { expired: false },
        );
        true
    }

    /// Transitions `request_id` from `Queued` to `Writing` under the role-hook
    /// lock, invoking `try_commit` (which acquires `AppState::inner` strictly
    /// after this lock) if the request is still in time. Returns `None` if the
    /// request was already cancelled/settled, or `Some(committed)` indicating
    /// whether `try_commit` recorded a pre-write role delivery for this write.
    pub(crate) fn take_for_write_with_commit(
        &self,
        request_id: &str,
        try_commit: impl FnOnce() -> Option<u64>,
    ) -> Option<bool> {
        let mut guard = self.state();
        let state = guard.requests.states.get_mut(request_id)?;
        let ClaudeHookRequestState::Queued { expired } = *state else {
            return None;
        };
        *state = ClaudeHookRequestState::Writing;
        if expired {
            return Some(false);
        }
        if let Some(turn_generation) = try_commit() {
            guard
                .committed_writes
                .insert(request_id.to_owned(), turn_generation);
            Some(true)
        } else {
            Some(false)
        }
    }

    /// Completes a role-hook write on the writer thread. On write failure
    /// (`written == false`) while still `Writing`, removes and rolls back its
    /// exact pre-write committed turn generation. On successful write
    /// (`written == true`), retains the bounded request-to-generation entry so
    /// a `control_cancel_request` Claude already emitted on stdout still rolls
    /// back that exact turn generation when processed on the reader thread.
    pub(crate) fn finish_write_with_rollback(
        &self,
        request_id: &str,
        written: bool,
        rollback: impl FnOnce(u64),
    ) {
        let mut guard = self.state();
        if guard.requests.states.get(request_id) != Some(&ClaudeHookRequestState::Writing) {
            return;
        }
        guard.settle_and_prune(request_id);
        if !written && let Some(turn_generation) = guard.committed_writes.remove(request_id) {
            rollback(turn_generation);
        }
    }

    /// Revokes `request_id` on the reader thread (`control_cancel_request`).
    /// Whether this arrives before or after `finish_write_with_rollback(true)`,
    /// removes any pre-write committed turn generation for this exact request
    /// and rolls it back immediately under the same lock before any subsequent
    /// `result` frame is processed.
    pub(crate) fn cancel_and_rollback(&self, request_id: &str, rollback: impl FnOnce(u64)) {
        let mut guard = self.state();
        if guard
            .requests
            .states
            .get(request_id)
            .is_some_and(|state| *state != ClaudeHookRequestState::Settled)
        {
            guard.settle_and_prune(request_id);
        }
        if let Some(turn_generation) = guard.committed_writes.remove(request_id) {
            rollback(turn_generation);
        }
    }

    pub(crate) fn settle_unanswered(&self, request_id: &str) {
        let mut guard = self.state();
        guard.committed_writes.remove(request_id);
        if guard
            .requests
            .states
            .get(request_id)
            .is_some_and(|state| *state != ClaudeHookRequestState::Settled)
        {
            guard.settle_and_prune(request_id);
        }
    }
}

/// The hook a runtime registers: one when its session is Engram-enabled at
/// spawn, as the Engram MCP configuration the caller resolved under its state
/// lock says. It takes no lock itself.
pub(crate) fn claude_compact_hook_for_runtime(
    engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
    runtime_id: &str,
) -> Option<ClaudeCompactHook> {
    engram_mcp.map(|_| ClaudeCompactHook::new(runtime_id))
}

/// The `UserPromptSubmit` role-notice hook a local root Claude runtime
/// registers at initialize. Skipped for non-root sessions and for
/// `ReadOnlyAutoApprove` runtimes (which set `disableAllHooks: true`). Takes
/// no lock itself.
pub(crate) fn claude_role_hook_for_runtime(
    is_local_root: bool,
    approval_mode: ClaudeApprovalMode,
    runtime_id: &str,
) -> Option<ClaudeRoleHook> {
    (is_local_root && approval_mode != ClaudeApprovalMode::ReadOnlyAutoApprove)
        .then(|| ClaudeRoleHook::new(runtime_id))
}

/// The `hooks` object of the initialize request, combining optional
/// `SessionStart(compact)` and `UserPromptSubmit` callbacks.
pub(crate) fn claude_initialize_hooks_with_role(
    compact_hook: Option<&ClaudeCompactHook>,
    role_hook: Option<&ClaudeRoleHook>,
) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(hook) = compact_hook {
        map.insert(
            "SessionStart".to_owned(),
            json!([{
                "matcher": "compact",
                "hookCallbackIds": [hook.callback_id],
                "timeout": CLAUDE_COMPACT_HOOK_REGISTERED_TIMEOUT_SECS,
            }]),
        );
    }
    if let Some(hook) = role_hook {
        map.insert(
            "UserPromptSubmit".to_owned(),
            json!([{
                "hookCallbackIds": [hook.callback_id],
                "timeout": CLAUDE_ROLE_HOOK_REGISTERED_TIMEOUT_SECS,
            }]),
        );
    }
    Value::Object(map)
}

/// The control response for `response`, as the writer writes it.
pub(crate) fn claude_hook_response_message(response: &ClaudeHookResponse) -> Value {
    match &response.answer {
        ClaudeHookAnswer::Context { text, .. } => json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": response.request_id,
                "response": {
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": engram_context_fence(text),
                    }
                }
            }
        }),
        ClaudeHookAnswer::RoleContext {
            text: Some(text), ..
        } => json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": response.request_id,
                "response": {
                    "hookSpecificOutput": {
                        "hookEventName": "UserPromptSubmit",
                        "additionalContext": text,
                    }
                }
            }
        }),
        ClaudeHookAnswer::RoleContext { text: None, .. } | ClaudeHookAnswer::Empty => json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": response.request_id,
                "response": {}
            }
        }),
        ClaudeHookAnswer::Error(error) => json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": response.request_id,
                "error": error,
            }
        }),
    }
}

/// Whether `message` is a `hook_callback` control request.
pub(crate) fn claude_message_is_hook_callback(message: &Value) -> bool {
    message.get("type").and_then(Value::as_str) == Some("control_request")
        && message.pointer("/request/subtype").and_then(Value::as_str) == Some("hook_callback")
}

/// Sends a hook answer to the runtime's writer; `false` when the writer is
/// gone, which leaves Claude Code waiting until its own timeout and is logged.
fn send_claude_hook_response(
    input_tx: &Sender<ClaudeRuntimeCommand>,
    session_id: &str,
    response: ClaudeHookResponse,
) -> bool {
    let sent = input_tx
        .send(ClaudeRuntimeCommand::HookResponse(response))
        .is_ok();
    if !sent {
        eprintln!(
            "runtime state warning> Claude session `{session_id}` hook answer could not reach \
             its writer"
        );
    }
    sent
}

/// Answers a `hook_callback` control request of this runtime. The context
/// read runs on a worker; this returns at once, so the reader keeps reading
/// (permission requests included) while the answer is prepared. A
/// registered compact callback always records its compaction's request for a
/// fresh context, whatever an earlier compaction left; the caller records that
/// this compaction asked, so its boundary does not ask again.
pub(crate) fn answer_claude_hook_callback(
    context: &ClaudeRuntimeContext,
    input_tx: &Sender<ClaudeRuntimeCommand>,
    message: &Value,
) -> ClaudeHookCallbackApplied {
    let Some(request_id) = message.get("request_id").and_then(Value::as_str) else {
        eprintln!(
            "runtime state warning> Claude session `{}` sent a hook callback with no request \
             id; it cannot be answered",
            context.session_id
        );
        return ClaudeHookCallbackApplied::NoCompaction;
    };
    let respond = |answer| {
        send_claude_hook_response(
            input_tx,
            &context.session_id,
            ClaudeHookResponse {
                request_id: request_id.to_owned(),
                answer,
                registration: ClaudeHookRegistration::Unregistered,
                deadline: None,
            },
        );
    };
    let request = message.get("request");
    let callback_id = request
        .and_then(|request| request.get("callback_id"))
        .and_then(Value::as_str);
    let input = request.and_then(|request| request.get("input"));
    let (Some(callback_id), Some(input)) = (callback_id, input.filter(|input| input.is_object()))
    else {
        respond(ClaudeHookAnswer::Error(
            "TermAl could not read this hook callback: it names no callback id or input".to_owned(),
        ));
        return ClaudeHookCallbackApplied::NoCompaction;
    };
    if let Some(role_hook) = context.role_hook.as_ref().filter(|hook| {
        hook.callback_id == callback_id
            && input.get("hook_event_name").and_then(Value::as_str) == Some("UserPromptSubmit")
    }) {
        if !role_hook.begin_and_queue(request_id) {
            return ClaudeHookCallbackApplied::NoCompaction;
        }
        let answer = match context
            .state
            .prepare_claude_role_hook_delivery(&context.session_id, &context.token)
        {
            Some((text, delivery)) => ClaudeHookAnswer::RoleContext { text, delivery },
            None => ClaudeHookAnswer::Empty,
        };
        let sent = send_claude_hook_response(
            input_tx,
            &context.session_id,
            ClaudeHookResponse {
                request_id: request_id.to_owned(),
                answer,
                registration: ClaudeHookRegistration::Role,
                deadline: None,
            },
        );
        if !sent {
            role_hook.settle_unanswered(request_id);
        }
        return ClaudeHookCallbackApplied::NoCompaction;
    }
    let compact = context.compact_hook.as_ref().filter(|hook| {
        hook.callback_id == callback_id
            && input.get("hook_event_name").and_then(Value::as_str) == Some("SessionStart")
            && input.get("source").and_then(Value::as_str) == Some("compact")
    });
    let Some(hook) = compact.cloned() else {
        respond(ClaudeHookAnswer::Empty);
        return ClaudeHookCallbackApplied::NoCompaction;
    };
    if !hook.begin(request_id) {
        // A duplicate of a request already seen: its one answer stands, and
        // it asks nothing more of this compaction.
        return ClaudeHookCallbackApplied::NoCompaction;
    }
    // The answer budget runs from the callback's arrival, to the write.
    let deadline = std::time::Instant::now() + hook.answer_budget;
    // What the answer is correlated with, taken as the callback arrives,
    // with the compaction's refresh request recorded first.
    let ticket = context
        .state
        .begin_engram_compact_hook_read(&context.session_id);
    let state = context.state.clone();
    let session_id = context.session_id.clone();
    let token = context.token.clone();
    let input_tx = input_tx.clone();
    let request_id = request_id.to_owned();
    std::thread::spawn(move || {
        let answer = match ticket {
            Some(ticket) => read_claude_compact_hook_answer(
                state.clone(),
                &session_id,
                &token,
                ticket,
                deadline,
            ),
            None => ClaudeHookAnswer::Empty,
        };
        if !state.claude_runtime_is_current(&session_id, &token) {
            hook.settle_unanswered(&request_id);
            return;
        }
        if !hook.queue(&request_id) {
            // Cancelled by Claude Code meanwhile: the request was abandoned.
            return;
        }
        let sent = send_claude_hook_response(
            &input_tx,
            &session_id,
            ClaudeHookResponse {
                request_id: request_id.clone(),
                answer,
                registration: ClaudeHookRegistration::Compact,
                deadline: Some(deadline),
            },
        );
        if !sent {
            // No writer will take it: the lifecycle still ends.
            hook.settle_unanswered(&request_id);
            return;
        }
        // The budget's end, wherever the answer is then: still queued, its
        // context goes out empty; still being written, it delivers nothing.
        drop(state);
        std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
        hook.expire(&request_id);
    });
    ClaudeHookCallbackApplied::Compaction
}

/// Reads the compaction's context for `ticket` on its own thread and waits
/// for it until `deadline`; the empty answer when it fails or is late. A late
/// read still finishes, and its page waits for the next prompt.
fn read_claude_compact_hook_answer(
    state: AppState,
    session_id: &str,
    token: &RuntimeToken,
    ticket: EngramCompactHookTicket,
    deadline: std::time::Instant,
) -> ClaudeHookAnswer {
    let (prepared_tx, prepared_rx) = mpsc::channel();
    {
        let session_id = session_id.to_owned();
        let token = token.clone();
        let ticket = ticket.clone();
        std::thread::spawn(move || {
            let _ = prepared_tx.send(state.prepare_engram_compact_hook_context_off_lock(
                &session_id,
                &token,
                &ticket,
            ));
        });
    }
    match prepared_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        Ok(Some(text)) => ClaudeHookAnswer::Context { text, ticket },
        Ok(None) => ClaudeHookAnswer::Empty,
        Err(_) => {
            eprintln!(
                "engram> session={session_id} compact hook context was not ready in time; the \
                 next prompt carries it"
            );
            ClaudeHookAnswer::Empty
        }
    }
}

/// What answering a hook callback meant for the compaction under way.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHookCallbackApplied {
    /// The callback of this runtime's compact hook: the compaction asked for
    /// a fresh context.
    Compaction,
    /// Any other callback, or a duplicate.
    NoCompaction,
}

/// Claude Code abandoned a hook callback request: no answer is written for
/// it, even one already queued, and its context counts as not delivered.
pub(crate) fn cancel_claude_hook_callback(context: &ClaudeRuntimeContext, request_id: &str) {
    if let Some(hook) = context.compact_hook.as_ref() {
        hook.settle_unanswered(request_id);
    }
    if let Some(hook) = context.role_hook.as_ref() {
        hook.cancel_and_rollback(request_id, |turn_generation| {
            context.state.rollback_session_role_notice_for_claude_retry(
                &context.session_id,
                &context.token,
                turn_generation,
            );
        });
    }
}

/// The writer's step for a hook answer: whether to write it, and what. A
/// registered request is written only if the writer can still take it; its
/// context is written only before the request's deadline and while that page
/// is still the session's current one for this runtime and settings, and an
/// empty answer replaces it otherwise.
pub(crate) fn claude_hook_response_to_write(
    context: &ClaudeRuntimeContext,
    mut response: ClaudeHookResponse,
) -> Option<ClaudeHookResponse> {
    if response.registration == ClaudeHookRegistration::Role {
        let hook = context.role_hook.as_ref()?;
        let keep_answer = match &response.answer {
            ClaudeHookAnswer::RoleContext { delivery, .. } => {
                hook.take_for_write_with_commit(&response.request_id, || {
                    context
                        .state
                        .try_acknowledge_claude_role_hook_before_write(
                            &context.session_id,
                            &context.token,
                            delivery,
                        )
                        .then_some(delivery.turn_generation)
                })?
            }
            ClaudeHookAnswer::Empty | ClaudeHookAnswer::Error(_) => {
                hook.take_for_write_with_commit(&response.request_id, || None)?;
                true
            }
            ClaudeHookAnswer::Context { .. } => {
                hook.take_for_write_with_commit(&response.request_id, || None)?;
                false
            }
        };
        if !keep_answer {
            response.answer = ClaudeHookAnswer::Empty;
        }
        return Some(response);
    }
    let in_time = match response.registration {
        ClaudeHookRegistration::Unregistered => true,
        ClaudeHookRegistration::Compact => context
            .compact_hook
            .as_ref()
            .and_then(|hook| hook.take_for_write(&response.request_id))?,
        ClaudeHookRegistration::Role => unreachable!("handled above"),
    };
    match &response.answer {
        ClaudeHookAnswer::Context { ticket, .. } => {
            let in_time = in_time
                && response
                    .deadline
                    .is_some_and(|deadline| std::time::Instant::now() < deadline);
            if !in_time
                || !context.state.engram_compact_hook_context_is_current(
                    &context.session_id,
                    &context.token,
                    ticket,
                )
            {
                response.answer = ClaudeHookAnswer::Empty;
            }
        }
        ClaudeHookAnswer::RoleContext { .. } => {
            response.answer = ClaudeHookAnswer::Empty;
        }
        ClaudeHookAnswer::Empty | ClaudeHookAnswer::Error(_) => {}
    }
    Some(response)
}

/// The writer's step once its write of a hook answer is over, `written` or
/// failed. A registered request's lifecycle ends here. Compact-hook context
/// counts as delivered only when it was written, its write ended before the
/// deadline, and Claude Code did not cancel it nor did it expire while it was
/// written; otherwise the page stays for the next prompt. Role-hook context
/// committed before the write is rolled back here when the write itself failed
/// (cancellation during write is already rolled back immediately on the reader
/// thread in `cancel_claude_hook_callback`).
pub(crate) fn finish_claude_hook_write(
    context: &ClaudeRuntimeContext,
    write: ClaudeHookWrite,
    written: bool,
) {
    if write.registration == ClaudeHookRegistration::Role {
        if let Some(hook) = context.role_hook.as_ref() {
            hook.finish_write_with_rollback(&write.request_id, written, |turn_generation| {
                context.state.rollback_session_role_notice_for_claude_retry(
                    &context.session_id,
                    &context.token,
                    turn_generation,
                );
            });
        }
        return;
    }
    let unrevoked = match write.registration {
        ClaudeHookRegistration::Unregistered => true,
        ClaudeHookRegistration::Compact => context
            .compact_hook
            .as_ref()
            .is_some_and(|hook| hook.finish_write(&write.request_id)),
        ClaudeHookRegistration::Role => unreachable!("handled above"),
    };
    let in_time = write
        .deadline
        .is_some_and(|deadline| std::time::Instant::now() < deadline);
    if let Some(ticket) = write.ticket.filter(|_| written && unrevoked && in_time) {
        context.state.acknowledge_engram_compact_hook_delivery(
            &context.session_id,
            &context.token,
            &ticket,
        );
    }
}
