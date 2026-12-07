// From a stage's argv to a check: the normalised command text and typed
// check command, the admitted counts, and the classification of a stage as
// a test, build or lint check, with the stages that are none of them. Does
// not own command recognition or the check fingerprint
// (src/engram_check_recognition.rs). New file, split from
// engram_verification_record.rs.

use crate::engram_build_checks::engram_is_build_command;
use crate::engram_check_recognition::{
    EngramCheckCommand, EngramShellDialect, engram_is_test_command, engram_program_name,
};
use crate::engram_focused_node_checks::engram_is_direct_vitest_run;
use crate::engram_launcher_stages::engram_launcher_test_stages;
use crate::engram_turn_checks::EngramVerificationKind;
use crate::engram_verification_record::body::{
    ENGRAM_VERIFICATION_RECORD_MAX_COUNTS, EngramVerificationRecordCheckKind,
    EngramVerificationRecordMode,
};
use crate::engram_verification_record::build::engram_verification_record_mode;
use crate::test_run_registration::TestRunRegistration;
use crate::test_runs_disk::{test_run_argv, test_run_str, test_run_valid_stage_name};
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// `word` as one shell word in the normalised form the check fingerprint
/// reads (`engram_shell_words` reads it back to `word`): bare when it holds
/// no whitespace or quote, else double-quoted with the Windows argument rules
/// for backslashes before a quote.
fn engram_verification_record_quote(word: &str) -> String {
    if !word.is_empty()
        && !word
            .chars()
            .any(|character| character.is_whitespace() || matches!(character, '"' | '\''))
    {
        return word.to_owned();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0usize;
    for character in word.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// The typed check command of a stage's actual argv, of `kind`: one simple
/// command the launcher ran directly, with no shell between, normalised word
/// by word. `None` for an empty argv.
pub(crate) fn engram_verification_record_check_command(
    argv: &[String],
    kind: EngramVerificationKind,
) -> Option<EngramCheckCommand> {
    let first = argv.first()?;
    Some(EngramCheckCommand {
        kind,
        normalized: engram_verification_record_command_text(argv),
        simple: true,
        program: engram_program_name(first),
        argv: argv.to_vec(),
        literal_pipe: false,
        dialect: EngramShellDialect::Unknown,
        directory: None,
    })
}

/// `argv` as TermAl's normalised command line: each word as the check
/// fingerprint's normalisation spells it (`engram_verification_record_quote`),
/// so the text reads back to the argv and the fingerprint hashes this text.
pub(crate) fn engram_verification_record_command_text(argv: &[String]) -> String {
    argv.iter()
        .map(|word| engram_verification_record_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The stage's counts as the producer admits them: only entries whose value
/// is a non-negative integer, none when no such entry remains or more than
/// `ENGRAM_VERIFICATION_RECORD_MAX_COUNTS` do. A runner label is dropped.
pub(crate) fn engram_verification_record_counts(stage: &Value) -> Option<BTreeMap<String, u64>> {
    let counts: BTreeMap<String, u64> = stage
        .get("tests")?
        .as_object()?
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), value.as_u64()?)))
        .collect();
    (!counts.is_empty() && counts.len() <= ENGRAM_VERIFICATION_RECORD_MAX_COUNTS).then_some(counts)
}

/// Whether `argv` is a true build command: `cargo build` (and its focused
/// launcher form) as `engram_is_build_command` reads it, `cargo check`, or
/// the TypeScript compiler (`tsc`, `npx tsc`, or Node running TypeScript's
/// `bin/tsc`, as the launcher's own typecheck stage does).
fn engram_verification_record_is_build(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let program = engram_program_name(first);
    let args = &argv[1..];
    engram_is_build_command(&program, args)
        || (program == "cargo"
            && args
                .iter()
                .map(String::as_str)
                .find(|word| !word.starts_with('+'))
                == Some("check"))
        || program == "tsc"
        || (program == "npx" && args.first().is_some_and(|word| word == "tsc"))
        || (program == "node"
            && args
                .first()
                .is_some_and(|script| script.replace('\\', "/").ends_with("typescript/bin/tsc")))
}

pub(crate) fn engram_verification_record_check_kind(
    mode: EngramVerificationRecordMode,
    stage: &str,
    argv: &[String],
    test_stages: &[String],
) -> Option<EngramVerificationRecordCheckKind> {
    engram_verification_record_classify_argv(mode, stage, argv, test_stages, true)
}

fn engram_verification_record_full_lint_stage(
    mode: EngramVerificationRecordMode,
    stage: &str,
) -> bool {
    mode == EngramVerificationRecordMode::Full && matches!(stage, "clippy" | "docs")
}

/// Exact lint commands and recognized test/build argv take precedence.
/// Other stages may use the existing launcher test-stage rules. A FULL
/// Clippy or docs row needs argv recognition, so its label cannot grant
/// Test credit.
fn engram_verification_record_classify_argv(
    mode: EngramVerificationRecordMode,
    stage: &str,
    argv: &[String],
    test_stages: &[String],
    admit_full_lint: bool,
) -> Option<EngramVerificationRecordCheckKind> {
    let full_lint_stage = engram_verification_record_full_lint_stage(mode, stage);
    if (!full_lint_stage || admit_full_lint)
        && engram_verification_record_is_lint(mode, stage, argv)
    {
        return Some(EngramVerificationRecordCheckKind::Lint);
    }
    if mode == EngramVerificationRecordMode::Full && stage == "fmt" {
        return None;
    }
    // Category stages use Vitest's same CLI but retain their existing
    // no-credit policy. Only the reserved focused stage adds this route;
    // a client-supplied test-stage list cannot turn a category into a Test.
    if mode == EngramVerificationRecordMode::Focused
        && stage != "focused"
        && matches!(argv, [program, args @ ..]
            if engram_program_name(program) == "node" && engram_is_direct_vitest_run(args))
    {
        return None;
    }
    let focused: Vec<String> = ["scripts/test-launcher.mjs", "focused", "--"]
        .into_iter()
        .map(str::to_owned)
        .chain(argv.iter().cloned())
        .collect();
    if !argv.is_empty() && engram_is_test_command("node", &focused) {
        return Some(EngramVerificationRecordCheckKind::Test);
    }
    if engram_verification_record_is_build(argv) {
        return Some(EngramVerificationRecordCheckKind::Build);
    }
    // A focused command is not a native test because a client labels it one.
    // Unsupported suites need the host's captured declaration and artifact.
    if mode == EngramVerificationRecordMode::Focused && stage == "focused" {
        return None;
    }
    // Only actual test/build argv can override a FULL lint stage's name.
    if full_lint_stage && admit_full_lint {
        return None;
    }
    let stage_rule = test_stages.iter().any(|name| name == stage)
        || (mode == EngramVerificationRecordMode::Live && stage == "engram-live")
        || ENGRAM_VERIFICATION_RECORD_LAUNCHER_TEST_STAGES.contains(&stage);
    stage_rule.then_some(EngramVerificationRecordCheckKind::Test)
}

/// Explicit registered lint admission is deliberately narrower than ordinary
/// test/build recognition: no formatter write, extra arguments or wrapper.
fn engram_verification_record_is_lint(
    mode: EngramVerificationRecordMode,
    stage: &str,
    argv: &[String],
) -> bool {
    match (mode, stage, argv) {
        (EngramVerificationRecordMode::Full, "fmt", [program, subcommand, flag]) => {
            engram_program_name(program) == "cargo" && subcommand == "fmt" && flag == "--check"
        }
        (EngramVerificationRecordMode::Full, "clippy", [program, args @ ..]) => {
            engram_program_name(program) == "cargo"
                && !engram_verification_record_is_script_shim(program)
                && args
                    == [
                        "clippy",
                        "--all-targets",
                        "--all-features",
                        "--",
                        "-D",
                        "warnings",
                    ]
        }
        (EngramVerificationRecordMode::Full, "docs", [program, script])
        | (EngramVerificationRecordMode::Focused, "focused", [program, script]) => {
            engram_program_name(program) == "node"
                && !engram_verification_record_is_script_shim(program)
                && script == "scripts/check-doc-links.mjs"
        }
        _ => false,
    }
}

fn engram_verification_record_is_script_shim(program: &str) -> bool {
    let program = program.to_ascii_lowercase();
    [".cmd", ".bat", ".ps1"]
        .iter()
        .any(|suffix| program.ends_with(suffix))
}

/// Launcher stage ids this sender alone records as tests when neither their
/// argv nor the shared stage rule says so: the full gate's Node helper tests
/// run `node --test` behind duration-reporter flags, a form the shared focused
/// classifier does not read. Local to the sender; the shared stage rule
/// (`engram_launcher_test_stages`) and the focused classifier stay as they are.
// Retained results keep the original stage id during record readback.
const ENGRAM_VERIFICATION_RECORD_LAUNCHER_TEST_STAGES: &[&str] =
    &["node-helper-tests", "fingerprint-tests"];

/// A results stage's name and argv. Legacy routes can fall back to the
/// request's plan when no command was recorded.
pub(super) fn engram_verification_record_stage_argv(
    stage: &Value,
    planned: &HashMap<String, Vec<String>>,
) -> Result<(String, Vec<String>), String> {
    let name = engram_verification_record_stage_name(stage)?;
    let argv = test_run_argv(stage.get("command"))
        .filter(|argv| !argv.is_empty())
        .or_else(|| planned.get(name).cloned())
        .ok_or_else(|| format!("stage {name} names no command"))?;
    Ok((name.to_owned(), argv))
}

fn engram_verification_record_stage_name(stage: &Value) -> Result<&str, String> {
    stage
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| test_run_valid_stage_name(name))
        .ok_or_else(|| "a stage has no valid name".to_owned())
}

/// Use the same stage classification for the named refusal and the body.
pub(super) fn engram_verification_record_classify_stage(
    stage: &Value,
    planned: &HashMap<String, Vec<String>>,
    mode: EngramVerificationRecordMode,
    test_stages: &[String],
    admit_full_lint: bool,
) -> Result<
    (
        String,
        Vec<String>,
        Option<EngramVerificationRecordCheckKind>,
    ),
    String,
> {
    let name = engram_verification_record_stage_name(stage)?;
    let unrun = stage.get("state").and_then(Value::as_str) == Some("unrun")
        && ["command", "started", "ended", "code"]
            .iter()
            .all(|key| stage.get(*key).is_none());
    let argv =
        if admit_full_lint && engram_verification_record_full_lint_stage(mode, name) && !unrun {
            // Missing or unusable observed argv must yield a named refusal, even
            // if the request planned an exact lint or a real test/build command.
            test_run_argv(stage.get("command"))
                .filter(|argv| {
                    argv.first()
                        .is_some_and(|program| !program.trim().is_empty())
                })
                .unwrap_or_default()
        } else {
            engram_verification_record_stage_argv(stage, planned)?.1
        };
    let kind =
        engram_verification_record_classify_argv(mode, name, &argv, test_stages, admit_full_lint);
    Ok((name.to_owned(), argv, kind))
}

/// The stages of a run that are neither a test, build nor admitted lint check
/// (`engram_verification_record_classify_argv`), in results order.
pub(crate) fn engram_verification_record_unclassified_stages(
    request: &Value,
    results: &Value,
) -> Vec<String> {
    let mode = engram_verification_record_mode(request);
    let planned = engram_verification_record_planned_argv(request);
    let test_stages = engram_launcher_test_stages(request);
    results
        .get("stages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|stage| {
            match engram_verification_record_classify_stage(
                stage,
                &planned,
                mode,
                &test_stages,
                true,
            ) {
                Ok((name, _, None)) => Some(name),
                _ => None,
            }
        })
        .collect()
}

pub(crate) fn engram_verification_record_registration_unclassified_stages(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
) -> Vec<String> {
    let mut stages = engram_verification_record_unclassified_stages(request, results);
    if registration.declared_native.is_some() && registration.declared_terminal.is_some() {
        // The body builder separately checks the actual command against this
        // captured binding. Merely having a focused stage is insufficient.
        stages.retain(|stage| stage != "focused");
    }
    stages
}

/// The argv each stage was planned with in the request (`command` and
/// `args`), by stage name: what an unrun stage would have run.
pub(crate) fn engram_verification_record_planned_argv(
    request: &Value,
) -> HashMap<String, Vec<String>> {
    request
        .get("stages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|stage| {
            let name = test_run_str(stage, "name")?;
            let mut argv = vec![test_run_str(stage, "command")?];
            argv.extend(test_run_argv(stage.get("args")).unwrap_or_default());
            Some((name, argv))
        })
        .collect()
}
