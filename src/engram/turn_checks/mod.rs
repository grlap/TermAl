// The checks a turn ran: the commands a session's turn starts and ends, as
// the host keeps them for Engram, one child per part:
// - lifecycle: a command's start and end facts, source snapshots, overlap
//   fences and runtime provenance, and the turn report;
// - carried: local custody of a command still running when its turn
//   closes, and of launcher artifacts;
// - reported_ends: a check's end as its runtime reports it, and a Codex
//   test still running at its turn's close, carried until that end is
//   reported;
// - claude_interference: whether outstanding Claude work fences a
//   verification record or mixes a grant, and its reconciliation;
// - plain_writer_interference: how a registered detached plain worker
//   affects open launches and checks in its worktree;
// - write_places: where a command may write, for overlap marking, when
//   TermAl cannot follow the command's shell;
// - batch_binds: the captured members of an ordinary carried launch;
// - verification_bind: launch-member provenance and the retained
//   verification-bind protocol shapes;
// - host: `EngramHost`, the facade through which the rest of the host asks
//   this machinery (docs/features/host-architecture.md, sections 5.2 and
//   9).
//
// These modules are private. This module re-exports by name what production
// code in the rest of termal takes from them. Under cfg(test) it
// re-exports six whole, which the crate root globbed for the test tree;
// the test tree takes nothing more from batch_binds, and host has no
// other item to take.
//
// Which command lines are tests, and where they ran, is not here; it is
// in src/engram/check/. Declared test commands are in
// src/engram/declared_tests/.
//
// The original children were modules of src/: engram_turn_checks.rs,
// engram_carried_checks.rs, engram_reported_ends.rs,
// engram_claude_interference.rs, engram_write_places.rs,
// engram_batch_binds.rs, engram_verification_bind.rs and engram_host.rs.

mod batch_binds;
mod carried;
mod claude_interference;
mod host;
mod lifecycle;
mod plain_writer_interference;
mod reported_ends;
mod reported_starts;
mod verification_bind;
mod write_places;

pub(crate) use self::batch_binds::engram_batch_member_lost_line;
pub(crate) use self::carried::{
    ENGRAM_CARRIED_CHECK_TTL_SECONDS, ENGRAM_CARRIED_LAUNCH_SLACK_SECONDS,
    ENGRAM_CHECK_CREDIT_LINE_PREFIX, EngramCarriedCheck, EngramCarriedLaunchMarker,
    EngramLaunchDisposition, EngramWriterAct, engram_carried_check_polls,
    engram_carried_check_retires, engram_git_run_directory, engram_launch_disposition,
    engram_launcher_words, engram_merge_credit_lines, engram_parse_time,
    engram_read_launcher_record,
};
pub(crate) use self::claude_interference::{
    EngramHazardIndexCache, engram_interference_tick, engram_reconcile_claude_consumer,
};
pub(crate) use self::host::{EngramHost, EngramRecorderObservation};
pub(crate) use self::lifecycle::{
    ENGRAM_CHECK_REF_MAX_BYTES, ENGRAM_CHECK_SUMMARY_MAX_BYTES, ENGRAM_RUNNING_COMMAND_LIMIT,
    ENGRAM_TURN_CHECK_LIMIT, EngramBasisCapture, EngramTurnCheck, EngramUnendedClosure,
    EngramVerificationKind, collect_unassociated_launch_notices_locked,
    engram_close_unended_checks, engram_command_started_at, engram_mark_checks_overlapped_by,
    engram_publish_check_notice,
};
pub(crate) use self::plain_writer_interference::engram_note_plain_worker;
pub(crate) use self::reported_ends::{
    CODEX_ORDINARY_COLLISION_CARD_OUTPUT, CodexReportedEndOutcome, EngramRunningCodexTest,
    ReportedEndTargetFilter, engram_carry_running_codex_checks, engram_check_key_is_its_line,
    reported_command_fingerprint, reported_command_identity,
};
pub(crate) use self::reported_starts::EngramReportedCommandStarts;
pub(crate) use self::verification_bind::{EngramBindMeasurement, EngramVerificationBindTarget};
pub(crate) use self::write_places::{
    EngramLostMove, engram_command_position, engram_command_write_places,
};

#[cfg(test)]
pub(crate) use self::{
    carried::*,
    claude_interference::*,
    lifecycle::*,
    reported_ends::*,
    reported_starts::{
        ENGRAM_REPORTED_COMMAND_START_LIMIT, ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT,
        ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT,
    },
    verification_bind::*,
    write_places::*,
};
