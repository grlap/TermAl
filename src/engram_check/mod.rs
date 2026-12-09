// Recognised checks: what TermAl can tell about a test command a runtime
// reported, without the runtime's help, one child per question:
// - recognition: which command lines count as a test and their check
//   fingerprint, the exit a runtime's end reports and the outcome it may
//   claim, the result lines kept from a test's output, and the summary and
//   references a verification record carries;
// - paths: where a command ran and where it may write: path keys and
//   resolution, worktree roots, the tracking of a shell that keeps a cd,
//   network-path guards, and which worktree a recognised check tested;
// - toolchain: the toolchain label a check's environment evidence carries.
//
// The three are private. This module re-exports by name what production
// code in the rest of termal takes from them, and under cfg(test) it
// re-exports the three whole, which the crate root globbed for the test
// tree.
//
// The check lifecycle, overlap marking and the turn report are not here;
// they are in src/engram_turn_checks.rs.
//
// The children were modules of src/, the files engram_check_*.rs.

mod paths;
mod recognition;
mod toolchain;

pub(crate) use self::paths::{
    ENGRAM_LOST_PLACES_LIMIT, EngramCheckTarget, EngramShellCommands, EngramShellDirectory,
    EngramShellMove, engram_canonical_path, engram_canonical_path_key, engram_change_names_target,
    engram_changes_directory, engram_check_worktree_from, engram_command_directories,
    engram_dart_worktree_matches, engram_directory_shortcut, engram_exact_path_key,
    engram_has_unquoted_expression, engram_is_msys_drive_path,
    engram_launcher_observation_worktree, engram_literal_directory, engram_msys_drive_path,
    engram_network_path, engram_note_shell_move, engram_path_key, engram_path_within,
    engram_resolve_shell_move, engram_settle_shell_move, engram_shell_commands, engram_shell_move,
    engram_shell_position, engram_word_changes_directory, engram_worktree_root,
    engram_worktree_root_path,
};
pub(crate) use self::recognition::{
    EngramCheckCommand, EngramCommandExit, EngramShellDialect, engram_acp_command_exit,
    engram_check_command, engram_check_command_in, engram_check_command_like,
    engram_check_fingerprint, engram_check_line, engram_check_outcome, engram_check_result_lines,
    engram_check_showed_passing_tests, engram_claude_command_exit, engram_codex_command_exit,
    engram_collapse_whitespace, engram_first_command, engram_focused_launch_dialect,
    engram_focused_launch_env_prefix_len, engram_focused_launcher, engram_focused_launcher_words,
    engram_has_unquoted_line_break, engram_is_launch_only_focused_command, engram_is_result_line,
    engram_is_test_command, engram_launcher_stage_line, engram_normalized_check_fingerprint,
    engram_observed_focused_launch, engram_plain_check_command, engram_program_name,
    engram_shell_word_spans_as, engram_shell_words, engram_truncate_utf8,
    engram_unwrap_shell_command, engram_wrapper_sets_directory,
};
pub(crate) use self::toolchain::engram_plain_toolchain_name;

#[cfg(test)]
pub(crate) use self::{paths::*, recognition::*, toolchain::*};
