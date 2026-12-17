// Owns terminal shared-Codex child resource release and the off-lock barrier
// before follow-up. Does not kill shared processes, sweep historical sessions,
// or change Claude/ACP cleanup; a child's own app-server it ends only when the
// release cannot run (`owned_server.rs`). The reservation is installed with the terminal
// state; only its post-commit ticket may enqueue the external side effect.

use crate::codex::shared_profile::SharedCodexProfile;
use crate::delegations::{DetachedDelegationChildRuntime, delegation_is_terminal};
use crate::persist::{PersistFence, PersistFenceTarget, PersistFenceWaiter};
use crate::runtime::{CodexResponseError, CodexRuntimeCommand};
use crate::session::{
    SessionRuntime, SharedCodexRuntime, SharedCodexSessionHandle, record_has_archived_codex_thread,
    set_record_codex_thread_state,
};
use crate::state::{AppState, PersistRequest, SessionRecord, StateInner};
use crate::wire::{Agent, ApiError, CodexThreadState, DelegationRecord, DelegationStatus};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use shared_child::SharedChild;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

pub(crate) const CODEX_CHILD_RESULT_FENCE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct CodexTerminalArchive {
    pub(crate) thread_id: String,
    pub(crate) profile: SharedCodexProfile,
}

impl CodexTerminalArchive {
    pub(crate) fn identity(record: &SessionRecord) -> Option<(&str, SharedCodexProfile)> {
        if record.session.agent != Agent::Codex
            || record.remote_id.is_some()
            || record.session.parent_delegation_id.is_none()
        {
            return None;
        }
        let thread_id = record
            .external_session_id
            .as_deref()
            .filter(|id| !id.is_empty())?;
        Some((
            thread_id,
            record
                .codex_thread_profile
                .unwrap_or(SharedCodexProfile::Default),
        ))
    }

    pub(crate) fn of_record(record: &SessionRecord) -> Option<Self> {
        let (thread_id, profile) = Self::identity(record)?;
        Some(Self {
            thread_id: thread_id.to_owned(),
            profile,
        })
    }

    pub(crate) fn matches(&self, record: &SessionRecord) -> bool {
        Self::identity(record) == Some((self.thread_id.as_str(), self.profile))
    }
}

// A completed automatic archive is durable. Runtime handles, in-flight RPCs,
// compensation and synchronization are not: only rebuild a settled barrier.
pub(crate) fn restore_codex_terminal_archive_barrier(record: &mut SessionRecord) {
    let Some(archive) = record
        .codex_terminal_archive
        .clone()
        .filter(|archive| record_has_archived_codex_thread(record) && archive.matches(record))
    else {
        record.codex_terminal_archive = None;
        return;
    };
    let release = Arc::new(CodexDelegationRelease {
        terminal_release: true,
        terminal_thread: Some(archive),
        ..Default::default()
    });
    release.finish(CodexReleaseOutcome::Archived);
    record.codex_delegation_release = Some(release);
}

// Only a failed/canceled first follow-up owns this compensation. A generic
// terminal status read must not undo an explicit manual Unarchive action.
pub(crate) fn retain_followup_archive_compensation_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detached: &mut DetachedDelegationChildRuntime,
) {
    let terminal = inner.delegations[delegation_index].clone();
    if detached.runtime.is_none() && detached.codex_release.is_none() {
        if let Some(index) = inner.find_session_index(&terminal.child_session_id) {
            let child = &mut inner.sessions[index];
            let restored = child
                .codex_delegation_release
                .as_ref()
                .is_some_and(|release| release.needs_followup_compensation());
            if restored && child.external_session_id.is_some() {
                let release = Arc::new(CodexDelegationRelease {
                    undurable_terminal: Mutex::new(Some(terminal.clone())),
                    terminal_release: true,
                    terminal_thread: CodexTerminalArchive::of_record(child),
                    compensation_pending: std::sync::atomic::AtomicBool::new(true),
                    ..Default::default()
                });
                release.finish(CodexReleaseOutcome::NotSent(
                    "detached restored child awaits archive compensation".to_owned(),
                ));
                child.codex_delegation_release = Some(release);
                detached.codex_compensation_session = Some(terminal.child_session_id.clone());
            }
        }
    }
}

pub(crate) const CODEX_CHILD_ARCHIVE_RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CODEX_CHILD_ARCHIVE_REPLY_TIMEOUT: Duration = Duration::from_secs(31);
pub(crate) const CODEX_THREAD_RECONCILIATION_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT: Duration =
    Duration::from_secs(CODEX_THREAD_RECONCILIATION_TIMEOUT.as_secs() + 1);
pub(crate) const CODEX_CHILD_UNARCHIVE_RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CODEX_CHILD_UNARCHIVE_REPLY_TIMEOUT: Duration =
    Duration::from_secs(CODEX_CHILD_UNARCHIVE_RPC_TIMEOUT.as_secs() + 1);
// Serial fence + RPC receipt + archived/active probes + local detach/commit
// headroom. This bounds the caller's wait, not a blocked mutex or SQL commit.
pub(crate) const CODEX_CHILD_RELEASE_WAIT_TIMEOUT: Duration = Duration::from_secs(
    CODEX_CHILD_RESULT_FENCE_TIMEOUT.as_secs()
        + CODEX_CHILD_ARCHIVE_REPLY_TIMEOUT.as_secs()
        + 2 * CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT.as_secs()
        + 10,
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexReleaseOutcome {
    NotSent(String),
    Archived,
    NotArchived,
    Restored,
    // The server replied with an error, but inventory is not yet confirmed.
    Rejected(String),
    Ambiguous(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexRestoreOwner {
    Manual,
    Followup,
}

#[derive(Default)]
pub(crate) struct CodexDelegationRelease {
    pub(crate) outcome: Mutex<Option<CodexReleaseOutcome>>,
    pub(crate) resume: Mutex<()>,
    pub(crate) ready: std::sync::Condvar,
    // One owner, retained across spawn/commit failure. Never hand this slot to
    // an independent detach_async worker that can outlive the release barrier.
    pub(crate) local: Mutex<Option<SharedCodexSessionHandle>>,
    pub(crate) undurable_terminal: Mutex<Option<DelegationRecord>>,
    // Only automatic terminal release authorizes automatic unarchive.
    pub(crate) terminal_release: bool,
    pub(crate) terminal_thread: Option<CodexTerminalArchive>,
    // A detached restored thread still needs archive even when no transport
    // exists. Keep a retry owner instead of treating Restored as cleanup.
    pub(crate) compensation_pending: std::sync::atomic::AtomicBool,
    // Restored alone also describes manual Unarchive. Only a restore performed
    // by the follow-up may be undone when that attempt never starts.
    pub(crate) followup_restore_owned: std::sync::atomic::AtomicBool,
    // Retain process identity, not its writer sender (which would keep the
    // runtime channel alive). A replaced slot alone does not prove exit.
    pub(crate) archive_origin: Mutex<Option<(String, Arc<SharedChild>, SharedCodexProfile)>>,
}

impl CodexDelegationRelease {
    fn authorizes_thread(&self, record: &SessionRecord) -> bool {
        // Existing process-local barriers need no durable row. A restarted
        // host only creates the barrier from a matching saved identity above.
        self.terminal_release
            && self
                .terminal_thread
                .as_ref()
                .is_none_or(|thread| thread.matches(record))
    }

    pub(crate) fn needs_followup_compensation(&self) -> bool {
        let outcome = self.outcome.lock().expect("Codex release mutex poisoned");
        (self
            .followup_restore_owned
            .load(std::sync::atomic::Ordering::Acquire)
            && matches!(*outcome, Some(CodexReleaseOutcome::Restored)))
            || (self
                .compensation_pending
                .load(std::sync::atomic::Ordering::Acquire)
                && matches!(*outcome, Some(CodexReleaseOutcome::NotSent(_))))
    }

    pub(crate) fn record_archive_origin(
        &self,
        runtime: &SharedCodexRuntime,
        profile: SharedCodexProfile,
    ) {
        *self
            .archive_origin
            .lock()
            .expect("Codex archive origin mutex poisoned") =
            Some((runtime.runtime_id.clone(), runtime.process.clone(), profile));
    }

    pub(crate) fn archive_origin_has_exited(&self, state: &AppState) -> bool {
        let origin = self
            .archive_origin
            .lock()
            .expect("Codex archive origin mutex poisoned")
            .clone();
        let Some((runtime_id, process, profile)) = origin else {
            return false;
        };
        // A replacement in the same profile's slot: that is the app-server a
        // new inventory sample of this thread goes to.
        let replacement = state
            .running_shared_codex_runtime(profile)
            .is_some_and(|current| current.runtime_id != runtime_id);
        // Both facts precede the inventory probe. Never infer successful kill
        // from slot removal or signal delivery; errors remain ambiguous.
        replacement && matches!(process.try_wait(), Ok(Some(_)))
    }

    pub(crate) fn for_child(
        shared: SharedCodexSessionHandle,
        terminal: DelegationRecord,
        thread: Option<CodexTerminalArchive>,
    ) -> Self {
        Self {
            local: Mutex::new(Some(shared)),
            undurable_terminal: Mutex::new(Some(terminal)),
            terminal_release: true,
            terminal_thread: thread,
            ..Self::default()
        }
    }

    fn detach_on_worker(&self) {
        let mut local = self
            .local
            .lock()
            .expect("Codex release detach mutex poisoned");
        if let Some(shared) = local.as_ref() {
            shared.detach();
            *local = None;
        }
    }

    pub(crate) fn confirm_completed_outcome(&self, confirmed: CodexReleaseOutcome) {
        let mut outcome = self.outcome.lock().expect("Codex release mutex poisoned");
        // A late positive archive/restore must supersede an earlier unknown
        // outcome, but must not release a still-running archive operation.
        if outcome.is_some() {
            *outcome = Some(confirmed);
        }
    }

    pub(crate) fn finish(&self, outcome: CodexReleaseOutcome) {
        *self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
        self.ready.notify_all();
    }

    pub(crate) fn wait(&self) -> Result<CodexReleaseOutcome, ApiError> {
        let outcome = self.outcome.lock().expect("Codex release mutex poisoned");
        let (outcome, _) = self
            .ready
            .wait_timeout_while(outcome, CODEX_CHILD_RELEASE_WAIT_TIMEOUT, |value| {
                value.is_none()
            })
            .expect("Codex release mutex poisoned");
        let outcome = outcome.clone().ok_or_else(|| {
            ApiError::conflict("Codex child thread cleanup is still in progress; retry the prompt")
        })?;
        // Normally detached by the worker. A dropped ticket or failed spawn
        // retains ownership here, so retry cannot bypass local cleanup either.
        let mut local = self.local.try_lock().map_err(|_| {
            ApiError::conflict(
                "Codex child local detachment is still in progress; retry the prompt",
            )
        })?;
        if let Some(shared) = local.as_ref() {
            if !shared.try_detach() {
                return Err(ApiError::conflict(
                    "Codex child local detachment is still in progress; retry the prompt",
                ));
            }
            *local = None;
        }
        Ok(outcome)
    }

    fn confirm_durability(
        &self,
        state: &AppState,
        terminal: &DelegationRecord,
        connected: bool,
        waiter: PersistFenceWaiter,
    ) -> Result<(), ApiError> {
        if connected {
            waiter.wait().map_err(|error| {
                ApiError::internal(format!(
                    "terminal result durability was not confirmed: {error:?}"
                ))
            })?;
        } else {
            let inner = state.inner.lock().expect("state mutex poisoned");
            if !inner.delegations.iter().any(|record| record == terminal) {
                return Err(ApiError::conflict(
                    "terminal result changed before persistence",
                ));
            }
            state.persist_internal_locked(&inner).map_err(|error| {
                ApiError::internal(format!(
                    "failed persisting terminal child result: {error:#}"
                ))
            })?;
        }
        *self
            .undurable_terminal
            .lock()
            .expect("Codex release durability mutex poisoned") = None;
        Ok(())
    }

    pub(crate) fn retry_durability(&self, state: &AppState) -> Result<(), ApiError> {
        let terminal = self
            .undurable_terminal
            .lock()
            .expect("Codex release durability mutex poisoned")
            .clone();
        if let Some(terminal) = terminal {
            let terminal = {
                let inner = state.inner.lock().expect("state mutex poisoned");
                let current = inner
                    .find_delegation_index(&terminal.id)
                    .and_then(|index| inner.delegations.get(index))
                    .filter(|current| {
                        current.child_session_id == terminal.child_session_id
                            && current.review_result_submission_attempt
                                == terminal.review_result_submission_attempt
                            && (matches!(
                                current.status,
                                DelegationStatus::Completed | DelegationStatus::Failed
                            ) || (terminal.status == DelegationStatus::Canceled
                                && current.status == DelegationStatus::Canceled))
                    })
                    .ok_or_else(|| {
                        ApiError::conflict(
                            "terminal delegation attempt changed before durability retry",
                        )
                    })?;
                current.clone()
            };
            let (fence, waiter) = PersistFence::new(
                PersistFenceTarget::Delegation(Box::new(terminal.clone())),
                std::time::Instant::now() + CODEX_CHILD_RESULT_FENCE_TIMEOUT,
            );
            let connected = state
                .persist_tx
                .send(PersistRequest::Fence(Box::new(fence)))
                .is_ok();
            self.confirm_durability(state, &terminal, connected, waiter)?;
        }
        Ok(())
    }
}

pub(crate) struct CodexDelegationReleaseTicket {
    pub(crate) release: Arc<CodexDelegationRelease>,
    pub(crate) session_id: String,
    pub(crate) thread_id: String,
    pub(crate) runtime: SharedCodexRuntime,
    pub(crate) terminal: DelegationRecord,
    pub(crate) armed: bool,
}

impl Drop for CodexDelegationReleaseTicket {
    fn drop(&mut self) {
        if self.armed {
            self.release.finish(CodexReleaseOutcome::NotSent(
                "terminal result commit did not publish thread cleanup".to_owned(),
            ));
            // The barrier keeps a handle for a later retry; a server owned by
            // this child must not live on through it.
            end_owned_codex_server_of(&self.runtime);
        }
    }
}

fn end_owned_codex_server_of(runtime: &SharedCodexRuntime) {
    if let Some(owner) = &runtime.owner {
        owner.end();
    }
}

impl CodexDelegationReleaseTicket {
    pub(crate) fn start(mut self, state: &AppState) {
        self.armed = false;
        // commit_locked normally only queues persistence. Ask the existing
        // writer to acknowledge this exact terminal result after SQL COMMIT.
        // Never wait here: completion may own the shared stdout/session lock.
        let (fence, waiter) = PersistFence::new(
            PersistFenceTarget::Delegation(Box::new(self.terminal.clone())),
            std::time::Instant::now() + CODEX_CHILD_RESULT_FENCE_TIMEOUT,
        );
        let connected = state
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok();
        let release = self.release.clone();
        let state = state.clone();
        let session_id = self.session_id.clone();
        let thread_id = self.thread_id.clone();
        let runtime = self.runtime.clone();
        let terminal = self.terminal.clone();
        let spawned = std::thread::Builder::new()
            .name("termal-child-thread-release".to_owned())
            .spawn(move || {
                // turn/completed may still own runtime.sessions on the reader.
                // Finish local detach off-reader before archive or follow-up.
                release.detach_on_worker();
                let mut sent = false;
                let mut rejected = false;
                let mut confirmed_not_archived = false;
                let outcome = (|| -> Result<(), ApiError> {
                    release.confirm_durability(&state, &terminal, connected, waiter)?;
                    let Some(profile) = state.shared_codex_profile_holding(&runtime.runtime_id)
                    else {
                        return Err(ApiError::conflict(
                            "Codex runtime changed before child thread archive",
                        ));
                    };
                    release.record_archive_origin(&runtime, profile);
                    let (response_tx, response_rx) = mpsc::channel();
                    runtime
                        .input_tx
                        .send(CodexRuntimeCommand::JsonRpcRequest {
                            method: "thread/archive".to_owned(),
                            params: json!({"threadId":thread_id}),
                            timeout: CODEX_CHILD_ARCHIVE_RPC_TIMEOUT,
                            response_tx,
                            caller_gave_up: Default::default(),
                        })
                        .map_err(|error| {
                            ApiError::internal(format!(
                                "failed to queue child thread archive: {error}"
                            ))
                        })?;
                    sent = true; // Enqueued: loss of a reply is now ambiguous.
                    release
                        .compensation_pending
                        .store(false, std::sync::atomic::Ordering::Release);
                    let reply = response_rx
                        .recv_timeout(CODEX_CHILD_ARCHIVE_REPLY_TIMEOUT)
                        .map_err(|error| match error {
                            mpsc::RecvTimeoutError::Timeout => {
                                CodexResponseError::Timeout(error.to_string())
                            }
                            mpsc::RecvTimeoutError::Disconnected => {
                                CodexResponseError::Transport(error.to_string())
                            }
                        })
                        .and_then(|reply| reply);
                    if state.shared_codex_profile_holding(&runtime.runtime_id) != Some(profile) {
                        return Err(ApiError::conflict(
                            "Codex runtime changed during child thread archive",
                        ));
                    }
                    if let Err(error) = reply {
                        rejected = matches!(error, CodexResponseError::JsonRpc(_));
                        eprintln!(
                            "codex child archive> session={session_id} thread={thread_id} \
                             error={error}"
                        );
                        if !state.probe_codex_archive_state(profile, &thread_id, true) {
                            confirmed_not_archived = rejected
                                && state.probe_codex_archive_state(profile, &thread_id, false);
                            return Err(ApiError::internal(format!(
                                "child thread archive is unconfirmed: {error}"
                            )));
                        }
                    }
                    let mut inner = state.inner.lock().expect("state mutex poisoned");
                    let Some(index) = inner.find_session_index(&session_id) else {
                        return Ok(());
                    };
                    let record = &inner.sessions[index];
                    if record.external_session_id.as_deref() != Some(&thread_id)
                        || !release.authorizes_thread(record)
                        || !record
                            .codex_delegation_release
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &release))
                    {
                        return Err(ApiError::conflict(
                            "Codex child thread changed during archive",
                        ));
                    }
                    let record = inner
                        .session_mut_by_index(index)
                        .expect("validated child session index");
                    set_record_codex_thread_state(record, CodexThreadState::Archived);
                    record.codex_terminal_archive = CodexTerminalArchive::of_record(record);
                    state.commit_locked(&mut inner).map_err(|error| {
                        ApiError::internal(format!(
                            "failed persisting released child thread: {error:#}"
                        ))
                    })?;
                    Ok(())
                })()
                .map_err(|error| error.message);
                if let Err(error) = &outcome {
                    eprintln!("codex child release> session={session_id} error={error}");
                }
                release.finish(match outcome {
                    Ok(()) => CodexReleaseOutcome::Archived,
                    Err(_) if confirmed_not_archived => CodexReleaseOutcome::NotArchived,
                    Err(error) if rejected => CodexReleaseOutcome::Rejected(error),
                    Err(error) if sent => CodexReleaseOutcome::Ambiguous(error),
                    Err(error) => CodexReleaseOutcome::NotSent(error),
                });
            });
        if let Err(error) = spawned {
            self.release.finish(CodexReleaseOutcome::NotSent(format!(
                "failed to start child archive reconciliation: {error}"
            )));
            end_owned_codex_server_of(&self.runtime);
        }
    }
}

impl AppState {
    // A restore can race cancellation/recovery after reservation. No prompt was
    // admitted, so return the detached terminal child to automatic archive
    // ownership even if Stop has made its local status Stopping. This is not a
    // manual thread action and must not bypass a live runtime or queued prompt.
    pub(crate) fn rearchive_undispatched_codex_child(
        &self,
        session_id: &str,
    ) -> Result<(), ApiError> {
        let profile = self.shared_codex_profile_of_session(session_id);
        let runtime = self.running_shared_codex_runtime(profile);
        let ticket = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let delegation_index = inner
                .find_delegation_index_by_child_session_id(session_id)
                .ok_or_else(|| {
                    ApiError::conflict("delegation disappeared before archive compensation")
                })?;
            let terminal = inner.delegations[delegation_index].clone();
            let index = inner.find_session_index(session_id).ok_or_else(|| {
                ApiError::conflict("child disappeared before archive compensation")
            })?;
            let child = &inner.sessions[index];
            if !delegation_is_terminal(terminal.status)
                || !matches!(child.runtime, SessionRuntime::None)
                || !child.queued_prompts.is_empty()
            {
                return Err(ApiError::conflict(
                    "child is no longer detached and terminal for archive compensation",
                ));
            }
            let Some(old_release) = child.codex_delegation_release.clone() else {
                return Ok(());
            };
            if !old_release.needs_followup_compensation() {
                return Ok(()); // Another cleanup owner already superseded this restore.
            }
            let thread_id = child
                .external_session_id
                .clone()
                .ok_or_else(|| ApiError::conflict("restored child has no thread id"))?;
            let release = Arc::new(CodexDelegationRelease {
                undurable_terminal: Mutex::new(Some(terminal.clone())),
                terminal_release: true,
                terminal_thread: CodexTerminalArchive::of_record(child),
                compensation_pending: std::sync::atomic::AtomicBool::new(true),
                ..Default::default()
            });
            inner.sessions[index].codex_delegation_release = Some(release.clone());
            let Some(runtime) = runtime else {
                release.finish(CodexReleaseOutcome::NotSent(
                    "archive compensation pending: Codex runtime unavailable".to_owned(),
                ));
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!("failed reserving archive compensation: {error:#}"))
                })?;
                return Err(ApiError::conflict(
                    "Codex runtime unavailable; archive compensation retained for retry",
                ));
            };
            let ticket = CodexDelegationReleaseTicket {
                release: release.clone(),
                session_id: session_id.to_owned(),
                thread_id,
                runtime,
                terminal,
                armed: true,
            };
            self.commit_locked(&mut inner).map_err(|error| {
                ApiError::internal(format!("failed reserving archive compensation: {error:#}"))
            })?;
            ticket
        };
        ticket.start(self);
        // The release slot retains cleanup, failure diagnostics and retry
        // ownership. Do not hold the rejected HTTP request through another
        // archive deadline; the next follow-up waits on this same barrier.
        Ok(())
    }

    pub(crate) fn wait_for_codex_child_release(
        &self,
        session_id: &str,
    ) -> Result<Option<CodexReleaseOutcome>, ApiError> {
        let release = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_session_index(session_id)
                .and_then(|index| inner.sessions[index].codex_delegation_release.clone())
        };
        release.map(|release| release.wait()).transpose()
    }

    pub(crate) fn prepare_codex_child_followup(&self, session_id: &str) -> Result<(), ApiError> {
        self.prepare_codex_child_followup_with_restore(session_id, true)
    }

    // Terminal results must be durable before atomic re-arm admission, but
    // that preflight must not undo archival if admission is later rejected.
    // Admitted dispatch calls prepare_codex_child_followup to restore the thread.
    pub(crate) fn prepare_codex_child_rearm(&self, session_id: &str) -> Result<(), ApiError> {
        self.prepare_codex_child_followup_with_restore(session_id, false)
    }

    fn prepare_codex_child_followup_with_restore(
        &self,
        session_id: &str,
        restore: bool,
    ) -> Result<(), ApiError> {
        let compensation_pending = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_session_index(session_id)
                .and_then(|index| inner.sessions[index].codex_delegation_release.as_ref())
                .is_some_and(|release| {
                    release
                        .compensation_pending
                        .load(std::sync::atomic::Ordering::Acquire)
                        && matches!(
                            *release
                                .outcome
                                .lock()
                                .expect("Codex release mutex poisoned"),
                            Some(CodexReleaseOutcome::NotSent(_))
                        )
                })
        };
        if compensation_pending {
            // Background compensation retains ownership without booting a new
            // server. An explicit retry must bootstrap it itself, otherwise
            // an empty lazy slot would keep rejecting this request forever.
            let profile = self.shared_codex_profile_of_session(session_id);
            self.shared_codex_runtime_for(profile).map_err(|error| {
                ApiError::internal(format!(
                    "failed to start Codex runtime for archive compensation: {error:#}",
                ))
            })?;
            self.rearchive_undispatched_codex_child(session_id)?;
        }
        // Ordinary/remote sessions use normal admission, not a child-release
        // wait on an in-flight manual Archive operation.
        let eligible = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_session_index(session_id).is_some_and(|index| {
                let record = &inner.sessions[index];
                record.session.agent == Agent::Codex
                    && record.session.parent_delegation_id.is_some()
                    && record.remote_id.is_none()
            })
        };
        if !eligible {
            return Ok(());
        }
        let barrier = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_session_index(session_id)
                .and_then(|index| inner.sessions[index].codex_delegation_release.clone())
        };
        let _resume = barrier
            .as_ref()
            .map(|barrier| {
                barrier.resume.try_lock().map_err(|_| {
                    ApiError::conflict(
                        "Codex child recovery is already in progress; retry the prompt",
                    )
                })
            })
            .transpose()?;
        let release = self.wait_for_codex_child_release(session_id)?;
        let mut archived = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_session_index(session_id)
                .is_some_and(|index| record_has_archived_codex_thread(&inner.sessions[index]))
        };
        // A late positive notification supersedes a failed RPC/probe. Without
        // it, unknown release is not absence and must remain retryable.
        if !archived {
            if let Some(
                CodexReleaseOutcome::Ambiguous(ref error)
                | CodexReleaseOutcome::Rejected(ref error),
            ) = release
            {
                let thread_id = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    inner
                        .find_session_index(session_id)
                        .and_then(|index| inner.sessions[index].external_session_id.clone())
                };
                // Always retry archived evidence, including after a lost reply.
                // A timed-out archive can finish after an active sample while
                // its process lives. A confirmed exit plus a replacement lets
                // a new active sample settle that ambiguity safely.
                let profile = self.shared_codex_profile_of_session(session_id);
                archived = thread_id.as_deref().is_some_and(|thread_id| {
                    self.probe_codex_archive_state(profile, thread_id, true)
                });
                let confirmed_active = !archived
                    && (matches!(release, Some(CodexReleaseOutcome::Rejected(_)))
                        || barrier
                            .as_ref()
                            .is_some_and(|barrier| barrier.archive_origin_has_exited(self)))
                    && thread_id.as_deref().is_some_and(|thread_id| {
                        self.probe_codex_archive_state(profile, thread_id, false)
                    });
                if !archived && !confirmed_active {
                    return Err(ApiError::conflict(format!(
                        "Codex child cleanup was not confirmed; retry after cleanup completes or the old runtime exits. If recovering with manual Archive, choose Unarchive afterwards before continuing: {error}"
                    )));
                }
                if let Some(barrier) = &barrier {
                    barrier.finish(if archived {
                        CodexReleaseOutcome::Archived
                    } else {
                        CodexReleaseOutcome::NotArchived
                    });
                }
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if let Some(index) = inner.find_session_index(session_id) {
                    if inner.sessions[index].external_session_id != thread_id {
                        return Err(ApiError::conflict(
                            "Codex child thread changed during reconciliation",
                        ));
                    }
                    if archived {
                        let record = inner
                            .session_mut_by_index(index)
                            .expect("validated child session index");
                        set_record_codex_thread_state(record, CodexThreadState::Archived);
                        if barrier
                            .as_ref()
                            .is_some_and(|barrier| barrier.authorizes_thread(record))
                        {
                            record.codex_terminal_archive = CodexTerminalArchive::of_record(record);
                        }
                        self.commit_locked(&mut inner).map_err(|error| {
                            ApiError::internal(format!(
                                "failed persisting confirmed archive: {error:#}"
                            ))
                        })?;
                    }
                    archived = record_has_archived_codex_thread(&inner.sessions[index]);
                }
            }
        }
        // NotSent is resumable, not proof of durability. Repeat the exact fence
        // before re-arm can clear the result; storage faults stay retryable.
        if let Some(barrier) = &barrier {
            barrier.retry_durability(self)?;
        }
        if archived {
            let automatic = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner.find_session_index(session_id).is_some_and(|index| {
                    barrier
                        .as_ref()
                        .is_some_and(|barrier| barrier.authorizes_thread(&inner.sessions[index]))
                })
            };
            if !automatic {
                return Err(ApiError::conflict(
                    "the current Codex thread was archived manually; unarchive it before sending another prompt",
                ));
            }
            if restore {
                self.unarchive_codex_thread_with_owner(session_id, CodexRestoreOwner::Followup)?;
            }
        }
        Ok(())
    }
}
