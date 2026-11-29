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
            .prepare_test_run_causal_admission(&runner, &new_run, None, stamp, &directory_text)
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
