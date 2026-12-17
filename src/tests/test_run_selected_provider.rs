// Synthetic provider frames exercise the production facade with a selector-
// bearing command and real registration/settlement owners. These fixture facts
// are neither an executed remote test nor verification credit.
use super::*;

pub(in crate::tests) async fn selected_provider_completion<F, Fut>(
    state: AppState,
    mode: MailboxTestMode,
    automatic: bool,
    verdict: native_test_completion::Verdict,
    select: F,
) where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = String>,
{
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("selected-provider");
    fs::create_dir_all(&root).unwrap();
    run_git_test_command(&root, &["init", "--quiet"]);
    let project_id = create_test_project(&state, &root, "Selected provider");
    let fixture = RunFixture {
        state,
        root,
        project_id,
    };
    let runner = running_owner(&fixture, "selected-provider-runtime");
    let (runtime, _provider_input) = test_codex_runtime_handle("selected-provider-handoff");
    let mut provenance = {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|p| p.id == fixture.project_id)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let index = inner.find_session_index(&runner).unwrap();
        let record = &mut inner.sessions[index];
        record.runtime = SessionRuntime::Codex(runtime);
        EngramObservationProvenance::Runtime {
            token: record.runtime.runtime_token().unwrap(),
            turn_generation: record.active_turn_generation,
        }
    };
    let selector = select(runner.clone()).await;
    let locator = MailboxRelayLocator::decode(&selector, true).unwrap();
    let canonical = locator
        .as_ref()
        .map_or_else(|| selector.clone(), |locator| locator.id.clone());
    let (stamp, _commands) = if automatic && locator.is_none() {
        let stamp = fixture
            .state
            .typed_launch_stamp(&runner)
            .expect("local provider handoff arms the exact request");
        let inner = fixture.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&runner).unwrap()];
        provenance = EngramObservationProvenance::Runtime {
            token: record.runtime.runtime_token().unwrap(),
            turn_generation: record.active_turn_generation,
        };
        (Some(stamp), None)
    } else if automatic {
        let target = fixture
            .state
            .native_mailbox_relay_descriptor(&runner)
            .unwrap()
            .principal;
        let (runtime, commands) = test_codex_runtime_handle("automatic-typed-provider");
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        let record = &mut inner.sessions[index];
        record.runtime = SessionRuntime::Codex(runtime);
        record.session.status = SessionStatus::Active;
        record.active_turn_generation += 1;
        let generation = record.active_turn_generation;
        let token = record.runtime.runtime_token().unwrap();
        provenance = EngramObservationProvenance::Runtime {
            token: token.clone(),
            turn_generation: generation,
        };
        let turn = TypedTestLaunchTurn::new(
            token,
            generation,
            TypedLauncherRequest {
                runner: target,
                selector: selector.clone(),
            },
        );
        let stamp = turn.stamp;
        inner
            .test_runs
            .typed_launch_turns
            .insert(runner.clone(), turn);
        (Some(stamp), Some(commands))
    } else {
        (None, None)
    };
    let option = if automatic {
        String::new()
    } else {
        format!(" --request-message-id {selector}")
    };
    let command = match mode {
        MailboxTestMode::Focused => format!(
            "node scripts/test-launcher.mjs focused --input commit{option} -- cargo test -j 8 --bin termal -- tests::test_runs::test_run_registration::native_completion:: --test-threads=2"
        ),
        MailboxTestMode::Full => {
            format!("node scripts/test-launcher.mjs full --input commit{option}")
        }
    };
    let cwd = test_run_display_path(&fs::canonicalize(&fixture.root).unwrap());
    let key = "selected-provider-tool";
    if !automatic {
        fixture.state.engram_host().observe(
            &runner,
            &provenance,
            EngramRecorderObservation::CommandStarted {
                key,
                ran: Some(&command),
                cwd: Some(&cwd),
            },
        );
    }
    let observed = {
        let inner = fixture.state.inner.lock().unwrap();
        TestRunCommandOrigin::capture(
            &inner,
            inner.find_session_index(&runner).unwrap(),
            &provenance,
            key,
        )
        .execution_id()
    };

    let id = format!("test-{}", Uuid::new_v4());
    let mut request = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    request["owner"] = json!(runner);
    request["creatorPid"] = json!(std::process::id());
    request["detached"] = json!(false);
    request["input"] = json!("commit");
    if let Some(stamp) = stamp {
        request["typedLaunchStamp"] = json!(stamp);
    } else {
        request["requestMessageId"] = json!(selector);
    }
    request["full"] = json!(mode == MailboxTestMode::Full);
    if mode == MailboxTestMode::Focused {
        request["stages"] = if automatic {
            json!([{"name":"focused","command":"cargo","args":[
                "test","-j","8","--bin","termal","--","tests::test_runs::test_run_registration::native_completion::","--test-threads=2"
            ]}])
        } else {
            json!([{ "name": "focused" }])
        };
    } else if automatic {
        let producer = std::process::Command::new("node")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["--input-type=module", "-e", "import { requiredStages } from './scripts/test-launcher.mjs'; process.stdout.write(JSON.stringify(requiredStages()));"])
            .output().expect("run the launcher's standard FULL plan producer");
        assert!(
            producer.status.success(),
            "{}",
            String::from_utf8_lossy(&producer.stderr)
        );
        request["stages"] = serde_json::from_slice(&producer.stdout).unwrap();
    }
    let results = if automatic {
        json!({
            "state": "running",
            "stages": request["stages"].as_array().unwrap().iter()
                .map(|stage| json!({"name":stage["name"], "state":"unrun"}))
                .collect::<Vec<_>>(),
        })
    } else {
        running_results(Some(717))
    };
    let directory = write_run(&fixture.runs_dir(), &id, request, Some(results));
    let directory_text = test_run_display_path(&directory);
    let run_locator = format!("RUN {directory_text}");
    let mut body = json!({"runId": id, "runDirectory": directory_text});
    if let Some(stamp) = stamp {
        body["typedLaunchStamp"] = json!(stamp);
    } else {
        body["requestMessageId"] = json!(selector);
    }
    let router = app_router(fixture.state.clone());
    let registration_request = || {
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let registration = request_json::<Value>(&router, registration_request());
    tokio::pin!(registration);
    if automatic {
        let EngramObservationProvenance::Runtime {
            token,
            turn_generation,
        } = &provenance
        else {
            unreachable!("fixture uses native Codex");
        };
        if mode == MailboxTestMode::Full {
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(registration.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        let thread = "selected-provider-thread";
        let turn = "selected-provider-turn";
        let RuntimeToken::Codex(runtime_id) = token else {
            unreachable!()
        };
        let (runtime, _input) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let SessionRuntime::Codex(handle) = &mut inner.session_mut(&runner).unwrap().runtime
            else {
                unreachable!()
            };
            let (runtime, input, _) =
                test_shared_codex_runtime_with_process(runtime_id, handle.process.clone());
            handle.shared_session = Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: runner.clone(),
            });
            (runtime, input)
        };
        runtime
            .thread_sessions
            .lock()
            .unwrap()
            .insert(thread.to_owned(), runner.clone());
        runtime.sessions.lock().unwrap().insert(
            runner.clone(),
            SharedCodexSessionState {
                thread_id: Some(thread.to_owned()),
                pending_turn_start_request_id: Some("startup-request".to_owned()),
                active_turn_generation: Some(*turn_generation),
                ..Default::default()
            },
        );
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let notify = |method: &str, params: Value| {
            handle_shared_codex_app_server_message(
                &json!({"method":method,"params":params}),
                &fixture.state,
                runtime_id,
                &pending,
                &runtime.sessions,
                &runtime.thread_sessions,
                &runtime.input_tx,
            )
            .unwrap();
        };
        notify("turn/started", json!({"threadId":thread,"turn":{}}));
        notify(
            "item/started",
            json!({"threadId":thread,"turnId":turn,
            "item":{"type":"commandExecution","id":key,"cwd":cwd,"command":command}}),
        );
        notify(
            "item/commandExecution/outputDelta",
            json!({"threadId":thread,"turnId":"expired-turn",
            "itemId":key,"delta":format!("{run_locator}\n")}),
        );
        notify(
            "item/commandExecution/outputDelta",
            json!({"threadId":thread,"turnId":turn,
            "itemId":"foreign-item","delta":format!("{run_locator}\n")}),
        );
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(registration.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        notify(
            "item/commandExecution/outputDelta",
            json!({"threadId":thread,"turnId":turn,
            "itemId":key,"delta":format!("{run_locator}\n")}),
        );
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(registration.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        notify(
            "turn/started",
            json!({"threadId":thread,"turn":{"id":turn}}),
        );
        assert_eq!(
            fixture
                .state
                .codex_launch_stamp_for_process(&runner, Some((thread.into(), key.into())))
                .await
                .unwrap(),
            stamp
        );
        if mode == MailboxTestMode::Full {
            let path = directory.join("request.json");
            let original = fs::read(&path).unwrap();
            let mut changed: Value = serde_json::from_slice(&original).unwrap();
            changed["stages"][3]
                .as_object_mut()
                .unwrap()
                .remove("durationReport");
            fs::write(&path, changed.to_string()).unwrap();
            let (status, refusal) = request_json::<Value>(&router, registration_request()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
            let mut changed: Value = serde_json::from_slice(&original).unwrap();
            changed["stages"][5]["uiProjects"] = json!(["one-project"]);
            fs::write(&path, changed.to_string()).unwrap();
            let (status, refusal) = request_json::<Value>(&router, registration_request()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
            let mut changed: Value = serde_json::from_slice(&original).unwrap();
            let node = std::path::Path::new(changed["stages"][5]["command"].as_str().unwrap());
            changed["stages"][5]["command"] = json!(fixture.root.join(node.file_name().unwrap()));
            fs::write(&path, changed.to_string()).unwrap();
            let (status, refusal) = request_json::<Value>(&router, registration_request()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
            let mut changed: Value = serde_json::from_slice(&original).unwrap();
            changed["stages"][3]["args"].as_array_mut().unwrap().pop();
            fs::write(&path, changed.to_string()).unwrap();
            let (status, refusal) = request_json::<Value>(&router, registration_request()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
            assert!(
                !fixture
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .test_run_registrations
                    .contains_key(&id)
            );
            fs::write(&path, original).unwrap();
        } else {
            let path = directory.join("request.json");
            let original = fs::read(&path).unwrap();
            for (field, value) in [
                ("durationReport", json!(true)),
                ("uiProjects", json!(["extra"])),
                ("liveTests", json!(true)),
            ] {
                let mut changed: Value = serde_json::from_slice(&original).unwrap();
                changed["stages"][0][field] = value;
                fs::write(&path, changed.to_string()).unwrap();
                let (status, refusal) =
                    request_json::<Value>(&router, registration_request()).await;
                assert_eq!(status, StatusCode::CONFLICT, "{field}: {refusal}");
            }
            fs::write(&path, original).unwrap();
        }
    }
    let (status, ack): (StatusCode, Value) = registration.await;
    assert_eq!(status, StatusCode::CREATED, "{ack}");
    assert_eq!(ack["registered"], true);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let registration = &inner.test_run_registrations[&id];
        let origin = registration.native_origin.as_ref().unwrap();
        assert!(origin.project_scope.is_none());
        let causal = test_run_causal_request(registration).unwrap();
        assert_eq!(causal.request_message_id, selector);
        assert_eq!(causal.canonical_message_id, canonical);
        assert!(registration.native_completion.is_none());
    }
    let competing_execution = if automatic {
        assert_eq!(ack["causalBinding"]["executionId"], json!(observed));
        assert_eq!(ack["causalBinding"]["launchStamp"], json!(stamp.unwrap()));
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.session_mut(&runner).unwrap().session.status = SessionStatus::Idle;
        }
        assert!(fixture.state.typed_launch_stamp(&runner).is_none());
        let (status, error) = request_json::<Value>(
            &router,
            Request::builder()
                .uri(format!("/api/sessions/{runner}/source-owner"))
                .header("x-termal-launch-admission", "1")
                .header("x-termal-codex-thread", "selected-provider-thread")
                .header("x-termal-codex-call", key)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("no tests started")
        );
        {
            // Replaying the same POST after loss of the live turn must use the
            // already durable pair, while a new run cannot reuse that scope.
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.test_runs.typed_launch_turns.remove(&runner).unwrap();
            inner.session_mut(&runner).unwrap().session.status = SessionStatus::Active;
        }
        let (status, replay) = request_json::<Value>(&router, registration_request()).await;
        assert_eq!(status, StatusCode::CREATED, "{replay}");
        assert_eq!(replay, ack);
        // Model the durable image a delayed writer leaves after the initiating
        // turn expires: both original rows are present, but admission did not
        // witness them on the live turn. The very same POST must be refused.
        let admitted = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let admitted = inner.test_run_registrations[&id].clone();
            assert!(admitted.typed_launch_admitted);
            inner
                .test_run_registrations
                .update(&id, |row| row.typed_launch_admitted = false);
            fixture.state.commit_locked(&mut inner).unwrap();
            admitted
        };
        let loaded = load_state(fixture.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        assert!(loaded.test_run_observations.contains_key(&observed));
        assert!(!loaded.test_runs.registered.contains(&id));
        assert!(!loaded.test_run_registrations[&id].typed_launch_admitted);
        let (status, expired) = request_json::<Value>(&router, registration_request()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{expired}");
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.test_run_registrations.insert(id.clone(), admitted);
            fixture.state.commit_locked(&mut inner).unwrap();
        }
        let (original_registration, competing_execution) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&runner).unwrap();
            let other_tool = TestRunCommandOrigin::capture(
                &inner,
                index,
                &provenance,
                "competing-provider-tool",
            );
            let competing_execution = other_tool.execution_id();
            let original = inner.test_run_registrations[&id].clone();
            let mut pending = original.clone();
            pending.causal_binding = Some(TestRunCausalBinding::TypedWake {
                launch_stamp: stamp.unwrap(),
                execution_id: competing_execution.clone(),
            });
            let mut duplicate = inner.test_run_observations[&observed].clone();
            duplicate.tool_identity = other_tool.tool_identity;
            duplicate.execution_id.clone_from(&competing_execution);
            duplicate.summary.run_id.clone_from(&competing_execution);
            inner
                .test_run_observations
                .insert(competing_execution.clone(), duplicate);
            inner.test_run_registrations.insert(id.clone(), pending);
            (original, competing_execution)
        };
        let (status, pending) = request_json::<Value>(&router, registration_request()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{pending}");
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .insert(id.clone(), original_registration);
        let (status, original_replay) =
            request_json::<Value>(&router, registration_request()).await;
        assert_eq!(status, StatusCode::CREATED, "{original_replay}");
        assert_eq!(
            original_replay, ack,
            "a stale replay cannot persist the in-memory pair"
        );
        let new_run = format!("test-{}", Uuid::new_v4());
        let stale = fixture
            .state
            .prepare_test_run_causal_admission(
                &runner,
                &new_run,
                None,
                stamp,
                &directory_text,
                None,
            )
            .await;
        assert!(matches!(stale, Err(error) if error.status == StatusCode::CONFLICT));
        Some(competing_execution)
    } else {
        None
    };
    let locator = run_locator;
    fixture.state.engram_host().observe(
        &runner,
        &provenance,
        EngramRecorderObservation::CommandFinished {
            key,
            command: &command,
            reported_command: Some(&command),
            output: &locator,
            exit: Some(EngramCommandExit::NotFinished),
            runtime_output_cut: false,
        },
    );
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_observations[&observed]
            .artifact
            .as_ref()
            .unwrap()
            .run_id,
        id
    );

    let source = json!({
        "commit": "a".repeat(40), "tree": "b".repeat(40),
        "submodules": [], "changes": [],
    });
    let mut results = passed_results();
    let passed = verdict == native_test_completion::Verdict::Pass;
    let stage_state = if passed { "passed" } else { "failed" };
    let code = if passed { 0 } else { 1 };
    results["state"] = json!(stage_state);
    results["exitCode"] = json!(code);
    results["runId"] = json!(id);
    results["ended"] = json!(test_run_timestamp());
    results["sourceIdBefore"] = source.clone();
    results["sourceIdAfter"] = source.clone();
    if mode == MailboxTestMode::Focused {
        results["stages"] = json!([{
            "name": "focused", "state": stage_state, "code": code,
            "tests": {"passed": u8::from(passed), "failed": u8::from(!passed), "ignored": 0},
        }]);
    }
    // The RUN locator triggers an artifact rescan inside observe(). Keep the
    // on-disk run active while checking which tool received the provider exit.
    fixture.state.engram_host().observe(
        &runner,
        &provenance,
        EngramRecorderObservation::CommandFinished {
            key,
            command: &command,
            reported_command: Some(&command),
            output: &locator,
            exit: Some(EngramCommandExit::Code(code)),
            runtime_output_cut: false,
        },
    );
    if mode == MailboxTestMode::Focused
        && let Some(other) = &competing_execution
    {
        let inner = fixture.state.inner.lock().unwrap();
        let original = &inner.test_run_observations[&observed].summary;
        assert_eq!(original.exit_code, Some(code));
        assert!(original.ended_at.is_some());
        let competing = &inner.test_run_observations[other].summary;
        assert!(competing.ended_at.is_none());
        assert!(competing.exit_code.is_none());
    }
    fs::write(directory.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[]);
    if let Some(other) = &competing_execution {
        let inner = fixture.state.inner.lock().unwrap();
        let competing = &inner.test_run_observations[other];
        assert!(competing.summary.ended_at.is_none());
        assert!(competing.summary.exit_code.is_none());
        assert!(
            competing
                .artifact
                .as_ref()
                .unwrap()
                .terminal_digest
                .is_none()
        );
    }
    let registration = fixture.state.inner.lock().unwrap().test_run_registrations[&id].clone();
    let retained = registration
        .native_completion
        .as_ref()
        .expect("the original observed execution must retain its native completion");
    assert_eq!(retained.execution_id, observed);
    assert_eq!(retained.completion.run_id, id);
    assert_eq!(retained.completion.result.verdict, verdict);
    assert_eq!(
        retained.completion.mode,
        match mode {
            MailboxTestMode::Focused => native_test_completion::Mode::Focused,
            MailboxTestMode::Full => native_test_completion::Mode::Full,
        }
    );
    let native_test_completion::Input::SourceId(input) = &retained.completion.input else {
        panic!("native completion must retain SourceId endpoints");
    };
    assert_eq!(
        serde_json::to_value(&input.source_id_before).unwrap(),
        source
    );
    assert_eq!(input.source_id_before, input.source_id_after);
    let durable = fixture
        .state
        .read_durable_native_test_run(&registration)
        .unwrap()
        .unwrap();
    assert_eq!(durable.completion.as_ref(), Some(&retained.completion));
    assert!(
        registration.verification_record.is_none(),
        "producer facts do not mint local credit"
    );
}

#[test]
fn focused_request_selector_metadata_accepts_canonical_and_bounded_relay_handles() {
    // Selector grammar here establishes command recognition only. Authentic
    // mailbox membership and typed custody remain registration requirements.
    for selector in [
        "mailbox-message-11111111-1111-4111-8111-111111111111".to_owned(),
        "relay-message-QWJjMTIz_-".to_owned(),
        format!("relay-message-{}", "a".repeat(1024)),
    ] {
        let line = format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --bin termal"
        );
        let check = EngramHost::recognized_check(&line).expect("valid selected test command");
        assert_eq!(check.kind, EngramVerificationKind::Test);
        assert!(check.simple);
    }
}

#[test]
fn focused_request_selector_metadata_refuses_duplicates_missing_and_malformed_values() {
    let canonical = "mailbox-message-11111111-1111-4111-8111-111111111111";
    let options = [
        "--request-message-id".to_owned(),
        "--request-message-id ''".to_owned(),
        "--request-message-id mailbox-message-not-a-uuid".to_owned(),
        "--request-message-id relay-message-".to_owned(),
        "--request-message-id relay-message-abc+def".to_owned(),
        format!("--request-message-id relay-message-{}", "a".repeat(1025)),
        format!("--request-message-id {canonical} --request-message-id {canonical}"),
        format!("--request-message-id {canonical} --request-message-id relay-message-YWJj"),
    ];
    for option in options {
        let line = format!(
            "node scripts/test-launcher.mjs focused --input commit {option} -- cargo test --bin termal"
        );
        assert!(EngramHost::recognized_check(&line).is_none(), "{option}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tests) enum SelectedLauncherForm {
    Relative,
    AbsoluteSameCheckout,
}

pub(super) fn standard_full_stages_json() -> Value {
    static STAGES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    STAGES
        .get_or_init(|| {
            let producer = std::process::Command::new("node")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args([
                    "--input-type=module",
                    "-e",
                    "import { requiredStages } from './scripts/test-launcher.mjs'; process.stdout.write(JSON.stringify(requiredStages()));",
                ])
                .output()
                .expect("run the launcher's standard FULL plan producer");
            assert!(
                producer.status.success(),
                "{}",
                String::from_utf8_lossy(&producer.stderr)
            );
            serde_json::from_slice(&producer.stdout).unwrap()
        })
        .clone()
}

pub(in crate::tests) async fn selected_codex_completion_without_terminal_output<F, Fut>(
    state: AppState,
    mode: MailboxTestMode,
    form: SelectedLauncherForm,
    verdict: native_test_completion::Verdict,
    select: F,
) -> String
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = String>,
{
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join(format!("selected-codex-{}", Uuid::new_v4()));
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::write(root.join("scripts/test-launcher.mjs"), "// fixture\n").unwrap();
    run_git_test_command(&root, &["init", "--quiet"]);
    let project_id = create_test_project(&state, &root, "Selected Codex provider");
    let fixture = RunFixture {
        state,
        root,
        project_id,
    };
    let runner = running_owner(&fixture, "selected-codex-runtime");
    let (codex_handle, _provider_input) = test_codex_runtime_handle("selected-codex-handoff");
    let (runtime_id, turn_generation, provenance, shared_runtime, _shared_input) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|p| p.id == fixture.project_id)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let index = inner.find_session_index(&runner).unwrap();
        let record = &mut inner.sessions[index];
        record.session.agent = Agent::Codex;
        record.session.status = SessionStatus::Active;
        let runtime_id = codex_handle.runtime_id.clone();
        let (shared_runtime, shared_input, _) =
            test_shared_codex_runtime_with_process(&runtime_id, codex_handle.process.clone());
        let mut handle = codex_handle;
        handle.shared_session = Some(SharedCodexSessionHandle {
            runtime: shared_runtime.clone(),
            session_id: runner.clone(),
        });
        record.runtime = SessionRuntime::Codex(handle);
        let token = record.runtime.runtime_token().unwrap();
        let turn_generation = record.active_turn_generation;
        (
            runtime_id,
            turn_generation,
            EngramObservationProvenance::Runtime {
                token,
                turn_generation,
            },
            shared_runtime,
            shared_input,
        )
    };
    let selector = select(runner.clone()).await;
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = match form {
        SelectedLauncherForm::Relative => test_run_display_path(&canonical_root),
        SelectedLauncherForm::AbsoluteSameCheckout => {
            let subdir = canonical_root.join("subdir");
            fs::create_dir_all(&subdir).unwrap();
            test_run_display_path(&subdir)
        }
    };
    let script_arg = match form {
        SelectedLauncherForm::Relative => "scripts/test-launcher.mjs".to_owned(),
        SelectedLauncherForm::AbsoluteSameCheckout => format!(
            "\"{}\"",
            test_run_display_path(&canonical_root.join("scripts/test-launcher.mjs"))
        ),
    };
    let command = match mode {
        MailboxTestMode::Full => {
            format!("node {script_arg} full --input commit --request-message-id {selector}")
        }
        MailboxTestMode::Focused => format!(
            "node {script_arg} focused --input commit --request-message-id {selector} -- cargo test -j 8 --bin termal -- tests::test_runs::test_run_registration::native_completion:: --test-threads=2"
        ),
    };
    let thread = "selected-codex-thread";
    let turn = "selected-codex-turn";
    let key = "selected-codex-tool";
    shared_runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.to_owned(), runner.clone());
    shared_runtime.sessions.lock().unwrap().insert(
        runner.clone(),
        SharedCodexSessionState {
            thread_id: Some(thread.to_owned()),
            pending_turn_start_request_id: Some("selected-startup-request".to_owned()),
            active_turn_generation: Some(turn_generation),
            ..Default::default()
        },
    );
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let notify = |method: &str, params: Value| {
        handle_shared_codex_app_server_message(
            &json!({"method": method, "params": params}),
            &fixture.state,
            &runtime_id,
            &pending,
            &shared_runtime.sessions,
            &shared_runtime.thread_sessions,
            &shared_runtime.input_tx,
        )
        .unwrap();
    };
    let observed = {
        let inner = fixture.state.inner.lock().unwrap();
        TestRunCommandOrigin::capture(
            &inner,
            inner.find_session_index(&runner).unwrap(),
            &provenance,
            key,
        )
        .execution_id()
    };

    let id = format!("test-{}", Uuid::new_v4());
    let mut request = full_request(&canonical_root, &test_run_timestamp());
    request["owner"] = json!(runner);
    request["creatorPid"] = json!(std::process::id());
    request["detached"] = json!(false);
    request["input"] = json!("commit");
    request["requestMessageId"] = json!(selector);
    request["full"] = json!(mode == MailboxTestMode::Full);
    request["stages"] = match mode {
        MailboxTestMode::Full => standard_full_stages_json(),
        MailboxTestMode::Focused => json!([{
            "name": "focused",
            "command": "cargo",
            "args": [
                "test", "-j", "8", "--bin", "termal", "--",
                "tests::test_runs::test_run_registration::native_completion::",
                "--test-threads=2"
            ]
        }]),
    };
    let results = json!({
        "state": "running",
        "stages": request["stages"].as_array().unwrap().iter()
            .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
            .collect::<Vec<_>>(),
    });
    let directory = write_run(&fixture.runs_dir(), &id, request, Some(results));
    let directory_text = test_run_display_path(&directory);
    let body = json!({
        "runId": id,
        "runDirectory": directory_text,
        "requestMessageId": selector,
    });
    let router = app_router(fixture.state.clone());
    let registration_request = || {
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .header("x-termal-codex-thread", thread)
            .header("x-termal-codex-call", key)
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    // Partial or mismatched Codex identity headers on a live shared Codex
    // session must fail closed before stages start.
    let (status, partial_headers) = request_json::<Value>(
        &router,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .header("x-termal-codex-thread", thread)
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{partial_headers}");
    let (status, wrong_thread) = request_json::<Value>(
        &router,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .header("x-termal-codex-thread", "wrong-codex-thread")
            .header("x-termal-codex-call", key)
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{wrong_thread}");

    // Delayed item/started + provisional turn/started: registration waits
    // deterministically until the confirmed active command arrives.
    let registration = request_json::<Value>(&router, registration_request());
    tokio::pin!(registration);
    notify("turn/started", json!({"threadId": thread, "turn": {}}));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(registration.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    notify(
        "item/started",
        json!({
            "threadId": thread,
            "turnId": turn,
            "item": {"type": "commandExecution", "id": key, "cwd": cwd, "command": command}
        }),
    );
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(registration.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    notify(
        "turn/started",
        json!({"threadId": thread, "turn": {"id": turn}}),
    );
    let (status, ack) = registration.await;
    assert_eq!(status, StatusCode::CREATED, "{ack}");
    assert_eq!(ack["registered"], true);
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(ack["causalBinding"]["executionId"], json!(observed));
    assert!(
        ack["causalBinding"].get("processIdentity").is_none(),
        "internal replay discriminator must never enter public registration ACK: {ack}"
    );

    // GET ?view=registration must confirm BOTH requestMessageId and selectedLaunch binding.
    let (status, view) = request_json::<Value>(
        &router,
        Request::builder()
            .uri(format!("/api/test-runs/{id}?view=registration"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["run"]["requestMessageId"], json!(selector));
    assert_eq!(view["run"]["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(view["run"]["causalBinding"]["executionId"], json!(observed));
    assert!(
        view["run"]["causalBinding"]
            .get("processIdentity")
            .is_none(),
        "internal replay discriminator must never enter public registration view: {view}"
    );

    // Original provider observation must ALREADY be associated at registration,
    // before any stage runs and with zero terminal provider output.
    {
        let inner = fixture.state.inner.lock().unwrap();
        let row = &inner.test_run_observations[&observed];
        assert_eq!(row.artifact.as_ref().unwrap().run_id, id);
        assert!(row.summary.ended_at.is_none());
        assert!(inner.test_run_registrations[&id].typed_launch_admitted);
    }

    // Replaying the exact same POST after turn end must recover the durable ACK;
    // a different thread/call pair, missing headers, an unadmitted pending pair,
    // or tampered binding must be refused with 409.
    {
        let mut sessions = shared_runtime.sessions.lock().unwrap();
        sessions.get_mut(&runner).unwrap().launch_calls = Default::default();
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.session_mut(&runner).unwrap().session.status = SessionStatus::Idle;
    }
    for (label, replay_headers) in [
        ("different-thread", Some(("other-thread", key))),
        ("different-call", Some((thread, "other-call"))),
        ("missing-headers", None),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json");
        if let Some((replay_thread, replay_call)) = replay_headers {
            builder = builder
                .header("x-termal-codex-thread", replay_thread)
                .header("x-termal-codex-call", replay_call);
        }
        let (status, mismatch) =
            request_json::<Value>(&router, builder.body(Body::from(body.to_string())).unwrap())
                .await;
        assert_eq!(status, StatusCode::CONFLICT, "{label}: {mismatch}");
    }
    let (status, replay) = request_json::<Value>(&router, registration_request()).await;
    assert_eq!(status, StatusCode::CREATED, "{replay}");
    assert_eq!(replay, ack);

    let admitted = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let admitted = inner.test_run_registrations[&id].clone();
        inner
            .test_run_registrations
            .update(&id, |row| row.typed_launch_admitted = false);
        fixture.state.commit_locked(&mut inner).unwrap();
        admitted
    };
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(!loaded.test_runs.registered.contains(&id));
    assert!(!loaded.test_run_registrations[&id].typed_launch_admitted);
    let (status, unadmitted) = request_json::<Value>(&router, registration_request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{unadmitted}");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_registrations.insert(id.clone(), admitted);
        fixture.state.commit_locked(&mut inner).unwrap();
    }

    // Deliberately deliver NO item/completed or CommandFinished event.
    // Settle results.json directly on disk and rescan.
    let source = json!({
        "commit": "c".repeat(40),
        "tree": "d".repeat(40),
        "submodules": [],
        "changes": [],
    });
    let mut final_results = passed_results();
    let passed = verdict == native_test_completion::Verdict::Pass;
    let stage_state = if passed { "passed" } else { "failed" };
    let code = if passed { 0 } else { 1 };
    final_results["state"] = json!(stage_state);
    final_results["exitCode"] = json!(code);
    final_results["runId"] = json!(id);
    final_results["ended"] = json!(test_run_timestamp());
    final_results["sourceIdBefore"] = source.clone();
    final_results["sourceIdAfter"] = source.clone();
    if mode == MailboxTestMode::Focused {
        final_results["stages"] = json!([{
            "name": "focused",
            "state": stage_state,
            "code": code,
            "tests": {"passed": u8::from(passed), "failed": u8::from(!passed), "ignored": 0},
        }]);
    }
    fs::write(directory.join("results.json"), final_results.to_string()).unwrap();
    fixture.refresh(&[]);

    let registration = fixture.state.inner.lock().unwrap().test_run_registrations[&id].clone();
    assert!(
        registration.native_completion_refusal.is_none(),
        "selected launch bound at registration must not refuse with provider_observation_missing: {:?}",
        registration.native_completion_refusal
    );
    let retained = registration
        .native_completion
        .as_ref()
        .expect("selected launch must retain native completion without terminal provider output");
    assert_eq!(retained.execution_id, observed);
    assert_eq!(retained.completion.run_id, id);
    assert_eq!(retained.completion.result.verdict, verdict);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let row = &inner.test_run_observations[&observed];
        assert!(row.summary.ended_at.is_some());
        assert!(row.artifact.as_ref().unwrap().terminal_digest.is_some());
        assert_eq!(
            row.summary.state,
            if passed {
                TestRunState::Passed
            } else {
                TestRunState::Failed
            }
        );
    }
    let durable = fixture
        .state
        .read_durable_native_test_run(&registration)
        .unwrap()
        .unwrap();
    assert_eq!(durable.completion.as_ref(), Some(&retained.completion));
    id
}

pub(in crate::tests) async fn selected_codex_refuses_unsupported_and_foreign_forms<F, Fut>(
    state: AppState,
    select: F,
) where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = (String, String)>,
{
    let base = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join(format!("selected-codex-refusals-{}", Uuid::new_v4()));
    let root = base.join("checkout");
    let foreign = base.join("foreign");
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::create_dir_all(foreign.join("scripts")).unwrap();
    fs::write(root.join("scripts/test-launcher.mjs"), "// checkout\n").unwrap();
    fs::write(foreign.join("scripts/test-launcher.mjs"), "// foreign\n").unwrap();
    run_git_test_command(&root, &["init", "--quiet"]);
    let project_id = create_test_project(&state, &root, "Selected Codex refusals");
    let fixture = RunFixture {
        state,
        root,
        project_id,
    };
    let runner = running_owner(&fixture, "selected-codex-refusal-runtime");
    let (codex_handle, _provider_input) = test_codex_runtime_handle("selected-codex-refusal");
    let (runtime_id, turn_generation, provenance, shared_runtime, _shared_input) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|p| p.id == fixture.project_id)
            .unwrap()
            .engram = Some(EngramProjectSettings::default());
        let index = inner.find_session_index(&runner).unwrap();
        let record = &mut inner.sessions[index];
        record.session.agent = Agent::Codex;
        record.session.status = SessionStatus::Active;
        let runtime_id = codex_handle.runtime_id.clone();
        let (shared_runtime, shared_input, _) =
            test_shared_codex_runtime_with_process(&runtime_id, codex_handle.process.clone());
        let mut handle = codex_handle;
        handle.shared_session = Some(SharedCodexSessionHandle {
            runtime: shared_runtime.clone(),
            session_id: runner.clone(),
        });
        record.runtime = SessionRuntime::Codex(handle);
        let token = record.runtime.runtime_token().unwrap();
        let turn_generation = record.active_turn_generation;
        (
            runtime_id,
            turn_generation,
            EngramObservationProvenance::Runtime {
                token,
                turn_generation,
            },
            shared_runtime,
            shared_input,
        )
    };
    let (full_selector, focused_selector) = select(runner.clone()).await;
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let canonical_foreign = fs::canonicalize(&foreign).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let thread = "selected-refusal-thread";
    let turn = "selected-refusal-turn";
    shared_runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.to_owned(), runner.clone());
    shared_runtime.sessions.lock().unwrap().insert(
        runner.clone(),
        SharedCodexSessionState {
            thread_id: Some(thread.to_owned()),
            turn_id: Some(turn.to_owned()),
            turn_started: true,
            active_turn_generation: Some(turn_generation),
            ..Default::default()
        },
    );
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let notify = |method: &str, params: Value| {
        handle_shared_codex_app_server_message(
            &json!({"method": method, "params": params}),
            &fixture.state,
            &runtime_id,
            &pending,
            &shared_runtime.sessions,
            &shared_runtime.thread_sessions,
            &shared_runtime.input_tx,
        )
        .unwrap();
    };
    let router = app_router(fixture.state.clone());

    let cases = [
        (
            "absolute-focused",
            false,
            focused_selector.as_str(),
            format!(
                "node \"{}\" focused --input commit --request-message-id {focused_selector} -- cargo test --bin termal",
                test_run_display_path(&canonical_root.join("scripts/test-launcher.mjs"))
            ),
            false,
            fixture.runs_dir(),
            StatusCode::CONFLICT,
            Some("supported form"),
        ),
        (
            "foreign-absolute-full",
            true,
            full_selector.as_str(),
            format!(
                "node \"{}\" full --input commit --request-message-id {full_selector}",
                test_run_display_path(&canonical_foreign.join("scripts/test-launcher.mjs"))
            ),
            false,
            fixture.runs_dir(),
            StatusCode::CONFLICT,
            Some("belongs to another checkout"),
        ),
        (
            "foreign-run-directory",
            true,
            full_selector.as_str(),
            format!(
                "node \"{}\" full --input commit --request-message-id {full_selector}",
                test_run_display_path(&canonical_foreign.join("scripts/test-launcher.mjs"))
            ),
            false,
            canonical_foreign.join(".git").join("review-runs"),
            StatusCode::BAD_REQUEST,
            Some("outside this project's run directories"),
        ),
        (
            "wrong-selector",
            true,
            full_selector.as_str(),
            "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-99999999-9999-4999-8999-999999999999".to_owned(),
            false,
            fixture.runs_dir(),
            StatusCode::CONFLICT,
            None,
        ),
        (
            "missing-observation",
            true,
            full_selector.as_str(),
            format!("node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"),
            true,
            fixture.runs_dir(),
            StatusCode::CONFLICT,
            None,
        ),
    ];

    for (
        label,
        is_full,
        selector,
        command,
        drop_observation,
        runs_dir,
        expected_status,
        expected_reason,
    ) in cases
    {
        let key = format!("refusal-tool-{label}");
        notify(
            "item/started",
            json!({
                "threadId": thread,
                "turnId": turn,
                "item": {"type": "commandExecution", "id": key, "cwd": cwd, "command": command}
            }),
        );
        if drop_observation {
            let execution_id = {
                let inner = fixture.state.inner.lock().unwrap();
                TestRunCommandOrigin::capture(
                    &inner,
                    inner.find_session_index(&runner).unwrap(),
                    &provenance,
                    &key,
                )
                .execution_id()
            };
            fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_observations
                .remove(&execution_id);
        }
        let id = format!("test-{}", Uuid::new_v4());
        let mut request = full_request(&canonical_root, &test_run_timestamp());
        request["owner"] = json!(runner);
        request["creatorPid"] = json!(std::process::id());
        request["detached"] = json!(false);
        request["input"] = json!("commit");
        request["requestMessageId"] = json!(selector);
        request["full"] = json!(is_full);
        request["stages"] = if is_full {
            standard_full_stages_json()
        } else {
            json!([{"name": "focused", "command": "cargo", "args": ["test", "--bin", "termal"]}])
        };
        let results = json!({
            "state": "running",
            "stages": request["stages"].as_array().unwrap().iter()
                .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
                .collect::<Vec<_>>(),
        });
        let directory = write_run(&runs_dir, &id, request, Some(results));
        let directory_text = test_run_display_path(&directory);
        let body = json!({
            "runId": id,
            "runDirectory": directory_text,
            "requestMessageId": selector,
        });
        let (status, error) = request_json::<Value>(
            &router,
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{runner}/test-runs"))
                .header("content-type", "application/json")
                .header("x-termal-codex-thread", thread)
                .header("x-termal-codex-call", &key)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, expected_status, "{label}: {error}");
        if let Some(reason) = expected_reason {
            assert!(
                error
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.contains(reason)),
                "{label}: expected refusal containing `{reason}`, got {error}"
            );
        }
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(&id),
            "{label} must not persist a registration"
        );
    }
}

#[test]
fn selected_launcher_parser_supports_relative_and_absolute_full_and_refuses_absolute_focused() {
    let selector = "mailbox-message-11111111-1111-4111-8111-111111111111";
    let rel_full = recognized_selected_launcher_command(&format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
    ))
    .expect("relative FULL recognized");
    let spec = parse_selected_launcher_command(&rel_full, selector).expect("relative FULL parsed");
    assert_eq!(spec.mode, SelectedLauncherMode::Full);
    assert!(!spec.script_is_absolute);
    assert_eq!(spec.input.as_deref(), Some("commit"));

    let abs_path = if cfg!(windows) {
        r"C:\repo\wt\scripts\test-launcher.mjs"
    } else {
        "/repo/wt/scripts/test-launcher.mjs"
    };
    let abs_full = recognized_selected_launcher_command(&format!(
        "node {abs_path} full --input commit --request-message-id {selector}"
    ))
    .expect("absolute FULL recognized");
    let spec = parse_selected_launcher_command(&abs_full, selector).expect("absolute FULL parsed");
    assert_eq!(spec.mode, SelectedLauncherMode::Full);
    assert!(spec.script_is_absolute);

    let abs_focused_line = format!(
        "node {abs_path} focused --input commit --request-message-id {selector} -- cargo test --bin termal"
    );
    assert!(
        recognized_selected_launcher_command(&abs_focused_line)
            .and_then(|command| parse_selected_launcher_command(&command, selector))
            .is_none(),
        "absolute focused must be refused by selected-launch parsing regardless of recognizer widening"
    );

    let rel_focused = recognized_selected_launcher_command(&format!(
        "node ./scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --bin termal"
    ))
    .expect("relative focused recognized");
    let spec =
        parse_selected_launcher_command(&rel_focused, selector).expect("relative focused parsed");
    assert!(matches!(spec.mode, SelectedLauncherMode::Focused { .. }));
    assert!(!spec.script_is_absolute);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_codex_single_host_covers_absolute_full_focused_and_nonterminal_in_progress_snapshot()
 {
    let _scope = TestTempRootDirectoryScope::repository_local();
    for (label, mode, form) in [
        (
            "absolute-same-checkout-full",
            MailboxTestMode::Full,
            SelectedLauncherForm::AbsoluteSameCheckout,
        ),
        (
            "relative-focused",
            MailboxTestMode::Focused,
            SelectedLauncherForm::Relative,
        ),
    ] {
        let state = test_app_state_with_native_federation(&format!("selected-single-{label}"));
        let sender_name = format!("sender-{label}");
        let sender = create_local_native_sender(&state, &sender_name);
        assert_local_native_sender_git_isolation(&state, &sender, &sender_name);
        let key = format!("single-host-{label}");
        let state_for_send = state.clone();
        let state_for_check = state.clone();
        let run_id = selected_codex_completion_without_terminal_output(
            state,
            mode,
            form,
            native_test_completion::Verdict::Pass,
            |runner| async move {
                let input = crate::tests::mailboxes::test_request::typed_request(mode);
                let custody = state_for_send
                    .prepare_mailbox_test_request(&sender, &key, Some(&input))
                    .unwrap()
                    .unwrap();
                state_for_send
                    .append_native_mailbox_message_with_test_custody(
                        &sender,
                        SendMailboxMessageRequest {
                            target_session_id: runner,
                            message: "run the original local selected request".into(),
                            idempotency_key: key,
                            topic: None,
                            state_stamp: None,
                            class: None,
                        },
                        NativeMailboxNamespace::Local,
                        Some(custody),
                    )
                    .unwrap()
                    .message_id
            },
        )
        .await;
        let summaries = state_for_check.test_run_summaries(None);
        assert_eq!(
            summaries.len(),
            1,
            "fixture refresh must not discover neighboring host runs: {summaries:?}"
        );
        assert_eq!(summaries[0].run_id, run_id);
        assert!(
            state_for_check
                .inner
                .lock()
                .unwrap()
                .test_run_compacted
                .is_empty(),
            "fixture refresh must not retain neighboring host runs"
        );
    }

    // A nonterminal `item/completed` snapshot with `status: "inProgress"` must
    // preserve the active Codex command entry so a following selected POST succeeds.
    let state = test_app_state_with_native_federation("selected-in-progress-snapshot");
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("selected-in-progress");
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::write(root.join("scripts/test-launcher.mjs"), "// fixture\n").unwrap();
    run_git_test_command(&root, &["init", "--quiet"]);
    let project_id = create_test_project(&state, &root, "In-progress snapshot");
    let fixture = RunFixture {
        state: state.clone(),
        root,
        project_id,
    };
    let runner = running_owner(&fixture, "selected-in-progress-runner");
    let sender = create_local_native_sender(&state, "selected-in-progress-sender");
    assert_local_native_sender_git_isolation(&state, &sender, "selected-in-progress-sender");
    let (codex_handle, _provider_input) = test_codex_runtime_handle("selected-in-progress");
    let (runtime_id, turn_generation, shared_runtime, _shared_input) = {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        let record = &mut inner.sessions[index];
        record.session.agent = Agent::Codex;
        record.session.status = SessionStatus::Active;
        let runtime_id = codex_handle.runtime_id.clone();
        let (shared_runtime, shared_input, _) =
            test_shared_codex_runtime_with_process(&runtime_id, codex_handle.process.clone());
        let mut handle = codex_handle;
        handle.shared_session = Some(SharedCodexSessionHandle {
            runtime: shared_runtime.clone(),
            session_id: runner.clone(),
        });
        record.runtime = SessionRuntime::Codex(handle);
        (
            runtime_id,
            record.active_turn_generation,
            shared_runtime,
            shared_input,
        )
    };
    let input = crate::tests::mailboxes::test_request::typed_request(MailboxTestMode::Full);
    let custody = state
        .prepare_mailbox_test_request(&sender, "in-progress-key", Some(&input))
        .unwrap()
        .unwrap();
    let selector = state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "run selected FULL after inProgress snapshot".into(),
                idempotency_key: "in-progress-key".into(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(custody),
        )
        .unwrap()
        .message_id;
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let command = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
    );
    let thread = "in-progress-thread";
    let turn = "in-progress-turn";
    let key = "in-progress-tool";
    shared_runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.to_owned(), runner.clone());
    shared_runtime.sessions.lock().unwrap().insert(
        runner.clone(),
        SharedCodexSessionState {
            thread_id: Some(thread.to_owned()),
            turn_id: Some(turn.to_owned()),
            turn_started: true,
            active_turn_generation: Some(turn_generation),
            ..Default::default()
        },
    );
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let dispatch = |method: &str, params: Value| {
        handle_shared_codex_app_server_message(
            &json!({"method": method, "params": params}),
            &state,
            &runtime_id,
            &pending,
            &shared_runtime.sessions,
            &shared_runtime.thread_sessions,
            &shared_runtime.input_tx,
        )
        .unwrap();
    };
    dispatch(
        "item/started",
        json!({
            "threadId": thread,
            "turnId": turn,
            "item": {"type": "commandExecution", "id": key, "cwd": cwd, "command": command, "status": "inProgress"}
        }),
    );
    dispatch(
        "item/completed",
        json!({
            "threadId": thread,
            "turnId": turn,
            "item": {"type": "commandExecution", "id": key, "cwd": cwd, "command": command, "status": "inProgress"}
        }),
    );
    let id = format!("test-{}", Uuid::new_v4());
    let mut request = full_request(&canonical_root, &test_run_timestamp());
    request["owner"] = json!(runner);
    request["creatorPid"] = json!(std::process::id());
    request["detached"] = json!(false);
    request["input"] = json!("commit");
    request["requestMessageId"] = json!(selector);
    request["full"] = json!(true);
    request["stages"] = standard_full_stages_json();
    let results = json!({
        "state": "running",
        "stages": request["stages"].as_array().unwrap().iter()
            .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
            .collect::<Vec<_>>(),
    });
    let directory = write_run(&fixture.runs_dir(), &id, request, Some(results));
    let router = app_router(state);
    let (status, ack) = request_json::<Value>(
        &router,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .header("x-termal-codex-thread", thread)
            .header("x-termal-codex-call", key)
            .body(Body::from(
                json!({
                    "runId": id,
                    "runDirectory": test_run_display_path(&directory),
                    "requestMessageId": selector,
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "nonterminal item/completed status=inProgress must keep active Codex call live: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
}

fn test_app_state_with_native_federation(_label: &str) -> AppState {
    let mut state = test_app_state();
    state.mailbox_store = Arc::new(
        MailboxStore::open(&resolve_coordination_persistence_path(
            state.persistence_path.as_path(),
        ))
        .unwrap(),
    );
    {
        let inner = state.inner.lock().unwrap();
        state.persist_internal_locked(&inner).unwrap();
    }
    let connection = rusqlite::Connection::open(state.persistence_path.as_path()).unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        bind_loaded_federation(&mut inner, &connection, state.persistence_path.as_path()).unwrap();
    }
    state
}

fn create_local_native_sender(state: &AppState, name: &str) -> String {
    let root = state.test_temp_root.as_ref().unwrap().path().join(name);
    fs::create_dir_all(&root).unwrap();
    run_git_test_command(&root, &["init", "--quiet"]);
    let project_id = create_test_project(state, &root, name);
    let fixture = RunFixture {
        state: state.clone(),
        root,
        project_id,
    };
    owner(&fixture)
}

fn assert_local_native_sender_git_isolation(state: &AppState, sender_session_id: &str, name: &str) {
    let expected_root = state.test_temp_root.as_ref().unwrap().path().join(name);
    let project_root = {
        let inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(sender_session_id).unwrap();
        let project_id = inner.sessions[index]
            .session
            .project_id
            .as_deref()
            .expect("sender session must belong to a project");
        PathBuf::from(
            inner
                .projects
                .iter()
                .find(|project| project.id == project_id)
                .expect("sender project must exist")
                .root_path
                .as_str(),
        )
    };
    assert_eq!(
        fs::canonicalize(&project_root).unwrap(),
        fs::canonicalize(&expected_root).unwrap(),
    );
    let expected_common = fs::canonicalize(expected_root.join(".git")).unwrap();
    let actual_common = test_runs_git_common_dir(&project_root)
        .map(|path| fs::canonicalize(path).unwrap())
        .expect("sender fixture must resolve a Git common directory");
    assert_eq!(
        actual_common, expected_common,
        "sender fixture must resolve its own Git common directory"
    );
    if let Some(enclosing_common) =
        test_runs_git_common_dir(FsPath::new(env!("CARGO_MANIFEST_DIR")))
    {
        assert_ne!(
            actual_common,
            fs::canonicalize(enclosing_common).unwrap(),
            "sender fixture must not inherit the enclosing checkout's Git common directory"
        );
    }
}

#[test]
fn local_native_sender_fixture_isolates_git_common_dir_from_enclosing_repo() {
    let _repo_scope = TestTempRootDirectoryScope::repository_local();
    let enclosing = TestTempRoot::create("sel-host");
    run_git_test_command(enclosing.path(), &["init", "--quiet"]);
    let enclosing_runs = enclosing.path().join(".git").join("review-runs");
    let host_run_id = format!("test-{}", Uuid::new_v4());
    let mut host_request = full_request(enclosing.path(), &test_run_timestamp());
    host_request["owner"] = json!("neighbor-host-session");
    host_request["creatorPid"] = json!(std::process::id());
    host_request["detached"] = json!(false);
    let mut host_results = passed_results();
    host_results["runId"] = json!(host_run_id);
    host_results["ended"] = json!(test_run_timestamp());
    write_run(
        &enclosing_runs,
        &host_run_id,
        host_request,
        Some(host_results),
    );

    let nested_tmp = enclosing.path().join(".tmp");
    let _nested_scope = TestTempRootDirectoryScope::within(nested_tmp);
    let state = test_app_state_with_native_federation("sel-isolated");
    let sender_name = "sender";
    let sender = create_local_native_sender(&state, sender_name);
    assert_local_native_sender_git_isolation(&state, &sender, sender_name);
    let sender_root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join(sender_name);
    let sender_common = test_runs_git_common_dir(&sender_root)
        .map(|path| fs::canonicalize(path).unwrap())
        .expect("sender fixture must resolve its own Git common directory");
    let enclosing_common = fs::canonicalize(enclosing.path().join(".git")).unwrap();
    assert_ne!(
        sender_common, enclosing_common,
        "sender fixture must not resolve the enclosing repository's Git common directory"
    );

    state.refresh_test_runs_with(&|_, _| false, &|_, _| {});
    assert!(
        state.test_run_summaries(None).is_empty(),
        "sender fixture refresh must not discover a neighboring enclosing review-runs directory"
    );
    assert!(
        state.inner.lock().unwrap().test_run_compacted.is_empty(),
        "sender fixture refresh must not retain neighboring enclosing runs"
    );
}

fn advance_selected_codex_turn(
    state: &AppState,
    shared_runtime: &SharedCodexRuntime,
    runner: &str,
    generation: u64,
    turn_id: Option<&str>,
    pending_request: Option<&str>,
) {
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(runner).unwrap();
        inner.sessions[index].engram.running_command_keys.clear();
        inner.sessions[index].engram.active_turn_checks.clear();
        inner.sessions[index].active_turn_generation = generation;
    }
    let mut sessions = shared_runtime.sessions.lock().unwrap();
    let shared = sessions.get_mut(runner).unwrap();
    shared.turn_id = turn_id.map(str::to_owned);
    shared.turn_started = turn_id.is_some();
    shared.turn_started_before_response = false;
    shared.turn_id_provisional = false;
    shared.pending_turn_start_request_id = pending_request.map(str::to_owned);
    shared.active_turn_generation = Some(generation);
    shared.launch_calls = Default::default();
    shared.recorder = Default::default();
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_selected_carried_check(
    state: &AppState,
    runner: &str,
    canonical_root: &FsPath,
    label: &str,
    key: &str,
    command: &str,
    run_directory: Option<PathBuf>,
) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(runner).unwrap();
    let runtime_token = inner.sessions[index].runtime.runtime_token().unwrap();
    let parsed = EngramHost::recognized_check(command)
        .or_else(|| recognized_selected_launcher_command(command))
        .expect("launcher command");
    let mut carried = engram_new_carried_check(
        &EngramControlWorkBinding {
            root_execution_id: format!("exec-{label}"),
            work_id: format!("work-{label}"),
            run_id: format!("run-{label}"),
            work_revision: 1,
            claim_id: format!("claim-{label}"),
            claim_fence: 1,
        },
        1,
        EngramTurnCheck {
            host_turn_ref: format!("{label}-host-ref"),
            key: key.to_owned(),
            sequence: 0,
            command: parsed,
            declared: None,
            target: EngramCheckTarget {
                root: canonical_root.to_path_buf(),
                directory: canonical_root.to_path_buf(),
                common_dir_key: None,
            },
            toolchain: EngramToolchainCapture::settled(None),
            started_at: test_run_timestamp(),
            sandbox: None,
            start_basis: EngramBasisCapture::settled(None),
            overlapped: false,
            overlap_cause: None,
            fenced_by_outstanding: None,
            runtime_output_cut: false,
            end: None,
            ended_at: None,
            keyed_by_line: false,
        },
        Some(runtime_token.clone()),
    );
    let execution_id = test_run_command_execution_id(
        &inner.sessions[index],
        &EngramObservationProvenance::Runtime {
            token: runtime_token.clone(),
            turn_generation: inner.sessions[index].active_turn_generation,
        },
        key,
    );
    carried.execution_id = Some(execution_id.clone());
    carried.run_directory = run_directory;
    engram_push_carried_check(&mut inner.sessions[index], carried);
    inner.sessions[index]
        .engram
        .running_codex_tests
        .push(EngramRunningCodexTest {
            key: key.to_owned(),
            runtime: runtime_token,
            root_key: engram_path_key(canonical_root),
            execution_id: Some(execution_id),
        });
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn post_selected_registration_through_fences(
    state: &AppState,
    runner: &str,
    thread: &str,
    call: &str,
    run_id: &str,
    run_dir: &FsPath,
    selector: &str,
    rx: &mpsc::Receiver<PersistRequest>,
    cache: &mut SqlitePersistConnectionCache,
    batch: &mut PersistFenceBatch,
) -> (StatusCode, Value) {
    while rx.try_recv().is_ok() {}
    let router = app_router(state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", thread)
        .header("x-termal-codex-call", call)
        .body(Body::from(
            json!({
                "runId": run_id,
                "runDirectory": test_run_display_path(run_dir),
                "requestMessageId": selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    batch.accept(PersistRequest::Fence(
        super::causal_request::selected_ack_receive_fence(rx, run_id, false),
    ));
    super::causal_request::typed_ack_persist(state, cache, batch);
    batch.accept(PersistRequest::Fence(
        super::causal_request::selected_ack_receive_fence(rx, run_id, true),
    ));
    super::causal_request::typed_ack_persist(state, cache, batch);
    post.await.unwrap()
}

pub(super) fn append_selected_selector(
    fixture: &RunFixture,
    sender: &str,
    runner: &str,
    idempotency_key: &str,
    mode: MailboxTestMode,
) -> String {
    fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            sender,
            SendMailboxMessageRequest {
                target_session_id: runner.to_owned(),
                message: format!("run {idempotency_key}"),
                idempotency_key: idempotency_key.to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(
                fixture
                    .state
                    .prepare_mailbox_test_request(
                        sender,
                        idempotency_key,
                        Some(&crate::tests::mailboxes::test_request::typed_request(mode)),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id
}

pub(super) fn append_selected_full_selector(
    fixture: &RunFixture,
    sender: &str,
    runner: &str,
    idempotency_key: &str,
) -> String {
    append_selected_selector(
        fixture,
        sender,
        runner,
        idempotency_key,
        MailboxTestMode::Full,
    )
}

pub(super) fn write_running_full_run(
    fixture: &RunFixture,
    cwd: &str,
    runner: &str,
    request_message_id: Option<&str>,
    full_stages: &Value,
    full_unrun_stages: &[Value],
) -> (String, PathBuf) {
    let run_id = format!("test-{}", Uuid::new_v4());
    let mut request = json!({
        "root": cwd,
        "owner": runner,
        "full": true,
        "input": "commit",
        "detached": false,
        "started": test_run_timestamp(),
        "creatorPid": std::process::id(),
        "stages": full_stages,
    });
    if let Some(selector) = request_message_id {
        request["requestMessageId"] = json!(selector);
    }
    let dir = write_run(
        &fixture.runs_dir(),
        &run_id,
        request,
        Some(json!({"state": "running", "stages": full_unrun_stages})),
    );
    (run_id, dir)
}

pub(super) fn codex_cmd_started(
    thread: &str,
    turn_id: Option<&str>,
    call_id: &str,
    cwd: &str,
    command: &str,
) -> Value {
    let mut params = json!({
        "threadId": thread,
        "item": {"type": "commandExecution", "id": call_id, "cwd": cwd, "command": command}
    });
    if let Some(turn_id) = turn_id {
        params["turnId"] = json!(turn_id);
    }
    json!({"method": "item/started", "params": params})
}

pub(super) fn codex_cmd_completed(
    thread: &str,
    turn_id: Option<&str>,
    call_id: &str,
    cwd: &str,
    command: &str,
    exit: i64,
    output: &str,
) -> Value {
    let mut params = json!({
        "threadId": thread,
        "item": {
            "type": "commandExecution",
            "id": call_id,
            "cwd": cwd,
            "command": command,
            "status": "completed",
            "exitCode": exit,
            "aggregatedOutput": output,
        }
    });
    if let Some(turn_id) = turn_id {
        params["turnId"] = json!(turn_id);
    }
    json!({"method": "item/completed", "params": params})
}

pub(super) fn codex_legacy_completed(
    thread: &str,
    turn_id: Option<&str>,
    call_id: &str,
    cwd: &str,
    command: &str,
    exit: i64,
    output: &str,
) -> Value {
    let mut msg = json!({
        "type": "item_completed",
        "thread_id": thread,
        "item": {
            "type": "CommandExecution",
            "id": call_id,
            "cwd": cwd,
            "command": command,
            "status": "completed",
            "exitCode": exit,
            "aggregatedOutput": output,
        }
    });
    if let Some(turn_id) = turn_id {
        msg["turn_id"] = json!(turn_id);
    }
    json!({
        "method": "codex/event/item_completed",
        "params": {"conversationId": thread, "msg": msg}
    })
}

fn assert_selected_execution_state(
    state: &AppState,
    runner: &str,
    exec_id: &str,
    key: &str,
    settled: bool,
    label: &str,
) {
    let inner = state.inner.lock().unwrap();
    assert_eq!(
        inner.test_run_observations[exec_id]
            .summary
            .ended_at
            .is_some(),
        settled,
        "{label} obs"
    );
    let idx = inner.find_session_index(runner).unwrap();
    assert_eq!(
        inner.sessions[idx]
            .engram
            .carried_checks
            .iter()
            .find(|c| c.check.key == key)
            .unwrap()
            .check
            .end
            .is_some(),
        settled,
        "{label} carry"
    );
    assert_eq!(
        inner.sessions[idx]
            .engram
            .running_codex_tests
            .iter()
            .any(|r| r.execution_id.as_deref() == Some(exec_id)),
        !settled,
        "{label} marker"
    );
}

pub(super) fn find_codex_observation_exec_id(
    state: &AppState,
    turn_gen: u64,
    call_id: &str,
) -> String {
    let inner = state.inner.lock().unwrap();
    inner
        .test_run_observations
        .values()
        .find(|r| {
            r.turn_generation == turn_gen && r.tool_identity == sha256_hex(call_id.as_bytes())
        })
        .expect("codex observation")
        .execution_id
        .clone()
}

pub(super) fn send_codex_message(
    fixture: &RunFixture,
    runtime_id: &str,
    pending: &CodexPendingRequestMap,
    shared_runtime: &SharedCodexRuntime,
    message: &Value,
) {
    handle_shared_codex_app_server_message(
        message,
        &fixture.state,
        runtime_id,
        pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_successor_reusing_selected_item_id_completes_normally() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        initial_run_id,
        full_selector,
        runtime_id,
        initial_dir,
        thread,
        initial_call,
        shared_runtime,
        rx,
        _shared_input,
    ) = super::causal_request::setup_selected_live_codex_fixture(
        "selected-r10-ord-after-sel",
        MailboxTestMode::Full,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"
    );
    let turn1_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation
    };

    // Turn 1: register (SelectedLaunch) and settle the selected FULL launch.
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        &initial_call,
        &initial_run_id,
        &initial_dir,
        &full_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "Turn 1 selected FULL must admit: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    send_codex_message(
        &fixture,
        &runtime_id,
        &pending,
        &shared_runtime,
        &codex_cmd_completed(
            &thread,
            Some("selected-r10-ord-after-sel-turn"),
            &initial_call,
            &cwd,
            &full_cmd,
            0,
            &format!("RUN {}\n", test_run_display_path(&initial_dir)),
        ),
    );

    // Turn 2: ordinary `cargo test --lib` reuses the settled selected launch's
    // item ID and finishes with a RUN-less Turn 2 completion + legacy duplicate.
    let turn2_gen = turn1_gen + 1;
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        turn2_gen,
        Some("r10-ord-turn-2"),
        None,
    );
    let ord_test_cmd = "cargo test --lib";
    for msg in [
        codex_cmd_started(
            &thread,
            Some("r10-ord-turn-2"),
            &initial_call,
            &cwd,
            ord_test_cmd,
        ),
        codex_cmd_completed(
            &thread,
            Some("r10-ord-turn-2"),
            &initial_call,
            &cwd,
            ord_test_cmd,
            0,
            "test result: ok. 1 passed; 0 failed;\n",
        ),
    ] {
        send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, &msg);
    }
    assert!(
        !shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(&initial_call),
        "ordinary cargo test reusing a settled selected item ID must retire its active call"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let t2_obs = inner
            .test_run_observations
            .values()
            .find(|row| {
                row.turn_generation == turn2_gen
                    && row.tool_identity == sha256_hex(initial_call.as_bytes())
            })
            .expect("Turn 2 ordinary observation");
        assert!(t2_obs.summary.ended_at.is_some());
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index]
                .session
                .messages
                .iter()
                .any(|message| {
                    matches!(
                        message,
                        Message::Command { command, status, .. }
                            if command == ord_test_cmd && *status == CommandStatus::Success
                    )
                })
        );
    }
    // Legacy mirror of Turn 2 ordinary test stays a no-op.
    send_codex_message(
        &fixture,
        &runtime_id,
        &pending,
        &shared_runtime,
        &codex_legacy_completed(
            &thread,
            Some("r10-ord-turn-2"),
            &initial_call,
            &cwd,
            ord_test_cmd,
            0,
            "test result: ok. 1 passed; 0 failed;\n",
        ),
    );
    // R15 Medium 1: ordinary `node scripts/test-launcher.mjs summary <dir>`
    // reusing `initial_call` emits `results: <initial_dir>/results.json`. Both
    // active-turn and idle-legacy (right after `turn/completed`) completions
    // must reach `Success` with their output instead of being dropped.
    let summary_cmd = format!(
        "node scripts/test-launcher.mjs summary {}",
        test_run_display_path(&initial_dir)
    );
    let summary_out = format!(
        "results: {}/results.json\n",
        test_run_display_path(&initial_dir)
    );
    let sum_active_gen = turn2_gen + 1;
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        sum_active_gen,
        Some("r16-summary-active"),
        None,
    );
    for msg in [
        codex_cmd_started(
            &thread,
            Some("r16-summary-active"),
            &initial_call,
            &cwd,
            &summary_cmd,
        ),
        codex_cmd_completed(
            &thread,
            Some("r16-summary-active"),
            &initial_call,
            &cwd,
            &summary_cmd,
            0,
            &summary_out,
        ),
    ] {
        send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, &msg);
    }
    assert!(
        !shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(&initial_call)
    );
    let mut idle_gen = sum_active_gen;
    for (idle_turn, cmd, out, expected_count) in [
        (
            "r16-summary-idle",
            summary_cmd.as_str(),
            summary_out.as_str(),
            2usize,
        ),
        (
            "r35-build-idle",
            "cargo build",
            "Finished `dev` profile",
            1usize,
        ),
    ] {
        idle_gen += 1;
        advance_selected_codex_turn(
            &fixture.state,
            &shared_runtime,
            &runner,
            idle_gen,
            Some(idle_turn),
            None,
        );
        send_codex_message(
            &fixture,
            &runtime_id,
            &pending,
            &shared_runtime,
            &codex_cmd_started(&thread, Some(idle_turn), &initial_call, &cwd, cmd),
        );
        {
            let mut sessions = shared_runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&runner).unwrap();
            shared.turn_id = None;
            shared.turn_started = false;
            shared.completed_turn_id = Some(idle_turn.to_owned());
        }
        send_codex_message(
            &fixture,
            &runtime_id,
            &pending,
            &shared_runtime,
            &codex_legacy_completed(&thread, Some(idle_turn), &initial_call, &cwd, cmd, 0, out),
        );
        let inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&runner).unwrap();
        let ok = inner.sessions[idx].session.messages.iter().filter(|m| {
            matches!(m, Message::Command { command, output, status, .. } if command == cmd && output == out && *status == CommandStatus::Success)
        }).count();
        assert_eq!(
            ok, expected_count,
            "idle-legacy {idle_turn} completion after settled FULL must finish its card"
        );
    }
    let sum_idle_gen = idle_gen;

    // Turn 3 -> Turn 4 (Codex R10 M1): an UNREGISTERED open foreground selected
    // FULL is carried across its turn boundary (no SelectedLaunch registration
    // exists, and carried.run_directory is None), then Turn 4 runs an ordinary
    // TURNLESS `ls` reusing the exact same item ID. `ls` must populate
    // launch_calls, retire cleanly, and leave Running without closing Turn 3's
    // open selected observation or carried check.
    let turn3_gen = sum_idle_gen + 1;
    let sender = owner(&fixture);
    let unreg_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r11-unregistered-open");
    let unreg_full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {unreg_selector}"
    );
    let unreg_call = "selected-r11-unreg-reuse-call";
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        turn3_gen,
        Some("r11-unreg-turn-3"),
        None,
    );
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    send(&codex_cmd_started(
        &thread,
        Some("r11-unreg-turn-3"),
        unreg_call,
        &cwd,
        &unreg_full_cmd,
    ));
    let t3_exec_id = find_codex_observation_exec_id(&fixture.state, turn3_gen, unreg_call);
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&t3_exec_id].selected_launch,
        "provider start must retain selected_launch"
    );
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r11-unreg-t3",
        unreg_call,
        &unreg_full_cmd,
        None,
    );

    let turn4_gen = turn3_gen + 1;
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        turn4_gen,
        Some("r11-unreg-turn-4"),
        None,
    );
    // Deliver a TURNLESS ordinary `ls` start and completion reusing `unreg_call`.
    let shell_cmd = "ls";
    send(&codex_cmd_started(
        &thread, None, unreg_call, &cwd, shell_cmd,
    ));
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(unreg_call),
        "confirmed turnless ordinary item/started must populate launch_calls.active"
    );
    send(&codex_cmd_completed(
        &thread,
        None,
        unreg_call,
        &cwd,
        shell_cmd,
        0,
        "Cargo.toml\n",
    ));
    drop(rx);
    assert!(
        !shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(unreg_call),
        "turnless ordinary ls reusing unregistered open selected item ID must retire"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations[&t3_exec_id]
                .summary
                .ended_at
                .is_none(),
            "turnless ordinary ls must NOT settle unregistered earlier selected FULL observation"
        );
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index].engram.carried_checks[0]
                .check
                .end
                .is_none(),
            "turnless ordinary ls must NOT settle unregistered earlier selected carried check"
        );
        assert!(
            inner.sessions[index]
                .engram
                .running_codex_tests
                .iter()
                .any(|running| {
                    running.key == unreg_call
                        && running.execution_id.as_deref() == Some(t3_exec_id.as_str())
                }),
            "turnless ordinary ls must NOT clear Turn 3's running_codex_tests overlap marker"
        );
        let runtime_token = inner.sessions[index].runtime.runtime_token();
        assert_eq!(
            engram_carried_running_key(
                &inner.sessions[index].engram,
                runtime_token.as_ref(),
                &engram_path_key(&canonical_root),
                "other-later-check-key",
            ),
            Some(unreg_call.to_owned()),
            "a later check under another item key must still see Turn 3's overlap after turnless ls"
        );
        assert!(
            inner.sessions[index]
                .session
                .messages
                .iter()
                .rev()
                .find(|message| matches!(message, Message::Command { command, .. } if command == shell_cmd))
                .is_some_and(|message| {
                    matches!(message, Message::Command { status: CommandStatus::Success, .. })
                }),
            "turnless ordinary ls card must leave Running and reach Success"
        );
    }

    // R14 High: Advance to an unrelated active Turn 5 with no call on
    // `unreg_call` and replay Turn 4's delayed turnless legacy `ls` terminal.
    // Classification must still run and drop it so Turn 3's open selected FULL
    // observation, carried check, and overlap marker remain intact.
    let turn5_gen = turn4_gen + 1;
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        turn5_gen,
        Some("r15-unrelated-turn-5"),
        None,
    );
    send_codex_message(
        &fixture,
        &runtime_id,
        &pending,
        &shared_runtime,
        &codex_legacy_completed(
            &thread,
            None,
            unreg_call,
            &cwd,
            shell_cmd,
            0,
            "Cargo.toml\n",
        ),
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner
                .test_run_observations
                .get(&t3_exec_id)
                .unwrap()
                .summary
                .ended_at
                .is_none()
        );
        assert!(
            inner.sessions[index].engram.carried_checks[0]
                .check
                .end
                .is_none()
        );
        assert!(
            inner.sessions[index]
                .engram
                .running_codex_tests
                .iter()
                .any(|r| {
                    r.key == unreg_call && r.execution_id.as_deref() == Some(t3_exec_id.as_str())
                })
        );
        let runtime_token = inner.sessions[index].runtime.runtime_token();
        assert_eq!(
            engram_carried_running_key(
                &inner.sessions[index].engram,
                runtime_token.as_ref(),
                &engram_path_key(&canonical_root),
                "other-later-check-key",
            ),
            Some(unreg_call.to_owned()),
            "later checks must still see Turn 3's overlap after delayed ordinary ls replay"
        );
    }

    // Turn 3's genuine completion settles its observation, carried check, and
    // overlap marker so later checks under other keys no longer see overlap.
    send(&codex_cmd_completed(
        &thread,
        Some("r11-unreg-turn-3"),
        unreg_call,
        &cwd,
        &unreg_full_cmd,
        0,
        "full gate passed\n",
    ));
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &t3_exec_id,
        unreg_call,
        true,
        "Turn 3's own terminal must settle Turn 3's unregistered selected FULL",
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        let runtime_token = inner.sessions[index].runtime.runtime_token();
        assert_eq!(
            engram_carried_running_key(
                &inner.sessions[index].engram,
                runtime_token.as_ref(),
                &engram_path_key(&canonical_root),
                "other-later-check-key",
            ),
            None,
            "later checks must see no overlap once Turn 3's selected FULL ends"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_earlier_settled_locator_duplicate_does_not_settle_open_retry() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        run_id_1,
        full_selector,
        runtime_id,
        dir_1,
        thread,
        reused_call,
        shared_runtime,
        rx,
        _shared_input,
    ) = super::causal_request::setup_selected_live_codex_fixture(
        "selected-r10-earlier-dup",
        MailboxTestMode::Full,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let full_stages = standard_full_stages_json();
    let full_unrun_stages: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
        .collect();
    let full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"
    );
    let turn1_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation
    };

    // Turn 1: register (SelectedLaunch) and settle `run_id_1`.
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        &reused_call,
        &run_id_1,
        &dir_1,
        &full_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "Turn 1 must admit: {ack}");
    let t1_exec_id = ack["causalBinding"]["executionId"]
        .as_str()
        .unwrap()
        .to_owned();
    send_codex_message(
        &fixture,
        &runtime_id,
        &pending,
        &shared_runtime,
        &codex_cmd_completed(
            &thread,
            Some("selected-r10-earlier-dup-turn"),
            &reused_call,
            &cwd,
            &full_cmd,
            1,
            &format!("RUN {}\n", test_run_display_path(&dir_1)),
        ),
    );
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&t1_exec_id]
            .summary
            .ended_at
            .is_some()
    );

    // Turn 2: same-command retry `run_id_2` registered (binding `row.artifact`
    // to `dir_2`) and carried with PRODUCTION shape (`carried.run_directory: None`).
    let turn2_gen = turn1_gen + 1;
    let sender = owner(&fixture);
    let retry_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r11-retry-prod-carry");
    let retry_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {retry_selector}"
    );
    let (run_id_2, dir_2) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&retry_selector),
        &full_stages,
        &full_unrun_stages,
    );
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        turn2_gen,
        Some("r10-dup-turn-2"),
        None,
    );
    send_codex_message(
        &fixture,
        &runtime_id,
        &pending,
        &shared_runtime,
        &codex_cmd_started(
            &thread,
            Some("r10-dup-turn-2"),
            &reused_call,
            &cwd,
            &retry_cmd,
        ),
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        &reused_call,
        &run_id_2,
        &dir_2,
        &retry_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "Turn 2 retry must admit: {ack}"
    );
    let t2_exec_id = ack["causalBinding"]["executionId"]
        .as_str()
        .unwrap()
        .to_owned();
    // Carry Turn 2 with production `run_directory: None`!
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r11-dup-t2",
        &reused_call,
        &retry_cmd,
        None,
    );

    // Phase 1 (Codex R10 M2): session is IDLE (`turn_started == false`).
    // Deliver settled Turn 1's `dir_1` duplicate (both typed and legacy) with
    // `retry_cmd` text so command matching alone would match Turn 2.
    let idle_gen = turn2_gen + 1;
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        idle_gen,
        None,
        None,
    );
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let next_turn = |g: u64, t: Option<&str>| {
        advance_selected_codex_turn(&fixture.state, &shared_runtime, &runner, g, t, None);
    };
    let dir1_run = format!("RUN {}\n", test_run_display_path(&dir_1));
    let settled_t1_dups = [
        codex_cmd_completed(
            &thread,
            Some("selected-r10-earlier-dup-turn"),
            &reused_call,
            &cwd,
            &retry_cmd,
            1,
            &dir1_run,
        ),
        codex_legacy_completed(&thread, None, &reused_call, &cwd, &retry_cmd, 1, &dir1_run),
        // Outputless (no-RUN) typed and legacy mirrors of settled Turn 1
        // (`full_cmd`) must be dropped without touching open Turn 2.
        codex_cmd_completed(
            &thread,
            Some("selected-r10-earlier-dup-turn"),
            &reused_call,
            &cwd,
            &full_cmd,
            1,
            "",
        ),
        codex_legacy_completed(&thread, None, &reused_call, &cwd, &full_cmd, 1, ""),
    ];
    for msg in &settled_t1_dups {
        send(msg);
    }
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &t2_exec_id,
        &reused_call,
        false,
        "settled Turn 1 RUN duplicate while IDLE must NOT settle Turn 2",
    );

    // Phase 2: Turn 3 active (`explicit_earlier_turn` and `active_call_mismatch`).
    // Settled Turn 1 `dir_1` duplicates must still be no-ops.
    let turn3_gen = idle_gen + 1;
    next_turn(turn3_gen, Some("r10-dup-turn-3"));
    send(&codex_cmd_started(
        &thread,
        Some("r10-dup-turn-3"),
        &reused_call,
        &cwd,
        "cargo test --lib",
    ));
    for msg in &settled_t1_dups {
        send(msg);
    }
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &t2_exec_id,
        &reused_call,
        false,
        "settled Turn 1 duplicate during Turn 3 must NOT settle Turn 2",
    );

    // Phase 3 (Claude R10 M1): genuine Turn 2 terminal carrying `dir_2` while
    // `carried.run_directory == None` must settle BOTH Turn 2's observation AND
    // its carried check AND remove its `running_codex_tests` marker.
    send(&codex_cmd_completed(
        &thread,
        Some("r10-dup-turn-2"),
        &reused_call,
        &cwd,
        &retry_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&dir_2)),
    ));
    drop(rx);
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &t2_exec_id,
        &reused_call,
        true,
        "genuine Turn 2 RUN terminal must settle obs, carry, and running marker",
    );
    // Phase 4 (Architect R15 ruling): distinct selector S3 on `reused_call`
    // settles ONCE on a late outputless terminal; identical-command collision
    // (S3 settled + S3 open) stays refused.
    let s3_sel = append_selected_full_selector(&fixture, &sender, &runner, "r16-distinct-s3");
    let s3_cmd =
        format!("node scripts/test-launcher.mjs full --input commit --request-message-id {s3_sel}");
    let s3_term = codex_cmd_completed(
        &thread,
        None,
        &reused_call,
        &cwd,
        &s3_cmd,
        0,
        "passed without RUN\n",
    );
    let t4_gen = turn3_gen + 1;
    next_turn(t4_gen, Some("r16-s3"));
    send(&codex_cmd_started(
        &thread,
        Some("r16-s3"),
        &reused_call,
        &cwd,
        &s3_cmd,
    ));
    let s3_exec_id = find_codex_observation_exec_id(&fixture.state, t4_gen, &reused_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r16-s3-carry",
        &reused_call,
        &s3_cmd,
        None,
    );
    next_turn(t4_gen + 1, None);
    send(&s3_term);
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &s3_exec_id,
        &reused_call,
        true,
        "distinct selector S3 outputless terminal must settle once",
    );
    let t6_gen = t4_gen + 2;
    next_turn(t6_gen, Some("r16-s3-dup"));
    send(&codex_cmd_started(
        &thread,
        Some("r16-s3-dup"),
        &reused_call,
        &cwd,
        &s3_cmd,
    ));
    let s3_dup_exec_id = find_codex_observation_exec_id(&fixture.state, t6_gen, &reused_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r16-s3-dup-carry",
        &reused_call,
        &s3_cmd,
        None,
    );
    next_turn(t6_gen + 1, None);
    send(&s3_term);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations[&s3_dup_exec_id]
                .summary
                .ended_at
                .is_none()
        );
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .engram
                .carried_checks
                .iter()
                .any(|c| c.check.end.is_none())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisional_foreground_selected_turnless_terminal_blocks_dead_admission() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        _initial_run_id,
        full_selector,
        runtime_id,
        _initial_dir,
        thread,
        _initial_call,
        shared_runtime,
        rx,
        _shared_input,
    ) = super::causal_request::setup_selected_live_codex_fixture(
        "selected-r10-prov-term",
        MailboxTestMode::Full,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let full_stages = standard_full_stages_json();
    let full_unrun_stages: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
        .collect();
    let full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"
    );
    let base_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation
    };

    // Part A: unique foreground selected provisional start + matching turnless
    // terminal before turn confirmation retires the call and refuses waiting POST 409.
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let make_post = |call: &str, run_id: &str, dir: &FsPath| {
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .header("x-termal-codex-thread", &thread)
            .header("x-termal-codex-call", call)
            .body(Body::from(
                json!({
                    "runId": run_id,
                    "runDirectory": test_run_display_path(dir),
                    "requestMessageId": full_selector,
                })
                .to_string(),
            ))
            .unwrap()
    };
    let prov_gen = base_gen + 1;
    let dead_call = "selected-r10-prov-dead-call";
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        prov_gen,
        None,
        Some("r10-prov-dead-req"),
    );
    send(&json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}));
    let (dead_run_id, dead_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let router = app_router(fixture.state.clone());
    let req = make_post(dead_call, &dead_run_id, &dead_dir);
    let waiting_post = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    tokio::task::yield_now().await;
    for msg in [
        codex_cmd_started(
            &thread,
            Some("r10-prov-dead-turn"),
            dead_call,
            &cwd,
            &full_cmd,
        ),
        codex_cmd_completed(
            &thread,
            None,
            dead_call,
            &cwd,
            &full_cmd,
            1,
            "early launcher exit before registration\n",
        ),
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r10-prov-dead-turn"}}}),
    ] {
        send(&msg);
    }
    let (status, body) = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, waiting_post)
        .await
        .expect("waiting POST must settle promptly after provisional terminal replay")
        .unwrap();
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "dead launcher must get 409: {body}"
    );
    assert!(
        !shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(dead_call)
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(!inner.test_run_registrations.contains_key(&dead_run_id));
        let obs_id = inner
            .test_run_observations
            .values()
            .find(|row| {
                row.turn_generation == prov_gen
                    && row.tool_identity == sha256_hex(dead_call.as_bytes())
            })
            .expect("confirmed provisional foreground observation")
            .execution_id
            .clone();
        let obs = inner.test_run_observations.remove(&obs_id).unwrap();
        assert!(obs.summary.ended_at.is_some());
        // R15 Medium 2: move the settled unregistered predecessor into
        // `test_run_compacted` just as normal history compaction does; Part B
        // must still recognize it and reject the stale outputless mirror.
        let minimal = test_run_minimal_observation(obs);
        let summary = minimal.summary.clone();
        inner.test_run_compacted.insert(
            summary.run_id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                request_stamp: None,
                results_stamp: None,
                registration: None,
                observations: vec![minimal],
                artifact_unavailable: true,
                summary,
                reason: "compacted settled predecessor".to_owned(),
                artifact_conflict: false,
            },
        );
    }

    // Parts A2 & A3 (Codex R20 & R21 Medium): id-less turn/started + turnless
    // selected FULL start (no capture) + matching tagged terminal before turn
    // confirmation, both with a prior wrong provisional tag (A2) and when the
    // matching terminal is the very first tagged frame before the POST (A3).
    for (offset, with_wrong_provisional) in [(1u64, true), (2u64, false)] {
        let case_gen = prov_gen + offset;
        let turnless_dead_call = format!("selected-r21-prov-turnless-dead-{offset}");
        let req_id = format!("r21-prov-turnless-req-{offset}");
        let confirmed_turn = format!("r21-confirmed-dead-turn-{offset}");
        advance_selected_codex_turn(
            &fixture.state,
            &shared_runtime,
            &runner,
            case_gen,
            None,
            Some(&req_id),
        );
        send(&json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}));
        send(&codex_cmd_started(
            &thread,
            None,
            &turnless_dead_call,
            &cwd,
            &full_cmd,
        ));
        if with_wrong_provisional {
            send(&codex_cmd_started(
                &thread,
                Some("r21-wrong-provisional-turn"),
                "r21-stale-foreign-item",
                &cwd,
                "echo stale",
            ));
        } else {
            send(&codex_cmd_completed(
                &thread,
                Some(&confirmed_turn),
                &turnless_dead_call,
                &cwd,
                &full_cmd,
                1,
                "early exit before POST\n",
            ));
        }
        let (dead2_run_id, dead2_dir) = write_running_full_run(
            &fixture,
            &cwd,
            &runner,
            Some(&full_selector),
            &full_stages,
            &full_unrun_stages,
        );
        while rx.try_recv().is_ok() {}
        let router2 = app_router(fixture.state.clone());
        let req2 = make_post(&turnless_dead_call, &dead2_run_id, &dead2_dir);
        let waiting_post2 =
            tokio::spawn(async move { request_json::<Value>(&router2, req2).await });
        tokio::task::yield_now().await;
        if with_wrong_provisional {
            send(&codex_cmd_completed(
                &thread,
                Some(&confirmed_turn),
                &turnless_dead_call,
                &cwd,
                &full_cmd,
                1,
                "early exit\n",
            ));
        } else {
            // Wait deterministically until the POST parks on the pending-handshake
            // Notify or settles prematurely before turn confirmation.
            tokio::time::timeout(phase_sync::DEADLOCK_GUARD, async {
                loop {
                    if let Ok(PersistRequest::Fence(fence)) = rx.try_recv() {
                        batch.accept(PersistRequest::Fence(fence));
                        super::causal_request::typed_ack_persist(
                            &fixture.state,
                            &mut cache,
                            &mut batch,
                        );
                    }
                    let parked = shared_runtime.sessions.lock().unwrap()[&runner]
                        .launch_calls
                        .has_waiter();
                    if parked || waiting_post2.is_finished() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("POST must park on pending handshake or settle");
            assert!(
                !waiting_post2.is_finished(),
                "POST must not admit before turn confirmation when terminal is queued"
            );
        }
        send(
            &json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": confirmed_turn}}}),
        );
        let (status2, body2) = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, async {
            loop {
                if let Ok(PersistRequest::Fence(fence)) = rx.try_recv() {
                    batch.accept(PersistRequest::Fence(fence));
                    super::causal_request::typed_ack_persist(
                        &fixture.state,
                        &mut cache,
                        &mut batch,
                    );
                }
                if waiting_post2.is_finished() {
                    break waiting_post2.await.unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiting POST2 must settle promptly");
        assert_eq!(
            status2,
            StatusCode::CONFLICT,
            "dead turnless FULL ({offset}): {body2}"
        );
        assert!(
            !shared_runtime.sessions.lock().unwrap()[&runner]
                .launch_calls
                .has_active_call(&turnless_dead_call)
        );
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(&dead2_run_id)
        );
    }

    // Part B: positive control live retry + foreign-turn terminal isolation +
    // reused-item turnless RUN-less ambiguity fence still admits with 201.
    let retry_gen = prov_gen + 3;
    advance_selected_codex_turn(
        &fixture.state,
        &shared_runtime,
        &runner,
        retry_gen,
        None,
        Some("r10-prov-retry-req"),
    );
    for msg in [
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}),
        codex_cmd_started(
            &thread,
            Some("r10-prov-retry-turn"),
            dead_call,
            &cwd,
            &full_cmd,
        ),
        codex_cmd_completed(
            &thread,
            Some("r21-foreign-turn"),
            dead_call,
            &cwd,
            &full_cmd,
            1,
            "foreign turn\n",
        ),
        codex_cmd_completed(
            &thread,
            None,
            dead_call,
            &cwd,
            &full_cmd,
            1,
            "ambiguous turnless mirror without RUN locator\n",
        ),
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r10-prov-retry-turn"}}}),
    ] {
        send(&msg);
    }
    let retry_exec_id = find_codex_observation_exec_id(&fixture.state, retry_gen, dead_call);
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&retry_exec_id]
            .summary
            .ended_at
            .is_none()
    );
    let (retry_run_id, retry_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        dead_call,
        &retry_run_id,
        &retry_dir,
        &full_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "live retry must admit: {ack}");
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(ack["causalBinding"]["executionId"], retry_exec_id);

    // Part C (Codex R22 Medium): the mismatched-tag replay exception is FULL-only;
    // a queued mismatched-tag foreground selected `focused` completion must NOT
    // replay to earlier-execution routing and settle an earlier open execution.
    let next_turn = |g: u64, t: Option<&str>, req: Option<&str>| {
        advance_selected_codex_turn(&fixture.state, &shared_runtime, &runner, g, t, req);
    };
    let fg1_gen = retry_gen + 1;
    let fg_call = "selected-r23-fg-focused-call";
    let fg_cmd = format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {full_selector} -- cargo test --lib"
    );
    next_turn(fg1_gen, Some("r23-fg-t1"), None);
    send(&codex_cmd_started(
        &thread,
        Some("r23-fg-t1"),
        fg_call,
        &cwd,
        &fg_cmd,
    ));
    let fg1_exec_id = find_codex_observation_exec_id(&fixture.state, fg1_gen, fg_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r23-fg-t1-carry",
        fg_call,
        &fg_cmd,
        None,
    );
    let fg2_gen = fg1_gen + 1;
    next_turn(fg2_gen, None, Some("r23-fg-t2-req"));
    for msg in [
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}),
        codex_cmd_started(&thread, Some("r23-fg-t2"), fg_call, &cwd, &fg_cmd),
        codex_cmd_completed(
            &thread,
            Some("r23-fg-foreign"),
            fg_call,
            &cwd,
            &fg_cmd,
            1,
            "foreign foreground focused\n",
        ),
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r23-fg-t2"}}}),
    ] {
        send(&msg);
    }
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations[&fg1_exec_id]
                .summary
                .ended_at
                .is_none(),
            "foreground selected focused mismatched-tag replay must not settle earlier observation"
        );
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .engram
                .carried_checks
                .iter()
                .any(|c| c.check.key == fg_call && c.check.end.is_none()),
            "foreground selected focused mismatched-tag replay must not settle earlier carried check"
        );
    }

    // Part D (Codex R23 M1 / Architect R24): turnless foreground selected `focused`
    // + wrong provisional tag buffers matching tagged completion: authentic terminal
    // retires the call -> 409 with selector unconsumed; foreign tag leaves live call
    // intact so a live focused retry admits 201 reusing the same selector.
    let sender = owner(&fixture);
    let fg_selector = append_selected_selector(
        &fixture,
        &sender,
        &runner,
        "r24-focused",
        MailboxTestMode::Focused,
    );
    let fg_live_cmd = format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {fg_selector} -- cargo test -j 8 --bin termal -- tests::test_runs::test_run_registration::native_completion:: --test-threads=2"
    );
    let write_focused_run = || {
        let id = format!("test-{}", Uuid::new_v4());
        let stages = json!([{"name": "focused", "command": "cargo", "args": ["test", "-j", "8", "--bin", "termal", "--", "tests::test_runs::test_run_registration::native_completion::", "--test-threads=2"]}]);
        let req = json!({"root": cwd, "owner": runner, "full": false, "input": "commit", "detached": false, "started": test_run_timestamp(), "creatorPid": std::process::id(), "requestMessageId": fg_selector, "stages": stages});
        let dir = write_run(
            &fixture.runs_dir(),
            &id,
            req,
            Some(json!({"state": "running", "stages": [{"name": "focused", "state": "unrun"}]})),
        );
        (id, dir)
    };
    let d1_gen = fg2_gen + 1;
    let fg_dead_call = "selected-r24-fg-turnless-dead";
    next_turn(d1_gen, None, Some("r24-fg-dead-req"));
    send(&json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}));
    send(&codex_cmd_started(
        &thread,
        None,
        fg_dead_call,
        &cwd,
        &fg_live_cmd,
    ));
    send(&codex_cmd_started(
        &thread,
        Some("r24-fg-wrong-prov"),
        "r24-fg-stale-item",
        &cwd,
        "echo stale",
    ));
    let (fg_dead_id, fg_dead_dir) = write_focused_run();
    while rx.try_recv().is_ok() {}
    let fg_router = app_router(fixture.state.clone());
    let fg_req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", fg_dead_call)
        .body(Body::from(
            json!({"runId": fg_dead_id, "runDirectory": test_run_display_path(&fg_dead_dir), "requestMessageId": fg_selector}).to_string(),
        ))
        .unwrap();
    let fg_wait = tokio::spawn(async move { request_json::<Value>(&fg_router, fg_req).await });
    tokio::task::yield_now().await;
    send(&codex_cmd_completed(
        &thread,
        Some("r24-fg-confirmed"),
        fg_dead_call,
        &cwd,
        &fg_live_cmd,
        1,
        "focused exited\n",
    ));
    send(
        &json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r24-fg-confirmed"}}}),
    );
    let (fg_status, fg_body) = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, async {
        loop {
            if let Ok(PersistRequest::Fence(fence)) = rx.try_recv() {
                batch.accept(PersistRequest::Fence(fence));
                super::causal_request::typed_ack_persist(&fixture.state, &mut cache, &mut batch);
            }
            if fg_wait.is_finished() {
                break fg_wait.await.unwrap();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("waiting focused POST must settle");
    assert_eq!(
        fg_status,
        StatusCode::CONFLICT,
        "dead turnless focused must get 409: {fg_body}"
    );
    assert!(
        !shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(fg_dead_call)
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(&fg_dead_id)
    );

    let d2_gen = d1_gen + 1;
    let fg_live_call = "selected-r24-fg-turnless-live";
    next_turn(d2_gen, None, Some("r24-fg-live-req"));
    for msg in [
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}),
        codex_cmd_started(&thread, None, fg_live_call, &cwd, &fg_live_cmd),
        codex_cmd_started(
            &thread,
            Some("r24-fg-wrong-prov-2"),
            "r24-fg-stale-item-2",
            &cwd,
            "echo stale",
        ),
        codex_cmd_completed(
            &thread,
            Some("r24-fg-foreign-only"),
            fg_live_call,
            &cwd,
            &fg_live_cmd,
            1,
            "foreign focused\n",
        ),
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r24-fg-live-turn"}}}),
    ] {
        send(&msg);
    }
    let fg_live_exec = find_codex_observation_exec_id(&fixture.state, d2_gen, fg_live_call);
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(fg_live_call)
    );
    let (fg_live_id, fg_live_dir) = write_focused_run();
    let (fg_live_status, fg_live_ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        fg_live_call,
        &fg_live_id,
        &fg_live_dir,
        &fg_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(
        fg_live_status,
        StatusCode::CREATED,
        "live focused retry with unconsumed selector must admit: {fg_live_ack}"
    );
    assert_eq!(fg_live_ack["causalBinding"]["executionId"], fg_live_exec);

    // Part E (Codex R23 M2 / Architect R24): >64 KiB reserved compaction preserves
    // `method` for both `item/completed` and `codex/event/item_completed`, settling
    // only the locator-proven earlier FULL execution and carry exactly once.
    let pad = "p".repeat(65 * 1024);
    for (idx, legacy_wire) in [(0u64, false), (1u64, true)] {
        let e1_gen = d2_gen + 1 + idx * 2;
        let e_call = format!("selected-r24-compact-call-{idx}");
        let e_sel = append_selected_full_selector(
            &fixture,
            &sender,
            &runner,
            &format!("r24-compact-{idx}"),
        );
        let e_cmd = format!(
            "node scripts/test-launcher.mjs full --input commit --request-message-id {e_sel}"
        );
        let e1_turn = format!("r24-compact-t1-{idx}");
        next_turn(e1_gen, Some(&e1_turn), None);
        send(&codex_cmd_started(
            &thread,
            Some(&e1_turn),
            &e_call,
            &cwd,
            &e_cmd,
        ));
        let (e1_run_id, e1_dir) = write_running_full_run(
            &fixture,
            &cwd,
            &runner,
            Some(&e_sel),
            &full_stages,
            &full_unrun_stages,
        );
        let (e1_status, _) = post_selected_registration_through_fences(
            &fixture.state,
            &runner,
            &thread,
            &e_call,
            &e1_run_id,
            &e1_dir,
            &e_sel,
            &rx,
            &mut cache,
            &mut batch,
        )
        .await;
        assert_eq!(e1_status, StatusCode::CREATED);
        let e1_exec = find_codex_observation_exec_id(&fixture.state, e1_gen, &e_call);
        push_selected_carried_check(
            &fixture.state,
            &runner,
            &canonical_root,
            &format!("r24-compact-carry-{idx}"),
            &e_call,
            &e_cmd,
            Some(e1_dir.clone()),
        );

        let e2_gen = e1_gen + 1;
        let e2_turn = format!("r24-compact-t2-{idx}");
        let big_output = format!("RUN {}\n{pad}\n", test_run_display_path(&e1_dir));
        let big_term = if legacy_wire {
            codex_legacy_completed(
                &thread,
                Some(&e1_turn),
                &e_call,
                &cwd,
                &e_cmd,
                0,
                &big_output,
            )
        } else {
            codex_cmd_completed(
                &thread,
                Some(&e1_turn),
                &e_call,
                &cwd,
                &e_cmd,
                0,
                &big_output,
            )
        };
        next_turn(e2_gen, None, Some(&format!("r24-compact-req-{idx}")));
        for msg in [
            json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}),
            codex_cmd_started(&thread, None, &e_call, &cwd, &e_cmd),
            big_term.clone(),
            json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": e2_turn}}}),
        ] {
            send(&msg);
        }
        let e2_exec = find_codex_observation_exec_id(&fixture.state, e2_gen, &e_call);
        assert_selected_execution_state(
            &fixture.state,
            &runner,
            &e1_exec,
            &e_call,
            true,
            "compacted >64KiB terminal must settle earlier FULL once",
        );
        assert!(
            fixture.state.inner.lock().unwrap().test_run_observations[&e2_exec]
                .summary
                .ended_at
                .is_none()
        );
        assert!(
            shared_runtime.sessions.lock().unwrap()[&runner]
                .launch_calls
                .has_active_call(&e_call)
        );
        // Duplicate delivery must remain a no-op on the live successor.
        send(&big_term);
        assert!(
            fixture.state.inner.lock().unwrap().test_run_observations[&e2_exec]
                .summary
                .ended_at
                .is_none()
        );
        assert!(
            shared_runtime.sessions.lock().unwrap()[&runner]
                .launch_calls
                .has_active_call(&e_call)
        );
    }

    // Truncated (>256 KiB) deferred earlier terminal cannot establish locator
    // ownership or artifact evidence when multiple matching earlier executions
    // share the reused item ID.
    let cut_sel = append_selected_full_selector(&fixture, &sender, &runner, "r25-cut-ambig");
    let cut_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {cut_sel}"
    );
    let cut_call = "selected-r25-cut-call";
    let cut1_gen = d2_gen + 5;
    next_turn(cut1_gen, Some("r25-cut-t1"), None);
    send(&codex_cmd_started(
        &thread,
        Some("r25-cut-t1"),
        cut_call,
        &cwd,
        &cut_cmd,
    ));
    let (cut1_run_id, cut1_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&cut_sel),
        &full_stages,
        &full_unrun_stages,
    );
    let (cut1_status, _) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        cut_call,
        &cut1_run_id,
        &cut1_dir,
        &cut_sel,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(cut1_status, StatusCode::CREATED);
    let cut1_exec = find_codex_observation_exec_id(&fixture.state, cut1_gen, cut_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r25-cut-carry",
        cut_call,
        &cut_cmd,
        Some(cut1_dir.clone()),
    );
    let cut2_gen = cut1_gen + 1;
    next_turn(cut2_gen, Some("r25-cut-t2"), None);
    send(&codex_cmd_started(
        &thread,
        Some("r25-cut-t2"),
        cut_call,
        &cwd,
        &cut_cmd,
    ));
    let cut2_exec = find_codex_observation_exec_id(&fixture.state, cut2_gen, cut_call);
    let cut3_gen = cut2_gen + 1;
    let cut_output = format!(
        "RUN {}\n{}\n",
        test_run_display_path(&cut1_dir),
        "q".repeat(256 * 1024 + 64)
    );
    next_turn(cut3_gen, None, Some("r25-cut-req"));
    for msg in [
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}),
        codex_cmd_started(&thread, None, cut_call, &cwd, &cut_cmd),
        codex_cmd_completed(
            &thread,
            Some("r25-cut-t1"),
            cut_call,
            &cwd,
            &cut_cmd,
            0,
            &cut_output,
        ),
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r25-cut-t3"}}}),
    ] {
        send(&msg);
    }
    let cut3_exec = find_codex_observation_exec_id(&fixture.state, cut3_gen, cut_call);
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &cut1_exec,
        cut_call,
        false,
        "truncated >256 KiB deferred terminal must not settle ambiguous earlier FULL",
    );
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&cut2_exec]
            .summary
            .ended_at
            .is_none()
    );
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&cut3_exec]
            .summary
            .ended_at
            .is_none()
    );
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(cut_call)
    );
    drop(rx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_registered_full_and_idle_in_progress_selected_terminals() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        _initial_run_id,
        full_selector,
        runtime_id,
        _initial_dir,
        thread,
        _initial_call,
        shared_runtime,
        rx,
        _shared_input,
    ) = super::causal_request::setup_selected_live_codex_fixture(
        "selected-r12-ord-and-inprog",
        MailboxTestMode::Full,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let full_stages = standard_full_stages_json();
    let full_unrun_stages: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
        .collect();
    let ordinary_cmd = "node scripts/test-launcher.mjs full --input commit";
    let base_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation
    };

    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let next_turn = |g: u64, t: Option<&str>| {
        advance_selected_codex_turn(&fixture.state, &shared_runtime, &runner, g, t, None);
    };

    // Part A1: ordinary registered FULL (causal_binding: None, artifact: None,
    // carried run_directory: None) finishes while IDLE with typed item/completed
    // carrying RUN <dir>; subsequent legacy mirror is a no-op.
    let ord1_gen = base_gen + 1;
    let ord1_call = "ordinary-r12-idle-call";
    next_turn(ord1_gen, Some("r12-ord-turn-1"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-ord-turn-1"),
        ord1_call,
        &cwd,
        ordinary_cmd,
    ));
    let (ord1_run_id, ord1_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        None,
        &full_stages,
        &full_unrun_stages,
    );
    {
        while rx.try_recv().is_ok() {}
        let router = app_router(fixture.state.clone());
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"runId": ord1_run_id, "runDirectory": test_run_display_path(&ord1_dir)})
                    .to_string(),
            ))
            .unwrap();
        let post = tokio::spawn(async move { request_json::<Value>(&router, req).await });
        let fence = loop {
            match rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
                PersistRequest::Delta => continue,
                PersistRequest::Fence(fence) => break fence,
                _ => panic!("expected ordinary registration fence"),
            }
        };
        batch.accept(PersistRequest::Fence(fence));
        super::causal_request::typed_ack_persist(&fixture.state, &mut cache, &mut batch);
        let (status, ack) = post.await.unwrap();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "ordinary FULL must register: {ack}"
        );
    }
    let ord1_exec_id = find_codex_observation_exec_id(&fixture.state, ord1_gen, ord1_call);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_registrations[&ord1_run_id]
                .causal_binding
                .is_none()
        );
        assert!(
            inner.test_run_observations[&ord1_exec_id]
                .artifact
                .is_none()
        );
    }
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r12-ord-1",
        ord1_call,
        ordinary_cmd,
        None,
    );
    let idle1_gen = ord1_gen + 1;
    next_turn(idle1_gen, None);
    // R15 Medium 3 + R16 Medium: seed unrelated live/compacted observations
    // (N=16) and registrations (M=6) and verify keyed index lookups perform 0
    // unrelated observation or registration visits in both `ByUnboundLocator`
    // settlement and active-turn `classify_codex_reused_terminal`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let template_obs = inner.test_run_observations[&ord1_exec_id].clone();
        let template_reg = inner.test_run_registrations[&ord1_run_id].clone();
        for n in 0..16usize {
            let mut obs = template_obs.clone();
            obs.execution_id = format!("unrelated-obs-{n}");
            obs.summary.run_id = format!("test-unrelated-obs-{n}");
            obs.summary.owner_session_id = Some(format!("other-session-{n}"));
            obs.artifact = None;
            if n < 8 {
                inner
                    .test_run_observations
                    .insert(obs.execution_id.clone(), obs);
            } else {
                let min = test_run_minimal_observation(obs);
                let summary = min.summary.clone();
                inner.test_run_compacted.insert(
                    summary.run_id.clone(),
                    TestRunCompacted {
                        compacted: true,
                        request_identity: None,
                        request_stamp: None,
                        results_stamp: None,
                        registration: None,
                        observations: vec![min],
                        artifact_unavailable: true,
                        summary,
                        reason: "unrelated compacted".to_owned(),
                        artifact_conflict: false,
                    },
                );
            }
        }
        for m in 0..6usize {
            let mut reg = template_reg.clone();
            reg.run_id = format!("test-unrelated-reg-{m}");
            reg.run_directory = format!("/tmp/unrelated-reg-{m}");
            reg.initiating_session_id = format!("other-reg-session-{m}");
            inner.test_run_registrations.insert(reg.run_id.clone(), reg);
        }
    }
    reset_codex_reused_terminal_operation_counts();
    send(&codex_cmd_completed(
        &thread,
        Some("r12-ord-turn-1"),
        ord1_call,
        &cwd,
        ordinary_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&ord1_dir)),
    ));
    let (obs_visits, reg_visits) = codex_reused_terminal_operation_counts();
    assert!(
        obs_visits <= 6 && reg_visits == 0,
        "keyed idle ByUnboundLocator + downstream + artifact lookup must skip unrelated history (obs={obs_visits}, reg={reg_visits})"
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let ord1 = inner.test_run_observations[&ord1_exec_id].clone();
        assert_eq!(
            ord1.artifact.as_ref().map(|a| a.run_id.as_str()),
            Some(ord1_run_id.as_str())
        );
        let ambig_tool = sha256_hex(b"r20-ambig-bucket");
        for (i, id) in ["r20-ambig-1", "r20-ambig-2"].into_iter().enumerate() {
            let mut dup = ord1.clone();
            dup.execution_id = id.to_owned();
            dup.turn_generation += 50 + i as u64;
            dup.tool_identity = ambig_tool.clone();
            dup.artifact = None;
            inner
                .test_run_observations
                .insert(dup.execution_id.clone(), dup);
        }
    }
    reset_codex_reused_terminal_operation_counts();
    fixture.state.observe_test_command_artifact(
        &runner,
        &EngramObservationProvenance::Ambient,
        "r20-ambig-bucket",
        ordinary_cmd,
        &format!("RUN {}\n", test_run_display_path(&ord1_dir)),
        false,
    );
    assert_eq!(codex_reused_terminal_operation_counts(), (2, 0));
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations["r20-ambig-1"]
                .artifact
                .is_none()
        );
        assert!(
            inner.test_run_observations["r20-ambig-2"]
                .artifact
                .is_none()
        );
    }
    // Routine ordinary `ls` with unique item ID visits (0, 0) end-to-end.
    next_turn(idle1_gen + 1, Some("r17-routine-ls"));
    reset_codex_reused_terminal_operation_counts();
    send(&codex_cmd_started(
        &thread,
        Some("r17-routine-ls"),
        "r17-unique-ls-call",
        &cwd,
        "ls",
    ));
    send(&codex_cmd_completed(
        &thread,
        Some("r17-routine-ls"),
        "r17-unique-ls-call",
        &cwd,
        "ls",
        0,
        "ok\n",
    ));
    assert_eq!(codex_reused_terminal_operation_counts(), (0, 0));
    // Reusing an ordinary item ID visits only its bucket and 0 unrelated registrations.
    next_turn(idle1_gen + 2, Some("r17-reuse-ord"));
    reset_codex_reused_terminal_operation_counts();
    send(&codex_cmd_started(
        &thread,
        Some("r17-reuse-ord"),
        ord1_call,
        &cwd,
        "cargo test --lib",
    ));
    send(&codex_cmd_completed(
        &thread,
        Some("r17-reuse-ord"),
        ord1_call,
        &cwd,
        "cargo test --lib",
        0,
        "ok\n",
    ));
    let (reuse_obs, reuse_reg) = codex_reused_terminal_operation_counts();
    assert!(
        reuse_obs <= 8 && reuse_reg == 0,
        "reused ordinary item + downstream must use keyed bucket (obs={reuse_obs}, reg={reuse_reg})"
    );
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &ord1_exec_id,
        ord1_call,
        true,
        "idle typed FULL",
    );

    // Part A2: ordinary registered FULL (causal_binding: None, artifact: None)
    // finishes during a successor turn with an explicit earlier-turn LEGACY
    // `codex/event/item_completed` carrying RUN <dir>.
    let ord2_gen = idle1_gen + 3;
    let ord2_call = "ordinary-r12-earlier-legacy-call";
    next_turn(ord2_gen, Some("r12-ord-turn-2"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-ord-turn-2"),
        ord2_call,
        &cwd,
        ordinary_cmd,
    ));
    let (ord2_run_id, ord2_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        None,
        &full_stages,
        &full_unrun_stages,
    );
    {
        while rx.try_recv().is_ok() {}
        let router = app_router(fixture.state.clone());
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"runId": ord2_run_id, "runDirectory": test_run_display_path(&ord2_dir)})
                    .to_string(),
            ))
            .unwrap();
        let post = tokio::spawn(async move { request_json::<Value>(&router, req).await });
        let fence = loop {
            match rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
                PersistRequest::Delta => continue,
                PersistRequest::Fence(fence) => break fence,
                _ => panic!("expected ordinary registration fence"),
            }
        };
        batch.accept(PersistRequest::Fence(fence));
        super::causal_request::typed_ack_persist(&fixture.state, &mut cache, &mut batch);
        let (status, ack) = post.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "ordinary FULL #2: {ack}");
    }
    let ord2_exec_id = find_codex_observation_exec_id(&fixture.state, ord2_gen, ord2_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r12-ord-2",
        ord2_call,
        ordinary_cmd,
        None,
    );
    let successor_gen = ord2_gen + 1;
    next_turn(successor_gen, Some("r12-ord-successor-turn"));
    send(&codex_legacy_completed(
        &thread,
        Some("r12-ord-turn-2"),
        ord2_call,
        &cwd,
        ordinary_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&ord2_dir)),
    ));
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &ord2_exec_id,
        ord2_call,
        true,
        "earlier-tagged legacy FULL #2",
    );

    // Part B (M2): idle `inProgress` snapshot does not consume; genuine terminal settles; mirror is no-op.
    let sel_gen = successor_gen + 1;
    let sel_call = "selected-r12-inprog-call";
    let sel_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"
    );
    next_turn(sel_gen, Some("r12-sel-inprog-turn"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-sel-inprog-turn"),
        sel_call,
        &cwd,
        &sel_cmd,
    ));
    let (sel_run_id, sel_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        sel_call,
        &sel_run_id,
        &sel_dir,
        &full_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "selected FULL must register: {ack}"
    );
    let sel_exec_id = ack["causalBinding"]["executionId"]
        .as_str()
        .unwrap()
        .to_owned();
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r12-sel-inprog",
        sel_call,
        &sel_cmd,
        None,
    );
    let idle2_gen = sel_gen + 1;
    next_turn(idle2_gen, None);
    // 1. Nonterminal `inProgress` snapshot while idle.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": thread,
            "turnId": "r12-sel-inprog-turn",
            "item": {
                "type": "commandExecution",
                "id": sel_call,
                "cwd": cwd,
                "command": sel_cmd,
                "status": "inProgress",
                "aggregatedOutput": format!("RUN {}\n", test_run_display_path(&sel_dir)),
            }
        }
    }));
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &sel_exec_id,
        sel_call,
        false,
        "idle inProgress",
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            !inner.sessions[idx]
                .engram
                .has_consumed_codex_terminal(&sel_exec_id)
        );
    }
    // 2. Genuine terminal settles cleanly.
    send(&codex_cmd_completed(
        &thread,
        Some("r12-sel-inprog-turn"),
        sel_call,
        &cwd,
        &sel_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&sel_dir)),
    ));
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &sel_exec_id,
        sel_call,
        true,
        "genuine terminal after inProgress",
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .engram
                .has_consumed_codex_terminal(&sel_exec_id)
        );
    }
    // 3. Subsequent duplicate legacy mirror is dropped as a no-op.
    send(&codex_legacy_completed(
        &thread,
        Some("r12-sel-inprog-turn"),
        sel_call,
        &cwd,
        &sel_cmd,
        1,
        &format!("RUN {}\n", test_run_display_path(&sel_dir)),
    ));
    drop(rx);
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_observations[&sel_exec_id]
            .summary
            .state,
        TestRunState::Passed,
        "duplicate mirror after genuine terminal must not overwrite settled state"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_settled_selected_terminals_and_uncarried_run_isolation() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        initial_run_id,
        full_selector,
        runtime_id,
        initial_dir,
        thread,
        initial_call,
        shared_runtime,
        rx,
        _shared_input,
    ) = super::causal_request::setup_selected_live_codex_fixture(
        "selected-r12-art-and-m4",
        MailboxTestMode::Full,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let full_stages = standard_full_stages_json();
    let full_unrun_stages: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
        .collect();
    let full_passed_stages = |started: &str, ended: &str| -> Vec<Value> {
        full_stages
            .as_array()
            .unwrap()
            .iter()
            .map(|stage| {
                json!({
                    "name": stage["name"],
                    "state": "passed",
                    "code": 0,
                    "command": ["cargo", "test"],
                    "started": started,
                    "ended": ended,
                    "tests": {"passed": 1, "failed": 0, "ignored": 0},
                })
            })
            .collect()
    };
    let full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"
    );
    let turn1_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation
    };

    // Part A (M1 active): Turn 1 settles on `initial_call`, then Turn 2 reuses
    // `initial_call` for a new registered selected FULL whose `results.json`
    // artifact scan completes BEFORE Turn 2's first provider `item/completed`.
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        &initial_call,
        &initial_run_id,
        &initial_dir,
        &full_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "Turn 1 admit: {ack}");
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let next_turn = |g: u64, t: Option<&str>| {
        advance_selected_codex_turn(&fixture.state, &shared_runtime, &runner, g, t, None);
    };
    send(&codex_cmd_completed(
        &thread,
        Some("selected-r12-art-and-m4-turn"),
        &initial_call,
        &cwd,
        &full_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&initial_dir)),
    ));

    let sender = owner(&fixture);
    let active_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r12-active-art");
    let active_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {active_selector}"
    );
    let turn2_gen = turn1_gen + 1;
    next_turn(turn2_gen, Some("r12-active-art-turn"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-active-art-turn"),
        &initial_call,
        &cwd,
        &active_cmd,
    ));
    let (active_run_id, active_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&active_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        &initial_call,
        &active_run_id,
        &active_dir,
        &active_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "Turn 2 admit: {ack}");
    let active_exec_id = ack["causalBinding"]["executionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let write_passed_results = |dir: &FsPath, run_id: &str, registered_at: &str| {
        let started = (engram_parse_time(registered_at).unwrap()
            + chrono::Duration::milliseconds(1))
        .to_rfc3339();
        let ended = (engram_parse_time(registered_at).unwrap() + chrono::Duration::milliseconds(2))
            .to_rfc3339();
        fs::write(
            dir.join("results.json"),
            serde_json::to_vec(&json!({
                "runId": run_id, "state": "passed", "started": started, "ended": ended, "exitCode": 0,
                "sourceIdBefore": launcher_source_id_fixture(), "sourceIdAfter": launcher_source_id_fixture(),
                "input": {
                    "kind": "commit", "commit": "a".repeat(40), "cleanBefore": true,
                    "after": {"commit": "a".repeat(40), "clean": true, "paths": []},
                    "outcome": "clean", "eligible": true,
                },
                "stages": full_passed_stages(&started, &ended),
            }))
            .unwrap(),
        )
        .unwrap();
    };
    let active_registered_at = fixture.state.inner.lock().unwrap().test_run_registrations
        [&active_run_id]
        .registered_at
        .clone();
    // Write terminal results.json and run the artifact scan BEFORE provider item/completed.
    write_passed_results(&active_dir, &active_run_id, &active_registered_at);
    fixture
        .state
        .refresh_test_runs_from("r12-active-artifact-scan");
    let active_native_before = {
        let inner = fixture.state.inner.lock().unwrap();
        let obs = &inner.test_run_observations[&active_exec_id];
        assert!(
            obs.summary.ended_at.is_some(),
            "artifact scan must set summary.ended_at before provider terminal"
        );
        assert_eq!(obs.summary.state, TestRunState::Passed);
        assert!(
            shared_runtime.sessions.lock().unwrap()[&runner]
                .launch_calls
                .has_active_call(&initial_call),
            "active call must still be open before provider terminal"
        );
        inner.test_run_registrations[&active_run_id]
            .native_completion
            .clone()
    };
    assert!(
        active_native_before.is_some(),
        "artifact scan must establish single native completion"
    );
    // Deliver first real provider terminal (even with exitCode 1) -> must retire
    // active call & finish card WITHOUT overwriting the settled Passed verdict.
    send(&codex_cmd_completed(
        &thread,
        Some("r12-active-art-turn"),
        &initial_call,
        &cwd,
        &active_cmd,
        1,
        &format!("RUN {}\n", test_run_display_path(&active_dir)),
    ));
    assert!(
        !shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(&initial_call),
        "first provider terminal after artifact scan must retire active call"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let obs = &inner.test_run_observations[&active_exec_id];
        assert_eq!(
            obs.summary.state,
            TestRunState::Passed,
            "first provider terminal must not overwrite artifact-settled Passed state"
        );
        assert_eq!(obs.summary.exit_code, Some(0));
        assert_eq!(
            inner.test_run_registrations[&active_run_id].native_completion, active_native_before,
            "single native completion must remain unchanged"
        );
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .has_consumed_codex_terminal(&active_exec_id)
        );
        assert!(
            inner.sessions[index]
                .session
                .messages
                .iter()
                .any(|message| {
                    matches!(
                        message,
                        Message::Command { command, status, .. }
                            if command == &active_cmd && *status != CommandStatus::Running
                    )
                }),
            "command card must leave Running on first provider terminal after artifact scan"
        );
    }
    // Delayed nonterminal `inProgress` snapshots (typed and legacy) arriving
    // after the first terminal while the turn remains visible must NOT reopen
    // the finished command card back to `Running`, and the subsequent genuine
    // terminal mirror must stay a no-op with the finished card intact.
    let active_run_line = format!("RUN {}\n", test_run_display_path(&active_dir));
    for (mut snapshot, ptr) in [
        (
            codex_cmd_completed(
                &thread,
                Some("r12-active-art-turn"),
                &initial_call,
                &cwd,
                &active_cmd,
                0,
                &active_run_line,
            ),
            "/params/item",
        ),
        (
            codex_legacy_completed(
                &thread,
                Some("r12-active-art-turn"),
                &initial_call,
                &cwd,
                &active_cmd,
                0,
                &active_run_line,
            ),
            "/params/msg/item",
        ),
    ] {
        let item = snapshot.pointer_mut(ptr).unwrap().as_object_mut().unwrap();
        item.insert("status".to_owned(), json!("inProgress"));
        item.remove("exitCode");
        send(&snapshot);
    }
    // Second duplicate terminal mirror is dropped as AlreadyHandled.
    send(&codex_legacy_completed(
        &thread,
        Some("r12-active-art-turn"),
        &initial_call,
        &cwd,
        &active_cmd,
        1,
        &active_run_line,
    ));
    {
        let inner = fixture.state.inner.lock().unwrap();
        let obs = &inner.test_run_observations[&active_exec_id];
        assert_eq!(
            (obs.summary.state, obs.summary.exit_code),
            (TestRunState::Passed, Some(0))
        );
        assert_eq!(
            inner.test_run_registrations[&active_run_id].native_completion,
            active_native_before
        );
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .engram
                .has_consumed_codex_terminal(&active_exec_id)
        );
        assert!(
            inner.sessions[idx]
                .session
                .messages
                .iter()
                .rev()
                .find(|m| matches!(m, Message::Command { command, .. } if command == &active_cmd))
                .is_some_and(|m| matches!(m, Message::Command { status, .. } if *status != CommandStatus::Running)),
            "delayed inProgress snapshot after terminal retirement must NOT reopen command card to Running"
        );
    }

    // Part B (M1 carried): carried selected FULL whose artifact scan sets
    // `summary.ended_at` before the first idle provider terminal arrives; the
    // first terminal closes its carry and overlap marker once without
    // overwriting its settled verdict, and a subsequent mirror is a no-op.
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let next_turn = |g: u64, t: Option<&str>| {
        advance_selected_codex_turn(&fixture.state, &shared_runtime, &runner, g, t, None);
    };
    let carried_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r12-carried-art");
    let carried_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {carried_selector}"
    );
    let carried_call = "selected-r12-carried-art-call";
    let turn3_gen = turn2_gen + 1;
    next_turn(turn3_gen, Some("r12-carried-art-turn"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-carried-art-turn"),
        carried_call,
        &cwd,
        &carried_cmd,
    ));
    let (carried_run_id, carried_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&carried_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        carried_call,
        &carried_run_id,
        &carried_dir,
        &carried_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "Turn 3 admit: {ack}");
    let carried_exec_id = ack["causalBinding"]["executionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let carried_registered_at = fixture.state.inner.lock().unwrap().test_run_registrations
        [&carried_run_id]
        .registered_at
        .clone();
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r12-carried-art",
        carried_call,
        &carried_cmd,
        None,
    );
    let idle3_gen = turn3_gen + 1;
    next_turn(idle3_gen, None);
    write_passed_results(&carried_dir, &carried_run_id, &carried_registered_at);
    fixture
        .state
        .refresh_test_runs_from("r12-carried-artifact-scan");
    let carried_native_before = {
        let inner = fixture.state.inner.lock().unwrap();
        let obs = &inner.test_run_observations[&carried_exec_id];
        assert!(obs.summary.ended_at.is_some());
        assert_eq!(obs.summary.state, TestRunState::Passed);
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .carried_checks
                .iter()
                .find(|c| c.check.key == carried_call)
                .unwrap()
                .check
                .end
                .is_none()
        );
        inner.test_run_registrations[&carried_run_id]
            .native_completion
            .clone()
    };
    assert!(carried_native_before.is_some());
    let carried_run_line = format!("RUN {}\n", test_run_display_path(&carried_dir));
    send(&codex_cmd_completed(
        &thread,
        Some("r12-carried-art-turn"),
        carried_call,
        &cwd,
        &carried_cmd,
        1,
        &carried_run_line,
    ));
    {
        let inner = fixture.state.inner.lock().unwrap();
        let obs = &inner.test_run_observations[&carried_exec_id];
        assert_eq!(
            (obs.summary.state, obs.summary.exit_code),
            (TestRunState::Passed, Some(0))
        );
        assert_eq!(
            inner.test_run_registrations[&carried_run_id].native_completion,
            carried_native_before
        );
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .engram
                .has_consumed_codex_terminal(&carried_exec_id)
        );
    }
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &carried_exec_id,
        carried_call,
        true,
        "first idle provider terminal after artifact scan must close carry and marker",
    );
    send(&codex_legacy_completed(
        &thread,
        Some("r12-carried-art-turn"),
        carried_call,
        &cwd,
        &carried_cmd,
        1,
        &carried_run_line,
    ));

    // Part C (M4): Attempt 1 registers under `m4_call` with NO carry of its own
    // (simulating carry refused due to overlap), while Attempt 2 retries the
    // exact same selector and item ID without registration and IS carried with
    // `run_directory: None`. Attempt 1's genuine RUN terminal must settle ONLY
    // Attempt 1's observation/marker and leave Attempt 2's carry open.
    let m4_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r12-m4-isolation");
    let m4_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {m4_selector}"
    );
    let m4_call = "selected-r12-m4-call";
    let m4_t1_gen = idle3_gen + 1;
    next_turn(m4_t1_gen, Some("r12-m4-turn-1"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-m4-turn-1"),
        m4_call,
        &cwd,
        &m4_cmd,
    ));
    let (m4_run1_id, m4_run1_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&m4_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        m4_call,
        &m4_run1_id,
        &m4_run1_dir,
        &m4_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "M4 Attempt 1 admit: {ack}");
    let m4_exec1_id = ack["causalBinding"]["executionId"]
        .as_str()
        .unwrap()
        .to_owned();
    // Attempt 1 is NOT carried, only tracked as a running Codex test marker.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        let runtime_token = inner.sessions[index].runtime.runtime_token().unwrap();
        inner.sessions[index]
            .engram
            .running_codex_tests
            .push(EngramRunningCodexTest {
                key: m4_call.to_owned(),
                runtime: runtime_token,
                root_key: engram_path_key(&canonical_root),
                execution_id: Some(m4_exec1_id.clone()),
            });
    }
    // Attempt 2 retries the exact same command and item ID without registration
    // and IS carried with `run_directory: None`.
    let m4_t2_gen = m4_t1_gen + 1;
    next_turn(m4_t2_gen, Some("r12-m4-turn-2"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-m4-turn-2"),
        m4_call,
        &cwd,
        &m4_cmd,
    ));
    let m4_exec2_id = find_codex_observation_exec_id(&fixture.state, m4_t2_gen, m4_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r12-m4-retry",
        m4_call,
        &m4_cmd,
        None,
    );
    // Start a different command (`cargo test --lib`) in Turn 3 reusing `m4_call`
    // so `active_call_mismatch == true` (`allow_forget_uncarried_running ==
    // false`) when Attempt 1's exact RUN terminal arrives. Attempt 1's exact
    // execution marker must still be cleared while Attempt 2's carry/marker and
    // Turn 3's active call stay untouched.
    let m4_t3_gen = m4_t2_gen + 1;
    next_turn(m4_t3_gen, Some("r12-m4-turn-3"));
    send(&codex_cmd_started(
        &thread,
        Some("r12-m4-turn-3"),
        m4_call,
        &cwd,
        "cargo test --lib",
    ));
    // Deliver Attempt 1's genuine RUN terminal while Turn 3 has an active
    // different command under `m4_call`.
    send(&codex_cmd_completed(
        &thread,
        Some("r12-m4-turn-1"),
        m4_call,
        &cwd,
        &m4_cmd,
        1,
        &format!("RUN {}\n", test_run_display_path(&m4_run1_dir)),
    ));
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations[&m4_exec1_id]
                .summary
                .ended_at
                .is_some(),
            "Attempt 1's RUN terminal must end Attempt 1's observation"
        );
        assert!(
            inner.test_run_observations[&m4_exec2_id]
                .summary
                .ended_at
                .is_none(),
            "Attempt 1's RUN terminal must NOT end Attempt 2's observation"
        );
        let index = inner.find_session_index(&runner).unwrap();
        let retry_carry = inner.sessions[index]
            .engram
            .carried_checks
            .iter()
            .find(|c| c.check.key == m4_call)
            .expect("Attempt 2's carried check must remain present");
        assert!(
            retry_carry.check.end.is_none(),
            "Attempt 1's RUN terminal (with no carry of its own) must NOT close Attempt 2's carry"
        );
        assert!(
            !inner.sessions[index]
                .engram
                .running_codex_tests
                .iter()
                .any(|r| r.execution_id.as_deref() == Some(m4_exec1_id.as_str())),
            "Attempt 1's exact running marker must be cleared even under active_call_mismatch"
        );
        assert!(
            inner.sessions[index]
                .engram
                .running_codex_tests
                .iter()
                .any(|r| r.execution_id.as_deref() == Some(m4_exec2_id.as_str())),
            "Attempt 2's running marker must stay intact after Attempt 1 ends"
        );
    }
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(m4_call),
        "Turn 3's mismatched active call must stay live"
    );

    // Part D (R13 High): When settled unbound selected Attempt A (ended without
    // registration or RUN attachment) and open unbound selected Attempt B share
    // the same item ID and command, an idle mirror carrying A's unbound RUN
    // path must be dropped without settling B.
    let unbound_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r14-unbound-pair");
    let unbound_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {unbound_selector}"
    );
    let unbound_call = "selected-r14-unbound-call";
    let unbound_t1_gen = m4_t3_gen + 1;
    next_turn(unbound_t1_gen, Some("r14-unbound-turn-a"));
    for msg in [
        codex_cmd_started(
            &thread,
            Some("r14-unbound-turn-a"),
            unbound_call,
            &cwd,
            &unbound_cmd,
        ),
        codex_cmd_completed(
            &thread,
            Some("r14-unbound-turn-a"),
            unbound_call,
            &cwd,
            &unbound_cmd,
            1,
            "failed before registration\n",
        ),
    ] {
        send(&msg);
    }
    let unbound_t2_gen = unbound_t1_gen + 1;
    next_turn(unbound_t2_gen, Some("r14-unbound-turn-b"));
    send(&codex_cmd_started(
        &thread,
        Some("r14-unbound-turn-b"),
        unbound_call,
        &cwd,
        &unbound_cmd,
    ));
    let unbound_b_exec_id =
        find_codex_observation_exec_id(&fixture.state, unbound_t2_gen, unbound_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r14-unbound-b",
        unbound_call,
        &unbound_cmd,
        None,
    );
    let unbound_idle_gen = unbound_t2_gen + 1;
    next_turn(unbound_idle_gen, None);
    let unbound_a_dir = fixture.runs_dir().join(format!("test-{}", Uuid::new_v4()));
    send(&codex_cmd_completed(
        &thread,
        Some("r14-unbound-turn-a"),
        unbound_call,
        &cwd,
        &unbound_cmd,
        1,
        &format!("RUN {}\n", test_run_display_path(&unbound_a_dir)),
    ));
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &unbound_b_exec_id,
        unbound_call,
        false,
        "unbound RUN mirror of settled Attempt A must leave Attempt B open",
    );

    // Part E (R13 Medium 1): A turnless selected FULL terminal without RUN
    // output arriving during an unrelated active successor turn that never used
    // that item ID must still settle its unique open earlier observation, carry,
    // and overlap marker.
    let solo_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r14-solo-turnless");
    let solo_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {solo_selector}"
    );
    let solo_call = "selected-r14-solo-turnless-call";
    let solo_t1_gen = unbound_idle_gen + 1;
    next_turn(solo_t1_gen, Some("r14-solo-turn-1"));
    send(&codex_cmd_started(
        &thread,
        Some("r14-solo-turn-1"),
        solo_call,
        &cwd,
        &solo_cmd,
    ));
    let solo_exec_id = find_codex_observation_exec_id(&fixture.state, solo_t1_gen, solo_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r14-solo-t1",
        solo_call,
        &solo_cmd,
        None,
    );
    let solo_t2_gen = solo_t1_gen + 1;
    next_turn(solo_t2_gen, Some("r14-solo-unrelated-turn-2"));
    send(&codex_cmd_completed(
        &thread,
        None,
        solo_call,
        &cwd,
        &solo_cmd,
        0,
        "full gate passed without RUN\n",
    ));

    // Part F (R14 Medium): Bound selected FULL A (real POST to dir A, open
    // report-ended carry with `run_directory: None`) must refuse unclaimed
    // foreign `RUN <dir_B>` (idle and in unrelated active turn) and settle only
    // on its matching `RUN <dir_A>`.
    let bound_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "selected-r15-bound-carry");
    let bound_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {bound_selector}"
    );
    let bound_call = "selected-r15-bound-carry-call";
    let bound_t1_gen = solo_t2_gen + 1;
    next_turn(bound_t1_gen, Some("r15-bound-turn-1"));
    send(&codex_cmd_started(
        &thread,
        Some("r15-bound-turn-1"),
        bound_call,
        &cwd,
        &bound_cmd,
    ));
    let (bound_a_run_id, bound_a_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&bound_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let (status, ack) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        bound_call,
        &bound_a_run_id,
        &bound_a_dir,
        &bound_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bound A admit: {ack}");
    let bound_a_exec_id = find_codex_observation_exec_id(&fixture.state, bound_t1_gen, bound_call);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r15-bound-a",
        bound_call,
        &bound_cmd,
        None,
    );
    let bound_idle_gen = bound_t1_gen + 1;
    next_turn(bound_idle_gen, None);
    let foreign_dir = fixture.runs_dir().join(format!("test-{}", Uuid::new_v4()));
    let foreign_out = format!("RUN {}\n", test_run_display_path(&foreign_dir));
    send(&codex_cmd_completed(
        &thread,
        None,
        bound_call,
        &cwd,
        &bound_cmd,
        1,
        &foreign_out,
    ));
    next_turn(bound_idle_gen + 1, Some("r15-bound-t2"));
    send(&codex_cmd_completed(
        &thread,
        None,
        bound_call,
        &cwd,
        &bound_cmd,
        1,
        &foreign_out,
    ));
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &bound_a_exec_id,
        bound_call,
        false,
        "unclaimed foreign RUN must leave bound A open",
    );
    send(&codex_cmd_completed(
        &thread,
        None,
        bound_call,
        &cwd,
        &bound_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&bound_a_dir)),
    ));
    drop(rx);
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &bound_a_exec_id,
        bound_call,
        true,
        "matching RUN <dir_A> must settle bound A",
    );
    assert_selected_execution_state(
        &fixture.state,
        &runner,
        &solo_exec_id,
        solo_call,
        true,
        "turnless outputless selected terminal during unrelated successor turn must settle solo",
    );
}
