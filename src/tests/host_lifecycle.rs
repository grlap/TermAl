//! Owns the host lifecycle journal's classification, bound and content
//! witnesses (src/host/lifecycle.rs): how the previous instance ended, the
//! size bound with rotation, metadata-only heartbeats taken without the state
//! lock, and the panic record. Journals live under each test's own temp root.
use super::*;

fn journal_directory(state: &AppState, label: &str) -> PathBuf {
    let directory = state
        .test_temp_root
        .as_ref()
        .expect("test root")
        .path()
        .join(format!("lifecycle-{label}"));
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn boot(id: &str) -> HostLifecycleRecord {
    HostLifecycleRecord::Boot {
        at: format!("{id}-boot"),
        instance_id: id.to_owned(),
        pid: 7,
    }
}

fn heartbeat(id: &str, at: &str) -> HostLifecycleRecord {
    HostLifecycleRecord::Heartbeat {
        at: at.to_owned(),
        instance_id: id.to_owned(),
        counters: HostHeartbeatCounters::default(),
    }
}

fn panic_record(id: &str, at: &str) -> HostLifecycleRecord {
    HostLifecycleRecord::Panic {
        at: at.to_owned(),
        instance_id: id.to_owned(),
        thread: "main".to_owned(),
        location: Some("src/main.rs:1".to_owned()),
        message: "boom".to_owned(),
        context: HttpPanicContext::default(),
        backtrace: HostPanicTrace::Unavailable,
    }
}

fn shutdown_phase(id: &str, at: &str, phase: HostShutdownPhase) -> HostLifecycleRecord {
    HostLifecycleRecord::ShutdownPhase {
        at: at.to_owned(),
        instance_id: id.to_owned(),
        phase,
    }
}

fn shutdown(id: &str, outcome: HostShutdownOutcome) -> HostLifecycleRecord {
    HostLifecycleRecord::Shutdown {
        at: format!("{id}-end"),
        instance_id: id.to_owned(),
        outcome,
    }
}

#[test]
fn host_lifecycle_classifies_clean_fatal_panic_unclean_and_unknown_ends() {
    use HostShutdownOutcome::{Fatal, Graceful};
    assert_eq!(host_lifecycle_classify(&[]), HostPreviousEnd::Unknown);
    assert_eq!(
        host_lifecycle_classify(&[boot("a"), heartbeat("a", "t1"), shutdown("a", Graceful)]),
        HostPreviousEnd::Shutdown {
            instance_id: "a".into(),
            at: "a-end".into(),
            outcome: Graceful,
            panics: 0
        },
    );
    // A worker-thread panic does not end the process: a later shutdown wins,
    // and the panic is still counted.
    assert_eq!(
        host_lifecycle_classify(&[boot("a"), panic_record("a", "t1"), shutdown("a", Fatal)]),
        HostPreviousEnd::Shutdown {
            instance_id: "a".into(),
            at: "a-end".into(),
            outcome: Fatal,
            panics: 1
        },
    );
    assert_eq!(
        host_lifecycle_classify(&[boot("a"), heartbeat("a", "t1"), panic_record("a", "t2")]),
        HostPreviousEnd::Panic {
            instance_id: "a".into(),
            at: "t2".into(),
            thread: "main".into(),
            location: Some("src/main.rs:1".into()),
            message: "boom".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: Some("t1".into()),
            panics: 1,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        },
    );
    // A caught panic that the process outlived is not its end.
    assert_eq!(
        host_lifecycle_classify(&[boot("a"), panic_record("a", "t1"), heartbeat("a", "t2")]),
        HostPreviousEnd::Unclean {
            instance_id: "a".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: Some("t2".into()),
            panics: 1,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        },
    );
    assert_eq!(
        host_lifecycle_classify(&[boot("a"), heartbeat("a", "t1"), heartbeat("a", "t2")]),
        HostPreviousEnd::Unclean {
            instance_id: "a".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: Some("t2".into()),
            panics: 0,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        },
    );
    assert_eq!(
        host_lifecycle_classify(&[boot("a")]),
        HostPreviousEnd::Unclean {
            instance_id: "a".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: None,
            panics: 0,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        },
    );
    // Only the last boot counts, and only its own instance's records.
    assert_eq!(
        host_lifecycle_classify(&[
            boot("old"),
            shutdown("old", Graceful),
            boot("b"),
            shutdown("old", Graceful),
            heartbeat("b", "t3")
        ]),
        HostPreviousEnd::Unclean {
            instance_id: "b".into(),
            boot_at: "b-boot".into(),
            last_heartbeat_at: Some("t3".into()),
            panics: 0,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        },
    );
}

#[test]
fn host_lifecycle_open_classifies_the_previous_boot_and_skips_a_torn_line() {
    let state = test_app_state();
    let directory = journal_directory(&state, "open");
    let first = HostLifecycle::open(directory.clone(), "first".into());
    assert_eq!(first.previous, HostPreviousEnd::Unknown);
    first.journal.append(&heartbeat("first", "t1")).unwrap();
    // A hard reset can leave a partial last line.
    {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(directory.join(HOST_LIFECYCLE_FILE))
            .unwrap();
        file.write_all(b"{\"kind\":\"heartbe").unwrap();
    }
    let second = HostLifecycle::open(directory.clone(), "second".into());
    assert!(
        matches!(&second.previous, HostPreviousEnd::Unclean { instance_id, last_heartbeat_at: Some(at), .. }
        if instance_id == "first" && at == "t1"),
        "{:?}",
        second.previous
    );
    second.record_panic("worker", Some("src/x.rs:9".into()), "late".into());
    let third = HostLifecycle::open(directory.clone(), "third".into());
    assert!(
        matches!(&third.previous, HostPreviousEnd::Panic { instance_id, thread, .. }
        if instance_id == "second" && thread == "worker"),
        "{:?}",
        third.previous
    );
    third
        .journal
        .append(&shutdown("third", HostShutdownOutcome::Graceful))
        .unwrap();
    let fourth = HostLifecycle::open(directory, "fourth".into());
    assert!(
        matches!(&fourth.previous, HostPreviousEnd::Shutdown { instance_id, outcome: HostShutdownOutcome::Graceful, .. }
        if instance_id == "third"),
        "{:?}",
        fourth.previous
    );
}

#[test]
fn host_lifecycle_reads_an_earlier_boot_record_and_writes_none_of_its_binary_digest() {
    let state = test_app_state();
    let directory = journal_directory(&state, "earlier-build");
    // A boot record as earlier builds wrote it, with a digest of the binary.
    let earlier_boot = json!({ "kind": "boot", "at": "old-boot", "instanceId": "old", "pid": 7,
        "binarySha256": "a".repeat(64) });
    let earlier_heartbeat = serde_json::to_string(&heartbeat("old", "t1")).unwrap();
    fs::write(
        directory.join(HOST_LIFECYCLE_FILE),
        format!("{earlier_boot}\n{earlier_heartbeat}\n"),
    )
    .unwrap();
    assert_eq!(
        HostLifecycleJournal::new(directory.clone()).read_records(),
        [boot("old"), heartbeat("old", "t1")]
    );
    let next = HostLifecycle::open(directory.clone(), "next".into());
    assert_eq!(
        next.previous,
        HostPreviousEnd::Unclean {
            instance_id: "old".into(),
            boot_at: "old-boot".into(),
            last_heartbeat_at: Some("t1".into()),
            panics: 0,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        },
    );
    // This build's own boot record names the instance and the process only.
    let text = fs::read_to_string(directory.join(HOST_LIFECYCLE_FILE)).unwrap();
    let written: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(written["kind"], "boot");
    assert_eq!(written["instanceId"], "next");
    let mut keys: Vec<_> = written.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["at", "instanceId", "kind", "pid"]);
}

#[test]
fn host_lifecycle_reads_every_whole_line_around_a_torn_multibyte_character() {
    let state = test_app_state();
    let directory = journal_directory(&state, "utf8");
    let journal = HostLifecycleJournal::new(directory.clone());
    journal.append_boot(boot("torn")).unwrap();
    journal.append(&heartbeat("torn", "t1")).unwrap();
    // A reset inside a two-byte character: the line is not valid UTF-8.
    {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(directory.join(HOST_LIFECYCLE_FILE))
            .unwrap();
        file.write_all(b"{\"kind\":\"panic\",\"message\":\"\xC3")
            .unwrap();
    }
    assert_eq!(
        journal.read_records(),
        [boot("torn"), heartbeat("torn", "t1")]
    );
    let next = HostLifecycle::open(directory, "next".into());
    assert!(
        matches!(&next.previous, HostPreviousEnd::Unclean { instance_id, last_heartbeat_at: Some(at), .. }
        if instance_id == "torn" && at == "t1"),
        "{:?}",
        next.previous
    );
}

/// Appends wide heartbeats until the instance's boot has rotated out of both
/// files at least once, then the given end record.
fn fill_past_two_rotations(
    directory: &FsPath,
    end: Option<HostLifecycleRecord>,
) -> HostLifecycleJournal {
    let journal = HostLifecycleJournal::new(directory.to_path_buf());
    journal.append_boot(boot("long")).unwrap();
    // A wide record keeps the number of durable appends small.
    let record = heartbeat("long", &"t".repeat(4096));
    let line = serde_json::to_vec(&record).unwrap().len() as u64 + 1;
    for _ in 0..(2 * HOST_LIFECYCLE_MAX_BYTES / line) + 64 {
        journal.append(&record).unwrap();
    }
    if let Some(end) = end {
        journal.append(&end).unwrap();
    }
    journal
}

#[test]
fn host_lifecycle_journal_stays_bounded_and_keeps_the_boot_anchor_across_rotation() {
    let state = test_app_state();
    let directory = journal_directory(&state, "bound");
    let journal = fill_past_two_rotations(&directory, None);
    let current = fs::metadata(directory.join(HOST_LIFECYCLE_FILE))
        .unwrap()
        .len();
    let previous = fs::metadata(directory.join(HOST_LIFECYCLE_PREVIOUS_FILE))
        .unwrap()
        .len();
    let wide = serde_json::to_vec(&heartbeat("long", &"t".repeat(4096)))
        .unwrap()
        .len() as u64
        + 1;
    let bound = HOST_LIFECYCLE_MAX_BYTES + 2 * wide;
    assert!(current < bound, "current file {current} bytes");
    assert!(previous < bound, "previous file {previous} bytes");
    let names: Vec<_> = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        names.len(),
        2,
        "exactly the current and one previous file: {names:?}"
    );
    // Each file starts with the long-running instance's boot.
    for name in [HOST_LIFECYCLE_FILE, HOST_LIFECYCLE_PREVIOUS_FILE] {
        let text = fs::read_to_string(directory.join(name)).unwrap();
        let first: HostLifecycleRecord =
            serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first, boot("long"), "{name}");
    }
    assert!(matches!(host_lifecycle_classify(&journal.read_records()),
        HostPreviousEnd::Unclean {
            instance_id,
            boot_at,
            last_heartbeat_at: Some(_),
            panics: 0,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        }
        if instance_id == "long" && boot_at == "long-boot"));

    let directory = journal_directory(&state, "bound-shutdown");
    let journal = fill_past_two_rotations(
        &directory,
        Some(shutdown("long", HostShutdownOutcome::Graceful)),
    );
    assert!(matches!(host_lifecycle_classify(&journal.read_records()),
        HostPreviousEnd::Shutdown { instance_id, outcome: HostShutdownOutcome::Graceful, .. } if instance_id == "long"));

    let directory = journal_directory(&state, "bound-panic");
    let journal = fill_past_two_rotations(&directory, Some(panic_record("long", "t9")));
    assert!(matches!(host_lifecycle_classify(&journal.read_records()),
        HostPreviousEnd::Panic { instance_id, at, boot_at, panics: 1, .. }
        if instance_id == "long" && at == "t9" && boot_at == "long-boot"));
}

#[test]
fn host_lifecycle_appends_continue_when_rotation_cannot_rename() {
    let state = test_app_state();
    let directory = journal_directory(&state, "held");
    // A directory where the previous file goes: every rename fails.
    fs::create_dir(directory.join(HOST_LIFECYCLE_PREVIOUS_FILE)).unwrap();
    let journal = fill_past_two_rotations(
        &directory,
        Some(shutdown("long", HostShutdownOutcome::Graceful)),
    );
    assert!(
        fs::metadata(directory.join(HOST_LIFECYCLE_FILE))
            .unwrap()
            .len()
            > HOST_LIFECYCLE_MAX_BYTES
    );
    assert!(matches!(host_lifecycle_classify(&journal.read_records()),
        HostPreviousEnd::Shutdown { instance_id, .. } if instance_id == "long"));
}

#[test]
fn host_lifecycle_heartbeat_is_metadata_only_and_takes_counters_without_the_state_lock() {
    let state = test_app_state();
    let directory = journal_directory(&state, "heartbeat");
    let lifecycle = HostLifecycle::open(directory.clone(), state.server_instance_id.clone());
    // One observed writer tick with payload, as the persist thread records it.
    let scope = state.persist_observer.begin_at(std::time::Instant::now());
    state.persist_observer.update(|tick| {
        tick.counts.metadata_bytes = 100;
        tick.counts.message_bytes = 23;
    });
    scope.finish(true, &PersistTickTimings::default());
    {
        // Held while the heartbeat runs: it must not need the state lock.
        let _held = state.inner.lock().unwrap();
        let counters = HostLifecycle::heartbeat_counters(&state);
        assert_eq!(
            (counters.persist_ticks, counters.persisted_payload_bytes),
            (1, 123)
        );
        if cfg!(any(windows, target_os = "linux", target_os = "macos")) {
            assert!(
                counters.working_set_bytes.is_some_and(|bytes| bytes > 0),
                "{counters:?}"
            );
        }
    }
    // The payload counter is per heartbeat: the next one starts from zero.
    assert_eq!(
        HostLifecycle::heartbeat_counters(&state).persisted_payload_bytes,
        0
    );
    lifecycle.record_heartbeat(&state).unwrap();
    let text = fs::read_to_string(directory.join(HOST_LIFECYCLE_FILE)).unwrap();
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    let mut keys: Vec<_> = last["counters"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "committedBytes",
            "longestPersistTickUs",
            "longestStateHoldAt",
            "longestStateHoldMs",
            "persistFailedTicks",
            "persistTicks",
            "persistedPayloadBytes",
            "workingSetBytes"
        ]
    );
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .to_string_lossy()
        .into_owned();
    assert!(!text.contains(&root), "no filesystem path is written");
}

#[test]
fn host_lifecycle_state_hold_comes_from_the_existing_over_threshold_report() {
    // Below the threshold nothing is recorded; no hold can reach Duration::MAX.
    let quiet = StateMutex::new_with_diagnostic_reporter(0u8, Duration::MAX, Arc::new(|_| {}));
    drop(quiet.lock().unwrap());
    assert_eq!(
        quiet.take_longest_hold(),
        None,
        "a hold under the threshold records nothing"
    );
    // Every hold reaches a zero threshold, so the record does not depend on timing.
    let reported = Arc::new(Mutex::new(0usize));
    let seen = Arc::clone(&reported);
    // A zero threshold also reports the wait; count only the hold reports.
    let mutex = StateMutex::new_with_diagnostic_reporter(
        0u8,
        Duration::ZERO,
        Arc::new(move |diagnostic| {
            if matches!(diagnostic, StateMutexDiagnostic::Held { .. }) {
                *seen.lock().unwrap() += 1;
            }
        }),
    );
    let held = mutex.lock().unwrap();
    let line = line!() - 1;
    drop(held);
    let longest = mutex.take_longest_hold().expect("an over-threshold hold");
    assert_eq!(
        (longest.location.file(), longest.location.line()),
        (file!(), line)
    );
    assert_eq!(
        *reported.lock().unwrap(),
        1,
        "the same report path recorded it"
    );
    assert_eq!(mutex.take_longest_hold(), None, "taking resets it");
}

#[test]
fn host_lifecycle_panic_records_carry_no_paths_or_formatted_data() {
    const SENTINEL: &str = "secret-sentinel-7f3a";
    // Literal messages are kept, cut at a character boundary.
    let fixed = std::panic::catch_unwind(|| panic!("fixed text")).unwrap_err();
    assert_eq!(host_lifecycle_panic_message(fixed.as_ref()), "fixed text");
    let long: &'static str = "é".repeat(400).leak();
    let literal = std::panic::catch_unwind(|| std::panic::panic_any(long)).unwrap_err();
    let message = host_lifecycle_panic_message(literal.as_ref());
    assert!(
        message.len() <= HOST_LIFECYCLE_PANIC_MESSAGE_BYTES
            && message.len() > 250
            && message.chars().all(|c| c == 'é'),
        "{message}"
    );
    // Formatted messages can carry runtime data: only their size is kept.
    let runtime = SENTINEL.to_owned();
    let formatted = std::panic::catch_unwind(|| panic!("prompt {runtime} at C:\\Users\\{runtime}"))
        .unwrap_err();
    let message = host_lifecycle_panic_message(formatted.as_ref());
    assert!(
        !message.contains(SENTINEL) && message.starts_with("formatted message withheld ("),
        "{message}"
    );
    let opaque = std::panic::catch_unwind(|| std::panic::panic_any(7u8)).unwrap_err();
    assert_eq!(
        host_lifecycle_panic_message(opaque.as_ref()),
        "non-string panic payload"
    );

    // Only this crate's relative source path survives; anything else keeps
    // its file name alone.
    assert_eq!(host_lifecycle_location("src/main.rs", 3), "src/main.rs:3");
    assert_eq!(
        host_lifecycle_location("src\\tests\\mod.rs", 4),
        "src/tests/mod.rs:4"
    );
    for file in [
        format!("C:\\Users\\{SENTINEL}\\.cargo\\registry\\src\\dep\\lib.rs"),
        format!("/home/{SENTINEL}/.cargo/registry/src/dep/lib.rs"),
        format!("\\\\{SENTINEL}\\share\\lib.rs"),
        format!("../{SENTINEL}/lib.rs"),
    ] {
        assert_eq!(host_lifecycle_location(&file, 5), "lib.rs:5", "{file}");
    }
    assert_eq!(
        host_lifecycle_location("/rustc/0123abcd/library/core/src/option.rs", 6),
        "option.rs:6"
    );
    // The same on every host OS: a drive, UNC or escaping step is never kept.
    assert_eq!(
        host_lifecycle_location("src/../../outside/x.rs", 7),
        "x.rs:7"
    );
    assert_eq!(host_lifecycle_location("src/C:/x.rs", 8), "x.rs:8");
    assert_eq!(host_lifecycle_location("vendor/dep/lib.rs", 9), "lib.rs:9");
}

#[test]
fn host_lifecycle_thread_records_the_shutdown_without_waiting_out_a_heartbeat() {
    let state = test_app_state();
    let directory = journal_directory(&state, "finish");
    let lifecycle = Arc::new(HostLifecycle::open(directory.clone(), "finishing".into()));
    let stop = Arc::new(HostLifecycleStop::default());
    let (running, thread_stop, thread_state) =
        (Arc::clone(&lifecycle), Arc::clone(&stop), state.clone());
    // The heartbeat interval is out of reach, so a finish that sat out an
    // interval would not return within the deadlock guard.
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        running.run_with_heartbeat(
            &thread_state,
            &thread_stop,
            phase_sync::BEYOND_DEADLOCK_GUARD,
            move || {
                let _ = waiting_tx.send(());
            },
        )
    });
    // The thread holds the stop flag from this signal until its wait releases
    // it, so the request below is the wake of a waiting thread and not the
    // check it makes before waiting.
    phase_sync::receive(&waiting_rx, "host lifecycle thread about to wait");
    let (finished_tx, finished_rx) = mpsc::channel();
    std::thread::spawn(move || {
        HostLifecycleRuntime { stop, thread }.finish(HostShutdownOutcome::Fatal);
        let _ = finished_tx.send(());
    });
    phase_sync::receive(
        &finished_rx,
        "host lifecycle finish without waiting out a heartbeat",
    );
    let next = HostLifecycle::open(directory, "after".into());
    assert!(
        matches!(&next.previous, HostPreviousEnd::Shutdown { instance_id, outcome: HostShutdownOutcome::Fatal, panics: 0, .. }
        if instance_id == "finishing"),
        "{:?}",
        next.previous
    );
}

#[test]
fn host_lifecycle_thread_records_a_stop_requested_before_its_first_wait() {
    let state = test_app_state();
    let directory = journal_directory(&state, "stopped-early");
    let lifecycle = Arc::new(HostLifecycle::open(
        directory.clone(),
        "stopped-early".into(),
    ));
    let stop = Arc::new(HostLifecycleStop::default());
    stop.request(HostShutdownOutcome::Graceful);
    let (running, thread_stop, thread_state) =
        (Arc::clone(&lifecycle), Arc::clone(&stop), state.clone());
    // No wake follows the request, and the interval is out of reach: a loop
    // that waited before checking would not return within the deadlock guard.
    let (finished_tx, finished_rx) = mpsc::channel();
    std::thread::spawn(move || {
        running.run_with_heartbeat(
            &thread_state,
            &thread_stop,
            phase_sync::BEYOND_DEADLOCK_GUARD,
            || panic!("a stop requested before the first wait must not reach a wait"),
        );
        let _ = finished_tx.send(());
    });
    phase_sync::receive(
        &finished_rx,
        "host lifecycle thread stopped before its first wait",
    );
    let next = HostLifecycle::open(directory, "after".into());
    assert!(
        matches!(&next.previous, HostPreviousEnd::Shutdown { instance_id, outcome: HostShutdownOutcome::Graceful, panics: 0, .. }
        if instance_id == "stopped-early"),
        "{:?}",
        next.previous
    );
}

#[test]
fn host_lifecycle_previous_end_serializes_as_documented() {
    let end = HostPreviousEnd::Unclean {
        instance_id: "a".into(),
        boot_at: "b".into(),
        last_heartbeat_at: None,
        panics: 2,
        shutdown_requested_at: None,
        shutdown_phase: None,
        shutdown_phase_at: None,
    };
    assert_eq!(
        serde_json::to_value(&end).unwrap(),
        json!({ "ended": "unclean", "instanceId": "a", "bootAt": "b", "lastHeartbeatAt": null, "panics": 2 })
    );
    let interrupted = HostPreviousEnd::Unclean {
        instance_id: "a".into(),
        boot_at: "b".into(),
        last_heartbeat_at: Some("hb".into()),
        panics: 0,
        shutdown_requested_at: Some("s0".into()),
        shutdown_phase: Some(HostShutdownPhase::HttpDrain),
        shutdown_phase_at: Some("s1".into()),
    };
    assert_eq!(
        serde_json::to_value(&interrupted).unwrap(),
        json!({
            "ended": "unclean",
            "instanceId": "a",
            "bootAt": "b",
            "lastHeartbeatAt": "hb",
            "panics": 0,
            "shutdownRequestedAt": "s0",
            "shutdownPhase": "httpDrain",
            "shutdownPhaseAt": "s1"
        })
    );
    assert_eq!(
        serde_json::to_value(HostPreviousEnd::Unknown).unwrap(),
        json!({ "ended": "unknown" })
    );
}

const EXPECTED_SHUTDOWN_PHASES: [HostShutdownPhase; 9] = [
    HostShutdownPhase::Signal,
    HostShutdownPhase::HttpDrain,
    HostShutdownPhase::Federation,
    HostShutdownPhase::Utilization,
    HostShutdownPhase::BootWorker,
    HostShutdownPhase::Telegram,
    HostShutdownPhase::Persist,
    HostShutdownPhase::Capture,
    HostShutdownPhase::StateBroadcast,
];

#[test]
fn host_lifecycle_classifies_shutdown_phase_records_and_post_panic_continuation() {
    // T3: no phase record gives today's unclean with none of the three fields.
    let plain_unclean = host_lifecycle_classify(&[boot("a"), heartbeat("a", "t1")]);
    assert_eq!(
        plain_unclean,
        HostPreviousEnd::Unclean {
            instance_id: "a".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: Some("t1".into()),
            panics: 0,
            shutdown_requested_at: None,
            shutdown_phase: None,
            shutdown_phase_at: None,
        }
    );
    let plain_json = serde_json::to_value(&plain_unclean).unwrap();
    assert!(plain_json.get("shutdownRequestedAt").is_none());
    assert!(plain_json.get("shutdownPhase").is_none());
    assert!(plain_json.get("shutdownPhaseAt").is_none());

    // T3: a panic followed by a shutdown phase counts as kept running -> unclean, not panic.
    let panic_then_phase = host_lifecycle_classify(&[
        boot("a"),
        panic_record("a", "t1"),
        shutdown_phase("a", "t2", HostShutdownPhase::Signal),
        shutdown_phase("a", "t3", HostShutdownPhase::Persist),
    ]);
    assert_eq!(
        panic_then_phase,
        HostPreviousEnd::Unclean {
            instance_id: "a".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: None,
            panics: 1,
            shutdown_requested_at: Some("t2".into()),
            shutdown_phase: Some(HostShutdownPhase::Persist),
            shutdown_phase_at: Some("t3".into()),
        }
    );

    // A panic after shutdown began stays panic and retains the shutdown phase context.
    let phase_then_panic = host_lifecycle_classify(&[
        boot("a"),
        shutdown_phase("a", "t1", HostShutdownPhase::Signal),
        shutdown_phase("a", "t2", HostShutdownPhase::Persist),
        panic_record("a", "t3"),
    ]);
    assert_eq!(
        phase_then_panic,
        HostPreviousEnd::Panic {
            instance_id: "a".into(),
            at: "t3".into(),
            thread: "main".into(),
            location: Some("src/main.rs:1".into()),
            message: "boom".into(),
            boot_at: "a-boot".into(),
            last_heartbeat_at: None,
            panics: 1,
            shutdown_requested_at: Some("t1".into()),
            shutdown_phase: Some(HostShutdownPhase::Persist),
            shutdown_phase_at: Some("t2".into()),
        }
    );
}

async fn receive_shutdown_phase(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<HostShutdownPhase>,
    label: &str,
) -> HostShutdownPhase {
    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for shutdown phase: {label}"))
        .unwrap_or_else(|| panic!("shutdown phase channel closed before: {label}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_lifecycle_bound_server_graceful_shutdown_records_all_phases_and_graceful_end() {
    let state = test_app_state();
    let _temp_root = state.test_temp_root.clone();
    let instance_id = state.server_instance_id.clone();
    let directory = state.persistence_path.parent().unwrap().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bound = listener.local_addr().unwrap();
    state.set_local_http_base_url(format!("http://{bound}"));
    let app = app_router(state.clone());
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase_tx, mut phase_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(run_bound_server(
        state,
        listener,
        app,
        async move {
            let _ = shutdown_rx.await;
        },
        false,
        None,
        Some(phase_tx),
    ));

    let _ = shutdown_tx.send(());
    let mut observed_phases = Vec::new();
    for expected in EXPECTED_SHUTDOWN_PHASES {
        observed_phases.push(
            receive_shutdown_phase(&mut phase_rx, &format!("shutdown phase {expected:?}")).await,
        );
    }
    assert_eq!(observed_phases, EXPECTED_SHUTDOWN_PHASES);
    server.await.unwrap().unwrap();

    let records = HostLifecycleJournal::new(directory.clone()).read_records();
    let own: Vec<_> = records
        .iter()
        .filter(|record| record.instance_id() == instance_id)
        .collect();
    let phases: Vec<_> = own
        .iter()
        .filter_map(|record| match record {
            HostLifecycleRecord::ShutdownPhase { phase, .. } => Some(*phase),
            _ => None,
        })
        .collect();
    assert_eq!(phases, EXPECTED_SHUTDOWN_PHASES);
    assert!(matches!(
        own.last(),
        Some(HostLifecycleRecord::Shutdown {
            outcome: HostShutdownOutcome::Graceful,
            ..
        })
    ));
    let next = HostLifecycle::open(directory, "after-t1".into());
    assert!(
        matches!(
            &next.previous,
            HostPreviousEnd::Shutdown {
                instance_id: prev_id,
                outcome: HostShutdownOutcome::Graceful,
                panics: 0,
                ..
            } if prev_id == &instance_id
        ),
        "{:?}",
        next.previous
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_lifecycle_bound_server_held_http_drain_reports_interrupted_phase_then_completes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let state = test_app_state();
    let _temp_root = state.test_temp_root.clone();
    let instance_id = state.server_instance_id.clone();
    let directory = state.persistence_path.parent().unwrap().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bound = listener.local_addr().unwrap();
    state.set_local_http_base_url(format!("http://{bound}"));

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let app = app_router(state.clone()).route(
        "/test-hold-http-drain",
        get(move || {
            let entered_tx = Arc::clone(&entered_tx);
            let release_rx = Arc::clone(&release_rx);
            async move {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().await.take() {
                    let _ = rx.await;
                }
                "released"
            }
        }),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase_tx, mut phase_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(run_bound_server(
        state,
        listener,
        app,
        async move {
            let _ = shutdown_rx.await;
        },
        false,
        None,
        Some(phase_tx),
    ));

    let client = tokio::spawn(async move {
        let mut stream = tokio::net::TcpStream::connect(bound).await.unwrap();
        stream
            .write_all(
                b"GET /test-hold-http-drain HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    });
    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, entered_rx)
        .await
        .expect("timed out waiting for HTTP request to enter handler")
        .unwrap();

    // Trigger shutdown while the HTTP request is open.
    let _ = shutdown_tx.send(());
    assert_eq!(
        receive_shutdown_phase(&mut phase_rx, "signal phase recorded").await,
        HostShutdownPhase::Signal
    );
    assert_eq!(
        receive_shutdown_phase(&mut phase_rx, "httpDrain phase recorded").await,
        HostShutdownPhase::HttpDrain
    );
    assert!(
        !server.is_finished(),
        "server must stay held in httpDrain while connection is open"
    );

    let mid_records = HostLifecycleJournal::new(directory.clone()).read_records();
    let mid_own: Vec<_> = mid_records
        .iter()
        .filter(|record| record.instance_id() == instance_id)
        .collect();
    let mid_phases: Vec<_> = mid_own
        .iter()
        .filter_map(|record| match record {
            HostLifecycleRecord::ShutdownPhase { phase, .. } => Some(*phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        mid_phases,
        vec![HostShutdownPhase::Signal, HostShutdownPhase::HttpDrain],
        "{mid_own:?}"
    );
    assert!(
        !mid_own
            .iter()
            .any(|record| matches!(record, HostLifecycleRecord::Shutdown { .. })),
        "no final shutdown record may exist while held in httpDrain: {mid_own:?}"
    );
    assert!(
        matches!(
            host_lifecycle_classify(&mid_records),
            HostPreviousEnd::Unclean {
                instance_id: ref prev_id,
                shutdown_requested_at: Some(ref req_at),
                shutdown_phase: Some(HostShutdownPhase::HttpDrain),
                shutdown_phase_at: Some(ref phase_at),
                ..
            } if prev_id == &instance_id && !req_at.is_empty() && !phase_at.is_empty()
        ),
        "{:?}",
        host_lifecycle_classify(&mid_records)
    );

    // Release the connection and verify the rest of shutdown completes cleanly.
    let _ = release_tx.send(());
    let response = client.await.unwrap();
    assert!(response.contains("released"), "{response}");
    server.await.unwrap().unwrap();

    let final_records = HostLifecycleJournal::new(directory.clone()).read_records();
    let final_phases: Vec<_> = final_records
        .iter()
        .filter(|record| record.instance_id() == instance_id)
        .filter_map(|record| match record {
            HostLifecycleRecord::ShutdownPhase { phase, .. } => Some(*phase),
            _ => None,
        })
        .collect();
    assert_eq!(final_phases, EXPECTED_SHUTDOWN_PHASES);
    assert!(
        matches!(
            host_lifecycle_classify(&final_records),
            HostPreviousEnd::Shutdown {
                instance_id: ref prev_id,
                outcome: HostShutdownOutcome::Graceful,
                panics: 0,
                ..
            } if prev_id == &instance_id
        ),
        "{:?}",
        host_lifecycle_classify(&final_records)
    );
}

#[tokio::test]
async fn host_lifecycle_diagnostics_route_reports_the_journal_and_previous_end() {
    let state = test_app_state();
    let revision = state.inner.lock().unwrap().revision;
    let app = app_router(state.clone());
    let (status, body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .uri("/api/diagnostics/host-lifecycle")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["serverInstanceId"], state.server_instance_id);
    assert_eq!(body["journal"], HOST_LIFECYCLE_FILE);
    // Tests never start a server's journal thread, so nothing is classified.
    assert!(body["previousInstance"].is_null(), "{body}");
    assert_eq!(state.inner.lock().unwrap().revision, revision);
    // Once classified, the route serves that end.
    let end = HostPreviousEnd::Shutdown {
        instance_id: "a".into(),
        at: "t".into(),
        outcome: HostShutdownOutcome::Graceful,
        panics: 0,
    };
    let body = host_lifecycle_diagnostics_body("instance", Some(&end));
    assert_eq!(
        body,
        json!({ "serverInstanceId": "instance", "journal": HOST_LIFECYCLE_FILE,
        "previousInstance": { "ended": "shutdown", "instanceId": "a", "at": "t", "outcome": "graceful", "panics": 0 } })
    );
}

#[test]
fn partial_phase_append_does_not_corrupt_subsequent_shutdown_record() {
    use std::io::Write;

    let state = test_app_state();
    let directory = journal_directory(&state, "partial-phase-append");
    let journal = HostLifecycleJournal::new(directory.clone());
    let path = directory.join(HOST_LIFECYCLE_FILE);

    journal.append_boot(boot("inst-partial")).unwrap();
    journal
        .append(&HostLifecycleRecord::ShutdownPhase {
            instance_id: "inst-partial".into(),
            at: "t1".into(),
            phase: HostShutdownPhase::Signal,
        })
        .unwrap();

    // Simulate a partial shutdown-phase write that failed before the trailing
    // newline (for example, a short write followed by ENOSPC).
    {
        let mut raw = fs::OpenOptions::new().append(true).open(&path).unwrap();
        raw.write_all(br#"{"kind":"shutdownPhase","instanceId":"inst-partial","at":"t2"#)
            .unwrap();
        raw.sync_data().unwrap();
    }

    // A later phase append must land on its own line rather than fusing with
    // the torn prefix.
    journal
        .append(&HostLifecycleRecord::ShutdownPhase {
            instance_id: "inst-partial".into(),
            at: "t3".into(),
            phase: HostShutdownPhase::StateBroadcast,
        })
        .unwrap();
    let mid_records = journal.read_records();
    assert!(
        matches!(
            host_lifecycle_classify(&mid_records),
            HostPreviousEnd::Unclean {
                instance_id,
                shutdown_requested_at: Some(ref req_at),
                shutdown_phase: Some(HostShutdownPhase::StateBroadcast),
                shutdown_phase_at: Some(ref phase_at),
                ..
            } if instance_id == "inst-partial" && req_at == "t1" && phase_at == "t3"
        ),
        "{mid_records:?}"
    );

    // Simulate another partial phase write right before the final shutdown
    // marker, then verify the shutdown record remains readable and clean.
    {
        let mut raw = fs::OpenOptions::new().append(true).open(&path).unwrap();
        raw.write_all(br#"{"kind":"shutdownPhase","instanceId":"inst-partial","phase":"state"#)
            .unwrap();
        raw.sync_data().unwrap();
    }
    journal
        .append(&HostLifecycleRecord::Shutdown {
            instance_id: "inst-partial".into(),
            at: "t4".into(),
            outcome: HostShutdownOutcome::Graceful,
        })
        .unwrap();

    let records = journal.read_records();
    assert!(
        matches!(
            host_lifecycle_classify(&records),
            HostPreviousEnd::Shutdown {
                instance_id,
                at,
                outcome: HostShutdownOutcome::Graceful,
                panics: 0,
            } if instance_id == "inst-partial" && at == "t4"
        ),
        "{records:?}"
    );
}
