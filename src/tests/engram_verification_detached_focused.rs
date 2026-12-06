use super::*;

#[test]
fn detached_cargo_settles_only_the_registered_worker_result() {
    for (option, disk_input, disk_detached, matching_args, worker_exit, associated) in [
        ("--input commit", "commit", true, true, 0, true),
        ("", "commit", true, true, 101, true),
        ("", "plain", true, true, 0, false),
        ("--input plain", "plain", true, true, 0, false),
        ("--input commit", "commit", false, true, 0, false),
        ("--input commit", "commit", true, false, 0, false),
        ("--detach", "commit", true, true, 0, false),
    ] {
        let outcome = if worker_exit == 0 { "passed" } else { "failed" };
        let fixture = RunFixture::new("detached-focused-settlement");
        let (session, _) = engram_session(&fixture, false);
        let (runtime, _rx) = test_codex_runtime_handle("detached-focused");
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
            inner.sessions[index].engram.work_binding = Some(binding());
        }
        let provenance = EngramObservationProvenance::Ambient;
        let key = "original-provider-command";
        // The displayed command is capped at 512 bytes. The last character
        // of a real test selector still belongs to the worker request.
        let prefix = "a".repeat(600);
        let command = format!(
            "node scripts/test-launcher.mjs focused {option} --detach --notify coordinator -- cargo test --lib {prefix}x"
        );
        let command = command.as_str();
        assert!(engram_check_command(command).is_none());
        fixture.state.note_engram_command_started(
            &session,
            &provenance,
            key,
            Some(command),
            Some(&test_run_display_path(&fixture.root)),
        );

        let selector = format!("{prefix}{}", if matching_args { 'x' } else { 'y' });
        let argv = ["cargo", "test", "--lib", selector.as_str()];
        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!(disk_input);
        request["detached"] = json!(disk_detached);
        request["stages"] = json!([{"name":"focused","command":"cargo","args": &argv[1..]}]);
        let mut results = commit_results();
        results["state"] = json!(outcome);
        results["exitCode"] = json!(worker_exit);
        results["started"] = json!(started);
        results["ended"] = json!(test_run_timestamp());
        let mut worker = stage("focused", outcome, worker_exit, &argv, 0);
        worker["started"] = results["started"].clone();
        worker["ended"] = results["ended"].clone();
        worker["tests"] = json!({"runner":"cargo-libtest","passed":20,"failed":i32::from(worker_exit != 0),"ignored":0});
        results["stages"] = json!([worker]);
        results["input"]["eligible"] = json!(worker_exit == 0);
        let mut run = record_run(
            &fixture,
            &format!("test-{}", Uuid::new_v4()),
            request,
            results,
        );
        initiated_by(&mut run, &session);
        run.registration.started_at = Some(started.clone());
        run.registration.registered_at = started;
        run.registration.detached = Some(disk_detached);
        run.registration.preset = TestRunPreset::Focused;
        run.registration.stage_names = vec!["focused".to_owned()];
        register(&fixture, &[&run]);

        let directory = test_run_display_path(&run.run_dir);
        fixture.state.note_engram_command_finished(
            &session,
            &provenance,
            key,
            command,
            &format!("RUN {directory}\nCANCEL_KEY fixture\nDetached focused launch. See the run summary.\nSTARTED {directory}\npid=42 completion=mailbox:coordinator"),
            Some(EngramCommandExit::Code(0)),
        );
        let execution = {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| row.evidence.is_empty())
            );
            inner
                .test_run_observations
                .values()
                .find(|row| engram_verification_record_row_matches(row, &run.registration))
                .map(|row| row.execution_id.clone())
        };
        assert_eq!(
            execution.is_some(),
            associated,
            "{option}, disk={disk_input}/{disk_detached}, args={matching_args}"
        );
        if disk_input == "plain" {
            continue;
        }
        let frozen = ready(&run.registration);
        assert_eq!(frozen.record["checks"][0]["outcome"], outcome);
        let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
            "operation": PRODUCER, "producer": PRODUCER, "run_outcome": outcome,
            "verifications": [{"stage":"focused", "record_id":record_id(0)}],
        }))
        .unwrap();
        let settle = || {
            fixture.state.complete_engram_verification_record(
                &run.registration,
                &frozen.body,
                &receipt,
            )
        };
        if let Some(execution) = execution {
            assert_eq!(settle(), EngramVerificationRecordSettlement::Settled);
            settle();
            assert_eq!(row_records(&fixture, &execution), [Some(record_id(0))]);
        } else {
            assert!(matches!(
                settle(),
                EngramVerificationRecordSettlement::Unassociated { .. }
            ));
        }
    }
}

fn attach_shared_codex_turn(
    fixture: &RunFixture,
    session: &str,
    runtime_id: &str,
    thread: &str,
    turn_id: &str,
) -> (
    SharedCodexRuntime,
    mpsc::Receiver<CodexRuntimeCommand>,
    CodexPendingRequestMap,
) {
    let (runtime, rx, process) = test_shared_codex_runtime(runtime_id);
    let generation = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(session).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: session.to_owned(),
            }),
        });
        inner.sessions[index].session.status = SessionStatus::Active;
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].engram.work_binding = Some(binding());
        inner.sessions[index].active_turn_generation
    };
    runtime.sessions.lock().unwrap().insert(
        session.to_owned(),
        SharedCodexSessionState {
            thread_id: Some(thread.to_owned()),
            turn_id: Some(turn_id.to_owned()),
            turn_started: true,
            active_turn_generation: Some(generation),
            ..SharedCodexSessionState::default()
        },
    );
    runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.to_owned(), session.to_owned());
    (runtime, rx, Arc::new(Mutex::new(HashMap::new())))
}

#[test]
fn detached_focused_env_prefix_recognition_fails_closed_for_unsafe_wrappers_and_dialects() {
    let bash_env = "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/cargo-target TMPDIR=/tmp/run-tmp node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --all-features --lib -- --exact --nocapture filter_a filter_b'";
    let recognized =
        engram_observed_focused_launch(bash_env, &EngramObservationProvenance::Ambient)
            .expect("safe POSIX CARGO_TARGET_DIR/TMPDIR prefix is recognized");
    assert_eq!(recognized.program, "node");
    assert_eq!(recognized.argv[0], "node");
    assert_eq!(recognized.argv[1], "scripts/test-launcher.mjs");
    assert_eq!(recognized.argv[2], "focused");
    assert!(
        engram_check_command(bash_env).is_none(),
        "detached launch never qualifies as a foreground turn check"
    );

    let other_target = "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/other-target TMPDIR=/tmp/run-tmp node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --all-features --lib -- --exact --nocapture filter_a filter_b'";
    let other_recognized =
        engram_observed_focused_launch(other_target, &EngramObservationProvenance::Ambient)
            .expect("distinct CARGO_TARGET_DIR prefix is recognized");
    assert_ne!(
        EngramHost::check_fingerprint(&recognized),
        EngramHost::check_fingerprint(&other_recognized),
        "distinct env prefixes keep distinct command fingerprints"
    );

    let quoted_value = "/bin/zsh -lc 'CARGO_TARGET_DIR=\"/tmp/my target\" TMPDIR=/tmp/x TMP=/tmp/y TEMP=/tmp/z node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'";
    assert!(
        engram_observed_focused_launch(quoted_value, &EngramObservationProvenance::Ambient)
            .is_some(),
        "quoted path values with unquoted safe names are accepted in POSIX shell"
    );

    let claude_dir = if cfg!(windows) { "C:\\repo" } else { "/repo" };
    let claude_one_call = format!(
        "pushd \"{claude_dir}\" && CARGO_TARGET_DIR=/tmp/t TMPDIR=/tmp/x node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib"
    );
    assert!(
        engram_observed_focused_launch(
            &claude_one_call,
            &EngramObservationProvenance::Claude(ClaudeObservationProvenance {
                token: RuntimeToken::Claude("claude-test".to_owned()),
                origin: ClaudeWorkOrigin::Unattributed,
            }),
        )
        .is_some(),
        "Claude Bash one-call form admits safe POSIX env prefixes"
    );

    for rejected in [
        "/bin/zsh -lc 'PATH=/tmp/evil node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'NODE_OPTIONS=--require=/tmp/x.js node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'LD_PRELOAD=/tmp/x.so node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'DYLD_INSERT_LIBRARIES=/tmp/x.dylib node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'TERMAL_SESSION_ID=other node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'ENGRAM_DB=/tmp/x node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'RUSTFLAGS=-Copt-level=0 node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc \"'CARGO_TARGET_DIR=/tmp/t' node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib\"",
        "/bin/zsh -lc 'CARGO_TARGET_DIR=\"\" node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'TMPDIR=/tmp/a TMPDIR=/tmp/b node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'CARGO_TARGET_DIR=//host/share node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "pwsh -Command 'CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "cmd /c CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib",
        "/bin/zsh -lc 'env CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach -- cargo test --lib'",
        "/bin/zsh -lc 'python3 -c \"print(1)\"'",
        // Foreground focused runs do not loosen turn-check recognition.
        "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit -- cargo test --lib'",
    ] {
        assert!(
            engram_observed_focused_launch(rejected, &EngramObservationProvenance::Ambient)
                .is_none(),
            "must fail closed for launch-only recognition: {rejected}"
        );
        assert!(
            engram_check_command(rejected).is_none(),
            "must fail closed for foreground recognition: {rejected}"
        );
    }
}

fn setup_named_root_for_real_registration(
    fixture: &RunFixture,
    session: &str,
) -> Arc<ScriptedEngramControlTransport> {
    let transport = Arc::new(ScriptedEngramControlTransport::default());
    let control_binding = binding();
    transport.set_current_work_binding(Some(control_binding.clone()));
    transport.enable_named_roots(session, &control_binding);
    {
        let mut roots = transport.named_roots.lock().unwrap();
        let roots = roots.as_mut().unwrap();
        roots.project_id = Some(store().project_id);
        roots.work_session_read_reply = Some(Ok(json!({
            "project_id": store().project_id,
            "session_id": session,
            "work_session": true,
            "capabilities": ["host_work_v1"],
        })));
    }
    transport.replace_held_claims([Ok(EngramHeldClaims {
        items: vec![EngramHeldClaim {
            work_id: control_binding.work_id.clone(),
            short_ref: "w-detached".to_owned(),
            claim_id: control_binding.claim_id.clone(),
            claim_fence: control_binding.claim_fence,
            focused: true,
            control_binding: Some(control_binding.clone()),
        }],
        omitted: 0,
    })]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    fixture
        .state
        .name_engram_source_root(
            session,
            EngramSourceRootRequest {
                work: "w-detached".to_owned(),
                path: Some(Some(test_run_display_path(&fixture.root))),
            },
        )
        .expect("named source root binds through production naming path");
    transport
}

fn register_bound_committed_run_via_api(
    fixture: &RunFixture,
    session: &str,
    run_id: &str,
    mut request: Value,
    results: Value,
) -> (PathBuf, TestRunRegistration) {
    let run_dir = fixture.root.join(".git/review-runs").join(run_id);
    fs::create_dir_all(&run_dir).unwrap();
    request["runId"] = json!(run_id);
    request["creatorPid"] = json!(std::process::id());
    let mut results = results;
    results["runId"] = json!(run_id);
    fs::write(
        run_dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    fs::write(
        run_dir.join("results.json"),
        serde_json::to_vec(&results).unwrap(),
    )
    .unwrap();
    let response = fixture
        .state
        .register_test_run(
            session,
            RegisterTestRunRequest {
                run_id: run_id.to_owned(),
                run_directory: test_run_display_path(&run_dir),
            },
        )
        .expect("committed-input detached run registers through production acknowledgement path");
    assert!(response.registered);
    let (registration, tracked_in_turn) = {
        let inner = fixture.state.inner.lock().unwrap();
        let registration = inner
            .test_run_registrations
            .get(run_id)
            .cloned()
            .expect("registration stored by register_test_run");
        let index = inner.find_session_index(session).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .turn_registered_bound_runs
            .iter()
            .any(|id| id == run_id);
        (registration, tracked)
    };
    assert!(
        engram_verification_record_registration_bound(&registration),
        "real registration must bind through named root"
    );
    assert!(
        tracked_in_turn,
        "real registration acknowledgement must track bound run in turn_registered_bound_runs"
    );
    (run_dir, registration)
}

fn system_transcript_texts(fixture: &RunFixture, session: &str) -> Vec<String> {
    let inner = fixture.state.inner.lock().unwrap();
    let index = inner.find_session_index(session).unwrap();
    inner.sessions[index]
        .session
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Text {
                author: Author::System,
                text,
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn detached_focused_env_prefix_and_bare_codex_settle_pass_and_fail_across_started_timings() {
    let inner_argv = [
        "cargo",
        "test",
        "--all-features",
        "--lib",
        "--",
        "--exact",
        "--nocapture",
        "filter_alpha",
        "filter_beta",
    ];
    let inner_str = inner_argv.join(" ");
    for (label, prefix, via_write_stdin, worker_exit) in [
        ("bare-initial-pass", "", false, 0),
        (
            "env-initial-pass",
            "CARGO_TARGET_DIR=/tmp/cargo-target TMPDIR=/tmp/run-tmp ",
            false,
            0,
        ),
        (
            "env-write-stdin-fail",
            "CARGO_TARGET_DIR=/tmp/cargo-target TMPDIR=/tmp/run-tmp ",
            true,
            101,
        ),
        ("bare-write-stdin-fail", "", true, 101),
    ] {
        let outcome = if worker_exit == 0 { "passed" } else { "failed" };
        let fixture = RunFixture::new(label);
        let (session, _) = engram_session(&fixture, false);
        let _transport = setup_named_root_for_real_registration(&fixture, &session);
        let thread = format!("thread-{label}");
        let turn_id = format!("turn-{label}");
        let (runtime, _rx, pending) =
            attach_shared_codex_turn(&fixture, &session, label, &thread, &turn_id);
        let dispatch = |message: Value| {
            handle_shared_codex_app_server_message(
                &message,
                &fixture.state,
                &runtime.runtime_id,
                &pending,
                &runtime.sessions,
                &runtime.thread_sessions,
                &runtime.input_tx,
            )
            .unwrap();
        };

        let cwd = test_run_display_path(&fixture.root);
        let command = format!(
            "/bin/zsh -lc '{prefix}node scripts/test-launcher.mjs focused --input commit --detach --notify session-coordinator -- {inner_str}'"
        );
        let item_id = format!("call-{label}");
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": item_id,
                    "cwd": cwd,
                    "command": command,
                    "status": "inProgress"
                }
            }
        }));

        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!("commit");
        request["detached"] = json!(true);
        request["stages"] =
            json!([{"name": "focused", "command": "cargo", "args": &inner_argv[1..]}]);
        let mut results = commit_results();
        results["state"] = json!("running");
        results["exitCode"] = Value::Null;
        results["started"] = json!(started);
        results["ended"] = Value::Null;
        results["stages"] = json!([{
            "name": "focused",
            "state": "running",
            "exitCode": null,
            "started": started,
            "ended": null,
            "command": "cargo",
            "args": &inner_argv[1..],
        }]);
        let run_id = format!("test-{}", Uuid::new_v4());
        let (run_dir, registration) =
            register_bound_committed_run_via_api(&fixture, &session, &run_id, request, results);

        let directory = test_run_display_path(&run_dir);
        let started_output = format!(
            "TRACKED {}\nSTARTED {directory}\npid=4242\n",
            registration.run_id
        );
        let terminal_output = if via_write_stdin {
            // Reproduces Codex exec_command yielding first, then write_stdin
            // delivering STARTED exclusively via outputDelta; terminal
            // aggregatedOutput omits STARTED so the test proves streamed capture.
            dispatch(json!({
                "method": "item/commandExecution/terminalInteraction",
                "params": {
                    "threadId": thread,
                    "turnId": turn_id,
                    "itemId": item_id,
                    "stdin": ""
                }
            }));
            dispatch(json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": thread,
                    "turnId": turn_id,
                    "itemId": item_id,
                    "delta": started_output
                }
            }));
            "detached launcher exited after streaming start\n".to_owned()
        } else {
            started_output
        };
        dispatch(json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": item_id,
                    "cwd": cwd,
                    "command": command,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": terminal_output
                }
            }
        }));

        // Registering a durable wait right after STARTED sees zero false-positive
        // unassociated notices because the original invocation already bound the run.
        let wait_response = fixture
            .state
            .create_test_run_wait_with(
                &session,
                CreateTestRunWaitRequest {
                    run_ids: vec![registration.run_id.clone()],
                    mode: TestRunWaitMode::All,
                    title: Some(format!("Wait {label}")),
                },
                &|| {},
            )
            .expect("test run wait registers");
        assert!(
            wait_response.notices.is_empty(),
            "{label}: direct launch must emit no unassociated wait notice: {:?}",
            wait_response.notices
        );

        let system_notices = system_transcript_texts(&fixture, &session);
        assert!(
            system_notices.iter().all(|text| !text
                .contains("cannot earn host verification credit")
                && !text.contains("already unassociated")),
            "{label}: direct launch must emit no unassociated transcript message: {system_notices:?}"
        );

        let (execution, pending_notice) = {
            let inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| row.evidence.is_empty()),
                "{label}: launcher exit 0 alone never grants a passing Test"
            );
            let execution = inner
                .test_run_observations
                .values()
                .find(|row| engram_verification_record_row_matches(row, &registration))
                .map(|row| row.execution_id.clone());
            let notice = inner.sessions[index]
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default();
            (execution, notice)
        };
        let execution = execution.unwrap_or_else(|| {
            panic!("{label}: STARTED run directory must bind to original launch observation")
        });
        assert!(
            !pending_notice.contains("cannot earn host verification credit")
                && !pending_notice.contains("already unassociated"),
            "{label}: direct launch must emit no unassociated pending line: {pending_notice}"
        );

        // Now write the worker's terminal result (PASS 0 or FAIL 101) and settle once.
        let mut final_results = commit_results();
        final_results["runId"] = json!(registration.run_id);
        final_results["state"] = json!(outcome);
        final_results["exitCode"] = json!(worker_exit);
        final_results["started"] = json!(started);
        let stage_started = test_run_timestamp();
        let stage_ended = test_run_timestamp();
        final_results["ended"] = json!(stage_ended);
        let mut worker = stage("focused", outcome, worker_exit, &inner_argv, 0);
        worker["started"] = json!(stage_started);
        worker["ended"] = json!(stage_ended);
        worker["tests"] = json!({
            "runner": "cargo-libtest",
            "passed": if worker_exit == 0 { 2 } else { 1 },
            "failed": i32::from(worker_exit != 0),
            "ignored": 0
        });
        final_results["stages"] = json!([worker]);
        final_results["input"]["eligible"] = json!(worker_exit == 0);
        fs::write(
            run_dir.join("results.json"),
            serde_json::to_vec(&final_results).unwrap(),
        )
        .unwrap();

        let frozen = ready(&registration);
        assert_eq!(frozen.record["checks"][0]["outcome"], outcome);
        let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
            "operation": PRODUCER,
            "producer": PRODUCER,
            "run_outcome": outcome,
            "verifications": [{"stage": "focused", "record_id": record_id(0)}],
        }))
        .unwrap();
        assert_eq!(
            fixture.state.complete_engram_verification_record(
                &registration,
                &frozen.body,
                &receipt
            ),
            EngramVerificationRecordSettlement::Settled,
            "{label}: worker result settles once"
        );
        // Settling again is idempotent and keeps a single record.
        fixture
            .state
            .complete_engram_verification_record(&registration, &frozen.body, &receipt);
        assert_eq!(row_records(&fixture, &execution), [Some(record_id(0))]);
    }
}

#[test]
fn unsupported_python_wrapper_stays_unassociated_and_surfaces_early_launch_and_wait_notices() {
    let fixture = RunFixture::new("python-wrapper-unassociated-notices");
    let (session, _) = engram_session(&fixture, false);
    let _transport = setup_named_root_for_real_registration(&fixture, &session);
    let thread = "thread-python-wrapper";
    let turn_id = "turn-python-wrapper";
    let (runtime, _rx, pending) =
        attach_shared_codex_turn(&fixture, &session, "python-wrapper", thread, turn_id);
    let dispatch = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &fixture.state,
            &runtime.runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .unwrap();
    };

    let cwd = test_run_display_path(&fixture.root);
    let wrapper_command = "/bin/zsh -lc 'python3 -c \"import subprocess; subprocess.run([\\\"node\\\", \\\"scripts/test-launcher.mjs\\\"])\"'";
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread,
            "turnId": turn_id,
            "item": {
                "type": "commandExecution",
                "id": "call-python-wrapper",
                "cwd": cwd,
                "command": wrapper_command,
                "status": "inProgress"
            }
        }
    }));

    let inner_argv = [
        "cargo",
        "test",
        "--all-features",
        "--lib",
        "--",
        "--exact",
        "t1",
    ];
    let started = test_run_timestamp();
    let mut request = commit_request(&fixture.root);
    request["owner"] = json!(session);
    request["started"] = json!(started);
    request["full"] = json!(false);
    request["input"] = json!("commit");
    request["detached"] = json!(true);
    request["stages"] = json!([{"name": "focused", "command": "cargo", "args": &inner_argv[1..]}]);
    let mut running_results = commit_results();
    running_results["state"] = json!("running");
    running_results["exitCode"] = Value::Null;
    running_results["started"] = json!(started);
    running_results["ended"] = Value::Null;
    running_results["stages"] = json!([{
        "name": "focused",
        "state": "running",
        "exitCode": null,
        "started": started,
        "ended": null,
        "command": "cargo",
        "args": &inner_argv[1..],
    }]);
    let run_id = format!("test-{}", Uuid::new_v4());
    let (run_dir, registration) =
        register_bound_committed_run_via_api(&fixture, &session, &run_id, request, running_results);

    let directory = test_run_display_path(&run_dir);
    let wrapper_output = format!(
        "TRACKED {}\nSTARTED {directory}\npid=9999\n",
        registration.run_id
    );
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread,
            "turnId": turn_id,
            "item": {
                "type": "commandExecution",
                "id": "call-python-wrapper",
                "cwd": cwd,
                "command": wrapper_command,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": wrapper_output
            }
        }
    }));

    // Arbitrary printed STARTED text from an unsupported Python wrapper must NEVER bind.
    // The active transcript immediately receives a System notice at command exit,
    // and the next-prompt pending line carries the same registration-vs-credit notice.
    let transcript_notices = system_transcript_texts(&fixture, &session);
    assert_eq!(
        transcript_notices
            .iter()
            .filter(|text| {
                text.contains(&registration.run_id)
                    && text.contains("Registration tracks the run")
                    && text.contains("cannot earn host verification credit")
                    && !text.contains("unassociated")
            })
            .count(),
        1,
        "expected immediate transcript System notice at wrapped command exit: {transcript_notices:?}"
    );
    let notice_after_exit = {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .test_run_observations
                .values()
                .all(|row| !engram_verification_record_row_matches(row, &registration)),
            "arbitrary printed STARTED from Python wrapper must never bind"
        );
        let index = inner.find_session_index(&session).unwrap();
        inner.sessions[index]
            .engram
            .pending_source_root_line
            .clone()
            .unwrap_or_default()
    };
    let notice_line = notice_after_exit
        .lines()
        .find(|line| line.contains(&registration.run_id))
        .unwrap_or_else(|| {
            panic!("expected immediate completion notice for run: {notice_after_exit}")
        });
    assert!(
        notice_line.contains("Registration tracks the run")
            && notice_line.contains("cannot earn host verification credit")
            && !notice_line.contains("unassociated"),
        "expected immediate completion notice distinguishing registration from credit: {notice_line}"
    );

    // Calling termal_resume_after_test_runs surfaces an immediate early notice too.
    let wait_response = fixture
        .state
        .create_test_run_wait_with(
            &session,
            CreateTestRunWaitRequest {
                run_ids: vec![registration.run_id.clone()],
                mode: TestRunWaitMode::All,
                title: Some("Wait python wrapper".to_owned()),
            },
            &|| {},
        )
        .expect("wait registers even for unassociated run");
    assert_eq!(
        wait_response.notices.len(),
        1,
        "{:?}",
        wait_response.notices
    );
    assert!(
        wait_response.notices[0].contains(&registration.run_id)
            && wait_response.notices[0].contains("Registration tracks the run")
            && wait_response.notices[0].contains("cannot earn host verification credit")
            && !wait_response.notices[0].contains("will settle as unassociated"),
        "unexpected wait notice: {:?}",
        wait_response.notices
    );

    // A subsequent unrelated command does not repeat the once-per-run notice.
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread,
            "turnId": turn_id,
            "item": {
                "type": "commandExecution",
                "id": "call-git-status",
                "cwd": cwd,
                "command": "git status",
                "status": "inProgress"
            }
        }
    }));
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread,
            "turnId": turn_id,
            "item": {
                "type": "commandExecution",
                "id": "call-git-status",
                "cwd": cwd,
                "command": "git status",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": ""
            }
        }
    }));
    assert_eq!(
        system_transcript_texts(&fixture, &session)
            .iter()
            .filter(|text| text.contains(&registration.run_id))
            .count(),
        1,
        "transcript unassociated notice must fire at most once per run"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        let pending_lines = inner.sessions[index]
            .engram
            .pending_source_root_line
            .clone()
            .unwrap_or_default();
        assert_eq!(
            pending_lines.matches(&registration.run_id).count(),
            1,
            "early unassociated notice must fire at most once per run: {pending_lines}"
        );
    }

    // Worker fails with exit 101; settlement ends Unassociated and terminal wait reports it.
    let mut final_results = commit_results();
    final_results["runId"] = json!(registration.run_id);
    final_results["state"] = json!("failed");
    final_results["exitCode"] = json!(101);
    final_results["started"] = json!(started);
    let stage_started = test_run_timestamp();
    let stage_ended = test_run_timestamp();
    final_results["ended"] = json!(stage_ended);
    let mut worker = stage("focused", "failed", 101, &inner_argv, 0);
    worker["started"] = json!(stage_started);
    worker["ended"] = json!(stage_ended);
    worker["tests"] = json!({"runner": "cargo-libtest", "passed": 1, "failed": 1, "ignored": 0});
    final_results["stages"] = json!([worker]);
    final_results["input"]["eligible"] = json!(false);
    fs::write(
        run_dir.join("results.json"),
        serde_json::to_vec(&final_results).unwrap(),
    )
    .unwrap();

    let frozen = ready(&registration);
    assert_eq!(frozen.record["checks"][0]["outcome"], "failed");
    let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
        "operation": PRODUCER,
        "producer": PRODUCER,
        "run_outcome": "failed",
        "verifications": [{"stage": "focused", "record_id": record_id(0)}],
    }))
    .unwrap();
    assert!(matches!(
        fixture
            .state
            .complete_engram_verification_record(&registration, &frozen.body, &receipt),
        EngramVerificationRecordSettlement::Unassociated { .. }
    ));

    // Confirm terminal wait feedback reports FAIL and the actual unassociated verification state.
    fixture
        .state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            fixture.state.publish_delta_locked(inner, event.clone())
        });
    fixture.state.refresh_test_run_waits();
    let queued_prompts: Vec<String> = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        inner.sessions[index]
            .queued_prompts
            .iter()
            .map(|prompt| prompt.pending_prompt.text.clone())
            .collect()
    };
    assert!(
        queued_prompts.iter().any(|prompt| {
            prompt.contains(&registration.run_id)
                && prompt.contains(": FAIL")
                && prompt.contains("unassociated;")
                && prompt.contains("no host check credit")
        }),
        "terminal wait prompt must report FAIL and actual unassociated verification state: {queued_prompts:?}"
    );
}

#[test]
fn declared_native_and_causal_binding_waits_emit_no_unassociated_notice() {
    let fixture = RunFixture::new("declared-causal-wait-no-notice");
    let (session, _) = engram_session(&fixture, false);
    let _transport = setup_named_root_for_real_registration(&fixture, &session);

    let make_running_run = |label: &str| {
        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!("commit");
        request["detached"] = json!(true);
        request["stages"] = json!([{"name": "focused", "command": "cargo", "args": ["test"]}]);
        let mut results = commit_results();
        results["state"] = json!("running");
        results["exitCode"] = Value::Null;
        results["started"] = json!(started);
        results["ended"] = Value::Null;
        results["stages"] = json!([{
            "name": "focused",
            "state": "running",
            "exitCode": null,
            "started": started,
            "ended": null,
            "command": "cargo",
            "args": ["test"],
        }]);
        let run_id = format!("test-{label}-{}", Uuid::new_v4());
        register_bound_committed_run_via_api(&fixture, &session, &run_id, request, results)
    };

    let (_causal_dir, causal_reg) = make_running_run("causal");
    let (_native_dir, native_reg) = make_running_run("native");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .update(&causal_reg.run_id, |row| {
                row.causal_binding = Some(TestRunCausalBinding::TypedWake {
                    launch_stamp: Uuid::new_v4(),
                    execution_id: "exec-causal".to_owned(),
                });
            })
            .unwrap();
        inner
            .test_run_registrations
            .update(&native_reg.run_id, |row| {
                row.declared_native = Some(DeclaredRunReservation {
                    host_instance: fixture.state.server_instance_id.clone(),
                    execution_id: "exec-native".to_owned(),
                    session_id: session.clone(),
                    run_id: row.run_id.clone(),
                    run_directory: row.run_directory.clone(),
                    common_dir: row.worktree.clone(),
                    request_identity: row.request_identity.clone(),
                    registered_at: row.registered_at.clone(),
                    source: DeclaredRunSource {
                        root: fixture.root.clone(),
                        source_id: serde_json::from_value(commit_source()).unwrap(),
                        source_owner: SourceOwnerMetadataWire::Current {
                            binary_path: "engram".to_owned(),
                            source_version: 1,
                        },
                        measured_at: row.registered_at.clone(),
                    },
                    declaration: EngramDeclaredBinding {
                        root: fixture.root.clone(),
                        entry: EngramDeclaredEntry {
                            command: "cargo test".to_owned(),
                            cwd: ".".to_owned(),
                            artifact: "out.json".to_owned(),
                            env: Vec::new(),
                        },
                        environment_missing: None,
                        declaration_sha256: "0".repeat(64),
                        declaration_bytes: 32,
                        artifact_start: EngramArtifactStart::Absent,
                        artifact_canonical: test_run_display_path(&fixture.root.join("out.json")),
                        started: std::time::SystemTime::now(),
                    },
                    store: store(),
                    binding: binding(),
                    named: row.named_root.clone().unwrap(),
                    provider_time: BTreeMap::new(),
                });
            })
            .unwrap();
    }

    let wait_response = fixture
        .state
        .create_test_run_wait_with(
            &session,
            CreateTestRunWaitRequest {
                run_ids: vec![causal_reg.run_id.clone(), native_reg.run_id.clone()],
                mode: TestRunWaitMode::All,
                title: Some("Wait declared and causal".to_owned()),
            },
            &|| {},
        )
        .expect("wait registers");
    assert!(
        wait_response.notices.is_empty(),
        "declared_native and causal_binding runs must not emit unassociated wait notices: {:?}",
        wait_response.notices
    );
}

#[test]
fn codex_conflicting_started_and_pre_exit_unassociated_receipt_surface_early_notices() {
    let inner_argv = [
        "cargo",
        "test",
        "--all-features",
        "--lib",
        "--",
        "--exact",
        "t_conflict",
    ];
    let inner_str = inner_argv.join(" ");

    // Case A: Direct Codex launch whose terminal output carries conflicting STARTED
    // directories leaves its CodexItem output owner open during command completion and
    // closes it in finish_late_launcher_output. The unassociated notice must still fire.
    {
        let fixture = RunFixture::new("codex-conflicting-started-notice");
        let (session, _) = engram_session(&fixture, false);
        let _transport = setup_named_root_for_real_registration(&fixture, &session);
        let thread = "thread-conflict";
        let turn_id = "turn-conflict";
        let (runtime, _rx, pending) =
            attach_shared_codex_turn(&fixture, &session, "conflict", thread, turn_id);
        let dispatch = |message: Value| {
            handle_shared_codex_app_server_message(
                &message,
                &fixture.state,
                &runtime.runtime_id,
                &pending,
                &runtime.sessions,
                &runtime.thread_sessions,
                &runtime.input_tx,
            )
            .unwrap();
        };

        let cwd = test_run_display_path(&fixture.root);
        let command = format!(
            "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach --notify session-coordinator -- {inner_str}'"
        );
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": "call-conflict",
                    "cwd": cwd,
                    "command": command,
                    "status": "inProgress"
                }
            }
        }));

        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!("commit");
        request["detached"] = json!(true);
        request["stages"] =
            json!([{"name": "focused", "command": "cargo", "args": &inner_argv[1..]}]);
        let mut results = commit_results();
        results["state"] = json!("running");
        results["exitCode"] = Value::Null;
        results["started"] = json!(started);
        results["ended"] = Value::Null;
        results["stages"] = json!([{
            "name": "focused",
            "state": "running",
            "exitCode": null,
            "started": started,
            "ended": null,
            "command": "cargo",
            "args": &inner_argv[1..],
        }]);
        let run_id = format!("test-{}", Uuid::new_v4());
        let (run_dir, registration) =
            register_bound_committed_run_via_api(&fixture, &session, &run_id, request, results);
        let other_dir = fixture.root.join(".git/review-runs/test-other-conflict");
        fs::create_dir_all(&other_dir).unwrap();
        let conflicting_output = format!(
            "STARTED {}\nSTARTED {}\n",
            test_run_display_path(&run_dir),
            test_run_display_path(&other_dir)
        );
        dispatch(json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": "call-conflict",
                    "cwd": cwd,
                    "command": command,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": conflicting_output
                }
            }
        }));

        let transcript = system_transcript_texts(&fixture, &session);
        assert_eq!(
            transcript
                .iter()
                .filter(|text| {
                    text.contains(&registration.run_id)
                        && text.contains("Registration tracks the run")
                        && text.contains("cannot earn host verification credit")
                        && !text.contains("unassociated")
                })
                .count(),
            1,
            "conflicting STARTED output must emit immediate transcript notice after output owner closes: {transcript:?}"
        );
        let pending_line = {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| !engram_verification_record_row_matches(row, &registration)),
                "conflicting STARTED directories must never bind"
            );
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index]
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default()
        };
        assert!(
            pending_line.contains(&registration.run_id)
                && pending_line.contains("Registration tracks the run"),
            "conflicting STARTED output must also queue next-prompt notice: {pending_line}"
        );
    }

    // Case B: Wrapped run whose worker settles Unassociated BEFORE item/completed arrives
    // must still disclose the once-per-run notice with its stored unassociated reason.
    {
        let fixture = RunFixture::new("pre-exit-unassociated-receipt-notice");
        let (session, _) = engram_session(&fixture, false);
        let _transport = setup_named_root_for_real_registration(&fixture, &session);
        let thread = "thread-pre-exit";
        let turn_id = "turn-pre-exit";
        let (runtime, _rx, pending) =
            attach_shared_codex_turn(&fixture, &session, "pre-exit", thread, turn_id);
        let dispatch = |message: Value| {
            handle_shared_codex_app_server_message(
                &message,
                &fixture.state,
                &runtime.runtime_id,
                &pending,
                &runtime.sessions,
                &runtime.thread_sessions,
                &runtime.input_tx,
            )
            .unwrap();
        };

        let cwd = test_run_display_path(&fixture.root);
        let wrapper = "/bin/zsh -lc 'python3 -c \"import subprocess; subprocess.run([\\\"node\\\", \\\"scripts/test-launcher.mjs\\\"])\"'";
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": "call-pre-exit",
                    "cwd": cwd,
                    "command": wrapper,
                    "status": "inProgress"
                }
            }
        }));

        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!("commit");
        request["detached"] = json!(true);
        request["stages"] =
            json!([{"name": "focused", "command": "cargo", "args": &inner_argv[1..]}]);
        let mut running_results = commit_results();
        running_results["state"] = json!("running");
        running_results["exitCode"] = Value::Null;
        running_results["started"] = json!(started);
        running_results["ended"] = Value::Null;
        running_results["stages"] = json!([{
            "name": "focused",
            "state": "running",
            "exitCode": null,
            "started": started,
            "ended": null,
            "command": "cargo",
            "args": &inner_argv[1..],
        }]);
        let run_id = format!("test-{}", Uuid::new_v4());
        let (run_dir, registration) = register_bound_committed_run_via_api(
            &fixture,
            &session,
            &run_id,
            request,
            running_results,
        );

        // Settle the worker's Unassociated ack BEFORE the wrapper command reports completion.
        let mut final_results = commit_results();
        final_results["runId"] = json!(registration.run_id);
        final_results["state"] = json!("failed");
        final_results["exitCode"] = json!(101);
        final_results["started"] = json!(started);
        let stage_started = test_run_timestamp();
        let stage_ended = test_run_timestamp();
        final_results["ended"] = json!(stage_ended);
        let mut worker = stage("focused", "failed", 101, &inner_argv, 0);
        worker["started"] = json!(stage_started);
        worker["ended"] = json!(stage_ended);
        worker["tests"] =
            json!({"runner": "cargo-libtest", "passed": 0, "failed": 1, "ignored": 0});
        final_results["stages"] = json!([worker]);
        final_results["input"]["eligible"] = json!(false);
        fs::write(
            run_dir.join("results.json"),
            serde_json::to_vec(&final_results).unwrap(),
        )
        .unwrap();
        let frozen = ready(&registration);
        let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
            "operation": PRODUCER,
            "producer": PRODUCER,
            "run_outcome": "failed",
            "verifications": [{"stage": "focused", "record_id": record_id(0)}],
        }))
        .unwrap();
        let settled = fixture.state.complete_engram_verification_record(
            &registration,
            &frozen.body,
            &receipt,
        );
        let stored_reason = match settled {
            EngramVerificationRecordSettlement::Unassociated { reason } => reason,
            other => panic!("expected Unassociated settlement before item exit, got {other:?}"),
        };

        dispatch(json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": "call-pre-exit",
                    "cwd": cwd,
                    "command": wrapper,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!("STARTED {}\n", test_run_display_path(&run_dir))
                }
            }
        }));

        let transcript = system_transcript_texts(&fixture, &session);
        assert_eq!(
            transcript
                .iter()
                .filter(|text| {
                    text.contains(&registration.run_id)
                        && text.contains(&stored_reason)
                        && text.contains("Registration tracks the run")
                })
                .count(),
            1,
            "already-Unassociated receipt before item exit must still publish transcript notice once: {transcript:?}"
        );
        let pending_line = {
            let inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index]
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default()
        };
        assert!(
            pending_line.contains(&registration.run_id) && pending_line.contains(&stored_reason),
            "already-Unassociated receipt before item exit must still queue next-prompt notice: {pending_line}"
        );
    }

    // Case C: Direct Codex launch whose worker delivers a held `Received` receipt while
    // the CodexItem output owner is open, followed by a terminal item with conflicting
    // STARTED directories. Closing the owner must still publish one transcript warning
    // and immediate wait creation must still surface a current-state notice.
    {
        let fixture = RunFixture::new("received-receipt-before-conflicting-started");
        let (session, _) = engram_session(&fixture, false);
        let _transport = setup_named_root_for_real_registration(&fixture, &session);
        let thread = "thread-received-conflict";
        let turn_id = "turn-received-conflict";
        let (runtime, _rx, pending) =
            attach_shared_codex_turn(&fixture, &session, "received-conflict", thread, turn_id);
        let dispatch = |message: Value| {
            handle_shared_codex_app_server_message(
                &message,
                &fixture.state,
                &runtime.runtime_id,
                &pending,
                &runtime.sessions,
                &runtime.thread_sessions,
                &runtime.input_tx,
            )
            .unwrap();
        };

        let cwd = test_run_display_path(&fixture.root);
        let command = format!(
            "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach --notify session-coordinator -- {inner_str}'"
        );
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": "call-received-conflict",
                    "cwd": cwd,
                    "command": command,
                    "status": "inProgress"
                }
            }
        }));

        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!("commit");
        request["detached"] = json!(true);
        request["stages"] =
            json!([{"name": "focused", "command": "cargo", "args": &inner_argv[1..]}]);
        let mut running_results = commit_results();
        running_results["state"] = json!("running");
        running_results["exitCode"] = Value::Null;
        running_results["started"] = json!(started);
        running_results["ended"] = Value::Null;
        running_results["stages"] = json!([{
            "name": "focused",
            "state": "running",
            "exitCode": null,
            "started": started,
            "ended": null,
            "command": "cargo",
            "args": &inner_argv[1..],
        }]);
        let run_id = format!("test-{}", Uuid::new_v4());
        let (run_dir, registration) = register_bound_committed_run_via_api(
            &fixture,
            &session,
            &run_id,
            request,
            running_results,
        );

        // Worker finishes and holds a `Received` receipt while CodexItem owner is open.
        let mut final_results = commit_results();
        final_results["runId"] = json!(registration.run_id);
        final_results["state"] = json!("failed");
        final_results["exitCode"] = json!(101);
        final_results["started"] = json!(started);
        let stage_started = test_run_timestamp();
        let stage_ended = test_run_timestamp();
        final_results["ended"] = json!(stage_ended);
        let mut worker = stage("focused", "failed", 101, &inner_argv, 0);
        worker["started"] = json!(stage_started);
        worker["ended"] = json!(stage_ended);
        worker["tests"] =
            json!({"runner": "cargo-libtest", "passed": 0, "failed": 1, "ignored": 0});
        final_results["stages"] = json!([worker]);
        final_results["input"]["eligible"] = json!(false);
        fs::write(
            run_dir.join("results.json"),
            serde_json::to_vec(&final_results).unwrap(),
        )
        .unwrap();
        let frozen = ready(&registration);
        let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
            "operation": PRODUCER,
            "producer": PRODUCER,
            "run_outcome": "failed",
            "verifications": [{"stage": "focused", "record_id": record_id(0)}],
        }))
        .unwrap();
        assert_eq!(
            fixture.state.complete_engram_verification_record(
                &registration,
                &frozen.body,
                &receipt
            ),
            EngramVerificationRecordSettlement::NoLaunchRow,
            "open CodexItem output owner must hold the worker receipt in Received state"
        );
        {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                matches!(
                    inner.test_run_registrations[&registration.run_id].verification_record,
                    Some(TestRunVerificationAck::Received { .. })
                ),
                "expected held Received ack before conflicting terminal frame"
            );
        }

        // Now Codex delivers a terminal frame with conflicting STARTED directories.
        let other_dir = fixture
            .root
            .join(".git/review-runs/test-other-received-conflict");
        fs::create_dir_all(&other_dir).unwrap();
        let conflicting_output = format!(
            "STARTED {}\nSTARTED {}\n",
            test_run_display_path(&run_dir),
            test_run_display_path(&other_dir)
        );
        dispatch(json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": "call-received-conflict",
                    "cwd": cwd,
                    "command": command,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": conflicting_output
                }
            }
        }));

        let transcript = system_transcript_texts(&fixture, &session);
        assert_eq!(
            transcript
                .iter()
                .filter(|text| {
                    text.contains(&registration.run_id)
                        && text.contains("Registration tracks the run")
                })
                .count(),
            1,
            "held Received receipt followed by conflicting terminal frame must publish one transcript warning: {transcript:?}"
        );
        let pending_line = {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| !engram_verification_record_row_matches(row, &registration)),
                "conflicting STARTED output must never bind"
            );
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index]
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default()
        };
        assert!(
            pending_line.contains(&registration.run_id)
                && pending_line.contains("Registration tracks the run"),
            "held Received receipt followed by conflicting terminal frame must also queue next-prompt notice: {pending_line}"
        );

        let wait_response = fixture
            .state
            .create_test_run_wait_with(
                &session,
                CreateTestRunWaitRequest {
                    run_ids: vec![registration.run_id.clone()],
                    mode: TestRunWaitMode::All,
                    title: Some("Wait held received conflict".to_owned()),
                },
                &|| {},
            )
            .expect("wait registers on held Received run");
        assert_eq!(
            wait_response.notices.len(),
            1,
            "wait creation on held Received unassociable run must emit one notice: {:?}",
            wait_response.notices
        );
        assert!(
            wait_response.notices[0].contains(&registration.run_id)
                && wait_response.notices[0].contains("cannot earn host verification credit")
                && !wait_response.notices[0].contains("will settle as unassociated"),
            "unexpected wait notice for held Received run: {:?}",
            wait_response.notices
        );
    }

    // Case D: Direct Codex launch whose conflicting terminal STARTED frame arrives AFTER
    // a successor turn opens (and even after a newer run registers in that successor turn).
    // Closing the historical CodexItem output owner must still publish the original run's
    // transcript and next-prompt warning once without predicting `unassociated`.
    {
        let fixture = RunFixture::new("successor-turn-conflicting-started-notice");
        let (session, _) = engram_session(&fixture, false);
        let _transport = setup_named_root_for_real_registration(&fixture, &session);
        let thread = "thread-successor-conflict";
        let turn_id_1 = "turn-successor-1";
        let turn_id_2 = "turn-successor-2";
        let (runtime, _rx, pending) =
            attach_shared_codex_turn(&fixture, &session, "successor-conflict", thread, turn_id_1);
        let dispatch = |message: Value| {
            handle_shared_codex_app_server_message(
                &message,
                &fixture.state,
                &runtime.runtime_id,
                &pending,
                &runtime.sessions,
                &runtime.thread_sessions,
                &runtime.input_tx,
            )
            .unwrap();
        };

        let cwd = test_run_display_path(&fixture.root);
        let command = format!(
            "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach --notify session-coordinator -- {inner_str}'"
        );
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn_id_1,
                "item": {
                    "type": "commandExecution",
                    "id": "call-successor-conflict",
                    "cwd": cwd,
                    "command": command,
                    "status": "inProgress"
                }
            }
        }));

        let make_run_payloads = || {
            let started = test_run_timestamp();
            let mut request = commit_request(&fixture.root);
            request["owner"] = json!(session);
            request["started"] = json!(started);
            request["full"] = json!(false);
            request["input"] = json!("commit");
            request["detached"] = json!(true);
            request["stages"] =
                json!([{"name": "focused", "command": "cargo", "args": &inner_argv[1..]}]);
            let mut results = commit_results();
            results["state"] = json!("running");
            results["exitCode"] = Value::Null;
            results["started"] = json!(started);
            results["ended"] = Value::Null;
            results["stages"] = json!([{
                "name": "focused",
                "state": "running",
                "exitCode": null,
                "started": started,
                "ended": null,
                "command": "cargo",
                "args": &inner_argv[1..],
            }]);
            (request, results)
        };

        let (request_1, results_1) = make_run_payloads();
        let run_id_1 = format!("test-{}", Uuid::new_v4());
        let (run_dir_1, registration_1) = register_bound_committed_run_via_api(
            &fixture, &session, &run_id_1, request_1, results_1,
        );

        // Open a successor turn and register a second run in that new turn generation.
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index].active_turn_generation += 1;
        }
        dispatch(json!({
            "method": "turn/started",
            "params": {
                "threadId": thread,
                "turn": { "id": turn_id_2 }
            }
        }));
        let (request_2, results_2) = make_run_payloads();
        let run_id_2 = format!("test-{}", Uuid::new_v4());
        let (_run_dir_2, _registration_2) = register_bound_committed_run_via_api(
            &fixture, &session, &run_id_2, request_2, results_2,
        );

        // Now deliver the original historical item's conflicting terminal STARTED output.
        let other_dir = fixture
            .root
            .join(".git/review-runs/test-other-successor-conflict");
        fs::create_dir_all(&other_dir).unwrap();
        let conflicting_output = format!(
            "STARTED {}\nSTARTED {}\n",
            test_run_display_path(&run_dir_1),
            test_run_display_path(&other_dir)
        );
        dispatch(json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id_1,
                "item": {
                    "type": "commandExecution",
                    "id": "call-successor-conflict",
                    "cwd": cwd,
                    "command": command,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": conflicting_output
                }
            }
        }));

        let transcript = system_transcript_texts(&fixture, &session);
        assert_eq!(
            transcript
                .iter()
                .filter(|text| {
                    text.contains(&registration_1.run_id)
                        && text.contains("Registration tracks the run")
                        && text.contains("cannot earn host verification credit")
                        && !text.contains("unassociated")
                })
                .count(),
            1,
            "successor-turn historical conflicting STARTED close must publish one transcript warning for the original run: {transcript:?}"
        );
        let pending_line = {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| !engram_verification_record_row_matches(row, &registration_1)),
                "conflicting STARTED directories must never bind"
            );
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index]
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default()
        };
        assert!(
            pending_line.contains(&registration_1.run_id)
                && pending_line.contains("Registration tracks the run")
                && pending_line.contains("cannot earn host verification credit")
                && !pending_line.contains("unassociated"),
            "successor-turn historical conflicting STARTED close must also queue next-prompt notice: {pending_line}"
        );
    }
}
