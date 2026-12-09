// Preparing an ACP session for a prompt or a config refresh. A runtime
// that has its session returns it (Gemini reconfigures first). Otherwise
// the saved conversation is resumed, or loaded, when the agent advertised
// that at `initialize`, and a session without a saved id is started new;
// a saved id with neither capability, or a failed continuation, is an
// error that keeps the id. Configuration then follows per agent. Gemini
// is configured in gemini.rs and OpenCode reconciled in
// acp_opencode_config.rs. Cursor's model and mode and Kimi's prompt
// model are set here through `session/set_config_option`; Kimi's model
// must be advertised and acknowledged. A Kimi config refresh only
// discovers: it publishes the model catalog and the thinking choices
// (kimi/mod.rs). Also where the session's MCP servers come from, and what
// the session is prepared for. New file, split from acp.rs.

use crate::acp::gemini_guards::{
    GeminiConfigRefreshDeferred, GeminiPromptDiscovery, GeminiRefreshBudget,
};
use crate::acp::json_rpc::{send_acp_config_request, send_acp_json_rpc_request};
use crate::acp_opencode_config::{
    acp_model_options, current_acp_config_option_value, has_acp_config_option_list,
    matching_acp_config_option_value, reconcile_opencode_config,
};
use crate::delegation_mcp::TermalDelegationMcpStdioConfig;
use crate::gemini::configure_gemini_acp_session;
use crate::kimi::discover_kimi_thinking_config;
use crate::runtime::{AcpCapabilities, AcpPendingRequestMap, AcpPromptCommand, AcpRuntimeState};
use crate::session_runtime::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use crate::turns::default_cursor_mode;
use crate::wire::CursorMode;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const ACP_SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Handles ACP prompt command.
pub(crate) enum AcpEngramMcpSource<'a> {
    Runtime {
        token: &'a RuntimeToken,
        engram: Option<&'a TermalDelegationMcpStdioConfig>,
    },
    #[cfg(test)]
    LiveState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcpSessionPurpose {
    Prompt,
    ConfigRefresh,
}

#[cfg(test)]
pub(crate) fn ensure_acp_session_ready(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    agent: AcpAgent,
    command: &AcpPromptCommand,
) -> Result<String> {
    ensure_acp_session_ready_inner(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        AcpEngramMcpSource::LiveState,
        agent,
        command,
        AcpSessionPurpose::Prompt,
    )
}

#[cfg(test)]
pub(crate) fn ensure_acp_session_ready_inner(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    engram_mcp_source: AcpEngramMcpSource<'_>,
    agent: AcpAgent,
    command: &AcpPromptCommand,
    purpose: AcpSessionPurpose,
) -> Result<String> {
    prepare_acp_session(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        engram_mcp_source,
        agent,
        command,
        purpose,
    )
    .map(|prepared| prepared.external_id)
}

pub(crate) struct PreparedAcpSession {
    pub(crate) external_id: String,
    pub(crate) gemini_config_generation: Option<u64>,
}

#[cfg(test)]
pub(crate) fn prepare_acp_session(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    engram_mcp_source: AcpEngramMcpSource<'_>,
    agent: AcpAgent,
    command: &AcpPromptCommand,
    purpose: AcpSessionPurpose,
) -> Result<PreparedAcpSession> {
    prepare_acp_session_with_budget(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        engram_mcp_source,
        agent,
        command,
        purpose,
        None,
        None,
    )
}

pub(crate) fn prepare_acp_session_with_budget(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    engram_mcp_source: AcpEngramMcpSource<'_>,
    agent: AcpAgent,
    command: &AcpPromptCommand,
    purpose: AcpSessionPurpose,
    gemini_budget: Option<&GeminiRefreshBudget>,
    gemini_discovery: Option<&GeminiPromptDiscovery<'_>>,
) -> Result<PreparedAcpSession> {
    let (existing_session_id, session_load_allowed, session_resume_allowed) = {
        let state = runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned");
        let capabilities = state.capabilities.as_ref();
        let session_load_allowed =
            capabilities.is_some_and(AcpCapabilities::session_load_supported);
        let session_resume_allowed =
            capabilities.is_some_and(AcpCapabilities::session_resume_supported);
        (
            state.current_session_id.clone(),
            session_load_allowed,
            session_resume_allowed,
        )
    };
    if let Some(existing_session_id) = existing_session_id {
        let gemini_config_generation = if agent == AcpAgent::Gemini {
            let token = match &engram_mcp_source {
                AcpEngramMcpSource::Runtime { token, .. } => Some(*token),
                #[cfg(test)]
                AcpEngramMcpSource::LiveState => None,
            };
            Some(configure_gemini_acp_session(
                writer,
                pending_requests,
                state,
                session_id,
                &existing_session_id,
                runtime_state,
                token,
                &command.model,
                purpose == AcpSessionPurpose::Prompt,
                gemini_budget,
                gemini_discovery,
            )?)
        } else {
            None
        };
        return Ok(PreparedAcpSession {
            external_id: existing_session_id,
            gemini_config_generation,
        });
    }
    // The runtime snapshot carries identity even when Engram is disabled;
    // only the test shim can publish without a runtime token.
    let source_runtime = match &engram_mcp_source {
        AcpEngramMcpSource::Runtime { token, .. } => Some(*token),
        #[cfg(test)]
        AcpEngramMcpSource::LiveState => None,
    };
    let mcp_servers = match engram_mcp_source {
        AcpEngramMcpSource::Runtime { token, engram } => state
            .termal_delegation_mcp_acp_servers_for_runtime_snapshot(session_id, token, engram)?,
        #[cfg(test)]
        AcpEngramMcpSource::LiveState => state.termal_delegation_mcp_acp_servers(session_id)?,
    };

    let resume_session_id = command.resume_session_id.as_deref();
    if resume_session_id.is_some() && !session_resume_allowed && !session_load_allowed {
        bail!(
            "{} did not advertise ACP session/resume or session/load; the stored session id is preserved. Use a supported agent build or create a new session to start fresh",
            agent.label()
        );
    }
    let session_result =
        if let Some(resume_session_id) = resume_session_id.filter(|_| session_resume_allowed) {
            let result = send_acp_config_request(
                writer,
                pending_requests,
                "session/resume",
                json!({
                    "sessionId": resume_session_id,
                    "cwd": command.cwd,
                    "mcpServers": mcp_servers.clone(),
                }),
                ACP_SESSION_SETUP_TIMEOUT,
                agent,
                gemini_budget,
            );
            result.map(|value| (resume_session_id.to_owned(), value))
        } else if let Some(resume_session_id) = resume_session_id.filter(|_| session_load_allowed) {
            {
                let mut state = runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned");
                state.is_loading_history = true;
            }
            let result = send_acp_config_request(
                writer,
                pending_requests,
                "session/load",
                json!({
                    "sessionId": resume_session_id,
                    "cwd": command.cwd,
                    "mcpServers": mcp_servers.clone(),
                }),
                ACP_SESSION_SETUP_TIMEOUT,
                agent,
                gemini_budget,
            );
            {
                let mut state = runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned");
                state.is_loading_history = false;
            }
            result.map(|value| (resume_session_id.to_owned(), value))
        } else {
            start_acp_session(
                writer,
                pending_requests,
                agent,
                &command.cwd,
                mcp_servers.clone(),
                gemini_budget,
            )
        };

    let (external_session_id, session_config) = session_result.map_err(|error| {
        if resume_session_id.is_none() {
            return error;
        }
        if agent == AcpAgent::Gemini {
            runtime_state
                .lock()
                .expect("ACP runtime state mutex poisoned")
                .discard_gemini_continuation();
        }
        acp_continuity_error(agent, error)
    })?;
    let mut gemini_config_generation = None;
    // Publish continuity as soon as the agent allocates or resumes it.
    // Configuration reconciliation may block or fail independently; stop
    // must still be able to cancel the live session, and a later runtime must
    // be able to resume the conversation rather than orphaning it.
    // Cursor 2026.09.08 does not persist a newly allocated session until a
    // prompt runs. A model-picker probe must not become a saved resume target:
    // after a runtime restart, loading that id fails with -32602. Leave it
    // out of the runtime cache too, so the first prompt creates a conversation
    // with the model/mode selected after discovery. Existing conversations
    // retain their identity on refresh and on any continuation failure.
    let discovery_only = agent == AcpAgent::Cursor
        && purpose == AcpSessionPurpose::ConfigRefresh
        && resume_session_id.is_none();
    if !discovery_only && agent != AcpAgent::Gemini {
        state.set_external_session_id(session_id, external_session_id.clone())?;
        runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .current_session_id = Some(external_session_id.clone());
    }
    if agent == AcpAgent::Kimi && purpose == AcpSessionPurpose::ConfigRefresh {
        // Discovery must work even when a saved model was removed or mistyped.
        // Keep the external conversation, but do not mark its configuration as
        // admitted for prompts. The next prompt resumes and validates the latest
        // requested selection. Thinking discovery may set a valid snapshot of
        // the requested model, but cannot overwrite newer local selection intent.
        runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .current_session_id = None;
        // Continuity is already durable; a failed config publication cannot
        // orphan the conversation or mark unvalidated settings prompt-ready.
        if !has_acp_config_option_list(&session_config, "model") {
            bail!(
                "Kimi did not advertise a model catalog; use a CLI compatible with the verified 2.0.2 ACP contract and refresh again"
            );
        }
        state.sync_kimi_config_observation(
            session_id,
            &session_config,
            Some(&command.model),
            source_runtime,
            true,
        )?;
        if let Some(config) = discover_kimi_thinking_config(
            writer,
            pending_requests,
            &external_session_id,
            &command.model,
            &session_config,
        )? {
            state.sync_kimi_config_observation(
                session_id,
                &config,
                Some(&command.model),
                source_runtime,
                false,
            )?;
        } else {
            // The saved model is no longer advertised. Preserve requested
            // effort, but do not offer another model's cached thinking choices.
            state.sync_kimi_config_observation(
                session_id,
                &json!({"configOptions":[{"id":"thinking", "options":[]}]}),
                Some(&command.model),
                source_runtime,
                false,
            )?;
        }
    } else if agent == AcpAgent::Gemini {
        if purpose == AcpSessionPurpose::ConfigRefresh
            && let Some(token) = source_runtime
            && !state.gemini_refresh_is_current(session_id, token, &command.model)
        {
            return Err(GeminiConfigRefreshDeferred.into());
        }
        gemini_config_generation = Some(configure_gemini_acp_session(
            writer,
            pending_requests,
            state,
            session_id,
            &external_session_id,
            runtime_state,
            source_runtime,
            &command.model,
            purpose == AcpSessionPurpose::Prompt,
            gemini_budget,
            gemini_discovery,
        )?);
    } else if agent == AcpAgent::OpenCode {
        reconcile_opencode_config(
            writer,
            pending_requests,
            state,
            session_id,
            agent,
            &external_session_id,
            command,
            &session_config,
        )?;
    } else {
        let configured_model = configure_acp_session(
            writer,
            pending_requests,
            agent,
            &external_session_id,
            &command.model,
            command.cursor_mode,
            &session_config,
        )
        .map_err(|error| {
            if agent == AcpAgent::Kimi {
                // A refused model must not turn into an unchecked prompt on
                // retry through the already-ready runtime fast path.
                runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned")
                    .current_session_id = None;
            }
            error
        })?;
        state.sync_session_model_options(
            session_id,
            configured_model.or_else(|| {
                let requested = command.model.trim();
                (!requested.is_empty()).then(|| requested.to_owned())
            }),
            acp_model_options(&session_config, agent),
        )?;
    }
    Ok(PreparedAcpSession {
        external_id: external_session_id,
        gemini_config_generation,
    })
}

/// Keeps ACP continuity failures visible and non-destructive.
///
/// OpenCode 1.18.8 does not expose a typed invalid-session discriminator for
/// `session/load` or `session/resume`; clearing the stored id from prose or
/// generic service metadata would silently replace the conversation. The
/// failed transcript therefore remains an archive and points at the existing
/// agent-scoped recovery path.
fn acp_continuity_error(agent: AcpAgent, err: anyhow::Error) -> anyhow::Error {
    if agent == AcpAgent::OpenCode {
        err.context(
            "OpenCode could not resume this conversation. Create a new OpenCode session to start fresh",
        )
    } else if agent == AcpAgent::Cursor {
        err.context(
            "Cursor could not resume this conversation. Create a new Cursor session to start fresh",
        )
    } else {
        err
    }
}

/// Starts a new ACP session.
fn start_acp_session(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    agent: AcpAgent,
    cwd: &str,
    mcp_servers: Value,
    gemini_budget: Option<&GeminiRefreshBudget>,
) -> Result<(String, Value)> {
    let result = send_acp_config_request(
        writer,
        pending_requests,
        "session/new",
        json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        }),
        ACP_SESSION_SETUP_TIMEOUT,
        agent,
        gemini_budget,
    )?;
    let created_session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow!(
                "{} ACP session/new did not return a session id",
                agent.label()
            )
        })?
        .to_owned();
    Ok((created_session_id, result))
}

/// Configures ACP settings and returns the acknowledged model. The session
/// bootstrap snapshot predates these setters and must not overwrite their
/// result, including a config notification delivered before the setter ACK.
pub(crate) fn configure_acp_session(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    agent: AcpAgent,
    session_id: &str,
    requested_model: &str,
    requested_cursor_mode: Option<CursorMode>,
    config_result: &Value,
) -> Result<Option<String>> {
    let mut configured_model = current_acp_config_option_value(config_result, "model");
    if agent == AcpAgent::Kimi
        && !matches!(requested_model.trim(), "" | "auto" | "default")
        && matching_acp_config_option_value(config_result, "model", requested_model).is_none()
    {
        bail!(
            "Kimi did not advertise requested model `{requested_model}`; refresh its model choices before retrying"
        );
    }
    if let Some(model_value) =
        matching_acp_config_option_value(config_result, "model", requested_model)
    {
        if configured_model.as_deref() != Some(model_value.as_str()) {
            let result = send_acp_json_rpc_request(
                writer,
                pending_requests,
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    // ACP `session/set_config_option` identifies the option by
                    // `configId`. `optionId` belongs to `session/request_permission`
                    // and is rejected here with -32602 Invalid params — verified
                    // against opencode 1.18.8, where `configId` succeeds and both
                    // `optionId` and `id` fail. Do not "unify" these two names.
                    "configId": "model",
                    "value": model_value,
                }),
                Duration::from_secs(15),
                agent,
            )?;
            let acknowledged_model = current_acp_config_option_value(&result, "model");
            if agent == AcpAgent::Kimi
                && acknowledged_model.as_deref() != Some(model_value.as_str())
            {
                bail!(
                    "Kimi did not acknowledge requested model `{model_value}`; refusing to prompt with a different model"
                );
            }
            configured_model = acknowledged_model.or(Some(model_value));
        }
    }

    if agent == AcpAgent::Cursor {
        let requested_mode = requested_cursor_mode.unwrap_or_else(default_cursor_mode);
        if let Some(mode_value) =
            matching_acp_config_option_value(config_result, "mode", requested_mode.as_acp_value())
        {
            let current_value = current_acp_config_option_value(config_result, "mode");
            if current_value.as_deref() != Some(mode_value.as_str()) {
                send_acp_json_rpc_request(
                    writer,
                    pending_requests,
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        // See the `configId` note on the model option above.
                        "configId": "mode",
                        "value": mode_value,
                    }),
                    Duration::from_secs(15),
                    agent,
                )?;
            }
        }
    }
    Ok(configured_model)
}
