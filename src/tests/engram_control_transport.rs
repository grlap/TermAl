//! Real-process coverage of `ProcessEngramControlTransport`: the control
//! fixture's spawn/EOF/timeout/kill/respawn lifecycle, whole-process-tree
//! termination on timeout, EOF, explicit shutdown and idle reap, and the
//! ordinary work-service requests over a live child.
//!
//! Owns the descendant readiness/probe fixture that proves tree termination.
//! The doctor deadline tests in `engram_host_adapter.rs` borrow
//! `prepare_engram_control_process_tree_fixture` and
//! `assert_engram_control_descendant_was_terminated` until the doctor suite
//! is extracted. Does not own the one-shot work-binding reader test
//! (`real_process_work_binding_reader_reads_the_held_claims`, tm-81vf),
//! the live-store e2e, or `real_engram_control_fixture_path`, which stays in
//! the parent because the readiness and compaction suites import it.
//! Split out of `src/tests/engram_host_adapter.rs` as a pure code move
//! (tm-tg1g).

#[cfg(windows)]
use super::super::phase_sync::TEST_FIXTURE_TREE_PIDS_ENV;
use super::*;

#[test]
fn real_process_named_root_reclamation_startup_budget_keeps_unsent_process() {
    let temp_root = TestTempRoot::create("engram-control-startup-budget");
    let project_file = temp_root.path().join(".engram-project");
    fs::write(&project_file, "fixture-ok\n").unwrap();
    let connection = EngramConnectionConfig {
        binary_path: real_engram_control_fixture_path(),
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: "engram-fixture-startup-budget".to_owned(),
    };
    let transport = real_process_fixture_transport(temp_root.path());
    let expired = EngramControlRequest::WorkSessionRead {};
    // A positive admission can expire during startup. A nanosecond is shorter
    // than process creation, so this preserves the post-startup unsent branch
    // without a real timeout wait. Zero is refused before startup separately.
    let error = transport
        .request(&connection, &expired, Duration::from_nanos(1))
        .unwrap_err();
    assert_eq!(error.kind, EngramTransportErrorKind::Deadline);
    assert!(
        error
            .message
            .contains("budget exhausted during process startup")
    );
    // The request was never handed to the worker: it is proven unsent, not
    // an unknown outcome, and keeps its deadline kind for circuit accounting.
    assert!(error.request_never_sent);
    assert!(!error.process_never_started);
    assert!(error.counts_for_circuit_breaker());
    let cause = EngramCausalFailure::request(&error, &expired);
    assert_eq!(
        cause.remote_application,
        EngramRemoteApplication::NotStarted
    );
    let prepared = transport
        .processes
        .lock()
        .unwrap()
        .get(&connection.session_id)
        .cloned()
        .flatten()
        .expect("an unsent request must leave the prepared process available to a later pass");
    assert_control_deadline_child_state(&transport, &connection, &error, &prepared);
    // A fresh budget reuses the prepared process and completes an ordinary read.
    let read = transport
        .request(
            &connection,
            &EngramControlRequest::WorkSessionRead {},
            DEADLOCK_GUARD,
        )
        .expect("the retained prepared process must serve the later read");
    assert_eq!(read, json!({"binding": null}));
    assert!(Arc::ptr_eq(
        &prepared,
        &transport.process_for(&connection).unwrap()
    ));
    transport.shutdown_session(&connection.session_id);
}

fn unsent_boundary_connection(
    temp_root: &TestTempRoot,
    binary_path: PathBuf,
    session_id: &str,
) -> EngramConnectionConfig {
    let project_file = temp_root.path().join(".engram-project");
    EngramConnectionConfig {
        binary_path,
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: session_id.to_owned(),
    }
}

fn unsent_boundary_request(work_id: String, run_id: &str) -> EngramControlRequest {
    EngramControlRequest::AcceptanceBindingRead {
        work_id,
        expected_work_revision: 1,
        run_id: run_id.to_owned(),
        after: None,
    }
}

#[test]
fn zero_control_admission_preserves_cold_and_live_process_ownership_and_sends_no_frame() {
    for live in [false, true] {
        let temp_root = TestTempRoot::create("engram-control-zero-admission");
        fs::write(temp_root.path().join(".engram-project"), "fixture-ok\n").unwrap();
        let frames = temp_root.path().join("control-frames.jsonl");
        fs::write(&frames, "").unwrap();
        let connection = unsent_boundary_connection(
            &temp_root,
            real_engram_control_fixture_path(),
            "engram-fixture-zero-admission",
        );
        let transport = real_process_fixture_transport(temp_root.path());
        let read = EngramControlRequest::WorkSessionRead {};
        if live {
            assert_eq!(
                transport
                    .request(&connection, &read, DEADLOCK_GUARD)
                    .unwrap(),
                json!({"binding": null})
            );
        }
        let generations = transport.generations.lock().unwrap().clone();
        let prepared = transport
            .processes
            .lock()
            .unwrap()
            .get(&connection.session_id)
            .cloned()
            .flatten();
        let frames_before = fs::read(&frames).unwrap();
        for changed_config in [false, true] {
            let mut refused_connection = connection.clone();
            if changed_config {
                refused_connection.binary_path =
                    temp_root.path().join("must-not-start-a-successor");
            }
            // Encoding an oversized frame must also come after admission.
            for request in [
                &read,
                &unsent_boundary_request(
                    "x".repeat(ENGRAM_CONTROL_MAX_FRAME_BYTES + 1),
                    "zero-oversize",
                ),
            ] {
                let error = transport
                    .request(&refused_connection, request, Duration::ZERO)
                    .unwrap_err();
                assert_eq!(error.kind, EngramTransportErrorKind::Deadline);
                assert!(
                    error.process_never_started && error.request_never_sent,
                    "{error:?}"
                );
                assert!(error.control_process.is_none());
                assert_eq!(
                    EngramCausalFailure::request(&error, request).remote_application,
                    EngramRemoteApplication::NotStarted
                );
            }
        }
        assert_eq!(*transport.generations.lock().unwrap(), generations);
        let after = transport
            .processes
            .lock()
            .unwrap()
            .get(&connection.session_id)
            .cloned()
            .flatten();
        match (&prepared, &after) {
            (None, None) => assert!(transport.processes.lock().unwrap().is_empty()),
            (Some(before), Some(after)) => {
                assert!(Arc::ptr_eq(before, after));
                assert!(!after.retiring.load(Ordering::Acquire));
                assert!(!after.worker_finished.load(Ordering::Acquire));
            }
            _ => panic!("zero admission changed process ownership"),
        }
        assert_eq!(fs::read(&frames).unwrap(), frames_before);
        // This successful round-trip follows any queued frames on the same
        // worker, so the final log check also detects a delayed stray send.
        assert_eq!(
            transport
                .request(&connection, &read, DEADLOCK_GUARD)
                .unwrap(),
            json!({"binding": null})
        );
        let count = fs::read_to_string(&frames).unwrap().lines().count();
        transport.shutdown_session(&connection.session_id);
        assert_eq!(count, if live { 2 } else { 1 });
    }
}

#[test]
fn zero_adapter_admission_does_not_consult_transport_or_capability_generation() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    struct UnusedTransport;
    impl EngramControlTransport for UnusedTransport {
        fn request(
            &self,
            _: &EngramConnectionConfig,
            _: &EngramControlRequest,
            _: Duration,
        ) -> std::result::Result<Value, EngramTransportError> {
            panic!("zero admission must not reach the transport")
        }
        fn connection_generation(&self, _: &str) -> Option<u64> {
            panic!("zero admission must not consult the generation")
        }
        fn shutdown_session(&self, _: &str) {}
    }
    let temp_root = TestTempRoot::create("engram-adapter-zero-admission");
    let connection = unsent_boundary_connection(
        &temp_root,
        temp_root.path().join("must-not-launch"),
        "zero-adapter",
    );
    let adapter = EngramHostAdapter {
        host_workdir: temp_root.path().to_path_buf(),
        transport: Arc::new(UnusedTransport),
        capabilities: Arc::default(),
    };
    let error = adapter
        .request(
            &connection,
            &EngramControlRequest::WorkSessionRead {},
            Duration::ZERO,
        )
        .unwrap_err();
    assert_eq!(error.kind, EngramTransportErrorKind::Deadline);
    assert!(error.process_never_started && error.request_never_sent);
    assert_eq!(
        error.causal_failure.unwrap().remote_application,
        EngramRemoteApplication::NotStarted
    );
}

/// An oversize request is refused before any process is consulted, so no
/// byte of it can have reached Engram.
#[test]
fn an_oversize_request_frame_is_proven_unsent_and_starts_no_process() {
    let temp_root = TestTempRoot::create("engram-control-oversize-unsent");
    fs::write(temp_root.path().join(".engram-project"), "fixture-ok\n").unwrap();
    let connection = unsent_boundary_connection(
        &temp_root,
        real_engram_control_fixture_path(),
        "engram-fixture-oversize",
    );
    let transport = real_process_fixture_transport(temp_root.path());
    let oversize = unsent_boundary_request(
        "x".repeat(ENGRAM_CONTROL_MAX_FRAME_BYTES + 1),
        "oversize-read",
    );

    let error = transport
        .request(&connection, &oversize, DEADLOCK_GUARD)
        .expect_err("an oversize frame must be refused");

    assert_eq!(error.kind, EngramTransportErrorKind::Protocol);
    assert!(error.message.contains("exceeds the maximum control frame"));
    assert!(error.request_never_sent);
    // Still a protocol failure for the session's disable rule.
    assert!(error.disables_session());
    assert_eq!(
        EngramCausalFailure::request(&error, &oversize).remote_application,
        EngramRemoteApplication::NotStarted
    );
    assert!(
        transport.processes.lock().unwrap().is_empty(),
        "no control process may be started for a frame that cannot be sent"
    );
}

/// A control process whose startup handshake fails was only read from, so
/// it never received the request. The fixture starts and prints its own
/// ready line, which this transport does not expect: the failure is in
/// `process_for`, after the process ran, on every platform.
#[test]
fn a_startup_handshake_failure_is_proven_unsent() {
    let temp_root = TestTempRoot::create("engram-control-handshake-unsent");
    fs::write(temp_root.path().join(".engram-project"), "fixture-ok\n").unwrap();
    let connection = unsent_boundary_connection(
        &temp_root,
        real_engram_control_fixture_path(),
        "engram-fixture-handshake-unsent",
    );
    let transport = ProcessEngramControlTransport::with_startup_handshake(
        temp_root.path().to_path_buf(),
        "a-ready-line-the-fixture-never-prints",
        DEADLOCK_GUARD,
    );
    let request = EngramControlRequest::WorkSessionRead {};

    let error = transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect_err("a mismatched startup handshake must fail");

    assert!(error.request_never_sent, "{error}");
    assert!(
        !error.process_never_started,
        "the process did start: {error}"
    );
    let cause = EngramCausalFailure::request(&error, &request);
    assert_eq!(
        cause.remote_application,
        EngramRemoteApplication::NotStarted
    );
    assert!(transport.processes.lock().unwrap().is_empty());
}

/// Host-local cancellation is distinct from a failed transport invocation.
/// Proven-unsent transport errors retain circuit/protocol accounting and the
/// serialized diagnostic preserves that fact for ordinary work services.
#[test]
fn only_a_host_stopped_request_skips_transport_accounting() {
    let mut host_stopped = EngramTransportError::deadline("read preparation expired");
    host_stopped.causal_failure = Some(EngramCausalFailure::local(
        &host_stopped,
        "work_session_read",
        "before transport",
    ));
    assert!(host_stopped.stopped_before_transport());
    for transport_unsent in [
        EngramTransportError::transport("worker gone").request_never_sent(),
        EngramTransportError::deadline("budget exhausted during process startup")
            .request_never_sent(),
        EngramTransportError::protocol("oversize frame").request_never_sent(),
    ] {
        let cause = EngramCausalFailure::error(&transport_unsent, "work_session_read", None, &[]);
        assert_eq!(
            cause.remote_application,
            EngramRemoteApplication::NotStarted
        );
        assert!(cause.transport_unsent);
        let restored: EngramCausalFailure =
            serde_json::from_value(serde_json::to_value(&cause).unwrap()).unwrap();
        assert_eq!(restored, cause);
        let mut error = transport_unsent;
        error.causal_failure = Some(cause);
        assert!(!error.stopped_before_transport());
        assert!(error.counts_for_circuit_breaker() || error.disables_session());
    }
    let possibly_sent = EngramTransportError::deadline("call exceeded");
    assert!(!possibly_sent.stopped_before_transport());
    let spawn = EngramTransportError::spawn_failed("missing binary");
    let cause = EngramCausalFailure::error(&spawn, "work_session_read", None, &[]);
    assert_eq!(
        cause.remote_application,
        EngramRemoteApplication::NotStarted
    );
    assert!(spawn.process_never_started);
    assert!(!cause.transport_unsent);
}

/// The boundary of "proven unsent": once the request frame has been handed
/// to the control worker, a later deadline or early exit may follow a
/// partial or complete write, so the outcome stays unknown.
#[test]
fn a_failure_after_the_request_frame_is_handed_to_the_worker_stays_possibly_sent() {
    let temp_root = TestTempRoot::create("engram-control-sent-boundary");
    let project_file = temp_root.path().join(".engram-project");
    let connection = unsent_boundary_connection(
        &temp_root,
        real_engram_control_fixture_path(),
        "engram-fixture-sent-boundary",
    );
    let transport = real_process_fixture_transport(temp_root.path());
    let request = EngramControlRequest::WorkSessionRead {};

    // The hang fixture reads the frame and never replies. The process is
    // started first, and the budget is long enough that encoding and the
    // registry lookup cannot run it out before the hand-off on a loaded host:
    // the deadline this asserts is the one after the hand-off.
    fs::write(&project_file, "fixture-hang\n").unwrap();
    transport
        .process_for(&connection)
        .expect("the hang fixture should start before the request");
    let deadline = transport
        .request(&connection, &request, Duration::from_secs(2))
        .expect_err("the hang fixture must hit the deadline");
    assert_eq!(deadline.kind, EngramTransportErrorKind::Deadline);
    assert!(
        deadline.message.contains("control call exceeded"),
        "the post-hand-off deadline, not the startup budget: {deadline}"
    );
    assert!(!deadline.request_never_sent);
    assert!(!deadline.process_never_started);
    assert_eq!(
        EngramCausalFailure::request(&deadline, &request).remote_application,
        EngramRemoteApplication::Unknown
    );

    // The EOF fixture ends the exchange without a reply.
    fs::write(&project_file, "fixture-eof\n").unwrap();
    let eof = transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect_err("the EOF fixture must fail");
    assert_eq!(eof.kind, EngramTransportErrorKind::Transport);
    assert!(!eof.request_never_sent);
    assert!(!eof.process_never_started);
    assert_eq!(
        EngramCausalFailure::request(&eof, &request).remote_application,
        EngramRemoteApplication::Unknown
    );
    transport.shutdown_session(&connection.session_id);
}

fn assert_control_deadline_child_state(
    transport: &ProcessEngramControlTransport,
    connection: &EngramConnectionConfig,
    error: &EngramTransportError,
    child: &Arc<EngramControlProcess>,
) {
    assert_eq!(error.kind, EngramTransportErrorKind::Deadline, "{error:?}");
    if error.request_never_sent {
        assert!(
            error
                .message
                .contains("budget exhausted during process startup"),
            "unsent deadline must identify admission exhaustion: {error:?}"
        );
        assert!(!child.retiring.load(Ordering::Acquire), "{error:?}");
        assert!(!child.cleanup_finished.load(Ordering::Acquire), "{error:?}");
        assert!(child.process.try_wait().unwrap().is_none(), "{error:?}");
        let registered = transport
            .processes
            .lock()
            .unwrap()
            .get(&connection.session_id)
            .cloned()
            .flatten()
            .expect("unsent deadline must retain the ready child");
        assert!(Arc::ptr_eq(child, &registered), "{error:?}");
    } else {
        assert!(
            child.retiring.load(Ordering::Acquire),
            "sent deadline must request termination: {error:?}"
        );
        assert_eq!(
            error.control_process.as_ref().map(|process| process.pid),
            Some(child.process.id()),
            "sent deadline must name the exact retiring child: {error:?}"
        );
    }
}

#[test]
fn real_process_fixture_covers_spawn_eof_timeout_kill_and_respawn() {
    let temp_root = TestTempRoot::create("engram-control-fixture");
    let project_file = temp_root.path().join(".engram-project");
    fs::write(&project_file, "fixture-ok\n").expect("fixture mode should write");
    let binary_path = real_engram_control_fixture_path();
    let connection = EngramConnectionConfig {
        binary_path,
        project_file: project_file.clone(),
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: "engram-fixture-session".to_owned(),
    };
    let request = EngramControlRequest::WorkSessionRead {};
    let transport = real_process_fixture_transport(temp_root.path());

    let first = transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect("fixture process should spawn and reply");
    assert_eq!(first, json!({"binding": null}));
    transport.shutdown_session(&connection.session_id);

    fs::write(&project_file, "fixture-eof\n").expect("EOF mode should write");
    let eof = transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect_err("fixture EOF should be a transport error");
    assert_eq!(eof.kind, EngramTransportErrorKind::Transport);

    fs::write(&project_file, "fixture-malformed\n").expect("malformed mode should write");
    let malformed = transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect_err("malformed fixture output should be a protocol error");
    assert_eq!(malformed.kind, EngramTransportErrorKind::Protocol);

    fs::write(&project_file, "fixture-hang\n").expect("hang mode should write");
    // Acquire the startup handshake before the deliberate deadline. Keep the
    // exact child handle so the assertion proves termination, not just a reply.
    let hung_process = transport
        .process_for(&connection)
        .expect("hang phase should be ready");
    let hung_pid = hung_process.process.id();
    let deadline_started = std::time::Instant::now();
    let timeout = transport
        .request(&connection, &request, Duration::from_millis(100))
        .expect_err("fixture hang should hit the deadline");
    let retiring_at_deadline = hung_process.retiring.load(Ordering::Acquire);
    let cleanup_at_deadline = hung_process.cleanup_finished.load(Ordering::Acquire);
    let child_status_at_deadline = hung_process.process.try_wait();
    eprintln!(
        "control lifecycle deadline: elapsed={:?}, pid={hung_pid}, error={timeout:?}, retiring={retiring_at_deadline}, cleanup_finished={cleanup_at_deadline}, child_status={child_status_at_deadline:?}",
        deadline_started.elapsed()
    );
    assert_control_deadline_child_state(&transport, &connection, &timeout, &hung_process);
    if timeout.request_never_sent {
        // Scheduling can exhaust even a ready child's admission budget. That
        // is a retained-child outcome, not a timeout-induced termination.
        // Explicitly retire it to keep the cleanup/respawn proof in this case.
        hung_process
            .request_termination()
            .expect("retained child should retire");
    }

    fs::write(&project_file, "fixture-ok\n").expect("ok mode should write");
    let respawned = transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect("retiring the old process must allow a clean respawn");
    assert_eq!(respawned, json!({"binding": null}));
    // Retirement only requests termination. Successor admission waits for the
    // existing worker to reap the exact old child and confirm cleanup.
    assert!(
        hung_process.cleanup_finished.load(Ordering::Acquire),
        "successor must wait for cleanup of child {hung_pid}"
    );
    assert!(
        hung_process
            .process
            .try_wait()
            .expect("old child status should be readable after successor admission")
            .is_some(),
        "successor admission must follow reap of child {hung_pid}: error={timeout:?}, cleanup_at_deadline={cleanup_at_deadline}"
    );
    assert_ne!(
        transport.process_for(&connection).unwrap().process.id(),
        hung_pid,
        "respawn must use a new process"
    );
    transport.shutdown_session(&connection.session_id);
}

/// A control process that ends mid-request is named in the error by its pid,
/// with the exit state observed when the failure was seen, never inferred.
#[test]
fn real_process_eof_reports_the_control_process_identity_and_exit_state() {
    let temp_root = TestTempRoot::create("engram-control-fixture-evidence");
    let project_file = temp_root.path().join(".engram-project");
    fs::write(&project_file, "fixture-eof\n").expect("EOF mode should write");
    let connection = EngramConnectionConfig {
        binary_path: real_engram_control_fixture_path(),
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: "engram-fixture-evidence".to_owned(),
    };
    let transport = real_process_fixture_transport(temp_root.path());
    let pid = transport
        .process_for(&connection)
        .expect("the fixture should complete its startup handshake")
        .process
        .id();
    let _reap = ReapControlSessionOnDrop {
        transport: &transport,
        session_id: &connection.session_id,
    };
    let eof = transport
        .request(
            &connection,
            &engram_control_process_tree_request("evidence"),
            DEADLOCK_GUARD,
        )
        .expect_err("fixture EOF should be a transport error");
    assert_eq!(eof.kind, EngramTransportErrorKind::Transport);
    let cause = serde_json::to_value(EngramCausalFailure::error(
        &eof,
        "work_session_read",
        None,
        &[],
    ))
    .unwrap();
    assert_eq!(cause["controlProcess"]["identity"], format!("pid {pid}"));
    let exit = cause["controlProcess"]["exitState"]
        .as_str()
        .expect("an observed exit state");
    assert!(
        exit.starts_with("exited: ") || exit == "running when the failure was seen",
        "the exit state is what was observed: {exit}"
    );
}

/// A call that misses its deadline names the control process it waited on,
/// seen still running before the host terminated it.
#[test]
fn real_process_deadline_reports_the_running_control_process() {
    let temp_root = TestTempRoot::create("engram-control-fixture-deadline-evidence");
    let project_file = temp_root.path().join(".engram-project");
    fs::write(&project_file, "fixture-stderr-hang\n").expect("hang mode should write");
    let connection = EngramConnectionConfig {
        binary_path: real_engram_control_fixture_path(),
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: "engram-fixture-deadline-evidence".to_owned(),
    };
    let transport = real_process_fixture_transport(temp_root.path());
    let pid = transport
        .process_for(&connection)
        .expect("the fixture should complete its startup handshake")
        .process
        .id();
    let _reap = ReapControlSessionOnDrop {
        transport: &transport,
        session_id: &connection.session_id,
    };
    let timeout = transport
        .request(
            &connection,
            &engram_control_process_tree_request("deadline-evidence"),
            Duration::from_millis(100),
        )
        .expect_err("the hung fixture should hit the deadline");
    assert_eq!(timeout.kind, EngramTransportErrorKind::Deadline);
    assert!(
        timeout.message.contains("control call exceeded"),
        "{timeout:?}"
    );
    assert!(!timeout.request_never_sent);
    assert!(
        timeout.message.contains("stderr class=panic"),
        "{timeout:?}"
    );
    assert!(
        timeout.message.contains("retainedBytes=4096"),
        "{timeout:?}"
    );
    assert!(timeout.message.contains("truncated=true"), "{timeout:?}");
    assert!(timeout.message.contains("complete=false"), "{timeout:?}");
    for private in ["PRIVATE_PATH", "PRIVATE_TOKEN", "PRIVATE_REQUEST"] {
        assert!(!format!("{timeout:?}").contains(private));
    }
    let cause = serde_json::to_value(EngramCausalFailure::error(
        &timeout,
        "work_session_read",
        None,
        &[],
    ))
    .unwrap();
    assert_eq!(
        cause["controlProcess"],
        json!({"identity": format!("pid {pid}"), "exitState": "running when the failure was seen"})
    );
    assert!(cause.to_string().contains("stderr class=panic"));
    for private in ["PRIVATE_PATH", "PRIVATE_TOKEN", "PRIVATE_REQUEST"] {
        assert!(!cause.to_string().contains(private));
    }
}

#[test]
fn real_process_timeout_kills_the_entire_control_process_tree() {
    let temp_root = TestTempRoot::create("engram-control-process-tree-timeout");
    let (project_file, ready) =
        prepare_engram_control_process_tree_fixture(&temp_root, "fixture-tree-hang");

    let connection = EngramConnectionConfig {
        binary_path: real_engram_control_fixture_path(),
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: "engram-fixture-process-tree".to_owned(),
    };
    let request = EngramControlRequest::WorkSessionRead {};
    let transport = Arc::new(real_process_fixture_transport(temp_root.path()));
    transport
        .process_for(&connection)
        .expect("tree startup should complete before the request deadline");
    let descendant = ready.wait();
    let request_transport = transport.clone();
    let request_connection = connection.clone();
    let request_handle = std::thread::spawn(move || {
        request_transport.request(&request_connection, &request, Duration::from_secs(5))
    });

    let timeout = request_handle
        .join()
        .expect("request thread should not panic")
        .expect_err("fixture tree should hit the request deadline");
    assert_eq!(timeout.kind, EngramTransportErrorKind::Deadline);

    assert_engram_control_descendant_was_terminated(&descendant, "a timed-out request");
    transport.shutdown_session(&connection.session_id);
}

#[test]
fn real_process_eof_kills_the_entire_control_process_tree() {
    let temp_root = TestTempRoot::create("engram-control-process-tree-eof");
    let (project_file, ready) =
        prepare_engram_control_process_tree_fixture(&temp_root, "fixture-tree-eof");
    let connection = engram_control_process_tree_connection(&temp_root, project_file, "eof");
    let transport = Arc::new(real_process_fixture_transport(temp_root.path()));
    let original = transport
        .process_for(&connection)
        .expect("tree startup should complete before EOF");
    let _reap = ReapControlSessionOnDrop {
        transport: &transport,
        session_id: &connection.session_id,
    };
    let original_pid = original.process.id();
    let descendant = ready.wait();
    let request_transport = transport.clone();
    let request_connection = connection.clone();
    let request_handle = std::thread::spawn(move || {
        request_transport.request(
            &request_connection,
            &engram_control_process_tree_request("eof"),
            DEADLOCK_GUARD,
        )
    });

    let error = request_handle
        .join()
        .expect("request thread should not panic")
        .expect_err("fixture EOF should fail the request");
    assert_eq!(error.kind, EngramTransportErrorKind::Transport);
    let observed = error
        .control_process
        .as_ref()
        .expect("EOF retains its observed child");
    assert_eq!(
        observed.pid, original_pid,
        "the failed child, not a replacement or descendant"
    );
    let cause = EngramCausalFailure::request(&error, &engram_control_process_tree_request("eof"));
    assert_eq!(
        cause.control_process.identity,
        format!("pid {original_pid}")
    );
    assert_eq!(cause.control_process.exit_state, observed.exit_state);
    assert_engram_control_descendant_was_terminated(&descendant, "control EOF");
}

#[test]
fn real_process_shutdown_kills_the_entire_control_process_tree() {
    let temp_root = TestTempRoot::create("engram-control-process-tree-shutdown");
    let (project_file, ready) =
        prepare_engram_control_process_tree_fixture(&temp_root, "fixture-tree-reply");
    let connection = engram_control_process_tree_connection(&temp_root, project_file, "shutdown");
    let transport = real_process_fixture_transport(temp_root.path());

    transport
        .request(
            &connection,
            &engram_control_process_tree_request("shutdown"),
            DEADLOCK_GUARD,
        )
        .expect("fixture should reply before explicit shutdown");
    let descendant = ready.wait();
    transport.shutdown_session(&connection.session_id);
    assert_engram_control_descendant_was_terminated(&descendant, "explicit shutdown");
}

#[test]
fn real_process_bounded_reset_shutdown_uses_the_existing_reaping_worker() {
    let temp_root = TestTempRoot::create("engram-control-bounded-shutdown");
    let (project_file, ready) =
        prepare_engram_control_process_tree_fixture(&temp_root, "fixture-tree-reply");
    let connection =
        engram_control_process_tree_connection(&temp_root, project_file, "bounded-shutdown");
    let transport = real_process_fixture_transport(temp_root.path());
    transport
        .request(
            &connection,
            &engram_control_process_tree_request("bounded-shutdown"),
            DEADLOCK_GUARD,
        )
        .unwrap();
    let descendant = ready.wait();
    let clock = EngramBudgetClock::Real;
    transport
        .shutdown_session_until(
            &connection.session_id,
            &clock,
            clock.now() + ENGRAM_CONTROL_SETTLE_TIMEOUT,
        )
        .unwrap();
    assert!(transport.processes.lock().unwrap().is_empty());
    assert_engram_control_descendant_was_terminated(&descendant, "bounded reset shutdown");
}

#[test]
fn real_process_concurrent_cold_start_reserves_one_child_and_keeps_other_sessions_available() {
    let temp_root = TestTempRoot::create("engram-control-concurrent-start");
    fs::write(temp_root.path().join(".engram-project"), "fixture-ok\n").unwrap();
    let connection = unsent_boundary_connection(
        &temp_root,
        real_engram_control_fixture_path(),
        "concurrent-start",
    );
    let transport = real_process_fixture_transport(temp_root.path());
    let (entered_tx, entered) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::channel();
    *transport.start_gate.lock().unwrap() = Some((entered_tx, release_rx));
    let first = std::thread::scope(|scope| {
        let first = scope.spawn(|| transport.process_for(&connection));
        entered.recv_timeout(DEADLOCK_GUARD).unwrap();
        let observed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let competing = transport.process_for_until(&connection, std::time::Instant::now());
            let error = competing
                .err()
                .expect("the second caller must not spawn a losing child");
            assert_eq!(error.code.as_deref(), Some("control_start_pending"));
            assert!(error.request_never_sent);
            assert!(!error.process_never_started);
            assert!(transport.processes.lock().unwrap()[&connection.session_id].is_none());
            let clock = EngramBudgetClock::Real;
            let stop =
                transport.shutdown_session_until(&connection.session_id, &clock, clock.now());
            assert_eq!(
                stop.unwrap_err().code.as_deref(),
                Some("control_start_pending")
            );
            assert!(
                transport
                    .processes
                    .lock()
                    .unwrap()
                    .contains_key(&connection.session_id)
            );
            let mut other = connection.clone();
            other.session_id = "independent-start".to_owned();
            let independent = transport.process_for(&other).unwrap();
            assert!(independent.process.try_wait().unwrap().is_none());
            transport.shutdown_session(&other.session_id);
        }));
        drop(release);
        let first = first.join().unwrap().unwrap();
        observed.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        first
    });
    assert!(Arc::ptr_eq(
        &first,
        &transport.process_for(&connection).unwrap()
    ));
    assert_eq!(transport.processes.lock().unwrap().len(), 1);
    transport.shutdown_session(&connection.session_id);
    assert!(first.process.try_wait().unwrap().is_some());
}

#[test]
fn real_process_reset_cleanup_deadline_retains_the_exact_child_and_refuses_a_successor() {
    let temp_root = TestTempRoot::create("engram-control-retained-shutdown");
    fs::write(temp_root.path().join(".engram-project"), "fixture-ok\n").unwrap();
    let connection = unsent_boundary_connection(
        &temp_root,
        real_engram_control_fixture_path(),
        "retained-shutdown",
    );
    let transport = real_process_fixture_transport(temp_root.path());
    let request = EngramControlRequest::WorkSessionRead {};
    transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .unwrap();
    let original = transport.processes.lock().unwrap()[&connection.session_id]
        .clone()
        .unwrap();
    // Delay only the worker's cleanup publication. The real existing worker
    // still owns/reaps the child. Even an already-exited child must not be
    // replaced on the basis of a missing cleanup acknowledgement.
    let retained = Arc::new(EngramControlProcess {
        config: original.config.clone(),
        process: original.process.clone(),
        process_tree: original.process_tree.clone(),
        stderr: original.stderr.clone(),
        requests: original.requests.clone(),
        worker_finished: original.worker_finished.clone(),
        retiring: AtomicBool::new(false),
        cleanup_finished: Arc::new(AtomicBool::new(false)),
        cleanup_failure: Arc::new(std::sync::Mutex::new(None)),
    });
    transport
        .processes
        .lock()
        .unwrap()
        .insert(connection.session_id.clone(), Some(retained.clone()));
    let clock = EngramBudgetClock::scripted();
    let expired = transport
        .shutdown_session_until(&connection.session_id, &clock, clock.now())
        .unwrap_err();
    assert_eq!(expired.kind, EngramTransportErrorKind::Deadline);
    assert!(Arc::ptr_eq(
        transport.processes.lock().unwrap()[&connection.session_id]
            .as_ref()
            .unwrap(),
        &retained
    ));
    let refused = transport
        .request(&connection, &request, Duration::from_nanos(1))
        .unwrap_err();
    assert_eq!(refused.kind, EngramTransportErrorKind::LocalState);
    assert_eq!(refused.code.as_deref(), Some("control_cleanup_pending"));
    assert!(refused.request_never_sent);
    assert!(
        !refused.process_never_started,
        "the retained original child was already started"
    );
    assert_eq!(
        EngramCausalFailure::request(&refused, &request).remote_application,
        EngramRemoteApplication::NotStarted
    );
    assert!(Arc::ptr_eq(
        transport.processes.lock().unwrap()[&connection.session_id]
            .as_ref()
            .unwrap(),
        &retained
    ));
    assert_eq!(retained.process.id(), original.process.id());
    transport.shutdown_session(&connection.session_id);
    assert!(
        original.process.try_wait().unwrap().is_some(),
        "explicit cleanup reaped the fixture"
    );
}

#[test]
fn real_process_work_session_waits_for_same_session_predecessor_cleanup() {
    let temp_root = TestTempRoot::create("engram-work-predecessor-fence");
    fs::write(temp_root.path().join(".engram-project"), "fixture-ok\n").unwrap();
    let connection = unsent_boundary_connection(
        &temp_root,
        real_engram_control_fixture_path(),
        "work-predecessor-fence",
    );
    let transport = real_process_fixture_transport(temp_root.path());
    let original = transport.process_for(&connection).unwrap();
    let original_pid = original.process.id();
    assert!(original.process.try_wait().unwrap().is_none());

    // Keep the exact predecessor registered while delaying only its cleanup
    // acknowledgement. Its real worker still owns termination and reap.
    let retained = Arc::new(EngramControlProcess {
        config: original.config.clone(),
        process: original.process.clone(),
        process_tree: original.process_tree.clone(),
        stderr: original.stderr.clone(),
        requests: original.requests.clone(),
        worker_finished: original.worker_finished.clone(),
        retiring: AtomicBool::new(true),
        cleanup_finished: Arc::new(AtomicBool::new(false)),
        cleanup_failure: Arc::new(Mutex::new(None)),
    });
    transport
        .processes
        .lock()
        .unwrap()
        .insert(connection.session_id.clone(), Some(retained.clone()));
    let refused = transport
        .request(
            &connection,
            &EngramControlRequest::WorkSessionRead {},
            Duration::from_nanos(1),
        )
        .expect_err("an admitted read must not start a successor while cleanup is unconfirmed");
    assert_eq!(refused.code.as_deref(), Some("control_cleanup_pending"));
    assert!(refused.request_never_sent);
    assert!(!refused.process_never_started);
    assert_eq!(
        transport.generations.lock().unwrap()[&connection.session_id],
        1
    );
    assert!(Arc::ptr_eq(
        transport.processes.lock().unwrap()[&connection.session_id]
            .as_ref()
            .unwrap(),
        &retained
    ));

    let deadline = std::time::Instant::now() + DEADLOCK_GUARD;
    while !original.cleanup_finished.load(Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "the real predecessor worker must finish cleanup"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(original.process.try_wait().unwrap().is_some());
    assert!(original.process_tree.confirmed_after_reap());
    // Only now publish the delayed acknowledgement to the retained owner.
    retained.cleanup_finished.store(true, Ordering::Release);
    let successor = transport.process_for(&connection).unwrap();
    assert_ne!(successor.process.id(), original_pid);
    assert!(
        original.process.try_wait().unwrap().is_some(),
        "the predecessor is reaped before the successor exists"
    );
    assert_eq!(
        transport.generations.lock().unwrap()[&connection.session_id],
        2
    );
    assert_eq!(transport.processes.lock().unwrap().len(), 1);
    transport.shutdown_session(&connection.session_id);
    assert!(successor.process.try_wait().unwrap().is_some());
}

#[test]
fn real_process_idle_reap_kills_the_entire_control_process_tree() {
    let temp_root = TestTempRoot::create("engram-control-process-tree-idle");
    let (project_file, ready) =
        prepare_engram_control_process_tree_fixture(&temp_root, "fixture-tree-reply");
    let connection = engram_control_process_tree_connection(&temp_root, project_file, "idle");
    let transport = ProcessEngramControlTransport::with_startup_handshake_and_idle_timeout(
        temp_root.path().to_path_buf(),
        "termal-engram-control-fixture-ready",
        DEADLOCK_GUARD,
        Duration::from_millis(250),
    );

    transport
        .request(
            &connection,
            &engram_control_process_tree_request("idle"),
            DEADLOCK_GUARD,
        )
        .expect("fixture should reply before the idle reap");
    let descendant = ready.wait();
    assert_engram_control_descendant_was_terminated(&descendant, "the idle reap");

    fs::write(&connection.project_file, "fixture-ok\n").expect("fixture mode should reset");
    let respawned = transport
        .request(
            &connection,
            &engram_control_process_tree_request("idle-respawn"),
            DEADLOCK_GUARD,
        )
        .expect("the first request after an idle reap should respawn immediately");
    assert_eq!(respawned, json!({"binding": null}));
    transport.shutdown_session(&connection.session_id);
}

pub(super) fn prepare_engram_control_process_tree_fixture(
    temp_root: &TestTempRoot,
    mode: &str,
) -> (PathBuf, EngramDescendantReady) {
    let project_file = temp_root.path().join(".engram-project");
    fs::write(&project_file, format!("{mode}\n")).expect("fixture mode should write");
    let ready = EngramDescendantReady::listen();
    let endpoint = ready.address;
    let executable = std::env::current_exe().expect("test executable should resolve");
    #[cfg(windows)]
    {
        let executable_json =
            serde_json::to_string(&executable.to_string_lossy().into_owned()).unwrap();
        let endpoint_json = serde_json::to_string(&endpoint.to_string()).unwrap();
        let tree_env_json = serde_json::to_string(TEST_FIXTURE_TREE_PIDS_ENV).unwrap();
        fs::write(
            temp_root.path().join("engram-descendant.mjs"),
            format!(
                "import {{ spawnSync }} from \"node:child_process\";\n\
                 const env = {{ ...process.env, TERMAL_TEST_DESCENDANT_ENDPOINT: {endpoint_json} }};\n\
                 const treeEnv = {tree_env_json};\n\
                 env[treeEnv] = env[treeEnv] ? `${{env[treeEnv]}},${{process.pid}}` : String(process.pid);\n\
                 const result = spawnSync({executable_json}, [\"--exact\", \"tests::phase_sync::parked_control_descendant\", \"--nocapture\"], {{ env, stdio: [\"ignore\", \"inherit\", \"inherit\"], windowsHide: true }});\n\
                 process.exit(result.status ?? 1);\n"
            ),
        )
        .expect("Windows descendant fixture should write");
    }
    #[cfg(not(windows))]
    fs::write(
        temp_root.path().join("engram-descendant.sh"),
        format!("#!/bin/sh\nexport TERMAL_TEST_DESCENDANT_ENDPOINT='{endpoint}'\nexec '{}' --exact tests::phase_sync::parked_control_descendant --nocapture\n", executable.to_string_lossy().replace('\'', "'\\''")),
    )
    .expect("Unix descendant fixture should write");
    (project_file, ready)
}

fn engram_control_process_tree_connection(
    temp_root: &TestTempRoot,
    project_file: PathBuf,
    suffix: &str,
) -> EngramConnectionConfig {
    EngramConnectionConfig {
        binary_path: real_engram_control_fixture_path(),
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: format!("engram-fixture-process-tree-{suffix}"),
    }
}

fn engram_control_process_tree_request(_suffix: &str) -> EngramControlRequest {
    EngramControlRequest::WorkSessionRead {}
}

pub(super) struct EngramReadyProcess {
    #[cfg(windows)]
    probe: EngramDescendantProbe,
    // The fixture processes that launched the descendant and named
    // themselves (Windows). They work in the temp root, so teardown waits for
    // them as well before the root is removed.
    #[cfg(windows)]
    ancestors: Vec<EngramDescendantProbe>,
    // The descendant's parent, read from a process snapshot before readiness
    // was acknowledged (Windows): see `engram_fixture_descendant_parent`.
    #[cfg(windows)]
    observed_parent: Option<u32>,
    // Kept open until after the termination assertion. Test teardown can then
    // release a surviving fixture without leaving a naturally-timed orphan.
    _lifetime: std::net::TcpStream,
}

impl EngramReadyProcess {
    /// The fixture processes its teardown waits for before the temp root
    /// drops.
    #[cfg(windows)]
    pub(super) fn awaited_pids(&self) -> Vec<u32> {
        std::iter::once(&self.probe)
            .chain(&self.ancestors)
            .map(EngramDescendantProbe::pid)
            .collect()
    }
}

/// The fixture process that launched the parked descendant, as the readiness
/// worker observed it before acknowledging readiness: the descendant was then
/// waiting for that acknowledgement and its launcher was waiting on it, so
/// both were alive, whatever the test thread's scheduling afterwards.
#[cfg(windows)]
pub(super) fn engram_fixture_descendant_parent(descendant: &EngramReadyProcess) -> Option<u32> {
    descendant.observed_parent
}

/// The parent of `leaf` in a process snapshot. `None` when the snapshot no
/// longer lists the parent (it exited), or when the parent is this test
/// process itself, which is not a fixture process: a fixture-tree
/// malfunction for a parked descendant.
#[cfg(windows)]
fn engram_snapshot_parent_of(leaf: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    assert_ne!(
        snapshot, INVALID_HANDLE_VALUE,
        "process snapshot should open"
    );
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut parent = None;
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32ProcessID == leaf {
            parent = Some(entry.th32ParentProcessID);
            break;
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    let parent = parent?;
    let listed = {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        assert_ne!(
            snapshot, INVALID_HANDLE_VALUE,
            "process snapshot should open"
        );
        let mut found = false;
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while more && !found {
            found = entry.th32ProcessID == parent;
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snapshot) };
        found
    };
    (listed && parent != std::process::id()).then_some(parent)
}

/// The teardown of `descendant` waits for the fixture process that launched
/// it: that process works in the temp root, so the root must not be dropped
/// while it can still hold a handle there.
#[cfg(windows)]
pub(super) fn assert_engram_fixture_teardown_covers_its_parent(
    descendant: &EngramReadyProcess,
    parent: Option<u32>,
) {
    let parent = parent.expect(
        "the descendant's launching fixture process should have been observed alive at readiness",
    );
    let awaited = descendant.awaited_pids();
    assert!(
        awaited.contains(&parent),
        "the fixture teardown does not wait for fixture process {parent}, which launched \
         the descendant and works in the temp root (awaited {awaited:?})"
    );
}

pub(super) struct EngramDescendantReady {
    address: std::net::SocketAddr,
    _listener: std::net::TcpListener,
    receiver: mpsc::Receiver<EngramReadyProcess>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl EngramDescendantReady {
    #[cfg(windows)]
    pub(super) fn endpoint(&self) -> std::net::SocketAddr {
        self.address
    }

    fn listen() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let accept_listener = listener.try_clone().unwrap();
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = accept_listener.accept().expect("descendant should connect");
            stream.set_read_timeout(Some(DEADLOCK_GUARD)).unwrap();
            let mut bytes = [0; 4];
            if stream.read_exact(&mut bytes).is_err() {
                return;
            }
            let pid = u32::from_be_bytes(bytes);
            if pid == 0 {
                return;
            } // Cancellation before the fixture started.
            let probe = EngramDescendantProbe::open(pid);
            assert!(probe.is_alive(), "descendant must be alive at readiness");
            stream
                .read_exact(&mut bytes)
                .expect("descendant should name its fixture tree");
            let count = u32::from_be_bytes(bytes);
            assert!(count <= 8, "fixture tree should be small, got {count}");
            let mut ancestor_pids = Vec::new();
            for _ in 0..count {
                stream
                    .read_exact(&mut bytes)
                    .expect("descendant should name each fixture process");
                ancestor_pids.push(u32::from_be_bytes(bytes));
            }
            // Opened before the acknowledgement: every fixture process above
            // the descendant waits for its readiness line, so all are alive.
            #[cfg(windows)]
            let ancestors: Vec<EngramDescendantProbe> = ancestor_pids
                .into_iter()
                .map(|pid| EngramDescendantProbe::open_labelled(pid, "fixture process"))
                .collect();
            #[cfg(not(windows))]
            drop(ancestor_pids);
            #[cfg(windows)]
            let observed_parent = engram_snapshot_parent_of(pid);
            stream
                .write_all(&[1])
                .expect("acknowledge descendant readiness");
            let _ = sender.send(EngramReadyProcess {
                #[cfg(windows)]
                probe,
                #[cfg(windows)]
                ancestors,
                #[cfg(windows)]
                observed_parent,
                _lifetime: stream,
            });
        });
        Self {
            address,
            _listener: listener,
            receiver,
            worker: Some(worker),
        }
    }

    pub(super) fn wait(self) -> EngramReadyProcess {
        receive(
            &self.receiver,
            "control descendant started and process probe acquired",
        )
    }

    /// Unblocks the fixture listener when no descendant will be launched.
    pub(super) fn cancel_pending(&self) {
        if let Ok(mut stream) = std::net::TcpStream::connect(self.address) {
            let _ = stream.write_all(&0_u32.to_be_bytes());
        }
    }
}

impl Drop for EngramDescendantReady {
    fn drop(&mut self) {
        // Unblock accept if startup failed before a descendant connected.
        self.cancel_pending();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn assert_engram_control_descendant_was_terminated(
    descendant: &EngramReadyProcess,
    trigger: &str,
) {
    let started = std::time::Instant::now();
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let result = unsafe {
            WaitForSingleObject(
                descendant.probe.0.as_raw_handle(),
                DEADLOCK_GUARD.as_millis() as u32,
            )
        };
        assert_eq!(
            result,
            WAIT_OBJECT_0,
            "descendant exit after {trigger} was not published after {:?}",
            started.elapsed()
        );
        assert!(
            !descendant.probe.is_alive(),
            "descendant must be exited after {trigger}"
        );
        // Tree termination is asynchronous: the processes that launched the
        // descendant can still hold handles in the temp root after its exit
        // is published, so their exits are awaited too.
        for ancestor in &descendant.ancestors {
            let result = unsafe {
                WaitForSingleObject(
                    ancestor.0.as_raw_handle(),
                    DEADLOCK_GUARD.as_millis() as u32,
                )
            };
            assert_eq!(
                result,
                WAIT_OBJECT_0,
                "fixture process {} exit after {trigger} was not published after {:?}",
                ancestor.pid(),
                started.elapsed()
            );
        }
    }
    #[cfg(not(windows))]
    {
        // Only the parked descendant owns the peer socket. EOF proves death
        // without misclassifying an orphaned Unix zombie as live via kill(0).
        let mut lifetime = &descendant._lifetime;
        let result = lifetime.read(&mut [0]);
        assert!(
            matches!(result, Ok(0)),
            "descendant socket must close after {trigger}; elapsed {:?}, result {result:?}",
            started.elapsed()
        );
    }
}

#[cfg(windows)]
struct EngramDescendantProbe(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl EngramDescendantProbe {
    fn open(pid: u32) -> Self {
        Self::open_labelled(pid, "descendant")
    }

    /// Opens `pid`, which `what` names in the panic if it is already gone.
    fn open_labelled(pid: u32, what: &str) -> Self {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };

        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        assert!(
            !handle.is_null(),
            "{what} {pid} must still be alive before cleanup"
        );
        Self(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) })
    }

    fn pid(&self) -> u32 {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::GetProcessId;

        let pid = unsafe { GetProcessId(self.0.as_raw_handle()) };
        assert_ne!(pid, 0, "fixture process id should be readable");
        pid
    }

    fn is_alive(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::STILL_ACTIVE;
        use windows_sys::Win32::System::Threading::GetExitCodeProcess;

        let mut exit_code = 0;
        let succeeded = unsafe { GetExitCodeProcess(self.0.as_raw_handle(), &mut exit_code) };
        assert_ne!(succeeded, 0, "descendant process status should be readable");
        exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
struct EngramDescendantProbe(libc::pid_t);

#[cfg(not(windows))]
impl EngramDescendantProbe {
    fn open(pid: u32) -> Self {
        let pid = libc::pid_t::try_from(pid).expect("descendant PID should fit pid_t");
        let probe = Self(pid);
        assert!(
            probe.is_alive(),
            "descendant must still be alive before cleanup"
        );
        probe
    }

    fn is_alive(&self) -> bool {
        if unsafe { libc::kill(self.0, 0) } == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

fn real_process_fixture_transport(host_workdir: &FsPath) -> ProcessEngramControlTransport {
    ProcessEngramControlTransport::with_startup_handshake(
        host_workdir.to_path_buf(),
        "termal-engram-control-fixture-ready",
        DEADLOCK_GUARD,
    )
}

/// Waits, when the test that started a real control child returns or unwinds,
/// until the control worker has reaped that child. On Windows the child runs
/// with the fixture's temp root as its working directory, so the root can be
/// removed only after the child has gone. Create it once `process_for` has
/// returned the child: it is then declared after the temp root and the
/// transport, and locals drop in reverse order, so it runs before either.
///
/// It asks for termination and then polls for the worker's published cleanup.
/// The shared deadlock guard limits that polling, not the termination request
/// before it. A cleanup that reports failure fails a test that was passing;
/// under a test that is already unwinding it is printed instead. A
/// termination that panics is not made safe: the transport's own drop asks
/// again afterwards and can abort the test process, as it can without this
/// guard.
struct ReapControlSessionOnDrop<'a> {
    transport: &'a ProcessEngramControlTransport,
    session_id: &'a str,
}

impl Drop for ReapControlSessionOnDrop<'_> {
    fn drop(&mut self) {
        let reap = || {
            let clock = EngramBudgetClock::Real;
            self.transport.shutdown_session_until(
                self.session_id,
                &clock,
                clock.now() + DEADLOCK_GUARD,
            )
        };
        if !std::thread::panicking() {
            reap().expect("the control fixture should be reaped before its temp root is removed");
            return;
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(reap)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("the control fixture was not reaped after the failed test: {error:?}");
            }
            Err(_) => eprintln!("reaping the control fixture panicked after the failed test"),
        }
    }
}

#[test]
fn kill_session_reaps_a_live_control_child_without_project_configuration() {
    let root = TestTempRoot::create("engram-kill-live-child");
    let state = test_app_state();
    fs::write(root.path().join(".engram-project"), "fixture-ok\n").unwrap();
    let project = create_test_project(&state, root.path(), "Live control child");
    let session = create_test_project_session(&state, Agent::Codex, &project, root.path());
    let connection =
        unsent_boundary_connection(&root, real_engram_control_fixture_path(), &session);
    let transport = Arc::new(real_process_fixture_transport(root.path()));
    state.install_control_test_transport(transport.clone());
    transport
        .request(
            &connection,
            &EngramControlRequest::WorkSessionRead {},
            DEADLOCK_GUARD,
        )
        .expect("the actual published child must serve a request before Kill");
    let child = transport.process_for(&connection).unwrap();
    assert!(transport.has_live_child(&session));
    assert!(child.process.try_wait().unwrap().is_none());
    let unconfigured = {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
        inner.find_project(&project).unwrap().engram.is_none()
            && record.engram_mcp_installed.is_none()
            && !record.engram_mcp_runtime_quarantined
    };
    assert!(
        unconfigured,
        "only the actual live child can cause this Kill cleanup"
    );
    let killed = state.kill_session(&session);
    // Keep both the transport and exact child alive: Drop cannot provide the
    // cleanup this assertion attributes to the product's Kill path.
    let reaped = child.process.try_wait().unwrap().is_some();
    let registered = transport.processes.lock().unwrap().contains_key(&session);
    transport.shutdown_session(&session); // failure teardown
    killed.expect("Kill must succeed for the session with its owned control child");
    assert!(reaped, "Kill must reap the exact child before returning");
    assert!(
        !registered,
        "Kill must remove its existing process-registry entry"
    );
}

/// Every spawn or respawn of a session's control child starts a new
/// connection generation, and no live child reads as none: capabilities read
/// under one child never stand for another (src/engram/host_adapter/capabilities.rs).
#[test]
fn real_process_respawn_starts_a_new_connection_generation() {
    let temp_root = TestTempRoot::create("engram-control-generation");
    let project_file = temp_root.path().join(".engram-project");
    fs::write(&project_file, "fixture-ok\n").expect("fixture mode should write");
    let connection = EngramConnectionConfig {
        binary_path: real_engram_control_fixture_path(),
        project_file,
        home: temp_root.path().to_path_buf(),
        project_root: temp_root.path().to_path_buf(),
        actor_id: "termal-fixture".to_owned(),
        actor_context: None,
        session_id: "engram-generation-session".to_owned(),
    };
    let request = EngramControlRequest::WorkSessionRead {};
    let transport = real_process_fixture_transport(temp_root.path());
    assert_eq!(
        transport.connection_generation(&connection.session_id),
        None
    );

    transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect("fixture process should spawn and reply");
    let first = transport.connection_generation(&connection.session_id);
    assert!(first.is_some(), "a live child is a connection");
    transport.shutdown_session(&connection.session_id);
    assert_eq!(
        transport.connection_generation(&connection.session_id),
        None
    );

    transport
        .request(&connection, &request, DEADLOCK_GUARD)
        .expect("fixture process should respawn and reply");
    let second = transport.connection_generation(&connection.session_id);
    assert!(
        second.is_some() && second != first,
        "a respawn is a new connection"
    );
    transport.shutdown_session(&connection.session_id);
}

// Windows live-EOF fixtures reach the deadline; verify live EOF on Unix.
#[cfg(unix)]
#[test]
fn real_process_control_eof_retains_bounded_private_stderr_from_live_child() {
    let binary_path = real_engram_control_fixture_path();
    for mode in ["fixture-stderr-live-eof", "fixture-stderr-startup-eof"] {
        let root = TestTempRoot::create(mode);
        fs::write(root.path().join(".engram-project"), mode).unwrap();
        let connection = unsent_boundary_connection(&root, binary_path.clone(), mode);
        let transport = real_process_fixture_transport(root.path())
            .with_startup_eof_settle_timeout(Duration::ZERO);
        let error = transport
            .request(
                &connection,
                &EngramControlRequest::WorkSessionRead {},
                DEADLOCK_GUARD,
            )
            .expect_err("the fixture closes stdout while still waiting on stdin");
        assert_eq!(error.kind, EngramTransportErrorKind::Transport);
        assert_eq!(
            error.request_never_sent,
            mode == "fixture-stderr-startup-eof",
            "{mode}: {error:?}"
        );
        let process = error
            .control_process
            .as_ref()
            .expect("exact child was observed before cleanup");
        assert_eq!(process.exit_state, "running when the failure was seen");
        assert!(error.message.contains("EOF"));
        assert!(
            error.message.contains("stderr class=panic"),
            "{}",
            error.message
        );
        assert!(error.message.contains("retainedBytes=4096"));
        assert!(error.message.contains("truncated=true"));
        assert!(
            error.message.contains("complete=false"),
            "stderr is still open on the live child"
        );
        let cause = EngramCausalFailure::error(&error, "work_session_read", None, &[]);
        let projected = serde_json::to_string(&cause).unwrap();
        for secret in ["PRIVATE_PATH", "PRIVATE_TOKEN", "PRIVATE_REQUEST"] {
            assert!(!projected.contains(secret));
            assert!(!format!("{error:?}").contains(secret));
        }
        assert_eq!(
            cause.control_process.identity,
            format!("pid {}", process.pid)
        );
        transport.shutdown_session(&connection.session_id);
    }
}

#[cfg(windows)]
#[test]
fn real_process_control_eof_retains_bounded_private_stderr_after_child_exit() {
    for mode in ["fixture-stderr-exit", "fixture-stderr-startup-exit"] {
        let root = TestTempRoot::create(mode);
        fs::write(root.path().join(".engram-project"), mode).unwrap();
        let connection =
            unsent_boundary_connection(&root, real_engram_control_fixture_path(), mode);
        let transport = real_process_fixture_transport(root.path());
        let error = transport
            .request(
                &connection,
                &EngramControlRequest::WorkSessionRead {},
                DEADLOCK_GUARD,
            )
            .expect_err("the fixture exits after emitting bounded diagnostic noise");
        assert_eq!(
            error.kind,
            EngramTransportErrorKind::Transport,
            "{mode}: {error:?}"
        );
        assert_eq!(
            error.request_never_sent,
            mode == "fixture-stderr-startup-exit",
            "{mode}: {error:?}"
        );
        let process = error
            .control_process
            .as_ref()
            .expect("exact child was observed before cleanup");
        let fixture_pid = fs::read_to_string(root.path().join("stderr-child-pid"))
            .unwrap()
            .parse::<u32>()
            .unwrap();
        assert_eq!(process.pid, fixture_pid);
        if mode == "fixture-stderr-startup-exit" {
            assert!(
                process.exit_state.starts_with("exited"),
                "{mode}: {error:?}"
            );
        } else {
            assert!(!process.exit_state.is_empty());
        }
        assert!(error.message.contains("EOF"), "{mode}: {error:?}");
        assert!(
            error.message.contains("stderr class=panic"),
            "{mode}: {error:?}"
        );
        assert!(error.message.contains("retainedBytes=4096"));
        assert!(error.message.contains("truncated=true"));
        if mode == "fixture-stderr-startup-exit" {
            assert!(error.message.contains("complete=true"), "{mode}: {error:?}");
        }
        let cause = EngramCausalFailure::error(&error, "work_session_read", None, &[]);
        let projected = serde_json::to_string(&cause).unwrap();
        for secret in ["PRIVATE_PATH", "PRIVATE_TOKEN", "PRIVATE_REQUEST"] {
            assert!(!projected.contains(secret));
            assert!(!format!("{error:?}").contains(secret));
        }
        assert_eq!(
            cause.control_process.identity,
            format!("pid {}", process.pid)
        );
        transport.shutdown_session(&connection.session_id);
    }
}
