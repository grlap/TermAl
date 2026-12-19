// Dedicated Windows provider runtimes share this lease with their waiter.
// The shared Codex app-server is deliberately outside this ownership domain.
// Root launch stays suspended through job attachment and all worker setup.
// Cleanup claims one attempt before OS work; no process wait holds a state,
// registry or lease lock. Only job ActiveProcesses==0 confirms completion.
// Failed attempts retain the exact handles. Kill-on-close is a backstop, not
// evidence; an unresolved launch continues to gate later dedicated launches.

use crate::host::command::Command;
use crate::prompt_queue::HumanResumeOwner;
use crate::prompt_queue::QueuedTurnOwner;
#[cfg(any(windows, test))]
use crate::prompt_queue::ordinary_queue_position;
use crate::prompt_queue::{
    HumanPromptOwnerChanged, HumanResetTarget, require_human_runtime_reset_owner,
};
#[cfg(windows)]
use crate::prompt_queue::{QueuePauseCause, QueuePauseReason};
#[cfg(windows)]
use crate::prompt_queue::{capture_human_reset_resume, transfer_human_reset_resume};
use crate::prompt_queue::{discard_deferred_stop_callbacks, settle_retired_runtime_attempt};
#[cfg(all(windows, test))]
use crate::runtime::AcpPendingRequestMap;
#[cfg(all(windows, test))]
use crate::session::TestStopFenceGate;
use crate::session::clear_all_pending_requests;
#[cfg(windows)]
use crate::session::{RuntimeToken, kill_child_process};
#[cfg(windows)]
use crate::state::RuntimeStopOwnerKind;
use crate::state::{AppState, SessionRecord, StateInner};
#[cfg(windows)]
use crate::terminal::{
    TerminalProcessTree, configure_terminal_process_tree, create_terminal_job_object,
    terminate_terminal_job,
};
use crate::turn::{QueuedResumeIntent, ordinary_queue_dispatch_is_held};
#[cfg(windows)]
use crate::wire::Agent;
use crate::wire::SessionStatus;
use anyhow::{Context, Result, anyhow, bail};

#[cfg(test)]
thread_local! {
    /// Deterministic test hook invoked inside `prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock`
    /// to simulate a Windows dedicated reset advancing `runtime_stop_generation`
    /// and returning `OrdinaryQueueOwnerChanged::after_completed_reset`.
    pub(crate) static TEST_AFTER_ORDINARY_RESET_RETRY: std::cell::RefCell<
        Option<Box<dyn FnOnce() -> Result<()>>>,
    > = const { std::cell::RefCell::new(None) };
    /// Deterministic test hook receiving the mutable ordinary queue owner so
    /// Linux tests can exercise a completed dedicated reset updating `owner`
    /// and populating `CompletedDedicatedResetProof` before promotion.
    pub(crate) static TEST_COMPLETE_ORDINARY_RESET_OWNER: std::cell::RefCell<
        Option<Box<dyn FnOnce(Option<&mut QueuedTurnOwner>) -> Result<()>>>,
    > = const { std::cell::RefCell::new(None) };
}

/// Typed pre-promotion error returned when an explicit or captured ordinary
/// queue head changes before or during dedicated runtime reset preparation,
/// allowing carrier-bound recapture loops to distinguish a changed leading
/// mailbox head from operational reset failures.
#[derive(Debug)]
pub(crate) struct OrdinaryQueueOwnerChanged {
    pub(crate) message: &'static str,
    /// When a dedicated Windows reset itself advanced `runtime_stop_generation`
    /// and confirmed job cleanup before queue-owner transfer saw a changed
    /// leading head, carries that exact reset-owned generation so a single
    /// bounded carrier-bound rebind can advance past the reset without ever
    /// crossing an operator Stop.
    pub(crate) completed_reset_stop_generation: Option<u64>,
    /// Populated ONLY when a rebindable Windows dedicated reset confirmed
    /// runtime cleanup, retired the old runtime with `Ready`, and independently
    /// validated & transferred the intact nested displaced receipted-wait owner
    /// (with its live `attempt_activation` and post-retirement runtime config)
    /// after a leading mailbox head changed (in-place ACK rewrite or deletion).
    pub(crate) transferred_displaced_wait: Option<Box<QueuedTurnOwner>>,
}

impl OrdinaryQueueOwnerChanged {
    pub(crate) fn before_reset(message: &'static str) -> Self {
        Self {
            message,
            completed_reset_stop_generation: None,
            transferred_displaced_wait: None,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn after_completed_reset(
        message: &'static str,
        completed_reset_stop_generation: Option<u64>,
    ) -> Self {
        Self {
            message,
            completed_reset_stop_generation,
            transferred_displaced_wait: None,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn after_completed_reset_with_displaced_wait(
        message: &'static str,
        completed_reset_stop_generation: Option<u64>,
        transferred_displaced_wait: Option<Box<QueuedTurnOwner>>,
    ) -> Self {
        Self {
            message,
            completed_reset_stop_generation,
            transferred_displaced_wait,
        }
    }
}

impl std::fmt::Display for OrdinaryQueueOwnerChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for OrdinaryQueueOwnerChanged {}
use serde_json::json;
use shared_child::SharedChild;
#[cfg(windows)]
use std::io;
use std::sync::Arc;
#[cfg(all(windows, test))]
use std::sync::mpsc::Sender;
#[cfg(windows)]
use std::sync::{Condvar, Mutex};
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use uuid::Uuid;
pub(crate) enum RuntimeResetPreparation {
    Ready,
    Held,
}

fn ordinary_queue_reset_is_held(
    inner: &StateInner,
    session_id: &str,
    owner: Option<&QueuedTurnOwner>,
    allow_blocked_dispatch: bool,
) -> bool {
    inner.find_session_index(session_id).is_none_or(|index| {
        let record = &inner.sessions[index];
        ordinary_queue_dispatch_is_held(inner, record, allow_blocked_dispatch)
            || owner.is_some_and(|owner| !owner.matches_with_withdrawal_barriers(inner, record))
    })
}

#[cfg(windows)]
pub(crate) struct RuntimeProcessTree {
    pub(crate) tree: TerminalProcessTree,
    pub(crate) cleanup: Mutex<RuntimeCleanup>,
    pub(crate) completion: Condvar,
    #[cfg(test)]
    pub(crate) termination_failures: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) cleanup_gate: Mutex<Option<TestStopFenceGate>>,
    #[cfg(test)]
    pub(crate) cleanup_join_receipt: Mutex<Option<Sender<()>>>,
}

#[cfg(windows)]
pub(crate) enum RuntimeCleanupPhase {
    Live,
    InProgress(Uuid),
    Unconfirmed { attempt: Uuid, detail: String },
    Confirmed,
}

#[cfg(windows)]
pub(crate) struct RuntimeCleanup {
    pub(crate) phase: RuntimeCleanupPhase,
}

#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct RetainedDedicatedOwner {
    pub(crate) token: RuntimeToken,
    pub(crate) tree: Arc<RuntimeProcessTree>,
    pub(crate) process: Arc<SharedChild>,
    pub(crate) label: &'static str,
    revoked_wait: Option<RevokedWaitCleanup>,
}

// An unconfirmed job normally belongs exclusively to Stop. Bind this
// exception to the failed descriptor teardown, never to a session flag.
#[cfg(windows)]
#[derive(Clone)]
struct RevokedWaitCleanup {
    generation: u64,
    failed_attempt: Uuid,
    canceled_head: Option<String>,
    turn: u64,
    prompt: String,
    write: String,
    installed: crate::state::EngramMcpInstalledDescriptor,
}

#[cfg(windows)]
impl SessionRecord {
    fn unsent_quarantined_prompt(&self) -> Option<&str> {
        if !self.engram_mcp_runtime_quarantined
            || !self.runtime_reset_required
            || self.engram_mcp_revocation_pending
            || !matches!(self.runtime, crate::session::SessionRuntime::Claude(_))
        {
            return None;
        }
        let turn = self.active_turn_generation;
        if self.native_wait_before_send(turn) {
            return self.live_prompt_attempt(turn).map(|(id, _)| id);
        }
        crate::prompt_queue::wait_delivery::current_refusal(self)
    }

    pub(crate) fn remember_revoked_wait_cleanup(&mut self) {
        let Some(prompt) = self.unsent_quarantined_prompt() else {
            return;
        };
        let Some((tree, process, _)) = self.runtime.dedicated_tree_owner() else {
            return;
        };
        let (Some(failed_attempt), Some(installed)) =
            (tree.failed_attempt(), self.engram_mcp_installed.clone())
        else {
            return;
        };
        let proof = RevokedWaitCleanup {
            generation: self.runtime_stop_generation,
            failed_attempt,
            canceled_head: None,
            turn: self.active_turn_generation,
            prompt: prompt.to_owned(),
            write: self.prompt_deliveries[prompt].write_ahead.clone(),
            installed,
        };
        if let Some(owner) = self.retained_dedicated_owners.iter_mut().find(|owner| {
            self.runtime.matches_runtime_token(&owner.token)
                && Arc::ptr_eq(&tree, &owner.tree)
                && Arc::ptr_eq(&process, &owner.process)
        }) {
            owner.revoked_wait = Some(proof);
        }
    }

    // Only public Cancel of the Human head, committed during this claim,
    // can explain a changed queue without invalidating cleanup itself.
    pub(crate) fn note_revoked_reset_cancel(&mut self, head: &str) {
        let Some(claim) = self.runtime_stop_owner.as_ref() else {
            return;
        };
        if claim.kind != RuntimeStopOwnerKind::DedicatedReset {
            return;
        }
        if let Some(proof) = self
            .retained_dedicated_owners
            .iter_mut()
            .find(|owner| Some(&owner.token) == claim.token.as_ref())
            .and_then(|owner| owner.revoked_wait.as_mut())
            && proof.generation.wrapping_add(1).max(1) == claim.generation
            && proof.canceled_head.is_none()
        {
            proof.canceled_head = Some(head.to_owned());
        }
    }

    fn revoked_wait_proof(&self, token: &RuntimeToken) -> Option<&RevokedWaitCleanup> {
        let prompt = self.unsent_quarantined_prompt()?;
        let (tree, process, _) = self.runtime.dedicated_tree_owner()?;
        let proof = self
            .retained_dedicated_owners
            .iter()
            .find(|owner| {
                &owner.token == token
                    && self.runtime.matches_runtime_token(token)
                    && Arc::ptr_eq(&tree, &owner.tree)
                    && Arc::ptr_eq(&process, &owner.process)
            })?
            .revoked_wait
            .as_ref()?;
        (proof.turn == self.active_turn_generation
            && proof.prompt == prompt
            && proof.write == self.prompt_deliveries[prompt].write_ahead
            && self.engram_mcp_installed.as_ref() == Some(&proof.installed))
        .then_some(proof)
    }

    pub(crate) fn revoked_wait_retry(&self, token: &RuntimeToken) -> Option<Uuid> {
        let proof = self.revoked_wait_proof(token)?;
        let (tree, _, _) = self.runtime.dedicated_tree_owner()?;
        (proof.generation == self.runtime_stop_generation
            && tree.failed_attempt() == Some(proof.failed_attempt))
        .then_some(proof.failed_attempt)
    }
}

impl SessionRecord {
    pub(crate) fn dedicated_predecessor_pending(&self) -> bool {
        #[cfg(windows)]
        return self.retained_dedicated_owners.iter().any(|owner| {
            !self.runtime.matches_runtime_token(&owner.token) && !owner.tree.is_confirmed()
        });
        #[cfg(not(windows))]
        false
    }
    // Called while attachment still owns Inner; no worker ordering is assumed.
    pub(crate) fn register_dedicated_runtime(&mut self) {
        #[cfg(windows)]
        if let Some((tree, process, label)) = self.runtime.dedicated_tree_owner() {
            let token = self
                .runtime
                .runtime_token()
                .expect("attached dedicated token");
            self.retained_dedicated_owners
                .retain(|owner| !owner.tree.is_confirmed());
            if !self
                .retained_dedicated_owners
                .iter()
                .any(|owner| owner.token == token && Arc::ptr_eq(&owner.tree, &tree))
            {
                self.retained_dedicated_owners.push(RetainedDedicatedOwner {
                    token,
                    tree,
                    process,
                    label,
                    revoked_wait: None,
                });
            }
        }
    }
}

#[cfg(windows)]
impl RuntimeProcessTree {
    pub(crate) fn terminate(&self, process: &Arc<SharedChild>, label: &str) -> Result<()> {
        self.terminate_with(label, |_| kill_child_process(process, label))
    }

    pub(crate) fn terminate_with(
        &self,
        label: &str,
        stop_root: impl FnOnce(std::time::Instant) -> Result<()>,
    ) -> Result<()> {
        self.terminate_attempt(label, stop_root, true)
    }

    pub(crate) fn terminate_attempt(
        &self,
        label: &str,
        stop_root: impl FnOnce(std::time::Instant) -> Result<()>,
        retry: bool,
    ) -> Result<()> {
        self.terminate_attempt_after_claim(label, stop_root, retry, || {})
    }

    pub(crate) fn terminate_attempt_after_claim(
        &self,
        label: &str,
        stop_root: impl FnOnce(std::time::Instant) -> Result<()>,
        retry: bool,
        on_claim: impl FnOnce(),
    ) -> Result<()> {
        self.terminate_owned(label, stop_root, retry, on_claim, None)
    }

    fn failed_attempt(&self) -> Option<Uuid> {
        match self
            .cleanup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .phase
        {
            RuntimeCleanupPhase::Unconfirmed { attempt, .. } => Some(attempt),
            _ => None,
        }
    }

    fn terminate_owned(
        &self,
        label: &str,
        stop_root: impl FnOnce(std::time::Instant) -> Result<()>,
        retry: bool,
        on_claim: impl FnOnce(),
        revoked_retry: Option<(Uuid, Uuid)>,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let attempt = {
            let mut cleanup = self
                .cleanup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((failed, _)) = revoked_retry
                && !matches!(cleanup.phase, RuntimeCleanupPhase::Unconfirmed { attempt, .. } if attempt == failed)
            {
                bail!("revoked runtime cleanup owner changed");
            }
            if let RuntimeCleanupPhase::InProgress(joined) = cleanup.phase {
                #[cfg(test)]
                if let Some(sender) = self
                    .cleanup_join_receipt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    let _ = sender.send(());
                }
                #[cfg(test)]
                TEST_DEDICATED_CLEANUP_JOIN.with(|sender| {
                    if let Some(sender) = sender.borrow_mut().take() {
                        let _ = sender.send(());
                    }
                });
                while matches!(cleanup.phase, RuntimeCleanupPhase::InProgress(current) if current == joined)
                {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        bail!("{label} process tree cleanup remains in progress");
                    }
                    cleanup = self
                        .completion
                        .wait_timeout(cleanup, remaining)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0;
                }
                return match &cleanup.phase {
                    RuntimeCleanupPhase::Confirmed => Ok(()),
                    RuntimeCleanupPhase::Unconfirmed { detail, .. } => Err(anyhow!(detail.clone())),
                    _ => Err(anyhow!("{label} process tree cleanup attempt changed")),
                };
            }
            if matches!(cleanup.phase, RuntimeCleanupPhase::Confirmed) {
                return Ok(());
            }
            if !retry && let RuntimeCleanupPhase::Unconfirmed { detail, .. } = &cleanup.phase {
                return Err(anyhow!(detail.clone()));
            }
            let attempt = revoked_retry.map_or_else(Uuid::new_v4, |(_, next)| next);
            cleanup.phase = RuntimeCleanupPhase::InProgress(attempt);
            attempt
        };
        // Only the first claimant owns a provider-failure checkpoint. Publish
        // that report off-lock before termination wakes competing callbacks.
        on_claim();
        // The claimed attempt retains the exact lease while all OS operations
        // run outside its mutex. Root exit is never the descendant proof.
        let result = (|| {
            #[cfg(test)]
            let gate = self
                .cleanup_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.claimed_tx.send(());
                let _ = gate.release_rx.recv();
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            self.terminate_job(label)?;
            stop_root(deadline)?;
            if std::time::Instant::now() >= deadline {
                bail!("{label} process tree cleanup deadline elapsed");
            }
            while !self.has_exited()? {
                if std::time::Instant::now() >= deadline {
                    bail!("{label} process tree did not exit after termination");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })();
        let mut cleanup = self
            .cleanup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(cleanup.phase, RuntimeCleanupPhase::InProgress(current) if current == attempt) {
            cleanup.phase = match &result {
                Ok(()) => RuntimeCleanupPhase::Confirmed,
                Err(error) => RuntimeCleanupPhase::Unconfirmed {
                    attempt,
                    detail: format!("{label} process tree cleanup failed: {error:#}"),
                },
            };
        }
        self.completion.notify_all();
        result
    }

    pub(crate) fn cleanup_failure(&self) -> Option<String> {
        match &self
            .cleanup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .phase
        {
            RuntimeCleanupPhase::InProgress(_) => {
                Some("process tree cleanup remains in progress".to_owned())
            }
            RuntimeCleanupPhase::Unconfirmed { attempt, detail } => {
                let _ = attempt;
                Some(detail.clone())
            }
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_live(&self) -> bool {
        matches!(
            self.cleanup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .phase,
            RuntimeCleanupPhase::Live
        )
    }

    pub(crate) fn is_in_progress(&self) -> bool {
        matches!(
            self.cleanup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .phase,
            RuntimeCleanupPhase::InProgress(_)
        )
    }

    pub(crate) fn is_confirmed(&self) -> bool {
        matches!(
            self.cleanup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .phase,
            RuntimeCleanupPhase::Confirmed
        )
    }

    fn terminate_job(&self, label: &str) -> Result<()> {
        #[cfg(test)]
        if self
            .termination_failures
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok()
        {
            bail!("forced {label} job termination failure");
        }
        terminate_terminal_job(&self.tree.job, label)
    }

    pub(crate) fn has_exited(&self) -> Result<bool> {
        use std::mem::size_of;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let success = unsafe {
            QueryInformationJobObject(
                self.tree.job.handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error()).context("failed querying runtime job");
        }
        Ok(info.ActiveProcesses == 0)
    }
}

pub(crate) struct DedicatedRuntimeChild {
    pub(crate) process: Arc<SharedChild>,
    pub(crate) stdin: std::process::ChildStdin,
    pub(crate) stdout: std::process::ChildStdout,
    pub(crate) stderr: std::process::ChildStderr,
    #[cfg(windows)]
    pub(crate) tree: Arc<RuntimeProcessTree>,
    #[cfg(windows)]
    pub(crate) launch_guard: RuntimeLaunchGuard,
}

#[cfg(windows)]
pub(crate) fn root_exit_provider_error(
    result: &io::Result<std::process::ExitStatus>,
    label: &str,
) -> Option<String> {
    match result {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!("{label} session exited with status {status}")),
        Err(error) => Some(format!("failed waiting for {label} session: {error}")),
    }
}

// Disposable protocol producers use the production provider workers. These
// thread-local seams replace only executable discovery and observe completion.
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_DEDICATED_COMMAND: std::cell::RefCell<Option<Command>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_DEDICATED_COMMAND_INSPECTOR: std::cell::RefCell<Option<Box<dyn FnOnce(&Command) -> Result<()>>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, windows))]
thread_local! {
    pub(crate) static TEST_DEDICATED_WAITER: std::cell::RefCell<Option<Sender<()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_DEDICATED_EXIT_GATE: std::cell::RefCell<Option<TestStopFenceGate>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_DEDICATED_WRITER: std::cell::RefCell<Option<Sender<()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_DEDICATED_ACP_PENDING: std::cell::RefCell<Option<Sender<AcpPendingRequestMap>>> = const { std::cell::RefCell::new(None) };
    // Set only by a producer that ends initialize itself (an error reply, its
    // root's exit or its teardown); the next ACP writer then waits for that
    // end instead of the handshake's wall-clock deadline.
    pub(crate) static TEST_DEDICATED_ACP_INITIALIZE_UNTIMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static TEST_DEDICATED_CLEANUP_JOIN: std::cell::RefCell<Option<Sender<()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_DEDICATED_READER_FRAMES: std::cell::RefCell<Option<Sender<()>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn dedicated_provider_command(
    build: impl FnOnce() -> Result<Command>,
) -> Result<Command> {
    #[cfg(test)]
    if let Some(command) = TEST_DEDICATED_COMMAND.with(|command| command.borrow_mut().take()) {
        return Ok(command);
    }
    build()
}

#[cfg(all(test, windows))]
pub(crate) struct DedicatedWaiterTestCompletion(
    pub(crate) Option<Sender<()>>,
    pub(crate) Option<TestStopFenceGate>,
);

#[cfg(all(test, windows))]
impl DedicatedWaiterTestCompletion {
    pub(crate) fn capture() -> Self {
        Self(
            TEST_DEDICATED_WAITER.with(|sender| sender.borrow_mut().take()),
            TEST_DEDICATED_EXIT_GATE.with(|gate| gate.borrow_mut().take()),
        )
    }
    pub(crate) fn capture_writer() -> Self {
        Self(
            TEST_DEDICATED_WRITER.with(|sender| sender.borrow_mut().take()),
            None,
        )
    }
    pub(crate) fn wait_before_cleanup(&mut self) {
        if let Some(gate) = self.1.take() {
            let _ = gate.claimed_tx.send(());
            let _ = gate.release_rx.recv();
        }
    }
}

#[cfg(all(test, windows))]
impl Drop for DedicatedWaiterTestCompletion {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

#[cfg(windows)]
pub(crate) struct RuntimeLaunchGuard {
    pub(crate) root: Option<std::os::windows::io::OwnedHandle>,
    pub(crate) tree: Option<Arc<RuntimeProcessTree>>,
    pub(crate) armed: bool,
}

#[cfg(windows)]
pub(crate) enum FailedRuntimeLaunch {
    Raw(std::process::Child),
    Attached(RuntimeLaunchGuard),
}

#[cfg(windows)]
pub(crate) enum FailedLaunchPhase {
    Ready,
    InProgress(Uuid),
    Unconfirmed(String),
    Confirmed,
}

#[cfg(windows)]
pub(crate) struct FailedRuntimeLaunchEntry {
    pub(crate) owner: Mutex<Option<FailedRuntimeLaunch>>,
    pub(crate) phase: Mutex<FailedLaunchPhase>,
}

#[cfg(windows)]
pub(crate) type FailedRuntimeLaunchRegistry = Arc<Mutex<Vec<Arc<FailedRuntimeLaunchEntry>>>>;

#[cfg(windows)]
pub(crate) fn failed_runtime_launches() -> FailedRuntimeLaunchRegistry {
    #[cfg(test)]
    if let Some(owners) = TEST_RUNTIME_LAUNCH_OWNERS.with(|owners| owners.borrow().clone()) {
        return owners;
    }
    static OWNERS: std::sync::OnceLock<FailedRuntimeLaunchRegistry> = std::sync::OnceLock::new();
    OWNERS
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone()
}

#[cfg(all(test, windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeLaunchPhase {
    BeforeContainment,
    BeforeShare,
    BeforeResume,
}

#[cfg(all(test, windows))]
pub(crate) type RuntimeLaunchTestHook =
    Box<dyn FnMut(RuntimeLaunchPhase, &RuntimeLaunchGuard) -> Result<()>>;

#[cfg(all(test, windows))]
thread_local! {
    pub(crate) static TEST_RUNTIME_LAUNCH_HOOK: std::cell::RefCell<Option<RuntimeLaunchTestHook>> = const { std::cell::RefCell::new(None) };
    // Failure fixtures get a separate owner registry, while exercising the
    // same retention/retry code. Other tests' real launches cannot consume it.
    pub(crate) static TEST_RUNTIME_LAUNCH_OWNERS: std::cell::RefCell<Option<FailedRuntimeLaunchRegistry>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, windows))]
fn runtime_launch_test_checkpoint(
    phase: RuntimeLaunchPhase,
    guard: &RuntimeLaunchGuard,
) -> Result<()> {
    TEST_RUNTIME_LAUNCH_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(phase, guard)?;
        }
        Ok(())
    })
}

#[cfg(windows)]
impl RuntimeLaunchGuard {
    pub(crate) fn cleanup(&self) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
        let root = self.root.as_ref().expect("launch root handle");
        if let Some(tree) = &self.tree {
            return tree.terminate_with("failed runtime launch", |deadline| {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if unsafe {
                    WaitForSingleObject(root.as_raw_handle(), remaining.as_millis() as u32)
                } != WAIT_OBJECT_0
                {
                    bail!("failed runtime launch root cleanup is unconfirmed");
                }
                Ok(())
            });
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        if unsafe {
            WaitForSingleObject(
                self.root
                    .as_ref()
                    .expect("launch root handle")
                    .as_raw_handle(),
                0,
            )
        } != WAIT_OBJECT_0
            && unsafe {
                TerminateProcess(
                    self.root
                        .as_ref()
                        .expect("launch root handle")
                        .as_raw_handle(),
                    1,
                )
            } == 0
        {
            return Err(io::Error::last_os_error()).context("failed terminating suspended runtime");
        }
        if unsafe {
            WaitForSingleObject(
                self.root
                    .as_ref()
                    .expect("launch root handle")
                    .as_raw_handle(),
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis() as u32,
            )
        } != WAIT_OBJECT_0
        {
            bail!("failed runtime launch root cleanup is unconfirmed");
        }
        Ok(())
    }

    pub(crate) fn resume(
        &mut self,
        process: &Arc<SharedChild>,
        tree: &RuntimeProcessTree,
    ) -> Result<()> {
        #[cfg(test)]
        runtime_launch_test_checkpoint(RuntimeLaunchPhase::BeforeResume, self)?;
        tree.tree.resume_after_attach(process)?;
        self.armed = false;
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for RuntimeLaunchGuard {
    fn drop(&mut self) {
        if self.armed {
            // Keep the exact process handle and job lease reachable. A later
            // launch retries this owner first, never launches an uncontained
            // substitute or infers cleanup from the root's exit alone.
            retain_failed_runtime_launch(FailedRuntimeLaunch::Attached(Self {
                root: self.root.take(),
                tree: self.tree.take(),
                armed: false,
            }));
        }
    }
}

#[cfg(windows)]
pub(crate) fn retry_failed_runtime_launch_cleanup() -> Result<()> {
    let registry = failed_runtime_launches();
    let entries = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if entries.is_empty() {
        return Ok(());
    }
    for entry in entries {
        schedule_runtime_launch_cleanup(&registry, &entry);
    }
    bail!("prior runtime launch cleanup remains pending")
}

#[cfg(windows)]
fn retain_failed_runtime_launch(owner: FailedRuntimeLaunch) {
    let registry = failed_runtime_launches();
    let entry = Arc::new(FailedRuntimeLaunchEntry {
        owner: Mutex::new(Some(owner)),
        phase: Mutex::new(FailedLaunchPhase::Ready),
    });
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(entry.clone());
    schedule_runtime_launch_cleanup(&registry, &entry);
}

#[cfg(windows)]
pub(crate) fn schedule_runtime_launch_cleanup(
    registry: &FailedRuntimeLaunchRegistry,
    entry: &Arc<FailedRuntimeLaunchEntry>,
) {
    let attempt = {
        let mut phase = entry
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(
            *phase,
            FailedLaunchPhase::InProgress(_) | FailedLaunchPhase::Confirmed
        ) {
            return;
        }
        if let FailedLaunchPhase::Unconfirmed(detail) = &*phase {
            eprintln!("retrying retained launch cleanup: {detail}");
        }
        let attempt = Uuid::new_v4();
        *phase = FailedLaunchPhase::InProgress(attempt);
        attempt
    };
    let worker_entry = entry.clone();
    let worker_registry = registry.clone();
    let spawned = std::thread::Builder::new()
        .name("runtime-launch-cleanup".to_owned())
        .spawn(move || {
            // The in-flight entry stays visible while this worker owns its handles.
            let Some(mut owner) = worker_entry
                .owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            else {
                let mut phase = worker_entry
                    .phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(*phase, FailedLaunchPhase::InProgress(current) if current == attempt) {
                    *phase = FailedLaunchPhase::Unconfirmed(
                        "retained runtime launch owner unavailable".to_owned(),
                    );
                }
                return;
            };
            let result: Result<()> =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &mut owner {
                    FailedRuntimeLaunch::Raw(child) => (|| {
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        if child.try_wait()?.is_none() {
                            child.kill()?;
                        }
                        while child.try_wait()?.is_none() {
                            if std::time::Instant::now() >= deadline {
                                bail!("raw runtime launch cleanup remains unconfirmed");
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Ok(())
                    })(),
                    FailedRuntimeLaunch::Attached(owner) => owner.cleanup(),
                }))
                .unwrap_or_else(|_| {
                    Err(anyhow!(
                        "runtime launch cleanup worker panicked; exact owner retained"
                    ))
                });
            if result.is_err() {
                *worker_entry
                    .owner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(owner);
            }
            let mut phase = worker_entry
                .phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(*phase, FailedLaunchPhase::InProgress(current) if current == attempt) {
                return;
            }
            match result {
                Ok(()) => {
                    *phase = FailedLaunchPhase::Confirmed;
                    worker_registry
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retain(|candidate| !Arc::ptr_eq(candidate, &worker_entry));
                }
                Err(error) => {
                    eprintln!("runtime launch cleanup retained: {error:#}");
                    *phase = FailedLaunchPhase::Unconfirmed(format!("{error:#}"));
                }
            }
        });
    if let Err(error) = spawned {
        // No worker took the owner. Thread creation failure cannot lose handles.
        let mut phase = entry
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*phase, FailedLaunchPhase::InProgress(current) if current == attempt) {
            *phase =
                FailedLaunchPhase::Unconfirmed(format!("failed starting cleanup worker: {error}"));
        }
    }
}

// Attach while suspended, before even extracting the pipes. The raw child
// guard and the kill-on-close job also cover failed SharedChild construction.
pub(crate) fn spawn_dedicated_runtime(
    command: &mut Command,
    label: &str,
) -> Result<DedicatedRuntimeChild> {
    #[cfg(test)]
    if let Some(inspect) = TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| slot.borrow_mut().take()) {
        inspect(command)?;
    }
    #[cfg(windows)]
    retry_failed_runtime_launch_cleanup()?;
    #[cfg(windows)]
    configure_terminal_process_tree(command);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed starting {label}"))?;
    #[cfg(windows)]
    let mut launch_guard = {
        use std::os::windows::io::AsHandle;
        match child.as_handle().try_clone_to_owned() {
            Ok(root) => RuntimeLaunchGuard {
                root: Some(root),
                tree: None,
                armed: true,
            },
            Err(error) => {
                retain_failed_runtime_launch(FailedRuntimeLaunch::Raw(child));
                return Err(error)
                    .context("failed retaining runtime launch handle; cleanup pending");
            }
        }
    };
    #[cfg(windows)]
    let job = {
        #[cfg(test)]
        runtime_launch_test_checkpoint(RuntimeLaunchPhase::BeforeContainment, &launch_guard)?;
        use std::os::windows::io::AsRawHandle;
        let result = create_terminal_job_object().and_then(|job| {
            let assigned = unsafe {
                windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                    job.handle.as_raw_handle(),
                    child.as_raw_handle(),
                )
            };
            if assigned == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        });
        match result {
            Ok(job) => job,
            Err(error) => {
                return Err(error).context("failed containing dedicated runtime");
            }
        }
    };
    #[cfg(windows)]
    let tree = Arc::new(RuntimeProcessTree {
        tree: TerminalProcessTree { job },
        cleanup: Mutex::new(RuntimeCleanup {
            phase: RuntimeCleanupPhase::Live,
        }),
        #[cfg(test)]
        cleanup_gate: Mutex::new(None),
        #[cfg(test)]
        cleanup_join_receipt: Mutex::new(None),
        completion: Condvar::new(),
        #[cfg(test)]
        termination_failures: std::sync::atomic::AtomicUsize::new(0),
    });
    #[cfg(windows)]
    {
        launch_guard.tree = Some(tree.clone());
    }
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
        bail!("{label} runtime pipes unavailable");
    };
    #[cfg(all(test, windows))]
    runtime_launch_test_checkpoint(RuntimeLaunchPhase::BeforeShare, &launch_guard)?;
    let process = Arc::new(SharedChild::new(child).context("failed sharing dedicated runtime")?);
    Ok(DedicatedRuntimeChild {
        process,
        stdin,
        stdout,
        stderr,
        #[cfg(windows)]
        tree,
        #[cfg(windows)]
        launch_guard,
    })
}

/// Process-local identity of an in-flight `DedicatedReset` claimed by a
/// rebindable wait-resume carrier. Binds mid-cleanup durability ACKs and
/// atomic retirement sibling-target promotion strictly to this exact
/// predecessor, turn/Stop/pause epochs, and pre-reset runtime configuration so
/// unrelated waits are never parked or promoted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActiveWaitCarrierDedicatedReset {
    pub(crate) carrier_prompt_id: String,
    pub(crate) active_turn_generation: u64,
    pub(crate) old_stop_generation: u64,
    pub(crate) reset_stop_generation: u64,
    pub(crate) operator_stop_generation: u64,
    pub(crate) pause_epoch: u64,
    pub(crate) pre_reset_config: DedicatedResetRuntimeConfig,
    pub(crate) expected_post_reset_config: DedicatedResetRuntimeConfig,
}

/// Shared exact-reset matching predicate used by both mid-reset durability ACK
/// parking (`mid_reset = true`) and post-cleanup sibling retirement
/// (`mid_reset = false`). Accepts `old_stop_generation` (for siblings queued
/// before the reset claimed `reset_stop_generation`) OR `reset_stop_generation`
/// (ONLY for siblings discovered during this exact active reset whose pinned
/// `expected_runtime_config` matches `active_reset.expected_post_reset_config`
/// and `awaiting_predecessor_reset_retirement == true`), while enforcing
/// session, predecessor, intent, turn/operator-Stop/pause epochs, config/MCP,
/// and durable withdrawal fences.
pub(crate) fn wait_target_matches_active_predecessor_reset_locked(
    inner: &StateInner,
    record: &SessionRecord,
    target: &crate::delegations::WaitResumeDispatchTarget,
    active_reset: &ActiveWaitCarrierDedicatedReset,
    mid_reset: bool,
) -> bool {
    let session_id = record.session.id.as_str();
    if target.session_id != session_id
        || !target
            .same_batch_predecessors
            .iter()
            .any(|pred| pred == &active_reset.carrier_prompt_id)
        || target.active_turn_generation != active_reset.active_turn_generation
        || record.active_turn_generation != active_reset.active_turn_generation
        || record.runtime_stop_generation != active_reset.reset_stop_generation
        || target.operator_stop_generation != active_reset.operator_stop_generation
        || record.operator_stop_generation != active_reset.operator_stop_generation
        || target.pause_epoch != active_reset.pause_epoch
        || record.auto_dispatch_pause_epoch != active_reset.pause_epoch
    {
        return false;
    }
    let gen_and_config_provenance_ok = if target.awaiting_predecessor_reset_retirement {
        target.stop_generation == active_reset.reset_stop_generation
            && target.expected_runtime_config.as_ref()
                == Some(&active_reset.expected_post_reset_config)
    } else {
        target.stop_generation == active_reset.old_stop_generation
            && target
                .expected_runtime_config
                .as_ref()
                .is_none_or(|cfg| *cfg == active_reset.expected_post_reset_config)
    };
    if !gen_and_config_provenance_ok {
        return false;
    }
    let live_state_ok = if mid_reset {
        record.runtime_stop_in_progress
            && dedicated_reset_runtime_config_snapshot(record) == active_reset.pre_reset_config
    } else {
        !record.runtime_stop_in_progress
            && matches!(record.runtime, crate::session::SessionRuntime::None)
            && record.engram_mcp_installed.is_none()
            && dedicated_reset_runtime_config_snapshot(record)
                == active_reset.expected_post_reset_config
    };
    if !live_state_ok {
        return false;
    }
    // Separate retirement proof from dispatch right: a failed withdrawal
    // (including on dependencies outside `same_batch_predecessors`) permanently
    // disqualifies this sibling, while a still-pending withdrawal confirmation
    // does NOT block transferring the completed reset proof onto the existing
    // target (dispatch itself stays gated on `prompt_blocked_by_wait_withdrawal`
    // and `wait_withdrawal_predecessor_blocked` until confirmation completes).
    let withdrawal_failed = inner.prompt_failed_by_wait_withdrawal(session_id, &target.prompt_id)
        || inner.any_predecessor_has_failed_wait_withdrawal(
            session_id,
            &target.same_batch_predecessors,
        );
    if withdrawal_failed {
        return false;
    }
    record.queued_prompts.iter().any(|queued| {
        queued.pending_prompt.id == target.prompt_id
            && crate::prompt_queue::ordinary_queue_entry_is_runnable(record, queued)
            && crate::prompt_queue::receipted_prompt_intent(queued) == target.required_intent
    })
}

/// Atomically transfers the proven completed dedicated-reset stop generation
/// and post-retirement runtime configuration onto the single first eligible
/// linked sibling wait in `inner.wait_behind_predecessor_wakes` while still
/// holding the retirement `StateInner` lock. Never performs a bulk bump and
/// never accepts the old generation outside this proven reset transition.
pub(crate) fn promote_single_linked_wait_sibling_after_completed_reset_locked(
    inner: &mut StateInner,
    index: usize,
    active_reset: &ActiveWaitCarrierDedicatedReset,
) -> bool {
    let Some(record) = inner.sessions.get(index) else {
        return false;
    };
    if !inner.boot_queue_predecessors_ready_for_session(&record.session.id) {
        return false;
    }
    let fences_ok = record.active_turn_generation == active_reset.active_turn_generation
        && record.runtime_stop_generation == active_reset.reset_stop_generation
        && record.operator_stop_generation == active_reset.operator_stop_generation
        && record.auto_dispatch_pause_epoch == active_reset.pause_epoch
        && !crate::turn::ordinary_queue_dispatch_is_held(inner, record, false)
        && matches!(record.runtime, crate::session::SessionRuntime::None)
        && record.engram_mcp_installed.is_none()
        && dedicated_reset_runtime_config_snapshot(record)
            == active_reset.expected_post_reset_config;
    if !fences_ok {
        return false;
    }
    let candidate_id = record
        .queued_prompts
        .iter()
        .enumerate()
        .find_map(|(pos, queued)| {
            if !crate::prompt_queue::ordinary_queue_entry_is_runnable(record, queued) {
                return None;
            }
            let b_id = queued.pending_prompt.id.as_str();
            let b_target = inner.wait_behind_predecessor_wakes.get(b_id)?;
            if !wait_target_matches_active_predecessor_reset_locked(
                inner,
                record,
                b_target,
                active_reset,
                false,
            ) {
                return None;
            }
            // Ahead of B, every runnable predecessor must be either a
            // non-durability-held mailbox wake or the exact reset carrier A
            // itself (still queued on `continuation.is_ok()`).
            let predecessors_ok = record
                .queued_prompts
                .iter()
                .take(pos)
                .filter(|pred| crate::prompt_queue::ordinary_queue_entry_is_runnable(record, pred))
                .all(|pred| {
                    pred.pending_prompt.id == active_reset.carrier_prompt_id
                        || (pred.source.is_mailbox()
                            && !crate::prompt_queue::queued_prompt_held_for_durability(
                                record, pred,
                            ))
                });
            predecessors_ok.then(|| b_id.to_owned())
        });
    let Some(b_id) = candidate_id else {
        return false;
    };
    if let Some(b_target) = inner.wait_behind_predecessor_wakes.get_mut(&b_id) {
        b_target.stop_generation = active_reset.reset_stop_generation;
        b_target.expected_runtime_config = Some(active_reset.expected_post_reset_config.clone());
        b_target.awaiting_predecessor_reset_retirement = false;
        return true;
    }
    false
}

/// Cross-platform snapshot of the session's runtime configuration fields used
/// to confirm that a dedicated reset (or a sibling wait waiting on a late ACK
/// after a completed reset) never crosses a configuration change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DedicatedResetRuntimeConfig {
    serialized: Vec<u8>,
    engram_mcp_installed: Option<crate::state::EngramMcpInstalledDescriptor>,
}

impl DedicatedResetRuntimeConfig {
    /// Expected snapshot immediately after `clear_runtime()` retires the old
    /// worker (`engram_mcp_installed` cleared to `None`), preserving all
    /// original pre-reset session settings without re-reading current state.
    pub(crate) fn after_runtime_retirement(&self) -> Self {
        Self {
            serialized: self.serialized.clone(),
            engram_mcp_installed: None,
        }
    }
}

pub(crate) fn dedicated_reset_runtime_config_snapshot(
    record: &SessionRecord,
) -> DedicatedResetRuntimeConfig {
    let serialized = serde_json::to_vec(&json!({
        "agent": record.session.agent,
        "cwd": record.session.workdir,
        "model": record.session.model,
        "approvalPolicy": record.session.approval_policy,
        "reasoningEffort": record.session.reasoning_effort,
        "codexFastMode": record.session.codex_fast_mode,
        "sandboxMode": record.session.sandbox_mode,
        "claudeApproval": record.session.claude_approval_mode,
        "claudeEffort": record.session.claude_effort,
        "geminiApproval": record.session.gemini_approval_mode,
        "geminiReasoningRequested": record.session.gemini_reasoning.requested,
        "geminiReasoningInherited": record.session.gemini_reasoning.inherited,
        "kimiEffort": record.session.kimi_effort,
        "kimiApproval": record.session.kimi_approval_mode,
        "kimiMode": record.session.kimi_mode,
        "cursorMode": record.session.cursor_mode,
        "opencodeModel": record.session.opencode_model,
        "opencodeEffort": record.session.opencode_effort,
        "opencodeMode": record.session.opencode_mode,
        "opencodeApproval": record.session.opencode_approval_mode,
        "external": record.external_session_id,
    }))
    .expect("reset runtime config serializes");
    DedicatedResetRuntimeConfig {
        serialized,
        engram_mcp_installed: record.engram_mcp_installed.clone(),
    }
}

#[cfg(windows)]
fn dedicated_reset_context(record: &SessionRecord) -> (Vec<u8>, Option<String>) {
    let head = ordinary_queue_position(record)
        .map(|position| record.queued_prompts[position].pending_prompt.id.clone());
    let runtime = serde_json::to_vec(&json!({"agent":record.session.agent,
        "cwd":record.session.workdir,"model":record.session.model,
        "claudeApproval":record.session.claude_approval_mode,"claudeEffort":record.session.claude_effort,
        "geminiApproval":record.session.gemini_approval_mode,
        "geminiReasoningRequested":record.session.gemini_reasoning.requested,
        "geminiReasoningInherited":record.session.gemini_reasoning.inherited,
        "kimiEffort":record.session.kimi_effort,"kimiApproval":record.session.kimi_approval_mode,
        "kimiMode":record.session.kimi_mode,"cursorMode":record.session.cursor_mode,
        "opencodeModel":record.session.opencode_model,"opencodeEffort":record.session.opencode_effort,
        "opencodeMode":record.session.opencode_mode,"opencodeApproval":record.session.opencode_approval_mode,
        "external":record.external_session_id,
        "reset":record.runtime_reset_required,"turn":record.active_turn_generation}))
        .expect("reset context serializes");
    (runtime, head)
}

impl AppState {
    pub(crate) fn retry_retained_dedicated_cleanup(&self, session_id: &str) -> Result<()> {
        #[cfg(windows)]
        {
            let owners = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                let Some(index) = inner.find_session_index(session_id) else {
                    return Ok(());
                };
                let record = &inner.sessions[index];
                record
                    .retained_dedicated_owners
                    .iter()
                    .filter(|owner| !record.runtime.matches_runtime_token(&owner.token))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            for owner in owners {
                let outcome = owner.tree.terminate(&owner.process, owner.label);
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if let Some(index) = inner.find_session_index(session_id) {
                    inner.sessions[index]
                        .retained_dedicated_owners
                        .retain(|current| {
                            !(current.token == owner.token
                                && Arc::ptr_eq(&current.tree, &owner.tree)
                                && current.tree.is_confirmed())
                        });
                }
                outcome?;
            }
        }
        #[cfg(not(windows))]
        let _ = session_id;
        Ok(())
    }

    pub(crate) fn prepare_dedicated_runtime_reset_off_lock(
        &self,
        session_id: &str,
        model_refresh: bool,
    ) -> Result<()> {
        self.prepare_dedicated_runtime_reset_with_owner_off_lock(
            session_id,
            model_refresh,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .map(|_| ())
    }

    pub(crate) fn prepare_dedicated_runtime_reset_for_human_off_lock(
        &self,
        session_id: &str,
        target: HumanResetTarget<'_>,
        selected: Option<&mut HumanResumeOwner>,
    ) -> Result<()> {
        self.prepare_dedicated_runtime_reset_with_owner_off_lock(
            session_id,
            false,
            Some(target),
            selected,
            None,
            None,
            None,
            false,
        )
        .and_then(|prepared| match prepared {
            RuntimeResetPreparation::Ready => Ok(()),
            RuntimeResetPreparation::Held => Err(anyhow!(HumanPromptOwnerChanged)),
        })
    }

    pub(crate) fn prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock(
        &self,
        session_id: &str,
        owner: Option<&mut QueuedTurnOwner>,
        automatic_queue: Option<bool>,
        resume_intent: Option<QueuedResumeIntent>,
        allow_completed_reset_rebind: bool,
    ) -> Result<RuntimeResetPreparation> {
        self.prepare_dedicated_runtime_reset_with_owner_off_lock(
            session_id,
            false,
            None,
            None,
            owner,
            automatic_queue,
            resume_intent,
            allow_completed_reset_rebind,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_dedicated_runtime_reset_with_owner_off_lock(
        &self,
        session_id: &str,
        model_refresh: bool,
        human: Option<HumanResetTarget<'_>>,
        selected: Option<&mut HumanResumeOwner>,
        ordinary: Option<&mut QueuedTurnOwner>,
        ordinary_queue: Option<bool>,
        ordinary_resume: Option<QueuedResumeIntent>,
        allow_completed_reset_rebind: bool,
    ) -> Result<RuntimeResetPreparation> {
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            // A connection release wakes the ordinary drain; it does not
            // authorize crossing a pause, reset or another Stop owner.
            if ordinary_queue.is_some_and(|allow| {
                ordinary_queue_reset_is_held(&inner, session_id, ordinary.as_deref(), allow)
            }) {
                return Ok(RuntimeResetPreparation::Held);
            }
            if ordinary.as_ref().is_some_and(|owner| {
                inner.find_session_index(session_id).is_none_or(|index| {
                    !owner.matches_with_withdrawal_barriers(&inner, &inner.sessions[index])
                })
            }) {
                return Err(anyhow!(OrdinaryQueueOwnerChanged::before_reset(
                    "ordinary queue owner changed before runtime reset",
                )));
            }
            if selected.as_ref().is_some_and(|owner| {
                inner
                    .find_session_index(session_id)
                    .is_none_or(|index| !owner.matches(&inner.sessions[index]))
            }) {
                return Err(anyhow!(HumanPromptOwnerChanged));
            }
            if let Some(target) = human.as_ref() {
                require_human_runtime_reset_owner(
                    &inner,
                    session_id,
                    &self.server_instance_id,
                    target,
                )?;
            }
            // A locked Claude reset normally happens inside turn start. A
            // quarantined wait must settle against the old generation first.
            // Windows job trees still use their off-lock owner below.
            if let Some(index) = inner.find_session_index(session_id) {
                let record = &inner.sessions[index];
                if record.runtime_reset_required
                    && crate::prompt_queue::wait_delivery::quarantined_wait(record)
                    && !record.runtime_stop_in_progress
                    && !matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
                    && let crate::session::SessionRuntime::Claude(handle) = &record.runtime
                {
                    #[cfg(windows)]
                    let locked_reset = handle.process_tree.is_none();
                    #[cfg(not(windows))]
                    let locked_reset = true;
                    if locked_reset {
                        handle
                            .kill_for_locked_reset()
                            .context("failed to restart Claude session runtime")?;
                        return self
                            .retire_dedicated_reset_runtime_locked(inner, index, true, None);
                    }
                }
            }
        }
        self.retry_retained_dedicated_cleanup(session_id)?;
        #[cfg(test)]
        if let Some(hook) = TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| slot.borrow_mut().take()) {
            hook()?;
        }
        #[cfg(test)]
        let mut ordinary = ordinary;
        #[cfg(test)]
        if let Some(hook) = TEST_COMPLETE_ORDINARY_RESET_OWNER.with(|slot| slot.borrow_mut().take())
        {
            hook(ordinary.as_deref_mut())?;
        }
        #[cfg(not(windows))]
        {
            let _ = (model_refresh, ordinary_resume, allow_completed_reset_rebind);
            if ordinary_queue.is_none() {
                return Ok(RuntimeResetPreparation::Ready);
            }
            let inner = self.inner.lock().expect("state mutex poisoned");
            return Ok(
                if ordinary_queue.is_some_and(|allow| {
                    ordinary_queue_reset_is_held(&inner, session_id, ordinary.as_deref(), allow)
                }) {
                    RuntimeResetPreparation::Held
                } else {
                    RuntimeResetPreparation::Ready
                },
            );
        }
        #[cfg(windows)]
        {
            let mut ordinary = ordinary;
            let captured = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if ordinary_queue.is_some_and(|allow| {
                    ordinary_queue_reset_is_held(&inner, session_id, ordinary.as_deref(), allow)
                }) {
                    return Ok(RuntimeResetPreparation::Held);
                }
                if ordinary.as_ref().is_some_and(|owner| {
                    inner.find_session_index(session_id).is_none_or(|index| {
                        !owner.matches_with_withdrawal_barriers(&inner, &inner.sessions[index])
                    })
                }) {
                    return Err(anyhow!(OrdinaryQueueOwnerChanged::before_reset(
                        "ordinary queue owner changed before runtime reset",
                    )));
                }
                if selected.as_ref().is_some_and(|owner| {
                    inner
                        .find_session_index(session_id)
                        .is_none_or(|index| !owner.matches(&inner.sessions[index]))
                }) {
                    return Err(anyhow!(HumanPromptOwnerChanged));
                }
                if let Some(target) = human.as_ref() {
                    require_human_runtime_reset_owner(
                        &inner,
                        session_id,
                        &self.server_instance_id,
                        target,
                    )?;
                }
                let Some(index) = inner.find_session_index(session_id) else {
                    return Ok(RuntimeResetPreparation::Ready);
                };
                let record = &mut inner.sessions[index];
                let refresh_restarts = model_refresh
                    && matches!(
                        record.session.agent,
                        Agent::Claude | Agent::OpenCode | Agent::Kimi
                    );
                if !(record.runtime_reset_required || refresh_restarts)
                    || matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
                {
                    return Ok(RuntimeResetPreparation::Ready);
                }
                if record.runtime_stop_in_progress {
                    bail!("session is stopping");
                }
                let Some((tree, process, label)) = record.runtime.dedicated_tree_owner() else {
                    return Ok(RuntimeResetPreparation::Ready);
                };
                let token = record
                    .runtime
                    .runtime_token()
                    .expect("dedicated runtime token");
                let retry = if let Some(detail) = tree.cleanup_failure() {
                    // Persistence recovery and continuation drains also
                    // bypass a pause. Neither is a new operator action.
                    let explicit = human.as_ref().is_some_and(|target| {
                        target.explicit
                            && (target.intake.is_some()
                                || selected
                                    .as_ref()
                                    .is_none_or(|choice| choice.operator_selected))
                    }) || matches!(
                        ordinary_resume,
                        Some(QueuedResumeIntent::HumanSend(_) | QueuedResumeIntent::HumanResume)
                    );
                    let Some(failed) = record
                        .revoked_wait_retry(&token)
                        .filter(|_| explicit && !model_refresh)
                    else {
                        bail!("{detail}; Stop must finish cleanup before reset");
                    };
                    Some((failed, Uuid::new_v4()))
                } else {
                    None
                };
                let context = dedicated_reset_context(record);
                let installed = record.engram_mcp_installed.clone();
                let human_resume = human
                    .as_ref()
                    .and_then(|target| capture_human_reset_resume(record, target.prompt_id));
                let pre_reset_config = dedicated_reset_runtime_config_snapshot(record);
                let generation =
                    record.claim_runtime_stop(RuntimeStopOwnerKind::DedicatedReset, token.clone());
                if allow_completed_reset_rebind
                    && let Some(owner) = ordinary.as_deref()
                    && let Some(carrier_id) = owner
                        .required_queued_prompt
                        .as_ref()
                        .map(|(id, _)| id.as_str())
                        .or_else(|| {
                            record
                                .prompt_deliveries
                                .get(&owner.prompt_id)
                                .and_then(|d| d.wait_resume.as_ref())
                                .map(|_| owner.prompt_id.as_str())
                        })
                {
                    record.active_wait_carrier_dedicated_reset =
                        Some(ActiveWaitCarrierDedicatedReset {
                            carrier_prompt_id: carrier_id.to_owned(),
                            active_turn_generation: owner.active_turn_generation,
                            old_stop_generation: owner.stop_generation,
                            reset_stop_generation: generation,
                            operator_stop_generation: record.operator_stop_generation,
                            pause_epoch: owner.pause_epoch,
                            expected_post_reset_config: pre_reset_config.after_runtime_retirement(),
                            pre_reset_config: pre_reset_config.clone(),
                        });
                }
                (
                    tree,
                    process,
                    label,
                    token,
                    context,
                    installed,
                    pre_reset_config,
                    generation,
                    human_resume,
                    retry,
                )
            };
            let (
                tree,
                process,
                label,
                token,
                context,
                installed,
                pre_reset_config,
                generation,
                human_resume,
                retry,
            ) = captured;
            let outcome = if retry.is_some() {
                tree.terminate_owned(
                    label,
                    |_| kill_child_process(&process, label),
                    true,
                    || {},
                    retry,
                )
            } else {
                tree.terminate(&process, label)
            };
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return outcome.map(|_| RuntimeResetPreparation::Ready);
            };
            let record = &mut inner.sessions[index];
            if !record.runtime.matches_runtime_token(&token)
                || !record.runtime_stop_is_owned_by(
                    RuntimeStopOwnerKind::DedicatedReset,
                    &token,
                    generation,
                )
            {
                return Err(anyhow!("dedicated reset no longer owns the runtime"));
            }
            let current = dedicated_reset_context(record);
            let same_runtime = current.0 == context.0 && record.engram_mcp_installed == installed;
            let same_context = same_runtime && current.1 == context.1;
            // Keep the complete comparison for transfer to a successor.
            // The narrower proof permits retirement only, after this exact
            // job retry succeeded. The changed-context path below never
            // transfers a queue owner or starts another turn.
            let retry_current = same_runtime
                && retry.is_some_and(|(failed, _)| {
                    record.revoked_wait_proof(&token).is_some_and(|proof| {
                        proof.failed_attempt == failed
                            && proof.generation.wrapping_add(1).max(1) == generation
                            && (same_context
                                || (outcome.is_ok()
                                    && tree.is_confirmed()
                                    && context.1.is_some()
                                    && proof.canceled_head == context.1))
                    })
                })
                && record
                    .runtime
                    .dedicated_tree_owner()
                    .is_some_and(|(job, child, _)| {
                        Arc::ptr_eq(&job, &tree) && Arc::ptr_eq(&child, &process)
                    });
            let active_carrier_reset = record.active_wait_carrier_dedicated_reset.clone();
            record.clear_runtime_stop();
            if retry.is_some() && (!retry_current || !tree.is_confirmed()) {
                // A failed retry retains the FIFO barrier. Only the attempt
                // we just claimed may renew this narrow exception to Stop.
                if retry_current && tree.failed_attempt() == retry.map(|(_, next)| next) {
                    record.remember_revoked_wait_cleanup();
                }
                discard_deferred_stop_callbacks(record);
                record.pause_auto_dispatch(QueuePauseReason::now(
                    QueuePauseCause::RuntimeResetFailed,
                ));
                inner.stamp_session_at_index(index);
                self.commit_locked(&mut inner)?;
                outcome?;
                bail!("revoked runtime reset context changed; Stop must finish cleanup");
            }
            if let Err(error) = outcome {
                record.pause_auto_dispatch(QueuePauseReason::now(
                    QueuePauseCause::RuntimeResetFailed,
                ));
                inner.stamp_session_at_index(index);
                self.commit_locked(&mut inner)?;
                let callbacks = std::mem::take(&mut inner.sessions[index].deferred_stop_callbacks);
                drop(inner);
                self.replay_deferred_runtime_stop_callbacks(session_id, &token, callbacks);
                let _ = self.handle_runtime_exit_if_matches(session_id, &token, None);
                return Err(error);
            }
            // Confirmed cleanup still owns the quarantined turn even when
            // a concurrent edit or cancellation invalidates the next Send.
            let retiring_wait = crate::prompt_queue::wait_delivery::quarantined_wait(record);
            let accepted_human_send =
                matches!(ordinary_resume, Some(QueuedResumeIntent::HumanSend(_)))
                    || human.as_ref().is_some_and(|target| target.intake.is_some());
            if !same_context {
                // Only callers that actually consume `completed_reset_stop_generation`
                // may retire the confirmed old runtime without pausing when the
                // runtime configuration still matches and only the queue head changed.
                // Plain automatic drains keep cleanup and a visible, resumable
                // `RuntimeResetFailed` pause.
                if allow_completed_reset_rebind
                    && same_runtime
                    && ordinary.is_some()
                    && human.is_none()
                    && selected.is_none()
                    && !accepted_human_send
                    && !retiring_wait
                    && !record.runtime_stop_in_progress
                    && record.runtime_stop_generation == generation
                {
                    let transferred_displaced_wait = ordinary.as_deref().and_then(|owner| {
                        transfer_intact_displaced_wait_after_leading_mail_change(
                            &mut inner,
                            index,
                            same_runtime,
                            generation,
                            owner,
                        )
                    });
                    let prepared = self.retire_dedicated_reset_runtime_locked(
                        inner,
                        index,
                        true,
                        active_carrier_reset.as_ref(),
                    )?;
                    if !matches!(prepared, RuntimeResetPreparation::Ready) {
                        return Ok(prepared);
                    }
                    let transferred_displaced_wait =
                        transferred_displaced_wait.map(|mut nested| {
                            let post_reset_config = active_carrier_reset
                                .as_ref()
                                .map(|active_reset| active_reset.expected_post_reset_config.clone())
                                .unwrap_or_else(|| pre_reset_config.after_runtime_retirement());
                            nested.expected_runtime_config = Some(post_reset_config);
                            nested
                        });
                    return Err(anyhow!(
                        OrdinaryQueueOwnerChanged::after_completed_reset_with_displaced_wait(
                            "ordinary queue owner changed during runtime reset",
                            Some(generation),
                            transferred_displaced_wait,
                        )
                    ));
                }
                record.pause_auto_dispatch(QueuePauseReason::now(
                    QueuePauseCause::RuntimeResetFailed,
                ));
                inner.stamp_session_at_index(index);
                if accepted_human_send || retiring_wait {
                    // Cleanup confirmed the old runtime is gone. Retire its
                    // token before the Send reports the changed configuration,
                    // so a late exit cannot overwrite that failure or its pause.
                    self.retire_dedicated_reset_runtime_locked(inner, index, false, None)?;
                    return Err(anyhow!("dedicated reset configuration changed"));
                }
                self.commit_locked(&mut inner)?;
                return Err(anyhow!(
                    "dedicated reset configuration changed; callbacks retained for exact retry"
                ));
            }
            if human_resume
                .as_ref()
                .is_some_and(|saved| !transfer_human_reset_resume(record, saved, generation))
            {
                record.pause_auto_dispatch(QueuePauseReason::now(
                    QueuePauseCause::RuntimeResetFailed,
                ));
                inner.stamp_session_at_index(index);
                if accepted_human_send || retiring_wait {
                    self.retire_dedicated_reset_runtime_locked(inner, index, false, None)?;
                } else {
                    self.commit_locked(&mut inner)?;
                }
                return Err(anyhow!(
                    "the exact human receipt or choice changed during dedicated reset"
                ));
            }
            let had_ordinary = ordinary.is_some();
            let had_selected = selected.is_some();
            let continuation = transfer_dedicated_reset_queue_owners(
                &mut inner,
                index,
                same_runtime,
                generation,
                selected,
                ordinary.as_deref_mut(),
            );
            let owner_changed_after_reset = continuation.as_ref().is_err_and(|error| {
                error
                    .downcast_ref::<OrdinaryQueueOwnerChanged>()
                    .is_some_and(|changed| changed.completed_reset_stop_generation.is_some())
            }) && same_runtime
                && had_ordinary
                && human.is_none()
                && !had_selected
                && !accepted_human_send
                && !retiring_wait;
            let retire_for_rebind = allow_completed_reset_rebind && owner_changed_after_reset;
            if continuation.is_ok() || accepted_human_send || retiring_wait || retire_for_rebind {
                let reset_applied = continuation.is_ok() || retire_for_rebind;
                let sibling_reset = (reset_applied && same_runtime)
                    .then_some(active_carrier_reset.as_ref())
                    .flatten();
                let transferred_displaced_wait = if retire_for_rebind {
                    ordinary.as_deref().and_then(|owner| {
                        transfer_intact_displaced_wait_after_leading_mail_change(
                            &mut inner,
                            index,
                            same_runtime,
                            generation,
                            owner,
                        )
                    })
                } else {
                    None
                };
                // Cancellation or in-place mailbox rewrite revokes the old head
                // owner. The confirmed cleanup still owns retirement of this
                // exact runtime token.
                let prepared = self.retire_dedicated_reset_runtime_locked(
                    inner,
                    index,
                    reset_applied,
                    sibling_reset,
                )?;
                if continuation.is_ok()
                    && same_runtime
                    && let Some(owner) = ordinary
                {
                    let post_reset_config = sibling_reset
                        .map(|active_reset| active_reset.expected_post_reset_config.clone())
                        .unwrap_or_else(|| pre_reset_config.after_runtime_retirement());
                    owner.expected_runtime_config = Some(post_reset_config.clone());
                    if let Some(nested) = owner.displaced_receipted_wait_owner.as_deref_mut() {
                        nested.expected_runtime_config = Some(post_reset_config);
                    }
                }
                if retire_for_rebind {
                    if !matches!(prepared, RuntimeResetPreparation::Ready) {
                        return Ok(prepared);
                    }
                    if let Some(mut nested) = transferred_displaced_wait {
                        let post_reset_config = sibling_reset
                            .map(|active_reset| active_reset.expected_post_reset_config.clone())
                            .unwrap_or_else(|| pre_reset_config.after_runtime_retirement());
                        nested.expected_runtime_config = Some(post_reset_config);
                        return Err(anyhow!(
                            OrdinaryQueueOwnerChanged::after_completed_reset_with_displaced_wait(
                                "ordinary queue owner changed during runtime reset",
                                Some(generation),
                                Some(nested),
                            )
                        ));
                    }
                }
                continuation?;
                return Ok(prepared);
            }
            if owner_changed_after_reset {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("locked reset owner");
                record.pause_auto_dispatch(QueuePauseReason::now(
                    QueuePauseCause::RuntimeResetFailed,
                ));
                inner.stamp_session_at_index(index);
                self.commit_locked(&mut inner)?;
            }
            continuation?;
            Ok(RuntimeResetPreparation::Ready)
        }
    }

    fn retire_dedicated_reset_runtime_locked(
        &self,
        mut inner: crate::state::StateMutexGuard<'_, StateInner>,
        index: usize,
        reset_applied: bool,
        active_carrier_reset: Option<&ActiveWaitCarrierDedicatedReset>,
    ) -> Result<RuntimeResetPreparation> {
        let record = inner
            .session_mut_by_index(index)
            .expect("locked reset owner");
        let quarantined_wait = crate::prompt_queue::wait_delivery::quarantined_wait(record);
        let ending_turn = record.active_turn_generation;
        record.clear_runtime();
        if reset_applied {
            record.clear_runtime_reset();
        } else if quarantined_wait {
            // The exact job is gone, but a changed queue owner prevented
            // applying the reset. Keep that obligation for the next Send.
            record.engram_mcp_runtime_quarantined = false;
        }
        clear_all_pending_requests(record);
        // Keep the quarantined receipt and retirement in one write. Other
        // dedicated resets preserve the separate retirement commit.
        if !quarantined_wait {
            self.commit_locked(&mut inner)?;
        }
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let session_id = record.session.id.clone();
        let discarded = discard_deferred_stop_callbacks(record);
        let settled = settle_retired_runtime_attempt(record, ending_turn);
        let replacement = Self::restore_refused_wait_locked(&mut inner, index);
        if settled || discarded || quarantined_wait || replacement.is_some() {
            if let Err(error) = self.commit_locked(&mut inner) {
                if let Some(id) = &replacement {
                    crate::prompt_queue::wait_delivery::fail_row_commit(
                        &mut inner.sessions[index],
                        id,
                        &error,
                    );
                    self.publish_state_locked(&inner);
                }
                if quarantined_wait || replacement.is_some() {
                    return Err(error);
                }
                eprintln!(
                    "prompt delivery> failed to persist the receipts settled by the reset of `{session_id}`: {error:#}"
                );
            }
            if replacement.is_none()
                && reset_applied
                && let Some(active_reset) = active_carrier_reset
            {
                promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    active_reset,
                );
            }
            drop(inner);
            if let Some(id) = replacement {
                self.request_queued_prompt_durability(&session_id, &id);
                return Ok(RuntimeResetPreparation::Held);
            }
            return Ok(RuntimeResetPreparation::Ready);
        }
        if reset_applied && let Some(active_reset) = active_carrier_reset {
            promote_single_linked_wait_sibling_after_completed_reset_locked(
                &mut inner,
                index,
                active_reset,
            );
        }
        Ok(RuntimeResetPreparation::Ready)
    }
}

#[cfg(any(windows, test))]
pub(crate) fn transfer_dedicated_reset_queue_owners(
    inner: &mut StateInner,
    index: usize,
    same_runtime: bool,
    generation: u64,
    selected: Option<&mut HumanResumeOwner>,
    ordinary: Option<&mut QueuedTurnOwner>,
) -> Result<()> {
    if let Some(owner) = selected {
        let record = &inner.sessions[index];
        // The receipt's own transfer and exact runtime ownership prove the
        // only allowed Stop transition.
        if let Some(resume) = owner.queue.receipt_resume.as_mut() {
            resume.stop_generation = generation;
        }
        if !owner.matches_with_stop(record, generation) {
            return Err(anyhow!(HumanPromptOwnerChanged));
        }
        owner.stop_generation = generation;
    }
    if let Some(owner) = ordinary {
        let mut transferred = owner.clone();
        let mut transferred_attempt_rollback: Option<(String, u64)> = None;
        if let Some(nested) = transferred.displaced_receipted_wait_owner.as_deref_mut() {
            let displaced_preconditions_ok = same_runtime
                && !owner.has_wait_release()
                && owner
                    .required_queued_prompt
                    .as_ref()
                    .is_some_and(|(id, intent)| {
                        *id == nested.prompt_id && *intent == nested.intent
                    })
                && nested.withdrawal_barriers_clear(inner, &inner.sessions[index], true)
                && owner.withdrawal_barriers_clear(inner, &inner.sessions[index], false);
            if displaced_preconditions_ok
                && let Some(prev_gen) =
                    crate::prompt_queue::wait_delivery::transfer_dedicated_reset_attempt_activation(
                        &mut inner.sessions[index],
                        nested,
                        generation,
                        crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DisplacedByMailbox,
                    )
            {
                transferred_attempt_rollback = Some((nested.prompt_id.clone(), prev_gen));
                nested.stop_generation = generation;
            }
        } else if same_runtime
            && owner.withdrawal_barriers_clear(inner, &inner.sessions[index], false)
            && let Some(prev_gen) =
                crate::prompt_queue::wait_delivery::transfer_dedicated_reset_attempt_activation(
                    &mut inner.sessions[index],
                    owner,
                    generation,
                    crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DirectHead,
                )
        {
            transferred_attempt_rollback = Some((owner.prompt_id.clone(), prev_gen));
        }
        transferred.stop_generation = generation;
        let mut probe = transferred.clone();
        probe.receipt_resume = None;
        let probe_ok = probe.matches_with_withdrawal_barriers(inner, &inner.sessions[index]);
        if !probe_ok {
            if let Some((rollback_prompt_id, prev_gen)) = transferred_attempt_rollback {
                crate::prompt_queue::wait_delivery::restore_dedicated_reset_attempt_activation(
                    &mut inner.sessions[index],
                    &rollback_prompt_id,
                    prev_gen,
                );
            }
            let record = &inner.sessions[index];
            return Err(anyhow!(OrdinaryQueueOwnerChanged::after_completed_reset(
                "ordinary queue owner changed during runtime reset",
                (record.runtime_stop_generation == generation && !record.runtime_stop_in_progress)
                    .then_some(generation),
            )));
        }
        let mut previous_delivery_resume = None;
        if let Some(resume) = &mut transferred.receipt_resume {
            let Some(delivery) = inner.sessions[index]
                .prompt_deliveries
                .get_mut(&owner.prompt_id)
                .filter(|delivery| {
                    delivery.resume == owner.receipt_resume
                        && delivery.write_ahead == resume.write_ahead
                        && delivery.turn_generation.is_none()
                        && delivery.write_ahead_acknowledged
                })
            else {
                if let Some((rollback_prompt_id, prev_gen)) = transferred_attempt_rollback {
                    crate::prompt_queue::wait_delivery::restore_dedicated_reset_attempt_activation(
                        &mut inner.sessions[index],
                        &rollback_prompt_id,
                        prev_gen,
                    );
                }
                bail!("ordinary delivery receipt changed during runtime reset");
            };
            previous_delivery_resume = Some(delivery.resume.clone());
            resume.stop_generation = generation;
            delivery.resume = Some(resume.clone());
        }
        let transferred_ok =
            transferred.matches_with_withdrawal_barriers(inner, &inner.sessions[index]);
        if !transferred_ok {
            if let Some(prev_resume) = previous_delivery_resume
                && let Some(delivery) = inner.sessions[index]
                    .prompt_deliveries
                    .get_mut(&owner.prompt_id)
            {
                delivery.resume = prev_resume;
            }
            if let Some((rollback_prompt_id, prev_gen)) = transferred_attempt_rollback {
                crate::prompt_queue::wait_delivery::restore_dedicated_reset_attempt_activation(
                    &mut inner.sessions[index],
                    &rollback_prompt_id,
                    prev_gen,
                );
            }
            let record = &inner.sessions[index];
            return Err(anyhow!(OrdinaryQueueOwnerChanged::after_completed_reset(
                "ordinary queue owner changed during runtime reset",
                (record.runtime_stop_generation == generation && !record.runtime_stop_in_progress)
                    .then_some(generation),
            )));
        }
        *owner = transferred;
    }
    Ok(())
}

/// Transfers ONLY the intact nested displaced receipted-wait owner `A` and its
/// live `attempt_activation` by one step under the confirmed `DedicatedReset`
/// retirement lock when a rebindable reset failed solely because the leading
/// mailbox head changed (in-place ACK rewrite OR mailbox deletion). Never
/// promotes the stale outer mailbox owner; rolls back `A`'s live activation by
/// `A`'s own ID on any validation failure without rolling back Stop or
/// reopening a closed release.
#[cfg(any(windows, test))]
pub(crate) fn transfer_intact_displaced_wait_after_leading_mail_change(
    inner: &mut StateInner,
    index: usize,
    same_runtime: bool,
    generation: u64,
    outer_owner: &QueuedTurnOwner,
) -> Option<Box<QueuedTurnOwner>> {
    let nested = outer_owner.displaced_receipted_wait_owner.as_deref()?;
    if !same_runtime
        || outer_owner.has_wait_release()
        || outer_owner.receipt_resume.is_some()
        || outer_owner.prompt_id == nested.prompt_id
        || outer_owner
            .required_queued_prompt
            .as_ref()
            .is_none_or(|(id, intent)| *id != nested.prompt_id || *intent != nested.intent)
    {
        return None;
    }
    let position = {
        let record = &inner.sessions[index];
        if record.active_turn_generation != outer_owner.active_turn_generation
            || record.runtime_stop_generation != generation
            || record.runtime_stop_in_progress
            || record.orchestrator_auto_dispatch_blocked
            || outer_owner.stop_generation.wrapping_add(1).max(1) != generation
            || outer_owner
                .operator_stop_generation
                .is_some_and(|expected| record.operator_stop_generation != expected)
            || record.auto_dispatch_pause_epoch != outer_owner.pause_epoch
            || outer_owner
                .required_status
                .is_some_and(|status| record.session.status != status)
            || outer_owner
                .expected_runtime_config
                .as_ref()
                .is_some_and(|expected| {
                    *expected != dedicated_reset_runtime_config_snapshot(record)
                })
            || !nested.withdrawal_barriers_clear(inner, record, true)
            || !outer_owner.withdrawal_barriers_clear(inner, record, false)
        {
            return None;
        }
        let head_pos = ordinary_queue_position(record)?;
        let head = record.queued_prompts.get(head_pos)?;
        let leading_head_changed = head.pending_prompt.id != outer_owner.prompt_id
            || crate::prompt_queue::receipted_prompt_intent(head) != outer_owner.intent
            || head.promoted_message_index != outer_owner.promoted_message_index;
        if !leading_head_changed {
            return None;
        }
        if head.pending_prompt.id == nested.prompt_id {
            crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DirectHeadAfterMailRemoval
        } else if head.source.is_mailbox()
            && !crate::prompt_queue::queued_prompt_held_for_durability(record, head)
        {
            crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DisplacedByMailbox
        } else {
            return None;
        }
    };
    let mut transferred_nested = nested.clone();
    let prev_gen = crate::prompt_queue::wait_delivery::transfer_dedicated_reset_attempt_activation(
        &mut inner.sessions[index],
        &transferred_nested,
        generation,
        position,
    )?;
    transferred_nested.stop_generation = generation;
    let matched = match position {
        crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DirectHeadAfterMailRemoval => {
            transferred_nested.matches_with_withdrawal_barriers(inner, &inner.sessions[index])
        }
        crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DisplacedByMailbox => {
            transferred_nested
                .matches_displaced_by_mailbox_with_withdrawal_barriers(inner, &inner.sessions[index])
        }
        crate::prompt_queue::wait_delivery::DedicatedResetAttemptPosition::DirectHead => false,
    };
    if !matched {
        crate::prompt_queue::wait_delivery::restore_dedicated_reset_attempt_activation(
            &mut inner.sessions[index],
            &transferred_nested.prompt_id,
            prev_gen,
        );
        return None;
    }
    Some(Box::new(transferred_nested))
}
