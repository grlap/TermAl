use super::*;

fn poison_mutex<T>(mutex: &Mutex<T>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("intentional mutex poison for drop recovery test");
    }));
    assert!(result.is_err());
    assert!(mutex.is_poisoned());
}

fn drop_during_unwind<G>(guard: G) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = guard;
        panic!("intentional outer unwind while drop guard is live");
    }));
    assert!(result.is_err());
}

#[test]
fn remote_lifecycle_action_guard_drop_recovers_poisoned_mutex() {
    let in_flight = Arc::new(Mutex::new(HashSet::from([
        "remote-target".to_owned(),
        "remote-other".to_owned(),
    ])));
    poison_mutex(&in_flight);

    drop_during_unwind(RemoteLifecycleActionGuard {
        remote_id: "remote-target".to_owned(),
        in_flight: Arc::clone(&in_flight),
    });

    let remaining = in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(!remaining.contains("remote-target"));
    assert!(remaining.contains("remote-other"));
}

#[test]
fn source_read_timing_guard_drop_recovers_poisoned_mutex() {
    let timings = Arc::new(SourceReadTimings::default());
    let guard = timings.begin("git_rev_parse");
    poison_mutex(&timings.0);

    drop_during_unwind(guard);

    let state = timings
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(state.active.is_none());
    assert_eq!(state.finished.len(), 1);
    assert_eq!(state.finished[0].0, "git_rev_parse");
}

#[test]
fn pending_codex_thread_setup_guard_drop_recovers_poisoned_mutex() {
    let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
    let make_command = || CodexPromptCommand {
        active_turn_generation: 7,
        approval_policy: default_codex_approval_policy(),
        attachments: Vec::new(),
        cwd: "/tmp".to_owned(),
        model: Agent::Codex.default_model().to_owned(),
        prompt: "hello".to_owned(),
        reasoning_effort: default_codex_reasoning_effort(),
        service_tier: None,
        resume_thread_id: None,
        sandbox_mode: default_codex_sandbox_mode(),
        delivery_receipt: None,
    };
    {
        let mut map = sessions.lock().unwrap();
        let mut target = SharedCodexSessionState::default();
        target.pending_thread_setup = Some(PendingCodexThreadSetup {
            request_id: "req-1".to_owned(),
            command: make_command(),
        });
        let mut other = SharedCodexSessionState::default();
        other.pending_thread_setup = Some(PendingCodexThreadSetup {
            request_id: "req-other".to_owned(),
            command: make_command(),
        });
        map.insert("session-target".to_owned(), target);
        map.insert("session-other".to_owned(), other);
    }
    poison_mutex(&sessions.inner);

    let guard = PendingCodexThreadSetupGuard::new(&sessions, "session-target", "req-1");
    drop_during_unwind(guard);

    let map = sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        map.get("session-target")
            .unwrap()
            .pending_thread_setup
            .is_none()
    );
    assert_eq!(
        map.get("session-other")
            .unwrap()
            .pending_thread_setup
            .as_ref()
            .map(|setup| setup.request_id.as_str()),
        Some("req-other")
    );
}

#[test]
fn codex_delegation_release_ticket_drop_recovers_poisoned_mutex() {
    let release = Arc::new(CodexDelegationRelease::default());
    let (runtime, _rx, _process) = test_shared_codex_runtime("ticket-drop-poison-runtime");
    let terminal = DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: "delegation-ticket-poison".to_owned(),
        parent_session_id: "parent-1".to_owned(),
        child_session_id: "child-1".to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Completed,
        title: "Review".to_owned(),
        prompt: "Review.".to_owned(),
        cwd: "/tmp".to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: stamp_now(),
        started_at: Some(stamp_now()),
        completed_at: Some(stamp_now()),
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 0,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    };
    poison_mutex(&release.outcome);

    drop_during_unwind(CodexDelegationReleaseTicket {
        release: Arc::clone(&release),
        session_id: "child-1".to_owned(),
        thread_id: "thread-1".to_owned(),
        runtime,
        terminal,
        armed: true,
    });

    let outcome = release
        .outcome
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(matches!(
        outcome.as_ref(),
        Some(CodexReleaseOutcome::NotSent(detail))
            if detail == "terminal result commit did not publish thread cleanup"
    ));
}

#[test]
fn persist_fence_drop_recovers_poisoned_result_and_clock_mutexes() {
    let clock = EngramBudgetClock::scripted();
    let deadline = clock.now() + Duration::from_secs(60);
    let observed = Arc::new(Mutex::new(None));
    let observed_hook = Arc::clone(&observed);
    let (fence, waiter) = PersistFence::new_with_clock(
        PersistFenceTarget::Federation(serde_json::json!({})),
        deadline,
        clock.clone(),
    );
    let fence = fence.on_resolved(move |result| {
        *observed_hook.lock().unwrap() = Some(result);
    });

    poison_mutex(&waiter.completion.result);
    let EngramBudgetClock::Scripted(scripted) = &clock else {
        panic!("expected scripted budget clock");
    };
    poison_mutex(&scripted.now);

    drop_during_unwind(fence);

    let settled = waiter
        .completion
        .result
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(matches!(
        settled,
        Some(Err(PersistFenceError::WorkerStopped))
    ));
    assert!(matches!(
        observed.lock().unwrap().as_ref(),
        Some(Err(PersistFenceError::WorkerStopped))
    ));
}

#[test]
fn federation_mailbox_read_flight_drop_recovers_poisoned_mutex() {
    let intents = Mutex::new(HashMap::new());
    let owner_unkeyed = Uuid::new_v4();
    let owner_keyed = Uuid::new_v4();
    let binding = FederationMailboxBinding {
        central: FederationHostIdentity {
            host_id: Uuid::new_v4().to_string(),
            host_generation: 1,
        },
        identity: FederationSessionIdentity {
            host_id: Uuid::new_v4().to_string(),
            session_id: "session-1".to_owned(),
            creation_id: Uuid::new_v4().to_string(),
        },
        placement_generation: 1,
    };
    {
        let mut map = intents.lock().unwrap();
        map.insert(
            "slot-unkeyed".to_owned(),
            FederationMailboxClientRead {
                binding: binding.clone(),
                input: "input-1".to_owned(),
                key: None,
                accepted: std::time::Instant::now(),
                in_flight: true,
                owner: owner_unkeyed,
            },
        );
        map.insert(
            "slot-keyed".to_owned(),
            FederationMailboxClientRead {
                binding,
                input: "input-2".to_owned(),
                key: Some("read-key-1".to_owned()),
                accepted: std::time::Instant::now(),
                in_flight: true,
                owner: owner_keyed,
            },
        );
    }
    poison_mutex(&intents);

    drop_during_unwind(FederationMailboxReadFlight {
        intents: &intents,
        slot: "slot-unkeyed".to_owned(),
        owner: owner_unkeyed,
    });
    drop_during_unwind(FederationMailboxReadFlight {
        intents: &intents,
        slot: "slot-keyed".to_owned(),
        owner: owner_keyed,
    });

    let map = intents
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(!map.contains_key("slot-unkeyed"));
    let keyed = map.get("slot-keyed").expect("keyed intent should remain");
    assert!(!keyed.in_flight);
    assert_eq!(keyed.key.as_deref(), Some("read-key-1"));
}

#[test]
fn state_broadcast_worker_drop_recovers_poisoned_mutexes() {
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    let worker = StateBroadcastWorker {
        mailbox: Arc::clone(&mailbox),
        handle: Mutex::new(None),
    };
    poison_mutex(&mailbox.pending);
    poison_mutex(&worker.handle);

    drop_during_unwind(worker);

    let pending = mailbox
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(pending.closing);
}

#[test]
fn engram_runtime_observation_install_drop_recovers_poisoned_mutex() {
    let lifetime = Arc::new(EngramRuntimeObservationLifetime::default());
    *lifetime.installs.lock().unwrap() = 1;
    poison_mutex(&lifetime.installs);

    drop_during_unwind(EngramRuntimeObservationInstall {
        lifetime: Arc::clone(&lifetime),
    });
    assert_eq!(
        *lifetime
            .installs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        0
    );

    // Dropping again when a poisoned counter is already zero must saturate
    // rather than panic with integer underflow during unwind.
    drop_during_unwind(EngramRuntimeObservationInstall {
        lifetime: Arc::clone(&lifetime),
    });
    assert_eq!(
        *lifetime
            .installs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        0
    );
}

#[test]
fn acceptance_source_file_lease_drop_recovers_poisoned_mutex() {
    let root = TestTempRoot::create("termal-drop-poisoned-lease");
    let path = root.path().join("source.json");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .expect("create lease test file");
    let lease = AcceptanceSourceFileLease {
        path: path.clone(),
        file: Mutex::new(Some(file)),
        terminal: AtomicBool::new(true),
    };
    poison_mutex(&lease.file);

    drop_during_unwind(lease);

    assert!(!path.exists(), "terminal lease drop should remove its file");
}

#[test]
fn engram_control_process_drop_recovers_poisoned_process_tree_mutex() {
    struct LiveChildCleanupGuard {
        process: Arc<SharedChild>,
        input: Option<std::process::ChildStdin>,
    }

    impl Drop for LiveChildCleanupGuard {
        fn drop(&mut self) {
            drop(self.input.take());
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    let mut command = if cfg!(windows) {
        let mut command = crate::host::command::Command::new("cmd");
        command.args(["/D", "/C", "set /p fixture_blocked="]);
        command
    } else {
        let mut command = crate::host::command::Command::new("sh");
        command.args(["-c", "read fixture_blocked"]);
        command
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_terminal_process_tree(&mut command);
    let mut child = command.spawn().expect("spawn control fixture child");
    let input = child.stdin.take().expect("control fixture stdin");
    let process = Arc::new(SharedChild::new(child).expect("wrap control fixture child"));
    let guard = LiveChildCleanupGuard {
        process: Arc::clone(&process),
        input: Some(input),
    };
    let process_tree =
        Arc::new(EngramProcessTree::attach(&process).expect("attach live control process tree"));
    process_tree
        .resume_after_attach(&process)
        .expect("resume control fixture child");
    assert!(
        process
            .try_wait()
            .expect("poll live control fixture child")
            .is_none(),
        "control fixture child must stay live and unreaped while stdin remains open"
    );
    assert!(process_tree.terminated.lock().unwrap().is_none());
    poison_mutex(&process_tree.terminated);

    let (requests_tx, requests_rx) = mpsc::channel();
    let control = EngramControlProcess {
        config: EngramConnectionConfig {
            binary_path: PathBuf::from("engram"),
            project_file: PathBuf::from("/repo/.engram-project"),
            home: PathBuf::from("/home"),
            project_root: PathBuf::from("/repo"),
            actor_id: "termal-fixture".to_owned(),
            actor_context: None,
            session_id: "session-drop-poison".to_owned(),
        },
        process: Arc::clone(&process),
        process_tree: Arc::clone(&process_tree),
        stderr: Default::default(),
        requests: requests_tx,
        worker_finished: Arc::new(AtomicBool::new(false)),
        retiring: AtomicBool::new(false),
        cleanup_finished: Arc::new(AtomicBool::new(false)),
        cleanup_failure: Arc::new(Mutex::new(None)),
    };

    drop_during_unwind(control);

    let wake = requests_rx
        .try_recv()
        .expect("drop should enqueue shutdown wake before terminating");
    assert!(wake.request.is_none());
    let signal = *process_tree
        .terminated
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        matches!(signal, Some(TerminalGroupSignal::Delivered)),
        "drop should recover poisoned mutex and deliver termination signal before emergency cleanup, got {signal:?}"
    );
    phase_sync::process_exit(&process, "reap dropped Engram control fixture child");
    assert!(process_tree.confirmed_after_reap());
    drop(guard);
}

#[test]
fn state_broadcast_mailbox_publish_drop_recovers_poisoned_mutex() {
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    poison_mutex(&mailbox.pending);

    struct PublishOnDrop {
        mailbox: Arc<StateBroadcastMailbox>,
    }
    impl Drop for PublishOnDrop {
        fn drop(&mut self) {
            assert!(!self.mailbox.is_stopped());
            self.mailbox.publish_delta(DeltaEvent::TestRunRemoved {
                revision: 1,
                run_id: "run-1".to_owned(),
            });
        }
    }

    drop_during_unwind(PublishOnDrop {
        mailbox: Arc::clone(&mailbox),
    });

    assert!(matches!(
        mailbox.recv_next(),
        StateBroadcastWork::Delta(DeltaEvent::TestRunRemoved { revision: 1, ref run_id })
            if run_id == "run-1"
    ));
}
