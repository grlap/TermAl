// Native Node test interpretation and shared direct-Vitest argv recognition
// and feedback. Registered record policy, launcher validation and the
// lifecycle's source/grant fences own admission; only Node TAP/spec is counted here.

use crate::engram::check::build::{
    EngramBuildDiagnostic, EngramBuildRejection, engram_pipe_rejection,
    engram_validated_focused_stage_result,
};
use crate::engram::check::one_call::engram_one_call_prefix;
use crate::engram::check::paths::{
    engram_msys_drive_path, engram_network_path, engram_resolve_absolute_launcher_script_root,
};
use crate::engram::check::recognition::{
    EngramCheckCommand, EngramCommandExit, EngramShellDialect, engram_check_command_in,
    engram_focused_launch_dialect, engram_focused_launch_env_prefix_len, engram_focused_launcher,
    engram_focused_launcher_words, engram_has_unquoted_line_break, engram_is_test_command,
    engram_program_name, engram_shell_word_spans_as, engram_unwrap_shell_command,
};
use crate::engram::turn_checks::{EngramTurnCheck, EngramVerificationKind};
use crate::engram::verification_record::{
    EngramVerificationRecordCheckKind, EngramVerificationRecordMode,
    engram_verification_record_check_kind,
};
use crate::host_reads::bounded_file_read::{file_metadata_is_link, read_bounded_file_versioned};
use serde_json::Value;
use std::path::Path as FsPath;

const ENGRAM_PROJECT_FILE_MAX_BYTES: usize = 4096;

/// Known repository launcher family for a command's execution directory.
/// Used only to choose truthful feedback for detached focused invocations
/// without `--notify`; never alters recognition, registration, or admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramFocusedLauncherKind {
    TermAl,
    Engram,
    Unknown,
}

fn engram_focused_launcher_kind_for_project_id(project_id: &str) -> EngramFocusedLauncherKind {
    match project_id.trim() {
        "github.com/grlap/TermAl" => EngramFocusedLauncherKind::TermAl,
        "github.com/grlap/Engram" => EngramFocusedLauncherKind::Engram,
        _ => EngramFocusedLauncherKind::Unknown,
    }
}

fn engram_path_is_local_absolute(path: &FsPath) -> bool {
    path.is_absolute()
        && !engram_network_path(&path.to_string_lossy())
        && !path.components().any(|component| {
            matches!(component, std::path::Component::ParentDir)
                || matches!(component, std::path::Component::Normal(part) if part == "..")
        })
}

fn engram_reported_cwd_is_local_absolute(cwd: &str) -> bool {
    if engram_network_path(cwd) {
        return false;
    }
    let normalized = engram_msys_drive_path(cwd);
    engram_path_is_local_absolute(FsPath::new(normalized.as_ref()))
}

fn engram_launcher_script_present_in_dir(dir: &FsPath) -> bool {
    let scripts_dir = dir.join("scripts");
    let Ok(scripts_meta) = std::fs::symlink_metadata(&scripts_dir) else {
        return false;
    };
    if !scripts_meta.is_dir() || file_metadata_is_link(&scripts_meta) {
        return false;
    }
    let launcher = scripts_dir.join("test-launcher.mjs");
    let Ok(launcher_meta) = std::fs::symlink_metadata(&launcher) else {
        return false;
    };
    launcher_meta.is_file() && !file_metadata_is_link(&launcher_meta)
}

fn engram_focused_launcher_kind_in_dir(dir: &FsPath) -> EngramFocusedLauncherKind {
    if !engram_path_is_local_absolute(dir) {
        return EngramFocusedLauncherKind::Unknown;
    }
    let project_file = dir.join(".engram-project");
    let Ok((bytes, _)) = read_bounded_file_versioned(&project_file, ENGRAM_PROJECT_FILE_MAX_BYTES)
    else {
        return EngramFocusedLauncherKind::Unknown;
    };
    if bytes.is_empty() {
        return EngramFocusedLauncherKind::Unknown;
    }
    let Ok(contents) = std::str::from_utf8(&bytes) else {
        return EngramFocusedLauncherKind::Unknown;
    };
    let kind = engram_focused_launcher_kind_for_project_id(contents);
    if kind == EngramFocusedLauncherKind::Unknown || !engram_launcher_script_present_in_dir(dir) {
        return EngramFocusedLauncherKind::Unknown;
    }
    kind
}

/// Identifies the repository launcher in the command's local execution
/// directory using TermAl's existing path rules (`engram_network_path`,
/// `engram_msys_drive_path`) and bounded same-entry `.engram-project` read
/// (`read_bounded_file_versioned`), plus a direct non-link
/// `scripts/test-launcher.mjs` check inside that directory (never walking up to
/// an enclosing repository; advisory feedback only, never alters recognition,
/// registration, or admission). Returns `Unknown` when the session workdir or
/// any supplied `cwd` is relative or a network spelling, when `.engram-project`
/// or the launcher script is absent, unrecognized, or linked, when the shell
/// position is lost, or when candidate shell directories disagree.
pub(crate) fn engram_focused_launcher_kind_for_command(
    command: &str,
    workdir: &FsPath,
    directories: Option<&[Option<String>]>,
) -> EngramFocusedLauncherKind {
    if !engram_path_is_local_absolute(workdir) {
        return EngramFocusedLauncherKind::Unknown;
    }
    if let Some(directories) = directories {
        for directory in directories {
            if let Some(cwd) = directory.as_deref()
                && !engram_reported_cwd_is_local_absolute(cwd)
            {
                return EngramFocusedLauncherKind::Unknown;
            }
        }
    }
    if let Some((directory, _)) = engram_one_call_prefix(command.trim()) {
        if !engram_reported_cwd_is_local_absolute(&directory) {
            return EngramFocusedLauncherKind::Unknown;
        }
        let normalized = engram_msys_drive_path(&directory);
        return engram_focused_launcher_kind_in_dir(FsPath::new(normalized.as_ref()));
    }
    if let Some(spans) = engram_shell_word_spans_as(command.trim(), false)
        && spans
            .first()
            .is_some_and(|(_, program)| engram_program_name(program) == "node")
        && let Some((_, script)) = spans.get(1)
        && let Some(derived_root) = engram_resolve_absolute_launcher_script_root(script)
    {
        return engram_focused_launcher_kind_in_dir(&derived_root);
    }
    let Some(directories) = directories.filter(|directories| !directories.is_empty()) else {
        return EngramFocusedLauncherKind::Unknown;
    };
    let mut resolved_kind = None;
    for directory in directories {
        let kind = match directory.as_deref() {
            None => engram_focused_launcher_kind_in_dir(workdir),
            Some(cwd) => {
                let normalized = engram_msys_drive_path(cwd);
                engram_focused_launcher_kind_in_dir(FsPath::new(normalized.as_ref()))
            }
        };
        if kind == EngramFocusedLauncherKind::Unknown {
            return EngramFocusedLauncherKind::Unknown;
        }
        match resolved_kind {
            None => resolved_kind = Some(kind),
            Some(existing) if existing == kind => {}
            Some(_) => return EngramFocusedLauncherKind::Unknown,
        }
    }
    resolved_kind.unwrap_or(EngramFocusedLauncherKind::Unknown)
}

fn engram_is_direct_vitest_script(script: &str) -> bool {
    let script = script.replace('\\', "/");
    script == "node_modules/vitest/vitest.mjs"
        || script.ends_with("/node_modules/vitest/vitest.mjs")
}

/// Vitest's native JavaScript CLI avoids Windows package-manager shims. Only
/// execution mode and bounded selection/reporting options identify this Test;
/// unknown options, watch, discovery and help never borrow the stage's label.
pub(crate) fn engram_is_direct_vitest_run(args: &[String]) -> bool {
    let [script, mode, rest @ ..] = args else {
        return false;
    };
    if mode != "run" || !engram_is_direct_vitest_script(script) {
        return false;
    }
    let mut index = 0;
    while let Some(arg) = rest.get(index) {
        if arg.is_empty() {
            return false;
        }
        if arg.starts_with('-') {
            let (option, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(option, value)| {
                    (option, Some(value))
                });
            if !matches!(
                option,
                "--root"
                    | "--config"
                    | "-c"
                    | "--project"
                    | "--testNamePattern"
                    | "-t"
                    | "--reporter"
                    | "--outputFile"
                    | "--maxWorkers"
                    | "--testTimeout"
            ) {
                return false;
            }
            let value = match inline {
                Some(value) => value,
                None => {
                    index += 1;
                    let Some(value) = rest.get(index) else {
                        return false;
                    };
                    value.as_str()
                }
            };
            if value.is_empty() || value.starts_with('-') {
                return false;
            }
        }
        index += 1;
    }
    true
}

pub(crate) fn engram_focused_node_words(program: &str, args: &[String]) -> Option<Vec<String>> {
    let [node, rest @ ..] = engram_focused_launcher_words(program, args)?.ok()? else {
        return None;
    };
    if engram_program_name(node) != "node" || rest.first()?.as_str() != "--test" {
        return None;
    }
    let mut index = 1;
    let mut files = false;
    let mut literal_files = false;
    while let Some(arg) = rest.get(index) {
        if arg == "--" && !literal_files {
            files = true;
            literal_files = true;
            index += 1;
            continue;
        }
        if literal_files || !arg.starts_with('-') {
            files = true;
        } else {
            if files {
                return None;
            }
            // Standalone runner control; preserve it in argv without consuming
            // a value or changing how the validated terminal counts are read.
            if arg == "--test-force-exit" {
                index += 1;
                continue;
            }
            let (option, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(option, value)| {
                    (option, Some(value))
                });
            if !matches!(
                option,
                "--test-name-pattern"
                    | "--test-skip-pattern"
                    | "--test-reporter"
                    | "--test-concurrency"
                    | "--test-timeout"
            ) {
                return None;
            }
            let value = match inline {
                Some(value) => value,
                None => {
                    index += 1;
                    rest.get(index)?.as_str()
                }
            };
            if value.is_empty()
                || (option == "--test-reporter" && !matches!(value, "tap" | "spec"))
                || (matches!(option, "--test-concurrency" | "--test-timeout")
                    && !value.parse::<u64>().is_ok_and(|n| n > 0))
            {
                return None;
            }
        }
        index += 1;
    }
    Some(
        std::iter::once(node.clone())
            .chain(rest.iter().cloned())
            .collect(),
    )
}

pub(crate) fn engram_is_focused_node_check(check: &EngramCheckCommand) -> bool {
    check.kind == EngramVerificationKind::Test
        && engram_focused_node_words(&check.program, &check.argv[1..]).is_some()
}

/// A matched terminal stage and coherent native-runner counts are both needed.
/// No counts or positive-looking summary text can rescue unvalidated artifacts.
/// A rejection whose run reported a terminal keeps that exit and names the
/// first guard that failed, as a Build's does (`EngramBuildDiagnostic`); the
/// exit stays out of the check's own, so it earns nothing. Only a run that
/// reported no terminal at all ends without an exit status.
pub(crate) fn engram_focused_node_completion(
    check: &EngramTurnCheck,
    session_id: &str,
    output: &str,
    exit: EngramCommandExit,
) -> (
    EngramCommandExit,
    Vec<String>,
    bool,
    Option<EngramBuildDiagnostic>,
) {
    use EngramBuildRejection as Rejected;
    let validated = || {
        // A pipe, list, redirection or substitution, as TermAl reads the line,
        // could mask the launcher's exit, so the exit cannot be the test's.
        if !check.command.simple {
            // Diagnostics only: a wholly quoted-looking pipe may be a
            // single command, but wrapper/unknown runtime text proves no
            // containment. Do not falsely call that command a real pipeline.
            return Err(engram_pipe_rejection(&check.command));
        }
        let words = &check.command.argv;
        let node =
            engram_focused_node_words(&check.command.program, &words[1..]).ok_or(Rejected::Argv)?;
        let (native, stage) =
            engram_validated_focused_stage_result(check, session_id, output, exit, &node)?;
        let counts = stage
            .get("tests")
            .filter(|counts| counts.is_object())
            .ok_or(Rejected::Counts)?;
        if counts.get("runner").and_then(Value::as_str) != Some("node-test") {
            return Err(Rejected::Runner);
        }
        let count = |name: &str| {
            counts
                .get(name)
                .and_then(Value::as_u64)
                .ok_or(Rejected::Counts)
        };
        let (passed, failed, ignored) = (count("passed")?, count("failed")?, count("ignored")?);
        let executed = passed.checked_add(failed).ok_or(Rejected::Counts)?;
        executed.checked_add(ignored).ok_or(Rejected::Counts)?;
        if executed == 0 || (native == 0) != (failed == 0) {
            return Err(Rejected::Counts);
        }
        Ok((native, passed, failed, ignored))
    };
    match validated() {
        Ok((native, passed, failed, ignored)) => (
            EngramCommandExit::Code(native),
            vec![
                // Generated only from the validated stage, so the existing
                // one-call guard can attribute a nonzero exit to the runner.
                format!("focused: {}", if native == 0 { "passed" } else { "failed" }),
                format!(
                    "focused Node tests: passed={passed} failed={failed} ignored={ignored}; native exit {native}"
                ),
            ],
            native == 0 && passed > 0,
            None,
        ),
        Err(rejection)
            if matches!(
                exit,
                EngramCommandExit::Code(_) | EngramCommandExit::ReportedSuccess
            ) =>
        {
            (
                EngramCommandExit::Unknown,
                Vec::new(),
                false,
                Some(EngramBuildDiagnostic::test_rejected(exit, rejection)),
            )
        }
        Err(_) => (
            EngramCommandExit::Unknown,
            vec![
                "focused Node Test evidence unavailable or inconsistent; no passing credit"
                    .to_owned(),
            ],
            false,
            None,
        ),
    }
}

/// Only this bounded foreground launcher form gets a non-recognition notice.
/// Describe non-test commands separately from unsupported test forms. This
/// changes feedback only; recognized checks (including Builds) stay excluded.
#[cfg(test)]
pub(crate) fn engram_unsupported_focused_line(command: &str) -> Option<String> {
    engram_unsupported_focused_line_in(command, EngramShellDialect::Unknown)
}

/// Provenance-aware variant of `engram_unsupported_focused_line`, sharing
/// shell-dialect precedence and `$` refusal on POSIX env prefixes with
/// `engram_parse_focused_launch`.
#[cfg(test)]
pub(crate) fn engram_unsupported_focused_line_in(
    command: &str,
    runtime: EngramShellDialect,
) -> Option<String> {
    engram_unsupported_focused_line_with(command, runtime, || EngramFocusedLauncherKind::Unknown)
}

/// Launcher-aware variant of `engram_unsupported_focused_line`, resolving the
/// repository launcher lazily only for detached invocations without `--notify`.
#[cfg(test)]
pub(crate) fn engram_unsupported_focused_line_with(
    command: &str,
    runtime: EngramShellDialect,
    resolve_launcher: impl FnOnce() -> EngramFocusedLauncherKind,
) -> Option<String> {
    engram_unsupported_focused_feedback_with(command, runtime, resolve_launcher)
        .map(|(line, _)| line)
}

/// Like `engram_unsupported_focused_line_with`, also reporting whether the
/// notice belongs to a detached focused launcher invocation (with or without
/// `--notify`) whose guidance may be revised if later command or `cwd` updates
/// arrive before completion.
pub(crate) fn engram_unsupported_focused_feedback_with(
    command: &str,
    runtime: EngramShellDialect,
    resolve_launcher: impl FnOnce() -> EngramFocusedLauncherKind,
) -> Option<(String, bool)> {
    if engram_check_command_in(command, runtime).is_some() {
        return None;
    }
    let command_line = command.trim();
    let (line, dialect) = if let Some((_, inner)) = engram_one_call_prefix(command_line) {
        let (line, wrapper) = engram_unwrap_shell_command(inner);
        // The supported one-call form never starts another shell after pushd.
        if wrapper != EngramShellDialect::Unknown {
            return None;
        }
        (line, engram_focused_launch_dialect(wrapper, runtime))
    } else {
        let (line, wrapper) = engram_unwrap_shell_command(command_line);
        (line, engram_focused_launch_dialect(wrapper, runtime))
    };
    // Diagnose only a supported simple envelope, not arbitrary shell scripts.
    // This is feedback classification and never admits a Test or Build.
    if engram_has_unquoted_line_break(&line)
        || line.contains(['|', '&', ';', '<', '>', '`', '\n', '\r'])
        || line.contains("$(")
    {
        return None;
    }
    let spans = engram_shell_word_spans_as(&line, dialect == EngramShellDialect::Bash)?;
    let env_prefix_len = engram_focused_launch_env_prefix_len(&line, dialect, &spans)?;
    if env_prefix_len > 0 && line.contains('$') {
        return None;
    }
    let words: Vec<String> = spans
        .into_iter()
        .skip(env_prefix_len)
        .map(|(_, word)| word)
        .collect();
    let inner = match engram_focused_launcher(&engram_program_name(&words[0]), &words[1..])? {
        Ok(launch) if launch.detached => {
            let status = if launch.input == Some("plain") {
                "Plain input produces no registered verification record."
            } else if engram_verification_record_check_kind(
                EngramVerificationRecordMode::Focused,
                "focused",
                launch.inner,
                &[],
            ) != Some(EngramVerificationRecordCheckKind::Test)
            {
                "No Test record will follow for this detached command."
            } else {
                "For registered committed input, the run summary reports the worker's verification status at completion."
            };
            if !launch.has_notify {
                return Some((
                    match resolve_launcher() {
                        EngramFocusedLauncherKind::TermAl => format!(
                            "[TermAl] Focused launcher {line:?} uses --detach without a coordinator. The TermAl launcher requires --notify SESSION naming a different session before it starts a detached run."
                        ),
                        EngramFocusedLauncherKind::Engram if launch.input == Some("plain") => {
                            format!(
                                "[TermAl] Focused launcher {line:?} uses --detach without --notify. Check the launcher's startup receipt to see whether the run was accepted or refused. {status}"
                            )
                        }
                        EngramFocusedLauncherKind::Engram => format!(
                            "[TermAl] Focused launcher {line:?} uses --detach without --notify. The Engram launcher supports native host test-run-wait completion (check the startup receipt for the registered wait); the worker runs separately. {status}"
                        ),
                        EngramFocusedLauncherKind::Unknown => format!(
                            "[TermAl] Focused launcher {line:?} uses --detach without --notify. Check the launcher's startup receipt for whether the detached run started and how completion will be reported."
                        ),
                    },
                    true,
                ));
            }
            return Some((
                format!(
                    "[TermAl] Focused launcher {line:?} uses --detach. The worker runs separately. {status}"
                ),
                true,
            ));
        }
        Ok(launch) if env_prefix_len == 0 => launch.inner,
        Ok(_) => return None,
        Err(reason) if env_prefix_len == 0 => {
            return Some((
                format!(
                    "[TermAl] Unsupported focused launcher form {line:?}: {reason}; \
                     no Test or Build record will follow; use supported foreground launcher options."
                ),
                false,
            ));
        }
        Err(_) => return None,
    };
    let [inner, inner_args @ ..] = inner else {
        return None;
    };
    let inner_program = engram_program_name(inner);
    // Native Node --test may express test intent while falling outside the
    // bounded foreground grammar. --no-run and lint/script commands do not
    // claim a Test; they may still have evidence of another verification kind.
    let test_intent = engram_is_test_command(&inner_program, inner_args)
        || (inner_program == "node"
            && inner_args
                .first()
                .is_some_and(|arg| arg == "--test" || engram_is_direct_vitest_script(arg)));
    Some((
        if test_intent {
            format!(
                "[TermAl] Unsupported focused test-runner form {line:?}: no Test record will follow; \
                 use a supported test runner form."
            )
        } else {
            format!(
                "[TermAl] Focused launcher command {line:?}: its inner command is not a recognized \
                 test runner; no Test record will follow; no rerun is needed."
            )
        },
        false,
    ))
}
