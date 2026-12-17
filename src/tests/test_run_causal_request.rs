// A selected original mailbox request is part of immutable launch identity.
// Registration owns custody; editing launcher artifacts cannot create it.
use super::*;

fn causal_fixture(label: &str, mode: MailboxTestMode) -> (RunFixture, String, String) {
    causal_fixture_with_host(RunFixture::new(label), mode)
}

fn causal_fixture_with_host(
    mut fixture: RunFixture,
    mode: MailboxTestMode,
) -> (RunFixture, String, String) {
    fixture.state.mailbox_store = Arc::new(
        MailboxStore::open(&resolve_coordination_persistence_path(
            fixture.state.persistence_path.as_path(),
        ))
        .unwrap(),
    );
    let sender = owner(&fixture);
    let runner = owner(&fixture);
    native_origin::bind_native_host(&fixture);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        for session in [&sender, &runner] {
            let index = inner.find_session_index(session).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
        }
    }
    let request = crate::tests::mailboxes::test_request::typed_request(mode);
    let capture = fixture
        .state
        .prepare_mailbox_test_request(&sender, "causal-send", Some(&request))
        .unwrap()
        .unwrap();
    let receipt = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "test this committed input".into(),
                idempotency_key: "causal-send".into(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(capture),
        )
        .unwrap();
    (fixture, runner, receipt.message_id)
}

fn selected_run(
    fixture: &RunFixture,
    session: &str,
    run: &str,
    message: &str,
    mode: MailboxTestMode,
) -> PathBuf {
    let directory = committed_run(fixture, session, run);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["full"] = json!(mode == MailboxTestMode::Full);
    request["requestMessageId"] = json!(message);
    fs::write(path, request.to_string()).unwrap();
    directory
}

#[test]
fn typed_capture_uses_each_actual_held_claim_and_named_root_without_a_focus_fallback() {
    let mut fixture = RunFixture::new("causal-held-capture");
    fixture.state.mailbox_store = Arc::new(
        MailboxStore::open(&resolve_coordination_persistence_path(
            fixture.state.persistence_path.as_path(),
        ))
        .unwrap(),
    );
    let sender = owner(&fixture);
    let runner = owner(&fixture);
    native_origin::bind_native_host(&fixture);
    let binding = EngramControlWorkBinding {
        root_execution_id: Uuid::new_v4().to_string(),
        work_id: Uuid::new_v4().to_string(),
        run_id: Uuid::new_v4().to_string(),
        work_revision: 5,
        claim_id: Uuid::new_v4().to_string(),
        claim_fence: 2,
    };
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.join("private-current-store.db"),
        project_id: "canonical-project".into(),
    };
    let root = named_root::name_root(
        &fixture,
        &store,
        &binding,
        &sender,
        &fs::canonicalize(&fixture.root).unwrap(),
        7,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    transport.replace_held_claims([Ok(EngramHeldClaims {
        items: vec![EngramHeldClaim {
            work_id: binding.work_id.clone(),
            short_ref: format!("w-{}", binding.work_id.rsplit('-').next().unwrap()),
            claim_id: binding.claim_id.clone(),
            claim_fence: binding.claim_fence,
            focused: false,
            control_binding: Some(binding.clone()),
        }],
        omitted: 1,
    })]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    let mut request = crate::tests::mailboxes::test_request::typed_request(MailboxTestMode::Full);
    request.targets[0].work_ref = binding.work_id.clone();
    let mut unheld = request.targets[0].clone();
    unheld.work_ref = Uuid::new_v4().to_string();
    request.targets.push(unheld);
    let capture = fixture
        .state
        .prepare_mailbox_test_request(&sender, "held-capture", Some(&request))
        .unwrap()
        .unwrap();
    assert_eq!(transport.held_claim_reads(), 1);
    let first = capture.payload.targets[0].association.as_ref().unwrap();
    assert_eq!(first.binding, binding);
    assert_eq!(first.root.workspace_id, root.root);
    assert_eq!(first.root.generation, 7);
    assert!(capture.payload.targets[0].uncredited_reason.is_none());
    assert!(capture.payload.targets[1].association.is_none());
    assert!(
        capture.payload.targets[1]
            .uncredited_reason
            .as_ref()
            .unwrap()
            .starts_with("association_stale")
    );
    assert_eq!(capture.sender_scope.as_ref().unwrap().store, store);
    assert!(!format!("{:?}", capture.sender_scope).contains("private-current-store.db"));
    let target = fixture
        .state
        .native_mailbox_relay_descriptor(&runner)
        .unwrap()
        .principal;
    let bound = capture.for_recipient(&target).unwrap();
    let input = MailboxAppendInput {
        sender_session_id: sender.clone(),
        sender_name: "Sender".into(),
        target_session_id: runner,
        target_name: "Runner".into(),
        body: "captured once".into(),
        idempotency_key: "held-capture".into(),
        topic: None,
        state_stamp: None,
    };
    fixture
        .state
        .mailbox_store
        .append_with_test_request_custody(
            &input,
            Some(&bound.payload),
            bound.sender_scope.as_ref(),
            || Ok(()),
            |_, _| Ok(()),
        )
        .unwrap();
    transport.replace_held_claims([Err(EngramTransportError::transport(
        "service later unavailable",
    ))]);
    let replay = fixture
        .state
        .prepare_mailbox_test_request(&sender, "held-capture", Some(&request))
        .unwrap()
        .unwrap();
    assert_eq!(replay.payload, bound.payload);
    assert_eq!(replay.sender_scope, bound.sender_scope);
    assert_eq!(
        transport.held_claim_reads(),
        1,
        "retry does not capture from a later focus or service state"
    );
}

#[tokio::test]
async fn native_full_and_focused_custody_replay_reload_and_echo_the_same_original() {
    for mode in [MailboxTestMode::Full, MailboxTestMode::Focused] {
        let (fixture, runner, message) = causal_fixture("causal-echo", mode);
        let id = "test-causal-echo";
        let directory = selected_run(&fixture, &runner, id, &message, mode);
        let app = app_router(fixture.state.clone());
        let post = |selector: &str| {
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{runner}/test-runs"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"runId":id, "runDirectory":test_run_display_path(&directory),
                "requestMessageId":selector})
                    .to_string(),
                ))
                .unwrap()
        };
        let (bad, _): (StatusCode, Value) = request_json(
            &app,
            post("mailbox-message-99999999-9999-4999-8999-999999999999"),
        )
        .await;
        assert!(bad.is_client_error());
        for _ in 0..2 {
            let (status, receipt): (StatusCode, Value) = request_json(&app, post(&message)).await;
            assert!(status.is_success(), "{status}: {receipt}");
            assert_eq!(receipt["registered"], true);
        }
        let original = fixture.state.inner.lock().unwrap().test_run_registrations[id].clone();
        let causal = test_run_causal_request(&original).unwrap();
        assert_eq!(causal.request_message_id, message);
        assert_eq!(causal.canonical_message_id, message);
        assert_eq!(causal.runner.native_session_id, runner);
        assert_eq!(causal.payload.mode, mode);
        assert!(
            original.verification_record.is_none(),
            "registration does not create verification credit"
        );
        let loaded = load_state(fixture.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        assert_eq!(
            test_run_causal_request(&loaded.test_run_registrations[id]),
            Some(causal)
        );
        for indexed in [false, true] {
            if indexed {
                fixture.refresh(&[std::process::id()]);
            }
            for suffix in ["", "?view=registration"] {
                let (status, response): (StatusCode, Value) = request_json(
                    &app,
                    Request::builder()
                        .uri(format!("/api/test-runs/{id}{suffix}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{response}");
                assert_eq!(response["run"]["requestMessageId"], message);
            }
        }
        let second = selected_run(&fixture, &runner, "test-causal-replacement", &message, mode);
        assert!(
            fixture
                .state
                .register_test_run(
                    &runner,
                    registration_request("test-causal-replacement", &second)
                )
                .is_err()
        );
        assert_eq!(
            fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .len(),
            1
        );
    }
}

#[test]
fn selected_request_rejects_wrong_mode_plain_input_and_replaced_recipient() {
    let (fixture, runner, message) = causal_fixture("causal-refusals", MailboxTestMode::Focused);
    let sender = fixture
        .state
        .mailbox_store
        .read_message(&runner, &message)
        .unwrap()
        .sender_session_id;
    let wrong_owner = selected_run(
        &fixture,
        &sender,
        "test-causal-sender-is-not-runner",
        &message,
        MailboxTestMode::Focused,
    );
    assert!(
        fixture
            .state
            .register_test_run(
                &sender,
                registration_request("test-causal-sender-is-not-runner", &wrong_owner)
            )
            .is_err(),
        "knowing the original key and message never makes its sender the native runner"
    );
    let id = "test-causal-refused";
    let directory = selected_run(&fixture, &runner, id, &message, MailboxTestMode::Full);
    assert!(
        fixture
            .state
            .register_test_run(&runner, registration_request(id, &directory))
            .is_err()
    );
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["full"] = json!(false);
    request["input"] = json!("plain");
    fs::write(&path, request.to_string()).unwrap();
    assert!(
        fixture
            .state
            .register_test_run(&runner, registration_request(id, &directory))
            .is_err()
    );
    request["input"] = json!("commit");
    fs::write(path, request.to_string()).unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].federation_native_creation_id = Uuid::new_v4().to_string();
    }
    assert!(
        fixture
            .state
            .register_test_run(&runner, registration_request(id, &directory))
            .is_err()
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(id)
    );
}

#[test]
fn concurrent_registrations_cannot_consume_the_same_causal_request_twice() {
    let (fixture, runner, message) = causal_fixture("causal-concurrent", MailboxTestMode::Full);
    let inputs = ["test-causal-concurrent-a", "test-causal-concurrent-b"]
        .into_iter()
        .map(|id| {
            (
                id,
                selected_run(&fixture, &runner, id, &message, MailboxTestMode::Full),
            )
        })
        .collect::<Vec<_>>();
    let responses = phase_sync::run_concurrently(inputs.into_iter().map(|(id, directory)| {
        let state = fixture.state.clone();
        let runner = runner.clone();
        move || state.register_test_run(&runner, registration_request(id, &directory))
    }));
    assert_eq!(responses.iter().filter(|result| result.is_ok()).count(), 1);
    let refusal = responses
        .into_iter()
        .find_map(|result| result.err())
        .unwrap();
    assert_eq!(refusal.status, StatusCode::CONFLICT);
    assert!(refusal.message.contains("already consumed"), "{refusal:?}");
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(inner.test_run_registrations.len(), 1);
    assert!(
        inner
            .test_run_registrations
            .values()
            .all(|row| test_run_causal_request(row).is_some())
    );
}

#[test]
fn compacted_registration_keeps_single_use_custody_after_primary_reload() {
    let (fixture, runner, message) = causal_fixture("causal-compacted", MailboxTestMode::Full);
    let id = "test-causal-compacted";
    let directory = selected_run(&fixture, &runner, id, &message, MailboxTestMode::Full);
    fixture
        .state
        .register_test_run(&runner, registration_request(id, &directory))
        .unwrap();
    fixture.refresh(&[std::process::id()]);
    let summary = fixture.summary(id);
    {
        // Install the real registration in the existing survivor collection.
        // This tests its persistence/admission boundary, not compaction policy.
        let mut inner = fixture.state.inner.lock().unwrap();
        let registration = inner.test_run_registrations.remove(id).unwrap();
        inner.test_run_compacted.insert(
            id.into(),
            TestRunCompacted {
                compacted: true,
                request_identity: Some(registration.request_identity.clone()),
                summary,
                registration: Some(registration),
                observations: Vec::new(),
                request_stamp: None,
                results_stamp: None,
                reason: "fixture retained original registration".into(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        fixture.state.persist_internal_locked(&inner).unwrap();
    }
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(
        test_run_causal_request(loaded.test_run_compacted[id].registration.as_ref().unwrap())
            .is_some()
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_registrations = loaded.test_run_registrations;
        inner.test_run_compacted = loaded.test_run_compacted;
    }
    let replacement = selected_run(
        &fixture,
        &runner,
        "test-after-compaction",
        &message,
        MailboxTestMode::Full,
    );
    assert!(
        fixture
            .state
            .register_test_run(
                &runner,
                registration_request("test-after-compaction", &replacement)
            )
            .is_err()
    );
}

#[test]
fn remote_observer_projection_excludes_causal_custody_and_refuses_injected_identity() {
    let (fixture, runner, message) = causal_fixture("causal-observer", MailboxTestMode::Full);
    let id = "test-causal-observer";
    let directory = selected_run(&fixture, &runner, id, &message, MailboxTestMode::Full);
    fixture
        .state
        .register_test_run(&runner, registration_request(id, &directory))
        .unwrap();
    let registration = fixture.state.inner.lock().unwrap().test_run_registrations[id].clone();
    let origin = registration.native_origin.unwrap();
    assert!(origin.causal_request.is_some());
    let identity = RemoteTestRunIdentity {
        origin: origin.clone(),
        run_id: id.into(),
        request_identity: registration.request_identity,
        locator_identity: registration.locator_identity.unwrap(),
        started_at: registration.started_at,
    };
    let mut without_custody = identity.clone();
    without_custody.origin.causal_request = None;
    assert_eq!(
        identity, without_custody,
        "private registration custody is outside observer equality"
    );
    let mut another_scope = without_custody;
    another_scope.origin.project_scope = Some("another-project".into());
    assert_ne!(
        identity, another_scope,
        "ordinary origin identity fields remain part of equality"
    );
    let mut wire = serde_json::to_value(&identity).unwrap();
    assert!(wire["origin"].get("causalRequest").is_none());
    assert!(
        serde_json::from_value::<RemoteTestRunIdentity>(wire.clone())
            .unwrap()
            .origin
            .causal_request
            .is_none()
    );
    wire["origin"]["causalRequest"] = serde_json::to_value(origin.causal_request.unwrap()).unwrap();
    assert!(serde_json::from_value::<RemoteTestRunIdentity>(wire).is_err());
}

#[test]
fn pending_or_changed_selector_never_acknowledges_a_different_causal_request() {
    for case in ["deadline", "selector_changed"] {
        let (mut fixture, runner, message) =
            causal_fixture("causal-pending", MailboxTestMode::Full);
        let id = "test-causal-pending";
        let directory = selected_run(&fixture, &runner, id, &message, MailboxTestMode::Full);
        let original_request = fs::read(directory.join("request.json")).unwrap();
        let (tx, rx) = mpsc::channel();
        fixture.state.persist_tx = tx;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let worker = {
            let state = fixture.state.clone();
            let runner = runner.clone();
            let directory = directory.clone();
            std::thread::spawn(move || {
                TEST_TEST_RUN_REGISTRATION_FENCE_SENT.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || ready_tx.send(()).unwrap()));
                });
                let result = state.register_test_run(&runner, registration_request(id, &directory));
                reply_tx.send(result).unwrap();
            })
        };
        let mut batch = PersistFenceBatch::default();
        let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ready_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap();
            assert!(matches!(
                rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap(),
                PersistRequest::Delta
            ));
            let PersistRequest::Fence(fence) = rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap()
            else {
                panic!("registration must queue its original content fence");
            };
            let expected = match &fence.target {
                PersistFenceTarget::TestRunRegistration(expected) => expected.clone(),
                _ => panic!("registration fence target"),
            };
            assert_eq!(
                test_run_causal_request(&expected)
                    .unwrap()
                    .request_message_id,
                message
            );
            assert!(
                matches!(reply_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
                "enqueue is not a durable ACK"
            );
            if case == "deadline" {
                assert!(matches!(
                    fence.completion.poll_at(fence.completion.deadline),
                    Some(Err(PersistFenceError::Deadline))
                ));
            } else {
                select_message(
                    &directory,
                    json!("mailbox-message-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
                );
            }
            batch.accept(PersistRequest::Fence(fence));
            let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
            let mut cache = SqlitePersistConnectionCache::new();
            persist_delta_with_fences(
                &mut cache,
                fixture.state.persistence_path.as_path(),
                &delta,
                &mut batch,
            )
            .unwrap();
        }));
        batch.drain(&rx, true);
        batch.fail(PersistFenceError::Shutdown);
        worker.join().unwrap();
        if let Err(panic) = written {
            std::panic::resume_unwind(panic);
        }
        let error = match reply_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
            Err(error) => error,
            Ok(_) => panic!("unsettled or changed request must not receive an ACK"),
        };
        if case == "deadline" {
            assert!(error.durability_deadline.is_some(), "{error:?}");
        } else {
            assert_eq!(error.status, StatusCode::CONFLICT);
            assert!(
                error
                    .message
                    .contains("request changed before acknowledgement"),
                "{error:?}"
            );
        }
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_runs
                .registered
                .contains(id)
        );
        let loaded = load_state(fixture.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        let original_causal = test_run_causal_request(&loaded.test_run_registrations[id])
            .unwrap()
            .clone();
        assert_eq!(
            original_causal.request_message_id, message,
            "late write retains its original custody"
        );
        fs::write(directory.join("request.json"), original_request).unwrap();
        // The failed response creates no replacement run. A later explicit
        // retry uses the existing synchronous owner and the same original row.
        let (closed, receiver) = mpsc::channel();
        drop(receiver);
        fixture.state.persist_tx = closed;
        fixture
            .state
            .register_test_run(&runner, registration_request(id, &directory))
            .unwrap();
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(inner.test_run_registrations.len(), 1);
        assert_eq!(
            test_run_causal_request(&inner.test_run_registrations[id]),
            Some(&original_causal)
        );
    }
}

const TYPED_ACK_RUN: &str = "test-typed-registration-ack";

fn typed_ack_fixture() -> (RunFixture, String, PathBuf, TypedLauncherEvidence) {
    let fixture = RunFixture::new("typed-ack");
    fixture.state.select_test_scripted_engram_budget_clock();
    let (fixture, runner, selector) = causal_fixture_with_host(fixture, MailboxTestMode::Focused);
    let principal = fixture
        .state
        .native_mailbox_relay_descriptor(&runner)
        .unwrap()
        .principal;
    let (runtime, _commands) = test_codex_runtime_handle("typed-ack-runtime");
    let (stamp, token, generation) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let session = inner.session_mut(&runner).unwrap();
        session.runtime = SessionRuntime::Codex(runtime);
        let token = session.runtime.runtime_token().unwrap();
        let generation = session.active_turn_generation;
        let turn = TypedTestLaunchTurn::new(
            token.clone(),
            generation,
            TypedLauncherRequest {
                runner: principal,
                selector,
            },
        );
        let stamp = turn.stamp;
        inner
            .test_runs
            .typed_launch_turns
            .insert(runner.clone(), turn);
        (stamp, token, generation)
    };
    let root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&root);
    let directory = write_run(
        &fixture.runs_dir(),
        TYPED_ACK_RUN,
        json!({
            "root": cwd, "owner": runner, "full": false, "input": "commit", "detached": false,
            "typedLaunchStamp": stamp, "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}],
        }),
        Some(json!({"state": "running", "stages": [{"name": "focused", "state": "unrun"}]})),
    );
    let key = "typed-ack-tool";
    let command = "node scripts/test-launcher.mjs focused --input commit -- cargo test";
    fixture.state.note_engram_command_started(
        &runner,
        &EngramObservationProvenance::Runtime {
            token: token.clone(),
            turn_generation: generation,
        },
        key,
        Some(command),
        Some(&cwd),
    );
    fixture.state.observe_typed_codex_launcher_frame(
        &runner, &token, Some(generation), "item/started",
        &json!({"params": {"item": {"type": "commandExecution", "id": key, "cwd": cwd, "command": command}}}),
    );
    fixture.state.observe_typed_codex_launcher_frame(
        &runner, &token, Some(generation), "item/commandExecution/outputDelta",
        &json!({"params": {"itemId": key, "delta": format!("RUN {}\n", test_run_display_path(&directory))}}),
    );
    let ready = fixture
        .state
        .test_ready_typed_launcher(&runner, stamp, &test_run_display_path(&directory))
        .unwrap();
    (fixture, runner, directory, ready)
}

fn typed_ack_custody(ready: &TypedLauncherEvidence, live: bool) -> TestRunCausalAdmission {
    TestRunCausalAdmission::Api {
        selector: Some(ready.request.selector.clone()),
        message: None,
        typed_stamp: ready.binding.launch_stamp(),
        typed_launch: live.then(|| CausalLauncherEvidence::TypedWake(ready.clone())),
        codex_process: None,
    }
}

fn start_typed_ack(
    state: &AppState,
    runner: &str,
    directory: &FsPath,
    ready: &TypedLauncherEvidence,
) -> tokio::task::JoinHandle<Result<RegisterTestRunResponse, ApiError>> {
    let state = state.clone();
    let runner = runner.to_owned();
    let request = registration_request(TYPED_ACK_RUN, directory);
    // RUN custody is already present. Only the blocking registration and its
    // explicitly driven persistence fences participate in these schedules.
    let custody = typed_ack_custody(ready, true);
    tokio::task::spawn_blocking(move || {
        state.register_test_run_with_prepared_custody(&runner, request, custody)
    })
}

fn typed_ack_receive_fence(
    rx: &mpsc::Receiver<PersistRequest>,
    admitted: bool,
) -> Box<PersistFence> {
    loop {
        match rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
            PersistRequest::Delta => continue,
            PersistRequest::Fence(fence) => {
                assert!(
                    matches!(&fence.target, PersistFenceTarget::TypedTestRunRegistration(row)
                    if row.run_id == TYPED_ACK_RUN && row.typed_launch_admitted == admitted)
                );
                return fence;
            }
            _ => panic!("expected registration Delta and fence"),
        }
    }
}

pub(super) fn typed_ack_persist(
    state: &AppState,
    cache: &mut SqlitePersistConnectionCache,
    batch: &mut PersistFenceBatch,
) {
    let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
    persist_delta_with_fences(cache, state.persistence_path.as_path(), &delta, batch).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_refuses_a_request_changed_during_the_admission_fence() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (mut fixture, runner, directory, ready) = typed_ack_fixture();
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let post = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, true)));
    let path = directory.join("request.json");
    let mut changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    changed["stages"][0]["args"] = json!(["check"]);
    fs::write(path, changed.to_string()).unwrap();
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    drop(rx);

    let error = post
        .await
        .unwrap()
        .err()
        .expect("changed request must be refused");
    assert_eq!(error.status, StatusCode::CONFLICT, "{error:?}");
    assert!(
        error
            .message
            .contains("request changed before acknowledgement")
    );
    let inner = fixture.state.inner.lock().unwrap();
    assert!(!inner.test_runs.registered.contains(TYPED_ACK_RUN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_replays_when_the_other_attempt_admits_during_its_first_fence() {
    verify_overlapping_typed_ack(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_replays_the_durable_pair_when_its_queued_fence_loses_the_worker() {
    verify_overlapping_typed_ack(Some(PersistFenceError::WorkerStopped)).await;
}

async fn verify_overlapping_typed_ack(fence_failure: Option<PersistFenceError>) {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (mut fixture, runner, directory, ready) = typed_ack_fixture();
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let first = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    let first_fence = typed_ack_receive_fence(&rx, false);
    let retry = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    let retry_fence = typed_ack_receive_fence(&rx, false);

    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    batch.accept(PersistRequest::Fence(first_fence));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, true)));
    batch.accept(PersistRequest::Fence(retry_fence));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    if batch.pending.is_empty() {
        batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, true)));
        if let Some(error) = fence_failure {
            batch.fail(error);
        } else {
            typed_ack_persist(&fixture.state, &mut cache, &mut batch);
        }
    } else {
        // Fail fast if the retry regresses to requiring the old pending bit.
        batch.fail(PersistFenceError::Superseded);
    }
    drop(rx);

    let ack = first.await.unwrap().unwrap();
    let replay = retry.await.unwrap().unwrap();
    assert!(ack.registered);
    assert_eq!(json!(replay), json!(ack));
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(inner.test_run_registrations.len(), 1);
    assert!(inner.test_run_registrations[TYPED_ACK_RUN].typed_launch_admitted);
    assert!(inner.test_runs.registered.contains(TYPED_ACK_RUN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_reports_a_failed_admission_write_and_keeps_it_pending() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (fixture, runner, directory, ready) = typed_ack_fixture();
    let (tx, rx) = mpsc::channel();
    let mut handler = fixture.state.clone();
    handler.persist_tx = tx;
    // The initial fence writes to real SQLite. Only the dispatch fallback
    // after the worker disconnects sees a path with a regular-file parent.
    handler.persistence_path = Arc::new(directory.join("request.json").join("state.sqlite"));
    let post = start_typed_ack(&handler, &runner, &directory, &ready);
    let mut batch = PersistFenceBatch::default();
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));
    drop(rx);
    typed_ack_persist(
        &fixture.state,
        &mut SqlitePersistConnectionCache::new(),
        &mut batch,
    );

    let error = post
        .await
        .unwrap()
        .err()
        .expect("failed write must be refused");
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR, "{error:?}");
    assert!(
        error.message.contains("category=persist_write_failed"),
        "{error:?}"
    );
    assert!(
        error.message.contains("durabilityConfirmed=false"),
        "{error:?}"
    );
    let inner = fixture.state.inner.lock().unwrap();
    assert!(!inner.test_run_registrations[TYPED_ACK_RUN].typed_launch_admitted);
    assert!(!inner.test_runs.registered.contains(TYPED_ACK_RUN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_replays_an_admission_written_after_the_worker_disconnects() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (mut fixture, runner, directory, ready) = typed_ack_fixture();
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let first = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    let mut batch = PersistFenceBatch::default();
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));
    let retry = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));

    // Both POSTs took the background path for the first write. The next write
    // runs synchronously because the channel disappears before either can admit.
    drop(rx);
    typed_ack_persist(
        &fixture.state,
        &mut SqlitePersistConnectionCache::new(),
        &mut batch,
    );

    let ack = first.await.unwrap().unwrap();
    let replay = retry.await.unwrap().unwrap();
    assert!(ack.registered);
    assert_eq!(json!(replay), json!(ack));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_withholds_both_responses_if_the_admitted_pair_is_not_durable() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (mut fixture, runner, directory, ready) = typed_ack_fixture();
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let first = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    let mut batch = PersistFenceBatch::default();
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));
    let retry = start_typed_ack(&fixture.state, &runner, &directory, &ready);
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));
    typed_ack_persist(
        &fixture.state,
        &mut SqlitePersistConnectionCache::new(),
        &mut batch,
    );
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, true)));
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, true)));
    // Hold the receiver so failure reporting cannot dispatch a synchronous
    // write. The durable row still contains the pending pair from the first cut.
    batch.fail(PersistFenceError::WorkerStopped);

    for post in [first, retry] {
        let error = post
            .await
            .unwrap()
            .err()
            .expect("pending write must be refused");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR, "{error:?}");
        assert!(
            error.message.contains("category=worker_stopped"),
            "{error:?}"
        );
    }
    drop(rx);
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(!loaded.test_run_registrations[TYPED_ACK_RUN].typed_launch_admitted);
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .registered
            .contains(TYPED_ACK_RUN)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_registration_ack_keeps_the_admitted_pair_after_a_post_commit_error() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (mut fixture, runner, directory, ready) = typed_ack_fixture();
    let request = registration_request(TYPED_ACK_RUN, &directory);
    let custody = typed_ack_custody(&ready, true);
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let state = fixture.state.clone();
    let caller = runner.clone();
    let post = tokio::task::spawn_blocking(move || {
        // The fault is thread-local to the synchronous writer. The first
        // fence's write is driven from the test thread and does not consume it.
        METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(true));
        state.register_test_run_with_prepared_custody(&caller, request, custody)
    });
    let mut batch = PersistFenceBatch::default();
    batch.accept(PersistRequest::Fence(typed_ack_receive_fence(&rx, false)));
    drop(rx);
    typed_ack_persist(
        &fixture.state,
        &mut SqlitePersistConnectionCache::new(),
        &mut batch,
    );

    let error = post
        .await
        .unwrap()
        .err()
        .expect("the failed integrity check must withhold ACK");
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        error.message.contains("durabilityConfirmed=false"),
        "{error:?}"
    );
    assert!(
        error.message.contains("category=persist_commit_unverified"),
        "{error:?}"
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(!inner.test_runs.registered.contains(TYPED_ACK_RUN));
        assert!(inner.test_run_registrations[TYPED_ACK_RUN].typed_launch_admitted);
        inner.test_runs.typed_launch_turns.remove(&runner).unwrap();
    }
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let admitted = &loaded.test_run_registrations[TYPED_ACK_RUN];
    assert!(admitted.typed_launch_admitted);
    let replay = fixture
        .state
        .register_test_run_with_prepared_custody(
            &runner,
            registration_request(TYPED_ACK_RUN, &directory),
            typed_ack_custody(&ready, false),
        )
        .unwrap();
    assert!(replay.registered);
    assert_eq!(replay.causal_binding, admitted.causal_binding);
}

fn committed_run(fixture: &RunFixture, session: &str, id: &str) -> PathBuf {
    let directory = registered_run(fixture, session, id);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["input"] = json!("commit");
    fs::write(path, request.to_string()).unwrap();
    directory
}

fn select_message(directory: &FsPath, message: Value) {
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["requestMessageId"] = message;
    fs::write(path, request.to_string()).unwrap();
}

#[test]
fn selecting_a_different_original_message_changes_launch_identity() {
    let request = json!({
        "runId": "test-selected-identity", "root": "/repository", "full": false,
        "owner": "runner", "started": "2026-11-12T01:00:00Z",
        "stages": [{"name": "focused"}],
    });
    let original = test_run_registration_identity(&request).unwrap();
    let mut selected = request.clone();
    selected["requestMessageId"] = json!("mailbox-message-11111111-1111-4111-8111-111111111111");
    let first = test_run_registration_identity(&selected).unwrap();
    assert_ne!(
        first, original,
        "an ordinary launch and a selected request must not share an identity"
    );
    selected["requestMessageId"] = json!("mailbox-message-22222222-2222-4222-8222-222222222222");
    assert_ne!(
        test_run_registration_identity(&selected).unwrap(),
        first,
        "changing the causal message must invalidate the original acknowledgement"
    );
    selected.as_object_mut().unwrap().remove("requestMessageId");
    assert_eq!(test_run_registration_identity(&selected).unwrap(), original);
}

#[test]
fn host_and_launcher_selector_grammar_accept_the_same_wire_forms() {
    let canonical = "mailbox-message-11111111-1111-4111-8111-111111111111";
    for selector in [
        canonical.to_owned(),
        "mailbox-message-00000000-0000-0000-0000-000000000000".into(),
        "relay-message-QWJjMTIz_-".into(),
        format!("relay-message-{}", "a".repeat(1024)),
    ] {
        assert!(mailbox_test_message_selector_valid(&selector));
        let body = json!({"runId":"test-selector-grammar", "runDirectory":"/repository/run", "requestMessageId":selector});
        assert!(serde_json::from_value::<RegisterTestRunApiRequest>(body).is_ok());
    }
    for selector in [
        Value::Null,
        json!(""),
        json!(format!(" {canonical}")),
        json!(format!("{canonical}\n")),
        json!("mailbox-message-AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA"),
        json!("mailbox-message-short"),
        json!("relay-message-"),
        json!(format!("relay-message-{}", "a".repeat(1025))),
    ] {
        let body = json!({"runId":"test-selector-grammar", "runDirectory":"/repository/run", "requestMessageId":selector});
        assert!(serde_json::from_value::<RegisterTestRunApiRequest>(body).is_err());
    }
}

#[test]
fn an_unretained_selected_message_never_publishes_registration() {
    for full in [true, false] {
        let fixture = RunFixture::new("causal-missing-original");
        let session = owner(&fixture);
        let ordinary_id = "test-ordinary-control";
        let ordinary = committed_run(&fixture, &session, ordinary_id);
        fixture
            .state
            .register_test_run(&session, registration_request(ordinary_id, &ordinary))
            .unwrap();
        let selected_id = "test-selected-missing";
        let selected = committed_run(&fixture, &session, selected_id);
        let path = selected.join("request.json");
        let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        request["full"] = json!(full);
        request["requestMessageId"] = json!("mailbox-message-33333333-3333-4333-8333-333333333333");
        fs::write(path, request.to_string()).unwrap();
        let outcome = fixture
            .state
            .register_test_run(&session, registration_request(selected_id, &selected));
        assert!(
            outcome.is_err(),
            "a caller-writable selector without an original mailbox record acquired durable custody"
        );
        let inner = fixture.state.inner.lock().unwrap();
        assert!(inner.test_run_registrations.contains_key(ordinary_id));
        assert!(!inner.test_run_registrations.contains_key(selected_id));
        drop(inner);
        let loaded = load_state(fixture.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        assert!(!loaded.test_run_registrations.contains_key(selected_id));
    }
}

#[test]
fn a_registered_ordinary_run_cannot_adopt_a_later_request_selector() {
    let fixture = RunFixture::new("causal-no-retro-adoption");
    let session = owner(&fixture);
    let id = "test-ordinary-no-retro-adoption";
    let directory = committed_run(&fixture, &session, id);
    fixture
        .state
        .register_test_run(&session, registration_request(id, &directory))
        .unwrap();
    let original = fixture.state.inner.lock().unwrap().test_run_registrations[id].clone();
    select_message(
        &directory,
        json!("mailbox-message-44444444-4444-4444-8444-444444444444"),
    );
    let replay = fixture
        .state
        .register_test_run(&session, registration_request(id, &directory));
    assert!(
        replay.is_err(),
        "an earlier ordinary registration was retroactively adopted by a selected request"
    );
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_registrations[id],
        original
    );
}

pub(super) fn selected_ack_receive_fence(
    rx: &mpsc::Receiver<PersistRequest>,
    run_id: &str,
    admitted: bool,
) -> Box<PersistFence> {
    loop {
        match rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap() {
            PersistRequest::Delta => continue,
            PersistRequest::Fence(fence) => {
                assert!(
                    matches!(&fence.target, PersistFenceTarget::TypedTestRunRegistration(row)
                        if row.run_id == run_id && row.typed_launch_admitted == admitted)
                );
                return fence;
            }
            _ => panic!("expected selected registration Delta and fence"),
        }
    }
}

pub(super) fn setup_selected_live_codex_fixture(
    label: &str,
    mode: MailboxTestMode,
    detached: bool,
) -> (
    RunFixture,
    String,
    String,
    String,
    String,
    PathBuf,
    String,
    String,
    SharedCodexRuntime,
    mpsc::Receiver<PersistRequest>,
    mpsc::Receiver<CodexRuntimeCommand>,
) {
    let mut fixture = RunFixture::new(label);
    fixture.state.mailbox_store = Arc::new(
        MailboxStore::open(&resolve_coordination_persistence_path(
            fixture.state.persistence_path.as_path(),
        ))
        .unwrap(),
    );
    let runner = running_owner(&fixture, &format!("{label}-runner"));
    let sender = owner(&fixture);
    native_origin::bind_native_host(&fixture);
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    let (codex_handle, _provider_input) = test_codex_runtime_handle(label);
    let (runtime_id, turn_generation, shared_runtime, _shared_input) = {
        let mut inner = fixture.state.inner.lock().unwrap();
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
    let input = crate::tests::mailboxes::test_request::typed_request(mode);
    let custody = fixture
        .state
        .prepare_mailbox_test_request(&sender, label, Some(&input))
        .unwrap()
        .unwrap();
    let selector = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: format!("run {label}"),
                idempotency_key: label.to_owned(),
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
    let thread = format!("{label}-thread");
    let turn = format!("{label}-turn");
    let call = format!("{label}-call");
    let command = match (mode, detached) {
        (MailboxTestMode::Full, false) => format!(
            "node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
        ),
        (MailboxTestMode::Full, true) => format!(
            "node scripts/test-launcher.mjs full --detach --notify {sender} --input commit --request-message-id {selector}"
        ),
        (MailboxTestMode::Focused, false) => format!(
            "node scripts/test-launcher.mjs focused --input commit --request-message-id {selector} -- cargo test"
        ),
        (MailboxTestMode::Focused, true) => format!(
            "node scripts/test-launcher.mjs focused --detach --notify {sender} --input commit --request-message-id {selector} -- cargo test"
        ),
    };
    shared_runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.clone(), runner.clone());
    shared_runtime.sessions.lock().unwrap().insert(
        runner.clone(),
        SharedCodexSessionState {
            thread_id: Some(thread.clone()),
            turn_id: Some(turn.clone()),
            turn_started: true,
            active_turn_generation: Some(turn_generation),
            ..Default::default()
        },
    );
    let pending = Arc::new(Mutex::new(HashMap::new()));
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": turn,
                "item": {"type": "commandExecution", "id": call, "cwd": cwd, "command": command}
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    let run_id = format!("test-{}", Uuid::new_v4());
    let is_full = matches!(mode, MailboxTestMode::Full);
    let stages = if is_full {
        super::selected_provider::standard_full_stages_json()
    } else {
        json!([{"name": "focused", "command": "cargo", "args": ["test"]}])
    };
    let unrun_stages: Vec<Value> = stages
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
        .collect();
    let mut request = json!({
        "root": cwd,
        "owner": runner,
        "full": is_full,
        "input": "commit",
        "detached": detached,
        "requestMessageId": selector,
        "started": test_run_timestamp(),
        "creatorPid": std::process::id(),
        "stages": stages,
    });
    if detached {
        request["notifyTo"] = json!(sender);
    }
    let directory = write_run(
        &fixture.runs_dir(),
        &run_id,
        request,
        Some(json!({"state": "running", "stages": unrun_stages})),
    );
    // Drain the initial observation persist request so the test sees only the
    // registration fences.
    while rx.try_recv().is_ok() {}
    (
        fixture,
        runner,
        run_id,
        selector,
        runtime_id,
        directory,
        thread,
        call,
        shared_runtime,
        rx,
        _shared_input,
    )
}

fn post_selected_run_req(runner: &str, thread: &str, call: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", thread)
        .header("x-termal-codex-call", call)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_launch_replay_stays_pending_while_admission_write_is_in_flight_and_refuses_mismatched_headers()
 {
    use MailboxTestMode::{Focused, Full};
    let _scope = TestTempRootDirectoryScope::repository_local();
    for (label, mode, detached) in [
        ("selected-inflight-replay", Focused, false),
        ("selected-detached-live-control", Focused, true),
        ("selected-detached-full-live", Full, true),
    ] {
        let (fixture, runner, run_id, selector, _rt_id, directory, thread, call, _rt, rx, _in) =
            setup_selected_live_codex_fixture(label, mode, detached);
        let router = app_router(fixture.state.clone());
        let body = json!({
            "runId": run_id,
            "runDirectory": test_run_display_path(&directory),
            "requestMessageId": selector,
        })
        .to_string();
        let make_req = |t: &str, c: &str| post_selected_run_req(&runner, t, c, &body);

        let router_first = router.clone();
        let req_first = make_req(&thread, &call);
        let first =
            tokio::spawn(async move { request_json::<Value>(&router_first, req_first).await });

        let mut batch = PersistFenceBatch::default();
        let mut cache = SqlitePersistConnectionCache::new();
        batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
            &rx, &run_id, false,
        )));
        typed_ack_persist(&fixture.state, &mut cache, &mut batch);
        batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
            &rx, &run_id, true,
        )));
        assert!(
            fixture.state.inner.lock().unwrap().test_run_registrations[&run_id]
                .typed_launch_admitted
        );

        let (status, pending_reply) =
            request_json::<Value>(&router, make_req(&thread, &call)).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{label}: {pending_reply}"
        );
        assert_eq!(pending_reply["code"], "durability_pending");
        assert_eq!(pending_reply["operation"], "test_run_registration");

        let (status, mismatch) =
            request_json::<Value>(&router, make_req(&thread, "other-call")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{label}: {mismatch}");

        typed_ack_persist(&fixture.state, &mut cache, &mut batch);
        drop(rx);
        let (status, ack) = first.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{label}: {ack}");
        assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
        let (status, replay) = request_json::<Value>(&router, make_req(&thread, &call)).await;
        assert_eq!(status, StatusCode::CREATED, "{label}: {replay}");
        assert_eq!(replay, ack);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_detached_focused_launch_refuses_admission_when_terminal_item_completed_races_registration()
 {
    use MailboxTestMode::{Focused, Full};
    let _scope = TestTempRootDirectoryScope::repository_local();
    for (case_label, mode, retired_cap, prefill_selected, pause_before_observe) in [
        ("selected-detached-race", Focused, None, false, true),
        ("selected-detached-full-race", Full, None, false, true),
        (
            "selected-detached-cap-ord",
            Focused,
            Some(1usize),
            false,
            false,
        ),
        (
            "selected-detached-cap-sel",
            Focused,
            Some(1usize),
            true,
            false,
        ),
    ] {
        let (
            fixture,
            runner,
            run_id,
            selector,
            runtime_id,
            dir,
            thread,
            call,
            shared_runtime,
            rx,
            _in,
        ) = setup_selected_live_codex_fixture(case_label, mode, true);
        let body = json!({
            "runId": run_id,
            "runDirectory": test_run_display_path(&dir),
            "requestMessageId": selector,
        })
        .to_string();
        let make_req = || post_selected_run_req(&runner, &thread, &call, &body);
        let router = app_router(fixture.state.clone());
        let req = make_req();
        let first = tokio::spawn({
            let router = router.clone();
            async move { request_json::<Value>(&router, req).await }
        });

        let mut batch = PersistFenceBatch::default();
        let mut cache = SqlitePersistConnectionCache::new();
        batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
            &rx, &run_id, false,
        )));

        // Deliver a supported turnless terminal item/completed while Phase 1 is
        // paused. For detached focused (`launch_only = true`), observation.summary.ended_at
        // remains None, so only the active-call liveness fence catches the dead
        // launcher even when the provider omits turnId. First verify that a
        // mismatched-command completion reusing the call id cannot retire it.
        let canonical_root = fs::canonicalize(&fixture.root).unwrap();
        let cwd = test_run_display_path(&canonical_root);
        let (command, turn_id) = {
            let mut sessions = shared_runtime.sessions.lock().unwrap();
            let sh = sessions.get_mut(&runner).unwrap();
            if let Some(limit) = retired_cap {
                sh.launch_calls.set_retired_limit_for_test(limit);
            }
            (
                sh.launch_calls.active_command(&call).unwrap().to_owned(),
                sh.turn_id.clone().unwrap(),
            )
        };
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let send = |msg: &Value| {
            handle_shared_codex_app_server_message(
                msg,
                &fixture.state,
                &runtime_id,
                &pending,
                &shared_runtime.sessions,
                &shared_runtime.thread_sessions,
                &shared_runtime.input_tx,
            )
            .unwrap();
        };
        if retired_cap.is_some() {
            let filler_call = format!("{case_label}-filler");
            let filler_cmd = if prefill_selected {
                format!(
                    "node scripts/test-launcher.mjs full --input commit --request-message-id {selector}"
                )
            } else {
                "echo retired-cap-filler".to_owned()
            };
            send(&super::selected_provider::codex_cmd_started(
                &thread,
                Some(&turn_id),
                &filler_call,
                &cwd,
                &filler_cmd,
            ));
            send(&super::selected_provider::codex_cmd_completed(
                &thread,
                Some(&turn_id),
                &filler_call,
                &cwd,
                &filler_cmd,
                0,
                "done\n",
            ));
        }
        send(&json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution", "id": call, "cwd": cwd,
                    "command": "echo unrelated-reused-id", "status": "completed",
                    "exitCode": 0, "aggregatedOutput": "",
                }
            }
        }));
        assert!(
            shared_runtime.sessions.lock().unwrap()[&runner]
                .launch_calls
                .has_active_call(&call),
            "mismatched-command completion must not retire the active selected launch"
        );
        let term_msg = json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution", "id": call, "cwd": cwd,
                    "command": command, "status": "completed",
                    "exitCode": 0, "aggregatedOutput": "",
                }
            }
        });
        let (status, error) = if pause_before_observe {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (st, rt_id, pend, sess, th_sess, tx_in, expect_call) = (
                fixture.state.clone(),
                runtime_id.clone(),
                pending.clone(),
                shared_runtime.sessions.clone(),
                shared_runtime.thread_sessions.clone(),
                shared_runtime.input_tx.clone(),
                call.clone(),
            );
            let worker = std::thread::spawn(move || {
                crate::codex::set_before_launch_only_observe_hook(Some(Box::new(move |k| {
                    if k == expect_call {
                        let _ = entered_tx.send(());
                        release_rx
                            .recv_timeout(crate::tests::phase_sync::DEADLOCK_GUARD)
                            .expect("release hook");
                    }
                })));
                let res = handle_shared_codex_app_server_message(
                    &term_msg, &st, &rt_id, &pend, &sess, &th_sess, &tx_in,
                );
                crate::codex::set_before_launch_only_observe_hook(None);
                res.unwrap();
            });
            entered_rx
                .recv_timeout(crate::tests::phase_sync::DEADLOCK_GUARD)
                .expect("entered observe hook");
            typed_ack_persist(&fixture.state, &mut cache, &mut batch);
            drop(rx);
            let reply = first.await.unwrap();
            let _ = release_tx.send(());
            worker.join().unwrap();
            reply
        } else {
            send(&term_msg);
            typed_ack_persist(&fixture.state, &mut cache, &mut batch);
            drop(rx);
            first.await.unwrap()
        };
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "{case_label}: dead detached launcher must be refused before admission: {error}"
        );
        {
            let inner = fixture.state.inner.lock().unwrap();
            let execution_id = inner.test_run_registrations[&run_id]
                .causal_binding
                .as_ref()
                .unwrap()
                .execution_id();
            assert!(
                inner.test_run_observations[execution_id]
                    .summary
                    .ended_at
                    .is_none(),
                "detached focused launch_only observation intentionally leaves ended_at unset"
            );
            assert!(!inner.test_run_registrations[&run_id].typed_launch_admitted);
            assert!(!inner.test_runs.registered.contains(&run_id));
        }

        // Replaying a duplicate same-generation item/started (tagged or turnless) after
        // retirement must not revive the dead call or let an unchanged POST retry admit it.
        for dup_turn in [Some(turn_id.as_str()), None] {
            send(&super::selected_provider::codex_cmd_started(
                &thread, dup_turn, &call, &cwd, &command,
            ));
        }
        assert!(
            !shared_runtime.sessions.lock().unwrap()[&runner]
                .launch_calls
                .has_active_call(&call),
            "duplicate same-generation item/started must not reopen retired selected launch"
        );
        let (retry_status, retry_error) = request_json::<Value>(&router, make_req()).await;
        assert_eq!(
            retry_status,
            StatusCode::CONFLICT,
            "unchanged POST retry after terminal + duplicate start must return 409: {retry_error}"
        );
        assert!(
            retry_error["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("no longer active")),
            "unexpected 409 error body: {retry_error}"
        );
        {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(!inner.test_run_registrations[&run_id].typed_launch_admitted);
            assert!(!inner.test_runs.registered.contains(&run_id));
        }

        if retired_cap.is_none() {
            // Also verify legacy codex/event/item_completed routed via conversationId
            // (without /params/threadId or turnId) retires a live active call on a
            // terminal exit while ignoring nonterminal inProgress frames.
            let legacy_call = "selected-detached-race-legacy-call";
            send(&super::selected_provider::codex_cmd_started(
                &thread,
                Some(&turn_id),
                legacy_call,
                &cwd,
                &command,
            ));
            let legacy_msg = |status: &str, exit: Option<i64>| {
                let mut item = json!({
                    "type": "CommandExecution", "id": legacy_call, "cwd": cwd,
                    "command": command, "status": status,
                });
                if let Some(code) = exit {
                    item["exitCode"] = json!(code);
                    item["aggregatedOutput"] = json!("");
                }
                json!({ "method": "codex/event/item_completed", "params": { "conversationId": thread, "msg": { "item": item } } })
            };
            send(&legacy_msg("inProgress", None));
            assert!(
                shared_runtime.sessions.lock().unwrap()[&runner]
                    .launch_calls
                    .has_active_call(legacy_call),
                "nonterminal legacy item_completed must preserve the active call"
            );
            send(&legacy_msg("completed", Some(0)));
            assert!(
                !shared_runtime.sessions.lock().unwrap()[&runner]
                    .launch_calls
                    .has_active_call(legacy_call),
                "terminal legacy item_completed routed by conversationId must retire the active call"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_headerless_post_cannot_adopt_unadmitted_selected_launch_registration() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        run_id,
        selector,
        _runtime_id,
        directory,
        thread,
        call,
        _shared_runtime,
        rx,
        _shared_input,
    ) = setup_selected_live_codex_fixture(
        "selected-headerless-race",
        MailboxTestMode::Focused,
        false,
    );
    let run_dir_display = test_run_display_path(&directory);
    // Prepare the headerless request's custody BEFORE the genuine selected POST
    // inserts its row, simulating a concurrent headerless POST that raced past
    // causal resolution and the retained-binding lookup.
    let headerless_custody = fixture
        .state
        .prepare_test_run_causal_admission(
            &runner,
            &run_id,
            Some(selector.clone()),
            None,
            &run_dir_display,
            None,
        )
        .await
        .unwrap();
    assert!(headerless_custody.codex_process().is_none());

    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let racer_state = fixture.state.clone();
    let racer_runner = runner.clone();
    let racer_run_id = run_id.clone();
    let racer_dir = run_dir_display.clone();
    let racer = std::thread::spawn(move || {
        // Lock #1: session/project check; Lock #2: retained_causal_binding
        // lookup; pause before Lock #3 (prior lookup) so the genuine selected
        // POST inserts its unadmitted row while this headerless call is in flight.
        TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|slot| {
                            *slot.borrow_mut() = Some(Box::new(move || {
                                paused_tx.send(()).unwrap();
                                resume_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap();
                            }));
                        });
                    }));
                });
            }));
        });
        racer_state.register_test_run_with_prepared_custody(
            &racer_runner,
            RegisterTestRunRequest {
                run_id: racer_run_id,
                run_directory: racer_dir,
            },
            headerless_custody,
        )
    });
    paused_rx.recv_timeout(phase_sync::DEADLOCK_GUARD).unwrap();

    // Start the genuine selected POST and pause it at the Phase 1 fence while
    // typed_launch_admitted is still false.
    let router = app_router(fixture.state.clone());
    let body = json!({
        "runId": run_id,
        "runDirectory": run_dir_display,
        "requestMessageId": selector,
    })
    .to_string();
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", &call)
        .body(Body::from(body))
        .unwrap();
    let genuine = tokio::spawn(async move { request_json::<Value>(&router, req).await });

    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx, &run_id, false,
    )));
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            matches!(
                inner.test_run_registrations[&run_id].causal_binding,
                Some(TestRunCausalBinding::SelectedLaunch { .. })
            ),
            "genuine selected POST must have inserted its unadmitted SelectedLaunch row"
        );
        assert!(!inner.test_run_registrations[&run_id].typed_launch_admitted);
    }

    // Resume the concurrent headerless POST into capture_registration: it must
    // refuse with 409 and never publish an ACK or mark the run registered.
    resume_tx.send(()).unwrap();
    let racer_err = racer
        .join()
        .unwrap()
        .err()
        .expect("concurrent headerless POST must not adopt an unadmitted SelectedLaunch row");
    assert_eq!(racer_err.status, StatusCode::CONFLICT);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(!inner.test_run_registrations[&run_id].typed_launch_admitted);
        assert!(
            !inner.test_runs.registered.contains(&run_id),
            "refused concurrent headerless POST must not publish registration"
        );
    }

    // Flush Phase 1 and Phase 2 for the genuine selected POST and verify it
    // completes cleanly with its selectedLaunch binding.
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx, &run_id, true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    drop(rx);

    let (status, ack) = genuine.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "genuine selected POST failed: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_selected_launch_admits_after_unrelated_turnless_completion_reuses_item_id() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        run_id,
        selector,
        runtime_id,
        directory,
        thread,
        call,
        shared_runtime,
        rx,
        _shared_input,
    ) = setup_selected_live_codex_fixture(
        "selected-foreground-reused-id",
        MailboxTestMode::Focused,
        false,
    );
    let router = app_router(fixture.state.clone());
    let body = json!({
        "runId": run_id,
        "runDirectory": test_run_display_path(&directory),
        "requestMessageId": selector,
    })
    .to_string();
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", &call)
        .body(Body::from(body))
        .unwrap();
    let first = tokio::spawn(async move { request_json::<Value>(&router, req).await });

    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx, &run_id, false,
    )));

    // Deliver a turnless completion for an unrelated command reusing the exact
    // same item ID on the same thread while Phase 1 is paused, plus an explicit
    // earlier-turn completion reusing the same item ID and command. Neither may
    // settle the active foreground selected observation or retire the live call.
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let command = shared_runtime
        .sessions
        .lock()
        .unwrap()
        .get(&runner)
        .unwrap()
        .launch_calls
        .active_command(&call)
        .unwrap()
        .to_owned();
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let send = |msg: &Value| {
        super::selected_provider::send_codex_message(
            &fixture,
            &runtime_id,
            &pending,
            &shared_runtime,
            msg,
        )
    };
    send(&super::selected_provider::codex_cmd_completed(
        &thread,
        None,
        &call,
        &cwd,
        "echo unrelated-reused-id",
        0,
        "",
    ));
    // Also deliver a turnless completion reusing the same item ID AND exact
    // identical command text, but reporting a different checkout cwd. Because
    // both frames supply cwd and they differ, it must neither settle the active
    // observation nor retire the live call.
    let other_cwd = test_run_display_path(&canonical_root.join("other-checkout"));
    send(&super::selected_provider::codex_cmd_completed(
        &thread, None, &call, &other_cwd, &command, 0, "",
    ));
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(&call),
        "turnless completion with identical command text from a different cwd must not retire the active call"
    );

    // Seed a real earlier-turn carried Codex check (and running_codex_tests
    // marker) using the same item ID and exact command text, plus current-turn
    // running writer tracking for the live successor call, so that the explicit
    // earlier-turn completion below exercises the real carried-check handoff
    // (`take_shared_codex_late_command_end_excluding` returning true) while
    // keeping the live successor tracked as a running writer.
    let root_key = engram_path_key(&canonical_root);
    super::selected_provider::push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "earlier",
        &call,
        &command,
        None,
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        let runtime_token = inner.sessions[index].runtime.runtime_token().unwrap();
        let earlier_exec_id = test_run_command_execution_id(
            &inner.sessions[index],
            &EngramObservationProvenance::Runtime {
                token: runtime_token.clone(),
                turn_generation: inner.sessions[index]
                    .active_turn_generation
                    .saturating_sub(1),
            },
            &call,
        );
        inner.sessions[index]
            .engram
            .carried_checks
            .last_mut()
            .unwrap()
            .execution_id = Some(earlier_exec_id.clone());
        inner.sessions[index]
            .engram
            .running_codex_tests
            .push(EngramRunningCodexTest {
                key: call.clone(),
                runtime: runtime_token,
                root_key: root_key.clone(),
                execution_id: Some(earlier_exec_id),
            });
        inner.sessions[index]
            .engram
            .running_command_keys
            .insert(call.clone(), Some(command.clone()));
        inner.sessions[index]
            .engram
            .running_command_worktrees
            .push((call.clone(), vec![Some(root_key.clone())]));
    }

    send(&super::selected_provider::codex_cmd_completed(
        &thread,
        Some("earlier-turn-id"),
        &call,
        &cwd,
        &command,
        0,
        "",
    ));
    {
        let inner = fixture.state.inner.lock().unwrap();
        let engram = &inner.sessions[inner.find_session_index(&runner).unwrap()].engram;
        assert!(engram.carried_checks[0].check.end.is_some());
        assert!(engram.running_codex_tests.is_empty());
        assert!(engram.running_command_keys.contains_key(&call));
        assert!(
            engram
                .running_command_worktrees
                .iter()
                .any(|(running, worktrees)| {
                    running == &call && worktrees.iter().any(|w| w.as_deref() == Some(&root_key))
                }),
            "earlier-turn carried handoff must preserve the successor's running_command_worktrees writer tracking"
        );
    }
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(&call),
        "unrelated and earlier-turn carried completions must keep the active foreground call alive"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let execution_id = inner.test_run_registrations[&run_id]
            .causal_binding
            .as_ref()
            .unwrap()
            .execution_id();
        assert!(
            inner.test_run_observations[execution_id]
                .summary
                .ended_at
                .is_none(),
            "unrelated/earlier-turn completions must not close the active foreground observation"
        );
    }

    // Flush Phase 1 and Phase 2 fences: the genuine foreground selected launch
    // must still be admitted with 201 Created.
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx, &run_id, true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    drop(rx);

    let (status, ack) = first.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "foreground selected launch must still admit after unrelated reused-id completion: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    let inner = fixture.state.inner.lock().unwrap();
    assert!(inner.test_run_registrations[&run_id].typed_launch_admitted);
    assert!(inner.test_runs.registered.contains(&run_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turnless_focused_item_started_and_retagged_detached_mirror_preserve_selected_admission() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    // Part 1: a supported focused item/started omitting turnId must still be
    // tracked in launch_calls.active so the following selected POST admits (201).
    let (
        fixture,
        runner,
        _initial_run_id,
        selector,
        runtime_id,
        _initial_dir,
        thread,
        _initial_call,
        shared_runtime,
        rx,
        _shared_input,
    ) = setup_selected_live_codex_fixture(
        "selected-turnless-and-retagged",
        MailboxTestMode::Focused,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let sender = owner(&fixture);
    let turnless_call = "selected-turnless-focused-call";
    let turnless_cmd = format!(
        "node scripts/test-launcher.mjs focused --detach --notify {sender} --input commit --request-message-id {selector} -- cargo test"
    );
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution",
                    "id": turnless_call,
                    "cwd": cwd,
                    "command": turnless_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    while rx.try_recv().is_ok() {}
    let turnless_run_id = format!("test-{}", Uuid::new_v4());
    let turnless_dir = write_run(
        &fixture.runs_dir(),
        &turnless_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": false,
            "input": "commit",
            "detached": true,
            "notifyTo": sender,
            "requestMessageId": selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}],
        }),
        Some(json!({"state": "running", "stages": [{"name": "focused", "state": "unrun"}]})),
    );
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", turnless_call)
        .body(Body::from(
            json!({
                "runId": turnless_run_id,
                "runDirectory": test_run_display_path(&turnless_dir),
                "requestMessageId": selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_turnless = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turnless_run_id,
        false,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turnless_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (status, ack) = post_turnless.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "turnless focused item/started must admit selected POST: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");

    // Part 2: delayed detached completion retagged with the successor turn
    // (same item ID, command, cwd, but lacking the successor's streamed RUN
    // locator so events.rs rejects it) must NOT retire the successor's active
    // call or block its selected POST.
    let sender = owner(&fixture);
    let second_selector = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "run detached selected successor".into(),
                idempotency_key: "selected-retagged-detached".to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(
                fixture
                    .state
                    .prepare_mailbox_test_request(
                        &sender,
                        "selected-retagged-detached",
                        Some(&crate::tests::mailboxes::test_request::typed_request(
                            MailboxTestMode::Focused,
                        )),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id;
    let retagged_call = "selected-retagged-detached-call";
    let detached_cmd = format!(
        "node scripts/test-launcher.mjs focused --detach --notify {sender} --input commit --request-message-id {second_selector} -- cargo test"
    );
    // Start launch #1 on the original turn.
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": "selected-turnless-and-retagged-turn",
                "item": {
                    "type": "commandExecution",
                    "id": retagged_call,
                    "cwd": cwd,
                    "command": detached_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    // Advance to the successor turn generation and start launch #2 reusing the
    // exact same item ID, command, and cwd.
    let next_generation = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation += 1;
        inner.sessions[index].active_turn_generation
    };
    {
        let mut sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&runner).unwrap();
        shared.turn_id = Some("successor-turn".to_owned());
        shared.turn_started = true;
        shared.active_turn_generation = Some(next_generation);
        shared.launch_calls = Default::default();
    }
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": "successor-turn",
                "item": {
                    "type": "commandExecution",
                    "id": retagged_call,
                    "cwd": cwd,
                    "command": detached_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    let second_run_id = format!("test-{}", Uuid::new_v4());
    let second_dir = write_run(
        &fixture.runs_dir(),
        &second_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": false,
            "input": "commit",
            "detached": true,
            "notifyTo": sender,
            "requestMessageId": second_selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}],
        }),
        Some(json!({"state": "running", "stages": [{"name": "focused", "state": "unrun"}]})),
    );
    // Stream launch #2's RUN locator so its launcher_output capture knows its
    // exact run directory, then deliver a delayed launch #1 terminal retagged
    // with "successor-turn" whose aggregatedOutput lacks launch #2's locator.
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/commandExecution/outputDelta",
            "params": {
                "threadId": thread,
                "turnId": "successor-turn",
                "itemId": retagged_call,
                "delta": format!("RUN {}\n", test_run_display_path(&second_dir)),
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "successor-turn",
                "item": {
                    "type": "commandExecution",
                    "id": retagged_call,
                    "cwd": cwd,
                    "command": detached_cmd,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "STARTED /other/older/run\n",
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    assert!(
        shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(retagged_call),
        "rejected retagged detached completion must not retire the successor's active call"
    );
    while rx.try_recv().is_ok() {}
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", retagged_call)
        .body(Body::from(
            json!({
                "runId": second_run_id,
                "runDirectory": test_run_display_path(&second_dir),
                "requestMessageId": second_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_second = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &second_run_id,
        false,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &second_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    drop(rx);
    let (status, ack) = post_second.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "successor selected launch must still admit after rejected retagged detached mirror: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reused_foreground_terminal_and_turnless_full_or_focused_preserve_selected_admission() {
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
    ) = setup_selected_live_codex_fixture(
        "selected-r8-turnless-and-reused",
        MailboxTestMode::Full,
        false,
    );
    let canonical_root = fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let sender = owner(&fixture);
    let mut batch = PersistFenceBatch::default();
    let mut cache = SqlitePersistConnectionCache::new();
    let full_stages = super::selected_provider::standard_full_stages_json();
    let full_unrun_stages: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| json!({"name": stage["name"], "state": "unrun"}))
        .collect();

    // Part 1: same-thread turnless item/started after turn confirmation must
    // register active selected calls for both FULL and foreground focused forms.
    let turnless_full_call = "selected-turnless-full-call";
    let turnless_full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_selector}"
    );
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution",
                    "id": turnless_full_call,
                    "cwd": cwd,
                    "command": turnless_full_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    while rx.try_recv().is_ok() {}
    let turnless_full_run_id = format!("test-{}", Uuid::new_v4());
    let turnless_full_dir = write_run(
        &fixture.runs_dir(),
        &turnless_full_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": true,
            "input": "commit",
            "detached": false,
            "requestMessageId": full_selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": full_stages.clone(),
        }),
        Some(json!({"state": "running", "stages": full_unrun_stages.clone()})),
    );
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", turnless_full_call)
        .body(Body::from(
            json!({
                "runId": turnless_full_run_id,
                "runDirectory": test_run_display_path(&turnless_full_dir),
                "requestMessageId": full_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_turnless_full = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turnless_full_run_id,
        false,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turnless_full_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (status, ack) = post_turnless_full.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "turnless FULL item/started must admit selected POST: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");

    let fg_focused_selector = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "run foreground focused selected".into(),
                idempotency_key: "selected-r8-fg-focused".to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(
                fixture
                    .state
                    .prepare_mailbox_test_request(
                        &sender,
                        "selected-r8-fg-focused",
                        Some(&crate::tests::mailboxes::test_request::typed_request(
                            MailboxTestMode::Focused,
                        )),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id;
    let turnless_fg_call = "selected-turnless-fg-focused-call";
    let turnless_fg_cmd = format!(
        "node scripts/test-launcher.mjs focused --input commit --request-message-id {fg_focused_selector} -- cargo test"
    );
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution",
                    "id": turnless_fg_call,
                    "cwd": cwd,
                    "command": turnless_fg_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    while rx.try_recv().is_ok() {}
    let turnless_fg_run_id = format!("test-{}", Uuid::new_v4());
    let turnless_fg_dir = write_run(
        &fixture.runs_dir(),
        &turnless_fg_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": false,
            "input": "commit",
            "detached": false,
            "requestMessageId": fg_focused_selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}],
        }),
        Some(json!({"state": "running", "stages": [{"name": "focused", "state": "unrun"}]})),
    );
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", turnless_fg_call)
        .body(Body::from(
            json!({
                "runId": turnless_fg_run_id,
                "runDirectory": test_run_display_path(&turnless_fg_dir),
                "requestMessageId": fg_focused_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_turnless_fg = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turnless_fg_run_id,
        false,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turnless_fg_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (status, ack) = post_turnless_fg.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "turnless foreground focused item/started must admit selected POST: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");

    // Part 2: earlier foreground attempt fails before registration (remains open
    // and carried), then a successor turn retries the exact same selected FULL
    // command reusing the same item ID and cwd. Ambiguous turnless, retagged,
    // and legacy completions arriving while Phase 1 is paused must not retire
    // the successor's active call or settle its observation; once admitted, the
    // successor's own RUN-corroborated completion settles only the successor.
    let retry_selector = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "retry foreground full selected".into(),
                idempotency_key: "selected-r8-reused-fg".to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(
                fixture
                    .state
                    .prepare_mailbox_test_request(
                        &sender,
                        "selected-r8-reused-fg",
                        Some(&crate::tests::mailboxes::test_request::typed_request(
                            MailboxTestMode::Full,
                        )),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id;
    let reused_call = "selected-reused-fg-call";
    let reused_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {retry_selector}"
    );
    let turn1_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].active_turn_generation
    };
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": "selected-r8-turnless-and-reused-turn",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": reused_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    let turn1_exec_id = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| {
                row.turn_generation == turn1_gen
                    && row.tool_identity == sha256_hex(reused_call.as_bytes())
            })
            .expect("turn 1 observation recorded")
            .execution_id
            .clone()
    };
    // Carry Turn 1's unfinished command across into Turn 2 (generation + 1).
    let turn2_gen = turn1_gen + 1;
    let root_key = engram_path_key(&canonical_root);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        let runtime_token = inner.sessions[index].runtime.runtime_token().unwrap();
        let parsed_command = recognized_selected_launcher_command(&reused_cmd)
            .expect("selected FULL command recognized");
        let turn1_exec_id = test_run_command_execution_id(
            &inner.sessions[index],
            &EngramObservationProvenance::Runtime {
                token: runtime_token.clone(),
                turn_generation: inner.sessions[index].active_turn_generation,
            },
            reused_call,
        );
        let mut carried = engram_new_carried_check(
            &EngramControlWorkBinding {
                root_execution_id: "exec-r8-turn1".to_owned(),
                work_id: "work-r8-turn1".to_owned(),
                run_id: "run-r8-turn1".to_owned(),
                work_revision: 1,
                claim_id: "claim-r8-turn1".to_owned(),
                claim_fence: 1,
            },
            1,
            EngramTurnCheck {
                host_turn_ref: "r8-turn1-host-ref".to_owned(),
                key: reused_call.to_owned(),
                sequence: 0,
                command: parsed_command,
                declared: None,
                target: EngramCheckTarget {
                    root: canonical_root.clone(),
                    directory: canonical_root.clone(),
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
        carried.execution_id = Some(turn1_exec_id.clone());
        engram_push_carried_check(&mut inner.sessions[index], carried);
        inner.sessions[index]
            .engram
            .running_codex_tests
            .push(EngramRunningCodexTest {
                key: reused_call.to_owned(),
                runtime: runtime_token,
                root_key: root_key.clone(),
                execution_id: Some(turn1_exec_id),
            });
        inner.sessions[index].engram.running_command_keys.clear();
        inner.sessions[index].engram.active_turn_checks.clear();
        inner.sessions[index].active_turn_generation = turn2_gen;
    }
    {
        let mut sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&runner).unwrap();
        shared.turn_id = Some("r8-retry-turn".to_owned());
        shared.turn_started = true;
        shared.turn_id_provisional = false;
        shared.active_turn_generation = Some(turn2_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
    }
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": "r8-retry-turn",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": reused_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    let turn2_exec_id = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| {
                row.turn_generation == turn2_gen
                    && row.tool_identity == sha256_hex(reused_call.as_bytes())
            })
            .expect("turn 2 observation recorded")
            .execution_id
            .clone()
    };
    while rx.try_recv().is_ok() {}
    let turn2_run_id = format!("test-{}", Uuid::new_v4());
    let turn2_dir = write_run(
        &fixture.runs_dir(),
        &turn2_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": true,
            "input": "commit",
            "detached": false,
            "requestMessageId": retry_selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": full_stages.clone(),
        }),
        Some(json!({"state": "running", "stages": full_unrun_stages.clone()})),
    );
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", reused_call)
        .body(Body::from(
            json!({
                "runId": turn2_run_id,
                "runDirectory": test_run_display_path(&turn2_dir),
                "requestMessageId": retry_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_turn2 = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    // Pause Turn 2's POST at the Phase 1 durability fence and deliver
    // ambiguous earlier terminals (turnless, successor-tagged, and legacy).
    let phase1_fence = selected_ack_receive_fence(&rx, &turn2_run_id, false);
    for frame in [
        json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": reused_cmd,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": "earlier attempt failed before registration\n",
                }
            }
        }),
        json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "r8-retry-turn",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": reused_cmd,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": "earlier attempt failed before registration\n",
                }
            }
        }),
        json!({
            "method": "codex/event/item_completed",
            "params": {
                "conversationId": thread,
                "msg": {
                    "turn_id": "r8-retry-turn",
                    "item": {
                        "type": "CommandExecution",
                        "id": reused_call,
                        "cwd": cwd,
                        "command": reused_cmd,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": "earlier attempt failed before registration\n",
                    }
                }
            }
        }),
        json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "r8-retry-turn",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": "echo unrelated",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "unrelated\n",
                }
            }
        }),
    ] {
        handle_shared_codex_app_server_message(
            &frame,
            &fixture.state,
            &runtime_id,
            &pending,
            &shared_runtime.sessions,
            &shared_runtime.thread_sessions,
            &shared_runtime.input_tx,
        )
        .unwrap();
    }
    {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index].engram.carried_checks[0]
                .check
                .end
                .is_none(),
            "unrelated echo completion under reused item ID must not close carried FULL check"
        );
        assert!(
            !inner.sessions[index].engram.running_codex_tests.is_empty(),
            "unrelated echo completion under reused item ID must not clear running_codex_tests"
        );
    }
    assert!(
        shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(reused_call),
        "ambiguous reused-item completion must not retire Turn 2's active call"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .test_run_observations
                .get(&turn2_exec_id)
                .expect("turn 2 observation")
                .summary
                .ended_at
                .is_none(),
            "ambiguous reused-item completion must not end Turn 2's observation"
        );
    }
    batch.accept(PersistRequest::Fence(phase1_fence));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turn2_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (status, ack) = post_turn2.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "Turn 2 selected launch must still admit after ambiguous earlier completions: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(ack["causalBinding"]["executionId"], turn2_exec_id);

    // Deliver Turn 2's own RUN-corroborated completion while Turn 1 is still
    // open: it must settle Turn 2 cleanly (Passed) and retire Turn 2's active
    // call without closing Turn 1's carried check or observation.
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "r8-retry-turn",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": reused_cmd,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!(
                        "RUN {}\nPASS {turn2_run_id} exit=0\n",
                        test_run_display_path(&turn2_dir)
                    ),
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    assert!(
        !shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(reused_call),
        "Turn 2's RUN-corroborated completion must retire Turn 2's active call"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let turn2_obs = inner.test_run_observations.get(&turn2_exec_id).unwrap();
        assert!(turn2_obs.summary.ended_at.is_some());
        assert_eq!(turn2_obs.summary.state, TestRunState::Passed);
        let turn1_obs = inner.test_run_observations.get(&turn1_exec_id).unwrap();
        assert!(
            turn1_obs.summary.ended_at.is_none(),
            "Turn 2's proven completion must not settle Turn 1's earlier observation"
        );
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index].engram.carried_checks[0]
                .check
                .end
                .is_none(),
            "Turn 2's proven completion must not close Turn 1's carried check"
        );
    }
    // Deliver Turn 2's duplicate legacy mirror AFTER Turn 2's active call was
    // retired (both with Turn 2's RUN locator and without output): neither may
    // fall through to Ambient reported_ends and close Turn 1's carried check or
    // observation.
    for dup_frame in [
        json!({
            "method": "codex/event/item_completed",
            "params": {
                "conversationId": thread,
                "msg": {
                    "turn_id": "r8-retry-turn",
                    "item": {
                        "type": "CommandExecution",
                        "id": reused_call,
                        "cwd": cwd,
                        "command": reused_cmd,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "RUN {}\nPASS {turn2_run_id} exit=0\n",
                            test_run_display_path(&turn2_dir)
                        ),
                    }
                }
            }
        }),
        json!({
            "method": "codex/event/item_completed",
            "params": {
                "conversationId": thread,
                "msg": {
                    "turn_id": "r8-retry-turn",
                    "item": {
                        "type": "CommandExecution",
                        "id": reused_call,
                        "cwd": cwd,
                        "command": reused_cmd,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "",
                    }
                }
            }
        }),
    ] {
        handle_shared_codex_app_server_message(
            &dup_frame,
            &fixture.state,
            &runtime_id,
            &pending,
            &shared_runtime.sessions,
            &shared_runtime.thread_sessions,
            &shared_runtime.input_tx,
        )
        .unwrap();
    }
    {
        let inner = fixture.state.inner.lock().unwrap();
        let turn1_obs = inner.test_run_observations.get(&turn1_exec_id).unwrap();
        assert!(
            turn1_obs.summary.ended_at.is_none(),
            "duplicate legacy mirror after Turn 2 retirement must not settle Turn 1's observation"
        );
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index].engram.carried_checks[0]
                .check
                .end
                .is_none(),
            "duplicate legacy mirror after Turn 2 retirement must not settle Turn 1's carried check"
        );
    }

    // Part 3: an earlier carried completion proven by Turn 1's own RUN
    // directory must still settle Turn 1's carried check and observation even
    // while Turn 3 is paused at Phase 1 with the same reused item ID, command,
    // and cwd.
    let part3_selector = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "retry foreground full with proven carried end".into(),
                idempotency_key: "selected-r8-proven-carried".to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(
                fixture
                    .state
                    .prepare_mailbox_test_request(
                        &sender,
                        "selected-r8-proven-carried",
                        Some(&crate::tests::mailboxes::test_request::typed_request(
                            MailboxTestMode::Full,
                        )),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id;
    let part3_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {part3_selector}"
    );
    let turn1_proven_run_id = format!("test-{}", Uuid::new_v4());
    let turn1_proven_dir = fixture.runs_dir().join(&turn1_proven_run_id);
    let turn3_gen = turn2_gen + 1;
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        inner.sessions[index].engram.carried_checks[0].run_directory =
            Some(turn1_proven_dir.clone());
        inner.sessions[index].engram.running_command_keys.clear();
        inner.sessions[index].engram.active_turn_checks.clear();
        inner.sessions[index].active_turn_generation = turn3_gen;
    }
    {
        let mut sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&runner).unwrap();
        shared.turn_id = Some("r8-turn-3".to_owned());
        shared.turn_started = true;
        shared.turn_id_provisional = false;
        shared.active_turn_generation = Some(turn3_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
    }
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": "r8-turn-3",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": part3_cmd,
                }
            }
        }),
        &fixture.state,
        &runtime_id,
        &pending,
        &shared_runtime.sessions,
        &shared_runtime.thread_sessions,
        &shared_runtime.input_tx,
    )
    .unwrap();
    let turn3_exec_id = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| {
                row.turn_generation == turn3_gen
                    && row.tool_identity == sha256_hex(reused_call.as_bytes())
            })
            .expect("turn 3 observation recorded")
            .execution_id
            .clone()
    };
    while rx.try_recv().is_ok() {}
    let turn3_run_id = format!("test-{}", Uuid::new_v4());
    let turn3_dir = write_run(
        &fixture.runs_dir(),
        &turn3_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": true,
            "input": "commit",
            "detached": false,
            "requestMessageId": part3_selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": full_stages.clone(),
        }),
        Some(json!({"state": "running", "stages": full_unrun_stages.clone()})),
    );
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", reused_call)
        .body(Body::from(
            json!({
                "runId": turn3_run_id,
                "runDirectory": test_run_display_path(&turn3_dir),
                "requestMessageId": part3_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_turn3 = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    let turn3_phase1 = selected_ack_receive_fence(&rx, &turn3_run_id, false);
    for earlier_frame in [
        json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "r8-turn-3",
                "item": {
                    "type": "commandExecution",
                    "id": reused_call,
                    "cwd": cwd,
                    "command": reused_cmd,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!(
                        "RUN {}\nPASS {turn1_proven_run_id} exit=0\n",
                        test_run_display_path(&turn1_proven_dir)
                    ),
                }
            }
        }),
        json!({
            "method": "codex/event/item_completed",
            "params": {
                "conversationId": thread,
                "msg": {
                    "turn_id": "r8-turn-3",
                    "item": {
                        "type": "CommandExecution",
                        "id": reused_call,
                        "cwd": cwd,
                        "command": reused_cmd,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "RUN {}\nPASS {turn1_proven_run_id} exit=0\n",
                            test_run_display_path(&turn1_proven_dir)
                        ),
                    }
                }
            }
        }),
    ] {
        handle_shared_codex_app_server_message(
            &earlier_frame,
            &fixture.state,
            &runtime_id,
            &pending,
            &shared_runtime.sessions,
            &shared_runtime.thread_sessions,
            &shared_runtime.input_tx,
        )
        .unwrap();
    }
    {
        let inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[index].engram.carried_checks[0]
                .check
                .end
                .is_some(),
            "proven carried completion must settle Turn 1's carried check"
        );
        assert!(
            inner
                .test_run_observations
                .get(&turn1_exec_id)
                .unwrap()
                .summary
                .ended_at
                .is_some(),
            "proven carried completion must settle Turn 1's observation"
        );
        assert!(
            inner
                .test_run_observations
                .get(&turn3_exec_id)
                .unwrap()
                .summary
                .ended_at
                .is_none(),
            "proven carried completion must not settle Turn 3's observation"
        );
    }
    assert!(
        shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(reused_call),
        "proven carried completion must not retire Turn 3's active call"
    );
    // Drain any observation persistence queued by Turn 1's carried settlement
    // before releasing Turn 3's Phase 1 fence.
    while rx.try_recv().is_ok() {}
    batch.accept(PersistRequest::Fence(turn3_phase1));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turn3_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (status, ack) = post_turn3.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "Turn 3 selected launch must admit after proven carried completion settled Turn 1: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(ack["causalBinding"]["executionId"], turn3_exec_id);

    // Part 4 (Codex M1): tagged provisional selected start T2 while T1 is still
    // open under the same item ID must NOT attach to T1 via Ambient; confirming
    // the matching turn creates exactly T2's observation and POST binds T2.
    // A rejected/mismatched provisional turn creates no observation or binding.
    let prov_selector = fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            &sender,
            SendMailboxMessageRequest {
                target_session_id: runner.clone(),
                message: "provisional tagged selected retry".into(),
                idempotency_key: "selected-r9-provisional-retry".to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            NativeMailboxNamespace::Local,
            Some(
                fixture
                    .state
                    .prepare_mailbox_test_request(
                        &sender,
                        "selected-r9-provisional-retry",
                        Some(&crate::tests::mailboxes::test_request::typed_request(
                            MailboxTestMode::Full,
                        )),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id;
    let prov_call = "selected-r9-prov-call";
    let prov_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {prov_selector}"
    );
    let send = |m: &Value| {
        super::selected_provider::send_codex_message(
            &fixture,
            &runtime_id,
            &pending,
            &shared_runtime,
            m,
        )
    };
    let start_turn = |turn_gen: u64, turn_id: Option<&str>, pending_req: Option<&str>| {
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&runner).unwrap();
            inner.sessions[index].engram.running_command_keys.clear();
            inner.sessions[index].engram.active_turn_checks.clear();
            inner.sessions[index].active_turn_generation = turn_gen;
        }
        let mut sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&runner).unwrap();
        shared.turn_id = turn_id.map(str::to_owned);
        shared.turn_started = turn_id.is_some();
        shared.turn_started_before_response = false;
        shared.turn_id_provisional = false;
        shared.pending_turn_start_request_id = pending_req.map(str::to_owned);
        shared.active_turn_generation = Some(turn_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
    };
    let cmd_started = |turn_id: &str, id: &str, cmd: &str| {
        super::selected_provider::codex_cmd_started(&thread, Some(turn_id), id, &cwd, cmd)
    };
    let cmd_completed = |turn_id: &str, id: &str, cmd: &str, status: &str, exit: i64, out: &str| {
        json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": id,
                    "cwd": cwd,
                    "command": cmd,
                    "status": status,
                    "exitCode": exit,
                    "aggregatedOutput": out,
                }
            }
        })
    };
    // Start T1 under prov_call and leave it open.
    send(&cmd_started("r8-turn-3", prov_call, &prov_cmd));
    let prov_t1_exec_id = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| {
                row.turn_generation == turn3_gen
                    && row.tool_identity == sha256_hex(prov_call.as_bytes())
            })
            .expect("provisional T1 observation")
            .execution_id
            .clone()
    };
    // Advance to Turn 4 in provisional handshake (id-less turn/started first).
    let turn4_gen = turn3_gen + 1;
    start_turn(turn4_gen, None, Some("r9-prov-req-4"));
    send(&json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}));
    // Deliver tagged provisional selected item/started for T4 while T1 is open.
    send(&cmd_started("r9-turn-4", prov_call, &prov_cmd));
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner.test_run_observations.values().any(|row| {
                row.turn_generation == turn4_gen
                    && row.tool_identity == sha256_hex(prov_call.as_bytes())
            }),
            "unconfirmed provisional selected start must not create Turn 4's observation early"
        );
    }
    // Confirm matching turn "r9-turn-4": replayed start must create Turn 4's
    // single observation and allow POST to bind exactly Turn 4.
    send(
        &json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r9-turn-4"}}}),
    );
    let prov_t4_exec_id = {
        let inner = fixture.state.inner.lock().unwrap();
        let rows: Vec<_> = inner
            .test_run_observations
            .values()
            .filter(|row| {
                row.turn_generation == turn4_gen
                    && row.tool_identity == sha256_hex(prov_call.as_bytes())
            })
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "confirmed provisional start must create one Turn 4 observation"
        );
        rows[0].execution_id.clone()
    };
    assert_ne!(prov_t4_exec_id, prov_t1_exec_id);
    let prov_run_id = format!("test-{}", Uuid::new_v4());
    let prov_dir = write_run(
        &fixture.runs_dir(),
        &prov_run_id,
        json!({
            "root": cwd,
            "owner": runner,
            "full": true,
            "input": "commit",
            "detached": false,
            "requestMessageId": prov_selector,
            "started": test_run_timestamp(),
            "creatorPid": std::process::id(),
            "stages": full_stages.clone(),
        }),
        Some(json!({"state": "running", "stages": full_unrun_stages.clone()})),
    );
    while rx.try_recv().is_ok() {}
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", prov_call)
        .body(Body::from(
            json!({
                "runId": prov_run_id,
                "runDirectory": test_run_display_path(&prov_dir),
                "requestMessageId": prov_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_prov = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &prov_run_id,
        false,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &prov_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (status, ack) = post_prov.await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "confirmed provisional tagged selected start must admit POST on Turn 4: {ack}"
    );
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(ack["causalBinding"]["executionId"], prov_t4_exec_id);

    // Rejected/mismatched provisional turn must create zero observation and
    // zero active call for Turn 5.
    let turn5_gen = turn4_gen + 1;
    let rejected_call = "selected-r9-rejected-prov-call";
    start_turn(turn5_gen, None, Some("r9-prov-req-5"));
    send(&json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}));
    send(&cmd_started("r9-wrong-turn-5", rejected_call, &prov_cmd));
    send(
        &json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": "r9-actual-turn-5"}}}),
    );
    assert!(
        !shared_runtime
            .sessions
            .lock()
            .unwrap()
            .get(&runner)
            .unwrap()
            .launch_calls
            .has_active_call(rejected_call),
        "mismatched provisional turn must not register active call"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner.test_run_observations.values().any(|row| {
                row.turn_generation == turn5_gen
                    && row.tool_identity == sha256_hex(rejected_call.as_bytes())
            }),
            "mismatched provisional turn must not create observation"
        );
    }

    // Part 5 (Codex M2): earlier selected attempt ALREADY settled before
    // registration (`ended_at.is_some()`, no carried check), then Turn 6
    // retries the exact same (item.id, command, cwd); a delayed outputless
    // legacy mirror arriving between Phase 1 and Phase 2 must NOT retire or
    // settle live Turn 6.
    use super::selected_provider as sp;
    let settled_selector = sp::append_selected_full_selector(
        &fixture,
        &sender,
        &runner,
        "selected-r9-settled-earlier",
    );
    let settled_call = "selected-r9-settled-call";
    let settled_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {settled_selector}"
    );
    send(&cmd_started("r9-actual-turn-5", settled_call, &settled_cmd));
    send(&cmd_completed(
        "r9-actual-turn-5",
        settled_call,
        &settled_cmd,
        "failed",
        1,
        "failed before registration\n",
    ));
    let t5_exec = sp::find_codex_observation_exec_id(&fixture.state, turn5_gen, settled_call);
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&t5_exec]
            .summary
            .ended_at
            .is_some()
    );
    let turn6_gen = turn5_gen + 1;
    start_turn(turn6_gen, Some("r9-turn-6"), None);
    send(&cmd_started("r9-turn-6", settled_call, &settled_cmd));
    let turn6_exec_id = sp::find_codex_observation_exec_id(&fixture.state, turn6_gen, settled_call);
    while rx.try_recv().is_ok() {}
    let (turn6_run_id, turn6_dir) = sp::write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&settled_selector),
        &full_stages,
        &full_unrun_stages,
    );
    let router = app_router(fixture.state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{runner}/test-runs"))
        .header("content-type", "application/json")
        .header("x-termal-codex-thread", &thread)
        .header("x-termal-codex-call", settled_call)
        .body(Body::from(
            json!({
                "runId": turn6_run_id,
                "runDirectory": test_run_display_path(&turn6_dir),
                "requestMessageId": settled_selector,
            })
            .to_string(),
        ))
        .unwrap();
    let post_turn6 = tokio::spawn(async move { request_json::<Value>(&router, req).await });
    let turn6_phase1 = selected_ack_receive_fence(&rx, &turn6_run_id, false);
    for turn_opt in [None, Some("r9-turn-6")] {
        send(&sp::codex_legacy_completed(
            &thread,
            turn_opt,
            settled_call,
            &cwd,
            &settled_cmd,
            1,
            "",
        ));
    }
    assert!(
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(settled_call),
        "delayed outputless mirror after settled Turn 5 must not retire live Turn 6"
    );
    batch.accept(PersistRequest::Fence(turn6_phase1));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    batch.accept(PersistRequest::Fence(selected_ack_receive_fence(
        &rx,
        &turn6_run_id,
        true,
    )));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    drop(rx);
    let (status, ack) = post_turn6.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "Turn 6 admit: {ack}");
    assert_eq!(ack["causalBinding"]["kind"], "selectedLaunch");
    assert_eq!(ack["causalBinding"]["executionId"], turn6_exec_id);

    // Part 6 (Claude Low regression removal): pure ordinary `cargo test`
    // without any selected launch is excluded from the selected reused-item
    // classifier and settles normally.
    let (ordinary_call, ordinary_cmd) = ("ordinary-r9-cargo-call", "cargo test --lib");
    let ok_out = "test result: ok. 1 passed; 0 failed;\n";
    send(&cmd_started("r9-turn-6", ordinary_call, ordinary_cmd));
    send(&cmd_completed(
        "r9-turn-6",
        ordinary_call,
        ordinary_cmd,
        "completed",
        0,
        ok_out,
    ));
    let turn7_gen = turn6_gen + 1;
    start_turn(turn7_gen, Some("r9-turn-7"), None);
    send(&cmd_started("r9-turn-7", ordinary_call, ordinary_cmd));
    send(&cmd_completed(
        "r9-turn-7",
        ordinary_call,
        ordinary_cmd,
        "completed",
        0,
        ok_out,
    ));
    assert!(
        !shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(ordinary_call),
        "ordinary cargo test reusing item ID without selected launch must retire normally"
    );
    let t7_exec = sp::find_codex_observation_exec_id(&fixture.state, turn7_gen, ordinary_call);
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&t7_exec]
            .summary
            .ended_at
            .is_some(),
        "ordinary cargo test reusing item ID without selected launch must settle normally"
    );
}

fn advance_live_codex_turn(
    state: &AppState,
    shared_runtime: &SharedCodexRuntime,
    runner: &str,
    turn_gen: u64,
    turn_name: &str,
) {
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(runner).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
        inner.sessions[index].engram.active_turn_checks.clear();
        inner.sessions[index].active_turn_generation = turn_gen;
    }
    let mut sessions = shared_runtime.sessions.lock().unwrap();
    let shared = sessions.get_mut(runner).unwrap();
    shared.turn_id = Some(turn_name.to_owned());
    shared.completed_turn_id = None;
    shared.turn_started = true;
    shared.turn_started_before_response = false;
    shared.turn_id_provisional = false;
    shared.pending_turn_start_request_id = None;
    shared.active_turn_generation = Some(turn_gen);
    shared.launch_calls = Default::default();
    shared.recorder = Default::default();
}

fn append_focused_selector(
    fixture: &RunFixture,
    sender: &str,
    runner: &str,
    label: &str,
) -> String {
    fixture
        .state
        .append_native_mailbox_message_with_test_custody(
            sender,
            SendMailboxMessageRequest {
                target_session_id: runner.to_owned(),
                message: format!("run {label}"),
                idempotency_key: label.to_owned(),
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
                        label,
                        Some(&crate::tests::mailboxes::test_request::typed_request(
                            MailboxTestMode::Focused,
                        )),
                    )
                    .unwrap()
                    .unwrap(),
            ),
        )
        .unwrap()
        .message_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_focused_successor_preserves_earlier_selected_full_terminal() {
    use super::selected_provider::{
        append_selected_full_selector, codex_cmd_completed, codex_cmd_started,
        codex_legacy_completed, find_codex_observation_exec_id,
        post_selected_registration_through_fences, push_selected_carried_check, send_codex_message,
        standard_full_stages_json, write_running_full_run,
    };
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fixture,
        runner,
        full_a_run_id,
        full_a_selector,
        runtime_id,
        full_a_dir,
        thread,
        call_a,
        shared_runtime,
        rx,
        _shared_input,
    ) = setup_selected_live_codex_fixture(
        "detached-focused-earlier-full",
        MailboxTestMode::Full,
        false,
    );
    let sender = owner(&fixture);
    let canonical_root = std::fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut cache = SqlitePersistConnectionCache::new();
    let mut batch = PersistFenceBatch::default();
    let full_stages = standard_full_stages_json();
    let full_unrun: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|s| json!({"name": s["name"], "state": "unrun"}))
        .collect();
    let call_a = call_a.as_str();
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let next_turn =
        |g: u64, t: &str| advance_live_codex_turn(&fixture.state, &shared_runtime, &runner, g, t);
    let fcmd = |s: &str| {
        format!("node scripts/test-launcher.mjs full --input commit --request-message-id {s}")
    };
    let foc_cmd = |s: &str| {
        format!(
            "node scripts/test-launcher.mjs focused --detach --notify {sender} --input commit --request-message-id {s} -- cargo test"
        )
    };
    let full_a_cmd = fcmd(&full_a_selector);
    let focused_b_selector = append_focused_selector(&fixture, &sender, &runner, "r18-focused-b");
    let focused_b_cmd = foc_cmd(&focused_b_selector);
    let t1_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&runner).unwrap()].active_turn_generation
    };
    let (s, a) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        call_a,
        &full_a_run_id,
        &full_a_dir,
        &full_a_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "FULL A admit: {a}");
    let full_a_exec_id = find_codex_observation_exec_id(&fixture.state, t1_gen, call_a);
    // Simulate artifact scan having already settled `ended_at` before Codex delivers the terminal.
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .update(&full_a_exec_id, |row| {
            row.summary.ended_at = Some("2026-12-16T15:00:00Z".to_owned());
        });
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r18-full-a",
        call_a,
        &full_a_cmd,
        None,
    );

    // Turn 2: detached focused launch B reuses `call_a`, holding a launch-only capture.
    let t2_gen = t1_gen + 1;
    next_turn(t2_gen, "r18-turn-2");
    send(&codex_cmd_started(
        &thread,
        Some("r18-turn-2"),
        call_a,
        &cwd,
        &focused_b_cmd,
    ));
    let capture_key_b = (
        thread.clone(),
        CodexLauncherTurn::Native("r18-turn-2".to_owned()),
        call_a.to_owned(),
    );
    let full_a_terminal = codex_cmd_completed(
        &thread,
        Some("r18-turn-2"),
        call_a,
        &cwd,
        &full_a_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&full_a_dir)),
    );
    send(&full_a_terminal);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let engram = &inner.sessions[inner.find_session_index(&runner).unwrap()].engram;
        let carried = engram
            .carried_checks
            .iter()
            .find(|c| c.execution_id.as_deref() == Some(full_a_exec_id.as_str()))
            .expect("FULL A carry");
        assert!(
            carried.check.end.is_some(),
            "FULL A carry must settle via exact RUN locator"
        );
        assert!(
            !engram
                .running_codex_tests
                .iter()
                .any(|r| r.execution_id.as_deref() == Some(full_a_exec_id.as_str())),
            "FULL A running marker must be removed"
        );
        assert!(engram.has_consumed_codex_terminal(&full_a_exec_id));
    }
    // Duplicate mirror is a no-op; successor B capture/call/POST remain intact.
    send(&full_a_terminal);
    {
        let sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get(&runner).unwrap();
        assert!(
            shared
                .turn_state
                .launcher_output
                .get(&capture_key_b)
                .is_some_and(CodexLauncherOutput::is_launch_only)
        );
        assert!(shared.launch_calls.has_active_call(call_a));
    }
    let focused_b_run_id = format!("test-{}", Uuid::new_v4());
    let focused_b_dir = write_run(
        &fixture.runs_dir(),
        &focused_b_run_id,
        json!({
            "root": cwd, "owner": runner, "full": false, "input": "commit", "detached": true,
            "notifyTo": sender, "requestMessageId": focused_b_selector,
            "started": test_run_timestamp(), "creatorPid": std::process::id(),
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}],
        }),
        Some(json!({"state": "running", "stages": [{"name": "focused", "state": "unrun"}]})),
    );
    let (sb, ab) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        call_a,
        &focused_b_run_id,
        &focused_b_dir,
        &focused_b_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(
        sb,
        StatusCode::CREATED,
        "detached focused B POST must still admit: {ab}"
    );
    send(&codex_cmd_completed(
        &thread,
        Some("r18-turn-2"),
        call_a,
        &cwd,
        &focused_b_cmd,
        0,
        &format!("STARTED {}\n", test_run_display_path(&focused_b_dir)),
    ));
    {
        let sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get(&runner).unwrap();
        assert!(
            !shared
                .turn_state
                .launcher_output
                .contains_key(&capture_key_b)
        );
        assert!(!shared.launch_calls.has_active_call(call_a));
    }

    // Case B (legacy codex/event/item_completed) + Case C (ambiguous outputless collision).
    let call_legacy = "r18-detached-reused-legacy";
    let full_l_selector =
        append_selected_full_selector(&fixture, &sender, &runner, "r18-full-legacy");
    let full_l_cmd = fcmd(&full_l_selector);
    let focused_l_selector =
        append_focused_selector(&fixture, &sender, &runner, "r18-focused-legacy");
    let focused_l_cmd = foc_cmd(&focused_l_selector);
    let t3_gen = t2_gen + 1;
    next_turn(t3_gen, "r18-turn-3");
    send(&codex_cmd_started(
        &thread,
        Some("r18-turn-3"),
        call_legacy,
        &cwd,
        &full_l_cmd,
    ));
    let (full_l_run_id, full_l_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_l_selector),
        &full_stages,
        &full_unrun,
    );
    let (sl, al) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        call_legacy,
        &full_l_run_id,
        &full_l_dir,
        &full_l_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(sl, StatusCode::CREATED, "legacy FULL admit: {al}");
    let full_l_exec_id = find_codex_observation_exec_id(&fixture.state, t3_gen, call_legacy);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r18-full-legacy",
        call_legacy,
        &full_l_cmd,
        None,
    );
    let t4_gen = t3_gen + 1;
    next_turn(t4_gen, "r18-turn-4");
    send(&codex_cmd_started(
        &thread,
        Some("r18-turn-4"),
        call_legacy,
        &cwd,
        &full_l_cmd,
    ));
    let t4_exec_id = find_codex_observation_exec_id(&fixture.state, t4_gen, call_legacy);
    push_selected_carried_check(
        &fixture.state,
        &runner,
        &canonical_root,
        "r18-full-ambig",
        call_legacy,
        &full_l_cmd,
        None,
    );
    let t5_gen = t4_gen + 1;
    next_turn(t5_gen, "r18-turn-5");
    send(&codex_cmd_started(
        &thread,
        Some("r18-turn-5"),
        call_legacy,
        &cwd,
        &focused_l_cmd,
    ));
    // Outputless legacy terminal with 2 matching earlier attempts must be dropped.
    send(&codex_legacy_completed(
        &thread,
        Some("r18-turn-5"),
        call_legacy,
        &cwd,
        &full_l_cmd,
        1,
        "no locator\n",
    ));
    let inner_check = |f: &dyn Fn(&StateInner)| f(&fixture.state.inner.lock().unwrap());
    inner_check(&|inner| {
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .engram
                .carried_checks
                .iter()
                .filter(|c| c.check.key == call_legacy)
                .all(|c| c.check.end.is_none())
        );
    });
    // Exact RUN-proven legacy terminal settles ONLY `full_l_exec_id`, leaving `t4_exec_id` & Turn 5 intact.
    send(&codex_legacy_completed(
        &thread,
        Some("r18-turn-5"),
        call_legacy,
        &cwd,
        &full_l_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&full_l_dir)),
    ));
    inner_check(&|inner| {
        let engram = &inner.sessions[inner.find_session_index(&runner).unwrap()].engram;
        let carry_done = |id: &str| {
            engram
                .carried_checks
                .iter()
                .find(|c| c.execution_id.as_deref() == Some(id))
                .unwrap()
                .check
                .end
                .is_some()
        };
        let has_marker = |id: &str| {
            engram
                .running_codex_tests
                .iter()
                .any(|r| r.execution_id.as_deref() == Some(id))
        };
        assert!(
            carry_done(&full_l_exec_id)
                && !carry_done(&t4_exec_id)
                && !has_marker(&full_l_exec_id)
                && has_marker(&t4_exec_id)
        );
    });
    let capture_key_l = (
        thread.clone(),
        CodexLauncherTurn::Native("r18-turn-5".to_owned()),
        call_legacy.to_owned(),
    );
    {
        let sessions = shared_runtime.sessions.lock().unwrap();
        let shared = sessions.get(&runner).unwrap();
        assert!(
            shared
                .turn_state
                .launcher_output
                .get(&capture_key_l)
                .is_some_and(CodexLauncherOutput::is_launch_only)
        );
        assert!(shared.launch_calls.has_active_call(call_legacy));
    }

    // Successor-first ordering: completing Turn 5's detached focused launch with
    // exit 0 while `t4_exec_id` is still open must NOT finalize `t4_exec_id`.
    send(&codex_cmd_completed(
        &thread,
        Some("r18-turn-5"),
        call_legacy,
        &cwd,
        &focused_l_cmd,
        0,
        "STARTED focused\n",
    ));
    assert!(
        fixture.state.inner.lock().unwrap().test_run_observations[&t4_exec_id]
            .summary
            .ended_at
            .is_none(),
        "detached focused exit 0 must not finalize still-open earlier selected FULL observation"
    );

    // End-to-end successor-first check: open registered FULL stays open across
    // detached focused exit 0 on the same item ID, then settles its own failed
    // artifact without ProviderTerminalMismatch.
    let call_sf = "r26-successor-first-call";
    let sf_full_sel = append_selected_full_selector(&fixture, &sender, &runner, "r26-sf-full");
    let sf_full_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {sf_full_sel}"
    );
    let sf_foc_sel = append_focused_selector(&fixture, &sender, &runner, "r26-sf-focused");
    let sf_foc_cmd = format!(
        "node scripts/test-launcher.mjs focused --detach --notify {sender} --input commit --request-message-id {sf_foc_sel} -- cargo test"
    );
    let t6_gen = t5_gen + 1;
    next_turn(t6_gen, "r26-sf-turn-6");
    let start_sf = |t: &str, c: &str| send(&codex_cmd_started(&thread, Some(t), call_sf, &cwd, c));
    start_sf("r26-sf-turn-6", &sf_full_cmd);
    let (sf_run_id, sf_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&sf_full_sel),
        &full_stages,
        &full_unrun,
    );
    let (s6, a6) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        call_sf,
        &sf_run_id,
        &sf_dir,
        &sf_full_sel,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(s6, StatusCode::CREATED, "successor-first FULL admit: {a6}");
    let sf_exec_id = find_codex_observation_exec_id(&fixture.state, t6_gen, call_sf);
    let sf_reg_at = fixture.state.inner.lock().unwrap().test_run_registrations[&sf_run_id]
        .registered_at
        .clone();
    let t7_gen = t6_gen + 1;
    next_turn(t7_gen, "r26-sf-turn-7");
    start_sf("r26-sf-turn-7", &sf_foc_cmd);
    send(&codex_cmd_completed(
        &thread,
        Some("r26-sf-turn-7"),
        call_sf,
        &cwd,
        &sf_foc_cmd,
        0,
        "STARTED sf focused\n",
    ));
    drop(rx);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let s = &inner.test_run_observations[&sf_exec_id].summary;
        assert!(s.ended_at.is_none() && s.exit_code.is_none());
    }
    let t_at = |ms| {
        (engram_parse_time(&sf_reg_at).unwrap() + chrono::Duration::milliseconds(ms)).to_rfc3339()
    };
    let (started, ended) = (t_at(1), t_at(2));
    let failed_stages: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, st)| {
            json!({
                "name": st["name"], "state": if i == 0 { "failed" } else { "unrun" },
                "code": if i == 0 { json!(1) } else { Value::Null },
                "command": ["cargo", "test"], "started": started, "ended": ended,
            })
        })
        .collect();
    fs::write(
        sf_dir.join("results.json"),
        serde_json::to_vec(&json!({
            "runId": sf_run_id, "state": "failed", "started": started, "ended": ended, "exitCode": 1,
            "sourceIdBefore": launcher_source_id_fixture(), "sourceIdAfter": launcher_source_id_fixture(),
            "input": {
                "kind": "commit", "commit": "a".repeat(40), "cleanBefore": true,
                "after": {"commit": "a".repeat(40), "clean": true, "paths": []},
                "outcome": "clean", "eligible": true,
            },
            "stages": failed_stages,
        }))
        .unwrap(),
    )
    .unwrap();
    fixture
        .state
        .refresh_test_runs_from("r26-sf-failed-artifact");
    let inner = fixture.state.inner.lock().unwrap();
    let obs = &inner.test_run_observations[&sf_exec_id];
    assert_eq!(
        (obs.summary.state, obs.summary.exit_code),
        (TestRunState::Failed, Some(1))
    );
    let reg = &inner.test_run_registrations[&sf_run_id];
    let native = reg
        .native_completion
        .as_ref()
        .expect("earlier FULL must settle its own failed native completion");
    assert_eq!(
        native.completion.result.verdict,
        native_test_completion::Verdict::Fail
    );
    assert!(reg.native_completion_refusal.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reused_item_first_run_locator_routes_to_current_live_execution() {
    use super::selected_provider::{
        append_selected_full_selector, codex_cmd_completed, codex_cmd_started,
        post_selected_registration_through_fences, send_codex_message, standard_full_stages_json,
        write_running_full_run,
    };
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (
        fx,
        runner,
        full_a_run_id,
        full_a_selector,
        runtime_id,
        full_a_dir,
        thread,
        reused_call,
        shared_runtime,
        rx,
        _in,
    ) = setup_selected_live_codex_fixture("reused-first-run-locator", MailboxTestMode::Full, false);
    let fixture = fx;
    let sender = owner(&fixture);
    let canonical_root = std::fs::canonicalize(&fixture.root).unwrap();
    let cwd = test_run_display_path(&canonical_root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let mut cache = SqlitePersistConnectionCache::new();
    let mut batch = PersistFenceBatch::default();
    let full_stages = standard_full_stages_json();
    let full_unrun: Vec<Value> = full_stages
        .as_array()
        .unwrap()
        .iter()
        .map(|s| json!({"name": s["name"], "state": "unrun"}))
        .collect();
    let reused_call = reused_call.as_str();
    let full_a_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_a_selector}"
    );
    let t1_gen = {
        let inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&runner).unwrap();
        inner.sessions[idx].active_turn_generation
    };
    let (s1, a1) = post_selected_registration_through_fences(
        &fixture.state,
        &runner,
        &thread,
        reused_call,
        &full_a_run_id,
        &full_a_dir,
        &full_a_selector,
        &rx,
        &mut cache,
        &mut batch,
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED, "Turn 1 FULL A admit: {a1}");
    send_codex_message(
        &fixture,
        &runtime_id,
        &pending,
        &shared_runtime,
        &codex_cmd_completed(
            &thread,
            Some("codex-turn-1"),
            reused_call,
            &cwd,
            &full_a_cmd,
            0,
            &format!("RUN {}\n", test_run_display_path(&full_a_dir)),
        ),
    );

    // Part A: distinct selected FULL B with turnless start; terminal carrying first
    // unclaimed RUN arrives before POST -> HTTP 409 without consuming `full_b_selector`
    // (proven by an in-flight retry with the same selector reaching Phase 1, then
    // refusing Phase 2 with 409 + `!typed_launch_admitted` when its first-RUN exits).
    let full_b_selector = append_selected_full_selector(&fixture, &sender, &runner, "r19-full-b");
    let full_b_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_b_selector}"
    );
    let build_post = |run_id: &str, dir: &FsPath| {
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{runner}/test-runs"))
            .header("content-type", "application/json")
            .header("x-termal-codex-thread", &thread)
            .header("x-termal-codex-call", reused_call)
            .body(Body::from(
                json!({
                    "runId": run_id,
                    "runDirectory": test_run_display_path(dir),
                    "requestMessageId": full_b_selector,
                })
                .to_string(),
            ))
            .unwrap()
    };
    let send = |m: &Value| send_codex_message(&fixture, &runtime_id, &pending, &shared_runtime, m);
    let next_turn =
        |g: u64, n: &str| advance_live_codex_turn(&fixture.state, &shared_runtime, &runner, g, n);
    let has_call = || {
        shared_runtime.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(reused_call)
    };
    let t2_gen = t1_gen + 1;
    next_turn(t2_gen, "r19-turn-2");
    send(&codex_cmd_started(
        &thread,
        None,
        reused_call,
        &cwd,
        &full_b_cmd,
    ));
    let (full_b_run_id, full_b_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_b_selector),
        &full_stages,
        &full_unrun,
    );
    send(&codex_cmd_completed(
        &thread,
        Some("r19-turn-2"),
        reused_call,
        &cwd,
        &full_b_cmd,
        1,
        &format!("RUN {}\n", test_run_display_path(&full_b_dir)),
    ));
    assert!(!has_call());
    let router = app_router(fixture.state.clone());
    let (status_b, body_b) =
        request_json::<Value>(&router, build_post(&full_b_run_id, &full_b_dir)).await;
    assert_eq!(
        status_b,
        StatusCode::CONFLICT,
        "POST after first-RUN exit must 409: {body_b}"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(&full_b_run_id),
        "refused POST after first-RUN exit must leave original selector unconsumed"
    );
    // Same `full_b_selector` still enters Phase 1 on a fresh turn; if its first-RUN
    // terminal arrives while paused at Phase 1, Phase 2 refuses 409 (`!typed_launch_admitted`).
    let t2b_gen = t2_gen + 1;
    next_turn(t2b_gen, "r19-turn-2b");
    send(&codex_cmd_started(
        &thread,
        None,
        reused_call,
        &cwd,
        &full_b_cmd,
    ));
    let (retry_run_id, retry_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_b_selector),
        &full_stages,
        &full_unrun,
    );
    while rx.try_recv().is_ok() {}
    let req_retry = build_post(&retry_run_id, &retry_dir);
    let post_retry = tokio::spawn(async move { request_json::<Value>(&router, req_retry).await });
    let phase1_fence = selected_ack_receive_fence(&rx, &retry_run_id, false);
    send(&codex_cmd_completed(
        &thread,
        Some("r19-turn-2b"),
        reused_call,
        &cwd,
        &full_b_cmd,
        1,
        &format!("RUN {}\n", test_run_display_path(&retry_dir)),
    ));
    batch.accept(PersistRequest::Fence(phase1_fence));
    typed_ack_persist(&fixture.state, &mut cache, &mut batch);
    let (sr, ar) = post_retry.await.unwrap();
    assert_eq!(
        sr,
        StatusCode::CONFLICT,
        "Phase-2 POST after first-RUN exit must 409: {ar}"
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .get(&retry_run_id)
            .is_none_or(|reg| !reg.typed_launch_admitted)
    );
    let ord_cmd = "node scripts/test-launcher.mjs full --input commit";
    let t3_gen = t2b_gen + 1;
    next_turn(t3_gen, "r19-turn-3");
    send(&codex_cmd_started(
        &thread,
        None,
        reused_call,
        &cwd,
        ord_cmd,
    ));
    let (_, ord_dir) =
        write_running_full_run(&fixture, &cwd, &runner, None, &full_stages, &full_unrun);
    send(&codex_cmd_completed(
        &thread,
        Some("r19-turn-3"),
        reused_call,
        &cwd,
        ord_cmd,
        0,
        &format!("RUN {}\n", test_run_display_path(&ord_dir)),
    ));
    assert!(!has_call());
    {
        let inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&runner).unwrap();
        assert!(
            inner.sessions[idx]
                .session
                .messages
                .iter()
                .rev()
                .any(|msg| matches!(
                    msg,
                    Message::Command { command, status, .. }
                        if command == ord_cmd && *status == CommandStatus::Success
                )),
            "ordinary FULL successor command card must finish on its first-RUN terminal"
        );
    }

    // Part C: competing earlier command (`full_a_cmd`) OR claimed foreign locator (`full_a_dir`) stays Ambiguous.
    let run_ambig = |t: &str, c: &str, d: &FsPath| {
        send(&codex_cmd_started(&thread, None, reused_call, &cwd, c));
        send(&codex_cmd_completed(
            &thread,
            Some(t),
            reused_call,
            &cwd,
            c,
            1,
            &format!("RUN {}\n", test_run_display_path(d)),
        ));
    };
    let t4_gen = t3_gen + 1;
    next_turn(t4_gen, "r19-turn-4");
    let (_, ambig_dir) = write_running_full_run(
        &fixture,
        &cwd,
        &runner,
        Some(&full_a_selector),
        &full_stages,
        &full_unrun,
    );
    run_ambig("r19-turn-4", &full_a_cmd, &ambig_dir);
    assert!(
        has_call(),
        "unclaimed RUN matching settled earlier command must stay Ambiguous"
    );

    let full_c_selector = append_selected_full_selector(&fixture, &sender, &runner, "r19-full-c");
    let full_c_cmd = format!(
        "node scripts/test-launcher.mjs full --input commit --request-message-id {full_c_selector}"
    );
    let t5_gen = t4_gen + 1;
    next_turn(t5_gen, "r19-turn-5");
    run_ambig("r19-turn-5", &full_c_cmd, &full_a_dir);
    drop(rx);
    assert!(
        has_call(),
        "foreign already-claimed RUN locator must stay Ambiguous"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisional_buffer_settles_exact_locator_earlier_selected_full_without_disturbing_successor()
 {
    use super::selected_provider as sp;
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (fx, runner, run0, sel0, rt_id, dir0, thread, call, rt, rx, _in) =
        setup_selected_live_codex_fixture("provisional-earlier-full", MailboxTestMode::Full, false);
    let (sender, root) = (owner(&fx), std::fs::canonicalize(&fx.root).unwrap());
    let cwd = test_run_display_path(&root);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let (mut cache, mut batch) = (
        SqlitePersistConnectionCache::new(),
        PersistFenceBatch::default(),
    );
    let stages = sp::standard_full_stages_json();
    let unrun: Vec<Value> = stages
        .as_array()
        .unwrap()
        .iter()
        .map(|s| json!({"name": s["name"], "state": "unrun"}))
        .collect();
    let call = call.as_str();
    let send = |m: &Value| sp::send_codex_message(&fx, &rt_id, &pending, &rt, m);
    let fcmd = |s: &str| {
        format!("node scripts/test-launcher.mjs full --input commit --request-message-id {s}")
    };
    let start = |t: Option<&str>, c: &str| send(&sp::codex_cmd_started(&thread, t, call, &cwd, c));
    let done = |leg: bool, t: &str, c: &str, e: i64, o: &str| {
        let f = if leg {
            sp::codex_legacy_completed
        } else {
            sp::codex_cmd_completed
        };
        send(&f(&thread, Some(t), call, &cwd, c, e, o));
    };
    let mk_run = |s: &str| sp::write_running_full_run(&fx, &cwd, &runner, Some(s), &stages, &unrun);
    let has_call = || {
        rt.sessions.lock().unwrap()[&runner]
            .launch_calls
            .has_active_call(call)
    };
    let no_turn = || rt.sessions.lock().unwrap()[&runner].turn_id.is_none();
    let open_prov = |gen_n: u64, req: &str| {
        advance_live_codex_turn(&fx.state, &rt, &runner, gen_n, "");
        {
            let mut sessions = rt.sessions.lock().unwrap();
            let sh = sessions.get_mut(&runner).unwrap();
            (sh.turn_id, sh.turn_started, sh.turn_started_before_response) = (None, false, false);
            sh.pending_turn_start_request_id = Some(req.to_owned());
        }
        send(&json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}}));
    };
    let assert_prev = |exec: &str, carry: &str, end: bool, exit: Option<i64>, tag: &str| {
        let inner = fx.state.inner.lock().unwrap();
        let obs = &inner.test_run_observations[exec];
        let engram = &inner.sessions[inner.find_session_index(&runner).unwrap()].engram;
        let c = engram
            .carried_checks
            .iter()
            .find(|c| c.check.host_turn_ref == format!("{carry}-host-ref"))
            .unwrap();
        let marker = engram
            .running_codex_tests
            .iter()
            .any(|r| r.execution_id.as_deref() == Some(exec));
        assert_eq!(
            (
                obs.summary.ended_at.is_some(),
                obs.summary.exit_code,
                c.check.end.is_some(),
                marker
            ),
            (end, exit, end, !end),
            "{tag}"
        );
    };

    let mut cur_gen = {
        let inner = fx.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&runner).unwrap()].active_turn_generation
    };
    let mut first = Some((run0, dir0, sel0));
    let other_conflict_dir =
        test_run_display_path(&fx.runs_dir().join(format!("test-{}", Uuid::new_v4())));
    let assert_last_cmd = |want: &str| {
        let inner = fx.state.inner.lock().unwrap();
        let msgs = &inner.sessions[inner.find_session_index(&runner).unwrap()]
            .session
            .messages;
        assert!(
            matches!(
                msgs.last(),
                Some(Message::Command { command, status, .. })
                    if command == want && *status == CommandStatus::Success
            ),
            "expected last command `{want}`, got {:?}",
            msgs.last()
        );
    };
    let check_weak_locators = |leg_w: bool,
                               tag_w: &str,
                               cmd_w: &str,
                               dir_w: &FsPath,
                               exec_w: &str,
                               carry_w: &str,
                               label_w: &str| {
        let p_disp = test_run_display_path(dir_w);
        for (kind, out) in [
            ("missing RUN", "completed without RUN\n".to_owned()),
            ("results-only", format!("results: {p_disp}/results.json\n")),
            ("STARTED-only", format!("STARTED {p_disp}\n")),
            (
                "RUN+conflict results",
                format!("RUN {p_disp}\nresults: {other_conflict_dir}/results.json\n"),
            ),
        ] {
            done(leg_w, tag_w, cmd_w, 1, &out);
            assert_prev(exec_w, carry_w, false, None, &format!("{label_w} {kind}"));
            assert!(no_turn(), "{label_w} {kind} adopted stale turnId");
        }
    };
    for (idx, (leg, tagged_next, ordinary_next, cap_order)) in [
        (false, true, false, 0u8),
        (true, true, false, 0),
        (false, false, false, 0),
        (true, false, false, 0),
        (false, false, true, 1), // M1(a) cap=1: ordinary B recorded before overflow
        (true, false, true, 1),  // M1(a) cap=1 legacy wire
        (false, false, true, 2), // M1(b) cap=1: foreign fills retired before ordinary B finishes
        (true, false, true, 2),  // M1(b) cap=1 legacy wire
    ]
    .into_iter()
    .enumerate()
    {
        let prev_turn = format!("r27-turn-a-{idx}");
        let (p_run, p_dir, p_sel) = if let Some(init) = first.take() {
            init
        } else {
            let sel =
                sp::append_selected_full_selector(&fx, &sender, &runner, &format!("r27-a-{idx}"));
            cur_gen += 1;
            advance_live_codex_turn(&fx.state, &rt, &runner, cur_gen, &prev_turn);
            start(Some(&prev_turn), &fcmd(&sel));
            let (rid, dir) = mk_run(&sel);
            (rid, dir, sel)
        };
        let (p_cmd, p_exec) = (
            fcmd(&p_sel),
            sp::find_codex_observation_exec_id(&fx.state, cur_gen, call),
        );
        let (s1, a1) = sp::post_selected_registration_through_fences(
            &fx.state, &runner, &thread, call, &p_run, &p_dir, &p_sel, &rx, &mut cache, &mut batch,
        )
        .await;
        assert_eq!(s1, StatusCode::CREATED, "prev admit ({idx}): {a1}");
        let carry = format!("r27-carry-{idx}");
        sp::push_selected_carried_check(
            &fx.state,
            &runner,
            &root,
            &carry,
            call,
            &p_cmd,
            Some(p_dir.clone()),
        );

        let n_sel = (!ordinary_next).then(|| {
            sp::append_selected_full_selector(&fx, &sender, &runner, &format!("r27-b-{idx}"))
        });
        let n_cmd = n_sel
            .as_deref()
            .map(fcmd)
            .unwrap_or_else(|| "cargo test --lib".to_owned());
        let (n_turn, earlier_tag) = (
            format!("r27-turn-b-{idx}"),
            if ordinary_next {
                prev_turn.clone()
            } else {
                format!("r27-turn-b-{idx}")
            },
        );
        cur_gen += 1;
        open_prov(cur_gen, &format!("r27-prov-{idx}"));
        if cap_order > 0 {
            rt.sessions
                .lock()
                .unwrap()
                .get_mut(&runner)
                .unwrap()
                .launch_calls
                .set_retired_limit_for_test(1);
        }
        let finish_foreign = |tag_f: &str, cmd_f: &str| {
            send(&sp::codex_cmd_started(&thread, None, tag_f, &cwd, cmd_f));
            send(&sp::codex_cmd_completed(
                &thread, None, tag_f, &cwd, cmd_f, 0, "ok\n",
            ));
        };
        if cap_order == 2 {
            // M1(b): foreign entry fills cap=1 before ordinary B on `call` retires.
            finish_foreign(&format!("r33-foreign-pre-{idx}"), "echo foreign-fill");
        }
        start(tagged_next.then_some(n_turn.as_str()), &n_cmd);

        check_weak_locators(
            leg,
            &earlier_tag,
            &p_cmd,
            &p_dir,
            &p_exec,
            &carry,
            &format!("case-{idx}"),
        );

        let p_out = format!("RUN {}\n", test_run_display_path(&p_dir));
        done(leg, &earlier_tag, &p_cmd, 0, &p_out);
        assert_prev(&p_exec, &carry, true, Some(0), "exact RUN");
        assert!(no_turn());
        done(false, &earlier_tag, &p_cmd, 1, &p_out);
        done(true, &earlier_tag, &p_cmd, 1, &p_out);
        assert_prev(&p_exec, &carry, true, Some(0), "duplicate repeat");

        if let Some(n_sel) = n_sel {
            send(
                &json!({"method": "turn/started", "params": {"threadId": thread, "turn": {"id": n_turn}}}),
            );
            let n_exec = sp::find_codex_observation_exec_id(&fx.state, cur_gen, call);
            assert_ne!(n_exec, p_exec);
            assert!(has_call());
            let (n_run, n_dir) = mk_run(&n_sel);
            let (s2, a2) = sp::post_selected_registration_through_fences(
                &fx.state, &runner, &thread, call, &n_run, &n_dir, &n_sel, &rx, &mut cache,
                &mut batch,
            )
            .await;
            assert_eq!(s2, StatusCode::CREATED, "next admit ({idx}): {a2}");
            assert_eq!(a2["causalBinding"]["executionId"], n_exec);
            done(
                leg,
                &n_turn,
                &n_cmd,
                0,
                &format!("RUN {}\n", test_run_display_path(&n_dir)),
            );
            assert!(!has_call());
            assert_eq!(
                fx.state.inner.lock().unwrap().test_run_observations[&n_exec]
                    .summary
                    .exit_code,
                Some(0)
            );
        } else {
            assert!(has_call());
            send(&sp::codex_cmd_completed(
                &thread,
                None,
                call,
                &cwd,
                &n_cmd,
                0,
                "test result: ok. 1 passed; 0 failed;\n",
            ));
            assert!(!has_call());
            assert!(no_turn());
            if cap_order == 1 {
                // M1(a): foreign selected command retires after ordinary B at cap=1 (must not evict B).
                let other_sel = sp::append_selected_full_selector(
                    &fx,
                    &sender,
                    &runner,
                    &format!("r33-sel-fill-{idx}"),
                );
                finish_foreign(&format!("r33-foreign-post-{idx}"), &fcmd(&other_sel));
            }
            // Outputless & exact-RUN delayed mirrors of earlier FULL A after turnless ordinary retires must not adopt stale turnId.
            done(leg, &earlier_tag, &p_cmd, 1, "completed without RUN\n");
            assert!(
                no_turn(),
                "post-retire no-RUN mirror ({idx}) adopted stale turnId"
            );
            done(leg, &earlier_tag, &p_cmd, 1, &p_out);
            assert!(no_turn(), "post-retire mirror ({idx}) adopted stale turnId");
            assert_prev(&p_exec, &carry, true, Some(0), "post-retire mirror");
            let follow_call = format!("r30-follow-{idx}");
            send(&sp::codex_cmd_started(
                &thread,
                Some(&n_turn),
                &follow_call,
                &cwd,
                "echo ok",
            ));
            let f = if leg {
                sp::codex_legacy_completed
            } else {
                sp::codex_cmd_completed
            };
            send(&f(
                &thread,
                Some(&n_turn),
                &follow_call,
                &cwd,
                "echo ok",
                0,
                "ok\n",
            ));
            assert_last_cmd("echo ok");
        }
    }

    // Pre-first-start-of-B window: (1) retired A (missing/weak/conflict RUN + exact-RUN + duplicate),
    // (2) unretired A (exact-RUN + both-wire duplicates), and (3) authentic B controls.
    let mut last_pre_exec = String::new();
    let mut last_pre_carry = String::new();
    for (retired_a, leg_settle, label) in [(true, true, "retired"), (false, false, "unretired")] {
        let a_turn = format!("r30-pre-{label}-a");
        let a_sel = sp::append_selected_full_selector(&fx, &sender, &runner, &a_turn);
        let a_cmd = fcmd(&a_sel);
        cur_gen += 1;
        advance_live_codex_turn(&fx.state, &rt, &runner, cur_gen, &a_turn);
        start(Some(&a_turn), &a_cmd);
        let (a_run, a_dir) = mk_run(&a_sel);
        let a_exec = sp::find_codex_observation_exec_id(&fx.state, cur_gen, call);
        let (sa, aa) = sp::post_selected_registration_through_fences(
            &fx.state, &runner, &thread, call, &a_run, &a_dir, &a_sel, &rx, &mut cache, &mut batch,
        )
        .await;
        assert_eq!(sa, StatusCode::CREATED, "pre-start admit ({label}): {aa}");
        let a_carry = format!("r30-pre-carry-{label}");
        sp::push_selected_carried_check(
            &fx.state,
            &runner,
            &root,
            &a_carry,
            call,
            &a_cmd,
            Some(a_dir.clone()),
        );
        if retired_a {
            {
                let mut inner = fx.state.inner.lock().unwrap();
                let idx = inner.find_session_index(&runner).unwrap();
                inner.sessions[idx].queued_prompts.clear();
            }
            send(
                &json!({"method": "turn/completed", "params": {"threadId": thread, "turn": {"id": a_turn, "status": "completed"}}}),
            );
        }
        cur_gen += 1;
        open_prov(cur_gen, &format!("r30-prov-pre-{label}"));
        if retired_a {
            // Retired tag without exact literal RUN must neither adopt A nor settle A.
            check_weak_locators(
                false,
                &a_turn,
                &a_cmd,
                &a_dir,
                &a_exec,
                &a_carry,
                "pre-start retired",
            );
        }
        let a_out = format!("RUN {}\n", test_run_display_path(&a_dir));
        done(leg_settle, &a_turn, &a_cmd, 0, &a_out);
        assert_prev(&a_exec, &a_carry, true, Some(0), "pre-start exact RUN");
        assert!(
            no_turn(),
            "pre-start exact RUN ({label}) adopted stale turnId"
        );
        done(!leg_settle, &a_turn, &a_cmd, 1, &a_out);
        done(leg_settle, &a_turn, &a_cmd, 1, &a_out);
        assert_prev(&a_exec, &a_carry, true, Some(0), "pre-start duplicate");
        assert!(
            no_turn(),
            "pre-start duplicate ({label}) adopted stale turnId"
        );
        let (b_turn, b_call, b_cmd) = (
            format!("r30-pre-{label}-b"),
            format!("r30-pre-{label}-b-cmd"),
            format!("echo pre-{label}-b"),
        );
        send(&sp::codex_cmd_started(
            &thread,
            Some(&b_turn),
            &b_call,
            &cwd,
            &b_cmd,
        ));
        send(&sp::codex_cmd_completed(
            &thread,
            Some(&b_turn),
            &b_call,
            &cwd,
            &b_cmd,
            0,
            "ok\n",
        ));
        assert_eq!(
            rt.sessions.lock().unwrap()[&runner].turn_id.as_deref(),
            Some(b_turn.as_str())
        );
        assert_last_cmd(&b_cmd);
        last_pre_exec = a_exec;
        last_pre_carry = a_carry;
    }

    // Positive controls: authentic Turn B selected FULL without earlier RUN is not swallowed
    // (fresh key, reused key, and after a completion-without-start card on the same key).
    let auth_sel = sp::append_selected_full_selector(&fx, &sender, &runner, "r30-pre-auth-b");
    let auth_cmd = fcmd(&auth_sel);
    for (auth_turn, auth_key, expect_card, pre_card_without_start) in [
        ("r30-pre-auth-b-fresh", "r30-pre-auth-b-call", true, false),
        ("r30-pre-auth-b-reused", call, false, false),
        ("r33-auth-after-card", "r33-card-only-call", true, true),
    ] {
        cur_gen += 1;
        open_prov(cur_gen, &format!("r30-prov-{auth_turn}"));
        if pre_card_without_start {
            // Completion without item/started creates a command_messages card but no active start.
            send(&sp::codex_cmd_completed(
                &thread,
                None,
                auth_key,
                &cwd,
                "echo card-only",
                0,
                "ok\n",
            ));
            assert!(
                rt.sessions.lock().unwrap()[&runner]
                    .recorder
                    .command_messages
                    .contains_key(auth_key)
            );
        }
        send(&sp::codex_cmd_completed(
            &thread,
            Some(auth_turn),
            auth_key,
            &cwd,
            &auth_cmd,
            0,
            "completed without RUN\n",
        ));
        assert_eq!(
            rt.sessions.lock().unwrap()[&runner].turn_id.as_deref(),
            Some(auth_turn)
        );
        if expect_card {
            assert_last_cmd(&auth_cmd);
        }
    }
    assert_prev(
        &last_pre_exec,
        &last_pre_carry,
        true,
        Some(0),
        "authentic B left A intact",
    );
    drop(rx);
}
