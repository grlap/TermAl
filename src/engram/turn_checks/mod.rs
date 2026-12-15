// The checks a turn ran: the commands a session's turn starts and ends, as
// the host keeps them for Engram, one child per part:
// - lifecycle: a command's start and end facts, source snapshots, overlap
//   fences and runtime provenance, and the turn report;
// - carried: local custody of a command still running when its turn
//   closes, and of launcher artifacts;
// - remote_writer: SSH child peer evidence and bounded local path probing for
//   remote proxy sessions;
// - reported_ends: a check's end as its runtime reports it, and a Codex
//   test still running at its turn's close, carried until that end is
//   reported;
// - claude_interference: whether outstanding Claude work fences a
//   verification record or mixes a grant, and its reconciliation;
// - write_places: where a command may write, for overlap marking, when
//   TermAl cannot follow the command's shell;
// - batch_binds: the captured members of an ordinary carried launch;
// - verification_bind: launch-member provenance and the retained
//   verification-bind protocol shapes;
// - host: `EngramHost`, the facade through which the rest of the host asks
//   this machinery (docs/features/host-architecture.md, sections 5.2 and
//   9).
//
// The nine are private. This module re-exports by name what production
// code in the rest of termal takes from them. Under cfg(test) it
// re-exports six whole, which the crate root globbed for the test tree;
// the test tree takes nothing more from batch_binds, and host has no
// other item to take.
//
// Which command lines are tests, and where they ran, is not here; it is
// in src/engram/check/. Declared test commands are in
// src/engram/declared_tests/.
//
// The children were modules of src/: engram_turn_checks.rs,
// engram_carried_checks.rs, engram_reported_ends.rs,
// engram_claude_interference.rs, engram_write_places.rs,
// engram_batch_binds.rs, engram_verification_bind.rs and engram_host.rs.

mod batch_binds;
mod carried;
mod claude_interference;
mod host;
mod lifecycle;
mod remote_writer;
mod reported_ends;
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
    EngramHazardIndexCache, engram_reconcile_claude_consumer,
};
pub(crate) use self::host::{EngramHost, EngramRecorderObservation};
pub(crate) use self::lifecycle::{
    ENGRAM_CHECK_REF_MAX_BYTES, ENGRAM_CHECK_SUMMARY_MAX_BYTES, ENGRAM_TURN_CHECK_LIMIT,
    EngramBasisCapture, EngramTurnCheck, EngramUnendedClosure, EngramVerificationKind,
    collect_unassociated_launch_notices_locked, engram_close_unended_checks,
    engram_command_started_at, engram_has_open_writer_checks, engram_mark_checks_overlapped_by,
    engram_publish_check_notice, engram_writer_status_in_turn,
};
pub(crate) use self::remote_writer::{
    EngramDeferredRemoteWriterMark, EngramRemoteWriterWorkdirs, EngramWriterWorkdir,
    capture_engram_remote_writer_mark, has_direct_foreign_peer, mark_engram_remote_writer,
    mark_engram_remote_writer_for_workdir, mark_engram_remote_writer_unknown_scope,
    mark_engram_untracked_remote_writer, note_engram_remote_writer_resolution,
    note_engram_remote_writer_status, process_owns_ipv4_loopback_listener, same_writer_process,
};
#[cfg(test)]
pub(crate) use self::remote_writer::{
    MAX_PROXY_PATH_PROBES, ProxyWorktree, note_engram_remote_writer_process,
    probe_proxy_worktrees_with_deadline,
};
#[cfg(all(windows, not(test)))]
pub(crate) use self::remote_writer::{SshStartupDiagnostics, SshStartupPeerStatus};
pub(crate) use self::reported_ends::{
    EngramRunningCodexTest, engram_carry_running_codex_checks, engram_check_key_is_its_line,
};
pub(crate) use self::verification_bind::{EngramBindMeasurement, EngramVerificationBindTarget};
pub(crate) use self::write_places::{EngramLostMove, engram_command_position};

#[cfg(test)]
pub(crate) use self::{
    carried::*, claude_interference::*, lifecycle::*, reported_ends::*, verification_bind::*,
    write_places::*,
};
