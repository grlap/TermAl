// A bounded read collects its child's pipes on threads it starts itself.
// These witnesses hold those readers at a named point by explicit release and
// steer the collector's floor and clock, so none of them waits a limit out.
// They observe what the read does once its child has exited: readers that
// deliver late are awaited on the read budget; readers that never deliver
// fail the read when that budget ends, or at once when its capture stops; a
// capture that stopped gets no output; the capture's deadline stays the
// read's to apply; and a failure names the readers where they stood when
// collection failed, also for reads that could not end.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Instant;

const GUARD: Duration = crate::TEST_PHASE_DEADLOCK_GUARD;

type Gate = Arc<(Mutex<bool>, Condvar)>;

// Reports each reader of the reads this thread makes that reaches `phase`,
// and holds it there until the gate, if there is one, opens.
fn watch_readers_at(phase: &'static str, gate: Option<Gate>) -> mpsc::Receiver<()> {
    let (reached_tx, reached_rx) = mpsc::channel();
    crate::TEST_BOUNDED_READ_PIPE_READER.with(|hook| {
        *hook.borrow_mut() = Some(Arc::new(move |reached| {
            if reached == phase {
                let _ = reached_tx.send(());
                if let Some(gate) = &gate {
                    phase_sync::wait_for_gate(gate, true);
                }
            }
        }));
    });
    reached_rx
}

fn hold_readers_at(phase: &'static str, gate: Gate) -> mpsc::Receiver<()> {
    watch_readers_at(phase, Some(gate))
}

// The collection floor is over the moment collection begins.
fn end_collection_floor_at_once() {
    crate::TEST_BOUNDED_READ_PIPE_FLOOR.with(|floor| floor.set(Some(Duration::ZERO)));
}

// The collector's clock moves past the deadline of a read made on this thread.
fn end_read_budget() {
    crate::TEST_BOUNDED_READ_PIPE_CLOCK_AHEAD.with(|ahead| ahead.set(GUARD * 2));
}

// `report` runs with the name of each pipe the collector goes on awaiting
// after its floor, before that wait.
fn when_collection_outlasts_its_floor(report: impl FnMut(&'static str) + 'static) {
    crate::TEST_BOUNDED_READ_PIPE_OUTLASTED_FLOOR.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(report));
    });
}

fn await_both_readers(reached: &mpsc::Receiver<()>, phase: &str) {
    for _ in 0..2 {
        phase_sync::receive_result(reached, phase).unwrap();
    }
}

fn clear_collection_hooks() {
    crate::TEST_BOUNDED_READ_PIPE_READER.with(|hook| hook.borrow_mut().take());
    crate::TEST_BOUNDED_READ_PIPE_OUTLASTED_FLOOR.with(|hook| hook.borrow_mut().take());
    crate::TEST_BOUNDED_READ_PIPE_FLOOR.with(|floor| floor.set(None));
    crate::TEST_BOUNDED_READ_PIPE_CLOCK_AHEAD.with(|ahead| ahead.set(Duration::ZERO));
}

fn legacy_git_version() -> anyhow::Result<std::process::Output> {
    let mut command = crate::Command::new("git");
    command.arg("--version");
    crate::run_bounded_read_process(&mut command, Instant::now() + GUARD, 4096, false)
}

#[cfg(windows)]
fn native_git_version() -> anyhow::Result<std::process::Output> {
    let mut spec = crate::windows_launch::LaunchSpec::new("git");
    spec.arg("--version");
    crate::run_bounded_read_command(&mut spec, Instant::now() + GUARD, 4096, false)
}

// Neither reader has started when the floor ends. They are released only by
// the collector's report that it went on waiting past the floor. A read that
// gives up at the floor returns its failure first, and the witness fails on it.
fn readers_that_start_late_are_awaited(
    read: impl FnOnce() -> anyhow::Result<std::process::Output>,
) {
    let release = phase_sync::ReleaseGateOnDrop::new();
    let _starting = hold_readers_at("starting", release.gate());
    end_collection_floor_at_once();
    let outlasted = Arc::new(AtomicBool::new(false));
    let reported = outlasted.clone();
    when_collection_outlasts_its_floor(move |_| {
        reported.store(true, Ordering::Release);
        release.release();
    });
    let result = read();
    clear_collection_hooks();
    let output = result.expect("readers that start late still deliver the child's output");
    assert!(
        outlasted.load(Ordering::Acquire),
        "the readers were released before the collection floor ended"
    );
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).starts_with("git version"),
        "{:?}",
        output.stdout
    );
}

// Both readers are held on the way into their reads and never deliver. Once
// the collector is past its floor with both of them there, its clock moves
// past the read deadline.
fn readers_that_never_deliver_fail_the_read_when_its_budget_ends(
    read: impl FnOnce() -> anyhow::Result<std::process::Output>,
) {
    let release = phase_sync::ReleaseGateOnDrop::new();
    let reading = hold_readers_at("reading", release.gate());
    end_collection_floor_at_once();
    let budget_ended = Arc::new(AtomicBool::new(false));
    let reported = budget_ended.clone();
    when_collection_outlasts_its_floor(move |pipe| {
        if pipe == "stdout" {
            await_both_readers(&reading, "pipe reader begins its read");
            end_read_budget();
            reported.store(true, Ordering::Release);
        }
    });
    let result = read();
    clear_collection_hooks();
    let error = match result {
        Ok(output) => panic!("readers that never delivered returned output: {output:?}"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        budget_ended.load(Ordering::Acquire),
        "the read failed before its budget ended: {error}"
    );
    assert!(error.contains("stage=pipe"), "{error}");
    assert!(error.contains("kind=TimedOut"), "{error}");
    assert!(
        error.contains("pipe_readers=stdout:reading,stderr:reading"),
        "{error}"
    );
    release.release();
}

#[test]
fn bounded_read_awaits_readers_that_start_after_its_floor_ended() {
    readers_that_start_late_are_awaited(legacy_git_version);
}

#[test]
fn bounded_read_whose_readers_never_deliver_fails_when_its_budget_ends() {
    readers_that_never_deliver_fail_the_read_when_its_budget_ends(legacy_git_version);
}

#[cfg(windows)]
#[test]
fn native_windows_bounded_read_awaits_readers_that_start_after_its_floor_ended() {
    readers_that_start_late_are_awaited(native_git_version);
}

#[cfg(windows)]
#[test]
fn native_windows_bounded_read_whose_readers_never_deliver_fails_when_its_budget_ends() {
    readers_that_never_deliver_fail_the_read_when_its_budget_ends(native_git_version);
}

// A read that is under way and does not end until its gate opens, as a pipe
// reads while something holds one of its writers.
struct HeldOpen {
    gate: Gate,
    entered: mpsc::Sender<()>,
}

impl std::io::Read for HeldOpen {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        let _ = self.entered.send(());
        phase_sync::wait_for_gate(&self.gate, true);
        Ok(0)
    }
}

// Both readers are inside reads that cannot end, as on pipes something keeps
// open, when the read budget ends. Where a read then cleans up, the reads end
// and both readers finish; the failure still says where they stood when
// collection failed.
#[test]
fn bounded_read_names_readers_of_reads_that_cannot_end_where_they_stood() {
    let release = phase_sync::ReleaseGateOnDrop::new();
    let (entered_tx, entered) = mpsc::channel();
    let delivered = watch_readers_at("delivered", None);
    end_collection_floor_at_once();
    let budget_ended = Arc::new(AtomicBool::new(false));
    let reported = budget_ended.clone();
    when_collection_outlasts_its_floor(move |pipe| {
        if pipe == "stdout" {
            await_both_readers(&entered, "pipe reader is inside its read");
            end_read_budget();
            reported.store(true, Ordering::Release);
        }
    });
    let result = crate::collect_bounded_read_pipes_for_test(
        HeldOpen {
            gate: release.gate(),
            entered: entered_tx.clone(),
        },
        HeldOpen {
            gate: release.gate(),
            entered: entered_tx,
        },
        Instant::now() + GUARD,
        || {
            release.release();
            await_both_readers(&delivered, "pipe reader delivers after the failure");
        },
    );
    clear_collection_hooks();
    let error = match result {
        Ok(output) => panic!("reads that could not end returned output: {output:?}"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        budget_ended.load(Ordering::Acquire),
        "collection failed before the read budget ended: {error}"
    );
    assert!(error.contains("stage=pipe"), "{error}");
    assert!(error.contains("kind=TimedOut"), "{error}");
    assert!(
        error.contains("pipe_readers=stdout:reading,stderr:reading"),
        "{error}"
    );
}

// Both readers have delivered and the collector is about to receive the last
// pipe when its capture stops. The receive succeeds at once; the stopped
// capture still gets no output.
#[test]
fn bounded_read_returns_no_output_to_a_capture_that_stopped_during_the_last_receive() {
    let lifetime = Arc::new(crate::CaptureLifetime::with_test_root(None));
    let (last_tx, last_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    lifetime
        .spawn_owned(
            "stop-during-last-receive",
            Some(Instant::now() + GUARD),
            move || {
                let delivered = watch_readers_at("delivered", None);
                end_collection_floor_at_once();
                when_collection_outlasts_its_floor(move |pipe| {
                    if pipe == "stderr" {
                        await_both_readers(&delivered, "pipe reader delivers");
                        let _ = last_tx.send(());
                        phase_sync::receive_result(
                            &stopped_rx,
                            "capture stops during the last receive",
                        )
                        .unwrap();
                    }
                });
                let result = crate::collect_bounded_read_pipes_for_test(
                    std::io::empty(),
                    std::io::empty(),
                    Instant::now() + GUARD,
                    || {},
                );
                clear_collection_hooks();
                let _ = done_tx.send(result.map(|_| ()).map_err(|error| format!("{error:#}")));
            },
        )
        .unwrap();
    phase_sync::receive_result(&last_rx, "collector is about to receive the last pipe").unwrap();
    lifetime.stop();
    stopped_tx.send(()).unwrap();
    let error = phase_sync::receive_result(&done_rx, "read ends with its stopped capture")
        .unwrap()
        .expect_err("a capture that stopped gets no output");
    assert!(error.contains("stage=pipe"), "{error}");
    assert!(error.contains("capture cancelled"), "{error}");
    assert!(
        error.contains("pipe_readers=stdout:finished,stderr:finished"),
        "{error}"
    );
    assert!(lifetime.stop_and_join());
}

// Both readers have delivered and the collector is about to receive the last
// pipe when the shared deadline of its capture passes. Collection leaves that
// deadline to the read, as before, and returns what the readers delivered.
#[test]
fn bounded_read_collection_leaves_the_capture_deadline_to_the_read() {
    let delivered = watch_readers_at("delivered", None);
    end_collection_floor_at_once();
    let capture = std::rc::Rc::new(std::cell::RefCell::new(None));
    let entered = capture.clone();
    when_collection_outlasts_its_floor(move |pipe| {
        if pipe == "stderr" {
            await_both_readers(&delivered, "pipe reader delivers");
            *entered.borrow_mut() = Some(crate::enter_expired_capture_for_test());
        }
    });
    let result = crate::collect_bounded_read_pipes_for_test(
        std::io::Cursor::new(b"out".to_vec()),
        std::io::Cursor::new(b"err".to_vec()),
        Instant::now() + GUARD,
        || {},
    );
    clear_collection_hooks();
    let deadline_passed = capture.borrow_mut().take().is_some();
    let (stdout, stderr) = result.expect("collection does not apply the capture's deadline");
    assert!(
        deadline_passed,
        "collection ended before the capture's deadline passed"
    );
    assert_eq!(stdout, b"out");
    assert_eq!(stderr, b"err");
}

// The worker's own deadline is the shared guard, like the read's, so the stop
// is the only thing that ends this read.
#[cfg(windows)]
#[test]
fn native_windows_bounded_read_whose_readers_never_deliver_ends_with_its_capture() {
    let lifetime = Arc::new(crate::CaptureLifetime::with_test_root(None));
    let release = phase_sync::ReleaseGateOnDrop::new();
    let gate = release.gate();
    let (collecting_tx, collecting_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    lifetime
        .spawn_owned(
            "undelivered-read",
            Some(Instant::now() + GUARD),
            move || {
                let reading = hold_readers_at("reading", gate);
                end_collection_floor_at_once();
                when_collection_outlasts_its_floor(move |pipe| {
                    if pipe == "stdout" {
                        await_both_readers(&reading, "pipe reader begins its read");
                        let _ = collecting_tx.send(());
                    }
                });
                let result = native_git_version();
                clear_collection_hooks();
                let _ = done_tx.send(result.map(|_| ()).map_err(|error| format!("{error:#}")));
            },
        )
        .unwrap();
    // The child has exited and the read is collecting, past its floor, with
    // its budget left and both readers held on the way into their reads.
    phase_sync::receive_result(&collecting_rx, "undelivered read goes on collecting").unwrap();
    lifetime.stop();
    let error = phase_sync::receive_result(&done_rx, "undelivered read ends with its capture")
        .unwrap()
        .expect_err("readers that never delivered cannot return output");
    assert!(error.contains("stage=pipe"), "{error}");
    assert!(
        error.contains("pipe_readers=stdout:reading,stderr:reading"),
        "{error}"
    );
    assert!(error.contains("capture cancelled"), "{error}");
    release.release();
    assert!(lifetime.stop_and_join());
}
