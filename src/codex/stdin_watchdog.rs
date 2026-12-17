// Writes to the app-server's stdin, watched: the writer that records each
// write and flush with its context and budget, and the watchdog that
// warns about a slow one and ends the runtime when one outlasts its
// budget. New file, split from codex.rs.

use crate::codex::events::shared_codex_trace_enabled;
use crate::codex::owned_server::{end_owned_codex_server, is_unfinished_owned_codex_server};
use crate::runtime::CodexRuntimeCommand;
use crate::session::kill_child_process;
use crate::state::AppState;
use anyhow::{Context, Result};
use shared_child::SharedChild;
use std::io::Write;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Spawns shared Codex runtime.
pub(crate) const SHARED_CODEX_STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const SHARED_CODEX_STDIN_WARNING_AFTER: Duration = Duration::from_secs(10);
const SHARED_CODEX_STDIN_STOP_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const SHARED_CODEX_STDIN_WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(250);

// The interrupt backstop runs after an explicit Stop and retains its own budget.
// Every ordinary write/flush keeps the instant captured by its activity guard.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SharedCodexStdinBudget {
    Ordinary,
    StopEscalation,
}

impl SharedCodexStdinBudget {
    pub(crate) fn limit(self, ordinary_timeout: Duration) -> Duration {
        match self {
            Self::Ordinary => ordinary_timeout,
            Self::StopEscalation => ordinary_timeout.min(SHARED_CODEX_STDIN_STOP_TIMEOUT),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SharedCodexStdinActivity {
    pub(crate) operation: &'static str,
    pub(crate) context: String,
    pub(crate) started_at: std::time::Instant,
    pub(crate) budget: SharedCodexStdinBudget,
    pub(crate) warned: bool,
    pub(crate) timed_out: bool,
}

pub(crate) type SharedCodexStdinActivityState = Arc<Mutex<Option<SharedCodexStdinActivity>>>;
pub(crate) type SharedCodexStdinContextState = Arc<Mutex<String>>;

struct SharedCodexStdinActivityGuard<'a> {
    activity: &'a SharedCodexStdinActivityState,
}

impl<'a> SharedCodexStdinActivityGuard<'a> {
    fn new(
        activity: &'a SharedCodexStdinActivityState,
        operation: &'static str,
        context: String,
        budget: SharedCodexStdinBudget,
    ) -> SharedCodexStdinActivityGuard<'a> {
        *activity
            .lock()
            .expect("shared Codex stdin activity mutex poisoned") =
            Some(SharedCodexStdinActivity {
                operation,
                context,
                started_at: std::time::Instant::now(),
                budget,
                warned: false,
                timed_out: false,
            });
        SharedCodexStdinActivityGuard { activity }
    }
}

impl Drop for SharedCodexStdinActivityGuard<'_> {
    fn drop(&mut self) {
        *self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

pub(crate) struct SharedCodexWatchedWriter<W> {
    pub(crate) inner: W,
    pub(crate) activity: SharedCodexStdinActivityState,
    pub(crate) context: SharedCodexStdinContextState,
    pub(crate) budget: SharedCodexStdinBudget,
}

impl<W> SharedCodexWatchedWriter<W> {
    pub(crate) fn new(inner: W, activity: SharedCodexStdinActivityState) -> Self {
        SharedCodexWatchedWriter {
            inner,
            activity,
            context: Arc::new(Mutex::new("idle".to_owned())),
            budget: SharedCodexStdinBudget::Ordinary,
        }
    }

    pub(crate) fn set_command_budget(&mut self, command: &CodexRuntimeCommand) {
        self.budget = match command {
            CodexRuntimeCommand::InterruptTurn { .. } => SharedCodexStdinBudget::StopEscalation,
            _ => SharedCodexStdinBudget::Ordinary,
        };
    }

    pub(crate) fn set_activity_context(&mut self, context: impl Into<String>) {
        *self
            .context
            .lock()
            .expect("shared Codex stdin context mutex poisoned") = context.into();
    }

    pub(super) fn activity_context(&self) -> SharedCodexStdinContextState {
        self.context.clone()
    }
}

impl<W: Write> Write for SharedCodexWatchedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let context = self
            .context
            .lock()
            .expect("shared Codex stdin context mutex poisoned")
            .clone();
        let _guard =
            SharedCodexStdinActivityGuard::new(&self.activity, "write", context, self.budget);
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let context = self
            .context
            .lock()
            .expect("shared Codex stdin context mutex poisoned")
            .clone();
        let _guard =
            SharedCodexStdinActivityGuard::new(&self.activity, "flush", context, self.budget);
        self.inner.flush()
    }
}

pub(crate) fn set_shared_codex_writer_context(
    context: Option<&SharedCodexStdinContextState>,
    value: impl Into<String>,
) {
    if let Some(context) = context {
        *context
            .lock()
            .expect("shared Codex stdin context mutex poisoned") = value.into();
    }
}

fn shared_codex_stdin_timeout_detail(
    activity: &SharedCodexStdinActivity,
    timeout: Duration,
) -> String {
    // Log the internal detail to stderr; return a generic user-facing message.
    eprintln!(
        "[termal] shared Codex writer thread blocked on stdin {} for over {}s; context={}",
        activity.operation,
        timeout.as_secs(),
        activity.context
    );
    if shared_codex_trace_enabled() {
        eprintln!(
            "shared-codex trace> context=stdin_watchdog method=- session=- thread=- event_turn=- active_turn=- completed_turn=- turn_started=- pending_turn_start=- reason=blocked_{} writer_context={}",
            activity.operation, activity.context
        );
    }
    "Agent communication timed out.".to_owned()
}

// One tick of the existing watchdog. Sampling and the once-only warning bit share
// the write/flush activity owner; diagnostics and runtime teardown run off-lock.
// The explicit instant also lets tests advance time without a real timeout wait.
pub(crate) fn poll_shared_codex_stdin_watchdog(
    state: &AppState,
    runtime_id: &str,
    process: &Arc<SharedChild>,
    activity: &SharedCodexStdinActivityState,
    ordinary_timeout: Duration,
    now: std::time::Instant,
    mut warn: impl FnMut(&SharedCodexStdinActivity),
) -> bool {
    let (warning, timed_out_activity) = {
        let mut locked = activity
            .lock()
            .expect("shared Codex stdin activity mutex poisoned");
        match locked.as_mut() {
            Some(entry) if !entry.timed_out => {
                let elapsed = now.saturating_duration_since(entry.started_at);
                let warning = if matches!(entry.budget, SharedCodexStdinBudget::Ordinary)
                    && !entry.warned
                    && elapsed >= SHARED_CODEX_STDIN_WARNING_AFTER
                {
                    entry.warned = true;
                    Some(entry.clone())
                } else {
                    None
                };
                let timed_out = elapsed >= entry.budget.limit(ordinary_timeout);
                entry.timed_out = timed_out;
                (warning, timed_out.then(|| entry.clone()))
            }
            _ => (None, None),
        }
    };
    if let Some(activity) = warning {
        warn(&activity);
    }
    let Some(activity) = timed_out_activity else {
        return false;
    };
    let detail =
        shared_codex_stdin_timeout_detail(&activity, activity.budget.limit(ordinary_timeout));
    if let Err(err) = state.handle_shared_codex_runtime_exit(runtime_id, Some(&detail)) {
        eprintln!("[termal] shared Codex watchdog cleanup failed; killing app-server: {err:#}");
        // A delegation's own server ends with its whole tree, through its
        // owner, even when that ending has already begun.
        if is_unfinished_owned_codex_server(state, runtime_id) {
            end_owned_codex_server(state, runtime_id);
        } else if let Err(kill_err) = kill_child_process(process, "shared Codex runtime") {
            eprintln!("[termal] shared Codex watchdog fallback kill failed: {kill_err:#}");
        }
    }
    true
}

pub(crate) fn spawn_shared_codex_stdin_watchdog(
    state: &AppState,
    runtime_id: &str,
    process: Arc<SharedChild>,
    activity: &SharedCodexStdinActivityState,
    stop_rx: mpsc::Receiver<()>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<()> {
    let watchdog_state = state.clone();
    let watchdog_runtime_id = runtime_id.to_owned();
    let watchdog_process = process;
    let watchdog_activity = activity.clone();
    std::thread::Builder::new()
        .name("termal-codex-stdin-watchdog".to_owned())
        .spawn(move || {
            loop {
                match stop_rx.recv_timeout(poll_interval) {
                    Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }

                if poll_shared_codex_stdin_watchdog(
                    &watchdog_state,
                    &watchdog_runtime_id,
                    &watchdog_process,
                    &watchdog_activity,
                    timeout,
                    std::time::Instant::now(),
                    |activity| {
                        eprintln!(
                            "[termal] shared Codex stdin {} has been waiting at least 10s",
                            activity.operation,
                        )
                    },
                ) {
                    break;
                }
            }
        })
        .context("failed to spawn shared Codex stdin watchdog")?;
    Ok(())
}

#[cfg(test)]
mod drop_recovery_tests {
    use super::*;

    #[test]
    fn shared_codex_stdin_activity_guard_drop_recovers_poisoned_mutex() {
        let activity: SharedCodexStdinActivityState = Arc::new(Mutex::new(None));
        let guard = SharedCodexStdinActivityGuard::new(
            &activity,
            "write",
            "test-context".to_owned(),
            SharedCodexStdinBudget::Ordinary,
        );
        assert!(activity.lock().unwrap().is_some());
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = activity.lock().unwrap();
            panic!("poison Codex stdin activity mutex");
        }));
        assert!(poisoned.is_err());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = guard;
            panic!("outer unwind");
        }));
        assert!(unwind.is_err());
        assert!(
            activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
    }
}
