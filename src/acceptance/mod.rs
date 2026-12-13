// The acceptance family. Its modules are private to this one; the rest of termal
// uses only what is re-exported below.
// Owns: which modules make up the family and which of their items others may
// name. Does not own any logic: each child keeps what its own header says.
// New file: it takes over the declarations and re-exports of the acceptance_*
// modules that main.rs held.

mod committed_input;
mod evaluation;
mod evaluation_api;
mod evaluation_attempts;
mod evaluation_brief_delivery;
mod evaluation_cards;
mod evaluation_citation_retry;
mod evaluation_refusal;
mod evaluation_replay;
mod evaluation_reuse;
mod evidence_recovery;
mod evidence_selection;
mod named_root_sighting;
mod native_input;
mod retired_checks;
mod settings;
mod source;
mod verification_evidence;

// What the rest of termal uses.
pub(crate) use self::committed_input::AcceptanceRejectedCheckSelection;
pub(crate) use self::evaluation::{
    AcceptanceCriterionBinding, AcceptanceEvaluationTargetSeed, SubmitAcceptanceEvaluationRequest,
    acceptance_evaluation_outcome_line, acceptance_evaluation_receipt_extract,
    compact_acceptance_evaluation_request_result,
};
pub(crate) use self::evaluation_api::{
    ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT, ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY,
    AcceptanceEvaluationSubmitAuthority, TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_QUALIFIED_TOOL_NAME,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME, acceptance_evaluation_evidence_budget,
    acceptance_evaluation_followup_admission_locked,
    acceptance_evaluation_followup_admission_with_origin_locked,
    acceptance_evaluation_request_overrun_budget, acceptance_evaluation_request_tool_definition,
    acceptance_evaluation_request_tracker_budget, acceptance_evaluation_spawn_admission_locked,
    acceptance_evaluation_submit_authority_locked, acceptance_evaluation_submit_budget,
    acceptance_evaluation_submit_tool_definition, request_session_acceptance_evaluation,
    submit_session_acceptance_evaluation,
};
pub(crate) use self::evaluation_attempts::{
    AcceptanceEvaluationAttemptHistory, acceptance_evaluation_attempt_prompt,
    acceptance_evaluation_ordinal_key, next_acceptance_attempt_sequence,
};
pub(crate) use self::evaluation_cards::{
    acceptance_card_detail, acceptance_card_may_still_change,
    acceptance_evaluator_terminal_outcome, acceptance_evaluator_unavailable_result,
    delegation_result_card_detail, refresh_recorded_acceptance_result_locked,
};
pub(crate) use self::evaluation_replay::{
    acceptance_evaluation_replay_tool_definition, replay_session_acceptance_evaluation,
};
pub(crate) use self::evidence_recovery::{
    AcceptanceEvidenceRecovery, ReadAcceptanceEvidenceRequest,
    TERMAL_READ_ACCEPTANCE_EVIDENCE_QUALIFIED_TOOL_NAME,
    TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_DESCRIPTION, TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME,
    acceptance_evidence_read_tool_definition, read_session_acceptance_evidence,
};
pub(crate) use self::evidence_selection::AcceptanceSelectedEvidence;
pub(crate) use self::named_root_sighting::{
    EngramNamedRootContinuation, EngramNamedRootContinuationKind, EngramNamedRootSettledKey,
    EngramNamingInFlightEntry, EngramNamingWorkInFlightGuard, EngramRootNamedInTurn,
    NamedRootContinuationDrainContext, NamedRootContinuationDropCause,
    NamedRootContinuationDropOutcome, NamedRootContinuationLockedGate,
    NamedRootContinuationOffLockStep, RetiredNamedRootContinuationQueue,
    check_named_root_continuation_handoff_locked,
    engram_has_ready_named_root_continuation_for_boot,
    engram_has_settled_named_root_continuation_wait,
    engram_named_root_continuation_authority_unresolved_locked,
    engram_named_root_continuation_matches_local_locked, engram_named_root_continuation_waiting,
    engram_named_root_naming_continuation_notice,
    ensure_named_root_continuation_opening_binding_locked,
    prune_invalid_named_root_continuations_for_work_locked, record_engram_root_named_in_turn,
    record_settled_named_root_continuation, retire_named_root_continuations_for_association_reset,
    retire_unsaved_named_root_continuation_on_record,
};
pub(crate) use self::retired_checks::{
    AcceptanceRetiredCheckReceipt, AcceptanceRetiredCheckSnapshot,
};
pub(crate) use self::settings::{
    AcceptanceEvaluatorDefaults, AcceptancePolicyLimiter, evaluator_usage_limit_slot,
    get_project_acceptance_policy, patch_project_acceptance_defaults,
    post_project_acceptance_policy,
};
pub(crate) use self::source::{
    ACCEPTANCE_PRIVATE_PAGE_MAX_BYTES, ACCEPTANCE_PRIVATE_RESPONSE_MAX_BYTES,
    AcceptanceSourcePayload, EngramEvaluationCheckpoint, deserialize_acceptance_optional_source_id,
    encode_engram_control_request, engram_control_request_frame_limit,
    engram_control_response_frame_limit, evaluation_closing_checkpoint,
};

// The test tree reaches the family's own items through the crate root.
#[cfg(test)]
pub(crate) use self::{
    committed_input::*, evaluation::*, evaluation_api::*, evaluation_attempts::*,
    evaluation_cards::*, evaluation_citation_retry::*, evaluation_replay::*, evidence_recovery::*,
    evidence_selection::*, named_root_sighting::*, native_input::*, retired_checks::*, settings::*,
    source::*,
};
