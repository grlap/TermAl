// Gemini's guards on a prompt and on a model refresh: the errors that
// defer a prompt or a config refresh, the discovery window in which a
// caller waits for Gemini's config notification until a deadline, and
// the refresh's deadline budget, which admits either one publication or
// expiry. Under test, the hooks a test arms on its thread.
// New file, split from acp.rs.

use crate::runtime::AcpRuntimeState;
use anyhow::{Result, bail};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

#[derive(Debug)]
pub(crate) struct GeminiConfigRefreshDeferred;

#[derive(Debug)]
pub(crate) enum GeminiPromptDeferred {
    ModelResetUnsettled,
    ConfigChanged,
    ConversationNotDurable,
}

impl std::fmt::Display for GeminiPromptDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ModelResetUnsettled => {
                "Gemini has not confirmed the provider-default model; select a model or retry the reset"
            }
            Self::ConfigChanged => "Gemini configuration changed before the prompt was written",
            Self::ConversationNotDurable => "Gemini conversation could not be confirmed in storage",
        })
    }
}

impl std::error::Error for GeminiPromptDeferred {}

impl GeminiPromptDeferred {
    pub(crate) fn from_persistence(error: anyhow::Error) -> anyhow::Error {
        if error.is::<Self>() {
            error
        } else {
            error.context(Self::ConversationNotDurable)
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_GEMINI_DISCOVERY_WAITING: std::cell::RefCell<Option<mpsc::Sender<()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_GEMINI_PROMPT_PREPARING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_GEMINI_BEFORE_RESET_SAVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct GeminiPromptDiscovery<'a> {
    runtime: &'a Mutex<AcpRuntimeState>,
    receiver: mpsc::Receiver<()>,
    deadline: std::time::Instant,
    #[cfg(test)]
    before_wait: Option<mpsc::Sender<()>>,
}

impl<'a> GeminiPromptDiscovery<'a> {
    pub(crate) fn begin(runtime: &'a Mutex<AcpRuntimeState>, deadline: std::time::Instant) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        runtime
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .gemini_config_notification_tx = Some(sender);
        Self {
            runtime,
            receiver,
            deadline,
            #[cfg(test)]
            before_wait: TEST_GEMINI_DISCOVERY_WAITING.with(|sender| sender.borrow_mut().take()),
        }
    }

    /// False closes the discovery window. The caller still reads the cache
    /// once more before choosing the provider's existing effort.
    pub(crate) fn wait(&self) -> Result<bool> {
        #[cfg(test)]
        if let Some(sender) = &self.before_wait {
            let _ = sender.send(());
        }
        match self.receiver.recv_timeout(
            self.deadline
                .saturating_duration_since(std::time::Instant::now()),
        ) {
            Ok(()) => Ok(std::time::Instant::now() < self.deadline),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("Gemini reasoning discovery channel closed")
            }
        }
    }
}

impl Drop for GeminiPromptDiscovery<'_> {
    fn drop(&mut self) {
        self.runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .gemini_config_notification_tx = None;
    }
}

impl std::fmt::Display for GeminiConfigRefreshDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gemini session settings or turn state changed before model refresh")
    }
}

impl std::error::Error for GeminiConfigRefreshDeferred {}

pub(crate) const GEMINI_MODEL_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct GeminiRefreshExpired;

impl std::fmt::Display for GeminiRefreshExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gemini model refresh reached its deadline")
    }
}

impl std::error::Error for GeminiRefreshExpired {}

pub(crate) struct GeminiRefreshBudget {
    pub(super) deadline: std::time::Instant,
    terminal: Mutex<GeminiRefreshTerminal>,
    #[cfg(test)]
    clock: Option<Arc<dyn Fn() -> std::time::Instant + Send + Sync>>,
}

#[derive(PartialEq, Eq)]
enum GeminiRefreshTerminal {
    Pending,
    PublicationAdmitted,
    Expired,
}

impl GeminiRefreshBudget {
    pub(crate) fn new(deadline: std::time::Instant) -> Self {
        Self {
            deadline,
            terminal: Mutex::new(GeminiRefreshTerminal::Pending),
            #[cfg(test)]
            clock: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_clock(
        deadline: std::time::Instant,
        clock: impl Fn() -> std::time::Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            clock: Some(Arc::new(clock)),
            ..Self::new(deadline)
        }
    }

    pub(crate) fn remaining(&self) -> Result<Duration> {
        let now = std::time::Instant::now();
        #[cfg(test)]
        let now = self.clock.as_ref().map_or(now, |clock| clock());
        let remaining = self.deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return Err(GeminiRefreshExpired.into());
        }
        Ok(remaining)
    }

    pub(crate) fn publish(&self, publish: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut terminal = self.terminal.lock().expect("Gemini refresh mutex poisoned");
        self.remaining()?;
        match *terminal {
            GeminiRefreshTerminal::Expired => return Err(GeminiRefreshExpired.into()),
            GeminiRefreshTerminal::PublicationAdmitted => {
                bail!("Gemini model refresh already admitted terminal publication");
            }
            GeminiRefreshTerminal::Pending => {
                *terminal = GeminiRefreshTerminal::PublicationAdmitted;
            }
        }
        drop(terminal);
        publish()
    }

    /// Returns whether expiry owns the terminal outcome.
    pub(crate) fn expire(&self) -> bool {
        let mut terminal = self.terminal.lock().expect("Gemini refresh mutex poisoned");
        if *terminal == GeminiRefreshTerminal::PublicationAdmitted {
            return false;
        }
        *terminal = GeminiRefreshTerminal::Expired;
        true
    }

    #[cfg(test)]
    pub(crate) fn publication_admitted(&self) -> bool {
        *self.terminal.lock().expect("Gemini refresh mutex poisoned")
            == GeminiRefreshTerminal::PublicationAdmitted
    }
}
