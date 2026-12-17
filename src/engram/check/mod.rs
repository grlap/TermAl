// Recognised checks: what TermAl can tell about a test command a runtime
// reported, without the runtime's help, one child per question:
// - recognition: which command lines count as a test and their check
//   fingerprint, the exit a runtime's end reports and the outcome it may
//   claim, the result lines kept from a test's output, and the summary and
//   references a verification record carries;
// - paths: where a command ran and where it may write: path keys and
//   resolution, worktree roots, the tracking of a shell that keeps a cd,
//   network-path guards, and which worktree a recognised check tested;
// - toolchain: the toolchain label a check's environment evidence carries;
// - build: which command is a build, and the evidence a foreground
//   focused stage leaves of its result;
// - focused_node: native Node test output read as a check, with the
//   direct Vitest command lines recognised beside it;
// - launcher_stages: which stages of a test launcher's run count as its
//   tests;
// - one_call: the one-call form, `pushd "DIR" && TEST`: its grammar, the
//   outcome its end may claim, its near misses, and the host line a
//   recognised test that gets no check leaves.
//
// The seven are private. This module re-exports by name what production
// code in the rest of termal takes from them, and under cfg(test) it
// re-exports the seven whole, which the crate root globbed for the test
// tree. No production code outside takes a name from toolchain.
//
// The check lifecycle, overlap marking and the turn report are not here;
// they are in src/engram/turn_checks/.
//
// The children were modules of src/: the first three the files
// engram_check_*.rs, the other four engram_build_checks.rs,
// engram_focused_node_checks.rs, engram_launcher_stages.rs and
// engram_one_call.rs.

mod build;
mod focused_node;
mod launcher_stages;
mod one_call;
mod paths;
mod recognition;
mod toolchain;

pub(crate) use self::build::{
    EngramBuildDiagnostic, EngramBuildRejection, engram_build_completion, engram_is_build_command,
};
pub(crate) use self::focused_node::{
    engram_focused_launcher_kind_for_command, engram_focused_node_completion,
    engram_is_direct_vitest_run, engram_is_focused_node_check,
    engram_unsupported_focused_feedback_with,
};
pub(crate) use self::launcher_stages::{
    engram_launcher_output_ran_no_stage, engram_launcher_output_test_stages,
    engram_launcher_test_stages,
};
pub(crate) use self::one_call::{
    EngramNearMiss, EngramUncreditedLine, engram_check_command_outcome, engram_embedded_test,
    engram_one_call_offered_up_front, engram_one_call_prefix, engram_one_call_reads,
    engram_unassociated_launch_remedy, engram_uncredited_test_line_for_agent,
};
pub(crate) use self::paths::{
    ENGRAM_LOST_PLACES_LIMIT, EngramCheckTarget, EngramShellCommands, EngramShellDirectory,
    EngramShellMove, engram_absolute_launcher_script_root, engram_canonical_path,
    engram_canonical_path_key, engram_change_names_target, engram_changes_directory,
    engram_check_worktree_from, engram_command_directories, engram_dart_worktree_matches,
    engram_directory_shortcut, engram_exact_path_key, engram_has_absolute_launcher_script,
    engram_launcher_observation_worktree, engram_launcher_writer_worktree,
    engram_literal_directory, engram_local_project_root, engram_msys_drive_path,
    engram_network_path, engram_note_shell_move, engram_observed_check_root, engram_path_key,
    engram_path_within, engram_project_launcher_worktree, engram_relative_launcher_writer_worktree,
    engram_resolve_shell_move, engram_settle_shell_move, engram_shell_commands, engram_shell_move,
    engram_shell_position, engram_word_changes_directory, engram_worktree_root,
    engram_worktree_root_path,
};
#[cfg(test)]
pub(crate) use self::paths::{
    engram_canonical_local_path_with, engram_is_untrusted_link_target,
    engram_project_launcher_worktree_with_arg_path, engram_resolve_fallback_pushd_dir_with,
    engram_resolve_local_path_with,
};
pub(crate) use self::recognition::{
    EngramCheckCommand, EngramCommandExit, EngramShellDialect, engram_acp_command_exit,
    engram_check_command, engram_check_command_in, engram_check_command_like,
    engram_check_fingerprint, engram_check_result_lines, engram_check_showed_passing_tests,
    engram_claude_command_exit, engram_codex_command_exit, engram_collapse_whitespace,
    engram_detached_focused_writer, engram_focused_launcher, engram_focused_launcher_words,
    engram_is_launch_only_focused_command, engram_is_test_command,
    engram_normalized_check_fingerprint, engram_observed_focused_launch,
    engram_possible_absolute_launchers, engram_private_stop_command_words, engram_program_name,
    engram_shell_words, engram_truncate_utf8, engram_unwrap_shell_command,
    engram_wrapper_sets_directory,
};

#[cfg(test)]
pub(crate) use self::{
    build::*, focused_node::*, launcher_stages::*, one_call::*, paths::*, recognition::*,
    toolchain::*,
};
