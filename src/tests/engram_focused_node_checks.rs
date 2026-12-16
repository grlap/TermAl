// Foreground focused Node recognition, real native-runner counts and host
// feedback. Reuses the parent recorder/owned temporary-root fixtures; does
// not open a live store or reproduce a historical caller's run.
use super::*;

#[path = "engram_focused_launcher_notice.rs"]
mod launcher_notice;

#[path = "engram_refused_admission.rs"]
mod refused_admission;

#[path = "engram_quoted_pipe_recognition.rs"]
mod quoted_pipe;

const NODE_TEST: &str = "node scripts/test-launcher.mjs focused -- node --test --test-name-pattern \"selected case\" fixture.test.mjs";

#[test]
fn engram_node_focused_recognition_preserves_quoted_filter_and_test_kind() {
    let check = engram_check_command(NODE_TEST).expect("a focused native Node test is recognized");
    assert_eq!(check.kind, EngramVerificationKind::Test);
    assert!(check.simple);
    assert_eq!(check.normalized, NODE_TEST);
    assert!(
        engram_shell_words(&check.normalized)
            .unwrap()
            .contains(&"selected case".to_owned())
    );
}

#[test]
fn engram_focused_outer_options_preserve_node_and_other_test_recognition() {
    for options in [
        "--input commit",
        "--input plain",
        "--input plain --notify session-recipient",
        "--require-binary-env FIXTURE_BINARY --input plain",
        "--input commit --notify session-recipient",
        "--require-binary-env FIXTURE_BINARY --input commit",
        "--notify session-recipient",
        "--item fixture-work",
        "--notify session-recipient --item fixture-work",
        "--next-owner session-recipient --next-action \"inspect terminal result\"",
        "--require-binary-env FIXTURE_BINARY",
        "--require-binary-env FIRST_BINARY --notify session-recipient --require-binary-env SECOND_BINARY --item \"fixture work\"",
    ] {
        let command = format!(
            "node scripts/test-launcher.mjs focused {options} -- node --test --test-name-pattern \"selected case\" fixture.test.mjs"
        );
        let check = engram_check_command(&command)
            .expect("supported launcher options retain test recognition");
        assert_eq!(check.kind, EngramVerificationKind::Test, "{command}");
        assert_eq!(check.normalized, command);
        assert_eq!(check.argv, engram_shell_words(&command).unwrap());
        assert_eq!(
            engram_focused_node_words(&check.program, &check.argv[1..]).unwrap(),
            [
                "node",
                "--test",
                "--test-name-pattern",
                "selected case",
                "fixture.test.mjs"
            ]
        );
        for inner in ["cargo test", "npx vitest run"] {
            let command = format!("node scripts/test-launcher.mjs focused {options} -- {inner}");
            assert_eq!(
                engram_check_command(&command).unwrap().kind,
                EngramVerificationKind::Test,
                "{command}"
            );
        }
        let command = format!(
            "node scripts/test-launcher.mjs focused {options} -- cargo +stable build --release"
        );
        let check = engram_check_command(&command).unwrap();
        assert_eq!(check.kind, EngramVerificationKind::Build, "{command}");
        assert_eq!(check.normalized, command);
        assert_eq!(check.argv, engram_shell_words(&command).unwrap());
        assert_eq!(
            engram_focused_build_words(&check.program, &check.argv[1..]).unwrap(),
            ["cargo", "+stable", "build", "--release"]
        );
    }
}

#[test]
fn engram_focused_outer_options_unknown_or_malformed_have_named_refusals() {
    for (options, named) in [
        ("--input", "--input"),
        ("--input ''", "--input"),
        ("--input staged", "--input"),
        ("--input Commit", "--input"),
        ("--input Plain", "--input"),
        ("--input 'plain '", "--input"),
        ("--input 'commit '", "--input"),
        ("--input=commit", "--input=commit"),
        ("--input commit --input commit", "--input"),
        ("--input plain --input commit", "--input"),
        ("--input --notify session-recipient", "--input"),
        ("--future-option value", "--future-option"),
        ("--input commit --future-option value", "--future-option"),
        ("--notify", "--notify"),
        ("--require-binary-env invalid-name", "--require-binary-env"),
        ("--next-owner session-recipient", "--next-action"),
        ("--next-action inspect", "--next-owner"),
        ("--notify --item fixture-work", "--notify"),
        ("--notify ''", "--notify"),
        ("--notify session-one --notify session-two", "--notify"),
        ("--item fixture-one --item fixture-two", "--item"),
        ("--item ''", "--item"),
        (
            "--next-owner '-recipient' --next-action inspect",
            "--next-owner",
        ),
        (
            "--require-binary-env FIXTURE_BINARY --require-binary-env FIXTURE_BINARY",
            "--require-binary-env",
        ),
        ("--engram-binary C:/fixture/engram.exe", "--engram-binary"),
        ("--engram-sha256 aabb", "--engram-sha256"),
        ("--detach --notify session-recipient", "--detach"),
    ] {
        for inner in [
            "node --test fixture.test.mjs",
            "cargo test",
            "cargo build",
            "npx vitest run",
        ] {
            let command = format!("node scripts/test-launcher.mjs focused {options} -- {inner}");
            assert!(engram_check_command(&command).is_none(), "{command}");
            let refusal = engram_unsupported_focused_line(&command)
                .expect("unsupported outer options must not fail silently");
            assert!(refusal.contains(named), "{command}: {refusal}");
        }
    }
    for command in [
        "node scripts/test-launcher.mjs focused --input commit",
        "node scripts/test-launcher.mjs focused --input commit --",
        "node scripts/test-launcher.mjs focused --notify session-recipient",
        "node scripts/test-launcher.mjs focused --notify session-recipient --",
    ] {
        assert!(engram_check_command(command).is_none(), "{command}");
        assert!(
            engram_unsupported_focused_line(command)
                .unwrap()
                .contains("requires")
        );
    }
    // Outer metadata does not change the existing inner runner exclusions.
    for inner in [
        "node --test --watch",
        "node --test --test-reporter=json",
        "cargo test --no-run",
        "node fixture.mjs",
    ] {
        for options in ["--notify session-recipient", "--input commit"] {
            let command = format!("node scripts/test-launcher.mjs focused {options} -- {inner}");
            assert!(engram_check_command(&command).is_none(), "{command}");
            assert!(
                engram_unsupported_focused_line(&command).is_some(),
                "{command}"
            );
        }
    }
}

#[test]
fn engram_focused_outer_options_keep_owner_and_one_observation_test() {
    let command = "node scripts/test-launcher.mjs focused --notify session-recipient --item fixture-work -- node --test fixture.test.mjs";
    let mut fixture = FocusedNodeFixture::with_test(
        "node-outer-options",
        0,
        false,
        command,
        &["--test", "fixture.test.mjs"],
    );
    fixture.request["notifyTo"] = json!("session-recipient");
    assert_eq!(fixture.request["owner"], fixture.turn.session_id);
    assert_ne!(fixture.request["owner"], fixture.request["notifyTo"]);
    fixture.assert_started();
    one_node_test(&fixture.finish(EngramCommandExit::Code(0)), "passed");
}

#[test]
fn engram_node_focused_other_commands_do_not_become_tests() {
    for command in [
        "node --test fixture.test.mjs",
        "node fixture.test.mjs",
        "node scripts/test-launcher.mjs focused -- node fixture.test.mjs",
        "node scripts/test-launcher.mjs focused -- node -e 'console.log(1)'",
        "node scripts/test-launcher.mjs focused -- node --test --help",
        "node scripts/test-launcher.mjs focused -- node --test --watch",
        "node scripts/test-launcher.mjs focused -- node --test --test-reporter=json",
        "node scripts/test-launcher.mjs focused -- node --test --test-name-pattern",
        "node scripts/test-launcher.mjs focused -- node --test --test-concurrency=0",
        "node scripts/test-launcher.mjs focused -- node --test fixture.test.mjs --help",
        "node scripts/test-launcher.mjs focused --detach -- node --test fixture.test.mjs",
    ] {
        assert!(engram_check_command(command).is_none(), "{command}");
    }
    assert_eq!(
        engram_check_command("node scripts/test-launcher.mjs focused -- cargo build")
            .unwrap()
            .kind,
        EngramVerificationKind::Build,
    );
    for command in [
        "node scripts/test-launcher.mjs focused -- cargo test",
        "node scripts/test-launcher.mjs full",
        "node scripts/test-launcher.mjs live",
    ] {
        assert_eq!(
            engram_check_command(command).unwrap().kind,
            EngramVerificationKind::Test
        );
    }
}

/// Produce the runner's actual terminal output, then invoke the existing
/// count parser on that output. Both subprocesses finish before this guard
/// drops; NODE_TEST_CONTEXT from a parent Node runner cannot change the child.
fn native_node_counts(reporter: &str, source: &str, expected_exit: i32) -> (Value, String) {
    native_node_counts_with_force_exit(reporter, source, expected_exit, false)
}

fn native_node_counts_with_force_exit(
    reporter: &str,
    source: &str,
    expected_exit: i32,
    force_exit: bool,
) -> (Value, String) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("termal-node-count-producer");
    fs::write(root.join("fixture.test.mjs"), source).unwrap();
    let mut command = crate::host::command::Command::new("node");
    command.arg("--test");
    if force_exit {
        command.arg("--test-force-exit");
    }
    let output = command
        .arg(format!("--test-reporter={reporter}"))
        .arg("fixture.test.mjs")
        .env_remove("NODE_TEST_CONTEXT")
        .current_dir(root.path())
        .output()
        .expect("native Node fixture should run");
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "{text}\n{:?}",
        output.stderr
    );
    let log = root.join("native.log");
    fs::write(&log, &text).unwrap();
    let parser = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/test-counts.mjs");
    let parsed = crate::host::command::Command::new("node")
        .args(["--input-type=module", "-e", "import { readFileSync } from 'node:fs'; import { pathToFileURL } from 'node:url'; const { focusedTestCounts } = await import(pathToFileURL(process.argv[1]).href); console.log(JSON.stringify(focusedTestCounts(readFileSync(process.argv[2], 'utf8')) ?? null));"])
        .arg(parser).arg(log)
        .env_remove("NODE_TEST_CONTEXT")
        .current_dir(root.path())
        .output().expect("count parser fixture should run");
    assert!(parsed.status.success(), "{:?}", parsed.stderr);
    (serde_json::from_slice(&parsed.stdout).unwrap(), text)
}

fn assert_native_counts(reporter: &str, failed: bool) {
    let source = if failed {
        "import test from 'node:test'; test('selected case', () => { throw new Error('fixture failure'); });\n"
    } else {
        "import test from 'node:test'; test('selected case', () => {});\n"
    };
    let (counts, text) = native_node_counts(reporter, source, i32::from(failed));
    assert_eq!(
        counts,
        json!({
            "runner": "node-test", "passed": u32::from(!failed),
            "failed": u32::from(failed), "ignored": 0,
        }),
        "actual native {reporter} summary:\n{text}"
    );
}

#[test]
fn engram_node_counts_native_tap_success() {
    assert_native_counts("tap", false);
}

#[test]
fn engram_node_counts_native_spec_success() {
    assert_native_counts("spec", false);
}

#[test]
fn engram_node_counts_native_tap_failure() {
    assert_native_counts("tap", true);
}

#[test]
fn engram_node_counts_native_spec_failure() {
    assert_native_counts("spec", true);
}

#[test]
fn engram_node_counts_skip_and_todo_are_not_executed_passes() {
    for reporter in ["tap", "spec"] {
        let source = "import test from 'node:test'; test.skip('skipped', () => { throw new Error('must not run'); }); test.todo('pending');\n";
        let (counts, text) = native_node_counts(reporter, source, 0);
        assert_eq!(
            counts,
            json!({ "runner": "node-test", "passed": 0, "failed": 0, "ignored": 2 }),
            "{text}"
        );
    }
}

#[test]
fn engram_node_unsupported_focused_form_announces_no_test_record() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start("node-unsupported-feedback", true);
    let command = "node scripts/test-launcher.mjs focused -- node ordinary.mjs";
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            "unsupported",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert!(turn.record(|record| record.engram.active_turn_checks.is_empty()));
    let line = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("unsupported focused invocation must tell its caller no Test record will follow");
    assert!(line.contains("ordinary.mjs"), "{line}");
    assert!(line.contains("no Test record will follow"), "{line}");
}

#[test]
fn engram_node_ordinary_commands_have_no_launcher_specific_notice() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start("node-ordinary-no-feedback", true);
    let command = "node ordinary.mjs";
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            "ordinary",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert!(turn.record(|record| record.engram.active_turn_checks.is_empty()));
    assert_eq!(
        turn.record(|record| record.engram.pending_source_root_line.clone()),
        None
    );
}

#[test]
fn engram_node_launcher_native_result_and_parser_controls() {
    let output = crate::host::command::Command::new("node")
        .args([
            "--test",
            "--test-name-pattern",
            "focused native Node",
            "scripts/test-launcher.test.mjs",
        ])
        .env_remove("NODE_TEST_CONTEXT")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("native launcher controls should run");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Synthetic matched records exercise the actual recorder, check start/end,
/// source captures and observation. They are not live producer/test evidence.
struct FocusedNodeFixture {
    turn: EOCheckedTurn,
    provenance: EngramObservationProvenance,
    command: String,
    directory: PathBuf,
    request: Value,
    results: Value,
    input: Value,
    output: String,
}

impl FocusedNodeFixture {
    fn new(label: &str, native: i64) -> Self {
        Self::with_one_call(label, native, false)
    }

    fn with_one_call(label: &str, native: i64, one_call: bool) -> Self {
        let args = [
            "--test",
            "--test-name-pattern",
            "selected case",
            "fixture.test.mjs",
        ];
        Self::with_test(label, native, one_call, NODE_TEST, &args)
    }

    /// `test` run as a plain line, or in the one-call form, with matched
    /// launcher records whose stage ran `node` with `args`.
    fn with_test(label: &str, native: i64, one_call: bool, test: &str, args: &[&str]) -> Self {
        Self::with_test_provenance(label, native, one_call, test, args, false)
    }

    /// Models the existing Claude reader's Bash-only command ingress. The
    /// fixture supplies matching reader provenance, not an inferred agent label.
    /// Callers assert `assert_started` at their explicit liveness boundary.
    fn with_bash_test(label: &str, native: i64, one_call: bool, test: &str, args: &[&str]) -> Self {
        Self::with_test_provenance(label, native, one_call, test, args, true)
    }

    fn with_test_provenance(
        label: &str,
        native: i64,
        one_call: bool,
        test: &str,
        args: &[&str],
        known_bash: bool,
    ) -> Self {
        let _placement = TestTempRootDirectoryScope::repository_local();
        let turn = EOCheckedTurn::start(label, true);
        let provenance = if known_bash {
            turn.record(|record| {
                EngramObservationProvenance::Claude(ClaudeObservationProvenance {
                    token: record
                        .runtime
                        .runtime_token()
                        .expect("matching fixture runtime"),
                    origin: ClaudeWorkOrigin::Attempt {
                        turn_generation: record.active_turn_generation,
                    },
                })
            })
        } else {
            EngramObservationProvenance::Ambient
        };
        assert_eq!(
            turn.record(|record| claude_observation_disposition(record, &provenance)),
            ClaudeObservationDisposition::Current
        );
        let command = if one_call {
            format!("pushd \"{}\" && {test}", turn.root.display())
        } else {
            test.to_owned()
        };
        let mut recorder = turn.recorder();
        recorder.set_observation_provenance(provenance.clone());
        recorder
            .command_started_in(
                "node",
                &command,
                Some(&command),
                Some(&turn.root.to_string_lossy()),
            )
            .unwrap();
        turn.wait_for_snapshots();
        if !known_bash {
            assert!(turn.record(|record| record.engram.active_turn_checks.len() == 1));
        }
        let root = turn.root.clone();
        Self::for_started(turn, root, provenance, command, native, args)
    }

    fn for_started(
        turn: EOCheckedTurn,
        root: PathBuf,
        provenance: EngramObservationProvenance,
        command: String,
        native: i64,
        args: &[&str],
    ) -> Self {
        let run = format!("test-{}", Uuid::new_v4());
        let directory = engram_git_run_directory(&root).unwrap().join(&run);
        fs::create_dir_all(&directory).unwrap();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let source_id = launcher_source_id_fixture();
        let state = if native == 0 { "passed" } else { "failed" };
        let request = json!({"runId":run,"root":root,"owner":turn.session_id,
            "started":now,"full":false,"detached":false,"sourceId":source_id,
            "stages":[{"name":"focused","command":"node","args":args}]});
        let mut stage_command = vec![json!(root.join("node.exe"))];
        stage_command.extend(args.iter().map(|arg| json!(arg)));
        let results = json!({"runId":run,"owner":turn.session_id,"started":now,"ended":now,
            "state":state,"exitCode":native,"sourceIdBefore":source_id,"sourceIdAfter":source_id,
            "stages":[{"name":"focused","state":state,"code":native,"started":now,"ended":now,
                "cwd":root,"command":stage_command,
                "tests":{"runner":"node-test","passed":u32::from(native == 0),"failed":u32::from(native != 0),"ignored":0}}]});
        let output = format!(
            "{} {run} exit={native}\nfocused: {state}\nresults: {}\n",
            if native == 0 { "PASS" } else { "FAIL" },
            directory.join("results.json").display()
        );
        Self {
            turn,
            provenance,
            command,
            directory,
            request,
            results,
            input: json!({"sourceId":source_id}),
            output,
        }
    }

    fn assert_started(&self) {
        assert_eq!(
            self.turn
                .record(|record| record.engram.active_turn_checks.len()),
            1,
            "the runtime-qualified command must start a Test observation"
        );
    }

    fn write_artifacts(&self) {
        for (name, value) in [
            ("request.json", &self.request),
            ("results.json", &self.results),
            ("input.json", &self.input),
        ] {
            fs::write(
                self.directory.join(name),
                serde_json::to_vec(value).unwrap(),
            )
            .unwrap();
        }
    }

    fn finish(&self, exit: EngramCommandExit) -> Value {
        self.write_artifacts();
        let mut recorder = self.turn.recorder();
        recorder.set_observation_provenance(self.provenance.clone());
        recorder
            .command_completed_with_exit(
                "node",
                &self.command,
                &self.output,
                if matches!(exit, EngramCommandExit::Code(n) if n != 0) {
                    CommandStatus::Error
                } else {
                    CommandStatus::Success
                },
                exit,
            )
            .unwrap();
        self.turn.wait_for_snapshots();
        let observation = self.turn.finish();
        assert_ordinary_observation_has_no_native_credit(&self.turn, &observation);
        observation
    }
}

fn one_node_test(observation: &Value, outcome: &str) {
    let checks = observation["occurrence"]["observed_checks"]
        .as_array()
        .unwrap();
    assert_eq!(checks.len(), 1, "{observation:#}");
    assert_eq!(checks[0]["check_kind"], "test");
    assert_eq!(checks[0]["observed_result"], outcome, "{observation:#}");
    assert!(
        checks[0].get("source_basis").is_none(),
        "ordinary facts carry no automatic source verification"
    );
    assert!(observation.get("verification_evidence").is_none());
    assert!(observation.get("environment_evidence").is_none());
}

fn node_diagnostic(turn: &EOCheckedTurn) -> EngramTurnCheck {
    turn.record(|record| record.engram.active_turn_checks.last().unwrap().clone())
}

fn node_summary(turn: &EOCheckedTurn) -> String {
    let check = node_diagnostic(turn);
    let end = check.end.as_ref().unwrap();
    end.build_diagnostic.as_ref().map_or_else(
        || engram_check_summary(&check.command, end.exit, &end.result_lines),
        |diagnostic| diagnostic.summary(&check.command),
    )
}

fn node_refs(turn: &EOCheckedTurn) -> Vec<String> {
    let check = node_diagnostic(turn);
    let end = check.end.as_ref().unwrap();
    engram_check_refs(&check.command, end.exit, &end.result_lines)
}

#[test]
fn gemini_sparse_end_identifies_only_its_open_linked_node_check() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start_named_for("gemini-node", Agent::Gemini);
    let root = turn.root.join(".worktrees/wt");
    let script = root.join("scripts/test-launcher.mjs");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::write(&script, "// fixture").unwrap();
    let command = format!(
        "node \"{}\" focused --input commit -- node --test fixture.test.mjs",
        engram_source_root_display(&script.to_string_lossy())
    );
    let provenance = turn.record(|record| EngramObservationProvenance::Runtime {
        token: record.runtime.runtime_token().unwrap(),
        turn_generation: record.active_turn_generation,
    });
    let mut recorder = turn.recorder();
    recorder.set_observation_provenance(provenance.clone());
    let mut calls = AcpTurnState::default();
    let (tx, _rx) = mpsc::channel();
    let frame = |turn: &EOCheckedTurn,
                 calls: &mut AcpTurnState,
                 recorder: &mut SessionRecorder,
                 update: Value| {
        handle_acp_session_update(
            &update,
            &turn.state,
            &turn.session_id,
            &tx,
            calls,
            recorder,
            AcpAgent::Gemini,
        )
        .unwrap();
    };
    frame(
        &turn,
        &mut calls,
        &mut recorder,
        json!({
            "sessionUpdate":"tool_call", "status":"in_progress", "toolCallId":"node",
            "kind":"execute", "rawInput":{"CommandLine":command}
        }),
    );
    turn.wait_for_snapshots();
    let fixture = FocusedNodeFixture::for_started(
        turn,
        root,
        provenance,
        command,
        0,
        &["--test", "fixture.test.mjs"],
    );
    fixture.assert_started();
    fixture.write_artifacts();
    let terminal = |id: &str, exit: i64| {
        json!({
            "sessionUpdate":"tool_call_update", "status":"completed", "toolCallId":id,
            "rawOutput":{"output":fixture.output, "exit_code":exit}
        })
    };
    frame(
        &fixture.turn,
        &mut calls,
        &mut recorder,
        terminal("foreign", 0),
    );
    assert!(node_diagnostic(&fixture.turn).end.is_none());
    frame(
        &fixture.turn,
        &mut calls,
        &mut recorder,
        terminal("node", 0),
    );
    fixture.turn.wait_for_snapshots();
    assert!(calls.gemini_calls.is_empty());
    frame(
        &fixture.turn,
        &mut calls,
        &mut recorder,
        terminal("node", 1),
    );
    one_node_test(&fixture.turn.finish(), "passed");
}

#[test]
fn engram_node_matched_native_pass_and_failure_record_one_test() {
    for native in [0, 1] {
        let fixture = FocusedNodeFixture::new(&format!("node-matched-{native}"), native);
        one_node_test(
            &fixture.finish(EngramCommandExit::Code(native)),
            if native == 0 { "passed" } else { "failed" },
        );
    }
}

#[test]
fn engram_node_one_call_matched_pass_and_failure_keep_native_outcome() {
    for native in [0, 1] {
        let fixture = FocusedNodeFixture::with_one_call(
            &format!("node-one-call-matched-{native}"),
            native,
            true,
        );
        one_node_test(
            &fixture.finish(EngramCommandExit::Code(native)),
            if native == 0 { "passed" } else { "failed" },
        );
    }
}

#[test]
fn engram_node_one_call_invalid_artifacts_do_not_prove_execution() {
    for native in [0, 1] {
        let mut fixture = FocusedNodeFixture::with_one_call(
            &format!("node-one-call-invalid-{native}"),
            native,
            true,
        );
        let command = engram_check_command(&fixture.command).unwrap();
        assert!(!engram_check_exit_is_the_tests(
            &command,
            EngramCommandExit::Code(1),
            &[],
        ));
        fixture.request["owner"] = json!("foreign");
        one_node_test(
            &fixture.finish(EngramCommandExit::Code(native)),
            "indeterminate",
        );
    }
}

fn assert_wrapped_unsupported_notice(cmd_wrapper: bool) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for late_description in [false, true] {
        let turn = EOCheckedTurn::start("node-wrapped-feedback", true);
        let inner = "node scripts/test-launcher.mjs focused -- node ordinary.mjs";
        let command = if cmd_wrapper {
            format!("cmd /c {inner}")
        } else {
            format!("pushd \"{}\" && {inner}", turn.root.display())
        };
        assert!(engram_check_command(&command).is_none());
        let mut recorder = turn.recorder();
        let started = if late_description {
            "node ordinary.mjs"
        } else {
            &command
        };
        recorder
            .command_started_in(
                "wrapped",
                started,
                Some(started),
                Some(&turn.root.to_string_lossy()),
            )
            .unwrap();
        if late_description {
            assert!(turn.record(|record| record.engram.pending_source_root_line.is_none()));
            recorder
                .command_described("wrapped", Some(&command), None)
                .unwrap();
        }
        let line = turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .expect("supported envelope must receive the focused notice");
        assert!(
            line.contains("ordinary.mjs") && line.contains("no Test record will follow"),
            "{line}",
        );
        assert_eq!(line, engram_unsupported_focused_line(inner).unwrap());
        assert!(
            !line.contains("cmd /c") && !line.contains("pushd"),
            "{line}"
        );
        assert!(turn.record(|record| record.engram.active_turn_checks.is_empty()));
        turn.record_mut(|record| {
            record.engram.pending_source_root_line.take();
        });
        recorder
            .command_described("wrapped", Some(&command), None)
            .unwrap();
        assert!(turn.record(|record| record.engram.pending_source_root_line.is_none()));
        recorder
            .command_completed_with_exit(
                "wrapped",
                &command,
                "",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
        recorder
            .command_started_in(
                "wrapped",
                &command,
                Some(&command),
                Some(&turn.root.to_string_lossy()),
            )
            .unwrap();
        assert!(
            turn.record(|record| record.engram.pending_source_root_line.is_some()),
            "a new wrapped command reusing a completed key receives a new notice",
        );
    }
}

#[test]
fn engram_node_cmd_unsupported_feedback_covers_start_description_and_dedup() {
    assert_wrapped_unsupported_notice(true);
}

#[test]
fn engram_node_pushd_unsupported_feedback_covers_start_description_and_dedup() {
    assert_wrapped_unsupported_notice(false);
}

#[test]
fn engram_node_notice_normalization_never_admits_arbitrary_shell_forms() {
    let inner = "node scripts/test-launcher.mjs focused -- node ordinary.mjs";
    for command in [
        format!("cmd /c {inner}"),
        format!("bash -lc '{inner}'"),
        format!("pwsh -Command '{inner}'"),
    ] {
        assert!(engram_check_command(&command).is_none());
        assert!(
            engram_unsupported_focused_line(&command).is_some(),
            "{command}"
        );
    }
    let root = env!("CARGO_MANIFEST_DIR");
    for command in [
        format!("pushd \"{root}\" && {NODE_TEST}"),
        format!("pushd \"{root}\" && node scripts/test-launcher.mjs focused -- cargo build"),
        format!("cmd /c {NODE_TEST}"),
        "cmd /c node ordinary.mjs".to_owned(),
        format!("cmd /k {inner}"),
        format!("cmd /c cd other && {inner}"),
        format!("pushd \"{root}\"; {inner}"),
        format!("pushd \"{root}\" && cmd /c {inner}"),
        format!("pushd \"{root}/../other\" && {inner}"),
        format!("{inner} | other"),
        format!("{inner}\nnode ordinary.mjs"),
    ] {
        assert!(
            engram_unsupported_focused_line(&command).is_none(),
            "{command}"
        );
    }
}

#[test]
fn engram_node_invalid_artifacts_cannot_be_rescued_by_summary_or_counts() {
    let timings = FixtureTimings::start("node_invalid_artifacts");
    type Change = fn(&mut FocusedNodeFixture);
    let cases: &[(&str, Change)] = &[
        ("owner", |f| f.request["owner"] = json!("foreign")),
        ("result-owner", |f| f.results["owner"] = json!("foreign")),
        ("request-root", |f| {
            f.request["root"] = json!(f.turn.root.join("other"))
        }),
        ("argv", |f| {
            f.results["stages"][0]["command"][2] = json!("--help")
        }),
        ("source-input", |f| {
            f.results["sourceIdAfter"]["tree"] = json!("c".repeat(40))
        }),
        ("stale", |f| {
            f.request["started"] = json!("2000-01-01T00:00:00.000Z")
        }),
        ("unrun", |f| {
            f.results["stages"][0]["state"] = json!("unrun")
        }),
        ("detached", |f| f.request["detached"] = json!(true)),
        ("error", |f| f.results["error"] = json!("spawn failed")),
        ("signal", |f| {
            f.results["stages"][0]["signal"] = json!("SIGINT")
        }),
        ("missing-counts", |f| {
            f.results["stages"][0]["tests"] = Value::Null
        }),
        ("wrong-runner", |f| {
            f.results["stages"][0]["tests"]["runner"] = json!("cargo-libtest")
        }),
        ("zero", |f| {
            f.results["stages"][0]["tests"]["passed"] = json!(0)
        }),
        ("fractional", |f| {
            f.results["stages"][0]["tests"]["passed"] = json!(1.5)
        }),
        ("failed-with-zero-exit", |f| {
            f.results["stages"][0]["tests"]["failed"] = json!(1)
        }),
        ("summary-run", |f| {
            f.output = f.output.replace("PASS test-", "PASS wrong-")
        }),
    ];
    for (label, change) in cases {
        timings.phase("fixture_setup");
        let mut fixture = FocusedNodeFixture::new(&format!("node-invalid-{label}"), 0);
        timings.phase("case_operations");
        change(&mut fixture);
        fixture
            .output
            .push_str("tests: passed=20 failed=0 ignored=0\n");
        one_node_test(&fixture.finish(EngramCommandExit::Code(0)), "indeterminate");
        timings.phase("scope_cleanup");
    }
    for exit in [
        EngramCommandExit::Unknown,
        EngramCommandExit::NotFinished,
        EngramCommandExit::Code(1),
    ] {
        timings.phase("fixture_setup");
        let fixture = FocusedNodeFixture::new("node-no-terminal", 0);
        timings.phase("case_operations");
        let observation = fixture.finish(exit);
        if exit == EngramCommandExit::NotFinished {
            assert!(observation.get("verification_evidence").is_none());
            one_node_test(&observation, "indeterminate");
            assert!(
                observation["occurrence"]["observed_checks"][0]
                    .get("finished_at")
                    .is_none(),
                "a launch acknowledgment is not a completed test"
            );
        } else {
            one_node_test(&observation, "indeterminate");
        }
        timings.phase("scope_cleanup");
    }
}

/// A launcher whose records lack TermAl's provenance fields (another
/// repository's launcher, for one) is refused, but truthfully: the observed
/// native exit is kept in the summary, the guard that rejected is named, and
/// the exit stays ineligible as a reference, so no credit follows.
#[test]
fn engram_node_records_without_provenance_fields_are_refused_with_the_native_exit() {
    type Change = fn(&mut FocusedNodeFixture);
    fn drop_detached(f: &mut FocusedNodeFixture) {
        f.request.as_object_mut().unwrap().remove("detached");
    }
    fn drop_runner(f: &mut FocusedNodeFixture) {
        let tests = &mut f.results["stages"][0]["tests"];
        tests.as_object_mut().unwrap().remove("runner");
        tests["runners"] = json!(1);
    }
    fn drop_stage_cwd(f: &mut FocusedNodeFixture) {
        f.results["stages"][0]
            .as_object_mut()
            .unwrap()
            .remove("cwd");
    }
    let cases: &[(&str, &str, Change)] = &[
        ("no-detached", "detached", drop_detached),
        ("no-runner", "runner", drop_runner),
        // Both missing, as another launcher writes them: the first guard.
        ("foreign-launcher", "detached", |f| {
            drop_detached(f);
            drop_runner(f);
        }),
        // Both fields present and the other launcher's extra keys, but no
        // stage `cwd`: what that launcher writes once it adds the two.
        ("foreign-launcher-with-fields", "cwd", |f| {
            drop_stage_cwd(f);
            let tests = &mut f.results["stages"][0]["tests"];
            for (key, value) in [
                ("executed", 1),
                ("runners", 1),
                ("filteredOut", 0),
                ("failures", 0),
            ] {
                tests[key] = json!(value);
            }
            f.results["stages"][0]["diagnostics"] = json!({"text": "", "truncated": false});
            f.request["stages"][0]["kind"] = json!("test");
            f.request["requiredBinaryEnv"] = json!([]);
        }),
        ("no-stage-cwd", "cwd", drop_stage_cwd),
    ];
    for (label, guard, change) in cases {
        for native in [0, 1] {
            let mut fixture =
                FocusedNodeFixture::new(&format!("node-provenance-{label}-{native}"), native);
            change(&mut fixture);
            assert_truthful_refusal(
                &fixture.turn,
                &fixture.finish(EngramCommandExit::Code(native)),
                native,
                guard,
            );
        }
    }
}

/// An actual pipeline can mask the test's exit. Even with complete launcher
/// provenance and a quoted alternation, the run is refused with its cause.
#[test]
fn engram_node_compound_command_is_refused_with_the_native_exit() {
    let test = "node scripts/test-launcher.mjs focused -- node --test --test-name-pattern=\"a|b\" fixture.test.mjs | cat";
    let args = ["--test", "--test-name-pattern=a|b", "fixture.test.mjs"];
    for native in [0, 1] {
        let fixture = FocusedNodeFixture::with_test(
            &format!("node-compound-{native}"),
            native,
            false,
            test,
            &args,
        );
        assert!(!engram_check_command(&fixture.command).unwrap().simple);
        assert_truthful_refusal(
            &fixture.turn,
            &fixture.finish(EngramCommandExit::Code(native)),
            native,
            "compound command",
        );
    }
}

/// One unknown Test whose summary keeps `native` and names `guard`, and whose
/// exit is not an eligible reference.
fn assert_truthful_refusal(turn: &EOCheckedTurn, observation: &Value, native: i64, guard: &str) {
    one_node_test(observation, "indeterminate");
    let text = node_summary(turn);
    assert!(
        text.contains(&format!("observed native exit {native}")),
        "the refusal must keep the native exit: {text}"
    );
    assert!(
        text.contains(&format!("{guard} validation rejected")),
        "the refusal must name the {guard} guard: {text}"
    );
    assert!(!text.contains("without an exit status"), "{text}");
    assert!(text.len() <= ENGRAM_CHECK_SUMMARY_MAX_BYTES, "{text}");
    assert!(
        !node_refs(turn).contains(&format!("exit:{native}")),
        "a refused run's exit is not eligible evidence: {observation:#}"
    );
}

#[test]
fn engram_node_scoped_fixture_placement_restores_after_unwind() {
    let before = TEST_TEMP_ROOT_DIRECTORY.with(|slot| slot.borrow().clone());
    let _ = std::panic::catch_unwind(|| {
        let _scope = TestTempRootDirectoryScope::repository_local();
        let root = TestTempRoot::create("termal-node-placement");
        assert!(
            root.path()
                .starts_with(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".tmp"))
        );
        panic!("exercise restoration");
    });
    assert_eq!(
        TEST_TEMP_ROOT_DIRECTORY.with(|slot| slot.borrow().clone()),
        before
    );
}

#[test]
fn engram_node_unsupported_notice_is_deduplicated_across_start_and_description() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start("node-feedback-dedup", true);
    let command = "node scripts/test-launcher.mjs focused -- node ordinary.mjs";
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            "unsupported",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert!(turn.record(|record| record.engram.pending_source_root_line.is_some()));
    turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    recorder
        .command_started_in(
            "unsupported",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    recorder
        .command_described("unsupported", Some(command), None)
        .unwrap();
    assert_eq!(
        turn.record(|record| record.engram.pending_source_root_line.clone()),
        None
    );
    assert!(turn.record(|record| record.engram.active_turn_checks.is_empty()));
    recorder
        .command_completed_with_exit(
            "unsupported",
            command,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    recorder
        .command_started_in(
            "unsupported",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert!(
        turn.record(|record| record.engram.pending_source_root_line.is_some()),
        "a genuinely new command reusing the key still receives its own notice"
    );
}

#[test]
fn engram_node_changed_source_and_stale_owner_do_not_acquire_verification() {
    let fixture = FocusedNodeFixture::new("node-source-changed", 0);
    fixture.turn.change_readme("changed during Node tests\n");
    let observation = fixture.finish(EngramCommandExit::Code(0));
    let check = node_diagnostic(&fixture.turn);
    let start = check
        .start_basis
        .wait_until(std::time::Instant::now() + DEADLOCK_GUARD)
        .unwrap()
        .unwrap();
    let end = check
        .end
        .as_ref()
        .unwrap()
        .end_basis
        .wait_until(std::time::Instant::now() + DEADLOCK_GUARD)
        .unwrap()
        .unwrap();
    assert_ne!(start.source_id, end.source_id);
    assert!(observation.get("verification_evidence").is_none());
    assert!(
        observation["occurrence"]["observed_checks"][0]
            .get("source_basis")
            .is_none()
    );

    let mut fixture = FocusedNodeFixture::new("node-stale-owner", 0);
    fixture.provenance = fixture
        .turn
        .record(|record| EngramObservationProvenance::Runtime {
            token: record.runtime.runtime_token().unwrap(),
            turn_generation: record.active_turn_generation.saturating_add(1),
        });
    let observation = fixture.finish(EngramCommandExit::Code(0));
    one_node_test(&observation, "indeterminate");
    assert!(
        observation["occurrence"]["observed_checks"][0]
            .get("finished_at")
            .is_none(),
        "a frame for another generation cannot supply this invocation's terminal"
    );
}

#[test]
fn engram_node_no_claim_starts_no_test_and_stale_feedback_is_suppressed() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start("node-unclaimed", false);
    turn.recorder()
        .command_started_in(
            "node",
            NODE_TEST,
            Some(NODE_TEST),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert!(turn.record(|record| record.engram.active_turn_checks.is_empty()));
    let turn = EOCheckedTurn::start("node-stale-feedback", true);
    let mut recorder = turn.recorder();
    let provenance = turn.record(|record| {
        EngramObservationProvenance::Claude(ClaudeObservationProvenance {
            token: record
                .runtime
                .runtime_token()
                .expect("matching fixture runtime"),
            origin: ClaudeWorkOrigin::Attempt {
                turn_generation: record.active_turn_generation,
            },
        })
    });
    recorder.set_observation_provenance(provenance.clone());
    let command = "node scripts/test-launcher.mjs focused -- node ordinary.mjs";
    assert_eq!(
        turn.record(|record| claude_observation_disposition(record, &provenance)),
        ClaudeObservationDisposition::Current
    );
    recorder
        .command_started_in(
            "current",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert!(
        turn.record(|record| record.engram.pending_source_root_line.is_some()),
        "matching captured token/attempt must actually deliver its notice"
    );
    turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
        record.active_turn_generation += 1;
    });
    assert_eq!(
        turn.record(|record| claude_observation_disposition(record, &provenance)),
        ClaudeObservationDisposition::Foreign
    );
    recorder
        .command_started_in(
            "stale",
            command,
            Some(command),
            Some(&turn.root.to_string_lossy()),
        )
        .unwrap();
    assert_eq!(
        turn.record(|record| record.engram.pending_source_root_line.clone()),
        None
    );
}

#[path = "engram_focused_node_force_exit.rs"]
mod force_exit;
