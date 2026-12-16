// The host's observation report to Engram: the report of a turn, made
// without admitting the turn and without a grant. Two kinds of turn enter
// it: an ordinary turn the host started, whose trace opens when the turn
// starts, if ordinary observation is on for the session
// (start_ordinary_runtime_observation); and a turn the runtime started,
// which the host adopted and so observed only after it began
// (adopt_runtime_observation). The module builds the grant-free
// observation requests, collects what such a turn did, captures its
// source at the close, delivers the report durably and independently of
// the runtime's completion, and drives all of this from the session's
// lifecycle. Every check reported this way is uncredited. Read-only
// diagnostics count the closing jobs and the reports the sessions hold.
//
// One child per responsibility:
// - observation: the grant-free execution_observe requests: the observed
//   check, the builders of the request for an unadmitted turn, for a
//   standalone observed check and for a source sighting, their bounds,
//   and the validation of the receipt;
// - capture: the observation-only facts of one such turn: its stable
//   identity, the collection of its observed checks, the checkpoint
//   basis, the closing job with its scope, source, outcome and capture,
//   and the preparation of the immutable requests;
// - closing: the capture of the report at the close of a turn, on the
//   observation worker, and the check that the scope did not change;
//   with three children of its own: focus, the refresh of the focus a
//   closing read discovers and the notice of its refusal; opening_hold,
//   which keeps the next opening waiting until that read has decided
//   the focus; and adopted_predecessor, which preserves what was
//   already observed of an adopted successor's predecessor under that
//   predecessor's own opening;
// - delivery: the durable state of a report: its immutable pairs of
//   request and receipt, the checks that a report and a session's row
//   are durable, the settlement of a definitive refusal, and one
//   delivery attempt;
// - worker: the observation worker: its lifetime, its start and its run
//   with a bounded retry, the installation of a closing result and of a
//   delivery result, the retention of discharged reports, the dispatch
//   of the turn that waited for a named predecessor to settle, and the
//   resumption after boot of reports and of such waiting turns;
// - lifecycle: the observed turn within the session: whether ordinary
//   observation is on, the opening root, the start and the adoption of
//   an observation, the commands and ends it observes, and the queueing
//   and the performing of its close; with three children of its own:
//   registered_check_notices, the notices of an ordinary turn's
//   registered checks; registered_closing_baseline, the closing fallback
//   from the turn's registered owner checks; and received_check_notice,
//   the read-only presentation of a verification receipt the host holds,
//   of a settlement not yet delivered, and of a command that ran in
//   another claim's root;
// - closing_job_counts: the read-only count of the closing jobs the
//   sessions hold: terminal and retrying, the terminal ones by reason,
//   and all of them by the UTC day their turn's trace opened (the start
//   of an ordinary turn, the adoption of a runtime-started one), with
//   one bucket for a time that does not parse
//   (GET /api/diagnostics/closing-jobs);
// - runtime_observation_counts: the read-only census of the reports the
//   sessions hold and of their envelopes, by delivery state and by the
//   wire form of the source they carry
//   (GET /api/diagnostics/runtime-observations); and the diagnostic of
//   one turn of a session: which custody the host holds for it, whether
//   a pending naming selection still waits for it as a predecessor, and,
//   for a report, its delivery state and whether the session's persisted
//   row confirms it
//   (GET /api/diagnostics/runtime-observations/{id}/{turn_ref}).
//
// Does not own: the inter-turn change request and its receipt
// (src/engram/source/observation_protocol.rs), the admission of a turn
// and its grants, the named source root (src/engram/named_root/), or the
// registration of a test run (src/test_run/).
//
// The first six children were files in src/, named
// engram_unadmitted_*.rs. Of the nested files, focus was
// src/engram_unadmitted_focus.rs, opening_hold was written here, and the
// other four were in src/ under their names with the prefix engram_.
// closing_job_counts was src/engram_closing_job_counts.rs and
// runtime_observation_counts src/engram_runtime_observation_counts.rs.

mod capture;
mod closing;
mod closing_job_counts;
mod delivery;
mod history_log;
mod lifecycle;
mod observation;
mod runtime_observation_counts;
mod worker;

pub(crate) use self::capture::{
    EngramRuntimeCheckpointBasis, EngramRuntimeClosingJob, EngramRuntimeClosingScope,
    EngramRuntimeObservedTurn, EngramRuntimeOpeningRoot, RuntimeScopeMismatch,
    runtime_observed_command_needs_completion, unadmitted_observation_timestamp,
};
pub(crate) use self::closing::{
    ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL, EngramClosingFocusHold, engram_closing_focus_pending,
    engram_closing_focus_refuses_explicit_start, engram_opening_waits_for_predecessor,
    mark_closing_focus_row_refused,
};
pub(crate) use self::closing_job_counts::get_closing_job_counts;
pub(crate) use self::delivery::{
    EngramRuntimeObservationDelivery, EngramRuntimeObservationReport,
    runtime_observation_row_contains, runtime_observation_session_row,
};
pub(crate) use self::history_log::{
    ENGRAM_OBSERVATION_STORAGE_VERSION, EngramObservationEntry, EngramObservationKey,
    EngramObservationKind, EngramObservationLog, PersistedObservationDelta,
    PersistedObservationRecord, SessionObservationPersistState,
};
#[cfg(test)]
pub(crate) use self::history_log::{
    record_test_observation_persist_stat, reset_test_observation_persist_stats,
    test_observation_persist_stats,
};
pub(crate) use self::lifecycle::{
    ENGRAM_SETTLED_RECORD_LINE_PREFIX, EngramOtherRootNoticeRead, RECEIVED_NOTICE_CAPTURE_BUDGET,
    ReceivedCheckNotice, adopt_runtime_observation, mark_runtime_observation_source_uncertain,
    observe_runtime_unadmitted_captured_end, observe_runtime_unadmitted_command,
    observe_runtime_unadmitted_declared_end, observe_runtime_unadmitted_recognized_command,
    ordinary_runtime_observation_enabled, runtime_observation_check_owner,
    runtime_observation_opening_root, runtime_unadmitted_trace, start_ordinary_runtime_observation,
};
pub(crate) use self::observation::{
    ENGRAM_OBSERVATION_MAX_REQUEST_BYTES, ENGRAM_OBSERVATION_MAX_SOURCE_BYTES, EngramObservedCheck,
    engram_observation_text,
};
pub(crate) use self::runtime_observation_counts::{
    get_runtime_observation_counts, get_runtime_observation_predecessor,
};
pub(crate) use self::worker::{
    EngramRuntimeObservationLifetime, engram_plan_terminal_closing_job_eviction,
    engram_retained_closing_jobs,
};

#[cfg(test)]
pub(crate) use self::{
    capture::*, closing::*, delivery::*, lifecycle::*, observation::*,
    runtime_observation_counts::*, worker::*,
};
