// Test runs as the host records them: a launcher run's registration and
// its acknowledgement, the executions the host observes, the retained
// history of both, the card and the waits a session sees, and the
// completion facts that travel between hosts. Nothing here executes a test
// or mints verification credit.
//
// One child per responsibility:
// - index: the index of launcher runs, their summaries in the state
//   snapshot and the rescan that fills it;
// - disk: the reader of the launcher's run directories;
// - routes: the HTTP routes of runs; its child registration_query is the
//   bounded registration-confirmation projection of the detail route;
// - registration: the durable launch identity of a run and its
//   acknowledgement;
// - plain_writer: restore and settlement of detached plain worker protection;
// - registration_target: admission of the one registration path a request
//   names;
// - named_root: the work binding a committed-input run's registration is
//   pinned to;
// - typed_launch: the startup custody of a native Codex launch;
// - selected_launch: the startup custody of an explicitly selected Codex launch;
// - native_completion: the settlement facts of a native launcher run;
// - exact_query: exact selection of a run against a registration's
//   content fence;
// - phase_trace: memory-only timing observations of registration and
//   rescans;
// - observations: the executions the host observes; its own children are
//   the projection inputs (projection) and the settlement of declared
//   observations (declared_settlement, untraced_declared);
// - artifacts: the association of a provider's tool call with a launcher
//   run's artifact;
// - evidence: the report and receipt associations of a run and their
//   restart risk;
// - committed_input: the committed-input record of a run's results;
// - history_store: the indexed stores of the retained history maps;
// - history_probe: test-only observation seams of the history load;
// - compaction: retention of resolved run detail;
// - overview: the counts and session activity derived from the run
//   projection;
// - transport_projection: the test-run inputs of the state projection
//   cache;
// - cards: the test-run card in the owner session's transcript;
// - waits: run waits and their resume prompt; its own children are the
//   host observations a wait looks at (wait_observations) and its view of
//   verification records (wait_records);
// - remote_waits: observation of runs on another host through the native
//   relay;
// - causal_request: the mailbox message a registration's request selects;
// - causal_completion: completion reads of the original request over the
//   mailbox relay;
// - causal_completion_batch: the bounded work over durable pending
//   membership;
// - causal_completion_scan: the decoding of the original rows;
// - causal_completion_ready: completion-ready hints over the relay;
// - causal_completion_notify: runner-side completion-ready notifications.
//
// Does not own: the launcher (scripts/test-launcher.mjs), or the sending
// and settling of verification records (src/engram/verification_record/).
//
// The children were files in src/, named test_run_*.rs; index, disk and
// routes were test_runs.rs, test_runs_disk.rs and test_runs_api.rs.

mod artifacts;
mod cards;
mod causal_completion;
mod causal_completion_batch;
mod causal_completion_notify;
mod causal_completion_ready;
mod causal_completion_scan;
mod causal_request;
mod committed_input;
mod compaction;
mod disk;
mod evidence;
mod exact_query;
#[cfg(test)]
mod history_probe;
mod history_store;
mod index;
mod named_root;
mod native_completion;
mod observations;
mod overview;
mod phase_trace;
mod plain_writer;
mod private_cancellation;
mod registration;
mod registration_target;
mod remote_waits;
mod routes;
mod scan_cache;
mod selected_launch;
mod transport_projection;
mod typed_launch;
mod waits;
pub(crate) use self::private_cancellation::private_test_run_cancellation;

pub(crate) use self::artifacts::{
    CodexArtifactReplayOverride, classify_test_command_artifact_locator, is_canonical_test_run_id,
    scope_codex_artifact_replay_override,
};
pub(crate) use self::cards::{
    TestRunCardFailureRead, TestRunCardRef, TestRunCardSnapshot, TestRunFirstSight,
    TestRunPendingCardWork, test_run_card_failure, test_run_card_preview_text,
    test_run_cards_pending_work, test_run_cold_card_run_ids, test_run_cold_card_run_ids_for,
};
pub(crate) use self::causal_completion::{CausalTestCompletionSelector, TestRunCausalKey};
pub(crate) use self::causal_completion_batch::{
    CausalTestCompletionDelivery, CausalTestCompletionPlan,
};
pub(crate) use self::causal_completion_ready::{
    CausalCompletionReadyQueue, CausalTestCompletionReadyHint,
};
pub(crate) use self::causal_completion_scan::{
    CausalPendingRead, causal_test_completion_plan_from_row,
};
pub(crate) use self::committed_input::{
    TestRunCommittedInput, TestRunCommittedInputOutcome, test_run_commit_id_valid,
};
pub(crate) use self::compaction::{
    TestRunCompacted, TestRunCompactionPersistence, TestRunHistory,
    test_run_compact_artifact_matches, test_run_compact_is_installed,
    test_run_compact_is_installed_with, test_run_compacted_summary, test_run_indexed_ids,
    test_run_minimal_summary, test_run_summary_ids,
};
pub(crate) use self::disk::{
    TEST_RUN_COLD_DIR_SWEEP_BATCH, TEST_RUN_JSON_MAX_BYTES, TEST_RUN_PATH_MAX_BYTES,
    TEST_RUN_SAME_STAMP_REENUM_BUDGET, TEST_RUN_STAGES_MAX, TEST_RUN_TEXT_MAX_BYTES,
    TestRunDirAdmission, TestRunDirCache, TestRunDirectoryScan, TestRunDisk, TestRunFileStamp,
    TestRunJson, TestRunLiveness, TestRunRead, TestRunWaitEvidence, test_run_argv,
    test_run_check_dir_admission, test_run_detail_with_writer_check, test_run_diagnostics,
    test_run_dir_stamp, test_run_display_path, test_run_file_stamp, test_run_has_dir_prefix,
    test_run_path_key, test_run_process_writer_may_be_alive, test_run_read_json,
    test_run_results_are_terminal, test_run_source_endpoints, test_run_source_id,
    test_run_source_input_matches, test_run_stage_log_tail, test_run_stage_state, test_run_str,
    test_run_terminal_state, test_run_truncate, test_run_valid_stage_name,
    test_runs_directories_cached_incremental, test_runs_git_common_dir,
};
pub(crate) use self::evidence::TestRunEvidenceAssociation;
pub(crate) use self::exact_query::{test_run_exact_query, test_run_registered_disk_matches};
pub(crate) use self::history_store::{
    DirtyKeyEpoch, TestRunCheckBucket, TestRunCompactedMembership, TestRunCompactedStore,
    TestRunLifecycleKey, TestRunObservationMembership, TestRunObservationStore,
    TestRunRegistrationMembership, TestRunRegistrationStore, TestRunRuntimeToolBucket,
    for_each_compacted_index_membership, for_each_observation_index_membership,
    for_each_registration_index_membership, observation_is_monitored, observation_is_terminal,
    registration_has_pending_plain_writer, registration_needs_native_terminal_retention,
};
pub(crate) use self::index::{
    TEST_RUN_TERMINAL_RUNS_PER_PROJECT, TestRunDetail, TestRunDetailResponse, TestRunDiagnostics,
    TestRunEntry, TestRunIndex, TestRunListResponse, TestRunLogTail, TestRunPreflight,
    TestRunPreset, TestRunScanned, TestRunStageDetail, TestRunStageState, TestRunStageSummary,
    TestRunState, TestRunSummary, TestRunUnknownReason, test_run_effective_project_id,
    test_run_list_order, test_run_summary_from_observations,
};
pub(crate) use self::named_root::{
    NamedRootHeldClass, TestRunNamedRoot, TestRunWorktreeKeys, classify_named_root_for_held,
    test_run_held_claim_owns_name, test_run_named_root_fence, test_run_registration_named_binding,
    test_run_request_is_committed_input, test_run_worktree_keys,
};
pub(crate) use self::native_completion::{
    TestRunNativeCompletionRefusal, test_run_native_completion_refusal_for_detail,
    test_run_native_input,
};
pub(crate) use self::observations::{
    CheckStartExposure, LauncherOutputOwner, PendingLauncherOutput, TestCommandOriginalStart,
    TestRunCommandObservation, TestRunCommandOrigin, TestRunObservationCursors,
    TestRunObservationPersistence, TestRunObservedArtifact, TestRunProjectionCut,
    TestRunProjectionScope, TestRunProjectionSource, TestRunUnclassifiedCommand,
    clear_finished_unclassified_test_commands_locked, test_run_artifact_fallback,
    test_run_command_execution_id, test_run_enrich_artifact_summary,
    test_run_enrich_artifact_summary_from_observations, test_run_observation_boot,
    test_run_observation_matches_run, test_run_observation_summary, test_run_project_entries,
    test_run_runtime_identity, test_run_summaries_locked,
};
pub(crate) use self::overview::test_run_needs_attention;
pub(crate) use self::phase_trace::{
    TestRunPhaseTraces, TestRunRescanTrace, get_test_run_phase_traces,
};
pub(crate) use self::registration::{
    RegisterTestRunRequest, TEST_RUN_REGISTRATION_DURABILITY_BUDGET, TestRunCausalBinding,
    TestRunRegistration, TestRunRegistrationDiagnostics, TestRunRegistrationView,
    plain_writer_root, register_session_test_run, test_run_diagnostic_id,
    test_run_matching_registration, test_run_registration_deadline,
    test_run_registration_final_observation, test_run_registration_identity,
    test_run_registration_view_from_observations, test_run_terminal_digest_matches,
    test_run_timestamp,
};
pub(crate) use self::registration_target::{
    test_run_registration_relative_parent, test_run_registration_target,
};
pub(crate) use self::remote_waits::{
    RemoteTestRunFacts, RemoteTestRunWaitRecovery, remote_test_run_reference,
    remote_test_run_wait_current, remote_test_run_wait_verdict,
};
pub(crate) use self::routes::{
    InterruptTestRunMonitoringRequest, create_test_run_wait, get_test_run, get_test_run_results,
    get_test_run_stage_log, get_test_runs, interrupt_test_run_monitoring,
    serialize_test_run_detail_summary,
};
pub(crate) use self::scan_cache::{
    RegisteredTerminalByProjectCache, TEST_RUN_COMPACTED_AUDIT_BATCH,
    TEST_RUN_IDLE_PROBE_COLD_BUDGET, TEST_RUN_REGISTERED_DIR_RETRY_LIMIT,
    TEST_RUN_TERMINAL_REVALIDATION_BATCH, TEST_RUN_UNKNOWN_PROBE_BUDGET, TestRunCommitCutStamps,
    TestRunCompactedTargetsCache, TestRunHotSessionWorkdirsCache, TestRunIncrementalScanState,
};
pub(crate) use self::selected_launch::{
    SelectedLauncherEvidence, is_selected_check_command, is_selected_codex_full_command,
    is_selected_codex_launcher_command, parse_selected_launcher_command,
    recognized_selected_launcher_command, selected_codex_process_identity, stale_selected_launch,
};
pub(crate) use self::transport_projection::{
    SessionTestRunActivitySnapshot, TestRunActivitiesSnapshot, TestRunHistoryProjection,
    TestRunOverviewSnapshot,
};
pub(crate) use self::typed_launch::{
    TypedTestLaunchTurn, current_typed_launch_turn, stale_typed_launch,
    typed_registration_matches_observation, typed_registration_pair_is_durable,
};
pub(crate) use self::waits::{
    CreateTestRunWaitRequest, TestRunWaitConsumedReason, TestRunWaitObservationUnknownReason,
    TestRunWaitRecord, TestRunWaitResponse, TestRunWaitRunLabel, TestRunWaitVerdict,
    consume_test_run_waits_for_stopped_session_locked, test_run_wait_identity_matches,
    test_run_wait_label_registration_any_locked, test_run_wait_observation_verdict,
    test_run_wait_record_verdict_effective_locked, test_run_wait_verdict_label,
};

#[cfg(test)]
pub(crate) use self::history_probe::*;
#[cfg(test)]
pub(crate) use self::history_store::{
    SkipContractGuardForTiming, TEST_HISTORY_INDEX_MAINTENANCE, contract_guard_skipped,
};
#[cfg(test)]
pub(crate) use self::{
    artifacts::*, cards::*, causal_completion::*, causal_completion_batch::*, causal_request::*,
    committed_input::*, compaction::*, disk::*, evidence::*, exact_query::*, index::*,
    named_root::*, native_completion::*, observations::*, overview::*, phase_trace::*,
    registration::*, remote_waits::*, routes::*, scan_cache::*, selected_launch::*,
    typed_launch::*, waits::*,
};
