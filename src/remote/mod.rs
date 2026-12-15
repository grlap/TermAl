/*
Remote execution bridge
Browser
  -> local TermAl
     -> RemoteRegistry
        -> RemoteConnection
           -> ssh tunnel or managed remote server
              -> remote TermAl /api + /api/events
This layer keeps the browser on one local origin while proxying REST calls,
bridging SSE streams, and rewriting local/remote identifiers.
*/

// The ten children below were top-level files of src/: nine were named
// remote_<child>.rs and ids was src/ids.rs. summary_compat, the child of
// sync, was src/remote_summary_compat.rs.
mod authority;
mod codex_proxies;
mod create_proxies;
mod delta_apply;
mod ids;
mod routes;
mod session_proxies;
mod ssh;
mod sync;
mod terminal;

pub(crate) use authority::{
    REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST, REMOTE_CONNECTION_CHANGED_DURING_CREATE,
    REMOTE_MUTATION_OUTCOME_UNKNOWN_AFTER_TRANSPORT_CHANGE,
    REMOTE_PROJECT_BINDING_CHANGED_DURING_CREATE, RemoteAuthorityApplyError,
    RemoteAuthorityResolution, RemoteProjectBindingResolution, ensure_remote_routing_config,
    remote_authority_apply_error, remote_create_authority_error, resolve_remote_authority_locked,
    resolve_remote_project_binding_locked, same_remote_routing_config,
};
pub(crate) use create_proxies::RemoteCreateMissingProjectStatus;
#[cfg(test)]
pub(crate) use routes::{RemoteDeltaHydrationExpectation, RemoteDeltaHydrationOutcome};
#[cfg(test)]
pub(crate) use session_proxies::remote_model_refresh_timeout;
#[cfg(test)]
pub(crate) use ssh::{
    POSIX_METADATA_PLATFORM_SED, POSIX_METADATA_SOURCE_PATH_SED, RemoteActionScript,
    RemoteInstallPlatform, TEST_REMOTE_SSH_START_ATTEMPTS, TestRemoteHealthControls,
    allocate_remote_forward_port_lease_from_candidates, allocate_remote_forward_port_lease_with,
    install_test_remote_forward_port_pool, install_test_remote_ssh_startup, powershell_quote,
    read_capped_remote_action_stream, remote_install_metadata_json, remote_posix_upgrade_script,
    remote_ssh_one_shot_command_args, remote_ssh_powershell_one_shot_command_args,
    remote_upgrade_should_try_windows_parts, remote_windows_upgrade_script,
    sanitize_remote_action_output, shell_quote,
};
pub(crate) use ssh::{
    RemoteForwardPortLease, allocate_remote_forward_port_lease, apply_remote_scope_to_body,
    apply_remote_scope_to_query, decode_remote_json, encode_uri_component,
    local_ssh_start_issue_message, normalized_remote_ssh_host, normalized_remote_ssh_user,
    remote_connection_issue_message, remote_healthcheck, remote_register_script,
    remote_ssh_command_args, remote_ssh_target, run_remote_ssh_script, spawn_remote_ssh,
    upgrade_remote_ssh, validate_remote_connection_config, validate_remote_id_value,
    wait_for_remote_health,
};
#[cfg(test)]
pub(crate) use sync::{
    RemoteEventStreamRecovery, RemoteSyncRollback, TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS,
    apply_remote_session_summary_to_record, dispatch_remote_event,
    dispatch_remote_event_with_recovery, dispatch_remote_event_with_recovery_and_authority,
    localize_remote_session, localize_remote_session_summary, process_remote_event_stream_reader,
    process_remote_event_stream_reader_with_authority, resync_remote_state_snapshot_with_authority,
    upsert_remote_proxy_session_record,
};
pub(crate) use sync::{
    RemoteOutputLimitTerminal, RemoteSnapshotApplyMode, RemoteSnapshotApplyOutcome,
    apply_remote_session_to_record, apply_remote_state_if_newer_locked, delta_event_revision,
    ensure_remote_orchestrator_instance, ensure_remote_proxy_session_record,
    ensure_remote_proxy_session_summary_record, local_project_id_for_remote_project,
    localize_remote_conversation_marker, note_remote_applied_state_snapshot_revision,
    process_remote_event_stream, remote_delta_session_transcript_metadata, remote_project_id_map,
    remove_remote_proxy_session_with_writer_mark_locked, summary_compat,
    sync_remote_orchestrators_inner,
};
#[cfg(test)]
pub(crate) use terminal::{
    InterruptibleRemoteStreamReader, RemoteTerminalForwardState, cap_terminal_response_output,
    find_sse_frame_delimiter, forward_remote_terminal_stream_reader,
    forward_remote_terminal_stream_reader_capped,
    forward_remote_terminal_stream_reader_with_authority, handle_remote_terminal_sse_frame,
    parse_terminal_sse_frame, send_remote_terminal_stream_event,
};
pub(crate) use terminal::{forward_remote_terminal_stream_response, remote_authority_io_error};

use crate::engram::turn_checks::has_direct_foreign_peer;
#[cfg(all(windows, not(test)))]
use crate::engram::turn_checks::{SshStartupDiagnostics, SshStartupPeerStatus};
use crate::host::command::Command;
use crate::orchestrators::CreateOrchestratorInstanceResponse;
use crate::state::AppState;
#[cfg(all(windows, not(test)))]
use crate::turns::DEFAULT_SSH_REMOTE_PORT;
use crate::turns::{LOCAL_REMOTE_ID, RemoteConfig, RemoteTransport};
use crate::wire::{ApiError, ApiErrorKind, CreateProjectResponse, StateResponse};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) use reqwest::Method;
pub(crate) use reqwest::blocking::{
    Client as BlockingHttpClient, Response as BlockingHttpResponse,
};
pub(crate) use serde::de::DeserializeOwned;
#[cfg(test)]
pub(crate) use std::io::Read as _;
pub(crate) use std::thread;
pub(crate) use std::time::Instant;

pub(crate) const REMOTE_SERVER_PORT: u16 = 8787;
pub(crate) const REMOTE_FORWARD_PORT_START: u16 = 47000;
pub(crate) const REMOTE_FORWARD_PORT_END: u16 = 56999;
#[cfg(not(test))]
pub(crate) const REMOTE_HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
// A test's remote is a loopback fixture served by another thread of the test
// binary, and a busy host can hold that thread for longer than any budget.
// There the health limit is the shared deadlock guard. No test waits for it
// to expire.
#[cfg(test)]
pub(crate) const REMOTE_HEALTH_TIMEOUT: Duration = crate::session::TEST_PHASE_DEADLOCK_GUARD;
pub(crate) const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Session settings can wait up to 55 seconds for acknowledged OpenCode
/// model/effort/mode updates on the owning backend. Leave transport overhead
/// beyond that application deadline so the proxy cannot report failure for a
/// change the remote has already committed.
pub(crate) const REMOTE_SESSION_SETTINGS_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const REMOTE_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const REMOTE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub(crate) const REMOTE_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const REMOTE_EVENT_RETRY_DELAY: Duration = Duration::from_secs(2);
const REMOTE_EVENT_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);
pub(crate) const TERMINAL_REMOTE_STREAM_READ_CANCEL_POLL_INTERVAL: Duration =
    Duration::from_millis(10);
pub(crate) const MAX_REMOTE_ERROR_BODY_CHARS: usize = 512;
pub(crate) const MAX_REMOTE_ERROR_BODY_BYTES: usize = 64 * 1024;
pub(crate) const MAX_REMOTE_ACTION_OUTPUT_CHARS: usize = 4_000;
pub(crate) const MAX_REMOTE_ACTION_OUTPUT_BYTES: usize = 64 * 1024;
pub(crate) static NEXT_REMOTE_FORWARD_PORT: AtomicU16 = AtomicU16::new(REMOTE_FORWARD_PORT_START);

/// Represents remote registry.
pub(crate) struct RemoteRegistry {
    pub(crate) client: BlockingHttpClientHandle,
    /// Authoritative settings-owned configurations. Settings publication takes
    /// the state mutex before the registry mutexes, whose order is configs,
    /// desired event bridges, then connections.
    /// Registry callers never take the state mutex while holding a registry mutex.
    pub(crate) configs: Arc<Mutex<HashMap<String, RemoteConfig>>>,
    /// Remote ids whose local proxy state needs an inbound event bridge. The
    /// subscription survives a disabled interval so re-enabling the remote can
    /// restart the bridge without running an idle retry worker while disabled.
    pub(crate) desired_event_bridges: Arc<Mutex<HashSet<String>>>,
    pub(crate) connections: Arc<Mutex<HashMap<String, Arc<RemoteConnection>>>>,
    /// Monotonic publication epoch used by streaming readers to keep the
    /// normal per-chunk authority check lock-free. A changed epoch triggers a
    /// full settings-map comparison before the reader accepts more bytes.
    pub(crate) config_generation: Arc<AtomicU64>,
    /// One-shot deterministic interleaving seam for tests that must publish a
    /// settings cycle after JSON decoding but before the caller localizes the
    /// response. Production builds contain no hook or branch.
    #[cfg(test)]
    test_after_json_decode: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam for tests that replace remote
    /// authority after a bridge frame's first fence but before bounded delta
    /// hydration resolves its target. Production builds contain no hook.
    #[cfg(test)]
    test_before_remote_delta_hydration_target: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam for tests that delete or
    /// rebind a project after an existing-project fast path first resolves it
    /// but before that path performs its final state-locked revalidation.
    #[cfg(test)]
    test_before_existing_remote_project_revalidation: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam for tests that arm remote
    /// persistence debt after the apply entry retry but before an
    /// informational delta records its consumed revision.
    #[cfg(test)]
    test_before_remote_informational_delta_watermark: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam after off-lock delta pre-probe
    /// but before the single locked authority-and-mark critical section.
    #[cfg(test)]
    test_before_remote_delta_authority_check: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam right after the atomic writer
    /// admission check succeeds and before open checks are marked.
    #[cfg(test)]
    test_after_remote_writer_admission: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam right before `ensure_available`
    /// acquires `RemoteConnection::process` after skipping the published-child
    /// fast path.
    #[cfg(test)]
    test_before_remote_process_lock: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam right after `ensure_available`
    /// returns and before the pre-dispatch child check and HTTP send.
    #[cfg(test)]
    test_before_remote_request_send: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam right after the final
    /// pre-dispatch writer check pins the child's forward-port lease and before
    /// `request.send()` dials that numeric loopback URL.
    #[cfg(test)]
    test_after_remote_request_writer_pin: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic interleaving seam right after `ensure_available`
    /// returns in the event bridge and before the pre-open child check and SSE
    /// request send.
    #[cfg(test)]
    test_before_remote_event_stream_open: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// One-shot deterministic notification fired when a spawned event bridge
    /// thread exits (`EventBridgeReset::drop`).
    #[cfg(test)]
    test_on_remote_bridge_exit: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
}

/// Result of publishing a new settings-owned remote list. Connections are
/// removed from the shared cache and marked retired while registry locks are
/// held, but process teardown is deliberately deferred until after the caller
/// releases the application state mutex.
pub(crate) struct RemoteConfigPublication {
    pub(crate) changed_ids: Vec<String>,
    retired_connections: Vec<Arc<RemoteConnection>>,
    pub(crate) bridges_to_restart: Vec<String>,
}

/// A request-scoped route pinned to the authoritative config observed during
/// registry lookup. Cached connections are never retargeted in place.
#[derive(Clone)]
pub(crate) struct RemoteRequestLease {
    pub(crate) connection: Arc<RemoteConnection>,
    pub(crate) pinned: RemoteConfig,
    pub(crate) config_generation: u64,
    /// Same-connection state-continuity epoch captured at issuance. Event
    /// bridge cleanup advances this epoch when it clears recovery watermarks,
    /// preventing a pre-cleanup response from mutating proxy state afterward.
    pub(crate) state_continuity_generation: u64,
    pub(crate) writer_process: Option<Arc<()>>,
    /// True once a non-read-only HTTP request has passed the pre-dispatch
    /// checks and entered `request.send()`.
    pub(crate) mutating_dispatched: bool,
}

/// Cloneable authority fence for consumers that buffer bytes after the HTTP
/// body has already passed its producer-side route checks.
#[derive(Clone)]
pub(crate) struct RemoteStreamingAuthority {
    pub(crate) lease: RemoteRequestLease,
    pub(crate) configs: Arc<Mutex<HashMap<String, RemoteConfig>>>,
    pub(crate) config_generation: Arc<AtomicU64>,
    observed_generation: Arc<AtomicU64>,
    /// One-shot deterministic seam after the optimistic terminal dispatch
    /// check but before its authoritative locked enqueue. Production builds
    /// contain no hook or branch.
    #[cfg(test)]
    test_before_terminal_event_enqueue: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
}

impl RemoteStreamingAuthority {
    pub(crate) fn new(
        lease: RemoteRequestLease,
        configs: Arc<Mutex<HashMap<String, RemoteConfig>>>,
        config_generation: Arc<AtomicU64>,
    ) -> Self {
        let observed_generation = lease.config_generation;
        Self {
            lease,
            configs,
            config_generation,
            observed_generation: Arc::new(AtomicU64::new(observed_generation)),
            #[cfg(test)]
            test_before_terminal_event_enqueue: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn ensure_current(&self) -> Result<(), ApiError> {
        // Retirement is a monotonic cross-thread authority fence. Keep every
        // access SeqCst so request, bridge, and localization audits all reason
        // about the same ordering contract.
        if self.lease.connection.retired.load(Ordering::SeqCst) {
            // Resolve settings first so removal keeps the same 400
            // unknown-remote contract as ordinary request leases. A replaced
            // or name-only-retired route remains a retryable 409.
            let configs = self
                .configs
                .lock()
                .expect("remote registry config mutex poisoned");
            ensure_remote_routing_config(configs.get(&self.lease.pinned.id), &self.lease.pinned)?;
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        let published_generation = self.config_generation.load(Ordering::Acquire);
        if self.observed_generation.load(Ordering::Acquire) == published_generation {
            return Ok(());
        }

        let configs = self
            .configs
            .lock()
            .expect("remote registry config mutex poisoned");
        ensure_remote_routing_config(configs.get(&self.lease.pinned.id), &self.lease.pinned)?;
        self.lease
            .connection
            .ensure_pinned_route(&self.lease.pinned)?;
        // Publication increments the epoch while this same configs mutex is
        // held, so this stores the exact map version that was just checked.
        self.observed_generation.store(
            self.config_generation.load(Ordering::Acquire),
            Ordering::Release,
        );
        Ok(())
    }

    /// Runs a nonblocking operation while settings publication is excluded.
    /// The config lookup and immutable-connection retirement fence execute
    /// under the same configs lock that publication takes before retiring a
    /// connection, so the operation is ordered entirely before or after a
    /// route change.
    pub(crate) fn with_current<T>(&self, operation: impl FnOnce() -> T) -> Result<T, ApiError> {
        let configs = self
            .configs
            .lock()
            .expect("remote registry config mutex poisoned");
        ensure_remote_routing_config(configs.get(&self.lease.pinned.id), &self.lease.pinned)?;
        self.lease
            .connection
            .ensure_pinned_route(&self.lease.pinned)?;
        let result = operation();
        self.observed_generation.store(
            self.config_generation.load(Ordering::Acquire),
            Ordering::Release,
        );
        drop(configs);
        Ok(result)
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_terminal_event_enqueue(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_before_terminal_event_enqueue
            .lock()
            .expect("remote terminal event enqueue hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_test_before_terminal_event_enqueue(&self) {
        let hook = self
            .test_before_terminal_event_enqueue
            .lock()
            .expect("remote terminal event enqueue hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn prefer_current<T>(&self, result: Result<T, ApiError>) -> Result<T, ApiError> {
        match self.ensure_current() {
            Ok(()) => result,
            Err(authority_error) => Err(authority_error),
        }
    }
}

/// A long-lived response body that retains its route lease. Each read checks
/// both the immutable connection and settings-owned authority so terminal
/// output from a replaced endpoint stops before another chunk is forwarded.
pub(crate) struct RemoteStreamingResponse {
    pub(crate) response: Option<BlockingHttpResponse>,
    pub(crate) authority: RemoteStreamingAuthority,
}

impl RemoteStreamingResponse {
    pub(crate) fn ensure_current(&self) -> Result<(), ApiError> {
        self.authority.ensure_current()
    }

    pub(crate) fn authority(&self) -> RemoteStreamingAuthority {
        self.authority.clone()
    }

    pub(crate) fn decode_json<T: DeserializeOwned>(mut self) -> Result<T, ApiError> {
        self.ensure_current()?;
        let response = self
            .response
            .take()
            .expect("remote streaming response should exist until consumed");
        self.authority.prefer_current(decode_remote_json(response))
    }
}

impl std::ops::Deref for RemoteStreamingResponse {
    type Target = BlockingHttpResponse;

    fn deref(&self) -> &Self::Target {
        self.response
            .as_ref()
            .expect("remote streaming response should exist until consumed")
    }
}

impl std::io::Read for RemoteStreamingResponse {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.ensure_current().map_err(remote_authority_io_error)?;
        let read_result = self
            .response
            .as_mut()
            .expect("remote streaming response should exist until consumed")
            .read(buffer);
        // Check authority even when the body read failed. Tunnel retirement
        // commonly surfaces as an I/O error, but callers need the retryable
        // routing conflict when settings changed during that read.
        self.ensure_current().map_err(remote_authority_io_error)?;
        read_result
    }
}

/// Represents the blocking HTTP client handle.
pub(crate) struct BlockingHttpClientHandle {
    pub(crate) client: Option<BlockingHttpClient>,
}

impl BlockingHttpClientHandle {
    /// Creates a new instance.
    pub(crate) fn new(client: BlockingHttpClient) -> Self {
        Self {
            client: Some(client),
        }
    }

    pub(crate) fn client(&self) -> &BlockingHttpClient {
        self.client
            .as_ref()
            .expect("remote HTTP client should exist while registry is alive")
    }
}

impl Drop for BlockingHttpClientHandle {
    /// Releases resources when the value is dropped.
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            // reqwest::blocking tears down an internal Tokio runtime on drop.
            // Offload that work so the last AppState clone can be released from
            // async handler contexts without panicking.
            let _ = thread::spawn(move || drop(client));
        }
    }
}

impl RemoteRegistry {
    /// Creates a new instance.
    pub(crate) fn new() -> Result<Self> {
        let client = BlockingHttpClient::builder()
            .connect_timeout(REMOTE_HEALTH_TIMEOUT)
            .build()
            .context("failed to build remote HTTP client")?;
        Ok(Self {
            client: BlockingHttpClientHandle::new(client),
            configs: Arc::new(Mutex::new(HashMap::from([(
                LOCAL_REMOTE_ID.to_owned(),
                RemoteConfig::local(),
            )]))),
            desired_event_bridges: Arc::new(Mutex::new(HashSet::new())),
            connections: Arc::new(Mutex::new(HashMap::new())),
            config_generation: Arc::new(AtomicU64::new(1)),
            #[cfg(test)]
            test_after_json_decode: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_remote_delta_hydration_target: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_existing_remote_project_revalidation: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_remote_informational_delta_watermark: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_remote_delta_authority_check: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_after_remote_writer_admission: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_remote_process_lock: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_remote_request_send: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_after_remote_request_writer_pin: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_before_remote_event_stream_open: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_on_remote_bridge_exit: Arc::new(Mutex::new(None)),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_test_after_json_decode(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .test_after_json_decode
            .lock()
            .expect("remote JSON decode hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_test_after_json_decode(&self) {
        let hook = self
            .test_after_json_decode
            .lock()
            .expect("remote JSON decode hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_remote_delta_hydration_target(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_before_remote_delta_hydration_target
            .lock()
            .expect("remote delta hydration hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_existing_remote_project_revalidation(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_before_existing_remote_project_revalidation
            .lock()
            .expect("existing remote project revalidation hook mutex poisoned") =
            Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_test_before_existing_remote_project_revalidation(&self) {
        let hook = self
            .test_before_existing_remote_project_revalidation
            .lock()
            .expect("existing remote project revalidation hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn run_test_before_remote_delta_hydration_target(&self) {
        let hook = self
            .test_before_remote_delta_hydration_target
            .lock()
            .expect("remote delta hydration hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_remote_informational_delta_watermark(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_before_remote_informational_delta_watermark
            .lock()
            .expect("remote informational delta watermark hook mutex poisoned") =
            Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_test_before_remote_informational_delta_watermark(&self) {
        let hook = self
            .test_before_remote_informational_delta_watermark
            .lock()
            .expect("remote informational delta watermark hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_remote_delta_authority_check(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_before_remote_delta_authority_check
            .lock()
            .expect("remote delta authority check hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_test_before_remote_delta_authority_check(&self) {
        let hook = self
            .test_before_remote_delta_authority_check
            .lock()
            .expect("remote delta authority check hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_after_remote_writer_admission(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_after_remote_writer_admission
            .lock()
            .expect("remote writer admission hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_test_after_remote_writer_admission(&self) {
        let hook = self
            .test_after_remote_writer_admission
            .lock()
            .expect("remote writer admission hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_remote_process_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .test_before_remote_process_lock
            .lock()
            .expect("remote process lock hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_test_before_remote_process_lock(&self) {
        let hook = self
            .test_before_remote_process_lock
            .lock()
            .expect("remote process lock hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_remote_request_send(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .test_before_remote_request_send
            .lock()
            .expect("remote request send hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_test_before_remote_request_send(&self) {
        let hook = self
            .test_before_remote_request_send
            .lock()
            .expect("remote request send hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_after_remote_request_writer_pin(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_after_remote_request_writer_pin
            .lock()
            .expect("remote request writer pin hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_test_after_remote_request_writer_pin(&self) {
        let hook = self
            .test_after_remote_request_writer_pin
            .lock()
            .expect("remote request writer pin hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_before_remote_event_stream_open(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *self
            .test_before_remote_event_stream_open
            .lock()
            .expect("remote event stream open hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_test_before_remote_event_stream_open(&self) {
        let hook = self
            .test_before_remote_event_stream_open
            .lock()
            .expect("remote event stream open hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_on_remote_bridge_exit(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .test_on_remote_bridge_exit
            .lock()
            .expect("remote bridge exit hook mutex poisoned") = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_test_on_remote_bridge_exit(&self) {
        let hook = self
            .test_on_remote_bridge_exit
            .lock()
            .expect("remote bridge exit hook mutex poisoned")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Publishes the settings-owned remote list before the state mutex is
    /// released. This is deliberately separate from connection teardown: a
    /// request in the interval before `reconcile_connections` still consults
    /// this map and therefore cannot use or install stale routing state.
    pub(crate) fn publish_configs(&self, remotes: &[RemoteConfig]) -> RemoteConfigPublication {
        self.publish_configs_with_event_bridge_rearms(remotes, &[])
    }

    /// Publishes settings authority and restores bridge subscriptions for
    /// remote ids that were removed and later re-added while proxy sessions
    /// still refer to them. Disabled remotes retain the subscription without
    /// starting a retry worker; a later enable edit queues the restart through
    /// the normal changed-config path.
    pub(crate) fn publish_configs_with_event_bridge_rearms(
        &self,
        remotes: &[RemoteConfig],
        event_bridge_rearms: &[String],
    ) -> RemoteConfigPublication {
        let next_by_id = remotes
            .iter()
            .map(|remote| (remote.id.clone(), remote.clone()))
            .collect::<HashMap<_, _>>();
        let mut configs = self
            .configs
            .lock()
            .expect("remote registry config mutex poisoned");
        // Full equality is intentional: even a display-name-only edit keeps
        // the pre-existing behavior of resetting connection continuity. The
        // request authority fence below compares routing fields because names
        // do not determine an endpoint.
        let mut changed_ids = configs
            .iter()
            .filter(|(id, remote)| next_by_id.get(*id) != Some(*remote))
            .map(|(id, _)| id.clone())
            .chain(
                next_by_id
                    .iter()
                    .filter(|(id, remote)| configs.get(*id) != Some(*remote))
                    .map(|(id, _)| id.clone()),
            )
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        changed_ids.sort();

        let mut desired_event_bridges = self
            .desired_event_bridges
            .lock()
            .expect("remote event bridge subscription mutex poisoned");
        desired_event_bridges.extend(
            event_bridge_rearms
                .iter()
                .filter(|remote_id| next_by_id.contains_key(remote_id.as_str()))
                .cloned(),
        );
        let mut connections = self
            .connections
            .lock()
            .expect("remote registry mutex poisoned");
        let mut retired_connections = Vec::new();
        let mut bridges_to_restart = Vec::new();
        for remote_id in &changed_ids {
            if next_by_id
                .get(remote_id)
                .is_some_and(|remote| remote.enabled)
                && desired_event_bridges.contains(remote_id)
            {
                bridges_to_restart.push(remote_id.clone());
            }
            if !next_by_id.contains_key(remote_id) {
                desired_event_bridges.remove(remote_id);
            }
            let Some(connection) = connections.remove(remote_id) else {
                continue;
            };
            connection.retired.store(true, Ordering::SeqCst);
            // Keep an owned Arc so removing the map entry cannot drop the last
            // process-owning reference while either registry mutex is held.
            retired_connections.push(connection);
        }
        *configs = next_by_id;
        if !changed_ids.is_empty() {
            self.config_generation.fetch_add(1, Ordering::AcqRel);
        }
        RemoteConfigPublication {
            changed_ids,
            retired_connections,
            bridges_to_restart,
        }
    }

    /// Finishes a publication after all global/application locks are released.
    /// Child termination can wait on the OS, so it must never run while the
    /// configs or connections mutex is held.
    pub(crate) fn finish_config_publication(
        &self,
        publication: RemoteConfigPublication,
    ) -> Vec<String> {
        for connection in publication.retired_connections {
            connection.stop_event_bridge();
        }
        publication.bridges_to_restart
    }

    /// Publishes and reconciles a complete remote list. Boot and tests use this
    /// convenience method; settings updates split the phases so only the cheap
    /// publication occurs while holding the state mutex.
    #[cfg(test)]
    pub(crate) fn reconcile(&self, remotes: &[RemoteConfig]) -> Vec<String> {
        let publication = self.publish_configs(remotes);
        let changed_ids = publication.changed_ids.clone();
        self.finish_config_publication(publication);
        changed_ids
    }

    fn ensure_current_config(&self, pinned: &RemoteConfig) -> Result<(), ApiError> {
        let configs = self
            .configs
            .lock()
            .expect("remote registry config mutex poisoned");
        ensure_remote_routing_config(configs.get(&pinned.id), pinned)?;
        // An A -> B -> A settings cycle is accepted here: identical routing
        // bytes identify the same endpoint, while the B publication retires the
        // old cached tunnel so an overlapping request cannot be retargeted.
        Ok(())
    }

    pub(crate) fn ensure_lease_current(&self, lease: &RemoteRequestLease) -> Result<(), ApiError> {
        // Resolve settings authority first so removal keeps the established
        // unknown-remote contract (400 on create flows). Replacement under the
        // same id still returns the retryable 409; an A -> B -> A cycle then
        // reaches the retired-connection check and also fails closed.
        self.ensure_current_config(&lease.pinned)?;
        lease.connection.ensure_pinned_route(&lease.pinned)
    }

    /// Prefer a retryable authority conflict over an operation result whenever
    /// settings changed while the operation was in flight. This applies to
    /// both success and failure paths so tunnel teardown cannot masquerade as
    /// a transport or response-decoding failure.
    fn prefer_current_lease<T>(
        &self,
        lease: &RemoteRequestLease,
        result: Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        match self.ensure_lease_current(lease) {
            Ok(()) => result,
            Err(authority_error) => Err(authority_error),
        }
    }

    /// Removes a cache entry whose immutable connection config disagrees
    /// with settings authority. Callers hold the configs lock and the mutable
    /// connections guard; process teardown remains deferred until both are
    /// released.
    fn retire_stale_cached_connection_locked(
        connections: &mut HashMap<String, Arc<RemoteConnection>>,
        remote_id: &str,
        current: &RemoteConfig,
    ) -> Option<Arc<RemoteConnection>> {
        let connection = connections
            .get(remote_id)
            .filter(|connection| connection.config() != *current)
            .cloned()?;
        connections.remove(remote_id);
        connection.retired.store(true, Ordering::SeqCst);
        Some(connection)
    }

    pub(crate) fn connection(&self, remote: &RemoteConfig) -> Result<RemoteRequestLease, ApiError> {
        // Always gate caller snapshots against settings-owned authority before
        // touching the cache. Keeping the config lock through cache insertion
        // prevents a removed remote from being reinserted by a stale caller.
        let configs = self
            .configs
            .lock()
            .expect("remote registry config mutex poisoned");
        ensure_remote_routing_config(configs.get(&remote.id), remote)?;
        let current = configs
            .get(&remote.id)
            .cloned()
            .expect("validated remote config should remain present while locked");
        let mut connections = self
            .connections
            .lock()
            .expect("remote registry mutex poisoned");
        let config_generation = self.config_generation.load(Ordering::Acquire);
        let retired_connection =
            Self::retire_stale_cached_connection_locked(&mut connections, &remote.id, &current);
        let connection = connections
            .entry(remote.id.clone())
            .or_insert_with(|| Arc::new(RemoteConnection::new(current.clone(), config_generation)))
            .clone();
        drop(connections);
        drop(configs);
        if let Some(connection) = retired_connection {
            if connection.event_bridge_started.load(Ordering::SeqCst) {
                eprintln!(
                    "remote registry invariant warning> retired a started bridge for `{}` after finding a stale cached route; settings publication should have removed it",
                    remote.id
                );
            }
            connection.stop_event_bridge();
        }
        Ok(RemoteRequestLease {
            state_continuity_generation: connection
                .state_continuity_generation
                .load(Ordering::SeqCst),
            writer_process: connection.writer_process(),
            mutating_dispatched: false,
            connection,
            pinned: current,
            config_generation,
        })
    }

    pub(crate) fn request_json<T: DeserializeOwned>(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<T, ApiError> {
        self.request_json_with_lease(remote, method, path, query, body)
            .map(|(response, _lease)| response)
    }

    pub(crate) fn request_json_with_lease<T: DeserializeOwned>(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<(T, RemoteRequestLease), ApiError> {
        self.request_json_with_timeout_and_lease(
            remote,
            method,
            path,
            query,
            body,
            REMOTE_REQUEST_TIMEOUT,
        )
    }

    pub(crate) fn request_state_with_lease(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<(StateResponse, RemoteRequestLease), ApiError> {
        self.request_state_with_timeout_and_lease(
            remote,
            method,
            path,
            query,
            body,
            REMOTE_REQUEST_TIMEOUT,
        )
    }

    pub(crate) fn request_state_with_timeout_and_lease(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(StateResponse, RemoteRequestLease), ApiError> {
        let (response, lease) = self
            .request_json_with_timeout_and_lease::<summary_compat::RemoteStateResponse>(
                remote, method, path, query, body, timeout,
            )?;
        Ok((response.0, lease))
    }

    pub(crate) fn request_project_with_lease(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<(CreateProjectResponse, RemoteRequestLease), ApiError> {
        let (response, lease) = self
            .request_json_with_lease::<summary_compat::RemoteCreateProjectResponse>(
                remote, method, path, query, body,
            )?;
        Ok((response.0, lease))
    }

    pub(crate) fn request_orchestrator_with_lease(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<(CreateOrchestratorInstanceResponse, RemoteRequestLease), ApiError> {
        use summary_compat::RemoteCreateOrchestratorInstanceResponse;

        let (response, lease) = self
            .request_json_with_lease::<RemoteCreateOrchestratorInstanceResponse>(
                remote, method, path, query, body,
            )?;
        Ok((response.0, lease))
    }

    pub(crate) fn request_json_with_timeout<T: DeserializeOwned>(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<T, ApiError> {
        self.request_json_with_timeout_and_lease(remote, method, path, query, body, timeout)
            .map(|(response, _lease)| response)
    }

    pub(crate) fn request_json_with_timeout_and_lease<T: DeserializeOwned>(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(T, RemoteRequestLease), ApiError> {
        self.request_json_with_optional_timeout_and_lease(
            remote,
            method,
            path,
            query,
            body,
            Some(timeout),
        )
    }

    pub(crate) fn request_json_with_optional_timeout_and_lease<T: DeserializeOwned>(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<(T, RemoteRequestLease), ApiError> {
        let (response, lease) =
            self.request_with_optional_timeout(remote, method, path, query, body, timeout)?;
        let decoded = match decode_remote_json(response) {
            Ok(decoded) => Ok(decoded),
            Err(decode_err) => {
                self.ensure_lease_current(&lease)?;
                if let Some(observed) = lease.writer_process.as_ref()
                    && !lease.connection.is_live_current_writer_process(observed)
                {
                    if lease.mutating_dispatched {
                        return Err(ApiError::bad_gateway(
                            REMOTE_MUTATION_OUTCOME_UNKNOWN_AFTER_TRANSPORT_CHANGE,
                        )
                        .with_kind(ApiErrorKind::RemoteConnectionUnavailable));
                    }
                    return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
                }
                Err(decode_err)
            }
        };
        let response = self.prefer_current_lease(&lease, decoded)?;
        #[cfg(test)]
        self.run_test_after_json_decode();
        Ok((response, lease))
    }

    pub(crate) fn request_without_timeout(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<RemoteStreamingResponse, ApiError> {
        let (response, lease) =
            self.request_with_optional_timeout(remote, method, path, query, body, None)?;
        Ok(RemoteStreamingResponse {
            response: Some(response),
            authority: RemoteStreamingAuthority::new(
                lease,
                self.configs.clone(),
                self.config_generation.clone(),
            ),
        })
    }

    fn request_with_optional_timeout(
        &self,
        remote: &RemoteConfig,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<(BlockingHttpResponse, RemoteRequestLease), ApiError> {
        let lease = self.connection(remote)?;
        self.request_with_optional_timeout_for_lease(lease, method, path, query, body, timeout)
    }

    fn request_with_optional_timeout_for_lease(
        &self,
        mut lease: RemoteRequestLease,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<(BlockingHttpResponse, RemoteRequestLease), ApiError> {
        self.ensure_lease_current(&lease)?;
        lease.connection.ensure_request_output_available()?;
        let is_mutating = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
        let available = lease.connection.ensure_available(
            self.client.client(),
            &lease.pinned,
            #[cfg(test)]
            Some(&|| self.run_test_before_remote_process_lock()),
        );
        let (base_url, writer_process, continuity_generation) =
            self.prefer_current_lease(&lease, available)?;
        let url = format!("{base_url}{path}");
        let mut request = self.client.client().request(method, &url);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(payload) = body {
            request = request.json(&payload);
        }
        // Availability checks can perform IO. Recheck the terminal latch and
        // selected SSH child at the send boundary so a stopped mirror or
        // superseded child cannot dispatch new mutations.
        lease.connection.ensure_request_output_available()?;
        #[cfg(test)]
        self.run_test_before_remote_request_send();
        #[cfg(not(test))]
        if writer_process.is_none() {
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        let _dial_port_lease = if let Some(observed) = writer_process.as_ref() {
            let Some(port_lease) = lease
                .connection
                .pin_live_current_writer_process_port(observed)
            else {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            };
            port_lease
        } else {
            None
        };
        #[cfg(test)]
        self.run_test_after_remote_request_writer_pin();
        lease.writer_process = writer_process;
        lease.state_continuity_generation = continuity_generation;
        lease.mutating_dispatched = is_mutating;
        let response = match request.send() {
            Ok(response) => response,
            Err(err) => {
                self.ensure_lease_current(&lease)?;
                if let Some(observed) = lease.writer_process.as_ref()
                    && !lease.connection.is_live_current_writer_process(observed)
                {
                    if err.is_connect() || !is_mutating {
                        return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
                    }
                    return Err(ApiError::bad_gateway(
                        REMOTE_MUTATION_OUTCOME_UNKNOWN_AFTER_TRANSPORT_CHANGE,
                    )
                    .with_kind(ApiErrorKind::RemoteConnectionUnavailable));
                }
                eprintln!(
                    "failed to contact remote `{}` at {}: {err}",
                    lease.pinned.name,
                    lease.pinned.host.as_deref().unwrap_or("unknown host")
                );
                return Err(ApiError::bad_gateway(remote_connection_issue_message(
                    &lease.pinned.name,
                ))
                .with_kind(ApiErrorKind::RemoteConnectionUnavailable));
            }
        };
        self.ensure_lease_current(&lease)?;
        Ok((response, lease))
    }

    /// Claims and starts the bridge for the authoritative config currently
    /// published under `remote_id`. Config lookup, cache insertion, and the
    /// started flag are one configs -> connections critical section: a later
    /// settings publication must therefore either observe the claim and queue
    /// a restart, or win first and make this claim use its newer config.
    pub(crate) fn start_event_bridge_by_id(&self, state: AppState, remote_id: &str) {
        match self.claim_event_bridge(remote_id) {
            Ok(Some(connection)) => {
                connection.spawn_claimed_event_bridge(self.client.client().clone(), state)
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "remote event bridge `{remote_id}` was not started: {}",
                    err.message
                );
            }
        }
    }

    /// Claims and starts the bridge only when the exact request lease still
    /// owns the settings-published connection. Remote create responses use
    /// this path before localization so an old endpoint cannot claim the
    /// replacement endpoint's bridge in the post-decode race window.
    pub(crate) fn start_event_bridge_for_lease(
        &self,
        state: AppState,
        lease: &RemoteRequestLease,
    ) -> Result<(), ApiError> {
        if let Some(connection) = self.claim_event_bridge_for_lease(lease)? {
            connection.spawn_claimed_event_bridge(self.client.client().clone(), state);
        }
        Ok(())
    }

    pub(crate) fn claim_event_bridge(
        &self,
        remote_id: &str,
    ) -> Result<Option<Arc<RemoteConnection>>, ApiError> {
        self.claim_event_bridge_with_expected_lease(remote_id, None, |_| {})
    }

    fn claim_event_bridge_for_lease(
        &self,
        lease: &RemoteRequestLease,
    ) -> Result<Option<Arc<RemoteConnection>>, ApiError> {
        self.claim_event_bridge_with_expected_lease(&lease.pinned.id, Some(lease), |_| {})
    }

    #[cfg(test)]
    pub(crate) fn claim_event_bridge_with_locked_claim(
        &self,
        remote_id: &str,
        on_locked_claim: impl FnOnce(&Arc<RemoteConnection>),
    ) -> Result<Option<Arc<RemoteConnection>>, ApiError> {
        self.claim_event_bridge_with_expected_lease(remote_id, None, on_locked_claim)
    }

    fn claim_event_bridge_with_expected_lease(
        &self,
        remote_id: &str,
        expected_lease: Option<&RemoteRequestLease>,
        on_locked_claim: impl FnOnce(&Arc<RemoteConnection>),
    ) -> Result<Option<Arc<RemoteConnection>>, ApiError> {
        let configs = self
            .configs
            .lock()
            .expect("remote registry config mutex poisoned");
        let current = configs
            .get(remote_id)
            .cloned()
            .ok_or_else(|| ApiError::bad_request(format!("unknown remote `{remote_id}`")))?;
        if let Some(lease) = expected_lease {
            ensure_remote_routing_config(Some(&current), &lease.pinned)?;
            lease.connection.ensure_pinned_route(&lease.pinned)?;
        }
        let mut desired_event_bridges = self
            .desired_event_bridges
            .lock()
            .expect("remote event bridge subscription mutex poisoned");
        if !current.enabled {
            desired_event_bridges.insert(remote_id.to_owned());
            return Ok(None);
        }
        let mut connections = self
            .connections
            .lock()
            .expect("remote registry mutex poisoned");
        let (connection, retired_connection) = if let Some(lease) = expected_lease {
            let connection = connections
                .get(remote_id)
                .filter(|connection| Arc::ptr_eq(connection, &lease.connection))
                .cloned()
                .ok_or_else(|| ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST))?;
            (connection, None)
        } else {
            // Publication normally removes changed entries before replacing
            // the authoritative map. Share `connection()`'s defensive
            // retirement so a stale cache entry can never be claimed if that
            // invariant breaks.
            let retired_connection =
                Self::retire_stale_cached_connection_locked(&mut connections, remote_id, &current);
            let connection = connections
                .entry(remote_id.to_owned())
                .or_insert_with(|| {
                    Arc::new(RemoteConnection::new(
                        current,
                        self.config_generation.load(Ordering::Acquire),
                    ))
                })
                .clone();
            (connection, retired_connection)
        };
        desired_event_bridges.insert(remote_id.to_owned());
        if connection.output_limited() {
            return Ok(None);
        }
        connection
            .event_bridge_shutdown
            .store(false, Ordering::SeqCst);
        let already_started = connection.event_bridge_started.swap(true, Ordering::SeqCst);
        // Test seams can pause here to prove that publication cannot observe
        // the cached connection before bridge ownership has been claimed.
        on_locked_claim(&connection);
        drop(connections);
        drop(desired_event_bridges);
        drop(configs);
        if let Some(connection) = retired_connection {
            connection.stop_event_bridge();
        }
        if already_started {
            return Ok(None);
        }
        Ok(Some(connection))
    }
}

pub(crate) const REMOTE_STREAM_PENDING: u8 = 0;
pub(crate) const REMOTE_STREAM_LIVE: u8 = 1;
pub(crate) const REMOTE_STREAM_OUTPUT_LIMIT: u8 = 2;

#[derive(Clone)]
pub(crate) struct CurrentRemoteWriterProcess {
    writer_process: Arc<()>,
    foreign_ssh_peer: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    forwarded_port: u16,
    port_lease: Option<Arc<RemoteForwardPortLease>>,
}

impl CurrentRemoteWriterProcess {
    pub(crate) fn matches_writer_process(&self, expected: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.writer_process, expected)
    }

    /// Nonblocking liveness check. Callers invoke this while still holding the
    /// `current_writer_process` leaf mutex so teardown (`disconnect` /
    /// `ensure_available`, which clears `current_writer_process` before calling
    /// `kill_and_wait`) can never cause a caller under `StateInner` to wait on
    /// `Child::wait()`. Peer lookup reads cached `child_pid` without locking
    /// `child`, so `WouldBlock` while `current_writer_process` still holds this
    /// entry means a live non-teardown caller is probing it, never a confirmed
    /// exit or replacement.
    fn is_alive_nonblocking(&self) -> bool {
        match self.child.try_lock() {
            Ok(mut child) => matches!(child.try_wait(), Ok(None)),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(_)) => false,
        }
    }
}

/// Represents remote connection.
pub(crate) struct RemoteConnection {
    /// Immutable routing identity captured when this connection is created.
    /// Settings publication retires and replaces the whole connection instead
    /// of mutating an endpoint in place.
    pub(crate) config: RemoteConfig,
    /// Publication generation that owns inbound bridge frames from this
    /// connection. Request leases instead capture the current generation at
    /// issuance, even when they reuse an older still-authoritative connection.
    pub(crate) authority_generation: u64,
    /// Monotonic route-retirement fence; all loads and stores use SeqCst.
    pub(crate) retired: AtomicBool,
    /// Invalidates state-localizing request leases when the event bridge loses
    /// continuity or a replacement SSH child takes over without replacing this
    /// connection. Transport-only consumers deliberately ignore this epoch.
    pub(crate) state_continuity_generation: AtomicU64,
    /// Last `state_continuity_generation` whose remote watermarks in
    /// `StateInner` were synchronized or cleared. Synchronized under
    /// `StateInner` + `current_writer_process` so a replacement SSH child
    /// resets stale watermarks from its predecessor without disturbing its own
    /// `state_continuity_generation`.
    pub(crate) synced_continuity_generation: AtomicU64,
    /// Records whether this connection has already published an SSH child so
    /// initial child installation preserves existing continuity while any
    /// subsequent replacement (direct or after disconnect) advances the epoch.
    pub(crate) had_published_process: AtomicBool,
    pub(crate) forwarded_port: u16,
    pub(crate) process: Mutex<Option<RemoteProcessHandle>>,
    /// Published identity, foreign-peer proof, and liveness handle of the
    /// currently installed SSH child, kept in a dedicated leaf lock so credit
    /// decisions never contend with `process` I/O.
    pub(crate) current_writer_process: Mutex<Option<CurrentRemoteWriterProcess>>,
    pub(crate) event_bridge_started: AtomicBool,
    pub(crate) event_bridge_shutdown: AtomicBool,
    // Only replacement by an explicit settings change resets a terminal latch.
    pub(crate) event_stream_status: AtomicU8,
}

impl RemoteConnection {
    /// Creates a new instance.
    pub(crate) fn new(remote: RemoteConfig, authority_generation: u64) -> Self {
        Self {
            config: remote,
            authority_generation,
            retired: AtomicBool::new(false),
            state_continuity_generation: AtomicU64::new(1),
            synced_continuity_generation: AtomicU64::new(1),
            had_published_process: AtomicBool::new(false),
            forwarded_port: 0,
            process: Mutex::new(None),
            current_writer_process: Mutex::new(None),
            event_bridge_started: AtomicBool::new(false),
            event_bridge_shutdown: AtomicBool::new(false),
            event_stream_status: AtomicU8::new(REMOTE_STREAM_PENDING),
        }
    }

    pub(crate) fn config(&self) -> RemoteConfig {
        self.config.clone()
    }

    fn replace_process_locked(
        &self,
        slot: &mut Option<RemoteProcessHandle>,
        handle: Option<RemoteProcessHandle>,
    ) -> (Option<RemoteProcessHandle>, u64) {
        let mut current = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        let continuity_generation = if handle.is_some() {
            if self.had_published_process.swap(true, Ordering::SeqCst) {
                // Establish a fresh continuity epoch atomically with publishing
                // the replacement child so any superseded child's unwinding
                // bridge cannot disturb this child's generation and stale
                // watermarks from the predecessor are reset on first admitted
                // state access.
                self.state_continuity_generation
                    .fetch_add(1, Ordering::SeqCst)
                    + 1
            } else {
                self.state_continuity_generation.load(Ordering::SeqCst)
            }
        } else {
            self.state_continuity_generation.load(Ordering::SeqCst)
        };
        let published = handle.as_ref().map(|handle| CurrentRemoteWriterProcess {
            writer_process: handle.writer_process.clone(),
            foreign_ssh_peer: handle.foreign_ssh_peer.clone(),
            child: handle.child.clone(),
            forwarded_port: handle.forwarded_port,
            port_lease: handle.port_lease.clone(),
        });
        let previous = std::mem::replace(slot, handle);
        *current = published;
        (previous, continuity_generation)
    }

    fn store_process_locked(
        &self,
        slot: &mut Option<RemoteProcessHandle>,
        handle: Option<RemoteProcessHandle>,
    ) -> u64 {
        let (_previous, continuity_generation) = self.replace_process_locked(slot, handle);
        continuity_generation
    }

    #[cfg(test)]
    pub(crate) fn set_test_process(&self, handle: Option<RemoteProcessHandle>) {
        let previous = {
            let mut process = self.process.lock().expect("remote process mutex poisoned");
            self.replace_process_locked(&mut process, handle).0
        };
        if let Some(previous) = previous {
            previous.kill_and_wait();
        }
    }

    #[cfg(test)]
    pub(crate) fn test_lock_process(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<RemoteProcessHandle>> {
        self.process.lock().expect("remote process mutex poisoned")
    }

    #[cfg(test)]
    pub(crate) fn publish_test_process_locked(
        &self,
        slot: &mut Option<RemoteProcessHandle>,
        handle: Option<RemoteProcessHandle>,
    ) -> Option<RemoteProcessHandle> {
        self.replace_process_locked(slot, handle).0
    }

    /// Capture the installed transport before reading observations from it.
    pub(crate) fn writer_process(&self) -> Option<Arc<()>> {
        self.current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned")
            .as_ref()
            .map(|entry| entry.writer_process.clone())
    }

    fn writer_process_port_and_continuity(
        &self,
    ) -> Option<(Arc<()>, u16, u64, Option<Arc<RemoteForwardPortLease>>)> {
        let guard = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        let continuity_generation = self.state_continuity_generation.load(Ordering::SeqCst);
        guard.as_ref().map(|entry| {
            (
                entry.writer_process.clone(),
                self.resolved_handle_port(entry.forwarded_port),
                continuity_generation,
                entry.port_lease.clone(),
            )
        })
    }

    pub(crate) fn is_continuity_synced(&self) -> bool {
        self.synced_continuity_generation.load(Ordering::SeqCst)
            == self.state_continuity_generation.load(Ordering::SeqCst)
    }

    /// Returns whether `observed` is still the installed, live SSH child on
    /// this connection without waiting on process I/O or reaping.
    pub(crate) fn is_live_current_writer_process(&self, observed: &Arc<()>) -> bool {
        let guard = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        guard.as_ref().is_some_and(|current| {
            Arc::ptr_eq(&current.writer_process, observed) && current.is_alive_nonblocking()
        })
    }

    /// Atomically verifies that `observed` is still the installed, live SSH
    /// child on this non-retired connection and clones its forward-port lease
    /// under `current_writer_process` so callers holding the lease across
    /// `send()` prevent the forward port from being recycled to a successor
    /// child while their dial is still in flight.
    pub(crate) fn pin_live_current_writer_process_port(
        &self,
        observed: &Arc<()>,
    ) -> Option<Option<Arc<RemoteForwardPortLease>>> {
        if self.retired.load(Ordering::SeqCst) {
            return None;
        }
        let guard = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        let current = guard.as_ref()?;
        if !Arc::ptr_eq(&current.writer_process, observed) || !current.is_alive_nonblocking() {
            return None;
        }
        Some(current.port_lease.clone())
    }

    /// Atomically verifies `expected_continuity_generation` (when supplied),
    /// verifies that `observed` is still the installed, live SSH child on this
    /// non-retired connection, captures its direct foreign-peer proof, and
    /// synchronizes `synced_continuity_generation` via `sync_watermarks` while
    /// holding the leaf `current_writer_process` mutex alongside the caller's
    /// `StateInner` lock.
    ///
    /// Because child replacement (`replace_process_locked`) also holds
    /// `current_writer_process` to publish the replacement child and advance
    /// `state_continuity_generation`, a superseded child can never pass
    /// admission and then certify its successor's continuity generation.
    pub(crate) fn admit_and_sync_writer_process_locked(
        &self,
        expected_remote: &RemoteConfig,
        expected_continuity_generation: Option<u64>,
        observed: Option<&Arc<()>>,
        sync_watermarks: impl FnOnce(),
    ) -> Result<(Option<bool>, u64), ApiError> {
        if self.retired.load(Ordering::SeqCst) {
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        let guard = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        let current_gen = self.state_continuity_generation.load(Ordering::SeqCst);
        if expected_continuity_generation.is_some_and(|expected| expected != current_gen) {
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        let proof = match observed {
            Some(observed) => {
                let Some(current) = guard.as_ref() else {
                    return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
                };
                if !Arc::ptr_eq(&current.writer_process, observed)
                    || !current.is_alive_nonblocking()
                {
                    return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
                }
                let proven_foreign = expected_remote.transport == RemoteTransport::Ssh
                    && self.ensure_pinned_route(expected_remote).is_ok()
                    && current.foreign_ssh_peer.load(Ordering::SeqCst)
                    && !self.retired.load(Ordering::SeqCst);
                Some(proven_foreign)
            }
            #[cfg(not(test))]
            None if expected_remote.transport == RemoteTransport::Ssh => {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            }
            None => None,
        };
        if self.synced_continuity_generation.load(Ordering::SeqCst) != current_gen {
            sync_watermarks();
            self.synced_continuity_generation
                .store(current_gen, Ordering::SeqCst);
        }
        Ok((proof, current_gen))
    }

    /// Atomically verifies that `observed` is still the installed, live SSH
    /// child on this non-retired connection before latching
    /// `REMOTE_STREAM_OUTPUT_LIMIT`, advancing `state_continuity_generation`,
    /// and clearing remote watermarks under the same leaf lock acquisition.
    pub(crate) fn latch_output_limit_for_writer_locked(
        &self,
        expected_remote: &RemoteConfig,
        observed: Option<&Arc<()>>,
        clear_watermarks: impl FnOnce(),
    ) -> Result<(), ApiError> {
        if self.retired.load(Ordering::SeqCst) {
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        let guard = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        match observed {
            Some(observed) => {
                let Some(current) = guard.as_ref() else {
                    return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
                };
                if !Arc::ptr_eq(&current.writer_process, observed)
                    || !current.is_alive_nonblocking()
                {
                    return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
                }
            }
            #[cfg(not(test))]
            None if expected_remote.transport == RemoteTransport::Ssh => {
                return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
            }
            None => {}
        }
        let _ = expected_remote;
        self.event_stream_status
            .store(REMOTE_STREAM_OUTPUT_LIMIT, Ordering::SeqCst);
        let next_gen = self
            .state_continuity_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        clear_watermarks();
        self.synced_continuity_generation
            .store(next_gen, Ordering::SeqCst);
        Ok(())
    }

    /// Settle pending Windows SSH startup diagnostics off-lock once the drain
    /// thread publishes OpenSSH's direct connection lines. Conservative until
    /// proven.
    pub(crate) fn settle_writer_peer_if_pending(&self) {
        #[cfg(all(windows, not(test)))]
        {
            let Ok(mut process) = self.process.try_lock() else {
                return;
            };
            if let Some(handle) = process.as_mut()
                && !handle.foreign_ssh_peer.load(Ordering::SeqCst)
                && handle.startup_diagnostics.is_some()
            {
                let port = self.resolved_handle_port(handle.forwarded_port);
                handle.capture_writer_peer(port, &self.config);
            }
        }
    }

    /// Only the live child that supplied the observation can prove locality.
    /// Evaluates identity, proof, and nonblocking liveness while holding the
    /// leaf identity cell so teardown can never wait on `Child::wait()` under
    /// `StateInner`.
    pub(crate) fn proves_writer_elsewhere(
        &self,
        current: &RemoteConfig,
        observed: &Arc<()>,
    ) -> bool {
        if current.transport != RemoteTransport::Ssh || self.ensure_pinned_route(current).is_err() {
            return false;
        }
        let guard = self
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        guard.as_ref().is_some_and(|installed| {
            Arc::ptr_eq(&installed.writer_process, observed)
                && installed.foreign_ssh_peer.load(Ordering::SeqCst)
                && installed.is_alive_nonblocking()
        }) && !self.retired.load(Ordering::SeqCst)
    }

    pub(crate) fn output_limited(&self) -> bool {
        self.event_stream_status.load(Ordering::SeqCst) == REMOTE_STREAM_OUTPUT_LIMIT
    }

    fn ensure_request_output_available(&self) -> Result<(), ApiError> {
        if self.output_limited() {
            return Err(ApiError::conflict(
                "Remote live output is stopped after an output limit. No remote request was sent; disable and re-enable the remote to resume.",
            ));
        }
        Ok(())
    }

    pub(crate) fn disconnect(&self) {
        let mut process = self.process.lock().expect("remote process mutex poisoned");
        let previous = self.replace_process_locked(&mut process, None).0;
        if let Some(handle) = previous {
            handle.kill_and_wait();
        }
    }

    /// Stops event bridge.
    pub(crate) fn stop_event_bridge(&self) {
        self.event_bridge_shutdown.store(true, Ordering::SeqCst);
        self.disconnect();
    }

    fn wait_for_bridge_retry_or_shutdown(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        loop {
            if self.event_bridge_shutdown.load(Ordering::SeqCst) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            thread::sleep(std::cmp::min(
                REMOTE_EVENT_SHUTDOWN_POLL_INTERVAL,
                deadline.saturating_duration_since(now),
            ));
        }
    }

    fn base_url_for_port(port: u16) -> String {
        format!("http://127.0.0.1:{port}")
    }

    fn resolved_handle_port(&self, handle_port: u16) -> u16 {
        if handle_port != 0 {
            handle_port
        } else {
            self.forwarded_port
        }
    }

    #[cfg(test)]
    pub(crate) fn base_url(&self) -> String {
        Self::base_url_for_port(self.forwarded_port)
    }

    pub(crate) fn ensure_pinned_route(&self, pinned: &RemoteConfig) -> Result<(), ApiError> {
        // The config comparison is defensive: the field is immutable, while
        // `retired` is the live publication signal.
        if self.retired.load(Ordering::SeqCst) || !same_remote_routing_config(&self.config, pinned)
        {
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        Ok(())
    }

    pub(crate) fn ensure_state_continuity_generation(&self, expected: u64) -> Result<(), ApiError> {
        if self.state_continuity_generation.load(Ordering::SeqCst) != expected {
            return Err(ApiError::conflict(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST));
        }
        Ok(())
    }

    /// Ensures available and returns the base URL paired with the published
    /// healthy SSH child identity and its active state-continuity generation.
    fn ensure_available(
        &self,
        client: &BlockingHttpClient,
        pinned: &RemoteConfig,
        #[cfg(test)] before_process_lock: Option<&dyn Fn()>,
    ) -> Result<(String, Option<Arc<()>>, u64), ApiError> {
        self.ensure_pinned_route(pinned)?;
        validate_remote_connection_config(pinned)?;
        if pinned.transport != RemoteTransport::Ssh {
            return Err(ApiError::bad_request(format!(
                "remote `{}` does not use SSH transport",
                pinned.name
            )));
        }
        #[cfg(test)]
        let fallback_base_url = self.base_url();

        // Only take the lock-free health fast path when a healthy SSH child is
        // already published; callers racing an in-flight startup between
        // `wait_for_remote_health` and `store_process_locked` must wait on
        // `self.process` so they never send requests or open SSE streams with
        // an empty writer-process identity. Each SSH child binds its own
        // loopback forward port so a caller bound to child A cannot connect to
        // replacement child B.
        if let Some((writer_process, port, continuity_generation, _health_port_lease)) =
            self.writer_process_port_and_continuity()
        {
            let child_base_url = Self::base_url_for_port(port);
            if remote_healthcheck(client, &child_base_url).is_ok()
                && self.is_live_current_writer_process(&writer_process)
                && self.state_continuity_generation.load(Ordering::SeqCst) == continuity_generation
            {
                self.ensure_pinned_route(pinned)?;
                return Ok((child_base_url, Some(writer_process), continuity_generation));
            }
        }

        #[cfg(test)]
        if let Some(hook) = before_process_lock {
            hook();
        }

        let mut process = self.process.lock().expect("remote process mutex poisoned");
        if let Some(handle) = process.as_mut() {
            let handle_base_url =
                Self::base_url_for_port(self.resolved_handle_port(handle.forwarded_port));
            let child_status = {
                let mut current = self
                    .current_writer_process
                    .lock()
                    .expect("remote writer process mutex poisoned");
                let status = handle
                    .child
                    .lock()
                    .expect("remote child mutex poisoned")
                    .try_wait();
                if !matches!(status, Ok(None)) {
                    *current = None;
                }
                status
            };
            match child_status {
                Ok(Some(_)) => {
                    *process = None;
                }
                Ok(None) => {
                    #[cfg(not(test))]
                    let forward_owned =
                        crate::engram::turn_checks::process_owns_ipv4_loopback_listener(
                            handle.child_pid,
                            self.resolved_handle_port(handle.forwarded_port),
                        );
                    #[cfg(test)]
                    let forward_owned = true;
                    if forward_owned && remote_healthcheck(client, &handle_base_url).is_ok() {
                        self.ensure_pinned_route(pinned)?;
                        let continuity_generation = {
                            let _guard = self
                                .current_writer_process
                                .lock()
                                .expect("remote writer process mutex poisoned");
                            self.state_continuity_generation.load(Ordering::SeqCst)
                        };
                        return Ok((
                            handle_base_url,
                            Some(handle.writer_process.clone()),
                            continuity_generation,
                        ));
                    }
                    let previous = self.replace_process_locked(&mut process, None).0;
                    if let Some(handle) = previous {
                        handle.kill_and_wait();
                    }
                }
                Err(_) => {
                    *process = None;
                }
            }
        }

        #[cfg(test)]
        if process.is_none() && remote_healthcheck(client, &fallback_base_url).is_ok() {
            self.ensure_pinned_route(pinned)?;
            let continuity_generation = self.state_continuity_generation.load(Ordering::SeqCst);
            return Ok((fallback_base_url, None, continuity_generation));
        }

        self.ensure_pinned_route(pinned)?;
        let managed_attempt = self.start_process(pinned, RemoteProcessMode::ManagedServer)?;
        let managed_base_url = Self::base_url_for_port(managed_attempt.forwarded_port);
        match wait_for_remote_health(client, &managed_base_url, managed_attempt) {
            Ok(mut handle) => {
                handle.capture_writer_peer(handle.forwarded_port, pinned);
                if let Err(err) = self.ensure_pinned_route(pinned) {
                    handle.kill_and_wait();
                    return Err(err);
                }
                if !handle.is_alive_nonblocking() {
                    handle.kill_and_wait();
                    return Err(ApiError::bad_gateway(remote_connection_issue_message(
                        &pinned.name,
                    ))
                    .with_kind(ApiErrorKind::RemoteConnectionUnavailable));
                }
                let writer_process = handle.writer_process.clone();
                let continuity_generation = self.store_process_locked(&mut process, Some(handle));
                Ok((
                    managed_base_url,
                    Some(writer_process),
                    continuity_generation,
                ))
            }
            Err(managed_error) => {
                self.ensure_pinned_route(pinned)?;
                let tunnel_attempt = self.start_process(pinned, RemoteProcessMode::TunnelOnly)?;
                let tunnel_base_url = Self::base_url_for_port(tunnel_attempt.forwarded_port);
                match wait_for_remote_health(client, &tunnel_base_url, tunnel_attempt) {
                    Ok(mut handle) => {
                        handle.capture_writer_peer(handle.forwarded_port, pinned);
                        if let Err(err) = self.ensure_pinned_route(pinned) {
                            handle.kill_and_wait();
                            return Err(err);
                        }
                        if !handle.is_alive_nonblocking() {
                            handle.kill_and_wait();
                            return Err(ApiError::bad_gateway(remote_connection_issue_message(
                                &pinned.name,
                            ))
                            .with_kind(ApiErrorKind::RemoteConnectionUnavailable));
                        }
                        let writer_process = handle.writer_process.clone();
                        let continuity_generation =
                            self.store_process_locked(&mut process, Some(handle));
                        Ok((tunnel_base_url, Some(writer_process), continuity_generation))
                    }
                    Err(tunnel_error) => {
                        eprintln!(
                            "remote SSH connection failed for `{}`. managed start failed: {}. tunnel-only fallback failed: {}",
                            pinned.name, managed_error, tunnel_error
                        );
                        Err(
                            ApiError::bad_gateway(remote_connection_issue_message(&pinned.name))
                                .with_kind(ApiErrorKind::RemoteConnectionUnavailable),
                        )
                    }
                }
            }
        }
    }

    /// Starts process.
    fn start_process(
        &self,
        remote: &RemoteConfig,
        mode: RemoteProcessMode,
    ) -> Result<RemoteProcessHandle, ApiError> {
        let port_lease = allocate_remote_forward_port_lease()?;
        let forwarded_port = port_lease.port();
        let mut command = Command::new("ssh");
        #[cfg(all(windows, not(test)))]
        command.args(["-o", "LogLevel=DEBUG1"]);
        for arg in remote_ssh_command_args(remote, forwarded_port, mode)? {
            command.arg(arg);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = spawn_remote_ssh(&mut command)
            .map_err(|err| local_ssh_start_error(&remote.name, err))?;
        #[cfg(all(windows, not(test)))]
        let mut child = child;
        #[cfg(all(windows, not(test)))]
        let startup_diagnostics = child.stderr.take().and_then(SshStartupDiagnostics::drain);
        let child_pid = child.id();
        Ok(RemoteProcessHandle {
            child: Arc::new(Mutex::new(child)),
            child_pid,
            forwarded_port,
            port_lease: Some(port_lease),
            mode,
            foreign_ssh_peer: Arc::new(AtomicBool::new(false)),
            writer_process: Arc::new(()),
            #[cfg(all(windows, not(test)))]
            startup_diagnostics,
        })
    }

    /// Starts a bridge whose ownership was claimed atomically by the registry.
    pub(crate) fn spawn_claimed_event_bridge(
        self: &Arc<Self>,
        client: BlockingHttpClient,
        state: AppState,
    ) {
        if self.retired.load(Ordering::SeqCst) {
            self.event_bridge_started.store(false, Ordering::SeqCst);
            return;
        }

        let connection = Arc::clone(self);
        thread::spawn(move || {
            /// Represents event bridge reset.
            struct EventBridgeReset {
                connection: Arc<RemoteConnection>,
                #[cfg(test)]
                registry: Arc<RemoteRegistry>,
            }

            impl Drop for EventBridgeReset {
                /// Releases resources when the value is dropped.
                fn drop(&mut self) {
                    self.connection
                        .event_bridge_started
                        .store(false, Ordering::SeqCst);
                    #[cfg(test)]
                    self.registry.run_test_on_remote_bridge_exit();
                }
            }

            let _reset = EventBridgeReset {
                connection: Arc::clone(&connection),
                #[cfg(test)]
                registry: state.remote_registry.clone(),
            };
            let remote = connection.config();

            loop {
                if connection.event_bridge_shutdown.load(Ordering::SeqCst)
                    || connection.retired.load(Ordering::SeqCst)
                {
                    break;
                }

                // Settings validation normally reserves Local transport for
                // the built-in local authority, which does not need a bridge.
                // Keep this defensive wait path for legacy/test registry
                // entries without attempting to launch SSH for them.
                if remote.transport != RemoteTransport::Ssh {
                    if !state.clear_remote_bridge_continuity_if_current_for_writer(
                        &remote,
                        &connection,
                        None,
                    ) {
                        break;
                    }
                    if connection.wait_for_bridge_retry_or_shutdown(REMOTE_EVENT_RETRY_DELAY) {
                        break;
                    }
                    continue;
                }

                let (base_url, writer_process, _continuity_generation) = match connection
                    .ensure_available(
                        &client,
                        &remote,
                        #[cfg(test)]
                        Some(&|| state.remote_registry.run_test_before_remote_process_lock()),
                    ) {
                    Ok(available) => available,
                    Err(err) => {
                        eprintln!(
                            "remote event bridge `{}` failed to connect: {err:#?}",
                            remote.id
                        );
                        if !state.clear_remote_bridge_continuity_if_current_for_writer(
                            &remote,
                            &connection,
                            None,
                        ) {
                            break;
                        }
                        if connection.wait_for_bridge_retry_or_shutdown(REMOTE_EVENT_RETRY_DELAY) {
                            break;
                        }
                        continue;
                    }
                };

                #[cfg(test)]
                state
                    .remote_registry
                    .run_test_before_remote_event_stream_open();
                #[cfg(not(test))]
                if writer_process.is_none() {
                    if !state.clear_remote_bridge_continuity_if_current_for_writer(
                        &remote,
                        &connection,
                        None,
                    ) {
                        break;
                    }
                    if connection.wait_for_bridge_retry_or_shutdown(REMOTE_EVENT_RETRY_DELAY) {
                        break;
                    }
                    continue;
                }
                let dial_port_lease = if let Some(observed) = writer_process.as_ref() {
                    let Some(port_lease) =
                        connection.pin_live_current_writer_process_port(observed)
                    else {
                        if !state.clear_remote_bridge_continuity_if_current_for_writer(
                            &remote,
                            &connection,
                            writer_process.as_ref(),
                        ) {
                            break;
                        }
                        if connection.wait_for_bridge_retry_or_shutdown(REMOTE_EVENT_RETRY_DELAY) {
                            break;
                        }
                        continue;
                    };
                    port_lease
                } else {
                    None
                };
                let response_result = client
                    .get(format!("{base_url}/api/events?nativeOnly=1"))
                    .send();
                drop(dial_port_lease);
                let response = match response_result {
                    Ok(response) => response,
                    Err(err) => {
                        eprintln!(
                            "remote event bridge `{}` failed to connect: {err:#?}",
                            remote.id
                        );
                        if !state.clear_remote_bridge_continuity_if_current_for_writer(
                            &remote,
                            &connection,
                            writer_process.as_ref(),
                        ) {
                            break;
                        }
                        if connection.wait_for_bridge_retry_or_shutdown(REMOTE_EVENT_RETRY_DELAY) {
                            break;
                        }
                        continue;
                    }
                };

                if let Err(err) = process_remote_event_stream(
                    &state,
                    &remote,
                    &connection,
                    writer_process.clone(),
                    response,
                ) {
                    if err.downcast_ref::<RemoteOutputLimitTerminal>().is_some() {
                        break;
                    }
                    eprintln!("remote event bridge `{}` disconnected: {err:#}", remote.id);
                }
                if !state.clear_remote_bridge_continuity_if_current_for_writer(
                    &remote,
                    &connection,
                    writer_process.as_ref(),
                ) {
                    break;
                }
                if connection.wait_for_bridge_retry_or_shutdown(REMOTE_EVENT_RETRY_DELAY) {
                    break;
                }
            }
        });
    }
}

pub(crate) fn local_ssh_start_error(remote_name: &str, err: std::io::Error) -> ApiError {
    eprintln!("failed to start SSH connection for remote `{remote_name}`: {err}");
    ApiError::bad_gateway(local_ssh_start_issue_message(remote_name))
        .with_kind(ApiErrorKind::RemoteConnectionUnavailable)
}

/// Represents the remote process handle.
pub(crate) struct RemoteProcessHandle {
    pub(crate) child: Arc<Mutex<Child>>,
    pub(crate) child_pid: u32,
    pub(crate) forwarded_port: u16,
    pub(crate) port_lease: Option<Arc<RemoteForwardPortLease>>,
    pub(crate) mode: RemoteProcessMode,
    pub(crate) foreign_ssh_peer: Arc<AtomicBool>,
    pub(crate) writer_process: Arc<()>,
    #[cfg(all(windows, not(test)))]
    pub(crate) startup_diagnostics: Option<SshStartupDiagnostics>,
}

impl RemoteProcessHandle {
    pub(crate) fn is_alive_nonblocking(&self) -> bool {
        let mut child = self.child.lock().expect("remote child mutex poisoned");
        matches!(child.try_wait(), Ok(None))
    }

    pub(crate) fn kill_and_wait(&self) {
        let mut child = self.child.lock().expect("remote child mutex poisoned");
        let _ = child.kill();
        let _ = child.wait();
    }

    fn capture_writer_peer(&mut self, forward_port: u16, remote: &RemoteConfig) {
        #[cfg(all(windows, not(test)))]
        {
            let Some(diagnostics) = self.startup_diagnostics.as_ref() else {
                return;
            };
            match diagnostics.direct_peer_status() {
                SshStartupPeerStatus::Pending => {
                    // Drain thread may still be reading OpenSSH's startup lines;
                    // stay conservative while pending and allow off-lock settle.
                    self.foreign_ssh_peer.store(false, Ordering::SeqCst);
                }
                SshStartupPeerStatus::Disqualified => {
                    self.foreign_ssh_peer.store(false, Ordering::SeqCst);
                    self.startup_diagnostics = None;
                }
                SshStartupPeerStatus::Direct(direct_peer) => {
                    let proven = has_direct_foreign_peer(
                        self.child_pid,
                        forward_port,
                        remote.port.unwrap_or(DEFAULT_SSH_REMOTE_PORT),
                        Some(direct_peer),
                    );
                    self.foreign_ssh_peer.store(proven, Ordering::SeqCst);
                    self.startup_diagnostics = None;
                }
            }
        }
        #[cfg(not(all(windows, not(test))))]
        {
            let _ = (
                self.child_pid,
                forward_port,
                remote,
                has_direct_foreign_peer,
            );
            self.foreign_ssh_peer.store(false, Ordering::SeqCst);
        }
    }
}

/// Enumerates remote process modes.
#[derive(Clone, Copy)]
pub(crate) enum RemoteProcessMode {
    ManagedServer,
    TunnelOnly,
}

/// Represents remote scope.
#[derive(Clone)]
pub(crate) struct RemoteScope {
    pub(crate) remote: RemoteConfig,
    pub(crate) remote_project_id: Option<String>,
    pub(crate) remote_session_id: Option<String>,
}

/// Represents the remote session target.
#[derive(Clone)]
pub(crate) struct RemoteSessionTarget {
    pub(crate) local_session_id: String,
    pub(crate) remote: RemoteConfig,
    pub(crate) remote_session_id: String,
}

/// Represents the remote orchestrator target.
#[derive(Clone)]
pub(crate) struct RemoteOrchestratorTarget {
    pub(crate) local_instance_id: String,
    pub(crate) remote: RemoteConfig,
    pub(crate) remote_orchestrator_id: String,
}

/// Represents remote project binding.
#[derive(Clone)]
pub(crate) struct RemoteProjectBinding {
    pub(crate) local_project_id: String,
    pub(crate) remote: RemoteConfig,
    pub(crate) remote_project_id: String,
}
