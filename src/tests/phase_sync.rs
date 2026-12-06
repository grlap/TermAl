//! Event-driven fixture waits. The limit diagnoses deadlocks, not performance.
//! Also owns captured-stderr subprocess lifetimes, including drain and teardown.

use super::*;

pub(super) use crate::TEST_PHASE_DEADLOCK_GUARD as DEADLOCK_GUARD;

/// A production wait that a test puts out of reach. Code that follows it does
/// not return within the guard, so the guard reports it as a hang and no test
/// has to measure how long the other path took.
pub(super) const BEYOND_DEADLOCK_GUARD: Duration = DEADLOCK_GUARD.saturating_mul(60);

/// Sets the flag a test holds a worker on and wakes the worker. A guard calls
/// this while a failed test is unwinding, where a second panic would abort the
/// whole test process and lose every other result of the run, so a poisoned gate
/// still opens.
pub(super) fn set_gate(gate: &(Mutex<bool>, Condvar), value: bool) {
    *gate
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = value;
    gate.1.notify_all();
}

/// Opens a fixture's one-shot start gate on normal release or assertion unwind.
/// Keep this owner inside the driving `thread::scope` closure so it drops
/// before the scope joins workers waiting on the cloned gate.
/// For a worker's arrival signal, move the owner into that worker instead:
/// returning early or panicking then also releases its waiting peer.
pub(crate) struct ReleaseGateOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl ReleaseGateOnDrop {
    pub(crate) fn new() -> Self {
        Self(Arc::new((Mutex::new(false), Condvar::new())))
    }

    pub(crate) fn gate(&self) -> Arc<(Mutex<bool>, Condvar)> {
        self.0.clone()
    }

    pub(crate) fn release(&self) {
        set_gate(&self.0, true);
    }
}

impl Drop for ReleaseGateOnDrop {
    fn drop(&mut self) {
        self.release();
    }
}

/// Starts every job at the same boundary and joins every started worker, even
/// if constructing a later job panics. Prepare fallible inputs in the iterator,
/// before returning a job: a failed preparation must not strand a rendezvous.
pub(crate) fn run_concurrently<F, T>(jobs: impl IntoIterator<Item = F>) -> Vec<T>
where
    F: FnOnce() -> T + Send,
    T: Send,
{
    std::thread::scope(|scope| {
        let release = ReleaseGateOnDrop::new();
        let (ready_tx, ready_rx) = mpsc::channel();
        let mut workers = Vec::new();
        for job in jobs {
            let gate = release.gate();
            let ready = ready_tx.clone();
            workers.push(scope.spawn(move || {
                let _ = ready.send(());
                wait_for_gate(&gate, true);
                job()
            }));
        }
        drop(ready_tx);
        for _ in &workers {
            receive(&ready_rx, "concurrent fixture worker ready");
        }
        release.release();
        workers
            .into_iter()
            .map(|worker| match worker.join() {
                Ok(value) => value,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

#[test]
fn concurrent_fixture_joins_started_jobs_when_later_preparation_panics() {
    let finished = std::sync::atomic::AtomicUsize::new(0);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_concurrently((0..2).map(|index| {
            assert_eq!(index, 0, "original preparation failure");
            let finished = &finished;
            move || {
                finished.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }));
    let panic = result.expect_err("preparing the second job must fail");
    let message = panic.downcast_ref::<String>().unwrap();
    assert!(message.contains("original preparation failure"));
    assert_eq!(finished.load(Ordering::SeqCst), 1);
}

#[test]
fn concurrent_fixture_preserves_a_worker_panic_and_joins_its_sibling() {
    let finished = std::sync::atomic::AtomicUsize::new(0);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_concurrently((0..2).map(|index| {
            let finished = &finished;
            move || {
                if index == 0 {
                    panic!("original worker failure");
                }
                finished.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }));
    let panic = result.expect_err("the worker failure must propagate");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"original worker failure")
    );
    assert_eq!(finished.load(Ordering::SeqCst), 1);
}

#[test]
fn failed_fixture_participant_releases_a_sibling_before_the_rendezvous() {
    let (finished_tx, finished_rx) = mpsc::channel();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        std::thread::scope(|scope| {
            let arrival = ReleaseGateOnDrop::new();
            let gate = arrival.gate();
            scope.spawn(move || {
                wait_for_gate(&gate, true);
                finished_tx.send(()).unwrap();
            });
            let failed = scope.spawn(move || {
                let _arrival = arrival;
                panic!("original participant failed before arrival");
            });
            std::panic::resume_unwind(failed.join().unwrap_err());
        });
    }));
    let panic = result.expect_err("the participant's original failure must survive");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"original participant failed before arrival")
    );
    receive(&finished_rx, "sibling released by the failed participant");
}

#[test]
fn release_owner_keeps_workers_parked_until_the_explicit_start() {
    std::thread::scope(|scope| {
        let release = ReleaseGateOnDrop::new();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        for _ in 0..2 {
            let gate = release.gate();
            let entered = entered_tx.clone();
            let finished = finished_tx.clone();
            scope.spawn(move || {
                entered.send(()).unwrap();
                wait_for_gate(&gate, true);
                finished.send(()).unwrap();
            });
        }
        for _ in 0..2 {
            receive(&entered_rx, "worker ready for the owned start gate");
        }
        assert!(matches!(
            finished_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release.release();
        for _ in 0..2 {
            receive(&finished_rx, "worker released by the explicit start");
        }
    });
}

#[test]
fn release_owner_opens_before_scoped_join_and_preserves_the_original_panic() {
    for poison in [false, true] {
        let (finished_tx, finished_rx) = mpsc::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|scope| {
                let release = ReleaseGateOnDrop::new();
                let gate = release.gate();
                let (entered_tx, entered_rx) = mpsc::channel();
                scope.spawn(move || {
                    entered_tx.send(()).unwrap();
                    wait_for_gate(&gate, true);
                    finished_tx.send(()).unwrap();
                });
                receive(&entered_rx, "worker ready before driver assertion unwind");
                let gate = release.gate();
                let _poison = poison.then(|| gate.0.lock().unwrap());
                panic!("original driver assertion");
            });
        }));
        let payload = result.expect_err("the driver assertion must survive cleanup");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"original driver assertion")
        );
        receive(
            &finished_rx,
            "worker completed before the scope returned its panic",
        );
    }
}

/// How long a gate may stay closed. A test can legitimately hold a worker across
/// a slow host's boot, so this only detects a hang: well above the phase waits,
/// because a regression can park the test thread itself on a gate, or park a
/// worker holding what the test thread is waiting for. Without a limit the test
/// would never end and the run would save no results.
const GATE_HANG_LIMIT: Duration = Duration::from_secs(600);

/// Holds a worker until the flag reads `value`.
#[track_caller]
pub(crate) fn wait_for_gate(gate: &(Mutex<bool>, Condvar), value: bool) {
    wait_for_gate_within(gate, value, GATE_HANG_LIMIT);
}

/// Panics past `limit` with the gate's lock released, so the failure doesn't
/// poison the gate its cleanup guard is about to open.
#[track_caller]
pub(super) fn wait_for_gate_within(gate: &(Mutex<bool>, Condvar), value: bool, limit: Duration) {
    let deadline = std::time::Instant::now() + limit;
    let mut flag = gate
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while *flag != value {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            drop(flag);
            panic!("a test gate stayed closed for {limit:?}: something is hung");
        }
        flag = gate
            .1
            .wait_timeout(flag, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// Drains stderr from spawn onward and owns every waiter until teardown. Unlike
/// an exit-only assertion, this owner also kills/reaps on timeout or unwind.
pub(super) struct CapturedStderrProcess {
    process: Arc<SharedChild>,
    exit_rx: mpsc::Receiver<std::io::Result<std::process::ExitStatus>>,
    waiter: Option<std::thread::JoinHandle<()>>,
    reader: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>,
}

impl CapturedStderrProcess {
    pub(super) fn spawn(command: &mut Command) -> Self {
        command.stdout(Stdio::null()).stderr(Stdio::piped());
        let process = Arc::new(
            host_command::spawn_shared(command).expect("spawn captured diagnostic process"),
        );
        let (exit_tx, exit_rx) = mpsc::channel();
        let mut owner = Self {
            process,
            exit_rx,
            waiter: None,
            reader: None,
        };
        let mut stderr = owner.process.take_stderr().expect("diagnostic stderr pipe");
        owner.reader = Some(std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes)?;
            Ok(bytes)
        }));
        let process = owner.process.clone();
        owner.waiter = Some(std::thread::spawn(move || {
            let _ = exit_tx.send(process.wait());
        }));
        owner
    }

    #[track_caller]
    pub(super) fn wait_with_stderr(self, phase: &str) -> (std::process::ExitStatus, String) {
        let (status, bytes) = self
            .wait_with_limit(DEADLOCK_GUARD, phase)
            .unwrap_or_else(|error| panic!("{error}"));
        (
            status,
            String::from_utf8(bytes).expect("diagnostic stderr should be UTF-8"),
        )
    }

    pub(super) fn wait_with_limit(
        mut self,
        limit: Duration,
        phase: &str,
    ) -> std::result::Result<(std::process::ExitStatus, Vec<u8>), String> {
        let exit = self.exit_rx.recv_timeout(limit);
        if !matches!(&exit, Ok(Ok(_))) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
        self.waiter
            .take()
            .unwrap()
            .join()
            .map_err(|_| format!("{phase}: exit waiter panicked"))?;
        let bytes = self
            .reader
            .take()
            .unwrap()
            .join()
            .map_err(|_| format!("{phase}: stderr reader panicked"))?
            .map_err(|error| format!("{phase}: stderr read failed: {error}"))?;
        let status = exit
            .map_err(|error| {
                format!(
                    "{phase}: exit was not published: {error}; stderr: {}",
                    String::from_utf8_lossy(&bytes)
                )
            })?
            .map_err(|error| format!("{phase}: process wait failed: {error}"))?;
        Ok((status, bytes))
    }
}

impl Drop for CapturedStderrProcess {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn captured_process_fixture(mode: &str) -> CapturedStderrProcess {
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("{module}::captured_stderr_fixture_child"),
            "--nocapture",
        ])
        .env("TERMAL_TEST_CAPTURED_STDERR", mode)
        .stdin(Stdio::piped());
    CapturedStderrProcess::spawn(&mut command)
}

#[test]
fn captured_stderr_fixture_child() {
    let Ok(mode) = std::env::var("TERMAL_TEST_CAPTURED_STDERR") else {
        return;
    };
    if mode == "large-output" {
        // Far beyond common pipe capacities: waiting before draining deadlocks.
        std::io::stderr()
            .write_all(&vec![b'x'; 1024 * 1024])
            .unwrap();
    } else {
        assert_eq!(mode, "parked");
        let mut byte = [0];
        let _ = std::io::stdin().read(&mut byte);
    }
}

#[test]
fn captured_stderr_drains_output_larger_than_a_pipe_before_exit() {
    let (status, stderr) =
        captured_process_fixture("large-output").wait_with_stderr("large stderr probe");
    assert!(status.success());
    assert_eq!(stderr.len(), 1024 * 1024);
    assert!(stderr.bytes().all(|byte| byte == b'x'));
}

#[test]
fn captured_stderr_timeout_kills_and_reaps_without_waiting_for_natural_exit() {
    let owner = captured_process_fixture("parked");
    let process = owner.process.clone();
    let result = owner.wait_with_limit(Duration::ZERO, "forced diagnostic timeout");
    assert!(result.unwrap_err().contains("forced diagnostic timeout"));
    assert!(process.try_wait().unwrap().is_some());
}

#[test]
fn captured_stderr_owner_reaps_and_joins_on_assertion_unwind() {
    let owner = captured_process_fixture("parked");
    let process = owner.process.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _owner = owner;
        panic!("synthetic assertion failure while diagnostic process is owned");
    }));
    assert!(result.is_err());
    assert!(process.try_wait().unwrap().is_some());
}

/// An external work-context fixture stays in flight until its owning test
/// releases it. Dropping the owner releases both current and subsequent reads.
pub(super) struct WorkContextGate {
    listener: std::net::TcpListener,
    peer: Option<std::net::TcpStream>,
    released_path: PathBuf,
}

impl WorkContextGate {
    pub(super) fn new(root: &FsPath) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let executable = std::env::current_exe().unwrap();
        let filter = format!("{}::work_context_release_child", module_path!());
        let filter = filter.split_once("::").unwrap().1;
        #[cfg(windows)]
        let (path, script) = (
            root.join("work-context-gate.cmd"),
            format!(
                "@echo off\r\nset TERMAL_TEST_WORK_CONTEXT_GATE={endpoint}\r\n\"{}\" --exact {filter} --nocapture\r\n",
                executable.display()
            ),
        );
        #[cfg(not(windows))]
        let (path, script) = (
            root.join("work-context-gate.sh"),
            format!(
                "#!/bin/sh\nexport TERMAL_TEST_WORK_CONTEXT_GATE={endpoint}\nexec '{}' --exact {filter} --nocapture\n",
                executable.to_string_lossy().replace('\'', "'\\''")
            ),
        );
        fs::write(path, script).unwrap();
        Self {
            listener,
            peer: None,
            released_path: root.join("work-context-released"),
        }
    }

    pub(super) fn wait(&mut self) {
        let publication = PollGuard::new();
        let mut peer = loop {
            match self.listener.accept() {
                Ok((peer, _)) => break peer,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    publication.wait("work-context fixture TCP readiness")
                }
                Err(error) => panic!("work-context fixture accept failed: {error}"),
            }
        };
        // On Windows a socket accepted from the non-blocking listener is
        // non-blocking too: a fixture that has connected but not yet sent its
        // ready byte would fail the read at once instead of being waited for.
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(DEADLOCK_GUARD)).unwrap();
        let mut ready = [0];
        peer.read_exact(&mut ready)
            .expect("work-context fixture entered its release gate");
        assert_eq!(ready, [1]);
        self.peer = Some(peer);
    }

    pub(super) fn release(&mut self) {
        fs::write(&self.released_path, "released").unwrap();
        if let Some(peer) = self.peer.take() {
            peer.shutdown(std::net::Shutdown::Both).unwrap();
        }
    }
}

impl Drop for WorkContextGate {
    fn drop(&mut self) {
        let _ = fs::write(&self.released_path, "released");
        if let Some(peer) = self.peer.take() {
            let _ = peer.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[test]
fn work_context_release_child() {
    let Ok(endpoint) = std::env::var("TERMAL_TEST_WORK_CONTEXT_GATE") else {
        return;
    };
    let mut peer = std::net::TcpStream::connect(endpoint).unwrap();
    peer.write_all(&[1]).unwrap();
    // No timer expiry: an explicit release or owner unwind closes the socket.
    let mut release = [0];
    let _ = peer.read(&mut release);
}

/// Fallback for fixture state that has no notification channel. Callers must
/// check a published predicate on every iteration; elapsed time never means
/// success. Prefer `receive` or a state subscription when one is available.
pub(super) struct PollGuard(std::time::Instant);

impl PollGuard {
    pub(super) fn new() -> Self {
        Self(std::time::Instant::now())
    }

    #[track_caller]
    pub(super) fn wait(&self, phase: impl std::fmt::Display) {
        assert!(
            self.0.elapsed() < DEADLOCK_GUARD,
            "fixture phase `{phase}` has not published readiness after {:?}",
            self.0.elapsed()
        );
        // Back off repeated observations, not a delay assumed to complete work.
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A process with no natural timer expiry. The retained input pipe keeps its
/// read blocked; Drop kills/reaps it even when an assertion unwinds the test.
#[must_use = "retain the owner until after every process-lifetime assertion"]
pub(super) struct ParkedProcess {
    pub(super) process: Arc<SharedChild>,
    _input: std::process::ChildStdin,
}

impl ParkedProcess {
    pub(super) fn spawn() -> Self {
        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("cmd");
            command.args(["/D", "/C", "set /p fixture_blocked="]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sh");
            command.args(["-c", "read fixture_blocked"]);
            command
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().expect("parked fixture stdin");
        Self {
            process: Arc::new(SharedChild::new(child).unwrap()),
            _input: input,
        }
    }
}

impl Drop for ParkedProcess {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn parked_process_requires_termination_before_exit_can_be_observed() {
    let owner = ParkedProcess::spawn();
    // Negative observation: omitting cleanup must not publish an exit while
    // the owner retains the input pipe. No timeout can release that pipe.
    assert!(
        wait_for_shared_child_exit_timeout(
            &owner.process,
            Duration::from_millis(10),
            "retained parked fixture without termination",
        )
        .unwrap()
        .is_none()
    );
    owner.process.kill().unwrap();
    process_exit(&owner.process, "explicitly terminated parked fixture");
}

#[test]
fn parked_process_owner_reaps_on_assertion_unwind() {
    let owner = ParkedProcess::spawn();
    let process = owner.process.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _owner = owner;
        panic!("synthetic assertion failure before process termination");
    }));
    assert!(result.is_err());
    assert!(process.try_wait().unwrap().is_some());
}

/// Wait for the OS exit publication, not a latency budget after `kill` returns.
#[track_caller]
pub(super) fn process_exit(process: &Arc<SharedChild>, phase: &str) -> std::process::ExitStatus {
    let child = process.clone();
    let (sender, receiver) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = sender.send(child.wait());
    });
    let status = receive(&receiver, phase).expect("fixture process wait should succeed");
    waiter.join().expect("fixture process waiter should finish");
    status
}

#[track_caller]
pub(super) fn receive<T>(receiver: &mpsc::Receiver<T>, phase: &str) -> T {
    receive_result(receiver, phase).expect("fixture publisher disconnected")
}

/// Preserves channel-disconnect assertions at call sites that match a Result.
#[track_caller]
pub(crate) fn receive_result<T>(
    receiver: &mpsc::Receiver<T>,
    phase: &str,
) -> Result<T, mpsc::RecvError> {
    match receive_before_cleanup(receiver, phase) {
        Ok(value) => Ok(value),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
        Err(error) => panic!("fixture phase `{phase}` did not complete: {error}"),
    }
}

/// Cleanup-sensitive tests release/join their fixture before asserting this
/// result. Keep timeout as an error here so that cleanup still runs.
#[track_caller]
pub(super) fn receive_before_cleanup<T>(
    receiver: &mpsc::Receiver<T>,
    phase: &str,
) -> Result<T, mpsc::RecvTimeoutError> {
    let started = std::time::Instant::now();
    let result = receiver.recv_timeout(DEADLOCK_GUARD);
    if let Err(error) = &result {
        eprintln!(
            "fixture phase `{phase}` failed after {:?}: {error}",
            started.elapsed()
        );
    }
    result
}

/// The environment variable through which each process of a Windows
/// process-tree fixture names itself, as a comma-separated PID list, so the
/// test can wait for every one of them before removing its temp root. Set by
/// src/tests/fixtures/engram-doctor-pipe-fixture.ps1 and the descendant script
/// that `prepare_engram_control_process_tree_fixture` writes; read here.
pub(super) const TEST_FIXTURE_TREE_PIDS_ENV: &str = "TERMAL_TEST_FIXTURE_TREE_PIDS";

/// Self-exec target for process-tree fixtures. Readiness is acknowledged by the
/// parent test before stdout releases the control fixture's startup handshake.
#[test]
fn parked_control_descendant() {
    let Ok(endpoint) = std::env::var("TERMAL_TEST_DESCENDANT_ENDPOINT") else {
        return;
    };
    let mut stream = std::net::TcpStream::connect(endpoint).expect("connect descendant readiness");
    stream.set_read_timeout(Some(DEADLOCK_GUARD)).unwrap();
    stream.write_all(&std::process::id().to_be_bytes()).unwrap();
    // The fixture processes above this one that named themselves, so the
    // test can wait for every process of the tree before removing its root.
    let ancestors: Vec<u32> = std::env::var(TEST_FIXTURE_TREE_PIDS_ENV)
        .unwrap_or_default()
        .split(',')
        .filter(|pid| !pid.trim().is_empty())
        .map(|pid| pid.trim().parse().expect("fixture tree PID should parse"))
        .collect();
    let count = u32::try_from(ancestors.len()).expect("fixture tree should be small");
    stream.write_all(&count.to_be_bytes()).unwrap();
    for pid in ancestors {
        stream.write_all(&pid.to_be_bytes()).unwrap();
    }
    let mut ready = [0];
    stream
        .read_exact(&mut ready)
        .expect("parent should acquire the descendant probe");
    assert_eq!(ready, [1]);
    println!("termal-descendant-ready");
    std::io::stdout().flush().unwrap();
    stream.set_read_timeout(None).unwrap();
    // No natural lifetime: only production tree cleanup (or parent test
    // teardown closing this socket after an assertion failure) releases us.
    let _ = stream.read(&mut ready);
}
