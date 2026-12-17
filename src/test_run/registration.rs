// Registration boundary beside src/test_run/index.rs and src/test_run/routes.rs.
// Owns durable launch identity, acknowledgement and bounded POST/GET diagnostic
// spans; does not execute tests,
// mint verification credit, settle tracker work, or authorize a restart.

use crate::acceptance::AcceptanceRetiredCheckReceipt;
use crate::api::{api_json_rejection, run_blocking_api};
use crate::declared_run::{DeclaredRunReservation, DeclaredRunTerminal};
use crate::engram::declared_tests::EngramDeclaredBinding;
use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::host_adapter::{
    ENGRAM_MIN_CALL_TIMEOUT, EngramAuthorityStoreKey, EngramControlWorkBinding, sha256_hex,
};
use crate::engram::source::{
    ENGRAM_SOURCE_COMMAND_BUDGET, ENGRAM_SOURCE_METADATA_BUDGET, EngramSourceOwnerAuthority,
    EngramSourceOwnerPin, EngramSourcePhasePlan, SourceOwnerMetadataWire,
    engram_source_owner_authority_locked, engram_source_owner_registration_refusal,
    engram_source_owner_run, test_run_request_source_owner,
};
use crate::engram::turn_checks::engram_note_plain_worker;
use crate::engram::verification_record::{
    TestRunVerificationAck, engram_verification_record_registration_bound,
};
use crate::federation::registry::FederationHostIdentity;
use crate::mailbox_relay::mailbox_relay_uuid;
use crate::mailbox_test_request::{TestRunCausalRequest, mailbox_test_message_selector_valid};
use crate::output::encoding::Json;
use crate::paths::normalize_user_facing_path;
use crate::persist::{
    PersistCommitUnverified, SQLITE_BUSY_TIMEOUT,
    open_sqlite_state_read_connection_with_busy_timeout,
};
use crate::persist::{PersistFence, PersistFenceError, PersistFenceProgress, PersistFenceTarget};
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{
    AppState, PersistRequest, StateInner, StateLockBlock, StateLockObserver, StateLockSpan,
    StateMutex, StateMutexGuard,
};
use crate::test_run::causal_request::{
    TestRunCausalAdmission, test_run_causal_request, test_run_request_message_id,
    test_run_retained_registration,
};
use crate::test_run::compaction::test_run_compact_is_installed;
use crate::test_run::named_root::{
    TestRunCurrentNamedBinding, TestRunNamedRoot, resolved_worktree_keys,
    test_run_request_is_committed_input,
};
use crate::test_run::native_completion::{TestRunNativeCompletion, TestRunNativeCompletionRefusal};
#[cfg(test)]
use crate::test_run::observations::TEST_TEST_RUN_ASSOCIATION_VISITS;
use crate::test_run::observations::{
    TestRunCommandObservation, TestRunProjectionSource, test_run_final_unbound_valid,
    test_run_projection_carried_matches,
};
use crate::test_run::phase_trace::TestRunPhaseTrace;
use crate::test_run::plain_writer::PlainWriter;
use crate::test_run::registration_target::test_run_registration_target;
use crate::test_run::selected_launch::selected_codex_process_identity;
use crate::test_run::typed_launch::{
    current_typed_launch_turn, typed_registration_matches_observation,
    validate_retained_causal_binding_for_request,
};
use crate::test_run::{
    TEST_RUN_STAGES_MAX, TestRunDisk, TestRunJson, test_run_display_path, test_run_path_key,
    test_run_read_json, test_run_truncate, test_run_valid_stage_name, test_runs_git_common_dir,
};
use crate::test_run::{TestRunPreset, TestRunState, TestRunSummary, TestRunUnknownReason};
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{ApiError, DurabilityPendingOperation};
use anyhow::Result;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    // Deterministic connected-worker witness, after enqueue and before wait.
    pub(crate) static TEST_TEST_RUN_REGISTRATION_FENCE_SENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    // Post-publication contention schedule; neither hook supplies durability.
    pub(crate) static TEST_TEST_RUN_REGISTRATION_PUBLISHED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_TEST_RUN_REGISTRATION_NEXT_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    // Schedule a scanner after durable identity readback, before the ACK CAS.
    pub(crate) static TEST_TEST_RUN_REGISTRATION_RECHECKED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn test_run_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Native provenance captured by the registration owner. A later observer
/// cannot adopt an old run into a replacement host or session. This is not
/// a destination binding, remote completion or verification qualification.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TestRunNativeOrigin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) causal_request: Option<TestRunCausalRequest>,
    pub(crate) host: FederationHostIdentity,
    pub(crate) native_session_id: String,
    pub(crate) native_creation_id: String,
    pub(crate) project_id: String,
    /// Logical project identity already validated by the existing Engram
    /// connection owner. Never send its host-private database path.
    pub(crate) project_scope: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunRegistration {
    pub(crate) run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_origin: Option<TestRunNativeOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) causal_binding: Option<TestRunCausalBinding>,
    /// Set only after durable readback of the original registration and execution
    /// while the launch still owns its turn. A pending pair cannot authorize replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) typed_launch_admitted: bool,
    /// A detached plain worker can outlive its launcher and session. Persist its
    /// canonical writer key until this registration's own terminal is retained.
    #[serde(default, skip_serializing_if = "PlainWriter::is_legacy")]
    pub(crate) pending_plain_writer: PlainWriter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_completion: Option<TestRunNativeCompletion>,
    // Latest failed native-retention prerequisite, never an identity or proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_completion_refusal: Option<TestRunNativeCompletionRefusal>,
    // Host-verified executable provenance, immutable with the request. Legacy
    // registrations do not acquire a pin from a later project configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_owner: Option<SourceOwnerMetadataWire>,
    #[serde(default)]
    pub(crate) project_id: Option<String>,
    pub(crate) run_directory: String,
    // Host-captured canonical native bytes, independent of wire path spelling.
    #[serde(default)]
    pub(crate) locator_identity: Option<String>,
    pub(crate) worktree: String,
    pub(crate) request_identity: String,
    pub(crate) initiating_session_id: String,
    pub(crate) owning_session_id: String,
    pub(crate) creator_pid: Option<u32>,
    pub(crate) registered_at: String,
    pub(crate) started_at: Option<String>,
    pub(crate) preset: TestRunPreset,
    pub(crate) detached: Option<bool>,
    pub(crate) stage_names: Vec<String>,
    // Captured before execution by the host, never trusted from request.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) declared: Option<EngramDeclaredBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) declared_native: Option<DeclaredRunReservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) declared_terminal: Option<DeclaredRunTerminal>,
    // Captured by the host, never accepted from the launcher's payload. For
    // an ordinary committed-input run: the claim of the one root the
    // launching session currently holds for this worktree, including a
    // retained name from its prior holder (src/test_run/named_root.rs),
    // never the session's current binding; for any other run: the session's
    // binding at registration, as before.
    pub(crate) work_binding: Option<EngramControlWorkBinding>,
    // The named root `work_binding` came from; none when unbound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) named_root: Option<TestRunNamedRoot>,
    #[serde(default)]
    pub(crate) authority_store: Option<EngramAuthorityStoreKey>,
    pub(crate) validated_unbound: bool,
    #[serde(default)]
    pub(crate) monitoring_interrupted_at: Option<String>,
    // What the host itself observed of the run's Engram verification record
    // (src/engram/verification_record/progress.rs): the receipt it received and
    // checked, its settlement once durable, or a refusal. Written only by the
    // host under the state lock; the state file beside the run is an
    // informational mirror and never stands in for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verification_record: Option<TestRunVerificationAck>,
    // An acknowledged exclusion for acceptance admission only. It follows
    // the original registration into compacted history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) retired_check_disposition: Option<AcceptanceRetiredCheckReceipt>,
    // The Settled record's notice was put in the owning session's pending
    // lines, which live in memory only, and no accepted prompt has carried
    // it yet; a load presents it again (src/engram/unadmitted/lifecycle/received_check_notice.rs).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) settlement_notice_undelivered: bool,
}

// These paths are canonical. A backslash is a filename character on POSIX.
// Keep the named-root and ordinary writer comparison conventions separate.
pub(crate) fn plain_writer_root(path: &FsPath) -> String {
    #[cfg(windows)]
    {
        crate::engram::check::engram_exact_path_key(path)
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

impl StateInner {
    pub(crate) fn other_plain_writer(
        &self,
        session: &str,
        root: &str,
    ) -> Option<&TestRunRegistration> {
        self.test_run_registrations
            .index()
            .plain_writers(root)
            .filter_map(|run| self.test_run_registrations.get(run))
            .find(|row| row.initiating_session_id != session)
    }
}

impl TestRunRegistration {
    pub(crate) fn source_owner_selection(&self) -> Option<(&str, u32)> {
        self.source_owner
            .as_ref()
            .map(SourceOwnerMetadataWire::selection)
    }

    pub(crate) fn permits_execution(&self, execution_id: &str) -> bool {
        self.causal_binding
            .as_ref()
            .is_none_or(|binding| binding.execution_id() == execution_id)
    }

    // A typed launch's first fence may see admission already persisted by an
    // identical attempt. The admission fence still requires the admitted bit.
    pub(crate) fn matches_typed_registration_snapshot(&self, expected: &Self) -> bool {
        if self.typed_launch_admitted && !expected.typed_launch_admitted {
            let mut admitted = expected.clone();
            admitted.typed_launch_admitted = true;
            self.matches_registration_snapshot(&admitted)
        } else {
            self.matches_registration_snapshot(expected)
        }
    }

    // A scan may append its original native terminal while an identity read
    // or registration ACK is off-lock. That append does not supersede the
    // acknowledged registration. Diagnostics may also change, but every identity
    // field and any completion already present must still match. Full equality remains required
    // for publishing a durable completion and retiring its compaction custody.
    // Whether a settlement notice is still undelivered is delivery
    // bookkeeping, never identity.
    pub(crate) fn matches_registration_snapshot(&self, expected: &Self) -> bool {
        if self.source_owner_selection() != expected.source_owner_selection() {
            return false;
        }
        let mut identity = self.clone();
        // Old wire metadata survives disk writes but is outside the registration fence.
        identity.source_owner.clone_from(&expected.source_owner);
        identity.settlement_notice_undelivered = expected.settlement_notice_undelivered;
        // Terminal retention can release a writer during original ACK readback.
        if identity
            .pending_plain_writer
            .compatible_with(&expected.pending_plain_writer)
        {
            identity
                .pending_plain_writer
                .clone_from(&expected.pending_plain_writer);
        }
        // This note does not change registration or verification identity.
        identity.retired_check_disposition = expected.retired_check_disposition.clone();
        if expected.native_completion.is_some() {
            return &identity == expected;
        }
        identity.native_completion = None;
        // Factual diagnostics may change during an off-lock ACK read. They
        // grant nothing and cannot invalidate the original registration ACK.
        identity.native_completion_refusal = expected.native_completion_refusal.clone();
        if expected.declared_terminal.is_none() {
            identity.declared_terminal = None;
        }
        &identity == expected
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunRegistrationView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request_message_id: Option<String>,
    #[serde(skip)]
    pub(crate) causal_binding: Option<TestRunCausalBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) history_compacted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_unavailable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compaction_reason: Option<String>,
    #[serde(default)]
    pub(crate) registration_state: Option<String>,
    #[serde(default)]
    pub(crate) tracking_durability: Option<String>,
    #[serde(default)]
    pub(crate) initiating_session_id: Option<String>,
    #[serde(default)]
    pub(crate) bound_work_ids: Vec<String>,
    #[serde(default)]
    pub(crate) creator_pid: Option<u32>,
    #[serde(default)]
    pub(crate) runner_pid: Option<u32>,
    #[serde(default)]
    pub(crate) monitoring_interrupted_at: Option<String>,
    // Null must be emitted: an absent/unknown correlation is never safe.
    #[serde(default)]
    pub(crate) restart_would_void_evidence: Option<bool>,
    #[serde(default)]
    pub(crate) restart_evidence_reason: String,
    #[serde(default)]
    pub(crate) observed_at: Option<String>,
    #[serde(default)]
    pub(crate) verification_record_ids: Vec<String>,
    #[serde(default)]
    pub(crate) source_fingerprints: Vec<String>,
    #[serde(default)]
    pub(crate) artifact_locations: Vec<String>,
    #[serde(default)]
    pub(crate) tracking_provenances: Vec<String>,
    // An exact artifact correlation replaces these provider-only identities
    // atomically in the client's projection; it never deletes durable evidence.
    #[serde(default)]
    pub(crate) superseded_run_ids: Vec<String>,
    // Merged observations whose own save failed. `tracking_durability` keeps
    // describing the registration, so without this list a card would show a
    // durable registration and hide that a merged observation was not saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) failed_observation_ids: Vec<String>,
    #[serde(default)]
    pub(crate) start_time_origin: Option<String>,
    #[serde(default)]
    pub(crate) planned_stage_names: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RegisterTestRunRequest {
    pub(crate) run_id: String,
    pub(crate) run_directory: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RegisterTestRunApiRequest {
    pub(crate) run_id: String,
    pub(crate) run_directory: String,
    #[serde(default, deserialize_with = "deserialize_test_request_message_id")]
    pub(crate) request_message_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_test_run_typed_launch_stamp")]
    pub(crate) typed_launch_stamp: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum TestRunCausalBinding {
    TypedWake {
        launch_stamp: Uuid,
        execution_id: String,
    },
    SelectedLaunch {
        execution_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_identity: Option<String>,
    },
}

fn deserialize_test_request_message_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    let value = String::deserialize(deserializer)?;
    if !mailbox_test_message_selector_valid(&value) {
        return Err(serde::de::Error::custom(
            "invalid_request: malformed requestMessageId",
        ));
    }
    Ok(Some(value))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RegisterTestRunResponse {
    pub(crate) contract: &'static str,
    pub(crate) version: u32,
    pub(crate) run_id: String,
    pub(crate) registered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) causal_binding: Option<TestRunCausalBinding>,
}

#[derive(Clone, Copy)]
enum RegistrationWrite {
    Dispatched(PersistDispatch),
    ExistingAdmission,
    RetainedPair,
}

fn deserialize_test_run_typed_launch_stamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Uuid>, D::Error> {
    parse_test_run_typed_launch_stamp(&String::deserialize(deserializer)?)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("invalid_request: malformed typedLaunchStamp"))
}

fn parse_test_run_typed_launch_stamp(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value).ok().filter(|id| {
        id.get_version() == Some(uuid::Version::Random)
            && id.get_variant() == uuid::Variant::RFC4122
            && id.to_string() == value
    })
}

pub(crate) fn test_run_typed_launch_stamp(request: &Value) -> Result<Option<Uuid>, ApiError> {
    request
        .get("typedLaunchStamp")
        .map(|value| {
            value
                .as_str()
                .and_then(parse_test_run_typed_launch_stamp)
                .ok_or_else(|| ApiError::bad_request("invalid_request: malformed typedLaunchStamp"))
        })
        .transpose()
}

// Diagnostics never decide durability or admission. Keep the existing error
// status and JSON envelope, with bounded, single-line phase information.
// Per operation: at most 16 completed phases and 8 lock observations; response
// detail is capped at 2048 bytes. These are transient observations, not the
// parent's retained diagnostic history or a durability/settlement authority.
pub(crate) fn test_run_diagnostic_id(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(*ch, '-' | '_'))
        .take(128)
        .collect()
}

// Claim/durability allowance, not a source-capture budget.
pub(crate) const TEST_RUN_REGISTRATION_DURABILITY_BUDGET: Duration = ENGRAM_MIN_CALL_TIMEOUT;

/// The shared claim-read and durability deadline. On real time it is measured
/// from `requested`, before either authority lock; a scripted fixture clock measures from its own
/// current reading, which only the fixture advances.
pub(crate) fn test_run_registration_deadline(
    clock: &EngramBudgetClock,
    requested: std::time::Instant,
) -> std::time::Instant {
    if matches!(clock, EngramBudgetClock::Real) {
        requested + TEST_RUN_REGISTRATION_DURABILITY_BUDGET
    } else {
        clock.now() + TEST_RUN_REGISTRATION_DURABILITY_BUDGET
    }
}

pub(crate) fn test_run_registration_remaining(
    clock: &EngramBudgetClock,
    deadline: std::time::Instant,
    diagnostics: &mut TestRunRegistrationDiagnostics,
) -> Result<Duration, ApiError> {
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        diagnostics.category = Some("deadline");
        Err(ApiError::from_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "test run registration budget expired before publication",
        ))
    } else {
        Ok(remaining)
    }
}

fn pending_test_run_registration(expected: &TestRunRegistration) -> ApiError {
    ApiError::enqueued_durability_deadline(
        "test run registration persistence is not yet acknowledged",
        json!({
            "runId": expected.run_id,
            "requestDigest": expected.request_identity,
            "ownerSessionId": expected.owning_session_id,
        }),
    )
    .at_durability_boundary(DurabilityPendingOperation::TestRunRegistration)
}

enum RegistrationWriterProgress {
    Label(&'static str),
    Fence(PersistFenceProgress, std::time::Instant),
}

pub(crate) struct TestRunRegistrationDiagnostics {
    pub(crate) started: std::time::Instant,
    pub(crate) phase_started: std::time::Instant,
    pub(crate) phase: &'static str,
    pub(crate) category: Option<&'static str>,
    pub(crate) cause: Option<String>,
    pub(crate) fence_error: Option<String>,
    writer_progress: RegistrationWriterProgress,
    pub(crate) attempt_id: String,
    pub(crate) operation_id: String,
    attempt_ordinal: String,
    pub(crate) server_instance: String,
    pub(crate) method: &'static str,
    pub(crate) enabled: bool,
    pub(crate) request_digest: Option<String>,
    pub(crate) lock_timings: Arc<Mutex<TestRunRegistrationLockTimings>>,
    pub(crate) lock_observation_loss: Arc<std::sync::atomic::AtomicU64>,
    spans: Vec<(&'static str, Duration, Duration)>,
    pub(crate) fence_deadline: Option<std::time::Instant>,
    // The clock the fence deadline is measured on.
    fence_clock: EngramBudgetClock,
    durability_confirmed: bool,
    pub(crate) published: bool,
    pub(crate) failure_phase: Option<(&'static str, Duration)>,
    pub(crate) trace: Option<TestRunPhaseTrace>,
}

impl TestRunRegistrationDiagnostics {
    pub(crate) fn new(server_instance: &str) -> Self {
        let started = std::time::Instant::now();
        Self {
            started,
            phase_started: started,
            phase: "validate_request",
            category: None,
            cause: None,
            fence_error: None,
            writer_progress: RegistrationWriterProgress::Label("not_waiting"),
            attempt_id: Uuid::new_v4().to_string(),
            operation_id: "unavailable".to_owned(),
            attempt_ordinal: "unavailable".to_owned(),
            server_instance: test_run_truncate(server_instance, 64),
            method: "POST",
            enabled: true,
            request_digest: None,
            lock_timings: Arc::new(Mutex::new(TestRunRegistrationLockTimings::default())),
            lock_observation_loss: Arc::new(0.into()),
            spans: Vec::with_capacity(16),
            fence_deadline: None,
            fence_clock: EngramBudgetClock::Real,
            durability_confirmed: false,
            published: false,
            failure_phase: None,
            trace: None,
        }
    }

    pub(crate) fn enter(&mut self, phase: &'static str) {
        if let Some(trace) = &self.trace {
            trace.mark(phase);
        }
        if self.spans.len() < 16 {
            self.spans.push((
                self.phase,
                self.phase_started.duration_since(self.started),
                self.phase_started.elapsed(),
            ));
        }
        self.phase = phase;
        self.phase_started = std::time::Instant::now();
    }

    pub(crate) fn correlate(&mut self, headers: &axum::http::HeaderMap) {
        self.operation_id = headers
            .get("x-termal-registration-operation")
            .and_then(|value| value.to_str().ok())
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 64
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            })
            .unwrap_or("unavailable")
            .to_owned();
        self.attempt_ordinal = headers
            .get("x-termal-registration-attempt")
            .and_then(|value| value.to_str().ok())
            .filter(|value| matches!(*value, "1" | "2"))
            .unwrap_or("unavailable")
            .to_owned();
    }

    #[track_caller]
    pub(crate) fn lock<'a>(
        &self,
        state: &'a StateMutex<StateInner>,
    ) -> TestRunRegistrationGuard<'a> {
        #[cfg(test)]
        {
            let step = TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|slot| slot.borrow_mut().take());
            if let Some(step) = step {
                step();
            }
        }
        TestRunRegistrationGuard {
            guard: state.lock().expect("state mutex poisoned"),
            timings: Arc::clone(&self.lock_timings),
            loss: Arc::clone(&self.lock_observation_loss),
            phase: self.phase,
        }
    }

    pub(crate) fn fields(&self, run_id: &str, category: &str, status: u16) -> String {
        // A durable ACK can be followed by a failed request recheck. Only
        // format tick identities for the final error, never for a 201.
        let description;
        let writer_progress = match &self.writer_progress {
            RegistrationWriterProgress::Label(label) => *label,
            RegistrationWriterProgress::Fence(progress, observed_at) => {
                description = progress.describe_at(*observed_at, status >= 400);
                description.as_str()
            }
        };
        let lock_timings = match self.lock_timings.try_lock() {
            Ok(timings) => timings,
            Err(_) => {
                return "stateInnerTimings=UNKNOWN; diagnostic metadata unavailable".to_owned();
            }
        };
        let waited = lock_timings.waited;
        let held = lock_timings.held;
        let locks = lock_timings
            .observations
            .iter()
            .flatten()
            .map(|(phase, wait, hold)| format!("{phase}:{}/{}", wait.as_millis(), hold.as_millis()))
            .collect::<Vec<_>>()
            .join(",");
        let (phase, phase_elapsed) = self
            .failure_phase
            .unwrap_or((self.phase, self.phase_started.elapsed()));
        let mut spans = self
            .spans
            .iter()
            .map(|(phase, start, elapsed)| {
                format!(
                    "{phase}:{}-{}",
                    start.as_millis(),
                    (*start + *elapsed).as_millis()
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        spans.push_str(&format!(
            ",{}:{}-{}",
            self.phase,
            self.phase_started.duration_since(self.started).as_millis(),
            self.started.elapsed().as_millis()
        ));
        let fields = format!(
            "phase={phase}; category={category}; elapsedMs={}; phaseElapsedMs={}; stateInnerWaitMs={}; stateInnerHoldMs={}; writerProgress={}; fenceError={}; attemptId={}; runId={}; operationId={}; attempt={}; serverInstance={}; method={}; httpStatus={status}; requestDigest={}; fenceBudgetMs={}; fenceRemainingMs={}; durabilityConfirmed={}; published={}; locks={}; spans={}",
            self.started.elapsed().as_millis(),
            phase_elapsed.as_millis(),
            waited.as_millis(),
            held.as_millis(),
            writer_progress,
            test_run_truncate(self.fence_error.as_deref().unwrap_or("none"), 256)
                .replace(['\r', '\n'], " "),
            self.attempt_id,
            test_run_diagnostic_id(run_id),
            self.operation_id,
            self.attempt_ordinal,
            self.server_instance,
            self.method,
            self.request_digest.as_deref().unwrap_or("unavailable"),
            if self.method == "POST" {
                TEST_RUN_REGISTRATION_DURABILITY_BUDGET
                    .as_millis()
                    .to_string()
            } else {
                "not_applicable".to_owned()
            },
            self.fence_deadline
                .map(|deadline| deadline
                    .saturating_duration_since(self.fence_clock.now())
                    .as_millis()
                    .to_string())
                .unwrap_or_else(|| "not_started".to_owned()),
            self.durability_confirmed,
            self.published,
            test_run_truncate(&locks, 384),
            test_run_truncate(&spans, 640),
        );
        test_run_truncate(&fields, 1600)
    }

    pub(crate) fn report(&self, run_id: &str, error: &mut ApiError) {
        let registration_pending = error.durability_deadline.as_ref().is_some_and(|deadline| {
            matches!(
                deadline.operation,
                Some(DurabilityPendingOperation::TestRunRegistration)
            )
        });
        if self.method == "POST"
            && error.status == StatusCode::SERVICE_UNAVAILABLE
            && (registration_pending || self.category == Some("deadline"))
        {
            let mut block = self.state_lock_block();
            if let Some(trace) = &self.trace
                && !trace.retain_state_lock(&block)
            {
                block.partial = true;
                block.loss_count = block.loss_count.saturating_add(1);
                block.bound();
            }
            // A pre-insertion refusal remains definite, not pending. Keep its
            // holder evidence in the existing exact diagnostic trace anyway.
            if registration_pending && let Some(deadline) = error.durability_deadline.as_mut() {
                deadline.state_lock = Some(block);
            }
        }
        let category = self.category.unwrap_or(if error.status.is_client_error() {
            "request_refused"
        } else {
            "handler_failure"
        });
        let message = format!(
            "{}; {}",
            test_run_truncate(&error.message, 384),
            self.fields(run_id, category, error.status.as_u16())
        );
        error.message = test_run_truncate(&message, 2048)
            .replace('\r', " ")
            .replace('\n', " ");
        eprintln!(
            "[termal] test run {} failed run={}: {}; cause={}",
            self.method,
            test_run_diagnostic_id(run_id),
            error.message,
            test_run_truncate(self.cause.as_deref().unwrap_or("none"), 2048)
                .replace('\r', " ")
                .replace('\n', " "),
        );
    }

    pub(crate) fn state_lock_block(&self) -> StateLockBlock {
        let loss = self
            .lock_observation_loss
            .load(std::sync::atomic::Ordering::Relaxed);
        let copied = self.lock_timings.try_lock().ok().and_then(|timings| {
            timings
                .observer
                .as_ref()
                .map(|observer| (Arc::clone(observer), timings.wait_spans))
        });
        if let Some((observer, waits)) = copied {
            StateLockBlock::collect(&observer, &waits, loss)
        } else {
            let mut block = StateLockBlock::empty(&self.server_instance);
            block.partial = true;
            block.unavailable = true;
            block.loss_count = loss.saturating_add(1);
            block
        }
    }
}

// Reuse the existing StateMutex acquisition measurements. Only accumulate
// durations while held; formatting and reporting happen after guard release.
#[derive(Default)]
pub(crate) struct TestRunRegistrationLockTimings {
    pub(crate) waited: Duration,
    pub(crate) held: Duration,
    pub(crate) observations: [Option<(&'static str, Duration, Duration)>; 8],
    pub(crate) observer: Option<Arc<StateLockObserver>>,
    wait_spans: [Option<StateLockSpan>; 8],
    span_count: usize,
}

pub(crate) struct TestRunRegistrationGuard<'a> {
    pub(crate) guard: StateMutexGuard<'a, StateInner>,
    pub(crate) timings: Arc<Mutex<TestRunRegistrationLockTimings>>,
    pub(crate) loss: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) phase: &'static str,
}

impl std::ops::Deref for TestRunRegistrationGuard<'_> {
    type Target = StateInner;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl std::ops::DerefMut for TestRunRegistrationGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for TestRunRegistrationGuard<'_> {
    fn drop(&mut self) {
        let Ok(mut timings) = self.timings.try_lock() else {
            self.loss.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        };
        let waited = self.guard.waited;
        let held = self.guard.acquired_at.elapsed();
        timings.waited += waited;
        timings.held += held;
        timings.observer = Some(Arc::clone(&self.guard.lock_observer));
        let count = timings.span_count;
        if count < timings.wait_spans.len() {
            timings.wait_spans[count] = Some(self.guard.lock_span);
            timings.observations[count] = Some((self.phase, waited, held));
            timings.span_count += 1;
        } else {
            self.loss.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

pub(crate) fn test_run_registration_identity(request: &Value) -> Result<String, ApiError> {
    let fields = [
        "runId",
        "root",
        "stages",
        "notifyTo",
        "full",
        "scope",
        "detached",
        "creatorPid",
        "owner",
        "started",
        "requiredBinaryEnv",
        "prerequisiteFiles",
        "needsCargo",
        "liveEngram",
    ];
    let mut immutable: BTreeMap<_, _> = fields
        .into_iter()
        .map(|name| (name, request.get(name).cloned().unwrap_or(Value::Null)))
        .collect();
    // The input kind decides where a registration's binding comes from
    // (src/test_run/named_root.rs), so it is immutable too. It is hashed as
    // its own key only when the request names one: a request without it
    // hashes to exactly the bytes it always did, and no such object holds
    // an `input` key, so the two cannot collide.
    if let Some(input) = request.get("input") {
        immutable.insert("input", input.clone());
    }
    if let Some(command) = request.get("observedCommand") {
        immutable.insert("observedCommand", command.clone());
    }
    if let Some(execution) = request.get("nativeExecution") {
        immutable.insert("nativeExecution", execution.clone());
    }
    if let Some(pin) = request.get("sourceOwner") {
        immutable.insert("sourceOwner", pin.clone());
    }
    if let Some(source_id) = request.get("nativeSourceId") {
        immutable.insert("nativeSourceId", source_id.clone());
    }
    if let Some(selector) = test_run_request_message_id(request)? {
        immutable.insert("requestMessageId", Value::String(selector.to_owned()));
    }
    if let Some(stamp) = test_run_typed_launch_stamp(request)? {
        immutable.insert("typedLaunchStamp", Value::String(stamp.to_string()));
    }
    let bytes = serde_json::to_vec(&immutable)
        .map_err(|_| ApiError::bad_request("invalid test run registration request"))?;
    Ok(sha256_hex(&bytes))
}

impl AppState {
    #[cfg(test)]
    pub(crate) fn register_test_run(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        self.register_test_run_with_diagnostics(
            session_id,
            request,
            TestRunRegistrationDiagnostics::new(&self.server_instance_id),
        )
    }

    #[cfg(test)]
    fn register_test_run_with_diagnostics(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        diagnostics: TestRunRegistrationDiagnostics,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        self.register_test_run_reserved(session_id, request, diagnostics, None)
    }

    pub(crate) fn register_test_run_reserved(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        diagnostics: TestRunRegistrationDiagnostics,
        native: Option<&DeclaredRunReservation>,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        self.register_test_run_reserved_with_causal(
            session_id,
            request,
            diagnostics,
            native,
            TestRunCausalAdmission::Direct,
        )
    }

    #[cfg(test)]
    pub(crate) fn register_test_run_with_prepared_custody(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        causal_admission: TestRunCausalAdmission,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        self.register_test_run_reserved_with_causal(
            session_id,
            request,
            TestRunRegistrationDiagnostics::new(&self.server_instance_id),
            None,
            causal_admission,
        )
    }

    fn register_test_run_reserved_with_causal(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        mut diagnostics: TestRunRegistrationDiagnostics,
        native: Option<&DeclaredRunReservation>,
        causal_admission: TestRunCausalAdmission,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        let run_id = request.run_id.clone();
        if diagnostics.trace.is_none() {
            diagnostics.trace = Some(self.test_run_phase_traces.begin(
                "registration",
                Some(&run_id),
                &diagnostics.operation_id,
                diagnostics.started,
            ));
        }
        diagnostics.enter("validate_request");
        let mut result = self.register_test_run_inner(
            session_id,
            request,
            &mut diagnostics,
            native,
            causal_admission,
        );
        if result.is_err() {
            diagnostics.failure_phase =
                Some((diagnostics.phase, diagnostics.phase_started.elapsed()));
            diagnostics.enter("failure_publication");
            let mut inner = diagnostics.lock(&self.inner);
            if !inner.test_runs.registered.contains(&run_id)
                && inner
                    .test_run_registrations
                    .get(&run_id)
                    .is_some_and(|row| row.initiating_session_id == session_id)
            {
                inner.test_runs.registration_failures.insert(run_id.clone());
                if self.commit_delta_locked(&mut inner).is_ok() {
                    self.publish_state_locked(&inner);
                }
            }
        }
        if let Err(error) = &mut result {
            if let Some(trace) = &diagnostics.trace {
                trace.mark("failed");
            }
            diagnostics.report(&run_id, error);
        } else {
            diagnostics.enter("response_ready");
            eprintln!(
                "[termal] test run registration confirmed: {}",
                diagnostics.fields(&run_id, "confirmed", 201)
            );
        }
        result
    }

    fn register_test_run_inner(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        diagnostics: &mut TestRunRegistrationDiagnostics,
        native: Option<&DeclaredRunReservation>,
        causal_admission: TestRunCausalAdmission,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        #[cfg(test)]
        let verify = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .test_native_source_owner_metadata
            .clone();
        #[cfg(test)]
        if let Some(verify) = verify {
            return self.register_test_run_inner_with_source_owner_reserved(
                session_id,
                request,
                diagnostics,
                native,
                causal_admission,
                |state, session, deadline| verify(state, session, deadline.probe_deadline),
            );
        }
        self.register_test_run_inner_with_source_owner_reserved(
            session_id,
            request,
            diagnostics,
            native,
            causal_admission,
            |state, session, deadline| {
                state.source_owner_metadata_snapshot_with(
                    session,
                    deadline,
                    engram_source_owner_run,
                )
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn register_test_run_inner_with_source_owner(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        diagnostics: &mut TestRunRegistrationDiagnostics,
        verify_source_owner: impl FnOnce(
            &AppState,
            &str,
            std::time::Instant,
        ) -> Result<
            (EngramSourceOwnerPin, EngramSourceOwnerAuthority),
            ApiError,
        >,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        self.register_test_run_inner_with_source_owner_reserved(
            session_id,
            request,
            diagnostics,
            None,
            TestRunCausalAdmission::Direct,
            |state, session, plan| verify_source_owner(state, session, plan.probe_deadline),
        )
    }

    fn register_test_run_inner_with_source_owner_reserved(
        &self,
        session_id: &str,
        request: RegisterTestRunRequest,
        diagnostics: &mut TestRunRegistrationDiagnostics,
        native: Option<&DeclaredRunReservation>,
        causal_admission: TestRunCausalAdmission,
        verify_source_owner: impl FnOnce(
            &AppState,
            &str,
            EngramSourcePhasePlan,
        ) -> Result<
            (EngramSourceOwnerPin, EngramSourceOwnerAuthority),
            ApiError,
        >,
    ) -> Result<RegisterTestRunResponse, ApiError> {
        if !request.run_id.starts_with("test-")
            || request.run_id.len() > 128
            || !request
                .run_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || request.run_directory.len() > 4096
        {
            return Err(ApiError::bad_request(
                "invalid test run registration locator",
            ));
        }
        diagnostics.enter("resolve_project");
        let project_root = {
            let inner = diagnostics.lock(&self.inner);
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("test run initiating session is unavailable"))?;
            let project = inner.sessions[index]
                .session
                .project_id
                .as_deref()
                .and_then(|id| inner.projects.iter().find(|project| project.id == id))
                .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
                .ok_or_else(|| ApiError::conflict("test run requires a local project"))?;
            project.root_path.clone()
        };
        // Canonicalization and artifact reads stay outside StateInner.
        diagnostics.enter("canonicalize_directory");
        let run_directory = fs::canonicalize(&request.run_directory)
            .map_err(|_| ApiError::bad_request("test run directory is unavailable"))?;
        diagnostics.enter("validate_target_directory");
        let common = test_runs_git_common_dir(FsPath::new(&project_root)).ok_or_else(|| {
            ApiError::bad_request("test run project Git directory is unavailable")
        })?;
        let allowed = test_run_registration_target(&common, &run_directory);
        if !allowed
            || run_directory.file_name().and_then(|name| name.to_str())
                != Some(request.run_id.as_str())
        {
            return Err(ApiError::bad_request(
                "test run directory is outside this project's run directories",
            ));
        }
        diagnostics.enter("parse_request");
        let TestRunJson::Parsed(value, _, _) =
            test_run_read_json(&run_directory.join("request.json"))
        else {
            return Err(ApiError::bad_request(
                "test run request is unavailable, malformed or oversized",
            ));
        };
        if value["runId"].as_str() != Some(request.run_id.as_str())
            || value["owner"].as_str() != Some(session_id)
        {
            return Err(ApiError::conflict(
                "test run identity or initiating session does not match",
            ));
        }
        diagnostics.enter("index_request");
        let disk = TestRunDisk::read(&run_directory, None)
            .ok_or_else(|| ApiError::bad_request("test run request cannot be indexed"))?;
        if disk.locator_identity.is_none() {
            return Err(ApiError::bad_request(
                "test run native locator identity is unavailable",
            ));
        }
        let request_identity = test_run_registration_identity(&value)?;
        let replay_codex_process = causal_admission.codex_process().cloned();
        let provided_codex_process = replay_codex_process
            .as_ref()
            .map(|(thread, call)| selected_codex_process_identity(thread, call));
        let causal_capture = self.resolve_test_run_causal_admission(
            session_id,
            &request.run_id,
            &value,
            &request_identity,
            causal_admission,
        )?;
        let typed_launch = causal_capture
            .as_ref()
            .and_then(|capture| capture.typed_launch.as_ref());
        let typed_stamp = test_run_typed_launch_stamp(&value)?;
        let retained_causal_binding = typed_launch.is_none()
            && (typed_stamp.is_some() || {
                let inner = diagnostics.lock(&self.inner);
                test_run_retained_registration(&inner, &request.run_id)
                    .is_some_and(|row| row.causal_binding.is_some())
            });
        let typed_replay = if retained_causal_binding {
            let expected = {
                let inner = diagnostics.lock(&self.inner);
                test_run_retained_registration(&inner, &request.run_id)
                    .filter(|row| {
                        row.initiating_session_id == session_id
                            && row.request_identity == request_identity
                            && row.locator_identity == disk.locator_identity
                            && row.run_directory == test_run_display_path(&run_directory)
                            && row.causal_binding.is_some()
                    })
                    .cloned()
                    .ok_or_else(|| {
                        ApiError::conflict("original typed registration changed; no tests started")
                    })?
            };
            validate_retained_causal_binding_for_request(
                &expected,
                typed_stamp,
                provided_codex_process.as_deref(),
            )?;
            self.confirm_retained_causal_replay(
                session_id,
                &expected,
                typed_stamp,
                replay_codex_process.as_ref(),
                diagnostics,
            )?;
            Some(expected)
        } else {
            None
        };
        if let Some(launch) = typed_launch {
            launch.validate_request(&value, &run_directory, &disk)?;
        }
        if value.get("nativeExecution").is_some() && native.is_none() {
            return Err(ApiError::conflict(
                "native execution requires its host reservation",
            ));
        }
        if let Some(start) = native {
            let inner = diagnostics.lock(&self.inner);
            if start.host_instance != self.server_instance_id
                || start.session_id != session_id
                || start.run_id != request.run_id
                || start.request_identity != request_identity
                || value.get("nativeExecution").and_then(Value::as_str)
                    != Some(start.execution_id.as_str())
                || inner
                    .test_run_observations
                    .get(&start.execution_id)
                    .is_none_or(|row| row.declared_native.as_ref() != Some(start))
            {
                return Err(ApiError::conflict(
                    "native start reservation changed or is unavailable",
                ));
            }
        }
        diagnostics.request_digest = Some(request_identity.clone());
        if disk.request_identity.as_ref() != Some(&request_identity) {
            return Err(ApiError::conflict(
                "test run request changed during registration",
            ));
        }
        let request_common = test_runs_git_common_dir(FsPath::new(&disk.worktree))
            .and_then(|directory| fs::canonicalize(directory).ok());
        if request_common != fs::canonicalize(&common).ok() {
            return Err(ApiError::bad_request(
                "test run worktree is outside the configured project",
            ));
        }
        // Committed launcher runs and original host-owned native runs bind
        // through their named root. Every other run keeps the session's
        // binding as before. The root is read off the lock.
        let committed_input = native.is_some() || test_run_request_is_committed_input(&value);
        // Only the original host-owned native reservation supplies a declared
        // binding. A generic launcher request cannot opt into this route.
        let prior = {
            let inner = diagnostics.lock(&self.inner);
            inner
                .test_run_registrations
                .get(&request.run_id)
                .filter(|row| row.request_identity == request_identity)
                .cloned()
        };
        let declared = match prior {
            Some(prior) => prior.declared,
            None => native.map(|start| start.declaration.clone()),
        };
        // The launcher omits "input" for plain. Resolve aliases off the state lock.
        let pending_plain_writer = if !committed_input && disk.plain_worker {
            let root = fs::canonicalize(&disk.worktree)
                .map_err(|_| ApiError::conflict("detached worker worktree is unavailable"))?;
            PlainWriter::Active(plain_writer_root(&root))
        } else {
            PlainWriter::Inactive
        };
        let (worktree_keys, writer_root) = committed_input
            .then(|| resolved_worktree_keys(FsPath::new(&disk.worktree)))
            .flatten()
            .map(|(keys, canonical)| (Some(keys), Some(plain_writer_root(&canonical))))
            .unwrap_or_default();
        let requested = std::time::Instant::now();
        let clock = self.engram_budget_clock();
        let source_owner = test_run_request_source_owner(&value)?;
        let source_budget = source_owner
            .as_ref()
            .map_or(Duration::ZERO, |_| ENGRAM_SOURCE_METADATA_BUDGET);
        let deadline = test_run_registration_deadline(&clock, requested) + source_budget;
        diagnostics.fence_deadline = Some(deadline);
        diagnostics.fence_clock = clock.clone();
        let source_owner_authority = if let Some(expected) = &source_owner {
            diagnostics.enter("verify_source_owner");
            // Source gets the shared capture budget. Claim/durability retain
            // their own allowance within the derived outer deadline.
            let (actual, authority) = verify_source_owner(
                self,
                session_id,
                EngramSourcePhasePlan::at(requested + ENGRAM_SOURCE_COMMAND_BUDGET, requested),
            )
            .map_err(engram_source_owner_registration_refusal)?;
            if &actual != expected {
                return Err(ApiError::conflict(
                    "test run source owner pin does not match the configured executable",
                ));
            }
            Some(authority)
        } else {
            None
        };
        let deadline = deadline.min(test_run_registration_deadline(
            &clock,
            std::time::Instant::now(),
        ));
        diagnostics.fence_deadline = Some(deadline);
        let current_named_binding = if committed_input {
            diagnostics.enter("read_current_claim");
            Some(if native.is_some() {
                self.read_test_run_current_named_binding(
                    session_id,
                    &request.run_id,
                    worktree_keys.as_ref(),
                    &clock,
                    deadline,
                    diagnostics,
                )?
            } else {
                self.read_test_run_current_launcher_named_binding(
                    session_id,
                    &request.run_id,
                    worktree_keys.as_ref(),
                    &clock,
                    deadline,
                    diagnostics,
                )?
            })
        } else {
            None
        };
        if let Some(trace) = &diagnostics.trace {
            trace.mark("validated");
        }
        diagnostics.enter("capture_registration");
        let (mut expected, dispatch, raced_causal_replay) = {
            let mut inner = diagnostics.lock(&self.inner);
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::conflict("test run initiating session changed"))?;
            let project = inner.sessions[index]
                .session
                .project_id
                .as_deref()
                .and_then(|id| inner.projects.iter().find(|project| project.id == id))
                .filter(|project| {
                    project.remote_id == LOCAL_REMOTE_ID && project.root_path == project_root
                })
                .ok_or_else(|| {
                    ApiError::conflict("test run project changed during registration")
                })?;
            let authority_store = project
                .engram
                .as_ref()
                .and_then(|settings| settings.authority_store_key.clone());
            if let Some(capture) = &causal_capture {
                capture.validate_locked(&inner, session_id, &request.run_id)?;
            }
            if let Some(expected) = &source_owner_authority {
                let current = engram_source_owner_authority_locked(&inner, session_id)
                    .map_err(engram_source_owner_registration_refusal)?;
                if &current != expected {
                    return Err(ApiError::conflict(
                        "test run source owner configuration changed before publication",
                    ));
                }
            }
            let (work_binding, named_root) = if committed_input {
                current_named_binding
                    .as_ref()
                    .expect("committed input claim read")
                    .resolve_locked(
                        &inner,
                        session_id,
                        authority_store.as_ref(),
                        worktree_keys.as_ref(),
                    )?
            } else {
                (inner.sessions[index].engram.work_binding.clone(), None)
            };
            if let Some(start) = native {
                if !start.accepts_registration_binding(work_binding.as_ref())
                    || named_root.as_ref() != Some(&start.named)
                    || authority_store.as_ref() != Some(&start.store)
                    || inner
                        .test_run_observations
                        .get(&start.execution_id)
                        .is_none_or(|row| row.declared_native.as_ref() != Some(start))
                {
                    return Err(ApiError::conflict(
                        "native source authority changed after its original start",
                    ));
                }
            }
            let registration = TestRunRegistration {
                run_id: request.run_id.clone(),
                causal_binding: typed_launch.map(|launch| launch.binding().clone()),
                typed_launch_admitted: false,
                pending_plain_writer,
                native_completion: None,
                native_completion_refusal: None,
                source_owner: source_owner.map(Into::into),
                native_origin: inner
                    .federation
                    .local
                    .as_ref()
                    .filter(|host| host.validate().is_ok())
                    .filter(|_| {
                        mailbox_relay_uuid(&inner.sessions[index].federation_native_creation_id)
                    })
                    .map(|host| TestRunNativeOrigin {
                        causal_request: causal_capture
                            .as_ref()
                            .map(|capture| capture.causal.clone()),
                        host: host.clone(),
                        native_session_id: session_id.to_owned(),
                        native_creation_id: inner.sessions[index]
                            .federation_native_creation_id
                            .clone(),
                        project_id: project.id.clone(),
                        project_scope: authority_store
                            .as_ref()
                            .map(|store| store.project_id.clone()),
                    }),
                project_id: Some(project.id.clone()),
                run_directory: test_run_display_path(&run_directory),
                locator_identity: disk.locator_identity.clone(),
                worktree: disk.worktree.clone(),
                request_identity,
                initiating_session_id: session_id.to_owned(),
                owning_session_id: session_id.to_owned(),
                creator_pid: disk.creator_pid,
                registered_at: native
                    .map_or_else(test_run_timestamp, |start| start.registered_at.clone()),
                started_at: disk.started_at.clone(),
                preset: disk.preset,
                detached: disk.detached,
                stage_names: value
                    .get("stages")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .take(TEST_RUN_STAGES_MAX)
                    .filter_map(|stage| stage.get("name").and_then(Value::as_str))
                    .filter(|name| test_run_valid_stage_name(name))
                    .map(str::to_owned)
                    .collect(),
                declared,
                declared_native: native.cloned(),
                declared_terminal: None,
                work_binding,
                named_root,
                authority_store,
                validated_unbound: project.engram.is_none(),
                monitoring_interrupted_at: None,
                verification_record: None,
                retired_check_disposition: None,
                settlement_notice_undelivered: false,
            };
            if let Some(compacted) = inner.test_run_compacted.get(&request.run_id) {
                if compacted
                    .request_identity
                    .as_ref()
                    .is_some_and(|identity| identity != &registration.request_identity)
                {
                    return Err(ApiError::conflict(
                        "retained run has different immutable request content",
                    ));
                }
                if compacted.compacted {
                    let earlier = compacted.registration.as_ref().ok_or_else(|| {
                        ApiError::conflict("retained run identity has no registration to replay")
                    })?;
                    if earlier.request_identity != registration.request_identity
                        || earlier.locator_identity != registration.locator_identity
                        || earlier.run_directory != registration.run_directory
                        || earlier.initiating_session_id != session_id
                        || typed_replay
                            .as_ref()
                            .is_some_and(|replay| !earlier.matches_registration_snapshot(replay))
                    {
                        return Err(ApiError::conflict(
                            "retained run identity was registered with different immutable content",
                        ));
                    }
                    if typed_launch.is_some() {
                        if earlier.causal_binding != registration.causal_binding {
                            return Err(ApiError::conflict(
                                "retained run identity was registered with different immutable content",
                            ));
                        }
                    } else {
                        validate_retained_causal_binding_for_request(
                            earlier,
                            typed_stamp,
                            provided_codex_process.as_deref(),
                        )?;
                    }
                    if test_run_compact_is_installed(&inner, compacted) {
                        if earlier.causal_binding.is_some()
                            && (!earlier.typed_launch_admitted
                                || !compacted.observations.iter().any(|observation| {
                                    typed_registration_matches_observation(earlier, observation)
                                }))
                        {
                            return Err(ApiError::conflict(
                                "retained typed registration lacks its original launch; no tests started",
                            ));
                        }
                        diagnostics.durability_confirmed = true;
                        if let Some(trace) = &diagnostics.trace {
                            trace.mark("durable");
                        }
                        diagnostics.published = true;
                        return Ok(RegisterTestRunResponse {
                            contract: "termal-durable-test-run-registration",
                            version: 1,
                            run_id: request.run_id,
                            registered: true,
                            causal_binding: earlier
                                .causal_binding
                                .as_ref()
                                .map(TestRunCausalBinding::public_wire),
                        });
                    }
                }
            }
            let mut raced_causal_replay = false;
            let expected = if let Some(earlier) = inner.test_run_registrations.get(&request.run_id)
            {
                if earlier.request_identity != registration.request_identity
                    || earlier.locator_identity != registration.locator_identity
                    || earlier.run_directory != registration.run_directory
                    || earlier.initiating_session_id != session_id
                {
                    return Err(ApiError::conflict(
                        "test run identity was already registered with different content",
                    ));
                }
                if typed_launch.is_some() {
                    if earlier.causal_binding != registration.causal_binding {
                        return Err(ApiError::conflict(
                            "test run identity was already registered with different content",
                        ));
                    }
                } else {
                    validate_retained_causal_binding_for_request(
                        earlier,
                        typed_stamp,
                        provided_codex_process.as_deref(),
                    )?;
                    if earlier.causal_binding.is_some() && typed_replay.is_none() {
                        raced_causal_replay = true;
                    }
                }
                earlier.clone()
            } else {
                // Only the new off-lock claim-read path can outlive its
                // caller before insertion. Preserve staged/unbound admission
                // and its existing queued-persistence pending contract.
                if matches!(
                    current_named_binding,
                    Some(TestRunCurrentNamedBinding::Fresh {
                        target: Some(_),
                        ..
                    })
                ) {
                    test_run_registration_remaining(&clock, deadline, diagnostics)?;
                }
                // A replay keeps its original ACK. Only new bound launches can be
                // refused, before typed start effects or publication of the row.
                if engram_verification_record_registration_bound(&registration)
                    && let Some(root) = &writer_root
                {
                    if inner.other_plain_writer(session_id, root).is_some()
                        || inner.launch_overlapped_plain_worker(
                            index,
                            &registration,
                            root,
                            &disk,
                            &value,
                        )?
                    {
                        return Err(ApiError::conflict(
                            "this check overlaps another session's detached plain worker in this worktree. Start a new check after its terminal result and command cleanup are confirmed or use a disjoint worktree",
                        ));
                    }
                }
                if let Some(launch) = typed_launch {
                    let observation = launch.observation(&inner, &registration)?;
                    inner
                        .test_run_observations
                        .insert(observation.execution_id.clone(), observation);
                } else if typed_stamp.is_some() || typed_replay.is_some() {
                    return Err(ApiError::conflict(
                        "original typed registration changed; no tests started",
                    ));
                }
                if let Some(root) = registration.pending_plain_writer.root() {
                    engram_note_plain_worker(&mut inner, index, root, &registration.run_id);
                }
                inner
                    .test_run_registrations
                    .insert(request.run_id.clone(), registration.clone());
                let normalized_run_dir: PathBuf = normalize_user_facing_path(&run_directory)
                    .components()
                    .collect();
                if let Some(review_dir) = normalized_run_dir.parent() {
                    inner
                        .test_runs
                        .tracked_dirs
                        .note_registered_run_dir(review_dir.to_path_buf(), normalized_run_dir);
                }
                registration
            };
            if let Some(replay) = typed_replay.as_ref()
                && !expected.matches_registration_snapshot(replay)
            {
                return Err(ApiError::conflict(
                    "original typed registration changed; no tests started",
                ));
            }
            diagnostics.enter("persist_enqueue");
            // A replay only publishes a pair already read from SQLite. It
            // cannot submit a delta for a formerly live, pending launch.
            let dispatch = (typed_replay.is_none() && !raced_causal_replay)
                .then(|| {
                    self.persist_internal_locked_with_dispatch(&inner)
                        .map_err(|error| {
                            diagnostics.category = Some("persist_write_failed");
                            diagnostics.cause = Some(format!("{error:#}"));
                            ApiError::internal("test run registration persistence failed")
                        })
                })
                .transpose()?;
            (expected, dispatch, raced_causal_replay)
        };
        if raced_causal_replay {
            self.confirm_retained_causal_replay(
                session_id,
                &expected,
                typed_stamp,
                replay_codex_process.as_ref(),
                diagnostics,
            )?;
        }
        self.confirm_registration_write(
            &expected,
            dispatch.map_or(
                RegistrationWrite::RetainedPair,
                RegistrationWrite::Dispatched,
            ),
            clock.clone(),
            deadline,
            diagnostics,
        )?;
        if let Some(launch) = typed_launch
            && !expected.typed_launch_admitted
        {
            // A generic writer can finish the first pair after Stop or turn
            // expiry. Record admission only when its readback and the live
            // execution agree. A lost reply can replay this durable decision.
            diagnostics.enter("persist_typed_admission");
            let (admitted, admission_write) = {
                let mut inner = diagnostics.lock(&self.inner);
                let capture = causal_capture
                    .as_ref()
                    .expect("typed launch has request custody");
                capture.validate_authority_locked(&inner, session_id)?;
                let actual = inner
                    .test_run_registrations
                    .get(&request.run_id)
                    .filter(|actual| actual.matches_typed_registration_snapshot(&expected))
                    .ok_or_else(|| {
                        ApiError::conflict("original typed launch changed before admission")
                    })?;
                if !inner
                    .test_run_observations
                    .get(launch.binding().execution_id())
                    .is_some_and(|row| typed_registration_matches_observation(actual, row))
                {
                    return Err(ApiError::conflict(
                        "original typed launch changed before admission",
                    ));
                }
                if actual.typed_launch_admitted {
                    // Fence the admitted pair without submitting another write.
                    (actual.clone(), RegistrationWrite::ExistingAdmission)
                } else {
                    let admitted = inner
                        .test_run_registrations
                        .update(&request.run_id, |row| {
                            row.typed_launch_admitted = true;
                            row.clone()
                        })
                        .expect("checked original registration");
                    let admission_dispatch = self
                        .persist_internal_locked_with_dispatch(&inner)
                        .map_err(|error| {
                            diagnostics.cause = Some(format!("{error:#}"));
                            diagnostics.writer_progress =
                                RegistrationWriterProgress::Label("not_waiting");
                            if error.is::<PersistCommitUnverified>() {
                                diagnostics.category = Some("persist_commit_unverified");
                                return ApiError::internal(
                                    "typed launch admission commit could not be verified",
                                );
                            }
                            // Only errors before the commit attempt can undo admission.
                            inner.test_run_registrations.update(&request.run_id, |row| {
                                row.typed_launch_admitted = false;
                            });
                            diagnostics.category = Some("persist_write_failed");
                            ApiError::internal("typed launch admission persistence failed")
                        })?;
                    (admitted, RegistrationWrite::Dispatched(admission_dispatch))
                }
            };
            self.confirm_registration_write(
                &admitted,
                admission_write,
                clock,
                deadline,
                diagnostics,
            )?;
            expected = admitted;
        }
        if expected.causal_binding.is_some() && !expected.typed_launch_admitted {
            return Err(ApiError::conflict(
                "causal registration lacks durable launch admission; no tests started",
            ));
        }
        diagnostics.durability_confirmed = true;
        if let Some(trace) = &diagnostics.trace {
            trace.mark("durable");
        }
        // Read the original request once after every required write is durable.
        diagnostics.enter("recheck_request");
        let TestRunJson::Parsed(current, _, _) =
            test_run_read_json(&run_directory.join("request.json"))
        else {
            return Err(ApiError::conflict(
                "test run request became unavailable before acknowledgement",
            ));
        };
        if test_run_registration_identity(&current)? != expected.request_identity {
            return Err(ApiError::conflict(
                "test run request changed before acknowledgement",
            ));
        }
        #[cfg(test)]
        TEST_TEST_RUN_REGISTRATION_RECHECKED.with(|slot| {
            if let Some(step) = slot.borrow_mut().take() {
                step();
            }
        });
        diagnostics.enter("publish_registration");
        let acknowledgement = {
            let mut inner = diagnostics.lock(&self.inner);
            if typed_launch.is_some()
                && let Some(capture) = causal_capture.as_ref()
            {
                capture.validate_authority_locked(&inner, session_id)?;
            }
            if !inner
                .test_run_registrations
                .get(&request.run_id)
                .is_some_and(|actual| actual.matches_registration_snapshot(&expected))
            {
                return Err(ApiError::conflict(
                    "test run registration changed before acknowledgement",
                ));
            }
            if let Some(binding) = expected.causal_binding.as_ref()
                && !inner
                    .test_run_observations
                    .get(binding.execution_id())
                    .is_some_and(|observation| {
                        typed_registration_matches_observation(&expected, observation)
                    })
            {
                return Err(ApiError::conflict(
                    "typed registration launch changed before acknowledgement",
                ));
            }
            inner.test_runs.registered.insert(request.run_id.clone());
            let normalized_run_dir: PathBuf = normalize_user_facing_path(&run_directory)
                .components()
                .collect();
            if let Some(review_dir) = normalized_run_dir.parent() {
                inner
                    .test_runs
                    .tracked_dirs
                    .note_registered_run_dir(review_dir.to_path_buf(), normalized_run_dir);
            }
            inner
                .test_runs
                .registration_failures
                .remove(&request.run_id);
            if engram_verification_record_registration_bound(&expected)
                && expected.declared_native.is_none()
                && expected.causal_binding.is_none()
                && let Some(index) = inner.find_session_index(session_id)
            {
                let tracked = &mut inner.sessions[index].engram.turn_registered_bound_runs;
                if !tracked.iter().any(|id| id == &expected.run_id) {
                    if tracked.len() >= 64 {
                        tracked.remove(0);
                    }
                    tracked.push(expected.run_id.clone());
                }
            }
            // A published registration can make its run compaction-eligible.
            inner.test_runs.compaction_examined_revision = None;
            diagnostics.published = true;
            // This exact durable identity is acknowledged at publication.
            // A later unrelated holder must not delay it with another query.
            RegisterTestRunResponse {
                contract: "termal-durable-test-run-registration",
                version: 1,
                run_id: request.run_id,
                registered: true,
                causal_binding: expected
                    .causal_binding
                    .as_ref()
                    .map(TestRunCausalBinding::public_wire),
            }
        };
        #[cfg(test)]
        TEST_TEST_RUN_REGISTRATION_PUBLISHED.with(|slot| {
            if let Some(step) = slot.borrow_mut().take() {
                step();
            }
        });
        // The background index remains its only writer; exact GET can use
        // the durable registration until that scanner catches up.
        Ok(acknowledgement)
    }

    fn confirm_retained_causal_replay(
        &self,
        session_id: &str,
        expected: &TestRunRegistration,
        typed_stamp: Option<Uuid>,
        replay_codex_process: Option<&(String, String)>,
        diagnostics: &mut TestRunRegistrationDiagnostics,
    ) -> Result<(), ApiError> {
        if expected.typed_launch_admitted
            && self.read_back_typed_registration(expected, SQLITE_BUSY_TIMEOUT)?
        {
            return Ok(());
        }
        if typed_stamp.is_some() {
            let inner = diagnostics.lock(&self.inner);
            if current_typed_launch_turn(&inner, session_id)
                .is_some_and(|turn| Some(turn.stamp) == typed_stamp)
            {
                return Err(pending_test_run_registration(expected));
            }
        } else if expected.typed_launch_admitted
            && self.selected_launch_is_live(session_id, expected, replay_codex_process)
        {
            return Err(pending_test_run_registration(expected));
        }
        let reason = match expected.causal_binding.as_ref() {
            Some(TestRunCausalBinding::SelectedLaunch { .. }) => {
                "selected registration lacks its durable original launch; no tests started"
            }
            _ => "typed registration lacks its durable original launch; no tests started",
        };
        Err(ApiError::conflict(reason))
    }

    fn confirm_registration_write(
        &self,
        expected: &TestRunRegistration,
        write: RegistrationWrite,
        clock: EngramBudgetClock,
        deadline: std::time::Instant,
        diagnostics: &mut TestRunRegistrationDiagnostics,
    ) -> Result<(), ApiError> {
        diagnostics.writer_progress = RegistrationWriterProgress::Label(match write {
            RegistrationWrite::Dispatched(PersistDispatch::BackgroundQueued) => {
                "background Delta queued"
            }
            RegistrationWrite::Dispatched(PersistDispatch::Synchronous) => {
                "synchronous write confirmed"
            }
            RegistrationWrite::ExistingAdmission => "confirming existing admission",
            RegistrationWrite::RetainedPair => "retained original pair confirmed",
        });
        if matches!(
            write,
            RegistrationWrite::Dispatched(PersistDispatch::BackgroundQueued)
                | RegistrationWrite::ExistingAdmission
        ) {
            diagnostics.enter("durability_fence_send");
            let fence_target = if expected.causal_binding.is_some() {
                PersistFenceTarget::TypedTestRunRegistration(Box::new(expected.clone()))
            } else {
                PersistFenceTarget::TestRunRegistration(expected.clone())
            };
            let (fence, waiter) =
                PersistFence::new_with_clock(fence_target, deadline, clock.clone());
            if self
                .persist_tx
                .send(PersistRequest::Fence(Box::new(fence)))
                .is_err()
            {
                diagnostics.category = Some("worker_unavailable");
                diagnostics.fence_error =
                    Some("persistence worker disconnected before fence send".to_owned());
                if matches!(write, RegistrationWrite::ExistingAdmission)
                    && self.read_back_admission_after_worker_exit(
                        expected,
                        &clock,
                        deadline,
                        diagnostics,
                    )?
                {
                    return Ok(());
                }
                return Err(ApiError::internal(
                    "test run registration persistence is unavailable",
                ));
            }
            #[cfg(test)]
            TEST_TEST_RUN_REGISTRATION_FENCE_SENT.with(|slot| {
                if let Some(step) = slot.borrow_mut().take() {
                    step();
                }
            });
            diagnostics.enter("durability_wait");
            let result = waiter.wait_until(deadline);
            diagnostics.writer_progress =
                RegistrationWriterProgress::Fence(waiter.progress(), std::time::Instant::now());
            match result {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    diagnostics.category = Some(match &error {
                        PersistFenceError::Deadline => "deadline",
                        PersistFenceError::WriteFailed(_) => "persist_write_failed",
                        PersistFenceError::Shutdown => "worker_shutdown",
                        PersistFenceError::WorkerStopped => "worker_stopped",
                        PersistFenceError::Superseded => "superseded",
                    });
                    let error_detail = format!("{error:?}");
                    diagnostics.cause = Some(error_detail.clone());
                    diagnostics.fence_error = Some(error_detail);
                    if matches!(write, RegistrationWrite::ExistingAdmission)
                        && matches!(
                            error,
                            PersistFenceError::Shutdown | PersistFenceError::WorkerStopped
                        )
                        && self.read_back_admission_after_worker_exit(
                            expected,
                            &clock,
                            deadline,
                            diagnostics,
                        )?
                    {
                        return Ok(());
                    }
                    if matches!(error, PersistFenceError::Deadline) {
                        return Err(pending_test_run_registration(expected));
                    }
                    return Err(ApiError::internal(
                        "test run registration durability failed",
                    ));
                }
                None => {
                    diagnostics.category = Some("unresolved");
                    return Err(ApiError::internal(
                        "test run registration durability is unresolved",
                    ));
                }
            }
        } else if matches!(
            write,
            RegistrationWrite::Dispatched(PersistDispatch::Synchronous)
        ) && expected.causal_binding.is_some()
        {
            if !self.read_back_typed_registration(expected, SQLITE_BUSY_TIMEOUT)? {
                return Err(ApiError::conflict(
                    "typed registration lacks its durable original launch; no tests started",
                ));
            }
        }
        Ok(())
    }

    fn read_back_admission_after_worker_exit(
        &self,
        expected: &TestRunRegistration,
        clock: &EngramBudgetClock,
        deadline: std::time::Instant,
        diagnostics: &mut TestRunRegistrationDiagnostics,
    ) -> Result<bool, ApiError> {
        diagnostics.enter("durability_readback");
        let remaining = test_run_registration_remaining(clock, deadline, diagnostics)
            .map_err(|_| pending_test_run_registration(expected))?;
        let durable =
            self.read_back_typed_registration(expected, remaining.min(SQLITE_BUSY_TIMEOUT))?;
        test_run_registration_remaining(clock, deadline, diagnostics)
            .map_err(|_| pending_test_run_registration(expected))?;
        if durable {
            diagnostics.category = None;
            diagnostics.cause = None;
            diagnostics.writer_progress =
                RegistrationWriterProgress::Label("existing admission confirmed by readback");
        }
        Ok(durable)
    }

    fn read_back_typed_registration(
        &self,
        expected: &TestRunRegistration,
        busy_timeout: Duration,
    ) -> Result<bool, ApiError> {
        let connection = open_sqlite_state_read_connection_with_busy_timeout(
            self.persistence_path.as_path(),
            busy_timeout,
        )
        .map_err(|_| ApiError::internal("typed registration readback unavailable"))?;
        PersistFenceTarget::TypedTestRunRegistration(Box::new(expected.clone()))
            .is_already_durable(&connection)
            .map_err(|_| ApiError::internal("typed registration readback failed"))
    }
}

// The disk index versions file bytes as `sha256:<hash>`, while carried checks
// retain the raw SHA-256. Compare both exact identities in the raw form here.
pub(crate) fn test_run_terminal_digest_matches(version: Option<&str>, raw_digest: &str) -> bool {
    version.and_then(|version| version.strip_prefix("sha256:")) == Some(raw_digest)
}

pub(crate) fn test_run_registration_final_observation<'a>(
    registration: &TestRunRegistration,
    observations: &'a BTreeMap<String, TestRunCommandObservation>,
    durable: Option<&HashSet<String>>,
) -> Option<&'a TestRunCommandObservation> {
    test_run_registration_final_observation_from_candidates(
        registration,
        observations.values(),
        durable,
    )
}

fn test_run_registration_final_observation_from_candidates<'a>(
    registration: &TestRunRegistration,
    observations: impl IntoIterator<Item = &'a TestRunCommandObservation>,
    durable: Option<&HashSet<String>>,
) -> Option<&'a TestRunCommandObservation> {
    if !registration.validated_unbound || registration.work_binding.is_some() {
        return None;
    }
    let candidates: Vec<_> = observations
        .into_iter()
        .inspect(|_| {
            #[cfg(test)]
            TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.set(count.get() + 1));
        })
        .filter(|row| {
            registration.permits_execution(&row.execution_id)
                && row.summary.owner_session_id.as_deref()
                    == Some(&registration.initiating_session_id)
                && row.summary.project_id == registration.project_id
                && test_run_path_key(&row.summary.worktree)
                    == test_run_path_key(&registration.worktree)
                && row.artifact.as_ref().is_some_and(|artifact| {
                    artifact.run_id == registration.run_id
                        && test_run_path_key(&artifact.run_directory)
                            == test_run_path_key(&registration.run_directory)
                        && artifact.request_identity.as_ref()
                            == Some(&registration.request_identity)
                })
        })
        .collect();
    candidates
        .iter()
        .all(|row| {
            test_run_final_unbound_valid(row)
                && durable.is_none_or(|ids| ids.contains(&row.execution_id))
        })
        .then(|| candidates.first().copied())
        .flatten()
}

pub(crate) fn test_run_registration_view(
    inner: &StateInner,
    disk: &TestRunDisk,
) -> TestRunRegistrationView {
    test_run_registration_view_from_observations(inner, disk, inner.test_run_observations.values())
}

// Shared exact locator/content match. Project attribution needs this match
// and the durable registration marker, not the unrelated restart-risk scan.
pub(crate) fn test_run_matching_registration<'a>(
    inner: &'a impl TestRunProjectionSource,
    disk: &TestRunDisk,
) -> Option<&'a TestRunRegistration> {
    inner
        .projection_registrations()
        .get(&disk.run_id)
        .filter(|registration| {
            registration.matches_artifact_identity(
                disk.locator_identity.as_deref(),
                &disk.run_dir_display,
                disk.owner.as_deref(),
                disk.request_identity.as_deref(),
            )
        })
}

pub(crate) fn test_run_registration_view_from_observations<'a>(
    inner: &impl TestRunProjectionSource,
    disk: &TestRunDisk,
    observations: impl IntoIterator<Item = &'a TestRunCommandObservation>,
) -> TestRunRegistrationView {
    let registration = test_run_matching_registration(inner, disk);
    let durable =
        registration.is_some() && inner.projection_index().registered.contains(&disk.run_id);
    let mut view = TestRunRegistrationView {
        request_message_id: registration
            .filter(|row| {
                row.causal_binding
                    .as_ref()
                    .is_none_or(|binding| binding.launch_stamp().is_none())
            })
            .and_then(test_run_causal_request)
            .map(|causal| causal.request_message_id.clone()),
        causal_binding: registration
            .filter(|row| durable && row.typed_launch_admitted)
            .and_then(|row| {
                row.causal_binding
                    .as_ref()
                    .map(TestRunCausalBinding::public_wire)
            }),
        registration_state: Some(
            if durable {
                "registered"
            } else if registration.is_some() {
                "registrationPending"
            } else {
                "discovered"
            }
            .to_owned(),
        ),
        tracking_provenances: vec![
            if durable {
                "launcherRegistered"
            } else {
                if registration.is_some() {
                    "registrationAttempt"
                } else {
                    "discovered"
                }
            }
            .to_owned(),
        ],
        tracking_durability: Some(
            if durable {
                "durable"
            } else if inner
                .projection_index()
                .registration_failures
                .contains(&disk.run_id)
            {
                "failed"
            } else {
                "unconfirmed"
            }
            .to_owned(),
        ),
        initiating_session_id: registration.map(|row| row.initiating_session_id.clone()),
        bound_work_ids: registration
            .into_iter()
            .flat_map(|row| {
                row.work_binding
                    .iter()
                    .map(|binding| binding.work_id.clone())
            })
            .collect(),
        creator_pid: disk.creator_pid,
        start_time_origin: Some("launcherRequest".to_owned()),
        planned_stage_names: registration
            .map(|row| row.stage_names.clone())
            .unwrap_or_default(),
        runner_pid: disk.responsible_pid().map(|(pid, _)| pid),
        monitoring_interrupted_at: registration
            .and_then(|row| row.monitoring_interrupted_at.clone()),
        restart_would_void_evidence: None,
        restart_evidence_reason:
            "Artifact status does not establish exact verification settlement or work completion."
                .to_owned(),
        ..TestRunRegistrationView::default()
    };
    if registration.is_some()
        && inner
            .projection_index()
            .registration_failures
            .contains(&disk.run_id)
    {
        view.restart_evidence_reason = "Registration persistence or query confirmation failed; no durable acknowledgement was issued.".to_owned();
    }
    if durable
        && registration.is_some_and(|row| {
            row.validated_unbound
                && row.work_binding.is_none()
                && if disk.is_terminal() {
                    test_run_registration_final_observation_from_candidates(
                        row,
                        observations,
                        Some(&inner.projection_index().observations_durable),
                    )
                    .is_some()
                } else {
                    row.monitoring_interrupted_at.is_none()
                }
        })
    {
        view.restart_would_void_evidence = Some(false);
        view.restart_evidence_reason =
            "Validated launch without a work binding; no work verification is pending.".to_owned();
    }
    // A carried locator/digest identifies retained execution facts. It does
    // not establish a pending native verification or make their loss safe.
    let carried = test_run_projection_carried_matches(
        inner,
        &disk.run_dir,
        disk.results.as_ref().map(|row| row.digest.as_str()),
        false,
    );
    if carried {
        view.restart_would_void_evidence = None;
        view.restart_evidence_reason = "Carried execution facts retain an exact artifact identity; they do not establish verification or work completion.".to_owned();
    }
    view
}

pub(crate) fn test_run_registered_fallback(
    inner: &StateInner,
    row: &TestRunRegistration,
) -> TestRunSummary {
    test_run_registered_fallback_from_observations(inner, row, inner.test_run_observations.values())
}

pub(crate) fn test_run_registered_fallback_from_observations<'a>(
    inner: &impl TestRunProjectionSource,
    row: &TestRunRegistration,
    observations: impl IntoIterator<Item = &'a TestRunCommandObservation>,
) -> TestRunSummary {
    let durable = inner.projection_index().registered.contains(&row.run_id);
    let failed = inner
        .projection_index()
        .registration_failures
        .contains(&row.run_id);
    let terminal = test_run_registration_final_observation_from_candidates(
        row,
        observations,
        Some(&inner.projection_index().observations_durable),
    );
    let unbound = durable && terminal.is_some();
    TestRunSummary {
        registration: TestRunRegistrationView {
            request_message_id: row
                .causal_binding
                .as_ref()
                .is_none_or(|binding| binding.launch_stamp().is_none())
                .then(|| test_run_causal_request(row))
                .flatten()
                .map(|causal| causal.request_message_id.clone()),
            causal_binding: (durable && row.typed_launch_admitted)
                .then(|| {
                    row.causal_binding
                        .as_ref()
                        .map(TestRunCausalBinding::public_wire)
                })
                .flatten(),
            registration_state: Some(if durable { "registered" } else { "registrationPending" }.to_owned()),
            tracking_provenances: vec![if durable { "launcherRegistered" } else { "registrationAttempt" }.to_owned()],
            tracking_durability: Some(if durable { "durable" } else if failed { "failed" } else { "unconfirmed" }.to_owned()),
            initiating_session_id: Some(row.initiating_session_id.clone()),
            bound_work_ids: row.work_binding.iter().map(|binding| binding.work_id.clone()).collect(),
            creator_pid: row.creator_pid, monitoring_interrupted_at: row.monitoring_interrupted_at.clone(),
            start_time_origin: Some("launcherRequest".to_owned()),
            planned_stage_names: row.stage_names.clone(),
            restart_would_void_evidence: unbound.then_some(false),
            restart_evidence_reason: if failed { "Registration persistence or query confirmation failed; no durable acknowledgement was issued." }
                else if unbound { "Validated launch without a work binding." }
                else { "Registered launch remains visible; current artifacts and exact verification correlation are unavailable." }.to_owned(),
            ..TestRunRegistrationView::default()
        },
        run_id: row.run_id.clone(), project_id: row.project_id.clone(), worktree: row.worktree.clone(),
        run_dir: row.run_directory.clone(), preset: row.preset, command: None, command_truncated: false,
        detached: row.detached, state: terminal.map_or(TestRunState::Unknown, |observation| observation.summary.state),
        unknown_reason: terminal.is_none().then_some(TestRunUnknownReason::ResultsUnreadable),
        interrupted: terminal.is_none() && row.monitoring_interrupted_at.is_some(), current_stage: None,
        stages: Vec::new(), owner_session_id: Some(row.owning_session_id.clone()), notify_to: None, notify_session_id: None,
        started_at: row.started_at.clone(), ended_at: terminal.and_then(|observation| observation.summary.ended_at.clone()),
        exit_code: terminal.and_then(|observation| observation.summary.exit_code),
        error: terminal.is_none().then(|| "Current execution state is not confirmed by readable artifacts.".to_owned()), detail_version: None,
    }
}

fn codex_process_headers(
    headers: &axum::http::HeaderMap,
) -> Result<Option<(String, String)>, ApiError> {
    let read = |name: &str| -> Result<Option<String>, ApiError> {
        let Some(raw) = headers.get(name) else {
            return Ok(None);
        };
        let value = raw
            .to_str()
            .ok()
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .ok_or_else(|| {
                ApiError::bad_request(
                    "invalid_request: malformed Codex launch identity header; no tests started",
                )
            })?;
        Ok(Some(value.to_owned()))
    };
    match (read("x-termal-codex-thread")?, read("x-termal-codex-call")?) {
        (Some(thread), Some(call)) => Ok(Some((thread, call))),
        (None, None) => Ok(None),
        _ => Err(ApiError::bad_request(
            "invalid_request: Codex launch identity requires both thread and call headers; no tests started",
        )),
    }
}

pub(crate) async fn register_session_test_run(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    request: Result<Json<RegisterTestRunApiRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<RegisterTestRunResponse>), ApiError> {
    let dispatched_at = std::time::Instant::now();
    let Json(request) =
        request.map_err(|error| api_json_rejection("test run registration", error))?;
    let codex_process = codex_process_headers(&headers)?;
    let causal_admission = state
        .prepare_test_run_causal_admission(
            &session_id,
            &request.run_id,
            request.request_message_id,
            request.typed_launch_stamp,
            &request.run_directory,
            codex_process,
        )
        .await?;
    let request = RegisterTestRunRequest {
        run_id: request.run_id,
        run_directory: request.run_directory,
    };
    // This span begins at handler entry, after Axum's body extraction. It is
    // deliberately not labelled as network arrival or request-body time.
    let mut diagnostics = TestRunRegistrationDiagnostics::new(&state.server_instance_id);
    diagnostics.started = dispatched_at;
    diagnostics.phase_started = dispatched_at;
    diagnostics.phase = "blocking_dispatch";
    diagnostics.correlate(&headers);
    diagnostics.trace = Some(state.test_run_phase_traces.begin(
        "registration",
        Some(&request.run_id),
        &diagnostics.operation_id,
        dispatched_at,
    ));
    let response = run_blocking_api(move || {
        if let Some(trace) = &diagnostics.trace {
            trace.mark("blocking_dispatched");
        }
        state.register_test_run_reserved_with_causal(
            &session_id,
            request,
            diagnostics,
            None,
            causal_admission,
        )
    })
    .await?;
    Ok((StatusCode::CREATED, Json(response)))
}
