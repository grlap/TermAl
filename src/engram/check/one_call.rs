// The one-call form, `pushd "DIR" && TEST`: the one line whose test TermAl
// credits to the directory the line names rather than to where it presumes
// the shell is, since a runtime that reports no directory (Claude) may
// return its shell to the project between calls. Owns the form's grammar
// (`engram_one_call_prefix`, `engram_one_call_reads`), which sessions are
// told it up front (`engram_one_call_offered_up_front`), whether its end's
// exit is its test's own (`engram_check_exit_is_the_tests`), which decides
// the outcome its end may claim (`engram_check_command_outcome`) and what
// its evidence says of that exit (`engram_check_summary` and
// `engram_check_refs` in `recognition.rs` ask it), the near
// misses of a test run after another command on its line, after the form's
// `pushd` with something the form does not take, or in the form but for its
// DIR, written in Git Bash's spelling of a drive (`engram_embedded_test`,
// `EngramNearMiss`, `engram_one_call_git_bash_dir`), and which host line a
// recognised test that gets no check leaves for the agent, with which remedy
// (`engram_uncredited_test_line_for_agent`). Does not own the recognition of a plain
// test line or the wording of a check's evidence
// (`recognition.rs`), where a check is credited
// (`engram_check_worktree_from` in `paths.rs`), the wording of
// the host lines (`engram/source/roots.rs`), or the check lifecycle
// (`engram/turn_checks/lifecycle.rs`). New module: the choice of host line for a test
// that gets no check, formerly inline in `note_engram_command_started`
// (`engram/turn_checks/lifecycle.rs`), now lives here with the form's new grammar,
// outcome rule and near misses, which would otherwise have grown
// `recognition.rs`.

use crate::engram::check::launcher_stages::engram_launcher_verdict;
use crate::engram::check::paths::{
    engram_absolute_launcher_script_root, engram_exact_path_key,
    engram_has_absolute_launcher_script, engram_has_unquoted_expression, engram_is_msys_drive_path,
    engram_msys_drive_path, engram_network_path, engram_resolve_absolute_launcher_script_root,
    engram_resolve_shell_move, engram_worktree_root_path,
};
use crate::engram::check::recognition::{
    EngramCheckCommand, EngramCommandExit, EngramShellDialect, engram_check_command,
    engram_check_line, engram_check_outcome, engram_is_absolute_launcher_script,
    engram_is_result_line, engram_launcher_stage_line, engram_plain_check_command,
    engram_shell_word_spans_as, engram_truncate_utf8, engram_unwrap_shell_command,
};
use crate::engram::host_adapter::EngramExecutionOutcome;
use crate::engram::source::{
    EngramRemedyFacts, EngramUnconfirmedReason, engram_source_root_display,
    engram_source_root_unconfirmed_line, engram_source_root_unconfirmed_line_direct,
    engram_source_root_withheld_line, engram_source_root_withheld_line_direct,
};
#[cfg(test)]
use crate::engram::turn_checks::EngramTurnCheckEnd;
use crate::engram::turn_checks::engram_launcher_words;
use crate::engram::turn_checks::{ENGRAM_CHECK_REF_MAX_BYTES, EngramVerificationKind};
use crate::wire::Agent;
use std::path::{Path as FsPath, PathBuf};

/// At most this many bytes of a test's own command are named in a remedy
/// (`engram_one_call_template`); a longer one is named `<test>`, so an
/// agent's long command line does not swell its next prompt.
const ENGRAM_ONE_CALL_REMEDY_TEST_MAX_BYTES: usize = 256;

/// The directory and the test of the one-call form, `pushd "DIR" && TEST`,
/// matched exactly rather than read as a shell reads a line, because this is
/// one form TermAl can model completely in every shell that runs it:
/// - a bare line, with no wrapper to start another shell;
/// - `pushd` spelled exactly so, in lower case: bash, PowerShell 7 and cmd
///   all run it as a change of the shell's own directory, cmd's across drives
///   too. Bash's builtins are case-sensitive, so `PUSHD` there is a search of
///   the path, and a program that only looks like the builtin
///   (`/usr/bin/pushd`, `pushd.exe`) cannot change its parent's directory;
/// - one double-quoted DIR, a native absolute path made only of ASCII
///   letters, digits, spaces and `_ . - /`, with `:` only after the drive
///   letter and `\` only on Windows (a `:` further on names an alternate data
///   stream there, and PowerShell on other systems reads `x:` as a drive and
///   `\` as a separator where the file system does not), with no `.` or `..`
///   step, no doubled or trailing backslash and no network prefix, so that no
///   shell expands or escapes anything in it and every one reads the same
///   directory;
/// - then `&&`, so the test runs only once the change succeeded (`;` would
///   run it where the shell was after a failed one).
///
/// Anything else, `cd DIR && TEST` included, is not this form.
pub(crate) fn engram_one_call_prefix(line: &str) -> Option<(String, &str)> {
    let rest = line.strip_prefix("pushd ")?.trim_start_matches(' ');
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let (directory, rest) = (&rest[..end], &rest[end + 1..]);
    let test = rest
        .trim_start_matches(' ')
        .strip_prefix("&&")?
        .trim_start_matches(' ');
    let plain = |(index, character): (usize, char)| {
        character.is_ascii_alphanumeric()
            || " _.-/".contains(character)
            || (cfg!(windows) && (character == '\\' || (character == ':' && index == 1)))
    };
    let canonical = !directory.is_empty()
        && directory.char_indices().all(plain)
        && directory
            .split(['\\', '/'])
            .all(|step| step != "." && step != "..")
        && !directory.contains(r"\\")
        && !directory.ends_with('\\')
        && FsPath::new(directory).is_absolute()
        && !engram_network_path(directory);
    (canonical && !test.is_empty()).then(|| (directory.to_owned(), test))
}

/// Whether the one-call form can name `root` (as the host lines show it) as
/// its DIR, so that a remedy may offer the form for a test there: one path
/// outside the form's grammar (`José`, `(x)`, `$`) cannot be named at all.
pub(crate) fn engram_one_call_reads(root: &str) -> bool {
    engram_one_call_prefix(&format!("pushd \"{root}\" && cargo test")).is_some()
}

/// Whether a session of `agent` is told the one-call form when it is bound
/// to a named root, before any test of it goes without credit
/// (`engram_source_root_line`). Only Claude's runtime reports no directory
/// for a command and runs the line as the agent wrote it: its shell alone may
/// be back in the project between calls, and it alone surely runs the bare
/// form. Codex reports its directory and wraps each line in a shell of its
/// own, which the form cannot be; an ACP runtime may report one or not, call
/// by call. Those are offered the form only once a test of theirs went
/// without credit in a shape the form carries (`engram_one_call_template`).
/// TermAl records a Claude command only from its `Bash` tool
/// (claude/turn_processing.rs),
/// which runs the line in bash (Git Bash on Windows), so the form offered up
/// front never meets Windows PowerShell 5.1, which cannot read `&&`; were it
/// to, each such test would end unknown, never failed
/// (`engram_check_command_outcome`). That holds only because of what TermAl
/// records: a test Claude runs through its `PowerShell` tool is not recorded
/// at all, so it gets no check and no host line, in whatever shape.
pub(crate) fn engram_one_call_offered_up_front(agent: Agent) -> bool {
    agent == Agent::Claude
}

/// Whether `exit`, how `check`'s line ended, is its test's own. Always for a
/// plain line. A one-call line exits non-zero also when its `pushd`, or the
/// shell's reading of the line, failed and the test never ran (Windows
/// PowerShell cannot parse `&&`; a shell may lack `pushd`), so its non-zero
/// exit is the test's only when the test's runner stated its result in the
/// check's output (`result_lines`, `engram_is_result_line` for the check's
/// own program): it ran, so its `pushd` succeeded, and `pushd && TEST` exits
/// as its last command did. A size inventory is the test's output, not the
/// runner's result line, and does not count. Its success needs both to have
/// run, so it is the test's own.
pub(crate) fn engram_check_exit_is_the_tests(
    check: &EngramCheckCommand,
    exit: EngramCommandExit,
    result_lines: &[String],
) -> bool {
    if check.kind == EngramVerificationKind::Build {
        return match exit {
            // Only the completion parser generates this line, after validating
            // the focused stage. Test summaries never prove build execution.
            EngramCommandExit::Code(code) if check.program == "node" => {
                result_lines == [format!("focused build: native exit {code}")]
            }
            EngramCommandExit::Code(code) => code == 0 || check.directory.is_none(),
            _ => false,
        };
    }
    match exit {
        EngramCommandExit::Code(code) if code != 0 && check.directory.is_some() => result_lines
            .iter()
            .any(|line| engram_is_result_line(&check.program, line.trim())),
        _ => true,
    }
}

/// `engram_check_outcome` for `check`, which ended `exit` with its runner's
/// `result_lines`: an exit that is not its test's own
/// (`engram_check_exit_is_the_tests`), or a test launcher's that came with
/// no sign its run executed (`engram_launcher_exit_without_run`), is
/// unknown.
pub(crate) fn engram_check_command_outcome(
    check: &EngramCheckCommand,
    exit: EngramCommandExit,
    result_lines: &[String],
) -> Option<EngramExecutionOutcome> {
    if exit == EngramCommandExit::NotFinished {
        return None;
    }
    let exit = if engram_check_exit_is_the_tests(check, exit, result_lines)
        && !engram_launcher_exit_without_run(check, exit, result_lines)
    {
        exit
    } else {
        EngramCommandExit::Unknown
    };
    engram_check_outcome(exit, check.simple)
}

/// The outcome of a check of `command` that ended as `end` says, judged from
/// its exit and result lines (`engram_check_command_outcome`), unknown for a
/// launcher run whose own terminal record says it ran no stage
/// (`EngramTurnCheckEnd::launcher_ran_no_stage`): a run refused before its
/// first stage prints a `FAIL RUN exit=1` verdict, but tested nothing.
#[cfg(test)]
pub(crate) fn engram_check_end_outcome(
    command: &EngramCheckCommand,
    end: &EngramTurnCheckEnd,
) -> Option<EngramExecutionOutcome> {
    engram_check_command_outcome(command, end.exit, &end.result_lines).map(|outcome| {
        if end.launcher_ran_no_stage {
            EngramExecutionOutcome::Unknown
        } else {
            outcome
        }
    })
}

/// Whether `check` is a test launcher's test whose non-zero `exit` came with
/// no sign that its run executed: among its `result_lines`, neither the
/// run's verdict `PASS|FAIL RUN exit=CODE` (`engram_launcher_verdict`) nor a
/// stage line `NAME: passed|failed`. A launcher that refuses before its run
/// starts, as when its registration is aborted, prints only `FAIL launcher:
/// …` and exits 1 having run no test, in the one-call form and the plain
/// form alike, so that exit is no test's failure.
fn engram_launcher_exit_without_run(
    check: &EngramCheckCommand,
    exit: EngramCommandExit,
    result_lines: &[String],
) -> bool {
    matches!(exit, EngramCommandExit::Code(code) if code != 0)
        && check.kind == EngramVerificationKind::Test
        && engram_launcher_words(check).is_some()
        && !result_lines.iter().any(|line| {
            let line = line.trim();
            engram_launcher_verdict(line).is_some() || engram_launcher_stage_line(line).is_some()
        })
}

/// The recognised test a line runs after another command, `A && TEST` or
/// `A; TEST` (in a wrapper's script too): the near miss of the one-call form
/// (`cd "DIR" && cargo test`), whose test runs somewhere TermAl cannot place.
/// `None` for a line with no such test; a build after another command is
/// none, since it is no test. Asked only of a line that is no check
/// itself (its caller has just recognised none in it, so the line is not read
/// twice on the runtime's event reader): a one-call line would otherwise
/// yield its own test. Its agent is told why, where it would otherwise get no
/// check and no word. A test inside a wrapper's script keeps the wrapper's
/// dialect: its runtime wraps what it runs, so the one-call form, a bare
/// line, is not one it could run (`engram_one_call_template`). A best effort
/// for a hint, never for credit: the line is split only at unquoted `&&` and
/// `;`, so a test after `||` or on a later line of a script still goes
/// without a word, and a backslash escape (`\"`) is not read, so a quote it
/// escapes may end a quoted string early.
pub(crate) fn engram_embedded_test(command: &str) -> Option<EngramCheckCommand> {
    let (script, dialect) = engram_unwrap_shell_command(command.trim());
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut chars = script.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        match (quote, character) {
            (None, '\'' | '"') => quote = Some(character),
            (Some(open), close) if open == close => quote = None,
            (None, ';') => {
                segments.push(&script[start..index]);
                start = index + 1;
            }
            (None, '&') if chars.peek().is_some_and(|(_, next)| *next == '&') => {
                chars.next();
                segments.push(&script[start..index]);
                start = index + 2;
            }
            _ => {}
        }
    }
    segments.push(&script[start..]);
    // Only a test is told of: a build after another command
    // (`A; cargo build`) is no test, and its line would name it one.
    segments
        .into_iter()
        .skip(1)
        .filter_map(engram_plain_check_command)
        .find(|check| check.kind == EngramVerificationKind::Test)
        .map(|check| match dialect {
            EngramShellDialect::Unknown => check,
            wrapper => EngramCheckCommand {
                dialect: wrapper,
                ..check
            },
        })
}

/// Where on its line a recognised test that is no check ran
/// (`engram_embedded_test`), when not alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramNearMiss {
    /// After another command (`cd "DIR" && TEST`, `A; TEST`).
    AfterCommand,
    /// After the one-call form's `pushd "DIR" &&`, but with something the
    /// form does not take: a pipe, redirection or list after the test, or a
    /// shell of its own around it (`pushd "DIR" && cargo test 2>&1 | tail`).
    AfterPushd,
    /// After what would be the one-call form's `pushd "DIR" &&` on Windows,
    /// but with DIR in Git Bash's spelling of a drive (`/c/…`), which the form
    /// does not take: PowerShell would read it as `\c\…` on the current drive.
    /// The spelling Claude's Bash tool (Git Bash) favours. `test_alone`:
    /// whether the line, its DIR written as Windows names it, would be the
    /// form itself, or would still hold more than its one test alone.
    GitBashDir { test_alone: bool },
}

impl EngramNearMiss {
    /// How the test of `command`, a line that is no check itself, sits on it.
    pub(crate) fn of(command: &str) -> Self {
        let command = command.trim();
        if engram_one_call_prefix(command).is_some() {
            Self::AfterPushd
        } else if let Some(test_alone) = engram_one_call_git_bash_dir(command) {
            Self::GitBashDir { test_alone }
        } else {
            Self::AfterCommand
        }
    }
}

/// For `line`, which would start as the one-call form on Windows were its
/// DIR, written in Git Bash's spelling of a drive (`/c/…`,
/// `engram_is_msys_drive_path`), written as Windows names it (`C:/…`,
/// `engram_msys_drive_path`): whether the line so written would be the form
/// itself, its test alone. `None` for any other line, and always on another
/// system, where `/c/…` is a path of its own.
pub(crate) fn engram_one_call_git_bash_dir(line: &str) -> Option<bool> {
    let rest = line.strip_prefix("pushd ")?.trim_start_matches(' ');
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let (directory, after) = (&rest[..end], &rest[end + 1..]);
    if !engram_is_msys_drive_path(directory) {
        return None;
    }
    let windows = engram_msys_drive_path(directory);
    let rewritten = format!("pushd \"{windows}\"{after}");
    engram_one_call_prefix(&rewritten)?;
    Some(engram_check_command(&rewritten).is_some())
}

/// The test to name in the one-call form's remedy for `check`, whose turn is
/// measured in `measured_in`: its own command, or `<test>` when that is
/// longer than a host line should carry. `None` for a test the form could not
/// carry (one run inside a wrapper or in a compound line, whose runtime could
/// not run a bare `pushd` line) or for a worktree whose path the form cannot
/// read. The directory is always left to the agent (`pushd "DIR" && TEST`,
/// with DIR the absolute directory in the worktree where the test runs):
/// TermAl names no directory it would have to guess, since a test meant for
/// one inside the worktree would run somewhere else.
pub(crate) fn engram_one_call_template(
    check: &EngramCheckCommand,
    measured_in: &FsPath,
) -> Option<String> {
    let root = engram_source_root_display(&measured_in.to_string_lossy());
    let carried = check.simple
        && (check.dialect == EngramShellDialect::Unknown || check.literal_pipe)
        && engram_one_call_reads(&root);
    carried.then(|| {
        if check.normalized.len() <= ENGRAM_ONE_CALL_REMEDY_TEST_MAX_BYTES {
            check.normalized.clone()
        } else {
            format!("<{}>", check.kind.label())
        }
    })
}

/// Placement feedback permits later admission when a runtime supplies cwd;
/// argument refusals retain the once-per-command withholding marker.
pub(crate) enum EngramUncreditedLine {
    Placement(String),
    Arguments(String),
}

impl EngramUncreditedLine {
    pub(crate) fn into_arguments(self) -> Option<String> {
        match self {
            Self::Arguments(line) => Some(line),
            Self::Placement(_) => None,
        }
    }
}

/// Agent-based heuristic for whether `agent` uses a Windows shell where
/// `pushd "DIR" && TEST` is not runnable (Windows PowerShell 5.1) and therefore
/// needs a single-command direct launcher remedy instead. The emitted
/// `node "<abs>" ...` form is shell-neutral and also runs cleanly in `cmd.exe`
/// and PowerShell 7.
pub(crate) fn engram_windows_powershell_remedy(agent: Agent) -> bool {
    cfg!(windows) && agent == Agent::Gemini
}

/// Actionable direct-launcher remedy clause for unassociated registered runs.
/// Uses purely in-memory path comparisons so callers may invoke it under the
/// state lock. On Windows PowerShell 5.1 sessions whose workdir differs from
/// the named linked worktree, emits the single-command absolute launcher form
/// that PowerShell 5.1 can run directly.
pub(crate) fn engram_unassociated_launch_remedy(
    agent: Agent,
    session_workdir: &str,
    run_worktree: &str,
) -> String {
    engram_unassociated_launch_remedy_for_shell(
        engram_windows_powershell_remedy(agent),
        session_workdir,
        run_worktree,
    )
}

fn engram_direct_launcher_script(root: &str) -> Option<String> {
    if root.is_empty() || root.chars().any(char::is_control) {
        return None;
    }
    let script = if cfg!(windows) {
        format!(
            "{}\\scripts\\test-launcher.mjs",
            root.replace('/', "\\").trim_end_matches('\\')
        )
    } else {
        format!("{}/scripts/test-launcher.mjs", root.trim_end_matches('/'))
    };
    engram_is_absolute_launcher_script(&script).then_some(script)
}

pub(crate) fn engram_unassociated_launch_remedy_for_shell(
    windows_powershell_shell: bool,
    session_workdir: &str,
    run_worktree: &str,
) -> String {
    if windows_powershell_shell {
        let display_root = engram_source_root_display(run_worktree);
        let workdir_key = engram_exact_path_key(FsPath::new(session_workdir)).to_lowercase();
        let root_key = engram_exact_path_key(FsPath::new(&display_root)).to_lowercase();
        if !display_root.is_empty()
            && workdir_key != root_key
            && let Some(script) = engram_direct_launcher_script(&display_root)
        {
            return format!(
                "run `node \"{script}\" ...` directly without `Set-Location`, `pushd`, `&&`, an outer wrapper, or conflicting STARTED output"
            );
        }
    }
    "run `node scripts/test-launcher.mjs ...` directly in the named root without an outer wrapper or conflicting STARTED output".to_owned()
}

/// Builds a single-command direct launcher invocation runnable in Windows
/// PowerShell 5.1 (no `&&`, no `;`, no `Set-Location`) targeting `measured_in`.
/// Runs off the state lock and checks that `<measured_in>/scripts/test-launcher.mjs`
/// actually resolves to `measured_in`, so projects without the launcher fall back
/// to command-less worktree guidance. For bare non-launcher tests, only emits a
/// root-based focused launcher command when `bare_at_worktree_root` confirms the
/// test ran at the repository root (avoiding misleading root commands for
/// subdirectory tests such as `npm test` in `ui/`).
pub(crate) fn engram_windows_launcher_remedy(
    check: &EngramCheckCommand,
    measured_in: &FsPath,
    bare_at_worktree_root: bool,
) -> Option<String> {
    if check.dialect == EngramShellDialect::Bash {
        // Explicit Bash wrappers may carry Bash-escaped argument boundaries
        // (such as `foo\ bar`) that PowerShell would split; emit command-free
        // guidance instead of rewriting across incompatible shell dialects.
        return None;
    }
    let root = engram_source_root_display(&measured_in.to_string_lossy());
    let script = engram_direct_launcher_script(&root)?;
    let resolved_root = engram_resolve_absolute_launcher_script_root(&script)?;
    if engram_exact_path_key(&resolved_root) != engram_exact_path_key(measured_in) {
        return None;
    }
    if check.simple
        && check.program == "node"
        && check
            .argv
            .get(1)
            .is_some_and(|arg| arg.replace('\\', "/").ends_with("test-launcher.mjs"))
        && let Some(mode @ ("focused" | "full" | "live")) = check.argv.get(2).map(String::as_str)
    {
        if let Some(spans) = engram_shell_word_spans_as(&check.normalized, false)
            && let Some((mode_start, _)) = spans.get(2)
            && let Some(rest) = check.normalized.get(*mode_start..)
            && rest.len() <= ENGRAM_ONE_CALL_REMEDY_TEST_MAX_BYTES
        {
            return Some(format!("node \"{script}\" {rest}"));
        }
        return match mode {
            "focused" => Some(format!(
                "node \"{script}\" focused --input commit -- <{}>",
                check.kind.label()
            )),
            "full" => Some(format!("node \"{script}\" full --input commit")),
            // `live` requires `--engram-binary <path>`; when the original
            // arguments do not fit, fall back to command-free guidance rather
            // than emitting an unrunnable invocation without the required pin.
            _ => None,
        };
    }
    if !bare_at_worktree_root {
        return None;
    }
    let inner = if check.simple && check.normalized.len() <= ENGRAM_ONE_CALL_REMEDY_TEST_MAX_BYTES {
        check.normalized.as_str()
    } else {
        return Some(format!(
            "node \"{script}\" focused --input commit -- <{}>",
            check.kind.label()
        ));
    };
    Some(format!(
        "node \"{script}\" focused --input commit -- {inner}"
    ))
}

/// [`engram_uncredited_test_line_with_shell`] selecting the shell-appropriate
/// remedy for `agent`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn engram_uncredited_test_line_for_agent(
    check: &EngramCheckCommand,
    near_miss: Option<EngramNearMiss>,
    workdir: &str,
    places: Option<&[Option<String>]>,
    credit_root: Option<(&FsPath, &str)>,
    child: bool,
    reports_directory: bool,
    agent: Agent,
) -> Option<EngramUncreditedLine> {
    engram_uncredited_test_line_with_shell(
        check,
        near_miss,
        workdir,
        places,
        credit_root,
        child,
        reports_directory,
        engram_windows_powershell_remedy(agent),
    )
}

/// The host line for a recognised test of a mediated turn that gets no
/// check, told once before the agent's next prompt, finished or not, with a
/// remedy that counts: the test ran after another command on its line, or
/// after the form's `pushd` with something the form does not take
/// (`near_miss`, `engram_embedded_test`); it started in another worktree
/// than the one the turn is measured in; or TermAl cannot confirm it did not,
/// because a shell that reports no directory may be back in the session's
/// workdir (`places`, as its target was judged), or cannot be placed. `None`
/// when a one-call line's directory does not exist. If placement is valid,
/// the refused check's shell expression or arguments still need a reason.
/// `reports_directory` says whether the runtime reported where the command
/// runs, one of the facts its remedy follows from (`EngramRemedyFacts`). A
/// network path is never resolved here, on the runtime's event reader, since
/// that can block for a network timeout (`engram_network_path`). Resolves on
/// the file system, so never under the state lock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn engram_uncredited_test_line_with_shell(
    check: &EngramCheckCommand,
    near_miss: Option<EngramNearMiss>,
    workdir: &str,
    places: Option<&[Option<String>]>,
    credit_root: Option<(&FsPath, &str)>,
    child: bool,
    reports_directory: bool,
    windows_powershell_shell: bool,
) -> Option<EngramUncreditedLine> {
    if engram_network_path(workdir) {
        return None;
    }
    let measured_in = credit_root.map_or_else(
        || engram_worktree_root_path(FsPath::new(workdir)),
        |(root, _)| root.to_path_buf(),
    );
    let measured_key = engram_exact_path_key(&measured_in);
    let measured_text = measured_in.to_string_lossy();
    let named = credit_root.is_some();
    let bare_at_worktree_root = near_miss.is_none() && {
        let ran_dir = if let Some(directory) = check.directory.as_deref() {
            engram_resolve_shell_move(None, directory)
                .filter(|dir| !engram_network_path(dir))
                .map(PathBuf::from)
        } else {
            places
                .and_then(|places| places.last())
                .map(|place| match place {
                    Some(place) => FsPath::new(workdir).join(place),
                    None => PathBuf::from(workdir),
                })
                .filter(|dir| !engram_network_path(&dir.to_string_lossy()))
        };
        ran_dir.is_some_and(|dir| {
            engram_exact_path_key(&engram_worktree_root_path(&dir)) == engram_exact_path_key(&dir)
        })
    };
    let direct_remedy = windows_powershell_shell
        .then(|| engram_windows_launcher_remedy(check, &measured_in, bare_at_worktree_root))
        .flatten();
    // The form's own line but for its test, or for its DIR's spelling, is
    // told the form, with the test left to the agent where it is not alone:
    // TermAl cannot rebuild a bare test from a piped or wrapped one.
    let form_but_for_one_part = matches!(
        near_miss,
        Some(EngramNearMiss::AfterPushd | EngramNearMiss::GitBashDir { .. })
    );
    let template = if windows_powershell_shell {
        None
    } else {
        engram_one_call_template(check, &measured_in).or_else(|| {
            (form_but_for_one_part
                && engram_one_call_reads(&engram_source_root_display(&measured_text)))
            .then(|| format!("<{}>", check.kind.label()))
        })
    };
    let template = template.as_deref();
    let facts = EngramRemedyFacts {
        template,
        reports_directory,
        // Without a named root the worktree measured is the workdir's own.
        workdir_inside: !named
            || engram_exact_path_key(&engram_worktree_root_path(FsPath::new(workdir)))
                == measured_key,
    };
    let format_withheld = |ran_in: &FsPath| {
        if windows_powershell_shell {
            engram_source_root_withheld_line_direct(
                ran_in,
                &measured_text,
                named,
                child,
                direct_remedy.as_deref(),
            )
        } else {
            engram_source_root_withheld_line(ran_in, &measured_text, named, child, template)
        }
    };
    let format_unconfirmed = |reason: EngramUnconfirmedReason<'_>| {
        if windows_powershell_shell {
            engram_source_root_unconfirmed_line_direct(
                &measured_text,
                reason,
                facts,
                direct_remedy.as_deref(),
            )
        } else {
            engram_source_root_unconfirmed_line(&measured_text, reason, facts)
        }
    };
    if let Some(near_miss) = near_miss {
        let reason = match near_miss {
            EngramNearMiss::AfterCommand => EngramUnconfirmedReason::InsideLine,
            EngramNearMiss::AfterPushd => EngramUnconfirmedReason::OneCallTestNotAlone,
            EngramNearMiss::GitBashDir { test_alone } => {
                EngramUnconfirmedReason::OneCallGitBashDir { test_alone }
            }
        };
        return Some(EngramUncreditedLine::Placement(format_unconfirmed(reason)));
    }
    // A one-call line started in its own directory, if its `pushd` ran at
    // all: one whose directory does not resolve never ran its test.
    if let Some(directory) = check.directory.as_deref() {
        let directory = engram_resolve_shell_move(None, directory)?;
        if engram_network_path(&directory) {
            return None;
        }
        let ran_in = engram_worktree_root_path(FsPath::new(&directory));
        return Some(if engram_exact_path_key(&ran_in) != measured_key {
            EngramUncreditedLine::Placement(format_withheld(&ran_in))
        } else {
            EngramUncreditedLine::Arguments(engram_uncredited_arguments_line(check))
        });
    }
    if engram_has_absolute_launcher_script(check) {
        return Some(match engram_absolute_launcher_script_root(check) {
            Some(ran_in) if engram_exact_path_key(&ran_in) != measured_key => {
                EngramUncreditedLine::Placement(format_withheld(&ran_in))
            }
            Some(_) => EngramUncreditedLine::Arguments(engram_uncredited_arguments_line(check)),
            // Unresolvable absolute launcher (nested, linked, missing, or
            // ambiguous shell quoting): report as placement unconfirmed rather
            // than blaming stage arguments when the shell is already at root.
            None => EngramUncreditedLine::Placement(format_unconfirmed(
                EngramUnconfirmedReason::ShellUnknown,
            )),
        });
    }
    let Some(places) = places else {
        return Some(EngramUncreditedLine::Placement(format_unconfirmed(
            EngramUnconfirmedReason::ShellUnknown,
        )));
    };
    let started_in = places
        .iter()
        .map(|place| match place {
            Some(place) => FsPath::new(workdir).join(place),
            None => PathBuf::from(workdir),
        })
        .collect::<Vec<_>>();
    if started_in
        .iter()
        .any(|place| engram_network_path(&place.to_string_lossy()))
    {
        return None;
    }
    let roots = started_in
        .iter()
        .map(|place| engram_worktree_root_path(place))
        .collect::<Vec<_>>();
    // The presumed place of the shell is the last: when it lies outside, the
    // test started elsewhere; when only an earlier one does (the workdir),
    // TermAl cannot confirm where it ran.
    let last = roots.last()?;
    if engram_exact_path_key(last) != measured_key {
        return Some(EngramUncreditedLine::Placement(format_withheld(last)));
    }
    roots
        .iter()
        .zip(&started_in)
        .find(|(root, _)| engram_exact_path_key(root) != measured_key)
        .map(|(_, place)| {
            EngramUncreditedLine::Placement(format_unconfirmed(
                EngramUnconfirmedReason::ShellMayReturn(place),
            ))
        })
        .or_else(|| {
            Some(EngramUncreditedLine::Arguments(
                engram_uncredited_arguments_line(check),
            ))
        })
}

/// A recognized check placed inside its root was refused by argument guards.
/// Feedback explains that refusal; it never changes what the guards admit.
fn engram_uncredited_arguments_line(check: &EngramCheckCommand) -> String {
    let (reason, remedy) = if !check.literal_pipe
        && engram_has_unquoted_expression(engram_check_line(&check.normalized, check.simple))
    {
        (
            "unquoted shell expression or escape",
            "Quote literal patterns and arguments, then run the check again in the worktree where this turn is measured.",
        )
    } else {
        (
            "an argument names a path outside the measured worktree or contains unsupported expansion syntax ($, %, ! or a leading ~), even if quoted",
            "Avoid those expansion characters and use paths inside the worktree where this turn is measured.",
        )
    };
    let command = engram_truncate_utf8(&check.normalized, ENGRAM_CHECK_REF_MAX_BYTES);
    let record = match check.kind {
        EngramVerificationKind::Test => "Test",
        EngramVerificationKind::Build => "Build",
    };
    format!(
        "[TermAl] A recognised {} command {command:?} was refused: {reason}; no {record} record will follow. {remedy}",
        check.kind.label(),
    )
}
