use super::*;
use std::io::Read;
use std::time::Instant;

const GUARD: Duration = crate::TEST_PHASE_DEADLOCK_GUARD;

fn expired_read_cleanup_control(withhold_certificate: bool) {
    let root_lease = Arc::new(crate::TestTempRoot::create("termal-expired-read-cleanup"));
    let directory = root_lease.path().to_owned();
    let cleaned = root_lease.observe_cleanup();
    let lifetime = Arc::new(crate::CaptureLifetime::with_test_root(Some(root_lease)));
    let probe = capture_job::CleanupProbe::blocked();
    if !withhold_certificate {
        probe.release();
    }
    let worker_probe = probe.clone();
    let marker = directory.join("ready.json");
    let (members_tx, members_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    lifetime
        .spawn("expired-read-cleanup-control", move || {
            let mut spec = node_spec("root-independent");
            spec.arg(&marker).current_dir(directory);
            spec.capture_cleanup_probe = Some(worker_probe);
            let error = crate::run_bounded_read_windows_with_setup(
                &mut spec,
                Instant::now() + GUARD,
                4096,
                |process| {
                    let members = identities(
                        &ready(&marker, process),
                        creation(process.handle.as_raw_handle()),
                    );
                    // Expire only after the real member handles are held. No
                    // launch-speed margin or sleeping determines this failure.
                    let expired = Instant::now() - Duration::from_secs(1);
                    crate::TEST_BOUNDED_READ_DEADLINE_AFTER_SETUP
                        .with(|deadline| deadline.set(Some(expired)));
                    members_tx.send((members, expired)).unwrap();
                    Ok(())
                },
            )
            .unwrap_err();
            done_tx.send(format!("{error:#}")).unwrap();
        })
        .unwrap();
    let (members, expired) = members_rx.recv_timeout(GUARD).unwrap();
    let error = done_rx.recv_timeout(GUARD).unwrap();
    let entries = probe.finish_entries();
    if withhold_certificate {
        lifetime
            .expire_shutdown
            .store(true, std::sync::atomic::Ordering::Release);
    }
    let joined = lifetime.stop_and_join();
    drop(lifetime);
    let retained = withhold_certificate
        && matches!(
            cleaned.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
    // Always release the injected unknown and retire exact held objects
    // before asserting. No RED case abandons a descendant or retained root.
    probe.release();
    for member in &members {
        if unsafe { WaitForSingleObject(member.handle.as_raw_handle(), 0) } == WAIT_TIMEOUT {
            unsafe {
                TerminateProcess(member.handle.as_raw_handle(), 1);
            }
        }
        member.assert_ended();
    }
    drop(members);
    cleaned.recv_timeout(GUARD).unwrap().unwrap();
    assert!(
        error.contains("kind=TimedOut"),
        "expired capture cannot become a late success: {error}"
    );
    assert!(
        error.contains("read_expired_at_return=Some(true)"),
        "{error}"
    );
    let cleanup_deadline = entries
        .first()
        .and_then(|entry| entry.0)
        .expect("cleanup was observed");
    assert!(
        cleanup_deadline > expired,
        "cleanup must not inherit the expired read deadline: {entries:?}"
    );
    assert!(
        entries
            .iter()
            .filter_map(|entry| entry.0)
            .all(|deadline| deadline == cleanup_deadline),
        "error cleanup must not renew its allowance: {entries:?}"
    );
    if withhold_certificate {
        assert!(error.contains("cleanup_certified=Some(false)"), "{error}");
        assert!(
            !joined && retained,
            "an uncertified job must keep root custody"
        );
    } else {
        assert!(error.contains("cleanup_certified=Some(true)"), "{error}");
        assert!(
            joined,
            "a certified expired read must retire without pending custody"
        );
    }
}

#[test]
fn native_windows_expired_read_gets_cleanup_allowance_without_late_success() {
    expired_read_cleanup_control(false);
}

#[test]
fn native_windows_expired_read_unknown_certificate_keeps_root_custody() {
    expired_read_cleanup_control(true);
}

#[test]
fn native_windows_capture_waits_for_descendant_completion_not_job_close() {
    let root_lease = Arc::new(crate::TestTempRoot::create("termal-capture-job"));
    let directory = root_lease.path().to_owned();
    let cleaned = root_lease.observe_cleanup();
    let lifetime = Arc::new(crate::CaptureLifetime::with_test_root(Some(root_lease)));
    let marker = directory.join("ready.json");
    let observer = Arc::new(Mutex::new(None));
    let lease = observer.clone();
    let (members_tx, members_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    lifetime
        .spawn("capture-job-completion-control", move || {
            let mut spec = node_spec("root-independent");
            spec.arg(&marker).current_dir(directory);
            // Retaining a duplicate deterministically delays kill-on-close. An
            // explicit job termination/completion barrier must work regardless.
            spec.job_lease_observer = Some(lease);
            let _ = crate::run_bounded_read_windows_with_setup(
                &mut spec,
                Instant::now() + GUARD,
                4096,
                |process| {
                    members_tx
                        .send(identities(
                            &ready(&marker, process),
                            creation(process.handle.as_raw_handle()),
                        ))
                        .unwrap();
                    process.kill()?;
                    Ok(())
                },
            );
            done_tx.send(()).unwrap();
        })
        .unwrap();
    let members = members_rx.recv_timeout(GUARD).unwrap();
    done_rx.recv_timeout(GUARD).unwrap();
    let states: Vec<_> = members
        .iter()
        .map(|member| unsafe { WaitForSingleObject(member.handle.as_raw_handle(), 0) })
        .collect();
    let all_ended = states.iter().all(|state| *state == WAIT_OBJECT_0);
    let joined = lifetime.stop_and_join();
    // Every RED fixture is retired through its retained handles before the
    // assertion. No leaked descendant can turn a later test green.
    for member in &members {
        if unsafe { WaitForSingleObject(member.handle.as_raw_handle(), 0) } == WAIT_TIMEOUT {
            unsafe {
                TerminateProcess(member.handle.as_raw_handle(), 1);
            }
        }
        member.assert_ended();
    }
    drop(members);
    observer.lock().unwrap().take();
    drop(lifetime);
    cleaned.recv_timeout(GUARD).unwrap().unwrap();
    assert!(
        joined && all_ended,
        "capture completion must certify descendants, not only close a job lease; joined={joined} states={states:?}"
    );
}

#[test]
fn native_windows_uncertified_job_keeps_shutdown_pending_and_root_owned() {
    let root_lease = Arc::new(crate::TestTempRoot::create("termal-capture-job-pending"));
    let directory = root_lease.path().to_owned();
    let cleaned = root_lease.observe_cleanup();
    let lifetime = Arc::new(crate::CaptureLifetime::with_test_root(Some(root_lease)));
    let probe = capture_job::CleanupProbe::blocked();
    let worker_probe = probe.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    lifetime
        .spawn("capture-job-certificate-control", move || {
            let mut spec = node_spec("parity");
            spec.capture_cleanup_probe = Some(worker_probe);
            let error =
                crate::run_bounded_read_command(&mut spec, Instant::now() + GUARD, 4096, true)
                    .unwrap_err();
            done_tx.send(format!("{error:#}")).unwrap();
        })
        .unwrap();
    let error = done_rx.recv_timeout(GUARD).unwrap();
    assert!(
        error.contains("capture job cleanup not certified"),
        "{error}"
    );
    lifetime
        .expire_shutdown
        .store(true, std::sync::atomic::Ordering::Release);
    let joined = lifetime.stop_and_join();
    drop(lifetime);
    let retained = matches!(
        cleaned.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ) && directory.exists();
    // Only the positive native query, after releasing this injected unknown
    // certificate, can retire the drainer and its root lease.
    probe.release();
    cleaned.recv_timeout(GUARD).unwrap().unwrap();
    assert!(
        !joined && retained,
        "unfinished job cleanup must retain the host root"
    );
}

#[test]
fn native_windows_bounded_read_reports_inheritance_lock_budget() {
    // Deliberate contention belongs in its own process: holding this suite's
    // launch lock would make unrelated bounded-reader tests time out too.
    let mut command = crate::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "windows_native::launch::tests::native_windows_lock_budget_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TERMAL_TEST_LOCK_BUDGET_CHILD", "1")
        .current_dir(root())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = Arc::new(crate::host::command::spawn_shared(&mut command).unwrap());
    let (stdout, stdout_ended) = collect_pipe(child.take_stdout().unwrap());
    let (stderr, stderr_ended) = collect_pipe(child.take_stderr().unwrap());
    let (exit_tx, exit_rx) = std::sync::mpsc::channel();
    let waiter = child.clone();
    std::thread::spawn(move || {
        let _ = exit_tx.send(waiter.wait());
    });
    // The shared guard is the only time limit here and only detects a hang:
    // a child that does not exit and close its output is terminated and
    // reaped, which also ends the launches it still holds in its jobs.
    let exit = exit_rx.recv_timeout(GUARD).ok().filter(|_| {
        stdout_ended.recv_timeout(GUARD).is_ok() && stderr_ended.recv_timeout(GUARD).is_ok()
    });
    let text = |pipe: &Mutex<Vec<u8>>| String::from_utf8_lossy(&pipe.lock().unwrap()).into_owned();
    let Some(exit) = exit else {
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "the lock-budget child outlived the shared deadlock guard: stdout={} stderr={}",
            text(&stdout),
            text(&stderr)
        );
    };
    assert!(
        exit.unwrap().success(),
        "stdout={} stderr={}",
        text(&stdout),
        text(&stderr)
    );
    assert!(text(&stdout).contains("lock-budget-observed"));
}

/// Collects a pipe on its own thread. The receiver fires at end of stream;
/// the buffer shows what arrived so far when the stream never ends.
fn collect_pipe(
    mut pipe: impl Read + Send + 'static,
) -> (Arc<Mutex<Vec<u8>>>, std::sync::mpsc::Receiver<()>) {
    let collected = Arc::new(Mutex::new(Vec::new()));
    let buffer = collected.clone();
    let (ended_tx, ended_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(read @ 1..) = pipe.read(&mut chunk) {
            buffer.lock().unwrap().extend_from_slice(&chunk[..read]);
        }
        let _ = ended_tx.send(());
    });
    (collected, ended_rx)
}

#[test]
fn native_windows_lock_budget_child() {
    if std::env::var_os("TERMAL_TEST_LOCK_BUDGET_CHILD").is_none() {
        return;
    }
    let directory = scratch();
    let marker = directory.join("parked.json");
    let (start_tx, start_rx) = std::sync::mpsc::channel();
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let process = Arc::new(Mutex::new(None));
    let worker_process = process.clone();
    let worker = std::thread::spawn(move || {
        start_rx.recv_timeout(GUARD).unwrap();
        // Runs only if this launch's own acquisition finds the creation
        // window owned, after its pre-launch deadline check and before it
        // queues for the window. The expiry is delivered at that event and
        // takes effect at the read's next deadline check, once the launch has
        // left the window. No sleep or launch-speed margin decides the failure.
        crate::host::command::telemetry::on_next_contention(move || {
            crate::TEST_BOUNDED_READ_DEADLINE_AFTER_SETUP
                .with(|deadline| deadline.set(Some(Instant::now() - Duration::from_secs(1))));
            waiting_tx.send(()).unwrap();
        });
        let mut command = node_spec("hold");
        command.arg(marker);
        crate::run_bounded_read_windows_with_setup(
            &mut command,
            Instant::now() + GUARD,
            4096,
            |child| {
                *worker_process.lock().unwrap() = Some(child.clone());
                Ok(())
            },
        )
        .unwrap_err()
    });
    let blocker = prepare_with_hook(&node_spec("parity"), false, false, |_| {
        start_tx.send(()).unwrap();
        // This closure runs inside the creation window. The window stays
        // owned until the worker's acquisition has been refused, so the
        // worker can only launch after this launch has left the window.
        waiting_rx
            .recv_timeout(GUARD)
            .expect("the worker's launch must find the creation window owned");
    })
    .unwrap();
    let error = worker.join().unwrap();
    drop(blocker);
    let detail = error.downcast_ref::<crate::BoundedReadFailure>().unwrap();
    assert_eq!(detail.stage, "wait", "{error:#}");
    assert_eq!(detail.kind, "TimedOut", "{error:#}");
    assert_eq!(detail.read_expired_at_return, Some(true), "{error:#}");
    // The failure reports the wait for the window: at least one of the
    // read's own acquisitions found it owned. A read may take the window more
    // than once, so the count is not pinned.
    let report = detail.to_string();
    assert!(
        report.contains("\"contended\":") && !report.contains("\"contended\":0"),
        "{error:#}"
    );
    assert!(
        error.chain().any(|cause| cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut)),
        "{error:#}"
    );
    let child = process
        .lock()
        .unwrap()
        .take()
        .expect("the parked child was resumed");
    assert!(
        child.try_wait().unwrap().is_some(),
        "failed read must reap its exact child"
    );
    println!("lock-budget-observed: {error:#}");
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}
fn fixture() -> PathBuf {
    root().join("scripts/fixtures/windows-containment.cjs")
}
struct Scratch(PathBuf);
fn scratch_root() -> PathBuf {
    // Fixture writes must not become source-mutation evidence for their
    // own carried gate. Keep them repository-local under the watcher's
    // existing target exclusion, without excluding nested .tmp worktrees.
    root().join("target/.tmp/windows-launch-tests")
}
impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}
impl AsRef<OsStr> for Scratch {
    fn as_ref(&self) -> &OsStr {
        self.0.as_os_str()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let repository = std::fs::canonicalize(root()).unwrap();
        let allowed = std::fs::canonicalize(scratch_root()).unwrap();
        let target = std::fs::canonicalize(&self.0).unwrap();
        assert!(allowed.starts_with(&repository) && allowed != repository);
        assert!(target.starts_with(&allowed) && target != allowed);
        std::fs::remove_dir_all(&target).unwrap();
    }
}
fn scratch() -> Scratch {
    let path = scratch_root().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&path).unwrap();
    Scratch(path)
}

#[test]
fn native_windows_launch_scratch_is_ignored_by_workspace_watcher() {
    let directory = scratch();
    let scratch_path = directory.to_path_buf();
    for relative in [
        "ready.json",
        "node.exe",
        "launcher/scripts/test-launcher.mjs",
    ] {
        let path = directory.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"fixture").unwrap();
        assert!(
            crate::is_ignored_workspace_file_event_path(&path, &root()),
            "fixture write would fence its own carried gate: {}",
            path.display()
        );
    }
    assert!(crate::is_ignored_workspace_file_event_path(
        &directory,
        &root()
    ));
    // Unowned scratch under .tmp is ignored, while a separately watched nested
    // worktree under .tmp still observes source writes and ignores its own .tmp.
    let nested_worktree = root().join(".tmp/wt-visible");
    assert!(crate::is_ignored_workspace_file_event_path(
        &root().join(".tmp/unowned/fixture.txt"),
        &root()
    ));
    assert!(!crate::workspace_file_event_is_ignored(
        &nested_worktree.join("src/main.rs"),
        &[root(), nested_worktree.clone()]
    ));
    assert!(crate::workspace_file_event_is_ignored(
        &nested_worktree.join(".tmp/scratch.txt"),
        &[root(), nested_worktree]
    ));
    drop(directory);
    assert!(
        !scratch_path.exists(),
        "owned fixture scratch must be removed"
    );
}

fn node_spec(mode: &str) -> LaunchSpec {
    let mut spec = LaunchSpec::new("node.exe");
    spec.arg(fixture()).arg(mode).current_dir(root());
    spec
}
fn output(spec: &LaunchSpec, force_unavailable: bool) -> (std::process::Output, ContainmentStatus) {
    let launch = prepare_inner(spec, force_unavailable, false).unwrap();
    let process = launch.process();
    let mut stdout = process.take_stdout().unwrap();
    let mut stderr = process.take_stderr().unwrap();
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    });
    launch.resume_after_attach(&process).unwrap();
    let status = process
        .wait_timeout(GUARD)
        .unwrap()
        .expect("fixture completion guard");
    launch
        .cleanup_after_shell_exit(&process, "fixture")
        .unwrap();
    (
        std::process::Output {
            status,
            stdout: out.join().unwrap(),
            stderr: err.join().unwrap(),
        },
        launch.containment().clone(),
    )
}

fn creation(handle: HANDLE) -> u64 {
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    assert_ne!(
        unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) },
        0
    );
    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
}
struct Identity {
    handle: OwnedHandle,
    pid: u32,
    created: u64,
}
impl Identity {
    fn capture(pid: u32, earliest: u64) -> Self {
        // PID comes only from the cooperating fixture's complete readiness
        // receipt. Retain identity before issuing any lifecycle operation.
        let handle = owned(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            )
        })
        .unwrap();
        assert_eq!(unsafe { GetProcessId(handle.as_raw_handle()) }, pid);
        let created = creation(handle.as_raw_handle());
        assert!(created >= earliest);
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        eprintln!("containment fixture ready> pid={pid} creationTime={created}");
        Self {
            handle,
            pid,
            created,
        }
    }
    fn assert_ended(&self) {
        assert_eq!(
            unsafe { WaitForSingleObject(self.handle.as_raw_handle(), GUARD.as_millis() as u32) },
            WAIT_OBJECT_0,
            "fixture pid {} survived",
            self.pid
        );
        assert_eq!(creation(self.handle.as_raw_handle()), self.created);
        eprintln!(
            "containment fixture ended> pid={} creationTime={}",
            self.pid, self.created
        );
    }
}
impl Drop for Identity {
    fn drop(&mut self) {
        // Failure cleanup is after the verdict and only through retained owned
        // fixture handles. It can never turn a failed observation into a pass.
        if unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } == WAIT_TIMEOUT {
            unsafe {
                TerminateProcess(self.handle.as_raw_handle(), 1);
            }
            unsafe {
                WaitForSingleObject(self.handle.as_raw_handle(), GUARD.as_millis() as u32);
            }
        }
    }
}
fn ready(path: &Path, process: &WindowsChild) -> serde_json::Value {
    let deadline = Instant::now() + GUARD;
    loop {
        match std::fs::read(path) {
            Ok(bytes) => return serde_json::from_slice(&bytes).unwrap(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("readiness receipt: {error}"),
        }
        assert!(
            process.try_wait().unwrap().is_none(),
            "fixture exited before readiness"
        );
        assert!(Instant::now() < deadline, "fixture readiness guard");
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn identities(receipt: &serde_json::Value, earliest: u64) -> Vec<Identity> {
    receipt["pids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pid| Identity::capture(pid.as_u64().unwrap().try_into().unwrap(), earliest))
        .collect()
}

#[test]
fn native_windows_launch_closing_job_ends_ready_node_chain() {
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = node_spec("root");
    spec.arg(&marker);
    let launch = prepare(&spec).unwrap();
    let process = launch.process();
    assert!(matches!(launch.containment(), ContainmentStatus::Contained));
    launch.resume_after_attach(&process).unwrap();
    let members = identities(
        &ready(&marker, &process),
        creation(process.handle.as_raw_handle()),
    );
    assert_eq!(members.len(), 3);
    launch
        .cleanup_after_shell_exit(&process, "fixture close")
        .unwrap();
    for member in &members {
        member.assert_ended();
    }
}

#[test]
fn native_windows_launch_job_teardown_does_not_require_root_termination() {
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = node_spec("root");
    spec.arg(&marker);
    let launch = prepare(&spec).unwrap();
    let process = launch.process();
    launch.resume_after_attach(&process).unwrap();
    let members = identities(
        &ready(&marker, &process),
        creation(process.handle.as_raw_handle()),
    );
    assert_eq!(members.len(), 3);
    // Closing an owned kill-on-close job must suffice even when redundant
    // root termination is refused (as Windows does for terminating processes).
    process
        .deny_root_termination
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let teardown = launch.kill(&process, "fixture cancel");
    for member in &members {
        member.assert_ended();
    }
    assert!(
        teardown.is_ok(),
        "job teardown must not depend on a second root kill: {teardown:?}"
    );
}

#[test]
fn native_windows_launch_kill_accepts_root_already_ended_by_job() {
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = node_spec("root");
    spec.arg(&marker);
    let launch = prepare(&spec).unwrap();
    let process = launch.process();
    launch.resume_after_attach(&process).unwrap();
    let members = identities(
        &ready(&marker, &process),
        creation(process.handle.as_raw_handle()),
    );
    launch
        .cleanup_after_shell_exit(&process, "fixture close")
        .unwrap();
    for member in &members {
        member.assert_ended();
    }
    assert_eq!(
        unsafe { TerminateProcess(process.handle.as_raw_handle(), 1) },
        0
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(ERROR_ACCESS_DENIED as i32)
    );
    assert!(
        process.kill().is_ok(),
        "an already ended retained process is a successful kill"
    );
}

#[test]
fn native_windows_launch_intermediate_exit_does_not_close_root_lease() {
    // Fail on the first violated invariant. Exercise the corrected fixture
    // repeatedly while the full suite's other libtest threads are active.
    for round in 1..=50 {
        assert_intermediate_exit_keeps_root_lease();
        eprintln!("intermediate-exit survival round {round}/50 passed");
    }
}

fn assert_intermediate_exit_keeps_root_lease() {
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = node_spec("root-independent");
    spec.arg(&marker);
    let launch = prepare(&spec).unwrap();
    let process = launch.process();
    launch.resume_after_attach(&process).unwrap();
    let members = identities(
        &ready(&marker, &process),
        creation(process.handle.as_raw_handle()),
    );
    assert_eq!(members.len(), 3);
    {
        let job = launch.job.lock().expect("fixture job mutex poisoned");
        let lease = job.as_ref().expect("fixture must have a native host lease");
        for member in &members {
            let mut in_host_job = 0;
            assert_ne!(
                unsafe {
                    IsProcessInJob(
                        member.handle.as_raw_handle(),
                        lease.as_raw_handle(),
                        &mut in_host_job,
                    )
                },
                0
            );
            assert_ne!(
                in_host_job, 0,
                "fixture member {} escaped the host lease",
                member.pid
            );
        }
    }
    // Only this retained fixture member is ended. Kernel job ownership does
    // not treat intermediate exit as an instruction to close the host lease.
    assert_ne!(
        unsafe { TerminateProcess(members[1].handle.as_raw_handle(), 1) },
        0
    );
    members[1].assert_ended();
    // The leaf has processed its parent's IPC closure and acknowledged it.
    // A default libuv fork would instead die when the middle's own job closes.
    let survived = ready(&directory.join("ready.json.leaf-survived"), &process);
    assert_eq!(survived["pids"], serde_json::json!([members[2].pid]));
    assert_eq!(
        unsafe { WaitForSingleObject(members[0].handle.as_raw_handle(), 0) },
        WAIT_TIMEOUT
    );
    assert_eq!(
        unsafe { WaitForSingleObject(members[2].handle.as_raw_handle(), 0) },
        WAIT_TIMEOUT
    );
    launch
        .cleanup_after_shell_exit(&process, "fixture close")
        .unwrap();
    for member in &members {
        member.assert_ended();
    }
}

#[test]
fn native_windows_launch_matches_command_argv_environment_cwd_and_bytes() {
    let cwd = scratch();
    let args = [
        "",
        "ordinary",
        "two words",
        "a\tb",
        "quote\"inside",
        "space tail\\",
        "a\\\\\"b",
        "żółć 🦀",
    ];
    let mut spec = node_spec("parity");
    spec.args(args)
        .current_dir(&cwd)
        .env("pAtH", std::env::var_os("PATH").unwrap())
        .env("TERMAL_NATIVE_VALUE", "first")
        .env("termal_native_value", "last żółć")
        .env("TERMAL_NATIVE_REMOVED", "set then removed")
        .env_remove("TERMAL_NATIVE_REMOVED")
        .env("TERMAL_NATIVE_UNICODE", "界");
    let mut command = std::process::Command::new("node.exe");
    command
        .arg(fixture())
        .arg("parity")
        .args(args)
        .current_dir(&cwd)
        .env("pAtH", std::env::var_os("PATH").unwrap())
        .env("TERMAL_NATIVE_VALUE", "first")
        .env("termal_native_value", "last żółć")
        .env("TERMAL_NATIVE_REMOVED", "set then removed")
        .env_remove("TERMAL_NATIVE_REMOVED")
        .env("TERMAL_NATIVE_UNICODE", "界");
    let expected = crate::host::command::reference_output(&mut command).unwrap();
    let (actual, status) = output(&spec, false);
    assert!(matches!(status, ContainmentStatus::Contained));
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
}

#[test]
fn native_windows_launch_matches_command_executable_resolution() {
    let directory = scratch();
    let executable = resolve_program(&LaunchSpec::new("node.exe")).unwrap();
    let executable = PathBuf::from(OsString::from_wide(&executable[..executable.len() - 1]));
    // Read the installed binary and own a disposable copy inside the repo.
    // Hard-link creation can require rights on a protected source executable.
    std::fs::copy(&executable, directory.join("node.exe")).unwrap();
    for program in [
        OsString::from("node"),
        directory.join("node").into_os_string(),
    ] {
        let mut spec = LaunchSpec::new(&program);
        spec.arg(fixture())
            .arg("parity")
            .env("PATH", &directory)
            .current_dir(&directory);
        let mut command = std::process::Command::new(&program);
        command
            .arg(fixture())
            .arg("parity")
            .env("PATH", &directory)
            .current_dir(&directory);
        let expected = crate::host::command::reference_output(&mut command).unwrap();
        let (actual, _) = output(&spec, false);
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.stderr, expected.stderr);
        assert_eq!(
            resolve_program(&spec).unwrap(),
            user_path(&directory.join("node.exe"), false).unwrap()
        );
    }
    let scratch_path = directory.0.clone();
    drop(directory);
    assert!(
        !scratch_path.exists(),
        "copied executable scratch must be removed"
    );
}

#[test]
fn native_windows_bounded_read_closes_job_after_ready_root_exit() {
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = node_spec("root");
    spec.arg(&marker);
    let mut members = Vec::new();
    let result = crate::run_bounded_read_windows_with_setup(
        &mut spec,
        Instant::now() + GUARD,
        4096,
        |process| {
            members = identities(
                &ready(&marker, process),
                creation(process.handle.as_raw_handle()),
            );
            process.kill()?;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(members.len(), 3);
    assert!(String::from_utf8_lossy(&result.stdout).contains("pids"));
    for member in &members {
        member.assert_ended();
    }
}

#[test]
fn native_windows_launch_rejects_normalized_batch_paths() {
    let directory = scratch();
    for filename in ["shim.cmd", "shim.bat"] {
        std::fs::write(directory.join(filename), "@echo unsafe\r\n").unwrap();
    }
    for filename in ["shim.cmd.", "shim.cmd...", "shim.bat ", "shim.bat. "] {
        for program in [
            OsString::from(filename),
            directory.join(filename).into_os_string(),
        ] {
            let mut spec = LaunchSpec::new(program);
            spec.env("PATH", &directory).arg("& unsafe argument");
            let error = match prepare(&spec) {
                Err(error) => error,
                Ok(_) => panic!("batch spelling was admitted: {filename}"),
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("batch shims"), "{error}");
        }
    }
}

#[test]
fn native_windows_launch_reports_unavailable_and_still_runs_command() {
    let (actual, status) = output(&node_spec("parity"), true);
    assert!(
        matches!(status, ContainmentStatus::Unavailable { reason } if reason.contains("forced job setup unavailable"))
    );
    assert_eq!(actual.status.code(), Some(37));
    assert!(!actual.stdout.is_empty());
}

#[test]
fn native_windows_launch_nonmember_lease_keeps_root_termination_available() {
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = node_spec("hold");
    spec.arg(&marker);
    let launch = prepare_inner(&spec, true, false).unwrap();
    let process = launch.process();
    {
        let mut lease = launch.job.lock().unwrap();
        *lease = Some(create_job().unwrap());
        assert_eq!(
            membership_failure(&mut lease, process.handle.as_raw_handle()).as_deref(),
            Some("root is not a member of the launch job")
        );
        assert!(lease.is_none());
    }
    launch.resume_after_attach(&process).unwrap();
    let members = identities(
        &ready(&marker, &process),
        creation(process.handle.as_raw_handle()),
    );
    launch.kill(&process, "nonmember fixture").unwrap();
    process
        .wait_timeout(GUARD)
        .unwrap()
        .expect("uncontained root ended");
    members[0].assert_ended();
}

#[test]
fn native_windows_launch_forced_atomic_refusal_uses_fresh_job() {
    let mut launch = prepare_inner(&node_spec("parity"), false, true).unwrap();
    let process = launch.process();
    let observer = launch.refused_job_observer.take().unwrap();
    {
        let lease = launch.job.lock().unwrap();
        let fresh = lease.as_ref().unwrap();
        assert_eq!(
            unsafe { CompareObjectHandles(observer.as_raw_handle(), fresh.as_raw_handle()) },
            0
        );
        let mut in_fresh = 0;
        assert_ne!(
            unsafe {
                IsProcessInJob(
                    process.handle.as_raw_handle(),
                    fresh.as_raw_handle(),
                    &mut in_fresh,
                )
            },
            0
        );
        assert_ne!(in_fresh, 0);
        let mut in_refused = 0;
        assert_ne!(
            unsafe {
                IsProcessInJob(
                    process.handle.as_raw_handle(),
                    observer.as_raw_handle(),
                    &mut in_refused,
                )
            },
            0
        );
        assert_eq!(in_refused, 0);
    }
    drop(observer);
    assert!(matches!(launch.containment(), ContainmentStatus::Contained));
    launch.resume_after_attach(&process).unwrap();
    assert_eq!(
        process.wait_timeout(GUARD).unwrap().unwrap().code(),
        Some(37)
    );
    launch
        .cleanup_after_shell_exit(&process, "forced fallback fixture")
        .unwrap();
}

#[test]
fn native_windows_launch_does_not_inherit_unrelated_handle() {
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let unrelated = owned(unsafe { CreateEventW(&security, 1, 1, null()) }).unwrap();
    let launch = prepare(&node_spec("parity")).unwrap();
    let process = launch.process();
    let mut duplicate = null_mut();
    let duplicated = unsafe {
        DuplicateHandle(
            process.handle.as_raw_handle(),
            unrelated.as_raw_handle(),
            GetCurrentProcess(),
            &mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if duplicated != 0 {
        // Numeric handle values may collide. Compare the kernel objects, not
        // the number or the successful duplication of some unrelated object.
        let duplicate = owned(duplicate).unwrap();
        assert_eq!(
            unsafe { CompareObjectHandles(unrelated.as_raw_handle(), duplicate.as_raw_handle()) },
            0
        );
    }
    // Drop terminates the never-resumed process using its original handle.
}

#[test]
fn native_windows_launch_serializes_stdio_with_a_concurrent_standard_child() {
    let directory = scratch();
    let marker = directory.join("legacy-ready.json");
    let (launch, mut legacy, legacy_identity) = std::thread::scope(|scope| {
        let release = crate::tests::phase_sync::ReleaseGateOnDrop::new();
        let legacy_gate = release.gate();
        let legacy_marker = marker.clone();
        let (attempt_tx, attempt_rx) = std::sync::mpsc::channel();
        let legacy = scope.spawn(move || {
            crate::tests::phase_sync::wait_for_gate(&legacy_gate, true);
            assert!(crate::host::command::inheritance_is_locked());
            attempt_tx.send(()).unwrap();
            let mut command = crate::Command::new("node.exe");
            command
                .arg(fixture())
                .arg("hold")
                .arg(legacy_marker)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let child = command.spawn().unwrap();
            let identity = Identity::capture(child.id(), creation(child.as_raw_handle()));
            (child, identity)
        });
        let launch = prepare_with_hook(&node_spec("parity"), false, false, |handles| {
            for &handle in handles {
                let mut flags = 0;
                assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
                assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
            }
            release.release();
            attempt_rx.recv_timeout(GUARD).unwrap();
        })
        .unwrap();
        let (legacy, legacy_identity) = legacy.join().unwrap();
        (launch, legacy, legacy_identity)
    });
    let process = launch.process();
    ready(&marker, &process);
    let mut stdout = process.take_stdout().unwrap();
    let (eof_tx, eof_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        eof_tx.send(stdout.read_to_end(&mut bytes)).unwrap();
    });
    launch.resume_after_attach(&process).unwrap();
    process.wait_timeout(GUARD).unwrap().unwrap();
    launch
        .cleanup_after_shell_exit(&process, "overlap fixture")
        .unwrap();
    // EOF must arrive independently of the unrelated, still-running std child.
    assert!(eof_rx.recv_timeout(GUARD).unwrap().unwrap() > 0);
    assert!(legacy.try_wait().unwrap().is_none());
    reader.join().unwrap();
    legacy.kill().unwrap();
    legacy.wait().unwrap();
    legacy_identity.assert_ended();
}

#[test]
fn host_windows_command_capture_releases_the_lock_before_waiting() {
    for reference in [false, true] {
        let directory = scratch();
        let marker = directory.join("capture-ready.json");
        let output_marker = marker.clone();
        let first = std::thread::spawn(move || {
            if reference {
                let mut command = std::process::Command::new("node.exe");
                command.arg(fixture()).arg("hold").arg(output_marker);
                return crate::host::command::reference_output(&mut command).unwrap();
            }
            crate::Command::new("node.exe")
                .arg(fixture())
                .arg("hold")
                .arg(output_marker)
                .output()
                .unwrap()
        });
        let deadline = Instant::now() + GUARD;
        let receipt: serde_json::Value = loop {
            if let Ok(bytes) = std::fs::read(&marker) {
                break serde_json::from_slice(&bytes).unwrap();
            }
            assert!(Instant::now() < deadline, "capture readiness receipt");
            std::thread::sleep(Duration::from_millis(10));
        };
        let identities = identities(&receipt, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            let result = crate::Command::new("node.exe")
                .arg(fixture())
                .arg("parity")
                .output();
            let _ = tx.send(result);
        });
        let result = rx
            .recv_timeout(GUARD)
            .expect("spawn blocked behind another child's output")
            .unwrap();
        assert_eq!(result.status.code(), Some(37));
        assert_eq!(
            unsafe { WaitForSingleObject(identities[0].handle.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        assert_ne!(
            unsafe { TerminateProcess(identities[0].handle.as_raw_handle(), 1) },
            0
        );
        identities[0].assert_ended();
        first.join().unwrap();
        second.join().unwrap();
    }
}

#[test]
fn native_windows_launch_wait_distinguishes_final_259_from_still_active() {
    let mut spec = LaunchSpec::new("powershell.exe");
    spec.args(["-NoProfile", "-NonInteractive", "-Command", "exit 259"]);
    let launch = prepare(&spec).unwrap();
    let process = launch.process();
    assert!(process.try_wait().unwrap().is_none());
    launch.resume_after_attach(&process).unwrap();
    assert_eq!(
        process.wait_timeout(GUARD).unwrap().unwrap().code(),
        Some(259)
    );
    assert_eq!(
        process
            .wait_timeout(Duration::ZERO)
            .unwrap()
            .unwrap()
            .code(),
        Some(259)
    );
}

#[test]
fn native_windows_work_spec_matches_adapter_interpreter_and_environment() {
    for binary in [
        std::env::current_exe().unwrap(),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/tests/fixtures/engram-control-fixture.ps1"),
    ] {
        for context in [None, Some("reviewer context".to_owned())] {
            let connection = crate::EngramConnectionConfig {
                binary_path: binary.clone(),
                project_file: "C:/fixture/.engram-project".into(),
                home: "C:/fixture/store".into(),
                project_root: "C:/fixture".into(),
                actor_id: "fixture actor".into(),
                session_id: "fixture session".into(),
                actor_context: context,
            };
            let mut expected = crate::engram_host_command(
                &connection.binary_path,
                &connection.project_root,
                &connection.project_file,
                &connection.home,
                &std::env::current_dir().unwrap(),
            )
            .unwrap();
            crate::apply_engram_connection_environment(&mut expected, &connection);
            expected.current_dir(std::env::current_dir().unwrap());
            let actual =
                crate::work_read_launch_command(&connection, &std::env::current_dir().unwrap())
                    .unwrap();
            assert_eq!(actual.get_program(), expected.get_program());
            assert_eq!(
                actual.get_args().collect::<Vec<_>>(),
                expected.get_args().collect::<Vec<_>>()
            );
            assert_eq!(
                actual.get_envs().collect::<Vec<_>>(),
                expected.get_envs().collect::<Vec<_>>()
            );
            assert_eq!(actual.get_current_dir(), expected.get_current_dir());
        }
    }
}

#[test]
fn native_windows_launch_store_powershell_policy_is_explicit() {
    let mut discover = LaunchSpec::new("powershell.exe");
    discover.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "(Get-AppxPackage -Name Microsoft.PowerShell | Select-Object -First 1).InstallLocation",
    ]);
    let (discovery, _) = output(&discover, false);
    assert!(
        discovery.status.success(),
        "Store package discovery failed: {}",
        String::from_utf8_lossy(&discovery.stderr)
    );
    let location = String::from_utf8(discovery.stdout).unwrap();
    let location = location.trim();
    if location.is_empty() {
        eprintln!(
            "NOT APPLICABLE: Microsoft.PowerShell Store package is not installed for this Windows user"
        );
        return;
    }
    let pwsh = PathBuf::from(location).join("pwsh.exe");
    assert!(pwsh.is_file(), "installed Store package has no pwsh.exe");
    let directory = scratch();
    let marker = directory.join("ready.json");
    let mut spec = LaunchSpec::new(&pwsh);
    spec.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "& $env:TERMAL_NATIVE_NODE $env:TERMAL_NATIVE_FIXTURE root $env:TERMAL_NATIVE_READY",
    ])
    .env(
        "TERMAL_NATIVE_NODE",
        OsString::from_wide(
            &resolve_program(&LaunchSpec::new("node.exe"))
                .unwrap()
                .into_iter()
                .take_while(|unit| *unit != 0)
                .collect::<Vec<_>>(),
        ),
    )
    .env("TERMAL_NATIVE_FIXTURE", fixture())
    .env("TERMAL_NATIVE_READY", &marker)
    .current_dir(root());
    let launch = prepare(&spec).unwrap();
    let process = launch.process();
    assert!(
        matches!(launch.containment(), ContainmentStatus::ContainedWithPackagedIdentityChanged { package_full_name } if package_full_name.starts_with("Microsoft.PowerShell_")),
        "{:?}",
        launch.containment()
    );
    launch.resume_after_attach(&process).unwrap();
    let earliest = creation(process.handle.as_raw_handle());
    let mut members = identities(&ready(&marker, &process), earliest);
    for member in &members {
        assert!(
            package(member.handle.as_raw_handle()).unwrap().is_some(),
            "policy must retain package identity in descendants"
        );
        let mut in_job = 0;
        assert_ne!(
            unsafe {
                IsProcessInJob(
                    member.handle.as_raw_handle(),
                    launch.job.lock().unwrap().as_ref().unwrap().as_raw_handle(),
                    &mut in_job,
                )
            },
            0
        );
        assert_ne!(in_job, 0);
    }
    members.push(Identity::capture(process.id(), earliest));
    assert_eq!(members.len(), 4);
    launch
        .cleanup_after_shell_exit(&process, "Store fixture")
        .unwrap();
    for member in &members {
        member.assert_ended();
    }
}

#[test]
fn prepared_launch_drop_recovers_poisoned_mutex() {
    for poison_job in [true, false] {
        let directory = scratch();
        let marker = directory.join(format!("unused-{poison_job}.json"));
        let mut spec = node_spec("root-independent");
        spec.arg(&marker);
        let launch = prepare(&spec).expect("prepare unresumed launch");
        let process = launch.process();

        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if poison_job {
                let _guard = launch.job.lock().unwrap();
                panic!("poison launch job mutex");
            } else {
                let _guard = launch.thread.lock().unwrap();
                panic!("poison launch thread mutex");
            }
        }));
        assert!(poisoned.is_err());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _launch = launch;
            panic!("outer unwind while unresumed launch is live");
        }));
        assert!(unwind.is_err());

        assert!(
            process.try_wait().expect("inspect child exit").is_some(),
            "unresumed child should be terminated and waited when PreparedLaunch drops after poison"
        );
    }
}
