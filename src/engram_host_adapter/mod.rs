// Engram's host adapter. Ten children:
// - work_session: the ordinary host-private work-session protocol and
//   adapter;
// - launch: the launch policy for host-owned Engram processes;
// - capabilities: capabilities read from the ordinary work-session child;
// - connection_reset: exact-generation ownership of an ordinary connection
//   transition;
// - held_claims: one-shot held-claim reads and selection of a current work
//   binding;
// - session_authority: the predicates that decide whether a session has a
//   binding target, and the reader view built from them;
// - causal_failure: causal diagnostics carried by the control card and
//   transcript;
// - store_transient: the classifier for an Engram failure that is the
//   project store being briefly unable to serve;
// - budget: monotonic time for authority and admission operations;
// - test_child_temp: under test, the temporary directory given to Engram
//   fixture children.
//
// Does not own: the persistent per-session `engram control` process
// transport (src/engram_control/transport.rs), the per-session MCP
// descriptor (src/engram_mcp_config.rs), or project readiness and the
// explicit Full Audit (src/engram_readiness/), which call the diagnostic
// runner in work_session.
//
// work_session was src/engram_host_adapter.rs and launch
// src/engram_host_launch.rs; each other child was src/engram_<child>.rs.

mod budget;
mod capabilities;
mod causal_failure;
mod connection_reset;
mod held_claims;
mod launch;
mod session_authority;
mod store_transient;
#[cfg(test)]
mod test_child_temp;
mod work_session;

pub(crate) use self::budget::EngramBudgetClock;
pub(crate) use self::capabilities::EngramVerificationRecordSupport;
pub(crate) use self::causal_failure::EngramControlProcessObservation;
pub(crate) use self::connection_reset::EngramProjectResetClaim;
pub(crate) use self::held_claims::{
    EngramBindingPreference, EngramHeldClaim, EngramHeldClaims, read_engram_held_claims_from_cli,
    read_engram_work_binding_from_cli, select_engram_held_binding,
};
pub(crate) use self::launch::{
    engram_host_command, engram_host_workdir, resolve_engram_source_program,
};
#[cfg(windows)]
pub(crate) use self::launch::{resolve_engram_host_program, validate_engram_host_launch_paths};
pub(crate) use self::session_authority::{
    engram_session_reader_view_locked, engram_source_root_base_is_enabled_locked,
};
pub(crate) use self::store_transient::{
    ENGRAM_STORE_TRANSIENT_API_CODE, ENGRAM_STORE_TRANSIENT_CODES,
    engram_store_readiness_open_kind, engram_store_transient,
};
#[cfg(not(windows))]
pub(crate) use self::work_session::engram_command;
pub(crate) use self::work_session::{
    ENGRAM_CALL_BUDGET_MS, ENGRAM_CALL_WARNING_AFTER, ENGRAM_CONTROL_MAX_FRAME_BYTES,
    ENGRAM_DEFAULT_CALL_TIMEOUT_MS, ENGRAM_ENABLEMENT_DOCTOR_TIMEOUT, ENGRAM_MAX_CALL_TIMEOUT_MS,
    ENGRAM_MIN_CALL_TIMEOUT, ENGRAM_WORK_BINDING_COMMAND_TIMEOUT, EngramAuthorityStoreKey,
    EngramBindingTarget, EngramCliOutput, EngramConnectionConfig, EngramControlCard,
    EngramControlErrorBody, EngramControlRequest, EngramControlResponse, EngramControlTransport,
    EngramControlWorkBinding, EngramDoctorControl, EngramEffect, EngramExecutionObservationInput,
    EngramExecutionOutcome, EngramExecutionSourceBasis, EngramHostAdapter, EngramProcessTree,
    EngramProjectSettings, EngramRetiredWorkAuthorityGrant, EngramSessionState,
    EngramTransportError, EngramTransportErrorKind, apply_engram_connection_environment,
    default_engram_execution_observability, describe_engram_work_binding, duration_millis,
    engram_actor_context, engram_cli_command_never_ran, engram_decode_slice,
    engram_operation_timeout, engram_project_for_session_locked, engram_runtime_actor_identity,
    engram_seat_id, is_engram_record_id, is_lowercase_hex, is_lowercase_sha256,
    join_engram_cli_output, parse_engram_result, receive_engram_call, run_engram_cli_command,
    run_engram_cli_command_with_lock_retry, run_engram_diagnostic_within,
    run_engram_json_command_with_lock_retry, sha256_hex, spawn_engram_cli_output_reader,
    validate_engram_host_connection_paths, validate_engram_project_connection_paths,
    validate_engram_project_enablement, wait_engram_cli_command, warn_slow_engram_call,
};

#[cfg(test)]
pub(crate) use self::{
    capabilities::*, causal_failure::*, held_claims::*, launch::*, session_authority::*,
    test_child_temp::*, work_session::*,
};
