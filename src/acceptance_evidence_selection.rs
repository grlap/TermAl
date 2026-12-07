// Criterion evidence discovery and selection for acceptance briefs.
// Owns explicit requester associations, exact older-record reads and the
// canonical bound-criterion closure index. Does not judge freshness or grant
// citation authority; Engram still decides whether a submitted record counts.

use crate::acceptance_evaluation::{
    ACCEPTANCE_EVALUATION_REFUSAL_EXIT_CODE, AcceptanceBriefCuts, AcceptanceEvaluationEvidence,
    AcceptanceEvaluationTask, AcceptanceEvidenceVerification, AcceptanceOmissionDetail,
    EngramAcceptanceRequirementForEvaluation, EngramShowNoteForEvaluation,
    acceptance_brief_evidence_line, acceptance_evaluation_error_envelope,
    acceptance_evidence_verification, acceptance_source_workspace,
    is_acceptance_evaluation_work_ref, is_acceptance_record_id,
};
use crate::acceptance_evaluation_api::{
    ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR, acceptance_evaluation_host_target_locked,
    acceptance_evaluation_transport_error,
};
use crate::acceptance_source::{
    ACCEPTANCE_PRIVATE_PAGE_MAX_BYTES, AcceptanceSourceBasis, AcceptanceVerificationApplicability,
    AcceptanceVerificationSourceBasis, acceptance_attempt_source_label, acceptance_source_bytes,
    acceptance_verification_basis_agrees, deserialize_acceptance_verification_applicability,
};
use crate::engram_host_adapter::{
    ENGRAM_WORK_BINDING_COMMAND_TIMEOUT, EngramAuthorityStoreKey, EngramBindingTarget,
    EngramCliOutput, EngramConnectionConfig, EngramControlErrorBody, EngramControlRequest,
    EngramTransportError, EngramTransportErrorKind, engram_decode_slice, engram_operation_timeout,
    is_engram_record_id, is_lowercase_sha256,
};
use crate::state::AppState;
use crate::wire::ApiError;
use anyhow::Result;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

// The whole obligation assessment of each indexed verification record.
#[path = "acceptance_obligation_assessment.rs"]
mod acceptance_obligation_assessment;
pub(crate) use acceptance_obligation_assessment::*;

pub(crate) const MAX_ACCEPTANCE_SELECTED_RECORDS: usize = 16;
pub(crate) const MAX_ACCEPTANCE_BINDING_EVIDENCE_PAGES: usize = 16;
pub(crate) const ACCEPTANCE_CRITERION_EVIDENCE_READ_BUDGET: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct AcceptanceEvidenceIdentity {
    pub(crate) work_id: String,
    pub(crate) work_ref: String,
    pub(crate) revision: i64,
    pub(crate) active_run_id: Option<String>,
    pub(crate) root_execution_id: Option<String>,
    pub(crate) run_generation: Option<i64>,
}

pub(crate) struct AcceptanceEvidenceDiscovery {
    pub(crate) target: Option<EngramBindingTarget>,
    pub(crate) identity: Option<AcceptanceEvidenceIdentity>,
    pub(crate) unavailable: &'static str,
}

pub(crate) fn acceptance_core_identity(
    value: &Value,
) -> Result<Option<AcceptanceEvidenceIdentity>, ApiError> {
    let work = &value["status"]["work"];
    if !work.is_object()
        || !work["short_ref"]
            .as_str()
            .is_some_and(is_acceptance_evaluation_work_ref)
    {
        return Err(ApiError::bad_gateway(
            "engram work core inspect: malformed work/run identity",
        ));
    }
    // Old projections genuinely lacking both identities cannot supply an index.
    if work.get("work_id").is_none() && work.get("active_run_id").is_none() {
        return Ok(None);
    }
    let invalid = || ApiError::bad_gateway("engram work core inspect: malformed work/run identity");
    let id = |value: &Value| -> Result<String, ApiError> {
        let text = value.as_str().ok_or_else(invalid)?;
        uuid::Uuid::parse_str(text).map_err(|_| invalid())?;
        Ok(text.to_owned())
    };
    let work_id = id(&work["work_id"])?;
    let work_ref = work["short_ref"]
        .as_str()
        .filter(|text| is_acceptance_evaluation_work_ref(text))
        .ok_or_else(invalid)?
        .to_owned();
    let revision = work["revision"]
        .as_i64()
        .filter(|revision| *revision > 0)
        .ok_or_else(invalid)?;
    let active_run = work.get("active_run_id").ok_or_else(invalid)?;
    let active_run_id = if active_run.is_null() {
        None
    } else {
        Some(id(active_run)?)
    };
    let (root_execution_id, run_generation) = if let Some(run_id) = &active_run_id {
        let run = &value["run"];
        if id(&run["work_id"])? != work_id || id(&run["run_id"])? != *run_id {
            return Err(invalid());
        }
        let root = run.get("root_execution_id").map(id).transpose()?;
        let generation = run
            .get("generation")
            .map(|value| {
                value
                    .as_i64()
                    .filter(|generation| *generation > 0)
                    .ok_or_else(invalid)
            })
            .transpose()?;
        (root, generation)
    } else {
        // Core can include its latest historical run when none is active.
        // Validate that association without adopting it as current authority.
        if let Some(run) = value.get("run").filter(|run| !run.is_null()) {
            if id(&run["work_id"])? != work_id {
                return Err(invalid());
            }
            id(&run["run_id"])?;
        }
        (None, None)
    };
    Ok(Some(AcceptanceEvidenceIdentity {
        work_id,
        work_ref,
        revision,
        active_run_id,
        root_execution_id,
        run_generation,
    }))
}

pub(crate) fn validate_acceptance_projection_identity(
    work: &Value,
    identity: &AcceptanceEvidenceIdentity,
) -> Result<(), ApiError> {
    if work
        .get("short_ref")
        .is_some_and(|value| value.as_str() != Some(&identity.work_ref))
        || work
            .get("revision")
            .is_some_and(|value| value.as_i64() != Some(identity.revision))
        || work
            .get("work_id")
            .is_some_and(|value| value.as_str() != Some(&identity.work_id))
        || work.get("active_run_id").is_some_and(|value| match value {
            Value::Null => identity.active_run_id.is_some(),
            Value::String(run) => identity.active_run_id.as_ref() != Some(run),
            _ => true,
        })
    {
        return Err(ApiError::conflict(
            "the task's canonical work/run identity changed while evidence was read; request a new evaluation",
        ));
    }
    Ok(())
}

/// Agent receipts have operation-specific headers. Their scalar task/run
/// basis is separate from the project catalog cut used by notes cursors.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct AcceptanceAgentEvidenceBasis {
    pub(crate) acceptance_basis: i64,
    pub(crate) evidence_basis: i64,
}

#[derive(Deserialize)]
struct AcceptanceContractIdentity {
    short_ref: String,
    revision: i64,
}

pub(crate) fn acceptance_full_contract_identity(
    full: &Value,
    identity: &AcceptanceEvidenceIdentity,
) -> Result<(), ApiError> {
    let contract: AcceptanceContractIdentity = serde_json::from_value(full["work"].clone())
        .map_err(|_| {
            ApiError::bad_gateway("engram work show --full: malformed contract identity")
        })?;
    if contract.short_ref != identity.work_ref || contract.revision != identity.revision {
        return Err(ApiError::conflict(
            "engram work show --full: contract identity changed during discovery",
        ));
    }
    validate_acceptance_projection_identity(&full["work"], identity)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct AcceptanceNotesWindow {
    pub(crate) selection: String,
    pub(crate) order: String,
    pub(crate) newer: u64,
    pub(crate) older: u64,
    pub(crate) shown: u64,
    pub(crate) total: u64,
    pub(crate) after: Option<String>,
    pub(crate) includes_gates: bool,
    pub(crate) read_cut: AcceptanceNotesCatalogCut,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct AcceptanceNotesCatalogCut {
    pub(crate) project_position: i64,
    pub(crate) observed_at: String,
    pub(crate) valid_until_ms: Option<i64>,
}

pub(crate) fn acceptance_initial_evidence_basis(
    show: &Value,
    identity: &AcceptanceEvidenceIdentity,
) -> Result<AcceptanceAgentEvidenceBasis, ApiError> {
    let work = &show["status"]["work"];
    if work["short_ref"].as_str() != Some(identity.work_ref.as_str()) {
        return Err(ApiError::conflict(
            "engram work show: initial carrier has a missing or inconsistent work reference",
        ));
    }
    validate_acceptance_projection_identity(work, identity)?;
    let basis: AcceptanceAgentEvidenceBasis = serde_json::from_value(show.clone())
        .map_err(|_| ApiError::bad_gateway("engram work show: malformed initial evidence basis"))?;
    if !(1..=identity.revision).contains(&basis.acceptance_basis) || basis.evidence_basis < 0 {
        return Err(ApiError::conflict(
            "the task revision changed after the opening core identity; request a new evaluation",
        ));
    }
    Ok(basis)
}

pub(crate) fn acceptance_notes_window(page: &Value) -> Result<AcceptanceNotesWindow, ApiError> {
    let invalid =
        || ApiError::bad_gateway("engram work show notes continuation: malformed catalog window");
    let window: AcceptanceNotesWindow =
        serde_json::from_value(page["notes_window"].clone()).map_err(|_| invalid())?;
    let notes = page["notes"].as_array().ok_or_else(invalid)?;
    if window.selection != "newest_first"
        || window.order != "oldest_first"
        || !window.includes_gates
        || window.shown != notes.len() as u64
        || window
            .newer
            .checked_add(window.shown)
            .and_then(|n| n.checked_add(window.older))
            != Some(window.total)
        || window.read_cut.project_position < 0
        || window.read_cut.observed_at.is_empty()
        || window
            .read_cut
            .valid_until_ms
            .is_some_and(|until| until <= 0)
        || !page["notes_window"]
            .as_object()
            .is_some_and(|object| object.contains_key("after"))
        || window
            .after
            .as_ref()
            .is_some_and(|token| token.is_empty() || token.len() > 8192)
        || (window.older == 0) != window.after.is_none()
    {
        return Err(invalid());
    }
    Ok(window)
}

pub(crate) fn acceptance_compact_notes_carrier(
    page: &Value,
    identity: &AcceptanceEvidenceIdentity,
    basis: &AcceptanceAgentEvidenceBasis,
    previous: &AcceptanceNotesWindow,
    seen: &BTreeSet<String>,
) -> Result<AcceptanceNotesWindow, ApiError> {
    let malformed =
        || ApiError::bad_gateway("engram work show notes continuation: malformed compact header");
    let work = page
        .get("work")
        .filter(|work| work.is_object())
        .ok_or_else(malformed)?;
    work.get("short_ref")
        .and_then(Value::as_str)
        .filter(|reference| is_acceptance_evaluation_work_ref(reference))
        .ok_or_else(malformed)?;
    validate_acceptance_projection_identity(work, identity).map_err(|_| {
        ApiError::conflict("engram work show notes continuation: canonical work identity changed")
    })?;
    // A variant may expose extra assertions. Absence is allowed, but an
    // explicit null, wrong type or contradictory duplicate is not absence.
    if let Some(status) = page.get("status") {
        let duplicate = status
            .get("work")
            .filter(|work| work.is_object())
            .ok_or_else(malformed)?;
        validate_acceptance_projection_identity(duplicate, identity).map_err(|_| {
            ApiError::conflict(
                "engram work show notes continuation: contradictory duplicate identity",
            )
        })?;
    }
    for (field, expected) in [
        ("acceptance_basis", basis.acceptance_basis),
        ("evidence_basis", basis.evidence_basis),
    ] {
        if page
            .get(field)
            .is_some_and(|value| value.as_i64() != Some(expected))
        {
            return Err(ApiError::conflict(
                "engram work show notes continuation: task or evidence basis changed",
            ));
        }
    }
    let window = acceptance_notes_window(page)?;
    // Engram counts newly appended records in both total and newer. Only
    // the prefix through the preceding page's cursor belongs to this read.
    let previous_oldest = previous
        .total
        .checked_sub(previous.newer)
        .and_then(|end| end.checked_sub(previous.shown));
    let boundary = window.total - window.newer;
    if window.total < previous.total
        || previous_oldest != Some(boundary)
        || window.shown == 0
        || window
            .after
            .as_ref()
            .is_some_and(|token| seen.contains(token))
    {
        return Err(ApiError::conflict(
            "engram work show notes continuation: catalog cut, counts or cursor changed",
        ));
    }
    Ok(window)
}

pub(crate) fn acceptance_criterion_evidence_read_timeout(
    deadline: std::time::Instant,
    now: &impl Fn() -> std::time::Instant,
) -> Result<Duration, ApiError> {
    // A lock retry spends this same operation window. The discovery budget
    // controls admission of the next call, never an earlier abort of a call
    // that was already admitted.
    let remaining = deadline.saturating_duration_since(now());
    if remaining.is_zero() {
        return Err(ApiError::conflict(
            "criterion evidence read budget was spent; no evaluation was started",
        ));
    }
    Ok(engram_operation_timeout(
        remaining.min(ENGRAM_WORK_BINDING_COMMAND_TIMEOUT),
    ))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceCriterionEvidenceRequest {
    pub(crate) criterion: usize,
    pub(crate) locators: Vec<String>,
}

/// Private discovery hints, bound by their target's canonical work/run identity.
/// Bodies are never retained here: every fresh preparation reads them again.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcceptanceSelectedEvidence {
    pub(crate) criterion: usize,
    pub(crate) criterion_text: String,
    pub(crate) locators: Vec<String>,
}

pub(crate) fn carry_acceptance_evidence_selection(
    old: &[AcceptanceSelectedEvidence],
    task: &AcceptanceEvaluationTask,
    disclosures: &mut Vec<String>,
) -> Result<Vec<AcceptanceCriterionEvidenceRequest>, ApiError> {
    let all = old
        .iter()
        .map(|row| AcceptanceCriterionEvidenceRequest {
            criterion: row.criterion,
            locators: row.locators.clone(),
        })
        .collect::<Vec<_>>();
    validate_acceptance_criterion_evidence_request(&all)?;
    Ok(old.iter().filter_map(|row| {
        if task.criteria.get(row.criterion - 1) == Some(&row.criterion_text) {
            Some(AcceptanceCriterionEvidenceRequest {
                criterion: row.criterion, locators: row.locators.clone(),
            })
        } else {
            let reason = if row.criterion > task.criteria.len() {
                "the criterion is no longer present"
            } else { "its text changed since the selection" };
            disclosures.push(format!("The requester's evidence selection for criterion {} was not carried: {reason}.", row.criterion));
            None
        }
    }).collect())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcceptanceCriterionEvidence {
    pub(crate) criterion: usize,
    pub(crate) locators: Vec<String>,
    pub(crate) association: String,
}

pub(crate) fn acceptance_canonical_index_unavailable(
    task: &mut AcceptanceEvaluationTask,
    reason: &str,
) {
    for binding in &task.bindings {
        task.criterion_evidence.push(AcceptanceCriterionEvidence {
            criterion: binding.criterion,
            locators: Vec::new(),
            association: format!(
                "canonical index unavailable: {reason}; read proof through existing tracker tools"
            ),
        });
    }
    task.criterion_evidence.sort_by_key(|row| row.criterion);
}

pub(crate) fn acceptance_binding_read_unsupported(error: &EngramTransportError) -> bool {
    error.kind == EngramTransportErrorKind::Remote
        && (matches!(
            error.code.as_deref(),
            Some("unsupported_operation" | "unknown_operation")
        ) || (error.code.as_deref() == Some("invalid_request")
            && error
                .message
                .contains("unknown variant `acceptance_binding_read`")))
}

pub(crate) fn acceptance_core_inspect_unsupported(error: &EngramTransportError) -> bool {
    (error.kind == EngramTransportErrorKind::Remote
        && matches!(
            error.code.as_deref(),
            Some("unsupported_operation" | "unknown_operation")
        ))
        || (error.kind == EngramTransportErrorKind::Transport
            && (error.message.contains("unrecognized subcommand 'inspect'")
                || error.message.contains("unrecognized subcommand 'core'")))
}

fn acceptance_binding_read_error(error: EngramTransportError) -> ApiError {
    if error.kind == EngramTransportErrorKind::Remote
        && matches!(
            error.code.as_deref(),
            Some(
                "acceptance_binding_read_wrong_revision"
                    | "acceptance_binding_read_wrong_run"
                    | "acceptance_binding_read_stale_cut"
                    | "control_session_not_bound"
                    | "control_session_token_mismatch"
                    | "control_connection_superseded"
                    | "invalid_control_session"
            )
        )
    {
        ApiError::conflict(format!(
            "canonical criterion evidence basis or authority changed ({}); request a new evaluation",
            error.code.as_deref().unwrap_or("unknown")
        ))
    } else {
        acceptance_evaluation_transport_error("acceptance_binding_read", error)
    }
}

pub(crate) fn validate_acceptance_criterion_evidence_request(
    links: &[AcceptanceCriterionEvidenceRequest],
) -> Result<(), ApiError> {
    let mut criteria = BTreeSet::new();
    let mut records = BTreeSet::new();
    for link in links {
        if link.criterion == 0
            || !criteria.insert(link.criterion)
            || link.locators.is_empty()
            || link.locators.len() > MAX_ACCEPTANCE_SELECTED_RECORDS
            || link.locators.iter().collect::<BTreeSet<_>>().len() != link.locators.len()
        {
            return Err(ApiError::bad_request(
                "criterionEvidence needs distinct positive criterion positions and at least one locator per criterion",
            ));
        }
        for locator in &link.locators {
            if !is_acceptance_record_id(locator) {
                return Err(ApiError::bad_request(
                    "criterionEvidence locators must be full 32- or 64-character lowercase hexadecimal record ids; prefixes and inherited member locators are unsupported",
                ));
            }
            records.insert(locator);
        }
    }
    if links.len() > MAX_ACCEPTANCE_SELECTED_RECORDS
        || records.len() > MAX_ACCEPTANCE_SELECTED_RECORDS
    {
        return Err(ApiError::bad_request(
            "criterionEvidence may select at most 16 criteria and 16 distinct records",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn read_requested_acceptance_evidence(
    task: &mut AcceptanceEvaluationTask,
    links: &[AcceptanceCriterionEvidenceRequest],
    connection: &EngramConnectionConfig,
    show_args: &[String],
    read: &impl Fn(&EngramConnectionConfig, &[String], Duration) -> Result<Value, EngramTransportError>,
    deadline: std::time::Instant,
    now: &impl Fn() -> std::time::Instant,
) -> Result<(), ApiError> {
    read_acceptance_selected_evidence(
        task, links, connection, show_args, read, deadline, now, None,
    )
}

pub(crate) fn is_acceptance_selected_note_read(args: &[&str]) -> bool {
    // Work actor/session attribution precedes the verb's subcommand. Match
    // only the exact selected-read tail, never strings in attribution values.
    args.first() == Some(&"work")
        && matches!(args.get(args.len().saturating_sub(5)..),
            Some(["show", _, "--note", locator, "--json"])
                if is_acceptance_record_id(locator))
}

pub(crate) fn decode_acceptance_selected_cli_output(
    output: EngramCliOutput,
) -> Result<Value, EngramTransportError> {
    if output.success {
        return engram_decode_slice(&output.stdout, "invalid Engram selected record response");
    }
    // Engram JSON work-word refusals use exit1 and a whole stderr envelope.
    // Never infer a selection refusal from prose, a crash or a usage exit.
    // Only this documented selection code changes classification; discard
    // producer bodies/details instead of retaining them in the typed error.
    if output.exit.code() == Some(ACCEPTANCE_EVALUATION_REFUSAL_EXIT_CODE)
        && acceptance_evaluation_error_envelope(&output.stderr)
            .is_some_and(|(code, _, _)| code == "work_note_reference_invalid")
    {
        return Err(EngramTransportError::remote(EngramControlErrorBody {
            code: "work_note_reference_invalid".to_owned(),
            message: "selected record reference is invalid".to_owned(),
        }));
    }
    Err(EngramTransportError::transport(
        "Engram selected record read failed",
    ))
}

fn acceptance_selected_record_error(
    locator: &str,
    status: StatusCode,
    reason: &'static str,
    remedy: &'static str,
) -> ApiError {
    // Only the validated requested locator and host-static text are exposed.
    // Decoder and transport error bodies can contain private evidence.
    ApiError::from_status(
        status,
        format!("selected evidence {locator}: {reason}; {remedy}"),
    )
}

pub(crate) fn validate_acceptance_selected_record(
    result: &Value,
    work_ref: &str,
    locator: &str,
) -> Result<(EngramShowNoteForEvaluation, String), ApiError> {
    let refusal = |reason, remedy| {
        acceptance_selected_record_error(locator, StatusCode::CONFLICT, reason, remedy)
    };
    if result.get("work_ref").and_then(Value::as_str) != Some(work_ref) {
        return Err(acceptance_selected_record_error(
            locator,
            StatusCode::BAD_GATEWAY,
            "receipt belongs to another task",
            "select a correct record of this task",
        ));
    }
    let mut note: EngramShowNoteForEvaluation = serde_json::from_value(result["note"].clone())
        .map_err(|_| {
            acceptance_selected_record_error(
                locator,
                StatusCode::BAD_GATEWAY,
                "invalid record",
                "retry the exact record read or select a correct record",
            )
        })?;
    if note.locator != locator {
        return Err(refusal(
            "locator mismatch",
            "select the correct full record locator",
        ));
    }
    if note.body_omitted {
        return Err(refusal(
            "body omitted",
            "select a smaller whole proof record",
        ));
    }
    if note.summary_truncated {
        return Err(refusal(
            "summary truncated",
            "select a smaller whole proof record",
        ));
    }
    let summary = note
        .summary
        .take()
        .ok_or_else(|| refusal("no readable body", "select a smaller whole proof record"))?;
    if summary.len() > 16 * 1024 {
        return Err(ApiError::conflict(format!(
            "selected evidence {locator}: body exceeds the brief read bound ({} UTF-8 bytes; limit {} bytes); select a smaller whole proof record",
            summary.len(),
            16 * 1024,
        )));
    }
    Ok((note, summary))
}

fn merge_acceptance_selected_refusal(refusals: Option<ApiError>, error: ApiError) -> ApiError {
    if let Some(mut first) = refusals {
        // Keep the first failure's HTTP class, as the former early return did.
        first.message.push('\n');
        first.message.push_str(&error.message);
        first
    } else {
        error
    }
}

fn collect_acceptance_selected_refusal(refusals: &mut Option<ApiError>, error: ApiError) {
    *refusals = Some(merge_acceptance_selected_refusal(refusals.take(), error));
}

pub(crate) fn read_acceptance_selected_evidence(
    task: &mut AcceptanceEvaluationTask,
    links: &[AcceptanceCriterionEvidenceRequest],
    connection: &EngramConnectionConfig,
    show_args: &[String],
    read: &impl Fn(&EngramConnectionConfig, &[String], Duration) -> Result<Value, EngramTransportError>,
    deadline: std::time::Instant,
    now: &impl Fn() -> std::time::Instant,
    mut disclosed_drops: Option<&mut Vec<String>>,
) -> Result<(), ApiError> {
    if links.is_empty() {
        return Ok(());
    }
    if links
        .iter()
        .any(|link| link.criterion > task.criteria.len())
    {
        return Err(ApiError::bad_request(
            "criterionEvidence names a criterion not present on this task",
        ));
    }
    let mut fetched = BTreeSet::new();
    let mut unusable = BTreeSet::new();
    let mut refusals = None;
    for link in links {
        for locator in &link.locators {
            if !fetched.insert(locator.clone()) {
                continue;
            }
            // Exact reads replace even a visible summary: the brief needs the
            // stored record, not whichever fragment the newest window held.
            let mut args = show_args.to_vec();
            args.truncate(
                args.iter()
                    .position(|arg| arg == "--notes")
                    .expect("show args contain notes"),
            );
            args.extend(["--note".to_owned(), locator.clone(), "--json".to_owned()]);
            let timeout = acceptance_criterion_evidence_read_timeout(deadline, now)
                .map_err(|error| merge_acceptance_selected_refusal(refusals.take(), error))?;
            let result = match read(connection, &args, timeout) {
                Ok(result) => result,
                Err(error)
                    if error.kind == EngramTransportErrorKind::Remote
                        && error.code.as_deref() == Some("work_note_reference_invalid") =>
                {
                    collect_acceptance_selected_refusal(
                        &mut refusals,
                        acceptance_selected_record_error(
                            locator,
                            StatusCode::BAD_REQUEST,
                            "record does not belong to this task",
                            "select a record of this task",
                        ),
                    );
                    continue;
                }
                Err(error) => {
                    // An unavailable read is not a definitive invalid selection.
                    // Retain the existing gateway class and stop, without echoing
                    // the transport's potentially body-sensitive error message.
                    let reason = match error.kind {
                        EngramTransportErrorKind::LocalState => {
                            "exact record reader is unavailable"
                        }
                        EngramTransportErrorKind::Deadline => "exact record read deadline exceeded",
                        EngramTransportErrorKind::Transport => "exact record read transport failed",
                        EngramTransportErrorKind::Protocol => "invalid exact record response",
                        EngramTransportErrorKind::Remote => {
                            "producer refused the exact record read"
                        }
                        #[cfg(test)]
                        EngramTransportErrorKind::Backoff => "exact record reader is in backoff",
                    };
                    return Err(merge_acceptance_selected_refusal(
                        refusals,
                        acceptance_selected_record_error(
                            locator,
                            StatusCode::BAD_GATEWAY,
                            reason,
                            "retry the exact record read after resolving the reader failure",
                        ),
                    ));
                }
            };
            let (note, summary) =
                match validate_acceptance_selected_record(&result, &task.work_ref, locator) {
                    Ok(record) => record,
                    Err(error) => {
                        collect_acceptance_selected_refusal(&mut refusals, error);
                        continue;
                    }
                };
            // A validated whole exact receipt explicitly marked non-holder is a
            // definitive non-citable record. Missing, malformed, partial or
            // failed reads remain errors; none proves an unusable selection.
            if note.non_holder && disclosed_drops.is_some() {
                unusable.insert(locator.clone());
                continue;
            }
            if note.non_holder {
                collect_acceptance_selected_refusal(
                    &mut refusals,
                    acceptance_selected_record_error(
                        locator,
                        StatusCode::CONFLICT,
                        "non-holder record is not citable",
                        "quote its proof in a current-run holder note",
                    ),
                );
                continue;
            }
            let is_verification = note.kind.as_str() == Some("verification");
            // The exact read already returned the assessment's first page, or
            // showed there is none (kept as null, so it is not read again).
            // Any other value is kept as read: the assessment reader reports
            // it as a malformed page, never as no assessment.
            if is_verification {
                let assessment = result
                    .pointer("/note/assessment")
                    .cloned()
                    .unwrap_or(Value::Null);
                task.assessment_first_pages
                    .retain(|(read, _)| read != locator);
                task.assessment_first_pages
                    .push((locator.clone(), assessment));
            }
            let evidence = AcceptanceEvaluationEvidence {
                locator: note.locator,
                kind: if is_verification {
                    "verification"
                } else {
                    match note.family.as_str() {
                        Some("notes") => "note",
                        Some("gates") => "gate",
                        Some("observations") => "observation",
                        _ => "record",
                    }
                }
                .to_owned(),
                by: note.by,
                created_at: note.created_at,
                body_bytes: note.body_bytes,
                summary: Some(summary),
                non_holder: false,
                cut_by_tracker: false,
                verification: is_verification
                    .then(|| {
                        note.verification
                            .as_ref()
                            .and_then(acceptance_evidence_verification)
                    })
                    .flatten(),
            };
            if let Some(manifest) = &mut task.evidence_recovery {
                manifest
                    .selected_records
                    .insert(locator.clone(), Arc::new(result));
            }
            if let Some(window_entry) = task
                .evidence
                .iter_mut()
                .find(|entry| entry.locator == *locator)
            {
                *window_entry = evidence.clone();
            }
            task.indexed_evidence.push(evidence);
        }
        let locators = link
            .locators
            .iter()
            .filter(|locator| !unusable.contains(*locator))
            .cloned()
            .collect::<Vec<_>>();
        if let Some(disclosures) = disclosed_drops.as_mut() {
            for locator in link
                .locators
                .iter()
                .filter(|locator| unusable.contains(*locator))
            {
                disclosures.push(format!("The requester's evidence selection for criterion {} was not carried for record {locator}: the exact record is non-holder and cannot be cited.", link.criterion));
            }
        }
        if !locators.is_empty() {
            task.criterion_evidence.push(AcceptanceCriterionEvidence {
                criterion: link.criterion,
                locators,
                association: "requester".to_owned(),
            });
        }
    }
    if let Some(error) = refusals {
        // No evaluator may receive the successfully read subset of a refused
        // selection. Only invalid records are aggregated; no extra reads occur.
        return Err(error);
    }
    // A targeted record read is not a snapshot of the run. Revalidate the
    // task's bases after all reads; never mix proof across a moving item.
    let current = read(
        connection,
        show_args,
        acceptance_criterion_evidence_read_timeout(deadline, now)?,
    )
    .map_err(|error| {
        acceptance_evaluation_transport_error("engram work show evidence revalidation", error)
    })?;
    validate_acceptance_evidence_basis(task, &current)
}

pub(crate) fn validate_acceptance_evidence_basis(
    task: &AcceptanceEvaluationTask,
    current: &Value,
) -> Result<(), ApiError> {
    if let Some(identity) = &task.canonical_identity {
        validate_acceptance_projection_identity(&current["status"]["work"], identity)?;
    }
    if current["acceptance_basis"].as_i64() != Some(task.acceptance_basis)
        || current["evidence_basis"].as_i64() != Some(task.evidence_basis)
        || current
            .pointer("/status/work/short_ref")
            .and_then(Value::as_str)
            != Some(task.work_ref.as_str())
        || current
            .pointer("/status/work/active_run_id")
            .is_some_and(|value| {
                value.as_str()
                    != task
                        .canonical_identity
                        .as_ref()
                        .and_then(|identity| identity.active_run_id.as_deref())
                        .or(task.active_run_id.as_deref())
            })
        || current
            .pointer("/status/work/work_id")
            .is_some_and(|value| {
                value.as_str()
                    != task
                        .canonical_identity
                        .as_ref()
                        .map(|identity| identity.work_id.as_str())
                        .or(task.work_id.as_deref())
            })
    {
        return Err(ApiError::conflict(
            "the task or its evidence changed while criterion evidence was read; request a new evaluation",
        ));
    }
    Ok(())
}

// Requester associations come only from validated whole exact-record reads.
// Their bodies are mandatory; canonical discovery projections remain context.
pub(crate) fn acceptance_selected_proof_locators(
    task: &AcceptanceEvaluationTask,
) -> BTreeSet<&str> {
    task.criterion_evidence
        .iter()
        .filter(|row| row.association == "requester")
        .flat_map(|row| row.locators.iter().map(String::as_str))
        .collect()
}

// Keep exact proof text as data, with a fence longer than any run in its body.
// The framing is included in the renderer's normal UTF-8 budget.
pub(crate) fn acceptance_brief_verbatim_body(body: &str) -> String {
    let fence_len = body.split(|c| c != '`').map(str::len).max().unwrap_or(0) + 1;
    let fence = "`".repeat(fence_len.max(3));
    format!("\n{fence}text\n{body}\n{fence}")
}

pub(crate) fn render_acceptance_criterion_evidence(
    task: &AcceptanceEvaluationTask,
    detail: AcceptanceOmissionDetail,
    fully_rendered: &BTreeSet<String>,
    same_session: bool,
) -> String {
    if task.criterion_evidence.is_empty() {
        return String::new();
    }
    let selected = acceptance_selected_proof_locators(task);
    let omission_notice = if detail == AcceptanceOmissionDetail::Minimal {
        let unavailable = task
            .criterion_evidence
            .iter()
            .any(|row| row.association.starts_with("canonical index unavailable"));
        Some(format!(
            "Criterion evidence details not shown to fit the complete criteria. {}{}\n",
            if same_session {
                "Read the evidence with your own permitted show tools before judging it."
            } else {
                "Associations and bodies omitted from this brief were not given to you; where a verdict depends on them, give insufficient-evidence."
            },
            if unavailable {
                " The canonical index was unavailable; no original closure was inferred."
            } else {
                ""
            }
        ))
    } else {
        None
    };
    if selected.is_empty() {
        if let Some(notice) = omission_notice {
            return notice;
        }
    }
    let mut lines = vec![
        "Criterion evidence index (associations guide discovery; they do not establish a pass):"
            .to_owned(),
    ];
    let mut shown = BTreeSet::new();
    for criterion in 1..=task.criteria.len() {
        let rows: Vec<_> = task
            .criterion_evidence
            .iter()
            .filter(|row| {
                row.criterion == criterion
                    && (detail != AcceptanceOmissionDetail::Minimal
                        || row.association == "requester")
            })
            .collect();
        if rows.is_empty() && detail != AcceptanceOmissionDetail::Minimal {
            lines.push(format!("  Criterion {criterion}: no explicit or canonical association supplied; this does not mean evidence is absent."));
        }
        for row in rows {
            lines.push(format!(
                "  Criterion {criterion}: {} ({})",
                row.locators.join(", "),
                row.association
            ));
            for locator in &row.locators {
                if !shown.insert(locator) || fully_rendered.contains(locator) {
                    continue;
                }
                if let Some(evidence) = task
                    .indexed_evidence
                    .iter()
                    .chain(task.evidence.iter())
                    .find(|entry| &entry.locator == locator)
                {
                    lines.push(
                        acceptance_brief_evidence_line(
                            evidence,
                            detail == AcceptanceOmissionDetail::Compact
                                && !selected.contains(locator.as_str()),
                            task.judged_source(),
                            selected.contains(locator.as_str()),
                        )
                        .0,
                    );
                }
            }
        }
    }
    if let Some(notice) = omission_notice {
        if task
            .criterion_evidence
            .iter()
            .any(|row| row.association != "requester")
        {
            lines.push(notice);
        }
    }
    lines.push("An original closure records what satisfied an obligation then; it does not prove that the check is current. Verify its source, command and result before a verdict. Captured notes-window omission counts may include records read separately in this index.\n".to_owned());
    lines.join("\n")
}

pub(crate) fn acceptance_criterion_evidence_cuts(
    task: &AcceptanceEvaluationTask,
    cuts: &mut AcceptanceBriefCuts,
    detail: AcceptanceOmissionDetail,
    fully_rendered: &BTreeSet<String>,
) {
    for evidence in &task.indexed_evidence {
        if !fully_rendered.contains(&evidence.locator)
            && !cuts.left_out.contains(&evidence.locator)
            && !cuts.clipped.contains(&evidence.locator)
            && !cuts.cut_by_tracker.contains(&evidence.locator)
        {
            cuts.left_out.push(evidence.locator.clone());
        }
    }
    let selected = acceptance_selected_proof_locators(task);
    for locator in task
        .criterion_evidence
        .iter()
        .filter(|row| detail != AcceptanceOmissionDetail::Minimal || row.association == "requester")
        .flat_map(|row| &row.locators)
        .collect::<BTreeSet<_>>()
    {
        if fully_rendered.contains(locator) {
            continue;
        }
        let Some(evidence) = task
            .indexed_evidence
            .iter()
            .chain(task.evidence.iter())
            .find(|entry| &entry.locator == locator)
        else {
            continue;
        };
        let clipped = acceptance_brief_evidence_line(
            evidence,
            detail == AcceptanceOmissionDetail::Compact && !selected.contains(locator.as_str()),
            task.judged_source(),
            selected.contains(locator.as_str()),
        )
        .1;
        cuts.left_out.retain(|entry| entry != locator);
        if !clipped {
            cuts.clipped.retain(|entry| entry != locator);
        } else if !cuts.clipped.contains(locator) {
            cuts.clipped.push(locator.clone());
        }
        if evidence.cut_by_tracker && !cuts.cut_by_tracker.contains(locator) {
            cuts.cut_by_tracker.push(locator.clone());
        } else if !evidence.cut_by_tracker && !clipped {
            cuts.cut_by_tracker.retain(|entry| entry != locator);
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceBasis {
    pub(crate) project_id: String,
    pub(crate) work_id: String,
    pub(crate) work_revision: i64,
    pub(crate) run_id: String,
    pub(crate) run_cut: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidencePage {
    pub(crate) basis: AcceptanceBindingEvidenceBasis,
    pub(crate) total: usize,
    pub(crate) earlier: usize,
    pub(crate) shown: usize,
    pub(crate) omitted: usize,
    pub(crate) rows: Vec<AcceptanceBindingEvidenceRow>,
    pub(crate) continuation: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceRow {
    pub(crate) criterion: usize,
    pub(crate) binding: Option<AcceptanceBindingEvidenceBinding>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceBinding {
    pub(crate) requirement: EngramAcceptanceRequirementForEvaluation,
    pub(crate) obligation: Option<AcceptanceBindingEvidenceObligation>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceObligation {
    pub(crate) obligation_id: String,
    pub(crate) definition: String,
    pub(crate) work_revision: i64,
    pub(crate) rule: Value,
    pub(crate) triggering_observation: String,
    pub(crate) trigger_position: i64,
    pub(crate) definition_position: i64,
    pub(crate) state: String,
    pub(crate) resolution: Option<AcceptanceBindingEvidenceResolution>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceResolution {
    pub(crate) record: String,
    pub(crate) position: i64,
    pub(crate) kind: String,
    pub(crate) satisfaction: Option<AcceptanceBindingEvidenceSatisfaction>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceSatisfaction {
    pub(crate) evaluated_cut: i64,
    pub(crate) verification: AcceptanceBindingEvidenceVerification,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceVerification {
    /// Returned as stored; informational metadata never creates eligibility.
    #[serde(
        default,
        deserialize_with = "deserialize_acceptance_verification_applicability"
    )]
    pub(crate) applicability: Option<AcceptanceVerificationApplicability>,
    pub(crate) record: String,
    pub(crate) position: i64,
    pub(crate) check_kind: String,
    pub(crate) check_fingerprint: String,
    pub(crate) result: String,
    pub(crate) source_basis: AcceptanceVerificationSourceBasis,
    /// For a bound record, the original's producer: its position is on the
    /// original's run, not this one.
    pub(crate) producer: AcceptanceBindingEvidenceProducer,
    /// Present only on a record Engram bound from a check run on another item
    /// (`verification_bind`, `engram_verification_bind.rs`); absent on every
    /// native record.
    #[serde(default)]
    pub(crate) bound: Option<AcceptanceBindingEvidenceBound>,
}

/// Where a bound record's check ran and how it was bound to this item, as
/// Engram's `acceptance_binding_read` serves it. Every field is declared so an
/// unknown one is refused; this reader uses the ones that place the original.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceBound {
    /// The original native verification.
    pub(crate) verification: String,
    /// The original's item.
    pub(crate) work_ref: String,
    /// The original's run, on whose feed `original_position` and the
    /// producer's position lie.
    #[allow(dead_code)]
    pub(crate) run: Value,
    pub(crate) original_position: i64,
    pub(crate) original_basis: AcceptanceVerificationSourceBasis,
    #[allow(dead_code)]
    pub(crate) original_completed_at: String,
    #[allow(dead_code)]
    pub(crate) binder: Value,
    #[allow(dead_code)]
    pub(crate) bound_at: String,
    /// The target run's sighting the binding stood on.
    pub(crate) sighting: String,
    #[allow(dead_code)]
    pub(crate) measurement: Value,
    #[allow(dead_code)]
    #[serde(default)]
    pub(crate) criteria: Vec<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptanceBindingEvidenceProducer {
    pub(crate) record: String,
    pub(crate) position: i64,
    pub(crate) outcome: String,
}

impl AppState {
    pub(crate) fn acceptance_evidence_discovery_target(
        &self,
        session_id: &str,
        store: &EngramAuthorityStoreKey,
    ) -> Result<AcceptanceEvidenceDiscovery, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let target = Self::engram_source_root_target_locked(&inner, session_id)
            .map_err(ApiError::conflict)?;
        let mut discovery = AcceptanceEvidenceDiscovery {
            target: None,
            identity: None,
            unavailable: "no existing host work-session association",
        };
        let Some(target) = target else {
            return Ok(discovery);
        };
        if target.settings.authority_store_key.as_ref() != Some(store) {
            return Err(ApiError::conflict(
                "criterion binding evidence authority belongs to another tracker store",
            ));
        }
        discovery.target = Some(target);
        discovery.unavailable = "core receipt has no work/run identity";
        Ok(discovery)
    }

    pub(crate) fn revalidate_acceptance_discovery_authority(
        &self,
        session_id: &str,
        store: &EngramAuthorityStoreKey,
        discovery: &AcceptanceEvidenceDiscovery,
        reader: &EngramConnectionConfig,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let current_reader = acceptance_evaluation_host_target_locked(&inner, session_id)?;
        if current_reader.store != *store || current_reader.connection != *reader {
            return Err(ApiError::conflict(
                ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR,
            ));
        }
        if let Some(opening) = &discovery.target {
            let current = Self::engram_source_root_target_locked(&inner, session_id)
                .map_err(ApiError::conflict)?;
            if current.is_none_or(|current| {
                current.settings.authority_store_key.as_ref() != Some(store)
                    || !current
                        .connection
                        .same_observation_authority(&opening.connection)
                    || current.project_reset_owner_generation
                        != opening.project_reset_owner_generation
                    || !Arc::ptr_eq(&current.adapter, &opening.adapter)
            }) {
                return Err(ApiError::conflict(
                    "canonical criterion evidence authority changed during discovery; request a new evaluation",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn read_acceptance_binding_evidence(
        &self,
        store: &EngramAuthorityStoreKey,
        task: &mut AcceptanceEvaluationTask,
        discovery: &AcceptanceEvidenceDiscovery,
        deadline: std::time::Instant,
        now: &impl Fn() -> std::time::Instant,
    ) -> Result<(), ApiError> {
        if task.bindings.is_empty() {
            return Ok(());
        }
        let (Some(target), Some(identity)) = (&discovery.target, &discovery.identity) else {
            acceptance_canonical_index_unavailable(task, discovery.unavailable);
            return Ok(());
        };
        let Some(run_id) = &identity.active_run_id else {
            acceptance_canonical_index_unavailable(task, "work has no active run");
            return Ok(());
        };
        target
            .adapter
            .read_work_session(
                &target.connection,
                store,
                acceptance_criterion_evidence_read_timeout(deadline, now)?,
            )
            .map_err(acceptance_binding_read_error)?;
        let expected = AcceptanceBindingEvidenceBasis {
            project_id: store.project_id.clone(),
            work_id: identity.work_id.clone(),
            work_revision: identity.revision,
            run_id: run_id.clone(),
            run_cut: task.evidence_basis,
        };
        let mut after = None;
        let mut rows = Vec::new();
        let mut cursors = BTreeSet::new();
        // Engram's complete rows have an eight-row operation-specific bound.
        // A task with more than 128 criteria is refused, never silently partial.
        for _ in 0..MAX_ACCEPTANCE_BINDING_EVIDENCE_PAGES {
            let request = EngramControlRequest::AcceptanceBindingRead {
                work_id: expected.work_id.clone(),
                expected_work_revision: expected.work_revision,
                run_id: expected.run_id.clone(),
                after: after.take(),
            };
            let value = match target.adapter.request(
                &target.connection,
                &request,
                acceptance_criterion_evidence_read_timeout(deadline, now)?,
            ) {
                Ok(value) => value,
                Err(error) if rows.is_empty() && acceptance_binding_read_unsupported(&error) => {
                    acceptance_canonical_index_unavailable(
                        task,
                        "Engram does not support canonical closure discovery",
                    );
                    return Ok(());
                }
                Err(error) => return Err(acceptance_binding_read_error(error)),
            };
            if serde_json::to_vec(&value).map_or(true, |bytes| {
                bytes.len() > ACCEPTANCE_PRIVATE_PAGE_MAX_BYTES
            }) {
                return Err(ApiError::bad_gateway(
                    "acceptance binding evidence exceeds the wire page bound",
                ));
            }
            let page: AcceptanceBindingEvidencePage = serde_json::from_value(value)
                .map_err(|_| ApiError::bad_gateway("acceptance binding evidence: invalid page"))?;
            if page.basis != expected
                || page.total != task.criteria.len()
                || page.earlier != rows.len()
                || page.shown != page.rows.len()
                || page.shown > 8
                || page
                    .earlier
                    .checked_add(page.shown)
                    .and_then(|read| page.total.checked_sub(read))
                    != Some(page.omitted)
                || (page.omitted == 0) != page.continuation.is_none()
                || page.shown == 0 && page.omitted != 0
                || page
                    .rows
                    .iter()
                    .enumerate()
                    .any(|(offset, row)| row.criterion != rows.len() + offset + 1)
            {
                return Err(ApiError::conflict(
                    "criterion binding evidence has a different task, run, revision, cut or page boundary; request a new evaluation",
                ));
            }
            rows.extend(page.rows);
            match page.continuation {
                None => {
                    apply_acceptance_binding_evidence(task, rows)?;
                    return Ok(());
                }
                Some(cursor)
                    if !cursor.is_empty()
                        && cursor.len() <= 4096
                        && cursors.insert(cursor.clone()) =>
                {
                    after = Some(cursor)
                }
                Some(_) => {
                    return Err(ApiError::bad_gateway(
                        "criterion binding evidence returned an invalid or repeated continuation",
                    ));
                }
            }
        }
        Err(ApiError::conflict(
            "criterion binding evidence exceeded the complete-index page bound; no evaluation was started",
        ))
    }
}

// Full private identities drive comparison. This function provides only the
// bounded display label retained in the brief; it never supplies identity.
pub(crate) fn acceptance_binding_source_revision(
    basis: &AcceptanceVerificationSourceBasis,
) -> Option<String> {
    match &basis.identity {
        AcceptanceSourceBasis::Shared(shared) => {
            acceptance_source_bytes(&shared.source_id).ok()?;
            Some(acceptance_attempt_source_label(
                Some(&shared.source_id),
                None,
            ))
        }
        AcceptanceSourceBasis::Legacy(legacy)
            if (1..=96).contains(&legacy.fingerprint.len())
                && legacy
                    .fingerprint
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '.')) =>
        {
            Some(legacy.fingerprint.clone())
        }
        _ => None,
    }
}

pub(crate) fn apply_acceptance_binding_evidence(
    task: &mut AcceptanceEvaluationTask,
    rows: Vec<AcceptanceBindingEvidenceRow>,
) -> Result<(), ApiError> {
    let invalid = || {
        ApiError::bad_gateway(
            "criterion binding evidence has an invalid canonical obligation or verification",
        )
    };
    let position_valid = |position: i64| position > 0 && position <= task.evidence_basis;
    let mut additions = Vec::new();
    let mut links = Vec::new();
    for row in rows {
        let expected = task
            .bindings
            .iter()
            .find(|binding| binding.criterion == row.criterion);
        let Some(binding) = row.binding else {
            if expected.is_some() {
                return Err(invalid());
            }
            continue;
        };
        let Some(expected) = expected else {
            return Err(invalid());
        };
        if binding.requirement.check_kind != expected.check_kind
            || binding.requirement.check_fingerprint != expected.fingerprint
        {
            return Err(invalid());
        }
        let Some(obligation) = binding.obligation else {
            continue;
        };
        if obligation.obligation_id.is_empty()
            || !is_engram_record_id(&obligation.definition)
            || !is_engram_record_id(&obligation.triggering_observation)
            || obligation.work_revision > task.work_revision
            || obligation.work_revision < 1
            || !position_valid(obligation.trigger_position)
            || !position_valid(obligation.definition_position)
            || obligation.trigger_position >= obligation.definition_position
            || obligation.rule.get("rule_id").and_then(Value::as_str)
                != Some(
                    format!(
                        "acceptance_criterion_requires_verification:{}",
                        row.criterion
                    )
                    .as_str(),
                )
            || obligation.rule.get("rule_version").and_then(Value::as_u64) != Some(1)
        {
            return Err(invalid());
        }
        let Some(resolution) = obligation.resolution else {
            if obligation.state != "open" {
                return Err(invalid());
            }
            continue;
        };
        if !is_engram_record_id(&resolution.record)
            || !position_valid(resolution.position)
            || obligation.definition_position >= resolution.position
            || resolution.kind != obligation.state
            || !matches!(
                resolution.kind.as_str(),
                "satisfied" | "waived" | "displaced"
            )
            || (resolution.kind == "satisfied") != resolution.satisfaction.is_some()
        {
            return Err(invalid());
        }
        let Some(satisfaction) = resolution.satisfaction else {
            continue;
        };
        let verification = satisfaction.verification;
        let source_revision =
            acceptance_binding_source_revision(&verification.source_basis).ok_or_else(invalid)?;
        // A native record's producer precedes it on this run. A bound
        // record's producer and original lie on the original's run, so they
        // are ordered there; the original ran at this record's revision.
        let producer_valid = match &verification.bound {
            None => {
                position_valid(verification.producer.position)
                    && verification.producer.position < verification.position
            }
            Some(bound) => {
                verification.producer.position > 0
                    && bound.original_position > 0
                    && verification.producer.position < bound.original_position
                    && is_engram_record_id(&bound.verification)
                    && is_engram_record_id(&bound.sighting)
                    // It is named in the brief: a short item reference only.
                    && !bound.work_ref.is_empty()
                    && bound.work_ref.len() <= 64
                    && bound
                        .work_ref
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    && acceptance_verification_basis_agrees(&bound.original_basis, &verification.source_basis)
            }
        };
        if !position_valid(satisfaction.evaluated_cut)
            || !position_valid(verification.position)
            || !producer_valid
            || !is_engram_record_id(&verification.record)
            || !is_lowercase_sha256(&verification.check_fingerprint)
            || !is_engram_record_id(&verification.producer.record)
            || verification.check_kind != expected.check_kind
            || verification.result != "passed"
            || expected
                .fingerprint
                .as_ref()
                .is_some_and(|pin| pin != &verification.check_fingerprint)
            || verification.producer.outcome != "succeeded"
            || verification.position > satisfaction.evaluated_cut
            || satisfaction.evaluated_cut >= resolution.position
            || verification.source_basis.workspace_id.is_empty()
            || verification.source_basis.workspace_id.len() > 512
        {
            return Err(invalid());
        }
        let source_label = &source_revision;
        links.push(AcceptanceCriterionEvidence {
            criterion: row.criterion,
            locators: vec![verification.record.clone()],
            association: "original obligation closure".to_owned(),
        });
        let provenance = verification.bound.as_ref().map_or_else(String::new, |bound| {
            format!(
                " It is bound to this item from {}'s check (original record {}), which ran there.",
                bound.work_ref, bound.verification
            )
        });
        additions.push(AcceptanceEvaluationEvidence {
            locator: verification.record, kind: "verification".to_owned(), by: None, created_at: None,
            summary: Some(format!("Host projection of the original recorded closure (not the stored record body) at run cut {}: command fingerprint {}; source workspace {} at {}; producer {} succeeded.{provenance} This records the original closure, not current freshness.",
                satisfaction.evaluated_cut, verification.check_fingerprint, verification.source_basis.workspace_id,
                source_label, verification.producer.record)),
            body_bytes: None, non_holder: false, cut_by_tracker: false,
            verification: Some(AcceptanceEvidenceVerification {
                source_basis: Some(verification.source_basis.identity.clone()),
                applicability_tree: verification.applicability.map(|restriction| restriction.tree),
                check_kind: verification.check_kind, result: verification.result,
                source_revision: Some(source_revision),
                source_workspace: acceptance_source_workspace(&verification.source_basis.workspace_id),
            }),
        });
    }
    for evidence in additions {
        // The window may omit the canonical closure's source metadata. Carry
        // it onto that same record so its complete copy is marked alike,
        // without replacing the stored body or metadata already supplied.
        let workspace = evidence
            .verification
            .as_ref()
            .and_then(|verification| verification.source_workspace.clone());
        let revision = evidence
            .verification
            .as_ref()
            .and_then(|verification| verification.source_revision.clone());
        let source_basis = evidence
            .verification
            .as_ref()
            .and_then(|verification| verification.source_basis.clone());
        let applicability_tree = evidence
            .verification
            .as_ref()
            .and_then(|verification| verification.applicability_tree.clone());
        for entry in task
            .indexed_evidence
            .iter_mut()
            .chain(task.evidence.iter_mut())
            .filter(|entry| entry.locator == evidence.locator)
        {
            if let Some(verification) = entry.verification.as_mut() {
                if verification.source_basis.is_none() {
                    verification.source_basis = source_basis.clone();
                }
                if verification.applicability_tree.is_none() {
                    verification.applicability_tree = applicability_tree.clone();
                }
                if verification.source_workspace.is_none() {
                    verification.source_workspace = workspace.clone();
                }
                if verification.source_revision.is_none() {
                    verification.source_revision = revision.clone();
                }
            }
        }
        // A selected complete record remains complete. The closure association
        // adds canonical discovery without replacing its stored body.
        if !task
            .indexed_evidence
            .iter()
            .any(|entry| entry.locator == evidence.locator && !entry.cut_by_tracker)
            && !task
                .evidence
                .iter()
                .any(|entry| entry.locator == evidence.locator && !entry.cut_by_tracker)
        {
            task.indexed_evidence
                .retain(|entry| entry.locator != evidence.locator);
            task.indexed_evidence.push(evidence);
        }
    }
    task.criterion_evidence.extend(links);
    task.criterion_evidence.sort_by_key(|link| link.criterion);
    Ok(())
}
