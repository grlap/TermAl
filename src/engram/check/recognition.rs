// Recognition of a test command a runtime reported, and what its end may
// claim (Engram w-108a13d58018 criterion 2, tm-winf step 2). Owns the shell
// wrapper and word reading of a command line, which commands count as a test
// and their check fingerprint, the exit a runtime's end reports and the
// outcome it may honestly claim, the result lines kept from a test's output,
// and the summary and references a verification record carries. Does not own
// where a check ran (`paths.rs`), the check lifecycle, overlap
// marking and turn report (`engram/turn_checks/lifecycle.rs`), or the toolchain label
// (`toolchain.rs`). Split out of `engram/turn_checks/lifecycle.rs`.

use crate::acp::acp_kimi_tool_output_text;
use crate::claude::EngramObservationProvenance;
use crate::engram::check::build::engram_is_build_command;
use crate::engram::check::focused_node::{engram_focused_node_words, engram_is_direct_vitest_run};
#[cfg(test)]
use crate::engram::check::one_call::engram_check_exit_is_the_tests;
use crate::engram::check::one_call::engram_one_call_prefix;
use crate::engram::check::paths::engram_network_path;
use crate::engram::host_adapter::{EngramExecutionOutcome, sha256_hex};
#[cfg(test)]
use crate::engram::turn_checks::ENGRAM_CHECK_SUMMARY_MAX_BYTES;
use crate::engram::turn_checks::{ENGRAM_CHECK_REF_MAX_BYTES, EngramVerificationKind};
use crate::mailbox_test_request::mailbox_test_message_selector_valid;
use crate::session::AcpAgent;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A command TermAl recognises as a test run.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct EngramCheckCommand {
    /// One command has one verification kind; output cannot relabel it.
    pub(crate) kind: EngramVerificationKind,
    /// The command line with one shell wrapper removed and whitespace runs
    /// collapsed, except qualified pipe text keeps its Bash escapes intact;
    /// its SHA-256 is the check fingerprint.
    pub(crate) normalized: String,
    /// Whether the exit status is the check's own: one simple command with
    /// no unquoted pipe, list, redirection or substitution that could mask it.
    pub(crate) simple: bool,
    /// The program, lower-cased and without an extension, which names the
    /// toolchain.
    pub(crate) program: String,
    /// The argument vector recognition used. Verification consumers must use
    /// this same reading instead of choosing another shell's decoder.
    pub(crate) argv: Vec<String>,
    /// A literal pipe qualified by known runtime Bash on an unwrapped line.
    /// Retained for end/description association; a wrapper never grants it.
    pub(crate) literal_pipe: bool,
    /// The wrapper dialect, or known runtime Bash for a qualified pipe.
    pub(crate) dialect: EngramShellDialect,
    /// The absolute directory a one-call line changes to before its test
    /// (`pushd "DIR" && TEST`, `engram_one_call_prefix`): the test runs
    /// there, wherever the shell was, so no presumption about a shell that
    /// keeps a `cd` between calls is needed. `normalized` holds only the
    /// test, so the check fingerprint is the one an author binds for it.
    pub(crate) directory: Option<String>,
}

/// The shell a recognised line runs under, as its wrapper names it: bash
/// takes a backslash as an escape, PowerShell and cmd keep it (a Windows
/// path). A line with no wrapper may run under either.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) enum EngramShellDialect {
    Bash,
    PowerShell,
    Cmd,
    Unknown,
}

/// Recognises a test run the way an author can predict: one shell wrapper
/// (`bash -lc 'X'`, `pwsh -Command X`, `cmd /c X`) is removed, and the
/// program with its first words must name a test runner. A line may instead
/// be the one-call form `pushd "DIR" && TEST` (`engram_one_call_prefix`),
/// whose test is what follows the `&&`. Any other test inside a longer line
/// (`cd x && cargo test`) is not recognised; a recognised one with a pipe or
/// a list is recorded, but only as unknown.
pub(crate) fn engram_check_command(command: &str) -> Option<EngramCheckCommand> {
    engram_check_command_in(command, EngramShellDialect::Unknown)
}

/// The reader's runtime dialect, independent of any wrapper in the text.
/// Only Claude's Bash-tool ingress currently supplies known Bash.
pub(crate) fn engram_check_command_in(
    command: &str,
    runtime: EngramShellDialect,
) -> Option<EngramCheckCommand> {
    engram_check_command_with(command, |line| engram_plain_check_command_in(line, runtime))
}

/// Observe the original launcher invocation while its registered worker owns the verdict.
pub(crate) fn engram_observed_focused_launch(
    command: &str,
    provenance: &EngramObservationProvenance,
) -> Option<EngramCheckCommand> {
    let runtime = match provenance {
        EngramObservationProvenance::Claude(_) => EngramShellDialect::Bash,
        _ => EngramShellDialect::Unknown,
    };
    engram_check_command_with(command, |line| {
        engram_parse_focused_launch(line, runtime, |launch| launch.observes_launch_only())
    })
}

/// Plain and committed detached workers can both write under an open check.
/// Only the observation path above applies verification eligibility.
pub(crate) fn engram_detached_focused_writer(command: &str) -> Option<EngramCheckCommand> {
    engram_parse_focused_launch(command.trim(), EngramShellDialect::Unknown, |launch| {
        launch.detached
    })
}

/// Writer-only fallback. Node can run a noncanonical script path (including
/// dot segments) even when we cannot establish a root for verification.
pub(crate) fn engram_possible_absolute_launchers(command: &str) -> Vec<String> {
    if !command.contains("focused") {
        return Vec::new();
    }
    let (line, dialect) = engram_unwrap_shell_command(command);
    let plausible = |line: &str| {
        let line = engram_one_call_prefix(line.trim()).map_or(line, |(_, test)| test);
        let words = engram_shell_word_spans_as(line, dialect == EngramShellDialect::Bash)?;
        let start = engram_focused_launch_env_prefix_len(line, dialect, &words)?;
        let [(_, program), (_, script), (_, mode), ..] = &words[start..] else {
            return None;
        };
        (mode == "focused"
            && engram_program_name(program) == "node"
            && std::path::Path::new(script).has_root()
            && script
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("test-launcher.mjs")))
        .then(|| script.clone())
    };
    // PowerShell can strip typographic delimiters before Node sees argv.
    // Keep both readings for writer uncertainty only. Neither proves credit.
    let mut scripts = Vec::new();
    scripts.extend(plausible(&line));
    if matches!(
        dialect,
        EngramShellDialect::PowerShell | EngramShellDialect::Unknown
    ) && engram_has_typographic_quote(&line)
    {
        scripts.extend(plausible(
            &line
                .replace(['‘', '’', '‚', '‛'], "'")
                .replace(['“', '”', '„', '‟'], "\""),
        ));
    }
    scripts
}

fn engram_check_command_with(
    command: &str,
    parse_plain: impl FnOnce(&str) -> Option<EngramCheckCommand>,
) -> Option<EngramCheckCommand> {
    let command = command.trim();
    if let Some((directory, test)) = engram_one_call_prefix(command) {
        // The test after the change is one simple command of its own: a
        // wrapper would start another shell, and a pipe or a list could mask
        // its exit status or run something elsewhere. It is read as a plain
        // line, never as another one-call line, so nesting cannot recurse.
        let unwrapped = engram_unwrap_shell_command(test).1 == EngramShellDialect::Unknown;
        return parse_plain(test)
            .filter(|check| check.simple && unwrapped)
            .map(|check| EngramCheckCommand {
                directory: Some(directory),
                ..check
            });
    }
    parse_plain(command)
}

/// Re-read a later description/end using the qualification fixed at start.
/// Equality also compares argv, so normalization cannot hide a changed token.
pub(crate) fn engram_check_command_like(
    command: &str,
    started: &EngramCheckCommand,
) -> Option<EngramCheckCommand> {
    engram_check_command_in(
        command,
        if started.literal_pipe {
            EngramShellDialect::Bash
        } else {
            EngramShellDialect::Unknown
        },
    )
}

/// `engram_check_command` for a line read as it stands, without the
/// one-call form: the test it runs, with one shell wrapper removed.
pub(crate) fn engram_plain_check_command(command: &str) -> Option<EngramCheckCommand> {
    engram_plain_check_command_in(command, EngramShellDialect::Unknown)
}

pub(crate) fn engram_plain_check_command_in(
    command: &str,
    runtime: EngramShellDialect,
) -> Option<EngramCheckCommand> {
    let command = command.trim();
    let (line, dialect) = engram_unwrap_shell_command(command);
    // A script of several lines is several commands; read as one, the
    // lines after the first would pass for the test's arguments.
    if engram_has_unquoted_line_break(&line) {
        return None;
    }
    // Wrapper text can be transformed by an outer shell or by cmd's /c
    // quote removal. It never proves containment. Unknown runtime text also
    // cannot choose between incompatible shell quoting rules.
    let has_pipe = line.contains('|');
    let pipe_words = (has_pipe && dialect == EngramShellDialect::Unknown
        && runtime == EngramShellDialect::Bash
        // Variables, ANSI-C and locale quotes are outside this bounded
        // grammar; path admission already refuses these expansion values.
        && !line.contains('$'))
    .then(|| engram_scan_shell_words(&line, EngramShellDialect::Bash))
    .flatten()
    .filter(|scan| !scan.unquoted_pipe && !scan.ambiguous_quote_escape && !scan.unquoted_expression)
    .map(|scan| {
        scan.words
            .into_iter()
            .map(|(_, word)| word)
            .collect::<Vec<_>>()
    })
    .filter(|words| engram_pipe_argv_keeps_native_boundary(words));
    // A bare absolute launcher invocation (`node "<root>/scripts/test-launcher.mjs" ...`)
    // may quote a valid worktree path containing shell operator characters such as `&`
    // (e.g. `C:\repo\R&D`). Qualify it with the quote-aware shell scanner across the
    // applicable dialect(s) so quoted path characters stay literal while any unquoted
    // operator, pipe, expression, or expansion still fails closed.
    let quoted_absolute_launcher_words = (!has_pipe
        && !line.contains(['`', '\n', '\r', '$'])
        && !(matches!(
            dialect,
            EngramShellDialect::Cmd | EngramShellDialect::Unknown
        ) && line.contains(['%', '!']))
        && line.contains(['&', ';', '<', '>']))
    .then(|| {
        let scan = engram_scan_shell_words(&line, dialect)?;
        if scan.unquoted_pipe
            || scan.unquoted_command_operator
            || scan.ambiguous_quote_escape
            || scan.unquoted_expression
        {
            return None;
        }
        if dialect == EngramShellDialect::Unknown {
            let bash_scan = engram_scan_shell_words(&line, EngramShellDialect::Bash)?;
            if bash_scan.unquoted_pipe
                || bash_scan.unquoted_command_operator
                || bash_scan.ambiguous_quote_escape
                || bash_scan.unquoted_expression
            {
                return None;
            }
        }
        let words: Vec<String> = scan.words.into_iter().map(|(_, word)| word).collect();
        (engram_program_name(words.first()?) == "node"
            && words
                .get(1)
                .is_some_and(|script| engram_is_absolute_launcher_script(script))
            && matches!(
                words.get(2).map(String::as_str),
                Some("focused" | "full" | "live")
            ))
        .then_some(words)
    })
    .flatten();
    let simple = quoted_absolute_launcher_words.is_some()
        || ((!has_pipe || pipe_words.is_some())
            && !(line.contains(['&', ';', '<', '>', '`', '\n', '\r']) || line.contains("$(")));
    let literal_pipe = has_pipe && simple;
    // Keep qualified text intact: the legacy whitespace normalizer has no
    // Bash escape model, while argv above was read from the original bytes.
    let normalized = if literal_pipe || quoted_absolute_launcher_words.is_some() {
        line.trim().to_owned()
    } else {
        engram_collapse_whitespace(&line)
    };
    // The first command of the line decides what runs as the test; what
    // follows it can only mask its exit status, which `simple` records.
    let words = if literal_pipe {
        pipe_words?
    } else if let Some(words) = quoted_absolute_launcher_words {
        words
    } else {
        // An explicit Bash wrapper may still be observed as a compound Test;
        // decoding its tokens supplies no eligible exit or pipe exemption.
        let prefix = engram_check_line(&normalized, simple);
        if has_pipe && dialect == EngramShellDialect::Bash {
            // Prefix truncation may leave a dangling Bash escape. Keep the
            // legacy observation in that case; `simple` is already false,
            // so neither reading can lend the command an eligible exit.
            engram_shell_words_as(prefix, true).or_else(|| engram_shell_words(prefix))?
        } else {
            engram_shell_words(prefix)?
        }
    };
    let program = engram_program_name(&words[0]);
    let kind = if engram_is_test_command(&program, &words[1..]) {
        EngramVerificationKind::Test
    } else if simple && engram_is_build_command(&program, &words[1..]) {
        EngramVerificationKind::Build
    } else {
        return None;
    };
    Some(EngramCheckCommand {
        kind,
        normalized,
        simple,
        program,
        argv: words,
        literal_pipe,
        dialect: if literal_pipe {
            EngramShellDialect::Bash
        } else {
            dialect
        },
        directory: None,
    })
}

/// Bounded safe leading POSIX environment assignments admitted ahead of a
/// detached committed-input focused launcher invocation. Only unquoted
/// isolated build/temp directory overrides (`CARGO_TARGET_DIR`, `TMPDIR`,
/// `TMP`, `TEMP`) in a Bash/POSIX shell dialect are skipped; execution, PATH,
/// loader, host, or tracker variables, duplicates, quoted names, empty values,
/// and network paths fail closed (`None`).
pub(crate) fn engram_focused_launch_env_prefix_len(
    line: &str,
    dialect: EngramShellDialect,
    words: &[(usize, String)],
) -> Option<usize> {
    if dialect != EngramShellDialect::Bash {
        return Some(0);
    }
    let mut seen: Vec<&str> = Vec::new();
    let mut prefix_len = 0;
    for (start, word) in words {
        let Some((name, value)) = word.split_once('=') else {
            break;
        };
        let allowed = matches!(name, "CARGO_TARGET_DIR" | "TMPDIR" | "TMP" | "TEMP");
        let unquoted_name = line.get(*start..).is_some_and(|rest| {
            rest.starts_with(name) && rest.as_bytes().get(name.len()) == Some(&b'=')
        });
        if !allowed
            || !unquoted_name
            || value.is_empty()
            || engram_network_path(value)
            || seen.contains(&name)
        {
            return None;
        }
        seen.push(name);
        prefix_len += 1;
    }
    (prefix_len < words.len()).then_some(prefix_len)
}

/// Shared shell dialect precedence for focused launch recognition and feedback.
pub(crate) fn engram_focused_launch_dialect(
    wrapper: EngramShellDialect,
    runtime: EngramShellDialect,
) -> EngramShellDialect {
    match (wrapper, runtime) {
        (EngramShellDialect::Unknown, EngramShellDialect::Unknown) if cfg!(unix) => {
            EngramShellDialect::Bash
        }
        (EngramShellDialect::Unknown, runtime) => runtime,
        (wrapper, _) => wrapper,
    }
}

fn engram_parse_focused_launch(
    command: &str,
    runtime: EngramShellDialect,
    accept: impl FnOnce(&FocusedLauncher<'_>) -> bool,
) -> Option<EngramCheckCommand> {
    let (line, wrapper) = engram_unwrap_shell_command(command);
    let dialect = engram_focused_launch_dialect(wrapper, runtime);
    let scan = engram_literal_shell_scan(&line, dialect)?;
    let argv_start = engram_focused_launch_env_prefix_len(&line, dialect, &scan.words)?;
    let argv: Vec<_> = scan
        .words
        .into_iter()
        .skip(argv_start)
        .map(|(_, word)| word)
        .collect();
    let program = engram_program_name(argv.first()?);
    let launch = engram_focused_launcher(&program, &argv[1..])?.ok()?;
    accept(&launch).then(|| EngramCheckCommand {
        kind: EngramVerificationKind::Test,
        normalized: line.trim().to_owned(),
        simple: true,
        program,
        argv,
        literal_pipe: false,
        dialect,
        directory: None,
    })
}

/// Decode the private stop command without expanding any argument.
pub(crate) fn engram_private_stop_command_words(command: &str) -> Option<Vec<String>> {
    let scan = if command.contains('$') {
        if command.contains(['`', '\n', '\r']) {
            return None;
        }
        let command = command.trim_matches([' ', '\t']);
        if command.starts_with('"') {
            let script = engram_codex_powershell_argv(command)?;
            engram_private_stop_literal_path(&script, EngramShellDialect::PowerShell)?
        } else {
            let (line, dialect) = engram_unwrap_shell_command(command);
            if dialect != EngramShellDialect::Cmd {
                return None;
            }
            let line = line.trim_end_matches([' ', '\t']);
            engram_private_stop_cmd_wrapper(command.strip_suffix(line)?)?;
            engram_private_stop_literal_path(line, dialect)?
        }
    } else {
        let (line, dialect) = engram_unwrap_shell_command(command);
        engram_literal_shell_scan(&line, dialect)?
    };
    Some(scan.words.into_iter().map(|(_, word)| word).collect())
}

fn engram_private_stop_cmd_wrapper(wrapper: &str) -> Option<()> {
    let invocation = engram_literal_shell_scan(wrapper, EngramShellDialect::Unknown)?;
    let words = &invocation.words;
    let [(_, program), options @ .., (_, flag)] = words.as_slice() else {
        return None;
    };
    if !wrapper.starts_with(program)
        || !words
            .iter()
            .enumerate()
            .all(|(index, (_, word))| engram_raw_shell_word(wrapper, words, index) == word)
    {
        return None;
    }
    let executable = program.rsplit(['/', '\\']).next()?;
    ((executable.eq_ignore_ascii_case("cmd") || executable.eq_ignore_ascii_case("cmd.exe"))
        && flag.eq_ignore_ascii_case("/c")
        && options
            .iter()
            .all(|(_, option)| option.eq_ignore_ascii_case("/d")))
    .then_some(())
}

fn engram_private_powershell_flags(options: &[(usize, String)], flag: &str) -> bool {
    (flag.eq_ignore_ascii_case("-command") || flag.eq_ignore_ascii_case("-c"))
        && options.iter().all(|(_, option)| {
            matches!(
                option.to_ascii_lowercase().as_str(),
                "-noprofile" | "-nologo" | "-noninteractive"
            )
        })
}

/// Codex displays native PowerShell argv as shell-quoted words. Recognize
/// the drive-absolute executable and the single serialized script argument.
fn engram_codex_powershell_argv(command: &str) -> Option<String> {
    let scan = engram_direct_shell_scan(command, EngramShellDialect::Bash)?;
    let words = &scan.words;
    let [(_, program), options @ .., (_, flag), (_, script)] = words.as_slice() else {
        return None;
    };
    let absolute =
        matches!(program.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic());
    let executable = program.rsplit('\\').next()?.to_ascii_lowercase();
    if !absolute
        || !matches!(executable.as_str(), "pwsh.exe" | "powershell.exe")
        || program.contains('$')
        || !engram_private_powershell_flags(options, flag)
        || !words[1..words.len() - 1]
            .iter()
            .enumerate()
            .all(|(index, (_, word))| engram_raw_shell_word(command, words, index + 1) == word)
    {
        return None;
    }
    engram_codex_display_literal(engram_raw_shell_word(command, words, 0))?;
    engram_codex_display_literal(engram_raw_shell_word(command, words, words.len() - 1))?;
    Some(script.clone())
}

// Validate the display quoting before trusting the decoded word. Codex uses
// doubled backslashes in double quotes and single-quoted spans for dollars.
fn engram_codex_display_literal(raw: &str) -> Option<()> {
    let mut rest = raw.strip_prefix('"')?;
    loop {
        let (quoted, tail) = rest.split_once('"')?;
        if quoted.contains('$') || quoted.split("\\\\").any(|part| part.contains('\\')) {
            return None;
        }
        if tail.is_empty() {
            return Some(());
        }
        let (literal, next) = tail.strip_prefix('\'')?.split_once("'\"")?;
        if !literal.contains('$') || literal.contains(['\'', '"', '\\']) {
            return None;
        }
        rest = next;
    }
}

fn engram_private_stop_literal_path(
    line: &str,
    dialect: EngramShellDialect,
) -> Option<EngramShellWordScan> {
    let line = line.trim_end_matches([' ', '\t']);
    let quote = match dialect {
        EngramShellDialect::PowerShell => '\'',
        EngramShellDialect::Cmd if !line.contains(['%', '!']) => '"',
        _ => return None,
    };
    let scan = engram_direct_shell_scan(line, dialect)?;
    // Cmd can reinterpret a leading quote in /c, and PowerShell can parse a
    // quoted executable as a string. Require the raw direct invocation token.
    let words = &scan.words;
    let [
        (0, _),
        (_, launcher),
        (_, mode),
        (_, flag),
        (path_start, path),
    ] = words.as_slice()
    else {
        return None;
    };
    let executable = engram_raw_shell_word(line, words, 0);
    let raw_launcher = engram_raw_shell_word(line, words, 1);
    let launcher_matches = (!raw_launcher.contains(['\'', '"']) && raw_launcher == launcher)
        || engram_fully_quoted_word(raw_launcher, '"') == Some(launcher.as_str())
        || (dialect == EngramShellDialect::PowerShell
            && engram_fully_quoted_word(raw_launcher, '\'') == Some(launcher.as_str()));
    if (!executable.eq_ignore_ascii_case("node") && !executable.eq_ignore_ascii_case("node.exe"))
        || !launcher_matches
        || engram_raw_shell_word(line, words, 2) != mode
        || engram_raw_shell_word(line, words, 3) != flag
        || line[..*path_start].contains('$')
        || engram_fully_quoted_word(&line[*path_start..], quote) != Some(path.as_str())
        || !path.contains('$')
    {
        return None;
    }
    if dialect == EngramShellDialect::PowerShell && path.chars().any(char::is_control) {
        return None;
    }
    Some(scan)
}

fn engram_fully_quoted_word(raw: &str, quote: char) -> Option<&str> {
    let literal = raw.strip_prefix(quote)?.strip_suffix(quote)?;
    (!literal.contains(quote)).then_some(literal)
}

fn engram_raw_shell_word<'a>(line: &'a str, words: &[(usize, String)], index: usize) -> &'a str {
    let end = words.get(index + 1).map_or(line.len(), |(start, _)| *start);
    line[words[index].0..end].trim_end_matches([' ', '\t'])
}

fn engram_literal_shell_scan(
    line: &str,
    dialect: EngramShellDialect,
) -> Option<EngramShellWordScan> {
    // Dollar and backtick expansions can also occur inside double quotes.
    if line.contains(['$', '`', '\n', '\r'])
        || (matches!(
            dialect,
            EngramShellDialect::Cmd | EngramShellDialect::Unknown
        ) && line.contains(['%', '!']))
    {
        return None;
    }
    engram_direct_shell_scan(line, dialect)
}

fn engram_direct_shell_scan(
    line: &str,
    dialect: EngramShellDialect,
) -> Option<EngramShellWordScan> {
    let scan = engram_scan_shell_words(line, dialect)?;
    if scan.unquoted_pipe
        || scan.unquoted_command_operator
        || scan.unquoted_expression
        || scan.ambiguous_quote_escape
    {
        return None;
    }
    Some(scan)
}

pub(crate) fn engram_is_launch_only_focused_command(program: &str, args: &[String]) -> bool {
    engram_focused_launcher(program, args)
        .and_then(Result::ok)
        .is_some_and(|launch| launch.observes_launch_only())
}

// Bash quotes protect only the first argv boundary. Batch programs and
// package-manager script shells can reinterpret those literal arguments.
// Resolve no PATH or user script configuration from a lexical observation.
fn engram_pipe_argv_keeps_native_boundary(words: &[String]) -> bool {
    let Some(executable) = words.first() else {
        return false;
    };
    let filename = executable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable)
        .to_ascii_lowercase();
    if filename.ends_with(".cmd") || filename.ends_with(".bat") {
        return false;
    }
    match engram_program_name(executable).as_str() {
        "npm" | "pnpm" | "yarn" | "npx" => false,
        "node"
            if words
                .get(1)
                .is_some_and(|script| script.replace('\\', "/").ends_with("test-launcher.mjs"))
                && words.get(2).is_some_and(|mode| mode == "focused") =>
        {
            engram_focused_launcher_words("node", &words[1..])
                .and_then(Result::ok)
                .is_some_and(engram_pipe_argv_keeps_native_boundary)
        }
        _ => true,
    }
}

/// Whether `line` breaks onto another line outside quotes.
pub(crate) fn engram_has_unquoted_line_break(line: &str) -> bool {
    let mut quote = None;
    line.chars().any(|character| {
        match (quote, character) {
            (None, '\'' | '"') => quote = Some(character),
            (Some(open), close) if open == close => quote = None,
            (None, '\n' | '\r') => return true,
            _ => {}
        }
        false
    })
}

/// The part of `line` before its first unquoted pipe, list or redirection
/// operator: the command a shell would start first.
pub(crate) fn engram_first_command(line: &str) -> &str {
    let mut quote = None;
    for (index, character) in line.char_indices() {
        match (quote, character) {
            (None, '\'' | '"') => quote = Some(character),
            (Some(open), close) if open == close => quote = None,
            (None, ';' | '|' | '&' | '<' | '>' | '`') => return &line[..index],
            _ => {}
        }
    }
    line
}

/// A proven simple line is already one command. Do not let the older prefix
/// reader reinterpret an escaped quote and cut a literal pipe out of it.
/// Recognition, placement, toolchain and stage checks share this same view;
/// a compound line keeps the existing first-command observation only.
pub(crate) fn engram_check_line(line: &str, simple: bool) -> &str {
    if simple {
        line
    } else {
        engram_first_command(line)
    }
}

/// `line` with its ends trimmed and each run of whitespace outside quotes
/// collapsed to one space. Quoted text is kept as written: the shell reads
/// it as one word (`engram_shell_words`), spaces and all.
pub(crate) fn engram_collapse_whitespace(line: &str) -> String {
    let mut collapsed = String::with_capacity(line.len());
    let mut quote = None;
    let mut space = false;
    let mut chars = line.trim().chars();
    while let Some(character) = chars.next() {
        match quote {
            Some(open) => {
                collapsed.push(character);
                if open == '"' && character == '\\' {
                    // `\"` and `\\` stay inside the quotes; any other
                    // character after a backslash changes nothing.
                    collapsed.extend(chars.next());
                } else if character == open {
                    quote = None;
                }
            }
            None if character.is_whitespace() => space = true,
            None => {
                if std::mem::take(&mut space) {
                    collapsed.push(' ');
                }
                if matches!(character, '\'' | '"') {
                    quote = Some(character);
                }
                collapsed.push(character);
            }
        }
    }
    collapsed
}

/// The check fingerprint an author pins with `--bind N=test:FINGERPRINT`:
/// the lowercase hex SHA-256 of the normalised command line's UTF-8 bytes.
pub(crate) fn engram_check_fingerprint(check: &EngramCheckCommand) -> String {
    engram_normalized_check_fingerprint(&check.normalized)
}

/// The same command identity for an explicit registered check whose kind is
/// outside ordinary command recognition (for example, the full gate's lint).
pub(crate) fn engram_normalized_check_fingerprint(normalized: &str) -> String {
    sha256_hex(normalized.as_bytes())
}

/// Splits a command line into words the way a shell would for the cases
/// recognition needs: single quotes are literal, and a backslash is kept
/// (Windows paths, a UNC `\\server\share` quoted or not) except where a run
/// of them meets a double quote inside double quotes, where, as a Windows
/// program splits its command line, `2n` of them before a closing quote are
/// `n`, and `2n + 1` are `n` and a literal quote. `None` for an unbalanced
/// quote or an empty line.
pub(crate) fn engram_shell_words(line: &str) -> Option<Vec<String>> {
    engram_shell_words_as(line, false)
}

/// `engram_shell_words`, or with `bash` the words bash passes on: outside
/// quotes a backslash escapes the character after it (`lin\ked` is
/// `linked`), and inside double quotes it escapes `$`, `` ` ``, `"` and `\`.
pub(crate) fn engram_shell_words_as(line: &str, bash: bool) -> Option<Vec<String>> {
    Some(
        engram_shell_word_spans_as(line, bash)?
            .into_iter()
            .map(|(_, word)| word)
            .collect(),
    )
}

/// `engram_shell_words`, each with the byte offset in `line` it starts at.
fn engram_shell_word_spans(line: &str) -> Option<Vec<(usize, String)>> {
    engram_shell_word_spans_as(line, false)
}

/// `engram_shell_words_as`, each word with the byte offset it starts at.
pub(crate) fn engram_shell_word_spans_as(line: &str, bash: bool) -> Option<Vec<(usize, String)>> {
    let dialect = if bash {
        EngramShellDialect::Bash
    } else {
        EngramShellDialect::Unknown
    };
    engram_scan_shell_words(line, dialect).map(|scan| scan.words)
}

/// Word decoding stays the existing Windows/Bash grammar. The additional
/// observations let recognition distinguish quoted pipes without another
/// quote parser. They never change the words returned to existing callers.
struct EngramShellWordScan {
    words: Vec<(usize, String)>,
    unquoted_pipe: bool,
    unquoted_command_operator: bool,
    ambiguous_quote_escape: bool,
    /// Syntax that can expand or evaluate before the runner sees argv.
    /// Observational only for legacy decoder APIs; qualification refuses it.
    unquoted_expression: bool,
}

pub(super) fn engram_has_typographic_quote(line: &str) -> bool {
    line.chars().any(|ch| matches!(ch, '\u{2018}'..='\u{201f}'))
}

fn engram_scan_shell_words(line: &str, dialect: EngramShellDialect) -> Option<EngramShellWordScan> {
    let bash = dialect == EngramShellDialect::Bash;
    let mut words = Vec::new();
    let mut unquoted_pipe = false;
    let mut unquoted_command_operator = false;
    let mut unquoted_expression = false;
    // PowerShell also recognizes typographic quotes, which this decoder does
    // not model. Without explicit Bash context they cannot prove containment.
    let mut ambiguous_quote_escape =
        dialect != EngramShellDialect::Bash && engram_has_typographic_quote(line);
    let mut current = String::new();
    let mut start = None;
    let mut chars = line.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        match character {
            '\'' => {
                // cmd treats apostrophes as ordinary characters, including
                // double quotes inside them. Unknown must also be safe under
                // cmd; only known Bash/PowerShell can use this quote proof.
                ambiguous_quote_escape |= matches!(
                    dialect,
                    EngramShellDialect::Cmd | EngramShellDialect::Unknown
                );
                start.get_or_insert(index);
                loop {
                    match chars.next()?.1 {
                        '\'' => break,
                        other => {
                            // cmd's operator grammar does not quote with '.
                            unquoted_pipe |= other == '|' && dialect == EngramShellDialect::Cmd;
                            current.push(other);
                        }
                    }
                }
            }
            '"' => {
                start.get_or_insert(index);
                loop {
                    match chars.next()?.1 {
                        '"' => break,
                        '\\' if bash => match chars.peek() {
                            Some((_, '"' | '\\' | '$' | '`')) => {
                                current.push(chars.next().expect("peeked character").1);
                            }
                            _ => current.push('\\'),
                        },
                        '\\' => {
                            // A run of backslashes is literal unless it meets
                            // a quote (a Windows program's own splitting).
                            let mut run = 1;
                            while matches!(chars.peek(), Some((_, '\\'))) {
                                chars.next();
                                run += 1;
                            }
                            if matches!(chars.peek(), Some((_, '"'))) {
                                current.extend(std::iter::repeat_n('\\', run / 2));
                                if run % 2 == 1 {
                                    // A native Windows argument reader treats
                                    // this quote as escaped; PowerShell/cmd do
                                    // not. With no Bash dialect, refuse to
                                    // infer a pipe's protection from it.
                                    ambiguous_quote_escape = true;
                                    current.push(chars.next().expect("peeked quote").1);
                                }
                            } else {
                                current.extend(std::iter::repeat_n('\\', run));
                            }
                        }
                        other => current.push(other),
                    }
                }
            }
            '\\' if bash => {
                start.get_or_insert(index);
                if let Some((_, escaped)) = chars.next() {
                    // Escaped but unquoted pipes stay conservatively refused.
                    unquoted_pipe |= escaped == '|';
                    current.push(escaped);
                } else {
                    ambiguous_quote_escape = true;
                }
            }
            whitespace if whitespace.is_whitespace() => {
                if let Some(start) = start.take() {
                    words.push((start, std::mem::take(&mut current)));
                }
            }
            other => {
                let word_start = start.is_none();
                start.get_or_insert(index);
                unquoted_pipe |= other == '|';
                unquoted_command_operator |=
                    matches!(other, '&' | ';' | '<' | '>') || (word_start && other == '#');
                unquoted_expression |= matches!(
                    other,
                    '(' | ')' | '{' | '}' | '`' | '^' | '*' | '?' | '[' | ']'
                ) || (word_start && matches!(other, '@' | '~'));
                if other == '\\'
                    && dialect == EngramShellDialect::Unknown
                    && matches!(chars.peek(), Some((_, '\'' | '"')))
                {
                    // An unwrapped line may be Bash or a Windows shell.
                    ambiguous_quote_escape = true;
                }
                current.push(other);
            }
        }
    }
    if let Some(start) = start {
        words.push((start, current));
    }
    (!words.is_empty()).then_some(EngramShellWordScan {
        words,
        unquoted_pipe,
        unquoted_command_operator,
        ambiguous_quote_escape,
        unquoted_expression,
    })
}

/// A program's name as recognition compares it: the last path component,
/// lower-cased, without a Windows executable extension.
pub(crate) fn engram_program_name(word: &str) -> String {
    let name = word
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_ascii_lowercase();
    [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension).map(str::to_owned))
        .unwrap_or(name)
}

/// The script a shell wrapper runs, with the shell that runs it, or the line
/// itself when it is not one of the wrappers runtimes use. A script given as
/// one word (quoted whole) is that word; `pwsh -Command` and `cmd /c` also
/// take the rest of the line as written, its quoting kept, so each argument
/// stays the one the runner saw.
pub(crate) fn engram_unwrap_shell_command(command: &str) -> (String, EngramShellDialect) {
    let unwrapped = || (command.to_owned(), EngramShellDialect::Unknown);
    let Some(words) = engram_shell_word_spans(command) else {
        return unwrapped();
    };
    let rest_after = |flag: usize| match &words[flag + 1..] {
        [] => None,
        [(_, script)] => Some(script.clone()),
        [(start, _), ..] => Some(command[*start..].to_owned()),
    };
    let script = match engram_program_name(&words[0].1).as_str() {
        "bash" | "sh" | "zsh" => words
            .iter()
            .position(|(_, word)| {
                word.len() > 1
                    && word.starts_with('-')
                    && !word.starts_with("--")
                    && word[1..].chars().all(|flag| flag.is_ascii_alphabetic())
                    && word.contains('c')
            })
            .filter(|position| position + 2 == words.len())
            .map(|position| (words[position + 1].1.clone(), EngramShellDialect::Bash)),
        "pwsh" | "powershell" => engram_powershell_script_position(&words)
            // A script that starts elsewhere (`-WorkingDirectory`) runs
            // there, not where the runtime says: it is not read as run in
            // place.
            .filter(|position| !engram_powershell_sets_directory(&words[1..*position]))
            .and_then(rest_after)
            .map(|script| (script, EngramShellDialect::PowerShell)),
        "cmd" => words
            .iter()
            .position(|(_, word)| word.eq_ignore_ascii_case("/c"))
            .and_then(rest_after)
            .map(|script| (script, EngramShellDialect::Cmd)),
        _ => None,
    };
    script.unwrap_or_else(unwrapped)
}

/// Where PowerShell's `-Command` (`-c`) flag stands among a wrapper's words;
/// the script follows it.
fn engram_powershell_script_position(words: &[(usize, String)]) -> Option<usize> {
    words.iter().position(|(_, word)| {
        word.eq_ignore_ascii_case("-command") || word.eq_ignore_ascii_case("-c")
    })
}

/// Whether PowerShell parameters `words` (those before its script) set the
/// directory it starts in: `-WorkingDirectory`, its alias `-wd`, or an
/// abbreviation of it, spelled with `-`, `--` or `/`, its value apart or after
/// `:`.
fn engram_powershell_sets_directory(words: &[(usize, String)]) -> bool {
    words.iter().any(|(_, word)| {
        let Some(name) = word
            .strip_prefix("--")
            .or_else(|| word.strip_prefix(['-', '/']))
        else {
            return false;
        };
        let name = name
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        name == "wd" || (name.starts_with("wo") && "workingdirectory".starts_with(&name))
    })
}

/// Whether `line` is a PowerShell wrapper that sets the directory its script
/// starts in (`engram_powershell_sets_directory`): where it runs, and may
/// write, is then not where its runtime says.
pub(crate) fn engram_wrapper_sets_directory(line: &str) -> bool {
    let Some(words) = engram_shell_word_spans(line) else {
        return false;
    };
    let Some((_, program)) = words.first() else {
        return false;
    };
    matches!(engram_program_name(program).as_str(), "pwsh" | "powershell")
        && engram_powershell_sets_directory(
            &words[1..engram_powershell_script_position(&words).unwrap_or(words.len())],
        )
}

pub(crate) struct FocusedLauncher<'a> {
    pub(crate) inner: &'a [String],
    pub(crate) detached: bool,
    pub(crate) has_notify: bool,
    pub(crate) input: Option<&'a str>,
}

impl FocusedLauncher<'_> {
    fn observes_launch_only(&self) -> bool {
        self.detached && self.input != Some("plain")
    }
}

/// The foreground focused envelope shared by Test, Build and refusal feedback.
/// Options come from the TermAl and Engram launchers; metadata never selects an
/// evidence owner. Return the inner argv unchanged, or name the refused option.
/// Artifact validation and the lifecycle's source/grant guards still own credit.
pub(crate) fn engram_focused_launcher_words<'a>(
    program: &str,
    args: &'a [String],
) -> Option<Result<&'a [String], String>> {
    Some(engram_focused_launcher(program, args)?.and_then(|launch| {
        if launch.detached {
            Err("--detach is not a foreground focused check".to_owned())
        } else {
            Ok(launch.inner)
        }
    }))
}

/// Whether `script` is a canonical local absolute path to `scripts/test-launcher.mjs`
/// (with no variables, wildcards, `..`, or network prefixes). Filesystem canonicalization
/// and worktree-root validation still gate placement in `paths.rs`.
pub(crate) fn engram_is_absolute_launcher_script(script: &str) -> bool {
    if script.is_empty()
        || engram_has_typographic_quote(script)
        || script.starts_with('~')
        || script.contains(['$', '%', '!', '`', '"', '\'', '\r', '\n'])
        || engram_network_path(script)
    {
        return false;
    }
    if cfg!(windows) {
        let bytes = script.as_bytes();
        if !(bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
            || bytes[2..].contains(&b':')
        {
            return false;
        }
    } else if !script.starts_with('/') || script.contains('\\') {
        return false;
    }
    let normalized = script.replace('\\', "/");
    if !normalized.ends_with("/scripts/test-launcher.mjs") || normalized.contains("//") {
        return false;
    }
    normalized
        .split('/')
        .all(|step| step != "." && step != "..")
}

pub(crate) fn engram_focused_launcher<'a>(
    program: &str,
    args: &'a [String],
) -> Option<Result<FocusedLauncher<'a>, String>> {
    let [script, mode, outer @ ..] = args else {
        return None;
    };
    if program != "node"
        || !(matches!(
            script.replace('\\', "/").as_str(),
            "scripts/test-launcher.mjs" | "./scripts/test-launcher.mjs"
        ) || engram_is_absolute_launcher_script(script))
        || mode != "focused"
    {
        return None;
    }
    Some((|| {
        let mut index = 0;
        let mut metadata = Vec::new();
        let mut binary_envs = Vec::new();
        let mut detached = false;
        let mut input = None;
        while let Some(flag) = outer.get(index) {
            if flag == "--" {
                break;
            }
            if flag == "--detach" {
                if detached {
                    return Err("--detach may be supplied only once".to_owned());
                }
                detached = true;
                index += 1;
                continue;
            }
            if !matches!(
                flag.as_str(),
                "--input"
                    | "--notify"
                    | "--item"
                    | "--next-owner"
                    | "--next-action"
                    | "--require-binary-env"
                    | "--request-message-id"
            ) {
                return Err(format!("unsupported focused launcher option {flag:?}"));
            }
            let value = outer
                .get(index + 1)
                .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
                .ok_or_else(|| format!("{flag} requires a value before --"))?;
            if flag == "--require-binary-env" {
                let mut bytes = value.bytes();
                if !bytes.next().is_some_and(|byte| byte.is_ascii_uppercase())
                    || !bytes.all(|byte| {
                        byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                    || binary_envs.contains(&value.as_str())
                {
                    return Err(format!(
                        "{flag} requires a distinct uppercase variable name"
                    ));
                }
                binary_envs.push(value.as_str());
            } else {
                if metadata.contains(&flag.as_str()) {
                    return Err(format!("{flag} may be supplied only once"));
                }
                let max_bytes = if flag == "--next-action" { 2000 } else { 256 };
                let valid = match flag.as_str() {
                    // Both input selections retain their actual launcher argv;
                    // recognizing a plain check grants no verification credit.
                    "--input" => matches!(value.as_str(), "commit" | "plain"),
                    "--notify" => !value.trim().starts_with('-'),
                    // Recognition preserves this selector as metadata. The
                    // registration owner still authenticates original custody.
                    "--request-message-id" => mailbox_test_message_selector_valid(value),
                    _ => {
                        !value.contains(['\r', '\n'])
                            && value.len() <= max_bytes
                            && (flag != "--next-owner"
                                || (value == value.trim() && !value.starts_with('-')))
                    }
                };
                if !valid {
                    return Err(format!("{flag} has an invalid launcher metadata value"));
                }
                if flag == "--input" {
                    input = Some(value.as_str());
                }
                metadata.push(flag.as_str());
            }
            index += 2;
        }
        if metadata.contains(&"--next-owner") != metadata.contains(&"--next-action") {
            return Err("--next-owner and --next-action must be supplied together".to_owned());
        }
        if outer.get(index).is_none_or(|word| word != "--") {
            return Err("focused launcher requires -- before its command".to_owned());
        }
        let inner = &outer[index + 1..];
        if inner.first().is_none_or(String::is_empty) {
            return Err("focused launcher requires a command after --".to_owned());
        }
        Ok(FocusedLauncher {
            inner,
            detached,
            has_notify: metadata.contains(&"--notify"),
            input,
        })
    })())
}

/// Whether `program` with `args` runs a test suite, as far as TermAl can say
/// with confidence. Flags that make a runner list or build tests without
/// running them (`--no-run`, `--list`, `--collect-only` and pytest's `--co`)
/// disqualify it: such a run exits 0 having tested nothing. The test launcher counts only in
/// full or live mode, or focused on a command that is itself a test, since a
/// focused run executes whatever follows `--`.
pub(crate) fn engram_is_test_command(program: &str, args: &[String]) -> bool {
    let arg = |index: usize| args.get(index).map(String::as_str);
    if args.iter().any(|word| {
        matches!(
            word.as_str(),
            "--no-run" | "--list" | "--collect-only" | "--co"
        )
    }) {
        return false;
    }
    match program {
        "cargo" => {
            let rest = args
                .iter()
                .map(String::as_str)
                .skip_while(|word| word.starts_with('+'))
                .collect::<Vec<_>>();
            matches!(rest.as_slice(), ["test", ..] | ["nextest", "run", ..])
        }
        "npm" => {
            matches!(arg(0), Some("test" | "t"))
                || (arg(0) == Some("run") && arg(1) == Some("test"))
        }
        "pnpm" | "yarn" => {
            arg(0) == Some("test") || (arg(0) == Some("run") && arg(1) == Some("test"))
        }
        "npx" => matches!(arg(0), Some("vitest" | "jest")),
        "pytest" => true,
        "python" | "python3" | "py" => arg(0) == Some("-m") && arg(1) == Some("pytest"),
        // `-list` names tests and `-c` only compiles, each exiting 0.
        "go" => {
            arg(0) == Some("test")
                && !args.iter().any(|word| {
                    word == "-c" || word.starts_with("-list") || word.starts_with("--list")
                })
        }
        "node" => {
            if engram_is_direct_vitest_run(args) {
                return true;
            }
            let launcher = arg(0)
                .is_some_and(|script| script.replace('\\', "/").ends_with("test-launcher.mjs"));
            // A detached run is a launch, carried until it settles
            // (`engram/turn_checks/carried.rs`); only a full gate is carried.
            if !launcher
                || (!matches!(arg(1), Some("full" | "focused"))
                    && args
                        .iter()
                        .skip(2)
                        .take_while(|word| word.as_str() != "--")
                        .any(|word| word == "--detach"))
            {
                return false;
            }
            match arg(1) {
                Some("full" | "live") => true,
                Some("focused") => engram_focused_launcher_words(program, args)
                    .and_then(Result::ok)
                    .is_some_and(|focused| {
                        engram_focused_node_words(program, args).is_some()
                            || engram_is_test_command(
                                &engram_program_name(&focused[0]),
                                &focused[1..],
                            )
                    }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// What a runtime said about how a finished command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramCommandExit {
    /// The process's own exit status.
    Code(i64),
    /// No exit status, but the runtime reported success (Claude's Bash
    /// result without `is_error`).
    ReportedSuccess,
    /// Nothing to rely on: a failure without an exit status, a command that
    /// was declined or interrupted, or one that may never have run.
    Unknown,
    /// The result marks the command's launch, not its end: a background run.
    NotFinished,
}

/// Claude's Bash result has no exit status of its own. A non-zero exit sets
/// `is_error` and starts the result text with `Exit code N`; `is_error`
/// without it may mean a denial or a timeout, and an interrupted command may
/// never have finished.
pub(crate) fn engram_claude_command_exit(
    is_error: bool,
    interrupted: bool,
    background: bool,
    detail: &str,
) -> EngramCommandExit {
    if background {
        return EngramCommandExit::NotFinished;
    }
    if interrupted {
        return EngramCommandExit::Unknown;
    }
    if !is_error {
        return EngramCommandExit::ReportedSuccess;
    }
    detail
        .trim_start()
        .strip_prefix("Exit code ")
        .and_then(|rest| {
            rest.split(|character: char| !character.is_ascii_digit())
                .next()
                .filter(|digits| !digits.is_empty())
        })
        .and_then(|digits| digits.parse().ok())
        .map_or(EngramCommandExit::Unknown, EngramCommandExit::Code)
}

/// Codex's `commandExecution` item carries the process's exit status. A
/// command declined, or ended without one, gives nothing to rely on; an item
/// still in progress has not ended.
pub(crate) fn engram_codex_command_exit(item: &Value) -> EngramCommandExit {
    let code = item.get("exitCode").and_then(Value::as_i64);
    match (item.get("status").and_then(Value::as_str), code) {
        (Some("completed" | "failed"), Some(code)) => EngramCommandExit::Code(code),
        (Some("completed" | "failed" | "declined"), _) => EngramCommandExit::Unknown,
        _ => EngramCommandExit::NotFinished,
    }
}

/// An ACP tool update carries a shell exit status only in `rawOutput`, and
/// only for tools that report one. Kimi never sends one: its `rawOutput` is
/// the output text as a bare string, so the exit is read from the update's
/// own signals instead (`engram_kimi_acp_command_exit`).
pub(crate) fn engram_acp_command_exit(agent: AcpAgent, update: &Value) -> EngramCommandExit {
    if let Some(code) = update
        .pointer("/rawOutput/exitCode")
        .and_then(Value::as_i64)
        .or_else(|| {
            (agent == AcpAgent::Gemini)
                .then(|| {
                    update
                        .pointer("/rawOutput/exit_code")
                        .and_then(Value::as_i64)
                })
                .flatten()
        })
    {
        // A failed Gemini tool call can carry a zero in its output even
        // though the provider did not confirm successful execution.
        if agent == AcpAgent::Gemini
            && code == 0
            && matches!(
                update.get("status").and_then(Value::as_str),
                Some("failed" | "error")
            )
        {
            return EngramCommandExit::Unknown;
        }
        return EngramCommandExit::Code(code);
    }
    if agent == AcpAgent::Kimi {
        return engram_kimi_acp_command_exit(update);
    }
    EngramCommandExit::Unknown
}

/// The exit a Kimi ACP tool update states. Kimi's shell tool emits
/// `completed` for a foreground call only when the command exited 0, and a
/// non-zero exit as `failed` with "Command failed with exit code: N."
/// appended to the output text; any other failure text (a timeout, an
/// interruption) shows no exit status. A background start answers `completed`
/// with a `task_id:` metadata block: the command's launch, not its end.
fn engram_kimi_acp_command_exit(update: &Value) -> EngramCommandExit {
    let output = acp_kimi_tool_output_text(update).unwrap_or_default();
    match update.get("status").and_then(Value::as_str) {
        // The tool answers a background start only `completed`; a failed
        // call's text never is one, whatever the command printed.
        Some("completed") if engram_kimi_output_is_background_start(&output) => {
            EngramCommandExit::NotFinished
        }
        Some("completed") => EngramCommandExit::Code(0),
        Some("failed" | "error") => engram_kimi_failed_exit_code(&output)
            .map_or(EngramCommandExit::Unknown, EngramCommandExit::Code),
        _ => EngramCommandExit::Unknown,
    }
}

/// The closing line of Kimi's per-line truncation pointer, appended right
/// after the command's text when shortening long lines brought it under the
/// limit (`renderAppendedSpillPointer`).
const KIMI_PER_LINE_POINTER_END: &str =
    "next_step: Use Read with output_path to page through the saved output, or Grep to search it.]";

/// The exit code in a Kimi shell failure's own closing line, "Command failed
/// with exit code: N.", which the tool appends after the command's output.
/// Only the producer's own trailers may follow it, and only in its order:
/// the per-line truncation pointer ("[Per-line truncation occurred; …",
/// "output_path: …", the closing `next_step`), then, after a blank line, the
/// spill reference of an output over 50,000 characters ("task_id: …",
/// "output_size_bytes: …", an optional TaskOutput `next_step`). Any other
/// text after the sentence means it is not the tool's report. A failure text
/// that does not end with it carries no exit status, and a failed call never
/// reads as exit 0.
fn engram_kimi_failed_exit_code(output: &str) -> Option<i64> {
    let mut lines: Vec<&str> = output.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|line| {
        line.is_empty()
            || line.starts_with("task_id: ")
            || line.starts_with("output_size_bytes: ")
            || line.starts_with("next_step: Use TaskOutput(")
    }) {
        lines.pop();
    }
    if let [.., pointer, path, end] = lines.as_slice()
        && *end == KIMI_PER_LINE_POINTER_END
        && path.starts_with("output_path: ")
        && pointer.starts_with("[Per-line truncation occurred;")
    {
        lines.truncate(lines.len() - 3);
    }
    let code: i64 = lines
        .last()?
        .strip_prefix("Command failed with exit code: ")?
        .strip_suffix('.')?
        .parse()
        .ok()?;
    (code != 0).then_some(code)
}

/// Whether a `completed` Kimi shell call's output text is the background-start
/// metadata block the tool answers a `run_in_background` call, or a foreground
/// call it moved to the background, with. The block always opens the text
/// ("task_id: …\npid: …\n…"); over the output limit the whole text is wrapped
/// ("Tool output exceeded …") and the original's first line is the one after
/// the head preview's marker, whatever the elided middle hid. A foreground
/// result's own spill reference only ever trails the text. The block reports
/// the command's launch, so the call is never the command's end; a foreground
/// command whose output starts with that line only withholds credit.
fn engram_kimi_output_is_background_start(output: &str) -> bool {
    let mut lines = output.lines().map(str::trim_end);
    let first = if output.starts_with("Tool output exceeded ") {
        lines
            .by_ref()
            .find(|line| line.starts_with("[preview: chars [0, "));
        lines.next()
    } else {
        lines.next()
    };
    first.is_some_and(|line| line.starts_with("task_id: "))
}

/// The outcome a finished check may claim, or `None` for a result that does
/// not mark the check's end. Only a simple command's own exit status can
/// say it succeeded or failed; a pipe or list may have masked it.
pub(crate) fn engram_check_outcome(
    exit: EngramCommandExit,
    simple: bool,
) -> Option<EngramExecutionOutcome> {
    match exit {
        EngramCommandExit::NotFinished => None,
        _ if !simple => Some(EngramExecutionOutcome::Unknown),
        EngramCommandExit::Code(0) | EngramCommandExit::ReportedSuccess => {
            Some(EngramExecutionOutcome::Succeeded)
        }
        EngramCommandExit::Code(_) => Some(EngramExecutionOutcome::Failed),
        EngramCommandExit::Unknown => Some(EngramExecutionOutcome::Unknown),
    }
}

/// The longest prefix of `text` within `max` bytes, cut at a character
/// boundary.
pub(crate) fn engram_truncate_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `text` within `max` bytes, keeping its end: a longer one loses its start
/// to an ellipsis (`ENGRAM_KEEP_END_ELLIPSIS`), cut at a character boundary;
/// with no room for the ellipsis, nothing is kept.
#[cfg(test)]
pub(crate) fn engram_keep_end_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    if max < ENGRAM_KEEP_END_ELLIPSIS.len() {
        return String::new();
    }
    let mut start = text.len() - (max - ENGRAM_KEEP_END_ELLIPSIS.len());
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("{ENGRAM_KEEP_END_ELLIPSIS}{}", &text[start..])
}

/// What `engram_keep_end_utf8` puts where it cut a text's start.
#[cfg(test)]
const ENGRAM_KEEP_END_ELLIPSIS: &str = "…";

/// At most this many result lines are kept from a check's output.
const ENGRAM_CHECK_RESULT_LINE_LIMIT: usize = 32;

/// `text` without terminal escape sequences or control characters other than
/// newlines and tabs, so a summary carries what the runner printed, not how.
fn engram_strip_terminal_codes(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => match chars.next() {
                // A control sequence ends at its final byte.
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // An operating-system command ends at BEL or ESC \.
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' => clean.push(character),
            control if control.is_control() => {}
            other => clean.push(other),
        }
    }
    clean
}

/// The lines of a check's output in which its runner states the result
/// (`test result: …` from cargo, pytest's closing summary, the vitest and
/// jest totals, go's per-package lines, the test launcher's verdict), with
/// terminal codes stripped. Only these reach the summary: raw test output can
/// carry secrets and paths, and a summary Engram's redactor refuses drops the
/// whole turn's report.
pub(crate) fn engram_check_result_lines(program: &str, output: &str) -> Vec<String> {
    let clean = engram_strip_terminal_codes(output);
    let mut lines = Vec::new();
    let mut results = 0;
    for raw in clean.lines() {
        let line = raw.trim();
        // The size-inventory lines are kept whole: a partial inventory would
        // misstate which paths the check covered.
        if program == "cargo" && engram_is_inventory_line(raw) {
            lines.push(raw.to_owned());
        } else if results < ENGRAM_CHECK_RESULT_LINE_LIMIT && engram_is_result_line(program, line) {
            results += 1;
            let line = match program {
                "node" => engram_launcher_stage_line(line).unwrap_or_else(|| line.to_owned()),
                _ => line.to_owned(),
            };
            lines.push(engram_truncate_utf8(&line, ENGRAM_CHECK_REF_MAX_BYTES).to_owned());
        }
    }
    lines
}

/// A line of a file-size test's inventory, `PATH: N physical lines (limit
/// M)`, the shape Engram's size test prints for every guarded file so the
/// evidence can list what it covered.
fn engram_is_inventory_line(line: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some(first) = line.chars().next() else {
        return false;
    };
    if first.is_whitespace() {
        return false;
    }
    let Some((before_limit, limit)) = line
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" physical lines (limit "))
    else {
        return false;
    };
    let Some((path, count)) = before_limit.rsplit_once(": ") else {
        return false;
    };
    !path.is_empty() && digits(count) && digits(limit)
}

/// Whether `line`, trimmed, is where `program`'s runner states a result:
/// libtest's `test result:` and nextest's `Summary`, pytest's closing
/// banner or quiet summary, the vitest and jest totals, go's package lines,
/// and the test launcher's verdict and stage lines.
pub(crate) fn engram_is_result_line(program: &str, line: &str) -> bool {
    match program {
        "cargo" => line.starts_with("test result:") || line.starts_with("Summary ["),
        "pytest" | "python" | "python3" | "py" => {
            let states = |words: &[&str]| words.iter().any(|word| line.contains(word));
            // The closing banner, or the quiet summary `-q` prints in its
            // place: `3 passed in 0.10s`, `1 failed, 2 passed in 0.52s`.
            let quiet = (line
                .split_whitespace()
                .next()
                .is_some_and(|count| count.parse::<u64>().is_ok())
                || line.starts_with("no tests ran"))
                && line.contains(" in ");
            (line.starts_with('=')
                && states(&[" passed", " failed", " error", "no tests ran", " collected"]))
                || (quiet && states(&[" passed", " failed", " error", "no tests ran"]))
        }
        "npm" | "pnpm" | "yarn" | "npx" => ["Tests ", "Tests:", "Test Files ", "Test Suites:"]
            .iter()
            .any(|prefix| line.starts_with(prefix)),
        "go" => line.starts_with("ok ") || line.starts_with("FAIL") || line.starts_with("? "),
        "node" => {
            line.starts_with("PASS ")
                || line.starts_with("FAIL ")
                || engram_launcher_stage_line(line).is_some()
        }
        _ => false,
    }
}

/// A test-launcher stage line, `NAME: passed|failed …`, cut after the
/// status: the rest names a log path, which the summary leaves out.
pub(crate) fn engram_launcher_stage_line(line: &str) -> Option<String> {
    let (name, rest) = line.split_once(": ")?;
    let status = rest.split_whitespace().next()?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        && matches!(status, "passed" | "failed"))
    .then(|| format!("{name}: {status}"))
}

/// The count a result line reports as passed: the number before its first
/// ` passed` (`test result: ok. 3 passed;`, `42 tests run: 42 passed`,
/// `Tests  3 passed (3)`, `=== 4 passed in 0.10s ===`).
fn engram_passed_count(line: &str) -> Option<u64> {
    let (before, _) = line.split_once(" passed")?;
    before.split_whitespace().next_back()?.parse().ok()
}

/// Whether the check's result lines show that at least one test ran and
/// passed. A run that tested nothing can exit 0 (a filter that matched
/// nothing, a collect-only or list mode, an npm script that runs no tests),
/// so success needs this positive evidence, runner by runner; without it the
/// check is unknown, never passed. The test launcher shows it only through a
/// passed test stage of the mode that ran it: for a full gate, one of
/// `launcher_test_stages`, the test stages its own request record names
/// (`engram_launcher_output_test_stages`); for a live run, `engram-live`. A
/// focused run's verdict alone says nothing about how many tests the wrapped
/// command ran, so its `focused` stage counts only when it is among
/// `launcher_test_stages`, which holds it only when the run's own results
/// record backs the pass with at least one passed test and none failed.
pub(crate) fn engram_check_showed_passing_tests(
    check: &EngramCheckCommand,
    result_lines: &[String],
    launcher_test_stages: &[String],
) -> bool {
    let passed = |prefixes: &[&str]| {
        result_lines.iter().any(|line| {
            prefixes.iter().any(|prefix| line.starts_with(prefix))
                && engram_passed_count(line).is_some_and(|count| count > 0)
        })
    };
    match check.program.as_str() {
        "cargo" => passed(&["test result:", "Summary ["]),
        // Every pytest result line is a summary: the banner or the quiet one.
        "pytest" | "python" | "python3" | "py" => passed(&[""]),
        "npm" | "pnpm" | "yarn" | "npx" => passed(&["Tests ", "Tests:"]),
        "go" => result_lines.iter().any(|line| {
            line.starts_with("ok ")
                && !line.contains("[no tests to run]")
                && !line.contains("[no test files]")
        }),
        "node" => {
            let live = ["engram-live".to_owned()];
            let test_stages: &[String] = match check.argv.get(2).map(String::as_str) {
                // Never a focused run's stage under a full gate's command.
                Some("full") if launcher_test_stages != ["focused"] => launcher_test_stages,
                // Only a backed `focused` stage, never a full gate's stages.
                Some("focused") if launcher_test_stages == ["focused"] => launcher_test_stages,
                Some("live") => &live,
                _ => &[],
            };
            result_lines.iter().any(|line| {
                test_stages
                    .iter()
                    .any(|stage| line.strip_suffix(": passed") == Some(stage.as_str()))
            })
        }
        _ => false,
    }
}

/// The verification summary: the command, how it ended, and its runner's
/// result lines in output order, within Engram's bound. A size inventory is
/// all or nothing: when its lines do not all fit, every one is left out and
/// a note says how many, since a partial list would misstate which paths the
/// check covered. A one-call line (`pushd "DIR" && TEST`) is named as TermAl
/// reads it, within the bound: its test, as normalised, first, cut at its end
/// only past the bound less the line's frame (as a plain command is cut past
/// the bound), and its directory in what remains, shortened from its start
/// behind an ellipsis when too long; a non-zero exit
/// that is not known to be its test's own is said so: its `pushd`, or the
/// shell's reading of the line, may have failed first
/// (`engram_check_exit_is_the_tests`).
#[cfg(test)]
pub(crate) fn engram_check_summary(
    check: &EngramCheckCommand,
    exit: EngramCommandExit,
    result_lines: &[String],
) -> String {
    let command = match &check.directory {
        // Within the bound as a whole: the test leaves room for the frame and
        // at least the ellipsis of a shortened directory.
        Some(directory) => {
            let frame = "pushd \"\" && ".len();
            let test = engram_truncate_utf8(
                &check.normalized,
                ENGRAM_CHECK_REF_MAX_BYTES - frame - ENGRAM_KEEP_END_ELLIPSIS.len(),
            );
            let directory =
                engram_keep_end_utf8(directory, ENGRAM_CHECK_REF_MAX_BYTES - frame - test.len());
            format!("pushd \"{directory}\" && {test}")
        }
        None => engram_truncate_utf8(&check.normalized, ENGRAM_CHECK_REF_MAX_BYTES).to_owned(),
    };
    let mut summary = match exit {
        EngramCommandExit::Code(code)
            if !engram_check_exit_is_the_tests(check, exit, result_lines) =>
        {
            format!(
                "`{command}` exited {code}, which does not say whether its `pushd` or its {} \
                 failed",
                check.kind.label()
            )
        }
        EngramCommandExit::Code(code) => format!("`{command}` exited {code}"),
        EngramCommandExit::ReportedSuccess => {
            format!("`{command}` succeeded (the runtime reports no exit status)")
        }
        EngramCommandExit::Unknown | EngramCommandExit::NotFinished => {
            format!("`{command}` ended without an exit status")
        }
    };
    let whole = summary.len()
        + result_lines
            .iter()
            .map(|line| line.len() + 1)
            .sum::<usize>();
    if whole <= ENGRAM_CHECK_SUMMARY_MAX_BYTES {
        for line in result_lines {
            summary.push('\n');
            summary.push_str(line);
        }
        return summary;
    }
    let inventory = result_lines
        .iter()
        .filter(|line| engram_is_inventory_line(line))
        .count();
    let note = (inventory > 0)
        .then(|| format!("inventory omitted: {inventory} lines over the summary budget"));
    let reserved = note.as_ref().map_or(0, |note| note.len() + 1);
    for line in result_lines
        .iter()
        .filter(|line| !engram_is_inventory_line(line))
    {
        if summary.len() + 1 + line.len() + reserved > ENGRAM_CHECK_SUMMARY_MAX_BYTES {
            break;
        }
        summary.push('\n');
        summary.push_str(line);
    }
    if let Some(note) = note {
        summary.push('\n');
        summary.push_str(&note);
    }
    summary
}

/// The verification references: the normalised command, unless it exceeds
/// Engram's bound (the check fingerprint names it anyway), and, when known,
/// its test's exit status: a one-call line's non-zero exit that is not known
/// to be its test's own (`engram_check_exit_is_the_tests`, from the runner's
/// `result_lines`) is left out.
#[cfg(test)]
pub(crate) fn engram_check_refs(
    check: &EngramCheckCommand,
    exit: EngramCommandExit,
    result_lines: &[String],
) -> Vec<String> {
    let mut refs = Vec::new();
    let command = format!("command:{}", check.normalized);
    if command.len() <= ENGRAM_CHECK_REF_MAX_BYTES {
        refs.push(command);
    }
    if let EngramCommandExit::Code(code) = exit
        && engram_check_exit_is_the_tests(check, exit, result_lines)
    {
        refs.push(format!("exit:{code}"));
    }
    refs
}
