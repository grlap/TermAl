// ACP (Agent Client Protocol) runtime implementation.
//
// Covers spawning, session configuration (including agent-specific authority
// reconciliation that must gate prompt dispatch), prompt dispatch,
// message/notification handling, and JSON-RPC request wiring for ACP-protocol
// agents (Gemini CLI, Cursor, OpenCode). Executable discovery and launch
// construction stay in the small agent boundary files. The ACP-specific
// protocol types (`AcpRuntimeCommand`,
// `AcpPromptCommand`, `AcpPendingApproval`, `AcpRuntimeState`, `AcpTurnState`,
// `AcpJsonRpcError`, `AcpResponseError`, `PendingAcpJsonRpcRequest`) stay in
// runtime.rs next to the Codex + Claude types — this file owns only the
// implementation.
//
// Extracted from runtime.rs into its own module so the ACP
// subsystem lives in one place.
//
// Protocol flow contract
// ----------------------
//
// Every ACP session goes through a strictly ordered handshake before it
// can dispatch a prompt. `spawn_acp_runtime` launches the agent
// subprocess and then drives the handshake through these phases in
// sequence, failing the runtime (and the session) if any phase errors:
//
// 1. **initialize** — send `initialize` with our protocol version and
//    capability declaration; receive the agent's capabilities +
//    supported auth methods.
// 2. **authenticate** (optional) — if the agent advertises an auth
//    method, send `authenticate` and wait for success before
//    proceeding. Gemini is the typical caller; Claude Code usually
//    skips this phase.
// 3. **session/resume, session/load, or session/new** — use resume when
//    explicitly advertised, otherwise use explicitly advertised load support.
//    A saved id with neither capability is an error, not permission to probe
//    or start over. Continuation failures preserve the id for every agent;
//    session/new is only for a conversation without an existing external id.
// 4. **session/set_mode** + **session/set_model** — apply the user's
//    saved approval-mode / model preferences before the first prompt
//    so the agent doesn't default to something the user didn't pick.
// 5. **normal operation** — `session/prompt`, `session/request_permission`
//    (from agent → TermAl), `session/update` notifications, etc.
//
// Pending JSON-RPC request ownership
// ----------------------------------
//
// Every outbound request is registered in `PendingAcpJsonRpcRequest`
// before the write hits the wire; the reader thread matches responses
// by `id` and removes the entry. If the subprocess exits before a
// response arrives, the reader thread drains the pending map and
// cancels each entry with a runtime-exit error. Callers that await
// those channels therefore always wake up — no response can be lost
// in the dead-process path.
//
// Timeouts
// --------
//
// The initialize + session/load handshake uses a short timeout
// (`ACP_HANDSHAKE_TIMEOUT`) because a misbehaving agent would
// otherwise keep the session stuck in spawn-pending forever.
// `session/prompt` runs without a hard timeout — agents may
// legitimately take minutes for a single turn — but the writer
// enforces a stdin-write watchdog so a hung pipe fails fast.
//
// Continuity rules for session load/resume
// ---------------------------------------
//
// The pinned agent contracts establish no invalid-id discriminator that
// authorizes replacing conversation memory. Generic error codes, nested hints,
// and prose therefore never trigger automatic session/new or a capability
// downgrade. See docs/features/current-agent-contracts.md for the evidence.

use crate::acp_opencode_config::{
    acp_model_options, current_acp_config_option_value, handle_opencode_config_apply_command,
    handle_opencode_config_reconcile_command, has_acp_config_option_list,
    matching_acp_config_option_value, reconcile_opencode_config,
    record_opencode_config_notification,
};
use crate::acp_permission_summary::summarize_acp_permission_request;
use crate::claude_outstanding_work::EngramObservationProvenance;
use crate::claude_read_only_git::apply_read_only_git_environment;
use crate::codex_home::{format_runtime_stderr_prefix, runtime_stderr_timestamp};
use crate::coordination_instructions::termal_root_mailbox_guidance;
use crate::delegation_mcp::{TermalDelegationMcpStdioConfig, termal_agent_process_env_with_role};
use crate::delegations::read_only_session_delegation_block_locked;
use crate::engram_check_recognition::EngramCommandExit;
use crate::engram_host::EngramHost;
use crate::engram_mcp_config::apply_agent_process_env;
use crate::gemini::{
    GeminiDefaultReset, GeminiObservedModels, agy_auth_method, configure_gemini_acp_session,
    gemini_reset_wire_value,
};
use crate::kimi::{configure_kimi_mode, discover_kimi_thinking_config};
use crate::kimi_questions::{kimi_permission_is_question, kimi_permission_question};
use crate::kimi_read_only::{
    kimi_mode_gate_armed, kimi_mode_keeps_permission_gate, kimi_reported_mode,
    set_kimi_mode_gate_armed,
};
use crate::messages::{message_created_delta_parts_for_indices, push_message_on_record};
use crate::persist::SQLITE_BUSY_TIMEOUT;
use crate::project_environment::AppliedProjectEnvironment;
use crate::prompt_delivery::PromptDeliveryOutcome;
use crate::recorders::{SessionRecorder, TurnRecorder};
use crate::runtime::{
    AcpCapabilities, AcpConfigRefreshError, AcpJsonRpcError, AcpLaunchOptions, AcpPendingApproval,
    AcpPendingRequestMap, AcpPendingResponder, AcpPromptCommand, AcpResponseError,
    AcpRuntimeCommand, AcpRuntimeState, AcpTurnLifecycle, AcpTurnState, GeminiConfigReply,
    JSON_RPC_VERSION, PendingAcpJsonRpcRequest, json_rpc_error_response_message,
    json_rpc_request_message, json_rpc_result_response_message,
};
#[cfg(all(windows, test))]
use crate::runtime_process_tree::DedicatedWaiterTestCompletion;
#[cfg(all(windows, test))]
use crate::runtime_process_tree::TEST_DEDICATED_ACP_INITIALIZE_UNTIMED;
#[cfg(all(windows, test))]
use crate::runtime_process_tree::TEST_DEDICATED_ACP_PENDING;
#[cfg(windows)]
use crate::runtime_process_tree::root_exit_provider_error;
use crate::runtime_process_tree::{
    DedicatedRuntimeChild, dedicated_provider_command, spawn_dedicated_runtime,
};
use crate::session_runtime::{AcpAgent, AcpRuntimeHandle, RuntimeToken};
use crate::state::{AppState, StateInner, normalize_local_user_facing_path};
use crate::turns::{default_cursor_mode, make_preview, stamp_now, summarize_error};
use crate::wire::{
    Agent, Author, CommandStatus, CursorMode, GeminiApprovalMode, OpenCodeApprovalMode,
    SessionStatus,
};
use crate::wire_messages::Message;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const ACP_CANCEL_GRACE: Duration = Duration::from_secs(2);
pub(crate) const MAX_ACP_OPTION_LABEL_CHARS: usize = 200;
pub(crate) const MAX_ACP_OPTION_DESCRIPTION_CHARS: usize = 1_000;
pub(crate) const ACP_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const ACP_AUTH_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const ACP_SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Spawns ACP runtime.
pub(crate) fn spawn_acp_runtime_with_environment(
    state: AppState,
    session_id: String,
    cwd: String,
    agent: AcpAgent,
    gemini_approval_mode: Option<GeminiApprovalMode>,
    engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
    project_environment: &AppliedProjectEnvironment,
    read_only_git: bool,
    session_role: Option<&str>,
) -> Result<AcpRuntimeHandle> {
    // Consumed before any early return, so a failed spawn cannot leave the
    // one-shot test seam armed for a later runtime on the same thread.
    #[cfg(all(test, windows))]
    let initialize_timeout = (!TEST_DEDICATED_ACP_INITIALIZE_UNTIMED
        .with(|untimed| untimed.replace(false)))
    .then_some(ACP_INITIALIZE_TIMEOUT);
    #[cfg(not(all(test, windows)))]
    let initialize_timeout = Some(ACP_INITIALIZE_TIMEOUT);
    if !state.agent_runtime_spawning_enabled {
        bail!("agent runtime spawning is disabled for this AppState");
    }
    let runtime_id = Uuid::new_v4().to_string();
    let cwd = normalize_local_user_facing_path(&cwd);
    let mut command = dedicated_provider_command(|| {
        agent.command(AcpLaunchOptions {
            gemini_approval_mode,
        })
    })?;
    let termal_env = termal_agent_process_env_with_role(
        &session_id,
        &state.local_http_base_url(),
        session_role,
    )?;
    apply_agent_process_env(&mut command, Some(&termal_env), engram_mcp)?;
    project_environment.apply(&mut command);
    apply_read_only_git_environment(read_only_git, &mut command);
    command
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let DedicatedRuntimeChild {
        process,
        stdin,
        stdout,
        stderr,
        #[cfg(windows)]
        tree,
        #[cfg(windows)]
        mut launch_guard,
    } = spawn_dedicated_runtime(&mut command, agent.label())?;
    let (input_tx, input_rx) = mpsc::channel::<AcpRuntimeCommand>();
    let pending_requests: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    #[cfg(all(test, windows))]
    TEST_DEDICATED_ACP_PENDING.with(|observer| {
        if let Some(observer) = observer.borrow_mut().take() {
            let _ = observer.send(pending_requests.clone());
        }
    });
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState::default()));
    let turn_lifecycle: AcpTurnLifecycle = Arc::new((Mutex::new(false), Condvar::new()));
    let runtime_engram_mcp = engram_mcp.cloned();

    {
        let writer_session_id = session_id.clone();
        let writer_state = state.clone();
        let writer_pending_requests = pending_requests.clone();
        let writer_runtime_state = runtime_state.clone();
        let writer_turn_lifecycle = turn_lifecycle.clone();
        let writer_runtime_token = RuntimeToken::Acp(runtime_id.clone());
        let writer_engram_mcp = runtime_engram_mcp.clone();
        let writer_cwd = cwd.clone();
        #[cfg(all(test, windows))]
        let writer_completion = DedicatedWaiterTestCompletion::capture_writer();
        std::thread::spawn(move || {
            #[cfg(all(test, windows))]
            let _writer_completion = writer_completion;
            let mut stdin = stdin;
            let initialize_result = send_acp_json_rpc_request_inner(
                &mut stdin,
                &writer_pending_requests,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {
                        "name": "termal",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "clientCapabilities": {},
                }),
                initialize_timeout,
                agent,
            )
            .and_then(|result| {
                update_acp_runtime_capabilities(&writer_runtime_state, &result);
                maybe_authenticate_acp_runtime(
                    &mut stdin,
                    &writer_pending_requests,
                    &result,
                    agent,
                    &writer_cwd,
                )
            });

            if let Err(err) = initialize_result {
                let _ = writer_state.handle_runtime_exit_if_matches(
                    &writer_session_id,
                    &writer_runtime_token,
                    Some(&format!(
                        "failed to initialize {} ACP session: {err:#}",
                        agent.label()
                    )),
                );
                return;
            }

            while let Ok(command) = input_rx.recv() {
                let command_result = match command {
                    AcpRuntimeCommand::Prompt(prompt) => handle_acp_prompt_command(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_session_id,
                        &writer_runtime_state,
                        &writer_turn_lifecycle,
                        &writer_runtime_token,
                        writer_engram_mcp.as_ref(),
                        agent,
                        prompt,
                    ),
                    AcpRuntimeCommand::JsonRpcMessage(message) => {
                        write_acp_json_rpc_message(&mut stdin, &message, agent)
                    }
                    AcpRuntimeCommand::Cancel => {
                        handle_acp_cancel_command(&mut stdin, &writer_runtime_state, agent)
                    }
                    AcpRuntimeCommand::RefreshSessionConfig {
                        command,
                        response_tx,
                    } => handle_acp_session_config_refresh_for_runtime_bounded(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_session_id,
                        &writer_runtime_state,
                        &writer_runtime_token,
                        writer_engram_mcp.as_ref(),
                        agent,
                        command,
                        response_tx,
                    ),
                    AcpRuntimeCommand::ApplyOpenCodeConfig {
                        selections,
                        execution_deadline,
                        started_tx,
                        proceed_rx,
                        response_tx,
                    } => handle_opencode_config_apply_command(
                        &mut stdin,
                        &writer_pending_requests,
                        &writer_state,
                        &writer_session_id,
                        &writer_runtime_state,
                        agent,
                        selections,
                        execution_deadline,
                        started_tx,
                        proceed_rx,
                        response_tx,
                    ),
                    AcpRuntimeCommand::ReconcileOpenCodeConfig { config_result } => {
                        handle_opencode_config_reconcile_command(
                            &mut stdin,
                            &writer_pending_requests,
                            &writer_state,
                            &writer_session_id,
                            &writer_runtime_state,
                            agent,
                            &config_result,
                        )
                    }
                };

                if let Err(err) = command_result {
                    if err.is::<GeminiPromptDeferred>() {
                        let _ = writer_state.fail_turn_if_runtime_matches(
                            &writer_session_id,
                            &writer_runtime_token,
                            &format!("{err:#}"),
                        );
                        continue;
                    }
                    let _ = writer_state.handle_runtime_exit_if_matches(
                        &writer_session_id,
                        &writer_runtime_token,
                        Some(&format!(
                            "failed to communicate with {} ACP runtime: {err:#}",
                            agent.label()
                        )),
                    );
                    break;
                }
            }
        });
    }

    {
        let reader_session_id = session_id.clone();
        let reader_state = state.clone();
        let reader_pending_requests = pending_requests.clone();
        let reader_runtime_state = runtime_state.clone();
        let reader_input_tx = input_tx.clone();
        let reader_runtime_token = RuntimeToken::Acp(runtime_id.clone());
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut raw_line = String::new();
            let mut turn_state = AcpTurnState::default();
            let mut recorder =
                SessionRecorder::new(reader_state.clone(), reader_session_id.clone());

            loop {
                raw_line.clear();
                let bytes_read = match reader.read_line(&mut raw_line) {
                    Ok(bytes_read) => bytes_read,
                    Err(err) => {
                        let _ = reader_state.fail_turn_if_runtime_matches(
                            &reader_session_id,
                            &reader_runtime_token,
                            &format!(
                                "failed to read stdout from {} ACP runtime: {err}",
                                agent.label()
                            ),
                        );
                        break;
                    }
                };

                if bytes_read == 0 {
                    break;
                }

                let message: Value = match serde_json::from_str(raw_line.trim_end()) {
                    Ok(message) => message,
                    Err(err) => {
                        let _ = reader_state.fail_turn_if_runtime_matches(
                            &reader_session_id,
                            &reader_runtime_token,
                            &format!("failed to parse {} ACP JSON line: {err}", agent.label()),
                        );
                        break;
                    }
                };

                if let Err(err) = handle_acp_message(
                    &message,
                    &reader_state,
                    &reader_session_id,
                    &reader_runtime_token,
                    &reader_pending_requests,
                    &reader_runtime_state,
                    &reader_input_tx,
                    &mut turn_state,
                    &mut recorder,
                    agent,
                ) {
                    let _ = reader_state.fail_turn_if_runtime_matches(
                        &reader_session_id,
                        &reader_runtime_token,
                        &format!("failed to handle {} ACP event: {err:#}", agent.label()),
                    );
                    break;
                }
            }

            fail_pending_acp_requests(
                &reader_pending_requests,
                &format!(
                    "{} ACP runtime stopped while waiting for a pending response",
                    agent.label()
                ),
            );
            let _ = finish_acp_turn_state(&mut recorder, &mut turn_state, agent);
            let _ = recorder.finish_streaming_text();
        });
    }

    {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let label = agent.label().to_lowercase();
                let timestamp = runtime_stderr_timestamp();
                let prefix = format_runtime_stderr_prefix(&label, &timestamp);
                eprintln!("{prefix} {line}");
            }
        });
    }

    {
        let wait_session_id = session_id.clone();
        let wait_state = state.clone();
        let wait_process = process.clone();
        let wait_pending_requests = pending_requests.clone();
        let wait_runtime_token = RuntimeToken::Acp(runtime_id.clone());
        #[cfg(windows)]
        let wait_tree = tree.clone();
        #[cfg(all(test, windows))]
        let waiter_completion = DedicatedWaiterTestCompletion::capture();
        std::thread::spawn(move || {
            #[cfg(all(test, windows))]
            let mut _waiter_completion = waiter_completion;
            let wait_result = wait_process.wait();
            #[cfg(all(test, windows))]
            _waiter_completion.wait_before_cleanup();
            #[cfg(windows)]
            if let Err(error) = wait_tree.terminate(&wait_process, agent.label()) {
                eprintln!("{} tree cleanup failed: {error:#}", agent.label());
                let detail = format!("{} process tree cleanup failed: {error:#}", agent.label());
                fail_pending_acp_requests(&wait_pending_requests, &detail);
                let _ = wait_state.handle_runtime_root_exit_if_matches(
                    &wait_session_id,
                    &wait_runtime_token,
                    root_exit_provider_error(&wait_result, agent.label()).as_deref(),
                );
                return;
            }
            match wait_result {
                Ok(status) if status.success() => {
                    fail_pending_acp_requests(
                        &wait_pending_requests,
                        &format!(
                            "{} ACP runtime exited while waiting for a pending response",
                            agent.label()
                        ),
                    );
                    let _ = wait_state.handle_runtime_root_exit_if_matches(
                        &wait_session_id,
                        &wait_runtime_token,
                        None,
                    );
                }
                Ok(status) => {
                    let detail = format!("{} session exited with status {status}", agent.label());
                    fail_pending_acp_requests(&wait_pending_requests, &detail);
                    let _ = wait_state.handle_runtime_root_exit_if_matches(
                        &wait_session_id,
                        &wait_runtime_token,
                        Some(&detail),
                    );
                }
                Err(err) => {
                    let detail = format!("failed waiting for {} session: {err}", agent.label());
                    fail_pending_acp_requests(&wait_pending_requests, &detail);
                    let _ = wait_state.handle_runtime_root_exit_if_matches(
                        &wait_session_id,
                        &wait_runtime_token,
                        Some(&detail),
                    );
                }
            }
        });
    }

    #[cfg(windows)]
    launch_guard.resume(&process, &tree)?;
    Ok(AcpRuntimeHandle {
        agent,
        runtime_id,
        input_tx,
        process,
        #[cfg(windows)]
        process_tree: Some(tree),
        turn_lifecycle,
    })
}

/// Handles maybe authenticate ACP runtime.
pub(crate) fn maybe_authenticate_acp_runtime(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    initialize_result: &Value,
    agent: AcpAgent,
    workdir: &str,
) -> Result<()> {
    let Some(method_id) = select_acp_auth_method(initialize_result, agent, workdir) else {
        return Ok(());
    };

    let authentication = send_acp_json_rpc_request(
        writer,
        pending_requests,
        "authenticate",
        json!({ "methodId": method_id }),
        ACP_AUTH_TIMEOUT,
        agent,
    );
    if agent == AcpAgent::Kimi {
        authentication
            .context("Kimi authentication failed; run `kimi login` in a terminal, then retry")?;
    } else {
        authentication?;
    }
    Ok(())
}

/// Records ACP runtime capabilities from initialize.
///
/// Only the ACP v1 `agentCapabilities` envelope is authoritative. Omitted
/// capabilities are unsupported; requests never probe an older protocol.
pub(crate) fn update_acp_runtime_capabilities(
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    initialize_result: &Value,
) {
    let supports_session_load = acp_supports_session_load(initialize_result);
    let supports_session_resume = acp_supports_session_resume(initialize_result);
    let mut state = runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned");
    let capabilities = state
        .capabilities
        .get_or_insert_with(AcpCapabilities::default);
    capabilities.supports_session_load = supports_session_load;
    capabilities.supports_session_resume = supports_session_resume;
}

/// Returns whether ACP initialize reported session/load support.
pub(crate) fn acp_supports_session_load(initialize_result: &Value) -> Option<bool> {
    initialize_result
        .pointer("/agentCapabilities/loadSession")
        .and_then(Value::as_bool)
}

/// Returns whether ACP initialize explicitly advertised session/resume.
///
/// ACP v1 represents this capability as an object (`"resume": {}`). Other
/// shapes do not advertise support.
pub(crate) fn acp_supports_session_resume(initialize_result: &Value) -> Option<bool> {
    initialize_result
        .pointer("/agentCapabilities/sessionCapabilities/resume")
        .map(Value::is_object)
}

/// Handles select ACP auth method.
pub(crate) fn select_acp_auth_method(
    initialize_result: &Value,
    agent: AcpAgent,
    _workdir: &str,
) -> Option<String> {
    let methods = initialize_result
        .get("authMethods")
        .and_then(Value::as_array)?;

    let has_method = |target: &str| {
        methods.iter().any(|method| {
            method
                .get("id")
                .and_then(Value::as_str)
                .map(|id| id == target)
                .unwrap_or(false)
        })
    };

    match agent {
        AcpAgent::Cursor => has_method("cursor_login").then_some("cursor_login".to_owned()),
        AcpAgent::Gemini => agy_auth_method(initialize_result),
        // Kimi's terminal login is operator-owned; ACP authenticate only checks
        // existing credentials. Never execute advertised auth commands here.
        AcpAgent::Kimi => has_method("login").then_some("login".to_owned()),
        AcpAgent::OpenCode => None,
    }
}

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
    deadline: std::time::Instant,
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

fn handle_acp_session_config_refresh_for_runtime_bounded(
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

/// Handles ACP message.
pub(crate) fn handle_acp_message(
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    pending_requests: &AcpPendingRequestMap,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    input_tx: &Sender<AcpRuntimeCommand>,
    turn_state: &mut AcpTurnState,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    if let Some(response_id) = message.get("id") {
        if message.get("result").is_some() || message.get("error").is_some() {
            let key = acp_request_id_key(response_id);
            let responder = pending_requests
                .lock()
                .expect("ACP pending requests mutex poisoned")
                .remove(&key);
            if let Some(responder) = responder {
                let response = if let Some(result) = message.get("result") {
                    if let Some(scope) = responder.gemini_config_reply {
                        let mut runtime = runtime_state
                            .lock()
                            .expect("ACP runtime state mutex poisoned");
                        runtime
                            .receive_gemini_config_reply(scope, result, |external_id, config| {
                                state
                                    .observe_gemini_conversation_model(
                                        session_id,
                                        runtime_token,
                                        external_id,
                                        config,
                                    )
                                    .map_err(|error| {
                                        AcpResponseError::GeminiPersistence(format!("{error:#}"))
                                    })
                            })
                            .map(|()| result.clone())
                    } else {
                        Ok(result.clone())
                    }
                } else {
                    let error =
                        parse_acp_json_rpc_error(message.get("error").unwrap_or(&Value::Null));
                    let unsupported = match responder.gemini_config_reply {
                        Some(GeminiConfigReply::Setter(expected)) => runtime_state
                            .lock()
                            .expect("ACP runtime state mutex poisoned")
                            .receive_gemini_effort_refusal(&expected, &error),
                        _ => false,
                    };
                    Err(if unsupported {
                        AcpResponseError::GeminiUnsupportedEffort(error)
                    } else {
                        AcpResponseError::JsonRpc(error)
                    })
                };
                let _ = responder.sender.send(response);
            }
            return Ok(());
        }
    }

    let Some(method) = message.get("method").and_then(Value::as_str) else {
        log_unhandled_acp_event(agent, "ACP message missing method", message);
        return Ok(());
    };

    if message.get("id").is_some() {
        let mut cursor_mode = None;
        if matches!(
            agent,
            AcpAgent::OpenCode | AcpAgent::Gemini | AcpAgent::Cursor
        ) && method == "session/request_permission"
        {
            // Admission uses the same lock as Stop ownership and runtime replacement.
            // This is an unbounded std::mpsc send, not an IO/backpressure wait: keep
            // validation and enqueue indivisible so Stop cannot intervene between them.
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(session_id);
            if agent == AcpAgent::Cursor {
                let index = index.ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
                cursor_mode = Some(
                    inner.sessions[index]
                        .session
                        .cursor_mode
                        .unwrap_or_else(default_cursor_mode),
                );
            }
            let cursor_plan = cursor_mode == Some(CursorMode::Plan);
            let current = index.is_some_and(|index| {
                let record = &inner.sessions[index];
                record.session.agent == agent.agent()
                    && record.runtime.matches_runtime_token(runtime_token)
                    && !record.runtime_stop_in_progress
                    && !matches!(
                        record.session.status,
                        SessionStatus::Stopping | SessionStatus::Idle
                    )
            });
            let refusal = if current && cursor_plan {
                Some(
                    "TermAl refused this tool permission because Cursor is in Plan mode. Continue planning without this operation, or use a writable session in Agent mode to run it.",
                )
            } else if current && agent == AcpAgent::Gemini {
                if read_only_session_delegation_block_locked(&inner, Some(session_id)).is_some() {
                    Some(
                        "Gemini's read-only delegation refused a tool permission grant. Continue with operations allowed by Plan mode, or use a writable session for this operation.",
                    )
                } else {
                    inner.find_session_index(session_id).and_then(|index| {
                        let record = &inner.sessions[index];
                        (record.session.gemini_approval_mode == Some(GeminiApprovalMode::Yolo)
                            && record.runtime_reset_required)
                            .then_some("Gemini's selected Yolo mode is pending a runtime restart and cannot grant this turn's permission. Stop and start a new turn to apply the selected mode.")
                    })
                }
            } else {
                None
            };
            let options = message.pointer("/params/options").and_then(Value::as_array);
            // Cursor Agent/Ask keep their existing handling below. Only Plan
            // refusals use this runtime-fenced response and session notice.
            let outcome = if !current && (agent != AcpAgent::Cursor || cursor_plan) {
                Some(json!({"outcome": "cancelled"}))
            } else if refusal.is_some() {
                Some(
                    options
                        .and_then(|options| {
                            let kinds: &[&str] = if cursor_plan {
                                &["reject_once", "reject_always"]
                            } else {
                                &["reject_once"]
                            };
                            find_acp_permission_option(options, kinds)
                        })
                        .map(|option_id| json!({"outcome":"selected", "optionId":option_id}))
                        .unwrap_or_else(|| json!({"outcome":"cancelled"})),
                )
            } else {
                let option_id = match agent {
                    AcpAgent::OpenCode
                        if opencode_auto_approval_allowed_locked(&inner, session_id) =>
                    {
                        options.and_then(|options| {
                            find_acp_permission_option(options, &["allow_once"])
                        })
                    }
                    AcpAgent::Gemini if gemini_auto_approval_allowed_locked(&inner, session_id) => {
                        options.and_then(|options| acp_single_allow_once_option(options))
                    }
                    _ => None,
                };
                option_id.map(|option_id| json!({"outcome":"selected", "optionId":option_id}))
            };
            if let Some(outcome) = outcome {
                input_tx
                    .send(AcpRuntimeCommand::JsonRpcMessage(
                        json_rpc_result_response_message(
                            message["id"].clone(),
                            json!({"outcome": outcome}),
                        ),
                    ))
                    .map_err(|err| {
                        anyhow!(
                            "failed delivering {} permission response: {err}",
                            agent.label()
                        )
                    })?;
                // A failed handoff returns before any notice is fabricated.
                if let Some(reason) = refusal {
                    note_acp_permission_refusal_locked(state, &mut inner, session_id, reason)?;
                }
                return Ok(());
            }
        }
        // Kimi, in this order, each fenced by the same lock as Stop: a
        // read-only delegation child is answered by its gate
        // (kimi_read_only.rs), which always wins; then a session whose TermAl
        // policy is auto-approve answers ordinary tool asks with exactly one
        // allow-once option, regardless of title (kimi_approvals.rs).
        // Questions and plan decisions remain interactive.
        if agent == AcpAgent::Kimi && method == "session/request_permission" {
            if state.answer_kimi_read_only_permission(
                message,
                session_id,
                runtime_token,
                input_tx,
                &mut turn_state.kimi_read_only,
            )? {
                return Ok(());
            }
            if state.answer_kimi_auto_approval(message, session_id, runtime_token, input_tx)? {
                return Ok(());
            }
        }
        // Agent and Ask use the mode from admission, even if settings change
        // before the generic handler parses the request.
        #[cfg(test)]
        if cursor_mode.is_some()
            && let Some(before_fallback) = turn_state.before_cursor_permission_fallback.take()
        {
            before_fallback(state, session_id);
        }
        return handle_admitted_acp_request(message, input_tx, recorder, agent, cursor_mode);
    }

    if agent == AcpAgent::Gemini
        && method == "session/update"
        && let Some(update) = message.pointer("/params/update")
        && update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .is_some_and(|kind| is_acp_config_update_kind(kind, agent))
    {
        let Some(external_id) = message.pointer("/params/sessionId").and_then(Value::as_str) else {
            return Ok(());
        };
        let mut runtime = runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned");
        if !runtime.accepts_gemini_config_update(update) {
            return Ok(());
        }
        if runtime.current_session_id.as_deref() == Some(external_id) {
            let observed = state
                .observe_gemini_conversation_model(
                    session_id,
                    runtime_token,
                    external_id,
                    &GeminiObservedModels::from_config(update),
                )
                .map_err(|error| AcpResponseError::GeminiPersistence(format!("{error:#}")));
            if let Err(error) = runtime.store_gemini_conversation_config(update, observed) {
                eprintln!("Gemini config notification: {error}");
                return Ok(());
            }
            if runtime.gemini_refresh_active {
                return Ok(());
            }
            if let Err(error) = state.observe_gemini_acp_config(
                session_id,
                Some(runtime_token),
                None,
                update,
                true,
                &runtime,
            ) {
                eprintln!("Gemini config notification could not be saved: {error:#}");
            }
            return Ok(());
        }
        if runtime.current_session_id.is_none()
            && let Some(models) = pending_requests
                .lock()
                .expect("ACP pending requests mutex poisoned")
                .values_mut()
                .find_map(|pending| match &mut pending.gemini_config_reply {
                    Some(GeminiConfigReply::Continuation {
                        external_id: id,
                        models,
                    }) if id == external_id => Some(models),
                    _ => None,
                })
        {
            models.observe(update);
            // Keep scoped config during load without replaying transcript deltas.
            // The writer publishes the catalog after continuation succeeds.
            runtime.store_gemini_config(update.clone());
        }
        return Ok(());
    }

    handle_acp_notification(
        method,
        message,
        state,
        session_id,
        runtime_token,
        runtime_state,
        input_tx,
        turn_state,
        recorder,
        agent,
    )
}

// Direct-handler tests do not have a running reader to perform admission.
#[cfg(test)]
pub(crate) fn handle_acp_request(
    message: &Value,
    state: &AppState,
    session_id: &str,
    input_tx: &Sender<AcpRuntimeCommand>,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    let cursor_mode = if agent == AcpAgent::Cursor {
        Some(state.cursor_mode(session_id)?)
    } else {
        None
    };
    handle_admitted_acp_request(message, input_tx, recorder, agent, cursor_mode)
}

/// Handles an ACP request after admission by the reader.
fn handle_admitted_acp_request(
    message: &Value,
    input_tx: &Sender<AcpRuntimeCommand>,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
    cursor_mode: Option<CursorMode>,
) -> Result<()> {
    let request_id = message
        .get("id")
        .cloned()
        .ok_or_else(|| anyhow!("ACP request missing id"))?;
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("ACP request missing method"))?;
    let params = message.get("params").unwrap_or(&Value::Null);

    match method {
        "session/request_permission" => {
            let options = params
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if agent == AcpAgent::Kimi && kimi_permission_is_question(params, &options) {
                let Some(question) = kimi_permission_question(params, &options) else {
                    // A malformed choice cannot fall back to generic Approve.
                    input_tx
                        .send(AcpRuntimeCommand::JsonRpcMessage(
                            json_rpc_result_response_message(
                                request_id,
                                json!({ "outcome": { "outcome": "cancelled" } }),
                            ),
                        ))
                        .map_err(|err| {
                            anyhow!("failed to dismiss malformed Kimi question: {err}")
                        })?;
                    return Ok(());
                };
                let approval = AcpPendingApproval {
                    question: Some(question),
                    allow_once_option_id: None,
                    allow_always_option_id: None,
                    reject_option_id: find_acp_permission_option(
                        &options,
                        &["reject_once", "reject_always"],
                    ),
                    request_id,
                };
                recorder.push_acp_user_input_request(approval)?;
                return Ok(());
            }

            let (description, detail) = summarize_acp_permission_request(params, agent);
            let approval = AcpPendingApproval {
                question: None,
                allow_once_option_id: find_acp_permission_option(&options, &["allow_once"]),
                allow_always_option_id: find_acp_permission_option(&options, &["allow_always"]),
                // Prefer a one-time refusal. If only persistent refusal exists,
                // deny the effect; the agent owns the scope of that denial.
                reject_option_id: find_acp_permission_option(
                    &options,
                    &["reject_once", "reject_always"],
                ),
                request_id,
            };

            let automatic_option =
                cursor_mode.and_then(|mode| cursor_permission_response_option_id(mode, &approval));
            if let Some(option_id) = automatic_option {
                input_tx
                    .send(AcpRuntimeCommand::JsonRpcMessage(
                        json_rpc_result_response_message(
                            approval.request_id.clone(),
                            json!({
                                "outcome": {
                                    "outcome": "selected",
                                    "optionId": option_id,
                                }
                            }),
                        ),
                    ))
                    .map_err(|err| {
                        anyhow!(
                            "failed to deliver automatic {} approval response: {err}",
                            agent.label()
                        )
                    })?;
            } else {
                recorder.push_acp_approval(
                    &format!("{} needs approval", agent.label()),
                    &description,
                    &detail,
                    approval,
                )?;
            }
        }
        _ => {
            let _ = input_tx.send(AcpRuntimeCommand::JsonRpcMessage(
                json_rpc_error_response_message(
                    request_id.clone(),
                    -32601,
                    format!("unsupported ACP request `{method}`"),
                ),
            ));
            log_unhandled_acp_event(agent, &format!("unhandled ACP request `{method}`"), message);
        }
    }

    Ok(())
}

fn cursor_permission_response_option_id(
    mode: CursorMode,
    approval: &AcpPendingApproval,
) -> Option<String> {
    match mode {
        CursorMode::Agent => approval
            .allow_once_option_id
            .clone()
            .or_else(|| approval.allow_always_option_id.clone()),
        CursorMode::Ask => None,
        // Only direct-handler tests exercise this arm. The reader handles Plan
        // before the generic request path.
        CursorMode::Plan => approval.reject_option_id.clone(),
    }
}

#[cfg(test)]
pub(crate) fn acp_permission_response_option_id(
    agent: AcpAgent,
    state: &AppState,
    session_id: &str,
    approval: &AcpPendingApproval,
) -> Result<Option<String>> {
    match agent {
        AcpAgent::Cursor => Ok(cursor_permission_response_option_id(
            state.cursor_mode(session_id)?,
            approval,
        )),
        AcpAgent::OpenCode => {
            // Policy is session-scoped and cannot change during an active turn.
            // Never promote a one-operation grant to a persistent allow_always.
            let inner = state.inner.lock().expect("state mutex poisoned");
            let allowed = opencode_auto_approval_allowed_locked(&inner, session_id);
            Ok(if allowed {
                approval.allow_once_option_id.clone()
            } else {
                None
            })
        }
        AcpAgent::Gemini | AcpAgent::Kimi => Ok(None),
    }
}

// Gemini's native approval mode is consumed at process launch. A settings
// change marks the existing reset owner; a future Yolo mode is not authority
// for the current process. No additional runtime policy snapshot is needed.
fn gemini_auto_approval_allowed_locked(inner: &StateInner, session_id: &str) -> bool {
    inner.find_session_index(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        record.session.agent == Agent::Gemini
            && record.session.status == SessionStatus::Active
            && !record.runtime_stop_in_progress
            && !record.runtime_reset_required
            && record.session.gemini_approval_mode == Some(GeminiApprovalMode::Yolo)
            && read_only_session_delegation_block_locked(inner, Some(session_id)).is_none()
    })
}

// Reasons are bounded static policy text. Identity and Stop remain locked
// through answer handoff and the existing id/stamp/commit/delta owners.
fn note_acp_permission_refusal_locked(
    state: &AppState,
    inner: &mut StateInner,
    session_id: &str,
    reason: &'static str,
) -> Result<()> {
    let index = inner
        .find_session_index(session_id)
        .expect("current ACP session");
    let message = Message::Text {
        attachments: Vec::new(),
        id: inner.next_message_id(),
        timestamp: stamp_now(),
        author: Author::System,
        text: reason.to_owned(),
        expanded_text: None,
        source: None,
    };
    let record = inner
        .session_mut_by_index(index)
        .expect("current ACP session");
    if record.runtime_projection_allowed() {
        record.session.preview = make_preview(reason);
    }
    let message_index = push_message_on_record(record, message);
    let creates = message_created_delta_parts_for_indices(record, vec![message_index]);
    let revision = state.commit_persisted_delta_locked(inner)?;
    state.publish_message_created_delta_parts(inner, revision, creates);
    Ok(())
}

fn opencode_auto_approval_allowed_locked(inner: &StateInner, session_id: &str) -> bool {
    inner.find_session_index(session_id).is_some_and(|index| {
        let record = &inner.sessions[index];
        // A pending manual card suspends auto-approval until status returns Active.
        record.session.agent == Agent::OpenCode
            && record.session.status == SessionStatus::Active
            && !record.runtime_stop_in_progress
            && record.session.opencode_approval_mode.unwrap_or_default()
                == OpenCodeApprovalMode::AutoApprove
            && read_only_session_delegation_block_locked(inner, Some(session_id)).is_none()
    })
}

/// Handles ACP notification.
pub(crate) fn handle_acp_notification(
    method: &str,
    message: &Value,
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    input_tx: &Sender<AcpRuntimeCommand>,
    turn_state: &mut AcpTurnState,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    match method {
        "session/update" => {
            let generation = runtime_state
                .lock()
                .expect("ACP runtime state mutex poisoned")
                .observation_turn_generation;
            recorder.set_observation_provenance(match generation {
                Some(turn_generation) => EngramObservationProvenance::Runtime {
                    token: runtime_token.clone(),
                    turn_generation,
                },
                None => EngramObservationProvenance::Ambient,
            });
            if runtime_state
                .lock()
                .expect("ACP runtime state mutex poisoned")
                .is_loading_history
            {
                return Ok(());
            }

            let Some(update) = message.pointer("/params/update") else {
                log_unhandled_acp_event(agent, "ACP session/update missing params.update", message);
                return Ok(());
            };
            if agent == AcpAgent::Kimi {
                // The read-only gate's evidence: streamed arguments before a
                // permission request, and the rawInput reported after it.
                if let Some(mismatch) = turn_state.kimi_read_only.observe(update) {
                    state.stop_kimi_read_only_violation(
                        session_id,
                        runtime_token,
                        input_tx,
                        &format!(
                            "Kimi ran `{}` with arguments other than the ones TermAl approved for this read-only delegation, so TermAl stopped the turn",
                            mismatch.title
                        ),
                    )?;
                }
                let reported_mode = kimi_reported_mode(update);
                // Enforcement comes before the display record below, so a
                // failure to persist the display can never skip the Cancel.
                // Only inside the prompt window that began with TermAl's own
                // effective-mode ACK: a mode Kimi reports during session setup
                // is about to be replaced, and the ACK itself refuses the
                // prompt if it is not. Only a read-only child, whose effective
                // mode is always `default`, is stopped.
                if let Some(mode) = reported_mode
                    .as_deref()
                    .filter(|mode| !kimi_mode_keeps_permission_gate(mode))
                    .filter(|_| kimi_mode_gate_armed(runtime_state))
                {
                    state.stop_kimi_read_only_violation(
                        session_id,
                        runtime_token,
                        input_tx,
                        &format!(
                            "Kimi switched to `{mode}` mode, in which it acts without asking, so TermAl stopped this read-only delegation's turn"
                        ),
                    )?;
                }
                // The reported mode is shown to the user; it never decides an
                // approval or changes the session's chosen mode.
                if let Some(mode) = reported_mode.as_deref() {
                    state.record_kimi_current_mode(session_id, runtime_token, mode)?;
                }
            }
            if agent == AcpAgent::Kimi
                && update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| is_acp_config_update_kind(kind, agent))
            {
                return state.sync_kimi_config_observation(
                    session_id,
                    update,
                    None,
                    Some(runtime_token),
                    true,
                );
            }
            if agent == AcpAgent::OpenCode
                && update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| is_acp_config_update_kind(kind, agent))
            {
                record_opencode_config_notification(runtime_state, update);
            }
            handle_acp_session_update(
                update, state, session_id, input_tx, turn_state, recorder, agent,
            )?;
        }
        "error" => {
            let payload = message.get("params").unwrap_or(message);
            let detail = summarize_error(payload);
            state.fail_turn_if_runtime_matches(session_id, runtime_token, &detail)?;
        }
        _ => {
            log_unhandled_acp_event(
                agent,
                &format!("unhandled ACP notification `{method}`"),
                message,
            );
        }
    }

    Ok(())
}

/// Returns whether an ACP session update carries dynamic config options.
///
/// Both the reader-side OpenCode wake-up path and the writer-side dispatcher
/// must use this predicate so a newly supported protocol spelling cannot wake
/// only one half of the model-dependent config flow.
/// Gemini and Kimi also use ACP's singular spelling.
pub(crate) fn is_acp_config_update_kind(kind: &str, agent: AcpAgent) -> bool {
    matches!(kind, "config_options_update" | "config_update")
        || (matches!(agent, AcpAgent::Gemini | AcpAgent::Kimi) && kind == "config_option_update")
}

/// Refines any earlier ACP tool start and completes its command card without
/// synthesizing a retroactive start when a terminal frame arrives first.
fn finish_acp_tool_call(
    recorder: &mut SessionRecorder,
    key: &str,
    command: &str,
    ran: Option<&str>,
    cwd: Option<&str>,
    update: &Value,
    agent: AcpAgent,
    exit: EngramCommandExit,
) -> Result<()> {
    recorder.command_described(key, ran, cwd)?;
    recorder.command_completed_with_reported_command(
        key,
        command,
        ran,
        &summarize_acp_tool_output(update, agent),
        acp_tool_status(update),
        exit,
    )
}

/// Handles ACP session update.
pub(crate) fn handle_acp_session_update(
    update: &Value,
    state: &AppState,
    session_id: &str,
    input_tx: &Sender<AcpRuntimeCommand>,
    turn_state: &mut AcpTurnState,
    recorder: &mut SessionRecorder,
    agent: AcpAgent,
) -> Result<()> {
    let Some(update_type) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return Ok(());
    };

    match update_type {
        "agent_thought_chunk" => {
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                turn_state.thinking_buffer.push_str(text);
            }
        }
        "agent_message_chunk" => {
            finish_acp_thinking(recorder, turn_state, agent)?;
            let next_message_id = update
                .get("messageId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if turn_state.current_agent_message_id != next_message_id {
                recorder.finish_streaming_text()?;
                turn_state.current_agent_message_id = next_message_id;
            }
            if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                recorder.text_delta(text)?;
            }
        }
        "tool_call" => {
            finish_acp_thinking(recorder, turn_state, agent)?;
            recorder.finish_streaming_text()?;
            if let Some((key, command)) = acp_tool_identity(update) {
                let (ran, cwd) = (acp_tool_command(update), acp_tool_cwd(update));
                match update.get("status").and_then(Value::as_str) {
                    Some("completed" | "failed" | "error") => {
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            &command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramHost::acp_command_exit(agent, update),
                        )?;
                    }
                    Some("cancelled" | "canceled") => {
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            &command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramCommandExit::Unknown,
                        )?;
                    }
                    status => {
                        // Kimi's pending create is the placeholder its provider streams
                        // the call's arguments into; the call is dispatched only by the
                        // later frame that carries its input, and a command registered
                        // from the placeholder would begin a check before its first
                        // snapshot (`named_late` in the turn's checks).
                        if agent != AcpAgent::Kimi || status != Some("pending") {
                            recorder.command_started_in(&key, &command, ran, cwd)?;
                        }
                    }
                }
            }
        }
        "tool_call_update" => {
            finish_acp_thinking(recorder, turn_state, agent)?;
            if let Some((key, command)) = acp_tool_identity(update) {
                let (ran, cwd) = (acp_tool_command(update), acp_tool_cwd(update));
                match update.get("status").and_then(Value::as_str) {
                    Some("pending") | Some("in_progress") => {
                        // Kimi streams the call's arguments as content-only
                        // updates before dispatch; one carrying the call's
                        // input is its start (or re-states it).
                        if agent != AcpAgent::Kimi || update.get("rawInput").is_some() {
                            recorder.command_started_in(&key, &command, ran, cwd)?;
                        }
                    }
                    Some("completed" | "failed" | "error") => {
                        // What the call ran, or where, may be told only as
                        // it ends.
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            &command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramHost::acp_command_exit(agent, update),
                        )?;
                    }
                    Some("cancelled" | "canceled") => {
                        finish_acp_tool_call(
                            recorder,
                            &key,
                            &command,
                            ran,
                            cwd,
                            update,
                            agent,
                            EngramCommandExit::Unknown,
                        )?;
                    }
                    // An update without a status may still say what the call
                    // runs, or where.
                    _ => recorder.command_described(&key, ran, cwd)?,
                }
            }
        }
        kind if is_acp_config_update_kind(kind, agent) => {
            if agent == AcpAgent::Kimi {
                bail!("Kimi config notifications require runtime identity");
            }
            if agent == AcpAgent::OpenCode {
                input_tx
                    .send(AcpRuntimeCommand::ReconcileOpenCodeConfig {
                        config_result: update.clone(),
                    })
                    .map_err(|err| {
                        anyhow!("failed to queue OpenCode config reconciliation: {err}")
                    })?;
            } else {
                // Kimi uses the runtime-fenced notification path above. Keep
                // the other adapters' existing full-replacement semantics.
                state.sync_session_model_options(
                    session_id,
                    current_acp_config_option_value(update, "model"),
                    acp_model_options(update, agent),
                )?;
                if agent == AcpAgent::Cursor {
                    state.sync_session_cursor_mode(session_id, acp_cursor_mode(update))?;
                }
            }
        }
        "available_commands_update" => {}
        "current_mode_update" if agent == AcpAgent::Kimi => {
            // Kimi mode is enforced by the pre-prompt manual approval ACK,
            // never adopted as a TermAl auto-approval policy.
        }
        "mode_update" => {
            if agent == AcpAgent::Cursor {
                state.sync_session_cursor_mode(session_id, acp_cursor_mode(update))?;
            }
        }
        other => {
            log_unhandled_acp_event(
                agent,
                &format!("unhandled ACP session/update `{other}`"),
                update,
            );
        }
    }

    Ok(())
}

/// Finishes ACP turn state.
fn finish_acp_turn_state(
    recorder: &mut SessionRecorder,
    turn_state: &mut AcpTurnState,
    agent: AcpAgent,
) -> Result<()> {
    finish_acp_thinking(recorder, turn_state, agent)?;
    recorder.finish_streaming_text()
}

/// Finishes ACP thinking.
fn finish_acp_thinking(
    recorder: &mut SessionRecorder,
    turn_state: &mut AcpTurnState,
    agent: AcpAgent,
) -> Result<()> {
    if turn_state.thinking_buffer.trim().is_empty() {
        turn_state.thinking_buffer.clear();
        return Ok(());
    }

    let lines = turn_state
        .thinking_buffer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    turn_state.thinking_buffer.clear();
    if lines.is_empty() {
        return Ok(());
    }
    recorder.push_thinking(&format!("{} is thinking", agent.label()), lines)
}

/// Handles ACP tool identity.
fn acp_tool_identity(update: &Value) -> Option<(String, String)> {
    let key = update.get("toolCallId").and_then(Value::as_str)?.to_owned();
    let command = acp_tool_command(update)
        .map(str::to_owned)
        .or_else(|| {
            let title = update.get("title").and_then(Value::as_str)?;
            let kind = update.get("kind").and_then(Value::as_str);
            Some(match kind {
                Some(kind) => format!("{title} ({kind})"),
                None => title.to_owned(),
            })
        })
        .unwrap_or_else(|| "Tool call".to_owned());
    Some((key, command))
}

/// The command line an ACP tool call says it runs, when it says; its title
/// only names the call.
fn acp_tool_command(update: &Value) -> Option<&str> {
    update.pointer("/rawInput/command").and_then(Value::as_str)
}

/// The directory an ACP tool call says its command runs in, when it says.
fn acp_tool_cwd(update: &Value) -> Option<&str> {
    update.pointer("/rawInput/cwd").and_then(Value::as_str)
}

/// The output text a Kimi terminal tool update carries. Kimi 2.1.1 sends
/// `rawOutput` as the command's combined output in a bare string — with no
/// stdout, stderr or exitCode fields — and the same text again as the update's
/// first text content block; other ACP agents carry a `rawOutput` object.
pub(crate) fn acp_kimi_tool_output_text(update: &Value) -> Option<String> {
    if let Some(text) = update.get("rawOutput").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    update
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|entry| entry.pointer("/content/text").and_then(Value::as_str))
        .map(str::to_owned)
}

/// Summarizes ACP tool output.
pub(crate) fn summarize_acp_tool_output(update: &Value, agent: AcpAgent) -> String {
    if agent == AcpAgent::Kimi {
        if let Some(text) = acp_kimi_tool_output_text(update) {
            return text;
        }
    }
    let Some(raw_output) = update.get("rawOutput") else {
        return String::new();
    };

    let stdout = raw_output
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stderr = raw_output
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !stdout.is_empty() || !stderr.is_empty() {
        if stdout.is_empty() {
            return stderr.to_owned();
        }
        if stderr.is_empty() {
            return stdout.to_owned();
        }
        return format!("{stdout}\n{stderr}");
    }

    serde_json::to_string_pretty(raw_output).unwrap_or_else(|_| raw_output.to_string())
}

/// Handles ACP tool status.
pub(crate) fn acp_tool_status(update: &Value) -> CommandStatus {
    match update.get("status").and_then(Value::as_str) {
        Some("completed") => {
            // ACP completion is successful even for tools with no shell exit
            // code. Keep the existing explicit nonzero-code failure signal;
            // other rawOutput fields are arbitrary tool data, not ACP status.
            if update
                .pointer("/rawOutput/exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            {
                CommandStatus::Error
            } else {
                CommandStatus::Success
            }
        }
        Some("failed") | Some("error") | Some("cancelled") | Some("canceled") => {
            CommandStatus::Error
        }
        _ => CommandStatus::Running,
    }
}

/// Parses cursor mode ACP value.
fn parse_cursor_mode_acp_value(value: &str) -> Option<CursorMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "agent" => Some(CursorMode::Agent),
        "ask" => Some(CursorMode::Ask),
        "plan" => Some(CursorMode::Plan),
        _ => None,
    }
}

/// Handles ACP cursor mode.
fn acp_cursor_mode(update: &Value) -> Option<CursorMode> {
    current_acp_config_option_value(update, "mode")
        .or_else(|| {
            update
                .get("mode")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            update
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .and_then(|value| parse_cursor_mode_acp_value(&value))
}

/// The one option a request offers whose kind is exactly `allow_once`. Zero
/// or two or more mean the request is a choice (a question's answers) or
/// unknown, and it stays manual. `allow_always` is never selected.
pub(crate) fn acp_single_allow_once_option(options: &[Value]) -> Option<String> {
    let mut allow_once = options
        .iter()
        .filter(|option| option.get("kind").and_then(Value::as_str) == Some("allow_once"));
    let option = allow_once.next()?;
    if allow_once.next().is_some() {
        return None;
    }
    option
        .get("optionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Selects an exact ACP v1 kind and returns its opaque optionId unchanged.
/// Neither display text nor identifier spelling grants permission authority.
pub(crate) fn find_acp_permission_option(options: &[Value], kinds: &[&str]) -> Option<String> {
    kinds.iter().find_map(|kind| {
        options.iter().find_map(|option| {
            if option.get("kind").and_then(Value::as_str) != Some(*kind) {
                return None;
            }
            option
                .get("optionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
    })
}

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
                AdmittedGeminiPrompt(frame)
            };
            admitted.write(writer).map_err(transport)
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
fn send_acp_json_rpc_request_inner(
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
fn acp_request_id_key(id: &Value) -> String {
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

fn log_unhandled_acp_event(agent: AcpAgent, context: &str, message: &Value) {
    eprintln!(
        "{} acp diagnostic> {context}: {message}",
        agent.label().to_lowercase()
    );
}
