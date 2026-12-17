// Gemini ACP Windows command-tool verification credit in a confirmed named
// linked worktree when the session workdir stays at the main checkout, plus
// fail-closed controls and shell-runnable Windows PowerShell remedies.

use super::*;

// Requests are on disk before their ACP frames arrive. Use the same start
// for both sides of the replay check, regardless of fixture setup time.
struct GeminiCommandClock(Option<(String, Option<String>)>);

impl GeminiCommandClock {
    fn pin() -> Self {
        Self(
            TEST_ENGRAM_COMMAND_START_TIMING
                .with(|slot| slot.replace(Some((STARTED.to_owned(), None)))),
        )
    }
}

impl Drop for GeminiCommandClock {
    fn drop(&mut self) {
        TEST_ENGRAM_COMMAND_START_TIMING.with(|slot| slot.replace(self.0.take()));
    }
}

fn init_launcher_git_repo(root: &FsPath) {
    init_git_document_test_repo(root);
    fs::create_dir_all(root.join("scripts")).expect("scripts dir should exist");
    fs::write(root.join(".gitignore"), ".worktrees/\ntarget/\n").expect("gitignore should write");
    fs::write(
        root.join("scripts/test-launcher.mjs"),
        "// minimal launcher fixture\n",
    )
    .expect("launcher script should write");
    run_git_test_command(root, &["add", ".gitignore", "scripts/test-launcher.mjs"]);
    run_git_test_command(root, &["commit", "--quiet", "-m", "base launcher"]);
}

fn add_linked_worktree(main_root: &FsPath, name: &str) -> PathBuf {
    let worktree = main_root.join(".worktrees").join(name);
    run_git_test_command(
        main_root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            worktree.to_str().expect("utf-8 worktree path"),
            "HEAD",
        ],
    );
    worktree
}

fn direct_launcher_script_arg(worktree: &FsPath) -> String {
    let display = test_run_display_path(worktree);
    if cfg!(windows) {
        format!(
            "{}\\scripts\\test-launcher.mjs",
            display.replace('/', "\\").trim_end_matches('\\')
        )
    } else {
        format!(
            "{}/scripts/test-launcher.mjs",
            display.trim_end_matches('/')
        )
    }
}

fn setup_persisted_gemini_named_worktree(
    label: &str,
) -> (
    RunFixture,
    PathBuf,
    String,
    Arc<RecordingTransport>,
    std::sync::mpsc::Receiver<AcpRuntimeCommand>,
) {
    let fixture = RunFixture::new_with_repo(label, init_launcher_git_repo);
    let linked_wt = add_linked_worktree(&fixture.root, "wt");
    let canonical_wt = fs::canonicalize(&linked_wt).expect("linked worktree canonicalizes");
    let common_dir_key =
        engram_exact_path_key(&fs::canonicalize(fixture.root.join(".git")).expect("main .git"));

    let session = create_test_project_session(
        &fixture.state,
        Agent::Gemini,
        &fixture.project_id,
        &fixture.root,
    );
    let transport = Arc::new(RecordingTransport::default());
    fixture
        .state
        .install_test_engram_transport(transport.clone());

    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|project| project.id == fixture.project_id)
            .expect("fixture project")
            .engram = Some(EngramProjectSettings {
            acceptance_evaluation: None,
            enabled: true,
            execution_observability: false,
            binary_path: Some("engram".to_owned()),
            home: Some(fixture.root.to_string_lossy().into_owned()),
            authority_store_key: Some(store()),
            deadline_ms: Some(1000),
        });
        let index = inner.find_session_index(&session).expect("gemini session");
        set_record_external_session_id(
            &mut inner.sessions[index],
            Some("gemini-persisted-conv".to_owned()),
        );
        inner.sessions[index].engram.work_binding = Some(binding());
        inner.engram_work_source_roots.push(EngramWorkSourceRoot {
            store: store(),
            work_id: binding().work_id,
            short_ref: "item-gemwt".to_owned(),
            claim_id: binding().claim_id,
            claim_fence: binding().claim_fence,
            root: canonical_wt.to_string_lossy().into_owned(),
            common_dir_key,
            named_by_session: session.clone(),
            named_at: STARTED.to_owned(),
            generation: 7,
        });
    }

    // Exercise the persisted Gemini session reload round-trip before attaching live ACP runtime.
    reload_session(&fixture, &session, &transport);

    let (runtime, runtime_rx) = test_acp_runtime_handle(AcpAgent::Gemini, "gemini-acp-rt");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner
            .find_session_index(&session)
            .expect("reloaded gemini session");
        assert_eq!(inner.sessions[index].session.agent, Agent::Gemini);
        assert_eq!(
            inner.sessions[index].session.external_session_id.as_deref(),
            Some("gemini-persisted-conv")
        );
        assert_eq!(
            test_run_path_key(&inner.sessions[index].session.workdir),
            test_run_path_key(&test_run_display_path(&fixture.root)),
            "session workdir stays at the main checkout"
        );
        inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
        inner.sessions[index].session.status = SessionStatus::Active;
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].engram.work_binding = Some(binding());
    }

    (fixture, linked_wt, session, transport, runtime_rx)
}

fn write_and_register_focused_run(
    fixture: &RunFixture,
    worktree: &FsPath,
    session: &str,
    argv: &[&str],
    exit_code: i64,
    source_id_after: Value,
) -> RecordRun {
    let outcome = if exit_code == 0 { "passed" } else { "failed" };
    let mut request = commit_request(worktree);
    request["owner"] = json!(session);
    request["full"] = json!(false);
    request["input"] = json!("commit");
    request["detached"] = json!(false);
    request["stages"] = json!([{
        "name": "focused",
        "command": argv[0],
        "args": &argv[1..],
    }]);

    let mut results = commit_results();
    results["sourceIdAfter"] = source_id_after;
    results["state"] = json!(outcome);
    results["exitCode"] = json!(exit_code);
    let mut worker = stage("focused", outcome, exit_code, argv, 0);
    worker["started"] = results["started"].clone();
    worker["ended"] = results["ended"].clone();
    worker["tests"] = json!({
        "runner": "cargo-libtest",
        "passed": if exit_code == 0 { 4 } else { 3 },
        "failed": i32::from(exit_code != 0),
        "ignored": 0,
    });
    results["stages"] = json!([worker]);
    results["input"]["eligible"] = json!(exit_code == 0);

    let runs_dir = engram_git_run_directory(worktree).expect("linked worktree run dir");
    let run_id = format!("test-{}", Uuid::new_v4());
    let run_dir = write_run(&runs_dir, &run_id, request, Some(results));
    let TestRunJson::Parsed(written, _, _) = test_run_read_json(&run_dir.join("request.json"))
    else {
        panic!("written request.json should parse");
    };
    let worktree_display = test_run_display_path(worktree);
    let registration = TestRunRegistration {
        causal_binding: None,
        typed_launch_admitted: false,
        pending_plain_writer: Default::default(),
        run_id,
        native_origin: None,
        native_completion: None,
        native_completion_refusal: None,
        source_owner: None,
        project_id: Some(fixture.project_id.clone()),
        run_directory: test_run_display_path(&run_dir),
        locator_identity: None,
        worktree: worktree_display.clone(),
        request_identity: test_run_registration_identity(&written)
            .ok()
            .expect("request should have an identity"),
        initiating_session_id: session.to_owned(),
        owning_session_id: session.to_owned(),
        creator_pid: None,
        registered_at: STARTED.to_owned(),
        started_at: Some(STARTED.to_owned()),
        preset: TestRunPreset::Focused,
        detached: Some(false),
        stage_names: vec!["focused".to_owned()],
        declared: None,
        declared_native: None,
        declared_terminal: None,
        work_binding: Some(binding()),
        named_root: Some(TestRunNamedRoot {
            workspace_id: worktree_display,
            generation: 7,
        }),
        authority_store: Some(store()),
        validated_unbound: false,
        monitoring_interrupted_at: None,
        verification_record: None,
        retired_check_disposition: None,
        settlement_notice_undelivered: false,
    };
    let run = RecordRun {
        run_dir,
        registration,
    };
    register(fixture, &[&run]);
    run
}

fn drive_gemini_command(
    state: &AppState,
    session: &str,
    tool_call_id: &str,
    command_line: &str,
    terminal_status: &str,
    terminal_raw_output: Value,
    two_frame_description: bool,
) {
    let (input_tx, _input_rx) = mpsc::channel();
    let mut turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(state.clone(), session.to_owned());

    let start_frames = if two_frame_description {
        vec![
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tool_call_id,
                "title": "Run command",
                "kind": "execute",
                "status": "pending",
            }),
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": tool_call_id,
                "title": "Run command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "CommandLine": command_line,
                    "WaitMsBeforeAsync": 5000,
                    "toolSummary": "Focused launcher check",
                },
            }),
        ]
    } else {
        vec![json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "CommandLine": command_line,
                "WaitMsBeforeAsync": 5000,
                "toolSummary": "Focused launcher check",
            },
        })]
    };

    for frame in start_frames {
        handle_acp_session_update(
            &frame,
            state,
            session,
            &input_tx,
            &mut turn_state,
            &mut recorder,
            AcpAgent::Gemini,
        )
        .expect("gemini start frame should apply");
    }

    let end_frame = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "status": terminal_status,
        "rawOutput": terminal_raw_output,
    });
    handle_acp_session_update(
        &end_frame,
        state,
        session,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .expect("gemini terminal frame should apply");
}

#[test]
fn gemini_acp_run_command_extracts_command_output_and_exit_without_affecting_other_agents() {
    let command = r#"node "C:\repo\.tmp\wt\scripts\test-launcher.mjs" focused --input commit -- cargo test --bin termal -- acp_tool_status"#;
    let start_update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-gem-1",
        "title": "Run command",
        "kind": "execute",
        "rawInput": {
            "CommandLine": command,
            "WaitMsBeforeAsync": 5000,
            "toolSummary": "Focused test",
        },
    });
    let pass_output = "Duration: 1.4s\nCommand exited with code 0.\n\nCommand output:\nRUN C:\\repo\\.git\\worktrees\\wt\\review-runs\\test-1\nPASS test-1 exit=0\nresults: C:\\repo\\.git\\worktrees\\wt\\review-runs\\test-1\\results.json\n";
    let pass_update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-gem-1",
        "status": "completed",
        "rawOutput": {
            "exit_code": 0,
            "output": pass_output,
        },
    });
    let fail_update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-gem-2",
        "status": "completed",
        "rawOutput": {
            "exit_code": 101,
            "output": "Command exited with code 101.\n",
        },
    });
    let missing_exit_update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-gem-3",
        "status": "completed",
        "rawOutput": {
            "output": "Command output without exit_code\n",
        },
    });
    let failed_status_zero_code = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-gem-4",
        "status": "failed",
        "rawOutput": {
            "exit_code": 0,
            "output": "failed envelope",
        },
    });

    assert_eq!(
        acp_tool_command(&start_update, AcpAgent::Gemini).as_deref(),
        Some(command)
    );
    assert_eq!(
        acp_tool_identity(&start_update, AcpAgent::Gemini),
        Some(("call-gem-1".to_owned(), command.to_owned()))
    );
    let mut ambiguous = start_update.clone();
    ambiguous["rawInput"]["Cwd"] = json!("C:/another");
    assert_eq!(acp_tool_command(&ambiguous, AcpAgent::Gemini), None);
    ambiguous["rawInput"]["cwd"] = json!("C:/repo");
    assert_eq!(acp_tool_command(&ambiguous, AcpAgent::Gemini), None);
    assert_eq!(
        summarize_acp_tool_output(&pass_update, AcpAgent::Gemini),
        pass_output
    );
    assert_eq!(
        engram_acp_command_exit(AcpAgent::Gemini, &pass_update),
        EngramCommandExit::Code(0)
    );
    assert_eq!(
        engram_acp_command_exit(AcpAgent::Gemini, &fail_update),
        EngramCommandExit::Code(101)
    );
    assert_eq!(
        engram_acp_command_exit(AcpAgent::Gemini, &missing_exit_update),
        EngramCommandExit::Unknown
    );
    assert_eq!(
        acp_tool_status_for_agent(&pass_update, AcpAgent::Gemini),
        CommandStatus::Success
    );
    assert_eq!(
        acp_tool_status_for_agent(&fail_update, AcpAgent::Gemini),
        CommandStatus::Error
    );
    assert_eq!(
        acp_tool_status_for_agent(&failed_status_zero_code, AcpAgent::Gemini),
        CommandStatus::Error
    );
    assert_eq!(
        engram_acp_command_exit(AcpAgent::Gemini, &failed_status_zero_code),
        EngramCommandExit::Unknown
    );

    // Other ACP agents stay strictly isolated from Gemini's rawInput/rawOutput keys.
    for other in [AcpAgent::Cursor, AcpAgent::OpenCode, AcpAgent::Kimi] {
        assert_eq!(acp_tool_command(&start_update, other), None, "{other:?}");
        if other == AcpAgent::Kimi {
            // Kimi maps completed tool updates to Code(0) without reading snake_case exit_code.
            assert_eq!(
                engram_acp_command_exit(other, &fail_update),
                EngramCommandExit::Code(0),
                "Kimi must not read Gemini's snake_case exit_code"
            );
        } else {
            assert_eq!(
                engram_acp_command_exit(other, &pass_update),
                EngramCommandExit::Unknown,
                "{other:?}"
            );
            assert_eq!(
                engram_acp_command_exit(other, &fail_update),
                EngramCommandExit::Unknown,
                "{other:?}"
            );
        }
        assert_eq!(
            acp_tool_status_for_agent(&fail_update, other),
            CommandStatus::Success,
            "{other:?} must not treat Gemini's snake_case exit_code as error"
        );
        assert_eq!(
            summarize_acp_tool_output(&pass_update, other),
            serde_json::to_string_pretty(&pass_update["rawOutput"]).unwrap(),
            "{other:?} keeps pre-existing pretty-print for rawOutput object"
        );
    }
}

#[test]
fn gemini_failed_tool_with_zero_exit_does_not_report_a_passed_test() {
    let (fixture, _linked, session, _transport, _runtime_rx) =
        setup_persisted_gemini_named_worktree("gem-failed-tool");
    for status in ["failed", "error"] {
        drive_gemini_command(
            &fixture.state,
            &session,
            status,
            "cargo test --bin termal",
            status,
            json!({"exit_code": 0, "output": "failed envelope"}),
            false,
        );
        let inner = fixture.state.inner.lock().unwrap();
        let identity = sha256_hex(status.as_bytes());
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == identity)
            .expect("foreground test observation");
        assert!(row.summary.ended_at.is_some());
        assert_eq!(row.summary.state, TestRunState::Unknown);
        assert_eq!(row.summary.exit_code, None);
    }
}

#[test]
fn gemini_conflicting_or_closed_calls_cannot_associate_an_artifact() {
    let _clock = GeminiCommandClock::pin();
    let (fixture, linked, session, _transport, _runtime_rx) =
        setup_persisted_gemini_named_worktree("gem-closed");
    let script = direct_launcher_script_arg(&linked);
    let command = format!("node \"{script}\" focused --input commit -- cargo test");
    let (tx, _rx) = mpsc::channel();
    let mut calls = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(fixture.state.clone(), session.clone());
    let token = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&session).unwrap()]
            .runtime
            .runtime_token()
            .unwrap()
    };
    let pending = AcpPendingRequestMap::default();
    let runtime = Arc::new(Mutex::new(AcpRuntimeState {
        current_session_id: Some("gemini-persisted-conv".into()),
        observation_turn_generation: Some(1),
        gemini_prompt_active: true,
        ..Default::default()
    }));
    let mut deliver = |frame: Value| {
        handle_acp_message(
            &frame,
            &fixture.state,
            &session,
            &token,
            &pending,
            &runtime,
            &tx,
            &mut calls,
            &mut recorder,
            AcpAgent::Gemini,
        )
        .unwrap();
    };
    for case in [
        "cwd", "command", "cancel", "foreign", "argv", "input", "replay", "prompt",
    ] {
        let run = write_and_register_focused_run(
            &fixture,
            &linked,
            &session,
            &["cargo", "test"],
            0,
            commit_source(),
        );
        let send_update = |update: Value| {
            json!({
                "method":"session/update", "params":{"sessionId":"gemini-persisted-conv","update":update}
            })
        };
        let actual = match case {
            "argv" => format!("{command} -- other_filter"),
            "input" => command.replace("--input commit", "--input plain"),
            _ => command.clone(),
        };
        let start = json!({
            "sessionUpdate":"tool_call", "status":"in_progress", "toolCallId":case,
            "rawInput":{"CommandLine":actual,"cwd":test_run_display_path(&fixture.root)}
        });
        deliver(send_update(start.clone()));
        let mut end = json!({
            "sessionUpdate":"tool_call_update","status":"completed","toolCallId":case,
            "title":command,
            "rawOutput":{"exit_code":0,"output":format!("RUN {}\nPASS {} exit=0\n",
                test_run_display_path(&run.run_dir), run.registration.run_id)}
        });
        match case {
            "cwd" => end["rawInput"] = json!({"cwd":test_run_display_path(&linked)}),
            "command" => end["rawInput"] = json!({"CommandLine":"cargo test"}),
            "argv" | "input" => {}
            "foreign" => {
                let mut foreign = send_update(end.clone());
                foreign["params"]["sessionId"] = json!("different-conversation");
                deliver(foreign);
                let mut missing = send_update(end.clone());
                missing["params"]
                    .as_object_mut()
                    .unwrap()
                    .remove("sessionId");
                deliver(missing);
                let inner = fixture.state.inner.lock().unwrap();
                let row = inner
                    .test_run_observations
                    .values()
                    .find(|row| row.tool_identity == sha256_hex(case.as_bytes()))
                    .unwrap();
                assert!(row.summary.ended_at.is_none() && row.artifact.is_none());
            }
            "replay" => {
                let mut without_locator = end.clone();
                without_locator["rawOutput"]["output"] = json!("done");
                deliver(send_update(without_locator));
            }
            "prompt" => {
                let (sender, _reply) = mpsc::channel();
                pending.lock().unwrap().insert(
                    case.to_owned(),
                    AcpPendingResponder {
                        sender,
                        gemini_config_reply: None,
                        is_prompt: true,
                    },
                );
                deliver(json!({"id":case, "error":{"code":-1,"message":"interrupted"}}));
            }
            "cancel" => deliver(send_update(json!({
                "sessionUpdate":"tool_call", "status":"cancelled","toolCallId":case
            }))),
            _ => unreachable!(),
        }
        if matches!(case, "prompt" | "replay") {
            let mut progress = start.clone();
            progress["sessionUpdate"] = json!("tool_call_update");
            deliver(send_update(progress));
            deliver(send_update(start.clone()));
        }
        deliver(send_update(end.clone()));
        if case == "prompt" {
            // Admit a successor on the same reader and provider conversation.
            // Neither an interrupted ID nor a completed one can start anew.
            {
                let mut inner = fixture.state.inner.lock().unwrap();
                let index = inner.find_session_index(&session).unwrap();
                inner.sessions[index].active_turn_generation = 2;
            }
            runtime.lock().unwrap().observation_turn_generation = Some(2);
            let mut prompt = Vec::new();
            let _request = start_gemini_prompt_request(
                &mut prompt, &pending, &fixture.state, &session, &runtime, &token,
                "gemini-persisted-conv", 0, false, false,
                json!({"sessionId":"gemini-persisted-conv","prompt":[{"type":"text","text":"next"}]}),
            ).expect("second prompt admitted");
            let before = fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_observations
                .len();
            for id in ["prompt", "replay", "fresh"] {
                let mut next = start.clone();
                next["toolCallId"] = json!(id);
                end["toolCallId"] = json!(id);
                if id == "fresh" {
                    end["rawOutput"]["output"] = json!("done");
                }
                deliver(send_update(next));
                deliver(send_update(end.clone()));
                let inner = fixture.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations.len(),
                    before + usize::from(id == "fresh"),
                    "only a fresh invocation may record a new execution ({id})"
                );
            }
        }
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .test_run_observations
                .values()
                .any(|row| row.tool_identity == sha256_hex(case.as_bytes())
                    && test_run_path_key(&row.summary.worktree)
                        == test_run_path_key(&run.registration.worktree)),
            "expected original linked start for {case}"
        );
        assert_eq!(
            inner
                .test_run_observations
                .values()
                .any(|row| engram_verification_record_row_matches(row, &run.registration)),
            case == "foreign",
            "only the original conversation's valid end can associate the locator ({case})"
        );
    }
}

#[test]
fn gemini_plain_launcher_in_main_keeps_its_artifact_without_named_root_credit() {
    let _clock = GeminiCommandClock::pin();
    let (fixture, linked, session, _transport, _runtime_rx) =
        setup_persisted_gemini_named_worktree("gem-plain-main");
    let main_script = direct_launcher_script_arg(&fixture.root);
    for (late, absolute) in [(false, false), (true, false), (false, true), (true, true)] {
        let id = format!("test-{}", Uuid::new_v4());
        let request = json!({
            "root": test_run_display_path(&fixture.root), "owner": session,
            "creatorPid": std::process::id(), "started": STARTED,
            "full": false, "detached": false, "input": "plain",
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}]
        });
        let directory = write_run(&fixture.runs_dir(), &id, request, None);
        let locator = test_run_display_path(&directory);
        fixture
            .state
            .register_test_run(
                &session,
                RegisterTestRunRequest {
                    run_id: id.clone(),
                    run_directory: locator.clone(),
                },
            )
            .expect("plain run in main registers");
        let results = json!({
            "runId": id, "state": "passed", "exitCode": 0, "started": STARTED, "ended": ENDED,
            "stages": [{"name": "focused", "command": ["cargo", "test"],
                "state": "passed", "code": 0, "started": STARTED, "ended": ENDED}]
        });
        fs::write(directory.join("results.json"), results.to_string()).unwrap();
        let script = if absolute {
            &main_script
        } else {
            "scripts/test-launcher.mjs"
        };
        drive_gemini_command(
            &fixture.state,
            &session,
            &format!("plain-{late}-{absolute}"),
            &format!("node \"{script}\" focused --input plain -- cargo test"),
            "completed",
            json!({"exit_code": 0, "output": format!("RUN {locator}\nPASS {id} exit=0\n")}),
            late,
        );
        let inner = fixture.state.inner.lock().unwrap();
        let registration = &inner.test_run_registrations[&id];
        let row = inner
            .test_run_observations
            .values()
            .find(|row| engram_verification_record_row_matches(row, registration))
            .expect("actual main-checkout artifact stays associated");
        assert_eq!(
            test_run_path_key(&row.summary.worktree),
            test_run_path_key(&registration.worktree)
        );
        assert_eq!(
            test_run_path_key(&row.source_root.as_ref().unwrap().root),
            test_run_path_key(&test_run_display_path(&linked))
        );
        assert!(row.evidence.is_empty());
        assert!(registration.verification_record.is_none());
        let registration = registration.clone();
        drop(inner);
        assert!(matches!(
            engram_verification_record_prepare(&registration),
            EngramVerificationRecordPrepared::NotEligible
        ));
    }
}

#[test]
fn gemini_windows_command_tool_in_named_linked_worktree_credits_committed_focused_run() {
    let _clock = GeminiCommandClock::pin();
    for (two_frame, exit_code, expected_state, expected_cmd_status) in [
        (false, 0, TestRunState::Passed, CommandStatus::Success),
        (true, 0, TestRunState::Passed, CommandStatus::Success),
        (false, 101, TestRunState::Failed, CommandStatus::Error),
    ] {
        let label = format!("gem-credit-{two_frame}-{exit_code}");
        let (fixture, linked_wt, session, _transport, _runtime_rx) =
            setup_persisted_gemini_named_worktree(&label);
        let script = direct_launcher_script_arg(&linked_wt);
        let command_line = format!(
            "node \"{script}\" focused --input commit -- cargo test --bin termal -- acp_tool_status"
        );
        let argv = ["cargo", "test", "--bin", "termal", "--", "acp_tool_status"];
        let run = write_and_register_focused_run(
            &fixture,
            &linked_wt,
            &session,
            &argv,
            exit_code,
            commit_source(),
        );
        let run_dir_display = test_run_display_path(&run.run_dir);
        let results_path = run.run_dir.join("results.json");
        let results_display = test_run_display_path(&results_path);
        let outcome = if exit_code == 0 { "passed" } else { "failed" };

        let (input_tx, _input_rx) = mpsc::channel();
        let mut turn_state = AcpTurnState::default();
        let mut recorder = SessionRecorder::new(fixture.state.clone(), session.clone());
        let call_id = format!("call-{two_frame}-{exit_code}");

        if two_frame {
            handle_acp_session_update(
                &json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": call_id,
                    "title": "Run command",
                    "kind": "execute",
                    "status": "pending",
                }),
                &fixture.state,
                &session,
                &input_tx,
                &mut turn_state,
                &mut recorder,
                AcpAgent::Gemini,
            )
            .unwrap();
        }
        handle_acp_session_update(
            &json!({
                "sessionUpdate": if two_frame { "tool_call_update" } else { "tool_call" },
                "toolCallId": call_id,
                "title": "Run command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "CommandLine": command_line,
                    "WaitMsBeforeAsync": 5000,
                    "toolSummary": "Focused launcher check",
                },
            }),
            &fixture.state,
            &session,
            &input_tx,
            &mut turn_state,
            &mut recorder,
            AcpAgent::Gemini,
        )
        .unwrap();

        // While the launcher command is running, TermAl tracks an open observation in
        // the confirmed named linked worktree (not the main checkout).
        {
            let inner = fixture.state.inner.lock().unwrap();
            assert_eq!(
                engram_verification_record_unassociable_locked(&inner, &run.registration),
                None,
                "open direct launcher observation in linked worktree keeps registration associable"
            );
            let expected_tool_id = sha256_hex(call_id.as_bytes());
            let open_row = inner
                .test_run_observations
                .values()
                .find(|row| row.tool_identity == expected_tool_id)
                .expect("direct launcher start should create an observation");
            assert_eq!(open_row.summary.started_at, run.registration.started_at);
            assert_eq!(
                test_run_path_key(&open_row.summary.worktree),
                test_run_path_key(&run.registration.worktree),
                "observation worktree must match the confirmed named linked worktree"
            );
        }

        let terminal_output = format!(
            "Duration: 3.1s\nCommand exited with code {exit_code}.\n\nCommand output:\nRUN {run_dir_display}\nCANCEL_KEY fixture\n{} {} exit={exit_code}\nresults: {results_display}\n",
            if exit_code == 0 { "PASS" } else { "FAIL" },
            run.registration.run_id,
        );
        handle_acp_session_update(
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "status": "completed",
                "rawOutput": {
                    "exit_code": exit_code,
                    "output": terminal_output,
                },
            }),
            &fixture.state,
            &session,
            &input_tx,
            &mut turn_state,
            &mut recorder,
            AcpAgent::Gemini,
        )
        .unwrap();

        let execution_id = {
            let inner = fixture.state.inner.lock().unwrap();
            assert_eq!(
                engram_verification_record_unassociable_locked(&inner, &run.registration),
                None,
                "associated direct launcher run stays associable after completion"
            );
            let session_record = &inner.sessions[inner.find_session_index(&session).unwrap()];
            let transcript_cmd = session_record
                .session
                .messages
                .iter()
                .find_map(|msg| match msg {
                    Message::Command {
                        command, status, ..
                    } => Some((command.as_str(), *status)),
                    _ => None,
                })
                .expect("transcript should record the Gemini command");
            assert_eq!(transcript_cmd, (command_line.as_str(), expected_cmd_status));

            let row = inner
                .test_run_observations
                .values()
                .find(|row| engram_verification_record_row_matches(row, &run.registration))
                .expect("terminal Gemini launcher output should associate exact run");
            assert_eq!(row.summary.state, expected_state);
            assert_eq!(
                test_run_path_key(&row.summary.worktree),
                test_run_path_key(&run.registration.worktree)
            );
            row.execution_id.clone()
        };

        let frozen = ready(&run.registration);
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
                &run.registration,
                &frozen.body,
                &receipt,
            ),
            EngramVerificationRecordSettlement::Settled,
            "committed-input focused run from Gemini in named linked worktree must settle"
        );
        assert_eq!(row_records(&fixture, &execution_id), [Some(record_id(0))]);
    }
}

#[test]
fn gemini_named_linked_worktree_rejects_unestablished_cwd_script_or_source_id() {
    let _clock = GeminiCommandClock::pin();
    let (fixture, linked_wt, session, _transport, _runtime_rx) =
        setup_persisted_gemini_named_worktree("gem-fail-closed");
    let other_wt = add_linked_worktree(&fixture.root, "wt2");
    let main_script = direct_launcher_script_arg(&fixture.root);
    let wt_script = direct_launcher_script_arg(&linked_wt);
    let other_script = direct_launcher_script_arg(&other_wt);
    let argv = ["cargo", "test", "--bin", "termal", "--", "acp_tool_status"];

    // 1. Fail-closed command shapes: semicolon Set-Location chain, relative script
    // from main, main's absolute script, another worktree's absolute script,
    // escaping argument, and foreign/missing RUN locator must never earn credit.
    let fail_closed_commands = [
        (
            "semicolon-set-location",
            format!(
                "Set-Location \"{}\"; node scripts/test-launcher.mjs focused --input commit -- cargo test --bin termal -- acp_tool_status",
                test_run_display_path(&linked_wt)
            ),
        ),
        (
            "relative-from-main",
            "node scripts/test-launcher.mjs focused --input commit -- cargo test --bin termal -- acp_tool_status".to_owned(),
        ),
        (
            "main-absolute-launcher",
            format!(
                "node \"{main_script}\" focused --input commit -- cargo test --bin termal -- acp_tool_status"
            ),
        ),
        (
            "other-worktree-absolute-launcher",
            format!(
                "node \"{other_script}\" focused --input commit -- cargo test --bin termal -- acp_tool_status"
            ),
        ),
        (
            "escaping-manifest-arg",
            format!(
                "node \"{wt_script}\" focused --input commit -- cargo test --manifest-path ../Cargo.toml"
            ),
        ),
    ];

    for (case_name, command_line) in fail_closed_commands {
        let run = write_and_register_focused_run(
            &fixture,
            &linked_wt,
            &session,
            &argv,
            0,
            commit_source(),
        );
        let run_dir_display = test_run_display_path(&run.run_dir);
        let results_display = test_run_display_path(&run.run_dir.join("results.json"));
        drive_gemini_command(
            &fixture.state,
            &session,
            &format!("call-{case_name}"),
            &command_line,
            "completed",
            json!({
                "exit_code": 0,
                "output": format!(
                    "RUN {run_dir_display}\nPASS {} exit=0\nresults: {results_display}\n",
                    run.registration.run_id
                ),
            }),
            false,
        );

        let matched = {
            let inner = fixture.state.inner.lock().unwrap();
            inner
                .test_run_observations
                .values()
                .any(|row| engram_verification_record_row_matches(row, &run.registration))
        };
        assert!(
            !matched,
            "{case_name} must never associate with linked_wt run"
        );

        let frozen = ready(&run.registration);
        let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
            "operation": PRODUCER,
            "producer": PRODUCER,
            "run_outcome": "passed",
            "verifications": [{"stage": "focused", "record_id": record_id(0)}],
        }))
        .unwrap();
        assert!(
            matches!(
                fixture.state.complete_engram_verification_record(
                    &run.registration,
                    &frozen.body,
                    &receipt,
                ),
                EngramVerificationRecordSettlement::Unassociated { .. }
            ),
            "{case_name} must settle Unassociated"
        );
    }

    // 2. Direct launcher output without a valid RUN locator stays unassociated.
    let no_locator_run =
        write_and_register_focused_run(&fixture, &linked_wt, &session, &argv, 0, commit_source());
    drive_gemini_command(
        &fixture.state,
        &session,
        "call-no-locator",
        &format!(
            "node \"{wt_script}\" focused --input commit -- cargo test --bin termal -- acp_tool_status"
        ),
        "completed",
        json!({
            "exit_code": 0,
            "output": "Duration: 1s\nCommand exited with code 0.\n",
        }),
        false,
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner.test_run_observations.values().any(
                |row| engram_verification_record_row_matches(row, &no_locator_run.registration)
            ),
            "missing RUN locator cannot associate"
        );
    }

    // 3. Mismatched source_id (sourceIdBefore != sourceIdAfter) never prepares Ready.
    let mut drifted_source = commit_source();
    drifted_source["tree"] = json!("d".repeat(40));
    let drifted_run =
        write_and_register_focused_run(&fixture, &linked_wt, &session, &argv, 0, drifted_source);
    assert!(
        !matches!(
            engram_verification_record_prepare(&drifted_run.registration),
            EngramVerificationRecordPrepared::Ready(_)
        ),
        "mismatched sourceIdBefore/sourceIdAfter must never prepare Ready"
    );

    // 4. Nested subdirectory script, missing scripts/test-launcher.mjs,
    // backtick escape, and symlinked scripts dir fail closed.
    let nested_dir = linked_wt.join("sub").join("scripts");
    fs::create_dir_all(&nested_dir).unwrap();
    let nested_script = nested_dir.join("test-launcher.mjs");
    fs::write(&nested_script, "// nested\n").unwrap();
    assert_eq!(
        engram_resolve_absolute_launcher_script_root(&nested_script.to_string_lossy()),
        None,
        "nested sub/scripts/test-launcher.mjs must fail closed"
    );
    let absent_launcher_wt = add_linked_worktree(&fixture.root, "wt-nol");
    fs::remove_file(absent_launcher_wt.join("scripts/test-launcher.mjs")).unwrap();
    let absent_script = direct_launcher_script_arg(&absent_launcher_wt);
    assert!(
        engram_is_absolute_launcher_script(&absent_script),
        "absent script uses the supported basename so the filesystem check is exercised"
    );
    assert_eq!(
        engram_resolve_absolute_launcher_script_root(&absent_script),
        None,
        "missing scripts/test-launcher.mjs must fail closed on filesystem check"
    );
    assert!(
        !engram_is_absolute_launcher_script(&format!(
            "{}`scripts/test-launcher.mjs",
            test_run_display_path(&linked_wt)
        )),
        "backtick in launcher script path must fail closed"
    );

    // 5. Detached absolute focused launch with an escaping stage argument must
    // fail closed in engram_launcher_observation_worktree.
    let detached_escaping = format!(
        "node \"{wt_script}\" focused --detach --input commit -- cargo test --manifest-path ../Cargo.toml"
    );
    let detached_check =
        engram_observed_focused_launch(&detached_escaping, &EngramObservationProvenance::Ambient)
            .expect("detached focused launch should parse");
    let source_root = EngramWorkSourceRoot {
        store: store(),
        work_id: binding().work_id,
        short_ref: "item-gemwt".to_owned(),
        claim_id: binding().claim_id,
        claim_fence: binding().claim_fence,
        root: fs::canonicalize(&linked_wt)
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        common_dir_key: engram_exact_path_key(
            &fs::canonicalize(fixture.root.join(".git")).unwrap(),
        ),
        named_by_session: session.clone(),
        named_at: STARTED.to_owned(),
        generation: 7,
    };
    assert_eq!(
        engram_launcher_observation_worktree(
            &detached_check,
            &fixture.root,
            Some(&[None]),
            Some(&source_root),
        ),
        None,
        "detached absolute focused launch targeting a sibling checkout must fail closed"
    );
    let detached_contained = format!(
        "node \"{wt_script}\" focused --detach --input commit -- cargo test --bin termal -- acp_tool_status"
    );
    let detached_contained_check =
        engram_observed_focused_launch(&detached_contained, &EngramObservationProvenance::Ambient)
            .expect("contained detached focused launch should parse");
    for places in [
        None,
        Some(vec![Some(test_run_display_path(&other_wt))]),
        Some(vec![None, Some(test_run_display_path(&linked_wt))]),
    ] {
        assert!(
            engram_launcher_observation_worktree(
                &detached_contained_check,
                &fixture.root,
                places.as_deref(),
                Some(&source_root)
            )
            .is_none(),
            "unknown or conflicting origin {places:?}"
        );
    }
    assert_eq!(
        engram_launcher_observation_worktree(
            &detached_contained_check,
            &fixture.root,
            Some(&[None]),
            Some(&source_root),
        )
        .map(|target| engram_exact_path_key(&target.root)),
        Some(engram_exact_path_key(
            &fs::canonicalize(&linked_wt).unwrap()
        )),
        "contained detached absolute focused launch resolves to the named linked worktree"
    );
    // One-call `pushd "DIR" && node "DIR/scripts/test-launcher.mjs" focused --detach ...`
    // must also enforce stage-argument containment.
    let detached_one_call_escaping = format!(
        "pushd \"{}\" && node \"{wt_script}\" focused --detach --input commit -- cargo test --manifest-path ../Cargo.toml",
        test_run_display_path(&linked_wt)
    );
    let detached_one_call_check = engram_observed_focused_launch(
        &detached_one_call_escaping,
        &EngramObservationProvenance::Ambient,
    )
    .expect("one-call detached focused launch should parse");
    assert_eq!(
        engram_launcher_observation_worktree(
            &detached_one_call_check,
            &fixture.root,
            Some(&[None]),
            Some(&source_root),
        ),
        None,
        "one-call detached absolute focused launch with sibling manifest must fail closed"
    );
    // One-call `pushd "<wt>/sub" && node "<wt>/scripts/test-launcher.mjs" ...`
    // must resolve stage arguments against the launcher's worktree root (not `sub`),
    // so `../Cargo.toml` fails closed in both detached and foreground routes.
    let wt_subdir = linked_wt.join("sub");
    let wt_subdir_display = test_run_display_path(&wt_subdir);
    let subdir_detached_escaping = format!(
        "pushd \"{wt_subdir_display}\" && node \"{wt_script}\" focused --detach --input commit -- cargo test --manifest-path ../Cargo.toml"
    );
    let subdir_detached_check = engram_observed_focused_launch(
        &subdir_detached_escaping,
        &EngramObservationProvenance::Ambient,
    )
    .expect("subdir one-call detached focused launch should parse");
    assert_eq!(
        engram_launcher_observation_worktree(
            &subdir_detached_check,
            &fixture.root,
            Some(&[None]),
            Some(&source_root),
        ),
        None,
        "subdir pushd detached launch with parent-relative manifest must fail closed"
    );
    let subdir_foreground_escaping = format!(
        "pushd \"{wt_subdir_display}\" && node \"{wt_script}\" focused --input commit -- cargo test --manifest-path ../Cargo.toml"
    );
    let subdir_foreground_check = engram_check_command(&subdir_foreground_escaping)
        .expect("subdir one-call foreground launch should parse");
    assert_eq!(
        engram_check_worktree_from(
            &subdir_foreground_check,
            &fixture.root,
            Some(&[None]),
            Some((
                fs::canonicalize(&linked_wt).unwrap().as_path(),
                source_root.common_dir_key.as_str(),
            )),
        ),
        None,
        "subdir pushd foreground launch with parent-relative manifest must fail closed"
    );
    // Bash-wrapped detached absolute launch with a Bash backslash escape in an
    // escaping argument (`..\/Cargo.toml`) must fail closed on BOTH the
    // observed-launch route AND the recognised `engram_check_command` route.
    let wt_script_posix = test_run_display_path(&linked_wt.join("scripts/test-launcher.mjs"));
    let bash_escaped_detached = format!(
        "bash -c 'node \"{wt_script_posix}\" focused --detach --input commit -- cargo test --manifest-path ..\\/Cargo.toml'"
    );
    let bash_check = engram_observed_focused_launch(
        &bash_escaped_detached,
        &EngramObservationProvenance::Ambient,
    )
    .expect("Bash-wrapped detached launch should parse");
    assert_eq!(
        engram_launcher_observation_worktree(
            &bash_check,
            &fixture.root,
            Some(&[None]),
            Some(&source_root),
        ),
        None,
        "Bash-escaped parent-relative manifest in detached launch must fail closed"
    );
    let bash_recognized_cmd = format!(
        "bash -lc 'node \"{wt_script_posix}\" focused --input commit -- cargo test --manifest-path ..\\/Cargo.toml'"
    );
    let bash_recognized =
        engram_check_command(&bash_recognized_cmd).expect("Bash-wrapped check should parse");
    assert_eq!(
        engram_check_worktree_from(
            &bash_recognized,
            &fixture.root,
            Some(&[None]),
            Some((
                fs::canonicalize(&linked_wt).unwrap().as_path(),
                source_root.common_dir_key.as_str(),
            )),
        ),
        None,
        "Bash-escaped parent-relative manifest on engram_check_command route must fail closed"
    );
    if let Some(bash_detached_recognized) = engram_check_command(&bash_escaped_detached) {
        assert_eq!(
            engram_check_worktree_from(
                &bash_detached_recognized,
                &fixture.root,
                Some(&[None]),
                Some((
                    fs::canonicalize(&linked_wt).unwrap().as_path(),
                    source_root.common_dir_key.as_str(),
                )),
            ),
            None,
            "Bash-escaped detached check parsed by engram_check_command must fail closed"
        );
    }
    // A lexically absolute nested script (`R/sub/scripts/test-launcher.mjs`) must
    // fail closed at the observation/worktree layer even when session cwd IS `R`.
    let nested_script_display = test_run_display_path(&nested_script);
    let nested_detached_cmd = format!(
        "node \"{nested_script_display}\" focused --detach --input commit -- cargo test --manifest-path ../Cargo.toml"
    );
    let nested_detached_check =
        engram_observed_focused_launch(&nested_detached_cmd, &EngramObservationProvenance::Ambient)
            .expect("nested detached focused launch parses lexically");
    assert_eq!(
        engram_launcher_observation_worktree(
            &nested_detached_check,
            &linked_wt,
            Some(&[None]),
            Some(&source_root),
        ),
        None,
        "nested absolute launcher must not fall back to cwd placement in detached observation"
    );
    let nested_foreground_cmd = format!(
        "node \"{nested_script_display}\" focused --input commit -- cargo test --bin termal"
    );
    let nested_foreground_check =
        engram_check_command(&nested_foreground_cmd).expect("nested foreground parses lexically");
    assert_eq!(
        engram_check_worktree_from(
            &nested_foreground_check,
            &linked_wt,
            Some(&[None]),
            Some((
                fs::canonicalize(&linked_wt).unwrap().as_path(),
                source_root.common_dir_key.as_str(),
            )),
        ),
        None,
        "nested absolute launcher must not fall back to cwd placement in foreground credit"
    );

    let link_holder = fixture.root.join(".worktrees").join("wt-link");
    fs::create_dir_all(&link_holder).unwrap();
    fixture_link_directory(&link_holder.join("scripts"), &other_wt.join("scripts"));
    assert_eq!(
        engram_resolve_absolute_launcher_script_root(
            &link_holder
                .join("scripts/test-launcher.mjs")
                .to_string_lossy()
        ),
        None,
        "symlink/junction scripts directory must fail closed"
    );

    // 5. Unquoted Windows backslash path in Unknown shell dialect fails closed.
    #[cfg(windows)]
    {
        let unquoted_cmd = format!(
            "node {wt_script} focused --input commit -- cargo test --bin termal -- acp_tool_status"
        );
        let parsed = engram_check_command(&unquoted_cmd).expect("check parses");
        assert_eq!(
            engram_absolute_launcher_script_root(&parsed),
            None,
            "unquoted Windows backslash script path must fail closed across shell dialects"
        );
        let common_dir_key =
            engram_exact_path_key(&fs::canonicalize(fixture.root.join(".git")).unwrap());
        let canonical_wt = fs::canonicalize(&linked_wt).unwrap();
        assert_eq!(
            engram_check_worktree_from(
                &parsed,
                &fixture.root,
                Some(&[None]),
                Some((canonical_wt.as_path(), common_dir_key.as_str())),
            ),
            None,
            "unquoted Windows backslash path must not be credited"
        );
    }
}

#[test]
fn windows_powershell_remedies_emit_runnable_direct_launcher_form_without_pushd_and_and() {
    let (fixture, linked_wt, _session, _transport, _runtime_rx) =
        setup_persisted_gemini_named_worktree("gem-remedy");
    let canonical_wt = fs::canonicalize(&linked_wt).unwrap();
    let common_dir_key =
        engram_exact_path_key(&fs::canonicalize(fixture.root.join(".git")).unwrap());
    let main_workdir = test_run_display_path(&fixture.root);
    let expected_script = direct_launcher_script_arg(&canonical_wt);

    let placement = |line: Option<EngramUncreditedLine>| match line {
        Some(EngramUncreditedLine::Placement(text)) => Some(text),
        _ => None,
    };

    // 1. Withheld relative launcher run in MAIN while named linked worktree is active.
    let relative_cmd =
        "node scripts/test-launcher.mjs focused --input commit -- cargo test --bin termal";
    let check = engram_check_command(relative_cmd).expect("relative launcher check");
    let quoted = add_linked_worktree(&fixture.root, "wt-”quotes");
    assert!(engram_windows_launcher_remedy(&check, &quoted, true).is_none());
    let ambiguous_args = engram_check_command("cargo test ”case”").unwrap();
    assert!(engram_windows_launcher_remedy(&ambiguous_args, &canonical_wt, true).is_none());
    assert!(
        !engram_unassociated_launch_remedy_for_shell(
            true,
            &main_workdir,
            &test_run_display_path(&quoted)
        )
        .contains('”')
    );
    let ps_withheld = placement(engram_uncredited_test_line_with_shell(
        &check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("PowerShell withheld placement line");
    assert!(
        ps_withheld.contains(&format!(
            "node \"{expected_script}\" focused --input commit -- cargo test --bin termal"
        )),
        "PowerShell remedy must show runnable direct absolute launcher command: {ps_withheld}"
    );
    assert!(
        !ps_withheld.contains("pushd \""),
        "PowerShell 5.1 remedy must never suggest `pushd \"DIR\" &&`: {ps_withheld}"
    );

    // Neither replacing a launcher nor wrapping a bare test may retain a
    // manifest in the main checkout. A root-relative manifest is fine.
    for prefix in [
        "",
        "node scripts/test-launcher.mjs focused --input commit -- ",
    ] {
        let remedy = |manifest: &str| {
            let line = format!("{prefix}cargo test --manifest-path \"{manifest}\"");
            let command = engram_check_command(&line).expect("recognized Cargo test");
            placement(engram_uncredited_test_line_with_shell(
                &command,
                None,
                &main_workdir,
                Some(&[None]),
                Some((canonical_wt.as_path(), common_dir_key.as_str())),
                false,
                false,
                true,
            ))
            .expect("PowerShell placement guidance")
        };
        let outside = remedy(&test_run_display_path(&fixture.root.join("Cargo.toml")));
        assert!(!outside.contains("test-launcher.mjs"), "{outside}");
        assert!(outside.contains("stage paths inside"), "{outside}");
        let contained = remedy("Cargo.toml");
        assert!(contained.contains(&format!(
            "node \"{expected_script}\" focused --input commit -- cargo test --manifest-path \"Cargo.toml\""
        )), "{contained}");
    }

    // 2. Near-miss `Set-Location ...; node scripts/test-launcher.mjs ...` emits direct remedy.
    let semicolon_cmd = format!("Set-Location \"{main_workdir}\"; {relative_cmd}");
    let near_check = engram_embedded_test(&semicolon_cmd).expect("embedded near-miss test");
    let ps_unconfirmed = placement(engram_uncredited_test_line_with_shell(
        &near_check,
        Some(EngramNearMiss::AfterCommand),
        &main_workdir,
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("PowerShell unconfirmed placement line");
    assert!(
        ps_unconfirmed.contains(&format!(
            "node \"{expected_script}\" focused --input commit -- cargo test --bin termal"
        )),
        "near-miss PowerShell remedy must show runnable direct absolute launcher command: {ps_unconfirmed}"
    );
    assert!(
        !ps_unconfirmed.contains("pushd \""),
        "near-miss PowerShell 5.1 remedy must never suggest `pushd \"DIR\" &&`: {ps_unconfirmed}"
    );

    // 3. Non-PowerShell sessions keep the existing `pushd "DIR" &&` one-call remedy.
    let bash_withheld = placement(engram_uncredited_test_line_with_shell(
        &check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        false,
    ))
    .expect("non-PowerShell withheld line");
    assert!(
        bash_withheld.contains("pushd \""),
        "non-PowerShell sessions keep one-call pushd remedy: {bash_withheld}"
    );

    // 4. Unassociated launch remedy uses direct absolute launcher when workdir != named root.
    let ps_unassociated = engram_unassociated_launch_remedy_for_shell(
        true,
        &main_workdir,
        &test_run_display_path(&canonical_wt),
    );
    assert!(
        ps_unassociated.contains(&format!("node \"{expected_script}\" ...")),
        "unassociated PowerShell remedy must name the linked worktree launcher: {ps_unassociated}"
    );
    assert!(
        ps_unassociated.contains("without `Set-Location`, `pushd`, `&&`"),
        "unassociated PowerShell remedy must warn against unsupported wrappers: {ps_unassociated}"
    );

    let same_root_remedy = engram_unassociated_launch_remedy_for_shell(
        true,
        &test_run_display_path(&canonical_wt),
        &test_run_display_path(&canonical_wt),
    );
    assert!(
        same_root_remedy.contains("node scripts/test-launcher.mjs ..."),
        "same-root remedy keeps standard relative launcher form: {same_root_remedy}"
    );

    let non_ps_unassociated = engram_unassociated_launch_remedy_for_shell(
        false,
        &main_workdir,
        &test_run_display_path(&canonical_wt),
    );
    assert!(
        non_ps_unassociated.contains("node scripts/test-launcher.mjs ..."),
        "non-PowerShell remedy stays unchanged: {non_ps_unassociated}"
    );

    // 5. Valid Unicode and parenthesized worktree names keep the direct PowerShell remedy.
    let unicode_wt = add_linked_worktree(&fixture.root, "wt-José (1)");
    let canonical_unicode_wt = fs::canonicalize(&unicode_wt).unwrap();
    let expected_unicode_script = direct_launcher_script_arg(&canonical_unicode_wt);
    let ps_unicode_withheld = placement(engram_uncredited_test_line_with_shell(
        &check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_unicode_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("Unicode/parenthesized PowerShell withheld line");
    assert!(
        ps_unicode_withheld.contains(&format!(
            "node \"{expected_unicode_script}\" focused --input commit -- cargo test --bin termal"
        )),
        "Unicode/parenthesized worktree must emit direct PowerShell launcher command: {ps_unicode_withheld}"
    );
    let ps_unicode_unassociated = engram_unassociated_launch_remedy_for_shell(
        true,
        &main_workdir,
        &test_run_display_path(&canonical_unicode_wt),
    );
    assert!(
        ps_unicode_unassociated.contains(&format!("node \"{expected_unicode_script}\" ...")),
        "Unicode/parenthesized unassociated remedy must emit direct launcher command: {ps_unicode_unassociated}"
    );

    // 6. A worktree without scripts/test-launcher.mjs falls back to command-less guidance.
    let no_launcher_wt = add_linked_worktree(&fixture.root, "wt-no-script");
    fs::remove_file(no_launcher_wt.join("scripts/test-launcher.mjs")).unwrap();
    let canonical_no_launcher = fs::canonicalize(&no_launcher_wt).unwrap();
    let ps_no_launcher = placement(engram_uncredited_test_line_with_shell(
        &check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_no_launcher.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("worktree without launcher still emits withheld line");
    assert!(
        !ps_no_launcher.contains("test-launcher.mjs"),
        "project without scripts/test-launcher.mjs must not suggest a nonexistent launcher script: {ps_no_launcher}"
    );
    assert!(
        !ps_no_launcher.contains("pushd \""),
        "fallback remedy must still avoid pushd &&: {ps_no_launcher}"
    );

    // 7. A valid worktree containing `&` (e.g. `wt-R&D`) emits a quoted direct
    // PowerShell remedy whose exact command parses as simple and resolves to `wt-R&D`,
    // while an unquoted `&` operator still fails closed.
    let amp_wt = add_linked_worktree(&fixture.root, "wt-R&D");
    let canonical_amp_wt = fs::canonicalize(&amp_wt).unwrap();
    let expected_amp_script = direct_launcher_script_arg(&canonical_amp_wt);
    let expected_amp_cmd =
        format!("node \"{expected_amp_script}\" focused --input commit -- cargo test --bin termal");
    let ps_amp_withheld = placement(engram_uncredited_test_line_with_shell(
        &check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_amp_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("ampersand worktree PowerShell withheld line");
    assert!(
        ps_amp_withheld.contains(&expected_amp_cmd),
        "ampersand worktree must emit direct PowerShell launcher command: {ps_amp_withheld}"
    );
    let amp_parsed = engram_check_command(&expected_amp_cmd).expect("emitted ampersand cmd parses");
    assert!(
        amp_parsed.simple,
        "quoted `&` inside absolute launcher path must stay simple"
    );
    assert_eq!(
        engram_check_worktree_from(
            &amp_parsed,
            &fixture.root,
            Some(&[None]),
            Some((canonical_amp_wt.as_path(), common_dir_key.as_str())),
        )
        .map(|target| engram_exact_path_key(&target.root)),
        Some(engram_exact_path_key(&canonical_amp_wt)),
        "emitted remedy for `wt-R&D` must resolve back to `wt-R&D`"
    );
    let unquoted_amp_cmd = format!("{expected_amp_cmd} & whoami");
    let unquoted_amp_parsed =
        engram_check_command(&unquoted_amp_cmd).expect("compound command still parses");
    assert!(
        !unquoted_amp_parsed.simple,
        "unquoted `&` after absolute launcher command must stay compound"
    );
    assert_eq!(
        engram_check_worktree_from(
            &unquoted_amp_parsed,
            &fixture.root,
            Some(&[None]),
            Some((canonical_amp_wt.as_path(), common_dir_key.as_str())),
        ),
        None,
        "compound command with unquoted `&` must not be credited to `wt-R&D`"
    );

    // 8. A long (>256-byte) `live` command falls back to command-free guidance
    // instead of emitting an invalid `live --input commit` missing `--engram-binary`.
    let long_selector = "a".repeat(260);
    let long_live_cmd = format!(
        "node scripts/test-launcher.mjs live --input commit --engram-binary engram.exe -- {long_selector}"
    );
    let long_live_check = engram_check_command(&long_live_cmd).expect("live command parses");
    let ps_long_live = placement(engram_uncredited_test_line_with_shell(
        &long_live_check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("long live command still emits withheld line");
    assert!(
        !ps_long_live.contains("live --input commit"),
        "shortened live remedy must not drop required --engram-binary pin: {ps_long_live}"
    );
    assert!(
        !ps_long_live.contains("pushd \""),
        "shortened live fallback must still avoid pushd &&: {ps_long_live}"
    );

    // 9. A bare test run from a subdirectory (e.g. `npm test` in `ui/`) falls back
    // to command-free guidance instead of wrapping it into a root-based launcher command.
    let ui_dir = fixture.root.join("ui");
    fs::create_dir_all(&ui_dir).unwrap();
    let npm_check = engram_check_command("npm test").expect("npm test parses");
    let ps_subdir_bare = placement(engram_uncredited_test_line_with_shell(
        &npm_check,
        None,
        &test_run_display_path(&ui_dir),
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("bare test in subdirectory still emits withheld line");
    assert!(
        !ps_subdir_bare.contains("test-launcher.mjs"),
        "subdirectory bare test must not be rewritten into a repo-root launcher command: {ps_subdir_bare}"
    );
    assert!(
        !ps_subdir_bare.contains("pushd \""),
        "subdirectory bare test fallback must still avoid pushd &&: {ps_subdir_bare}"
    );

    // 10. Explicit Bash-wrapped launcher commands with Bash escapes emit
    // command-free guidance in PowerShell mode instead of copying raw Bash text.
    let bash_escaped_cmd = "bash -lc 'node scripts/test-launcher.mjs focused --input commit -- cargo test --manifest-path my\\ dir/Cargo.toml'";
    let bash_escaped_check =
        engram_check_command(bash_escaped_cmd).expect("Bash-wrapped launcher parses");
    let ps_bash_escaped = placement(engram_uncredited_test_line_with_shell(
        &bash_escaped_check,
        None,
        &main_workdir,
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    ))
    .expect("Bash-wrapped command still emits withheld line");
    assert!(
        !ps_bash_escaped.contains("test-launcher.mjs"),
        "PowerShell remedy must not copy raw Bash-escaped launcher arguments: {ps_bash_escaped}"
    );

    // 11. Unresolvable nested absolute launcher when shell is already at the named
    // root reports a placement refusal (with direct root launcher guidance), not an
    // argument-containment refusal.
    let nested_dir = linked_wt.join("sub").join("scripts");
    fs::create_dir_all(&nested_dir).unwrap();
    let nested_script = nested_dir.join("test-launcher.mjs");
    fs::write(&nested_script, "// nested\n").unwrap();
    let nested_cmd = format!(
        "node \"{}\" focused --input commit -- cargo test --bin termal",
        test_run_display_path(&nested_script)
    );
    let nested_check = engram_check_command(&nested_cmd).expect("nested launcher parses");
    let nested_refusal = engram_uncredited_test_line_with_shell(
        &nested_check,
        None,
        &test_run_display_path(&canonical_wt),
        Some(&[None]),
        Some((canonical_wt.as_path(), common_dir_key.as_str())),
        false,
        false,
        true,
    );
    let nested_placement = placement(nested_refusal)
        .expect("nested absolute launcher must produce a Placement refusal, not Arguments");
    assert!(
        nested_placement.contains(&format!(
            "node \"{expected_script}\" focused --input commit -- cargo test --bin termal"
        )),
        "nested launcher placement refusal should point to the root-level launcher: {nested_placement}"
    );
}
