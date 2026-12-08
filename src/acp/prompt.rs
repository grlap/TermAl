// The writer's prompt and cancel commands. A prompt prepares the session
// (session_setup.rs), sets Kimi's effective mode, writes `session/prompt`
// and leaves a thread that waits for the reply, which ends the turn and
// settles the prompt's delivery. A cancel sends `session/cancel`. Also
// the in-flight flag a graceful stop waits on, and its grace period.
// New file, split from acp.rs.

use crate::acp::gemini_guards::GeminiPromptDiscovery;
use crate::acp::json_rpc::{
    acp_error_is_transport_failure, start_acp_json_rpc_request, start_gemini_prompt_request,
    wait_for_acp_json_rpc_response, write_acp_json_rpc_message,
};
use crate::acp::session_setup::{
    ACP_SESSION_SETUP_TIMEOUT, AcpEngramMcpSource, AcpSessionPurpose, PreparedAcpSession,
    prepare_acp_session_with_budget,
};
use crate::coordination_instructions::termal_root_mailbox_guidance;
use crate::delegation_mcp::TermalDelegationMcpStdioConfig;
use crate::kimi::configure_kimi_mode;
use crate::kimi_read_only::set_kimi_mode_gate_armed;
use crate::prompt_delivery::PromptDeliveryOutcome;
use crate::runtime::{
    AcpPendingRequestMap, AcpPromptCommand, AcpRuntimeState, AcpTurnLifecycle, JSON_RPC_VERSION,
};
use crate::session_runtime::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use crate::wire::SessionStatus;
use anyhow::Result;
use serde_json::json;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const ACP_CANCEL_GRACE: Duration = Duration::from_secs(2);

pub(crate) fn handle_acp_prompt_command(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    turn_lifecycle: &AcpTurnLifecycle,
    runtime_token: &RuntimeToken,
    runtime_engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
    agent: AcpAgent,
    command: AcpPromptCommand,
) -> Result<()> {
    // ACP's replies do not name their turn: the turn this prompt belongs to
    // is read now, as the runtime takes it up, and every delivery outcome
    // below names it. A Stop waits for this prompt to settle, so no later
    // turn starts before (prompt_delivery.rs).
    let delivery_turn = state.prompt_delivery_turn_of_runtime(session_id, runtime_token);
    let reject_unsent = |err: &anyhow::Error| {
        state.note_prompt_delivery_outcome(
            session_id,
            delivery_turn,
            PromptDeliveryOutcome::Rejected(format!(
                "the {} ACP runtime failed before the prompt was written: {err:#}",
                agent.label()
            )),
        );
    };
    let discovery = if agent == AcpAgent::Gemini {
        Some(GeminiPromptDiscovery::begin(
            runtime_state,
            std::time::Instant::now() + ACP_SESSION_SETUP_TIMEOUT,
        ))
    } else {
        None
    };
    let PreparedAcpSession {
        external_id,
        gemini_config_generation,
    } = match prepare_acp_session_with_budget(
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
        &command,
        AcpSessionPurpose::Prompt,
        None,
        discovery.as_ref(),
    ) {
        Ok(prepared) => prepared,
        Err(err) => {
            set_acp_turn_active(turn_lifecycle, false);
            reject_unsent(&err);
            return Err(err);
        }
    };
    drop(discovery);

    // Kimi can retain any mode across continuation. Set the effective mode
    // before every prompt, including already-running sessions: `default` for
    // a read-only delegation child, the session's own `kimiMode` otherwise.
    if agent == AcpAgent::Kimi {
        set_kimi_mode_gate_armed(runtime_state, false);
        if let Err(err) = state.kimi_effective_mode(session_id).and_then(|mode| {
            configure_kimi_mode(writer, pending_requests, &external_id, mode).and_then(|config| {
                state.admit_kimi_thinking(
                    writer,
                    pending_requests,
                    session_id,
                    &external_id,
                    mode,
                    &config,
                    Some(runtime_token),
                )?;
                // The ACK is the most direct evidence of Kimi's mode, so
                // the displayed mode never lags behind what TermAl set.
                state.record_kimi_current_mode(session_id, runtime_token, mode.as_str())
            })
        }) {
            set_acp_turn_active(turn_lifecycle, false);
            reject_unsent(&err);
            return Err(err);
        }
        // The effective mode is acknowledged for this prompt: from here until
        // the prompt settles, a read-only child (always in `default`) reporting
        // a mode that does not ask is a violation.
        set_kimi_mode_gate_armed(runtime_state, true);
    }

    // Direct test/runtime callers may not pass through `deliver_turn_dispatch`;
    // publishing here is idempotent. Production publishes before channel
    // enqueue so stop cannot race this writer-side activation point.
    set_acp_turn_active(turn_lifecycle, true);
    // Host guidance is a separate wire-only content block, never task text.
    // A retained Gemini conversation can still be awaiting its first frame.
    let guidance_sent = runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned")
        .host_guidance_sent;
    let guidance_owed = gemini_config_generation.is_some()
        && state
            .gemini_conversation(session_id, &external_id)
            .is_some_and(|conversation| conversation.guidance_owed);
    let guidance = if !guidance_sent && (command.resume_session_id.is_none() || guidance_owed) {
        termal_root_mailbox_guidance(state, session_id)
    } else {
        None
    };
    let mut prompt_blocks = Vec::with_capacity(2);
    let observation_turn_generation = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner.find_session_index(session_id).and_then(|index| {
            let record = &inner.sessions[index];
            (record.runtime.matches_runtime_token(runtime_token)
                && record.session.status == SessionStatus::Active
                && !record.runtime_stop_in_progress)
                .then_some(record.active_turn_generation)
        })
    };
    runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned")
        .observation_turn_generation = observation_turn_generation;
    prompt_blocks.push(json!({"type": "text", "text": command.prompt}));
    if let Some(notice) = state.project_environment_notice(session_id) {
        prompt_blocks.push(json!({"type": "text", "text": notice}));
    }
    if let Some(guidance) = &guidance {
        prompt_blocks.push(json!({"type": "text", "text": guidance}));
    }
    let params = json!({ "sessionId": external_id, "prompt": prompt_blocks });
    let prompt_request = if let Some(generation) = gemini_config_generation {
        start_gemini_prompt_request(
            writer,
            pending_requests,
            state,
            session_id,
            runtime_state,
            runtime_token,
            &external_id,
            generation,
            command.resume_session_id.is_none(),
            guidance.is_some(),
            params,
        )
    } else {
        start_acp_json_rpc_request(writer, pending_requests, "session/prompt", params, agent)
    };
    let pending_prompt_request = match prompt_request {
        Ok(pending) => pending,
        Err(err) => {
            set_acp_turn_active(turn_lifecycle, false);
            if !acp_error_is_transport_failure(&err) {
                reject_unsent(&err);
                return Err(err);
            }
            // Part of the request may have reached the runtime: a receipted
            // prompt's delivery is unknown (prompt_delivery.rs).
            state.note_prompt_delivery_outcome(
                session_id,
                delivery_turn,
                PromptDeliveryOutcome::Ambiguous(format!(
                    "writing session/prompt to the {} ACP runtime failed: {err:#}",
                    agent.label()
                )),
            );
            return Err(err);
        }
    };

    if guidance.is_some() {
        runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .host_guidance_sent = true;
    }
    let pending_requests = pending_requests.clone();
    let wait_turn_lifecycle = turn_lifecycle.clone();
    let wait_state = state.clone();
    let wait_session_id = session_id.to_owned();
    let wait_runtime_token = runtime_token.clone();
    let wait_runtime_state = runtime_state.clone();
    std::thread::spawn(move || {
        let result = wait_for_acp_json_rpc_response(
            &pending_requests,
            pending_prompt_request,
            "session/prompt",
            None,
            agent,
        );
        set_acp_turn_active(&wait_turn_lifecycle, false);
        if agent == AcpAgent::Kimi {
            set_kimi_mode_gate_armed(&wait_runtime_state, false);
        }
        // ACP acknowledges a prompt only with its end-of-turn response: a
        // receipted prompt stays handing off until then, and a failed reply
        // leaves its delivery unknown. The outcome names the turn read when
        // the prompt was taken up, never the session's turn now
        // (prompt_delivery.rs).
        wait_state.note_prompt_delivery_outcome(
            &wait_session_id,
            delivery_turn,
            match &result {
                Ok(_) => PromptDeliveryOutcome::Accepted,
                Err(error) => PromptDeliveryOutcome::Ambiguous(format!(
                    "the {} ACP runtime's session/prompt reply failed: {error:#}",
                    agent.label()
                )),
            },
        );

        match result {
            Ok(_) => {
                if let Err(err) = wait_state
                    .finish_turn_ok_if_runtime_matches(&wait_session_id, &wait_runtime_token)
                {
                    eprintln!(
                        "runtime state warning> failed to finalize ACP turn for session `{}`: {err:#}",
                        wait_session_id
                    );
                }
            }
            Err(err) => {
                let _ = wait_state.handle_runtime_exit_if_matches(
                    &wait_session_id,
                    &wait_runtime_token,
                    Some(&format!(
                        "failed to communicate with {} ACP runtime: {err:#}",
                        agent.label()
                    )),
                );
            }
        }
    });

    Ok(())
}

/// Sends the ACP `session/cancel` notification for the active external session.
/// The protocol does not acknowledge this notification; TermAl proves a clean
/// stop by observing the in-flight prompt settle before the grace deadline.
pub(crate) fn handle_acp_cancel_command(
    writer: &mut impl Write,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    agent: AcpAgent,
) -> Result<()> {
    let Some(external_session_id) = runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned")
        .current_session_id
        .clone()
    else {
        // A stop can race initialization or a naturally completed turn. With
        // no active external session there is nothing on the wire to cancel,
        // and failing the writer loop here would unnecessarily discard a
        // persisted session id that remains safe to resume.
        return Ok(());
    };
    write_acp_json_rpc_message(
        writer,
        &json!({
            "jsonrpc": JSON_RPC_VERSION,
            "method": "session/cancel",
            "params": { "sessionId": external_session_id },
        }),
        agent,
    )
}

/// Publishes the in-flight prompt state used by graceful cancellation.
pub(crate) fn set_acp_turn_active(turn_lifecycle: &AcpTurnLifecycle, active: bool) {
    let (active_lock, condvar) = &**turn_lifecycle;
    *active_lock
        .lock()
        .expect("ACP turn lifecycle mutex poisoned") = active;
    condvar.notify_all();
}

/// Waits for the current ACP prompt response to settle within a bounded grace.
pub(crate) fn wait_for_acp_turn_settle(
    turn_lifecycle: &AcpTurnLifecycle,
    timeout: Duration,
) -> bool {
    let (active_lock, condvar) = &**turn_lifecycle;
    let active = active_lock
        .lock()
        .expect("ACP turn lifecycle mutex poisoned");
    if !*active {
        return true;
    }
    let (active, _) = condvar
        .wait_timeout_while(active, timeout, |active| *active)
        .expect("ACP turn lifecycle mutex poisoned while waiting");
    !*active
}
