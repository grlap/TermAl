// ACP JSON-RPC requests: registering a request in the pending map and
// writing it, waiting for its reply with or without a timeout, the
// Gemini variants (a config request under the refresh budget, and a
// prompt admitted only while its configuration is unchanged), telling a
// transport failure from a protocol rejection, failing every pending
// request, and writing a message. New file, split from acp.rs.

#[cfg(test)]
use crate::acp::gemini_guards::TEST_GEMINI_PROMPT_PREPARING;
use crate::acp::gemini_guards::{GeminiPromptDeferred, GeminiRefreshBudget};
use crate::gemini::{GeminiDefaultReset, GeminiObservedModels, gemini_reset_wire_value};
use crate::persist::SQLITE_BUSY_TIMEOUT;
use crate::runtime::{
    AcpJsonRpcError, AcpPendingRequestMap, AcpPendingResponder, AcpResponseError, AcpRuntimeState,
    GeminiConfigReply, PendingAcpJsonRpcRequest, json_rpc_request_message,
};
use crate::session::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use crate::turns::summarize_error;
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::io::Write;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use uuid::Uuid;

/// Handles send ACP JSON RPC request.
pub(crate) fn send_acp_json_rpc_request(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    method: &str,
    params: Value,
    timeout: Duration,
    agent: AcpAgent,
) -> Result<Value> {
    send_acp_json_rpc_request_inner(
        writer,
        pending_requests,
        method,
        params,
        Some(timeout),
        agent,
    )
}

/// Handles send ACP JSON RPC request without timeout.
#[cfg(test)]
pub(crate) fn send_acp_json_rpc_request_without_timeout(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    method: &str,
    params: Value,
    agent: AcpAgent,
) -> Result<Value> {
    send_acp_json_rpc_request_inner(writer, pending_requests, method, params, None, agent)
}

#[derive(Debug)]
pub(crate) struct GeminiConfigNotSent;

impl std::fmt::Display for GeminiConfigNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gemini config request expired before dispatch")
    }
}
/// Uses one request budget across Gemini refresh setup and configuration.
pub(crate) fn send_acp_config_request(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    method: &str,
    params: Value,
    timeout: Duration,
    agent: AcpAgent,
    budget: Option<&GeminiRefreshBudget>,
) -> Result<Value> {
    let Some(budget) = budget else {
        return send_acp_json_rpc_request(writer, pending_requests, method, params, timeout, agent);
    };
    budget.remaining().context(GeminiConfigNotSent)?;
    let request = start_acp_json_rpc_request(writer, pending_requests, method, params, agent)?;
    let remaining = match budget.remaining() {
        Ok(remaining) => remaining,
        Err(error) => {
            pending_requests
                .lock()
                .expect("ACP pending requests mutex poisoned")
                .remove(&request.request_id);
            return Err(error);
        }
    };
    let result = wait_for_acp_json_rpc_response(
        pending_requests,
        request,
        method,
        Some(timeout.min(remaining)),
        agent,
    );
    // A protocol refusal proves the mutation did not take effect, even if
    // the refresh can no longer publish its result.
    if result
        .as_ref()
        .is_err_and(|err| acp_json_rpc_response_error(err).is_some())
    {
        return result;
    }
    budget.remaining()?;
    result
}

/// Starts ACP JSON RPC request.
pub(crate) fn start_acp_json_rpc_request(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    method: &str,
    params: Value,
    agent: AcpAgent,
) -> Result<PendingAcpJsonRpcRequest> {
    start_acp_json_rpc_request_with_writer(pending_requests, method, params, agent, |message| {
        write_acp_json_rpc_message(writer, message, agent)
            .map_err(|error| anyhow!(AcpResponseError::Transport(format!("{error:#}"))))
    })
}

pub(crate) fn start_gemini_prompt_request(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    runtime_token: &RuntimeToken,
    external_id: &str,
    generation: u64,
    promote_conversation: bool,
    guidance_in_first_frame: bool,
    params: Value,
) -> Result<PendingAcpJsonRpcRequest> {
    let agent = AcpAgent::Gemini;
    start_acp_json_rpc_request_with_writer(
        pending_requests,
        "session/prompt",
        params,
        agent,
        |message| {
            let transport = |error| anyhow!(AcpResponseError::Transport(format!("{error:#}")));
            let mut frame = serde_json::to_vec(message)
                .context("failed to encode Gemini ACP prompt")
                .map_err(transport)?;
            frame.push(b'\n');
            let (model_override_applied, promotion_reset) = {
                let mut runtime = runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned");
                if runtime.current_session_id.as_deref() != Some(external_id)
                    || runtime.gemini_config_generation != generation
                {
                    return Err(GeminiPromptDeferred::ConfigChanged.into());
                }
                let reset = match &runtime.gemini_default_reset {
                    GeminiDefaultReset::Confirmed(proof) if promote_conversation => {
                        Some(proof.clone())
                    }
                    _ => None,
                };
                // The first durable binding must require a fresh reset if we
                // stop here. Keep the reply retriable until frame admission.
                if let Some(proof) = &reset {
                    runtime.gemini_default_reset = GeminiDefaultReset::ReplyObserved(proof.clone());
                }
                (
                    runtime.gemini_model_override_applied || reset.is_some(),
                    reset,
                )
            };
            #[cfg(test)]
            if let Some(hook) = TEST_GEMINI_PROMPT_PREPARING.with(|hook| hook.borrow_mut().take()) {
                hook();
            }
            // The configuration may change while the owning row is being saved.
            let expected = state
                .save_gemini_conversation(
                    session_id,
                    runtime_token,
                    external_id,
                    model_override_applied,
                    promote_conversation.then_some(guidance_in_first_frame),
                    None,
                    SQLITE_BUSY_TIMEOUT,
                )
                .map_err(GeminiPromptDeferred::from_persistence)?;
            let admitted = {
                let mut runtime = runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned");
                if runtime.current_session_id.as_deref() != Some(external_id)
                    || runtime.gemini_config_generation != generation
                    || promotion_reset.as_ref().is_some_and(|proof| {
                        !matches!(&runtime.gemini_default_reset, GeminiDefaultReset::ReplyObserved(current) if current == proof)
                    })
                {
                    return Err(GeminiPromptDeferred::ConfigChanged.into());
                }
                state.admit_gemini_prompt(
                    session_id,
                    runtime_token,
                    external_id,
                    expected.as_ref(),
                    guidance_in_first_frame,
                    promotion_reset.as_ref(),
                )?;
                if let Some(proof) = promotion_reset {
                    runtime.gemini_default_reset = GeminiDefaultReset::Confirmed(proof);
                    runtime.gemini_model_override_applied = false;
                }
                // Admit this exact frame to the sole writer. Subsequent
                // reader observations are ordered after this admission.
                runtime.gemini_prompt_active = true;
                AdmittedGeminiPrompt(frame)
            };
            admitted.write(writer).map_err(|error| {
                runtime_state
                    .lock()
                    .expect("ACP runtime state mutex poisoned")
                    .gemini_prompt_active = false;
                transport(error)
            })
        },
    )
}

struct AdmittedGeminiPrompt(Vec<u8>);

impl AdmittedGeminiPrompt {
    fn write(self, writer: &mut impl Write) -> Result<()> {
        // The provider may write to stdout before it drains stdin. Keep the
        // reader able to apply those messages while this write is blocked.
        writer
            .write_all(&self.0)
            .context("failed to write Gemini ACP prompt")?;
        writer.flush().context("failed to flush Gemini ACP stdin")
    }
}

fn start_acp_json_rpc_request_with_writer(
    pending_requests: &AcpPendingRequestMap,
    method: &str,
    params: Value,
    agent: AcpAgent,
    write: impl FnOnce(&Value) -> Result<()>,
) -> Result<PendingAcpJsonRpcRequest> {
    let request_id = Uuid::new_v4().to_string();
    let (tx, rx) = mpsc::channel();
    let gemini_config_reply = if agent == AcpAgent::Gemini {
        let session = params["sessionId"].as_str().map(str::to_owned);
        match method {
            "session/new" => Some(GeminiConfigReply::NewSession),
            "session/load" | "session/resume" => {
                session.map(|external_id| GeminiConfigReply::Continuation {
                    external_id,
                    models: GeminiObservedModels::None,
                })
            }
            "session/set_config_option"
                if params["configId"] == "model"
                    && params["value"]
                        .as_str()
                        .is_some_and(gemini_reset_wire_value) =>
            {
                session.map(GeminiConfigReply::ModelReset)
            }
            "session/set_config_option" => session.map(GeminiConfigReply::Setter),
            _ => None,
        }
    } else {
        None
    };
    pending_requests
        .lock()
        .expect("ACP pending requests mutex poisoned")
        .insert(
            request_id.clone(),
            AcpPendingResponder {
                is_prompt: method == "session/prompt",
                sender: tx,
                gemini_config_reply,
            },
        );

    if let Err(err) = write(&json_rpc_request_message(
        request_id.clone(),
        method,
        params,
    )) {
        pending_requests
            .lock()
            .expect("ACP pending requests mutex poisoned")
            .remove(&request_id);
        return Err(err);
    }

    Ok(PendingAcpJsonRpcRequest {
        request_id,
        response_rx: rx,
    })
}

/// Handles send ACP JSON RPC request inner.
pub(super) fn send_acp_json_rpc_request_inner(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    method: &str,
    params: Value,
    timeout: Option<Duration>,
    agent: AcpAgent,
) -> Result<Value> {
    let pending_request =
        start_acp_json_rpc_request(writer, pending_requests, method, params, agent)?;
    wait_for_acp_json_rpc_response(pending_requests, pending_request, method, timeout, agent)
}

/// Returns a typed ACP JSON-RPC rejection from an error chain.
pub(crate) fn acp_json_rpc_response_error(err: &anyhow::Error) -> Option<&AcpJsonRpcError> {
    err.chain().find_map(|source| {
        source
            .downcast_ref::<AcpResponseError>()
            .and_then(AcpResponseError::as_json_rpc)
    })
}

/// Returns whether an ACP request failed at the transport boundary rather than
/// receiving a protocol-level JSON-RPC rejection.
pub(crate) fn acp_error_is_transport_failure(err: &anyhow::Error) -> bool {
    err.chain().any(|source| {
        matches!(
            source.downcast_ref::<AcpResponseError>(),
            Some(AcpResponseError::Transport(_))
        )
    })
}

/// Handles wait for ACP JSON RPC response.
pub(crate) fn wait_for_acp_json_rpc_response(
    pending_requests: &AcpPendingRequestMap,
    pending_request: PendingAcpJsonRpcRequest,
    method: &str,
    timeout: Option<Duration>,
    agent: AcpAgent,
) -> Result<Value> {
    let PendingAcpJsonRpcRequest {
        request_id,
        response_rx,
    } = pending_request;

    let response = match timeout {
        Some(timeout) => match response_rx.recv_timeout(timeout) {
            Ok(response) => response,
            Err(err) => {
                pending_requests
                    .lock()
                    .expect("ACP pending requests mutex poisoned")
                    .remove(&request_id);
                return Err(anyhow!(AcpResponseError::Transport(format!(
                    "timed out waiting for {} ACP response to `{method}`: {err}",
                    agent.label()
                ))));
            }
        },
        None => match response_rx.recv() {
            Ok(response) => response,
            Err(err) => {
                pending_requests
                    .lock()
                    .expect("ACP pending requests mutex poisoned")
                    .remove(&request_id);
                return Err(anyhow!(AcpResponseError::Transport(format!(
                    "failed waiting for {} ACP response to `{method}`: {err}",
                    agent.label()
                ))));
            }
        },
    };

    response
        .map_err(|err| match err {
            AcpResponseError::GeminiPersistence(_) => {
                anyhow!(err).context(GeminiPromptDeferred::ConversationNotDurable)
            }
            _ => anyhow!(err),
        })
        .with_context(|| format!("{} ACP request `{method}` failed", agent.label()))
}

/// Marks pending ACP requests as failed.
pub(crate) fn fail_pending_acp_requests(pending_requests: &AcpPendingRequestMap, detail: &str) {
    let senders = pending_requests
        .lock()
        .expect("ACP pending requests mutex poisoned")
        .drain()
        .map(|(_, responder)| responder.sender)
        .collect::<Vec<_>>();

    for sender in senders {
        let _ = sender.send(Err(AcpResponseError::Transport(detail.to_owned())));
    }
}

/// Writes ACP JSON RPC message.
pub(crate) fn write_acp_json_rpc_message(
    writer: &mut impl Write,
    message: &Value,
    agent: AcpAgent,
) -> Result<()> {
    serde_json::to_writer(&mut *writer, message)
        .with_context(|| format!("failed to encode {} ACP message", agent.label()))?;
    writer
        .write_all(b"\n")
        .with_context(|| format!("failed to write {} ACP message delimiter", agent.label()))?;
    writer
        .flush()
        .with_context(|| format!("failed to flush {} ACP stdin", agent.label()))
}

/// Handles ACP request ID key.
pub(super) fn acp_request_id_key(id: &Value) -> String {
    id.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_string())
}

/// Parses an ACP JSON RPC error.
pub(crate) fn parse_acp_json_rpc_error(error: &Value) -> AcpJsonRpcError {
    AcpJsonRpcError {
        code: error.get("code").and_then(Value::as_i64),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| summarize_error(error)),
        data: error.get("data").cloned(),
    }
}
