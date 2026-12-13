// The Claude Code integration: launching the `claude` CLI and writing its
// NDJSON messages, deciding which turn each frame on its stdout belongs to
// and carrying the frame's plan out, parsing the frames into a turn, the
// turns no prompt of TermAl's owns, the work that outlives its frame, the
// SessionStart compact hook, the UserPromptSubmit role-notice hook and the
// read-only gate.
//
// One child per responsibility, as each file's own header states it:
// - spawn: the Claude CLI subprocess spawn and the NDJSON wire message
//   writers;
// - args: Claude CLI argument construction and inbound message shape
//   parsing;
// - turn_ownership: which turn a frame on a Claude runtime's stdout belongs
//   to;
// - frame_router: one owner-scoped decision for each stdout frame of a
//   Claude runtime;
// - frame_application: the one production function that carries out a
//   stdout frame's plan;
// - turn_processing: Claude Code CLI turn processing, from the stdio
//   protocol parser to the transcript helpers, and the read-only gate's
//   decision;
// - runtime_turns: Claude turns no prompt of TermAl's owns, and how a
//   Claude `result` reaches the turn it ended;
// - outstanding_work: Claude work that outlives its frame;
// - compact_hook: the hooks of one Claude runtime, the SessionStart compact
//   hook and the UserPromptSubmit role-notice hook;
// - read_only_git: bounded Git object/ancestry queries and the read-only
//   Git environment;
// - read_only_refusal: the text of the refusal a read-only Claude child
//   gets;
// - sed_script: whether a `sed` script only reads.
//
// The twelve are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test), ten of
// them whole; tests take nothing more from read_only_git, and from
// sed_script its one function.
//
// Does not own: the TurnRecorder abstraction (src/turn/recorders.rs), the
// helpers shared across agents (src/turns.rs), the dispatch of a prompt's
// turn (src/turn/turn_dispatch.rs), the ordinary finish and error paths
// runtime_turns calls (src/turn/turn_lifecycle.rs), or the handlers that
// act on a recorder observation (src/engram/turn_checks/lifecycle.rs).
// Opening a turn no prompt owns and finalizing the turn a result ended, as
// frame_router resolved it, are runtime_turns' own.
//
// The children were files in src/: turn_processing was claude.rs and the
// others were named claude_<child>.rs.

mod args;
mod compact_hook;
mod frame_application;
mod frame_router;
mod outstanding_work;
mod read_only_git;
mod read_only_refusal;
mod runtime_turns;
mod sed_script;
mod spawn;
mod turn_ownership;
mod turn_processing;

pub(crate) use self::args::claude_cli_model_arg;
pub(crate) use self::compact_hook::{ClaudeHookResponse, ClaudeRoleHookDelivery};
pub(crate) use self::outstanding_work::{
    ClaudeHazardCause, ClaudeObservationDisposition, ClaudeObservationProvenance,
    ClaudeOrphanedWork, ClaudeOutstandingWork, ClaudeWorkOrigin, EngramObservationProvenance,
    claude_exclude_observation, claude_mark_observation_mixed, claude_observation_disposition,
};
pub(crate) use self::read_only_git::{
    apply_read_only_git_environment, merge_read_only_git_environment,
};
pub(crate) use self::runtime_turns::{
    UnassignedClaudeObservation, UnmediatedClaudeTurn, unmediated_claude_turn_hides_observations,
};
pub(crate) use self::spawn::{resolve_claude_executable, spawn_claude_runtime_with_environment};
pub(crate) use self::turn_ownership::{ClaudeRetryTicket, claude_frame_is_top_level};
pub(crate) use self::turn_processing::{
    CLAUDE_USER_DECLINED_QUESTION_MESSAGE, claude_bash_command_is_read_only,
    claude_bash_command_preserves_carried_checks,
};

#[cfg(test)]
pub(crate) use self::sed_script::claude_sed_script_is_read_only;
#[cfg(test)]
pub(crate) use self::{
    args::*, compact_hook::*, frame_application::*, frame_router::*, outstanding_work::*,
    read_only_refusal::*, runtime_turns::*, spawn::*, turn_ownership::*, turn_processing::*,
};
