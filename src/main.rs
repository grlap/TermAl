/*
Backend composition guide
main.rs owns three top-level concerns:
  1. selecting the process mode
  2. assembling the HTTP router
  3. declaring the backend's modules and re-exporting their items
High-level flow:
CLI args
  -> run()
     -> server    -> run_server() -> app_router() -> AppState + HTTP/SSE handlers
     -> repl      -> run_turn_blocking() -> recorder callbacks -> stdout
     -> delegation-mcp -> run_delegation_mcp_bridge_with_options() -> parent-scoped MCP tools
     -> sessions / mailbox -> run_coordination_cli() -> loopback mailbox and session tools
Most files are modules, and main.rs imports what they share with `use x::*;`, so
shared backend types stay reachable by their bare names without a dense web of
pub mod exports. The behavior is split across
src/api/, src/state/, src/runtime/, src/turns.rs, src/remote/,
src/orchestrators/, and the Telegram relay in src/telegram/.
*/

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Every `eprintln!` in the crate, in every module,
// goes through the host console log (host/log.rs): in server mode each line
// gets a UTC timestamp and recurring diagnostics are rate limited per kind.
macro_rules! eprintln {
    () => {
        $crate::host::log::host_log_line(::std::format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::host::log::host_log_line(::std::format_args!($($arg)*))
    };
}

#[cfg(test)]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
mod host;
#[cfg(test)]
use host::command::Command;
#[cfg(windows)]
mod windows_native;
#[cfg(test)]
use std::convert::Infallible;
#[cfg(test)]
use std::fs;
use std::io::{self, Write};
#[cfg(test)]
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
#[cfg(test)]
use std::path::{Path as FsPath, PathBuf};
#[cfg(test)]
use std::process::{Child, Stdio};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc::{self, Sender};
#[cfg(test)]
use std::sync::{Condvar, LazyLock, Mutex, OnceLock, RwLock};
#[cfg(test)]
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::extract::DefaultBodyLimit;
#[cfg(test)]
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::HeaderValue;
#[cfg(test)]
use axum::http::StatusCode;
#[cfg(test)]
use axum::response::sse::{Event, Sse};
#[cfg(test)]
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
#[cfg(test)]
use base64::Engine as _;
#[cfg(test)]
use notify::{Event as NotifyEvent, EventKind as NotifyEventKind};
#[cfg(test)]
use rusqlite::OptionalExtension;
#[cfg(test)]
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::{Value, json};
#[cfg(test)]
use sha2::{Digest, Sha256};
#[cfg(test)]
use shared_child::SharedChild;
use tokio::net::TcpListener;
#[cfg(test)]
use tokio::sync::broadcast;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
#[cfg(test)]
use uuid::Uuid;

const MAX_IMAGE_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
const MAX_JSON_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILE_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// Starts the backend entrypoint. A delegation's Codex keeper is selected
/// first, before any runtime thread exists, and leaves without one.
fn main() {
    #[cfg(target_os = "linux")]
    if let Some(code) = codex::run_codex_keeper_if_requested() {
        std::process::exit(code);
    }
    run_main();
}

#[tokio::main]
async fn run_main() {
    capture_federation_process_image();
    process_limits::configure_process_open_file_limit();
    ignore_sigpipe();
    if let Err(err) = run().await {
        eprintln!("fatal: {err:#}");
        // Usage errors of the coordination CLI exit with 2; every other
        // failure keeps the historical exit code 1.
        std::process::exit(coordination_cli_exit_code(&err));
    }
}

/// Ignores SIGPIPE process-wide so writes to a closed child pipe (e.g. a
/// dead shared Codex app-server) return `ErrorKind::BrokenPipe` instead of
/// terminating TermAl. Rust's stdlib leaves SIGPIPE at `SIG_DFL` for shell
/// pipeline compatibility, which is fatal for a server that supervises
/// long-lived child processes — without this, a Codex crash silently kills
/// TermAl before the runtime supervisor in `src/codex/` can run its
/// cleanup paths and respawn the child.
#[cfg(unix)]
fn ignore_sigpipe() {
    // SAFETY: setting a process-wide signal disposition once, immediately
    // after tokio starts and before any code writes to a child pipe. No
    // thread inspects the previous handler so the return value is ignored.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

#[cfg(not(unix))]
fn ignore_sigpipe() {}

/// Runs the selected entry-point mode: the HTTP server (default), an
/// interactive REPL, the stdio delegation MCP bridge, or the one-shot
/// coordination CLI (`sessions` / `mailbox`) that talks to a running server.
async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match Mode::parse(args)? {
        Mode::Server => run_server().await,
        Mode::Repl { agent } => run_repl(agent),
        Mode::DelegationMcp {
            parent_session_id,
            base_url,
            compact_tools,
        } => tokio::task::spawn_blocking(move || {
            run_delegation_mcp_bridge_with_options(
                parent_session_id,
                base_url.unwrap_or_else(default_termal_http_base_url),
                compact_tools,
            )
        })
        .await
        .map_err(|err| anyhow!("delegation MCP bridge task failed: {err}"))?,
        Mode::CoordinationCli(invocation) => {
            tokio::task::spawn_blocking(move || run_coordination_cli(invocation))
                .await
                .map_err(|err| anyhow!("coordination CLI task failed: {err}"))?
        }
    }
}

/// Runs the backend server.
async fn run_server() -> Result<()> {
    host::log::enable_host_console();
    let boot_started = std::time::Instant::now();
    let cwd_path = std::env::current_dir().context("failed to resolve current directory")?;
    let ui_dist_dir = cwd_path.join("ui").join("dist");
    let ui_index_file = ui_dist_dir.join("index.html");
    let cwd = cwd_path
        .to_str()
        .context("current directory is not valid UTF-8")?
        .to_owned();

    let port = std::env::var("TERMAL_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(8787);
    let address = SocketAddr::from(([127, 0, 0, 1], port));

    // The data directory's instance lock is taken before anything is loaded
    // and held until the process exits, after every background writer.
    let state = AppState::new_server(cwd.clone())?;
    let static_files = Router::new()
        .fallback_service(
            ServeDir::new(ui_dist_dir).not_found_service(ServeFile::new(ui_index_file)),
        )
        .layer(axum::middleware::from_fn(output_limit_http_guard));
    let app = app_router(state.clone())
        .fallback_service(static_files)
        .layer(axum::middleware::from_fn(output_size_http_observer))
        // Last response adapter, including static fallback and compressed bodies.
        .layer(axum::middleware::from_fn(chunk_http_response_writes));

    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind backend to {address}"))?;
    disable_socket_inheritance(&listener);
    let bound = listener
        .local_addr()
        .context("failed to read local backend address")?;
    state.set_local_http_base_url(format!("http://{bound}"));
    state.prepare_codex_account_restore();
    eprintln!(
        "startup> listener bound elapsed_ms={}",
        boot_started.elapsed().as_millis()
    );

    run_bound_server(
        state,
        listener,
        app,
        shutdown_signal(),
        true,
        Some((bound, cwd.as_str())),
        #[cfg(test)]
        None,
    )
    .await
}

/// Runs a bound server instance through its boot workers, HTTP serving,
/// ordered shutdown phase journaling, durability drains and cleanup.
async fn run_bound_server(
    state: AppState,
    listener: TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()>,
    install_global_lifecycle_hook: bool,
    startup_banner: Option<(SocketAddr, &str)>,
    #[cfg(test)] on_shutdown_phase: Option<tokio::sync::mpsc::UnboundedSender<HostShutdownPhase>>,
) -> Result<()> {
    let shutdown_state = state.clone();
    // Restore the full inventory on the owned boot worker. Its publication
    // prepares per-session readiness before dependent requests can observe it.
    // Independent HTTP routes can serve throughout, and resumed runtimes see
    // the already-bound base URL.
    let post_listen_boot_worker = state.start_post_listen_boot()?;
    // Bound, with recovery started: the journal's own thread records this boot
    // and, from then on, how this instance ends.
    let host_lifecycle = if install_global_lifecycle_hook {
        HostLifecycle::start(&state)
    } else {
        HostLifecycle::start_with_global_hook(&state, false)
    };
    let phase_recorder = host_lifecycle
        .as_ref()
        .map(HostLifecycleRuntime::phase_recorder);
    let federation_runtime = start_federation_runtime(state.clone());
    let utilization_runtime = host::utilization::Runtime::start(state.clone())
        .context("failed to start host utilization sampler")?;

    if let Some((bound, cwd)) = startup_banner {
        println!("TermAl backend");
        println!("listening: http://{bound}");
        println!("default cwd: {cwd}");
        println!("ui proxy target: /api");
    }

    #[cfg(not(test))]
    {
        let reconcile_state = state.clone();
        let _telegram_reconcile_task = tokio::task::spawn_blocking(move || {
            reconcile_state.reconcile_telegram_relay_from_saved_settings();
        });
    }

    async fn record_phase(
        recorder: Option<&HostLifecyclePhaseRecorder>,
        phase: HostShutdownPhase,
        #[cfg(test)] on_shutdown_phase: Option<
            &tokio::sync::mpsc::UnboundedSender<HostShutdownPhase>,
        >,
    ) {
        if let Some(recorder) = recorder {
            recorder.record_phase(phase).await;
        }
        #[cfg(test)]
        if let Some(tx) = on_shutdown_phase {
            let _ = tx.send(phase);
        }
    }

    // Compose the graceful-shutdown future:
    //   1. Wait for Ctrl+C / SIGTERM (or the caller-supplied shutdown future).
    //   2. Record `signal`, notify live SSE handlers and retire workers.
    //   3. Record `httpDrain` before `serve_http_with_panic_context` drains connections.
    //
    // Step 2 is mandatory: the SSE handler in `api/sse.rs::state_events`
    // holds `broadcast::Receiver` clones for the state/delta/file event
    // channels, and its loop only exits on `RecvError::Closed`. The
    // matching `Sender` halves live on `AppState`, and we deliberately
    // keep the `shutdown_state` clone alive for the post-serve persist
    // drain — so without an explicit notify, `with_graceful_shutdown`
    // would block forever waiting for SSE streams that never finish.
    // See bugs.md "Graceful shutdown blocks forever waiting for SSE
    // streams to drain".
    let shutdown_state_for_signal = shutdown_state.clone();
    let signal_recorder = phase_recorder.clone();
    #[cfg(test)]
    let signal_phase_observer = on_shutdown_phase.clone();
    let graceful_shutdown_future = async move {
        shutdown.await;
        record_phase(
            signal_recorder.as_ref(),
            HostShutdownPhase::Signal,
            #[cfg(test)]
            signal_phase_observer.as_ref(),
        )
        .await;
        // Sticky `watch`-based signal: SSE handlers subscribed before this
        // point see the value flip via `changed()`, and handlers that begin
        // setup AFTER this point observe the `true` value on their initial
        // `borrow_and_update()` pre-check — see api/sse.rs::state_events.
        shutdown_state_for_signal.trigger_shutdown_signal();
        record_phase(
            signal_recorder.as_ref(),
            HostShutdownPhase::HttpDrain,
            #[cfg(test)]
            signal_phase_observer.as_ref(),
        )
        .await;
    };
    let result = serve_http_with_panic_context(listener, app, graceful_shutdown_future)
        .await
        .context("backend server failed");
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::Federation,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    federation_runtime.shutdown().await;
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::Utilization,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    utilization_runtime.shutdown().await;
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::BootWorker,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    match tokio::task::spawn_blocking(move || post_listen_boot_worker.join()).await {
        Ok(Ok(())) => {}
        _ => eprintln!("startup> post-listen boot worker join failed during shutdown"),
    }
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::Telegram,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    #[cfg(not(test))]
    shutdown_state.stop_telegram_relay_runtime();

    // Graceful-shutdown drain: block until the background persist thread
    // has written every queued mutation to SQLite. Without this the
    // window between "commit_locked fires" and "row durably in SQLite"
    // can drop the last streamed message on a Ctrl+C / SIGTERM, which
    // makes the assistant's last reply disappear from the UI on the
    // next reconnect (the reconnect snapshot has it missing). See
    // bugs.md "Server restart without browser refresh can lose the
    // last streamed message". Hard kills (SIGKILL, power loss) still
    // race the same window — graceful shutdown only covers the
    // user-initiated restart path.
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::Persist,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    let persist_result = shutdown_state.shutdown_persist_checked();
    if let Err(err) = &persist_result {
        eprintln!("[termal] final synchronous persist failed during graceful shutdown: {err:#}");
    }
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::Capture,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    let capture_result = if shutdown_state.capture_lifetime.stop_and_join() {
        Ok(())
    } else {
        Err(anyhow!(
            "capture_cleanup_pending: host capture cleanup has not completed"
        ))
    };
    let result = result.and(persist_result).and(capture_result);
    record_phase(
        phase_recorder.as_ref(),
        HostShutdownPhase::StateBroadcast,
        #[cfg(test)]
        on_shutdown_phase.as_ref(),
    )
    .await;
    shutdown_state.shutdown_state_broadcast_blocking();
    if let Some(lifecycle) = host_lifecycle {
        let outcome = if result.is_ok() {
            HostShutdownOutcome::Graceful
        } else {
            HostShutdownOutcome::Fatal
        };
        let _ = tokio::task::spawn_blocking(move || lifecycle.finish(outcome)).await;
    }

    // Drop the AppState (which contains reqwest::blocking::Client) on a
    // regular thread so its internal Tokio runtime isn't dropped inside our
    // async context — that would panic with "Cannot drop a runtime in a
    // context where blocking is not allowed".
    std::thread::spawn(move || drop(shutdown_state))
        .join()
        .expect("shutdown cleanup thread panicked");

    result
}

/// Resolves on the first Ctrl+C or SIGTERM. Used as the
/// `with_graceful_shutdown` future for `axum::serve` so the HTTP
/// server stops accepting new connections and waits for in-flight
/// requests to finish before the persist drain runs.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            eprintln!("failed to listen for Ctrl+C shutdown signal: {err}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                eprintln!("failed to listen for SIGTERM shutdown signal: {err}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// Builds the application router.
fn app_router(state: AppState) -> Router {
    app_router_with_acceptance_policy_limiter(state, AcceptancePolicyLimiter::new(2, 1))
}

fn app_router_with_acceptance_policy_limiter(
    state: AppState,
    policy_limiter: AcceptancePolicyLimiter,
) -> Router {
    let cors = CorsLayer::new()
        .allow_origin([
            HeaderValue::from_static("http://127.0.0.1:8787"),
            HeaderValue::from_static("http://localhost:8787"),
        ])
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::PUT,
            axum::http::Method::PATCH,
            axum::http::Method::DELETE,
        ])
        .allow_headers([axum::http::header::ACCEPT, axum::http::header::CONTENT_TYPE]);

    Router::new()
        .route("/api/health", get(health))
        .route("/api/codex/account", post(codex_account_action))
        .route(
            "/api/diagnostics/persistence",
            get(get_persistence_diagnostics),
        )
        .route(
            "/api/diagnostics/host-lifecycle",
            get(get_host_lifecycle_diagnostics),
        )
        .route(
            "/api/diagnostics/runtime-observations",
            get(get_runtime_observation_counts),
        )
        .route(
            "/api/diagnostics/runtime-observations/{id}/{turn_ref}",
            get(get_runtime_observation_predecessor),
        )
        .route("/api/diagnostics/closing-jobs", get(get_closing_job_counts))
        .route(
            "/api/diagnostics/named-root-journal",
            get(get_engram_root_journal_diagnostics),
        )
        .route(
            "/api/diagnostics/mailbox-relay-wakes",
            get(get_mailbox_relay_wake_diagnostics),
        )
        .route(
            "/api/diagnostics/codex-token-usage",
            get(get_codex_token_usage_diagnostics),
        )
        .route(
            "/api/federation/peers/{id}/enroll",
            post(enroll_federation_satellite),
        )
        .route(
            "/api/federation/peers/{id}/ssh-host",
            post(update_federation_ssh_host_route),
        )
        .route(
            "/api/federation/peers/{id}/verify",
            post(verify_federation_satellite_route),
        )
        .route(
            "/api/federation/peers/{id}/verification",
            get(get_federation_onboarding_report),
        )
        .route(
            "/api/federation/peers/{id}/activate",
            post(activate_federation_satellite_route),
        )
        .route(
            "/api/federation/peers/{id}/placements",
            post(reserve_federation_mailbox_placement_route),
        )
        .route("/api/file", get(read_file).put(write_file))
        .route("/api/fs", get(read_directory))
        .route("/api/git/status", get(read_git_status))
        .route("/api/git/diff", post(read_git_diff))
        .route("/api/git/file", post(apply_git_file_action))
        .route("/api/git/commit", post(commit_git_changes))
        .route("/api/git/push", post(push_git_changes))
        .route("/api/git/sync", post(sync_git_changes))
        .route("/api/terminal/run", post(run_terminal_command))
        .route(
            "/api/terminal/run/stream",
            post(run_terminal_command_stream),
        )
        .route("/api/state", get(get_state))
        .route("/api/workspaces", get(list_workspace_layouts))
        .route("/api/workspaces/{id}/label", patch(patch_workspace_label))
        .route(
            "/api/workspaces/{id}",
            get(get_workspace_layout)
                .put(put_workspace_layout)
                .delete(delete_workspace_layout),
        )
        .route("/api/settings", post(update_app_settings))
        .route("/api/federation", get(get_federation))
        .merge(host::utilization::routes())
        .route("/api/federation/journal", get(get_federation_journal))
        .route(
            "/api/federation/executor-operation",
            get(get_federation_executor_operation),
        )
        .route("/api/federation/settings", post(update_federation_settings))
        .route("/api/engram/settings", patch(update_engram_host_settings))
        .route("/api/remotes/{id}/register", post(register_remote_termal))
        .route("/api/remotes/{id}/upgrade", post(upgrade_remote_termal))
        .route("/api/telegram/status", get(get_telegram_status))
        .route("/api/telegram/config", post(update_telegram_config))
        .route("/api/telegram/test", post(test_telegram_connection))
        .route(
            "/api/orchestrators/templates",
            get(list_orchestrator_templates).post(create_orchestrator_template),
        )
        .route(
            "/api/orchestrators/templates/{id}",
            get(get_orchestrator_template)
                .put(update_orchestrator_template)
                .delete(delete_orchestrator_template),
        )
        .route(
            "/api/orchestrators",
            get(list_orchestrator_instances).post(create_orchestrator_instance),
        )
        .route("/api/orchestrators/{id}", get(get_orchestrator_instance))
        .route(
            "/api/orchestrators/{id}/pause",
            post(pause_orchestrator_instance),
        )
        .route(
            "/api/orchestrators/{id}/resume",
            post(resume_orchestrator_instance),
        )
        .route(
            "/api/orchestrators/{id}/stop",
            post(stop_orchestrator_instance),
        )
        .route("/api/instructions/search", get(search_instructions))
        .route("/api/events", get(state_events))
        .route("/api/events/full-state", post(request_full_state))
        .route("/api/projects", post(create_project))
        .route("/api/projects/{id}", delete(delete_project))
        .route(
            "/api/projects/{id}/environment",
            patch(update_project_environment),
        )
        .route(
            "/api/projects/{id}/engram",
            patch(update_project_engram_settings),
        )
        .route(
            "/api/projects/{id}/engram/verify",
            post(verify_project_engram_settings),
        )
        .route(
            "/api/projects/{id}/engram/audit",
            post(full_audit_project_engram),
        )
        .route("/api/projects/{id}/digest", get(get_project_digest))
        .route(
            "/api/projects/{id}/engram/control-policy",
            get(get_project_acceptance_policy),
        )
        .route(
            "/api/projects/{id}/engram/acceptance-evaluation-defaults",
            patch(patch_project_acceptance_defaults),
        )
        .route(
            "/api/projects/{id}/engram/acceptance-evaluation-policy",
            post(post_project_acceptance_policy),
        )
        .route("/api/projects/{id}/work", get(get_project_work))
        .route(
            "/api/projects/{id}/work-memories/{source}",
            get(get_project_work_memories),
        )
        .route(
            "/api/projects/{id}/work/engram/{work_ref}",
            get(get_project_work_detail),
        )
        .route("/api/test-runs", get(get_test_runs))
        .route("/api/test-run-diagnostics", get(get_test_run_phase_traces))
        .route(
            "/api/sessions/{id}/test-runs",
            post(register_session_test_run),
        )
        .route(
            "/api/sessions/{id}/source-owner",
            get(get_session_source_owner),
        )
        .route("/api/test-runs/{run_id}", get(get_test_run))
        .route(
            "/api/test-runs/{run_id}/interrupt-monitoring",
            post(interrupt_test_run_monitoring),
        )
        .route("/api/test-runs/{run_id}/results", get(get_test_run_results))
        .route(
            "/api/test-runs/{run_id}/stages/{stage}/log",
            get(get_test_run_stage_log),
        )
        .route(
            "/api/projects/{id}/actions/{action_id}",
            post(dispatch_project_action),
        )
        .route("/api/projects/pick", post(pick_project_root))
        .route("/api/sessions", post(create_session))
        .route("/api/sessions/{id}", get(get_session))
        .route("/api/sessions/{id}/history", get(get_session_history))
        .route(
            "/api/sessions/{id}/delegations",
            get(list_session_delegations).post(create_session_delegation),
        )
        .route(
            "/api/sessions/{id}/delegations/{delegation_id}",
            get(get_delegation_status),
        )
        .route(
            "/api/sessions/{id}/delegations/{delegation_id}/result",
            get(get_delegation_result),
        )
        .route(
            "/api/sessions/{id}/delegations/{delegation_id}/result/output",
            get(get_delegation_result_output),
        )
        .route(
            "/api/sessions/{id}/delegations/{delegation_id}/cancel",
            post(cancel_delegation),
        )
        .route(
            "/api/sessions/{id}/delegations/{delegation_id}/followup",
            post(followup_delegation),
        )
        .route(
            "/api/sessions/{id}/delegations/{delegation_id}/resume",
            post(resume_delegation),
        )
        .route(
            "/api/sessions/{id}/delegation-waits",
            post(create_delegation_wait),
        )
        .route(
            "/api/sessions/{id}/test-run-waits",
            post(create_test_run_wait),
        )
        .route("/api/handoffs", get(get_handoffs))
        .route(
            "/api/sessions/{id}/handoffs",
            post(register_session_handoff),
        )
        .route(
            "/api/sessions/{id}/handoffs/{handoff_id}/accept",
            post(accept_session_handoff),
        )
        .route(
            "/api/sessions/{id}/handoffs/{handoff_id}/complete",
            post(complete_session_handoff),
        )
        .route(
            "/api/sessions/{id}/engram-source-root",
            post(name_engram_source_root),
        )
        .route(
            "/api/sessions/{id}/engram-named-root-release",
            post(release_own_engram_named_root_route),
        )
        .route("/api/engram/named-roots", get(list_engram_named_roots))
        .route(
            "/api/engram/named-roots/release",
            post(release_engram_named_root),
        )
        .route(
            "/api/sessions/{id}/markers",
            get(list_session_markers).post(create_session_marker),
        )
        .route(
            "/api/sessions/{id}/markers/{marker_id}",
            patch(update_session_marker).delete(delete_session_marker),
        )
        .route("/api/sessions/{id}/settings", post(update_session_settings))
        .route(
            "/api/sessions/{id}/model-options/refresh",
            post(refresh_session_model_options),
        )
        .route(
            "/api/sessions/{id}/codex/mcp-servers",
            get(list_codex_mcp_servers),
        )
        .route(
            "/api/sessions/{id}/codex/thread/fork",
            post(fork_codex_thread),
        )
        .route(
            "/api/sessions/{id}/codex/thread/archive",
            post(archive_codex_thread),
        )
        .route(
            "/api/sessions/{id}/codex/thread/unarchive",
            post(unarchive_codex_thread),
        )
        .route(
            "/api/sessions/{id}/codex/thread/compact",
            post(compact_codex_thread),
        )
        .route(
            "/api/sessions/{id}/codex/thread/rollback",
            post(rollback_codex_thread),
        )
        .route(
            "/api/sessions/{id}/agent-commands",
            get(list_agent_commands),
        )
        .route(
            "/api/sessions/{id}/agent-commands/{name}/resolve",
            post(resolve_agent_command),
        )
        .route("/api/sessions/{id}/messages", post(send_message))
        .route(
            "/api/sessions/{id}/telegram/documents",
            post(send_session_telegram_document),
        )
        .route("/api/sessions/{id}/mailboxes", get(list_mailboxes_api))
        .route(
            "/api/sessions/{id}/mailbox-references",
            get(list_federation_mailbox_references).post(provision_federation_mailbox_reference),
        )
        .route(
            "/api/sessions/{id}/mailbox-references/{reference}/resolve",
            get(resolve_federation_mailbox_reference),
        )
        .route(
            "/api/sessions/{id}/mailboxes/protocol",
            get(negotiate_federation_mailboxes),
        )
        .route(
            "/api/sessions/{id}/mailboxes/domain",
            post(join_federation_mailboxes),
        )
        .route(
            "/api/sessions/{id}/mailboxes/participants",
            get(list_federation_mailbox_participants_with_basis),
        )
        .route(
            "/api/sessions/{id}/mailboxes/directory",
            get(list_federation_mailbox_directory_with_query),
        )
        .route(
            "/api/sessions/{id}/mailbox-intents",
            post(prepare_federation_intent_route),
        )
        .route(
            "/api/sessions/{id}/mailbox-intents/{key}",
            get(get_federation_intent_route),
        )
        .route(
            "/api/sessions/{id}/mailbox-intents/{key}/retry",
            post(retry_federation_intent_route),
        )
        .route(
            "/api/sessions/{id}/mailbox-intents/{key}/cancel",
            post(cancel_federation_intent_route),
        )
        .route(
            "/api/sessions/{id}/mailbox-intents/{key}/gc",
            post(gc_federation_intent_route),
        )
        .route(
            "/api/sessions/{id}/mailboxes/create",
            post(get_or_create_federation_mailbox),
        )
        .route(
            "/api/sessions/{id}/mailboxes/send",
            post(send_mailbox_message),
        )
        .route(
            "/api/sessions/{id}/delegation-review-result",
            post(submit_delegation_review_result),
        )
        .route(
            "/api/sessions/{id}/acceptance-evaluations",
            post(request_session_acceptance_evaluation),
        )
        .route(
            "/api/sessions/{id}/acceptance-evaluation",
            post(submit_session_acceptance_evaluation),
        )
        .route(
            "/api/sessions/{id}/acceptance-evidence",
            post(read_session_acceptance_evidence),
        )
        .route(
            "/api/sessions/{id}/acceptance-evaluation-replay",
            post(replay_session_acceptance_evaluation),
        )
        .route(
            "/api/sessions/{id}/mailboxes/{mailbox_id}/read",
            post(read_mailbox),
        )
        .route(
            "/api/sessions/{id}/mailboxes/{mailbox_id}/acknowledge",
            post(acknowledge_mailbox),
        )
        .route(
            "/api/sessions/{id}/mailbox-messages/{message_id}",
            get(read_mailbox_message),
        )
        .route("/api/sessions/{id}/board", get(list_coordination_board))
        .route(
            "/api/sessions/{id}/board/keys/{key}",
            get(get_coordination_board_key),
        )
        .route(
            "/api/sessions/{id}/board/set",
            post(set_coordination_board_key),
        )
        .route(
            "/api/response-board/tabs",
            get(list_response_board_tabs).post(create_response_board_tab),
        )
        .route(
            "/api/response-board/tabs/reorder",
            post(reorder_response_board_tabs),
        )
        .route(
            "/api/response-board/tabs/{id}",
            get(get_response_board_tab)
                .patch(update_response_board_tab)
                .delete(delete_response_board_tab),
        )
        .route(
            "/api/response-board/cards/stage",
            post(stage_response_board_card),
        )
        .route(
            "/api/response-board/cards/{id}",
            patch(update_response_board_card).delete(delete_response_board_card),
        )
        .route(
            "/api/sessions/{id}/queued-prompts/{prompt_id}/cancel",
            post(cancel_queued_prompt),
        )
        .route(
            "/api/sessions/{id}/queue/resume",
            post(resume_session_queue),
        )
        .route("/api/queues/resume-paused", post(resume_paused_queues))
        .route("/api/sessions/{id}/stop", post(stop_session))
        .route("/api/sessions/{id}/kill", post(kill_session))
        .route(
            "/api/sessions/{id}/approvals/{message_id}",
            post(submit_approval),
        )
        .route(
            "/api/sessions/{id}/user-input/{message_id}",
            post(submit_user_input),
        )
        .route(
            "/api/sessions/{id}/mcp-elicitation/{message_id}",
            post(submit_mcp_elicitation),
        )
        .route(
            "/api/sessions/{id}/codex/requests/{message_id}",
            post(submit_codex_app_request),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            delegation_inventory_http_guard,
        ))
        .with_state(state)
        .layer(axum::Extension(policy_limiter))
        .layer(axum::Extension(EngramAuditLimiter(Arc::new(
            tokio::sync::Semaphore::new(1),
        ))))
        .layer(axum::Extension(EngramReadinessLimiter(Arc::new(
            tokio::sync::Semaphore::new(2),
        ))))
        // One 10 MiB image expands to about 13.4 MiB when base64-encoded.
        .layer(DefaultBodyLimit::max(MAX_JSON_REQUEST_BODY_BYTES))
        .layer(axum::middleware::from_fn(output_limit_http_guard))
        .layer(axum::middleware::from_fn(output_size_http_observer))
        .layer(CompressionLayer::new())
        .layer(cors)
}

/// Builds the persisted change-set ID for a diff message.
fn diff_change_set_id(message_id: &str) -> String {
    format!("change-{message_id}")
}

/// Runs the REPL loop for the selected agent.
fn run_repl(agent: Agent) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to resolve current directory")?;
    let cwd = cwd
        .to_str()
        .context("current directory is not valid UTF-8")?
        .to_owned();

    println!("TermAl {} prototype", agent.name());
    println!("cwd: {cwd}");
    println!("type a prompt and press enter");
    println!("type '/new' to start a fresh session");
    println!("type 'exit' or 'quit' to stop");
    io::stdout().flush().context("failed to flush stdout")?;

    let stdin = io::stdin();
    let mut line = String::new();
    let mut external_session_id: Option<String> = None;

    loop {
        print!("you> ");
        io::stdout().flush().context("failed to flush stdout")?;

        line.clear();
        let bytes_read = stdin
            .read_line(&mut line)
            .context("failed to read prompt from stdin")?;

        if bytes_read == 0 {
            println!();
            break;
        }

        let prompt = line.trim();
        if prompt.is_empty() {
            continue;
        }

        if matches!(prompt, "exit" | "quit") {
            break;
        }

        if prompt == "/new" {
            external_session_id = None;
            println!("session cleared");
            continue;
        }

        let mut printer = ReplPrinter::default();
        let next_session_id = run_turn_blocking(
            TurnConfig {
                codex_approval_policy: Some(default_codex_approval_policy()),
                codex_reasoning_effort: Some(default_codex_reasoning_effort()),
                codex_fast_mode: false,
                codex_sandbox_mode: Some(default_codex_sandbox_mode()),
                agent,
                cwd: cwd.clone(),
                model: agent.default_model().to_owned(),
                prompt: prompt.to_owned(),
                external_session_id: external_session_id.clone(),
            },
            &mut printer,
        )?;
        external_session_id = Some(next_session_id);
    }

    Ok(())
}

/// Enumerates value modes.
enum Mode {
    Server,
    Repl {
        agent: Agent,
    },
    DelegationMcp {
        parent_session_id: String,
        base_url: Option<String>,
        compact_tools: bool,
    },
    /// `sessions ...` / `mailbox ...`: the coordination CLI, a loopback HTTP
    /// client for agents whose MCP configuration is locked down.
    CoordinationCli(CoordinationCliInvocation),
}

impl Mode {
    /// Parses CLI arguments into an entry-point `Mode`. First arg
    /// selects between the HTTP server (`server`, default), the
    /// delegation MCP bridge (`delegation-mcp`), the coordination CLI
    /// (`sessions` / `mailbox`), or a REPL session (`repl` / `cli` +
    /// agent name, or a bare REPL-capable agent name like `codex`).
    fn parse(args: Vec<String>) -> Result<Self> {
        // Reuse the side-effect-free coordination help path before selecting
        // a server, provider runtime, bridge or filesystem inspection mode.
        let tail_requests_help = || args.iter().skip(1).any(|arg| is_cli_help_argument(arg));
        let requests_help = match args.first().map(String::as_str) {
            Some("--help" | "-h" | "help") => true,
            // These parsers distinguish options from consumed data values.
            Some("sessions" | "mailbox" | "federation" | "delegation-mcp") | None => false,
            Some("server" | "repl" | "cli" | "--agent" | "telegram" | "telegram-bot") => {
                tail_requests_help()
            }
            Some(agent) => Agent::from_str(agent).is_ok() && tail_requests_help(),
        };
        if requests_help {
            return Ok(Self::CoordinationCli(coordination_cli_help()));
        }
        match args.first().map(String::as_str) {
            None | Some("server") => Ok(Self::Server),
            Some("sessions") | Some("mailbox") | Some("federation") => {
                Ok(Self::CoordinationCli(parse_coordination_cli_args(args)?))
            }
            // Legacy standalone Telegram aliases are intentionally rejected:
            // the relay is owned by server mode and configured from Settings.
            Some("telegram") | Some("telegram-bot") => bail!(
                "Telegram relay runs inside server mode; configure it from Settings -> Telegram"
            ),
            Some("delegation-mcp") => parse_delegation_mcp_mode_args(args.into_iter().skip(1)),
            Some("repl") | Some("cli") => Self::repl(Agent::parse(args.into_iter().skip(1))?),
            _ => Self::repl(Agent::parse(args.into_iter())?),
        }
    }

    fn repl(agent: Agent) -> Result<Self> {
        if agent == Agent::Claude {
            bail!(
                "Claude REPL mode is not supported; create a Claude session in the TermAl server UI so Claude Code can run as a persistent stdio process"
            );
        }
        Ok(Self::Repl { agent })
    }
}

mod process_limits;

mod mailbox_relay;
use mailbox_relay::get_mailbox_relay_wake_diagnostics;
#[cfg(test)]
use mailbox_relay::*;
mod mailbox_test_request;
#[cfg(test)]
use mailbox_test_request::*;
mod test_run;
#[cfg(test)]
use test_run::*;
use test_run::{
    create_test_run_wait, get_test_run, get_test_run_phase_traces, get_test_run_results,
    get_test_run_stage_log, get_test_runs, interrupt_test_run_monitoring,
    register_session_test_run,
};
mod remote_prompt;
#[cfg(test)]
use remote_prompt::*;

#[macro_use]
mod federation;
#[cfg(test)]
use federation::control::*;
#[cfg(test)]
use federation::delivery::*;
use federation::delivery::{
    cancel_federation_intent_route, gc_federation_intent_route, get_federation_intent_route,
    prepare_federation_intent_route, retry_federation_intent_route,
};
#[cfg(test)]
use federation::diagnostics::FederationWorkerReporter;
#[cfg(test)]
use federation::entrypoints::*;
use federation::entrypoints::{
    activate_federation_satellite_route, reserve_federation_mailbox_placement_route,
};
use federation::executor::get_federation_executor_operation;
#[cfg(test)]
use federation::executor::*;
use federation::image_identity::*;
use federation::journal::*;
#[cfg(test)]
use federation::link::*;
#[cfg(test)]
use federation::mailbox::*;
use federation::mailbox::{
    get_or_create_federation_mailbox, join_federation_mailboxes,
    list_federation_mailbox_directory_with_query, list_federation_mailbox_participants_with_basis,
    list_federation_mailbox_references, negotiate_federation_mailboxes,
    provision_federation_mailbox_reference, resolve_federation_mailbox_reference,
};
#[cfg(test)]
use federation::onboarding::*;
use federation::onboarding::{
    enroll_federation_satellite, get_federation_onboarding_report,
    verify_federation_satellite_route,
};
#[cfg(test)]
use federation::prompt::*;
#[cfg(test)]
use federation::registry::*;
use federation::registry::{
    get_federation, update_federation_settings, update_federation_ssh_host_route,
};
#[cfg(test)]
use federation::rpc::*;
use federation::runtime::start_federation_runtime;
#[cfg(test)]
use federation::runtime::*;
#[cfg(test)]
use federation::security::*;
#[cfg(test)]
use federation::ssh::*;

mod remote;
#[cfg(test)]
use remote::*;

#[cfg(test)]
mod test_support;
#[cfg(test)]
use test_support::temp_paths::*;
#[cfg(test)]
use test_support::temp_root::*;

mod state;
#[cfg(test)]
use state::app_boot::*;
#[cfg(test)]
use state::sse_broadcast::*;
use state::*;

mod engram;
#[cfg(test)]
use engram::check::*;
#[cfg(test)]
use engram::control::*;
#[cfg(test)]
use engram::declared_tests::*;
#[cfg(test)]
use engram::host_adapter::*;
#[cfg(test)]
use engram::import::*;
#[cfg(test)]
use engram::mcp_config::*;
#[cfg(test)]
use engram::named_root::*;
use engram::named_root::{
    get_engram_root_journal_diagnostics, list_engram_named_roots, release_engram_named_root,
    release_own_engram_named_root_route,
};
use engram::readiness::*;
#[cfg(test)]
use engram::remote_verification::CausalTestCompletionRecovery;
#[cfg(test)]
use engram::session_obligations::*;
#[cfg(test)]
use engram::source::*;
use engram::source::{get_session_source_owner, name_engram_source_root};
#[cfg(test)]
use engram::turn_checks::*;
#[cfg(test)]
use engram::unadmitted::*;
use engram::unadmitted::{
    get_closing_job_counts, get_runtime_observation_counts, get_runtime_observation_predecessor,
};
#[cfg(test)]
use engram::verification_record::*;
#[cfg(test)]
#[path = "tests/engram_closing_job_counts.rs"]
mod closing_job_counts_tests;
#[cfg(test)]
#[path = "tests/engram_closing_job_retention.rs"]
mod closing_job_retention_tests;

mod prompt_queue;
#[cfg(test)]
use prompt_queue::*;
mod coordination;
#[cfg(test)]
use coordination::instructions::*;
mod delegation_mcp;
use delegation_mcp::*;

mod host_reads;
#[cfg(all(not(windows), test))]
use host_reads::bounded_file_read::*;
#[cfg(test)]
use host_reads::bounded_read::*;
#[cfg(test)]
use host_reads::capture_lifetime::*;
#[cfg(test)]
use host_reads::pinned_git_read::*;
#[cfg(test)]
use host_reads::source_capture::*;
mod acceptance;
use acceptance::*;
use coordination::cli::*;
mod work_visualizer;
use work_visualizer::work_memories::*;
use work_visualizer::*;
mod declared_run;
#[cfg(test)]
use declared_run::*;
mod native_test_completion;

mod session;
#[cfg(test)]
use session::*;
mod handoffs;
use handoffs::*;

use prompt_queue::resume_paused_queues;
mod message_sequence;
use message_sequence::SharedSequence;
type MessageSequence = SharedSequence<Message>;
type SessionSequence = SharedSequence<SessionRecord>;
mod messages;
#[cfg(test)]
use messages::*;
mod workspace_watch;
#[cfg(test)]
use workspace_watch::*;
mod file_event_attribution;
#[cfg(test)]
use file_event_attribution::*;

mod persist;
#[cfg(test)]
use coordination::persist::*;
#[cfg(test)]
use host::lifecycle::{
    HOST_LIFECYCLE_FILE, HOST_LIFECYCLE_MAX_BYTES, HOST_LIFECYCLE_PANIC_MESSAGE_BYTES,
    HOST_LIFECYCLE_PREVIOUS_FILE, HostHeartbeatCounters, HostLifecycleJournal, HostLifecycleRecord,
    HostLifecycleStop, HostPreviousEnd, host_lifecycle_classify, host_lifecycle_diagnostics_body,
    host_lifecycle_location, host_lifecycle_panic_hook, host_lifecycle_panic_message,
};
use host::lifecycle::{
    HostLifecycle, HostLifecyclePhaseRecorder, HostLifecycleRuntime, HostShutdownOutcome,
    HostShutdownPhase, get_host_lifecycle_diagnostics,
};
use persist::get_persistence_diagnostics;
#[cfg(test)]
use persist::*;
mod mailboxes;
use mailboxes::*;

#[cfg(test)]
use coordination::board::*;
use coordination::board_routes::*;
mod response_board;
use response_board::*;
mod runtime;
#[cfg(test)]
use runtime::process_tree::*;
use runtime::*;
mod acp;
#[cfg(test)]
use acp::*;
mod codex;
#[cfg(test)]
use codex::owned_server::*;
#[cfg(test)]
use codex::repl::*;
#[cfg(test)]
use codex::shared_profile::*;
#[cfg(test)]
use codex::*;
use codex::{codex_account_action, get_codex_token_usage_diagnostics};

mod turn;
use turn::recorders::*;
#[cfg(test)]
use turn::*;

mod project_environment;
use project_environment::*;
mod workspace_queries;
#[cfg(test)]
use workspace_queries::*;

mod cold_transcript;
#[cfg(test)]
use cold_transcript::*;
mod delegations;
use delegations::delegation_inventory_http_guard;
#[cfg(test)]
use delegations::*;

mod server_instance_lock;
#[cfg(test)]
use server_instance_lock::*;
mod telegram;
#[cfg(test)]
use telegram::*;
use telegram::{
    get_telegram_status, send_session_telegram_document, test_telegram_connection,
    update_telegram_config,
};
mod agent_readiness;
#[cfg(test)]
use agent_readiness::*;
mod gemini;
#[cfg(test)]
use gemini::*;
mod opencode;
#[cfg(test)]
use opencode::*;
mod kimi;
#[cfg(test)]
use kimi::*;

mod turns;
use turns::*;
mod claude;
#[cfg(test)]
use claude::*;
mod api;
use api::*;
mod http_serving;
use http_serving::panic_context::*;
use http_serving::write_chunks::*;
mod wire;
use wire::*;
mod output;
use output::encoding::*;
use output::size::*;
mod instructions;
#[cfg(test)]
use instructions::*;
mod git;
#[cfg(test)]
use git::*;
mod terminal;
#[cfg(test)]
use terminal::test_child_temp::*;
use terminal::*;
mod paths;
#[cfg(test)]
use paths::*;

mod orchestrators;
#[cfg(test)]
use orchestrators::transitions::*;
use orchestrators::*;

/// Marks the listening socket as non-inheritable so child processes (agent
/// runtimes) do not keep the server port locked after the parent exits.
#[cfg(windows)]
fn disable_socket_inheritance(listener: &TcpListener) {
    use std::os::windows::io::AsRawSocket as _;
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    let raw = listener.as_raw_socket() as *mut std::ffi::c_void;
    // Safety: the raw socket is valid for the lifetime of `listener`.
    let updated = unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) };
    if updated == 0 {
        eprintln!(
            "backend warning> failed to disable socket inheritance: {}",
            io::Error::last_os_error()
        );
    }
}

#[cfg(not(windows))]
fn disable_socket_inheritance(_listener: &TcpListener) {}

#[cfg(test)]
mod tests;
