// Owns bounded OS-operation and worker-basis lifecycle regressions.
// Does not touch an OS store or run SSH. Split from federation_runtime.rs.

use super::*;

#[cfg(windows)]
struct TestChildGuard(Option<std::process::Child>);

#[cfg(windows)]
impl Drop for TestChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
#[tokio::test]
async fn listener_bind_is_non_inheritable_immediately_after_bind() {
    use std::os::windows::io::AsRawSocket as _;

    unsafe extern "system" {
        fn GetHandleInformation(handle: *mut std::ffi::c_void, flags: *mut u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("listener should bind");
    let raw = listener.as_raw_socket() as *mut std::ffi::c_void;
    let mut flags = 0u32;
    let queried = unsafe { GetHandleInformation(raw, &mut flags) };
    assert_ne!(
        queried,
        0,
        "socket handle flags should be queryable: {}",
        io::Error::last_os_error()
    );
    assert_eq!(
        flags & HANDLE_FLAG_INHERIT,
        0,
        "listener socket must not have HANDLE_FLAG_INHERIT set immediately after bind"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn listener_port_rebinds_while_concurrent_child_remains_alive() {
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("initial listener should bind");
    let addr = listener.local_addr().expect("listener address");

    let mut child = Command::new("cmd.exe")
        .args(["/D", "/C", "echo READY& findstr .*"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("child process should spawn");
    let stdin = child.stdin.take().expect("child stdin pipe");
    let stdout = child.stdout.take().expect("child stdout pipe");
    let mut child_guard = TestChildGuard(Some(child));

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let mut stdout = std::io::BufReader::new(stdout);
        let read = stdout.read_line(&mut line);
        let _ = ready_tx.send(read.map(|_| line));
    });
    let ready = ready_rx
        .recv_timeout(phase_sync::DEADLOCK_GUARD)
        .expect("child should report readiness before deadlock guard")
        .expect("child stdout read should succeed");
    assert!(
        ready.trim() == "READY",
        "unexpected child readiness line: {ready:?}"
    );
    reader.join().expect("reader thread should join");

    // Drop the listener while the child stays blocked on stdin.
    drop(listener);
    let rebound = tokio::net::TcpListener::bind(addr).await;
    let child_exit = child_guard
        .0
        .as_mut()
        .expect("child handle should remain owned by guard")
        .try_wait()
        .expect("child process status should be queryable");
    assert!(
        child_exit.is_none(),
        "child process exited before rebind completed: {child_exit:?}"
    );
    drop(stdin);
    assert!(
        rebound.is_ok(),
        "port {addr} remained occupied after dropping listener while child was alive: {:?}",
        rebound.err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn federation_worker_records_listener_bind_addr_in_use_clears_on_retry_and_leaves_success_clean()
{
    let mut fixture = Fixture::new().await;
    let central_port = fixture
        .app
        .federation_peer_snapshot(&fixture.id)
        .unwrap()
        .endpoint
        .central_federation_port;
    let held_listener = Arc::new(Mutex::new(Some(
        std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], central_port)))
            .expect("test should occupy peer central federation port"),
    )));

    let app_for_attempt = fixture.app.clone();
    let id_for_attempt = fixture.id.clone();
    let held_listener_for_attempt = held_listener.clone();
    let (first_failed_tx, first_failed_rx) = tokio::sync::oneshot::channel();
    let first_failed_tx = Arc::new(Mutex::new(Some(first_failed_tx)));
    let prev_attempt = fixture.io.attempt_finished.clone();
    fixture.io.attempt_finished = Arc::new(move |result| {
        prev_attempt(result);
        if let Some(tx) = first_failed_tx.lock().unwrap().take() {
            let view = app_for_attempt.federation_registry_view().unwrap();
            let peer = view["peers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|peer| peer["host"]["hostId"] == id_for_attempt)
                .unwrap()
                .clone();
            let link_history_len = app_for_attempt
                .inner
                .lock()
                .unwrap()
                .federation_durability_diagnostics
                .link_history
                .lock()
                .unwrap()
                .records
                .len();
            // Release the occupied port synchronously inside attempt_finished so
            // release happens-before the retry backoff sleep begins.
            held_listener_for_attempt.lock().unwrap().take();
            let _ = tx.send((peer, link_history_len));
        }
    });

    let app_for_creds = fixture.app.clone();
    let id_for_creds = fixture.id.clone();
    let cred_calls = Arc::new(AtomicUsize::new(0));
    let (second_started_tx, second_started_rx) = tokio::sync::oneshot::channel();
    let second_started_tx = Arc::new(Mutex::new(Some(second_started_tx)));
    let prev_creds = fixture.io.credentials.clone();
    fixture.io.credentials = Arc::new(move |snapshot| {
        let call = cred_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 2 {
            let view = app_for_creds.federation_registry_view().unwrap();
            let peer = view["peers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|peer| peer["host"]["hostId"] == id_for_creds)
                .unwrap()
                .clone();
            if let Some(tx) = second_started_tx.lock().unwrap().take() {
                let _ = tx.send(peer);
            }
        }
        prev_creds(snapshot)
    });

    let retry_gate = Arc::new(tokio::sync::Notify::new());
    fixture.io.retry_gate = Some(retry_gate.clone());
    let runtime = start_federation_runtime_with_io(fixture.app.clone(), fixture.io.clone());

    // Attempt 1 fails at listenerBind with AddrInUse while port is occupied.
    let (failed_peer, failed_link_history_len) =
        tokio::time::timeout(phase_sync::DEADLOCK_GUARD, first_failed_rx)
            .await
            .expect("attempt 1 should finish before deadlock guard")
            .unwrap();
    let failed_att = &failed_peer["attestation"];
    let failed_worker = &failed_att["worker"];
    assert_eq!(failed_worker["attempt"], 1);
    assert_eq!(failed_worker["stage"], "retryBackoff");
    assert_eq!(failed_worker["failedStage"], "listenerBind");
    assert_eq!(failed_worker["failureStatus"], 503);
    assert_eq!(failed_worker["failureIoKind"], "addrInUse");
    // D3: attestation terminal state, failure count, and link history remain untouched.
    assert!(failed_att["lastStage"].is_null());
    assert!(failed_att["lastReason"].is_null());
    assert_eq!(failed_att["consecutiveFailures"], 0);
    assert_eq!(
        failed_link_history_len, 0,
        "failed bind attempt must not append link events"
    );

    // Explicitly deliver retry backoff expiry so attempt 2 starts without relying
    // on a wall-clock sleep timer (port was already dropped inside attempt_finished).
    retry_gate.notify_one();
    let started_second = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, second_started_rx)
        .await
        .expect("attempt 2 should begin before deadlock guard")
        .unwrap();
    let second_worker = &started_second["attestation"]["worker"];
    assert_eq!(second_worker["attempt"], 2);
    assert!(second_worker["failedStage"].is_null());
    assert!(second_worker["failureStatus"].is_null());
    assert!(second_worker["failureIoKind"].is_null());

    // Wait for attempt 2 to authenticate and complete its initial health probe.
    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, async {
        loop {
            match fixture.events.recv().await {
                Some(Event::Response(path, status))
                    if path == "/federation/v1/health" && status == StatusCode::OK =>
                {
                    break;
                }
                Some(_) => continue,
                None => panic!("fixture event channel closed before authentication"),
            }
        }
    })
    .await
    .expect("attempt 2 should authenticate before deadlock guard");

    let healthy_view = fixture.app.federation_registry_view().unwrap();
    let healthy_worker = &healthy_view["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["host"]["hostId"] == fixture.id)
        .unwrap()["attestation"]["worker"];
    assert_eq!(healthy_worker["attempt"], 2);
    assert_eq!(healthy_worker["stage"], "authenticated");
    assert!(healthy_worker["failedStage"].is_null());
    assert!(healthy_worker["failureStatus"].is_null());
    assert!(healthy_worker["failureIoKind"].is_null());

    fixture.finish(runtime).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn federation_worker_does_not_attribute_post_bind_error_to_listener_bind() {
    let mut fixture = Fixture::new().await;
    let app_for_prepare = fixture.app.clone();
    fixture.io.prepare_forward = Some(Arc::new(move |_| {
        app_for_prepare.inner.lock().unwrap().federation_durable = false;
        Ok(47004)
    }));

    let app_for_attempt = fixture.app.clone();
    let id_for_attempt = fixture.id.clone();
    let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
    let failed_tx = Arc::new(Mutex::new(Some(failed_tx)));
    let prev_attempt = fixture.io.attempt_finished.clone();
    fixture.io.attempt_finished = Arc::new(move |result| {
        prev_attempt(result);
        if let Some(tx) = failed_tx.lock().unwrap().take() {
            let view = app_for_attempt.federation_registry_view().unwrap();
            let peer = view["peers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|peer| peer["host"]["hostId"] == id_for_attempt)
                .unwrap()
                .clone();
            let _ = tx.send(peer);
        }
    });

    fixture.io.retry_gate = Some(Arc::new(tokio::sync::Notify::new()));
    let runtime = start_federation_runtime_with_io(fixture.app.clone(), fixture.io.clone());
    let failed_peer = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, failed_rx)
        .await
        .expect("post-bind failure attempt should finish before deadlock guard")
        .unwrap();
    let worker = &failed_peer["attestation"]["worker"];
    assert_eq!(worker["attempt"], 1);
    assert_eq!(worker["stage"], "retryBackoff");
    assert_eq!(worker["failedStage"], "listenerSetup");
    assert_eq!(worker["failureStatus"], 423);
    assert!(worker["failureIoKind"].is_null());

    fixture.finish(runtime).await;
}

struct ReleaseRead(Arc<(Mutex<bool>, std::sync::Condvar)>);
impl Drop for ReleaseRead {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn federation_pending_credential_read_keeps_stop_bounded_without_quarantine() {
    let mut fixture = Fixture::new().await;
    let released = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let release = ReleaseRead(released.clone());
    let (began, began_rx) = tokio::sync::oneshot::channel();
    let began = Arc::new(Mutex::new(Some(began)));
    let (finished, finished_rx) = tokio::sync::oneshot::channel();
    let finished = Arc::new(Mutex::new(Some(finished)));
    fixture.io.credential_reporting_deadline = Duration::ZERO;
    let (pending, pending_rx) = tokio::sync::oneshot::channel();
    let pending = Arc::new(Mutex::new(Some(pending)));
    fixture.io.credential_observed = Arc::new(move |state| {
        if state.starts_with("pending;") {
            if let Some(pending) = pending.lock().unwrap().take() {
                let _ = pending.send(());
            }
        }
    });
    fixture.io.credentials = Arc::new(move |_| {
        if let Some(began) = began.lock().unwrap().take() {
            let _ = began.send(());
        }
        let mut ready = released.0.lock().unwrap();
        while !*ready {
            ready = released.1.wait(ready).unwrap();
        }
        if let Some(finished) = finished.lock().unwrap().take() {
            let _ = finished.send(());
        }
        Err(federation_credential_error())
    });
    let runtime = start_federation_runtime_with_io(fixture.app.clone(), fixture.io.clone());
    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, began_rx)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, pending_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(runtime.peer(&fixture.id).is_none());
    let quarantined = runtime.quarantined.clone();
    let view = fixture.app.federation_registry_view().unwrap();
    let worker = view["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["host"]["hostId"] == fixture.id)
        .unwrap()["attestation"]["worker"]
        .clone();
    let id = fixture.id.clone();
    let shutdown = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, fixture.finish(runtime)).await;
    // Shutdown must finish while the actual OS-boundary call is still held.
    drop(release);
    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, finished_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(shutdown.is_ok());
    assert_eq!(worker["stage"], "credentialSettlement");
    assert_eq!(worker["currentBasis"], true);
    assert!(worker["startedAt"].as_str().is_some());
    assert!(!quarantined.lock().unwrap().contains(&id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn federation_worker_reports_retry_with_current_attempt_and_basis() {
    let mut fixture = Fixture::new().await;
    fixture.io.credentials = Arc::new(|_| Err(federation_credential_error()));
    let app = fixture.app.clone();
    let id = fixture.id.clone();
    let (observed, result) = tokio::sync::oneshot::channel();
    let observed = Arc::new(Mutex::new(Some(observed)));
    fixture.io.attempt_finished = Arc::new(move |_| {
        let view = app.federation_registry_view().unwrap();
        let peer = view["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|peer| peer["host"]["hostId"] == id)
            .unwrap()
            .clone();
        if let Some(observed) = observed.lock().unwrap().take() {
            let _ = observed.send(peer);
        }
    });
    let runtime = start_federation_runtime_with_io(fixture.app.clone(), fixture.io.clone());
    let observed = tokio::time::timeout(phase_sync::DEADLOCK_GUARD, result)
        .await
        .unwrap()
        .unwrap();
    fixture.finish(runtime).await;
    let worker = &observed["attestation"]["worker"];
    assert!(observed["attestation"]["currentBasis"].is_null());
    assert_eq!(observed["attestation"]["state"], "unverified");
    assert_eq!(worker["stage"], "retryBackoff");
    assert_eq!(worker["attempt"], 1);
    assert_eq!(worker["currentBasis"], true);
    assert_eq!(
        worker["enrollmentGeneration"],
        observed["enrollmentGeneration"]
    );
    assert_eq!(
        worker["transportGeneration"],
        observed["transportGeneration"]
    );
    assert!(
        worker["retryAfterMs"]
            .as_u64()
            .is_some_and(|delay| (1000..=2000).contains(&delay))
    );
}

#[test]
fn federation_worker_old_basis_and_owner_cannot_publish_fresh_attempt() {
    let app = federation_registry::central();
    let peer = federation_registry::peer(47104);
    let id = peer.identity.host_id.clone();
    app.enroll_federation_peer(peer).unwrap();
    let fresh = app.federation_registry_view().unwrap();
    assert!(fresh["peers"][0]["attestation"]["currentBasis"].is_null());
    let snapshot = app.federation_peer_snapshot(&id).unwrap();
    let basis = Arc::new(FederationTransportBasis::new(snapshot.clone()));
    let mut old = FederationWorkerReporter::new(app.clone(), basis);
    old.begin();
    old.stage("controlStartup");
    let channel = FederationChannel::for_app(
        snapshot,
        FederationPairCapability::new("a".repeat(64)).unwrap(),
        app.clone(),
    );
    let owner = channel.next_security_owner().unwrap();
    channel.observe_attestation_failure(Some(owner), "startup", "startupExpired", false);
    let mut record = app.inner.lock().unwrap().federation.peers[&id].clone();
    record.endpoint.ssh_host = "moved.example".to_owned();
    app.enroll_federation_peer(record).unwrap();
    old.stage("authenticated");
    let view = app.federation_registry_view().unwrap();
    let observed = &view["peers"][0]["attestation"];
    assert_eq!(observed["state"], "historical");
    assert_eq!(observed["currentBasis"], false);
    assert_eq!(observed["worker"]["currentBasis"], false);
    assert_eq!(observed["worker"]["stage"], "controlStartup");
    let snapshot = app.federation_peer_snapshot(&id).unwrap();
    let basis = Arc::new(FederationTransportBasis::new(snapshot));
    let mut late = FederationWorkerReporter::new(app.clone(), basis.clone());
    late.begin();
    let mut successor = FederationWorkerReporter::new(app.clone(), basis);
    successor.begin();
    successor.stage("credentialRead");
    drop(old);
    late.stage("authenticated");
    drop(late);
    let view = app.federation_registry_view().unwrap();
    assert_eq!(
        view["peers"][0]["attestation"]["worker"]["stage"],
        "credentialRead"
    );
    assert_eq!(
        view["peers"][0]["attestation"]["worker"]["currentBasis"],
        true
    );
    channel.invalidate();
}

#[test]
fn federation_worker_reporter_drop_does_not_panic_during_unwind_or_after_basis_poison() {
    let app = federation_registry::central();
    let peer = federation_registry::peer(47104);
    let id = peer.identity.host_id.clone();
    app.enroll_federation_peer(peer).unwrap();
    let snapshot = app.federation_peer_snapshot(&id).unwrap();
    let basis = Arc::new(FederationTransportBasis::new(snapshot));
    let mut reporter = FederationWorkerReporter::new(app.clone(), basis.clone());
    reporter.begin();
    let poison = basis.clone();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = poison.write().unwrap();
            let _reporter = reporter;
            panic!("injected worker failure with held basis");
        }))
        .is_err()
    );
    let reporter = FederationWorkerReporter::new(app, basis);
    reporter.stage("stopped");
    drop(reporter);
}

struct DiagnosticSsh {
    child: Box<dyn FederationSshChild>,
    diagnostic: FederationSshDiagnostics,
}
impl FederationSshChild for DiagnosticSsh {
    fn take_control_stream(&mut self) -> Result<FederationControlIo, ApiError> {
        self.child.take_control_stream()
    }
    fn child_exited(&mut self) -> Result<bool, ApiError> {
        self.child.child_exited()
    }
    fn diagnostics(&self) -> Option<FederationSshDiagnostics> {
        Some(self.diagnostic.clone())
    }
    fn shutdown(&mut self) -> Result<(), ApiError> {
        self.child.shutdown()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn federation_worker_monitor_attaches_owned_ssh_diagnostics_to_registry_view() {
    let mut fixture = Fixture::new().await;
    let diagnostic = Arc::new(Mutex::new(FederationSshDiagnostic::default()));
    let attached = diagnostic.clone();
    let start = fixture.io.ssh.clone();
    fixture.io.ssh = Arc::new(move |snapshot, port, pin, owned| {
        start(snapshot, port, pin, owned)?;
        *owned = Some(Box::new(DiagnosticSsh {
            child: owned.take().unwrap(),
            diagnostic: attached.clone(),
        }));
        Ok(())
    });
    let runtime = start_federation_runtime_with_io(fixture.app.clone(), fixture.io.clone());
    let healthy = fixture
        .event(|e| {
            matches!(e, Event::Response(path, status)
        if path.ends_with("health") && status.is_success())
        })
        .await;
    // Mutate the exact process-owned diagnostic after monitor attachment.
    diagnostic.lock().unwrap().class = Some("forward");
    let view = fixture.app.federation_registry_view().unwrap();
    let worker = view["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["host"]["hostId"] == fixture.id)
        .unwrap()["attestation"]["worker"]
        .clone();
    fixture.finish(runtime).await;
    assert!(healthy);
    assert_eq!(worker["stage"], "authenticated");
    assert_eq!(worker["currentBasis"], true);
    assert_eq!(worker["ssh"]["class"], "forward");
    assert_eq!(worker["ssh"]["exited"], false);
    assert_eq!(worker["ssh"]["cleanupRequested"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn federation_worker_survives_bookkeeping_changes_on_the_same_incarnation() {
    let mut fixture = Fixture::new().await;
    let runtime = start_federation_runtime_with_io(fixture.app.clone(), fixture.io.clone());
    assert!(fixture.event(|e| matches!(e, Event::Response(path, status) if path.ends_with("health") && status.is_success())).await);
    let original = runtime.peer(&fixture.id).unwrap().channel.clone();
    let incarnation = original.current_lease().unwrap().incarnation;
    fixture
        .app
        .verify_federation_peer(
            &original.current_authority().unwrap(),
            federation_registry::checks(),
        )
        .unwrap();
    let verified = original.current_authority().unwrap();
    fixture
        .app
        .transition_federation_peer(&verified, FederationMembershipState::Active)
        .unwrap();
    let active = original.current_authority().unwrap();
    fixture
        .app
        .transition_federation_peer(&active, FederationMembershipState::Draining)
        .unwrap();
    assert!(fixture.event(|e| matches!(e, Event::Response(path, status) if path.ends_with("health") && status.is_success())).await);
    let current = runtime.peer(&fixture.id).unwrap().channel.clone();
    let same_instance = current.server_instance_id == original.server_instance_id;
    let same_incarnation = current.current_lease().unwrap().incarnation == incarnation;
    let membership = current.current_authority().unwrap().membership;
    fixture.finish(runtime).await;
    assert!(same_instance);
    assert!(same_incarnation);
    assert_eq!(membership, FederationMembershipState::Draining);
}
