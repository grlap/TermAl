// Host entry points for Engram acceptance evaluations. Owns the parent-side
// request (read the task, caller claims and policy within one budget, select the mode,
// spawn the one evaluator a task may have) and the evaluator-only submission
// (current-child authority, the persisted submission state, then `engram work
// evaluate` under the evaluator's own identity, resent once when its outcome
// is unknown). Does not own the brief or the submission shape
// (acceptance/evaluation.rs), delegation lifecycle, or any tracker write other
// than that evaluate call and explicit requester-attributed retired-check notes.

use crate::acceptance::committed_input::{
    AcceptanceCommittedInputRefusal, AcceptanceCurrentClaim, acceptance_committed_judged_revision,
    acceptance_committed_revision_commit,
};
use crate::acceptance::evaluation::{
    ACCEPTANCE_EVALUATION_SUBMISSION_SCHEMA_VERSION, AcceptanceEvaluationRunOutcome,
    AcceptanceEvaluationTargetSeed, AcceptanceEvaluatorBrief, MAX_ACCEPTANCE_BRIEF_BYTES,
    MAX_ACCEPTANCE_BRIEF_EVIDENCE_ENTRIES, MAX_ACCEPTANCE_BRIEF_LABEL_CHARS,
    MAX_ACCEPTANCE_EVALUATION_EVIDENCE_PER_CRITERION, MAX_ACCEPTANCE_EVALUATION_RATIONALE_CHARS,
    MAX_ACCEPTANCE_EVALUATION_WORK_REF_CHARS, MAX_ACCEPTANCE_EVIDENCE_PAGES,
    SubmitAcceptanceEvaluationRequest, acceptance_brief_cut_notice, acceptance_brief_omissions,
    acceptance_brief_text, acceptance_evaluation_admitted_modes,
    acceptance_evaluation_args_identity, acceptance_evaluation_cli_args,
    acceptance_evaluation_payload_digest, acceptance_evaluation_receipt_extract,
    acceptance_evaluation_verdict_args, acceptance_evaluator_command_form,
    acceptance_evaluator_model_flag, acceptance_evidence_continuation,
    acceptance_evidence_page_len, acceptance_same_session_cut_notice,
    bounded_acceptance_evaluation_receipt, build_acceptance_evaluator_brief_for_agent,
    build_same_session_acceptance_brief_with_plan, merge_acceptance_evidence_pages,
    parse_acceptance_evaluation_task, select_acceptance_evaluation_mode,
    validate_acceptance_evaluation_work_ref,
};
use crate::acceptance::evaluation_attempts::{
    ACCEPTANCE_LOCAL_RETIREMENT_CODE, acceptance_evaluation_attempt_prompt,
    acceptance_evaluation_has_unknown_write, acceptance_evaluation_ordinal_key,
};
use crate::acceptance::evaluation_citation_retry::acceptance_citation_retry_offer;
use crate::acceptance::evidence_recovery::{
    AcceptanceEvidenceRecoveryManifest, acceptance_evidence_unfinished,
    acceptance_unfinished_evidence_notice_locked,
};
use crate::acceptance::evidence_selection::{
    ACCEPTANCE_CRITERION_EVIDENCE_READ_BUDGET, AcceptanceCriterionEvidence,
    AcceptanceCriterionEvidenceRequest, AcceptanceObligationAssessment,
    MAX_ACCEPTANCE_SELECTED_RECORDS, acceptance_compact_notes_carrier, acceptance_core_identity,
    acceptance_core_inspect_unsupported, acceptance_criterion_evidence_read_timeout,
    acceptance_full_contract_identity, acceptance_independent_brief_with_obligations,
    acceptance_initial_evidence_basis, acceptance_notes_window,
    acceptance_obligation_assessment_notice, acceptance_same_session_brief_with_obligations,
    carry_acceptance_evidence_selection, decode_acceptance_selected_cli_output,
    is_acceptance_selected_note_read, read_acceptance_obligation_assessments,
    read_acceptance_selected_evidence, validate_acceptance_criterion_evidence_request,
    validate_acceptance_evidence_basis,
};
use crate::acceptance::retired_checks::{
    AcceptanceRetiredCheckRequest, AcceptanceRetiredCheckSnapshot,
    RecordedAcceptanceCheckDispositions, acceptance_brief_with_retired_context,
    acceptance_retired_context_notices, validate_acceptance_check_requests,
};
use crate::acceptance::settings::read_acceptance_control_policy;
use crate::acceptance::source::{
    AcceptanceSharedSourceBasis, AcceptanceSourceBasis, acceptance_source_candidate,
    acceptance_source_replay_file, run_acceptance_source_payload,
};
use crate::api::{api_json_rejection, run_blocking_api};
use crate::delegations::{
    delegation_is_terminal, detach_terminal_delegation_child_runtime_locked,
    mark_delegation_canceled_locked, refresh_delegation_waits_locked, truncate_chars,
};
use crate::engram::host_adapter::EngramHeldClaims;
use crate::engram::host_adapter::engram_host_workdir;
use crate::engram::host_adapter::{
    ENGRAM_MIN_CALL_TIMEOUT, ENGRAM_WORK_BINDING_COMMAND_TIMEOUT, EngramAuthorityStoreKey,
    EngramCliOutput, EngramConnectionConfig, EngramTransportError,
    engram_project_for_session_locked, engram_runtime_actor_identity,
    run_engram_cli_command_with_lock_retry, run_engram_json_command_with_lock_retry,
};
use crate::engram::named_root::{
    ENGRAM_NAMING_HISTORY_EPOCH, EngramAuthorityPhase, engram_authority_work_unresolved,
};
use crate::engram::named_root::{
    EngramNamedRootKind, EngramRootCapture, EngramRootRetirement, EngramWorkNamingBound,
    EngramWorkNamingChange, EngramWorkNamingToken, engram_root_capture_locked, engram_root_journal,
    engram_work_authority_transition_in_flight, engram_work_naming_change,
};
use crate::engram::source::{
    AcceptanceEvaluationSourceClaim, AcceptanceEvaluationSourceRoot, ENGRAM_SOURCE_COMMAND_BUDGET,
    ENGRAM_SOURCE_METADATA_BUDGET, ENGRAM_SOURCE_PROCESS_BUDGET, EngramBasisPlace,
    acceptance_evaluation_claim_named_since, acceptance_evaluation_in_flight_context_locked,
    acceptance_evaluation_naming_refusal, acceptance_evaluation_other_claim_named_since,
    acceptance_evaluation_root_change_locked, acceptance_evaluation_submission_root_refusal_locked,
    acceptance_evaluation_token_in_flight_context_locked, engram_evaluation_source_root,
    engram_source_root_display, engram_work_source_root_for_claim,
    engram_work_source_root_for_work,
};
use crate::host_reads::pinned_git_read::SOURCE_READ_TIMEOUT;
use crate::messages::session_message_count;
use crate::orchestrators::is_false;
use crate::output::encoding::Json;
use crate::persist::{PersistFence, PersistFenceError, PersistFenceTarget};
use crate::session::SessionRuntime;
#[cfg(test)]
use crate::session::TEST_PHASE_DEADLOCK_GUARD;
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{AppState, PersistRequest, StateInner};
use crate::turns::stamp_now;
use crate::wire::{
    AcceptanceEvaluationMode, AcceptanceEvaluationOpenWrite, AcceptanceEvaluationSubmission, Agent,
    ApiError, ApiErrorKind, CreateDelegationRequest, DelegationAcceptanceEvaluation,
    DelegationMode, DelegationRecord, DelegationResponse, DelegationStatus, DelegationWritePolicy,
    DurabilityPendingOperation, Project, public_delegation_status,
};
use crate::work_visualizer::{
    WorkReadTarget, validate_work_read_target, validated_work_lookup_path, work_host_reader,
};
use anyhow::Result;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path as FsPath;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_ACCEPTANCE_AFTER_RETIRED_REFERENCES: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_ACCEPTANCE_BEFORE_ATTEMPT_INSTALL: std::cell::RefCell<Option<Box<dyn FnOnce(bool)>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_ACCEPTANCE_AFTER_OFFER_DURABLE_ACK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn acceptance_test_before_attempt_install(reused: bool) {
    TEST_ACCEPTANCE_BEFORE_ATTEMPT_INSTALL.with(|slot| {
        let step = slot.borrow_mut().take();
        if let Some(step) = step {
            step(reused);
        }
    });
}

#[cfg(test)]
pub(crate) fn acceptance_test_after_offer_durable_ack() {
    TEST_ACCEPTANCE_AFTER_OFFER_DURABLE_ACK.with(|slot| {
        let step = slot.borrow_mut().take();
        if let Some(step) = step {
            step();
        }
    });
}

pub(crate) const TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME: &str = "termal_evaluate_acceptance";
pub(crate) const TERMAL_EVALUATE_ACCEPTANCE_TOOL_DESCRIPTION: &str = "Ask TermAl to produce the acceptance evaluation an Engram task needs before it can be completed. Call this when the tracker refuses completion for a missing acceptance evaluation, or before `done` on a task that has acceptance criteria. Supply reuseDelegationId to explicitly prefer a previous eligible evaluator; omission preserves fresh spawning. Reuse permits at most three host-issued attempt keys and requires settled prior submission and brief delivery. Supply the task's workRef; agent (Claude or Codex) and model override the project's evaluator defaults. Supplying model requires an explicit agent; otherwise the request is refused before any tracker read. Without an agent default, a Claude/Codex parent prefers the other ready, nonblocking vendor, otherwise its own vendor. Other parents prefer ready, nonblocking Codex, then Claude, and fall back to Codex when neither is ready. TermAl reads the task and the project policy, selects the evaluation mode, and for an independent evaluation spawns a read-only evaluator child that records its verdicts in the tracker under its own identity: wait for it with termal_resume_after_delegations, then read the status or result for what was recorded. One evaluator runs per task: a request made while one is running is refused and names that delegation and its parent session, so wait on it or ask that session. For an undeclared same_session evaluation nothing is spawned and the returned brief tells you how to record it yourself. A complete owner source identity requires a persisted child attempt: a saved same_session preference falls back to another policy-admitted mode. A task pin or a same_session-only policy instead receives a refusal naming the required unpin or policy change.";
pub(crate) const TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME: &str =
    "termal_submit_acceptance_evaluation";
pub(crate) const TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_QUALIFIED_TOOL_NAME: &str =
    "mcp__termal-delegation__termal_submit_acceptance_evaluation";
pub(crate) const TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION: &str = "Record this evaluator's acceptance verdicts in the tracker. TermAl derives the task, evaluation mode, bases, identity, model and attempt key; supply exactly one verdict per acceptance criterion, by its number. A pass must cite at least one evidence locator from your brief. The tool is TermAl control plane, not a workspace mutation: `writePolicy: readOnly` does not prohibit it. A definitive refusal ends that attempt. Only acceptance_evaluation_resubmit supplies a refreshed host brief: judge every criterion afresh and echo its new attemptKey. A refusal whose answer names records the tracker admits instead allows one re-submission under the same attemptKey, citing for each criterion it names only the records named for it; any further refusal is final. Other refusals must be reported to the parent. When the answer says the write outcome is unknown, submit exactly the same verdicts again: the tracker replays them, and changed verdicts are refused because only a receipt resolves it. If the answer says nothing was sent, submit again. If it says a submission is already in progress, let that one answer, then submit the same verdicts again. If a refusal begins \"authority transition in flight\", nothing was recorded and the attempt is still open: wait the seconds it names and submit exactly the same verdicts again, at most three more times; if it is still refused, finish and report that last refusal verbatim. No other refusal is retried this way. If a refusal adds that an earlier send's outcome is unknown, do not change the verdicts: finish and report that, and the parent reads the task. If a refusal says the worktree changed while it was evaluated, do not submit again: finish and report it, because only the parent can request a new evaluation. Once an evaluation is recorded, further submissions are refused.";

pub(crate) const ACCEPTANCE_EVALUATION_READER_LABEL: &str = "acceptance-evaluation reader";
pub(crate) const ACCEPTANCE_EVALUATION_SUBMIT_LABEL: &str = "acceptance-evaluation submission";
// `control-policy show` reads the policy head only (milliseconds); `doctor`
// carries the same key but audits the whole store first, over a minute on a
// large one, so it is never the per-request read. The admitted set only spares
// a wasted spawn: the tracker enforces the policy when the evaluation is
// recorded. So a failed read (an older binary has no `show`) means "unknown",
// never a refusal. The ordinary minute-long operation window diagnoses
// a slow read after ten seconds without interrupting it.
pub(crate) const ACCEPTANCE_EVALUATION_POLICY_READ_TIMEOUT: Duration = ENGRAM_MIN_CALL_TIMEOUT;
pub(crate) const ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR: &str = "the project's tracker store changed since this evaluation was requested; request a new evaluation";

fn require_acceptance_disposition_reader(
    current: &WorkReadTarget,
    recorded: Option<&WorkReadTarget>,
) -> Result<(), ApiError> {
    if let Some(recorded) = recorded {
        if current.store != recorded.store {
            return Err(ApiError::conflict(
                ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR,
            ));
        }
        if current != recorded {
            return Err(ApiError::conflict(
                "check disposition source authority changed",
            ));
        }
    }
    Ok(())
}

/// Lock retry and its delay spend the same absolute operation budget.
fn acceptance_evaluation_call_worst_case(timeout: Duration) -> Duration {
    timeout
}
// Optional notes and assessment continuations share two operation windows of
// actual I/O time. Before each call, one complete window and the mandatory
// tail must fit. Fast pages can share the phase; an issued call is never cut.
const ACCEPTANCE_OPTIONAL_EVIDENCE_BUDGET: Duration = ENGRAM_MIN_CALL_TIMEOUT.saturating_mul(2);

/// Closing show/core, requested-claim maintenance (one admission window plus
/// one issued overrun), policy and source capture keep independent funding.
/// Committed-input preflight retains its existing remaining-request deadline.
/// Its version process has a separate finite window; source stages retain
/// their existing deadlines.
fn acceptance_evaluation_closing_budget() -> Duration {
    ENGRAM_WORK_BINDING_COMMAND_TIMEOUT * 2
        + ENGRAM_MIN_CALL_TIMEOUT * 2
        + ACCEPTANCE_EVALUATION_POLICY_READ_TIMEOUT
        + ENGRAM_SOURCE_METADATA_BUDGET.max(SOURCE_READ_TIMEOUT)
}

/// The bounded mandatory evidence phase may admit one last full call near
/// its deadline. That reply is kept; no subsequent unfunded read is issued.
pub(crate) fn acceptance_evaluation_evidence_budget() -> Duration {
    ACCEPTANCE_CRITERION_EVIDENCE_READ_BUDGET + ENGRAM_MIN_CALL_TIMEOUT
}

/// Request-owned optional admission, shared by notes and assessments. Only
/// tracker I/O spends this quota; mandatory reads do not consume it.
struct AcceptanceOptionalEvidenceBudget(std::cell::Cell<Duration>);

impl AcceptanceOptionalEvidenceBudget {
    fn read(
        &self,
        deadline: std::time::Instant,
        tail: Duration,
        now: &impl Fn() -> std::time::Instant,
        call: impl FnOnce(Duration) -> Result<Value, EngramTransportError>,
    ) -> Option<Result<Value, EngramTransportError>> {
        let started = now();
        if self.0.get() < ENGRAM_MIN_CALL_TIMEOUT
            || deadline.saturating_duration_since(started) < ENGRAM_MIN_CALL_TIMEOUT + tail
        {
            return None;
        }
        let result = call(ENGRAM_MIN_CALL_TIMEOUT);
        self.0.set(
            self.0
                .get()
                .saturating_sub(now().saturating_duration_since(started)),
        );
        Some(result)
    }
}

/// Preliminary recovery has one admission window plus one issued overrun.
/// Opening core/show and held/full each fund two calls. Optional I/O and the
/// mandatory evidence phase are separate, followed by the closing tail.
/// The bridge derives its allowance from this owner and adds spawn/delivery.
pub(crate) fn acceptance_evaluation_request_tracker_budget() -> Duration {
    ACCEPTANCE_CRITERION_EVIDENCE_READ_BUDGET
        + ENGRAM_MIN_CALL_TIMEOUT
        + ENGRAM_WORK_BINDING_COMMAND_TIMEOUT * 4
        + ACCEPTANCE_OPTIONAL_EVIDENCE_BUDGET
        + acceptance_evaluation_evidence_budget()
        + acceptance_evaluation_closing_budget()
}

/// The existing clean-source preflight can admit metadata and then an
/// observation near an enclosing deadline. Both keep their source window,
/// followed by the request's independently funded final capture.
/// Clients wait out those issued stages even if the server then refuses the
/// expired request. This does not give preflight its own admission phase.
pub(crate) fn acceptance_evaluation_request_overrun_budget() -> Duration {
    ENGRAM_SOURCE_PROCESS_BUDGET * 2 + ENGRAM_SOURCE_METADATA_BUDGET
}

/// Said when a request could not take the content revision of the worktree
/// the evaluation reads, so that the requester learns it before a void does.
pub(crate) const ACCEPTANCE_EVALUATION_UNMEASURED_SOURCE_NOTICE: &str = "The host could not take the \
     content revision of the worktree this evaluation reads, so the evaluation declares no source \
     fingerprint: any source change reported on the run after it voids it.";

/// At most this many threads of one host capture acceptance source identities
/// at once, abandoned ones included. Past it a request declares
/// nothing rather than start another thread, so a worktree whose reads stall
/// cannot pile up threads one request at a time.
pub(crate) const ACCEPTANCE_SOURCE_CAPTURE_LIMIT: usize = 4;

/// The notices of one request answer as one text, or none.
fn acceptance_evaluation_notices<const N: usize>(notices: [Option<String>; N]) -> Option<String> {
    let joined = notices.into_iter().flatten().collect::<Vec<_>>().join(" ");
    (!joined.is_empty()).then_some(joined)
}

/// Mandatory work after optional notes: held/full, the bounded evidence
/// phase including its last admitted call, and the independent closing tail.
pub(crate) fn acceptance_evaluation_paging_reserve() -> Duration {
    ENGRAM_WORK_BINDING_COMMAND_TIMEOUT * 2
        + acceptance_evaluation_evidence_budget()
        + acceptance_evaluation_closing_budget()
}

/// How long a submission waits for the writer to acknowledge one state.
#[cfg(not(test))]
pub(crate) const ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT: Duration = Duration::from_secs(5);
// Tests step a writer by hand under full-suite load, so there the limit only
// diagnoses a deadlock, as every other fixture wait does.
#[cfg(test)]
pub(crate) const ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT: Duration = TEST_PHASE_DEADLOCK_GUARD;
/// How often a waiting submission looks whether the record it asked about is
/// still the record there is.
const ACCEPTANCE_EVALUATION_PERSIST_ACK_RECHECK: Duration = Duration::from_millis(250);
/// How many records one acknowledgement may ask about within its deadline.
const ACCEPTANCE_EVALUATION_PERSIST_ACK_ATTEMPTS: usize = 3;

/// Sequential allowances beyond the ordinary request, derived from each
/// branch. An unknown outcome permits one identical resend, with pending and
/// outcome ACKs. A confirmed resubmit instead needs five distinct ACKs
/// (pending, refusal, prior target, new target, offered brief) and canonical
/// preparation. The branches share the source-capture allowance; they never
/// run together. Each stage keeps its own existing deadline.
pub(crate) fn acceptance_evaluation_submit_budget() -> Duration {
    let call = acceptance_evaluation_call_worst_case(ENGRAM_WORK_BINDING_COMMAND_TIMEOUT);
    let ordinary = call * 2
        + ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT * 2
        + SOURCE_READ_TIMEOUT.max(ENGRAM_SOURCE_METADATA_BUDGET + ENGRAM_SOURCE_PROCESS_BUDGET);
    let refresh = call
        + ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT * 5
        + SOURCE_READ_TIMEOUT.max(ENGRAM_SOURCE_METADATA_BUDGET + ENGRAM_SOURCE_PROCESS_BUDGET)
        + acceptance_evaluation_request_tracker_budget()
        + acceptance_evaluation_request_overrun_budget();
    ordinary.max(refresh)
}

pub(crate) fn acceptance_evaluation_request_tool_definition() -> Value {
    json!({
        "name": TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
        "description": TERMAL_EVALUATE_ACCEPTANCE_TOOL_DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["workRef"],
            "properties": {
                "workRef": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_ACCEPTANCE_EVALUATION_WORK_REF_CHARS,
                    "description": "The tracker's reference for the task whose acceptance criteria need an evaluation, for example its short ref."
                },
                "reuseDelegationId": { "type": "string", "minLength": 1, "description": "Explicit preference for a previous Evaluator of this parent and item. Busy or unsettled responsibility refuses replacement; settled ineligibility selects a fresh evaluator with a reason." },
                "agent": {
                    "type": "string",
                    "enum": ["Codex", "Claude"],
                    "description": "Evaluator agent. Overrides the project default. Auto prefers the other ready Claude/Codex vendor, otherwise the caller's supported vendor; other parents prefer ready Codex, then Claude. Auto skips vendors with an authoritative terminal usage-limit refusal observed in the last five minutes; a later correlated success clears that observation. Explicit, reuse and project choices are unchanged. Auto discloses a skipped vendor, or refuses without spawning when no alternative is ready, naming when the earliest observed window ends. Nothing retries automatically."
                },
                "model": { "type": "string", "description": "Evaluator model override. Requires an explicit agent so Auto cannot send a vendor-specific model to another vendor." },
                "retiredCheckDispositions": {
                    "type": "array",
                    "description": "Exclude exact acknowledged checks on retired roots from admission on this claim. Include all run IDs listed by registered_check_root_rebound. For registered_check_same_path_holder_required, ask the current holder to request evaluation with a confirmed binding. Each reason is recorded under your identity before the fresh evidence cut. Acknowledged exclusions carry to later requests on the same claim. The attributed note records the exclusion and any available result. The result is recorded as unknown when the original artifact is unavailable. Exclusions grant no verification credit. Current-root checks cannot be excluded. New dispositions require a fresh request without reuseDelegationId.",
                    "items": {"type": "object", "additionalProperties": false, "required": ["runId", "reason"],
                        "properties": {"runId": {"type": "string", "minLength": 1, "maxLength": 256},
                            "reason": {"type": "string", "minLength": 1, "maxLength": 1024}}}
                },
                "rejectedCheckDisposition": {
                    "type": "object", "additionalProperties": false, "required": ["runId", "reason"],
                    "description": "Disclose the newest applicable passing run on the current clean named root when the host holds Engram's terminal verification rejection. Context only; never verification credit or satisfaction of a bound criterion. Applies only to this explicit fresh evaluation request, without reuseDelegationId.",
                    "properties": {"runId": {"type": "string", "minLength": 1, "maxLength": 256},
                        "reason": {"type": "string", "minLength": 1, "maxLength": 1024}}
                },
                "criterionEvidence": {
                    "type": "array", "maxItems": MAX_ACCEPTANCE_SELECTED_RECORDS,
                    "description": "Explicit criterion-to-evidence associations. TermAl reads these records whole even outside the newest notes window; this is discovery, not a claim that they satisfy the criterion.",
                    "items": {"type": "object", "additionalProperties": false, "required": ["criterion", "locators"],
                        "properties": {"criterion": {"type": "integer", "minimum": 1},
                            "locators": {"type": "array", "minItems": 1, "maxItems": MAX_ACCEPTANCE_SELECTED_RECORDS,
                                "items": {"type": "string", "pattern": "^([a-f0-9]{32}|[a-f0-9]{64})$"}}}}
                }
            }
        }
    })
}

pub(crate) fn acceptance_evaluation_submit_tool_definition() -> Value {
    json!({
        "name": TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
        "description": TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION,
        "annotations": {
            "title": "Submit acceptance evaluation",
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        },
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["schemaVersion", "verdicts"],
            "properties": {
                "schemaVersion": {
                    "type": "integer",
                    "const": ACCEPTANCE_EVALUATION_SUBMISSION_SCHEMA_VERSION
                },
                "attemptKey": { "type": "string", "description": "Exact host-issued key from your current brief; required for newly spawned evaluators." },
                "verdicts": {
                    "type": "array",
                    "minItems": 1,
                    "description": "Exactly one entry per acceptance criterion.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["criterion", "verdict", "rationale"],
                        "properties": {
                            "criterion": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "The criterion's number in your brief."
                            },
                            "verdict": {
                                "type": "string",
                                "enum": ["pass", "fail", "insufficient-evidence", "needs-human"]
                            },
                            "basis": {
                                "type": "string",
                                "enum": ["observed", "asserted", "judgment", "human-required"],
                                "description": "Defaults to judgment. A pass on a criterion your brief marks as bound must use observed; observed cites only verification records that passed."
                            },
                            "rationale": {
                                "type": "string",
                                "minLength": 1,
                                "maxLength": MAX_ACCEPTANCE_EVALUATION_RATIONALE_CHARS,
                                "description": "One line: what you checked and what you found (stays within the 2000-character limit including the host attempt prefix)."
                            },
                            "evidence": {
                                "type": "array",
                                "maxItems": MAX_ACCEPTANCE_EVALUATION_EVIDENCE_PER_CRITERION,
                                "items": { "type": "string", "pattern": "^[a-f0-9]{8,64}$" },
                                "description": "Evidence locators from your brief. A pass needs at least one. With basis observed, cite only records marked `verification <kind> passed` (of the bound kind, for a bound criterion) and nothing else; notes and gates go with judgment."
                            }
                        }
                    }
                }
            }
        }
    })
}

static ACCEPTANCE_EVALUATION_REQUEST_PERMITS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));
pub(crate) const ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY: usize = 2;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RequestAcceptanceEvaluationRequest {
    pub(crate) work_ref: String,
    #[serde(default)]
    pub(crate) reuse_delegation_id: Option<String>,
    #[serde(default)]
    pub(crate) agent: Option<Agent>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) criterion_evidence: Vec<AcceptanceCriterionEvidenceRequest>,
    #[serde(default)]
    pub(crate) retired_check_dispositions: Vec<AcceptanceRetiredCheckRequest>,
    #[serde(default)]
    pub(crate) rejected_check_disposition: Option<AcceptanceRetiredCheckRequest>,
}

#[derive(Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub(crate) enum AcceptanceEvaluationRequestResponse {
    /// The ordinary delegation creation response plus what was selected.
    Spawned {
        #[serde(flatten)]
        delegation: DelegationResponse,
        mode: AcceptanceEvaluationMode,
        work_ref: String,
        /// An earlier evaluator of the same task ended with an open write.
        #[serde(skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
        evidence_omissions: Value,
        criterion_evidence: Vec<AcceptanceCriterionEvidence>,
        /// The indexed verification records' obligation assessments, and
        /// whether the brief carries each (`acceptance/evidence_selection/obligation_assessment.rs`).
        obligation_assessments: Vec<AcceptanceObligationAssessment>,
        reused: bool,
    },
    SameSession {
        mode: AcceptanceEvaluationMode,
        work_ref: String,
        acceptance_basis: i64,
        evidence_basis: i64,
        /// The content revision to declare as `source_fingerprint`; absent
        /// when it could not be taken.
        #[serde(skip_serializing_if = "Option::is_none")]
        source_fingerprint: Option<String>,
        brief: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
        evidence_omissions: Value,
        criterion_evidence: Vec<AcceptanceCriterionEvidence>,
        obligation_assessments: Vec<AcceptanceObligationAssessment>,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcceptanceEvaluationSubmitResponse {
    pub(crate) schema_version: u32,
    pub(crate) delegation_id: String,
    pub(crate) work_ref: String,
    pub(crate) mode: AcceptanceEvaluationMode,
    pub(crate) attempt_key: String,
    pub(crate) recorded_at: String,
    /// The tracker's raw receipt, which only this response carries: the
    /// record keeps a bounded extract. Text when it had to be cut.
    pub(crate) receipt: Value,
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) receipt_truncated: bool,
}

/// What an admitted submission runs against. The receipt is later stored only
/// on the delegation that still carries this exact attempt key.
#[derive(Clone, Debug)]
pub(crate) struct AcceptanceEvaluationSubmitAuthority {
    pub(crate) delegation_id: String,
    pub(crate) target: DelegationAcceptanceEvaluation,
}

/// What an admitted submission is to run, and against what.
pub(crate) struct AcceptanceEvaluationBegun {
    /// What an earlier request left open with these same verdicts: to be
    /// treated as an unknown first send of this request. `None` when this
    /// request entered from `none` and wrote `pending` itself.
    uncertain_at_entry: Option<String>,
    pub(crate) payload_digest: String,
    /// The argument list to run: this request's own, or the open write's.
    pub(crate) original: AcceptanceEvaluationOpenWrite,
}

// One locked authority boundary for both permission admission and execution.
pub(crate) fn acceptance_evaluation_submit_authority_locked(
    inner: &StateInner,
    child: &str,
) -> Result<AcceptanceEvaluationSubmitAuthority, ApiError> {
    let index = inner
        .find_delegation_index_by_child_session_id(child)
        .ok_or_else(|| {
            ApiError::conflict(
                "acceptance evaluation submission requires an active evaluator child",
            )
        })?;
    let delegation = &inner.delegations[index];
    let record = inner
        .find_session_index(child)
        .map(|i| &inner.sessions[i])
        .ok_or_else(|| ApiError::not_found("evaluator child no longer exists"))?;
    if delegation.mode != DelegationMode::Evaluator
        || delegation.status != DelegationStatus::Running
        || !matches!(delegation.write_policy, DelegationWritePolicy::ReadOnly)
        || record.hidden
        || !record.is_local_session()
        || record.session.parent_delegation_id.as_deref() != Some(delegation.id.as_str())
    {
        return Err(ApiError::conflict(
            "acceptance evaluation submission requires an active local read-only evaluator",
        ));
    }
    let target = delegation
        .acceptance_evaluation
        .as_deref()
        .ok_or_else(|| ApiError::conflict("this evaluator delegation has no evaluation target"))?;
    if target.mode == AcceptanceEvaluationMode::SubAgent {
        if target.parent_session.as_deref() != Some(delegation.parent_session_id.as_str())
            || target.execution_identity.as_deref() != Some(delegation.id.as_str())
            || delegation.parent_session_id == child
        {
            return Err(ApiError::conflict(
                "this sub_agent target lacks matching host-attested parent and execution identity; request a new evaluation",
            ));
        }
    } else if target.parent_session.is_some() || target.execution_identity.is_some() {
        return Err(ApiError::conflict(
            "this evaluation mode cannot carry sub_agent identity metadata; request a new evaluation",
        ));
    }
    // An open write still admits the child. Recorded in memory is not final
    // while its submit call holds the guard: let the narrowly scoped tool
    // reach execution's retryable in-progress response, never an agent prompt.
    if matches!(
        target.submission,
        AcceptanceEvaluationSubmission::Recorded { .. }
    ) && !inner
        .acceptance_evaluation_submissions_in_flight
        .contains_key(&delegation.id)
    {
        return Err(ApiError::conflict(
            ACCEPTANCE_EVALUATION_ALREADY_RECORDED_ERROR,
        ));
    }
    Ok(AcceptanceEvaluationSubmitAuthority {
        delegation_id: delegation.id.clone(),
        target: target.clone(),
    })
}

pub(crate) const ACCEPTANCE_EVALUATION_ALREADY_RECORDED_ERROR: &str =
    "this evaluator already recorded its evaluation; each attempt records exactly one";

/// The one submission an evaluator delegation may have in progress, from its
/// admission through the tracker run to the last durability acknowledgement.
/// A second one overlapping it could settle on what it saw at its own start
/// (`none` over the other's open write) or answer from a `recorded` the other
/// has not had acknowledged. Taken under the state lock by the admission that
/// creates it; released on every way out, a panic in the tracker runner
/// included. Must not be dropped while the state lock is held.
pub(crate) struct AcceptanceEvaluationSubmissionInFlight {
    pub(crate) state: AppState,
    pub(crate) delegation_id: String,
}

impl AcceptanceEvaluationSubmissionInFlight {
    /// `inner` is the locked state of `state`. `None` when the delegation
    /// already has a submission in progress.
    pub(crate) fn admit_locked(
        state: &AppState,
        inner: &mut StateInner,
        delegation_id: &str,
    ) -> Option<Self> {
        if inner
            .acceptance_evaluation_submissions_in_flight
            .contains_key(delegation_id)
        {
            return None;
        }
        inner
            .acceptance_evaluation_submissions_in_flight
            .insert(delegation_id.to_owned(), false);
        Some(Self {
            state: state.clone(),
            delegation_id: delegation_id.to_owned(),
        })
    }
}

impl Drop for AcceptanceEvaluationSubmissionInFlight {
    fn drop(&mut self) {
        // A poisoned lock must not keep the evaluator locked out for good.
        let (mut inner, poisoned) = match self.state.inner.lock() {
            Ok(inner) => (inner, false),
            Err(error) => (error.into_inner(), true),
        };
        let refresh_deferred = inner
            .acceptance_evaluation_submissions_in_flight
            .remove(&self.delegation_id)
            .unwrap_or(false);
        let delegation = inner.find_delegation_index(&self.delegation_id).map(|i| {
            let delegation = &inner.delegations[i];
            (
                delegation.child_session_id.clone(),
                delegation.parent_session_id.clone(),
            )
        });
        // Leaving the in-progress set may let a persistence pass trim a
        // finished parent whose card the refresh below rewrites after this
        // lock is released: keep its window until then. Releasing the pin
        // wakes that pass's recheck.
        let _parent_window_pin = delegation
            .as_ref()
            .filter(|_| !poisoned)
            .map(|(_, parent)| {
                self.state
                    .pin_cold_session_window_locked(&mut inner, parent)
            });
        let child = delegation.map(|(child, _)| child);
        drop(inner);
        // Never hold the state lock across lifecycle settlement or provider
        // cleanup. Preserve the poison-recovery guarantee of this guard.
        if poisoned {
            return;
        }
        if let Some(child) = child {
            if refresh_deferred
                && self
                    .state
                    .refresh_delegation_for_child_session(&child)
                    .is_err()
            {
                eprintln!("acceptance evaluator lifecycle refresh failed after submission settled");
            }
            self.state.refresh_acceptance_evaluation_card(&child);
        }
    }
}

/// The requested claim governs evaluator authority independently of the
/// parent's control binding. Another claim's uncertainty cannot redirect it.
pub(crate) fn acceptance_evaluation_claim_unconfirmed_locked(
    inner: &StateInner,
    parent_session_id: &str,
    store: &EngramAuthorityStoreKey,
    claim: Option<&AcceptanceEvaluationSourceClaim>,
) -> bool {
    let Some(claim) = claim else {
        return false;
    };
    if engram_authority_work_unresolved(inner, store, &claim.work_id) {
        return true;
    }
    let journal = engram_root_journal(&inner.engram_named_root_journal, store, &claim.claim_id);
    if journal.is_some_and(|journal| {
        journal.requires_reconciliation()
            || journal.retirement == Some(EngramRootRetirement::Displaced)
    }) {
        return true;
    }
    let bound_requested_claim = inner
        .find_session_index(parent_session_id)
        .and_then(|index| inner.sessions[index].engram.work_binding.as_ref())
        .is_some_and(|binding| {
            binding.work_id == claim.work_id && binding.claim_id == claim.claim_id
        });
    if bound_requested_claim {
        return engram_root_capture_locked(inner, parent_session_id)
            == EngramRootCapture::Unconfirmed;
    }
    let confirmed = journal
        .filter(|journal| !journal.obsolete)
        .and_then(|journal| journal.confirmed.as_ref());
    match engram_work_source_root_for_claim(
        &inner.engram_work_source_roots,
        store,
        &claim.work_id,
        &claim.claim_id,
    ) {
        Some(selected) => !confirmed.is_some_and(|(event, receipt)| {
            event.kind == EngramNamedRootKind::Bound
                && event.root.same_name(selected)
                && event.matches_receipt(receipt)
        }),
        // An acknowledged bound root without its local selection cannot
        // silently become a workdir evaluation for another held claim.
        None => confirmed.is_some_and(|(event, _)| event.kind == EngramNamedRootKind::Bound),
    }
}

/// Runs under the lock that creates the evaluator delegation, so neither a
/// settings change during the off-lock reads nor a second concurrent request
/// can slip between this check and the spawn.
pub(crate) fn acceptance_evaluation_spawn_admission_locked(
    inner: &StateInner,
    parent_session_id: &str,
    seed: &AcceptanceEvaluationTargetSeed,
) -> Result<(), ApiError> {
    acceptance_evaluation_target_admission_locked(inner, parent_session_id, seed, None)
}

pub(crate) fn acceptance_evaluation_target_admission_locked(
    inner: &StateInner,
    parent_session_id: &str,
    seed: &AcceptanceEvaluationTargetSeed,
    except: Option<&str>,
) -> Result<(), ApiError> {
    let current = acceptance_evaluation_host_target_locked(inner, parent_session_id)?;
    if current.store != seed.store {
        return Err(ApiError::conflict(
            ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR,
        ));
    }
    match &seed.naming_history {
        None => {
            return Err(ApiError::conflict(
                "the work's naming history changed or is unavailable: the request carried no \
                 naming token; request a fresh acceptance evaluation",
            ));
        }
        Some(token) => {
            if let Some(change) = engram_work_naming_change(inner, &seed.store, token) {
                return Err(acceptance_evaluation_naming_refusal(
                    "the work's naming history changed or is unavailable",
                    change,
                    acceptance_evaluation_token_in_flight_context_locked(inner, &seed.store, token)
                        .as_ref(),
                ));
            }
        }
    }
    // The root was looked up before the fingerprint was taken off the lock;
    // a rename, a clear or a first name since then would leave the evaluator
    // judging a tree the work is no longer (or not yet) measured in.
    let claim = seed
        .source_root
        .as_ref()
        .map(|root| AcceptanceEvaluationSourceClaim {
            work_id: root.work_id.clone(),
            claim_id: root.claim_id.clone(),
            named_generation_at_request: None,
        });
    let root_now = engram_evaluation_source_root(
        &inner.engram_work_source_roots,
        &seed.store,
        claim.as_ref().or(seed.source_claim.as_ref()),
        &seed.work_ref,
        seed.work_id.as_deref(),
    );
    // With no root at the request, a first name for the claim it was made
    // under counts even if the parent has bound another claim, or none,
    // since: the first submission would be refused on that claim.
    let named_since = seed.source_root.is_none()
        && seed.source_claim.as_ref().is_some_and(|claim| {
            acceptance_evaluation_claim_named_since(
                &inner.engram_work_source_roots,
                &seed.store,
                claim,
                &seed.work_ref,
            )
        });
    let displaced = seed.source_claim.as_ref().is_some_and(|claim| {
        acceptance_evaluation_other_claim_named_since(inner, &seed.store, claim)
    });
    if root_now != seed.source_root || named_since || displaced {
        return Err(ApiError::conflict(
            "the work's source root changed while this evaluation was being requested, so its \
             fingerprint may not describe the tree the work is measured in; request the \
             evaluation again",
        ));
    }
    if acceptance_evaluation_claim_unconfirmed_locked(
        inner,
        parent_session_id,
        &seed.store,
        claim.as_ref().or(seed.source_claim.as_ref()),
    ) {
        return Err(ApiError::conflict(
            "the requested claim's named-root binding became unconfirmed while the evaluator was being requested",
        ));
    }
    refuse_second_active_acceptance_evaluator_locked(inner, &seed.store, &seed.work_ref, except)
}

/// Each evaluator has its own attempt key, so the tracker cannot tell a second
/// one judging the same task from a new intent: the host allows one queued,
/// running or held evaluator per store and work ref. Every way to make an
/// evaluator active takes this check under the lock that makes it so.
pub(crate) fn refuse_second_active_acceptance_evaluator_locked(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    work_ref: &str,
    except_delegation_id: Option<&str>,
) -> Result<(), ApiError> {
    let active = inner.delegations.iter().find(|delegation| {
        delegation.mode == DelegationMode::Evaluator
            && Some(delegation.id.as_str()) != except_delegation_id
            && matches!(
                delegation.status,
                DelegationStatus::Queued | DelegationStatus::Running | DelegationStatus::Held
            )
            && delegation
                .acceptance_evaluation
                .as_ref()
                .is_some_and(|target| {
                    target.judges(store, work_ref)
                        && !acceptance_evidence_unfinished(target)
                            .is_some_and(|r| r.persistence_confirmed)
                })
    });
    let Some(active) = active else {
        return Ok(());
    };
    if public_delegation_status(active) == DelegationStatus::Held {
        return Err(ApiError::conflict(format!(
            "an acceptance evaluation of `{}` is held: delegation `{}`, requested by session `{}`. Have session `{}` resolve or cancel that hold first (termal_resume_session / termal_cancel_session); do not start another",
            acceptance_brief_text(work_ref, MAX_ACCEPTANCE_BRIEF_LABEL_CHARS),
            active.id,
            active.parent_session_id,
            active.parent_session_id
        )));
    }
    Err(ApiError::conflict(format!(
        "an acceptance evaluation of `{}` is already running: delegation `{}`, requested by session `{}`. Wait for that delegation or ask that session; do not start another",
        acceptance_brief_text(work_ref, MAX_ACCEPTANCE_BRIEF_LABEL_CHARS),
        active.id,
        active.parent_session_id
    )))
}

/// A follow-up rearms a finished delegation, which for an evaluator is a
/// second way to get an active one. No-op for every other delegation.
pub(crate) fn acceptance_evaluation_followup_admission_locked(
    inner: &StateInner,
    delegation: &DelegationRecord,
) -> Result<(), ApiError> {
    let host = inner
        .delegation_followup_admissions
        .get(&delegation.id)
        .is_some_and(|r| r.host_acceptance_attempt);
    acceptance_evaluation_followup_admission_with_origin_locked(inner, delegation, host)
}

pub(crate) fn acceptance_evaluation_followup_admission_with_origin_locked(
    inner: &StateInner,
    delegation: &DelegationRecord,
    host: bool,
) -> Result<(), ApiError> {
    if delegation.mode != DelegationMode::Evaluator {
        return Ok(());
    }
    if delegation
        .acceptance_evaluation
        .as_ref()
        .is_some_and(|target| acceptance_evidence_unfinished(target).is_some())
    {
        return Err(ApiError::conflict(
            "this evaluator ended its evidence read unfinished; request a fresh evaluation instead of rearming it",
        ));
    }
    let Some((target, store)) = delegation
        .acceptance_evaluation
        .as_ref()
        .and_then(|target| Some((target, target.store.as_ref()?)))
    else {
        return Ok(());
    };
    if !host
        && target
            .attempt_history
            .as_ref()
            .is_some_and(|h| h.evidence_recovery_enabled)
        && !inner
            .acceptance_evidence_recovery
            .contains_key(&target.attempt_key)
        && matches!(target.submission, AcceptanceEvaluationSubmission::None)
    {
        return Err(ApiError::conflict(
            "this evaluator no longer has retained evidence recovery state; request a fresh evaluation instead of rearming the same attempt",
        ));
    }
    if !host
        && target
            .attempt_history
            .as_ref()
            .and_then(|h| h.prepared_brief.as_ref())
            .is_some()
    {
        return Err(ApiError::conflict(
            "a host-authored evaluator brief remains unsettled; requester follow-up cannot replace it",
        ));
    }
    refuse_second_active_acceptance_evaluator_locked(
        inner,
        store,
        &target.work_ref,
        Some(&delegation.id),
    )
}

/// A finished evaluator whose write is still open does not block a new one,
/// but the requester must know the tracker may already hold its verdict.
pub(crate) fn acceptance_evaluation_open_write_notice_locked(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    work_ref: &str,
    except_delegation_id: Option<&str>,
) -> Option<String> {
    let earlier = inner.delegations.iter().find(|delegation| {
        delegation.mode == DelegationMode::Evaluator
            && Some(delegation.id.as_str()) != except_delegation_id
            && delegation
                .acceptance_evaluation
                .as_ref()
                .is_some_and(|target| {
                    target.judges(store, work_ref)
                        && acceptance_evaluation_has_unknown_write(target)
                })
    })?;
    Some(format!(
        "An earlier evaluator of this task (delegation `{}`) ended with its write outcome unknown: the tracker may already hold its verdict. Read the task before relying on this evaluation alone.",
        earlier.id
    ))
}

impl DelegationAcceptanceEvaluation {
    /// The same task in the same tracker store.
    pub(crate) fn judges(&self, store: &EngramAuthorityStoreKey, work_ref: &str) -> bool {
        self.work_ref == work_ref && self.store.as_ref() == Some(store)
    }
}

/// The Work view's host connection for `session`'s project: the operator-
/// validated binary, home, declaration and store, with the host reader's
/// identity. Reads under it never register a tracker session.
pub(crate) fn acceptance_evaluation_host_target_locked(
    inner: &StateInner,
    session_id: &str,
) -> Result<WorkReadTarget, ApiError> {
    let project = acceptance_evaluation_project_locked(inner, session_id)?;
    work_host_reader(inner, project).map_err(ApiError::conflict)
}

pub(crate) fn acceptance_evaluation_project_locked<'a>(
    inner: &'a StateInner,
    session_id: &str,
) -> Result<&'a Project, ApiError> {
    engram_project_for_session_locked(inner, session_id).ok_or_else(|| {
        ApiError::conflict(
            "this session has no project; Engram is configured per project, so there is no tracker to evaluate against",
        )
    })
}

pub(crate) fn acceptance_evaluation_transport_error(
    operation: &str,
    error: EngramTransportError,
) -> ApiError {
    ApiError::bad_gateway(format!("{operation}: {error}"))
}

// Conservative Windows command-line bound, as the Work reader applies it.
pub(crate) fn validate_acceptance_evaluation_command_size(
    connection: &EngramConnectionConfig,
    args: &[String],
) -> Result<(), ApiError> {
    let fixed = [
        connection.binary_path.to_string_lossy().into_owned(),
        connection.project_file.to_string_lossy().into_owned(),
        connection.home.to_string_lossy().into_owned(),
    ];
    let units: usize = fixed
        .iter()
        .chain(args)
        .map(|arg| 2 * arg.encode_utf16().count() + 3)
        .sum();
    if units > 30_000 {
        return Err(ApiError::bad_request(
            "the evaluation is too large for one submission; shorten the rationales",
        ));
    }
    Ok(())
}

pub(crate) fn run_acceptance_evaluation_read(
    connection: &EngramConnectionConfig,
    args: &[String],
    timeout: Duration,
    host_workdir: &FsPath,
) -> std::result::Result<Value, EngramTransportError> {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    if is_acceptance_selected_note_read(&args) {
        // Exact selected-record refusals carry a structured code on stderr.
        // Retain the exit observation before the generic JSON reader erases it.
        let output = run_engram_cli_command_with_lock_retry(
            connection,
            &args,
            timeout,
            ACCEPTANCE_EVALUATION_READER_LABEL,
            host_workdir,
        )?;
        return decode_acceptance_selected_cli_output(output);
    }
    run_engram_json_command_with_lock_retry(
        connection,
        &args,
        timeout,
        ACCEPTANCE_EVALUATION_READER_LABEL,
        host_workdir,
    )
}

// A locked store is retried once: the attempt key makes a resend a replay.
pub(crate) fn run_acceptance_evaluation_submit(
    connection: &EngramConnectionConfig,
    args: &[String],
    timeout: Duration,
    host_workdir: &FsPath,
) -> std::result::Result<EngramCliOutput, EngramTransportError> {
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_engram_cli_command_with_lock_retry(
        connection,
        &args,
        timeout,
        ACCEPTANCE_EVALUATION_SUBMIT_LABEL,
        host_workdir,
    )
}

impl AppState {
    pub(crate) fn request_acceptance_evaluation(
        &self,
        parent_session_id: &str,
        request: RequestAcceptanceEvaluationRequest,
    ) -> Result<AcceptanceEvaluationRequestResponse, ApiError> {
        let host_workdir = self.engram_host_launch_workdir();
        self.request_acceptance_evaluation_with_runner(
            parent_session_id,
            request,
            |connection, args, timeout| {
                run_acceptance_evaluation_read(connection, args, timeout, &host_workdir)
            },
        )
    }

    // Internal reader boundary for deterministic tests. It is not a
    // caller-controlled executable or API field.
    pub(crate) fn request_acceptance_evaluation_with_runner(
        &self,
        parent_session_id: &str,
        request: RequestAcceptanceEvaluationRequest,
        read: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<Value, EngramTransportError>,
    ) -> Result<AcceptanceEvaluationRequestResponse, ApiError> {
        self.request_acceptance_evaluation_until(
            parent_session_id,
            request,
            read,
            std::time::Instant::now() + acceptance_evaluation_request_tracker_budget(),
            std::time::Instant::now,
        )
    }

    // `deadline` bounds the tracker reads and `now` is the clock it is read
    // against; both are parameters so paging against a spent deadline is
    // tested without waiting.
    pub(crate) fn request_acceptance_evaluation_until(
        &self,
        parent_session_id: &str,
        request: RequestAcceptanceEvaluationRequest,
        read: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<Value, EngramTransportError>,
        deadline: std::time::Instant,
        now: impl Fn() -> std::time::Instant,
    ) -> Result<AcceptanceEvaluationRequestResponse, ApiError> {
        self.prepare_acceptance_evaluation_attempt_until(
            parent_session_id,
            request,
            read,
            deadline,
            now,
            false,
        )
    }

    // Candidate recovery is old-operation settlement, before an evidence cut.
    // Its preliminary identity read selects one work only; none of that read
    // is reused as the opening of the definitive canonical bracket below.
    fn recover_acceptance_request_candidate_until(
        &self,
        parent_session_id: &str,
        work_ref: &str,
        read: &impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<Value, EngramTransportError>,
        deadline: std::time::Instant,
        now: &impl Fn() -> std::time::Instant,
        recorded_reader: Option<&WorkReadTarget>,
    ) -> Result<(), ApiError> {
        let target = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_visible_session_index(parent_session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let target = acceptance_evaluation_host_target_locked(&inner, parent_session_id)?;
            require_acceptance_disposition_reader(&target, recorded_reader)?;
            if !inner.engram_work_naming_history.iter().any(|history| {
                history.store == target.store
                    && history.transition.as_ref().is_some_and(|transition| {
                        transition.phase == EngramAuthorityPhase::Candidate
                    })
            }) {
                return Ok(());
            }
            target
        };
        validate_work_read_target(&target)?;
        let connection = &target.connection;
        let mut args = vec![
            "work".to_owned(),
            "--actor-id".to_owned(),
            connection.actor_id.clone(),
            "--session-id".to_owned(),
            connection.session_id.clone(),
        ];
        if let Some(context) = &connection.actor_context {
            args.extend(["--actor-context".to_owned(), context.clone()]);
        }
        args.extend(["core", "inspect", work_ref, "--json"].map(str::to_owned));
        let preliminary = read(
            connection,
            &args,
            acceptance_criterion_evidence_read_timeout(deadline, now)?,
        )
        .map_err(|error| {
            acceptance_evaluation_transport_error(
                "engram work core inspect before candidate recovery",
                error,
            )
        })?;
        let identity = acceptance_core_identity(&preliminary)?.ok_or_else(|| {
            ApiError::conflict("canonical work identity is unavailable before candidate recovery")
        })?;
        if identity.work_ref != work_ref {
            return Err(ApiError::conflict(
                "core inspect resolved another work before candidate recovery",
            ));
        }
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if acceptance_evaluation_host_target_locked(&inner, parent_session_id)? != target {
                return Err(ApiError::conflict(
                    "the acceptance reader changed before candidate recovery",
                ));
            }
        }
        self.recover_engram_authority_candidate_until(&target.store, &identity.work_id, deadline)?;
        acceptance_criterion_evidence_read_timeout(deadline, now)?;
        let inner = self.inner.lock().expect("state mutex poisoned");
        if acceptance_evaluation_host_target_locked(&inner, parent_session_id)? != target {
            return Err(ApiError::conflict(
                "the acceptance reader changed during candidate recovery",
            ));
        }
        Ok(())
    }

    fn prepare_acceptance_evaluation_attempt_until(
        &self,
        parent_session_id: &str,
        request: RequestAcceptanceEvaluationRequest,
        read: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<Value, EngramTransportError>,
        deadline: std::time::Instant,
        now: impl Fn() -> std::time::Instant,
        automatic: bool,
    ) -> Result<AcceptanceEvaluationRequestResponse, ApiError> {
        validate_acceptance_check_requests(&request.retired_check_dispositions, "retired")?;
        if let Some(rejected) = &request.rejected_check_disposition {
            validate_acceptance_check_requests(std::slice::from_ref(rejected), "rejected")?;
            if request
                .retired_check_dispositions
                .iter()
                .any(|r| r.run_id == rejected.run_id)
            {
                return Err(ApiError::bad_request(
                    "a run cannot have both a retired and a rejected check disposition",
                ));
            }
        }
        if (!request.retired_check_dispositions.is_empty()
            || request.rejected_check_disposition.is_some())
            && (automatic || request.reuse_delegation_id.is_some())
        {
            return Err(ApiError::bad_request(
                "check dispositions require an explicit fresh evaluation request, without reuseDelegationId",
            ));
        }
        self.prepare_acceptance_evaluation_with_dispositions_until(
            parent_session_id,
            request,
            &read,
            deadline,
            &now,
            automatic,
            None,
        )
    }

    // Two phases only for an explicit disposition: validate and record its
    // audit note, then take a wholly fresh canonical evidence bracket. The
    // write never falls inside the judged evidence cut and is never retried.
    fn prepare_acceptance_evaluation_with_dispositions_until(
        &self,
        parent_session_id: &str,
        request: RequestAcceptanceEvaluationRequest,
        read: &impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> Result<Value, EngramTransportError>,
        deadline: std::time::Instant,
        now: &impl Fn() -> std::time::Instant,
        automatic: bool,
        recorded_dispositions: Option<(&WorkReadTarget, &RecordedAcceptanceCheckDispositions)>,
    ) -> Result<AcceptanceEvaluationRequestResponse, ApiError> {
        let reuse =
            self.reserve_acceptance_evaluation_reuse(parent_session_id, &request, automatic)?;
        if let Some(reservation) = reuse.as_ref() {
            if let Some(brief) = reservation
                .previous
                .acceptance_evaluation
                .as_ref()
                .and_then(|t| t.attempt_history.as_ref())
                .and_then(|h| h.prepared_brief.as_ref())
            {
                let authority = AcceptanceEvaluationSubmitAuthority {
                    delegation_id: reservation.previous.id.clone(),
                    target: reservation
                        .previous
                        .acceptance_evaluation
                        .as_deref()
                        .unwrap()
                        .clone(),
                };
                self.confirm_acceptance_evaluation_submission_durable(&authority, &reservation.previous)
                    .map_err(|e| ApiError::internal(format!("retained host brief remains withheld until its exact target is durable: {e}")))?;
                let delegation =
                    self.offer_acceptance_evaluation_brief(reservation, &brief.prompt)?;
                return Ok(AcceptanceEvaluationRequestResponse::Spawned {
                    delegation,
                    mode: authority.target.mode,
                    work_ref: authority.target.work_ref,
                    notice: Some(format!(
                        "The retained attempt was recovered without a new key or cut.\n{}",
                        brief.prompt
                    )),
                    evidence_omissions: serde_json::json!([]),
                    criterion_evidence: Vec::new(),
                    obligation_assessments: Vec::new(),
                    reused: true,
                });
            }
        }
        let work_ref = request.work_ref.trim().to_owned();
        validate_acceptance_evaluation_work_ref(&work_ref)?;
        validate_acceptance_criterion_evidence_request(&request.criterion_evidence)?;
        if request.model.is_some() && request.agent.is_none() {
            return Err(ApiError::bad_request(
                "An evaluator model override requires an explicit agent (Claude or Codex)",
            ));
        }
        // One allowance covers preliminary recovery as well as all definitive
        // reads. Recover at most the requested work's existing Candidate, never
        // prepare a replacement or refresh every history.
        let recovery_deadline = (now() + ACCEPTANCE_CRITERION_EVIDENCE_READ_BUDGET).min(deadline);
        let optional = AcceptanceOptionalEvidenceBudget(std::cell::Cell::new(
            ACCEPTANCE_OPTIONAL_EVIDENCE_BUDGET,
        ));
        let recorded_reader = recorded_dispositions.map(|(reader, _)| reader);
        self.recover_acceptance_request_candidate_until(
            parent_session_id,
            &work_ref,
            &read,
            recovery_deadline,
            &now,
            recorded_reader,
        )?;
        let (
            target,
            parent_workdir,
            parent_agent,
            defaults,
            held_connection,
            naming_snapshot,
            roots_snapshot,
        ) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(parent_session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let target = acceptance_evaluation_host_target_locked(&inner, parent_session_id)?;
            require_acceptance_disposition_reader(&target, recorded_reader)?;
            let mut held_connection = target.connection.clone();
            let record = &inner.sessions[index];
            let (actor_id, actor_context) =
                engram_runtime_actor_identity(&inner.preferences.engram.developer_name, record);
            held_connection.actor_id = actor_id;
            held_connection.actor_context = actor_context;
            held_connection.session_id = parent_session_id.to_owned();
            (
                target,
                inner.sessions[index].session.workdir.clone(),
                inner.sessions[index].session.agent,
                engram_project_for_session_locked(&inner, parent_session_id)
                    .and_then(|project| project.engram.as_ref())
                    .and_then(|settings| settings.acceptance_evaluation.clone())
                    .unwrap_or_default(),
                held_connection,
                inner
                    .engram_work_naming_history
                    .iter()
                    .map(|history| {
                        (
                            history.clone(),
                            engram_authority_work_unresolved(
                                &inner,
                                &history.store,
                                &history.work_id,
                            ),
                            // Each in-flight binding with what the last
                            // automatic pass attempt on its root did, if any.
                            inner
                                .engram_work_source_roots
                                .iter()
                                .filter(|root| {
                                    root.store == history.store && root.work_id == history.work_id
                                })
                                .filter_map(|root| EngramWorkNamingBound::of_entry(root, history))
                                .filter(|bound| {
                                    engram_work_authority_transition_in_flight(
                                        &inner,
                                        &history.store,
                                        &history.work_id,
                                        Some(bound),
                                    )
                                })
                                .map(|bound| {
                                    let context = acceptance_evaluation_in_flight_context_locked(
                                        &inner,
                                        &history.store,
                                        &history.work_id,
                                        &bound.claim_id,
                                    );
                                    (bound, context)
                                })
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>(),
                // The named roots as they stood with that history, so a token
                // taken before the history's first frontier names the binding
                // it was taken on.
                inner.engram_work_source_roots.clone(),
            )
        };
        // The ref is caller text: never hand it to a shell shim or to a store
        // other than the one the operator established.
        let lookup_path = validated_work_lookup_path(&target)?;
        let connection = &target.connection;
        let mut show_args = vec![
            "work".to_owned(),
            "--actor-id".to_owned(),
            connection.actor_id.clone(),
            "--session-id".to_owned(),
            connection.session_id.clone(),
        ];
        if let Some(actor_context) = connection.actor_context.as_ref() {
            show_args.extend(["--actor-context".to_owned(), actor_context.clone()]);
        }
        // Two reads: the CLI refuses `--full` together with the evidence
        // windows, and the windowed read clips long criteria.
        let mut core_args = show_args.clone();
        core_args.extend(["core", "inspect", work_ref.as_str(), "--json"].map(str::to_owned));
        let mut discovery =
            self.acceptance_evidence_discovery_target(parent_session_id, &target.store)?;
        // Identity brackets the complete request. Optional I/O cannot spend
        // the mandatory tail, and each issued read keeps its full window.
        let opening = read(
            connection,
            &core_args,
            acceptance_criterion_evidence_read_timeout(deadline, &now)?,
        );
        let opening = opening.map_err(|error| {
            if acceptance_core_inspect_unsupported(&error) {
                ApiError::conflict("canonical work identity and source authority are unavailable: Engram does not support core inspect")
            } else {
                acceptance_evaluation_transport_error("engram work core inspect", error)
            }
        })?;
        discovery.identity = Some(acceptance_core_identity(&opening)?.ok_or_else(||
            ApiError::conflict("canonical work identity and source authority are unavailable: core inspect supplied no canonical identity"))?);
        if discovery
            .identity
            .as_ref()
            .is_some_and(|identity| identity.work_ref != work_ref)
        {
            return Err(ApiError::conflict(
                "core inspect resolved another work; request a fresh acceptance evaluation",
            ));
        }
        let mut full_args = show_args.clone();
        show_args
            .extend(["show", work_ref.as_str(), "--notes", "--gates", "--json"].map(str::to_owned));
        full_args.extend(["show", work_ref.as_str(), "--full", "--json"].map(str::to_owned));
        let task_timeout = || acceptance_criterion_evidence_read_timeout(deadline, &now);
        let show = read(connection, &show_args, task_timeout()?);
        let mut show =
            show.map_err(|e| acceptance_evaluation_transport_error("engram work show", e))?;
        if show.get("acceptance_basis").is_none() || show.get("evidence_basis").is_none() {
            return Err(ApiError::conflict(format!(
                "`{work_ref}` reports no acceptance and evidence basis: the task has no active evaluated run or applicable acceptance contract"
            )));
        }
        let initial_basis = discovery
            .identity
            .as_ref()
            .map(|identity| acceptance_initial_evidence_basis(&show, identity))
            .transpose()?;
        let mut canonical_window = if discovery.target.is_some()
            && initial_basis.is_some()
            && show.get("notes_window").is_some()
        {
            let window = acceptance_notes_window(&show)?;
            if window.newer != 0 {
                return Err(ApiError::bad_gateway(
                    "engram work show: initial notes window is not the newest window",
                ));
            }
            Some(window)
        } else {
            None
        };
        let mut notes_cursors = BTreeSet::new();
        // Ordinary legacy paging can shorten the brief. Once canonical
        // identity is acquired, contradictory carriers and page failures abort.
        let mut older_pages = Vec::new();
        let mut collected = acceptance_evidence_page_len(&show);
        let mut after = acceptance_evidence_continuation(&show);
        let mut paging_stop = None;
        while let Some(token) = after.take() {
            notes_cursors.insert(token.clone());
            if older_pages.len() + 1 >= MAX_ACCEPTANCE_EVIDENCE_PAGES {
                paging_stop = Some("page_limit");
                break;
            }
            if collected >= MAX_ACCEPTANCE_BRIEF_EVIDENCE_ENTRIES {
                paging_stop = Some("entry_limit");
                break;
            }
            // Refused admission shortens the brief visibly; it never cuts
            // an issued call or spends the mandatory tail.
            let mut page_args = show_args.clone();
            let json_flag = page_args.pop();
            page_args.extend(["--after".to_owned(), token]);
            page_args.extend(json_flag);
            let Some(page) = optional.read(
                deadline,
                acceptance_evaluation_paging_reserve(),
                &now,
                |timeout| read(connection, &page_args, timeout),
            ) else {
                paging_stop = Some("time_budget");
                break;
            };
            match page {
                Ok(page) => {
                    if canonical_window.is_some() {
                        let identity = discovery.identity.as_ref().expect("captured core identity");
                        canonical_window = Some(acceptance_compact_notes_carrier(
                            &page,
                            identity,
                            initial_basis.as_ref().expect("captured initial basis"),
                            canonical_window.as_ref().expect("captured catalog window"),
                            &notes_cursors,
                        )?);
                    }
                    collected += acceptance_evidence_page_len(&page);
                    after = acceptance_evidence_continuation(&page);
                    older_pages.push(page);
                }
                Err(error) => {
                    // The CLI maps a refused cursor to Transport and invalid
                    // stdout to Protocol. Neither can settle a capture that
                    // already acquired canonical identity.
                    if discovery.identity.is_some() {
                        return Err(acceptance_evaluation_transport_error(
                            "engram work show canonical discovery page",
                            error,
                        ));
                    }
                    paging_stop = Some("transport_failure");
                    eprintln!(
                        "acceptance evaluation> older evidence of `{work_ref}` was not read; the brief lists the newest entries only: {error}"
                    );
                }
            }
        }
        merge_acceptance_evidence_pages(&mut show, older_pages);
        let unread = show
            .pointer("/notes_window/older")
            .and_then(Value::as_u64)
            .or_else(|| show.get("notes_omitted").and_then(Value::as_u64))
            .unwrap_or(0);
        show["notes_omitted"] = json!(unread);
        // A tracker that reports older records without a cursor has not proved
        // that those records are absent. Never synthesize their identities.
        show["acceptance_paging_stop"] = json!(if unread > 0 {
            paging_stop.or(Some("missing_continuation"))
        } else {
            None
        });
        // The request names its work independently of the control turn's
        // binding. Read live claims under the requester's own identity;
        // host-reader identity would list the host reader's claims instead.
        let mut held_args = vec![
            "work".to_owned(),
            "--actor-id".to_owned(),
            held_connection.actor_id.clone(),
            "--session-id".to_owned(),
            held_connection.session_id.clone(),
        ];
        if let Some(context) = held_connection.actor_context.as_ref() {
            held_args.extend(["--actor-context".to_owned(), context.clone()]);
        }
        held_args.extend(["core".to_owned(), "held".to_owned(), "--json".to_owned()]);
        let held: EngramHeldClaims = serde_json::from_value(
            read(&held_connection, &held_args, task_timeout()?)
                .map_err(|e| acceptance_evaluation_transport_error("engram work core held", e))?,
        )
        .map_err(|e| {
            ApiError::bad_gateway(format!("engram work core held: invalid receipt: {e}"))
        })?;
        // Validate the rows before deciding that the requested work is
        // unheld. A missing canonical id must not hide a matching short ref
        // and silently choose the requester's workdir.
        let mut requested_claim = None;
        let mut current_claim = None;
        for claim in &held.items {
            if claim.work_id.trim().is_empty() || claim.claim_id.trim().is_empty() {
                return Err(ApiError::bad_gateway(
                    "engram work core held: a claim has no work or claim id",
                ));
            }
            let matches_ref = claim.short_ref == work_ref;
            let matches_id = discovery
                .identity
                .as_ref()
                .map(|identity| identity.work_id.as_str())
                .is_some_and(|id| claim.work_id == id);
            if !matches_ref && !matches_id {
                continue;
            }
            if !matches_ref || !matches_id {
                return Err(ApiError::bad_gateway(
                    "engram work core held: requested claim has inconsistent work identity",
                ));
            }
            if requested_claim.is_some() {
                return Err(ApiError::bad_gateway(
                    "engram work core held: requested work has more than one claim row",
                ));
            }
            let another_held_focused = held
                .items
                .iter()
                .any(|other| other.focused && other.claim_id != claim.claim_id);
            requested_claim = Some(AcceptanceEvaluationSourceClaim {
                work_id: claim.work_id.clone(),
                claim_id: claim.claim_id.clone(),
                named_generation_at_request: None,
            });
            current_claim = Some(AcceptanceCurrentClaim::of_held(claim, another_held_focused));
        }
        if requested_claim.is_none() && held.omitted > 0 {
            return Err(ApiError::conflict(
                "engram work core held omitted claims and did not list the requested work; its source claim cannot be resolved",
            ));
        }
        // The sole authored contract read follows requester claim resolution.
        let full = read(connection, &full_args, task_timeout()?)
            .map_err(|e| acceptance_evaluation_transport_error("engram work show --full", e))?;
        if let Some(identity) = &discovery.identity {
            // The full read carries the general revision. The acceptance
            // basis comes from the notes read and is rechecked at closing.
            acceptance_full_contract_identity(&full, identity)?;
        }
        let recovery_manifest = match (
            discovery.identity.as_ref(),
            initial_basis.as_ref(),
            canonical_window,
        ) {
            (Some(identity), Some(basis), Some(window)) => {
                Some(AcceptanceEvidenceRecoveryManifest {
                    identity: identity.clone(),
                    basis: basis.clone(),
                    window,
                    reader: target.clone(),
                    lookup_path,
                    seen: notes_cursors,
                    catalog: show["notes"].as_array().cloned().unwrap_or_default(),
                    indexed: BTreeSet::new(),
                    selected_records: BTreeMap::new(),
                })
            }
            _ => None,
        };
        let mut task = parse_acceptance_evaluation_task(show, full)?;
        task.evidence_recovery = recovery_manifest;
        task.canonical_identity = discovery.identity.clone();
        task.current_claim = current_claim;
        // Preserve the acknowledged naming version captured before any tracker
        // reads. Canonical identity can come from core inspect on sparse show
        // receipts; agent-facing projections alone do not establish it.
        let canonical_work = task.canonical_work_id().ok_or_else(||
            ApiError::conflict("the requested work's canonical identity is unavailable; request a fresh acceptance evaluation"))?;
        let captured_history = naming_snapshot.iter().find(|(history, _, _)| {
            history.store == target.store && history.work_id == canonical_work
        });
        // Each refusal names its cause and what can change it.
        let captured_history = match captured_history {
            None => {
                return Err(ApiError::conflict(
                    "the requested work has no acknowledged canonical naming history: no source \
                     root was ever named for it on this host. Name a source root first \
                     (termal_name_source_root), then request the evaluation",
                ));
            }
            Some((_, true, in_flight_bindings)) => {
                let in_flight = requested_claim.as_ref().and_then(|claim| {
                    in_flight_bindings.iter().find(|(bound, _)| {
                        bound.claim_id == claim.claim_id
                            && task.canonical_identity.as_ref().is_some_and(|identity| {
                                identity.active_run_id.as_deref() == Some(bound.run_id.as_str())
                                    && identity.run_generation == Some(bound.run_generation)
                            })
                    })
                });
                if let Some((_, context)) = in_flight {
                    return Err(acceptance_evaluation_naming_refusal(
                        "the requested work's same-binding authority transition is unpublished",
                        EngramWorkNamingChange::InFlight,
                        context.as_ref(),
                    ));
                }
                return Err(ApiError::conflict(
                    "the requested work has no acknowledged canonical naming history yet: a \
                     naming of it is still being settled. Request a fresh acceptance evaluation \
                     once it settles",
                ));
            }
            Some((history, false, _)) if history.epoch != ENGRAM_NAMING_HISTORY_EPOCH => {
                return Err(ApiError::conflict(
                    "the requested work has no acknowledged canonical naming history: its \
                     naming origin predates canonical history and needs recovery. Request a \
                     fresh acceptance evaluation after it is recovered",
                ));
            }
            Some((history, false, _)) => history,
        };
        // A canonical read after the requested claim's naming (the
        // evaluator's own turn admission, typically) may learn that very
        // naming and move the history once; the token records the binding,
        // as the same snapshot names it, so that step can be proved.
        let named_binding = match requested_claim.as_ref() {
            Some(claim) => engram_work_source_root_for_claim(
                &roots_snapshot,
                &target.store,
                canonical_work,
                &claim.claim_id,
            ),
            None => {
                engram_work_source_root_for_work(&roots_snapshot, &target.store, canonical_work)
            }
        }
        .and_then(|entry| EngramWorkNamingBound::of_entry(entry, captured_history));
        let naming_history = EngramWorkNamingToken {
            epoch: captured_history.epoch,
            work_id: canonical_work.to_owned(),
            revision: captured_history.revision,
            named_binding,
        };

        let body_deadline = (now() + ACCEPTANCE_CRITERION_EVIDENCE_READ_BUDGET).min(
            deadline
                .checked_sub(acceptance_evaluation_closing_budget())
                .unwrap_or_else(&now),
        );
        let mut selection_disclosures = Vec::new();
        let selections = if automatic {
            let old = reuse
                .as_ref()
                .expect("automatic refresh has a reservation")
                .previous
                .acceptance_evaluation
                .as_ref()
                .expect("evaluator target");
            carry_acceptance_evidence_selection(
                &old.selected_evidence,
                &task,
                &mut selection_disclosures,
            )?
        } else {
            request.criterion_evidence.clone()
        };
        read_acceptance_selected_evidence(
            &mut task,
            &selections,
            connection,
            &show_args,
            &read,
            body_deadline,
            &now,
            automatic.then_some(&mut selection_disclosures),
        )?;
        // Mandatory host disclosure is reserved before optional evidence is
        // shortened. A dropped hint must never look like it was still read.
        let mut selection_notice = if selection_disclosures.is_empty() {
            String::new()
        } else {
            format!(
                "Host evidence-selection disclosure:\n{}\n\n",
                selection_disclosures.join("\n")
            )
        };
        self.read_acceptance_binding_evidence(
            &target.store,
            &mut task,
            &discovery,
            body_deadline,
            &now,
        )?;
        self.read_acceptance_verification_evidence(
            &target.store,
            &mut task,
            &discovery,
            body_deadline,
            &now,
        )?;
        // Assessments share the notes I/O quota. An unfunded continuation
        // becomes a visible incomplete summary; closing identity is mandatory.
        let optional_read = |connection: &EngramConnectionConfig,
                             args: &[String],
                             _timeout: Duration| {
            optional.read(deadline, acceptance_evaluation_closing_budget(), &now,
                |timeout| read(connection, args, timeout))
                .unwrap_or_else(|| Err(EngramTransportError::deadline_before_launch(
                    "optional evidence admission is exhausted; mandatory closing reads remain funded")))
        };
        read_acceptance_obligation_assessments(
            &mut task,
            connection,
            &show_args,
            &optional_read,
            deadline,
            &now,
        );
        let mut obligation_assessments = std::mem::take(&mut task.obligation_assessments);
        // A receipt enters this cut only if it was already effective before the
        // closing basis read. Its attributed note must then be covered by the
        // same canonical bracket as the rest of the brief.
        let retired_snapshot = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            engram_evaluation_source_root(
                &inner.engram_work_source_roots,
                &target.store,
                requested_claim.as_ref(),
                &task.work_ref,
                task.canonical_work_id(),
            )
            .map(|root| AcceptanceRetiredCheckSnapshot::capture_locked(&inner, &target.store, root))
        };
        // Request-local standing from the same closing canonical read, not a
        // separate executor mirror. Missing/null is unknown, not ineligibility.
        let mut closing_executor = None;
        if let Some(identity) = &discovery.identity {
            // W1 precedes I1: a same-number cut on a replacement run must not
            // attach to the opening run merely because the scalar cut agrees.
            let closing_show = read(
                connection,
                &show_args,
                acceptance_criterion_evidence_read_timeout(deadline, &now)?,
            )
            .map_err(|error| {
                acceptance_evaluation_transport_error("engram work show closing basis", error)
            })?;
            validate_acceptance_evidence_basis(&task, &closing_show)?;
            let closing = read(
                connection,
                &core_args,
                acceptance_criterion_evidence_read_timeout(deadline, &now)?,
            )
            .map_err(|error| {
                acceptance_evaluation_transport_error(
                    "engram work core inspect closing identity",
                    error,
                )
            })?;
            if acceptance_core_identity(&closing)?.as_ref() != Some(identity) {
                return Err(ApiError::conflict(
                    "the task's canonical work/run identity changed during discovery; request a new evaluation",
                ));
            }
            closing_executor = match closing["run"].get("executor") {
                None | Some(Value::Null) => None,
                Some(Value::String(executor))
                    if !executor.trim().is_empty()
                        && executor.len() <= 512
                        && !executor.chars().any(char::is_control) =>
                {
                    Some(executor.clone())
                }
                Some(_) => {
                    return Err(ApiError::bad_gateway(
                        "engram work core inspect returned an invalid run executor identity",
                    ));
                }
            };
        }
        acceptance_criterion_evidence_read_timeout(deadline, &now)?;
        self.revalidate_acceptance_discovery_authority(
            parent_session_id,
            &target.store,
            &discovery,
            connection,
        )?;

        if let Some(claim) = &requested_claim {
            self.resolve_removed_engram_roots(
                parent_session_id,
                Some(&claim.claim_id),
                deadline.saturating_duration_since(now()),
            );
        }

        let admitted = match read_acceptance_control_policy(connection, &read) {
            Ok(policy) => acceptance_evaluation_admitted_modes(&policy),
            Err(error) => {
                eprintln!(
                    "acceptance evaluation> admitted modes unknown for `{work_ref}`; the tracker still enforces its policy: {error}"
                );
                None
            }
        };
        // After the executor's revision the failure must be named by an
        // evaluator that never held the run, so the host's preference never
        // selects same_session then; only the task's pin or a policy that
        // admits nothing else can still lead there, and that is refused below.
        let acknowledgement_required = task
            .carried_failure
            .as_ref()
            .is_some_and(|carried| carried.supersedes_required);
        // A saved same-session preference must not silently bypass the child
        // producer when sub_agent is the strongest admitted mode. Task pins
        // remain authoritative and other admitted sets retain their defaults.
        let require_sub_agent = task.pinned_mode.is_none()
            && admitted.as_ref().is_some_and(|modes| {
                modes.iter().any(|word| {
                    AcceptanceEvaluationMode::parse(word)
                        == Some(AcceptanceEvaluationMode::SubAgent)
                }) && !modes.iter().any(|word| {
                    AcceptanceEvaluationMode::parse(word)
                        == Some(AcceptanceEvaluationMode::IndependentSession)
                })
            });
        let preferred_mode = defaults.default_mode.filter(|mode| {
            !(require_sub_agent && *mode == AcceptanceEvaluationMode::SameSession)
                && !(acknowledgement_required && *mode == AcceptanceEvaluationMode::SameSession)
                && admitted.as_ref().is_some_and(|modes| {
                    modes
                        .iter()
                        .any(|word| AcceptanceEvaluationMode::parse(word) == Some(*mode))
                })
        });
        let mut mode = select_acceptance_evaluation_mode(
            task.pinned_mode
                .as_deref()
                .or(preferred_mode.map(AcceptanceEvaluationMode::word)),
            admitted.as_deref(),
        )
        .map_err(ApiError::conflict)?;
        if mode == AcceptanceEvaluationMode::SubAgent
            && requested_claim.is_none()
            && closing_executor
                .as_deref()
                .is_some_and(|executor| executor != parent_session_id)
        {
            return Err(ApiError::conflict(
                "sub_agent evaluation requires its parent to be the work's holder or executor; this requester is neither holder nor executor",
            ));
        }
        // The declared source identity is taken only by the modes that use it,
        // after the reads, on the worktree the evaluator reads: the work's
        // named source root for its held claim, or the retained task root for
        // an unheld requester after canonical sighting validation, where the
        // evaluator child then runs (`engram/source/roots.rs`). With neither,
        // use the parent's workdir, which is also the child's (cwd None).
        // With no root named, the requested work's claim is kept, so
        // a root named for it later refuses the submission whatever the
        // session is bound to by then.
        let (source_root, source_claim) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(change) = engram_work_naming_change(&inner, &target.store, &naming_history)
            {
                return Err(acceptance_evaluation_naming_refusal(
                    "the work's naming history changed or is unconfirmed",
                    change,
                    acceptance_evaluation_token_in_flight_context_locked(
                        &inner,
                        &target.store,
                        &naming_history,
                    )
                    .as_ref(),
                ));
            }
            if acceptance_evaluation_claim_unconfirmed_locked(
                &inner,
                parent_session_id,
                &target.store,
                requested_claim.as_ref(),
            ) {
                return Err(ApiError::conflict(
                    "the requested claim's named-root binding is unconfirmed; settle its transition before requesting acceptance evaluation",
                ));
            }
            let source_root = engram_evaluation_source_root(
                &inner.engram_work_source_roots,
                &target.store,
                requested_claim.as_ref(),
                &task.work_ref,
                task.canonical_work_id(),
            );
            let retained_claim = source_root
                .as_ref()
                .map(|root| AcceptanceEvaluationSourceClaim {
                    work_id: root.work_id.clone(),
                    claim_id: root.claim_id.clone(),
                    named_generation_at_request: None,
                });
            if requested_claim.is_none()
                && acceptance_evaluation_claim_unconfirmed_locked(
                    &inner,
                    parent_session_id,
                    &target.store,
                    retained_claim.as_ref(),
                )
            {
                return Err(ApiError::conflict(
                    "the retained task's named-root binding is unconfirmed; settle its transition before requesting acceptance evaluation",
                ));
            }
            let source_claim = source_root
                .is_none()
                .then(|| requested_claim.clone())
                .flatten();
            let source_claim = source_claim.map(|mut claim| {
                claim.named_generation_at_request = Some(inner.engram_source_root_generation);
                claim
            });
            (source_root, source_claim)
        };
        let retained_source_claim =
            source_root
                .as_ref()
                .map(|root| AcceptanceEvaluationSourceClaim {
                    work_id: root.work_id.clone(),
                    claim_id: root.claim_id.clone(),
                    named_generation_at_request: None,
                });
        // Before either mode creates an evaluator or a brief, whether or not a
        // root is named here: Engram refuses to record an evaluation of a
        // named root it has not sighted at the task's evidence basis, and a
        // root bound on only one side is a conflict
        // (`acceptance/named_root_sighting.rs`). A task whose claim has a
        // registered committed-input run is in the committed flow instead,
        // whatever the launcher's committed-input default: admitted on
        // a clean root, its newest applicable terminal result passing eligibly
        // at HEAD and an acknowledged verification record, refused otherwise,
        // with an additional sighting check for an unheld retained-root requester
        // (`acceptance/committed_input.rs`).
        if (!request.retired_check_dispositions.is_empty()
            || request.rejected_check_disposition.is_some())
            && recorded_dispositions.is_none()
        {
            let recorded = self.record_acceptance_check_dispositions(
                parent_session_id,
                connection,
                &target.store,
                &task,
                source_root.as_ref(),
                &request.retired_check_dispositions,
                request.rejected_check_disposition.as_ref(),
                read,
                deadline,
                now,
            )?;
            // A new note or a re-confirmed receipt can change the evidence
            // used for admission. Take one fresh bracket after recording.
            return self.prepare_acceptance_evaluation_with_dispositions_until(
                parent_session_id,
                request,
                read,
                deadline,
                now,
                automatic,
                Some((&target, &recorded)),
            );
        }
        let dispositions =
            recorded_dispositions.map_or(&[][..], |(_, recorded)| recorded.disclosures.as_slice());
        self.validate_acceptance_check_dispositions(
            parent_session_id,
            connection,
            &target.store,
            &task,
            source_root.as_ref(),
            dispositions,
        )?;
        let (inline_retired, rejected): (Vec<_>, Vec<_>) = dispositions
            .iter()
            .partition(|row| row.rejected_source.is_none());
        let retired_snapshot = source_root
            .as_ref()
            .map(|root| {
                retired_snapshot
                    .as_ref()
                    .filter(|snapshot| &snapshot.root == root)
                    .ok_or_else(|| {
                        AcceptanceCommittedInputRefusal::RetiredChecksChanged
                            .into_api_error(&task.work_ref)
                    })
            })
            .transpose()?;
        if let Some((_, recorded)) = recorded_dispositions {
            recorded.require_unchanged(&task, source_root.as_ref(), retired_snapshot)?;
        }
        let retired_references =
            retired_snapshot.map_or_else(Vec::new, AcceptanceRetiredCheckSnapshot::references);
        let retired_notices =
            acceptance_retired_context_notices(&inline_retired, &retired_references)?;
        if let Some(row) = rejected.first() {
            selection_notice.push_str(&format!(
                "Host-recorded rejected check disposition (context only, no verification credit):\n{}\n\n\
                 This run cannot satisfy any criterion bound to a check kind. A passing registered verification record is still required for such a criterion.\n\n",
                row.disclosure
            ));
        }
        #[cfg(test)]
        TEST_ACCEPTANCE_AFTER_RETIRED_REFERENCES.with(|slot| {
            if let Some(step) = slot.borrow_mut().take() {
                step();
            }
        });
        let (committed_admission, rejected_selection) = self
            .require_acceptance_source_preflight_excluding(
                parent_session_id,
                &target.connection,
                &target.store,
                &task,
                source_root.as_ref(),
                deadline,
                &now,
                dispositions,
                retired_snapshot,
                !automatic,
            )?;
        if let Some(recorded_reader) = recorded_reader {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let current = acceptance_evaluation_host_target_locked(&inner, parent_session_id)?;
            require_acceptance_disposition_reader(&current, Some(recorded_reader))?;
        }
        self.validate_acceptance_check_dispositions(
            parent_session_id,
            connection,
            &target.store,
            &task,
            source_root.as_ref(),
            dispositions,
        )?;
        // Admission retains its existing guards. New attempts capture the
        // complete owner identity independently; no revision-string fallback.
        let place = source_root.as_ref().map_or_else(
            || EngramBasisPlace::Workdir(parent_workdir.clone()),
            AcceptanceEvaluationSourceRoot::place,
        );
        let evaluator_dir = source_root.as_ref().map_or_else(
            || parent_workdir.clone(),
            |root| engram_source_root_display(&root.root),
        );
        let root_notice = source_root.as_ref().map(|_| {
            format!(
                "The evaluation reads `{}`'s named source root {evaluator_dir}, where its \
                 source identity is captured.",
                task.work_ref
            )
        }).or_else(|| requested_claim.as_ref().map(|_| format!("The evaluation of `{}` reads this session's workdir {evaluator_dir}: no source root named for the requested work's claim.", task.work_ref)));
        let unmeasured = |fingerprint: &Option<String>| {
            fingerprint
                .is_none()
                .then(|| ACCEPTANCE_EVALUATION_UNMEASURED_SOURCE_NOTICE.to_owned())
        };

        // A saved preference is not a task pin. Resolve a shared-source
        // same-session preference before entering the child path, retaining
        // this capture so the new attempt judges exactly the same source.
        let same_session_source = if mode == AcceptanceEvaluationMode::SameSession {
            if let Some(carried) = task
                .carried_failure
                .as_ref()
                .filter(|carried| carried.supersedes_required)
            {
                return Err(ApiError::conflict(format!(
                    "`{}`: the run's executor revised the criteria that evaluation {} failed, and the tracker accepts that failure's acknowledgement only from an evaluator that never held the run, which a same_session evaluation cannot be. Same_session was chosen because the task pins it or the project's Engram policy admits nothing else; unpin the task's evaluation mode or admit independent_session in the policy",
                    acceptance_brief_text(&task.work_ref, MAX_ACCEPTANCE_BRIEF_LABEL_CHARS),
                    carried.evaluation,
                )));
            }
            Some(self.acceptance_owner_judged_source(
                parent_session_id,
                &place,
                committed_admission.as_ref(),
            )?)
        } else {
            None
        };
        if requested_claim.is_none()
            && source_root.is_some()
            && same_session_source
                .as_ref()
                .is_some_and(|(basis, _, _)| basis.is_none())
        {
            return Err(ApiError::conflict(
                "the retained task source root could not be captured; no evaluator or brief was started",
            ));
        }
        if mode == AcceptanceEvaluationMode::SameSession
            && task.pinned_mode.is_none()
            && same_session_source.as_ref().is_some_and(|(basis, _, _)| {
                matches!(basis, Some(AcceptanceSourceBasis::Shared(_)))
            })
        {
            mode = select_acceptance_evaluation_mode(None, admitted.as_deref())
                .map_err(ApiError::conflict)?;
        }

        match mode {
            AcceptanceEvaluationMode::IndependentSession | AcceptanceEvaluationMode::SubAgent => {
                let reuse_agent = reuse
                    .as_ref()
                    .filter(|_| mode == AcceptanceEvaluationMode::IndependentSession)
                    .map(|r| r.previous.agent);
                let default_agent = defaults
                    .evaluator_agent
                    .filter(|agent| matches!(agent, Agent::Claude | Agent::Codex));
                let (agent, auto_agent_notice) =
                    match request.agent.or(reuse_agent).or(default_agent) {
                        Some(agent) => (agent, None),
                        None => self.auto_acceptance_evaluator_selection(parent_agent)?,
                    };
                // Persisted legacy Auto/model pairs and explicit agent overrides
                // must not carry a model to a different vendor.
                let model = request.model.or_else(|| {
                    (default_agent == Some(agent))
                        .then_some(defaults.evaluator_model)
                        .flatten()
                        .map(|model| model.trim().to_owned())
                });
                let (source_basis, source_fingerprint, judged_workspace) = match same_session_source
                {
                    Some(source) => source,
                    None => self.acceptance_owner_judged_source(
                        parent_session_id,
                        &place,
                        committed_admission.as_ref(),
                    )?,
                };
                // A coordinator has no claim-local workdir basis to substitute
                // for the retained task root. Admit this new path only when
                // the owner actually captured that tree, never as unmeasured.
                if requested_claim.is_none() && source_root.is_some() && source_basis.is_none() {
                    return Err(ApiError::conflict(
                        "the retained task source root could not be captured; no evaluator was started",
                    ));
                }
                // The brief marks records of any other source context only.
                task.judged_source_basis = source_basis;
                task.judged_revision = source_fingerprint.clone();
                task.judged_workspace = judged_workspace;
                let unmeasured = unmeasured(&source_fingerprint);
                let seed = AcceptanceEvaluationTargetSeed {
                    naming_history: Some(naming_history.clone()),
                    ..task.target_seed(
                        mode,
                        target.store.clone(),
                        source_fingerprint,
                        source_root.clone(),
                        source_claim,
                    )
                };
                // Reserve the mandatory attempt header before shrinking optional
                // evidence context, so complete criteria still fit in the final
                // prompt. Fresh delegation IDs have this UUID-shaped length.
                let fresh_key =
                    acceptance_evaluation_ordinal_key(&format!("delegation-{}", Uuid::nil()), 1);
                let mut header_bytes =
                    acceptance_evaluation_attempt_prompt("", &fresh_key, 1, None, &seed).len();
                if let Some(previous) = reuse
                    .as_ref()
                    .filter(|_| mode == AcceptanceEvaluationMode::IndependentSession)
                    .map(|r| &r.previous)
                {
                    if let Some(old) = previous.acceptance_evaluation.as_ref() {
                        let ordinal = old
                            .attempt_history
                            .as_ref()
                            .map_or(1, |h| h.ordinal.saturating_add(1));
                        header_bytes = header_bytes.max(
                            acceptance_evaluation_attempt_prompt(
                                "",
                                &acceptance_evaluation_ordinal_key(&previous.id, ordinal),
                                ordinal,
                                Some(old),
                                &seed,
                            )
                            .len(),
                        );
                    }
                }
                let unfinished = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    acceptance_unfinished_evidence_notice_locked(
                        &inner,
                        &target.store,
                        &task.work_ref,
                    )
                };
                let brief_bytes = MAX_ACCEPTANCE_BRIEF_BYTES
                    .saturating_sub(header_bytes + selection_notice.len() + unfinished.len());
                let (base, retired_notice, brief_bytes) = acceptance_brief_with_retired_context(
                    brief_bytes,
                    &retired_notices,
                    |budget| {
                        build_acceptance_evaluator_brief_for_agent(
                            &task,
                            &evaluator_dir,
                            agent,
                            budget,
                        )
                    },
                    |brief| brief.prompt.len(),
                )?;
                // Assessments take only the room the finished brief leaves, or
                // room that uncited evidence gives way for a names line.
                let AcceptanceEvaluatorBrief { prompt, cuts, .. } =
                    acceptance_independent_brief_with_obligations(
                        &task,
                        &evaluator_dir,
                        acceptance_evaluator_command_form(agent),
                        base,
                        &mut obligation_assessments,
                        brief_bytes,
                    );
                let prompt = format!("{selection_notice}{retired_notice}{unfinished}{prompt}");
                let mut reuse_notice = None;
                if let Some(reservation) = reuse.as_ref() {
                    let reason = self
                        .acceptance_evaluation_reuse_reason(
                            reservation,
                            &seed,
                            &evaluator_dir,
                            admitted.is_some(),
                        )
                        .or_else(|| {
                            (agent != reservation.previous.agent
                                || model.as_ref().is_some_and(|m| {
                                    reservation.previous.model.as_ref() != Some(m)
                                }))
                            .then(|| "the requested evaluator agent or model changed".to_owned())
                        });
                    if let Some(reason) = reason {
                        if automatic {
                            return Err(ApiError::conflict(format!(
                                "the prior attempt remains closed; automatic reuse is unavailable ({reason}). Finish and report it; the parent may explicitly request a fresh evaluator"
                            )));
                        }
                        reuse_notice = Some(format!("A fresh evaluator was selected: {reason}."));
                    } else {
                        let brief = self.install_reused_acceptance_evaluation(
                            reservation,
                            seed,
                            prompt,
                            retired_snapshot,
                        )?;
                        let delegation =
                            self.offer_acceptance_evaluation_brief(reservation, &brief)?;
                        let notice = acceptance_evaluation_notices([
                            Some(format!(
                                "The existing evaluator received a fresh host-authored attempt.\n{brief}"
                            )),
                            auto_agent_notice,
                            acceptance_obligation_assessment_notice(&obligation_assessments),
                        ]);
                        return Ok(AcceptanceEvaluationRequestResponse::Spawned {
                            delegation,
                            mode,
                            work_ref: task.work_ref,
                            notice,
                            evidence_omissions: acceptance_brief_omissions(&cuts),
                            criterion_evidence: task.criterion_evidence,
                            obligation_assessments,
                            reused: true,
                        });
                    }
                }
                // Only settled, ineligible selections reach replacement admission.
                drop(reuse);
                let delegation = self.create_delegation_with_evaluation_target(
                    parent_session_id,
                    CreateDelegationRequest {
                        prompt,
                        title: Some(format!("Acceptance evaluation: {}", task.work_ref)),
                        cwd: source_root.as_ref().map(|_| evaluator_dir.clone()),
                        agent: Some(agent),
                        model,
                        mode: Some(DelegationMode::Evaluator),
                        write_policy: Some(DelegationWritePolicy::ReadOnly),
                    },
                    // Creation re-resolves the store and refuses a second
                    // active evaluator of this task, under its own lock.
                    Some(seed),
                    rejected_selection.as_ref(),
                    retired_snapshot,
                )?;
                let notice = acceptance_evaluation_notices([
                    self.acceptance_evaluation_open_write_notice(
                        &target.store,
                        &task.work_ref,
                        Some(&delegation.delegation.id),
                    ),
                    root_notice,
                    auto_agent_notice,
                    reuse_notice,
                    unmeasured,
                    // The requester learns which records its judge did not
                    // get whole while it can still record the proof elsewhere.
                    acceptance_brief_cut_notice(&task.work_ref, &cuts),
                    acceptance_obligation_assessment_notice(&obligation_assessments),
                    // And why tests it ran under an evidence restriction
                    // earned no credit (`claude/outstanding_work.rs`); the
                    // judge's brief never carries the requester's state.
                    self.claude_evidence_restriction_notice(parent_session_id, &place),
                ]);
                Ok(AcceptanceEvaluationRequestResponse::Spawned {
                    delegation,
                    mode,
                    work_ref: task.work_ref,
                    notice,
                    evidence_omissions: acceptance_brief_omissions(&cuts),
                    criterion_evidence: task.criterion_evidence,
                    obligation_assessments,
                    reused: false,
                })
            }
            AcceptanceEvaluationMode::SameSession => {
                let (source_basis, source_fingerprint, judged_workspace) = match same_session_source
                {
                    Some(source) => source,
                    None => self.acceptance_owner_judged_source(
                        parent_session_id,
                        &place,
                        committed_admission.as_ref(),
                    )?,
                };
                if matches!(source_basis, Some(AcceptanceSourceBasis::Shared(_))) {
                    let remedy = if task.pinned_mode.is_some() {
                        "unpin the task's evaluation mode; the project's Engram policy must admit independent_session or sub_agent"
                    } else {
                        "admit independent_session or sub_agent in the project's Engram policy"
                    };
                    return Err(ApiError::conflict(format!(
                        "shared-source same_session evaluation requires a persisted host attempt; {remedy}, then request evaluation again"
                    )));
                }
                // The brief marks records of any other source context only.
                task.judged_source_basis = source_basis;
                task.judged_revision = source_fingerprint.clone();
                task.judged_workspace = judged_workspace;
                {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    if let Some(snapshot) = retired_snapshot {
                        snapshot
                            .require_unchanged_locked(&inner)
                            .map_err(|refusal| refusal.into_api_error(&task.work_ref))?;
                    }
                    if let Some(selection) = &rejected_selection {
                        selection.require_unchanged_locked(&inner, &task.work_ref)?;
                    }
                    if let Some(change) =
                        engram_work_naming_change(&inner, &target.store, &naming_history)
                    {
                        return Err(acceptance_evaluation_naming_refusal(
                            "the work's naming history changed or is unconfirmed",
                            change,
                            acceptance_evaluation_token_in_flight_context_locked(
                                &inner,
                                &target.store,
                                &naming_history,
                            )
                            .as_ref(),
                        ));
                    }
                    if source_root.as_ref().is_some_and(|root| {
                        !root.still_named(&inner.engram_work_source_roots, &target.store)
                    }) || acceptance_evaluation_claim_unconfirmed_locked(
                        &inner,
                        parent_session_id,
                        &target.store,
                        requested_claim.as_ref().or(retained_source_claim.as_ref()),
                    ) {
                        return Err(ApiError::conflict(
                            "the requested claim's source root changed during capture; request a fresh acceptance evaluation",
                        ));
                    }
                }
                let unmeasured = unmeasured(&source_fingerprint);
                let brief_bytes = MAX_ACCEPTANCE_BRIEF_BYTES.saturating_sub(selection_notice.len());
                let (base, retired_notice, brief_bytes) = acceptance_brief_with_retired_context(
                    brief_bytes,
                    &retired_notices,
                    |budget| {
                        build_same_session_acceptance_brief_with_plan(
                            &task,
                            source_fingerprint.as_deref(),
                            budget,
                        )
                    },
                    |brief| brief.0.len(),
                )?;
                let (brief, cuts) = acceptance_same_session_brief_with_obligations(
                    &task,
                    source_fingerprint.as_deref(),
                    base,
                    &mut obligation_assessments,
                    brief_bytes,
                );
                let brief = format!("{selection_notice}{retired_notice}{brief}");
                Ok(AcceptanceEvaluationRequestResponse::SameSession {
                    mode,
                    brief,
                    acceptance_basis: task.acceptance_basis,
                    evidence_basis: task.evidence_basis,
                    source_fingerprint,
                    notice: acceptance_evaluation_notices([
                        self.acceptance_evaluation_open_write_notice(
                            &target.store,
                            &task.work_ref,
                            None,
                        ),
                        root_notice,
                        unmeasured,
                        acceptance_same_session_cut_notice(&task.work_ref, &cuts),
                        acceptance_obligation_assessment_notice(&obligation_assessments),
                        self.claude_evidence_restriction_notice(parent_session_id, &place),
                    ]),
                    evidence_omissions: acceptance_brief_omissions(&cuts),
                    criterion_evidence: task.criterion_evidence,
                    obligation_assessments,
                    work_ref: task.work_ref,
                })
            }
        }
    }

    /// Authority plus everything the tracker call needs, read under one lock:
    /// the project's connection carrying the CHILD's session, seat and context.
    /// A submission that does not cover the target's criteria is refused here,
    /// as the evaluator's own error, before the project is even consulted.
    /// The same critical section that admits the submission marks it in
    /// flight; the returned guard holds that until the caller is done.
    pub(crate) fn acceptance_evaluation_submit_context(
        &self,
        child: &str,
        request: &SubmitAcceptanceEvaluationRequest,
    ) -> Result<
        (
            AcceptanceEvaluationSubmitAuthority,
            WorkReadTarget,
            Option<String>,
            AcceptanceEvaluationSubmissionInFlight,
        ),
        ApiError,
    > {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        // Before anything is read off the record: while a submission is in
        // flight its state in memory is not settled, an unacknowledged
        // `recorded` included, and must not decide this caller's answer.
        let in_progress = || {
            ApiError::conflict(
                "a submission for this evaluator is already in progress; submit the same verdicts again when it has answered",
            )
        };
        if inner
            .find_delegation_index_by_child_session_id(child)
            .is_some_and(|index| {
                inner
                    .acceptance_evaluation_submissions_in_flight
                    .contains_key(&inner.delegations[index].id)
            })
        {
            return Err(in_progress());
        }
        let authority = acceptance_evaluation_submit_authority_locked(&inner, child)?;
        if let Some(unfinished) = acceptance_evidence_unfinished(&authority.target) {
            if unfinished.stale_basis {
                return Err(ApiError::conflict(format!(
                    "this attempt's evidence basis went stale ({}); finish and report it, then the parent should request a fresh evaluation",
                    acceptance_brief_text(&unfinished.reason, 512)
                )));
            }
            return Err(ApiError::conflict(
                "this evidence recovery attempt ended without a verdict; finish and report it, then the parent may request a fresh evaluation",
            ));
        }
        let requires_attempt_key = authority
            .target
            .attempt_history
            .as_ref()
            .is_some_and(|history| history.schema_version == 1);
        if request
            .attempt_key
            .as_deref()
            .is_some_and(|key| key != authority.target.attempt_key)
            || (requires_attempt_key && request.attempt_key.is_none())
        {
            return Err(ApiError::conflict(
                "the submission must echo the exact attemptKey from its current host-authored brief; an earlier attempt cannot submit under this target",
            ));
        }
        if let Some(refusal) = authority
            .target
            .attempt_history
            .as_ref()
            .and_then(|h| h.refusal.as_ref())
        {
            let disposition = if refusal.code == ACCEPTANCE_LOCAL_RETIREMENT_CODE {
                "this attempt was retired locally"
            } else {
                "this attempt was definitively refused"
            };
            return Err(ApiError::conflict(format!(
                "{disposition}: {}. Finish and report it; a fresh judgment requires a new host-authored brief",
                refusal.message
            )));
        }
        // Checked before anything is sent: the one re-submission a refusal
        // allowed cites only the records it named.
        if let Some(retry) = authority
            .target
            .attempt_history
            .as_ref()
            .and_then(|h| h.citation_retry.as_ref())
        {
            request
                .validate_citation_retry(retry)
                .map_err(ApiError::bad_request)?;
        }
        request
            .validate_coverage(authority.target.criteria_count)
            .map_err(ApiError::bad_request)?;
        request
            .validate_bindings(&authority.target.bindings)
            .map_err(ApiError::bad_request)?;
        // An open write replays its stored command; check the prefixed
        // rationale bound only when admitting a fresh submission.
        if matches!(
            authority.target.submission,
            AcceptanceEvaluationSubmission::None
        ) {
            request
                .validate_recorded_rationales(&authority.target, child)
                .map_err(ApiError::bad_request)?;
        }
        let record = inner
            .find_session_index(child)
            .map(|i| &inner.sessions[i])
            .ok_or_else(|| ApiError::not_found("evaluator child no longer exists"))?;
        // The child's own project decides where the write goes, so it is the
        // child's store that must still be the one the brief was read from:
        // the same ref and bases can exist in another store.
        let mut target = acceptance_evaluation_host_target_locked(&inner, child)?;
        match authority.target.store.as_ref() {
            Some(store) if *store == target.store => {}
            Some(_) => {
                return Err(ApiError::conflict(
                    ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR,
                ));
            }
            None => {
                return Err(ApiError::conflict(
                    "this evaluation does not say which tracker store it was read from; request a new evaluation",
                ));
            }
        }
        let (actor_id, actor_context) =
            engram_runtime_actor_identity(&inner.preferences.engram.developer_name, record);
        target.connection.actor_id = actor_id;
        target.connection.actor_context = actor_context;
        target.connection.session_id = child.to_owned();
        let model = acceptance_evaluator_model_flag(record.session.agent, &record.session.model);
        // Last, after everything that can refuse: the guard relocks the state
        // when it drops, so none may exist before this lock is released.
        let in_flight = AcceptanceEvaluationSubmissionInFlight::admit_locked(
            self,
            &mut inner,
            &authority.delegation_id,
        )
        .ok_or_else(in_progress)?;
        Ok((authority, target, model, in_flight))
    }

    /// The target a first send declares. The captured identity is declared
    /// only if a fresh capture still matches it; an unavailable capture stays
    /// undeclared. Shared targets compare complete owner identities, while
    /// historical targets retain their recorded revision semantics. An open
    /// write replays its stored arguments and immutable source unchanged.
    pub(crate) fn acceptance_evaluation_declared_target(
        &self,
        child: &str,
        target: &DelegationAcceptanceEvaluation,
    ) -> Result<DelegationAcceptanceEvaluation, ApiError> {
        let mut declared = target.clone();
        if !matches!(target.submission, AcceptanceEvaluationSubmission::None) {
            return Ok(declared);
        }
        // An evaluation requested on a work's named source root is taken
        // again on exactly that root, never through the workdir's ancestor
        // walk, so a root removed meanwhile cannot measure the main checkout;
        // and it is refused if the work's root has changed since, a first
        // name included, whether or not a revision was taken at the request.
        let (place, source_owner_session) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(change) = acceptance_evaluation_root_change_locked(&inner, target) {
                return Err(acceptance_evaluation_submission_root_refusal_locked(
                    &inner, target, change,
                ));
            }
            let place = match &target.source_root {
                Some(source_root) => Some(source_root.place()),
                None => inner.find_session_index(child).map(|index| {
                    EngramBasisPlace::Workdir(inner.sessions[index].session.workdir.clone())
                }),
            };
            // Independent evaluators retain their initiating parent on the
            // delegation record; sub-agent briefs carry it on the target.
            // A same-session evaluation uses that native session itself.
            let owner = target
                .parent_session
                .clone()
                .or_else(|| {
                    inner
                        .find_delegation_index_by_child_session_id(child)
                        .map(|index| inner.delegations[index].parent_session_id.clone())
                })
                .or_else(|| {
                    (target.mode == AcceptanceEvaluationMode::SameSession).then(|| child.to_owned())
                });
            (place, owner)
        };
        if let Some(requested @ AcceptanceSourceBasis::Shared(_)) = target.private_source_basis() {
            let current = source_owner_session
                .as_deref()
                .zip(place.as_ref())
                .and_then(|(owner, place)| self.acceptance_shared_source_capture(owner, place));
            match current {
                Some(current)
                    if requested.same_source(&AcceptanceSourceBasis::Shared(
                        AcceptanceSharedSourceBasis {
                            workspace_id: None,
                            source_id: current.clone(),
                        },
                    )) => {}
                Some(_) => {
                    return Err(ApiError::conflict(
                        "the worktree changed while it was evaluated; the complete source identity differs from the requested attempt. Do not submit again; report this to the parent for a new evaluation",
                    ));
                }
                None => {
                    eprintln!(
                        "acceptance evaluation> complete source recapture was unavailable; the submission declares no source identity"
                    );
                    declared.source_id = None;
                }
            }
            return Ok(declared);
        }
        // Without a revision taken at the request there is nothing to compare.
        let Some(requested) = target.source_fingerprint.as_deref() else {
            return Ok(declared);
        };
        // Admitted on a committed-input run, the evaluation declared the
        // admitted commit (`acceptance/committed_input.rs`): its named root is
        // judged again by the committed-input rule, clean at exactly that
        // commit, never by a content revision. Off the lock, within the
        // budget.
        if let (Some(source_root), Some(commit)) = (
            target.source_root.as_ref(),
            acceptance_committed_revision_commit(requested),
        ) {
            let current = source_owner_session.as_deref().and_then(|parent| {
                self.acceptance_judged_commit(
                    parent,
                    FsPath::new(&source_root.root),
                    std::time::Instant::now()
                        + SOURCE_READ_TIMEOUT.max(ENGRAM_SOURCE_COMMAND_BUDGET),
                )
            });
            if current.as_deref() == Some(commit) {
                return Ok(declared);
            }
            let now_holds = current.map_or_else(
                || "is not clean at a commit".to_owned(),
                |current| format!("holds {}", acceptance_committed_judged_revision(&current)),
            );
            return Err(ApiError::conflict(format!(
                "the worktree changed while it was evaluated: the evaluation was requested \
                 at {requested} and the worktree now {now_holds}, so these verdicts may not \
                 describe it. This is final for this evaluator: do not submit again. Finish \
                 and report this; the parent must request a new evaluation"
            )));
        }
        // A historical content fingerprint cannot be recaptured by this host.
        // Fresh submissions retain the existing unavailable-source behavior.
        // Owner-backed open writes replay their original argv. Historical
        // fingerprint writes are retired before this preparation is reached.
        eprintln!(
            "acceptance evaluation> {child}'s historical source capture is retired; \
             the submission declares no source fingerprint"
        );
        declared.source_fingerprint = None;
        Ok(declared)
    }

    pub(crate) fn submit_acceptance_evaluation(
        &self,
        child: &str,
        request: SubmitAcceptanceEvaluationRequest,
    ) -> Result<AcceptanceEvaluationSubmitResponse, ApiError> {
        let host_workdir = self.engram_host_launch_workdir();
        let result = self.submit_acceptance_evaluation_with_runner(
            child,
            request,
            |connection, args, timeout| {
                run_acceptance_evaluation_submit(connection, args, timeout, &host_workdir)
            },
        );
        // The submission guard refreshes lifecycle and card presentation once
        // its acknowledged state (or conservative failure state) is settled.
        result
    }

    // Internal executor boundary for deterministic identity and refusal tests.
    // It is not a caller-controlled executable or API field. It may be called
    // twice: an unknown outcome is resolved by one identical resend.
    pub(crate) fn submit_acceptance_evaluation_with_runner(
        &self,
        child: &str,
        request: SubmitAcceptanceEvaluationRequest,
        run: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<EngramCliOutput, EngramTransportError>,
    ) -> Result<AcceptanceEvaluationSubmitResponse, ApiError> {
        let host_workdir = self.engram_host_launch_workdir();
        self.submit_acceptance_evaluation_with_io(
            child,
            request,
            run,
            |connection, args, timeout| {
                run_acceptance_evaluation_read(connection, args, timeout, &host_workdir)
            },
        )
    }

    pub(crate) fn submit_acceptance_evaluation_with_io(
        &self,
        child: &str,
        request: SubmitAcceptanceEvaluationRequest,
        run: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<EngramCliOutput, EngramTransportError>,
        read: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<Value, EngramTransportError>,
    ) -> Result<AcceptanceEvaluationSubmitResponse, ApiError> {
        request.validate_shape().map_err(ApiError::bad_request)?;
        if let Some(brief) = self.recover_retained_acceptance_brief(child, &request)? {
            return Err(ApiError::conflict(format!(
                "The refused old attempt cannot submit again. Its retained refresh was recovered without a new key or cut; judge every criterion afresh under this brief:\n{brief}"
            )));
        }
        // Held to the end of this call, the last acknowledgement included.
        let (authority, target, model, _in_flight) =
            self.acceptance_evaluation_submit_context(child, &request)?;
        // Rationales are model text: never hand them to a shell shim.
        validate_work_read_target(&target)?;
        self.retire_legacy_acceptance_submission(&authority)?;
        let declared = self.acceptance_evaluation_declared_target(child, &authority.target)?;
        let args = acceptance_evaluation_cli_args(
            &target.connection,
            &declared,
            &request,
            model.as_deref(),
        )?;
        // An open write replays its stored command, not this freshly built
        // candidate. Host identity/model growth must not reject a valid replay.
        if matches!(
            authority.target.submission,
            AcceptanceEvaluationSubmission::None
        ) {
            validate_acceptance_evaluation_command_size(&target.connection, &args)?;
        }

        // Acknowledged durable before the tracker runs: whatever happens
        // next, a restart never reads this record as "nothing was sent".
        let private_directory = engram_host_workdir(self.persistence_path.as_ref())
            .map_err(|_| ApiError::internal("evaluation source storage is unavailable"))?
            .join("evaluation-sources");
        // Open writes replay their persisted object and file. A fresh attempt
        // publishes before pending becomes durable, and never overwrites it.
        let is_new = matches!(
            authority.target.submission,
            AcceptanceEvaluationSubmission::None
        );
        let (source_payload, source_file) =
            acceptance_source_candidate(&declared, is_new, &private_directory)?;
        let begun = self.begin_acceptance_evaluation_submission(
            &authority,
            AcceptanceEvaluationOpenWrite {
                source_payload,
                verdicts_digest: acceptance_evaluation_payload_digest(
                    &acceptance_evaluation_verdict_args(&request),
                ),
                args,
            },
        );
        // A failed begin may have published Pending before its acknowledgement
        // failed. Keep the locator: only an acknowledged terminal disposition
        // can prove that a restart no longer needs this file.
        let AcceptanceEvaluationBegun {
            uncertain_at_entry,
            payload_digest,
            original,
        } = begun?;
        let source_file = acceptance_source_replay_file(
            &original,
            &payload_digest,
            source_file,
            &private_directory,
        )?;
        // What runs is what the open write was sent as. For an earlier
        // request's write that is its own argument list, under the actor it
        // named, whatever the developer name or the model has become since.
        let mut connection = target.connection.clone();
        if uncertain_at_entry.is_some() {
            let Some((actor_id, actor_context)) =
                acceptance_evaluation_args_identity(&original.args)
            else {
                return Err(ApiError::conflict(
                    "the open submission's original command cannot be read back, so it cannot be sent again; finish and report this; the parent must read the task in the tracker",
                ));
            };
            connection.actor_id = actor_id;
            connection.actor_context = actor_context;
            validate_acceptance_evaluation_command_size(&connection, &original.args).map_err(
                |_| {
                    ApiError::conflict(
                        "the open submission's original command no longer fits this host's command line, so it cannot be sent again; finish and report this; the parent must read the task in the tracker",
                    )
                },
            )?;
        }

        let send =
            || run_acceptance_source_payload(&connection, &original, source_file.as_ref(), &run);
        // An earlier request's open write counts as this request's unknown
        // first send, so the one send here is already its identical resend.
        let mut uncertain = uncertain_at_entry;
        let mut outcome = send();
        if uncertain.is_none() {
            if let AcceptanceEvaluationRunOutcome::Unknown(reason) = &outcome {
                uncertain = Some(reason.clone());
                outcome = send();
            }
        }
        let receipt = match (outcome, uncertain) {
            // Only a receipt ends uncertainty.
            (AcceptanceEvaluationRunOutcome::Receipt(receipt), _) => receipt,
            // A confirmed refusal settles this key, never authorizes a changed
            // judgment under the old cut. Only the typed resubmit asks for reads.
            (
                AcceptanceEvaluationRunOutcome::Refused {
                    code,
                    message: words,
                    alternatives,
                },
                None,
            ) => {
                let shown = alternatives.clone();
                let retained = self.record_acceptance_evaluation_refusal(
                    &authority,
                    &request,
                    code.as_deref(),
                    &words,
                    original,
                    alternatives,
                )?;
                if let Some(file) = &source_file {
                    file.terminal();
                }
                if retained {
                    return Err(ApiError::conflict(acceptance_citation_retry_offer(
                        &words, &shown,
                    )));
                }
                if code.as_deref() == Some("acceptance_evaluation_resubmit")
                    && authority
                        .target
                        .attempt_history
                        .as_ref()
                        .is_some_and(|h| h.schema_version == 1)
                {
                    drop(_in_flight);
                    let parent = {
                        let inner = self.inner.lock().expect("state mutex poisoned");
                        inner
                            .find_delegation_index(&authority.delegation_id)
                            .map(|i| inner.delegations[i].parent_session_id.clone())
                            .ok_or_else(|| {
                                ApiError::conflict("the refused evaluator disappeared")
                            })?
                    };
                    let refreshed = self.prepare_acceptance_evaluation_attempt_until(
                        &parent,
                        RequestAcceptanceEvaluationRequest {
                            work_ref: authority.target.work_ref.clone(),
                            reuse_delegation_id: Some(authority.delegation_id.clone()),
                            agent: None,
                            model: None,
                            criterion_evidence: Vec::new(),
                            retired_check_dispositions: Vec::new(),
                            rejected_check_disposition: None,
                        },
                        read,
                        std::time::Instant::now() + acceptance_evaluation_request_tracker_budget(),
                        std::time::Instant::now,
                        true,
                    )?;
                    return Err(ApiError::conflict(match refreshed {
                        AcceptanceEvaluationRequestResponse::Spawned { notice, .. } =>
                            format!("Nothing was recorded for the refused key. A fresh whole judgment is required; do not repeat the old verdicts.\n{}", notice.unwrap_or_default()),
                        AcceptanceEvaluationRequestResponse::SameSession { .. } =>
                            "Current policy no longer admits independent reuse; finish and report the refusal to the parent".to_owned(),
                    }));
                }
                return Err(ApiError::conflict(format!(
                    "Engram refused the evaluation; nothing was recorded: {words}. Finish and report the refusal; a fresh judgment requires a new host-authored brief"
                )));
            }
            (AcceptanceEvaluationRunOutcome::Locked(detail), None) => {
                self.withdraw_acceptance_evaluation_after_no_write(
                    &authority,
                    &payload_digest,
                    &detail,
                )?;
                if let Some(file) = &source_file {
                    file.terminal();
                }
                return Err(ApiError::bad_gateway(format!(
                    "engram work evaluate: the store stayed locked and nothing was recorded; submit the same verdicts again: {detail}"
                )));
            }
            (AcceptanceEvaluationRunOutcome::NeverStarted(detail), None) => {
                self.withdraw_acceptance_evaluation_after_no_write(
                    &authority,
                    &payload_digest,
                    &detail,
                )?;
                if let Some(file) = &source_file {
                    file.terminal();
                }
                return Err(ApiError::bad_gateway(format!(
                    "{detail}: the tracker never ran, so nothing was sent; submit again"
                )));
            }
            // With an open write, nothing short of a receipt proves where it
            // stands, a refused resend included: see the run caveat in
            // docs/features/engram-host-adapter.md.
            (AcceptanceEvaluationRunOutcome::Refused { message: words, .. }, Some(earlier)) => {
                self.keep_acceptance_evaluation_unconfirmed(
                    &authority,
                    payload_digest,
                    original,
                    Some(&earlier),
                    &format!("the identical resend was refused: {words}"),
                );
                return Err(ApiError::conflict(format!(
                    "Engram refused the identical resend: {words}. An earlier send of these verdicts has an unknown outcome, so they cannot be changed: finish and report this; the parent must read the task in the tracker"
                )));
            }
            (
                AcceptanceEvaluationRunOutcome::Locked(detail)
                | AcceptanceEvaluationRunOutcome::NeverStarted(detail),
                earlier @ Some(_),
            )
            | (AcceptanceEvaluationRunOutcome::Unknown(detail), earlier) => {
                let reason = self.keep_acceptance_evaluation_unconfirmed(
                    &authority,
                    payload_digest,
                    original,
                    earlier.as_deref(),
                    &detail,
                );
                return Err(ApiError::bad_gateway(format!(
                    "engram work evaluate: the write outcome is unknown; submit the same verdicts again ({reason})"
                )));
            }
        };

        // The tracker holds it: keep the extract wherever this exact attempt
        // still exists, whatever happened to the child meanwhile. Success is
        // answered only once that is acknowledged durable.
        let recorded_at = stamp_now();
        let recorded = AcceptanceEvaluationSubmission::Recorded {
            receipt: acceptance_evaluation_receipt_extract(&receipt),
            recorded_at: recorded_at.clone(),
        };
        if let Err(err) =
            self.settle_open_acceptance_evaluation_submission_classified(&authority, recorded)
        {
            if err.is_enqueued_durability_deadline() {
                return Err(err.at_durability_boundary(
                    DurabilityPendingOperation::AcceptanceEvaluationSubmission,
                ));
            }
            return Err(ApiError::internal(format!(
                "the tracker recorded the evaluation, but TermAl could not confirm that it persisted that ({}); submit the same verdicts again: the tracker replays them and the receipt is recovered",
                err.message
            )));
        }
        if let Some(file) = &source_file {
            file.terminal();
        }
        let (receipt, receipt_truncated) = bounded_acceptance_evaluation_receipt(receipt);
        Ok(AcceptanceEvaluationSubmitResponse {
            schema_version: ACCEPTANCE_EVALUATION_SUBMISSION_SCHEMA_VERSION,
            delegation_id: authority.delegation_id,
            work_ref: authority.target.work_ref,
            mode: authority.target.mode,
            attempt_key: authority.target.attempt_key,
            recorded_at,
            receipt,
            receipt_truncated,
        })
    }

    fn acceptance_evaluation_open_write_notice(
        &self,
        store: &EngramAuthorityStoreKey,
        work_ref: &str,
        except_delegation_id: Option<&str>,
    ) -> Option<String> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        acceptance_evaluation_open_write_notice_locked(
            &inner,
            store,
            work_ref,
            except_delegation_id,
        )
    }

    /// Makes an open write durable, or refuses. `Ok` says what runs: for a
    /// request entering from `none`, its own argument list, now `pending`; for
    /// one that finds an earlier request's write open with the same verdicts
    /// (`pending` or `unconfirmed`), that write's original argument list, which
    /// this request must treat as an unknown first send. Nothing may reach the
    /// tracker unless this returned `Ok`: a restart must find the open write,
    /// never an absent state beside a tracker write.
    pub(crate) fn begin_acceptance_evaluation_submission(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        current: AcceptanceEvaluationOpenWrite,
    ) -> Result<AcceptanceEvaluationBegun, ApiError> {
        let current_digest = current.digest()?;
        let (written, begun, dispatch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                acceptance_evaluation_attempt_index_locked(&inner, authority).ok_or_else(|| {
                    ApiError::conflict(
                        "this evaluator's delegation no longer carries its evaluation target",
                    )
                })?;
            // The root check again, under the lock that admits the first
            // write: the submit-time capture ran off the lock, and a rename or
            // a clear may have landed meanwhile. Naming commits under this
            // lock too, so whichever comes first holds: a write admitted here
            // was for the root as it was named then. An open write replays.
            if let Some((target, change)) = inner.delegations[index]
                .acceptance_evaluation
                .as_ref()
                .filter(|target| matches!(target.submission, AcceptanceEvaluationSubmission::None))
                .and_then(|target| {
                    acceptance_evaluation_root_change_locked(&inner, target)
                        .map(|change| (target, change))
                })
            {
                return Err(acceptance_evaluation_submission_root_refusal_locked(
                    &inner, target, change,
                ));
            }
            let Some(target) = inner.delegations[index].acceptance_evaluation.as_mut() else {
                return Err(ApiError::conflict(
                    "this evaluator delegation has no evaluation target",
                ));
            };
            let open = match &target.submission {
                AcceptanceEvaluationSubmission::None => None,
                AcceptanceEvaluationSubmission::Recorded { .. } => {
                    return Err(ApiError::conflict(ACCEPTANCE_EVALUATION_ALREADY_RECORDED_ERROR));
                }
                AcceptanceEvaluationSubmission::Pending {
                    payload_digest,
                    original,
                    ..
                } => Some((
                    payload_digest,
                    original,
                    "an earlier submission of these verdicts was started and its outcome never learned"
                        .to_owned(),
                )),
                AcceptanceEvaluationSubmission::Unconfirmed {
                    payload_digest,
                    original,
                    reason,
                    ..
                } => Some((payload_digest, original, reason.clone())),
            };
            let begun = match open {
                None => AcceptanceEvaluationBegun {
                    uncertain_at_entry: None,
                    payload_digest: current_digest,
                    original: current,
                },
                Some((open_digest, original, reason)) => {
                    // The evaluator's part decides: the host's part of the
                    // list may have drifted since the write was sent. A write
                    // kept without it is compared as a whole list.
                    let same_verdicts = if original.verdicts_digest.is_empty() {
                        *open_digest == current_digest
                    } else {
                        original.verdicts_digest == current.verdicts_digest
                    };
                    if !same_verdicts {
                        // The tracker may hold the open write: only its replay is safe.
                        return Err(ApiError::conflict(
                            "an earlier submission's outcome is unknown; submit exactly the same verdicts to resolve it",
                        ));
                    }
                    AcceptanceEvaluationBegun {
                        uncertain_at_entry: Some(reason),
                        payload_digest: open_digest.clone(),
                        original: if original.args.is_empty() {
                            current
                        } else {
                            original.clone()
                        },
                    }
                }
            };
            // An open write is left exactly as it is.
            let dispatch = if begun.uncertain_at_entry.is_none() {
                if let Some(history) = target.attempt_history.as_mut() {
                    // The evaluator echoed this key before acquiring admission.
                    // Pending now owns the exact submission across restart.
                    history.prepared_brief = None;
                }
                target.submission = AcceptanceEvaluationSubmission::Pending {
                    payload_digest: begun.payload_digest.clone(),
                    started_at: stamp_now(),
                    original: begun.original.clone(),
                };
                inner.mark_delegation_mutated(index);
                match self.commit_locked_with_persist_dispatch(&mut inner) {
                    Ok((_, dispatch)) => Some(dispatch),
                    Err(err) => {
                        if let Some(target) =
                            inner.delegations[index].acceptance_evaluation.as_mut()
                        {
                            target.submission = AcceptanceEvaluationSubmission::None;
                        }
                        return Err(ApiError::internal(format!(
                            "failed to persist the submission before running the tracker, so nothing was sent; submit the same verdicts again: {err:#}"
                        )));
                    }
                }
            } else {
                None
            };
            (inner.delegations[index].clone(), begun, dispatch)
        };
        // A commit only wakes the writer; a synchronous one already wrote.
        // An open write found at entry is acknowledged again all the same.
        if dispatch == Some(PersistDispatch::Synchronous) {
            return Ok(begun);
        }
        if let Err(reason) =
            self.confirm_acceptance_evaluation_submission_durable_classified(authority, &written)
        {
            if reason.is_enqueued_durability_deadline() {
                // The pending image can still commit. Keep its original
                // verdicts/attempt in memory as well; a different payload must
                // not replace it while that write remains unresolved.
                return Err(reason.at_durability_boundary(
                    DurabilityPendingOperation::AcceptanceEvaluationSubmission,
                ));
            }
            // Nothing was sent, so `none` is the truth again where this
            // request's own `pending` still stands. An earlier open write is
            // not this request's to withdraw.
            if begun.uncertain_at_entry.is_none() {
                if let Err(error) = self
                    .withdraw_own_acceptance_evaluation_pending(authority, &begun.payload_digest)
                {
                    if error.is_enqueued_durability_deadline() {
                        return Err(error);
                    }
                    // Preserve the admission failure as well as the cleanup
                    // failure. A different Pending is never ours to withdraw.
                    return Err(ApiError::internal(format!(
                        "the submission was not acknowledged as persisted before running the tracker ({}), so nothing was sent; withdrawal also could not be acknowledged ({}); submit the same verdicts again",
                        reason.message, error.message
                    )));
                }
            }
            return Err(ApiError::internal(format!(
                "the submission was not acknowledged as persisted before running the tracker ({}), so nothing was sent; submit the same verdicts again",
                reason.message
            )));
        }
        Ok(begun)
    }

    /// `commit_locked` only wakes the writer. This returns once SQLite holds
    /// the delegation with the submission state `written` carries, or says why
    /// that is not known. The acknowledgement is for an exact record, so a
    /// record that moved on for an unrelated reason (a cancel, a status
    /// refresh) would never match: while its submission state is still the
    /// one written, the record as it now stands is asked for instead, a
    /// bounded number of times within the one deadline. It blocks, so the
    /// caller must not hold the state lock.
    pub(crate) fn confirm_acceptance_evaluation_submission_durable(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        written: &DelegationRecord,
    ) -> std::result::Result<(), String> {
        self.confirm_acceptance_evaluation_submission_durable_classified(authority, written)
            .map_err(|error| error.message)
    }

    // Shared startup/reuse callers keep their existing string error contract.
    // Only the submission boundary opts this typed fact into a pending reply.
    pub(crate) fn confirm_acceptance_evaluation_submission_durable_classified(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        written: &DelegationRecord,
    ) -> std::result::Result<(), ApiError> {
        let deadline = std::time::Instant::now() + ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT;
        let written_target = written.acceptance_evaluation.as_ref();
        let mut expected = written.clone();
        let mut attempts = 1;
        loop {
            let (fence, waiter) = PersistFence::new(
                PersistFenceTarget::Delegation(Box::new(expected.clone())),
                deadline,
            );
            if self
                .persist_tx
                .send(PersistRequest::Fence(Box::new(fence)))
                .is_err()
            {
                // No writer (shutdown): write here, as a commit without one does.
                let inner = self.inner.lock().expect("state mutex poisoned");
                if !inner.delegations.iter().any(|record| *record == expected) {
                    return Err(ApiError::internal(
                        "the delegation changed before it was persisted",
                    ));
                }
                return self
                    .persist_internal_locked(&inner)
                    .map_err(|error| ApiError::internal(format!("{error:#}")));
            }
            // Same content: keep waiting. Other content: ask again below.
            let current = loop {
                let recheck = std::time::Instant::now() + ACCEPTANCE_EVALUATION_PERSIST_ACK_RECHECK;
                if let Some(result) = waiter.wait_until(recheck) {
                    // A missed deadline names how far the writer took the
                    // fence, so the refusal says which persist phase failed.
                    return result.map_err(|error| match error {
                        PersistFenceError::Deadline => ApiError::enqueued_durability_deadline(
                            format!(
                                "evaluation submission persistence is unconfirmed (Deadline: {})",
                                waiter.progress().describe()
                            ),
                            json!({
                                "delegationId": authority.delegation_id,
                                "attemptKey": authority.target.attempt_key,
                                "evaluatorSessionId": expected.child_session_id,
                            }),
                        ),
                        error => ApiError::internal(format!("{error:?}")),
                    });
                }
                let inner = self.inner.lock().expect("state mutex poisoned");
                let Some(index) = acceptance_evaluation_attempt_index_locked(&inner, authority)
                else {
                    return Err(ApiError::internal("the delegation is gone"));
                };
                if inner.delegations[index] != expected {
                    break inner.delegations[index].clone();
                }
            };
            waiter.abandon();
            if current.acceptance_evaluation.as_ref() != written_target {
                return Err(ApiError::internal(
                    "the submission state changed before it was acknowledged",
                ));
            }
            if attempts == ACCEPTANCE_EVALUATION_PERSIST_ACK_ATTEMPTS {
                return Err(ApiError::internal(format!(
                    "the delegation kept changing through {attempts} acknowledgement attempts"
                )));
            }
            attempts += 1;
            expected = current;
        }
    }

    /// A fresh evaluator whose first brief was not acknowledged as durable
    /// never starts: `spawned` is retired before any turn, so it neither runs
    /// on a record not known to be durable nor stays Running to block every
    /// later request for the task, and the request is refused as one the
    /// caller may repeat. `reason` is the acknowledgement's own error, so the
    /// refusal names the persist phase that failed.
    ///
    /// The acknowledgement was awaited off the state lock, so the evaluator is
    /// retired only if it is still exactly as spawned: Running, its evaluation
    /// untouched (a requester prompt marks it tainted under the lock before
    /// any dispatch) and its child without a runtime, message or queued
    /// prompt. One taken over meanwhile keeps running under its new owner and
    /// the request is refused without retiring it. A retirement settles the
    /// waits that already name the delegation, as a cancel does.
    pub(crate) fn retire_unacknowledged_acceptance_evaluator(
        &self,
        spawned: &DelegationRecord,
        reason: &str,
    ) -> ApiError {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&spawned.id)
            .filter(|&index| !delegation_is_terminal(inner.delegations[index].status));
        if let Some(index) = index {
            let record = &inner.delegations[index];
            let untouched = record.acceptance_evaluation == spawned.acceptance_evaluation
                && !inner
                    .acceptance_evaluation_submissions_in_flight
                    .contains_key(&spawned.id)
                && !inner
                    .delegation_followup_admissions
                    .contains_key(&spawned.id)
                && inner
                    .find_session_index(&record.child_session_id)
                    .map(|child| &inner.sessions[child])
                    .is_some_and(|child| {
                        matches!(child.runtime, SessionRuntime::None)
                            && session_message_count(child) == 0
                            && child.queued_prompts.is_empty()
                    });
            if !untouched {
                return ApiError::conflict(format!(
                    "the evaluator's first-brief durable acknowledgement failed ({reason}), but delegation `{}` was taken over before it could be retired and keeps running without the host brief; wait for it or cancel it before requesting another evaluation",
                    spawned.id
                ));
            }
            let summary = format!(
                "Not started: the first-brief durable acknowledgement failed ({reason}); no evaluator turn ran."
            );
            if let Some(lifecycle_delta) =
                mark_delegation_canceled_locked(&mut inner, index, Some(summary))
            {
                let detached_child =
                    detach_terminal_delegation_child_runtime_locked(&mut inner, index);
                let wait_refresh = refresh_delegation_waits_locked(&mut inner);
                // The waits were consumed and their resumes queued above, so the
                // handoff runs whatever the save says: a failed commit has
                // already bumped the revision and leaves memory authoritative,
                // with the write retried by the next commit, and withholding the
                // dispatch would strand a parent whose wait is gone. Should the
                // stored Running record never be rewritten, boot repair fails it.
                let revision = match self.commit_locked(&mut inner) {
                    Ok(revision) => revision,
                    Err(err) => {
                        eprintln!(
                            "acceptance evaluation> failed to persist the retirement of unacknowledged evaluator `{}`: {err:#}",
                            spawned.id
                        );
                        inner.revision
                    }
                };
                self.enqueue_delegation_refresh_locked(
                    &inner,
                    revision,
                    Some(&lifecycle_delta),
                    &detached_child,
                    &wait_refresh,
                );
                drop(inner);
                self.publish_delegation_refresh_side_effects(
                    revision,
                    Some(lifecycle_delta),
                    detached_child,
                    wait_refresh,
                );
            }
        }
        ApiError::from_status(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "the evaluator could not start: its first-brief durable acknowledgement failed ({reason}). Delegation `{}` was retired before any turn, so no evaluation ran; request the evaluation again",
                spawned.id
            ),
        )
        .with_kind(ApiErrorKind::AcceptanceEvaluationFirstBriefUnacknowledged)
    }

    fn withdraw_acceptance_evaluation_after_no_write(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        payload_digest: &str,
        send_detail: &str,
    ) -> Result<(), ApiError> {
        self.withdraw_own_acceptance_evaluation_pending(authority, payload_digest)
            .map_err(|error| {
                let detail = truncate_chars(send_detail, 1_000);
                if error.is_enqueued_durability_deadline() {
                    // Keep the typed pending response intact while preserving
                    // the known send failure in the host's bounded diagnostic.
                    eprintln!(
                        "acceptance evaluation> no-write send before withdrawal deadline: {detail}"
                    );
                    error
                } else {
                    ApiError::internal(format!("{detail}; {}", error.message))
                }
            })
    }

    /// Back to `none`, which only the request that entered from `none` may do,
    /// and only after a first send that positively recorded nothing (or before
    /// any send). It moves nothing but this request's own `pending`: never an
    /// `unconfirmed`, never another digest. Cleanup requires acknowledged
    /// durable `none`; an uncertain withdrawal restores the open state in
    /// memory and keeps its immutable source file available for replay.
    fn withdraw_own_acceptance_evaluation_pending(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        own_payload_digest: &str,
    ) -> Result<(), ApiError> {
        let (written, previous, dispatch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index =
                acceptance_evaluation_attempt_index_locked(&inner, authority).ok_or_else(|| {
                    ApiError::internal(
                        "the evaluator disappeared before withdrawal was acknowledged",
                    )
                })?;
            let target = inner.delegations[index]
                .acceptance_evaluation
                .as_mut()
                .ok_or_else(|| {
                    ApiError::internal(
                        "the evaluation target disappeared before withdrawal was acknowledged",
                    )
                })?;
            if !matches!(
                &target.submission,
                AcceptanceEvaluationSubmission::Pending { payload_digest, .. }
                    if payload_digest == own_payload_digest
            ) {
                return Err(ApiError::internal(
                    "the submission changed before withdrawal was acknowledged",
                ));
            }
            let previous =
                std::mem::replace(&mut target.submission, AcceptanceEvaluationSubmission::None);
            inner.mark_delegation_mutated(index);
            match self.commit_locked_with_persist_dispatch(&mut inner) {
                Ok((_, dispatch)) => (inner.delegations[index].clone(), previous, dispatch),
                Err(error) => {
                    if let Some(target) = inner.delegations[index].acceptance_evaluation.as_mut() {
                        target.submission = previous;
                    }
                    return Err(ApiError::internal(format!(
                        "nothing was sent, but submission withdrawal could not be persisted: {error:#}"
                    )));
                }
            }
        };
        if dispatch == PersistDispatch::Synchronous {
            return Ok(());
        }
        if let Err(error) =
            self.confirm_acceptance_evaluation_submission_durable_classified(authority, &written)
        {
            self.restore_unacknowledged_acceptance_evaluation_submission(
                authority, &written, previous,
            );
            return Err(if error.is_enqueued_durability_deadline() {
                error.at_durability_boundary(
                    DurabilityPendingOperation::AcceptanceEvaluationSubmission,
                )
            } else {
                ApiError::internal(format!(
                    "nothing was sent, but submission withdrawal is unconfirmed ({}); submit the same verdicts again",
                    error.message
                ))
            });
        }
        Ok(())
    }

    /// Keeps the write open as `unconfirmed`, carrying what it was sent as and
    /// the latest detail first in its bounded reason. If that cannot be made
    /// durable memory keeps it and the failure is logged: disk still holds the
    /// acknowledged `pending`, which reads the same.
    pub(crate) fn keep_acceptance_evaluation_unconfirmed(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        payload_digest: String,
        original: AcceptanceEvaluationOpenWrite,
        earlier: Option<&str>,
        detail: &str,
    ) -> String {
        let reason = truncate_chars(
            &match earlier {
                Some(earlier) if earlier != detail => format!("{detail}; earlier: {earlier}"),
                _ => detail.to_owned(),
            },
            1_000,
        );
        let unconfirmed = AcceptanceEvaluationSubmission::Unconfirmed {
            payload_digest,
            reason: reason.clone(),
            at: stamp_now(),
            original,
        };
        if let Err(err) = self.settle_open_acceptance_evaluation_submission(authority, unconfirmed)
        {
            eprintln!(
                "acceptance evaluation> failed to persist the unconfirmed submission of `{}`: {err}",
                authority.delegation_id
            );
        }
        reason
    }

    /// Moves an open write forwards, to `unconfirmed` or `recorded`, wherever
    /// this exact attempt still exists, and returns once that is acknowledged
    /// durable. Never backwards: `recorded` is final, and `none` is not
    /// reachable from here. `recorded` that is not acknowledged goes back to
    /// the open state it replaced: memory never says recorded while disk may
    /// not, and the identical resend recovers it.
    fn settle_open_acceptance_evaluation_submission(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        next: AcceptanceEvaluationSubmission,
    ) -> std::result::Result<(), String> {
        self.settle_open_acceptance_evaluation_submission_classified(authority, next)
            .map_err(|error| error.message)
    }

    pub(crate) fn settle_open_acceptance_evaluation_submission_classified(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        next: AcceptanceEvaluationSubmission,
    ) -> std::result::Result<(), ApiError> {
        let recorded = matches!(next, AcceptanceEvaluationSubmission::Recorded { .. });
        let (written, previous, dispatch) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = acceptance_evaluation_attempt_index_locked(&inner, authority) else {
                return Ok(());
            };
            let Some(target) = inner.delegations[index].acceptance_evaluation.as_mut() else {
                return Ok(());
            };
            if matches!(
                target.submission,
                AcceptanceEvaluationSubmission::Recorded { .. }
            ) || matches!(next, AcceptanceEvaluationSubmission::None)
            {
                return Ok(());
            }
            let previous = std::mem::replace(&mut target.submission, next);
            inner.mark_delegation_mutated(index);
            match self.commit_locked_with_persist_dispatch(&mut inner) {
                Ok((_, dispatch)) => (inner.delegations[index].clone(), previous, dispatch),
                Err(err) => {
                    if recorded {
                        if let Some(target) =
                            inner.delegations[index].acceptance_evaluation.as_mut()
                        {
                            target.submission = previous;
                        }
                    }
                    return Err(ApiError::internal(format!("{err:#}")));
                }
            }
        };
        if dispatch == PersistDispatch::Synchronous {
            return Ok(());
        }
        let confirmed =
            self.confirm_acceptance_evaluation_submission_durable_classified(authority, &written);
        if confirmed.is_err() && recorded {
            self.restore_unacknowledged_acceptance_evaluation_submission(
                authority, &written, previous,
            );
        }
        confirmed
    }

    /// Puts the open state back where the record still carries exactly the
    /// terminal disposition this request wrote, and queues that for the writer.
    fn restore_unacknowledged_acceptance_evaluation_submission(
        &self,
        authority: &AcceptanceEvaluationSubmitAuthority,
        written: &DelegationRecord,
        open: AcceptanceEvaluationSubmission,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = acceptance_evaluation_attempt_index_locked(&inner, authority) else {
            return;
        };
        let written = written
            .acceptance_evaluation
            .as_ref()
            .map(|target| &target.submission);
        let Some(target) = inner.delegations[index].acceptance_evaluation.as_mut() else {
            return;
        };
        if Some(&target.submission) != written {
            return;
        }
        target.submission = open;
        inner.mark_delegation_mutated(index);
        if let Err(err) = self.commit_locked(&mut inner) {
            eprintln!(
                "acceptance evaluation> failed to persist the restored submission state of `{}`: {err:#}",
                authority.delegation_id
            );
        }
    }
}

/// The delegation that still carries the attempt an admitted submission ran
/// against.
pub(crate) fn acceptance_evaluation_attempt_index_locked(
    inner: &StateInner,
    authority: &AcceptanceEvaluationSubmitAuthority,
) -> Option<usize> {
    inner
        .find_delegation_index(&authority.delegation_id)
        .filter(|index| {
            inner.delegations[*index]
                .acceptance_evaluation
                .as_ref()
                .is_some_and(|current| current.attempt_key == authority.target.attempt_key)
        })
}

pub(crate) fn acquire_acceptance_evaluation_permit(
    permits: Arc<tokio::sync::Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    permits.try_acquire_owned().map_err(|_| {
        ApiError::from_status(
            StatusCode::TOO_MANY_REQUESTS,
            "acceptance evaluation busy; retry the same request",
        )
    })
}

pub(crate) async fn request_session_acceptance_evaluation(
    AxumPath(parent_session_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<RequestAcceptanceEvaluationRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<AcceptanceEvaluationRequestResponse>), ApiError> {
    let Json(request) =
        request.map_err(|e| api_json_rejection("acceptance evaluation request", e))?;
    let permit =
        acquire_acceptance_evaluation_permit(ACCEPTANCE_EVALUATION_REQUEST_PERMITS.clone())?;
    // The owned permit stays with the blocking operation, even if HTTP drops.
    run_blocking_api(move || {
        let _permit = permit;
        let response = state.request_acceptance_evaluation(&parent_session_id, request)?;
        let status = match response {
            AcceptanceEvaluationRequestResponse::Spawned { .. } => StatusCode::CREATED,
            AcceptanceEvaluationRequestResponse::SameSession { .. } => StatusCode::OK,
        };
        Ok((status, Json(response)))
    })
    .await
}

pub(crate) async fn submit_session_acceptance_evaluation(
    AxumPath(child): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<SubmitAcceptanceEvaluationRequest>, JsonRejection>,
) -> Result<Json<AcceptanceEvaluationSubmitResponse>, ApiError> {
    let permits = state.acceptance_evaluation_submit_permits.clone();
    run_acceptance_evaluation_submit_request(
        child,
        state,
        request,
        permits,
        |state, child, request| state.submit_acceptance_evaluation(child, request),
    )
    .await
}

async fn run_acceptance_evaluation_submit_request(
    child: String,
    state: AppState,
    request: Result<Json<SubmitAcceptanceEvaluationRequest>, JsonRejection>,
    permits: Arc<tokio::sync::Semaphore>,
    submit: impl FnOnce(
        AppState,
        &str,
        SubmitAcceptanceEvaluationRequest,
    ) -> Result<AcceptanceEvaluationSubmitResponse, ApiError>
    + Send
    + 'static,
) -> Result<Json<AcceptanceEvaluationSubmitResponse>, ApiError> {
    let Json(request) =
        request.map_err(|e| api_json_rejection("acceptance evaluation submission", e))?;
    let permit = acquire_acceptance_evaluation_permit(permits)?;
    run_blocking_api(move || {
        let _permit = permit;
        submit(state, &child, request).map(Json)
    })
    .await
}
