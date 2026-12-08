// The writer's session config refresh command: prepares the session for
// a config refresh (session_setup.rs), under the requester's Gemini
// budget when there is one, and answers the requester: done, deferred or
// failed. An agent other than Gemini whose session is already live does
// nothing for Cursor and fails for OpenCode and Kimi, which refresh
// through a restart. New file, split from acp.rs.

use crate::acp::gemini_guards::{
    GeminiConfigRefreshDeferred, GeminiPromptDeferred, GeminiPromptDiscovery, GeminiRefreshBudget,
};
use crate::acp::json_rpc::acp_error_is_transport_failure;
use crate::acp::session_setup::{
    AcpEngramMcpSource, AcpSessionPurpose, prepare_acp_session_with_budget,
};
use crate::delegation_mcp::TermalDelegationMcpStdioConfig;
use crate::runtime::{
    AcpConfigRefreshError, AcpPendingRequestMap, AcpPromptCommand, AcpRuntimeState,
};
use crate::session_runtime::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use anyhow::{Result, bail};
use std::io::Write;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, mpsc};

pub(crate) struct AcpConfigRefreshReply {
    pub(crate) tx: Sender<std::result::Result<(), AcpConfigRefreshError>>,
    pub(crate) gemini_budget: Option<Arc<GeminiRefreshBudget>>,
}

impl AcpConfigRefreshReply {
    pub(crate) fn send(
        &self,
        result: std::result::Result<(), AcpConfigRefreshError>,
    ) -> std::result::Result<(), mpsc::SendError<std::result::Result<(), AcpConfigRefreshError>>>
    {
        self.tx.send(result)
    }
}

/// Handles ACP session config refresh.
#[cfg(test)]
pub(crate) fn handle_acp_session_config_refresh_for_runtime(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    runtime_token: &RuntimeToken,
    runtime_engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
    agent: AcpAgent,
    command: AcpPromptCommand,
    response_tx: Sender<std::result::Result<(), AcpConfigRefreshError>>,
) -> Result<()> {
    handle_acp_session_config_refresh_for_runtime_bounded(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        runtime_token,
        runtime_engram_mcp,
        agent,
        command,
        AcpConfigRefreshReply {
            tx: response_tx,
            gemini_budget: None,
        },
    )
}

pub(super) fn handle_acp_session_config_refresh_for_runtime_bounded(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    runtime_token: &RuntimeToken,
    runtime_engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
    agent: AcpAgent,
    command: AcpPromptCommand,
    response: AcpConfigRefreshReply,
) -> Result<()> {
    let result = handle_acp_session_config_refresh_bounded(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        AcpEngramMcpSource::Runtime {
            token: runtime_token,
            engram: runtime_engram_mcp,
        },
        agent,
        command,
        response.gemini_budget.as_deref(),
    );
    match result {
        Ok(()) => {
            let _ = response.send(Ok(()));
            Ok(())
        }
        Err(error) if error.is::<GeminiConfigRefreshDeferred>() => {
            let _ = response.send(Err(AcpConfigRefreshError::Deferred));
            Ok(())
        }
        Err(error) => {
            let _ = response.send(Err(AcpConfigRefreshError::Failed(format!("{error:#}"))));
            if agent == AcpAgent::Gemini && !acp_error_is_transport_failure(&error) {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn handle_acp_session_config_refresh(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    agent: AcpAgent,
    command: AcpPromptCommand,
) -> Result<()> {
    handle_acp_session_config_refresh_inner(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        AcpEngramMcpSource::LiveState,
        agent,
        command,
    )
}

#[cfg(test)]
pub(crate) fn handle_acp_session_config_refresh_inner(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    engram_mcp_source: AcpEngramMcpSource<'_>,
    agent: AcpAgent,
    command: AcpPromptCommand,
) -> Result<()> {
    handle_acp_session_config_refresh_bounded(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        engram_mcp_source,
        agent,
        command,
        None,
    )
}

pub(crate) fn handle_acp_session_config_refresh_bounded(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    engram_mcp_source: AcpEngramMcpSource<'_>,
    agent: AcpAgent,
    command: AcpPromptCommand,
    gemini_budget: Option<&GeminiRefreshBudget>,
) -> Result<()> {
    if let Some(budget) = gemini_budget {
        budget.remaining()?;
    }
    let _gemini_refresh =
        (agent == AcpAgent::Gemini).then(|| GeminiRefreshPublicationWindow(runtime_state));
    if agent == AcpAgent::Gemini {
        let token = match &engram_mcp_source {
            AcpEngramMcpSource::Runtime { token, .. } => Some(*token),
            #[cfg(test)]
            AcpEngramMcpSource::LiveState => None,
        };
        if let Some(token) = token
            && !state.gemini_refresh_is_current(session_id, token, &command.model)
        {
            return Err(GeminiConfigRefreshDeferred.into());
        }
    }
    if agent != AcpAgent::Gemini
        && runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .current_session_id
            .is_some()
    {
        if !matches!(agent, AcpAgent::OpenCode | AcpAgent::Kimi) {
            // Cursor does not expose a live config-query method.
            // Preserve their historical successful no-op; OpenCode and Kimi use the
            // controlled restart path in `refresh_session_model_options`.
            return Ok(());
        }
        bail!(
            "{} ACP config refresh requires a fresh runtime handshake",
            agent.label()
        );
    }
    let discovery = gemini_budget
        .filter(|_| agent == AcpAgent::Gemini)
        .map(|budget| GeminiPromptDiscovery::begin(runtime_state, budget.deadline));
    let prepared = prepare_acp_session_with_budget(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        engram_mcp_source,
        agent,
        &command,
        AcpSessionPurpose::ConfigRefresh,
        gemini_budget,
        discovery.as_ref(),
    );
    if agent == AcpAgent::Gemini
        && prepared.as_ref().is_err_and(|error| {
            matches!(
                error.downcast_ref::<GeminiPromptDeferred>(),
                Some(GeminiPromptDeferred::ConfigChanged)
            )
        })
    {
        return Err(GeminiConfigRefreshDeferred.into());
    }
    prepared?;
    Ok(())
}

struct GeminiRefreshPublicationWindow<'a>(&'a Mutex<AcpRuntimeState>);

impl Drop for GeminiRefreshPublicationWindow<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .gemini_refresh_active = false;
    }
}
