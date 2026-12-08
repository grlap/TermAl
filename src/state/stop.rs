// The options of a session stop, and the kind, runtime token and
// generation of the owner of a runtime stop. New file, split from state.rs.

use crate::session_runtime::RuntimeToken;

/// Holds stop session options.
#[derive(Clone)]
pub(crate) struct StopSessionOptions {
    pub(crate) dispatch_queued_prompts_on_success: bool,
    pub(crate) pause_automatic_resumes_on_success: bool,
    pub(crate) orchestrator_stop_instance_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeStopOwnerKind {
    UserStop,
    #[cfg(windows)]
    DedicatedReset,
    EngramMcpRevocation,
    LostRuntimeTerminalization,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RuntimeStopOwner {
    pub(crate) kind: RuntimeStopOwnerKind,
    pub(crate) token: Option<RuntimeToken>,
    pub(crate) generation: u64,
}

impl Default for StopSessionOptions {
    /// Builds the default value.
    fn default() -> Self {
        Self {
            dispatch_queued_prompts_on_success: false,
            pause_automatic_resumes_on_success: true,
            orchestrator_stop_instance_id: None,
        }
    }
}
