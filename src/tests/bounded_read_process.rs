// Finite read-process ownership tests shared by Work and review verification.
// Fixtures own their pipes/processes; no live agent or tracker is involved.
use super::*;

#[test]
fn bounded_read_diagnostics_preserve_io_kind_and_detail() {
    for (kind, detail, expected_kind) in [
        (
            io::ErrorKind::Other,
            "bounded read output limit exceeded",
            "Other",
        ),
        (
            io::ErrorKind::NotFound,
            "executable unavailable",
            "NotFound",
        ),
        (
            io::ErrorKind::TimedOut,
            "bounded read deadline exceeded",
            "TimedOut",
        ),
    ] {
        let error = BoundedReadObservation::new().failure(io::Error::new(kind, detail).into());
        let diagnostic = error.downcast_ref::<BoundedReadFailure>().unwrap();
        assert_eq!(diagnostic.kind, expected_kind, "{error:#}");
        assert_eq!(diagnostic.detail, detail, "{error:#}");
    }
}

#[test]
fn bounded_read_reports_a_missing_program_as_a_typed_spawn_failure() {
    // The scratch directory is created empty for this test, so no program of
    // this name can exist in it. Launching one fails before any child exists.
    let root = TestTempRoot::create("bounded-missing-program");
    let missing = root.join("absent-program");
    // The launch runs on its own thread: the deadline handed to the bounded
    // read does not cover the wait for the process-wide launch lock, so the
    // shared deadlock guard is applied here, from outside the call.
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        #[cfg(windows)]
        let mut command = crate::windows_native::LaunchSpec::new(&missing);
        #[cfg(not(windows))]
        let mut command = Command::new(&missing);
        let _ = result_tx.send(run_bounded_read_command(
            &mut command,
            std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD,
            4096,
            true,
        ));
    });
    let error = result_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("the launch of a missing program outlived the shared deadlock guard")
        .unwrap_err();
    let diagnostic = error.downcast_ref::<BoundedReadFailure>().unwrap();
    assert_eq!(diagnostic.stage, "spawn", "{error:#}");
    assert_eq!(diagnostic.kind, "NotFound", "{error:#}");
}

#[test]
fn bounded_read_cleanup_has_independent_nonrenewing_allowance() {
    let entered = std::time::Instant::now();
    let expired = entered - Duration::from_secs(1);
    let mut cleanup = BoundedReadCleanup::default();
    let deadline = cleanup.deadline(expired, entered);
    assert_eq!(deadline, entered + Duration::from_secs(1));
    // Even a later error cleanup cannot move the first cleanup deadline.
    assert_eq!(
        cleanup.deadline(expired, entered + Duration::from_secs(5)),
        deadline
    );
    let later_read = entered + Duration::from_secs(10);
    assert_eq!(
        BoundedReadCleanup::default().deadline(later_read, entered),
        later_read
    );
    assert!(
        expired < entered,
        "the read remains expired despite cleanup's allowance"
    );
}

#[cfg(unix)]
fn observe_fixture_exit_without_reaping(pid: u32) {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    loop {
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            break;
        }
        assert_eq!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::Interrupted
        );
    }
}

#[cfg(unix)]
#[test]
fn bounded_read_old_constructor_reaps_an_already_exited_fixture() {
    // Harmless negative control: never signal this PID after the old wrapper
    // releases it. WNOWAIT deterministically forces the pre-constructor exit.
    let child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
    observe_fixture_exit_without_reaping(child.id());
    let process = Arc::new(SharedChild::new(child).unwrap());
    assert_eq!(
        read_child_has_exited(&process).unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert!(process.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn bounded_read_retains_early_exit_until_group_cleanup_and_collects_after_deadline() {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 60 & printf 'early\\n'; exit 0"]);
    let output = run_bounded_read_process_with_setup(
        &mut command,
        std::time::Instant::now(),
        4096,
        true,
        |process| {
            observe_fixture_exit_without_reaping(process.id());
            // Still a waitable child: the identity is retained across repeated
            // observations until the transport terminates the owned group.
            assert!(read_child_has_exited(process)?);
            assert!(read_child_has_exited(process)?);
            Ok(())
        },
    )
    .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"early\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn bounded_read_diagnostics_are_drained_and_truncated_without_losing_failure_status() {
    let diagnostics = phase_sync::receive(
        &bounded_read_pipe(io::Cursor::new(vec![b'x'; 100_000]), 4096, true),
        "truncated diagnostics are read",
    )
    .unwrap();
    assert_eq!(diagnostics, vec![b'x'; 4096]);
    let overflow = phase_sync::receive(
        &bounded_read_pipe(io::Cursor::new(vec![b'x'; 100_000]), 4096, false),
        "the output limit is reported",
    )
    .unwrap_err();
    assert!(overflow.to_string().contains("output limit"));
}

#[cfg(unix)]
#[test]
fn bounded_read_reclaims_descendant_pipes_after_the_launcher_exits() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    // The background reader inherits both output pipes and waits on a pipe
    // whose only writer is this test process. It never ends by itself while
    // the test runs, so EOF before the read's deadline proves the owned group
    // was terminated, not merely the shell. It ends with this process too: a
    // test killed from outside leaves no fixture behind.
    let (alive_reader, alive_writer) = std::io::pipe().unwrap();
    let alive_fd = alive_reader.as_raw_fd();
    let script = format!("cat /dev/fd/{alive_fd} & printf 'launched\\n'; exit 0");
    let mut command = Command::new("sh");
    command.args(["-c", script.as_str()]);
    // Both ends are close-on-exec, so no other child of this process inherits
    // them. The flag is cleared on the read end in this one child only.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(alive_fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = run_bounded_read_process(
        &mut command,
        std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD,
        4096,
        true,
    )
    .unwrap();
    // Held until here: the reader was stopped by the read, never by its EOF.
    drop(alive_writer);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"launched\n");
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn bounded_read_deadline_kills_the_waiting_launcher_and_its_descendants() {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 60 & wait"]);
    let error = run_bounded_read_process(
        &mut command,
        std::time::Instant::now() + Duration::from_millis(200),
        4096,
        true,
    )
    .unwrap_err();
    assert!(error.to_string().contains("deadline"), "{error:#}");
}

#[cfg(windows)]
fn windows_bounded_fixture(marker: &FsPath, wait: bool) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "tests::bounded_read_process::bounded_read_windows_fixture_process",
            "--nocapture",
        ])
        .env("TERMAL_BOUNDED_FIXTURE_STAGE", "launcher")
        .env("TERMAL_BOUNDED_FIXTURE_MARKER", marker)
        .env("TERMAL_BOUNDED_FIXTURE_WAIT", if wait { "1" } else { "0" });
    command
}

#[cfg(windows)]
#[test]
fn bounded_read_windows_fixture_process() {
    let Ok(stage) = std::env::var("TERMAL_BOUNDED_FIXTURE_STAGE") else {
        return;
    };
    let marker = PathBuf::from(std::env::var_os("TERMAL_BOUNDED_FIXTURE_MARKER").unwrap());
    if stage == "descendant" {
        use std::io::Write;
        std::io::stdout().write_all(b"descendant-ready\n").unwrap();
        std::io::stdout().flush().unwrap();
        let pending_marker = marker.with_extension("ready.tmp");
        fs::write(&pending_marker, std::process::id().to_string()).unwrap();
        fs::rename(pending_marker, &marker).unwrap();
        // Lives until the test removes its root, and the marker with it. A
        // lifetime that ended by itself inside the shared guard would let an
        // exit the job never caused pass for cleanup. The limit, far beyond
        // the guard, only stops an orphan whose test process was killed.
        let orphan_limit = std::time::Instant::now() + phase_sync::BEYOND_DEADLOCK_GUARD;
        while marker.exists() && std::time::Instant::now() < orphan_limit {
            std::thread::sleep(Duration::from_millis(50));
        }
        return;
    }
    assert_eq!(stage, "launcher");
    let mut descendant = windows_bounded_fixture(&marker, false)
        .env("TERMAL_BOUNDED_FIXTURE_STAGE", "descendant")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let readiness = phase_sync::PollGuard::new();
    while !marker.exists() {
        assert!(
            descendant.try_wait().unwrap().is_none(),
            "descendant exited before readiness"
        );
        readiness.wait("bounded fixture descendant readiness");
    }
    if std::env::var("TERMAL_BOUNDED_FIXTURE_WAIT").unwrap() == "1" {
        descendant.wait().unwrap();
    }
    // Exiting without waiting deliberately leaves inherited pipes with the
    // descendant. Only the outer owned Job Object may clean them up.
}

#[cfg(windows)]
fn assert_windows_fixture_descendant_exited(marker: &FsPath) {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let pid: u32 = fs::read_to_string(marker)
        .expect("descendant ran before cleanup")
        .parse()
        .unwrap();
    // Observe only; never signal a PID which could have been recycled.
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            assert_eq!(GetLastError(), ERROR_INVALID_PARAMETER);
        } else {
            let guard = u32::try_from(crate::TEST_PHASE_DEADLOCK_GUARD.as_millis()).unwrap();
            let result = WaitForSingleObject(handle, guard);
            CloseHandle(handle);
            assert_eq!(result, WAIT_OBJECT_0, "descendant survived job cleanup");
        }
    }
}

#[cfg(windows)]
#[test]
fn bounded_read_windows_job_reclaims_descendant_pipes_after_launcher_exit() {
    // The descendant writes its marker inside a guarded root, removed with it.
    let root = TestTempRoot::create("bounded-ready");
    let marker = root.join("ready.txt");
    let output = run_bounded_read_process(
        &mut windows_bounded_fixture(&marker, false),
        std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD,
        4096,
        true,
    )
    .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("descendant-ready\n"));
    assert!(output.stderr.is_empty());
    assert_windows_fixture_descendant_exited(&marker);
}

#[cfg(windows)]
#[test]
fn bounded_read_windows_deadline_terminates_launcher_and_ready_descendant() {
    // The descendant writes its marker inside a guarded root, removed with it.
    let root = TestTempRoot::create("bounded-deadline");
    let marker = root.join("ready.txt");
    // The read is handed a deadline that has already passed, and meets it only
    // after the descendant reported ready: both processes are then alive, and
    // the test neither waits a deadline out nor races the fixture's startup.
    let error = run_bounded_read_process_with_setup(
        &mut windows_bounded_fixture(&marker, true),
        std::time::Instant::now(),
        4096,
        true,
        |_| {
            let guard = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
            while !marker.exists() {
                anyhow::ensure!(
                    std::time::Instant::now() < guard,
                    "the descendant never reported ready"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("deadline"), "{error:#}");
    assert_windows_fixture_descendant_exited(&marker);
}
