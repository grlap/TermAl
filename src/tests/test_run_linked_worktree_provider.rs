// Deterministic regressions for remote launcher observations executed inside
// private linked worktrees of a session's configured project.
// Uses real registration, command-observation, Codex app-server event routing,
// artifact association, and native-completion owners; grants no local credit.
use super::*;

fn append_typed_request(
    fixture: &RunFixture,
    sender: &str,
    runner: &str,
    mode: MailboxTestMode,
    idempotency_key: &str,
) -> String {
    let request = crate::tests::mailboxes::test_request::typed_request(mode);
    let capture = fixture
        .state
        .prepare_mailbox_test_request(sender, idempotency_key, Some(&request))
        .unwrap()
        .unwrap();
    fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            sender,
            SendMailboxMessageRequest {
                target_session_id: runner.to_owned(),
                message: "run typed remote check in private linked worktree".into(),
                idempotency_key: idempotency_key.into(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(capture),
        )
        .unwrap()
        .message_id
}

fn linked_worktree_fixture(
    label: &str,
    mode: MailboxTestMode,
    worktree_name: &str,
) -> (RunFixture, String, String, PathBuf) {
    let (fixture, _sender, runner, selector, linked) =
        linked_worktree_fixture_with_sender(label, mode, worktree_name);
    (fixture, runner, selector, linked)
}

fn linked_worktree_fixture_with_sender(
    label: &str,
    mode: MailboxTestMode,
    worktree_name: &str,
) -> (RunFixture, String, String, String, PathBuf) {
    let mut fixture = RunFixture::new(label);
    fs::write(fixture.root.join("README.md"), "seed\n").unwrap();
    run_git_test_command(&fixture.root, &["add", "README.md"]);
    run_git_test_command(
        &fixture.root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "-m",
            "seed",
        ],
    );
    let linked = fixture.root.join(".tmp").join(worktree_name);
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    let linked_text = test_run_display_path(&linked);
    run_git_test_command(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &linked_text,
            "HEAD",
        ],
    );
    let linked = fs::canonicalize(&linked).unwrap();

    fixture.state.mailbox_store = Arc::new(
        MailboxStore::open(&resolve_coordination_persistence_path(
            fixture.state.persistence_path.as_path(),
        ))
        .unwrap(),
    );
    let sender = owner(&fixture);
    let runner = running_owner(&fixture, &format!("linked-wt-{label}"));
    native_origin::bind_native_host(&fixture);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        // Unbound remote runner: Engram is disabled on this project.
        inner
            .projects
            .iter_mut()
            .find(|project| project.id == fixture.project_id)
            .unwrap()
            .engram = None;
        for session in [&sender, &runner] {
            let index = inner.find_session_index(session).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
        }
    }
    let selector = append_typed_request(&fixture, &sender, &runner, mode, "linked-wt-send");
    (fixture, sender, runner, selector, linked)
}

fn attach_codex_turn(
    fixture: &RunFixture,
    runner: &str,
    label: &str,
    thread: &str,
    turn: Option<&str>,
) -> (
    SharedCodexRuntime,
    std::sync::mpsc::Receiver<CodexRuntimeCommand>,
    CodexPendingRequestMap,
) {
    let runtime_id = format!("codex-linked-{label}");
    let (handle, _provider_input) = test_codex_runtime_handle(&runtime_id);
    let (runtime, input_rx, _process) =
        test_shared_codex_runtime_with_process(&runtime_id, handle.process.clone());
    let generation = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let record = inner.session_mut(runner).unwrap();
        let mut handle = handle;
        handle.shared_session = Some(SharedCodexSessionHandle {
            runtime: runtime.clone(),
            session_id: runner.to_owned(),
        });
        record.runtime = SessionRuntime::Codex(handle);
        record.session.status = SessionStatus::Active;
        record.queued_prompts.clear();
        record.active_turn_generation
    };
    runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.to_owned(), runner.to_owned());
    runtime.sessions.lock().unwrap().insert(
        runner.to_owned(),
        SharedCodexSessionState {
            thread_id: Some(thread.to_owned()),
            active_turn_generation: Some(generation),
            ..Default::default()
        },
    );
    let pending = Arc::new(Mutex::new(HashMap::new()));
    if let Some(turn) = turn {
        handle_shared_codex_app_server_message(
            &json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": turn}}}),
            &fixture.state,
            &runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .unwrap();
    }
    (runtime, input_rx, pending)
}

fn linked_runs_dir(worktree: &FsPath) -> PathBuf {
    EngramHost::run_artifact_directory(worktree).expect("linked worktree review-runs directory")
}

async fn post_selected_registration(
    fixture: &RunFixture,
    runner: &str,
    id: &str,
    directory: &FsPath,
    selector: &str,
) -> (StatusCode, Value) {
    request_json::<Value>(
        &app_router(fixture.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "runId": id,
                    "runDirectory": test_run_display_path(directory),
                    "requestMessageId": selector,
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_ordinary_detached_full_needs_the_current_owner_tool() {
    private_cancellation_detached_full(CancellationRunOutput::SplitBeforeRegistration).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_selected_detached_full_needs_the_current_owner_tool() {
    private_cancellation_detached_full(CancellationRunOutput::SelectedAfterRegistration).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_ordinary_accepts_aggregate_after_worker_readiness() {
    private_cancellation_detached_full(CancellationRunOutput::Terminal).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_accepts_ready_before_confirmed_provider_start() {
    private_cancellation_detached_full(CancellationRunOutput::ReadyBeforeStart).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_delayed_aggregate_cannot_authorize_reused_other_call() {
    private_cancellation_detached_full(CancellationRunOutput::Delayed).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_without_run_leaves_the_worker_running() {
    private_cancellation_detached_full(CancellationRunOutput::Missing).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_rejects_conflicting_run_observations() {
    private_cancellation_detached_full(CancellationRunOutput::Conflicting).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_rejects_an_incomplete_run_locator() {
    private_cancellation_detached_full(CancellationRunOutput::Incomplete).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_literal_dollar_and_repeated_spaces_in_codex_powershell() {
    private_cancellation_detached_full(CancellationRunOutput::LiteralCodexPowerShell).await;
}

#[cfg(windows)]
#[tokio::test]
async fn private_cancellation_literal_dollar_in_confirmed_cmd() {
    private_cancellation_detached_full(CancellationRunOutput::LiteralCmd).await;
}

#[cfg(windows)]
#[derive(Clone, Copy, Eq, PartialEq)]
enum CancellationRunOutput {
    SplitBeforeRegistration,
    SelectedAfterRegistration,
    Terminal,
    ReadyBeforeStart,
    Delayed,
    Missing,
    Conflicting,
    Incomplete,
    LiteralCodexPowerShell,
    LiteralCmd,
}

#[cfg(windows)]
async fn private_cancellation_detached_full(output: CancellationRunOutput) {
    use crate::engram::host_adapter::sha256_hex;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    use CancellationRunOutput::*;
    let selected = output == SelectedAfterRegistration;
    let label = match output {
        SplitBeforeRegistration => "private & ordinary",
        SelectedAfterRegistration => "private-selected",
        Terminal => "private-terminal",
        ReadyBeforeStart => "private-early-ready",
        Delayed => "private-delayed",
        Missing => "private-missing",
        Conflicting => "private-conflicting",
        Incomplete => "private-incomplete",
        LiteralCodexPowerShell => "private-codex  powershell",
        LiteralCmd => "private-literal-cmd",
    };
    let codex_powershell = output == LiteralCodexPowerShell;
    let literal_dollar = codex_powershell || output == LiteralCmd;
    let worktree_name = if literal_dollar {
        "private $folder"
    } else {
        label
    };
    let (fixture, foreign, owner, selector, linked) =
        linked_worktree_fixture_with_sender(label, MailboxTestMode::Full, worktree_name);
    fs::create_dir(linked.join("scripts")).unwrap();
    fs::write(linked.join("scripts/test-launcher.mjs"), "").unwrap();
    let thread = "private-thread";
    let launch_turn = "private-launch-turn";
    let stop_turn = "private-stop-turn";
    let early_ready = output == ReadyBeforeStart;
    let (runtime, _rx, pending) = attach_codex_turn(
        &fixture,
        &owner,
        label,
        thread,
        (!early_ready).then_some(launch_turn),
    );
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
    let cwd = test_run_display_path(&linked);
    let start = |turn: &str, call: &str, command: &str, cwd: &str| {
        dispatch(json!({
            "method": "item/started",
            "params": {"threadId": thread, "turnId": turn,
                "item": {"type": "commandExecution", "id": call, "cwd": cwd,
                    "command": command, "status": "inProgress"}}
        }));
    };
    let delta = |turn: &str, call: &str, text: &str| {
        dispatch(json!({
            "method": "item/commandExecution/outputDelta",
            "params": {"threadId": thread, "turnId": turn, "itemId": call, "delta": text}
        }));
    };
    let key = "a".repeat(64);
    let launch_call = "private-launch-call";
    let mut launch_command =
        format!("node scripts/test-launcher.mjs full --input commit --detach --notify {foreign}");
    let launch_cwd = if selected {
        launch_command =
            format!("pushd \"{cwd}\" && {launch_command} --request-message-id {selector}");
        test_run_display_path(&fixture.root)
    } else {
        cwd.clone()
    };
    let complete_launch = |text: &str| {
        dispatch(json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": launch_turn,
                "item": {"type": "commandExecution", "id": launch_call, "cwd": launch_cwd,
                    "command": launch_command, "status": "completed",
                    "exitCode": 0, "aggregatedOutput": text}}
        }));
    };
    let attempt = format!("test-{}", Uuid::new_v4());
    let other = format!("test-{}", Uuid::new_v4());
    let stall = json!({"state": "stalled", "episode": 2, "pid": 717});
    let worker_pid = 716;
    let mut results = json!({
        "state": "running",
        "pid": worker_pid,
        "cancellationKeyDigest": sha256_hex(key.as_bytes()),
        "stages": [
            {"name": "cargo-check", "state": "running", "stall": stall},
            {"name": "rust-tests", "state": "unrun"}
        ]
    });
    let mut request = full_request(&linked, &test_run_timestamp());
    request["owner"] = json!(owner);
    request["creatorPid"] = json!(std::process::id());
    request["detached"] = json!(true);
    request["input"] = json!("commit");
    let runs = linked_runs_dir(&linked);
    let other_dir = write_run(&runs, &other, request.clone(), Some(results.clone()));
    fixture
        .state
        .register_test_run(&owner, registration_request(&other, &other_dir))
        .unwrap();
    if selected {
        request["requestMessageId"] = json!(selector);
    }
    let directory = write_run(&runs, &attempt, request, Some(json!({"state": "running"})));
    let locator = test_run_display_path(&directory);
    if literal_dollar {
        assert!(locator.contains("$folder"));
    }
    if codex_powershell {
        assert!(locator.contains(label), "{locator}");
    }
    let run_output = format!("RUN {locator}\n");
    if !early_ready {
        start(launch_turn, launch_call, &launch_command, &launch_cwd);
    }
    if output == SplitBeforeRegistration {
        delta(launch_turn, launch_call, "RU");
        delta(launch_turn, launch_call, &run_output[2..]);
    }
    if selected {
        let (status, registration) =
            post_selected_registration(&fixture, &owner, &attempt, &directory, &selector).await;
        assert_eq!(status, StatusCode::CREATED, "{registration}");
    } else {
        fixture
            .state
            .register_test_run(&owner, registration_request(&attempt, &directory))
            .unwrap();
        assert!(
            fixture.state.inner.lock().unwrap().test_run_registrations[&attempt]
                .causal_binding
                .is_none()
        );
    }
    if matches!(output, SelectedAfterRegistration | Conflicting) {
        delta(launch_turn, launch_call, &run_output);
    }
    let router = app_router(fixture.state.clone());
    let post = |session: &str, run: &str, call: &str, body: Value| {
        let request = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{session}/test-runs/{run}/private-cancellation"
            ))
            .header("content-type", "application/json")
            .header("accept-encoding", "identity")
            .header("x-termal-codex-thread", thread)
            .header("x-termal-codex-call", call)
            .body(Body::from(body.to_string()))
            .unwrap();
        request_response(&router, request)
    };
    let retain = json!({"action": "retain", "key": key, "workerPid": worker_pid});
    if !early_ready {
        assert_eq!(
            post(&owner, &attempt, launch_call, retain.clone())
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }
    let results_path = directory.join("results.json");
    results["runId"] = json!(attempt);
    fs::write(&results_path, results.to_string()).unwrap();
    let retained = if early_ready {
        let waiting = runtime.sessions.lock().unwrap()[&owner]
            .launch_calls
            .cancellation_start_wait
            .clone();
        let request = post(&owner, &attempt, launch_call, retain.clone());
        tokio::pin!(request);
        tokio::select! {
            response = &mut request => panic!("retain returned {} before provider start", response.status()),
            () = waiting.notified() => {}
        }
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_runs
                .cancellation_custody
                .contains_key(&attempt)
        );
        dispatch(json!({
            "method": "turn/started",
            "params": {"threadId": thread, "turn": {"id": launch_turn}}
        }));
        start(launch_turn, launch_call, &launch_command, &launch_cwd);
        request.await
    } else {
        post(&owner, &attempt, launch_call, retain.clone()).await
    };
    assert_eq!(
        retained.status(),
        if matches!(
            output,
            SplitBeforeRegistration | SelectedAfterRegistration | Conflicting
        ) {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::ACCEPTED
        }
    );
    assert!(
        to_bytes(retained.into_body(), 4096)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!directory.join("cancel-request.json").exists());
    let stop = json!({"action": "stop"});
    assert_eq!(
        post(&owner, &attempt, launch_call, stop.clone())
            .await
            .status(),
        StatusCode::CONFLICT
    );
    match output {
        Terminal | ReadyBeforeStart | LiteralCodexPowerShell | LiteralCmd => {
            complete_launch(&run_output)
        }
        Missing => complete_launch("worker ready; no locator was reported\n"),
        Conflicting => complete_launch(&format!("RUN {}\n", test_run_display_path(&other_dir))),
        Incomplete => complete_launch(&run_output[..run_output.len() - 12]),
        _ => {}
    }

    dispatch(json!({
        "method": "turn/completed",
        "params": {"threadId": thread, "turn": {"id": launch_turn, "status": "completed"}}
    }));
    let generation = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let record = inner.session_mut(&owner).unwrap();
        record.active_turn_generation += 1;
        record.session.status = SessionStatus::Active;
        record.active_turn_generation
    };
    {
        let mut sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&owner).unwrap();
        crate::codex::clear_shared_codex_turn_session_state(shared);
        shared.active_turn_generation = Some(generation);
    }
    dispatch(json!({
        "method": "turn/started",
        "params": {"threadId": thread, "turn": {"id": stop_turn}}
    }));
    if output == Delayed {
        start(stop_turn, launch_call, &launch_command, &launch_cwd);
        let second = post(&owner, &other, launch_call, retain).await;
        let status = second.status();
        let details = to_bytes(second.into_body(), 4096).await.unwrap();
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "{}",
            String::from_utf8_lossy(&details)
        );
        complete_launch(&run_output);
        start(
            stop_turn,
            "other-stop-call",
            &format!(
                "node scripts/test-launcher.mjs cancel --stalled \"{}\"",
                test_run_display_path(&other_dir)
            ),
            &cwd,
        );
        assert_eq!(
            post(&owner, &other, "other-stop-call", stop.clone())
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert!(!other_dir.join("cancel-request.json").exists());
    }
    let stop_call = "private-stop-call";
    let stop_command = |path: &str| match output {
        LiteralCodexPowerShell => {
            // A WinB Codex command observation displays native argv as a
            // quoted absolute pwsh.exe and one serialized -Command argument.
            let path = path
                .replace('/', r"\\")
                .replace("$folder", r#""'$folder'""#);
            format!(
                r#""C:\\Program Files\\PowerShell\\7\\pwsh.exe" -Command "node scripts/test-launcher.mjs cancel --stalled '{path}'""#
            )
        }
        LiteralCmd => {
            format!("cmd.exe /d /c node scripts/test-launcher.mjs cancel --stalled \"{path}\"")
        }
        _ => format!("node scripts/test-launcher.mjs cancel --stalled \"{path}\""),
    };
    start(stop_turn, stop_call, &stop_command(&locator), &cwd);
    assert_eq!(
        post(&foreign, &attempt, stop_call, stop.clone())
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(&owner, &other, stop_call, stop.clone()).await.status(),
        StatusCode::CONFLICT
    );
    if matches!(output, Missing | Conflicting | Incomplete) {
        assert_eq!(
            post(&owner, &attempt, stop_call, stop).await.status(),
            StatusCode::CONFLICT
        );
        assert!(!directory.join("cancel-request.json").exists());
        assert!(!other_dir.join("cancel-request.json").exists());
        return;
    }
    if literal_dollar {
        let other_locator = test_run_display_path(&other_dir);
        let command = stop_command(&locator);
        let mut refusals = vec![
            ("wrong-directory", stop_command(&other_locator)),
            (
                if codex_powershell {
                    "malformed-display-quoting"
                } else {
                    "quoted-executable"
                },
                stop_command(&locator).replacen("node scripts/", "\"node.exe\" scripts/", 1),
            ),
            (
                "quoted-wrapper",
                format!(
                    "\"powershell.exe\" -Command node scripts/test-launcher.mjs cancel --stalled '{locator}'"
                ),
            ),
            (
                "unconfirmed-shell",
                format!("node scripts/test-launcher.mjs cancel --stalled '{locator}'"),
            ),
            (
                "expandable-powershell",
                format!(
                    "powershell.exe -Command node scripts/test-launcher.mjs cancel --stalled \"{locator}\""
                ),
            ),
            (
                "cmd-apostrophes",
                format!(
                    "cmd.exe /d /c node scripts/test-launcher.mjs cancel --stalled '{locator}'"
                ),
            ),
        ];
        if output == LiteralCmd {
            refusals.extend([
                ("non-native-separator", format!("{command}\u{a0}")),
                (
                    "mixed-launcher-quotes",
                    command.replacen(
                        "scripts/test-launcher.mjs",
                        r#"scripts\"/test-launcher.mjs""#,
                        1,
                    ),
                ),
                (
                    "mixed-flag-quotes",
                    command.replacen("--stalled", r#"--"stalled""#, 1),
                ),
            ]);
        }
        if codex_powershell {
            let single_space_locator = locator.replacen(label, "private-codex powershell", 1);
            let raw_powershell = |path: &str| {
                format!(
                    "powershell.exe -NoProfile -Command node scripts/test-launcher.mjs cancel --stalled '{path}'"
                )
            };
            // The raw form requires refusal even without repeated spaces.
            assert!(
                crate::engram::check::engram_private_stop_command_words(&raw_powershell(
                    &single_space_locator
                ))
                .is_none()
            );
            refusals.extend([
                (
                    "unprotected-display-dollar",
                    command.replacen(r#""'$folder'""#, "$folder", 1),
                ),
                ("extra-script-argument", format!("{command} extra")),
                ("unconfirmed-powershell-argv", raw_powershell(&locator)),
                (
                    "single-space-directory",
                    stop_command(&single_space_locator),
                ),
            ]);
        }
        for (call, command) in refusals {
            start(stop_turn, call, &command, &cwd);
            assert_eq!(
                post(&owner, &attempt, call, stop.clone()).await.status(),
                StatusCode::CONFLICT,
                "{call}"
            );
            assert!(!directory.join("cancel-request.json").exists());
            assert!(!other_dir.join("cancel-request.json").exists());
            assert!(
                fixture
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .test_runs
                    .cancellation_custody
                    .contains_key(&attempt)
            );
        }
    }
    if output == Terminal {
        let (creation_id, host_generation) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let record = inner.session_mut(&owner).unwrap();
            let creation_id = std::mem::replace(
                &mut record.federation_native_creation_id,
                Uuid::new_v4().to_string(),
            );
            let generation = inner.federation.local.as_ref().unwrap().host_generation;
            (creation_id, generation)
        };
        assert_eq!(
            post(&owner, &attempt, stop_call, stop.clone())
                .await
                .status(),
            StatusCode::CONFLICT
        );
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner
                .session_mut(&owner)
                .unwrap()
                .federation_native_creation_id = creation_id;
            inner.federation.local.as_mut().unwrap().host_generation += 1;
        }
        assert_eq!(
            post(&owner, &attempt, stop_call, stop.clone())
                .await
                .status(),
            StatusCode::CONFLICT
        );
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .federation
            .local
            .as_mut()
            .unwrap()
            .host_generation = host_generation;
    }
    if !literal_dollar {
        let stalled = fs::read_to_string(&results_path).unwrap();
        let mut resumed: Value = serde_json::from_str(&stalled).unwrap();
        resumed["stages"][0]["stall"]["state"] = json!("resumed");
        fs::write(&results_path, resumed.to_string()).unwrap();
        let refusal = post(&owner, &attempt, stop_call, stop.clone()).await;
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        assert!(!refusal.headers().contains_key("content-encoding"));
        let reason: Value =
            serde_json::from_slice(&to_bytes(refusal.into_body(), 512).await.unwrap()).unwrap();
        assert_eq!(reason["error"], "no unique current stalled command");
        assert!(!directory.join("cancel-request.json").exists());
        fs::write(&results_path, stalled).unwrap();
    }
    let accepted = post(&owner, &attempt, stop_call, stop.clone()).await;
    assert_eq!(
        accepted.status(),
        StatusCode::NO_CONTENT,
        "{label} owner stop"
    );
    assert!(
        to_bytes(accepted.into_body(), 4096)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!other_dir.join("cancel-request.json").exists());
    let other_after: Value =
        serde_json::from_slice(&fs::read(other_dir.join("results.json")).unwrap()).unwrap();
    assert_eq!(other_after["state"], "running");
    let control = fs::read_to_string(directory.join("cancel-request.json")).unwrap();
    assert!(!control.contains(&key));
    let control: Value = serde_json::from_str(&control).unwrap();
    assert_eq!(
        control["stall"],
        json!({"stage": "cargo-check", "episode": 2, "pid": 717})
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(
        format!("[\"{attempt}\",{{\"stage\":\"cargo-check\",\"episode\":2,\"pid\":717}}]")
            .as_bytes(),
    );
    assert_eq!(control["mac"], format!("{:x}", mac.finalize().into_bytes()));
    if output == Terminal || literal_dollar {
        assert_js_worker_accepts_private_cancellation(&directory, &attempt);
    }
    let mut terminal = passed_results();
    terminal["runId"] = json!(attempt);
    terminal["ended"] = json!(test_run_timestamp());
    terminal["state"] = json!("failed");
    terminal["exitCode"] = json!(1);
    terminal["interrupted"] = json!(true);
    terminal["cancelled"] = json!(true);
    terminal["reason"] = json!("cancelled");
    terminal["stages"] = json!([
        {"name": "cargo-check", "state": "failed", "interrupted": true},
        {"name": "rust-tests", "state": "unrun"}
    ]);
    fs::write(&results_path, terminal.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_eq!(
        post(&owner, &attempt, stop_call, stop).await.status(),
        StatusCode::CONFLICT
    );
    let inner = fixture.state.inner.lock().unwrap();
    assert!(!inner.test_runs.cancellation_custody.contains_key(&attempt));
    assert!(
        inner.test_run_registrations[&attempt]
            .verification_record
            .is_none()
    );
}

fn write_terminal_source_results(
    directory: &FsPath,
    id: &str,
    mode: MailboxTestMode,
    passed: bool,
    source: &Value,
) {
    let mut results = passed_results();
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
            "name": "focused",
            "state": stage_state,
            "code": code,
            "tests": {"passed": u8::from(passed), "failed": u8::from(!passed), "ignored": 0},
        }]);
    }
    fs::write(directory.join("results.json"), results.to_string()).unwrap();
}

#[cfg(windows)]
fn assert_js_worker_accepts_private_cancellation(directory: &FsPath, run_id: &str) {
    let worker_module =
        FsPath::new(env!("CARGO_MANIFEST_DIR")).join("scripts/test-run-cancellation.mjs");
    let witness = r#"
        import assert from "node:assert/strict";
        import { writeFileSync } from "node:fs";
        import { join } from "node:path";
        import { pathToFileURL } from "node:url";
        const [workerModule, runDir, runId] = process.argv.slice(1);
        const { watchRunCancellation } = await import(pathToFileURL(workerModule));
        const log = join(runDir, "fixture-stage.log");
        writeFileSync(log, "");
        const controller = new AbortController();
        const worker = watchRunCancellation(runDir, { runId }, {}, controller, "a".repeat(64));
        try {
          const command = worker.startCommand();
          worker.observe({ stage: "cargo-check", episode: 2, pid: 717, state: "stalled", log, logBytes: 0 });
          worker.check();
          assert.equal(command.aborted, true);
          worker.settleCommand({ interrupted: true });
          assert.equal(worker.wasRequested(), true);
        } finally {
          worker.close();
        }
    "#;
    let result = std::process::Command::new("node")
        .args(["--input-type=module", "--eval", witness])
        .arg(worker_module)
        .arg(directory)
        .arg(run_id)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "the worker must accept the Rust-published request: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[tokio::test]
async fn remote_typed_full_and_focused_in_linked_worktree_preserve_provider_observation_and_native_completion()
 {
    let cases = [
        ("full-fg-pass", MailboxTestMode::Full, false, true),
        ("full-fg-fail", MailboxTestMode::Full, false, false),
        ("full-detach-pass", MailboxTestMode::Full, true, true),
        ("focused-fg-pass", MailboxTestMode::Focused, false, true),
    ];
    for (label, mode, detached, passed) in cases {
        let (fixture, runner, selector, linked) =
            linked_worktree_fixture(label, mode, &format!("wt-{label}"));
        let thread = format!("thread-{label}");
        let turn = format!("turn-{label}");
        let (runtime, _rx, pending) =
            attach_codex_turn(&fixture, &runner, label, &thread, Some(&turn));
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

        let linked_cwd = test_run_display_path(&linked);
        let command = match (mode, detached) {
            (MailboxTestMode::Full, false) => format!(
                "powershell.exe -Command node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
            ),
            (MailboxTestMode::Full, true) => format!(
                "powershell.exe -Command node scripts/test-launcher.mjs full --input commit --detach --notify host:00000000-0000-0000-0000-000000000000::session-notify --request-message-id {selector}"
            ),
            (MailboxTestMode::Focused, false) => format!(
                "powershell.exe -Command node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --bin termal"
            ),
            (MailboxTestMode::Focused, true) => unreachable!(),
        };
        let key = format!("call-{label}");
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn,
                "item": {
                    "type": "commandExecution",
                    "id": key,
                    "cwd": linked_cwd,
                    "command": command,
                    "status": "inProgress",
                }
            }
        }));

        // Prove the linked-worktree observation captured the exact private
        // worktree instead of collapsing to "" against session.workdir.
        let execution_id = {
            let inner = fixture.state.inner.lock().unwrap();
            let row = inner
                .test_run_observations
                .values()
                .find(|row| row.summary.owner_session_id.as_deref() == Some(runner.as_str()))
                .expect("provider observation row created on item/started");
            assert_eq!(
                test_run_path_key(&row.summary.worktree),
                test_run_path_key(&linked_cwd),
                "{label}: observation must record the linked project worktree"
            );
            row.execution_id.clone()
        };

        let id = format!("test-{}", Uuid::new_v4());
        let mut request = full_request(&linked, &test_run_timestamp());
        request["owner"] = json!(runner);
        request["creatorPid"] = json!(std::process::id());
        request["detached"] = json!(detached);
        request["input"] = json!("commit");
        request["requestMessageId"] = json!(selector);
        request["full"] = json!(mode == MailboxTestMode::Full);
        if mode == MailboxTestMode::Focused {
            request["stages"] = json!([{ "name": "focused" }]);
        }
        let directory = write_run(
            &linked_runs_dir(&linked),
            &id,
            request,
            Some(running_results(Some(717))),
        );
        let directory_text = test_run_display_path(&directory);
        let (status, ack) =
            post_selected_registration(&fixture, &runner, &id, &directory, &selector).await;
        assert_eq!(status, StatusCode::CREATED, "{label}: {ack}");
        assert_eq!(ack["registered"], true);

        let locator = if detached {
            format!("RUN {directory_text}\nSTARTED {directory_text}\n")
        } else {
            format!("RUN {directory_text}\n")
        };
        let exit_code = if detached || passed { 0 } else { 1 };
        dispatch(json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn,
                "item": {
                    "type": "commandExecution",
                    "id": key,
                    "cwd": linked_cwd,
                    "command": command,
                    "status": "completed",
                    "exitCode": exit_code,
                    "aggregatedOutput": locator,
                }
            }
        }));

        let source = json!({
            "commit": "a".repeat(40),
            "tree": "b".repeat(40),
            "submodules": [],
            "changes": [],
        });
        write_terminal_source_results(&directory, &id, mode, passed, &source);
        fixture.refresh(&[]);

        let registration = fixture.state.inner.lock().unwrap().test_run_registrations[&id].clone();
        let retained = registration.native_completion.as_ref().unwrap_or_else(|| {
            panic!(
                "{label}: expected native completion, got refusal {:?}",
                registration.native_completion_refusal
            )
        });
        assert_eq!(retained.execution_id, execution_id);
        assert_eq!(retained.completion.run_id, id);
        assert_eq!(
            retained.completion.result.verdict,
            if passed {
                native_test_completion::Verdict::Pass
            } else {
                native_test_completion::Verdict::Fail
            }
        );
        let expected_source: EngramSourceId = serde_json::from_value(source.clone()).unwrap();
        match &retained.completion.input {
            native_test_completion::Input::SourceId(input) => {
                assert_eq!(
                    input.source_id_before.as_ref(),
                    Some(&expected_source),
                    "{label}: retained completion must preserve exact source_id_before"
                );
                assert_eq!(
                    input.source_id_after.as_ref(),
                    Some(&expected_source),
                    "{label}: retained completion must preserve exact source_id_after"
                );
            }
            other => panic!("{label}: expected SourceId completion input, got {other:?}"),
        }
        assert!(registration.native_completion_refusal.is_none());
        assert!(
            registration.verification_record.is_none(),
            "{label}: unbound remote runner does not mint local credit"
        );
        let durable = fixture
            .state
            .read_durable_native_test_run(&registration)
            .unwrap()
            .expect("durable registration and observation read back together");
        assert_eq!(durable.completion.as_ref(), Some(&retained.completion));

        let (detail_status, detail): (StatusCode, Value) = request_json(
            &app_router(fixture.state.clone()),
            Request::builder()
                .uri(format!("/api/test-runs/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(detail_status, StatusCode::OK, "{label}: {detail}");
        assert!(detail["detail"]["nativeCompletionRefusal"].is_null());
        assert!(detail["run"]["observedAt"].is_string(), "{label}: {detail}");
        let provenances = detail["run"]["trackingProvenances"].as_array().unwrap();
        assert!(
            provenances.contains(&json!("launcherRegistered")),
            "{label}: {detail}"
        );
        assert!(
            provenances.contains(&json!("hostObserved")),
            "{label}: {detail}"
        );
        let (reg_status, reg_view): (StatusCode, Value) = request_json(
            &app_router(fixture.state.clone()),
            Request::builder()
                .uri(format!("/api/test-runs/{id}?view=registration"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(reg_status, StatusCode::OK, "{label}: {reg_view}");
        assert_eq!(reg_view["run"]["bound"], false);
        assert_eq!(reg_view["run"]["requestMessageId"], selector);
        let reg_provenances = reg_view["run"]["trackingProvenances"].as_array().unwrap();
        assert!(reg_provenances.contains(&json!("launcherRegistered")));
        assert!(reg_provenances.contains(&json!("hostObserved")));
    }
}

#[tokio::test]
async fn remote_typed_full_in_linked_worktree_with_unrelated_local_claim_keeps_local_credit_isolated()
 {
    let (fixture, runner, selector, linked_full) =
        linked_worktree_fixture("unrelated-claim", MailboxTestMode::Full, "wt-remote-full");
    let linked_claim = fixture.root.join(".tmp").join("wt-local-claim");
    let linked_claim_text = test_run_display_path(&linked_claim);
    run_git_test_command(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &linked_claim_text,
            "HEAD",
        ],
    );
    let linked_claim = fs::canonicalize(&linked_claim).unwrap();
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.join("unrelated-claim-store.db"),
        project_id: "unrelated-claim-project".to_owned(),
    };
    let binding = EngramControlWorkBinding {
        root_execution_id: Uuid::new_v4().to_string(),
        work_id: Uuid::new_v4().to_string(),
        run_id: Uuid::new_v4().to_string(),
        work_revision: 1,
        claim_id: Uuid::new_v4().to_string(),
        claim_fence: 1,
    };
    let _named = named_root::name_root(&fixture, &store, &binding, &runner, &linked_claim, 1);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|project| project.id == fixture.project_id)
            .unwrap()
            .engram = Some(EngramProjectSettings {
            enabled: true,
            authority_store_key: Some(store),
            ..EngramProjectSettings::default()
        });
        let record = inner.session_mut(&runner).unwrap();
        record.engram.work_binding = Some(binding);
    }

    let thread = "thread-unrelated-claim";
    let turn = "turn-unrelated-claim";
    let (runtime, _rx, pending) =
        attach_codex_turn(&fixture, &runner, "unrelated-claim", thread, Some(turn));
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

    let full_cwd = test_run_display_path(&linked_full);
    let command = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
    );
    let key = "call-unrelated-claim";
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread,
            "turnId": turn,
            "item": {
                "type": "commandExecution",
                "id": key,
                "cwd": full_cwd,
                "command": command,
                "status": "inProgress",
            }
        }
    }));

    {
        let inner = fixture.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&runner).unwrap()];
        assert!(
            record.engram.active_turn_checks.is_empty(),
            "a remote FULL in another linked worktree must never start a local check on an unrelated claim"
        );
    }

    let id = format!("test-{}", Uuid::new_v4());
    let mut request = full_request(&linked_full, &test_run_timestamp());
    request["owner"] = json!(runner);
    request["creatorPid"] = json!(std::process::id());
    request["detached"] = json!(false);
    request["input"] = json!("commit");
    request["requestMessageId"] = json!(selector);
    let directory = write_run(
        &linked_runs_dir(&linked_full),
        &id,
        request,
        Some(running_results(Some(717))),
    );
    let (status, ack) =
        post_selected_registration(&fixture, &runner, &id, &directory, &selector).await;
    assert_eq!(status, StatusCode::CREATED, "{ack}");

    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread,
            "turnId": turn,
            "item": {
                "type": "commandExecution",
                "id": key,
                "cwd": full_cwd,
                "command": command,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": format!("RUN {}\n", test_run_display_path(&directory)),
            }
        }
    }));

    let source = json!({
        "commit": "c".repeat(40),
        "tree": "d".repeat(40),
        "submodules": [],
        "changes": [],
    });
    write_terminal_source_results(&directory, &id, MailboxTestMode::Full, true, &source);
    fixture.refresh(&[]);

    let registration = fixture.state.inner.lock().unwrap().test_run_registrations[&id].clone();
    assert!(
        registration.work_binding.is_none(),
        "remote FULL in another worktree must stay unbound to the unrelated claim"
    );
    assert!(registration.verification_record.is_none());
    let retained = registration
        .native_completion
        .as_ref()
        .expect("native completion succeeds for the private linked worktree");
    let indexed = fixture.summary(&id);
    assert_eq!(
        indexed.registration.superseded_run_ids,
        [retained.execution_id.clone()]
    );
    assert!(indexed.registration.verification_record_ids.is_empty());
    assert!(
        indexed.registration.bound_work_ids.is_empty(),
        "the full index must not report the runner's unrelated claim as an admitted binding: {:?}",
        indexed.registration.bound_work_ids
    );
    let durable = fixture
        .state
        .read_durable_native_test_run(&registration)
        .unwrap()
        .expect("the original request and registration are retained");
    assert_eq!(durable.completion.as_ref(), Some(&retained.completion));
    assert_eq!(
        retained.completion.result.verdict,
        native_test_completion::Verdict::Pass
    );
    let expected_source: EngramSourceId = serde_json::from_value(source.clone()).unwrap();
    match &retained.completion.input {
        native_test_completion::Input::SourceId(input) => {
            assert_eq!(input.source_id_before.as_ref(), Some(&expected_source));
            assert_eq!(input.source_id_after.as_ref(), Some(&expected_source));
        }
        other => panic!("expected SourceId completion input, got {other:?}"),
    }
}

#[tokio::test]
async fn linked_worktree_observation_refuses_foreign_repo_escaping_args_ambiguous_dirs_and_missing_provider()
 {
    let (fixture, runner, selector, linked) =
        linked_worktree_fixture("fail-closed", MailboxTestMode::Full, "wt-valid");
    let second_linked = fixture.root.join(".tmp").join("wt-second");
    let second_linked_text = test_run_display_path(&second_linked);
    run_git_test_command(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &second_linked_text,
            "HEAD",
        ],
    );
    let second_linked = fs::canonicalize(&second_linked).unwrap();

    // Separate unrelated Git repository outside the configured project.
    let foreign_repo = fixture
        .state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("foreign-repo");
    fs::create_dir_all(&foreign_repo).unwrap();
    run_git_test_command(&foreign_repo, &["init", "--quiet"]);
    let foreign_repo = fs::canonicalize(&foreign_repo).unwrap();

    let full_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
    ))
    .unwrap();
    let escaping_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path ../outside/Cargo.toml"
    ))
    .unwrap();
    let detached_escaping_line = format!(
        "node scripts/test-launcher.mjs focused --detach --input commit --notify session-notify --request-message-id {selector} -- cargo test --manifest-path ../outside/Cargo.toml"
    );
    let detached_escaping_cmd = engram_observed_focused_launch(
        &detached_escaping_line,
        &EngramObservationProvenance::Ambient,
    )
    .expect("detached focused command parses as launch observation");

    // (a0) Untyped launcher commands without an outer `--request-message-id`
    // (including `--request-message-id` placed only after `--`) must never enter
    // the linked-worktree observation fallback.
    let untyped_full_cmd =
        EngramHost::recognized_check("node scripts/test-launcher.mjs full --detach").unwrap();
    assert!(
        engram_project_launcher_worktree(
            &untyped_full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "an ordinary untyped launcher run without --request-message-id must not use the linked-worktree fallback"
    );
    let inner_flag_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit -- cargo test -- --request-message-id {selector}"
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &inner_flag_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "--request-message-id after -- must not satisfy the typed linked-worktree fallback"
    );

    // (a) Foreign repository outside the configured project is refused.
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&foreign_repo))]),
        )
        .is_none(),
        "a foreign Git repository must not satisfy project linked-worktree placement"
    );

    // (a2) Copied linked-worktree `.git` pointer in an unregistered sibling
    // directory must fail closed (admin dir `gitdir` backlink points elsewhere).
    let copied_wt = fixture.root.join(".tmp").join("copied-dot-git-wt");
    fs::create_dir_all(&copied_wt).unwrap();
    fs::copy(linked.join(".git"), copied_wt.join(".git")).unwrap();
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&copied_wt))]),
        )
        .is_none(),
        "a copied linked-worktree .git file without a matching admin gitdir backlink must fail closed"
    );

    // (a3) Network Git indirection (UNC `gitdir:` or UNC `commondir`) must fail
    // closed before touching the network.
    let unc_gitdir_wt = fixture.root.join(".tmp").join("unc-gitdir-wt");
    fs::create_dir_all(&unc_gitdir_wt).unwrap();
    fs::write(
        unc_gitdir_wt.join(".git"),
        "gitdir: //invalid.example/share/repo/.git/worktrees/wt-unc\n",
    )
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&unc_gitdir_wt))]),
        )
        .is_none(),
        "a .git file whose gitdir targets a UNC share must fail closed"
    );
    let unc_commondir_admin = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-unc-common");
    let unc_commondir_wt = fixture.root.join(".tmp").join("unc-commondir-wt");
    fs::create_dir_all(&unc_commondir_admin).unwrap();
    fs::create_dir_all(&unc_commondir_wt).unwrap();
    fs::write(
        unc_commondir_wt.join(".git"),
        format!("gitdir: {}\n", test_run_display_path(&unc_commondir_admin)),
    )
    .unwrap();
    fs::write(
        unc_commondir_admin.join("gitdir"),
        format!(
            "{}\n",
            test_run_display_path(&unc_commondir_wt.join(".git"))
        ),
    )
    .unwrap();
    fs::write(
        unc_commondir_admin.join("commondir"),
        "//invalid.example/share/repo/.git\n",
    )
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&unc_commondir_wt))]),
        )
        .is_none(),
        "a worktree admin dir whose commondir targets a UNC share must fail closed"
    );
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&unc_gitdir_wt),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "a project root whose .git file targets a UNC share must fail closed"
    );

    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&unc_commondir_wt),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "a project root whose admin commondir targets a UNC share must fail closed"
    );
    fs::remove_dir_all(&unc_commondir_admin).unwrap();

    // (a4) On Unix, two distinct registered linked worktrees whose paths collide
    // under separator-folding keys (`a/b` vs `a\\b`) must still fail closed as ambiguous.
    #[cfg(unix)]
    {
        let slash_wt = fixture
            .root
            .join(".tmp")
            .join("collide")
            .join("a")
            .join("b");
        let backslash_wt = fixture.root.join(".tmp").join("collide").join("a\\b");
        fs::create_dir_all(slash_wt.parent().unwrap()).unwrap();
        let slash_text = slash_wt.to_string_lossy().into_owned();
        let backslash_text = backslash_wt.to_string_lossy().into_owned();
        run_git_test_command(
            &fixture.root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &slash_text,
                "HEAD",
            ],
        );
        run_git_test_command(
            &fixture.root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &backslash_text,
                "HEAD",
            ],
        );
        let detached_focused = engram_observed_focused_launch(
            &format!(
                "node scripts/test-launcher.mjs focused --detach --input commit --notify session-notify --request-message-id {selector} -- cargo test --bin termal"
            ),
            &EngramObservationProvenance::Ambient,
        )
        .expect("detached focused parses");
        assert!(
            engram_project_launcher_worktree(
                &detached_focused,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(slash_text.clone()), Some(backslash_text.clone())]),
            )
            .is_none(),
            "distinct Unix linked worktrees colliding under backslash-folded keys must fail closed"
        );
        // Single cwd (`a/b`) with a symlinked argument resolving into `a\b/Cargo.toml`
        // must fail closed under native canonical component comparison.
        fs::write(
            backslash_wt.join("Cargo.toml"),
            "[package]\nname = \"other\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            backslash_wt.join("Cargo.toml"),
            slash_wt.join("linked-manifest.toml"),
        )
        .unwrap();
        let symlink_escape_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path linked-manifest.toml"
        ))
        .unwrap();
        assert!(
            engram_project_launcher_worktree(
                &symlink_escape_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(slash_text.clone())]),
            )
            .is_none(),
            "a symlink inside a/b resolving to a\\b/Cargo.toml must fail closed on Unix"
        );
        fs::write(
            slash_wt.join("local-manifest.toml"),
            "[package]\nname = \"self\"\n",
        )
        .unwrap();
        let in_worktree_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path local-manifest.toml"
        ))
        .unwrap();
        assert_eq!(
            engram_project_launcher_worktree(
                &in_worktree_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(slash_text)]),
            ),
            Some(fs::canonicalize(&slash_wt).unwrap()),
            "an in-worktree argument inside a/b must resolve to a/b"
        );
    }

    // (a5) Symmetric linked-worktree custody, standalone separate-git-dir, and
    // bounded Git metadata reads (4096-byte cap).
    // (a5.1) A project root holding a copied linked-worktree `.git` pointer must
    // fail closed instead of authorizing genuine worktrees of that repository.
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&copied_wt),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "a project root with a copied linked-worktree .git file must not authorize another worktree"
    );
    // (a5.2) A genuine registered linked worktree used as project root still
    // authorizes sibling registered linked worktrees of the same repository.
    assert_eq!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&second_linked),
            Some(&[Some(test_run_display_path(&linked))]),
        ),
        Some(linked.clone()),
        "a registered linked worktree as project root must authorize sibling linked worktrees"
    );
    // (a5.3) A candidate linked worktree whose admin `commondir` file is absent
    // must fail closed even when location and `gitdir` backlink match.
    let missing_common_wt = fixture.root.join(".tmp").join("wt-missing-commondir");
    let missing_common_text = test_run_display_path(&missing_common_wt);
    run_git_test_command(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &missing_common_text,
            "HEAD",
        ],
    );
    let missing_common_wt = fs::canonicalize(&missing_common_wt).unwrap();
    let missing_common_gitdir = fs::read_to_string(missing_common_wt.join(".git"))
        .unwrap()
        .trim()
        .strip_prefix("gitdir:")
        .unwrap()
        .trim()
        .to_owned();
    let missing_common_admin = PathBuf::from(&missing_common_gitdir);
    fs::remove_file(missing_common_admin.join("commondir")).unwrap();
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&missing_common_wt))]),
        )
        .is_none(),
        "a candidate linked worktree missing its admin commondir file must fail closed"
    );
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&missing_common_wt),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "a project root linked worktree missing its admin commondir file must fail closed"
    );
    // (a5.4) Oversized (>4096-byte) `.git` metadata pointer must be rejected
    // before parsing.
    let oversized_wt = fixture.root.join(".tmp").join("wt-oversized-dot-git");
    let oversized_text = test_run_display_path(&oversized_wt);
    run_git_test_command(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &oversized_text,
            "HEAD",
        ],
    );
    let oversized_wt = fs::canonicalize(&oversized_wt).unwrap();
    let original_dot_git = fs::read_to_string(oversized_wt.join(".git")).unwrap();
    fs::write(
        oversized_wt.join(".git"),
        format!("{}{}\n", original_dot_git.trim_end(), " ".repeat(4200)),
    )
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&oversized_wt))]),
        )
        .is_none(),
        "an oversized >4096-byte .git pointer file must fail closed"
    );
    // (a5.5) Real standalone `--separate-git-dir` project root remains supported
    // and authorizes its genuine linked worktrees.
    let sep_base = fixture
        .state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("separate-git-dir-case");
    let sep_project = sep_base.join("checkout");
    let sep_git_dir = sep_base.join("repo.git");
    fs::create_dir_all(&sep_base).unwrap();
    run_git_test_command(
        &sep_base,
        &[
            "init",
            "--quiet",
            &format!("--separate-git-dir={}", test_run_display_path(&sep_git_dir)),
            &test_run_display_path(&sep_project),
        ],
    );
    fs::write(sep_project.join("README.md"), "separate\n").unwrap();
    run_git_test_command(&sep_project, &["add", "README.md"]);
    run_git_test_command(
        &sep_project,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "-m",
            "seed",
        ],
    );
    let sep_linked = sep_base.join("wt-sep");
    let sep_linked_text = test_run_display_path(&sep_linked);
    run_git_test_command(
        &sep_project,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &sep_linked_text,
            "HEAD",
        ],
    );
    let sep_linked = fs::canonicalize(&sep_linked).unwrap();
    assert_eq!(
        engram_project_launcher_worktree(
            &full_cmd,
            &sep_project,
            Some(&sep_project),
            Some(&[Some(test_run_display_path(&sep_linked))]),
        ),
        Some(sep_linked),
        "a standalone --separate-git-dir project must authorize its genuine linked worktrees"
    );
    // (a5.6) On Unix, a real directory symlink targeting a UNC path inside a
    // locally spelled `gitdir:` must fail closed without following the redirect.
    #[cfg(unix)]
    {
        let symlink_unc_parent = fixture.root.join(".tmp").join("unc-link-parent");
        let symlink_unc_wt = fixture.root.join(".tmp").join("unc-link-wt");
        fs::create_dir_all(&symlink_unc_wt).unwrap();
        std::os::unix::fs::symlink("//invalid.example/share/repo", &symlink_unc_parent).unwrap();
        fs::write(
            symlink_unc_wt.join(".git"),
            format!(
                "gitdir: {}/worktrees/wt\n",
                symlink_unc_parent.to_string_lossy()
            ),
        )
        .unwrap();
        assert!(
            engram_project_launcher_worktree(
                &full_cmd,
                &fixture.root,
                Some(&symlink_unc_wt),
                Some(&[Some(test_run_display_path(&linked))]),
            )
            .is_none(),
            "a locally spelled gitdir traversing a symlink to a UNC share must fail closed"
        );
        fs::remove_file(&symlink_unc_parent).unwrap();
    }
    // (a5.7) On Windows, a real local NTFS junction in the path resolves
    // cleanly without false rejection, and cleanup removes only the junction.
    #[cfg(windows)]
    {
        let junction = fixture.root.join(".tmp").join("local-junction-wt");
        let junction_win = test_run_display_path(&junction).replace('/', "\\");
        let linked_win = test_run_display_path(&linked).replace('/', "\\");
        let output = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J", &junction_win, &linked_win])
            .output()
            .expect("mklink /J should run");
        assert!(
            output.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let resolved_via_junction = engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&junction))]),
        );
        fs::remove_dir(&junction).expect("remove test junction");
        assert_eq!(
            resolved_via_junction,
            Some(linked.clone()),
            "a local NTFS junction to a registered linked worktree must resolve canonically"
        );

        // (a5.8) Windows DOS lexical `..` vs junction physical `..` disagreement:
        // a junction inside `linked` pointing deeper into `linked/nested/deep`
        // followed by `../..` resolves inside `linked` physically, while Windows
        // DOS normalization climbs outside `linked`. Both local verification and
        // the linked-worktree fallback must fail closed, while a non-crossing
        // `..` under the junction remains allowed.
        let nested_deep = linked.join("nested").join("deep");
        fs::create_dir_all(&nested_deep).unwrap();
        let outside_manifest = linked.parent().unwrap().join("outside-cargo.toml");
        fs::write(&outside_manifest, "[package]\nname = \"outside\"\n").unwrap();
        let deep_junc = linked.join("deep-junc");
        let deep_junc_win = test_run_display_path(&deep_junc).replace('/', "\\");
        let nested_deep_win = test_run_display_path(&nested_deep).replace('/', "\\");
        let deep_out = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J", &deep_junc_win, &nested_deep_win])
            .output()
            .expect("mklink /J for deep-junc should run");
        assert!(
            deep_out.status.success(),
            "mklink /J for deep-junc failed: {}",
            String::from_utf8_lossy(&deep_out.stderr)
        );
        let junc_escape_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path deep-junc/../../outside-cargo.toml"
        ))
        .unwrap();
        let fallback_junc_escape = engram_project_launcher_worktree(
            &junc_escape_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        );
        let junc_inside_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path deep-junc/sub/../in-deep.toml"
        ))
        .unwrap();
        let fallback_junc_inside = engram_project_launcher_worktree(
            &junc_inside_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        );
        // Provider cwd climbing across `deep-junc` (where Windows DOS lexical
        // and physical resolutions disagree) must fail closed in the fallback.
        let junc_cwd_disagree = format!("{}/..", test_run_display_path(&deep_junc));
        let fallback_junc_cwd = engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(junc_cwd_disagree)]),
        );
        let junc_cwd_escape = format!("{}/../..", test_run_display_path(&deep_junc));
        let fallback_junc_cwd_escape = engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(junc_cwd_escape)]),
        );
        fs::remove_dir(&deep_junc).expect("remove deep-junc");
        assert!(
            fallback_junc_escape.is_none(),
            "Windows junction + parent traversal escaping under DOS lexical rules must fail closed in fallback"
        );
        assert_eq!(
            fallback_junc_inside,
            Some(linked.clone()),
            "non-crossing parent traversal beneath a local junction must remain allowed"
        );
        assert!(
            fallback_junc_cwd.is_none(),
            "a Windows DOS cwd whose junction + `..` lexical and physical resolutions disagree must fail closed"
        );
        assert!(
            fallback_junc_cwd_escape.is_none(),
            "a Windows DOS cwd escaping through junction + `../..` must fail closed"
        );

        // (a5.8b) Windows drive-root-relative paths (`\...` without drive prefix)
        // anchor to the trusted base's drive for both in-worktree arguments
        // (allowed) and out-of-worktree arguments (refused) in the fallback.
        let inside_manifest = linked.join("Cargo.toml");
        fs::write(&inside_manifest, "[package]\nname = \"inside\"\n").unwrap();
        let inside_display = test_run_display_path(&inside_manifest).replace('/', "\\");
        let inside_root_rel = &inside_display[2..];
        assert!(inside_root_rel.starts_with('\\'));
        let outside_display = test_run_display_path(&outside_manifest).replace('/', "\\");
        let outside_root_rel = &outside_display[2..];
        assert!(outside_root_rel.starts_with('\\'));
        let drive_root_inside_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path {inside_root_rel}"
        ))
        .unwrap();
        assert_eq!(
            engram_project_launcher_worktree(
                &drive_root_inside_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(test_run_display_path(&linked))]),
            ),
            Some(linked.clone()),
            "drive-root-relative in-worktree manifest must pass linked-worktree fallback"
        );
        let drive_root_outside_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path {outside_root_rel}"
        ))
        .unwrap();
        assert!(
            engram_project_launcher_worktree(
                &drive_root_outside_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(test_run_display_path(&linked))]),
            )
            .is_none(),
            "drive-root-relative out-of-worktree manifest must fail closed in fallback"
        );
    }

    // (a5.9) One-call `pushd "<linked>" && node scripts/test-launcher.mjs ...`
    // resolves through guarded shell-move resolution for valid typed requests
    // and rejects untyped one-call runs.
    let one_call_typed = EngramHost::recognized_check(&format!(
        "pushd \"{}\" && node scripts/test-launcher.mjs full --input commit --request-message-id {selector}",
        test_run_display_path(&linked)
    ))
    .unwrap();
    assert_eq!(
        engram_project_launcher_worktree(&one_call_typed, &fixture.root, Some(&fixture.root), None,),
        Some(linked.clone()),
        "typed one-call pushd into a registered linked worktree must resolve canonically"
    );
    let one_call_untyped = EngramHost::recognized_check(&format!(
        "pushd \"{}\" && node scripts/test-launcher.mjs full --detach",
        test_run_display_path(&linked)
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &one_call_untyped,
            &fixture.root,
            Some(&fixture.root),
            None,
        )
        .is_none(),
        "untyped one-call pushd without --request-message-id must not use the linked-worktree fallback"
    );

    // (a5.10) Provider cwd must equal the linked worktree root itself, the
    // launcher script must derive `repoRoot == actual_root` (rejecting nested
    // script aliases), and a linked worktree whose path contains both a space
    // and a comma works with quoted absolute launcher script and `--manifest-path`.
    let sub_dir = linked.join("sub");
    fs::create_dir_all(&sub_dir).unwrap();
    let sub_parent_manifest_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path ../Cargo.toml"
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &sub_parent_manifest_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&sub_dir))]),
        )
        .is_none(),
        "a linked worktree subdirectory must fail closed so stage cwd cannot diverge from argument containment"
    );
    let nested_script_cmd = EngramHost::recognized_check(&format!(
        "node nested/scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &nested_script_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "a launcher script whose derived repo root is a nested directory must fail closed"
    );
    let space_comma_wt = fixture.root.join(".tmp").join("wt with space,comma");
    let space_comma_wt_text = test_run_display_path(&space_comma_wt);
    run_git_test_command(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &space_comma_wt_text,
            "HEAD",
        ],
    );
    let space_comma_wt = fs::canonicalize(&space_comma_wt).unwrap();
    let space_comma_manifest = space_comma_wt.join("Cargo.toml");
    fs::write(&space_comma_manifest, "[package]\nname = \"space-comma\"\n").unwrap();
    let space_comma_script = space_comma_wt.join("scripts").join("test-launcher.mjs");
    let quoted_script_full_cmd = EngramHost::recognized_check(&format!(
        "node \"{}\" full --input commit --request-message-id {selector}",
        test_run_display_path(&space_comma_script)
    ))
    .unwrap();
    assert_eq!(
        engram_project_launcher_worktree(
            &quoted_script_full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&space_comma_wt))]),
        ),
        Some(space_comma_wt.clone()),
        "quoted absolute launcher script inside a linked worktree with spaces and commas must resolve"
    );
    let quoted_space_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path \"{}\"",
        test_run_display_path(&space_comma_manifest)
    ))
    .unwrap();
    assert_eq!(
        engram_project_launcher_worktree(
            &quoted_space_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&space_comma_wt))]),
        ),
        Some(space_comma_wt.clone()),
        "quoted absolute --manifest-path inside a linked worktree with spaces and commas must resolve"
    );
    let quoted_space_eq_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test \"--manifest-path={}\"",
        test_run_display_path(&space_comma_manifest)
    ))
    .unwrap();
    assert_eq!(
        engram_project_launcher_worktree(
            &quoted_space_eq_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&space_comma_wt))]),
        ),
        Some(space_comma_wt.clone()),
        "quoted --manifest-path=<path> inside a linked worktree with spaces and commas must resolve"
    );
    let outside_space_dir = fixture.root.join(".tmp").join("outside with space,comma");
    fs::create_dir_all(&outside_space_dir).unwrap();
    let outside_space_manifest = outside_space_dir.join("Cargo.toml");
    fs::write(&outside_space_manifest, "[package]\nname = \"out\"\n").unwrap();
    let quoted_outside_space_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path \"{}\"",
        test_run_display_path(&outside_space_manifest)
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &quoted_outside_space_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&space_comma_wt))]),
        )
        .is_none(),
        "quoted absolute --manifest-path outside a linked worktree with spaces and commas must fail closed"
    );
    // On Windows Git Bash, MSYS drive spellings (`/c/...`) for an absolute
    // launcher script, `--manifest-path`, and reported `cwd` resolve to the
    // linked worktree (including spaces and commas), while outside MSYS paths
    // fail closed.
    #[cfg(windows)]
    {
        let to_msys = |path: &FsPath| {
            let display = test_run_display_path(path);
            let bytes = display.as_bytes();
            assert!(
                bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':',
                "expected drive-prefixed display path, got {display:?}"
            );
            format!(
                "/{}{}",
                char::from(bytes[0]).to_ascii_lowercase(),
                &display[2..]
            )
        };
        let msys_wt = to_msys(&space_comma_wt);
        let msys_script = to_msys(&space_comma_script);
        let msys_manifest = to_msys(&space_comma_manifest);
        let msys_outside_manifest = to_msys(&outside_space_manifest);
        let msys_full_cmd = EngramHost::recognized_check(&format!(
            "bash -lc 'node \"{msys_script}\" full --input commit --request-message-id {selector}'"
        ))
        .unwrap();
        assert_eq!(
            engram_project_launcher_worktree(
                &msys_full_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(msys_wt.clone())]),
            ),
            Some(space_comma_wt.clone()),
            "Windows Git Bash typed FULL with an MSYS-spelled script path must resolve to the linked worktree"
        );
        let msys_manifest_cmd = EngramHost::recognized_check(&format!(
            "bash -lc 'node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path \"{msys_manifest}\"'"
        ))
        .unwrap();
        assert_eq!(
            engram_project_launcher_worktree(
                &msys_manifest_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(msys_wt.clone())]),
            ),
            Some(space_comma_wt.clone()),
            "Windows Git Bash focused --manifest-path with an MSYS-spelled path inside the worktree must resolve"
        );
        let msys_outside_cmd = EngramHost::recognized_check(&format!(
            "bash -lc 'node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path \"{msys_outside_manifest}\"'"
        ))
        .unwrap();
        assert!(
            engram_project_launcher_worktree(
                &msys_outside_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(msys_wt.clone())]),
            )
            .is_none(),
            "Windows Git Bash focused --manifest-path with an MSYS-spelled path outside the worktree must fail closed"
        );
        // Unmapped POSIX absolute paths (`/Users/...` without `/<drive>/`)
        // have an MSYS mount target rather than Windows drive-root-relative
        // semantics, so Windows Bash must refuse them (even when the same
        // drive-root-relative path exists inside the worktree), while native
        // PowerShell retains drive-root-relative resolution.
        let drive_root_rel = |path: &FsPath| {
            let display = test_run_display_path(path);
            let bytes = display.as_bytes();
            assert!(
                bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':',
                "expected drive-prefixed display path, got {display:?}"
            );
            display[2..].to_owned()
        };
        let root_rel_wt = drive_root_rel(&space_comma_wt);
        let root_rel_script = drive_root_rel(&space_comma_script);
        let root_rel_manifest = drive_root_rel(&space_comma_manifest);
        let bash_unmapped_script_cmd = EngramHost::recognized_check(&format!(
            "bash -lc 'node \"{root_rel_script}\" full --input commit --request-message-id {selector}'"
        ))
        .unwrap();
        assert!(
            engram_project_launcher_worktree(
                &bash_unmapped_script_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(msys_wt.clone())]),
            )
            .is_none(),
            "Windows Git Bash must refuse unmapped POSIX absolute script path {root_rel_script:?}"
        );
        let bash_unmapped_manifest_cmd = EngramHost::recognized_check(&format!(
            "bash -lc 'node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path \"{root_rel_manifest}\"'"
        ))
        .unwrap();
        let unmapped_probes = std::cell::Cell::new(0usize);
        assert!(
            engram_project_launcher_worktree_with_arg_path(
                &bash_unmapped_manifest_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(msys_wt.clone())]),
                |base, path| {
                    if path.to_string_lossy() == root_rel_manifest {
                        unmapped_probes.set(unmapped_probes.get() + 1);
                        panic!("unmapped Windows Bash path must be refused before resolution");
                    }
                    engram_canonical_local_path_with(
                        base,
                        path,
                        |_| true,
                        |candidate| {
                            fs::symlink_metadata(candidate).ok().map(|metadata| {
                                crate::host_reads::bounded_file_read::file_metadata_is_link(
                                    &metadata,
                                )
                            })
                        },
                        |candidate| fs::read_link(candidate).ok(),
                        |candidate| fs::canonicalize(candidate).ok(),
                    )
                },
            )
            .is_none(),
            "Windows Git Bash must refuse unmapped POSIX absolute --manifest-path {root_rel_manifest:?}"
        );
        assert_eq!(unmapped_probes.get(), 0);
        let pwsh_root_rel_manifest_cmd = EngramHost::recognized_check(&format!(
            "pwsh -Command 'node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path \"{root_rel_manifest}\"'"
        ))
        .unwrap();
        assert_eq!(
            engram_project_launcher_worktree(
                &pwsh_root_rel_manifest_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(test_run_display_path(&space_comma_wt))]),
            ),
            Some(space_comma_wt.clone()),
            "PowerShell must retain native drive-root-relative --manifest-path resolution"
        );
        assert!(
            engram_project_launcher_worktree(
                &msys_full_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(root_rel_wt)]),
            )
            .is_none(),
            "Windows fallback must refuse unmapped POSIX absolute cwd"
        );
    }

    // (b2) Bash-wrapped detached focused run with allowlisted leading env
    // assignments (`CARGO_TARGET_DIR`, `TMPDIR`) keeps its linked-worktree
    // observation, while an env-prefixed run with an escaping stage argument
    // or a focused stage `--engram-binary` pointing outside fails closed.
    let env_prefixed_detached_line = format!(
        "/bin/bash -lc 'CARGO_TARGET_DIR=/tmp/cargo-target TMPDIR=/tmp/run-tmp node scripts/test-launcher.mjs focused --detach --input commit --request-message-id {selector} -- cargo test --lib'"
    );
    let env_prefixed_detached_cmd = engram_observed_focused_launch(
        &env_prefixed_detached_line,
        &EngramObservationProvenance::Ambient,
    )
    .expect("env-prefixed detached focused launch must parse");
    let linked_cwd = test_run_display_path(&linked);
    assert_eq!(
        engram_project_launcher_worktree(
            &env_prefixed_detached_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(linked_cwd.clone())]),
        ),
        Some(fs::canonicalize(&linked).unwrap()),
        "allowlisted leading Bash env assignments on a typed detached focused run must preserve the linked-worktree observation"
    );
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-env-prefixed-detached",
        Some(&env_prefixed_detached_line),
        Some(&linked_cwd),
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let tool = sha256_hex(b"call-env-prefixed-detached");
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == tool)
            .expect("env-prefixed detached focused start must record an observation row");
        assert_eq!(
            row.summary.worktree,
            test_run_display_path(&fs::canonicalize(&linked).unwrap()),
            "env-prefixed detached focused command must stamp the linked worktree"
        );
    }
    let env_prefixed_escaping_line = format!(
        "/bin/bash -lc 'CARGO_TARGET_DIR=/tmp/cargo-target node scripts/test-launcher.mjs focused --detach --input commit --request-message-id {selector} -- cargo test --manifest-path \"{}\"'",
        test_run_display_path(&outside_space_manifest)
    );
    let env_prefixed_escaping_cmd = engram_observed_focused_launch(
        &env_prefixed_escaping_line,
        &EngramObservationProvenance::Ambient,
    )
    .expect("env-prefixed escaping detached focused launch must parse");
    assert!(
        engram_project_launcher_worktree(
            &env_prefixed_escaping_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(linked_cwd.clone())]),
        )
        .is_none(),
        "env-prefixed detached focused command with an escaping stage argument must fail closed"
    );
    for stage_binary_line in [
        format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test -- --engram-binary \"{}\"",
            test_run_display_path(&outside_space_manifest)
        ),
        format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test -- --engram-binary=\"{}\"",
            test_run_display_path(&outside_space_manifest)
        ),
    ] {
        let stage_binary_cmd = EngramHost::recognized_check(&stage_binary_line).unwrap();
        assert!(
            engram_project_launcher_worktree(
                &stage_binary_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(linked_cwd.clone())]),
            )
            .is_none(),
            "focused stage --engram-binary naming an outside-worktree path must fail closed: {stage_binary_line}"
        );
    }
    let in_worktree_binary = linked.join("scripts").join("test-launcher.mjs");
    let launcher_level_binary_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs full --engram-binary \"{}\" --request-message-id {selector}",
        test_run_display_path(&in_worktree_binary)
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &launcher_level_binary_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(linked_cwd.clone())]),
        )
        .is_none(),
        "launcher-level --engram-binary on full with an in-worktree operand must fail closed in engram_project_launcher_worktree"
    );

    // (b) Escaping argument in an otherwise valid linked worktree is refused
    // for both foreground focused and detached focused invocations.
    assert!(
        engram_project_launcher_worktree(
            &escaping_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "an escaping path argument must fail closed in a linked worktree"
    );
    assert!(
        engram_project_launcher_worktree(
            &detached_escaping_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(&linked))]),
        )
        .is_none(),
        "an escaping path argument on a detached focused launcher must fail closed in a linked worktree"
    );
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-detached-escaping",
        Some(&detached_escaping_line),
        Some(&linked_cwd),
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let tool = sha256_hex(b"call-detached-escaping");
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == tool)
            .expect("detached focused start must record an observation row");
        assert!(
            row.summary.worktree.is_empty(),
            "detached focused command with escaping argument must not stamp a linked worktree"
        );
    }
    // Late ACP description path must refuse escaping detached focused arguments too.
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-detached-escaping-late",
        None,
        Some(&linked_cwd),
    );
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-detached-escaping-late",
        Some(&detached_escaping_line),
        Some(&linked_cwd),
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let tool = sha256_hex(b"call-detached-escaping-late");
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == tool)
            .expect("late-described detached focused start must record an observation row");
        assert!(
            row.summary.worktree.is_empty(),
            "late-described detached focused command with escaping argument must not stamp a linked worktree"
        );
    }
    // Positive detached focused control with a non-escaping argument proves
    // the containment check above actually discriminated, on both initial start
    // and late ACP description paths.
    let detached_valid_line = format!(
        "node scripts/test-launcher.mjs focused --detach --input commit --notify session-notify --request-message-id {selector} -- cargo test --locked --bin termal -- linked_worktree_provider"
    );
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-detached-valid",
        Some(&detached_valid_line),
        Some(&linked_cwd),
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let tool = sha256_hex(b"call-detached-valid");
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == tool)
            .expect("valid detached focused start must record an observation row");
        assert_eq!(
            test_run_path_key(&row.summary.worktree),
            test_run_path_key(&linked_cwd),
            "valid detached focused command must stamp the linked worktree"
        );
    }
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-detached-valid-late",
        None,
        Some(&linked_cwd),
    );
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Ambient,
        "call-detached-valid-late",
        Some(&detached_valid_line),
        Some(&linked_cwd),
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let tool = sha256_hex(b"call-detached-valid-late");
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == tool)
            .expect("late-described valid detached focused start must record an observation row");
        assert_eq!(
            test_run_path_key(&row.summary.worktree),
            test_run_path_key(&linked_cwd),
            "late-described valid detached focused command must stamp the linked worktree"
        );
    }

    // (b2) Guarded argument containment inside the linked-worktree fallback:
    // a redirected symlink/junction in an argument or selector rejects network
    // targets with zero canonicalize calls, while absent in-worktree paths and
    // selectors still resolve cleanly and absent `..` escapes fail closed.
    let redirect_segment = std::ffi::OsStr::new("redirect-arg");
    for unc_target in [
        "//invalid.example/share/repo",
        r"\\invalid.example\share\repo",
        r"\\?\UNC\invalid.example\share\repo",
        r"\??\UNC\invalid.example\share\repo",
    ] {
        for redirected_line in [
            format!(
                "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path redirect-arg/Cargo.toml"
            ),
            format!(
                "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- pytest redirect-arg/tests/test_x.py::test_ok"
            ),
        ] {
            let redirected_cmd = EngramHost::recognized_check(&redirected_line).unwrap();
            let redirected_canonicalize_calls = std::cell::Cell::new(0usize);
            let resolved = engram_project_launcher_worktree_with_arg_path(
                &redirected_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(linked_cwd.clone())]),
                |base, path| {
                    let touches_redirect = path
                        .components()
                        .any(|component| component.as_os_str() == redirect_segment);
                    engram_canonical_local_path_with(
                        base,
                        path,
                        |_| true,
                        |candidate| {
                            if candidate.file_name() == Some(redirect_segment) {
                                Some(true)
                            } else {
                                fs::symlink_metadata(candidate).ok().map(|metadata| {
                                    crate::host_reads::bounded_file_read::file_metadata_is_link(
                                        &metadata,
                                    )
                                })
                            }
                        },
                        |candidate| {
                            if candidate.file_name() == Some(redirect_segment) {
                                Some(PathBuf::from(unc_target))
                            } else {
                                fs::read_link(candidate).ok()
                            }
                        },
                        |candidate| {
                            if touches_redirect {
                                redirected_canonicalize_calls
                                    .set(redirected_canonicalize_calls.get() + 1);
                                panic!(
                                    "canonicalize must never run for network-redirected argument {path:?}"
                                );
                            }
                            fs::canonicalize(candidate).ok()
                        },
                    )
                },
            );
            assert!(
                resolved.is_none(),
                "fallback argument redirecting to {unc_target:?} must fail closed"
            );
            assert_eq!(redirected_canonicalize_calls.get(), 0);
        }
    }

    // A Windows mapped network drive argument (`Z:\...`, MSYS `/z/...`, or
    // an interior drive-prefix-shaped segment `sub/Z:bar`) must be rejected
    // before the fallback issues any filesystem probe (`symlink_metadata`,
    // `read_link`, or `canonicalize`) on that drive.
    #[cfg(windows)]
    {
        for mapped_arg_line in [
            format!(
                "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path Z:\\share\\Cargo.toml"
            ),
            format!(
                "bash -lc 'node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path /z/share/Cargo.toml'"
            ),
            format!(
                "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path sub/Z:Cargo.toml"
            ),
        ] {
            let mapped_arg_cmd = EngramHost::recognized_check(&mapped_arg_line).unwrap();
            let mapped_probes = std::cell::Cell::new(0usize);
            let resolved = engram_project_launcher_worktree_with_arg_path(
                &mapped_arg_cmd,
                &fixture.root,
                Some(&fixture.root),
                Some(&[Some(linked_cwd.clone())]),
                |base, path| {
                    let is_mapped = path.to_string_lossy().to_ascii_uppercase().contains("Z:");
                    engram_canonical_local_path_with(
                        base,
                        path,
                        |drive| drive.to_ascii_uppercase() != b'Z',
                        |candidate| {
                            if is_mapped
                                || candidate
                                    .to_string_lossy()
                                    .to_ascii_uppercase()
                                    .contains("Z:")
                            {
                                mapped_probes.set(mapped_probes.get() + 1);
                                panic!("mapped drive must not be probed: {candidate:?}");
                            }
                            fs::symlink_metadata(candidate).ok().map(|metadata| {
                                crate::host_reads::bounded_file_read::file_metadata_is_link(
                                    &metadata,
                                )
                            })
                        },
                        |candidate| {
                            if is_mapped
                                || candidate
                                    .to_string_lossy()
                                    .to_ascii_uppercase()
                                    .contains("Z:")
                            {
                                mapped_probes.set(mapped_probes.get() + 1);
                                panic!("mapped drive must not call read_link: {candidate:?}");
                            }
                            fs::read_link(candidate).ok()
                        },
                        |candidate| {
                            if is_mapped
                                || candidate
                                    .to_string_lossy()
                                    .to_ascii_uppercase()
                                    .contains("Z:")
                            {
                                mapped_probes.set(mapped_probes.get() + 1);
                                panic!("mapped drive must not be canonicalized: {candidate:?}");
                            }
                            fs::canonicalize(candidate).ok()
                        },
                    )
                },
            );
            assert!(
                resolved.is_none(),
                "mapped or drive-prefix-shaped manifest path must fail closed: {mapped_arg_line}"
            );
            assert_eq!(mapped_probes.get(), 0);
        }
    }
    let absent_selector_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- pytest tests/nonexistent_suite.py::test_ok"
    ))
    .unwrap();
    assert_eq!(
        engram_project_launcher_worktree(
            &absent_selector_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(linked_cwd.clone())]),
        ),
        Some(linked.clone()),
        "absent in-worktree test selector must remain allowed in linked-worktree fallback"
    );
    let absent_escape_cmd = EngramHost::recognized_check(&format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path missing-dir/../../outside/Cargo.toml"
    ))
    .unwrap();
    assert!(
        engram_project_launcher_worktree(
            &absent_escape_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(linked_cwd.clone())]),
        )
        .is_none(),
        "absent path climbing out of the linked worktree must fail closed"
    );
    #[cfg(unix)]
    {
        let unc_arg_link = linked.join("unc-arg-link");
        std::os::unix::fs::symlink("//invalid.example/share/repo", &unc_arg_link).unwrap();
        let unc_arg_cmd = EngramHost::recognized_check(&format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test --manifest-path unc-arg-link/Cargo.toml"
        ))
        .unwrap();
        let result = engram_project_launcher_worktree(
            &unc_arg_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(linked_cwd.clone())]),
        );
        fs::remove_file(&unc_arg_link).unwrap();
        assert!(
            result.is_none(),
            "on-disk symlink to a UNC share inside a focused argument must fail closed"
        );
    }

    // (c) Ambiguous candidate directories naming two different linked worktrees fail closed.
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[
                Some(test_run_display_path(&linked)),
                Some(test_run_display_path(&second_linked)),
            ]),
        )
        .is_none(),
        "candidate directories across two distinct worktrees must fail closed"
    );

    // (c2) Non-existent directory under the project must not climb to the parent checkout.
    assert!(
        engram_project_launcher_worktree(
            &full_cmd,
            &fixture.root,
            Some(&fixture.root),
            Some(&[Some(test_run_display_path(
                &fixture.root.join(".tmp").join("nonexistent-worktree")
            ))]),
        )
        .is_none(),
        "a non-existent cwd must fail closed instead of climbing to an ancestor worktree"
    );

    // (c3) Relay-handle selector grammar passes linked-worktree placement too.
    let relay_cmd = EngramHost::recognized_check(
        "node scripts/test-launcher.mjs full --input commit --request-message-id relay-message-QWJjMTIz_-",
    )
    .unwrap();
    let relay_root = engram_project_launcher_worktree(
        &relay_cmd,
        &fixture.root,
        Some(&fixture.root),
        Some(&[Some(test_run_display_path(&linked))]),
    )
    .expect("relay-message selector in valid linked worktree must resolve");
    assert_eq!(
        test_run_path_key(&test_run_display_path(&relay_root)),
        test_run_path_key(&test_run_display_path(&linked))
    );

    // (d) A registered linked-worktree FULL with no provider observation stays
    // explicitly uncredited and refused with provider_observation_missing.
    let id = format!("test-{}", Uuid::new_v4());
    let mut request = full_request(&linked, &test_run_timestamp());
    request["owner"] = json!(runner);
    request["creatorPid"] = json!(std::process::id());
    request["detached"] = json!(false);
    request["input"] = json!("commit");
    request["requestMessageId"] = json!(selector);
    let directory = write_run(
        &linked_runs_dir(&linked),
        &id,
        request,
        Some(running_results(Some(717))),
    );
    let (status, ack) =
        post_selected_registration(&fixture, &runner, &id, &directory, &selector).await;
    assert_eq!(status, StatusCode::CREATED, "{ack}");
    let source = json!({
        "commit": "1".repeat(40),
        "tree": "2".repeat(40),
        "submodules": [],
        "changes": [],
    });
    write_terminal_source_results(&directory, &id, MailboxTestMode::Full, true, &source);
    fixture.refresh(&[]);

    let registration = fixture.state.inner.lock().unwrap().test_run_registrations[&id].clone();
    assert!(registration.native_completion.is_none());
    assert!(registration.verification_record.is_none());
    let refusal = registration
        .native_completion_refusal
        .as_ref()
        .expect("missing provider observation must record explicit refusal");
    assert_eq!(
        refusal.code,
        TestRunNativeCompletionRefusalCode::ProviderObservationMissing
    );
    assert_eq!(
        refusal
            .observed
            .get(&TestRunNativeCompletionFact::ProviderPresent),
        Some(&false)
    );
    let durable = fixture
        .state
        .read_durable_native_test_run(&registration)
        .unwrap()
        .unwrap();
    assert!(durable.completion.is_none());
}

#[test]
fn local_path_resolution_rejects_network_link_redirects_before_canonicalize() {
    for untrusted in [
        "//invalid.example/share/repo",
        r"\\invalid.example\share\repo",
        r"\\?\UNC\invalid.example\share\repo",
        r"\??\UNC\invalid.example\share\repo",
        r"\\.\pipe\termal",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\repo",
        r"\??\Volume{00000000-0000-0000-0000-000000000000}\repo",
    ] {
        assert!(
            engram_is_untrusted_link_target(FsPath::new(untrusted)),
            "expected {untrusted:?} to be rejected as an untrusted link target"
        );
    }
    for local in [r"C:\repo\wt", r"\\?\C:\repo\wt", r"\??\C:\repo\wt", "../.."] {
        assert!(
            !engram_is_untrusted_link_target(FsPath::new(local)),
            "expected {local:?} to be allowed as a local path"
        );
    }

    let (base, link_dir, target_input, local_redirect_target, expected_local) = if cfg!(windows) {
        (
            PathBuf::from(r"C:\work"),
            PathBuf::from(r"C:\work\redirect"),
            PathBuf::from(r"C:\work\redirect\worktrees\wt"),
            PathBuf::from(r"\??\C:\real\repo"),
            PathBuf::from(r"\\?\C:\real\repo\worktrees\wt"),
        )
    } else {
        (
            PathBuf::from("/work"),
            PathBuf::from("/work/redirect"),
            PathBuf::from("/work/redirect/worktrees/wt"),
            PathBuf::from("/real/repo"),
            PathBuf::from("/real/repo/worktrees/wt"),
        )
    };

    for unc_target in [
        "//invalid.example/share/repo",
        r"\\invalid.example\share\repo",
        r"\\?\UNC\invalid.example\share\repo",
        r"\??\UNC\invalid.example\share\repo",
    ] {
        let mut canonicalize_calls = 0usize;
        let resolved = engram_resolve_local_path_with(
            Some(&base),
            &target_input,
            true,
            |_| true,
            |candidate| Some(candidate == link_dir),
            |candidate| {
                assert_eq!(candidate, link_dir);
                Some(PathBuf::from(unc_target))
            },
            |_candidate| {
                canonicalize_calls += 1;
                panic!("canonicalize must never run after a network link redirect");
            },
        );
        assert!(
            resolved.is_none(),
            "intermediate link to {unc_target:?} must fail closed"
        );
        assert_eq!(canonicalize_calls, 0);
    }

    // Chained link loop must terminate at hop budget without calling canonicalize.
    let mut loop_canonicalize_calls = 0usize;
    let looped = engram_resolve_local_path_with(
        Some(&base),
        &target_input,
        true,
        |_| true,
        |candidate| Some(candidate == link_dir),
        |_candidate| Some(PathBuf::from("redirect")),
        |_candidate| {
            loop_canonicalize_calls += 1;
            panic!("canonicalize must never run on a symlink loop");
        },
    );
    assert!(looped.is_none());
    assert_eq!(loop_canonicalize_calls, 0);

    // Leaf link when `follow_final_link == false` must fail closed without canonicalize.
    let mut leaf_canonicalize_calls = 0usize;
    let leaf_rejected = engram_resolve_local_path_with(
        Some(&base),
        &link_dir,
        false,
        |_| true,
        |candidate| Some(candidate == link_dir),
        |_candidate| panic!("final link must be rejected before read_link"),
        |_candidate| {
            leaf_canonicalize_calls += 1;
            panic!("canonicalize must never run on a rejected leaf link");
        },
    );
    assert!(leaf_rejected.is_none());
    assert_eq!(leaf_canonicalize_calls, 0);

    // Local intermediate redirect (including Windows NT `\??\C:\...`) resolves
    // cleanly and calls canonicalize only after all components are validated.
    let mut local_canonicalize_calls = 0usize;
    let local_resolved = engram_resolve_local_path_with(
        Some(&base),
        &target_input,
        true,
        |_| true,
        |candidate| Some(candidate == link_dir),
        |candidate| {
            assert_eq!(candidate, link_dir);
            Some(local_redirect_target.clone())
        },
        |candidate| {
            local_canonicalize_calls += 1;
            Some(candidate.to_path_buf())
        },
    );
    assert_eq!(local_resolved, Some(expected_local));
    assert_eq!(local_canonicalize_calls, 1);

    // Guarded `engram_resolve_fallback_pushd_dir_with` (used by one-call
    // `pushd` inside the linked-worktree fallback) rejects network redirects
    // with zero canonicalize calls and preserves climbing ambiguity.
    for unc_target in [
        "//invalid.example/share/repo",
        r"\\invalid.example\share\repo",
        r"\\?\UNC\invalid.example\share\repo",
        r"\??\UNC\invalid.example\share\repo",
    ] {
        let mut shell_canonicalize_calls = 0usize;
        let resolved_move = engram_resolve_fallback_pushd_dir_with(
            &target_input.to_string_lossy(),
            |base, path| {
                engram_resolve_local_path_with(
                    base,
                    path,
                    true,
                    |_| true,
                    |candidate| Some(candidate == link_dir),
                    |candidate| {
                        assert_eq!(candidate, link_dir);
                        Some(PathBuf::from(unc_target))
                    },
                    |_candidate| {
                        shell_canonicalize_calls += 1;
                        panic!("canonicalize must never run for network-redirected pushd");
                    },
                )
            },
            |_dir| true,
        );
        assert!(
            resolved_move.is_none(),
            "fallback pushd traversing link to {unc_target:?} must fail closed"
        );
        assert_eq!(shell_canonicalize_calls, 0);
    }
    let climbing_input = link_dir.join("..");
    let ambiguous_move = engram_resolve_fallback_pushd_dir_with(
        &climbing_input.to_string_lossy(),
        |base, path| {
            engram_resolve_local_path_with(
                base,
                path,
                true,
                |_| true,
                |candidate| Some(candidate == link_dir),
                |candidate| {
                    assert_eq!(candidate, link_dir);
                    Some(local_redirect_target.clone())
                },
                |candidate| Some(candidate.to_path_buf()),
            )
        },
        |_dir| true,
    );
    assert!(
        ambiguous_move.is_none(),
        "fallback pushd climbing across a link where lexical != physical must fail closed"
    );

    // On Windows, mapped network drives (both direct and obtained through a
    // local junction/symlink redirect) must fail closed before any filesystem
    // probe (`inspect`, `read_link`, or `canonicalize`) touches the mapped
    // drive, and `engram_resolve_local_path_with` must also guard the
    // lexically-collapsed DOS interpretation of a climbing cwd.
    #[cfg(windows)]
    {
        for mapped_input in [
            r"Z:\share\repo\Cargo.toml",
            r"\\?\Z:\share\repo\Cargo.toml",
            r"foo\Z:bar",
            r"foo\Z:",
        ] {
            let probe_calls = std::cell::Cell::new(0usize);
            let resolved = engram_resolve_local_path_with(
                Some(&base),
                FsPath::new(mapped_input),
                true,
                |drive| drive.to_ascii_uppercase() != b'Z',
                |_candidate| {
                    probe_calls.set(probe_calls.get() + 1);
                    panic!("inspect must never run on a mapped or drive-prefix-shaped segment");
                },
                |_candidate| {
                    probe_calls.set(probe_calls.get() + 1);
                    panic!("read_link must never run on a mapped or drive-prefix-shaped segment");
                },
                |_candidate| {
                    probe_calls.set(probe_calls.get() + 1);
                    panic!(
                        "canonicalize must never run on a mapped or drive-prefix-shaped segment"
                    );
                },
            );
            assert!(
                resolved.is_none(),
                "mapped or interior drive-prefix path {mapped_input:?} must fail closed before any probe"
            );
            assert_eq!(probe_calls.get(), 0);
        }

        // Post-canonicalize drive check must reject a canonicalized output on a
        // non-local drive for both RequireExisting and AllowMissingSuffix modes.
        let post_canon_existing = engram_resolve_local_path_with(
            Some(&base),
            FsPath::new("sub"),
            true,
            |drive| drive.to_ascii_uppercase() != b'Z',
            |_candidate| Some(false),
            |_candidate| None,
            |_candidate| Some(PathBuf::from(r"\\?\Z:\share\repo")),
        );
        assert!(
            post_canon_existing.is_none(),
            "post-canonicalize mapped drive must fail closed for RequireExisting"
        );
        let post_canon_missing = engram_canonical_local_path_with(
            Some(&base),
            FsPath::new(r"sub\missing"),
            |drive| drive.to_ascii_uppercase() != b'Z',
            |candidate| {
                (candidate.file_name() == Some(std::ffi::OsStr::new("sub"))).then_some(false)
            },
            |_candidate| None,
            |_candidate| Some(PathBuf::from(r"\\?\Z:\share\repo")),
        );
        assert!(
            post_canon_missing.is_none(),
            "post-canonicalize mapped drive must fail closed for AllowMissingSuffix"
        );

        for mapped_redirect in [r"\??\Z:\share\repo", r"Z:\share\repo", r"\\?\Z:\share\repo"] {
            let mapped_probe_calls = std::cell::Cell::new(0usize);
            let resolved = engram_resolve_local_path_with(
                Some(&base),
                &target_input,
                true,
                |drive| drive.to_ascii_uppercase() != b'Z',
                |candidate| {
                    if candidate
                        .to_string_lossy()
                        .to_ascii_uppercase()
                        .contains("Z:")
                    {
                        mapped_probe_calls.set(mapped_probe_calls.get() + 1);
                        panic!("inspect must never touch mapped drive after redirect");
                    }
                    Some(candidate == link_dir)
                },
                |candidate| {
                    assert_eq!(candidate, link_dir);
                    Some(PathBuf::from(mapped_redirect))
                },
                |_candidate| {
                    mapped_probe_calls.set(mapped_probe_calls.get() + 1);
                    panic!("canonicalize must never run after redirect to mapped drive");
                },
            );
            assert!(
                resolved.is_none(),
                "redirect to mapped drive {mapped_redirect:?} must fail closed before probing Z:"
            );
            assert_eq!(mapped_probe_calls.get(), 0);
        }

        let junc = PathBuf::from(r"C:\work\deep-junc");
        let lexical_redirect = PathBuf::from(r"C:\unc-sibling");
        let climbing_cwd = PathBuf::from(r"C:\work\deep-junc\..\..\unc-sibling\wt");
        let mut lexical_canonicalize_calls = 0usize;
        let resolved_cwd = engram_resolve_local_path_with(
            None,
            &climbing_cwd,
            true,
            |_| true,
            |candidate| Some(candidate == junc || candidate == lexical_redirect),
            |candidate| {
                if candidate == junc {
                    Some(PathBuf::from(r"\??\C:\work\nested\deep"))
                } else if candidate == lexical_redirect {
                    Some(PathBuf::from(r"\\invalid.example\share\repo"))
                } else {
                    None
                }
            },
            |candidate| {
                if candidate.to_string_lossy().contains("invalid.example")
                    || candidate == lexical_redirect.join("wt")
                {
                    lexical_canonicalize_calls += 1;
                    panic!("canonicalize must never run for a lexical UNC redirect");
                }
                Some(candidate.to_path_buf())
            },
        );
        assert!(
            resolved_cwd.is_none(),
            "Windows climbing cwd whose lexical interpretation hits a UNC redirect must fail closed"
        );
        assert_eq!(lexical_canonicalize_calls, 0);
    }
}
