// A census of resident report custody, not an admission or drain decision.
// Read only known wire metadata; never clone, serialize or return requests,
// receipts, identities, error text or connection details, and never open a store.

use crate::api::run_blocking_api;
use crate::engram::host_adapter::{EngramControlWorkBinding, EngramTransportError};
use crate::engram::named_root::EngramNamedRootState;
use crate::engram::source::engram_named_predecessor_status;
use crate::engram::unadmitted::capture::RuntimeScopeMismatch;
#[cfg(test)]
use crate::engram::unadmitted::delivery::runtime_observation_session_row;
use crate::engram::unadmitted::delivery::{
    EngramRuntimeObservationDelivery, EngramRuntimeObservationReport,
    runtime_observation_reports_row, runtime_observation_row_contains,
};
use crate::output::encoding::Json;
use crate::state::{AppState, SessionRecord};
use crate::wire::ApiError;
use anyhow::Result;
use axum::extract::{Path as AxumPath, State};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Default, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeObservationCounters {
    pub(crate) reports: u64,
    unsettled_reports: u64,
    local_failure_reports: u64,
    pub(crate) envelopes: u64,
    pub(crate) pending: u64,
    pub(crate) recorded: u64,
    pub(crate) refused: u64,
    pub(crate) local_failure: u64,
}

#[derive(Default, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeObservationCounts {
    pub(crate) total: RuntimeObservationCounters,
    by_wire: RuntimeObservationWireCounts,
}

#[derive(Default, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeObservationWireCounts {
    source_id: RuntimeObservationCounters,
    source_free: RuntimeObservationCounters,
    unknown: RuntimeObservationCounters,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimeObservationWire {
    SourceId,
    SourceFree,
    Unknown,
}

impl RuntimeObservationWire {
    // An absent optional source is neutral within an occurrence or report. Unknown
    // metadata dominates: it must never look like an understood source-free row.
    fn with_source(self, other: Self) -> Self {
        use RuntimeObservationWire::*;
        match (self, other) {
            (Unknown, _) | (_, Unknown) => Unknown,
            (SourceFree, next) => next,
            (previous, SourceFree) => previous,
            (SourceId, SourceId) => SourceId,
        }
    }
}

impl RuntimeObservationWireCounts {
    fn get_mut(&mut self, wire: RuntimeObservationWire) -> &mut RuntimeObservationCounters {
        match wire {
            RuntimeObservationWire::SourceId => &mut self.source_id,
            RuntimeObservationWire::SourceFree => &mut self.source_free,
            RuntimeObservationWire::Unknown => &mut self.unknown,
        }
    }
}

impl RuntimeObservationCounters {
    pub(crate) fn report(&mut self, report: &EngramRuntimeObservationReport) {
        self.reports += 1;
        self.unsettled_reports += u64::from(!report.is_settled());
        self.local_failure_reports += u64::from(report.envelopes.iter().any(|envelope| {
            matches!(
                envelope.delivery,
                EngramRuntimeObservationDelivery::LocalFailure { .. }
            )
        }));
    }

    pub(crate) fn envelope(&mut self, delivery: &EngramRuntimeObservationDelivery) {
        self.envelopes += 1;
        match delivery {
            EngramRuntimeObservationDelivery::Pending { .. } => self.pending += 1,
            EngramRuntimeObservationDelivery::Recorded { .. } => self.recorded += 1,
            EngramRuntimeObservationDelivery::Refused { .. } => self.refused += 1,
            EngramRuntimeObservationDelivery::LocalFailure { .. } => self.local_failure += 1,
        }
    }
}

// This classifies wire metadata, not the validity/eligibility of the identity
// payload. In particular it does not traverse source_id changes or child paths.
fn runtime_observation_basis_wire(basis: &Value) -> RuntimeObservationWire {
    use RuntimeObservationWire::*;
    let Some(object) = basis.as_object() else {
        return Unknown;
    };
    // Any revision-form source is unsupported. Historical bodies remain intact
    // in custody and contribute to unknown counts without a format fallback.
    match object.get("source_revision") {
        None => {}
        Some(Value::String(revision)) if revision.is_empty() => {}
        _ => return Unknown,
    }
    match object.get("source_id") {
        Some(Value::Object(source))
            if source.get("commit").is_some_and(Value::is_string)
                && source.get("tree").is_some_and(Value::is_string)
                && source.get("changes").is_some_and(Value::is_array)
                && source.get("submodules").is_some_and(Value::is_array) =>
        {
            SourceId
        }
        _ => Unknown,
    }
}

fn runtime_observation_change_wire(change: &Value) -> RuntimeObservationWire {
    use RuntimeObservationWire::*;
    let sighting = change
        .pointer("/sighting/source_basis")
        .map(runtime_observation_basis_wire)
        .unwrap_or(Unknown);
    match change.get("detection").and_then(Value::as_str) {
        Some("content_comparison") => change
            .get("baseline")
            .map(runtime_observation_basis_wire)
            .unwrap_or(Unknown)
            .with_source(sighting),
        Some("assumed_missing_baseline") => sighting,
        _ => Unknown,
    }
}

fn runtime_observation_check_wire(check: &Value) -> RuntimeObservationWire {
    if !check.is_object() {
        return RuntimeObservationWire::Unknown;
    }
    match check.get("source_basis") {
        None | Some(Value::Null) => RuntimeObservationWire::SourceFree,
        Some(basis) => runtime_observation_basis_wire(basis),
    }
}

fn runtime_observation_request_wire(request: &Value) -> RuntimeObservationWire {
    use RuntimeObservationWire::*;
    if request.get("operation").and_then(Value::as_str) != Some("execution_observe") {
        return Unknown;
    }
    let Some(occurrence) = request.get("occurrence") else {
        return Unknown;
    };
    match occurrence.get("kind").and_then(Value::as_str) {
        Some("source_sighting") => occurrence
            .get("source_basis")
            .map(runtime_observation_basis_wire)
            .unwrap_or(Unknown),
        Some("inter_turn_change") => occurrence
            .get("source_change")
            .map(runtime_observation_change_wire)
            .unwrap_or(Unknown),
        Some("observed_check") => occurrence
            .get("check")
            .map(runtime_observation_check_wire)
            .unwrap_or(Unknown),
        Some("unadmitted_turn") => {
            let source = match occurrence.get("source_change") {
                None | Some(Value::Null) => SourceFree,
                Some(change) => runtime_observation_change_wire(change),
            };
            let Some(checks) = occurrence.get("observed_checks").and_then(Value::as_array) else {
                return Unknown;
            };
            checks.iter().fold(source, |wire, check| {
                wire.with_source(runtime_observation_check_wire(check))
            })
        }
        _ => Unknown,
    }
}

fn runtime_observation_counts<'a>(
    reports: impl Iterator<Item = &'a EngramRuntimeObservationReport>,
) -> RuntimeObservationCounts {
    use RuntimeObservationWire::*;
    let mut counts = RuntimeObservationCounts::default();
    for report in reports {
        counts.total.report(report);
        let mut report_wire: Option<RuntimeObservationWire> = None;
        for envelope in &report.envelopes {
            let wire = runtime_observation_request_wire(&envelope.request);
            counts.total.envelope(&envelope.delivery);
            counts.by_wire.get_mut(wire).envelope(&envelope.delivery);
            report_wire = Some(match report_wire {
                None => wire,
                Some(previous) => previous.with_source(wire),
            });
        }
        counts
            .by_wire
            .get_mut(report_wire.unwrap_or(Unknown))
            .report(report);
    }
    counts
}

pub(crate) async fn get_runtime_observation_counts(
    State(state): State<AppState>,
) -> Result<Json<RuntimeObservationCounts>, ApiError> {
    run_blocking_api(move || {
        let inner = state.inner.lock().expect("state mutex poisoned");
        Ok(Json(runtime_observation_counts(
            inner
                .sessions
                .iter()
                .flat_map(|session| session.engram.unadmitted_reports.iter()),
        )))
    })
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PredecessorObservation {
    ActiveTrace,
    ClosingJob,
    TerminalNoReport,
    Report,
    Unknown,
    ChangedDuringReadback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PredecessorReportDelivery {
    Pending,
    Discharged,
    LocalFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PredecessorReportReadback {
    Confirmed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimePredecessorDiagnostic {
    observation: PredecessorObservation,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_mismatch: Option<RuntimeScopeMismatch>,
    predecessor_pending: Option<bool>,
    report_readback: Option<PredecessorReportReadback>,
    report_delivery: Option<PredecessorReportDelivery>,
}

impl RuntimePredecessorDiagnostic {
    fn observe<'a>(
        record: &'a SessionRecord,
        turn: &str,
    ) -> (Self, Option<&'a EngramRuntimeObservationReport>) {
        let predecessor = engram_named_predecessor_status(record, turn);
        let mut observed = Self {
            observation: PredecessorObservation::Unknown,
            scope_mismatch: None,
            predecessor_pending: predecessor.as_ref().map(|status| status.pending),
            report_readback: None,
            report_delivery: None,
        };
        if record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .is_some_and(|trace| trace.host_turn_ref == turn)
        {
            observed.observation = PredecessorObservation::ActiveTrace;
        } else if let Some(job) = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .find(|job| job.trace.host_turn_ref == turn)
        {
            observed.observation = if job.terminal_failure.is_some() {
                observed.scope_mismatch = job.scope_mismatch;
                PredecessorObservation::TerminalNoReport
            } else {
                PredecessorObservation::ClosingJob
            };
        } else if let Some(report) = record
            .engram
            .unadmitted_reports
            .iter()
            .find(|report| report.host_turn_ref == turn)
        {
            observed.observation = PredecessorObservation::Report;
            observed.report_delivery = Some(if !report.is_settled() {
                PredecessorReportDelivery::Pending
            } else if report.is_discharged() {
                PredecessorReportDelivery::Discharged
            } else {
                PredecessorReportDelivery::LocalFailure
            });
            return (observed, Some(report));
        } else if predecessor.is_some_and(|status| status.terminal_no_report) {
            observed.observation = PredecessorObservation::TerminalNoReport;
        }
        (observed, None)
    }
}

// Selection can change without changing the public session revision.
fn predecessor_selection_cut(
    record: &SessionRecord,
) -> Option<(
    EngramControlWorkBinding,
    EngramNamedRootState,
    u64,
    Option<u64>,
)> {
    record
        .engram
        .pending_naming_selection
        .as_ref()
        .map(|selection| {
            (
                selection.binding.clone(),
                selection.root.clone(),
                selection.named_in_generation,
                selection.applied_in_generation,
            )
        })
}

pub(crate) fn runtime_predecessor_diagnostic(
    state: &AppState,
    session: &str,
    turn: &str,
    readback: impl FnOnce() -> Result<Option<Value>, EngramTransportError>,
) -> Result<RuntimePredecessorDiagnostic, ApiError> {
    let (mut observed, report, creation, stamp, generation, selection) = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let record = &inner.sessions[index];
        let (observed, report) = RuntimePredecessorDiagnostic::observe(record, turn);
        let Some(report) = report else {
            return Ok(observed);
        };
        (
            observed,
            report.clone(),
            record.federation_native_creation_id.clone(),
            record.mutation_stamp,
            record.active_turn_generation,
            predecessor_selection_cut(record),
        )
    };
    let confirmed = readback().ok().flatten().is_some_and(|row| {
        serde_json::to_value(&report).is_ok_and(|expected| {
            runtime_observation_row_contains(Some(&row), "engramUnadmittedReports", &expected)
        })
    });
    let inner = state.inner.lock().expect("state mutex poisoned");
    let unchanged = inner.find_session_index(session).is_some_and(|index| {
        let record = &inner.sessions[index];
        record.federation_native_creation_id == creation
            && record.mutation_stamp == stamp
            && record.active_turn_generation == generation
            && predecessor_selection_cut(record) == selection
            && RuntimePredecessorDiagnostic::observe(record, turn) == (observed, Some(&report))
    });
    if !unchanged {
        return Ok(RuntimePredecessorDiagnostic {
            observation: PredecessorObservation::ChangedDuringReadback,
            scope_mismatch: None,
            predecessor_pending: None,
            report_readback: None,
            report_delivery: None,
        });
    }
    observed.report_readback = Some(if confirmed {
        PredecessorReportReadback::Confirmed
    } else {
        PredecessorReportReadback::Unknown
    });
    Ok(observed)
}

pub(crate) fn runtime_predecessor_diagnostic_from_store(
    state: &AppState,
    session: &str,
    turn: &str,
) -> Result<RuntimePredecessorDiagnostic, ApiError> {
    runtime_predecessor_diagnostic(state, session, turn, || {
        runtime_observation_reports_row(&state.persistence_path, session)
    })
}

pub(crate) async fn get_runtime_observation_predecessor(
    State(state): State<AppState>,
    AxumPath((session, turn)): AxumPath<(String, String)>,
) -> Result<Json<RuntimePredecessorDiagnostic>, ApiError> {
    if !turn
        .strip_prefix("runtime-turn-")
        .is_some_and(|id| Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id))
    {
        return Err(ApiError::bad_request("expected a runtime turn reference"));
    }
    run_blocking_api(move || {
        runtime_predecessor_diagnostic_from_store(&state, &session, &turn).map(Json)
    })
    .await
}

#[cfg(test)]
#[path = "../../tests/engram_runtime_observation_counts.rs"]
mod runtime_observation_counts_tests;
