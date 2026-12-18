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
#[cfg(windows)]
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
#[cfg(windows)]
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
            || owner.is_some_and(|owner| !owner.matches(record))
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
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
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

#[cfg(windows)]
fn dedicated_reset_context(record: &SessionRecord) -> (Vec<u8>, Option<String>) {
    let head = ordinary_queue_position(record)
        .map(|position| record.queued_prompts[position].pending_prompt.id.clone());
    let runtime = serde_json::to_vec(&json!({"agent":record.session.agent,
        "cwd":record.session.workdir,"model":record.session.model,
        "claudeApproval":record.session.claude_approval_mode,"claudeEffort":record.session.claude_effort,
        "geminiApproval":record.session.gemini_approval_mode,"cursorMode":record.session.cursor_mode,
        "opencodeModel":record.session.opencode_model,"opencodeEffort":record.session.opencode_effort,
        "opencodeMode":record.session.opencode_mode,"external":record.external_session_id,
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
    ) -> Result<RuntimeResetPreparation> {
        self.prepare_dedicated_runtime_reset_with_owner_off_lock(
            session_id,
            false,
            None,
            None,
            owner,
            automatic_queue,
            resume_intent,
        )
    }

    fn prepare_dedicated_runtime_reset_with_owner_off_lock(
        &self,
        session_id: &str,
        model_refresh: bool,
        human: Option<HumanResetTarget<'_>>,
        selected: Option<&mut HumanResumeOwner>,
        ordinary: Option<&mut QueuedTurnOwner>,
        ordinary_queue: Option<bool>,
        ordinary_resume: Option<QueuedResumeIntent>,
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
                inner
                    .find_session_index(session_id)
                    .is_none_or(|index| !owner.matches(&inner.sessions[index]))
            }) {
                bail!("ordinary queue owner changed before runtime reset");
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
                        return self.retire_dedicated_reset_runtime_locked(inner, index, true);
                    }
                }
            }
        }
        self.retry_retained_dedicated_cleanup(session_id)?;
        #[cfg(not(windows))]
        {
            let _ = (model_refresh, ordinary_resume);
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
            let captured = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if ordinary_queue.is_some_and(|allow| {
                    ordinary_queue_reset_is_held(&inner, session_id, ordinary.as_deref(), allow)
                }) {
                    return Ok(RuntimeResetPreparation::Held);
                }
                if ordinary.as_ref().is_some_and(|owner| {
                    inner
                        .find_session_index(session_id)
                        .is_none_or(|index| !owner.matches(&inner.sessions[index]))
                }) {
                    bail!("ordinary queue owner changed before runtime reset");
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
                let generation =
                    record.claim_runtime_stop(RuntimeStopOwnerKind::DedicatedReset, token.clone());
                (
                    tree,
                    process,
                    label,
                    token,
                    context,
                    installed,
                    generation,
                    human_resume,
                    retry,
                )
            };
            let (tree, process, label, token, context, installed, generation, human_resume, retry) =
                captured;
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
                record.pause_auto_dispatch(QueuePauseReason::now(
                    QueuePauseCause::RuntimeResetFailed,
                ));
                inner.stamp_session_at_index(index);
                if accepted_human_send || retiring_wait {
                    // Cleanup confirmed the old runtime is gone. Retire its
                    // token before the Send reports the changed configuration,
                    // so a late exit cannot overwrite that failure or its pause.
                    self.retire_dedicated_reset_runtime_locked(inner, index, false)?;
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
                    self.retire_dedicated_reset_runtime_locked(inner, index, false)?;
                } else {
                    self.commit_locked(&mut inner)?;
                }
                return Err(anyhow!(
                    "the exact human receipt or choice changed during dedicated reset"
                ));
            }
            let continuation =
                transfer_dedicated_reset_queue_owners(record, generation, selected, ordinary);
            if continuation.is_ok() || accepted_human_send || retiring_wait {
                // Cancellation revokes the Send's queue owner. The confirmed
                // cleanup still owns retirement of this exact runtime token.
                let prepared =
                    self.retire_dedicated_reset_runtime_locked(inner, index, continuation.is_ok())?;
                continuation?;
                return Ok(prepared);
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
            drop(inner);
            if let Some(id) = replacement {
                self.request_queued_prompt_durability(&session_id, &id);
                return Ok(RuntimeResetPreparation::Held);
            }
        }
        Ok(RuntimeResetPreparation::Ready)
    }
}

#[cfg(windows)]
fn transfer_dedicated_reset_queue_owners(
    record: &mut SessionRecord,
    generation: u64,
    selected: Option<&mut HumanResumeOwner>,
    ordinary: Option<&mut QueuedTurnOwner>,
) -> Result<()> {
    if let Some(owner) = selected {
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
        transferred.stop_generation = generation;
        let mut probe = transferred.clone();
        probe.receipt_resume = None;
        if !probe.matches(record) {
            bail!("ordinary queue owner changed during runtime reset");
        }
        if let Some(resume) = &mut transferred.receipt_resume {
            let Some(delivery) =
                record
                    .prompt_deliveries
                    .get_mut(&owner.prompt_id)
                    .filter(|delivery| {
                        delivery.resume == owner.receipt_resume
                            && delivery.write_ahead == resume.write_ahead
                            && delivery.turn_generation.is_none()
                            && delivery.write_ahead_acknowledged
                    })
            else {
                bail!("ordinary delivery receipt changed during runtime reset");
            };
            resume.stop_generation = generation;
            delivery.resume = Some(resume.clone());
        }
        if !transferred.matches(record) {
            bail!("ordinary queue owner changed during runtime reset");
        }
        *owner = transferred;
    }
    Ok(())
}
