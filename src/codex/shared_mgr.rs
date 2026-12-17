// Shared Codex app-server runtime management for `AppState`.
//
// Codex is the odd one out among the agent backends. Where Claude
// (`src/claude/`) and ACP (`src/acp/`) each spawn a dedicated
// per-session subprocess, Codex runs one long-lived
// `codex app-server` process per profile in this `AppState`.
// Threads are Codex's native unit of conversation,
// and a single app-server can serve many threads concurrently, so a
// shared process is both correct and much cheaper than N per-session
// children.
//
// Lifecycle. The runtime is lazy: nothing starts until the first
// Codex session asks for it (`shared_codex_runtime_for`), at which point
// `spawn_shared_codex_runtime` (in `src/codex/spawn.rs`) forks the process
// and performs the JSON-RPC `initialize` / `initialized` handshake.
// Every later Codex session that spawns piggybacks on the same
// runtime. Because every session shares one child, if that child
// exits — crash, stdout EOF, watchdog-detected stdin timeout, or
// clean shutdown — ALL Codex sessions go down together;
// `handle_shared_codex_runtime_exit` fans the failure out and marks
// each of them via `handle_runtime_exit_if_matches` (see
// `src/turn/turn_lifecycle.rs`).
//
// Profiles. On Windows, read-only sessions and delegated workspace-write
// threads each have a separate app-server (`src/codex/shared_profile.rs`).
// Everything above holds per profile; an exit leaves other profiles alone.
//
// Mutex pattern. Each profile's slot lives in `Arc<Mutex<Option<_>>>`
// on `AppState`, intentionally separate from `AppState.inner`. The
// first-time handshake blocks for up to a few minutes, so holding the
// main state mutex during spawn would freeze every other session. The
// runtime mutex is only held long enough to clone-or-spawn the handle.
//
// Staleness guard (`_if_matches`). A fresh runtime can spin up before
// an exit handler for a prior runtime finishes racing. Every mutation
// here is gated on a `runtime_id` match so a late exit callback for an
// already-replaced runtime cannot clobber a newer one. Same pattern
// as the `RuntimeToken` guards in `src/turn/turn_lifecycle.rs`.
//
// Wire protocol. JSON-RPC 2.0 over stdio: TermAl sends requests with
// string ids, Codex replies with results keyed by the same id, and
// Codex also pushes notifications (no id) for streaming turn events.
// Transport + dispatch details live in `src/codex/rpc.rs`
// (`send_codex_json_rpc_request`, `wait_for_codex_json_rpc_response`)
// and `src/codex/events.rs` (inbound message routing). The thread
// action helper here (`resolve_codex_thread_action_context`) is the
// shared prologue for the operations in `src/codex/thread_actions.rs`.

use crate::codex::owned_server::{
    CodexServerOwnership, owned_codex_server_profile, owned_codex_server_stdout_silence,
};
use crate::codex::shared_profile::SharedCodexProfile;
use crate::codex::spawn_shared_codex_runtime;
use crate::prompt_queue::session_has_runnable_queued_prompt;
use crate::runtime::{CodexResponseError, CodexRuntimeCommand};
use crate::session::{
    CodexThreadActionContext, RuntimeToken, SessionRuntime, SharedCodexRuntime,
    normalized_codex_thread_state,
};
use crate::state::AppState;
use crate::wire::{Agent, ApiError, SessionStatus};
use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

impl AppState {
    /// Returns the shared Codex app-server runtime of `profile`, spawning it
    /// on first demand. Subsequent callers get a clone of the same handle so
    /// every Codex-backed session of that profile funnels through one child
    /// process and one JSON-RPC wire.
    ///
    /// The runtime mutex is held only long enough to clone-or-spawn the
    /// handle, not across `AppState.inner`, so a slow `initialize`
    /// handshake cannot freeze other sessions. When the backing child
    /// exits, [`Self::clear_shared_codex_runtime_if_matches`] zeros this
    /// slot so the next caller triggers a fresh spawn.
    ///
    /// Each profile has a slot of its own (`shared_profile.rs`); a
    /// session uses the one its sandbox mode needs.
    pub(crate) fn shared_codex_runtime_for(
        &self,
        profile: SharedCodexProfile,
    ) -> Result<SharedCodexRuntime> {
        let _admission = self.codex_account.admit_launch()?;
        let mut shared_runtime = self
            .shared_codex_runtime_slot(profile)
            .lock()
            .expect("shared Codex runtime mutex poisoned");
        if let Some(runtime) = shared_runtime.clone() {
            return Ok(runtime);
        }
        let runtime =
            spawn_shared_codex_runtime(self.clone(), profile, CodexServerOwnership::Shared)?;
        *shared_runtime = Some(runtime.clone());
        Ok(runtime)
    }

    /// The running app-server of `profile`, without spawning one.
    pub(crate) fn running_shared_codex_runtime(
        &self,
        profile: SharedCodexProfile,
    ) -> Option<SharedCodexRuntime> {
        self.shared_codex_runtime_slot(profile)
            .lock()
            .expect("shared Codex runtime mutex poisoned")
            .clone()
    }

    pub(crate) fn shared_codex_runtime_slot(
        &self,
        profile: SharedCodexProfile,
    ) -> &Arc<Mutex<Option<SharedCodexRuntime>>> {
        match profile {
            SharedCodexProfile::Default => &self.shared_codex_runtime,
            SharedCodexProfile::ReadOnlySandbox => &self.shared_codex_read_only_runtime,
            SharedCodexProfile::WorkspaceWriteSandbox => &self.shared_codex_workspace_write_runtime,
        }
    }

    /// The profile whose slot holds the runtime `runtime_id`, or whose
    /// delegation-owned app-server it is while that server is still owned;
    /// `None` when neither holds it (torn down or replaced).
    pub(crate) fn shared_codex_profile_holding(
        &self,
        runtime_id: &str,
    ) -> Option<SharedCodexProfile> {
        SharedCodexProfile::ALL
            .into_iter()
            .find(|profile| {
                self.shared_codex_runtime_slot(*profile)
                    .lock()
                    .expect("shared Codex runtime mutex poisoned")
                    .as_ref()
                    .is_some_and(|runtime| runtime.runtime_id == runtime_id)
            })
            .or_else(|| owned_codex_server_profile(self, runtime_id))
    }

    /// The profile a session's thread operations use, from its record.
    pub(crate) fn shared_codex_profile_of_session(&self, session_id: &str) -> SharedCodexProfile {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .map(|index| inner.sessions[index].shared_codex_profile())
            .unwrap_or(SharedCodexProfile::Default)
    }

    /// Takes the runtime with `runtime_id` out of whichever slot holds it,
    /// with the profile of that slot.
    fn take_shared_codex_runtime_if_matches(
        &self,
        runtime_id: &str,
    ) -> Option<(SharedCodexProfile, SharedCodexRuntime)> {
        SharedCodexProfile::ALL.into_iter().find_map(|profile| {
            let mut slot = self
                .shared_codex_runtime_slot(profile)
                .lock()
                .expect("shared Codex runtime mutex poisoned");
            let runtime = slot
                .as_ref()
                .filter(|runtime| runtime.runtime_id == runtime_id)?;
            self.codex_account.retain_shared_exit(runtime);
            slot.take().map(|runtime| (profile, runtime))
        })
    }

    /// Sends a JSON-RPC request to the shared Codex runtime and blocks on
    /// the response.
    ///
    /// Queues a `CodexRuntimeCommand::JsonRpcRequest` onto the runtime's
    /// writer channel so the request is serialized with all other traffic,
    /// then waits on a one-shot reply channel with a one-second grace
    /// window past `timeout` (the runtime itself enforces `timeout` for
    /// the remote call). The three error paths map to `ApiError`: a
    /// transport/queueing failures, missing results and timeouts surface
    /// as `internal`; a Codex-side JSON-RPC error comes back as
    /// `bad_request`. Production callers name the profile of the thread they
    /// act on ([`Self::perform_codex_json_rpc_request_for`]); this default-
    /// profile form is kept for tests.
    #[cfg(test)]
    pub(crate) fn perform_codex_json_rpc_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        self.perform_codex_json_rpc_request_typed(method, params, timeout)
            .map_err(|error| error.into_api_error(method))
    }

    // Archive recovery must distinguish a server rejection from a timeout;
    // the latter removes only the local waiter, not the server operation.
    #[cfg(test)]
    fn perform_codex_json_rpc_request_typed(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CodexResponseError> {
        self.perform_codex_json_rpc_request_typed_for(
            SharedCodexProfile::Default,
            method,
            params,
            timeout,
        )
    }

    /// As [`Self::perform_codex_json_rpc_request`], on the app-server of
    /// `profile`: a request about one session's thread goes to the
    /// app-server that holds that thread.
    pub(crate) fn perform_codex_json_rpc_request_for(
        &self,
        profile: SharedCodexProfile,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        self.perform_codex_json_rpc_request_typed_for(profile, method, params, timeout)
            .map_err(|error| error.into_api_error(method))
    }

    fn perform_codex_json_rpc_request_typed_for(
        &self,
        profile: SharedCodexProfile,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CodexResponseError> {
        let _admission = self
            .codex_account
            .admit_launch()
            .map_err(|error| CodexResponseError::Transport(error.to_string()))?;
        let runtime = self.shared_codex_runtime_for(profile).map_err(|err| {
            CodexResponseError::Transport(format!("failed to start shared Codex runtime: {err:#}"))
        })?;
        self.perform_codex_json_rpc_request_on_runtime(&runtime, method, params, timeout)
    }

    pub(crate) fn perform_codex_json_rpc_request_on_runtime(
        &self,
        runtime: &SharedCodexRuntime,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CodexResponseError> {
        self.perform_codex_json_rpc_request_within(
            runtime,
            method,
            params,
            timeout,
            timeout + Duration::from_secs(1),
        )
    }

    /// `reply_limit` runs from the moment the runtime writes the request.
    /// `total_limit` runs from now, so it also covers the wait for the
    /// runtime to reach the request, which includes a new server's start.
    pub(crate) fn perform_codex_json_rpc_request_within(
        &self,
        runtime: &SharedCodexRuntime,
        method: &str,
        params: Value,
        reply_limit: Duration,
        total_limit: Duration,
    ) -> Result<Value, CodexResponseError> {
        let caller_gave_up = Arc::new(AtomicBool::new(false));
        let (response_tx, response_rx) = mpsc::channel();
        runtime
            .input_tx
            .send(CodexRuntimeCommand::JsonRpcRequest {
                method: method.to_owned(),
                params,
                timeout: reply_limit,
                response_tx,
                caller_gave_up: caller_gave_up.clone(),
            })
            .map_err(|err| {
                CodexResponseError::Transport(format!(
                    "failed to queue Codex request `{method}`: {err}"
                ))
            })?;

        match response_rx.recv_timeout(total_limit) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The request may still be in the writer's queue or held
                // for a load of its thread. It must not start after this
                // failure is reported.
                caller_gave_up.store(true, Ordering::SeqCst);
                Err(CodexResponseError::Timeout(format!(
                    "timed out waiting for Codex request `{method}`"
                )))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(CodexResponseError::Transport(
                format!("Codex request `{method}` did not return a result"),
            )),
        }
    }

    /// Collects the thread id plus the record-level state that every
    /// Codex thread action (fork, archive, unarchive, compact, rollback)
    /// needs for dispatch.
    ///
    /// Pulled out as a helper because every action in
    /// `src/codex/thread_actions.rs` needs the same pre-flight bundle
    /// and the lookup is non-trivial: it walks visible sessions to find
    /// the record, rejects the call if the session isn't Codex, enforces
    /// the live-idle-thread guard (no `Active` / `Approval` status, no
    /// queued prompts), requires an `external_session_id` (Codex's
    /// `threadId`), and normalizes the thread state / approval policy /
    /// sandbox mode / reasoning effort back to concrete values for the
    /// subsequent `thread/*` JSON-RPC call.
    pub(crate) fn resolve_codex_thread_action_context(
        &self,
        session_id: &str,
    ) -> Result<CodexThreadActionContext, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let record = &inner.sessions[index];

        if record.session.agent != Agent::Codex {
            return Err(ApiError::bad_request(
                "Codex thread actions are only available for Codex sessions",
            ));
        }
        if record.runtime_stop_in_progress
            || matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
        {
            return Err(ApiError::conflict(
                "wait for the current Codex turn to finish before using thread actions",
            ));
        }
        // Settled delivery history never runs again and does not hold the thread.
        if session_has_runnable_queued_prompt(record) {
            return Err(ApiError::conflict(
                "wait for queued Codex prompts to finish before using thread actions",
            ));
        }

        let thread_id = record.external_session_id.clone().ok_or_else(|| {
            ApiError::bad_request(
                "Codex thread actions are only available after the session has started a thread",
            )
        })?;

        Ok(CodexThreadActionContext {
            active_turn_generation: record.active_turn_generation,
            approval_policy: record
                .session
                .approval_policy
                .unwrap_or(record.codex_approval_policy),
            fast_mode: record.session.codex_fast_mode,
            model: record.session.model.clone(),
            model_options: record.session.model_options.clone(),
            name: record.session.name.clone(),
            project_id: record.session.project_id.clone(),
            reasoning_effort: record
                .session
                .reasoning_effort
                .unwrap_or(record.codex_reasoning_effort),
            sandbox_mode: record
                .session
                .sandbox_mode
                .unwrap_or(record.codex_sandbox_mode),
            shared_codex_profile: record.shared_codex_profile(),
            thread_id,
            thread_state: normalized_codex_thread_state(
                record.session.agent,
                record.external_session_id.as_deref(),
                record.session.codex_thread_state,
            ),
            workdir: record.session.workdir.clone(),
        })
    }

    /// Returns how long the shared Codex app-server identified by
    /// `runtime_id` has been silent on stdout, or `None` when that runtime
    /// is neither the one in a shared slot nor a live delegation-owned
    /// server (already torn down or replaced — in which case the caller has
    /// nothing live to protect).
    ///
    /// This is the busy-vs-wedged discriminator for response timeouts: a
    /// server that emitted ANY stdout line during a request's wait window
    /// is alive and merely slow (e.g. resuming a multi-hundred-MB rollout
    /// while other sessions stream), and must not be torn down for one
    /// unanswered request. Genuinely dead servers never need this probe —
    /// the stdout reader's EOF path and the `wait()` thread already fail
    /// pending requests and retire the runtime
    /// (`src/codex/runtime_process.rs`).
    pub(crate) fn shared_codex_stdout_silence_if_matches(
        &self,
        runtime_id: &str,
    ) -> Option<Duration> {
        SharedCodexProfile::ALL
            .into_iter()
            .find_map(|profile| {
                let shared_runtime = self
                    .shared_codex_runtime_slot(profile)
                    .lock()
                    .expect("shared Codex runtime mutex poisoned");
                shared_runtime
                    .as_ref()
                    .filter(|runtime| runtime.runtime_id == runtime_id)
                    .map(|runtime| {
                        runtime
                            .stdout_activity
                            .lock()
                            .expect("shared Codex stdout activity mutex poisoned")
                            .elapsed()
                    })
            })
            .or_else(|| owned_codex_server_stdout_silence(self, runtime_id))
    }

    /// Zeros the shared runtime slot if and only if it still holds the
    /// runtime with `runtime_id`, then kills that child.
    ///
    /// The staleness guard is load-bearing: when a runtime exits, several
    /// threads (the writer, the stdout reader, the `wait()` thread, a
    /// stdin watchdog) can race to report the failure, and in the
    /// meantime another session may have already triggered
    /// [`Self::shared_codex_runtime_for`] to spawn a replacement. Clearing
    /// the slot unconditionally would clobber the fresh runtime and
    /// leave its clients orphaned. Only the handler whose runtime still
    /// matches may take the slot and terminate the child.
    pub(crate) fn clear_shared_codex_runtime_if_matches(&self, runtime_id: &str) -> Result<()> {
        let removed_runtime = self
            .take_shared_codex_runtime_if_matches(runtime_id)
            .map(|(_, runtime)| runtime);

        if let Some(runtime) = removed_runtime {
            runtime.kill().with_context(|| {
                format!("failed to terminate shared Codex runtime `{runtime_id}`")
            })?;
        }

        Ok(())
    }

    /// Cascades a shared-runtime exit onto every Codex-backed session
    /// that was using it, then drops the runtime from `AppState`.
    ///
    /// Because one Codex child hosts all Codex sessions at once, its
    /// death invalidates every session running on it. This scans
    /// `AppState.inner` for records whose `SessionRuntime::Codex(handle)`
    /// carries the matching `runtime_id`, then calls
    /// `handle_runtime_exit_if_matches` (see `src/turn/turn_lifecycle.rs`)
    /// for each — that helper is itself runtime-token guarded, so a
    /// session that has already been stopped or rebound silently no-ops.
    /// `error_message` (e.g. a watchdog timeout detail or a non-zero
    /// process exit status) is propagated to the per-session failure
    /// so the UI shows a concrete reason. Finally
    /// [`Self::clear_shared_codex_runtime_if_matches`] releases the slot
    /// so the next Codex session triggers a fresh spawn.
    pub(crate) fn handle_shared_codex_runtime_exit(
        &self,
        runtime_id: &str,
        error_message: Option<&str>,
    ) -> Result<()> {
        // EOF, wait, writer and watchdog callbacks can all report the same
        // process death. Claim the runtime id before touching any session or
        // Engram state so exactly one callback owns the cascade. The explicit
        // claim also covers focused tests and setup-failure paths whose
        // session handle exists before the runtime enters the shared slot.
        {
            let mut claims = self
                .shared_codex_exit_claims
                .lock()
                .expect("shared Codex exit claims mutex poisoned");
            if !claims.insert(runtime_id.to_owned()) {
                return Ok(());
            }
        }
        let removed_runtime = self
            .take_shared_codex_runtime_if_matches(runtime_id)
            .map(|(_, runtime)| runtime);
        let session_exits = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let session_exits = inner
                .sessions
                .iter()
                .filter_map(|record| match &record.runtime {
                    SessionRuntime::Codex(handle) if handle.runtime_id == runtime_id => Some((
                        record.session.id.clone(),
                        matches!(
                            record.session.status,
                            SessionStatus::Active | SessionStatus::Approval
                        ),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            session_exits
        };

        let token = RuntimeToken::Codex(runtime_id.to_owned());
        let mut exit_error = None;
        for (session_id, was_busy) in session_exits {
            let session_error = was_busy.then_some(error_message).flatten();
            if let Err(error) =
                self.handle_runtime_exit_if_matches(&session_id, &token, session_error)
            {
                // Complete the cascade and retire the removed shared process,
                // even if one session's local completion cannot be published.
                if exit_error.is_none() {
                    exit_error = Some(error);
                }
            }
        }
        if let Some(removed_runtime) = removed_runtime {
            removed_runtime.kill().with_context(|| {
                format!("failed to terminate shared Codex runtime `{runtime_id}`")
            })?;
        }
        if let Some(error) = exit_error {
            return Err(error);
        }
        Ok(())
    }
}
