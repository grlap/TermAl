// Shared finite read-command transport, introduced for host freeze and Work
// reads. Owns child/group and bounded pipe observation, not caller authority,
// command construction or response parsing. Shared by pinned Git and other host-owned reads.

#[cfg(windows)]
use crate::engram::host_adapter::ENGRAM_CALL_WARNING_AFTER;
#[cfg(not(windows))]
use crate::engram::host_adapter::engram_command;
use crate::engram::host_adapter::warn_slow_engram_call;
#[cfg(any(not(windows), test))]
use crate::host;
#[cfg(any(not(windows), test))]
use crate::host::command::Command;
#[cfg(not(windows))]
use crate::host_reads::bounded_read::cleanup::{
    UnixBoundedReadGroup, admit_bounded_read_group, finish_bounded_read_group,
};
#[cfg(not(windows))]
use crate::host_reads::bounded_read::retained::{
    BoundedReadReapState, remove_reaped_bounded_read, retain_unresolved_bounded_read,
};
use crate::host_reads::capture_lifetime::{
    capture_deadline, check_capture_cancellation, check_capture_stopped,
    current_capture_cancellation, register_capture_child,
};
#[cfg(not(windows))]
use crate::terminal::terminal_process_group_id;
#[cfg(any(not(windows), test))]
use crate::terminal::{TerminalProcessTree, configure_terminal_process_tree};
#[cfg(windows)]
use crate::windows_native;
#[cfg(windows)]
use anyhow::bail;
use anyhow::{Context, Result};
#[cfg(any(not(windows), test))]
use shared_child::SharedChild;
use std::io::{self, Write};
#[cfg(not(windows))]
use std::path::Path as FsPath;
#[cfg(any(not(windows), test))]
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
#[derive(Debug)]
pub(crate) struct BoundedReadFailure {
    pub(crate) stage: &'static str,
    pub(crate) kind: String,
    pub(crate) elapsed: Duration,
    pub(crate) launch_lock_wait: Option<Duration>,
    pub(crate) read_expired_at_return: Option<bool>,
    pub(crate) cleanup_certified: Option<bool>,
    #[cfg(all(windows, test))]
    launch_lock_holders: String,
    pub(crate) detail: String,
    /// Where each pipe reader stood when its bytes did not arrive.
    pub(crate) pipe_readers: Option<String>,
}

impl std::fmt::Display for BoundedReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "read_expired_at_return={:?} cleanup_certified={:?}; ",
            self.read_expired_at_return, self.cleanup_certified
        )?;
        let lock_wait = self.launch_lock_wait.map_or_else(
            || "unobserved".to_owned(),
            |wait| wait.as_millis().to_string(),
        );
        #[cfg(all(windows, test))]
        {
            write!(
                f,
                "bounded read stage={} kind={} elapsed_ms={} lock_wait_ms={}: {}",
                self.stage,
                self.kind,
                self.elapsed.as_millis(),
                lock_wait,
                self.detail
            )?;
            if let Some(readers) = &self.pipe_readers {
                write!(f, "; pipe_readers={readers}")?;
            }
            write!(f, "; {}", self.launch_lock_holders)
        }
        #[cfg(not(all(windows, test)))]
        {
            write!(
                f,
                "bounded read stage={} kind={} elapsed_ms={} lock_wait_ms={}: {}",
                self.stage,
                self.kind,
                self.elapsed.as_millis(),
                lock_wait,
                self.detail
            )?;
            if let Some(readers) = &self.pipe_readers {
                write!(f, "; pipe_readers={readers}")?;
            }
            Ok(())
        }
    }
}

impl std::error::Error for BoundedReadFailure {}

// Cleanup is part of owning a launched capture, even after its read budget
// expires. One deadline per command: an error path must not renew the floor.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct BoundedReadCleanup {
    pub(crate) deadline: Option<std::time::Instant>,
}

#[cfg(any(windows, test))]
impl BoundedReadCleanup {
    pub(crate) fn deadline(
        &mut self,
        read_deadline: std::time::Instant,
        entered: std::time::Instant,
    ) -> std::time::Instant {
        *self
            .deadline
            .get_or_insert_with(|| read_deadline.max(entered + Duration::from_secs(1)))
    }
}

#[cfg(all(windows, test))]
thread_local! {
    // Consume only after a real child has launched and its test setup ran.
    // Expiry is the injected failure, never a performance/success oracle.
    pub(crate) static TEST_BOUNDED_READ_DEADLINE_AFTER_SETUP: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct BoundedReadObservation {
    pub(crate) started: std::time::Instant,
    warning_operation: Option<String>,
    complete_stderr_limit: Option<usize>,
    pub(crate) warned: bool,
    pub(crate) stage: &'static str,
    pub(crate) launch_lock_wait: Option<Duration>,
    pub(crate) read_deadline: Option<std::time::Instant>,
    pub(crate) cleanup_certified: Option<bool>,
    // Where the two pipe readers stood when collecting them failed.
    pipe_readers: Option<String>,
    #[cfg(all(windows, test))]
    lock_observation: host::command::telemetry::Observation,
}

impl BoundedReadObservation {
    pub(crate) fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            stage: "spawn",
            warning_operation: None,
            warned: false,
            complete_stderr_limit: None,
            // The legacy Windows Command path does not expose its lock wait.
            launch_lock_wait: if cfg!(windows) {
                None
            } else {
                Some(Duration::ZERO)
            },
            read_deadline: None,
            cleanup_certified: None,
            pipe_readers: None,
            #[cfg(all(windows, test))]
            lock_observation: host::command::telemetry::Observation::new(),
        }
    }

    fn warn_if_slow(&mut self) {
        if let Some(operation) = self.warning_operation.as_deref() {
            warn_slow_engram_call(self.started, &mut self.warned, operation);
        }
    }

    pub(crate) fn failure(&self, error: anyhow::Error) -> anyhow::Error {
        let kind = error
            .chain()
            .find_map(|cause| {
                if let Some(error) = cause.downcast_ref::<io::Error>() {
                    return Some(format!("{:?}", error.kind()));
                }
                cause
                    .downcast_ref::<mpsc::RecvTimeoutError>()
                    .map(|error| match error {
                        mpsc::RecvTimeoutError::Timeout => "TimedOut".to_owned(),
                        mpsc::RecvTimeoutError::Disconnected => "Disconnected".to_owned(),
                    })
            })
            .unwrap_or_else(|| "Other".to_owned());
        let detail = error.to_string();
        error.context(BoundedReadFailure {
            stage: self.stage,
            kind,
            elapsed: self.started.elapsed(),
            launch_lock_wait: self.launch_lock_wait,
            detail,
            read_expired_at_return: self
                .read_deadline
                .map(|deadline| std::time::Instant::now() >= deadline),
            cleanup_certified: self.cleanup_certified,
            pipe_readers: self.pipe_readers.clone().filter(|_| self.stage == "pipe"),
            #[cfg(all(windows, test))]
            launch_lock_holders: self.lock_observation.summary(),
        })
    }
}

#[cfg(windows)]
pub(crate) type BoundedReadCommand = windows_native::LaunchSpec;
#[cfg(not(windows))]
pub(crate) type BoundedReadCommand = Command;

// This is constructed at the read caller, rather than copying opaque Command
// state. The adapter keeps its separate transport during this migration.
#[cfg(not(windows))]
pub(crate) fn bounded_read_command(binary: &FsPath) -> BoundedReadCommand {
    engram_command(binary)
}

pub(crate) fn run_bounded_read_command(
    command: &mut BoundedReadCommand,
    deadline: std::time::Instant,
    output_limit: usize,
    own_tree: bool,
) -> Result<std::process::Output> {
    #[cfg(not(windows))]
    {
        run_bounded_read_process(command, deadline, output_limit, own_tree)
    }
    #[cfg(windows)]
    {
        let _ = own_tree;
        run_bounded_read_windows_with_setup(command, deadline, output_limit, |_| Ok(()))
    }
}

// Engram reads retain the same process/cancellation/cleanup owner as Git
// reads, with an operation-named soft warning. No extra watcher is spawned.
pub(crate) fn run_engram_bounded_read_command(
    command: &mut BoundedReadCommand,
    deadline: std::time::Instant,
    output_limit: usize,
    operation: &str,
) -> Result<std::process::Output> {
    run_engram_bounded_read_command_with_stderr_limit(
        command,
        deadline,
        output_limit,
        operation,
        None,
    )
}

// Source admission validates every diagnostic byte. Other read callers retain
// their existing truncating stderr policy and the same finite process owner.
pub(crate) fn run_engram_bounded_read_command_with_stderr_limit(
    command: &mut BoundedReadCommand,
    deadline: std::time::Instant,
    output_limit: usize,
    operation: &str,
    complete_stderr_limit: Option<usize>,
) -> Result<std::process::Output> {
    let mut observed = BoundedReadObservation::new();
    observed.warning_operation = Some(operation.to_owned());
    observed.complete_stderr_limit = complete_stderr_limit;
    #[cfg(windows)]
    let result = run_bounded_read_windows_observed(
        command,
        deadline,
        output_limit,
        |_| Ok(()),
        &mut observed,
    );
    #[cfg(not(windows))]
    let result = run_bounded_read_process_input_observed(
        command,
        deadline,
        output_limit,
        true,
        |_| Ok(()),
        None,
        &mut observed,
    );
    result.map_err(|error| observed.failure(error))
}

// Fixed host-owned Git batch input only; no caller-controlled executable,
// script, redirection, or scratch file. Pipe writers run beside pipe readers
// and are released by the same deadline/tree cleanup as the ordinary read.
pub(crate) fn run_bounded_read_input(
    command: &mut BoundedReadCommand,
    deadline: std::time::Instant,
    output_limit: usize,
    input: Vec<u8>,
) -> Result<std::process::Output> {
    #[cfg(windows)]
    {
        command.piped_stdin();
        run_bounded_read_windows_with_setup(command, deadline, output_limit, move |process| {
            let mut stdin = process.take_stdin().context("batch stdin missing")?;
            std::thread::Builder::new()
                .name("review-batch-input".to_owned())
                .spawn(move || {
                    let _ = stdin.write_all(&input);
                })
                .context("batch input thread unavailable")?;
            Ok(())
        })
    }
    #[cfg(not(windows))]
    {
        run_bounded_read_process_input(
            command,
            deadline,
            output_limit,
            false,
            |_| Ok(()),
            Some(input),
        )
    }
}

// Same private setup boundary as the legacy transport: tests can pin every
// fixture identity and force leader exit before the supervisor observes it.
#[cfg(windows)]
pub(crate) fn run_bounded_read_windows_with_setup(
    command: &mut BoundedReadCommand,
    deadline: std::time::Instant,
    output_limit: usize,
    before_observe: impl FnOnce(&Arc<windows_native::WindowsChild>) -> Result<()>,
) -> Result<std::process::Output> {
    let mut observed = BoundedReadObservation::new();
    let result = run_bounded_read_windows_observed(
        command,
        deadline,
        output_limit,
        before_observe,
        &mut observed,
    );
    result.map_err(|error| observed.failure(error))
}

#[cfg(windows)]
fn run_bounded_read_windows_observed(
    command: &mut BoundedReadCommand,
    deadline: std::time::Instant,
    output_limit: usize,
    before_observe: impl FnOnce(&Arc<windows_native::WindowsChild>) -> Result<()>,
    observed: &mut BoundedReadObservation,
) -> Result<std::process::Output> {
    check_capture_cancellation()?;
    #[cfg(not(test))]
    let deadline = capture_deadline(deadline);
    #[cfg(test)]
    let mut deadline = capture_deadline(deadline);
    observed.read_deadline = Some(deadline);
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    if deadline <= std::time::Instant::now() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "bounded read deadline exceeded before launch",
        )
        .into());
    }
    let mut lock_wait = Duration::ZERO;
    let launch = windows_native::prepare_with_lock_timing(command, &mut lock_wait);
    observed.launch_lock_wait = Some(lock_wait);
    let launch = Arc::new(launch?);
    let process = launch.process();
    let capture = current_capture_cancellation();
    let capture_job = if capture.is_some() {
        match launch.capture_job() {
            Ok(job) => job,
            Err(error) => {
                // Association failed before ResumeThread: no descendant ran.
                let _ = process.kill();
                let _ = launch.kill(&process, "capture setup");
                let _ = process.wait();
                return Err(error.into());
            }
        }
    } else {
        None
    };
    let cancel_launch = launch.clone();
    let cancel_process = process.clone();
    let cancel_job = capture_job.clone();
    let _cancel = register_capture_child(move || {
        let result = match &cancel_job {
            Some(job) => job.terminate(),
            None => cancel_launch.kill(&cancel_process, "capture shutdown"),
        };
        if let Err(error) = result {
            eprintln!("capture cancellation> {error}");
        }
    });
    let mut cleanup = BoundedReadCleanup::default();
    let result = (|| {
        observed.stage = "read";
        let stdout = process
            .take_stdout()
            .context("bounded read process stdout missing")?;
        let stderr = process
            .take_stderr()
            .context("bounded read process stderr missing")?;
        let out = bounded_read_pipe_observed(stdout, output_limit, false);
        let err = match observed.complete_stderr_limit {
            Some(limit) => bounded_read_pipe_observed(stderr, limit, false),
            None => bounded_read_pipe_observed(stderr, 64 * 1024, true),
        };
        observed.stage = "spawn";
        check_capture_cancellation()?;
        if current_capture_cancellation().is_some() {
            if let windows_native::ContainmentStatus::Unavailable { reason } = launch.containment()
            {
                // The leader is still suspended. Error cleanup terminates it
                // before it can run code or create an unowned descendant.
                bail!("capture containment unavailable: {reason}");
            }
        }
        launch.resume_after_attach(&process)?;
        before_observe(&process)?;
        #[cfg(test)]
        if let Some(injected) =
            TEST_BOUNDED_READ_DEADLINE_AFTER_SETUP.with(|deadline| deadline.take())
        {
            deadline = injected;
            observed.read_deadline = Some(deadline);
        }
        observed.stage = "wait";
        let status = loop {
            observed.warn_if_slow();
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let wait = if observed.warning_operation.is_some() && !observed.warned {
                remaining.min(ENGRAM_CALL_WARNING_AFTER.saturating_sub(observed.started.elapsed()))
            } else {
                remaining
            };
            match process.wait_timeout(wait)? {
                Some(status) => break status,
                None if std::time::Instant::now() < deadline => continue,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "bounded read deadline exceeded",
                    )
                    .into());
                }
            }
        };
        if let Some(job) = &capture_job {
            observed.stage = "cleanup";
            let cleanup_deadline = cleanup.deadline(deadline, std::time::Instant::now());
            job.terminate()?;
            let finished = job.finish(Some(cleanup_deadline));
            observed.cleanup_certified = finished.as_ref().ok().copied();
            if !finished? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "capture job cleanup not certified before cleanup deadline",
                )
                .into());
            }
        } else {
            launch.cleanup_after_shell_exit(&process, "bounded read")?;
        }
        if capture_job.is_some() && std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "bounded read deadline exceeded; cleanup does not extend the read budget",
            )
            .into());
        }
        let (stdout, stderr) = collect_bounded_read_pipes(&out, &err, deadline, observed)?;
        if capture_job.is_some() && std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "bounded read deadline exceeded while collecting pipes",
            )
            .into());
        }
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    })();
    if result.is_err() {
        if let Some(job) = &capture_job {
            let cleanup_deadline = cleanup.deadline(deadline, std::time::Instant::now());
            if let Err(error) = job.terminate() {
                eprintln!("bounded read> capture termination: {error}");
            }
            let finished = job.finish(Some(cleanup_deadline));
            observed.cleanup_certified = finished.as_ref().ok().copied();
            match finished {
                Ok(true) => {}
                outcome => {
                    eprintln!("capture_cleanup_pending Windows job: {outcome:?}");
                    #[cfg(test)]
                    eprintln!("capture cleanup counts: {}", job.diagnostic_counts());
                    capture.as_ref().unwrap().retain_job(job.clone());
                }
            }
        } else {
            if let Err(error) = launch.kill(&process, "bounded read") {
                eprintln!("bounded read> cleanup: {error:#}");
            }
            let _ = process.wait();
        }
    }
    result
}

// A reader that has not delivered has not started, has begun its read, or is
// done. Its read ends when nothing holds a writer of its pipe. A failure to
// collect the pipes names where each reader stood at that moment.
const PIPE_READER_NOT_STARTED: u8 = 0;
const PIPE_READER_READING: u8 = 1;
const PIPE_READER_FINISHED: u8 = 2;

fn pipe_reader_progress(progress: &AtomicU8) -> &'static str {
    match progress.load(Ordering::Acquire) {
        PIPE_READER_NOT_STARTED => "not_started",
        PIPE_READER_READING => "reading",
        _ => "finished",
    }
}

struct BoundedPipe {
    bytes: mpsc::Receiver<io::Result<Vec<u8>>>,
    progress: Arc<AtomicU8>,
}

#[cfg(test)]
thread_local! {
    // Runs on each reader thread of the reads this thread starts: with
    // "starting" before the reader counts as running, with "reading" before
    // its read, with "delivered" once its bytes are sent. A witness holds a
    // reader there by explicit release, or learns that it got there.
    pub(crate) static TEST_BOUNDED_READ_PIPE_READER: std::cell::RefCell<Option<Arc<dyn Fn(&'static str) + Send + Sync>>> = const { std::cell::RefCell::new(None) };
    // Stands in for the collection floor of the reads this thread makes. A
    // witness sets it to zero so the floor is over when collection begins.
    pub(crate) static TEST_BOUNDED_READ_PIPE_FLOOR: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    // Added to the clock the collecting thread reads. A witness moves it past
    // the read deadline instead of waiting the budget out.
    pub(crate) static TEST_BOUNDED_READ_PIPE_CLOCK_AHEAD: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    // Runs on the collecting thread with the name of a pipe, once for each
    // pipe it goes on awaiting after the collection floor with read budget
    // left, before that wait.
    pub(crate) static TEST_BOUNDED_READ_PIPE_OUTLASTED_FLOOR: std::cell::RefCell<Option<Box<dyn FnMut(&'static str)>>> = const { std::cell::RefCell::new(None) };
}

fn pipe_collection_now() -> std::time::Instant {
    let now = std::time::Instant::now();
    #[cfg(test)]
    let now = now + TEST_BOUNDED_READ_PIPE_CLOCK_AHEAD.with(|ahead| ahead.get());
    now
}

// The child has exited, so each pipe ends as soon as nothing else holds a
// writer. Both readers share what is left of the read budget, and one floor
// when the child ended at or past its deadline. A reader that is slow to run
// on a busy host is awaited; a pipe that never closes ends with the budget.
// The read deadline already carries the capture's own deadline, so during
// collection only the host's stop is looked for: it ends either wait, and a
// capture that stopped while the last pipe delivered gets no output.
const PIPE_COLLECTION_FLOOR: Duration = Duration::from_secs(1);
const PIPE_CANCELLATION_CHECK: Duration = Duration::from_millis(50);

fn pipe_collection_wait(pipe_deadline: std::time::Instant) -> Duration {
    pipe_deadline
        .saturating_duration_since(pipe_collection_now())
        .min(PIPE_CANCELLATION_CHECK)
}

fn collect_bounded_read_pipes(
    out: &BoundedPipe,
    err: &BoundedPipe,
    read_deadline: std::time::Instant,
    observed: &mut BoundedReadObservation,
) -> Result<(Vec<u8>, Vec<u8>)> {
    // A capture that stopped before collection is reported at the stage the
    // read had reached.
    check_capture_cancellation()?;
    let floor = PIPE_COLLECTION_FLOOR;
    #[cfg(test)]
    let floor = TEST_BOUNDED_READ_PIPE_FLOOR
        .with(|floor| floor.get())
        .unwrap_or(floor);
    let floor = pipe_collection_now() + floor;
    let pipe_deadline = read_deadline.max(floor);
    let collected = (|| -> Result<(Vec<u8>, Vec<u8>)> {
        let stdout = receive_bounded_read_pipe(out, "stdout", pipe_deadline, floor, observed)?;
        let stderr = receive_bounded_read_pipe(err, "stderr", pipe_deadline, floor, observed)?;
        observed.stage = "pipe";
        check_capture_stopped()?;
        observed.stage = "read";
        Ok((stdout, stderr))
    })();
    if collected.is_err() && observed.stage == "pipe" {
        // Taken now: the cleanup that follows a failure gives a late reader
        // time to finish.
        observed.pipe_readers = Some(format!(
            "stdout:{},stderr:{}",
            pipe_reader_progress(&out.progress),
            pipe_reader_progress(&err.progress)
        ));
    }
    collected
}

fn receive_bounded_read_pipe(
    pipe: &BoundedPipe,
    name: &'static str,
    pipe_deadline: std::time::Instant,
    floor: std::time::Instant,
    observed: &mut BoundedReadObservation,
) -> Result<Vec<u8>> {
    #[cfg(not(test))]
    let _ = (name, floor);
    #[cfg(test)]
    let mut reported = false;
    loop {
        observed.stage = "pipe";
        let wait = pipe_collection_wait(pipe_deadline);
        #[cfg(test)]
        let wait = if !reported && !wait.is_zero() && pipe_collection_now() >= floor {
            reported = true;
            let hook = TEST_BOUNDED_READ_PIPE_OUTLASTED_FLOOR.with(|hook| hook.borrow_mut().take());
            if let Some(mut hook) = hook {
                hook(name);
                TEST_BOUNDED_READ_PIPE_OUTLASTED_FLOOR.with(|slot| {
                    slot.borrow_mut().get_or_insert(hook);
                });
            }
            // The witness may have moved the clock.
            pipe_collection_wait(pipe_deadline)
        } else {
            wait
        };
        match pipe.bytes.recv_timeout(wait) {
            Ok(bytes) => {
                observed.stage = "read";
                return Ok(bytes?);
            }
            Err(mpsc::RecvTimeoutError::Timeout) if pipe_collection_now() < pipe_deadline => {
                check_capture_stopped()?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

// Collects two readers the way a read collects its pipes once its child has
// exited, and runs `cleanup` where a read cleans up after a failure, before
// the failure is described.
#[cfg(test)]
pub(crate) fn collect_bounded_read_pipes_for_test(
    stdout: impl std::io::Read + Send + 'static,
    stderr: impl std::io::Read + Send + 'static,
    read_deadline: std::time::Instant,
    cleanup: impl FnOnce(),
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut observed = BoundedReadObservation::new();
    let out = bounded_read_pipe_observed(stdout, 4096, false);
    let err = bounded_read_pipe_observed(stderr, 4096, false);
    let collected = collect_bounded_read_pipes(&out, &err, read_deadline, &mut observed);
    cleanup();
    collected.map_err(|error| observed.failure(error))
}

#[cfg(test)]
pub(crate) fn bounded_read_pipe(
    reader: impl std::io::Read + Send + 'static,
    limit: usize,
    truncate: bool,
) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    bounded_read_pipe_observed(reader, limit, truncate).bytes
}

fn bounded_read_pipe_observed(
    mut reader: impl std::io::Read + Send + 'static,
    limit: usize,
    truncate: bool,
) -> BoundedPipe {
    let (tx, rx) = mpsc::channel();
    let progress = Arc::new(AtomicU8::new(PIPE_READER_NOT_STARTED));
    let reader_progress = progress.clone();
    #[cfg(test)]
    let test_reader = TEST_BOUNDED_READ_PIPE_READER.with(|hook| hook.borrow().clone());
    std::thread::spawn(move || {
        use std::io::Read;
        #[cfg(test)]
        if let Some(hook) = &test_reader {
            hook("starting");
        }
        reader_progress.store(PIPE_READER_READING, Ordering::Release);
        #[cfg(test)]
        if let Some(hook) = &test_reader {
            hook("reading");
        }
        let mut bytes = Vec::new();
        let result = (&mut reader)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .and_then(|_| {
                if bytes.len() > limit {
                    if truncate {
                        bytes.truncate(limit);
                        // Keep draining diagnostics so a chatty child cannot
                        // deadlock on a full pipe. Only stdout is hashed.
                        io::copy(&mut reader, &mut io::sink()).map(|_| bytes)
                    } else {
                        Err(io::Error::other("bounded read output limit exceeded"))
                    }
                } else {
                    Ok(bytes)
                }
            });
        reader_progress.store(PIPE_READER_FINISHED, Ordering::Release);
        let _ = tx.send(result);
        #[cfg(test)]
        if let Some(hook) = &test_reader {
            hook("delivered");
        }
    });
    BoundedPipe {
        bytes: rx,
        progress,
    }
}

#[cfg(any(not(windows), test))]
pub(crate) fn run_bounded_read_process(
    command: &mut Command,
    deadline: std::time::Instant,
    output_limit: usize,
    own_tree: bool,
) -> Result<std::process::Output> {
    run_bounded_read_process_with_setup(command, deadline, output_limit, own_tree, |_| Ok(()))
}

// The setup boundary lets ownership tests force leader exit before observation.
// Production never installs another waiter or exposes this hook to callers.
#[cfg(any(not(windows), test))]
pub(crate) fn run_bounded_read_process_with_setup(
    command: &mut Command,
    deadline: std::time::Instant,
    output_limit: usize,
    own_tree: bool,
    before_observe: impl FnOnce(&Arc<SharedChild>) -> Result<()>,
) -> Result<std::process::Output> {
    run_bounded_read_process_input(
        command,
        deadline,
        output_limit,
        own_tree,
        before_observe,
        None,
    )
}

#[cfg(any(not(windows), test))]
pub(crate) fn run_bounded_read_process_input(
    command: &mut Command,
    deadline: std::time::Instant,
    output_limit: usize,
    own_tree: bool,
    before_observe: impl FnOnce(&Arc<SharedChild>) -> Result<()>,
    input: Option<Vec<u8>>,
) -> Result<std::process::Output> {
    let mut observed = BoundedReadObservation::new();
    run_bounded_read_process_input_observed(
        command,
        deadline,
        output_limit,
        own_tree,
        before_observe,
        input,
        &mut observed,
    )
    .map_err(|error| observed.failure(error))
}

#[cfg(any(not(windows), test))]
fn run_bounded_read_process_input_observed(
    command: &mut Command,
    deadline: std::time::Instant,
    output_limit: usize,
    own_tree: bool,
    before_observe: impl FnOnce(&Arc<SharedChild>) -> Result<()>,
    input: Option<Vec<u8>>,
    observed: &mut BoundedReadObservation,
) -> Result<std::process::Output> {
    #[cfg(windows)]
    eprintln!(
        "windows launch> unavailable: legacy Command has opaque launch settings; using legacy job ownership"
    );
    // Unix Git children stay in the checker process group, so terminating
    // the outer checker also terminates an in-flight Git read. Windows jobs
    // compose and retain descendant ownership even across nested jobs.
    check_capture_cancellation()?;
    let deadline = capture_deadline(deadline);
    let own_tree = own_tree || cfg!(windows) || current_capture_cancellation().is_some();
    if own_tree {
        configure_terminal_process_tree(command);
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    }
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // new(Child) calls try_wait and can reap an already-exited leader. spawn
    // preserves the PID even if exit happens before it returns to this worker.
    let process = Arc::new(host::command::spawn_shared(command)?);
    let tree = match if own_tree {
        TerminalProcessTree::attach(&process).map(Some)
    } else {
        Ok(None)
    } {
        Ok(tree) => tree,
        Err(err) => {
            let _ = process.kill();
            let _ = process.wait();
            return Err(err);
        }
    };
    let cancel_process = process.clone();
    let _cancel = register_capture_child(move || {
        if let Err(error) = cancel_process.kill() {
            eprintln!("capture cancellation> {error}");
        }
    });
    let mut reaped = false;
    #[cfg(unix)]
    let mut group_cleanup_started = false;
    let result = (|| -> Result<std::process::Output> {
        observed.stage = "read";
        let stdout = process
            .take_stdout()
            .context("bounded read process stdout missing")?;
        let stderr = process
            .take_stderr()
            .context("bounded read process stderr missing")?;
        let out = bounded_read_pipe_observed(stdout, output_limit, false);
        let err = match observed.complete_stderr_limit {
            Some(limit) => bounded_read_pipe_observed(stderr, limit, false),
            None => bounded_read_pipe_observed(stderr, 64 * 1024, true),
        };
        observed.stage = "spawn";
        if let Some(tree) = &tree {
            tree.resume_after_attach(&process)?;
        }
        before_observe(&process)?;
        if let Some(input) = input {
            let mut stdin = process.take_stdin().context("batch stdin missing")?;
            std::thread::Builder::new()
                .name("review-batch-input".to_owned())
                .spawn(move || {
                    let _ = stdin.write_all(&input);
                })
                .context("batch input thread unavailable")?;
        }
        observed.stage = "wait";
        loop {
            observed.warn_if_slow();
            check_capture_cancellation()?;
            if read_child_has_exited(&process)? {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "bounded read deadline exceeded",
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Unix observes exit with WNOWAIT: no waiter has reaped the leader,
        // so its process-group identity cannot be reused before termination.
        let status = if let Some(tree) = &tree {
            #[cfg(unix)]
            {
                group_cleanup_started = true;
            }
            finish_read_process_tree(tree, &process, &mut reaped)?
        } else {
            let status = process.wait()?;
            reaped = true;
            status
        };
        let (stdout, stderr) = collect_bounded_read_pipes(&out, &err, deadline, observed)?;
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    })();
    if result.is_err() {
        let cleanup = if let Some(tree) = &tree {
            if reaped {
                tree.cleanup_after_shell_exit(&process, "bounded read")
            } else {
                #[cfg(unix)]
                if group_cleanup_started {
                    // The unresolved contract retained this exact owner. Do
                    // not reset its budget or start a second wait/signal.
                    Ok(())
                } else {
                    finish_read_process_tree(tree, &process, &mut reaped).map(|_| ())
                }
                #[cfg(not(unix))]
                finish_read_process_tree(tree, &process, &mut reaped).map(|_| ())
            }
        } else {
            process.kill().map_err(anyhow::Error::from)
        };
        if let Err(err) = cleanup {
            eprintln!("bounded read> cleanup: {err:#}");
            #[cfg(unix)]
            if tree.is_some() {
                return result.map_err(|error| error.context(format!("{err:#}")));
            }
        }
        #[cfg(unix)]
        if tree.is_none() {
            let _ = process.wait();
        }
        // Unix-owned trees were either reaped by the contract or retained
        // unresolved. A blocking final wait would defeat its finite budget.
        #[cfg(not(unix))]
        let _ = process.wait();
    }
    result
}

#[cfg(any(not(windows), test))]
pub(crate) fn finish_read_process_tree(
    tree: &TerminalProcessTree,
    process: &Arc<SharedChild>,
    reaped: &mut bool,
) -> Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        let _ = tree;
        // Do not use helpers that spawn a wait thread: this worker alone must
        // keep the leader unreaped through group termination.
        let reap_state = if *reaped {
            BoundedReadReapState::Reaped
        } else {
            BoundedReadReapState::Unreaped
        };
        let admission = terminal_process_group_id(process.id(), "bounded read").and_then(|pgid| {
            anyhow::ensure!(pgid > 0, "bounded read process group must be positive");
            Ok(pgid)
        });
        let pgid = admit_bounded_read_group(process.id(), admission, |detail| {
            retain_unresolved_bounded_read(process.clone(), reap_state, detail);
        })?;
        finish_bounded_read_group(&mut UnixBoundedReadGroup {
            process,
            reaped,
            reap_state,
            pgid,
            probe_deadline: std::time::Instant::now() + Duration::from_millis(250),
        })
        .inspect(|_| {
            // Reaping the leader alone does not certify that its group is gone.
            remove_reaped_bounded_read(process);
        })
    }
    #[cfg(not(unix))]
    {
        tree.cleanup_after_shell_exit(process, "bounded read")?;
        let status = process.wait()?;
        *reaped = true;
        Ok(status)
    }
}

#[cfg(any(not(windows), test))]
pub(crate) fn read_child_has_exited(process: &Arc<SharedChild>) -> io::Result<bool> {
    #[cfg(unix)]
    {
        // This worker is the sole wait owner. waitid only observes the child;
        // SharedChild::wait remains responsible for the actual reap/status.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                process.id() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(unsafe { info.assume_init().si_pid() } != 0)
    }
    #[cfg(not(unix))]
    {
        // Windows Job Object ownership survives a reaped direct process.
        process.try_wait().map(|status| status.is_some())
    }
}
