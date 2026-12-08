// Launching an ACP agent: the dedicated process with its environment and
// its four threads. The writer sends `initialize`, authenticates when the
// agent advertises the method TermAl uses for it, then serves the
// runtime's commands; the stdout reader hands each line to the message
// handler (messages.rs); the stderr reader logs; the exit waiter fails
// what is pending and reports the exit. Also what `initialize` says the
// agent supports. New file, split from acp.rs.

use crate::acp::config_refresh::handle_acp_session_config_refresh_for_runtime_bounded;
use crate::acp::gemini_guards::GeminiPromptDeferred;
use crate::acp::json_rpc::{
    fail_pending_acp_requests, send_acp_json_rpc_request, send_acp_json_rpc_request_inner,
    write_acp_json_rpc_message,
};
use crate::acp::messages::handle_acp_message;
use crate::acp::prompt::{handle_acp_cancel_command, handle_acp_prompt_command};
use crate::acp::session_update::finish_acp_turn_state;
use crate::acp_opencode_config::{
    handle_opencode_config_apply_command, handle_opencode_config_reconcile_command,
};
use crate::claude_read_only_git::apply_read_only_git_environment;
use crate::codex_home::{format_runtime_stderr_prefix, runtime_stderr_timestamp};
use crate::delegation_mcp::{TermalDelegationMcpStdioConfig, termal_agent_process_env_with_role};
use crate::engram_mcp_config::apply_agent_process_env;
use crate::gemini::agy_auth_method;
use crate::project_environment::AppliedProjectEnvironment;
use crate::recorders::{SessionRecorder, TurnRecorder};
use crate::runtime::{
    AcpCapabilities, AcpLaunchOptions, AcpPendingRequestMap, AcpRuntimeCommand, AcpRuntimeState,
    AcpTurnLifecycle, AcpTurnState,
};
#[cfg(windows)]
use crate::runtime_process_tree::root_exit_provider_error;
use crate::runtime_process_tree::{
    DedicatedRuntimeChild, dedicated_provider_command, spawn_dedicated_runtime,
};
#[cfg(all(windows, test))]
use crate::runtime_process_tree::{
    DedicatedWaiterTestCompletion, TEST_DEDICATED_ACP_INITIALIZE_UNTIMED,
    TEST_DEDICATED_ACP_PENDING,
};
use crate::session_runtime::{AcpAgent, AcpRuntimeHandle, RuntimeToken};
use crate::state::{AppState, normalize_local_user_facing_path};
use crate::wire::GeminiApprovalMode;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const ACP_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const ACP_AUTH_TIMEOUT: Duration = Duration::from_secs(30);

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
